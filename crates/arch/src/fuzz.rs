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

use crate::android::{bootimg, cpio, lz4};
use crate::bootconfig;

#[test]
fn boot_images_give_only_ranges_inside_the_file() {
    let mut boot = vec![0; bootimg::VENDOR_HEADER_LEN];
    boot[..8].copy_from_slice(b"ANDROID!");
    boot[8..12].copy_from_slice(&5000u32.to_le_bytes());
    boot[12..16].copy_from_slice(&600u32.to_le_bytes());
    boot[40..44].copy_from_slice(&4u32.to_le_bytes());
    let mut vendor = vec![0; bootimg::VENDOR_HEADER_LEN];
    vendor[..8].copy_from_slice(b"VNDRBOOT");
    for (at, word) in [
        (8, 4u32),
        (12, 4096),
        (24, 900),
        (2096, 2128),
        (2100, 80),
        (2112, 108),
        (2124, 60),
    ] {
        vendor[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
    run(20_000, |rng| {
        let len = rng.number(20_000);
        if let Ok(range) = bootimg::boot_ramdisk(&rng.mutate(&boot), len) {
            assert!(range.start <= range.end && range.end <= len);
        }
        if let Ok(found) = bootimg::vendor_boot(&rng.mutate(&vendor), len) {
            for range in [found.ramdisk, found.bootconfig] {
                assert!(range.start <= range.end && range.end <= len);
            }
        }
    });
}

#[test]
fn ramdisks_that_are_cut_or_changed_are_read_or_refused() {
    let mut archive = cpio::Archive::default();
    archive
        .dir("etc")
        .file("etc/fstab", b"a line of it, a line of it");
    let archive = archive.finish();
    let frame = lz4::stored(&archive);
    // A block with a match, which the writer never makes.
    let matched = [
        &[0x02, 0x21, 0x4c, 0x18, 8, 0, 0, 0][..],
        &[0x4f, b'a', b'b', b'c', b'd', 4, 0, 9],
    ]
    .concat();
    run(3_000, |rng| {
        let data = rng.bytes(2000);
        assert_eq!(lz4::decompress(&lz4::stored(&data)), Some(data.clone()));
        let mut built = cpio::Archive::default();
        built.file("f", &data);
        assert_eq!(cpio::find(&built.finish(), "f"), Some(&data[..]));
        for sample in [&frame, &matched] {
            if let Some(out) = lz4::decompress(&rng.mutate(sample)) {
                cpio::find(&out, "etc/fstab");
            }
        }
        cpio::find(&rng.mutate(&archive), "etc/fstab");
    });
}

#[test]
fn bootconfig_of_any_text_is_made_or_refused() {
    run(3_000, |rng| {
        let mut text = || String::from_utf8_lossy(&rng.mutate(b"androidboot.a-b_c")).into_owned();
        let params = [(text(), text()), (text(), text())];
        if let Ok(trailer) = bootconfig::trailer(&params, rng.below(64)) {
            assert!(trailer.ends_with(b"#BOOTCONFIG\n"));
        }
    });
}

#[test]
fn kernels_of_any_shape_are_loaded_or_refused() {
    use std::io::Cursor;
    use vm_memory::{GuestAddress, GuestMemoryMmap};

    const RAM: usize = 2 << 20;
    let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), RAM)]).unwrap();
    let put = |image: &mut Vec<u8>, at: usize, bytes: &[u8]| {
        image[at..at + bytes.len()].copy_from_slice(bytes);
    };
    let mut bzimage = vec![0u8; 8192];
    put(&mut bzimage, 0x1f1, &[1]);
    put(&mut bzimage, 0x201, &[0x66]);
    put(&mut bzimage, 0x202, b"HdrS");
    put(&mut bzimage, 0x206, &[0x0f, 2]);
    put(&mut bzimage, 0x236, &[1]);
    let mut elf = vec![0u8; 8192];
    put(&mut elf, 0, b"\x7fELF\x02");
    put(&mut elf, 0x20, &64u64.to_le_bytes());
    put(&mut elf, 0x36, &[56, 0, 1]);
    put(&mut elf, 64, &[1]);
    for (at, value) in [
        (0x48, 4096u64),
        (0x58, 0x10_0000),
        (0x60, 512),
        (0x68, 4096),
    ] {
        put(&mut elf, at, &value.to_le_bytes());
    }
    run(1_000, |rng| {
        for sample in [&bzimage, &elf] {
            let mut image = Cursor::new(rng.mutate(sample));
            let _ = crate::x86_64::boot::load_kernel(&mem, &mut image, RAM as u64);
        }
        #[cfg(target_arch = "aarch64")]
        {
            let mut arm = vec![0u8; 128];
            put(&mut arm, 56, b"ARM\x64");
            let _ = crate::aarch64::boot::load_kernel(&mem, &mut Cursor::new(rng.mutate(&arm)));
        }
    });
}
