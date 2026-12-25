//! Key maps that follow the app in front: a folder of maps named after apps' package names
//! (`com.example.game.toml`), with `default.toml` for every other app.
//!
//! A game whose buttons move between screens (menus, battle, a vehicle) or between the control
//! layouts it offers has one map per layout: `com.example.game@vehicle.toml` beside its main
//! map. Which layout an app uses is remembered in `CHOSEN`, and kept until another is chosen.
//!
//! Which app is in front, and whether Android's keyboard is up, is asked of the guest through
//! `adb` every `FOREGROUND_POLL`, as long as the guest draws.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::thread::JoinHandle;

use crate::adb;
use crate::config::{FOREGROUND_POLL, FOREGROUND_TIMEOUT, UNNOTED_KEYMAPS};
use crate::copy;
use crate::frames::Changes;
use devices::disk::gpt::crc32;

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
/// The folder, inside the maps folder, that names the layout each app last used.
const CHOSEN: &str = ".chosen";
/// Between a package name and a layout's name in a map's file name. No package name has it, so
/// `foreground_package` never reads one as part of a package.
pub const LAYOUT_SEPARATOR: char = '@';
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

/// The app and the layout (none for its main map) a map file in the maps folder is for.
pub fn layout_of(path: &Path) -> Option<(&str, Option<&str>)> {
    let stem = path.file_stem()?.to_str()?;
    Some(match stem.split_once(LAYOUT_SEPARATOR) {
        Some((package, layout)) => (package, Some(layout)),
        None => (stem, None),
    })
}

/// Whether `name` may name a layout: letters, digits, `-` and `_`, so it stays one file name.
pub fn valid_layout(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The map file of `package`'s layout `layout` (its main map for none) in `dir`.
pub fn layout_path(dir: &Path, package: &str, layout: Option<&str>) -> PathBuf {
    let stem = match layout {
        Some(layout) => format!("{package}{LAYOUT_SEPARATOR}{layout}"),
        None => package.to_owned(),
    };
    dir.join(format!("{stem}.{MAP_EXTENSION}"))
}

/// The maps of `package` in `dir`: its main map first, then its layouts by name.
pub fn layouts(dir: &Path, package: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == MAP_EXTENSION))
        .filter(|path| layout_of(path).is_some_and(|(owner, _)| owner == package))
        .collect();
    paths.sort_by_key(|path| layout_of(path).and_then(|(_, layout)| layout.map(str::to_owned)));
    paths
}

/// Remembers `path`, a map in `dir`, as the layout its app uses from now on.
pub fn choose(dir: &Path, path: &Path) -> std::io::Result<()> {
    let Some((package, _)) = layout_of(path).filter(|_| path.parent() == Some(dir)) else {
        return Ok(());
    };
    let Some(name) = path.file_name() else {
        return Ok(());
    };
    let chosen = dir.join(CHOSEN);
    std::fs::create_dir_all(&chosen)?;
    std::fs::write(chosen.join(package), name.as_encoded_bytes())
}

/// The map file for `package` in `dir`: the layout it last used, else its own, else the default,
/// else none.
pub fn map_for(dir: &Path, package: &str) -> Option<PathBuf> {
    let chosen = std::fs::read_to_string(dir.join(CHOSEN).join(package))
        .ok()
        .map(|name| dir.join(name.trim()))
        .filter(|path| {
            path.is_file() && layout_of(path).is_some_and(|(owner, _)| owner == package)
        });
    if chosen.is_some() {
        return chosen;
    }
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
        let unchanged = copy
            .as_ref()
            .is_some_and(|copy| match std::fs::read(&record) {
                Ok(noted) => *copy == noted,
                Err(_) => UNNOTED_KEYMAPS.contains(&(copy.len(), crc32(copy))),
            });
        if copy.is_none() || (unchanged && copy.as_ref() != Some(&preset)) {
            // Whole or not at all: a half-written map would pass for the user's own edit for good.
            crate::instance::write_atomic(&to, &preset)?;
            copied += 1;
        } else if copy.as_ref() != Some(&preset) {
            continue;
        }
        crate::instance::write_atomic(&record, &preset)?;
    }
    Ok(copied)
}

/// Asks the guest which app is in front every `FOREGROUND_POLL` in which `changes` says it may be
/// another, and calls `changed` with its
/// package name whenever that changes, and `typed` whenever Android's keyboard comes up or goes
/// away, until `done` is set.
pub fn watch(
    adb_port: Arc<AtomicU16>,
    done: Arc<AtomicBool>,
    mut changes: Changes,
    changed: impl Fn(String) + Send + 'static,
    typed: impl Fn(bool) + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(copy::FOREGROUND_THREAD.into())
        .spawn(move || {
            let mut last = String::new();
            let mut was_typing = false;
            while !done.load(Ordering::SeqCst) {
                crate::pause::PAUSE.wait();
                let port = adb_port.load(Ordering::SeqCst);
                // Until Android is up there is no answer; that is not worth reporting.
                if changes.due() {
                    let printed = adb::output_within(port, FOREGROUND_COMMAND, FOREGROUND_TIMEOUT)
                        .unwrap_or_default();
                    match foreground_package(&printed) {
                        Some(package) if package != last => {
                            last = package.to_owned();
                            changed(last.clone());
                        }
                        Some(_) => {}
                        None => changes.missed(),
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
    fn an_app_keeps_the_layout_it_last_used_until_another_is_chosen() {
        let dir = std::env::temp_dir().join(format!("proteus-layouts-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let main = layout_path(&dir, "com.game", None);
        let car = layout_path(&dir, "com.game", Some("car"));
        assert_eq!(car, dir.join("com.game@car.toml"));
        for path in [&car, &main, &dir.join("com.other.toml")] {
            std::fs::write(path, "").unwrap();
        }
        assert_eq!(layouts(&dir, "com.game"), vec![main.clone(), car.clone()]);
        assert_eq!(layout_of(&car), Some(("com.game", Some("car"))));
        assert_eq!(map_for(&dir, "com.game"), Some(main.clone()));
        choose(&dir, &car).unwrap();
        assert_eq!(map_for(&dir, "com.game"), Some(car.clone()));
        // A remembered layout whose file is gone falls back to the main map.
        std::fs::remove_file(&car).unwrap();
        assert_eq!(map_for(&dir, "com.game"), Some(main));
        assert!(valid_layout("battle_2"));
        assert!(!valid_layout("../x") && !valid_layout("a b") && !valid_layout(""));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_untouched_preset_from_before_copies_were_noted_is_updated() {
        let root = std::env::temp_dir().join(format!("proteus-seed-old-{}", std::process::id()));
        let (presets, dir) = (root.join("presets"), root.join("maps"));
        std::fs::create_dir_all(&presets).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        // Honor of Kings as alpha.43 shipped it: Q and E the other way round.
        let name = "com.levelinfinite.sgameGlobal.toml";
        let old = include_bytes!("../tests/fixtures/sgame-alpha43.toml");
        std::fs::write(presets.join(name), "newer").unwrap();
        std::fs::write(dir.join(name), old).unwrap();
        assert_eq!(seed(&dir, &presets).unwrap(), 1);
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"newer");
        // The same map with one change in it is the user's.
        std::fs::remove_dir_all(dir.join(PRESET_RECORDS)).unwrap();
        let mine = [old.as_slice(), b"# mine\n"].concat();
        std::fs::write(dir.join(name), &mine).unwrap();
        assert_eq!(seed(&dir, &presets).unwrap(), 0);
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), mine);
        std::fs::remove_dir_all(&root).unwrap();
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
