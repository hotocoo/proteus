//! Pings on the unprivileged ICMP datagram socket of macOS and Linux.

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mio::net::UdpSocket;
use mio::{Interest, Registry, Token, Waker};

use super::{
    ECHO_REPLY, ECHO_REQUEST, HEADER_LEN, Incoming, MTU_AT, Outgoing, Quote, REST_AT, Report,
    message, parse,
};

/// The shortest IPv4 header, and what of the transport header an error must quote.
const MIN_IP_HEADER_LEN: usize = 20;
const QUOTED_LEN: usize = 8;
/// Where the fields read from a quoted packet are: in its IP header and in its UDP header.
const IDENT_AT: usize = 4;
const SEQ_AT: usize = 6;
const IP_PROTOCOL_AT: usize = 9;
const IP_DST_AT: usize = 16;
const UDP_PORT_AT: usize = 0;
const UDP_DST_PORT_AT: usize = 2;

/// The unit an IPv4 header counts its own length in.
const IP_HEADER_WORD: usize = 4;
/// Room for replies to large pings; macOS gives an ICMP socket 8 KiB, and drops what is longer.
const RECEIVE_BUFFER_LEN: usize = 256 * 1024;

struct Pending {
    dst: Ipv4Addr,
    ident: u16,
    seq: u16,
    payload: Vec<u8>,
    quote: Quote,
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

    /// The quote of the request an error is about, which is then forgotten. `data` is what the
    /// router quoted past the echo header, often nothing, and it may go on past the payload with
    /// padding and extensions (RFC 4884). `ident` is `None` where the host sends
    /// an identifier of its own.
    fn take_failed(
        &mut self,
        now: Instant,
        dst: Ipv4Addr,
        ident: Option<u16>,
        seq: u16,
        data: &[u8],
    ) -> Option<Quote> {
        self.expire(now);
        let at = self.pending.iter().position(|echo| {
            echo.dst == dst
                && echo.seq == seq
                && ident.is_none_or(|ident| echo.ident == ident)
                && echo.payload.iter().zip(data).all(|(sent, got)| sent == got)
        })?;
        self.pending.remove(at).map(|echo| echo.quote)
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
        report_udp_errors(&socket);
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
    pub fn send(&mut self, now: Instant, echo: &Outgoing<'_>, quote: Quote) {
        let request = message(ECHO_REQUEST, echo.ident, echo.seq, echo.payload);
        let to = SocketAddr::from((echo.dst, 0));
        if self.socket.set_ttl(u32::from(echo.ttl)).is_err() {
            return;
        }
        // A Linux fails one send with the error an earlier packet met.
        if self.socket.send_to(&request, to).is_ok() || self.socket.send_to(&request, to).is_ok() {
            self.echoes.add(Pending {
                dst: echo.dst,
                ident: echo.ident,
                seq: echo.seq,
                payload: echo.payload.to_vec(),
                quote,
                sent: now,
            });
        }
    }

    /// The next reply or error for the guest. `None` once the socket has no more.
    pub fn receive(&mut self, now: Instant, buffer: &mut [u8]) -> Option<Incoming> {
        #[cfg(target_os = "linux")]
        while let Some(error) = queued_error(&self.socket, buffer) {
            // The quote starts at the echo header here.
            let data = &buffer[..error.len];
            if data.len() < HEADER_LEN {
                continue;
            }
            let seq = u16::from_be_bytes([data[SEQ_AT], data[SEQ_AT + 1]]);
            let dst = *error.dst.ip();
            if let Some(quote) = self
                .echoes
                .take_failed(now, dst, None, seq, &data[HEADER_LEN..])
            {
                return Some(Incoming::Echo {
                    router: error.router,
                    report: error.report,
                    quote,
                });
            }
        }
        loop {
            let Ok((len, SocketAddr::V4(from))) = self.socket.recv_from(buffer) else {
                return None;
            };
            let at = ip_header_len(&buffer[..len]);
            if let Some(reply) = parse(&buffer[at..len]).filter(|reply| reply.kind == ECHO_REPLY) {
                let seq = reply.seq;
                if let Some(ident) = self.echoes.take(now, *from.ip(), seq, reply.payload) {
                    return Some(Incoming::Reply {
                        from: *from.ip(),
                        ident,
                        seq,
                        payload: at + HEADER_LEN..len,
                    });
                }
            } else if let Some(error) = self.failed(now, *from.ip(), &buffer[at..len]) {
                return Some(error);
            }
        }
    }

    /// An error in an ICMP message, as macOS hands them to this socket: those about this
    /// program's pings and datagrams, and every other program's too.
    fn failed(&mut self, now: Instant, router: Ipv4Addr, bytes: &[u8]) -> Option<Incoming> {
        let failed = quoted(bytes)?;
        let word = |at: usize| u16::from_be_bytes([failed.transport[at], failed.transport[at + 1]]);
        match i32::from(failed.protocol) {
            libc::IPPROTO_UDP => Some(Incoming::Udp {
                router,
                report: failed.report,
                port: word(UDP_PORT_AT),
                dst: SocketAddrV4::new(failed.dst, word(UDP_DST_PORT_AT)),
            }),
            libc::IPPROTO_ICMP if failed.transport.first() == Some(&ECHO_REQUEST) => {
                let quote = self.echoes.take_failed(
                    now,
                    failed.dst,
                    Some(word(IDENT_AT)),
                    word(SEQ_AT),
                    &failed.transport[QUOTED_LEN..],
                )?;
                Some(Incoming::Echo {
                    router,
                    report: failed.report,
                    quote,
                })
            }
            _ => None,
        }
    }
}

struct Failed<'a> {
    report: Report,
    protocol: u8,
    dst: Ipv4Addr,
    /// What follows the quoted IP header, 8 bytes at least.
    transport: &'a [u8],
}

/// `None` unless `bytes` is a whole enough ICMP error of a kind the guest is told of.
fn quoted(bytes: &[u8]) -> Option<Failed<'_>> {
    let (header, inner) = bytes.split_at_checked(HEADER_LEN)?;
    let report = Report::new(
        header[0],
        header[1],
        // The MTU is the second half of the second word.
        u16::from_be_bytes([header[REST_AT + MTU_AT], header[REST_AT + MTU_AT + 1]]),
    )?;
    let len = ip_header_len(inner);
    if len < MIN_IP_HEADER_LEN || inner.len() < len + QUOTED_LEN {
        return None;
    }
    let dst: [u8; size_of::<Ipv4Addr>()] = inner[IP_DST_AT..][..size_of::<Ipv4Addr>()]
        .try_into()
        .ok()?;
    Some(Failed {
        report,
        protocol: inner[IP_PROTOCOL_AT],
        dst: Ipv4Addr::from(dst),
        transport: &inner[len..],
    })
}

/// Has a Linux keep the ICMP errors about what `socket` sends, which it would otherwise not tell
/// an unconnected socket of.
pub fn report_udp_errors(socket: &UdpSocket) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let on: libc::c_int = 1;
        // SAFETY: the descriptor is open, and `on` is a live `c_int` of the length given. If
        // refused, errors go unreported.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_RECVERR,
                (&raw const on).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = socket;
}

/// The next router's error about a datagram `socket` sent: who sent it, what it says and where
/// the datagram was going. A Linux keeps them on the socket; elsewhere there is never one here.
pub fn udp_error(socket: &UdpSocket) -> Option<(Ipv4Addr, Report, SocketAddrV4)> {
    #[cfg(target_os = "linux")]
    return queued_error(socket, &mut []).map(|error| (error.router, error.report, error.dst));
    #[cfg(not(target_os = "linux"))]
    {
        let _ = socket;
        None
    }
}

#[cfg(target_os = "linux")]
struct Queued {
    router: Ipv4Addr,
    report: Report,
    dst: SocketAddrV4,
    /// How much of the failed packet is in the buffer.
    len: usize,
}

/// Room for the control message with the error and the router's address, of `u64` for alignment.
#[cfg(target_os = "linux")]
const CONTROL_WORDS: usize = 64;

#[cfg(target_os = "linux")]
fn queued_error(socket: &UdpSocket, buffer: &mut [u8]) -> Option<Queued> {
    use std::os::fd::AsRawFd;
    let ipv4 = |at: libc::in_addr| Ipv4Addr::from(u32::from_be(at.s_addr));
    loop {
        // SAFETY: all of these are plain C data, for which zero is a value.
        let mut name: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
        let mut control = [0u64; CONTROL_WORDS];
        let mut data = libc::iovec {
            iov_base: buffer.as_mut_ptr().cast(),
            iov_len: buffer.len(),
        };
        header.msg_name = (&raw mut name).cast();
        header.msg_namelen = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        header.msg_iov = &raw mut data;
        header.msg_iovlen = 1;
        header.msg_control = control.as_mut_ptr().cast();
        header.msg_controllen = size_of_val(&control) as _;
        let flags = libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT;
        // SAFETY: every pointer in `header` is to a live local or `buffer`, of the length given.
        let len = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut header, flags) };
        // Negative once the queue is empty. Each call takes one entry, so this ends.
        let len = usize::try_from(len).ok()?;
        // SAFETY: the kernel wrote the control messages `header` describes into `control`; the
        // one of this level and type is a `sock_extended_err` followed by the router's address.
        let found = unsafe {
            let mut at = libc::CMSG_FIRSTHDR(&header);
            let mut found = None;
            while !at.is_null() {
                if (*at).cmsg_level == libc::IPPROTO_IP && (*at).cmsg_type == libc::IP_RECVERR {
                    let error = libc::CMSG_DATA(at).cast::<libc::sock_extended_err>();
                    let router = error.add(1).cast::<libc::sockaddr_in>().read_unaligned();
                    let error = error.read_unaligned();
                    if error.ee_origin == libc::SO_EE_ORIGIN_ICMP {
                        found = Report::new(error.ee_type, error.ee_code, error.ee_info as u16)
                            .map(|report| (ipv4(router.sin_addr), report));
                    }
                }
                at = libc::CMSG_NXTHDR(&header, at);
            }
            found
        };
        if let Some((router, report)) = found {
            return Some(Queued {
                router,
                report,
                dst: SocketAddrV4::new(ipv4(name.sin_addr), u16::from_be(name.sin_port)),
                len: len.min(buffer.len()),
            });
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
            quote: Quote::new(&[seq as u8], 0),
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

    #[test]
    fn an_error_is_matched_to_the_request_it_quotes_and_only_once() {
        let now = Instant::now();
        let mut echoes = echoes(4);
        echoes.add(pending(7, 1, now));
        assert!(echoes.take_failed(now, OTHER, Some(7), 1, b"").is_none());
        assert!(echoes.take_failed(now, HOST, Some(8), 1, b"").is_none());
        assert!(echoes.take_failed(now, HOST, Some(7), 2, b"").is_none());
        assert!(echoes.take_failed(now, HOST, Some(7), 1, b"dx").is_none());
        let quote = echoes.take_failed(now, HOST, Some(7), 1, b"da").unwrap();
        assert_eq!(quote.bytes(), [1]);
        echoes.add(pending(7, 1, now));
        // Padded past the payload, as some routers quote.
        assert!(
            echoes
                .take_failed(now, HOST, None, 1, b"data\0\0\x20")
                .is_some()
        );
        assert!(echoes.take_failed(now, HOST, None, 1, b"").is_none());
    }

    #[test]
    fn a_router_error_is_read_only_when_it_quotes_enough() {
        let mut error = vec![super::super::TIME_EXCEEDED, 0, 0, 0, 0, 0, 0, 0];
        let mut inner = [0u8; MIN_IP_HEADER_LEN + QUOTED_LEN];
        inner[0] = 0x45;
        inner[9] = 17;
        inner[16..20].copy_from_slice(&HOST.octets());
        inner[20..24].copy_from_slice(&[0x12, 0x34, 0x82, 0x9a]);
        error.extend_from_slice(&inner);
        let failed = quoted(&error).unwrap();
        assert_eq!((failed.protocol, failed.dst), (17, HOST));
        assert_eq!(failed.transport[..4], [0x12, 0x34, 0x82, 0x9a]);
        for cut in 0..error.len() {
            assert!(quoted(&error[..cut]).is_none(), "cut at {cut}");
        }
        error[0] = ECHO_REPLY;
        assert!(quoted(&error).is_none());
    }
}
