//! Installing apps into the guest: one APK, a directory of split APKs, or an `.apks` / `.xapk`
//! archive, with the OBB files an archive carries.
//!
//! A single APK goes in with `cmd package install`; several go in through one package-manager
//! install session, so that a base APK and its splits arrive together. OBB files are copied to
//! the same place in the guest's shared storage that they have in the archive (`Android/obb/...`).

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

use crate::adb::{self, Input};
use crate::config::GUEST_SHARED_STORAGE;
use crate::copy;

const APK_EXTENSION: &str = "apk";
/// Archives of APKs: one of these is installed, so that a damaged one says why.
const APP_ARCHIVE_EXTENSIONS: [&str; 3] = ["apks", "xapk", "apkm"];
/// A plain archive, installed only if it has an app in it.
const ZIP_EXTENSION: &str = "zip";
/// Where OBB files sit inside an archive, and so in the guest's shared storage.
const OBB_PREFIX: &str = "Android/obb/";
/// The folders of an `.apks` archive made by Google's bundletool.
const SPLITS_PREFIX: &str = "splits/";
const STANDALONES_PREFIX: &str = "standalones/";
const SUCCESS: &str = "Success";

const ZIP_END_SIGNATURE: u32 = 0x0605_4b50;
const ZIP_CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const ZIP_LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const ZIP_END_LEN: usize = 22;
const ZIP_CENTRAL_LEN: usize = 46;
const ZIP_LOCAL_LEN: usize = 30;
/// The end record can be followed by a comment of up to this many bytes.
const ZIP_MAX_COMMENT: usize = 0xffff;
const ZIP_STORED: u16 = 0;
const ZIP_DEFLATED: u16 = 8;
/// A size, place or count this large means the real one is in a ZIP64 record.
const ZIP64_MARK: u32 = u32::MAX;
const ZIP64_COUNT_MARK: u16 = u16::MAX;
/// Says where the ZIP64 end record is; sits right before the ordinary end record.
const ZIP64_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;
const ZIP64_LOCATOR_LEN: usize = 20;
const ZIP64_END_SIGNATURE: u32 = 0x0606_4b50;
const ZIP64_END_LEN: usize = 56;
/// The extra field of a central entry that holds its ZIP64 sizes and place.
const ZIP64_EXTRA: u16 = 1;

/// One entry of an archive.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    name: String,
    method: u16,
    compressed: u64,
    size: u64,
    /// Where its local header starts.
    offset: u64,
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from(u32_at(bytes, at)) | u64::from(u32_at(bytes, at + 4)) << 32
}

/// The ZIP64 numbers in a central entry's extra fields; empty if it has none.
fn zip64_extra(mut extra: &[u8]) -> &[u8] {
    while extra.len() >= 4 {
        let end = 4 + usize::from(u16_at(extra, 2));
        let Some(field) = extra.get(4..end) else {
            break;
        };
        if u16_at(extra, 0) == ZIP64_EXTRA {
            return field;
        }
        extra = &extra[end..];
    }
    &[]
}

fn bad_archive() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, copy::INSTALL_BAD_ARCHIVE)
}

/// Lists the entries of a zip archive from its central directory.
fn zip_entries<R: Read + Seek>(archive: &mut R) -> io::Result<Vec<Entry>> {
    let length = archive.seek(SeekFrom::End(0))?;
    let tail_len = length.min((ZIP64_LOCATOR_LEN + ZIP_END_LEN + ZIP_MAX_COMMENT) as u64);
    archive.seek(SeekFrom::Start(length - tail_len))?;
    let mut tail = vec![0; tail_len as usize];
    archive.read_exact(&mut tail)?;
    if tail.len() < ZIP_END_LEN {
        return Err(bad_archive());
    }
    let end = (0..=tail.len().saturating_sub(ZIP_END_LEN))
        .rev()
        .find(|&at| u32_at(&tail, at) == ZIP_END_SIGNATURE)
        .ok_or_else(bad_archive)?;
    let mut count = u64::from(u16_at(&tail, end + 10));
    let mut directory_len = u64::from(u32_at(&tail, end + 12));
    let mut directory_at = u64::from(u32_at(&tail, end + 16));
    let locator = end
        .checked_sub(ZIP64_LOCATOR_LEN)
        .filter(|&at| u32_at(&tail, at) == ZIP64_LOCATOR_SIGNATURE);
    if let Some(locator) = locator
        && (count == u64::from(ZIP64_COUNT_MARK)
            || [directory_len, directory_at].contains(&ZIP64_MARK.into()))
    {
        archive.seek(SeekFrom::Start(u64_at(&tail, locator + 8)))?;
        let mut record = [0; ZIP64_END_LEN];
        archive.read_exact(&mut record)?;
        if u32_at(&record, 0) != ZIP64_END_SIGNATURE {
            return Err(bad_archive());
        }
        count = u64_at(&record, 32);
        directory_len = u64_at(&record, 40);
        directory_at = u64_at(&record, 48);
    }
    if directory_at
        .checked_add(directory_len)
        .is_none_or(|directory_end| directory_end > length)
    {
        return Err(bad_archive());
    }
    archive.seek(SeekFrom::Start(directory_at))?;
    let mut directory = vec![0; directory_len as usize];
    archive.read_exact(&mut directory)?;
    let mut entries = Vec::new();
    let mut at = 0;
    for _ in 0..count {
        let header = directory
            .get(at..at + ZIP_CENTRAL_LEN)
            .ok_or_else(bad_archive)?;
        if u32_at(header, 0) != ZIP_CENTRAL_SIGNATURE {
            return Err(bad_archive());
        }
        let name_at = at + ZIP_CENTRAL_LEN;
        let extra_at = name_at + usize::from(u16_at(header, 28));
        let comment_at = extra_at + usize::from(u16_at(header, 30));
        let name = directory.get(name_at..extra_at).ok_or_else(bad_archive)?;
        let name = String::from_utf8_lossy(name).into_owned();
        let extra = directory
            .get(extra_at..comment_at)
            .ok_or_else(bad_archive)?;
        // In this order, and only those the header has no room for.
        let mut large = zip64_extra(extra).as_chunks().0.iter();
        let mut number = |at| match u32_at(header, at) {
            ZIP64_MARK => large
                .next()
                .map(|bytes| u64::from_le_bytes(*bytes))
                .ok_or_else(bad_archive),
            small => Ok(small.into()),
        };
        let (size, compressed, offset) = (number(24)?, number(20)?, number(42)?);
        entries.push(Entry {
            name,
            method: u16_at(header, 10),
            compressed,
            size,
            offset,
        });
        at = comment_at + usize::from(u16_at(header, 32));
    }
    Ok(entries)
}

/// Inflates a deflated entry as it is read, so an app of any size takes no memory to speak of.
struct Inflater<R> {
    packed: BufReader<R>,
    state: Box<InflateState>,
    /// Bytes the entry's size says are still to come.
    left: u64,
    ended: bool,
}

impl<R: Read> Read for Inflater<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while !self.ended && !out.is_empty() {
            let packed = self.packed.fill_buf()?;
            let cut_short = packed.is_empty();
            let step = inflate(&mut self.state, packed, out, MZFlush::None);
            self.packed.consume(step.bytes_consumed);
            let written = step.bytes_written;
            self.left = self
                .left
                .checked_sub(written as u64)
                .ok_or_else(bad_archive)?;
            match step.status {
                Ok(MZStatus::StreamEnd) if self.left == 0 => self.ended = true,
                Ok(MZStatus::Ok) => {}
                // It could not go on without more input, which the next round brings.
                Err(MZError::Buf) if !cut_short => {}
                _ => return Err(bad_archive()),
            }
            if written > 0 {
                return Ok(written);
            }
        }
        Ok(0)
    }
}

/// Opens one entry of an archive for reading.
fn zip_open<'a, R: Read + Seek + 'a>(
    mut archive: R,
    entry: &Entry,
) -> io::Result<Box<dyn Read + 'a>> {
    archive.seek(SeekFrom::Start(entry.offset))?;
    let mut local = [0; ZIP_LOCAL_LEN];
    archive.read_exact(&mut local)?;
    if u32_at(&local, 0) != ZIP_LOCAL_SIGNATURE {
        return Err(bad_archive());
    }
    let skip = i64::from(u16_at(&local, 26)) + i64::from(u16_at(&local, 28));
    archive.seek(SeekFrom::Current(skip))?;
    let data = archive.take(entry.compressed);
    match entry.method {
        ZIP_STORED if entry.compressed == entry.size => Ok(Box::new(data)),
        ZIP_DEFLATED => Ok(Box::new(Inflater {
            packed: BufReader::new(data),
            state: InflateState::new_boxed(DataFormat::Raw),
            left: entry.size,
            ended: false,
        })),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            copy::INSTALL_BAD_ARCHIVE,
        )),
    }
}

/// Where the parts of an install come from.
#[derive(Debug, PartialEq, Eq)]
enum Parts {
    /// APK files, with their sizes.
    Files(Vec<(PathBuf, u64)>),
    /// An archive, with the entries that are APKs and the entries that are OBB files.
    Archive {
        path: PathBuf,
        apks: Vec<Entry>,
        obbs: Vec<Entry>,
    },
}

pub fn is_apk(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(APK_EXTENSION))
}

/// Whether `path` is to be installed rather than copied. A folder or an app's extension always is,
/// so that a damaged app says why; a `.zip` only if there is an app in it.
pub fn is_app(path: &Path) -> bool {
    let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
    path.is_dir()
        || [APK_EXTENSION]
            .iter()
            .chain(&APP_ARCHIVE_EXTENSIONS)
            .any(|app| extension == *app)
        || (extension == ZIP_EXTENSION && parts(path).is_ok())
}

/// Works out what installing `path` means: which APKs, and which OBB files.
fn parts(path: &Path) -> io::Result<Parts> {
    let metadata = std::fs::metadata(path)?;
    if metadata.is_dir() {
        let mut apks = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_file() && is_apk(&name.to_string_lossy()) {
                apks.push((entry.path(), entry.metadata()?.len()));
            }
        }
        apks.sort();
        if apks.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                copy::INSTALL_NOTHING,
            ));
        }
        return Ok(Parts::Files(apks));
    }
    if is_apk(&path.to_string_lossy()) {
        return Ok(Parts::Files(vec![(path.to_owned(), metadata.len())]));
    }
    // Anything else has to be an archive of APKs: .apks, .xapk, .apkm or a plain .zip.
    let entries = zip_entries(&mut File::open(path)?)?;
    let (mut apks, mut obbs) = (Vec::new(), Vec::new());
    for entry in entries {
        if entry.name.ends_with('/') || entry.name.split('/').any(|part| part == "..") {
            continue;
        }
        if entry.name.starts_with(OBB_PREFIX) {
            obbs.push(entry);
        } else if is_apk(&entry.name) {
            apks.push(entry);
        }
    }
    // bundletool puts whole apps for old Androids beside the splits: a second copy of the app.
    if apks.iter().any(|apk| apk.name.starts_with(SPLITS_PREFIX)) {
        apks.retain(|apk| !apk.name.starts_with(STANDALONES_PREFIX));
    }
    if apks.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            copy::INSTALL_NOTHING,
        ));
    }
    Ok(Parts::Archive {
        path: path.to_owned(),
        apks,
        obbs,
    })
}

/// Fails with what the package manager said unless it said it succeeded.
fn succeeded(said: &str) -> io::Result<()> {
    if said.trim_start().starts_with(SUCCESS) {
        Ok(())
    } else {
        Err(io::Error::other(copy::install_refused(said.trim())))
    }
}

/// The session number in "Success: created install session [1234]".
fn session_number(said: &str) -> Option<u32> {
    let (_, rest) = said.split_once('[')?;
    rest.split_once(']')?.0.parse().ok()
}

fn exec_text(port: u16, command: &str, input: Option<Input<'_>>) -> io::Result<String> {
    let mut printed = Vec::new();
    adb::exec(port, command, input, &mut printed)?;
    Ok(String::from_utf8_lossy(&printed).into_owned())
}

/// One APK to install: its name, size, and where to read it.
struct Apk<'a> {
    name: String,
    size: u64,
    reader: Box<dyn Read + 'a>,
}

/// Installs `apks` through one install session, which the package manager commits as a whole.
fn install_session(
    port: u16,
    apks: &mut dyn Iterator<Item = io::Result<Apk<'_>>>,
    total: u64,
) -> io::Result<()> {
    let created = exec_text(
        port,
        &format!("cmd package install-create -S {total}"),
        None,
    )?;
    succeeded(&created)?;
    let session = session_number(&created)
        .ok_or_else(|| io::Error::other(copy::install_refused(created.trim())))?;
    let written = (|| {
        for apk in apks {
            let mut apk = apk?;
            let command = format!(
                "cmd package install-write -S {} {session} {} -",
                apk.size,
                adb::quote(&apk.name)
            );
            let input = Input {
                reader: &mut apk.reader,
                length: apk.size,
            };
            succeeded(&exec_text(port, &command, Some(input))?)?;
        }
        succeeded(&exec_text(
            port,
            &format!("cmd package install-commit {session}"),
            None,
        )?)
    })();
    if written.is_err() {
        // A session left open keeps its files in the guest until it expires.
        let _ = exec_text(
            port,
            &format!("cmd package install-abandon {session}"),
            None,
        );
    }
    written
}

/// Copies one OBB file into the guest's shared storage at the path it has in the archive.
fn push_obb(port: u16, name: &str, size: u64, reader: &mut dyn Read) -> io::Result<()> {
    push(
        port,
        &format!("{GUEST_SHARED_STORAGE}/{name}"),
        size,
        reader,
    )
}

/// The folder a guest path is in; `/` for a file at the top (which `rsplit_once` gives as "").
pub fn guest_parent(path: &str) -> &str {
    path.rsplit_once('/')
        .map(|(dir, _)| dir)
        .filter(|dir| !dir.is_empty())
        .unwrap_or("/")
}

/// Copies `size` bytes from `reader` into the guest at `target`, making its folder if missing.
pub fn push(port: u16, target: &str, size: u64, reader: &mut dyn Read) -> io::Result<()> {
    let directory = guest_parent(target);
    // `head -c` stops after the file's length, because an exec stream has no end-of-input signal.
    let command = format!(
        "mkdir -p {dir} && head -c {size} > {file} && echo {SUCCESS}",
        dir = adb::quote(directory),
        file = adb::quote(target),
    );
    let said = exec_text(
        port,
        &format!("sh -c {}", adb::quote(&command)),
        Some(Input {
            reader,
            length: size,
        }),
    )?;
    // The caller says the copy failed; Android's own words say why (not "refused the app").
    if said.trim_start().starts_with(SUCCESS) {
        Ok(())
    } else {
        Err(io::Error::other(said.trim().to_owned()))
    }
}

/// Installs the app at `path` into the guest whose `adb` is on loopback `port`.
pub fn install(port: u16, path: &Path) -> io::Result<()> {
    match parts(path)? {
        Parts::Files(files) if files.len() == 1 => {
            let (file, size) = &files[0];
            let mut reader = File::open(file)?;
            let input = Input {
                reader: &mut reader,
                length: *size,
            };
            succeeded(&exec_text(
                port,
                &format!("cmd package install -S {size}"),
                Some(input),
            )?)
        }
        Parts::Files(files) => {
            let total = files.iter().map(|(_, size)| size).sum();
            let mut apks = files.iter().map(|(file, size)| {
                Ok(Apk {
                    name: file
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    size: *size,
                    reader: Box::new(File::open(file)?),
                })
            });
            install_session(port, &mut apks, total)
        }
        Parts::Archive { path, apks, obbs } => {
            let total = apks.iter().map(|entry| entry.size).sum();
            // Read through once first: a damaged OBB file must not replace a good one in the guest.
            // (A damaged APK only fails its install session.)
            for entry in obbs.iter().filter(|entry| entry.method == ZIP_DEFLATED) {
                io::copy(&mut zip_open(File::open(&path)?, entry)?, &mut io::sink())?;
            }
            let mut readers = apks.iter().map(|entry| {
                let name = entry
                    .name
                    .rsplit('/')
                    .next()
                    .unwrap_or(&entry.name)
                    .to_owned();
                Ok(Apk {
                    name,
                    size: entry.size,
                    reader: zip_open(File::open(&path)?, entry)?,
                })
            });
            install_session(port, &mut readers, total)?;
            let mut archive = File::open(&path)?;
            for entry in &obbs {
                let mut reader = zip_open(&mut archive, entry)?;
                push_obb(port, &entry.name, entry.size, &mut reader)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn apps_are_installed_and_other_files_are_not() {
        let dir = std::env::temp_dir().join(format!("proteus-is-app-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let written = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        assert!(is_app(&dir));
        assert!(is_app(&written("A.APK", b"damaged")));
        assert!(is_app(&written("a.xapk", b"damaged")));
        assert!(is_app(&written(
            "a.zip",
            &zip(&[("base.apk", b"x", false)])
        )));
        assert!(!is_app(&written(
            "save.zip",
            &zip(&[("slot", b"x", false)])
        )));
        assert!(!is_app(&written("broken.zip", b"damaged")));
        assert!(!is_app(&written("photo.jpg", b"x")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_guest_path_is_in_its_folder_and_a_top_level_one_in_the_root() {
        assert_eq!(
            guest_parent("/sdcard/Android/obb/a.obb"),
            "/sdcard/Android/obb"
        );
        assert_eq!(guest_parent("/x"), "/");
        assert_eq!(guest_parent("x"), "/");
    }

    /// What a zip archive carries besides its entries' names and data.
    #[derive(Default)]
    struct Padding {
        /// Bytes of extra field in each local header (zipalign pads these).
        local_extra: usize,
        /// Bytes of extra field in each central entry.
        central_extra: usize,
        /// Bytes of comment in each central entry.
        central_comment: usize,
        /// The archive comment after the end-of-central-directory record.
        archive_comment: Vec<u8>,
        /// Every size and place is in ZIP64 records, as in an archive over 4 GiB.
        zip64: bool,
    }

    /// A zip archive with these entries, each stored or deflated as asked.
    fn zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        zip_padded(entries, &Padding::default())
    }

    fn zip_padded(entries: &[(&str, &[u8], bool)], padding: &Padding) -> Vec<u8> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        for (name, data, deflate) in entries {
            let packed = if *deflate {
                miniz_oxide::deflate::compress_to_vec(data, 6)
            } else {
                data.to_vec()
            };
            let method = if *deflate { ZIP_DEFLATED } else { ZIP_STORED };
            let offset = out.len() as u32;
            let large = [data.len() as u64, packed.len() as u64, offset.into()];
            let header = |signature: u32, central: bool| {
                let marked = central && padding.zip64;
                let or_mark = |value: u32| if marked { ZIP64_MARK } else { value };
                let mut bytes = signature.to_le_bytes().to_vec();
                if central {
                    bytes.extend([20, 0]);
                }
                bytes.extend([20, 0, 0, 0]);
                bytes.extend(method.to_le_bytes());
                bytes.extend([0; 8]);
                bytes.extend(or_mark(packed.len() as u32).to_le_bytes());
                bytes.extend(or_mark(data.len() as u32).to_le_bytes());
                bytes.extend((name.len() as u16).to_le_bytes());
                let extra = if central {
                    padding.central_extra
                } else {
                    padding.local_extra
                };
                let numbers = if marked { 4 + 8 * large.len() } else { 0 };
                bytes.extend(((extra + numbers) as u16).to_le_bytes());
                if central {
                    bytes.extend((padding.central_comment as u16).to_le_bytes());
                    bytes.extend([0; 8]);
                    bytes.extend(or_mark(offset).to_le_bytes());
                }
                bytes.extend(name.as_bytes());
                if marked {
                    bytes.extend(ZIP64_EXTRA.to_le_bytes());
                    bytes.extend((8 * large.len() as u16).to_le_bytes());
                    bytes.extend(large.iter().flat_map(|number| number.to_le_bytes()));
                }
                bytes.extend(vec![0xEE; extra]);
                if central {
                    bytes.extend(vec![0xCC; padding.central_comment]);
                }
                bytes
            };
            let local = header(ZIP_LOCAL_SIGNATURE, false);
            let central = header(ZIP_CENTRAL_SIGNATURE, true);
            out.extend(local);
            out.extend(&packed);
            directory.extend(central);
        }
        let directory_at = out.len() as u32;
        out.extend(&directory);
        let (mut count, mut length, mut place) =
            (entries.len() as u16, directory.len() as u32, directory_at);
        if padding.zip64 {
            let record_at = out.len() as u64;
            out.extend(ZIP64_END_SIGNATURE.to_le_bytes());
            out.extend((ZIP64_END_LEN as u64 - 12).to_le_bytes());
            out.extend([0; 12]);
            for number in [count.into(), count.into(), length.into(), place.into()] {
                out.extend(u64::to_le_bytes(number));
            }
            out.extend(ZIP64_LOCATOR_SIGNATURE.to_le_bytes());
            out.extend([0; 4]);
            out.extend(record_at.to_le_bytes());
            out.extend(1u32.to_le_bytes());
            (count, length, place) = (ZIP64_COUNT_MARK, ZIP64_MARK, ZIP64_MARK);
        }
        out.extend(ZIP_END_SIGNATURE.to_le_bytes());
        out.extend([0; 4]);
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(length.to_le_bytes());
        out.extend(place.to_le_bytes());
        out.extend((padding.archive_comment.len() as u16).to_le_bytes());
        out.extend(&padding.archive_comment);
        out
    }

    /// Every entry of `bytes`, read back by name.
    fn read_all(bytes: Vec<u8>) -> Vec<(String, Vec<u8>)> {
        let mut archive = Cursor::new(bytes);
        zip_entries(&mut archive)
            .unwrap()
            .iter()
            .map(|entry| {
                let mut out = Vec::new();
                zip_open(&mut archive, entry)
                    .unwrap()
                    .read_to_end(&mut out)
                    .unwrap();
                (entry.name.clone(), out)
            })
            .collect()
    }

    #[test]
    fn an_entry_is_found_past_a_local_extra_field_longer_than_the_central_one() {
        let padding = Padding {
            local_extra: 8,
            central_extra: 4,
            ..Padding::default()
        };
        let bytes = zip_padded(
            &[("a.apk", b"first", false), ("b.apk", b"second", false)],
            &padding,
        );
        assert_eq!(
            read_all(bytes),
            [
                ("a.apk".into(), b"first".to_vec()),
                ("b.apk".into(), b"second".to_vec())
            ]
        );
    }

    #[test]
    fn an_archive_comment_after_the_end_record_does_not_hide_the_directory() {
        let padding = Padding {
            archive_comment: b"built by a tool".to_vec(),
            ..Padding::default()
        };
        let bytes = zip_padded(&[("a.apk", b"first", false)], &padding);
        assert_eq!(read_all(bytes), [("a.apk".into(), b"first".to_vec())]);
    }

    #[test]
    fn central_entries_with_extra_and_comment_bytes_are_all_listed() {
        let padding = Padding {
            central_extra: 6,
            central_comment: 5,
            ..Padding::default()
        };
        let bytes = zip_padded(
            &[("a.apk", b"first", false), ("b.apk", b"second", true)],
            &padding,
        );
        assert_eq!(
            read_all(bytes),
            [
                ("a.apk".into(), b"first".to_vec()),
                ("b.apk".into(), b"second".to_vec())
            ]
        );
    }

    #[test]
    fn an_archive_with_zip64_records_is_read_and_a_cut_one_refused() {
        let padding = Padding {
            zip64: true,
            archive_comment: b"large".to_vec(),
            ..Padding::default()
        };
        let bytes = zip_padded(
            &[("a.apk", b"first", false), ("b.apk", b"second", true)],
            &padding,
        );
        assert_eq!(
            read_all(bytes.clone()),
            [
                ("a.apk".into(), b"first".to_vec()),
                ("b.apk".into(), b"second".to_vec())
            ]
        );
        // Missing from the front, so every place in it is wrong.
        assert!(zip_entries(&mut Cursor::new(&bytes[1..])).is_err());
        assert_eq!(zip64_extra(&[1, 0, 9, 0, 1]), [0u8; 0]);
    }

    #[test]
    fn archive_entries_read_back_stored_or_deflated() {
        let big = vec![7u8; 5000];
        let bytes = zip(&[
            ("base.apk", b"stored apk", false),
            ("split/config.arm64.apk", &big, true),
        ]);
        let mut archive = Cursor::new(bytes);
        let entries = zip_entries(&mut archive).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].name, "split/config.arm64.apk");
        let mut read = |entry: &Entry| {
            let mut out = Vec::new();
            zip_open(&mut archive, entry)
                .unwrap()
                .read_to_end(&mut out)
                .unwrap();
            out
        };
        assert_eq!(read(&entries[0]), b"stored apk");
        assert_eq!(read(&entries[1]), big);
        assert!(zip_entries(&mut Cursor::new(b"not a zip".to_vec())).is_err());
    }

    #[test]
    fn a_deflated_entry_is_read_a_piece_at_a_time_and_checked_against_its_size() {
        // Longer than the inflater's window, and not all one byte.
        let data: Vec<u8> = (0..200_000u32)
            .map(|n| (n.wrapping_mul(n) >> 7) as u8)
            .collect();
        let bytes = zip(&[("base.apk", &data, true)]);
        let entry = zip_entries(&mut Cursor::new(&bytes)).unwrap().remove(0);
        let read = |bytes: &[u8], entry: &Entry| {
            let mut out: Vec<u8> = Vec::new();
            let mut reader = zip_open(Cursor::new(bytes), entry).unwrap();
            let mut piece = [0; 777];
            loop {
                match reader.read(&mut piece) {
                    Ok(0) => return Ok(out),
                    Ok(count) => out.extend(&piece[..count]),
                    Err(err) => return Err(err.to_string()),
                }
            }
        };
        assert_eq!(read(&bytes, &entry).unwrap(), data);
        let bad = Err(copy::INSTALL_BAD_ARCHIVE.to_owned());
        for size in [entry.size - 1, entry.size + 1] {
            let lying = Entry {
                size,
                ..entry.clone()
            };
            assert_eq!(read(&bytes, &lying), bad, "{size}");
        }
        let cut = Entry {
            compressed: entry.compressed / 2,
            ..entry.clone()
        };
        assert_eq!(read(&bytes, &cut), bad);
    }

    #[test]
    fn an_app_past_a_gigabyte_is_opened_not_refused() {
        // Only the header is read when it is opened: the data is not held in memory.
        let bytes = zip(&[("base.apk", b"data", true)]);
        let mut entry = zip_entries(&mut Cursor::new(&bytes)).unwrap().remove(0);
        entry.size = 3 << 30;
        assert!(zip_open(Cursor::new(&bytes), &entry).is_ok());
    }

    #[test]
    fn an_archive_installs_its_apks_and_copies_its_obb_files() {
        let dir = std::env::temp_dir().join(format!("proteus-install-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let xapk = dir.join("game.xapk");
        let bytes = zip(&[
            ("manifest.json", b"{}", false),
            ("com.game.apk", b"base", false),
            ("config.en.apk", b"split", true),
            ("Android/obb/com.game/main.1.com.game.obb", b"data", false),
            ("../escape.apk", b"no", false),
        ]);
        std::fs::write(&xapk, bytes).unwrap();
        let Parts::Archive { apks, obbs, .. } = parts(&xapk).unwrap() else {
            panic!("not read as an archive");
        };
        let names = |entries: &[Entry]| entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&apks), ["com.game.apk", "config.en.apk"]);
        assert_eq!(names(&obbs), ["Android/obb/com.game/main.1.com.game.obb"]);

        // Of Google's own archives, the splits, or the one whole app if there are none.
        let bundle = dir.join("game.apks");
        let whole = ("standalones/standalone-xhdpi.apk", b"w".as_slice(), false);
        let split = ("splits/base-master.apk", b"s".as_slice(), false);
        for (files, wanted) in [(vec![whole, split], split.0), (vec![whole], whole.0)] {
            std::fs::write(&bundle, zip(&files)).unwrap();
            let Parts::Archive { apks, .. } = parts(&bundle).unwrap() else {
                panic!("not read as an archive");
            };
            assert_eq!(names(&apks), [wanted]);
        }

        // A directory of splits, and a plain APK.
        let splits = dir.join("splits");
        std::fs::create_dir_all(&splits).unwrap();
        std::fs::write(splits.join("b.apk"), b"bb").unwrap();
        std::fs::write(splits.join("a.APK"), b"a").unwrap();
        std::fs::write(splits.join("notes.txt"), b"").unwrap();
        let Parts::Files(files) = parts(&splits).unwrap() else {
            panic!("not read as files");
        };
        assert_eq!(
            files,
            [(splits.join("a.APK"), 1), (splits.join("b.apk"), 2)]
        );
        assert_eq!(
            parts(&splits.join("b.apk")).unwrap(),
            Parts::Files(vec![(splits.join("b.apk"), 2)])
        );
        assert!(parts(&splits.join("notes.txt")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn package_manager_answers_are_read_for_success_and_the_session_number() {
        assert!(succeeded("Success\n").is_ok());
        let refused = succeeded("Failure [INSTALL_FAILED_NO_MATCHING_ABIS]\n").unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("INSTALL_FAILED_NO_MATCHING_ABIS")
        );
        assert_eq!(
            session_number("Success: created install session [1234]\n"),
            Some(1234)
        );
        assert_eq!(session_number("Failure"), None);
    }

    #[test]
    fn a_damaged_archive_is_read_or_refused() {
        let samples = [
            zip(&[
                ("base.apk", b"an app, an app, an app", true),
                ("lib.so", b"x", false),
            ]),
            zip(&[
                ("Android/obb/a/main.obb", &[7; 300], true),
                ("splits/a.apk", b"", false),
            ]),
        ];
        crate::fuzz::run(3_000, |rng| {
            let sample = &samples[rng.below(samples.len())];
            let mut bytes = io::Cursor::new(rng.mutate(sample));
            let Ok(entries) = zip_entries(&mut bytes) else {
                return;
            };
            for entry in entries.iter().take(8) {
                if let Ok(reader) = zip_open(&mut bytes, entry) {
                    let _ = io::copy(&mut reader.take(1 << 16), &mut io::sink());
                }
            }
        });
    }
}
