//! The launcher's downloads of Android: fetches the build of Google's prebuilt image Proteus is
//! tested with and unpacks it into a folder of its own. Only when pressed, straight from Google, with the
//! same `curl` the Update button uses.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use crate::{config, copy, instance, update};

/// In the work folder: Google's page, the answer's headers, and the package's whole length and name.
const PAGE_FILE: &str = "page";
const HEADERS_FILE: &str = "headers";
const PACKAGE_SIZE_FILE: &str = "size";
/// `unzip`'s exit code for a disk that filled up.
const UNZIP_DISK_FULL: i32 = 50;

/// The folder downloaded images live in, beside the instances.
pub fn images_dir() -> Result<PathBuf, String> {
    let instances = instance::root().map_err(|err| err.to_string())?;
    Ok(instances.with_file_name(config::IMAGES_DIR))
}

/// Bytes of the package on disk so far.
pub fn received() -> u64 {
    images_dir().map_or(0, |dir| size(&package(&dir)))
}

fn package(images: &Path) -> PathBuf {
    images
        .join(config::IMAGE_WORK_DIR)
        .join(config::IMAGE_PACKAGE)
}

fn size(file: &Path) -> u64 {
    std::fs::metadata(file).map_or(0, |meta| meta.len())
}

/// What a setup is doing now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
    #[default]
    Checking,
    Downloading,
    Unpacking,
}

#[derive(Clone, Copy, Debug)]
pub struct Step {
    pub stage: Stage,
    /// Bytes of this stage done, of `total`; zero `total` where it is not known.
    pub done: u64,
    pub total: u64,
    /// What was already done when the stage began, and when that was: the rate since.
    pub base: u64,
    pub since: Instant,
}

impl Default for Step {
    fn default() -> Self {
        Self {
            stage: Stage::default(),
            done: 0,
            total: 0,
            base: 0,
            since: Instant::now(),
        }
    }
}

/// How far a download is, shared with the window, which may also ask it to stop.
#[derive(Default)]
pub struct Progress {
    pub cancel: AtomicBool,
    step: Mutex<Step>,
}

impl Progress {
    pub fn step(&self) -> Step {
        *self.step.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn begin(&self, stage: Stage, done: u64, total: u64) {
        *self.step.lock().unwrap_or_else(PoisonError::into_inner) = Step {
            stage,
            done,
            total,
            base: done,
            since: Instant::now(),
        };
    }

    pub(crate) fn reached(&self, done: u64) {
        let mut step = self.step.lock().unwrap_or_else(PoisonError::into_inner);
        step.done = done;
    }
}

/// Where the image comes from: Google's build site, or a test's stand-in for it.
pub struct Source {
    pub page: String,
    /// What every package's download address starts with.
    pub links: String,
    pub package: String,
    /// The protocols curl may use, as its `--proto` takes them.
    pub protocols: &'static str,
}

impl Source {
    pub fn google() -> Self {
        let (site, package) = (config::ANDROID_IMAGES_URL, config::ANDROID_PACKAGE);
        Self {
            page: format!("{site}/{package}"),
            links: config::ANDROID_PACKAGES_URL.to_owned(),
            package: package.to_owned(),
            protocols: "=https",
        }
    }

    /// The folder this image ends up in, under `images`.
    pub fn folder(&self, images: &Path) -> PathBuf {
        images.join(Path::new(&self.package).with_extension(""))
    }

    /// What the size file says of this package at `length` bytes. With its name, so that what an
    /// older Proteus left of another build is never taken for this one's.
    fn stamp(&self, length: u64) -> String {
        format!("{length} {}", self.package)
    }

    /// Bytes of an earlier, cut-off download of it.
    pub fn part(images: &Path) -> u64 {
        size(&package(images))
    }
}

/// Downloads the image, unless it is here already; blocks, and gives its folder.
pub fn download(progress: &Progress) -> Result<PathBuf, String> {
    download_from(&Source::google(), &images_dir()?, progress)
}

/// `download` from `source` into `images`. What a cut-off try left is kept and carried on from;
/// the image takes its final name only once it is whole, so a cut one never looks usable.
pub fn download_from(
    source: &Source,
    images: &Path,
    progress: &Progress,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(images).map_err(copy::setup_unfinished)?;
    let lock = update::lock(images, copy::IMAGE_BUSY)?;
    let folder = source.folder(images);
    if folder.join(config::SYSTEM_IMAGE).is_file() {
        return Ok(folder);
    }
    let work = images.join(config::IMAGE_WORK_DIR);
    let unpacked = work.join(config::IMAGE_UNPACK_DIR);
    // Before any look at the free room, as a cut-off unpacking can hold gigabytes of it.
    let _ = std::fs::remove_dir_all(&unpacked);
    std::fs::create_dir_all(&work).map_err(copy::setup_unfinished)?;
    let package = package(images);
    let whole = work.join(PACKAGE_SIZE_FILE);
    // A whole package needs no connection at all.
    if !says(&whole, &source.stamp(size(&package))) {
        fetch_package(source, &work, &package, &whole, &lock, progress)?;
    }
    check_room(images, config::IMAGE_UNPACKED_BYTES)?;

    std::fs::create_dir_all(&unpacked).map_err(copy::setup_unfinished)?;
    progress.begin(Stage::Unpacking, 0, config::IMAGE_UNPACKED_BYTES);
    unpack(&package, &unpacked, &lock, progress)?;
    if !unpacked.join(config::SYSTEM_IMAGE).is_file() {
        let _ = std::fs::remove_file(&package);
        return Err(copy::DOWNLOAD_BROKEN.to_owned());
    }
    install(&unpacked, &folder).map_err(copy::setup_unfinished)?;
    let _ = std::fs::remove_dir_all(&work);
    Ok(folder)
}

/// Gives back the room a cut-off unpacking holds, unless a download is at work there.
pub fn tidy(images: &Path) {
    if let Ok(_lock) = update::lock(images, copy::IMAGE_BUSY) {
        let unpacked = images.join(config::IMAGE_WORK_DIR);
        let _ = std::fs::remove_dir_all(unpacked.join(config::IMAGE_UNPACK_DIR));
    }
}

/// Moves the unpacked files to `folder`, each safely on the disk first. The folder may be there
/// with other files in it (someone's Android data, even), which stay. The system image goes
/// last: a folder that has it is whole.
fn install(unpacked: &Path, folder: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    let mut names = Vec::new();
    for entry in std::fs::read_dir(unpacked)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            // Windows flushes only a file opened for writing.
            let file = std::fs::File::options().write(true).open(entry.path())?;
            file.sync_all()?;
        }
        names.push(entry.file_name());
    }
    names.sort_by_key(|name| name == config::SYSTEM_IMAGE);
    for name in names {
        std::fs::rename(unpacked.join(&name), folder.join(&name))?;
    }
    Ok(())
}

fn says(file: &Path, stamp: &str) -> bool {
    std::fs::read_to_string(file).is_ok_and(|text| text == stamp)
}

/// Gets the rest of the package, with a fresh address: Google's run out.
fn fetch_package(
    source: &Source,
    work: &Path,
    package: &Path,
    whole: &Path,
    lock: &std::fs::File,
    progress: &Progress,
) -> Result<(), String> {
    let curl = |args: &[&std::ffi::OsStr], done: &dyn Fn() -> u64| {
        let mut command = Command::new(update::CURL);
        command
            .args(update::CURL_ARGS)
            // These come after, so they win. No retries of curl's own: each would cut the file
            // back to where this try began, and the button is the retry.
            .args([
                "--proto",
                source.protocols,
                "--proto-redir",
                source.protocols,
            ])
            .args(["--retry", "0"])
            .args(args);
        let (status, said) = run(&mut command, lock, progress, done).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                copy::DOWNLOAD_NEEDS_CURL.to_owned()
            } else {
                copy::setup_unfinished(err)
            }
        })?;
        match status {
            Some(0) => Ok(()),
            code => Err(curl_failed(code, &said)),
        }
    };
    let page = work.join(PAGE_FILE);
    curl(&["-o".as_ref(), page.as_ref(), source.page.as_ref()], &|| 0)?;
    let page = std::fs::read(&page).map_err(copy::setup_unfinished)?;
    let link = package_link(&String::from_utf8_lossy(&page), &source.links)?;
    // One byte asked for, only to be told how long the whole is.
    let headers = work.join(HEADERS_FILE);
    let first = work.join(PAGE_FILE);
    curl(
        &[
            "-r".as_ref(),
            "0-0".as_ref(),
            "-D".as_ref(),
            headers.as_ref(),
            "-o".as_ref(),
            first.as_ref(),
            link.as_ref(),
        ],
        &|| 0,
    )?;
    let headers = std::fs::read_to_string(&headers).map_err(copy::setup_unfinished)?;
    let total = total_size(&headers).ok_or_else(|| copy::DOWNLOAD_REFUSED.to_owned())?;
    let stamp = source.stamp(total);
    if package.exists() && (size(package) > total || !says(whole, &stamp)) {
        std::fs::remove_file(package).map_err(copy::setup_unfinished)?;
    }
    std::fs::write(whole, stamp).map_err(copy::setup_unfinished)?;
    let have = size(package);
    if have < total {
        let images = work.parent().unwrap_or(work);
        check_room(images, total - have + config::IMAGE_UNPACKED_BYTES)?;
        progress.begin(Stage::Downloading, have, total);
        curl(
            &[
                "-C".as_ref(),
                "-".as_ref(),
                "-o".as_ref(),
                package.as_ref(),
                link.as_ref(),
            ],
            &|| size(package),
        )?;
    }
    if size(package) != total {
        return Err(copy::DOWNLOAD_STOPPED.to_owned());
    }
    Ok(())
}

fn check_room(dir: &Path, needed: u64) -> Result<(), String> {
    match instance::free_bytes(dir) {
        Some(free) if free < needed => Err(copy::no_room_for_android(needed)),
        _ => Ok(()),
    }
}

/// What to do about curl's exit `code` (its manual's numbers).
fn curl_failed(code: Option<i32>, said: &str) -> String {
    match code {
        Some(5..=7) => copy::DOWNLOAD_OFFLINE.to_owned(),
        Some(18 | 28 | 52 | 55 | 56 | 92) => copy::DOWNLOAD_STOPPED.to_owned(),
        Some(22 | 33 | 36) => copy::DOWNLOAD_REFUSED.to_owned(),
        Some(23) => copy::no_room_for_android(config::IMAGE_UNPACKED_BYTES),
        Some(35 | 60) => copy::DOWNLOAD_INSECURE.to_owned(),
        _ => copy::setup_unfinished(said.trim()),
    }
}

/// Runs `command` to its end, telling `progress` what `done` says meanwhile, and stops it when
/// asked to. It holds `lock` as its input: should this program be killed, the download's lock
/// stays taken until the child is gone too, so two never write one file.
fn run(
    command: &mut Command,
    lock: &std::fs::File,
    progress: &Progress,
    done: &dyn Fn() -> u64,
) -> std::io::Result<(Option<i32>, String)> {
    let mut child = crate::no_console_window(command)
        .stdin(lock.try_clone()?)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    // Read as it comes, so a talkative child never fills the pipe and waits for good.
    let errors = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut said = Vec::new();
            let _ = std::io::Read::read_to_end(&mut pipe, &mut said);
            String::from_utf8_lossy(&said).into_owned()
        })
    });
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if progress.cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            break child.wait()?;
        }
        let now = done();
        if now > 0 {
            progress.reached(now);
        }
        std::thread::sleep(config::SETUP_JOB_POLL);
    };
    let said = errors.and_then(|job| job.join().ok()).unwrap_or_default();
    Ok((status.code(), said))
}

fn unpack(
    package: &Path,
    into: &Path,
    lock: &std::fs::File,
    progress: &Progress,
) -> Result<(), String> {
    // GNU tar reads no zip archives; the tar Windows ships does.
    let mut command = if cfg!(windows) {
        let mut tar = Command::new("tar");
        tar.arg("-xf").arg(package).arg("-C").arg(into);
        tar
    } else {
        let mut unzip = Command::new("unzip");
        unzip.arg("-o").arg("-q").arg(package).arg("-d").arg(into);
        unzip
    };
    let written = || {
        std::fs::read_dir(into)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| size(&entry.path()))
            .sum()
    };
    let (status, said) = run(&mut command, lock, progress, &written).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            copy::UNPACKER_MISSING.to_owned()
        } else {
            copy::image_unpack_failed(&err.to_string())
        }
    })?;
    if status == Some(0) {
        return Ok(());
    }
    // Stopped here, or killed by the system: the package is not to blame.
    if progress.cancel.load(Ordering::SeqCst) || status.is_none() {
        return Err(copy::DOWNLOAD_STOPPED.to_owned());
    }
    // A full disk is not the package's fault: it is kept. Anything else and it is bad, and
    // would fail the same way at every press.
    let full = status == Some(UNZIP_DISK_FULL)
        || instance::free_bytes(into).is_some_and(|free| free < config::IMAGE_UNPACKED_BYTES);
    if full {
        return Err(copy::no_room_for_android(config::IMAGE_UNPACKED_BYTES));
    }
    log::warn!("{}", copy::image_unpack_failed(said.trim()));
    let _ = std::fs::remove_file(package);
    Err(copy::DOWNLOAD_BROKEN.to_owned())
}

/// The length of the whole file, from the headers of an answer to a request for a part of it.
fn total_size(headers: &str) -> Option<u64> {
    headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-range"))
        .filter_map(|(_, range)| range.trim().rsplit('/').next()?.parse().ok())
        .next_back()
}

/// The signed download address in an artifact's `page`, where it stands in a script's string.
fn package_link(page: &str, links: &str) -> Result<String, String> {
    page.find(links)
        .and_then(|start| page[start..].split('"').next())
        .map(|link| link.replace("\\u0026", "&"))
        .ok_or_else(|| copy::IMAGE_NOT_LISTED.to_owned())
}

#[cfg(test)]
pub mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// A stand-in for Google's site on this machine: the page at `/page/…`, the package at
    /// `/files/…`, honouring ranges.
    pub struct Site {
        pub source: Source,
        /// Bytes of the package sent out, and how many the next answer sends before hanging up.
        pub sent: Arc<AtomicUsize>,
        pub cut: Arc<AtomicUsize>,
    }

    pub fn site(package: Vec<u8>) -> Site {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (sent, cut) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(usize::MAX)),
        );
        let source = Source {
            page: format!("{base}/page/image.zip"),
            links: format!("{base}/files/"),
            package: "image.zip".to_owned(),
            protocols: "=http",
        };
        let link = format!("{base}/files/image.zip");
        let (count, limit) = (Arc::clone(&sent), Arc::clone(&cut));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                let range = lines
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| line.strip_prefix("Range: bytes=").map(str::to_owned));
                if request.contains("/page/") {
                    let body = format!("var x = \"{link}\";");
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all((head + &body).as_bytes());
                    continue;
                }
                // Programs that look at every new local port ask for other things.
                if !request.contains("/files/") {
                    let _ =
                        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                    continue;
                }
                let (from, to) = range.map_or((0, package.len() - 1), |range| {
                    let (from, to) = range.split_once('-').unwrap();
                    (
                        from.parse().unwrap(),
                        to.parse().unwrap_or(package.len() - 1),
                    )
                });
                let body = &package[from..=to];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes \
                     {from}-{to}/{}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    package.len()
                );
                let _ = stream.write_all(head.as_bytes());
                // Only a real download is cut, not the one byte asked for first.
                let most = if body.len() > 1 {
                    limit.swap(usize::MAX, Ordering::SeqCst)
                } else {
                    usize::MAX
                };
                let body = &body[..body.len().min(most)];
                count.fetch_add(body.len(), Ordering::SeqCst);
                let _ = stream.write_all(body);
                // Hangs up, then waits for the other side to have it all.
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let _ = stream.read(&mut [0]);
            }
        });
        Site { source, sent, cut }
    }

    pub fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("proteus-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A zip holding a `super.img` of `bytes` bytes, made with the system's own tools.
    pub fn stand_in(dir: &Path, bytes: usize) -> Vec<u8> {
        // Noise: the tools compress, and the package must stay about as long as what it holds.
        let mut noise = 1u32;
        let image: Vec<u8> = std::iter::repeat_with(|| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (noise >> 24) as u8
        })
        .take(bytes)
        .collect();
        std::fs::write(dir.join(config::SYSTEM_IMAGE), image).unwrap();
        let mut zip = if cfg!(windows) {
            let mut tar = Command::new("tar");
            tar.args(["-a", "-cf", "made.zip", config::SYSTEM_IMAGE]);
            tar
        } else {
            let mut zip = Command::new("zip");
            zip.args(["-q", "made.zip", config::SYSTEM_IMAGE]);
            zip
        };
        assert!(zip.current_dir(dir).status().unwrap().success());
        std::fs::read(dir.join("made.zip")).unwrap()
    }

    #[test]
    fn a_cut_download_carries_on_and_a_whole_one_is_not_fetched_again() {
        let dir = scratch("image-resume");
        let zip = stand_in(&dir, 300_000);
        let (len, site) = (zip.len(), site(zip));
        let images = dir.join("images");
        let progress = Progress::default();
        site.cut.store(100_000, Ordering::SeqCst);
        let cut = download_from(&site.source, &images, &progress);
        assert_eq!(cut.unwrap_err(), copy::DOWNLOAD_STOPPED);
        assert_eq!(Source::part(&images), 100_000, "what arrived is kept");
        assert!(!site.source.folder(&images).exists());

        site.sent.store(0, Ordering::SeqCst);
        let folder = download_from(&site.source, &images, &progress).unwrap();
        assert_eq!(size(&folder.join(config::SYSTEM_IMAGE)), 300_000);
        assert_eq!(
            site.sent.load(Ordering::SeqCst),
            len - 100_000 + 1,
            "only the rest, and the byte that asks the length"
        );
        assert_eq!(progress.step().stage, Stage::Unpacking);
        assert!(!images.join(config::IMAGE_WORK_DIR).exists());
        site.sent.store(0, Ordering::SeqCst);
        assert_eq!(
            download_from(&site.source, &images, &progress).unwrap(),
            folder
        );
        assert_eq!(site.sent.load(Ordering::SeqCst), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_another_build_left_is_not_used_and_other_files_in_the_folder_stay() {
        let dir = scratch("image-other");
        let site = site(stand_in(&dir, 50_000));
        let images = dir.join("images");
        let work = images.join(config::IMAGE_WORK_DIR);
        // An older Proteus fetched another build whole; the unpacking after it was cut off.
        std::fs::create_dir_all(work.join(config::IMAGE_UNPACK_DIR)).unwrap();
        std::fs::write(package(&images), [7; 900]).unwrap();
        std::fs::write(work.join(PACKAGE_SIZE_FILE), "900 other.zip").unwrap();
        // The image's folder lost its system image, and holds an Android's data.
        let folder = site.source.folder(&images);
        std::fs::create_dir_all(folder.join("proteus-data")).unwrap();
        std::fs::write(folder.join("proteus-data/userdata.img"), "mine").unwrap();
        tidy(&images);
        assert!(!work.join(config::IMAGE_UNPACK_DIR).exists());
        let got = download_from(&site.source, &images, &Progress::default()).unwrap();
        assert_eq!(got, folder);
        assert_eq!(size(&folder.join(config::SYSTEM_IMAGE)), 50_000);
        let kept = std::fs::read_to_string(folder.join("proteus-data/userdata.img")).unwrap();
        assert_eq!(kept, "mine");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_package_is_removed_so_the_next_press_gets_a_good_one() {
        let dir = scratch("image-broken");
        let site = site(vec![1; 5000]);
        let images = dir.join("images");
        let got = download_from(&site.source, &images, &Progress::default());
        assert_eq!(got.unwrap_err(), copy::DOWNLOAD_BROKEN);
        assert_eq!(Source::part(&images), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_connection_says_so_and_keeps_what_there_is() {
        let dir = scratch("image-offline");
        // A port nothing listens on any more.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let source = Source {
            page: format!("http://{port}/page"),
            links: format!("http://{port}/"),
            package: "image.zip".to_owned(),
            protocols: "=http",
        };
        let images = dir.join("images");
        std::fs::create_dir_all(images.join(config::IMAGE_WORK_DIR)).unwrap();
        std::fs::write(package(&images), [1; 10]).unwrap();
        let got = download_from(&source, &images, &Progress::default());
        assert_eq!(got.unwrap_err(), copy::DOWNLOAD_OFFLINE);
        assert_eq!(Source::part(&images), 10);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_a_curl_code_means() {
        assert_eq!(curl_failed(Some(6), ""), copy::DOWNLOAD_OFFLINE);
        assert_eq!(curl_failed(Some(28), ""), copy::DOWNLOAD_STOPPED);
        assert_eq!(curl_failed(Some(22), ""), copy::DOWNLOAD_REFUSED);
        assert!(curl_failed(Some(23), "").contains("GB"));
    }

    #[test]
    fn the_download_address_is_taken_out_of_the_page() {
        let base = config::ANDROID_PACKAGES_URL;
        let page = format!(r#"{{"artifactUrl":"{base}x.zip?A=b\u0026Expires=1","more":"y"}}"#);
        assert_eq!(
            package_link(&page, base).unwrap(),
            format!("{base}x.zip?A=b&Expires=1")
        );
        assert!(package_link("no link here", base).is_err());
    }

    /// The whole path against the real site: about 1.1 GB. Set `PROTEUS_HOME` to a scratch folder.
    #[test]
    #[ignore = "downloads the Android image from Google"]
    fn downloads_the_real_image() {
        assert!(std::env::var_os(config::PROTEUS_HOME_VARIABLE).is_some());
        let progress = Progress::default();
        let folder = download(&progress).unwrap();
        assert!(folder.join(config::SYSTEM_IMAGE).is_file());
        assert_eq!(
            download(&progress).unwrap(),
            folder,
            "a second press finds it"
        );
        assert_eq!(received(), 0, "nothing is left of the package");
        println!("{}", folder.display());
    }
}
