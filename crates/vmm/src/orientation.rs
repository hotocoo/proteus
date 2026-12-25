//! Which way up the guest's screen is shown. Android turns what it draws when the device turns (or
//! an app asks for landscape), but the display panel keeps its own shape; the emulator turns the
//! picture back so it reads upright, and turns positions given upright (taps, key maps, the
//! window's mouse) into the panel's own before they reach the touchscreen, which Android turns
//! again itself.
//!
//! Turns are quarter turns of Android's display rotation: 0 is the panel's natural way up, 1 is
//! `ROTATION_90`, whose picture lies on the panel turned a quarter clockwise.

use std::borrow::Cow;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use devices::virtio::gpu::{BYTES_PER_PIXEL, Frame};

use crate::adb;
use crate::config::{
    ORIENTATION_FOLLOW, ORIENTATION_PROBE, ORIENTATION_RETRY, ORIENTATION_TIMEOUT,
};
use crate::copy;
use crate::frames::Changes;

/// What starts each line that names the display's rotation: `dumpsys display` first, then one
/// Android logs at every change.
const ORIENTATION_FIELDS: [&str; 2] = ["mCurrentOrientation=", "Display id=0 rotation changed to "];
/// Quarter turns in a whole turn.
const TURNS: u8 = 4;

/// Prints the display's rotation, then follows Android's log for changes of it until
/// `time` is over. Asking again and again instead cost an idle instance half of its
/// host CPU. `-T` starts the log before the rotation is asked, so no change falls between. The
/// guest ends `logcat` itself: one the host only hangs up on would stay running. `grep` reads the
/// whole dump: stopping at the first match (`-m1`) broke the pipe, and system_server logged a
/// ten-line stack trace for it.
fn follow_command(time: Duration) -> String {
    format!(
        "sh -c 't=$(date \"+%m-%d %H:%M:%S.000\"); \
         dumpsys display 2>/dev/null | grep {}; \
         timeout {} logcat -b system -v raw -T \"$t\" -e \"^{}\" -s WindowManager:I'",
        ORIENTATION_FIELDS[0],
        time.as_secs(),
        ORIENTATION_FIELDS[1],
    )
}

/// The rotation a line of what `follow_command` prints names.
pub fn parse(line: &str) -> Option<u8> {
    let (_, rest) = ORIENTATION_FIELDS
        .iter()
        .find_map(|field| line.split_once(field))?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|turns| *turns < TURNS)
}

/// Calls `changed` with each new rotation in the lines written to it.
struct Follower<F> {
    line: Vec<u8>,
    last: Arc<AtomicU8>,
    changed: Arc<Mutex<F>>,
    /// Set once the log has named a rotation: not every Android image writes that line.
    logs: Arc<AtomicBool>,
    /// Whether any rotation was named.
    answered: bool,
}

impl<F: Fn(u8)> Write for Follower<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for &byte in bytes {
            if byte != b'\n' {
                self.line.push(byte);
                continue;
            }
            let line = String::from_utf8_lossy(&self.line);
            if line.starts_with(ORIENTATION_FIELDS[1]) {
                self.logs.store(true, Ordering::SeqCst);
            }
            if let Some(turns) = parse(&line) {
                self.answered = true;
                if self.last.swap(turns, Ordering::SeqCst) != turns {
                    (self.changed.lock().unwrap_or_else(PoisonError::into_inner))(turns);
                }
            }
            self.line.clear();
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Size of the picture shown upright, for a panel of `panel` pixels.
pub fn upright_size(panel: (u32, u32), turns: u8) -> (u32, u32) {
    if turns % 2 == 1 {
        (panel.1, panel.0)
    } else {
        panel
    }
}

/// A box that holds the picture whichever way up it is shown: for checking positions given upright
/// (key maps) before it is known how the app will hold the screen.
pub fn any_way_up(panel: (u32, u32)) -> (u32, u32) {
    let long = panel.0.max(panel.1);
    (long, long)
}

/// The panel pixel under the upright picture's pixel `(x, y)`. `None` outside the picture.
pub fn to_panel(x: u32, y: u32, panel: (u32, u32), turns: u8) -> Option<(u32, u32)> {
    let (width, height) = upright_size(panel, turns);
    if x >= width || y >= height {
        return None;
    }
    let (last_x, last_y) = (panel.0 - 1, panel.1 - 1);
    Some(match turns % TURNS {
        0 => (x, y),
        1 => (last_x - y, x),
        2 => (last_x - x, last_y - y),
        _ => (y, last_y - x),
    })
}

/// `frame` turned upright, in the same pixel format. Borrowed as it is when nothing turns.
pub fn upright<'a>(frame: &Frame<'a>, turns: u8) -> (u32, u32, Cow<'a, [u8]>) {
    let panel = (frame.width, frame.height);
    let (width, height) = upright_size(panel, turns);
    let stride = frame.width as usize * BYTES_PER_PIXEL;
    // A frame whose size and pixels disagree is passed on as it is, for its user to refuse.
    if turns.is_multiple_of(TURNS) || frame.pixels.len() != stride * frame.height as usize {
        return (frame.width, frame.height, Cow::Borrowed(frame.pixels));
    }
    let mut pixels = Vec::with_capacity(frame.pixels.len());
    for y in 0..height {
        for x in 0..width {
            let (px, py) = to_panel(x, y, panel, turns).unwrap_or_default();
            let at = py as usize * stride + px as usize * BYTES_PER_PIXEL;
            pixels.extend_from_slice(&frame.pixels[at..at + BYTES_PER_PIXEL]);
        }
    }
    (width, height, Cow::Owned(pixels))
}

/// Follows which way up the guest's display is and calls `changed` with the new turns whenever
/// that changes, until `done` is set. A stream that ends (the time is up, the guest restarted) is
/// opened again after `ORIENTATION_RETRY`. On an image that does not log its rotation, it is asked
/// again and again, but only while the guest draws (`changes`).
pub fn watch(
    adb_port: Arc<AtomicU16>,
    done: Arc<AtomicBool>,
    mut changes: Changes,
    changed: impl Fn(u8) + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(copy::ORIENTATION_THREAD.into())
        .spawn(move || {
            let (last, changed) = (Arc::new(AtomicU8::new(0)), Arc::new(Mutex::new(changed)));
            let logs = Arc::new(AtomicBool::new(false));
            while !done.load(Ordering::SeqCst) {
                crate::pause::PAUSE.wait();
                let logging = logs.load(Ordering::SeqCst);
                let port = adb_port.load(Ordering::SeqCst);
                if port != 0 && (logging || changes.due()) {
                    let time = if logging {
                        ORIENTATION_FOLLOW
                    } else {
                        ORIENTATION_PROBE
                    };
                    let mut follower = Follower {
                        line: Vec::new(),
                        last: Arc::clone(&last),
                        changed: Arc::clone(&changed),
                        logs: Arc::clone(&logs),
                        answered: false,
                    };
                    // On a thread of its own, left behind at the end: a read of a silent stream
                    // cannot be interrupted, and quitting must not wait for it. Until Android is
                    // up there is no answer; that is not worth reporting.
                    let reading = std::thread::spawn(move || {
                        let idle = time + ORIENTATION_TIMEOUT;
                        let _ = adb::exec_within(
                            port,
                            &follow_command(time),
                            None,
                            &mut follower,
                            idle,
                        );
                        follower.answered
                    });
                    while !reading.is_finished() && !done.load(Ordering::SeqCst) {
                        std::thread::sleep(ORIENTATION_RETRY);
                    }
                    if reading.is_finished() && !reading.join().unwrap_or(false) {
                        changes.missed();
                    }
                }
                std::thread::sleep(ORIENTATION_RETRY);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_is_read_from_the_display_service() {
        assert_eq!(parse("    mCurrentOrientation=1"), Some(1));
        let logged = "Display id=0 rotation changed to 2 from 3, lastOrientation=-1";
        assert_eq!(parse(logged), Some(2));
        assert_eq!(parse("mCurrentOrientation=3"), Some(3));
        assert_eq!(parse("mCurrentOrientation=4"), None);
        assert_eq!(parse("nothing here"), None);
    }

    #[test]
    fn each_change_is_told_once_however_the_lines_arrive() {
        let told = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&told);
        let mut follower = Follower {
            line: Vec::new(),
            last: Arc::default(),
            changed: Arc::new(Mutex::new(move |turns| log.lock().unwrap().push(turns))),
            logs: Arc::default(),
            answered: false,
        };
        follower.write_all(b"    mCurrentOrientation=0\n").unwrap();
        assert!(!follower.logs.load(Ordering::SeqCst), "asked, not logged");
        for part in [
            "mCurrentOrientation=0\nDisplay id=0 rota",
            "tion changed to 1 from 0\nmCurrentOrientation=1\n",
        ] {
            follower.write_all(part.as_bytes()).unwrap();
        }
        assert_eq!(*told.lock().unwrap(), [1]);
        assert!(follower.logs.load(Ordering::SeqCst));
    }

    #[test]
    fn upright_positions_land_where_android_drew_them() {
        // A portrait panel 720x1280. At ROTATION_90 Android draws its top-left corner (the clock)
        // at the panel's top-right, so the upright picture's top-left is the panel's top-right.
        let panel = (720, 1280);
        assert_eq!(upright_size(panel, 1), (1280, 720));
        assert_eq!(to_panel(0, 0, panel, 1), Some((719, 0)));
        assert_eq!(to_panel(1279, 719, panel, 1), Some((0, 1279)));
        assert_eq!(to_panel(0, 0, panel, 2), Some((719, 1279)));
        assert_eq!(to_panel(0, 0, panel, 3), Some((0, 1279)));
        assert_eq!(to_panel(5, 7, panel, 0), Some((5, 7)));
        assert_eq!(to_panel(1280, 0, panel, 1), None);
        assert_eq!(to_panel(0, 720, panel, 1), None);
    }

    #[test]
    fn every_turn_reaches_every_panel_pixel_once() {
        let panel = (3, 2);
        for turns in 0..TURNS {
            let (width, height) = upright_size(panel, turns);
            let mut seen = [false; 6];
            for y in 0..height {
                for x in 0..width {
                    let (px, py) = to_panel(x, y, panel, turns).unwrap();
                    let at = (py * panel.0 + px) as usize;
                    assert!(!seen[at], "turns {turns}");
                    seen[at] = true;
                }
            }
            assert!(seen.iter().all(|seen| *seen));
        }
    }

    #[test]
    fn frame_is_turned_upright() {
        // Panel 2x1: pixel A then B. A quarter turn shows them as a 1x2 column, B above A
        // (the panel's right end is the picture's top).
        let a = [1, 1, 1, 1];
        let b = [2, 2, 2, 2];
        let pixels = [a, b].concat();
        let frame = Frame {
            width: 2,
            height: 1,
            format: 0,
            pixels: &pixels,
        };
        let (width, height, turned) = upright(&frame, 1);
        assert_eq!((width, height), (1, 2));
        assert_eq!(turned, [b, a].concat());
    }
}
