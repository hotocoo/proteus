//! The window: shows the guest's display with the controls around it (`gui`), and turns the mouse
//! and keyboard into the guest's touchscreen and keyboard.
//!
//! Everything that decides what happens (where a click lands in the guest, which key a key is, how a
//! frame is turned and scaled) is a plain function with tests, because the rest can only be checked
//! by eye.

use egui::text_selection::LabelSelectionState;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use devices::virtio::gpu::{BYTES_PER_PIXEL, Frame};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{
    DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorGrabMode, Window, WindowId};

use crate::config::{KEYMAP_THEN_WAIT, MIN_REMEMBERED_SIDE, PANEL_WIDTH, TOOLBAR_WIDTH};
use crate::ctl::{Command, Controller};
use crate::frames::HeldFrame;
use crate::frames::channel_order;
use crate::gui::{Effect, Gui, Panel};
use crate::input::button_code;
use crate::keyedit::Editor;
use crate::keymap::{self, Mapper, Scroll, Touch};
use crate::painter::Painter;
use crate::pause::PAUSE;
use crate::picture::Picture;
use crate::shared::SharedPool;
use crate::{VmmError, copy, orientation, profiles};

/// Quarter turns in a whole turn, and degrees in a quarter turn.
const QUARTER_TURNS: u8 = 4;
const DEGREES_PER_TURN: f64 = 90.0;
/// The finger the mouse stands for.
const MOUSE_FINGER: u32 = 0;
/// The finger the mouse wheel drags when no key map is in use (and so no map's fingers are).
const WHEEL_FINGER: u32 = 1;

/// News for the window from other threads.
#[derive(Clone, Debug)]
pub enum Notice {
    /// The guest has shown a new frame.
    Frame,
    /// The machine has stopped for good; the window should close.
    Stopped,
    /// This app is now in front.
    Foreground(String),
    /// Android's keyboard came up for a text field (`true`) or went away.
    Typing(bool),
    /// Android turned its screen; the window turns the picture back upright.
    Rotated(u8),
    /// A line for the status bar, from work that finished.
    Status(String),
    /// The text of Android's clipboard, which the player asked for. Never to be logged.
    Copied(String),
    /// The apps installed in the guest.
    Packages(Vec<String>),
    /// A request from the control socket that only the window can carry out.
    Request(crate::ctl::WindowRequest),
    /// Android was asked for the logical display size `wanted` (natural orientation, or none) and
    /// has `got` (`None` if it did not answer).
    Filled {
        wanted: Option<(u32, u32)>,
        got: Option<Option<(u32, u32)>>,
    },
    /// The display refreshes at `at` (seconds, the display clock's time), `period` seconds after
    /// the one before (see `pacing`).
    Refresh { at: f64, period: f64 },
}

/// The largest rectangle of the picture's shape that fits in `space`, centred, in points.
fn fit(space: egui::Rect, picture: (u32, u32)) -> Option<egui::Rect> {
    let (width, height) = (picture.0 as f32, picture.1 as f32);
    if width <= 0.0 || height <= 0.0 || space.width() <= 0.0 || space.height() <= 0.0 {
        return None;
    }
    let scale = (space.width() / width).min(space.height() / height);
    Some(egui::Rect::from_center_size(
        space.center(),
        egui::vec2(width * scale, height * scale),
    ))
}

/// The upright guest pixel under `point`, for a picture of `picture` pixels drawn in `rect`.
/// `None` outside it.
fn guest_pixel(rect: egui::Rect, picture: (u32, u32), point: egui::Pos2) -> Option<(u32, u32)> {
    if !rect.contains(point) || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return None;
    }
    let across = (point.x - rect.left()) / rect.width() * picture.0 as f32;
    let down = (point.y - rect.top()) / rect.height() * picture.1 as f32;
    Some((
        (across as u32).min(picture.0.saturating_sub(1)),
        (down as u32).min(picture.1.saturating_sub(1)),
    ))
}

/// `frame` turned upright, as an RGBA image for the window. `None` if its size and pixels disagree.
pub(crate) fn color_image(frame: &Frame<'_>, turns: u8) -> Option<egui::ColorImage> {
    let stride = frame.width as usize * BYTES_PER_PIXEL;
    if frame.width == 0 || frame.pixels.len() != stride * frame.height as usize {
        return None;
    }
    let (width, height, pixels) = orientation::upright(frame, turns);
    let [red, green, blue] = channel_order(frame.format);
    let rgba: Vec<egui::Color32> = pixels
        .as_chunks::<BYTES_PER_PIXEL>()
        .0
        .iter()
        .map(|pixel| egui::Color32::from_rgb(pixel[red], pixel[green], pixel[blue]))
        .collect();
    Some(egui::ColorImage::new(
        [width as usize, height as usize],
        rgba,
    ))
}

/// Saves a screenshot of the window as a PNG.
fn save_shot(image: &egui::ColorImage, path: &std::path::Path) -> Result<(), String> {
    let pixels: Vec<u8> = image
        .pixels
        .iter()
        .flat_map(|pixel| pixel.to_array())
        .collect();
    let frame = Frame {
        width: image.size[0] as u32,
        height: image.size[1] as u32,
        format: crate::frames::FORMATS_RGBX[0],
        pixels: &pixels,
    };
    let png = crate::frames::png(&frame).ok_or(copy::CTL_NO_PICTURE)?;
    std::fs::write(path, png).map_err(|err| copy::file(path, &err))
}

/// What a shortcut does: one of Android's buttons, a turn of the device, or a screenshot.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shortcut {
    Button(u16),
    /// Turn the device a quarter turn: clockwise when true.
    Turn(bool),
    Screenshot,
    /// Hide or show the toolbar.
    Toolbar,
    /// Full screen, where macOS turns on Game Mode, or back to a window.
    Fullscreen,
    /// Use the next layout of the app in front's key maps.
    NextLayout,
    /// Put Android's clipboard on the host's.
    Copy,
    /// Type the host's clipboard into Android.
    Paste,
}

/// Whether the shortcut modifier is held: ⌘ on a Mac, Ctrl+Alt elsewhere (the Windows/Super key
/// belongs to the desktop there).
fn shortcut_held(modifiers: ModifiersState) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.super_key()
    } else {
        modifiers.control_key() && modifiers.alt_key()
    }
}

/// The shortcut for `key` pressed with the shortcut modifier, if it is one. Keys used this way never
/// reach the guest.
fn shortcut(key: KeyCode, shift: bool) -> Option<Shortcut> {
    use crate::input::{
        KEY_APPSELECT, KEY_BACK, KEY_HOMEPAGE, KEY_POWER, KEY_VOLUMEDOWN, KEY_VOLUMEUP,
    };
    Some(match key {
        KeyCode::Backspace | KeyCode::KeyB => Shortcut::Button(KEY_BACK),
        KeyCode::KeyH if shift => Shortcut::Button(KEY_HOMEPAGE),
        KeyCode::KeyO => Shortcut::Button(KEY_APPSELECT),
        KeyCode::KeyP => Shortcut::Button(KEY_POWER),
        KeyCode::ArrowUp => Shortcut::Button(KEY_VOLUMEUP),
        KeyCode::ArrowDown => Shortcut::Button(KEY_VOLUMEDOWN),
        KeyCode::ArrowLeft => Shortcut::Turn(false),
        KeyCode::ArrowRight => Shortcut::Turn(true),
        KeyCode::KeyS => Shortcut::Screenshot,
        KeyCode::Backslash => Shortcut::Toolbar,
        KeyCode::KeyL => Shortcut::NextLayout,
        KeyCode::KeyF => Shortcut::Fullscreen,
        KeyCode::KeyC => Shortcut::Copy,
        KeyCode::KeyV => Shortcut::Paste,
        _ => return None,
    })
}

/// Whether `key` is the key that makes shortcuts, which is not passed to the guest on a Mac (⌘ is
/// no key Android knows, and as Meta it would start Android's own shortcuts too).
fn is_shortcut_modifier(key: KeyCode) -> bool {
    cfg!(target_os = "macos") && matches!(key, KeyCode::SuperLeft | KeyCode::SuperRight)
}

/// The Linux key code the guest's keyboard sends for a key of the host's keyboard, by position.
/// `None` for keys the guest's keyboard does not have. The window system's name for a key is the
/// name the key table and key maps use.
fn linux_key(key: KeyCode) -> Option<u16> {
    crate::input::key_code(&key_name(key))
}

/// Whether the toolbar's small handle should be out with the pointer `inside` points left of the
/// picture's right edge (negative once past it, over the controls beside the picture): it comes
/// out at the edge and goes back past it either way. While the mouse is busy (turning a view, or
/// holding a finger down in a drag) it stays as it is, so a drag that reaches the edge does not
/// bring it out over the game.
fn handle_wanted(inside: f32, shown: bool, busy: bool) -> bool {
    if busy {
        shown
    } else if (0.0..=crate::config::TOOLBAR_REVEAL_EDGE).contains(&inside) {
        true
    } else if inside < 0.0
        || inside > crate::config::TOOLBAR_HANDLE_SIZE[0] + crate::config::TOOLBAR_LEAVE_MARGIN
    {
        false
    } else {
        shown
    }
}

/// Says `status` at the bottom of the room left for the picture.
fn status_ui(ui: &egui::Ui, status: &str) {
    let room = ui.available_rect_before_wrap();
    // Its own area for each line: egui keeps an area's size, and would squeeze a long line into the
    // width of a short one before it.
    egui::Area::new(ui.scope_id().with((copy::STATUS_ID, status)))
        .order(egui::Order::Foreground)
        .pivot(egui::Align2::CENTER_BOTTOM)
        .fixed_pos(room.center_bottom() + egui::Vec2::from(crate::config::STATUS_OFFSET))
        .interactable(false)
        .default_width(room.width() * crate::config::STATUS_WIDTH)
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(status));
        });
}

/// The small handle at the picture's right edge, `edge`, that shows or hides the toolbar beside
/// it: where it is drawn, and whether it was clicked.
fn toolbar_handle_ui(ui: &egui::Ui, edge: egui::Rect, open: bool) -> (egui::Rect, bool) {
    let [width, height] = crate::config::TOOLBAR_HANDLE_SIZE;
    let (icon, label, hint) = if open {
        (
            crate::style::icons::CHEVRON_RIGHT,
            copy::gui::TOOLBAR_HANDLE_OPEN,
            copy::gui::TOOLBAR_HANDLE_OPEN_HINT,
        )
    } else {
        (
            crate::style::icons::CHEVRON_LEFT,
            copy::gui::TOOLBAR_HANDLE,
            copy::gui::TOOLBAR_HANDLE_HINT,
        )
    };
    let response = egui::Area::new(ui.scope_id().with(copy::TOOLBAR_HANDLE_ID))
        .order(egui::Order::Foreground)
        .pivot(egui::Align2::RIGHT_CENTER)
        .fixed_pos(edge.right_center())
        .show(ui.ctx(), |ui| {
            crate::style::handle(ui, egui::vec2(width, height), icon, label, hint).clicked()
        });
    (response.response.rect, response.inner)
}

/// What stands beside the picture's right edge once the toolbar is out: Android's keys next to
/// the picture, the open panel (or the key map editor) beyond them, the panels' dock at the
/// window's edge and the figures under them all; `TOOLBAR_WIDTH` wide plus the panel's width.
pub(crate) fn toolbar_panel(
    ui: &mut egui::Ui,
    gui: &mut Gui,
    editor: &mut Option<Editor>,
    effects: &mut Vec<Effect>,
) -> egui::Rect {
    let panel = if editor.is_some() || gui.open.is_some() {
        PANEL_WIDTH
    } else {
        0.0
    };
    egui::Panel::right(copy::TOOLBAR_ID)
        .resizable(false)
        .exact_size(TOOLBAR_WIDTH + panel)
        .frame(egui::Frame::NONE)
        .show(ui, |ui| {
            egui::Panel::top(copy::SIDE_HEADER_ID)
                .resizable(false)
                .show(ui, |ui| gui.header(ui, effects));
            egui::Panel::bottom(copy::FIGURES_ID)
                .resizable(false)
                .show(ui, |ui| gui.figures(ui));
            egui::Panel::right(copy::DOCK_ID)
                .resizable(false)
                .exact_size(crate::config::style::RAIL_WIDTH)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| gui.dock(ui));
                });
            panel_column(ui, gui, editor, effects);
            egui::CentralPanel::default().show(ui, |ui| {
                // Scrolls when the window is shorter than the keys.
                egui::ScrollArea::vertical().show(ui, |ui| gui.rail(ui, effects));
            });
        })
        .response
        .rect
}

/// The open panel's column, or the key map editor's, if one is open.
fn panel_column(
    ui: &mut egui::Ui,
    gui: &mut Gui,
    editor: &mut Option<Editor>,
    effects: &mut Vec<Effect>,
) {
    if let Some(editor) = editor.as_mut() {
        egui::Panel::right(copy::PANEL_ID)
            .resizable(false)
            .exact_size(PANEL_WIDTH)
            // Scrolls like the other panels, so rows wrap inside it instead of pushing it over
            // the toolbar.
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| editor.panel(ui, effects))
            });
    } else if gui.open.is_some() {
        egui::Panel::right(copy::PANEL_ID)
            .resizable(false)
            .exact_size(PANEL_WIDTH)
            .show(ui, |ui| {
                gui.panel(ui, effects);
            });
    }
}

/// The toolbar over the picture's right edge, for full screen; returns where it is.
fn toolbar_overlay(ui: &mut egui::Ui, gui: &mut Gui, effects: &mut Vec<Effect>) -> egui::Rect {
    let area = ui.max_rect();
    egui::Area::new(ui.scope_id().with(copy::TOOLBAR_ID))
        .order(egui::Order::Foreground)
        .pivot(egui::Align2::RIGHT_TOP)
        .fixed_pos(area.right_top())
        .show(ui.ctx(), |ui| {
            let margin = crate::config::TOOLBAR_MARGIN;
            egui::Frame::side_top_panel(ui.style())
                .inner_margin(margin)
                .stroke(egui::Stroke::NONE)
                .show(ui, |ui| {
                    ui.set_width(TOOLBAR_WIDTH - 2.0 * margin);
                    ui.set_height(area.height() - 2.0 * margin);
                    egui::ScrollArea::vertical().show(ui, |ui| gui.toolbar(ui, effects));
                });
        })
        .response
        .rect
}

/// Whether a press or release of the mouse's back button goes to Android as Back: when the key
/// map does not take it, and always for the release of a Back Android has down.
fn back_goes_to_android(taken: bool, pressed: bool, back_down: bool) -> bool {
    !taken || (!pressed && back_down)
}

/// Whether this is the release of a key the guest has down.
fn release_owed(held: &HashSet<u16>, key: KeyCode, down: bool) -> bool {
    !down && linux_key(key).is_some_and(|code| held.contains(&code))
}

/// How key maps number a mouse button (see `input::button_code`); `None` for one past the names.
fn button_index(button: MouseButton) -> Option<usize> {
    let index = match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
        // Gaming mice's extra buttons, numbered on from forward.
        MouseButton::Other(number) => usize::from(number),
    };
    crate::input::button_name(index).map(|_| index)
}

/// The window system's name for a key, which key maps use too.
pub fn key_name(key: KeyCode) -> String {
    format!("{key:?}")
}

/// The window's `size` without a side panel of `panel` points, which may be open or shut when the
/// size comes back. `None` for a window too small to mean anything (minimized).
/// The window sizes kept between runs, one line per way up ("width height", or "-" for none),
/// in the instance's folder.
const WINDOW_SIZES_FILE: &str = "window";
const NO_SIZE: &str = "-";

/// The sizes in a `WINDOW_SIZES_FILE`; anything unreadable is no size.
fn parse_sizes(text: &str) -> [Option<LogicalSize<f64>>; 2] {
    let mut lines = text.lines();
    [(); 2].map(|()| {
        let mut numbers = lines.next()?.split_whitespace().map(str::parse::<f64>);
        let (Some(Ok(width)), Some(Ok(height))) = (numbers.next(), numbers.next()) else {
            return None;
        };
        remembered_size(LogicalSize::new(width, height), 0.0)
    })
}

fn format_sizes(sizes: &[Option<LogicalSize<f64>>; 2]) -> String {
    sizes
        .iter()
        .map(|size| match size {
            Some(size) => format!("{} {}\n", size.width.round(), size.height.round()),
            None => format!("{NO_SIZE}\n"),
        })
        .collect()
}

fn remembered_size(size: LogicalSize<f64>, panel: f64) -> Option<LogicalSize<f64>> {
    let size = LogicalSize::new(size.width - panel, size.height);
    // `inf` and `NaN` parse as numbers from a hand-edited file; neither is a size.
    let usable = |side: f64| side.is_finite() && side > MIN_REMEMBERED_SIDE;
    (usable(size.width) && usable(size.height)).then_some(size)
}

/// The window's size after the picture turns to `picture` pixels: the same scale as before, made
/// smaller if needed to fit a share of the monitor, with `chrome` points of controls beside it.
fn turned_size(
    picture: (u32, u32),
    scale: f64,
    chrome: f64,
    monitor: Option<(f64, f64)>,
) -> (f64, f64) {
    let (width, height) = (f64::from(picture.0), f64::from(picture.1));
    let fits = monitor.map_or(scale, |(monitor_w, monitor_h)| {
        let share = crate::config::WINDOW_SCREEN_SHARE;
        ((monitor_w * share - chrome) / width).min(monitor_h * share / height)
    });
    let scale = scale.min(fits);
    (width * scale + chrome, height * scale)
}

/// The window's first size, in logical pixels: the guest's picture, made smaller if needed so it
/// fits a share of the monitor (`None` when the monitor is not known), with `side` points of
/// controls beside it.
fn initial_size(picture: (u32, u32), side: f64, monitor: Option<(f64, f64)>) -> (f64, f64) {
    turned_size(picture, 1.0, side, monitor)
}

struct Shown {
    window: Arc<Window>,
    painter: Painter,
}

/// Plays key-map taps that come a few waits after a press (`Touch::Later`) on one thread of its
/// own. A new press's taps take the place of what is left of the last one's.
fn spawn_later_taps(
    controller: Arc<Controller>,
) -> Option<std::sync::mpsc::Sender<Vec<(u32, u32, u32)>>> {
    use std::sync::mpsc::{self, RecvTimeoutError};
    let (send, receive) = mpsc::channel::<Vec<(u32, u32, u32)>>();
    let play = move || {
        let mut taps = std::collections::VecDeque::new();
        let mut start = Instant::now();
        loop {
            let newer = match taps.front() {
                None => receive.recv().ok(),
                Some(&(step, _, _)) => {
                    let due = (KEYMAP_THEN_WAIT * step).saturating_sub(start.elapsed());
                    match receive.recv_timeout(due) {
                        Ok(newer) => Some(newer),
                        Err(RecvTimeoutError::Disconnected) => None,
                        Err(RecvTimeoutError::Timeout) => {
                            if let Some((_, x, y)) = taps.pop_front()
                                && let Err(why) = controller.execute(&Command::Tap { x, y })
                            {
                                log::debug!("{}", copy::window_input_dropped(&why));
                            }
                            continue;
                        }
                    }
                }
            };
            let Some(newer) = newer else {
                return;
            };
            taps = newer.into();
            start = Instant::now();
        }
    };
    let spawned = std::thread::Builder::new()
        .name(copy::KEYMAP_THEN_THREAD.into())
        .spawn(play);
    if let Err(why) = spawned {
        log::debug!("{}", copy::window_input_dropped(&why));
        return None;
    }
    Some(send)
}

struct App {
    controller: Arc<Controller>,
    /// Where key-map taps that come a few waits after a press go; `None` if their thread failed.
    later_taps: Option<std::sync::mpsc::Sender<Vec<(u32, u32, u32)>>>,
    /// Size of the guest's display panel, in its own (natural) orientation.
    guest: (u32, u32),
    shown: Option<Shown>,
    gui: Gui,
    /// The guest's picture, as last uploaded, and whether a newer frame has come since.
    picture_texture: Picture,
    frame_waiting: bool,
    /// Whether frames have been offered shared memory to be read into (once the GPU is up).
    shared_offered: bool,
    /// Where the whole panel was drawn last, in points (it may reach past what is shown), and its
    /// upright size in guest pixels.
    picture: Option<(egui::Rect, (u32, u32))>,
    /// The part of the picture shown, in points: what Android draws its logical display into.
    shown_part: Option<egui::Rect>,
    /// The space the picture had to fit in, in points.
    space: Option<egui::Rect>,
    /// The shape (long side to short) the picture keeps when the window is resized, if any.
    screen_shape: Option<f32>,
    /// The logical display size Android has (natural orientation), if any, as it last said.
    logical: Option<(u32, u32)>,
    /// Whether `logical` was read from Android since the window opened, and whether a request
    /// is on its way.
    synced: bool,
    asking: bool,
    /// When the window last changed size, until Android has been given its new shape.
    resized: Option<Instant>,
    /// Passes news to the window from other threads.
    notify: Arc<dyn Fn(Notice) + Send + Sync>,
    /// Where the pointer is, in window pixels.
    pointer: PhysicalPosition<f64>,
    /// Whether the mouse's finger is on the guest's screen.
    touching: bool,
    /// Keys and mouse movements that stand for touches, if the user gave a key map.
    mapper: Option<Mapper>,
    /// Android's keyboard is up: the key map stands aside so keys type.
    typing: bool,
    /// The app in front, as last seen.
    foreground: Option<String>,
    /// The key map in use, if any.
    keymap_in_use: Option<PathBuf>,
    /// Key maps named after apps, if the map follows the app in front.
    profiles: Option<PathBuf>,
    /// The key map being edited on the picture, if one is.
    editor: Option<Editor>,
    /// Whether the window is keeping the pointer for the key map.
    grabbed: bool,
    /// Why the window could not be made, if it could not.
    failed: Option<String>,
    /// Modifier keys held now.
    modifiers: ModifiersState,
    /// Guest key codes sent down and not yet up, so each gets its up even if the window loses
    /// focus or a shortcut modifier comes between.
    held: HashSet<u16>,
    /// Files dropped on the window since the loop last went round.
    dropped: Vec<PathBuf>,
    /// How far the device is turned about the screen's axis, in quarter turns clockwise.
    device_turns: u8,
    /// What the user asked for when the window closed: a restart, maybe after a factory reset.
    exit: crate::Exit,
    /// Whether Android has been asked to shut down.
    shutting_down: bool,
    /// Frames the guest has sent since `counted`, for the debug log's frame rate.
    frames: u32,
    counted: Instant,
    /// Recent waits between frames, for the 1% low.
    gaps: crate::usage::FrameGaps,
    /// Holds guest frames to the display's refreshes, while the display's clock runs.
    pacer: Option<crate::pacing::Pacer<HeldFrame>>,
    /// The display's refresh period, in seconds, as last announced.
    refresh_period: f64,
    /// The guest frame the pacer picked for the window frame being drawn.
    paced: Option<HeldFrame>,
    /// The number of the guest frame last given to the pacer, and of the one last drawn.
    queued_serial: u64,
    drawn_serial: u64,
    /// When the display's clock last told of a refresh.
    refreshed: Instant,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    clock: Option<crate::pacing::DisplayClock>,
    /// Gaps between frames as Android handed them over, for the toolbar beside the on-screen ones.
    arrived: crate::usage::FrameGaps,
    /// Number of the newest guest frame.
    frame_number: u64,
    /// The display clock's time, the host's and the wall clock's at one moment.
    clock_base: Option<(f64, Instant, std::time::SystemTime)>,
    /// How wide the controls beside the picture were when the window last fit them, in points.
    side_shown: f64,
    /// Whether the toolbar is out beside the picture's right edge.
    toolbar_shown: bool,
    /// Whether the toolbar's handle is out at the picture's right edge, and where it was drawn.
    toolbar_handle: bool,
    handle_rect: Option<egui::Rect>,
    /// Where the toolbar lies over the picture in full screen, if it is out there.
    overlay_rect: Option<egui::Rect>,
    /// The finger the wheel scrolls with, while there is no key map.
    wheel: crate::wheel::WheelDrag,
    /// Whether Num Lock is on in Android, as far as the keys sent there say.
    num_lock: bool,
    #[cfg(target_os = "macos")]
    /// Whether the monitor's refresh rate was changed for fullscreen, to be put back after.
    refresh_matched: bool,
    /// Whether the window has the keyboard and mouse.
    focused: bool,
    /// Whether the window is fully hidden (minimized, or behind every other window):
    /// there is nothing to show frames in, so drawing waits until it is visible again.
    occluded: bool,
    /// Android's screen turn, in quarter turns, as last reported.
    turns: u8,
    /// The window's last size (logical pixels) with the screen upright and turned sideways, so
    /// turning back restores the size the user gave it. The width is without a side panel.
    sizes: [Option<LogicalSize<f64>>; 2],
    /// Where `sizes` are kept between runs: the instance's folder, if this is an instance.
    sizes_file: Option<PathBuf>,
    /// This process's cost at the last count, for the CPU meter.
    usage: crate::usage::Reading,
}

impl App {
    fn send(&self, command: Command) {
        if let Err(why) = self.controller.execute(&command) {
            log::debug!("{}", copy::window_input_dropped(&why));
        }
    }

    /// How far the device was turned about the screen's axis with the turn buttons.
    fn device_degrees(&self) -> f64 {
        f64::from(self.device_turns) * DEGREES_PER_TURN
    }

    /// Whether the key map has this key down, so that its release is owed to the map.
    fn map_holds(&self, code: u16) -> bool {
        self.mapper.as_ref().is_some_and(|map| map.holds(code))
    }

    /// Forgets the taps a key map press has still to come: they were meant for the screen then.
    fn drop_later_taps(&self) {
        if let Some(taps) = &self.later_taps {
            let _ = taps.send(Vec::new());
        }
    }

    /// Gives a key or mouse button to the key map. Returns false if the map has no use for it.
    fn mapped(&mut self, code: u16, down: bool) -> bool {
        // A frozen guest takes no touch: a press the map remembered would leave it out of step.
        if down && PAUSE.paused() {
            return true;
        }
        // The wheel's finger may still be down from while the map stood aside.
        self.lift_wheel();
        self.tick_map();
        let touches = self.mapper.as_mut().and_then(|map| map.key(code, down));
        let Some(touches) = touches else {
            return false;
        };
        self.apply(&touches);
        self.sync_pointer();
        true
    }

    /// Does what the key map has waiting for this moment, on the clock that stands still with
    /// the guest; returns when it next has something.
    fn tick_map(&mut self) -> Option<Instant> {
        let map = self.mapper.as_mut().filter(|_| !PAUSE.paused())?;
        let now = PAUSE.now();
        let touches = map.tick(now);
        let next = map.next_due();
        self.apply(&touches);
        next.map(|due| Instant::now() + due.saturating_duration_since(now))
    }

    /// A gamepad control, while the gamepads are the key map's: to the editor waiting for a
    /// button, else to the map.
    fn pad(&mut self, control: &str, value: f64) {
        if let Some(editor) = self.editor.as_mut() {
            let code = crate::input::pad_control(control).map(|control| control.code);
            // The direction pad is a hat: the way it went names the button.
            let name = match control {
                "hatx" if value < 0.0 => Some("PadLeft"),
                "hatx" if value > 0.0 => Some("PadRight"),
                "haty" if value < 0.0 => Some("PadUp"),
                "haty" if value > 0.0 => Some("PadDown"),
                _ => code
                    .filter(|_| value != 0.0)
                    .and_then(crate::input::pad_button_name),
            };
            if let Some(name) = name.filter(|_| editor.wants_key()) {
                editor.key(name);
                if let Some(shown) = &self.shown {
                    shown.window.request_redraw();
                }
            }
            return;
        }
        self.tick_map();
        let touches = self.mapper.as_mut().map(|map| map.pad(control, value));
        if let Some(touches) = touches {
            self.apply(&touches);
            self.sync_pointer();
        }
    }

    /// Gives the host's gamepads to the key map while it reads them and can act, and back to
    /// Android otherwise, letting go on the side that loses them.
    fn sync_pads(&mut self) {
        let wanted = self.focused
            && !self.occluded
            && !PAUSE.paused()
            && (self.editor.as_ref().is_some_and(Editor::wants_key)
                || self
                    .mapper
                    .as_ref()
                    .is_some_and(|map| map.active() && map.uses_pad()));
        if wanted == self.controller.pads_mapped.swap(wanted, Ordering::SeqCst) {
            return;
        }
        if wanted {
            // What Android's gamepad has down stays down otherwise: its release goes to the map.
            for (pad, there) in self.controller.pads_present().into_iter().enumerate() {
                for control in crate::input::PAD_CONTROLS.into_iter().filter(|_| there) {
                    self.send(Command::Pad {
                        pad,
                        control,
                        value: 0.0,
                    });
                }
            }
        } else if let Some(map) = self.mapper.as_mut() {
            let touches = map.release();
            self.apply(&touches);
        }
    }

    /// Tells the key map where the pointer is, for the skills it aims: in the picture's pixels,
    /// past its edges too.
    fn aim(&mut self) {
        let (Some((rect, size)), Some(at)) = (self.picture, self.pointer_points()) else {
            return;
        };
        let part = self.shown_part.unwrap_or(rect);
        let Some(map) = self.mapper.as_mut().filter(|map| map.aims()) else {
            return;
        };
        let scale = f64::from(size.0) / f64::from(rect.width().max(1.0));
        let pixel = |point: egui::Pos2| {
            let from = point - rect.min;
            (f64::from(from.x) * scale, f64::from(from.y) * scale)
        };
        let (start, end) = (pixel(part.min), pixel(part.max));
        let screen = (
            start.0.round() as u32,
            start.1.round() as u32,
            (end.0 - start.0).round() as u32,
            (end.1 - start.1).round() as u32,
        );
        let touches = map.point(pixel(at), screen);
        self.apply(&touches);
    }

    fn apply(&self, touches: &[Touch]) {
        let mut later = Vec::new();
        for touch in touches {
            self.send(match *touch {
                Touch::Later { step, x, y } => {
                    later.push((step, x, y));
                    continue;
                }
                Touch::Place { finger, x, y } => Command::Touch { finger, x, y },
                Touch::Lift { finger } => Command::Lift { finger },
                // On top of the quarter turns the device was given.
                Touch::Tilt { x, z } => {
                    Command::Rotate([f64::from(x), 0.0, self.device_degrees() + f64::from(z)])
                }
                Touch::Walk {
                    bearing,
                    km_per_hour,
                } => Command::Walk(
                    bearing.map(|bearing| (f64::from(bearing), f64::from(km_per_hour))),
                ),
            });
        }
        // A menu takes a moment to open; waiting for it here would freeze the window.
        if let Some(taps) = self.later_taps.as_ref().filter(|_| !later.is_empty()) {
            let _ = taps.send(later);
        }
    }

    /// Keeps and hides the pointer while the key map is using the mouse, and gives it back after.
    /// Only while the window has focus: a lock kept after switching apps would hold the
    /// pointer in other apps, and one macOS dropped on the switch would never come back.
    fn sync_pointer(&mut self) {
        let wanted = self.focused
            && !PAUSE.paused()
            && self.mapper.as_ref().is_some_and(Mapper::wants_pointer);
        let Some(shown) = self.shown.as_ref().filter(|_| wanted != self.grabbed) else {
            return;
        };
        // A locked pointer stays where it is, and clicks land there: over the picture, not on a
        // button of the toolbar or the window's edge.
        if wanted && let Some((rect, _)) = self.picture {
            let scale = shown.painter.ctx.pixels_per_point();
            let center = rect.center();
            let position =
                PhysicalPosition::new(f64::from(center.x * scale), f64::from(center.y * scale));
            if shown.window.set_cursor_position(position).is_ok() {
                self.pointer = position;
            }
        }
        let mode = if wanted {
            CursorGrabMode::Locked
        } else {
            CursorGrabMode::None
        };
        // X11 cannot lock the pointer in place, only keep it inside the window; that does too,
        // since the key map reads the mouse's raw movement, not where the pointer is.
        let grabbed = shown
            .window
            .set_cursor_grab(mode)
            .or_else(|err| match mode {
                CursorGrabMode::Locked => shown.window.set_cursor_grab(CursorGrabMode::Confined),
                _ => Err(err),
            });
        match grabbed {
            Ok(()) => {
                shown.window.set_cursor_visible(!wanted);
                self.grabbed = wanted;
            }
            Err(err) => log::warn!("{}", copy::window_grab_failed(&err)),
        }
        if wanted && self.touching {
            self.touch(false);
        }
    }

    /// Size of the guest's picture as it is shown, upright.
    fn upright(&self) -> (u32, u32) {
        orientation::upright_size(self.guest, self.controller.turns())
    }

    /// The pointer, in points.
    fn pointer_points(&self) -> Option<egui::Pos2> {
        // egui's own scale, which is the one the picture's rectangle is in.
        let scale = f64::from(self.shown.as_ref()?.painter.ctx.pixels_per_point());
        Some(egui::pos2(
            (self.pointer.x / scale) as f32,
            (self.pointer.y / scale) as f32,
        ))
    }

    /// The wheel turned with no key map: a finger drags at the pointer, as a thumb scrolls.
    fn wheel_scroll(&mut self, scroll: Scroll) {
        let (Some(at), Some((rect, size)), Some(shown)) =
            (self.pointer_pixel(), self.picture, self.shown.as_ref())
        else {
            return;
        };
        // Trackpad deltas come in physical pixels; the picture's rect is in points.
        let points_per_pixel = 1.0 / shown.window.scale_factor();
        let guest_per_point = f64::from(size.0) / f64::from(rect.width().max(1.0));
        let scroll = match scroll {
            Scroll::Pixels(pixels) => Scroll::Pixels(pixels * points_per_pixel),
            turns => turns,
        };
        let dy = crate::wheel::drag_pixels(scroll, guest_per_point);
        if let Some((x, y)) = self.wheel.turn(at, dy, size.1, Instant::now()) {
            self.send(Command::Touch {
                finger: WHEEL_FINGER,
                x,
                y,
            });
        }
    }

    /// The upright guest pixel under the pointer, if it is over the picture.
    fn pointer_pixel(&self) -> Option<(u32, u32)> {
        let (rect, size) = self.picture?;
        let point = self.pointer_points()?;
        // The toolbar's handle, and the toolbar over the picture in full screen, take the clicks
        // and the wheel there.
        if [self.handle_rect, self.overlay_rect]
            .iter()
            .flatten()
            .any(|rect| rect.contains(point))
        {
            return None;
        }
        self.shown_part
            .is_some_and(|part| part.contains(point))
            .then(|| guest_pixel(rect, size, point))?
    }

    /// Resizes the window so that the picture's space, `space` now, is `aspect` wide for each unit
    /// high, keeping its height.
    fn snap_to(&self, space: egui::Rect, aspect: f32) {
        let Some(shown) = &self.shown else {
            return;
        };
        let window = &shown.window;
        let inner = window.inner_size().to_logical::<f64>(window.scale_factor());
        let chrome = (
            inner.width - f64::from(space.width()),
            inner.height - f64::from(space.height()),
        );
        let width = f64::from(space.height()) * f64::from(aspect) + chrome.0;
        let _ = window.request_inner_size(LogicalSize::new(width, inner.height));
    }

    /// Gives Android the shape of the space the picture has, once the window has stopped
    /// changing size, so the picture fills it.
    fn fill(&mut self) {
        let retry = Instant::now() + crate::config::FILL_RETRY;
        let (Some(space), Some(part), Some(full)) =
            (self.space, self.shown_part, self.picture_texture.upright())
        else {
            // Nothing shown yet: Android is still starting.
            self.resized = Some(retry);
            return;
        };
        if space.height() <= 0.0 || part.height() <= 0.0 || self.asking {
            self.resized = Some(retry);
            return;
        }
        let mut aspect = space.width() / space.height();
        let tolerance = crate::config::FILL_TOLERANCE;
        // A fixed shape: the window is brought to it, keeping its height, and Android gets it.
        if let Some(ratio) = self.screen_shape {
            let portrait = full.0 < full.1;
            let shaped = if portrait { 1.0 / ratio } else { ratio };
            if (aspect / shaped - 1.0).abs() > tolerance {
                self.snap_to(space, shaped);
            }
            aspect = shaped;
        }
        if self.synced && (aspect / (part.width() / part.height()) - 1.0).abs() <= tolerance {
            return;
        }
        let turns = self.picture_texture.turns();
        let range = crate::config::FILL_ASPECT_RANGE;
        let wanted = crate::fill::logical_for(full, aspect, range, tolerance)
            .map(|upright| orientation::upright_size(upright, turns));
        if self.synced && wanted == self.logical {
            return;
        }
        use crate::fill::{WHEN_BOOTED, WM_SIZE, WM_SIZE_RESET};
        let set = match wanted {
            Some((width, height)) => format!("{WM_SIZE} {width}x{height}"),
            None => WM_SIZE_RESET.to_owned(),
        };
        // Set once booted, then read back what Android has, which is what the window shows.
        let command = format!("{WHEN_BOOTED} {set}; {WM_SIZE}");
        let controller = Arc::clone(&self.controller);
        let notify = Arc::clone(&self.notify);
        self.asking = true;
        let asked = std::thread::Builder::new()
            .name(copy::GUI_FILL_THREAD.into())
            .spawn(move || {
                let got = match controller.shell(&command) {
                    Ok(printed) => crate::fill::parse_wm_size(&printed),
                    Err(why) => {
                        log::debug!("{why}");
                        None
                    }
                };
                notify(Notice::Filled { wanted, got });
            });
        if let Err(err) = asked {
            self.asking = false;
            self.resized = Some(retry);
            log::error!("{}", copy::thread(&err));
        }
    }

    /// Moves the mouse's finger to the pointer, puts it down or lifts it, as `pressed` says.
    fn touch(&mut self, pressed: bool) {
        match (pressed, self.pointer_pixel()) {
            (true, Some((x, y))) => {
                log::debug!(
                    "{}",
                    copy::window_touch(self.pointer.x, self.pointer.y, x, y)
                );
                self.touching = true;
                self.send(Command::Touch {
                    finger: MOUSE_FINGER,
                    x,
                    y,
                });
            }
            // Released, or dragged off the picture: either way the finger comes up.
            _ if self.touching => {
                self.touching = false;
                self.send(Command::Lift {
                    finger: MOUSE_FINGER,
                });
            }
            _ => {}
        }
    }

    /// Uploads the newest frame, lays out the controls and draws everything.
    fn draw(&mut self) {
        // Hidden behind other windows, or minimized: nothing to show frames in. The newest
        // frame stays waiting, and coming back to the front draws it. The guest keeps
        // rendering and the meters keep counting; only the drawing stops, which is what
        // costs the machine's GPU.
        if self.occluded {
            self.frame_waiting = true;
            return;
        }
        // Controls changed between frames (Cmd+\\, a request): the window gets its width first,
        // so no frame is drawn with the picture squeezed to make room.
        self.fit_side();
        if self.frame_waiting
            && let Some(shown) = &self.shown
            && let Some(screen) = &self.controller.screen
            && let Some(render) = shown.painter.render_state()
        {
            self.frame_waiting = false;
            if !self.shared_offered {
                self.shared_offered = true;
                let pool = SharedPool::new().map(Arc::new);
                log::debug!(
                    "{}",
                    if pool.is_some() {
                        copy::SHARED_FRAMES_ON
                    } else {
                        copy::SHARED_FRAMES_OFF
                    }
                );
                screen.set_shared(pool);
            }
            let turns = screen.turns();
            let picture = &mut self.picture_texture;
            let ctx = &shown.painter.ctx;
            // One the picture has gone past already (drawn anew in between) is not gone back to.
            let held = self
                .paced
                .take()
                .filter(|held| held.serial() >= self.drawn_serial)
                .or_else(|| screen.hold_latest());
            if let Some(held) = held {
                self.drawn_serial = held.serial();
                held.with(|frame, buffer| {
                    picture.update(frame, buffer, turns, &render, ctx);
                });
            }
        }
        // The picture's shape is the one of the frame on screen, so clicks match what is seen.
        let upright = self
            .picture_texture
            .upright()
            .unwrap_or_else(|| self.upright());
        let Some(shown) = self.shown.as_mut() else {
            return;
        };
        let mut effects = Vec::new();
        let toolbar_shown = &mut self.toolbar_shown;
        let toolbar_handle = self.toolbar_handle;
        let mut handle_rect = None;
        let mut overlay_rect = None;
        let fullscreen = shown.window.fullscreen().is_some();
        let gui = &mut self.gui;
        let texture = &self.picture_texture;
        let editor = &mut self.editor;
        let mut picture = None;
        let mut shown_part = None;
        let mut seen_space = None;
        let logical = self.logical;
        shown.painter.paint(&shown.window, |ui| {
            // Controls sit beside the picture, never over it; the window grows by their width
            // (`fit_side`), so the picture keeps its size. An open panel is at the far edge and
            // the toolbar next to the picture, so opening a panel moves neither of them.
            // The toolbar, once asked for, beside the picture's right edge, with the open panel
            // between its keys and its dock; it takes no room otherwise. Full screen cannot
            // widen, and taking the picture's room would make Android change shape (some games
            // restart for that): there the toolbar lies over the picture's edge, and an open
            // panel stands at the far edge as before.
            if *toolbar_shown && !fullscreen {
                toolbar_panel(ui, gui, editor, &mut effects);
            } else {
                panel_column(ui, gui, editor, &mut effects);
                if *toolbar_shown {
                    overlay_rect = Some(toolbar_overlay(ui, gui, &mut effects));
                }
            }
            // The pointer at the picture's right edge brings out only a small handle
            // (`reveal_toolbar`); a click on it shows or hides the toolbar, so the toolbar never
            // comes and goes by itself.
            if toolbar_handle {
                let mut edge = ui.available_rect_before_wrap();
                if let Some(overlay) = overlay_rect {
                    edge.max.x = overlay.left();
                }
                let (rect, clicked) = toolbar_handle_ui(ui, edge, *toolbar_shown);
                handle_rect = Some(rect);
                if clicked {
                    *toolbar_shown = !*toolbar_shown;
                }
            }
            // A pop-up over the bottom of the picture that goes away by itself, so that it never
            // takes room from the game or hides it for long.
            if let Some((status, left)) = gui.status() {
                status_ui(ui, status);
                ui.ctx().request_repaint_after(left);
            }
            egui::CentralPanel::no_frame().show(ui, |ui| {
                let space = ui.max_rect();
                seen_space = Some(space);
                // The part of the panel Android draws its logical display into, if it has one.
                let (x, y, width, height) =
                    logical.map_or((0, 0, upright.0, upright.1), |natural| {
                        let turns = texture.turns();
                        crate::fill::shown_rect(upright, orientation::upright_size(natural, turns))
                    });
                match (texture.upright(), fit(space, (width, height))) {
                    (Some(_), Some(part)) => {
                        let scale = part.width() / width.max(1) as f32;
                        let rect = egui::Rect::from_min_size(
                            part.min - egui::vec2(x as f32 * scale, y as f32 * scale),
                            egui::vec2(upright.0 as f32 * scale, upright.1 as f32 * scale),
                        );
                        texture.paint(&ui.painter().with_clip_rect(part), rect);
                        picture = Some((rect, upright));
                        shown_part = Some(part);
                        if let Some(editor) = editor.as_mut() {
                            editor.overlay(ui, rect, upright);
                        }
                    }
                    _ => {
                        crate::style::starting(ui, copy::gui::STARTING);
                    }
                }
            });
            if PAUSE.paused()
                && let Some(space) = seen_space
                && crate::style::paused(ui, space).clicked()
            {
                effects.push(Effect::Resume);
            }
        });
        // The GPU reads a shared frame buffer as it is: it is not written again before it is done.
        if let Some(buffer) = self.picture_texture.sampled() {
            shown.painter.hold_until_done(buffer);
        }
        self.picture = picture;
        self.shown_part = shown_part;
        self.handle_rect = handle_rect;
        self.overlay_rect = overlay_rect;
        self.space = seen_space;
        for effect in effects {
            self.effect(effect);
        }
        self.settle_panels();
        // A panel or the toolbar came or went in this frame: the window has its new width now,
        // and the frame for it is drawn at once, before macOS shows the old one stretched to it.
        if self.fit_side() {
            self.draw();
        }
    }

    /// The key map editor is the Key map panel: closing that (its button, or another panel's)
    /// closes the editor, unless it holds unsaved changes.
    fn settle_panels(&mut self) {
        if self.gui.open == Some(Panel::Keys) {
            return;
        }
        match self.editor.as_mut().map(Editor::keeps_open) {
            Some(true) => self.gui.open = Some(Panel::Keys),
            Some(false) => self.effect(Effect::CloseEditor(None)),
            None => {}
        }
    }

    /// How wide the controls beside the picture are now: an open panel, if any, and the toolbar
    /// if it is out.
    fn side_width(&self) -> f64 {
        let panel = if self.editor.is_some() || self.gui.open.is_some() {
            f64::from(PANEL_WIDTH)
        } else {
            0.0
        };
        let fullscreen = self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.window.fullscreen().is_some());
        let toolbar = if self.toolbar_shown && !fullscreen {
            f64::from(TOOLBAR_WIDTH)
        } else {
            0.0
        };
        panel + toolbar
    }

    /// The toolbar's handle comes out when the pointer reaches the picture's right edge and goes
    /// back once the pointer moves on past it; it does not change while the mouse turns a view
    /// or drags.
    fn reveal_toolbar(&mut self) {
        let Some(point) = self.pointer_points() else {
            return;
        };
        let busy = self.grabbed || self.touching;
        let Some(space) = self.space else {
            return;
        };
        let handle = handle_wanted(space.right() - point.x, self.toolbar_handle, busy);
        if handle != self.toolbar_handle {
            self.toolbar_handle = handle;
            if let Some(shown) = &self.shown {
                shown.window.request_redraw();
            }
        }
    }

    /// Widens the window when controls beside the picture grow, and narrows it when they shrink,
    /// so the picture keeps its size (and Android its shape). Says whether it asked for a resize.
    fn fit_side(&mut self) -> bool {
        let side = self.side_width();
        // Full screen keeps its size; the window catches up once it leaves.
        let Some(shown) = self
            .shown
            .as_ref()
            .filter(|shown| side != self.side_shown && shown.window.fullscreen().is_none())
        else {
            return false;
        };
        let change = side - self.side_shown;
        self.side_shown = side;
        let size = shown
            .window
            .inner_size()
            .to_logical::<f64>(shown.window.scale_factor());
        let width = (size.width + change).max(side);
        let _ = shown
            .window
            .request_inner_size(LogicalSize::new(width, size.height));
        true
    }

    fn effect(&mut self, effect: Effect) {
        match effect {
            Effect::LoadKeymap(path) => {
                if let Some(path) = &path {
                    self.remember_layout(path);
                }
                self.use_keymap(path);
            }
            Effect::NewLayout(name) => self.new_layout(&name),
            Effect::EditKeymap => {
                let path = self.edit_target();
                match Editor::open(&path, self.guest, self.logical) {
                    Ok(editor) => self.open_editor(editor),
                    Err(why) => self.gui.set_status(why),
                }
            }
            Effect::CloseEditor(saved) => {
                self.editor = None;
                match saved {
                    Some(path) => {
                        self.gui.set_keymap_path(&path);
                        self.remember_layout(&path);
                        // Another app may have come to the front meanwhile: its own map then.
                        let owner = profiles::layout_of(&path).map(|(owner, _)| owner);
                        let front = self.foreground.clone();
                        match front.filter(|front| owner.is_some_and(|owner| owner != front)) {
                            Some(package) if self.follows(&path) => self.follow(&package),
                            _ => {
                                self.use_keymap(Some(path));
                            }
                        }
                    }
                    // Discarded: the app in front gets its map back.
                    None => {
                        if let Some(package) = self.foreground.clone() {
                            self.follow(&package);
                        }
                    }
                }
            }
            Effect::Restart => {
                self.exit = crate::Exit::Restart;
                self.shut_down();
            }
            Effect::FactoryReset => {
                self.exit = crate::Exit::FactoryReset;
                self.shut_down();
            }
            Effect::Turn(clockwise) => self.shortcut(Shortcut::Turn(clockwise)),
            Effect::Paste => self.shortcut(Shortcut::Paste),
            Effect::Resume => {
                self.controller.resume();
            }
        }
        if let Some(shown) = &self.shown {
            shown.window.request_redraw();
        }
    }

    /// Whether the map at `path` is one of those that follow the app in front.
    fn follows(&self, path: &std::path::Path) -> bool {
        self.profiles.is_some() && path.parent() == self.profiles.as_deref()
    }

    /// Starts using the key map at `path`, or none, lifting the old map's fingers first. False if
    /// it cannot be used, which is said; the old one stays then.
    fn use_keymap(&mut self, path: Option<PathBuf>) -> bool {
        // A map's fingers may include the wheel's.
        self.lift_wheel();
        let mapper = match &path {
            Some(path) => match keymap::load(path, self.guest, self.logical) {
                Ok(mapper) => {
                    self.gui.set_status(copy::gui::keymap_in_use(path));
                    Some(mapper)
                }
                Err(why) => {
                    self.gui.set_status(why);
                    return false;
                }
            },
            None => None,
        };
        self.drop_later_taps();
        if let Some(old) = self.mapper.as_mut() {
            let touches = old.release();
            self.apply(&touches);
        }
        self.keymap_in_use = path.filter(|_| mapper.is_some());
        self.gui.set_keymap_in_use(self.keymap_in_use.as_deref());
        self.mapper = mapper;
        self.set_typing(self.typing);
        true
    }

    /// Android has another logical size: the map's positions, or the editor's, move with the
    /// picture. The old map's fingers are lifted, and a map switched off stays off.
    fn reshape_keymap(&mut self) {
        if let Some(editor) = self.editor.as_mut() {
            editor.reshape(self.logical);
        }
        // A map's fingers may include the wheel's.
        self.lift_wheel();
        let Some(path) = &self.keymap_in_use else {
            return;
        };
        match keymap::load(path, self.guest, self.logical) {
            Ok(mut mapper) => {
                if let Some(old) = self.mapper.as_mut() {
                    mapper.carry_over(old);
                    let touches = old.release();
                    self.apply(&touches);
                }
                self.mapper = Some(mapper);
                self.set_typing(self.typing);
            }
            Err(why) => self.gui.set_status(why),
        }
    }

    /// The map Edit on screen opens: the layout in use when it is the app in front's, else that
    /// app's main map (made if it has none, so it follows the app); else the map the panel names.
    fn edit_target(&self) -> PathBuf {
        let (Some(dir), Some(package)) = (&self.profiles, &self.foreground) else {
            return PathBuf::from(self.gui.keymap_path());
        };
        self.keymap_in_use
            .clone()
            .filter(|path| {
                path.parent() == Some(dir.as_path())
                    && profiles::layout_of(path).is_some_and(|(owner, _)| owner == package)
            })
            .unwrap_or_else(|| profiles::layout_path(dir, package, None))
    }

    /// Keeps `path` as the layout its app uses, when it is one of the maps per app.
    fn remember_layout(&mut self, path: &std::path::Path) {
        if let Some(dir) = &self.profiles
            && let Err(err) = profiles::choose(dir, path)
        {
            self.gui.set_status(err.to_string());
        }
    }

    /// Switches the app in front to its next layout, round to the first.
    fn next_layout(&mut self) {
        let (Some(dir), Some(package)) = (self.profiles.clone(), self.foreground.clone()) else {
            self.gui.set_status(copy::gui::NO_LAYOUTS);
            return;
        };
        let all = profiles::layouts(&dir, &package);
        if all.len() < 2 {
            self.gui.set_status(copy::gui::ONE_LAYOUT);
            return;
        }
        let now = self
            .keymap_in_use
            .as_ref()
            .and_then(|used| all.iter().position(|path| path == used));
        let next = all[now.map_or(0, |index| (index + 1) % all.len())].clone();
        self.remember_layout(&next);
        self.use_keymap(Some(next.clone()));
        let name = profiles::layout_of(&next).and_then(|(_, layout)| layout);
        self.gui.set_status(copy::gui::layout_in_use(name));
    }

    /// Makes layout `name` of the app in front, starting from the map in use, and opens it in
    /// the editor.
    fn new_layout(&mut self, name: &str) {
        let (Some(dir), Some(package)) = (self.profiles.clone(), self.foreground.clone()) else {
            self.gui.set_status(copy::gui::NO_LAYOUTS);
            return;
        };
        if !profiles::valid_layout(name) {
            self.gui.set_status(copy::gui::BAD_LAYOUT_NAME);
            return;
        }
        let path = profiles::layout_path(&dir, &package, Some(name));
        if !path.exists()
            && let Some(from) = &self.keymap_in_use
            && let Err(err) = std::fs::copy(from, &path)
        {
            self.gui.set_status(copy::file(&path, &err));
            return;
        }
        match Editor::open(&path, self.guest, self.logical) {
            Ok(editor) => self.open_editor(editor),
            Err(why) => self.gui.set_status(why),
        }
    }

    /// The editor shows as the Key map panel, so that panel opens with it.
    fn open_editor(&mut self, editor: Editor) {
        self.use_keymap(None);
        self.editor = Some(editor);
        self.gui.open = Some(Panel::Keys);
    }

    /// Android's keyboard came up or went away: the key map stands aside while it is up.
    fn set_typing(&mut self, typing: bool) {
        self.typing = typing;
        if let Some(map) = self.mapper.as_mut() {
            let touches = map.set_typing(typing);
            self.apply(&touches);
        }
        self.sync_pointer();
    }

    /// Carries out a request from the control socket.
    fn request(&mut self, event_loop: &ActiveEventLoop, request: crate::ctl::WindowRequest) {
        use crate::ctl::WindowRequest;
        match request {
            WindowRequest::PauseChanged => {
                if PAUSE.paused() {
                    self.let_go();
                    self.frame_waiting = true;
                }
                self.set_pacing();
                self.sync_pointer();
                if let Some(shown) = &self.shown {
                    shown.window.request_redraw();
                }
            }
            WindowRequest::Pad(control, value) => self.pad(control, value),
            WindowRequest::Shot(path, reply) => match self.shown.as_mut() {
                Some(shown) => {
                    shown.painter.capture(move |image| {
                        let _ = reply.send(save_shot(&image, &path));
                    });
                    // Drawn now: macOS sends no redraw to a covered window, and a capture is
                    // drawn to a texture of its own, so it needs none.
                    self.frame_waiting = true;
                    self.draw();
                    if let Some(shown) = &self.shown {
                        shown.painter.finish();
                    }
                }
                None => {
                    let _ = reply.send(Err(copy::CTL_NO_PICTURE.to_owned()));
                }
            },
            WindowRequest::Click { x, y, reply } => {
                let _ = reply.send(self.click(event_loop, x, y));
            }
            WindowRequest::Move { x, y, reply } => {
                let _ = reply.send(self.move_pointer(event_loop, x, y));
            }
            WindowRequest::Key { code, down, reply } => {
                let taken = self.mapped(code, down);
                let _ = reply.send(if taken {
                    Ok(())
                } else {
                    Err(copy::CTL_KEY_NOT_MAPPED.to_owned())
                });
            }
            WindowRequest::Scroll { x, y, lines, reply } => {
                let _ = reply.send(self.scroll(event_loop, x, y, lines));
            }
            WindowRequest::Resize {
                width,
                height,
                reply,
            } => {
                let answer = match &self.shown {
                    Some(shown) => {
                        let _ = shown
                            .window
                            .request_inner_size(LogicalSize::new(width, height));
                        Ok(())
                    }
                    None => Err(copy::CTL_NO_PICTURE.to_owned()),
                };
                let _ = reply.send(answer);
            }
            WindowRequest::Fullscreen { reply } => {
                let _ = reply.send(self.toggle_fullscreen());
            }
            // Where the system has no Quit of its own, a quit is the window being closed.
            WindowRequest::Quit { reply } => {
                let _ = reply.send(Ok(()));
                self.shut_down();
            }
        }
    }

    /// Puts the window in the system's own full screen (on a Mac its own Space, where Game Mode
    /// gives the game first claim on the GPU and CPU), or takes it out.
    /// Moves the monitor to a refresh rate whole frames fit while the window is fullscreen, and
    /// back when it is not.
    fn match_refresh(&mut self) {
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::MonitorHandleExtMacOS;
            let Some(shown) = self.shown.as_ref() else {
                return;
            };
            let fullscreen = shown.window.fullscreen().is_some();
            if fullscreen == self.refresh_matched || !crate::config::MATCH_REFRESH_IN_FULLSCREEN {
                return;
            }
            if !fullscreen {
                crate::refresh::leave();
                self.refresh_matched = false;
                return;
            }
            let display = shown
                .window
                .current_monitor()
                .map(|monitor| monitor.native_id());
            if let Some(hz) = display.and_then(crate::refresh::enter) {
                log::info!("{}", copy::refresh_matched(hz));
                self.refresh_matched = true;
            }
        }
    }

    fn toggle_fullscreen(&self) -> Result<(), String> {
        let shown = self.shown.as_ref().ok_or(copy::CTL_NO_PICTURE)?;
        let window = &shown.window;
        let next = match window.fullscreen() {
            Some(_) => None,
            None => Some(winit::window::Fullscreen::Borderless(None)),
        };
        window.set_fullscreen(next);
        Ok(())
    }

    /// Moves the pointer to `(x, y)` points through the same path the mouse takes.
    fn move_pointer(&mut self, event_loop: &ActiveEventLoop, x: f64, y: f64) -> Result<(), String> {
        let shown = self.shown.as_ref().ok_or(copy::CTL_NO_PICTURE)?;
        let (id, scale) = (shown.window.id(), shown.window.scale_factor());
        let moved = WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(x * scale, y * scale),
        };
        self.window_event(event_loop, id, moved);
        Ok(())
    }

    /// Clicks the window at `(x, y)` points through the same path the mouse takes: egui sees
    /// it first, and the guest gets it if it lands on the picture.
    fn click(&mut self, event_loop: &ActiveEventLoop, x: f64, y: f64) -> Result<(), String> {
        let Some(shown) = &self.shown else {
            return Err(copy::CTL_NO_PICTURE.to_owned());
        };
        let id = shown.window.id();
        let scale = shown.window.scale_factor();
        let device_id = DeviceId::dummy();
        let position = PhysicalPosition::new(x * scale, y * scale);
        let events = [
            WindowEvent::CursorMoved {
                device_id,
                position,
            },
            WindowEvent::MouseInput {
                device_id,
                state: ElementState::Pressed,
                button: MouseButton::Left,
            },
        ];
        for event in events {
            self.window_event(event_loop, id, event);
        }
        // A frame between press and release, and a hand's hold, so egui and Android see a click.
        self.draw();
        std::thread::sleep(crate::config::WINDOW_CLICK_HOLD);
        let release = WindowEvent::MouseInput {
            device_id,
            state: ElementState::Released,
            button: MouseButton::Left,
        };
        self.window_event(event_loop, id, release);
        self.draw();
        Ok(())
    }

    /// Turns the mouse wheel over `(x, y)` points, through the same path the mouse takes.
    fn scroll(
        &mut self,
        event_loop: &ActiveEventLoop,
        x: f64,
        y: f64,
        lines: f64,
    ) -> Result<(), String> {
        self.move_pointer(event_loop, x, y)?;
        let shown = self.shown.as_ref().ok_or(copy::CTL_NO_PICTURE)?;
        let id = shown.window.id();
        let device_id = DeviceId::dummy();
        let wheel = WindowEvent::MouseWheel {
            device_id,
            delta: MouseScrollDelta::LineDelta(0.0, lines as f32),
            phase: winit::event::TouchPhase::Moved,
        };
        self.window_event(event_loop, id, wheel);
        self.draw();
        Ok(())
    }

    /// Shuts Android down on a thread of its own, so the window keeps drawing meanwhile.
    fn shut_down(&mut self) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        self.gui.set_status(copy::gui::SHUTTING_DOWN);
        let controller = Arc::clone(&self.controller);
        let started = std::thread::Builder::new()
            .name(crate::config::SHUTDOWN_THREAD.into())
            .spawn(move || controller.shut_down());
        if let Err(err) = started {
            log::error!("{}", copy::thread(&err));
            self.controller.power.off();
        }
    }

    /// Does what a shortcut stands for.
    fn shortcut(&mut self, shortcut: Shortcut) {
        match shortcut {
            Shortcut::Button(code) => self.send(Command::Key { code, down: None }),
            Shortcut::Turn(clockwise) => {
                let step = if clockwise { 1 } else { QUARTER_TURNS - 1 };
                self.device_turns = (self.device_turns + step) % QUARTER_TURNS;
                let degrees = self.device_degrees();
                // The sensors take the short way to this angle, so 0 to 270 is a quarter back.
                self.send(Command::Rotate([0.0, 0.0, degrees]));
            }
            Shortcut::Screenshot => self.gui.screenshot(),
            // Text selected in the controls is egui's own to copy.
            Shortcut::Copy => {
                let selected = self.shown.as_ref().and_then(|shown| {
                    let ctx = &shown.painter.ctx;
                    ctx.with_plugin(|labels: &mut LabelSelectionState| labels.has_selection())
                });
                if selected != Some(true) {
                    self.gui.copy();
                }
            }
            Shortcut::Paste => {
                let text = self.shown.as_mut().and_then(|s| s.painter.clipboard_text());
                self.gui.paste(text);
            }
            Shortcut::Fullscreen => {
                let _ = self.toggle_fullscreen();
            }
            Shortcut::NextLayout => self.next_layout(),
            Shortcut::Toolbar => {
                self.toolbar_shown = !self.toolbar_shown;
                self.draw();
            }
        }
    }

    /// The width of the controls now beside the picture, in logical pixels.
    fn panel_width(&self) -> f64 {
        self.side_shown
    }

    /// Android turned its screen: lift the finger, and give the window the picture's new shape at
    /// the same scale.
    fn rotated(&mut self, turns: u8) {
        self.touch(false);
        // The map's fingers too: moved on from where they are, they would jump over the screen.
        self.lift_wheel();
        if let Some(map) = self.mapper.as_mut() {
            let touches = map.lift_fingers();
            self.apply(&touches);
        }
        self.frame_waiting = true;
        self.turns = turns;
        let (Some(shown), Some((rect, drawn))) = (&self.shown, self.picture) else {
            return;
        };
        // Back to a way up the window has been before: the size it had then.
        if let Some(size) = self.sizes[usize::from(turns % 2)] {
            let wide = size.width + self.panel_width();
            let _ = shown
                .window
                .request_inner_size(LogicalSize::new(wide, size.height));
            shown.window.request_redraw();
            return;
        }
        // The size the picture was drawn at, not the guest's turn, which has already changed.
        let scale = f64::from(rect.width()) / f64::from(drawn.0.max(1));
        let full = orientation::upright_size(self.guest, turns);
        // Only the part Android draws its logical display into is shown.
        let new = self.logical.map_or(full, |natural| {
            let (_, _, width, height) =
                crate::fill::shown_rect(full, orientation::upright_size(natural, turns));
            (width, height)
        });
        let window = &shown.window;
        let size = window.inner_size().to_logical::<f64>(window.scale_factor());
        let shown_width = self.shown_part.map_or(rect.width(), |part| part.width());
        let chrome = size.width - f64::from(shown_width);
        let monitor = window.current_monitor().map(|monitor| {
            let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
            (size.width, size.height)
        });
        let (width, height) = turned_size(new, scale, chrome, monitor);
        let _ = window.request_inner_size(LogicalSize::new(width, height));
        window.request_redraw();
    }

    /// Changes to the key map for `package`, lifting the old map's fingers first.
    fn follow(&mut self, package: &str) {
        self.foreground = Some(package.to_owned());
        self.gui.foreground = Some(package.to_owned());
        // The map being edited stays in charge until the editor closes.
        let (Some(dir), None) = (&self.profiles, &self.editor) else {
            return;
        };
        let path = profiles::map_for(dir, package);
        eprintln!("{}", copy::keymap_switched(package, path.as_deref()));
        // One that cannot be used still ends the last app's, which is not for this one.
        if path.is_none() || !self.use_keymap(path) {
            self.use_keymap(None);
        }
    }

    /// Starts holding guest frames to the display's refreshes, where the display's clock and
    /// Metal's presented times are to be had (macOS); elsewhere frames are drawn as they come.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn start_pacing(&mut self, shown: &Shown) {
        let first = self.clock_base.is_none();
        let now = (Instant::now(), std::time::SystemTime::now());
        self.clock_base = Some((crate::pacing::media_time(), now.0, now.1));
        self.refreshed = now.0;
        if std::env::var_os(crate::config::NO_PACING_VARIABLE).is_some() {
            return;
        }
        self.clock = crate::pacing::DisplayClock::start(Arc::clone(&self.notify));
        if self.clock.is_some() {
            self.pacer = Some(crate::pacing::Pacer::default());
            self.follow_display(&shown.window);
        }
        // Said once: it stops and starts with every pause and every time the window is hidden.
        if first {
            eprintln!(
                "{}",
                if self.clock.is_some() {
                    copy::PACING_ON
                } else {
                    copy::PACING_NO_CLOCK
                }
            );
        }
    }

    /// Keeps the display's clock on the display the window is on.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn follow_display(&mut self, window: &Window) {
        use winit::platform::macos::MonitorHandleExtMacOS;
        if let Some(clock) = &mut self.clock
            && let Some(monitor) = window.current_monitor()
        {
            clock.follow(monitor.native_id());
        }
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    fn follow_display(&mut self, _window: &Window) {}

    /// Starts or stops holding frames to the display's refreshes: not while there is nothing to
    /// see, or nothing new, as the clock wakes this loop at every one of them.
    fn set_pacing(&mut self) {
        if PAUSE.paused() || self.occluded {
            self.stop_pacing();
            self.paced = None;
        } else if self.pacer.is_none()
            && let Some(shown) = self.shown.take()
        {
            self.start_pacing(&shown);
            self.shown = Some(shown);
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn stop_pacing(&mut self) {
        self.clock = None;
        self.pacer = None;
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    fn start_pacing(&mut self, _shown: &Shown) {}

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    fn stop_pacing(&mut self) {}

    /// The display refreshes: draws the newest guest frame if the pacer says it is time, and
    /// takes note of frames that reached the screen.
    fn refresh(&mut self, at: f64, period: f64) {
        let now = crate::pacing::media_time();
        if let Some((media, _, wall)) = self.clock_base {
            // When each refresh was for and when the window got to it (frame log only).
            let wall_at = |t: f64| wall + Duration::from_secs_f64((t - media).max(0.0));
            crate::usage::log_frame_at('a', wall_at(at));
            crate::usage::log_frame_at('n', wall_at(now));
        }
        if let Some(due) = self
            .pacer
            .as_mut()
            .and_then(|pacer| pacer.refresh(at, period, now))
        {
            self.draw_paced(due);
        }
    }

    /// Draws guest frame `frame` for the display refresh at `refresh`, and times it at the first
    /// refresh the drawing was finished in time for: a refresh with no new frame, or a drawing
    /// that came too late, is a longer gap.
    fn draw_paced(&mut self, (frame, refresh): (HeldFrame, f64)) {
        self.paced = Some(frame);
        self.frame_waiting = true;
        self.draw();
        let done = crate::pacing::media_time();
        if let Some((media, _, wall)) = self.clock_base {
            // The refresh a frame was drawn for, and when the drawing was done (frame log only).
            let wall_at = |t: f64| wall + Duration::from_secs_f64((t - media).max(0.0));
            crate::usage::log_frame_at('r', wall_at(refresh));
            crate::usage::log_frame_at('D', wall_at(done));
        }
        let period = self.refresh_period.max(f64::EPSILON);
        let refreshes_late = ((done - refresh) / period).ceil().max(0.0);
        let shown = refresh + refreshes_late * period;
        if let Some((media, instant, wall)) = self.clock_base {
            let since = Duration::from_secs_f64((shown - media).max(0.0));
            self.gaps.frame(instant + since);
            crate::usage::log_frame_at('p', wall + since);
        }
    }

    /// Updates the toolbar's meters: frames shown, and the CPU and memory this process uses.
    fn count(&mut self) {
        let began = Instant::now();
        let seconds = self.counted.elapsed().as_secs_f64();
        log::trace!("{}", copy::frame_rate(self.frames, self.counted.elapsed()));
        let now = crate::usage::read();
        self.gui.fps = Some(f64::from(self.frames) / seconds);
        self.gui.cpu = crate::usage::cpu_percent(&self.usage, &now);
        self.gui.low_fps = self.gaps.one_percent_low();
        self.gui.arrived_low_fps = self
            .pacer
            .as_ref()
            .and_then(|_| self.arrived.one_percent_low());
        self.gui.gpu = crate::usage::gpu_percent();
        self.gui.memory_bytes = now.memory_bytes;
        self.usage = now;
        self.frames = 0;
        self.counted = Instant::now();
        if let Some(shown) = &self.shown {
            shown.window.request_redraw();
        }
        // How long the meters took on the window's thread (frame log only: 'c' start, 'C' end).
        crate::usage::log_frame_at('c', std::time::SystemTime::now() - began.elapsed());
        crate::usage::log_frame('C');
    }

    /// The mouse moved by this much, wherever the pointer is.
    fn mouse_moved(&mut self, dx: f64, dy: f64) {
        let touches = self.mapper.as_mut().filter(|map| map.wants_pointer());
        if let Some(touches) = touches.map(|map| map.pointer(dx, dy)) {
            self.apply(&touches);
        }
    }

    /// Lets go of everything held: the releases would go to another window.
    fn let_go(&mut self) {
        for code in std::mem::take(&mut self.held) {
            self.send(Command::Key {
                code,
                down: Some(false),
            });
        }
        if let Some(map) = self.mapper.as_mut() {
            let touches = map.release();
            self.apply(&touches);
        }
        self.drop_later_taps();
        self.touch(false);
        self.lift_wheel();
        self.modifiers = ModifiersState::empty();
    }

    /// The wheel's finger comes up now, if it is down.
    fn lift_wheel(&mut self) {
        if self.wheel.lift() {
            self.send(Command::Lift {
                finger: WHEEL_FINGER,
            });
        }
    }

    fn key(&mut self, key: KeyCode, down: bool) {
        // Whatever takes keys now (a shortcut, the editor), the map gets the release of one it
        // has down, or its finger would stay.
        if let Some(code) = linux_key(key)
            && !down
            && self.map_holds(code)
        {
            self.mapped(code, false);
            return;
        }
        // A key the guest has down still gets its release, below.
        if !release_owed(&self.held, key, down)
            && let Some(editor) = self.editor.as_mut()
            && editor.wants_key()
        {
            if down {
                editor.key(&key_name(key));
            }
            return;
        }
        if is_shortcut_modifier(key) {
            return;
        }
        if shortcut_held(self.modifiers)
            && let Some(shortcut) = shortcut(key, self.modifiers.shift_key())
        {
            if down {
                self.shortcut(shortcut);
            } else if let Some(code) = linux_key(key)
                && self.held.remove(&code)
            {
                // Pressed before the shortcut modifier: its release still goes to the guest.
                self.send(Command::Key {
                    code,
                    down: Some(false),
                });
            }
            return;
        }
        // A key the guest has down gets its release, even if the map took over meanwhile.
        if let Some(code) = linux_key(key)
            && ((!down && self.held.contains(&code)) || !self.mapped(code, down))
        {
            if down {
                self.held.insert(code);
            } else {
                self.held.remove(&code);
            }
            if down && code == crate::input::KEY_NUMLOCK {
                self.num_lock = !self.num_lock;
            } else if down && !self.num_lock && crate::input::needs_num_lock(code) {
                // Turned on for the first keypad digit, so it types one.
                self.num_lock = true;
                self.send(Command::Key {
                    code: crate::input::KEY_NUMLOCK,
                    down: None,
                });
            }
            self.send(Command::Key {
                code,
                down: Some(down),
            });
        }
    }
}

impl ApplicationHandler<Notice> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.shown.is_some() {
            return;
        }
        let monitor = event_loop.primary_monitor().map(|monitor| {
            let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
            (size.width, size.height)
        });
        // The size the user last gave the window, else one that suits the screen.
        let side = self.side_width();
        self.side_shown = side;
        let (width, height) = match self.sizes[0] {
            Some(size) => (size.width + side, size.height),
            None => initial_size(self.upright(), side, monitor),
        };
        let attributes = Window::default_attributes()
            .with_title(crate::window_title())
            .with_window_icon(crate::app_icon())
            .with_inner_size(LogicalSize::new(width, height));
        let shown = event_loop
            .create_window(attributes)
            .map_err(|err| err.to_string())
            .and_then(|window| {
                let window = Arc::new(window);
                let painter = Painter::new(event_loop, &window)?;
                crate::style::apply(&painter.ctx);
                Ok(Shown { window, painter })
            });
        match shown {
            Ok(shown) => {
                self.start_pacing(&shown);
                self.shown = Some(shown);
            }
            Err(why) => {
                self.failed = Some(why);
                event_loop.exit();
            }
        }
    }

    /// macOS tells the window it is about to quit (⌘Q, the Dock, logging out) before `exit` runs.
    /// A loop the window ended itself (the machine stopped) is an ordinary end, not a quit.
    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        if !event_loop.exiting() {
            // Android takes a few seconds to shut down, and nothing is drawn meanwhile.
            if let Some(shown) = &self.shown {
                shown.window.set_visible(false);
                // Sent to the screen now: the event loop that would do it is about to wait.
                // SAFETY: `+[CATransaction flush]` takes nothing, on the main thread.
                #[cfg(target_os = "macos")]
                unsafe {
                    let _: () = objc2::msg_send![objc2::class!(CATransaction), flush];
                }
            }
            quit_guarded();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, notice: Notice) {
        match notice {
            Notice::Frame => {
                self.frames += 1;
                self.frame_number += 1;
                crate::usage::log_frame('w');
                if let Some(pacer) = self.pacer.as_mut() {
                    // Kept, and drawn for the display refresh the pacer picks.
                    self.arrived.frame(Instant::now());
                    let held = self
                        .controller
                        .screen
                        .as_ref()
                        .and_then(|s| s.hold_latest())
                        // Two frames told of before this loop got to the first are one here.
                        .filter(|held| held.serial() != self.queued_serial);
                    if self.refreshed.elapsed() < crate::config::PACING_CLOCK_LOST {
                        let now = crate::pacing::media_time();
                        self.queued_serial =
                            held.as_ref().map_or(self.queued_serial, HeldFrame::serial);
                        if let Some(due) = held.and_then(|held| pacer.frame_arrived(now, held)) {
                            self.draw_paced(due);
                        }
                        return;
                    }
                }
                self.frame_waiting = true;
                self.gaps.frame(Instant::now());
            }
            Notice::Refresh { at, period } => {
                self.refresh_period = period;
                self.refreshed = Instant::now();
                self.refresh(at, period);
                return;
            }
            Notice::Stopped => event_loop.exit(),
            Notice::Foreground(package) => self.follow(&package),
            Notice::Typing(typing) => self.set_typing(typing),
            Notice::Rotated(turns) => self.rotated(turns),
            notice @ (Notice::Status(_) | Notice::Packages(_)) => self.gui.notice(notice),
            Notice::Copied(text) => {
                if let Some(shown) = self.shown.as_mut() {
                    shown.painter.set_clipboard_text(text);
                    self.gui.set_status(copy::gui::COPIED);
                    shown.window.request_redraw();
                }
            }
            // A stick reports far more often than the window needs drawing.
            Notice::Request(crate::ctl::WindowRequest::Pad(control, value)) => {
                self.pad(control, value);
                return;
            }
            Notice::Request(request) => self.request(event_loop, request),
            Notice::Filled { wanted, got } => {
                self.asking = false;
                if let Some(got) = got {
                    let changed = got != self.logical;
                    self.logical = got;
                    if changed {
                        self.reshape_keymap();
                    }
                    if let Some(screen) = &self.controller.screen {
                        screen.set_logical(got);
                    }
                    self.synced = true;
                    self.frame_waiting = true;
                }
                if got != Some(wanted) {
                    self.resized = Some(Instant::now() + crate::config::FILL_RETRY);
                }
            }
        }
        if let Some(shown) = &self.shown {
            shown.window.request_redraw();
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            self.mouse_moved(dx, dy);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.sync_pads();
        if self.shown.is_some() && self.counted.elapsed() >= crate::config::FRAME_RATE_PERIOD {
            self.count();
        }
        let Some(shown) = &self.shown else {
            return;
        };
        if !self.dropped.is_empty() {
            self.gui.add_files(std::mem::take(&mut self.dropped));
            shown.window.request_redraw();
        }
        let next_count = self.counted + crate::config::FRAME_RATE_PERIOD;
        let mut wake = Some(
            shown
                .painter
                .repaint_at
                .map_or(next_count, |at| at.min(next_count)),
        );
        if let Some(at) = shown.painter.repaint_at
            && at <= Instant::now()
        {
            shown.window.request_redraw();
            wake = None;
        }
        match self.wheel.step(Instant::now()) {
            crate::wheel::Step::Move(x, y) => self.send(Command::Touch {
                finger: WHEEL_FINGER,
                x,
                y,
            }),
            crate::wheel::Step::Lift => self.send(Command::Lift {
                finger: WHEEL_FINGER,
            }),
            crate::wheel::Step::Nothing => {}
        }
        if let Some(at) = self.wheel.next_step() {
            wake = Some(wake.map_or(at, |wake| wake.min(at)));
        }
        if let Some(at) = self.tick_map() {
            wake = Some(wake.map_or(at, |wake| wake.min(at)));
        }
        if let Some(resized) = self.resized {
            let settled = resized + crate::config::FILL_SETTLE;
            if settled <= Instant::now() {
                self.resized = None;
                self.fill();
            } else {
                wake = Some(wake.map_or(settled, |at| at.min(settled)));
            }
        }
        event_loop.set_control_flow(wake.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // The controls see every event; what happens over the picture belongs to the guest.
        let used = match self.shown.as_mut() {
            Some(shown) => shown.painter.on_event(&shown.window, &event),
            None => false,
        };
        let typing = self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.painter.ctx.egui_wants_keyboard_input());
        match event {
            // The machine is switched off; the window closes when it has stopped.
            // Android shuts down first; the window closes when the machine has stopped. A second
            // close pulls the plug.
            WindowEvent::CloseRequested if self.shutting_down => self.controller.power.off(),
            WindowEvent::CloseRequested => self.shut_down(),
            WindowEvent::RedrawRequested => self.draw(),
            // The picture moves when the window changes; draw now so clicks use where it is.
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.match_refresh();
                if let Some(shown) = &self.shown {
                    let window = &shown.window;
                    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
                    if let Some(size) = remembered_size(size, self.panel_width()) {
                        self.sizes[usize::from(self.turns % 2)] = Some(size);
                    }
                }
                self.touch(false);
                self.draw();
                self.resized = Some(Instant::now());
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = position;
                self.aim();
                self.reveal_toolbar();
                if self.touching {
                    self.touch(true);
                }
            }
            WindowEvent::Moved(_) => {
                // Maybe to another display.
                if let Some(window) = self.shown.as_ref().map(|shown| Arc::clone(&shown.window)) {
                    self.follow_display(&window);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                // The mouse's finger comes up with its button, whoever has the button by now.
                if !pressed && button == MouseButton::Left {
                    self.touch(false);
                }
                let over_picture = self.pointer_pixel().is_some();
                if let Some(editor) = self.editor.as_mut() {
                    // A button other than the left (which clicks the panel) binds while the
                    // editor waits for a key.
                    if let Some(name) = button_index(button)
                        .filter(|_| pressed && button != MouseButton::Left && editor.wants_key())
                        .and_then(crate::input::button_name)
                    {
                        editor.key(name);
                        if let Some(shown) = &self.shown {
                            shown.window.request_redraw();
                        }
                    }
                    return;
                }
                let index = button_index(button);
                let taken = (over_picture || self.grabbed || !pressed)
                    && index
                        .and_then(button_code)
                        .is_some_and(|code| self.mapped(code, pressed));
                // The mouse's back button is Android's Back, unless the key map has it. A Back
                // Android has down gets its release even if a map took the button meanwhile (one
                // loads when the app in front changes, as Back itself can make it).
                let back_down = self.held.contains(&crate::input::KEY_BACK);
                if button == MouseButton::Back && back_goes_to_android(taken, pressed, back_down) {
                    if pressed {
                        self.held.insert(crate::input::KEY_BACK);
                    } else {
                        self.held.remove(&crate::input::KEY_BACK);
                    }
                    self.send(Command::Key {
                        code: crate::input::KEY_BACK,
                        down: Some(pressed),
                    });
                }
                // The left button is the finger, unless the key map has the mouse or the button.
                if pressed && over_picture && !taken && !self.grabbed && button == MouseButton::Left
                {
                    self.touch(true);
                }
            }
            WindowEvent::CursorLeft { .. } => self.touch(false),
            // macOS reports the window minimized, or behind every other window, this way.
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                self.set_pacing();
                // Tell the control socket too: macOS stops waking this loop for its proxy
                // events while hidden, so window requests are refused rather than stalled.
                self.controller.occluded.store(occluded, Ordering::SeqCst);
                // Nobody sees its frames, so they are not fetched from the renderer meanwhile.
                if let Some(screen) = &self.controller.screen {
                    screen.watch(crate::frames::Watcher::Window, !occluded);
                }
                if !occluded {
                    // Back in sight: draw the frame that waited.
                    self.frame_waiting = true;
                    if let Some(shown) = &self.shown {
                        shown.window.request_redraw();
                    }
                }
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                if !focused {
                    self.let_go();
                }
                self.sync_pointer();
            }
            // One event per file of a drop: taken together in `about_to_wait`.
            WindowEvent::DroppedFile(path) => self.dropped.push(path),
            // egui counts its whole central panel, the picture's too, as using the wheel.
            WindowEvent::MouseWheel { delta, .. }
                if !used || self.grabbed || self.pointer_pixel().is_some() =>
            {
                let scroll = match delta {
                    MouseScrollDelta::LineDelta(_, lines) => Scroll::Turns(f64::from(lines)),
                    MouseScrollDelta::PixelDelta(moved) => Scroll::Pixels(moved.y),
                };
                match self.mapper.as_mut().filter(|map| map.active()) {
                    Some(map) => {
                        let touches = map.scroll(scroll);
                        self.apply(&touches);
                    }
                    None => self.wheel_scroll(scroll),
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::KeyboardInput { event, .. } if !event.repeat => {
                let PhysicalKey::Code(key) = event.physical_key else {
                    return;
                };
                let down = event.state == ElementState::Pressed;
                // A release of a key the guest has down always goes, even into a text field.
                let owed = !down
                    && linux_key(key)
                        .is_some_and(|code| self.held.contains(&code) || self.map_holds(code));
                if typing && !owed {
                    return;
                }
                self.key(key, down);
            }
            _ => {}
        }
    }
}

/// The window's event loop, before it runs. It has to be made, and run, on the program's first
/// thread; that is a rule of the host's window system.
pub struct WindowLoop(EventLoop<Notice>);

/// The machine a quit from macOS (⌘Q, the Dock, logging out) must not cut off.
/// Emptied once the window has shut the machine down itself.
static QUITTING: std::sync::Mutex<Option<Arc<Controller>>> = std::sync::Mutex::new(None);
static GUARDED: std::sync::Once = std::sync::Once::new();

/// A quit from macOS ends the process with `exit` without passing through the window: the guest
/// is not shut down, and gfxstream's threads crash on its locks as they are torn down. This shuts
/// Android down first, as closing the window does: writing out its disks alone loses what apps and
/// Android itself still hold in memory (a setting changed half a second ago). Then it ends the
/// process before anything is torn down under the machine. Does nothing once the window has shut
/// the machine down itself.
fn quit_guarded() {
    let controller = QUITTING.lock().ok().and_then(|mut held| held.take());
    if let Some(controller) = controller {
        controller.shut_down();
        // The process ends before the session is dropped, which would close a video under way.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(recorder) = &controller.recorder {
            recorder.shutdown();
        }
        // SAFETY: ends the process at once; nothing after this needs to run.
        unsafe { libc::_exit(0) };
    }
}

/// The window's `exiting` runs [`quit_guarded`] before `exit` is called at all. The exit handler
/// is the net under it, and alone is too late: a lock gfxstream first uses after the window
/// opened is torn down before a handler registered here gets its turn.
fn guard_quit(controller: &Arc<Controller>) {
    extern "C" fn on_exit() {
        quit_guarded();
    }
    if let Ok(mut held) = QUITTING.lock() {
        *held = Some(Arc::clone(controller));
    }
    // SAFETY: registers a plain function with no captured state, once.
    GUARDED.call_once(|| unsafe {
        libc::atexit(on_exit);
    });
}

/// The window has shut the machine down; a later `exit` is an ordinary one.
fn unguard_quit() {
    if let Ok(mut held) = QUITTING.lock() {
        *held = None;
    }
}

impl WindowLoop {
    pub fn new() -> Result<Self, VmmError> {
        let event_loop = EventLoop::<Notice>::with_user_event().build();
        event_loop
            .map(Self)
            .map_err(|err| VmmError::Device(copy::window_failed(&err)))
    }

    /// A way for other threads to send the window news.
    pub fn notifier(&self) -> impl Fn(Notice) + Send + Sync + Clone + 'static {
        let proxy: EventLoopProxy<Notice> = self.0.create_proxy();
        // After the window has closed there is nobody to tell, and that is fine.
        move |notice| {
            let _ = proxy.send_event(notice);
        }
    }

    /// Shows a window for a guest display of `guest` pixels and serves it until it is told
    /// `Notice::Stopped`. Closing the window switches the machine off through `controller`.
    /// Returns what the user asked for as the window closed.
    pub fn run(
        self,
        controller: Arc<Controller>,
        guest: (u32, u32),
        config: &crate::config::Config,
    ) -> Result<crate::Exit, VmmError> {
        let keymap = config.keymap.clone();
        let profiles = config.keymap_dir.clone();
        let instance = config.instance.clone();
        guard_quit(&controller);
        let notify = Arc::new(self.notifier());
        let link = self.notifier();
        *controller
            .window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(Box::new(move |request| link(Notice::Request(request))));
        let mapper = keymap
            .as_ref()
            .map(|path| keymap::load(path, guest, None))
            .transpose()
            .map_err(VmmError::Device)?;
        let fill_notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(self.notifier());
        let sizes_file = instance.as_deref().and_then(|name| {
            let root = crate::instance::root().ok()?;
            Some(
                crate::instance::dir(&root, name)
                    .ok()?
                    .join(WINDOW_SIZES_FILE),
            )
        });
        let sizes = sizes_file
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map_or([None; 2], |text| parse_sizes(&text));
        let mut gui = Gui::new(Arc::clone(&controller), notify, instance, keymap.as_deref());
        gui.set_keymap_dir(profiles.clone());
        let mut app = App {
            later_taps: spawn_later_taps(Arc::clone(&controller)),
            controller,
            guest,
            shown: None,
            gui,
            picture_texture: Picture::default(),
            frame_waiting: true,
            shared_offered: false,
            picture: None,
            shown_part: None,
            space: None,
            logical: None,
            screen_shape: crate::config::screen_shape(config.screen_shape).flatten(),
            synced: false,
            asking: false,
            // Android may still have a shape from an earlier run; the window finds out once it
            // shows something, and gives Android its own.
            resized: Some(Instant::now()),
            notify: fill_notify,
            pointer: PhysicalPosition::default(),
            touching: false,
            mapper,
            typing: false,
            foreground: None,
            keymap_in_use: keymap,
            profiles,
            editor: None,
            grabbed: false,
            failed: None,
            modifiers: ModifiersState::empty(),
            held: HashSet::new(),
            dropped: Vec::new(),
            device_turns: 0,
            exit: crate::Exit::Closed,
            side_shown: 0.0,
            toolbar_shown: false,
            toolbar_handle: false,
            handle_rect: None,
            overlay_rect: None,
            wheel: crate::wheel::WheelDrag::default(),
            num_lock: false,
            #[cfg(target_os = "macos")]
            refresh_matched: false,
            focused: true,
            occluded: false,
            turns: 0,
            sizes,
            sizes_file,
            usage: crate::usage::read(),
            shutting_down: false,
            frames: 0,
            counted: Instant::now(),
            gaps: crate::usage::FrameGaps::default(),
            pacer: None,
            paced: None,
            queued_serial: 0,
            drawn_serial: 0,
            refreshed: Instant::now(),
            refresh_period: 0.0,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            clock: None,
            arrived: crate::usage::FrameGaps::default(),
            frame_number: 0,
            clock_base: None,
        };
        let ran = self.0.run_app(&mut app);
        unguard_quit();
        if let Some(path) = &app.sizes_file
            && let Err(why) = crate::instance::write_atomic(path, format_sizes(&app.sizes))
        {
            log::warn!("{}", copy::window_sizes_not_saved(&why));
        }
        // The GPU objects go before the window they draw into.
        let render = app
            .shown
            .as_ref()
            .and_then(|shown| shown.painter.render_state());
        if let Some(screen) = &app.controller.screen {
            screen.set_shared(None);
        }
        app.picture_texture.release(render.as_ref());
        app.shown = None;
        *app.controller
            .window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        match (app.failed, ran) {
            (Some(why), _) => Err(VmmError::Device(copy::window_failed(&why))),
            (None, Err(err)) => Err(VmmError::Device(copy::window_failed(&err))),
            (None, Ok(())) => Ok(app.exit),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn window_sizes_survive_a_round_trip_and_bad_lines_are_no_size() {
        let sizes = [Some(LogicalSize::new(800.0, 1600.0)), None];
        assert_eq!(parse_sizes(&format_sizes(&sizes)), sizes);
        assert_eq!(
            parse_sizes("abc\n1300 585\n"),
            [None, Some(LogicalSize::new(1300.0, 585.0))]
        );
        assert_eq!(parse_sizes(""), [None, None]);
        // Too small to be a size someone chose.
        assert_eq!(parse_sizes("1 1\n"), [None, None]);
        assert_eq!(parse_sizes("inf 600\nNaN NaN\n"), [None, None]);
    }

    use super::*;

    const FORMAT_BGRX: u32 = 2;
    const FORMAT_RGBA: u32 = 67;

    #[test]
    fn a_long_status_after_a_short_one_is_not_squeezed_into_its_width() {
        use egui_kittest::kittest::Queryable;
        let long = "Saved /Users/someone/Desktop/proteus-1798103707539.mp4";
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(900.0, 900.0))
            .build_ui_state(|ui, said: &mut &str| status_ui(ui, said), "Recording…");
        harness.run();
        *harness.state_mut() = long;
        harness.run();
        let shown = harness.get_by_label(long).rect();
        assert!(shown.width() > 4.0 * shown.height(), "{shown:?}");
        assert!((shown.center().x - 450.0).abs() < 10.0, "{shown:?}");
        assert!(shown.max.y < 900.0, "{shown:?}");
    }

    #[test]
    fn picture_fills_the_side_that_runs_out_first_and_is_centred() {
        let space = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 360.0));
        let rect = fit(space, (1280, 720)).unwrap();
        assert_eq!(rect.min, egui::pos2(180.0, 0.0));
        assert_eq!(rect.size(), egui::vec2(640.0, 360.0));
        let tall = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(640.0, 1000.0));
        let rect = fit(tall, (1280, 720)).unwrap();
        assert_eq!(rect.min, egui::pos2(0.0, 320.0));
        assert!(fit(space, (0, 720)).is_none());
    }

    #[test]
    fn pointer_maps_to_the_guest_pixel_under_it_and_to_nothing_on_the_bars() {
        let rect = egui::Rect::from_min_size(egui::pos2(180.0, 0.0), egui::vec2(640.0, 360.0));
        let picture = (1280, 720);
        assert_eq!(
            guest_pixel(rect, picture, egui::pos2(180.0, 0.0)),
            Some((0, 0))
        );
        assert_eq!(
            guest_pixel(rect, picture, egui::pos2(819.9, 359.9)),
            Some((1279, 719))
        );
        assert_eq!(
            guest_pixel(rect, picture, egui::pos2(500.0, 180.0)),
            Some((640, 360))
        );
        assert_eq!(guest_pixel(rect, picture, egui::pos2(179.9, 10.0)), None);
        assert_eq!(guest_pixel(rect, picture, egui::pos2(820.1, 10.0)), None);
    }

    #[test]
    fn frame_becomes_an_upright_rgba_image() {
        // A 2x1 panel, red then blue, in a layout with blue first.
        let pixels = [0, 0, 255, 0, 255, 0, 0, 0];
        let frame = Frame {
            width: 2,
            height: 1,
            format: FORMAT_BGRX,
            pixels: &pixels,
        };
        let image = color_image(&frame, 0).unwrap();
        assert_eq!(image.size, [2, 1]);
        assert_eq!(image.pixels, [egui::Color32::RED, egui::Color32::BLUE]);
        // A quarter turn: the panel's right end is the top.
        let image = color_image(&frame, 1).unwrap();
        assert_eq!(image.size, [1, 2]);
        assert_eq!(image.pixels, [egui::Color32::BLUE, egui::Color32::RED]);
    }

    #[test]
    fn channel_order_follows_the_frames_format() {
        let pixels = [10, 20, 30, 0];
        let frame = Frame {
            width: 1,
            height: 1,
            format: FORMAT_RGBA,
            pixels: &pixels,
        };
        let image = color_image(&frame, 0).unwrap();
        assert_eq!(image.pixels, [egui::Color32::from_rgb(10, 20, 30)]);
    }

    #[test]
    fn frames_of_the_wrong_size_are_left_alone() {
        let pixels = [0u8; 4];
        let frame = Frame {
            width: 2,
            height: 1,
            format: FORMAT_RGBA,
            pixels: &pixels,
        };
        assert!(color_image(&frame, 0).is_none());
    }

    #[test]
    fn first_window_fits_the_monitor_and_never_grows_the_picture() {
        let share = crate::config::WINDOW_SCREEN_SHARE;
        let (width, height) = initial_size((720, 1280), 0.0, Some((1440.0, 900.0)));
        assert!((height - 900.0 * share).abs() < 1e-6);
        assert!((width / height - 720.0 / 1280.0).abs() < 1e-6);
        assert_eq!(
            initial_size((720, 1280), 0.0, Some((4000.0, 4000.0))),
            (720.0, 1280.0)
        );
        // Controls beside the picture widen the window, never shrink the picture.
        assert_eq!(
            initial_size((720, 1280), 112.0, Some((4000.0, 4000.0))),
            (832.0, 1280.0)
        );
    }

    #[test]
    fn a_turned_picture_keeps_its_scale_unless_the_monitor_is_too_small() {
        let toolbar = f64::from(TOOLBAR_WIDTH);
        // A 1080x1920 phone drawn at 0.6375 turns landscape: same scale, wide window.
        let (width, height) = turned_size((1920, 1080), 0.6375, toolbar, Some((2560.0, 1440.0)));
        assert!((width - (1920.0 * 0.6375 + toolbar)).abs() < 1e-6);
        assert!((height - 1080.0 * 0.6375).abs() < 1e-6);
        // On a small monitor it shrinks to fit.
        let share = crate::config::WINDOW_SCREEN_SHARE;
        let (width, _) = turned_size((1920, 1080), 0.6375, toolbar, Some((1280.0, 800.0)));
        assert!(width <= 1280.0 * share + 1e-6);
    }

    #[test]
    fn shortcuts_press_androids_buttons_and_leave_other_keys_alone() {
        use crate::input::{KEY_APPSELECT, KEY_BACK, KEY_HOMEPAGE};
        assert_eq!(
            shortcut(KeyCode::Backspace, false),
            Some(Shortcut::Button(KEY_BACK))
        );
        assert_eq!(
            shortcut(KeyCode::KeyH, true),
            Some(Shortcut::Button(KEY_HOMEPAGE))
        );
        // Without shift, ⌘H stays the Mac's "hide".
        assert_eq!(shortcut(KeyCode::KeyH, false), None);
        assert_eq!(
            shortcut(KeyCode::KeyO, false),
            Some(Shortcut::Button(KEY_APPSELECT))
        );
        assert_eq!(
            shortcut(KeyCode::ArrowRight, false),
            Some(Shortcut::Turn(true))
        );
        // ⌘Q quits the Mac way and is not taken.
        assert_eq!(shortcut(KeyCode::KeyQ, false), None);
        for key in [KEY_BACK, KEY_HOMEPAGE, KEY_APPSELECT] {
            assert!(crate::input::is_key(key), "{key}");
        }
    }

    #[test]
    fn remembered_window_size_leaves_out_the_panel_and_ignores_a_minimized_window() {
        let panel = f64::from(PANEL_WIDTH);
        let wide = LogicalSize::new(400.0 + panel, 800.0);
        assert_eq!(
            remembered_size(wide, panel),
            Some(LogicalSize::new(400.0, 800.0))
        );
        assert_eq!(remembered_size(LogicalSize::new(0.0, 0.0), 0.0), None);
        assert_eq!(remembered_size(LogicalSize::new(panel, 800.0), panel), None);
    }

    #[test]
    fn keys_map_by_position_to_linux_key_codes_the_guest_keyboard_has() {
        const KEY_Q: u16 = 16;
        const KEY_ENTER: u16 = 28;
        const KEY_SPACE: u16 = 57;
        const KEY_UP: u16 = 103;
        assert_eq!(linux_key(KeyCode::KeyQ), Some(KEY_Q));
        assert_eq!(linux_key(KeyCode::Enter), Some(KEY_ENTER));
        assert_eq!(linux_key(KeyCode::Space), Some(KEY_SPACE));
        assert_eq!(linux_key(KeyCode::ArrowUp), Some(KEY_UP));
        assert_eq!(linux_key(KeyCode::Fn), None);
        // Every key the window can send is one the guest's keyboard reports.
        for key in [
            KeyCode::Escape,
            KeyCode::KeyZ,
            KeyCode::F12,
            KeyCode::Delete,
            KeyCode::SuperRight,
            KeyCode::NumpadEnter,
            KeyCode::F13,
            KeyCode::F24,
            KeyCode::NumLock,
            KeyCode::ScrollLock,
            KeyCode::Pause,
            KeyCode::PrintScreen,
            KeyCode::NumpadEqual,
            KeyCode::NumpadComma,
            KeyCode::ContextMenu,
            KeyCode::IntlBackslash,
            KeyCode::IntlRo,
            KeyCode::IntlYen,
            KeyCode::KanaMode,
            KeyCode::Lang1,
            KeyCode::Lang2,
            KeyCode::AudioVolumeMute,
            KeyCode::AudioVolumeUp,
            KeyCode::AudioVolumeDown,
            KeyCode::MediaPlayPause,
            KeyCode::MediaTrackNext,
            KeyCode::MediaTrackPrevious,
            KeyCode::MediaStop,
        ] {
            assert!(crate::input::is_key(linux_key(key).unwrap()), "{key:?}");
        }
    }

    #[test]
    fn a_back_android_has_down_is_released_even_when_a_map_takes_the_button() {
        assert!(back_goes_to_android(false, true, false), "press, no map");
        assert!(
            !back_goes_to_android(true, true, false),
            "press the map takes"
        );
        assert!(
            back_goes_to_android(true, false, true),
            "release owed to Android"
        );
        assert!(
            !back_goes_to_android(true, false, false),
            "release the map pressed"
        );
    }

    #[test]
    fn the_handle_sits_small_at_the_pictures_right_edge_and_a_click_on_it_is_seen() {
        let edge = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(500.0, 600.0));
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .build_ui_state(
                |ui, seen: &mut (Option<egui::Rect>, bool)| {
                    let (rect, clicked) = toolbar_handle_ui(ui, edge, false);
                    seen.0 = Some(rect);
                    seen.1 |= clicked;
                },
                (None, false),
            );
        harness.run();
        let rect = harness.state().0.unwrap();
        let [width, height] = crate::config::TOOLBAR_HANDLE_SIZE;
        assert!(
            (rect.right() - edge.right()).abs() <= 1.0,
            "inside the picture's right edge: {rect:?}"
        );
        assert!(
            (rect.center().y - 300.0).abs() < 1.0,
            "centred down the side: {rect:?}"
        );
        assert!(
            // Its button may pad the width a little; it stays far narrower than the toolbar.
            rect.width() < TOOLBAR_WIDTH / 4.0
                && rect.width() >= width
                && (rect.height() - height).abs() < 1.0,
            "small: {rect:?}"
        );
        assert!(!harness.state().1, "nothing clicked yet");
        egui_kittest::kittest::Queryable::get_by_label(&harness, copy::gui::TOOLBAR_HANDLE).click();
        harness.run();
        assert!(harness.state().1, "the click opens the toolbar");
    }

    #[test]
    fn a_click_anywhere_on_a_paused_picture_continues() {
        use egui_kittest::kittest::Queryable;
        let mut harness = egui_kittest::Harness::builder().build_ui_state(
            |ui, clicked: &mut bool| {
                *clicked |= crate::style::paused(ui, ui.max_rect()).clicked();
            },
            false,
        );
        harness.run();
        harness.get_by_label(crate::copy::gui::CONTINUE).click();
        harness.run();
        assert!(*harness.state());
    }

    #[test]
    fn the_toolbar_sits_at_the_right_and_every_button_fits_inside_it() {
        const WINDOW: [f32; 2] = [800.0, 900.0];
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        let gui = Gui::new(Arc::new(Controller::default()), notify, None, None);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::Vec2::from(WINDOW))
            .build_ui_state(
                |ui, (gui, seen): &mut (Gui, Option<(egui::Rect, f32)>)| {
                    let right = ui.available_rect_before_wrap().right();
                    *seen = Some((toolbar_panel(ui, gui, &mut None, &mut Vec::new()), right));
                },
                (gui, None),
            );
        // In the windows' theme, whose fonts and sizes decide what fits.
        crate::style::apply(&harness.ctx);
        harness.run();
        let (panel, right) = harness.state().1.unwrap();
        assert!(
            panel.left() >= right - TOOLBAR_WIDTH - 1.0
                && (panel.width() - TOOLBAR_WIDTH).abs() <= 1.0,
            "at the right edge, as wide as the toolbar: {panel:?} right {right}"
        );
        for label in [
            copy::gui::BACK,
            copy::gui::VOLUME_UP,
            copy::gui::TURN_RIGHT,
            copy::gui::APPS,
            copy::gui::SETTINGS,
        ] {
            let button = egui_kittest::kittest::Queryable::get_by_label(&harness, label).rect();
            assert!(
                panel.contains_rect(button),
                "{label} inside the toolbar: {button:?} in {panel:?}"
            );
        }
    }

    #[test]
    fn in_full_screen_the_toolbar_lies_over_the_right_edge_with_every_button_inside() {
        let notify: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
        let gui = Gui::new(Arc::new(Controller::default()), notify, None, None);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 900.0))
            .build_ui_state(
                |ui, (gui, seen): &mut (Gui, Option<(egui::Rect, egui::Rect)>)| {
                    let area = ui.max_rect();
                    *seen = Some((toolbar_overlay(ui, gui, &mut Vec::new()), area));
                },
                (gui, None),
            );
        // In the windows' theme, whose fonts and sizes decide what fits.
        crate::style::apply(&harness.ctx);
        harness.run();
        let (toolbar, area) = harness.state().1.unwrap();
        assert!(
            (toolbar.right() - area.right()).abs() <= 1.0
                && (toolbar.width() - TOOLBAR_WIDTH).abs() <= 1.0
                && area.contains_rect(toolbar),
            "inside the right edge, toolbar wide: {toolbar:?} in {area:?}"
        );
        for label in [copy::gui::BACK, copy::gui::VOLUME_UP, copy::gui::TURN_RIGHT] {
            let button = egui_kittest::kittest::Queryable::get_by_label(&harness, label).rect();
            assert!(
                toolbar.contains_rect(button),
                "{label}: {button:?} in {toolbar:?}"
            );
        }
    }

    #[test]
    fn the_pictures_right_edge_brings_out_the_handle_and_moving_on_hides_it() {
        let edge = crate::config::TOOLBAR_REVEAL_EDGE;
        let past_handle =
            crate::config::TOOLBAR_HANDLE_SIZE[0] + crate::config::TOOLBAR_LEAVE_MARGIN + 1.0;
        assert!(handle_wanted(edge, false, false), "comes out at the edge");
        assert!(handle_wanted(0.0, false, false), "right on it too");
        assert!(
            handle_wanted(crate::config::TOOLBAR_HANDLE_SIZE[0], true, false),
            "stays while over it"
        );
        assert!(
            !handle_wanted(crate::config::TOOLBAR_HANDLE_SIZE[0], false, false),
            "but does not come out there"
        );
        assert!(
            !handle_wanted(past_handle, true, false),
            "goes back into the picture"
        );
        assert!(!handle_wanted(-1.0, true, false), "and over the toolbar");
        assert!(!handle_wanted(edge, false, true), "not during a drag");
        assert!(handle_wanted(past_handle, true, true), "nor hidden by one");
    }

    #[test]
    fn only_the_release_of_a_key_the_guest_has_down_is_owed() {
        let held = linux_key(KeyCode::KeyW).into_iter().collect();
        assert!(release_owed(&held, KeyCode::KeyW, false));
        assert!(!release_owed(&held, KeyCode::KeyW, true));
        assert!(!release_owed(&held, KeyCode::KeyE, false));
    }

    #[test]
    fn every_mouse_button_has_a_name_and_a_code() {
        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::Back,
            MouseButton::Forward,
            MouseButton::Other(5),
            MouseButton::Other(7),
        ] {
            let index = button_index(button).unwrap();
            assert!(crate::input::button_name(index).is_some(), "{button:?}");
            assert!(button_code(index).is_some(), "{button:?}");
        }
        assert_eq!(button_index(MouseButton::Other(8)), None);
    }
}
