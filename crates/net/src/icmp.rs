//! Relaying the guest's pings: an echo request goes out on the real network the way the host lets a
//! program without privileges send one, and only what comes back is handed to the guest. So are
//! the ICMP errors the real network sends about the guest's pings and datagrams, where the host
//! lets the program learn of them.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::ops::Range;

use smoltcp::wire::{Icmpv4Message, Icmpv4Packet};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::{Pinger, report_udp_errors, udp_error};
#[cfg(windows)]
pub use windows::{Pinger, report_udp_errors, udp_error};

pub const ECHO_REQUEST: u8 = 8;
pub const ECHO_REPLY: u8 = 0;
/// Type, code, checksum, identifier and sequence number.
const HEADER_LEN: usize = 8;
/// Where the header's second word starts, and where the MTU is inside it.
const REST_AT: usize = 4;
const MTU_AT: usize = 2;
const WORD_LEN: usize = 4;

pub const UNREACHABLE: u8 = 3;
pub const TIME_EXCEEDED: u8 = 11;
/// Time exceeded in transit: the hop limit ran out.
pub const IN_TRANSIT: u8 = 0;
/// The unreachable code whose header carries the next hop's MTU.
const FRAGMENTATION_NEEDED: u8 = 4;
/// What an error quotes of the packet it is about: the longest IPv4 header and 8 bytes.
const MAX_QUOTE_LEN: usize = 60 + 8;
const QUOTED_PAYLOAD_LEN: usize = 8;

/// The start of a packet the guest sent, as an ICMP error about it carries it back.
#[derive(Clone, Copy, Debug)]
pub struct Quote {
    bytes: [u8; MAX_QUOTE_LEN],
    len: usize,
}

impl Quote {
    /// Of an IPv4 packet whose header is `header_len` bytes.
    pub fn new(packet: &[u8], header_len: usize) -> Self {
        let len = (header_len + QUOTED_PAYLOAD_LEN)
            .min(packet.len())
            .min(MAX_QUOTE_LEN);
        let mut bytes = [0; MAX_QUOTE_LEN];
        bytes[..len].copy_from_slice(&packet[..len]);
        Self { bytes, len }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// What an ICMP error says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub kind: u8,
    pub code: u8,
    /// The second word of the header: zero but for the MTU of "fragmentation needed".
    pub rest: [u8; WORD_LEN],
}

impl Report {
    /// `None` for the errors that are not passed on to the guest.
    pub fn new(kind: u8, code: u8, mtu: u16) -> Option<Self> {
        let mut rest = [0; WORD_LEN];
        if (kind, code) == (UNREACHABLE, FRAGMENTATION_NEEDED) {
            rest[MTU_AT..].copy_from_slice(&mtu.to_be_bytes());
        }
        matches!(kind, UNREACHABLE | TIME_EXCEEDED).then_some(Self { kind, code, rest })
    }

    /// The ICMP message about the quoted packet.
    pub fn message(&self, quote: &Quote) -> Vec<u8> {
        let mut bytes = vec![0u8; HEADER_LEN + quote.len];
        bytes[HEADER_LEN..].copy_from_slice(quote.bytes());
        bytes[REST_AT..HEADER_LEN].copy_from_slice(&self.rest);
        let mut packet = Icmpv4Packet::new_unchecked(&mut bytes[..]);
        packet.set_msg_type(Icmpv4Message::from(self.kind));
        packet.set_msg_code(self.code);
        packet.fill_checksum();
        bytes
    }
}

/// What the real network sent back.
#[derive(Debug)]
pub enum Incoming {
    /// An answer to one of the guest's pings: `payload` is where in the buffer it is.
    Reply {
        from: Ipv4Addr,
        ident: u16,
        seq: u16,
        payload: Range<usize>,
    },
    /// An error about one of the guest's pings.
    Echo {
        router: Ipv4Addr,
        report: Report,
        quote: Quote,
    },
    /// An error about a datagram this host sent to `dst` from `port`, which may be another
    /// program's.
    #[cfg_attr(any(windows, target_os = "linux"), allow(dead_code))]
    Udp {
        router: Ipv4Addr,
        report: Report,
        port: u16,
        dst: SocketAddrV4,
    },
}

/// An echo request to send on for the guest.
pub struct Outgoing<'a> {
    pub dst: Ipv4Addr,
    /// The hop limit it leaves this host with.
    pub ttl: u8,
    pub ident: u16,
    pub seq: u16,
    pub payload: &'a [u8],
}

/// An echo request or reply.
pub struct Message<'a> {
    pub kind: u8,
    pub ident: u16,
    pub seq: u16,
    pub payload: &'a [u8],
}

/// `None` for anything but a well formed echo request or reply.
pub fn parse(bytes: &[u8]) -> Option<Message<'_>> {
    if bytes.len() < HEADER_LEN {
        return None;
    }
    let packet = Icmpv4Packet::new_unchecked(bytes);
    let kind = u8::from(packet.msg_type());
    let echo = matches!(kind, ECHO_REQUEST | ECHO_REPLY) && packet.msg_code() == 0;
    (echo && packet.verify_checksum()).then(|| Message {
        kind,
        ident: packet.echo_ident(),
        seq: packet.echo_seq_no(),
        payload: &bytes[HEADER_LEN..],
    })
}

pub fn message(kind: u8, ident: u16, seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; HEADER_LEN + payload.len()];
    bytes[HEADER_LEN..].copy_from_slice(payload);
    let mut packet = Icmpv4Packet::new_unchecked(&mut bytes[..]);
    packet.set_msg_type(Icmpv4Message::from(kind));
    packet.set_msg_code(0);
    packet.set_echo_ident(ident);
    packet.set_echo_seq_no(seq);
    packet.fill_checksum();
    bytes
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use mio::{Events, Poll, Token, Waker};

    use super::*;

    #[test]
    fn a_damaged_or_short_message_is_not_an_echo() {
        let bytes = message(ECHO_REQUEST, 1, 2, b"abc");
        assert!(parse(&bytes).is_some_and(|m| (m.ident, m.seq, m.payload) == (1, 2, b"abc")));
        for cut in 0..bytes.len() {
            assert!(parse(&bytes[..cut]).is_none(), "cut at {cut}");
        }
        let mut damaged = bytes;
        damaged[HEADER_LEN] ^= 1;
        assert!(parse(&damaged).is_none());
    }

    #[test]
    fn an_error_quotes_the_header_and_eight_bytes_and_only_two_kinds_pass() {
        let packet: Vec<u8> = (0..40).collect();
        let report = Report::new(TIME_EXCEEDED, IN_TRANSIT, 1400).unwrap();
        let bytes = report.message(&Quote::new(&packet, 20));
        assert_eq!(bytes[..2], [TIME_EXCEEDED, IN_TRANSIT]);
        assert_eq!(bytes[4..HEADER_LEN], [0; 4]);
        assert_eq!(bytes[HEADER_LEN..], packet[..28]);
        assert!(Icmpv4Packet::new_unchecked(&bytes[..]).verify_checksum());
        let mtu = Report::new(UNREACHABLE, FRAGMENTATION_NEEDED, 1400).unwrap();
        assert_eq!(mtu.rest, [0, 0, 5, 120]);
        // A redirect would let the network steer the guest.
        assert_eq!(Report::new(5, 0, 0), None);
        assert_eq!(Quote::new(&packet[..22], 20).bytes().len(), 22);
    }

    #[test]
    fn a_ping_this_machine_sends_itself_is_answered_once_and_whole() {
        const WAKE: Token = Token(0);
        const REPLY: Token = Token(1);
        const WAIT_LIMIT: Duration = Duration::from_secs(10);
        let mut poll = Poll::new().unwrap();
        let waker = Arc::new(Waker::new(poll.registry(), WAKE).unwrap());
        let opened = Pinger::open(1, WAIT_LIMIT, poll.registry(), REPLY, &waker).unwrap();
        // A Linux may keep its ICMP sockets from this user.
        let Some(mut pinger) = opened else { return };
        let mut buffer = vec![0; usize::from(u16::MAX)];
        for payload in [&b""[..], b"data", &[7; 4000]] {
            let echo = Outgoing {
                dst: Ipv4Addr::LOCALHOST,
                ttl: 1,
                ident: 5,
                seq: 6,
                payload,
            };
            pinger.send(Instant::now(), &echo, Quote::new(&[], 0));
            let deadline = Instant::now() + WAIT_LIMIT;
            let mut events = Events::with_capacity(4);
            let reply = loop {
                // macOS also hands this socket the errors about other sockets' datagrams.
                match pinger.receive(Instant::now(), &mut buffer) {
                    Some(Incoming::Udp { .. }) => continue,
                    Some(reply) => break reply,
                    None => {}
                }
                assert!(Instant::now() < deadline, "no reply to {}", payload.len());
                poll.poll(&mut events, Some(WAIT_LIMIT)).unwrap();
            };
            let Incoming::Reply {
                from,
                ident,
                seq,
                payload: at,
            } = reply
            else {
                panic!("not a reply: {reply:?}");
            };
            assert_eq!((from, ident, seq), (Ipv4Addr::LOCALHOST, 5, 6));
            assert_eq!(&buffer[at], payload);
            while let Some(more) = pinger.receive(Instant::now(), &mut buffer) {
                assert!(matches!(more, Incoming::Udp { .. }), "twice: {more:?}");
            }
        }
    }
}
