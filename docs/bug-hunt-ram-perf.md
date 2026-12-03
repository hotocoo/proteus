# Deep bug hunt: host RAM and performance (2026-12-03)

Full audit of the emulator's memory and hot paths: GPU device and 3D bridge, the frame pipeline,
the VMM core and HVF backend, the NAT, every virtio device, and the window/GUI. What was found,
what was fixed, and what is left as observations, below. Verified with `cargo test --workspace`
and `cargo clippy` after the fixes.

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

## Observations, ranked

- **M1 — the 3D path has no total-byte cap on resources.** The 2D display holds all resources
  together under 1 GiB (`gpu.rs`, `MAX_RESOURCE_BYTES`), but the 3D path caps only each
  resource (`gpu3d.rs`: `MAX_BLOB_BYTES` 4 GiB per blob, `MAX_TEXELS` 1 Gi texels, about 4 GiB,
  per texture) and their number (`MAX_LIVE_RESOURCES` 65536). A buggy or hostile guest can push
  the host's real memory far past the guest's: the renderer's allocations are host memory.
  Suggested shape: an aggregate byte counter next to `live`, refused with `OUT_OF_MEMORY`,
  released on `UNREF` and blob teardown.
- **M2 — kick backlog costs empty drain rounds** (`gpu.rs`, `serve`). Every guest
  `QUEUE_NOTIFY` sends a `Wake::Queue`; while one drain runs, hundreds can pile up, and each
  is answered by a full disable/pop/enable round over empty queues. Rounds are cheap and no
  memory grows, but coalescing pending `Wake::Queue` messages in `serve` would cut the worker's
  wakeups under a command storm. Left alone: the comment above `drain_control` already trades
  kicks for batched processing, and the win is small.
- **L1 — the CPU-converted texture is not freed from egui** (`picture.rs`).
  egui 0.37 frees a texture only through `Context::free_texture`; `Picture::update` drops the
  `converted` handle when a layout the GPU can read comes along. One texture slot (and its GPU
  texture) leaks per format switch — rare, bounded, gone at process exit.
- **L2 — one `Vec` per received network frame** (`devices/src/virtio/net.rs`,
  `send_to_guest`). Header plus frame are assembled in a fresh buffer each time; a reused
  member buffer would spare the allocator at high packet rates. Minor.
- **L3 — DNS waiters survive a dead resolver** (`net/src/nat.rs`). `waiting` entries go away
  when a lookup answers; if a resolver thread dies before answering (its waker failed), the
  name's entry stays. Bounded per name by `max_waiting_per_name`; only pathological cases grow
  the map across many names.
- **L4 — `Gpu3d::formats` tracks every resource, not only 2D ones** (`gpu3d.rs`), despite its
  comment. Bounded by `MAX_LIVE_RESOURCES`; a few MB worst case.
- **L5 — the audio stream outlives the machine, not the process** (`vmm/src/audio.rs`). After
  a stop, the cpal stream keeps playing silence until the process exits. Negligible.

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
- The `gpu3d` fix has no new unit test: the fake renderer would need a failure flag plumbed
  through `setup()`; the change is a match arm that cannot alter the success path.
