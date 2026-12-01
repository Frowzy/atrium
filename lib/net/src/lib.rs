//! Atrium's TCP/IP stack: Ethernet, ARP, IPv4, UDP, DHCP, DNS and TCP,
//! written from RFCs 826, 791, 768, 2131/2132, 1035 and 9293.
//!
//! It is "sans-IO": the owner feeds received frames and the current time in,
//! and takes frames to transmit and application events out. That keeps it
//! deterministic and lets the host tests wire two stacks back to back.
#![no_std]

extern crate alloc;

pub mod dns;
pub mod tcp;
pub mod wire;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use wire::*;

pub type Ip = [u8; 4];
pub type Mac = [u8; 6];

pub const BROADCAST_MAC: Mac = [0xFF; 6];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct IpConfig {
    pub addr: Ip,
    pub mask: Ip,
    pub gateway: Ip,
    pub dns: Ip,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// DHCP finished (or a static address was set).
    LinkUp(IpConfig),
    Resolved { req: u32, result: Result<Ip, String> },
    Connected { req: u32, sock: u32 },
    ConnectFailed { req: u32, error: String },
    /// A passive socket accepted a connection.
    Accepted { listener: u16, sock: u32 },
    Data { sock: u32, data: Vec<u8> },
    /// The peer finished sending (FIN).
    Eof { sock: u32 },
    /// The connection is gone; `error` is set if it did not close cleanly.
    Closed { sock: u32, error: Option<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DhcpState {
    Off,
    Selecting { xid: u32, next_send: u64, tries: u32 },
    Requesting { xid: u32, offered: Ip, server: Ip, next_send: u64, tries: u32 },
    Bound,
}

struct PendingDns {
    req: u32,
    host: String,
    id: u16,
    port: u16,
    deadline: u64,
    tries: u32,
}

struct ArpWait {
    packets: Vec<Vec<u8>>, // IPv4 packets waiting for this next hop
    next_request: u64,
    tries: u32,
}

pub struct Stack {
    pub mac: Mac,
    pub config: Option<IpConfig>,
    now: u64,
    rng: u64,
    ip_id: u16,
    arp: BTreeMap<Ip, Mac>,
    arp_wait: BTreeMap<Ip, ArpWait>,
    dhcp: DhcpState,
    dns: Vec<PendingDns>,
    pub(crate) tcp: tcp::Tcp,
    frames: VecDeque<Vec<u8>>,
    events: VecDeque<Event>,
}

impl Stack {
    pub fn new(mac: Mac, seed: u64) -> Self {
        Stack {
            mac,
            config: None,
            now: 0,
            rng: seed | 1,
            ip_id: (seed >> 16) as u16,
            arp: BTreeMap::new(),
            arp_wait: BTreeMap::new(),
            dhcp: DhcpState::Off,
            dns: Vec::new(),
            tcp: tcp::Tcp::default(),
            frames: VecDeque::new(),
            events: VecDeque::new(),
        }
    }

    pub(crate) fn random(&mut self) -> u64 {
        // xorshift64*, seeded from hardware entropy by the owner.
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn now(&self) -> u64 {
        self.now
    }

    pub fn set_static(&mut self, config: IpConfig) {
        self.config = Some(config);
        self.dhcp = DhcpState::Bound;
        self.events.push_back(Event::LinkUp(config));
    }

    pub fn start_dhcp(&mut self, now: u64) {
        self.now = now;
        let xid = self.random() as u32;
        self.dhcp = DhcpState::Selecting { xid, next_send: now, tries: 0 };
        self.poll(now);
    }

    pub fn take_frame(&mut self) -> Option<Vec<u8>> {
        self.frames.pop_front()
    }

    pub fn take_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    pub(crate) fn emit(&mut self, e: Event) {
        self.events.push_back(e);
    }

    /// The next time `poll` has work to do.
    pub fn next_deadline(&self) -> Option<u64> {
        let mut d: Option<u64> = None;
        let mut take = |t: u64| d = Some(d.map_or(t, |x| x.min(t)));
        match self.dhcp {
            DhcpState::Selecting { next_send, .. } | DhcpState::Requesting { next_send, .. } => take(next_send),
            _ => {}
        }
        for q in &self.dns {
            take(q.deadline);
        }
        for w in self.arp_wait.values() {
            take(w.next_request);
        }
        if let Some(t) = self.tcp.next_deadline() {
            take(t);
        }
        d
    }

    /// Runs timers.
    pub fn poll(&mut self, now: u64) {
        self.now = now;
        self.poll_dhcp();
        self.poll_dns();
        self.poll_arp();
        tcp::poll(self);
    }

    // ------------------------------------------------------------ receive

    pub fn on_frame(&mut self, frame: &[u8], now: u64) {
        self.now = now;
        let Some(eth) = EthHeader::parse(frame) else { return };
        if eth.dst != self.mac && eth.dst != BROADCAST_MAC {
            return;
        }
        let payload = &frame[ETH_HEADER..];
        match eth.ethertype {
            ETHERTYPE_ARP => self.on_arp(payload),
            ETHERTYPE_IPV4 => self.on_ipv4(payload),
            _ => {}
        }
        tcp::poll(self);
    }

    fn on_arp(&mut self, p: &[u8]) {
        let Some(arp) = Arp::parse(p) else { return };
        // Learn the sender either way (RFC 826 merge).
        if arp.sender_ip != [0; 4] {
            self.learn(arp.sender_ip, arp.sender_mac);
        }
        let ours = self.config.map(|c| c.addr);
        if arp.op == ARP_REQUEST && Some(arp.target_ip) == ours {
            let reply = Arp {
                op: ARP_REPLY,
                sender_mac: self.mac,
                sender_ip: arp.target_ip,
                target_mac: arp.sender_mac,
                target_ip: arp.sender_ip,
            };
            let frame = eth_frame(arp.sender_mac, self.mac, ETHERTYPE_ARP, &reply.build());
            self.frames.push_back(frame);
        }
    }

    fn learn(&mut self, ip: Ip, mac: Mac) {
        self.arp.insert(ip, mac);
        if let Some(wait) = self.arp_wait.remove(&ip) {
            for packet in wait.packets {
                let frame = eth_frame(mac, self.mac, ETHERTYPE_IPV4, &packet);
                self.frames.push_back(frame);
            }
        }
    }

    fn on_ipv4(&mut self, p: &[u8]) {
        let Some(ip) = Ipv4Header::parse(p) else { return };
        let ours = self.config.map(|c| c.addr);
        let for_us = Some(ip.dst) == ours || ip.dst == [255; 4] || (ours.is_none() && ip.proto == PROTO_UDP);
        if !for_us || ip.fragmented() {
            return;
        }
        let payload = &p[ip.header_len..ip.total_len];
        match ip.proto {
            PROTO_UDP => self.on_udp(&ip, payload),
            PROTO_TCP => tcp::on_segment(self, &ip, payload),
            PROTO_ICMP => self.on_icmp(&ip, payload),
            _ => {}
        }
    }

    fn on_icmp(&mut self, ip: &Ipv4Header, p: &[u8]) {
        // Echo request -> echo reply.
        if p.len() >= 8 && p[0] == 8 && checksum(p) == 0 {
            let mut reply = p.to_vec();
            reply[0] = 0;
            reply[2..4].copy_from_slice(&[0, 0]);
            let c = checksum(&reply);
            reply[2..4].copy_from_slice(&c.to_be_bytes());
            self.send_ip(ip.src, PROTO_ICMP, &reply);
        }
    }

    fn on_udp(&mut self, ip: &Ipv4Header, p: &[u8]) {
        let Some(udp) = UdpHeader::parse(p) else { return };
        let data = &p[UDP_HEADER..udp.len.min(p.len())];
        if udp.dst_port == 68 && udp.src_port == 67 {
            self.on_dhcp(data);
        } else if udp.src_port == 53 {
            self.on_dns(ip.src, udp.dst_port, data);
        }
    }

    // --------------------------------------------------------------- send

    /// Sends an IPv4 packet, resolving the next hop with ARP if needed.
    pub(crate) fn send_ip(&mut self, dst: Ip, proto: u8, payload: &[u8]) {
        let Some(cfg) = self.config else { return };
        self.ip_id = self.ip_id.wrapping_add(1);
        let packet = ipv4_packet(cfg.addr, dst, proto, self.ip_id, payload);
        let hop = if dst == [255; 4] {
            None
        } else if same_subnet(dst, cfg.addr, cfg.mask) {
            Some(dst)
        } else {
            Some(cfg.gateway)
        };
        let Some(hop) = hop else {
            self.frames.push_back(eth_frame(BROADCAST_MAC, self.mac, ETHERTYPE_IPV4, &packet));
            return;
        };
        if let Some(&mac) = self.arp.get(&hop) {
            self.frames.push_back(eth_frame(mac, self.mac, ETHERTYPE_IPV4, &packet));
            return;
        }
        let now = self.now;
        let wait = self.arp_wait.entry(hop).or_insert(ArpWait { packets: Vec::new(), next_request: now, tries: 0 });
        if wait.packets.len() < 64 {
            wait.packets.push(packet);
        }
        self.poll_arp();
    }

    fn poll_arp(&mut self) {
        let Some(cfg) = self.config else { return };
        let now = self.now;
        let mut give_up = Vec::new();
        let mut requests = Vec::new();
        for (ip, w) in self.arp_wait.iter_mut() {
            if w.next_request <= now {
                if w.tries >= 5 {
                    give_up.push(*ip);
                    continue;
                }
                w.tries += 1;
                w.next_request = now + 1000;
                requests.push(*ip);
            }
        }
        for ip in give_up {
            self.arp_wait.remove(&ip);
        }
        for ip in requests {
            let req = Arp { op: ARP_REQUEST, sender_mac: self.mac, sender_ip: cfg.addr, target_mac: [0; 6], target_ip: ip };
            let frame = eth_frame(BROADCAST_MAC, self.mac, ETHERTYPE_ARP, &req.build());
            self.frames.push_back(frame);
        }
    }

    fn send_udp(&mut self, dst: Ip, src_port: u16, dst_port: u16, data: &[u8]) {
        let src = self.config.map(|c| c.addr).unwrap_or([0; 4]);
        let seg = udp_datagram(src, dst, src_port, dst_port, data);
        self.send_ip(dst, PROTO_UDP, &seg);
    }

    // --------------------------------------------------------------- DHCP

    fn poll_dhcp(&mut self) {
        let now = self.now;
        match self.dhcp {
            DhcpState::Selecting { xid, next_send, tries } if next_send <= now => {
                let msg = dhcp_message(self.mac, xid, DHCP_DISCOVER, None, None);
                self.broadcast_dhcp(&msg);
                self.dhcp = DhcpState::Selecting { xid, next_send: now + backoff(tries), tries: tries + 1 };
            }
            DhcpState::Requesting { xid, offered, server, next_send, tries } if next_send <= now => {
                if tries >= 4 {
                    self.dhcp = DhcpState::Selecting { xid: self.random() as u32, next_send: now, tries: 0 };
                    return;
                }
                let msg = dhcp_message(self.mac, xid, DHCP_REQUEST, Some(offered), Some(server));
                self.broadcast_dhcp(&msg);
                self.dhcp = DhcpState::Requesting { xid, offered, server, next_send: now + backoff(tries), tries: tries + 1 };
            }
            _ => {}
        }
    }

    fn broadcast_dhcp(&mut self, msg: &[u8]) {
        let seg = udp_datagram([0; 4], [255; 4], 68, 67, msg);
        let packet = ipv4_packet([0; 4], [255; 4], PROTO_UDP, 0, &seg);
        self.frames.push_back(eth_frame(BROADCAST_MAC, self.mac, ETHERTYPE_IPV4, &packet));
    }

    fn on_dhcp(&mut self, data: &[u8]) {
        let Some(reply) = DhcpReply::parse(data) else { return };
        match self.dhcp {
            DhcpState::Selecting { xid, .. } if reply.xid == xid && reply.msg_type == DHCP_OFFER => {
                let Some(server) = reply.server else { return };
                self.dhcp = DhcpState::Requesting { xid, offered: reply.yiaddr, server, next_send: self.now, tries: 0 };
                self.poll_dhcp();
            }
            DhcpState::Requesting { xid, .. } if reply.xid == xid => {
                if reply.msg_type == DHCP_ACK {
                    let cfg = IpConfig {
                        addr: reply.yiaddr,
                        mask: reply.mask.unwrap_or([255, 255, 255, 0]),
                        gateway: reply.router.unwrap_or([0; 4]),
                        dns: reply.dns.unwrap_or(reply.router.unwrap_or([0; 4])),
                    };
                    self.config = Some(cfg);
                    self.dhcp = DhcpState::Bound;
                    self.events.push_back(Event::LinkUp(cfg));
                } else if reply.msg_type == DHCP_NAK {
                    self.dhcp = DhcpState::Selecting { xid: self.random() as u32, next_send: self.now, tries: 0 };
                }
            }
            _ => {}
        }
    }

    // ---------------------------------------------------------------- DNS

    /// Resolves `host` to an IPv4 address; answers with `Event::Resolved`.
    pub fn resolve(&mut self, req: u32, host: &str) {
        if let Some(ip) = parse_ipv4(host) {
            self.events.push_back(Event::Resolved { req, result: Ok(ip) });
            return;
        }
        if self.config.is_none() {
            self.events.push_back(Event::Resolved { req, result: Err(String::from("network is not up")) });
            return;
        }
        let id = self.random() as u16;
        let port = 49152 + (self.random() % 16000) as u16;
        let now = self.now;
        self.dns.push(PendingDns { req, host: String::from(host), id, port, deadline: now, tries: 0 });
        self.poll_dns();
    }

    fn poll_dns(&mut self) {
        let Some(cfg) = self.config else { return };
        let now = self.now;
        let mut to_send = Vec::new();
        let mut failed = Vec::new();
        self.dns.retain_mut(|q| {
            if q.deadline > now {
                return true;
            }
            if q.tries >= 4 {
                failed.push(q.req);
                return false;
            }
            q.tries += 1;
            q.deadline = now + 1000 * q.tries as u64;
            to_send.push((q.id, q.port, q.host.clone()));
            true
        });
        for req in failed {
            self.events.push_back(Event::Resolved { req, result: Err(String::from("DNS timed out")) });
        }
        for (id, port, host) in to_send {
            if let Some(query) = dns::query(id, &host) {
                self.send_udp(cfg.dns, port, 53, &query);
            }
        }
    }

    fn on_dns(&mut self, _from: Ip, port: u16, data: &[u8]) {
        let Some(pos) = self.dns.iter().position(|q| q.port == port) else { return };
        let id = self.dns[pos].id;
        let Some(answer) = dns::parse_response(data, id) else { return };
        let q = self.dns.remove(pos);
        let result = answer.ok_or_else(|| alloc::format!("{} has no IPv4 address", q.host));
        self.events.push_back(Event::Resolved { req: q.req, result });
    }

    // ---------------------------------------------------------------- TCP

    pub fn connect(&mut self, req: u32, dst: Ip, port: u16) -> u32 {
        tcp::connect(self, req, dst, port)
    }

    pub fn listen(&mut self, port: u16) {
        self.tcp.listen(port);
    }

    pub fn send(&mut self, sock: u32, data: &[u8]) -> Result<(), String> {
        tcp::send(self, sock, data)
    }

    pub fn close(&mut self, sock: u32) {
        tcp::close(self, sock);
    }
}

fn backoff(tries: u32) -> u64 {
    (1000u64 << tries.min(4)).min(16_000)
}

pub fn same_subnet(a: Ip, b: Ip, mask: Ip) -> bool {
    (0..4).all(|i| a[i] & mask[i] == b[i] & mask[i])
}

pub fn parse_ipv4(s: &str) -> Option<Ip> {
    let mut out = [0u8; 4];
    let mut parts = s.split('.');
    for o in out.iter_mut() {
        *o = parts.next()?.parse().ok()?;
    }
    if parts.next().is_some() { None } else { Some(out) }
}

pub fn format_ip(ip: Ip) -> String {
    alloc::format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
}

#[cfg(test)]
mod tests;
