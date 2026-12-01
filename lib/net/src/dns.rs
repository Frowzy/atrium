//! DNS stub resolver messages (RFC 1035): A queries and answer parsing with
//! name compression.

use crate::Ip;
use alloc::vec::Vec;

/// Builds a recursive A query for `host`.
pub fn query(id: u16, host: &str) -> Option<Vec<u8>> {
    let mut q = Vec::with_capacity(32 + host.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]); // RD; 1 question
    for label in host.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return None;
        }
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]); // root, type A, class IN
    Some(q)
}

/// Skips a (possibly compressed) name starting at `pos`; returns the offset
/// just past it in the original message.
fn skip_name(m: &[u8], mut pos: usize) -> Option<usize> {
    for _ in 0..128 {
        let len = *m.get(pos)? as usize;
        if len == 0 {
            return Some(pos + 1);
        }
        if len & 0xC0 == 0xC0 {
            m.get(pos + 1)?;
            return Some(pos + 2);
        }
        if len & 0xC0 != 0 {
            return None;
        }
        pos += 1 + len;
    }
    None
}

/// Parses a response to query `id`. Returns `None` if the message is not a
/// valid answer to it, `Some(None)` if it answers without an IPv4 address,
/// and `Some(Some(ip))` for the first A record.
pub fn parse_response(m: &[u8], id: u16) -> Option<Option<Ip>> {
    if m.len() < 12 || u16::from_be_bytes([m[0], m[1]]) != id || m[2] & 0x80 == 0 {
        return None;
    }
    let rcode = m[3] & 0x0F;
    let qd = u16::from_be_bytes([m[4], m[5]]) as usize;
    let an = u16::from_be_bytes([m[6], m[7]]) as usize;
    if rcode != 0 {
        return Some(None);
    }
    let mut pos = 12;
    for _ in 0..qd {
        pos = skip_name(m, pos)? + 4;
    }
    for _ in 0..an {
        pos = skip_name(m, pos)?;
        let rr = m.get(pos..pos + 10)?;
        let kind = u16::from_be_bytes([rr[0], rr[1]]);
        let class = u16::from_be_bytes([rr[2], rr[3]]);
        let rdlen = u16::from_be_bytes([rr[8], rr[9]]) as usize;
        let rdata = m.get(pos + 10..pos + 10 + rdlen)?;
        if kind == 1 && class == 1 && rdlen == 4 {
            return Some(Some([rdata[0], rdata[1], rdata[2], rdata[3]]));
        }
        pos += 10 + rdlen;
    }
    Some(None)
}
