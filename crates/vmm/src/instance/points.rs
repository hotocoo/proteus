//! Restore points: copies of a stopped instance's Android data and options that it can go back to.
//!
//! A point is `points/<number>/` in the instance's folder, so deleting the instance deletes it.
//! Key maps and macros are not in it: they are the player's own work on the host.
//!
//! Going back stages the point beside the data, saves the present as a point of its own, commits
//! with one rename (`.back-new` to `.back`) and then moves the staged files into place
//! (`settle_held`), which finishes from wherever it was cut off.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{
    ARGS_FILE, DATA_DIR, args, claim, copy_files, files_to_copy, folder, held_bytes, running,
    share_blocks, write_atomic,
};
use crate::copy;

pub(super) const POINTS_DIR: &str = "points";
/// In a point: the seconds since 1970 it was taken at, then whether going back made it.
const INFO_FILE: &str = "point";
const BEFORE_BACK: &str = "before-going-back";
/// Names in `points/` that are not points: one being made and one being deleted.
const NEW_POINT: &str = ".new";
const GONE_POINT: &str = ".gone";
/// Going back, in the instance's folder: being staged, committed, and the data it replaces.
const STAGING: &str = ".back-new";
const READY: &str = ".back";
const REPLACED: &str = ".back-old";
const LOCK_FILE: &str = ".points.lock";
const PROBE_FILE: &str = ".probe";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Point {
    pub number: u64,
    pub taken: SystemTime,
    /// Made by going back, to keep what was there.
    pub before_back: bool,
    /// What its files hold. Where the disk shares blocks, deleting it frees at most this.
    pub bytes: u64,
}

/// Called between the steps of saving and going back; a test fails it to cut them off there.
type Step<'a> = &'a mut dyn FnMut() -> io::Result<()>;

/// One restore point operation on an instance at a time. Its own file, as the lock on the data
/// folder moves with that folder.
fn lock(dir: &Path) -> io::Result<File> {
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))?;
    crate::try_lock(&file).map_err(|_| io::Error::other(copy::INSTANCE_BUSY))?;
    Ok(file)
}

/// Finishes a going back that was cut off after its commit. Every use of an instance's data or
/// options comes through here first.
pub(super) fn settle(dir: &Path) -> io::Result<()> {
    if !dir.join(READY).exists() && !dir.join(REPLACED).exists() {
        return Ok(());
    }
    let _held = lock(dir)?;
    settle_held(dir, &mut || Ok(()))
}

fn settle_held(dir: &Path, step: Step) -> io::Result<()> {
    let (ready, data, replaced) = (dir.join(READY), dir.join(DATA_DIR), dir.join(REPLACED));
    if ready.is_dir() {
        if ready.join(DATA_DIR).is_dir() {
            if data.is_dir() {
                if replaced.is_dir() {
                    // Made by a start that came in between; the real one is already aside.
                    std::fs::remove_dir_all(&data)?;
                } else {
                    std::fs::rename(&data, &replaced)?;
                }
            }
            step()?;
            std::fs::rename(ready.join(DATA_DIR), &data)?;
            step()?;
        }
        if ready.join(ARGS_FILE).is_file() {
            std::fs::rename(ready.join(ARGS_FILE), dir.join(ARGS_FILE))?;
            step()?;
        }
        std::fs::remove_dir_all(&ready)?;
        step()?;
    }
    if replaced.is_dir() {
        std::fs::remove_dir_all(replaced)?;
    }
    Ok(())
}

/// Copies the options and Android data in `from` to the folder `to`, made anew.
fn stage(from: &Path, to: &Path) -> io::Result<()> {
    remove_if_there(to)?;
    std::fs::create_dir_all(to.join(DATA_DIR))?;
    let mut files = vec![PathBuf::from(ARGS_FILE)];
    if from.join(DATA_DIR).is_dir() {
        files_to_copy(from, Path::new(DATA_DIR), &mut files)?;
    }
    copy_files(from, to, &files)
}

fn remove_if_there(dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// The points in an instance's folder, newest first.
fn read(dir: &Path) -> io::Result<Vec<Point>> {
    let entries = match std::fs::read_dir(dir.join(POINTS_DIR)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(number) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        let Ok(info) = std::fs::read_to_string(entry.path().join(INFO_FILE)) else {
            continue;
        };
        let mut lines = info.lines();
        let seconds = lines.next().and_then(|line| line.parse().ok()).unwrap_or(0);
        found.push(Point {
            number,
            taken: UNIX_EPOCH + Duration::from_secs(seconds),
            before_back: lines.next() == Some(BEFORE_BACK),
            bytes: held_in(&entry.path().join(DATA_DIR)),
        });
    }
    found.sort_by_key(|point| std::cmp::Reverse(point.number));
    Ok(found)
}

fn held_in(dir: &Path) -> u64 {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => held_in(&entry.path()),
            Ok(meta) => held_bytes(&entry.path(), &meta),
            Err(_) => 0,
        })
        .sum()
}

/// The restore points of an instance, newest first.
pub fn points(root: &Path, name: &str) -> io::Result<Vec<Point>> {
    args(root, name)?;
    read(&folder(root, name)?)
}

/// How many points an instance has, without reading what they hold.
pub fn point_count(root: &Path, name: &str) -> usize {
    let Ok(dir) = folder(root, name) else {
        return 0;
    };
    let entries = std::fs::read_dir(dir.join(POINTS_DIR));
    entries
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().join(INFO_FILE).is_file())
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .count()
}

/// `None` where a point shares the disk's blocks and so takes next to nothing when taken;
/// otherwise the bytes it takes.
pub fn point_cost(root: &Path, name: &str) -> Option<u64> {
    let dir = folder(root, name).ok()?;
    let probe = dir.join(format!("{PROBE_FILE}{}", std::process::id()));
    let shares = share_blocks(&dir.join(ARGS_FILE), &probe);
    let _ = std::fs::remove_file(probe);
    (!shares).then(|| held_in(&dir.join(DATA_DIR)))
}

/// What holds an instance still: the restore point lock and the lock a running emulator takes.
fn hold(dir: &Path, step: Step) -> io::Result<(File, Option<File>)> {
    let held = lock(dir)?;
    settle_held(dir, step)?;
    // What a save, a going back or a deletion that was cut off left: whole copies, on some disks.
    let points = dir.join(POINTS_DIR);
    for left in [
        dir.join(STAGING),
        points.join(NEW_POINT),
        points.join(GONE_POINT),
    ] {
        remove_if_there(&left)?;
    }
    if running(&dir.join(super::SOCKET_FILE)) {
        return Err(io::Error::other(copy::INSTANCE_RUNNING));
    }
    // Made if missing, only to hold the lock a starting emulator asks for.
    std::fs::create_dir_all(dir.join(DATA_DIR))?;
    let data = claim(&dir.join(DATA_DIR))?;
    Ok((held, data))
}

/// Saves a stopped instance as it is now; gives the point's number.
pub fn save_point(root: &Path, name: &str) -> io::Result<u64> {
    args(root, name)?;
    let dir = folder(root, name)?;
    let _held = hold(&dir, &mut || Ok(()))?;
    save_held(&dir, false).inspect_err(|_| {
        let _ = remove_if_there(&dir.join(POINTS_DIR).join(NEW_POINT));
    })
}

fn save_held(dir: &Path, before_back: bool) -> io::Result<u64> {
    let number = read(dir)?.first().map_or(1, |newest| newest.number + 1);
    let points = dir.join(POINTS_DIR);
    let new = points.join(NEW_POINT);
    stage(dir, &new)?;
    let taken = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let kind = if before_back { BEFORE_BACK } else { "" };
    write_atomic(&new.join(INFO_FILE), format!("{taken}\n{kind}\n"))?;
    std::fs::rename(&new, points.join(number.to_string()))?;
    Ok(number)
}

fn point_dir(dir: &Path, number: u64) -> io::Result<PathBuf> {
    let point = dir.join(POINTS_DIR).join(number.to_string());
    if !point.join(INFO_FILE).is_file() {
        return Err(io::Error::new(io::ErrorKind::NotFound, copy::POINT_UNKNOWN));
    }
    Ok(point)
}

/// Makes a stopped instance what it was at point `number`. How it is now is saved as a point
/// first, and an interruption leaves it wholly as it was or wholly as the point.
pub fn go_back(root: &Path, name: &str, number: u64) -> io::Result<()> {
    args(root, name)?;
    let dir = folder(root, name)?;
    go_back_steps(&dir, number, &mut || Ok(())).inspect_err(|_| {
        // Not committed yet if it is still here: the room it takes is given back. Not while
        // someone else holds the lock, as what is there is then theirs.
        if let Ok(_held) = lock(&dir) {
            let _ = remove_if_there(&dir.join(STAGING));
            let _ = remove_if_there(&dir.join(POINTS_DIR).join(NEW_POINT));
        }
    })
}

fn go_back_steps(dir: &Path, number: u64, step: Step) -> io::Result<()> {
    let (_held, data) = hold(dir, step)?;
    let staging = dir.join(STAGING);
    stage(&point_dir(dir, number)?, &staging)?;
    step()?;
    save_held(dir, true)?;
    step()?;
    std::fs::rename(&staging, dir.join(READY))?;
    step()?;
    // Windows cannot rename a folder with an open file in it.
    drop(data);
    // Committed: what is left of it is finished by whatever uses the instance next.
    settle_held(dir, step).map_err(|err| io::Error::other(copy::back_unfinished(&err)))
}

/// Deletes a restore point, for good.
pub fn drop_point(root: &Path, name: &str, number: u64) -> io::Result<()> {
    args(root, name)?;
    let dir = folder(root, name)?;
    let _held = hold(&dir, &mut || Ok(()))?;
    let gone = dir.join(POINTS_DIR).join(GONE_POINT);
    remove_if_there(&gone)?;
    // Renamed first, so that a point half deleted is never offered.
    std::fs::rename(point_dir(&dir, number)?, &gone)?;
    std::fs::remove_dir_all(gone)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An instance "a" in the state `tag`: two data files and its options all say it.
    fn set(root: &Path, tag: &str) {
        let data = root.join("a").join(DATA_DIR);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("userdata.img"), tag).unwrap();
        std::fs::write(data.join("super.img"), tag).unwrap();
        super::super::set_args(root, "a", &[format!("--{tag}")]).unwrap();
    }

    /// The state a folder of data and options is in, which is one state and not a mix.
    fn state(dir: &Path) -> String {
        let read = |file: &str| std::fs::read_to_string(dir.join(file)).unwrap();
        let tag = read("data/userdata.img");
        assert_eq!(read("data/super.img"), tag);
        assert_eq!(read(ARGS_FILE), format!("--{tag}\n"));
        tag
    }

    fn instance(test: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("proteus-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        super::super::create(&root, "a", &[], Path::new("/")).unwrap();
        set(&root, "old");
        root
    }

    #[test]
    fn a_point_is_gone_back_to_and_going_back_is_undone() {
        let root = instance("point_back");
        let dir = root.join("a");
        std::fs::write(dir.join("data/swap.img"), "x").unwrap();
        std::fs::create_dir_all(dir.join("keymaps")).unwrap();
        let first = save_point(&root, "a").unwrap();
        assert!(!dir.join("points/1/data/swap.img").exists());
        assert!(!dir.join("points/1/data/.lock").exists());
        set(&root, "new");
        std::fs::write(dir.join("keymaps/later.toml"), "map").unwrap();
        go_back(&root, "a", first).unwrap();
        assert_eq!(state(&dir), "old");
        assert!(dir.join("keymaps/later.toml").is_file());
        let all = points(&root, "a").unwrap();
        assert_eq!(all.len(), 2);
        assert!(all[0].before_back && !all[1].before_back);
        go_back(&root, "a", all[0].number).unwrap();
        assert_eq!(state(&dir), "new");
        // The point gone back to stays, so it can be gone back to again.
        assert_eq!(state(&dir.join("points/1")), "old");
        for left in [STAGING, READY, REPLACED] {
            assert!(!dir.join(left).exists(), "{left}");
        }
        // A duplicate gets neither the points nor the lock.
        super::super::clone(&root, "a", "b").unwrap();
        assert!(points(&root, "b").unwrap().is_empty());
        assert!(!root.join("b").join(LOCK_FILE).exists());
        // What a kill left of earlier copies goes with the next use of the points.
        let left = [
            dir.join(STAGING),
            dir.join(POINTS_DIR).join(NEW_POINT),
            dir.join(POINTS_DIR).join(GONE_POINT),
        ];
        for half in &left {
            std::fs::create_dir_all(half.join("half")).unwrap();
        }
        drop_point(&root, "a", first).unwrap();
        assert!(left.iter().all(|half| !half.exists()));
        assert_eq!(points(&root, "a").unwrap().len(), 2);
        assert_eq!(
            go_back(&root, "a", first).unwrap_err().to_string(),
            copy::POINT_UNKNOWN
        );
        // A wipe keeps the points.
        super::super::wipe_data(&root, "a").unwrap();
        assert_eq!(points(&root, "a").unwrap().len(), 2);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn going_back_cut_off_at_any_step_leaves_one_state_whole() {
        for cut in 0.. {
            let root = instance(&format!("point_cut{cut}"));
            let dir = root.join("a");
            let point = save_point(&root, "a").unwrap();
            set(&root, "new");
            let mut steps = 0;
            // Nothing is cleaned up after the failure, as after a kill.
            let done = go_back_steps(&dir, point, &mut || {
                steps += 1;
                if steps > cut {
                    Err(io::Error::other("cut"))
                } else {
                    Ok(())
                }
            });
            // What a start does before it reads anything.
            super::super::start_args(&root, "a", &[]).unwrap();
            let now = state(&dir);
            // The commit is the third step: before it the old, after it the point.
            assert_eq!(now, if cut < 2 { "new" } else { "old" }, "cut {cut}");
            assert_eq!(state(&dir.join("points/1")), "old", "cut {cut}");
            if now == "old" {
                assert_eq!(state(&dir.join("points/2")), "new", "cut {cut}");
            }
            go_back(&root, "a", point).unwrap();
            assert_eq!(state(&dir), "old", "cut {cut}");
            std::fs::remove_dir_all(&root).unwrap();
            if done.is_ok() {
                assert!(cut > 5, "every step was cut: {cut}");
                break;
            }
        }
    }

    #[test]
    fn restore_points_wait_for_a_free_instance() {
        let root = instance("point_busy");
        let dir = root.join("a");
        let point = save_point(&root, "a").unwrap();
        let busy = |err: io::Error| assert_eq!(err.to_string(), copy::INSTANCE_BUSY);
        let running = claim(&dir.join(DATA_DIR)).unwrap();
        busy(save_point(&root, "a").unwrap_err());
        busy(go_back(&root, "a", point).unwrap_err());
        busy(drop_point(&root, "a", point).unwrap_err());
        drop(running);
        // Committed and not yet moved into place, by someone still at it: no start meanwhile.
        std::fs::create_dir_all(dir.join(READY)).unwrap();
        let going = lock(&dir).unwrap();
        // What the other one is in the middle of making is not ours to clean up.
        let halves = [
            dir.join(STAGING).join("half"),
            dir.join(POINTS_DIR).join(NEW_POINT).join("half"),
        ];
        for half in &halves {
            std::fs::create_dir_all(half).unwrap();
        }
        busy(go_back(&root, "a", point).unwrap_err());
        busy(save_point(&root, "a").unwrap_err());
        assert!(halves.iter().all(|half| half.exists()));
        busy(super::super::start_args(&root, "a", &[]).unwrap_err());
        drop(going);
        super::super::start_args(&root, "a", &[]).unwrap();
        assert!(!dir.join(READY).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
