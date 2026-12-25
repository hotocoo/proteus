//! The TCP relay driven by hand: a real `Worker` on a detached link, a second stack standing in
//! for the guest, and a listener on the host's loopback as the server.

use std::io::{ErrorKind, Read, Write};

use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetFrame, EthernetProtocol, Ipv4Packet, TcpControl,
    TcpPacket, TcpRepr, TcpSeqNumber, UdpPacket,
};

use super::*;
use crate::policy::{DomainSet, Sinkhole};
use crate::sni::tests::client_hello_for;

const BLOCKED: &str = "blocked.example";
const ALLOWED: &str = "allowed.example";
/// Short enough that the whole module runs in about a second.
const SNIFF_TIMEOUT: Duration = Duration::from_millis(200);
const SNIFF_PARTIAL_TIMEOUT: Duration = Duration::from_millis(400);
/// A pause between two pieces of a hello, shorter than `SNIFF_PARTIAL_TIMEOUT`.
const PIECE_PAUSE: Duration = Duration::from_millis(50);
/// How long to keep driving after a flow was refused, to see whether anything still connects.
const SETTLE: Duration = Duration::from_millis(100);
/// Every wait gives up after this, so a failure fails instead of hanging.
const WAIT_LIMIT: Duration = Duration::from_secs(5);
/// One turn of the loop waits this long for host events.
const STEP: Duration = Duration::from_millis(1);
const GUEST_PORT: u16 = 40_000;
const GUEST_BUFFER_LEN: usize = 8192;
/// Bytes of a hello that make a record header and a little more: not yet judgeable.
const HELLO_FIRST_PIECE_LEN: usize = 20;

struct NoResolver;

impl Resolver for NoResolver {
    fn resolve(&self, _name: &str) -> io::Result<Resolution> {
        Ok(Resolution::default())
    }
}

/// Appends what the host stream has to say without blocking; true once it saw end-of-stream.
fn drain(stream: &mut std::net::TcpStream, into: &mut Vec<u8>) -> bool {
    let mut chunk = [0u8; 512];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return true,
            Ok(read) => into.extend_from_slice(&chunk[..read]),
            Err(err) if err.kind() == ErrorKind::WouldBlock => return false,
            Err(err) => panic!("host read failed: {err}"),
        }
    }
}

/// A worker on a detached link that blocks `BLOCKED`.
fn worker(cfg: NetConfig, resolver: Arc<dyn Resolver>) -> Worker {
    let mut blocked = DomainSet::default();
    assert!(blocked.insert(BLOCKED));
    let mut required = DomainSet::default();
    assert!(required.insert(REQUIRED));
    let policy = Arc::new(Sinkhole {
        blocked,
        required,
        ..Sinkhole::default()
    });
    let poll = Poll::new().unwrap();
    let waker = Arc::new(Waker::new(poll.registry(), WAKE).unwrap());
    Worker::new(
        NetLink::detached(),
        cfg,
        policy,
        resolver,
        poll,
        waker,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap()
}

struct Rig {
    worker: Worker,
    cfg: NetConfig,
    guest: Interface,
    guest_sockets: SocketSet<'static>,
    /// The guest's own device: `to_stack` holds what the worker sent it, `to_guest` what it sent.
    guest_wire: Wire,
    listener: std::net::TcpListener,
}

impl Rig {
    fn new() -> Self {
        let cfg = NetConfig {
            adb: None,
            host_loopback: true,
            sniff_timeout: SNIFF_TIMEOUT,
            sniff_partial_timeout: SNIFF_PARTIAL_TIMEOUT,
            ..NetConfig::default()
        };
        let worker = worker(cfg.clone(), Arc::new(NoResolver));

        let mut guest_wire = Wire {
            to_stack: VecDeque::new(),
            to_guest: VecDeque::new(),
            max_queued: cfg.max_queued_frames,
            spare: Vec::new(),
        };
        let mut guest = Interface::new(
            StackConfig::new(HardwareAddress::Ethernet(EthernetAddress(cfg.guest_mac))),
            &mut guest_wire,
            StackInstant::now(),
        );
        guest.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(IpAddress::Ipv4(cfg.guest_ip), cfg.prefix_len))
                .unwrap();
        });
        guest
            .routes_mut()
            .add_default_ipv4_route(cfg.gateway_ip)
            .unwrap();

        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            worker,
            cfg,
            guest,
            guest_sockets: SocketSet::new(Vec::new()),
            guest_wire,
            listener,
        }
    }

    /// Moves frames between the two stacks and runs one turn of the worker.
    fn step(&mut self) {
        self.guest.poll(
            StackInstant::now(),
            &mut self.guest_wire,
            &mut self.guest_sockets,
        );
        while let Some(frame) = self.guest_wire.to_guest.pop_front() {
            self.worker.handle_guest_frame(&frame);
        }
        let mut events = Events::with_capacity(EVENT_CAPACITY);
        self.worker.poll.poll(&mut events, Some(STEP)).unwrap();
        for event in &events {
            self.worker.on_event(event);
        }
        self.worker.turn();
        let for_guest = self.worker.wire.to_guest.drain(..);
        self.guest_wire.to_stack.extend(for_guest);
        self.guest.poll(
            StackInstant::now(),
            &mut self.guest_wire,
            &mut self.guest_sockets,
        );
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + WAIT_LIMIT;
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.step();
        }
    }

    fn run_for(&mut self, span: Duration) {
        let end = Instant::now() + span;
        while Instant::now() < end {
            self.step();
        }
    }

    fn socket(&mut self, handle: SocketHandle) -> &mut tcp::Socket<'static> {
        self.guest_sockets.get_mut::<tcp::Socket>(handle)
    }

    fn port(&self) -> u16 {
        self.listener.local_addr().unwrap().port()
    }

    /// The guest connects to the host's listener through the gateway address.
    fn connect(&mut self) -> SocketHandle {
        let buffer = || tcp::SocketBuffer::new(vec![0; GUEST_BUFFER_LEN]);
        let mut socket = tcp::Socket::new(buffer(), buffer());
        let remote = (self.cfg.gateway_ip, self.port());
        socket
            .connect(self.guest.context(), remote, GUEST_PORT)
            .unwrap();
        let handle = self.guest_sockets.add(socket);
        self.until("the handshake", |rig| rig.socket(handle).may_send());
        handle
    }

    fn send(&mut self, handle: SocketHandle, bytes: &[u8]) {
        assert_eq!(self.socket(handle).send_slice(bytes).unwrap(), bytes.len());
    }

    /// Whatever the guest socket has received so far.
    fn received(&mut self, handle: SocketHandle, into: &mut Vec<u8>) {
        let socket = self.socket(handle);
        while socket.can_recv() {
            let _ = socket.recv(|data| {
                into.extend_from_slice(data);
                (data.len(), ())
            });
        }
    }

    fn accept(&mut self) -> std::net::TcpStream {
        let mut accepted = None;
        self.until("the host to accept", |rig| match rig.listener.accept() {
            Ok((stream, _)) => {
                accepted = Some(stream);
                true
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => false,
            Err(err) => panic!("accept failed: {err}"),
        });
        let stream = accepted.unwrap();
        stream.set_nonblocking(true).unwrap();
        stream
    }

    /// Reads `len` bytes on the host side of an accepted connection.
    fn host_reads(&mut self, stream: &mut std::net::TcpStream, len: usize) -> Vec<u8> {
        let mut got = Vec::new();
        self.until("the host to read", |_| {
            drain(stream, &mut got);
            got.len() >= len
        });
        got
    }

    /// Asserts the guest's connection was reset and the host never saw it.
    fn assert_refused(&mut self, handle: SocketHandle) {
        self.until("the reset", |rig| !rig.socket(handle).is_active());
        self.run_for(SETTLE);
        let accepted = self.listener.accept();
        assert!(
            matches!(&accepted, Err(err) if err.kind() == ErrorKind::WouldBlock),
            "the host accepted a refused flow: {accepted:?}"
        );
    }
}

#[test]
fn plain_bytes_flow_both_ways_and_the_guests_close_reaches_the_host_as_end_of_stream() {
    let mut rig = Rig::new();
    let guest = rig.connect();
    rig.send(guest, b"ping");
    let mut host = rig.accept();
    assert_eq!(rig.host_reads(&mut host, 4), b"ping");

    host.write_all(b"pong").unwrap();
    let mut back = Vec::new();
    rig.until("the reply", |rig| {
        rig.received(guest, &mut back);
        back.len() >= 4
    });
    assert_eq!(back, b"pong");

    rig.socket(guest).close();
    let mut rest = Vec::new();
    rig.until("end of stream on the host", |_| drain(&mut host, &mut rest));
    assert!(rest.is_empty());
}

#[test]
fn a_small_message_does_not_wait_for_the_guest_to_acknowledge_the_one_before() {
    let mut rig = Rig::new();
    let guest = rig.connect();
    rig.send(guest, b"hi");
    let mut host = rig.accept();
    rig.host_reads(&mut host, 2);
    // As Linux does, only longer, so that a busy machine is not taken for the wait.
    let ack_delay = Duration::from_secs(2);
    rig.socket(guest)
        .set_ack_delay(Some(smoltcp::time::Duration::from_millis(2000)));
    let mut got = Vec::new();
    let began = Instant::now();
    for sent in 1..=5 {
        host.write_all(b"m").unwrap();
        rig.until("a message", |rig| {
            rig.received(guest, &mut got);
            got.len() >= sent
        });
    }
    assert!(began.elapsed() < ack_delay, "{:?}", began.elapsed());
}

#[test]
fn what_the_guest_sent_before_closing_still_arrives_when_the_host_has_closed_its_side() {
    let mut rig = Rig::new();
    let guest = rig.connect();
    rig.send(guest, b"hi");
    let mut host = rig.accept();
    rig.host_reads(&mut host, 2);
    // The host reads nothing for now, until some of the upload is stuck here on its way.
    let stuck = |rig: &Rig| {
        rig.worker.flows.values().any(|flow| {
            let socket = rig.worker.sockets.get::<tcp::Socket>(flow.handle);
            !flow.host_writable && socket.recv_queue() > 0
        })
    };
    let mut sent = 0;
    // The system's buffers grow as they fill, so only what stays stuck is.
    let mut since = Instant::now();
    rig.until("the host's buffers to fill", |rig| {
        if !stuck(rig) {
            since = Instant::now();
            if rig.socket(guest).send_queue() == 0 {
                sent += rig.socket(guest).send_slice(&[7; 4096]).unwrap();
            }
        }
        since.elapsed() >= SETTLE
    });
    // The guest closes and that arrives; then the host closes its side, still without reading.
    rig.socket(guest).close();
    rig.run_for(SETTLE);
    host.shutdown(std::net::Shutdown::Write).unwrap();
    rig.run_for(SETTLE);
    let mut got = Vec::new();
    rig.until("the whole upload", |_| drain(&mut host, &mut got));
    assert_eq!(got.len(), sent);
}

#[test]
fn a_host_connection_that_breaks_reaches_the_guest_as_a_reset_not_a_clean_end() {
    let mut rig = Rig::new();
    let guest = rig.connect();
    rig.send(guest, b"never read");
    let host = rig.accept();
    rig.run_for(SETTLE);
    // Closed with the guest's bytes unread, the host's side resets rather than ends cleanly.
    drop(host);
    rig.until("the reset", |rig| {
        rig.socket(guest).state() == tcp::State::Closed
    });
}

#[test]
fn a_hello_naming_a_blocked_domain_is_reset_and_never_reaches_the_host() {
    let mut rig = Rig::new();
    let guest = rig.connect();
    rig.send(guest, &client_hello_for(BLOCKED));
    rig.assert_refused(guest);
}

#[test]
fn a_blocked_hello_sent_in_two_pieces_is_still_blocked() {
    let mut rig = Rig::new();
    let guest = rig.connect();
    let hello = client_hello_for(BLOCKED);
    let (first, rest) = hello.split_at(HELLO_FIRST_PIECE_LEN);
    rig.send(guest, first);
    rig.run_for(PIECE_PAUSE);
    assert!(
        rig.socket(guest).is_active(),
        "reset before the hello was whole"
    );
    rig.send(guest, rest);
    rig.assert_refused(guest);
}

#[test]
fn a_hello_begun_and_never_finished_does_not_pass_a_block_list() {
    let mut rig = Rig::new();
    let guest = rig.connect();
    // The name it would have given is allowed: it is the missing rest that refuses it.
    rig.send(guest, &client_hello_for(ALLOWED)[..HELLO_FIRST_PIECE_LEN]);
    rig.assert_refused(guest);
}

#[test]
fn a_hello_naming_an_allowed_domain_connects_and_arrives_whole() {
    let mut rig = Rig::new();
    let guest = rig.connect();
    let hello = client_hello_for(ALLOWED);
    rig.send(guest, &hello);
    let mut host = rig.accept();
    assert_eq!(rig.host_reads(&mut host, hello.len()), hello);
}

const DNS_GUEST_PORT: u16 = 5300;
const LIVE: &str = "live.example";
const LIVE_ADDRESS: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 9);
/// Names under this one never get an answer from `Scripted`.
const DEAD: &str = "dead.example";
/// More dead names at once than a pool of a few dozen threads could hold.
const DEAD_NAMES: u16 = 100;
/// Names whose lookup fails, in three ways.
const UNREACHABLE: &str = "unreachable.example";
const UNKNOWN: &str = "unknown.example";
const BROKEN: &str = "broken.example";
/// Names that are aliases of one under `BLOCKED`; the second is on the allow list.
const CLOAKED: &str = "metrics.shop.example";
const REQUIRED: &str = "login.shop.example";
const RCODE_SERVER_FAILURE: u8 = 2;
const RCODE_NAME_ERROR: u8 = 3;

/// Hangs on names under `DEAD`, answers the others as their constants say, and counts what it was asked.
#[derive(Default)]
struct Scripted {
    asked: std::sync::atomic::AtomicUsize,
}

impl Resolver for Scripted {
    fn resolve(&self, name: &str) -> io::Result<Resolution> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if name.ends_with(DEAD) {
            loop {
                thread::park();
            }
        }
        match name {
            UNREACHABLE => Err(ErrorKind::TimedOut.into()),
            UNKNOWN => Err(ErrorKind::NotFound.into()),
            BROKEN => panic!("a resolver bug"),
            _ => Ok(Resolution {
                addresses: vec![LIVE_ADDRESS],
                aliases: match name {
                    CLOAKED | REQUIRED => vec![format!("{name}."), format!("x.{BLOCKED}.")],
                    _ => Vec::new(),
                },
            }),
        }
    }
}

fn ask(worker: &mut Worker, id: u16, name: &str) {
    let server = SocketAddrV4::new(worker.cfg.gateway_ip, DNS_PORT);
    let query = dns::tests::query(id, name, dns::TYPE_A);
    worker.dns_query(DNS_GUEST_PORT, server, &query);
}

/// The DNS messages queued for the guest, taken off the queue.
fn dns_replies(worker: &mut Worker) -> Vec<Vec<u8>> {
    let frames = worker.wire.to_guest.drain(..);
    frames
        .filter_map(|frame| match frames::classify(&frame) {
            Ingress::Udp(datagram) => Some(datagram.payload.to_vec()),
            _ => None,
        })
        .collect()
}

/// Turns the worker until a DNS reply is out, or gives up with none.
fn next_dns_replies(worker: &mut Worker) -> Vec<Vec<u8>> {
    let deadline = Instant::now() + WAIT_LIMIT;
    while Instant::now() < deadline {
        worker.turn();
        let replies = dns_replies(worker);
        if !replies.is_empty() {
            return replies;
        }
        thread::sleep(STEP);
    }
    Vec::new()
}

#[test]
fn names_whose_lookup_hangs_do_not_hold_up_the_others() {
    let mut worker = worker(NetConfig::default(), Arc::new(Scripted::default()));
    for n in 0..DEAD_NAMES {
        ask(&mut worker, n, &format!("n{n}.{DEAD}"));
    }
    ask(&mut worker, DEAD_NAMES, LIVE);
    let replies = next_dns_replies(&mut worker);
    assert_eq!(replies.len(), 1, "the live name was not answered");
    assert_eq!(replies[0][..2], DEAD_NAMES.to_be_bytes());
    assert!(replies[0].ends_with(&LIVE_ADDRESS.octets()));
}

#[test]
fn a_hung_name_fails_its_askers_in_time_and_a_retry_starts_no_second_lookup() {
    let resolver = Arc::new(Scripted::default());
    let mut worker = worker(NetConfig::default(), Arc::clone(&resolver) as _);
    for id in [1, 2] {
        ask(&mut worker, id, DEAD);
        worker.waiting.get_mut(DEAD).unwrap().0 = Instant::now();
        worker.turn();
        let replies = dns_replies(&mut worker);
        assert_eq!(replies.len(), 1, "asker {id} was left without an answer");
        assert_eq!(replies[0][1], id as u8);
        assert_eq!(replies[0][3] & 0xf, RCODE_SERVER_FAILURE);
        // With nobody waiting, the name's past deadline must not keep the loop awake.
        assert_ne!(worker.sleep_for(), Some(Duration::ZERO));
    }
    thread::sleep(PIECE_PAUSE);
    assert_eq!(resolver.asked.load(Ordering::SeqCst), 1);
}

/// Answers each lookup only once the test lets it.
struct Held(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);

impl Resolver for Held {
    fn resolve(&self, _name: &str) -> io::Result<Resolution> {
        self.0.lock().unwrap().recv().map_err(io::Error::other)?;
        Ok(Resolution {
            addresses: vec![LIVE_ADDRESS],
            aliases: Vec::new(),
        })
    }
}

#[test]
fn an_answer_after_the_deadline_goes_to_nobody_and_the_name_can_be_asked_again() {
    let (release, held) = std::sync::mpsc::channel();
    let mut worker = worker(NetConfig::default(), Arc::new(Held(held.into())));
    ask(&mut worker, 1, LIVE);
    worker.waiting.get_mut(LIVE).unwrap().0 = Instant::now();
    worker.turn();
    assert_eq!(dns_replies(&mut worker)[0][3] & 0xf, RCODE_SERVER_FAILURE);
    release.send(()).unwrap();
    let deadline = Instant::now() + WAIT_LIMIT;
    while !worker.waiting.is_empty() && Instant::now() < deadline {
        worker.turn();
        thread::sleep(STEP);
    }
    assert!(worker.waiting.is_empty(), "the late answer freed no place");
    assert!(dns_replies(&mut worker).is_empty());
    ask(&mut worker, 2, LIVE);
    release.send(()).unwrap();
    assert!(next_dns_replies(&mut worker)[0].ends_with(&LIVE_ADDRESS.octets()));
}

#[test]
fn a_port_toward_the_guest_still_in_use_is_not_given_out_again() {
    let mut worker = worker(NetConfig::default(), Arc::new(NoResolver));
    let mut socket = worker.new_socket();
    let taken = *EPHEMERAL_PORTS.start();
    let guest = (worker.cfg.guest_ip, 5555);
    socket
        .connect(
            worker.stack.context(),
            guest,
            (worker.cfg.gateway_ip, taken),
        )
        .unwrap();
    let _long_lived = worker.sockets.add(socket);
    // As after every port of the range was used once.
    worker.next_ephemeral = taken;
    assert_eq!(worker.ephemeral_port(), taken + 1);
}

#[test]
fn frames_the_stack_had_no_room_to_answer_are_not_left_until_the_next_event() {
    let mut worker = worker(NetConfig::default(), Arc::new(NoResolver));
    let mut arp = vec![0u8; 60];
    arp[12..14].copy_from_slice(&[0x08, 0x06]);
    // The queue to the guest was full, so the stack took nothing; then the guest drained it.
    worker.wire.to_stack.push_back(arp);
    assert_eq!(worker.sleep_for(), Some(Duration::ZERO));
}

#[test]
fn a_tracker_behind_an_alias_is_blocked_unless_the_name_asked_for_is_required() {
    let mut worker = worker(NetConfig::default(), Arc::new(Scripted::default()));
    ask(&mut worker, 1, CLOAKED);
    let replies = next_dns_replies(&mut worker);
    assert_eq!(replies[0][3] & 0xf, RCODE_NAME_ERROR);
    assert!(!replies[0].ends_with(&LIVE_ADDRESS.octets()));
    ask(&mut worker, 2, REQUIRED);
    let replies = next_dns_replies(&mut worker);
    assert!(replies[0].ends_with(&LIVE_ADDRESS.octets()));
}

#[test]
fn only_a_name_known_not_to_exist_is_answered_so() {
    let mut worker = worker(NetConfig::default(), Arc::new(Scripted::default()));
    for (name, rcode) in [
        (UNKNOWN, RCODE_NAME_ERROR),
        (UNREACHABLE, RCODE_SERVER_FAILURE),
        (BROKEN, RCODE_SERVER_FAILURE),
    ] {
        ask(&mut worker, 1, name);
        let replies = next_dns_replies(&mut worker);
        assert_eq!(replies[0][3] & 0xf, rcode, "{name}");
        assert!(
            worker.waiting.is_empty(),
            "{name} still counts as looked up"
        );
    }
}

#[test]
fn a_ping_the_datagram_rules_refuse_gets_no_reply_and_the_gateway_still_answers() {
    let mut worker = worker(NetConfig::default(), Arc::new(NoResolver));
    let (guest, gateway) = (worker.cfg.guest_ip, worker.cfg.gateway_ip);
    let ping = |dst| {
        let request = icmp::message(icmp::ECHO_REQUEST, 1, 1, b"data");
        frames::ipv4_frame([0; 6], [0xff; 6], guest, dst, IpProtocol::Icmp, &request)
    };
    // Without an ICMP socket the stack answers everything, as it always did.
    if worker.pinger.is_some() {
        worker.handle_guest_frame(&ping(Ipv4Addr::LOCALHOST));
        assert!(worker.wire.to_stack.is_empty());
    }
    worker.handle_guest_frame(&ping(gateway));
    assert_eq!(worker.wire.to_stack.len(), 1);
}

#[test]
fn a_fragmented_datagram_is_judged_and_relayed_as_one() {
    let host = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    host.set_read_timeout(Some(WAIT_LIMIT)).unwrap();
    let cfg = NetConfig {
        host_loopback: true,
        ..NetConfig::default()
    };
    let mut worker = worker(cfg.clone(), Arc::new(NoResolver));
    let src = SocketAddrV4::new(cfg.guest_ip, GUEST_PORT);
    let dst = SocketAddrV4::new(cfg.gateway_ip, host.local_addr().unwrap().port());
    // Past what macOS sends without a raised send buffer.
    let payload = vec![5u8; 20_000];
    for frame in frames::udp_frames([0; 6], cfg.gateway_mac, src, dst, &payload, 3) {
        worker.handle_guest_frame(&frame);
    }
    let mut got = vec![0u8; MAX_DATAGRAM_LEN];
    let (len, from) = host.recv_from(&mut got).unwrap();
    assert_eq!(&got[..len], &payload[..]);
    // And back: the answer reaches the guest in pieces that fit its link.
    host.send_to(&got[..9000], from).unwrap();
    let deadline = Instant::now() + WAIT_LIMIT;
    while worker.wire.to_guest.is_empty() && Instant::now() < deadline {
        let token = *worker.udp.keys().next().unwrap();
        worker.udp_from_host(token);
        thread::sleep(STEP);
    }
    assert_eq!(worker.wire.to_guest.len(), 7);
    assert!(
        worker
            .wire
            .to_guest
            .iter()
            .all(|f| f.len() <= MAX_FRAME_LEN)
    );
}

#[test]
fn a_datagram_nobody_listened_for_does_not_deafen_the_guests_socket() {
    let host = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    host.set_read_timeout(Some(WAIT_LIMIT)).unwrap();
    let unused = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let closed = unused.local_addr().unwrap().port();
    drop(unused);
    let cfg = NetConfig {
        host_loopback: true,
        ..NetConfig::default()
    };
    let mut worker = worker(cfg.clone(), Arc::new(NoResolver));
    let send = |worker: &mut Worker, port: u16| {
        let src = SocketAddrV4::new(cfg.guest_ip, GUEST_PORT);
        let dst = SocketAddrV4::new(cfg.gateway_ip, port);
        for frame in frames::udp_frames([0; 6], cfg.gateway_mac, src, dst, b"hello", 3) {
            worker.handle_guest_frame(&frame);
        }
    };
    // Sockets are read only when an event says so, as in `run`.
    let run_until_answered = |worker: &mut Worker, limit: Duration| {
        let end = Instant::now() + limit;
        let mut events = Events::with_capacity(EVENT_CAPACITY);
        while worker.wire.to_guest.is_empty() && Instant::now() < end {
            worker.poll.poll(&mut events, Some(STEP)).unwrap();
            events.iter().for_each(|event| worker.on_event(event));
        }
        !worker.wire.to_guest.is_empty()
    };
    send(&mut worker, closed);
    // Where the host tells of the closed port, the guest hears of it.
    run_until_answered(&mut worker, SETTLE);
    worker.wire.to_guest.clear();
    send(&mut worker, host.local_addr().unwrap().port());
    let (_, from) = host.recv_from(&mut [0u8; 16]).unwrap();
    host.send_to(b"answer", from).unwrap();
    assert!(run_until_answered(&mut worker, WAIT_LIMIT));
    let answer = worker.wire.to_guest.pop_front().unwrap();
    assert!(answer.windows(6).any(|part| part == b"answer"));
}

#[test]
fn fragments_to_a_refused_destination_or_from_another_source_go_nowhere() {
    let mut worker = worker(NetConfig::default(), Arc::new(NoResolver));
    let (guest, gateway) = (worker.cfg.guest_ip, worker.cfg.gateway_ip);
    let payload = vec![5u8; 4000];
    let outside = Ipv4Addr::new(198, 51, 100, 7);
    for (from, to) in [
        (guest, Ipv4Addr::LOCALHOST),
        (guest, gateway),
        (outside, outside),
    ] {
        let src = SocketAddrV4::new(from, GUEST_PORT);
        let dst = SocketAddrV4::new(to, GUEST_PORT);
        for frame in frames::udp_frames([0; 6], [0xff; 6], src, dst, &payload, 3) {
            worker.handle_guest_frame(&frame);
        }
    }
    assert!(worker.udp.is_empty());
}

/// The ICMP messages queued for the guest, each with its source, taken off the queue. Fragments
/// are put together.
fn icmp_to_guest(worker: &mut Worker) -> Vec<(Ipv4Addr, Vec<u8>)> {
    let mut whole = Reassembler::new(&worker.cfg);
    let frames = worker.wire.to_guest.drain(..);
    frames
        .filter_map(|frame| {
            assert!(frame.len() <= MAX_FRAME_LEN);
            if let Ingress::Fragment(piece) = frames::classify(&frame) {
                let body = whole.add(Instant::now(), &piece)?;
                return Some((piece.src, body));
            }
            let packet = smoltcp::wire::Ipv4Packet::new_checked(&frame[14..]).unwrap();
            (packet.next_header() == IpProtocol::Icmp)
                .then(|| (packet.src_addr(), packet.payload().to_vec()))
        })
        .collect()
}

fn ping_frame(cfg: &NetConfig, dst: Ipv4Addr, ttl: u8) -> Vec<u8> {
    let request = icmp::message(icmp::ECHO_REQUEST, 1, 1, b"data");
    let mut frame = frames::ipv4_frame(
        cfg.guest_mac,
        cfg.gateway_mac,
        cfg.guest_ip,
        dst,
        IpProtocol::Icmp,
        &request,
    );
    frames::set_as_sent(&mut frame, ttl, 9);
    frame
}

/// Checks that `message` is the error `kind` and `code` about the packet in `sent`.
fn assert_error(message: &[u8], kind: u8, code: u8, sent: &[u8]) {
    assert_eq!(message[..2], [kind, code]);
    assert!(smoltcp::wire::Icmpv4Packet::new_unchecked(message).verify_checksum());
    assert_eq!(message[8..], *frames::hop(sent).unwrap().1.bytes());
}

#[test]
fn the_gateway_answers_a_hop_limit_that_ends_at_it_and_sends_nothing_on() {
    let mut worker = worker(NetConfig::default(), Arc::new(NoResolver));
    let cfg = worker.cfg.clone();
    let outside = Ipv4Addr::new(198, 51, 100, 7);

    let ping = ping_frame(&cfg, outside, 1);
    worker.handle_guest_frame(&ping);
    let replies = icmp_to_guest(&mut worker);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].0, cfg.gateway_ip);
    assert_error(&replies[0].1, icmp::TIME_EXCEEDED, icmp::IN_TRANSIT, &ping);

    let src = SocketAddrV4::new(cfg.guest_ip, GUEST_PORT);
    let dst = SocketAddrV4::new(outside, 33434);
    // In fragments too: putting them together keeps the hop limit.
    for payload in [vec![0; 32], vec![0; 4000]] {
        let mut frames = frames::udp_frames([0; 6], cfg.gateway_mac, src, dst, &payload, 3);
        for frame in &mut frames {
            frames::set_as_sent(frame, 1, 3);
        }
        for frame in &frames {
            worker.handle_guest_frame(frame);
        }
        let replies = icmp_to_guest(&mut worker);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].1[..2], [icmp::TIME_EXCEEDED, icmp::IN_TRANSIT]);
        // The guest's own header, its hop limit and its ports.
        assert_eq!(replies[0].1[8 + 8], 1);
        assert_eq!(replies[0].1[8 + 20..][..2], GUEST_PORT.to_be_bytes());
    }
    assert!(worker.udp.is_empty());

    // A connection's first packet too.
    let mut syn = [0u8; 20];
    let mut tcp = smoltcp::wire::TcpPacket::new_unchecked(&mut syn[..]);
    tcp.set_src_port(GUEST_PORT);
    tcp.set_dst_port(80);
    tcp.set_header_len(20);
    tcp.set_syn(true);
    let mut frame = frames::ipv4_frame(
        cfg.guest_mac,
        cfg.gateway_mac,
        cfg.guest_ip,
        outside,
        IpProtocol::Tcp,
        &syn,
    );
    frames::set_as_sent(&mut frame, 1, 9);
    worker.handle_guest_frame(&frame);
    let replies = icmp_to_guest(&mut worker);
    assert_error(&replies[0].1, icmp::TIME_EXCEEDED, icmp::IN_TRANSIT, &frame);
    assert!(worker.opening.is_empty() && worker.wire.to_stack.is_empty());

    // A refused destination stays silent, and the gateway itself is one hop away.
    worker.handle_guest_frame(&ping_frame(&cfg, Ipv4Addr::LOCALHOST, 1));
    assert!(worker.wire.to_stack.is_empty() || worker.pinger.is_none());
    worker.wire.to_stack.clear();
    worker.handle_guest_frame(&ping_frame(&cfg, cfg.gateway_ip, 1));
    assert_eq!(worker.wire.to_stack.len(), 1);
    assert!(icmp_to_guest(&mut worker).is_empty());
}

#[test]
fn a_ping_to_the_gateway_past_one_frame_is_answered_whole() {
    let mut worker = worker(NetConfig::default(), Arc::new(NoResolver));
    let cfg = worker.cfg.clone();
    let payload = vec![3u8; 4000];
    let request = icmp::message(icmp::ECHO_REQUEST, 1, 2, &payload);
    for frame in frames::ipv4_frames(
        cfg.guest_mac,
        cfg.gateway_mac,
        cfg.guest_ip,
        cfg.gateway_ip,
        IpProtocol::Icmp,
        &request,
        4,
    ) {
        worker.handle_guest_frame(&frame);
    }
    let reply = icmp::message(icmp::ECHO_REPLY, 1, 2, &payload);
    assert_eq!(icmp_to_guest(&mut worker), [(cfg.gateway_ip, reply)]);
}

/// Windows tells the program of no such errors.
#[cfg(unix)]
#[test]
fn a_closed_port_behind_a_datagram_reaches_the_guest_as_port_unreachable() {
    let cfg = NetConfig {
        host_loopback: true,
        ..NetConfig::default()
    };
    let mut worker = worker(cfg.clone(), Arc::new(NoResolver));
    // A Linux may keep its ICMP sockets from this user; its errors come on the UDP socket.
    if worker.pinger.is_none() && !cfg!(target_os = "linux") {
        return;
    }
    let closed = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|socket| socket.local_addr())
        .unwrap()
        .port();
    let src = SocketAddrV4::new(cfg.guest_ip, GUEST_PORT);
    let dst = SocketAddrV4::new(cfg.gateway_ip, closed);
    let sent = frames::udp_frames([0; 6], cfg.gateway_mac, src, dst, b"probe", 3).remove(0);
    worker.handle_guest_frame(&sent);
    let deadline = Instant::now() + WAIT_LIMIT;
    let mut events = Events::with_capacity(EVENT_CAPACITY);
    while worker.wire.to_guest.is_empty() {
        assert!(Instant::now() < deadline, "no error came back");
        worker.poll.poll(&mut events, Some(STEP)).unwrap();
        for event in &events {
            worker.on_event(event);
        }
    }
    let replies = icmp_to_guest(&mut worker);
    assert_eq!(replies[0].0, cfg.gateway_ip);
    assert_error(&replies[0].1, icmp::UNREACHABLE, 3, &sent);
}

/// The guest reaches the test's own listener and nothing else, so that no made-up frame goes out.
struct OnlyTo(SocketAddrV4);

impl FlowPolicy for OnlyTo {
    fn dns(&self, qname: &str) -> Verdict {
        if qname.len().is_multiple_of(2) {
            Verdict::Allow
        } else {
            Verdict::Sinkhole
        }
    }
    fn connect(&self, dst: SocketAddrV4, proto: Proto) -> Verdict {
        if proto == Proto::Tcp && dst == self.0 {
            Verdict::Allow
        } else {
            Verdict::Sinkhole
        }
    }
    fn tls_sni(&self, _dst: SocketAddrV4, sni: Option<&str>) -> Verdict {
        if sni.is_some() {
            Verdict::Sinkhole
        } else {
            Verdict::Allow
        }
    }
    fn inspects_dns(&self) -> bool {
        true
    }
}

/// Makes the checksums of a changed frame right again, where it is still whole enough to have any.
fn sum(frame: &mut [u8]) {
    let Some(ip) = frame.get_mut(14..) else {
        return;
    };
    let Ok(mut packet) = Ipv4Packet::new_checked(ip) else {
        return;
    };
    if packet.header_len() < 20 {
        return;
    }
    packet.fill_checksum();
    let (src, dst) = (packet.src_addr().into(), packet.dst_addr().into());
    match packet.next_header() {
        IpProtocol::Tcp => {
            if let Ok(mut tcp) = TcpPacket::new_checked(packet.payload_mut()) {
                tcp.fill_checksum(&src, &dst);
            }
        }
        IpProtocol::Udp => {
            if let Ok(mut udp) = UdpPacket::new_checked(packet.payload_mut()) {
                udp.fill_checksum(&src, &dst);
            }
        }
        _ => {}
    }
}

#[test]
fn a_guest_sending_damaged_frames_takes_nothing_down() {
    crate::fuzz::run(4, |rng| {
        let mut rig = Rig::new();
        rig.worker.policy = Arc::new(OnlyTo(SocketAddrV4::new(rig.cfg.gateway_ip, rig.port())));
        let handle = rig.connect();
        let hello = client_hello_for(ALLOWED);
        let mut seen: Vec<Vec<u8>> = Vec::new();
        for turn in 0..150 {
            let socket = rig.socket(handle);
            if socket.can_send() {
                let _ = socket.send_slice(&rng.mutate(&hello));
            }
            if turn % 40 == 39 {
                socket.close();
            }
            rig.guest.poll(
                StackInstant::now(),
                &mut rig.guest_wire,
                &mut rig.guest_sockets,
            );
            seen.extend(rig.guest_wire.to_guest.drain(..));
            for _ in 0..8 {
                if seen.is_empty() {
                    break;
                }
                let mut frame = seen[rng.below(seen.len())].clone();
                if rng.below(3) != 0 {
                    frame = rng.mutate(&frame);
                    frame.truncate(MAX_FRAME_LEN);
                    if rng.below(4) != 0 {
                        sum(&mut frame);
                    }
                }
                rig.worker.handle_guest_frame(&frame);
            }
            seen.truncate(64);
            rig.step();
            let _ = rig
                .listener
                .accept()
                .map(|(mut stream, _)| stream.write_all(&hello));
            assert!(rig.worker.wire.to_stack.len() <= rig.cfg.max_queued_frames);
            assert!(rig.worker.wire.to_guest.len() <= 2 * rig.cfg.max_queued_frames);
            assert!(rig.worker.flows.len() + rig.worker.opening.len() <= rig.cfg.max_tcp_flows);
        }
    });
}

/// smoltcp's SYN-ACK offers an unscaled window, but it takes that for a scaled one until it has
/// sent something else: a buffer of over 65535 bytes then accepted data past its end, and the
/// guest could end the emulator with it (a failed assertion in `enqueue_unallocated`).
#[test]
fn data_past_the_buffer_right_after_the_handshake_is_left_out() {
    const SEGMENT: usize = 1400;
    let cfg = NetConfig {
        adb: None,
        host_loopback: true,
        ..NetConfig::default()
    };
    let mut worker = worker(cfg.clone(), Arc::new(NoResolver));
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let send = |worker: &mut Worker, control, seq: usize, ack, payload: &[u8]| {
        let segment = TcpRepr {
            src_port: GUEST_PORT,
            dst_port: port,
            control,
            seq_number: TcpSeqNumber(seq as i32),
            ack_number: ack,
            window_len: u16::MAX,
            // As a guest does; without it neither side scales its window.
            window_scale: (control == TcpControl::Syn).then_some(0),
            max_seg_size: None,
            sack_permitted: false,
            sack_ranges: [None; 3],
            timestamp: None,
            payload,
        };
        let mut body = vec![0; segment.buffer_len()];
        segment.emit(
            &mut TcpPacket::new_unchecked(&mut body[..]),
            &cfg.guest_ip.into(),
            &cfg.gateway_ip.into(),
            &ChecksumCapabilities::default(),
        );
        let frame = frames::ipv4_frame(
            cfg.guest_mac,
            cfg.gateway_mac,
            cfg.guest_ip,
            cfg.gateway_ip,
            IpProtocol::Tcp,
            &body,
        );
        worker.handle_guest_frame(&frame);
        worker.turn();
    };
    // The stack learns who the guest is from the guest asking it first.
    let arp = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr: EthernetAddress(cfg.guest_mac),
        source_protocol_addr: cfg.guest_ip,
        target_hardware_addr: EthernetAddress::default(),
        target_protocol_addr: cfg.gateway_ip,
    };
    let mut request = vec![0; 14 + arp.buffer_len()];
    let mut ethernet = EthernetFrame::new_unchecked(&mut request[..]);
    ethernet.set_src_addr(EthernetAddress(cfg.guest_mac));
    ethernet.set_dst_addr(EthernetAddress(frames::BROADCAST_MAC));
    ethernet.set_ethertype(EthernetProtocol::Arp);
    arp.emit(&mut ArpPacket::new_unchecked(ethernet.payload_mut()));
    worker.handle_guest_frame(&request);
    worker.turn();
    send(&mut worker, TcpControl::Syn, 0, None, &[]);
    let ack = loop {
        let frame = worker.wire.to_guest.pop_front().expect("a SYN-ACK");
        if let Ok(packet) = Ipv4Packet::new_checked(&frame[14..])
            && packet.next_header() == IpProtocol::Tcp
        {
            let tcp = TcpPacket::new_checked(packet.payload()).unwrap();
            break Some(tcp.seq_number() + 1);
        }
    };
    send(&mut worker, TcpControl::None, 1, ack, &[]);
    let data = [7; SEGMENT];
    // Across the end of the buffer first, then everything before it.
    let across = cfg.tcp_buffer_len - SEGMENT / 2;
    send(&mut worker, TcpControl::None, 1 + across, ack, &data);
    for at in (0..across).step_by(SEGMENT) {
        let len = SEGMENT.min(across - at);
        send(&mut worker, TcpControl::None, 1 + at, ack, &data[..len]);
    }
}
