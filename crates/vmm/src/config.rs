//! Run configuration: defaults and the command line that overrides them.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lexopt::prelude::*;
use log::LevelFilter;

use crate::copy;

const MIB: u64 = 1 << 20;

pub const DEFAULT_RAM_MIB: u64 = 4096;
pub const DEFAULT_VCPUS: u32 = 4;
/// Size of the guest's display, in pixels.
/// A phone held upright: the shape Google's phone image is made for. Landscape apps turn it.
pub const DEFAULT_DISPLAY: (u32, u32) = (720, 1280);
/// `--refresh-hz native`: the guest's display runs as fast as this computer's screen.
pub const NATIVE_REFRESH: u32 = 0;
pub const NATIVE_REFRESH_WORD: &str = "native";
/// Frames per second the guest's display runs at unless told otherwise: the screen's own.
pub const DEFAULT_REFRESH_HZ: u32 = NATIVE_REFRESH;
/// The rate `native` means when the screen's cannot be read.
pub const FALLBACK_REFRESH_HZ: u32 = 60;
/// Games cap at 30 or 60 frames a second, and Android gives an app only whole fractions of the
/// display's one mode (its composer here uses no other), so `native` is the screen's fastest
/// multiple of this: a 144 Hz screen gets 120, where a 60 fps game runs at 60 rather than 48.
pub const GAME_FRAME_RATE: u32 = 60;

/// The display rate `native` stands for on a screen that shows `screen_hz` frames a second.
pub fn native_refresh(screen_hz: u32) -> u32 {
    (screen_hz - screen_hz % GAME_FRAME_RATE).max(GAME_FRAME_RATE)
}

/// How many frames per second this computer's main screen shows at most, if it can be read.
pub fn host_refresh_hz() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send};
        // SAFETY: `+[NSScreen mainScreen]` returns an autoreleased screen or nil, and
        // `maximumFramesPerSecond` (macOS 12+) is a plain NSInteger property of it.
        let hz: isize = unsafe {
            let screen: *mut AnyObject = msg_send![class!(NSScreen), mainScreen];
            if screen.is_null() {
                return None;
            }
            msg_send![screen, maximumFramesPerSecond]
        };
        u32::try_from(hz).ok().filter(|hz| *hz > 0)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}
/// Refresh rates the settings offer: phone panels' usual ones.
pub const REFRESH_CHOICES: [u32; 4] = [60, 90, 120, 144];
/// Screen shapes the window keeps when it is resized, as long side to short side; `free` lets the
/// window take any shape and Android follow it.
pub const SCREEN_SHAPES: [(&str, Option<f32>); 6] = [
    (SCREEN_SHAPE_FREE, None),
    ("16:9", Some(16.0 / 9.0)),
    ("18:9", Some(18.0 / 9.0)),
    ("19:9", Some(19.0 / 9.0)),
    ("19.5:9", Some(19.5 / 9.0)),
    ("20:9", Some(20.0 / 9.0)),
];
pub const SCREEN_SHAPE_FREE: &str = "free";
/// The long-to-short ratio a `--screen-shape` name stands for: `Some(None)` for free.
pub fn screen_shape(name: &str) -> Option<Option<f32>> {
    SCREEN_SHAPES
        .iter()
        .find(|(label, _)| *label == name)
        .map(|(_, ratio)| *ratio)
}
/// Shares of the screen's size a game can be drawn at, then scaled up by Android (game mode).
/// Only the values Android's `cmd game set --downscale` accepts; 1.0 turns it off.
pub const RENDER_SCALES: [f32; 4] = [1.0, 0.85, 0.7, 0.5];
/// Size the guest's data partition is created with.
pub const DEFAULT_USERDATA_GIB: u64 = 8;

/// Phones `--phone` makes Android report itself as: name, then the properties set at boot. Games
/// choose their settings from the phone they find, and offer their fastest frame rates only on
/// phones they know. Honor of Kings looks up "<maker> <model>", then the chip, then the GPU, and
/// falls back to the amount of RAM: the image's own phone got its 8 GB tier and stopped at 90 fps.
/// The Galaxy S26 Ultra is in its top tier, 120 fps with the best graphics. Only what apps read to tell the phone apart changes: model, maker and chip.
/// The hardware Android's own services look up (`ro.hardware`, `ro.board.platform`) stays the
/// image's, and so does the brand: the build fingerprint is made from it, and a new fingerprint
/// counts as a system update (every app re-optimised, Google re-registering the device).
pub const PHONES: &[(&str, &[(&str, &str)])] = &[(
    "galaxy-s26-ultra",
    &[
        ("ro.product.model", "SM-S948B"),
        ("ro.product.manufacturer", "samsung"),
        ("ro.soc.manufacturer", "Qualcomm"),
        ("ro.soc.model", "SM8850"),
    ],
)];

/// The properties of the `PHONES` entry called `name`.
pub fn phone(name: &str) -> Option<&'static [(&'static str, &'static str)]> {
    PHONES
        .iter()
        .find(|(phone, _)| *phone == name)
        .map(|(_, props)| *props)
}
/// Android shows a phone's storage as the data and system partitions together, rounded up to a
/// power of two in decimal gigabytes, and counts the rounding as used. The data partition is made
/// this much under the size asked for, so the system partition fits and Android shows that size.
const STORAGE_SYSTEM_ALLOWANCE: u64 = 1_500_000_000;
/// With a writable system, Android's `remount` keeps the system overlay in a file on the data
/// partition, as big as the system partitions' disk (Cuttlefish's `super`, 8 GiB) when data has
/// room and 85% of the free space when not, and the system partition Android counts is that
/// overlay. Allowed for as well, so the size Android shows stays the one asked for.
const WRITABLE_SYSTEM_ALLOWANCE: u64 = 8 << 30;
/// The overlay's share of a data partition too small to give it all of `WRITABLE_SYSTEM_ALLOWANCE`.
const WRITABLE_SYSTEM_SHARE_DIVISOR: u64 = 4;
const DECIMAL_GB: u64 = 1_000_000_000;

/// The storage size, in GB, a data partition of `bytes` was made for (`userdata_bytes` turned
/// back): the size whose partition is nearest.
pub fn storage_gb(bytes: u64, writable_system: bool) -> u64 {
    // A partition is under its size by at most the allowances, so the answer is no bigger.
    let most = (bytes + STORAGE_SYSTEM_ALLOWANCE + WRITABLE_SYSTEM_ALLOWANCE) / DECIMAL_GB + 1;
    (1..=most.min(STORAGE_GB_SEARCH_LIMIT))
        .filter_map(|gb| Some((gb, userdata_bytes(gb, writable_system)?)))
        .min_by_key(|(_, made)| made.abs_diff(bytes))
        .map_or(0, |(gb, _)| gb)
}

/// The largest storage size, in GB, whose data partition fits in `bytes` of the host's disk;
/// `None` if not even the smallest does.
pub fn storage_gb_within(bytes: u64, writable_system: bool) -> Option<u64> {
    (*USERDATA_GIB_RANGE.start()..=STORAGE_GB_SEARCH_LIMIT)
        .take_while(|gb| userdata_bytes(*gb, writable_system).is_some_and(|made| made <= bytes))
        .last()
}
/// The largest storage size the conversions above look at, in GB: beyond any host disk.
const STORAGE_GB_SEARCH_LIMIT: u64 = 1 << 16;

/// The data partition's size, in bytes, for a phone that shows `gb` GB of storage. `None` if too
/// small to hold the system allowance, or too large to count.
pub fn userdata_bytes(gb: u64, writable_system: bool) -> Option<u64> {
    let total = gb.checked_mul(DECIMAL_GB)?;
    let overlay = if writable_system {
        WRITABLE_SYSTEM_ALLOWANCE.min(total / WRITABLE_SYSTEM_SHARE_DIVISOR)
    } else {
        0
    };
    total
        .checked_sub(STORAGE_SYSTEM_ALLOWANCE + overlay)
        .filter(|bytes| *bytes > 0)
}
/// Where an Android instance keeps what the guest writes, inside the images directory, unless told otherwise.
pub const DEFAULT_DATA_DIR: &str = "proteus-data";
pub const DEFAULT_LOG_LEVEL: LevelFilter = LevelFilter::Warn;
/// What Android's first-stage init prints when it starts; the end point of the cold-boot measurement.
pub const DEFAULT_BOOT_MARKER: &str = "init first stage started";

/// Kernel arguments the VMM adds itself.
/// `8250.nr_uarts=1` matters on GKI, which is built with no 8250 ports unless the command line asks.
pub const SERIAL_CONSOLE_ARG: &str = "8250.nr_uarts=1 console=ttyS0";
pub const BOOTCONFIG_ARG: &str = "bootconfig";

/// Entropy handed to the guest kernel through the device tree, in bytes.
pub const RNG_SEED_LEN: usize = 64;
/// How long the serial input pump waits when the guest has not drained its receive FIFO.
pub const SERIAL_INPUT_RETRY: Duration = Duration::from_millis(1);
/// The frame dump file is rewritten at most this often.
pub const FRAME_DUMP_INTERVAL: Duration = Duration::from_secs(1);
/// Buffers frames are read into where the GPU samples them: the newest frame and the one before
/// it (a reader may hold either), one the GPU may still be drawing, and one to read the next into.
pub const SHARED_FRAME_SLOTS: usize = 4;
/// Hardware addresses of the network cards that have no cable (see the board's spare slots).
/// Locally administered, and different from the real card's.
pub const SPARE_NIC_MACS: [[u8; 6]; 2] = [
    [0x52, 0x54, 0x00, 0x12, 0x34, 0x60],
    [0x52, 0x54, 0x00, 0x12, 0x34, 0x61],
];
/// While the machine is stopping, how often vCPUs that are still running are told again.
pub const STOP_KICK_INTERVAL: Duration = Duration::from_millis(5);
/// How long `pause` waits for every vCPU to leave the guest before it gives up.
pub const PAUSE_TIMEOUT: Duration = Duration::from_secs(3);
/// How long `pause` waits for Android to say that it has started.
pub const PAUSE_BOOTED_ASK: Duration = Duration::from_secs(5);
/// How long setting Android's clock after a pause may take.
pub const CLOCK_SET_WAIT: Duration = Duration::from_secs(15);
/// How often an x86_64 guest's vCPUs are interrupted to see whether it has halted the machine,
/// which is all it can do to switch itself off.
#[cfg(target_arch = "x86_64")]
pub const HALT_CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// How long a new machine waits for the one before it to be gone: after a guest reboot, a thread
/// that briefly held the old machine can still be letting go of it. Looked at every poll.
pub const VM_FREE_WAIT: Duration = Duration::from_secs(2);
pub const VM_FREE_POLL: Duration = Duration::from_millis(10);
/// How long `tap` keeps the finger down, and a key press keeps the key down.
pub const TAP_HOLD: Duration = Duration::from_millis(50);
/// A swipe moves the finger once per this interval.
pub const SWIPE_STEP: Duration = Duration::from_millis(10);
/// How long a swipe takes when the command does not say.
pub const DEFAULT_SWIPE: Duration = Duration::from_millis(300);
/// Longest swipe a command may ask for: a swipe holds every other touch command back until it ends.
pub const SWIPE_MAX: Duration = Duration::from_secs(60);
/// Frames of sound waiting between the guest and the host's output. This much, plus the host's own
/// buffer, is how late the guest's sound is heard.
pub const AUDIO_RING_FRAMES: usize = 2400;
/// The least a ring holds when sound starts, or starts again after the ring ran dry: silence makes
/// up the rest. An empty ring would take half of what the guest has ready at once, and leave it
/// too little to stay ahead.
pub const AUDIO_RING_LOW: usize = AUDIO_RING_FRAMES / 2;
/// How often a full ring is looked at again for room.
pub const AUDIO_RING_POLL: Duration = Duration::from_millis(1);
/// How much longer than the sound itself a full ring is waited on before the sound is dropped.
pub const AUDIO_STALL_MARGIN: Duration = Duration::from_millis(100);
/// How long after the host's sound output would not open it is tried again, while the guest plays.
pub const AUDIO_REOPEN_INTERVAL: Duration = Duration::from_secs(3);
/// Microphone sound kept for a guest that is behind; older sound is skipped. More than the host
/// hands over at a time, so that nothing is skipped while the guest keeps up.
pub const MIC_BACKLOG: Duration = Duration::from_millis(60);
/// Room for microphone sound between the host and the guest.
pub const MIC_RING: Duration = Duration::from_millis(500);
/// How often the motion sensors are read, and sent to the guest if their readings changed.
pub const SENSOR_INTERVAL: Duration = Duration::from_millis(20);
/// How often unchanged readings are sent again anyway.
pub const SENSOR_KEEPALIVE: Duration = Duration::from_secs(1);
/// How fast the device turns towards a new orientation, in degrees per second about each axis.
pub const ROTATION_SPEED: f64 = 360.0;
/// How long a shake lasts, how often it changes direction, and how hard it pushes (m/s²).
pub const SHAKE_DURATION: Duration = Duration::from_millis(600);
pub const SHAKE_HZ: f64 = 8.0;
pub const SHAKE_ACCELERATION: f64 = 25.0;
/// How often a waiting macro looks whether it has been cancelled.
pub const MACRO_CANCEL_POLL: Duration = Duration::from_millis(20);
/// The largest macro file that is read.
pub const MACRO_MAX_BYTES: u64 = 1 << 20;
/// First word of the command line that sends a command to a running instance instead of starting one.
pub const CTL_SUBCOMMAND: &str = "ctl";
/// How long to listen for host gamepads being announced at start, before deciding there are none.
pub const GAMEPAD_SETTLE: Duration = Duration::from_millis(150);
/// Pause before listening again when the host's gamepads had nothing to tell, so that a listener
/// that always answers at once cannot take a whole CPU. No press is lost, only this much later.
pub const GAMEPAD_NOTHING_PAUSE: Duration = Duration::from_millis(1);
/// The most gamepads the guest can have, and so the most players with a pad of their own.
pub const MAX_GAMEPADS: usize = 1 + arch::slots::VIRTIO_MORE_GAMEPAD_SLOTS.len();
/// Guest pads there are under `GamepadMode::Always` unless `--gamepads` asks for more.
pub const FORCED_GAMEPADS: usize = 1;
/// How long the check for the app in front may take; it prints at once or not at all.
pub const FOREGROUND_TIMEOUT: Duration = Duration::from_secs(5);
/// Speed a GPX route is followed at when none is given: a walk.
pub const ROUTE_DEFAULT_KMH: f64 = 5.0;
/// Fastest a walk or route may go; anything faster is a typing mistake (this is an airliner).
pub const MAX_KMH: f64 = 1000.0;
pub const INSTANCE_SUBCOMMAND: &str = "instance";
pub const INSTANCE_START: &str = "start";
/// Hidden: what `proteus` runs itself as to find out whether the GPU renderer starts.
pub const GPU_CHECK_ARG: &str = "--gpu-check";
pub const UPDATE_SUBCOMMAND: &str = "update";
/// How long the renderer may take to start before it is judged not to work.
pub const GPU_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// How many times each driver is checked before the next is tried: one failed check can be a
/// passing hitch (a busy GPU, a driver just replaced), and software drawing is far slower.
pub const GPU_CHECK_ATTEMPTS: usize = 2;
/// File in the temporary folder that keeps the last check's own output, read back on failure.
pub const GPU_CHECK_LOG: &str = "proteus-gpu-check.log";
/// How often the check is looked at while it runs.
pub const GPU_CHECK_POLL: Duration = Duration::from_millis(50);
/// The Vulkan drivers a release may carry beside the program, best first, by gfxstream's name for
/// each and the file it reads: KosmicKrisp (Mesa, Vulkan 1.4), then MoltenVK. The layout is the one
/// gfxstream looks in itself.
pub const BUNDLED_VULKAN_DRIVERS: [(&str, &str); 2] = [
    ("kosmickrisp", "lib64/vulkan/libkosmickrisp_icd.json"),
    ("moltenvk", "lib64/vulkan/MoltenVK_icd.json"),
];
/// gfxstream's switch between its driver paths.
pub const VULKAN_ICD_VARIABLE: &str = "ANDROID_EMU_VK_ICD";
/// Where gfxstream looks for `lib64/vulkan` besides the program's own folder.
pub const VULKAN_LAUNCHER_DIR_VARIABLE: &str = "ANDROID_EMULATOR_LAUNCHER_DIR";
/// Any of these set means the user picked a Vulkan driver, so the bundled ones are left alone.
pub const VULKAN_DRIVER_VARIABLES: [&str; 3] =
    [VULKAN_ICD_VARIABLE, "VK_DRIVER_FILES", "VK_ICD_FILENAMES"];
/// Environment variable naming the emulator's home folder, where instances live.
pub const PROTEUS_HOME_VARIABLE: &str = "PROTEUS_HOME";
pub const INSTANCES_DIR: &str = "instances";
pub const INSTANCE_NAME_MAX: usize = 32;
/// Starts the name of the folder a copy of an instance is made in, before it takes its own name.
/// The dot keeps it from being an instance name.
pub const INSTANCE_CLONE_PREFIX: &str = ".clone-";
/// And an instance being deleted.
pub const INSTANCE_GONE_PREFIX: &str = ".gone-";
/// Free space left over after a copy that cannot share the source's blocks, at the least.
pub const INSTANCE_CLONE_MARGIN: u64 = 1 << 30;
/// Bytes in the gigabyte the free space message counts in.
pub const DISK_GB: u64 = 1_000_000_000;
/// Bytes copied per step where the disk cannot share blocks.
pub const INSTANCE_CLONE_CHUNK: usize = 1 << 20;
/// Longest Unix socket path the system takes (macOS: 104 bytes with the terminating zero).
pub const SOCKET_PATH_MAX: usize = 103;

/// This program's file. Looked up once and first thing: on Linux the system would name the file an
/// update moved it to, which the next start deletes.
pub fn program() -> std::io::Result<PathBuf> {
    static PROGRAM: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    if let Some(program) = PROGRAM.get() {
        return Ok(program.clone());
    }
    let program = std::env::current_exe()?;
    Ok(PROGRAM.get_or_init(|| program).clone())
}

/// Where a release keeps what comes with the program: beside it, or in the app's Resources
/// folder when it is inside Proteus.app.
pub fn bundle_dirs() -> Vec<PathBuf> {
    let program = program().and_then(std::fs::canonicalize);
    let Some(dir) = program.ok().and_then(|p| p.parent().map(Path::to_path_buf)) else {
        return Vec::new();
    };
    let resources = dir.join(APP_RESOURCES);
    vec![dir, resources]
}

/// The first of `bundle_dirs` that holds `name`: that folder, and the path to `name` in it.
pub fn bundled(name: &str) -> Option<(PathBuf, PathBuf)> {
    bundle_dirs()
        .into_iter()
        .map(|dir| {
            let path = dir.join(name);
            (dir, path)
        })
        .find(|(_, path)| path.exists())
}

/// The script a release carries that installs Google's sign-in apps into a running instance.
pub const GOOGLE_INSTALLER: &str = "install-google.sh";
/// The variable that tells that script which `proteus` to drive.
pub const GOOGLE_INSTALLER_PROGRAM_VARIABLE: &str = "PROTEUS";
/// Prints the device ID (decimal) Google Play services got at its first check-in; Google's
/// page for uncertified devices takes it to let the Play Store and Google apps run.
pub const PLAY_PROTECT_ID_QUERY: &str = "su 0 sqlite3 \
    /data/data/com.google.android.gms/databases/gservices.db \
    \"select value from main where name='android_id'\"";
/// Where the device ID is registered (signed in to the Google account used in Android).
pub const PLAY_PROTECT_REGISTER_URL: &str = "https://www.google.com/android/uncertified";
/// Makes the Play Store forget it was told the device is uncertified. Only the Play Store:
/// clearing Play services' data would give the device a new ID and void the registration.
pub const PLAY_STORE_REFRESH: &str = "su 0 sh -c 'am force-stop com.android.vending && \
    pm clear com.android.vending'";

/// Where the GPU driver keeps the shaders it has built (Mesa's on-disk cache), and the folder under
/// the emulator's home it defaults to: a game then builds each pipeline once, not in every session.
pub const SHADER_CACHE_DIR_VARIABLE: &str = "MESA_SHADER_CACHE_DIR";
pub const SHADER_CACHE_DIR: &str = "shader-cache";
/// Tells the GPU driver (KosmicKrisp) to leave out a draw whose pipeline is still being built
/// instead of holding up the frame: in a place a game had not shown before, frames had waited up
/// to 0.7 s for new pipelines (32 waits over 250 ms in 80 s); with it, none, and the new things
/// show a few frames late. A draw first waits for its build, all draws together about 12 ms (up to 18
/// seen) in every 100 ms (constants in the patch), so that things drawn only once (a screenshot) are not
/// lost to a quick build. "1" on, "0" off.
pub const ASYNC_PIPELINES_VARIABLE: &str = "KK_ASYNC_PIPELINES";
/// The same one step earlier, in gfxstream: creating a pipeline returns at once and it is built
/// on worker threads, instead of the guest's render thread waiting 5-20 ms per new pipeline (on a
/// first visit, frames held up to 200 ms; with it, the worst was one 50 ms frame). Set with
/// `ASYNC_PIPELINES_VARIABLE`.
pub const GFXSTREAM_ASYNC_PIPELINES_VARIABLE: &str = "GFXSTREAM_ASYNC_PIPELINES";

/// The guest kernel a release carries.
pub fn bundled_kernel() -> Option<PathBuf> {
    bundled(BUNDLED_KERNEL).map(|(_, path)| path)
}
/// The kernel's file name in a release, and where a macOS app keeps it, from its program's folder.
pub const BUNDLED_KERNEL: &str = if cfg!(target_arch = "x86_64") {
    "kernel-x86_64"
} else {
    "kernel-arm64"
};
/// The GitHub repository `proteus update` installs releases from.
pub const UPSTREAM: &str = "hotocoo/proteus";
/// The Ed25519 key releases are signed with (`scripts/sign-release.sh`): `proteus update` installs
/// only a package whose signature this key checks. The private half stays with the maintainer.
pub const RELEASE_PUBLIC_KEY: [u8; 32] = [
    0xb9, 0x00, 0xeb, 0x0b, 0x8a, 0x91, 0xd2, 0x15, 0xa3, 0xee, 0x42, 0xe2, 0x52, 0x11, 0xb7, 0x48,
    0xc8, 0x42, 0x44, 0x8b, 0x02, 0xd5, 0x95, 0xa0, 0x56, 0x12, 0xb9, 0x46, 0x60, 0x59, 0x5b, 0x32,
];
/// Beside each release package: its signature, the 64 raw bytes of an Ed25519 signature of the
/// whole file.
pub const SIGNATURE_SUFFIX: &str = ".sig";
pub const APP_RESOURCES: &str = "../Resources";

/// The emulator's home folder when `PROTEUS_HOME` is not set: the platform's place for app data.
pub fn home_default() -> Option<PathBuf> {
    const MACOS_APP_DATA: &str = "Library/Application Support";
    const XDG_DATA_HOME: &str = "XDG_DATA_HOME";
    const XDG_DATA_DEFAULT: &str = ".local/share";
    const APP_FOLDER: &str = "proteus";
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if cfg!(target_os = "macos") {
            home.map(|home| home.join(MACOS_APP_DATA))
        } else {
            let data = std::env::var_os(XDG_DATA_HOME).map(PathBuf::from);
            data.or_else(|| home.map(|home| home.join(XDG_DATA_DEFAULT)))
        }
    }?;
    Some(base.join(APP_FOLDER))
}
/// How often the app in front is checked, for key maps that follow it.
pub const FOREGROUND_POLL: Duration = Duration::from_secs(1);
/// How often the guest is asked which way up its screen is, and how long it may take to answer.
/// Most of the monitor the window takes when it first opens, so a tall phone screen fits.
/// An emulator that failed of something the launcher knows exits with this plus `Failure`'s number.
pub const FAILURE_EXIT_BASE: u8 = 40;
/// How long Android may take to start before the launcher says it is slow.
pub const BOOT_SLOW: Duration = Duration::from_secs(5 * 60);
/// Android's storage is almost full with under this share free and under this many bytes free.
pub const STORAGE_LOW_PERCENT: u64 = 10;
pub const STORAGE_LOW_BYTES: u64 = 4 << 30;
/// This computer's disk is almost full under this many bytes free.
pub const HOST_DISK_LOW_BYTES: u64 = 2 << 30;
/// Checks in a row without internet before it is said: just after boot Android has not tried yet.
pub const NO_NETWORK_CHECKS: u32 = 2;
/// A report: its file name, how many log lines it holds, which lines, and the shortest account
/// name that is masked wherever it appears.
pub const REPORT_PREFIX: &str = "proteus-report-";
pub const REPORT_EXTENSION: &str = "txt";
pub const REPORT_LOG_LINES: usize = 200;
pub const LOG_PREFIX: &str = "proteus";
pub const REPORT_SKIPPED_LEVELS: [&str; 2] = ["proteus debug:", "proteus trace:"];
pub const PANIC_MARK: &str = "panicked at";
/// How a Rust panic's line begins; one of Android's in the log has a time or a tag before it.
pub const PANIC_START: &str = "thread '";
/// The exit status Rust gives a program that panicked.
pub const PANIC_EXIT: i32 = 101;
/// How much of the end of an instance's log is read, so a huge one never holds up the window.
pub const REPORT_LOG_BYTES: u64 = 4 << 20;
/// How long a screenshot waits for the display's thread to read a frame nobody was watching.
pub const FRESH_FRAME_WAIT: Duration = Duration::from_secs(1);
/// How long a restart waits for Android to go down before it is forgotten.
pub const RESTART_PATIENCE: Duration = Duration::from_secs(90);
pub const REPORT_SHORTEST_ACCOUNT: usize = 3;

/// Where home folders are, whoever's, and what a message goes on with after a path.
pub const HOME_FOLDERS: [&str; 3] = ["/Users/", "/home/", "\\Users\\"];
pub const PATH_ENDS: [&str; 3] = [": ", "\"", "'"];

/// The user's home folder, empty when the system names none.
pub fn user_home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Where screenshots and reports are saved.
pub fn desktop() -> PathBuf {
    const DESKTOP: &str = "Desktop";
    user_home().join(DESKTOP)
}

/// Where ⌘S saves screenshots: the Desktop, named by the time, so they never overwrite each other.
pub fn screenshot_path() -> PathBuf {
    const PREFIX: &str = "proteus-";
    const EXTENSION: &str = "png";
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    desktop().join(format!("{PREFIX}{stamp}.{EXTENSION}"))
}
/// Where ⌘S-style recordings go: beside screenshots.
pub fn recording_path() -> PathBuf {
    screenshot_path().with_extension(RECORDING_EXTENSION)
}
const RECORDING_EXTENSION: &str = "mp4";
/// The window's controls: the toolbar's width, the space around its buttons, the
/// open panel's width and its text fields' width, in points.
pub const TOOLBAR_WIDTH: f32 = 112.0;
/// How long a status message stays up, and how far above the window's bottom edge it sits.
pub const STATUS_SHOWN: Duration = Duration::from_secs(4);
/// How much longer it stays for each character of it, so that a long one can be read.
pub const STATUS_SHOWN_PER_CHARACTER: Duration = Duration::from_millis(40);
pub const STATUS_OFFSET: [f32; 2] = [0.0, -16.0];
/// The most of the picture's width it takes.
pub const STATUS_WIDTH: f32 = 0.8;
/// How near the picture's right edge, in points, the pointer brings out the toolbar's handle (the
/// toolbar itself opens and closes only when the handle is clicked), and how far past the handle
/// it must move for it to go back.
pub const TOOLBAR_REVEAL_EDGE: f32 = 4.0;
pub const TOOLBAR_LEAVE_MARGIN: f32 = 24.0;
/// The toolbar's handle at the picture's right edge, width and height in points: small, so it
/// hides little of the game.
pub const TOOLBAR_HANDLE_SIZE: [f32; 2] = [18.0, 56.0];
/// Whether a fullscreen window moves its monitor to a refresh rate whole game frames fit (144 Hz
/// to 120 Hz), for even motion; the user's rate comes back on leaving fullscreen.
pub const MATCH_REFRESH_IN_FULLSCREEN: bool = true;
pub const TOOLBAR_MARGIN: f32 = 6.0;
pub const PANEL_WIDTH: f32 = 340.0;
/// Room a panel row keeps beside a text field for its label or button, and the narrowest field.
pub const PANEL_LABEL_ROOM: f32 = 120.0;
pub const PANEL_FIELD_MIN: f32 = 80.0;
/// Rows the macro editor shows.
pub const MACRO_EDITOR_ROWS: usize = 12;
/// Where macros and saved places are kept, under an instance's folder or the emulator's home.
pub const MACROS_DIR: &str = "macros";
pub const MACRO_EXTENSION: &str = ".txt";
/// The widest-to-short shape games lay their controls out for: on a narrower screen they shrink
/// them to fit its long side. Used to convert a key map made for another screen.
pub const KEYMAP_HUD_ASPECT: (i64, i64) = (16, 9);
/// A converted position in the first or last of this many equal parts of a screen axis keeps to
/// that edge; one between them keeps to the middle.
pub const KEYMAP_ANCHOR_ZONES: i64 = 3;
/// Beside a key map the editor saved over: the file as it was before the editor's first save,
/// comments and all, since the editor writes the map anew and keeps none.
pub const KEYMAP_BACKUP_SUFFIX: &str = ".bak";
pub const PLACES_FILE: &str = "places.toml";
/// Where a places file that no longer reads is moved, so the next save does not replace it.
pub const PLACES_BAD_SUFFIX: &str = ".bad";
pub const GUI_TASK_THREAD: &str = "gui task";
/// The most text one paste takes, in bytes of UTF-8. Every four become an argument of one guest
/// command, and Linux bounds the size of a command's arguments.
/// Copying out of Android has the same bound.
pub const PASTE_MAX_BYTES: usize = 16 * 1024;
/// What the panels' sliders and fields allow.
pub const KMH_RANGE: std::ops::RangeInclusive<f64> = 0.5..=300.0;
pub const BEARING_RANGE: std::ops::RangeInclusive<f64> = 0.0..=359.0;
pub const DEGREES_RANGE: std::ops::RangeInclusive<f64> = -180.0..=180.0;
pub const MACRO_TIMES_RANGE: std::ops::RangeInclusive<u32> = 1..=10_000;
pub const CAPTURE_SECONDS_RANGE: std::ops::RangeInclusive<u32> = 1..=180;
pub const CAPTURE_DEFAULT_SECONDS: u32 = 30;
/// The most guest memory Settings offers: what the board's memory map has room for.
#[cfg(target_arch = "aarch64")]
const RAM_MAX_MIB: u64 = arch::aarch64::layout::RAM_MAX_SIZE / MIB;
#[cfg(not(target_arch = "aarch64"))]
const RAM_MAX_MIB: u64 = 32_768;
pub const RAM_MIB_RANGE: std::ops::RangeInclusive<u64> = 1024..=RAM_MAX_MIB;
/// How fast a drag changes the memory field, in MiB per point.
pub const RAM_MIB_STEP: f64 = 64.0;
pub const VCPUS_RANGE: std::ops::RangeInclusive<u32> = 1..=16;
pub const DISPLAY_RANGE: std::ops::RangeInclusive<u32> = 320..=3840;
/// Ports the settings form offers for adb. Not 0, which turns adb off and with it every step of
/// setup after boot; nor below 1024, which macOS will not let a program bind without root.
pub const ADB_PORT_RANGE: std::ops::RangeInclusive<u16> = 1024..=u16::MAX;

/// A one-click setup in the settings form. Memory and CPUs are capped by what the Mac has.
pub struct Preset {
    pub ram_mib: u64,
    pub vcpus: u32,
    pub refresh_hz: u32,
    pub gpu: bool,
}
/// Games: many CPUs, memory for big games, a fast display, the GPU.
pub const PRESET_GAMING: Preset = Preset {
    ram_mib: 8192,
    vcpus: 8,
    refresh_hz: NATIVE_REFRESH,
    gpu: true,
};
/// Everyday apps without spending the Mac's battery.
pub const PRESET_BALANCED: Preset = Preset {
    ram_mib: 4096,
    vcpus: 4,
    refresh_hz: 60,
    gpu: true,
};
/// Older or busy Macs.
pub const PRESET_LOW_END: Preset = Preset {
    ram_mib: 3072,
    vcpus: 2,
    refresh_hz: 60,
    gpu: false,
};
/// CPUs a preset leaves to the Mac itself.
pub const PRESET_HOST_CPUS_KEPT: u32 = 2;
/// A preset uses at most this share of the Mac's memory.
pub const PRESET_HOST_MEMORY_SHARE: u64 = 2;
/// The least a preset gives Android, however small this computer is: 2 GB still boots it, and a
/// single CPU makes it crawl.
pub const PRESET_MIN_RAM_MIB: u64 = 2048;
pub const PRESET_MIN_VCPUS: u32 = 2;
/// The key map editor's markers: radius and outline in points, label size, colour (RGBA), and a
/// new stick's radius in guest pixels and the range its slider allows.
pub const EDITOR_MARKER_RADIUS: f32 = 18.0;
pub const EDITOR_STROKE: f32 = 2.0;
pub const EDITOR_LABEL_SIZE: f32 = 13.0;
// Obsidian's raised surface, mostly opaque, so the gold edge and ink label read on any game.
pub const EDITOR_MARKER_RGBA: [u8; 4] = [0x18, 0x16, 0x13, 0xd8];
pub const EDITOR_STICK_RADIUS: u32 = 100;
/// How far a new aimed skill's finger is dragged from its button, in guest pixels.
pub const EDITOR_SKILL_RADIUS: u32 = 120;
/// The quickest swipe the editor's slider offers, in seconds.
pub const EDITOR_SWIPE_MIN_S: f64 = 0.05;
/// How far a new camera area reaches from its middle, in guest pixels: room for a long drag.
pub const EDITOR_LOOK_RADIUS: u32 = 300;
pub const EDITOR_STICK_RADIUS_RANGE: std::ops::RangeInclusive<u32> = 20..=400;
/// The launcher: its window's size, how often it reads the instance list, a new instance's name.
pub const LAUNCHER_SIZE: (f64, f64) = (1180.0, 800.0);
pub const LAUNCHER_REFRESH: Duration = Duration::from_secs(2);
pub const DEFAULT_INSTANCE: &str = "phone";
/// The page of the Android image Proteus is tested with, on Google's build site: one build, not the
/// newest, because the Vulkan driver fixes only know this one's driver.
#[cfg(target_arch = "x86_64")]
pub const ANDROID_IMAGES_URL: &str =
    "https://ci.android.com/builds/submitted/16644040/aosp_cf_x86_64_only_phone-userdebug/latest";
#[cfg(not(target_arch = "x86_64"))]
pub const ANDROID_IMAGES_URL: &str =
    "https://ci.android.com/builds/submitted/16644040/aosp_cf_arm64_only_phone-userdebug/latest";
/// Its package on that page.
pub const ANDROID_PACKAGE: &str = if cfg!(target_arch = "x86_64") {
    "aosp_cf_x86_64_only_phone-img-16644040.zip"
} else {
    "aosp_cf_arm64_only_phone-img-16644040.zip"
};
/// The start of a package's signed download address.
pub const ANDROID_PACKAGES_URL: &str = "https://storage.googleapis.com/android-build/";
/// Where downloaded images are kept, beside `INSTANCES_DIR`; in it, the scratch folder of a running
/// download, its package and the folder it is unpacked into.
pub const IMAGES_DIR: &str = "images";
pub const IMAGE_WORK_DIR: &str = ".download";
pub const IMAGE_PACKAGE: &str = "image.zip";
pub const IMAGE_UNPACK_DIR: &str = "unpacked";
/// What setting Android up takes on this computer's disk, in bytes, asked for before anything is
/// downloaded: the package (its real size is asked of the server once there), the image unpacked
/// from it, and what Android writes to its own data at its first start.
pub const IMAGE_PACKAGE_BYTES: u64 = 1_200_000_000;
pub const IMAGE_UNPACKED_BYTES: u64 = 2_000_000_000;
pub const FIRST_BOOT_BYTES: u64 = 3_000_000_000;
/// Storage sizes, in GB, the one-press setup gives Android: the largest that fits on this disk.
/// The data disk only takes what is written to it, and games are big.
pub const FIRST_RUN_STORAGE_GB: [u64; 3] = [64, 32, 16];
/// How often a download or unpacking is looked at, to show how far it is and to stop it.
pub const SETUP_JOB_POLL: Duration = Duration::from_millis(100);
/// The time left is shown once a step has run this long; before that the rate says nothing.
pub const SETUP_RATE_SETTLE: Duration = Duration::from_secs(3);
/// How often the one-press setup asks Android whether it has started, and how long a first start
/// may take before it says something is wrong.
pub const SETUP_BOOT_POLL: Duration = Duration::from_secs(2);
pub const SETUP_BOOT_TIMEOUT: Duration = Duration::from_secs(600);
/// How often the window is redrawn while the setup works.
pub const SETUP_REPAINT: Duration = Duration::from_millis(250);
/// What a guest shell is asked to learn whether Android has booted (prints 1).
pub const BOOT_COMPLETED_QUERY: &str = "getprop sys.boot_completed";
/// The file every usable image folder has.
pub const SYSTEM_IMAGE: &str = "super.img";
/// Options the launcher and settings write, by name.
pub const ANDROID_OPTION: &str = "--android";
pub const KERNEL_OPTION: &str = "--kernel";
pub const KEYMAP_DIR_OPTION: &str = "--keymap-dir";
/// A launcher-made instance's folder of per-app key maps, inside its own folder.
pub const INSTANCE_KEYMAPS_DIR: &str = "keymaps";
pub const GPU_OPTION: &str = "--gpu";
pub const RAM_OPTION: &str = "--ram-mib";
pub const VCPUS_OPTION: &str = "--vcpus";
pub const DATA_DIR_OPTION: &str = "--data-dir";
/// A data folder named only to check options; nothing is made there.
pub const CHECK_DATA_DIR: &str = "check";
/// What the settings' storage slider allows, in GiB, where the host does not say how much room
/// its disk has (otherwise the top is what the host can hold for the instance), and how tall the
/// list fields are.
pub const USERDATA_GIB_RANGE: std::ops::RangeInclusive<u64> = 4..=256;
pub const LIST_ROWS: usize = 2;
/// The `--log-level` values the settings form offers, quietest first.
pub const LOG_LEVELS: [&str; 6] = ["off", "error", "warn", "info", "debug", "trace"];
/// How often the toolbar's frame counter (and the trace log) counts the guest's frame rate.
pub const FRAME_RATE_PERIOD: Duration = Duration::from_secs(1);
/// Frames the toolbar's 1% low is worked out over: about 7 s at 144 fps, 17 s at 60 fps.
pub const LOW_FPS_FRAMES: usize = 1000;
/// Window frames that may be on their way to the screen at once. With one, taking the next
/// drawable waited until the compositor let go of the last: one draw in a hundred took 10 ms and
/// some missed their display refresh. Presenting is immediate either way, so a frame is not shown
/// later for this.
pub const WINDOW_DRAWABLES_IN_FLIGHT: u32 = 3;
/// Guest frames kept for drawing at most (`pacing`): more and the oldest is skipped, so the
/// picture never falls further behind the guest than this.
pub const PACING_MAX_QUEUED: usize = 3;
/// While the guest draws faster than the display shows (120 fps on a 60 Hz display), how many
/// frames newer than the one drawn may be waiting: each makes the picture that much older, and
/// one covers for a frame that comes late.
pub const PACING_SPARE_FASTER: usize = 1;
/// A guest frame at most this much of a refresh long counts as faster than the display.
pub const PACING_FASTER: f64 = 0.75;
/// With no word of a display refresh for this long (its display was unplugged, say), frames are
/// drawn as they come.
pub const PACING_CLOCK_LOST: Duration = Duration::from_millis(250);
/// Guest frames the pacer judges the guest's frame rate from: about half a second.
pub const PACING_CADENCE_FRAMES: usize = 32;
/// The most display refreshes one guest frame is held for (15 fps on a 120 Hz display).
pub const PACING_MAX_HOLD: u32 = 8;
/// Frames that usually come further apart than this are single pictures (a menu, a page turned),
/// not a rhythm to keep: each is drawn as soon as it can be. Below the slowest games' 20 fps.
pub const PACING_SLOWEST: Duration = Duration::from_millis(60);
/// Guest frames the frame length in refreshes is judged from: few, so a change of frame rate
/// (30 fps loading screens to 60 fps play) is followed within a few frames.
pub const PACING_HOLD_FRAMES: usize = 8;
/// How far from a whole number of refreshes the guest's frame length may be and still be kept to
/// a fixed cadence. Further off (60 fps on a 90 or 144 Hz display) a fixed whole hold would show
/// fewer frames than come and skip the rest, so frames are placed by when they came instead.
pub const PACING_WHOLE_SLACK: f64 = 0.25;
/// Whole display refreshes guest frames are held beyond the least (`pacing`): a frame the game
/// finishes up to that much late still goes on screen at its own refresh, at that much more
/// delay between the guest drawing and the screen showing it (16.7 ms at 60 Hz). Wuthering Waves
/// handed over a frame about 16 ms late a couple of times in five minutes; each was a visible
/// hitch without the buffer.
pub const PACING_BUFFER_REFRESHES: u32 = 1;
/// A longer wait between guest frames is a pause, not part of its frame rate.
pub const PACING_MAX_GAP: Duration = Duration::from_millis(250);
/// How fast the pacer follows a change in where guest frames fall between display refreshes:
/// about the last 20 frames count.
pub const PACING_PHASE_WEIGHT: f64 = 0.05;
/// A frame is drawn for a refresh only if at least this long is left before it: the time the
/// window takes to draw and hand it over.
pub const PACING_DRAW_TIME: Duration = Duration::from_millis(4);
/// Set (to anything), draws each guest frame as it comes instead of holding it to the display's
/// refreshes: for comparing, or should pacing ever misbehave on some display.
pub const NO_PACING_VARIABLE: &str = "PROTEUS_NO_PACING";
/// Names a file to record when each guest frame arrives, for measuring frame pacing: one line per
/// stamp, a tag (`g` as the GPU hands the frame over, `w` as the window takes it, `p` as it
/// reached the screen) and wall-clock microseconds.
pub const FRAME_LOG_VARIABLE: &str = "PROTEUS_FRAME_LOG";
/// A longer wait between frames is a still screen (Android sends no frame when nothing changes),
/// not a stutter, so it is left out of the 1% low.
pub const LOW_FPS_MAX_GAP: Duration = Duration::from_millis(250);
/// How long Android may take to answer the request to shut down, and to finish shutting down,
/// before the power is cut.
pub const SHUTDOWN_ASK: Duration = Duration::from_secs(5);
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the guest gets to write out what it holds before it is asked to shut down.
pub const SHUTDOWN_SYNC: Duration = Duration::from_secs(30);
pub const SHUTDOWN_THREAD: &str = "shutdown";
/// How often a lock that seems taken is asked for in all, and the wait in between.
pub const LOCK_TRIES: u32 = 10;
pub const LOCK_RETRY: Duration = Duration::from_millis(20);
/// How many input commands wait for a slow follower before more are dropped.
pub const SYNC_QUEUE: usize = 256;
/// How long a follower's control socket may stall a read or write before it is dropped.
pub const SYNC_IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `proteus ctl` waits for a line of an answer. Longer than the shutdown wait and a
/// screen recording, so that neither is cut short; a macro that is silent longer still runs on.
pub const CTL_REPLY_TIMEOUT: Duration = Duration::from_secs(900);
/// How long the control socket's accept loop rests after a failed accept (out of descriptors, say).
pub const CTL_ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// How long the guest's `adb` may take to accept a write before the command is given up.
pub const ADB_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the window may take to answer a request from the control socket.
/// Generous: a window whose display is asleep draws only about once a second.
pub const WINDOW_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `window-click` holds the button down: about as long as a quick click by hand.
pub const WINDOW_CLICK_HOLD: Duration = Duration::from_millis(80);
pub const WINDOW_SCREEN_SHARE: f64 = 0.85;
/// How long the window's size must stay still before Android is given its shape: a drag sends
/// many sizes, and each new logical size makes apps lay themselves out again.
/// Guest pixels one line of mouse wheel drags a finger with no key map: about three list rows.
pub const WHEEL_PIXELS_PER_LINE: f64 = 150.0;
/// How long the wheel rests before its finger lifts. Android counts a finger still for 40 ms as
/// stopped, so lifting later than that scrolls without a fling.
pub const WHEEL_LIFT_AFTER: Duration = Duration::from_millis(80);
/// How often the wheel's finger moves on, and how far at most each time: a drag Android follows,
/// about a 120 Hz frame apart, rather than one jump.
pub const WHEEL_STEP: Duration = Duration::from_millis(8);
pub const WHEEL_STEP_PIXELS: f64 = 60.0;
/// The least drag, in guest pixels, the wheel's finger goes down for: well past Android's touch
/// slop (8 dp, 16 px at the default density), since a finger lifted inside it is a tap.
pub const WHEEL_MIN_DRAG: f64 = 48.0;
pub const FILL_SETTLE: Duration = Duration::from_millis(400);
/// How long the window waits to ask again when Android could not take its shape yet (booting).
pub const FILL_RETRY: Duration = Duration::from_secs(2);
/// Shapes closer than this share (2%) count as the same, so rounding never asks Android again.
pub const FILL_TOLERANCE: f32 = 0.02;
/// Widths per unit of height Android's picture may take: from a third to three times as wide as
/// high, so a sliver of a window cannot make Android unusable.
pub const FILL_ASPECT_RANGE: std::ops::RangeInclusive<f32> = (1.0 / 3.0)..=3.0;
/// Apps a release carries beside the program, installed when a data folder first boots, and the
/// file in the data folder that notes which were.
pub const BUNDLED_APPS_DIR: &str = "apps";
/// The key that frees the mouse from a map's camera and captures it again, in every app whose map
/// turns the view with the mouse; a map's `[look] key` overrides it.
pub const POINTER_KEY: &str = "AltLeft";
/// Key maps for particular games a release carries, copied into an instance's key map folder.
pub const BUNDLED_KEYMAPS_DIR: &str = "keymaps";
/// Length and CRC-32 of the game maps releases up to alpha.49 copied into instances without noting
/// it, and which later releases changed: a copy that still matches is untouched, so it is updated.
/// Complete as it is: every copy made since is noted.
pub const UNNOTED_KEYMAPS: [(usize, u32); 5] = [
    (1891, 0xe0b5_dd83), // Wuthering Waves, alpha.15 to .25
    (3307, 0x16b5_5a90), // Wuthering Waves, alpha.26
    (3570, 0x9dc7_ff67), // Wuthering Waves, alpha.27 and .28
    (3640, 0xe8d1_c648), // Wuthering Waves, alpha.29 to .31
    (1058, 0x6494_f46f), // Honor of Kings, alpha.43
];
/// How long a key map waits before each `then` tap: long enough for the menu the key's own tap
/// opened to be on screen (Wuthering Waves' Terminal takes over a second from the finger lifting).
pub const KEYMAP_THEN_WAIT: Duration = Duration::from_millis(1300);
/// Taps a second of a repeating key that does not say, and the most it may say: at that, the
/// finger is still down and up for longer than a frame of a 60 Hz screen each time.
pub const KEYMAP_REPEAT_RATE: u32 = 10;
pub const KEYMAP_REPEAT_MAX: u32 = 20;
/// How long a key's swipe takes when the map does not say, and the longest it may say, in
/// milliseconds.
pub const KEYMAP_SWIPE_MS: u32 = 200;
pub const KEYMAP_SWIPE_MAX_MS: u32 = 5000;
/// How far a gamepad's stick has to be pushed for a key map to act on it, of its full reach.
pub const KEYMAP_PAD_DEADZONE: f64 = 0.2;
/// A gamepad's stick fully over drags the view this many times its circle's radius a second, in
/// steps this far apart.
pub const KEYMAP_PAD_LOOK_SPEED: f64 = 2.0;
pub const KEYMAP_PAD_LOOK_STEP: Duration = Duration::from_millis(16);
/// How far from the character the mouse drags an aimed skill's finger its whole radius, as a
/// share of the screen's short side, unless the map gives a `reach`.
pub const KEYMAP_AIM_REACH: f64 = 0.4;
/// How long a cancelled skill's finger rests on the cancel place before it lifts, so that a game
/// reading once a frame sees it there.
pub const KEYMAP_CANCEL_HOLD: Duration = Duration::from_millis(60);
pub const INSTALLED_APPS_FILE: &str = "bundled-apps-installed";
/// Growing Android's data filesystem into a bigger partition (`guest/f2fs-resize`): the patched
/// tool a release carries, where setup puts it and the boot hook that runs it in a writable
/// system's overlay, and the guest's log of attempts.
pub const GROW_TOOL: &str = "resize.f2fs";
pub const GROW_HOOK_DIR: &str = "/product/etc/proteus";
pub const GROW_TOOL_GUEST: &str = "/product/etc/proteus/resize.f2fs";
pub const GROW_SCRIPT_GUEST: &str = "/product/etc/proteus/grow-data.sh";
pub const GROW_HOOK_GUEST: &str = "/product/etc/init/proteus-grow-data.rc";
/// Without an overlay the same files sit on `/metadata`, and for the one boot that grows, the
/// init file (the image's `GROW_BOOT_TARGET` with the hook added) is bound over that file, which
/// is read after the vendor's, so the hook runs once /data is mounted. A file, not the folder:
/// a mounted folder keeps a later overlay from being set up and Android from booting.
pub const GROW_BOOT_DIR: &str = "/metadata/proteus";
pub const GROW_BOOT_TOOL: &str = "/metadata/proteus/resize.f2fs";
pub const GROW_BOOT_SCRIPT: &str = "/metadata/proteus/grow-data.sh";
pub const GROW_BOOT_RC: &str = "/metadata/proteus/init.rc";
pub const GROW_BOOT_TARGET: &str = "/product/etc/init/init.rc";
pub const GROW_LOG_GUEST: &str = "/metadata/proteus-grow.log";
/// In the data folder: the userdata writes of a grow not committed yet.
pub const GROW_SIDE_FILE: &str = "userdata.img.grow";
/// The partition the grow hook writes its requests to (`grow-data.sh` names it too).
pub const GROW_CONTROL_PARTITION: &str = "proteus_grow";
/// Error lines of the guest's grow log shown when a grow did not happen.
pub const GROW_LOG_LINES: usize = 3;
/// Shrinking Android's data filesystem in place (`guest/f2fs-shrink`): the tool a release carries
/// and where setup puts it, the file in the data folder that holds the filesystem's size in bytes
/// once the guest has shrunk it (the disk image is cut down to no less at the next start), and the
/// guest's note that keeps the grow hook from growing it back meanwhile.
pub const SHRINK_TOOL: &str = "shrink-f2fs";
pub const SHRINK_TOOL_GUEST: &str = "/data/local/tmp/proteus-shrink-f2fs";
pub const SHRUNK_FILE: &str = "data-shrunk";
pub const SHRINK_HOLD_GUEST: &str = "/metadata/proteus-shrink.hold";
/// f2fs shrinks by whole sections (2 MiB, 512 blocks of 4 KiB); less than one is not worth it.
pub const F2FS_BLOCK: u64 = 4096;
pub const F2FS_SECTION_BLOCKS: u64 = 512;
/// Least room, in 4 KiB filesystem blocks, worth growing into (the hook's own threshold).
pub const GROW_MIN_BLOCKS: u64 = 4096;
/// How often the guest is asked whether it has booted, and how long it may take to answer.
pub const SETUP_POLL: Duration = Duration::from_secs(2);
/// How often Android's file cache is checked and, when too big, dropped.
pub const CACHE_TRIM_PERIOD: Duration = Duration::from_secs(60);
/// The partition zram writes memory it moves out of RAM to (`setup::zram_setup`), and its size:
/// a raw partition, not a file on /data, so Android's shutdown has nothing to unmount (a loop file
/// on /data kept it from unmounting cleanly). Sparse on the host and emptied at every start.
pub const SWAP_PARTITION: &str = "proteus_swap";
pub const SWAP_PARTITION_BYTES: u64 = 16 << 30;
/// How long memory in zram must go untouched before it leaves RAM for the SSD (see
/// `setup::ZRAM_WRITEBACK`): long enough that a game in front does not read it back mid-play.
pub const ZRAM_WRITEBACK_PERIOD: Duration = Duration::from_secs(600);
/// Android's file cache is dropped once it holds more than one part in this many of guest RAM.
/// One sixteenth (512 MB of 8 GB): the host already caches the disk images, so the guest's copy
/// mostly doubles it, and only the inactive part is ever dropped.
pub const CACHE_TRIM_SHARE: u64 = 16;
/// Most inactive anonymous memory moved into zram per `CACHE_TRIM_PERIOD` (KiB): about 4 s of one
/// guest core compressing, so no single pass stalls the guest long.
pub const ANON_TRIM_MAX_KIB: u64 = 512 * 1024;
/// Room each app gets for its saved GL shader programs (bytes), in Android's multi-file shader
/// cache. ANGLE keeps a game's translated programs there: Wuthering Waves filled 40 MB, where the
/// single-file cache Android uses otherwise holds 2 MB. (Vulkan pipelines are not kept there:
/// ANGLE does not save them on this driver; the driver's own disk cache keeps those.)
pub const SHADER_CACHE_BYTES: u64 = 512 * 1024 * 1024;
/// Less inactive anonymous memory than this (KiB) is left alone: not worth a pass.
pub const ANON_TRIM_MIN_KIB: u64 = 16 * 1024;
/// How often the program's own view of guest RAM is mapped afresh, so pages the emulator touched
/// stop counting twice in Activity Monitor (see `host_ram`). Each refresh costs a few ms; the
/// emulator's next touch of a page costs a soft page fault.
pub const HOST_RAM_REFRESH_PERIOD: Duration = Duration::from_secs(5);
/// At most this share of one core goes to refreshing: a refresh that took long waits this many
/// times as long before the next. Each piece of memory the guest gives back stays a separate
/// mapping, so a refresh grows slower the longer the machine runs (a few ms after boot, about
/// 400 ms after a day of play, 8% of a core at the plain period).
pub const HOST_RAM_REFRESH_SPACING: u32 = 100;
/// Guest RAM is remapped this much at a time, so a release never waits long for a refresh.
pub const HOST_RAM_REFRESH_CHUNK: usize = 32 << 20;
/// Metal's GPU priority for the window's drawing: 0 is high (Metal's default is 1). The guest's
/// own GPU work gets the same from the bundled KosmicKrisp.
pub const WINDOW_GPU_PRIORITY: usize = 0;
/// What a running guest tells macOS it is doing (NSActivityOptions): user-initiated work that
/// allows idle system sleep (0x00EF_FFFF) and is latency-critical (0xFF_0000_0000), so App Nap
/// never throttles it.
pub const VM_ACTIVITY_OPTIONS: u64 = 0x00EF_FFFF | 0xFF_0000_0000;
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the restarted audio service is given to start (init waits about 5 s), how much longer
/// it must stay up to count, and how long the whole of that step may take.
/// How long Android gives an app to draw a frame before it puts the screen together. Left alone it
/// is 15 to 17 ms, and a frame done sooner waits it out. At 8 ms Android is done 6 to 13 ms sooner
/// after a touch, and apps that need longer than that miss no more refreshes than before
/// (docs/measurements.md).
pub const GUEST_APP_FRAME: Duration = Duration::from_millis(8);
/// How much short of a whole refresh Android's own part takes, as it has it by itself.
pub const GUEST_COMPOSE_MARGIN: Duration = Duration::from_millis(1);
pub const AUDIO_HAL_RESTART: Duration = Duration::from_secs(8);
pub const AUDIO_HAL_SETTLE: Duration = Duration::from_secs(4);
pub const AUDIO_HAL_FIX_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one stream of the guest's rotation changes runs before `orientation` opens another,
/// and how soon after one ends.
pub const ORIENTATION_FOLLOW: Duration = Duration::from_secs(60);
/// Until the guest is known to log its rotation, a stream is this short, so that asking anew finds
/// a change that was not logged.
pub const ORIENTATION_PROBE: Duration = Duration::from_secs(1);
pub const ORIENTATION_RETRY: Duration = Duration::from_millis(500);
pub const ORIENTATION_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait for the `adb` forward to accept a connection.
pub const ADB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A guest command may print nothing for this long and still be running (a screen recording
/// prints nothing until it ends, at most `SCREENRECORD_MAX` later).
pub const ADB_IDLE_TIMEOUT: Duration = Duration::from_secs(240);
/// Most bytes sent to the guest in one `adb` write.
pub const ADB_CHUNK: usize = 64 * 1024;
/// Opens Android's own storage screen.
pub const STORAGE_SCREEN: &str = "am start -a android.settings.INTERNAL_STORAGE_SETTINGS";
/// The guest's shared storage, where OBB files go.
pub const GUEST_SHARED_STORAGE: &str = "/sdcard";
/// Where files that are not apps go when they are added.
pub const GUEST_DOWNLOADS: &str = "/sdcard/Download";
/// Has Android's media library take in the file named after it, for Files and Gallery.
pub const MEDIA_SCAN: &str = "content call --uri content://media/ --method scan_file --arg";
/// Characters Android's shared storage refuses in a file name, and what stands in for them.
pub const ADDED_NAME_REFUSED: [char; 9] = ['"', '*', '/', ':', '<', '>', '?', '\\', '|'];
pub const ADDED_NAME_STAND_IN: char = '_';
/// Longest name an added file is saved under, leaving room below the file system's 255 bytes for
/// the number that tells two of a name apart.
pub const ADDED_NAME_MAX_BYTES: usize = 200;
/// A longer ending than this is taken as part of the name, not as the file's type.
pub const ADDED_EXTENSION_MAX_BYTES: usize = 16;
/// How many failed files the status line names before it only counts the rest.
pub const ADD_FAILURES_SHOWN: usize = 3;
/// Where the guest writes a screen recording before it is copied out.
pub const GUEST_RECORDING: &str = "/data/local/tmp/proteus-screenrecord.mp4";
/// Longest recording the guest's `screenrecord` makes, and the default length.
pub const SCREENRECORD_MAX: Duration = Duration::from_secs(180);
/// Recordings made on the Mac (see `record`). The thread that makes them.
pub const RECORD_THREAD: &str = "record";
/// The file in an instance's folder that says its replay buffer is on.
pub const RECORD_REPLAY_MARK: &str = "replay";
/// How long each piece of a recording is: what a crash can lose, and the space between key frames.
pub const RECORD_PIECE: Duration = Duration::from_secs(1);
/// Pieces the replay buffer keeps: the "last 30 seconds", and the most memory they may take.
pub const RECORD_REPLAY_SECONDS: usize = 30;
pub const RECORD_REPLAY_MAX_BYTES: usize = 128 << 20;
/// The most pictures a second a recording takes, and the least time between two (a little under
/// one sixtieth, so that a 60 Hz guest's uneven frames are all taken).
pub const RECORD_MAX_FPS: u32 = 60;
pub const RECORD_FRAME_SPACING: Duration = Duration::from_millis(14);
/// How often a still screen is written again, and how often the recorder wakes by itself.
pub const RECORD_STILL_FRAME: Duration = Duration::from_millis(100);
pub const RECORD_TICK: Duration = Duration::from_millis(50);
/// Video bits per second: so many per pixel per second, within bounds. AAC bits per second.
pub fn record_video_bits((width, height): (u32, u32)) -> u32 {
    const BITS_PER_PIXEL: u64 = 6;
    const LEAST: u64 = 2_000_000;
    const MOST: u64 = 20_000_000;
    (u64::from(width) * u64::from(height) * BITS_PER_PIXEL).clamp(LEAST, MOST) as u32
}
pub const RECORD_AUDIO_BITS: u32 = 160_000;
/// How long after the guest hands sound over it is heard: what the host's ring holds.
pub const RECORD_AUDIO_LEAD: Duration = Duration::from_millis(50);
/// How far the sound may stray from the clock before silence is added or sound left out.
pub const RECORD_AUDIO_SLACK: Duration = Duration::from_millis(80);
/// Most sound messages waiting for the recorder before more are dropped.
pub const RECORD_AUDIO_QUEUE: usize = 256;
/// A new picture size must last this long before a new file is started for it.
pub const RECORD_RESIZE_SETTLE: Duration = Duration::from_millis(700);
/// How long the encoder may take to finish a file, and a command to be answered.
pub const RECORD_FINISH_TIMEOUT: Duration = Duration::from_secs(10);
pub const RECORD_ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// How often the serial input pump checks whether its machine has stopped.
pub const SERIAL_INPUT_POLL: Duration = Duration::from_millis(100);
/// A guest that resets this soon after starting did not boot; this many in a row and the VMM gives up.
pub const QUICK_RESET_WINDOW: Duration = Duration::from_secs(30);
pub const MAX_QUICK_RESETS: u32 = 3;
/// Read size of the console input reader.
pub const SERIAL_INPUT_CHUNK: usize = 256;
/// Chunks of console input read ahead of the guest; past it the reader waits, so piping a big
/// file in costs this much memory and no more.
pub const SERIAL_INPUT_QUEUED: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskConfig {
    pub path: PathBuf,
    pub read_only: bool,
}

/// A directory of AOSP virtual-device images to boot, and where this instance keeps its own data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndroidOptions {
    /// Holds `init_boot.img`, `vendor_boot.img`, `super.img` and the `vbmeta` images. Never written to.
    pub images: PathBuf,
    /// Holds the writable partitions; created on first use.
    pub data: PathBuf,
    /// Size of the data partition when it is first created.
    pub userdata_bytes: u64,
    /// Give this instance its own writable copy of the system partitions (`super`), so Android
    /// can be changed there (Google apps, say). Off: the image's own copy, read-only.
    pub writable_system: bool,
    /// Properties that make Android report itself as another phone (`PHONES`), or `None` for the
    /// image's own.
    pub phone: Option<&'static [(&'static str, &'static str)]>,
}

/// The guest's network. Everything here has a default; the command line only overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetOptions {
    /// Lists of domains to sinkhole: trackers, ad networks, public DNS-over-HTTPS resolvers.
    pub blocklists: Vec<PathBuf>,
    /// Lists of domains that stay reachable even if a blocklist names them.
    pub allowlists: Vec<PathBuf>,
    /// Loopback port `adb` connects to, or `None` for no forward.
    pub adb_port: Option<u16>,
    /// Let QUIC through. Off by default, so that clients fall back to TLS, where the server name shows.
    pub allow_quic: bool,
    /// Make the gateway address reach the host's own loopback interface.
    pub host_loopback: bool,
}

impl Default for NetOptions {
    fn default() -> Self {
        Self {
            blocklists: Vec::new(),
            allowlists: Vec::new(),
            adb_port: Some(net::config::ADB_PORT),
            allow_quic: false,
            host_loopback: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub kernel: PathBuf,
    pub initrd: Option<PathBuf>,
    pub cmdline: String,
    pub ram_bytes: u64,
    pub vcpus: u32,
    /// In virtio slot order.
    pub disks: Vec<DiskConfig>,
    pub serial: bool,
    /// `None` leaves the guest without a network device.
    pub net: Option<NetOptions>,
    /// Width and height of the guest's display, or `None` for no display device.
    pub display: Option<(u32, u32)>,
    /// Frames per second the guest's display claims (its EDID), which Android draws at.
    pub refresh_hz: u32,
    /// The name of the shape the window keeps when resized (one of `SCREEN_SHAPES`).
    pub screen_shape: &'static str,
    /// Keep this PNG file up to date with what the guest's display shows.
    pub frame_dump: Option<PathBuf>,
    /// Show the guest's display in a window.
    pub window: bool,
    /// Give the guest a sound card.
    pub sound: bool,
    /// Play nothing on the host; the guest's sound card stays.
    pub mute: bool,
    /// Let the guest record from the host's microphone.
    pub microphone: bool,
    /// Control sockets of other instances that get this one's input too.
    pub sync: Vec<PathBuf>,
    /// Draw with the host's GPU through gfxstream, if this build and the host's Vulkan driver can.
    pub gpu: bool,
    /// Have a frame wait for GPU pipelines still being built, rather than leave out what they draw
    /// for a few frames (`ASYNC_PIPELINES_VARIABLE`).
    pub wait_for_shaders: bool,
    /// Whether the guest gets a gamepad.
    pub gamepad: GamepadMode,
    /// With `GamepadMode::Always`, how many guest pads there are even with no host pads.
    pub gamepads: usize,
    /// Keys and mouse movements that stand for touches, read from this file.
    pub keymap: Option<PathBuf>,
    /// A folder of key maps named after the apps they are for; the one for the app in front is used.
    pub keymap_dir: Option<PathBuf>,
    /// Listen on this local socket for control commands.
    pub ctl: Option<PathBuf>,
    /// Write Android's system log to this file.
    pub logcat: Option<PathBuf>,
    /// Boot Android from an image directory instead of a plain ramdisk.
    pub android: Option<AndroidOptions>,
    /// The instance this is, when it was started as one; never set from the command line.
    pub instance: Option<String>,
    pub bootconfig: Vec<(String, String)>,
    /// Console text whose first appearance is timed, if boot timing was asked for.
    pub boot_marker: Option<String>,
    pub log_level: LevelFilter,
}

impl Config {
    pub fn new(kernel: PathBuf) -> Self {
        Self {
            kernel,
            initrd: None,
            cmdline: String::new(),
            ram_bytes: DEFAULT_RAM_MIB * MIB,
            vcpus: DEFAULT_VCPUS,
            disks: Vec::new(),
            serial: false,
            net: Some(NetOptions::default()),
            display: Some(DEFAULT_DISPLAY),
            refresh_hz: DEFAULT_REFRESH_HZ,
            screen_shape: SCREEN_SHAPE_FREE,
            frame_dump: None,
            window: true,
            sound: true,
            mute: false,
            microphone: false,
            sync: Vec::new(),
            gpu: false,
            wait_for_shaders: false,
            gamepad: GamepadMode::Auto,
            gamepads: FORCED_GAMEPADS,
            keymap: None,
            keymap_dir: None,
            ctl: None,
            logcat: None,
            android: None,
            instance: None,
            bootconfig: Vec::new(),
            boot_marker: None,
            log_level: DEFAULT_LOG_LEVEL,
        }
    }
}

/// When the guest gets a gamepad. virtio devices are fixed at boot, so under `Auto` it gets
/// `MAX_GAMEPADS` spares, each absent until a host pad is plugged in for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GamepadMode {
    /// If the window is shown, as many as there are host pads plugged in.
    Auto,
    Always,
    Never,
}

/// What `proteus instance ...` asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum InstanceCommand {
    Clone {
        from: String,
        to: String,
    },
    Create {
        name: String,
        args: Vec<String>,
    },
    Start {
        name: String,
        extra: Vec<OsString>,
    },
    List,
    Remove {
        name: String,
        confirmed: bool,
    },
    Save {
        name: String,
    },
    Points {
        name: String,
    },
    Back {
        name: String,
        point: u64,
    },
    Drop {
        name: String,
        point: u64,
        confirmed: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Parsed {
    /// Start and stop the GPU renderer once, to see whether it works here.
    GpuCheck,
    /// `proteus update`: what the launcher's Update button does, from a terminal.
    Update,
    Instance(InstanceCommand),
    Run(Box<Config>),
    /// Send `command` to the instance listening on `socket`.
    Ctl {
        socket: PathBuf,
        command: String,
    },
    Help,
    /// No arguments: open the launcher window.
    Launcher,
}

#[derive(Debug)]
pub struct ConfigError(String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&copy::bad_argument(&self.0))
    }
}

impl std::error::Error for ConfigError {}

impl From<lexopt::Error> for ConfigError {
    fn from(err: lexopt::Error) -> Self {
        Self(err.to_string())
    }
}

fn positive<T: std::str::FromStr + PartialOrd + Default>(
    parser: &mut lexopt::Parser,
    option: &str,
) -> Result<T, ConfigError> {
    let text = parser.value()?.string()?;
    let value: T = text
        .parse()
        .map_err(|_| ConfigError(copy::bad_number(option)))?;
    if value > T::default() {
        Ok(value)
    } else {
        Err(ConfigError(copy::bad_number(option)))
    }
}

fn instance_command(args: Vec<OsString>) -> Result<InstanceCommand, ConfigError> {
    let text = |arg: &OsString| arg.to_string_lossy().into_owned();
    let usage = || ConfigError(copy::INSTANCE_USAGE.into());
    let words: Vec<String> = args.iter().take(2).map(text).collect();
    let rest = args.get(2..).unwrap_or_default();
    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["create", name] if !rest.is_empty() => Ok(InstanceCommand::Create {
            name: name.to_owned(),
            args: rest.iter().map(text).collect(),
        }),
        [INSTANCE_START, name] => Ok(InstanceCommand::Start {
            name: name.to_owned(),
            extra: rest.to_vec(),
        }),
        ["list"] if rest.is_empty() => Ok(InstanceCommand::List),
        ["save", name] if rest.is_empty() => Ok(InstanceCommand::Save {
            name: name.to_owned(),
        }),
        ["points", name] if rest.is_empty() => Ok(InstanceCommand::Points {
            name: name.to_owned(),
        }),
        [word @ ("back" | "drop"), name] => {
            let point = rest.first().and_then(|point| text(point).parse().ok());
            let point = point.ok_or_else(usage)?;
            let name = name.to_owned();
            match (word, &rest[1..]) {
                ("back", []) => Ok(InstanceCommand::Back { name, point }),
                ("drop", []) => Ok(InstanceCommand::Drop {
                    name,
                    point,
                    confirmed: false,
                }),
                ("drop", [yes]) if yes == "--yes" => Ok(InstanceCommand::Drop {
                    name,
                    point,
                    confirmed: true,
                }),
                _ => Err(usage()),
            }
        }
        ["clone", from] if rest.len() == 1 => Ok(InstanceCommand::Clone {
            from: (*from).to_owned(),
            to: rest[0].to_string_lossy().into_owned(),
        }),
        ["rm", name] => match rest {
            [] => Ok(InstanceCommand::Remove {
                name: name.to_owned(),
                confirmed: false,
            }),
            [yes] if yes == "--yes" => Ok(InstanceCommand::Remove {
                name: name.to_owned(),
                confirmed: true,
            }),
            _ => Err(usage()),
        },
        _ => Err(usage()),
    }
}

/// Parses arguments as they follow the program name.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Parsed, ConfigError> {
    let mut args = args.into_iter().peekable();
    if args.peek().is_none() {
        return Ok(Parsed::Launcher);
    }
    if args.peek().is_some_and(|first| first == CTL_SUBCOMMAND) {
        let socket = args.nth(1);
        let words: Vec<String> = args
            .map(|word| word.to_string_lossy().into_owned())
            .collect();
        return match socket {
            Some(socket) if !words.is_empty() => Ok(Parsed::Ctl {
                socket: socket.into(),
                command: words.join(" "),
            }),
            _ => Err(ConfigError(copy::CTL_NEEDS_ARGUMENTS.into())),
        };
    }
    if args.peek().is_some_and(|first| first == GPU_CHECK_ARG) {
        return Ok(Parsed::GpuCheck);
    }
    if args.peek().is_some_and(|first| first == UPDATE_SUBCOMMAND) {
        return Ok(Parsed::Update);
    }
    if args
        .peek()
        .is_some_and(|first| first == INSTANCE_SUBCOMMAND)
    {
        return instance_command(args.skip(1).collect()).map(Parsed::Instance);
    }
    let mut parser = lexopt::Parser::from_args(args);
    let mut kernel = None;
    let mut config = Config::new(PathBuf::new());
    let mut boot_timing = false;
    let mut boot_marker = None;
    let mut net = NetOptions::default();
    let mut no_net = false;
    let mut android_images: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut userdata_gib = DEFAULT_USERDATA_GIB;
    let mut writable_system = false;
    let mut phone = None;

    while let Some(arg) = parser.next()? {
        match arg {
            Long("help") => return Ok(Parsed::Help),
            Long("kernel") => kernel = Some(PathBuf::from(parser.value()?)),
            Long("initrd") => config.initrd = Some(PathBuf::from(parser.value()?)),
            Long("cmdline") => config.cmdline = parser.value()?.string()?,
            Long("ram-mib") => {
                let mib: u64 = positive(&mut parser, "ram-mib")?;
                config.ram_bytes = mib
                    .checked_mul(MIB)
                    .ok_or_else(|| ConfigError(copy::bad_number("ram-mib")))?;
            }
            Long("vcpus") => config.vcpus = positive(&mut parser, "vcpus")?,
            Long("disk") => config.disks.push(DiskConfig {
                path: parser.value()?.into(),
                read_only: false,
            }),
            Long("ro-disk") => config.disks.push(DiskConfig {
                path: parser.value()?.into(),
                read_only: true,
            }),
            Long("bootconfig") => {
                let pair = parser.value()?.string()?;
                let (key, value) = pair
                    .split_once('=')
                    .ok_or_else(|| ConfigError(copy::BAD_BOOTCONFIG.into()))?;
                config.bootconfig.push((key.to_owned(), value.to_owned()));
            }
            Long("serial") => config.serial = true,
            Long("android") => android_images = Some(parser.value()?.into()),
            Long("data-dir") => data_dir = Some(parser.value()?.into()),
            Long("writable-system") => writable_system = true,
            Long("phone") => {
                let name = parser.value()?.string()?;
                phone = Some(
                    self::phone(&name).ok_or_else(|| ConfigError(copy::unknown_phone(&name)))?,
                );
            }
            Long("userdata-gib") => userdata_gib = positive(&mut parser, "userdata-gib")?,
            Long("no-net") => no_net = true,
            Long("no-display") => config.display = None,
            Long("frame-dump") => config.frame_dump = Some(parser.value()?.into()),
            Long("ctl") => config.ctl = Some(parser.value()?.into()),
            Long("headless") => config.window = false,
            Long("keymap") => config.keymap = Some(parser.value()?.into()),
            Long("keymap-dir") => config.keymap_dir = Some(parser.value()?.into()),
            Long("no-sound") => config.sound = false,
            Long("mute") => config.mute = true,
            Long("microphone") => config.microphone = true,
            Long("gamepad") => config.gamepad = GamepadMode::Always,
            Long("gamepads") => {
                let text = parser.value()?.string()?;
                config.gamepads = text
                    .parse()
                    .ok()
                    .filter(|count| (1..=MAX_GAMEPADS).contains(count))
                    .ok_or_else(|| ConfigError(copy::bad_gamepads(MAX_GAMEPADS)))?;
                config.gamepad = GamepadMode::Always;
            }
            Long("gpu") => config.gpu = true,
            Long("wait-for-shaders") => config.wait_for_shaders = true,
            Long("sync") => config.sync.push(parser.value()?.into()),
            Long("no-gamepad") => config.gamepad = GamepadMode::Never,
            Long("logcat") => config.logcat = Some(parser.value()?.into()),
            Long("display") => {
                let text = parser.value()?.string()?;
                let size = text
                    .split_once('x')
                    .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)));
                config.display = Some(
                    size.filter(|(width, height)| *width > 0 && *height > 0)
                        .ok_or_else(|| ConfigError(copy::BAD_DISPLAY.into()))?,
                );
            }
            Long("refresh-hz") => {
                let text = parser.value()?.string()?;
                config.refresh_hz = if text == NATIVE_REFRESH_WORD {
                    NATIVE_REFRESH
                } else {
                    text.parse()
                        .ok()
                        .filter(|hz| *hz > 0)
                        .ok_or_else(|| ConfigError(copy::bad_number("refresh-hz")))?
                };
            }
            Long("screen-shape") => {
                let name = parser.value()?.string()?;
                config.screen_shape = SCREEN_SHAPES
                    .iter()
                    .map(|(label, _)| *label)
                    .find(|label| *label == name)
                    .ok_or_else(|| ConfigError(copy::bad_screen_shape(&name)))?;
            }
            Long("blocklist") => net.blocklists.push(parser.value()?.into()),
            Long("allowlist") => net.allowlists.push(parser.value()?.into()),
            Long("adb-port") => {
                let text = parser.value()?.string()?;
                let port: u16 = text
                    .parse()
                    .map_err(|_| ConfigError(copy::BAD_ADB_PORT.into()))?;
                net.adb_port = (port != 0).then_some(port);
            }
            Long("allow-quic") => net.allow_quic = true,
            Long("host-loopback") => net.host_loopback = true,
            Long("boot-timing") => boot_timing = true,
            Long("boot-marker") => boot_marker = Some(parser.value()?.string()?),
            Long("log-level") => {
                let level = parser.value()?.string()?;
                config.log_level = level
                    .parse()
                    .map_err(|_| ConfigError(copy::BAD_LOG_LEVEL.into()))?;
            }
            other => {
                return Err(ConfigError(copy::unexpected_argument(
                    &other.unexpected().to_string(),
                )));
            }
        }
    }

    if let Some((width, height)) = config.display {
        let most = devices::virtio::edid::max_refresh(width, height);
        if config.refresh_hz == NATIVE_REFRESH {
            let native = native_refresh(host_refresh_hz().unwrap_or(FALLBACK_REFRESH_HZ));
            config.refresh_hz = native.min(most);
        }
        if config.refresh_hz > most {
            return Err(ConfigError(copy::refresh_too_fast(most)));
        }
    }
    // Android needs no kernel named: the one a release carries beside the program boots it.
    let bundled = android_images.as_ref().and_then(|_| bundled_kernel());
    config.kernel = kernel
        .or(bundled)
        .ok_or_else(|| ConfigError(copy::MISSING_KERNEL.into()))?;
    if config.keymap.is_some() && config.keymap_dir.is_some() {
        return Err(ConfigError(copy::KEYMAP_TWO_SOURCES.into()));
    }
    config.net = (!no_net).then_some(net);
    config.android = match android_images {
        Some(images) => {
            if config.initrd.is_some() {
                return Err(ConfigError(copy::ANDROID_WITH_INITRD.into()));
            }
            let userdata_bytes = userdata_bytes(userdata_gib, writable_system)
                .ok_or_else(|| ConfigError(copy::bad_number("userdata-gib")))?;
            let data = data_dir.unwrap_or_else(|| images.join(DEFAULT_DATA_DIR));
            Some(AndroidOptions {
                images,
                data,
                userdata_bytes,
                writable_system,
                phone,
            })
        }
        None if data_dir.is_some() => return Err(ConfigError(copy::DATA_DIR_NEEDS_ANDROID.into())),
        None if config.logcat.is_some() => {
            return Err(ConfigError(copy::LOGCAT_NEEDS_ANDROID.into()));
        }
        None => None,
    };
    if boot_timing || boot_marker.is_some() {
        if !config.serial {
            return Err(ConfigError(copy::BOOT_MARKER_NEEDS_SERIAL.into()));
        }
        config.boot_marker = Some(boot_marker.unwrap_or_else(|| DEFAULT_BOOT_MARKER.to_owned()));
    }
    Ok(Parsed::Run(Box::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_shapes_are_named_long_side_to_short() {
        assert_eq!(screen_shape("free"), Some(None));
        assert_eq!(screen_shape("18:9"), Some(Some(2.0)));
        assert_eq!(screen_shape("19.5:9"), Some(Some(19.5 / 9.0)));
        assert_eq!(screen_shape("21:9"), None);
    }

    fn parse_str(args: &[&str]) -> Result<Parsed, ConfigError> {
        parse(args.iter().map(OsString::from))
    }

    fn run(args: &[&str]) -> Config {
        match parse_str(args).unwrap() {
            Parsed::Run(config) => *config,
            other => panic!("expected a run configuration, got {other:?}"),
        }
    }

    #[test]
    fn kernel_alone_gets_every_default() {
        assert_eq!(
            run(&["--kernel", "Image"]),
            Config {
                // The display runs as fast as this computer's screen.
                refresh_hz: native_refresh(host_refresh_hz().unwrap_or(FALLBACK_REFRESH_HZ)),
                ..Config::new(PathBuf::from("Image"))
            }
        );
        assert_eq!(
            run(&["--kernel", "Image", "--refresh-hz", "native"]).refresh_hz,
            native_refresh(host_refresh_hz().unwrap_or(FALLBACK_REFRESH_HZ))
        );
        assert_eq!(
            run(&["--kernel", "Image", "--refresh-hz", "90"]).refresh_hz,
            90
        );
        assert!(parse_str(&["--kernel", "Image", "--refresh-hz", "0"]).is_err());
        assert_eq!(
            [60, 75, 90, 120, 144, 165, 240].map(native_refresh),
            [60, 60, 60, 120, 120, 120, 240]
        );
    }

    #[test]
    fn every_option_is_applied_and_disks_keep_their_order() {
        let config = run(&[
            "--kernel",
            "k",
            "--initrd",
            "r",
            "--cmdline",
            "quiet",
            "--ram-mib",
            "512",
            "--vcpus",
            "2",
            "--ro-disk",
            "system.img",
            "--disk",
            "userdata.img",
            "--bootconfig",
            "androidboot.hardware=emu",
            "--serial",
            "--boot-timing",
            "--log-level",
            "debug",
            "--blocklist",
            "ads.txt",
            "--blocklist",
            "trackers.txt",
            "--allowlist",
            "required.txt",
            "--adb-port",
            "5600",
            "--allow-quic",
            "--host-loopback",
        ]);
        assert_eq!(
            config.net,
            Some(NetOptions {
                blocklists: vec!["ads.txt".into(), "trackers.txt".into()],
                allowlists: vec!["required.txt".into()],
                adb_port: Some(5600),
                allow_quic: true,
                host_loopback: true,
            })
        );
        assert_eq!(config.initrd, Some(PathBuf::from("r")));
        assert_eq!(
            (config.cmdline.as_str(), config.ram_bytes, config.vcpus),
            ("quiet", 512 * MIB, 2)
        );
        assert_eq!(
            config.disks,
            [
                DiskConfig {
                    path: "system.img".into(),
                    read_only: true
                },
                DiskConfig {
                    path: "userdata.img".into(),
                    read_only: false
                },
            ]
        );
        assert_eq!(
            config.bootconfig,
            [("androidboot.hardware".to_owned(), "emu".to_owned())]
        );
        assert!(config.serial);
        assert_eq!(config.boot_marker.as_deref(), Some(DEFAULT_BOOT_MARKER));
        assert_eq!(config.log_level, LevelFilter::Debug);
    }

    #[test]
    fn custom_boot_marker_implies_timing() {
        let config = run(&["--kernel", "k", "--serial", "--boot-marker", "Welcome"]);
        assert_eq!(config.boot_marker.as_deref(), Some("Welcome"));
    }

    #[test]
    fn bootconfig_value_may_contain_an_equals_sign() {
        let config = run(&["--kernel", "k", "--bootconfig", "a=b=c"]);
        assert_eq!(config.bootconfig, [("a".to_owned(), "b=c".to_owned())]);
    }

    #[test]
    fn network_can_be_removed_and_the_adb_forward_switched_off() {
        assert_eq!(run(&["--kernel", "k", "--no-net"]).net, None);
        let net = run(&["--kernel", "k", "--adb-port", "0"]).net.unwrap();
        assert_eq!(net.adb_port, None);
        assert!(!net.allow_quic && !net.host_loopback);
    }

    #[test]
    fn a_known_phone_is_taken_and_an_unknown_one_refused() {
        let android = run(&[
            "--kernel",
            "k",
            "--android",
            "i",
            "--phone",
            "galaxy-s26-ultra",
        ])
        .android
        .unwrap();
        let props = android.phone.unwrap();
        assert!(props.contains(&("ro.product.model", "SM-S948B")));
        // Android's own services find their hardware by these, and the fingerprint is made from
        // the brand; a phone never changes them.
        assert!(
            PHONES
                .iter()
                .flat_map(|(_, props)| props.iter())
                .all(|(key, _)| ![
                    "ro.hardware",
                    "ro.board.platform",
                    "ro.build.fingerprint",
                    "ro.product.brand"
                ]
                .contains(key))
        );
        assert!(
            run(&["--kernel", "k", "--android", "i"])
                .android
                .unwrap()
                .phone
                .is_none()
        );
        assert!(parse_str(&["--kernel", "k", "--android", "i", "--phone", "nokia"]).is_err());
    }

    #[test]
    fn gamepads_forces_that_many_guest_pads_within_the_limit() {
        let config = run(&["--kernel", "k", "--gamepads", "2"]);
        assert_eq!((config.gamepad, config.gamepads), (GamepadMode::Always, 2));
        for bad in ["0", "5", "two"] {
            let args = ["--kernel", "k", "--gamepads", bad];
            assert!(parse(args.map(OsString::from)).is_err());
        }
    }

    #[test]
    fn android_directory_gets_a_data_directory_and_a_data_partition_size() {
        let android = run(&["--kernel", "k", "--android", "images"])
            .android
            .unwrap();
        assert_eq!(android.images, PathBuf::from("images"));
        assert_eq!(android.data, PathBuf::from("images").join(DEFAULT_DATA_DIR));
        assert_eq!(
            Some(android.userdata_bytes),
            userdata_bytes(DEFAULT_USERDATA_GIB, false)
        );
        // 64 GB asked for: data plus system stays under 64e9, so Android shows 64 GB, not 128.
        let data = userdata_bytes(64, false).unwrap();
        assert!(data + 918_964 * 1024 <= 64 * DECIMAL_GB);
        assert!(data > 60 * DECIMAL_GB);
        assert_eq!(storage_gb(data, false), 64);
        // With a writable system Android counts the 8 GiB overlay as system: 128 GB asked for
        // still shows 128 GB, not 256.
        let data = userdata_bytes(128, true).unwrap();
        assert!(data + 8_386_560 * 1024 <= 128 * DECIMAL_GB);
        assert!(data > 115 * DECIMAL_GB);
        assert_eq!(storage_gb(data, true), 128);
        // A 64 GiB partition made by an older release is not what "64 GB" makes now.
        assert_ne!(storage_gb(64 << 30, false), 64);
        // Past the slider's old top: a 1 TB instance reads back as 1 TB.
        assert_eq!(storage_gb(userdata_bytes(1000, true).unwrap(), true), 1000);
        // The largest size the host's room holds, and none when even the smallest does not fit.
        let room = userdata_bytes(300, true).unwrap();
        assert_eq!(storage_gb_within(room, true), Some(300));
        assert_eq!(storage_gb_within(room - 1, true), Some(299));
        assert_eq!(storage_gb_within(0, false), None);
        let custom = run(&[
            "--kernel",
            "k",
            "--android",
            "images",
            "--data-dir",
            "mine",
            "--userdata-gib",
            "32",
        ]);
        let custom = custom.android.unwrap();
        assert_eq!(
            (custom.data, custom.userdata_bytes),
            (PathBuf::from("mine"), userdata_bytes(32, false).unwrap())
        );
    }

    #[test]
    fn display_size_is_parsed_and_can_be_switched_off() {
        assert_eq!(run(&["--kernel", "k"]).display, Some(DEFAULT_DISPLAY));
        assert_eq!(
            run(&["--kernel", "k", "--display", "1920x1080"]).display,
            Some((1920, 1080))
        );
        assert_eq!(run(&["--kernel", "k", "--no-display"]).display, None);
    }

    #[test]
    fn ctl_takes_a_socket_and_joins_the_rest_into_one_command() {
        assert_eq!(
            parse_str(&["ctl", "/tmp/proteus.sock", "tap", "10", "20"]).unwrap(),
            Parsed::Ctl {
                socket: PathBuf::from("/tmp/proteus.sock"),
                command: "tap 10 20".to_owned(),
            }
        );
        assert!(parse_str(&["ctl"]).is_err());
        assert!(parse_str(&["ctl", "/tmp/proteus.sock"]).is_err());
        assert_eq!(
            run(&["--kernel", "k", "--ctl", "s"]).ctl,
            Some(PathBuf::from("s"))
        );
    }

    #[test]
    fn instance_subcommands_and_sync_targets_are_read() {
        let instance = |args: &[&str]| match parse_str(args).unwrap() {
            Parsed::Instance(command) => command,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            instance(&["instance", "create", "a", "--kernel", "k"]),
            InstanceCommand::Create {
                name: "a".to_owned(),
                args: vec!["--kernel".to_owned(), "k".to_owned()],
            }
        );
        assert_eq!(
            instance(&["instance", "start", "a", "--headless"]),
            InstanceCommand::Start {
                name: "a".to_owned(),
                extra: vec!["--headless".into()],
            }
        );
        assert_eq!(instance(&["instance", "list"]), InstanceCommand::List);
        assert_eq!(
            instance(&["instance", "back", "a", "3"]),
            InstanceCommand::Back {
                name: "a".to_owned(),
                point: 3,
            }
        );
        assert_eq!(
            instance(&["instance", "drop", "a", "3", "--yes"]),
            InstanceCommand::Drop {
                name: "a".to_owned(),
                point: 3,
                confirmed: true,
            }
        );
        for wrong in [&["back", "a"][..], &["back", "a", "x"], &["save", "a", "1"]] {
            let mut args = vec!["instance"];
            args.extend(wrong);
            assert!(parse_str(&args).is_err(), "{wrong:?}");
        }
        assert_eq!(
            instance(&["instance", "clone", "a", "b"]),
            InstanceCommand::Clone {
                from: "a".to_owned(),
                to: "b".to_owned()
            }
        );
        assert_eq!(
            instance(&["instance", "rm", "a", "--yes"]),
            InstanceCommand::Remove {
                name: "a".to_owned(),
                confirmed: true,
            }
        );
        for wrong in [
            &["instance"][..],
            &["instance", "create", "a"],
            &["instance", "rm", "a", "now"],
            &["instance", "list", "x"],
            &["instance", "eat", "a"],
        ] {
            assert!(parse_str(wrong).is_err(), "{wrong:?}");
        }
        let synced = run(&["--kernel", "k", "--sync", "b", "--sync", "/tmp/c.sock"]);
        assert_eq!(
            synced.sync,
            [PathBuf::from("b"), PathBuf::from("/tmp/c.sock")]
        );
    }

    #[test]
    fn no_arguments_open_the_launcher() {
        assert_eq!(parse_str(&[]).unwrap(), Parsed::Launcher);
    }

    #[test]
    fn help_wins() {
        assert_eq!(parse_str(&["--help"]).unwrap(), Parsed::Help);
    }

    #[test]
    fn invalid_command_lines_are_refused() {
        let cases: &[&[&str]] = &[
            &["--initrd", "r"],
            &["--kernel"],
            &["--kernel", "k", "--vcpus", "0"],
            &["--kernel", "k", "--vcpus", "two"],
            &["--kernel", "k", "--ram-mib", "0"],
            &["--kernel", "k", "--ram-mib", "99999999999999999999"],
            &["--kernel", "k", "--ram-mib", "17592186044416"],
            &["--kernel", "k", "--bootconfig", "novalue"],
            &["--kernel", "k", "--log-level", "loud"],
            &["--kernel", "k", "--boot-timing"],
            &["--kernel", "k", "--frobnicate"],
            &["--kernel", "k", "--display", "1920"],
            &["--kernel", "k", "--display", "0x1080"],
            &["--kernel", "k", "--display", "widexhigh"],
            &["--kernel", "k", "--android", "images", "--initrd", "r"],
            &["--kernel", "k", "--data-dir", "mine"],
            &[
                "--kernel",
                "k",
                "--android",
                "images",
                "--userdata-gib",
                "0",
            ],
            &["--kernel", "k", "--adb-port", "70000"],
            &["--kernel", "k", "--adb-port", "adb"],
            &["--kernel", "k", "stray"],
        ];
        for args in cases {
            assert!(parse_str(args).is_err(), "{args:?} should be refused");
        }
    }
}

/// The look of the emulator's windows: colours (RGB), corner radii, gaps and sizes, in points.
/// They follow the Hesperides design system (1.2), its Obsidian theme: colours are its tokens
/// (tokens.json), and the mixes it writes as `color-mix(in oklab, …)` computed to sRGB.
pub mod style {
    /// One theme's colours: grounds, hairlines, text, gold, the primary action, status, and the
    /// tops and feet of the depth gradients. RGB, except the two edge tints (RGBA).
    pub struct Palette {
        pub bg_sunken: [u8; 3],
        pub surface: [u8; 3],
        pub surface_raised: [u8; 3],
        pub surface_overlay: [u8; 3],
        pub line_faint: [u8; 3],
        pub line: [u8; 3],
        pub line_strong: [u8; 3],
        /// The lit upper edge and the shaded lower edge of raised things.
        pub line_highlight: [u8; 4],
        pub line_shade: [u8; 4],
        pub ink: [u8; 3],
        pub ink_muted: [u8; 3],
        pub ink_subtle: [u8; 3],
        /// Gold as text and rules, its hover, and the tinted ground of a selection.
        pub accent: [u8; 3],
        pub accent_strong: [u8; 3],
        pub accent_soft: [u8; 3],
        /// Selected text, a selected row in a list, and a slider's run up to its thumb.
        pub selection: [u8; 3],
        /// The primary action's fill, its hover and the label on it.
        pub action: [u8; 3],
        pub action_hover: [u8; 3],
        pub on_action: [u8; 3],
        /// Patina for good, cinnabar for removal.
        pub success: [u8; 3],
        pub danger: [u8; 3],
        pub danger_soft: [u8; 3],
        pub on_danger: [u8; 3],
        /// A quiet removal's edge: 55% cinnabar into the control edge.
        pub danger_edge: [u8; 3],
        /// A button under the pointer: 12% gold into the raised surface.
        pub button_hover: [u8; 3],
        /// A quiet control under the pointer: 7% ink into the surface.
        pub veil: [u8; 3],
        /// The plinth lit from above (6% white), shaded at its foot (30% sunken ground), and a
        /// well's shaded floor (60% sunken ground).
        pub plinth_top: [u8; 3],
        pub plinth_foot: [u8; 3],
        pub well_top: [u8; 3],
        /// What shadows are cast in (black, or warm umber by day) and how strongly: a resting
        /// card, a floating menu or tooltip, a window or dialog.
        pub shadow: [u8; 3],
        pub shadow_alpha: [u8; 3],
    }

    /// Obsidian, the dark theme: the design system's tokens, with its oklab mixes computed.
    pub const OBSIDIAN: Palette = Palette {
        bg_sunken: [0x06, 0x06, 0x05],
        surface: [0x11, 0x10, 0x0e],
        surface_raised: [0x18, 0x16, 0x13],
        surface_overlay: [0x21, 0x1e, 0x1a],
        line_faint: [0x22, 0x1f, 0x1b],
        line: [0x34, 0x30, 0x2a],
        line_strong: [0x7a, 0x72, 0x66],
        line_highlight: [0xff, 0xff, 0xff, 0x14],
        line_shade: [0x00, 0x00, 0x00, 0x99],
        ink: [0xf2, 0xec, 0xdf],
        ink_muted: [0xb5, 0xac, 0x9c],
        ink_subtle: [0x8f, 0x87, 0x78],
        accent: [0xdc, 0xc0, 0x86],
        accent_strong: [0xea, 0xd6, 0xa8],
        accent_soft: [0x2a, 0x21, 0x15],
        selection: [0x5a, 0x46, 0x28],
        action: [0xd8, 0xbc, 0x85],
        action_hover: [0xe7, 0xd1, 0xa3],
        on_action: [0x15, 0x11, 0x0b],
        success: [0x8f, 0xc7, 0xb3],
        danger: [0xeb, 0x9a, 0x84],
        danger_soft: [0x2b, 0x13, 0x0d],
        on_danger: [0x1a, 0x0a, 0x06],
        danger_edge: [0xb8, 0x88, 0x77],
        button_hover: [0x2c, 0x27, 0x1f],
        veil: [0x1d, 0x1c, 0x19],
        plinth_top: [0x23, 0x21, 0x1e],
        plinth_foot: [0x12, 0x11, 0x0e],
        well_top: [0x0d, 0x0c, 0x0a],
        shadow: [0x00, 0x00, 0x00],
        shadow_alpha: [0x99, 0xb3, 0xcc],
    };

    /// Ivory, its daylight twin, used when the system is in light mode.
    pub const IVORY: Palette = Palette {
        bg_sunken: [0xe9, 0xe0, 0xcf],
        surface: [0xf9, 0xf5, 0xec],
        surface_raised: [0xfd, 0xfb, 0xf6],
        surface_overlay: [0xfd, 0xfb, 0xf6],
        line_faint: [0xe4, 0xdb, 0xcb],
        line: [0xd2, 0xc6, 0xb1],
        line_strong: [0x8a, 0x80, 0x70],
        line_highlight: [0xff, 0xff, 0xff, 0xcc],
        line_shade: [0x3a, 0x2c, 0x14, 0x1f],
        ink: [0x17, 0x14, 0x0f],
        ink_muted: [0x57, 0x4f, 0x43],
        ink_subtle: [0x6e, 0x65, 0x58],
        accent: [0x7c, 0x5e, 0x2b],
        accent_strong: [0x5f, 0x47, 0x20],
        accent_soft: [0xef, 0xe2, 0xc4],
        selection: [0xea, 0xd6, 0xa8],
        action: [0x0b, 0x0a, 0x09],
        action_hover: [0x2a, 0x26, 0x21],
        on_action: [0xf4, 0xe9, 0xcf],
        success: [0x2a, 0x65, 0x53],
        danger: [0x95, 0x35, 0x22],
        danger_soft: [0xf6, 0xdf, 0xd6],
        on_danger: [0xfd, 0xfb, 0xf6],
        danger_edge: [0x93, 0x5a, 0x47],
        button_hover: [0xed, 0xe7, 0xdd],
        veil: [0xe7, 0xe3, 0xda],
        plinth_top: [0xfd, 0xfb, 0xf7],
        plinth_foot: [0xf7, 0xf3, 0xea],
        well_top: [0xf1, 0xeb, 0xdf],
        shadow: [0x3a, 0x2c, 0x14],
        shadow_alpha: [0x26, 0x33, 0x40],
    };

    /// Where the plinth's middle stop sits, down its height.
    pub const PLINTH_MIDDLE: f32 = 0.48;
    /// Shadows as egui draws them (offset, blur, spread): a resting card, a floating menu or
    /// tooltip, a window or dialog. Their strength is the palette's.
    pub const SHADOW_REST: ([i8; 2], u8, u8) = ([0, 2], 6, 0);
    pub const SHADOW_FLOAT: ([i8; 2], u8, u8) = ([0, 8], 22, 0);
    pub const SHADOW_WINDOW: ([i8; 2], u8, u8) = ([0, 18], 44, 0);
    pub const STROKE: f32 = 1.0;
    /// The keyboard focus ring and the text cursor (border-focus).
    pub const FOCUS_STROKE: f32 = 2.0;
    /// Corners: controls (radius-xs), cards and menus (radius-sm), windows (radius-md).
    pub const RADIUS: u8 = 2;
    pub const CARD_RADIUS: u8 = 3;
    pub const WINDOW_RADIUS: u8 = 6;
    pub const CARD_PAD: i8 = 12;
    pub const GAP: f32 = 8.0;
    pub const SECTION_GAP: f32 = 10.0;
    pub const BUTTON_PAD_X: f32 = 12.0;
    pub const BUTTON_PAD_Y: f32 = 6.0;
    pub const ROW_HEIGHT: f32 = 30.0;
    pub const SLIDER_WIDTH: f32 = 140.0;
    pub const LABEL_WIDTH: f32 = 96.0;
    pub const CHOOSE_WIDTH: f32 = 100.0;
    /// Type: Cormorant Garamond for headings (never below 20), Jost for the interface, Jost
    /// Medium for buttons, DM Mono for figures, Cinzel for inscriptions.
    pub const HEADING_SIZE: f32 = 22.0;
    pub const SECTION_TITLE_SIZE: f32 = 20.0;
    /// An empty state's or a dialog's heading.
    pub const DISPLAY_SIZE: f32 = 28.0;
    /// A dialog: its width and the room inside its edge.
    pub const DIALOG_WIDTH: f32 = 420.0;
    /// The most of the restore point dialog its list takes before it scrolls.
    pub const POINT_LIST_HEIGHT: f32 = 240.0;
    pub const DIALOG_PAD: i8 = 24;
    /// The starting screen: the coin's and the loader's size, and how tall coin, words and loader
    /// stand together.
    pub const STARTING_LOGO_SIZE: f32 = 96.0;
    pub const SPINNER_SIZE: f32 = 28.0;
    pub const STARTING_HEIGHT: f32 = 190.0;
    /// How dark the last picture goes while paused, out of 255.
    pub const PAUSED_DIM: u8 = 170;
    /// An empty list: the size of the drawing in its niche.
    pub const EMPTY_ICON_SIZE: f32 = 40.0;
    /// The column of section names beside an instance's settings in the launcher.
    pub const SECTION_NAV_WIDTH: f32 = 196.0;
    /// An instance's card: the launcher lays them two to a row.
    pub const CARDS_PER_ROW: usize = 2;
    /// Frames a review render runs before it is taken (`style::review`).
    pub const REVIEW_FRAMES: usize = 4;
    pub const BODY_SIZE: f32 = 14.0;
    pub const BUTTON_SIZE: f32 = 13.0;
    pub const SMALL_SIZE: f32 = 12.0;
    pub const MONO_SIZE: f32 = 12.5;
    pub const INSCRIPTION_SIZE: f32 = 11.0;
    /// Icons are drawn on a 24-unit grid with a 1.25 stroke, 1.6 at 16 points and below.
    pub const ICON_GRID: f32 = 24.0;
    pub const ICON_STROKE: f32 = 1.25;
    pub const ICON_STROKE_SMALL: f32 = 1.6;
    pub const ICON_SMALL: f32 = 16.0;
    pub const ICON_SIZE: f32 = 20.0;
    /// The toolbar's device keys: three to a row (each group has three at most), this tall, this
    /// far apart.
    pub const TOOLS_PER_ROW: usize = 3;
    pub const TOOL_HEIGHT: f32 = 36.0;
    pub const TOOL_GAP: f32 = 2.0;
    /// A panel's row in the toolbar: icon, then its name.
    pub const NAV_HEIGHT: f32 = 32.0;
    /// The 2 points of gold at the left of the panel that is open.
    pub const NAV_MARKER: f32 = 2.0;
    /// The toolbar's two columns: Android's keys beside the picture, the panel dock outside them.
    /// Together they are `TOOLBAR_WIDTH` wide, so the window's fit does not change.
    pub const RAIL_WIDTH: f32 = 56.0;
    /// A dock button: square, icon only.
    pub const DOCK_BUTTON: f32 = 40.0;
    /// A status badge: its height, the dot in it, and how strong its tinted ground is.
    pub const BADGE_HEIGHT: f32 = 20.0;
    pub const BADGE_DOT: f32 = 3.0;
    pub const BADGE_PAD: f32 = 8.0;
    pub const BADGE_GROUND: f32 = 0.16;
    /// A small square icon button (settings, more) on a card or in a header.
    pub const ICON_BUTTON: f32 = 30.0;
    /// The launcher's header: the coin's size and the search field's width.
    pub const MARK_SIZE: f32 = 30.0;
    /// The one-press setup: how wide its card is at most, and its one button.
    pub const SETUP_WIDTH: f32 = 520.0;
    pub const SETUP_BUTTON: [f32; 2] = [240.0, 48.0];
    pub const SEARCH_WIDTH: f32 = 320.0;
    /// The launcher's page: room around it, its large heading, and the aside's width.
    pub const PAGE_PAD: f32 = 28.0;
    pub const PAGE_TITLE_SIZE: f32 = 34.0;
    pub const ASIDE_WIDTH: f32 = 300.0;
    /// An instance card: narrowest it gets in the grid, the arched niche on top and the drawing
    /// standing in it.
    pub const CARD_MIN_WIDTH: f32 = 240.0;
    pub const NICHE_HEIGHT: f32 = 132.0;
    pub const NICHE_ICON: f32 = 64.0;
    /// The dashed New instance tile: its dash and the gap between dashes.
    pub const DASH: f32 = 6.0;
    pub const DASH_GAP: f32 = 4.0;
    /// The instance list: one row's height.
    pub const LIST_ROW_HEIGHT: f32 = 36.0;
    /// Settings cards: two columns once the page is this wide.
    pub const TWO_COLUMNS_FROM: f32 = 820.0;
    /// A panel's heading in the emulator window.
    pub const PANEL_TITLE_SIZE: f32 = 24.0;
}

/// A window side this small or smaller means it is minimized or collapsed; such a size is not
/// worth remembering.
pub const MIN_REMEMBERED_SIDE: f64 = 50.0;
