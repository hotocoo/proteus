//! The settings form for one instance: its Android image (ROM) and kernel, memory, CPUs, screen,
//! graphics, sound, controls and network, saved to the instance's options and used when it next
//! starts. Shown by the launcher and by the running emulator's Settings panel.

use egui::Ui;

use crate::config::{self, style as tune};
use crate::copy::gui as text;
use crate::instance;
use crate::settings::{Gamepad, Settings, Sound};
use crate::style::{self, Pick};

/// Screen sizes offered, upright.
const DISPLAY_PRESETS: [(&str, (u32, u32)); 4] = [
    (text::DISPLAY_PHONE, (720, 1280)),
    (text::DISPLAY_PHONE_HD, (1080, 1920)),
    (text::DISPLAY_PHONE_TALL, (1080, 2400)),
    (text::DISPLAY_TABLET, (1200, 1920)),
];

/// What the user asked the form to do beyond saving.
/// The form's sections in the order it lays them out, each with the icon its name is shown with.
pub const SECTIONS: [(&str, crate::style::icons::Icon); 8] = {
    use crate::style::icons;
    [
        (text::ROM, icons::FOLDER),
        (text::PERFORMANCE, icons::CPU),
        (text::SCREEN, icons::PHONE),
        (text::GRAPHICS_AND_SOUND, icons::IMAGE),
        (text::CONTROLS, icons::GAMEPAD),
        (text::NETWORK, icons::GLOBE),
        (text::DATA, icons::LIST),
        (text::ADVANCED, icons::SLIDERS),
    ]
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Saved; start the instance again so the settings apply.
    Restart,
    /// Delete the instance's Android data and start it fresh.
    FactoryReset,
}

pub struct Form {
    /// The folder instances live in, and this one's name.
    root: std::path::PathBuf,
    name: String,
    settings: Settings,
    custom_display: (u32, u32),
    blocklists: String,
    allowlists: String,
    sync: String,
    other: String,
    /// The other instances, which "Send my input to" offers; read once, when the form opens.
    others: Vec<String>,
    /// What the search box holds: only sections that match it show.
    search: String,
    /// What the host has, as the form says it; read once, when the form opens.
    host_hint: String,
    /// The size of the instance's data disk now; read when the form opens and after a save.
    userdata_now: Option<u64>,
    /// The instance has its own copy of the system (read with `userdata_now`).
    own_system: bool,
    /// Bytes the host can give the instance's data (`instance::storage_room`); read with it.
    storage_room: Option<u64>,
    /// Whether this copy can grow and shrink the storage with what is in it kept.
    resizers: (bool, bool),
    /// Whether what is shown is what is saved.
    saved: bool,
    confirm_reset: bool,
    pub status: String,
}

/// What Settings says will happen to data already made when the storage is set to `wanted` GB
/// from `now`; `(grow, shrink)` is which of the two this copy can do.
fn storage_change_hint(
    wanted: u64,
    now: u64,
    dormant_system: bool,
    (grow, shrink): (bool, bool),
) -> Option<&'static str> {
    use std::cmp::Ordering;
    Some(match wanted.cmp(&now) {
        Ordering::Equal => return None,
        Ordering::Less if shrink => text::DATA_SIZE_NEEDS_RESET,
        Ordering::Less => text::DATA_SIZE_CANNOT_SHRINK,
        Ordering::Greater if !grow => text::DATA_SIZE_CANNOT_GROW,
        Ordering::Greater if dormant_system => text::DATA_SIZE_GROWS_NEEDS_WRITABLE,
        Ordering::Greater => text::DATA_SIZE_GROWS,
    })
}

/// What the storage slider offers: up to what the host can hold for the instance (`room` bytes),
/// never below the size it has now or the one saved; the fixed range where the host does not say.
fn storage_range(
    room: Option<u64>,
    now: Option<u64>,
    saved: u64,
    writable_system: bool,
) -> std::ops::RangeInclusive<u64> {
    let start = *config::USERDATA_GIB_RANGE.start();
    let Some(room) = room else {
        return start..=(*config::USERDATA_GIB_RANGE.end()).max(saved);
    };
    let now = now.map_or(0, |bytes| config::storage_gb(bytes, writable_system));
    let fits = config::storage_gb_within(room, writable_system).unwrap_or(start);
    start..=fits.max(now).max(saved).max(start)
}

impl Form {
    /// Reads the saved options of the instance `name`.
    pub fn open(name: &str) -> Result<Self, String> {
        let root = instance::root().map_err(|err| err.to_string())?;
        Self::open_in(root, name)
    }

    /// As `open`, for instances kept in `root`.
    pub fn open_in(root: std::path::PathBuf, name: &str) -> Result<Self, String> {
        let args = instance::args(&root, name).map_err(|err| err.to_string())?;
        let settings = Settings::from_args(&args);
        let others = instance::list(&root)
            .unwrap_or_default()
            .into_iter()
            .map(|(other, _)| other)
            .filter(|other| other != name)
            .collect();
        Ok(Self {
            host_hint: text::host_has(host_cpus(), host_memory_mib()),
            userdata_now: instance::userdata_bytes(&root, name),
            own_system: instance::has_own_system(&root, name),
            storage_room: instance::storage_room(&root, name),
            resizers: (
                config::bundled(config::GROW_TOOL).is_some(),
                config::bundled(config::SHRINK_TOOL).is_some(),
            ),
            root,
            name: name.to_owned(),
            custom_display: settings.display,
            blocklists: settings.blocklists.join("\n"),
            allowlists: settings.allowlists.join("\n"),
            sync: settings.sync.join("\n"),
            other: settings.other.join("\n"),
            others,
            search: String::new(),
            settings,
            saved: true,
            confirm_reset: false,
            status: String::new(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn save(&mut self) -> Result<(), String> {
        let lines = |text: &str| -> Vec<String> {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        };
        self.settings.blocklists = lines(&self.blocklists);
        self.settings.allowlists = lines(&self.allowlists);
        self.settings.sync = lines(&self.sync);
        self.settings.other = lines(&self.other);
        let args = self.settings.to_args();
        // Checked as the emulator will read them, so a mistake shows now and not at start.
        let mut check: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
        check.extend([
            config::DATA_DIR_OPTION.into(),
            config::CHECK_DATA_DIR.into(),
        ]);
        config::parse(check).map_err(|err| err.to_string())?;
        instance::set_args(&self.root, &self.name, &args).map_err(|err| err.to_string())?;
        self.userdata_now = instance::userdata_bytes(&self.root, &self.name);
        self.own_system = instance::has_own_system(&self.root, &self.name);
        self.storage_room = instance::storage_room(&self.root, &self.name);
        Ok(())
    }

    /// Shows the form. `running` says whether the instance is running now, which decides whether
    /// saving offers a restart.
    pub fn show(&mut self, ui: &mut Ui) -> Option<Action> {
        let mut action = None;
        let mut edited = false;
        ui.add(
            egui::TextEdit::singleline(&mut self.search)
                .hint_text(text::SEARCH_SETTINGS)
                .desired_width(f32::INFINITY),
        )
        .accessible_name(text::SEARCH_SETTINGS);
        let query = self.search.trim().to_lowercase();
        let shows = |title: &str| finds(&query, title);
        if !SECTION_WORDS.iter().any(|(title, _)| shows(title)) {
            style::hint(ui, text::NO_SETTING_FOUND);
        }
        let settings = &mut self.settings;
        // Cards in two columns on a wide page, each to the shorter one; one column otherwise.
        let width = ui.available_width();
        let two = width >= tune::TWO_COLUMNS_FROM;
        let column = if two {
            (width - tune::GAP) / 2.0
        } else {
            width
        };
        let top = ui.cursor().min;
        let child = |ui: &mut Ui, x: f32| {
            ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(egui::Rect::from_min_size(
                        top + egui::vec2(x, 0.0),
                        egui::vec2(column, f32::INFINITY),
                    ))
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            )
        };
        let mut left = child(ui, 0.0);
        let mut right = child(ui, column + tune::GAP);
        let mut numeral = text::NUMERALS.iter();
        let mut place = |left: &mut Ui, right: &mut Ui| -> (Option<&'static str>, bool) {
            let go_right = two && right.min_rect().bottom() < left.min_rect().bottom();
            (numeral.next().copied(), go_right)
        };

        if shows(text::ROM) {
            {
                let (n, r) = place(&mut left, &mut right);
                let ui = if r { &mut right } else { &mut left };
                style::numbered(ui, n, text::ROM, |ui| {
                    style::hint(ui, text::ROM_HINT);
                    style::label(ui, text::IMAGE_FOLDER);
                    edited |= style::path(
                        ui,
                        text::IMAGE_FOLDER,
                        &mut settings.android,
                        Pick::Folder,
                        text::IMAGE_FOLDER_HINT,
                    );
                    style::label(ui, text::KERNEL);
                    edited |= style::path(
                        ui,
                        text::KERNEL,
                        &mut settings.kernel,
                        Pick::File,
                        text::KERNEL_HINT,
                    );
                });
            }
        }

        if shows(text::PERFORMANCE) {
            {
                let (n, r) = place(&mut left, &mut right);
                let ui = if r { &mut right } else { &mut left };
                style::numbered(ui, n, text::PERFORMANCE, |ui| {
                    style::label(ui, text::PRESETS);
                    ui.horizontal_wrapped(|ui| {
                        for (label, preset) in [
                            (text::PRESET_GAMING, &config::PRESET_GAMING),
                            (text::PRESET_BALANCED, &config::PRESET_BALANCED),
                            (text::PRESET_LOW_END, &config::PRESET_LOW_END),
                        ] {
                            if ui.button(label).clicked() {
                                apply_preset(settings, preset);
                                edited = true;
                            }
                        }
                    });
                    style::hint(ui, text::PRESETS_HINT);
                    edited |= ui
                        .add(
                            egui::Slider::new(&mut settings.ram_mib, config::RAM_MIB_RANGE)
                                .step_by(config::RAM_MIB_STEP)
                                .suffix(text::MIB)
                                .text(text::MEMORY),
                        )
                        .changed();
                    edited |= ui
                        .add(
                            egui::Slider::new(&mut settings.vcpus, config::VCPUS_RANGE)
                                .text(text::CPUS),
                        )
                        .changed();
                    style::hint(ui, &self.host_hint);
                });
            }
        }

        if shows(text::SCREEN) {
            {
                let (n, r) = place(&mut left, &mut right);
                let ui = if r { &mut right } else { &mut left };
                style::numbered(ui, n, text::SCREEN, |ui| {
                    for (label, size) in DISPLAY_PRESETS {
                        edited |= ui
                            .radio_value(&mut settings.display, size, text::preset(label, size))
                            .changed();
                    }
                    ui.horizontal(|ui| {
                        let custom = &mut self.custom_display;
                        ui.label(text::CUSTOM);
                        ui.add(egui::DragValue::new(&mut custom.0).range(config::DISPLAY_RANGE))
                            .accessible_name(text::CUSTOM_WIDTH);
                        ui.label(text::BY);
                        ui.add(egui::DragValue::new(&mut custom.1).range(config::DISPLAY_RANGE))
                            .accessible_name(text::CUSTOM_HEIGHT);
                        if ui.button(text::USE_SIZE).clicked() {
                            settings.display = *custom;
                            edited = true;
                        }
                    });
                    style::hint(ui, text::SCREEN_HINT);
                    style::label(ui, text::FRAME_RATE);
                    ui.horizontal_wrapped(|ui| {
                        for rate in
                            std::iter::once(config::NATIVE_REFRESH).chain(config::REFRESH_CHOICES)
                        {
                            edited |= ui
                                .radio_value(&mut settings.refresh_hz, rate, text::hz(rate))
                                .changed();
                        }
                    });
                    style::hint(ui, text::FRAME_RATE_HINT);
                    // Elsewhere frames always go up as they come.
                    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
                        edited |= ui
                            .checkbox(&mut settings.fast_response, text::FAST_RESPONSE)
                            .changed();
                        style::hint(ui, text::FAST_RESPONSE_HINT);
                    }
                    style::label(ui, text::SCREEN_SHAPE);
                    ui.horizontal_wrapped(|ui| {
                        for (shape, _) in config::SCREEN_SHAPES {
                            let label = if shape == config::SCREEN_SHAPE_FREE {
                                text::SCREEN_SHAPE_FREE
                            } else {
                                shape
                            };
                            edited |= ui
                                .radio_value(&mut settings.screen_shape, shape.to_owned(), label)
                                .changed();
                        }
                    });
                    style::hint(ui, text::SCREEN_SHAPE_HINT);
                });
            }
        }

        if shows(text::GRAPHICS_AND_SOUND) {
            {
                let (n, r) = place(&mut left, &mut right);
                let ui = if r { &mut right } else { &mut left };
                style::numbered(ui, n, text::GRAPHICS_AND_SOUND, |ui| {
                    edited |= ui.checkbox(&mut settings.gpu, text::USE_GPU).changed();
                    style::hint(ui, text::GPU_HINT);
                    style::row(ui, text::SOUND, |ui| {
                        for (value, label) in [
                            (Sound::On, text::SOUND_ON),
                            (Sound::Muted, text::SOUND_MUTED),
                            (Sound::Off, text::SOUND_OFF),
                        ] {
                            edited |= ui.radio_value(&mut settings.sound, value, label).changed();
                        }
                    });
                    edited |= ui
                        .checkbox(&mut settings.microphone, text::MICROPHONE)
                        .changed();
                    style::hint(ui, text::MICROPHONE_HINT);
                });
            }
        }

        if shows(text::CONTROLS) {
            {
                let (n, r) = place(&mut left, &mut right);
                let ui = if r { &mut right } else { &mut left };
                style::numbered(ui, n, text::CONTROLS, |ui| {
                    style::label(ui, text::GAMEPAD);
                    ui.horizontal_wrapped(|ui| {
                        let always = (1..=config::MAX_GAMEPADS)
                            .map(|count| (Gamepad::Always(count), text::gamepads_always(count)));
                        for (value, label) in
                            std::iter::once((Gamepad::Auto, text::GAMEPAD_AUTO.to_owned()))
                                .chain(always)
                                .chain([(Gamepad::Never, text::GAMEPAD_NEVER.to_owned())])
                        {
                            edited |= ui
                                .radio_value(&mut settings.gamepad, value, label)
                                .changed();
                        }
                    });
                    style::hint(ui, text::GAMEPADS_HINT);
                    style::label(ui, text::KEYMAP_FILE);
                    edited |= style::path(
                        ui,
                        text::KEYMAP_FILE,
                        &mut settings.keymap,
                        Pick::File,
                        text::KEYMAP_PATH_HINT,
                    );
                    style::label(ui, text::KEYMAP_FOLDER);
                    edited |= style::path(
                        ui,
                        text::KEYMAP_FOLDER,
                        &mut settings.keymap_dir,
                        Pick::Folder,
                        text::KEYMAP_FOLDER_HINT,
                    );
                    style::label(ui, text::SYNC);
                    style::hint(ui, text::SYNC_HINT);
                    edited |= sync_picker(ui, &self.others, &mut self.sync);
                });
            }
        }

        if shows(text::NETWORK) {
            {
                let (n, r) = place(&mut left, &mut right);
                let ui = if r { &mut right } else { &mut left };
                style::numbered(ui, n, text::NETWORK, |ui| {
                    edited |= ui
                        .checkbox(&mut settings.network, text::NETWORK_ON)
                        .changed();
                    edited |= ui
                        .checkbox(&mut settings.allow_quic, text::ALLOW_QUIC)
                        .changed();
                    edited |= ui
                        .checkbox(&mut settings.host_loopback, text::HOST_LOOPBACK)
                        .on_hover_text(text::HOST_LOOPBACK_HINT)
                        .changed();
                    style::row(ui, text::ADB_PORT, |ui| {
                        edited |= ui
                            .add(
                                egui::DragValue::new(&mut settings.adb_port)
                                    .range(config::ADB_PORT_RANGE),
                            )
                            .accessible_name(text::ADB_PORT)
                            .changed();
                    });
                    style::label(ui, text::BLOCKLISTS);
                    edited |= style::path_list(
                        ui,
                        text::BLOCKLISTS,
                        &mut self.blocklists,
                        Pick::File,
                        text::ONE_FILE_PER_LINE,
                    );
                    style::label(ui, text::ALLOWLISTS);
                    edited |= style::path_list(
                        ui,
                        text::ALLOWLISTS,
                        &mut self.allowlists,
                        Pick::File,
                        text::ONE_FILE_PER_LINE,
                    );
                });
            }
        }

        if shows(text::DATA) {
            {
                let (n, r) = place(&mut left, &mut right);
                let ui = if r { &mut right } else { &mut left };
                style::numbered(ui, n, text::DATA, |ui| {
                    let range = storage_range(
                        self.storage_room,
                        self.userdata_now,
                        settings.userdata_gib,
                        settings.writable_system,
                    );
                    let top = *range.end();
                    edited |= ui
                        .add(
                            egui::Slider::new(&mut settings.userdata_gib, range)
                                .suffix(text::GIB)
                                .text(text::DATA_SIZE),
                        )
                        .changed();
                    if self.storage_room.is_some() {
                        style::hint(ui, &text::data_size_room(top));
                    }
                    match self.userdata_now {
                        Some(bytes) => {
                            let now = config::storage_gb(bytes, settings.writable_system);
                            style::hint(ui, &text::data_size_now(now));
                            if let Some(hint) = storage_change_hint(
                                settings.userdata_gib,
                                now,
                                self.own_system && !settings.writable_system,
                                self.resizers,
                            ) {
                                style::hint(ui, hint);
                            }
                        }
                        None => style::hint(ui, text::DATA_SIZE_HINT),
                    }
                    edited |= ui
                        .checkbox(&mut settings.writable_system, text::WRITABLE_SYSTEM)
                        .changed();
                    style::hint(ui, text::WRITABLE_SYSTEM_HINT);
                    if settings.gpu {
                        edited |= ui
                            .checkbox(&mut settings.wait_for_shaders, text::WAIT_FOR_SHADERS)
                            .changed();
                        style::hint(ui, text::WAIT_FOR_SHADERS_HINT);
                    }
                });
            }
        }

        if shows(text::ADVANCED) {
            {
                let (n, r) = place(&mut left, &mut right);
                let ui = if r { &mut right } else { &mut left };
                style::numbered(ui, n, text::ADVANCED, |ui| {
                    style::label(ui, text::LOG_LEVEL);
                    ui.horizontal_wrapped(|ui| {
                        edited |= ui
                            .radio_value(&mut settings.log_level, String::new(), text::LOG_DEFAULT)
                            .changed();
                        for level in config::LOG_LEVELS {
                            edited |= ui
                                .radio_value(&mut settings.log_level, level.to_owned(), level)
                                .changed();
                        }
                    });
                    style::label(ui, text::OTHER_OPTIONS);
                    edited |= ui
                        .add(
                            egui::TextEdit::multiline(&mut self.other)
                                // Command-line options: DM Mono keeps their double hyphens apart.
                                .font(egui::TextStyle::Monospace)
                                .desired_rows(config::LIST_ROWS)
                                .desired_width(f32::INFINITY),
                        )
                        .accessible_name(text::OTHER_OPTIONS)
                        .changed();
                    style::hint(ui, text::OTHER_OPTIONS_HINT);
                    ui.label(egui::RichText::new(text::HELP_COMMAND).monospace());
                });
            }
        }

        // The page goes on below the taller column.
        // One column leaves the right one empty, a point that must not widen the page.
        let used = if two {
            left.min_rect().union(right.min_rect())
        } else {
            left.min_rect()
        };
        ui.advance_cursor_after_rect(used);
        if shows(text::DATA) {
            ui.add_space(tune::SECTION_GAP);
            style::well_card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        style::title(ui, text::RESET_TITLE, tune::SECTION_TITLE_SIZE);
                        style::hint(ui, text::RESET_SURE);
                        self.points_stay(ui);
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if style::danger_quiet(ui, text::FACTORY_RESET) {
                            self.confirm_reset = true;
                        }
                    });
                });
            });
        }
        if edited {
            self.saved = false;
        }
        if self.confirm_reset {
            let (sure, dismissed) =
                style::dialog(ui.ctx(), crate::copy::RESET_ID, text::RESET_TITLE, |ui| {
                    style::hint(ui, text::RESET_SURE);
                    self.points_stay(ui);
                    ui.add_space(tune::GAP);
                    let mut sure = None;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if style::danger(ui, text::RESET_CONFIRM) {
                            sure = Some(true);
                        }
                        if ui.button(text::KEEP).clicked() {
                            sure = Some(false);
                        }
                    });
                    sure
                });
            if sure == Some(true) {
                action = Some(Action::FactoryReset);
            }
            if sure.is_some() || dismissed {
                self.confirm_reset = false;
            }
        }
        action
    }

    /// Said beside a factory reset when it leaves restore points behind.
    fn points_stay(&self, ui: &mut Ui) {
        if instance::point_count(&self.root, &self.name) > 0 {
            style::hint(ui, text::RESET_KEEPS_POINTS);
        }
    }

    /// Whether the save bar has anything to show: changes to save, news of the last save, or, for a
    /// running instance, that changes wait for a restart.
    pub fn save_bar_shown(&self, running: bool) -> bool {
        !self.saved || !self.status.is_empty() || running
    }

    /// Save (and restart, when `running`) and Undo changes, with what the last of them did: the
    /// bar the window keeps at the bottom, below the settings as they scroll.
    pub fn save_bar(&mut self, ui: &mut Ui, running: bool) -> Option<Action> {
        let mut action = None;
        ui.add_space(tune::GAP);
        ui.horizontal(|ui| {
            if !self.saved {
                style::hint(ui, text::UNSAVED_CHANGES);
            }
            // Undo and Save at the right, Save outermost, as the design's foot has them.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if running {
                    text::SAVE_AND_RESTART
                } else {
                    text::SAVE
                };
                if !self.saved && style::primary(ui, label) {
                    match self.save() {
                        Ok(()) => {
                            self.saved = true;
                            self.status = text::SETTINGS_SAVED.to_owned();
                            if running {
                                action = Some(Action::Restart);
                            }
                        }
                        Err(why) => self.status = why,
                    }
                }
                if !self.saved && ui.button(text::REVERT).clicked() {
                    match Self::open_in(self.root.clone(), &self.name) {
                        Ok(form) => *self = form,
                        Err(why) => self.status = why,
                    }
                }
            });
        });
        if !self.status.is_empty() {
            style::hint(ui, &self.status);
        }
        if running {
            style::hint(ui, text::APPLIES_ON_RESTART);
        }
        ui.add_space(tune::GAP);
        action
    }
}

/// Puts `preset`'s values in `settings`, keeping CPUs and memory to what this computer can spare.
pub(crate) fn apply_preset(settings: &mut Settings, preset: &config::Preset) {
    let cpus = u32::try_from(host_cpus()).unwrap_or(u32::MAX);
    fit_preset(settings, preset, cpus, host_memory_mib());
}

/// `apply_preset` on a computer with `cpus` CPUs and `memory_mib` of memory; zero means unknown.
fn fit_preset(settings: &mut Settings, preset: &config::Preset, cpus: u32, memory_mib: u64) {
    // A few are left to the computer, but Android never gets one alone where there are two.
    let spare_cpus = cpus
        .saturating_sub(config::PRESET_HOST_CPUS_KEPT)
        .max(config::PRESET_MIN_VCPUS.min(cpus));
    // In the memory slider's steps: firmware holds some back, so hosts report odd amounts.
    let step = config::RAM_MIB_STEP as u64;
    let memory = memory_mib / config::PRESET_HOST_MEMORY_SHARE / step * step;
    settings.vcpus = if cpus == 0 {
        preset.vcpus
    } else {
        preset.vcpus.min(spare_cpus)
    };
    settings.ram_mib = if memory_mib == 0 {
        preset.ram_mib
    } else {
        preset.ram_mib.min(memory.max(config::PRESET_MIN_RAM_MIB))
    };
    settings.refresh_hz = preset.refresh_hz;
    settings.gpu = preset.gpu;
}

fn host_cpus() -> usize {
    std::thread::available_parallelism().map_or(0, usize::from)
}

/// This machine's memory, in MiB; zero if it cannot be read.
#[cfg(windows)]
fn host_memory_mib() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: a zeroed MEMORYSTATUSEX with its length set is what the call expects.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: as above; the call only writes `status`.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return 0;
    }
    status.ullTotalPhys >> 20
}

/// This machine's memory, in MiB; zero if it cannot be read.
#[cfg(unix)]
fn host_memory_mib() -> u64 {
    const MIB: u64 = 1 << 20;
    // SAFETY: sysconf only reads system values.
    let (pages, page) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    (u64::try_from(pages).unwrap_or(0) * u64::try_from(page).unwrap_or(0)) / MIB
}

/// What a search finds each section by: its title and the names of what it holds.
const SECTION_WORDS: [(&str, &[&str]); 8] = [
    (text::ROM, &[text::IMAGE_FOLDER, text::KERNEL]),
    (
        text::PERFORMANCE,
        &[text::CPUS, text::MEMORY, text::PRESETS, text::PRESET_GAMING],
    ),
    (
        text::SCREEN,
        &[
            text::FRAME_RATE,
            text::SCREEN_SHAPE,
            text::CUSTOM_WIDTH,
            text::CUSTOM_HEIGHT,
        ],
    ),
    (text::GRAPHICS_AND_SOUND, &[text::SOUND, text::USE_GPU]),
    (
        text::CONTROLS,
        &[
            text::GAMEPAD,
            text::KEYMAP_FILE,
            text::KEYMAP_FOLDER,
            text::SYNC,
        ],
    ),
    (
        text::NETWORK,
        &[
            text::NETWORK_ON,
            text::ALLOW_QUIC,
            text::HOST_LOOPBACK,
            text::ADB_PORT,
            text::BLOCKLISTS,
            text::ALLOWLISTS,
        ],
    ),
    (
        text::DATA,
        &[
            text::DATA_SIZE,
            text::FACTORY_RESET,
            text::WRITABLE_SYSTEM,
            text::WAIT_FOR_SHADERS,
        ],
    ),
    (text::ADVANCED, &[text::LOG_LEVEL, text::OTHER_OPTIONS]),
];

/// Whether the section titled `title` matches the lower-cased search `query` (empty: all do).
fn finds(query: &str, title: &str) -> bool {
    query.is_empty()
        || SECTION_WORDS
            .iter()
            .filter(|(section, _)| *section == title)
            .flat_map(|(section, words)| std::iter::once(section).chain(words.iter()))
            .any(|word| word.to_lowercase().contains(query))
}

/// A box for each other instance, ticked when `sync` (names, one a line) has it. Names of
/// instances that are gone are kept. True when the list changed.
fn sync_picker(ui: &mut Ui, others: &[String], sync: &mut String) -> bool {
    if others.is_empty() {
        style::hint(ui, text::NO_OTHER_INSTANCES);
        return false;
    }
    let mut names: Vec<String> = sync
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let mut changed = false;
    for other in others {
        let mut on = names.contains(other);
        if ui.checkbox(&mut on, other.as_str()).changed() {
            changed = true;
            if on {
                names.push(other.clone());
            } else {
                names.retain(|name| name != other);
            }
        }
    }
    if changed {
        *sync = names.join("\n");
    }
    changed
}

#[cfg(test)]
mod tests {
    use egui_kittest::kittest::Queryable;

    use super::*;

    #[test]
    fn gaming_is_fitted_to_the_machine() {
        // CPUs and MiB as hosts report them, then what Gaming gives Android there.
        for (cpus, memory, vcpus, ram) in [
            (8, 8192, 6, 4096),   // 8 GB MacBook Air
            (8, 16384, 6, 8192),  // 16 GB laptop
            (16, 65536, 8, 8192), // large desktop
            (32, 131_072, 8, 8192),
            (8, 7_900, 6, 3904), // "8 GB" with some held by firmware
            (4, 4096, 2, 2048),  // small laptop
            (4, 3_000, 2, 2048),
            (2, 8192, 2, 4096),
            (1, 2048, 1, 2048),
            (0, 0, 8, 8192), // nothing known
        ] {
            let mut settings = Settings::from_args(&[]);
            fit_preset(&mut settings, &config::PRESET_GAMING, cpus, memory);
            assert_eq!(
                (settings.vcpus, settings.ram_mib),
                (vcpus, ram),
                "{cpus} CPUs, {memory} MiB"
            );
            assert!(settings.gpu);
        }
    }

    #[test]
    fn the_storage_slider_reaches_what_the_host_can_hold_and_never_below_the_size_now() {
        let gb = |n: u64| config::userdata_bytes(n, true).unwrap();
        assert_eq!(
            storage_range(Some(gb(600)), Some(gb(256)), 256, true),
            4..=600
        );
        // Little room left: the top stays at the size the instance has and the one saved.
        assert_eq!(
            storage_range(Some(gb(100)), Some(gb(256)), 256, true),
            4..=256
        );
        assert_eq!(storage_range(Some(gb(100)), None, 300, true), 4..=300);
        // The host does not say: the fixed range.
        assert_eq!(
            storage_range(None, None, 64, true),
            config::USERDATA_GIB_RANGE
        );
    }

    #[test]
    #[ignore = "renders review images; needs a GPU and PROTEUS_UI_REVIEW"]
    fn review_settings() {
        let root = std::env::temp_dir().join(format!("proteus-review-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let args = ["--android", "/images", "--kernel", "/k"].map(str::to_owned);
        instance::create(&root, "phone", &args, std::path::Path::new("/")).unwrap();
        let form = Form::open_in(root.clone(), "phone").unwrap();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(config::PANEL_WIDTH, 3200.0))
            .build_ui_state(
                |ui, form: &mut Form| {
                    form.show(ui);
                    form.save_bar(ui, false);
                },
                form,
            );
        crate::style::review(&mut harness, "settings");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn storage_change_is_offered_only_with_its_program() {
        let hint = |wanted, tools| storage_change_hint(wanted, 64, false, tools);
        assert_eq!(hint(64, (false, false)), None);
        assert_eq!(hint(128, (true, false)), Some(text::DATA_SIZE_GROWS));
        assert_eq!(
            storage_change_hint(128, 64, true, (true, true)),
            Some(text::DATA_SIZE_GROWS_NEEDS_WRITABLE)
        );
        assert_eq!(hint(128, (false, true)), Some(text::DATA_SIZE_CANNOT_GROW));
        assert_eq!(hint(32, (false, true)), Some(text::DATA_SIZE_NEEDS_RESET));
        assert_eq!(hint(32, (true, false)), Some(text::DATA_SIZE_CANNOT_SHRINK));
    }

    #[test]
    fn settings_are_saved_as_options_the_emulator_reads() {
        let root = std::env::temp_dir().join(format!("proteus-form-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let args = ["--android", "/images", "--kernel", "/k"].map(str::to_owned);
        instance::create(&root, "phone", &args, std::path::Path::new("/")).unwrap();
        let form = Form::open_in(root.clone(), "phone").unwrap();
        // Laid out as the window's Settings panel lays it out.
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1200.0, 3200.0))
            .build_ui_state(
                |ui, (form, inner, content): &mut (Form, f32, f32)| {
                    egui::Panel::right("panel")
                        .resizable(false)
                        .exact_size(config::PANEL_WIDTH)
                        .show(ui, |ui| {
                            *inner = ui.available_width();
                            form.save_bar(ui, false);
                            let shown = egui::ScrollArea::vertical().show(ui, |ui| form.show(ui));
                            *content = shown.content_size.x;
                        });
                },
                (form, 0.0, 0.0),
            );
        // Laid out in the windows' theme: its fonts and padding decide what fits.
        crate::style::apply(&harness.ctx);
        // A long blocklist path stays inside the panel too.
        harness.state_mut().0.blocklists = format!("/{}/list.txt", "folder".repeat(40));
        harness.run();
        let (_, inner, content) = *harness.state();
        assert!(content <= inner, "settings: {content} wider than {inner}");
        harness.get_by_label(text::USE_GPU).click();
        harness.run();
        harness.state_mut().0.sync = "farm".to_owned();
        harness.get_by_label(text::WRITABLE_SYSTEM).click();
        harness.run();
        harness.get_by_label(text::SAVE).click();
        harness.run();
        assert_eq!(harness.state().0.status, text::SETTINGS_SAVED);
        // No data made yet: the size applies when it is.
        assert!(harness.query_by_label(text::DATA_SIZE_HINT).is_some());
        let saved = instance::args(&root, "phone").unwrap();
        assert!(saved.contains(&"--gpu".to_owned()), "{saved:?}");
        assert!(saved.contains(&"--writable-system".to_owned()), "{saved:?}");
        assert!(
            saved.windows(2).any(|pair| pair == ["--sync", "farm"]),
            "{saved:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn search_lists_and_instance_boxes_need_no_typing_of_options() {
        let root = std::env::temp_dir().join(format!("proteus-form-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let args = ["--android", "/images", "--kernel", "/k"].map(str::to_owned);
        for name in ["phone", "farm"] {
            instance::create(&root, name, &args, std::path::Path::new("/")).unwrap();
        }
        let form = Form::open_in(root.clone(), "phone").unwrap();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(config::PANEL_WIDTH, 2400.0))
            .build_ui_state(
                |ui, form: &mut Form| {
                    egui::ScrollArea::vertical().show(ui, |ui| form.show(ui));
                },
                form,
            );
        harness.run();
        // Every other instance is a box to tick, and ticking it adds its name.
        harness.get_by_label("farm").click();
        harness.run();
        assert_eq!(harness.state().sync, "farm");
        // A blocklist is added from the field beside Add, and removed with its button.
        harness.state_mut().search = "block".to_owned();
        harness.run();
        assert!(
            harness.query_by_label(text::IMAGE_FOLDER).is_none(),
            "ROM hidden"
        );
        assert!(
            harness.query_by_label(text::NETWORK_ON).is_some(),
            "network shown"
        );
        // The heading comes first, then the field named after it.
        harness
            .get_all_by_label(text::BLOCKLISTS)
            .last()
            .unwrap()
            .click();
        harness.run();
        harness
            .get_all_by_label(text::BLOCKLISTS)
            .last()
            .unwrap()
            .type_text("/lists/ads.txt");
        harness.run();
        harness
            .get_all_by_label(text::ADD_ITEM)
            .next()
            .unwrap()
            .click();
        harness.run();
        assert_eq!(harness.state().blocklists, "/lists/ads.txt");
        harness.get_by_label(text::REMOVE_ITEM).click();
        harness.run();
        assert_eq!(harness.state().blocklists, "");
        // A search that matches nothing says so.
        harness.state_mut().search = "zzz".to_owned();
        harness.run();
        assert!(harness.query_by_label(text::NO_SETTING_FOUND).is_some());
        let _ = std::fs::remove_dir_all(root);
    }
}
