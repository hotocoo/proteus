//! What went wrong, in one plain sentence with at most one safe remedy. The emulator records a
//! failure it knows by its error's type (as its exit status, and in the instance's `state` file),
//! and what runs but not as it should; the launcher turns both into words and a button.
#![cfg_attr(not(host_board), allow(dead_code))]

use std::collections::{BTreeSet, HashMap};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use egui::Ui;

use crate::config::{self, Config};
use crate::copy::{self, trouble as text};
use crate::{VmmError, instance, style};

/// Why an emulator ended. The order is its exit status, so add new ones at the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    ImageMissing,
    KernelMissing,
    BadKernel,
    BadMemory,
    TooManyCpus,
    DiskFull,
    InUse,
    /// Killed or crashed, so it said nothing.
    Stopped,
    Crashed,
    Unknown,
}

const FAILURES: [Failure; 10] = [
    Failure::ImageMissing,
    Failure::KernelMissing,
    Failure::BadKernel,
    Failure::BadMemory,
    Failure::TooManyCpus,
    Failure::DiskFull,
    Failure::InUse,
    Failure::Stopped,
    Failure::Crashed,
    Failure::Unknown,
];

impl Failure {
    /// The failure `err` is, told by its type and which configured file it names.
    pub(crate) fn of(err: &VmmError, config: &Config) -> Self {
        match err {
            VmmError::File { path, source } => match source.kind() {
                ErrorKind::StorageFull => Self::DiskFull,
                ErrorKind::AddrInUse => Self::InUse,
                _ if Some(path) == config.ctl.as_ref() => Self::InUse,
                ErrorKind::NotFound if *path == config.kernel => Self::KernelMissing,
                ErrorKind::NotFound
                    if config
                        .android
                        .as_ref()
                        .is_some_and(|a| path.starts_with(&a.images)) =>
                {
                    Self::ImageMissing
                }
                _ => Self::Unknown,
            },
            VmmError::Config(why) if *why == copy::DATA_DIR_LOCKED => Self::InUse,
            VmmError::Config(why) if *why == copy::TOO_MANY_VCPUS => Self::TooManyCpus,
            VmmError::Config(why) if *why == copy::RAM_UNMAPPABLE => Self::BadMemory,
            VmmError::Board(arch::ArchError::KernelImage(_)) => Self::BadKernel,
            // The only thing whose size the user chooses is the memory.
            VmmError::Board(arch::ArchError::Layout(_)) => Self::BadMemory,
            _ => Self::Unknown,
        }
    }

    pub(crate) fn exit_code(self) -> u8 {
        config::FAILURE_EXIT_BASE + self as u8
    }

    fn numbered(code: i32) -> Option<Self> {
        let index = code.checked_sub(config::FAILURE_EXIT_BASE.into())?;
        FAILURES.get(usize::try_from(index).ok()?).copied()
    }

    /// What an emulator that ended with `status` failed of; `None` when it ended well.
    fn from_exit(status: std::process::ExitStatus) -> Option<Self> {
        if status.success() {
            return None;
        }
        #[cfg(unix)]
        if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
            let crash = [libc::SIGABRT, libc::SIGSEGV, libc::SIGBUS, libc::SIGILL];
            return Some(if crash.contains(&signal) {
                Self::Crashed
            } else {
                Self::Stopped
            });
        }
        Some(status.code().map_or(Self::Unknown, Self::from_code))
    }

    /// The failure an exit `code` stands for. Windows gives what crashed a negative one.
    fn from_code(code: i32) -> Self {
        if code == config::PANIC_EXIT || (cfg!(windows) && code < 0) {
            return Self::Crashed;
        }
        Self::numbered(code).unwrap_or(Self::Unknown)
    }
}

/// Something a running instance does not do as it should.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Note {
    CpuDrawing,
    SlowBoot,
    NoNetwork,
    StorageLow,
    HostDiskLow,
}

impl Note {
    fn id(self) -> &'static str {
        match self {
            Self::CpuDrawing => "cpu-drawing",
            Self::SlowBoot => "slow-boot",
            Self::NoNetwork => "no-network",
            Self::StorageLow => "storage-low",
            Self::HostDiskLow => "host-disk-low",
        }
    }
}

const NOTES: [Note; 5] = [
    Note::CpuDrawing,
    Note::SlowBoot,
    Note::NoNetwork,
    Note::StorageLow,
    Note::HostDiskLow,
];

/// What an instance's `state` file says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// The emulator started and has not said that it ended.
    pub up: bool,
    pub failed: Option<Failure>,
    pub notes: BTreeSet<Note>,
    /// The adb port in use, which is not the saved one when that was taken.
    pub adb_port: Option<u16>,
}

const UP: &str = "up";
const FAILED: &str = "failed ";
const ADB: &str = "adb ";

impl State {
    fn written(&self) -> String {
        let mut lines = Vec::new();
        if self.up {
            lines.push(UP.to_owned());
        }
        if let Some(failed) = self.failed {
            lines.push(format!("{FAILED}{}", failed.exit_code()));
        }
        if let Some(port) = self.adb_port {
            lines.push(format!("{ADB}{port}"));
        }
        lines.extend(self.notes.iter().map(|note| note.id().to_owned()));
        lines.join("\n")
    }

    fn parse(text: &str) -> Self {
        let mut state = Self::default();
        for line in text.lines() {
            if line == UP {
                state.up = true;
            } else if let Some(code) = line.strip_prefix(FAILED) {
                state.failed = code.parse().ok().and_then(Failure::numbered);
            } else if let Some(port) = line.strip_prefix(ADB) {
                state.adb_port = port.parse().ok();
            } else if let Some(note) = NOTES.into_iter().find(|note| note.id() == line) {
                state.notes.insert(note);
            }
        }
        state
    }

    fn read(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }
}

/// This emulator's own state file and what it holds, while it is a named instance.
static OWN: Mutex<Option<(PathBuf, State)>> = Mutex::new(None);

/// Changes this emulator's state and writes it if that changed anything.
fn record(change: impl FnOnce(&mut State)) {
    let mut own = OWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((path, state)) = own.as_mut() else {
        return;
    };
    let before = state.clone();
    change(state);
    if *state != before
        && let Err(err) = instance::write_atomic(path, state.written())
    {
        log::warn!("{}", copy::file(path, &err));
    }
}

/// Starts keeping the state of the instance `name`.
pub(crate) fn begin(name: &str) {
    let Ok(root) = instance::root() else {
        return;
    };
    let Ok(path) = instance::state(&root, name) else {
        return;
    };
    *OWN.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((path, State::default()));
    record(|state| state.up = true);
}

/// The emulator is ending as it was asked to.
pub(crate) fn end() {
    record(|state| *state = State::default());
}

pub(crate) fn failed(failure: Failure) {
    record(|state| {
        *state = State {
            failed: Some(failure),
            ..State::default()
        }
    });
}

pub(crate) fn note(note: Note, there: bool) {
    record(|state| {
        if there {
            state.notes.insert(note);
        } else {
            state.notes.remove(&note);
        }
    });
}

pub(crate) fn adb_port(port: u16) {
    record(|state| state.adb_port = Some(port));
}

/// The one button a problem offers. None of them deletes anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fix {
    ChooseImage,
    BuiltInKernel,
    LessMemory,
    FewerCpus,
    Start,
    WithoutGpu,
    Restart,
    /// Restart an Android that never came up, which cannot be asked to shut down.
    ForceRestart,
    FreeStorage,
    Report,
}

impl Fix {
    fn label(self) -> &'static str {
        match self {
            Self::ChooseImage => text::CHOOSE_IMAGE,
            Self::BuiltInKernel => text::BUILT_IN_KERNEL,
            Self::LessMemory => text::LESS_MEMORY,
            Self::FewerCpus => text::FEWER_CPUS,
            Self::Start => text::TRY_AGAIN,
            Self::WithoutGpu => text::WITHOUT_GPU,
            Self::Restart | Self::ForceRestart => text::RESTART,
            Self::FreeStorage => text::FREE_STORAGE,
            Self::Report => text::SAVE_REPORT,
        }
    }
}

/// One thing to tell the player.
#[derive(Debug, PartialEq, Eq)]
pub struct Problem {
    pub sentence: &'static str,
    pub fix: Option<Fix>,
    /// Offer "Save report" too: nothing here says what is really wrong.
    pub report: bool,
}

/// `failure` of an instance saved with `args`.
pub fn problem(failure: Failure, args: &[String], built_in_kernel: bool) -> Problem {
    let has = |option: &str| args.iter().any(|arg| arg == option);
    let (sentence, fix, report) = match failure {
        Failure::ImageMissing => (text::IMAGE_MISSING, Some(Fix::ChooseImage), false),
        Failure::KernelMissing | Failure::BadKernel => {
            let own = has(config::KERNEL_OPTION) && built_in_kernel;
            let sentence = if failure == Failure::KernelMissing {
                text::KERNEL_MISSING
            } else {
                text::BAD_KERNEL
            };
            (sentence, own.then_some(Fix::BuiltInKernel), !own)
        }
        Failure::BadMemory => (text::BAD_MEMORY, Some(Fix::LessMemory), false),
        Failure::TooManyCpus => (text::TOO_MANY_CPUS, Some(Fix::FewerCpus), false),
        Failure::DiskFull => (text::DISK_FULL, Some(Fix::Start), false),
        Failure::InUse => (text::IN_USE, Some(Fix::Start), false),
        Failure::Stopped => (text::STOPPED, Some(Fix::Start), true),
        Failure::Crashed if has(config::GPU_OPTION) => (text::CRASHED, Some(Fix::WithoutGpu), true),
        Failure::Crashed => (text::CRASHED, Some(Fix::Start), true),
        Failure::Unknown => (text::UNKNOWN, None, true),
    };
    Problem {
        sentence,
        fix,
        report,
    }
}

/// `note` of a running instance.
pub fn warning(note: Note) -> Problem {
    let (sentence, fix) = match note {
        // Without a GPU in the build, another start cannot help.
        Note::CpuDrawing => (text::CPU_DRAWING, gfx::AVAILABLE.then_some(Fix::Restart)),
        Note::SlowBoot => (text::SLOW_BOOT, Some(Fix::ForceRestart)),
        Note::NoNetwork => (text::NO_NETWORK, Some(Fix::Restart)),
        Note::StorageLow => (text::STORAGE_LOW, Some(Fix::FreeStorage)),
        Note::HostDiskLow => (text::HOST_DISK_LOW, None),
    };
    Problem {
        sentence,
        fix,
        report: false,
    }
}

/// `args` without `option` and its value.
fn without(args: &[String], option: &str, values: usize) -> Vec<String> {
    let mut kept = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == option {
            if values > 0 {
                rest.nth(values - 1);
            }
        } else {
            kept.push(arg.clone());
        }
    }
    kept
}

/// The saved options after `fix`, when it is one that changes them.
fn changed(fix: Fix, args: &[String]) -> Option<Vec<String>> {
    Some(match fix {
        Fix::BuiltInKernel => without(args, config::KERNEL_OPTION, 1),
        Fix::LessMemory => without(args, config::RAM_OPTION, 1),
        Fix::FewerCpus => without(args, config::VCPUS_OPTION, 1),
        Fix::WithoutGpu => without(args, config::GPU_OPTION, 0),
        _ => return None,
    })
}

/// Saves what `fix` changes in the options of the instance `name`.
pub fn apply(root: &Path, name: &str, fix: Fix) -> io::Result<()> {
    match changed(fix, &instance::args(root, name)?) {
        Some(args) => instance::set_args(root, name, &args),
        None => Ok(()),
    }
}

/// What the launcher knows of its instances' troubles.
#[derive(Default)]
pub struct Watch {
    /// Why each instance that failed did, and the end of its log as it was then.
    failed: HashMap<String, (Failure, String)>,
    /// What each instance's state file said last.
    seen: HashMap<String, State>,
    /// Instances to start once they are down, and when that was asked.
    restarting: HashMap<String, Instant>,
}

impl Watch {
    /// An instance this launcher started ended with `status`. Whether that was a failure.
    pub fn ended(&mut self, root: &Path, name: &str, status: std::process::ExitStatus) -> bool {
        let Some(failure) = Failure::from_exit(status) else {
            return false;
        };
        let log = tail(root, name);
        self.failed.insert(name.to_owned(), (failure, log));
        true
    }

    /// Reads the state of `name`. `ours`: this launcher holds its program, so `ended` tells.
    pub fn look(&mut self, root: &Path, name: &str, running: bool, ours: bool) {
        let Ok(path) = instance::state(root, name) else {
            return;
        };
        let state = State::read(&path);
        if running {
            self.failed.remove(name);
        } else if !ours && !self.failed.contains_key(name) {
            // Started elsewhere, or the launcher was closed meanwhile.
            let failure = state.failed.or(state.up.then_some(Failure::Stopped));
            if let Some(failure) = failure {
                self.failed
                    .insert(name.to_owned(), (failure, tail(root, name)));
            }
        }
        self.seen.insert(name.to_owned(), state);
    }

    /// `name` is being started: what was wrong before is old news.
    pub fn starting(&mut self, root: &Path, name: &str) {
        self.failed.remove(name);
        self.restarting.remove(name);
        if let Ok(path) = instance::state(root, name) {
            let _ = std::fs::remove_file(path);
        }
    }

    pub fn restart(&mut self, name: &str) {
        self.restarting.insert(name.to_owned(), Instant::now());
    }

    /// `name` is to stop and not come back by itself.
    pub fn stay_down(&mut self, name: &str) {
        self.restarting.remove(name);
    }

    /// Whether `name` waits to be started and is down now. A restart that took too long to go
    /// down is forgotten: hours later it would only surprise.
    pub fn due(&mut self, name: &str, down: bool) -> bool {
        self.restarting
            .retain(|_, asked| asked.elapsed() < config::RESTART_PATIENCE);
        down && self.restarting.remove(name).is_some()
    }

    /// The adb port `name` really listens on, when it is running and said.
    pub fn adb_port(&self, name: &str) -> Option<u16> {
        self.seen.get(name).and_then(|state| state.adb_port)
    }

    pub fn problems(&self, name: &str, running: bool, args: &[String]) -> Vec<Problem> {
        if running {
            self.seen
                .get(name)
                .map(|state| state.notes.iter().map(|&n| warning(n)).collect())
                .unwrap_or_default()
        } else {
            self.failed
                .get(name)
                .map(|&(failure, _)| {
                    let built_in = config::bundled_kernel().is_some();
                    vec![problem(failure, args, built_in)]
                })
                .unwrap_or_default()
        }
    }

    /// Writes the report of `name` into `into`.
    pub fn report(&self, root: &Path, name: &str, into: &Path) -> io::Result<PathBuf> {
        let (failure, log) = match self.failed.get(name) {
            Some((failure, log)) => (Some(*failure), log.clone()),
            None => (None, tail(root, name)),
        };
        let args = instance::args(root, name).unwrap_or_default();
        let state = self.seen.get(name).cloned().unwrap_or_default();
        let body = report_body(failure, &state, &args, &log);
        std::fs::create_dir_all(into)?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let path = into.join(format!(
            "{}{stamp}.{}",
            config::REPORT_PREFIX,
            config::REPORT_EXTENSION
        ));
        let home = config::user_home();
        let account = home
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        std::fs::write(&path, masked(&body, &home.to_string_lossy(), &account))?;
        Ok(path)
    }
}

/// The last lines of the instance's log that are this program's own. Everything else there
/// (Android's console, what apps print, typed text) is left out, not searched.
fn tail(root: &Path, name: &str) -> String {
    own_lines(&log_end(root, name))
}

/// The end of the instance's log, which Android's console can make very long.
pub fn log_end(root: &Path, name: &str) -> String {
    let read = || -> io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(instance::log(root, name)?)?;
        let from = file
            .metadata()?
            .len()
            .saturating_sub(config::REPORT_LOG_BYTES);
        file.seek(SeekFrom::Start(from))?;
        let mut end = Vec::new();
        file.read_to_end(&mut end)?;
        Ok(end)
    };
    String::from_utf8_lossy(&read().unwrap_or_default()).into_owned()
}

fn own_lines(log: &str) -> String {
    let mut kept: Vec<&str> = log
        .lines()
        .filter(|line| {
            (line.starts_with(config::LOG_PREFIX)
                && !config::REPORT_SKIPPED_LEVELS
                    .iter()
                    .any(|level| line.starts_with(level)))
                || (line.starts_with(config::PANIC_START) && line.contains(config::PANIC_MARK))
        })
        .collect();
    let from = kept.len().saturating_sub(config::REPORT_LOG_LINES);
    kept.drain(..from);
    kept.join("\n")
}

fn report_body(failure: Option<Failure>, state: &State, args: &[String], log: &str) -> String {
    let cpus = std::thread::available_parallelism().map_or(0, std::num::NonZero::get);
    let notes: Vec<&str> = state.notes.iter().map(|note| note.id()).collect();
    text::report(
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        cpus,
        &format!("{failure:?}"),
        &notes.join(", "),
        &args.join("\n"),
        log,
    )
}

/// `body` without what names the person: paths in a home folder, the account's name and anything
/// shaped like an email address.
fn masked(body: &str, home: &str, account: &str) -> String {
    let lines: Vec<String> = body
        .lines()
        .map(|line| {
            let mut line = line.to_owned();
            let markers = std::iter::once(home).chain(config::HOME_FOLDERS);
            for marker in markers.filter(|m| m.len() > 1) {
                while let Some(at) = line.find(marker) {
                    // A path may hold spaces: it is cut up to where a message goes on.
                    let rest = &line[at..];
                    let end = config::PATH_ENDS
                        .iter()
                        .filter_map(|stop| rest.find(stop))
                        .min()
                        .unwrap_or(rest.len());
                    line.replace_range(at..at + end, text::HIDDEN_PATH);
                }
            }
            if line.contains('@') {
                line = line
                    .split(' ')
                    .map(|word| {
                        let address = word
                            .split_once('@')
                            .is_some_and(|(who, host)| !who.is_empty() && host.contains('.'));
                        if address { text::HIDDEN_ACCOUNT } else { word }
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
            }
            if account.len() >= config::REPORT_SHORTEST_ACCOUNT {
                line = line.replace(account, text::HIDDEN_ACCOUNT);
            }
            line
        })
        .collect();
    lines.join("\n")
}

/// Each problem as its sentence and button; gives the button pressed.
pub fn show(ui: &mut Ui, problems: &[Problem]) -> Option<Fix> {
    let mut pressed = None;
    for problem in problems {
        style::well_card(ui, |ui| {
            ui.add(egui::Label::new(problem.sentence).wrap());
            if problem.fix.is_none() && !problem.report {
                return;
            }
            ui.horizontal_wrapped(|ui| {
                if let Some(fix) = problem.fix
                    && style::primary(ui, fix.label())
                {
                    pressed = Some(fix);
                }
                if problem.report && ui.button(Fix::Report.label()).clicked() {
                    pressed = Some(Fix::Report);
                }
            });
        });
        ui.add_space(crate::config::style::GAP);
    }
    pressed
}

#[cfg(test)]
mod tests;
