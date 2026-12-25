//! Makes a run of guest writes to one image file happen all together or not at all, for a guest
//! step that must not be cut short (growing its data filesystem).
//!
//! The guest asks by writing a command into a small control area and reads the answer back:
//! after `begin`, writes go to a side file and the image is left alone; `commit` makes them the
//! image's, `abort` drops them. An emulator that stops before `commit` leaves the image as it was
//! at `begin`; one that stops during `commit` finishes it at the next start (`recover`).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The unit writes are kept in.
const BLOCK: u64 = 4096;
/// Ends a side file whose writes are committed: block numbers in slot order, their count, this.
const COMMITTED: &[u8; 8] = b"PGROWOK1";

/// What the guest writes to the control area.
const BEGIN: &[u8] = b"begin";
const COMMIT: &[u8] = b"commit";
const ABORT: &[u8] = b"abort";
/// What it reads back.
const IDLE: &str = "idle";
const ARMED: &str = "armed";
const DONE: &str = "committed";
const FAILED: &str = "failed";

#[derive(Debug)]
struct Pending {
    side: File,
    /// Image block number to its slot in the side file.
    slots: BTreeMap<u64, u64>,
    /// A write was lost (the drive is full, say), so these writes must never become the image's.
    lost: bool,
}

#[derive(Debug)]
pub struct Guard {
    base: Arc<File>,
    len: u64,
    path: PathBuf,
    pending: Option<Pending>,
    answer: &'static str,
    /// A commit stopped half-way: the image is unusable until the next start finishes it.
    broken: bool,
}

fn read_at(mut file: &File, at: u64, into: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(at))?;
    file.read_exact(into)
}

fn write_at(mut file: &File, at: u64, from: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(at))?;
    file.write_all(from)
}

/// Copies the side file's blocks over the image's, then drops the side file. Safe to repeat.
fn apply(base: &File, len: u64, side: &File, slots: &[(u64, u64)]) -> io::Result<()> {
    let mut block = [0u8; BLOCK as usize];
    for &(number, slot) in slots {
        let at = number * BLOCK;
        let take = len.saturating_sub(at).min(BLOCK) as usize;
        read_at(side, slot * BLOCK, &mut block)?;
        write_at(base, at, &block[..take])?;
    }
    base.sync_all()?;
    // Emptied before it is removed: a removal lost in a power cut must not replay old blocks.
    side.set_len(0)?;
    side.sync_all()
}

/// Run before the image is used or resized: finishes a committed set of writes a stop cut short,
/// and drops an uncommitted one.
pub fn recover(image: &Path, side_path: &Path) -> io::Result<()> {
    let mut side = match File::options().read(true).write(true).open(side_path) {
        Ok(side) => side,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let end = side.seek(SeekFrom::End(0))?;
    let mut tail = [0u8; 16];
    if end >= tail.len() as u64 {
        read_at(&side, end - 16, &mut tail)?;
    }
    if tail[8..] == *COMMITTED && image.exists() {
        let count = u64::from_le_bytes(tail[..8].try_into().expect("eight bytes"));
        let base = File::options().read(true).write(true).open(image)?;
        let len = base.metadata()?.len();
        // An uncommitted file ends in a block the guest wrote, which may end like a commit. Only
        // one of the right length, naming blocks of this image, is one.
        if count.checked_mul(BLOCK + 8).and_then(|n| n.checked_add(16)) == Some(end) {
            let mut list = vec![0u8; (count * 8) as usize];
            read_at(&side, count * BLOCK, &mut list)?;
            let slots: Vec<(u64, u64)> = list
                .as_chunks::<8>()
                .0
                .iter()
                .map(|number| u64::from_le_bytes(*number))
                .zip(0..)
                .collect();
            if slots
                .iter()
                .all(|(number, _)| *number < len.div_ceil(BLOCK))
            {
                apply(&base, len, &side, &slots)?;
            }
        }
    }
    std::fs::remove_file(side_path)
}

impl Guard {
    /// Guards the first `len` bytes of `base`, keeping uncommitted writes in `path`.
    pub fn new(base: Arc<File>, len: u64, path: PathBuf) -> Self {
        Self {
            base,
            len,
            path,
            pending: None,
            answer: IDLE,
            broken: false,
        }
    }

    pub(super) fn base(&self) -> &Arc<File> {
        &self.base
    }

    /// Whether reads and writes must come through `read` and `write`, not the image directly.
    pub(super) fn holding(&self) -> bool {
        self.pending.is_some() || self.broken
    }

    fn usable(&self) -> io::Result<()> {
        if self.broken {
            return Err(io::ErrorKind::Other.into());
        }
        Ok(())
    }

    pub(super) fn read(&self, mut at: u64, mut into: &mut [u8]) -> io::Result<()> {
        self.usable()?;
        while !into.is_empty() {
            let within = at % BLOCK;
            let take = (BLOCK - within).min(into.len() as u64) as usize;
            let (now, later) = into.split_at_mut(take);
            match &self.pending {
                Some(pending) if pending.slots.contains_key(&(at / BLOCK)) => {
                    let slot = pending.slots[&(at / BLOCK)];
                    read_at(&pending.side, slot * BLOCK + within, now)?;
                }
                _ => read_at(&self.base, at, now)?,
            }
            at += take as u64;
            into = later;
        }
        Ok(())
    }

    pub(super) fn write(&mut self, at: u64, from: &[u8]) -> io::Result<()> {
        self.usable()?;
        if self.pending.is_none() {
            return write_at(&self.base, at, from);
        }
        let done = self.hold(at, from);
        if let (Err(_), Some(pending)) = (&done, &mut self.pending) {
            pending.lost = true;
        }
        done
    }

    fn hold(&mut self, mut at: u64, mut from: &[u8]) -> io::Result<()> {
        let Some(pending) = &mut self.pending else {
            return Ok(());
        };
        while !from.is_empty() {
            let (number, within) = (at / BLOCK, at % BLOCK);
            let take = (BLOCK - within).min(from.len() as u64) as usize;
            let next = pending.slots.len() as u64;
            let slot = match pending.slots.get(&number) {
                Some(slot) => *slot,
                None => {
                    // A new slot starts as the image's block, so a part write keeps the rest.
                    let mut block = [0u8; BLOCK as usize];
                    let have = (self.len - number * BLOCK).min(BLOCK) as usize;
                    if take < have {
                        read_at(&self.base, number * BLOCK, &mut block[..have])?;
                    }
                    write_at(&pending.side, next * BLOCK, &block)?;
                    pending.slots.insert(number, next);
                    next
                }
            };
            write_at(&pending.side, slot * BLOCK + within, &from[..take])?;
            at += take as u64;
            from = &from[take..];
        }
        Ok(())
    }

    /// What the control area reads as.
    pub(super) fn answer(&self) -> &'static str {
        self.answer
    }

    /// Obeys what the guest wrote to the control area; anything else is ignored.
    pub(super) fn command(&mut self, text: &[u8]) {
        let word = text
            .split(|byte| *byte == 0 || byte.is_ascii_whitespace())
            .next();
        if self.broken {
            return;
        }
        let done = match word {
            Some(BEGIN) => self.begin().map(|()| ARMED),
            Some(COMMIT) if self.pending.is_some() => self.commit().map(|()| DONE),
            Some(ABORT) => self.abort().map(|()| IDLE),
            _ => return,
        };
        self.answer = done.unwrap_or_else(|err| {
            log::error!("{}", crate::copy::disk_access_failed(&err));
            // Not committed: dropped now, so a later start cannot apply what was reported failed.
            if !self.broken && self.abort().is_err() {
                self.broken = true;
            }
            FAILED
        });
    }

    fn begin(&mut self) -> io::Result<()> {
        self.abort()?;
        self.base.sync_all()?;
        let side = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&self.path)?;
        self.pending = Some(Pending {
            side,
            slots: BTreeMap::new(),
            lost: false,
        });
        Ok(())
    }

    fn abort(&mut self) -> io::Result<()> {
        if self.pending.take().is_some() {
            std::fs::remove_file(&self.path)?;
        }
        Ok(())
    }

    fn commit(&mut self) -> io::Result<()> {
        let Some(pending) = &self.pending else {
            return Ok(());
        };
        if pending.lost {
            return Err(io::ErrorKind::WriteZero.into());
        }
        // The image's blocks are rewritten as they are first: holes and shared blocks take their
        // space now, so a full drive fails here, where the writes can still be dropped.
        let mut block = [0u8; BLOCK as usize];
        for &number in pending.slots.keys() {
            let at = number * BLOCK;
            let take = self.len.saturating_sub(at).min(BLOCK) as usize;
            read_at(&self.base, at, &mut block[..take])?;
            write_at(&self.base, at, &block[..take])?;
        }
        self.base.sync_all()?;
        let mut by_slot = vec![0u64; pending.slots.len()];
        for (&number, &slot) in &pending.slots {
            by_slot[slot as usize] = number;
        }
        let mut list: Vec<u8> = by_slot.iter().flat_map(|n| n.to_le_bytes()).collect();
        list.extend((by_slot.len() as u64).to_le_bytes());
        // Data and list are on the drive before the mark that says they are whole.
        let end = by_slot.len() as u64 * BLOCK;
        write_at(&pending.side, end, &list)?;
        pending.side.sync_all()?;
        write_at(&pending.side, end + list.len() as u64, COMMITTED)?;
        pending.side.sync_all()?;
        let slots: Vec<(u64, u64)> = pending.slots.iter().map(|(n, s)| (*n, *s)).collect();
        // From here the writes are committed: a failure is finished by `recover`, never undone.
        if let Err(err) = apply(&self.base, self.len, &pending.side, &slots) {
            self.broken = true;
            self.pending = None;
            return Err(err);
        }
        self.pending = None;
        // Empty already, so one that stays behind is harmless.
        let _ = std::fs::remove_file(&self.path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(name: &str) -> (PathBuf, PathBuf, Guard) {
        let dir = std::env::temp_dir().join(format!("proteus-guard-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (image, side) = (dir.join("image"), dir.join("image.grow"));
        // Three blocks and a part one.
        std::fs::write(&image, vec![1u8; 3 * BLOCK as usize + 512]).unwrap();
        let base = File::options().read(true).write(true).open(&image).unwrap();
        let len = base.metadata().unwrap().len();
        let guard = Guard::new(Arc::new(base), len, side.clone());
        (image, side, guard)
    }

    fn all(guard: &Guard) -> Vec<u8> {
        let mut bytes = vec![0; guard.len as usize];
        guard.read(0, &mut bytes).unwrap();
        bytes
    }

    fn change(guard: &mut Guard) -> Vec<u8> {
        let mut wanted = all(guard);
        // Across a block boundary, and into the part block at the end.
        for (at, len) in [(BLOCK - 512, 1024), (3 * BLOCK, 512), (BLOCK, 512)] {
            guard.write(at, &vec![2; len]).unwrap();
            wanted[at as usize..at as usize + len].fill(2);
        }
        assert_eq!(all(guard), wanted);
        wanted
    }

    #[test]
    fn uncommitted_writes_never_reach_the_image() {
        let (image, side, mut guard) = guard("abort");
        let before = std::fs::read(&image).unwrap();
        for stop in [ABORT, b""] {
            guard.command(BEGIN);
            assert_eq!(guard.answer(), ARMED);
            change(&mut guard);
            assert_eq!(std::fs::read(&image).unwrap(), before);
            guard.command(stop);
        }
        // The last round was not aborted: the emulator "stops" here.
        drop(guard);
        recover(&image, &side).unwrap();
        assert!(!side.exists());
        assert_eq!(std::fs::read(&image).unwrap(), before);
    }

    #[test]
    fn a_commit_after_a_lost_write_changes_nothing() {
        let (image, side, mut guard) = guard("lost");
        let before = std::fs::read(&image).unwrap();
        guard.command(BEGIN);
        change(&mut guard);
        // A side file that cannot be written stands in for a full drive.
        let writable = std::mem::replace(
            &mut guard.pending.as_mut().unwrap().side,
            File::open(&side).unwrap(),
        );
        guard.write(2 * BLOCK, &[3; 512]).unwrap_err();
        guard.pending.as_mut().unwrap().side = writable;
        guard.write(2 * BLOCK, &[3; 512]).unwrap();
        guard.command(COMMIT);
        assert_eq!(guard.answer(), FAILED);
        assert!(!side.exists() && !guard.holding());
        assert_eq!(std::fs::read(&image).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn a_commit_first_takes_the_space_the_image_needs() {
        use std::os::unix::fs::MetadataExt;
        let (image, _, mut guard) = guard("space");
        // An image that is one hole, as the grown part of a disk is.
        let hole = File::options().write(true).open(&image).unwrap();
        hole.set_len(0).unwrap();
        hole.set_len(guard.len).unwrap();
        guard.command(BEGIN);
        change(&mut guard);
        // The mark cannot be written, so the commit stops before the image gets the new bytes.
        let side = &mut guard.pending.as_mut().unwrap().side;
        *side = File::open(image.with_file_name("image.grow")).unwrap();
        guard.command(COMMIT);
        assert_eq!(guard.answer(), FAILED);
        assert!(std::fs::read(&image).unwrap().iter().all(|byte| *byte == 0));
        assert!(std::fs::metadata(&image).unwrap().blocks() > 0);
    }

    #[test]
    fn committed_writes_reach_the_image_even_when_cut_short() {
        let (image, side, mut guard) = guard("commit");
        let before = std::fs::read(&image).unwrap();
        guard.command(BEGIN);
        let wanted = change(&mut guard);
        guard.command(COMMIT);
        assert_eq!(guard.answer(), DONE);
        assert!(!side.exists() && !guard.holding());
        assert_eq!(std::fs::read(&image).unwrap(), wanted);
        // Stopped between the commit mark and the copy: the next start copies.
        std::fs::write(&image, &before).unwrap();
        let mut record = vec![2u8; BLOCK as usize];
        record.extend(1u64.to_le_bytes());
        record.extend(1u64.to_le_bytes());
        record.extend(COMMITTED);
        std::fs::write(&side, record).unwrap();
        recover(&image, &side).unwrap();
        let now = std::fs::read(&image).unwrap();
        assert_eq!(now[BLOCK as usize..2 * BLOCK as usize], [2; BLOCK as usize]);
        assert_eq!(now[..BLOCK as usize], before[..BLOCK as usize]);
        assert!(!side.exists());
    }

    #[test]
    fn guest_data_that_ends_like_a_commit_is_not_taken_for_one() {
        // How many blocks it says are held, and a block number no image has.
        for (number, count) in [(0u64, u64::MAX), (0, 1), (u64::MAX, 1)] {
            let (image, side, mut guard) = guard("forged");
            let before = std::fs::read(&image).unwrap();
            guard.command(BEGIN);
            let mut block = vec![0u8; BLOCK as usize];
            let tail = block.len() - 24;
            block[tail..tail + 8].copy_from_slice(&number.to_le_bytes());
            block[tail + 8..tail + 16].copy_from_slice(&count.to_le_bytes());
            block[tail + 16..].copy_from_slice(COMMITTED);
            guard.write(0, &block).unwrap();
            // Powered off without committing.
            drop(guard);
            recover(&image, &side).unwrap();
            assert_eq!(std::fs::read(&image).unwrap(), before);
            assert!(!side.exists());
        }
    }
}
