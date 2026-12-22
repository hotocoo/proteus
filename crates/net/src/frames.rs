//! Reading the frames the guest sends and writing the ones the NAT answers with.

use std::net::{Ipv4Addr, SocketAddrV4};

use devices::virtio::net::{MAC_LEN, MAX_FRAME_LEN};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, EthernetRepr, IpAddress, IpProtocol,
    Ipv4Packet, Ipv4Repr, TcpPacket, UDP_HEADER_LEN, UdpPacket, UdpRepr,
};

use crate::icmp::{self, Quote};

/// Hop limit of packets the NAT originates.
const HOP_LIMIT: u8 = 64;
pub const BROADCAST_MAC: [u8; MAC_LEN] = [0xff; MAC_LEN];

#[derive(Debug, PartialEq, Eq)]
pub struct UdpDatagram<'a> {
    pub src: SocketAddrV4,
    pub dst: SocketAddrV4,
    pub payload: &'a [u8],
}

/// What to do with a frame the guest sent.
#[derive(Debug, PartialEq, Eq)]
pub enum Ingress<'a> {
    /// UDP is relayed or answered by the NAT itself; the TCP/IP stack never sees it.
    Udp(UdpDatagram<'a>),
    /// The first packet of a TCP connection. The stack needs a listening socket before it sees this.
    TcpSyn {
        src: SocketAddrV4,
        dst: SocketAddrV4,
    },
    /// An ICMP echo request. The NAT relays it, or hands the frame to the stack to answer.
    Echo(Echo<'a>),
    /// A piece of a UDP datagram or ICMP message, to be put together first.
    Fragment(Fragment<'a>),
    /// ARP, the rest of ICMP and the rest of TCP go to the stack as they are.
    Stack,
    /// Not IPv4 or malformed. TCP is never fragmented here: the guest sizes it to the link.
    Drop,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Echo<'a> {
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub ident: u16,
    pub seq: u16,
    pub payload: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub struct Fragment<'a> {
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub protocol: IpProtocol,
    pub ident: u16,
    /// Where `data` belongs in the whole payload, in bytes.
    pub offset: usize,
    pub more: bool,
    pub ttl: u8,
    pub data: &'a [u8],
}

pub fn classify(bytes: &[u8]) -> Ingress<'_> {
    let Ok(frame) = EthernetFrame::new_checked(bytes) else {
        return Ingress::Drop;
    };
    match frame.ethertype() {
        EthernetProtocol::Arp => return Ingress::Stack,
        EthernetProtocol::Ipv4 => {}
        _ => return Ingress::Drop,
    }
    let Ok(packet) = Ipv4Packet::new_checked(frame.payload()) else {
        return Ingress::Drop;
    };
    let (src_ip, dst_ip) = (packet.src_addr(), packet.dst_addr());
    if packet.more_frags() || packet.frag_offset() != 0 {
        let start = EthernetFrame::<&[u8]>::header_len() + usize::from(packet.header_len());
        return match packet.next_header() {
            protocol @ (IpProtocol::Udp | IpProtocol::Icmp) => Ingress::Fragment(Fragment {
                src: src_ip,
                dst: dst_ip,
                protocol,
                ident: packet.ident(),
                offset: usize::from(packet.frag_offset()),
                more: packet.more_frags(),
                ttl: packet.hop_limit(),
                data: &bytes[start..start + packet.payload().len()],
            }),
            _ => Ingress::Drop,
        };
    }
    match packet.next_header() {
        IpProtocol::Udp => match UdpPacket::new_checked(packet.payload()) {
            Ok(udp) => {
                // Slice the payload out of the original frame so it outlives the parsers. A short
                // frame is padded past the datagram, so the end comes from the UDP length field.
                let start = EthernetFrame::<&[u8]>::header_len()
                    + usize::from(packet.header_len())
                    + UDP_HEADER_LEN;
                Ingress::Udp(UdpDatagram {
                    src: SocketAddrV4::new(src_ip, udp.src_port()),
                    dst: SocketAddrV4::new(dst_ip, udp.dst_port()),
                    payload: &bytes[start..start + udp.payload().len()],
                })
            }
            Err(_) => Ingress::Drop,
        },
        IpProtocol::Tcp => match TcpPacket::new_checked(packet.payload()) {
            Ok(tcp) if tcp.syn() && !tcp.ack() => Ingress::TcpSyn {
                src: SocketAddrV4::new(src_ip, tcp.src_port()),
                dst: SocketAddrV4::new(dst_ip, tcp.dst_port()),
            },
            Ok(_) => Ingress::Stack,
            Err(_) => Ingress::Drop,
        },
        IpProtocol::Icmp => {
            // As above, sliced out of the original frame.
            let start = EthernetFrame::<&[u8]>::header_len() + usize::from(packet.header_len());
            match icmp::parse(&bytes[start..start + packet.payload().len()]) {
                Some(message) if message.kind == icmp::ECHO_REQUEST => Ingress::Echo(Echo {
                    src: src_ip,
                    dst: dst_ip,
                    ident: message.ident,
                    seq: message.seq,
                    payload: message.payload,
                }),
                _ => Ingress::Stack,
            }
        }
        _ => Ingress::Drop,
    }
}

/// The hop limit of the IPv4 packet in `frame`, and what an error about it quotes.
pub fn hop(frame: &[u8]) -> Option<(u8, Quote)> {
    let frame = EthernetFrame::new_checked(frame).ok()?;
    let packet = Ipv4Packet::new_checked(frame.payload()).ok()?;
    let quote = Quote::new(frame.payload(), usize::from(packet.header_len()));
    Some((packet.hop_limit(), quote))
}

/// Gives a frame `ipv4_frame` made the hop limit and identification the guest sent it with.
pub fn set_as_sent(frame: &mut [u8], ttl: u8, ident: u16) {
    let mut packet = Ipv4Packet::new_unchecked(&mut frame[ETHERNET_HEADER_LEN..]);
    packet.set_hop_limit(ttl);
    packet.set_ident(ident);
    packet.fill_checksum();
}

/// Largest payload an IPv4 packet with a plain header can have.
pub const MAX_IPV4_PAYLOAD: usize = u16::MAX as usize - IPV4_HEADER_LEN;
const IPV4_HEADER_LEN: usize = 20;
/// The unit fragment offsets count in.
pub const FRAGMENT_UNIT: usize = 8;
/// Payload of every fragment but the last: what fits a frame, in the units of 8 bytes that
/// fragment offsets count.
const FRAGMENT_LEN: usize =
    (MAX_FRAME_LEN - ETHERNET_HEADER_LEN - IPV4_HEADER_LEN) / FRAGMENT_UNIT * FRAGMENT_UNIT;
const ETHERNET_HEADER_LEN: usize = 14;

/// The frames carrying a UDP datagram, more than one if it has to be fragmented. None if the
/// payload is more than IPv4 can carry.
pub fn udp_frames(
    src_mac: [u8; MAC_LEN],
    dst_mac: [u8; MAC_LEN],
    src: SocketAddrV4,
    dst: SocketAddrV4,
    payload: &[u8],
    ident: u16,
) -> Vec<Vec<u8>> {
    if UDP_HEADER_LEN + payload.len() > MAX_IPV4_PAYLOAD {
        return Vec::new();
    }
    let udp = UdpRepr {
        src_port: src.port(),
        dst_port: dst.port(),
    };
    let mut segment = vec![0u8; udp.header_len() + payload.len()];
    udp.emit(
        &mut UdpPacket::new_unchecked(&mut segment[..]),
        &IpAddress::Ipv4(*src.ip()),
        &IpAddress::Ipv4(*dst.ip()),
        payload.len(),
        |body| body.copy_from_slice(payload),
        &ChecksumCapabilities::default(),
    );
    ipv4_frames(
        src_mac,
        dst_mac,
        *src.ip(),
        *dst.ip(),
        IpProtocol::Udp,
        &segment,
        ident,
    )
}

/// The frames carrying an IPv4 payload of at most `MAX_IPV4_PAYLOAD` bytes, fragmented if one
/// frame cannot hold it. `ident` tells the fragments of one payload from those of another.
pub fn ipv4_frames(
    src_mac: [u8; MAC_LEN],
    dst_mac: [u8; MAC_LEN],
    src: Ipv4Addr,
    dst: Ipv4Addr,
    protocol: IpProtocol,
    body: &[u8],
    ident: u16,
) -> Vec<Vec<u8>> {
    let whole = |piece: &[u8]| ipv4_frame(src_mac, dst_mac, src, dst, protocol, piece);
    if body.len() <= MAX_FRAME_LEN - ETHERNET_HEADER_LEN - IPV4_HEADER_LEN {
        return vec![whole(body)];
    }
    let pieces = body.chunks(FRAGMENT_LEN);
    let count = pieces.len();
    pieces
        .enumerate()
        .map(|(index, piece)| {
            let mut frame = whole(piece);
            let mut packet = Ipv4Packet::new_unchecked(&mut frame[ETHERNET_HEADER_LEN..]);
            packet.set_ident(ident);
            packet.set_dont_frag(false);
            packet.set_more_frags(index + 1 < count);
            packet.set_frag_offset((index * FRAGMENT_LEN) as u16);
            packet.fill_checksum();
            frame
        })
        .collect()
}

/// One Ethernet frame carrying an unfragmented IPv4 packet, however long. `body` must not exceed
/// `MAX_IPV4_PAYLOAD`.
pub fn ipv4_frame(
    src_mac: [u8; MAC_LEN],
    dst_mac: [u8; MAC_LEN],
    src: Ipv4Addr,
    dst: Ipv4Addr,
    protocol: IpProtocol,
    body: &[u8],
) -> Vec<u8> {
    let ip = Ipv4Repr {
        src_addr: src,
        dst_addr: dst,
        next_header: protocol,
        payload_len: body.len(),
        hop_limit: HOP_LIMIT,
    };
    let ethernet = EthernetRepr {
        src_addr: EthernetAddress(src_mac),
        dst_addr: EthernetAddress(dst_mac),
        ethertype: EthernetProtocol::Ipv4,
    };
    let mut buffer = vec![0u8; ethernet.buffer_len() + ip.buffer_len() + body.len()];
    let mut frame = EthernetFrame::new_unchecked(&mut buffer[..]);
    ethernet.emit(&mut frame);
    let mut packet = Ipv4Packet::new_unchecked(frame.payload_mut());
    ip.emit(&mut packet, &ChecksumCapabilities::default());
    packet.payload_mut().copy_from_slice(body);
    buffer
}

pub const BROADCAST_IP: Ipv4Addr = Ipv4Addr::BROADCAST;

#[cfg(test)]
mod tests {
    use super::*;

    const GUEST_MAC: [u8; MAC_LEN] = [2, 0, 0, 0, 0, 1];
    const GATEWAY_MAC: [u8; MAC_LEN] = [2, 0, 0, 0, 0, 2];
    fn guest() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 15), 40000)
    }

    fn remote() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 27015)
    }

    #[test]
    fn udp_frame_round_trips_through_classify() {
        let frame = udp_frame(GUEST_MAC, GATEWAY_MAC, guest(), remote(), b"hello").unwrap();
        assert_eq!(
            classify(&frame),
            Ingress::Udp(UdpDatagram {
                src: guest(),
                dst: remote(),
                payload: b"hello"
            })
        );
    }

    /// The one frame of a datagram that fits one.
    fn udp_frame(
        src_mac: [u8; MAC_LEN],
        dst_mac: [u8; MAC_LEN],
        src: SocketAddrV4,
        dst: SocketAddrV4,
        payload: &[u8],
    ) -> Option<Vec<u8>> {
        let mut frames = udp_frames(src_mac, dst_mac, src, dst, payload, 0);
        assert!(frames.len() <= 1);
        frames.pop()
    }

    #[test]
    fn a_datagram_past_one_frame_leaves_as_fragments_that_cover_it() {
        let largest = MAX_FRAME_LEN - ETHERNET_HEADER_LEN - IPV4_HEADER_LEN - UDP_HEADER_LEN;
        let frames = |len| udp_frames(GUEST_MAC, GATEWAY_MAC, guest(), remote(), &vec![7; len], 9);
        assert_eq!(frames(largest).len(), 1);
        let split = frames(largest + 1);
        assert_eq!(split.len(), 2);
        let mut covered = 0;
        for (index, frame) in split.iter().enumerate() {
            assert!(frame.len() <= MAX_FRAME_LEN);
            let Ingress::Fragment(fragment) = classify(frame) else {
                panic!("not a fragment");
            };
            assert_eq!((fragment.ident, fragment.offset), (9, covered));
            assert_eq!(fragment.more, index == 0);
            let packet = Ipv4Packet::new_checked(&frame[ETHERNET_HEADER_LEN..]).unwrap();
            assert!(packet.verify_checksum() && !packet.dont_frag());
            covered += fragment.data.len();
        }
        assert_eq!(covered, UDP_HEADER_LEN + largest + 1);
        assert!(frames(MAX_IPV4_PAYLOAD - UDP_HEADER_LEN + 1).is_empty());
    }

    #[test]
    fn empty_udp_payload_is_valid() {
        let frame = udp_frame(GUEST_MAC, GATEWAY_MAC, guest(), remote(), b"").unwrap();
        assert_eq!(
            classify(&frame),
            Ingress::Udp(UdpDatagram {
                src: guest(),
                dst: remote(),
                payload: b""
            })
        );
    }

    #[test]
    fn ethernet_padding_after_a_short_datagram_is_not_part_of_the_payload() {
        let mut frame = udp_frame(GUEST_MAC, GATEWAY_MAC, guest(), remote(), b"hi").unwrap();
        frame.resize(60, 0xee);
        assert_eq!(
            classify(&frame),
            Ingress::Udp(UdpDatagram {
                src: guest(),
                dst: remote(),
                payload: b"hi"
            })
        );
    }

    #[test]
    fn arp_goes_to_the_stack_and_unknown_ethertypes_are_dropped() {
        let mut arp = vec![0u8; 60];
        arp[12..14].copy_from_slice(&[0x08, 0x06]);
        assert_eq!(classify(&arp), Ingress::Stack);
        let mut ipv6 = vec![0u8; 60];
        ipv6[12..14].copy_from_slice(&[0x86, 0xdd]);
        assert_eq!(classify(&ipv6), Ingress::Drop);
    }

    #[test]
    fn truncated_frames_are_dropped_and_fragments_are_told_apart() {
        let frame = udp_frame(GUEST_MAC, GATEWAY_MAC, guest(), remote(), b"payload").unwrap();
        for cut in 0..frame.len() {
            assert_eq!(classify(&frame[..cut]), Ingress::Drop, "cut at {cut}");
        }
        // Set "more fragments" in the IPv4 flags field.
        let mut fragment = frame.clone();
        fragment[ETHERNET_HEADER_LEN + 6] |= 0x20;
        assert!(matches!(classify(&fragment), Ingress::Fragment(_)));
    }
}
