//! Builds the board (ARM64 on macOS, x86_64 on Linux) on the host hypervisor and runs it until the
//! guest powers off or resets.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
#[cfg(target_arch = "aarch64")]
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_arch = "aarch64")]
use arch::aarch64::psci::{self, Call};
#[cfg(target_arch = "aarch64")]
use arch::aarch64::{boot, fdt, layout};
use arch::ramdisk::RamdiskPart;
#[cfg(target_arch = "x86_64")]
use arch::x86_64::{boot, layout, mptable};
use devices::bus::MmioBus;
#[cfg(target_arch = "aarch64")]
use devices::rtc::Rtc;
use devices::serial::Serial;
use devices::virtio::VirtioDevice;
use devices::virtio::blk::{Block, DiskImage};
use devices::virtio::console::{Console as VirtioConsole, PortSink};
use devices::virtio::gpu::{DisplayMode, FrameSink, Gpu};
use devices::virtio::input::{Input, InputHandle};
use devices::virtio::mmio::MmioTransport;
use devices::virtio::net::{MAC_LEN, Net};
use devices::virtio::snd::{AudioSink, Silence, Sound};
use devices::{InterruptLine, MmioDevice};
use hv::{
    Exit, Gpa, Host, HypervisorBackend, IoHandler, Irqchip, IrqchipConfig, Kick, Prot, Regs, Vcpu,
    Vm, VmConfig,
};
use net::config::{ADB_PORT, AdbForward, NetConfig};
use net::policy::{DomainSet, Sinkhole};
use net::{Network, Resolver};
use vm_memory::{GuestAddress, GuestMemoryBackend, GuestMemoryMmap};

#[cfg(target_arch = "x86_64")]
use crate::config::HALT_CHECK_INTERVAL;
#[cfg(target_arch = "aarch64")]
use crate::config::RNG_SEED_LEN;
use crate::config::{
    BOOTCONFIG_ARG, Config, NetOptions, SERIAL_CONSOLE_ARG, SERIAL_INPUT_POLL, SERIAL_INPUT_RETRY,
    SPARE_NIC_MACS, STOP_KICK_INTERVAL, VM_FREE_POLL, VM_FREE_WAIT,
};
use crate::console::{Console, ConsoleInput, MarkerWatch};
use crate::input::{self, Touch};
use crate::pause::PAUSE;
use crate::session::{PowerSwitch, Session};
use crate::shared::lock;
use crate::{VmmError, android, copy, location, sensors};

// The terminals the VMM answers on have to be ones the console device has.
const _: () = assert!(sensors::CONTROL_PORT < android::CONSOLE_PORTS);
const _: () = assert!(sensors::DATA_PORT < android::CONSOLE_PORTS);
const _: () = assert!(location::PORT < android::CONSOLE_PORTS);

type HostVm = <Host as HypervisorBackend>::Vm;
type HostVcpu = <HostVm as Vm>::Vcpu;
type HostKick = <HostVcpu as Vcpu>::Kick;
type HostIrqchip = <HostVm as Vm>::Irqchip;

/// Why the guest stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    PowerOff,
    Reset,
}

#[derive(Debug)]
pub struct Outcome {
    pub stop: Stop,
    /// Time from `started` to the boot marker's first appearance on the console, if it appeared.
    pub boot_marker_after: Option<Duration>,
}

/// One SPI of the interrupt controller, as a device sees it.
struct SpiLine {
    chip: Arc<HostIrqchip>,
    spi: u32,
}

impl InterruptLine for SpiLine {
    #[cfg(target_arch = "aarch64")]
    fn set(&self, level: bool) {
        if let Err(err) = self.chip.set_irq(self.spi, level) {
            log::error!("{}", copy::irq_failed(self.spi, &err));
        }
    }

    /// The board's IOAPIC pins are edge-triggered, as ISA interrupts are, so a raised line is a
    /// pulse: high, then low again so that the next raise is an edge too. Lowering does nothing.
    #[cfg(target_arch = "x86_64")]
    fn set(&self, level: bool) {
        if !level {
            return;
        }
        let pulsed = self
            .chip
            .set_irq(self.spi, true)
            .and_then(|()| self.chip.set_irq(self.spi, false));
        if let Err(err) = pulsed {
            log::error!("{}", copy::irq_failed(self.spi, &err));
        }
    }
}

/// The aarch64 UART's line: the device tree declares it edge-triggered, but the device only ever raises
/// it, so each raise is a pulse (high, then low) for the next one to be an edge too. Virtio and the RTC
/// stay level-triggered on a plain `SpiLine`.
#[cfg(target_arch = "aarch64")]
struct EdgeLine(SpiLine);

#[cfg(target_arch = "aarch64")]
impl InterruptLine for EdgeLine {
    fn set(&self, level: bool) {
        if level {
            self.0.set(true);
            self.0.set(false);
        }
    }
}

/// What the vCPUs reach: the MMIO bus, and on x86_64 the I/O ports.
struct BusIo<'a>(&'a Machine);

impl IoHandler for BusIo<'_> {
    fn mmio_read(&self, gpa: Gpa, data: &mut [u8]) {
        self.0.bus.read(gpa, data);
    }

    fn mmio_write(&self, gpa: Gpa, data: &[u8]) {
        self.0.bus.write(gpa, data);
    }

    #[cfg(target_arch = "x86_64")]
    fn pio_read(&self, port: u16, data: &mut [u8]) {
        match self.0.port_device(port) {
            Some((device, offset)) => device.read(offset, data),
            // Nothing there: the bus floats high, as on a PC.
            None => data.fill(u8::MAX),
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn pio_write(&self, port: u16, data: &[u8]) {
        if let Some((device, offset)) = self.0.port_device(port) {
            device.write(offset, data);
        } else if port == layout::I8042_COMMAND_PORT && data == [layout::I8042_RESET] {
            self.0.request_stop(Ok(Stop::Reset));
        }
    }
}

/// Where a secondary CPU starts, from the PSCI `CPU_ON` that woke it.
#[cfg(target_arch = "aarch64")]
struct Start {
    entry: u64,
    context: u64,
}

enum Role {
    Primary(Box<Regs>),
    /// Waits for PSCI `CPU_ON`.
    #[cfg(target_arch = "aarch64")]
    Secondary(Receiver<Start>),
    /// Waits, inside the hypervisor, for the boot CPU's startup IPI.
    #[cfg(target_arch = "x86_64")]
    Secondary,
}

/// State the vCPU threads coordinate through.
struct Progress {
    /// vCPU threads that have finished creating their vCPU, successfully or not.
    created: u32,
    /// vCPU threads that have ended.
    ended: u32,
    /// The first stop request wins.
    stop: Option<Result<Stop, VmmError>>,
}

struct Machine {
    vm: Arc<HostVm>,
    bus: MmioBus,
    vcpus: u32,
    progress: Mutex<Progress>,
    progressed: Condvar,
    kickers: Arc<Mutex<Vec<HostKick>>>,
    /// Ticks of pauses before this machine: its vCPUs' counters never knew of them. Zero on ARM,
    /// where the offset is from the host's counter and is set to the whole.
    skipped_before: u64,
    /// Per CPU: the way to start it, until the first `CPU_ON` that names it takes it.
    #[cfg(target_arch = "aarch64")]
    starters: Vec<Mutex<Option<Sender<Start>>>>,
    #[cfg(target_arch = "aarch64")]
    online: Vec<AtomicBool>,
    /// Devices on I/O ports: first port, number of ports, device.
    #[cfg(target_arch = "x86_64")]
    ports: Vec<(u16, u16, Arc<dyn MmioDevice>)>,
    /// Per CPU: found halted for good since the last check.
    #[cfg(target_arch = "x86_64")]
    halted: Vec<AtomicBool>,
}

impl Machine {
    fn new(
        vm: Arc<HostVm>,
        bus: MmioBus,
        vcpus: u32,
        #[cfg(target_arch = "x86_64")] ports: Vec<(u16, u16, Arc<dyn MmioDevice>)>,
    ) -> Self {
        Self {
            vm,
            bus,
            vcpus,
            progress: Mutex::new(Progress {
                created: 0,
                ended: 0,
                stop: None,
            }),
            progressed: Condvar::new(),
            kickers: Arc::default(),
            skipped_before: if cfg!(target_arch = "x86_64") {
                PAUSE.skipped()
            } else {
                0
            },
            #[cfg(target_arch = "aarch64")]
            starters: (0..vcpus).map(|_| Mutex::new(None)).collect(),
            #[cfg(target_arch = "aarch64")]
            online: (0..vcpus).map(|_| AtomicBool::new(false)).collect(),
            #[cfg(target_arch = "x86_64")]
            ports,
            #[cfg(target_arch = "x86_64")]
            halted: (0..vcpus).map(|_| AtomicBool::new(false)).collect(),
        }
    }

    /// The device on an I/O port, and the port's offset into its range.
    #[cfg(target_arch = "x86_64")]
    fn port_device(&self, port: u16) -> Option<(&Arc<dyn MmioDevice>, u64)> {
        self.ports.iter().find_map(|(first, len, device)| {
            let offset = port.checked_sub(*first).filter(|offset| offset < len)?;
            Some((device, u64::from(offset)))
        })
    }

    fn stopping(&self) -> bool {
        lock(&self.progress).stop.is_some()
    }

    fn request_stop(&self, outcome: Result<Stop, VmmError>) {
        lock(&self.progress).stop.get_or_insert(outcome);
        // Parked vCPUs have to see the stop, and no later pause may park them again.
        PAUSE.machine(None);
        PAUSE.resume(hv::ticks);
        self.progressed.notify_all();
        // Secondaries that were never started are waiting on their channel; dropping the sender wakes them.
        #[cfg(target_arch = "aarch64")]
        for starter in &self.starters {
            lock(starter).take();
        }
        for kick in lock(&self.kickers).iter() {
            kick.kick();
        }
    }

    /// The framework fixes the VM's CPU topology once any vCPU runs, so none runs before all exist.
    /// Returns false if a stop was requested in the meantime.
    fn wait_until_all_created(&self) -> bool {
        let mut progress = lock(&self.progress);
        progress.created += 1;
        self.progressed.notify_all();
        let waiting =
            |progress: &mut Progress| progress.stop.is_none() && progress.created < self.vcpus;
        self.progressed
            .wait_while(progress, waiting)
            .unwrap_or_else(PoisonError::into_inner)
            .stop
            .is_none()
    }

    #[cfg(target_arch = "aarch64")]
    fn cpu_slot<'a, T>(&self, slots: &'a [T], cpu: u32) -> Option<&'a T> {
        slots.get(usize::try_from(cpu).ok()?)
    }

    #[cfg(target_arch = "aarch64")]
    fn cpu_on(&self, cpu: u32, entry: u64, context: u64) -> u64 {
        let Some(starter) = self.cpu_slot(&self.starters, cpu) else {
            return psci::INVALID_PARAMETERS;
        };
        // shortcut: a CPU that turned itself off stays off (its starter is spent), so the guest sees
        // ALREADY_ON; make vCPU threads restartable when CPU hotplug matters.
        match lock(starter).take() {
            Some(start) if start.send(Start { entry, context }).is_ok() => psci::SUCCESS,
            Some(_) => psci::INVALID_PARAMETERS,
            None => psci::ALREADY_ON,
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn affinity_info(&self, cpu: u32) -> u64 {
        match self.cpu_slot(&self.online, cpu) {
            Some(online) if online.load(Ordering::SeqCst) => psci::AFFINITY_ON,
            Some(_) => psci::AFFINITY_OFF,
            None => psci::INVALID_PARAMETERS,
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn set_online(&self, cpu: u32, online: bool) {
        if let Some(flag) = self.cpu_slot(&self.online, cpu) {
            flag.store(online, Ordering::SeqCst);
        }
    }

    fn vcpu_loop(&self, index: u32, role: Role) -> Result<(), VmmError> {
        let created = self.vm.create_vcpu(index);
        if let Ok(vcpu) = &created {
            lock(&self.kickers).push(vcpu.kicker());
        }
        let proceed = self.wait_until_all_created();
        let mut vcpu = created?;
        if !proceed {
            return Ok(());
        }
        #[cfg(target_arch = "aarch64")]
        {
            let regs = match role {
                Role::Primary(regs) => *regs,
                Role::Secondary(start) => match start.recv() {
                    Ok(start) => boot::secondary_regs(start.entry, start.context),
                    // The machine is stopping and this CPU was never turned on.
                    Err(_) => return Ok(()),
                },
            };
            vcpu.set_regs(&regs)?;
            self.set_online(index, true);
        }
        #[cfg(target_arch = "x86_64")]
        if let Role::Primary(regs) = role {
            let system = boot::boot_system_regs(vcpu.system_regs()?);
            vcpu.set_system_regs(&system)?;
            vcpu.set_regs(&regs)?;
        }

        let io = BusIo(self);
        let _inside = PAUSE.enter();
        let mut skipped = 0;
        loop {
            PAUSE.park();
            if self.stopping() {
                return Ok(());
            }
            let total = PAUSE.skipped() - self.skipped_before;
            if total != skipped {
                skipped = total;
                // The guest runs on either way; it would only see the pause.
                if let Err(err) = vcpu.skip_time(total) {
                    log::warn!("{}", copy::clock_not_held(&err));
                }
            }
            match vcpu.run(&io)? {
                Exit::Kicked if self.stopping() => return Ok(()),
                Exit::Kicked =>
                {
                    #[cfg(target_arch = "x86_64")]
                    if let Some(halted) = self.halted.get(index as usize) {
                        halted.store(vcpu.halted_for_good()?, Ordering::SeqCst);
                    }
                }
                #[cfg(target_arch = "aarch64")]
                Exit::Hypercall => {
                    let mut regs = vcpu.regs()?;
                    regs.x[0] = match psci::decode(&regs) {
                        Call::Return(value) => value,
                        Call::CpuOn {
                            cpu,
                            entry,
                            context,
                        } => self.cpu_on(cpu, entry, context),
                        Call::AffinityInfo { cpu } => self.affinity_info(cpu),
                        Call::CpuOff => {
                            self.set_online(index, false);
                            return Ok(());
                        }
                        Call::SystemOff => {
                            self.request_stop(Ok(Stop::PowerOff));
                            return Ok(());
                        }
                        Call::SystemReset => {
                            self.request_stop(Ok(Stop::Reset));
                            return Ok(());
                        }
                    };
                    vcpu.set_regs(&regs)?;
                }
                Exit::Shutdown => {
                    self.request_stop(Ok(Stop::PowerOff));
                    return Ok(());
                }
                Exit::Reset => {
                    self.request_stop(Ok(Stop::Reset));
                    return Ok(());
                }
                _ => return Err(VmmError::Config(copy::UNKNOWN_EXIT)),
            }
        }
    }

    /// Returns once a stop is requested, and requests one itself when the guest has halted every
    /// CPU for good. The hypervisor waits out a HLT by itself, so each CPU is interrupted to look.
    #[cfg(target_arch = "x86_64")]
    fn watch_for_halt(&self) {
        loop {
            let (progress, _) = self
                .progressed
                .wait_timeout_while(lock(&self.progress), HALT_CHECK_INTERVAL, |progress| {
                    progress.stop.is_none()
                })
                .unwrap_or_else(PoisonError::into_inner);
            if progress.stop.is_some() {
                return;
            }
            drop(progress);
            // Parked CPUs are left alone: nothing about them changes.
            if PAUSE.paused() {
                continue;
            }
            if take_all(&self.halted) {
                self.request_stop(Ok(Stop::PowerOff));
                return;
            }
            for kick in lock(&self.kickers).iter() {
                kick.kick();
            }
        }
    }

    fn vcpu_thread(&self, index: u32, role: Role) {
        /// Counts the thread out however it ends: a panic that unwinds (builds without
        /// `panic = "abort"`) would otherwise leave `run` waiting for it for good.
        struct Ended<'a>(&'a Machine);
        impl Drop for Ended<'_> {
            fn drop(&mut self) {
                if thread::panicking() {
                    self.0
                        .request_stop(Err(VmmError::Config(copy::VCPU_PANICKED)));
                }
                lock(&self.0.progress).ended += 1;
                self.0.progressed.notify_all();
            }
        }
        let _ended = Ended(self);
        devices::interactive_thread();
        if let Err(err) = self.vcpu_loop(index, role) {
            log::error!("{}", copy::vcpu_stopped(index, &err));
            self.request_stop(Err(err));
        }
    }

    /// Runs every vCPU on its own thread and returns once the guest has stopped, or `power` has
    /// turned the machine off.
    fn run(&self, primary: Regs, power: &PowerSwitch) -> Result<Stop, VmmError> {
        let _awake = stay_unthrottled();
        let kickers = Arc::clone(&self.kickers);
        PAUSE.machine(Some(Arc::new(move || {
            lock(&kickers).iter().for_each(Kick::kick);
        })));
        let vm = Arc::clone(&self.vm);
        PAUSE.clock(Some(Arc::new(move |hold| {
            vm.hold_clock(hold)
                .inspect_err(|err| log::warn!("{}", copy::clock_not_held(err)))
                .is_ok()
        })));
        thread::scope(|scope| {
            let boot = power.boot();
            let switched_off = thread::Builder::new()
                .name(copy::POWER_THREAD.into())
                .spawn_scoped(scope, move || {
                    if power.wait(boot) {
                        self.request_stop(Ok(Stop::PowerOff));
                    }
                });
            if let Err(err) = switched_off {
                self.request_stop(Err(VmmError::Thread(err)));
            }
            let mut primary = Some(primary);
            let mut spawned = 0;
            for index in 0..self.vcpus {
                let role = match primary.take() {
                    Some(regs) => Role::Primary(Box::new(regs)),
                    #[cfg(target_arch = "aarch64")]
                    None => {
                        let (start, started) = mpsc::channel();
                        if let Some(starter) = self.cpu_slot(&self.starters, index) {
                            *lock(starter) = Some(start);
                        }
                        Role::Secondary(started)
                    }
                    #[cfg(target_arch = "x86_64")]
                    None => Role::Secondary,
                };
                let name = format!("{}{index}", copy::VCPU_THREAD_PREFIX);
                let thread = thread::Builder::new()
                    .name(name)
                    .spawn_scoped(scope, move || self.vcpu_thread(index, role));
                if let Err(err) = thread {
                    // Threads already running wait for the full CPU count; this releases them.
                    self.request_stop(Err(VmmError::Thread(err)));
                    break;
                }
                spawned += 1;
            }
            #[cfg(target_arch = "x86_64")]
            self.watch_for_halt();
            let progress = lock(&self.progress);
            let running = |progress: &mut Progress| progress.stop.is_none();
            let mut progress = self
                .progressed
                .wait_while(progress, running)
                .unwrap_or_else(PoisonError::into_inner);
            // A kick only interrupts a vCPU that is inside the guest at that moment. One that was
            // between two entries misses it, enters, and may then sleep in the guest for good. So
            // the kick is repeated until every thread is out.
            while progress.ended < spawned {
                drop(progress);
                for kick in lock(&self.kickers).iter() {
                    kick.kick();
                }
                let (woken, _) = self
                    .progressed
                    .wait_timeout(lock(&self.progress), STOP_KICK_INTERVAL)
                    .unwrap_or_else(PoisonError::into_inner);
                progress = woken;
            }
            drop(progress);
            PAUSE.machine(None);
            // Lets the thread that watches the power switch go.
            power.boot_ended();
        });
        lock(&self.progress)
            .stop
            .take()
            .unwrap_or(Err(VmmError::Config(copy::VCPU_PANICKED)))
    }
}

/// Whether every flag is set, clearing all of them for the next round.
#[cfg(any(target_arch = "x86_64", test))]
fn take_all(flags: &[AtomicBool]) -> bool {
    // `filter`, not `all`: every flag has to be cleared, also after one that was not set.
    let set = flags
        .iter()
        .filter(|flag| flag.swap(false, Ordering::SeqCst));
    set.count() == flags.len()
}

/// Copies host console input into the guest UART until the input ends or `stop` is set.
/// Bytes are only taken from `input` when they can be handed on, so a stop loses none.
fn spawn_input_pump<W>(
    input: ConsoleInput,
    serial: Arc<Serial<W>>,
    stop: Arc<AtomicBool>,
) -> Result<(), VmmError>
where
    W: Write + Send + 'static,
{
    let stopping = move || stop.load(Ordering::SeqCst);
    let pump = move || {
        while !stopping() {
            let bytes = match input.next(SERIAL_INPUT_POLL) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(_) => return,
            };
            let mut pending = bytes.as_slice();
            while !pending.is_empty() && !stopping() {
                let taken = serial.enqueue(pending);
                pending = &pending[taken..];
                if taken == 0 {
                    thread::sleep(SERIAL_INPUT_RETRY);
                }
            }
        }
    };
    thread::Builder::new()
        .name(copy::SERIAL_INPUT_THREAD.into())
        .spawn(pump)
        .map(drop)
        .map_err(VmmError::Thread)
}

/// Sets its flag as the function leaves by any path, so the console input pump lets go of the
/// input even when the boot fails between starting the pump and running the machine.
struct ReleasesOnExit(std::sync::Arc<AtomicBool>);

impl Drop for ReleasesOnExit {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// The board places the GIC and numbers interrupts by its own constants; make sure the host's GIC agrees.
#[cfg(target_arch = "aarch64")]
fn check_gic(chip: &HostIrqchip, highest_spi: u32) -> Result<(), VmmError> {
    let geometry = chip.geometry();
    let fits = geometry.distributor_size <= layout::GICD_SIZE
        && geometry.redistributor_size == layout::GICR_SIZE_PER_VCPU
        && geometry.spi_base == layout::SPI_INTID_BASE
        && highest_spi < geometry.spi_count;
    if fits {
        Ok(())
    } else {
        Err(VmmError::Config(copy::GIC_GEOMETRY))
    }
}

fn open(path: &Path) -> Result<arch::BootFile, VmmError> {
    arch::BootFile::open(path).map_err(|source| VmmError::File {
        path: path.to_owned(),
        source,
    })
}

/// The VMM's own arguments go first: anything after a ` -- ` in the user's command line is handed to
/// init instead of the kernel, and a later `console=` from the user should win over ours.
/// `image` is what an Android image set asks for; it sits between the two.
fn kernel_cmdline(config: &Config, image: &str, has_bootconfig: bool) -> String {
    let serial = config.serial.then_some(SERIAL_CONSOLE_ARG);
    let bootconfig = has_bootconfig.then_some(BOOTCONFIG_ARG);
    let parts = [
        serial,
        bootconfig,
        Some(image),
        Some(config.cmdline.as_str()),
    ];
    parts
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn load_lists(paths: &[PathBuf]) -> Result<DomainSet, VmmError> {
    let mut domains = DomainSet::default();
    for path in paths {
        let text = std::fs::read_to_string(path).map_err(|source| VmmError::File {
            path: path.clone(),
            source,
        })?;
        domains.extend_from_list(&text);
    }
    Ok(domains)
}

/// Puts renderer memory into the guest, inside the GPU's shared-memory window. It does not keep
/// the machine: a renderer stuck in its teardown is left behind with this, and the next machine
/// (after a reboot of Android) can only be made once this one is gone.
#[cfg(feature = "gpu")]
struct WindowMapper(std::sync::Weak<HostVm>);

#[cfg(feature = "gpu")]
impl WindowMapper {
    fn vm(&self) -> Result<Arc<HostVm>, String> {
        self.0
            .upgrade()
            .ok_or_else(|| copy::MACHINE_GONE.to_owned())
    }
}

#[cfg(feature = "gpu")]
impl devices::virtio::gpu3d::BlobMapper for WindowMapper {
    unsafe fn map(&self, offset: u64, host: NonNull<u8>, len: u64) -> Result<(), String> {
        let len = usize::try_from(len).map_err(|err| err.to_string())?;
        // SAFETY: the caller keeps the memory valid until `unmap`, as `BlobMapper::map` requires;
        // the device checked that offset and length are whole host pages inside the window.
        let mapped = unsafe {
            self.vm()?
                .map(layout::SHM_BASE + offset, host, len, Prot::RW)
        };
        mapped.map_err(|err| err.to_string())
    }

    fn unmap(&self, offset: u64, len: u64) -> Result<(), String> {
        let len = usize::try_from(len).map_err(|err| err.to_string())?;
        self.vm()?
            .unmap(layout::SHM_BASE + offset, len)
            .map_err(|err| err.to_string())
    }
}

/// gfxstream behind the display, with its blobs in the shared-memory window.
#[cfg(feature = "gpu")]
fn acceleration(vm: &Arc<HostVm>, page: u64) -> devices::virtio::gpu::Acceleration {
    use devices::virtio::ShmRegion;
    use devices::virtio::gpu3d::Renderer;
    /// virtio-gpu's host-visible shared-memory region.
    const SHM_HOST_VISIBLE: u8 = 1;
    devices::virtio::gpu::Acceleration {
        renderer: Arc::new(Box::new(|done| {
            gfx::Gfxstream::start(done).map(|renderer| Box::new(renderer) as Box<dyn Renderer>)
        })),
        mapper: Arc::new(WindowMapper(Arc::downgrade(vm))),
        window: ShmRegion {
            id: SHM_HOST_VISIBLE,
            gpa: layout::SHM_BASE,
            len: layout::SHM_SIZE,
        },
        page,
        capsets: gfx::CAPSETS,
    }
}

/// With no device tree, an x86_64 guest learns of its virtio-mmio devices from the command line.
#[cfg(target_arch = "x86_64")]
fn x86_virtio_cmdline(slots: &[u32]) -> String {
    const KIB: u64 = 1024;
    let size = layout::VIRTIO_MMIO_STRIDE / KIB;
    let device = |slot: &u32| {
        let (base, irq) = (layout::virtio_mmio_base(*slot), layout::virtio_irq(*slot));
        format!("{}{size}K@{base:#x}:{irq}", copy::VIRTIO_MMIO_DEVICE_ARG)
    };
    slots.iter().map(device).collect::<Vec<_>>().join(" ")
}

/// The guest's network and the MAC address its device reports.
fn network(
    options: &NetOptions,
    resolver: Arc<dyn Resolver>,
    adb_bound: Arc<AtomicU16>,
) -> Result<(Network, [u8; MAC_LEN]), VmmError> {
    let policy = Sinkhole {
        blocked: load_lists(&options.blocklists)?,
        required: load_lists(&options.allowlists)?,
        drop_quic: !options.allow_quic,
        drop_encrypted_dns: true,
    };
    let cfg = NetConfig {
        adb: options.adb_port.map(|host_port| AdbForward {
            host_port,
            guest_port: ADB_PORT,
        }),
        adb_bound,
        host_loopback: options.host_loopback,
        ..NetConfig::default()
    };
    let mac = cfg.guest_mac;
    Ok((Network::new(cfg, Arc::new(policy), resolver), mac))
}

/// Builds the machine described by `config`, boots it and blocks until the guest stops.
/// `started` is the instant boot timing is measured from. The guest's host-name lookups are
/// answered by `resolver`.
pub fn run_with(
    config: &Config,
    console: Console,
    started: Instant,
    resolver: Arc<dyn Resolver>,
) -> Result<Outcome, VmmError> {
    run_in(&Session::new(config)?, config, console, started, resolver)
}

/// As `run_with`, for one boot of a machine whose host side, `session`, lasts across restarts.
pub fn run_in(
    session: &Session,
    config: &Config,
    console: Console,
    started: Instant,
    resolver: Arc<dyn Resolver>,
) -> Result<Outcome, VmmError> {
    let caps = Host::probe()?;
    if config.vcpus == 0 || config.vcpus > caps.max_vcpus.min(layout::MAX_VCPUS) {
        return Err(VmmError::Config(copy::TOO_MANY_VCPUS));
    }
    let android = config.android.as_ref().map(android::assemble).transpose()?;
    let (android_disk, android_boot) = android.unzip();
    let disk_count = config.disks.len() + usize::from(android_disk.is_some());
    let disk_slots = u32::try_from(disk_count)
        .ok()
        .filter(|count| *count <= layout::VIRTIO_DISK_SLOTS)
        .ok_or(VmmError::Config(copy::TOO_MANY_DISKS))?;
    if config.initrd.is_none() && !config.bootconfig.is_empty() {
        return Err(VmmError::Config(copy::BOOTCONFIG_NEEDS_INITRD));
    }
    let ram_bytes = config
        .ram_bytes
        .next_multiple_of(caps.host_page_size as u64);
    #[cfg(target_arch = "aarch64")]
    let regions = {
        boot::check_ram_size(ram_bytes)?;
        std::iter::once(layout::RAM_BASE..layout::RAM_BASE + ram_bytes).collect::<Vec<_>>()
    };
    #[cfg(target_arch = "x86_64")]
    let regions = boot::ram_regions(ram_bytes);
    let ranges = regions
        .iter()
        .map(|region| {
            let len = usize::try_from(region.end - region.start);
            Ok((
                GuestAddress(region.start),
                len.map_err(|_| VmmError::Config(copy::RAM_UNMAPPABLE))?,
            ))
        })
        .collect::<Result<Vec<_>, VmmError>>()?;

    // Declared before the VM so that it is still alive when the VM, which maps it, is destroyed.
    let mem = GuestMemoryMmap::<()>::from_ranges(&ranges)
        .map_err(|err| VmmError::Device(err.to_string()))?;
    let vm_config = VmConfig {
        gpa_bits: layout::GPA_BITS,
    };
    let free_by = Instant::now() + VM_FREE_WAIT;
    let vm = loop {
        match Host::create_vm(&vm_config) {
            Err(hv::HvError::Busy) if Instant::now() < free_by => thread::sleep(VM_FREE_POLL),
            created => break Arc::new(created?),
        }
    };
    for &(start, len) in &ranges {
        let host_ram = mem
            .get_host_address(start)
            .ok()
            .and_then(NonNull::new)
            .ok_or(VmmError::Config(copy::RAM_UNMAPPABLE))?;
        // SAFETY: `mem` owns `host_ram..host_ram+len`, never moves or shrinks it, and outlives `vm`.
        unsafe { vm.map(start.0, host_ram, len, Prot::RWX) }?;
    }

    let irqchip = vm.create_irqchip(&IrqchipConfig {
        #[cfg(target_arch = "aarch64")]
        gicd_base: layout::GICD_BASE,
        #[cfg(target_arch = "aarch64")]
        gicr_base: layout::GICR_BASE,
    })?;
    let net_slot = config.net.as_ref().map(|_| layout::VIRTIO_NET_SLOT);
    // A display brings a touchscreen and a keyboard with it.
    let display_slots: &[u32] = match config.display {
        Some(_) => &[
            layout::VIRTIO_GPU_SLOT,
            layout::VIRTIO_TOUCH_SLOT,
            layout::VIRTIO_KEYBOARD_SLOT,
        ],
        None => &[],
    };
    let gamepad_slots: Vec<u32> = input::gamepad_slots()
        .take(session.gamepad_count())
        .collect();
    let console_slot = config.android.as_ref().map(|_| layout::VIRTIO_CONSOLE_SLOT);
    let sound_slot = config.sound.then_some(layout::VIRTIO_SOUND_SLOT);
    // Freed guest memory goes back to the host; only Unix hosts can drop the pages behind it.
    let balloon_slot = cfg!(unix).then_some(layout::VIRTIO_BALLOON_SLOT);
    // Android's radio service reaches its modem over vsock.
    let vsock_slot = config.android.as_ref().map(|_| layout::VIRTIO_VSOCK_SLOT);
    // An Android image expects its network card to be the third one; two cards with no cable
    // come before it. They are only there with a real card to give a name to.
    let spare_net_slots: &[u32] = match (&config.android, net_slot) {
        (Some(_), Some(_)) => &layout::VIRTIO_SPARE_NET_SLOTS,
        _ => &[],
    };
    // In slot order, which is the order the guest finds and numbers the devices in.
    let mut virtio_slots: Vec<u32> = (0..disk_slots)
        .chain(display_slots.iter().copied())
        .chain(gamepad_slots.iter().copied())
        .chain(sound_slot)
        .chain(console_slot)
        .chain(spare_net_slots.iter().copied())
        .chain(net_slot)
        .chain(balloon_slot)
        .chain(vsock_slot)
        .collect();
    virtio_slots.sort_unstable();
    #[cfg(target_arch = "aarch64")]
    {
        let highest_spi = virtio_slots
            .last()
            .map_or(layout::RTC_SPI, |slot| layout::virtio_spi(*slot));
        check_gic(&irqchip, highest_spi)?;
    }
    #[cfg(target_arch = "aarch64")]
    let virtio_line = layout::virtio_spi;
    #[cfg(target_arch = "x86_64")]
    let virtio_line = layout::virtio_irq;
    let line = |spi: u32| -> Arc<dyn InterruptLine> {
        Arc::new(SpiLine {
            chip: Arc::clone(&irqchip),
            spi,
        })
    };

    // Set when this boot of the machine is over, so that its console pump lets go of the input.
    let input_stop = Arc::new(AtomicBool::new(false));
    let mut input_release = None;
    let mut bus = MmioBus::default();
    let (output, marker_seen) = MarkerWatch::new(console.output, config.boot_marker.as_deref());
    #[cfg(target_arch = "x86_64")]
    let mut ports: Vec<(u16, u16, Arc<dyn MmioDevice>)> = vec![(
        layout::CMOS_PORT,
        layout::CMOS_PORT_LEN,
        Arc::new(devices::cmos::Cmos::default()),
    )];
    if config.serial {
        #[cfg(target_arch = "aarch64")]
        let serial = Arc::new(Serial::new(
            Arc::new(EdgeLine(SpiLine {
                chip: Arc::clone(&irqchip),
                spi: layout::UART_SPI,
            })),
            output,
        ));
        #[cfg(target_arch = "aarch64")]
        bus.insert(
            layout::UART_BASE,
            layout::UART_SIZE,
            Arc::clone(&serial) as Arc<dyn MmioDevice>,
        )?;
        #[cfg(target_arch = "x86_64")]
        let serial = Arc::new(Serial::new(line(layout::SERIAL_IRQ), output));
        #[cfg(target_arch = "x86_64")]
        {
            let device = Arc::clone(&serial) as Arc<dyn MmioDevice>;
            ports.push((layout::SERIAL_PORT, layout::SERIAL_PORT_LEN, device));
        }
        if let Some(input) = console.input {
            spawn_input_pump(input, serial, Arc::clone(&input_stop))?;
            // From here on, any early return out of `run_in` must release the pump.
            input_release = Some(ReleasesOnExit(Arc::clone(&input_stop)));
        }
    }
    #[cfg(target_arch = "aarch64")]
    bus.insert(layout::RTC_BASE, layout::RTC_SIZE, Arc::new(Rtc::default()))?;
    // An Android system disk goes first, so that it is the disk the guest's boot device setting names.
    let mut images: Vec<DiskImage> = android_disk.into_iter().collect();
    for disk in &config.disks {
        let id = format!("{}{}", copy::DISK_ID_PREFIX, images.len());
        let image =
            DiskImage::open(&disk.path, disk.read_only, &id).map_err(|source| VmmError::File {
                path: disk.path.clone(),
                source,
            })?;
        images.push(image);
    }
    let mut attach = |slot: u32, device: Box<dyn VirtioDevice>| -> Result<(), VmmError> {
        let transport = MmioTransport::new(device, mem.clone(), line(virtio_line(slot)))
            .map_err(|err| VmmError::Device(err.to_string()))?;
        bus.insert(
            layout::virtio_mmio_base(slot),
            layout::VIRTIO_MMIO_STRIDE,
            Arc::new(transport),
        )?;
        Ok(())
    };
    for (slot, image) in (0u32..).zip(images) {
        attach(slot, Box::new(Block::new(image)))?;
    }

    let controller = &session.controller;
    if let Some((width, height)) = config.display {
        let mode = DisplayMode {
            width,
            height,
            refresh_hz: config.refresh_hz,
            red_first: config.android.is_some() && !config.gpu,
        };
        let gpu = match &controller.screen {
            Some(screen) => Gpu::with_sink(mode, Arc::clone(screen) as Arc<dyn FrameSink>),
            None => Gpu::headless(mode),
        };
        #[cfg(feature = "gpu")]
        let gpu = if config.gpu {
            gpu.accelerated(acceleration(&vm, caps.host_page_size as u64))
        } else {
            gpu
        };
        attach(layout::VIRTIO_GPU_SLOT, Box::new(gpu))?;
        // The host ends of the input devices outlive this machine; a guest that restarted finds no
        // finger on its new touchscreen.
        let touch = match &controller.touch {
            Some((touch, fingers)) => {
                *lock(fingers) = Touch::new(width, height);
                touch.clone()
            }
            None => InputHandle::default(),
        };
        let touchscreen = Input::attached(input::touchscreen(width, height), &touch);
        attach(layout::VIRTIO_TOUCH_SLOT, Box::new(touchscreen))?;
        let keys = controller.keyboard.clone().unwrap_or_default();
        let keyboard = Input::attached(input::keyboard(), &keys);
        attach(layout::VIRTIO_KEYBOARD_SLOT, Box::new(keyboard))?;
    }
    let handles = controller.gamepads.iter().flatten();
    for (index, (&slot, pad)) in gamepad_slots.iter().zip(handles).enumerate() {
        attach(slot, Box::new(Input::attached(input::gamepad(index), pad)))?;
    }

    if let Some(slot) = sound_slot {
        let sink: Box<dyn AudioSink> = if config.mute {
            Box::new(Silence::default())
        } else {
            Box::new(session.speaker.clone())
        };
        // Tapped before anything is heard or not, so a muted game is recorded with its sound.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let sink = match &controller.recorder {
            Some(recorder) => recorder.tap(sink),
            None => sink,
        };
        let mut card = Sound::new(Box::new(crate::audio::Pausing(sink)));
        if config.microphone {
            let microphone: Box<dyn devices::virtio::snd::AudioSource> =
                Box::new(crate::audio::Microphone::default());
            card = card.with_microphone(Box::new(crate::audio::Pausing(microphone)));
        }
        attach(slot, Box::new(card))?;
    }
    for (slot, mac) in spare_net_slots.iter().zip(SPARE_NIC_MACS) {
        attach(*slot, Box::new(Net::unplugged(mac)))?;
    }
    if let Some(options) = &config.net {
        let (network, mac) = network(options, resolver, Arc::clone(&controller.adb_port))?;
        attach(layout::VIRTIO_NET_SLOT, Box::new(Net::new(network, mac)))?;
    }
    if let Some(slot) = vsock_slot {
        let mut vsock = devices::virtio::vsock::Vsock::new(android::GUEST_CID);
        vsock.listen(
            crate::modem::PORT,
            Box::new(|| Box::new(crate::modem::Modem::default())),
        );
        attach(slot, Box::new(vsock))?;
    }
    #[cfg(unix)]
    if let Some(slot) = balloon_slot {
        #[cfg(target_os = "macos")]
        let balloon = match crate::host_ram::HostRam::new(Arc::clone(&vm), mem.clone(), &ranges) {
            Some(ram) => {
                let ram = Arc::new(ram);
                if let Err(err) = crate::host_ram::HostRam::keep_refreshing(&ram) {
                    log::warn!("{}", copy::ram_refresh_thread_failed(&err));
                }
                devices::virtio::balloon::Balloon::releasing(ram)
            }
            None => devices::virtio::balloon::Balloon::new(),
        };
        #[cfg(not(target_os = "macos"))]
        let balloon = devices::virtio::balloon::Balloon::new();
        attach(slot, Box::new(balloon))?;
    }
    if let Some(slot) = console_slot {
        let mut sinks: Vec<Option<PortSink>> = Vec::new();
        sinks.resize_with(android::CONSOLE_PORTS, || None);
        if let Some(path) = &config.logcat {
            let file = File::create(path).map_err(|source| VmmError::File {
                path: path.clone(),
                source,
            })?;
            sinks[android::LOGCAT_PORT] = Some(Box::new(file));
        }
        let (mut console, ports) = VirtioConsole::new(sinks);
        if let Some(motion) = &controller.motion {
            let requests = sensors::Requests::new(Arc::clone(motion), ports.clone());
            console.set_sink(sensors::CONTROL_PORT, Box::new(requests));
            motion.connect(ports.clone());
        }
        if let Some(place) = &controller.location {
            let requests = location::Requests::new(Arc::clone(place), ports);
            console.set_sink(location::PORT, Box::new(requests));
        }
        attach(slot, Box::new(console))?;
    }

    // The ramdisk: the image's archives and overlay, or the user's file; with the bootconfig.
    let mut bootconfig = config.bootconfig.clone();
    let mut image_cmdline = String::new();
    let mut android_boot = android_boot;
    let mut initrd_file = match (&android_boot, &config.initrd) {
        (None, Some(path)) => Some(open(path)?),
        _ => None,
    };
    let mut parts: Vec<RamdiskPart<'_, arch::BootFile>> = Vec::new();
    if let Some(image) = android_boot.as_mut() {
        bootconfig = std::mem::take(&mut image.bootconfig);
        // A key given twice is an error to the kernel, so the machine's values replace the image's.
        let machine = android::machine_bootconfig(config.serial, ram_bytes, config.gpu);
        bootconfig.retain(|(key, _)| !machine.iter().any(|(ours, _)| ours == key));
        bootconfig.extend(machine);
        image_cmdline = std::mem::take(&mut image.cmdline);
        // The user's parameters replace the image's where both set a key.
        bootconfig.retain(|(key, _)| !config.bootconfig.iter().any(|(theirs, _)| theirs == key));
        bootconfig.extend(config.bootconfig.iter().cloned());
        parts.extend(
            image
                .ramdisks
                .iter_mut()
                .map(|(stream, range)| RamdiskPart::Stream {
                    stream,
                    range: range.clone(),
                }),
        );
        parts.push(RamdiskPart::Bytes(&image.overlay));
    } else if let (Some(file), Some(path)) = (initrd_file.as_mut(), &config.initrd) {
        let len = std::io::Seek::seek(file, std::io::SeekFrom::End(0)).map_err(|source| {
            VmmError::File {
                path: path.clone(),
                source,
            }
        })?;
        parts.push(RamdiskPart::Stream {
            stream: file,
            range: 0..len,
        });
    }

    #[cfg(target_arch = "aarch64")]
    let primary = {
        let entry = boot::load_kernel(&mem, &mut open(&config.kernel)?)?;
        let initrd = if parts.is_empty() {
            None
        } else {
            Some(boot::load_ramdisk(&mem, &mut parts, &bootconfig)?)
        };
        let mut seed = [0u8; RNG_SEED_LEN + size_of::<u64>()];
        getrandom::fill(&mut seed).map_err(|_| VmmError::Config(copy::NO_ENTROPY))?;
        let (rng_seed, kaslr_seed) = seed.split_at(RNG_SEED_LEN);
        let blob = fdt::build(&fdt::FdtConfig {
            ram_size: ram_bytes,
            vcpus: config.vcpus,
            cmdline: &kernel_cmdline(config, &image_cmdline, !bootconfig.is_empty()),
            initrd,
            serial: config.serial,
            virtio_slots: &virtio_slots,
            rng_seed,
            kaslr_seed: u64::from_le_bytes(
                kaslr_seed.try_into().expect("split leaves eight bytes"),
            ),
        })?;
        let fdt_addr = boot::load_fdt(&mem, &blob)?;
        boot::primary_regs(entry, fdt_addr)
    };
    #[cfg(target_arch = "x86_64")]
    let primary = {
        let low_end = ram_bytes.min(layout::MMIO_GAP_START);
        let kernel = boot::load_kernel(&mem, &mut open(&config.kernel)?, low_end)?;
        let initrd = if parts.is_empty() {
            None
        } else {
            Some(boot::load_ramdisk(
                &mem,
                &mut parts,
                &bootconfig,
                &kernel,
                low_end,
            )?)
        };
        let devices = x86_virtio_cmdline(&virtio_slots);
        let board = [layout::BOARD_CMDLINE, &devices, &image_cmdline].join(" ");
        let cmdline = kernel_cmdline(config, &board, !bootconfig.is_empty());
        boot::write_boot_params(&mem, &kernel, &cmdline, initrd, ram_bytes)?;
        boot::write_tables(&mem)?;
        mptable::write(&mem, config.vcpus)?;
        boot::boot_regs(kernel.entry)
    };

    #[cfg(target_arch = "aarch64")]
    let machine = Machine::new(vm, bus, config.vcpus);
    #[cfg(target_arch = "x86_64")]
    let machine = Machine::new(vm, bus, config.vcpus, ports);
    let stop = machine.run(primary, &controller.power);
    drop(input_release.take());
    let stop = stop?;
    let boot_marker_after = marker_seen
        .get()
        .map(|seen| seen.saturating_duration_since(started));
    Ok(Outcome {
        stop,
        boot_marker_after,
    })
}

/// Keeps macOS from napping the process while a guest runs. App Nap lowers a process whose
/// window is covered, hidden or on another Space to nice 5 and priority 4, the lowest there is:
/// every wake of a vCPU or renderer thread then waits its turn, and a guest-to-host GPU call that
/// takes microseconds took a millisecond or more. The token is held until it is dropped; the Mac
/// may still go to sleep when idle.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn stay_unthrottled() -> Option<objc2::rc::Retained<objc2::runtime::AnyObject>> {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    // A process without Foundation loaded (no window) has no class to ask, and no nap either.
    let info = AnyClass::get(c"NSProcessInfo")?;
    let string = AnyClass::get(c"NSString")?;
    // SAFETY: `+[NSString stringWithUTF8String:]` copies a NUL-terminated UTF-8 string;
    // `+[NSProcessInfo processInfo]` returns the shared instance; `-beginActivityWithOptions:
    // reason:` takes an NSActivityOptions (u64) and an NSString and returns the activity token.
    unsafe {
        let reason: *mut AnyObject =
            msg_send![string, stringWithUTF8String: copy::VM_ACTIVITY_REASON.as_ptr()];
        let process: *mut AnyObject = msg_send![info, processInfo];
        if reason.is_null() || process.is_null() {
            return None;
        }
        msg_send![process, beginActivityWithOptions: crate::config::VM_ACTIVITY_OPTIONS, reason: reason]
    }
}

/// Nothing naps a process elsewhere; a token of nothing keeps the caller the same everywhere.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn stay_unthrottled() -> Option<()> {
    None
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn halt_is_final_only_when_every_cpu_reported_it_this_round() {
        let flags = [false, true].map(AtomicBool::new);
        assert!(!take_all(&flags));
        flags[0].store(true, Ordering::SeqCst);
        assert!(!take_all(&flags), "a report from the round before counted");
        flags
            .iter()
            .for_each(|flag| flag.store(true, Ordering::SeqCst));
        assert!(take_all(&flags));
    }

    #[test]
    fn cmdline_joins_only_the_parts_that_apply() {
        let mut config = Config::new(PathBuf::from("k"));
        assert_eq!(kernel_cmdline(&config, "", false), "");
        config.serial = true;
        assert_eq!(kernel_cmdline(&config, "", false), SERIAL_CONSOLE_ARG);
        config.cmdline = "quiet".into();
        assert_eq!(
            kernel_cmdline(&config, "panic=-1", true),
            format!("{SERIAL_CONSOLE_ARG} {BOOTCONFIG_ARG} panic=-1 quiet")
        );
    }

    #[test]
    fn vmm_arguments_stay_ahead_of_an_init_separator() {
        let mut config = Config::new(PathBuf::from("k"));
        config.serial = true;
        config.cmdline = "rdinit=/bin/sh -- -c true".into();
        let cmdline = kernel_cmdline(&config, "", true);
        let (kernel_part, _init_part) = cmdline.split_once(" -- ").unwrap();
        assert!(kernel_part.contains(SERIAL_CONSOLE_ARG) && kernel_part.contains(BOOTCONFIG_ARG));
    }
}
