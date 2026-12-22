//! Putting the guest's IPv4 fragments back together. Every field is the guest's to choose, so the
//! datagrams in progress, their pieces, their bytes and their age are all bounded, and a datagram
//! whose pieces contradict each other is given up.

use std::collections::{BTreeMap, HashMap};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use crate::config::NetConfig;
use crate::frames::{FRAGMENT_UNIT, Fragment, MAX_IPV4_PAYLOAD};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    src: Ipv4Addr,
    dst: Ipv4Addr,
    protocol: u8,
    ident: u16,
}

struct Datagram {
    /// By offset; no two overlap.
    pieces: BTreeMap<usize, Vec<u8>>,
    held: usize,
    /// The length of the whole, known once the last fragment came.
    end: Option<usize>,
    started: Instant,
}

impl Datagram {
    /// False if the piece cannot belong to the same datagram as those held.
    fn accepts(&self, at: usize, len: usize, more: bool) -> bool {
        let until = at + len;
        let overlaps = self
            .pieces
            .range(..until)
            .next_back()
            .is_some_and(|(&start, piece)| start + piece.len() > at);
        let past_end = self.end.is_some_and(|end| until > end || !more);
        let short_end = !more
            && self
                .pieces
                .last_key_value()
                .is_some_and(|(&start, piece)| start + piece.len() > until);
        !(overlaps || past_end || short_end)
    }
}

pub struct Reassembler {
    datagrams: HashMap<Key, Datagram>,
    held: usize,
    max_datagrams: usize,
    max_bytes: usize,
    max_fragments: usize,
    timeout: Duration,
}

impl Reassembler {
    pub fn new(cfg: &NetConfig) -> Self {
        Self {
            datagrams: HashMap::new(),
            held: 0,
            max_datagrams: cfg.max_reassemblies,
            max_bytes: cfg.max_reassembly_bytes,
            max_fragments: cfg.max_fragments,
            timeout: cfg.reassembly_timeout,
        }
    }

    fn remove(&mut self, key: &Key) -> Option<Datagram> {
        let gone = self.datagrams.remove(key)?;
        self.held -= gone.held;
        Some(gone)
    }

    /// Forgets the datagram begun longest ago, other than `keep`.
    fn drop_oldest(&mut self, keep: &Key) -> bool {
        let oldest = self
            .datagrams
            .iter()
            .filter(|(key, _)| *key != keep)
            .min_by_key(|(_, datagram)| datagram.started)
            .map(|(key, _)| *key);
        oldest.and_then(|key| self.remove(&key)).is_some()
    }

    /// Takes one fragment; the whole payload once every byte of it is in.
    pub fn add(&mut self, now: Instant, fragment: &Fragment<'_>) -> Option<Vec<u8>> {
        let timeout = self.timeout;
        let held = &mut self.held;
        self.datagrams.retain(|_, datagram| {
            let fresh = now.duration_since(datagram.started) < timeout;
            if !fresh {
                *held -= datagram.held;
            }
            fresh
        });
        let (at, len) = (fragment.offset, fragment.data.len());
        // Every fragment but the last is a whole number of units.
        let malformed = len == 0 || (fragment.more && len % FRAGMENT_UNIT != 0);
        if malformed || at + len > MAX_IPV4_PAYLOAD || len > self.max_bytes {
            return None;
        }
        let key = Key {
            src: fragment.src,
            dst: fragment.dst,
            protocol: u8::from(fragment.protocol),
            ident: fragment.ident,
        };
        if let Some(datagram) = self.datagrams.get(&key) {
            if !datagram.accepts(at, len, fragment.more)
                || datagram.pieces.len() >= self.max_fragments
            {
                self.remove(&key);
                return None;
            }
        } else {
            while self.datagrams.len() >= self.max_datagrams {
                if !self.drop_oldest(&key) {
                    return None;
                }
            }
        }
        while self.held + len > self.max_bytes {
            if !self.drop_oldest(&key) {
                self.remove(&key);
                return None;
            }
        }
        let datagram = self.datagrams.entry(key).or_insert_with(|| Datagram {
            pieces: BTreeMap::new(),
            held: 0,
            end: None,
            started: now,
        });
        datagram.pieces.insert(at, fragment.data.to_vec());
        datagram.held += len;
        self.held += len;
        if !fragment.more {
            datagram.end = Some(at + len);
        }
        // Nothing overlaps and nothing lies past the end, so this many bytes leave no hole.
        if datagram.end != Some(datagram.held) {
            return None;
        }
        let whole = self.remove(&key)?;
        Some(whole.pieces.into_values().flatten().collect())
    }
}

#[cfg(test)]
mod tests {
    use smoltcp::wire::IpProtocol;

    use super::*;

    fn cfg() -> NetConfig {
        NetConfig {
            max_reassemblies: 2,
            max_reassembly_bytes: 64,
            max_fragments: 3,
            ..NetConfig::default()
        }
    }

    fn piece(ident: u16, offset: usize, more: bool, data: &[u8]) -> Fragment<'_> {
        Fragment {
            src: Ipv4Addr::new(10, 0, 2, 15),
            dst: Ipv4Addr::new(198, 51, 100, 7),
            protocol: IpProtocol::Udp,
            ident,
            offset,
            more,
            ttl: 64,
            data,
        }
    }

    const A: &[u8] = &[1; 8];
    const B: &[u8] = &[2; 8];

    #[test]
    fn pieces_in_any_order_make_the_whole_once() {
        let now = Instant::now();
        let mut all = Reassembler::new(&cfg());
        assert_eq!(all.add(now, &piece(1, 16, false, b"end")), None);
        assert_eq!(all.add(now, &piece(1, 0, true, A)), None);
        // Another identification, protocol or destination is another datagram.
        assert_eq!(all.add(now, &piece(2, 8, true, B)), None);
        let whole = all.add(now, &piece(1, 8, true, B)).unwrap();
        assert_eq!(whole, [A, B, b"end"].concat());
        assert_eq!(all.held, B.len());
        assert_eq!(all.datagrams.len(), 1);
    }

    #[test]
    fn a_contradiction_gives_the_datagram_up() {
        let now = Instant::now();
        for (first, second) in [
            // Overlap, exact repeat, a second end, data past the end, an end before data held.
            (piece(1, 0, true, &[0; 16]), piece(1, 8, true, B)),
            (piece(1, 0, true, A), piece(1, 0, true, A)),
            (piece(1, 16, false, A), piece(1, 32, false, A)),
            (piece(1, 16, false, A), piece(1, 32, true, A)),
            (piece(1, 32, true, A), piece(1, 16, false, A)),
        ] {
            let mut all = Reassembler::new(&cfg());
            assert_eq!(all.add(now, &first), None);
            assert_eq!(all.add(now, &second), None);
            assert!(all.datagrams.is_empty() && all.held == 0);
        }
    }

    #[test]
    fn a_fragment_no_datagram_could_hold_is_not_kept() {
        let now = Instant::now();
        let mut all = Reassembler::new(&cfg());
        for bad in [
            piece(1, 0, true, b"seven b"),
            piece(1, 0, true, b""),
            piece(1, MAX_IPV4_PAYLOAD - 7, false, A),
            piece(1, 0, true, &[0; 72]),
        ] {
            assert_eq!(all.add(now, &bad), None);
        }
        assert!(all.datagrams.is_empty());
    }

    #[test]
    fn number_pieces_bytes_and_age_are_bounded() {
        let now = Instant::now();
        let later = now + Duration::from_millis(1);
        let mut all = Reassembler::new(&cfg());
        for ident in 0..10 {
            all.add(now, &piece(ident, 0, true, A));
        }
        assert_eq!((all.datagrams.len(), all.held), (2, 16));

        let mut all = Reassembler::new(&cfg());
        for index in 0..4 {
            all.add(now, &piece(1, index * 8, true, A));
        }
        assert!(all.datagrams.is_empty() && all.held == 0);

        let mut all = Reassembler::new(&cfg());
        all.add(now, &piece(1, 0, true, &[0; 40]));
        all.add(later, &piece(2, 0, true, &[0; 40]));
        assert_eq!((all.datagrams.len(), all.held), (1, 40));
        // Alone over the limit: given up, not let past it.
        all.add(later, &piece(2, 40, true, &[0; 40]));
        assert_eq!((all.datagrams.len(), all.held), (0, 0));

        let mut all = Reassembler::new(&cfg());
        all.add(now, &piece(1, 0, true, A));
        let expired = now + cfg().reassembly_timeout;
        assert_eq!(all.add(expired, &piece(1, 8, false, B)), None);
        assert_eq!(all.held, B.len());
    }
}
