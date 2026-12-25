# Measurements against the blueprint's budgets

Recorded by hand; each line says where and how. The budgets (blueprint section 1) are an `proteus`
executable under 30 MB, cold boot under 500 ms to the guest's first-stage `init`, and guest idle
RAM under 400 MB on the project's stripped base image.

| What | Result | Where and how |
|---|---|---|
| `proteus` executable | 1.7 MB (8.4 MB with the GUI) | CI release build, macOS arm64; CI fails above 30 MB counting `proteus` and the gfxstream renderer |
| gfxstream renderer, if linked | +6.6 MB stripped | `scripts/build-gfxstream.sh`, see `gfxstream.md` |
| Process start to Android first-stage `init` | 123-128 ms (3 runs) | Apple M-series Mac, HVF, `--boot-timing --headless`, Google's `aosp_cf_arm64_only_phone` 16644040 with this repository's kernel |
| Looking for a host gamepad at start, when there is none | +130 ms | Same Mac, plain Linux guest: 102 ms without, 232 ms with |
| Process start to Android `sys.boot_completed`, GPU | 14.2 s, first boot of a new data folder | Apple M4 Max, macOS 26.5, Proteus.app 0.3.0 with KosmicKrisp, headless, polled every 0.5 s over adb |
| Process start to Android `sys.boot_completed`, GPU, alpha.60 | 4.3-5.3 s (3 of 4 runs; one 10.7 s), existing data folder | `ps`-free wall clock from launch, `getprop` polled every 0.5 s over the ctl socket, headless, 1080x2400, 4 vCPUs, 4 GiB |
| Guest storage, sequential, alpha.60 | write 1302 MB/s (1 GiB, `conv=fsync`), read 2230 MB/s (after `drop_caches` in the guest; the host's page cache may serve it) | `dd` in `/data/local/tmp`, scratch instance |
| Host CPU of a running instance, idle | about 5% headless, about 20% with the window; 50-60% for the first minute after boot (Android's own start-up work) | Same Mac, `top`, home screen |
| Host CPU of a running instance, idle, alpha.60 | 6.4-7.9% of one core headless, 8.0-12.4% with the window (30-60 s windows, home screen, 4-8 min after boot); the window's main thread waits for events between frames | Same kind of Mac, `ps` CPU time, 1080x2400, 4 vCPUs, 4 GiB guest |
| Guest RAM in use, GPU, 20 s after boot | 1.27 GB (923 MB PSS + 342 MB kernel) | Same Mac, 4 GiB guest, `dumpsys meminfo` |
| Guest RAM in use, idle at the home screen | 1.30 GB (960 MB PSS + 344 MB kernel) | Same Mac and image, 4 GiB guest, 2 minutes after `sys.boot_completed`, `dumpsys meminfo` |

| Host RAM (Activity Monitor) handed back after the guest frees 1.5 GB | 20 s later: 4007 MB with the kernel releases shipped until alpha.55 (nothing handed back), 2238 MB with the kernel built from `guest/kernel/emu.fragment` (back to the 2266 MB idle figure) | Apple M4 Max, scratch instance, 4 GiB guest, headless, 2026-12-04: 1500 MB of `/dev/urandom` into a tmpfs, then deleted; `top -stats mem` |
| What handing memory back costs | Old kernel: idle host CPU 7.7%, 3.0-3.5 s of host CPU per 1.5 GB filled and freed. New kernel: 11.2%, 3.7-4.7 s (about 0.5 s a GB returned). The guest's fill took 2.0-2.1 s either way | Same scratch instance and Mac, headless, 2026-12-04, one run each: 30 s idle `ps -o time`, then five rounds of 1500 MB into a tmpfs, delete, 15 s; the idle gap may be the vsock modem link the old kernel never brought up, unconfirmed |
| Download through the NAT | 100 MB in 7.3-7.9 s inside Android (12.6-13.8 MB/s), against 13.1-13.8 MB/s on the Mac itself, interleaved; about 3 s of host CPU per 100 MB | Same scratch instance and Mac, headless, 2026-12-04: plain HTTP from ipv4.download.thinkbroadband.com, `nc` into `head -c 100000000`, timed with `/proc/uptime` (toybox `nc` quits soon after its input ends, so the request's input is held open; without that it stops near 1 MB, which is the tool, not the NAT) |
| NAT throughput, 0.5.0-alpha.80 against 0.6.0 | 400 MB down in 0.63-1.66 s against 0.64-0.67 s, up in 0.43-0.45 s against 0.42-0.57 s: no difference in Android. About 9 s of host CPU for the whole run either way; every checksum matched | Apple M4 Max, scratch instance, headless, 2026-12-22, two boots of each, interleaved: `nc` to a server on the Mac's loopback (`--host-loopback`) |
| Two small messages 3 ms apart from a server, there and back, 0.12.0 against 0.13.0 | the second took 7.8 and 8.0 ms (95%: 9.9, 9.8) against 0.2 and 0.2 ms (0.3, 0.3). 400 MB down 648-660 MB/s against 626-655, up 275-286 against 270-290: no clear difference | Apple M4 Max, scratch instance, headless, 2026-12-24, two boots of each, alternating, 200 pairs and three transfers a boot: `nc` in Android to a server on the Mac's loopback (`--host-loopback`) and back |
| Host CPU of a running instance, 120 Hz against 60 Hz, 1080x2400, GPU | idle at the home screen 22-24% of one core against 11-12%; at 120 Hz scrolling Settings 117-121%, a 720p video 67-72%. Nearly all of it is Android's own code on the vCPUs | Same Mac, headless, 2026-12-24, one boot each, 3x60 s idle and 3x30 s busy, `ps` CPU time |
| Leaving frames in the renderer while nobody looks (no window, or a hidden one), 0.13.0 against the change | scrolling Settings 85.1-88.3% of one core against 81.7-84.8% (mean 86.6 against 83.1); frames in Android unchanged (5962-5981, none janky); a screenshot, which now fetches its frame, 54-57 ms against 59-62 ms | Same Mac, headless, 1080x2400 at 120 Hz, 2026-12-24, two boots of each, alternating, 2x22 s a boot, `ps` CPU time. Not measured with a window: macOS did not report a covered window as hidden while the screen was locked |
| Idle host CPU, asking for the rotation every 500 ms (0.14.0) against following Android's log | 8.3-8.5% and 15.4-16.1% of one core in two boots against 4.3-5.0% and 4.5-5.1%. In a 20 s guest trace with the question switched off, guest busy time fell from 8.4% to 2.3% of one core: `sh`, `dumpsys display` and `grep` ran twice a second. Settings scrolled with no janky frames either way (439-448 frames) | Apple M4 Max, headless, GPU, 1080x2400 at 120 Hz, 2026-12-25, two boots of each, alternating, 3x60 s from 5.5 min after boot, home screen, `ps` CPU time; other work was compiling on the Mac |
| Hardware vsync left on at an idle screen, not changed | SurfaceFlinger keeps the display's vsync on for good (120 callbacks a second while nothing is drawn): the composer declares `PRESENT_FENCE_IS_NOT_RELIABLE`. With that capability patched out of the composer and SurfaceFlinger restarted it went off, but idle host CPU was 8.7-10.5% against 9.3-9.8% before: no gain to see. The composer's own thread still wakes at 120 Hz | Same Mac and image, one boot, 2x60 s each, patched in the running guest (not a shipped path) |
| Android image 17174557 (Google's newest on 2026-12-22) | boots in 9 s with a guest kernel that carries BTF. Without it (up to v0.6.0) it never started: `btf_vmlinux is malformed`, then `bpfloader-failed`. The Vulkan driver fixes do not apply to this image | Same Mac, scratch data folder, GPU, `--serial` |
| Guest kernel with BTF against the one in v0.6.0 | image 43.7 MB against 36.0 MB; the guest has 7.5 MB less RAM; 16644040 boots in the same time (5-9 s against 6-10 s, two runs each) | Same Mac, 4 GiB guest, alternating runs |
| 2 MB pages for all guest memory (`transparent_hugepage=always`), not shipped | a pointer chase over 512 MB takes 118-119 ns a step against 147-157 ns, but Android gains nothing: app launches 109-110 ms either way, compiling SystemUI and Settings 4.1-4.6 s either way | Same Mac, 4 GiB guest, 24 launches a run, two runs each; six alternating compiles |

The RAM figure is for Google's unmodified Cuttlefish image, which draws with the CPU and keeps
telephony and every other service the stripped image removes. The 400 MB budget applies to that
stripped image, which needs a Linux machine to build and has not been built.

Not measured: frame rates and input latency in games, and any comparison with Google's emulator
on the same Mac (the blueprint's benchmark); they need a game test app and Google's emulator
installed, which this machine does not have.
