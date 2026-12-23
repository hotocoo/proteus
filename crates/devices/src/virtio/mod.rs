//! virtio devices and their MMIO transport.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use virtio_bindings::virtio_mmio::{VIRTIO_MMIO_INT_CONFIG, VIRTIO_MMIO_INT_VRING};
pub use virtio_queue::Queue;
use virtio_queue::{QueueOwnedT, QueueT};
use vm_memory::GuestMemoryMmap;

use crate::{InterruptLine, copy};

/// Gives memory the guest freed back to the host; needs `madvise`.
#[cfg(unix)]
pub mod balloon;
pub mod blk;
pub mod console;
pub mod edid;
pub mod gpu;
pub mod gpu3d;
pub mod input;
pub mod mmio;
pub mod net;
pub mod snd;
pub mod vsock;

/// A shared-memory region a device exposes through the transport's SHM registers.
#[derive(Clone, Copy, Debug)]
pub struct ShmRegion {
    pub id: u8,
    pub gpa: u64,
    pub len: u64,
}

#[derive(Debug)]
pub enum DeviceError {
    Io(std::io::Error),
    AlreadyActive,
    MissingQueue,
    /// The host side of the device could not start.
    Backend(String),
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{}", copy::disk_open_failed(err)),
            Self::AlreadyActive => f.write_str(copy::DISK_ALREADY_ACTIVE),
            Self::MissingQueue => f.write_str(copy::DISK_NO_QUEUE),
            Self::Backend(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for DeviceError {}

impl From<std::io::Error> for DeviceError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Everything a device gets when the driver sets DRIVER_OK.
pub struct Activate {
    pub mem: GuestMemoryMmap,
    /// One per entry of `VirtioDevice::queue_max_sizes`, configured by the driver.
    pub queues: Vec<Queue>,
    pub irq: Arc<VirtioInterrupt>,
    /// Feature bits the driver accepted.
    pub features: u64,
}

/// Answers a read of `data.len()` bytes at `offset` in a device's configuration space laid out as
/// `config`; bytes past its end read as zero.
pub fn copy_config(config: &[u8], offset: u64, data: &mut [u8]) {
    for (at, byte) in (offset..).zip(data.iter_mut()) {
        *byte = usize::try_from(at)
            .ok()
            .and_then(|at| config.get(at))
            .copied()
            .unwrap_or(0);
    }
}

/// Lets the guest kick `queue` again once the device has emptied it. Returns whether a request
/// slipped in before that, which no kick will announce: the caller goes round again for it.
///
/// An available index the guest cannot have reached honestly is an error, not "go round again":
/// nothing can be popped then, and the worker would spin for good, deaf to a reset.
fn rearm(queue: &mut Queue, mem: &GuestMemoryMmap) -> Result<bool, virtio_queue::Error> {
    let more = queue.enable_notification(mem)?;
    if more {
        queue.iter(mem)?;
    }
    Ok(more)
}

pub trait VirtioDevice: Send {
    fn device_type(&self) -> u32;
    fn queue_max_sizes(&self) -> &[u16];
    /// Device-specific feature bits; the transport adds the ones it owns.
    fn features(&self) -> u64;
    fn read_config(&self, offset: u64, data: &mut [u8]);
    fn write_config(&mut self, offset: u64, data: &[u8]);
    fn shm_regions(&self) -> &[ShmRegion] {
        &[]
    }
    fn activate(&mut self, ctx: Activate) -> Result<(), DeviceError>;
    /// Runs on a vCPU thread. Must only wake the device's worker, never do I/O.
    fn queue_notify(&mut self, queue: u16);
    fn reset(&mut self);
}

/// The interrupt status register and the level-triggered line it drives.
///
/// The line is high exactly while a status bit is set, so an interrupt raised between the driver's
/// read and its acknowledgement is never lost. Both are updated under one lock for that reason.
pub struct VirtioInterrupt {
    status: Mutex<u32>,
    line: Arc<dyn InterruptLine>,
}

impl VirtioInterrupt {
    pub fn new(line: Arc<dyn InterruptLine>) -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(0),
            line,
        })
    }

    /// The device put buffers on a used ring.
    pub fn signal_used(&self) {
        self.raise(VIRTIO_MMIO_INT_VRING);
    }

    /// The device's configuration space changed.
    pub fn signal_config(&self) {
        self.raise(VIRTIO_MMIO_INT_CONFIG);
    }

    fn raise(&self, bits: u32) {
        let mut status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        *status |= bits;
        self.line.set(true);
    }

    fn status(&self) -> u32 {
        *self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until the driver has acknowledged the last interrupt, `limit` at most.
    fn wait_taken(&self, limit: Duration, poll: Duration) {
        let give_up = Instant::now() + limit;
        while self.status() & VIRTIO_MMIO_INT_VRING != 0 && Instant::now() < give_up {
            thread::sleep(poll);
        }
    }

    fn acknowledge(&self, bits: u32) {
        let mut status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        *status &= !bits;
        if *status == 0 {
            self.line.set(false);
        }
    }

    fn clear(&self) {
        self.acknowledge(u32::MAX);
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Mutex;

    use crate::InterruptLine;

    /// Records every level change of an interrupt line.
    #[derive(Default)]
    pub struct LineLog(pub Mutex<Vec<bool>>);

    impl LineLog {
        pub fn level(&self) -> Option<bool> {
            self.0.lock().unwrap().last().copied()
        }
    }

    impl InterruptLine for LineLog {
        fn set(&self, level: bool) {
            self.0.lock().unwrap().push(level);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::LineLog;
    use super::*;

    #[test]
    fn waiting_ends_as_the_driver_acknowledges_or_at_the_limit() {
        let irq = VirtioInterrupt::new(Arc::new(testing::LineLog::default()));
        let (long, poll) = (Duration::from_secs(60), Duration::from_millis(1));
        irq.wait_taken(long, poll);
        irq.signal_used();
        irq.wait_taken(poll, poll);
        assert_eq!(irq.status(), VIRTIO_MMIO_INT_VRING);
        let began = Instant::now();
        thread::scope(|scope| {
            scope.spawn(|| irq.wait_taken(long, poll));
            irq.acknowledge(VIRTIO_MMIO_INT_VRING);
        });
        assert!(began.elapsed() < long);
    }

    #[test]
    fn line_stays_high_until_every_status_bit_is_acknowledged() {
        let line = Arc::new(LineLog::default());
        let irq = VirtioInterrupt::new(line.clone());
        irq.signal_used();
        irq.signal_config();
        assert_eq!(irq.status(), VIRTIO_MMIO_INT_VRING | VIRTIO_MMIO_INT_CONFIG);
        assert_eq!(line.level(), Some(true));

        irq.acknowledge(VIRTIO_MMIO_INT_VRING);
        assert_eq!(irq.status(), VIRTIO_MMIO_INT_CONFIG);
        assert_eq!(line.level(), Some(true));

        irq.acknowledge(VIRTIO_MMIO_INT_CONFIG);
        assert_eq!(irq.status(), 0);
        assert_eq!(line.level(), Some(false));
    }

    #[test]
    fn interrupt_raised_after_acknowledge_raises_the_line_again() {
        let line = Arc::new(LineLog::default());
        let irq = VirtioInterrupt::new(line.clone());
        irq.signal_used();
        irq.acknowledge(VIRTIO_MMIO_INT_VRING);
        irq.signal_used();
        assert_eq!(*line.0.lock().unwrap(), [true, false, true]);
    }
}
