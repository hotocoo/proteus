//! Pings on the unprivileged ICMP datagram socket of macOS and Linux.

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mio::net::UdpSocket;
use mio::{Interest, Registry, Token, Waker};

use super::{ECHO_REPLY, ECHO_REQUEST, HEADER_LEN, message, parse};

/// The unit an IPv4 header counts its own length in.
const IP_HEADER_WORD: usize = 4;
/// Room for replies to large pings; macOS gives an ICMP socket 8 KiB, and drops what is longer.
const RECEIVE_BUFFER_LEN: usize = 256 * 1024;

struct Pending {
    dst: Ipv4Addr,
    ident: u16,
    seq: u16,
    payload: Vec<u8>,
    sent: Instant,
}

/// The requests still waiting for a reply, oldest first.
struct Echoes {
    pending: VecDeque<Pending>,
    max: usize,
    timeout: Duration,
}

impl Echoes {
    fn expire(&mut self, now: Instant) {
        while let Some(oldest) = self.pending.front()
            && now.duration_since(oldest.sent) >= self.timeout
        {
            self.pending.pop_front();
        }
    }

    fn add(&mut self, echo: Pending) {
        self.expire(echo.sent);
        while self.pending.len() >= self.max {
            self.pending.pop_front();
        }
        self.pending.push_back(echo);
    }

    /// The guest's identifier for the request this reply answers, which is then forgotten. The
    /// identifier that went out does not count: Linux replaces it with one of its own.
    fn take(&mut self, now: Instant, from: Ipv4Addr, seq: u16, payload: &[u8]) -> Option<u16> {
        self.expire(now);
        let at = self
            .pending
            .iter()
            .position(|echo| echo.dst == from && echo.seq == seq && echo.payload == payload)?;
        self.pending.remove(at).map(|echo| echo.ident)
    }
}

pub struct Pinger {
    socket: UdpSocket,
    echoes: Echoes,
}

impl Pinger {
    /// `None` if this host gives an unprivileged process no ICMP socket (a Linux whose
    /// `net.ipv4.ping_group_range` leaves the user out). Replies are announced as `token`.
    pub fn open(
        max: usize,
        timeout: Duration,
        registry: &Registry,
        token: Token,
        _waker: &Arc<Waker>,
    ) -> io::Result<Option<Self>> {
        let Some(mut socket) = icmp_socket() else {
            return Ok(None);
        };
        crate::nat::allow_large_datagrams(&socket);
        crate::nat::set_buffer(&socket, libc::SO_RCVBUF, RECEIVE_BUFFER_LEN);
        registry.register(&mut socket, token, Interest::READABLE)?;
        Ok(Some(Self {
            socket,
            echoes: Echoes {
                pending: VecDeque::new(),
                max,
                timeout,
            },
        }))
    }

    /// A request the host cannot send right now is lost, as a ping may be.
    pub fn send(&mut self, now: Instant, dst: Ipv4Addr, ident: u16, seq: u16, payload: &[u8]) {
        let request = message(ECHO_REQUEST, ident, seq, payload);
        if self
            .socket
            .send_to(&request, SocketAddr::from((dst, 0)))
            .is_ok()
        {
            self.echoes.add(Pending {
                dst,
                ident,
                seq,
                payload: payload.to_vec(),
                sent: now,
            });
        }
    }

    /// The next reply to one of the guest's requests: its source, the guest's identifier, the
    /// sequence number and where in `buffer` the payload is. `None` once the socket has no more.
    pub fn receive(
        &mut self,
        now: Instant,
        buffer: &mut [u8],
    ) -> Option<(Ipv4Addr, u16, u16, Range<usize>)> {
        loop {
            let Ok((len, SocketAddr::V4(from))) = self.socket.recv_from(buffer) else {
                return None;
            };
            let at = ip_header_len(&buffer[..len]);
            let Some(reply) = parse(&buffer[at..len]).filter(|reply| reply.kind == ECHO_REPLY)
            else {
                continue;
            };
            let seq = reply.seq;
            if let Some(ident) = self.echoes.take(now, *from.ip(), seq, reply.payload) {
                return Some((*from.ip(), ident, seq, at + HEADER_LEN..len));
            }
        }
    }
}

/// macOS hands the IP header over with the message, Linux does not. No ICMP type starts with the
/// nibble of IP version 4.
fn ip_header_len(bytes: &[u8]) -> usize {
    match bytes.first() {
        // The low nibble is the header's length in words.
        Some(first) if first >> 4 == 4 => {
            (usize::from(first & 0xf) * IP_HEADER_WORD).min(bytes.len())
        }
        _ => 0,
    }
}

fn icmp_socket() -> Option<UdpSocket> {
    use std::os::fd::{FromRawFd, OwnedFd};
    // SAFETY: `socket` takes no pointers.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_ICMP) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is a new open descriptor that nothing else owns.
    let socket = std::net::UdpSocket::from(unsafe { OwnedFd::from_raw_fd(fd) });
    socket.set_nonblocking(true).ok()?;
    Some(UdpSocket::from_std(socket))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 7);
    const OTHER: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 8);
    const LIFETIME: Duration = Duration::from_secs(10);

    fn echoes(max: usize) -> Echoes {
        Echoes {
            pending: VecDeque::new(),
            max,
            timeout: LIFETIME,
        }
    }

    fn pending(ident: u16, seq: u16, sent: Instant) -> Pending {
        Pending {
            dst: HOST,
            ident,
            seq,
            payload: b"data".to_vec(),
            sent,
        }
    }

    #[test]
    fn only_the_reply_to_a_request_gets_the_guests_identifier_and_only_once() {
        let now = Instant::now();
        let mut echoes = echoes(4);
        echoes.add(pending(7, 1, now));
        assert_eq!(echoes.take(now, OTHER, 1, b"data"), None);
        assert_eq!(echoes.take(now, HOST, 2, b"data"), None);
        assert_eq!(echoes.take(now, HOST, 1, b"other"), None);
        assert_eq!(echoes.take(now, HOST, 1, b"data"), Some(7));
        assert_eq!(echoes.take(now, HOST, 1, b"data"), None);
    }

    #[test]
    fn requests_are_bounded_in_number_and_age() {
        let now = Instant::now();
        let mut echoes = echoes(2);
        for seq in 0..5 {
            echoes.add(pending(7, seq, now));
        }
        assert_eq!(echoes.pending.len(), 2);
        assert_eq!(echoes.take(now, HOST, 0, b"data"), None);
        assert_eq!(echoes.take(now + LIFETIME, HOST, 4, b"data"), None);
        assert!(echoes.pending.is_empty());
    }

    #[test]
    fn an_ip_header_before_the_message_is_skipped_and_never_overruns() {
        let mut with_header = vec![0x45; 20];
        with_header.extend_from_slice(&message(ECHO_REPLY, 1, 2, b""));
        assert_eq!(ip_header_len(&with_header), 20);
        assert_eq!(ip_header_len(&message(ECHO_REPLY, 1, 2, b"")), 0);
        assert_eq!(ip_header_len(&[0x4f, 0]), 2);
        assert_eq!(ip_header_len(&[]), 0);
    }
}
