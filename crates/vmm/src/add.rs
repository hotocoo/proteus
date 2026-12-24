//! Files handed to Android, by a drop on the window or `ctl add`: apps are installed, anything else
//! is copied into the Download folder.
//!
//! File names are untrusted: they reach the guest's shell only through `adb::quote`, as part of an
//! absolute path.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use crate::adb::quote;
use crate::config::{
    ADD_FAILURES_SHOWN, ADDED_EXTENSION_MAX_BYTES, ADDED_NAME_MAX_BYTES, ADDED_NAME_REFUSED,
    ADDED_NAME_STAND_IN, GUEST_DOWNLOADS, MEDIA_SCAN,
};
use crate::ctl::Controller;
use crate::pause::PAUSE;
use crate::shared::lock;
use crate::{copy, install};

/// Held from choosing a free name until the file is there, so that two copies cannot choose one.
static NAMING: Mutex<()> = Mutex::new(());

enum Added {
    App,
    /// The name it has in Download.
    File(String),
}

/// What became of one file: its name, and what was done or why not.
type Outcome = (String, Result<Added, String>);

/// The name Android's shared storage is given: it refuses some characters, and a leading dot
/// would hide the file.
fn safe_name(name: &str) -> (String, String) {
    let mut safe: String = name
        .chars()
        .map(|c| match c {
            c if ADDED_NAME_REFUSED.contains(&c) || c.is_control() => ADDED_NAME_STAND_IN,
            c => c,
        })
        .collect();
    if safe.starts_with('.') {
        safe.replace_range(..1, &ADDED_NAME_STAND_IN.to_string());
    }
    if safe.is_empty() {
        safe = copy::ADDED_UNNAMED.to_owned();
    }
    let dot = safe
        .rfind('.')
        .filter(|&dot| dot > 0 && safe.len() - dot <= ADDED_EXTENSION_MAX_BYTES)
        .unwrap_or(safe.len());
    let extension = safe.split_off(dot);
    let mut end = safe.len().min(ADDED_NAME_MAX_BYTES - extension.len());
    while !safe.is_char_boundary(end) {
        end -= 1;
    }
    safe.truncate(end);
    (safe, extension)
}

/// One line that says how all of them went: `Err` if any failed.
fn summary(outcomes: &[Outcome]) -> Result<String, String> {
    let (mut done, mut failed) = (Vec::new(), Vec::new());
    let (mut apps, mut files) = (0, 0);
    for (name, outcome) in outcomes {
        match outcome {
            Ok(Added::App) => {
                apps += 1;
                done.push(copy::added_app(name));
            }
            Ok(Added::File(saved)) => {
                files += 1;
                done.push(copy::added_file(saved));
            }
            Err(why) => failed.push((name, why)),
        }
    }
    if done.len() > 1 {
        done.clear();
        done.extend((apps > 0).then(|| copy::added_apps(apps)));
        done.extend((files > 0).then(|| copy::added_files(files)));
    }
    let same = failed.len() > 1 && failed.windows(2).all(|pair| pair[0].1 == pair[1].1);
    let mut lines = done;
    // All of them stopped by one thing (paused, still starting) is said once.
    if same && failed.len() == outcomes.len() {
        lines.push(failed[0].1.clone());
    } else {
        lines.extend(
            failed
                .iter()
                .take(ADD_FAILURES_SHOWN)
                .map(|(name, why)| copy::add_failed(name, why)),
        );
        if failed.len() > ADD_FAILURES_SHOWN {
            lines.push(copy::add_failed_more(failed.len() - ADD_FAILURES_SHOWN));
        }
    }
    // Names and Android's own words may hold line breaks, which neither reader of this takes.
    let line = lines.join(" ").replace(char::is_control, " ");
    if failed.is_empty() {
        Ok(line)
    } else {
        Err(line)
    }
}

impl Controller {
    /// Installs or copies each of `paths` in turn; the answer says how all of them went.
    pub fn add_files(&self, paths: impl Iterator<Item = PathBuf>) -> Result<String, String> {
        let outcomes: Vec<Outcome> = paths
            .map(|path| {
                let name = path.file_name().unwrap_or(path.as_os_str());
                let name = name.to_string_lossy().into_owned();
                let outcome = self.add_file(&path, &name);
                if let Err(why) = &outcome {
                    log::warn!("{}", copy::add_failed(&name, why));
                }
                (name, outcome)
            })
            .collect();
        summary(&outcomes)
    }

    fn add_file(&self, path: &Path, name: &str) -> Result<Added, String> {
        // First, as anything that asks the guest would wait out the pause.
        if PAUSE.paused() {
            return Err(copy::CTL_PAUSED.to_owned());
        }
        let port = self.adb_port.load(Ordering::SeqCst);
        if port == 0 {
            return Err(copy::ADD_NO_ADB.to_owned());
        }
        if !self.has_booted(port) {
            return Err(copy::PAUSE_BOOTING.to_owned());
        }
        if install::is_app(path) {
            return install::install(port, path)
                .map(|()| Added::App)
                .map_err(|err| err.to_string());
        }
        let mut file = File::open(path).map_err(|err| err.to_string())?;
        let size = file.metadata().map_err(|err| err.to_string())?.len();
        let (stem, extension) = safe_name(name);
        let _naming = lock(&NAMING);
        let found = self.shell(&format!(
            "d={}; s={}; e={}; mkdir -p \"$d\" && {{ n=1; f=\"$d/$s$e\"; \
             while [ -e \"$f\" ]; do n=$((n+1)); f=\"$d/$s ($n)$e\"; done; echo $n; }}",
            quote(GUEST_DOWNLOADS),
            quote(&stem),
            quote(&extension),
        ))?;
        let number: u32 = found.trim().parse().map_err(|_| found.trim().to_owned())?;
        let saved = match number {
            1 => format!("{stem}{extension}"),
            _ => format!("{stem} ({number}){extension}"),
        };
        let target = format!("{GUEST_DOWNLOADS}/{saved}");
        if let Err(err) = install::push(port, &target, size, &mut file) {
            // Half a file, under a name that was free.
            let _ = self.shell(&format!("rm -f {}", quote(&target)));
            return Err(err.to_string());
        }
        // The file is there either way, so a scan that fails does not make this a failure.
        if let Err(why) = self.shell(&format!("{MEDIA_SCAN} {}", quote(&target))) {
            log::warn!("{why}");
        }
        Ok(Added::File(saved))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_made_one_android_takes() {
        let safe = |name| {
            let (stem, extension) = safe_name(name);
            format!("{stem}{extension}")
        };
        assert_eq!(safe("-rf it's $(x) é.jpg"), "-rf it's $(x) é.jpg");
        assert_eq!(safe("a\n\"b\":?.png"), "a__b___.png");
        assert_eq!(safe(".hidden"), "_hidden");
        assert_eq!(safe(".."), "_.");
        assert_eq!(safe(""), copy::ADDED_UNNAMED);
        let long = safe(&format!("{}.mp4", "é".repeat(200)));
        assert!(long.len() <= ADDED_NAME_MAX_BYTES && long.ends_with("é.mp4"));
    }

    #[test]
    fn the_summary_hides_no_failure() {
        let app = |name: &str| (name.to_owned(), Ok(Added::App));
        let file = |name: &str| (name.to_owned(), Ok(Added::File(name.to_owned())));
        let failed = |name: &str, why: &str| (name.to_owned(), Err(why.to_owned()));
        assert_eq!(summary(&[app("a.apk")]), Ok(copy::added_app("a.apk")));
        assert_eq!(
            summary(&[app("a.apk"), file("b"), file("c")]),
            Ok(format!("{} {}", copy::added_apps(1), copy::added_files(2)))
        );
        assert_eq!(
            summary(&[failed("a\nb", "no\nroom"), file("c")]),
            Err(format!(
                "{} {}",
                copy::added_file("c"),
                copy::add_failed("a b", "no room")
            ))
        );
        assert_eq!(
            summary(&[failed("a", "paused"), failed("b", "paused")]),
            Err("paused".to_owned())
        );
        let many: Vec<_> = (0..ADD_FAILURES_SHOWN + 2)
            .map(|n| failed(&n.to_string(), &n.to_string()))
            .collect();
        assert!(
            summary(&many)
                .unwrap_err()
                .ends_with(&copy::add_failed_more(2))
        );
    }
}
