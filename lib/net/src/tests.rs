//! Host tests: two stacks wired back to back, with and without packet loss.

extern crate std;

use super::*;
use std::vec;

const A_MAC: Mac = [2, 0, 0, 0, 0, 1];
const B_MAC: Mac = [2, 0, 0, 0, 0, 2];

fn pair() -> (Stack, Stack) {
    let mut a = Stack::new(A_MAC, 0x1234_5678);
    let mut b = Stack::new(B_MAC, 0x9876_5432);
    let mask = [255, 255, 255, 0];
    a.set_static(IpConfig { addr: [10, 0, 0, 1], mask, gateway: [10, 0, 0, 254], dns: [10, 0, 0, 2] });
    b.set_static(IpConfig { addr: [10, 0, 0, 2], mask, gateway: [10, 0, 0, 254], dns: [10, 0, 0, 2] });
    assert!(matches!(a.take_event(), Some(Event::LinkUp(_))));
    assert!(matches!(b.take_event(), Some(Event::LinkUp(_))));
    (a, b)
}

/// Shuttles frames until quiet; `drop(n)` decides whether the n-th frame
/// from b to a is lost.
fn pump(a: &mut Stack, b: &mut Stack, now: u64, drop_b_to_a: &mut dyn FnMut() -> bool) {
    for _ in 0..10_000 {
        let mut moved = false;
        while let Some(f) = a.take_frame() {
            b.on_frame(&f, now);
            moved = true;
        }
        while let Some(f) = b.take_frame() {
            if !drop_b_to_a() {
                a.on_frame(&f, now);
            }
            moved = true;
        }
        if !moved {
            return;
        }
    }
    panic!("network never went quiet");
}

fn events(s: &mut Stack) -> Vec<Event> {
    let mut v = Vec::new();
    while let Some(e) = s.take_event() {
        v.push(e);
    }
    v
}

#[test]
fn internet_checksum_matches_rfc_example() {
    // IPv4 header from the classic RFC 1071 style example.
    let hdr = [0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0x00, 0x00, 0xc0, 0xa8, 0x00, 0x01, 0xc0,
        0xa8, 0x00, 0xc7];
    assert_eq!(wire::checksum(&hdr), 0xb861);
}

#[test]
fn tcp_handshake_transfer_and_close() {
    let (mut a, mut b) = pair();
    b.listen(80);
    let sock = a.connect(7, [10, 0, 0, 2], 80);
    let mut never = || false;
    pump(&mut a, &mut b, 0, &mut never);
    assert!(events(&mut a).contains(&Event::Connected { req: 7, sock }));
    let server = match events(&mut b).as_slice() {
        [Event::Accepted { listener: 80, sock }] => *sock,
        other => panic!("unexpected server events {other:?}"),
    };

    a.send(sock, b"GET / HTTP/1.1\r\n\r\n").unwrap();
    pump(&mut a, &mut b, 1, &mut never);
    assert_eq!(events(&mut b), vec![Event::Data { sock: server, data: b"GET / HTTP/1.1\r\n\r\n".to_vec() }]);

    let body: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
    b.send(server, &body).unwrap();
    let mut got = Vec::new();
    for t in 2..200 {
        pump(&mut a, &mut b, t, &mut never);
        for e in events(&mut a) {
            if let Event::Data { data, .. } = e {
                got.extend_from_slice(&data);
            }
        }
        if got.len() == body.len() {
            break;
        }
    }
    assert_eq!(got.len(), body.len());
    assert!(got == body, "payload corrupted");

    b.close(server);
    pump(&mut a, &mut b, 300, &mut never);
    assert!(events(&mut a).contains(&Event::Eof { sock }));
    a.close(sock);
    pump(&mut a, &mut b, 301, &mut never);
    // a closed second (LAST-ACK), so it is done as soon as its FIN is acked.
    assert!(events(&mut a).contains(&Event::Closed { sock, error: None }));
    // b closed first: it sees a's FIN (EOF) but lingers in TIME-WAIT.
    let ev = events(&mut b);
    assert!(ev.contains(&Event::Eof { sock: server }));
    assert!(!ev.iter().any(|e| matches!(e, Event::Closed { .. })));
    b.poll(301 + 2000);
    assert!(events(&mut b).contains(&Event::Closed { sock: server, error: None }));
}

#[test]
fn tcp_recovers_from_loss() {
    let (mut a, mut b) = pair();
    b.listen(443);
    let _sock = a.connect(1, [10, 0, 0, 2], 443);
    let mut never = || false;
    pump(&mut a, &mut b, 0, &mut never);
    events(&mut a);
    let server = match events(&mut b).as_slice() {
        [Event::Accepted { sock, .. }] => *sock,
        other => panic!("{other:?}"),
    };
    let body: Vec<u8> = (0..120_000u32).map(|i| (i % 253) as u8).collect();
    b.send(server, &body).unwrap();
    let mut n = 0u32;
    let mut lossy = || {
        n += 1;
        n % 7 == 3 // drop every 7th frame from the server
    };
    let mut got = Vec::new();
    let mut now = 10;
    while got.len() < body.len() && now < 600_000 {
        pump(&mut a, &mut b, now, &mut lossy);
        for e in events(&mut a) {
            if let Event::Data { data, .. } = e {
                got.extend_from_slice(&data);
            }
        }
        // Jump to the next timer.
        let next = [a.next_deadline(), b.next_deadline()].into_iter().flatten().min().unwrap_or(now + 100);
        now = next.max(now + 1);
        a.poll(now);
        b.poll(now);
    }
    assert!(got == body, "got {} of {} bytes", got.len(), body.len());
}

#[test]
fn tcp_reset_on_closed_port() {
    let (mut a, mut b) = pair();
    let _ = a.connect(3, [10, 0, 0, 2], 9);
    let mut never = || false;
    pump(&mut a, &mut b, 0, &mut never);
    assert!(events(&mut a).iter().any(|e| matches!(e, Event::ConnectFailed { req: 3, .. })));
}

#[test]
fn dns_answer_with_compression() {
    let id = 0xBEEF;
    let mut q = dns::query(id, "api.anthropic.com").unwrap();
    // Turn the query into a response with a CNAME and an A record.
    q[2] = 0x81;
    q[3] = 0x80;
    q[7] = 2; // two answers
    q.extend_from_slice(&[0xC0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 2, 0xC0, 12]); // CNAME -> itself (compressed)
    q.extend_from_slice(&[0xC0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 160, 79, 104, 10]);
    assert_eq!(dns::parse_response(&q, id), Some(Some([160, 79, 104, 10])));
    assert_eq!(dns::parse_response(&q, id + 1), None);
    assert!(dns::query(1, "bad host!").is_none());
}

#[test]
fn dhcp_exchange() {
    let mut c = Stack::new(A_MAC, 42);
    c.start_dhcp(0);
    let discover = c.take_frame().expect("discover");
    let ip = Ipv4Header::parse(&discover[ETH_HEADER..]).unwrap();
    let udp = &discover[ETH_HEADER + ip.header_len..ETH_HEADER + ip.total_len];
    let msg = &udp[8..];
    let xid = be32(msg, 4);
    assert_eq!(&msg[240..243], &[53, 1, DHCP_DISCOVER]);

    let reply = |kind: u8| {
        let mut m = vec![0u8; 240];
        m[0] = 2;
        m[4..8].copy_from_slice(&xid.to_be_bytes());
        m[16..20].copy_from_slice(&[10, 0, 2, 15]);
        m[236..240].copy_from_slice(&[0x63, 0x82, 0x53, 0x63]);
        m.extend_from_slice(&[53, 1, kind, 54, 4, 10, 0, 2, 2, 1, 4, 255, 255, 255, 0, 3, 4, 10, 0, 2, 2]);
        m.extend_from_slice(&[6, 4, 10, 0, 2, 3, 255]);
        let seg = udp_datagram([10, 0, 2, 2], [255; 4], 67, 68, &m);
        let packet = ipv4_packet([10, 0, 2, 2], [255; 4], PROTO_UDP, 1, &seg);
        eth_frame(BROADCAST_MAC, [2, 2, 2, 2, 2, 2], ETHERTYPE_IPV4, &packet)
    };
    c.on_frame(&reply(DHCP_OFFER), 10);
    let request = c.take_frame().expect("request");
    let ip = Ipv4Header::parse(&request[ETH_HEADER..]).unwrap();
    let msg = &request[ETH_HEADER + ip.header_len + 8..ETH_HEADER + ip.total_len];
    assert_eq!(&msg[240..243], &[53, 1, DHCP_REQUEST]);
    c.on_frame(&reply(DHCP_ACK), 20);
    let cfg = IpConfig { addr: [10, 0, 2, 15], mask: [255, 255, 255, 0], gateway: [10, 0, 2, 2], dns: [10, 0, 2, 3] };
    assert_eq!(c.take_event(), Some(Event::LinkUp(cfg)));
}
