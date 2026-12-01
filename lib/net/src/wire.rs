//! Header parsing and building: Ethernet, ARP, IPv4, UDP, DHCP, checksums.

use crate::{Ip, Mac};
use alloc::vec::Vec;

pub const ETH_HEADER: usize = 14;
pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;
pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;
pub const UDP_HEADER: usize = 8;
pub const ARP_REQUEST: u16 = 1;
pub const ARP_REPLY: u16 = 2;

pub const DHCP_DISCOVER: u8 = 1;
pub const DHCP_OFFER: u8 = 2;
pub const DHCP_REQUEST: u8 = 3;
pub const DHCP_ACK: u8 = 5;
pub const DHCP_NAK: u8 = 6;
const DHCP_MAGIC: [u8; 4] = [0x63, 0x82, 0x53, 0x63];

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

pub fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn ip_at(b: &[u8], o: usize) -> Ip {
    [b[o], b[o + 1], b[o + 2], b[o + 3]]
}

/// RFC 1071 Internet checksum over the given chunks.
pub fn checksum_parts(parts: &[&[u8]]) -> u16 {
    let mut sum: u32 = 0;
    let mut carry: Option<u8> = None;
    for part in parts {
        for &b in *part {
            match carry.take() {
                Some(hi) => sum += u16::from_be_bytes([hi, b]) as u32,
                None => carry = Some(b),
            }
        }
    }
    if let Some(hi) = carry {
        sum += (hi as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

pub fn checksum(data: &[u8]) -> u16 {
    checksum_parts(&[data])
}

/// Checksum over the IPv4 pseudo-header plus a transport segment.
pub fn transport_checksum(src: Ip, dst: Ip, proto: u8, segment: &[u8]) -> u16 {
    let len = (segment.len() as u16).to_be_bytes();
    let pseudo = [src[0], src[1], src[2], src[3], dst[0], dst[1], dst[2], dst[3], 0, proto, len[0], len[1]];
    checksum_parts(&[&pseudo, segment])
}

pub struct EthHeader {
    pub dst: Mac,
    pub src: Mac,
    pub ethertype: u16,
}

impl EthHeader {
    pub fn parse(f: &[u8]) -> Option<Self> {
        if f.len() < ETH_HEADER {
            return None;
        }
        Some(EthHeader { dst: f[0..6].try_into().ok()?, src: f[6..12].try_into().ok()?, ethertype: be16(f, 12) })
    }
}

pub fn eth_frame(dst: Mac, src: Mac, ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity((ETH_HEADER + payload.len()).max(60));
    f.extend_from_slice(&dst);
    f.extend_from_slice(&src);
    f.extend_from_slice(&ethertype.to_be_bytes());
    f.extend_from_slice(payload);
    if f.len() < 60 {
        f.resize(60, 0);
    }
    f
}

pub struct Arp {
    pub op: u16,
    pub sender_mac: Mac,
    pub sender_ip: Ip,
    pub target_mac: Mac,
    pub target_ip: Ip,
}

impl Arp {
    pub fn parse(p: &[u8]) -> Option<Self> {
        if p.len() < 28 || be16(p, 0) != 1 || be16(p, 2) != ETHERTYPE_IPV4 || p[4] != 6 || p[5] != 4 {
            return None;
        }
        Some(Arp {
            op: be16(p, 6),
            sender_mac: p[8..14].try_into().ok()?,
            sender_ip: ip_at(p, 14),
            target_mac: p[18..24].try_into().ok()?,
            target_ip: ip_at(p, 24),
        })
    }

    pub fn build(&self) -> Vec<u8> {
        let mut p = Vec::with_capacity(28);
        p.extend_from_slice(&[0, 1, 0x08, 0x00, 6, 4]);
        p.extend_from_slice(&self.op.to_be_bytes());
        p.extend_from_slice(&self.sender_mac);
        p.extend_from_slice(&self.sender_ip);
        p.extend_from_slice(&self.target_mac);
        p.extend_from_slice(&self.target_ip);
        p
    }
}

pub struct Ipv4Header {
    pub header_len: usize,
    pub total_len: usize,
    pub proto: u8,
    pub src: Ip,
    pub dst: Ip,
    flags_frag: u16,
}

impl Ipv4Header {
    pub fn parse(p: &[u8]) -> Option<Self> {
        if p.len() < 20 || p[0] >> 4 != 4 {
            return None;
        }
        let header_len = ((p[0] & 0xF) as usize) * 4;
        let total_len = be16(p, 2) as usize;
        if header_len < 20 || total_len < header_len || total_len > p.len() {
            return None;
        }
        if checksum(&p[..header_len]) != 0 {
            return None;
        }
        Some(Ipv4Header {
            header_len,
            total_len,
            proto: p[9],
            src: ip_at(p, 12),
            dst: ip_at(p, 16),
            flags_frag: be16(p, 6),
        })
    }

    /// More-fragments set or a non-zero offset.
    pub fn fragmented(&self) -> bool {
        self.flags_frag & 0x2000 != 0 || self.flags_frag & 0x1FFF != 0
    }
}

pub fn ipv4_packet(src: Ip, dst: Ip, proto: u8, id: u16, payload: &[u8]) -> Vec<u8> {
    let total = (20 + payload.len()) as u16;
    let mut p = Vec::with_capacity(total as usize);
    p.extend_from_slice(&[0x45, 0]);
    p.extend_from_slice(&total.to_be_bytes());
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&0x4000u16.to_be_bytes()); // don't fragment
    p.extend_from_slice(&[64, proto, 0, 0]);
    p.extend_from_slice(&src);
    p.extend_from_slice(&dst);
    let c = checksum(&p[..20]);
    p[10..12].copy_from_slice(&c.to_be_bytes());
    p.extend_from_slice(payload);
    p
}

pub struct UdpHeader {
    pub src_port: u16,
    pub dst_port: u16,
    pub len: usize,
}

impl UdpHeader {
    pub fn parse(p: &[u8]) -> Option<Self> {
        if p.len() < UDP_HEADER {
            return None;
        }
        let len = be16(p, 4) as usize;
        if len < UDP_HEADER || len > p.len() {
            return None;
        }
        Some(UdpHeader { src_port: be16(p, 0), dst_port: be16(p, 2), len })
    }
}

pub fn udp_datagram(src: Ip, dst: Ip, src_port: u16, dst_port: u16, data: &[u8]) -> Vec<u8> {
    let len = (UDP_HEADER + data.len()) as u16;
    let mut d = Vec::with_capacity(len as usize);
    d.extend_from_slice(&src_port.to_be_bytes());
    d.extend_from_slice(&dst_port.to_be_bytes());
    d.extend_from_slice(&len.to_be_bytes());
    d.extend_from_slice(&[0, 0]);
    d.extend_from_slice(data);
    let mut c = transport_checksum(src, dst, PROTO_UDP, &d);
    if c == 0 {
        c = 0xFFFF;
    }
    d[6..8].copy_from_slice(&c.to_be_bytes());
    d
}

/// A DHCP client message (RFC 2131 + RFC 2132 options).
pub fn dhcp_message(mac: Mac, xid: u32, kind: u8, requested: Option<Ip>, server: Option<Ip>) -> Vec<u8> {
    let mut m = alloc::vec![0u8; 240];
    m[0] = 1; // BOOTREQUEST
    m[1] = 1; // Ethernet
    m[2] = 6;
    m[4..8].copy_from_slice(&xid.to_be_bytes());
    m[10] = 0x80; // ask for a broadcast reply
    m[28..34].copy_from_slice(&mac);
    m[236..240].copy_from_slice(&DHCP_MAGIC);
    m.extend_from_slice(&[53, 1, kind]);
    if let Some(ip) = requested {
        m.extend_from_slice(&[50, 4, ip[0], ip[1], ip[2], ip[3]]);
    }
    if let Some(ip) = server {
        m.extend_from_slice(&[54, 4, ip[0], ip[1], ip[2], ip[3]]);
    }
    m.extend_from_slice(&[61, 7, 1]); // client identifier: hardware type + MAC
    m.extend_from_slice(&mac);
    m.extend_from_slice(&[55, 4, 1, 3, 6, 51]); // mask, router, DNS, lease
    m.extend_from_slice(&[12, 6]);
    m.extend_from_slice(b"atrium");
    m.push(255);
    m
}

pub struct DhcpReply {
    pub xid: u32,
    pub msg_type: u8,
    pub yiaddr: Ip,
    pub server: Option<Ip>,
    pub mask: Option<Ip>,
    pub router: Option<Ip>,
    pub dns: Option<Ip>,
}

impl DhcpReply {
    pub fn parse(m: &[u8]) -> Option<Self> {
        if m.len() < 240 || m[0] != 2 || m[236..240] != DHCP_MAGIC {
            return None;
        }
        let mut r = DhcpReply {
            xid: be32(m, 4),
            msg_type: 0,
            yiaddr: ip_at(m, 16),
            server: None,
            mask: None,
            router: None,
            dns: None,
        };
        let mut i = 240;
        while i < m.len() {
            let code = m[i];
            if code == 255 {
                break;
            }
            if code == 0 {
                i += 1;
                continue;
            }
            let len = *m.get(i + 1)? as usize;
            let v = m.get(i + 2..i + 2 + len)?;
            match (code, len) {
                (53, 1) => r.msg_type = v[0],
                (54, 4) => r.server = Some(ip_at(v, 0)),
                (1, 4) => r.mask = Some(ip_at(v, 0)),
                (3, l) if l >= 4 => r.router = Some(ip_at(v, 0)),
                (6, l) if l >= 4 => r.dns = Some(ip_at(v, 0)),
                _ => {}
            }
            i += 2 + len;
        }
        if r.msg_type == 0 { None } else { Some(r) }
    }
}
