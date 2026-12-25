//! Seeded mutation fuzzing: a short, repeatable run in `cargo test`. For a long one, set
//! `PROTEUS_FUZZ` to a multiple of the case counts.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// A case that takes this long is a hang. Generous, for a loaded machine.
const HANG: Duration = Duration::from_secs(30);

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        // Never zero, which xorshift cannot leave.
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    pub fn bytes(&mut self, most: usize) -> Vec<u8> {
        (0..self.below(most + 1))
            .map(|_| self.next() as u8)
            .collect()
    }

    /// A number that parsers get wrong more often than others.
    pub fn number(&mut self, len: usize) -> u64 {
        match self.below(7) {
            0 => 0,
            1 => 1,
            2 => u64::MAX,
            3 => u64::from(u32::MAX) - self.next() % 8,
            4 => (len as u64 + self.next() % 3).wrapping_sub(1),
            5 => self.next() % 64,
            _ => self.next(),
        }
    }

    /// A few edits of a valid sample: fields overwritten, bytes flipped, cut, grown or repeated.
    pub fn mutate(&mut self, sample: &[u8]) -> Vec<u8> {
        let mut out = sample.to_vec();
        for _ in 0..=self.below(4) {
            let at = self.below(out.len() + 1);
            match self.below(8) {
                0..=3 => {
                    let width = [1, 2, 4, 8][self.below(4)];
                    let mut value = self.number(out.len()).to_le_bytes();
                    if self.below(2) == 0 {
                        value[..width].reverse();
                    }
                    let end = (at + width).min(out.len());
                    out[at..end].copy_from_slice(&value[..end - at]);
                }
                4 if at < out.len() => out[at] ^= 1 << self.below(8),
                5 => out.truncate(at),
                6 => {
                    let more = self.bytes(32);
                    out.splice(at..at, more);
                }
                _ => {
                    let end = at + self.below(out.len() - at + 1);
                    let piece = out[at..end].to_vec();
                    out.splice(at..at, piece);
                }
            }
        }
        out
    }
}

/// Runs `case` for `cases` seeds, saying which seed failed and stopping a run that hangs.
pub fn run(cases: u64, mut case: impl FnMut(&mut Rng)) {
    let times: u64 = std::env::var("PROTEUS_FUZZ")
        .ok()
        .and_then(|times| times.parse().ok())
        .unwrap_or(1);
    let (at, done) = (
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (watched, over) = (Arc::clone(&at), Arc::clone(&done));
    let watchdog = std::thread::spawn(move || {
        let mut before = u64::MAX;
        while !over.load(Ordering::SeqCst) {
            std::thread::park_timeout(HANG);
            let now = watched.load(Ordering::SeqCst);
            if now == before && !over.load(Ordering::SeqCst) {
                eprintln!("fuzz: seed {now} hangs");
                std::process::abort();
            }
            before = now;
        }
    });
    for seed in 0..cases.saturating_mul(times) {
        at.store(seed, Ordering::SeqCst);
        let run = std::panic::AssertUnwindSafe(|| case(&mut Rng::new(seed)));
        if let Err(panic) = std::panic::catch_unwind(run) {
            eprintln!("fuzz: seed {seed} failed");
            done.store(true, Ordering::SeqCst);
            std::panic::resume_unwind(panic);
        }
    }
    done.store(true, Ordering::SeqCst);
    watchdog.thread().unpark();
}

use std::io::{Seek, SeekFrom, Write};
use std::sync::Once;

use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use crate::disk::{Disk, Source, guard, sparse};
use crate::virtio::blk::{Block, DiskImage};
use crate::virtio::mmio::MmioTransport;
use crate::virtio::net::{Net, NetBackend, NetLink};
use crate::virtio::{DeviceError, VirtioDevice, console, gpu, gpu3d, input, snd, vsock};
use crate::{InterruptLine, MmioDevice};

const RAM: u64 = 1 << 20;
const WORKER_TURN: std::time::Duration = std::time::Duration::from_micros(200);
/// Where the buffers the descriptors mostly point at begin.
const DATA: u64 = 0x8_0000;
/// Each queue's rings: a descriptor table, then the available and used rings.
const RING_SPAN: u64 = 0x3000;
const INDIRECT: u64 = 0x6_0000;

struct Line;
impl InterruptLine for Line {
    fn set(&self, _level: bool) {}
}

/// Says back every frame it is sent, and sends one more than it has.
#[derive(Default)]
struct Echo(Option<NetLink>);
impl NetBackend for Echo {
    fn start(&mut self, link: NetLink) -> Result<(), DeviceError> {
        self.0 = Some(link);
        Ok(())
    }
    fn notify(&mut self) {
        if let Some(link) = &mut self.0 {
            let mut frame = Vec::new();
            while link.next_from_guest(&mut frame) && link.send_to_guest(&frame) {}
            link.send_to_guest(&[0; 60]);
            link.flush();
        }
    }
    fn stop(&mut self) {
        self.0 = None;
    }
}

struct Same;
impl vsock::Connection for Same {
    fn received(&mut self, bytes: &[u8]) -> Vec<u8> {
        bytes.repeat(2)
    }
}

struct Quiet;
impl snd::AudioSink for Quiet {
    fn start(&mut self) {}
    fn play(&mut self, _frames: &[u8]) {}
}
impl gpu::FrameSink for Quiet {
    fn present(&self, frame: &gpu::Frame<'_>) {
        assert_eq!(
            frame.pixels.len(),
            frame.width as usize * frame.height as usize * 4
        );
    }
}

/// A word the device under test is likely to make something of.
fn word(rng: &mut Rng, words: &[u32]) -> u32 {
    match rng.below(8) {
        0 => rng.next() as u32,
        1 => rng.number(4096) as u32,
        2..=4 => rng.below(5) as u32,
        _ => words[rng.below(words.len())],
    }
}

fn buffer_address(rng: &mut Rng) -> u64 {
    match rng.below(12) {
        0 => rng.number(RAM as usize),
        1 => RAM - rng.below(64) as u64,
        2 => rng.below(RAM as usize) as u64,
        _ => DATA + rng.below(0x4_0000) as u64,
    }
}

fn descriptors(rng: &mut Rng, mem: &GuestMemoryMmap, table: u64, size: u16) {
    for at in 0..u64::from(size) {
        let (mut addr, mut len) = (
            buffer_address(rng),
            match rng.below(10) {
                0 => rng.number(RAM as usize) as u32,
                1 => 0,
                2 => rng.below(0x1_0000) as u32,
                _ => [4, 8, 16, 24, 40, 44, 64, 512, 4096][rng.below(9)],
            },
        );
        // NEXT, WRITE and now and then INDIRECT.
        let mut flags = rng.below(4) as u16;
        if rng.below(12) == 0 {
            (addr, len, flags) = (INDIRECT, 16 * (1 + rng.below(8)) as u32, 4);
        }
        let next = match rng.below(20) {
            0 => rng.next() as u16,
            _ => ((at + 1) % u64::from(size)) as u16,
        };
        let mut raw = [0u8; 16];
        raw[..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..].copy_from_slice(&next.to_le_bytes());
        let _ = mem.write_slice(&raw, GuestAddress(table + 16 * at));
    }
}

/// Drives one device as a hostile guest would: rings and buffers of anything, and register writes
/// of anything between.
fn drive(rng: &mut Rng, device: Box<dyn VirtioDevice>, words: &[u32]) {
    let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), RAM as usize)]).unwrap();
    let sizes = device.queue_max_sizes().to_vec();
    let features = device.features() | 1 << 32;
    let transport = MmioTransport::new(device, mem.clone(), Arc::new(Line)).unwrap();
    let write = |register: u64, value: u32| transport.write(register, &value.to_le_bytes());

    // Buffers full of likely words, over and over.
    let data: Vec<u8> = (0..0x1000)
        .flat_map(|_| word(rng, words).to_le_bytes())
        .collect();
    for at in (DATA..DATA + 0x4_0000).step_by(data.len()) {
        mem.write_slice(&data, GuestAddress(at)).unwrap();
    }
    for _ in 0..1 + rng.below(2) {
        write(0x70, 0);
        write(0x70, 3);
        for half in 0..2 {
            write(0x24, half);
            write(0x20, (features >> (32 * half)) as u32);
        }
        write(0x70, 11);
        for (at, max) in sizes.iter().enumerate() {
            let size = (1u16 << rng.below(7)).min(*max);
            let table = 0x1000 + RING_SPAN * at as u64;
            descriptors(rng, &mem, table, size);
            descriptors(rng, &mem, INDIRECT, 8);
            // Available ring: flags, index, heads.
            let count = match rng.below(20) {
                0 => rng.next() as u16,
                _ => 1 + rng.below(usize::from(size)) as u16,
            };
            let mut ring = vec![0u16, count];
            ring.extend((0..size).map(|head| match rng.below(20) {
                0 => rng.next() as u16,
                1..=10 => head,
                _ => rng.below(usize::from(size)) as u16,
            }));
            let ring: Vec<u8> = ring.iter().flat_map(|w| w.to_le_bytes()).collect();
            let _ = mem.write_slice(&ring, GuestAddress(table + 0x1000));
            write(0x30, at as u32);
            write(0x38, u32::from(size));
            for (register, address) in [
                (0x80, table),
                (0x90, table + 0x1000),
                (0xa0, table + 0x2000),
            ] {
                let address = match rng.below(60) {
                    0 => rng.number(RAM as usize),
                    _ => address,
                };
                write(register, address as u32);
                write(register + 4, (address >> 32) as u32);
            }
            write(0x44, u32::from(rng.below(20) != 0));
        }
        write(0x70, 15);
        for _ in 0..rng.below(12) {
            match rng.below(10) {
                0 => write(4 * rng.below(70) as u64, word(rng, words)),
                1 => transport.write(0x100 + rng.below(16) as u64, &rng.bytes(8)),
                2 => transport.read(rng.number(0x200) % 0x1000, &mut [0; 8][..1 << rng.below(4)]),
                _ => write(0x50, rng.below(sizes.len() + 1) as u32),
            }
        }
        // Some devices drop what they were told of when a reset follows at once.
        std::thread::sleep(WORKER_TURN);
        write(0x64, 3);
    }
}

/// A panic on a device's own thread does not fail the test by itself.
fn watch_workers() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let usual = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            usual(panic);
            let thread = std::thread::current();
            let name = thread.name().unwrap_or_default();
            if !name.contains("::") && name != "main" {
                eprintln!("fuzz: a device thread panicked");
                std::process::abort();
            }
        }));
    });
}

fn fuzz_device(cases: u64, words: &[u32], mut device: impl FnMut() -> Box<dyn VirtioDevice>) {
    watch_workers();
    run(cases, |rng| drive(rng, device(), words));
}

#[test]
fn blk_and_balloon_survive_any_ring() {
    fuzz_device(120, &[0, 1, 4, 8, 11, 13, 127, 128], || {
        let mut disk = Disk::default();
        disk.push(64 << 10, Source::Memory(vec![7; 64 << 10]));
        disk.push(64 << 10, Source::Fill([0; 4]));
        Box::new(Block::new(DiskImage::from_disk(disk, false, "fuzz")))
    });
    #[cfg(unix)]
    fuzz_device(60, &[0, 4096, DATA as u32], || {
        Box::new(crate::virtio::balloon::Balloon::new())
    });
}

#[test]
fn net_console_and_vsock_survive_any_ring() {
    fuzz_device(150, &[0, 12, 1514], || {
        Box::new(Net::new(Echo::default(), [2; 6]))
    });
    fuzz_device(100, &[0, 1, 3, 6, 0x0001_0000, 0x0001_0003], || {
        let sinks: Vec<Option<console::PortSink>> = vec![Some(Box::new(std::io::sink())), None];
        let (console, handle) = console::Console::new(sinks);
        handle.send(0, b"to the guest");
        Box::new(console)
    });
    // Host CID, the port listened on, stream type and the operations.
    let words = [
        2,
        3,
        0,
        5000,
        0x0001_0001,
        0x0002_0001,
        0x0003_0001,
        0x0004_0001,
        0x0005_0001,
        0x0006_0001,
        65536,
    ];
    fuzz_device(100, &words, || {
        let mut sockets = vsock::Vsock::new(3);
        sockets.listen(5000, Box::new(|| Box::new(Same)));
        Box::new(sockets)
    });
}

#[test]
fn gpu_sound_and_input_survive_any_ring() {
    let mode = gpu::DisplayMode {
        width: 64,
        height: 64,
        refresh_hz: 60,
        red_first: false,
    };
    let commands = [
        0x100, 0x101, 0x102, 0x103, 0x104, 0x105, 0x106, 0x107, 0x10a, 16, 64, 8192, 16384,
    ];
    fuzz_device(60, &commands, || {
        Box::new(gpu::Gpu::with_sink(mode, Arc::new(Quiet)))
    });
    let commands = [1, 0x100, 0x101, 0x102, 0x103, 0x104, 0x105, 0x200, 32];
    // Few: a period that is answered is paced in real time.
    fuzz_device(2, &commands, || Box::new(snd::Sound::new(Box::new(Quiet))));
    fuzz_device(60, &[1, 2, 3, 0x11, 0x12], || {
        let description = input::InputDescription {
            name: "fuzz".into(),
            serial: "0".into(),
            events: vec![(1, vec![330]), (3, vec![u16::MAX])],
            ..Default::default()
        };
        Box::new(input::Input::new(description).0)
    });
}

fn temp(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("proteus-fuzz-{name}-{}", std::process::id()))
}

#[test]
fn sparse_images_of_any_shape_are_read_or_refused() {
    let mut image = 0xed26_ff3au32.to_le_bytes().to_vec();
    for half in [1u16, 0, 28, 12] {
        image.extend(half.to_le_bytes());
    }
    for word in [4096u32, 4, 3, 0] {
        image.extend(word.to_le_bytes());
    }
    for (kind, blocks, payload) in [(0xcac1u16, 1u32, 4096usize), (0xcac2, 2, 4), (0xcac3, 1, 0)] {
        image.extend(kind.to_le_bytes());
        image.extend(0u16.to_le_bytes());
        image.extend(blocks.to_le_bytes());
        image.extend((12 + payload as u32).to_le_bytes());
        image.extend(vec![9; payload]);
    }
    let path = temp("sparse");
    let mut file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    run(1_000, |rng| {
        let mutated = rng.mutate(&image);
        file.set_len(0).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(&mutated).unwrap();
        let mut disk = Disk::default();
        let _ = sparse::append(&mut disk, file.try_clone().unwrap());
    });
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_grow_journal_left_in_any_state_is_recovered_or_refused() {
    let (image, side) = (temp("image"), temp("side"));
    // The numbers of the blocks held are the guest's own, so only the end of the journal is changed:
    // how many it says it holds, the mark that it was committed, and how long the file is.
    // One block held, its number, how many, and the mark that says it was committed.
    let mut journal = vec![5; 4096];
    journal.extend(1u64.to_le_bytes());
    journal.extend(1u64.to_le_bytes());
    journal.extend(b"PGROWOK1");
    run(300, |rng| {
        let left = rng.mutate(&journal);
        std::fs::write(&image, [1; 16384]).unwrap();
        std::fs::write(&side, left).unwrap();
        let _ = guard::recover(&image, &side);
    });
    let _ = std::fs::remove_file(image);
    let _ = std::fs::remove_file(side);
}

/// A renderer and a window that agree to everything, so that the device's own checks are what is
/// left.
struct Yes;
#[repr(align(4096))]
struct Page(#[allow(dead_code)] [u8; 4096]);
static PAGE: Page = Page([0; 4096]);

impl gpu3d::Renderer for Yes {
    fn capset_info(&self, index: u32) -> Option<(u32, u32, u32)> {
        (index < 3).then_some((index, 1, 16))
    }
    fn capset(&self, _id: u32, _version: u32) -> Result<Vec<u8>, String> {
        Ok(vec![0; 16])
    }
    fn context_create(&mut self, _: u32, _: u32, _: &[u8]) -> Result<(), String> {
        Ok(())
    }
    fn context_destroy(&mut self, _: u32) -> Result<(), String> {
        Ok(())
    }
    fn context_attach(&mut self, _: u32, _: u32) -> Result<(), String> {
        Ok(())
    }
    fn context_detach(&mut self, _: u32, _: u32) -> Result<(), String> {
        Ok(())
    }
    fn resource_create_3d(&mut self, _: u32, _: gpu3d::Create3d) -> Result<(), String> {
        Ok(())
    }
    fn attach_backing(&mut self, _: u32, _: Vec<gpu3d::HostRange>) -> Result<(), String> {
        Ok(())
    }
    fn detach_backing(&mut self, _: u32) -> Result<(), String> {
        Ok(())
    }
    fn resource_unref(&mut self, _: u32) -> Result<(), String> {
        Ok(())
    }
    fn transfer_write(&mut self, _: gpu3d::Transfer) -> Result<(), String> {
        Ok(())
    }
    fn transfer_read(&mut self, _: gpu3d::Transfer, _: Option<&mut [u8]>) -> Result<(), String> {
        Ok(())
    }
    fn submit(&mut self, _: u32, _: &mut [u8], _: &[u64]) -> Result<(), String> {
        Ok(())
    }
    fn create_blob(
        &mut self,
        _: gpu3d::Blob,
        _: Option<Vec<gpu3d::HostRange>>,
    ) -> Result<(), String> {
        Ok(())
    }
    fn map_blob(&mut self, _: u32) -> Result<gpu3d::Mapping, String> {
        Ok(gpu3d::Mapping {
            host: std::ptr::NonNull::from(&PAGE).cast(),
            len: 4096,
            map_info: 0,
        })
    }
    fn unmap_blob(&mut self, _: u32) -> Result<(), String> {
        Ok(())
    }
    fn create_fence(&mut self, _: gpu3d::Fence) -> Result<(), String> {
        Ok(())
    }
}

impl gpu3d::BlobMapper for Yes {
    unsafe fn map(&self, _: u64, _: std::ptr::NonNull<u8>, _: u64) -> Result<(), String> {
        Ok(())
    }
    fn unmap(&self, _: u64, _: u64) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn gpu_3d_commands_of_any_shape_are_answered() {
    let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), RAM as usize)]).unwrap();
    // Every command, and the sizes and counts around its limits.
    let words = [1, 2, 4, 64, 1024, 4096, 8192, 8193, 16384, 1 << 24, 1 << 28];
    run(300, |rng| {
        let mut gpu = gpu3d::Gpu3d::new(Box::new(Yes), Arc::new(Yes), 1 << 20, 4096);
        for _ in 0..64 {
            let header = gpu3d::Header {
                kind: match rng.below(2) {
                    0 => 0x100 + rng.below(16) as u32,
                    _ => 0x200 + rng.below(16) as u32,
                },
                ctx: rng.below(4) as u32,
                ..Default::default()
            };
            let body: Vec<u8> = (0..rng.below(24))
                .flat_map(|_| word(rng, &words).to_le_bytes())
                .collect();
            let _ = gpu.execute(&mem, &header, &mut &body[..]);
            if gpu.frame_due() && gpu.due_size().is_some_and(|(w, h)| w * h < 1 << 16) {
                let _ = gpu.read_back();
            }
            gpu.skip_due();
        }
    });
}
