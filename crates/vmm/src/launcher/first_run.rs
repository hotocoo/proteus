//! The one-press setup a launcher with no instance shows: download Android if it is not here,
//! make an instance fitted to this computer, start it and wait until Android has booted. Each step
//! finds what an earlier try already did, so pressing again carries on.

use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Instant;

use egui::Ui;

use super::Launcher;
use crate::config::{self, style as tune};
use crate::copy::gui as text;
use crate::image_download::{self, Progress, Source, Stage};
use crate::settings::Settings;
use crate::trouble::{self, Fix};
use crate::{copy, instance, style};

/// What the setup touches, so a test can give it a scratch folder and stand-ins.
#[derive(Clone)]
pub struct Env {
    /// The folder of instances; downloaded images are beside it.
    pub instances: PathBuf,
    pub source: Arc<Source>,
    /// Whether this computer can run Android at all, asked before anything is downloaded.
    pub check: fn() -> Result<(), String>,
    pub start: fn(&str) -> Result<Child, String>,
    pub booted: fn(&str) -> bool,
}

impl Env {
    pub fn real() -> Self {
        Self {
            instances: instance::root().unwrap_or_default(),
            source: Arc::new(Source::google()),
            check: this_computer,
            start: super::start,
            booted,
        }
    }

    fn images(&self) -> PathBuf {
        self.instances.with_file_name(config::IMAGES_DIR)
    }
}

fn this_computer() -> Result<(), String> {
    use hv::HypervisorBackend as _;
    instance::root().map_err(copy::setup_unfinished)?;
    hv::Host::probe().map_err(|err| copy::no_hypervisor(&err.to_string()))?;
    config::bundled_kernel()
        .map(drop)
        .ok_or_else(|| text::SETUP_NO_KERNEL.to_owned())
}

fn booted(name: &str) -> bool {
    super::guest_shell(name, config::BOOT_COMPLETED_QUERY).is_ok_and(|said| said == "1")
}

#[derive(Default)]
pub enum Phase {
    #[default]
    Idle,
    /// Checking, downloading, unpacking and making the instance; gives its name.
    Preparing(Arc<Progress>, JoinHandle<Result<String, String>>),
    /// The instance runs and Android is booting; the thread ends once it has.
    Starting(Instant, Arc<Progress>, JoinHandle<()>),
}

#[derive(Default)]
pub struct Setup {
    pub phase: Phase,
    /// The instance this setup made, so that another press starts it rather than making another.
    pub made: Option<String>,
    /// Why the last press did not get there.
    pub said: String,
    /// The person asked for the usual pages instead.
    pub by_hand: bool,
    /// Whether the image is here already, and how much of a cut-off download is.
    have_image: bool,
    part: u64,
}

/// Everything before the start: blocks. Gives the new instance's name.
fn prepare(env: &Env, progress: &Progress) -> Result<String, String> {
    (env.check)()?;
    let images = env.images();
    image_download::tidy(&images);
    let here = env
        .source
        .folder(&images)
        .join(config::SYSTEM_IMAGE)
        .is_file();
    let download = if here {
        0
    } else {
        (config::IMAGE_PACKAGE_BYTES + config::IMAGE_UNPACKED_BYTES)
            .saturating_sub(Source::part(&images))
    };
    let free = env
        .instances
        .ancestors()
        .find(|dir| dir.is_dir())
        .and_then(instance::free_bytes);
    let needed = download + config::FIRST_BOOT_BYTES;
    if free.is_some_and(|free| free < needed) {
        return Err(copy::no_room_for_android(needed));
    }
    let folder = image_download::download_from(&env.source, &images, progress)?;
    make(env, &folder, free.map(|free| free.saturating_sub(download)))
}

/// A Gaming instance fitted to this computer, with as much storage as its disk has room for.
fn make(env: &Env, image: &Path, free: Option<u64>) -> Result<String, String> {
    let root = &env.instances;
    let taken = |name: &str| instance::dir(root, name).is_ok_and(|dir| dir.exists());
    let name = (1..)
        .map(|n| match n {
            1 => config::DEFAULT_INSTANCE.to_owned(),
            n => format!("{}{n}", config::DEFAULT_INSTANCE),
        })
        .find(|name| !taken(name))
        .unwrap_or_default();
    let mut settings = Settings::from_args(&super::new_args(&image.to_string_lossy(), "", true));
    crate::settings_ui::apply_preset(&mut settings, &config::PRESET_GAMING);
    settings.userdata_gib = storage_gb(free);
    let keymaps = instance::dir(root, &name)
        .map_err(copy::setup_unfinished)?
        .join(config::INSTANCE_KEYMAPS_DIR);
    settings.keymap_dir = keymaps.to_string_lossy().into_owned();
    instance::create(root, &name, &settings.to_args(), root).map_err(copy::setup_unfinished)?;
    Ok(name)
}

/// The largest first-run storage size whose data would fit in `free` bytes.
fn storage_gb(free: Option<u64>) -> u64 {
    config::FIRST_RUN_STORAGE_GB
        .into_iter()
        .find(|gb| {
            free.is_some_and(|free| {
                config::userdata_bytes(*gb, false).is_some_and(|bytes| bytes <= free)
            })
        })
        .unwrap_or(config::DEFAULT_USERDATA_GIB)
}

/// Seconds left at the rate since the step began, once it has run long enough to tell.
fn time_left(done: u64, base: u64, total: u64, elapsed: std::time::Duration) -> Option<u64> {
    let got = done.checked_sub(base).filter(|got| *got > 0)?;
    (elapsed >= config::SETUP_RATE_SETTLE)
        .then(|| (total.saturating_sub(done) as f64 * elapsed.as_secs_f64() / got as f64) as u64)
}

/// The last line an instance that quit printed.
fn last_words(root: &Path, name: &str) -> String {
    trouble::log_end(root, name)
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .to_owned()
}

impl Launcher {
    /// Whether the window shows the setup instead of the usual pages.
    pub(super) fn setting_up(&self) -> bool {
        !self.setup.by_hand
            && (!matches!(self.setup.phase, Phase::Idle)
                || self.setup.made.is_some()
                || self.entries.is_empty())
    }

    /// Looks at what an earlier try left, for what the button says.
    pub(super) fn look_for_image(&mut self) {
        let images = self.env.images();
        let folder = self.env.source.folder(&images);
        self.setup.have_image = folder.join(config::SYSTEM_IMAGE).is_file();
        self.setup.part = Source::part(&images);
    }

    fn press(&mut self) {
        self.setup.said.clear();
        let made = self
            .setup
            .made
            .clone()
            .filter(|name| instance::args(&self.env.instances, name).is_ok());
        match made {
            Some(name) => self.boot(&name),
            None => {
                let progress = Arc::new(Progress::default());
                let (env, shared) = (self.env.clone(), Arc::clone(&progress));
                let job = std::thread::spawn(move || prepare(&env, &shared));
                self.setup.phase = Phase::Preparing(progress, job);
            }
        }
    }

    /// Starts `name`, unless it runs already, and watches for Android to boot.
    fn boot(&mut self, name: &str) {
        if !self.started.contains_key(name) {
            self.watch.starting(&self.env.instances, name);
            match (self.env.start)(name) {
                Ok(child) => {
                    self.started.insert(name.to_owned(), child);
                }
                Err(why) => {
                    self.setup.said = text::setup_did_not_start(&why);
                    return;
                }
            }
        }
        let progress = Arc::new(Progress::default());
        let (booted, shared) = (self.env.booted, Arc::clone(&progress));
        let owned = name.to_owned();
        let job = std::thread::spawn(move || {
            while !shared.cancel.load(Ordering::SeqCst) && !booted(&owned) {
                std::thread::sleep(config::SETUP_BOOT_POLL);
            }
        });
        self.listed_at = None;
        self.setup.phase = Phase::Starting(Instant::now(), progress, job);
    }

    /// Moves the setup on. Before the list is read again, which forgets ended programs.
    pub(super) fn advance_setup(&mut self, ctx: &egui::Context) {
        match std::mem::take(&mut self.setup.phase) {
            Phase::Idle => return,
            Phase::Preparing(progress, job) => {
                if job.is_finished() {
                    match job.join() {
                        Ok(Ok(name)) => {
                            self.setup.made = Some(name.clone());
                            self.selected = Some(name.clone());
                            self.boot(&name);
                        }
                        Ok(Err(why)) => self.setup.said = why,
                        Err(_) => self.setup.said = text::SETUP_STOPPED.to_owned(),
                    }
                    self.listed_at = None;
                } else {
                    self.setup.phase = Phase::Preparing(progress, job);
                }
            }
            Phase::Starting(since, progress, job) => {
                let name = self.setup.made.clone().unwrap_or_default();
                let ended = match self.started.get_mut(&name).map(Child::try_wait) {
                    Some(Ok(None)) => None,
                    Some(Ok(Some(status))) => Some(Some(status)),
                    // Already collected: its log says which it was.
                    Some(Err(_)) | None => Some(None),
                };
                if job.is_finished() {
                    self.setup.made = None;
                    self.setup.by_hand = true;
                    self.status = text::SETUP_DONE.to_owned();
                } else if let Some(status) = ended {
                    progress.cancel.store(true, Ordering::SeqCst);
                    self.started.remove(&name);
                    let root = &self.env.instances;
                    self.setup.said = match status {
                        // The card says what went wrong, with a button for it.
                        Some(status) if self.watch.ended(root, &name, status) => String::new(),
                        Some(_) => text::SETUP_CLOSED.to_owned(),
                        None => text::setup_did_not_start(&last_words(root, &name)),
                    };
                } else {
                    if since.elapsed() > config::SETUP_BOOT_TIMEOUT {
                        self.setup.said = text::SETUP_SLOW.to_owned();
                    }
                    self.setup.phase = Phase::Starting(since, progress, job);
                }
            }
        }
        ctx.request_repaint_after(config::SETUP_BOOT_POLL.min(config::SETUP_REPAINT));
    }

    /// Stops what the setup does, keeping what was downloaded, as the window closes.
    pub(super) fn stop_setup(&mut self) {
        match std::mem::take(&mut self.setup.phase) {
            Phase::Preparing(progress, job) => {
                progress.cancel.store(true, Ordering::SeqCst);
                let _ = job.join();
            }
            // Android keeps running; only the watching stops.
            Phase::Starting(_, progress, _) => progress.cancel.store(true, Ordering::SeqCst),
            Phase::Idle => {}
        }
    }

    pub(super) fn setup_page(&mut self, ui: &mut Ui) {
        let mut press = false;
        let mut fix = None;
        let idle = matches!(self.setup.phase, Phase::Idle);
        let made = self.setup.made.clone().filter(|_| idle);
        let problems = made.as_deref().map_or_else(Vec::new, |name| {
            let args = instance::args(&self.env.instances, name).unwrap_or_default();
            self.watch.problems(name, false, &args)
        });
        // The remedy goes on with the setup too, so its button stands alone.
        let remedy = problems.iter().any(|problem| problem.fix.is_some());
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(tune::PAGE_PAD);
                ui.vertical_centered(|ui| {
                    ui.set_max_width(tune::SETUP_WIDTH);
                    fix = ui
                        .with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            trouble::show(ui, &problems)
                        })
                        .inner;
                    press = self.setup_card(ui, remedy);
                });
            });
        });
        if press {
            self.press();
        }
        if let (Some(fix), Some(name)) = (fix, made) {
            self.setup_fix(&name, fix);
        }
    }

    /// Does what the button beside a failed first start offers, and starts again here.
    fn setup_fix(&mut self, name: &str, fix: Fix) {
        if matches!(fix, Fix::Report | Fix::ChooseImage) {
            self.fix(name, fix);
            return;
        }
        match trouble::apply(&self.env.instances, name, fix) {
            Ok(()) => self.press(),
            Err(err) => self.status = err.to_string(),
        }
    }

    /// The card, unless a `remedy` is offered in its place, and the way to the usual pages;
    /// whether the card's button was pressed.
    fn setup_card(&mut self, ui: &mut Ui, remedy: bool) -> bool {
        let press = !remedy && self.setup_offer(ui);
        ui.add_space(tune::GAP);
        let quiet = if self.entries.is_empty() {
            text::SETUP_BY_HAND
        } else {
            text::SETUP_TO_LIST
        };
        // Leaving while it works would hide what it is doing.
        if matches!(self.setup.phase, Phase::Idle | Phase::Starting(..)) && ui.link(quiet).clicked()
        {
            self.setup.by_hand = true;
        }
        press
    }

    fn setup_offer(&self, ui: &mut Ui) -> bool {
        let gold = style::color(style::palette(ui.visuals()).accent);
        let mut press = false;
        style::well_card(ui, |ui| {
            ui.vertical_centered(|ui| {
                let size = egui::Vec2::splat(tune::EMPTY_ICON_SIZE);
                let (niche, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                style::icon(ui.painter(), niche, style::icons::TEMPLE, gold);
                style::display(ui, text::SETUP_TITLE);
                ui.add_space(tune::GAP);
                match &self.setup.phase {
                    Phase::Idle => {
                        let hint = if self.setup.have_image {
                            text::SETUP_NO_DOWNLOAD
                        } else {
                            text::SETUP_DOWNLOADS
                        };
                        style::hint(ui, hint);
                        ui.add_space(tune::GAP);
                        let again = self.setup.part > 0 || !self.setup.said.is_empty();
                        let label = if again {
                            text::SETUP_CARRY_ON
                        } else {
                            text::SETUP_BUTTON
                        };
                        press = style::big(ui, label, tune::SETUP_BUTTON.into());
                    }
                    Phase::Preparing(progress, _) => working(ui, progress),
                    Phase::Starting(..) => {
                        ui.spinner();
                        ui.label(text::SETUP_STARTING);
                        style::hint(ui, text::SETUP_FIRST_START);
                    }
                }
                if !self.setup.said.is_empty() {
                    ui.add_space(tune::GAP);
                    ui.label(&self.setup.said);
                }
            });
        });
        press
    }
}

/// How far the download or unpacking is, in words and a bar where it can be told.
fn working(ui: &mut Ui, progress: &Progress) {
    let step = progress.step();
    let words = match step.stage {
        Stage::Checking => text::SETUP_CHECKING,
        Stage::Downloading => text::SETUP_DOWNLOADING,
        Stage::Unpacking => text::SETUP_UNPACKING,
    };
    ui.label(words);
    if step.total == 0 {
        ui.spinner();
        return;
    }
    let part = step.done as f32 / step.total as f32;
    ui.add(egui::ProgressBar::new(part.min(1.0)));
    if step.stage == Stage::Downloading {
        let mut line = text::setup_amount(step.done, step.total);
        let left = time_left(step.done, step.base, step.total, step.since.elapsed());
        if let Some(seconds) = left {
            line = format!("{line}, {}", text::setup_time_left(seconds));
        }
        style::hint(ui, &line);
        style::hint(ui, text::SETUP_MAY_CLOSE);
    }
}

#[cfg(test)]
pub mod tests {
    use std::time::Duration;

    use egui_kittest::kittest::Queryable;

    use super::super::{Launcher, Page};
    use super::*;
    use crate::image_download::tests::{scratch, site, stand_in};

    /// A launcher's surroundings that reach nothing of this computer's: no instances, a download
    /// address nothing answers and a start that runs nothing.
    pub fn env(dir: &Path) -> Env {
        Env {
            instances: dir.join("instances"),
            source: Arc::new(Source {
                page: "http://127.0.0.1:1/page".to_owned(),
                links: "http://127.0.0.1:1/".to_owned(),
                package: "image.zip".to_owned(),
                protocols: "=http",
            }),
            check: || Ok(()),
            start: |_| Err("no start in tests".to_owned()),
            booted: |_| false,
        }
    }

    fn launcher(env: Env) -> Launcher {
        Launcher::new(env)
    }

    fn harness(launcher: Launcher, size: (f32, f32)) -> egui_kittest::Harness<'static, Launcher> {
        let harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(size.0, size.1))
            .build_ui_state(|ui, launcher: &mut Launcher| launcher.ui(ui), launcher);
        style::apply(&harness.ctx);
        harness
    }

    /// Frames until the setup is no longer in `phase`'s kind, one at a time as it repaints.
    fn until(harness: &mut egui_kittest::Harness<'_, Launcher>, done: fn(&Setup) -> bool) {
        let began = Instant::now();
        while !done(&harness.state().setup) {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "the setup stalled"
            );
            std::thread::sleep(Duration::from_millis(5));
            harness.step();
        }
    }

    #[test]
    fn one_press_downloads_makes_a_gaming_instance_and_starts_it() {
        let dir = scratch("first-run");
        let package = stand_in(&dir, 200_000);
        let site = site(package);
        let mut env = env(&dir);
        env.source = Arc::new(site.source);
        env.start = |_| {
            std::process::Command::new(if cfg!(windows) { "timeout" } else { "sleep" })
                .arg("30")
                .spawn()
                .map_err(|err| err.to_string())
        };
        env.booted = |_| true;
        let root = env.instances.clone();
        let mut harness = harness(launcher(env), (1180.0, 800.0));
        harness.run_steps(2);
        assert_eq!(
            site.sent.load(Ordering::SeqCst),
            0,
            "nothing before the press"
        );
        harness.get_by_label(text::SETUP_DOWNLOADS);
        harness.get_by_label(text::SETUP_BUTTON).click();
        harness.step();
        until(&mut harness, |setup| setup.by_hand);
        assert_eq!(harness.state().status, text::SETUP_DONE);
        let args = instance::args(&root, config::DEFAULT_INSTANCE).unwrap();
        let settings = Settings::from_args(&args);
        assert!(settings.gpu);
        assert!(
            Path::new(&settings.android)
                .join(config::SYSTEM_IMAGE)
                .is_file()
        );
        for child in harness.state_mut().started.values_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failure_says_why_and_the_next_press_carries_on_without_a_second_instance() {
        let dir = scratch("first-run-fail");
        let mut env = env(&dir);
        env.check = || Err("turn it on".to_owned());
        let mut harness = harness(launcher(env), (720.0, 600.0));
        harness.run_steps(2);
        harness.get_by_label(text::SETUP_BUTTON).click();
        harness.step();
        until(&mut harness, |setup| !setup.said.is_empty());
        assert_eq!(harness.state().setup.said, "turn it on");
        harness.step();
        harness.get_by_label(text::SETUP_CARRY_ON);

        // The image is there, but starting fails: the instance made is kept for the next press.
        let env = &mut harness.state_mut().env;
        env.check = || Ok(());
        let folder = env.source.folder(&env.images());
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(config::SYSTEM_IMAGE), [1]).unwrap();
        let root = env.instances.clone();
        for _ in 0..2 {
            harness.get_by_label(text::SETUP_CARRY_ON).click();
            harness.step();
            until(&mut harness, |setup| {
                matches!(setup.phase, Phase::Idle) && !setup.said.is_empty()
            });
            harness.step();
            assert_eq!(
                harness.state().setup.said,
                text::setup_did_not_start("no start in tests")
            );
        }
        assert_eq!(instance::list(&root).unwrap().len(), 1);
        harness.get_by_label(text::SETUP_TO_LIST).click();
        harness.run();
        harness.get_by_label(text::LAUNCHER_SUBTITLE);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_first_start_that_crashes_offers_its_remedy_and_starts_again_with_it() {
        let dir = scratch("first-run-crash");
        let mut env = env(&dir);
        env.start = |_| {
            std::process::Command::new("sh")
                .args(["-c", "kill -SEGV $$"])
                .spawn()
                .map_err(|err| err.to_string())
        };
        let folder = env.source.folder(&env.images());
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(config::SYSTEM_IMAGE), [1]).unwrap();
        let root = env.instances.clone();
        let mut harness = harness(launcher(env), (720.0, 600.0));
        harness.run_steps(2);
        harness.get_by_label(text::SETUP_BUTTON).click();
        harness.step();
        until(&mut harness, |setup| {
            matches!(setup.phase, Phase::Idle) && setup.made.is_some()
        });
        harness.step();
        let gpu = || {
            let args = instance::args(&root, config::DEFAULT_INSTANCE).unwrap();
            Settings::from_args(&args).gpu
        };
        assert!(gpu());
        harness.get_by_label(copy::trouble::WITHOUT_GPU).click();
        harness.step();
        assert!(!gpu(), "the remedy is saved");
        harness.step();
        until(&mut harness, |setup| matches!(setup.phase, Phase::Idle));
        harness.step();
        // Without the GPU to blame, only another try is left.
        harness.get_by_label(copy::trouble::TRY_AGAIN);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn someone_with_instances_sees_the_list_as_before() {
        let dir = scratch("first-run-has");
        let env = env(&dir);
        let args = ["--android", "/images"].map(str::to_owned);
        instance::create(&env.instances, "mine", &args, &dir).unwrap();
        let mut harness = harness(launcher(env), (1180.0, 800.0));
        harness.run_steps(2);
        assert!(harness.query_by_label(text::SETUP_BUTTON).is_none());
        assert_eq!(harness.state().page, Page::Instances);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn setting_it_up_myself_has_a_way_back() {
        let dir = scratch("first-run-back");
        let mut harness = harness(launcher(env(&dir)), (720.0, 600.0));
        harness.run_steps(2);
        harness.get_by_label(text::SETUP_BY_HAND).click();
        harness.run();
        harness.get_by_label(text::SETUP_BACK).click();
        harness.run();
        harness.get_by_label(text::SETUP_BUTTON);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn storage_and_time_left() {
        assert_eq!(storage_gb(Some(100_000_000_000)), 64);
        assert_eq!(storage_gb(Some(40_000_000_000)), 32);
        assert_eq!(
            storage_gb(Some(5_000_000_000)),
            config::DEFAULT_USERDATA_GIB
        );
        assert_eq!(storage_gb(None), config::DEFAULT_USERDATA_GIB);
        let settled = config::SETUP_RATE_SETTLE * 2;
        assert_eq!(time_left(600, 0, 900, settled), Some(3));
        assert_eq!(time_left(100, 100, 900, settled), None);
        assert_eq!(time_left(600, 0, 900, Duration::ZERO), None);
    }

    #[test]
    #[ignore = "renders review images; needs a GPU and PROTEUS_UI_REVIEW"]
    fn review_setup() {
        let dir = scratch("first-run-review");
        for (size, tag) in [((1180.0, 800.0), "large"), ((720.0, 520.0), "small")] {
            let mut launcher = launcher(env(&dir));
            // Not due again, so what is set here by hand stays.
            launcher.listed_at = Some(Instant::now() + Duration::from_secs(3600));
            let mut harness = harness(launcher, size);
            let shot = |harness: &mut egui_kittest::Harness<'_, Launcher>, name: &str| {
                style::review(harness, &format!("setup-{name}-{tag}"));
            };
            shot(&mut harness, "first");
            harness.state_mut().setup.have_image = true;
            shot(&mut harness, "have-image");
            harness.state_mut().setup.have_image = false;
            harness.state_mut().setup.said = copy::DOWNLOAD_STOPPED.to_owned();
            harness.state_mut().setup.part = 1;
            shot(&mut harness, "cut");
            harness.state_mut().setup.said = copy::no_hypervisor("hypervisor: denied");
            shot(&mut harness, "no-hypervisor");
            harness.state_mut().setup.said.clear();
            for (stage, done, total, name) in [
                (Stage::Checking, 0, 0, "checking"),
                (
                    Stage::Downloading,
                    420_000_000,
                    1_150_000_000,
                    "downloading",
                ),
                (Stage::Unpacking, 900_000_000, 2_000_000_000, "unpacking"),
            ] {
                let progress = Arc::new(Progress::default());
                // Begun some way back, so the line with the time left shows.
                progress.begin(stage, done / 2, total);
                progress.reached(done);
                std::thread::sleep(config::SETUP_RATE_SETTLE);
                let job = std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_secs(20));
                    Ok(String::new())
                });
                harness.state_mut().setup.phase = Phase::Preparing(progress, job);
                shot(&mut harness, name);
            }
            let job = std::thread::spawn(|| std::thread::sleep(Duration::from_secs(20)));
            harness.state_mut().setup.made = Some("phone".to_owned());
            let child = std::process::Command::new("sleep")
                .arg("20")
                .spawn()
                .unwrap();
            harness
                .state_mut()
                .started
                .insert("phone".to_owned(), child);
            harness.state_mut().setup.phase = Phase::Starting(Instant::now(), Arc::default(), job);
            shot(&mut harness, "starting");
            harness.state_mut().setup.said = text::SETUP_SLOW.to_owned();
            shot(&mut harness, "slow");
            for child in harness.state_mut().started.values_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let launcher = harness.state_mut();
            launcher.started.clear();
            launcher.setup.phase = Phase::Idle;
            launcher.setup.said = text::setup_did_not_start("");
            launcher.entries = vec![super::super::Entry {
                name: "phone".to_owned(),
                ..Default::default()
            }];
            shot(&mut harness, "failed-after-create");
            #[cfg(unix)]
            {
                let launcher = harness.state_mut();
                let crash = std::os::unix::process::ExitStatusExt::from_raw(libc::SIGSEGV);
                launcher.watch.ended(&dir, "phone", crash);
                launcher.setup.said.clear();
                shot(&mut harness, "crashed");
            }
            let launcher = harness.state_mut();
            launcher.setup.made = None;
            launcher.setup.by_hand = true;
            launcher.status = text::SETUP_DONE.to_owned();
            shot(&mut harness, "done");
            let launcher = harness.state_mut();
            launcher.status.clear();
            launcher.entries.clear();
            shot(&mut harness, "by-hand");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The real setup against this computer and a real image already under `PROTEUS_HOME`
    /// (nothing is downloaded): prints the instance's options, to start it by hand, headless.
    #[test]
    #[ignore = "needs PROTEUS_HOME with the image under images/"]
    fn prepares_a_real_instance_from_an_image_already_here() {
        assert!(std::env::var_os(config::PROTEUS_HOME_VARIABLE).is_some());
        let mut env = Env::real();
        // Nothing may be fetched. The real check of this computer runs, so the test program must
        // be signed for the hypervisor and have the kernel beside it.
        env.source = Arc::new(Source {
            page: "http://127.0.0.1:1/page".to_owned(),
            links: "http://127.0.0.1:1/".to_owned(),
            protocols: "=http",
            ..Source::google()
        });
        let name = prepare(&env, &Progress::default()).unwrap();
        println!(
            "{name} {:?}",
            instance::args(&env.instances, &name).unwrap()
        );
    }
}
