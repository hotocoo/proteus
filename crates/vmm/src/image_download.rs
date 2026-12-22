//! The launcher's Download Android button: fetches the newest passing build of Google's prebuilt
//! image and unpacks it into a folder of its own. Only when pressed, straight from Google, with the
//! same `curl` the Update button uses.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{config, copy, instance, update};

#[derive(serde::Deserialize)]
struct Branch {
    targets: Vec<Target>,
}

#[derive(serde::Deserialize)]
struct Target {
    name: String,
    last_known_good_build: String,
}

/// The folder downloaded images live in, beside the instances.
fn images_dir() -> Result<PathBuf, String> {
    let instances = instance::root().map_err(|err| err.to_string())?;
    Ok(instances.with_file_name(config::IMAGES_DIR))
}

/// Bytes of the package on disk so far.
pub fn received() -> u64 {
    images_dir()
        .and_then(|dir| std::fs::metadata(package(&dir)).map_err(|err| err.to_string()))
        .map_or(0, |meta| meta.len())
}

fn package(images: &Path) -> PathBuf {
    images
        .join(config::IMAGE_WORK_DIR)
        .join(config::IMAGE_PACKAGE)
}

/// Downloads the newest image, unless it is here already; blocks, and gives its folder.
pub fn download() -> Result<PathBuf, String> {
    let images = images_dir()?;
    std::fs::create_dir_all(&images).map_err(|err| err.to_string())?;
    let _lock = update::lock(&images, copy::IMAGE_BUSY)?;
    let product = config::ANDROID_IMAGE_PRODUCT;
    let target = format!("{product}{}", config::ANDROID_IMAGE_VARIANT);
    let site = config::ANDROID_BUILDS_URL;
    let branch = config::ANDROID_IMAGE_BRANCH;
    let status = update::fetch(&[&format!("{site}/branches/{branch}/status.json")])?;
    let build = newest_build(&status, &target)?;
    let folder = images.join(format!("{product}-{build}"));
    if folder.join(config::SYSTEM_IMAGE).is_file() {
        return Ok(folder);
    }
    let page = update::fetch(&[&format!(
        "{site}/submitted/{build}/{target}/latest/{product}-img-{build}.zip"
    )])?;
    let link = package_link(&String::from_utf8_lossy(&page))?;

    let work = images.join(config::IMAGE_WORK_DIR);
    let _ = std::fs::remove_dir_all(&work);
    let done = fetch_and_unpack(&link, &images, &work, &folder);
    let _ = std::fs::remove_dir_all(&work);
    done.map(|()| folder)
}

/// The image takes its final name only once it is whole, so a cut download never looks usable.
fn fetch_and_unpack(link: &str, images: &Path, work: &Path, folder: &Path) -> Result<(), String> {
    let unpacked = work.join(config::IMAGE_UNPACK_DIR);
    std::fs::create_dir_all(&unpacked).map_err(|err| err.to_string())?;
    let package = package(images);
    update::fetch(&["-o", &package.to_string_lossy(), link])?;
    unpack(&package, &unpacked)?;
    if !unpacked.join(config::SYSTEM_IMAGE).is_file() {
        return Err(copy::IMAGE_INCOMPLETE.to_owned());
    }
    std::fs::rename(&unpacked, folder).map_err(|err| err.to_string())
}

fn unpack(package: &Path, into: &Path) -> Result<(), String> {
    // GNU tar reads no zip archives; the tar Windows ships does.
    let mut command = if cfg!(windows) {
        let mut tar = Command::new("tar");
        tar.arg("-xf").arg(package).arg("-C").arg(into);
        tar
    } else {
        let mut unzip = Command::new("unzip");
        unzip.arg("-q").arg(package).arg("-d").arg(into);
        unzip
    };
    let ran = crate::no_console_window(&mut command)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|err| copy::image_unpack_failed(&err.to_string()))?;
    if !ran.status.success() {
        let why = String::from_utf8_lossy(&ran.stderr);
        return Err(copy::image_unpack_failed(why.trim()));
    }
    Ok(())
}

/// The newest build of `target` that passed. It names a folder and a web address, so anything but
/// digits is refused.
fn newest_build(status: &[u8], target: &str) -> Result<String, String> {
    let branch: Branch =
        serde_json::from_slice(status).map_err(|_| copy::IMAGE_NOT_LISTED.to_owned())?;
    branch
        .targets
        .into_iter()
        .find(|listed| listed.name == target)
        .map(|listed| listed.last_known_good_build)
        // "0" is how the site says no build passed yet.
        .filter(|build| build != "0" && !build.is_empty())
        .filter(|build| build.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| copy::IMAGE_NOT_LISTED.to_owned())
}

/// The signed download address in an artifact's `page`, where it stands in a script's string.
fn package_link(page: &str) -> Result<String, String> {
    page.find(config::ANDROID_PACKAGES_URL)
        .and_then(|start| page[start..].split('"').next())
        .map(|link| link.replace("\\u0026", "&"))
        .ok_or_else(|| copy::IMAGE_NOT_LISTED.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_passing_build_is_read_and_must_be_a_number() {
        let status = |build: &str| {
            format!(
                r#"{{"targets":[{{"name":"other","last_known_good_build":"1"}},
                {{"name":"phone","last_known_good_build":"{build}"}}]}}"#
            )
        };
        assert_eq!(
            newest_build(status("17174557").as_bytes(), "phone").unwrap(),
            "17174557"
        );
        for bad in ["0", "", "../../x"] {
            assert!(newest_build(status(bad).as_bytes(), "phone").is_err());
        }
        assert!(newest_build(status("5").as_bytes(), "tablet").is_err());
        assert!(newest_build(b"<html>", "phone").is_err());
    }

    #[test]
    fn the_download_address_is_taken_out_of_the_page() {
        let base = config::ANDROID_PACKAGES_URL;
        let page = format!(r#"{{"artifactUrl":"{base}x.zip?A=b\u0026Expires=1","more":"y"}}"#);
        assert_eq!(
            package_link(&page).unwrap(),
            format!("{base}x.zip?A=b&Expires=1")
        );
        assert!(package_link("no link here").is_err());
    }

    /// The whole path against the real site: about 1.1 GB. Set `PROTEUS_HOME` to a scratch folder.
    #[test]
    #[ignore = "downloads the Android image from Google"]
    fn downloads_the_real_image() {
        assert!(std::env::var_os(config::PROTEUS_HOME_VARIABLE).is_some());
        let folder = download().unwrap();
        assert!(folder.join(config::SYSTEM_IMAGE).is_file());
        assert_eq!(download().unwrap(), folder, "a second press finds it");
        assert_eq!(received(), 0, "nothing is left of the package");
        println!("{}", folder.display());
    }
}
