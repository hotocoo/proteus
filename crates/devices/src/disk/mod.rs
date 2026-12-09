//! A disk as the guest sees it: a run of bytes stitched together from files, memory and filler.
//!
//! One plain file is the simple case. The same type also presents several image files as the partitions
//! of one GPT disk, and maps an Android sparse image in place, without copying either.

use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::sync::Arc;

use vm_memory::{Address, Bytes, GuestAddress, GuestMemoryMmap};

pub mod gpt;
pub mod sparse;

/// Width of a fill pattern, as Android's sparse format defines it.
pub const FILL_LEN: usize = 4;
/// How much filler is written to the guest per step.
const FILL_CHUNK: usize = 4096;
/// The block size host filesystems free space in (APFS, ext4 and XFS all use 4 KiB): a punched
/// hole must start and end on it.
pub const PUNCH_BLOCK: u64 = 4096;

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

    fn transfer(
        &mut self,
        mem: &GuestMemoryMmap,
        addr: GuestAddress,
        offset: u64,
        len: u64,
        direction: &Direction,
    ) -> io::Result<()> {
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= self.len)
            .ok_or_else(|| refuse(crate::copy::DISK_OUT_OF_RANGE))?;
        let mut index = self
            .segments
            .partition_point(|segment| segment.start + segment.len <= offset);
        let mut at = offset;
        while at < end {
            let segment = &mut self.segments[index];
            let within = at - segment.start;
            let step = (segment.len - within).min(end - at);
            let guest = addr
                .checked_add(at - offset)
                .ok_or_else(|| refuse(crate::copy::DISK_BAD_GUEST_ADDRESS))?;
            let count =
                usize::try_from(step).map_err(|_| refuse(crate::copy::DISK_OUT_OF_RANGE))?;
            match (&mut segment.source, direction) {
                (Source::File { file, offset, .. }, Direction::DiskToGuest) => {
                    let mut file: &File = file;
                    file.seek(SeekFrom::Start(*offset + within))?;
                    #[cfg(unix)]
                    mem.read_exact_volatile_from(guest, &mut file, count)
                        .map_err(io::Error::other)?;
                    // shortcut: vm-memory reads files straight into guest memory only on Unix, so
                    // Windows bounces through a buffer; read into the slice directly if disks are slow.
                    #[cfg(not(unix))]
                    {
                        let mut bounce = vec![0; count];
                        io::Read::read_exact(&mut file, &mut bounce)?;
                        mem.write_slice(&bounce, guest).map_err(io::Error::other)?;
                    }
                }
                (
                    Source::File {
                        file,
                        offset,
                        writable: true,
                    },
                    Direction::GuestToDisk,
                ) => {
                    let mut file: &File = file;
                    file.seek(SeekFrom::Start(*offset + within))?;
                    #[cfg(unix)]
                    mem.write_all_volatile_to(guest, &mut file, count)
                        .map_err(io::Error::other)?;
                    #[cfg(not(unix))]
                    {
                        let mut bounce = vec![0; count];
                        mem.read_slice(&mut bounce, guest)
                            .map_err(io::Error::other)?;
                        io::Write::write_all(&mut file, &bounce)?;
                    }
                }
                (Source::Memory(bytes), Direction::DiskToGuest) => {
                    let from = within as usize;
                    mem.write_slice(&bytes[from..from + count], guest)
                        .map_err(io::Error::other)?;
                }
                (Source::Memory(bytes), Direction::GuestToDisk) => {
                    let from = within as usize;
                    mem.read_slice(&mut bytes[from..from + count], guest)
                        .map_err(io::Error::other)?;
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
                }
                (
                    Source::File {
                        writable: false, ..
                    }
                    | Source::Fill(_),
                    Direction::GuestToDisk,
                ) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        crate::copy::DISK_READ_ONLY_AREA,
                    ));
                }
            }
            at += step;
            index += 1;
        }
        Ok(())
    }

    /// Copies `len` bytes at disk `offset` into guest memory at `addr`.
    pub fn read_to_guest(
        &mut self,
        mem: &GuestMemoryMmap,
        addr: GuestAddress,
        offset: u64,
        len: u64,
    ) -> io::Result<()> {
        self.transfer(mem, addr, offset, len, &Direction::DiskToGuest)
    }

    /// Copies `len` bytes of guest memory at `addr` to disk `offset`.
    pub fn write_from_guest(
        &mut self,
        mem: &GuestMemoryMmap,
        addr: GuestAddress,
        offset: u64,
        len: u64,
    ) -> io::Result<()> {
        self.transfer(mem, addr, offset, len, &Direction::GuestToDisk)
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
            let Source::File {
                file,
                offset: file_offset,
                writable: true,
            } = &segment.source
            else {
                continue;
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
            if let Source::File {
                file,
                writable: true,
                ..
            } = &segment.source
                && !synced.contains(&Arc::as_ptr(file))
            {
                synced.push(Arc::as_ptr(file));
                sync(file)?;
            }
        }
        Ok(())
    }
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
    // shortcut: Windows keeps discarded space (no sparse-file punch yet); add
    // FSCTL_SET_ZERO_DATA on a sparse file if Windows hosts need it.
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
    let _ = (file, offset, len);
    Ok(())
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
        disk.read_to_guest(mem, BUFFER, offset, len as u64)?;
        let mut bytes = vec![0; len];
        mem.read_slice(&mut bytes, BUFFER).unwrap();
        Ok(bytes)
    }

    fn write(disk: &mut Disk, mem: &GuestMemoryMmap, offset: u64, bytes: &[u8]) -> io::Result<()> {
        mem.write_slice(bytes, BUFFER).unwrap();
        disk.write_from_guest(mem, BUFFER, offset, bytes.len() as u64)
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
        assert!(disk.read_to_guest(&mem, BUFFER, u64::MAX, 2).is_err());
        assert!(
            disk.read_to_guest(&mem, GuestAddress(MEM_SIZE as u64), 0, 4)
                .is_err()
        );
        assert!(
            read(&mut disk, &mem, 28, 0).is_ok(),
            "an empty read at the very end is fine"
        );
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

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn discard_frees_only_whole_blocks_of_writable_files_and_keeps_every_other_byte() {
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
        assert!(a.open(false).metadata().unwrap().blocks() < blocks_before);
    }
}
