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

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Instant;

use smoltcp::wire::IpProtocol;

use crate::config::NetConfig;
use crate::frames::{self, Ingress};
use crate::policy::{DomainSet, FlowPolicy, Sinkhole};
use crate::reassembly::Reassembler;
use crate::sni::Sni;
use crate::{dhcp, dns, sni};

#[test]
fn frames_reassemble_from_any_order_and_any_damage_is_survived() {
    let cfg = NetConfig::default();
    run(1_500, |rng| {
        let src = SocketAddrV4::new(cfg.guest_ip, 1000);
        let dst = SocketAddrV4::new(cfg.gateway_ip, 2000);
        let payload = vec![rng.next() as u8; rng.below(9000)];
        let mut sent = frames::udp_frames(cfg.guest_mac, cfg.gateway_mac, src, dst, &payload, 7);
        for at in (1..sent.len()).rev() {
            sent.swap(at, rng.below(at + 1));
        }

        let now = Instant::now();
        let mut fragments = Reassembler::new(&cfg);
        let mut whole = None;
        for frame in &sent {
            match frames::classify(frame) {
                Ingress::Fragment(fragment) => whole = fragments.add(now, &fragment).or(whole),
                Ingress::Udp(datagram) => assert_eq!(datagram.payload, payload),
                other => panic!("{other:?}"),
            }
        }
        if let Some(whole) = whole {
            assert_eq!(whole[8..], payload[..]);
        } else {
            assert_eq!(sent.len(), 1);
        }

        // The same frames, damaged and repeated.
        for turn in 0..32 {
            let at = rng.below(sent.len());
            let frame = rng.mutate(&sent[at]);
            if let Ingress::Fragment(fragment) = frames::classify(&frame) {
                let at = now + Duration::from_secs(turn);
                if let Some(body) = fragments.add(at, &fragment) {
                    assert!(body.len() <= frames::MAX_IPV4_PAYLOAD);
                    let whole = frames::ipv4_frame(
                        cfg.guest_mac,
                        cfg.gateway_mac,
                        cfg.guest_ip,
                        cfg.gateway_ip,
                        IpProtocol::Udp,
                        &body,
                    );
                    frames::classify(&whole);
                }
            }
            frames::hop(&frame);
        }
    });
}

#[test]
fn names_from_any_query_hello_request_or_list_are_read_or_refused() {
    let cfg = NetConfig::default();
    let mut query = vec![0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    query.extend(b"\x03ads\x07example\x00\x00\x01\x00\x01");
    let hello = sni::tests::client_hello_for("ads.example");
    // A DHCP discover: the fixed part, the cookie, the message type, a parameter list and the end.
    let mut discover = vec![0u8; 240];
    discover[..4].copy_from_slice(&[1, 1, 6, 0]);
    discover[236..].copy_from_slice(&[99, 130, 83, 99]);
    discover.extend([53, 1, 1, 55, 3, 1, 3, 6, 50, 4, 10, 0, 2, 15, 255]);
    let list = "# a list\n0.0.0.0 ads.example b.example\n||c.example^\n*.d.example\n! no\n";
    let addresses = [Ipv4Addr::LOCALHOST; 64];
    run(5_000, |rng| {
        if let Some(query) = dns::parse_query(&rng.mutate(&query)) {
            let answer = dns::build_response(&query, dns::Answer::Addresses(&addresses), 60);
            assert!(answer.len() <= 512);
        }
        if let Sni::Name(name) = sni::client_hello_sni(&rng.mutate(&hello)) {
            assert!(!name.is_empty() && name.len() <= sni::MAX_NAME_LEN);
        }
        dhcp::reply(&rng.mutate(&discover), &cfg);
        let text = String::from_utf8_lossy(&rng.mutate(list.as_bytes())).into_owned();
        let mut blocked = DomainSet::default();
        blocked.extend_from_list(&text);
        let sinkhole = Sinkhole {
            blocked,
            ..Sinkhole::default()
        };
        sinkhole.dns(&text);
    });
}
