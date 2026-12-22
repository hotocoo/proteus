//! Relaying the guest's pings: an echo request goes out on the real network the way the host lets a
//! program without privileges send one, and only what comes back is handed to the guest.

use smoltcp::wire::{Icmpv4Message, Icmpv4Packet};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::Pinger;
#[cfg(windows)]
pub use windows::Pinger;

pub const ECHO_REQUEST: u8 = 8;
pub const ECHO_REPLY: u8 = 0;
/// Type, code, checksum, identifier and sequence number.
const HEADER_LEN: usize = 8;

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
            pinger.send(Instant::now(), Ipv4Addr::LOCALHOST, 5, 6, payload);
            let deadline = Instant::now() + WAIT_LIMIT;
            let mut events = Events::with_capacity(4);
            let (from, ident, seq, at) = loop {
                if let Some(reply) = pinger.receive(Instant::now(), &mut buffer) {
                    break reply;
                }
                assert!(Instant::now() < deadline, "no reply to {}", payload.len());
                poll.poll(&mut events, Some(WAIT_LIMIT)).unwrap();
            };
            assert_eq!((from, ident, seq), (Ipv4Addr::LOCALHOST, 5, 6));
            assert_eq!(&buffer[at], payload);
            assert!(pinger.receive(Instant::now(), &mut buffer).is_none());
        }
    }
}
