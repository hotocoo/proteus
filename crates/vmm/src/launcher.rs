//! The window `proteus` opens with no arguments (and when the app is opened from the Finder): the
//! instances, each with Start, Stop, Settings and Delete, and a form to make a new one from an
//! Android image folder.

use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{RichText, Ui};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

use crate::config::{self, style as tune};
use crate::copy::gui as text;
use crate::painter::Painter;
use crate::settings_ui::{Action, Form};
use crate::style::{self, Pick};
use crate::{copy, instance, update};

/// One instance as the list shows it.
struct Entry {
    name: String,
    running: bool,
    image: String,
    /// Has its own writable copy of the system partitions, which Google's apps need.
    writable_system: bool,
}

#[derive(Default)]
struct NewInstance {
    name: String,
    image: String,
    kernel: String,
    gpu: bool,
}

struct Launcher {
    window: Option<(Arc<Window>, Painter)>,
    entries: Vec<Entry>,
    listed_at: Option<Instant>,
    new: NewInstance,
    /// Whether the New instance dialog is open.
    creating: bool,
    /// The instance whose settings are open.
    form: Option<Form>,
    /// The instance whose deletion waits for a second click.
    confirm_delete: Option<String>,
    status: String,
    failed: Option<String>,
    /// The update the Update button started, while it runs.
    updating: Option<std::thread::JoinHandle<Result<update::Outcome, String>>>,
    /// The instance the Add Google button is installing into, while it runs.
    adding_google: Option<(String, std::thread::JoinHandle<Result<(), String>>)>,
    /// The instance a Play Protect button asked, what it asked, and the answer, while it runs.
    play_protect_job: Option<(String, Ask, GuestJob)>,
    /// The instance whose device ID the Play Protect section shows, and that ID.
    play_protect: Option<(String, String)>,
    /// Instances this launcher started, while their program runs: Start stays off for them even
    /// before their control socket is up, so a second click cannot start a second copy.
    started: std::collections::HashMap<String, std::process::Child>,
}

/// A question to the guest running on its own thread, and its answer.
type GuestJob = std::thread::JoinHandle<Result<String, String>>;

/// What a Play Protect button asks the guest.
#[derive(Clone, Copy)]
enum Ask {
    DeviceId,
    RefreshPlayStore,
}

/// The instance names in use, for a new instance's default name.
fn free_name(entries: &[Entry]) -> String {
    (1..)
        .map(|n| {
            if n == 1 {
                config::DEFAULT_INSTANCE.to_owned()
            } else {
                format!("{}{n}", config::DEFAULT_INSTANCE)
            }
        })
        .find(|name| entries.iter().all(|entry| entry.name != *name))
        .unwrap_or_default()
}

/// The options a new instance starts with.
pub fn new_args(image: &str, kernel: &str, gpu: bool) -> Vec<String> {
    let mut args = vec![config::ANDROID_OPTION.to_owned(), image.trim().to_owned()];
    if !kernel.trim().is_empty() {
        args.extend([config::KERNEL_OPTION.to_owned(), kernel.trim().to_owned()]);
    }
    if gpu {
        args.push(config::GPU_OPTION.to_owned());
    }
    args
}

/// Runs the release's Google installer on the running instance `name`; blocks until it is done.
fn add_google(name: &str) -> Result<(), String> {
    let (_, script) = config::bundled(config::GOOGLE_INSTALLER)
        .ok_or_else(|| text::ADD_GOOGLE_NO_SCRIPT.to_owned())?;
    let program = std::env::current_exe().map_err(|err| err.to_string())?;
    let ran = crate::no_console_window(&mut std::process::Command::new("sh"))
        .arg(script)
        .arg(name)
        .env(config::GOOGLE_INSTALLER_PROGRAM_VARIABLE, program)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|err| err.to_string())?;
    if ran.status.success() {
        return Ok(());
    }
    // The script's last complaint says what went wrong.
    let said = String::from_utf8_lossy(&ran.stderr);
    Err(said
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .to_owned())
}

/// Runs `command` in the guest shell of the running instance `name`; gives back what it printed.
fn guest_shell(name: &str, command: &str) -> Result<String, String> {
    let socket = instance::root()
        .and_then(|root| instance::socket(&root, name))
        .map_err(|err| err.to_string())?;
    let mut printed = Vec::new();
    let request = crate::ctl::Command::Shell(command.to_owned()).to_string();
    let reply = crate::ctl::request(&socket, &request, &mut printed)
        .map_err(|err| copy::file(&socket, &err))?;
    if reply != copy::CTL_OK {
        return Err(reply);
    }
    Ok(String::from_utf8_lossy(&printed).trim().to_owned())
}

/// The device ID Google Play services registered, if what the guest printed is one.
fn device_id(printed: &str) -> Result<String, String> {
    if printed.is_empty() || !printed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(text::PLAY_PROTECT_NO_ID.to_owned());
    }
    Ok(printed.to_owned())
}

/// Asks the running instance `name` what `ask` wants to know or do.
fn play_protect(name: &str, ask: Ask) -> Result<String, String> {
    match ask {
        Ask::DeviceId => device_id(&guest_shell(name, config::PLAY_PROTECT_ID_QUERY)?),
        Ask::RefreshPlayStore => guest_shell(name, config::PLAY_STORE_REFRESH),
    }
}

/// Starts the instance `name` as its own program, so it keeps running if the launcher closes.
fn start(name: &str) -> Result<std::process::Child, String> {
    let program = std::env::current_exe().map_err(|err| err.to_string())?;
    // Nobody reads the launcher's own output, so why an instance quit would be lost.
    let log = instance::root()
        .and_then(|root| instance::log(&root, name))
        .and_then(std::fs::File::create)
        .map_err(|err| err.to_string())?;
    let errors = log.try_clone().map_err(|err| err.to_string())?;
    crate::no_console_window(&mut std::process::Command::new(program))
        .args([config::INSTANCE_SUBCOMMAND, config::INSTANCE_START, name])
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(errors)
        .spawn()
        .map_err(|err| err.to_string())
}

impl Launcher {
    fn refresh(&mut self) {
        let fresh = self
            .listed_at
            .is_some_and(|at| at.elapsed() < config::LAUNCHER_REFRESH);
        if fresh {
            return;
        }
        self.listed_at = Some(Instant::now());
        // Waiting on an ended program also lets the system forget it.
        self.started
            .retain(|_, child| matches!(child.try_wait(), Ok(None)));
        let Ok(root) = instance::root() else {
            return;
        };
        let listed = instance::list(&root).unwrap_or_default();
        self.entries = listed
            .into_iter()
            .map(|(name, running)| {
                let settings = instance::args(&root, &name)
                    .map(|args| crate::settings::Settings::from_args(&args))
                    .ok();
                Entry {
                    name,
                    running,
                    image: settings
                        .as_ref()
                        .map(|s| s.android.clone())
                        .unwrap_or_default(),
                    writable_system: settings.is_some_and(|s| s.writable_system),
                }
            })
            .collect();
        if self.new.name.is_empty() {
            self.new.name = free_name(&self.entries);
        }
    }

    fn ui(&mut self, ui: &mut Ui) {
        self.refresh();
        egui::Panel::top(copy::LAUNCHER_HEADER_ID).show(ui, |ui| {
            ui.add_space(tune::GAP);
            style::inscription(ui, copy::LAUNCHER_TITLE);
            ui.horizontal(|ui| {
                ui.heading(text::LAUNCHER_TITLE);
                ui.add_space(tune::GAP);
                let idle = self.updating.is_none();
                let label = if idle { text::UPDATE } else { text::UPDATING };
                let clicked = ui
                    .add_enabled(idle, egui::Button::new(label))
                    .on_hover_text(text::UPDATE_HINT)
                    .clicked();
                if clicked {
                    self.updating = Some(std::thread::spawn(update::update));
                }
                // An empty launcher offers it in its empty state instead.
                if !self.entries.is_empty() {
                    let room = egui::vec2(ui.available_width(), tune::ROW_HEIGHT);
                    let end = egui::Layout::right_to_left(egui::Align::Center);
                    ui.allocate_ui_with_layout(room, end, |ui| {
                        if style::primary(ui, text::NEW_INSTANCE) {
                            self.creating = true;
                            // The dialog shows what its own Create and start said, not older news.
                            self.status.clear();
                        }
                    });
                }
            });
            style::hint(ui, text::LAUNCHER_SUBTITLE);
            ui.add_space(tune::GAP);
        });
        if self.updating.as_ref().is_some_and(|job| job.is_finished())
            && let Some(job) = self.updating.take()
        {
            self.status = match job.join() {
                Ok(Ok(update::Outcome::UpToDate(tag))) => copy::up_to_date(&tag),
                Ok(Ok(update::Outcome::Updated(tag))) => copy::updated(&tag),
                Ok(Err(why)) => why,
                Err(_) => copy::UPDATE_STOPPED.to_owned(),
            };
        } else if self.updating.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        if self
            .adding_google
            .as_ref()
            .is_some_and(|(_, job)| job.is_finished())
            && let Some((name, job)) = self.adding_google.take()
        {
            self.status = match job.join() {
                Ok(Ok(())) => text::google_added(&name),
                Ok(Err(why)) => text::google_failed(&name, &why),
                Err(_) => text::google_failed(&name, copy::UPDATE_STOPPED),
            };
        } else if self.adding_google.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        if self
            .play_protect_job
            .as_ref()
            .is_some_and(|(_, _, job)| job.is_finished())
            && let Some((name, ask, job)) = self.play_protect_job.take()
        {
            self.status = match (ask, job.join()) {
                (Ask::DeviceId, Ok(Ok(id))) => {
                    let status = text::play_protect_id(&name);
                    self.play_protect = Some((name, id));
                    status
                }
                (Ask::RefreshPlayStore, Ok(Ok(_))) => text::play_store_refreshed(&name),
                (_, Ok(Err(why))) => why,
                (_, Err(_)) => copy::UPDATE_STOPPED.to_owned(),
            };
        } else if self.play_protect_job.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        if !self.status.is_empty() {
            egui::Panel::bottom(copy::STATUS_ID).show(ui, |ui| {
                ui.label(&self.status);
            });
        }
        // An instance's settings keep Save at the window's foot, below them as they scroll.
        let running = self.form.as_ref().is_some_and(|form| {
            self.entries
                .iter()
                .any(|e| e.name == form.name() && e.running)
        });
        if let Some(form) = self
            .form
            .as_mut()
            .filter(|form| form.save_bar_shown(running))
        {
            let saved = egui::Panel::bottom(copy::SAVE_BAR_ID)
                .show(ui, |ui| form.save_bar(ui, running))
                .inner;
            if saved == Some(Action::Restart) {
                self.status = text::RESTART_FROM_WINDOW.to_owned();
            }
        }
        // Beside an instance's settings, their sections by name: a click brings one into view.
        if self.form.is_some() {
            egui::Panel::left(copy::SECTIONS_ID)
                .resizable(false)
                .exact_size(tune::SECTION_NAV_WIDTH)
                .show(ui, |ui| {
                    ui.add_space(tune::SECTION_GAP);
                    let width = ui.available_width();
                    for (title, icon) in crate::settings_ui::SECTIONS {
                        if style::nav(ui, width, icon, title, false).clicked() {
                            style::jump_to(ui.ctx(), title);
                        }
                    }
                });
        }
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                if let Some(form) = self.form.as_mut() {
                    let mut close = false;
                    ui.horizontal(|ui| {
                        if style::back(ui, text::BACK_TO_LIST).clicked() {
                            close = true;
                        }
                        ui.heading(text::settings_for(form.name()));
                    });
                    let name = form.name().to_owned();
                    let running = self.entries.iter().any(|e| e.name == name && e.running);
                    match form.show(ui) {
                        Some(Action::FactoryReset) => {
                            self.status = factory_reset(&name, running);
                        }
                        Some(Action::Restart) => {
                            self.status = text::RESTART_FROM_WINDOW.to_owned();
                        }
                        None => {}
                    }
                    if close {
                        self.form = None;
                    }
                    return;
                }
                self.instances(ui);
                self.play_protect_section(ui);
            });
        });
        self.create(ui.ctx());
        self.delete_dialog(ui.ctx());
    }

    /// Starts asking the instance `name` what `ask` wants, without blocking the window.
    fn ask_play_protect(&mut self, name: &str, ask: Ask) {
        let job = std::thread::spawn({
            let name = name.to_owned();
            move || play_protect(&name, ask)
        });
        self.play_protect_job = Some((name.to_owned(), ask, job));
    }

    /// The device ID and the steps that get a running instance's Play Store certified.
    fn play_protect_section(&mut self, ui: &mut Ui) {
        let Some((name, id)) = self.play_protect.clone() else {
            return;
        };
        if !self.entries.iter().any(|e| e.name == name && e.running) {
            return;
        }
        style::section(ui, text::PLAY_PROTECT, |ui| {
            style::hint(ui, text::PLAY_PROTECT_STEPS);
            for (label, value) in [
                (text::DEVICE_ID, id.as_str()),
                (text::REGISTER_PAGE, config::PLAY_PROTECT_REGISTER_URL),
            ] {
                ui.horizontal(|ui| {
                    ui.label(label);
                    ui.label(RichText::new(value).monospace());
                    if ui.button(text::COPY).clicked() {
                        ui.ctx().copy_text(value.to_owned());
                    }
                });
            }
            let idle = self.play_protect_job.is_none();
            if ui
                .add_enabled(idle, egui::Button::new(text::REFRESH_PLAY_STORE))
                .clicked()
            {
                self.ask_play_protect(&name, Ask::RefreshPlayStore);
            }
        });
    }

    /// The instances as cards, two to a row, each with its actions; an empty state when there
    /// are none.
    fn instances(&mut self, ui: &mut Ui) {
        ui.add_space(tune::SECTION_GAP);
        if self.entries.is_empty() {
            let gold = style::color(style::palette(ui.visuals()).accent);
            style::well_card(ui, |ui| {
                ui.vertical_centered(|ui| {
                    let (niche, _) = ui.allocate_exact_size(
                        egui::Vec2::splat(tune::EMPTY_ICON_SIZE),
                        egui::Sense::hover(),
                    );
                    style::icon(ui.painter(), niche, style::icons::TEMPLE, gold);
                    style::display(ui, text::NO_INSTANCES_TITLE);
                    style::hint(ui, text::NO_INSTANCES);
                    ui.add_space(tune::GAP);
                    if style::primary(ui, text::NEW_INSTANCE) {
                        self.creating = true;
                        self.status.clear();
                    }
                });
            });
            return;
        }
        style::inscription(ui, text::INSTANCES);
        let mut open = None;
        let mut ask_id = None;
        let mut to_start = None;
        let per_row = tune::CARDS_PER_ROW;
        let width = (ui.available_width() - tune::GAP * (per_row - 1) as f32) / per_row as f32;
        for row in self.entries.chunks(per_row) {
            ui.horizontal_top(|ui| {
                for entry in row {
                    let column = egui::Layout::top_down(egui::Align::Min);
                    ui.allocate_ui_with_layout(egui::vec2(width, 0.0), column, |ui| {
                        ui.set_width(width);
                        style::plinth_card(ui, |ui| {
                            let p = style::palette(ui.visuals());
                            ui.horizontal(|ui| {
                                let (mark, _) = ui.allocate_exact_size(
                                    egui::Vec2::splat(tune::ICON_SIZE),
                                    egui::Sense::hover(),
                                );
                                let ink = if entry.running {
                                    p.accent
                                } else {
                                    p.ink_subtle
                                };
                                style::icon(
                                    ui.painter(),
                                    mark,
                                    style::icons::PHONE,
                                    style::color(ink),
                                );
                                style::title(ui, &entry.name, tune::SECTION_TITLE_SIZE);
                                let word = if entry.running {
                                    text::RUNNING
                                } else {
                                    text::STOPPED
                                };
                                style::state(ui, word, entry.running);
                            });
                            if !entry.image.is_empty() {
                                style::hint(ui, &entry.image);
                            }
                            ui.horizontal_wrapped(|ui| {
                                if entry.running {
                                    if ui.button(text::STOP).clicked() {
                                        self.status = stop(&entry.name);
                                        self.listed_at = None;
                                    }
                                } else if self.started.contains_key(&entry.name) {
                                    ui.add_enabled(false, egui::Button::new(text::START));
                                } else if style::primary(ui, text::START) {
                                    to_start = Some(entry.name.clone());
                                }
                                if ui.button(text::SETTINGS).clicked() {
                                    open = Some(entry.name.clone());
                                }
                                if entry.running {
                                    let idle = self.adding_google.is_none();
                                    let clicked = ui
                                        .add_enabled(idle, egui::Button::new(text::ADD_GOOGLE))
                                        .on_hover_text(text::ADD_GOOGLE_HINT)
                                        .clicked();
                                    if clicked && !entry.writable_system {
                                        self.status = text::ADD_GOOGLE_NEEDS_WRITABLE.to_owned();
                                    } else if clicked {
                                        let name = entry.name.clone();
                                        self.status = text::adding_google(&name);
                                        let job = std::thread::spawn({
                                            let name = name.clone();
                                            move || add_google(&name)
                                        });
                                        self.adding_google = Some((name, job));
                                    }
                                    let clicked = ui
                                        .add_enabled(
                                            self.play_protect_job.is_none(),
                                            egui::Button::new(text::PLAY_PROTECT),
                                        )
                                        .on_hover_text(text::PLAY_PROTECT_HINT)
                                        .clicked();
                                    if clicked {
                                        ask_id = Some(entry.name.clone());
                                    }
                                } else if style::danger_quiet(ui, text::DELETE) {
                                    self.confirm_delete = Some(entry.name.clone());
                                }
                            });
                        });
                    });
                }
            });
            ui.add_space(tune::GAP);
        }
        if let Some(name) = open {
            match Form::open(&name) {
                Ok(form) => self.form = Some(form),
                Err(why) => self.status = why,
            }
        }
        if let Some(name) = ask_id {
            self.ask_play_protect(&name, Ask::DeviceId);
        }
        if let Some(name) = to_start {
            self.status = self.start(&name);
            self.listed_at = None;
        }
    }

    /// Asks whether to delete the instance its card offered to delete.
    fn delete_dialog(&mut self, ctx: &egui::Context) {
        let Some(name) = self.confirm_delete.clone() else {
            return;
        };
        let (sure, dismissed) = style::dialog(ctx, copy::DELETE_ID, text::DELETE_SURE, |ui| {
            style::hint(ui, &name);
            ui.add_space(tune::GAP);
            let mut sure = None;
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if style::danger(ui, text::DELETE) {
                    sure = Some(true);
                }
                if ui.button(text::KEEP).clicked() {
                    sure = Some(false);
                }
            });
            sure
        });
        if sure == Some(true) {
            self.status = delete(&name);
            self.listed_at = None;
        }
        if sure.is_some() || dismissed {
            self.confirm_delete = None;
        }
    }

    /// The New instance dialog: a name, the Android image, how to get one, and Create and
    /// start, which closes it once the instance is starting.
    fn create(&mut self, ctx: &egui::Context) {
        if !self.creating {
            return;
        }
        let (choice, dismissed) =
            style::dialog(ctx, copy::NEW_INSTANCE_ID, text::NEW_INSTANCE, |ui| {
                style::row(ui, text::NAME, |ui| {
                    ui.text_edit_singleline(&mut self.new.name)
                        .accessible_name(text::NAME);
                });
                style::label(ui, text::IMAGE_FOLDER);
                style::path(
                    ui,
                    text::IMAGE_FOLDER,
                    &mut self.new.image,
                    Pick::Folder,
                    text::IMAGE_FOLDER_HINT,
                );
                style::label(ui, text::KERNEL);
                style::path(
                    ui,
                    text::KERNEL,
                    &mut self.new.kernel,
                    Pick::File,
                    text::KERNEL_HINT,
                );
                ui.checkbox(&mut self.new.gpu, text::USE_GPU);
                ui.separator();
                style::label(ui, text::GET_ANDROID);
                style::hint(ui, text::GET_ANDROID_HINT);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(config::ANDROID_IMAGES_URL).monospace());
                    if ui.button(text::COPY).clicked() {
                        ui.ctx().copy_text(config::ANDROID_IMAGES_URL.to_owned());
                    }
                });
                if !self.status.is_empty() {
                    style::hint(ui, &self.status);
                }
                ui.add_space(tune::GAP);
                let mut choice = None;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if style::primary(ui, text::CREATE_AND_START) {
                        choice = Some(true);
                    }
                    if ui.button(text::CANCEL_NEW).clicked() {
                        choice = Some(false);
                    }
                });
                choice
            });
        match choice {
            Some(true) => match self.make() {
                Ok(status) => {
                    self.status = status;
                    self.creating = false;
                    self.listed_at = None;
                }
                Err(why) => self.status = why,
            },
            Some(false) => self.creating = false,
            None if dismissed => self.creating = false,
            None => {}
        }
    }

    /// Makes the new instance and starts it: the status line once it is starting, or why not.
    fn make(&mut self) -> Result<String, String> {
        let name = self.new.name.trim().to_owned();
        if self.new.image.trim().is_empty() {
            return Err(text::NEEDS_IMAGE.to_owned());
        }
        let args = new_args(&self.new.image, &self.new.kernel, self.new.gpu);
        let mut check: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
        check.extend([
            config::DATA_DIR_OPTION.into(),
            config::CHECK_DATA_DIR.into(),
        ]);
        if let Err(err) = config::parse(check) {
            return Err(err.to_string());
        }
        let made = instance::root().and_then(|root| {
            let cwd = std::env::current_dir()?;
            instance::create(&root, &name, &args, &cwd)
        });
        made.map_err(|err| err.to_string())?;
        self.new = NewInstance::default();
        Ok(self.start(&name))
    }

    /// Starts `name` and keeps hold of its program; gives the status line.
    fn start(&mut self, name: &str) -> String {
        match start(name) {
            Ok(child) => {
                self.started.insert(name.to_owned(), child);
                text::starting(name)
            }
            Err(why) => why,
        }
    }
}

/// Asks the instance to shut down. The answer only comes once it has, which can take a while, so
/// that waits on a thread of its own and not in the window; a failure goes to the log.
fn stop(name: &str) -> String {
    let socket = instance::root().and_then(|root| instance::socket(&root, name));
    let socket = match socket {
        Ok(socket) => socket,
        Err(err) => return err.to_string(),
    };
    let stopping = std::thread::Builder::new()
        .name(copy::SHUTDOWN_REQUEST_THREAD.into())
        .spawn(move || {
            let stopped =
                crate::ctl::request(&socket, crate::ctl::WORD_SHUTDOWN, &mut std::io::sink());
            if let Err(err) = stopped {
                log::warn!("{}", copy::file(&socket, &err));
            }
        });
    match stopping {
        Ok(_) => text::stopping(name),
        Err(err) => copy::thread(&err),
    }
}

fn delete(name: &str) -> String {
    let removed = instance::root().and_then(|root| {
        instance::remove(
            &root,
            name,
            true,
            &mut std::io::sink(),
            &mut std::io::empty(),
        )
    });
    match removed {
        Ok(_) => text::deleted(name),
        Err(err) => err.to_string(),
    }
}

/// Deletes the Android data of a stopped instance, so it starts as a new phone.
fn factory_reset(name: &str, running: bool) -> String {
    if running {
        return text::STOP_FIRST.to_owned();
    }
    let wiped = instance::root().and_then(|root| instance::wipe_data(&root, name));
    match wiped {
        Ok(()) => text::reset_done(name),
        Err(err) => err.to_string(),
    }
}

impl ApplicationHandler for Launcher {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title(copy::LAUNCHER_TITLE)
            .with_window_icon(crate::app_icon())
            .with_inner_size(LogicalSize::new(
                config::LAUNCHER_SIZE.0,
                config::LAUNCHER_SIZE.1,
            ));
        let made = event_loop
            .create_window(attributes)
            .map_err(|err| err.to_string())
            .and_then(|window| {
                let window = Arc::new(window);
                let painter = Painter::new(event_loop, &window)?;
                style::apply(&painter.ctx);
                Ok((window, painter))
            });
        match made {
            Ok(window) => self.window = Some(window),
            Err(why) => {
                self.failed = Some(why);
                event_loop.exit();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // The list is read again now and then, so instances started or stopped elsewhere show.
        let next = self
            .listed_at
            .map_or_else(Instant::now, |at| at + config::LAUNCHER_REFRESH);
        let at = self
            .window
            .as_ref()
            .and_then(|(_, painter)| painter.repaint_at)
            .map_or(next, |at| at.min(next));
        if at <= Instant::now()
            && let Some((window, _)) = &self.window
        {
            window.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(at.max(Instant::now() + MIN_WAIT)));
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some((window, painter)) = self.window.as_mut() else {
            return;
        };
        painter.on_event(window, &event);
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                let window = Arc::clone(window);
                let mut painter = self.window.take().map(|(_, painter)| painter);
                if let Some(painter) = painter.as_mut() {
                    painter.paint(&window, |ui| self.ui(ui));
                }
                self.window = painter.map(|painter| (window, painter));
            }
            _ => {}
        }
    }
}

/// Shortest wait between two looks at the list, so an idle launcher costs nothing.
const MIN_WAIT: Duration = Duration::from_millis(16);

/// Shows the launcher until it is closed.
pub fn run() -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|err| err.to_string())?;
    let mut launcher = Launcher {
        window: None,
        entries: Vec::new(),
        listed_at: None,
        new: NewInstance {
            gpu: true,
            ..NewInstance::default()
        },
        form: None,
        confirm_delete: None,
        creating: false,
        status: String::new(),
        failed: None,
        updating: None,
        adding_google: None,
        play_protect_job: None,
        play_protect: None,
        started: std::collections::HashMap::new(),
    };
    let ran = event_loop.run_app(&mut launcher);
    launcher.window = None;
    match (launcher.failed, ran) {
        (Some(why), _) => Err(why),
        (None, Err(err)) => Err(err.to_string()),
        (None, Ok(())) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use egui_kittest::kittest::Queryable;

    use super::*;

    #[test]
    fn the_launcher_refuses_an_instance_without_an_image() {
        let launcher = Launcher {
            window: None,
            entries: Vec::new(),
            // Listed just now, so the test does not read this machine's instances.
            listed_at: Some(Instant::now()),
            new: NewInstance::default(),
            form: None,
            confirm_delete: None,
            creating: false,
            status: String::new(),
            failed: None,
            updating: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: std::collections::HashMap::new(),
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(720.0, 900.0))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        harness.get_by_label(text::NEW_INSTANCE).click();
        harness.run();
        harness.get_by_label(text::CREATE_AND_START).click();
        harness.run();
        assert_eq!(harness.state().status, text::NEEDS_IMAGE);
    }

    #[test]
    #[ignore = "renders review images; needs a GPU and PROTEUS_UI_REVIEW"]
    fn review_launcher() {
        let entry = |name: &str, running| Entry {
            name: name.to_owned(),
            running,
            image: String::new(),
            writable_system: false,
        };
        let launcher = Launcher {
            window: None,
            entries: vec![entry("android", true), entry("phone", false)],
            listed_at: Some(Instant::now()),
            new: NewInstance::default(),
            form: None,
            confirm_delete: None,
            creating: false,
            status: String::new(),
            failed: None,
            updating: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: std::collections::HashMap::new(),
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(720.0, 900.0))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        crate::style::review(&mut harness, "launcher");
        harness.state_mut().creating = true;
        crate::style::review(&mut harness, "launcher-new-instance");
        harness.state_mut().creating = false;
        harness.state_mut().confirm_delete = Some("phone".to_owned());
        crate::style::review(&mut harness, "launcher-delete");
        harness.state_mut().confirm_delete = None;
        let root =
            std::env::temp_dir().join(format!("proteus-review-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let args = ["--android", "/images", "--kernel", "/k"].map(str::to_owned);
        instance::create(&root, "phone", &args, std::path::Path::new("/")).unwrap();
        harness.state_mut().form = Some(Form::open_in(root.clone(), "phone").unwrap());
        crate::style::review(&mut harness, "launcher-settings");
        harness.state_mut().form = None;
        std::fs::remove_dir_all(&root).unwrap();
        harness.state_mut().entries.clear();
        crate::style::review(&mut harness, "launcher-empty");
    }

    #[test]
    fn an_instances_settings_keep_save_at_the_windows_foot() {
        let root = std::env::temp_dir().join(format!("proteus-launch-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let args = ["--android", "/images", "--kernel", "/k"].map(str::to_owned);
        instance::create(&root, "phone", &args, std::path::Path::new("/")).unwrap();
        let launcher = Launcher {
            window: None,
            entries: vec![Entry {
                name: "phone".to_owned(),
                running: false,
                image: String::new(),
                writable_system: false,
            }],
            listed_at: Some(Instant::now()),
            new: NewInstance::default(),
            creating: false,
            form: Some(Form::open_in(root.clone(), "phone").unwrap()),
            confirm_delete: None,
            status: String::new(),
            failed: None,
            updating: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: std::collections::HashMap::new(),
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(720.0, 2400.0))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        crate::style::apply(&harness.ctx);
        harness.run();
        harness.get_by_label(text::USE_GPU).click();
        harness.run();
        let save = harness.get_by_label(text::SAVE).rect();
        assert!(save.top() > 1200.0, "Save at the window's foot: {save:?}");
        harness.get_by_label(text::SAVE).click();
        harness.run();
        assert!(harness.query_by_label(text::SETTINGS_SAVED).is_some());
        let saved = instance::args(&root, "phone").unwrap();
        assert!(saved.contains(&"--gpu".to_owned()), "{saved:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_section_names_beside_the_settings_bring_each_into_view() {
        use egui_kittest::kittest::NodeT as _;
        let root = std::env::temp_dir().join(format!("proteus-launch-nav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let args = ["--android", "/images", "--kernel", "/k"].map(str::to_owned);
        instance::create(&root, "phone", &args, std::path::Path::new("/")).unwrap();
        let launcher = Launcher {
            window: None,
            entries: Vec::new(),
            listed_at: Some(Instant::now()),
            new: NewInstance::default(),
            creating: false,
            form: Some(Form::open_in(root.clone(), "phone").unwrap()),
            confirm_delete: None,
            status: String::new(),
            failed: None,
            updating: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: std::collections::HashMap::new(),
        };
        const HEIGHT: f32 = 900.0;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(720.0, HEIGHT))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        crate::style::apply(&harness.ctx);
        harness.run();
        // The card's title, not the name beside the page that shares its words.
        let title_top = |harness: &egui_kittest::Harness<'_, Launcher>, name: &str| {
            harness
                .query_all_by_label(name)
                .find(|node| node.accesskit_node().role() != egui::accesskit::Role::Button)
                .map(|node| node.rect().top())
        };
        for (name, _) in crate::settings_ui::SECTIONS {
            assert!(
                title_top(&harness, name).is_some(),
                "{name} is a section of the form"
            );
        }
        let before = title_top(&harness, text::ADVANCED).unwrap();
        assert!(
            before > HEIGHT,
            "Advanced starts below the window: {before}"
        );
        harness
            .query_all_by_label(text::ADVANCED)
            .find(|node| node.accesskit_node().role() == egui::accesskit::Role::Button)
            .unwrap()
            .click();
        harness.run();
        let after = title_top(&harness, text::ADVANCED).unwrap();
        // It is the last card, so the page scrolls only as far as its end allows.
        assert!(
            after < HEIGHT - tune::ROW_HEIGHT,
            "Advanced comes into view: {after}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_digits_count_as_a_device_id() {
        assert_eq!(device_id("1234567890").as_deref(), Ok("1234567890"));
        assert!(device_id("").is_err());
        assert!(device_id("Error: unable to open database").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_instance_this_launcher_is_starting_cannot_be_started_again() {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let launcher = Launcher {
            window: None,
            entries: vec![Entry {
                name: "phone".to_owned(),
                running: false,
                image: String::new(),
                writable_system: false,
            }],
            listed_at: Some(Instant::now()),
            new: NewInstance::default(),
            form: None,
            confirm_delete: None,
            creating: false,
            status: String::new(),
            failed: None,
            updating: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: [("phone".to_owned(), child)].into(),
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(720.0, 900.0))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        use egui_kittest::kittest::NodeT as _;
        assert!(
            harness
                .get_by_label(text::START)
                .accesskit_node()
                .is_disabled()
        );
        harness.state_mut().started.values_mut().for_each(|child| {
            let _ = child.kill();
            let _ = child.wait();
        });
    }

    #[test]
    fn a_running_instance_shows_its_device_id_and_where_to_register_it() {
        let launcher = Launcher {
            window: None,
            entries: vec![Entry {
                name: "phone".to_owned(),
                running: true,
                image: String::new(),
                writable_system: true,
            }],
            listed_at: Some(Instant::now()),
            new: NewInstance::default(),
            form: None,
            confirm_delete: None,
            creating: false,
            status: String::new(),
            failed: None,
            updating: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: Some(("phone".to_owned(), "1234567890".to_owned())),
            started: std::collections::HashMap::new(),
        };
        let harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(720.0, 900.0))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        harness.get_by_label("1234567890");
        harness.get_by_label(config::PLAY_PROTECT_REGISTER_URL);
        harness.get_by_label(text::REFRESH_PLAY_STORE);
    }

    #[test]
    fn a_new_instance_gets_a_free_name_and_options_the_emulator_reads() {
        let entries = [Entry {
            name: config::DEFAULT_INSTANCE.to_owned(),
            running: false,
            image: String::new(),
            writable_system: false,
        }];
        assert_eq!(
            free_name(&entries),
            format!("{}2", config::DEFAULT_INSTANCE)
        );
        assert_eq!(free_name(&[]), config::DEFAULT_INSTANCE);
        let args = new_args(" /images ", "/k", true);
        assert_eq!(args, ["--android", "/images", "--kernel", "/k", "--gpu"]);
        let mut check: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
        check.extend(["--data-dir".into(), "x".into()]);
        assert!(config::parse(check).is_ok());
        assert_eq!(new_args("/images", "", false), ["--android", "/images"]);
    }
}
