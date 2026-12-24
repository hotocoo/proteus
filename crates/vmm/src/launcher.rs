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

mod first_run;

use crate::config::{self, style as tune};
use crate::copy::gui as text;
use crate::painter::Painter;
use crate::settings_ui::{Action, Form};
use crate::style::{self, Pick, icons::Icon};
use crate::{copy, image_download, instance, trouble, update};

/// One instance as the list shows it.
#[derive(Default)]
struct Entry {
    name: String,
    running: bool,
    image: String,
    /// Has its own writable copy of the system partitions, which Google's apps need.
    writable_system: bool,
    /// Its data disk's size in GB, whether it draws with the GPU, and its adb port, as saved.
    storage_gib: u64,
    gpu: bool,
    adb_port: u16,
    /// Its folder of per-app key maps, as saved; empty when it has none.
    keymap_dir: String,
}

struct NewInstance {
    name: String,
    image: String,
    kernel: String,
    gpu: bool,
}

/// Every new instance, not only the first, is offered with the GPU on.
impl Default for NewInstance {
    fn default() -> Self {
        Self {
            name: String::new(),
            image: String::new(),
            kernel: String::new(),
            gpu: true,
        }
    }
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
    /// The Duplicate dialog: the instance to copy and the name typed for the copy.
    naming_copy: Option<(String, String)>,
    /// The copy, restore point or going back being made.
    copying: Option<Job>,
    /// The restore points dialog.
    points: Option<PointsView>,
    status: String,
    failed: Option<String>,
    /// The update the Update button started, while it runs.
    updating: Option<std::thread::JoinHandle<Result<update::Outcome, String>>>,
    /// The Download Android button's download, while it runs.
    downloading: Option<std::thread::JoinHandle<Result<std::path::PathBuf, String>>>,
    /// Stops that download when the window closes.
    download_progress: Arc<image_download::Progress>,
    /// The one-press setup, and what it touches.
    setup: first_run::Setup,
    env: first_run::Env,
    /// The instance the Add Google button is installing into, while it runs.
    adding_google: Option<(String, std::thread::JoinHandle<Result<(), String>>)>,
    /// The instance a Play Protect button asked, what it asked, and the answer, while it runs.
    play_protect_job: Option<(String, Ask, GuestJob)>,
    /// The instance whose device ID the Play Protect section shows, and that ID.
    play_protect: Option<(String, String)>,
    /// Instances this launcher started, while their program runs: Start stays off for them even
    /// before their control socket is up, so a second click cannot start a second copy.
    started: std::collections::HashMap<String, std::process::Child>,
    /// The instance the aside describes, the search box, and grid (0) or list (1).
    selected: Option<String>,
    search: String,
    view: usize,
    /// The page the left column has open.
    page: Page,
    /// What failed or is not as it should be, per instance.
    watch: trouble::Watch,
}

/// The launcher's pages, as its left column lists them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Instances,
    Images,
    KeyMaps,
    Macros,
}

/// Work on one instance's files on its own thread; the instance cannot start meanwhile.
struct Job {
    holds: String,
    /// Shown while it runs.
    saying: String,
    /// The instance to pick once it succeeds.
    select: Option<String>,
    /// Gives the status line.
    thread: std::thread::JoinHandle<Result<String, String>>,
}

/// What the restore points dialog shows, read when it opens and after a change.
struct PointsView {
    root: std::path::PathBuf,
    name: String,
    list: Vec<instance::Point>,
    /// What a point takes where the disk cannot share blocks.
    cost: Option<u64>,
    /// The point a button asked about, and whether to delete it (else to go back to it).
    ask: Option<(u64, bool)>,
}

impl PointsView {
    fn read(root: std::path::PathBuf, name: &str) -> Result<Self, String> {
        let list = instance::points(&root, name).map_err(|err| err.to_string())?;
        Ok(Self {
            cost: instance::point_cost(&root, name),
            name: name.to_owned(),
            root,
            list,
            ask: None,
        })
    }
}

fn age(point: &instance::Point) -> String {
    copy::age(point.taken.elapsed().unwrap_or_default().as_secs())
}

/// A question to the guest running on its own thread, and its answer.
type GuestJob = std::thread::JoinHandle<Result<String, String>>;

/// What a Play Protect button asks the guest.
#[derive(Clone, Copy)]
enum Ask {
    DeviceId,
    RefreshPlayStore,
    /// Not Play Protect's, but a question to the guest all the same.
    FreeStorage,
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

/// The name offered for a copy of `name`: the first free `name-2`, `name-3`, ...
fn copy_name(entries: &[Entry], name: &str) -> String {
    (2..)
        .map(|n| {
            let end = format!("-{n}");
            let keep = name.len().min(config::INSTANCE_NAME_MAX - end.len());
            format!("{}{end}", &name[..keep])
        })
        .find(|copy| entries.iter().all(|entry| entry.name != *copy))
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

/// Why this build cannot add Google sign-in, if it cannot. The guest has the host's architecture.
fn google_unavailable(arm64: bool, installer: bool) -> Option<&'static str> {
    if !arm64 {
        Some(text::GOOGLE_NEEDS_ARM64)
    } else if !installer {
        Some(text::ADD_GOOGLE_NO_SCRIPT)
    } else {
        None
    }
}

/// `google_unavailable` for this build, looked up once: it is asked every frame.
fn no_google() -> Option<&'static str> {
    static WHY: std::sync::LazyLock<Option<&'static str>> = std::sync::LazyLock::new(|| {
        google_unavailable(
            cfg!(target_arch = "aarch64"),
            config::bundled(config::GOOGLE_INSTALLER).is_some(),
        )
    });
    *WHY
}

/// Play Protect needs Google's apps, which only an ARM guest can have (with or without our script).
fn no_play_protect() -> Option<&'static str> {
    (!cfg!(target_arch = "aarch64")).then_some(text::GOOGLE_NEEDS_ARM64)
}

/// Runs the release's Google installer on the running instance `name`; blocks until it is done.
fn add_google(name: &str) -> Result<(), String> {
    let (_, script) = config::bundled(config::GOOGLE_INSTALLER)
        .ok_or_else(|| text::ADD_GOOGLE_NO_SCRIPT.to_owned())?;
    let program = config::program().map_err(|err| err.to_string())?;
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
        Ask::FreeStorage => guest_shell(name, config::STORAGE_SCREEN),
    }
}

/// Starts the instance `name` as its own program, so it keeps running if the launcher closes.
fn start(name: &str) -> Result<std::process::Child, String> {
    let program = config::program().map_err(|err| err.to_string())?;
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
    fn new(env: first_run::Env) -> Self {
        Self {
            window: None,
            entries: Vec::new(),
            listed_at: None,
            new: NewInstance::default(),
            form: None,
            confirm_delete: None,
            naming_copy: None,
            copying: None,
            points: None,
            creating: false,
            status: String::new(),
            failed: None,
            updating: None,
            downloading: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: std::collections::HashMap::new(),
            selected: None,
            search: String::new(),
            view: 0,
            page: Page::Instances,
            watch: trouble::Watch::default(),
            download_progress: Arc::default(),
            setup: first_run::Setup::default(),
            env,
        }
    }

    fn refresh(&mut self) {
        let fresh = self
            .listed_at
            .is_some_and(|at| at.elapsed() < config::LAUNCHER_REFRESH);
        if fresh {
            return;
        }
        self.listed_at = Some(Instant::now());
        let root = self.env.instances.clone();
        // Waiting on an ended program also lets the system forget it.
        let mut ended = Vec::new();
        self.started.retain(|name, child| match child.try_wait() {
            Ok(Some(status)) => {
                ended.push((name.clone(), status));
                false
            }
            waited => waited.is_ok(),
        });
        for (name, status) in ended {
            if self.watch.ended(&root, &name, status) {
                // Shown beside the list; "Starting" is no longer true.
                self.status.clear();
                self.selected = Some(name);
            }
        }
        self.look_for_image();
        let listed = instance::list(&root).unwrap_or_default();
        let mut due = Vec::new();
        for (name, running) in &listed {
            let ours = self.started.contains_key(name);
            self.watch.look(&root, name, *running, ours);
            if self.watch.due(name, !running && !ours && !self.held(name)) {
                due.push(name.clone());
            }
        }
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
                    writable_system: settings.as_ref().is_some_and(|s| s.writable_system),
                    storage_gib: settings.as_ref().map_or(0, |s| s.userdata_gib),
                    gpu: settings.as_ref().is_some_and(|s| s.gpu),
                    adb_port: settings.as_ref().map_or(0, |s| s.adb_port),
                    keymap_dir: settings
                        .as_ref()
                        .map(|s| s.keymap_dir.clone())
                        .unwrap_or_default(),
                }
            })
            .collect();
        if self.new.name.is_empty() {
            self.new.name = free_name(&self.entries);
        }
        for name in due {
            self.status = self.start(&name);
        }
    }

    /// Does what the button beside a problem of the instance `name` offers.
    fn fix(&mut self, name: &str, fix: trouble::Fix) {
        use trouble::Fix;
        // Its files are being copied or put back: no start and no change of options meanwhile.
        if self.held(name) && fix != Fix::Report {
            return;
        }
        let root = self.env.instances.clone();
        match fix {
            Fix::ChooseImage => {
                self.act(name, Act::Settings);
                return;
            }
            Fix::Report => {
                self.status = match self.watch.report(&root, name, &config::desktop()) {
                    Ok(path) => copy::trouble::report_saved(&path),
                    Err(err) => copy::trouble::report_failed(&err),
                };
            }
            Fix::FreeStorage if self.play_protect_job.is_none() => {
                self.ask_play_protect(name, Ask::FreeStorage);
            }
            Fix::FreeStorage => {}
            Fix::Restart => {
                self.status = stop(&root, name);
                self.watch.restart(name);
            }
            Fix::ForceRestart => {
                self.status = match guest_stop(name) {
                    Ok(()) => {
                        self.watch.restart(name);
                        text::stopping(name)
                    }
                    Err(why) => why,
                };
            }
            Fix::Start
            | Fix::BuiltInKernel
            | Fix::LessMemory
            | Fix::FewerCpus
            | Fix::WithoutGpu => {
                self.status = match trouble::apply(&root, name, fix) {
                    Ok(()) => self.start(name),
                    Err(err) => err.to_string(),
                };
            }
        }
        self.listed_at = None;
    }

    fn ui(&mut self, ui: &mut Ui) {
        self.advance_setup(ui.ctx());
        self.refresh();
        self.finish_jobs(ui.ctx());
        egui::Panel::top(copy::LAUNCHER_HEADER_ID).show(ui, |ui| self.header(ui));
        if let Some(job) = &self.copying {
            egui::Panel::bottom(copy::COPYING_ID).show(ui, |ui| {
                ui.add_space(tune::GAP / 2.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(&job.saying);
                });
                ui.add_space(tune::GAP / 2.0);
            });
        }
        if !self.status.is_empty() {
            egui::Panel::bottom(copy::STATUS_ID).show(ui, |ui| {
                ui.add_space(tune::GAP / 2.0);
                ui.label(&self.status);
                ui.add_space(tune::GAP / 2.0);
            });
        }
        if self.form.is_some() {
            self.settings_page(ui);
        } else if self.page == Page::Instances && self.setting_up() {
            self.setup_page(ui);
        } else {
            self.library(ui);
        }
        self.create(ui.ctx());
        self.delete_dialog(ui.ctx());
        self.copy_dialog(ui.ctx());
        self.points_dialog(ui.ctx());
    }

    /// Takes the answers of the update, Google and Play Protect jobs once they are in; while one
    /// runs, the window looks again shortly.
    fn finish_jobs(&mut self, ctx: &egui::Context) {
        let soon = Duration::from_millis(250);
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
            ctx.request_repaint_after(soon);
        }
        if self
            .copying
            .as_ref()
            .is_some_and(|job| job.thread.is_finished())
            && let Some(job) = self.copying.take()
        {
            self.status = match job.thread.join() {
                Ok(Ok(done)) => {
                    self.selected = job.select.or(self.selected.take());
                    self.listed_at = None;
                    done
                }
                Ok(Err(why)) => why,
                Err(_) => copy::UPDATE_STOPPED.to_owned(),
            };
            if let Some(view) = self.points.take() {
                self.points = PointsView::read(view.root, &view.name).ok();
            }
        } else if self.copying.is_some() {
            ctx.request_repaint_after(soon);
        }
        if self
            .downloading
            .as_ref()
            .is_some_and(|job| job.is_finished())
            && let Some(job) = self.downloading.take()
        {
            self.status = match job.join() {
                Ok(Ok(folder)) => self.use_downloaded(&folder.to_string_lossy()),
                Ok(Err(why)) => why,
                Err(_) => copy::UPDATE_STOPPED.to_owned(),
            };
        } else if self.downloading.is_some() {
            ctx.request_repaint_after(soon);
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
            ctx.request_repaint_after(soon);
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
                (Ask::FreeStorage, Ok(Ok(_))) => copy::trouble::STORAGE_OPENED.to_owned(),
                (_, Ok(Err(why))) => why,
                (_, Err(_)) => copy::UPDATE_STOPPED.to_owned(),
            };
        } else if self.play_protect_job.is_some() {
            ctx.request_repaint_after(soon);
        }
    }

    /// Puts a downloaded image into the New instance dialog, opened unless settings are being
    /// edited; an image chosen by hand meanwhile stays. Gives the status line.
    fn use_downloaded(&mut self, folder: &str) -> String {
        if self.new.image.trim().is_empty() {
            self.new.image = folder.to_owned();
            if self.form.is_none() {
                self.creating = true;
            }
        }
        text::android_downloaded(folder)
    }

    fn start_download(&mut self, asked: bool) {
        if asked && self.downloading.is_none() {
            self.download_progress = Arc::default();
            let progress = Arc::clone(&self.download_progress);
            let job = std::thread::spawn(move || image_download::download(&progress));
            self.downloading = Some(job);
        }
    }

    /// The window's head: the coin and name at the left; search and Update at the right.
    fn header(&mut self, ui: &mut Ui) {
        ui.add_space(tune::GAP);
        ui.horizontal(|ui| {
            style::logo(ui, tune::MARK_SIZE);
            style::inscription(ui, copy::LAUNCHER_TITLE);
            style::hint(ui, text::LAUNCHER_TITLE);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let idle = self.updating.is_none();
                let label = if idle { text::UPDATE } else { text::UPDATING };
                let clicked = ui
                    .add_enabled(idle, egui::Button::new(label))
                    .on_hover_text(text::UPDATE_HINT)
                    .clicked();
                if clicked {
                    self.updating = Some(std::thread::spawn(update::update));
                }
                if self.form.is_none() && self.page == Page::Instances && !self.entries.is_empty() {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.search)
                            .hint_text(text::SEARCH_INSTANCES)
                            .desired_width(tune::SEARCH_WIDTH),
                    )
                    .accessible_name(text::SEARCH_INSTANCES);
                }
            });
        });
        ui.add_space(tune::GAP);
    }

    /// An instance's settings: their sections by name at the left (a click brings one into
    /// view), the form, and Save at the window's foot, below them as they scroll.
    fn settings_page(&mut self, ui: &mut Ui) {
        let Some(form) = self.form.as_mut() else {
            return;
        };
        let name = form.name().to_owned();
        let running = self.entries.iter().any(|e| e.name == name && e.running);
        if form.save_bar_shown(running) {
            let saved = egui::Panel::bottom(copy::SAVE_BAR_ID)
                .show(ui, |ui| form.save_bar(ui, running))
                .inner;
            if saved == Some(Action::Restart) {
                self.status = text::RESTART_FROM_WINDOW.to_owned();
            }
        }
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
        let mut close = false;
        let mut action = None;
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(tune::GAP);
                if style::back(ui, text::BACK_TO_LIST).clicked() {
                    close = true;
                }
                style::inscription(ui, text::INSTANCE);
                ui.horizontal(|ui| {
                    style::title(ui, &text::settings_for(&name), tune::PAGE_TITLE_SIZE);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        style::badge(ui, state_word(running), running);
                    });
                });
                if running {
                    style::alert(ui, text::CHANGES_WAIT, text::CHANGES_WAIT_BODY);
                }
                action = form.show(ui);
            });
        });
        match action {
            Some(Action::FactoryReset) => {
                self.status = factory_reset(&self.env.instances, &name, running)
            }
            Some(Action::Restart) => self.status = text::RESTART_FROM_WINDOW.to_owned(),
            None => {}
        }
        if close {
            self.form = None;
        }
    }

    /// The instances: the page's head, the grid or list, and the aside about the chosen one.
    fn library(&mut self, ui: &mut Ui) {
        egui::Panel::left(copy::PAGES_ID)
            .resizable(false)
            .exact_size(tune::SECTION_NAV_WIDTH)
            .show(ui, |ui| {
                ui.add_space(tune::SECTION_GAP);
                let width = ui.available_width();
                for (heading, pages) in PAGES {
                    style::inscription(ui, heading);
                    for &(page, icon, label) in pages {
                        if style::nav(ui, width, icon, label, self.page == page).clicked() {
                            self.page = page;
                        }
                    }
                    ui.add_space(tune::GAP);
                }
            });
        if self.page != Page::Instances {
            egui::CentralPanel::default().show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(tune::PAGE_PAD / 2.0);
                    match self.page {
                        Page::Images => self.images_page(ui),
                        Page::KeyMaps => self.keymaps_page(ui),
                        Page::Macros => self.macros_page(ui),
                        Page::Instances => {}
                    }
                });
            });
            return;
        }
        let mut act = None;
        egui::Panel::right(copy::ASIDE_ID)
            .resizable(false)
            .exact_size(tune::ASIDE_WIDTH)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(tune::PAGE_PAD / 2.0);
                    act = self.aside(ui);
                });
            });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(tune::PAGE_PAD / 2.0);
                self.page_head(ui);
                ui.add_space(tune::PAGE_PAD / 2.0);
                act = act.take().or(self.instances(ui));
            });
        });
        if let Some((name, what)) = act {
            self.act(&name, what);
        }
    }

    /// "Library", the page's heading and what an instance is; Grid or List and New instance.
    fn page_head(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                style::inscription(ui, text::LIBRARY);
                style::title(ui, text::INSTANCES, tune::PAGE_TITLE_SIZE);
                style::hint(ui, text::LAUNCHER_SUBTITLE);
            });
            if !self.entries.is_empty() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if style::primary(ui, text::NEW_INSTANCE) {
                        self.open_new();
                    }
                    let views = [
                        (style::icons::GRID, text::GRID),
                        (style::icons::LIST, text::LIST),
                    ];
                    style::segmented(ui, &views, &mut self.view);
                });
            }
        });
    }

    /// Opens the New instance dialog; it shows what its own Create and start said, not older
    /// news.
    fn open_new(&mut self) {
        self.creating = true;
        self.status.clear();
    }

    /// The instances the search finds, as cards or rows; an empty state when there are none.
    /// Gives back what a click asked of an instance.
    fn instances(&mut self, ui: &mut Ui) -> Option<(String, Act)> {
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
                        self.open_new();
                    }
                    if self.setup.by_hand {
                        ui.add_space(tune::GAP);
                        if ui.link(text::SETUP_BACK).clicked() {
                            self.setup.by_hand = false;
                        }
                    }
                });
            });
            return None;
        }
        let query = self.search.trim().to_lowercase();
        let shown: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|e| {
                query.is_empty()
                    || e.name.to_lowercase().contains(&query)
                    || e.image.to_lowercase().contains(&query)
            })
            .collect();
        if shown.is_empty() {
            style::hint(ui, text::NO_INSTANCE_FOUND);
            return None;
        }
        let selected = self.selected();
        let mut act = None;
        let mut new = false;
        if self.view == 0 {
            let width = ui.available_width();
            let per_row =
                (((width + tune::GAP) / (tune::CARD_MIN_WIDTH + tune::GAP)) as usize).max(1);
            let card_width = (width - tune::GAP * (per_row - 1) as f32) / per_row as f32;
            // The New instance tile stands as tall as the cards before it.
            let mut card_height = tune::NICHE_HEIGHT;
            let tiles = shown.len() + 1;
            for row in (0..tiles).collect::<Vec<_>>().chunks(per_row) {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = tune::GAP;
                    for &index in row {
                        let Some(entry) = shown.get(index) else {
                            let size = egui::vec2(card_width, card_height);
                            if style::dashed_tile(ui, size, text::NEW_INSTANCE, text::NEW_TILE_HINT)
                                .clicked()
                            {
                                new = true;
                            }
                            continue;
                        };
                        let column = egui::Layout::top_down(egui::Align::Min);
                        let drawn =
                            ui.allocate_ui_with_layout(egui::vec2(card_width, 0.0), column, |ui| {
                                ui.set_width(card_width);
                                let lit = selected.as_deref() == Some(entry.name.as_str());
                                let busy = self.started.contains_key(&entry.name)
                                    || self.held(&entry.name);
                                card(ui, entry, lit, busy)
                            });
                        card_height = card_height.max(drawn.response.rect.height());
                        act = act.take().or(drawn.inner);
                    }
                });
                ui.add_space(tune::GAP);
            }
        } else {
            act = list(ui, &shown, selected.as_deref());
        }
        if new {
            self.open_new();
        }
        act
    }

    /// The instance the aside describes: the one picked, else the first.
    fn selected(&self) -> Option<String> {
        self.selected
            .as_ref()
            .filter(|name| self.entries.iter().any(|e| &e.name == *name))
            .or(self.entries.first().map(|e| &e.name))
            .cloned()
    }

    /// The chosen instance's name, state, details and actions; then how to get an Android image.
    fn aside(&mut self, ui: &mut Ui) -> Option<(String, Act)> {
        let mut act = None;
        let chosen = self.selected();
        if let Some(entry) = chosen
            .as_ref()
            .and_then(|name| self.entries.iter().find(|e| &e.name == name))
        {
            style::plinth_card(ui, |ui| {
                style::inscription(ui, text::SELECTED);
                ui.horizontal(|ui| {
                    style::title(ui, &entry.name, tune::SECTION_TITLE_SIZE);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        style::badge(ui, state_word(entry.running), entry.running);
                    });
                });
            });
            ui.add_space(tune::GAP);
            let args = instance::args(&self.env.instances, &entry.name).unwrap_or_default();
            let problems = self.watch.problems(&entry.name, entry.running, &args);
            let free = !self.held(&entry.name);
            if let Some(fix) = ui
                .add_enabled_ui(free, |ui| trouble::show(ui, &problems))
                .inner
            {
                act = Some((entry.name.clone(), Act::Fix(fix)));
            }
            let adb_port = match self.watch.adb_port(&entry.name) {
                Some(port) if entry.running => port,
                _ => entry.adb_port,
            };
            let image = if entry.image.is_empty() {
                text::NO_IMAGE.to_owned()
            } else {
                entry.image.clone()
            };
            let graphics = if entry.gpu {
                text::GRAPHICS_GPU
            } else {
                text::GRAPHICS_CPU
            };
            style::terms(
                ui,
                &[
                    (text::IMAGE_FOLDER, image, true),
                    (
                        text::STORAGE,
                        format!("{}{}", entry.storage_gib, text::GIB),
                        false,
                    ),
                    (text::GRAPHICS, graphics.to_owned(), false),
                    (text::ADB, text::adb_address(adb_port), true),
                ],
            );
            let name = entry.name.clone();
            let starting = self.started.contains_key(&name) || self.held(&name);
            ui.horizontal_wrapped(|ui| {
                // A button that does not fit goes to the next row, not onto two lines.
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                if ui.button(text::SETTINGS).clicked() {
                    act = Some((name.clone(), Act::Settings));
                }
                act = act
                    .take()
                    .or(start_stop(ui, &name, entry.running, starting));
                if entry.running {
                    let idle = self.adding_google.is_none() && no_google().is_none();
                    if ui
                        .add_enabled(idle, egui::Button::new(text::ADD_GOOGLE))
                        .on_hover_text(text::ADD_GOOGLE_HINT)
                        .on_disabled_hover_text(no_google().unwrap_or(text::ADD_GOOGLE_HINT))
                        .clicked()
                    {
                        act = Some((name.clone(), Act::AddGoogle));
                    }
                    if ui
                        .add_enabled(
                            self.play_protect_job.is_none() && no_play_protect().is_none(),
                            egui::Button::new(text::PLAY_PROTECT),
                        )
                        .on_hover_text(text::PLAY_PROTECT_HINT)
                        .on_disabled_hover_text(
                            no_play_protect().unwrap_or(text::PLAY_PROTECT_HINT),
                        )
                        .clicked()
                    {
                        act = Some((name.clone(), Act::PlayProtect));
                    }
                } else {
                    if ui
                        .button(text::POINTS)
                        .on_hover_text(text::POINTS_BUTTON_HINT)
                        .clicked()
                    {
                        act = Some((name.clone(), Act::Points));
                    }
                    if ui
                        .add_enabled(self.copying.is_none(), egui::Button::new(text::DUPLICATE))
                        .on_hover_text(text::DUPLICATE_HINT)
                        .clicked()
                    {
                        act = Some((name.clone(), Act::Duplicate));
                    }
                    if style::danger_quiet(ui, text::DELETE) {
                        act = Some((name.clone(), Act::Delete));
                    }
                }
            });
            self.play_protect_section(ui);
            ui.add_space(tune::GAP);
            ui.separator();
        }
        ui.add_space(tune::GAP);
        style::title(ui, text::GET_ANDROID, tune::SECTION_TITLE_SIZE);
        let asked = get_android(ui, self.downloading.is_some());
        self.start_download(asked);
        act
    }

    /// A page's head: the Library or Tools inscription, its title and what it holds.
    fn page_title(ui: &mut Ui, over: &str, title: &str, hint: &str) {
        style::inscription(ui, over);
        style::title(ui, title, tune::PAGE_TITLE_SIZE);
        style::hint(ui, hint);
        ui.add_space(tune::GAP);
    }

    /// The image folders the instances boot from, each with who uses it; then how to get one.
    fn images_page(&mut self, ui: &mut Ui) {
        Self::page_title(
            ui,
            text::LIBRARY,
            text::ANDROID_IMAGES,
            text::ANDROID_IMAGES_HINT,
        );
        let mut folders: Vec<(&str, Vec<&str>)> = Vec::new();
        for entry in self.entries.iter().filter(|e| !e.image.is_empty()) {
            match folders
                .iter_mut()
                .find(|(folder, _)| *folder == entry.image)
            {
                Some((_, users)) => users.push(&entry.name),
                None => folders.push((&entry.image, vec![&entry.name])),
            }
        }
        if folders.is_empty() {
            style::hint(ui, text::NO_IMAGES);
        }
        let mut use_it = None;
        for (folder, users) in &folders {
            style::plinth_card(ui, |ui| {
                ui.label(RichText::new(*folder).monospace());
                style::hint(ui, &format!("{} {}", text::USED_BY, users.join(", ")));
                if ui.button(text::NEW_FROM_IMAGE).clicked() {
                    use_it = Some((*folder).to_owned());
                }
            });
            ui.add_space(tune::GAP);
        }
        if let Some(folder) = use_it {
            self.new.image = folder;
            self.open_new();
        }
        ui.add_space(tune::GAP);
        style::title(ui, text::GET_ANDROID, tune::SECTION_TITLE_SIZE);
        let asked = get_android(ui, self.downloading.is_some());
        self.start_download(asked);
    }

    /// The maps that come with Proteus, and each instance's folder of per-app maps.
    fn keymaps_page(&mut self, ui: &mut Ui) {
        Self::page_title(ui, text::TOOLS, text::KEY_MAPS, text::KEY_MAPS_HINT);
        let presets = config::bundled(config::BUNDLED_KEYMAPS_DIR)
            .map(|(_, dir)| crate::gui::keymap_files(&dir))
            .unwrap_or_default();
        files_card(ui, text::PRESET_MAPS, None, &presets, text::NO_MAPS);
        for entry in &self.entries {
            let files = if entry.keymap_dir.is_empty() {
                Vec::new()
            } else {
                crate::gui::keymap_files(std::path::Path::new(&entry.keymap_dir))
            };
            let empty = if entry.keymap_dir.is_empty() {
                text::NO_MAP_FOLDER
            } else {
                text::NO_MAPS
            };
            let folder = (!entry.keymap_dir.is_empty()).then_some(entry.keymap_dir.as_str());
            files_card(ui, &entry.name, folder, &files, empty);
        }
    }

    /// Each instance's recorded macros.
    fn macros_page(&mut self, ui: &mut Ui) {
        Self::page_title(ui, text::TOOLS, text::MACROS, text::MACROS_PAGE_HINT);
        let root = self.env.instances.clone();
        for entry in &self.entries {
            let dir = instance::dir(&root, &entry.name)
                .map(|dir| dir.join(config::MACROS_DIR))
                .unwrap_or_default();
            let files: Vec<std::path::PathBuf> = crate::gui::macro_files(&dir)
                .into_iter()
                .map(|name| dir.join(name))
                .collect();
            files_card(ui, &entry.name, None, &files, text::NO_MACROS);
        }
    }

    /// Does what a card, row or the aside asked of the instance `name`.
    fn act(&mut self, name: &str, what: Act) {
        self.selected = Some(name.to_owned());
        match what {
            Act::Select => {}
            Act::Start => {
                self.status = self.start(name);
                self.listed_at = None;
            }
            Act::Stop => {
                self.watch.stay_down(name);
                self.status = stop(&self.env.instances, name);
                self.listed_at = None;
            }
            Act::Pause => {
                self.status = ask(
                    &self.env.instances,
                    name,
                    crate::ctl::WORD_PAUSE,
                    text::pausing(name),
                );
            }
            Act::Resume => {
                self.status = ask(
                    &self.env.instances,
                    name,
                    crate::ctl::WORD_RESUME,
                    text::resuming(name),
                );
            }
            // Its options are being copied or put back.
            Act::Settings if self.held(name) => {}
            Act::Settings => match Form::open_in(self.env.instances.clone(), name) {
                Ok(form) => self.form = Some(form),
                Err(why) => self.status = why,
            },
            Act::Delete => self.confirm_delete = Some(name.to_owned()),
            // One copy at a time.
            Act::Duplicate if self.copying.is_some() => {}
            Act::Duplicate => {
                self.status.clear();
                self.naming_copy = Some((name.to_owned(), copy_name(&self.entries, name)));
            }
            Act::AddGoogle => {
                let writable = self
                    .entries
                    .iter()
                    .any(|e| e.name == name && e.writable_system);
                if !writable {
                    self.status = text::ADD_GOOGLE_NEEDS_WRITABLE.to_owned();
                    return;
                }
                self.status = text::adding_google(name);
                let job = std::thread::spawn({
                    let name = name.to_owned();
                    move || add_google(&name)
                });
                self.adding_google = Some((name.to_owned(), job));
            }
            Act::PlayProtect => self.ask_play_protect(name, Ask::DeviceId),
            Act::Points => {
                self.status.clear();
                match PointsView::read(self.env.instances.clone(), name) {
                    Ok(view) => self.points = Some(view),
                    Err(why) => self.status = why,
                }
            }
            Act::Fix(fix) => self.fix(name, fix),
        }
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

    /// Asks whether to delete the instance its card offered to delete.
    fn delete_dialog(&mut self, ctx: &egui::Context) {
        let Some(name) = self.confirm_delete.clone() else {
            return;
        };
        let (sure, dismissed) = style::dialog(ctx, copy::DELETE_ID, text::DELETE_SURE, |ui| {
            style::hint(ui, &name);
            if instance::point_count(&self.env.instances, &name) > 0 {
                style::hint(ui, text::DELETE_POINTS_TOO);
            }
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
            self.status = delete(&self.env.instances, &name);
            self.listed_at = None;
        }
        if sure.is_some() || dismissed {
            self.confirm_delete = None;
        }
    }

    /// Whether `name` is being copied, so it cannot start.
    fn held(&self, name: &str) -> bool {
        self.copying.as_ref().is_some_and(|job| job.holds == name)
    }

    /// An instance's restore points: save one, go back to one, delete one.
    fn points_dialog(&mut self, ctx: &egui::Context) {
        enum Do {
            Save,
            Back(u64),
            Drop(u64),
            Close,
        }
        let idle = self.copying.is_none();
        let Some(view) = &mut self.points else {
            return;
        };
        let status = &self.status;
        let saying = self.copying.as_ref().map(|job| job.saying.as_str());
        let (todo, dismissed) = style::dialog(ctx, copy::POINTS_ID, text::POINTS, |ui| {
            let mut todo = None;
            style::hint(ui, &view.name);
            let asked = view.ask.and_then(|(number, delete)| {
                let point = view.list.iter().find(|point| point.number == number)?;
                Some((point, delete))
            });
            if let Some((point, delete)) = asked {
                let (number, age) = (point.number, age(point));
                if delete {
                    ui.label(text::point_ask_delete(&age));
                } else {
                    ui.label(text::point_ask_back(&age));
                    style::hint(ui, copy::POINT_SERVERS);
                    if let Some(bytes) = view.cost {
                        style::hint(ui, &copy::point_copies(bytes));
                    }
                }
                ui.add_space(tune::GAP);
                style::end_row(ui, |ui| {
                    if delete && style::danger(ui, text::DELETE) {
                        todo = Some(Do::Drop(number));
                    }
                    if !delete && style::primary(ui, text::POINT_GO_BACK) {
                        todo = Some(Do::Back(number));
                    }
                    if ui.button(text::CANCEL_NEW).clicked() {
                        view.ask = None;
                    }
                });
                return todo;
            }
            style::hint(ui, text::POINTS_HINT);
            style::hint(ui, copy::POINT_SERVERS);
            ui.add_space(tune::GAP);
            if view.list.is_empty() {
                ui.label(text::POINTS_NONE);
            }
            egui::ScrollArea::vertical()
                .max_height(tune::POINT_LIST_HEIGHT)
                .show(ui, |ui| {
                    for point in &view.list {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(age(point));
                                let mut about = copy::point_size(point.bytes);
                                if point.before_back {
                                    about = format!("{about}, {}", copy::POINT_BEFORE_BACK_MARK);
                                }
                                style::hint(ui, &about);
                            });
                            let right = egui::Layout::right_to_left(egui::Align::Center);
                            ui.with_layout(right, |ui| {
                                ui.add_enabled_ui(idle, |ui| {
                                    if style::danger_quiet(ui, text::DELETE) {
                                        view.ask = Some((point.number, true));
                                    }
                                    if ui.button(text::POINT_GO_BACK).clicked() {
                                        view.ask = Some((point.number, false));
                                    }
                                });
                            });
                        });
                    }
                });
            ui.add_space(tune::GAP);
            match view.cost {
                Some(bytes) => style::hint(ui, &copy::point_copies(bytes)),
                None => style::hint(ui, text::POINTS_SHARE),
            }
            if let Some(saying) = saying {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(saying);
                });
            } else if !status.is_empty() {
                ui.label(status);
            }
            ui.add_space(tune::GAP);
            style::end_row(ui, |ui| {
                ui.add_enabled_ui(idle, |ui| {
                    if style::primary(ui, text::POINT_SAVE) {
                        todo = Some(Do::Save);
                    }
                });
                if ui.button(text::CLOSE).clicked() {
                    todo = Some(Do::Close);
                }
            });
            todo
        });
        let (root, name) = (view.root.clone(), view.name.clone());
        match todo {
            Some(Do::Save) if idle => {
                let saying = text::saving_point(&name);
                let thread = std::thread::spawn({
                    let name = name.clone();
                    move || {
                        instance::save_point(&root, &name)
                            .map(copy::point_saved)
                            .map_err(|err| err.to_string())
                    }
                });
                self.copying = Some(Job {
                    holds: name,
                    saying,
                    select: None,
                    thread,
                });
            }
            Some(Do::Back(number)) if idle => {
                let saying = text::going_back(&name);
                let thread = std::thread::spawn({
                    let name = name.clone();
                    move || {
                        instance::go_back(&root, &name, number)
                            .map(|()| copy::point_gone_back(&name))
                            .map_err(|err| err.to_string())
                    }
                });
                self.copying = Some(Job {
                    holds: name,
                    saying,
                    select: None,
                    thread,
                });
                self.points = None;
            }
            Some(Do::Drop(number)) if idle => {
                let saying = copy::dropping_point(number);
                // Back to the list, which says that it is at work.
                if let Some(view) = &mut self.points {
                    view.ask = None;
                }
                let thread = std::thread::spawn({
                    let name = name.clone();
                    move || {
                        instance::drop_point(&root, &name, number)
                            .map(|()| copy::point_dropped(number))
                            .map_err(|err| err.to_string())
                    }
                });
                self.copying = Some(Job {
                    holds: name,
                    saying,
                    select: None,
                    thread,
                });
            }
            Some(Do::Close) => self.points = None,
            _ if dismissed => self.points = None,
            _ => {}
        }
    }

    /// Asks the copy's name, then makes the copy on a thread of its own.
    fn copy_dialog(&mut self, ctx: &egui::Context) {
        let Some((from, to)) = &mut self.naming_copy else {
            return;
        };
        let (sure, dismissed) =
            style::dialog(ctx, copy::DUPLICATE_ID, text::DUPLICATE_TITLE, |ui| {
                style::hint(ui, from);
                style::row(ui, text::DUPLICATE_NAME, |ui| {
                    ui.text_edit_singleline(to)
                        .accessible_name(text::DUPLICATE_NAME);
                });
                style::hint(ui, copy::INSTANCE_SAME_DEVICE);
                ui.add_space(tune::GAP);
                let mut sure = None;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if style::primary(ui, text::DUPLICATE) {
                        sure = Some(true);
                    }
                    if ui.button(text::CANCEL_NEW).clicked() {
                        sure = Some(false);
                    }
                });
                sure
            });
        if sure == Some(true)
            && let Some((from, to)) = self.naming_copy.take()
        {
            let to = to.trim().to_owned();
            let saying = text::duplicating(&from, &to);
            let thread = std::thread::spawn({
                let (root, from, to) = (self.env.instances.clone(), from.clone(), to.clone());
                move || {
                    instance::clone(&root, &from, &to)
                        .map(|()| copy::instance_cloned(&from, &to))
                        .map_err(|err| err.to_string())
                }
            });
            self.copying = Some(Job {
                holds: from,
                saying,
                select: Some(to),
                thread,
            });
        } else if sure == Some(false) || dismissed {
            self.naming_copy = None;
        }
    }

    /// The New instance dialog: a name, the Android image, how to get one, and Create and
    /// start, which closes it once the instance is starting.
    fn create(&mut self, ctx: &egui::Context) {
        if !self.creating {
            return;
        }
        let mut asked = false;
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
                asked = get_android(ui, self.downloading.is_some());
                style::hint(ui, text::CHOOSE_ABOVE);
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
        self.start_download(asked);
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
        let mut args = new_args(&self.new.image, &self.new.kernel, self.new.gpu);
        let mut check: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
        check.extend([
            config::DATA_DIR_OPTION.into(),
            config::CHECK_DATA_DIR.into(),
        ]);
        if let Err(err) = config::parse(check) {
            return Err(err.to_string());
        }
        let root = self.env.instances.clone();
        let made = std::env::current_dir().and_then(|cwd| {
            // The maps that come with Proteus are copied there, so a game with one works at once.
            let keymaps = instance::dir(&root, &name)?.join(config::INSTANCE_KEYMAPS_DIR);
            args.extend([
                config::KEYMAP_DIR_OPTION.to_owned(),
                keymaps.to_string_lossy().into_owned(),
            ]);
            instance::create(&root, &name, &args, &cwd)
        });
        made.map_err(|err| err.to_string())?;
        self.new = NewInstance::default();
        Ok(self.start(&name))
    }

    /// Starts `name` and keeps hold of its program; gives the status line.
    fn start(&mut self, name: &str) -> String {
        self.watch.starting(&self.env.instances, name);
        match (self.env.start)(name) {
            Ok(child) => {
                self.started.insert(name.to_owned(), child);
                text::starting(name)
            }
            Err(why) => why,
        }
    }
}

/// Turns the instance's machine off at once; answers straight away.
fn guest_stop(name: &str) -> Result<(), String> {
    let socket = instance::root()
        .and_then(|root| instance::socket(&root, name))
        .map_err(|err| err.to_string())?;
    crate::ctl::request(&socket, crate::ctl::WORD_STOP, &mut std::io::sink())
        .map(drop)
        .map_err(|err| copy::file(&socket, &err))
}

/// Asks the instance to shut down. The answer only comes once it has, which can take a while, so
/// What a click asked of an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    Select,
    Start,
    Stop,
    Pause,
    Resume,
    Settings,
    Delete,
    Duplicate,
    AddGoogle,
    PlayProtect,
    Points,
    Fix(trouble::Fix),
}

/// The left column's pages, under their headings.
/// A page in the left column: which, its icon and its name.
type PageLink = (Page, Icon, &'static str);

const PAGES: [(&str, &[PageLink]); 2] = [
    (
        text::LIBRARY,
        &[
            (Page::Instances, style::icons::GRID, text::INSTANCES),
            (Page::Images, style::icons::FOLDER, text::ANDROID_IMAGES),
        ],
    ),
    (
        text::TOOLS,
        &[
            (Page::KeyMaps, style::icons::KEY, text::KEY_MAPS),
            (Page::Macros, style::icons::PLAY, text::MACROS),
        ],
    ),
];

/// How to get an Android image: the button that fetches one, and the page to do it by hand.
/// Whether the button was pressed.
fn get_android(ui: &mut Ui, downloading: bool) -> bool {
    let label = if downloading {
        text::downloading_android(image_download::received())
    } else {
        text::DOWNLOAD_ANDROID.to_owned()
    };
    let asked = ui
        .add_enabled(!downloading, egui::Button::new(label))
        .on_hover_text(text::DOWNLOAD_ANDROID_HINT)
        .clicked();
    style::hint(ui, text::DOWNLOAD_ANDROID_HINT);
    ui.add_space(tune::GAP);
    style::label(ui, text::BY_HAND);
    style::hint(ui, text::GET_ANDROID_HINT);
    ui.add(egui::Label::new(RichText::new(config::ANDROID_IMAGES_URL).monospace()).wrap());
    if ui.button(text::COPY).clicked() {
        ui.ctx().copy_text(config::ANDROID_IMAGES_URL.to_owned());
    }
    asked
}

/// A card titled `title` (with its `folder` under it, if any) listing `files` by name, or
/// `empty` when there are none.
fn files_card(
    ui: &mut Ui,
    title: &str,
    folder: Option<&str>,
    files: &[std::path::PathBuf],
    empty: &str,
) {
    style::plinth_card(ui, |ui| {
        style::title(ui, title, tune::SECTION_TITLE_SIZE);
        if let Some(folder) = folder {
            ui.label(RichText::new(folder).monospace().small());
        }
        if files.is_empty() {
            style::hint(ui, empty);
        }
        for file in files {
            let name = file.file_stem().unwrap_or_default().to_string_lossy();
            ui.label(RichText::new(name).monospace());
        }
    });
    ui.add_space(tune::GAP);
}

fn state_word(running: bool) -> &'static str {
    if running {
        text::RUNNING
    } else {
        text::STOPPED
    }
}

/// Start (Stop once it runs; off while one this launcher started comes up) for `name`.
fn start_stop(ui: &mut Ui, name: &str, running: bool, starting: bool) -> Option<(String, Act)> {
    if running {
        let stop = ui.button(text::STOP).clicked().then_some(Act::Stop);
        let paused = instance::root()
            .and_then(|root| instance::socket(&root, name))
            .is_ok_and(|socket| crate::ctl::paused_marker(&socket).exists());
        let (label, act) = if paused {
            (text::RESUME, Act::Resume)
        } else {
            (text::PAUSE, Act::Pause)
        };
        let pause = (hv::CAN_PAUSE && ui.button(label).clicked()).then_some(act);
        stop.or(pause).map(|act| (name.to_owned(), act))
    } else if starting {
        ui.add_enabled(false, egui::Button::new(text::START));
        None
    } else {
        style::primary(ui, text::START).then(|| (name.to_owned(), Act::Start))
    }
}

/// An instance's card: its arched niche (gold while it runs), name and state, image and storage,
/// Start or Stop, Settings and a menu of the rest. Gold-edged when `lit`.
fn card(ui: &mut Ui, entry: &Entry, lit: bool, starting: bool) -> Option<(String, Act)> {
    let name = entry.name.clone();
    style::lit_card(ui, lit, |ui| {
        let mut act = None;
        let niche = style::niche(
            ui,
            tune::NICHE_HEIGHT,
            style::icons::PHONE,
            entry.running,
            &entry.name,
        );
        if niche.clicked() {
            act = Some((name.clone(), Act::Select));
        }
        ui.add_space(tune::GAP);
        ui.horizontal(|ui| {
            style::title(ui, &entry.name, tune::SECTION_TITLE_SIZE);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                style::badge(ui, state_word(entry.running), entry.running);
            });
        });
        let muted = style::color(style::palette(ui.visuals()).ink_muted);
        ui.add(
            egui::Label::new(
                RichText::new(text::card_line(&entry.image, entry.storage_gib))
                    .monospace()
                    .color(muted),
            )
            .truncate(),
        );
        ui.add_space(tune::GAP);
        ui.horizontal(|ui| {
            act = act
                .take()
                .or(start_stop(ui, &name, entry.running, starting));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let size = egui::Vec2::splat(tune::ICON_BUTTON);
                let more = style::tool(
                    ui,
                    size,
                    style::icons::MORE,
                    text::MORE_ACTIONS,
                    text::MORE_ACTIONS,
                );
                egui::Popup::menu(&more).show(|ui| {
                    if entry.running {
                        if ui
                            .add_enabled(no_google().is_none(), egui::Button::new(text::ADD_GOOGLE))
                            .on_hover_text(text::ADD_GOOGLE_HINT)
                            .on_disabled_hover_text(no_google().unwrap_or(text::ADD_GOOGLE_HINT))
                            .clicked()
                        {
                            act = Some((name.clone(), Act::AddGoogle));
                        }
                        if ui
                            .add_enabled(
                                no_play_protect().is_none(),
                                egui::Button::new(text::PLAY_PROTECT),
                            )
                            .on_hover_text(text::PLAY_PROTECT_HINT)
                            .on_disabled_hover_text(
                                no_play_protect().unwrap_or(text::PLAY_PROTECT_HINT),
                            )
                            .clicked()
                        {
                            act = Some((name.clone(), Act::PlayProtect));
                        }
                    } else {
                        if ui.button(text::POINTS).clicked() {
                            act = Some((name.clone(), Act::Points));
                        }
                        if ui
                            .button(text::DUPLICATE)
                            .on_hover_text(text::DUPLICATE_HINT)
                            .clicked()
                        {
                            act = Some((name.clone(), Act::Duplicate));
                        }
                        if style::danger_quiet(ui, text::DELETE) {
                            act = Some((name.clone(), Act::Delete));
                        }
                    }
                });
                if style::tool(
                    ui,
                    size,
                    style::icons::SLIDERS,
                    text::SETTINGS,
                    text::SETTINGS,
                )
                .clicked()
                {
                    act = Some((name.clone(), Act::Settings));
                }
            });
        });
        act
    })
}

/// The instances as a table: name, state, Android image and storage; a click on a name picks it.
fn list(ui: &mut Ui, shown: &[&Entry], selected: Option<&str>) -> Option<(String, Act)> {
    let p = style::palette(ui.visuals());
    let mut act = None;
    style::plinth_card(ui, |ui| {
        egui::Grid::new(copy::INSTANCE_TABLE_ID)
            .num_columns(4)
            .striped(true)
            .min_row_height(tune::LIST_ROW_HEIGHT)
            .spacing([tune::PAGE_PAD, tune::GAP])
            .show(ui, |ui| {
                for head in [
                    text::NAME,
                    text::STATUS_COLUMN,
                    text::IMAGE_COLUMN,
                    text::STORAGE,
                ] {
                    ui.label(
                        RichText::new(head)
                            .small()
                            .color(style::color(p.ink_subtle)),
                    );
                }
                ui.end_row();
                for entry in shown {
                    let on = selected == Some(entry.name.as_str());
                    if ui.selectable_label(on, &entry.name).clicked() {
                        act = Some((entry.name.clone(), Act::Select));
                    }
                    style::badge(ui, state_word(entry.running), entry.running);
                    let image = std::path::Path::new(&entry.image).file_name().map_or_else(
                        || text::NO_IMAGE.to_owned(),
                        |n| n.to_string_lossy().into_owned(),
                    );
                    ui.label(RichText::new(image).monospace());
                    ui.label(
                        RichText::new(format!("{}{}", entry.storage_gib, text::GIB)).monospace(),
                    );
                    ui.end_row();
                }
            });
    });
    act
}

/// Asks instance `name` to shut Android down.
fn stop(root: &std::path::Path, name: &str) -> String {
    ask(root, name, crate::ctl::WORD_SHUTDOWN, text::stopping(name))
}

/// that waits on a thread of its own and not in the window; a failure goes to the log.
fn ask(root: &std::path::Path, name: &str, word: &'static str, said: String) -> String {
    let socket = instance::socket(root, name);
    let socket = match socket {
        Ok(socket) => socket,
        Err(err) => return err.to_string(),
    };
    let stopping = std::thread::Builder::new()
        .name(copy::SHUTDOWN_REQUEST_THREAD.into())
        .spawn(
            move || match crate::ctl::request(&socket, word, &mut std::io::sink()) {
                Err(err) => log::warn!("{}", copy::file(&socket, &err)),
                Ok(reply) if reply != copy::CTL_OK => log::warn!("{reply}"),
                Ok(_) => {}
            },
        );
    match stopping {
        Ok(_) => said,
        Err(err) => copy::thread(&err),
    }
}

fn delete(root: &std::path::Path, name: &str) -> String {
    let removed = instance::remove(
        root,
        name,
        true,
        &mut std::io::sink(),
        &mut std::io::empty(),
    );
    match removed {
        Ok(_) => text::deleted(name),
        Err(err) => err.to_string(),
    }
}

/// Deletes the Android data of a stopped instance, so it starts as a new phone.
fn factory_reset(root: &std::path::Path, name: &str, running: bool) -> String {
    if running {
        return text::STOP_FIRST.to_owned();
    }
    let wiped = instance::wipe_data(root, name);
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

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.stop_setup();
        // An update under way is finished: cut off, it could leave half a program.
        if let Some(job) = self.updating.take() {
            let _ = job.join();
        }
        // What was downloaded is kept, and no downloader is left behind.
        if let Some(job) = self.downloading.take() {
            self.download_progress
                .cancel
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = job.join();
        }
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
    let mut launcher = Launcher::new(first_run::Env::real());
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
            naming_copy: None,
            copying: None,
            points: None,
            creating: false,
            status: String::new(),
            failed: None,
            updating: None,
            downloading: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: std::collections::HashMap::new(),
            selected: None,
            search: String::new(),
            view: 0,
            page: Page::Instances,
            watch: Default::default(),
            download_progress: Arc::default(),
            setup: first_run::Setup::default(),
            env: first_run::tests::env(&std::env::temp_dir().join("proteus-launch-none")),
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(720.0, 900.0))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        harness.get_by_label(text::SETUP_BY_HAND).click();
        harness.run();
        harness.get_by_label(text::NEW_INSTANCE).click();
        harness.run();
        harness.get_by_label(text::CREATE_AND_START).click();
        harness.run();
        assert_eq!(harness.state().status, text::NEEDS_IMAGE);

        // A finished download fills the empty field, but not one filled by hand meanwhile.
        let launcher = harness.state_mut();
        launcher.creating = false;
        launcher.use_downloaded("/images/downloaded");
        assert!(launcher.creating);
        assert_eq!(launcher.new.image, "/images/downloaded");
        launcher.new.image = "/images/by-hand".to_owned();
        launcher.use_downloaded("/images/downloaded");
        assert_eq!(launcher.new.image, "/images/by-hand");
    }

    #[test]
    fn duplicate_asks_a_name_and_says_why_a_copy_failed() {
        let launcher = Launcher {
            window: None,
            entries: vec![Entry {
                name: "phone".to_owned(),
                ..Entry::default()
            }],
            // Not due again while this runs, so this machine's instances are not listed.
            listed_at: Some(Instant::now() + Duration::from_secs(3600)),
            new: NewInstance::default(),
            form: None,
            confirm_delete: None,
            naming_copy: None,
            copying: None,
            points: None,
            creating: false,
            status: String::new(),
            failed: None,
            updating: None,
            downloading: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: std::collections::HashMap::new(),
            selected: None,
            search: String::new(),
            view: 0,
            page: Page::Instances,
            watch: Default::default(),
            download_progress: Arc::default(),
            setup: first_run::Setup::default(),
            env: first_run::tests::env(&std::env::temp_dir().join("proteus-launch-none")),
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(
                config::LAUNCHER_SIZE.0 as f32,
                config::LAUNCHER_SIZE.1 as f32,
            ))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        harness.get_by_label(text::DUPLICATE).click();
        harness.run();
        let asked = harness.state_mut().naming_copy.as_mut().unwrap();
        assert_eq!(asked.1, "phone-2");
        // Refused by its name alone, before any file is looked at.
        asked.1 = "not/allowed".to_owned();
        harness
            .get_all_by_label(text::DUPLICATE)
            .last()
            .unwrap()
            .click();
        // The spinner repaints for as long as the copy runs, so one frame at a time.
        harness.step();
        while harness.state().copying.is_some() {
            harness.step();
        }
        assert_eq!(harness.state().status, copy::INSTANCE_BAD_NAME);
    }

    #[test]
    fn the_button_beside_a_failure_puts_it_right_and_starts_the_instance() {
        use trouble::Failure;
        let root = std::env::temp_dir().join(format!("proteus-launch-fix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let args = ["--ram-mib", "999999", "--vcpus", "999", "--gpu"].map(str::to_owned);
        for (failure, button, gone) in [
            (Failure::BadMemory, copy::trouble::LESS_MEMORY, "999999"),
            (Failure::TooManyCpus, copy::trouble::FEWER_CPUS, "999"),
            (Failure::Crashed, copy::trouble::WITHOUT_GPU, "--gpu"),
        ] {
            instance::create(&root, "phone", &args, std::path::Path::new("/")).unwrap();
            let failed = format!("failed {}", failure.exit_code());
            std::fs::write(instance::state(&root, "phone").unwrap(), failed).unwrap();
            let mut launcher = Launcher::new(first_run::Env {
                instances: root.clone(),
                ..first_run::tests::env(&root)
            });
            launcher.selected = Some("phone".to_owned());
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1180.0, 800.0))
                .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
            harness.run_steps(3);
            harness.get_by_label(button).click();
            harness.run_steps(2);
            let now = instance::args(&root, "phone").unwrap();
            assert!(!now.iter().any(|arg| arg == gone), "{button}: {now:?}");
            assert_eq!(harness.state().status, "no start in tests", "{button}");
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn a_restore_point_is_saved_gone_back_to_and_deleted_from_the_dialog() {
        let root =
            std::env::temp_dir().join(format!("proteus-launch-point-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        instance::create(&root, "phone", &[], std::path::Path::new("/")).unwrap();
        let launcher = Launcher {
            entries: vec![Entry {
                name: "phone".to_owned(),
                ..Entry::default()
            }],
            listed_at: Some(Instant::now() + Duration::from_secs(3600)),
            points: Some(PointsView::read(root.clone(), "phone").unwrap()),
            ..Launcher::new(first_run::Env {
                instances: root.clone(),
                ..first_run::tests::env(&root)
            })
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(720.0, 900.0))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        // One frame at a time while a job runs, as its spinner never rests.
        let finish = |harness: &mut egui_kittest::Harness<'_, Launcher>| {
            harness.step();
            while harness.state().copying.is_some() {
                harness.step();
            }
            harness.run();
        };
        harness.get_by_label(text::POINT_SAVE).click();
        finish(&mut harness);
        assert_eq!(harness.state().status, copy::point_saved(1));
        harness.get_by_label(text::POINT_GO_BACK).click();
        harness.run();
        harness.get_by_label(text::POINT_GO_BACK).click();
        finish(&mut harness);
        assert_eq!(harness.state().status, copy::point_gone_back("phone"));
        assert_eq!(instance::point_count(&root, "phone"), 2);
        harness.state_mut().points = Some(PointsView::read(root.clone(), "phone").unwrap());
        harness.run();
        harness
            .get_all_by_label(text::DELETE)
            .last()
            .unwrap()
            .click();
        harness.run();
        harness
            .get_all_by_label(text::DELETE)
            .last()
            .unwrap()
            .click();
        finish(&mut harness);
        assert_eq!(harness.state().status, copy::point_dropped(1));
        assert_eq!(instance::point_count(&root, "phone"), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_copy_is_offered_the_first_free_name_that_fits() {
        let entries = [Entry {
            name: "phone-2".to_owned(),
            ..Entry::default()
        }];
        assert_eq!(copy_name(&entries, "phone"), "phone-3");
        let long = "a".repeat(config::INSTANCE_NAME_MAX);
        assert_eq!(copy_name(&[], &long).len(), config::INSTANCE_NAME_MAX);
    }

    #[test]
    fn a_new_instance_is_offered_with_the_gpu_on() {
        assert!(NewInstance::default().gpu);
    }

    #[test]
    #[ignore = "renders review images; needs a GPU and PROTEUS_UI_REVIEW"]
    fn review_launcher() {
        // Review data: what a real instance list holds, for the picture only.
        let entry = |name: &str, running| Entry {
            name: name.to_owned(),
            running,
            image: "/images/aosp_cf_arm64_only_phone".to_owned(),
            writable_system: running,
            storage_gib: 64,
            gpu: true,
            adb_port: 5555,
            keymap_dir: String::new(),
        };
        let launcher = Launcher {
            window: None,
            entries: vec![entry("android", true), entry("phone", false)],
            // Not due again while this runs, so a slow render does not list this machine's own.
            listed_at: Some(Instant::now() + Duration::from_secs(3600)),
            new: NewInstance::default(),
            form: None,
            confirm_delete: None,
            naming_copy: None,
            copying: None,
            points: None,
            creating: false,
            status: String::new(),
            failed: None,
            updating: None,
            downloading: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: std::collections::HashMap::new(),
            selected: None,
            search: String::new(),
            view: 0,
            page: Page::Instances,
            watch: Default::default(),
            download_progress: Arc::default(),
            setup: first_run::Setup::default(),
            env: first_run::tests::env(&std::env::temp_dir().join("proteus-launch-none")),
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(
                config::LAUNCHER_SIZE.0 as f32,
                config::LAUNCHER_SIZE.1 as f32,
            ))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        crate::style::review(&mut harness, "launcher");
        harness.state_mut().view = 1;
        crate::style::review(&mut harness, "launcher-list");
        harness.state_mut().view = 0;
        for (page, name) in [
            (Page::Images, "launcher-images"),
            (Page::KeyMaps, "launcher-keymaps"),
            (Page::Macros, "launcher-macros"),
        ] {
            harness.state_mut().page = page;
            crate::style::review(&mut harness, name);
        }
        harness.state_mut().page = Page::Instances;
        harness.state_mut().creating = true;
        crate::style::review(&mut harness, "launcher-new-instance");
        harness.state_mut().creating = false;
        harness.state_mut().confirm_delete = Some("phone".to_owned());
        crate::style::review(&mut harness, "launcher-delete");
        harness.state_mut().confirm_delete = None;
        harness.state_mut().naming_copy = Some(("phone".to_owned(), "phone-2".to_owned()));
        crate::style::review(&mut harness, "launcher-duplicate");
        harness.state_mut().naming_copy = None;
        harness.state_mut().selected = Some("phone".to_owned());
        let thread = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(5));
            Ok(String::new())
        });
        harness.state_mut().copying = Some(Job {
            holds: "phone".to_owned(),
            saying: text::duplicating("phone", "phone-2"),
            select: None,
            thread,
        });
        crate::style::review(&mut harness, "launcher-copying");
        harness.state_mut().copying = None;
        let root =
            std::env::temp_dir().join(format!("proteus-review-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let args = ["--android", "/images", "--kernel", "/k"].map(str::to_owned);
        instance::create(&root, "phone", &args, std::path::Path::new("/")).unwrap();
        harness.state_mut().form = Some(Form::open_in(root.clone(), "phone").unwrap());
        crate::style::review(&mut harness, "launcher-settings");
        harness.state_mut().form = None;
        let open = || PointsView::read(root.clone(), "phone").unwrap();
        harness.state_mut().points = Some(open());
        crate::style::review(&mut harness, "launcher-points-none");
        instance::save_point(&root, "phone").unwrap();
        instance::go_back(&root, "phone", 1).unwrap();
        harness.state_mut().points = Some(open());
        crate::style::review(&mut harness, "launcher-points");
        for (delete, name) in [
            (false, "launcher-points-back"),
            (true, "launcher-points-drop"),
        ] {
            harness.state_mut().points.as_mut().unwrap().ask = Some((1, delete));
            crate::style::review(&mut harness, name);
        }
        harness.state_mut().points = None;
        std::fs::remove_dir_all(&root).unwrap();
        // As the state files say: one that failed, one that runs but not as it should.
        std::fs::create_dir_all(&root).unwrap();
        for (name, state) in [
            ("phone", "failed 40"),
            ("android", "up\ncpu-drawing\nstorage-low"),
        ] {
            instance::create(&root, name, &args, std::path::Path::new("/")).unwrap();
            std::fs::write(instance::state(&root, name).unwrap(), state).unwrap();
        }
        let watch = &mut harness.state_mut().watch;
        watch.look(&root, "phone", false, false);
        watch.look(&root, "android", true, false);
        std::fs::remove_dir_all(&root).unwrap();
        crate::style::review(&mut harness, "launcher-failed");
        harness.state_mut().selected = Some("android".to_owned());
        crate::style::review(&mut harness, "launcher-warnings");
        harness.state_mut().entries.clear();
        harness.state_mut().setup.by_hand = true;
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
                ..Entry::default()
            }],
            listed_at: Some(Instant::now()),
            new: NewInstance::default(),
            creating: false,
            form: Some(Form::open_in(root.clone(), "phone").unwrap()),
            confirm_delete: None,
            naming_copy: None,
            copying: None,
            points: None,
            status: String::new(),
            failed: None,
            updating: None,
            downloading: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: std::collections::HashMap::new(),
            selected: None,
            search: String::new(),
            view: 0,
            page: Page::Instances,
            watch: Default::default(),
            download_progress: Arc::default(),
            setup: first_run::Setup::default(),
            env: first_run::tests::env(&std::env::temp_dir().join("proteus-launch-none")),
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
            naming_copy: None,
            copying: None,
            points: None,
            status: String::new(),
            failed: None,
            updating: None,
            downloading: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: std::collections::HashMap::new(),
            selected: None,
            search: String::new(),
            view: 0,
            page: Page::Instances,
            watch: Default::default(),
            download_progress: Arc::default(),
            setup: first_run::Setup::default(),
            env: first_run::tests::env(&std::env::temp_dir().join("proteus-launch-none")),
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
    fn google_sign_in_needs_an_arm_guest_and_the_installer() {
        assert_eq!(google_unavailable(true, true), None);
        assert_eq!(
            google_unavailable(true, false),
            Some(text::ADD_GOOGLE_NO_SCRIPT)
        );
        assert_eq!(
            google_unavailable(false, true),
            Some(text::GOOGLE_NEEDS_ARM64)
        );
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
                ..Entry::default()
            }],
            listed_at: Some(Instant::now()),
            new: NewInstance::default(),
            form: None,
            confirm_delete: None,
            naming_copy: None,
            copying: None,
            points: None,
            creating: false,
            status: String::new(),
            failed: None,
            updating: None,
            downloading: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: None,
            started: [("phone".to_owned(), child)].into(),
            selected: None,
            search: String::new(),
            view: 0,
            page: Page::Instances,
            watch: Default::default(),
            download_progress: Arc::default(),
            setup: first_run::Setup::default(),
            env: first_run::tests::env(&std::env::temp_dir().join("proteus-launch-none")),
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(720.0, 900.0))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        use egui_kittest::kittest::NodeT as _;
        assert!(
            // On its card and in the aside alike.
            harness
                .get_all_by_label(text::START)
                .all(|start| start.accesskit_node().is_disabled())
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
                ..Entry::default()
            }],
            listed_at: Some(Instant::now()),
            new: NewInstance::default(),
            form: None,
            confirm_delete: None,
            naming_copy: None,
            copying: None,
            points: None,
            creating: false,
            status: String::new(),
            failed: None,
            updating: None,
            downloading: None,
            adding_google: None,
            play_protect_job: None,
            play_protect: Some(("phone".to_owned(), "1234567890".to_owned())),
            started: std::collections::HashMap::new(),
            selected: None,
            search: String::new(),
            view: 0,
            page: Page::Instances,
            watch: Default::default(),
            download_progress: Arc::default(),
            setup: first_run::Setup::default(),
            env: first_run::tests::env(&std::env::temp_dir().join("proteus-launch-none")),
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
            ..Entry::default()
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
