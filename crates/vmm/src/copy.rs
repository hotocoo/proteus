//! Every message the `proteus` binary can show. Code refers to these by name.
// On a host that has no hypervisor backend yet, the machine is not built and its messages go unused.
#![cfg_attr(not(host_board), allow(dead_code))]

use std::fmt::Display;
use std::path::Path;
use std::time::Duration;

pub const HELP: &str = "\
proteus: lightweight Android emulator

Usage: proteus --kernel <file> [options]
       proteus ctl <socket or instance> <command>
       proteus update                (install the newest release)
       proteus instance create <name> <options>   Make a named instance that starts with these options
       proteus instance start <name> [<options>]  Start it, with its own data, socket and adb port
       proteus instance list                      Name each instance, and say which are running
       proteus instance rm <name> [--yes]         Delete an instance and its Android data, for good
       proteus instance clone <from> <to>         Copy a stopped instance: apps, logins and settings
       proteus instance save <name>               Save a restore point of a stopped instance
       proteus instance points <name>             Name its restore points
       proteus instance back <name> <point>       Go back to one; how it is now is saved first
       proteus instance drop <name> <point> [--yes]  Delete one, for good

  --kernel <file>         Uncompressed kernel image (required)
  --initrd <file>         Ramdisk (uncompressed or kernel-supported cpio)
  --android <dir>         Boot Android from a directory of AOSP virtual-device images
                          (init_boot.img, vendor_boot.img, super.img, vbmeta*.img)
  --data-dir <dir>        Where this Android instance keeps its data (default: <dir>/proteus-data)
  --userdata-gib <n>      Storage, in GB as Android shows it: the size the data is made with,
                          or grown to (apps and data kept)
  --cmdline <text>        Kernel command line
  --ram-mib <n>           Guest RAM in MiB
  --vcpus <n>             Number of virtual CPUs
  --disk <file>           Attach a read-write raw disk image (repeatable, in slot order)
  --ro-disk <file>        Attach a read-only raw disk image (repeatable, in slot order)
  --bootconfig <k=v>      Add a bootconfig parameter, such as androidboot.hardware=emu (repeatable)
  --serial                Attach the debug serial console to this terminal
  --display <WxH>         Size of the guest display in pixels (default 720x1280, a phone held upright)
  --refresh-hz <n>        Frames per second the display runs at: native (default: the fastest
                          multiple of 60 this screen shows), or 60, 90, 120, 144
  --writable-system       Give this Android its own writable copy of the system partitions, made
                          once in its data folder (for Google apps); otherwise they are read-only
  --phone <name>          Have Android report itself as this phone (galaxy-s26-ultra), so games
                          that only offer their fastest frame rates on phones they know offer them
  --fast-response         Show each frame as soon as this screen can, rather than at an even pace:
                          about a refresh sooner, with movement less smooth (Mac)
  --screen-shape <shape>  Shape the window keeps when resized: free (default), 16:9, 18:9, 19:9,
                          19.5:9 or 20:9
  --no-display            Give the guest no display device
  --headless              Open no window; the display can still be captured
  --keymap <file>         Keys and mouse movements that stand for touches (see the README)
  --keymap-dir <dir>      Key maps named <package>.toml (and default.toml) for the app in front
  --frame-dump <file>     Keep a PNG of the guest display in this file, refreshed about once a second
  --ctl <socket>          Listen on this local socket for `proteus ctl` commands
  --logcat <file>         Write Android's system log to this file
  --no-sound              Give the guest no sound card
  --mute                  Keep the sound card but play nothing on this machine
  --microphone            Let Android record from this machine's microphone
  --wait-for-shaders      With --gpu: hold each frame until the GPU pipelines it needs are built,
                          rather than show new things a few frames late (stutters where a game
                          shows something for the first time)
  --gpu                   Draw with this machine's GPU (gfxstream over Vulkan) if this build has it
                          and a Vulkan driver works; otherwise the guest draws in software
  --gamepad               Give the guest a gamepad even with no host pad plugged in
  --gamepads <n>          Give the guest n gamepads (1 to 4) even with fewer host pads plugged in
  --no-gamepad            No gamepad, even with a host pad plugged in
  --sync <socket or instance>  Send this instance's touches, keys and pad moves to another
                          one as well (repeatable), moved to its window's shape
  --no-net                Give the guest no network device
  --blocklist <file>      Block the domains in this list: trackers, ads (repeatable)
  --allowlist <file>      Keep these domains reachable even if a blocklist names them (repeatable)
  --adb-port <n>          Loopback port for adb (default 5555, 0 turns the forward off)
  --allow-quic            Let QUIC (UDP 443) through; by default it is dropped so TLS is used
  --host-loopback         Let the guest reach this machine's localhost at 10.0.2.2
  --boot-timing           Report the time from start to the guest's first-stage init
  --boot-marker <text>    Console text that marks the end of boot for --boot-timing
  --log-level <level>     off, error, warn, info, debug or trace
  --help                  Show this text

`proteus ctl <socket> <command>` drives a running instance that was started with --ctl:
  tap <x> <y>                            Touch the screen briefly at a pixel
  swipe <x1> <y1> <x2> <y2> [<ms>]       Drag a finger from one pixel to another
  touch <finger> <x> <y>                 Put a finger down, or move it (fingers 0 to 9)
  lift <finger>                          Take that finger off the screen
  key <code> [down|up]                   Press a key by its Linux key code
  pad [<n>] <control> <value>            Move a control of gamepad n (1 to 4, default 1):
                                         a b x y l1 r1 l2 r2 select
                                         start mode thumbl thumbr (down/up), sticks lx ly rx ry
                                         (-1 to 1), triggers lt rt (0 to 1), hatx haty (-1 0 1)
  screenshot <file>                      Save what the display shows as a PNG
  screenrecord <file> [<seconds>]        Record the screen as MP4, up to 180 seconds
  video <file> | video stop              Record the screen with sound (Mac only)
  replay on|off                          Keep the last 30 seconds (Mac only)
  clip <file>                            Save the last 30 seconds (Mac only)
  install <file or folder>               Install an APK, a folder of split APKs, or an
                                         .apks/.xapk archive with its OBB files
  add <file or folder>                   As dropping it on the window: an app is installed,
                                         another file goes to Android's Download folder.
                                         Several at once: separate them with tabs
  push <file> <guest path>               Copy a file into Android, such as /data/local/tmp/x
  location <lat> <lon> [<metres>]        Put the device at this position on Earth
  location <map link>                    The same, from a geo: or map link with coordinates
  walk <degrees> <km/h> | walk stop      Walk from there, degrees clockwise from north
  route <gpx file> [<km/h>]              Follow a GPX track or route (default 5 km/h)
  rotate <x> <y> <z>                     Turn the device, in degrees about its three axes;
                                         0 0 0 is upright, -90 0 0 is flat on a table
  shake                                  Shake the device
  shell <command>                        Run a command in Android's shell and print what it
                                         printed, such as `am force-stop <package>`
  window-screenshot <file>               Save what the window shows, controls included, as a PNG
  window-click <x> <y>                   Click the window at a point, in points from its top left
  window-resize <w> <h>                  Resize the window, in points, as dragging its edge would
  window-fullscreen                      Full screen (Game Mode on a Mac) or back to a window
  window-quit                            Quit as the system's own Quit does (Cmd+Q on a Mac)
  window-scroll <x> <y> <lines>          Turn the mouse wheel there (negative scrolls down)
  shutdown                               Shut Android down, then turn the machine off
  pause                                  Freeze Android; it uses no processor until resumed
  resume                                 Continue a paused Android where it was
  stop                                   Turn the machine off at once, like pulling the plug
  record <file>                          Record the touches and keys that follow as a macro
  record-stop                            End the recording and write the file
  run <file> [<times>]                   Play a macro: a file of these commands, one per line,
                                         with `wait <ms>` for pauses and `#` for comments
  cancel                                 Stop the macro that is playing";

pub const USAGE_HINT: &str = "run `proteus --help` for usage";

pub fn fatal(err: &dyn Display) -> String {
    format!("proteus: {err}")
}

#[cfg(windows)]
pub fn launcher_failed(why: &dyn Display) -> String {
    format!("Proteus could not open its window. Updating the graphics driver may help.\n\n{why}")
}

pub fn boot_time(elapsed: Duration) -> String {
    format!("proteus: boot marker seen after {} ms", elapsed.as_millis())
}

pub const BOOT_MARKER_NOT_SEEN: &str = "proteus: boot marker was never seen on the console";

pub fn bad_argument(err: &dyn Display) -> String {
    format!("command line: {err}")
}

pub fn unexpected_argument(arg: &str) -> String {
    format!("unexpected argument `{arg}`")
}

pub fn bad_number(option: &str) -> String {
    format!("--{option} needs a positive whole number")
}

pub const MISSING_KERNEL: &str = if cfg!(target_arch = "x86_64") {
    "--kernel is required (with --android it can be left out when kernel-x86_64 is beside proteus)"
} else {
    "--kernel is required (with --android it can be left out when kernel-arm64 is beside proteus)"
};
pub const BAD_BOOTCONFIG: &str = "--bootconfig needs the form key=value";
pub const ANDROID_WITH_INITRD: &str =
    "--android brings its own ramdisk; do not pass --initrd with it";
pub fn unknown_phone(name: &str) -> String {
    let known: Vec<&str> = crate::config::PHONES
        .iter()
        .map(|(name, _)| *name)
        .collect();
    format!(
        "--phone {name}: not a phone this emulator knows; it knows {}",
        known.join(", ")
    )
}
pub const DATA_DIR_NEEDS_ANDROID: &str = "--data-dir only applies with --android";
pub const LOGCAT_NEEDS_ANDROID: &str = "--logcat only applies with --android";
pub const BAD_DISPLAY: &str = "--display needs a size such as 720x1280";
pub fn refresh_too_fast(most: u32) -> String {
    format!("--refresh-hz is too fast for this display size; at most {most}")
}
pub const BAD_ADB_PORT: &str = "--adb-port needs a port number from 0 to 65535";
/// The monitor was moved to a refresh rate whole frames fit, for fullscreen.
#[cfg(target_os = "macos")]
pub fn refresh_matched(hz: f64) -> String {
    format!("fullscreen: monitor runs at {hz:.0} Hz while fullscreen, so frames move evenly")
}
pub const BAD_LOG_LEVEL: &str = "--log-level needs one of off, error, warn, info, debug, trace";
pub const BOOT_MARKER_NEEDS_SERIAL: &str =
    "--boot-timing needs --serial, because the marker is read from the console";

pub fn places_unreadable(path: &Path, moved_to: &Path, err: &dyn Display) -> String {
    format!(
        "saved places in {} do not read ({err}); moved to {} to fix by hand",
        path.display(),
        moved_to.display()
    )
}

pub fn file(path: &Path, err: &dyn Display) -> String {
    format!("{}: {err}", path.display())
}

pub fn hypervisor(err: &dyn Display) -> String {
    format!("hypervisor: {err}")
}

pub fn board(err: &dyn Display) -> String {
    format!("board setup: {err}")
}

pub fn device(err: &dyn Display) -> String {
    format!("device setup: {err}")
}

pub fn thread(err: &dyn Display) -> String {
    format!("could not start a thread: {err}")
}

#[cfg(target_os = "macos")]
pub const HOST_RAM_THREAD: &str = "host-ram";
#[cfg(target_os = "macos")]
pub fn ram_alias_failed(kr: i32) -> String {
    format!(
        "could not keep a second mapping of guest memory (kern_return {kr}); Activity Monitor will count shared guest pages twice"
    )
}
#[cfg(target_os = "macos")]
pub fn ram_refresh_failed(kr: i32) -> String {
    format!("could not refresh the program's view of guest memory (kern_return {kr})")
}
#[cfg(target_os = "macos")]
pub fn ram_refresh_thread_failed(err: &std::io::Error) -> String {
    format!("could not start the guest memory refresh thread: {err}")
}
#[cfg(target_os = "macos")]
pub fn ram_release_failed(err: &dyn Display) -> String {
    format!("could not give freed guest memory back to macOS: {err}")
}

pub fn irq_failed(line: u32, err: &dyn Display) -> String {
    format!("interrupt line {line}: {err}")
}

pub fn vcpu_stopped(index: u32, err: &dyn Display) -> String {
    format!("vCPU {index} stopped: {err}")
}

#[cfg(not(host_board))]
pub const HOST_UNSUPPORTED: &str = "this build has no hypervisor backend for this host";
pub const BOOTCONFIG_NEEDS_INITRD: &str =
    "--bootconfig needs --initrd, because the kernel reads it from the end of the ramdisk";
pub const TOO_MANY_VCPUS: &str = "more vCPUs requested than the host or the board supports";
pub const TOO_MANY_DISKS: &str = "more disks than the board has disk slots (three)";
#[cfg(target_arch = "aarch64")]
pub const GIC_GEOMETRY: &str =
    "the host's interrupt controller does not fit the board's address map";
#[cfg(target_arch = "aarch64")]
pub const NO_ENTROPY: &str = "the host gave no random bytes to seed the guest";
pub const RAM_UNMAPPABLE: &str = "guest RAM could not be mapped";
pub const UNKNOWN_EXIT: &str = "the hypervisor reported an exit this build does not know";
#[cfg(feature = "gpu")]
pub const MACHINE_GONE: &str = "the machine has ended";
pub const VCPU_PANICKED: &str = "a vCPU thread panicked";

pub const VCPU_THREAD_PREFIX: &str = "vcpu";
pub const SERIAL_INPUT_THREAD: &str = "serial-in";
pub const POWER_THREAD: &str = "power";
pub const MACHINE_THREAD: &str = "machine";
pub fn keymap_unknown_key(name: &str) -> String {
    format!("key map: there is no key called `{name}`")
}

pub fn keymap_key_twice(name: &str) -> String {
    format!("key map: `{name}` is used more than once")
}

pub fn keymap_off_screen(x: impl std::fmt::Display, y: impl std::fmt::Display) -> String {
    format!("key map: position {x}, {y} is not on the guest's screen")
}

pub fn window_sizes_not_saved(why: &std::io::Error) -> String {
    format!("the window's size could not be kept for next time: {why}")
}

pub fn keymap_presets_added(copied: usize, dir: &std::path::Path) -> String {
    format!(
        "key maps: {copied} game preset(s) added to {}",
        dir.display()
    )
}

pub fn keymap_presets_failed(why: &std::io::Error) -> String {
    format!("key maps: the game presets could not be added: {why}")
}

pub fn keymap_bad_size(width: i64, height: i64) -> String {
    format!("key map: {width}x{height} is not a screen size")
}

pub fn keymap_circle_off_screen(x: u32, y: u32, radius: u32) -> String {
    format!(
        "key map: a circle of radius {radius} around {x}, {y} does not fit on the guest's screen"
    )
}

pub const KEYMAP_TOO_MANY: &str =
    "key map: more touches than the touchscreen has fingers for (eight)";
pub fn keymap_bad_tilt(max: i16) -> String {
    format!("key map: a tilt angle is from 1 to {max} degrees")
}
pub fn keymap_bad_speed(max: f64) -> String {
    format!("key map: a walk speed is from 1 to {max} km/h")
}
pub const KEYMAP_BAD_ZOOM: &str =
    "key map: zoom needs a step above zero and smaller than its spread";
pub fn keymap_bad_repeat(max: u32) -> String {
    format!("key map: repeat has to be between 1 and {max} times a second")
}
pub fn keymap_bad_swipe(max: u32) -> String {
    format!("key map: a swipe's ms has to be between 1 and {max}")
}
pub const KEYMAP_PAD_TOGGLE: &str = "key map: `toggle` cannot be a gamepad button";
pub const KEYMAP_STICK_TWICE: &str =
    "key map: a stick is either four keys or a gamepad's stick (`pad`), not both";
pub const KEYMAP_PLAIN_TAP_ONLY: &str =
    "key map: a tap that repeats or stays down cannot have `then` or `pointer`";
pub const KEYMAP_BAD_REACH: &str = "key map: reach has to be above zero";
pub const KEYMAP_BAD_SENSITIVITY: &str = "key map: sensitivity has to be a number above zero";
pub const KEYMAP_NEEDS_WINDOW: &str =
    "key maps need a window; do not combine them with --headless or --no-display";
pub const KEYMAP_TWO_SOURCES: &str = "give --keymap or --keymap-dir, not both";
pub const FOREGROUND_THREAD: &str = "foreground app";
pub const KEYMAP_THEN_THREAD: &str = "key map menu taps";
/// Why the process keeps macOS from napping it (shown by `pmset -g assertions`).
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const VM_ACTIVITY_REASON: &std::ffi::CStr = c"Running an Android guest";
pub const ORIENTATION_THREAD: &str = "orientation";
pub const SETUP_THREAD: &str = "android setup";
pub const AUDIO_HAL_NOT_FIXED: &str = "this Android image has another audio service than the one \
    the recording fix is made for: recordings will have gaps";
pub const AUDIO_HAL_NOT_REPLACED: &str = "the recording fix did not take, so Android's own audio \
    service is kept: recordings will have gaps";

pub fn setup_failed(err: &dyn Display) -> String {
    format!("could not finish setting Android up: {err}")
}

pub const DRIVER_NOT_FIXED: &str = "this Android image's graphics driver is not the build Proteus's \
     fixes are made for, so they are left off: games may run out of files or crash";

pub const DRIVER_FIX_FAILED: &str = "the graphics driver's fixes could not be put in place for this \
     start: games may run out of files or crash; restart the instance";

pub fn bundled_installed(name: &str) -> String {
    format!("proteus: installed {name}")
}

pub fn keymap_switched(package: &str, path: Option<&Path>) -> String {
    match path {
        Some(path) => format!("{package} is in front: key map {}", path.display()),
        None => format!("{package} is in front: no key map"),
    }
}

pub fn keymap_refused(path: &Path, why: &dyn Display) -> String {
    format!("{}: {why}", path.display())
}

pub const AUDIO_THREAD: &str = "audio";
pub const AUDIO_OPENING_THREAD: &str = "audio-open";
pub const MIC_THREAD: &str = "mic";
pub const MIC_NO_DEVICE: &str = "this machine has no microphone";
pub const MIC_OPENED: &str = "microphone opened: the guest is recording";

pub fn mic_format(format: &dyn std::fmt::Display) -> String {
    format!("the microphone gives sound in an unsupported form: {format}")
}

pub fn mic_failed(why: &dyn std::fmt::Display) -> String {
    format!("no microphone, Android hears silence: {why}")
}

pub const AUDIO_NO_DEVICE: &str = "this machine has no sound output";
pub const AUDIO_OPENED: &str = "sound output opened: the guest has started playing";

pub fn audio_failed(err: &dyn Display) -> String {
    format!("sound output: {err}; the guest's sound may not be heard for now")
}
pub const WINDOW_TITLE: &str = "Proteus";
/// The title while the guest draws in software because the GPU renderer did not start, so that
/// a slow picture is never mistaken for a hung machine.
pub const WINDOW_TITLE_SOFTWARE: &str =
    "Proteus (software drawing: the GPU renderer did not start)";
/// Names egui keeps the window's parts by.
pub const GUEST_TEXTURE: &str = "guest";
pub const SHARED_FRAMES_ON: &str =
    "guest frames are read straight into GPU-visible memory, with no second copy";
pub const SHARED_FRAMES_OFF: &str =
    "the GPU cannot read the guest's frames where they are; each one is copied to it";

pub fn frame_rate(frames: u32, over: std::time::Duration) -> String {
    format!(
        "guest frames: {:.1} per second",
        f64::from(frames) / over.as_secs_f64()
    )
}

pub fn gpu_wait_failed(err: &dyn Display) -> String {
    format!("the window's GPU work did not finish: {err}")
}

pub fn window_touch(window_x: f64, window_y: f64, x: u32, y: u32) -> String {
    format!("window pixel {window_x:.0},{window_y:.0} touches guest pixel {x},{y}")
}
pub const LAUNCHER_TITLE: &str = "Proteus";
pub const LAUNCHER_HEADER_ID: &str = "launcher header";
pub const TOOLBAR_ID: &str = "toolbar";
pub const DOCK_ID: &str = "dock";
pub const SIDE_HEADER_ID: &str = "side header";
pub const FIGURES_ID: &str = "figures";
pub const TOOLBAR_HANDLE_ID: &str = "toolbar handle";
pub const PANEL_ID: &str = "panel";
pub const NEW_INSTANCE_ID: &str = "new instance";
pub const DELETE_ID: &str = "delete instance";
pub const DUPLICATE_ID: &str = "duplicate instance";
pub const POINTS_ID: &str = "restore points";
pub const COPYING_ID: &str = "copying";
pub const RESET_ID: &str = "factory reset";
pub const SAVE_BAR_ID: &str = "save bar";
pub const SECTIONS_ID: &str = "settings sections";
pub const STATUS_ID: &str = "status";
pub const ASIDE_ID: &str = "launcher aside";
pub const PAGES_ID: &str = "launcher pages";
pub const INSTANCE_TABLE_ID: &str = "instance table";

pub fn window_failed(err: &dyn Display) -> String {
    format!("the window could not be opened (use --headless to run without one): {err}")
}

pub fn window_grab_failed(err: &dyn Display) -> String {
    format!("the window could not keep the pointer for the key map: {err}")
}

pub fn window_input_dropped(why: &dyn Display) -> String {
    format!("input from the window was dropped: {why}")
}
pub const CONSOLE_INPUT_THREAD: &str = "console-in";
pub const REBOOTING: &str = "proteus: guest asked to restart; booting again";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const PACING_ON: &str = "proteus: frames are held to the display's refreshes";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const PACING_NO_CLOCK: &str =
    "proteus: the display's refresh clock did not start; frames are drawn as they come";
pub const RESET_LOOP: &str = "the guest keeps resetting right after it starts; giving up";
/// Prefix of the serial number each disk reports to the guest, followed by its slot.
pub const DISK_ID_PREFIX: &str = "emu-disk-";
/// Serial number the Android system disk reports to the guest.
pub const ANDROID_DISK_ID: &str = "proteus-android";
pub const FRAME_DUMP_THREAD: &str = "frame-dump";

/// Names the guest sees for its input devices.
pub const TOUCHSCREEN_NAME: &str = "emu touchscreen";
pub const KEYBOARD_NAME: &str = "proteus keyboard";
pub const GAMEPAD_NAME: &str = "proteus gamepad";

/// The name of guest gamepad `index`, counting from 0; the first keeps the plain name.
pub fn gamepad_name(index: usize) -> String {
    match index {
        0 => GAMEPAD_NAME.to_owned(),
        _ => format!("{GAMEPAD_NAME} {}", index + 1),
    }
}

/// The serial number that tells guest gamepad `index` apart from the others.
pub fn gamepad_serial(index: usize) -> String {
    match index {
        0 => INPUT_SERIAL.to_owned(),
        _ => format!("{INPUT_SERIAL}-{}", index + 1),
    }
}

pub fn bad_gamepads(most: usize) -> String {
    format!("--gamepads takes a number from 1 to {most}")
}
pub const GPU_NOT_BUILT: &str =
    "this build of Proteus has no GPU acceleration; the guest draws in software";
pub const GPU_ACCELERATED: &str = "proteus: the guest draws with this machine's GPU";
#[cfg(all(feature = "gpu", any(target_os = "linux", windows)))]
pub const GPU_ONLY_SOFTWARE: &str = "no graphics driver with Vulkan, only a software one";
pub const GPU_CHECK_HUNG: &str = "it did not start in time";
/// The title while the guest draws through a lesser bundled Vulkan driver (MoltenVK), whose
/// OpenGL ES stops below 3.1, so that a game refusing to start is not blamed on the game.
pub const WINDOW_TITLE_FALLBACK_DRIVER: &str =
    "Proteus (fallback GPU driver: games that need OpenGL ES 3.1 will not start)";

pub fn gpu_check_failed(failed: &dyn Display, last_said: &str) -> String {
    format!("{failed}: {last_said}")
}

/// The window's pop-up when the best GPU driver did not start and a lesser one did.
pub fn gpu_driver_fallback(driver: &str, why: &dyn Display) -> String {
    format!(
        "The main GPU driver did not start ({why}), so {driver} is used. It offers less than \
         OpenGL ES 3.1: games that need it (Wuthering Waves, for one) will say this device is \
         not supported. Restart Proteus to try the main driver again."
    )
}

pub fn gpu_driver_fallback_log(driver: &str, why: &dyn Display) -> String {
    format!("proteus: the main GPU driver did not start ({why}); using {driver}")
}

/// The window's pop-up when the GPU renderer did not start.
pub fn gpu_unavailable_short(why: &dyn Display) -> String {
    format!(
        "The GPU renderer did not start ({why}). Games will be very slow; restart to try again."
    )
}

pub fn gpu_unavailable(why: &dyn Display) -> String {
    format!("proteus: the GPU renderer does not work here ({why}); the guest draws in software")
}

pub const GAMEPAD_THREAD: &str = "gamepads";

pub fn gamepads_unavailable(err: &dyn Display) -> String {
    format!("host gamepads cannot be read: {err}")
}
pub const INPUT_SERIAL: &str = "0";

pub const SENSORS_THREAD: &str = "sensors";

pub fn sensor_request(request: &str) -> String {
    format!("sensor service asked: {}", request.trim_end())
}

pub const CTL_THREAD: &str = "ctl";
/// The control socket's answer to a command that worked.
pub const CTL_OK: &str = "ok";
pub const CTL_NO_WINDOW: &str = "this emulator has no window";
pub const CTL_WINDOW_SILENT: &str = "the window did not answer";
pub const CTL_WINDOW_OCCLUDED: &str = "the window is minimized or behind everything: bring it \
                                       forward and try again";
pub const CTL_NO_PICTURE: &str = "the window has nothing to show yet";
pub const CTL_NO_ADB: &str = "adb is not up yet (or was turned off with --adb-port 0)";
pub const CTL_LINE_TOO_LONG: &str = "the command line is longer than the control socket accepts";

pub fn ctl_shell_failed(err: &dyn Display) -> String {
    format!("the guest's shell did not answer: {err}")
}

/// The control socket's answer to a command that did not.
pub fn ctl_error(why: &dyn Display) -> String {
    format!("error: {why}")
}

pub fn ctl_accept_failed(err: &dyn Display) -> String {
    format!("control socket stopped accepting connections: {err}")
}

#[cfg(target_arch = "x86_64")]
pub const VIRTIO_MMIO_DEVICE_ARG: &str = "virtio_mmio.device=";

pub const CTL_PAUSED: &str = "Android is paused; resume it first";
pub fn clock_not_held(err: &impl std::fmt::Display) -> String {
    format!("could not stop the guest's clock: {err}")
}
pub const PAUSE_BOOTING: &str = "Android is still starting; try again in a moment";
pub const PAUSE_SHUTTING_DOWN: &str = "Android is shutting down";
pub const PAUSE_FAILED: &str = "Android could not be paused and keeps running";
pub const CLOCK_THREAD: &str = "clock";

pub fn clock_not_set(err: &std::io::Error) -> String {
    format!("could not set Android's clock after the pause: {err}")
}

pub const CTL_USAGE: &str =
    "unknown command; see `proteus --help` for the commands and their arguments";
pub const CTL_NO_TOUCHSCREEN: &str = "this instance has no touchscreen";
pub const CTL_NO_KEYBOARD: &str = "this instance has no keyboard";
pub const ADB_TOO_LARGE: &str = "adb message too large";
pub const ADB_GARBLED: &str = "Android's adb sent something that is not adb";
pub const ADB_WANTS_KEY: &str = "Android's adb asks for a key, which this emulator cannot give yet";
pub const ADB_COMMAND_REFUSED: &str = "Android's adb refused the command";
pub const ADB_NONE: &str = "this instance has no adb; it needs the network and an --adb-port";
pub const ADB_NOT_ANSWERING: &str =
    "Android's adb is not answering; wait until Android has started";
pub const INSTALL_BAD_ARCHIVE: &str = "not an APK, a directory of APKs or an archive of them";
pub const INSTALL_NOTHING: &str = "there is no APK there to install";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const RECORD_STOPPED_WORKING: &str = "the Mac's video encoder stopped working";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const RECORD_NO_SCREEN: &str = "this emulator has no screen to record";
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub const RECORD_MAC_ONLY: &str =
    "videos with sound need a Mac; use screenrecord (no sound, 3 minutes at most)";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const RECORD_ALREADY: &str = "already recording";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const RECORD_NOT_RECORDING: &str = "not recording";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const RECORD_NOTHING_SHOWN: &str = "Android has not shown anything yet";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const RECORD_NO_REPLAY: &str = "keeping the last 30 seconds is off (replay on)";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const RECORD_NOTHING: &str = "nothing was recorded, so there is no video";

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const RECORD_NOTHING_YET: &str = "nothing has been kept yet; try again in a moment";

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn record_failed(why: &str) -> String {
    format!("Recording stopped: {why}")
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn record_status(status: i32) -> String {
    format!("the sound could not be encoded (error {status})")
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn record_write_failed(path: &Path, err: &dyn Display) -> String {
    format!(
        "Recording stopped, what was saved is kept. {}: {err}",
        path.display()
    )
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn clip_write_failed(path: &Path, err: &dyn Display) -> String {
    format!("The video could not be saved. {}: {err}", path.display())
}

pub fn ctl_record_too_long(max: Duration) -> String {
    format!("a screen recording lasts at most {} seconds", max.as_secs())
}

pub fn ctl_record_failed(said: &str) -> String {
    format!("the screen could not be recorded: {said}")
}

pub const GUI_FILL_THREAD: &str = "window shape";

pub const ADD_NO_ADB: &str = "files cannot be added while this instance has no network";
/// What a file is saved as if its name leaves nothing usable.
pub const ADDED_UNNAMED: &str = "file";

pub fn added_app(name: &str) -> String {
    format!("Installed {name}.")
}

pub fn added_file(saved: &str) -> String {
    format!("{saved} is in Android's Download folder.")
}

pub fn added_apps(count: usize) -> String {
    match count {
        1 => "1 app installed.".to_owned(),
        _ => format!("{count} apps installed."),
    }
}

pub fn added_files(count: usize) -> String {
    match count {
        1 => "1 file is in Android's Download folder.".to_owned(),
        _ => format!("{count} files are in Android's Download folder."),
    }
}

pub fn add_failed(name: &str, why: &str) -> String {
    format!("{name} was not added: {why}")
}

pub fn add_failed_more(count: usize) -> String {
    format!("{count} more were not added.")
}

pub fn install_refused(said: &str) -> String {
    format!("Android refused the app: {said}")
}

pub fn push_failed(path: &Path, err: &dyn Display) -> String {
    format!("could not copy {} into Android: {err}", path.display())
}
pub fn install_failed(path: &Path, err: &dyn Display) -> String {
    format!("could not install {}: {err}", path.display())
}

pub fn ctl_no_such_gamepad(number: usize, attached: usize) -> String {
    format!("this instance has no gamepad {number}; it has {attached}")
}

pub const CTL_NO_GAMEPAD: &str = "this instance has no gamepad; start it with --gamepad";
pub const CTL_NO_DISPLAY: &str = "this instance has no display to capture";
pub const CTL_NO_SENSORS: &str = "this instance has no motion sensors";
pub const CTL_MACRO_TOO_LARGE: &str = "that macro file is larger than a macro can be";
pub const CTL_MACRO_CANCELLED: &str = "the macro was cancelled";
pub const CTL_ALREADY_RECORDING: &str =
    "a macro is already being recorded; end it with record-stop";
pub const CTL_NOT_RECORDING: &str = "no macro is being recorded";
/// First line of a recorded macro file.
pub const MACRO_HEADER: &str = "# Recorded by proteus. One command per line; see `proteus --help`.";

pub const CTL_MACRO_TURNED: &str =
    "the macro was recorded with the screen held the other way (landscape or portrait)";
pub const CTL_MACRO_OFF_SCREEN: &str = "the macro has a position that is off this screen";

pub fn ctl_bad_macro_size(path: &Path, line: usize) -> String {
    format!(
        "{}: line {line} does not say a screen size; it takes a width and a height",
        path.display()
    )
}

pub fn ctl_bad_macro_line(path: &Path, line: usize) -> String {
    format!(
        "{}: line {line} is not a command a macro can contain",
        path.display()
    )
}
pub const GPX_BROKEN: &str = "that GPX file has a point without a valid latitude and longitude";
pub const GPX_EMPTY: &str = "that GPX file has no track, route or waypoints";
pub const LOCATION_NOT_SET: &str = "set a location first; walking starts from it";
pub fn ctl_bad_speed(max: f64) -> String {
    format!("a speed is above 0 and at most {max} km/h")
}
pub const CTL_NO_LOCATION: &str = "this instance has no location service";
pub const CTL_BAD_LOCATION: &str =
    "a location needs a latitude from -90 to 90 and a longitude from -180 to 180";
pub const CTL_BAD_TOUCH: &str =
    "that finger or position is outside the screen, or that finger is not down";
pub const CTL_BAD_KEY: &str = "the keyboard has no key with that code";
pub const CTL_GUEST_BEHIND: &str = "the guest is not reading its input; the event was dropped";
pub const CTL_NO_FRAME_YET: &str = "the guest has not shown anything yet";
pub const CTL_SOCKET_IN_USE: &str = "another instance is already listening on this control socket";
pub const CTL_NOT_A_SOCKET: &str = "the control socket path names a file that is not a socket";
pub const CTL_NO_REPLY: &str = "the instance closed the connection without answering";
pub const CTL_NEEDS_ARGUMENTS: &str =
    "`proteus ctl` needs a socket path or instance name, and a command";
pub const INSTANCE_USAGE: &str = "use `proteus instance create <name> <options>`, `start <name>`, `list`, \
    `rm <name>`, `clone <from> <to>`, `save <name>`, `points <name>`, `back <name> <point>` or \
    `drop <name> <point>`";
pub const INSTANCE_NO_HOME: &str = "no home folder for instances; set PROTEUS_HOME";
pub const INSTANCE_BAD_NAME: &str = "an instance name is 1 to 32 letters, digits, '-' or '_'";
pub const INSTANCE_OWN_OPTIONS: &str =
    "an instance has its own --data-dir and --ctl; leave them out";
pub const INSTANCE_BAD_ARGUMENT: &str = "an option of an instance cannot contain a line break";
pub const INSTANCE_PATH_TOO_LONG: &str =
    "the instance's control socket path would be too long; use a shorter name or PROTEUS_HOME";
pub const INSTANCE_EXISTS: &str = "there is already an instance with that name";
pub fn frame_path(shared: bool) -> &'static str {
    if shared {
        "frames reach the window without an upload"
    } else {
        "frames are uploaded to the window"
    }
}
pub fn bad_screen_shape(name: &str) -> String {
    format!("--screen-shape: unknown shape `{name}`; use free, 16:9, 18:9, 19:9, 19.5:9 or 20:9")
}
pub fn userdata_grown(from: u64, to: u64) -> String {
    format!("growing this instance's storage from {from} to {to} bytes")
}
pub const GROW_NO_FSTAB: &str = "this Android image has no boot list Proteus can add to, so \
    its storage cannot grow with the data kept";
pub const GROW_TOOL_MISSING: &str = "this instance's storage was made bigger, but this release \
    has no resize.f2fs to grow Android's data with";
pub const GROW_WAITS: &str = "this instance has its own copy of the system: its storage is made \
    bigger after one more restart, once that copy is checked (with the writable system turned on)";
pub const GROW_RESTART: &str = "restarting Android once to grow its storage";
pub fn grow_result(log: &str) -> String {
    format!("growing Android's storage: {log}")
}
pub const SHRINK_TOOL_MISSING: &str = "this instance's storage was made smaller, but this \
    release has no shrink-f2fs to shrink Android's data with";
pub const SHRUNK: &str = "Android's storage was made smaller, apps and files kept; the disk \
    image is cut down to it at the next start";
pub fn shrink_refused(why: &str) -> String {
    format!(
        "Android's storage could not be made smaller (its data may not fit; free some space in \
         Android or pick a bigger size): {why}"
    )
}
pub fn userdata_shrunk(from: u64, to: u64) -> String {
    format!("cutting this instance's storage down from {from} to {to} bytes")
}
pub fn system_copy_made(path: &std::path::Path) -> String {
    format!(
        "making this instance's own copy of the system partitions: {}",
        path.display()
    )
}
pub fn system_copy_replaced(path: &std::path::Path) -> String {
    format!(
        "the Android image changed since this instance's own copy of the system partitions was \
         made: the copy is made again, and changes made to the old one are lost: {}",
        path.display()
    )
}
pub const INSTANCE_UNKNOWN: &str = "there is no instance with that name";
pub const INSTANCE_RUNNING: &str = "that instance is running; stop it first";
pub const INSTANCE_KEPT: &str = "nothing was deleted";
pub const POINT_UNKNOWN: &str = "there is no restore point with that number";
pub const POINT_BEFORE_BACK_MARK: &str = "saved before going back";
pub const POINT_SERVERS: &str = "Online games keep your progress on their own servers, so going back \
    does not undo that.";

/// Said when going back was decided but a file could not be moved yet.
pub fn back_unfinished(err: &dyn Display) -> String {
    format!(
        "going back is not finished yet ({err}); Proteus finishes it the next time it opens this \
         instance"
    )
}

pub fn dropping_point(number: u64) -> String {
    format!("Deleting restore point {number}.")
}

pub fn point_dropped(number: u64) -> String {
    format!("Restore point {number} deleted.")
}

pub fn point_saved(number: u64) -> String {
    format!("Restore point {number} saved.")
}

pub fn point_copies(bytes: u64) -> String {
    use crate::config::DISK_GB as GB;
    format!(
        "This disk cannot share space, so a restore point takes {} GB, and so does the one \
         kept when you go back.",
        bytes.div_ceil(GB)
    )
}

pub fn point_gone_back(name: &str) -> String {
    format!("{name} is as it was. How it was before is in its restore points.")
}

pub fn point_size(bytes: u64) -> String {
    use crate::config::DISK_GB as GB;
    match bytes {
        0 => "no Android data".to_owned(),
        _ => format!("holds up to {} GB", bytes.div_ceil(GB)),
    }
}

/// How long ago `seconds` is, in the largest unit that has one whole.
pub fn age(seconds: u64) -> String {
    const UNITS: [(u64, &str); 3] = [(24 * 60 * 60, "day"), (60 * 60, "hour"), (60, "minute")];
    match UNITS.iter().find(|(unit, _)| seconds >= *unit) {
        Some((unit, word)) => {
            let count = seconds / unit;
            let plural = if count == 1 { "" } else { "s" };
            format!("{count} {word}{plural} ago")
        }
        None => "just now".to_owned(),
    }
}

pub fn point_confirm_delete(number: u64) -> String {
    format!("Delete restore point {number} for good? Type y to delete: ")
}
pub const INSTANCE_BUSY: &str = "that instance is running or being copied";
pub const INSTANCE_SAME_DEVICE: &str = "A copy is the same Android device with the same accounts, \
    so a game or Google may sign one of them out if both play at once.";

pub fn instance_cloned(from: &str, to: &str) -> String {
    format!("Copied {from} to {to}.")
}

pub fn instance_no_room(needed: u64, free: u64) -> String {
    use crate::config::DISK_GB as GB;
    format!(
        "not enough free space to copy the instance: it needs {} GB and the disk has {} GB free",
        needed.div_ceil(GB),
        free / GB
    )
}
pub const UPDATE_UNSUPPORTED: &str =
    "this build cannot update itself; download the newest release instead";
pub const UPDATE_NEEDS_CURL: &str =
    "downloading needs curl, which comes with this system; it was not found";
pub const UPDATE_STOPPED: &str = "the update stopped unexpectedly";
pub const UPDATE_BUSY: &str =
    "another update of this copy of Proteus is running; try again when it is done";
pub const IMAGE_BUSY: &str =
    "an Android image is already being downloaded: wait a moment, then press again";
pub const IMAGE_NOT_LISTED: &str =
    "Google's build site offers no Android image right now; try again later, or get one by hand";
pub const DOWNLOAD_NEEDS_CURL: &str = "Install the `curl` program, then press the button again.";
pub const DOWNLOAD_OFFLINE: &str =
    "There is no connection to Google: connect to the internet, then press the button again.";
pub const DOWNLOAD_STOPPED: &str =
    "The download stopped: check the internet connection, then press again to carry on.";
pub const DOWNLOAD_REFUSED: &str =
    "Google's build site did not hand out Android just now: press the button again later.";
pub const DOWNLOAD_INSECURE: &str = "No secure connection to Google could be made: check this \
    computer's date and time and your network, then press again.";
pub const DOWNLOAD_BROKEN: &str =
    "The download was damaged and has been removed: press the button to get it again.";
pub const UNPACKER_MISSING: &str =
    "Install the `unzip` program, then press the button again; the download is kept.";

/// A failure with nothing better to say than to try again.
pub fn setup_unfinished(why: impl std::fmt::Display) -> String {
    format!("Setting up did not finish: press the button again. ({why})")
}

pub fn no_room_for_android(needed: u64) -> String {
    let gigabytes = needed.div_ceil(crate::config::DISK_GB);
    format!("Free up disk space ({gigabytes} GB is needed), then press the button again.")
}

/// Why this computer cannot run Android, and what to do about it.
pub fn no_hypervisor(why: &str) -> String {
    let fix = if cfg!(windows) {
        "Turn on \"Windows Hypervisor Platform\" in \"Turn Windows features on or off\" (and \
         virtualization in the BIOS), restart, then press the button again."
    } else if cfg!(target_os = "linux") {
        "Turn on virtualization in the BIOS and allow your user to use it (`sudo usermod -aG kvm \
         $USER`, then sign out and in), then press the button again."
    } else {
        "This Mac did not let Proteus run Android: restart the Mac, then press the button again."
    };
    format!("{fix} ({why})")
}

pub fn image_unpack_failed(why: &str) -> String {
    format!("the Android image could not be unpacked: {why}")
}

pub const UPDATE_NO_RELEASE: &str = "the repository has no release yet";
pub const UPDATE_NO_ASSET: &str = "no release has a package for this system";
pub const UPDATE_UNPACK_FAILED: &str = "the downloaded package could not be unpacked";
pub const UPDATE_UNSIGNED: &str =
    "the newest release's package is not signed; it was not installed";
pub const UPDATE_BAD_SIGNATURE: &str =
    "the downloaded package does not match its signature; it was not installed";

pub fn update_not_newer(offered: &str, installed: &str) -> String {
    format!(
        "the package offered as newest is {offered}, not newer than {installed}; it was not installed"
    )
}

pub fn update_bad_listing(why: &str) -> String {
    format!("GitHub's list of releases could not be read: {why}")
}

pub fn update_fetch_failed(why: &str) -> String {
    format!("the download failed: {why}")
}

pub fn up_to_date(tag: &str) -> String {
    format!("Proteus is up to date ({tag})")
}

pub fn updated(tag: &str) -> String {
    format!("updated to {tag}; restart Proteus to use it")
}
pub const INSTANCE_RUNNING_MARK: &str = "running";

pub fn instance_confirm_delete(name: &str) -> String {
    format!(
        "Delete instance {name} with all of its Android data and restore points, for good? Type y to delete: "
    )
}

pub fn sync_failed(target: &Path, why: &dyn Display) -> String {
    format!("input sync to {}: {why}", target.display())
}

pub const SHUTDOWN_REQUEST_THREAD: &str = "stop request";
pub const SYNC_THREAD: &str = "input sync";
pub const ADB_INPUT_SHORT: &str = "the file ended before its full length was sent";
pub const DATA_DIR_LOCKED: &str =
    "another emulator is running on this data folder; stop it first, or use a different --data-dir";
pub const CTL_RECORDING_FULL: &str =
    "the recording got longer than a macro can be; it was saved up to there";
pub const CTL_BAD_SYNC: &str = "only input commands can be synced";

/// What the launcher says when something is wrong, and what a report holds.
pub mod trouble {
    pub const IMAGE_MISSING: &str =
        "The Android image folder was moved or is missing files. Choose it again.";
    pub const KERNEL_MISSING: &str = "The kernel file that starts Android is missing.";
    pub const BAD_KERNEL: &str = "The kernel file is not one that can start Android.";
    pub const BAD_MEMORY: &str = "This phone's memory setting does not work on this computer.";
    pub const TOO_MANY_CPUS: &str = "This phone asks for more CPUs than this computer has.";
    pub const DISK_FULL: &str = "Your computer's disk is full. Free some space, then try again.";
    pub const IN_USE: &str =
        "This phone is already running somewhere else. Close it, then try again.";
    pub const STOPPED: &str = "This phone stopped unexpectedly. Its apps and data are still there.";
    pub const CRASHED: &str = "Proteus crashed while running this phone.";
    pub const UNKNOWN: &str = "Something went wrong and Proteus does not know what. A report holds \
        the details; it is a file on your Desktop and is not sent anywhere.";
    pub const CPU_DRAWING: &str =
        "This computer's GPU did not start, so Android draws slowly on the CPU.";
    pub const SLOW_BOOT: &str = "Android is taking much longer than usual to start. The \
        first start, and one after changing the storage size, can take several minutes.";
    pub const NO_NETWORK: &str = "Android has no internet connection.";
    pub const STORAGE_LOW: &str = "This phone's storage is almost full.";
    pub const HOST_DISK_LOW: &str =
        "Your computer's disk is almost full. Android will fail if it fills up.";
    pub const CHOOSE_IMAGE: &str = "Choose folder";
    pub const BUILT_IN_KERNEL: &str = "Use the built-in kernel";
    pub const LESS_MEMORY: &str = "Use normal memory";
    pub const FEWER_CPUS: &str = "Use normal CPUs";
    pub const TRY_AGAIN: &str = "Start again";
    pub const WITHOUT_GPU: &str = "Turn off the GPU and start";
    pub const RESTART: &str = "Restart";
    pub const FREE_STORAGE: &str = "Free up space";
    pub const SAVE_REPORT: &str = "Save report";
    pub const STORAGE_OPENED: &str = "Android's storage screen is open in the phone's window.";
    pub const HIDDEN_PATH: &str = "~/...";
    pub const HIDDEN_ACCOUNT: &str = "<account>";

    pub fn report_saved(path: &std::path::Path) -> String {
        format!("Report saved as {}", path.display())
    }

    pub fn report_failed(why: &dyn std::fmt::Display) -> String {
        format!("The report could not be saved: {why}")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn report(
        version: &str,
        os: &str,
        arch: &str,
        cpus: usize,
        failure: &str,
        notes: &str,
        options: &str,
        log: &str,
    ) -> String {
        format!(
            "Proteus report. Nothing here was sent anywhere.\n\
             version: {version}\nsystem: {os} {arch}, {cpus} CPUs\n\
             failure: {failure}\nnotes: {notes}\n\n\
             options:\n{options}\n\nlog (Proteus's own lines only):\n{log}\n"
        )
    }
}

/// What the window's controls say.
pub mod gui {
    use std::path::Path;

    pub const TOOLBAR_HANDLE: &str = "Show the toolbar";
    pub const TOOLBAR_HANDLE_HINT: &str = "Show the toolbar beside the screen (Cmd+\\)";
    pub const TOOLBAR_HANDLE_OPEN: &str = "Hide the toolbar";
    pub const TOOLBAR_HANDLE_OPEN_HINT: &str = "Hide the toolbar (Cmd+\\)";

    pub const BACK: &str = "Back";
    pub const BACK_HINT: &str = "Android's Back button (Cmd+Backspace)";
    pub const HOME: &str = "Home";
    pub const HOME_HINT: &str = "Android's Home button (Cmd+Shift+H)";
    pub const RECENTS: &str = "Recents";
    pub const RECENTS_HINT: &str = "Recent apps; swipe a card away there to close that app (Cmd+O)";
    pub const POWER: &str = "Power";
    pub const POWER_HINT: &str = "Power button: turns the screen off and on (Cmd+P)";
    pub const VOLUME_UP: &str = "Vol +";
    pub const VOLUME_UP_HINT: &str = "Volume up (Cmd+Up)";
    pub const VOLUME_DOWN: &str = "Vol −";
    pub const VOLUME_DOWN_HINT: &str = "Volume down (Cmd+Down)";
    pub const TURN_LEFT: &str = "Turn left";
    pub const TURN_RIGHT: &str = "Turn right";
    pub const TURN_HINT: &str = "Turn the device a quarter turn; Android follows when auto-rotate is on (Cmd+Left, Cmd+Right)";
    pub const SCREENSHOT: &str = "Screenshot";
    pub const SCREENSHOT_HINT: &str = "Save what the screen shows on the Desktop (Cmd+S)";
    pub const COPY_OUT: &str = "Copy";
    pub const COPY_OUT_HINT: &str =
        "Put the text copied in Android on this computer's clipboard (Cmd+C)";
    pub const COPIED: &str = "Copied to this computer";
    pub const COPY_EMPTY: &str = "Nothing to copy: copy some text in Android first";
    pub const COPY_NOT_TEXT: &str = "What Android copied is not text";
    pub const COPY_UNREADABLE: &str = "This Android's clipboard cannot be read";
    pub fn copy_too_long(max: usize) -> String {
        format!(
            "That is too much text to copy at once: the limit is {} KB",
            max / 1024
        )
    }
    pub const PASTE: &str = "Paste";
    pub const PASTE_HINT: &str =
        "Put what this computer's clipboard holds into the text field open in Android (Cmd+V)";
    pub const PASTED: &str = "Pasted";
    pub const PASTE_EMPTY: &str = "The clipboard holds no text to paste";
    pub const PASTE_FAILED: &str = "This Android did not accept the text. One line of plain \
        letters, digits and symbols can still be pasted";
    pub fn paste_too_long(max: usize) -> String {
        format!(
            "That is too much text to paste at once: the limit is {} KB",
            max / 1024
        )
    }

    pub const APPS: &str = "Apps";
    pub const LOCATION: &str = "Location";
    pub const SENSORS: &str = "Sensors";
    pub const MACROS: &str = "Macros";
    pub const KEYS: &str = "Key map";
    pub const CAPTURE: &str = "Capture";
    pub const SETTINGS: &str = "Settings";

    pub const WORKING: &str = "Working…";
    pub const SHUTTING_DOWN: &str = "Android is shutting down… (close again to cut the power)";
    pub const CHOOSE: &str = "Choose…";
    pub const ADD_ITEM: &str = "Add";
    pub const REMOVE_ITEM: &str = "Remove";
    pub const SEARCH_SETTINGS: &str = "Search settings";
    pub const NO_SETTING_FOUND: &str = "No setting matches that.";
    pub const NO_OTHER_INSTANCES: &str = "There are no other instances to send input to.";

    pub const LAUNCHER_TITLE: &str = "Android emulator";
    pub const UPDATE: &str = "Update Proteus";
    pub const UPDATE_HINT: &str = "Install the newest release from GitHub";
    pub const UPDATING: &str = "Updating…";
    pub const LAUNCHER_SUBTITLE: &str =
        "Each instance is a phone of its own: its own apps, data and settings.";
    pub const INSTANCES: &str = "Instances";
    pub const LIBRARY: &str = "Library";
    pub const TOOLS: &str = "Tools";
    pub const ANDROID_IMAGES: &str = "Android images";
    pub const ANDROID_IMAGES_HINT: &str =
        "The image folders your instances boot from, and where to get another.";
    pub const NO_IMAGES: &str = "No instance has an image folder yet.";
    pub const USED_BY: &str = "Used by";
    pub const NEW_FROM_IMAGE: &str = "New instance from it";
    pub const KEY_MAPS: &str = "Key maps";
    pub const KEY_MAPS_HINT: &str = "Maps that turn keys and the mouse into touches. Edit one on \
        screen from a running instance's Key map panel.";
    pub const PRESET_MAPS: &str = "Come with Proteus";
    pub const NO_MAPS: &str = "None.";
    pub const NO_MAP_FOLDER: &str = "No per-app map folder set (Settings, Controls).";
    pub const MACROS_PAGE_HINT: &str = "Recorded input each instance can play back. Record one \
        from a running instance's Macros panel.";
    pub const NO_MACROS: &str = "No macros yet.";
    pub const INSTANCE: &str = "Instance";
    pub const SEARCH_INSTANCES: &str = "Search instances";
    pub const NO_INSTANCE_FOUND: &str = "No instance matches that.";
    pub const GRID: &str = "Grid";
    pub const LIST: &str = "List";
    pub const SELECTED: &str = "Selected";
    pub const MORE_ACTIONS: &str = "More actions";
    pub const NEW_TILE_HINT: &str = "Make one from an Android image folder.";
    pub const IMAGE_COLUMN: &str = "Android image";
    pub const STATUS_COLUMN: &str = "Status";
    pub const STORAGE: &str = "Storage";
    pub const GRAPHICS: &str = "Graphics";
    pub const GRAPHICS_GPU: &str = "This computer's GPU";
    pub const GRAPHICS_CPU: &str = "Drawn by the CPU";
    pub const ADB: &str = "adb";
    pub const CHANGES_WAIT: &str = "Changes wait for a restart";
    pub const CHANGES_WAIT_BODY: &str = "This instance is running. Save and restart applies them; Undo changes puts every field back.";
    pub const UNSAVED_CHANGES: &str = "Unsaved changes";
    pub const NO_IMAGE: &str = "No image folder";
    pub const NO_INSTANCES_TITLE: &str = "No instances yet";
    pub const NO_INSTANCES: &str = "None yet. Make one from an Android image folder.";
    pub const CANCEL_NEW: &str = "Cancel";
    pub const RUNNING: &str = "Running";
    pub const STOPPED: &str = "Stopped";
    pub const START: &str = "Start";
    pub const STOP: &str = "Stop";
    pub const DELETE: &str = "Delete";
    pub const DELETE_SURE: &str = "Delete it and its apps?";
    pub const DUPLICATE: &str = "Duplicate";
    pub const DUPLICATE_HINT: &str = "Makes a new instance with the same apps, logins and settings";
    pub const DUPLICATE_TITLE: &str = "Duplicate instance";
    pub const DUPLICATE_NAME: &str = "New name";

    pub const POINTS: &str = "Restore points";
    pub const POINTS_BUTTON_HINT: &str =
        "Save this instance as it is now, to go back to if something breaks";
    pub const POINTS_HINT: &str = "A restore point keeps Android as it is now (apps, their data \
        and Android's settings) and this instance's settings. Key maps and macros stay as they are.";
    pub const POINTS_SHARE: &str = "A point takes little disk space at first, and more as the \
        instance changes. Deleting one may free less than it holds.";
    pub const POINTS_NONE: &str = "No restore points yet.";
    pub const POINT_SAVE: &str = "Save restore point";
    pub const POINT_GO_BACK: &str = "Go back";
    pub const CLOSE: &str = "Close";

    pub fn point_ask_back(age: &str) -> String {
        format!(
            "Go back to how it was {age}? How it is now is saved as a restore point first, so \
             you can return."
        )
    }

    pub fn point_ask_delete(age: &str) -> String {
        format!("Delete the restore point from {age} for good?")
    }

    pub fn saving_point(name: &str) -> String {
        format!("Saving a restore point of {name}. Keep this window open.")
    }

    pub fn going_back(name: &str) -> String {
        format!("Taking {name} back. Keep this window open.")
    }

    pub const DELETE_POINTS_TOO: &str = "Its restore points are deleted too.";
    pub const RESET_KEEPS_POINTS: &str = "Restore points stay, with the apps and files in them; \
        delete them too to be rid of those for good.";

    pub fn duplicating(from: &str, to: &str) -> String {
        format!("Copying {from} to {to}. Keep this window open.")
    }
    pub const NEW_INSTANCE: &str = "New instance";
    pub const NAME: &str = "Name";
    pub const CREATE_AND_START: &str = "Create and start";
    pub const NEEDS_IMAGE: &str = "Choose the Android image folder first.";
    pub const BACK_TO_LIST: &str = "Instances";
    pub const GET_ANDROID: &str = "Getting an Android image";
    pub const GET_ANDROID_HINT: &str = if cfg!(target_arch = "x86_64") {
        "Open this page, download aosp_cf_x86_64_only_phone-img-16644040.zip (about 1.1 GB) and \
        unzip it into a folder. Newer builds go without Proteus's graphics driver fixes."
    } else {
        "Open this page, download aosp_cf_arm64_only_phone-img-16644040.zip (about 1.1 GB) and \
        unzip it into a folder. Newer builds go without Proteus's graphics driver fixes."
    };
    pub const CHOOSE_ABOVE: &str = "Choose that folder above.";
    pub const DOWNLOAD_ANDROID: &str = "Download Android";
    pub const DOWNLOAD_ANDROID_HINT: &str = "Fetches the prebuilt Android image Proteus is tested with from \
        Google (about 1.1 GB) and unpacks it for you.";
    pub const SETUP_TITLE: &str = "Play Android games here";
    pub const SETUP_BUTTON: &str = "Set up Android";
    pub const SETUP_CARRY_ON: &str = "Carry on setting up";
    pub const SETUP_DOWNLOADS: &str = "Downloads Android from Google (about 1.1 GB), sets it up for \
        games on this computer and starts it. Nothing is downloaded until you press.";
    pub const SETUP_NO_DOWNLOAD: &str = "Android is already downloaded. This sets it up for games \
        on this computer and starts it.";
    pub const SETUP_BY_HAND: &str = "Set it up myself";
    pub const SETUP_BACK: &str = "Back to one-press setup";
    pub const SETUP_TO_LIST: &str = "Show my instances";
    pub const SETUP_CHECKING: &str = "Checking this computer…";
    pub const SETUP_DOWNLOADING: &str = "Downloading Android from Google…";
    pub const SETUP_UNPACKING: &str = "Unpacking Android…";
    pub const SETUP_STARTING: &str = "Starting Android in its own window…";
    pub const SETUP_FIRST_START: &str = "The first start takes a few minutes at most.";
    pub const SETUP_MAY_CLOSE: &str = "You can close this window: the download carries on from \
        here next time.";
    pub const SETUP_DONE: &str = "Android is ready, in its own window. Swipe up to unlock it.";
    pub const SETUP_STOPPED: &str = "Setting up stopped unexpectedly: press the button again.";
    pub const SETUP_CLOSED: &str =
        "Android was closed before it finished starting. Press the button to start it again.";
    pub const SETUP_SLOW: &str = "Android is taking too long to start: close its window, then \
        press the button again.";
    pub const SETUP_NO_KERNEL: &str =
        "This copy of Proteus is incomplete: download Proteus again, then press the button.";

    pub fn setup_did_not_start(why: &str) -> String {
        let said = "Android did not start. Press the button to try again.";
        if why.is_empty() {
            said.to_owned()
        } else {
            format!("{said} ({why})")
        }
    }

    pub fn setup_amount(done: u64, total: u64) -> String {
        const MB: u64 = 1_000_000;
        format!("{} of {} MB", done / MB, total / MB)
    }

    pub fn setup_time_left(seconds: u64) -> String {
        if seconds < 60 {
            "less than a minute left".to_owned()
        } else {
            format!("about {} min left", seconds.div_ceil(60))
        }
    }

    pub const BY_HAND: &str = "Or by hand:";

    pub fn downloading_android(bytes: u64) -> String {
        if bytes == 0 {
            "Preparing Android…".to_owned()
        } else {
            format!("Downloading Android… {} MB", bytes / 1_000_000)
        }
    }

    pub fn android_downloaded(folder: &str) -> String {
        format!("Android is ready in {folder}")
    }
    pub const COPY: &str = "Copy";
    pub const RESTART_FROM_WINDOW: &str =
        "Saved. Stop and start the instance, or use Restart in its window, to apply.";
    pub const STOP_FIRST: &str = "Stop the instance first.";
    pub const ADD_GOOGLE: &str = "Add Google sign-in";
    pub const ADD_GOOGLE_HINT: &str = "Install Google Play services and the Play Store, so apps \
        can sign in with a Google account. Android restarts up to three times (about 2 minutes).";
    pub const ADD_GOOGLE_NEEDS_WRITABLE: &str = "Turn on the writable system in Settings and \
        restart the instance first: Google's apps are installed into its own copy of the system.";
    pub const GOOGLE_NEEDS_ARM64: &str = "Google sign-in is not available on this computer: it \
        needs an ARM processor, such as in a Mac with Apple silicon.";
    pub const ADD_GOOGLE_NO_SCRIPT: &str =
        "This build carries no Google installer (install-google.sh).";

    pub fn adding_google(name: &str) -> String {
        format!("Adding Google sign-in to {name}… Android restarts up to three times.")
    }

    pub fn google_added(name: &str) -> String {
        format!(
            "Google sign-in added to {name}: press {PLAY_PROTECT} and register the device \
            before you sign in to the Play Store."
        )
    }

    pub const PLAY_PROTECT: &str = "Play Protect";
    pub const PLAY_PROTECT_HINT: &str = "Show the device ID Google needs before the Play Store \
        and Google apps run here (\"This device isn't Play Protect certified\").";
    pub const PLAY_PROTECT_STEPS: &str = "1. Open the page below, sign in with the Google \
        account you use in Android, paste the device ID and press Register. \
        2. Wait for Google to accept it (minutes, sometimes a few hours). \
        3. Press Refresh Play Store, or restart the instance, then sign in. \
        A factory reset or a new instance gets a new ID that needs registering again.";
    pub const DEVICE_ID: &str = "Device ID";
    pub const REGISTER_PAGE: &str = "Register page";
    pub const REFRESH_PLAY_STORE: &str = "Refresh Play Store";
    pub const PLAY_PROTECT_NO_ID: &str = "Google Play services has no device ID yet: add \
        Google sign-in, open the Play Store once, wait a minute and press Play Protect again.";

    pub fn play_protect_id(name: &str) -> String {
        format!("{name}'s device ID is shown under {PLAY_PROTECT}.")
    }

    pub fn play_store_refreshed(name: &str) -> String {
        format!("Play Store data cleared on {name}: open it and sign in.")
    }

    pub fn google_failed(name: &str, why: &str) -> String {
        format!("Could not add Google sign-in to {name}: {why}")
    }

    pub fn starting(name: &str) -> String {
        format!("Starting {name}…")
    }

    pub const PAUSE: &str = "Pause";
    pub const PAUSE_HINT: &str =
        "Freeze Android until you continue; online games lose their connection on a long pause";
    pub const CONTINUE: &str = "Continue";
    pub const PAUSED: &str = "Paused";
    pub const CLICK_TO_CONTINUE: &str = "Click to continue";
    pub const RESUME: &str = "Resume";

    pub fn pausing(name: &str) -> String {
        format!("Pausing {name}.")
    }

    pub fn resuming(name: &str) -> String {
        format!("Resuming {name}.")
    }

    pub fn stopping(name: &str) -> String {
        format!("Stopping {name}.")
    }

    pub fn deleted(name: &str) -> String {
        format!("Deleted {name}.")
    }

    pub fn reset_done(name: &str) -> String {
        format!("{name} will start as a new phone.")
    }

    pub const ROM: &str = "Android image (ROM)";
    pub const ROM_HINT: &str = "The folder of Google's virtual-device image, and the kernel that \
        boots it. Leave the kernel empty to use the one that comes with proteus.";
    pub const IMAGE_FOLDER: &str = "Image folder";
    pub const IMAGE_FOLDER_HINT: &str = if cfg!(windows) {
        r"C:\path\to\aosp_cf_x86_64_only_phone-img"
    } else if cfg!(target_arch = "x86_64") {
        "/path/to/aosp_cf_x86_64_only_phone-img"
    } else {
        "/path/to/aosp_cf_arm64_only_phone-img"
    };
    pub const KERNEL: &str = "Kernel";
    pub const KERNEL_HINT: &str = "Built in";
    pub const PERFORMANCE: &str = "Performance";

    pub fn host_has(cpus: usize, memory_mib: u64) -> String {
        format!(
            "This computer has {cpus} CPUs and {} GB of memory.",
            memory_mib / 1024
        )
    }

    pub const CUSTOM: &str = "Custom";
    pub const DISPLAY_PHONE_TALL: &str = "Phone, tall";
    pub const SCREEN_HINT: &str =
        "Sizes are upright; the window turns when an app turns the screen.";
    pub const GRAPHICS_AND_SOUND: &str = "Graphics and sound";
    pub const GPU_HINT: &str = "Draws with this computer's GPU. Without it Android draws with the CPU, \
        which is slow for games.";
    pub const CONTROLS: &str = "Controls";
    pub const DATA: &str = "Data";
    pub const DATA_SIZE: &str = "Storage";
    pub const GIB: &str = " GB";
    pub const DATA_SIZE_HINT: &str = "Used when the data is made: on first start or after a reset.";
    pub const DATA_SIZE_NEEDS_RESET: &str = "The storage shrinks to this size, apps and data \
        kept, while Android runs; the rest is given back at the next start. Android refuses if \
        what it holds does not fit (nothing changes then).";
    pub const DATA_SIZE_GROWS: &str = "The storage grows to this size, apps and data kept, on the \
        next start (Android restarts once or twice to do it).";
    pub const DATA_SIZE_GROWS_NEEDS_WRITABLE: &str = "This instance had the writable system on: \
        turn it on again to grow the storage with apps and data kept; otherwise a new size takes \
        effect after a factory reset.";
    pub const DATA_SIZE_CANNOT_GROW: &str = "This copy of Proteus cannot make the storage bigger \
        with apps and data kept: a new size takes effect only after a factory reset.";
    pub const DATA_SIZE_CANNOT_SHRINK: &str = "This copy of Proteus cannot make the storage \
        smaller with apps and data kept: a new size takes effect only after a factory reset.";

    pub const WAIT_FOR_SHADERS: &str = "Wait for shader builds";
    pub const WAIT_FOR_SHADERS_HINT: &str = "Off: something a game shows for the first time can \
        appear a few frames late, with hardly any stutter; the rare thing drawn only once can stay \
        missing. On: every frame waits until all it draws is ready, which stutters (up to half a \
        second) in places seen for the first time.";
    pub const WRITABLE_SYSTEM: &str = "Writable system";
    pub const WRITABLE_SYSTEM_HINT: &str = "Copies Android's system into this instance so it \
        can be changed: needed to install Google apps or root.";
    pub const ADVANCED: &str = "Advanced";
    pub const LOG_LEVEL: &str = "Log";
    pub const LOG_DEFAULT: &str = "default";
    pub const OTHER_OPTIONS: &str = "Other options";
    pub const OTHER_OPTIONS_HINT: &str =
        "Any other command-line option, one word per line. This lists them:";
    /// Set in DM Mono, where its two hyphens stay two.
    pub const HELP_COMMAND: &str = "proteus --help";
    pub fn data_size_now(gib: u64) -> String {
        format!("This instance's storage is {gib} GB now.")
    }
    pub fn data_size_room(gib: u64) -> String {
        format!(
            "This computer has room for up to {gib} GB here. Only what Android uses takes space \
             on its disk."
        )
    }
    pub const FACTORY_RESET: &str = "Factory reset…";
    pub const RESET_TITLE: &str = "Factory reset";
    /// The numbers of the settings' sections, in the order they are laid out.
    pub const NUMERALS: [&str; 8] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII"];
    pub const RESET_SURE: &str = "Every app and file in this instance will be deleted.";
    pub const RESET_CONFIRM: &str = "Erase everything";
    pub const KEEP: &str = "Keep";
    pub const SAVE_AND_RESTART: &str = "Save and restart";
    pub const REVERT: &str = "Undo changes";
    pub const STARTING: &str = "Android is starting…";

    pub fn keymap_in_use(path: &Path) -> String {
        format!("Key map {} in use.", path.display())
    }

    pub const KEYMAP_NEEDS_PATH: &str =
        "Open the game first (its own map is made), or choose a map file in the Key map panel.";
    pub const KEYMAP_TURN_SCREEN: &str =
        "This key map is for the screen held the other way. Turn the screen to edit it.";
    pub const KEYMAP_EDIT_HINT: &str = "Add a control, click where it goes on the screen, then press its key, mouse \
         button or gamepad button. Drag any marker to move it.";
    pub const CLICK_PLACE: &str = "Click on the screen where it goes.";
    pub const PRESS_KEY: &str = "Press the key for it.";
    pub const STICK_WAYS: [&str; 4] = ["up", "down", "left", "right"];

    pub fn press_way(way: &str) -> String {
        format!("Press the key that pushes the stick {way}.")
    }

    pub const ADD_TAP: &str = "Add tap";
    pub const ADD_STICK: &str = "Add stick";
    pub const ADD_LOOK: &str = "Add camera";
    pub const CLICK_LOOK: &str =
        "Click the middle of the area the mouse should drag to turn the camera.";
    /// Drawn on the camera's marker.
    pub const LOOK_MARK: &str = "Cam";
    pub fn look_line(center: [u32; 2]) -> String {
        format!(
            "Camera (mouse) at {}, {}; Left Alt frees the pointer",
            center[0], center[1]
        )
    }
    pub const ADD_SKILL: &str = "Add aimed skill";
    pub const CLICK_SKILL: &str = "Click the skill's button. Holding its key, then moving the mouse, \
         aims it; letting go casts it.";
    pub const DRAG_REACH: &str = "drag distance";
    pub const ADD_CANCEL: &str = "Add cancel key";
    pub const CLICK_CANCEL: &str = "Click where the game wants a skill dragged to cancel it (hold a skill in the game to see).";
    pub const PRESS_CANCEL: &str = "Press the key that cancels an aimed skill.";
    pub const SET_CHARACTER: &str = "Set";
    pub const USE_MIDDLE: &str = "Use the middle";
    pub const CLICK_CHARACTER: &str = "Click on your character: skills are aimed from there.";
    pub const CHARACTER_MARK: &str = "Me";
    pub fn cancel_mark(key: &str) -> String {
        format!("x {key}")
    }
    pub fn skill_line(key: &str, at: [u32; 2]) -> String {
        format!("Aimed skill {key} at {}, {}", at[0], at[1])
    }
    pub fn cancel_line(key: &str, at: [u32; 2]) -> String {
        format!("Cancel skill with {key}, at {}, {}", at[0], at[1])
    }
    pub fn character_line(center: Option<[u32; 2]>) -> String {
        match center {
            Some([x, y]) => format!("Aim from your character at {x}, {y}"),
            None => "Aim from the middle of the screen".to_owned(),
        }
    }
    pub const HELD: &str = "Held";
    pub const REPEATS: &str = "Again and again";
    pub const STAYS: &str = "Stays down until pressed again";
    pub const TIMES_A_SECOND: &str = "taps a second";
    pub const ADD_SWIPE: &str = "Add swipe";
    pub const CLICK_SWIPE_FROM: &str = "Click where the swipe starts.";
    pub const CLICK_SWIPE_TO: &str = "Click where the swipe ends.";
    pub const SWIPE_SECONDS: &str = "seconds it takes";
    pub const SWIPE_END_MARK: &str = "end";
    pub fn swipe_line(key: &str, from: [u32; 2], to: [u32; 2]) -> String {
        format!(
            "Swipe {key} from {}, {} to {}, {}",
            from[0], from[1], to[0], to[1]
        )
    }
    pub const FOUR_KEYS: &str = "Four keys";
    pub const LEFT_STICK: &str = "Gamepad's left stick";
    pub const RIGHT_STICK: &str = "Gamepad's right stick";
    pub const PAD_TURNS: &str = "Gamepad's right stick turns it too";
    pub const LEFT_STICK_MARK: &str = "L stick";
    pub const RIGHT_STICK_MARK: &str = "R stick";
    pub fn pad_stick_line(center: [u32; 2]) -> String {
        format!("Stick at {}, {}", center[0], center[1])
    }
    pub const REBIND: &str = "Key";
    pub const REMOVE: &str = "Remove";
    pub const RADIUS: &str = "radius";
    pub const SAVE_AND_USE: &str = "Save and use";
    pub const DISCARD: &str = "Close without saving";
    pub const UNSAVED: &str = "This map has changes: Save and use, or Close without saving.";

    pub fn tap_line(key: &str, at: [u32; 2]) -> String {
        format!("Tap {key} at {}, {}", at[0], at[1])
    }

    pub fn stick_line(keys: [&str; 4], center: [u32; 2]) -> String {
        format!(
            "Stick {}/{}/{}/{} at {}, {}",
            keys[0], keys[1], keys[2], keys[3], center[0], center[1]
        )
    }
    pub const INSTALL_HINT: &str =
        "Drop apps on the window to install them; other files go to Android's Download folder.";
    pub const INSTALL_PATH_HINT: &str = "Choose an .apk, .apks or .xapk";
    pub const INSTALL_PATH_NAME: &str = "App file to install";
    pub const MAP_LINK_NAME: &str = "Map link";
    pub const PLACE_NAME: &str = "Name for this place";
    pub const MACRO_NAME: &str = "New macro's name";
    pub const MACRO_TEXT_NAME: &str = "Macro commands";
    pub const TIMES: &str = "Times to play";
    pub const CUSTOM_WIDTH: &str = "Custom width";
    pub const SYNC: &str = "Send my input to";
    pub const SYNC_HINT: &str =
        "Instance names, one per line: they get the same touches, keys and pad moves";
    pub const CUSTOM_HEIGHT: &str = "Custom height";
    pub const INSTALL: &str = "Install";
    pub const INSTALLED: &str = "Installed.";
    pub const LIST_APPS: &str = "List installed apps";
    pub const CLOSE_BACKGROUND: &str = "Close background apps";
    pub const CLOSE_BACKGROUND_HINT: &str =
        "Stops every app's background processes, freeing memory";
    pub const BACKGROUND_CLOSED: &str = "Background apps closed.";
    pub const OPEN: &str = "Open";
    pub const IN_FRONT: &str = "In front";
    pub const RESTART: &str = "Restart";
    pub const RESTART_HINT: &str = "Shut Android down and start it again";
    /// The side's head when the emulator was started from the command line, not as an instance.
    pub const NO_INSTANCE_NAME: &str = "Proteus";
    pub const FORCE_STOP: &str = "Force stop";
    pub const RENDER_SCALE: &str = "Render:";
    pub const RENDER_SCALE_HINT: &str = "Draw this game smaller and let Android scale it up: \
        faster on a busy GPU, a little softer. Only for apps that say they are games; the game \
        is stopped so its next start uses it.";
    pub fn render_scale(scale: f32) -> String {
        format!("{:.0}%", scale * 100.0)
    }
    pub fn render_scale_set(package: &str, scale: f32) -> String {
        format!(
            "{package} draws at {:.0}% from its next start.",
            scale * 100.0
        )
    }
    pub const CLEAR_DATA: &str = "Clear data";
    pub const UNINSTALL: &str = "Uninstall";
    pub const UNINSTALL_SURE: &str = "Really uninstall?";

    pub fn packages_listed(count: usize) -> String {
        if count == 1 {
            "1 app installed.".to_owned()
        } else {
            format!("{count} apps installed.")
        }
    }

    pub fn stopped(package: &str) -> String {
        format!("{package} stopped.")
    }

    pub const LOCATION_HINT: &str = "Where the device is. Apps see an ordinary GPS fix.";
    pub const LATITUDE: &str = "Latitude";
    pub const LONGITUDE: &str = "Longitude";
    pub const SET_LOCATION: &str = "Go there";
    pub const BAD_COORDINATES: &str = "Latitude and longitude need to be numbers.";
    pub const MAP_LINK_HINT: &str = "Paste a map link or geo: link";
    pub const SET_FROM_LINK: &str = "Go to link";
    pub const BAD_LINK: &str = "That link has no coordinates in it.";
    pub const SAVED_PLACES: &str = "Saved places";
    pub const FORGET: &str = "Forget";
    pub const SAVE_PLACE: &str = "Save as place";
    pub const ROUTE: &str = "Follow a GPX route";
    pub const GPX_HINT: &str = "Choose a .gpx route";
    pub const KMH: &str = "km/h";
    pub const FOLLOW_ROUTE: &str = "Follow";
    pub const ROUTE_DONE: &str = "Route followed to its end.";
    pub const WALK: &str = "Walk from here";
    pub const BEARING: &str = "degrees from north";
    pub const WALK_START: &str = "Walk";
    pub const WALK_STOP: &str = "Stop";

    pub const SENSORS_HINT: &str = "How the device is held, in degrees about its three axes.";
    pub const AXES: [&str; 3] = ["x (tilt forward)", "y (tilt sideways)", "z (turn)"];
    pub const POSES: [&str; 4] = ["Upright", "Landscape", "Landscape, other way", "Flat"];
    pub const SHAKE: &str = "Shake";

    pub fn macros_hint(dir: &Path) -> String {
        format!(
            "Macros are kept in {}. One command per line, as for `proteus ctl`; `wait <ms>` pauses.",
            dir.display()
        )
    }

    pub const NEW_MACRO: &str = "New macro";
    pub const NEW_MACRO_TEMPLATE: &str = "# tap 360 640\n# wait 500\n";
    pub const BAD_FILE_NAME: &str = "Use letters, digits, spaces, - and _ for the name.";
    pub const SAVE: &str = "Save";
    pub const PLAY: &str = "Play";
    pub const CANCEL: &str = "Stop playing";
    pub const MACRO_DONE: &str = "Macro played.";
    pub const RECORD: &str = "Record into this macro";
    pub const RECORDING: &str = "Recording your touches and keys…";
    pub const STOP_RECORDING: &str = "Stop recording";

    pub const KEYS_HINT: &str = "A key map turns keys and the mouse into touches for games.";
    pub const KEYMAP_PATH_HINT: &str = "Or choose a map file";
    pub const KEYMAPS_SAVED: &str = "Maps (each named after its app, used when it is in front):";
    pub const KEYMAP_PICK_HINT: &str = "Use this map now; a game keeps the layout picked last";
    pub const LAYOUTS_HINT: &str = "Buttons move between screens (menus, battle, a vehicle) or \
        the game's own control layouts? Make a layout for each, starting from the map in use, \
        and switch with Cmd+L.";
    pub const LAYOUT_NAME: &str = "Layout name";
    pub const LAYOUT_NAME_HINT: &str = "battle, vehicle, layout2…";
    pub const NEW_LAYOUT: &str = "New layout";
    pub const BAD_LAYOUT_NAME: &str =
        "Name the layout with letters, digits, - and _ only, such as battle or layout2.";
    pub const NO_LAYOUTS: &str = "Layouts need a game in front and maps per app.";
    pub const ONE_LAYOUT: &str =
        "This game has one layout. Make another in the Key map panel (New layout).";
    pub fn layout_in_use(name: Option<&str>) -> String {
        format!("Layout: {}", name.unwrap_or("main"))
    }
    pub fn layout_row(package: &str, layout: &str) -> String {
        format!("{package} · {layout}")
    }
    pub const NO_KEYMAP_IN_USE: &str = "No key map in use.";
    pub fn keymap_shown_in_use(name: &str) -> String {
        format!("In use: {name}")
    }
    pub const ON_SCREEN_KEYBOARD: &str = "Keyboard";
    pub const ON_SCREEN_KEYBOARD_HINT: &str = "Show or stop showing Android's on-screen keyboard \
        when a text field is open (typing on this computer's keyboard works either way)";
    pub const ON_SCREEN_KEYBOARD_ON: &str = "On-screen keyboard shown for text fields";
    pub const ON_SCREEN_KEYBOARD_OFF: &str = "On-screen keyboard hidden; type on this keyboard";
    pub const USE_KEYMAP: &str = "Use this map";
    pub const NO_KEYMAP: &str = "No map";
    pub const EDIT_KEYMAP: &str = "Edit on screen";

    pub const SECONDS: &str = "seconds";
    pub const RECORD_SCREEN: &str = "Record the screen";
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub const RECORD_GAME: &str = "Record";
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub const RECORD_UNDERWAY: &str = "Recording…";
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub const RECORD_STOP: &str = "Stop recording";
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub const RECORD_REPLAY: &str = "Keep the last 30 seconds";
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub const RECORD_CLIP: &str = "Save last 30 seconds";
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub const RECORD_GAME_HINT: &str = "Videos with the game's sound are saved on the Desktop. \
        Your microphone is never recorded.";
    pub const RECORD_HINT: &str = "Recordings are saved on the Desktop, without sound.";
    pub const RECORD_NEEDS_MAC: &str = "Videos with sound, and saving the last 30 seconds, \
        work only on a Mac so far.";

    pub const NOT_AN_INSTANCE: &str = "This emulator was started with options on the command line. \
        Save them as an instance to change them here; the instance starts with new Android data.";
    pub const SAVE_AS_INSTANCE: &str = "Save as instance";
    pub const RELOAD: &str = "Read again";
    pub const MEMORY: &str = "Memory";
    pub const MIB: &str = " MiB";
    pub const CPUS: &str = "CPUs";
    pub const PRESETS: &str = "Quick setup";
    pub const FPS_HINT: &str = "Frames Android showed in the last second. It drops to what \
        changes: a still screen sends none.";
    pub fn fps(rate: f64) -> String {
        format!("{rate:.0} fps")
    }
    pub const LOW_FPS_HINT: &str = "The frame rate of the slowest 1% of recent frames, timed at the \
        display refresh each was drawn in time for: how bad the stutters are. Close to the fps \
        above means smooth.";
    pub const ARRIVED_LOW_FPS_HINT: &str = "The same, timed as Android handed the frames over, before \
        they were evened out to the display's refreshes.";
    pub fn arrived_low_fps(rate: f64) -> String {
        format!("arrived {rate:.0}")
    }
    pub fn low_fps(rate: f64) -> String {
        format!("1% low {rate:.0}")
    }
    pub const GPU_BUSY_HINT: &str = "How busy this computer's GPU was, counting every app, not only \
        this emulator.";
    pub fn gpu(percent: f64) -> String {
        format!("GPU {percent:.0}%")
    }
    pub const CPU_HINT: &str = "Host CPU this emulator used in the last second, as a share of one \
        core: 400% is four cores busy.";
    pub fn cpu(percent: f64) -> String {
        format!("CPU {percent:.0}%")
    }
    pub const MEMORY_HINT: &str = "Memory this emulator holds on this computer, as the system \
        counts it: the RAM Android has used plus the GPU memory its apps use.";
    pub fn memory(bytes: u64) -> String {
        format!("RAM {:.1} GB", bytes as f64 / 1e9)
    }
    pub const PRESET_GAMING: &str = "Gaming";
    pub const PRESET_BALANCED: &str = "Balanced";
    pub const PRESET_LOW_END: &str = "Low-end";
    pub const PRESETS_HINT: &str =
        "Sets memory, CPUs, frame rate and GPU in one click; change any of them after.";
    pub const SCREEN_SHAPE: &str = "Screen shape";
    pub const SCREEN_SHAPE_FREE: &str = "Free";
    pub const SCREEN_SHAPE_HINT: &str = "The window snaps to this shape when you stop resizing it, \
        and Android takes the same shape, so nothing is stretched. Free lets the window take any \
        shape. Used from the next start.";
    pub const FRAME_RATE: &str = "Frame rate";
    pub const FRAME_RATE_HINT: &str = "Android and games run up to this many frames per second. \
        Higher feels smoother and responds faster to touches, and uses more of the computer.";
    pub const FAST_RESPONSE: &str = "Fastest response";
    pub const FAST_RESPONSE_HINT: &str = "Shows what you do a little sooner, for games where \
        every moment counts. Movement may look less smooth.";
    pub fn hz(rate: u32) -> String {
        if rate == crate::config::NATIVE_REFRESH {
            NATIVE_HZ.to_owned()
        } else {
            format!("{rate} Hz")
        }
    }
    pub const NATIVE_HZ: &str = "Same as this screen";
    pub const SCREEN: &str = "Screen";
    pub const DISPLAY_PHONE: &str = "Phone";
    pub const DISPLAY_PHONE_HD: &str = "Phone, full HD";
    pub const DISPLAY_TABLET: &str = "Tablet";
    pub const BY: &str = "×";
    pub const USE_SIZE: &str = "Use this size";
    pub const USE_GPU: &str = "Use this computer's GPU";
    pub const SOUND: &str = "Sound";
    pub const SOUND_ON: &str = "On";
    pub const SOUND_MUTED: &str = "Muted";
    pub const SOUND_OFF: &str = "No sound card";
    pub const MICROPHONE: &str = "Let Android use this computer's microphone";
    pub const MICROPHONE_HINT: &str = "For voice chat. The microphone is on only while an app in \
        Android is recording. Needs a sound card. With the current Android image the sound has brief dropouts.";
    pub const GAMEPAD: &str = "Gamepads";
    pub const GAMEPAD_AUTO: &str = "If plugged in";
    pub const GAMEPADS_HINT: &str = "One for each player. \"If plugged in\" adds and removes them as you plug gamepads in \
         and out; a number keeps that many there.";
    pub fn gamepads_always(count: usize) -> String {
        format!("Always {count}")
    }
    pub const GAMEPAD_NEVER: &str = "Never";
    pub const NETWORK: &str = "Network";
    pub const NETWORK_ON: &str = "Internet";
    pub const ALLOW_QUIC: &str = "Allow QUIC";
    pub const HOST_LOOPBACK: &str = "Let apps reach this machine's localhost";
    pub const HOST_LOOPBACK_HINT: &str =
        "Every app in Android could then reach services meant only for this machine.";
    pub const ADB_PORT: &str = "adb port";
    pub const BLOCKLISTS: &str = "Blocklists";
    pub const ALLOWLISTS: &str = "Allowlists";
    pub const ONE_FILE_PER_LINE: &str = "One file per line";
    pub const KEYMAP_FILE: &str = "Key map";
    pub const KEYMAP_FOLDER: &str = "Key maps per app";
    pub const KEYMAP_FOLDER_HINT: &str =
        "A folder of <package>.toml maps; the map follows the app in front";
    pub const SETTINGS_SAVED: &str = "Saved.";
    pub const APPLIES_ON_RESTART: &str = "Settings apply when the emulator starts.";

    pub fn preset(label: &str, size: (u32, u32)) -> String {
        format!("{label} ({}×{})", size.0, size.1)
    }

    /// Where adb reaches an instance, or that it is off (port 0).
    pub fn adb_address(port: u16) -> String {
        if port == 0 {
            "Off".to_owned()
        } else {
            format!("127.0.0.1:{port}")
        }
    }

    /// An instance's Android image folder's name and its storage size, for its card.
    pub fn card_line(image: &str, gib: u64) -> String {
        let folder = std::path::Path::new(image).file_name().map_or_else(
            || NO_IMAGE.to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        format!("{folder} · {gib}{GIB}")
    }

    pub fn settings_for(name: &str) -> String {
        format!("Settings for {name}")
    }

    pub fn saved(path: &Path) -> String {
        format!("Saved {}", path.display())
    }

    pub fn instance_made(name: &str) -> String {
        format!("Instance \"{name}\" made. Start it with: proteus instance start {name}")
    }
}
