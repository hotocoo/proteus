//! The NAT itself: one thread that owns the guest link, a TCP/IP stack facing the guest, and the host
//! sockets that stand in for the guest on the real network.
//!
//! TCP: the guest's handshake is completed locally by the stack. The host connection is opened only
//! after the policy has seen the destination and, for TLS, the server name, so a rejected flow never
//! produces a packet on the host's network.
//! UDP: each guest source port gets one host socket; datagrams are forwarded both ways.

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4};
use std::ops::RangeInclusive;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use devices::virtio::DeviceError;
use devices::virtio::net::{MAX_FRAME_LEN, NetBackend, NetLink};
use mio::event::Event;
use mio::net::{TcpListener, TcpStream, UdpSocket};
use mio::{Events, Interest, Poll, Token, Waker};
use smoltcp::iface::{Config as StackConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{Socket, tcp};
use smoltcp::time::Instant as StackInstant;
use smoltcp::wire::{
    EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, IpListenEndpoint, IpProtocol,
};

use crate::config::{
    ADB_PORT_ATTEMPTS, AdbForward, HOST_ADDRS_REFRESH, KEEPALIVE_IDLE_SECS,
    KEEPALIVE_INTERVAL_SECS, KEEPALIVE_PROBES, LOOKUP_WAIT, MAX_ADB_FLOWS, MAX_SOCKET_ERRORS,
    NetConfig,
};
use crate::dns::{self, Answer};
use crate::frames::{self, Echo, Ingress, UdpDatagram};
use crate::icmp::{self, Incoming, Outgoing, Pinger, Quote, Report};
use crate::policy::{DNS_PORT, FlowPolicy, Proto, Verdict};
use crate::reassembly::Reassembler;
use crate::resolver::{Resolution, Resolver};
use crate::sni::{self, Sni};
use crate::{copy, dhcp};

const WAKE: Token = Token(0);
const ADB: Token = Token(1);
const PING: Token = Token(2);
const FIRST_DYNAMIC_TOKEN: usize = 3;
const EVENT_CAPACITY: usize = 256;
/// The hop limit a packet arrives with when it may go no further.
const LAST_HOP: u8 = 1;
const DHCP_SERVER_PORT: u16 = 67;
const DHCP_CLIENT_PORT: u16 = 68;
/// Largest UDP payload a host socket can hand back.
const MAX_DATAGRAM_LEN: usize = 65_535;
/// Source ports for connections the NAT opens toward the guest: the IANA dynamic range.
const EPHEMERAL_PORTS: RangeInclusive<u16> = 49_152..=65_535;

/// The frame queues between the guest link and the stack.
struct Wire {
    to_stack: VecDeque<Vec<u8>>,
    to_guest: VecDeque<Vec<u8>>,
    max_queued: usize,
    /// Buffers of frames already handed to the guest, reused for the next ones instead of a fresh
    /// allocation per frame; at most `max_queued` are kept.
    spare: Vec<Vec<u8>>,
}

impl Wire {
    /// An empty buffer, reused if one is spare.
    fn buffer(spare: &mut Vec<Vec<u8>>) -> Vec<u8> {
        let mut buffer = spare.pop().unwrap_or_default();
        buffer.clear();
        buffer
    }
}

struct WireRx(Vec<u8>);

impl RxToken for WireRx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct WireTx<'a>(&'a mut VecDeque<Vec<u8>>, &'a mut Vec<Vec<u8>>);

impl TxToken for WireTx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = Wire::buffer(self.1);
        frame.resize(len, 0);
        let result = f(&mut frame);
        self.0.push_back(frame);
        result
    }
}

impl Device for Wire {
    type RxToken<'a> = WireRx;
    type TxToken<'a> = WireTx<'a>;

    fn receive(&mut self, _now: StackInstant) -> Option<(WireRx, WireTx<'_>)> {
        // The stack may answer a received frame at once, so it only gets one while there is room.
        if self.to_guest.len() >= self.max_queued {
            return None;
        }
        let frame = self.to_stack.pop_front()?;
        Some((WireRx(frame), WireTx(&mut self.to_guest, &mut self.spare)))
    }

    fn transmit(&mut self, _now: StackInstant) -> Option<WireTx<'_>> {
        (self.to_guest.len() < self.max_queued)
            .then_some(WireTx(&mut self.to_guest, &mut self.spare))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = MAX_FRAME_LEN;
        capabilities
    }
}

enum Phase {
    /// The guest is connected to the stack; its first bytes decide whether a host connection is made.
    Sniffing {
        deadline: Instant,
        /// Later deadline once part of a TLS record is in.
        partial: Instant,
    },
    /// The host connection is being established.
    Connecting,
    Relaying,
}

struct TcpFlow {
    handle: SocketHandle,
    /// Where the guest is connecting to (for an adb flow, the guest's own endpoint).
    dst: SocketAddrV4,
    host: Option<TcpStream>,
    phase: Phase,
    host_readable: bool,
    host_writable: bool,
    /// The host finished sending and that end-of-stream was passed on to the guest.
    host_eof: bool,
    /// The guest finished sending and that end-of-stream was passed on to the host.
    guest_eof: bool,
    /// The host side reported end-of-stream or an error; noticed even while the guest side cannot
    /// take data yet.
    host_read_closed: bool,
    /// The host side ended with an error, not a clean close: the guest is sent a reset, once
    /// the bytes that came before the error have gone out to it.
    host_failed: bool,
    /// When bytes last moved in either direction (or the flow was created); drives the reaping of
    /// dead flows.
    last_active: Instant,
    /// Whether the guest's first bytes still have to be judged before any reach the host.
    late: Late,
}

/// A flow that sent nothing while it was sniffed (as when the server speaks first) is connected
/// unjudged; with names blocked, the guest's first bytes are still judged once they come, so a
/// client cannot get a blocked name through by waiting before its ClientHello.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Late {
    Judged,
    /// No bytes from the guest yet.
    Waiting,
    /// Part of a TLS record is in; the rest has until then.
    Partial(Instant),
}

/// How long a flow may go without moving bytes before it is reset.
fn flow_limit(cfg: &NetConfig, state: tcp::State, flow: &TcpFlow) -> Duration {
    if state == tcp::State::SynSent {
        cfg.handshake_timeout
    } else if flow.guest_eof || flow.host_eof {
        cfg.tcp_half_closed_timeout
    } else {
        cfg.tcp_idle_timeout
    }
}

/// A connection the guest has started but not finished opening.
struct Opening {
    handle: SocketHandle,
    key: (SocketAddrV4, SocketAddrV4),
    deadline: Instant,
}

struct UdpPeer {
    socket: UdpSocket,
    guest_port: u16,
    /// The port of `socket`, by which an ICMP error names it.
    host_port: u16,
    /// The hop limit last set on `socket`.
    ttl: Option<u8>,
    /// The latest datagram to each destination, for an ICMP error about it to quote.
    probes: VecDeque<(SocketAddr, Quote)>,
    last_used: Instant,
}

struct Lookup {
    query: dns::Query,
    guest_port: u16,
    /// The server address the guest asked; the answer comes back from it.
    server: SocketAddrV4,
}

struct Resolved {
    name: String,
    result: io::Result<Resolution>,
}

/// The host address that stands for `dst`. Only differs for the gateway when it aliases loopback.
fn host_addr(cfg: &NetConfig, dst: SocketAddrV4) -> SocketAddr {
    let aliased = cfg.host_loopback && *dst.ip() == cfg.gateway_ip;
    SocketAddr::from((
        if aliased {
            Ipv4Addr::LOCALHOST
        } else {
            *dst.ip()
        },
        dst.port(),
    ))
}

/// The guest may only reach the gateway address itself when that is switched on, and never a
/// loopback address directly: the gateway alias is the only way to the host's own services.
fn reachable(cfg: &NetConfig, dst: SocketAddrV4) -> bool {
    let ip = dst.ip();
    !(ip.is_broadcast() || ip.is_multicast() || ip.is_unspecified() || ip.is_loopback())
        && (cfg.host_loopback || (*ip != cfg.gateway_ip && !cfg.host_addrs.contains(ip)))
}

/// The first guess at the size of Windows' adapter list (the 15 KB its documentation advises),
/// and how often it is asked for again.
#[cfg(windows)]
const ADAPTERS_BUFFER_LEN: u32 = 15_000;
#[cfg(windows)]
const ADAPTERS_ATTEMPTS: u32 = 3;

/// The IPv4 addresses of the host's interfaces now, or `None` if they could not be read. Read
/// again every `HOST_ADDRS_REFRESH`, so an address the host gets later (a new Wi-Fi, a VPN) is
/// closed to the guest too.
fn host_ipv4s() -> Option<Vec<Ipv4Addr>> {
    #[cfg(unix)]
    {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: `getifaddrs` fills `list` with a list it allocates, freed below.
        if unsafe { libc::getifaddrs(&mut list) } != 0 {
            return None;
        }
        let mut found = Vec::new();
        let mut at = list;
        while !at.is_null() {
            // SAFETY: `at` is a node of the list `getifaddrs` returned, not yet freed; an
            // `AF_INET` address is a `sockaddr_in`.
            unsafe {
                let addr = (*at).ifa_addr;
                if !addr.is_null() && i32::from((*addr).sa_family) == libc::AF_INET {
                    let v4 = &*addr.cast::<libc::sockaddr_in>();
                    found.push(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr)));
                }
                at = (*at).ifa_next;
            }
        }
        // SAFETY: `list` came from `getifaddrs` and is not used after this.
        unsafe { libc::freeifaddrs(list) };
        Some(found)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
        };
        use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size = ADAPTERS_BUFFER_LEN;
        // Again with the size it asks for; the list can grow between the two calls.
        for _ in 0..ADAPTERS_ATTEMPTS {
            // Of `u64`, for the alignment the list needs.
            let mut buffer = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
            let list = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            // SAFETY: `list` has room for `size` bytes, which is what the call is told.
            let status = unsafe {
                GetAdaptersAddresses(u32::from(AF_INET), flags, std::ptr::null(), list, &mut size)
            };
            if status == ERROR_BUFFER_OVERFLOW {
                continue;
            }
            if status != ERROR_SUCCESS {
                return None;
            }
            let mut found = Vec::new();
            let mut adapter = list.cast_const();
            while !adapter.is_null() {
                // SAFETY: the call filled `buffer`, which is still alive, with a linked list of
                // adapters, each with a linked list of addresses; only `AF_INET` ones were asked
                // for, which are `SOCKADDR_IN`.
                unsafe {
                    let mut unicast = (*adapter).FirstUnicastAddress;
                    while !unicast.is_null() {
                        let v4 = &*(*unicast).Address.lpSockaddr.cast::<SOCKADDR_IN>();
                        found.push(Ipv4Addr::from(u32::from_be(v4.sin_addr.S_un.S_addr)));
                        unicast = (*unicast).Next;
                    }
                    adapter = (*adapter).Next;
                }
            }
            return Some(found);
        }
        None
    }
    #[cfg(not(any(unix, windows)))]
    Some(Vec::new())
}

fn v4(endpoint: IpEndpoint) -> SocketAddrV4 {
    let IpAddress::Ipv4(ip) = endpoint.addr;
    SocketAddrV4::new(ip, endpoint.port)
}

struct Worker {
    link: NetLink,
    cfg: NetConfig,
    /// When `cfg.host_addrs` was last read from the host.
    host_addrs_read: Instant,
    policy: Arc<dyn FlowPolicy>,
    stop: Arc<AtomicBool>,
    poll: Poll,
    stack: Interface,
    sockets: SocketSet<'static>,
    wire: Wire,
    flows: HashMap<Token, TcpFlow>,
    opening: Vec<Opening>,
    /// Sockets that were reset; they stay one more turn so the stack can send the reset.
    graveyard: Vec<SocketHandle>,
    udp: HashMap<Token, UdpPeer>,
    udp_by_guest_port: HashMap<u16, Token>,
    resolver: Arc<dyn Resolver>,
    waker: Arc<Waker>,
    /// Handed to every lookup thread, to send its result to `resolved`.
    lookup_done: Sender<Resolved>,
    resolved: Receiver<Resolved>,
    /// Names being looked up, each by a thread of its own, with the queries that wait for the
    /// answer and the deadline past which those are failed (see `expired_waiters`). A name stays
    /// until its lookup ends, so a guest retrying a hung one does not start another.
    waiting: HashMap<String, (Instant, Vec<Lookup>)>,
    /// The guest's fragmented datagrams being put together.
    fragments: Reassembler,
    /// The identification of the last packet fragmented toward the guest.
    fragment_ident: u16,
    adb: Option<TcpListener>,
    /// `None` where the host gives no ICMP socket: the stack then answers every ping itself.
    pinger: Option<Pinger>,
    next_token: usize,
    next_ephemeral: u16,
    /// Reused buffers for one guest frame and one host datagram.
    frame: Vec<u8>,
    datagram: Vec<u8>,
    /// The last turn ended with frames of the guest's still waiting.
    guest_pending: bool,
}

/// Raises this process's limit on open files to `wanted` if it is lower. macOS starts apps with
/// 256, fewer than the flows a guest may hold: past it every connection, and every file the rest
/// of the emulator opens, would fail.
#[cfg(unix)]
fn allow_open_files(wanted: usize) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid `rlimit` to fill in.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    let wanted = (wanted as libc::rlim_t).min(limit.rlim_max);
    if limit.rlim_cur < wanted {
        limit.rlim_cur = wanted;
        // SAFETY: `limit` is a valid `rlimit`. If refused, the old limit stands.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    }
}

/// macOS refuses to send a datagram past 9216 bytes until the socket's send buffer is raised.
pub(crate) fn allow_large_datagrams(socket: &UdpSocket) {
    #[cfg(unix)]
    set_buffer(socket, libc::SO_SNDBUF, MAX_DATAGRAM_LEN);
    #[cfg(not(unix))]
    let _ = socket;
}

#[cfg(unix)]
pub(crate) fn set_buffer(socket: &UdpSocket, option: libc::c_int, size: usize) {
    use std::os::fd::AsRawFd;
    let size = size as libc::c_int;
    // SAFETY: the descriptor is open, and `size` is a live `c_int` of the length given.
    // If refused, datagrams past the default stay unsendable.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw const size).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
}

/// Has the system ask now and then whether the other end of an idle connection is still there. The
/// guest cannot tell: its own questions are answered here. Without it, an app waiting for a push
/// after the network changed, or the computer slept, waits until `tcp_idle_timeout`.
fn keep_alive(stream: &TcpStream) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        #[cfg(target_os = "macos")]
        let idle = libc::TCP_KEEPALIVE;
        #[cfg(target_os = "linux")]
        let idle = libc::TCP_KEEPIDLE;
        for (level, option, value) in [
            (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
            (libc::IPPROTO_TCP, idle, KEEPALIVE_IDLE_SECS),
            (
                libc::IPPROTO_TCP,
                libc::TCP_KEEPINTVL,
                KEEPALIVE_INTERVAL_SECS,
            ),
            (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, KEEPALIVE_PROBES),
        ] {
            // SAFETY: the descriptor is open, and `value` is a live `c_int` of the length given.
            // If refused, the connection is as before.
            unsafe {
                libc::setsockopt(
                    stream.as_raw_fd(),
                    level,
                    option,
                    (&raw const value).cast(),
                    size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock;
        for (level, option, value) in [
            (WinSock::SOL_SOCKET, WinSock::SO_KEEPALIVE, 1),
            (
                WinSock::IPPROTO_TCP,
                WinSock::TCP_KEEPIDLE,
                KEEPALIVE_IDLE_SECS,
            ),
            (
                WinSock::IPPROTO_TCP,
                WinSock::TCP_KEEPINTVL,
                KEEPALIVE_INTERVAL_SECS,
            ),
            (WinSock::IPPROTO_TCP, WinSock::TCP_KEEPCNT, KEEPALIVE_PROBES),
        ] {
            // SAFETY: the socket is open, and `value` is a live `i32` of the length given. If
            // refused (before Windows 10 1709), the connection is as before.
            unsafe {
                WinSock::setsockopt(
                    stream.as_raw_socket() as WinSock::SOCKET,
                    level,
                    option,
                    (&raw const value).cast(),
                    size_of::<i32>() as i32,
                )
            };
        }
    }
}

/// Binds the loopback port `adb` connects to, moving up a little if the wanted one is taken.
fn bind_adb(wanted: u16) -> Option<TcpListener> {
    let found = (wanted..=wanted.saturating_add(ADB_PORT_ATTEMPTS)).find_map(|port| {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).ok()?;
        Some((port, listener))
    });
    match found {
        Some((port, listener)) if port == wanted => {
            log::info!("{}", copy::adb_listening(port));
            Some(listener)
        }
        Some((port, listener)) => {
            log::warn!("{}", copy::adb_port_moved(wanted, port));
            Some(listener)
        }
        None => {
            log::warn!("{}", copy::adb_unavailable(wanted));
            None
        }
    }
}

impl Worker {
    fn new(
        link: NetLink,
        cfg: NetConfig,
        policy: Arc<dyn FlowPolicy>,
        resolver: Arc<dyn Resolver>,
        poll: Poll,
        waker: Arc<Waker>,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let mut wire = Wire {
            to_stack: VecDeque::new(),
            to_guest: VecDeque::new(),
            max_queued: cfg.max_queued_frames,
            spare: Vec::new(),
        };
        let mut stack_config =
            StackConfig::new(HardwareAddress::Ethernet(EthernetAddress(cfg.gateway_mac)));
        // Only seeds the stack's initial sequence numbers toward the guest.
        stack_config.random_seed = RandomState::new().hash_one(cfg.gateway_mac);
        let mut stack = Interface::new(stack_config, &mut wire, StackInstant::now());
        let own = IpCidr::new(IpAddress::Ipv4(cfg.gateway_ip), cfg.prefix_len);
        stack.update_ip_addrs(|addrs| {
            // One address always fits.
            let _ = addrs.push(own);
        });
        // With a default route through itself, the stack accepts packets for every destination.
        stack.set_any_ip(true);
        stack
            .routes_mut()
            .add_default_ipv4_route(cfg.gateway_ip)
            .map_err(|_| io::Error::other(copy::ROUTE_TABLE_FULL))?;

        let (lookup_done, resolved) = mpsc::channel();
        let mut adb = cfg.adb.and_then(|forward| bind_adb(forward.host_port));
        let bound = adb.as_ref().and_then(|listener| listener.local_addr().ok());
        let bound = bound.map_or(0, |address| address.port());
        cfg.adb_bound.store(bound, Ordering::SeqCst);
        if let Some(listener) = &mut adb {
            poll.registry()
                .register(listener, ADB, Interest::READABLE)?;
        }
        let pinger = Pinger::open(
            cfg.max_pending_echoes,
            cfg.echo_timeout,
            poll.registry(),
            PING,
            &waker,
        )?;
        Ok(Self {
            link,
            host_addrs_read: Instant::now(),
            policy,
            stop,
            poll,
            stack,
            sockets: SocketSet::new(Vec::new()),
            wire,
            flows: HashMap::new(),
            opening: Vec::new(),
            graveyard: Vec::new(),
            udp: HashMap::new(),
            udp_by_guest_port: HashMap::new(),
            resolver,
            waker,
            lookup_done,
            resolved,
            waiting: HashMap::new(),
            fragments: Reassembler::new(&cfg),
            fragment_ident: 0,
            adb,
            pinger,
            next_token: FIRST_DYNAMIC_TOKEN,
            next_ephemeral: *EPHEMERAL_PORTS.start(),
            frame: Vec::with_capacity(MAX_FRAME_LEN),
            guest_pending: false,
            datagram: vec![0u8; MAX_DATAGRAM_LEN],
            cfg,
        })
    }

    fn token(&mut self) -> Token {
        let token = Token(self.next_token);
        self.next_token += 1;
        token
    }

    /// The next port not in use: a connection to `adbd` can outlive a whole round of the range.
    fn ephemeral_port(&mut self) -> u16 {
        loop {
            let port = self.next_ephemeral;
            self.next_ephemeral = if port == *EPHEMERAL_PORTS.end() {
                *EPHEMERAL_PORTS.start()
            } else {
                port + 1
            };
            // There are far fewer sockets than ports, so a free one comes up.
            let used = self.sockets.iter().any(|(_, socket)| {
                let Socket::Tcp(socket) = socket;
                socket.local_endpoint().is_some_and(|at| at.port == port)
            });
            if !used {
                return port;
            }
        }
    }

    fn new_socket(&self) -> tcp::Socket<'static> {
        let buffer = || tcp::SocketBuffer::new(vec![0u8; self.cfg.tcp_buffer_len]);
        let mut socket = tcp::Socket::new(buffer(), buffer());
        // The guest is a step away, so nothing is saved by holding a game's small messages back:
        // held, each waits for the guest's delayed acknowledgement of the one before (40 ms on
        // Linux). Nor is it made to wait for this end's.
        socket.set_nagle_enabled(false);
        socket.set_ack_delay(None);
        socket
    }

    fn udp_to_guest(&mut self, src: SocketAddrV4, guest_port: u16, payload: &[u8]) {
        let dst = SocketAddrV4::new(self.cfg.guest_ip, guest_port);
        let ident = self.next_ident();
        let frames = frames::udp_frames(
            self.cfg.gateway_mac,
            self.cfg.guest_mac,
            src,
            dst,
            payload,
            ident,
        );
        self.queue_all_to_guest(frames);
    }

    fn next_ident(&mut self) -> u16 {
        self.fragment_ident = self.fragment_ident.wrapping_add(1);
        self.fragment_ident
    }

    /// The fragments of one datagram: all of them or none, as a part is no use to the guest.
    fn queue_all_to_guest(&mut self, frames: Vec<Vec<u8>>) {
        if self.wire.to_guest.len() + frames.len() <= self.cfg.max_queued_frames {
            self.wire.to_guest.extend(frames);
        }
    }

    // ---- guest to host ----

    fn ingress(&mut self) {
        let mut frame = std::mem::take(&mut self.frame);
        // Bounded, so that a guest that sends without pause does not keep the turn from the rest.
        self.guest_pending = true;
        for _ in 0..self.cfg.max_queued_frames {
            if !self.link.next_from_guest(&mut frame) {
                self.guest_pending = false;
                break;
            }
            self.handle_guest_frame(&frame);
        }
        self.frame = frame;
    }

    /// Handles one frame the guest sent.
    fn handle_guest_frame(&mut self, frame: &[u8]) {
        match frames::classify(frame) {
            Ingress::Udp(datagram) => self.udp_from_guest(&datagram, frame),
            Ingress::TcpSyn { src, dst } => {
                if self.expired_syn(src, dst, frame) {
                    return;
                }
                self.expect_connection(src, dst);
                self.queue_to_stack(frame);
            }
            // The gateway is this emulator, so it answers for itself.
            Ingress::Echo(echo)
                if echo.dst != self.cfg.gateway_ip
                    && (self.pinger.is_some()
                        || frames::hop(frame).is_some_and(|(ttl, _)| ttl <= LAST_HOP)) =>
            {
                self.ping_from_guest(&echo, frame)
            }
            // Put together from fragments, and more than the stack's link takes.
            Ingress::Echo(echo) if frame.len() > MAX_FRAME_LEN && echo.src == self.cfg.guest_ip => {
                let reply = icmp::message(icmp::ECHO_REPLY, echo.ident, echo.seq, echo.payload);
                self.icmp_to_guest(echo.dst, &reply);
            }
            Ingress::Echo(_) | Ingress::Stack => self.queue_to_stack(frame),
            // Only the guest's own, so that no made-up source takes room from it. The whole
            // datagram then goes through the same checks as one that came in one frame.
            Ingress::Fragment(fragment) if fragment.src == self.cfg.guest_ip => {
                if let Some(body) = self.fragments.add(Instant::now(), &fragment) {
                    let mut whole = frames::ipv4_frame(
                        self.cfg.guest_mac,
                        self.cfg.gateway_mac,
                        fragment.src,
                        fragment.dst,
                        fragment.protocol,
                        &body,
                    );
                    frames::set_as_sent(&mut whole, fragment.ttl, fragment.ident);
                    self.handle_guest_frame(&whole);
                }
            }
            Ingress::Fragment(_) => {}
            Ingress::Drop => {}
        }
    }

    fn queue_to_stack(&mut self, frame: &[u8]) {
        // A reassembled message can be longer than the stack's link takes.
        if frame.len() <= MAX_FRAME_LEN && self.wire.to_stack.len() < self.cfg.max_queued_frames {
            let mut copied = Wire::buffer(&mut self.wire.spare);
            copied.extend_from_slice(frame);
            self.wire.to_stack.push_back(copied);
        }
    }

    /// Gives the stack a socket to accept the guest's connection with. Without one the stack answers
    /// the SYN with a reset, which is how refused destinations are refused.
    fn expect_connection(&mut self, src: SocketAddrV4, dst: SocketAddrV4) {
        let key = (src, dst);
        // A retransmitted SYN of a connection already accepted needs no second listener; a new
        // connection reusing a 4-tuple whose old socket is only waiting out TIME-WAIT does.
        let relayed = self.flows.values().any(|flow| {
            let socket = self.sockets.get::<tcp::Socket>(flow.handle);
            socket.remote_endpoint().map(v4) == Some(src)
                && socket.local_endpoint().map(v4) == Some(dst)
                && !matches!(socket.state(), tcp::State::TimeWait | tcp::State::Closed)
        });
        let known = relayed || self.opening.iter().any(|opening| opening.key == key);
        let full = self.flows.len() + self.opening.len() >= self.cfg.max_tcp_flows;
        if known || full || *src.ip() != self.cfg.guest_ip || !reachable(&self.cfg, dst) {
            return;
        }
        if self.policy.connect(dst, Proto::Tcp) == Verdict::Sinkhole {
            log::info!("{}", copy::sinkholed(copy::BLOCKED_CONNECT, &dst));
            return;
        }
        let mut socket = self.new_socket();
        let endpoint = IpListenEndpoint {
            addr: Some(IpAddress::Ipv4(*dst.ip())),
            port: dst.port(),
        };
        if socket.listen(endpoint).is_ok() {
            let handle = self.sockets.add(socket);
            let deadline = Instant::now() + self.cfg.handshake_timeout;
            self.opening.push(Opening {
                handle,
                key,
                deadline,
            });
        }
    }

    fn udp_from_guest(&mut self, datagram: &UdpDatagram<'_>, frame: &[u8]) {
        let gateway = self.cfg.gateway_ip;
        if datagram.dst.port() == DHCP_SERVER_PORT {
            if let Some(reply) = dhcp::reply(datagram.payload, &self.cfg) {
                let src = SocketAddrV4::new(gateway, DHCP_SERVER_PORT);
                let dst = SocketAddrV4::new(frames::BROADCAST_IP, DHCP_CLIENT_PORT);
                let frames = frames::udp_frames(
                    self.cfg.gateway_mac,
                    frames::BROADCAST_MAC,
                    src,
                    dst,
                    &reply,
                    self.next_ident(),
                );
                self.queue_all_to_guest(frames);
            }
            return;
        }
        if *datagram.src.ip() != self.cfg.guest_ip {
            return;
        }
        let Some((ttl, quote)) = frames::hop(frame) else {
            return;
        };
        // The gateway is where such a datagram ends; any other goes a hop further.
        let forwarded = *datagram.dst.ip() != gateway;
        let expired = forwarded && ttl <= LAST_HOP;
        // With a block list, DNS to any server is answered here: relaying it raw would let the guest
        // skip the check by asking a public resolver. Non-DNS traffic on port 53 is dropped then.
        let dns_wanted = *datagram.dst.ip() == gateway
            || (self.policy.inspects_dns() && reachable(&self.cfg, datagram.dst));
        if datagram.dst.port() == DNS_PORT && dns_wanted && !expired {
            self.dns_query(datagram.src.port(), datagram.dst, datagram.payload);
            return;
        }
        if !reachable(&self.cfg, datagram.dst)
            || self.policy.connect(datagram.dst, Proto::Udp) == Verdict::Sinkhole
        {
            return;
        }
        if expired {
            self.time_exceeded(&quote);
            return;
        }
        let ttl = if forwarded {
            ttl - 1
        } else {
            ttl.max(LAST_HOP)
        };
        let guest_port = datagram.src.port();
        let token = match self.udp_by_guest_port.get(&guest_port) {
            Some(token) => *token,
            None => match self.open_udp_peer(guest_port) {
                Some(token) => token,
                None => return,
            },
        };
        let host_dst = host_addr(&self.cfg, datagram.dst);
        if let Some(peer) = self.udp.get_mut(&token) {
            peer.last_used = Instant::now();
            if peer.ttl != Some(ttl) && peer.socket.set_ttl(u32::from(ttl)).is_ok() {
                peer.ttl = Some(ttl);
            }
            peer.probes.retain(|(to, _)| *to != host_dst);
            while peer.probes.len() >= self.cfg.max_udp_probes {
                peer.probes.pop_front();
            }
            peer.probes.push_back((host_dst, quote));
            // A datagram the host cannot send right now is lost, as UDP allows. A Linux fails
            // one send with the error an earlier one met, so that one is tried again.
            if peer.socket.send_to(datagram.payload, host_dst).is_err() {
                let _ = peer.socket.send_to(datagram.payload, host_dst);
            }
        }
    }

    /// Answers a connection's first packet if its hop limit ends at the gateway. A refused one is
    /// left to be refused as any other.
    fn expired_syn(&mut self, src: SocketAddrV4, dst: SocketAddrV4, frame: &[u8]) -> bool {
        let Some((ttl, quote)) = frames::hop(frame) else {
            return false;
        };
        let expired = ttl <= LAST_HOP
            && *src.ip() == self.cfg.guest_ip
            && *dst.ip() != self.cfg.gateway_ip
            && reachable(&self.cfg, dst)
            && self.policy.connect(dst, Proto::Tcp) == Verdict::Allow;
        if expired {
            self.time_exceeded(&quote);
        }
        expired
    }

    /// The gateway's own answer to a packet whose hop limit ends at it.
    fn time_exceeded(&mut self, quote: &Quote) {
        if let Some(report) = Report::new(icmp::TIME_EXCEEDED, icmp::IN_TRANSIT, 0) {
            self.icmp_to_guest(self.cfg.gateway_ip, &report.message(quote));
        }
    }

    fn icmp_to_guest(&mut self, from: Ipv4Addr, message: &[u8]) {
        let ident = self.next_ident();
        let frames = frames::ipv4_frames(
            self.cfg.gateway_mac,
            self.cfg.guest_mac,
            from,
            self.cfg.guest_ip,
            IpProtocol::Icmp,
            message,
            ident,
        );
        self.queue_all_to_guest(frames);
    }

    /// Passes a real router's error on to the guest. One from this machine itself stands for the
    /// gateway, and only where the guest may reach this machine.
    fn error_to_guest(&mut self, router: Ipv4Addr, report: Report, quote: &Quote) {
        let router = match router.is_loopback() {
            true if !self.cfg.host_loopback => return,
            true => self.cfg.gateway_ip,
            false => router,
        };
        self.icmp_to_guest(router, &report.message(quote));
    }

    /// An error about a datagram sent to `dst` from `peer`'s socket, if it is one of the guest's.
    fn udp_failed(&mut self, token: Token, router: Ipv4Addr, report: Report, dst: SocketAddrV4) {
        let quote = self.udp.get(&token).and_then(|peer| {
            let sent = peer.probes.iter();
            sent.rev().find(|(to, _)| *to == SocketAddr::V4(dst))
        });
        if let Some(&(_, quote)) = quote {
            self.error_to_guest(router, report, &quote);
        }
    }

    /// Sends the guest's ping on to the real network, under the same rules as its datagrams. A
    /// refused one, like one the network does not answer, gets no reply.
    fn ping_from_guest(&mut self, echo: &Echo<'_>, frame: &[u8]) {
        // ICMP has no ports.
        let dst = SocketAddrV4::new(echo.dst, 0);
        if echo.src != self.cfg.guest_ip || !reachable(&self.cfg, dst) {
            return;
        }
        if self.policy.connect(dst, Proto::Udp) == Verdict::Sinkhole {
            return;
        }
        let Some((ttl, quote)) = frames::hop(frame) else {
            return;
        };
        if ttl <= LAST_HOP {
            self.time_exceeded(&quote);
        } else if let Some(pinger) = &mut self.pinger {
            let echo = Outgoing {
                dst: echo.dst,
                ttl: ttl - 1,
                ident: echo.ident,
                seq: echo.seq,
                payload: echo.payload,
            };
            pinger.send(Instant::now(), &echo, quote);
        }
    }

    fn pings_from_host(&mut self) {
        let mut buffer = std::mem::take(&mut self.datagram);
        while let Some(incoming) = self
            .pinger
            .as_mut()
            .and_then(|pinger| pinger.receive(Instant::now(), &mut buffer))
        {
            match incoming {
                Incoming::Reply {
                    from,
                    ident,
                    seq,
                    payload,
                } => {
                    let reply = icmp::message(icmp::ECHO_REPLY, ident, seq, &buffer[payload]);
                    self.icmp_to_guest(from, &reply);
                }
                Incoming::Echo {
                    router,
                    report,
                    quote,
                } => self.error_to_guest(router, report, &quote),
                Incoming::Udp {
                    router,
                    report,
                    port,
                    dst,
                } => {
                    let peer = self.udp.iter().find(|(_, peer)| peer.host_port == port);
                    if let Some(token) = peer.map(|(token, _)| *token) {
                        self.udp_failed(token, router, report, dst);
                    }
                }
            }
        }
        self.datagram = buffer;
    }

    // shortcut: a mapping accepts datagrams from any host (full cone), not only the ones the guest
    // wrote to; peer-to-peer games need that. Tighten to known peers if that ever matters.
    fn open_udp_peer(&mut self, guest_port: u16) -> Option<Token> {
        if self.udp.len() >= self.cfg.max_udp_peers {
            return None;
        }
        let mut socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).ok()?;
        allow_large_datagrams(&socket);
        icmp::report_udp_errors(&socket);
        let host_port = socket.local_addr().ok()?.port();
        let token = self.token();
        self.poll
            .registry()
            .register(&mut socket, token, Interest::READABLE)
            .ok()?;
        self.udp.insert(
            token,
            UdpPeer {
                socket,
                guest_port,
                host_port,
                ttl: None,
                probes: VecDeque::new(),
                last_used: Instant::now(),
            },
        );
        self.udp_by_guest_port.insert(guest_port, token);
        Some(token)
    }

    fn dns_query(&mut self, guest_port: u16, server: SocketAddrV4, payload: &[u8]) {
        let Some(query) = dns::parse_query(payload) else {
            return;
        };
        if self.policy.dns(&query.name) == Verdict::Sinkhole {
            log::info!("{}", copy::sinkholed(copy::BLOCKED_DNS, &query.name));
            self.dns_answer(&query, guest_port, server, Answer::NameError);
        } else if query.qtype != dns::TYPE_A || query.qclass != dns::CLASS_IN {
            // Only IPv4 addresses are served; the guest network has no IPv6, and leaving HTTPS records
            // unanswered keeps Encrypted Client Hello keys from reaching the guest.
            self.dns_answer(&query, guest_port, server, Answer::NoData);
        } else if let Some((deadline, asking)) = self.waiting.get_mut(&query.name) {
            if asking.len() < self.cfg.max_waiting_per_name {
                if asking.is_empty() {
                    *deadline = Instant::now() + LOOKUP_WAIT;
                }
                asking.push(Lookup {
                    query,
                    guest_port,
                    server,
                });
            } else {
                self.dns_answer(&query, guest_port, server, Answer::ServerFailure);
            }
        } else if self.waiting.len() < self.cfg.max_pending_lookups
            && self.look_up(&query.name).is_ok()
        {
            let name = query.name.clone();
            let asking = vec![Lookup {
                query,
                guest_port,
                server,
            }];
            self.waiting
                .insert(name, (Instant::now() + LOOKUP_WAIT, asking));
        } else {
            self.dns_answer(&query, guest_port, server, Answer::ServerFailure);
        }
    }

    /// Looks `name` up on a thread of its own: a lookup blocks for as long as the host's resolver
    /// takes to give up on a dead server (at most `LOOKUP_WAIT` on macOS and Windows), and must
    /// hold up nothing but itself.
    fn look_up(&self, name: &str) -> io::Result<()> {
        let name = name.to_owned();
        let resolver = Arc::clone(&self.resolver);
        let (done, waker) = (self.lookup_done.clone(), Arc::clone(&self.waker));
        let serve = move || {
            // A panic must still report back, or the name would stay marked as being looked up.
            let result = panic::catch_unwind(AssertUnwindSafe(|| resolver.resolve(&name)))
                .unwrap_or_else(|_| Err(ErrorKind::Other.into()));
            // Either fails only once the network has stopped.
            let _ = done.send(Resolved { name, result });
            let _ = waker.wake();
        };
        thread::Builder::new()
            .name(copy::RESOLVER_THREAD.into())
            .spawn(serve)?;
        Ok(())
    }

    fn dns_answer(
        &mut self,
        query: &dns::Query,
        guest_port: u16,
        server: SocketAddrV4,
        answer: Answer<'_>,
    ) {
        let response = dns::build_response(query, answer, self.cfg.dns_ttl_secs);
        self.udp_to_guest(server, guest_port, &response);
    }

    fn finish_lookups(&mut self) {
        while let Ok(Resolved { name, result }) = self.resolved.try_recv() {
            let blocked = result.as_ref().ok().and_then(|found| {
                let mut aliases = found.aliases.iter();
                aliases.find(|alias| self.policy.dns_alias(&name, alias) == Verdict::Sinkhole)
            });
            if let Some(alias) = blocked {
                log::info!("{}", copy::sinkholed(copy::BLOCKED_ALIAS, alias));
            }
            let answer = match &result {
                _ if blocked.is_some() => Answer::NameError,
                Ok(found) if found.addresses.is_empty() => Answer::NoData,
                Ok(found) => Answer::Addresses(&found.addresses),
                Err(err) if err.kind() == ErrorKind::NotFound => Answer::NameError,
                // Not "no such name": the guest would take that as final and not try again.
                Err(_) => Answer::ServerFailure,
            };
            let asking = self.waiting.remove(&name).map(|(_, asking)| asking);
            for asked in asking.iter().flatten() {
                self.dns_answer(&asked.query, asked.guest_port, asked.server, answer);
            }
        }
    }

    /// Takes the queries of every name whose lookup went unanswered past its deadline. The name
    /// itself stays: its lookup is still running, and may yet answer a later query.
    fn expired_waiters(
        waiting: &mut HashMap<String, (Instant, Vec<Lookup>)>,
        now: Instant,
    ) -> Vec<Lookup> {
        let expired = waiting.values_mut().filter(|(at, _)| *at <= now);
        expired.flat_map(|(_, asking)| asking.drain(..)).collect()
    }

    // ---- host to guest ----

    fn udp_from_host(&mut self, token: Token) {
        while let Some((router, report, dst)) = self
            .udp
            .get(&token)
            .and_then(|peer| icmp::udp_error(&peer.socket))
        {
            self.udp_failed(token, router, report, dst);
        }
        let mut buffer = std::mem::take(&mut self.datagram);
        let mut errors = 0;
        while let Some(peer) = self.udp.get_mut(&token) {
            let (len, mut from) = match peer.socket.recv_from(&mut buffer) {
                Ok((len, SocketAddr::V4(from))) => (len, from),
                // An error an earlier datagram met (Windows and Linux) is read once; what is
                // queued behind it would otherwise wait for another event.
                Err(err) if err.kind() != ErrorKind::WouldBlock && errors < MAX_SOCKET_ERRORS => {
                    errors += 1;
                    continue;
                }
                _ => break,
            };
            peer.last_used = Instant::now();
            let guest_port = peer.guest_port;
            if from.ip().is_loopback() {
                // Host services stay out of reach unless the gateway alias is switched on.
                if !self.cfg.host_loopback {
                    continue;
                }
                from.set_ip(self.cfg.gateway_ip);
            }
            self.udp_to_guest(from, guest_port, &buffer[..len]);
        }
        self.datagram = buffer;
    }

    fn expire_udp(&mut self, now: Instant) {
        let timeout = self.cfg.udp_idle_timeout;
        let idle: Vec<Token> = self
            .udp
            .iter()
            .filter(|(_, peer)| now.duration_since(peer.last_used) >= timeout)
            .map(|(token, _)| *token)
            .collect();
        for token in idle {
            if let Some(mut peer) = self.udp.remove(&token) {
                self.udp_by_guest_port.remove(&peer.guest_port);
                let _ = self.poll.registry().deregister(&mut peer.socket);
            }
        }
    }

    fn accept_adb(&mut self) {
        let Some(forward) = self.cfg.adb else {
            return;
        };
        loop {
            let Some(listener) = self.adb.as_ref() else {
                return;
            };
            match listener.accept() {
                Ok((stream, _)) => self.adopt_adb(stream, forward),
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::Interrupted | ErrorKind::ConnectionAborted
                    ) => {}
                // WouldBlock means the backlog is drained; anything else (such as running out of file
                // descriptors) would only repeat, so wait for the next readiness event.
                Err(_) => return,
            }
        }
    }

    fn adopt_adb(&mut self, mut stream: TcpStream, forward: AdbForward) {
        // The same cap as for guest flows; the stream is dropped, which refuses `adb`.
        if self.flows.len() + self.opening.len() >= self.cfg.max_tcp_flows {
            return;
        }
        // And a cap of their own: connections to the loopback port come from any local program,
        // and must not be able to take every slot the guest's own connections need.
        let guest_ip = self.cfg.guest_ip;
        let adb_flows = self
            .flows
            .values()
            .filter(|flow| *flow.dst.ip() == guest_ip);
        if adb_flows.count() >= MAX_ADB_FLOWS {
            return;
        }
        let token = self.token();
        let interest = Interest::READABLE | Interest::WRITABLE;
        if self
            .poll
            .registry()
            .register(&mut stream, token, interest)
            .is_err()
        {
            return;
        }
        let guest = SocketAddrV4::new(self.cfg.guest_ip, forward.guest_port);
        let local = IpListenEndpoint {
            addr: Some(IpAddress::Ipv4(self.cfg.gateway_ip)),
            port: self.ephemeral_port(),
        };
        let mut socket = self.new_socket();
        let remote = IpEndpoint::new(IpAddress::Ipv4(*guest.ip()), guest.port());
        if socket.connect(self.stack.context(), remote, local).is_err() {
            let _ = self.poll.registry().deregister(&mut stream);
            return;
        }
        let handle = self.sockets.add(socket);
        self.flows.insert(
            token,
            TcpFlow {
                handle,
                dst: guest,
                host: Some(stream),
                phase: Phase::Relaying,
                host_readable: false,
                host_writable: false,
                host_eof: false,
                guest_eof: false,
                host_read_closed: false,
                host_failed: false,
                last_active: Instant::now(),
                late: Late::Judged,
            },
        );
    }

    // ---- TCP flows ----

    /// Moves connections whose handshake finished into `flows`, and drops the ones that never did.
    fn settle_opening(&mut self, now: Instant) {
        let mut index = 0;
        while index < self.opening.len() {
            let opening = &self.opening[index];
            let socket = self.sockets.get::<tcp::Socket>(opening.handle);
            let handshaking =
                matches!(socket.state(), tcp::State::Listen | tcp::State::SynReceived);
            if handshaking && now < opening.deadline {
                index += 1;
                continue;
            }
            let opening = self.opening.swap_remove(index);
            // The socket knows the destination better than the SYN that prompted it: two connections
            // to one destination can be accepted by each other's sockets.
            match (handshaking, socket.local_endpoint()) {
                (false, Some(local)) if socket.state() != tcp::State::Closed => {
                    let token = self.token();
                    let deadline = now + self.cfg.sniff_timeout;
                    let partial = now + self.cfg.sniff_partial_timeout;
                    self.flows.insert(
                        token,
                        TcpFlow {
                            handle: opening.handle,
                            dst: v4(local),
                            host: None,
                            phase: Phase::Sniffing { deadline, partial },
                            host_readable: false,
                            host_writable: false,
                            host_eof: false,
                            guest_eof: false,
                            host_read_closed: false,
                            host_failed: false,
                            last_active: now,
                            late: Late::Judged,
                        },
                    );
                }
                _ => {
                    self.sockets.get_mut::<tcp::Socket>(opening.handle).abort();
                    self.graveyard.push(opening.handle);
                }
            }
        }
    }

    fn pump_flows(&mut self, now: Instant) {
        let tokens: Vec<Token> = self.flows.keys().copied().collect();
        for token in tokens {
            if self.pump(token, now) {
                continue;
            }
            if let Some(mut flow) = self.flows.remove(&token) {
                if let Some(host) = &mut flow.host {
                    let _ = self.poll.registry().deregister(host);
                }
                self.graveyard.push(flow.handle);
            }
        }
    }

    /// Advances one flow. Returns false when the flow is over; a flow that failed has been reset.
    fn pump(&mut self, token: Token, now: Instant) -> bool {
        let Some(flow) = self.flows.get_mut(&token) else {
            return false;
        };
        let socket = self.sockets.get_mut::<tcp::Socket>(flow.handle);
        let state = socket.state();
        if state == tcp::State::Closed {
            return false;
        }
        // A dead peer or a host that left: reset, so the flow table cannot fill up with them.
        let dead = now.duration_since(flow.last_active) >= flow_limit(&self.cfg, state, flow)
            || (state == tcp::State::SynSent && flow.host_read_closed);
        if dead {
            socket.abort();
            return false;
        }
        if let Phase::Sniffing { deadline, partial } = flow.phase {
            let guest_may_send_more = socket.may_recv();
            let queued = socket.recv_queue() > 0;
            let seen = socket.peek(sni::MAX_CLIENT_HELLO).unwrap_or_default();
            // `peek` returns only a contiguous prefix; queued bytes still count as input.
            let has_bytes = queued || !seen.is_empty();
            if !has_bytes && self.policy.inspects_dns() {
                flow.late = Late::Waiting;
            }
            let deadline = if has_bytes { partial } else { deadline };
            let (verdict, name) = match sni::client_hello_sni(seen) {
                Sni::Name(name) => (
                    self.policy.tls_sni(flow.dst, Some(name)),
                    Some(name.to_owned()),
                ),
                Sni::Incomplete if now < deadline && guest_may_send_more => return true,
                // A hello that was started and never finished, or that hides its name in a later
                // record, cannot be judged: with a block list on, it does not pass unjudged.
                Sni::Incomplete | Sni::Split if has_bytes && self.policy.inspects_dns() => {
                    (Verdict::Sinkhole, None)
                }
                Sni::Incomplete | Sni::Split | Sni::Absent | Sni::NotClientHello => {
                    (self.policy.tls_sni(flow.dst, None), None)
                }
            };
            if verdict == Verdict::Sinkhole {
                log::info!(
                    "{}",
                    copy::sinkholed(
                        copy::BLOCKED_TLS,
                        &name.unwrap_or_else(|| flow.dst.to_string())
                    )
                );
                socket.abort();
                return false;
            }
            let target = host_addr(&self.cfg, flow.dst);
            let interest = Interest::READABLE | Interest::WRITABLE;
            let connected = TcpStream::connect(target).and_then(|mut host| {
                self.poll
                    .registry()
                    .register(&mut host, token, interest)
                    .map(|()| host)
            });
            match connected {
                Ok(host) => {
                    flow.host = Some(host);
                    flow.phase = Phase::Connecting;
                }
                Err(err) => {
                    log::debug!("{}", copy::host_connect_failed(&flow.dst, &err));
                    socket.abort();
                    return false;
                }
            }
        }
        let Some(host) = flow.host.as_mut() else {
            socket.abort();
            return false;
        };
        if matches!(flow.phase, Phase::Connecting) {
            if !flow.host_writable {
                return true;
            }
            // Writable after a non-blocking connect means it finished, one way or the other.
            match host
                .take_error()
                .and_then(|pending| pending.map_or(Ok(()), Err))
                .and_then(|()| host.peer_addr())
            {
                Ok(_) => {
                    let _ = host.set_nodelay(true);
                    keep_alive(host);
                    flow.phase = Phase::Relaying;
                }
                Err(err) if err.kind() == ErrorKind::NotConnected => {
                    flow.host_writable = false;
                    return true;
                }
                Err(err) => {
                    log::debug!("{}", copy::host_connect_failed(&flow.dst, &err));
                    socket.abort();
                    return false;
                }
            }
        }

        if flow.late != Late::Judged {
            let guest_may_send_more = socket.may_recv();
            let queued = socket.recv_queue() > 0;
            let seen = socket.peek(sni::MAX_CLIENT_HELLO).unwrap_or_default();
            let has_bytes = queued || !seen.is_empty();
            if has_bytes {
                let by = match flow.late {
                    Late::Partial(by) => by,
                    Late::Judged | Late::Waiting => now + self.cfg.sniff_partial_timeout,
                };
                let blocked = match sni::client_hello_sni(seen) {
                    Sni::Incomplete if now < by && guest_may_send_more => {
                        flow.late = Late::Partial(by);
                        None
                    }
                    Sni::Name(name)
                        if self.policy.tls_sni(flow.dst, Some(name)) == Verdict::Sinkhole =>
                    {
                        Some(name.to_owned())
                    }
                    // As when sniffing: a hello that cannot be judged does not pass a block list.
                    Sni::Incomplete | Sni::Split if self.policy.inspects_dns() => {
                        Some(flow.dst.to_string())
                    }
                    _ => {
                        flow.late = Late::Judged;
                        None
                    }
                };
                if let Some(name) = blocked {
                    log::info!("{}", copy::sinkholed(copy::BLOCKED_TLS, &name));
                    socket.abort();
                    return false;
                }
            }
        }

        let mut failed = false;
        // Guest to host: hand the stack's received bytes to the host socket until either runs dry.
        // Held while the guest's first bytes are still to be judged.
        while flow.late == Late::Judged && flow.host_writable && socket.can_recv() && !failed {
            let moved = socket.recv(|data| match host.write(data) {
                Ok(written) => (written, written),
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    flow.host_writable = false;
                    (0, 0)
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => (0, 1),
                Err(_) => {
                    failed = true;
                    (0, 0)
                }
            });
            if !matches!(moved, Ok(1..)) {
                break;
            }
            flow.last_active = now;
        }
        // Host to guest: read straight into the stack's send buffer while it has room.
        while flow.host_readable && !flow.host_eof && socket.can_send() && !failed {
            let moved = socket.send(|space| match host.read(space) {
                Ok(0) => {
                    flow.host_eof = true;
                    // The half-closed limit counts from the close, not from the last byte.
                    flow.last_active = now;
                    (0, 0)
                }
                Ok(read) => (read, read),
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    flow.host_readable = false;
                    (0, 0)
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => (0, 1),
                // A reset still leaves earlier bytes to deliver: they go out first, then the
                // guest is told the stream broke, not that it ended whole.
                Err(_) => {
                    flow.host_eof = true;
                    flow.host_failed = true;
                    flow.last_active = now;
                    (0, 0)
                }
            });
            if !matches!(moved, Ok(1..)) {
                break;
            }
            flow.last_active = now;
        }
        if failed {
            socket.abort();
            return false;
        }
        if flow.host_failed {
            if socket.send_queue() == 0 {
                socket.abort();
                return false;
            }
        } else if flow.host_eof
            && socket.may_send()
            // The guest has closed too, and what it sent before is not all with the host yet: the
            // connection would end here and take that with it.
            && !(socket.state() == tcp::State::CloseWait && socket.can_recv())
        {
            socket.close();
        }
        // States in which the guest has sent its FIN and everything before it has been received.
        let guest_done = matches!(
            socket.state(),
            tcp::State::CloseWait
                | tcp::State::LastAck
                | tcp::State::Closing
                | tcp::State::TimeWait
        );
        if guest_done && !flow.guest_eof && !socket.can_recv() {
            flow.guest_eof = true;
            flow.last_active = now;
            let _ = host.shutdown(Shutdown::Write);
        }
        true
    }

    // ---- the loop ----

    fn poll_stack(&mut self) {
        self.stack
            .poll(StackInstant::now(), &mut self.wire, &mut self.sockets);
    }

    fn egress(&mut self) {
        while let Some(frame) = self.wire.to_guest.front() {
            if !self.link.send_to_guest(frame) {
                break;
            }
            if let Some(sent) = self.wire.to_guest.pop_front()
                && self.wire.spare.len() < self.wire.max_queued
            {
                self.wire.spare.push(sent);
            }
        }
        self.link.flush();
    }

    fn on_event(&mut self, event: &Event) {
        let token = event.token();
        if token == ADB {
            self.accept_adb();
        } else if token == PING {
            self.pings_from_host();
        } else if let Some(flow) = self.flows.get_mut(&token) {
            let broken = event.is_error();
            flow.host_readable |= event.is_readable() || event.is_read_closed() || broken;
            flow.host_read_closed |= event.is_read_closed() || broken;
            flow.host_writable |= event.is_writable() || event.is_write_closed() || broken;
        } else if self.udp.contains_key(&token) {
            self.udp_from_host(token);
        }
    }

    fn turn(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.host_addrs_read) >= HOST_ADDRS_REFRESH {
            self.host_addrs_read = now;
            // A list that cannot be read leaves the last one standing, not an open door.
            if let Some(addrs) = host_ipv4s() {
                self.cfg.host_addrs = addrs;
            }
        }
        for handle in self.graveyard.drain(..) {
            self.sockets.remove(handle);
        }
        self.ingress();
        self.finish_lookups();
        // Windows announces replies through the waker, not as an event of their own.
        #[cfg(windows)]
        self.pings_from_host();
        // A guest is not left waiting on a lookup that hangs.
        for asked in Self::expired_waiters(&mut self.waiting, now) {
            self.dns_answer(
                &asked.query,
                asked.guest_port,
                asked.server,
                Answer::ServerFailure,
            );
        }
        self.poll_stack();
        self.settle_opening(now);
        self.pump_flows(now);
        // Send what the pumps queued, and the resets of flows that just ended.
        self.poll_stack();
        self.expire_udp(now);
        self.egress();
    }

    /// How long the loop may sleep if nothing wakes it.
    fn sleep_for(&mut self) -> Option<Duration> {
        let now = Instant::now();
        // With the guest not draining its queue the stack's "now" would spin the loop; look again
        // after a short pause instead.
        let stack = if self.guest_pending {
            // It does not say so again until all it sent was taken.
            Some(Duration::ZERO)
        } else if self.wire.to_guest.len() >= self.cfg.max_queued_frames {
            Some(self.cfg.rx_full_retry)
        } else if !self.wire.to_stack.is_empty() {
            // Left over from when that queue was full; the stack does not count them.
            Some(Duration::ZERO)
        } else {
            self.stack
                .poll_delay(StackInstant::now(), &self.sockets)
                .map(|delay| Duration::from_micros(delay.total_micros()))
        };
        // Chosen as `pump` chooses: the later deadline only once some of the guest's bytes are in.
        let sniffing = self.flows.values().filter_map(|flow| match flow.phase {
            Phase::Sniffing { deadline, partial } => {
                let some_in = self.sockets.get::<tcp::Socket>(flow.handle).recv_queue() > 0;
                Some(if some_in { partial } else { deadline })
            }
            Phase::Connecting | Phase::Relaying => None,
        });
        let late = self.flows.values().filter_map(|flow| match flow.late {
            Late::Partial(by) => Some(by),
            Late::Judged | Late::Waiting => None,
        });
        let opening = self.opening.iter().map(|opening| opening.deadline);
        let reaping = self.flows.values().map(|flow| {
            let state = self.sockets.get::<tcp::Socket>(flow.handle).state();
            flow.last_active + flow_limit(&self.cfg, state, flow)
        });
        let udp = self
            .udp
            .values()
            .map(|peer| peer.last_used + self.cfg.udp_idle_timeout);
        let waiting = self.waiting.values();
        let waiting = waiting.filter_map(|(at, asking)| (!asking.is_empty()).then_some(*at));
        let deadline = sniffing
            .chain(late)
            .chain(opening)
            .chain(reaping)
            .chain(udp)
            .chain(waiting)
            .min()
            .map(|at| at.saturating_duration_since(now));
        [stack, deadline].into_iter().flatten().min()
    }

    fn run(mut self) -> NetLink {
        let mut events = Events::with_capacity(EVENT_CAPACITY);
        while !self.stop.load(Ordering::SeqCst) {
            let timeout = self.sleep_for();
            match self.poll.poll(&mut events, timeout) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => {
                    log::error!("{}", copy::poll_failed(&err));
                    break;
                }
            }
            for event in &events {
                self.on_event(event);
            }
            self.turn();
        }
        self.link
    }
}

struct Running {
    waker: Arc<Waker>,
    stop: Arc<AtomicBool>,
    worker: JoinHandle<NetLink>,
}

/// The network as the virtio-net device sees it.
pub struct Network {
    cfg: NetConfig,
    policy: Arc<dyn FlowPolicy>,
    resolver: Arc<dyn Resolver>,
    running: Option<Running>,
}

impl Network {
    pub fn new(cfg: NetConfig, policy: Arc<dyn FlowPolicy>, resolver: Arc<dyn Resolver>) -> Self {
        Self {
            cfg,
            policy,
            resolver,
            running: None,
        }
    }

    fn launch(&self, link: NetLink) -> io::Result<Running> {
        #[cfg(unix)]
        allow_open_files(
            self.cfg.max_tcp_flows
                + self.cfg.max_udp_peers
                + self.cfg.max_pending_lookups
                + crate::config::SPARE_FILES,
        );
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKE)?);
        let stop = Arc::new(AtomicBool::new(false));
        let policy = Arc::clone(&self.policy);
        let worker = Worker::new(
            link,
            NetConfig {
                host_addrs: host_ipv4s().unwrap_or_default(),
                ..self.cfg.clone()
            },
            policy,
            Arc::clone(&self.resolver),
            poll,
            Arc::clone(&waker),
            Arc::clone(&stop),
        )?;
        let worker = thread::Builder::new()
            .name(copy::WORKER_THREAD.into())
            .spawn(move || worker.run())?;
        Ok(Running {
            waker,
            stop,
            worker,
        })
    }
}

impl NetBackend for Network {
    fn start(&mut self, link: NetLink) -> Result<(), DeviceError> {
        if self.running.is_some() {
            return Err(DeviceError::AlreadyActive);
        }
        let running = self
            .launch(link)
            .map_err(|err| DeviceError::Backend(copy::worker_start_failed(&err)))?;
        self.running = Some(running);
        Ok(())
    }

    fn notify(&mut self) {
        if let Some(running) = &self.running {
            let _ = running.waker.wake();
        }
    }

    fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            running.stop.store(true, Ordering::SeqCst);
            let _ = running.waker.wake();
            if running.worker.join().is_err() {
                log::error!("{}", copy::WORKER_PANICKED);
            }
        }
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dst(ip: Ipv4Addr) -> SocketAddrV4 {
        SocketAddrV4::new(ip, 80)
    }

    #[cfg(unix)]
    #[test]
    fn a_low_limit_on_open_files_is_raised_to_what_the_flows_need() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let wanted = 2000;
        // SAFETY: `limit` is a valid `rlimit` in every call.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
            limit.rlim_cur = 256; // what macOS starts an app with
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
            allow_open_files(wanted);
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        }
        assert_eq!(limit.rlim_cur, wanted as libc::rlim_t);
    }

    #[test]
    fn loopback_and_gateway_are_unreachable_by_default() {
        let cfg = NetConfig::default();
        assert!(!reachable(&cfg, dst(Ipv4Addr::LOCALHOST)));
        assert!(!reachable(&cfg, dst(Ipv4Addr::new(127, 1, 2, 3))));
        assert!(!reachable(&cfg, dst(cfg.gateway_ip)));
        assert!(reachable(&cfg, dst(Ipv4Addr::new(203, 0, 113, 9))));
    }

    #[test]
    fn the_hosts_own_addresses_are_unreachable_unless_loopback_is_allowed() {
        let lan = Ipv4Addr::new(192, 168, 1, 20);
        let mut cfg = NetConfig {
            host_addrs: vec![lan],
            ..NetConfig::default()
        };
        assert!(!reachable(&cfg, dst(lan)));
        assert!(reachable(&cfg, dst(Ipv4Addr::new(192, 168, 1, 21))));
        cfg.host_loopback = true;
        assert!(reachable(&cfg, dst(lan)));
    }

    #[test]
    fn the_host_has_a_loopback_address_among_its_own() {
        assert!(host_ipv4s().unwrap().contains(&Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn the_gateway_aliases_loopback_only_when_allowed() {
        let mut cfg = NetConfig::default();
        let gateway = dst(cfg.gateway_ip);
        assert_eq!(host_addr(&cfg, gateway), SocketAddr::from(gateway));
        cfg.host_loopback = true;
        assert!(reachable(&cfg, gateway));
        assert_eq!(
            host_addr(&cfg, gateway),
            SocketAddr::from((Ipv4Addr::LOCALHOST, 80))
        );
        assert!(!reachable(&cfg, dst(Ipv4Addr::LOCALHOST)));
    }
}

#[cfg(test)]
mod relay_tests;
