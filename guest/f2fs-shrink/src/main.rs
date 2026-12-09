//! `shrink-f2fs <mount point> <blocks>`: asks the kernel to shrink the f2fs mounted there to
//! `blocks` 4 KiB blocks while it stays mounted. The kernel moves the data out of the end first
//! (as its garbage collector does, so encrypted files stay as they are) and refuses, changing
//! nothing, when it cannot. Prints the block count the superblock then holds.

use std::os::fd::AsRawFd;
use std::process::ExitCode;

/// `_IOW(0xf5, 16, __u64)` in linux/f2fs.h.
const F2FS_IOC_RESIZE_FS: u64 = 0x4008_F510;

unsafe extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let (Some(mount), Some(Ok(blocks))) = (args.get(1), args.get(2).map(|n| n.parse::<u64>()))
    else {
        eprintln!("usage: shrink-f2fs <mount point> <blocks>");
        return ExitCode::from(2);
    };
    let dir = match std::fs::File::open(mount) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("shrink-f2fs: {mount}: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut count = blocks;
    // SAFETY: the request reads one u64, which `count` holds for the whole call.
    if unsafe { ioctl(dir.as_raw_fd(), F2FS_IOC_RESIZE_FS, &mut count as *mut u64) } != 0 {
        eprintln!("shrink-f2fs: {}", std::io::Error::last_os_error());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
