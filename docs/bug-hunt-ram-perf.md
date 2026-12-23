# Deep bug hunt: host RAM and performance (2026-12-03)

Full audit of the emulator's memory and hot paths: GPU device and 3D bridge, the frame pipeline,
the VMM core and HVF backend, the NAT, every virtio device, and the window/GUI. What was found,
what was fixed, and what is left as observations, below. Verified with `cargo test --workspace`
and `cargo clippy` after the fixes.

## Seventeenth pass: one copy less per frame (2026-12-24)

- **Fixed: every frame shown was copied twice by the CPU.** gfxstream read the colour buffer into
  its staging buffer, copied that into the resource's linear buffer, then copied that to the
  buffer Proteus gave. `zzzzzz-readback-direct.patch` copies from staging to Proteus's buffer;
  other reads (part of a resource, the guest's own pages, YUV) go as before. A colour buffer is
  written back whole, so a guest write of part of one now reads it into the linear buffer first
  (not seen to happen, not tested). 10.4 MB less to
  copy per 1080x2400 frame. Read-back time while Settings scrolled, 1080x2400 at 60 Hz, scratch
  VM, A and B booted in turn: median 0.58 ms before, 0.43 ms after (15 and 16 five-second
  averages, ranges 0.50-1.09 and 0.37-1.01; other builds ran on the Mac, so take the size of
  the gain as rough). A test library read every frame both ways: no byte differed in 1161 frames
  at 720x1280 (boot, Settings, home, ten app switches) or 1361 at 1080x2400 (that library also
  refreshes the linear buffer, so it says nothing about partial writes). Screenshots A against B
  at 1080x2400 (first frame after boot, home, Settings, and both after ten switches, status bar
  in demo mode): three identical byte for byte, two differ only in the lock screen's minute and
  Settings' "23% / 24% used". A failed read now leaves the caller's buffer as it was (an older
  frame) instead of the last good copy. Not checked: a game, the window, Linux, Windows.
- **Counted, not costed, left.** The copy was picked by reading the code; these were counted
  afterwards, under the test library that reads twice. Per shown frame while Settings scrolled
  (800 frames): 35 control commands,
  24 queue kicks (each a vCPU exit), 16 worker wake-ups and 16 interrupts; no fences after boot.
  The guest's idle waits and vCPU exits other than these kicks were not counted. Removing the
  one CPU copy left would need the window's buffer imported into Vulkan as host memory.

## Sixteenth pass: the heap limit and GPU stalls (2026-12-22)

- **"128 MB graphics heap per app" is not an app memory limit.** It is KosmicKrisp's geometry
  heap (`kosmickrisp-small-geometry-heap.patch`), made only when needed. On v0.8.0 the guest sees a
  55 GB Vulkan heap, and a WebGL page holding 2 GB of textures drew. The one thing the size bounds
  is a single unrolled draw or tessellation. A triangle fan of 11184809 vertices drew and one of
  11184810 (the heap's last byte) drew nothing, with no GL error, and the app and VM went on. The
  whole draw is skipped: with the only visible triangle first and 12 million vertices, nothing
  appeared, so nothing is seen to be written past the heap. No game draws that in one fan, so it
  stays. Tessellation and indirect draws over it are not tested.
- **Fixed, seen on the way: non-indexed fans drew wrong or not at all.** KosmicKrisp unrolls
  every fan (Metal has none) and gave the unroll the restart index for non-indexed draws too,
  where Vulkan does not apply restart. With restart enabled (WebGL2 always is) and no index buffer
  bound yet that index is 0, so vertex 0 was cut out: a 3-vertex fan drew nothing, a larger one
  turned around the wrong pivot. Flat-shaded non-indexed draws that are unrolled took the same
  path. `kosmickrisp-restart-only-indexed.patch`. Under WebGL2 the 3-vertex fan, the instanced
  fan, fans of 4 and 500 pivoting on vertex 0 and a flat-shaded fan were wrong before and right
  after, with async pipelines on and off. Indirect fans are not tested.
- **GPU stalls.** Only the compositor's and the display's waits were repeated; the renderer's own
  colour buffer and buffer copies still aborted the VM after 5 s (uploads) or 15 s (readbacks).
  `zzzzz-gpu-stall-wait.patch` now repeats those too (65 s). Checked by making the first three
  waits of a test build report a timeout: Android booted and drew. Past 65 s the program still
  aborts. Mesa ends a fence wait with `DEVICE_LOST` once Metal reports a failed command buffer
  (`vk_common_WaitForFences`, `check_device_lost`), and gfxstream aborts on that however long the
  wait was; a GPU that neither fails nor finishes would turn an unbounded wait into a frozen
  window, so the bound stays. A real GPU stall was not produced.

## Fixed, fifteenth pass: the driver releases shipped, and the geometry heap (2026-12-04)

1. **H — alpha.55 to alpha.58 did not ship this repository's KosmicKrisp.** `scripts/pack-local.sh`
   copied whatever driver it was given, and those releases were given Homebrew's build
   (`/opt/homebrew/Cellar/mesa/26.3.0` in its strings): none of `packaging/mesa/*.patch` (async
   pipeline builds, fence polling, residency, zeroed images, ...). From alpha.56 it also came
   without the six X11 libraries Homebrew's build links (`@loader_path/libxcb.1.dylib` and
   others), so it could not load at all: the GPU check failed ("Cannot add any library for
   Vulkan loader") and every start fell back to MoltenVK, which lacks OpenGL ES 3.1. Packing now
   refuses Homebrew's build, bundles the driver's libraries with `scripts/bundle-dylib.py` as
   `bundle-macos.sh` does, and refuses any shipped library that does not load as packed.
   Check a release with `otool -L lib64/vulkan/libvulkan_kosmickrisp.dylib` and the instance
   log's first lines (`the main GPU driver did not start` means the fallback ran).

2. **M — 128 MB of host RAM per Android app that unrolls a draw.** (Item 2 of the fourteenth
   pass.) `kosmickrisp-small-geometry-heap.patch`: unrolls of direct draws (triangle fans, 8-bit
   indices, restart, last-vertex flat shading) know their size when recorded, so their bound is
   counted on the CPU exactly as `poly_setup_unroll_for_draw` allocates (4-byte indices plus
   16 bytes of alignment each) and they take an 8 MB heap, at most 4 MB per command buffer so two
   overlapping command buffers still fit. Tessellation, indirect unrolls and anything over the
   budget still take the 128 MB heap, created only then. Overflow is not caught on the GPU
   (`printf_abort` compiles to a bare `return`), so the CPU bound is the only guard: checked on
   the scratch instance with a WebGL page in `webview_shell`: its one unrolled draw, a
   non-indexed fan of 2000 vertices, peaked at 23976 bytes on the GPU against a CPU bound of
   23992 (1998 x 12 + 16). A 3-million vertex fan (36 MB bound) went to the 128 MB heap and drew
   correctly. The instance log says which heaps a device made and why
   (`kosmickrisp: 8 MB geometry heap created for a direct draw's unroll`; the 128 MB one names
   tessellation, an indirect draw's unroll, or an unroll over the small heap's budget).
   Twenty 20000-vertex fans a frame peaked at 239976 bytes against a bound of 239992: every
   unroll breaks the encoder, and `kk_cmd_buffer_dirty_all_gfx` then clears the heap's use, so
   the bottom and the bound both start again at each unroll and bounds never sum in practice.
   A draw over the 4 MB budget logged `128 MB geometry heap created for an unroll over the small
   heap's budget`. Secondary command buffers are replayed into the primary
   (`vk_common_CmdExecuteCommands`), so they share its bound.
   Not verified: indexed draws' bounds (read, not measured). The saving is shown on a synthetic
   WebGL page only: in this pass's runs (a 12-minute soak of Settings, Aurora and the page),
   Android's own apps created at most one 8 MB heap, so which of them made the 2 to 6 heaps of
   the earlier runs is not known. Of games only SuperTuxKart ran (item 3); it created no
   geometry heap in that boot.
   Host GPU memory on alpha.59, scratch idle with Settings in front: 671 MB of
   `IOAccelerator (graphics)`, 2.3 GB footprint (not a same-session A/B with the 1553 MB above). `packaging/mesa/measure/geometry-heap-peak.patch` is rebased on top and logs
   each heap's peak when its device goes.

3. **Open, measured — every drawing app stalls once a frame until the GPU is idle.** Mesa's guest
   driver (`ResourceTracker::on_vkQueueSubmitTemplate`) answers a submit that signals a sync-fd
   semaphore or fence (Android's frame fences) with `vkQueueWaitIdle` on the app's own thread,
   then signals the fd itself. It only takes the cheap route (`vkGetSemaphoreGOOGLE` and a host
   sync object) when the host offers fence passing (`kParamFencePassing` plus the capset's
   `externalSync`), which Proteus does not. An instrumented host on the scratch instance counted
   one wait per frame for Settings, SystemUI, the launcher and WebView (300 in 5 s while
   scrolling; 0.2 to 0.35 ms each at UI load, about 30 a second and 0.35 ms each for a WebGL
   page). Each wait also holds the host queue's lock, so the app's next submit waits too. At UI
   load that is noise; for a GPU-heavy app it removes CPU/GPU overlap (frame time becomes CPU
   plus GPU). Games that present only through the swapchain may never take this path (their
   frame fence comes from `vkQueueSignalReleaseImageANDROID`, which is already asynchronous), so
   `packaging/gfxstream/zz-queue-wait-idle-log.patch` logs, once a minute per app,
   `gfxstream: <app> waited for its GPU queue to go idle N times in 60 s, M ms in all`.
   Games do take it: SuperTuxKart 1.4 (F-Droid, OpenGL ES through ANGLE) racing on the scratch
   instance at 60 fps waited 6459 times a minute (about 2 a frame), 1.6 to 1.8 s in all; its GPU
   load there is light, so each wait is short (0.27 ms), and a GPU-heavy game would wait up to
   its whole GPU frame each time.
   Why the host cannot simply answer sooner: the guest driver here is built without goldfish
   sync (`/dev/goldfish_sync` is not in `com.google.cf.vulkan`'s `vulkan.ranchu.so`) and uses
   virtio-gpu native sync, where a semaphore's sync fd is made once, at `vkCreateSemaphore`
   (`GFXSTREAM_CREATE_EXPORT_SYNC_VK`), and the host's `asyncWaitForGpuVulkanWithCb` treats the
   semaphore as a fence it does not know, so the fd signals at once. The idle wait inside the
   submit is what makes the work finish before anyone waits on that fd; skipping it would let
   SurfaceFlinger read half-drawn frames. A real fix needs either fence passing (a guest kernel
   `VIRTGPU_PARAM_CREATE_FENCE_PASSING`, which mainline lacks, plus the host's
   `STREAM_RENDERER_FLAGS_VULKAN_EXTERNAL_SYNC`) or a rebuilt guest driver that makes a fresh
   export fence per submit (`createFence` on a fence added to the submit) instead of waiting.
   Both are large; the per-app log from real games (WuWa, HoK, Endfield) should decide it.
   Upper bound measured: a test-only host build that answered the wait at once (unsafe, never
   shipped) left SuperTuxKart's tutorial race at the same rate as the shipped behaviour on a
   144 Hz display (106.7 fps both, six one-second samples each; the waits went from 1.9 s a
   minute to 0.1 ms). The 106.7 fps was the game's own limit (`max_fps="120"` in its
   `config.xml`, overshot by its sleep). With it raised to 1000 the A/B was repeated: at
   1080x2400 / 144 Hz both ran at 144 fps (p99 frame interval 7.4 to 8.9 ms), the waits taking
   8.6 s a minute with the shipped behaviour (36640 waits, about 4 a frame); at 1440x3200 /
   120 Hz both ran at 120 fps (p99 8.7 to 9.0 ms), the waits taking 11.0 s a minute. So a game
   can spend a sixth of its render thread's time in these waits and still hold the display's
   rate here; the stall only costs frames when the game's own CPU work plus the GPU frame no
   longer fits a refresh, which SuperTuxKart never reaches on this Mac.
   Soak, alpha.60 as shipped, SuperTuxKart racing 15 minutes at 1080x2400 / 144 Hz: 144 fps
   throughout (one-second windows, p99 frame interval 7.3 to 9.3 ms), the game's sync_file fds
   flat at 52 to 55, host footprint 3.2 GB falling to 2.9 GB, and no device loss, no
   `virtio-gpu: refused`, no seqno give-ups, no driver fallback. First soak on a real game.
   Host GPU memory with SuperTuxKart racing (alpha.60, 9 Vulkan devices, 1.2 GB of
   `IOAccelerator (graphics)`, 3.1 GB footprint), ranked by bytes: 14 x 20.2 MB (283 MB, pairs of
   one-frame heaps, see the fourteenth pass), one 256 MB shared region (128 MB resident), 23 x
   8 MB (184 MB), 10 x 10.1 MB (101 MB). No geometry heap was created. KosmicKrisp allocates
   nothing of 8 MB itself (command buffers take 128 KB blocks; the small geometry heap was not
   made), so the 8 MB blocks are the apps' own `vkAllocateMemory` (block-sized sub-allocators),
   like the frame-sized ones: not attributed by call stack. Note `vmmap` suspends the process
   while it reads it (a 1.4 s frame in that sample).
   The user's own games, offline: an APFS clone (`cp -c`, copy-on-write, deleted after) of the
   user's instance data booted headless with every top-level domain on `--blocklist` and the
   guest's outbound traffic dropped with iptables before any game started (adb still answered;
   `--no-net` would have turned adb off too). Each game stopped at its sign-in or network screen,
   so these are title scenes, not gameplay: WuWa (Unreal) at 29.5 fps (its menu cap, p99 frame
   interval 50 ms) waited about once a frame, 0.29 to 0.35 s a minute; HoK 1586 waits a minute,
   0.42 s; Endfield logged none (it stopped before drawing much). So the user's games do take the
   wait path, about once a frame, costing under 1 % of a thread at title load; gameplay was not
   reachable offline.
   SuperTuxKart reaches the display's rate (144 Hz at 1080x2400, 120 Hz at 1440x3200) once its
   own limit is raised; the emulator is not what held it at 106.7 fps.
   Harness: SuperTuxKart from F-Droid (`org.supertuxkart.stk_312.apk`) on the scratch instance;
   set `max_fps="1000"` in `Android/data/org.supertuxkart.stk/files/supertuxkart/home/
   supertuxkart/config-0.10/config.xml`; the first-run prompts lead into the tutorial race with two taps (privacy "No" at 1542,810,
   tutorial "Yes" at 958,720), and `dumpsys SurfaceFlinger --latency` on its
   `SurfaceView[...](BLAST)` layer gives the frame rate.

4. **Checked, no action — idle host CPU.** alpha.60 headless at the home screen, 7 to 8 minutes
   after boot: 6.4 to 6.9 % of one core (60 s windows). Most of it is the vCPUs running guest
   code (`hv_trap` in a host profile). The guest at idle takes about 330 timer and 285
   function-call IPIs a second; ftrace (`events/ipi` with stack traces) puts the IPIs on ordinary
   cross-CPU wakeups (binder transactions, epoll, futex, RCU, SensorService), plus the
   `sh`/`dumpsys` that Proteus's orientation poll (every 0.5 s) and foreground-app poll (every
   1 s) start through adb. A test build with both polls slowed to once an hour measured 2.7 to
   7.9 % over six windows (mostly 6.8 to 7.9 %): no saving, so the polls stay as they are.

## Fixed, fourteenth pass: the guest never handed memory back (2026-12-04)

1. **H — every release since 2026-11-18 shipped a kernel without the balloon or vsock driver.**
   `guest/kernel/emu.fragment` has built `CONFIG_VIRTIO_BALLOON`, `CONFIG_PAGE_REPORTING` and
   `CONFIG_VIRTIO_VSOCKETS` in since c7f1c2c, but both kernel workflow runs after it failed (the
   account's Actions were blocked), and releases take the newest *good* run, 9ccff0a's, where the
   two drivers are modules. The board loads no modules, so the balloon device sat unbound: free
   page reporting never ran, `host_ram.rs` was never asked to release anything, and every page
   Android had ever touched stayed charged to the Mac (the user's instance: 8.1 GB in Activity
   Monitor, 4.3 GB of it compressed, with Android using about 3 GB). vsock was unbound too, so
   the radio service's modem link never came up. A rerun of the workflow (run 47260123185) built
   both in; the measurement is in `measurements.md` (4007 MB held against 2238 MB after freeing
   1.5 GB). The audit's "RAM accounting: audited clean" below checked the host side only; the
   check that would have caught this is `readlink /sys/bus/virtio/devices/*/driver` in the guest.
   Releases must ship the kernel of the newest run on `main`, and that run must be green.

2. **Open — 128 MB of host RAM per Android app that draws, for a heap it barely uses.**
   With the balloon fixed, graphics is the largest host cost: 1.55 GB of `IOAccelerator` on an
   idle scratch instance whose own graphics buffers total 141 MB (`dmabuf_dump`). Of it,
   128 MB blocks, one per guest Vulkan device (Settings, SystemUI, the launcher...), are
   KosmicKrisp's tessellation/unroll heap (`kk_init_heap`, `kk_cmd_draw.c`, mesa-26.3.0). It is
   created the first time a device needs it (ANGLE's triangle fans and primitive restart unroll
   through it) and freed only with the device: force-stopping Settings dropped 1553 MB to
   847 MB. Measured on this Mac (scratchpad `mtltest`): a 128 MB Metal heap or buffer costs
   nothing until it joins a residency set; `requestResidency` charges all 128 MB at once,
   touched or not, and KosmicKrisp keeps every allocation in its device's residency set. A
   smaller heap is the fix, but overflow aborts on the GPU (`poly_heap_alloc_offs`), so the size
   must come from the peak `heap->bottom` in real games (HoK, WuWa, Endfield) first. The 20 MB
   (x9) and 10 MB (x16) blocks are the next suspects (per-device descriptor tables:
   `KK_MAX_DESCRIPTORS` is 1 << 20).
   Measuring it: `packaging/mesa/measure/geometry-heap-peak.patch` (not applied by
   `scripts/build-kosmickrisp.sh`, which takes only `packaging/mesa/*.patch`) records the most
   any command buffer took and prints `kosmickrisp: geometry heap peak N of M bytes` to the
   instance log as it grows. Apply it on top of the shipped patches, build, and play the games
   for a while. On the scratch instance (Settings, launcher, SystemUI only) rendering was intact
   with it, and the heap was not created at all in one run against 2 to 6 heaps in others: only
   some draws (triangle fans, primitive restart, 8-bit indices) create it.
   The 10.1 MB (x16) and 20.2 MB (x9) blocks are not KosmicKrisp's own: every `kk_alloc_bo`
   site in the driver is per pool, per query or per allocation the application asks for
   (`kk_device_memory.c`). Their sizes match one and two 1080x2400 RGBA frames (10.4 MB each), so
   they are most likely the host side of Android's window buffers. That is 344 MB on the host
   against 141 MB of guest dma-bufs in total; whether each guest buffer is held twice
   (ColorBuffer plus a staging copy) is the next thing to check, with `dmabuf_dump` per process
   against gfxstream's ColorBuffer count.
   Counted on the scratch instance with Settings in front (`dmabuf_dump`, unique inodes): Android
   held 8 full-screen buffers (10128 kB each, 79 MB) of 32 GPU buffers (90 MB). The host held 8
   blocks of 10.1 MB (one per guest buffer, as expected) and 7 more of 20.2 MB (141 MB) that no
   guest buffer accounts for: twice a frame each, so per-buffer copies or intermediates on the
   host side (compositor targets, a format conversion, a Metal staging image). Finding which
   gfxstream or KosmicKrisp path creates them is the next step; at 7 x 20 MB it is the second
   largest host cost after the geometry heaps.
   Not depth-stencil buffers (checked): a log of every KosmicKrisp image over 9 MB on the
   scratch instance showed only color images, `R8G8B8A8_UNORM` with usage `0x97`, at 1080x2400
   and at gfxstream's padded 1088x2432, 1088x2368 and 1088x2240; no depth-stencil image came
   near that size. Nor two frames per allocation (checked): every `kk_AllocateMemory` over
   9 MB was one frame, 10,584,064 bytes (88 of them since boot, none dedicated), and the 20.2 MB
   regions are `vmmap` showing two adjacent one-frame heaps as one. So the host keeps 22 live
   full-screen frames (8 + 7 x 2, about 222 MB) for Android's 8 shared buffers. Attributed with a
   call stack on each frame-size `kk_AllocateMemory` (the shipped gfxstream keeps local symbols):
   26 are gfxstream ColorBuffers (`createVkColorBuffer`, Android's gralloc buffers), 20 are the
   guest's own `vkAllocateMemory` (images apps and ANGLE make for themselves; they live only on
   the host, so `dmabuf_dump` never shows them), and the rest are imports that wrap a
   ColorBuffer's memory rather than allocate (`AndroidNativeBufferInfo::create`: an instrumented
   gfxstream showed all 47 window images on the sharing path, tiling and memory type matching).
   No host-side duplicate was found: the extra frames are what Android apps ask for. Cutting
   them means changing what ANGLE allocates in the guest (offscreen targets per window), which
   the next pass should look at with ANGLE's feature overrides on the scratch instance.

## Fixed, thirteenth pass: the black world and the 100 ms stalls (2026-12-04)

21. **The async-pipelines patch left whole scenes out for good** (`gfxstream`,
    `packaging/gfxstream/zz-async-pipelines.patch`).
    Arknights: Endfield drew its 3D world black while its HUD drew fine, and the black wallpaper
    and launcher of the twelfth pass have the same cause - not an early context, the first draws.
    The patch's stand-in pipelines made the host decoder leave out the draws of a command buffer
    that binds a still-building pipeline. A game that records its command buffers once and replays
    them (Unity, Unreal) replays those left-out draws as missing forever, and a worker build that
    failed left the stand-in bound with nothing ever to build into. Binding a pipeline now waits
    for its build instead: the build started when the pipeline was made, and the commands recorded
    before the bind gave it a head start, so the wait left is milliseconds, and no draw is ever
    left out. A worker build that fails is retried once, in place, by the thread that binds the
    pipeline; a pipeline's build info and everything it reads are kept alive until the pipeline
    itself is destroyed, so the retry has what it needs; only a pipeline that fails twice has its
    draws left out, with the reason logged. Endfield's world, the wallpaper, the launcher and the
    app drawer all draw from the first frame after the fix (screenshots before and after: 5% of
    pixels lit, 91% lit).

22. **The 100 ms seqno give-up fired continuously in the same games** (same patch).
    The instance log of the black-world session carried `seqno ... waited 100 ms; went on without
    it` dozens of times a minute during Endfield - each one a decoder stall of a tenth of a
    second, the game's frames behind by that much. The give-up spins waiting for a command whose
    turn came first while the ring that already holds it waits unread behind the spin, and the
    guest thread that holds the missing turn is itself waiting on the host for an answer the
    spinning decoder cannot give. With binds waiting on a condition variable instead of skipping
    and spinning, the decoder keeps up: 100+ give-ups in five minutes before, one in seven
    minutes after, the same scene.

23. **A checkout drifted from its patch set.**
    The optimal-tiling-only ASTC rule (Metal has no linear tiling for compressed formats, so
    requiring it decompresses every texture of every game) lived in the local checkout but in no
    `packaging/gfxstream` patch, so CI's shipped renderer was not the one that had been tested.
    It is folded into `astc-optimal-tiling.patch` and `zz-async-pipelines.patch` regenerated;
    every patch is verified to apply, in order, to a fresh checkout of the pinned revision.

24. **Things drawn once stayed missing** (`KK_ASYNC_PIPELINES`,
    `packaging/mesa/kosmickrisp-zz-async-pipeline-builds.patch`). The first `screencap` of a boot
    was sometimes empty or partial. With a fresh shader cache and a log in the driver, every such
    capture coincided with four full-screen draws of one pipeline left out, whose build ended
    0.2 ms after the first of them. A draw now waits for its build before it is left out; the
    draws of a device share 12 ms in every 100 ms (up to 18 ms measured, the timed wait
    oversleeping), so that is all the frames are held however many pipelines are new. Builds here took 0.2 to 11 ms mostly, with outliers to
    640 ms (cold Metal compiler): a one-time draw behind such a build is still lost, and on a
    first run, with Metal's cache empty, most waits run out. First captures of fresh-cache boots:
    9 of 19 bad before, 0 of 21 after; alternated runs alone, 4 of 21 and 0. The waits of a
    two-minute boot added up to under 30 ms with Metal's cache warm, 350 to 420 ms with it empty.

## Fixed

1. **A hidden window drew every frame anyway** (`crates/vmm/src/window.rs`).
   A minimized or fully covered window kept the whole pipeline running: the display clock drove
   the pacer, and every paced frame went through egui layout and a wgpu submit into a surface
   nobody saw, up to 144 times a second. That is the machine's GPU and the window thread's CPU,
   burned behind another window. `WindowEvent::Occluded` (macOS reports minimize and cover this
   way) now sets a flag; `draw()` returns early while it is set, keeping the newest frame
   waiting, and coming back to the front redraws it. The guest keeps rendering and the meters
   keep counting; only the drawing stops. Needs a manual check: minimize the window and watch
   the toolbar's GPU meter fall.

2. **A failed read-back threw away the frame buffer kept for reuse**
   (`crates/devices/src/virtio/gpu3d.rs`, `Gpu3d::read`).
   The `spare` buffer is taken for each read and only handed back through `recycle` on success;
   a renderer that fails `transfer_read` made the next frame allocate a new one, every frame,
   for as long as it kept failing. The buffer now goes back to `spare` on failure too.

## Fixed, second pass (2026-12-03, later)

3. **The 3D path had no total-byte cap on resources** (M1; `gpu3d.rs`).
   Per-resource limits still let a guest keep thousands of large ones, and every renderer
   allocation is host memory outside the guest's. `live` now charges each resource — buffers and
   blobs exactly, textures at four bytes a texel times the sample count, an estimate — and
   `MAX_LIVE_BYTES` (8 GiB) refuses past the total with `OUT_OF_MEMORY`, exactly as the 2D path
   does. Releasing is exact: `UNREF` returns the charge, and re-making a live id frees its old
   charge before the new one is checked. Covered by a new test (`resources_past_the_renderer_total_
   are_refused_until_one_is_let_go`); the estimate's looseness against real renderer sizes is a
   documented shortcut.

4. **A format switch leaked the CPU-converted texture out of egui** (L1; `picture.rs`).
   egui 0.37 keeps a loaded texture until its manager frees it; dropping the `TextureHandle`
   when a GPU-readable layout arrived leaked one slot, and its GPU texture, per switch. The
   paths that drop it now free the id through `ctx.tex_manager()` first.

5. **Each received network frame assembled a fresh `Vec`** (L2; `net.rs`, `send_to_guest`).
   The header and frame are now written part by part straight into the descriptor chain, so a
   frame costs the allocator nothing at high packet rates; delivery accounting is unchanged.

## Fixed, third pass: the guest Vulkan layer (2026-12-03, later)

`guest/vulkan-layer/proteus_layer.c`, new since the first pass and uncommitted, audited whole:

6. **An instance the layer could not register leaked for the process's life.**
   `CreateInstance` kept an instance it had no table slot (or no memory for the entry) and
   returned success; `DestroyInstance` then found nothing and never called the driver's, so the
   driver's per-instance memory stayed, and `CreateDevice` on that instance failed outright.
   Registration failure now undoes the create and answers `OUT_OF_HOST_MEMORY`, as `CreateDevice`
   already did for its own table.

7. **A failed `calloc` in `CreateDevice` leaked the driver's device.** The device existed by then;
   it is now destroyed before the error returns.

8. **Queue-key overflow crashed the hooks.** If the loader gives queues their own dispatch keys
   and a device had more than 16 of them, the key was dropped and every call through that queue
   dereferenced a null `Device`. The table is 64 now, and every hook answers
   `VK_ERROR_DEVICE_LOST` (or returns, for the void ones) instead of crashing.

9. **`vkWaitForFences` now answers a wait for all-already-signaled fences without a host trip**,
   the same shortcut `GetFenceStatus` takes; a fence stays signaled until the layer sees it
   reset, imported, exported, or used again.

Audited clean there: the fence table is a fixed 1024-slot open-addressed array with tombstones —
bounded, degrades to pass-through when full, no allocation per fence; deleted handles cannot
alias through tombstones; the spin lock covers only loads and stores; per-device memory is one
`calloc` freed on `DestroyDevice`; the loader handshake advances the link chain as Android's
loader expects.

## Fixed, fourth pass: renderer bridge (2026-12-03, later)

10. **A blob the renderer mapped to nothing stayed mapped in it**
    (`crates/gfx/src/gfxstream.rs`, `map_blob`).
    The `map_info` failure path already unwound the renderer's mapping before returning an
    error; the null-pointer path, added beside it, did not. The device saw a failure, kept the
    blob unmapped on its side, and the renderer held its side until teardown. Now both paths
    unmap first.

Also second-passed with no findings: the HVF backend (exit handling, WFI, sysreg warn-once,
kick, drop order), `sni.rs` (panic-free under byte-flip fuzzing already in its tests), and
`dns.rs` (bounded parsing, every slice checked, response capped at 512 bytes).

Fourth-pass coverage, no findings: `kvm.rs` (slot bookkeeping pairs map/unmap, the kick target
is set and cleared under one lock so no late kick touches a freed run area), `whp.rs` (partition
handle is RAII from creation, exit and register buffers carry the 16-byte alignment the
hypervisor's SSE moves need, the IOAPIC refuses out-of-range pins and read-only bits, and the
emulator callbacks bound every access size), `policy.rs` (normalised entries, bounded
walk-up match, list parsing never trusts a line), the net `frames.rs` (the UDP payload slice is
shown inside the frame by the checked parsers, fragments dropped with a documented shortcut)
and `dhcp.rs` (smoltcp-checked, garbage answered with nothing).

## Fixed, fifth pass: vsock delivery (2026-12-03, later)

11. **A receive buffer the device could not write silently dropped a packet**
    (`crates/devices/src/virtio/vsock.rs`, `give`).
    The packet was taken off the queue before the write; when the chain had no writable
    descriptor, or the write failed halfway, the buffer came back empty and the packet — or its
    split-off first chunk — was gone, losing stream bytes. Delivery is now all-or-restore: the
    split happens only after both writes land, and every failure path puts the packet back at
    the front whole. Covered by a new test (`a_buffer_the_device_cannot_write_keeps_the_packet_whole`).

Fifth-pass coverage, no findings: `balloon.rs` (reports only discard whole host pages inside one
region, the worker ends on Stop or a dropped channel), `console.rs` (64 KiB per port with oldest
bytes dropped, control answers capped, an unwritable control buffer leaves its message waiting),
`snd.rs` (request and period reads bounded by `take`, so per-queue memory is capped by queue
depth), and the `input.rs`/`blk.rs` paths pass 1 capped are unchanged.

Sixth-pass coverage, no findings: `disk/sparse.rs` (chunk loop bounded by the file's own size —
a header claiming billions of chunks fails after reading a few, with a test for it; per-chunk
host memory is inherent to mapping and linear in real chunks), `disk/gpt.rs` (generation side
only: 128 entries, 36-unit names, CRCs over fixed buffers), `arch/android/` (LZ4 and cpio are
write-side; `bootimg.rs` parses only fixed headers, every section range checked against the file
length with checked arithmetic, page size power-of-two enforced), `aarch64.rs` (ESR decode: SAS
widths 1..8 with sign extension that never shifts by 64, affinity inverse rejects what no vCPU
could have), and `mmio.rs` (register pairs assembled without torn state, feature negotiation
frozen at FEATURES_OK, an invalid queue layout refuses activation into NEEDS_RESET, and no
device indexes its queue vector by an unchecked guest number).

Seventh pass, `nat.rs` read whole, no findings: every table has its cap and its expiry
(flows, opening, UDP peers, per-name waiters, queued frames, lookups), the resolver threads
leave when the worker's sender drops — including when `Worker::new` fails after spawning them,
because the sender drops then too — frame buffers move through a spare pool bounded by the queue
cap, a partial host write consumes exactly the bytes it wrote from the stack buffer (no loss,
no duplication), every deadline a flow can hold is also fed to `sleep_for` so the loop never
spins on it nor sleeps past it, and a failed connect, a reset mid-stream, and an idle peer each
end in an abort that the reaper turns into a removed table entry.

## Fixed, eighth pass: machine lifecycle (2026-12-03, later)

12. **A boot that failed after the console pump started leaked its input-pump thread**
    (`crates/vmm/src/machine.rs`). The pump runs until `input_stop` is set, which only happened
    after `machine.run` returned; every error path between starting the pump and running the
    machine — bad kernel, FDT or ramdisk, an attach failure — returned with the pump still
    waiting on the input, holding the serial and its thread. The launcher retries a failing
    config, so each attempt leaked one. The flag is now set by a drop guard covering every path
    out of `run_in`.

Eighth-pass coverage, no other findings: `machine.rs` read whole (the kick-repeat loop cannot
spin past `STOP_KICK_INTERVAL` per round and exits when the thread count does; the `Ended` guard
counts panicked vCPU threads out; PSCI slots are taken exactly once so a second `CPU_ON` sees
`ALREADY_ON`; guest memory is declared before the VM so the drop order unmaps nothing early),
and `ctl.rs` (macro recording capped by `MACRO_MAX_BYTES`, screenrecord by `SCREENRECORD_MAX`,
the accept loop survives descriptor errors with a retry pause, `Drop` wakes the loop with a
probe connection; see L6 for what it trusts).

## Fixed, ninth pass: alias bookkeeping (2026-12-03, later)

13. **A half-built RAM alias leaked its earlier regions** (`crates/vmm/src/host_ram.rs`).
    `HostRam::new` maps one alias per guest RAM range; when a later range failed to alias it
    returned `None`, and the aliases already made — with no `HostRam` ever constructed to own
    them — stayed mapped for the process's life. They are dealt back on the giving-up path now.

Ninth-pass coverage, no other findings: `session.rs` (the follower threads end when their
senders drop, the gamepad watcher ends when its controller sender drops unused or when gilrs
stops, and the dump and motion threads end by the `Weak` upgrade pass 1 recorded — so a
`Session` that fails to finish building leaks nothing), and `host_ram.rs` otherwise (release
and refresh serialise on one lock, the refresh stops for good the moment the alias can no
longer be kept in step, and the refresh thread leaves when the last `Arc` drops).

## Fixed, tenth pass: GPU wake and format bookkeeping (2026-12-03, later)

14. **Kicks arriving while the GPU worker was busy each cost their own drain round**
    (`crates/devices/src/virtio/gpu.rs`, `serve`; was M2).
    Every guest `QUEUE_NOTIFY` sends a `Wake::Queue`, and during a command storm hundreds
    pile up while one drain runs; each was then answered by a full disable/pop/enable round
    over empty queues. `serve` now takes the wakes that piled up (`coalesce`) as part of the
    round under way: extra kicks cost nothing, their fences are answered after the drain,
    and a `Stop` found among them ends the loop once the round is done. Covered by a new
    test (`wakes_piled_up_while_the_worker_was_busy_join_its_round`).

15. **Every 3D resource kept a format entry despite the map being for 2D ones** (was L4;
    `crates/devices/src/virtio/gpu3d.rs`).
    `create_3d` recorded format and size for every resource, so a Vulkan game filled the
    map with textures and buffers `SET_SCANOUT` will never read — up to `MAX_LIVE_RESOURCES`
    entries instead of the handful of display buffers. The record now happens in the
    `CREATE_2D` path, where the comment always said it belonged.

## Fixed, eleventh pass: the standing observations (2026-12-03, later)

16. **A control client could grow its command line without bound** (was L6; `crates/vmm/src/ctl.rs`,
    `serve`). The protocol is one short line per command, but `reader.lines()` buffered whatever a
    connected local process streamed without newlines. Each line is capped at 64 KiB
    (`MAX_LINE_BYTES`): an over-long line is refused and skipped whole without being held, and the
    next line is answered as usual (`a_command_line_past_the_cap_is_refused_and_the_next_line_still_answers`).
    One thread per connection stays: the socket is user-owned, and the cap removes the only
    unbounded per-connection cost.

17. **A name no resolver answers releases its waiters** (was L3; `crates/net/src/nat.rs`).
    `waiting` entries went away only when a lookup answered; a resolver thread that died left the
    name's entry, and its waiters, on the map for the process's life. Each entry now carries a
    deadline — ten seconds from the newest query joined — and `turn` answers the expired ones
    `SERVFAIL` and drops them: querying keeps the wait alive, silence ends it. `sleep_for` feeds
    the deadline so the loop wakes for it (`a_name_no_resolver_answers_releases_its_waiters`).
    Since 0.6.0 each name is looked up on a thread of its own (at most 256), the name stays
    listed until its lookup ends, and only its askers are failed at the deadline
    (`a_hung_name_fails_its_askers_in_time_and_a_retry_starts_no_second_lookup`).
18. **The audio stream ends with the machine** (was L5; `crates/vmm/src/audio.rs`). The cpal
    stream's owning thread parked until its output failed, so a stopped machine left silence
    playing on the host until the process exited. The last `Speaker` now sets the failure flag and
    unparks the owner through a small `Owned` guard's `Drop`, and the stream goes with the thread.
    Needs a manual check: stop an instance mid-sound and hear the host output fall silent.

Also closed from the not-verified list:

- **The failed-read `spare` recycle got its test** (`crates/devices/src/virtio/gpu3d.rs`): the
  fake renderer can answer `transfer_read` with an error (`setup_with`), and
  `a_failed_read_back_keeps_the_buffer_for_the_next_frame` watches the spare keep its buffer
  across two failed reads.
- **The guest Vulkan layer now links and runs on the guest.** `build.sh` ran against the running
  instance's own `/system/lib64/libc.so` and `libdl.so` (pulled through `ctl shell`, sha-checked),
  and the `.so` links with `--no-undefined`. Pushed to `/data/local/debug/vulkan` with
  `debug.vulkan.layers` set, Wuthering Waves' processes log `Loaded layer
  VK_LAYER_PROTEUS_fewer_round_trips` and ANGLE comes up on it (Vulkan 1.4.363, Virtio-GPU
  GFXStream); the game reached its activity focused and rendering. One trap worth knowing: the
  loader finds the file in `/data/local/debug/vulkan`, but an app may not execute a
  `shell_data_file` — the `.so` must be `chcon`'d to `apk_data_file`, the label app-loaded
  libraries carry.

## Fixed, twelfth pass: the picture's other format switch and a Metal edge (2026-12-03, later)

19. **A switch from a GPU-readable layout to a converted one left the GPU texture registered**
    (was the mirror of 4; `crates/vmm/src/picture.rs`, `update`).
    The second pass freed the CPU-converted texture when a GPU-readable one arrived; the other
    direction was missed. A frame whose layout the GPU cannot read (XRGB, XBGR) replaced the
    picture's texture id with the converted handle's while the old id's registration — its wgpu
    texture and view, held by egui-wgpu until freed — stayed for the window's life; each switch
    back registered yet another. The native texture's id is now freed through the renderer, the
    same way `release` does, at the moment the picture stops being native.
    Needs a live session to measure (see "Not verified").

20. **A zero row-alignment from Metal would have aborted the process** (`crates/vmm/src/shared.rs`,
    `SharedPool::acquire`). The shared-slot check divides the row length by
    `minimumLinearTextureAlignmentForPixelFormat`'s answer; the API's wording permits 0, and
    `row % 0` panics under `panic = "abort"`. An alignment of 0 now takes the no-shared path,
    which uploads through the `Vec` as on any non-Metal host.

Twelfth-pass coverage, no other findings: `hv/hvf` (the `VM_LIVE` guard releases on every failure
path, MMIO decoding including XZR and sign extension, the WFX advance, kicking a vCPU that is
already gone), `dns.rs` and `sni.rs` (every length bounded, mutation-fuzz tests), `frames.rs`
(stored-deflate PNG, adler32, the python3 compatibility check), `pacing.rs` (queued frames capped,
stale refresh announcements answered harmlessly), `painter.rs` (the surface follows the window
before every frame, screenshots drained once), `usage.rs`, `machine.rs` (the CPU_ON starter is
emptied by stop, kick loops until every vCPU thread ends, App Nap held off for the run),
`mmio.rs` and `VirtioInterrupt` (an activation that fails rebuilds the queues on reset, each
device's interrupt status is its own line), `snd.rs` (Stop keeping prepared streams' buffers is
the driver's expectation, tested), `audio.rs` (the last speaker unparks the stream's owner),
`gfxstream.rs` (a failed `map_info` or a null pointer unmaps the blob before the failure
returns), and the arch crate's unwraps (all in tests).

## Observations, ranked

- **M3 — control `window-*` commands stall while the app is hidden** (`window.rs`,
  `ask_window`). A hidden Proteus answers `window-screenshot` / `window-click` after the full
  30 s `WINDOW_REQUEST_TIMEOUT` ("the window did not answer"), yet answers in 0.1 s the
  moment the app is fronted again — winit 0.30.13 on macOS does not deliver proxy events
  to a hidden app's run loop; they queue until it is next active. Mitigated in `ctl`: the
  window's `Occluded` flag is mirrored to `Controller::occluded` and `ask_window` refuses
  window commands outright ("bring it forward and try again") instead of waiting out the
  timeout. The root cause is left alone: it belongs in how winit wakes a hidden app's loop,
  and the queued events drain harmlessly when the app is next active.
## Fixed, twelfth pass: the local gfxstream build draws black (2026-12-03)

1. **M4 — a locally rebuilt `libgfxstream_backend` composited black layers** (`gfxstream`,
   `scripts/build-gfxstream.sh`). Swapping the CI-built `gfxstream-out` library (which ships
   and renders correctly) for one built on this machine by the same script — same pinned
   revision, same patches — turned the launcher and wallpaper black in host composition
   while SystemUI and apps' own windows still drew. A/B across six clean instance restarts:
   the local `-O3` build black twice, the CI build and a `-O1` build correct, minutes apart,
   same userdata. Cause: Apple clang 21.0.0 miscompiles the compositor's type-punning hot
   path at `-O3` under strict aliasing; `-O3 -fno-strict-aliasing` renders correctly (tested).
   The script now passes that flag on non-Windows builds, which also refreshes the CI-cached
   library. Windows already builds with clang-cl's own flags and is untouched.
   Addendum, same night: the flag did not end the black home screen. Across seven clean
   restarts, four boots (two CI, one `-O3`, one `-O3` with the flag) came up with the
   wallpaper and launcher composited black while SystemUI's bars drew; Settings and games,
   started later, always rendered. `am force-stop com.android.systemui` brings the wallpaper
   back; a fresh app process always renders, so the layers that draw first at boot are the
   ones that lose. Suspect: GPU contexts created while the host renderer is still coming up
   take a path that never produces pixels; the next session should trace what an early
   context sees differently from a post-boot one. Resolved the next day by the thirteenth
   pass, 21: the early layers' draws were left out by the async-pipelines patch, not lost
   to an early context.

## Audited clean (no action)

- **RAM accounting.** `host_ram.rs`'s alias mapping removes Hypervisor.framework's double charge
  of guest pages, and stays correct across balloon releases (refresh stops when the alias can no
  longer be kept in step). Balloon free-page reporting is wired to it; `setup.rs` tunes kernel
  page reporting and zram (zstd). Idle figures in `docs/measurements.md`.
- **2D GPU display.** Resources capped by number and by 1 GiB together; `UNREF` frees and turns
  the scanout off; the crop buffer and the frame buffers are reused (`frames.rs`: spare plus a
  one-frame-delayed hand-back; `shared.rs`: a four-slot ring, replaced only when free).
- **Fences.** `PendingFences` is bounded by control-queue depth (256); answers orphaned by
  `CTX_DESTROY` go back with the next release.
- **Frame pipeline.** Pacer queue capped at three frames (oldest skipped, delay cannot build);
  `FrameGaps` capped at 1000 stamps; frame dump writes once a second and only when a new frame
  came; shared textures are dropped when the panel size changes.
- **NAT.** Caps on TCP flows, UDP peers, queued frames, per-name waiters, and resolver threads;
  UDP peers expire; dead TCP flows reset on timeouts; smoltcp sockets are removed every poll
  through the graveyard; resolver threads end when the worker drops its sender; the worker is
  joined on `Drop`.
- **Devices.** Console 64 KiB per port, vsock 4 MiB pending per connection with a connection
  cap, input 4096 pending events (releases never dropped), modem lines capped, disk flush
  deduplicates syncs and uses the barrier variant measured in `disk/mod.rs`.
- **Disks and installs.** The GPT disk references files instead of copying them; an inflated ZIP
  entry is capped at 1 GiB and held one at a time (documented shortcut).
- **Threads.** Per-boot threads end by `Weak` upgrade or stop flags (`host_ram`, `frames`,
  `sensors`, serial input); the launcher reaps instance children every refresh; rebooting goes
  through a fresh machine with the old VM destroyed (the `VM_LIVE` race is polled for).
- **panic = "abort" exposure.** No `unwrap` on guest-controlled data in the devices crates; the
  few `expect`s are infallible splits and slices. Poisoned mutexes are taken through
  `PoisonError::into_inner` where the data stays whole.

## Not verified

- The occlusion guard's effect in a real session (needs the GUI: minimize, watch the GPU meter).
- gfxstream's own internal limits (M1 assumes none beyond what `rutabaga_gfx` reports).
- The converted-texture free (4) is unit-untestable without a live egui session; verified by
  compile and by reading egui 0.37's `TextureManager::free`, which queues the removal delta.
  The native-texture free (19), its mirror, the same.
- The M1 charge (3) estimates textures at four bytes a texel times the sample count: mipmap
  chains (a third more) and the renderer's own overhead are not counted, so the cap guards the
  order of magnitude rather than accounting bytes.
- The layer (6-9) now links against the guest's own libraries and loads inside the game (see the
  eleventh pass), but its saved round-trips were not measured against the without-layer rate.
