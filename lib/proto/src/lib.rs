//! Wire formats shared by Keel and the user-space servers.
//!
//! A message is `[kind: u8]` followed by fields `[tag: u8][len: u32 LE][bytes]`.
//! Readers skip tags they do not know, so protocols can grow compatibly.
#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new(kind: u8) -> Self {
        let mut buf = Vec::with_capacity(64);
        buf.push(kind);
        Writer { buf }
    }
    pub fn bytes(mut self, tag: u8, v: &[u8]) -> Self {
        self.buf.push(tag);
        self.buf.extend_from_slice(&(v.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(v);
        self
    }
    pub fn str(self, tag: u8, v: &str) -> Self {
        self.bytes(tag, v.as_bytes())
    }
    pub fn u64(self, tag: u8, v: u64) -> Self {
        self.bytes(tag, &v.to_le_bytes())
    }
    pub fn u32(self, tag: u8, v: u32) -> Self {
        self.bytes(tag, &v.to_le_bytes())
    }
    pub fn u8(self, tag: u8, v: u8) -> Self {
        self.bytes(tag, &[v])
    }
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

#[derive(Clone)]
pub struct Reader<'a> {
    pub kind: u8,
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Option<Self> {
        let (&kind, rest) = data.split_first()?;
        Some(Reader { kind, rest })
    }

    /// All fields in order.
    pub fn fields(&self) -> Fields<'a> {
        Fields { rest: self.rest }
    }

    pub fn get(&self, tag: u8) -> Option<&'a [u8]> {
        self.fields().find(|(t, _)| *t == tag).map(|(_, v)| v)
    }
    pub fn str(&self, tag: u8) -> Option<&'a str> {
        core::str::from_utf8(self.get(tag)?).ok()
    }
    pub fn string(&self, tag: u8) -> String {
        String::from(self.str(tag).unwrap_or(""))
    }
    pub fn u64(&self, tag: u8) -> Option<u64> {
        Some(u64::from_le_bytes(self.get(tag)?.try_into().ok()?))
    }
    pub fn u32(&self, tag: u8) -> Option<u32> {
        Some(u32::from_le_bytes(self.get(tag)?.try_into().ok()?))
    }
    pub fn u8(&self, tag: u8) -> Option<u8> {
        self.get(tag)?.first().copied()
    }
}

pub struct Fields<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u8, &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.len() < 5 {
            return None;
        }
        let tag = self.rest[0];
        let len = u32::from_le_bytes(self.rest[1..5].try_into().ok()?) as usize;
        let value = self.rest.get(5..5 + len)?;
        self.rest = &self.rest[5 + len..];
        Some((tag, value))
    }
}

/// The first message every server receives on its bootstrap channel: named
/// handles (attached to the message in order) and named configuration blobs.
pub mod bootstrap {
    pub const KIND: u8 = 0xB0;
    /// A handle name; the n-th HANDLE field names the n-th attached handle.
    pub const HANDLE: u8 = 1;
    pub const CONFIG_KEY: u8 = 2;
    pub const CONFIG_VALUE: u8 = 3;
}

/// Conductor → glass: updates to the Atrium frame model.
pub mod ui {
    pub const SET_PROMPT: u8 = 0x10; // TEXT, CURSOR, FOCUSED
    pub const ADD_MESSAGE: u8 = 0x11; // SPEAKER, TEXT
    pub const APPEND_TEXT: u8 = 0x12; // TEXT (appended to the last message)
    pub const SET_STREAMING: u8 = 0x13; // FLAG
    pub const SET_SEAL: u8 = 0x14; // TEXT (grants), STATUS
    pub const SET_CARD: u8 = 0x15; // INDEX, TITLE, then KEY/VALUE pairs
    pub const SET_LAST_TEXT: u8 = 0x16; // TEXT (replaces the last message)

    pub const TEXT: u8 = 1;
    pub const CURSOR: u8 = 2;
    pub const FOCUSED: u8 = 3;
    pub const SPEAKER: u8 = 4;
    pub const FLAG: u8 = 5;
    pub const STATUS: u8 = 6;
    pub const INDEX: u8 = 7;
    pub const TITLE: u8 = 8;
    pub const KEY: u8 = 9;
    pub const VALUE: u8 = 10;

    pub const SPEAKER_YOU: u8 = 0;
    pub const SPEAKER_CLAUDE: u8 = 1;
    pub const SPEAKER_SYSTEM: u8 = 2;
}

/// Input driver → conductor.
pub mod input {
    /// A key changed state: CODE (Linux key code), PRESSED (0/1/2 = repeat).
    pub const KEY: u8 = 0x20;
    /// A printable character from the active layout: TEXT.
    pub const TEXT: u8 = 0x21;

    pub const CODE: u8 = 1;
    pub const PRESSED: u8 = 2;
    pub const CHAR: u8 = 3;

    pub const KEY_ESC: u16 = 1;
    pub const KEY_BACKSPACE: u16 = 14;
    pub const KEY_TAB: u16 = 15;
    pub const KEY_ENTER: u16 = 28;
    pub const KEY_LEFTCTRL: u16 = 29;
    pub const KEY_LEFTSHIFT: u16 = 42;
    pub const KEY_RIGHTSHIFT: u16 = 54;
    pub const KEY_LEFTALT: u16 = 56;
    pub const KEY_HOME: u16 = 102;
    pub const KEY_UP: u16 = 103;
    pub const KEY_LEFT: u16 = 105;
    pub const KEY_RIGHT: u16 = 106;
    pub const KEY_END: u16 = 107;
    pub const KEY_DOWN: u16 = 108;
    pub const KEY_DELETE: u16 = 111;
}

/// Conductor ↔ netd: a small socket protocol over a channel.
pub mod net {
    // Requests (conductor → netd), each carries REQ (u32 request id).
    pub const RESOLVE: u8 = 0x30; // HOST
    pub const CONNECT: u8 = 0x31; // ADDR (u32 IPv4, network order bytes), PORT
    pub const SEND: u8 = 0x32; // SOCK, DATA
    pub const CLOSE: u8 = 0x33; // SOCK
    pub const STATUS: u8 = 0x34; // (no fields): reply with STATUS_REPLY
    // Replies / events (netd → conductor).
    pub const RESOLVED: u8 = 0x40; // REQ, ADDR or ERROR
    pub const CONNECTED: u8 = 0x41; // REQ, SOCK or ERROR
    pub const DATA: u8 = 0x42; // SOCK, DATA (received bytes)
    pub const CLOSED: u8 = 0x43; // SOCK, ERROR (optional)
    pub const SENT: u8 = 0x44; // REQ, SOCK
    pub const STATUS_REPLY: u8 = 0x45; // ADDR (own), TEXT
    pub const LINK_UP: u8 = 0x46; // ADDR, TEXT (unsolicited when DHCP completes)

    pub const REQ: u8 = 1;
    pub const HOST: u8 = 2;
    pub const ADDR: u8 = 3;
    pub const PORT: u8 = 4;
    pub const SOCK: u8 = 5;
    pub const DATA_FIELD: u8 = 6;
    pub const ERROR: u8 = 7;
    pub const TEXT: u8 = 8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let msg = Writer::new(7).str(1, "hello").u64(2, 42).bytes(3, &[1, 2, 3]).finish();
        let r = Reader::new(&msg).unwrap();
        assert_eq!(r.kind, 7);
        assert_eq!(r.str(1), Some("hello"));
        assert_eq!(r.u64(2), Some(42));
        assert_eq!(r.get(3), Some(&[1u8, 2, 3][..]));
        assert_eq!(r.get(9), None);
        assert_eq!(r.fields().count(), 3);
    }

    #[test]
    fn truncated_input_is_safe() {
        let msg = Writer::new(1).str(1, "abcdef").finish();
        for n in 0..msg.len() {
            if let Some(r) = Reader::new(&msg[..n]) {
                let _ = r.fields().count();
            }
        }
    }
}
