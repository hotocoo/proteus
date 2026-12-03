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

## Observations, ranked

- **M3 — control `window-*` commands stall while the app is hidden** (`window.rs`,
  `ask_window`). A hidden Proteus answers `window-screenshot` / `window-click` after the full
  30 s `WINDOW_REQUEST_TIMEOUT` ("the window did not answer"), yet answers in 0.1 s the
  moment the app is fronted again — winit 0.30.13 on macOS does not deliver proxy events
  to a hidden app's run loop; they queue until it is next active. Scripts (macros, remote
  control) must front the app first; the guest and device paths are unaffected. Left alone:
  the fix belongs in how winit wakes the loop, and the queue drains harmlessly on return.
- **L3 — DNS waiters survive a dead resolver** (`net/src/nat.rs`). `waiting` entries go away
  when a lookup answers; if a resolver thread dies before answering (its waker failed), the
  name's entry stays. Bounded per name by `max_waiting_per_name`; only pathological cases grow
  the map across many names.
- **L5 — the audio stream outlives the machine, not the process** (`vmm/src/audio.rs`). After
  a stop, the cpal stream keeps playing silence until the process exits. Negligible.
- **L6 — the control socket trusts its client** (`vmm/src/ctl.rs`). One thread per connection
  and `read_lines` without a line cap: a local process that connects and streams without
  newlines grows one `String` until it disconnects. The socket is user-owned and the protocol
  is one short line per command; cap the line if an untrusted local process ever matters.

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
- The converted-texture free (4) is unit-untestable without a live egui session; verified by
  compile and by reading egui 0.37's `TextureManager::free`, which queues the removal delta.
- The M1 charge (3) estimates textures at four bytes a texel times the sample count: mipmap
  chains (a third more) and the renderer's own overhead are not counted, so the cap guards the
  order of magnitude rather than accounting bytes.
- The layer (6-9) compiles clean for `aarch64-linux-android29` with `-Wall -Wextra -Werror`, but
  was not linked (needs the guest's own `libc.so`/`libdl.so`) or run on a guest in this session.
