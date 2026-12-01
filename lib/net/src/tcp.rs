//! TCP (RFC 9293): active and passive open, in-order delivery with
//! out-of-order buffering, retransmission with exponential RTO backoff and
//! RTT estimation (RFC 6298), fast retransmit and Reno-style congestion
//! control (RFC 5681), orderly close and resets.

use crate::wire::{PROTO_TCP, be32, transport_checksum};
use crate::{Event, Ip, Ipv4Header, Stack};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

const OUR_MSS: u16 = 1460;
const DEFAULT_MSS: u32 = 536;
const RCV_WND: u32 = 65535;
const MAX_RETRIES: u32 = 8;
const RTO_INIT: u64 = 1000;
const RTO_MIN: u64 = 200;
const RTO_MAX: u64 = 30_000;
const TIME_WAIT_MS: u64 = 1000;
const MAX_OOO_BYTES: usize = 256 * 1024;

fn lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}
fn le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

pub struct Tcb {
    pub id: u32,
    pub state: State,
    local_ip: Ip,
    local_port: u16,
    remote_ip: Ip,
    remote_port: u16,
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_wnd: u32,
    mss: u32,
    /// Unacknowledged and unsent data, starting at `snd_una`.
    send_buf: VecDeque<u8>,
    fin_queued: bool,
    fin_sent: bool,
    rcv_nxt: u32,
    ooo: BTreeMap<u32, Vec<u8>>,
    rto: u64,
    rto_deadline: Option<u64>,
    retries: u32,
    dup_acks: u32,
    srtt: Option<u64>,
    rttvar: u64,
    rtt_probe: Option<(u32, u64)>,
    time_wait_until: u64,
    cwnd: u32,
    ssthresh: u32,
    connect_req: Option<u32>,
    listener: Option<u16>,
    eof_sent: bool,
}

#[derive(Default)]
pub struct Tcp {
    pub socks: Vec<Tcb>,
    listeners: Vec<u16>,
    next_id: u32,
}

impl Tcp {
    pub fn listen(&mut self, port: u16) {
        if !self.listeners.contains(&port) {
            self.listeners.push(port);
        }
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.socks
            .iter()
            .filter_map(|t| if t.state == State::TimeWait { Some(t.time_wait_until) } else { t.rto_deadline })
            .min()
    }

    fn alloc_id(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    fn index(&self, id: u32) -> Option<usize> {
        self.socks.iter().position(|t| t.id == id)
    }

    pub fn state(&self, id: u32) -> Option<State> {
        self.index(id).map(|i| self.socks[i].state)
    }
}

impl Tcb {
    fn new(id: u32, state: State, local: (Ip, u16), remote: (Ip, u16), iss: u32) -> Tcb {
        Tcb {
            id,
            state,
            local_ip: local.0,
            local_port: local.1,
            remote_ip: remote.0,
            remote_port: remote.1,
            iss,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1),
            snd_wnd: DEFAULT_MSS,
            mss: DEFAULT_MSS,
            send_buf: VecDeque::new(),
            fin_queued: false,
            fin_sent: false,
            rcv_nxt: 0,
            ooo: BTreeMap::new(),
            rto: RTO_INIT,
            rto_deadline: None,
            retries: 0,
            dup_acks: 0,
            srtt: None,
            rttvar: 0,
            rtt_probe: None,
            time_wait_until: 0,
            cwnd: 10 * DEFAULT_MSS,
            ssthresh: u32::MAX,
            connect_req: None,
            listener: None,
            eof_sent: false,
        }
    }

    fn segment(&self, flags: u8, seq: u32, data: &[u8]) -> Vec<u8> {
        let syn_opts = flags & SYN != 0;
        let hlen = if syn_opts { 24 } else { 20 };
        let mut s = Vec::with_capacity(hlen + data.len());
        s.extend_from_slice(&self.local_port.to_be_bytes());
        s.extend_from_slice(&self.remote_port.to_be_bytes());
        s.extend_from_slice(&seq.to_be_bytes());
        let ack = if flags & ACK != 0 { self.rcv_nxt } else { 0 };
        s.extend_from_slice(&ack.to_be_bytes());
        s.push(((hlen / 4) as u8) << 4);
        s.push(flags);
        s.extend_from_slice(&(RCV_WND as u16).to_be_bytes());
        s.extend_from_slice(&[0, 0, 0, 0]);
        if syn_opts {
            s.extend_from_slice(&[2, 4]);
            s.extend_from_slice(&OUR_MSS.to_be_bytes());
        }
        s.extend_from_slice(data);
        let c = transport_checksum(self.local_ip, self.remote_ip, PROTO_TCP, &s);
        s[16..18].copy_from_slice(&c.to_be_bytes());
        s
    }

    fn in_flight(&self) -> u32 {
        self.snd_nxt.wrapping_sub(self.snd_una)
    }

    fn update_rtt(&mut self, sample: u64) {
        match self.srtt {
            None => {
                self.srtt = Some(sample);
                self.rttvar = sample / 2;
            }
            Some(srtt) => {
                let diff = srtt.abs_diff(sample);
                self.rttvar = (3 * self.rttvar + diff) / 4;
                self.srtt = Some((7 * srtt + sample) / 8);
            }
        }
        self.rto = (self.srtt.unwrap_or(sample) + 4 * self.rttvar).clamp(RTO_MIN, RTO_MAX);
    }
}

struct Segment<'a> {
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u32,
    mss: Option<u32>,
    payload: &'a [u8],
}

fn parse<'a>(ip: &Ipv4Header, s: &'a [u8]) -> Option<Segment<'a>> {
    if s.len() < 20 || transport_checksum(ip.src, ip.dst, PROTO_TCP, s) != 0 {
        return None;
    }
    let hlen = ((s[12] >> 4) as usize) * 4;
    if hlen < 20 || hlen > s.len() {
        return None;
    }
    let mut mss = None;
    let mut i = 20;
    while i < hlen {
        match s[i] {
            0 => break,
            1 => i += 1,
            kind => {
                let len = *s.get(i + 1)? as usize;
                if len < 2 || i + len > hlen {
                    break;
                }
                if kind == 2 && len == 4 {
                    mss = Some(u16::from_be_bytes([s[i + 2], s[i + 3]]) as u32);
                }
                i += len;
            }
        }
    }
    Some(Segment {
        src_port: u16::from_be_bytes([s[0], s[1]]),
        dst_port: u16::from_be_bytes([s[2], s[3]]),
        seq: be32(s, 4),
        ack: be32(s, 8),
        flags: s[13],
        window: u16::from_be_bytes([s[14], s[15]]) as u32,
        mss,
        payload: &s[hlen..],
    })
}

fn transmit(stack: &mut Stack, i: usize, flags: u8, seq: u32, data: &[u8]) {
    let t = &stack.tcp.socks[i];
    let seg = t.segment(flags, seq, data);
    let dst = t.remote_ip;
    stack.send_ip(dst, PROTO_TCP, &seg);
}

/// Sends a reset in answer to a segment that matches no connection.
fn reset_for(stack: &mut Stack, ip: &Ipv4Header, seg: &Segment) {
    if seg.flags & RST != 0 {
        return;
    }
    let mut t = Tcb::new(0, State::Established, (ip.dst, seg.dst_port), (ip.src, seg.src_port), 0);
    let (flags, seq) = if seg.flags & ACK != 0 {
        (RST, seg.ack)
    } else {
        let len = seg.payload.len() as u32 + (seg.flags & SYN != 0) as u32 + (seg.flags & FIN != 0) as u32;
        t.rcv_nxt = seg.seq.wrapping_add(len);
        (RST | ACK, 0)
    };
    let bytes = t.segment(flags, seq, &[]);
    stack.send_ip(ip.src, PROTO_TCP, &bytes);
}

pub fn connect(stack: &mut Stack, req: u32, dst: Ip, port: u16) -> u32 {
    let Some(cfg) = stack.config else {
        stack.emit(Event::ConnectFailed { req, error: String::from("network is not up") });
        return 0;
    };
    let mut local_port;
    loop {
        local_port = 49152 + (stack.random() % 16000) as u16;
        if !stack.tcp.socks.iter().any(|t| t.local_port == local_port) {
            break;
        }
    }
    let iss = stack.random() as u32;
    let id = stack.tcp.alloc_id();
    let mut t = Tcb::new(id, State::SynSent, (cfg.addr, local_port), (dst, port), iss);
    t.connect_req = Some(req);
    t.rto_deadline = Some(stack.now() + t.rto);
    stack.tcp.socks.push(t);
    let i = stack.tcp.socks.len() - 1;
    transmit(stack, i, SYN, iss, &[]);
    id
}

pub fn send(stack: &mut Stack, id: u32, data: &[u8]) -> Result<(), String> {
    let i = stack.tcp.index(id).ok_or_else(|| String::from("no such socket"))?;
    let t = &mut stack.tcp.socks[i];
    if t.fin_queued || !matches!(t.state, State::SynSent | State::SynReceived | State::Established | State::CloseWait) {
        return Err(String::from("socket is not open for sending"));
    }
    t.send_buf.extend(data.iter().copied());
    output(stack, i);
    Ok(())
}

pub fn close(stack: &mut Stack, id: u32) {
    let Some(i) = stack.tcp.index(id) else { return };
    let t = &mut stack.tcp.socks[i];
    match t.state {
        State::SynSent | State::SynReceived => {
            stack.tcp.socks.remove(i);
            stack.emit(Event::Closed { sock: id, error: None });
        }
        State::Established | State::CloseWait => {
            t.fin_queued = true;
            output(stack, i);
        }
        _ => {}
    }
}

/// Sends whatever new data (and a queued FIN) the windows allow.
fn output(stack: &mut Stack, i: usize) {
    loop {
        let t = &stack.tcp.socks[i];
        if !matches!(t.state, State::Established | State::CloseWait) || t.fin_sent {
            return;
        }
        let sent = t.in_flight() as usize;
        let unsent = t.send_buf.len().saturating_sub(sent);
        let window = t.snd_wnd.min(t.cwnd) as usize;
        let room = window.saturating_sub(sent);
        if unsent > 0 && room > 0 {
            let n = unsent.min(t.mss as usize).min(room);
            let data: Vec<u8> = t.send_buf.range(sent..sent + n).copied().collect();
            let seq = t.snd_nxt;
            transmit(stack, i, ACK | PSH, seq, &data);
            let now = stack.now();
            let t = &mut stack.tcp.socks[i];
            t.snd_nxt = t.snd_nxt.wrapping_add(n as u32);
            if t.rtt_probe.is_none() {
                t.rtt_probe = Some((t.snd_nxt, now));
            }
            if t.rto_deadline.is_none() {
                t.rto_deadline = Some(now + t.rto);
            }
            continue;
        }
        let zero_window = unsent > 0 && t.snd_wnd == 0 && t.rto_deadline.is_none();
        let send_fin = t.fin_queued && unsent == 0;
        let seq = t.snd_nxt;
        if zero_window {
            // Zero window: the retransmission timer doubles as a persist probe.
            let now = stack.now();
            let t = &mut stack.tcp.socks[i];
            t.rto_deadline = Some(now + t.rto);
        }
        if send_fin {
            transmit(stack, i, FIN | ACK, seq, &[]);
            let now = stack.now();
            let t = &mut stack.tcp.socks[i];
            t.snd_nxt = t.snd_nxt.wrapping_add(1);
            t.fin_sent = true;
            t.state = if t.state == State::Established { State::FinWait1 } else { State::LastAck };
            if t.rto_deadline.is_none() {
                t.rto_deadline = Some(now + t.rto);
            }
        }
        return;
    }
}

/// Retransmits the oldest unacknowledged segment.
fn retransmit(stack: &mut Stack, i: usize) {
    let t = &stack.tcp.socks[i];
    match t.state {
        State::SynSent => transmit(stack, i, SYN, t.iss, &[]),
        State::SynReceived => transmit(stack, i, SYN | ACK, t.iss, &[]),
        _ => {
            let unacked_data = t.send_buf.len().min(t.in_flight() as usize);
            if unacked_data > 0 {
                let n = unacked_data.min(t.mss as usize);
                let data: Vec<u8> = t.send_buf.range(..n).copied().collect();
                let seq = t.snd_una;
                transmit(stack, i, ACK | PSH, seq, &data);
            } else if t.fin_sent && t.snd_una != t.snd_nxt {
                let seq = t.snd_nxt.wrapping_sub(1);
                transmit(stack, i, FIN | ACK, seq, &[]);
            } else if t.send_buf.len() > t.in_flight() as usize && t.snd_wnd == 0 {
                // Zero-window probe: one byte beyond the window.
                let data = [t.send_buf[t.in_flight() as usize]];
                let seq = t.snd_nxt;
                transmit(stack, i, ACK, seq, &data);
            }
        }
    }
}

pub fn poll(stack: &mut Stack) {
    let now = stack.now();
    let mut i = 0;
    while i < stack.tcp.socks.len() {
        let t = &stack.tcp.socks[i];
        if t.state == State::TimeWait && now >= t.time_wait_until {
            let id = t.id;
            stack.tcp.socks.remove(i);
            stack.emit(Event::Closed { sock: id, error: None });
            continue;
        }
        if let Some(deadline) = t.rto_deadline {
            if now >= deadline {
                let t = &mut stack.tcp.socks[i];
                if t.snd_una == t.snd_nxt && t.send_buf.is_empty() {
                    t.rto_deadline = None;
                } else {
                    t.retries += 1;
                    if t.retries > MAX_RETRIES {
                        let (id, req, state) = (t.id, t.connect_req, t.state);
                        stack.tcp.socks.remove(i);
                        let error = String::from("connection timed out");
                        match (state, req) {
                            (State::SynSent, Some(req)) => stack.emit(Event::ConnectFailed { req, error }),
                            _ => stack.emit(Event::Closed { sock: id, error: Some(error) }),
                        }
                        continue;
                    }
                    let flight = t.in_flight();
                    t.ssthresh = (flight / 2).max(2 * t.mss);
                    t.cwnd = t.mss;
                    t.rto = (t.rto * 2).min(RTO_MAX);
                    t.rtt_probe = None;
                    t.rto_deadline = Some(now + t.rto);
                    retransmit(stack, i);
                }
            }
        }
        i += 1;
    }
}

pub fn on_segment(stack: &mut Stack, ip: &Ipv4Header, bytes: &[u8]) {
    let Some(seg) = parse(ip, bytes) else { return };
    let found = stack.tcp.socks.iter().position(|t| {
        t.remote_ip == ip.src && t.remote_port == seg.src_port && t.local_port == seg.dst_port
    });
    let Some(i) = found else {
        if seg.flags & SYN != 0 && seg.flags & ACK == 0 && stack.tcp.listeners.contains(&seg.dst_port) {
            passive_open(stack, ip, &seg);
        } else {
            reset_for(stack, ip, &seg);
        }
        return;
    };
    if stack.tcp.socks[i].state == State::SynSent {
        on_syn_sent(stack, i, &seg);
        return;
    }
    on_synchronized(stack, i, &seg);
}

fn passive_open(stack: &mut Stack, ip: &Ipv4Header, seg: &Segment) {
    let iss = stack.random() as u32;
    let id = stack.tcp.alloc_id();
    let mut t = Tcb::new(id, State::SynReceived, (ip.dst, seg.dst_port), (ip.src, seg.src_port), iss);
    t.rcv_nxt = seg.seq.wrapping_add(1);
    t.mss = seg.mss.unwrap_or(DEFAULT_MSS).min(OUR_MSS as u32);
    t.snd_wnd = seg.window;
    t.listener = Some(seg.dst_port);
    t.rto_deadline = Some(stack.now() + t.rto);
    stack.tcp.socks.push(t);
    let i = stack.tcp.socks.len() - 1;
    transmit(stack, i, SYN | ACK, iss, &[]);
}

fn on_syn_sent(stack: &mut Stack, i: usize, seg: &Segment) {
    let t = &stack.tcp.socks[i];
    let ack_ok = seg.flags & ACK != 0 && lt(t.iss, seg.ack) && le(seg.ack, t.snd_nxt);
    if seg.flags & ACK != 0 && !ack_ok {
        if seg.flags & RST == 0 {
            let t = &stack.tcp.socks[i];
            let bytes = t.segment(RST, seg.ack, &[]);
            let dst = t.remote_ip;
            stack.send_ip(dst, PROTO_TCP, &bytes);
        }
        return;
    }
    if seg.flags & RST != 0 {
        if ack_ok {
            let t = stack.tcp.socks.remove(i);
            if let Some(req) = t.connect_req {
                stack.emit(Event::ConnectFailed { req, error: String::from("connection refused") });
            }
        }
        return;
    }
    if seg.flags & SYN == 0 || !ack_ok {
        return; // simultaneous open is not supported
    }
    let t = &mut stack.tcp.socks[i];
    t.rcv_nxt = seg.seq.wrapping_add(1);
    t.snd_una = seg.ack;
    t.snd_wnd = seg.window;
    t.mss = seg.mss.unwrap_or(DEFAULT_MSS).min(OUR_MSS as u32);
    t.cwnd = 10 * t.mss;
    t.state = State::Established;
    t.retries = 0;
    t.rto_deadline = None;
    let (id, req) = (t.id, t.connect_req.take());
    let seq = t.snd_nxt;
    transmit(stack, i, ACK, seq, &[]);
    if let Some(req) = req {
        stack.emit(Event::Connected { req, sock: id });
    }
    output(stack, i);
}

fn on_synchronized(stack: &mut Stack, i: usize, seg: &Segment) {
    let now = stack.now();
    let t = &mut stack.tcp.socks[i];
    let id = t.id;

    if seg.flags & RST != 0 {
        let in_window = le(t.rcv_nxt, seg.seq) && lt(seg.seq, t.rcv_nxt.wrapping_add(RCV_WND));
        if in_window {
            stack.tcp.socks.remove(i);
            stack.emit(Event::Closed { sock: id, error: Some(String::from("connection reset by peer")) });
        }
        return;
    }
    if seg.flags & SYN != 0 {
        // Our ACK of their SYN was lost; acknowledge again.
        let seq = t.snd_nxt;
        transmit(stack, i, ACK, seq, &[]);
        return;
    }
    if seg.flags & ACK == 0 {
        return;
    }

    // --- acknowledgement processing
    if t.state == State::SynReceived {
        if lt(t.snd_una, seg.ack) && le(seg.ack, t.snd_nxt) {
            t.state = State::Established;
            t.snd_una = seg.ack;
            t.snd_wnd = seg.window;
            t.rto_deadline = None;
            t.retries = 0;
            let listener = t.listener.unwrap_or(0);
            stack.emit(Event::Accepted { listener, sock: id });
        } else {
            return;
        }
    }
    let t = &mut stack.tcp.socks[i];
    let mut fin_acked = false;
    if lt(t.snd_una, seg.ack) && le(seg.ack, t.snd_nxt) {
        let acked = seg.ack.wrapping_sub(t.snd_una);
        let data_acked = (acked as usize).min(t.send_buf.len());
        t.send_buf.drain(..data_acked);
        fin_acked = t.fin_sent && seg.ack == t.snd_nxt;
        t.snd_una = seg.ack;
        if let Some((probe_seq, sent_at)) = t.rtt_probe {
            if le(probe_seq, seg.ack) {
                t.update_rtt(now.saturating_sub(sent_at).max(1));
                t.rtt_probe = None;
            }
        }
        let inc = acked.min(t.mss);
        if t.cwnd < t.ssthresh {
            t.cwnd = t.cwnd.saturating_add(inc);
        } else {
            t.cwnd = t.cwnd.saturating_add((t.mss * t.mss / t.cwnd.max(1)).max(1));
        }
        t.retries = 0;
        t.dup_acks = 0;
        t.rto_deadline = if t.snd_una == t.snd_nxt { None } else { Some(now + t.rto) };
    } else if seg.ack == t.snd_una && seg.payload.is_empty() && seg.flags & FIN == 0 && t.snd_una != t.snd_nxt {
        t.dup_acks += 1;
        if t.dup_acks == 3 {
            let flight = t.in_flight();
            t.ssthresh = (flight / 2).max(2 * t.mss);
            t.cwnd = t.ssthresh;
            retransmit(stack, i);
        }
    }
    let t = &mut stack.tcp.socks[i];
    t.snd_wnd = seg.window;
    if fin_acked {
        match t.state {
            State::FinWait1 => t.state = State::FinWait2,
            State::Closing => {
                t.state = State::TimeWait;
                t.time_wait_until = now + TIME_WAIT_MS;
            }
            State::LastAck => {
                stack.tcp.socks.remove(i);
                stack.emit(Event::Closed { sock: id, error: None });
                return;
            }
            _ => {}
        }
    }

    // --- data
    let t = &mut stack.tcp.socks[i];
    let mut delivered: Vec<Vec<u8>> = Vec::new();
    let mut need_ack = false;
    if !seg.payload.is_empty() && matches!(t.state, State::Established | State::FinWait1 | State::FinWait2) {
        need_ack = true;
        let len = seg.payload.len() as u32;
        let end = seg.seq.wrapping_add(len);
        if seg.seq == t.rcv_nxt {
            delivered.push(seg.payload.to_vec());
            t.rcv_nxt = end;
        } else if lt(seg.seq, t.rcv_nxt) && lt(t.rcv_nxt, end) {
            // Partially new: keep only the tail we have not seen.
            let skip = t.rcv_nxt.wrapping_sub(seg.seq) as usize;
            delivered.push(seg.payload[skip..].to_vec());
            t.rcv_nxt = end;
        } else if lt(t.rcv_nxt, seg.seq) && lt(seg.seq, t.rcv_nxt.wrapping_add(RCV_WND)) {
            let held: usize = t.ooo.values().map(Vec::len).sum();
            if held + seg.payload.len() <= MAX_OOO_BYTES {
                t.ooo.entry(seg.seq).or_insert_with(|| seg.payload.to_vec());
            }
        }
        // Pull in buffered segments that are now in order.
        loop {
            let next = t.rcv_nxt;
            let key = t.ooo.keys().copied().find(|&s| le(s, next));
            let Some(s) = key else { break };
            let data = t.ooo.remove(&s).unwrap();
            let end = s.wrapping_add(data.len() as u32);
            if lt(next, end) {
                delivered.push(data[next.wrapping_sub(s) as usize..].to_vec());
                t.rcv_nxt = end;
            }
        }
    }

    // --- FIN
    let mut eof = false;
    if seg.flags & FIN != 0 {
        need_ack = true;
        let fin_seq = seg.seq.wrapping_add(seg.payload.len() as u32);
        if fin_seq == t.rcv_nxt && !t.eof_sent {
            t.rcv_nxt = t.rcv_nxt.wrapping_add(1);
            t.eof_sent = true;
            eof = true;
            match t.state {
                State::Established | State::SynReceived => t.state = State::CloseWait,
                State::FinWait1 => t.state = State::Closing,
                State::FinWait2 => {
                    t.state = State::TimeWait;
                    t.time_wait_until = now + TIME_WAIT_MS;
                }
                _ => {}
            }
        }
    }

    for data in delivered {
        stack.emit(Event::Data { sock: id, data });
    }
    if eof {
        stack.emit(Event::Eof { sock: id });
    }
    if need_ack {
        let seq = stack.tcp.socks[i].snd_nxt;
        transmit(stack, i, ACK, seq, &[]);
    }
    output(stack, i);
}
