//! Turns a directory of AOSP virtual-device images into what the board boots: one GPT disk whose
//! partitions are the image files, a ramdisk made of the images' own ramdisks plus a small overlay,
//! and the bootconfig parameters Android's init needs to find its way around.
//!
//! The images are used as they are, read-only. Everything the guest writes goes to files in a separate
//! data directory, which are created on first use.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

#[cfg(target_arch = "aarch64")]
use arch::aarch64::layout;
use arch::android::bootimg::{self, BOOT_HEADER_LEN, VENDOR_HEADER_LEN};
use arch::android::{cpio, lz4};
use devices::disk::gpt::{self, Partition, SECTOR};
use devices::disk::{Disk, Source, guard};
use devices::virtio::blk::DiskImage;

use crate::config::AndroidOptions;
use crate::{VmmError, copy};

const MIB: u64 = 1 << 20;
/// The file in the data folder that an emulator locks while it runs on that folder.
pub(crate) const DATA_LOCK_FILE: &str = ".lock";

/// Slot the images are presented as. The image set has one copy of everything, so there is only "a".
const SLOT_SUFFIX: &str = "_a";
/// The guest's vsock address; the image's services expect 3, as on Cuttlefish.
pub const GUEST_CID: u64 = 3;

/// What a partition holds.
enum Contents {
    /// An image file from the images directory, read-only. `required` images must exist.
    Image { file: &'static str, required: bool },
    /// A file in the data directory, created empty at this size if missing. Android formats it itself.
    Scratch { file: &'static str, bytes: u64 },
    /// As `Scratch`, sized by the user.
    Userdata { file: &'static str },
    /// A file in the data directory made empty at every start, so the host gets back the space
    /// its last run wrote; for what is worth nothing after a restart.
    Fresh { file: &'static str, bytes: u64 },
    /// Where the grow hook asks for its writes to userdata to be all-or-nothing.
    GrowControl,
}

/// The swap partition's file, made empty at every start.
pub(crate) const SWAP_FILE: &str = "swap.img";

/// The disk layout, in order. Names are what Android's fstab and verified boot look up under
/// `/dev/block/by-name/`.
/// The data partition's file in an Android data folder.
pub(crate) const USERDATA_FILE: &str = "userdata.img";

const PARTITIONS: &[(&str, Contents)] = &[
    (
        "misc",
        Contents::Scratch {
            file: "misc.img",
            bytes: MIB,
        },
    ),
    (
        "frp",
        Contents::Scratch {
            file: "frp.img",
            bytes: MIB,
        },
    ),
    (
        "metadata",
        Contents::Scratch {
            file: "metadata.img",
            bytes: 64 * MIB,
        },
    ),
    (
        "boot_a",
        Contents::Image {
            file: "boot.img",
            required: false,
        },
    ),
    (
        "init_boot_a",
        Contents::Image {
            file: INIT_BOOT_IMAGE,
            required: true,
        },
    ),
    (
        "vendor_boot_a",
        Contents::Image {
            file: VENDOR_BOOT_IMAGE,
            required: true,
        },
    ),
    (
        "vbmeta_a",
        Contents::Image {
            file: "vbmeta.img",
            required: true,
        },
    ),
    (
        "vbmeta_system_a",
        Contents::Image {
            file: "vbmeta_system.img",
            required: false,
        },
    ),
    (
        "vbmeta_vendor_dlkm_a",
        Contents::Image {
            file: "vbmeta_vendor_dlkm.img",
            required: false,
        },
    ),
    (
        "vbmeta_system_dlkm_a",
        Contents::Image {
            file: "vbmeta_system_dlkm.img",
            required: false,
        },
    ),
    (
        "super",
        Contents::Image {
            file: "super.img",
            required: true,
        },
    ),
    (
        "userdata",
        Contents::Userdata {
            file: USERDATA_FILE,
        },
    ),
    // After every partition Android's own layout has, so none of theirs is renumbered.
    (
        crate::config::SWAP_PARTITION,
        Contents::Fresh {
            file: SWAP_FILE,
            bytes: crate::config::SWAP_PARTITION_BYTES,
        },
    ),
    (crate::config::GROW_CONTROL_PARTITION, Contents::GrowControl),
];

/// Set by setup to have the next assembly, and only that one, start the grow hook kept on
/// `/metadata`: a boot that fails with it is followed by one without.
pub static GROW_BOOT: AtomicBool = AtomicBool::new(false);
/// Set by setup once no earlier release's unguarded grow hook can run in this writable system.
pub static GROW_HOOK_CHECKED: AtomicBool = AtomicBool::new(false);
/// Set by assembly when the partition waits for that check, so that a restart makes it bigger.
pub static GROW_HELD: AtomicBool = AtomicBool::new(false);

/// The first-stage fstab, from the vendor's `ramdisk`, with the line that puts the grow hook's
/// init file over one of the image's. `None` if the ramdisk has no such fstab.
fn grow_fstab(ramdisk: &[u8], suffix: &str) -> Option<(String, Vec<u8>)> {
    let path = format!("{NORMAL_BOOT_ROOT}/system/etc/fstab.{suffix}");
    let mut fstab = cpio::find(&lz4::decompress(ramdisk)?, &path)?.to_vec();
    fstab.extend_from_slice(
        format!(
            "\n{} {} none bind nofail,first_stage_mount\n",
            crate::config::GROW_BOOT_RC,
            crate::config::GROW_BOOT_TARGET
        )
        .as_bytes(),
    );
    Some((path, fstab))
}

/// Whether the data folder has its own copy of the system, which may hold a grow hook.
pub fn has_own_system(data: &Path) -> bool {
    data.join(OWN_COPIES[0]).exists()
}

const INIT_BOOT_IMAGE: &str = "init_boot.img";
const VENDOR_BOOT_IMAGE: &str = "vendor_boot.img";

const FSTAB_SUFFIX_KEY: &str = "androidboot.fstab_suffix";

/// Bootconfig the VMM sets for every Android boot. The vendor's own bootconfig comes first and these
/// replace any key it also sets.
const BOOTCONFIG: &[(&str, &str)] = &[
    ("androidboot.slot_suffix", SLOT_SUFFIX),
    // The ramdisk also holds the recovery system; this selects the normal one.
    ("androidboot.force_normal_boot", "1"),
    // Unlocked: verified boot still sets up dm-verity, but does not need a bootloader's seal.
    ("androidboot.verifiedbootstate", "orange"),
    (FSTAB_SUFFIX_KEY, "cf.f2fs.hctr2"),
    ("androidboot.serialno", "EMU0001"),
    // The image carries several implementations of these services and picks one by name. The ones
    // chosen here run entirely inside the guest; the image's defaults need helper programs on the host.
    (
        "androidboot.vendor.apex.com.android.hardware.keymint",
        "com.android.hardware.keymint.rust_nonsecure",
    ),
    (
        "androidboot.vendor.apex.com.android.hardware.gatekeeper",
        "com.android.hardware.gatekeeper.nonsecure",
    ),
    (
        "androidboot.vendor.apex.com.android.hardware.graphics.composer",
        "com.android.hardware.graphics.composer.ranchu",
    ),
    (
        "androidboot.vendor.apex.com.google.emulated.camera.provider.hal",
        "com.google.emulated.camera.provider.hal",
    ),
    ("androidboot.enable_confirmationui", "0"),
    ("androidboot.cuttlefish_service_bluetooth_checker", "false"),
    // Graphics drawn by the guest's CPU and shown through the display device's 2D commands:
    // ANGLE on top of the SwiftShader Vulkan driver ("pastel"), Vulkan 1.2, OpenGL ES 3.1.
    ("androidboot.hardware.gralloc", "minigbm"),
    ("androidboot.hardware.hwcomposer", "ranchu"),
    ("androidboot.hardware.hwcomposer.display_finder_mode", "drm"),
    (
        "androidboot.hardware.hwcomposer.display_framebuffer_format",
        "rgba",
    ),
    ("androidboot.hardware.egl", "angle"),
    ("androidboot.hardware.vulkan", "pastel"),
    ("androidboot.cpuvulkan.version", "4202496"),
    ("androidboot.opengles.version", "196609"),
    ("androidboot.lcd_density", "320"),
    // The network card is used as it is, as wired Ethernet, which Android brings up by itself.
    // (The image can also wrap it as a Wi-Fi network, "virt_wifi", but then Wi-Fi has to be
    // switched on and joined by hand before anything can reach the guest.)
    ("androidboot.wifi_impl", "none"),
    ("androidboot.wifi_mac_prefix", "5554"),
    ("androidboot.setupwizard_mode", "DISABLED"),
    ("androidboot.enable_bootanimation", "1"),
    // Software rendering is slow; the image scales its watchdog timeouts by this.
    ("androidboot.hw_timeout_multiplier", "3"),
    // Services that refuse to start without these. Nothing on the host listens on the port, and
    // there is no thread radio; the lights service only needs a port it is allowed to bind.
    ("androidboot.vsock_lights_port", "6900"),
    ("androidboot.vsock_lights_cid", "3"),
    ("androidboot.modem_simulator_ports", "9600"),
    ("androidboot.openthread_node_id", "1"),
];
/// Terminals (`/dev/hvc0` and up) the image's hardware services open at start. Most would talk to
/// helper programs that this emulator does not have; the services only need the terminals to exist.
pub const CONSOLE_PORTS: usize = 20;
/// The terminal the image writes its system log to.
pub const LOGCAT_PORT: usize = 2;
/// Amount of RAM as Android's memory tuning reads it, in whole megabytes with this suffix.
const DDR_SIZE_KEY: &str = "androidboot.ddr_size";
const DDR_SIZE_SUFFIX: &str = "MB";
/// With a serial port, init runs a shell on it; the device is the one `SERIAL_CONSOLE_ARG` names.
const CONSOLE_ON: &[(&str, &str)] = &[
    ("androidboot.console", "ttyS0"),
    ("androidboot.serialconsole", "1"),
];
const CONSOLE_OFF: &[(&str, &str)] = &[("androidboot.serialconsole", "0")];
/// Drawing through gfxstream on the host's GPU instead of in software: the image's gfxstream Vulkan
/// driver, ANGLE on top of it, and no CPU Vulkan. These are the values Google's Cuttlefish launcher
/// uses for its `gfxstream_guest_angle` mode; they replace the software ones in `BOOTCONFIG`. The
/// launcher also picks a Vulkan APEX variant, but only when the image has several; the prebuilt image
/// has one, and naming a variant it lacks keeps the APEX from mounting at all.
const GPU_GFXSTREAM: &[(&str, &str)] = &[
    ("androidboot.hardware.vulkan", "ranchu"),
    ("androidboot.hardware.egl", "angle"),
    ("androidboot.cpuvulkan.version", "0"),
    ("androidboot.hardware.gltransport", "virtio-gpu-asg"),
    ("androidboot.hw_timeout_multiplier", "1"),
];
/// The first device `virtio_mmio.device=` creates, as init names it: its path under
/// `/sys/devices/platform/`, where the kernel puts command-line devices under a parent of their own.
#[cfg(not(target_arch = "aarch64"))]
const BOOT_DEVICE_FROM_CMDLINE: &str = "virtio-mmio-cmdline/virtio-mmio.0";
/// Tells init which block device holds the named partitions: the disk in virtio slot 0.
const BOOT_DEVICES_KEY: &str = "androidboot.boot_devices";
/// Kernel arguments the vendor image asks for that this board must not pass on.
/// The guest kernel is built without the Rust binder driver.
const CMDLINE_DROPPED: &[&str] = &["binder.impl=rust"];

/// The image set ships kernel modules for its own kernel build. This board's kernel has every driver
/// it needs built in and cannot load those modules, so the list of modules to load is replaced by an
/// empty one.
const MODULE_LOAD_LIST: &str = "lib/modules/modules.load";

/// With this file in its ramdisk (and the device unlocked, as `androidboot.verifiedbootstate`
/// says), init reads `DEBUG_PROPS` last of all its property files, so the values there replace
/// the image's, read-only ones included. Init looks for both after it has moved into the
/// normal-boot root (`NORMAL_BOOT_ROOT`), so they go there as well as at the top.
const FORCE_DEBUGGABLE: &str = "force_debuggable";
const DEBUG_PROPS: &str = "adb_debug.prop";
const NORMAL_BOOT_ROOT: &str = "first_stage_ramdisk";

/// The property file init reads `props` from.
fn prop_file(props: &[(&str, &str)]) -> String {
    props
        .iter()
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect()
}

/// What the images contribute to the boot, besides the disk.
pub struct AndroidBoot {
    /// Ramdisk archives, in the order the kernel must unpack them.
    pub ramdisks: Vec<(arch::BootFile, Range<u64>)>,
    pub overlay: Vec<u8>,
    pub bootconfig: Vec<(String, String)>,
    pub cmdline: String,
}

fn file_error(path: &Path) -> impl FnOnce(std::io::Error) -> VmmError + '_ {
    move |source| VmmError::File {
        path: path.to_owned(),
        source,
    }
}

/// Images `--writable-system` gives each instance a copy of: the system partitions, and the
/// verified-boot metadata, where Android records that verity is off so it can overlay them.
const OWN_COPIES: [&str; 5] = [
    "super.img",
    "vbmeta.img",
    "vbmeta_system.img",
    "vbmeta_vendor_dlkm.img",
    "vbmeta_system_dlkm.img",
];
/// Beside the copy: which image it was made from (length and modification time), so a changed
/// image is copied again instead of mixing its system with another version's boot images.
const COPY_SOURCE_SUFFIX: &str = ".source";

/// `copy`, writable, made from the image at `original` if it is missing or was made from another
/// version of it. Android's sparse format is unpacked; holes stay holes, so on APFS the copy takes
/// only the space the partitions really use.
fn own_copy(original: &Path, copy: &Path) -> Result<Disk, VmmError> {
    let stamp = |path: &Path| -> Option<String> {
        let meta = std::fs::metadata(path).ok()?;
        let modified = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some(format!("{} {}", meta.len(), modified.as_secs()))
    };
    let mut marker = copy.as_os_str().to_owned();
    marker.push(COPY_SOURCE_SUFFIX);
    let marker = PathBuf::from(marker);
    let wanted = stamp(original).ok_or_else(|| VmmError::File {
        path: original.to_owned(),
        source: std::io::Error::from(std::io::ErrorKind::NotFound),
    })?;
    let current = std::fs::read_to_string(&marker).ok();
    if !copy.is_file() || current.as_deref() != Some(wanted.as_str()) {
        if copy.is_file() {
            // Said aloud: what was written into the old copy (a writable system) goes with it.
            log::warn!("{}", copy::system_copy_replaced(copy));
        } else {
            log::info!("{}", copy::system_copy_made(copy));
        }
        let (source, _) =
            devices::disk::open_image(original, false).map_err(file_error(original))?;
        // Made under another name, so a stopped copy is never taken for a whole one.
        let partial = crate::instance::partial(copy);
        let mut out = File::create(&partial).map_err(file_error(&partial))?;
        source.write_to(&mut out).map_err(file_error(&partial))?;
        out.sync_all().map_err(file_error(&partial))?;
        std::fs::rename(&partial, copy).map_err(file_error(copy))?;
        std::fs::write(&marker, &wanted).map_err(file_error(&marker))?;
    }
    let (mut disk, _) = devices::disk::open_image(copy, true).map_err(file_error(copy))?;
    disk.pad_to(SECTOR);
    Ok(disk)
}

fn image(path: &Path) -> Result<Disk, VmmError> {
    let (mut disk, _) = devices::disk::open_image(path, false).map_err(file_error(path))?;
    disk.pad_to(SECTOR);
    Ok(disk)
}

fn scratch(path: &Path, bytes: u64) -> Result<Disk, VmmError> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(file_error(path))?;
    let len = file.metadata().map_err(file_error(path))?.len();
    // A new file gets its size; an existing one keeps whatever size it was created with.
    let len = if len == 0 {
        file.set_len(bytes).map_err(file_error(path))?;
        bytes
    } else {
        len
    };
    let mut disk = Disk::from_file(file, len, true);
    disk.pad_to(SECTOR);
    Ok(disk)
}

/// A partition whose contents never outlive a run: the file is emptied (its space goes back to
/// the host) and made `bytes` long again, sparse.
fn fresh(path: &Path, bytes: u64) -> Result<Disk, VmmError> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(file_error(path))?;
    file.set_len(bytes).map_err(file_error(path))?;
    let mut disk = Disk::from_file(file, bytes, true);
    disk.pad_to(SECTOR);
    Ok(disk)
}

/// The data partition: made at `bytes`, or grown to it when it is smaller. Android grows its
/// filesystem into the new room itself, at its next boot (`guest/f2fs-resize`, installed by
/// setup). It is cut down to `bytes` only once Android has shrunk its filesystem to fit and setup
/// noted the size that has (`SHRUNK_FILE`); never below that, which would cut off data.
fn userdata(path: &Path, bytes: u64, hook_checked: bool) -> Result<Disk, VmmError> {
    // A grow the last run did not finish is dropped, or its commit finished, before anything else.
    let side = path.with_file_name(crate::config::GROW_SIDE_FILE);
    guard::recover(path, &side).map_err(file_error(&side))?;
    let shrunk = path.with_file_name(crate::config::SHRUNK_FILE);
    let fits = std::fs::read_to_string(&shrunk)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .is_some_and(|filesystem| filesystem <= bytes);
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > bytes
        && fits
    {
        log::warn!("{}", copy::userdata_shrunk(meta.len(), bytes));
        File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_len(bytes))
            .map_err(file_error(path))?;
    }
    // Done, or no longer wanted (the size was set back up): either way the note has had its use.
    if shrunk.exists() && std::fs::metadata(path).is_ok_and(|meta| meta.len() <= bytes) {
        let _ = std::fs::remove_file(&shrunk);
    }
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > 0
        && meta.len() < bytes
    {
        // A writable system may hold an earlier release's grow hook, which grows unguarded:
        // the partition stays as it is until setup has seen to that in this run.
        if path.parent().is_some_and(has_own_system) && !hook_checked {
            log::warn!("{}", copy::GROW_WAITS);
            return guarded(path, meta.len(), side);
        }
        log::warn!("{}", copy::userdata_grown(meta.len(), bytes));
        File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_len(bytes))
            .map_err(file_error(path))?;
    }
    guarded(path, bytes, side)
}

/// As `scratch`, with the guard the grow hook uses (`devices::disk::guard`).
fn guarded(path: &Path, bytes: u64, side: PathBuf) -> Result<Disk, VmmError> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(file_error(path))?;
    let mut len = file.metadata().map_err(file_error(path))?.len();
    if len == 0 {
        file.set_len(bytes).map_err(file_error(path))?;
        len = bytes;
    }
    let mut disk = Disk::default();
    let guard = guard::Guard::new(Arc::new(file), len, side);
    disk.push(len, Source::Guarded(Arc::new(Mutex::new(guard))));
    disk.pad_to(SECTOR);
    Ok(disk)
}

fn read_header<const N: usize>(path: &Path) -> Result<(File, [u8; N], u64), VmmError> {
    let mut file = File::open(path).map_err(file_error(path))?;
    let len = file.seek(SeekFrom::End(0)).map_err(file_error(path))?;
    file.rewind().map_err(file_error(path))?;
    let mut header = [0u8; N];
    let read = file.read(&mut header).map_err(file_error(path))?;
    // A short file leaves zeros, which the header check then rejects by its magic.
    let _ = read;
    Ok((file, header, len))
}

/// `key=value` lines as the vendor image stores them. Values may be quoted.
fn parse_bootconfig(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| {
            (
                key.trim().to_owned(),
                value.trim().trim_matches('"').to_owned(),
            )
        })
        .collect()
}

fn set(params: &mut Vec<(String, String)>, key: &str, value: &str) {
    params.retain(|(existing, _)| existing != key);
    params.push((key.to_owned(), value.to_owned()));
}

/// Bootconfig that depends on how this machine is set up rather than on the image.
pub fn machine_bootconfig(serial: bool, ram_bytes: u64, gpu: bool) -> Vec<(String, String)> {
    let console = if serial { CONSOLE_ON } else { CONSOLE_OFF };
    let graphics = if gpu { GPU_GFXSTREAM } else { &[] };
    let ddr = format!("{}{DDR_SIZE_SUFFIX}", ram_bytes / MIB);
    console
        .iter()
        .chain(graphics)
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .chain([(DDR_SIZE_KEY.to_owned(), ddr)])
        .collect()
}

/// Data folders this process has locked. The lock lasts as long as the file is open, so they stay
/// open until the process ends or `unlock_data`.
static DATA_LOCKS: Mutex<Vec<(PathBuf, File)>> = Mutex::new(Vec::new());

/// Takes the lock on `data` that a running emulator holds, for as long as the returned file is
/// open. `None` when this process already holds it.
pub(crate) fn claim_data(data: &Path) -> Result<Option<File>, VmmError> {
    let path = data.join(DATA_LOCK_FILE);
    let locks = DATA_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    if locks.iter().any(|(held, _)| *held == path) {
        return Ok(None);
    }
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(file_error(&path))?;
    if crate::try_lock(&file).is_err() {
        return Err(VmmError::Config(copy::DATA_DIR_LOCKED));
    }
    Ok(Some(file))
}

/// Takes the exclusive lock on `data`, so that two emulators never write the same disk images.
fn lock_data(data: &Path) -> Result<(), VmmError> {
    // A guest reboot assembles again in the same process, which already holds the lock.
    if let Some(file) = claim_data(data)? {
        let mut locks = DATA_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
        locks.push((data.join(DATA_LOCK_FILE), file));
    }
    Ok(())
}

/// Lets go of `data`, whose machine has ended.
#[cfg(host_board)]
pub(crate) fn unlock_data(data: &Path) {
    let path = data.join(DATA_LOCK_FILE);
    let mut locks = DATA_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    locks.retain(|(held, _)| *held != path);
}

pub fn assemble(options: &AndroidOptions) -> Result<(DiskImage, AndroidBoot), VmmError> {
    std::fs::create_dir_all(&options.data).map_err(file_error(&options.data))?;
    lock_data(&options.data)?;
    let image_path = |file: &str| -> PathBuf { options.images.join(file) };

    let mut partitions = Vec::new();
    for (name, contents) in PARTITIONS {
        let disk = match contents {
            Contents::Image { file, .. }
                if options.writable_system
                    && OWN_COPIES.contains(file)
                    && image_path(file).exists() =>
            {
                own_copy(&image_path(file), &options.data.join(file))?
            }
            Contents::Image { file, required } => {
                let path = image_path(file);
                if !required && !path.exists() {
                    continue;
                }
                // An empty file is a download that stopped: named here, where the disk's
                // layout would only say that a size is not whole sectors.
                if std::fs::metadata(&path).is_ok_and(|meta| meta.len() == 0) {
                    return Err(file_error(&path)(std::io::ErrorKind::UnexpectedEof.into()));
                }
                image(&path)?
            }
            Contents::Scratch { file, bytes } => scratch(&options.data.join(file), *bytes)?,
            Contents::Fresh { file, bytes } => fresh(&options.data.join(file), *bytes)?,
            Contents::Userdata { file } => {
                let checked = options.writable_system && GROW_HOOK_CHECKED.load(Ordering::Relaxed);
                let path = options.data.join(file);
                // Not without the writable system: no restart could check the hook then.
                let held = options.writable_system
                    && !checked
                    && has_own_system(&options.data)
                    && std::fs::metadata(&path)
                        .is_ok_and(|image| image.len() < options.userdata_bytes);
                GROW_HELD.store(held, Ordering::Relaxed);
                userdata(&path, options.userdata_bytes, checked)?
            }
            Contents::GrowControl => partitions
                .iter()
                .find(|partition: &&Partition| partition.name == "userdata")
                .map(|data| Disk::control_of(&data.contents, MIB))
                .unwrap_or_default(),
        };
        partitions.push(Partition {
            name: (*name).to_owned(),
            contents: disk,
        });
    }
    let disk = gpt::assemble(partitions).map_err(|err| VmmError::Device(err.to_string()))?;

    let init_boot_path = image_path(INIT_BOOT_IMAGE);
    let (init_boot, header, len) = read_header::<BOOT_HEADER_LEN>(&init_boot_path)?;
    let generic = bootimg::boot_ramdisk(&header, len)?;

    let vendor_boot_path = image_path(VENDOR_BOOT_IMAGE);
    let (mut vendor_boot, header, len) = read_header::<VENDOR_HEADER_LEN>(&vendor_boot_path)?;
    let vendor = bootimg::vendor_boot(&header, len)?;
    let mut vendor_bootconfig =
        vec![0u8; (vendor.bootconfig.end - vendor.bootconfig.start) as usize];
    vendor_boot
        .seek(SeekFrom::Start(vendor.bootconfig.start))
        .map_err(file_error(&vendor_boot_path))?;
    vendor_boot
        .read_exact(&mut vendor_bootconfig)
        .map_err(file_error(&vendor_boot_path))?;

    let mut bootconfig = parse_bootconfig(&String::from_utf8_lossy(&vendor_bootconfig));
    for (key, value) in BOOTCONFIG {
        set(&mut bootconfig, key, value);
    }
    // The platform device of the disk in slot 0, as it is named under /sys/devices/platform: by
    // address when a device tree describes it, by number when the command line does.
    #[cfg(target_arch = "aarch64")]
    let boot_device = format!("{:x}.virtio_mmio", layout::virtio_mmio_base(0));
    #[cfg(not(target_arch = "aarch64"))]
    let boot_device = BOOT_DEVICE_FROM_CMDLINE.to_owned();
    set(&mut bootconfig, BOOT_DEVICES_KEY, &boot_device);

    let cmdline: Vec<&str> = vendor
        .cmdline
        .split_whitespace()
        .filter(|arg| !CMDLINE_DROPPED.contains(arg))
        .collect();
    let mut overlay = cpio::Archive::default();
    overlay.file(MODULE_LOAD_LIST, b"");
    if let Some(props) = options.phone {
        let props = prop_file(props);
        overlay.dir(NORMAL_BOOT_ROOT);
        for root in ["", NORMAL_BOOT_ROOT] {
            let at = |name: &str| [root, name].join(if root.is_empty() { "" } else { "/" });
            overlay.file(&at(FORCE_DEBUGGABLE), b"");
            overlay.file(&at(DEBUG_PROPS), props.as_bytes());
        }
    }

    if GROW_BOOT.swap(false, Ordering::Relaxed) {
        let mut ramdisk = vec![0u8; (vendor.ramdisk.end - vendor.ramdisk.start) as usize];
        vendor_boot
            .seek(SeekFrom::Start(vendor.ramdisk.start))
            .and_then(|_| vendor_boot.read_exact(&mut ramdisk))
            .map_err(file_error(&vendor_boot_path))?;
        let suffix = bootconfig.iter().find(|(key, _)| key == FSTAB_SUFFIX_KEY);
        match suffix.and_then(|(_, suffix)| grow_fstab(&ramdisk, suffix)) {
            Some((path, fstab)) => {
                overlay.file(&path, &fstab);
            }
            None => log::warn!("{}", copy::GROW_NO_FSTAB),
        }
    }

    let boot = AndroidBoot {
        // `BootFile` is `File` itself on Unix, so the conversion only does something on Windows.
        #[allow(clippy::useless_conversion)]
        ramdisks: vec![
            (init_boot.into(), generic),
            (vendor_boot.into(), vendor.ramdisk),
        ],
        // The image ramdisks before it are LZ4 legacy archives, so this one has to be as well.
        overlay: lz4::stored(&overlay.finish()),
        bootconfig,
        cmdline: cmdline.join(" "),
    };
    Ok((
        DiskImage::from_disk(disk, false, copy::ANDROID_DISK_ID),
        boot,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A factory reset from the window asks for the lock its own process holds.
    #[test]
    fn the_process_holding_a_data_folder_is_not_refused_it() {
        let dir = std::env::temp_dir().join(format!("proteus-claim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        lock_data(&dir).unwrap();
        assert!(claim_data(&dir).unwrap().is_none());
        lock_data(&dir).unwrap();
    }

    #[test]
    fn phone_properties_are_one_per_line() {
        assert_eq!(
            prop_file(&[("ro.product.model", "SM-S948B"), ("ro.soc.model", "SM8850")]),
            "ro.product.model=SM-S948B\nro.soc.model=SM8850\n"
        );
    }

    #[test]
    fn a_data_folder_is_locked_by_one_emulator_at_a_time() {
        let dir = std::env::temp_dir().join(format!("proteus-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        // Someone else (another file description, as another emulator would have) holds `other`.
        let held = File::create(other.join(DATA_LOCK_FILE)).unwrap();
        held.try_lock().unwrap();
        assert!(matches!(lock_data(&other), Err(VmmError::Config(_))));
        lock_data(&dir).unwrap();
        // A guest reboot assembles again in this process, which already holds the lock.
        lock_data(&dir).unwrap();
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_data_partition_grows_when_asked_and_shrinks_only_to_what_android_made_fit() {
        let path = std::env::temp_dir().join(format!("proteus-grow-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let len = |path: &Path| std::fs::metadata(path).unwrap().len();
        userdata(&path, 8 * MIB, false).unwrap();
        assert_eq!(len(&path), 8 * MIB);
        std::fs::write(&path, b"kept").unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(8 * MIB)
            .unwrap();
        userdata(&path, 16 * MIB, false).unwrap();
        assert_eq!(len(&path), 16 * MIB);
        assert_eq!(&std::fs::read(&path).unwrap()[..4], b"kept");
        userdata(&path, 4 * MIB, false).unwrap();
        assert_eq!(len(&path), 16 * MIB, "no shrink without Android's word");
        // Android shrank its filesystem to 6 MiB: a cut to 4 MiB would lose data, so none.
        let shrunk = path.with_file_name(crate::config::SHRUNK_FILE);
        std::fs::write(&shrunk, (6 * MIB).to_string()).unwrap();
        userdata(&path, 4 * MIB, false).unwrap();
        assert_eq!(len(&path), 16 * MIB, "never below the filesystem");
        // Asked for 8 MiB, which the filesystem fits in: cut, data kept, note used up.
        userdata(&path, 8 * MIB, false).unwrap();
        assert_eq!(len(&path), 8 * MIB);
        assert_eq!(&std::fs::read(&path).unwrap()[..4], b"kept");
        assert!(!shrunk.exists());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_writable_system_grows_only_once_its_hook_is_checked() {
        let dir = std::env::temp_dir().join(format!("proteus-hook-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(USERDATA_FILE);
        userdata(&path, 8 * MIB, false).unwrap();
        std::fs::write(dir.join(OWN_COPIES[0]), b"").unwrap();
        userdata(&path, 16 * MIB, false).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 8 * MIB);
        userdata(&path, 16 * MIB, true).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 16 * MIB);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_grow_boot_adds_its_line_to_the_images_fstab() {
        let mut ramdisk = cpio::Archive::default();
        ramdisk.file("first_stage_ramdisk/system/etc/fstab.x", b"image lines");
        let ramdisk = lz4::stored(&ramdisk.finish());
        let (path, fstab) = grow_fstab(&ramdisk, "x").unwrap();
        assert_eq!(path, "first_stage_ramdisk/system/etc/fstab.x");
        let fstab = String::from_utf8(fstab).unwrap();
        assert!(fstab.starts_with("image lines\n"));
        assert!(fstab.ends_with("none bind nofail,first_stage_mount\n"));
        assert_eq!(grow_fstab(&ramdisk, "other"), None);
    }

    #[test]
    fn the_swap_partition_starts_empty_at_every_start() {
        let path = std::env::temp_dir().join(format!("proteus-fresh-{}", std::process::id()));
        std::fs::write(&path, b"last run").unwrap();
        let disk = fresh(&path, 4 * MIB).unwrap();
        assert_eq!(disk.len(), 4 * MIB);
        assert!(std::fs::read(&path).unwrap().iter().all(|byte| *byte == 0));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn machine_bootconfig_follows_the_serial_port_and_ram_size() {
        let with = machine_bootconfig(true, 4096 * MIB, false);
        assert!(with.contains(&("androidboot.console".to_owned(), "ttyS0".to_owned())));
        assert!(with.contains(&("androidboot.serialconsole".to_owned(), "1".to_owned())));
        assert!(with.contains(&("androidboot.ddr_size".to_owned(), "4096MB".to_owned())));
        let without = machine_bootconfig(false, 2048 * MIB, false);
        let accelerated = machine_bootconfig(false, 2048 * MIB, true);
        let value = |key: &str| {
            let found = accelerated.iter().find(|(k, _)| k == key);
            found.map(|(_, v)| v.as_str())
        };
        assert_eq!(value("androidboot.hardware.vulkan"), Some("ranchu"));
        assert_eq!(value("androidboot.cpuvulkan.version"), Some("0"));
        assert!(without.contains(&("androidboot.serialconsole".to_owned(), "0".to_owned())));
        assert!(!without.iter().any(|(key, _)| key == "androidboot.console"));
    }

    #[test]
    fn vendor_bootconfig_lines_are_split_at_the_first_equals_sign() {
        let parsed = parse_bootconfig(
            "androidboot.hardware=cutf_cvm\nkernel.x.y = \"16384\"\n\nnot a pair\na=b=c\n",
        );
        assert_eq!(
            parsed,
            [
                ("androidboot.hardware".to_owned(), "cutf_cvm".to_owned()),
                ("kernel.x.y".to_owned(), "16384".to_owned()),
                ("a".to_owned(), "b=c".to_owned()),
            ]
        );
    }

    #[test]
    fn bootconfig_comments_and_blank_lines_are_skipped() {
        let parsed = parse_bootconfig("# a = b\n\n  # c = d\nk=v\n");
        assert_eq!(parsed, [("k".to_owned(), "v".to_owned())]);
    }

    #[test]
    fn setting_a_key_replaces_the_vendor_value() {
        let mut params =
            parse_bootconfig("androidboot.serialno=VENDOR\nandroidboot.hardware=cutf_cvm\n");
        set(&mut params, "androidboot.serialno", "EMU0001");
        assert_eq!(
            params,
            [
                ("androidboot.hardware".to_owned(), "cutf_cvm".to_owned()),
                ("androidboot.serialno".to_owned(), "EMU0001".to_owned()),
            ]
        );
    }

    #[test]
    fn every_partition_name_fits_a_gpt_entry_and_is_unique() {
        let names: Vec<&str> = PARTITIONS.iter().map(|(name, _)| *name).collect();
        assert!(names.iter().all(|name| name.len() <= 36));
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len());
    }
}
