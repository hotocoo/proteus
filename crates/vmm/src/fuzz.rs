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
