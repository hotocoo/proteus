//! Runs tiny real-mode guests on KVM or WHP to pin down what the backend must get right: port I/O
//! in both directions, MMIO to unmapped memory, and kicks.
#![cfg(all(
    any(target_os = "linux", target_os = "windows"),
    target_arch = "x86_64"
))]

mod common;

use std::sync::Mutex;
use std::time::Duration;

use common::{GuestPage, within_deadline};

use hv::x86_64::RFLAGS_RESERVED;
use hv::{
    Exit, Gpa, Host, HypervisorBackend, IoHandler, IrqchipConfig, Kick, Prot, Regs, Vcpu, Vm,
    VmConfig,
};

const RAM_LEN: usize = 0x8000;
const CODE_AT: u64 = 0x1000;
/// Inside the first megabyte, past the RAM: nothing is mapped there.
const MMIO_AT: Gpa = 0xf000;
const DATA_PORT: u16 = 0x3f8;
const ECHO_PORT: u16 = 0x3f9;
const DONE_PORT: u16 = 0x3fa;
const WRITTEN: u8 = 0x42;
const ANSWER: u8 = 0x5a;
const STORED: u8 = 0x99;

/// mov al, 0x42; mov dx, 0x3f8; out dx, al; in al, dx; mov dx, 0x3f9; out dx, al;
/// mov byte [0xf000], 0x99; mov dx, 0x3fa; out dx, al; jmp $
const IO_GUEST: [u8; 25] = [
    0xb0, WRITTEN, 0xba, 0xf8, 0x03, 0xee, 0xec, 0xba, 0xf9, 0x03, 0xee, 0xc6, 0x06, 0x00, 0xf0,
    STORED, 0xba, 0xfa, 0x03, 0xee, 0xeb, 0xfe, 0x90, 0x90, 0x90,
];
/// mov ecx, 0x1a0; rdmsr; mov dx, 0x3fa; out dx, al; jmp $
#[cfg(target_os = "linux")]
const MISC_ENABLE_GUEST: [u8; 14] = [
    0x66, 0xb9, 0xa0, 0x01, 0x00, 0x00, 0x0f, 0x32, 0xba, 0xfa, 0x03, 0xee, 0xeb, 0xfe,
];
/// IA32_MISC_ENABLE's fast-string bit.
#[cfg(target_os = "linux")]
const FAST_STRING: u8 = 1;
/// Where `CLOCK_GUEST` has KVM keep its kvmclock page, and where it stores its TSC.
#[cfg(target_os = "linux")]
const PVCLOCK_AT: usize = 0x2000;
#[cfg(target_os = "linux")]
const TSC_AT: usize = 0x3000;
/// mov ecx, 0x4b564d01; mov eax, 0x2001; xor edx, edx; wrmsr;
/// 1: rdtsc; mov [0x3000], eax; mov [0x3004], edx; mov dx, 0x3fa; out dx, al; jmp 1b
#[cfg(target_os = "linux")]
const CLOCK_GUEST: [u8; 34] = [
    0x66, 0xb9, 0x01, 0x4d, 0x56, 0x4b, 0x66, 0xb8, 0x01, 0x20, 0x00, 0x00, 0x66, 0x31, 0xd2, 0x0f,
    0x30, 0x0f, 0x31, 0x66, 0xa3, 0x00, 0x30, 0x66, 0x89, 0x16, 0x04, 0x30, 0xba, 0xfa, 0x03, 0xee,
    0xeb, 0xef,
];
/// Long against what a run takes.
#[cfg(target_os = "linux")]
const PAUSED_FOR: Duration = Duration::from_secs(2);
/// The most a guest's clock may move over a pause.
#[cfg(target_os = "linux")]
const SEEN_AT_MOST_NS: u64 = 500_000_000;
/// The most the TSC and kvmclock may disagree about that: Linux drops the TSC over less.
#[cfg(target_os = "linux")]
const APART_AT_MOST_NS: u64 = 5_000_000;
/// `pvclock_vcpu_time_info.flags`: the host stopped this guest.
#[cfg(target_os = "linux")]
const PVCLOCK_GUEST_STOPPED: u8 = 1 << 1;
/// jmp $
const SPIN_GUEST: [u8; 2] = [0xeb, 0xfe];

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    PortOut(u16, Vec<u8>),
    PortIn(u16),
    MmioOut(Gpa, Vec<u8>),
}

struct Recorder<K: Kick> {
    seen: Mutex<Vec<Seen>>,
    kick: K,
}

impl<K: Kick> IoHandler for Recorder<K> {
    fn mmio_read(&self, _gpa: Gpa, data: &mut [u8]) {
        data.fill(0);
    }

    fn mmio_write(&self, gpa: Gpa, data: &[u8]) {
        self.seen
            .lock()
            .unwrap()
            .push(Seen::MmioOut(gpa, data.to_vec()));
    }

    fn pio_read(&self, port: u16, data: &mut [u8]) {
        self.seen.lock().unwrap().push(Seen::PortIn(port));
        data.fill(ANSWER);
    }

    fn pio_write(&self, port: u16, data: &[u8]) {
        self.seen
            .lock()
            .unwrap()
            .push(Seen::PortOut(port, data.to_vec()));
        if port == DONE_PORT {
            self.kick.kick();
        }
    }
}

/// A VM with `code` at `CODE_AT`, and its one vCPU in real mode about to run it.
fn real_mode(
    code: &[u8],
) -> (
    <Host as HypervisorBackend>::Vm,
    <<Host as HypervisorBackend>::Vm as Vm>::Vcpu,
    GuestPage,
) {
    let vm = Host::create_vm(&VmConfig { gpa_bits: 32 }).unwrap();
    let ram = GuestPage::new(RAM_LEN);
    let mut image = vec![0u8; CODE_AT as usize];
    image.extend_from_slice(code);
    ram.load(&image);
    // SAFETY: `ram` outlives the VM in every test, and is page-aligned and page-sized.
    unsafe { vm.map(0, ram.ptr, RAM_LEN, Prot::RWX) }.unwrap();
    vm.create_irqchip(&IrqchipConfig {}).unwrap();
    let mut vcpu = vm.create_vcpu(0).unwrap();
    let mut system = vcpu.system_regs().unwrap();
    system.cs.base = 0;
    system.cs.selector = 0;
    vcpu.set_system_regs(&system).unwrap();
    vcpu.set_regs(&Regs {
        rip: CODE_AT,
        rflags: RFLAGS_RESERVED,
        ..Regs::default()
    })
    .unwrap();
    (vm, vcpu, ram)
}

#[test]
fn port_io_and_mmio_reach_the_handler_in_order() {
    within_deadline(|| {
        let (_vm, mut vcpu, _ram) = real_mode(&IO_GUEST);
        let recorder = Recorder {
            seen: Mutex::new(Vec::new()),
            kick: vcpu.kicker(),
        };
        assert_eq!(vcpu.run(&recorder).unwrap(), Exit::Kicked);
        assert_eq!(
            *recorder.seen.lock().unwrap(),
            [
                Seen::PortOut(DATA_PORT, vec![WRITTEN]),
                Seen::PortIn(DATA_PORT),
                Seen::PortOut(ECHO_PORT, vec![ANSWER]),
                Seen::MmioOut(MMIO_AT, vec![STORED]),
                Seen::PortOut(DONE_PORT, vec![ANSWER]),
            ]
        );
    });
}

#[test]
fn a_kick_from_another_thread_stops_a_spinning_guest_and_one_before_run_is_kept() {
    within_deadline(|| {
        let (_vm, mut vcpu, _ram) = real_mode(&SPIN_GUEST);
        let recorder = Recorder {
            seen: Mutex::new(Vec::new()),
            kick: vcpu.kicker(),
        };
        let kick = vcpu.kicker();
        let kicker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            kick.kick();
        });
        assert_eq!(vcpu.run(&recorder).unwrap(), Exit::Kicked);
        kicker.join().unwrap();
        // A kick that arrives while the vCPU is not running stops the next run at once.
        vcpu.kicker().kick();
        assert_eq!(vcpu.run(&recorder).unwrap(), Exit::Kicked);
        assert!(recorder.seen.lock().unwrap().is_empty());
    });
}

/// Without the bit, Linux can stall in early boot on Intel processors with fast short `rep movsb`.
#[test]
#[cfg(target_os = "linux")]
fn a_vcpu_starts_with_fast_strings_on_as_firmware_leaves_them() {
    within_deadline(|| {
        let (_vm, mut vcpu, _ram) = real_mode(&MISC_ENABLE_GUEST);
        let recorder = Recorder {
            seen: Mutex::new(Vec::new()),
            kick: vcpu.kicker(),
        };
        assert_eq!(vcpu.run(&recorder).unwrap(), Exit::Kicked);
        let seen = recorder.seen.lock().unwrap();
        let [Seen::PortOut(DONE_PORT, low)] = seen.as_slice() else {
            panic!("the guest reported {seen:?}");
        };
        assert_eq!(low[0] & FAST_STRING, FAST_STRING);
    });
}

/// The TSC the guest stored, the kvmclock it would have computed from it (ns), and the page's flags.
#[cfg(target_os = "linux")]
fn guest_clock(ram: &GuestPage) -> (u64, u64, u8, impl Fn(u64) -> u64 + use<>) {
    // SAFETY: both addresses are inside the guest's RAM, aligned, and its vCPU is not running.
    let (tsc, at, system, mul, shift, flags) = unsafe {
        let base = ram.ptr.as_ptr();
        let page = base.add(PVCLOCK_AT);
        (
            base.add(TSC_AT).cast::<u64>().read_volatile(),
            page.add(8).cast::<u64>().read_volatile(),
            page.add(16).cast::<u64>().read_volatile(),
            page.add(24).cast::<u32>().read_volatile(),
            page.add(28).cast::<i8>().read_volatile(),
            page.add(29).read_volatile(),
        )
    };
    assert!(mul != 0, "the guest has no kvmclock");
    let ns = move |ticks: u64| {
        let ticks = if shift < 0 {
            ticks >> -shift
        } else {
            ticks << shift
        };
        ((u128::from(ticks) * u128::from(mul)) >> 32) as u64
    };
    (tsc, system + ns(tsc - at), flags, ns)
}

/// What `Pause` does, around a nap: the guest's TSC and kvmclock both stand still, and agree.
#[test]
#[cfg(target_os = "linux")]
fn a_paused_guests_clocks_do_not_see_the_pause() {
    within_deadline(|| {
        let (vm, mut vcpu, ram) = real_mode(&CLOCK_GUEST);
        let recorder = Recorder {
            seen: Mutex::new(Vec::new()),
            kick: vcpu.kicker(),
        };
        assert_eq!(vcpu.run(&recorder).unwrap(), Exit::Kicked);
        let mut skipped = 0;
        // Twice: the offsets add up.
        for _ in 0..2 {
            let (tsc, clock, ..) = guest_clock(&ram);
            vm.hold_clock(true).unwrap();
            let from = hv::ticks();
            std::thread::sleep(PAUSED_FOR);
            let gap = hv::ticks() - from;
            vm.hold_clock(false).unwrap();
            skipped += gap;
            vcpu.skip_time(skipped).unwrap();
            assert_eq!(vcpu.run(&recorder).unwrap(), Exit::Kicked);
            let (tsc_after, clock_after, flags, ns) = guest_clock(&ram);
            let (by_tsc, by_clock) = (ns(tsc_after - tsc), clock_after - clock);
            eprintln!(
                "paused {} ns; the guest saw {by_tsc} ns by its TSC, {by_clock} ns by kvmclock, \
                 flags {flags:#x}",
                ns(gap)
            );
            assert!(ns(gap) >= PAUSED_FOR.as_nanos() as u64 * 9 / 10);
            assert!(by_tsc < SEEN_AT_MOST_NS && by_clock < SEEN_AT_MOST_NS);
            assert!(by_tsc.abs_diff(by_clock) < APART_AT_MOST_NS);
            assert_ne!(flags & PVCLOCK_GUEST_STOPPED, 0);
            // The guest clears it when its watchdogs have seen it.
        }
    });
}
