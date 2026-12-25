//! The control socket: a local socket that takes one command per line and answers each with one line.
//!
//! This is how anything outside the emulator (the `proteus ctl` command, a script, later the GUI) drives
//! a running instance. A command is plain words separated by spaces:
//!
//! ```text
//! tap <x> <y>
//! swipe <x1> <y1> <x2> <y2> [<milliseconds>]
//! touch <finger> <x> <y>
//! lift <finger>
//! key <code> [down|up]
//! pad [<n>] <control> <value>
//! screenshot <file>
//! screenrecord <file> [<seconds>]
//! video <file>
//! video stop
//! replay on|off
//! clip <file>
//! install <file or directory>
//! add <file or directory> [<tab> <another>]...
//! location <latitude> <longitude> [<metres above sea level>]
//! location <map link>
//! walk <degrees from north> <km/h>
//! walk stop
//! route <gpx file> [<km/h>]
//! rotate <x> <y> <z>
//! shake
//! stop
//! wait <milliseconds>
//! run <file> [<times>]
//! record <file>
//! record-stop
//! cancel
//! ```
//!
//! A macro is a file of these commands, one per line; `#` starts a comment. `record` writes one
//! from the touches and keys that follow, with the pauses between them, until `record-stop`. `run`
//! plays one, and `cancel` stops a macro that is playing.
//!
//! A recording notes the screen its positions are on, in a comment older versions skip:
//! `# proteus-size: <width> <height> [<width> <height>]`, the whole screen as shown upright, then
//! the logical size (`wm size`) as shown, if Android had one. The positions after such a line are
//! converted as key maps are (`keymap::fit`) to the screen there is when each is played; those
//! before the first one, so all of a file without it, are used as written. A screen held the other
//! way (landscape for portrait) ends the macro, as does a position that has no place on this one.
//!
//! `install` takes an APK, a directory of split APKs, or an `.apks` / `.xapk` archive (whose OBB
//! files are copied too). `screenrecord` records the screen (no sound) for the given time, up to
//! three minutes, and saves it as MP4. Both go through the guest's `adb`.
//!
//! `video` records the screen with the game's sound into an MP4, for as long as wanted, until
//! `video stop`. With `replay on`, `clip` saves the last 30 seconds. The Mac does the encoding;
//! Linux and Windows have only `screenrecord`.
//!
//! Gamepad controls are `a`, `b`, `x`, `y`, `l1`, `r1`, `l2`, `r2`, `select`, `start`, `mode`,
//! `thumbl` and `thumbr` (value `down`, `up`, 1 or 0), the sticks `lx`, `ly`, `rx` and `ry` (-1 to 1,
//! right and down positive), the triggers `lt` and `rt` (0 to 1) and the direction pad `hatx` and
//! `haty` (-1, 0 or 1). `<n>` picks the gamepad, from 1 (the default) to 4.
//!
//! Positions are display pixels, key codes are Linux key codes, and angles are degrees. The answer is `ok`, or `error:`
//! followed by the reason. Unix sockets only; a Windows host will need a named pipe here.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

// Windows has AF_UNIX sockets too (since 10 1803), but the standard library does not wrap them.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
#[cfg(windows)]
use uds_windows::{UnixListener, UnixStream};

use devices::virtio::input::{InputEvent, InputHandle};

use crate::config::MAX_GAMEPADS;
use crate::config::{CLOCK_SET_WAIT, PAUSE_BOOTED_ASK};
use crate::config::{CTL_ACCEPT_RETRY, CTL_REPLY_TIMEOUT, SYNC_IO_TIMEOUT, SYNC_QUEUE};
use crate::config::{
    DEFAULT_SWIPE, MACRO_CANCEL_POLL, MACRO_MAX_BYTES, SWIPE_MAX, SWIPE_STEP, TAP_HOLD,
};
use crate::config::{GUEST_RECORDING, MAX_KMH, ROUTE_DEFAULT_KMH, SCREENRECORD_MAX};
use crate::copy;
use crate::frames::Screen;
use crate::input::{self, PadControl, PadKind, TOUCH_SLOTS, Touch};
use crate::location::{self, Fix, Location};
use crate::pause::PAUSE;
use crate::sensors::Motion;
use crate::session::PowerSwitch;
use crate::shared::lock;

/// A shell that reads its script from what is sent to it, without `sh`'s prompt and echo.
const SCRIPT_FROM_INPUT: &str = "sh /proc/self/fd/0";

const WORD_TAP: &str = "tap";
const WORD_SWIPE: &str = "swipe";
const WORD_TOUCH: &str = "touch";
const WORD_LIFT: &str = "lift";
const WORD_KEY: &str = "key";
const WORD_PAD: &str = "pad";
const WORD_SCREENSHOT: &str = "screenshot";
const WORD_SCREENRECORD: &str = "screenrecord";
const WORD_VIDEO: &str = "video";
const WORD_REPLAY: &str = "replay";
const WORD_CLIP: &str = "clip";
const WORD_ON: &str = "on";
const WORD_OFF: &str = "off";
const WORD_INSTALL: &str = "install";
const WORD_PUSH: &str = "push";
const WORD_ADD: &str = "add";
/// Between the files of one `add`, as a name may hold spaces.
const ADD_SEPARATOR: char = '\t';
pub const WORD_LOCATION: &str = "location";
const WORD_WALK: &str = "walk";
const WORD_ROUTE: &str = "route";
const WORD_ROTATE: &str = "rotate";
const WORD_SHAKE: &str = "shake";
pub const WORD_STOP: &str = "stop";
pub const WORD_SHUTDOWN: &str = "shutdown";
pub const WORD_PAUSE: &str = "pause";
pub const WORD_RESUME: &str = "resume";
/// Asks Android to power off, as its power menu does.
/// (`reboot -p` alone goes straight to init: apps are not told, and what they or Android had not
/// written yet is lost). That stays for an Android too stuck to answer within `SHUTDOWN_ASK`.
const SHUTDOWN_COMMAND: &str = "timeout 3 svc power shutdown || reboot -p";
/// Writes everything the guest still holds to its disks.
const SYNC_COMMAND: &str = "sync";
/// Takes milliseconds since 1970; `adb`'s shell is allowed it, `date` is not.
const CLOCK_COMMAND: &str = "cmd alarm set-time";
/// The marker beside the control socket while paused.
const PAUSED_EXTENSION: &str = "paused";
const BOOTED_QUERY: &str = "getprop sys.boot_completed";
const BOOTED_ANSWER: &str = "1";
const WORD_WAIT: &str = "wait";
const WORD_RUN: &str = "run";
const WORD_RECORD: &str = "record";
const WORD_RECORD_STOP: &str = "record-stop";
const WORD_CANCEL: &str = "cancel";
const WORD_SHELL: &str = "shell";
const WORD_WINDOW_SHOT: &str = "window-screenshot";
const WORD_WINDOW_CLICK: &str = "window-click";
const WORD_WINDOW_MOVE: &str = "window-move";
const WORD_WINDOW_KEY: &str = "window-key";
const WORD_WINDOW_SCROLL: &str = "window-scroll";
const WORD_WINDOW_RESIZE: &str = "window-resize";
const WORD_WINDOW_FULLSCREEN: &str = "window-fullscreen";
const WORD_WINDOW_QUIT: &str = "window-quit";
/// Starts each line of what a `shell` command printed, so the answer line after them stands out.
pub const SHELL_LINE: &str = "| ";
/// What one command line may hold at most. The protocol is one short line per command, so a
/// client that streams without newlines must cost this much buffer and nothing more.
const MAX_LINE_BYTES: u64 = 64 * 1024;
const MACRO_COMMENT: char = '#';
/// Starts the comment that says which screen the macro positions after it are on.
const MACRO_SIZE: &str = "# proteus-size:";
/// A comment that starts with this word is meant as that line, and refused if it is not one.
const MACRO_SIZE_WORD: &str = "proteus-size";
/// Starts a line a follower is sent: the command has already been synced once, so it is carried out
/// and not passed on, which keeps two instances that follow each other from echoing forever.
const SYNC_PREFIX: &str = "sync ";
/// Between a synced command and the screen its positions are on, as `Shown::sizes` writes it.
const SYNC_SCREEN: char = '\t';
/// Only one screen recording at a time, as they share a file in the guest.
static SCREENRECORDING: Mutex<()> = Mutex::new(());
const WORD_DOWN: &str = "down";
const WORD_UP: &str = "up";

/// The finger `tap` and `swipe` use: the last one, so that they stay clear of `touch 0`, `touch 1`…
const GESTURE_FINGER: u32 = TOUCH_SLOTS - 1;
/// The socket file is created for its owner alone: anyone who can connect controls the guest.
#[cfg(unix)]
const SOCKET_UMASK: libc::mode_t = 0o177;

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Tap {
        x: u32,
        y: u32,
    },
    Swipe {
        from: (u32, u32),
        to: (u32, u32),
        duration: Duration,
    },
    Touch {
        finger: u32,
        x: u32,
        y: u32,
    },
    Lift {
        finger: u32,
    },
    /// `down` is `None` for a full press: down, then up.
    Key {
        code: u16,
        down: Option<bool>,
    },
    /// A gamepad control moved; see `input::pad_event` for the values.
    Pad {
        /// Which guest gamepad, counting from 0.
        pad: usize,
        control: PadControl,
        value: f64,
    },
    Screenshot(PathBuf),
    /// Start a video with sound into the file, or end the one under way.
    Video(Option<PathBuf>),
    /// Keep the last seconds, or stop keeping them.
    Replay(bool),
    /// Save the last seconds.
    Clip(PathBuf),
    /// Record the screen into an MP4 file for this long.
    Screenrecord {
        path: PathBuf,
        duration: Duration,
    },
    /// Install the app at this path.
    Install(PathBuf),
    /// Files dropped on the window: apps are installed, the rest copied to Download.
    Add(Vec<PathBuf>),
    /// Copy the file at `path` into the guest, to `to` (a path with no spaces).
    Push {
        path: PathBuf,
        to: String,
    },
    Location {
        latitude: f64,
        longitude: f64,
        altitude: f64,
    },
    /// Walk at `(degrees from north, km/h)` from where the device is; `None` stops.
    Walk(Option<(f64, f64)>),
    /// Follow the route in a GPX file at this many km/h.
    Route {
        path: PathBuf,
        km_per_hour: f64,
    },
    /// Degrees about the device's x, y and z axes.
    Rotate([f64; 3]),
    Shake,
    /// Run a command in the guest's shell, through adb.
    Shell(String),
    /// Save what the window shows, controls included, as a PNG.
    WindowShot(PathBuf),
    /// Click the window at a point, in window points from its top left, as the mouse would.
    WindowClick {
        x: f64,
        y: f64,
    },
    /// Move the mouse pointer to a point of the window.
    WindowMove {
        x: f64,
        y: f64,
    },
    /// Press or let go of a key, mouse button or gamepad button of the window's key map, by its
    /// key map code.
    WindowKey {
        code: u16,
        down: bool,
    },
    /// Turn the mouse wheel over a point of the window by this many lines (positive is up).
    WindowScroll {
        x: f64,
        y: f64,
        lines: f64,
    },
    /// Resize the window to this many points, as dragging its edge would.
    WindowResize {
        width: f64,
        height: f64,
    },
    /// Put the window in full screen, or take it out.
    WindowFullscreen,
    /// Quits the program the way the system's own Quit does (on a Mac: Cmd+Q, the Dock).
    WindowQuit,
    /// Turn the machine off without asking the guest.
    Stop,
    /// Shut Android down, then turn the machine off.
    Shutdown,
    /// Freeze the guest until `Resume`.
    Pause,
    Resume,
    Wait(Duration),
    /// Play the macro in a file this many times.
    Run {
        path: PathBuf,
        times: u32,
    },
    /// Start recording a macro into a file.
    Record(PathBuf),
    RecordStop,
    /// Stop the macro that is playing.
    Cancel,
}

impl Command {
    /// Whether this is something a macro recording keeps: what the player did to the guest.
    fn is_input(&self) -> bool {
        matches!(
            self,
            Self::Tap { .. }
                | Self::Swipe { .. }
                | Self::Touch { .. }
                | Self::Lift { .. }
                | Self::Key { .. }
                | Self::Pad { .. }
        )
    }

    /// Whether this only lets go of something: a finger, a key or a gamepad control.
    fn is_release(&self) -> bool {
        match *self {
            Self::Lift { .. } => true,
            Self::Key { down, .. } => down == Some(false),
            Self::Pad { value, .. } => value == 0.0,
            _ => false,
        }
    }

    /// Whether this can be done with the guest frozen: it does not touch it, ends the pause, or
    /// only lets go of something, which the guest takes in when it goes on.
    fn works_paused(&self) -> bool {
        self.is_release()
            || matches!(
                self,
                Self::Pause
                    | Self::Resume
                    | Self::Stop
                    | Self::Shutdown
                    | Self::Cancel
                    | Self::Wait(_)
                    | Self::Record(_)
                    | Self::RecordStop
                    // How the device is held and where it is are kept here, and read later.
                    | Self::Rotate(_)
                    | Self::Walk(None)
                    | Self::Video(None)
                    | Self::Replay(_)
                    | Self::Clip(_)
                    | Self::Screenshot(_)
                    | Self::WindowShot(_)
                    | Self::WindowClick { .. }
                    | Self::WindowMove { .. }
                    | Self::WindowKey { .. }
                    | Self::WindowScroll { .. }
                    | Self::WindowResize { .. }
                    | Self::WindowFullscreen
                    | Self::WindowQuit
            )
    }

    /// What lets go of the finger, key or gamepad control this command puts down, moves or
    /// releases; `None` for one that leaves nothing held.
    fn release(&self) -> Option<Self> {
        match *self {
            Self::Touch { finger, .. } | Self::Lift { finger } => Some(Self::Lift { finger }),
            Self::Key {
                code,
                down: Some(_),
            } => Some(Self::Key {
                code,
                down: Some(false),
            }),
            Self::Pad { pad, control, .. } => Some(Self::Pad {
                pad,
                control,
                value: 0.0,
            }),
            _ => None,
        }
    }
}

/// The command as it is typed. `parse` reads this back to the same command.
impl std::fmt::Display for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tap { x, y } => write!(f, "{WORD_TAP} {x} {y}"),
            Self::Swipe { from, to, duration } => {
                let millis = duration.as_millis();
                write!(
                    f,
                    "{WORD_SWIPE} {} {} {} {} {millis}",
                    from.0, from.1, to.0, to.1
                )
            }
            Self::Touch { finger, x, y } => write!(f, "{WORD_TOUCH} {finger} {x} {y}"),
            Self::Lift { finger } => write!(f, "{WORD_LIFT} {finger}"),
            Self::Key { code, down: None } => write!(f, "{WORD_KEY} {code}"),
            Self::Key {
                code,
                down: Some(down),
            } => {
                let state = if *down { WORD_DOWN } else { WORD_UP };
                write!(f, "{WORD_KEY} {code} {state}")
            }
            Self::Pad {
                pad: 0,
                control,
                value,
            } => write!(f, "{WORD_PAD} {} {value}", control.name),
            Self::Pad {
                pad,
                control,
                value,
            } => write!(f, "{WORD_PAD} {} {} {value}", pad + 1, control.name),
            Self::Screenrecord { path, duration } => {
                write!(
                    f,
                    "{WORD_SCREENRECORD} {} {}",
                    path.display(),
                    duration.as_secs()
                )
            }
            Self::Video(Some(path)) => write!(f, "{WORD_VIDEO} {}", path.display()),
            Self::Video(None) => write!(f, "{WORD_VIDEO} {WORD_STOP}"),
            Self::Replay(on) => {
                write!(f, "{WORD_REPLAY} {}", if *on { WORD_ON } else { WORD_OFF })
            }
            Self::Clip(path) => write!(f, "{WORD_CLIP} {}", path.display()),
            Self::Install(path) => write!(f, "{WORD_INSTALL} {}", path.display()),
            Self::Add(paths) => {
                let paths: Vec<_> = paths.iter().map(|path| path.to_string_lossy()).collect();
                write!(f, "{WORD_ADD} {}", paths.join(&ADD_SEPARATOR.to_string()))
            }
            Self::Push { path, to } => write!(f, "{WORD_PUSH} {} {to}", path.display()),
            Self::Screenshot(path) => write!(f, "{WORD_SCREENSHOT} {}", path.display()),
            Self::Location {
                latitude,
                longitude,
                altitude,
            } => write!(f, "{WORD_LOCATION} {latitude} {longitude} {altitude}"),
            Self::Walk(Some((bearing, speed))) => write!(f, "{WORD_WALK} {bearing} {speed}"),
            Self::Walk(None) => write!(f, "{WORD_WALK} {WORD_STOP}"),
            Self::Route { path, km_per_hour } => {
                write!(f, "{WORD_ROUTE} {} {km_per_hour}", path.display())
            }
            Self::Rotate([x, y, z]) => write!(f, "{WORD_ROTATE} {x} {y} {z}"),
            Self::Shake => f.write_str(WORD_SHAKE),
            Self::Shell(command) => write!(f, "{WORD_SHELL} {command}"),
            Self::WindowShot(path) => write!(f, "{WORD_WINDOW_SHOT} {}", path.display()),
            Self::WindowClick { x, y } => write!(f, "{WORD_WINDOW_CLICK} {x} {y}"),
            Self::WindowMove { x, y } => write!(f, "{WORD_WINDOW_MOVE} {x} {y}"),
            Self::WindowKey { code, down } => {
                let name = input::key_or_button_name(*code).unwrap_or_default();
                let way = if *down { WORD_DOWN } else { WORD_UP };
                write!(f, "{WORD_WINDOW_KEY} {name} {way}")
            }
            Self::WindowScroll { x, y, lines } => write!(f, "{WORD_WINDOW_SCROLL} {x} {y} {lines}"),
            Self::WindowResize { width, height } => {
                write!(f, "{WORD_WINDOW_RESIZE} {width} {height}")
            }
            Self::WindowFullscreen => f.write_str(WORD_WINDOW_FULLSCREEN),
            Self::WindowQuit => f.write_str(WORD_WINDOW_QUIT),
            Self::Stop => f.write_str(WORD_STOP),
            Self::Shutdown => f.write_str(WORD_SHUTDOWN),
            Self::Pause => f.write_str(WORD_PAUSE),
            Self::Resume => f.write_str(WORD_RESUME),
            Self::Wait(duration) => write!(f, "{WORD_WAIT} {}", duration.as_millis()),
            Self::Run { path, times } => write!(f, "{WORD_RUN} {} {times}", path.display()),
            Self::Record(path) => write!(f, "{WORD_RECORD} {}", path.display()),
            Self::RecordStop => f.write_str(WORD_RECORD_STOP),
            Self::Cancel => f.write_str(WORD_CANCEL),
        }
    }
}

/// Reads one command line. `None` if it is not a command in the form the module text gives.
pub fn parse(line: &str) -> Option<Command> {
    let line = line.trim();
    let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    let numbers: Option<Vec<u32>> = rest.split_whitespace().map(|n| n.parse().ok()).collect();
    let reals: Option<Vec<f64>> = rest.split_whitespace().map(|n| n.parse().ok()).collect();
    if word == WORD_SHELL && !rest.is_empty() {
        return Some(Command::Shell(rest.to_owned()));
    }
    match (word, reals.as_deref()) {
        (WORD_LOCATION, Some(&[latitude, longitude])) => {
            return Some(Command::Location {
                latitude,
                longitude,
                altitude: 0.0,
            });
        }
        (WORD_LOCATION, Some(&[latitude, longitude, altitude])) => {
            return Some(Command::Location {
                latitude,
                longitude,
                altitude,
            });
        }
        (WORD_ROTATE, Some(&[x, y, z])) => return Some(Command::Rotate([x, y, z])),
        (WORD_WINDOW_CLICK, Some(&[x, y])) if x.is_finite() && y.is_finite() => {
            return Some(Command::WindowClick { x, y });
        }
        (WORD_WINDOW_MOVE, Some(&[x, y])) if x.is_finite() && y.is_finite() => {
            return Some(Command::WindowMove { x, y });
        }
        (WORD_WINDOW_RESIZE, Some(&[width, height]))
            if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 =>
        {
            return Some(Command::WindowResize { width, height });
        }
        (WORD_WINDOW_SCROLL, Some(&[x, y, lines]))
            if x.is_finite() && y.is_finite() && lines.is_finite() =>
        {
            return Some(Command::WindowScroll { x, y, lines });
        }
        (WORD_WALK, Some(&[bearing, speed])) if bearing.is_finite() && speed.is_finite() => {
            return Some(Command::Walk(Some((bearing, speed))));
        }
        (WORD_LOCATION, None) if !rest.is_empty() => {
            let fix = location::from_link(rest)?;
            return Some(Command::Location {
                latitude: fix.latitude,
                longitude: fix.longitude,
                altitude: fix.altitude,
            });
        }
        (WORD_SHAKE, Some(&[])) => return Some(Command::Shake),
        (WORD_WINDOW_FULLSCREEN, Some(&[])) => return Some(Command::WindowFullscreen),
        (WORD_WINDOW_QUIT, Some(&[])) => return Some(Command::WindowQuit),
        (WORD_STOP, Some(&[])) => return Some(Command::Stop),
        (WORD_SHUTDOWN, Some(&[])) => return Some(Command::Shutdown),
        (WORD_PAUSE, Some(&[])) => return Some(Command::Pause),
        (WORD_RESUME, Some(&[])) => return Some(Command::Resume),
        (WORD_WALK, None) if rest == WORD_STOP => return Some(Command::Walk(None)),
        (WORD_ROUTE, _) if !rest.is_empty() => {
            let speed = rest
                .rsplit_once(char::is_whitespace)
                .and_then(|(path, last)| {
                    let speed: f64 = last.parse().ok().filter(|speed: &f64| speed.is_finite())?;
                    Some((path.trim_end(), speed))
                });
            let (path, km_per_hour) = speed.unwrap_or((rest, ROUTE_DEFAULT_KMH));
            return Some(Command::Route {
                path: path.into(),
                km_per_hour,
            });
        }
        (WORD_RECORD_STOP, Some(&[])) => return Some(Command::RecordStop),
        (WORD_CANCEL, Some(&[])) => return Some(Command::Cancel),
        _ => {}
    }
    match (word, numbers.as_deref()) {
        (WORD_TAP, Some(&[x, y])) => Some(Command::Tap { x, y }),
        (WORD_SWIPE, Some(&[x1, y1, x2, y2])) => Some(Command::Swipe {
            from: (x1, y1),
            to: (x2, y2),
            duration: DEFAULT_SWIPE,
        }),
        (WORD_SWIPE, Some(&[x1, y1, x2, y2, millis])) => {
            let duration = Duration::from_millis(millis.into());
            (duration <= SWIPE_MAX).then_some(Command::Swipe {
                from: (x1, y1),
                to: (x2, y2),
                duration,
            })
        }
        (WORD_TOUCH, Some(&[finger, x, y])) => Some(Command::Touch { finger, x, y }),
        (WORD_LIFT, Some(&[finger])) => Some(Command::Lift { finger }),
        (WORD_KEY, _) => {
            let mut words = rest.split_whitespace();
            let code = words.next()?.parse().ok()?;
            let down = match words.next() {
                None => None,
                Some(WORD_DOWN) => Some(true),
                Some(WORD_UP) => Some(false),
                Some(_) => return None,
            };
            words
                .next()
                .is_none()
                .then_some(Command::Key { code, down })
        }
        (WORD_PAD, _) => {
            let (mut name, mut value) = rest.split_once(char::is_whitespace)?;
            // A leading number says which pad; without one it is the first.
            let mut pad = 0;
            if let Ok(number) = name.parse::<usize>() {
                pad = number.checked_sub(1).filter(|pad| *pad < MAX_GAMEPADS)?;
                (name, value) = value.trim_start().split_once(char::is_whitespace)?;
            }
            let control = input::pad_control(name)?;
            let value = match (control.kind, value.trim()) {
                (PadKind::Button, WORD_DOWN) => 1.0,
                (PadKind::Button, WORD_UP) => 0.0,
                (_, number) => number
                    .parse()
                    .ok()
                    .filter(|value: &f64| value.is_finite())?,
            };
            Some(Command::Pad {
                pad,
                control,
                value,
            })
        }
        (WORD_SCREENSHOT, _) if !rest.is_empty() => Some(Command::Screenshot(rest.into())),
        (WORD_VIDEO, _) if rest == WORD_STOP => Some(Command::Video(None)),
        (WORD_VIDEO, _) if !rest.is_empty() => Some(Command::Video(Some(rest.into()))),
        (WORD_REPLAY, _) if rest == WORD_ON => Some(Command::Replay(true)),
        (WORD_REPLAY, _) if rest == WORD_OFF => Some(Command::Replay(false)),
        (WORD_CLIP, _) if !rest.is_empty() => Some(Command::Clip(rest.into())),
        (WORD_WAIT, Some(&[millis])) => Some(Command::Wait(Duration::from_millis(millis.into()))),
        (WORD_RECORD, _) if !rest.is_empty() => Some(Command::Record(rest.into())),
        (WORD_RUN, _) if !rest.is_empty() => {
            let (path, times) = counted(rest).unwrap_or((rest, 1));
            Some(Command::Run {
                path: path.into(),
                times,
            })
        }
        (WORD_SCREENRECORD, _) if !rest.is_empty() => {
            let (path, seconds) =
                counted(rest).unwrap_or((rest, SCREENRECORD_MAX.as_secs() as u32));
            Some(Command::Screenrecord {
                path: path.into(),
                duration: Duration::from_secs(seconds.into()),
            })
        }
        (WORD_INSTALL, _) if !rest.is_empty() => Some(Command::Install(rest.into())),
        (WORD_ADD, _) if !rest.is_empty() => Some(Command::Add(
            rest.split(ADD_SEPARATOR).map(PathBuf::from).collect(),
        )),
        (WORD_PUSH, _) => {
            let (path, to) = rest.rsplit_once(char::is_whitespace)?;
            let path = path.trim_end();
            (!path.is_empty() && to.starts_with('/')).then(|| Command::Push {
                path: path.into(),
                to: to.to_owned(),
            })
        }
        (WORD_WINDOW_KEY, _) => {
            let (name, way) = rest.split_once(char::is_whitespace)?;
            let down = match way.trim() {
                WORD_DOWN => true,
                WORD_UP => false,
                _ => return None,
            };
            let code = input::key_or_button_code(name)?;
            Some(Command::WindowKey { code, down })
        }
        (WORD_WINDOW_SHOT, _) if !rest.is_empty() => Some(Command::WindowShot(rest.into())),
        _ => None,
    }
}

/// `line` with a relative file name made absolute against `dir`, the caller's folder: the machine
/// would otherwise look for it in its own working folder. Other lines come back as they are.
pub fn with_absolute_paths(line: &str, dir: &Path) -> String {
    let Some(mut command) = parse(line) else {
        return line.to_owned();
    };
    if let Command::Add(paths) = &mut command {
        for path in paths {
            *path = dir.join(&*path);
        }
        return command.to_string();
    }
    let path = match &mut command {
        Command::Screenshot(path)
        | Command::Video(Some(path))
        | Command::Clip(path)
        | Command::Install(path)
        | Command::Push { path, .. }
        | Command::WindowShot(path)
        | Command::Record(path)
        | Command::Screenrecord { path, .. }
        | Command::Route { path, .. }
        | Command::Run { path, .. } => path,
        _ => return line.to_owned(),
    };
    if path.is_absolute() {
        return line.to_owned();
    }
    *path = dir.join(&*path);
    command.to_string()
}

/// A file name, which may have spaces in it, and a last word that is a number, if there is one.
fn counted(rest: &str) -> Option<(&str, u32)> {
    let (path, last) = rest.rsplit_once(char::is_whitespace)?;
    Some((path.trim_end(), last.parse().ok()?))
}

/// The screen that positions are on, as it is shown upright: all of it, and the logical size
/// (`wm size`) Android draws into part of it, if it has one.
#[derive(Clone, Copy, PartialEq)]
struct Shown {
    full: (u32, u32),
    logical: Option<(u32, u32)>,
}

impl Shown {
    /// Reads what follows `MACRO_SIZE` on its line.
    fn parse(sizes: &str) -> Option<Self> {
        let numbers: Vec<u32> = sizes
            .split_whitespace()
            .map(|word| word.parse::<u16>().ok().filter(|n| *n > 0).map(u32::from))
            .collect::<Option<_>>()?;
        match *numbers.as_slice() {
            [width, height] => Some(Self {
                full: (width, height),
                logical: None,
            }),
            [width, height, to_width, to_height] => Some(Self {
                full: (width, height),
                logical: Some((to_width, to_height)),
            }),
            _ => None,
        }
    }

    fn line(self) -> String {
        format!("{MACRO_SIZE} {}", self.sizes())
    }

    /// What `parse` reads.
    fn sizes(self) -> String {
        let mut sizes = format!("{} {}", self.full.0, self.full.1);
        if let Some((width, height)) = self.logical {
            sizes += &format!(" {width} {height}");
        }
        sizes
    }

    /// `command`, recorded on this screen, with its positions moved to where they are on `now`.
    /// The conversion is the key maps' own, fed a map that taps those positions.
    fn convert(self, mut command: Command, now: Self) -> Result<Command, String> {
        let mut points = match &mut command {
            Command::Tap { x, y } | Command::Touch { x, y, .. } => vec![(x, y)],
            Command::Swipe { from, to, .. } => {
                vec![(&mut from.0, &mut from.1), (&mut to.0, &mut to.1)]
            }
            _ => return Ok(command),
        };
        if self == now {
            return Ok(command);
        }
        // A square screen is held neither way.
        let square = |(width, height): (u32, u32)| width == height;
        let landscape = |(width, height): (u32, u32)| width > height;
        if !square(self.full) && !square(now.full) && landscape(self.full) != landscape(now.full) {
            return Err(copy::CTL_MACRO_TURNED.to_owned());
        }
        let pair = |a: u32, b: u32| toml::Value::from(vec![i64::from(a), i64::from(b)]);
        let taps: Vec<toml::Value> = points
            .iter()
            .map(|(x, y)| {
                let mut tap = toml::Table::new();
                tap.insert("at".to_owned(), pair(**x, **y));
                tap.into()
            })
            .collect();
        let mut map = toml::Table::new();
        // A pixel wider is how `fit` is told that a square screen is held landscape.
        let marked = u32::from(square(self.full) && landscape(now.full));
        map.insert("size".to_owned(), pair(self.full.0 + marked, self.full.1));
        map.insert("tap".to_owned(), taps.into());
        crate::keymap::unfit(&mut map, self.full, self.logical);
        crate::keymap::fit(&mut map, now.full, now.logical)
            .map_err(|_| copy::CTL_MACRO_OFF_SCREEN.to_owned())?;
        let taps = map.get("tap").and_then(toml::Value::as_array);
        for (tap, (x, y)) in taps.into_iter().flatten().zip(&mut points) {
            let at = |index| tap.get("at")?.get(index)?.as_integer()?.try_into().ok();
            (**x, **y) = at(0).zip(at(1)).ok_or(copy::CTL_MACRO_OFF_SCREEN)?;
        }
        Ok(command)
    }
}

/// A macro being recorded: the commands so far, as lines of a macro file.
pub struct Recording {
    path: PathBuf,
    lines: Vec<String>,
    /// How many bytes `lines` come to, and whether more was left out for being past `MACRO_MAX_BYTES`.
    bytes: u64,
    full: bool,
    /// When the last command was recorded, to write the pause before the next one.
    last: Option<Instant>,
    /// The screen last noted in `lines`.
    shown: Option<Shown>,
}

/// Reads a macro file into its commands. A macro holds what a recording does: inputs and waits.
/// Each comes with the screen its positions are on, if the file says.
fn read_macro(path: &Path) -> Result<Vec<(Option<Shown>, Command)>, String> {
    let too_large = std::fs::metadata(path).is_ok_and(|file| file.len() > MACRO_MAX_BYTES);
    if too_large {
        return Err(copy::CTL_MACRO_TOO_LARGE.to_owned());
    }
    let text = std::fs::read_to_string(path).map_err(|err| copy::file(path, &err))?;
    let mut commands = Vec::new();
    let mut shown = None;
    for (number, line) in (1..).zip(text.lines()) {
        let comment = line.trim_start().strip_prefix(MACRO_COMMENT);
        let words = comment.map(|rest| rest.trim_start_matches([MACRO_COMMENT, ' ', '\t']));
        if words.is_some_and(|words| words.starts_with(MACRO_SIZE_WORD)) {
            let sizes = line.trim_start().strip_prefix(MACRO_SIZE);
            let read = sizes.and_then(Shown::parse);
            shown = Some(read.ok_or_else(|| copy::ctl_bad_macro_size(path, number))?);
            continue;
        }
        let line = line.split(MACRO_COMMENT).next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let command =
            parse(line).filter(|command| command.is_input() || matches!(command, Command::Wait(_)));
        let command = command.ok_or_else(|| copy::ctl_bad_macro_line(path, number))?;
        commands.push((shown, command));
    }
    Ok(commands)
}

fn send(device: &InputHandle, events: &[InputEvent]) -> Result<(), String> {
    if device.send(events) {
        Ok(())
    } else {
        Err(copy::CTL_GUEST_BEHIND.to_owned())
    }
}

/// A point `step` of `steps` of the way along a line.
pub(crate) fn along(from: (u32, u32), to: (u32, u32), step: u32, steps: u32) -> (u32, u32) {
    let lerp = |a: u32, b: u32| {
        let moved = (i64::from(b) - i64::from(a)) * i64::from(step) / i64::from(steps);
        (i64::from(a) + moved) as u32
    };
    (lerp(from.0, to.0), lerp(from.1, to.1))
}

/// Other instances that get this one's input too: one thread each, which keeps a connection to
/// that instance's control socket and sends it every command it is handed. Beside each thread's
/// queue is how many commands wait in it.
#[derive(Default)]
pub struct Followers(Vec<(mpsc::Sender<String>, Arc<AtomicUsize>)>);

impl Followers {
    pub fn start(targets: &[PathBuf]) -> std::io::Result<Self> {
        let mut senders = Vec::new();
        for target in targets {
            let (sender, lines) = mpsc::channel::<String>();
            let waiting = Arc::new(AtomicUsize::new(0));
            let (target, taken) = (target.clone(), Arc::clone(&waiting));
            thread::Builder::new()
                .name(copy::SYNC_THREAD.into())
                .spawn(move || follow(&target, &lines, &taken))?;
            senders.push((sender, waiting));
        }
        Ok(Self(senders))
    }

    /// Hands a command to every follower. It does not wait for them: a follower that is behind
    /// misses the command, unless it lets go of something: missed, that would stay held there.
    ///
    /// `shown` is the screen its positions are on, as a follower's may have another shape.
    fn send(&self, command: &Command, shown: Option<Shown>) {
        let on = shown.map_or(String::new(), |shown| {
            format!("{SYNC_SCREEN}{}", shown.sizes())
        });
        for (sender, waiting) in &self.0 {
            if waiting.load(Ordering::SeqCst) >= SYNC_QUEUE && !command.is_release() {
                continue;
            }
            waiting.fetch_add(1, Ordering::SeqCst);
            let _ = sender.send(format!("{SYNC_PREFIX}{command}{on}"));
        }
    }
}

/// Sends each line to the instance on `target`, connecting when needed. A follower that is not
/// running misses what happens until it is; that is reported once per connection attempt.
fn follow(target: &Path, lines: &mpsc::Receiver<String>, waiting: &AtomicUsize) {
    let mut connection: Option<(BufReader<UnixStream>, UnixStream)> = None;
    let mut reported = false;
    for line in lines {
        waiting.fetch_sub(1, Ordering::SeqCst);
        if connection.is_none() {
            let opened = UnixStream::connect(target).and_then(|stream| {
                stream.set_read_timeout(Some(SYNC_IO_TIMEOUT))?;
                stream.set_write_timeout(Some(SYNC_IO_TIMEOUT))?;
                Ok((BufReader::new(stream.try_clone()?), stream))
            });
            // Reported once until it connects again, not for every line it misses.
            connection = opened
                .inspect_err(|err| {
                    if !std::mem::replace(&mut reported, true) {
                        log::warn!("{}", copy::sync_failed(target, err));
                    }
                })
                .ok();
            reported &= connection.is_none();
        }
        let Some((reader, writer)) = connection.as_mut() else {
            continue;
        };
        let mut reply = String::new();
        let answered = writeln!(writer, "{line}").and_then(|()| reader.read_line(&mut reply));
        match answered {
            Ok(read) if read > 0 => {
                if reply.trim_end() != copy::CTL_OK {
                    log::debug!("{}", copy::sync_failed(target, &reply.trim_end()));
                }
            }
            _ => connection = None,
        }
    }
}

/// Something only the window can do, and where to say how it went.
#[derive(Clone, Debug)]
pub enum WindowRequest {
    /// The guest was paused or resumed.
    PauseChanged,
    /// A host gamepad's control moved while the key map reads the gamepads.
    Pad(&'static str, f64),
    Shot(PathBuf, mpsc::Sender<Result<(), String>>),
    Click {
        x: f64,
        y: f64,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Move {
        x: f64,
        y: f64,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Key {
        code: u16,
        down: bool,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Scroll {
        x: f64,
        y: f64,
        lines: f64,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Resize {
        width: f64,
        height: f64,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Fullscreen {
        reply: mpsc::Sender<Result<(), String>>,
    },
    Quit {
        reply: mpsc::Sender<Result<(), String>>,
    },
}

/// Hands a request to the window's thread.
pub type WindowLink = Box<dyn Fn(WindowRequest) + Send + Sync>;

/// The parts of a running machine that commands act on.
#[derive(Default)]
pub struct Controller {
    /// The touchscreen, and which fingers are on it.
    pub touch: Option<(InputHandle, Mutex<Touch>)>,
    pub keyboard: Option<InputHandle>,
    pub gamepads: Option<[InputHandle; MAX_GAMEPADS]>,
    /// How many of `gamepads` the guest has; set when the machine is built.
    pub pads_attached: AtomicUsize,
    /// Whether the window's key map is reading the host's gamepads in Android's place.
    pub pads_mapped: AtomicBool,
    pub screen: Option<Arc<Screen>>,
    /// Makes videos of `screen` with the guest's sound.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub recorder: Option<Arc<crate::record::Recorder>>,
    pub location: Option<Arc<Location>>,
    pub motion: Option<Arc<Motion>>,
    pub power: Arc<PowerSwitch>,
    /// The loopback port the guest's `adb` is reached on; 0 while there is none.
    pub adb_port: Arc<AtomicU16>,
    /// The macro being recorded, if one is.
    pub recording: Mutex<Option<Recording>>,
    /// Set to stop the macro that is playing.
    pub cancel: AtomicBool,
    /// How many `run`s are playing now, one inside another included.
    pub playing: AtomicUsize,
    /// Instances that get this one's input as well.
    pub followers: Followers,
    /// Held for the length of a tap or swipe, so that two of them do not share the gesture finger.
    pub gesture: Mutex<()>,
    /// Set once a shutdown has begun; held while pausing, so that the two do not cross.
    pub(crate) closing: Mutex<bool>,
    /// The boot (plus one) in which Android has said that it started: not asked again.
    pub(crate) booted: AtomicU64,
    /// Whether a thread is already waiting to set Android's clock.
    pub(crate) clock_due: Arc<AtomicBool>,
    /// The file that is there while paused, for the launcher to see.
    pub(crate) marker: OnceLock<PathBuf>,
    /// Where requests for the window go, while there is one.
    pub window: Mutex<Option<WindowLink>>,
    /// Whether the window is minimized or behind everything: macOS then stops waking its loop
    /// for proxy events, so a request would wait the whole timeout for nothing.
    pub occluded: AtomicBool,
}

impl Controller {
    /// Which way up the screen is shown, in quarter turns (see `orientation`).
    pub fn turns(&self) -> u8 {
        self.screen.as_ref().map_or(0, |screen| screen.turns())
    }

    /// The screen that positions given now are on.
    fn shown(&self) -> Option<Shown> {
        let (_, touch) = self.touch.as_ref()?;
        let panel = touch.lock().unwrap_or_else(PoisonError::into_inner).size();
        let turns = self.turns();
        let logical = self.screen.as_ref().and_then(|screen| screen.logical());
        Some(Shown {
            full: crate::orientation::upright_size(panel, turns),
            logical: logical.map(|natural| crate::orientation::upright_size(natural, turns)),
        })
    }

    /// Puts `finger` down, or moves it, at `(x, y)` of the screen as it is shown upright.
    fn place(&self, finger: u32, x: u32, y: u32) -> Result<(), String> {
        let turns = self.turns();
        self.touch(|touch| {
            let (x, y) = crate::orientation::to_panel(x, y, touch.size(), turns)?;
            touch.place(finger, x, y)
        })
    }

    fn touch(
        &self,
        change: impl FnOnce(&mut Touch) -> Option<Vec<InputEvent>>,
    ) -> Result<(), String> {
        let (device, state) = self.touch.as_ref().ok_or(copy::CTL_NO_TOUCHSCREEN)?;
        // The lock also covers the send, so that reports reach the guest in the order they were made.
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        let events = change(&mut state).ok_or(copy::CTL_BAD_TOUCH)?;
        send(device, &events)
    }

    fn key(&self, code: u16, down: bool) -> Result<(), String> {
        let keyboard = self.keyboard.as_ref().ok_or(copy::CTL_NO_KEYBOARD)?;
        if !input::is_key(code) {
            return Err(copy::CTL_BAD_KEY.to_owned());
        }
        send(keyboard, &input::key(code, down))
    }

    /// Writes everything the guest still holds to its disks, if Android is up.
    fn sync_guest(&self) {
        let port = self.adb_port.load(Ordering::SeqCst);
        if port != 0
            && let Err(err) =
                crate::adb::output_within(port, SYNC_COMMAND, crate::config::SHUTDOWN_SYNC)
        {
            log::warn!("{}", copy::setup_failed(&err));
        }
    }

    /// Gives a host gamepad's event to the window's key map, if it is reading them.
    pub(crate) fn pad_to_map(&self, control: &'static str, value: f64) -> bool {
        if !self.pads_mapped.load(Ordering::SeqCst) {
            return false;
        }
        let window = lock(&self.window);
        let Some(send) = window.as_ref() else {
            return false;
        };
        send(WindowRequest::Pad(control, value));
        true
    }

    /// Has the window, if there is one, show whether the guest is paused.
    fn window_told(&self) {
        if let Some(window) = lock(&self.window).as_ref() {
            window(WindowRequest::PauseChanged);
        }
    }

    /// Whether Android in this boot has said that it started. Not to be asked while paused.
    pub(crate) fn has_booted(&self, port: u16) -> bool {
        let boot = self.power.boot() + 1;
        if self.booted.load(Ordering::SeqCst) == boot {
            return true;
        }
        let booted = crate::adb::output_within(port, BOOTED_QUERY, PAUSE_BOOTED_ASK)
            .is_ok_and(|said| said.trim() == BOOTED_ANSWER);
        if booted {
            self.booted.store(boot, Ordering::SeqCst);
        }
        booted
    }

    /// Freezes the guest where it is, until `resume`.
    pub fn pause(&self) -> Result<(), String> {
        let closing = lock(&self.closing);
        if *closing {
            return Err(copy::PAUSE_SHUTTING_DOWN.to_owned());
        }
        if PAUSE.paused() {
            return Ok(());
        }
        // A guest that is starting up has host-side time limits running, which would misfire.
        let port = self.adb_port.load(Ordering::SeqCst);
        if port != 0 && !self.has_booted(port) {
            return Err(copy::PAUSE_BOOTING.to_owned());
        }
        if PAUSE.pause(hv::ticks) {
            if let Some(marker) = self.marker.get()
                && let Err(err) = std::fs::write(marker, [])
            {
                log::warn!("{}", copy::file(marker, &err));
            }
            self.window_told();
            Ok(())
        } else {
            Err(copy::PAUSE_FAILED.to_owned())
        }
    }

    /// Lets a paused guest go on, and puts its clock right. True if it was paused.
    pub fn resume(&self) -> bool {
        let was = PAUSE.resume(hv::ticks);
        // Even if not paused: a pause that ended while it was being marked leaves its marker.
        if let Some(marker) = self.marker.get() {
            let _ = std::fs::remove_file(marker);
        }
        if was {
            self.window_told();
            let port = self.adb_port.load(Ordering::SeqCst);
            if port != 0 {
                set_clock(port, &self.clock_due);
            }
        }
        was
    }

    /// Shuts Android down the way its power menu does, so everything is written to disk, then
    /// switches the machine off. If Android cannot be asked, or has not finished within
    /// `SHUTDOWN_TIMEOUT`, the power is cut anyway. Blocks until then.
    pub fn shut_down(&self) {
        {
            // Android can only shut down while it runs, and no pause may follow.
            let mut closing = lock(&self.closing);
            *closing = true;
            self.resume();
        }
        let boot = self.power.boot();
        let port = self.adb_port.load(Ordering::SeqCst);
        // Written out first, so that nothing is lost if Android then takes too long to stop.
        self.sync_guest();
        let asked = port != 0
            && crate::adb::output_within(port, SHUTDOWN_COMMAND, crate::config::SHUTDOWN_ASK)
                .is_ok();
        if asked {
            self.power.wait_for(boot, crate::config::SHUTDOWN_TIMEOUT);
        }
        // Off for good, also if Android restarted instead.
        self.power.off();
    }

    /// Asks the window to do something, and waits for it to say how it went.
    fn ask_window(
        &self,
        request: impl FnOnce(mpsc::Sender<Result<(), String>>) -> WindowRequest,
    ) -> Result<(), String> {
        // A hidden window's event loop sleeps through proxy events until the app is next
        // active, so say so now instead of making the caller sit out the timeout.
        if self.occluded.load(Ordering::SeqCst) {
            return Err(copy::CTL_WINDOW_OCCLUDED.to_owned());
        }
        let (reply, answer) = mpsc::channel();
        {
            let window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
            let send = window.as_ref().ok_or(copy::CTL_NO_WINDOW)?;
            send(request(reply));
        }
        answer
            .recv_timeout(crate::config::WINDOW_REQUEST_TIMEOUT)
            .map_err(|_| copy::CTL_WINDOW_SILENT.to_owned())?
    }

    /// Quits as the system's own Quit does. On a Mac that is the application's `terminate:`,
    /// which Cmd+Q and the Dock call too. It is queued for the main thread from here, not asked
    /// of the window: a quit must work while the window is hidden, as Cmd+Q does.
    fn quit(&self) -> Result<(), String> {
        let window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        if window.is_none() {
            return Err(copy::CTL_NO_WINDOW.to_owned());
        }
        drop(window);
        #[cfg(target_os = "macos")]
        {
            use objc2::runtime::AnyObject;
            use objc2::{class, msg_send, sel};
            // SAFETY: `+[NSApplication sharedApplication]` is the running application (there
            // is a window), and `performSelectorOnMainThread:withObject:waitUntilDone:` may be
            // sent from any thread; `terminate:` with a nil sender is what the Quit menu sends.
            unsafe {
                let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                let nobody: *mut AnyObject = std::ptr::null_mut();
                let _: () = msg_send![
                    app,
                    performSelectorOnMainThread: sel!(terminate:),
                    withObject: nobody,
                    waitUntilDone: false
                ];
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        self.ask_window(|reply| WindowRequest::Quit { reply })
    }

    /// For each guest gamepad the machine has, whether it is there for the guest now.
    pub fn pads_present(&self) -> Vec<bool> {
        let attached = self.pads_attached.load(Ordering::SeqCst);
        let pads = self.gamepads.iter().flatten().take(attached);
        pads.map(InputHandle::is_present).collect()
    }

    /// Runs `command` in the guest's shell and gives back what it printed.
    pub fn shell(&self, command: &str) -> Result<String, String> {
        if PAUSE.paused() {
            return Err(copy::CTL_PAUSED.to_owned());
        }
        let port = self.adb_port.load(Ordering::SeqCst);
        if port == 0 {
            return Err(copy::CTL_NO_ADB.to_owned());
        }
        crate::adb::output(port, command).map_err(|err| copy::ctl_shell_failed(&err))
    }

    /// Saves the display to `path` with `save`: the whole panel, or only the picture on it.
    pub fn screenshot(
        &self,
        path: &Path,
        save: fn(&Screen, &Path) -> std::io::Result<bool>,
    ) -> Result<(), String> {
        let screen = self.screen.as_ref().ok_or(copy::CTL_NO_DISPLAY)?;
        match save(screen, path) {
            Ok(true) => Ok(()),
            Ok(false) => Err(copy::CTL_NO_FRAME_YET.to_owned()),
            Err(err) => Err(copy::file(path, &err)),
        }
    }

    /// As `shell`, with `script` read by the shell from its input, so that no log of the guest's
    /// holds it: `adbd` logs the command line of what it is asked to run.
    pub fn shell_script(&self, script: &str) -> Result<String, String> {
        if PAUSE.paused() {
            return Err(copy::CTL_PAUSED.to_owned());
        }
        let port = self.adb_port.load(Ordering::SeqCst);
        if port == 0 {
            return Err(copy::CTL_NO_ADB.to_owned());
        }
        // Read whole before it runs, with no input of its own: `input` would take the rest.
        let script = format!("{{ {script}\n}} </dev/null; exit\n");
        let input = crate::adb::Input {
            length: script.len() as u64,
            reader: &mut script.as_bytes(),
        };
        let mut printed = Vec::new();
        crate::adb::exec(port, SCRIPT_FROM_INPUT, Some(input), &mut printed)
            .map_err(|err| copy::ctl_shell_failed(&err))?;
        Ok(String::from_utf8_lossy(&printed).into_owned())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn video(&self, path: Option<&Path>) -> Result<(), String> {
        let recorder = self.recorder.as_ref().ok_or(copy::RECORD_NO_SCREEN)?;
        match path {
            Some(path) => recorder.record(path),
            None => recorder.stop(),
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn replay(&self, on: bool) -> Result<(), String> {
        let recorder = self.recorder.as_ref().ok_or(copy::RECORD_NO_SCREEN)?;
        recorder.set_replay(on)
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn clip(&self, path: &Path) -> Result<(), String> {
        let recorder = self.recorder.as_ref().ok_or(copy::RECORD_NO_SCREEN)?;
        recorder.save_clip(path)
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    fn video(&self, _path: Option<&Path>) -> Result<(), String> {
        Err(copy::RECORD_MAC_ONLY.to_owned())
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    fn replay(&self, _on: bool) -> Result<(), String> {
        Err(copy::RECORD_MAC_ONLY.to_owned())
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    fn clip(&self, _path: &Path) -> Result<(), String> {
        Err(copy::RECORD_MAC_ONLY.to_owned())
    }

    /// Records the guest's screen for `duration`, then copies the recording to `path`.
    fn screenrecord(&self, path: &Path, duration: Duration) -> Result<(), String> {
        if duration.is_zero() || duration > SCREENRECORD_MAX {
            return Err(copy::ctl_record_too_long(SCREENRECORD_MAX));
        }
        let _one_at_a_time = SCREENRECORDING
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let port = self.adb_port.load(Ordering::SeqCst);
        let guest_file = crate::adb::quote(GUEST_RECORDING);
        let record = format!(
            "screenrecord --time-limit {} {guest_file}",
            duration.as_secs()
        );
        let failed = |err: std::io::Error| copy::file(path, &err);
        let said = crate::adb::output(port, &record).map_err(failed)?;
        // Copied beside the target and moved over it once it is whole, so that a failure leaves
        // what was there.
        let partial = crate::instance::partial(path);
        let mut file = std::fs::File::create(&partial).map_err(|err| copy::file(path, &err))?;
        let copied = crate::adb::exec(port, &format!("cat {guest_file}"), None, &mut file);
        let _ = crate::adb::output(port, &format!("rm -f {guest_file}"));
        let saved = copied.map_err(failed).and_then(|()| {
            // screenrecord says nothing when it works; an empty file means it did not.
            match file.metadata() {
                Ok(meta) if meta.len() == 0 => Err(copy::ctl_record_failed(said.trim())),
                Ok(_) => std::fs::rename(&partial, path).map_err(|err| copy::file(path, &err)),
                Err(err) => Err(copy::file(path, &err)),
            }
        });
        if saved.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        saved
    }

    /// Carries out one command. Gestures, waits and macros take as long as they last.
    pub fn execute(&self, command: &Command) -> Result<(), String> {
        self.run(command, true)
    }

    /// As `execute`; `forward` says whether input goes on to the followers.
    fn run(&self, command: &Command, forward: bool) -> Result<(), String> {
        // The pause before a command runs from when the one before it finished (a swipe takes
        // its time, and playing it back takes that time again) to when this one starts.
        let started = Instant::now();
        // Read before the command, which may be what turns or reshapes the screen.
        let positional = matches!(
            command,
            Command::Tap { .. } | Command::Swipe { .. } | Command::Touch { .. }
        );
        let shown = self.shown().filter(|_| positional);
        self.perform(command)?;
        if forward && command.is_input() {
            self.followers.send(command, shown);
        }
        let mut recording = self
            .recording
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(recording) = recording.as_mut().filter(|_| command.is_input()) {
            if recording.full {
                return Ok(());
            }
            let mut added = Vec::with_capacity(2);
            if let Some(last) = recording.last {
                added.push(Command::Wait(started.saturating_duration_since(last)).to_string());
            }
            recording.last = Some(Instant::now());
            let noted = shown.filter(|shown| recording.shown != Some(*shown));
            added.extend(noted.map(Shown::line));
            added.push(command.to_string());
            let bytes: u64 = added.iter().map(|line| line.len() as u64 + 1).sum();
            if recording.bytes + bytes > MACRO_MAX_BYTES {
                // Past what a macro may be: this command and the rest are left out.
                recording.full = true;
            } else {
                recording.bytes += bytes;
                recording.lines.extend(added);
                recording.shown = noted.or(recording.shown);
            }
        }
        Ok(())
    }

    /// Waits, in short steps so that a cancelled macro stops soon, by the clock `now`.
    fn wait(&self, duration: Duration, now: impl Fn() -> Instant) -> Result<(), String> {
        let until = now() + duration;
        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(copy::CTL_MACRO_CANCELLED.to_owned());
            }
            let left = until.saturating_duration_since(now());
            if left.is_zero() {
                return Ok(());
            }
            thread::sleep(left.min(MACRO_CANCEL_POLL));
        }
    }

    fn perform(&self, command: &Command) -> Result<(), String> {
        if PAUSE.paused() && !command.works_paused() {
            return Err(copy::CTL_PAUSED.to_owned());
        }
        match *command {
            Command::Pause => self.pause(),
            Command::Resume => {
                self.resume();
                Ok(())
            }
            Command::Touch { finger, x, y } => self.place(finger, x, y),
            Command::Lift { finger } => self.touch(|touch| touch.lift(finger)),
            Command::Tap { x, y } => {
                let _gesture = self.gesture.lock().unwrap_or_else(PoisonError::into_inner);
                self.place(GESTURE_FINGER, x, y)?;
                thread::sleep(TAP_HOLD);
                self.touch(|touch| touch.lift(GESTURE_FINGER))
            }
            Command::Swipe { from, to, duration } => {
                let _gesture = self.gesture.lock().unwrap_or_else(PoisonError::into_inner);
                let steps =
                    (duration.as_millis() / SWIPE_STEP.as_millis()).clamp(1, u128::from(u32::MAX));
                let steps = steps as u32;
                self.place(GESTURE_FINGER, from.0, from.1)?;
                let moved = (1..=steps).try_for_each(|step| {
                    thread::sleep(SWIPE_STEP);
                    let (x, y) = along(from, to, step, steps);
                    self.place(GESTURE_FINGER, x, y)
                });
                // The finger comes up even if the swipe left the screen part of the way.
                self.touch(|touch| touch.lift(GESTURE_FINGER)).and(moved)
            }
            Command::Key {
                code,
                down: Some(down),
            } => self.key(code, down),
            Command::Key { code, down: None } => {
                self.key(code, true)?;
                thread::sleep(TAP_HOLD);
                self.key(code, false)
            }
            Command::Pad {
                pad,
                control,
                value,
            } => {
                let pads = self.gamepads.as_ref().ok_or(copy::CTL_NO_GAMEPAD)?;
                // The first pad takes commands before the machine is built, as it always has.
                let attached = self.pads_attached.load(Ordering::SeqCst);
                // A spare with no host pad is not there.
                let absent = attached > 0 && !pads[pad].is_present();
                if (pad > 0 && pad >= attached) || absent {
                    let there = self.pads_present().into_iter().filter(|there| *there);
                    return Err(copy::ctl_no_such_gamepad(pad + 1, there.count()));
                }
                send(&pads[pad], &input::pad_event(control, value))
            }
            Command::Shell(ref command) => self.shell(command).map(drop),
            Command::WindowShot(ref path) => {
                self.ask_window(|reply| WindowRequest::Shot(path.clone(), reply))
            }
            Command::WindowClick { x, y } => {
                self.ask_window(|reply| WindowRequest::Click { x, y, reply })
            }
            Command::WindowMove { x, y } => {
                self.ask_window(|reply| WindowRequest::Move { x, y, reply })
            }
            Command::WindowKey { code, down } => {
                self.ask_window(|reply| WindowRequest::Key { code, down, reply })
            }
            Command::WindowScroll { x, y, lines } => {
                self.ask_window(|reply| WindowRequest::Scroll { x, y, lines, reply })
            }
            Command::WindowResize { width, height } => {
                self.ask_window(|reply| WindowRequest::Resize {
                    width,
                    height,
                    reply,
                })
            }
            Command::WindowQuit => self.quit(),
            Command::WindowFullscreen => {
                self.ask_window(|reply| WindowRequest::Fullscreen { reply })
            }
            Command::Install(ref path) => {
                let port = self.adb_port.load(Ordering::SeqCst);
                crate::install::install(port, path).map_err(|err| copy::install_failed(path, &err))
            }
            Command::Add(ref paths) => self
                .add_files(paths.iter().cloned())
                .map(|said| eprintln!("{said}")),
            Command::Push { ref path, ref to } => {
                let port = self.adb_port.load(Ordering::SeqCst);
                std::fs::File::open(path)
                    .and_then(|mut file| {
                        let size = file.metadata()?.len();
                        crate::install::push(port, to, size, &mut file)
                    })
                    .map_err(|err| copy::push_failed(path, &err))
            }
            Command::Screenrecord { ref path, duration } => self.screenrecord(path, duration),
            Command::Video(ref path) => self.video(path.as_deref()),
            Command::Replay(on) => self.replay(on),
            Command::Clip(ref path) => self.clip(path),
            // The whole panel, so that a pixel of it is where `tap` touches.
            Command::Screenshot(ref path) => self.screenshot(path, Screen::save),
            Command::Location {
                latitude,
                longitude,
                altitude,
            } => {
                let location = self.location.as_ref().ok_or(copy::CTL_NO_LOCATION)?;
                let fix = Fix::new(latitude, longitude, altitude).ok_or(copy::CTL_BAD_LOCATION)?;
                location.set(fix);
                Ok(())
            }
            Command::Walk(heading) => {
                let location = self.location.as_ref().ok_or(copy::CTL_NO_LOCATION)?;
                if heading.is_some_and(|(_, speed)| !(0.0..=MAX_KMH).contains(&speed)) {
                    return Err(copy::ctl_bad_speed(MAX_KMH));
                }
                location.walk(heading)
            }
            Command::Route {
                ref path,
                km_per_hour,
            } => {
                let location = self.location.as_ref().ok_or(copy::CTL_NO_LOCATION)?;
                if !(0.0..=MAX_KMH).contains(&km_per_hour) || km_per_hour == 0.0 {
                    return Err(copy::ctl_bad_speed(MAX_KMH));
                }
                location.follow(path, km_per_hour)
            }
            Command::Rotate(degrees) => {
                let motion = self.motion.as_ref().ok_or(copy::CTL_NO_SENSORS)?;
                if !degrees.iter().all(|angle| angle.is_finite()) {
                    return Err(copy::CTL_USAGE.to_owned());
                }
                motion.rotate_to(degrees);
                Ok(())
            }
            Command::Shake => {
                let motion = self.motion.as_ref().ok_or(copy::CTL_NO_SENSORS)?;
                motion.shake();
                Ok(())
            }
            Command::Stop => {
                self.power.off();
                Ok(())
            }
            Command::Shutdown => {
                self.shut_down();
                Ok(())
            }
            Command::Wait(duration) => {
                // A `cancel` sent while nothing played is not left to stop this wait.
                if self.playing.load(Ordering::SeqCst) == 0 {
                    self.cancel.store(false, Ordering::SeqCst);
                }
                self.wait(duration, Instant::now)
            }
            Command::Run { ref path, times } => {
                let commands = read_macro(path)?;
                self.cancel.store(false, Ordering::SeqCst);
                self.playing.fetch_add(1, Ordering::SeqCst);
                // What the macro holds down now, as the commands that let go of it.
                let mut held: Vec<Command> = Vec::new();
                let played = (0..times).try_for_each(|_| {
                    commands.iter().try_for_each(|(made, command)| {
                        // A macro holds still with the guest, and so do its waits.
                        PAUSE.wait();
                        if let Command::Wait(duration) = *command {
                            return self.wait(duration, || PAUSE.now());
                        }
                        if self.cancel.load(Ordering::SeqCst) {
                            return Err(copy::CTL_MACRO_CANCELLED.to_owned());
                        }
                        // To the screen as it is when the command starts.
                        let command = match (made, self.shown()) {
                            (Some(made), Some(now)) => made.convert(command.clone(), now)?,
                            _ => command.clone(),
                        };
                        let mut done = self.execute(&command);
                        // Paused just then: done once the guest goes on, unless cancelled.
                        while done.as_ref().is_err_and(|why| why == copy::CTL_PAUSED)
                            && !self.cancel.load(Ordering::SeqCst)
                        {
                            PAUSE.wait();
                            done = self.execute(&command);
                        }
                        // Let go already, by the player or before the recording began: as wanted.
                        if matches!(command, Command::Lift { .. })
                            && done.as_ref().is_err_and(|why| why == copy::CTL_BAD_TOUCH)
                        {
                            done = Ok(());
                        }
                        done?;
                        if let Some(release) = command.release() {
                            held.retain(|other| *other != release);
                            if !command.is_release() {
                                held.push(release);
                            }
                        }
                        Ok(())
                    })
                });
                // Cancelled, failed or recorded without its last release: nothing stays held.
                for release in &held {
                    if let Err(why) = self.execute(release) {
                        log::debug!("{}", copy::window_input_dropped(&why));
                    }
                }
                self.playing.fetch_sub(1, Ordering::SeqCst);
                played
            }
            Command::Record(ref path) => {
                let mut recording = self
                    .recording
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if recording.is_some() {
                    return Err(copy::CTL_ALREADY_RECORDING.to_owned());
                }
                // Opened now, without emptying it, so that a path that cannot be written is reported
                // before the recording; the file is only replaced when the recording ends.
                std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(path)
                    .map_err(|err| copy::file(path, &err))?;
                *recording = Some(Recording {
                    path: path.clone(),
                    lines: vec![copy::MACRO_HEADER.to_owned()],
                    bytes: copy::MACRO_HEADER.len() as u64 + 1,
                    full: false,
                    last: None,
                    shown: None,
                });
                Ok(())
            }
            Command::RecordStop => {
                let mut recording = self
                    .recording
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let done = recording.as_ref().ok_or(copy::CTL_NOT_RECORDING)?;
                let text = done.lines.join("\n") + "\n";
                // Kept until it is on disk: a failed write can be tried again.
                crate::instance::write_atomic(&done.path, text)
                    .map_err(|err| copy::file(&done.path, &err))?;
                let full = done.full;
                *recording = None;
                if full {
                    return Err(copy::CTL_RECORDING_FULL.to_owned());
                }
                Ok(())
            }
            Command::Cancel => {
                self.cancel.store(true, Ordering::SeqCst);
                Ok(())
            }
        }
    }
}

/// Answers the commands arriving on one connection until its other end closes.
pub fn serve(controller: &Controller, mut reader: impl BufRead, mut writer: impl Write) {
    let mut line = String::new();
    loop {
        line.clear();
        // `take` bounds one line; the byte past the cap tells a full line from an over-long one.
        let read = match Read::take(&mut reader, MAX_LINE_BYTES + 1).read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if read as u64 > MAX_LINE_BYTES && !line.ends_with('\n') {
            // The cap filled mid-line: refuse it, then skip what is left of it without holding it.
            skip_line_end(&mut reader);
            let reply = copy::ctl_error(&copy::CTL_LINE_TOO_LONG);
            if writeln!(writer, "{reply}").is_err() {
                break;
            }
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        // A line a follower is sent is carried out here and not forwarded again.
        let synced = line.strip_prefix(SYNC_PREFIX).map(|line| {
            line.split_once(SYNC_SCREEN)
                .map_or((line, None), |(line, sizes)| (line, Shown::parse(sizes)))
        });
        let done = match parse(synced.map_or(line.as_str(), |(line, _)| line)) {
            Some(command) if synced.is_some() => {
                if command.is_input() {
                    let made = synced.and_then(|(_, made)| made);
                    match made.zip(controller.shown()) {
                        Some((made, now)) => made.convert(command, now),
                        None => Ok(command),
                    }
                    .and_then(|command| controller.run(&command, false))
                } else {
                    Err(copy::CTL_BAD_SYNC.to_owned())
                }
            }
            // What the shell printed goes back too, a line at a time, before the answer.
            Some(Command::Shell(command)) => controller.shell(&command).and_then(|printed| {
                printed
                    .lines()
                    .try_for_each(|printed| writeln!(writer, "{SHELL_LINE}{printed}"))
                    .map_err(|err| err.to_string())
            }),
            Some(command) => controller.execute(&command),
            None => Err(copy::CTL_USAGE.to_owned()),
        };
        let reply = match done {
            Ok(()) => copy::CTL_OK.to_owned(),
            Err(why) => copy::ctl_error(&why),
        };
        if writeln!(writer, "{reply}").is_err() {
            break;
        }
    }
}

/// Drops what is left of a line after its cap was reached: whole buffers are skipped until one
/// holds the newline, and only up to and including that newline is consumed. Nothing is kept.
fn skip_line_end(reader: &mut impl BufRead) {
    loop {
        let (skip, stop) = match reader.fill_buf() {
            Ok([]) | Err(_) => return,
            Ok(buf) => match buf.iter().position(|&byte| byte == b'\n') {
                Some(at) => (at + 1, true),
                None => (buf.len(), false),
            },
        };
        reader.consume(skip);
        if stop {
            return;
        }
    }
}

/// Android's clock stood still with the guest. It is set from the host's, on a thread of its own
/// so that the one that resumed (the window's) does not wait for the guest.
fn set_clock(port: u16, due: &Arc<AtomicBool>) {
    // One thread is enough however often the guest is paused again before it has run.
    if due.swap(true, Ordering::SeqCst) {
        return;
    }
    let due = Arc::clone(due);
    let set = move || {
        loop {
            // Paused again already: the time is read when the guest can take it.
            let pauses = PAUSE.count();
            PAUSE.wait();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let command = format!("{CLOCK_COMMAND} {}", now.as_millis());
            if let Err(err) = crate::adb::output_within(port, &command, CLOCK_SET_WAIT) {
                log::warn!("{}", copy::clock_not_set(&err));
            }
            // A pause in between may have held the time back: it is old then, so send it again.
            due.store(false, Ordering::SeqCst);
            if PAUSE.count() == pauses || due.swap(true, Ordering::SeqCst) {
                break;
            }
        }
    };
    if let Err(err) = thread::Builder::new()
        .name(copy::CLOCK_THREAD.into())
        .spawn(set)
    {
        log::warn!("{}", copy::thread(&err));
    }
}

/// Beside the control socket `socket`, there while its machine is paused.
pub fn paused_marker(socket: &Path) -> PathBuf {
    socket.with_extension(PAUSED_EXTENSION)
}

fn bind(path: &Path) -> std::io::Result<UnixListener> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
        Ok(found) if !is_socket(&found) => {
            return Err(std::io::Error::new(
                ErrorKind::AlreadyExists,
                copy::CTL_NOT_A_SOCKET,
            ));
        }
        Ok(_) if UnixStream::connect(path).is_ok() => {
            return Err(std::io::Error::new(
                ErrorKind::AddrInUse,
                copy::CTL_SOCKET_IN_USE,
            ));
        }
        // A socket nobody answers on was left behind by an instance that did not shut down cleanly.
        Ok(_) => std::fs::remove_file(path)?,
    }
    #[cfg(unix)]
    {
        // SAFETY: `umask` only swaps the process's file-creation mask; it touches no memory and cannot fail.
        let previous = unsafe { libc::umask(SOCKET_UMASK) };
        let listener = UnixListener::bind(path);
        // SAFETY: as above; this puts the caller's mask back.
        unsafe { libc::umask(previous) };
        listener
    }
    // Windows has no umask: the socket file takes its folder's access list, and instance folders
    // live in the user's own profile.
    #[cfg(windows)]
    UnixListener::bind(path)
}

#[cfg(unix)]
fn is_socket(found: &std::fs::Metadata) -> bool {
    found.file_type().is_socket()
}

/// Windows marks an AF_UNIX socket file as a reparse point; ordinary files are not.
#[cfg(windows)]
fn is_socket(found: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    found.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// A listening control socket. Dropping it stops listening and removes the socket file.
pub struct Server {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    accepting: Option<JoinHandle<()>>,
}

impl Server {
    pub fn start(path: &Path, controller: Arc<Controller>) -> std::io::Result<Self> {
        let listener = bind(path)?;
        // One left by a run that died.
        let marker = paused_marker(path);
        let _ = std::fs::remove_file(&marker);
        let _ = controller.marker.set(marker);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let accept = move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let connection = stream.and_then(|stream| Ok((stream.try_clone()?, stream)));
                let (reader, writer) = match connection {
                    Ok(pair) => pair,
                    Err(err) => {
                        // Out of descriptors, an aborted connection: not a reason to stop listening.
                        log::warn!("{}", copy::ctl_accept_failed(&err));
                        thread::sleep(CTL_ACCEPT_RETRY);
                        continue;
                    }
                };
                let controller = Arc::clone(&controller);
                let serving = thread::Builder::new()
                    .name(copy::CTL_THREAD.into())
                    .spawn(move || serve(&controller, BufReader::new(reader), writer));
                if let Err(err) = serving {
                    log::warn!("{}", copy::thread(&err));
                }
            }
        };
        let accepting = thread::Builder::new()
            .name(copy::CTL_THREAD.into())
            .spawn(accept)?;
        Ok(Self {
            path: path.to_owned(),
            stop,
            accepting: Some(accepting),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // The accept loop only looks at the flag when a connection arrives, so make one. If that fails
        // the loop cannot be woken, and waiting for it would hang.
        if UnixStream::connect(&self.path).is_ok()
            && let Some(accepting) = self.accepting.take()
        {
            let _ = accepting.join();
        }
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(paused_marker(&self.path));
    }
}

/// Sends one command to a running instance and returns its one-line answer.
/// Sends `command` and gives back the answer line. Lines a `shell` command printed go to `printed`.
pub fn request(socket: &Path, command: &str, printed: &mut impl Write) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(CTL_REPLY_TIMEOUT))?;
    stream.set_write_timeout(Some(CTL_REPLY_TIMEOUT))?;
    writeln!(stream, "{command}")?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut reply = String::new();
        if reader.read_line(&mut reply)? == 0 {
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                copy::CTL_NO_REPLY,
            ));
        }
        match reply.strip_prefix(SHELL_LINE) {
            Some(line) => printed.write_all(line.as_bytes())?,
            None => return Ok(reply.trim_end().to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use devices::virtio::gpu::{Frame, FrameSink};
    use devices::virtio::input::Input;

    use super::*;

    const WIDTH: u32 = 64;
    const HEIGHT: u32 = 48;

    fn controller(screen: Option<Arc<Screen>>) -> Controller {
        let (_touchscreen, touch) = Input::new(input::touchscreen(WIDTH, HEIGHT));
        let (_keyboard, keys) = Input::new(input::keyboard());
        Controller {
            touch: Some((touch, Mutex::new(Touch::new(WIDTH, HEIGHT)))),
            keyboard: Some(keys),
            screen,
            ..Controller::default()
        }
    }

    /// What followers were sent, without the screen each position is on.
    fn commands(followed: &mpsc::Receiver<String>) -> Vec<String> {
        let command = |line: String| line.split(SYNC_SCREEN).next().unwrap().to_owned();
        followed.try_iter().map(command).collect()
    }

    fn replies(controller: &Controller, commands: &str) -> Vec<String> {
        let mut output = Vec::new();
        serve(controller, commands.as_bytes(), &mut output);
        let text = String::from_utf8(output).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    #[test]
    fn a_paused_guest_takes_only_what_leaves_it_alone_or_lets_go() {
        for line in [
            "resume",
            "shutdown",
            "stop",
            "pause",
            "lift 1",
            "rotate 0 0 0",
            "walk stop",
            "video stop",
        ] {
            assert!(parse(line).unwrap().works_paused(), "{line}");
        }
        for line in ["tap 1 1", "shell id", "touch 1 1 1", "shake"] {
            assert!(!parse(line).unwrap().works_paused(), "{line}");
        }
    }

    #[test]
    fn pads_the_guest_does_not_have_are_refused() {
        let mut controller = controller(None);
        controller.gamepads = Some(Default::default());
        controller.pads_attached.store(2, Ordering::SeqCst);
        assert_eq!(
            replies(&controller, "pad a down\npad 2 a down\n"),
            [copy::CTL_OK, copy::CTL_OK]
        );
        assert!(replies(&controller, "pad 3 a down\n")[0].contains("gamepad 3"));
        // A spare that no host pad has taken is not there.
        controller.gamepads.as_ref().unwrap()[0].set_present(false);
        assert!(replies(&controller, "pad a down\n")[0].contains("it has 1"));
    }

    #[test]
    fn window_commands_are_refused_while_the_window_is_hidden() {
        // macOS stops waking a hidden window's loop, so waiting the whole timeout for a
        // request it will only deliver when the app is next active helps nobody.
        let controller = controller(None);
        controller.occluded.store(true, Ordering::SeqCst);
        let answers = replies(&controller, "window-screenshot /tmp/shot.png");
        assert_eq!(answers, vec![copy::ctl_error(&copy::CTL_WINDOW_OCCLUDED)]);
    }

    #[test]
    fn a_command_line_past_the_cap_is_refused_and_the_next_line_still_answers() {
        // A client that streams without newlines must cost the capped buffer and nothing more,
        // and skipping the over-long line must not swallow the one that follows it.
        let controller = controller(None);
        let flood = "x".repeat(MAX_LINE_BYTES as usize + 1);
        let commands = format!("{flood}\ntap 1 2\n");
        assert_eq!(
            replies(&controller, &commands),
            [
                copy::ctl_error(&copy::CTL_LINE_TOO_LONG),
                copy::CTL_OK.to_owned()
            ]
        );
        // A line of exactly the cap is a command like any other.
        let exact = "x".repeat(MAX_LINE_BYTES as usize);
        assert_eq!(
            replies(&controller, &format!("{exact}\n")),
            [copy::ctl_error(&copy::CTL_USAGE)]
        );
    }

    #[test]
    fn relative_file_names_are_made_absolute_for_the_caller() {
        let dir = Path::new("/work");
        assert_eq!(
            with_absolute_paths("screenshot shot one.png", dir),
            format!("screenshot {}", dir.join("shot one.png").display())
        );
        assert_eq!(
            with_absolute_paths("run m.txt 3", dir),
            format!("run {} 3", dir.join("m.txt").display())
        );
        assert_eq!(
            with_absolute_paths("screenshot /tmp/a.png", dir),
            "screenshot /tmp/a.png"
        );
        assert_eq!(with_absolute_paths("shell ls x", dir), "shell ls x");
        assert_eq!(with_absolute_paths("tap 1 2", dir), "tap 1 2");
    }

    #[test]
    fn commands_are_read_word_by_word() {
        assert_eq!(parse("tap 10 20"), Some(Command::Tap { x: 10, y: 20 }));
        // A swipe long enough to hold every touch back for weeks is not a command.
        assert_eq!(parse("swipe 0 0 1 1 4294967295"), None);
        assert!(parse(&format!("swipe 0 0 1 1 {}", SWIPE_MAX.as_millis())).is_some());
        assert_eq!(
            parse("  swipe 1 2 3 4  "),
            Some(Command::Swipe {
                from: (1, 2),
                to: (3, 4),
                duration: DEFAULT_SWIPE
            })
        );
        assert_eq!(
            parse("swipe 1 2 3 4 750"),
            Some(Command::Swipe {
                from: (1, 2),
                to: (3, 4),
                duration: Duration::from_millis(750)
            })
        );
        assert_eq!(
            parse("touch 2 5 6"),
            Some(Command::Touch {
                finger: 2,
                x: 5,
                y: 6
            })
        );
        assert_eq!(parse("lift 2"), Some(Command::Lift { finger: 2 }));
        assert_eq!(
            parse("key 116"),
            Some(Command::Key {
                code: 116,
                down: None
            })
        );
        assert_eq!(
            parse("key 30 down"),
            Some(Command::Key {
                code: 30,
                down: Some(true)
            })
        );
        assert_eq!(
            parse("screenshot /tmp/a file.png"),
            Some(Command::Screenshot("/tmp/a file.png".into()))
        );
        for (line, command) in [
            (
                "video /tmp/a game.mp4",
                Command::Video(Some("/tmp/a game.mp4".into())),
            ),
            ("video stop", Command::Video(None)),
            ("replay on", Command::Replay(true)),
            ("replay off", Command::Replay(false)),
            ("clip /tmp/a.mp4", Command::Clip("/tmp/a.mp4".into())),
        ] {
            assert_eq!(command.to_string(), line);
            assert_eq!(parse(line), Some(command));
        }
    }

    #[test]
    fn malformed_commands_are_refused() {
        for line in [
            "",
            "tap",
            "tap 1",
            "tap 1 2 3",
            "tap -1 2",
            "tap a b",
            "swipe 1 2 3",
            "lift",
            "key",
            "key x",
            "key 30 sideways",
            "key 30 down again",
            "pad a",
            "pad a sideways",
            "pad lx down",
            "pad lx NaN",
            "pad nub 1",
            "screenshot",
            "screenrecord",
            "video",
            "replay",
            "replay maybe",
            "clip",
            "install",
            "reboot",
        ] {
            assert_eq!(parse(line), None, "{line:?}");
        }
    }

    #[test]
    fn a_swipe_ends_exactly_at_its_target() {
        assert_eq!(along((10, 40), (30, 0), 0, 4), (10, 40));
        assert_eq!(along((10, 40), (30, 0), 2, 4), (20, 20));
        assert_eq!(along((10, 40), (30, 0), 4, 4), (30, 0));
    }

    #[test]
    fn each_command_gets_one_answer_line() {
        let controller = controller(None);
        let answers = replies(
            &controller,
            "tap 1 2\n\ntouch 0 5 5\nlift 0\nlift 0\ntap 64 0\nkey 30\nkey 272\nbogus\nscreenshot x.png\n",
        );
        let error = |why: &str| copy::ctl_error(&why);
        assert_eq!(
            answers,
            [
                copy::CTL_OK.to_owned(),
                copy::CTL_OK.to_owned(),
                copy::CTL_OK.to_owned(),
                // That finger is already up, and x=64 is one past the last column.
                error(copy::CTL_BAD_TOUCH),
                error(copy::CTL_BAD_TOUCH),
                copy::CTL_OK.to_owned(),
                // 272 is a mouse button.
                error(copy::CTL_BAD_KEY),
                error(copy::CTL_USAGE),
                error(copy::CTL_NO_DISPLAY),
            ]
        );
    }

    #[test]
    fn location_and_motion_commands_reach_their_services() {
        assert_eq!(
            parse("location 3.139 101.6869"),
            Some(Command::Location {
                latitude: 3.139,
                longitude: 101.6869,
                altitude: 0.0
            })
        );
        assert_eq!(
            parse("rotate -90 0 12.5"),
            Some(Command::Rotate([-90.0, 0.0, 12.5]))
        );
        assert_eq!(parse("shake"), Some(Command::Shake));
        assert_eq!(parse("shutdown"), Some(Command::Shutdown));
        assert_eq!(
            parse("window-click 12.5 40"),
            Some(Command::WindowClick { x: 12.5, y: 40.0 })
        );
        assert_eq!(
            parse("window-screenshot my shot.png"),
            Some(Command::WindowShot("my shot.png".into()))
        );
        assert_eq!(
            parse("shell am force-stop com.example.game"),
            Some(Command::Shell("am force-stop com.example.game".into()))
        );
        assert_eq!(parse("shell"), None);
        assert_eq!(parse("stop"), Some(Command::Stop));
        for line in ["location 1", "location a b", "rotate 1 2", "shake 1"] {
            assert_eq!(parse(line), None, "{line:?}");
        }

        let without = Controller::default();
        let with = Controller {
            location: Some(Arc::default()),
            motion: Some(Arc::default()),
            ..Controller::default()
        };
        let commands =
            "location 3.139 101.6869 60\nlocation 91 0\nrotate 0 0 90\nrotate 0 0 inf\nshake\n";
        let error = |why: &str| copy::ctl_error(&why);
        assert_eq!(
            replies(&with, commands),
            [
                copy::CTL_OK.to_owned(),
                error(copy::CTL_BAD_LOCATION),
                copy::CTL_OK.to_owned(),
                error(copy::CTL_USAGE),
                copy::CTL_OK.to_owned(),
            ]
        );
        assert_eq!(
            replies(&without, "location 1 2\nrotate 0 0 0\nshake\n"),
            [
                error(copy::CTL_NO_LOCATION),
                error(copy::CTL_NO_SENSORS),
                error(copy::CTL_NO_SENSORS)
            ]
        );
    }

    #[test]
    fn every_command_reads_back_from_how_it_is_written() {
        let commands = [
            Command::Tap { x: 1, y: 2 },
            Command::Swipe {
                from: (1, 2),
                to: (3, 4),
                duration: Duration::from_millis(250),
            },
            Command::Touch {
                finger: 3,
                x: 4,
                y: 5,
            },
            Command::Lift { finger: 3 },
            Command::Key {
                code: 30,
                down: None,
            },
            Command::Key {
                code: 30,
                down: Some(false),
            },
            Command::Pad {
                pad: 0,
                control: input::pad_control("ly").unwrap(),
                value: -0.25,
            },
            Command::Screenrecord {
                path: "clip one.mp4".into(),
                duration: Duration::from_secs(30),
            },
            Command::Install("my game.xapk".into()),
            Command::Add(vec!["a photo.jpg".into(), "-b \"q\".txt".into()]),
            Command::Push {
                path: "my tar.tar".into(),
                to: "/data/local/tmp/x.tar".into(),
            },
            Command::Screenshot("a b.png".into()),
            Command::Location {
                latitude: -3.5,
                longitude: 101.25,
                altitude: 60.0,
            },
            Command::Walk(Some((45.0, 5.5))),
            Command::Walk(None),
            Command::Route {
                path: "my walk.gpx".into(),
                km_per_hour: 12.5,
            },
            Command::Rotate([-90.0, 0.0, 12.5]),
            Command::Shake,
            Command::Shell("dumpsys window | grep -i rotation".into()),
            Command::Stop,
            Command::Shutdown,
            Command::WindowShot("w.png".into()),
            Command::WindowClick { x: 1.5, y: 2.0 },
            Command::WindowMove { x: 1.5, y: 2.0 },
            Command::WindowKey {
                code: input::key_or_button_code("KeyW").unwrap(),
                down: true,
            },
            Command::WindowKey {
                code: input::key_or_button_code("MouseLeft").unwrap(),
                down: false,
            },
            Command::WindowFullscreen,
            Command::WindowQuit,
            Command::WindowResize {
                width: 800.0,
                height: 450.5,
            },
            Command::WindowScroll {
                x: 1.0,
                y: 2.0,
                lines: -3.0,
            },
            Command::Wait(Duration::from_millis(1500)),
            Command::Run {
                path: "my macro.txt".into(),
                times: 3,
            },
            Command::Record("out.txt".into()),
            Command::RecordStop,
            Command::Cancel,
        ];
        for command in commands {
            assert_eq!(parse(&command.to_string()), Some(command));
        }
        let a = input::pad_control("a").unwrap();
        assert_eq!(
            parse("pad a down"),
            Some(Command::Pad {
                pad: 0,
                control: a,
                value: 1.0
            })
        );
        assert_eq!(
            parse("pad a up"),
            Some(Command::Pad {
                pad: 0,
                control: a,
                value: 0.0
            })
        );
        let second = Command::Pad {
            pad: 1,
            control: a,
            value: 0.0,
        };
        assert_eq!(second.to_string(), "pad 2 a 0");
        assert_eq!(parse("pad 2 a up"), Some(second));
        assert_eq!(parse("pad 1 a up"), parse("pad a up"));
        for bad in ["pad 0 a up", "pad 5 a up", "pad 2 a"] {
            assert_eq!(parse(bad), None);
        }
        assert_eq!(
            parse("run farm.txt"),
            Some(Command::Run {
                path: "farm.txt".into(),
                times: 1
            })
        );
    }

    #[test]
    fn a_recording_plays_back_as_the_same_inputs_with_their_pauses() {
        let controller = controller(None);
        let dir = std::env::temp_dir();
        let path = dir.join(format!("proteus-macro-test-{}.txt", std::process::id()));
        let record = format!("record {}\n", path.display());
        let ok = copy::CTL_OK.to_owned();
        let error = |why: &str| copy::ctl_error(&why);
        assert_eq!(
            replies(&controller, "record-stop\n"),
            [error(copy::CTL_NOT_RECORDING)]
        );
        assert_eq!(replies(&controller, &record), std::slice::from_ref(&ok));
        assert_eq!(
            replies(&controller, &record),
            [error(copy::CTL_ALREADY_RECORDING)]
        );
        // The screenshot is not an input and is left out; the failed touch is too.
        let played =
            "touch 0 5 5\nwait 30\nlift 0\nscreenshot x.png\ntouch 0 99 99\nkey 30\nrecord-stop\n";
        let answers = replies(&controller, played);
        assert_eq!(answers[0], ok);
        assert_eq!(answers[4], error(copy::CTL_BAD_TOUCH));
        assert_eq!(answers[6], ok);

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], copy::MACRO_HEADER);
        assert_eq!(lines[1], "# proteus-size: 64 48");
        assert_eq!(lines[2], "touch 0 5 5");
        let pause: u64 = lines[3].strip_prefix("wait ").unwrap().parse().unwrap();
        assert!((30..1000).contains(&pause), "{pause}");
        assert_eq!(lines[4], "lift 0");
        assert!(lines[5].starts_with("wait "));
        assert_eq!(lines[6], "key 30");
        assert_eq!(lines.len(), 7);

        // Played twice, it runs clean; and what it contains reads back as commands.
        let run = format!("run {} 2\n", path.display());
        assert_eq!(replies(&controller, &run), [ok]);
        assert_eq!(read_macro(&path).unwrap().len(), 5);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_recorded_pause_leaves_out_the_time_the_command_before_it_took() {
        let controller = controller(None);
        let path =
            std::env::temp_dir().join(format!("proteus-macro-pause-{}.txt", std::process::id()));
        let swipe_ms = 300;
        let played = format!(
            "record {}\nswipe 0 0 5 5 {swipe_ms}\nkey 30\nrecord-stop\n",
            path.display()
        );
        assert!(
            replies(&controller, &played)
                .iter()
                .all(|answer| answer == copy::CTL_OK)
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let pause = text.lines().nth(3).unwrap().strip_prefix("wait ").unwrap();
        // Played back, the swipe takes its time again before this pause starts.
        assert!(pause.parse::<u64>().unwrap() < swipe_ms, "{pause}");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_recording_that_could_not_be_saved_is_kept_for_another_try() {
        let controller = controller(None);
        let dir = std::env::temp_dir().join(format!("proteus-macro-kept-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("macro.txt");
        let ok = [copy::CTL_OK.to_owned()];
        replies(&controller, &format!("record {}\nkey 30\n", path.display()));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_ne!(replies(&controller, "record-stop\n"), ok);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(replies(&controller, "record-stop\n"), ok);
        assert!(std::fs::read_to_string(&path).unwrap().contains("key 30"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn macros_that_cannot_be_played_are_refused_and_a_playing_one_can_be_cancelled() {
        let controller = controller(None);
        let dir = std::env::temp_dir();
        let path = dir.join(format!("proteus-macro-bad-{}.txt", std::process::id()));
        std::fs::write(&path, "tap 1 2  # fine\n\nrun other.txt\n").unwrap();
        assert_eq!(
            read_macro(&path).err().unwrap(),
            copy::ctl_bad_macro_line(&path, 3)
        );
        std::fs::write(&path, "tap 1 2\nfly away\n").unwrap();
        assert_eq!(
            read_macro(&path).err().unwrap(),
            copy::ctl_bad_macro_line(&path, 2)
        );

        // A long wait ends early when the macro is cancelled from another connection.
        std::fs::write(&path, "wait 60000\n").unwrap();
        let run = format!("run {}\n", path.display());
        thread::scope(|scope| {
            let playing = scope.spawn(|| replies(&controller, &run));
            while !playing.is_finished() {
                controller.cancel.store(true, Ordering::SeqCst);
                thread::sleep(MACRO_CANCEL_POLL);
            }
            assert_eq!(
                playing.join().unwrap(),
                [copy::ctl_error(&copy::CTL_MACRO_CANCELLED)]
            );
        });
        std::fs::remove_file(&path).unwrap();
        assert!(read_macro(&path).is_err());

        // The cancel that ended it, or one sent when nothing played, does not stop a later wait.
        let ok = copy::CTL_OK.to_owned();
        assert_eq!(replies(&controller, "cancel\nwait 1\n"), [ok.clone(), ok]);
    }

    #[test]
    fn a_macro_lets_go_of_what_it_holds_however_it_ends() {
        let (sender, followed) = mpsc::channel();
        let mut controller = controller(None);
        controller.gamepads = Some(Default::default());
        controller.followers = Followers(vec![(sender, Arc::default())]);
        let path =
            std::env::temp_dir().join(format!("proteus-macro-held-{}.txt", std::process::id()));
        let run = format!("run {}\n", path.display());
        let sent = commands;

        // Cancelled part of the way: the finger, key and stick still held come up.
        let held = "touch 1 5 5\nkey 30 down\npad lx 1\nkey 31 down\nkey 31 up\n";
        std::fs::write(&path, format!("{held}wait 60000\nlift 1\n")).unwrap();
        thread::scope(|scope| {
            let playing = scope.spawn(|| replies(&controller, &run));
            while !playing.is_finished() {
                controller.cancel.store(true, Ordering::SeqCst);
                thread::sleep(MACRO_CANCEL_POLL);
            }
        });
        sent(&followed);
        std::fs::write(&path, format!("{held}wait 1\n")).unwrap();
        assert_eq!(replies(&controller, &run), [copy::CTL_OK]);
        let lines = sent(&followed);
        assert_eq!(
            lines[5..],
            ["sync lift 1", "sync key 30 up", "sync pad lx 0"]
        );
        // The finger is up, so there is nothing left to lift.
        assert_eq!(
            replies(&controller, "lift 1\n"),
            [copy::ctl_error(&copy::CTL_BAD_TOUCH)]
        );
        // What it let go of itself is left alone: the player may hold it by then.
        std::fs::write(&path, "touch 1 5 5\nlift 1\n").unwrap();
        sent(&followed);
        assert_eq!(replies(&controller, &run), [copy::CTL_OK]);
        assert_eq!(sent(&followed), ["sync touch 1 5 5", "sync lift 1"]);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_follower_that_is_behind_still_gets_every_release() {
        let (sender, followed) = mpsc::channel();
        let followers = Followers(vec![(sender, Arc::default())]);
        for _ in 0..=SYNC_QUEUE {
            let touch = Command::Touch {
                finger: 1,
                x: 5,
                y: 5,
            };
            followers.send(&touch, None);
        }
        followers.send(&Command::Lift { finger: 1 }, None);
        let lines: Vec<String> = followed.try_iter().collect();
        assert_eq!(lines.len(), SYNC_QUEUE + 1);
        assert_eq!(lines.last().unwrap(), "sync lift 1");
    }

    #[test]
    fn synced_input_is_carried_out_but_not_passed_on() {
        let (sender, followed) = mpsc::channel();
        let mut controller = controller(None);
        controller.followers = Followers(vec![(sender, Arc::default())]);
        assert_eq!(replies(&controller, "tap 1 2\n"), [copy::CTL_OK]);
        assert_eq!(commands(&followed), ["sync tap 1 2"]);
        // What a follower is sent is run and ends there, and only input is taken that way.
        let answers = replies(&controller, "sync tap 1 2\nsync screenshot x.png\n");
        assert_eq!(
            answers,
            [
                copy::CTL_OK.to_owned(),
                copy::ctl_error(&copy::CTL_BAD_SYNC)
            ]
        );
        assert!(followed.try_recv().is_err());
    }

    #[test]
    fn synced_touches_land_in_the_same_place_on_a_screen_of_another_shape() {
        let shaped = |logical| {
            let screen = Arc::new(Screen::default());
            screen.set_logical(logical);
            screen.set_turns(1);
            let (sender, followed) = mpsc::channel();
            let mut controller = controller(Some(screen));
            controller.followers = Followers(vec![(sender, Arc::default())]);
            (controller, followed)
        };
        let (leader, sent) = shaped(None);
        assert_eq!(replies(&leader, "tap 4 4\n"), [copy::CTL_OK]);
        let line = sent.try_recv().unwrap();
        assert_eq!(line, "sync tap 4 4\t48 64");
        // As a macro is moved there, see below; recorded, it says where it landed.
        let (follower, _) = shaped(Some((48, 48)));
        let path = std::env::temp_dir().join(format!("proteus-synced-{}.txt", std::process::id()));
        let lines = format!("record {}\n{line}\nrecord-stop\n", path.display());
        assert_eq!(replies(&follower, &lines), [copy::CTL_OK; 3]);
        let recorded = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(recorded.contains("\ntap 3 11\n"), "{recorded}");
        // Held the other way there is no such place, and a screen not told is taken as the same.
        assert_eq!(
            replies(&follower, "sync tap 4 4\t64 48\nsync tap 4 4\n"),
            [
                copy::ctl_error(&copy::CTL_MACRO_TURNED),
                copy::CTL_OK.to_owned()
            ]
        );
    }

    #[test]
    fn a_macro_goes_on_past_letting_go_of_what_is_not_held() {
        let (answer, sent) = played("lift 3\ntap 4 4\n", None, 1);
        assert_eq!(answer, copy::CTL_OK);
        assert_eq!(sent, ["sync tap 4 4"]);
    }

    /// What a controller with `logical` size and `turns` sends its followers when it plays `text`.
    fn played(text: &str, logical: Option<(u32, u32)>, turns: u8) -> (String, Vec<String>) {
        let screen = Arc::new(Screen::default());
        screen.set_logical(logical);
        screen.set_turns(turns);
        let (sender, followed) = mpsc::channel();
        let mut controller = controller(Some(screen));
        controller.followers = Followers(vec![(sender, Arc::default())]);
        static FILES: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "proteus-macro-size-{}-{}.txt",
            std::process::id(),
            FILES.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::write(&path, text).unwrap();
        let answer = replies(&controller, &format!("run {}\n", path.display())).remove(0);
        std::fs::remove_file(&path).unwrap();
        (answer, commands(&followed))
    }

    #[test]
    fn a_macro_follows_the_screen_it_is_played_on() {
        let ok = copy::CTL_OK.to_owned();
        // Portrait, 48x64 as shown: the panel turned a quarter.
        let macro_of =
            |size: &str| format!("{size}tap 4 4\nswipe 4 60 44 60 1\ntouch 1 24 32\nlift 1\n");
        let same = [
            "sync tap 4 4",
            "sync swipe 4 60 44 60 1",
            "sync touch 1 24 32",
            "sync lift 1",
        ];
        let portrait = macro_of("# proteus-size: 48 64\n");
        assert_eq!(
            played(&portrait, None, 1),
            (ok.clone(), same.map(String::from).to_vec())
        );
        // The same, turned and reshaped on both sides: nothing moves.
        let reshaped = macro_of("# proteus-size: 48 64 48 48\n");
        assert_eq!(played(&reshaped, Some((48, 48)), 1).1, same);
        // Square: the middle 48x48, rows 8 to 55. Edges stay at edges, at key maps' control size.
        assert_eq!(
            played(&portrait, Some((48, 48)), 1),
            (
                ok.clone(),
                [
                    "sync tap 3 11",
                    "sync swipe 3 53 45 53 1",
                    "sync touch 1 24 32",
                    "sync lift 1",
                ]
                .map(String::from)
                .to_vec()
            )
        );
        // And back again.
        let square = "# proteus-size: 48 64 48 48\ntap 3 11\n";
        assert_eq!(played(square, None, 1).1, ["sync tap 4 4"]);
        // Made on a screen twice the size.
        let larger = "# proteus-size: 96 128\ntap 8 8\ntap 88 120\n";
        assert_eq!(
            played(larger, None, 1).1,
            ["sync tap 4 4", "sync tap 44 60"]
        );
        // A file without a size is played as written, and so is a comment about sizes.
        let old = "# size 1 2\n# tap 9\ntap 4 4\n";
        assert_eq!(played(old, Some((48, 48)), 1).1, ["sync tap 4 4"]);
    }

    #[test]
    fn a_macro_stops_on_a_screen_it_cannot_be_converted_to() {
        let held = "touch 1 5 5\n# proteus-size: 48 64\ntap 4 4\n";
        // Landscape now: what is held comes up.
        let (answer, sent) = played(held, None, 0);
        assert_eq!(answer, copy::ctl_error(&copy::CTL_MACRO_TURNED));
        assert_eq!(sent, ["sync touch 1 5 5", "sync lift 1"]);
        let outside = "# proteus-size: 96 128\ntap 96 1\n";
        let (answer, sent) = played(outside, None, 1);
        assert_eq!(answer, copy::ctl_error(&copy::CTL_MACRO_OFF_SCREEN));
        assert!(sent.is_empty());
        // A size line that cannot be read refuses the file before anything plays.
        for bad in [
            ": ",
            ": 48",
            ": 48 0",
            ": 48 64 48",
            ": a b",
            ": 70000 64",
            " 48 64",
        ] {
            let text = format!("tap 1 1\n# proteus-size{bad}\n");
            let (answer, sent) = played(&text, None, 0);
            assert!(answer.contains("line 2"), "{bad}: {answer}");
            assert!(sent.is_empty());
        }
        assert!(
            played("#proteus-size: 48 64\n", None, 0)
                .0
                .contains("line 1")
        );
        // Made on a square screen, played on a landscape one.
        let square = "# proteus-size: 48 48\ntap 4 4\ntap 44 44\n";
        assert_eq!(
            played(square, None, 0).1,
            ["sync tap 5 5", "sync tap 58 42"]
        );
    }

    #[test]
    fn a_recording_notes_each_screen_it_was_made_on() {
        let screen = Arc::new(Screen::default());
        let controller = controller(Some(Arc::clone(&screen)));
        let path =
            std::env::temp_dir().join(format!("proteus-macro-turn-{}.txt", std::process::id()));
        replies(
            &controller,
            &format!("record {}\ntap 1 1\n", path.display()),
        );
        screen.set_turns(1);
        screen.set_logical(Some((48, 48)));
        replies(&controller, "tap 2 12\ntap 3 13\nrecord-stop\n");
        let text = std::fs::read_to_string(&path).unwrap();
        let noted: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with(MACRO_SIZE))
            .collect();
        assert_eq!(
            noted,
            ["# proteus-size: 64 48", "# proteus-size: 48 64 48 48"]
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_macro_holds_only_inputs_and_waits() {
        let path =
            std::env::temp_dir().join(format!("proteus-macro-kinds-{}.txt", std::process::id()));
        std::fs::write(&path, "tap 1 2\nwait 5\nscreenshot x.png\n").unwrap();
        assert_eq!(
            read_macro(&path).err().unwrap(),
            copy::ctl_bad_macro_line(&path, 3)
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_machine_without_input_devices_says_so() {
        let answers = replies(&Controller::default(), "tap 1 2\nkey 30\n");
        assert_eq!(
            answers,
            [
                copy::ctl_error(&copy::CTL_NO_TOUCHSCREEN),
                copy::ctl_error(&copy::CTL_NO_KEYBOARD)
            ]
        );
    }

    #[test]
    fn screenshot_saves_the_newest_frame_once_there_is_one() {
        let screen = Arc::new(Screen::default());
        let controller = controller(Some(Arc::clone(&screen)));
        let path =
            std::env::temp_dir().join(format!("proteus-ctl-test-{}.png", std::process::id()));
        let command = format!("screenshot {}\n", path.display());
        assert_eq!(
            replies(&controller, &command),
            [copy::ctl_error(&copy::CTL_NO_FRAME_YET)]
        );

        const FORMAT_RGBA: u32 = 67;
        screen.present(&Frame {
            width: 2,
            height: 1,
            format: FORMAT_RGBA,
            pixels: &[1, 2, 3, 0, 4, 5, 6, 0],
        });
        assert_eq!(replies(&controller, &command), [copy::CTL_OK]);
        let saved = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            saved,
            crate::frames::png(&Frame {
                width: 2,
                height: 1,
                format: FORMAT_RGBA,
                pixels: &[1, 2, 3, 0, 4, 5, 6, 0],
            })
            .unwrap()
        );
    }

    #[test]
    fn any_line_or_macro_is_read_or_refused() {
        let lines = [
            "tap 10 20",
            "swipe 1 2 3 4 500",
            "touch 0 5 6",
            "lift 0",
            "key 30 down",
            "pad 2 a down",
            "location 1.5 2 3",
            "location geo:1,2",
            "rotate 1 2 3",
            "window-click 1 2",
            "route a b.gpx 5",
            "run a.macro 3",
            "screenrecord a.mp4 10",
            "push a b /sdcard/c",
            "add a.apk\tb.apk",
            "wait 100",
            "# size 1080 2400 720 1600",
            "sync:tap 4000000000 1 @ 1 1",
        ];
        let path = std::env::temp_dir().join(format!("proteus-fuzz-macro-{}", std::process::id()));
        crate::fuzz::run(20_000, |rng| {
            let mut line = lines[rng.below(lines.len())].as_bytes().to_vec();
            line = rng.mutate(&line);
            let line = String::from_utf8_lossy(&line).into_owned();
            let _ = with_absolute_paths(&line, Path::new("/tmp"));
            if let Some(command) = parse(&line) {
                let made = Shown::parse(lines[rng.below(lines.len())]).or(Shown::parse(&line));
                let now = Shown::parse("65535 1 1 65535");
                if let (Some(made), Some(now)) = (made, now) {
                    let _ = made.convert(command.clone(), now);
                    let _ = now.convert(command, made);
                }
            }
            if rng.below(100) == 0 {
                std::fs::write(&path, rng.mutate(lines.join("\n").as_bytes())).unwrap();
                let _ = read_macro(&path);
            }
        });
        let _ = std::fs::remove_file(path);
    }
}
