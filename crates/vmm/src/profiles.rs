//! Key maps that follow the app in front: a folder of maps named after apps' package names
//! (`com.example.game.toml`), with `default.toml` for every other app.
//!
//! Which app is in front, and whether Android's keyboard is up, is asked of the guest through
//! `adb` every `FOREGROUND_POLL`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::thread::JoinHandle;

use crate::adb;
use crate::config::{FOREGROUND_POLL, FOREGROUND_TIMEOUT};
use crate::copy;

/// The guest command that prints the app in front, in a line like
/// `ResumedActivity: ActivityRecord{201862590 u0 com.android.launcher3/.Launcher t7}` (older
/// releases call it `mResumedActivity`). `grep` reads the whole dump: stopping at the first match
/// (`-m1`) broke the pipe, and system_server logged a ten-line stack trace for it every poll.
/// Then whether the input method shows its keyboard for a text field (`mInputShown=true`), which
/// it does even when only a hardware keyboard types into it.
const FOREGROUND_COMMAND: &str = "sh -c 'dumpsys activity activities 2>/dev/null | \
     grep \"ResumedActivity: \"; dumpsys input_method 2>/dev/null | grep \"mInputShown=\"'";
const FOREGROUND_FIELD: &str = "ResumedActivity: ActivityRecord{";
const TYPING_FIELD: &str = "mInputShown=";
const DEFAULT_MAP: &str = "default";
/// The folder, inside the maps folder, that keeps each preset as it was last copied.
const PRESET_RECORDS: &str = ".presets";
pub const MAP_EXTENSION: &str = "toml";

/// The package name of the app in front, from what `FOREGROUND_COMMAND` printed.
pub fn foreground_package(printed: &str) -> Option<&str> {
    let (_, record) = printed.split_once(FOREGROUND_FIELD)?;
    let component = record.split_whitespace().nth(2)?;
    let (package, _) = component.split_once('/')?;
    // The name comes from the guest and becomes part of a file name, so it is held to the
    // characters package names are made of.
    let valid = !package.is_empty()
        && package
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
        && !package.starts_with('.');
    valid.then_some(package)
}

/// Whether Android's keyboard is up, from what `FOREGROUND_COMMAND` printed; `None` if it did not
/// say, so a missed answer never switches a key map off.
pub fn typing(printed: &str) -> Option<bool> {
    let (_, rest) = printed.split_once(TYPING_FIELD)?;
    match rest.split_whitespace().next()? {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// The map file for `package` in `dir`: its own, else the default, else none.
pub fn map_for(dir: &Path, package: &str) -> Option<PathBuf> {
    [package, DEFAULT_MAP]
        .iter()
        .map(|name| dir.join(format!("{name}.{MAP_EXTENSION}")))
        .find(|path| path.is_file())
}

/// Copies the maps in `presets` into `dir`, so that a game with a preset works at once and the
/// copy is the user's to change. A copy the user never changed is replaced when a release brings
/// a newer preset; one they changed is theirs and left alone. What was copied is kept in
/// `PRESET_RECORDS` to tell the two apart. Returns how many maps were added or updated.
pub fn seed(dir: &Path, presets: &Path) -> std::io::Result<usize> {
    let records = dir.join(PRESET_RECORDS);
    std::fs::create_dir_all(&records)?;
    let mut copied = 0;
    for entry in std::fs::read_dir(presets)? {
        let from = entry?.path();
        let Some(name) = from.file_name() else {
            continue;
        };
        if from.extension().is_none_or(|ext| ext != MAP_EXTENSION) {
            continue;
        }
        let preset = std::fs::read(&from)?;
        let (to, record) = (dir.join(name), records.join(name));
        let copy = std::fs::read(&to).ok();
        let unchanged = copy.is_some() && copy == std::fs::read(&record).ok();
        if copy.is_none() || (unchanged && copy.as_ref() != Some(&preset)) {
            std::fs::write(&to, &preset)?;
            copied += 1;
        } else if copy.as_ref() != Some(&preset) {
            continue;
        }
        std::fs::write(&record, &preset)?;
    }
    Ok(copied)
}

/// Asks the guest which app is in front every `FOREGROUND_POLL`, and calls `changed` with its
/// package name whenever that changes, and `typed` whenever Android's keyboard comes up or goes
/// away, until `done` is set.
pub fn watch(
    adb_port: Arc<AtomicU16>,
    done: Arc<AtomicBool>,
    changed: impl Fn(String) + Send + 'static,
    typed: impl Fn(bool) + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(copy::FOREGROUND_THREAD.into())
        .spawn(move || {
            let mut last = String::new();
            let mut was_typing = false;
            while !done.load(Ordering::SeqCst) {
                let port = adb_port.load(Ordering::SeqCst);
                // Until Android is up there is no answer; that is not worth reporting.
                if let Ok(printed) =
                    adb::output_within(port, FOREGROUND_COMMAND, FOREGROUND_TIMEOUT)
                {
                    if let Some(package) = foreground_package(&printed)
                        && package != last
                    {
                        last = package.to_owned();
                        changed(last.clone());
                    }
                    if let Some(now) = typing(&printed)
                        && now != was_typing
                    {
                        was_typing = now;
                        typed(now);
                    }
                }
                std::thread::sleep(FOREGROUND_POLL);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_package_in_front_is_read_from_the_activity_record() {
        let printed = "  ResumedActivity: ActivityRecord{201862590 u0 \
                       com.android.launcher3/.uioverrides.QuickstepLauncher t7}\n";
        assert_eq!(foreground_package(printed), Some("com.android.launcher3"));
        let older = "mResumedActivity: ActivityRecord{1 u0 com.game/.Main t3}";
        assert_eq!(foreground_package(older), Some("com.game"));
        assert_eq!(foreground_package(""), None);
        // Nothing that could step out of the folder of maps.
        let sneaky = "ResumedActivity: ActivityRecord{1 u0 ../../etc/x t1}";
        assert_eq!(foreground_package(sneaky), None);
        let hidden = "ResumedActivity: ActivityRecord{1 u0 .x/.A t1}";
        assert_eq!(foreground_package(hidden), None);
    }

    #[test]
    fn the_keyboard_being_up_is_read_and_anything_else_says_nothing() {
        let printed = "  ResumedActivity: ActivityRecord{1 u0 com.game/.Main t3}\n      \
                       mInputShown=true\n";
        assert_eq!(typing(printed), Some(true));
        assert_eq!(typing("      mInputShown=false\n"), Some(false));
        assert_eq!(typing("mInputShown="), None);
        assert_eq!(typing(""), None);
    }

    #[test]
    fn an_app_gets_its_own_map_else_the_default_else_none() {
        let dir =
            std::env::temp_dir().join(format!("proteus-profiles-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(map_for(&dir, "com.game"), None);
        std::fs::write(dir.join("default.toml"), "").unwrap();
        assert_eq!(map_for(&dir, "com.game"), Some(dir.join("default.toml")));
        std::fs::write(dir.join("com.game.toml"), "").unwrap();
        assert_eq!(map_for(&dir, "com.game"), Some(dir.join("com.game.toml")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn presets_fill_in_missing_maps_and_never_replace_the_users() {
        let root = std::env::temp_dir().join(format!("proteus-seed-test-{}", std::process::id()));
        let (presets, dir) = (root.join("presets"), root.join("maps"));
        std::fs::create_dir_all(&presets).unwrap();
        std::fs::write(presets.join("com.a.toml"), "preset").unwrap();
        std::fs::write(presets.join("com.b.toml"), "preset").unwrap();
        std::fs::write(presets.join("notes.txt"), "").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("com.b.toml"), "mine").unwrap();
        assert_eq!(seed(&dir, &presets).unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.join("com.a.toml")).unwrap(),
            "preset"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("com.b.toml")).unwrap(),
            "mine"
        );
        assert!(!dir.join("notes.txt").exists());
        assert_eq!(seed(&dir, &presets).unwrap(), 0);
        // A newer preset replaces the untouched copy, never the one the user changed.
        std::fs::write(presets.join("com.a.toml"), "preset 2").unwrap();
        std::fs::write(presets.join("com.b.toml"), "preset 2").unwrap();
        assert_eq!(seed(&dir, &presets).unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.join("com.a.toml")).unwrap(),
            "preset 2"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("com.b.toml")).unwrap(),
            "mine"
        );
        std::fs::write(dir.join("com.a.toml"), "edited").unwrap();
        std::fs::write(presets.join("com.a.toml"), "preset 3").unwrap();
        assert_eq!(seed(&dir, &presets).unwrap(), 0);
        assert_eq!(
            std::fs::read_to_string(dir.join("com.a.toml")).unwrap(),
            "edited"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
