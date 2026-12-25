<p align="center"><img src="assets/logo.png" width="160" alt="Proteus: a bronze coin with a trident over waves"></p>

# Proteus

Named for the Greek sea god who could take any shape: an emulator becomes whatever machine it is asked to be.

A small virtual machine monitor in Rust, being built into a lightweight Android emulator for games.
No QEMU, PCI, UEFI or ACPI: the guest sees a virtio-mmio board and is booted directly from a kernel image.

## Start here (Mac)

1. Download `proteus-<version>-macos-arm64-app.zip` from the latest release, unzip it, and drag
   **Proteus.app** to Applications. The app is not notarised, so the first time macOS refuses it; run
   `xattr -dr com.apple.quarantine /Applications/Proteus.app` once, then open it.
2. Press **Set up Android**, then swipe up to unlock.

That one press downloads the image Proteus is tested with from Google (about 1.1 GB; this project may
not redistribute it), makes an instance with the Gaming settings fitted to this computer (on an 8 GB
MacBook Air, 6 CPUs and 4 GB) and starts it. It asks for 7 GB of free disk before it downloads. If something fails, the
window says what to do, and pressing again carries on without downloading what already arrived.

Tried: the download from Google itself, stopped at 404 MB, carried on, and compared with an image
downloaded by hand (every file the same), and a new instance made from it (Android up in 8 seconds on
an M4 Max, headless); each failure against a stand-in server on this computer. Not tried: the button in
a real window, and Windows or Linux.

**Set it up myself** gives the usual pages: **Download Android**, or by hand: open
<https://ci.android.com/builds/submitted/16644040/aosp_cf_arm64_only_phone-userdebug/latest>,
download `aosp_cf_arm64_only_phone-img-16644040.zip`, unzip it into a folder, and choose that folder
under **New instance**. Newer builds start (17174557 was tried), but Proteus's graphics driver fixes
only fit this one.

Each instance is a phone of its own. The launcher starts, stops and deletes them, and **Settings**
changes everything about one: the Android image (ROM) and kernel, memory, CPUs, screen size, frame
rate, GPU, sound, gamepad, key maps, network, storage size, and a factory reset. **Quick setup**
fills memory, CPUs, frame rate and GPU in one click: **Gaming** (8 CPUs, 8 GB, 120 Hz, GPU, capped
to what the Mac can spare), **Balanced** or **Low-end**.

## Gaming

- **Frame rate up to 144 Hz.** Android runs at the rate you pick in Settings (60, 90, 120 or 144 Hz;
  `--refresh-hz` on the command line), not the 60 Hz it used to be stuck at: the display tells
  Android its rate the way a real panel does (an EDID). Measured on an M4 Max: Android's Settings
  scrolled at about 110 frames per second at 120 Hz, against at most 60 before. Not yet measured in
  a game: a game's own frame cap, its 90/120 fps options, and your Mac's screen (60 Hz on most
  displays without ProMotion) still decide what you see. Existing instances keep 60 Hz until you
  pick a rate (or Quick setup, Gaming) and restart them.
- **Input lag, measured from a touch to the screen** on an M4 Max with a 60 Hz display: about 34 to
  38 ms with Android at 120 Hz and 40 to 44 ms at 60 Hz, about half of it Android's own. Android is
  told to put the screen together 8 ms after waking an app instead of up to 17 (written at every
  start, in effect from the next one). A frame waits a little on purpose, so that one Android
  finishes late does not show as a hitch. Measured with single touches that Android's own touch
  overlay answers, not in a game.
- **FPS counter** at the top of the toolbar: frames Android showed in the last second.
- **Any window shape, no black bars.** Drag the window to any size or shape: once you let go, Android
  is told the new shape and lays itself out to fill it, at the screen's full sharpness. Portrait
  stays portrait (at most square) and landscape stays landscape, so a game turning the screen keeps
  a sensible shape. A running game is told its screen changed size, and some games restart for
  that. The Screenshot button and Cmd+S save only the picture. Limits: recordings,
  `ctl screenshot` (its pixels are the ones `ctl tap` takes) and `--frame-dump` still show the
  whole panel, bars included. A key map that names its `size` follows the window's shape (the editor
  records it), and so does a recorded macro, also on an instance with another screen size. Both place
  positions as games place their controls (by the nearest edge or the middle), so a macro recorded
  over scrolling lists or other app layouts may still miss. A recorded drag is converted point by
  point, so it can jump where it crosses from one third of the screen to the next. To have a
  hand-written macro follow too, put `# proteus-size: <width> <height>` (the screen its positions
  are on) above them. A macro
  converts each tap or swipe as it starts, and stops, lifting what it holds, if the screen is held
  the other way (landscape for portrait). Macros and maps without a size (hand-written ones, older
  recordings) hold fixed screen positions, so they miss after the window changes shape.
- **Render scale (upscaler)** per game, in **Apps**: draw a game at 85%, 70% or 50% of the screen and
  let Android scale it up (Android's own game mode), which lightens a busy GPU. 100% turns it off.
  Only for apps that say they are games (others are refused, with Android's reason shown); the game
  is restarted so it takes effect. Not yet tried on a real game.
- **Trimmed Android.** Every boot turns off what a game machine has no use for: Android's ad
  services and the on-device ad and learning services behind them, remote key provisioning (which
  calls Google's servers), device-lock financing, printing, screensavers, satellite messaging and
  demo apps. `proteus ctl <instance> shell pm enable <package>` brings one back.
- **Storage that shrinks.** Space Android frees (an uninstalled game, a deleted download) is given
  back to the Mac within seconds, so the instance's file on disk holds about what Android uses. The
  first start after updating from an older version tidies the space freed before: a few minutes of
  disk work in the background (an instance with 101 GB in use went from 211 GB to 101 GB on disk).
  Needs a host disk that can free part of a file (APFS on a Mac, ext4 or XFS on Linux); not yet on
  Windows.
- **Storage size, up or down, apps kept.** **Settings, Storage** goes as high as the computer's disk
  can hold for the instance. A bigger size is grown into at the next start, with or
  without Google apps; Android restarts once or twice to do it. A grow that is interrupted (crash,
  force quit, full disk) or fails leaves the data as it was. If the emulator is stopped in the last
  moment of a grow, start that instance with this version or a newer one next: an older one cannot
  finish it and would damage the data. How it works: for that one boot Proteus binds an init file
  kept on the instance's `/metadata`, outside verified boot, over one of the image's; a writable
  system with an overlay keeps the hook there instead. An instance that had the writable system on
  and has it off grows only with it on again. Tried on arm64 macOS; x86_64 is checked in CI.
  A smaller one shrinks
  Android's data while it runs, and the rest is given back at the next start. Android refuses a
  shrink its files do not fit in, and then nothing changes.
- **Blocking ads and trackers** is yours to turn on: add a blocklist file (plain domains, hosts or
  adblock format, such as the lists of the StevenBlack or HaGeZi projects) under **Settings, Network**.
  Blocking a game's own servers can break its login or updates, and nothing here hides the emulator
  from a game's anti-cheat; use it at your own risk.

**Apps:** the release carries **Aurora Store**, installed on first start: Google Play's catalogue,
signed in anonymously, without Google services. The image has no Google services; apps that need them
(Google sign-in, some games' logins and purchases) work after **Add Google sign-in**, on Macs with
Apple silicon only (see "Google sign-in" below). APKs,
split sets and `.apks`/`.xapk` files can also be dropped on the window to install them; any other
file dropped there is copied to Android's Download folder (folders without APKs are not copied, and
characters Android refuses in a file name become `_`). Checked headless with `proteus ctl ... add`,
which shares the drop's code; a real drop on a window has not been tried.

**The window:** Android's own Back, Home and Recents are at the bottom of the screen (or the
gesture bar: swipe up for Home, in from a side edge for Back), and also on the toolbar (hidden at
start; it opens beside the screen, never over it, from the small tab that appears at the screen's
right edge, or with ⌘\, and closes the same way) with
Power, volume, turning and screenshots. The toolbar's panels do the rest: **Apps**
(install, open, force stop, clear data, uninstall, close background apps), **Location** (coordinates,
map links, saved places, GPX routes, walking), **Sensors** (tilt, shake), **Macros** (record, edit,
play), **Key map** (load, or place taps and sticks on the screen), **Capture** (screenshots and
recordings) and **Settings**. The screen starts upright like a phone; when a game turns it to
landscape, the window turns with it.

Closing the window shuts Android down properly first (about 3 seconds); closing it again cuts the
power at once.

## Status

What works today, on Apple Silicon Macs (macOS 15 or later):

- **Android boots to its home screen**, from Google's prebuilt AOSP virtual-device image and a kernel
  built by this repository, in about 20 seconds.
- **GPU acceleration**: Android draws with this Mac's GPU through gfxstream and KosmicKrisp (Mesa's
  Vulkan driver for Apple GPUs), with MoltenVK as the fallback, all shipped in the release.
  KosmicKrisp needs macOS 26; on macOS 15 the release falls back to MoltenVK (from release 0.4.0 on,
  whose Vulkan loader is built for macOS 15). Where neither starts, the guest's CPU draws: slow, fine
  for looking around but not for games.
- The launcher and the window's controls described above.
- Networking without any host driver or admin rights: DHCP, DNS through the host's resolver, TCP and UDP.
- A sinkhole that blocks domains you list (trackers, ads) at the DNS and TLS server-name level.
- `adb` over a loopback port.
- A control socket: everything the window's controls do, from scripts (`proteus ctl`).
- Key maps for playing with keyboard and mouse, including mouse-wheel pinch zoom.
- Each host gamepad shows up in Android as a gamepad of its own, up to four.
- Sound, played through this machine's default output.
- Videos of the game with its sound (Mac only): **Capture > Record**, for as long as you like, and **Keep the last 30 seconds** with **Save last 30 seconds**. The Mac does the encoding; the MP4 goes to the Desktop. A muted emulator still records the game's sound, and the microphone is never recorded. Turning or reshaping the screen starts a second file (`-2.mp4`) and empties the 30 seconds. Linux and Windows have only Android's own recorder, without sound. Checked headless on an M-series Mac with a muted emulator and a flash and a beep every second in Android's video player (the player's own delay is included). In one 10-minute video all 625 flashes and beeps were there, the sound 22 ms after the picture at the start and 23 ms at the end (single beats from 80 ms early to 77 ms late); a 30-second clip was 32 ms early. Recording added about 4 s of processor time a minute in one measurement on a busy machine, with no extra dropped guest frames. Time the emulator is paused is left out of the video. Recording from a real window, over a reshape and over a pause, gave files with picture and sound. The panel's Record, Stop, **Keep the last 30 seconds** and **Save last 30 seconds** were pressed in a real window, over a pause: both files had picture and sound. Not tried: unmuted, or with a real game.
- Microphone, for voice chat: off unless you turn it on for an instance. It is opened only while an app in Android is recording. The current arm64 Android image's audio service takes recorded sound in 15% slower than it arrives (13% of a recording was silence, and about 2 seconds in every 20 were cut out), so with `--microphone` Proteus changes a few instructions in a copy of that service at every boot and restarts it once; the image is not changed. With the change 11 of 18 test recordings of 22 seconds (9 at 48 kHz, 9 at 16 kHz) had no gap or skip at all; the other 7 had 1 to 6 gaps of up to 0.4 seconds, some with sound repeated or out of order, where each of 6 recordings without the change had 32 to 34 gaps. Playback measured the same with and without it. At 16 kHz the delay from source to app was about 0.22 seconds in 6 recordings and 0.62 in 3, against 0.25 without the change (the delay at 48 kHz could not be measured reliably). All of this is with generated sound, not a real microphone, and recordings longer than 22 seconds were not tried. Another build of the service is left as it is, with its gaps: that includes x86_64 images.
- Several instances at once, with one able to drive the others.
- Plain Linux kernels boot too, to a shell on the serial console.

Not there yet: a Linux desktop check and an Android image of this project's own
(stripped, with sign-in). See "What is missing" at the end.

## Run Android from the command line

You need three things: the `proteus` program, a guest kernel, and an Android image (see "Start here").
The release's `proteus-<version>-macos-arm64.tar.gz` holds `proteus` with everything it loads; keep its folder
together. To build it yourself, see "Build" below; the kernel is built by the "Guest kernel" workflow
(see `guest/kernel/README.md`).

```sh
proteus                                          # the launcher
proteus --android <image directory> --gpu        # one machine, with the kernel beside proteus
proteus --kernel kernel-arm64 --android <image directory> --gpu
```

Without an instance, the first start creates `proteus-data/` inside the image directory for its storage.
`adb connect 127.0.0.1:5555` works once Android is up.

Window shortcuts (⌘ on a Mac, Ctrl+Alt on Linux):

| Keys | Does |
|---|---|
| ⌘⌫ or ⌘B | Back |
| ⌘⇧H | Home |
| ⌘O | Recent apps (swipe a card away there to close that app) |
| ⌘P | Power button: screen off and on |
| ⌘↑ / ⌘↓ | Volume up / down |
| ⌘← / ⌘→ | Turn the device a quarter turn (Android follows when auto-rotate is on) |
| ⌘S | Screenshot, saved on the Desktop |
| ⌘C / ⌘V | Copy the text copied in Android to this computer / paste this computer's text into Android |
| ⌘F | Full screen and back; on a Mac full screen turns on Game Mode, which puts the game first for the GPU and CPU, and a 144 Hz monitor runs at 120 Hz so 60 fps moves evenly |

Copy and Paste (also buttons beside the screen) move text only when pressed. Copy takes what is
already on Android's clipboard, up to 16 KB, so copy it in Android first; reading it is tried on
Android 17 only.

Useful options (`proteus --help` lists all of them):

| Option | Effect |
|---|---|
| `--gpu` | Draw with this machine's GPU; falls back to the CPU and says so if it cannot start |
| `--ram-mib <n>`, `--vcpus <n>` | Guest memory (default 4096) and CPUs (default 4) |
| `--display <WxH>` | Size of the guest's screen, held upright (default 720x1280; landscape apps turn the window) |
| `--refresh-hz <n>` | Frames per second the screen runs at: 60 (default), 90, 120 or 144 |
| `--mute`, `--no-sound` | Keep the sound card silent, or give the guest none |
| `--microphone` | Let Android record from this machine's microphone (needs the sound card) |
| `--phone galaxy-s26-ultra` | Android reports itself as that phone, so games that save their fastest frame rates for phones they know (Honor of Kings: 120 fps) offer them |
| `--headless` | No window; use the control socket or `--frame-dump` to see the screen |
| `--ctl <socket>` | Listen for `proteus ctl` commands on this local socket |
| `--logcat <file>` | Save Android's system log |
| `--serial` | A root-capable shell and the kernel log on this terminal |
| `--data-dir <dir>` | Where this instance keeps its data |

### Keeping your settings

Options given once to `proteus instance create` are kept, so one short command starts it every time:

```sh
proteus instance create android --kernel kernel-arm64 --android <image directory> --gpu --ram-mib 4096 --vcpus 4
proteus instance start android
```

The instance gets its own data, control socket (`proteus ctl android ...`) and adb port. See "Several
instances" below.

### Driving a running instance

Start `proteus` with `--ctl /tmp/proteus.sock` (keep the path short; the system limits it to about 100
characters), then:

```sh
proteus ctl /tmp/proteus.sock tap 360 640                  # pixels of the screen as shown, upright
proteus ctl /tmp/proteus.sock swipe 360 1100 360 300
proteus ctl /tmp/proteus.sock key 116                  # Linux key code; 116 is the power button
proteus ctl /tmp/proteus.sock screenshot shot.png
proteus ctl /tmp/proteus.sock screenrecord clip.mp4 30  # seconds, at most 180; no sound
proteus ctl /tmp/proteus.sock video game.mp4          # with sound, until `video stop` (Mac only)
proteus ctl /tmp/proteus.sock replay on               # keep the last 30 seconds (Mac only)
proteus ctl /tmp/proteus.sock clip moment.mp4         # save them
proteus ctl /tmp/proteus.sock install game.xapk        # an APK, a folder of split APKs, or .apks/.xapk
proteus ctl /tmp/proteus.sock add photo.jpg            # as dropping it on the window
proteus ctl /tmp/proteus.sock location 3.139 101.6869  # latitude, longitude
proteus ctl /tmp/proteus.sock location "https://www.google.com/maps/@48.8584,2.2945,15z"  # or a geo: link
proteus ctl /tmp/proteus.sock route walk.gpx 5         # follow a GPX track at 5 km/h
proteus ctl /tmp/proteus.sock walk 90 5                # walk east at 5 km/h; `walk stop` stops
proteus ctl /tmp/proteus.sock rotate -90 0 0           # degrees about x, y, z; this lays the device flat
proteus ctl /tmp/proteus.sock shake
proteus ctl /tmp/proteus.sock shell am force-stop com.example.game   # any command in Android's shell
proteus ctl /tmp/proteus.sock pad a down               # gamepad: buttons, sticks lx ly rx ry, triggers lt rt
proteus ctl /tmp/proteus.sock window-screenshot win.png    # the window, toolbar and panels included
proteus ctl /tmp/proteus.sock window-click 745 584         # click the window, as the mouse would
proteus ctl /tmp/proteus.sock window-key KeyW down         # a key of the window's key map; `up` lets go
proteus ctl /tmp/proteus.sock window-scroll 860 700 -10    # turn the mouse wheel there
proteus ctl /tmp/proteus.sock window-resize 1280 720       # resize the window; Android takes its shape
proteus ctl /tmp/proteus.sock shutdown                     # shut Android down, then switch off
proteus ctl /tmp/proteus.sock pause                        # freeze Android; `resume` continues
proteus ctl /tmp/proteus.sock stop                         # switch off at once, like pulling the plug
```

The socket is created for your user only. Anyone who can connect to it controls the guest.

### Pause

The pause button on the toolbar, **Pause** in the launcher, or `proteus ctl <socket> pause`
freezes Android where it is: it uses no processor until you click the dimmed picture,
**Resume**, or `ctl ... resume`. A playing macro and a walk on the map wait too, and a video can still
be stopped and saved. Android's own clock for timers stands still meanwhile, and the
time of day is set from the computer's afterwards. Online games lose their connection on a long
pause. While paused, `ctl` commands that need Android (shell, taps, install) are refused; closing
the window or `shutdown` continues Android first and shuts it down properly. Android must have
finished starting.

Linux (x86_64) pauses the same way and needs Linux 5.16 or newer; an older one says that Android
could not be paused and keeps it running. CI tries it on real KVM: a tiny guest's two clocks
(TSC and kvmclock) do not see a pause, and Android paused for 95 s reports no stall or lockup.
Not tried there: the buttons in a window by hand, and a computer that sleeps during a pause.

Windows is **untried**: no machine we have can run it. It has no Pause button; `ctl ... pause`
asks the hypervisor to stop the guest's time (Windows 10 1903 or newer), and if that is refused
Android keeps running.

Tried headless on a Mac: a 15-minute pause (no processor time, a counter in Android carried on,
no ANR, tombstone or stall in the logs, the clock right and the network up a minute later), 100
quick pauses and resumes, and shutting down while paused. In a real window: the toolbar's button, the
click on the picture to go on, and Cmd+Q while paused. Not tried: the launcher's button by hand, sound
and the microphone, a game.

### Playing with keyboard and mouse

A key map says which keys and mouse movements stand for which touches: taps, a virtual joystick on
four keys, and a "look" mode in which the mouse drags the view. `assets/keymaps/example.toml` explains
the format; copy it, put your game's button positions in, and start with `--keymap <file>`. Keys the
map does not use still reach Android as a keyboard.

An **aimed skill** (MOBA games) holds a finger on the skill's button while its key is down and drags
it the way the mouse points from your character (the middle of the screen unless set); letting go
casts, and a cancel key drags it to the game's cancel place first. It reads the pointer, so it aims
while the pointer is free; with a camera map that holds the mouse, a skill is cast without a drag.
A tap can instead **repeat** while its key is held (10 times a second unless the map says, at most
20), or **stay down** from one press to the next (auto-run, crouch), and a key can **swipe** from
one place to another in a set time. Leaving the window, pausing,
turning the screen or switching the map lifts it, as it does every finger of the map. A **gamepad** can feed a map, for games that only know touch: its buttons work as keys do, its
sticks as a stick or to turn the view (the right one also aims a held skill). While such a map is
on, and its window is in front, the gamepad belongs to the map and Android's gamepad is left alone;
Android still sees one plugged in. Not tried with a real gamepad.
An older Proteus refuses a map that has a kind of control it does not know.

To have the map follow the app in front, put maps in a folder named after the apps' package names
(`com.example.game.toml`), optionally with a `default.toml` for every other app, and start with
`--keymap-dir <folder>`. The emulator checks which app is in front once a second.

Releases carry ready-made maps for some games (`assets/keymaps/presets`, so far Wuthering Waves
and Honor of Kings, measured on a 2400x1080 screen). A map that names its `size` is converted to
your screen: positions keep their place by the nearest edge or the middle and scale with the short
side. That follows how games usually lay out their buttons, so check them in the editor. Each start copies the ones a `--keymap-dir` folder has no map for into it;
your own map for a game is never replaced. A map may hold more keys than the touchscreen has
fingers: a key borrows a finger while it is down.

### Several instances

```sh
proteus instance create farm --kernel kernel-arm64 --android <image directory> --ram-mib 2048
proteus instance start farm                      # its own data, control socket and adb port
proteus instance list
proteus ctl farm tap 360 640                     # an instance name works where a socket path does
proteus instance clone farm farm2                # apps, logins and settings; farm must be stopped
proteus instance save farm                       # a restore point; farm must be stopped
proteus instance points farm                     # number, age, size
proteus instance back farm 1                     # go back; how it is now is saved first
proteus instance drop farm 1                     # asks first; deletes that point
proteus instance rm farm                         # asks first; deletes its Android data for good
```

Instances live in `~/Library/Application Support/proteus/instances` (set `PROTEUS_HOME` to move them). They
share the Android image, read-only. Each takes the next free adb port from 5555 up; `proteus` says which.
Memory is per instance.

To have a second copy of a game account, duplicate a stopped instance: **Duplicate** in the launcher,
or `instance clone`. On APFS, and Linux filesystems with reflinks (Btrfs, XFS), the copy shares disk
space with the source until one of them writes; elsewhere it takes what the source takes, holes of the
disk images kept. A copy is the same Android device with the same accounts, so a game or Google may
sign one of them out if both play at once. Locally both run side by side (each has its own network and
takes its own adb port). Tried on macOS/APFS: boot, clone, both booted at once with `--sync`. The
copy without shared blocks has unit tests on macOS only; Linux and Windows copies were not run.

To play several at once, start one with `--sync <instance or socket>` (repeatable): its touches,
keys and gamepad moves are sent to the others as well. Touches are moved to the same place on a window of
another size or shape, as macros are; one held the other way (landscape for portrait) gets none.

### Restore points

**Restore points** beside a stopped instance in the launcher (or `instance save` and `back`) saves it
as it is, to go back to when a game update, an app or a setting broke something. A point holds Android's
data (apps, logins, Android's settings, and the own system copy with Google's apps) and the instance's
Proteus settings, storage size included. Key maps and macros are not in it and stay as they are. Online
games keep progress on their own servers: going back does not undo that.

Going back first saves the present as a point, so it can be undone, and an interruption leaves wholly
the old or wholly the new state (unit tests cut it at every step; no power cut was tried). Points live
in the instance's folder: deleting the instance deletes them, a factory reset keeps them, a duplicate
does not get them. Nothing deletes a point by itself, also not the ones going back saves. On APFS and
reflink filesystems a point takes little space until things change; elsewhere it takes what Android's
data takes, which is said before. If the Android image a point's settings name is later replaced, its
system copy is made again and changes to it (Google's apps) are lost, as at any start.

### Google sign-in

On Macs with Apple silicon only: there is no Google package for x86_64 guests, so the Linux and
Windows builds leave these buttons off. Google's apps are downloaded by you, never shipped here. Turn on the writable system in **Settings**,
restart the instance, then press **Add Google sign-in** in the launcher (or run
`scripts/install-google.sh <instance>`). Android restarts up to three times. Then press **Play
Protect** and register the device ID it shows with Google, or the Play Store refuses the device.

### When something goes wrong

The launcher says what happened beside the instance, with one button where there is a safe fix:
image folder moved or incomplete, kernel missing or unusable, a memory or CPU setting that does not fit,
disk full, instance already running, emulator killed or crashed. While an instance runs it says when
the GPU did not start, Android is slow to boot (5 minutes), Android has no internet (not checked
with a blocklist), or storage in Android or on the computer is almost full (looked at once a minute).
None of the buttons deletes anything. **Save report** writes one text file to the Desktop with the
version, the instance's options and Proteus's own log lines; home-folder paths, the account name and
email addresses are masked, and Android's console and what was typed are not included. A first start
that fails shows the same sentence and button on the setup page.

Tried: the failures above provoked headless on a Mac with Apple silicon (no internet by cutting it
inside Android, the GPU note on a build without GPU support). Not tried: the buttons in a
real window, a real host network outage, a crash of the GPU renderer, Linux and Windows.

### Gamepads

Each gamepad plugged into this machine becomes a gamepad of its own in Android, up to four, so
two-player games on one screen see two controllers. It can be plugged in before or after Android
starts, and shows up a few seconds later. While none is plugged in, Android has none, so games keep
their touch controls. Unplugging one (or a wireless one going to sleep) removes it from Android too,
and it gets the same guest pad when it is back, where that is still free. A fifth drives the first.
Start with `--gamepads <n>` to always have `n` (`--gamepad` for one; host pads beyond that drive the
first), or `--no-gamepad` for none, or choose it under Controls in the launcher.
`proteus ctl <socket> pad 2 a down` moves the second pad. Android gives out its own controller
numbers, which need not match the order here.

## Build

Needs Rust (the version in `rust-toolchain.toml`).

```sh
cargo run --release -p vmm -- --kernel <Image> --initrd <ramdisk> --serial
```

`cargo run` and `cargo test` sign the binary automatically. To sign a binary you built with `cargo build`:

```sh
codesign --sign - --force --entitlements packaging/macos/hv.entitlements target/release/proteus
```

macOS refuses hypervisor access to unsigned binaries.

With GPU acceleration, as the release is built (needs `cmake`, `ninja` and Homebrew's `molten-vk`
and `vulkan-loader`):

```sh
scripts/build-gfxstream.sh <work folder> <gfxstream folder>
GFXSTREAM_PATH=<gfxstream folder> cargo build --release -p vmm --features gpu
scripts/bundle-macos.sh target/release/proteus <gfxstream folder> <out folder>
<out folder>/proteus --kernel ... --gpu
```

The out folder holds `proteus`, gfxstream's renderer, the Vulkan loader and MoltenVK, and their
licences, and runs as it is. `docs/gfxstream.md` has the details and the other driver, KosmicKrisp.

On Windows, from Git Bash, with Visual Studio 2022 and its C++ Clang tools, and `cmake` and `ninja`
on the path; the GPU's own Vulkan driver is used:

```sh
scripts/build-gfxstream.sh <work folder> <gfxstream folder>
GFXSTREAM_PATH=<gfxstream folder> cargo build --release -p vmm --features gpu
cp <gfxstream folder>/gfxstream_backend.dll target/release/
target/release/proteus.exe --kernel kernel-x86_64 --android <image directory> --gpu
```

On Linux the two build commands are the same, with `libgfxstream_backend.so` to copy; they also need
`clang` (`CC=clang CXX=clang++`), `ninja-build`, `libx11-dev`, `libx11-xcb-dev` and `libxcb1-dev`.

A plain Linux kernel must be an uncompressed ARM64 `Image`. To use the serial console it needs the 8250
driver; for disks it needs virtio-mmio and virtio-blk built in.

## Network

The guest gets `10.0.2.15`, with gateway and DNS at `10.0.2.2`. IPv4 only.

| Option | Effect |
|---|---|
| `--blocklist <file>` | Block every domain in the file, and its subdomains. Plain domain lists, hosts files and `||domain^` rules are understood. Repeatable. |
| `--allowlist <file>` | Domains that stay reachable even if a blocklist names them. Repeatable. |
| `--adb-port <n>` | Loopback port for `adb connect 127.0.0.1:<n>`. Default 5555; 0 turns it off. |
| `--allow-quic` | Let QUIC through. By default UDP 443 is dropped so apps fall back to TLS, where the server name can be checked. |
| `--host-loopback` | Let the guest reach this machine's localhost at `10.0.2.2`. Off by default, because every app in the guest could then reach services meant only for this machine. |
| `--no-net` | No network device at all. |

No blocklist is bundled; pass the lists you want. What the sinkhole cannot do: it cannot see inside encrypted
traffic, and it cannot block tracking or ads that a game serves from the same host as its own content.
DNS over TLS is always dropped so that lookups cannot bypass it.

## Tests

```sh
cargo test --workspace
```

Tests under `crates/hv/tests` run small guests on the real hypervisor. Set `PROTEUS_SKIP_HV_TESTS=1` on a
machine that has none, such as a hosted CI runner.

The code that reads what Proteus does not control (boot images, virtio rings, guest network frames, disk
images, app archives, control lines, routes) also has seeded fuzz tests that run briefly with the rest.
`PROTEUS_FUZZ=300` runs 300 times as many cases.

`crates/vmm/tests/linux_boot.rs` boots real kernels when these point at files, and reports itself skipped
otherwise. Its network test binds loopback ports on the host.

| Variable | What it needs |
|---|---|
| `PROTEUS_TEST_INITRD` | A ramdisk whose init mounts `/proc` and `/sys` and ends in a BusyBox shell on the console |
| `PROTEUS_TEST_KERNEL` | An ARM64 `Image` with virtio-mmio, 8250 and PL031 built in |
| `PROTEUS_TEST_BOOTCONFIG_KERNEL` | An ARM64 `Image` built with `CONFIG_BOOT_CONFIG`, such as a stock Android GKI kernel |

## Versions

Releases are numbered `major.minor.patch`: a new feature raises the middle number, a release of fixes
only the last. The number is the one in `Cargo.toml`. Up to 0.5.0 every change was an alpha of its own.

## Privacy

The emulator sends nothing anywhere on its own behalf: no analytics, no crash upload, no update check.
The launcher's **Update Proteus** button fetches the newest public release only when pressed, with
the system's own `curl` (no GitHub CLI or login needed), and replaces the program (the whole app on
macOS) and the kernel beside it; restart Proteus afterwards.
**Download Android** likewise asks Google's build site for an image only when pressed.
`deny.toml` bans analytics, crash-upload and HTTP client crates from the dependency tree, and CI enforces it.

## Layout

| Path | Contents |
|---|---|
| `crates/hv` | Hypervisor traits, and the Hypervisor.framework and KVM backends |
| `crates/arch` | Board address map, device tree, kernel loading, PSCI, bootconfig |
| `crates/devices` | MMIO bus, UART, RTC, virtio-mmio transport, virtio block, network, display, input, console and sound devices |
| `crates/net` | Userspace NAT, DHCP, DNS, sinkhole policy, adb forward |
| `crates/vmm` | The `proteus` binary: board wiring, Android image assembly, window, control socket |
| `guest/kernel` | Configuration of the guest kernel |

## What is missing

Honest list, most important first:

- **GPU acceleration is new.** It has not been measured against Google's emulator yet, and frames
  are read back once on their way to the window (about 1.5 ms each for a 1080x2400 frame, measured
  in Android's own apps, not under a game's load). Under MoltenVK an app's drawing could stall (Aurora
  Store froze on its first tap), which is why KosmicKrisp is tried first; on Macs where KosmicKrisp
  does not load (older than macOS 26), MoltenVK is what runs.
- **No Bluetooth or phone network.** The board has neither, so Bluetooth is switched off at boot.
- **More game controls.** Key maps are written by hand; few games have a preset yet, since
  every position is measured on the game's own screen.
- **Not yet tried for real:** key maps' aimed skills, repeats, kept taps and swipes in a game, or
  with a hand on the mouse and keyboard (in a real window, driven by `window-key` and `window-move`,
  Android got the right touches at the right times, over a pause too); a gamepad's sticks in a key map; physical gamepads, one or several, unplugged and plugged back in (the
  guest pads were checked with `--gamepads` and the `pad` command, plugging in and out with a simulated connect), dropping a file on the window (what it does
  was checked through `proteus ctl ... add`), and a split set of several APKs of one
  app (one-APK sessions and refused mixed sets were checked).
- **An image of this project's own.** Building Android needs a large Linux machine this project does
  not have, so it runs Google's unmodified test image, trimmed at each boot, not stripped.
- **Linux and Windows hosts.** On x86_64 Linux, `proteus` runs on KVM: Google's x86_64 Cuttlefish image
  with this repository's kernel boots to Android with adb in about a minute, headless, in CI
  (`scripts/fetch-cuttlefish.sh aosp_cf_x86_64_only_phone-userdebug <dir>` fetches the image). CI also
  opens the launcher on X11 and Wayland and Android in an X11 window, all on virtual screens
  (`scripts/check-linux-window.sh`). From release 0.8.0 on the package can draw with the GPU, through
  the Vulkan driver of the system; CI boots Android that way on Mesa's software driver. A real
  graphics card, a real Linux desktop, sound (ALSA) and gamepads have not been tried there; building needs `libasound2-dev` and `libudev-dev`. Plain Linux test kernels
  must find their hardware through the MP table and `virtio_mmio.device=` on the command line; the
  board has no ACPI.
- **Windows hosts (preview).** On Windows x86_64, `proteus.exe` runs on the Windows Hypervisor
  Platform (`crates/hv/src/whp.rs`) with the same x86_64 Cuttlefish image and kernel as Linux.
  Checked on a Ryzen 7 9700X with an RTX 5070: Android boots to the home screen in about a
  minute, adb answers on 127.0.0.1:5555, and with `--gpu` it draws through gfxstream on the GPU's
  Vulkan driver (SurfaceFlinger reports ANGLE on "Virtio-GPU GFXStream (NVIDIA GeForce RTX
  5070)"). Releases carry the GPU renderer from 0.8.0 on; that check was made with a build of its own,
  not with the package. An idle home screen costs about a sixth of one host core. It needs the
  HypervisorPlatform feature on (`Enable-WindowsOptionalFeature -Online -FeatureName
  HypervisorPlatform` and `bcdedit /set hypervisorlaunchtype auto`, then a restart). Up to 0.8.0 the
  program did not even open while that feature was off. Sound,
  gamepads and a long session have not been tried there yet. Keeping the guest from the
  host's own addresses, the free-space cap on the userdata slider and giving discarded space back to
  the disk are tested on a Windows machine, but not yet with Android running. The last one zeroes
  ranges of the image, so try it on a scratch one first.

Things to know: a ping from Android goes
to the real network and back (on macOS and Windows, and on Linux when `net.ipv4.ping_group_range`
lets the user open an ICMP socket). Where Linux does not, the emulator answers every ping itself, so
use a real connection to test the network there. The gateway (10.0.2.2) is always answered by the
emulator. Hop limits count as on a real network, the gateway being the first hop, so `ping -t` and
`tracepath` show the routers on the way. This is checked on macOS. On Linux only the network's tests
have run (inside Android, with no real router on the way), and the Windows code (pings only: without administrator rights Windows tells a program
nothing about its datagrams, so a UDP trace shows the gateway and then no answers) only
cross-linted. A TCP trace shows the gateway and then the destination: the emulator accepts the
connection itself. Games that detect
emulators may refuse to run, and nothing here hides the emulator from them.
