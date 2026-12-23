//! A disk as the guest sees it: a run of bytes stitched together from files, memory and filler.
//!
//! One plain file is the simple case. The same type also presents several image files as the partitions
//! of one GPT disk, and maps an Android sparse image in place, without copying either.

use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[cfg(unix)]
use vm_memory::GuestMemoryBackend;
use vm_memory::{Address, Bytes, GuestAddress, GuestMemoryMmap};

pub mod gpt;
pub mod guard;
pub mod sparse;

/// Width of a fill pattern, as Android's sparse format defines it.
pub const FILL_LEN: usize = 4;
/// How much filler is written to the guest per step.
const FILL_CHUNK: usize = 4096;
/// The block size host filesystems free space in (APFS, ext4 and XFS all use 4 KiB): a punched
/// hole must start and end on it.
pub const PUNCH_BLOCK: u64 = 4096;

/// Most buffers handed to the host in one call: `IOV_MAX` on both macOS and Linux.
#[cfg(unix)]
const IOV_LIMIT: usize = 1024;

/// A run of guest memory: address and length.
pub type GuestBuffer = (GuestAddress, u64);

/// Where the bytes of one piece of a disk come from.
#[derive(Debug)]
pub enum Source {
    /// A range of a host file, starting at `offset`. Many pieces may share one open file.
    File {
        file: Arc<File>,
        offset: u64,
        writable: bool,
    },
    /// Bytes held in memory. Writable, but what the guest writes is gone when the VMM exits.
    Memory(Vec<u8>),
    /// A four-byte pattern repeated over the whole piece; all zeros for a hole. Never writable.
    Fill([u8; FILL_LEN]),
    /// A whole writable file whose writes the guest can make all-or-nothing (`guard`).
    Guarded(Arc<Mutex<guard::Guard>>),
    /// Where the guest says so, for the `Guarded` piece it shares the guard with.
    Control(Arc<Mutex<guard::Guard>>),
}

fn lock(guard: &Mutex<guard::Guard>) -> MutexGuard<'_, guard::Guard> {
    guard.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
struct Segment {
    start: u64,
    len: u64,
    source: Source,
}

#[derive(Debug, Default)]
pub struct Disk {
    /// Sorted by `start`, contiguous from zero.
    segments: Vec<Segment>,
    len: u64,
}

fn refuse(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what)
}

enum Direction {
    DiskToGuest,
    GuestToDisk,
}

/// Opens one image file as a whole disk: an Android sparse image is expanded on the fly and is
/// always read-only, anything else is mapped as it is. Returns the disk and whether it is writable
/// (`writable` asked for, and not a sparse image).
pub fn open_image(path: &std::path::Path, writable: bool) -> io::Result<(Disk, bool)> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(writable)
        .open(path)?;
    if sparse::is_sparse(&mut file)? {
        let mut disk = Disk::default();
        sparse::append(&mut disk, file)?;
        return Ok((disk, false));
    }
    let len = file.metadata()?.len();
    Ok((Disk::from_file(file, len, writable), writable))
}

impl Disk {
    /// A disk backed by the first `len` bytes of one file.
    pub fn from_file(file: File, len: u64, writable: bool) -> Self {
        let mut disk = Self::default();
        disk.push(
            len,
            Source::File {
                file: Arc::new(file),
                offset: 0,
                writable,
            },
        );
        disk
    }

    /// Appends a piece. Zero-length pieces are dropped.
    pub fn push(&mut self, len: u64, source: Source) {
        if len > 0 {
            self.segments.push(Segment {
                start: self.len,
                len,
                source,
            });
            self.len += len;
        }
    }

    /// Appends the control area, `len` bytes, of a `Guarded` piece already in `other`.
    pub fn control_of(other: &Disk, len: u64) -> Disk {
        let mut disk = Self::default();
        if let Some(guard) = other
            .segments
            .iter()
            .find_map(|segment| match &segment.source {
                Source::Guarded(guard) => Some(Arc::clone(guard)),
                _ => None,
            })
        {
            disk.push(len, Source::Control(guard));
        }
        disk
    }

    /// Appends every piece of another disk.
    pub fn append(&mut self, other: Disk) {
        for segment in other.segments {
            self.push(segment.len, segment.source);
        }
    }

    /// Appends zero filler up to the next multiple of `align`.
    pub fn pad_to(&mut self, align: u64) {
        self.push(
            self.len.next_multiple_of(align) - self.len,
            Source::Fill([0; FILL_LEN]),
        );
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    /// Writes the whole disk into `out` as a plain image. Zero-filled pieces are left as holes,
    /// so on a filesystem that keeps sparse files they take no space.
    pub fn write_to(&self, out: &mut File) -> io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        /// Bytes copied per step.
        const COPY_CHUNK: usize = 1 << 20;
        out.set_len(self.len)?;
        let mut buffer = vec![0u8; COPY_CHUNK];
        for segment in &self.segments {
            out.seek(SeekFrom::Start(segment.start))?;
            match &segment.source {
                Source::Fill(pattern) if *pattern == [0; FILL_LEN] => {}
                Source::Fill(pattern) => {
                    let mut left = segment.len;
                    let filled: Vec<u8> =
                        pattern.iter().copied().cycle().take(COPY_CHUNK).collect();
                    while left > 0 {
                        let step = left.min(COPY_CHUNK as u64) as usize;
                        out.write_all(&filled[..step])?;
                        left -= step as u64;
                    }
                }
                Source::Memory(bytes) => out.write_all(bytes)?,
                Source::Guarded(_) | Source::Control(_) => return Err(read_only()),
                Source::File { file, offset, .. } => {
                    let mut left = segment.len;
                    let mut at = *offset;
                    while left > 0 {
                        let step = left.min(COPY_CHUNK as u64) as usize;
                        let mut file: &File = file;
                        file.seek(SeekFrom::Start(at))?;
                        io::Read::read_exact(&mut file, &mut buffer[..step])?;
                        out.write_all(&buffer[..step])?;
                        at += step as u64;
                        left -= step as u64;
                    }
                }
            }
        }
        out.flush()
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Moves the bytes from disk `offset` on between the disk and `buffers`, in order.
    fn transfer(
        &mut self,
        mem: &GuestMemoryMmap,
        buffers: &[GuestBuffer],
        offset: u64,
        direction: &Direction,
    ) -> io::Result<()> {
        let end = buffers
            .iter()
            .try_fold(offset, |end, (_, len)| end.checked_add(*len))
            .filter(|end| *end <= self.len)
            .ok_or_else(|| refuse(crate::copy::DISK_OUT_OF_RANGE))?;
        let mut index = self
            .segments
            .partition_point(|segment| segment.start + segment.len <= offset);
        let mut at = offset;
        let mut left = buffers.iter().copied();
        let mut started = None;
        while at < end {
            let segment = &mut self.segments[index];
            let mut within = at - segment.start;
            let step = (segment.len - within).min(end - at);
            // The buffers, or parts of them, that this piece of the disk fills or is filled from.
            let mut part = Vec::with_capacity(buffers.len());
            let mut wanted = step;
            while wanted > 0
                && let Some((addr, len)) = started.take().or_else(|| left.next())
            {
                let take = wanted.min(len);
                part.push((addr, take));
                wanted -= take;
                if take < len {
                    let rest = addr
                        .checked_add(take)
                        .ok_or_else(|| refuse(crate::copy::DISK_BAD_GUEST_ADDRESS))?;
                    started = Some((rest, len - take));
                }
            }
            if let Source::File {
                file,
                offset,
                writable,
            } = &segment.source
            {
                if matches!(direction, Direction::GuestToDisk) && !writable {
                    return Err(read_only());
                }
                move_file(file, *offset + within, mem, &part, direction)?;
            } else if let Source::Guarded(guard) = &segment.source {
                let mut guard = lock(guard);
                if guard.holding() {
                    for (addr, len) in part {
                        let mut bounce = vec![0; len as usize];
                        match direction {
                            Direction::DiskToGuest => {
                                guard.read(within, &mut bounce)?;
                                mem.write_slice(&bounce, addr).map_err(io::Error::other)?;
                            }
                            Direction::GuestToDisk => {
                                mem.read_slice(&mut bounce, addr)
                                    .map_err(io::Error::other)?;
                                guard.write(within, &bounce)?;
                            }
                        }
                        within += len;
                    }
                } else {
                    move_file(guard.base(), within, mem, &part, direction)?;
                }
            } else {
                for (guest, len) in part {
                    let count =
                        usize::try_from(len).map_err(|_| refuse(crate::copy::DISK_OUT_OF_RANGE))?;
                    move_held(&mut segment.source, within, mem, guest, count, direction)?;
                    within += len;
                }
            }
            at += step;
            index += 1;
        }
        Ok(())
    }

    /// Fills `buffers`, in order, with the bytes from disk `offset` on.
    pub fn read_to_guest(
        &mut self,
        mem: &GuestMemoryMmap,
        buffers: &[GuestBuffer],
        offset: u64,
    ) -> io::Result<()> {
        self.transfer(mem, buffers, offset, &Direction::DiskToGuest)
    }

    /// Copies `buffers`, in order, to the disk from `offset` on.
    pub fn write_from_guest(
        &mut self,
        mem: &GuestMemoryMmap,
        buffers: &[GuestBuffer],
        offset: u64,
    ) -> io::Result<()> {
        self.transfer(mem, buffers, offset, &Direction::GuestToDisk)
    }

    /// Gives the host back the space under `len` bytes at disk `offset`, which the guest no longer
    /// uses: holes are punched in writable files, so the image shrinks on the host. A hint only:
    /// pieces that are not writable files, and file blocks only partly covered, keep their bytes.
    pub fn discard(&mut self, offset: u64, len: u64) -> io::Result<()> {
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= self.len)
            .ok_or_else(|| refuse(crate::copy::DISK_OUT_OF_RANGE))?;
        let first = self
            .segments
            .partition_point(|segment| segment.start + segment.len <= offset);
        for segment in self.segments[first..]
            .iter()
            .take_while(|segment| segment.start < end)
        {
            let held;
            let (file, file_offset) = match &segment.source {
                Source::File {
                    file,
                    offset,
                    writable: true,
                } => (file, *offset),
                Source::Guarded(guard) => {
                    let guard = lock(guard);
                    // A hint, and the image must not change while writes are held.
                    if guard.holding() {
                        continue;
                    }
                    held = Arc::clone(guard.base());
                    (&held, 0)
                }
                _ => continue,
            };
            let from = offset.max(segment.start) - segment.start + file_offset;
            let to = end.min(segment.start + segment.len) - segment.start + file_offset;
            // The host frees whole blocks only, so the range is shrunk to the blocks it covers.
            let (from, to) = (
                from.next_multiple_of(PUNCH_BLOCK),
                to / PUNCH_BLOCK * PUNCH_BLOCK,
            );
            if from < to {
                punch_hole(file, from, to - from)?;
            }
        }
        Ok(())
    }

    /// Asks the host to make every writable file's data durable.
    pub fn flush(&mut self) -> io::Result<()> {
        // Pieces often share one file, and one sync covers them all.
        let mut synced: Vec<*const File> = Vec::new();
        for segment in &self.segments {
            let file = match &segment.source {
                Source::File {
                    file,
                    writable: true,
                    ..
                } => Arc::clone(file),
                // Held writes need no sync: without a commit they are dropped anyway.
                Source::Guarded(guard) => Arc::clone(lock(guard).base()),
                _ => continue,
            };
            if !synced.contains(&Arc::as_ptr(&file)) {
                synced.push(Arc::as_ptr(&file));
                sync(&file)?;
            }
        }
        Ok(())
    }
}

fn read_only() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        crate::copy::DISK_READ_ONLY_AREA,
    )
}

/// Moves `count` bytes between guest memory and a piece that is not a file, `within` bytes into it.
fn move_held(
    source: &mut Source,
    within: u64,
    mem: &GuestMemoryMmap,
    guest: GuestAddress,
    count: usize,
    direction: &Direction,
) -> io::Result<()> {
    match (source, direction) {
        (Source::Memory(bytes), Direction::DiskToGuest) => {
            let from = within as usize;
            mem.write_slice(&bytes[from..from + count], guest)
                .map_err(io::Error::other)
        }
        (Source::Memory(bytes), Direction::GuestToDisk) => {
            let from = within as usize;
            mem.read_slice(&mut bytes[from..from + count], guest)
                .map_err(io::Error::other)
        }
        (Source::Fill(pattern), Direction::DiskToGuest) => {
            // The pattern repeats from the start of the piece, so a read in the middle starts mid-pattern.
            let phase = (within % FILL_LEN as u64) as usize;
            let chunk: Vec<u8> = pattern
                .iter()
                .cycle()
                .skip(phase)
                .take(FILL_CHUNK.min(count))
                .copied()
                .collect();
            let mut done = 0;
            while done < count {
                let take = chunk.len().min(count - done);
                // A chunk is a whole number of patterns unless it is the only one, so each starts in phase.
                let target = guest
                    .checked_add(done as u64)
                    .ok_or_else(|| refuse(crate::copy::DISK_BAD_GUEST_ADDRESS))?;
                mem.write_slice(&chunk[..take], target)
                    .map_err(io::Error::other)?;
                done += take;
            }
            Ok(())
        }
        (Source::Control(guard), Direction::DiskToGuest) => {
            let answer = lock(guard).answer().as_bytes();
            let chunk: Vec<u8> = (within..within + count as u64)
                .map(|at| answer.get(at as usize).copied().unwrap_or(0))
                .collect();
            mem.write_slice(&chunk, guest).map_err(io::Error::other)
        }
        (Source::Control(guard), Direction::GuestToDisk) => {
            // Only the start of the area carries a command.
            if within == 0 {
                let mut text = vec![0; count.min(FILL_CHUNK)];
                mem.read_slice(&mut text, guest).map_err(io::Error::other)?;
                lock(guard).command(&text);
            }
            Ok(())
        }
        (Source::File { .. } | Source::Fill(_) | Source::Guarded(_), _) => Err(read_only()),
    }
}

/// Moves `buffers`, in order, between guest memory and `file` from `offset` on, with as few system
/// calls as the host allows: Linux often spreads one request over a page here and a page there.
#[cfg(unix)]
fn move_file(
    file: &File,
    offset: u64,
    mem: &GuestMemoryMmap,
    buffers: &[GuestBuffer],
    direction: &Direction,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let too_far = |_| refuse(crate::copy::DISK_OUT_OF_RANGE);
    let mut pieces = Vec::with_capacity(buffers.len());
    for &(addr, len) in buffers {
        let len = usize::try_from(len).map_err(too_far)?;
        for slice in mem.get_slices(addr, len) {
            let slice = slice.map_err(io::Error::other)?;
            pieces.push(libc::iovec {
                iov_base: slice.ptr_guard_mut().as_ptr().cast(),
                iov_len: slice.len(),
            });
        }
    }
    let mut offset =
        libc::off_t::try_from(offset).map_err(|_| refuse(crate::copy::DISK_OUT_OF_RANGE))?;
    let mut left = pieces.as_mut_slice();
    while !left.is_empty() {
        let count = left.len().min(IOV_LIMIT) as libc::c_int;
        // SAFETY: the first `count` entries of `left` each cover guest memory `get_slices` checked,
        // which `mem` keeps mapped across the call. The guest may change it meanwhile; only the
        // kernel accesses it here, never through a Rust reference.
        let moved = unsafe {
            match direction {
                Direction::DiskToGuest => {
                    libc::preadv(file.as_raw_fd(), left.as_ptr(), count, offset)
                }
                Direction::GuestToDisk => {
                    libc::pwritev(file.as_raw_fd(), left.as_ptr(), count, offset)
                }
            }
        };
        let Ok(mut moved) = usize::try_from(moved) else {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        };
        if moved == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        offset += moved as libc::off_t;
        // The host may move less than asked: go on from there.
        while let Some(piece) = left.first_mut() {
            if moved < piece.iov_len {
                piece.iov_base = piece.iov_base.wrapping_byte_add(moved);
                piece.iov_len -= moved;
                break;
            }
            moved -= piece.iov_len;
            left = &mut left[1..];
        }
    }
    Ok(())
}

// shortcut: vm-memory reads files straight into guest memory only on Unix, so
// Windows bounces through a buffer; read into the slice directly if disks are slow.
#[cfg(not(unix))]
fn move_file(
    mut file: &File,
    offset: u64,
    mem: &GuestMemoryMmap,
    buffers: &[GuestBuffer],
    direction: &Direction,
) -> io::Result<()> {
    io::Seek::seek(&mut file, io::SeekFrom::Start(offset))?;
    for &(guest, len) in buffers {
        let len = usize::try_from(len).map_err(|_| refuse(crate::copy::DISK_OUT_OF_RANGE))?;
        let mut bounce = vec![0; len];
        match direction {
            Direction::DiskToGuest => {
                io::Read::read_exact(&mut file, &mut bounce)?;
                mem.write_slice(&bounce, guest).map_err(io::Error::other)?;
            }
            Direction::GuestToDisk => {
                mem.read_slice(&mut bounce, guest)
                    .map_err(io::Error::other)?;
                io::Write::write_all(&mut file, &bounce)?;
            }
        }
    }
    Ok(())
}

/// Puts a file's writes on the drive in order. On macOS `sync_data` is `F_FULLFSYNC`, which waits
/// for the drive's cache: 300 guest fsyncs took 2.5 s that way, 0.9 s with a barrier. A barrier
/// keeps write order, so the guest's filesystem stays consistent; only a host crash or power cut
/// can lose the last writes. Where a barrier is refused, the full sync runs.
fn sync(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `fcntl` with `F_BARRIERFSYNC` takes no argument and only reads the open descriptor.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == 0 {
            return Ok(());
        }
    }
    file.sync_data()
}

/// Marks `file` so that what is never written takes no space. Only Windows needs telling.
pub fn make_sparse(file: &File) -> io::Result<()> {
    #[cfg(windows)]
    {
        control(
            file,
            windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE,
            &[],
        )
        .or_else(unless_unsupported)?;
    }
    #[cfg(not(windows))]
    let _ = file;
    Ok(())
}

/// Frees `len` bytes of `file` at `offset` (both whole `PUNCH_BLOCK`s); they read as zeros after,
/// and the file keeps its length.
fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<()> {
    #[cfg(unix)]
    let (offset, len) = {
        let too_far = |_| refuse(crate::copy::DISK_OUT_OF_RANGE);
        (
            libc::off_t::try_from(offset).map_err(too_far)?,
            libc::off_t::try_from(len).map_err(too_far)?,
        )
    };
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let hole = libc::fpunchhole_t {
            fp_flags: 0,
            reserved: 0,
            fp_offset: offset,
            fp_length: len,
        };
        // SAFETY: `F_PUNCHHOLE` reads one `fpunchhole_t`, which lives across the call.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &hole) } != 0 {
            return unless_unsupported(io::Error::last_os_error());
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
        // SAFETY: `fallocate` only acts on the open descriptor; no memory is passed.
        if unsafe { libc::fallocate(file.as_raw_fd(), mode, offset, len) } != 0 {
            return unless_unsupported(io::Error::last_os_error());
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Ioctl::{
            FILE_ZERO_DATA_INFORMATION, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA,
        };
        let too_far = |_| refuse(crate::copy::DISK_OUT_OF_RANGE);
        let range = FILE_ZERO_DATA_INFORMATION {
            FileOffset: i64::try_from(offset).map_err(too_far)?,
            BeyondFinalZero: i64::try_from(offset.saturating_add(len)).map_err(too_far)?,
        };
        // Zeroing frees space only in a file marked sparse; marking it again does nothing.
        if let Err(err) = control(file, FSCTL_SET_SPARSE, &[])
            .and_then(|()| control(file, FSCTL_SET_ZERO_DATA, as_bytes(&range)))
        {
            return unless_unsupported(err);
        }
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        windows
    )))]
    let _ = (file, offset, len);
    Ok(())
}

#[cfg(windows)]
fn as_bytes(range: &windows_sys::Win32::System::Ioctl::FILE_ZERO_DATA_INFORMATION) -> &[u8] {
    // SAFETY: the struct is two `i64`s with no padding, borrowed for as long as the slice.
    unsafe { std::slice::from_raw_parts(std::ptr::from_ref(range).cast(), size_of_val(range)) }
}

/// A file system control request that takes `input` and returns nothing.
#[cfg(windows)]
fn control(file: &File, code: u32, input: &[u8]) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let mut returned = 0;
    // SAFETY: the handle is open, `input` lives across the call with the length given, there is
    // no output buffer, and `returned` is there as a call without `OVERLAPPED` requires.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input.as_ptr().cast(),
            input.len() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// FAT and some network shares have no sparse files; they keep the space, as below.
#[cfg(windows)]
fn unless_unsupported(error: io::Error) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED};
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED) => Ok(()),
        _ => Err(error),
    }
}

/// A host filesystem that cannot punch holes (HFS+, exFAT, some network shares) keeps the space;
/// a discard is only a hint, so that is no error for the guest, which would log every one.
#[cfg(unix)]
fn unless_unsupported(error: io::Error) -> io::Result<()> {
    match error.raw_os_error() {
        // Linux gives ENOTSUP and EOPNOTSUPP one value, macOS two.
        Some(code) if [libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOSYS].contains(&code) => Ok(()),
        _ => Err(error),
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::fs::File;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A scratch file with the given contents, deleted on drop.
    pub struct TempFile(pub PathBuf);

    impl TempFile {
        pub fn new(contents: &[u8]) -> Self {
            let name = format!(
                "emu-disk-{}-{}.img",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            );
            let path = std::env::temp_dir().join(name);
            File::create(&path).unwrap().write_all(contents).unwrap();
            Self(path)
        }

        pub fn open(&self, writable: bool) -> File {
            File::options()
                .read(true)
                .write(writable)
                .open(&self.0)
                .unwrap()
        }

        pub fn contents(&self) -> Vec<u8> {
            std::fs::read(&self.0).unwrap()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::TempFile;
    use super::*;

    const MEM_SIZE: usize = 1 << 20;
    const BUFFER: GuestAddress = GuestAddress(0x1000);

    fn memory() -> GuestMemoryMmap {
        GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEM_SIZE)]).unwrap()
    }

    fn read(
        disk: &mut Disk,
        mem: &GuestMemoryMmap,
        offset: u64,
        len: usize,
    ) -> io::Result<Vec<u8>> {
        disk.read_to_guest(mem, &[(BUFFER, len as u64)], offset)?;
        let mut bytes = vec![0; len];
        mem.read_slice(&mut bytes, BUFFER).unwrap();
        Ok(bytes)
    }

    fn write(disk: &mut Disk, mem: &GuestMemoryMmap, offset: u64, bytes: &[u8]) -> io::Result<()> {
        mem.write_slice(bytes, BUFFER).unwrap();
        disk.write_from_guest(mem, &[(BUFFER, bytes.len() as u64)], offset)
    }

    /// file A (bytes 100..110 of it), memory, a patterned fill, then read-only file B.
    fn patchwork(a: &TempFile, b: &TempFile) -> Disk {
        let mut disk = Disk::default();
        disk.push(
            10,
            Source::File {
                file: Arc::new(a.open(true)),
                offset: 100,
                writable: true,
            },
        );
        disk.push(4, Source::Memory(vec![0xa1, 0xa2, 0xa3, 0xa4]));
        disk.push(0, Source::Memory(Vec::new()));
        disk.push(6, Source::Fill([1, 2, 3, 4]));
        disk.push(
            8,
            Source::File {
                file: Arc::new(b.open(false)),
                offset: 0,
                writable: false,
            },
        );
        disk
    }

    #[test]
    fn a_read_across_every_kind_of_piece_returns_the_stitched_bytes() {
        let a = TempFile::new(&(0..=255u8).collect::<Vec<_>>());
        let b = TempFile::new(b"readonly");
        let mut disk = patchwork(&a, &b);
        let mem = memory();
        assert_eq!(disk.len(), 28);
        let all = read(&mut disk, &mem, 0, 28).unwrap();
        assert_eq!(&all[..10], (100..110u8).collect::<Vec<_>>());
        assert_eq!(&all[10..14], [0xa1, 0xa2, 0xa3, 0xa4]);
        assert_eq!(&all[14..20], [1, 2, 3, 4, 1, 2]);
        assert_eq!(&all[20..], b"readonly");
        // Starting in the middle of a piece, and in the middle of the fill pattern.
        assert_eq!(read(&mut disk, &mem, 8, 4).unwrap(), [108, 109, 0xa1, 0xa2]);
        assert_eq!(read(&mut disk, &mem, 15, 4).unwrap(), [2, 3, 4, 1]);
    }

    #[test]
    fn long_fill_keeps_its_phase_across_chunks() {
        let mut disk = Disk::default();
        disk.push(3 * FILL_CHUNK as u64 + 2, Source::Fill([9, 8, 7, 6]));
        let mem = memory();
        let bytes = read(&mut disk, &mem, 1, 2 * FILL_CHUNK + 5).unwrap();
        let expected: Vec<u8> = [9u8, 8, 7, 6]
            .iter()
            .cycle()
            .skip(1)
            .take(bytes.len())
            .copied()
            .collect();
        assert_eq!(bytes, expected);
    }

    #[test]
    fn writes_land_in_writable_pieces_and_are_refused_elsewhere() {
        let a = TempFile::new(&[0u8; 256]);
        let b = TempFile::new(b"readonly");
        let mut disk = patchwork(&a, &b);
        let mem = memory();
        // Spanning the writable file and the memory piece.
        write(&mut disk, &mem, 8, &[0x11, 0x22, 0x33, 0x44]).unwrap();
        disk.flush().unwrap();
        assert_eq!(&a.contents()[108..110], [0x11, 0x22]);
        assert_eq!(
            read(&mut disk, &mem, 10, 4).unwrap(),
            [0x33, 0x44, 0xa3, 0xa4]
        );
        // Filler and read-only files reject writes and keep their contents.
        assert!(write(&mut disk, &mem, 14, &[0xff]).is_err());
        assert!(write(&mut disk, &mem, 20, &[0xff]).is_err());
        assert_eq!(b.contents(), b"readonly");
    }

    #[test]
    fn accesses_outside_the_disk_or_guest_memory_are_refused() {
        let a = TempFile::new(&[0u8; 256]);
        let b = TempFile::new(b"readonly");
        let mut disk = patchwork(&a, &b);
        let mem = memory();
        assert!(read(&mut disk, &mem, 28, 1).is_err());
        assert!(read(&mut disk, &mem, 20, 9).is_err());
        assert!(disk.read_to_guest(&mem, &[(BUFFER, 2)], u64::MAX).is_err());
        assert!(
            disk.read_to_guest(&mem, &[(GuestAddress(MEM_SIZE as u64), 4)], 0)
                .is_err()
        );
        assert!(
            read(&mut disk, &mem, 28, 0).is_ok(),
            "an empty read at the very end is fine"
        );
    }

    #[test]
    fn scattered_buffers_are_filled_and_written_in_order_across_pieces() {
        /// More than the host takes in one call (`IOV_MAX`, 1024).
        const COUNT: usize = 1500;
        const LEN: usize = 7;
        let total = COUNT * LEN;
        let first = 4001;
        let contents: Vec<u8> = (0..total).map(|i| (i % 253) as u8).collect();
        let a = TempFile::new(&contents[..first]);
        let b = TempFile::new(&contents[first..]);
        let mut disk = Disk::from_file(a.open(true), first as u64, true);
        disk.append(Disk::from_file(b.open(true), (total - first) as u64, true));
        let mem = memory();
        // Highest address first, with gaps, so nothing works by accident of being contiguous.
        let buffers: Vec<GuestBuffer> = (0..COUNT)
            .rev()
            .map(|i| (GuestAddress((i * 2 * LEN) as u64), LEN as u64))
            .collect();
        disk.read_to_guest(&mem, &buffers, 0).unwrap();
        for (nth, (addr, _)) in buffers.iter().enumerate() {
            let mut got = [0u8; LEN];
            mem.read_slice(&mut got, *addr).unwrap();
            assert_eq!(got, contents[nth * LEN..][..LEN], "buffer {nth}");
            mem.write_slice(&got.map(|byte| !byte), *addr).unwrap();
        }
        disk.write_from_guest(&mem, &buffers, 0).unwrap();
        let written: Vec<u8> = contents.iter().map(|byte| !byte).collect();
        assert_eq!([a.contents(), b.contents()].concat(), written);
    }

    #[test]
    fn a_file_shorter_than_its_piece_is_an_error_not_an_endless_read() {
        let a = TempFile::new(&[1; 100]);
        let mut disk = Disk::from_file(a.open(true), 200, true);
        let error = read(&mut disk, &memory(), 50, 100).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn padding_rounds_the_length_up() {
        let mut disk = Disk::default();
        disk.push(5, Source::Memory(vec![1; 5]));
        disk.pad_to(8);
        assert_eq!(disk.len(), 8);
        disk.pad_to(8);
        assert_eq!(disk.len(), 8);
        assert!(!disk.is_empty() && Disk::default().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_filesystem_without_holes_is_no_error_but_a_failing_disk_is() {
        for code in [libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOSYS] {
            assert!(unless_unsupported(io::Error::from_raw_os_error(code)).is_ok());
        }
        assert!(unless_unsupported(io::Error::from_raw_os_error(libc::EIO)).is_err());
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[test]
    fn discard_frees_only_whole_blocks_of_writable_files_and_keeps_every_other_byte() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        const BLOCK: usize = PUNCH_BLOCK as usize;
        const MEMORY_LEN: u64 = 1000;
        const A_AT: u64 = PUNCH_BLOCK + 512;
        const A_LEN: u64 = 10 * PUNCH_BLOCK;
        let bytes = |len: usize, seed: u8| -> Vec<u8> {
            (0..len).map(|i| (i % 251) as u8 ^ seed | 1).collect()
        };
        let a = TempFile::new(&bytes(16 * BLOCK, 0x5a));
        let b = TempFile::new(&bytes(2 * BLOCK, 0x33));
        let a_file = a.open(true);
        a_file.sync_all().unwrap();
        #[cfg(unix)]
        let blocks_before = a_file.metadata().unwrap().blocks();
        let mut disk = Disk::default();
        disk.push(MEMORY_LEN, Source::Memory(vec![7; MEMORY_LEN as usize]));
        disk.push(
            A_LEN,
            Source::File {
                file: Arc::new(a_file),
                offset: A_AT,
                writable: true,
            },
        );
        disk.push(
            2 * PUNCH_BLOCK,
            Source::File {
                file: Arc::new(b.open(false)),
                offset: 0,
                writable: false,
            },
        );
        let start = MEMORY_LEN / 2;
        let end = MEMORY_LEN + A_LEN + PUNCH_BLOCK;
        disk.discard(start, end - start).unwrap();
        assert!(disk.discard(start, disk.len()).is_err());

        // The covered file range is 4608 + 0 .. 4608 + 40960: blocks 2..11 are whole inside it.
        let mut expected = bytes(16 * BLOCK, 0x5a);
        expected[2 * BLOCK..11 * BLOCK].fill(0);
        assert_eq!(a.contents(), expected);
        assert_eq!(b.contents(), bytes(2 * BLOCK, 0x33));
        let mem = memory();
        assert_eq!(
            read(&mut disk, &mem, 0, MEMORY_LEN as usize).unwrap(),
            vec![7; 1000]
        );
        #[cfg(unix)]
        assert!(a.open(false).metadata().unwrap().blocks() < blocks_before);
    }
}
