//! Addresses, limits and timings of the guest network. Code reads them from here by name.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::AtomicU16;
use std::time::Duration;

use devices::virtio::net::MAC_LEN;

/// The guest's address and its gateway, in the 10.0.2.0/24 layout emulators conventionally use.
const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const PREFIX_LEN: u8 = 24;
/// Locally administered unicast addresses; they never leave the virtual link.
const GUEST_MAC: [u8; MAC_LEN] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
const GATEWAY_MAC: [u8; MAC_LEN] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x02];

/// Where `adb` connects on the host, and the port `adbd` listens on in the guest.
pub const ADB_PORT: u16 = 5555;
/// How many ports above the requested one are tried when it is taken.
pub const ADB_PORT_ATTEMPTS: u16 = 16;
/// Most connections to the adb port held at once. The emulator's own polling keeps a few dozen
/// (each lingers some seconds after it closes); the rest of the flow table stays the guest's.
pub const MAX_ADB_FLOWS: usize = 128;
/// How often the host's own addresses, which the guest may not reach, are read again: a VPN or
/// Wi-Fi joined later stays open to the guest for at most this long.
pub const HOST_ADDRS_REFRESH: Duration = Duration::from_secs(30);

/// How long a guest's DNS query waits for the host's resolver before it is answered `SERVFAIL`,
/// about when the guest's own client gives up; and how long the macOS or Windows resolver is given
/// (Linux's cannot be given up on).
pub const LOOKUP_WAIT: Duration = Duration::from_secs(10);
/// Open files left to the rest of the emulator (disks, sockets, the GPU) on top of one for each
/// connection the network may hold.
pub const SPARE_FILES: usize = 1024;

/// How long a new TCP flow may stay silent before it is judged without a server name.
/// TLS clients speak at once and never wait this long; protocols where the server speaks first do.
const SNIFF_TIMEOUT: Duration = Duration::from_millis(250);
/// How long a flow whose first bytes are part of a TLS record may take to send the rest. A slow
/// guest must not get a blocked server name past the check by being late with it.
const SNIFF_PARTIAL_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the guest has to finish a TCP handshake it started.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// A relayed TCP flow with no bytes moving either way for this long is reset. Generous: push
/// connections idle for tens of minutes. It only has to stop dead peers from filling the flow table.
const TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Same, once either side has finished sending: the flow is only waiting for the other side to follow.
const TCP_HALF_CLOSED_TIMEOUT: Duration = Duration::from_secs(120);
/// A relayed connection silent for this long is asked whether its other end is still there, this
/// often, and given up after this many questions without an answer.
pub const KEEPALIVE_IDLE_SECS: i32 = 60;
pub const KEEPALIVE_INTERVAL_SECS: i32 = 10;
pub const KEEPALIVE_PROBES: i32 = 6;
/// How soon the loop looks again while the guest is not draining the frames queued for it.
const RX_FULL_RETRY: Duration = Duration::from_millis(5);
/// A UDP port mapping unused for this long is released.
const UDP_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Guest pings out on the real network at once; one more forgets the oldest.
const MAX_PENDING_ECHOES: usize = 64;
/// How long a guest's ping is remembered. Android's `ping` waits 10 s for a reply.
const ECHO_TIMEOUT: Duration = Duration::from_secs(10);
/// Destinations of one guest port whose datagrams an ICMP error can still be told about; one
/// more forgets the oldest. A traceroute has one probe or a few out at a time.
const MAX_UDP_PROBES: usize = 32;
/// Errors read off one host socket in a row before it is left until its next event.
pub const MAX_SOCKET_ERRORS: usize = 16;
/// Fragmented datagrams of the guest put together at once; one more forgets the oldest.
const MAX_REASSEMBLIES: usize = 16;
/// Bytes all of them may hold, the oldest being forgotten to make room. Four of the largest.
const MAX_REASSEMBLY_BYTES: usize = 256 * 1024;
/// Fragments one datagram may come in. The largest one takes 45 on the guest's link.
const MAX_FRAGMENTS: usize = 64;
/// How long the fragments of a datagram are waited for. The link does not reorder for seconds.
const REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(5);
const DHCP_LEASE_SECS: u32 = 24 * 60 * 60;
/// Lifetime of DNS answers handed to the guest. Short, because the host resolver's own TTLs are not visible.
const DNS_TTL_SECS: u32 = 60;

/// Send and receive buffer of each relayed TCP flow, in bytes. It must hold a whole TLS ClientHello,
/// and be no more than a window says without scaling: smoltcp 0.14 takes the unscaled window of its
/// SYN-ACK for a scaled one, and a guest could then send past a larger buffer and end the emulator.
const TCP_BUFFER_LEN: usize = u16::MAX as usize;
/// Limits that bound host memory no matter what the guest does.
const MAX_TCP_FLOWS: usize = 1024;
const MAX_UDP_PEERS: usize = 1024;
const MAX_QUEUED_FRAMES: usize = 1024;
/// Host name lookups running at once, each on a thread of its own; more are answered with a
/// server failure. Far more than a guest makes, so that names hanging on a dead VPN or DNS server
/// do not hold up the others.
const MAX_PENDING_LOOKUPS: usize = 256;
/// Guest queries for one name held for the answer of the one lookup made for it.
const MAX_WAITING_PER_NAME: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdbForward {
    /// Loopback port on the host.
    pub host_port: u16,
    pub guest_port: u16,
}

#[derive(Clone, Debug)]
pub struct NetConfig {
    pub guest_ip: Ipv4Addr,
    pub gateway_ip: Ipv4Addr,
    pub prefix_len: u8,
    pub guest_mac: [u8; MAC_LEN],
    pub gateway_mac: [u8; MAC_LEN],
    pub adb: Option<AdbForward>,
    /// Where the `adb` listener ended up, once it is bound (it may move off a taken port); 0 until
    /// then, or if it could not be bound. Whoever made the config can read it.
    pub adb_bound: Arc<AtomicU16>,
    /// Make the gateway address reach the host's own loopback interface. Off by default: it would let
    /// any app in the guest talk to services that listen only on the host's localhost.
    pub host_loopback: bool,
    /// The host's own IPv4 addresses (LAN, VPN), unreachable like loopback unless `host_loopback`
    /// is on: a service bound to every interface would otherwise answer the guest there. Filled in
    /// when the network starts.
    pub host_addrs: Vec<Ipv4Addr>,
    pub sniff_timeout: Duration,
    pub sniff_partial_timeout: Duration,
    pub handshake_timeout: Duration,
    pub udp_idle_timeout: Duration,
    pub tcp_idle_timeout: Duration,
    pub tcp_half_closed_timeout: Duration,
    pub rx_full_retry: Duration,
    pub dhcp_lease_secs: u32,
    pub dns_ttl_secs: u32,
    pub tcp_buffer_len: usize,
    pub max_tcp_flows: usize,
    pub max_udp_peers: usize,
    pub max_udp_probes: usize,
    pub max_pending_echoes: usize,
    pub echo_timeout: Duration,
    pub max_reassemblies: usize,
    pub max_reassembly_bytes: usize,
    pub max_fragments: usize,
    pub reassembly_timeout: Duration,
    pub max_queued_frames: usize,
    pub max_pending_lookups: usize,
    pub max_waiting_per_name: usize,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            guest_ip: GUEST_IP,
            gateway_ip: GATEWAY_IP,
            prefix_len: PREFIX_LEN,
            guest_mac: GUEST_MAC,
            gateway_mac: GATEWAY_MAC,
            adb: Some(AdbForward {
                host_port: ADB_PORT,
                guest_port: ADB_PORT,
            }),
            adb_bound: Arc::default(),
            host_loopback: false,
            host_addrs: Vec::new(),
            sniff_timeout: SNIFF_TIMEOUT,
            sniff_partial_timeout: SNIFF_PARTIAL_TIMEOUT,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            udp_idle_timeout: UDP_IDLE_TIMEOUT,
            tcp_idle_timeout: TCP_IDLE_TIMEOUT,
            tcp_half_closed_timeout: TCP_HALF_CLOSED_TIMEOUT,
            rx_full_retry: RX_FULL_RETRY,
            dhcp_lease_secs: DHCP_LEASE_SECS,
            dns_ttl_secs: DNS_TTL_SECS,
            tcp_buffer_len: TCP_BUFFER_LEN,
            max_tcp_flows: MAX_TCP_FLOWS,
            max_udp_peers: MAX_UDP_PEERS,
            max_udp_probes: MAX_UDP_PROBES,
            max_pending_echoes: MAX_PENDING_ECHOES,
            echo_timeout: ECHO_TIMEOUT,
            max_reassemblies: MAX_REASSEMBLIES,
            max_reassembly_bytes: MAX_REASSEMBLY_BYTES,
            max_fragments: MAX_FRAGMENTS,
            reassembly_timeout: REASSEMBLY_TIMEOUT,
            max_queued_frames: MAX_QUEUED_FRAMES,
            max_pending_lookups: MAX_PENDING_LOOKUPS,
            max_waiting_per_name: MAX_WAITING_PER_NAME,
        }
    }
}
