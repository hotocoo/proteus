//! Key maps: which keys and mouse movements stand for which touches on the guest's screen.
//!
//! A key map is a TOML file. Positions are pixels of the guest's display, and keys are named as in
//! `input::KEY_NAMES` ("KeyW", "Space", "ShiftLeft", "F13", "Numpad5"), with "MouseLeft",
//! "MouseRight", "MouseMiddle", "MouseBack", "MouseForward" and "Mouse6" to "Mouse8" for the mouse
//! buttons.
//!
//! ```toml
//! size = [1280, 720]        # optional: the screen it was made for; see `fit` for others
//! toggle = "F12"            # switches the whole map off and on
//!
//! [[tap]]                   # a finger that is down while the key is
//! key = "Space"
//! at = [1100, 600]
//! then = [[900, 400]]       # optional: then these, one by one (an item in the menu it opened)
//!
//! [[tap]]                   # tapped again and again while the key is down
//! key = "KeyF"
//! at = [1200, 600]
//! repeat = 10               # times a second, or `true` for the usual rate
//!
//! [[tap]]                   # one press puts the finger down, the next lifts it (auto-run)
//! key = "KeyC"
//! at = [1200, 500]
//! keep = true
//!
//! [[swipe]]                 # one press draws a finger from one place to another
//! key = "KeyV"
//! from = [900, 400]
//! to = [500, 400]
//! ms = 200                  # optional: how long it takes, in milliseconds
//!
//! [[stick]]                 # four keys push one finger away from a centre
//! up = "KeyW"
//! left = "KeyA"
//! down = "KeyS"
//! right = "KeyD"
//! center = [200, 550]
//! radius = 100
//!
//! # Gamepad buttons are keys too: "PadA", "PadB", "PadX", "PadY", "PadL1", "PadR1", "PadL2",
//! # "PadR2", "PadSelect", "PadStart", "PadMode", "PadThumbL", "PadThumbR", "PadUp", "PadDown",
//! # "PadLeft", "PadRight". A `[[stick]]` can be a gamepad's stick instead of four keys
//! # (`pad = "left"`), and `[look]` takes `pad = "right"` so that stick turns the view too. While
//! # a map names any of these, the gamepad is the map's and Android's own gamepad is left alone.
//!
//! [look]                    # a key hands the mouse to a finger that drags the view around
//! key = "Backquote"         # optional: Left Alt (Option) when left out, as in every map
//! center = [900, 300]
//! radius = 250
//! sensitivity = 1.0
//! start = true              # optional: the mouse turns the view from the start, as on a PC
//! hold = true               # optional: the key frees the pointer only while held (clicks
//!                           # then reach the screen instead of the map's mouse buttons)
//!
//! [[skill]]                 # an aimed skill: hold the key, point with the mouse, let go
//! key = "KeyQ"
//! at = [1000, 600]          # the skill's button
//! radius = 120              # how far from it the finger drags at most
//!
//! [aim]                     # optional: how the mouse is read for every skill
//! center = [640, 360]       # the character; the middle of the screen when left out
//! reach = 300               # mouse distance from the character that drags the full radius
//!
//! [cancel]                  # one key drops a skill being aimed without casting it
//! key = "KeyX"
//! at = [1100, 150]          # where the game takes a skill dragged there as cancelled
//!
//! [walk]                    # four keys walk the device's location (set one first)
//! up = "ArrowUp"
//! down = "ArrowDown"
//! left = "ArrowLeft"
//! right = "ArrowRight"
//! speed = 5                 # km/h
//!
//! [tilt]                    # four keys tilt the device while they are held
//! up = "KeyI"               # top edge away from the player
//! down = "KeyK"
//! left = "KeyJ"             # turned like a steering wheel
//! right = "KeyL"
//! angle = 30                # degrees
//!
//! [zoom]                    # each turn of the mouse wheel is a pinch of two fingers
//! center = [640, 360]
//! spread = 120              # how far from the centre each finger lands
//! step = 60                 # how far each finger moves per turn
//! ```
//!
//! The map is a plain state machine from key and pointer events to touches, so that it can be
//! tested without a window or a guest.

use std::time::{Duration, Instant};

use serde::Deserialize;
use toml::Value;

use crate::config::{
    KEYMAP_AIM_REACH, KEYMAP_ANCHOR_ZONES, KEYMAP_CANCEL_HOLD, KEYMAP_HUD_ASPECT,
    KEYMAP_PAD_DEADZONE, KEYMAP_PAD_LOOK_SPEED, KEYMAP_PAD_LOOK_STEP, KEYMAP_REPEAT_MAX,
    KEYMAP_REPEAT_RATE, KEYMAP_SWIPE_MAX_MS, KEYMAP_SWIPE_MS, MAX_KMH, SWIPE_STEP,
};
use crate::copy;
use crate::input::{TOUCH_SLOTS, button_code, is_pad_button, key_or_button_code, pad_control};
use crate::orientation::any_way_up;

/// Fingers the map may use. The first one is the mouse's and the last one the control socket's.
const FIRST_FINGER: u32 = 1;
const LAST_FINGER: u32 = TOUCH_SLOTS - 2;
const DEFAULT_SENSITIVITY: f64 = 1.0;
/// Longest move the look finger makes in one go, as a share of its circle's radius.
const LOOK_STEP_SHARE: f64 = 0.5;
/// Most moves one mouse report is split into; beyond that each move is cut to the longest.
const LOOK_MAX_STEPS: f64 = 32.0;
const FULL_TURN_DEGREES: f64 = 360.0;
/// Furthest a tilt key may turn the device: on its side, or flat.
const MAX_TILT_DEGREES: i16 = 90;
/// Moves each finger of a pinch makes between landing and lifting; a pinch that jumps in one move
/// is not always read as one.
const ZOOM_MOVES: u32 = 4;
/// Scrolling by pixels (a trackpad) this far is one turn of a wheel.
const ZOOM_PIXELS_PER_TURN: f64 = 40.0;
/// Most wheel turns one scroll event acts on; a huge line count must not make a huge list.
const ZOOM_MAX_TURNS: f64 = 10.0;

/// One thing the map does to the guest's touchscreen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touch {
    /// Put the finger down at a pixel, or move it there.
    Place {
        finger: u32,
        x: u32,
        y: u32,
    },
    Lift {
        finger: u32,
    },
    /// Hold the device turned by these degrees about its x axis (across the screen) and its z
    /// axis (out of the screen); 0 and 0 is upright.
    Tilt {
        x: i16,
        z: i16,
    },
    /// Walk the location this many degrees from north (up on the screen is north), or stop.
    Walk {
        bearing: Option<u16>,
        km_per_hour: u16,
    },
    /// Tap a pixel once `step` waits have passed (`config::KEYMAP_THEN_WAIT` each, counted from
    /// the key going up): the next item of a menu a key opened, once the menu is on screen.
    Later {
        step: u32,
        x: u32,
        y: u32,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    /// The screen the positions were measured on; `fit` converts them to another.
    size: Option<[u32; 2]>,
    toggle: Option<String>,
    #[serde(default)]
    tap: Vec<TapEntry>,
    #[serde(default)]
    stick: Vec<StickEntry>,
    look: Option<LookEntry>,
    zoom: Option<ZoomEntry>,
    walk: Option<WalkEntry>,
    tilt: Option<TiltEntry>,
    #[serde(default)]
    skill: Vec<SkillEntry>,
    aim: Option<AimEntry>,
    cancel: Option<CancelEntry>,
    #[serde(default)]
    swipe: Vec<SwipeEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SwipeEntry {
    key: String,
    from: [u32; 2],
    to: [u32; 2],
    ms: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillEntry {
    key: String,
    at: [u32; 2],
    radius: u32,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AimEntry {
    center: Option<[u32; 2]>,
    reach: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelEntry {
    key: String,
    at: [u32; 2],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TiltEntry {
    up: String,
    down: String,
    left: String,
    right: String,
    angle: i16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WalkEntry {
    up: String,
    down: String,
    left: String,
    right: String,
    speed: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ZoomEntry {
    center: [u32; 2],
    spread: u32,
    step: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TapEntry {
    key: String,
    at: [u32; 2],
    /// Also frees the pointer (a menu opens) or gives it back to the view (it closes).
    #[serde(default)]
    pointer: bool,
    /// Tapped one after another once the key is pressed: items in the menu its tap opens.
    #[serde(default)]
    then: Vec<[u32; 2]>,
    repeat: Option<Repeat>,
    #[serde(default)]
    keep: bool,
}

/// `repeat = true` for the usual rate, or the rate itself.
#[derive(Clone, Copy, Deserialize)]
#[serde(untagged)]
enum Repeat {
    Usual(bool),
    Rate(u32),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StickEntry {
    #[serde(default)]
    up: String,
    #[serde(default)]
    down: String,
    #[serde(default)]
    left: String,
    #[serde(default)]
    right: String,
    /// A gamepad's stick instead of the four keys.
    pad: Option<Side>,
    center: [u32; 2],
    radius: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LookEntry {
    /// Leave out for the emulator's own pointer key (`config::POINTER_KEY`), the same in every map.
    key: Option<String>,
    center: [u32; 2],
    radius: u32,
    sensitivity: Option<f64>,
    /// The mouse turns the view as soon as the map is loaded, as in PC games.
    #[serde(default)]
    start: bool,
    /// The key frees the pointer only while it is held, instead of switching.
    #[serde(default)]
    hold: bool,
    /// A gamepad's stick that turns the view too.
    pad: Option<Side>,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Side {
    Left,
    Right,
}

/// Whether `code` is a mouse button rather than a key.
fn is_button(code: u16) -> bool {
    (0..).map_while(button_code).any(|button| button == code)
}

/// A tap borrows a finger while its key is down, so a map may bind more keys than the
/// touchscreen has fingers, as long as not all of them are held at once.
struct Tap {
    key: u16,
    at: (u32, u32),
    pointer: bool,
    then: Vec<(u32, u32)>,
    kind: Kind,
}

/// What the finger does with a key.
#[derive(Clone, Copy)]
enum Kind {
    /// Down while the key is.
    Hold,
    /// Down from one press to the next.
    Keep,
    /// Down on a skill's button while the key is, dragged the way the mouse points.
    Skill { radius: u32 },
    /// Tapping while the key is down: this long down, and as long up.
    Repeat { half: Duration },
    /// From the tap's place to `to` in `time`, once a press.
    Swipe { to: (u32, u32), time: Duration },
}

fn kind(entry: &TapEntry) -> Result<Kind, String> {
    let rate = match entry.repeat {
        None | Some(Repeat::Usual(false)) => None,
        Some(Repeat::Usual(true)) => Some(KEYMAP_REPEAT_RATE),
        Some(Repeat::Rate(rate)) => Some(rate),
    };
    let plain = rate.is_none() && !entry.keep;
    if !plain && (entry.pointer || !entry.then.is_empty() || (rate.is_some() && entry.keep)) {
        return Err(copy::KEYMAP_PLAIN_TAP_ONLY.to_owned());
    }
    let Some(rate) = rate else {
        return Ok(if entry.keep { Kind::Keep } else { Kind::Hold });
    };
    if !(1..=KEYMAP_REPEAT_MAX).contains(&rate) {
        return Err(copy::keymap_bad_repeat(KEYMAP_REPEAT_MAX));
    }
    Ok(Kind::Repeat {
        half: Duration::from_secs(1) / (2 * rate),
    })
}

struct Stick {
    /// Up, down, left, right; all zero (no key) for a gamepad's stick.
    keys: [u16; 4],
    pad: Option<Side>,
    /// Whether the gamepad's stick has the finger down.
    pushed: bool,
    held: [bool; 4],
    center: (u32, u32),
    radius: u32,
    finger: u32,
}

struct Look {
    key: u16,
    center: (u32, u32),
    radius: u32,
    sensitivity: f64,
    finger: u32,
    /// Whether the mouse is the map's (turning the view) rather than a pointer.
    on: bool,
    hold: bool,
    /// Whether the key is down and so frees the pointer (`hold`).
    held: bool,
    pad: Option<Side>,
    /// Whether a menu key freed the pointer (rather than the look key).
    menu: bool,
    /// Where the finger is, once it is down; it goes down with the mouse's first move.
    at: Option<(f64, f64)>,
    /// Whether the gamepad's stick dragged it last, rather than the mouse.
    by_pad: bool,
}

struct Zoom {
    center: (u32, u32),
    spread: u32,
    step: u32,
    fingers: [u32; 2],
    /// The part of a turn scrolled so far; a trackpad and a fine wheel report less than one.
    turned: f64,
}

struct Tilt {
    /// Up, down, left, right.
    keys: [u16; 4],
    held: [bool; 4],
    angle: i16,
}

impl Tilt {
    fn pose(&self) -> Touch {
        let [up, down, left, right] = self.held.map(i16::from);
        Touch::Tilt {
            x: (down - up) * self.angle,
            z: (left - right) * self.angle,
        }
    }

    fn key(&mut self, code: u16, down: bool) -> Vec<Touch> {
        let before = self.pose();
        for (key, held) in self.keys.iter().zip(&mut self.held) {
            if *key == code {
                *held = down;
            }
        }
        let after = self.pose();
        if before == after {
            Vec::new()
        } else {
            vec![after]
        }
    }
}

struct Walk {
    /// Up, down, left, right.
    keys: [u16; 4],
    held: [bool; 4],
    km_per_hour: u16,
}

impl Walk {
    /// Degrees from north for the keys held, or `None` if none are (or they cancel out).
    fn bearing(&self) -> Option<u16> {
        let [up, down, left, right] = self.held.map(i32::from);
        let (east, north) = (right - left, up - down);
        if (east, north) == (0, 0) {
            return None;
        }
        let degrees = f64::from(east).atan2(f64::from(north)).to_degrees();
        Some(degrees.rem_euclid(FULL_TURN_DEGREES).round() as u16)
    }

    fn key(&mut self, code: u16, down: bool) -> Vec<Touch> {
        let before = self.bearing();
        for (key, held) in self.keys.iter().zip(&mut self.held) {
            if *key == code {
                *held = down;
            }
        }
        let after = self.bearing();
        if before == after {
            return Vec::new();
        }
        vec![Touch::Walk {
            bearing: after,
            km_per_hour: self.km_per_hour,
        }]
    }
}

/// How far the mouse wheel turned.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scroll {
    /// Turns of a wheel; positive is away from the user.
    Turns(f64),
    /// Pixels, from a trackpad; positive is away from the user.
    Pixels(f64),
}

/// A key map, and what it is doing right now.
pub struct Mapper {
    display: (u32, u32),
    toggle: Option<u16>,
    enabled: bool,
    /// Android's keyboard is up for a text field: keys type, the mouse is a plain pointer.
    typing: bool,
    taps: Vec<Tap>,
    /// The finger each tap has down, if it has one.
    tapping: Vec<Option<u32>>,
    /// Fingers no tap is using, lowest last.
    spare: Vec<u32>,
    /// When each tap has something more to do, on the clock `tick` is given.
    due: Vec<Option<Instant>>,
    /// The taps whose finger is theirs but up, between two repeats.
    resting: Vec<bool>,
    /// When each swipe under way began.
    since: Vec<Instant>,
    /// The gamepad's sticks as last told, left and right, each axis -1 to 1.
    axes: [(f64, f64); 2],
    /// When the gamepad's stick next turns the view.
    turning: Option<Instant>,
    /// The gamepad's buttons the map was last told are down.
    pad_down: Vec<u16>,
    now: Instant,
    aim: AimEntry,
    /// The key that cancels the skills being aimed, and where their fingers go to do it.
    cancel: Option<(u16, (u32, u32))>,
    /// Where the pointer last was, and the part of the screen Android draws on, both in the
    /// upright picture's pixels.
    mouse: Option<(f64, f64)>,
    screen: (u32, u32, u32, u32),
    sticks: Vec<Stick>,
    look: Option<Look>,
    zoom: Option<Zoom>,
    walk: Option<Walk>,
    tilt: Option<Tilt>,
}

/// Reads the four direction keys of a section.
fn four_keys(names: [&String; 4], used: &mut Vec<u16>) -> Result<[u16; 4], String> {
    let mut keys = [0; 4];
    for (slot, name) in keys.iter_mut().zip(names) {
        *slot = key(name, used)?;
    }
    Ok(keys)
}

fn key(name: &str, used: &mut Vec<u16>) -> Result<u16, String> {
    let code = key_or_button_code(name).ok_or_else(|| copy::keymap_unknown_key(name))?;
    if used.contains(&code) {
        return Err(copy::keymap_key_twice(name));
    }
    used.push(code);
    Ok(code)
}

fn position(at: [u32; 2], display: (u32, u32)) -> Result<(u32, u32), String> {
    if at[0] < display.0 && at[1] < display.1 {
        Ok((at[0], at[1]))
    } else {
        Err(copy::keymap_off_screen(at[0], at[1]))
    }
}

/// A circle that has to fit on the screen, so that a finger moved to its edge is still on it.
fn circle(center: [u32; 2], radius: u32, display: (u32, u32)) -> Result<(u32, u32), String> {
    let (x, y) = position(center, display)?;
    let fits = radius > 0
        && x >= radius
        && y >= radius
        && x + radius < display.0
        && y + radius < display.1;
    if fits {
        Ok((x, y))
    } else {
        Err(copy::keymap_circle_off_screen(x, y, radius))
    }
}

fn pair(value: &Value) -> Option<(i64, i64)> {
    match value.as_array()?.as_slice() {
        [x, y] => Some((x.as_integer()?, y.as_integer()?)),
        _ => None,
    }
}

/// Calls `act` on every setting of the sections that hold positions and lengths.
fn each_value(
    map: &mut toml::Table,
    mut act: impl FnMut(&str, &mut Value) -> Result<(), String>,
) -> Result<(), String> {
    for section in [
        "tap", "stick", "look", "zoom", "skill", "aim", "cancel", "swipe",
    ] {
        let entries: Vec<&mut Value> = match map.get_mut(section) {
            Some(Value::Array(entries)) => entries.iter_mut().collect(),
            Some(entry) => vec![entry],
            None => continue,
        };
        for entry in entries.into_iter().filter_map(Value::as_table_mut) {
            for (name, value) in entry.iter_mut() {
                act(name, value)?;
            }
        }
    }
    Ok(())
}

/// The reverse of `fit` for a map placed on a reshaped screen: its `size` names the whole panel
/// and its positions are the panel's, and it becomes a map of the part Android draws into, which
/// `fit` converts for any other shape. A map with a position outside that part is left as it is.
pub fn unfit(map: &mut toml::Table, panel: (u32, u32), logical: Option<(u32, u32)>) {
    let Some(made) = map.get("size").and_then(pair) else {
        return;
    };
    let (full, (left, top, width, height)) =
        crate::fill::held_rect(panel, logical, made.0 > made.1);
    if (width, height) == full {
        return;
    }
    let mut moved = map.clone();
    let inside = |value: &mut Value| -> Result<(), String> {
        let (x, y) = pair(value).ok_or_else(String::new)?;
        let (x, y) = (x - i64::from(left), y - i64::from(top));
        if !(0..i64::from(width)).contains(&x) || !(0..i64::from(height)).contains(&y) {
            return Err(String::new());
        }
        *value = vec![x, y].into();
        Ok(())
    };
    let all = each_value(&mut moved, |name, value| match (name, value) {
        ("at" | "center" | "from" | "to", value) => inside(value),
        ("then", Value::Array(points)) => points.iter_mut().try_for_each(&inside),
        _ => Ok(()),
    });
    if all.is_ok() {
        let marked = width == height && made.0 > made.1;
        let size = vec![i64::from(width) + i64::from(marked), i64::from(height)];
        moved.insert("size".to_owned(), size.into());
        *map = moved;
    }
}

/// Converts a map that names the `size` it was made for to a panel of `panel` pixels, held the way
/// the size is. Games size their controls by the screen's short side (by the long side on screens
/// narrower than `KEYMAP_HUD_ASPECT`) and pin them to the nearest edge or the middle, so each
/// position keeps its scaled distance from the edge or middle of its third of the screen; the
/// mouse's look sensitivity, which is in pixels, scales with them. With a `logical` size
/// (`wm size`) the screen converted to is the part of the panel Android draws it into, and the
/// positions are then moved to where that part is. A map without a size, or already of this
/// screen, is left as it is.
pub fn fit(
    map: &mut toml::Table,
    panel: (u32, u32),
    logical: Option<(u32, u32)>,
) -> Result<(), String> {
    let Some(made) = map.get("size").and_then(pair) else {
        return Ok(());
    };
    let sizes = 1..=i64::from(u16::MAX);
    if !sizes.contains(&made.0) || !sizes.contains(&made.1) {
        return Err(copy::keymap_bad_size(made.0, made.1));
    }
    let landscape = made.0 > made.1;
    // A square screen held landscape is written a pixel wider than high (see `unfit`).
    let made = if made.0 == made.1 + 1 {
        (made.1, made.1)
    } else {
        made
    };
    let (full, (left, top, width, height)) = crate::fill::held_rect(panel, logical, landscape);
    let full = (i64::from(full.0), i64::from(full.1));
    let target = (i64::from(width), i64::from(height));
    if target == made && full == made {
        return Ok(());
    }
    // The target's sides along the made screen's long and short ones.
    let (long, short) = if landscape {
        target
    } else {
        (target.1, target.0)
    };
    // Controls are as large as the short side, or what a `KEYMAP_HUD_ASPECT` screen as long as
    // this one would have: the same rule for both screens, so that converting back is the same.
    let (wide, narrow) = KEYMAP_HUD_ASPECT;
    let num = (short * wide).min(long * narrow);
    let den = (made.0.min(made.1) * wide).min(made.0.max(made.1) * narrow);
    let along = |at: i64, from: i64, to: i64| {
        if KEYMAP_ANCHOR_ZONES * at < from {
            (at * num).div_euclid(den)
        } else if KEYMAP_ANCHOR_ZONES * at > (KEYMAP_ANCHOR_ZONES - 1) * from {
            (to * den - (from - at) * num).div_euclid(den)
        } else {
            (to * den + (2 * at - from) * num).div_euclid(2 * den)
        }
    };
    let point = |value: &mut Value| -> Result<(), String> {
        let Some((x, y)) = pair(value) else {
            return Ok(()); // Not a position: reading the map says so.
        };
        if !(0..made.0).contains(&x) || !(0..made.1).contains(&y) {
            return Err(copy::keymap_off_screen(x, y));
        }
        let (new_x, new_y) = (along(x, made.0, target.0), along(y, made.1, target.1));
        if new_x < 0 || new_y < 0 {
            return Err(copy::keymap_off_screen(x, y));
        }
        *value = vec![new_x + i64::from(left), new_y + i64::from(top)].into();
        Ok(())
    };
    each_value(map, |name, value| {
        match (name, value) {
            ("at" | "center" | "from" | "to", value) => point(value)?,
            ("then", Value::Array(points)) => points.iter_mut().try_for_each(&point)?,
            ("radius" | "spread" | "step" | "reach", Value::Integer(length))
                if (0..=i64::from(u32::MAX)).contains(length) =>
            {
                *length = *length * num / den;
            }
            _ => {}
        }
        Ok(())
    })?;
    if let Some(Value::Table(look)) = map.get_mut("look")
        && num != den
    {
        let sensitivity = look
            .entry("sensitivity")
            .or_insert(Value::Float(DEFAULT_SENSITIVITY));
        let number = sensitivity
            .as_float()
            .or_else(|| sensitivity.as_integer().map(|whole| whole as f64));
        if let Some(number) = number {
            *sensitivity = Value::Float(number * num as f64 / den as f64);
        }
    }
    map.insert("size".to_owned(), vec![full.0, full.1].into());
    Ok(())
}

/// Reads the key map in the file at `path`, for a guest panel of `panel` pixels on which Android
/// has the `logical` size, if any.
pub fn load(
    path: &std::path::Path,
    panel: (u32, u32),
    logical: Option<(u32, u32)>,
) -> Result<Mapper, String> {
    let text = std::fs::read_to_string(path).map_err(|err| copy::file(path, &err))?;
    Mapper::parse_shaped(&text, panel, logical).map_err(|why| copy::keymap_refused(path, &why))
}

impl Mapper {
    /// Reads a key map for a guest panel of `panel` pixels.
    pub fn parse(text: &str, panel: (u32, u32)) -> Result<Self, String> {
        Self::parse_shaped(text, panel, None)
    }

    /// `parse`, for a panel on which Android has been given the `logical` size.
    pub fn parse_shaped(
        text: &str,
        panel: (u32, u32),
        logical: Option<(u32, u32)>,
    ) -> Result<Self, String> {
        // Read as written first, so that a mistake is reported with its line.
        let mut file: File = toml::from_str(text).map_err(|err| err.to_string())?;
        let mut display = any_way_up(panel);
        if file.size.is_some() {
            let mut table: toml::Table = toml::from_str(text).map_err(|err| err.to_string())?;
            fit(&mut table, panel, logical)?;
            file = table
                .try_into()
                .map_err(|err: toml::de::Error| err.to_string())?;
            // `fit` left the size the positions are now in.
            if let Some([width, height]) = file.size {
                display = (width, height);
            }
        }
        let mut used = Vec::new();
        // Sticks, the look and the zoom keep their fingers, taken from the top; taps borrow
        // the rest.
        let mut fingers = (FIRST_FINGER..=LAST_FINGER).rev();
        let mut finger = || fingers.next().ok_or(copy::KEYMAP_TOO_MANY.to_owned());
        let toggle = file.toggle.as_deref().map(|name| key(name, &mut used));
        let toggle = toggle.transpose()?;
        // A map switched off hands the gamepad to Android, which would keep the way back on.
        if toggle.is_some_and(is_pad_button) {
            return Err(copy::KEYMAP_PAD_TOGGLE.to_owned());
        }
        let mut taps = Vec::new();
        for entry in &file.tap {
            taps.push(Tap {
                key: key(&entry.key, &mut used)?,
                at: position(entry.at, display)?,
                pointer: entry.pointer,
                then: entry
                    .then
                    .iter()
                    .map(|&at| position(at, display))
                    .collect::<Result<_, _>>()?,
                kind: kind(entry)?,
            });
        }
        for entry in &file.skill {
            taps.push(Tap {
                key: key(&entry.key, &mut used)?,
                at: circle(entry.at, entry.radius, display)?,
                pointer: false,
                then: Vec::new(),
                kind: Kind::Skill {
                    radius: entry.radius,
                },
            });
        }
        for entry in &file.swipe {
            let ms = entry.ms.unwrap_or(KEYMAP_SWIPE_MS);
            if !(1..=KEYMAP_SWIPE_MAX_MS).contains(&ms) {
                return Err(copy::keymap_bad_swipe(KEYMAP_SWIPE_MAX_MS));
            }
            taps.push(Tap {
                key: key(&entry.key, &mut used)?,
                at: position(entry.from, display)?,
                pointer: false,
                then: Vec::new(),
                kind: Kind::Swipe {
                    to: position(entry.to, display)?,
                    time: Duration::from_millis(ms.into()),
                },
            });
        }
        let aim = file.aim.unwrap_or_default();
        if let Some(center) = aim.center {
            position(center, display)?;
        }
        if aim.reach == Some(0) {
            return Err(copy::KEYMAP_BAD_REACH.to_owned());
        }
        let cancel = match &file.cancel {
            Some(entry) => Some((key(&entry.key, &mut used)?, position(entry.at, display)?)),
            None => None,
        };
        let mut sticks = Vec::new();
        for entry in &file.stick {
            let names = [&entry.up, &entry.down, &entry.left, &entry.right];
            let keys = match entry.pad {
                Some(_) if names.iter().all(|name| name.is_empty()) => [0; 4],
                Some(_) => return Err(copy::KEYMAP_STICK_TWICE.to_owned()),
                None => four_keys(names, &mut used)?,
            };
            sticks.push(Stick {
                keys,
                pad: entry.pad,
                pushed: false,
                held: [false; 4],
                center: circle(entry.center, entry.radius, display)?,
                radius: entry.radius,
                finger: finger()?,
            });
        }
        let look = match &file.look {
            Some(entry) => {
                let sensitivity = entry.sensitivity.unwrap_or(DEFAULT_SENSITIVITY);
                if !sensitivity.is_finite() || sensitivity <= 0.0 {
                    return Err(copy::KEYMAP_BAD_SENSITIVITY.to_owned());
                }
                Some(Look {
                    key: key(
                        entry.key.as_deref().unwrap_or(crate::config::POINTER_KEY),
                        &mut used,
                    )?,
                    center: circle(entry.center, entry.radius, display)?,
                    radius: entry.radius,
                    sensitivity,
                    finger: finger()?,
                    on: entry.start,
                    hold: entry.hold,
                    held: false,
                    pad: entry.pad,
                    menu: false,
                    at: None,
                    by_pad: false,
                })
            }
            None => None,
        };
        let zoom = match &file.zoom {
            Some(entry) => {
                // Zooming out moves the fingers in by a step, so they must not meet or cross.
                let reach = entry.spread.checked_add(entry.step);
                let Some(reach) = reach.filter(|_| entry.step != 0 && entry.step < entry.spread)
                else {
                    return Err(copy::KEYMAP_BAD_ZOOM.to_owned());
                };
                Some(Zoom {
                    center: circle(entry.center, reach, display)?,
                    spread: entry.spread,
                    step: entry.step,
                    fingers: [finger()?, finger()?],
                    turned: 0.0,
                })
            }
            None => None,
        };
        let walk = match &file.walk {
            Some(entry) => {
                // The same rule the control socket's `walk` has, said when the map is read:
                // a speed it refuses would leave the keys doing nothing.
                if entry.speed == 0 || f64::from(entry.speed) > MAX_KMH {
                    return Err(copy::keymap_bad_speed(MAX_KMH));
                }
                let names = [&entry.up, &entry.down, &entry.left, &entry.right];
                Some(Walk {
                    keys: four_keys(names, &mut used)?,
                    held: [false; 4],
                    km_per_hour: entry.speed,
                })
            }
            None => None,
        };
        let tilt = match &file.tilt {
            Some(entry) => {
                if !(1..=MAX_TILT_DEGREES).contains(&entry.angle) {
                    return Err(copy::keymap_bad_tilt(MAX_TILT_DEGREES));
                }
                let names = [&entry.up, &entry.down, &entry.left, &entry.right];
                Some(Tilt {
                    keys: four_keys(names, &mut used)?,
                    held: [false; 4],
                    angle: entry.angle,
                })
            }
            None => None,
        };
        let spare: Vec<u32> = fingers.collect();
        if !taps.is_empty() && spare.is_empty() {
            return Err(copy::KEYMAP_TOO_MANY.to_owned());
        }
        Ok(Self {
            display,
            toggle,
            enabled: true,
            typing: false,
            tapping: vec![None; taps.len()],
            spare,
            due: vec![None; taps.len()],
            resting: vec![false; taps.len()],
            since: vec![Instant::now(); taps.len()],
            axes: [(0.0, 0.0); 2],
            turning: None,
            pad_down: Vec::new(),
            now: Instant::now(),
            aim,
            cancel,
            mouse: None,
            screen: (0, 0, display.0, display.1),
            taps,
            sticks,
            look,
            zoom,
            walk,
            tilt,
        })
    }

    /// The mouse wheel turned. Each whole turn away from the user is a pinch that zooms in, each
    /// turn towards the user one that zooms out. Without a `[zoom]` the wheel does nothing.
    pub fn scroll(&mut self, scroll: Scroll) -> Vec<Touch> {
        let Some(zoom) = self.zoom.as_mut().filter(|_| self.enabled && !self.typing) else {
            return Vec::new();
        };
        zoom.turned += match scroll {
            Scroll::Turns(turns) => turns,
            Scroll::Pixels(pixels) => pixels / ZOOM_PIXELS_PER_TURN,
        };
        let turns = zoom.turned.trunc();
        zoom.turned -= turns;
        let turns = turns.clamp(-ZOOM_MAX_TURNS, ZOOM_MAX_TURNS);
        let outwards = turns > 0.0;
        let mut touches = Vec::new();
        for _ in 0..turns.abs() as u32 {
            touches.extend(zoom.pinch(outwards));
        }
        touches
    }

    /// Whether the mouse belongs to the map right now (it is dragging the view). The window should
    /// then keep the pointer and report its movement instead of its position.
    pub fn wants_pointer(&self) -> bool {
        self.enabled && !self.typing && self.look.as_ref().is_some_and(|look| look.on)
    }

    /// Android's keyboard came up for a text field (`true`) or went away. While it is up the map
    /// stands aside so every key types; coming up, it lifts every finger the map has down.
    pub fn set_typing(&mut self, typing: bool) -> Vec<Touch> {
        let started = typing && !self.typing;
        self.typing = typing;
        if started { self.release() } else { Vec::new() }
    }

    /// Takes over from `old`, the same map read for another shape, what the player had set:
    /// switched off or on, and who has the mouse.
    pub fn carry_over(&mut self, old: &Self) {
        self.enabled = old.enabled;
        if let (Some(look), Some(old)) = (&mut self.look, &old.look) {
            (look.on, look.menu, look.held) = (old.on, old.menu, old.held);
        }
    }

    /// Whether the map acts on keys and the wheel now: switched on, and Android not typing.
    pub fn active(&self) -> bool {
        self.enabled && !self.typing
    }

    /// Whether the map has this key or button down, so that its release is the map's to get.
    pub fn holds(&self, code: u16) -> bool {
        let among = |keys: &[u16; 4], held: &[bool; 4]| {
            keys.iter()
                .zip(held)
                .any(|(key, held)| *key == code && *held)
        };
        let tap = |(tap, finger): (&Tap, &Option<u32>)| tap.key == code && finger.is_some();
        self.taps.iter().zip(&self.tapping).any(tap)
            || self.sticks.iter().any(|s| among(&s.keys, &s.held))
            || self.walk.iter().any(|w| among(&w.keys, &w.held))
            || self.tilt.iter().any(|t| among(&t.keys, &t.held))
            || self.look.iter().any(|l| l.key == code && l.held)
    }

    /// Lets go of everything the map holds: its fingers, a tilt and a walk.
    pub fn release(&mut self) -> Vec<Touch> {
        // Whoever has the gamepad next, where its sticks go is not told here.
        self.axes = [(0.0, 0.0); 2];
        let mut touches = self.lift_fingers();
        if let Some(tilt) = &mut self.tilt
            && std::mem::take(&mut tilt.held).contains(&true)
        {
            touches.push(tilt.pose());
        }
        if let Some(walk) = &mut self.walk
            && std::mem::take(&mut walk.held).contains(&true)
        {
            touches.push(Touch::Walk {
                bearing: None,
                km_per_hour: walk.km_per_hour,
            });
        }
        // A held key whose release is missed (focus went elsewhere) must not keep the pointer
        // free. One that was not down leaves the mouse with whoever had it.
        if let Some(look) = &mut self.look
            && std::mem::take(&mut look.held)
        {
            look.on = true;
        }
        touches
    }

    /// Lifts every finger the map has down. A key still held presses again only once let go.
    pub fn lift_fingers(&mut self) -> Vec<Touch> {
        // A stick still pushed keeps its place: it sends no word of an axis that did not move.
        self.turning = None;
        self.pad_down.clear();
        let mut touches: Vec<Touch> = (0..self.taps.len())
            .filter_map(|index| self.let_up(index))
            .collect();
        for stick in &mut self.sticks {
            let held = std::mem::take(&mut stick.held).contains(&true);
            if std::mem::take(&mut stick.pushed) || held {
                touches.push(Touch::Lift {
                    finger: stick.finger,
                });
            }
        }
        if let Some(look) = &mut self.look
            && look.at.take().is_some()
        {
            touches.push(Touch::Lift {
                finger: look.finger,
            });
        }
        touches
    }

    /// A key or mouse button went down or up. `None` means the map has no use for it and the guest
    /// should get it as a key; otherwise these are the touches it stands for, possibly none.
    pub fn key(&mut self, code: u16, down: bool) -> Option<Vec<Touch>> {
        if self.toggle == Some(code) {
            if down {
                self.enabled = !self.enabled;
            }
            return Some(if self.enabled {
                Vec::new()
            } else {
                self.release()
            });
        }
        if !self.enabled || self.typing {
            return None;
        }
        // While the pointer is free, mouse buttons click the screen; a button already holding a
        // finger down still gets its release.
        let pointer_free = self.look.as_ref().is_some_and(|look| !look.on);
        // A menu a key opened is often closed with a click the map never sees. Moving or acting
        // again means play resumed, so the mouse turns the view again.
        if down && pointer_free && !is_button(code) {
            let resumes = self.sticks.iter().any(|stick| stick.keys.contains(&code))
                || self.taps.iter().any(|tap| tap.key == code && !tap.pointer);
            if let Some(look) = self.look.as_mut().filter(|look| look.menu && resumes) {
                look.on = true;
                look.menu = false;
            }
        }
        if let Some((_, to)) = self.cancel.filter(|(key, _)| *key == code)
            && down
        {
            let touches = self.cancel_skills(to);
            if !touches.is_empty() {
                return Some(touches);
            }
        }
        let pointer_free = self.look.as_ref().is_some_and(|look| !look.on);
        let index = self.taps.iter().position(|tap| tap.key == code);
        let holding = index.is_some_and(|index| self.tapping[index].is_some());
        if pointer_free && is_button(code) && !holding {
            return None;
        }
        if let Some(index) = index {
            let Tap {
                at: (x, y),
                pointer,
                ref then,
                kind,
                ..
            } = self.taps[index];
            let later = (1..)
                .zip(then)
                .map(|(step, &(x, y))| Touch::Later { step, x, y });
            let later: Vec<Touch> = later.collect();
            // Being cancelled: the finger lifts on its own, and the key casts nothing.
            if matches!(kind, Kind::Skill { .. }) && self.due[index].is_some() {
                return Some(Vec::new());
            }
            let drag = match kind {
                Kind::Skill { radius } => Some(self.aimed((x, y), radius)),
                _ => None,
            };
            let tapping = &mut self.tapping[index];
            // A tap that stays down: the next press is its release, and releases are nothing.
            let down = match kind {
                // A swipe runs its course, however long the key is down.
                Kind::Keep | Kind::Swipe { .. } if !down => return Some(Vec::new()),
                Kind::Keep => tapping.is_none(),
                _ => down,
            };
            return Some(match (*tapping, down) {
                // With every finger busy the press is dropped, and so is its release.
                (None, true) => match self.spare.pop() {
                    Some(finger) => {
                        *tapping = Some(finger);
                        self.since[index] = self.now;
                        self.due[index] = match kind {
                            Kind::Repeat { half } => Some(self.now + half),
                            Kind::Swipe { .. } => Some(self.now + SWIPE_STEP),
                            _ => None,
                        };
                        // Lands on the button, then drags, as a thumb would.
                        let mut touches = vec![Touch::Place { finger, x, y }];
                        if let Some((x, y)) = drag.filter(|to| *to != (x, y)) {
                            touches.push(Touch::Place { finger, x, y });
                        }
                        if pointer && let Some(look) = &mut self.look {
                            look.on = !look.on;
                            look.menu = !look.on;
                            if look.at.take().is_some() {
                                touches.push(Touch::Lift {
                                    finger: look.finger,
                                });
                            }
                        }
                        touches
                    }
                    None => Vec::new(),
                },
                (Some(_), false) => {
                    let mut touches: Vec<Touch> = self.let_up(index).into_iter().collect();
                    // Games act on a tap when the finger lifts, so the menu's items are tapped
                    // after that; and not at all when the press gave the mouse back to the view
                    // (a second press, closing the menu instead of opening it again).
                    if self.look.as_ref().is_none_or(|look| !look.on) {
                        touches.extend(later);
                    }
                    touches
                }
                _ => Vec::new(),
            });
        }
        if let Some(stick) = self
            .sticks
            .iter_mut()
            .find(|stick| stick.keys.contains(&code))
        {
            return Some(stick.key(code, down));
        }
        if let Some(walk) = self.walk.as_mut().filter(|walk| walk.keys.contains(&code)) {
            return Some(walk.key(code, down));
        }
        if let Some(tilt) = self.tilt.as_mut().filter(|tilt| tilt.keys.contains(&code)) {
            return Some(tilt.key(code, down));
        }
        let look = self.look.as_mut().filter(|look| look.key == code)?;
        // The key switches between the mouse dragging the view and the mouse being a pointer;
        // with `hold`, the pointer is free only while the key is down.
        let on = match (look.hold, down) {
            (true, _) => !down,
            (false, true) => !look.on,
            (false, false) => return Some(Vec::new()),
        };
        look.on = on;
        look.menu = false;
        look.held = look.hold && down;
        Some(match (on, look.at.take()) {
            (false, Some(_)) => vec![Touch::Lift {
                finger: look.finger,
            }],
            (true, _) => {
                look.at = Some((f64::from(look.center.0), f64::from(look.center.1)));
                vec![Touch::Place {
                    finger: look.finger,
                    x: look.center.0,
                    y: look.center.1,
                }]
            }
            (false, None) => Vec::new(),
        })
    }

    /// The pointer is at this pixel of the upright picture, of which Android draws on `screen`
    /// (left, top, width, height): skills being aimed follow it.
    pub fn point(&mut self, at: (f64, f64), screen: (u32, u32, u32, u32)) -> Vec<Touch> {
        (self.mouse, self.screen) = (Some(at), screen);
        let mut touches = Vec::new();
        for ((tap, finger), due) in self.taps.iter().zip(&self.tapping).zip(&self.due) {
            if let (Kind::Skill { radius }, &Some(finger), None) = (tap.kind, finger, due) {
                let (x, y) = self.aimed(tap.at, radius);
                touches.push(Touch::Place { finger, x, y });
            }
        }
        touches
    }

    /// Whether the map has a use for where the pointer is.
    pub fn aims(&self) -> bool {
        self.active()
            && self
                .taps
                .iter()
                .any(|tap| matches!(tap.kind, Kind::Skill { .. }))
    }

    /// Where the finger of the skill button at `at` belongs for where the pointer is: the way
    /// from the character to the pointer, as far as the pointer is, up to `radius`.
    fn aimed(&self, at: (u32, u32), radius: u32) -> (u32, u32) {
        let radius = f64::from(radius);
        let along = |from: u32, by: f64| (f64::from(from) + by).round().max(0.0) as u32;
        // The gamepad's right stick, while pushed, aims in place of the mouse.
        let (x, y) = self.pushed(Side::Right);
        if (x, y) != (0.0, 0.0) {
            return (along(at.0, x * radius), along(at.1, y * radius));
        }
        // A mouse that is turning the view points nowhere.
        let Some(mouse) = self.mouse.filter(|_| !self.wants_pointer()) else {
            return at;
        };
        let (left, top, width, height) = self.screen;
        let middle = |from: u32, length: u32| f64::from(from) + f64::from(length) / 2.0;
        let center = self.aim.center.map_or_else(
            || (middle(left, width), middle(top, height)),
            |[x, y]| (f64::from(x), f64::from(y)),
        );
        let reach = self.aim.reach.map_or_else(
            || f64::from(width.min(height)) * KEYMAP_AIM_REACH,
            f64::from,
        );
        let (dx, dy) = (mouse.0 - center.0, mouse.1 - center.1);
        let scale = radius / reach.max(dx.hypot(dy));
        (along(at.0, dx * scale), along(at.1, dy * scale))
    }

    /// Drags every skill being aimed to the cancel place; `tick` lifts them once the game has
    /// had time to see them there.
    fn cancel_skills(&mut self, (x, y): (u32, u32)) -> Vec<Touch> {
        let mut touches = Vec::new();
        for ((tap, finger), due) in self.taps.iter().zip(&self.tapping).zip(&mut self.due) {
            if let (Kind::Skill { .. }, &Some(finger), None) = (tap.kind, finger, &*due) {
                *due = Some(self.now + KEYMAP_CANCEL_HOLD);
                touches.push(Touch::Place { finger, x, y });
            }
        }
        touches
    }

    /// The time is `now`: does what was waiting for it. To be called before `key`, and again
    /// by the time `next_due` says. The clock must stand still while the guest does.
    pub fn tick(&mut self, now: Instant) -> Vec<Touch> {
        self.now = now;
        let mut touches = Vec::new();
        if self.turning.is_some_and(|due| due <= now) {
            touches.extend(self.turn());
        }
        for index in 0..self.taps.len() {
            if self.due[index].is_none_or(|due| due > now) {
                continue;
            }
            self.due[index] = None;
            let Tap { kind, at, .. } = self.taps[index];
            match (kind, self.tapping[index]) {
                (Kind::Repeat { half }, Some(finger)) => {
                    self.resting[index] = !self.resting[index];
                    touches.push(if self.resting[index] {
                        Touch::Lift { finger }
                    } else {
                        let (x, y) = at;
                        Touch::Place { finger, x, y }
                    });
                    // From now, not from when it was due: a late loop must not catch up in a burst.
                    self.due[index] = Some(now + half);
                }
                (Kind::Swipe { to, time }, Some(finger)) => {
                    let gone = now.saturating_duration_since(self.since[index]).min(time);
                    let ms = |time: Duration| time.as_millis() as u32;
                    let (x, y) = crate::ctl::along(at, to, ms(gone), ms(time));
                    touches.push(Touch::Place { finger, x, y });
                    if gone < time {
                        self.due[index] = Some(now + SWIPE_STEP);
                    } else {
                        touches.extend(self.let_up(index));
                    }
                }
                _ => touches.extend(self.let_up(index)),
            }
        }
        touches
    }

    pub fn next_due(&self) -> Option<Instant> {
        self.due
            .iter()
            .chain([&self.turning])
            .flatten()
            .min()
            .copied()
    }

    /// Whether the map reads a gamepad.
    pub fn uses_pad(&self) -> bool {
        self.taps.iter().any(|tap| is_pad_button(tap.key))
            || self.cancel.is_some_and(|(key, _)| is_pad_button(key))
            || self
                .sticks
                .iter()
                .any(|s| s.pad.is_some() || s.keys.iter().any(|&key| is_pad_button(key)))
            || self
                .look
                .as_ref()
                .is_some_and(|look| look.pad.is_some() || is_pad_button(look.key))
            || self
                .walk
                .iter()
                .any(|w| w.keys.iter().any(|&key| is_pad_button(key)))
            || self
                .tilt
                .iter()
                .any(|t| t.keys.iter().any(|&key| is_pad_button(key)))
    }

    /// A gamepad control moved, named and valued as `input::pad_control` has them.
    pub fn pad(&mut self, name: &str, value: f64) -> Vec<Touch> {
        let button = |name| key_or_button_code(name).unwrap_or_default();
        match name {
            "lx" => self.axis(Side::Left, value, true),
            "ly" => self.axis(Side::Left, value, false),
            "rx" => self.axis(Side::Right, value, true),
            "ry" => self.axis(Side::Right, value, false),
            "hatx" => {
                let mut touches = self.pad_button(button("PadLeft"), value < 0.0);
                touches.extend(self.pad_button(button("PadRight"), value > 0.0));
                touches
            }
            "haty" => {
                let mut touches = self.pad_button(button("PadUp"), value < 0.0);
                touches.extend(self.pad_button(button("PadDown"), value > 0.0));
                touches
            }
            // How far a trigger is pulled: its press comes as `l2` or `r2`.
            "lt" | "rt" => Vec::new(),
            name => pad_control(name).map_or_else(Vec::new, |control| {
                self.pad_button(control.code, value != 0.0)
            }),
        }
    }

    /// `key`, for a gamepad's button, told only when it changes.
    fn pad_button(&mut self, code: u16, down: bool) -> Vec<Touch> {
        if self.pad_down.contains(&code) == down {
            return Vec::new();
        }
        if down {
            self.pad_down.push(code);
        } else {
            self.pad_down.retain(|&held| held != code);
        }
        self.key(code, down).unwrap_or_default()
    }

    fn axis(&mut self, side: Side, value: f64, across: bool) -> Vec<Touch> {
        if !self.active() {
            return Vec::new();
        }
        let axes = &mut self.axes[side as usize];
        if across {
            axes.0 = value;
        } else {
            axes.1 = value;
        }
        let (x, y) = self.pushed(side);
        let turns = |look: &Look| look.pad == Some(side);
        if (x, y) != (0.0, 0.0) && self.turning.is_none() && self.look.as_ref().is_some_and(turns) {
            self.turning = Some(self.now + KEYMAP_PAD_LOOK_STEP);
        }
        // A stick let go still releases what it had down before the skill.
        if side == Side::Right && (x, y) != (0.0, 0.0) {
            let mut aiming = Vec::new();
            for ((tap, finger), due) in self.taps.iter().zip(&self.tapping).zip(&self.due) {
                if let (Kind::Skill { radius }, &Some(finger), None) = (tap.kind, finger, due) {
                    let (x, y) = self.aimed(tap.at, radius);
                    aiming.push(Touch::Place { finger, x, y });
                }
            }
            if self.skill_held() {
                return aiming;
            }
        }
        let mut touches = Vec::new();
        for stick in self.sticks.iter_mut().filter(|s| s.pad == Some(side)) {
            touches.extend(stick.push(x, y));
        }
        if (x, y) == (0.0, 0.0)
            && let Some(look) = self.look.as_mut().filter(|look| turns(look))
        {
            self.turning = None;
            // A finger the mouse moved since is the mouse's to keep.
            if (look.by_pad || !look.on) && look.at.take().is_some() {
                touches.push(Touch::Lift {
                    finger: look.finger,
                });
            }
        }
        touches
    }

    fn skill_held(&self) -> bool {
        let mut taps = self.taps.iter().zip(&self.tapping);
        taps.any(|(tap, finger)| matches!(tap.kind, Kind::Skill { .. }) && finger.is_some())
    }

    /// Where the gamepad's stick is: nothing inside the dead zone, and no further than round.
    fn pushed(&self, side: Side) -> (f64, f64) {
        let (x, y) = self.axes[side as usize];
        let length = x.hypot(y);
        if length < KEYMAP_PAD_DEADZONE {
            (0.0, 0.0)
        } else {
            (x / length.max(1.0), y / length.max(1.0))
        }
    }

    /// One step of the view turning as far as the gamepad's stick is pushed.
    fn turn(&mut self) -> Vec<Touch> {
        let side = self
            .look
            .as_ref()
            .and_then(|look| Some((look.pad?, look.radius)));
        let Some((side, radius)) = side else {
            return Vec::new();
        };
        let (x, y) = self.pushed(side);
        self.turning = Some(self.now + KEYMAP_PAD_LOOK_STEP);
        // The right stick is aiming a skill: the view waits.
        if side == Side::Right && self.skill_held() {
            return Vec::new();
        }
        let by = f64::from(radius) * KEYMAP_PAD_LOOK_SPEED * KEYMAP_PAD_LOOK_STEP.as_secs_f64();
        let touches = self.drag(x * by, y * by);
        if let Some(look) = &mut self.look {
            look.by_pad = true;
        }
        touches
    }

    /// Lifts the finger of the tap at `index`, if it is down, gives it back and ends what was
    /// waiting.
    fn let_up(&mut self, index: usize) -> Option<Touch> {
        let finger = self.tapping[index].take()?;
        self.spare.push(finger);
        self.spare.sort_unstable_by(|a, b| b.cmp(a));
        self.due[index] = None;
        (!std::mem::take(&mut self.resting[index])).then_some(Touch::Lift { finger })
    }

    /// The mouse moved by this much while it belongs to the map.
    pub fn pointer(&mut self, dx: f64, dy: f64) -> Vec<Touch> {
        if !self.wants_pointer() {
            return Vec::new();
        }
        if let Some(look) = &mut self.look {
            look.by_pad = false;
        }
        self.drag(dx, dy)
    }

    /// Drags the view's finger by this much.
    fn drag(&mut self, dx: f64, dy: f64) -> Vec<Touch> {
        let Some(look) = self.look.as_mut() else {
            return Vec::new();
        };
        let center = (f64::from(look.center.0), f64::from(look.center.1));
        // A view the mouse turns from the start puts its finger down on the first move.
        let mut touches = Vec::new();
        let mut at = match look.at {
            Some(at) => at,
            None => {
                touches.push(Touch::Place {
                    finger: look.finger,
                    x: look.center.0,
                    y: look.center.1,
                });
                center
            }
        };
        let radius = f64::from(look.radius);
        let (dx, dy) = (dx * look.sensitivity, dy * look.sensitivity);
        // A fast flick can move further in one report than the whole circle; it is walked in
        // steps shorter than the circle so none of it is lost.
        let longest = radius * LOOK_STEP_SHARE;
        let steps = (dx.hypot(dy) / longest).ceil().clamp(1.0, LOOK_MAX_STEPS);
        let (mut step_x, mut step_y) = (dx / steps, dy / steps);
        let length = step_x.hypot(step_y);
        if length > longest {
            (step_x, step_y) = (step_x * longest / length, step_y * longest / length);
        }
        let finger = look.finger;
        let place = |(x, y): (f64, f64)| Touch::Place {
            finger,
            x: x.round() as u32,
            y: y.round() as u32,
        };
        for _ in 0..steps as u32 {
            let next = (at.0 + step_x, at.1 + step_y);
            // A finger cannot drag past the edge of its circle; it is lifted and starts again
            // from the middle, carrying on in the same direction, so the view turns without end.
            at = if (next.0 - center.0).hypot(next.1 - center.1) > radius {
                touches.extend([Touch::Lift { finger }, place(center)]);
                (center.0 + step_x, center.1 + step_y)
            } else {
                next
            };
            touches.push(place(at));
        }
        look.at = Some(at);
        debug_assert!(at.0 >= 0.0 && at.1 >= 0.0 && at.0 < f64::from(self.display.0));
        // Moves under a pixel change nothing the guest sees.
        touches.dedup();
        touches
    }
}

impl Zoom {
    /// Two fingers on either side of the centre, moved apart or together by a step, then lifted.
    fn pinch(&self, outwards: bool) -> Vec<Touch> {
        let (x, y) = self.center;
        let [left, right] = self.fingers;
        let mut touches = Vec::new();
        for moved in 0..=ZOOM_MOVES {
            let travel = self.step * moved / ZOOM_MOVES;
            let reach = if outwards {
                self.spread + travel
            } else {
                self.spread - travel
            };
            touches.push(Touch::Place {
                finger: left,
                x: x - reach,
                y,
            });
            touches.push(Touch::Place {
                finger: right,
                x: x + reach,
                y,
            });
        }
        touches.push(Touch::Lift { finger: left });
        touches.push(Touch::Lift { finger: right });
        touches
    }
}

impl Stick {
    /// The finger follows the gamepad's stick, at `x`, `y` of its reach.
    fn push(&mut self, x: f64, y: f64) -> Vec<Touch> {
        let finger = self.finger;
        if (x, y) == (0.0, 0.0) {
            return std::mem::take(&mut self.pushed)
                .then_some(Touch::Lift { finger })
                .into_iter()
                .collect();
        }
        let out =
            |from: u32, by: f64| (f64::from(from) + by * f64::from(self.radius)).round() as u32;
        let (center_x, center_y) = self.center;
        let target = Touch::Place {
            finger,
            x: out(center_x, x),
            y: out(center_y, y),
        };
        if std::mem::replace(&mut self.pushed, true) {
            return vec![target];
        }
        let land = Touch::Place {
            finger,
            x: center_x,
            y: center_y,
        };
        vec![land, target]
    }

    /// Where the finger goes for the keys that are held, or `None` if none is (or they cancel out).
    fn target(&self) -> Option<(u32, u32)> {
        let [up, down, left, right] = self.held.map(i32::from);
        let (x, y) = (right - left, down - up);
        if (x, y) == (0, 0) {
            return None;
        }
        // A diagonal is as long as a straight push, not longer.
        let reach = f64::from(self.radius) / f64::from(x * x + y * y).sqrt();
        let offset = |unit: i32| (f64::from(unit) * reach).round() as i64;
        Some((
            (i64::from(self.center.0) + offset(x)) as u32,
            (i64::from(self.center.1) + offset(y)) as u32,
        ))
    }

    fn key(&mut self, code: u16, down: bool) -> Vec<Touch> {
        let before = self.target();
        for (key, held) in self.keys.iter().zip(&mut self.held) {
            if *key == code {
                *held = down;
            }
        }
        let finger = self.finger;
        let place = |(x, y): (u32, u32)| Touch::Place { finger, x, y };
        match (before, self.target()) {
            (before, after) if before == after => Vec::new(),
            // The finger lands in the middle and is pushed out from there, as a thumb would.
            (None, Some(after)) => vec![place(self.center), place(after)],
            (Some(_), Some(after)) => vec![place(after)],
            (_, None) => vec![Touch::Lift { finger }],
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_menu_key_frees_the_pointer_and_gives_it_back() {
        let text = "[look]\nkey = \"AltLeft\"\ncenter = [900, 300]\nradius = 250\nstart = true\n\
                    hold = true\n[[tap]]\nkey = \"Escape\"\nat = [1200, 40]\npointer = true\n\
                    [[stick]]\nup = \"KeyW\"\nleft = \"KeyA\"\ndown = \"KeyS\"\nright = \"KeyD\"\n\
                    center = [300, 500]\nradius = 100\n[[tap]]\nkey = \"ShiftLeft\"\nat = [1100, 600]\n\
                    [[tap]]\nkey = \"MouseLeft\"\nat = [1000, 500]\n";
        let mut map = Mapper::parse(text, DISPLAY).unwrap();
        map.pointer(1.0, 0.0);
        assert_eq!(
            map.key(code("Escape"), true),
            Some(vec![place(1, 1200, 40), Touch::Lift { finger: 7 }])
        );
        assert!(!map.wants_pointer());
        map.key(code("Escape"), false);
        assert_eq!(
            map.key(code("Escape"), true),
            Some(vec![place(1, 1200, 40)])
        );
        assert!(map.wants_pointer());
        // A menu closed with a click instead: moving gives the mouse back to the view.
        map.key(code("Escape"), false);
        map.key(code("Escape"), true);
        map.key(code("Escape"), false);
        assert!(!map.wants_pointer());
        assert!(map.key(code("KeyW"), true).is_some());
        assert!(map.wants_pointer()); // Held keys and buttons the map uses never stop the mouse turning the view.
        map.key(code("KeyW"), false);
        assert!(!map.key(code("ShiftLeft"), true).unwrap().is_empty());
        assert!(!map.key(code("MouseLeft"), true).unwrap().is_empty());
        assert!(map.wants_pointer());
        assert!(!map.pointer(5.0, 0.0).is_empty());
    }

    use super::*;

    const DISPLAY: (u32, u32) = (1280, 720);
    const MAP: &str = r#"
        toggle = "F12"

        [[tap]]
        key = "Space"
        at = [1100, 600]

        [[tap]]
        key = "MouseLeft"
        at = [1000, 500]

        [[stick]]
        up = "KeyW"
        left = "KeyA"
        down = "KeyS"
        right = "KeyD"
        center = [200, 550]
        radius = 100

        [look]
        key = "Backquote"
        center = [900, 300]
        radius = 250

        [zoom]
        center = [640, 360]
        spread = 120
        step = 60

        [tilt]
        up = "KeyI"
        down = "KeyK"
        left = "KeyJ"
        right = "KeyL"
        angle = 30

        [walk]
        up = "ArrowUp"
        down = "ArrowDown"
        left = "ArrowLeft"
        right = "ArrowRight"
        speed = 5
    "#;

    fn code(name: &str) -> u16 {
        key_or_button_code(name).unwrap()
    }

    fn mapper() -> Mapper {
        Mapper::parse(MAP, DISPLAY).unwrap()
    }

    fn place(finger: u32, x: u32, y: u32) -> Touch {
        Touch::Place { finger, x, y }
    }

    #[test]
    fn a_wheel_that_reports_parts_of_a_turn_zooms_once_they_add_up() {
        let mut map = mapper();
        let quarter = Scroll::Turns(0.25);
        for _ in 0..3 {
            assert!(map.scroll(quarter).is_empty());
        }
        let whole = mapper().scroll(Scroll::Turns(1.0));
        assert_eq!(map.scroll(quarter), whole);
    }

    #[test]
    fn the_example_key_map_in_the_repository_is_a_valid_one() {
        let example = include_str!("../../../assets/keymaps/example.toml");
        let mut map = Mapper::parse(example, DISPLAY).unwrap();
        assert!(map.key(code("KeyW"), true).is_some());
        assert!(map.key(code("KeyW"), false).is_some());
    }

    #[test]
    fn tap_is_a_finger_that_is_down_while_the_key_is() {
        let mut map = mapper();
        assert_eq!(
            map.key(code("Space"), true),
            Some(vec![place(1, 1100, 600)])
        );
        // A repeat of "down" changes nothing.
        assert_eq!(map.key(code("Space"), true), Some(vec![]));
        assert_eq!(
            map.key(code("Space"), false),
            Some(vec![Touch::Lift { finger: 1 }])
        );
        // While the pointer is free, a mouse button clicks the screen.
        assert_eq!(map.key(code("MouseLeft"), true), None);
        assert_eq!(map.key(code("MouseLeft"), false), None);
        // With the mouse turning the view, it is bound like a key; the finger let go is lent to it.
        assert_eq!(
            map.key(code("Backquote"), true),
            Some(vec![place(7, 900, 300)])
        );
        assert_eq!(
            map.key(code("MouseLeft"), true),
            Some(vec![place(1, 1000, 500)])
        );
        // Freed again while held, the button still gets its release.
        assert_eq!(
            map.key(code("Backquote"), true),
            Some(vec![Touch::Lift { finger: 7 }])
        );
        assert_eq!(
            map.key(code("MouseLeft"), false),
            Some(vec![Touch::Lift { finger: 1 }])
        );
        // A key the map does not know goes to the guest.
        assert_eq!(map.key(code("KeyQ"), true), None);
    }

    #[test]
    fn then_taps_follow_the_key_one_wait_apart() {
        let text = "[[tap]]\nkey = \"KeyB\"\nat = [10, 20]\nthen = [[30, 40], [50, 60]]\n";
        let mut map = Mapper::parse(text, (1280, 720)).unwrap();
        let finger = FIRST_FINGER;
        assert_eq!(
            map.key(code("KeyB"), true),
            Some(vec![place(finger, 10, 20)])
        );
        assert_eq!(
            map.key(code("KeyB"), false),
            Some(vec![
                Touch::Lift { finger },
                Touch::Later {
                    step: 1,
                    x: 30,
                    y: 40
                },
                Touch::Later {
                    step: 2,
                    x: 50,
                    y: 60
                },
            ])
        );
        assert!(Mapper::parse(&text.replace("[50, 60]", "[5000, 60]"), (1280, 720)).is_err());
        // A menu key's second press gives the mouse back to the view: it closes the menu, so
        // only its own tap goes out.
        let look = "pointer = true\n[look]\nkey = \"Backquote\"\ncenter = [600, 300]\nradius = 100\nstart = true\n";
        let mut map = Mapper::parse(&format!("{text}{look}"), (1280, 720)).unwrap();
        let count = |touches: Option<Vec<Touch>>| touches.map(|touches| touches.len());
        assert_eq!(count(map.key(code("KeyB"), true)), Some(1));
        assert_eq!(count(map.key(code("KeyB"), false)), Some(3));
        assert_eq!(count(map.key(code("KeyB"), true)), Some(1));
        assert_eq!(count(map.key(code("KeyB"), false)), Some(1));
    }

    #[test]
    fn a_view_turned_from_the_start_puts_its_finger_down_on_the_first_move_and_hold_frees_it() {
        // No key named: the emulator's pointer key (Left Alt), the same in every map.
        let text = "[look]\ncenter = [900, 300]\nradius = 250\n\
                    start = true\nhold = true\n[[tap]]\nkey = \"MouseLeft\"\nat = [1000, 500]\n";
        let mut map = Mapper::parse(text, DISPLAY).unwrap();
        assert!(map.wants_pointer());
        assert_eq!(
            map.pointer(10.0, 0.0),
            vec![place(8, 900, 300), place(8, 910, 300)]
        );
        assert_eq!(
            map.key(code("MouseLeft"), true),
            Some(vec![place(1, 1000, 500)])
        );
        assert_eq!(
            map.key(code("MouseLeft"), false),
            Some(vec![Touch::Lift { finger: 1 }])
        );
        // Holding the key frees the pointer, and clicks reach the screen.
        assert_eq!(
            map.key(code("AltLeft"), true),
            Some(vec![Touch::Lift { finger: 8 }])
        );
        assert!(!map.wants_pointer());
        assert_eq!(map.key(code("MouseLeft"), true), None);
        assert_eq!(map.pointer(5.0, 5.0), vec![]);
        assert_eq!(map.key(code("MouseLeft"), false), None);
        assert_eq!(
            map.key(code("AltLeft"), false),
            Some(vec![place(8, 900, 300)])
        );
        assert!(map.wants_pointer());
        // A release missed while the window was away does not leave the pointer free.
        map.key(code("AltLeft"), true);
        map.release();
        assert!(map.wants_pointer());
    }

    #[test]
    fn taps_borrow_fingers_so_a_map_may_bind_more_keys_than_there_are_fingers() {
        let keys = ["F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10"];
        let text: String = keys
            .iter()
            .map(|key| format!("[[tap]]\nkey = \"{key}\"\nat = [1, 1]\n"))
            .collect();
        let mut map = Mapper::parse(&text, DISPLAY).unwrap();
        let fingers = LAST_FINGER - FIRST_FINGER + 1;
        for (finger, key) in (FIRST_FINGER..).zip(&keys[..fingers as usize]) {
            assert_eq!(map.key(code(key), true), Some(vec![place(finger, 1, 1)]));
        }
        // Every finger is down: the next press is dropped, and its release lifts nothing.
        assert_eq!(map.key(code("F9"), true), Some(vec![]));
        assert_eq!(map.key(code("F9"), false), Some(vec![]));
        // A finger let go is lent to the next key, lowest first.
        assert_eq!(
            map.key(code("F3"), false),
            Some(vec![Touch::Lift { finger: 3 }])
        );
        assert_eq!(map.key(code("F10"), true), Some(vec![place(3, 1, 1)]));
        assert_eq!(map.release().len(), fingers as usize);
    }

    #[test]
    fn stick_lands_in_the_middle_and_follows_the_keys_held() {
        let mut map = mapper();
        let (w, a, d) = (code("KeyW"), code("KeyA"), code("KeyD"));
        // Up: down in the middle, then pushed up by the radius.
        assert_eq!(
            map.key(w, true),
            Some(vec![place(8, 200, 550), place(8, 200, 450)])
        );
        // Up and left: a diagonal of the same length (100 / sqrt 2 is about 71).
        assert_eq!(map.key(a, true), Some(vec![place(8, 129, 479)]));
        // Left and right cancel out, leaving up.
        assert_eq!(map.key(d, true), Some(vec![place(8, 200, 450)]));
        assert_eq!(map.key(a, false), Some(vec![place(8, 271, 479)]));
        assert_eq!(map.key(d, false), Some(vec![place(8, 200, 450)]));
        assert_eq!(map.key(w, false), Some(vec![Touch::Lift { finger: 8 }]));
        // Opposite keys alone are no push at all.
        assert_eq!(
            map.key(a, true),
            Some(vec![place(8, 200, 550), place(8, 100, 550)])
        );
        assert_eq!(map.key(d, true), Some(vec![Touch::Lift { finger: 8 }]));
    }

    #[test]
    fn look_key_gives_the_mouse_to_a_finger_that_drags_from_the_centre() {
        let mut map = mapper();
        let look = code("Backquote");
        assert!(!map.wants_pointer());
        assert!(map.pointer(5.0, 5.0).is_empty());
        assert_eq!(map.key(look, true), Some(vec![place(7, 900, 300)]));
        assert_eq!(map.key(look, false), Some(vec![]));
        assert!(map.wants_pointer());
        assert_eq!(map.pointer(10.0, -4.0), vec![place(7, 910, 296)]);
        assert_eq!(map.pointer(0.4, 0.4), vec![place(7, 910, 296)]);
        // Past the edge of the circle: lifted, put back in the middle, and moved on from there.
        let touches = map.pointer(245.0, 0.0);
        assert_eq!(touches.first(), Some(&place(7, 1033, 296)));
        assert_eq!(
            &touches[touches.len() - 3..],
            &[
                Touch::Lift { finger: 7 },
                place(7, 900, 300),
                place(7, 1023, 300)
            ]
        );
        // A flick larger than the whole circle keeps all of its distance: steps, not a jump.
        // From 1023, four moves of 100, two of them from a fresh start in the middle.
        assert_eq!(
            map.pointer(400.0, 0.0),
            vec![
                place(7, 1123, 300),
                Touch::Lift { finger: 7 },
                place(7, 900, 300),
                place(7, 1000, 300),
                place(7, 1100, 300),
                Touch::Lift { finger: 7 },
                place(7, 900, 300),
                place(7, 1000, 300),
            ]
        );
        assert_eq!(map.key(look, true), Some(vec![Touch::Lift { finger: 7 }]));
        assert!(!map.wants_pointer());
    }

    #[test]
    fn each_wheel_turn_is_a_pinch_out_or_in_and_trackpad_pixels_add_up_to_turns() {
        let mut map = mapper();
        let pinch = map.scroll(Scroll::Turns(1.0));
        // Down at the spread, moved out by the step, lifted.
        assert_eq!(pinch.len(), 2 * (ZOOM_MOVES as usize + 1) + 2);
        assert_eq!(&pinch[..2], &[place(6, 520, 360), place(5, 760, 360)]);
        let last_move = 2 * ZOOM_MOVES as usize;
        assert_eq!(
            &pinch[last_move..],
            &[
                place(6, 460, 360),
                place(5, 820, 360),
                Touch::Lift { finger: 6 },
                Touch::Lift { finger: 5 }
            ]
        );
        let pinch = map.scroll(Scroll::Turns(-2.0));
        assert_eq!(pinch.len(), 2 * (2 * (ZOOM_MOVES as usize + 1) + 2));
        assert_eq!(
            &pinch[last_move..last_move + 2],
            &[place(6, 580, 360), place(5, 700, 360)]
        );
        // Part of a turn is nothing yet, and turned back it is gone.
        assert!(map.scroll(Scroll::Turns(0.5)).is_empty());
        assert!(map.scroll(Scroll::Turns(-0.5)).is_empty());
        // A huge scroll is cut to a few turns.
        let huge = map.scroll(Scroll::Turns(1e9)).len();
        assert_eq!(huge, ZOOM_MAX_TURNS as usize * pinch.len() / 2);
        // Trackpad pixels count up until they make a turn, and the rest carries over.
        assert!(map.scroll(Scroll::Pixels(30.0)).is_empty());
        assert_eq!(map.scroll(Scroll::Pixels(30.0)).len(), pinch.len() / 2);
        assert_eq!(map.scroll(Scroll::Pixels(20.0)).len(), pinch.len() / 2);
        // Switched off, the wheel does nothing.
        map.key(code("F12"), true);
        assert!(map.scroll(Scroll::Turns(1.0)).is_empty());
    }

    #[test]
    fn walk_keys_turn_into_a_bearing_from_north_and_stop_when_let_go() {
        let mut map = mapper();
        let walk = |bearing| {
            Some(vec![Touch::Walk {
                bearing,
                km_per_hour: 5,
            }])
        };
        assert_eq!(map.key(code("ArrowUp"), true), walk(Some(0)));
        assert_eq!(map.key(code("ArrowRight"), true), walk(Some(45)));
        assert_eq!(map.key(code("ArrowUp"), false), walk(Some(90)));
        // A repeat changes nothing.
        assert_eq!(map.key(code("ArrowRight"), true), Some(vec![]));
        assert_eq!(map.key(code("ArrowDown"), true), walk(Some(135)));
        assert_eq!(map.key(code("ArrowRight"), false), walk(Some(180)));
        assert_eq!(map.key(code("ArrowLeft"), true), walk(Some(225)));
        assert_eq!(map.key(code("ArrowDown"), false), walk(Some(270)));
        // Switching the map off stops the walk.
        assert_eq!(map.key(code("F12"), true), walk(None));
    }

    #[test]
    fn tilt_keys_hold_the_device_turned_and_let_it_back_up() {
        let mut map = mapper();
        let tilt = |x, z| Some(vec![Touch::Tilt { x, z }]);
        assert_eq!(map.key(code("KeyI"), true), tilt(-30, 0));
        assert_eq!(map.key(code("KeyJ"), true), tilt(-30, 30));
        assert_eq!(map.key(code("KeyI"), false), tilt(0, 30));
        assert_eq!(map.key(code("KeyL"), true), tilt(0, 0));
        assert_eq!(map.key(code("KeyJ"), false), tilt(0, -30));
        assert_eq!(map.key(code("F12"), true), tilt(0, 0));
        let bad = "[tilt]\nup=\"KeyI\"\ndown=\"KeyK\"\nleft=\"KeyJ\"\nright=\"KeyL\"\nangle=91";
        assert_eq!(
            Mapper::parse(bad, DISPLAY).err(),
            Some(copy::keymap_bad_tilt(MAX_TILT_DEGREES))
        );
    }

    #[test]
    fn a_walk_speed_the_walk_command_would_refuse_is_refused_with_the_map() {
        let walk = |speed: u32| {
            let keys = "up=\"KeyI\"\ndown=\"KeyK\"\nleft=\"KeyJ\"\nright=\"KeyL\"";
            Mapper::parse(&format!("[walk]\n{keys}\nspeed={speed}"), DISPLAY).err()
        };
        assert_eq!(walk(5), None);
        assert_eq!(walk(0), Some(copy::keymap_bad_speed(MAX_KMH)));
        assert_eq!(walk(3000), Some(copy::keymap_bad_speed(MAX_KMH)));
    }

    #[test]
    fn toggle_lifts_every_finger_and_passes_keys_through_until_toggled_back() {
        let mut map = mapper();
        let toggle = code("F12");
        map.key(code("Space"), true);
        map.key(code("KeyW"), true);
        map.key(code("Backquote"), true);
        assert_eq!(
            map.key(toggle, true),
            Some(vec![
                Touch::Lift { finger: 1 },
                Touch::Lift { finger: 8 },
                Touch::Lift { finger: 7 }
            ])
        );
        assert!(!map.wants_pointer());
        assert_eq!(map.key(toggle, false), Some(vec![]));
        // Off: the map's keys are ordinary keys.
        assert_eq!(map.key(code("Space"), true), None);
        assert_eq!(map.key(code("KeyW"), false), None);
        assert_eq!(map.key(toggle, true), Some(vec![]));
        assert_eq!(
            map.key(code("Space"), true),
            Some(vec![place(1, 1100, 600)])
        );
    }

    #[test]
    fn the_map_says_which_keys_it_holds_and_lifting_fingers_keeps_a_tilt() {
        let text = r#"
            [[tap]]
            key = "KeyB"
            at = [100, 200]
            [[stick]]
            up = "KeyW"
            down = "KeyS"
            left = "KeyA"
            right = "KeyD"
            center = [300, 900]
            radius = 100
            [tilt]
            up = "ArrowUp"
            down = "ArrowDown"
            left = "ArrowLeft"
            right = "ArrowRight"
            angle = 20
        "#;
        let mut map = Mapper::parse(text, (720, 1280)).unwrap();
        let keys = ["KeyB", "KeyS", "ArrowLeft"].map(code);
        for key in keys {
            assert!(!map.holds(key));
            map.key(key, true).unwrap();
            assert!(map.holds(key));
        }
        assert!(!map.holds(code("KeyW")));
        // The screen turned: no finger stays where it was, and the tilt that turned it does.
        assert_eq!(map.lift_fingers().len(), 2);
        assert!(!map.holds(keys[0]) && !map.holds(keys[1]) && map.holds(keys[2]));
        assert_eq!(map.key(keys[1], false), Some(Vec::new()));
        assert_eq!(map.release(), [Touch::Tilt { x: 0, z: 0 }]);
        assert!(!map.holds(keys[2]));
        assert!(map.active());
        map.set_typing(true);
        assert!(!map.active());
    }

    #[test]
    fn a_hold_look_takes_the_mouse_back_only_if_its_key_was_down() {
        let text = |start| {
            format!(
                "[look]\nkey = \"AltLeft\"\ncenter = [360, 600]\nradius = 100\nhold = true\n\
                 start = {start}\n"
            )
        };
        let key = code("AltLeft");
        // Never started: losing the window's focus does not start it.
        let mut map = Mapper::parse(&text(false), (720, 1280)).unwrap();
        map.release();
        assert!(!map.wants_pointer());
        let mut map = Mapper::parse(&text(true), (720, 1280)).unwrap();
        map.key(key, true);
        assert!(!map.wants_pointer() && map.holds(key));
        map.release();
        assert!(map.wants_pointer() && !map.holds(key));
    }

    #[test]
    fn while_android_types_keys_pass_through_and_fingers_are_lifted() {
        let mut map = mapper();
        map.key(code("Space"), true);
        assert_eq!(map.set_typing(true), vec![Touch::Lift { finger: 1 }]);
        assert!(!map.wants_pointer());
        assert_eq!(map.key(code("KeyW"), true), None);
        assert_eq!(map.key(code("Space"), true), None);
        assert_eq!(map.set_typing(true), vec![]);
        assert_eq!(map.set_typing(false), vec![]);
        assert_eq!(
            map.key(code("Space"), true),
            Some(vec![place(1, 1100, 600)])
        );
    }

    #[test]
    fn maps_that_cannot_work_are_refused_with_the_reason() {
        let refused = |text: &str| Mapper::parse(text, DISPLAY).err().unwrap();
        assert_eq!(
            refused("[[tap]]\nkey = \"Spacebar\"\nat = [1, 1]"),
            copy::keymap_unknown_key("Spacebar")
        );
        assert_eq!(
            refused("toggle = \"F1\"\n[[tap]]\nkey = \"F1\"\nat = [1, 1]"),
            copy::keymap_key_twice("F1")
        );
        assert_eq!(
            refused("[[tap]]\nkey = \"F1\"\nat = [1280, 1]"),
            copy::keymap_off_screen(1280, 1)
        );
        let stick =
            "[[stick]]\nup = \"KeyW\"\ndown = \"KeyS\"\nleft = \"KeyA\"\nright = \"KeyD\"\n";
        assert_eq!(
            refused(&format!("{stick}center = [50, 300]\nradius = 100")),
            copy::keymap_circle_off_screen(50, 300, 100)
        );
        assert_eq!(
            refused("[look]\nkey = \"F1\"\ncenter = [600, 300]\nradius = 100\nsensitivity = 0"),
            copy::KEYMAP_BAD_SENSITIVITY
        );
        let zoom = "[zoom]\ncenter = [640, 360]\n";
        assert_eq!(
            refused(&format!("{zoom}spread = 50\nstep = 50")),
            copy::KEYMAP_BAD_ZOOM
        );
        assert_eq!(
            refused(&format!("{zoom}spread = 4294967295\nstep = 2")),
            copy::KEYMAP_BAD_ZOOM
        );
        assert_eq!(
            refused(&format!("{zoom}spread = 300\nstep = 100")),
            copy::keymap_circle_off_screen(640, 360, 400)
        );
        // Sticks, a look and a zoom that hold every finger leave none for a tap to borrow.
        let fixed = "[look]\nkey = \"Backquote\"\ncenter = [900, 300]\nradius = 250\n\
                     [zoom]\ncenter = [640, 360]\nspread = 120\nstep = 60\n";
        let sticks: String = (0..5u8)
            .map(|n| {
                let [up, down, left, right] = [0, 1, 2, 3].map(|k| (b'A' + n * 4 + k) as char);
                format!(
                    "[[stick]]\nup = \"Key{up}\"\ndown = \"Key{down}\"\nleft = \"Key{left}\"\n\
                     right = \"Key{right}\"\ncenter = [300, 300]\nradius = 10\n"
                )
            })
            .collect();
        assert_eq!(
            refused(&format!(
                "{sticks}[[tap]]\nkey = \"Space\"\nat = [1, 1]\n{fixed}"
            )),
            copy::KEYMAP_TOO_MANY
        );
        // A misspelt setting is an error, not something silently ignored.
        assert!(refused("togle = \"F1\"").contains("togle"));
        // An empty map is a map that does nothing.
        assert!(Mapper::parse("", DISPLAY).is_ok());
    }

    #[test]
    fn a_map_is_converted_to_another_screen() {
        let text = "size = [2400, 1080]\n[[tap]]\nkey = \"KeyB\"\nat = [2213, 65]\n\
                    then = [[1200, 540]]\n[look]\ncenter = [375, 807]\nradius = 300\n\
                    [zoom]\ncenter = [1200, 500]\nspread = 200\nstep = 60\n";
        let fitted = |panel| {
            let mut map: toml::Table = toml::from_str(text).unwrap();
            fit(&mut map, panel, None).unwrap();
            map
        };
        // The same size: nothing moves.
        assert_eq!(fitted((1080, 2400)), toml::from_str(text).unwrap());
        // 16:9 scales by the short side; 4:3 is narrower, so by the long one.
        let expected = "size = [1280, 720]\n[[tap]]\nkey = \"KeyB\"\nat = [1155, 43]\n\
                        then = [[640, 360]]\n[look]\ncenter = [250, 538]\nradius = 200\n\
                        sensitivity = 0.6666666666666666\n\
                        [zoom]\ncenter = [640, 333]\nspread = 133\nstep = 40\n";
        assert_eq!(fitted((720, 1280)), toml::from_str(expected).unwrap());
        let narrow = fitted((1440, 1080));
        assert_eq!(narrow["look"]["radius"].as_integer(), Some(225));
        assert_eq!(narrow["look"]["center"], Value::from(vec![281, 875]));
        assert!(Mapper::parse("size = [0, 1080]", (720, 1280)).is_err());
        assert!(Mapper::parse(&text.replace("2213", "2400"), (720, 1280)).is_err());
    }

    #[test]
    fn a_map_follows_the_part_of_the_panel_android_draws_into() {
        let text = "size = [2400, 1080]\n[[tap]]\nkey = \"KeyB\"\nat = [2300, 1000]\n";
        let at = |panel, logical| {
            let mut map: toml::Table = toml::from_str(text).unwrap();
            fit(&mut map, panel, logical).unwrap();
            (map["tap"][0]["at"].clone(), map["size"].clone())
        };
        let pair = |x: i64, y: i64| Value::from(vec![x, y]);
        let panel = (2400, 1080);
        // The panel's own shape, asked for or not: today's numbers.
        for logical in [None, Some(panel)] {
            assert_eq!(at(panel, logical), (pair(2300, 1000), pair(2400, 1080)));
        }
        // 4:3 in the middle: by the bottom right corner of the part drawn into.
        let (x, y) = (480 + 1440 - 100 * 3 / 4, 1080 - 80 * 3 / 4);
        assert_eq!(
            at(panel, Some((1440, 1080))),
            (pair(x, y), pair(2400, 1080))
        );
        // A panel held upright is turned for a landscape map, with its logical size.
        assert_eq!(
            at((1080, 2400), Some((1080, 1440))),
            (pair(x, y), pair(2400, 1080))
        );
        // A short picture is in the middle from top to bottom.
        assert_eq!(
            at(panel, Some((2400, 800))).0.as_array().unwrap()[1].as_integer(),
            Some(880)
        );
    }

    #[test]
    fn a_reshaped_map_is_off_if_it_was_off_and_holds_nothing() {
        let text =
            "size = [2400, 1080]\ntoggle = \"F12\"\n[[tap]]\nkey = \"KeyB\"\nat = [1200, 500]\n";
        let (toggle, b) = (code("F12"), code("KeyB"));
        let panel = (2400, 1080);
        let mut old = Mapper::parse(text, panel).unwrap();
        old.key(b, true);
        assert_eq!(old.release().len(), 1);
        old.key(toggle, true);
        let mut new = Mapper::parse_shaped(text, panel, Some((1440, 1080))).unwrap();
        new.carry_over(&old);
        assert_eq!(new.key(b, true), None);
    }

    #[test]
    fn the_presets_load_on_any_screen() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/keymaps/presets");
        let presets: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        assert!(!presets.is_empty());
        let panels = [
            crate::config::DEFAULT_DISPLAY,
            (1080, 1920),
            (1080, 2400),
            (1200, 1600),
            (1440, 3200),
            (480, 800),
        ];
        for text in presets {
            let file: File = toml::from_str(&text).unwrap();
            assert!(
                file.size.is_some(),
                "a preset says which screen it was made for"
            );
            for panel in panels {
                Mapper::parse(&text, panel).unwrap_or_else(|why| panic!("{panel:?}: {why}"));
                for aspect in [1.0 / 3.0, 1.0, 4.0 / 3.0, 3.0] {
                    let logical = crate::fill::logical_for(panel, aspect, 0.3..=3.0, 0.0);
                    Mapper::parse_shaped(&text, panel, logical)
                        .unwrap_or_else(|why| panic!("{panel:?} {logical:?}: {why}"));
                }
            }
        }
    }

    const SKILLS: &str = "[[skill]]\nkey = \"KeyQ\"\nat = [1000, 500]\nradius = 100\n\
                          [cancel]\nkey = \"KeyX\"\nat = [1100, 100]\n";
    const SCREEN: (u32, u32, u32, u32) = (0, 0, 1280, 720);

    #[test]
    fn a_skill_is_aimed_from_the_middle_and_cast_by_letting_go() {
        let mut map = Mapper::parse(SKILLS, DISPLAY).unwrap();
        // No pointer seen yet: the finger stays on the button.
        assert_eq!(map.key(code("KeyQ"), true), Some(vec![place(1, 1000, 500)]));
        // Far right of the character: the full radius that way.
        assert_eq!(map.point((1200.0, 360.0), SCREEN), [place(1, 1100, 500)]);
        // Half the reach (a share of the screen's short side) above: half the radius.
        let near = 360.0 - 720.0 * KEYMAP_AIM_REACH / 2.0;
        assert_eq!(map.point((640.0, near), SCREEN), [place(1, 1000, 450)]);
        assert_eq!(
            map.key(code("KeyQ"), false),
            Some(vec![Touch::Lift { finger: 1 }])
        );
        assert!(map.point((1200.0, 360.0), SCREEN).is_empty());
        // Pressed with the pointer already out: lands on the button, then drags.
        assert_eq!(
            map.key(code("KeyQ"), true),
            Some(vec![place(1, 1000, 500), place(1, 1100, 500)])
        );
    }

    #[test]
    fn a_cancelled_skill_goes_to_the_cancel_place_and_lifts_there_a_moment_later() {
        let mut map = Mapper::parse(SKILLS, DISPLAY).unwrap();
        // Nothing aimed: the cancel key is the guest's.
        assert_eq!(map.key(code("KeyX"), true), None);
        let start = Instant::now();
        map.tick(start);
        map.key(code("KeyQ"), true);
        assert_eq!(map.key(code("KeyX"), true), Some(vec![place(1, 1100, 100)]));
        // Neither the mouse nor the skill key moves it now, and it casts nothing.
        assert!(map.point((0.0, 0.0), SCREEN).is_empty());
        assert!(map.holds(code("KeyQ")));
        assert_eq!(map.key(code("KeyQ"), false), Some(vec![]));
        assert_eq!(map.next_due(), Some(start + KEYMAP_CANCEL_HOLD));
        assert!(map.tick(start).is_empty());
        assert_eq!(
            map.tick(start + KEYMAP_CANCEL_HOLD),
            [Touch::Lift { finger: 1 }]
        );
        assert_eq!((map.next_due(), map.holds(code("KeyQ"))), (None, false));
    }

    #[test]
    fn every_way_of_letting_go_takes_the_new_kinds_with_it() {
        type Way = fn(&mut Mapper) -> Vec<Touch>;
        let ways: [Way; 4] = [
            Mapper::release,
            Mapper::lift_fingers,
            |map| map.key(code("F12"), true).unwrap(),
            |map| map.set_typing(true),
        ];
        let text = format!("toggle = \"F12\"\n{SKILLS}{REPEAT}{KEEP}{SWIPE}");
        // Held, and held while being cancelled.
        for keys in [
            &["KeyQ"][..],
            &["KeyQ", "KeyX"],
            &["KeyF"],
            &["KeyC"],
            &["KeyV"],
        ] {
            for way in ways {
                let mut map = Mapper::parse(&text, DISPLAY).unwrap();
                for name in keys {
                    map.key(code(name), true);
                }
                assert_eq!(way(&mut map), [Touch::Lift { finger: 1 }], "{keys:?}");
                assert!(!keys.iter().any(|name| map.holds(code(name))));
                assert_eq!(map.next_due(), None);
                assert!(map.tick(Instant::now() + KEYMAP_CANCEL_HOLD).is_empty());
            }
        }
    }

    #[test]
    fn a_reshaped_screen_moves_skills_and_converts_back() {
        let text = format!("size = [1280, 720]\n{SKILLS}[aim]\ncenter = [640, 360]\nreach = 300\n");
        let mut map: toml::Table = toml::from_str(&text).unwrap();
        fit(&mut map, (1280, 720), Some((720, 720))).unwrap();
        assert_ne!(map, toml::from_str(&text).unwrap());
        unfit(&mut map, (1280, 720), Some((720, 720)));
        fit(&mut map, (1280, 720), None).unwrap();
        // Whole pixels each way, so a pixel or two is lost.
        let back = map["skill"][0]["at"].as_array().unwrap();
        for (now, was) in back.iter().zip([1000, 500]) {
            assert!(now.as_integer().unwrap().abs_diff(was) <= 2, "{map}");
        }
    }

    const REPEAT: &str = "[[tap]]\nkey = \"KeyF\"\nat = [1200, 600]\nrepeat = 10\n";

    #[test]
    fn a_repeating_key_taps_at_its_rate_until_let_go() {
        let mut map = Mapper::parse(REPEAT, DISPLAY).unwrap();
        let (start, half) = (Instant::now(), Duration::from_millis(50));
        map.tick(start);
        let down = place(1, 1200, 600);
        let up = Touch::Lift { finger: 1 };
        assert_eq!(map.key(code("KeyF"), true), Some(vec![down]));
        assert!(map.tick(start).is_empty());
        assert_eq!(map.tick(start + half), [up]);
        assert_eq!(map.next_due(), Some(start + 2 * half));
        // However late it is looked at, one step at a time.
        assert_eq!(map.tick(start + 9 * half), [down]);
        assert_eq!(map.next_due(), Some(start + 10 * half));
        assert_eq!(map.key(code("KeyF"), false), Some(vec![up]));
        assert_eq!(map.next_due(), None);
        // Let go between two taps: no second lift.
        map.key(code("KeyF"), true);
        map.tick(start + 11 * half);
        assert_eq!(map.key(code("KeyF"), false), Some(vec![]));
        assert_eq!(map.next_due(), None);
    }

    #[test]
    fn a_repeat_rate_has_a_usual_value_and_a_limit() {
        let usual = REPEAT.replace("repeat = 10", "repeat = true");
        let mut map = Mapper::parse(&usual, DISPLAY).unwrap();
        let start = Instant::now();
        map.tick(start);
        map.key(code("KeyF"), true);
        let half = Duration::from_secs(1) / (2 * KEYMAP_REPEAT_RATE);
        assert_eq!(map.next_due(), Some(start + half));
        for bad in ["repeat = 0", "repeat = 21", "repeat = 5\npointer = true"] {
            let text = REPEAT.replace("repeat = 10", bad);
            assert!(Mapper::parse(&text, DISPLAY).is_err(), "{bad}");
        }
    }

    const KEEP: &str = "[[tap]]\nkey = \"KeyC\"\nat = [1200, 500]\nkeep = true\n";

    #[test]
    fn a_kept_tap_goes_down_on_one_press_and_up_on_the_next() {
        let mut map = Mapper::parse(KEEP, DISPLAY).unwrap();
        assert_eq!(map.key(code("KeyC"), true), Some(vec![place(1, 1200, 500)]));
        assert_eq!(map.key(code("KeyC"), false), Some(vec![]));
        assert!(map.holds(code("KeyC")));
        assert_eq!(
            map.key(code("KeyC"), true),
            Some(vec![Touch::Lift { finger: 1 }])
        );
        assert_eq!(map.key(code("KeyC"), false), Some(vec![]));
        assert!(!map.holds(code("KeyC")));
        let both = KEEP.replace("keep = true", "keep = true\nrepeat = true");
        assert!(Mapper::parse(&both, DISPLAY).is_err());
    }

    const SWIPE: &str = "[[swipe]]\nkey = \"KeyV\"\nfrom = [900, 400]\nto = [500, 200]\nms = 100\n";

    #[test]
    fn a_swipe_runs_its_course_once_a_press() {
        let mut map = Mapper::parse(SWIPE, DISPLAY).unwrap();
        let start = Instant::now();
        map.tick(start);
        assert_eq!(map.key(code("KeyV"), true), Some(vec![place(1, 900, 400)]));
        assert_eq!(map.key(code("KeyV"), false), Some(vec![]));
        assert_eq!(map.next_due(), Some(start + SWIPE_STEP));
        assert_eq!(
            map.tick(start + Duration::from_millis(50)),
            [place(1, 700, 300)]
        );
        assert_eq!(map.key(code("KeyV"), true), Some(vec![]));
        assert_eq!(
            map.tick(start + Duration::from_millis(400)),
            [place(1, 500, 200), Touch::Lift { finger: 1 }]
        );
        assert_eq!((map.next_due(), map.holds(code("KeyV"))), (None, false));
        assert_eq!(map.key(code("KeyV"), false), Some(vec![]));
        for bad in ["ms = 0", "ms = 60000"] {
            assert!(Mapper::parse(&SWIPE.replace("ms = 100", bad), DISPLAY).is_err());
        }
    }

    const PAD: &str = "[[tap]]\nkey = \"PadA\"\nat = [1100, 600]\n\
                       [[tap]]\nkey = \"PadUp\"\nat = [40, 40]\n\
                       [[stick]]\npad = \"left\"\ncenter = [200, 550]\nradius = 100\n\
                       [look]\ncenter = [900, 300]\nradius = 200\npad = \"right\"\n";

    #[test]
    fn a_gamepads_buttons_and_sticks_are_fingers_until_let_go() {
        let mut map = Mapper::parse(PAD, DISPLAY).unwrap();
        assert!(map.uses_pad() && !Mapper::parse(REPEAT, DISPLAY).unwrap().uses_pad());
        let start = Instant::now();
        map.tick(start);
        assert_eq!(map.pad("a", 1.0), [place(1, 1100, 600)]);
        assert!(map.pad("a", 1.0).is_empty());
        assert_eq!(map.pad("a", 0.0), [Touch::Lift { finger: 1 }]);
        assert_eq!(map.pad("haty", -1.0), [place(1, 40, 40)]);
        assert_eq!(map.pad("haty", 0.0), [Touch::Lift { finger: 1 }]);
        assert!(map.pad("lx", 0.1).is_empty(), "inside the dead zone");
        let stick = map.sticks[0].finger;
        assert_eq!(
            map.pad("lx", 1.0),
            [place(stick, 200, 550), place(stick, 300, 550)]
        );
        assert_eq!(map.pad("lx", 0.0), [Touch::Lift { finger: stick }]);
        // The right stick keeps turning the view while it is held over.
        assert!(map.pad("rx", 1.0).is_empty());
        assert!(!map.tick(start + KEYMAP_PAD_LOOK_STEP).is_empty());
        assert_eq!(map.next_due(), Some(start + 2 * KEYMAP_PAD_LOOK_STEP));
        let look = map.look.as_ref().unwrap().finger;
        assert_eq!(map.pad("rx", 0.0), [Touch::Lift { finger: look }]);
        assert_eq!(map.next_due(), None);
        // Every way of letting go.
        map.pad("a", 1.0);
        map.pad("lx", 1.0);
        map.pad("rx", 1.0);
        map.tick(start + 3 * KEYMAP_PAD_LOOK_STEP);
        map.tick(start + 4 * KEYMAP_PAD_LOOK_STEP);
        assert_eq!(map.release().len(), 3);
        assert_eq!(map.next_due(), None);
        assert!(map.pad("a", 0.0).is_empty());
        let both = PAD.replace("pad = \"left\"", "pad = \"left\"\nup = \"KeyW\"");
        assert!(Mapper::parse(&both, DISPLAY).is_err());
    }

    #[test]
    fn a_gamepads_right_stick_aims_a_held_skill() {
        let text = SKILLS.replace("KeyQ", "PadR1");
        let mut map = Mapper::parse(&text, DISPLAY).unwrap();
        assert_eq!(map.pad("r1", 1.0), [place(1, 1000, 500)]);
        assert_eq!(map.pad("ry", -1.0), [place(1, 1000, 400)]);
        assert!(map.pad("ry", 0.0).is_empty());
        assert_eq!(map.pad("r1", 0.0), [Touch::Lift { finger: 1 }]);
    }

    #[test]
    fn a_stick_let_go_while_a_skill_is_held_still_lifts_its_finger() {
        let text = format!("{PAD}{}", SKILLS.replace("KeyQ", "PadR1"));
        let mut map = Mapper::parse(&text, DISPLAY).unwrap();
        let start = Instant::now();
        map.tick(start);
        map.pad("rx", 1.0);
        map.tick(start + KEYMAP_PAD_LOOK_STEP);
        let look = map.look.as_ref().unwrap().finger;
        map.pad("r1", 1.0);
        assert_eq!(map.pad("rx", 0.0), [Touch::Lift { finger: look }]);
        assert_eq!(map.next_due(), None);
        map.pad("r1", 0.0);
    }

    #[test]
    fn a_stick_held_over_through_a_turned_screen_or_a_skill_goes_on_as_it_is_pushed() {
        let text = format!("{PAD}{}", SKILLS.replace("KeyQ", "PadR1"));
        let mut map = Mapper::parse(&text, DISPLAY).unwrap();
        let start = Instant::now();
        map.tick(start);
        let stick = map.sticks[0].finger;
        map.pad("ly", -1.0);
        map.lift_fingers();
        // Only the axis that moved is told of; the other is still where it was.
        let last = map.pad("lx", 0.5).pop().unwrap();
        assert!(matches!(last, Touch::Place { finger, y, .. } if finger == stick && y < 550));
        // Pushed while it aims a skill, the right stick turns the view once the skill is cast.
        map.pad("r1", 1.0);
        map.pad("rx", 1.0);
        map.pad("r1", 0.0);
        assert!(!map.tick(start + KEYMAP_PAD_LOOK_STEP).is_empty());
    }

    #[test]
    fn a_view_the_mouse_may_turn_too_is_let_go_by_the_stick_that_moved_it() {
        let text = PAD.replace("[look]", "[look]\nstart = true");
        let mut map = Mapper::parse(&text, DISPLAY).unwrap();
        let start = Instant::now();
        map.tick(start);
        let look = map.look.as_ref().unwrap().finger;
        map.pad("rx", 1.0);
        map.tick(start + KEYMAP_PAD_LOOK_STEP);
        assert_eq!(map.pad("rx", 0.0), [Touch::Lift { finger: look }]);
        map.pad("rx", 1.0);
        map.tick(start + 2 * KEYMAP_PAD_LOOK_STEP);
        map.pointer(5.0, 0.0);
        assert!(map.pad("rx", 0.0).is_empty(), "the mouse has it");
    }

    #[test]
    fn a_mouse_that_turns_the_view_aims_nothing() {
        let text = format!("{SKILLS}[look]\ncenter = [300, 300]\nradius = 100\nstart = true\n");
        let mut map = Mapper::parse(&text, DISPLAY).unwrap();
        map.point((1200.0, 360.0), SCREEN);
        assert_eq!(map.key(code("KeyQ"), true).unwrap().len(), 1);
    }
}
