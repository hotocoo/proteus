//! The `proteus` virtual machine monitor: configuration, board wiring and the vCPU run loop.

use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

pub mod adb;
mod add;
mod android;
#[cfg(host_board)]
pub mod audio;
pub mod config;
pub mod console;
mod copy;
pub mod ctl;
pub mod fill;
pub mod frames;
#[cfg(test)]
mod fuzz;
#[cfg(host_board)]
pub mod gamepad;
#[cfg(host_board)]
mod gui;
#[cfg(target_os = "macos")]
mod host_ram;
#[cfg(host_board)]
mod image_download;
pub mod input;
pub mod install;
pub mod instance;
#[cfg(host_board)]
mod keyedit;
pub mod keymap;
#[cfg(host_board)]
mod launcher;
pub mod location;
mod logger;
#[cfg(host_board)]
pub mod machine;
pub mod modem;
pub mod orientation;
#[cfg(host_board)]
mod pacing;
#[cfg(host_board)]
mod painter;
mod pause;
#[cfg(host_board)]
mod picture;
pub mod profiles;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod record;
#[cfg(all(host_board, target_os = "macos"))]
mod refresh;
pub mod sensors;
pub mod session;
pub mod settings;
#[cfg(host_board)]
mod settings_ui;
mod setup;
pub mod shared;
#[cfg(host_board)]
mod style;
mod trouble;
#[cfg(host_board)]
mod update;
mod usage;
#[cfg(host_board)]
mod wheel;
#[cfg(host_board)]
pub mod window;

/// Exit status for a command line the program could not understand.
const EXIT_USAGE: u8 = 2;

#[derive(Debug)]
pub enum VmmError {
    /// The requested configuration cannot be built on this host or board.
    Config(&'static str),
    File {
        path: PathBuf,
        source: std::io::Error,
    },
    Hypervisor(hv::HvError),
    Board(arch::ArchError),
    Device(String),
    Thread(std::io::Error),
}

impl fmt::Display for VmmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(why) => f.write_str(why),
            Self::File { path, source } => f.write_str(&copy::file(path, source)),
            Self::Hypervisor(err) => f.write_str(&copy::hypervisor(err)),
            Self::Board(err) => f.write_str(&copy::board(err)),
            Self::Device(err) => f.write_str(&copy::device(err)),
            Self::Thread(err) => f.write_str(&copy::thread(err)),
        }
    }
}

impl std::error::Error for VmmError {}

impl From<hv::HvError> for VmmError {
    fn from(err: hv::HvError) -> Self {
        Self::Hypervisor(err)
    }
}

impl From<arch::ArchError> for VmmError {
    fn from(err: arch::ArchError) -> Self {
        Self::Board(err)
    }
}

impl From<devices::bus::BusError> for VmmError {
    fn from(err: devices::bus::BusError) -> Self {
        Self::Device(err.to_string())
    }
}

/// Runs the machine, with a window if the configuration asks for one, until it stops for good.
/// How the emulator ended, as far as the user asked for something next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Closed,
    /// Start the instance again, with the options it has saved now.
    Restart,
    /// Delete the instance's Android data, then start it again.
    FactoryReset,
}

/// Returns what the user asked for as the machine stopped.
#[cfg(host_board)]
/// Why the guest draws in software although the GPU was asked for; the window shows it.
/// Also set, with its own title, when only a lesser bundled Vulkan driver started.
static GPU_FALLBACK: std::sync::OnceLock<(&'static str, String)> = std::sync::OnceLock::new();

/// The window's title: it says so while the guest draws in software or on a lesser driver.
pub(crate) fn window_title() -> &'static str {
    GPU_FALLBACK
        .get()
        .map_or(copy::WINDOW_TITLE, |(title, _)| title)
}

fn run(config: &config::Config, started: Instant) -> Result<Exit, VmmError> {
    use window::{Notice, WindowLoop};

    let session = session::Session::new(config)?;
    // After the control socket is this emulator's, so the launcher never reads it half-started.
    if let Some(name) = &config.instance {
        trouble::begin(name);
        // A lesser driver is a fallback too, but the GPU still draws.
        if GPU_FALLBACK
            .get()
            .is_some_and(|(title, _)| *title == copy::WINDOW_TITLE_SOFTWARE)
        {
            trouble::note(trouble::Note::CpuDrawing, true);
        }
    }
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let setting_up = match &config.android {
        Some(android) => Some(
            setup::spawn(
                std::sync::Arc::clone(&session.controller),
                std::sync::Arc::clone(&done),
                setup::Options {
                    keep_log_stream: config.logcat.is_some(),
                    reset_shape: !config.window,
                    data: android.data.clone(),
                    wanted_data: android.userdata_bytes,
                    microphone: config.microphone && config.sound,
                    // A blocklist can stop Android's own test of the internet, so none is made.
                    check_network: config
                        .net
                        .as_ref()
                        .is_some_and(|net| net.blocklists.is_empty()),
                },
            )
            .map_err(VmmError::Thread)?,
        ),
        None => None,
    };
    let Some(display) = config.display.filter(|_| config.window) else {
        if config.keymap.is_some() || config.keymap_dir.is_some() {
            return Err(VmmError::Config(copy::KEYMAP_NEEDS_WINDOW));
        }
        let watching = watch_orientation(&session, &done, |_| {})?;
        let ran = boot_loop(config, &session, started);
        // Said while the control socket still answers, so the launcher never reads a dead one.
        if ran.is_ok() {
            trouble::end();
        }
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        for watching in [watching, setting_up].into_iter().flatten() {
            let _ = watching.join();
        }
        return ran.map(|()| Exit::Closed);
    };
    let window = WindowLoop::new()?;
    let notify = window.notifier();
    if let Some((_, why)) = GPU_FALLBACK.get() {
        notify(Notice::Status(why.clone()));
    }
    if let Some(screen) = &session.controller.screen {
        let notify = notify.clone();
        screen.watch(frames::Watcher::Window, true);
        screen.on_frame(move || {
            usage::log_frame('g');
            notify(Notice::Frame);
        });
    }
    // The window system wants this thread, the program's first, so the machine gets another.
    std::thread::scope(|scope| {
        let machine = std::thread::Builder::new()
            .name(copy::MACHINE_THREAD.into())
            .spawn_scoped(scope, || {
                let ran = boot_loop(config, &session, started);
                notify(Notice::Stopped);
                ran
            })
            .map_err(VmmError::Thread)?;
        let rotated = notify.clone();
        let turning = watch_orientation(&session, &done, move |turns| {
            rotated(Notice::Rotated(turns));
        })?;
        if let Some(dir) = &config.keymap_dir
            && let Some((_, presets)) = config::bundled(config::BUNDLED_KEYMAPS_DIR)
        {
            match profiles::seed(dir, &presets) {
                Ok(0) => {}
                Ok(copied) => eprintln!("{}", copy::keymap_presets_added(copied, dir)),
                Err(why) => eprintln!("{}", copy::keymap_presets_failed(&why)),
            }
        }
        // Always watched: a key map loaded from the Keys panel must also stand aside for typing.
        let (foreground, typed) = (notify.clone(), notify.clone());
        let watching = Some(
            profiles::watch(
                std::sync::Arc::clone(&session.controller.adb_port),
                std::sync::Arc::clone(&done),
                move |package| foreground(Notice::Foreground(package)),
                move |typing| typed(Notice::Typing(typing)),
            )
            .map_err(VmmError::Thread)?,
        );
        let controller = std::sync::Arc::clone(&session.controller);
        let shown = window.run(
            controller,
            display,
            config.keymap.clone(),
            config.keymap_dir.clone(),
            config.instance.clone(),
            config::screen_shape(config.screen_shape).flatten(),
        );
        // However the window ended, the machine does not outlive it.
        session.controller.power.off();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        for watching in [watching, turning, setting_up].into_iter().flatten() {
            let _ = watching.join();
        }
        let ran = machine.join();
        if matches!(ran, Ok(Ok(()))) && shown.is_ok() {
            trouble::end();
        }
        ran.unwrap_or(Err(VmmError::Config(copy::VCPU_PANICKED)))
            .and(shown)
    })
}

/// Starts the instance `name` again in place of this program, with the options it has saved now.
#[cfg(host_board)]
fn restart_instance(name: &str) -> VmmError {
    let program = match crate::config::program() {
        Ok(program) => program,
        Err(err) => return VmmError::Thread(err),
    };
    let mut command = std::process::Command::new(program);
    no_console_window(&mut command);
    command.args([config::INSTANCE_SUBCOMMAND, config::INSTANCE_START, name]);
    // Only comes back if the program could not be started.
    #[cfg(unix)]
    let err = std::os::unix::process::CommandExt::exec(&mut command);
    // Windows cannot replace a running program: start the new one and leave.
    #[cfg(windows)]
    let err = match command.spawn() {
        Ok(_) => std::process::exit(0),
        Err(err) => err,
    };
    VmmError::Thread(err)
}

/// Keeps the screen's way up in step with Android's, when there is a screen, until `done` is set.
#[cfg(host_board)]
fn watch_orientation(
    session: &session::Session,
    done: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    changed: impl Fn(u8) + Send + 'static,
) -> Result<Option<std::thread::JoinHandle<()>>, VmmError> {
    let Some(screen) = session.controller.screen.clone() else {
        return Ok(None);
    };
    let watch = orientation::watch(
        std::sync::Arc::clone(&session.controller.adb_port),
        std::sync::Arc::clone(done),
        move |turns| {
            screen.set_turns(turns);
            changed(turns);
        },
    );
    watch.map(Some).map_err(VmmError::Thread)
}

/// Boots the machine, and boots it again each time the guest asks to restart.
#[cfg(host_board)]
fn boot_loop(
    config: &config::Config,
    session: &session::Session,
    started: Instant,
) -> Result<(), VmmError> {
    use config::{MAX_QUICK_RESETS, QUICK_RESET_WINDOW};
    use machine::Stop;

    let input = config
        .serial
        .then(|| console::ConsoleInput::from_reader(std::io::stdin()))
        .transpose();
    let input = input.map_err(VmmError::Thread)?;
    let mut quick_resets = 0;
    let mut boot_started = started;
    loop {
        let outcome = machine::run_in(
            session,
            config,
            console::Console::stdout(input.clone()),
            boot_started,
            std::sync::Arc::new(net::HostResolver),
        )?;
        if boot_started == started && config.boot_marker.is_some() {
            match outcome.boot_marker_after {
                Some(elapsed) => eprintln!("{}", copy::boot_time(elapsed)),
                None => eprintln!("{}", copy::BOOT_MARKER_NOT_SEEN),
            }
        }
        if outcome.stop == Stop::PowerOff {
            return Ok(());
        }
        // A reset is a reboot request, unless the guest never got anywhere: then rebooting only loops.
        quick_resets = if boot_started.elapsed() < QUICK_RESET_WINDOW {
            quick_resets + 1
        } else {
            0
        };
        if quick_resets >= MAX_QUICK_RESETS {
            return Err(VmmError::Config(copy::RESET_LOOP));
        }
        eprintln!("{}", copy::REBOOTING);
        boot_started = Instant::now();
    }
}

#[cfg(not(host_board))]
fn run(_config: &config::Config, _started: Instant) -> Result<Exit, VmmError> {
    Err(VmmError::Config(copy::HOST_UNSUPPORTED))
}

/// `proteus --gpu-check`: starts and stops the GPU renderer once. Exits with success if it worked.
fn gpu_check() -> ExitCode {
    // gfxstream can wait forever on a renderer that failed to start; a check whose parent is gone
    // (quit mid-check) would then linger for good, so it ends itself once its time is up.
    std::thread::spawn(|| {
        std::thread::sleep(config::GPU_CHECK_TIMEOUT);
        // SAFETY: `_exit` ends the process without running exit handlers, which could block on
        // the stuck renderer.
        unsafe { libc::_exit(1) }
    });
    #[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
    if only_software_vulkan() {
        eprintln!("{}", copy::GPU_ONLY_SOFTWARE);
        return ExitCode::FAILURE;
    }
    #[cfg(feature = "gpu")]
    return match gfx::check() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    };
    #[cfg(not(feature = "gpu"))]
    ExitCode::FAILURE
}

/// Whether every Vulkan driver here draws on the CPU (Mesa's llvmpipe, SwiftShader). gfxstream runs
/// them only in a mode of their own, and the guest's own software drawing does as well. A driver
/// the user picked is taken as it is.
#[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
fn only_software_vulkan() -> bool {
    if vulkan_driver_chosen() {
        return false;
    }
    let mut wanted = wgpu::InstanceDescriptor::new_without_display_handle();
    wanted.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(wanted);
    let found = painter::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
    !found.is_empty()
        && found
            .iter()
            .all(|adapter| adapter.get_info().device_type == wgpu::DeviceType::Cpu)
}

fn vulkan_driver_chosen() -> bool {
    config::VULKAN_DRIVER_VARIABLES
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}

/// Starts the GPU renderer's check with the Vulkan driver the user chose, or else with each one a
/// release carries beside the program, best first. The driver that passes stays set, so the
/// renderer uses the same one.
fn start_gpu() -> Result<(), String> {
    if std::env::var_os(config::SHADER_CACHE_DIR_VARIABLE).is_none() {
        let home = std::env::var_os(config::PROTEUS_HOME_VARIABLE).map(std::path::PathBuf::from);
        if let Some(home) = home.or_else(config::home_default) {
            // SAFETY: called from `main` before any thread is started.
            unsafe {
                std::env::set_var(
                    config::SHADER_CACHE_DIR_VARIABLE,
                    home.join(config::SHADER_CACHE_DIR),
                );
            }
        }
    }
    let chosen = vulkan_driver_chosen();
    let bundled: Vec<(&str, std::path::PathBuf)> = config::BUNDLED_VULKAN_DRIVERS
        .iter()
        .filter_map(|(driver, icd)| config::bundled(icd).map(|(dir, _)| (*driver, dir)))
        .collect();
    if chosen || bundled.is_empty() {
        return gpu_works();
    }
    // The first bundled driver that starts is used; each is tried in its own child process.
    let mut why = String::new();
    for (rank, (driver, dir)) in bundled.into_iter().enumerate() {
        // SAFETY: called from `main` before any thread is started.
        unsafe {
            std::env::set_var(config::VULKAN_ICD_VARIABLE, driver);
            std::env::set_var(config::VULKAN_LAUNCHER_DIR_VARIABLE, dir);
        }
        for _ in 0..config::GPU_CHECK_ATTEMPTS {
            match gpu_works() {
                Ok(()) => {
                    // A lesser driver can lack what games need (MoltenVK: no OpenGL ES 3.1), so
                    // running on one is said out loud, never left to look like a game's fault.
                    if rank > 0 {
                        eprintln!("{}", copy::gpu_driver_fallback_log(driver, &why));
                        let _ = GPU_FALLBACK.set((
                            copy::WINDOW_TITLE_FALLBACK_DRIVER,
                            copy::gpu_driver_fallback(driver, &why),
                        ));
                    }
                    return Ok(());
                }
                Err(failed) => why = failed,
            }
        }
    }
    // SAFETY: as above.
    unsafe {
        std::env::remove_var(config::VULKAN_ICD_VARIABLE);
        std::env::remove_var(config::VULKAN_LAUNCHER_DIR_VARIABLE);
    }
    Err(why)
}

/// Whether the GPU renderer starts on this machine. It is tried in a child process with a time
/// limit, because a renderer with no working Vulkan driver never comes back.
fn gpu_works() -> Result<(), String> {
    if !gfx::AVAILABLE {
        return Err(copy::GPU_NOT_BUILT.to_owned());
    }
    let program = crate::config::program().map_err(|err| err.to_string())?;
    // The check's own words are kept in a file, so a failure says why and not just its status.
    // Named for this process: two instances starting together do not read each other's.
    let log =
        std::env::temp_dir().join(format!("{}.{}", config::GPU_CHECK_LOG, std::process::id()));
    let stderr = std::fs::File::create(&log)
        .map(std::process::Stdio::from)
        .unwrap_or_else(|_| std::process::Stdio::null());
    let mut child = no_console_window(&mut std::process::Command::new(program))
        .arg(config::GPU_CHECK_ARG)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .spawn()
        .map_err(|err| err.to_string())?;
    let deadline = Instant::now() + config::GPU_CHECK_TIMEOUT;
    let failed = loop {
        match child.try_wait().map_err(|err| err.to_string())? {
            Some(status) if status.success() => {
                let _ = std::fs::remove_file(&log);
                return Ok(());
            }
            Some(status) => break status.to_string(),
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break copy::GPU_CHECK_HUNG.to_owned();
            }
            None => std::thread::sleep(config::GPU_CHECK_POLL),
        }
    };
    let said = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    Err(
        match said.lines().rev().find(|line| !line.trim().is_empty()) {
            Some(last) => copy::gpu_check_failed(&failed, last.trim()),
            None => failed,
        },
    )
}

/// Carries out `proteus instance ...`. Starting one gives back its configuration, to run.
fn instance_main(command: config::InstanceCommand) -> Result<Option<config::Config>, String> {
    use config::InstanceCommand;

    let root = instance::root().map_err(|err| err.to_string())?;
    let failed = |err: std::io::Error| err.to_string();
    match command {
        InstanceCommand::Create { name, args } => {
            // Checked now, so that a mistake shows here and not when it is started.
            let mut check: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
            check.extend(["--data-dir".into(), "x".into()]);
            config::parse(check).map_err(|err| err.to_string())?;
            let cwd = std::env::current_dir().map_err(failed)?;
            instance::create(&root, &name, &args, &cwd).map_err(failed)?;
        }
        InstanceCommand::Start { name, extra } => {
            let args = instance::start_args(&root, &name, &extra).map_err(failed)?;
            return match config::parse(args) {
                Ok(config::Parsed::Run(mut config)) => {
                    config.instance = Some(name);
                    Ok(Some(*config))
                }
                Ok(_) => Err(copy::INSTANCE_USAGE.to_owned()),
                Err(err) => Err(err.to_string()),
            };
        }
        InstanceCommand::List => {
            for (name, running) in instance::list(&root).map_err(failed)? {
                let mark = if running {
                    copy::INSTANCE_RUNNING_MARK
                } else {
                    ""
                };
                println!("{name}\t{mark}");
            }
        }
        InstanceCommand::Clone { from, to } => {
            instance::clone(&root, &from, &to).map_err(failed)?;
            println!("{}", copy::instance_cloned(&from, &to));
            println!("{}", copy::INSTANCE_SAME_DEVICE);
        }
        InstanceCommand::Save { name } => {
            if let Some(bytes) = instance::point_cost(&root, &name) {
                eprintln!("{}", copy::point_copies(bytes));
            }
            let number = instance::save_point(&root, &name).map_err(failed)?;
            println!("{}", copy::point_saved(number));
        }
        InstanceCommand::Points { name } => {
            for point in instance::points(&root, &name).map_err(failed)? {
                let age = point.taken.elapsed().unwrap_or_default().as_secs();
                let mark = if point.before_back {
                    copy::POINT_BEFORE_BACK_MARK
                } else {
                    ""
                };
                println!(
                    "{}\t{}\t{}\t{mark}",
                    point.number,
                    copy::age(age),
                    copy::point_size(point.bytes)
                );
            }
        }
        InstanceCommand::Back { name, point } => {
            instance::go_back(&root, &name, point).map_err(failed)?;
            println!("{}", copy::point_gone_back(&name));
            println!("{}", copy::POINT_SERVERS);
        }
        InstanceCommand::Drop {
            name,
            point,
            confirmed,
        } => {
            if !confirmed {
                eprint!("{}", copy::point_confirm_delete(point));
                let mut reply = String::new();
                std::io::stdin().read_line(&mut reply).map_err(failed)?;
                if !instance::says_yes(&reply) {
                    eprintln!("{}", copy::INSTANCE_KEPT);
                    return Ok(None);
                }
            }
            instance::drop_point(&root, &name, point).map_err(failed)?;
        }
        InstanceCommand::Remove { name, confirmed } => {
            let mut answer = std::io::stdin().lock();
            let removed =
                instance::remove(&root, &name, confirmed, &mut std::io::stderr(), &mut answer);
            if !removed.map_err(failed)? {
                eprintln!("{}", copy::INSTANCE_KEPT);
            }
        }
    }
    Ok(None)
}

/// Takes the lock on `file`, asking again for a moment: a program this one is just starting holds
/// a copy of every open lock until it runs its own code, and that must not look like someone else.
pub(crate) fn try_lock(file: &std::fs::File) -> Result<(), std::fs::TryLockError> {
    for _ in 1..config::LOCK_TRIES {
        match file.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(config::LOCK_RETRY),
            taken => return taken,
        }
    }
    file.try_lock()
}

/// Keeps a program this one starts from opening a console window of its own when this one has
/// none (started from the launcher or a shortcut); from a terminal, it shares that terminal.
pub(crate) fn no_console_window(command: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    // SAFETY: takes no arguments and only reads this process's console state.
    if unsafe { windows_sys::Win32::System::Console::GetConsoleWindow() }.is_null() {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(command, CREATE_NO_WINDOW);
    }
    command
}

/// The coin logo as a window icon. (On a Mac the icon is the app's: `assets/Proteus.icns`.)
#[cfg(host_board)]
pub(crate) fn app_icon() -> Option<winit::window::Icon> {
    let (side, rgba) = style::LOGO_SMALL;
    winit::window::Icon::from_rgba(rgba.to_vec(), side, side).ok()
}

/// Entry point of the `proteus` binary.
pub fn cli_main() -> ExitCode {
    let started = Instant::now();
    // Asked while the program is where it was started from.
    let _ = config::program();
    #[cfg(host_board)]
    update::remove_leftovers();
    let config = match config::parse(std::env::args_os().skip(1)) {
        Ok(config::Parsed::Help) => {
            println!("{}", copy::HELP);
            return ExitCode::SUCCESS;
        }
        Ok(config::Parsed::Ctl { socket, command }) => {
            let socket = instance::resolve(&socket);
            let command = std::env::current_dir()
                .map(|dir| ctl::with_absolute_paths(&command, &dir))
                .unwrap_or(command);
            return match ctl::request(&socket, &command, &mut std::io::stdout()) {
                Ok(reply) if reply == copy::CTL_OK => ExitCode::SUCCESS,
                Ok(reply) => {
                    eprintln!("{}", copy::fatal(&reply));
                    ExitCode::FAILURE
                }
                Err(err) => {
                    eprintln!("{}", copy::fatal(&copy::file(&socket, &err)));
                    ExitCode::FAILURE
                }
            };
        }
        Ok(config::Parsed::GpuCheck) => return gpu_check(),
        #[cfg(host_board)]
        Ok(config::Parsed::Update) => {
            return match update::update() {
                Ok(update::Outcome::UpToDate(tag)) => {
                    println!("{}", copy::up_to_date(&tag));
                    ExitCode::SUCCESS
                }
                Ok(update::Outcome::Updated(tag)) => {
                    println!("{}", copy::updated(&tag));
                    ExitCode::SUCCESS
                }
                Err(why) => {
                    eprintln!("{}", copy::fatal(&why));
                    ExitCode::FAILURE
                }
            };
        }
        #[cfg(not(host_board))]
        Ok(config::Parsed::Update) => {
            eprintln!("{}", copy::fatal(&copy::UPDATE_UNSUPPORTED));
            return ExitCode::FAILURE;
        }
        #[cfg(host_board)]
        Ok(config::Parsed::Launcher) => {
            // Opened by a double click or shortcut, Windows gave this console program a console
            // window of its own, which would sit there empty: close it. A terminal's stays.
            #[cfg(windows)]
            // SAFETY: plain calls on this process's console; a too-small buffer only gets a count.
            unsafe {
                use windows_sys::Win32::System::Console::{
                    FreeConsole, GetConsoleProcessList, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
                    STD_OUTPUT_HANDLE, SetStdHandle,
                };
                let mut processes = [0u32; 2];
                if GetConsoleProcessList(processes.as_mut_ptr(), 2) == 1 {
                    FreeConsole();
                    // The old console handles are now dead; a child that inherited them would
                    // fail to start ("The handle is invalid" / "The request is not supported").
                    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                        SetStdHandle(which, std::ptr::null_mut());
                    }
                }
            }
            return match launcher::run() {
                Ok(()) => ExitCode::SUCCESS,
                Err(why) => {
                    eprintln!("{}", copy::fatal(&why));
                    // The console closed above, so nobody would see that.
                    #[cfg(windows)]
                    rfd::MessageDialog::new()
                        .set_level(rfd::MessageLevel::Error)
                        .set_title(copy::WINDOW_TITLE)
                        .set_description(copy::launcher_failed(&why))
                        .show();
                    ExitCode::FAILURE
                }
            };
        }
        #[cfg(not(host_board))]
        Ok(config::Parsed::Launcher) => {
            eprintln!(
                "{}\n{}",
                copy::fatal(&copy::MISSING_KERNEL),
                copy::USAGE_HINT
            );
            return ExitCode::from(EXIT_USAGE);
        }
        Ok(config::Parsed::Run(config)) => *config,
        Ok(config::Parsed::Instance(command)) => match instance_main(command) {
            Ok(None) => return ExitCode::SUCCESS,
            Ok(Some(config)) => config,
            Err(err) => {
                eprintln!("{}", copy::fatal(&err));
                return ExitCode::FAILURE;
            }
        },
        Err(err) => {
            eprintln!("{}\n{}", copy::fatal(&err), copy::USAGE_HINT);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    logger::init(config.log_level);
    let mut config = config;
    if config.gpu {
        let on = if config.wait_for_shaders { "0" } else { "1" };
        for variable in [
            config::ASYNC_PIPELINES_VARIABLE,
            config::GFXSTREAM_ASYNC_PIPELINES_VARIABLE,
        ] {
            if std::env::var_os(variable).is_none() {
                // SAFETY: called from `main` before any thread is started.
                unsafe { std::env::set_var(variable, on) };
            }
        }
        match start_gpu() {
            Ok(()) => eprintln!("{}", copy::GPU_ACCELERATED),
            Err(why) => {
                eprintln!("{}", copy::gpu_unavailable(&why));
                let _ = GPU_FALLBACK.set((
                    copy::WINDOW_TITLE_SOFTWARE,
                    copy::gpu_unavailable_short(&why),
                ));
                config.gpu = false;
            }
        }
    }
    let code = match run(&config, started) {
        #[cfg(host_board)]
        Ok(exit @ (Exit::Restart | Exit::FactoryReset)) if let Some(name) = &config.instance => {
            // The machine is gone; Windows neither moves a folder with an open file in it nor lets
            // the next program lock what this one still has.
            if let Some(android) = &config.android {
                android::unlock_data(&android.data);
            }
            if exit == Exit::FactoryReset {
                let wiped = instance::root().and_then(|root| instance::wipe_data(&root, name));
                if let Err(err) = wiped {
                    eprintln!("{}", copy::fatal(&err));
                    return ExitCode::FAILURE;
                }
            }
            eprintln!("{}", copy::fatal(&restart_instance(name)));
            ExitCode::FAILURE
        }
        Ok(_) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{}", copy::fatal(&err));
            let failure = trouble::Failure::of(&err, &config);
            trouble::failed(failure);
            ExitCode::from(failure.exit_code())
        }
    };
    #[cfg(all(unix, feature = "gpu"))]
    if devices::virtio::gpu::RENDERER_LEFT_BEHIND.load(std::sync::atomic::Ordering::SeqCst) {
        // The GPU libraries' exit handlers would wait on the stuck renderer for good.
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let failed = code != ExitCode::SUCCESS;
        // SAFETY: ends the process at once; the machine and its disks are already closed.
        unsafe { libc::_exit(i32::from(failed)) }
    }
    code
}
