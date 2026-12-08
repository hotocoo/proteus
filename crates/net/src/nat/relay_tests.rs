//! The TCP relay driven by hand: a real `Worker` on a detached link, a second stack standing in
//! for the guest, and a listener on the host's loopback as the server.

use std::io::{ErrorKind, Read, Write};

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
    fn resolve(&self, _name: &str) -> io::Result<Vec<Ipv4Addr>> {
        Ok(Vec::new())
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
        let mut blocked = DomainSet::default();
        assert!(blocked.insert(BLOCKED));
        let policy = Arc::new(Sinkhole {
            blocked,
            ..Sinkhole::default()
        });
        let resolver: Arc<dyn Resolver> = Arc::new(NoResolver);
        let poll = Poll::new().unwrap();
        let waker = Arc::new(Waker::new(poll.registry(), WAKE).unwrap());
        let worker = Worker::new(
            NetLink::detached(),
            cfg.clone(),
            policy,
            &resolver,
            poll,
            &waker,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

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
