//! The launcher's Update button: replaces this program and the files that ship
//! beside it with the newest release of the upstream repository. Only when asked: the emulator never
//! looks for updates on its own. The public release is fetched over HTTPS with the system's `curl`
//! (built into macOS, Windows 10+ and Linux distributions), so nothing needs installing or a login.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{RELEASE_PUBLIC_KEY, SIGNATURE_SUFFIX, UPSTREAM};
use crate::copy;

/// Beside the program: the release tag it came from, so an up-to-date install is left alone.
pub const RELEASE_FILE: &str = "proteus.release";
/// Beside the program: the paths of the files an update moved aside, one per line, so the next
/// start removes those and no other file of the folder.
const MOVED_LIST: &str = "proteus.moved";
/// Added to the name of a file an update replaces, while it may still be open; removed at the next start.
const OLD_EXTENSION: &str = "old";
/// Scratch folder beside the program for the download.
const WORK_DIR: &str = ".proteus-update";
/// The work folder's permissions: its owner only.
#[cfg(unix)]
const WORK_DIR_MODE: u32 = 0o700;
/// Held while an update runs, beside `WORK_DIR`: two at once shared that folder, and one
/// emptied it under the other (whose download then failed its signature check).
const LOCK_FILE: &str = ".proteus-update.lock";
/// Releases looked at to find the newest one; GitHub's most per page.
const RELEASES_LISTED: u32 = 100;
const GITHUB_API: &str = "https://api.github.com";
const GITHUB_JSON: &str = "Accept: application/vnd.github+json";
/// `curl`; on Windows the built-in `curl.exe`, not PowerShell's alias of the same name.
#[cfg(windows)]
pub(crate) const CURL: &str = "curl.exe";
#[cfg(not(windows))]
pub(crate) const CURL: &str = "curl";
/// Quiet but for errors, fail on HTTP errors, follow redirects (assets live on another host) but
/// only over HTTPS, retry brief failures, give up on a connection that does not open or stalls
/// (under 1 KB/s for 30 s), and name no one in the User-Agent.
pub(crate) const CURL_ARGS: [&str; 17] = [
    "-sS",
    "-f",
    "-L",
    "--proto",
    "=https",
    "--proto-redir",
    "=https",
    "--retry",
    "3",
    "--connect-timeout",
    "15",
    "--speed-limit",
    "1024",
    "--speed-time",
    "30",
    "-A",
    "proteus-updater",
];
/// What the downloaded package is called in the scratch folder, before its suffix.
const DOWNLOAD_NAME: &str = "proteus";

/// The end of this host's release archive name.
#[cfg(windows)]
const ASSET_SUFFIX: Option<&str> = Some("-windows-x86_64.zip");
#[cfg(target_os = "linux")]
const ASSET_SUFFIX: Option<&str> = Some("-linux-x86_64.tar.gz");
#[cfg(target_os = "macos")]
const ASSET_SUFFIX: Option<&str> = Some("-macos-arm64-app.zip");
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
const ASSET_SUFFIX: Option<&str> = None;
/// On macOS the release is an app bundle, swapped whole; its tag is inside it, in Resources.
#[cfg(target_os = "macos")]
const BUNDLE_EXTENSION: &str = "app";
#[cfg(target_os = "macos")]
const BUNDLE_RESOURCES: &str = "Contents/Resources";

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    UpToDate(String),
    Updated(String),
}

/// Fetches the newest release and installs it over this program's folder.
pub fn update() -> Result<Outcome, String> {
    let suffix = ASSET_SUFFIX.ok_or(copy::UPDATE_UNSUPPORTED)?;
    let program = crate::config::program().map_err(|err| err.to_string())?;
    #[cfg(target_os = "macos")]
    return update_bundle(&program, suffix);
    #[cfg(not(target_os = "macos"))]
    update_folder(&program, suffix)
}

#[derive(serde::Deserialize)]
struct Release {
    tag_name: String,
    /// Absent on drafts.
    published_at: Option<String>,
    assets: Vec<Asset>,
}

#[derive(serde::Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// A release's tag, and the addresses of this host's package and of its signature.
#[derive(Debug, PartialEq, Eq)]
struct Package {
    tag: String,
    url: String,
    signature_url: String,
}

/// The newest release and this host's package in it.
fn newest(suffix: &str) -> Result<Package, String> {
    let url = format!("{GITHUB_API}/repos/{UPSTREAM}/releases?per_page={RELEASES_LISTED}");
    let listing = fetch(&["-H", GITHUB_JSON, &url])?;
    let releases: Vec<Release> = serde_json::from_slice(&listing)
        .map_err(|err| copy::update_bad_listing(&err.to_string()))?;
    pick(releases, suffix)
}

/// Of the `releases` with a package ending in `suffix`, the one published last (GitHub lists them
/// by tag text, "alpha.9" before "alpha.13"), and that package. A new release can be out for a
/// while before it has every system's package and signature, so one that is whole comes first.
fn pick(releases: Vec<Release>, suffix: &str) -> Result<Package, String> {
    let mut published = releases
        .into_iter()
        .filter(|release| release.published_at.is_some())
        .peekable();
    published.peek().ok_or(copy::UPDATE_NO_RELEASE)?;
    let ours = |asset: &&Asset| asset.name.ends_with(suffix);
    let release = published
        .filter(|release| release.assets.iter().any(|asset| ours(&asset)))
        .max_by_key(|release| {
            let signed = release.assets.iter().any(|asset| {
                let package = asset.name.strip_suffix(SIGNATURE_SUFFIX);
                package.is_some_and(|package| package.ends_with(suffix))
            });
            (signed, release.published_at.clone())
        })
        .ok_or(copy::UPDATE_NO_ASSET)?;
    let asset = release
        .assets
        .iter()
        .find(ours)
        .ok_or(copy::UPDATE_NO_ASSET)?;
    let signature_name = format!("{}{SIGNATURE_SUFFIX}", asset.name);
    let signature = release
        .assets
        .iter()
        .find(|candidate| candidate.name == signature_name)
        .ok_or(copy::UPDATE_UNSIGNED)?;
    Ok(Package {
        url: asset.browser_download_url.clone(),
        signature_url: signature.browser_download_url.clone(),
        tag: release.tag_name,
    })
}

/// Downloads `package` into `work`, which it empties first, and checks its signature against
/// `RELEASE_PUBLIC_KEY`; a package that does not match is deleted, not returned.
fn download(package: &Package, suffix: &str, work: &Path) -> Result<PathBuf, String> {
    let _ = std::fs::remove_dir_all(work);
    // Made new and for this user alone: the package is read from it again to be unpacked, after
    // its signature was checked, so nobody else may have put the folder there or write into it.
    #[cfg(unix)]
    let made = {
        let mut made = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut made, WORK_DIR_MODE);
        made
    };
    #[cfg(not(unix))]
    let made = std::fs::DirBuilder::new();
    made.create(work).map_err(|err| err.to_string())?;
    let file = work.join(format!("{DOWNLOAD_NAME}{suffix}"));
    fetch(&["-o", &file.to_string_lossy(), &package.url])?;
    let signature = fetch(&[&package.signature_url])?;
    let bytes = std::fs::read(&file).map_err(|err| err.to_string())?;
    if !signed_by(&bytes, &signature, &RELEASE_PUBLIC_KEY) {
        let _ = std::fs::remove_file(&file);
        return Err(copy::UPDATE_BAD_SIGNATURE.to_owned());
    }
    Ok(file)
}

/// Takes the update lock in `dir`, released when the returned file is dropped; an update already
/// running there is an error, not a second download into its folder.
fn lock_updates(dir: &Path) -> Result<std::fs::File, String> {
    lock(dir, copy::UPDATE_BUSY)
}

/// Takes `dir`'s download lock, or gives `busy` when another download holds it.
pub(crate) fn lock(dir: &Path, busy: &str) -> Result<std::fs::File, String> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))
        .map_err(|err| err.to_string())?;
    match crate::try_lock(&file) {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(busy.to_owned()),
        Err(std::fs::TryLockError::Error(err)) => Err(err.to_string()),
    }
}

/// Whether `signature` (64 raw bytes) is `key`'s Ed25519 signature of `bytes`.
fn signed_by(bytes: &[u8], signature: &[u8], key: &[u8; 32]) -> bool {
    let Ok(signature) = ed25519_dalek::Signature::from_slice(signature) else {
        return false;
    };
    ed25519_dalek::VerifyingKey::from_bytes(key)
        .is_ok_and(|key| key.verify_strict(bytes, &signature).is_ok())
}

/// The app bundle `program` runs from.
#[cfg(target_os = "macos")]
fn bundle_of(program: &Path) -> Option<PathBuf> {
    program
        .ancestors()
        .find(|path| path.extension().is_some_and(|ext| ext == BUNDLE_EXTENSION))
        .map(Path::to_path_buf)
}

/// Replaces the app bundle this program runs from with the newest release's. The running program
/// keeps working from the old bundle, which is moved aside and removed at the next start.
#[cfg(target_os = "macos")]
fn update_bundle(program: &Path, suffix: &str) -> Result<Outcome, String> {
    let bundle = bundle_of(program).ok_or(copy::UPDATE_UNSUPPORTED)?;
    let parent = bundle.parent().ok_or(copy::UPDATE_UNSUPPORTED)?;
    let _lock = lock_updates(parent)?;
    let package = newest(suffix)?;
    let tag = package.tag.clone();
    if installed(&bundle.join(BUNDLE_RESOURCES)).as_deref() == Some(tag.as_str()) {
        return Ok(Outcome::UpToDate(tag));
    }
    // The listing is not signed, so this only saves the download; the package's own tag decides.
    newer_than_installed(
        Some(&tag),
        installed(&bundle.join(BUNDLE_RESOURCES)).as_deref(),
    )?;
    let work = parent.join(WORK_DIR);
    let done = download(&package, suffix, &work).and_then(|archive| {
        // `ditto` keeps the bundle's signature and links as they were packed.
        let unpacked = Command::new("ditto")
            .arg("-x")
            .arg("-k")
            .arg(&archive)
            .arg(&work)
            .status()
            .map_err(|err| err.to_string())?;
        if !unpacked.success() {
            return Err(copy::UPDATE_UNPACK_FAILED.to_owned());
        }
        let new = std::fs::read_dir(&work)
            .map_err(|err| err.to_string())?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == BUNDLE_EXTENSION))
            .ok_or(copy::UPDATE_NO_ASSET)?;
        newer_than_installed(
            installed(&new.join(BUNDLE_RESOURCES)).as_deref(),
            installed(&bundle.join(BUNDLE_RESOURCES)).as_deref(),
        )?;
        swap_bundle(&new, &bundle)
    });
    let _ = std::fs::remove_dir_all(&work);
    done.map(|()| Outcome::Updated(tag))
}

/// Puts bundle `new` where `bundle` is, moving `bundle` aside; puts it back if that fails.
#[cfg(target_os = "macos")]
fn swap_bundle(new: &Path, bundle: &Path) -> Result<(), String> {
    let old = moved_aside(bundle);
    let _ = std::fs::remove_dir_all(&old);
    std::fs::rename(bundle, &old).map_err(|err| err.to_string())?;
    if let Err(err) = std::fs::rename(new, bundle) {
        let _ = std::fs::rename(&old, bundle);
        return Err(err.to_string());
    }
    Ok(())
}

/// Replaces the files of the folder this program runs from with the newest release's.
#[cfg(not(target_os = "macos"))]
fn update_folder(program: &Path, suffix: &str) -> Result<Outcome, String> {
    let dir = program
        .parent()
        .ok_or(copy::UPDATE_UNSUPPORTED)?
        .to_path_buf();
    let _lock = lock_updates(&dir)?;
    let package = newest(suffix)?;
    let tag = package.tag.clone();
    if installed(&dir).as_deref() == Some(tag.as_str()) {
        return Ok(Outcome::UpToDate(tag));
    }
    // The listing is not signed, so this only saves the download; the package's own tag decides.
    newer_than_installed(Some(&tag), installed(&dir).as_deref())?;
    let work = dir.join(WORK_DIR);
    let done = download(&package, suffix, &work)
        .and_then(|archive| download_and_install(&archive, &work, &dir));
    let _ = std::fs::remove_dir_all(&work);
    done.map(|()| Outcome::Updated(tag))
}

#[cfg(not(target_os = "macos"))]
fn download_and_install(archive: &Path, work: &Path, dir: &Path) -> Result<(), String> {
    // `tar` ships with Windows 10 and later and reads zip archives too.
    let unpacked = crate::no_console_window(&mut Command::new("tar"))
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(work)
        .status()
        .map_err(|err| err.to_string())?;
    if !unpacked.success() {
        return Err(copy::UPDATE_UNPACK_FAILED.to_owned());
    }
    let folder = std::fs::read_dir(work)
        .map_err(|err| err.to_string())?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.is_dir())
        .ok_or(copy::UPDATE_NO_ASSET)?;
    newer_than_installed(installed(&folder).as_deref(), installed(dir).as_deref())?;
    // The package's own `proteus.release` is copied with the rest: the tag the signature covers,
    // not the one the listing gave.
    install(&folder, dir)
}

#[cfg(any(test, not(target_os = "macos")))]
/// Copies every file of `from`, those in its folders too, into `to`; files only `to` has stay. A running program and the libraries it has loaded
/// (gfxstream's renderer) cannot be overwritten on Windows, so each file being replaced is moved
/// aside first. If any copy fails, all are put back: a new program beside old or missing
/// libraries may not start, and then cannot update again.
fn install(from: &Path, to: &Path) -> Result<(), String> {
    let mut moved_names = String::new();
    let mut copied = Vec::new();
    let done = install_noting(from, to, Path::new(""), &mut moved_names, &mut copied);
    if done.is_err() {
        for (target, replaced) in copied.iter().rev() {
            let _ = if *replaced {
                std::fs::rename(moved_aside(target), target)
            } else {
                std::fs::remove_file(target)
            };
        }
    }
    // Written even after a failure: what was moved aside before it still has to go.
    if !moved_names.is_empty() {
        let _ = std::fs::write(to.join(MOVED_LIST), &moved_names);
    }
    done
}

/// Added to a new file's name until it is whole.
#[cfg(any(test, not(target_os = "macos")))]
const FRESH_EXTENSION: &str = ".new";

/// Copies folder `within` of `from` (all of it for an empty path) to the same place in `to`.
#[cfg(any(test, not(target_os = "macos")))]
fn install_noting(
    from: &Path,
    to: &Path,
    within: &Path,
    moved_names: &mut String,
    // Each file written, and whether it took an older one's place.
    copied: &mut Vec<(PathBuf, bool)>,
) -> Result<(), String> {
    let mut entries = std::fs::read_dir(from.join(within))
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|err| err.to_string())?;
    // The release's tag last, so an update that fails part of the way is not taken for done.
    entries.sort_by_key(|entry| entry.file_name() == RELEASE_FILE);
    for entry in entries {
        let source = entry.path();
        let name = within.join(entry.file_name());
        let target = to.join(&name);
        if source.is_dir() {
            std::fs::create_dir_all(&target).map_err(|err| err.to_string())?;
            install_noting(from, to, &name, moved_names, copied)?;
            continue;
        }
        if !source.is_file() {
            continue;
        }
        // Whole and on the disk before anything is moved, so that a cut between the two renames is
        // all that can leave the file missing.
        let mut fresh = target.as_os_str().to_owned();
        fresh.push(FRESH_EXTENSION);
        let fresh = PathBuf::from(fresh);
        std::fs::copy(&source, &fresh)
            .map(|_| {
                // A file that may not be opened for writing is left to the system to flush.
                let _ = std::fs::File::options()
                    .write(true)
                    .open(&fresh)
                    .and_then(|file| file.sync_all());
            })
            .map_err(|err| {
                let _ = std::fs::remove_file(&fresh);
                err.to_string()
            })?;
        let old = moved_aside(&target);
        let moved = target.exists();
        if moved {
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&target, &old).map_err(|err| err.to_string())?;
            moved_names.push_str(&moved_aside(&name).to_string_lossy());
            moved_names.push('\n');
        }
        // Noted before the rename: if that fails, the old one goes back.
        copied.push((target.clone(), moved));
        std::fs::rename(&fresh, &target).map_err(|err| err.to_string())?;
    }
    Ok(())
}

/// Where `path` is moved while it is replaced.
fn moved_aside(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(OLD_EXTENSION);
    PathBuf::from(name)
}

/// A release tag ("v0.5.0-alpha.65") as numbers that order as releases do: a release after all
/// its alphas. `None` for a tag of another shape.
fn release_order(tag: &str) -> Option<[u64; 4]> {
    let tag = tag.trim().strip_prefix('v')?;
    let (version, alpha) = match tag.split_once("-alpha.") {
        Some((version, alpha)) => (version, alpha.parse().ok()?),
        None => (tag, u64::MAX),
    };
    let mut parts = version.split('.').map(str::parse::<u64>);
    let order = [
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        alpha,
    ];
    parts.next().is_none().then_some(order)
}

/// Refuses a package whose own tag (inside it, so covered by its signature, unlike the release
/// listing's) is not newer than the installed one: a forged listing could otherwise offer an
/// older signed release as the newest. An install that does not say its tag allows any.
fn newer_than_installed(offered: Option<&str>, installed: Option<&str>) -> Result<(), String> {
    let Some(installed) = installed.filter(|tag| release_order(tag).is_some()) else {
        return Ok(());
    };
    let offered = offered.unwrap_or_default();
    match (release_order(offered), release_order(installed)) {
        (Some(new), Some(old)) if new > old => Ok(()),
        _ => Err(copy::update_not_newer(offered, installed)),
    }
}

/// The tag the program's folder was installed from, if it says.
fn installed(dir: &Path) -> Option<String> {
    let tag = std::fs::read_to_string(dir.join(RELEASE_FILE)).ok()?;
    Some(tag.trim().to_owned())
}

/// Removes the files `MOVED_LIST` in `dir` names, and the list. Only paths that stay inside `dir`
/// are taken, whatever the list says.
fn remove_moved(dir: &Path) {
    let list = dir.join(MOVED_LIST);
    let Ok(names) = std::fs::read_to_string(&list) else {
        return;
    };
    for name in names.lines() {
        let inside = Path::new(name)
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)));
        if inside && name.ends_with(&format!(".{OLD_EXTENSION}")) {
            let _ = std::fs::remove_file(dir.join(name));
        }
    }
    let _ = std::fs::remove_file(list);
}

/// Removes the files a previous update moved aside, now that nothing has them open.
pub fn remove_leftovers() {
    let Some(dir) = crate::config::program()
        .ok()
        .and_then(|program| program.parent().map(Path::to_path_buf))
    else {
        return;
    };
    remove_moved(&dir);
    // The bundle an update replaced.
    #[cfg(target_os = "macos")]
    if let Some(bundle) = crate::config::program().ok().as_deref().and_then(bundle_of) {
        let _ = std::fs::remove_dir_all(moved_aside(&bundle));
    }
}

/// Runs `curl` with `args` (redirects followed, failures as errors) and returns what it printed.
pub(crate) fn fetch(args: &[&str]) -> Result<Vec<u8>, String> {
    let output = crate::no_console_window(&mut Command::new(CURL))
        .args(CURL_ARGS)
        .args(args)
        .output()
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                copy::UPDATE_NEEDS_CURL.to_owned()
            } else {
                err.to_string()
            }
        })?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(copy::update_fetch_failed(&why));
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_update_at_the_same_time_is_turned_away() {
        const LOCK_FREE_TRIES: u32 = 1000;
        let dir = std::env::temp_dir().join(format!("proteus-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = lock_updates(&dir).unwrap();
        assert_eq!(lock_updates(&dir).unwrap_err(), copy::UPDATE_BUSY);
        drop(first);
        // A child process another test is starting holds a copy of the lock's handle for a
        // moment (from its fork to its exec), so the lock may take that moment to come free.
        let free = (0..LOCK_FREE_TRIES).any(|_| {
            lock_updates(&dir).is_ok() || {
                std::thread::sleep(std::time::Duration::from_millis(1));
                false
            }
        });
        assert!(free, "free again once the first is done");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_package_that_says_it_is_newer_replaces_the_install() {
        assert!(release_order("v0.5.0-alpha.9") < release_order("v0.5.0-alpha.13"));
        assert!(release_order("v0.5.0-alpha.65") < release_order("v0.5.0"));
        assert!(release_order("v0.5.0") < release_order("v0.6.0-alpha.1"));
        assert_eq!(release_order("nonsense"), None);
        assert_eq!(release_order("v1.2"), None);
        assert!(newer_than_installed(Some("v0.5.0-alpha.66"), Some("v0.5.0-alpha.65")).is_ok());
        assert!(newer_than_installed(Some("v0.5.0-alpha.60"), Some("v0.5.0-alpha.65")).is_err());
        assert!(newer_than_installed(Some("v0.5.0-alpha.65"), Some("v0.5.0-alpha.65")).is_err());
        assert!(
            newer_than_installed(None, Some("v0.5.0-alpha.65")).is_err(),
            "says nothing"
        );
        assert!(
            newer_than_installed(Some("v0.5.0-alpha.1"), None).is_ok(),
            "fresh install"
        );
        assert!(newer_than_installed(Some("v0.5.0-alpha.1"), Some("dev\n")).is_ok());
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("proteus-update-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn install_replaces_files_and_moves_each_replaced_file_aside() {
        let from = scratch("from");
        let to = scratch("to");
        std::fs::write(from.join("proteus.exe"), "new program").unwrap();
        std::fs::write(from.join("kernel-x86_64"), "new kernel").unwrap();
        std::fs::create_dir_all(from.join("lib/vulkan")).unwrap();
        std::fs::write(from.join("lib/vulkan/driver"), "new driver").unwrap();
        std::fs::create_dir(from.join("keymaps")).unwrap();
        std::fs::write(from.join("keymaps/new.toml"), "added").unwrap();
        std::fs::create_dir_all(to.join("lib/vulkan")).unwrap();
        std::fs::write(to.join("lib/vulkan/driver"), "old driver").unwrap();
        std::fs::write(to.join("lib/mine"), "kept").unwrap();
        let program = to.join("proteus.exe");
        std::fs::write(&program, "old program").unwrap();
        std::fs::write(to.join("kernel-x86_64"), "old kernel").unwrap();
        std::fs::write(to.join("mine.txt"), "kept").unwrap();

        install(&from, &to).unwrap();
        let mut listed: Vec<String> = std::fs::read_to_string(to.join(MOVED_LIST))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        listed.sort();
        let driver = Path::new("lib").join("vulkan").join("driver.old");
        let driver = driver.to_str().unwrap();
        assert_eq!(listed, ["kernel-x86_64.old", driver, "proteus.exe.old"]);

        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
        assert_eq!(read(program.clone()), "new program");
        assert_eq!(read(moved_aside(&program)), "old program");
        assert_eq!(read(to.join("kernel-x86_64")), "new kernel");
        assert_eq!(read(moved_aside(&to.join("kernel-x86_64"))), "old kernel");
        assert_eq!(read(to.join("mine.txt")), "kept");
        assert_eq!(read(to.join("lib/vulkan/driver")), "new driver");
        assert_eq!(read(to.join("lib/mine")), "kept");
        assert_eq!(read(to.join("keymaps/new.toml")), "added");

        // The next start clears away what was moved aside, in folders too.
        remove_moved(&to);
        assert!(!to.join("lib/vulkan/driver.old").exists());
        assert!(!moved_aside(&program).exists());
        assert_eq!(read(to.join("lib/mine")), "kept");
    }

    #[cfg(unix)]
    #[test]
    fn an_update_that_failed_part_way_does_not_pass_for_installed() {
        let from = scratch("part-from");
        let to = scratch("part-to");
        std::fs::write(from.join(RELEASE_FILE), "v2").unwrap();
        std::fs::write(to.join(RELEASE_FILE), "v1").unwrap();
        // A file that cannot be read stops the copying, as a full disk would.
        let unreadable =
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o0);
        for name in ["a", "proteus", "z"] {
            std::fs::write(from.join(name), "new").unwrap();
            std::fs::set_permissions(from.join(name), unreadable.clone()).unwrap();
        }
        assert!(install(&from, &to).is_err());
        assert_eq!(installed(&to).as_deref(), Some("v1"));
    }

    #[cfg(unix)]
    #[test]
    fn an_update_that_failed_part_way_leaves_the_old_files() {
        let from = scratch("back-from");
        let to = scratch("back-to");
        std::fs::create_dir(from.join("licenses")).unwrap();
        for name in ["proteus", "licenses/new", RELEASE_FILE] {
            std::fs::write(from.join(name), "new").unwrap();
        }
        std::fs::write(to.join("proteus"), "old").unwrap();
        // The tag is copied last, so every other file is in by the time it fails.
        let unreadable =
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o0);
        std::fs::set_permissions(from.join(RELEASE_FILE), unreadable).unwrap();
        assert!(install(&from, &to).is_err());
        assert_eq!(std::fs::read_to_string(to.join("proteus")).unwrap(), "old");
        assert!(!to.join("licenses/new").exists());
    }

    #[test]
    fn only_files_an_update_moved_aside_are_removed_later() {
        let dir = scratch("moved");
        std::fs::write(dir.join("proteus.exe.old"), "old program").unwrap();
        std::fs::write(dir.join("notes.old"), "the user's").unwrap();
        std::fs::write(dir.join(MOVED_LIST), "proteus.exe.old\n../escape.old\n").unwrap();
        let outside = dir.with_file_name("escape.old");
        std::fs::write(&outside, "not ours").unwrap();
        remove_moved(&dir);
        assert!(outside.exists());
        std::fs::remove_file(&outside).unwrap();
        assert!(!dir.join("proteus.exe.old").exists());
        assert!(dir.join("notes.old").exists());
        assert!(!dir.join(MOVED_LIST).exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_new_bundle_takes_the_old_ones_place_and_the_old_one_is_kept_aside() {
        let dir = scratch("bundle");
        let bundle = dir.join("Proteus.app");
        let new = dir.join("work").join("Proteus.app");
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::create_dir_all(new.join("Contents/MacOS")).unwrap();
        std::fs::write(bundle.join("Contents/MacOS/proteus"), "old").unwrap();
        std::fs::write(new.join("Contents/MacOS/proteus"), "new").unwrap();
        let program = bundle.join("Contents/MacOS/proteus");
        assert_eq!(bundle_of(&program).as_deref(), Some(bundle.as_path()));

        swap_bundle(&new, &bundle).unwrap();

        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
        assert_eq!(read(program), "new");
        assert_eq!(
            read(moved_aside(&bundle).join("Contents/MacOS/proteus")),
            "old"
        );
        assert!(!new.exists());
    }

    #[test]
    fn the_release_published_last_is_newest_and_its_package_for_this_host_is_picked() {
        let listing = r#"[
            {"tag_name": "v1-alpha.9", "published_at": "2026-01-02T00:00:00Z",
             "assets": [{"name": "p-macos-arm64-app.zip", "browser_download_url": "https://x/9"}]},
            {"tag_name": "v1-alpha.13", "published_at": "2026-01-05T00:00:00Z",
             "assets": [{"name": "p-linux-x86_64.tar.gz", "browser_download_url": "https://x/l"},
                        {"name": "p-macos-arm64-app.zip", "browser_download_url": "https://x/13"},
                        {"name": "p-macos-arm64-app.zip.sig", "browser_download_url": "https://x/13.sig"}]},
            {"tag_name": "draft", "published_at": null, "assets": []}
        ]"#;
        let releases: Vec<Release> = serde_json::from_str(listing).unwrap();
        assert_eq!(
            pick(releases, "-macos-arm64-app.zip").unwrap(),
            Package {
                tag: "v1-alpha.13".to_owned(),
                url: "https://x/13".to_owned(),
                signature_url: "https://x/13.sig".to_owned(),
            }
        );
        let releases: Vec<Release> = serde_json::from_str(listing).unwrap();
        assert_eq!(
            pick(releases, "-windows-x86_64.zip"),
            Err(copy::UPDATE_NO_ASSET.to_owned())
        );
    }

    #[test]
    fn a_newest_release_still_without_this_systems_package_leaves_the_one_before_it() {
        let listing = r#"[
            {"tag_name": "v3", "published_at": "2026-03-01T00:00:00Z",
             "assets": [{"name": "p-macos-arm64-app.zip", "browser_download_url": "https://x/m"}]},
            {"tag_name": "v2", "published_at": "2026-02-01T00:00:00Z",
             "assets": [{"name": "p-linux-x86_64.tar.gz", "browser_download_url": "https://x/l"},
                        {"name": "p-linux-x86_64.tar.gz.sig", "browser_download_url": "https://x/s"}]}
        ]"#;
        let releases: Vec<Release> = serde_json::from_str(listing).unwrap();
        assert_eq!(pick(releases, "-linux-x86_64.tar.gz").unwrap().tag, "v2");
        // Nor does one whose signature is still on its way.
        let listing = listing.replace("p-macos-arm64-app.zip", "p-linux-x86_64.tar.gz");
        let releases: Vec<Release> = serde_json::from_str(&listing).unwrap();
        assert_eq!(pick(releases, "-linux-x86_64.tar.gz").unwrap().tag, "v2");
        assert_eq!(
            pick(Vec::new(), "-linux-x86_64.tar.gz"),
            Err(copy::UPDATE_NO_RELEASE.to_owned())
        );
    }

    #[test]
    fn a_package_without_a_signature_beside_it_is_refused() {
        let listing = r#"[{"tag_name": "v2", "published_at": "2026-02-01T00:00:00Z",
            "assets": [{"name": "p-macos-arm64-app.zip", "browser_download_url": "https://x/2"}]}]"#;
        let releases: Vec<Release> = serde_json::from_str(listing).unwrap();
        assert_eq!(
            pick(releases, "-macos-arm64-app.zip"),
            Err(copy::UPDATE_UNSIGNED.to_owned())
        );
    }

    #[test]
    fn only_the_keys_own_signature_of_the_same_bytes_is_accepted() {
        use ed25519_dalek::Signer;
        let signer = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let key = signer.verifying_key().to_bytes();
        let package = b"the release package";
        let signature = signer.sign(package).to_bytes();
        assert!(signed_by(package, &signature, &key));
        assert!(!signed_by(b"the release packagE", &signature, &key));
        assert!(!signed_by(package, &signature, &RELEASE_PUBLIC_KEY));
        assert!(!signed_by(package, &signature[..63], &key));
        let mut flipped = signature;
        flipped[0] ^= 1;
        assert!(!signed_by(package, &flipped, &key));
    }

    #[test]
    fn the_installed_tag_is_read_back_trimmed() {
        let dir = scratch("tag");
        assert_eq!(installed(&dir), None);
        std::fs::write(dir.join(RELEASE_FILE), "v1.2.3\n").unwrap();
        assert_eq!(installed(&dir).as_deref(), Some("v1.2.3"));
    }
}
