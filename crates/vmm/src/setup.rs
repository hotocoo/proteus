//! What the emulator does to Android once it has booted: stops the image's own log streaming when
//! nobody reads it (it costs about one guest CPU), switches Bluetooth off (the board has no
//! Bluetooth controller, so the stack crashes and restarts every few seconds), switches UWB off
//! (its failure files bug reports with screenshots), turns off what a game machine does not need
//! (ad services, printing, screensavers), gives Android back the panel's own shape when there is
//! no window to give it one, and installs the apps a release carries beside the program (`apps/`,
//! such as an app store) the first time a data folder boots.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::thread::JoinHandle;

use crate::adb;
use crate::android::{GROW_BOOT, GROW_HELD, GROW_HOOK_CHECKED};
use crate::config::{
    ANON_TRIM_MAX_KIB, ANON_TRIM_MIN_KIB, AUDIO_HAL_FIX_TIMEOUT, AUDIO_HAL_RESTART,
    AUDIO_HAL_SETTLE, BOOT_SLOW, BUNDLED_APPS_DIR, CACHE_TRIM_PERIOD, CACHE_TRIM_SHARE,
    GROW_BOOT_DIR, GROW_BOOT_RC, GROW_BOOT_SCRIPT, GROW_BOOT_TARGET, GROW_BOOT_TOOL, GROW_HOOK_DIR,
    GROW_HOOK_GUEST, GROW_LOG_GUEST, GROW_LOG_LINES, GROW_MIN_BLOCKS, GROW_SCRIPT_GUEST, GROW_TOOL,
    GROW_TOOL_GUEST, GUEST_APP_FRAME, GUEST_COMPOSE_MARGIN, HOST_DISK_LOW_BYTES,
    INSTALLED_APPS_FILE, NO_NETWORK_CHECKS, SETUP_POLL, SETUP_TIMEOUT, SHADER_CACHE_BYTES,
    STORAGE_LOW_BYTES, STORAGE_LOW_PERCENT, SWAP_PARTITION, ZRAM_WRITEBACK_PERIOD,
};
use crate::copy;
use crate::ctl::Controller;
use crate::trouble::{self, Note};
#[cfg(target_arch = "aarch64")]
use arch::aarch64::layout::virtio_mmio_base;
#[cfg(target_arch = "x86_64")]
use arch::x86_64::layout::virtio_mmio_base;

/// Prints `1` once Android has finished booting.
const BOOT_COMPLETED: &str = "getprop sys.boot_completed";
const BOOTED: &str = "1";
/// Stops Cuttlefish's `seriallogging` service, which copies every log line to a console port.
const STOP_LOG_STREAM: &str = "su 0 stop seriallogging";
/// Switches Bluetooth off and keeps it off: the image's Bluetooth stack aborts with "Can't start
/// HAL" when it finds no controller, and Android starts it again at once.
const BLUETOOTH_OFF: &str = "cmd bluetooth_manager disable; settings put global bluetooth_on 0; \
     settings put global ble_scan_always_enabled 0";
/// Switches UWB off: the board has no UWB radio, the service fails to start, and on that error
/// Android files a bug report (a screenshot and about half a minute of work) and shows a
/// notification for it. Reports it already made are deleted, and their notification goes with
/// the shell app's.
const UWB_OFF: &str = "cmd uwb disable-uwb; \
     device_config put uwb device_error_bugreport_enabled false; \
     su 0 rm -rf /data/user_de/0/com.android.shell/files/bugreports; \
     am force-stop com.android.shell";
/// Turns off parts of the image a game machine has no use for, every boot (an update of the image
/// could bring them back): Android's ad services and the on-device ad and learning services that
/// feed them, remote key provisioning (it calls Google's servers), device-lock financing, printing,
/// screensavers, satellite messaging, demo and tracing apps, and phone extras with no modem or
/// SIM behind them (SMS, emergency broadcasts, carrier calling setup), the stock calendar and
/// camera, work-profile setup, diagnostics and app-link checking. `pm enable <package>` brings one
/// back. Packages the image does not have, or will not let go, are skipped.
const GAMING_TRIM: &str = "for package in \
     com.android.adservices.api com.android.federatedcompute.services \
     com.android.ondevicepersonalization.services com.android.rkpdapp \
     com.android.devicelockcontroller com.android.printspooler com.android.bips \
     com.android.printservice.recommendation com.android.dreams.basic \
     com.android.dreams.phototable com.google.android.telephony.satellite \
     com.android.threadnetwork.demoapp com.android.traceur com.android.wallpaper.livepicker \
     com.android.messaging com.android.cellbroadcastreceiver \
     com.android.cellbroadcastreceiver.module com.android.imsserviceentitlement \
     com.android.calendar com.android.providers.calendar com.android.camera2 \
     com.android.managedprovisioning com.android.devicediagnostics \
     com.android.statementservice; \
     do pm disable-user --user 0 $package >/dev/null 2>&1; done";
/// Stops the image's Thread network services. They are Cuttlefish's, made for its host tools,
/// and exit without its simulated radio, so init restarts them every five seconds for good. The
/// cellular radio service stays: it talks to `crate::modem`, which answers as a modem with no SIM.
const RADIOS_OFF: &str = "su 0 cmd thread_network disable; \
     su 0 cmd thread_network force-stop-ot-daemon enabled; \
     su 0 setprop ctl.stop vendor.threadnetwork_hal";
/// Keeps little unwritten data in the guest. By default Linux holds up to a fifth of RAM (1.6 GB
/// with 8 GB) in its cache before writing it out, and a machine that stops without a clean
/// shutdown loses all of it: a game download went back from 4.8 to 3.6 GB that way. With these,
/// at most a few seconds' worth is ever at risk, and disk writes come in a steady stream.
const DIRTY_LIMITS: &str = "su 0 sh -c 'echo 33554432 > /proc/sys/vm/dirty_background_bytes; \
     echo 268435456 > /proc/sys/vm/dirty_bytes; echo 500 > /proc/sys/vm/dirty_expire_centisecs; \
     echo 100 > /proc/sys/vm/dirty_writeback_centisecs'";
/// Gives the Mac back disk space Android freed before the disk took discards (or while a run
/// stopped before its discards went out). Deletes after this are discarded as they happen;
/// space freed earlier stays in the image file until something tells the disk. `fstrim` alone
/// frees nothing then: f2fs's checkpoint says the free space is already trimmed. Android's idle
/// maintenance first collects half-used segments and so discards them; Android runs it only on
/// an idle phone, which an emulator never is. vold runs it in the background, so boot goes on.
const RECLAIM_FREED_SPACE: &str = "sm idle-maint run";
/// Lets go of Android's clean file cache once it holds more than `CACHE_TRIM_SHARE` of the
/// guest's RAM; the emulator runs it every `CACHE_TRIM_PERIOD`. Each byte of guest RAM is host
/// memory, and a game download fills the cache with files nobody reads again (6.4 of 8 GB in one
/// case), which the Mac then swaps out. That cache is a second copy: the Mac caches the disk image
/// itself, in memory it can drop and does not charge to this process, so a dropped file comes back
/// from there quickly. Freed pages go back to the host through the balloon.
///
/// Only the excess goes, coldest pages first (`memory.reclaim`, no swapping), and never more than
/// the inactive part, so files in use stay. Dropping the whole cache also threw out the files a
/// game was streaming from, and the guest stalled for seconds reading them back, once a minute.
/// Shared memory counts as cache but cannot be dropped, so it is left out of the sum. Kernels
/// without `memory.reclaim` still drop the whole cache.
fn cache_trim() -> String {
    format!(
        "su 0 sh -c 'set -- $(grep MemTotal /proc/meminfo); total=$2; \
         set -- $(grep ^Cached /proc/meminfo); cached=$2; \
         set -- $(grep ^Shmem: /proc/meminfo); shmem=$2; \
         set -- $(grep \"^Inactive(file)\" /proc/meminfo); inactive=$2; \
         extra=$((cached - shmem - total / {CACHE_TRIM_SHARE})); \
         [ $extra -le $inactive ] || extra=$inactive; [ $extra -gt 0 ] || exit 0; \
         if [ -e {MEMORY_RECLAIM} ]; then echo \"${{extra}}K swappiness=0\" > {MEMORY_RECLAIM}; \
         else echo 1 > /proc/sys/vm/drop_caches; fi'"
    )
}
/// Moves memory nobody has touched lately into zram, compressed, once the kernel has marked it
/// inactive; the emulator runs it with `cache_trim`. Apps in the background keep memory they
/// will not need for a while, all of it host memory while it sits in the guest uncompressed;
/// compressed it takes about 2.4 times less, and the guest's freed pages go back to the host. Only
/// the inactive list goes, at most `config::ANON_TRIM_MAX_KIB` a time, so no single pass stalls
/// the guest long.
///
/// The apps in front (the top-app cpuset) are left alone: trimmed, Wuthering Waves had 3 GB in
/// zram and read it back in bursts of 40,000 pages a second as it walked, and each burst held up
/// a frame by 30 to 80 ms. Each other app's memory cgroup, and the system's, is trimmed in turn.
fn cold_memory_trim() -> String {
    // One line (Android's adb runs a command line), quoted for `sh -c '...'`.
    format!(
        "su 0 sh -c '[ -e {MEMORY_RECLAIM} ] || exit 0; \
         top=$(for p in $(cat {TOP_APP_PROCS}); do \
         sed -n \"s|^0::/apps/\\(uid_[0-9]*\\)/.*|\\1|p\" /proc/$p/cgroup; done | xargs); \
         set -- $(grep \"^Inactive(anon)\" /proc/meminfo); cold=$2; \
         [ $cold -le {ANON_TRIM_MAX_KIB} ] || cold={ANON_TRIM_MAX_KIB}; \
         [ $cold -ge {ANON_TRIM_MIN_KIB} ] || exit 0; \
         for g in {CGROUPS}/system {CGROUPS}/apps/uid_*; do \
         case \" $top \" in *\" ${{g##*/}} \"*) continue;; esac; \
         [ $cold -gt 0 ] || break; \
         set -- $(grep \"^inactive_anon \" $g/memory.stat); k=$(($2 / 1024)); \
         [ $k -le $cold ] || k=$cold; [ $k -gt 0 ] || continue; \
         echo \"${{k}}K swappiness={ANON_ONLY_SWAPPINESS}\" > $g/memory.reclaim 2>/dev/null; \
         cold=$((cold - k)); done'"
    )
}
/// The guest kernel's memory cgroups: `system`, and one per app user under `apps`.
const CGROUPS: &str = "/sys/fs/cgroup";
/// The processes of the apps in front.
const TOP_APP_PROCS: &str = "/dev/cpuset/top-app/cgroup.procs";
/// `memory.reclaim`'s swappiness that takes anonymous memory only, never file cache.
const ANON_ONLY_SWAPPINESS: u32 = 200;
/// Sets zram up once a boot, while it holds next to nothing (swap goes off, what is in it comes
/// back into memory, the device is reset, and swap comes back on at the same size):
/// - zstd instead of the image's lz4: in Wuthering Waves 2.3 times smaller rather than 1.9, at a
///   few microseconds more per page read back. A kernel without zstd keeps what it has.
/// - a backing partition of its own (`config::SWAP_PARTITION`), so memory nobody touched for a
///   long while can leave RAM for the SSD (`ZRAM_WRITEBACK`). Pages go there still compressed
///   (`compressed_writeback`), one 4 KiB slot each.
fn zram_setup() -> String {
    let swap = format!("/dev/block/by-name/{SWAP_PARTITION}");
    format!(
        "su 0 sh -c 'z=/sys/block/zram0; [ -e $z/disksize ] || exit 0; rm -rf {OLD_BACKING_DIR}; \
         zstd=; grep -q zstd $z/comp_algorithm && ! grep -q \"\\[zstd\\]\" $z/comp_algorithm && \
         zstd=1; back=; [ -e $z/backing_dev ] && [ -b {swap} ] && grep -q none $z/backing_dev && \
         back=1; [ -n \"$zstd$back\" ] || exit 0; \
         size=$(cat $z/disksize); swapoff /dev/block/zram0 || exit 0; echo 1 > $z/reset; \
         [ -n \"$zstd\" ] && echo zstd > $z/comp_algorithm; \
         [ -n \"$back\" ] && echo {swap} > $z/backing_dev && \
         echo 1 > $z/compressed_writeback 2>/dev/null; \
         echo $size > $z/disksize; mkswap /dev/block/zram0 >/dev/null && swapon /dev/block/zram0'"
    )
}
/// Where a test build kept zram's backing file, on /data; gone from every boot now.
const OLD_BACKING_DIR: &str = "/data/proteus/zram";
/// Moves zram pages nobody touched since the last run to the SSD, then marks every page as
/// untouched for the next run; the emulator runs it every `ZRAM_WRITEBACK_PERIOD`, so what leaves
/// RAM was idle for at least that long. A write-back of 128,000 pages took 0.3 s. Nothing happens
/// without a backing file.
const ZRAM_WRITEBACK: &str = "su 0 sh -c 'z=/sys/block/zram0; \
     [ -e $z/backing_dev ] && ! grep -q none $z/backing_dev || exit 0; \
     echo idle > $z/writeback; echo all > $z/idle'";
/// The guest kernel's control for reclaiming memory from the coldest pages first.
const MEMORY_RECLAIM: &str = "/sys/fs/cgroup/memory.reclaim";
/// Has apps keep their translated GL shader programs in Android's multi-file cache, with room for
/// `SHADER_CACHE_BYTES`, rather than the 2 MB single-file one, which a game outgrows at once, so
/// it translated its shaders again in every session. Read by each app at its start.
fn shader_cache() -> String {
    format!(
        "su 0 sh -c 'setprop debug.egl.blobcache.multifile true; \
         setprop debug.egl.blobcache.multifile_limit {SHADER_CACHE_BYTES}'"
    )
}
/// The image's Vulkan driver (gfxstream's guest encoder, as AOSP builds it).
const VULKAN_DRIVER: &str = "/apex/com.google.cf.vulkan/lib64/hw/vulkan.ranchu.so";
/// SHA-256 of the one build of `VULKAN_DRIVER` that `VULKAN_FENCE_PATCH`, `VULKAN_BIND_PATCH`,
/// `VULKAN_SUBMIT_PATCH` and `VULKAN_EXPORT_PATCH` are made for. Another build (an updated image) is left as it is.
const VULKAN_DRIVER_SHA256: &str =
    "3910089c6abe5031dc09d846a292e6d0705ee0c29e31dab3262e1e59f1366419";
/// What the guest prints when its driver is another build, so the host can say the fixes are off.
const VULKAN_DRIVER_OTHER: &str = "proteus-other-vulkan-driver";
/// What the guest prints when the fixed driver could not be put in place.
const VULKAN_FIX_FAILED: &str = "proteus-vulkan-fix-failed";
/// Where the patched copy of `VULKAN_DRIVER` is kept; mounted over the original every boot.
const VULKAN_DRIVER_PATCHED: &str = "/data/proteus/vulkan.ranchu.so";
/// SELinux label of `VULKAN_DRIVER`, which every app must be allowed to load the copy under.
const VULKAN_DRIVER_LABEL: &str = "u:object_r:same_process_hal_file:s0";
/// Instruction words (file offset, little-endian word) that fix `on_vkImportFenceFdKHR` in
/// `VULKAN_DRIVER`. Android's Vulkan loader imports each frame's present fence into the app's
/// VkFence; the driver keeps a dup of it there and dropped the dup the fence already held without
/// closing it. One file descriptor leaked per frame: a 60 fps game reached its 32768 limit in
/// about nine minutes and was killed ("acquireNextBufferLocked failed to apply transaction.
/// status=-24", Honor of Kings). Patched, a fence that already holds one has the new fence
/// dup3'd onto that same number, which closes the old one (a fence holding none still gets a
/// fresh dup). The words replace two trace calls the build left in, so nothing else moves.
const VULKAN_FENCE_PATCH: [(u32, u32); 13] = [
    (0x1ef298, 0x37f8_03a8), // tbnz w8, #31, keep-minus-one   (skips the first trace call)
    (0x1ef29c, 0x3941_12e9), // ldrb w9, [x23, #0x44]          fence holds an fd?
    (0x1ef2a0, 0x3400_00a9), // cbz  w9, dup                   no: fresh dup, as before
    (0x1ef2a4, 0xb940_42e1), // ldr  w1, [x23, #0x40]          the fd it holds
    (0x1ef2a8, 0x36f8_0261), // tbz  w1, #31, reuse            held fd >= 0: reuse its number
    (0x1ef2ac, 0xd503_201f), // nop
    (0x1ef2b0, 0xd503_201f), // nop                             (was the first trace call)
    (0x1ef2f4, 0xb940_2280), // reuse: ldr w0, [x20, #0x20]    the imported fd
    (0x1ef2f8, 0x52a0_0102), // mov  w2, #O_CLOEXEC
    (0x1ef2fc, 0xd280_0308), // mov  x8, #24                    dup3
    (0x1ef300, 0xd400_0001), // svc  #0
    (0x1ef304, 0x37ff_fd80), // tbnz w0, #31, dup               failed: fresh dup, as before
    (0x1ef308, 0x17ff_fff4), // b    close-imported            the caller's fd is closed as before
];
/// Instruction words (file offset, little-endian word) that fix `on_vkBindImageMemory` and
/// `on_vkBindImageMemory2` in `VULKAN_DRIVER`. Both look the image and memory up in the
/// driver's tables without its lock, while other threads add images to the same tables under
/// it; the suspected failure (not confirmed in a trace) is a lookup during a table's growth that
/// misses an image that exists, so the bind fails with VK_ERROR_OUT_OF_DEVICE_MEMORY.
/// Arknights: Endfield streams textures from worker threads and aborted on that failure
/// ("HG_ALWAYS_ASSERT failed on expression: 'ret == VK_SUCCESS'"), three times in three minutes.
/// Patched, both go straight to the host call they made after the lookup (the host checks the
/// handles under its own lock); the stack guard is still checked on the way out.
const VULKAN_BIND_PATCH: [(u32, u32); 7] = [
    // on_vkBindImageMemory, after its stack guard is stored: set up its encoder call's arguments.
    (0x1f1b6c, 0xaa01_03f7), // mov x23, x1    context
    (0x1f1b70, 0xaa03_03f6), // mov x22, x3    device
    (0x1f1b74, 0xaa04_03f5), // mov x21, x4    image
    (0x1f1b78, 0xaa05_03f4), // mov x20, x5    memory
    (0x1f1b7c, 0xaa06_03f3), // mov x19, x6    offset
    (0x1f1b80, 0x1400_0062), // b   0x1f1d08   stack guard check, then VkEncoder::vkBindImageMemory
    // on_vkBindImageMemory2, after its zero-count and null-array checks (kept).
    (0x1f1d98, 0x1400_0073), // b   0x1f1f64   stack guard check, then VkEncoder::vkBindImageMemory2
];
/// Instruction words (file offset, little-endian word) that stop `on_vkQueueSubmit` and
/// `on_vkQueueSubmit2` in `VULKAN_DRIVER` from waiting for the whole queue to go idle, on the
/// app's thread and holding the driver's lock, after every submit that signals a semaphore with a
/// sync fd. Most such semaphores only hold a stale fd from an earlier import, which the driver
/// never drops (ANGLE reuses them), so SuperTuxKart waited 46 000 times and 8 s a minute and
/// Arknights: Endfield 5 s a minute. Patched, the submit sends those semaphores to the host
/// instead of dropping them, and asks the host to wait for the queue on its own decoding thread
/// (vkQueueWaitIdleAsyncGOOGLE, which the host already runs as a full wait), so what the app sends
/// next still runs after it. Proteus's gfxstream completes an exported semaphore's fd when the
/// submit signalling it is done on the GPU (the driver hands the fd out without waiting now); it
/// does so only for devices that send those semaphores, so an app still on the old driver keeps
/// the old behaviour.
const VULKAN_SUBMIT_PATCH: [(u32, u32); 6] = [
    // Each skips the push onto the list of signalled semaphores to drop: next semaphore.
    (0x1f42d0, 0x17ff_ff98), // on_vkQueueSubmit:  b  0x1f4130
    (0x1f5390, 0x17ff_ff99), // on_vkQueueSubmit2: b  0x1f51f4
    // The idle wait becomes a request to the host that is not waited for, and the submit succeeds.
    (0x1f45a4, 0x9401_334b), // on_vkQueueSubmit:  bl VkEncoder::vkQueueWaitIdleAsyncGOOGLE
    (0x1f45a8, 0x2a1f_03f4), //                    mov w20, wzr   VK_SUCCESS
    (0x1f5678, 0x9401_2f16), // on_vkQueueSubmit2: bl VkEncoder::vkQueueWaitIdleAsyncGOOGLE
    (0x1f567c, 0x2a1f_03f8), //                    mov w24, wzr   VK_SUCCESS
];
/// Instruction words (file offset, little-endian word) that make `on_vkGetSemaphoreFdKHR` in
/// `VULKAN_DRIVER` ask the host first, with vkGetSemaphoreCounterValue on the binary semaphore
/// (which an app never may), and wait for the answer. The driver hands out the one sync fd it made
/// with the semaphore, which completes with the semaphore's first signal; since
/// `VULKAN_SUBMIT_PATCH` the submit no longer waits, so a semaphore signalled again (the home
/// screen and System UI each reuse one) would hand out an fd that is already complete before its
/// work is done. Proteus's gfxstream answers once the newest submit signalling the semaphore is
/// done, or at once when the fd completes with it anyway. The call goes down the same stream as
/// that submit, so the host has seen it. The words run from a few spare bytes at the end of the
/// driver's code segment (zero in the file), which the segment's size is grown to cover.
const VULKAN_EXPORT_PATCH: [(u32, u32); 11] = [
    (0x1f292c, 0x140b_3525), // b   0x4bfdc0         (was add x0, x20, #0x10: lock the tracker)
    (0x4bfdc0, 0xaa01_03e0), // mov x0, x1           the encoder
    (0x4bfdc4, 0xaa16_03e1), // mov x1, x22          device
    (0x4bfdc8, 0xf940_0aa2), // ldr x2, [x21, #0x10] pGetFdInfo->semaphore
    (0x4bfdcc, 0x9100_43e3), // add x3, sp, #0x10    a spare slot for the value
    (0x4bfdd0, 0x5280_0024), // mov w4, #1           take the encoder's lock
    (0x4bfdd4, 0x97f5_ac0f), // bl  VkEncoder::vkGetSemaphoreCounterValue
    (0x4bfdd8, 0x9100_4280), // add x0, x20, #0x10   the instruction moved here
    (0x4bfddc, 0x17f4_cad5), // b   0x1f2930         back
    (0x0000d0, 0x002f_8000), // code segment's size in the file (was 0x2f7dc0)
    (0x0000d8, 0x002f_8000), // and in memory
];

/// Writes `VULKAN_FENCE_PATCH` and `VULKAN_BIND_PATCH` into `file` in place.
fn vulkan_patch_writes(file: &str) -> String {
    patch_writes(
        file,
        VULKAN_FENCE_PATCH
            .iter()
            .chain(&VULKAN_BIND_PATCH)
            .chain(&VULKAN_SUBMIT_PATCH)
            .chain(&VULKAN_EXPORT_PATCH),
    )
}

/// Writes instruction words into `file` in place: commands that each end in `&&`, so that one that
/// fails (a full disk) also stops what follows from using the file.
fn patch_writes<'a>(file: &str, words: impl Iterator<Item = &'a (u32, u32)>) -> String {
    words
        .map(|(offset, word)| {
            let bytes: String = word
                .to_le_bytes()
                .iter()
                .map(|b| format!("\\{b:03o}"))
                .collect();
            format!(
                "printf \"{bytes}\" | dd of={file} bs=1 seek={offset} conv=notrunc 2>/dev/null && "
            )
        })
        .collect()
}

/// Mounts a fixed copy of the image's Vulkan driver over it in zygote's mount namespace, so every
/// app started from then on loads it. Done once a boot; skipped when the driver is not the build
/// the fix is made for. Apps zygote started before the mount (System UI and the home screen, which
/// draw from the first second) already hold the old driver and would leak with it for as long as
/// they run (the home screen had 321 leaked fences ten minutes after boot), so they are stopped
/// and Android starts them again with the fixed one. Only zygote's apps are stopped: never
/// Android's own server (also zygote's child; stopping it restarts all of Android) or the
/// display's services. An app the user opened in the few seconds before setup runs is
/// stopped too: better than its being killed for running out of files later.
fn vulkan_fence_fix() -> String {
    let tmp = format!("{VULKAN_DRIVER_PATCHED}.partial");
    format!(
        "su 0 sh -c 'z=; for p in $(pidof zygote64); do \
         read -r _ _ _ pp _ < /proc/$p/stat 2>/dev/null && [ \"$pp\" = 1 ] && z=$p; done; \
         [ -n \"$z\" ] || exit 0; \
         nsenter -t $z -m -- grep -q \" {VULKAN_DRIVER} \" /proc/self/mountinfo && exit 0; \
         set -- $(sha256sum {VULKAN_DRIVER}); \
         [ \"$1\" = {VULKAN_DRIVER_SHA256} ] || {{ echo {VULKAN_DRIVER_OTHER}; exit 0; }}; \
         old=; for m in /proc/[0-9]*/maps; do p=${{m#/proc/}}; p=${{p%/maps}}; \
         read -r _ _ _ pp _ < /proc/$p/stat 2>/dev/null || continue; [ \"$pp\" = \"$z\" ] || continue; \
         read -r c < /proc/$p/comm; [ \"$c\" = system_server ] && continue; \
         grep -q {VULKAN_DRIVER} $m 2>/dev/null && old=\"$old $p\"; done; \
         mkdir -p {dir} && cp {VULKAN_DRIVER} {tmp} && \
         {writes}mv {tmp} {VULKAN_DRIVER_PATCHED} && chmod 644 {VULKAN_DRIVER_PATCHED} && \
         chcon {VULKAN_DRIVER_LABEL} {VULKAN_DRIVER_PATCHED} && \
         nsenter -t $z -m -- mount -o bind,ro {VULKAN_DRIVER_PATCHED} {VULKAN_DRIVER} && \
         {{ [ -z \"$old\" ] || kill $old; true; }} || \
         {{ rm -f {tmp}; echo {VULKAN_FIX_FAILED}; }}'",
        dir = VULKAN_DRIVER_PATCHED
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir),
        writes = vulkan_patch_writes(&tmp),
    )
}
/// The image's audio HAL, and the one build of it `AUDIO_HAL_PATCH` is made for (arm64).
const AUDIO_HAL: &str =
    "/apex/com.android.hardware.audio/bin/hw/android.hardware.audio.service-aidl.example";
const AUDIO_HAL_SHA256: &str = "fd219b1058eccc701de685cf59d6578e887c11182d877bb4e6c3a78bfd73e279";
const AUDIO_HAL_SERVICE: &str = "vendor.audio-hal-aidl";
const AUDIO_HAL_LABEL: &str = "u:object_r:hal_audio_default_exec:s0";
/// Where the patched copy is kept: a memory filesystem of its own, because SELinux will not let
/// init start a service from /data, which is mounted nosuid.
const AUDIO_HAL_DIR: &str = "/mnt/proteus-audio";
const AUDIO_HAL_OTHER: &str = "proteus-other-audio-hal";
const AUDIO_HAL_FIX_FAILED: &str = "proteus-audio-hal-fix-failed";
/// Instruction words (file offset, little-endian word) that make `AUDIO_HAL`'s recording pipe
/// hold two reads instead of one. Its reader thread puts one whole buffer at a time into a
/// `MonoPipe` asked for exactly that many frames, which paces its writer by how full it is
/// against 11/16 of that size: one write always overfilled it, so the writer slept 15% longer than
/// the sound lasted, and 13% of every recording was silence. Twice the size, it keeps up. Playback
/// goes through the same code, so the size is doubled only for input (`w24`, 1 then, else 0).
const AUDIO_HAL_PATCH: [(u32, u32); 6] = [
    (0xd477c, 0x1401_17dd), // b    0x11a6f0        (was ldr x1, [x19, #0x70])
    // Spare bytes (zero in the file) after the code segment's end.
    (0x11a6f0, 0xf940_3a61), // ldr  x1, [x19, #0x70]  frames per read
    (0x11a6f4, 0x9ad8_2021), // lsl  x1, x1, x24       doubled for input
    (0x11a6f8, 0x17fe_e822), // b    0xd4780           back
    (0x0108, 0x000e_26fc),   // code segment's size in the file (was 0xe26f0)
    (0x0110, 0x000e_26fc),   // and in memory
];

/// Runs a fixed copy of the image's audio HAL, for recording, and restarts the HAL to do it: the
/// HAL shares init's mount namespace. Once a boot; another build is left alone, and if the fixed
/// one does not stay up the original is put back.
fn audio_hal_fix() -> String {
    let (dir, hal, service) = (AUDIO_HAL_DIR, AUDIO_HAL, AUDIO_HAL_SERVICE);
    let copy = format!("{dir}/audio-hal");
    let name = hal.rsplit_once('/').map_or(hal, |(_, name)| name);
    let (restart, settle) = (AUDIO_HAL_RESTART.as_secs(), AUDIO_HAL_SETTLE.as_secs());
    format!(
        "su 0 sh -c 'grep -q \" {hal} \" /proc/self/mountinfo && exit 0; \
         set -- $(sha256sum {hal}); \
         [ \"$1\" = {AUDIO_HAL_SHA256} ] || {{ echo {AUDIO_HAL_OTHER}; exit 0; }}; \
         old=$(pidof {name}); \
         mkdir -p {dir} && mount -t tmpfs -o nodev,mode=755 tmpfs {dir} && cp {hal} {copy} && \
         {writes}chown root:shell {copy} && chmod 755 {copy} && chcon {AUDIO_HAL_LABEL} {copy} && \
         mount -o remount,ro {dir} && mount -o bind {copy} {hal} && \
         setprop ctl.restart {service} && sleep {restart} && new=$(pidof {name}) && \
         [ \"$new\" != \"$old\" ] && sleep {settle} && [ \"$(pidof {name})\" = \"$new\" ] && exit 0; \
         umount -l {hal} && setprop ctl.restart {service}; umount -l {dir}; \
         echo {AUDIO_HAL_FIX_FAILED}'",
        writes = patch_writes(&copy, AUDIO_HAL_PATCH.iter()),
    )
}

/// Makes apps share memory through memfd. The guest kernel has no `/dev/ashmem`, and without this
/// Android still tries it: every shared bitmap (a notification's icon, say) and database cursor
/// fails, and apps that post notifications crash in `Bitmap_copyAshmem`. Read once per process,
/// so it reaches apps started after setup (every app the user opens).
const SHARED_MEMORY: &str = "su 0 setprop sys.use_memfd true";
/// Keeps ANGLE (Android's GL on Vulkan) from making a Vulkan event for every image and buffer
/// barrier. Each vkCreateEvent is a guest-to-host round trip that waits for the reply; in a game
/// (Wuthering Waves) they took 62% of the render thread's time and froze frames for up to a
/// second. Pipeline barriers do the same job with no round trip. Read by each app at its start.
const ANGLE_NO_EVENTS: &str = "su 0 setprop debug.angle.feature_overrides_disabled \
     useVkEventForImageBarrier:useVkEventForBufferBarrier";
/// Lets games run as fast as the display. Android caps every app it counts as a game at 60 fps
/// (`ro.surface_flinger.game_default_frame_rate_override`) whenever one comes to the front, and the
/// game sees a 60 Hz display: Honor of Kings offered nothing above 60 on a 120 Hz one. With this
/// set, the cap a game gets on coming to the front is none. This is the switch Developer options
/// calls "Disable game default frame rate"; it lasts until the guest restarts.
const GAME_FULL_RATE: &str = "su 0 setprop debug.graphics.game_default_frame_rate.disabled true";
/// Properties Android reads as it starts, before it draws anything. Only a debuggable image has it.
const LOCAL_PROPERTIES: &str = "/data/local.prop";
/// The first line of the ones written here; a file without it is the user's own.
const OUR_PROPERTIES: &str =
    "# Written by Proteus at every start; remove this line to keep changes.";

/// Has Android put the screen together `GUEST_APP_FRAME` after it woke the app, from the next start
/// on. Its default leaves an app two refreshes at 120 Hz, or one at 60 Hz, however soon it is done.
fn frame_timing(refresh_hz: u32) -> String {
    let app = GUEST_APP_FRAME.as_nanos();
    let compose = std::time::Duration::from_secs(1) / refresh_hz.max(1);
    let compose = compose.saturating_sub(GUEST_COMPOSE_MARGIN).as_nanos();
    let mut lines = "\"debug.sf.use_phase_offsets_as_durations=1\"".to_owned();
    for when in ["late", "early", "earlyGl"] {
        lines.push_str(&format!(
            " \"debug.sf.{when}.app.duration={app}\" \"debug.sf.{when}.sf.duration={compose}\""
        ));
    }
    format!(
        "su 0 sh -c 'f={LOCAL_PROPERTIES}; [ -e $f ] && ! grep -qxF \"{OUR_PROPERTIES}\" $f && exit; \
         printf \"%s\\n\" \"{OUR_PROPERTIES}\" {lines} > $f.new && chmod 644 $f.new && \
         if cmp -s $f.new $f; then rm $f.new; else mv $f.new $f; fi'"
    )
}

/// Has the guest hand back free memory in pieces as small as 16 KiB (order 2, one Mac page)
/// rather than 2 MiB. Free memory in a running game is fragmented: at 2 MiB none was reported,
/// and at 128 KiB (order 5) about 600 MB of a 4 GB guest's free memory stayed counted against
/// this Mac. At 16 KiB that falls to about 150 MB, with no measurable cost (6 GB of allocate and
/// free in the guest took the same time).
const REPORT_SMALL_FREES: &str =
    "su 0 sh -c 'echo 2 > /sys/module/page_reporting/parameters/page_reporting_order'";
/// Turns off Unreal Engine's hang watchdog in every installed Unreal game. The watchdog aborts the
/// game when a thread misses its heartbeat for `HangDuration` seconds; loading under emulation can
/// stall that long where a phone would not, and Wuthering Waves died that way mid-load
/// (`FThreadHeartBeat::OnHang`, SIGABRT). A duration of 0 skips the check. Each game reads its
/// saved Engine.ini at start; appending keeps the file's owner, and a repeated section merges.
const UNREAL_NO_HANG_ABORT: &str = "su 0 sh -c 'for ini in \
     /data/media/0/Android/data/*/files/UE4Game/*/*/Saved/Config/Android/Engine.ini \
     /data/media/0/Android/data/*/files/UnrealGame/*/*/Saved/Config/Android/Engine.ini; do \
     [ -f \"$ini\" ] || continue; grep -q ^HangDuration=0 \"$ini\" && continue; \
     printf \"\\n[Core.System]\\nHangDuration=0\\nPresentHangDuration=0\\n\" >> \"$ini\"; done'";
/// Stops Unreal games from collecting garbage every time the world streams a piece out, and halves
/// how often they collect otherwise (61 s by default, 120 s here). Each collection holds the game
/// thread for about 150 ms in Wuthering Waves (reference collection, level streaming), a frame or
/// more that never reaches the screen; in a 30-minute run they went from 5-9 to one. The game's
/// memory stayed the same (3.8 GB). Appended like `UNREAL_NO_HANG_ABORT`, read at each game start.
const UNREAL_FEWER_COLLECTIONS: &str = "su 0 sh -c 'for ini in \
     /data/media/0/Android/data/*/files/UE4Game/*/*/Saved/Config/Android/Engine.ini \
     /data/media/0/Android/data/*/files/UnrealGame/*/*/Saved/Config/Android/Engine.ini; do \
     [ -f \"$ini\" ] || continue; grep -q ^s.ForceGCAfterLevelStreamedOut=0 \"$ini\" && continue; \
     printf \"\\n[SystemSettings]\\ns.ForceGCAfterLevelStreamedOut=0\\n\
gc.TimeBetweenPurgingPendingKillObjects=120\\n\" >> \"$ini\"; done'";
/// Has Android manage memory the way a phone does, which this image leaves off: apps in the
/// background have their memory compressed into zram (app compaction), and cached apps are frozen
/// so they stop touching it. The game in front is left alone. Compressed memory is memory the
/// guest frees, and freed memory goes back to the Mac.
const PHONE_MEMORY: &str = "device_config put activity_manager use_compaction true; \
     settings put global cached_apps_freezer enabled";
/// Tells the guest its disks are solid state with no request scheduler. The kernel takes a virtio
/// disk for a spinning one and queues its requests through mq-deadline, which only delays them:
/// the host does its own ordering and caching.
const DISK_QUEUES: &str = "su 0 sh -c 'for queue in /sys/block/vd*/queue; do \
     echo 0 > $queue/rotational; echo none > $queue/scheduler; done'";

/// The apps beside the program, by file name, that `installed` (one name per line) does not list.
pub fn to_install(bundled: &[String], installed: &str) -> Vec<String> {
    let done: BTreeSet<&str> = installed.lines().map(str::trim).collect();
    bundled
        .iter()
        .filter(|name| !done.contains(name.as_str()))
        .cloned()
        .collect()
}

/// The `.apk` files in `dir`, by name, sorted.
fn bundled_apps(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| crate::install::is_apk(name))
        .collect();
    names.sort();
    names
}

/// The folder of bundled apps: `apps/` beside the program, if it has one.
fn apps_dir() -> Option<PathBuf> {
    crate::config::bundled(BUNDLED_APPS_DIR).map(|(_, path)| path)
}

/// What setting Android up depends on.
pub struct Options {
    pub keep_log_stream: bool,
    pub reset_shape: bool,
    /// The instance's Android data folder, where installed bundled apps are noted.
    pub data: PathBuf,
    /// The size, in bytes, its data partition is set to.
    pub wanted_data: u64,
    pub microphone: bool,
    /// Frames per second the guest's display runs at.
    pub refresh_hz: u32,
    /// Whether to notice that Android has no internet.
    pub check_network: bool,
}

/// Waits for Android to boot, then sets it up, on its own thread, until `done` is set; again
/// after each restart of the guest, since a restart undoes what was set.
pub fn spawn(
    controller: Arc<Controller>,
    done: Arc<AtomicBool>,
    options: Options,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(copy::SETUP_THREAD.into())
        .spawn(move || {
            let (adb_port, power) = (&controller.adb_port, &controller.power);
            while !done.load(Ordering::SeqCst) {
                let boot = power.boot();
                let Some(port) = booted(adb_port, &done) else {
                    return;
                };
                trouble::note(Note::SlowBoot, false);
                trouble::adb_port(port);
                let mut offline = 0;
                set_up(port, &options);
                // Until this boot is over; `done` is looked at now and then meanwhile.
                // Booting reads gigabytes the cache keeps; dropped now, not a minute later.
                let mut trimmed = std::time::Instant::now() - CACHE_TRIM_PERIOD;
                let mut written_back = std::time::Instant::now();
                // Which gamepads the guest was last told are there.
                let mut shown = None;
                while !done.load(Ordering::SeqCst) && !power.wait_for(boot, SETUP_POLL) {
                    let present = controller.pads_present();
                    if !present.is_empty() && shown.as_ref() != Some(&present) {
                        match adb::output(port, &pad_sync(&present)) {
                            // A slot that could not be changed is tried again.
                            Ok(printed) if printed.trim().is_empty() => shown = Some(present),
                            Ok(printed) => log::debug!("{}", copy::setup_failed(&printed.trim())),
                            Err(err) => log::debug!("{}", copy::setup_failed(&err)),
                        }
                    }
                    if written_back.elapsed() >= ZRAM_WRITEBACK_PERIOD {
                        written_back = std::time::Instant::now();
                        if let Err(err) = adb::output(port, ZRAM_WRITEBACK) {
                            log::debug!("{}", copy::setup_failed(&err));
                        }
                    }
                    if trimmed.elapsed() >= CACHE_TRIM_PERIOD {
                        trimmed = std::time::Instant::now();
                        health(port, &options, &mut offline);
                        for trim in [cache_trim(), cold_memory_trim()] {
                            if let Err(err) = adb::output(port, &trim) {
                                log::debug!("{}", copy::setup_failed(&err));
                            }
                        }
                    }
                }
            }
        })
}

/// Binds the guest's driver to each gamepad slot that is now present, and unbinds it from each
/// that is not. A slot's platform device is named for its address where a device tree describes
/// it (`/proc/iomem` does not list an unbound one of those); one from the x86 command line is
/// numbered instead, so it is looked up there by address (not yet tried on an x86_64 guest).
fn pad_sync(present: &[bool]) -> String {
    let wanted: Vec<_> = crate::input::gamepad_slots()
        .zip(present)
        .map(|(slot, there)| format!("{:x}:{}", virtio_mmio_base(slot), u8::from(*there)))
        .collect();
    format!(
        "su 0 sh -c 'r=/sys/bus/platform/drivers/virtio-mmio; for p in {}; do \
         d=${{p%:*}}.virtio_mmio; [ -e /sys/bus/platform/devices/$d ] || {{ \
         d=$(grep -m1 \"^ *0*${{p%:*}}-\" /proc/iomem); d=${{d##* }}; }}; [ -n \"$d\" ] || continue; \
         if [ -e $r/$d ]; then [ ${{p#*:}} = 1 ] || echo $d > $r/unbind || echo failed; \
         else [ ${{p#*:}} = 0 ] || echo $d > $r/bind || echo failed; fi; done'",
        wanted.join(" ")
    )
}

/// Waits until Android has booted and gives its adb port, or `None` once `done` is set.
fn booted(adb_port: &AtomicU16, done: &AtomicBool) -> Option<u16> {
    let waiting = std::time::Instant::now();
    loop {
        if done.load(Ordering::SeqCst) {
            return None;
        }
        let port = adb_port.load(Ordering::SeqCst);
        let booted = port != 0
            && adb::output_within(port, BOOT_COMPLETED, SETUP_TIMEOUT)
                .is_ok_and(|printed| printed.trim() == BOOTED);
        if booted {
            return Some(port);
        }
        if port != 0 && waiting.elapsed() >= BOOT_SLOW {
            trouble::note(Note::SlowBoot, true);
        }
        std::thread::sleep(SETUP_POLL);
    }
}

/// /data's free blocks, blocks and block size, then how many networks Android found to reach the
/// internet.
const HEALTH: &str = "stat -f -c '%a %b %S' /data; dumpsys connectivity | \
     grep -c 'NetworkAgentInfo{.*IS_VALIDATED'";

/// What the health command printed: whether storage is low, and whether there is internet.
fn parse_health(printed: &str) -> Option<(bool, bool)> {
    let mut words = printed.split_whitespace().map(str::parse::<u64>);
    let mut next = || words.next()?.ok();
    let (free, blocks, size) = (next()?, next()?, next()?);
    let low = free * 100 < blocks * STORAGE_LOW_PERCENT && free * size < STORAGE_LOW_BYTES;
    Some((low, next()? > 0))
}

/// Notes what is not as it should be, for the launcher to show.
fn health(port: u16, options: &Options, offline: &mut u32) {
    match adb::output(port, HEALTH) {
        Ok(printed) => {
            if let Some((low, online)) = parse_health(&printed) {
                trouble::note(Note::StorageLow, low);
                *offline = if online { 0 } else { *offline + 1 };
                trouble::note(
                    Note::NoNetwork,
                    options.check_network && *offline >= NO_NETWORK_CHECKS,
                );
            }
        }
        Err(err) => log::debug!("{}", copy::setup_failed(&err)),
    }
    if let Some(free) = crate::instance::free_bytes(&options.data) {
        trouble::note(Note::HostDiskLow, free < HOST_DISK_LOW_BYTES);
    }
}

/// Prints how many 4 KiB blocks /data's partition has that its filesystem does not use, the
/// partition's size, the size the hook refused (or 0), then `overlay` if the writable system's
/// overlay is set up. The f2fs superblock keeps its block count at byte 1060 of the partition.
const GROW_PROBE: &str = "su 0 sh -c 'd=$(grep \" /data f2fs \" /proc/mounts | cut -d\" \" -f1); \
     [ -n \"$d\" ] || exit 0; \
     p=$(( $(cat /sys/class/block/${d##*/}/size) / 8 )); \
     f=$(dd if=$d bs=1 skip=1060 count=8 2>/dev/null | od -An -tu8 | tr -d \" \"); \
     echo $((p - f)); echo $p; echo $(cat /metadata/proteus-grow.refused 2>/dev/null || echo 0); grep -q \" /mnt/scratch \" /proc/mounts && echo overlay'";
/// Makes the writable system's overlay writable for this boot.
const REMOUNT: &str = "su 0 remount";
const REMOUNT_DONE: &str = "Remount succeeded";
const RESTART: &str = "su 0 reboot";
const GROW_SCRIPT: &str = include_str!("../../../guest/f2fs-resize/grow-data.sh");
const GROW_HOOK: &str = include_str!("../../../guest/f2fs-resize/grow-data.rc");

/// What the grow probe found.
#[derive(Debug, PartialEq)]
pub struct Growth {
    /// Unused blocks at the end of /data's partition.
    pub room: u64,
    /// The partition's size in blocks, which names this grow.
    pub partition: u64,
    /// The partition size the hook refused to grow to, or 0.
    pub refused: u64,
    pub overlay: bool,
}

pub fn parse_growth(printed: &str) -> Option<Growth> {
    let mut lines = printed.lines().map(str::trim);
    let room = lines.next()?.parse().ok()?;
    let partition = lines.next()?.parse().ok()?;
    let refused = lines.next()?.parse().ok()?;
    Some(Growth {
        room,
        partition,
        refused,
        overlay: lines.next() == Some("overlay"),
    })
}

/// Runs `command` (for `sh -c`, as root) with `bytes` as its input; returns what it printed.
fn feed(port: u16, command: &str, bytes: &[u8]) -> std::io::Result<String> {
    let mut printed = Vec::new();
    adb::exec(
        port,
        &format!("su 0 sh -c {}", adb::quote(command)),
        Some(adb::Input {
            reader: &mut &*bytes,
            length: bytes.len() as u64,
        }),
        &mut printed,
    )?;
    Ok(String::from_utf8_lossy(&printed).into_owned())
}

/// Whether the guest's `path` holds exactly `bytes`. An exec stream never ends its input, so
/// `head -c` stops after the length.
fn same_in_guest(port: u16, path: &str, bytes: &[u8]) -> bool {
    let command = format!(
        "head -c {} | cmp -s - {} && echo {SAME}",
        bytes.len(),
        adb::quote(path)
    );
    feed(port, &command, bytes).is_ok_and(|said| said.trim() == SAME)
}
const SAME: &str = "same";

const WRITTEN: &str = "written";

/// Writes `bytes` to `path` in the guest, as root. An exec stream has no exit status, so the
/// command says itself that it got to the end.
fn put(port: u16, path: &str, mode: &str, bytes: &[u8]) -> std::io::Result<()> {
    let dir = crate::install::guest_parent(path);
    let command = format!(
        "mkdir -p {dir} && head -c {len} > {path} && chmod {mode} {path} && \
         {{ restorecon {path}; echo {WRITTEN}; }}",
        len = bytes.len(),
        dir = adb::quote(dir),
        path = adb::quote(path),
    );
    wrote(&feed(port, &command, bytes)?)
}

/// Whether what `put`'s command printed ends in `WRITTEN`; else it is why not.
fn wrote(said: &str) -> std::io::Result<()> {
    if said.lines().next_back().map(str::trim) == Some(WRITTEN) {
        Ok(())
    } else {
        Err(std::io::Error::other(said.trim().to_owned()))
    }
}

/// Puts the grow hook (the tool, its script and the init file that runs it) into the writable
/// system's overlay, unless the guest has this release's already. Returns whether it is there.
fn install_grow_hook(port: u16, tool: &Path) -> bool {
    let tool = match std::fs::read(tool) {
        Ok(tool) => tool,
        Err(err) => {
            log::warn!("{}", copy::file(tool, &err));
            return false;
        }
    };
    let files: [(&str, &str, &[u8]); 3] = [
        (GROW_TOOL_GUEST, "755", &tool),
        (GROW_SCRIPT_GUEST, "644", GROW_SCRIPT.as_bytes()),
        (GROW_HOOK_GUEST, "644", GROW_HOOK.as_bytes()),
    ];
    if files
        .iter()
        .all(|(path, _, bytes)| same_in_guest(port, path, bytes))
    {
        return true;
    }
    if !adb::output(port, REMOUNT).is_ok_and(|said| said.contains(REMOUNT_DONE)) {
        return false;
    }
    files
        .iter()
        .try_for_each(|(path, mode, bytes)| put(port, path, mode, bytes))
        .inspect_err(|err| log::warn!("{}", copy::setup_failed(err)))
        .is_ok()
}

/// The block count to ask f2fs to shrink to so that it ends no bigger than `wanted` bytes: f2fs
/// takes whole sections off the end, so it ends at the target plus the part section the
/// filesystem had over whole ones; a section under the wanted size leaves room for that.
fn shrink_target(wanted: u64) -> u64 {
    use crate::config::{F2FS_BLOCK, F2FS_SECTION_BLOCKS};
    (wanted / F2FS_BLOCK / F2FS_SECTION_BLOCKS)
        .saturating_sub(1)
        .saturating_mul(F2FS_SECTION_BLOCKS)
}

/// Shrinks /data's filesystem, apps and files kept, when the instance's storage was set smaller
/// than its data disk: Android's kernel moves the data out of the end while it runs, and refuses
/// (changing nothing) when the data does not fit. The size it then has is written to the data
/// folder, and the disk image is cut down to the wanted size at the next start (never below
/// that size; `android::userdata`). Meanwhile the grow hook is told to leave it as it is.
/// Returns whether a shrink is waiting for that start.
fn shrink_data(port: u16, data: &Path, wanted: u64) -> bool {
    use crate::config::{
        F2FS_BLOCK, SHRINK_HOLD_GUEST, SHRINK_TOOL, SHRINK_TOOL_GUEST, SHRUNK_FILE,
    };
    let shrunk = data.join(SHRUNK_FILE);
    let image = std::fs::metadata(data.join(crate::android::USERDATA_FILE)).map(|meta| meta.len());
    let Ok(image) = image else {
        return false;
    };
    let pending = std::fs::read_to_string(&shrunk)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok());
    if image <= wanted || pending.is_some_and(|bytes| bytes <= wanted) {
        // Nothing to shrink, or shrunk already and waiting for the next start. With nothing
        // pending, the grow hook is free again.
        if pending.is_none() {
            let _ = adb::output(port, &format!("su 0 rm -f {SHRINK_HOLD_GUEST}"));
        }
        return pending.is_some();
    }
    let Some((_, tool)) = crate::config::bundled(SHRINK_TOOL) else {
        log::warn!("{}", copy::SHRINK_TOOL_MISSING);
        return false;
    };
    let installed = std::fs::read(&tool)
        .map_err(|err| copy::file(&tool, &err))
        .and_then(|bytes| {
            if same_in_guest(port, SHRINK_TOOL_GUEST, &bytes) {
                Ok(())
            } else {
                put(port, SHRINK_TOOL_GUEST, "755", &bytes).map_err(|err| copy::setup_failed(&err))
            }
        });
    if let Err(why) = installed {
        log::warn!("{why}");
        return false;
    }
    // The tool's error on the first lines, then the superblock's block count (byte 1060).
    let command = format!(
        "su 0 sh -c 'd=$(grep \" /data f2fs \" /proc/mounts | cut -d\" \" -f1); \
         [ -n \"$d\" ] || exit 0; {SHRINK_TOOL_GUEST} /data {target} 2>&1 && sync && \
         echo $(( $(cat /sys/class/block/${{d##*/}}/size) / 8 )) > {SHRINK_HOLD_GUEST}; \
         dd if=$d bs=1 skip=1060 count=8 2>/dev/null | od -An -tu8 | tr -d \" \"'",
        target = shrink_target(wanted),
    );
    let printed = adb::output(port, &command).unwrap_or_default();
    let mut lines = printed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let last = lines.next_back();
    let now = last
        .and_then(|line| line.parse::<u64>().ok())
        .map(|blocks| blocks.saturating_mul(F2FS_BLOCK));
    match now {
        Some(bytes) if bytes <= wanted => {
            if let Err(err) = std::fs::write(&shrunk, bytes.to_string()) {
                log::warn!("{}", copy::file(&shrunk, &err));
            } else {
                log::warn!("{}", copy::SHRUNK);
            }
            // Shrunk either way: growing it back now would only undo it.
            true
        }
        _ => {
            let why: Vec<&str> = lines.collect();
            log::warn!("{}", copy::shrink_refused(&why.join(" ")));
            false
        }
    }
}

/// Puts the hook on `/metadata`, where the boot that is told to (`GROW_BOOT`) finds it. The
/// init file is the image's `GROW_BOOT_TARGET`, which it hides while bound, with the hook added.
fn install_boot_hook(port: u16, tool: &Path) -> std::io::Result<()> {
    let tool = std::fs::read(tool)?;
    let mut rc = adb::output(port, &format!("su 0 cat {GROW_BOOT_TARGET}"))?;
    if !rc.contains("service ") {
        return Err(std::io::Error::other(rc));
    }
    rc.push('\n');
    rc.push_str(&GROW_HOOK.replace(GROW_HOOK_DIR, GROW_BOOT_DIR));
    put(port, GROW_BOOT_TOOL, "755", &tool)?;
    put(port, GROW_BOOT_SCRIPT, "644", GROW_SCRIPT.as_bytes())?;
    put(port, GROW_BOOT_RC, "644", rc.as_bytes())?;
    // On the disk before the restart.
    adb::output(port, "sync").map(drop)
}

/// Whether this run has restarted Android to grow it: once is enough until the next start.
static GROW_RESTARTED: AtomicBool = AtomicBool::new(false);

/// Grows /data when its partition was made bigger than its filesystem, by restarting Android
/// once so that the hook does it at boot: the one kept current in a writable system's overlay,
/// or else one on `/metadata` that only that boot runs. Returns whether Android is restarting.
fn grow_data(port: u16) -> bool {
    let Some(growth) = adb::output(port, GROW_PROBE)
        .ok()
        .as_deref()
        .and_then(parse_growth)
    else {
        return false;
    };
    let tool = crate::config::bundled(GROW_TOOL).map(|(_, path)| path);
    // Kept current even with nothing to grow: the hook runs at boot, before setup could update it.
    let hook = growth.overlay
        && tool
            .as_deref()
            .is_some_and(|tool| install_grow_hook(port, tool));
    // Without an overlay there is no old hook; with one, this release's must be on the disk.
    if !growth.overlay || (hook && adb::output(port, "sync").is_ok()) {
        GROW_HOOK_CHECKED.store(true, Ordering::Relaxed);
    }
    // A partition that waited for that check: the restart makes it bigger.
    let waiting = GROW_HELD.load(Ordering::Relaxed) && GROW_HOOK_CHECKED.load(Ordering::Relaxed);
    if growth.room <= GROW_MIN_BLOCKS && !waiting {
        return false;
    }
    if (growth.refused == growth.partition && !waiting)
        || GROW_RESTARTED.swap(true, Ordering::Relaxed)
    {
        // Not grown and not to be tried again now: say why and leave Android be.
        let log = adb::output(
            port,
            &format!("su 0 sh -c 'grep Error: {GROW_LOG_GUEST} | tail -n {GROW_LOG_LINES}'"),
        );
        log::warn!("{}", copy::grow_result(log.unwrap_or_default().trim()));
        return false;
    }
    let Some(tool) = tool else {
        log::warn!("{}", copy::GROW_TOOL_MISSING);
        return false;
    };
    if !growth.overlay {
        if let Err(err) = install_boot_hook(port, &tool) {
            log::warn!("{}", copy::setup_failed(&err));
            return false;
        }
        GROW_BOOT.store(true, Ordering::Relaxed);
    } else if !hook {
        return false;
    }
    log::warn!("{}", copy::GROW_RESTART);
    let _ = adb::output(port, &format!("sync; {RESTART}"));
    true
}

fn set_up(port: u16, options: &Options) {
    let data = options.data.as_path();
    // A filesystem shrunk inside its partition waits for the next start to have the partition
    // cut down; growing it back meanwhile would undo the shrink.
    let shrinking = shrink_data(port, data, options.wanted_data);
    if !shrinking && grow_data(port) {
        return;
    }
    let shader_cache = shader_cache();
    let zram_setup = zram_setup();
    let vulkan_fence_fix = vulkan_fence_fix();
    let frame_timing = frame_timing(options.refresh_hz);
    let mut steps = vec![
        &vulkan_fence_fix,
        DIRTY_LIMITS,
        RECLAIM_FREED_SPACE,
        SHARED_MEMORY,
        &shader_cache,
        ANGLE_NO_EVENTS,
        GAME_FULL_RATE,
        &frame_timing,
        DISK_QUEUES,
        REPORT_SMALL_FREES,
        &zram_setup,
        UNREAL_NO_HANG_ABORT,
        UNREAL_FEWER_COLLECTIONS,
        PHONE_MEMORY,
        BLUETOOTH_OFF,
        UWB_OFF,
        RADIOS_OFF,
        GAMING_TRIM,
    ];
    // Without a window to give Android its shape, a logical size from an earlier run would
    // leave bars in every frame; a window sets (and reads back) the shape itself.
    if options.reset_shape {
        steps.push(crate::fill::WM_SIZE_RESET);
    }
    if !options.keep_log_stream {
        steps.push(STOP_LOG_STREAM);
    }
    for step in steps {
        match adb::output(port, step) {
            Ok(printed) if printed.contains(VULKAN_DRIVER_OTHER) => {
                log::warn!("{}", copy::DRIVER_NOT_FIXED);
            }
            Ok(printed) if printed.contains(VULKAN_FIX_FAILED) => {
                log::warn!("{}", copy::DRIVER_FIX_FAILED);
            }
            Ok(_) => {}
            Err(err) => log::warn!("{}", copy::setup_failed(&err)),
        }
    }
    if options.microphone {
        match adb::output_within(port, &audio_hal_fix(), AUDIO_HAL_FIX_TIMEOUT) {
            Ok(printed) if printed.contains(AUDIO_HAL_OTHER) => {
                log::warn!("{}", copy::AUDIO_HAL_NOT_FIXED);
            }
            Ok(printed) if printed.contains(AUDIO_HAL_FIX_FAILED) => {
                log::warn!("{}", copy::AUDIO_HAL_NOT_REPLACED);
            }
            Ok(_) => {}
            Err(err) => log::warn!("{}", copy::setup_failed(&err)),
        }
    }
    if let Some(apps) = apps_dir() {
        install_bundled(port, &apps, data);
    }
}

fn install_bundled(port: u16, apps: &Path, data: &Path) {
    let noted = data.join(INSTALLED_APPS_FILE);
    let installed = std::fs::read_to_string(&noted).unwrap_or_default();
    let mut list = installed.clone();
    for name in to_install(&bundled_apps(apps), &installed) {
        match crate::install::install(port, &apps.join(&name)) {
            Ok(()) => {
                eprintln!("{}", copy::bundled_installed(&name));
                list.push_str(&name);
                list.push('\n');
            }
            Err(err) => eprintln!("{}", copy::install_failed(&apps.join(&name), &err)),
        }
    }
    if list != installed
        && let Err(err) = std::fs::write(&noted, list)
    {
        log::warn!("{}", copy::file(&noted, &err));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn frame_timing_follows_the_refresh_rate_and_leaves_a_users_own_file() {
        let (slow, fast) = (frame_timing(60), frame_timing(120));
        assert!(slow.contains("debug.sf.late.app.duration=8000000"));
        assert!(slow.contains("debug.sf.early.sf.duration=15666666"));
        assert!(fast.contains("debug.sf.earlyGl.sf.duration=7333333"));
        // Run for real by a shell, on a file of this test's own.
        let file = std::env::temp_dir().join(format!("proteus-local-{}.prop", std::process::id()));
        let run = |command: &str| {
            let script = command
                .strip_prefix("su 0 sh -c '")
                .and_then(|rest| rest.strip_suffix('\''))
                .unwrap()
                .replace(LOCAL_PROPERTIES, &file.to_string_lossy());
            let mut shell = std::process::Command::new("sh");
            assert!(shell.args(["-c", &script]).status().is_ok());
        };
        let _ = std::fs::remove_file(&file);
        run(&slow);
        let read = || std::fs::read_to_string(&file).unwrap();
        assert_eq!(read().lines().next(), Some(OUR_PROPERTIES));
        assert_eq!(read().lines().count(), 8);
        run(&fast);
        assert!(read().contains("7333333") && !read().contains("15666666"));
        std::fs::write(&file, "debug.mine=1\n").unwrap();
        run(&slow);
        assert_eq!(read(), "debug.mine=1\n");
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn zram_writes_back_to_its_own_partition_never_a_file_on_data() {
        // A loop file on /data kept Android from unmounting it at shutdown.
        let setup = zram_setup();
        assert!(setup.contains(&format!(
            "echo /dev/block/by-name/{SWAP_PARTITION} > $z/backing_dev"
        )));
        assert!(!setup.contains("losetup") && setup.contains(&format!("rm -rf {OLD_BACKING_DIR}")));
        assert!(ZRAM_WRITEBACK.contains("echo idle > $z/writeback; echo all > $z/idle"));
    }

    #[test]
    fn a_shrink_ends_within_the_wanted_size_whatever_part_section_the_filesystem_had() {
        use crate::config::{F2FS_BLOCK, F2FS_SECTION_BLOCKS};
        for wanted in [8_000_000_000_u64, 1 << 33, 12_345_678_901] {
            let target = shrink_target(wanted);
            assert_eq!(target % F2FS_SECTION_BLOCKS, 0, "whole sections");
            // f2fs ends at the target plus at most a part section (seen: 1999872 -> 2000276).
            assert!(
                (target + F2FS_SECTION_BLOCKS - 1) * F2FS_BLOCK <= wanted,
                "{wanted}"
            );
            assert!(
                (target + 2 * F2FS_SECTION_BLOCKS) * F2FS_BLOCK > wanted,
                "not much under"
            );
        }
        assert_eq!(shrink_target(0), 0);
    }

    #[test]
    fn a_full_storage_and_no_internet_are_read_from_what_android_printed() {
        // As a scratch Android printed: fresh, then with its storage filled.
        assert_eq!(
            parse_health("1494830 1586402 4096\n1\n"),
            Some((false, true))
        );
        assert_eq!(parse_health("59362 1586402 4096\n0\n"), Some((true, false)));
        assert_eq!(parse_health("adb: closed"), None);
    }

    #[test]
    fn the_grow_probe_is_read() {
        assert_eq!(
            parse_growth("3784179\n7324218\n0\noverlay\n"),
            Some(Growth {
                room: 3_784_179,
                partition: 7_324_218,
                refused: 0,
                overlay: true
            })
        );
        assert_eq!(
            parse_growth("0\n7324218\n7324218\n"),
            Some(Growth {
                room: 0,
                partition: 7_324_218,
                refused: 7324218,
                overlay: false
            })
        );
        assert_eq!(parse_growth(""), None);
        assert_eq!(parse_growth("adbd not ready\n"), None);
    }

    #[test]
    fn each_gamepad_slot_is_told_whether_its_pad_is_there() {
        let script = pad_sync(&[true, false]);
        let slot = |slot| format!("{:x}", virtio_mmio_base(slot));
        let mut slots = crate::input::gamepad_slots().map(slot);
        let (first, second) = (slots.next().unwrap(), slots.next().unwrap());
        assert!(script.contains(&format!("for p in {first}:1 {second}:0; do")));
    }

    #[test]
    fn bundled_apps_are_installed_once() {
        let bundled = ["aurora.apk".to_owned(), "fdroid.apk".to_owned()];
        assert_eq!(to_install(&bundled, ""), bundled);
        assert_eq!(to_install(&bundled, "aurora.apk\n"), ["fdroid.apk"]);
        assert!(to_install(&bundled, "fdroid.apk\naurora.apk\n").is_empty());
    }

    // The guest's shell script, run by this machine's; Windows has none.
    #[cfg(unix)]
    #[test]
    fn unreal_collection_settings_are_appended_once_and_read_back_as_written() {
        // The script as the guest's shell runs it, against a scratch copy of the game folders.
        let script = UNREAL_FEWER_COLLECTIONS
            .strip_prefix("su 0 sh -c '")
            .and_then(|s| s.strip_suffix('\''))
            .unwrap();
        let root = std::env::temp_dir().join(format!("unreal-gc-{}", std::process::id()));
        let dir = root.join("Android/data/game/files/UE4Game/Client/Client/Saved/Config/Android");
        std::fs::create_dir_all(&dir).unwrap();
        let ini = dir.join("Engine.ini");
        std::fs::write(&ini, "[Core.System]\nPaths=x\n").unwrap();
        let script = script.replace("/data/media/0", root.to_str().unwrap());
        for _ in 0..2 {
            let ran = std::process::Command::new("sh")
                .args(["-c", &script])
                .status()
                .unwrap();
            assert!(ran.success());
        }
        let written = std::fs::read_to_string(&ini).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            written,
            "[Core.System]\nPaths=x\n\n[SystemSettings]\ns.ForceGCAfterLevelStreamedOut=0\n\
             gc.TimeBetweenPurgingPendingKillObjects=120\n"
        );
    }

    // The guest's shell script, run by this machine's; Windows has none.
    #[cfg(unix)]
    #[test]
    fn vulkan_patch_writes_each_word_little_endian_at_its_offset() {
        let file = std::env::temp_dir().join(format!("vk-patch-{}", std::process::id()));
        let end = VULKAN_FENCE_PATCH
            .iter()
            .chain(&VULKAN_BIND_PATCH)
            .chain(&VULKAN_SUBMIT_PATCH)
            .chain(&VULKAN_EXPORT_PATCH)
            .map(|(offset, _)| offset + 4)
            .max()
            .unwrap();
        std::fs::write(&file, vec![0xaa; end as usize + 8]).unwrap();
        let run = |file: &str| {
            let printed = std::process::Command::new("sh")
                .args(["-c", &format!("{}echo used", vulkan_patch_writes(file))])
                .output();
            String::from_utf8(printed.unwrap().stdout).unwrap()
        };
        assert_eq!(run(file.to_str().unwrap()), "used\n");
        // A write that fails, as on a full disk: what comes after does not use the file.
        assert_eq!(run("/nowhere/driver.so"), "");
        let patched = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            patched.len(),
            end as usize + 8,
            "written in place, not truncated"
        );
        for &(offset, word) in VULKAN_FENCE_PATCH
            .iter()
            .chain(&VULKAN_BIND_PATCH)
            .chain(&VULKAN_SUBMIT_PATCH)
            .chain(&VULKAN_EXPORT_PATCH)
        {
            let at = offset as usize;
            assert_eq!(patched[at..at + 4], word.to_le_bytes(), "at {offset:#x}");
        }
        assert_eq!(patched[0], 0xaa);
    }

    #[test]
    fn a_file_put_in_the_guest_counts_only_when_the_guest_says_so() {
        assert!(wrote("written\n").is_ok());
        assert!(wrote("restorecon: odd\r\nwritten\r\n").is_ok());
        let full = "head: xwrite: No space left on device\n";
        assert_eq!(wrote(full).unwrap_err().to_string(), full.trim());
        assert!(wrote("").is_err());
    }

    #[test]
    fn audio_hal_fix_checks_the_build_and_puts_the_original_back_if_the_copy_fails() {
        let fix = audio_hal_fix();
        assert!(fix.contains(&format!(
            "[ \"$1\" = {AUDIO_HAL_SHA256} ] || {{ echo {AUDIO_HAL_OTHER}; exit 0; }}"
        )));
        assert!(fix.contains(&format!(
            "grep -q \" {AUDIO_HAL} \" /proc/self/mountinfo && exit 0"
        )));
        assert!(fix.ends_with(&format!(
            "umount -l {AUDIO_HAL} && setprop ctl.restart {AUDIO_HAL_SERVICE}; \
             umount -l {AUDIO_HAL_DIR}; echo {AUDIO_HAL_FIX_FAILED}'"
        )));
        assert!(!fix[fix.find('\'').unwrap() + 1..fix.len() - 1].contains('\''));
    }

    #[test]
    fn vulkan_fence_fix_checks_the_build_and_mounts_once_where_apps_start() {
        let fix = vulkan_fence_fix();
        println!("{fix}");
        // Another build is left alone, and says so for the host to warn about.
        assert!(fix.contains(&format!(
            "[ \"$1\" = {VULKAN_DRIVER_SHA256} ] || {{ echo {VULKAN_DRIVER_OTHER}; exit 0; }}"
        )));
        assert!(fix.contains(&format!(
            "grep -q \" {VULKAN_DRIVER} \" /proc/self/mountinfo && exit 0"
        )));
        assert!(fix.contains(&format!(
            "nsenter -t $z -m -- mount -o bind,ro {VULKAN_DRIVER_PATCHED} {VULKAN_DRIVER} && \
             {{ [ -z \"$old\" ] || kill $old; true; }} || \
             {{ rm -f {VULKAN_DRIVER_PATCHED}.partial; echo {VULKAN_FIX_FAILED}; }}'"
        )));
        // The zygote is the one init started: an app it is forking has its name for a moment,
        // and two ids in `$z` would break every command that takes it.
        assert!(fix.contains("for p in $(pidof zygote64); do"));
        assert!(fix.contains("[ \"$pp\" = 1 ] && z=$p; done; [ -n \"$z\" ] || exit 0;"));
        // Only zygote's children are stopped, and only ones that loaded the driver.
        assert!(fix.contains("[ \"$pp\" = \"$z\" ] || continue;"));
        assert!(fix.contains("[ \"$c\" = system_server ] && continue;"));
        assert!(fix.contains(&format!("grep -q {VULKAN_DRIVER} $m")));
        assert!(!fix[fix.find('\'').unwrap() + 1..fix.len() - 1].contains('\''));
    }

    #[test]
    fn cache_trim_reclaims_only_the_excess() {
        let trim = cache_trim();
        println!("{trim}");
        assert!(trim.contains(&format!("cached - shmem - total / {CACHE_TRIM_SHARE}")));
        assert!(trim.contains("[ $extra -le $inactive ] || extra=$inactive"));
        assert!(trim.contains(r#"echo "${extra}K swappiness=0" > /sys/fs/cgroup/memory.reclaim"#));
        assert!(trim.contains("else echo 1 > /proc/sys/vm/drop_caches"));
    }

    #[test]
    fn cold_memory_trim_takes_only_inactive_anonymous_memory_capped_and_spares_the_app_in_front() {
        let trim = cold_memory_trim();
        println!("{trim}");
        assert!(trim.contains(r#"grep "^Inactive(anon)" /proc/meminfo"#));
        assert!(trim.contains(&format!("cold={ANON_TRIM_MAX_KIB}")));
        assert!(trim.contains(&format!("-ge {ANON_TRIM_MIN_KIB} ] || exit 0")));
        assert!(trim.contains("cat /dev/cpuset/top-app/cgroup.procs"));
        assert!(trim.contains(r#"case " $top " in *" ${g##*/} "*) continue;; esac"#));
        assert!(trim.contains(r#"echo "${k}K swappiness=200" > $g/memory.reclaim"#));
    }
}
