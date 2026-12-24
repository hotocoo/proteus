//! The controls around the guest's picture: a toolbar with Android's buttons, and panels for apps,
//! location, sensors, macros, key maps, capture and settings. Every control is a front end to the
//! control socket's commands (`ctl::Command`), so each can also be done with `proteus ctl`.
//!
//! Work that takes a while (installing, the guest's shell, recording) runs on its own thread and
//! reports back with a `Notice`, so the window keeps drawing.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use egui::{RichText, Ui, Vec2};
use serde::{Deserialize, Serialize};

use crate::config::{self, ROUTE_DEFAULT_KMH};
use crate::copy::gui as text;
use crate::ctl::{Command, Controller};
use crate::frames::Screen;
use crate::input::{
    KEY_APPSELECT, KEY_BACK, KEY_HOMEPAGE, KEY_POWER, KEY_VOLUMEDOWN, KEY_VOLUMEUP,
};
use crate::pause::PAUSE;
use crate::settings_ui::{Action, Form};
use crate::shared::lock;
use crate::style::{self, icons, icons::Icon};
use crate::window::Notice;
use crate::{adb, instance};

/// Something the window, not the controls, has to do.
#[derive(Debug, PartialEq)]
pub enum Effect {
    /// Use this key map from now on, or none.
    LoadKeymap(Option<PathBuf>),
    /// Start editing key map positions on the picture.
    EditKeymap,
    /// Make a layout of this name for the app in front, and edit it.
    NewLayout(String),
    /// Stop editing; use the map saved at this path, if it was saved.
    CloseEditor(Option<PathBuf>),
    /// Switch the machine off and start this instance again.
    Restart,
    /// Switch the machine off, delete its Android data and start it again as a new phone.
    FactoryReset,
    /// Turn the device a quarter turn, clockwise when true.
    Turn(bool),
    /// Type the host's clipboard into Android.
    Paste,
    /// Let the paused guest go on.
    Resume,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    Apps,
    Location,
    Sensors,
    Macros,
    Keys,
    Capture,
    Settings,
}

const PANELS: [(Panel, &str, Icon); 7] = [
    (Panel::Apps, text::APPS, icons::GRID),
    (Panel::Location, text::LOCATION, icons::PIN),
    (Panel::Sensors, text::SENSORS, icons::GYROSCOPE),
    (Panel::Macros, text::MACROS, icons::PLAY),
    (Panel::Keys, text::KEYS, icons::KEY),
    (Panel::Capture, text::CAPTURE, icons::IMAGE),
    (Panel::Settings, text::SETTINGS, icons::SLIDERS),
];

/// What a key on the toolbar does.
#[derive(Clone, Copy)]
enum Tool {
    Key(u16),
    Turn(bool),
    Screenshot,
    Copy,
    Paste,
    Keyboard,
    /// Pause, or Continue once paused.
    Pause,
}

/// The toolbar's device keys, in their groups: icon, name, hint and what each does.
const TOOLS: [&[(Icon, &str, &str, Tool)]; 4] = [
    &[
        (
            icons::ARROW_LEFT,
            text::BACK,
            text::BACK_HINT,
            Tool::Key(KEY_BACK),
        ),
        (
            icons::HOME,
            text::HOME,
            text::HOME_HINT,
            Tool::Key(KEY_HOMEPAGE),
        ),
        (
            icons::RECENTS,
            text::RECENTS,
            text::RECENTS_HINT,
            Tool::Key(KEY_APPSELECT),
        ),
    ],
    &[
        (
            icons::POWER,
            text::POWER,
            text::POWER_HINT,
            Tool::Key(KEY_POWER),
        ),
        (
            icons::VOLUME_UP,
            text::VOLUME_UP,
            text::VOLUME_UP_HINT,
            Tool::Key(KEY_VOLUMEUP),
        ),
        (
            icons::VOLUME_DOWN,
            text::VOLUME_DOWN,
            text::VOLUME_DOWN_HINT,
            Tool::Key(KEY_VOLUMEDOWN),
        ),
        (icons::PAUSE, text::PAUSE, text::PAUSE_HINT, Tool::Pause),
    ],
    &[
        (
            icons::ROTATE_LEFT,
            text::TURN_LEFT,
            text::TURN_HINT,
            Tool::Turn(false),
        ),
        (
            icons::ROTATE_RIGHT,
            text::TURN_RIGHT,
            text::TURN_HINT,
            Tool::Turn(true),
        ),
    ],
    &[
        (
            icons::CAMERA,
            text::SCREENSHOT,
            text::SCREENSHOT_HINT,
            Tool::Screenshot,
        ),
        (icons::COPY, text::COPY_OUT, text::COPY_OUT_HINT, Tool::Copy),
        (icons::CLIPBOARD, text::PASTE, text::PASTE_HINT, Tool::Paste),
        (
            icons::KEYBOARD,
            text::ON_SCREEN_KEYBOARD,
            text::ON_SCREEN_KEYBOARD_HINT,
            Tool::Keyboard,
        ),
    ],
];

/// Guest shell commands the apps panel runs.
const LIST_PACKAGES: &str = "pm list packages -3";
/// Stops every app's background processes, which frees their memory.
const KILL_BACKGROUND: &str = "am kill-all";
/// Starts an app's main activity: `monkey -p <package> -c <category> 1`.
const LAUNCH_PREFIX: &str = "monkey -p";
const LAUNCH_SUFFIX: &str = "-c android.intent.category.LAUNCHER 1";
const FORCE_STOP: &str = "am force-stop";
/// Types its argument into the text field Android has open.
const PASTE_PREFIX: &str = "input text";
/// Sets Android's clipboard: `IClipboard.setPrimaryClip` (transaction 1) with a plain text
/// `ClipData`, parcelled as Android 17 reads it, up to the text. A build that cannot read it
/// throws, and nothing is pasted.
const CLIP_SET_HEAD: &str = "service call clipboard 1 i32 1 i32 1 i32 -1 i32 1 s16 text/plain \
     i32 -1 i64 0 i32 0 i32 1 i32 0 i32 0 i32 1 i32 1";
/// What follows the text: the item's empty fields, the calling package, user and device.
const CLIP_SET_TAIL: &str =
    "i32 -1 i32 0 i32 0 i32 0 i32 0 i32 0 s16 com.android.shell i32 -1 i32 0 i32 0";
/// The start of `service call`'s reply when the call threw nothing.
const CLIP_SET_OK: &str = "Parcel(\t00000000 ";
/// Android's `KEYCODE_PASTE`.
const PASTE_KEY: &str = "input keyevent 279";
/// Reads Android's clipboard: `IClipboard.getPrimaryClip` (transaction 4) as the shell's package.
/// The text is in the reply only, so the command `adbd` logs holds none of it.
const CLIP_GET: &str = "service call clipboard 4 s16 com.android.shell i32 -1 i32 0 i32 0";
/// How `service call` begins a reply.
const CLIP_REPLY_HEAD: &str = "Result: Parcel(";
/// A `ClipDescription`'s time (8 bytes), styled flag and classification (4 each).
const CLIP_DESCRIPTION_FIXED: usize = 16;
/// Shows Android's on-screen keyboard beside a hardware one, or stops showing it, and prints
/// which (`1` shown).
const ON_SCREEN_KEYBOARD_TOGGLE: &str = "k=show_ime_with_hard_keyboard; \
     if [ \"$(settings get secure $k)\" = 1 ]; then n=0; else n=1; fi; \
     settings put secure $k $n && echo $n";
const ON_SCREEN_KEYBOARD_SHOWN: &str = "1";
const CLEAR_DATA: &str = "pm clear";
const UNINSTALL: &str = "pm uninstall";
/// Android's game mode: the app draws at a share of the screen's size and Android scales it up,
/// which lightens the GPU's work. Followed by the share (or `disable`) and the package. Stopping
/// the app makes its next start use it.
const GAME_DOWNSCALE: &str = "cmd game set --downscale";
const GAME_DOWNSCALE_OFF: &str = "disable";

/// How the device can be held, as rotations about its x, y and z axes in degrees, in the order of
/// `text::POSES`.
const DEVICE_POSES: [[f64; 3]; 4] = [
    [0.0, 0.0, 0.0],
    [0.0, 0.0, 90.0],
    [0.0, 0.0, -90.0],
    [-90.0, 0.0, 0.0],
];

/// A place kept in the saved-places file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
}

#[derive(Default, Serialize, Deserialize)]
struct PlacesFile {
    #[serde(default)]
    place: Vec<Place>,
}

/// Reads saved places; a missing or unreadable file is no places.
pub fn read_places(path: &Path) -> Vec<Place> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    match toml::from_str::<PlacesFile>(&text) {
        Ok(file) => file.place,
        Err(err) => {
            // A hand edit gone wrong: moved aside whole, or the next save would write over it.
            let mut bad = path.as_os_str().to_owned();
            bad.push(config::PLACES_BAD_SUFFIX);
            let bad = PathBuf::from(bad);
            log::warn!("{}", crate::copy::places_unreadable(path, &bad, &err));
            let _ = std::fs::rename(path, &bad);
            Vec::new()
        }
    }
}

pub fn write_places(path: &Path, places: &[Place]) -> std::io::Result<()> {
    let file = PlacesFile {
        place: places.to_vec(),
    };
    let text = toml::to_string(&file).map_err(std::io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::instance::write_atomic(path, text)
}

/// Package names in what `pm list packages` printed.
pub fn packages(printed: &str) -> Vec<String> {
    const PREFIX: &str = "package:";
    let mut names: Vec<String> = printed
        .lines()
        .filter_map(|line| line.trim().strip_prefix(PREFIX))
        .filter(|name| !name.is_empty() && !name.contains(char::is_whitespace))
        .map(str::to_owned)
        .collect();
    names.sort();
    names
}

/// The key maps in `dir`, sorted.
pub(crate) fn keymap_files(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext == crate::profiles::MAP_EXTENSION)
        })
        .collect();
    paths.sort();
    paths
}

/// The macro files in `dir`, by name.
pub(crate) fn macro_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(config::MACRO_EXTENSION))
        .collect();
    names.sort();
    names
}

/// Where the emulator keeps files of its own (saved places, macros made without an instance).
fn home() -> Option<PathBuf> {
    instance::root()
        .ok()
        .and_then(|root| root.parent().map(Path::to_path_buf))
}

/// A file name the user typed, made safe to use inside a folder: no folders, no hidden files.
pub fn file_name(typed: &str, extension: &str) -> Option<String> {
    let name = typed.trim();
    let plain = !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' ' | '.'));
    plain.then(|| {
        if name.ends_with(extension) {
            name.to_owned()
        } else {
            format!("{name}{extension}")
        }
    })
}

#[derive(Default)]
struct Apps {
    install_path: String,
    packages: Vec<String>,
    /// The package whose uninstall waits for a second click.
    confirm_uninstall: Option<String>,
}

struct Location {
    latitude: String,
    longitude: String,
    link: String,
    place_name: String,
    places: Vec<Place>,
    gpx: String,
    route_kmh: f64,
    walk_bearing: f64,
    walk_kmh: f64,
}

struct Macros {
    dir: PathBuf,
    files: Vec<String>,
    selected: Option<String>,
    text: String,
    new_name: String,
    times: u32,
    recording: bool,
}

struct Capture {
    seconds: u32,
}

pub struct Gui {
    /// The app Android has in front, once the window has heard.
    pub foreground: Option<String>,
    controller: Arc<Controller>,
    notify: Arc<dyn Fn(Notice) + Send + Sync>,
    /// The instance this window belongs to, if it was started as one.
    instance: Option<String>,
    pub open: Option<Panel>,
    status: String,
    /// Files still to be added; `None` while no thread is adding.
    adding: Arc<Mutex<Option<VecDeque<PathBuf>>>>,
    /// The status as last shown and since when, so it can go away after a while.
    status_seen: std::cell::RefCell<(String, Instant)>,
    /// Frames the guest showed per second, as last counted.
    pub fps: Option<f64>,
    /// The frame rate of the slowest 1% of recent frames.
    pub low_fps: Option<f64>,
    /// The 1% low of the frames as Android handed them over, when `low_fps` is timed on screen.
    pub arrived_low_fps: Option<f64>,
    /// How busy the host GPU is, in percent, where the host says.
    pub gpu: Option<f64>,
    /// This process's CPU use (percent of one core) and memory, as last counted.
    pub cpu: Option<f64>,
    pub memory_bytes: Option<u64>,
    apps: Apps,
    location: Location,
    sensors: [f64; 3],
    macros: Macros,
    keymap_path: String,
    /// The folder of key maps per app, if this window follows the app in front.
    keymap_dir: Option<PathBuf>,
    /// The maps in `keymap_dir`, as last listed.
    keymap_files: Vec<PathBuf>,
    /// The key map in use now, if any.
    keymap_in_use: Option<PathBuf>,
    /// The name typed for a new layout.
    new_layout: String,
    capture: Capture,
    form: Option<Form>,
    save_as: String,
}

impl Gui {
    pub fn new(
        controller: Arc<Controller>,
        notify: Arc<dyn Fn(Notice) + Send + Sync>,
        instance: Option<String>,
        keymap: Option<&Path>,
    ) -> Self {
        let instance_dir = instance
            .as_deref()
            .and_then(|name| instance::dir(&instance::root().ok()?, name).ok());
        let macro_dir = instance_dir
            .or_else(home)
            .unwrap_or_default()
            .join(config::MACROS_DIR);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(recorder) = &controller.recorder {
            let tell = Arc::clone(&notify);
            recorder.on_problem(move |why| tell(Notice::Status(why)));
        }
        let places = home().map(|home| read_places(&home.join(config::PLACES_FILE)));
        Self {
            foreground: None,
            controller,
            notify,
            instance,
            open: None,
            status: String::new(),
            adding: Arc::default(),
            status_seen: std::cell::RefCell::new((String::new(), Instant::now())),
            fps: None,
            low_fps: None,
            arrived_low_fps: None,
            gpu: None,
            cpu: None,
            memory_bytes: None,
            apps: Apps::default(),
            location: Location {
                latitude: String::new(),
                longitude: String::new(),
                link: String::new(),
                place_name: String::new(),
                places: places.unwrap_or_default(),
                gpx: String::new(),
                route_kmh: ROUTE_DEFAULT_KMH,
                walk_bearing: 0.0,
                walk_kmh: ROUTE_DEFAULT_KMH,
            },
            sensors: [0.0; 3],
            macros: Macros {
                files: macro_files(&macro_dir),
                dir: macro_dir,
                selected: None,
                text: String::new(),
                new_name: String::new(),
                times: 1,
                recording: false,
            },
            keymap_path: keymap
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            keymap_dir: None,
            keymap_files: Vec::new(),
            keymap_in_use: keymap.map(Path::to_path_buf),
            new_layout: String::new(),
            capture: Capture {
                seconds: config::CAPTURE_DEFAULT_SECONDS,
            },
            form: None,
            save_as: String::new(),
        }
    }

    /// News for the controls from a thread that finished.
    pub fn notice(&mut self, notice: Notice) {
        match notice {
            Notice::Status(status) => self.status = status,
            Notice::Packages(packages) => {
                self.status = text::packages_listed(packages.len());
                self.apps.packages = packages;
            }
            _ => {}
        }
    }

    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
    }

    /// Runs a quick command now and shows what went wrong, if anything.
    fn run(&mut self, command: Command) {
        if let Err(why) = self.controller.execute(&command) {
            self.status = why;
        }
    }

    /// Runs a command on its own thread; `done` is shown when it worked.
    fn spawn(&mut self, command: Command, done: String) {
        let controller = Arc::clone(&self.controller);
        let notify = Arc::clone(&self.notify);
        self.status = text::WORKING.to_owned();
        let started = std::thread::Builder::new()
            .name(config::GUI_TASK_THREAD.into())
            .spawn(move || {
                let status = match controller.execute(&command) {
                    Ok(()) => done,
                    Err(why) => why,
                };
                notify(Notice::Status(status));
            });
        if let Err(err) = started {
            self.status = err.to_string();
        }
    }

    /// Installs or copies `paths`, after any already on their way, and says once how all went.
    pub fn add_files(&mut self, paths: Vec<PathBuf>) {
        self.status = text::WORKING.to_owned();
        let adding = Arc::clone(&self.adding);
        match &mut *lock(&adding) {
            Some(queue) => return queue.extend(paths),
            idle => *idle = Some(paths.into()),
        }
        let next = Arc::clone(&adding);
        self.guest(
            move |controller| {
                controller.add_files(std::iter::from_fn(|| {
                    let mut queue = lock(&next);
                    let path = queue.as_mut().and_then(VecDeque::pop_front);
                    if path.is_none() {
                        *queue = None;
                    }
                    path
                }))
            },
            Notice::Status,
        );
    }

    /// Runs `command` in the guest's shell on its own thread; `done` turns what it printed into
    /// news for the controls.
    fn shell(&mut self, command: String, done: impl FnOnce(String) -> Notice + Send + 'static) {
        self.guest(move |controller| controller.shell(&command), done);
    }

    fn guest(
        &mut self,
        run: impl FnOnce(&Controller) -> Result<String, String> + Send + 'static,
        done: impl FnOnce(String) -> Notice + Send + 'static,
    ) {
        let controller = Arc::clone(&self.controller);
        let notify = Arc::clone(&self.notify);
        self.status = text::WORKING.to_owned();
        let started = std::thread::Builder::new()
            .name(config::GUI_TASK_THREAD.into())
            .spawn(move || {
                notify(match run(&controller) {
                    Ok(printed) => done(printed),
                    Err(why) => Notice::Status(why),
                });
            });
        if let Err(err) = started {
            self.status = err.to_string();
        }
    }

    fn key(&mut self, code: u16) {
        self.run(Command::Key { code, down: None });
    }

    /// The toolbar down the window's right edge: the figures in a well, Android's keys three to a
    /// The figures: frame rate, its 1% lows, CPU, GPU and memory, in a sunken well.
    pub fn figures(&self, ui: &mut Ui) {
        let figures: Vec<(String, &str)> = [
            self.fps.map(|fps| (text::fps(fps), text::FPS_HINT)),
            self.low_fps
                .map(|low| (text::low_fps(low), text::LOW_FPS_HINT)),
            self.arrived_low_fps
                .map(|low| (text::arrived_low_fps(low), text::ARRIVED_LOW_FPS_HINT)),
            self.cpu.map(|cpu| (text::cpu(cpu), text::CPU_HINT)),
            self.gpu.map(|gpu| (text::gpu(gpu), text::GPU_BUSY_HINT)),
            self.memory_bytes
                .map(|bytes| (text::memory(bytes), text::MEMORY_HINT)),
        ]
        .into_iter()
        .flatten()
        .collect();
        style::figures(ui, &figures);
    }

    /// The side's head: the instance's name in gold capitals and, for an instance, Restart.
    pub fn header(&mut self, ui: &mut Ui, effects: &mut Vec<Effect>) {
        ui.horizontal(|ui| {
            style::inscription(
                ui,
                self.instance.as_deref().unwrap_or(text::NO_INSTANCE_NAME),
            );
            if self.instance.is_some() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let size = Vec2::splat(config::style::ICON_BUTTON);
                    if style::tool(ui, size, icons::REFRESH, text::RESTART, text::RESTART_HINT)
                        .clicked()
                    {
                        effects.push(Effect::Restart);
                    }
                });
            }
        });
    }

    /// Android's keys, one under the other in their groups, beside the picture.
    pub fn rail(&mut self, ui: &mut Ui, effects: &mut Vec<Effect>) {
        let mut pressed = None;
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = config::style::TOOL_GAP;
            let size = Vec2::new(ui.available_width(), config::style::TOOL_HEIGHT);
            for (index, group) in TOOLS.iter().enumerate() {
                if index > 0 {
                    ui.separator();
                }
                for &(icon, label, hint, tool) in group.iter() {
                    let (icon, label, hint) = match tool {
                        Tool::Pause if !hv::CAN_PAUSE => continue,
                        Tool::Pause if PAUSE.paused() => {
                            (icons::PLAY, text::CONTINUE, text::CONTINUE)
                        }
                        _ => (icon, label, hint),
                    };
                    if style::tool(ui, size, icon, label, hint).clicked() {
                        pressed = Some(tool);
                    }
                }
            }
        });
        match pressed {
            Some(Tool::Key(code)) => self.key(code),
            Some(Tool::Turn(clockwise)) => effects.push(Effect::Turn(clockwise)),
            Some(Tool::Screenshot) => self.screenshot(),
            Some(Tool::Copy) => self.copy(),
            Some(Tool::Paste) => effects.push(Effect::Paste),
            Some(Tool::Keyboard) => self.shell(ON_SCREEN_KEYBOARD_TOGGLE.to_owned(), |printed| {
                Notice::Status(
                    if printed.trim() == ON_SCREEN_KEYBOARD_SHOWN {
                        text::ON_SCREEN_KEYBOARD_ON
                    } else {
                        text::ON_SCREEN_KEYBOARD_OFF
                    }
                    .to_owned(),
                )
            }),
            Some(Tool::Pause) if PAUSE.paused() => {
                self.controller.resume();
            }
            // Off this thread: it first asks Android whether it has started.
            Some(Tool::Pause) => self.guest(
                |controller| controller.pause().map(|()| String::new()),
                Notice::Status,
            ),
            None => {}
        }
    }

    /// The panels, one icon each, at the window's outer edge: a click opens one, or closes it.
    pub fn dock(&mut self, ui: &mut Ui) {
        let mut chosen = None;
        ui.vertical_centered(|ui| {
            for (panel, label, icon) in PANELS {
                if style::dock(ui, icon, label, self.open == Some(panel)).clicked() {
                    chosen = Some(panel);
                }
            }
        });
        let Some(panel) = chosen else {
            return;
        };
        let open = self.open == Some(panel);
        self.open = (!open).then_some(panel);
        // The panel offers what it picks from, looked up as it opens.
        match self.open {
            Some(Panel::Settings) => self.load_settings(),
            Some(Panel::Apps) => self.list_apps(),
            Some(Panel::Keys) => self.list_keymaps(),
            _ => {}
        }
    }

    /// Figures, keys and panels together, for the toolbar laid over the picture in full screen.
    pub fn toolbar(&mut self, ui: &mut Ui, effects: &mut Vec<Effect>) {
        self.figures(ui);
        let half = (ui.available_width() - config::style::TOOL_GAP) / 2.0;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = config::style::TOOL_GAP;
            let column = egui::Layout::top_down(egui::Align::Center);
            ui.allocate_ui_with_layout(Vec2::new(half, 0.0), column, |ui| {
                ui.set_width(half);
                self.rail(ui, effects);
            });
            ui.allocate_ui_with_layout(Vec2::new(half, 0.0), column, |ui| {
                ui.set_width(half);
                self.dock(ui);
            });
        });
    }

    /// `STATUS_SHOWN`, or when there is nothing to say.
    pub fn status(&self) -> Option<(&str, std::time::Duration)> {
        let mut seen = self.status_seen.borrow_mut();
        if seen.0 != self.status {
            *seen = (self.status.clone(), Instant::now());
        }
        let reading = config::STATUS_SHOWN_PER_CHARACTER * self.status.chars().count() as u32;
        let left = if lock(&self.adding).is_some() {
            // Files on their way can take minutes: said until they are there.
            config::STATUS_SHOWN
        } else {
            (config::STATUS_SHOWN + reading).checked_sub(seen.1.elapsed())?
        };
        (!self.status.is_empty()).then_some((self.status.as_str(), left))
    }

    /// Types `clipboard` (the host's clipboard, if it held text) into the text field Android has
    /// open.
    pub fn paste(&mut self, clipboard: Option<String>) {
        match clipboard.as_deref().map(paste_command) {
            // As a script, since adbd logs a command line. What is printed never holds the text.
            Some(Ok(command)) => self.guest(
                move |controller| controller.shell_script(&command),
                |printed| {
                    let printed = printed.trim();
                    Notice::Status(if printed.is_empty() {
                        text::PASTED.to_owned()
                    } else {
                        printed.to_owned()
                    })
                },
            ),
            Some(Err(why)) => self.status = why.to_owned(),
            None => self.status = text::PASTE_EMPTY.to_owned(),
        }
    }

    /// Fetches the text on Android's clipboard for the window to put on the host's. Only ever on
    /// the player's press.
    pub fn copy(&mut self) {
        self.shell(CLIP_GET.to_owned(), |printed| match copied_text(&printed) {
            Ok(text) => Notice::Copied(text),
            Err(why) => Notice::Status(why),
        });
    }

    pub fn screenshot(&mut self) {
        let path = config::screenshot_path();
        match self.controller.screenshot(&path, Screen::save_picture) {
            Ok(()) => self.status = text::saved(&path),
            Err(why) => self.status = why,
        }
    }

    /// The open panel's controls.
    /// Returns how wide its content was laid out, which a test holds to the panel's width.
    pub fn panel(&mut self, ui: &mut Ui, effects: &mut Vec<Effect>) -> f32 {
        let Some(panel) = self.open else {
            return 0.0;
        };
        // Text fields beside a label or a button get what is left of the panel, not egui's
        // default width, which is wider than the panel can give.
        let room = ui.available_width() - config::PANEL_LABEL_ROOM;
        ui.spacing_mut().text_edit_width = room.max(config::PANEL_FIELD_MIN);
        // Settings keep Save at the panel's foot, below them as they scroll.
        if panel == Panel::Settings
            && let Some(form) = self.form.as_mut()
        {
            let saved = egui::Panel::bottom(crate::copy::SAVE_BAR_ID)
                .show(ui, |ui| form.save_bar(ui, true))
                .inner;
            if saved == Some(Action::Restart) {
                effects.push(Effect::Restart);
            }
        }
        let shown = egui::ScrollArea::vertical().show(ui, |ui| match panel {
            Panel::Apps => self.apps_panel(ui),
            Panel::Location => self.location_panel(ui),
            Panel::Sensors => self.sensors_panel(ui),
            Panel::Macros => self.macros_panel(ui),
            Panel::Keys => self.keys_panel(ui, effects),
            Panel::Capture => self.capture_panel(ui),
            Panel::Settings => self.settings_panel(ui, effects),
        });
        shown.content_size.x
    }

    fn apps_panel(&mut self, ui: &mut Ui) {
        ui.heading(text::APPS);
        ui.label(text::INSTALL_HINT);
        crate::style::path(
            ui,
            text::INSTALL_PATH_NAME,
            &mut self.apps.install_path,
            crate::style::Pick::File,
            text::INSTALL_PATH_HINT,
        );
        if ui.button(text::INSTALL).clicked() {
            let path = PathBuf::from(self.apps.install_path.trim());
            self.spawn(Command::Install(path), text::INSTALLED.to_owned());
        }
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button(text::LIST_APPS).clicked() {
                self.list_apps();
            }
            if ui
                .button(text::CLOSE_BACKGROUND)
                .on_hover_text(text::CLOSE_BACKGROUND_HINT)
                .clicked()
            {
                self.shell(KILL_BACKGROUND.to_owned(), |_| {
                    Notice::Status(text::BACKGROUND_CLOSED.to_owned())
                });
            }
        });
        // The app in front, as the window last heard, with what can be done to it.
        if let Some(package) = self.foreground.clone() {
            ui.separator();
            style::inscription(ui, text::IN_FRONT);
            self.package_row(ui, &package);
        }
        let packages = self.apps.packages.clone();
        for package in packages {
            ui.separator();
            self.package_row(ui, &package);
        }
    }

    /// An app's package name and its actions: open, force stop, render scale, clear, uninstall.
    fn package_row(&mut self, ui: &mut Ui, package: &str) {
        let package = package.to_owned();
        {
            ui.label(RichText::new(&package).monospace());
            ui.horizontal_wrapped(|ui| {
                let quoted = adb::quote(&package);
                if ui.button(text::OPEN).clicked() {
                    self.shell(
                        format!("{} {quoted} {}", LAUNCH_PREFIX, LAUNCH_SUFFIX),
                        |_| Notice::Status(String::new()),
                    );
                }
                if ui.button(text::FORCE_STOP).clicked() {
                    let done = text::stopped(&package);
                    self.shell(format!("{} {quoted}", FORCE_STOP), move |_| {
                        Notice::Status(done)
                    });
                }
                ui.label(text::RENDER_SCALE)
                    .on_hover_text(text::RENDER_SCALE_HINT);
                for scale in config::RENDER_SCALES {
                    if ui.button(text::render_scale(scale)).clicked() {
                        let share = if scale >= 1.0 {
                            GAME_DOWNSCALE_OFF.to_owned()
                        } else {
                            scale.to_string()
                        };
                        let done = text::render_scale_set(&package, scale);
                        self.shell(
                            format!("{GAME_DOWNSCALE} {share} {quoted} && {FORCE_STOP} {quoted}"),
                            move |printed| {
                                let printed = printed.trim();
                                Notice::Status(if printed.is_empty() {
                                    done
                                } else {
                                    printed.to_owned()
                                })
                            },
                        );
                    }
                }
                if ui.button(text::CLEAR_DATA).clicked() {
                    self.shell(format!("{} {quoted}", CLEAR_DATA), |printed| {
                        Notice::Status(printed.trim().to_owned())
                    });
                }
                let confirming = self.apps.confirm_uninstall.as_deref() == Some(&package);
                let label = if confirming {
                    text::UNINSTALL_SURE
                } else {
                    text::UNINSTALL
                };
                if ui.button(label).clicked() {
                    if confirming {
                        self.apps.confirm_uninstall = None;
                        self.apps.packages.retain(|name| *name != package);
                        self.shell(format!("{} {quoted}", UNINSTALL), |printed| {
                            Notice::Status(printed.trim().to_owned())
                        });
                    } else {
                        self.apps.confirm_uninstall = Some(package.clone());
                    }
                }
            });
        }
    }

    fn list_apps(&mut self) {
        self.shell(LIST_PACKAGES.to_owned(), |printed| {
            Notice::Packages(packages(&printed))
        });
    }

    fn list_keymaps(&mut self) {
        self.keymap_files = self
            .keymap_dir
            .as_deref()
            .map(keymap_files)
            .unwrap_or_default();
    }

    fn location_panel(&mut self, ui: &mut Ui) {
        let location = &mut self.location;
        ui.heading(text::LOCATION);
        ui.label(text::LOCATION_HINT);
        let mut command = None;
        egui::Grid::new("coordinates")
            .num_columns(2)
            .show(ui, |ui| {
                ui.label(text::LATITUDE);
                ui.text_edit_singleline(&mut location.latitude)
                    .accessible_name(text::LATITUDE);
                ui.end_row();
                ui.label(text::LONGITUDE);
                ui.text_edit_singleline(&mut location.longitude)
                    .accessible_name(text::LONGITUDE);
                ui.end_row();
            });
        if ui.button(text::SET_LOCATION).clicked() {
            let line = format!(
                "{} {} {}",
                crate::ctl::WORD_LOCATION,
                location.latitude.trim(),
                location.longitude.trim()
            );
            command = Some(crate::ctl::parse(&line).ok_or(text::BAD_COORDINATES));
        }
        ui.add(
            egui::TextEdit::singleline(&mut location.link)
                .hint_text(text::MAP_LINK_HINT)
                .desired_width(f32::INFINITY),
        )
        .accessible_name(text::MAP_LINK_NAME);
        if ui.button(text::SET_FROM_LINK).clicked() {
            let line = format!("{} {}", crate::ctl::WORD_LOCATION, location.link.trim());
            command = Some(crate::ctl::parse(&line).ok_or(text::BAD_LINK));
        }
        ui.separator();
        ui.label(text::SAVED_PLACES);
        let mut remove = None;
        for (index, place) in location.places.iter().enumerate() {
            ui.horizontal(|ui| {
                if ui.button(&place.name).clicked() {
                    command = Some(Ok(Command::Location {
                        latitude: place.latitude,
                        longitude: place.longitude,
                        altitude: 0.0,
                    }));
                }
                if ui.small_button(text::FORGET).clicked() {
                    remove = Some(index);
                }
            });
        }
        let mut changed = false;
        if let Some(index) = remove {
            location.places.remove(index);
            changed = true;
        }
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut location.place_name)
                .accessible_name(text::PLACE_NAME);
            let coordinates = (
                location.latitude.trim().parse::<f64>(),
                location.longitude.trim().parse::<f64>(),
            );
            if ui.button(text::SAVE_PLACE).clicked()
                && let (Ok(latitude), Ok(longitude)) = coordinates
                && !location.place_name.trim().is_empty()
            {
                location.places.push(Place {
                    name: location.place_name.trim().to_owned(),
                    latitude,
                    longitude,
                });
                location.place_name.clear();
                changed = true;
            }
        });
        if changed && let Some(home) = home() {
            let saved = write_places(&home.join(config::PLACES_FILE), &location.places);
            if let Err(err) = saved {
                self.status = err.to_string();
            }
        }
        ui.separator();
        ui.label(text::ROUTE);
        crate::style::path(
            ui,
            text::ROUTE,
            &mut location.gpx,
            crate::style::Pick::File,
            text::GPX_HINT,
        );
        ui.add(egui::Slider::new(&mut location.route_kmh, config::KMH_RANGE).text(text::KMH));
        if ui.button(text::FOLLOW_ROUTE).clicked() {
            command = Some(Ok(Command::Route {
                path: PathBuf::from(location.gpx.trim()),
                km_per_hour: location.route_kmh,
            }));
        }
        ui.separator();
        ui.label(text::WALK);
        ui.add(
            egui::Slider::new(&mut location.walk_bearing, config::BEARING_RANGE)
                .text(text::BEARING),
        );
        ui.add(egui::Slider::new(&mut location.walk_kmh, config::KMH_RANGE).text(text::KMH));
        ui.horizontal(|ui| {
            if ui.button(text::WALK_START).clicked() {
                command = Some(Ok(Command::Walk(Some((
                    location.walk_bearing,
                    location.walk_kmh,
                )))));
            }
            if ui.button(text::WALK_STOP).clicked() {
                command = Some(Ok(Command::Walk(None)));
            }
        });
        match command {
            Some(Ok(command)) => {
                let slow = matches!(command, Command::Route { .. });
                if slow {
                    self.spawn(command, text::ROUTE_DONE.to_owned());
                } else {
                    self.run(command);
                }
            }
            Some(Err(why)) => self.status = why.to_owned(),
            None => {}
        }
    }

    fn sensors_panel(&mut self, ui: &mut Ui) {
        ui.heading(text::SENSORS);
        ui.label(text::SENSORS_HINT);
        let mut changed = false;
        for (value, label) in self.sensors.iter_mut().zip(text::AXES) {
            changed |= ui
                .add(egui::Slider::new(value, config::DEGREES_RANGE).text(label))
                .changed();
        }
        ui.horizontal_wrapped(|ui| {
            for (pose, name) in DEVICE_POSES.iter().zip(text::POSES) {
                if ui.button(name).clicked() {
                    self.sensors = *pose;
                    changed = true;
                }
            }
        });
        if changed {
            self.run(Command::Rotate(self.sensors));
        }
        if ui.button(text::SHAKE).clicked() {
            self.run(Command::Shake);
        }
    }

    fn macros_panel(&mut self, ui: &mut Ui) {
        ui.heading(text::MACROS);
        ui.label(text::macros_hint(&self.macros.dir));
        let mut open = None;
        for name in &self.macros.files {
            let selected = self.macros.selected.as_deref() == Some(name);
            if ui.selectable_label(selected, name).clicked() {
                open = Some(name.clone());
            }
        }
        if let Some(name) = open {
            self.macros.text =
                std::fs::read_to_string(self.macros.dir.join(&name)).unwrap_or_default();
            self.macros.selected = Some(name);
        }
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut self.macros.new_name)
                .accessible_name(text::MACRO_NAME);
            if ui.button(text::NEW_MACRO).clicked() {
                match file_name(&self.macros.new_name, config::MACRO_EXTENSION) {
                    Some(name) => {
                        self.macros.selected = Some(name);
                        self.macros.text = text::NEW_MACRO_TEMPLATE.to_owned();
                        self.macros.new_name.clear();
                    }
                    None => self.status = text::BAD_FILE_NAME.to_owned(),
                }
            }
        });
        let Some(name) = self.macros.selected.clone() else {
            return;
        };
        let path = self.macros.dir.join(&name);
        ui.separator();
        ui.label(RichText::new(&name).strong());
        ui.add(
            egui::TextEdit::multiline(&mut self.macros.text)
                .code_editor()
                .desired_rows(config::MACRO_EDITOR_ROWS)
                .desired_width(f32::INFINITY),
        )
        .accessible_name(text::MACRO_TEXT_NAME);
        ui.horizontal_wrapped(|ui| {
            if ui.button(text::SAVE).clicked() {
                let saved = std::fs::create_dir_all(&self.macros.dir)
                    .and_then(|()| std::fs::write(&path, &self.macros.text));
                self.status = match saved {
                    Ok(()) => text::saved(&path),
                    Err(err) => err.to_string(),
                };
                self.macros.files = macro_files(&self.macros.dir);
            }
            ui.add(egui::DragValue::new(&mut self.macros.times).range(config::MACRO_TIMES_RANGE))
                .accessible_name(text::TIMES);
            if ui.button(text::PLAY).clicked() {
                let command = Command::Run {
                    path: path.clone(),
                    times: self.macros.times,
                };
                self.spawn(command, text::MACRO_DONE.to_owned());
            }
            if ui.button(text::CANCEL).clicked() {
                self.run(Command::Cancel);
            }
        });
        ui.horizontal(|ui| {
            if !self.macros.recording && ui.button(text::RECORD).clicked() {
                let made = std::fs::create_dir_all(&self.macros.dir);
                match made {
                    Ok(()) => {
                        self.run(Command::Record(path.clone()));
                        self.macros.recording = true;
                        self.status = text::RECORDING.to_owned();
                    }
                    Err(err) => self.status = err.to_string(),
                }
            }
            if self.macros.recording && ui.button(text::STOP_RECORDING).clicked() {
                self.run(Command::RecordStop);
                self.macros.recording = false;
                self.macros.text = std::fs::read_to_string(&path).unwrap_or_default();
                self.macros.files = macro_files(&self.macros.dir);
            }
        });
    }

    fn keys_panel(&mut self, ui: &mut Ui, effects: &mut Vec<Effect>) {
        ui.heading(text::KEYS);
        ui.label(text::KEYS_HINT);
        ui.label(match &self.keymap_in_use {
            Some(path) => text::keymap_shown_in_use(&keymap_name(path)),
            None => text::NO_KEYMAP_IN_USE.to_owned(),
        });
        if !self.keymap_files.is_empty() {
            ui.separator();
            ui.label(text::KEYMAPS_SAVED);
            for path in self.keymap_files.clone() {
                let in_use = self.keymap_in_use.as_ref() == Some(&path);
                let row = ui
                    .selectable_label(in_use, keymap_name(&path))
                    .on_hover_text(text::KEYMAP_PICK_HINT);
                if row.clicked() {
                    self.keymap_path = path.display().to_string();
                    effects.push(Effect::LoadKeymap(Some(path)));
                }
            }
        }
        ui.separator();
        crate::style::path(
            ui,
            text::KEYMAP_FILE,
            &mut self.keymap_path,
            crate::style::Pick::File,
            text::KEYMAP_PATH_HINT,
        );
        ui.horizontal_wrapped(|ui| {
            if ui.button(text::USE_KEYMAP).clicked() {
                let path = self.keymap_path.trim();
                effects.push(Effect::LoadKeymap(
                    (!path.is_empty()).then(|| PathBuf::from(path)),
                ));
            }
            if ui.button(text::NO_KEYMAP).clicked() {
                effects.push(Effect::LoadKeymap(None));
            }
            if ui.button(text::EDIT_KEYMAP).clicked() {
                effects.push(Effect::EditKeymap);
            }
        });
        if self.keymap_dir.is_some() {
            ui.separator();
            ui.label(text::LAYOUTS_HINT);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_layout)
                        .hint_text(text::LAYOUT_NAME_HINT),
                )
                .accessible_name(text::LAYOUT_NAME);
                if ui.button(text::NEW_LAYOUT).clicked() {
                    effects.push(Effect::NewLayout(self.new_layout.trim().to_owned()));
                    self.new_layout.clear();
                }
            });
        }
    }

    /// The key map file the panel names.
    pub fn keymap_path(&self) -> &str {
        self.keymap_path.trim()
    }

    pub fn set_keymap_path(&mut self, path: &Path) {
        self.keymap_path = path.display().to_string();
    }

    /// The folder of key maps per app, listed in the keys panel.
    pub fn set_keymap_dir(&mut self, dir: Option<PathBuf>) {
        self.keymap_dir = dir;
    }

    /// The key map now in use, or none; one in use is also the one the panel edits.
    pub fn set_keymap_in_use(&mut self, path: Option<&Path>) {
        if let Some(path) = path {
            self.set_keymap_path(path);
        }
        self.keymap_in_use = path.map(Path::to_path_buf);
        // A map just made (a new layout) shows up in the list at once.
        self.list_keymaps();
    }

    fn capture_panel(&mut self, ui: &mut Ui) {
        ui.heading(text::CAPTURE);
        if ui.button(text::SCREENSHOT).clicked() {
            self.screenshot();
        }
        ui.separator();
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if self.videos(ui) {
            return;
        }
        self.screen_recording(ui);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn videos(&mut self, ui: &mut Ui) -> bool {
        let Some(recorder) = self.controller.recorder.clone() else {
            return false;
        };
        if recorder.recording() {
            if ui.button(text::RECORD_STOP).clicked() {
                let done = text::saved(&recorder.path());
                self.spawn(Command::Video(None), done);
            }
        } else if ui.button(text::RECORD_GAME).clicked() {
            let command = Command::Video(Some(config::recording_path()));
            self.spawn(command, text::RECORD_UNDERWAY.to_owned());
        }
        ui.separator();
        let mut replay = recorder.replay();
        if ui.checkbox(&mut replay, text::RECORD_REPLAY).changed() {
            self.spawn(Command::Replay(replay), String::new());
        }
        let clip = egui::Button::new(text::RECORD_CLIP);
        if ui.add_enabled(recorder.replay(), clip).clicked() {
            let path = config::recording_path();
            let done = text::saved(&path);
            self.spawn(Command::Clip(path), done);
        }
        ui.label(text::RECORD_GAME_HINT);
        true
    }

    /// Android's own recorder, where the host makes no videos of its own.
    fn screen_recording(&mut self, ui: &mut Ui) {
        ui.add(
            egui::Slider::new(&mut self.capture.seconds, config::CAPTURE_SECONDS_RANGE)
                .text(text::SECONDS),
        );
        if ui.button(text::RECORD_SCREEN).clicked() {
            let path = config::recording_path();
            let done = text::saved(&path);
            let command = Command::Screenrecord {
                path,
                duration: std::time::Duration::from_secs(self.capture.seconds.into()),
            };
            self.spawn(command, done);
        }
        ui.label(text::RECORD_HINT);
        ui.label(text::RECORD_NEEDS_MAC);
    }

    fn settings_panel(&mut self, ui: &mut Ui, effects: &mut Vec<Effect>) {
        ui.heading(text::SETTINGS);
        if self.instance.is_none() {
            ui.label(text::NOT_AN_INSTANCE);
            ui.add(
                egui::TextEdit::singleline(&mut self.save_as)
                    .hint_text(text::NAME)
                    .desired_width(f32::INFINITY),
            )
            .accessible_name(text::NAME);
            if ui.button(text::SAVE_AS_INSTANCE).clicked() {
                self.status = save_as_instance(self.save_as.trim());
            }
            return;
        }
        let Some(form) = self.form.as_mut() else {
            if ui.button(text::RELOAD).clicked() {
                self.load_settings();
            }
            return;
        };
        match form.show(ui) {
            Some(Action::Restart) => effects.push(Effect::Restart),
            Some(Action::FactoryReset) => effects.push(Effect::FactoryReset),
            None => {}
        }
    }

    fn load_settings(&mut self) {
        let Some(name) = self.instance.clone() else {
            return;
        };
        match Form::open(&name) {
            Ok(form) => self.form = Some(form),
            Err(why) => self.status = why,
        }
    }
}

/// How a key map is named in the keys panel: the app's package name for a map per app, with
/// the layout's name after it for a layout.
fn keymap_name(path: &Path) -> String {
    match crate::profiles::layout_of(path) {
        Some((package, Some(layout))) => text::layout_row(package, layout),
        Some((package, None)) => package.to_owned(),
        None => path.display().to_string(),
    }
}

/// The guest command that puts `clipboard` into the focused text field. One line of plain ASCII
/// is typed, which leaves Android's clipboard alone; anything else is put there and pasted.
fn paste_command(clipboard: &str) -> Result<String, String> {
    if clipboard.trim().is_empty() {
        return Err(text::PASTE_EMPTY.to_owned());
    }
    if clipboard.len() > config::PASTE_MAX_BYTES {
        return Err(text::paste_too_long(config::PASTE_MAX_BYTES));
    }
    let line = clipboard.trim();
    if line.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
        Ok(type_command(line))
    } else {
        Ok(clip_command(clipboard))
    }
}

/// `input text` types only characters a keyboard has and turns `%s` into a space, so each `%s` is
/// sent as a `%` ending one command and an `s` starting the next.
fn type_command(line: &str) -> String {
    let parts: Vec<&str> = line.split("%s").collect();
    let last = parts.len() - 1;
    parts
        .iter()
        .enumerate()
        .map(|(i, part)| {
            let start = if i == 0 { "" } else { "s" };
            let end = if i == last { "" } else { "%" };
            format!(
                "{PASTE_PREFIX} {}",
                adb::quote(&format!("{start}{part}{end}"))
            )
        })
        .collect::<Vec<_>>()
        .join(" && ")
}

/// Sets Android's clipboard and presses Paste. The text goes as the parcel's bytes written as
/// numbers, so the guest's shell never reads any of it.
fn clip_command(clipboard: &str) -> String {
    let mut bytes = clipboard
        .replace("\r\n", "\n")
        .replace('\0', "")
        .into_bytes();
    let length = bytes.len();
    // A parcel string ends in a NUL and is padded to whole words.
    bytes.resize((length / 4 + 1) * 4, 0);
    let words: String = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| format!(" i32 {}", i32::from_le_bytes(*word)))
        .collect();
    let failed = adb::quote(text::PASTE_FAILED);
    format!(
        "case \"$({CLIP_SET_HEAD} i32 {length}{words} {CLIP_SET_TAIL} 2>&1)\" in \
         *'{CLIP_SET_OK}'*) {PASTE_KEY};; *) echo {failed};; esac"
    )
}

/// The words of a `service call` reply, or none if it is not a whole one. The column of
/// characters beside them, which holds the text, is never read.
fn parcel_words(printed: &str) -> Option<Vec<u32>> {
    let body = printed
        .trim_end()
        .strip_prefix(CLIP_REPLY_HEAD)?
        .strip_suffix(')')?;
    let mut words = Vec::new();
    for line in body.lines() {
        let mut line = line.split('\'').next()?.trim();
        if line.starts_with("0x") {
            line = line.split_once(':')?.1;
        }
        for word in line.split_whitespace() {
            if word.len() != 8 {
                return None;
            }
            words.push(u32::from_str_radix(word, 16).ok()?);
        }
    }
    Some(words)
}

/// A parcel from the guest, read in order. Nothing it says about lengths is believed.
struct Parcel(std::vec::IntoIter<u32>);

impl Parcel {
    fn int(&mut self) -> Option<i32> {
        self.0.next().map(|word| word as i32)
    }

    /// The next `length` bytes, which fill whole words.
    fn bytes(&mut self, length: usize) -> Option<Vec<u8>> {
        let words = length.div_ceil(4);
        if words > self.0.len() {
            return None;
        }
        let mut bytes: Vec<u8> = self
            .0
            .by_ref()
            .take(words)
            .flat_map(u32::to_le_bytes)
            .collect();
        bytes.truncate(length);
        Some(bytes)
    }

    /// A length, where -1 stands for none.
    fn length(&mut self) -> Option<Option<usize>> {
        match self.int()? {
            -1 => Some(None),
            length => usize::try_from(length).ok().map(Some),
        }
    }

    /// A `String8`: its bytes, a NUL, then padding.
    fn string8(&mut self, length: usize) -> Option<String> {
        let mut bytes = self.bytes(length.checked_add(1)?)?;
        (bytes.pop()? == 0).then_some(())?;
        String::from_utf8(bytes).ok()
    }

    /// Steps over a bundle: its length, then if it has anything in it, a magic word, that many
    /// bytes and one more word.
    fn bundle(&mut self) -> Option<()> {
        if let Some(length @ 1..) = self.length()? {
            self.int()?;
            self.bytes(length)?;
            self.int()?;
        }
        Some(())
    }
}

/// Why a reply holds no text for this computer.
#[derive(Debug, PartialEq)]
enum NoText {
    Empty,
    NotText,
    TooLong,
}

/// The first item's text in the `ClipData` of a `getPrimaryClip` reply, as Android 17 parcels it.
/// The outer `None` is a reply that is anything else.
fn clip_text(printed: &str) -> Option<Result<String, NoText>> {
    let mut parcel = Parcel(parcel_words(printed)?.into_iter());
    // No exception, then whether there is a clip.
    (parcel.int()? == 0).then_some(())?;
    match parcel.int()? {
        0 => return Some(Err(NoText::Empty)),
        1 => {}
        _ => return None,
    }
    // The description: label, MIME types, extras, time, styled, classification and its scores.
    let kind = parcel.int()?;
    if let Some(length) = parcel.length()? {
        // A styled label has spans after it, which are not read.
        (kind == 1).then_some(())?;
        parcel.string8(length)?;
    }
    for _ in 0..parcel.length()?.unwrap_or(0) {
        if let Some(length) = parcel.length()? {
            // UTF-16 and its NUL.
            parcel.bytes(length.checked_add(1)?.checked_mul(2)?)?;
        }
    }
    parcel.bundle()?;
    parcel.bytes(CLIP_DESCRIPTION_FIXED)?;
    parcel.bundle()?;
    // No icon, at least one item, and the kind of its text.
    (parcel.int()? == 0 && parcel.int()? > 0).then_some(())?;
    matches!(parcel.int()?, 0 | 1).then_some(())?;
    let Some(length) = parcel.length()? else {
        return Some(Err(NoText::NotText));
    };
    if length > config::PASTE_MAX_BYTES {
        return Some(Err(NoText::TooLong));
    }
    let text = parcel.string8(length)?.replace('\0', "");
    Some(if text.is_empty() {
        Err(NoText::Empty)
    } else {
        Ok(text)
    })
}

/// The text to put on the host's clipboard, or what to tell the player instead.
fn copied_text(printed: &str) -> Result<String, String> {
    match clip_text(printed) {
        Some(Ok(text)) => Ok(text),
        Some(Err(NoText::Empty)) => Err(text::COPY_EMPTY.to_owned()),
        Some(Err(NoText::NotText)) => Err(text::COPY_NOT_TEXT.to_owned()),
        Some(Err(NoText::TooLong)) => Err(text::copy_too_long(config::PASTE_MAX_BYTES)),
        None => Err(text::COPY_UNREADABLE.to_owned()),
    }
}

/// Makes an instance of the options this emulator was started with, so its settings can be
/// changed in the panel. The new instance has its own, new Android data.
fn save_as_instance(name: &str) -> String {
    let own = ["--data-dir", "--ctl"];
    let mut args = Vec::new();
    let mut given = std::env::args().skip(1);
    while let Some(arg) = given.next() {
        let option = arg
            .split_once('=')
            .map_or(arg.as_str(), |(option, _)| option);
        if own.contains(&option) {
            if !arg.contains('=') {
                given.next();
            }
            continue;
        }
        args.push(arg);
    }
    let made = instance::root().and_then(|root| {
        let cwd = std::env::current_dir()?;
        instance::create(&root, name, &args, &cwd)
    });
    match made {
        Ok(()) => text::instance_made(name),
        Err(err) => err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use egui_kittest::kittest::Queryable;

    use super::*;

    /// A controller with a keyboard and touchscreen, recording the input it is given into `macro_file`.
    fn recording_controller(macro_file: &Path) -> Arc<Controller> {
        use devices::virtio::input::Input;
        let (_keyboard, keys) = Input::new(crate::input::keyboard());
        let controller = Controller {
            keyboard: Some(keys),
            ..Controller::default()
        };
        controller
            .execute(&Command::Record(macro_file.to_owned()))
            .unwrap();
        Arc::new(controller)
    }

    #[test]
    fn a_drop_ends_in_one_status_that_names_the_failures() {
        let (sender, said) = std::sync::mpsc::channel();
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(move |notice| {
            let _ = sender.send(notice);
        });
        let mut gui = Gui::new(Arc::new(Controller::default()), notify, None, None);
        gui.add_files(vec!["a.jpg".into(), "b.apk".into()]);
        gui.notice(said.recv().unwrap());
        assert_ne!(gui.status, text::WORKING);
        assert!(
            gui.status.contains(crate::copy::ADD_NO_ADB),
            "{}",
            gui.status
        );
        // Said for as long as files are on their way, however long that is.
        let long_ago = Instant::now()
            .checked_sub(std::time::Duration::from_secs(600))
            .unwrap();
        *gui.status_seen.borrow_mut() = (gui.status.clone(), long_ago);
        assert!(gui.status().is_none());
        *lock(&gui.adding) = Some(VecDeque::new());
        assert!(gui.status().is_some());
        *lock(&gui.adding) = None;
        // The thread is done, so the next drop starts one of its own.
        gui.add_files(vec!["c.jpg".into()]);
        gui.notice(said.recv().unwrap());
        assert!(gui.status.starts_with("c.jpg"), "{}", gui.status);
    }

    #[test]
    fn toolbar_buttons_press_androids_buttons() {
        let dir = std::env::temp_dir().join(format!("proteus-gui-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let recorded = dir.join("toolbar.txt");
        let controller = recording_controller(&recorded);
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        let gui = Gui::new(Arc::clone(&controller), notify, None, None);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(200.0, 800.0))
            .build_ui_state(
                |ui, gui: &mut Gui| {
                    let mut effects = Vec::new();
                    gui.toolbar(ui, &mut effects);
                },
                gui,
            );
        for label in [
            text::BACK,
            text::HOME,
            text::RECENTS,
            text::POWER,
            text::VOLUME_UP,
        ] {
            harness.get_by_label(label).click();
            harness.run();
        }
        controller.execute(&Command::RecordStop).unwrap();
        let lines: Vec<String> = std::fs::read_to_string(&recorded)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("key"))
            .map(str::to_owned)
            .collect();
        let expected: Vec<String> = [
            KEY_BACK,
            KEY_HOMEPAGE,
            KEY_APPSELECT,
            KEY_POWER,
            KEY_VOLUMEUP,
        ]
        .iter()
        .map(|code| format!("key {code}"))
        .collect();
        assert_eq!(lines, expected);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn panels_open_from_the_toolbar_and_report_what_went_wrong() {
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        let gui = Gui::new(Arc::new(Controller::default()), notify, None, None);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(600.0, 900.0))
            .build_ui_state(
                |ui, gui: &mut Gui| {
                    let mut effects = Vec::new();
                    gui.toolbar(ui, &mut effects);
                    gui.panel(ui, &mut effects);
                },
                gui,
            );
        harness.get_by_label(text::SENSORS).click();
        harness.run();
        assert_eq!(harness.state().open, Some(Panel::Sensors));
        harness.get_by_label(text::SHAKE).click();
        harness.run();
        // No motion sensors in this controller: the panel says so instead of failing quietly.
        assert!(harness.state().status().is_some());
        harness.get_by_label(text::LOCATION).click();
        harness.run();
        assert_eq!(harness.state().open, Some(Panel::Location));
        harness.get_by_label(text::SET_LOCATION).click();
        harness.run();
        assert_eq!(
            harness.state().status().map(|(s, _)| s),
            Some(text::BAD_COORDINATES)
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn the_capture_panel_offers_videos_and_the_last_seconds() {
        let screen = Arc::new(crate::frames::Screen::default());
        let controller = Controller {
            recorder: Some(crate::record::Recorder::new(&screen, None).unwrap()),
            ..Controller::default()
        };
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        let mut gui = Gui::new(Arc::new(controller), notify, None, None);
        gui.open = Some(Panel::Capture);
        let mut harness = harness(gui);
        harness.run();
        harness.get_by_label(text::RECORD_GAME);
        harness.get_by_label(text::RECORD_REPLAY);
        harness.get_by_label(text::RECORD_CLIP);
        assert!(harness.query_by_label(text::RECORD_SCREEN).is_none());
        crate::style::review(&mut harness, "capture");
    }

    fn harness(gui: Gui) -> egui_kittest::Harness<'static, Gui> {
        egui_kittest::Harness::builder()
            .with_size(egui::vec2(700.0, 1000.0))
            .build_ui_state(
                |ui, gui: &mut Gui| {
                    let mut effects = Vec::new();
                    gui.toolbar(ui, &mut effects);
                    gui.panel(ui, &mut effects);
                },
                gui,
            )
    }

    #[test]
    fn a_macro_is_made_saved_and_played_from_its_panel() {
        let dir = std::env::temp_dir().join(format!("proteus-gui-macro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let recorded = dir.join("played.txt");
        std::fs::create_dir_all(&dir).unwrap();
        let controller = recording_controller(&recorded);
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        let mut gui = Gui::new(Arc::clone(&controller), notify, None, None);
        gui.macros.dir = dir.join("macros");
        let mut harness = harness(gui);
        harness.get_by_label(text::MACROS).click();
        harness.run();
        harness.state_mut().macros.new_name = "back twice".to_owned();
        harness.run();
        harness.get_by_label(text::NEW_MACRO).click();
        harness.run();
        harness.state_mut().macros.text = format!("key {KEY_BACK}\nwait 1\nkey {KEY_BACK}\n");
        harness.get_by_label(text::SAVE).click();
        harness.run();
        let saved = dir.join("macros").join("back twice.txt");
        assert!(saved.is_file(), "{:?}", harness.state().status());
        assert_eq!(harness.state().macros.files, ["back twice.txt"]);
        // Played on its own thread; wait for the keys to arrive.
        harness.get_by_label(text::PLAY).click();
        harness.run();
        let keys = || {
            std::fs::read_to_string(&recorded)
                .map(|text| text.matches(&format!("key {KEY_BACK}")).count())
                .unwrap_or(0)
        };
        std::thread::sleep(std::time::Duration::from_secs(1));
        controller.execute(&Command::RecordStop).unwrap();
        assert_eq!(keys(), 2, "{:?}", harness.state().status());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_other_panels_open_and_answer() {
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        let gui = Gui::new(Arc::new(Controller::default()), notify, None, None);
        let mut harness = harness(gui);
        for (panel, label, _) in PANELS {
            harness.get_by_label(label).click();
            harness.run();
            assert_eq!(harness.state().open, Some(panel), "{label}");
        }
        // Settings of an emulator started without an instance offer to make one.
        assert!(harness.query_by_label(text::SAVE_AS_INSTANCE).is_some());
        harness.get_by_label(text::KEYS).click();
        harness.run();
        harness.get_by_label(text::EDIT_KEYMAP).click();
        harness.run();
        harness.get_by_label(text::CAPTURE).click();
        harness.run();
        harness.get_by_label(text::RECORD_SCREEN).click();
        harness.run();
        harness.get_by_label(text::APPS).click();
        harness.run();
        harness.get_by_label(text::INSTALL).click();
        harness.run();
    }

    #[test]
    fn the_keys_panel_lists_the_maps_per_app_and_a_click_uses_one() {
        let dir = std::env::temp_dir().join(format!("proteus-keys-panel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("com.game.toml"), "").unwrap();
        std::fs::write(dir.join("notes.txt"), "").unwrap();
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        let mut gui = Gui::new(Arc::new(Controller::default()), notify, None, None);
        gui.set_keymap_dir(Some(dir.clone()));
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(700.0, 1000.0))
            .build_ui_state(
                |ui, (gui, effects): &mut (Gui, Vec<Effect>)| {
                    gui.toolbar(ui, effects);
                    gui.panel(ui, effects);
                },
                (gui, Vec::new()),
            );
        harness.get_by_label(text::KEYS).click();
        harness.run();
        assert!(harness.query_by_label("notes").is_none());
        harness.get_by_label("com.game").click();
        harness.run();
        let wanted = dir.join("com.game.toml");
        assert!(
            harness
                .state()
                .1
                .iter()
                .any(|effect| matches!(effect, Effect::LoadKeymap(Some(path)) if *path == wanted))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_panel_fits_its_width() {
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        let mut gui = Gui::new(Arc::new(Controller::default()), notify, None, None);
        gui.location.places.push(Place {
            name: "A rather long place name".into(),
            latitude: 1.0,
            longitude: 2.0,
        });
        gui.macros.selected = Some("m.txt".into());
        for (panel, label, _) in PANELS {
            gui.open = Some(panel);
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1200.0, 1200.0))
                .build_ui_state(
                    |ui, state: &mut (Gui, f32, f32)| {
                        let (gui, inner, content) = state;
                        egui::Panel::right("panel")
                            .resizable(false)
                            .exact_size(config::PANEL_WIDTH)
                            .show(ui, |ui| {
                                *inner = ui.available_width();
                                *content = gui.panel(ui, &mut Vec::new());
                            });
                    },
                    (gui, 0.0, 0.0),
                );
            // Laid out in the windows' theme: its fonts and padding decide what fits.
            crate::style::apply(&harness.ctx);
            harness.run();
            let (_, inner, content) = harness.state();
            assert!(content <= inner, "{label}: {content} wider than {inner}");
            gui = harness.into_state().0;
        }
    }

    #[test]
    #[ignore = "renders review images; needs a GPU and PROTEUS_UI_REVIEW"]
    fn review_toolbar_and_panels() {
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        // Review data, for the picture only: an instance's name and an app in front.
        let mut gui = Gui::new(
            Arc::new(Controller::default()),
            notify,
            Some("android".to_owned()),
            None,
        );
        gui.fps = Some(60.0);
        gui.foreground = Some("com.android.settings".to_owned());
        for (panel, label, _) in PANELS {
            gui.open = Some(panel);
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(
                    config::PANEL_WIDTH + config::TOOLBAR_WIDTH + 360.0,
                    900.0,
                ))
                .build_ui_state(
                    |ui, gui: &mut Gui| {
                        // As the window lays it out, the picture's room left black.
                        let mut effects = Vec::new();
                        crate::window::toolbar_panel(ui, gui, &mut None, &mut effects);
                        egui::CentralPanel::no_frame().show(ui, |ui| {
                            ui.painter()
                                .rect_filled(ui.max_rect(), 0.0, egui::Color32::BLACK);
                        });
                    },
                    gui,
                );
            crate::style::review(&mut harness, &format!("window-{label}"));
            gui = harness.into_state();
        }
        // Before Android's first frame, with the toolbar's handle out at the picture's edge.
        let [width, height] = config::TOOLBAR_HANDLE_SIZE;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(390.0, 600.0))
            .build_ui(|ui| {
                // Where the picture will be: the window clears it to black (painter::CLEAR).
                egui::CentralPanel::no_frame().show(ui, |ui| {
                    ui.painter()
                        .rect_filled(ui.max_rect(), 0.0, egui::Color32::BLACK);
                    style::starting(ui, text::STARTING);
                });
                egui::Area::new(egui::Id::unique("review handle"))
                    .fixed_pos(egui::pos2(390.0 - width, 300.0 - height / 2.0))
                    .show(ui.ctx(), |ui| {
                        style::handle(
                            ui,
                            egui::vec2(width, height),
                            icons::CHEVRON_LEFT,
                            text::TOOLBAR_HANDLE,
                            text::TOOLBAR_HANDLE_HINT,
                        );
                    });
            });
        crate::style::review(&mut harness, "window-starting");
    }

    #[test]
    fn the_settings_panel_keeps_save_at_its_foot_and_saving_restarts() {
        let root = std::env::temp_dir().join(format!("proteus-gui-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let args = ["--android", "/images", "--kernel", "/k"].map(str::to_owned);
        instance::create(&root, "phone", &args, Path::new("/")).unwrap();
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        let mut gui = Gui::new(Arc::new(Controller::default()), notify, None, None);
        gui.instance = Some("phone".to_owned());
        gui.form = Some(Form::open_in(root.clone(), "phone").unwrap());
        gui.open = Some(Panel::Settings);
        type State = (Gui, Vec<Effect>, Option<egui::Rect>);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 2400.0))
            .build_ui_state(
                |ui, (gui, effects, panel): &mut State| {
                    let shown = egui::Panel::right("panel")
                        .resizable(false)
                        .exact_size(config::PANEL_WIDTH)
                        .show(ui, |ui| {
                            gui.panel(ui, effects);
                        });
                    *panel = Some(shown.response.rect);
                },
                (gui, Vec::new(), None),
            );
        crate::style::apply(&harness.ctx);
        harness.run();
        harness.get_by_label(text::USE_GPU).click();
        harness.run();
        let save = harness.get_by_label(text::SAVE_AND_RESTART).rect();
        let panel = harness.state().2.unwrap();
        assert!(
            panel.contains_rect(save) && save.top() > panel.center().y,
            "Save at the panel's foot: {save:?} in {panel:?}"
        );
        harness.get_by_label(text::SAVE_AND_RESTART).click();
        harness.run();
        assert!(
            harness
                .state()
                .1
                .iter()
                .any(|effect| matches!(effect, Effect::Restart))
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn package_names_are_read_from_the_package_manager() {
        let printed = "package:com.b.game\r\npackage:com.a.app\nWARNING: junk\npackage:\n";
        assert_eq!(packages(printed), ["com.a.app", "com.b.game"]);
    }

    #[test]
    fn a_plain_line_is_typed_and_percent_s_survives() {
        assert_eq!(paste_command(" a b \n").unwrap(), "input text 'a b'");
        assert_eq!(
            paste_command("x%sy").unwrap(),
            "input text 'x%' && input text 'sy'"
        );
        assert_eq!(paste_command("it's").unwrap(), r"input text 'it'\''s'");
        assert_eq!(paste_command("  "), Err(text::PASTE_EMPTY.to_owned()));
    }

    #[test]
    fn other_text_reaches_the_clipboard_only_as_numbers() {
        let command = paste_command("$(a)\r\n\0é").unwrap();
        // "$(a)\né": 7 bytes, then the NUL that ends a parcel string.
        let words = format!(
            " i32 7 i32 {} i32 {} {CLIP_SET_TAIL}",
            i32::from_le_bytes(*b"$(a)"),
            i32::from_le_bytes([b'\n', 0xc3, 0xa9, 0]),
        );
        assert!(command.contains(&words), "{command}");
        assert!(!command.contains("$(a)"));
        let long = "é".repeat(config::PASTE_MAX_BYTES / 2);
        // Kept well under Linux's bounds on a command's arguments.
        assert!(paste_command(&long).unwrap().len() < 128 * 1024);
        assert!(paste_command(&(long + "é")).is_err());
    }

    #[test]
    fn copied_text_is_read_from_real_replies() {
        macro_rules! reply {
            ($name:literal) => {
                include_str!(concat!("../tests/fixtures/clipboard/", $name, ".txt"))
            };
        }
        for (printed, text) in [
            (reply!("ascii"), "Hi there"),
            (reply!("mixed"), "é€\n😀 ok"),
            (reply!("link"), "https://example.com/i?c=AB12"),
            (reply!("label_extras"), "code"),
            (reply!("app"), "Code77Code77"),
        ] {
            assert_eq!(clip_text(printed), Some(Ok(text.to_owned())));
            // Cut short anywhere, even if closed again, it gives all of the text or none.
            for (end, _) in printed.char_indices() {
                for tail in ["", "')"] {
                    let cut = format!("{}{tail}", &printed[..end]);
                    if let Some(Ok(read)) = clip_text(&cut) {
                        assert_eq!(read, text, "{cut}");
                    }
                }
            }
        }
        assert_eq!(clip_text(reply!("nothing")), Some(Err(NoText::Empty)));
        assert_eq!(clip_text(reply!("empty")), Some(Err(NoText::Empty)));
        assert_eq!(clip_text(reply!("no_text")), Some(Err(NoText::NotText)));
        assert_eq!(clip_text(reply!("exception")), None);
    }

    #[test]
    fn a_made_up_reply_is_not_read() {
        for printed in [
            "",
            "service: Service clipboard does not exist\n",
            "Result: Parcel(Error: 0xffffffffffffffb6 \"Not a data message\")\n",
            "Result: Parcel(00000000 00000007   '....')",
            // A label longer than the reply.
            "Result: Parcel(00000000 00000001 00000001 7fffffff   '....')",
            "Result: Parcel(00000000 00000001 00000001 ffffffff 7fffffff   '....')",
        ] {
            assert_eq!(clip_text(printed), None, "{printed}");
        }
        let clip = |text: &str| {
            format!(
                "Result: Parcel(00000000 00000001 00000001 ffffffff 00000000 ffffffff \
                 00000000 00000000 00000000 00000000 00000000 00000000 00000001 00000001 \
                 {text}   '....')"
            )
        };
        assert_eq!(clip_text(&clip("00000001 00000061")), Some(Ok("a".into())));
        // Not UTF-8, no NUL after it, and longer than a paste may be.
        assert_eq!(clip_text(&clip("00000001 000000ff")), None);
        assert_eq!(clip_text(&clip("00000001 00006161")), None);
        assert_eq!(clip_text(&clip("7fffffff")), Some(Err(NoText::TooLong)));
    }

    #[test]
    fn typed_file_names_stay_inside_their_folder() {
        assert_eq!(
            file_name("farm loop", ".txt").as_deref(),
            Some("farm loop.txt")
        );
        assert_eq!(file_name("a.txt", ".txt").as_deref(), Some("a.txt"));
        assert_eq!(file_name("../x", ".txt"), None);
        assert_eq!(file_name(".hidden", ".txt"), None);
        assert_eq!(file_name("   ", ".txt"), None);
    }

    #[test]
    fn saved_places_come_back() {
        let dir = std::env::temp_dir().join(format!("proteus-places-{}", std::process::id()));
        let path = dir.join("places.toml");
        let places = [Place {
            name: "Home".into(),
            latitude: 3.139,
            longitude: 101.6869,
        }];
        write_places(&path, &places).unwrap();
        assert_eq!(read_places(&path), places);
        assert!(read_places(&dir.join("missing.toml")).is_empty());
        // A file that no longer reads is moved aside whole, not left for a save to replace.
        std::fs::write(&path, "[[place]\nname = ").unwrap();
        assert!(read_places(&path).is_empty());
        assert!(!path.exists());
        let bad = dir.join(format!("places.toml{}", config::PLACES_BAD_SUFFIX));
        assert_eq!(std::fs::read_to_string(bad).unwrap(), "[[place]\nname = ");
        let _ = std::fs::remove_dir_all(dir);
    }
}
