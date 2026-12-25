//! Named instances: several emulators, each with its own data and control socket.
//!
//! An instance is a folder `instances/<name>/` under the emulator's home folder, holding the
//! options it was created with (`args`, one per line), its Android data (`data/`) and, while it
//! runs, its control socket (`ctl.sock`). System and vendor images are read from wherever the
//! options point, read-only, so instances share them. Each running instance gets the next free adb
//! port.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::config::{
    GROW_SIDE_FILE, INSTANCE_CLONE_CHUNK, INSTANCE_CLONE_MARGIN, INSTANCE_CLONE_PREFIX,
    INSTANCE_GONE_PREFIX, INSTANCE_NAME_MAX, INSTANCES_DIR, PROTEUS_HOME_VARIABLE, SOCKET_PATH_MAX,
    home_default,
};
use crate::copy;

mod points;
pub use points::{Point, drop_point, go_back, point_cost, point_count, points, save_point};

const ARGS_FILE: &str = "args";
const DATA_DIR: &str = "data";
/// Follows `data` in the name a wiped data folder is moved to, then the process's number.
const TRASH_SUFFIX: &str = ".trash-";
const SOCKET_FILE: &str = "ctl.sock";
/// What an instance started from the launcher printed in its latest run.
const LOG_FILE: &str = "log";
/// What the running emulator says about itself; see `trouble`.
const STATE_FILE: &str = "state";
/// Options an instance sets for itself; they cannot be given when it is created.
const OWN_OPTIONS: [&str; 2] = ["--data-dir", "--ctl"];
const YES: &str = "y";
/// Options whose value is a file or folder. They are made absolute when an instance is created, so
/// that it starts the same from any folder.
const PATH_OPTIONS: [&str; 11] = [
    "--kernel",
    "--initrd",
    "--android",
    "--disk",
    "--ro-disk",
    "--keymap",
    "--keymap-dir",
    "--frame-dump",
    "--logcat",
    "--blocklist",
    "--allowlist",
];
/// `--sync` names an instance or a socket; only a socket that exists is a path.
const SYNC_OPTION: &str = "--sync";
const ADB_PORT_OPTION: &str = "--adb-port";
/// Ends the name of the file a write goes to before it replaces the real one.
const PARTIAL_SUFFIX: &str = ".partial";

/// Whether `target`, looked for from `cwd`, is something that exists: the one rule for telling a
/// socket path from an instance name.
fn names_a_path(cwd: &Path, target: &Path) -> bool {
    cwd.join(target).exists()
}

/// Where `path` is written first, beside it.
pub fn partial(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(PARTIAL_SUFFIX);
    name.into()
}

/// Writes `bytes` to `path` so that it is either all there or what it was: to a file beside it
/// first, then moved over it.
pub fn write_atomic(path: &Path, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    let partial = partial(path);
    // Synced before the move: after a power cut the move can survive while unsynced bytes do not.
    std::fs::File::create(&partial)
        .and_then(|mut file| {
            io::Write::write_all(&mut file, bytes.as_ref())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&partial, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&partial);
        })
}

/// `args` with every path-valued option's relative value made relative to `cwd` instead.
fn absolute(args: &[String], cwd: &Path) -> Vec<String> {
    let fix = |value: &str| cwd.join(value).to_string_lossy().into_owned();
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (option, inline) = match arg.split_once('=') {
            Some((option, value)) if option.starts_with("--") => (option, Some(value)),
            _ => (arg.as_str(), None),
        };
        let is_path = |value: &str| {
            let relative = Path::new(value).is_relative();
            relative
                && (PATH_OPTIONS.contains(&option)
                    || (option == SYNC_OPTION && names_a_path(cwd, Path::new(value))))
        };
        match inline {
            Some(value) if is_path(value) => out.push(format!("{option}={}", fix(value))),
            Some(_) => out.push(arg.clone()),
            None => {
                out.push(arg.clone());
                let takes_path = PATH_OPTIONS.contains(&option) || option == SYNC_OPTION;
                if let Some(value) = takes_path.then(|| iter.next()).flatten() {
                    out.push(if is_path(value) {
                        fix(value)
                    } else {
                        value.clone()
                    });
                }
            }
        }
    }
    out
}

/// The folder all instances live in.
pub fn root() -> io::Result<PathBuf> {
    let home = std::env::var_os(PROTEUS_HOME_VARIABLE).map(PathBuf::from);
    let home = home.or_else(home_default);
    let home =
        home.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, copy::INSTANCE_NO_HOME))?;
    Ok(home.join(INSTANCES_DIR))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= INSTANCE_NAME_MAX
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The folder of the instance called `name` under `root`.
fn folder(root: &Path, name: &str) -> io::Result<PathBuf> {
    if !valid_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            copy::INSTANCE_BAD_NAME,
        ));
    }
    Ok(root.join(name))
}

/// Where an instance started from the launcher writes what it prints; replaced at each start.
pub fn log(root: &Path, name: &str) -> io::Result<PathBuf> {
    Ok(folder(root, name)?.join(LOG_FILE))
}

/// The control socket of an instance.
pub fn state(root: &Path, name: &str) -> io::Result<PathBuf> {
    Ok(folder(root, name)?.join(STATE_FILE))
}

pub fn socket(root: &Path, name: &str) -> io::Result<PathBuf> {
    Ok(folder(root, name)?.join(SOCKET_FILE))
}

/// What `proteus ctl <target>` means: the socket of an instance with that name, if there is one and
/// `target` is not a path itself; otherwise `target` as a socket path.
pub fn resolve(target: &Path) -> PathBuf {
    let name = target.to_str().filter(|name| valid_name(name));
    let named = name.and_then(|name| {
        let root = root().ok()?;
        folder(&root, name).ok().filter(|dir| dir.is_dir())?;
        socket(&root, name).ok()
    });
    match named {
        Some(socket) if !names_a_path(Path::new(""), target) => socket,
        _ => target.to_owned(),
    }
}

/// Whether an instance is running: something answers on its socket.
pub fn running(socket: &Path) -> bool {
    #[cfg(unix)]
    use std::os::unix::net::UnixStream;
    #[cfg(windows)]
    use uds_windows::UnixStream;
    UnixStream::connect(socket).is_ok()
}

/// Makes a new instance that starts with `args`, whose relative paths are relative to `cwd`.
pub fn create(root: &Path, name: &str, args: &[String], cwd: &Path) -> io::Result<()> {
    let dir = folder(root, name)?;
    let args = &absolute(args, cwd);
    check_args(args)?;
    check_socket_length(root, name)?;
    std::fs::create_dir_all(root)?;
    // Fails if it exists, so an instance is never overwritten.
    std::fs::create_dir(&dir).map_err(|err| match err.kind() {
        io::ErrorKind::AlreadyExists => io::Error::new(err.kind(), copy::INSTANCE_EXISTS),
        _ => err,
    })?;
    let mut text = args.join("\n");
    text.push('\n');
    let written = write_atomic(&dir.join(ARGS_FILE), text);
    if written.is_err() {
        // Nothing of it is kept, so that the name is free to try again.
        let _ = std::fs::remove_dir(&dir);
    }
    written
}

/// The socket's path has to fit the system's limit, which is short.
fn check_socket_length(root: &Path, name: &str) -> io::Result<()> {
    if socket(root, name)?.as_os_str().len() > SOCKET_PATH_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            copy::INSTANCE_PATH_TOO_LONG,
        ));
    }
    Ok(())
}

/// The folder of the instance called `name`, where it keeps its data and the panel its files.
pub fn dir(root: &Path, name: &str) -> io::Result<PathBuf> {
    folder(root, name)
}

/// The options an instance was created with, or last saved with.
pub fn args(root: &Path, name: &str) -> io::Result<Vec<String>> {
    let dir = folder(root, name)?;
    // While someone else is finishing it, what is there is read.
    let _ = points::settle(&dir);
    let text = std::fs::read_to_string(dir.join(ARGS_FILE)).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => io::Error::new(err.kind(), copy::INSTANCE_UNKNOWN),
        _ => err,
    })?;
    Ok(text.lines().map(str::to_owned).collect())
}

/// Saves new options for an instance that exists; it starts with them next time.
pub fn set_args(root: &Path, name: &str, args: &[String]) -> io::Result<()> {
    let dir = folder(root, name)?;
    if !dir.join(ARGS_FILE).is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            copy::INSTANCE_UNKNOWN,
        ));
    }
    check_args(args)?;
    points::settle(&dir)?;
    let mut text = args.join("\n");
    text.push('\n');
    write_atomic(&dir.join(ARGS_FILE), text)
}

/// Refuses options an instance cannot keep: its own, and any with a line break.
fn check_args(args: &[String]) -> io::Result<()> {
    if args.iter().any(|arg| OWN_OPTIONS.contains(&arg.as_str())) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            copy::INSTANCE_OWN_OPTIONS,
        ));
    }
    if args.iter().any(|arg| arg.contains('\n')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            copy::INSTANCE_BAD_ARGUMENT,
        ));
    }
    Ok(())
}

/// Whether the instance has its own copy of the system (`android::has_own_system`).
pub fn has_own_system(root: &Path, name: &str) -> bool {
    folder(root, name).is_ok_and(|dir| crate::android::has_own_system(&dir.join(DATA_DIR)))
}

/// The size of an instance's Android data partition as it is now, if it has been made.
pub fn userdata_bytes(root: &Path, name: &str) -> Option<u64> {
    let file = folder(root, name)
        .ok()?
        .join(DATA_DIR)
        .join(crate::android::USERDATA_FILE);
    std::fs::metadata(file).ok().map(|meta| meta.len())
}

/// Bytes the host can give an instance's Android data: what its data disk holds on the host now
/// plus the free space of the disk it is on. `None` where the host does not say.
pub fn storage_room(root: &Path, name: &str) -> Option<u64> {
    let dir = folder(root, name).ok()?;
    let disk = dir.join(DATA_DIR).join(crate::android::USERDATA_FILE);
    let held = std::fs::metadata(&disk).map_or(0, |meta| held_bytes(&disk, &meta));
    Some(held.saturating_add(free_bytes(&dir)?))
}

/// The bytes a file takes on the host's disk: a sparse disk image only holds what was written.
fn held_bytes(path: &Path, meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        meta.blocks().saturating_mul(STAT_BLOCK)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut high = 0;
        // SAFETY: `wide` is NUL-terminated and `high` is written by the call.
        let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
        // All ones is the failure value, and no file here is that large.
        if low == u32::MAX {
            return meta.len();
        }
        u64::from(high) << 32 | u64::from(low)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        meta.len()
    }
}
/// The unit `st_blocks` counts in, whatever the filesystem's own block size.
#[cfg(unix)]
const STAT_BLOCK: u64 = 512;

/// Free bytes an unprivileged user can write on the disk holding `dir`.
pub(crate) fn free_bytes(dir: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `path` is a NUL-terminated string and `stat` is written by a successful call.
        if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: the call succeeded, so `stat` is filled in.
        let stat = unsafe { stat.assume_init() };
        #[allow(clippy::useless_conversion)] // the field types differ between platforms
        Some(u64::from(stat.f_bavail).saturating_mul(u64::from(stat.f_frsize)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        let mut free = 0;
        // SAFETY: `path` is NUL-terminated, `free` is written by the call, and the two totals
        // are not asked for.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                path.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(free)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
        None
    }
}

/// Deletes a stopped instance's Android data, so it next starts as a new phone. Its options stay.
pub fn wipe_data(root: &Path, name: &str) -> io::Result<()> {
    let dir = folder(root, name)?;
    check_idle(&dir)?;
    // What an earlier wipe cut short left behind goes first.
    let left = format!("{DATA_DIR}{TRASH_SUFFIX}");
    for entry in std::fs::read_dir(&dir)?.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&left) {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    // Renamed first, which is one step: a wipe cut short leaves the data gone, not half of it.
    let trash = dir.join(format!("{left}{}", std::process::id()));
    match std::fs::rename(dir.join(DATA_DIR), &trash) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
        Ok(()) => std::fs::remove_dir_all(trash),
    }
}

/// The arguments that start an instance: the ones it was created with, its own data folder and
/// socket, then `extra`.
pub fn start_args(root: &Path, name: &str, extra: &[OsString]) -> io::Result<Vec<OsString>> {
    let dir = folder(root, name)?;
    points::settle(&dir)?;
    let text = std::fs::read_to_string(dir.join(ARGS_FILE)).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => io::Error::new(err.kind(), copy::INSTANCE_UNKNOWN),
        _ => err,
    })?;
    let mut args: Vec<OsString> = text.lines().map(OsString::from).collect();
    args.extend([
        OWN_OPTIONS[0].into(),
        dir.join(DATA_DIR).into(),
        OWN_OPTIONS[1].into(),
        dir.join(SOCKET_FILE).into(),
    ]);
    args.extend(extra.iter().cloned());
    Ok(args)
}

/// The instances there are, by name, and whether each is running.
pub fn list(root: &Path) -> io::Result<Vec<(String, bool)>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if valid_name(&name) && entry.path().join(ARGS_FILE).is_file() {
            let up = running(&entry.path().join(SOCKET_FILE));
            found.push((name, up));
        }
    }
    found.sort();
    Ok(found)
}

/// Whether a typed answer confirms a deletion.
pub(crate) fn says_yes(reply: &str) -> bool {
    reply.trim().eq_ignore_ascii_case(YES)
}

/// Deletes an instance and its Android data, for good. Asks on `ask`/`answer` first unless
/// `confirmed`. A running instance is not deleted.
pub fn remove(
    root: &Path,
    name: &str,
    confirmed: bool,
    ask: &mut dyn Write,
    answer: &mut dyn BufRead,
) -> io::Result<bool> {
    let dir = folder(root, name)?;
    if !dir.join(ARGS_FILE).is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            copy::INSTANCE_UNKNOWN,
        ));
    }
    check_idle(&dir)?;
    if !confirmed {
        write!(ask, "{}", copy::instance_confirm_delete(name))?;
        ask.flush()?;
        let mut reply = String::new();
        answer.read_line(&mut reply)?;
        if !says_yes(&reply) {
            return Ok(false);
        }
    }
    // Again: it may have been started or a copy of it begun while the question waited.
    check_idle(&dir)?;
    drop_leftovers(root);
    // Renamed first, which is one step: cut short, no half of it keeps the name taken.
    let gone = root.join(format!("{INSTANCE_GONE_PREFIX}{name}"));
    std::fs::rename(&dir, &gone)?;
    std::fs::remove_dir_all(gone)?;
    Ok(true)
}

/// Refuses an instance that runs, or whose data something else holds (a copy being made of it).
fn check_idle(dir: &Path) -> io::Result<()> {
    if running(&dir.join(SOCKET_FILE)) {
        return Err(io::Error::other(copy::INSTANCE_RUNNING));
    }
    points::settle(dir)?;
    let data = dir.join(DATA_DIR);
    if data.is_dir() {
        // Only asked, not kept: Windows cannot rename or delete around an open file.
        drop(claim(&data)?);
    }
    Ok(())
}

fn claim(data: &Path) -> io::Result<Option<File>> {
    crate::android::claim_data(data).map_err(|err| match err {
        crate::VmmError::File { source, .. } => source,
        _ => io::Error::other(copy::INSTANCE_BUSY),
    })
}

/// Makes the instance `to` a copy of the stopped instance `from`: its options and everything in
/// its folder, apps, logins and settings included. `from` is only read, and is held so that it
/// cannot start meanwhile. `to` appears only once the copy is whole.
pub fn clone(root: &Path, from: &str, to: &str) -> io::Result<()> {
    let from = &on_disk(root, from)?;
    let (source, target) = (folder(root, from)?, folder(root, to)?);
    check_socket_length(root, to)?;
    points::settle(&source)?;
    let saved = args(root, from)?;
    let exists = || io::Error::new(io::ErrorKind::AlreadyExists, copy::INSTANCE_EXISTS);
    if target.exists() {
        return Err(exists());
    }
    // Both folders are made if missing, only to hold the lock a starting emulator asks for.
    std::fs::create_dir_all(source.join(DATA_DIR))?;
    let held = claim(&source.join(DATA_DIR))?;
    if running(&source.join(SOCKET_FILE)) {
        return Err(io::Error::other(copy::INSTANCE_RUNNING));
    }
    drop_leftovers(root);
    let staging = root.join(format!("{INSTANCE_CLONE_PREFIX}{to}"));
    std::fs::create_dir_all(staging.join(DATA_DIR))?;
    let making = claim(&staging.join(DATA_DIR))?;
    let copied = copy_instance(&source, &staging, &target, to, &saved).and_then(|()| {
        // Windows cannot rename a folder with an open file in it.
        drop(making);
        if target.exists() {
            return Err(exists());
        }
        std::fs::rename(&staging, &target)
    });
    drop(held);
    if copied.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    copied
}

/// `name` as its folder spells it: a disk that takes `Phone` for `phone` finds it either way, but
/// the paths in its options are spelled the one way.
fn on_disk(root: &Path, name: &str) -> io::Result<String> {
    let real = std::fs::canonicalize(folder(root, name)?);
    Ok(real
        .ok()
        .and_then(|path| Some(path.file_name()?.to_str()?.to_owned()))
        .filter(|real| real.eq_ignore_ascii_case(name))
        .unwrap_or_else(|| name.to_owned()))
}

/// Removes what copies and deletions that were interrupted left: the folders nothing holds any
/// more.
fn drop_leftovers(root: &Path) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(INSTANCE_GONE_PREFIX)
            || (name.starts_with(INSTANCE_CLONE_PREFIX)
                && claim(&entry.path().join(DATA_DIR)).is_ok())
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Fills `staging`, which will be renamed to `target`, from the instance folder `source`.
fn copy_instance(
    source: &Path,
    staging: &Path,
    target: &Path,
    to: &str,
    saved: &[String],
) -> io::Result<()> {
    let mut files = Vec::new();
    files_to_copy(source, Path::new(""), &mut files)?;
    copy_files(source, staging, &files)?;
    let args = copied_args(saved, source, target, to);
    check_args(&args)?;
    let mut text = args.join("\n");
    text.push('\n');
    // Last: a folder with no options is not an instance.
    write_atomic(&staging.join(ARGS_FILE), text)
}

/// Copies `files` of the folder `source` into `staging`, sharing blocks where the disk can.
fn copy_files(source: &Path, staging: &Path, files: &[PathBuf]) -> io::Result<()> {
    let mut unshared = Vec::new();
    for file in files {
        let (from, into) = (source.join(file), staging.join(file));
        if let Some(parent) = into.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Left by nothing but an earlier try at this same name.
        let _ = std::fs::remove_file(&into);
        if !share_blocks(&from, &into) {
            unshared.push((from, into));
        }
    }
    // Room is asked for once, before the first real copy.
    if !unshared.is_empty() {
        let needed = unshared.iter().try_fold(0u64, |sum, (from, _)| {
            std::fs::metadata(from).map(|meta| sum.saturating_add(held_bytes(from, &meta)))
        })?;
        check_room(needed, free_bytes(staging))?;
    }
    for (from, into) in unshared {
        copy_sparse(&from, &into)?;
    }
    // A grow cut short is finished or dropped in the copy: the source is not written.
    let data = staging.join(DATA_DIR);
    devices::disk::guard::recover(
        &data.join(crate::android::USERDATA_FILE),
        &data.join(GROW_SIDE_FILE),
    )
}

fn check_room(needed: u64, free: Option<u64>) -> io::Result<()> {
    // The margin is part of what is asked for, so the message's two figures never look equal.
    let needed = needed.saturating_add(INSTANCE_CLONE_MARGIN);
    match free {
        Some(free) if free < needed => Err(io::Error::new(
            io::ErrorKind::StorageFull,
            copy::instance_no_room(needed, free),
        )),
        _ => Ok(()),
    }
}

/// The files under `source/inside` a copy takes: all of them, but not what belongs to a run.
fn files_to_copy(source: &Path, inside: &Path, found: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(source.join(inside))? {
        let entry = entry?;
        let path = inside.join(entry.file_name());
        let name = entry.file_name().to_string_lossy().into_owned();
        let data = Path::new(DATA_DIR);
        let skipped = name.ends_with(PARTIAL_SUFFIX)
            || (inside.as_os_str().is_empty()
                && ([ARGS_FILE, SOCKET_FILE, LOG_FILE, STATE_FILE, points::POINTS_DIR].contains(&name.as_str())
                    // Restore point locks and a going back's folders.
                    || name.starts_with('.')
                    || name.starts_with(&format!("{DATA_DIR}{TRASH_SUFFIX}"))))
            || (inside == data
                && [crate::android::DATA_LOCK_FILE, crate::android::SWAP_FILE]
                    .contains(&name.as_str()));
        if skipped {
            continue;
        }
        // Links are followed, so that the copy never writes through one into the source.
        let meta = std::fs::metadata(source.join(&path))?;
        if meta.is_dir() {
            files_to_copy(source, &path, found)?;
        } else if meta.is_file() {
            found.push(path);
        }
    }
    Ok(())
}

/// Makes `into` a copy of `from` that shares its blocks until one of them is written, if the
/// filesystem can (APFS; on Linux Btrfs, XFS and others with reflinks).
fn share_blocks(from: &Path, into: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes()).ok();
        let (Some(from), Some(into)) = (c(from), c(into)) else {
            return false;
        };
        // SAFETY: both are NUL-terminated strings that live across the call.
        unsafe { libc::clonefile(from.as_ptr(), into.as_ptr(), 0) == 0 }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let (Ok(from), Ok(out)) = (File::open(from), File::create_new(into)) else {
            return false;
        };
        // SAFETY: `FICLONE` takes the source's open descriptor as its argument.
        let shared = unsafe { libc::ioctl(out.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) } == 0;
        if !shared {
            let _ = std::fs::remove_file(into);
        }
        shared
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (from, into);
        false
    }
}

/// The next stretch of `file` at or after `at` that holds data, `None` past the last one.
fn data_range(file: &File, at: u64, len: u64) -> io::Result<Option<(u64, u64)>> {
    if at >= len {
        return Ok(None);
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::fd::AsRawFd;
        let seek = |from: u64, whence| {
            let from = libc::off_t::try_from(from).map_err(io::Error::other)?;
            // SAFETY: `lseek` only moves the open descriptor's position.
            let found = unsafe { libc::lseek(file.as_raw_fd(), from, whence) };
            u64::try_from(found).map_err(|_| io::Error::last_os_error())
        };
        match seek(at, libc::SEEK_DATA) {
            Ok(start) => Ok(Some((start, seek(start, libc::SEEK_HOLE)?.min(len)))),
            Err(err) if err.raw_os_error() == Some(libc::ENXIO) => Ok(None),
            // A filesystem that cannot say: all of it is read, and zeros are still skipped.
            Err(err) if err.raw_os_error() == Some(libc::EINVAL) => Ok(Some((at, len))),
            Err(err) => Err(err),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = file;
        Ok(Some((at, len)))
    }
}

/// Copies `from` to the new file `into`, leaving holes and runs of zeros as holes.
fn copy_sparse(from: &Path, into: &Path) -> io::Result<()> {
    let mut source = File::open(from)?;
    let len = source.metadata()?.len();
    let mut out = File::create_new(into)?;
    devices::disk::make_sparse(&out)?;
    out.set_len(len)?;
    let mut buffer = vec![0u8; INSTANCE_CLONE_CHUNK];
    let mut at = 0;
    while let Some((start, end)) = data_range(&source, at, len)? {
        source.seek(SeekFrom::Start(start))?;
        at = start;
        while at < end {
            let step = (end - at).min(buffer.len() as u64) as usize;
            source.read_exact(&mut buffer[..step])?;
            if buffer[..step].iter().any(|byte| *byte != 0) {
                out.seek(SeekFrom::Start(at))?;
                out.write_all(&buffer[..step])?;
            }
            at += step as u64;
        }
    }
    // Before the rename that makes the copy an instance.
    out.sync_all()
}

/// `saved` for the copy: paths inside the source's folder point inside its own, the adb port is
/// left to be picked (so `adb connect` never reaches the wrong one), and it does not sync to
/// itself.
fn copied_args(saved: &[String], source: &Path, target: &Path, to: &str) -> Vec<String> {
    let moved = |value: &str| match Path::new(value).strip_prefix(source) {
        Ok(rest) => target.join(rest).to_string_lossy().into_owned(),
        Err(_) => value.to_owned(),
    };
    let mut out = Vec::with_capacity(saved.len());
    let mut iter = saved.iter().peekable();
    while let Some(arg) = iter.next() {
        let (option, inline) = match arg.split_once('=') {
            Some((option, value)) if option.starts_with("--") => (option, Some(value)),
            _ => (arg.as_str(), None),
        };
        let value = inline.or_else(|| iter.peek().map(|next| next.as_str()));
        // Port 0 is adb turned off, which the copy keeps.
        let dropped = (option == ADB_PORT_OPTION && value != Some("0"))
            || (option == SYNC_OPTION && value == Some(to));
        if dropped {
            if inline.is_none() {
                iter.next();
            }
        } else if let Some(value) = inline {
            out.push(format!("{option}={}", moved(value)));
        } else {
            out.push(moved(arg));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("proteus-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn the_host_tells_the_free_space_of_a_folder_that_exists() {
        let dir = scratch("free");
        assert_eq!(free_bytes(&dir), None);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(free_bytes(&dir).unwrap() > 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_wipe_takes_the_data_and_what_an_earlier_wipe_left() {
        let root = scratch("wipe");
        let dir = root.join("phone");
        std::fs::create_dir_all(dir.join(DATA_DIR)).unwrap();
        std::fs::write(dir.join(DATA_DIR).join("userdata.img"), "x").unwrap();
        let left = dir.join(format!("{DATA_DIR}{TRASH_SUFFIX}1"));
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(dir.join(ARGS_FILE), "--gpu").unwrap();
        wipe_data(&root, "phone").unwrap();
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(ARGS_FILE)]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_write_replaces_the_file_whole_and_leaves_nothing_beside_it() {
        let dir = scratch("write_atomic");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file");
        write_atomic(&path, "old").unwrap();
        write_atomic(&path, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert!(!partial(&path).exists());
        // A target that cannot be replaced is left as it was, with no partial file behind.
        let blocked = dir.join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        assert!(write_atomic(&blocked, "x").is_err());
        assert!(!partial(&blocked).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_instance_starts_with_its_own_options_data_and_socket() {
        let root = scratch("an_instance_starts_w");
        let args = [
            "--kernel".to_owned(),
            "k".to_owned(),
            "--android".to_owned(),
            "a b".to_owned(),
        ];
        create(&root, "farm-1", &args, Path::new("/")).unwrap();
        assert_eq!(
            create(&root, "farm-1", &args, Path::new("/"))
                .unwrap_err()
                .to_string(),
            copy::INSTANCE_EXISTS
        );
        let started = start_args(&root, "farm-1", &["--headless".into()]).unwrap();
        let dir = root.join("farm-1");
        let expected: Vec<OsString> = vec![
            "--kernel".into(),
            "/k".into(),
            "--android".into(),
            "/a b".into(),
            "--data-dir".into(),
            dir.join("data").into(),
            "--ctl".into(),
            dir.join("ctl.sock").into(),
            "--headless".into(),
        ];
        assert_eq!(started, expected);
        assert_eq!(list(&root).unwrap(), [("farm-1".to_owned(), false)]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Its fixtures are Unix paths; `/abs` is not absolute on Windows.
    #[cfg(unix)]
    #[test]
    fn relative_paths_are_made_absolute_and_nothing_else_is_touched() {
        let words = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let cwd = Path::new("/home/me");
        let given = words(&[
            "--kernel",
            "kernel-arm64",
            "--android=img",
            "--ram-mib",
            "2048",
            "--logcat",
            "/abs/log.txt",
            "--sync",
            "farm",
            "--headless",
        ]);
        let expected = words(&[
            "--kernel",
            "/home/me/kernel-arm64",
            "--android=/home/me/img",
            "--ram-mib",
            "2048",
            "--logcat",
            "/abs/log.txt",
            "--sync",
            "farm",
            "--headless",
        ]);
        assert_eq!(absolute(&given, cwd), expected);
    }

    #[test]
    fn names_and_options_that_would_go_wrong_are_refused() {
        let root = scratch("names_and_options_th");
        let refused = |name: &str, args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            create(&root, name, &args, Path::new("/"))
                .unwrap_err()
                .to_string()
        };
        assert_eq!(refused("../x", &[]), copy::INSTANCE_BAD_NAME);
        assert_eq!(refused("", &[]), copy::INSTANCE_BAD_NAME);
        assert_eq!(refused("a", &["--ctl", "s"]), copy::INSTANCE_OWN_OPTIONS);
        assert_eq!(refused("a", &["x\ny"]), copy::INSTANCE_BAD_ARGUMENT);
        assert!(start_args(&root, "missing", &[]).is_err());
        assert!(list(&root).unwrap().is_empty());
    }

    #[test]
    fn removing_asks_first_and_only_yes_deletes() {
        let root = scratch("removing_asks_first_");
        let args = ["--kernel".to_owned(), "k".to_owned()];
        create(&root, "a", &args, Path::new("/")).unwrap();
        let mut asked = Vec::new();
        assert!(!remove(&root, "a", false, &mut asked, &mut &b"\n"[..]).unwrap());
        assert_eq!(
            String::from_utf8(asked).unwrap(),
            copy::instance_confirm_delete("a")
        );
        assert!(root.join("a").is_dir());
        assert!(remove(&root, "a", false, &mut Vec::new(), &mut &b"y\n"[..]).unwrap());
        assert!(!root.join("a").exists());
        assert!(remove(&root, "a", true, &mut Vec::new(), &mut &b""[..]).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A stopped instance with a sparse data disk, a file of its own and a run's leftovers.
    fn used_instance(test: &str) -> PathBuf {
        let root = scratch(test);
        let keymaps = root.join("a/keymaps").to_string_lossy().into_owned();
        let args = [
            "--keymap-dir",
            &keymaps,
            "--adb-port",
            "5600",
            "--sync",
            "b",
            "--gpu",
        ];
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        create(&root, "a", &args, Path::new("/")).unwrap();
        let data = root.join("a").join(DATA_DIR);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&keymaps).unwrap();
        std::fs::write(Path::new(&keymaps).join("game.toml"), "map").unwrap();
        let mut disk = File::create(data.join("userdata.img")).unwrap();
        disk.set_len(64 << 20).unwrap();
        disk.seek(SeekFrom::Start(32 << 20)).unwrap();
        disk.write_all(b"login").unwrap();
        for left in ["swap.img", "super.img.partial"] {
            std::fs::write(data.join(left), "x").unwrap();
        }
        std::fs::write(root.join("a").join(LOG_FILE), "x").unwrap();
        root
    }

    #[test]
    fn a_copy_takes_the_data_and_points_at_nothing_of_the_source() {
        let root = used_instance("clone");
        let before = std::fs::read(root.join("a/data/userdata.img")).unwrap();
        clone(&root, "a", "b").unwrap();
        assert_eq!(
            std::fs::read(root.join("b/data/userdata.img")).unwrap(),
            before
        );
        assert_eq!(
            std::fs::read(root.join("a/data/userdata.img")).unwrap(),
            before
        );
        assert!(root.join("b/keymaps/game.toml").is_file());
        for left in ["b/log", "b/data/swap.img", "b/data/super.img.partial"] {
            assert!(!root.join(left).exists(), "{left}");
        }
        let keymaps = root
            .join("b")
            .join("keymaps")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            args(&root, "b").unwrap(),
            ["--keymap-dir", &keymaps, "--gpu"]
        );
        assert_eq!(
            clone(&root, "a", "b").unwrap_err().to_string(),
            copy::INSTANCE_EXISTS
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_held_source_is_neither_copied_nor_deleted_and_a_failed_copy_leaves_nothing() {
        let root = used_instance("clone_refused");
        let held = claim(&root.join("a").join(DATA_DIR)).unwrap();
        let busy = |err: io::Error| assert_eq!(err.to_string(), copy::INSTANCE_BUSY);
        busy(clone(&root, "a", "b").unwrap_err());
        busy(wipe_data(&root, "a").unwrap_err());
        busy(remove(&root, "a", true, &mut Vec::new(), &mut &b""[..]).unwrap_err());
        drop(held);
        assert_eq!(
            clone(&root, "a", "../b").unwrap_err().to_string(),
            copy::INSTANCE_BAD_NAME
        );
        // A side file that cannot be opened makes the copy fail at its last step.
        // A folder, with a file in it so that it is copied.
        let side = root.join("a/data").join(GROW_SIDE_FILE);
        std::fs::create_dir(&side).unwrap();
        std::fs::write(side.join("in"), "x").unwrap();
        assert!(clone(&root, "a", "b").is_err());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn what_an_interrupted_copy_left_goes_with_the_next_one() {
        let root = used_instance("clone_left");
        let left = root.join(format!("{INSTANCE_CLONE_PREFIX}c"));
        std::fs::create_dir_all(left.join(DATA_DIR)).unwrap();
        assert!(list(&root).unwrap().len() == 1);
        clone(&root, "a", "b").unwrap();
        assert!(!left.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_deletion_cut_short_neither_shows_nor_keeps_the_name_taken() {
        let root = used_instance("gone_left");
        let left = root.join(format!("{INSTANCE_GONE_PREFIX}b"));
        std::fs::create_dir_all(left.join(DATA_DIR)).unwrap();
        assert_eq!(list(&root).unwrap().len(), 1);
        let (mut ask, mut answer) = (Vec::new(), io::empty());
        assert!(remove(&root, "a", true, &mut ask, &mut answer).unwrap());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_copy_asked_for_in_other_capitals_has_key_maps_of_its_own() {
        let root = scratch("capitals");
        let keymaps = root.join("phone").join("keymaps");
        let args = ["--keymap-dir".to_owned(), keymaps.display().to_string()];
        create(&root, "phone", &args, Path::new("/")).unwrap();
        // Only a disk that takes one for the other gets this far.
        if root.join("PHONE").exists() {
            clone(&root, "PHONE", "b").unwrap();
            let own = root.join("b").join("keymaps").display().to_string();
            assert!(super::args(&root, "b").unwrap().contains(&own));
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_real_copy_keeps_holes_and_is_refused_without_room() {
        let dir = scratch("sparse");
        std::fs::create_dir_all(&dir).unwrap();
        let (from, into) = (dir.join("from"), dir.join("into"));
        let mut disk = File::create(&from).unwrap();
        disk.set_len(1 << 30).unwrap();
        disk.seek(SeekFrom::Start(512 << 20)).unwrap();
        disk.write_all(&[7; 4096]).unwrap();
        drop(disk);
        copy_sparse(&from, &into).unwrap();
        let meta = std::fs::metadata(&into).unwrap();
        assert_eq!(meta.len(), 1 << 30);
        assert!(held_bytes(&into, &meta) < 16 << 20);
        let mut copy = File::open(&into).unwrap();
        copy.seek(SeekFrom::Start(512 << 20)).unwrap();
        let mut read = [0; 4096];
        copy.read_exact(&mut read).unwrap();
        assert_eq!(read, [7; 4096]);
        assert!(check_room(1, Some(INSTANCE_CLONE_MARGIN)).is_err());
        assert!(check_room(1, Some(INSTANCE_CLONE_MARGIN + 1)).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
