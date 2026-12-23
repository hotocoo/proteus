//! Named instances: several emulators, each with its own data and control socket.
//!
//! An instance is a folder `instances/<name>/` under the emulator's home folder, holding the
//! options it was created with (`args`, one per line), its Android data (`data/`) and, while it
//! runs, its control socket (`ctl.sock`). System and vendor images are read from wherever the
//! options point, read-only, so instances share them. Each running instance gets the next free adb
//! port.

use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use crate::config::{
    INSTANCE_NAME_MAX, INSTANCES_DIR, PROTEUS_HOME_VARIABLE, SOCKET_PATH_MAX, home_default,
};
use crate::copy;

const ARGS_FILE: &str = "args";
const DATA_DIR: &str = "data";
/// Follows `data` in the name a wiped data folder is moved to, then the process's number.
const TRASH_SUFFIX: &str = ".trash-";
const SOCKET_FILE: &str = "ctl.sock";
/// What an instance started from the launcher printed in its latest run.
const LOG_FILE: &str = "log";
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
    // The socket's path has to fit the system's limit, which is short.
    if socket(root, name)?.as_os_str().len() > SOCKET_PATH_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            copy::INSTANCE_PATH_TOO_LONG,
        ));
    }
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

/// The folder of the instance called `name`, where it keeps its data and the panel its files.
pub fn dir(root: &Path, name: &str) -> io::Result<PathBuf> {
    folder(root, name)
}

/// The options an instance was created with, or last saved with.
pub fn args(root: &Path, name: &str) -> io::Result<Vec<String>> {
    let text =
        std::fs::read_to_string(folder(root, name)?.join(ARGS_FILE)).map_err(|err| {
            match err.kind() {
                io::ErrorKind::NotFound => io::Error::new(err.kind(), copy::INSTANCE_UNKNOWN),
                _ => err,
            }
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
    let held = std::fs::metadata(disk).map_or(0, |meta| held_bytes(&meta));
    Some(held.saturating_add(free_bytes(&dir)?))
}

/// The bytes a file takes on the host's disk: a sparse disk image only holds what was written.
fn held_bytes(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(STAT_BLOCK)
    }
    #[cfg(not(unix))]
    meta.len()
}
/// The unit `st_blocks` counts in, whatever the filesystem's own block size.
#[cfg(unix)]
const STAT_BLOCK: u64 = 512;

/// Free bytes an unprivileged user can write on the disk holding `dir`.
fn free_bytes(dir: &Path) -> Option<u64> {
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
    if running(&dir.join(SOCKET_FILE)) {
        return Err(io::Error::other(copy::INSTANCE_RUNNING));
    }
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
    if running(&dir.join(SOCKET_FILE)) {
        return Err(io::Error::other(copy::INSTANCE_RUNNING));
    }
    if !confirmed {
        write!(ask, "{}", copy::instance_confirm_delete(name))?;
        ask.flush()?;
        let mut reply = String::new();
        answer.read_line(&mut reply)?;
        if !reply.trim().eq_ignore_ascii_case(YES) {
            return Ok(false);
        }
    }
    std::fs::remove_dir_all(dir)?;
    Ok(true)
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
}
