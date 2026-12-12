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
    /// The Seal timeline: TEXT/FLAG(undone) pairs, oldest first; CURSOR = selected.
    pub const SET_TIMELINE: u8 = 0x17;
    /// Removes every message (the conversation is a short control channel).
    pub const CLEAR_MESSAGES: u8 = 0x18;
    /// TEXT: link and network status, shown in the top bar.
    pub const SET_STATUS: u8 = 0x19;
    /// The workstreams: TEXT per name, INDEX = the active one.
    pub const SET_WORKSTREAMS: u8 = 0x1A;
    /// Broker only: FLAG 1 = screen off (the lid is closed), 0 = back on.
    pub const BLANK: u8 = 0x1B;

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
    /// SET_CARD as a table: COLUMN names, then CELLs row by row, then FOOTER.
    pub const COLUMN: u8 = 11;
    pub const CELL: u8 = 12;
    pub const FOOTER: u8 = 13;
    /// The editor's caret in a text card: line and column.
    pub const CARET_ROW: u8 = 14;
    pub const CARET_COL: u8 = 15;
    /// The card is a kept lens.
    pub const PINNED: u8 = 16;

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
    /// The consent chord (Ctrl+Alt+Enter). Sent only to the broker, never to
    /// the conductor: words typed into the Prompt can't approve anything.
    pub const CHORD: u8 = 0x22;
    /// Broker → inputd: FLAG 1 = every key goes to the broker (a passphrase
    /// is being typed), 0 = back to normal.
    pub const SECURE: u8 = 0x23;
    /// inputd → broker: the chord was pressed on a keyboard plugged in after
    /// startup, which can type but not approve (a USB device that says it is
    /// a keyboard could otherwise approve on its own).
    pub const CHORD_REFUSED: u8 = 0x24;
    pub const FLAG: u8 = 4;
    /// On KEY from usbd: 1 if the keyboard was there at startup.
    pub const TRUSTED: u8 = 5;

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

/// mediad ↔ conductor: removable media (USB-stick stand-in) and import.
pub mod media {
    pub const MEDIUM: u8 = 0x70; // SERIAL, LABEL, FILES, BYTES | ERROR
    pub const IMPORT: u8 = 0x71; // REQ, CAUSE
    pub const PROGRESS: u8 = 0x72; // REQ, DONE, FILES
    pub const IMPORTED: u8 = 0x73; // REQ, DONE, BYTES, CAUSE, SUMMARY | ERROR
    /// Broker → mediad: write one file onto the medium: REQ, PATH, CONTENT, MODIFIED.
    pub const EXPORT_FILE: u8 = 0x74;
    /// Broker → mediad: that was all of them: REQ → EXPORT_DONE.
    pub const EXPORT_END: u8 = 0x75;
    /// mediad → broker: REQ, DONE (files written) | ERROR.
    pub const EXPORT_DONE: u8 = 0x76;
    /// mediad → conductor: the medium was unplugged: SERIAL, LABEL.
    pub const REMOVED: u8 = 0x77;
    /// Broker → mediad: send a file from the stick: REQ, PATH.
    pub const READ_FILE: u8 = 0x78;
    /// mediad → broker: REQ, OFFSET, CONTENT (1 MiB at a time).
    pub const FILE_DATA: u8 = 0x79;
    /// mediad → broker: REQ, BYTES | ERROR.
    pub const FILE_END: u8 = 0x7A;
    pub const OFFSET: u8 = 13;
    /// On MEDIUM: the size of an Atrium update on the stick, if there is one.
    pub const UPDATE: u8 = 14;
    /// Where an update is looked for on a stick.
    pub const UPDATE_FILE: &str = "atrium-update.img";

    pub const REQ: u8 = 1;
    pub const SERIAL: u8 = 2;
    pub const LABEL: u8 = 3;
    pub const FILES: u8 = 4;
    pub const BYTES: u8 = 5;
    pub const CAUSE: u8 = 6;
    pub const DONE: u8 = 7;
    pub const SUMMARY: u8 = 8;
    pub const ERROR: u8 = 9;
    pub const PATH: u8 = 10;
    pub const CONTENT: u8 = 11;
    /// "YYYY-MM-DDTHH:MM:SS"
    pub const MODIFIED: u8 = 12;
}

/// Keel's ACPI thread ↔ the broker: power events, and switching off.
/// The channel itself is the permission: only the broker holds it.
pub mod power {
    /// Keel → broker: the power button was pressed.
    pub const BUTTON: u8 = 0xC0;
    /// Keel → broker: the lid moved: FLAG 1 open, 0 closed.
    pub const LID: u8 = 0xC1;
    /// Keel → broker, once at start: what was found: TEXT.
    pub const READY: u8 = 0xC2;
    /// Broker → Keel: switch off (ACPI S5).
    pub const OFF: u8 = 0xC8;
    /// Broker → Keel: restart.
    pub const REBOOT: u8 = 0xC9;

    pub const FLAG: u8 = 1;
    pub const TEXT: u8 = 2;
}

/// usbd → mediad: USB mass storage. Events on one channel (ATTACHED,
/// DETACHED); block requests and their replies on another, so a reply can't
/// be confused with an event.
pub mod usb {
    /// A stick is ready: SERIAL, LABEL, SECTORS, BLOCK (bytes per sector).
    pub const ATTACHED: u8 = 0xA0;
    /// It was unplugged: SERIAL. Requests in flight fail.
    pub const DETACHED: u8 = 0xA1;
    /// mediad → usbd: REQ, SECTOR, COUNT → DATA.
    pub const READ: u8 = 0xA2;
    /// mediad → usbd: REQ, SECTOR, DATA → DONE.
    pub const WRITE: u8 = 0xA3;
    /// mediad → usbd: REQ → DONE (the device's cache is on the medium).
    pub const FLUSH: u8 = 0xA4;
    /// usbd → mediad: REQ, DATA.
    pub const DATA: u8 = 0xA8;
    /// usbd → mediad: REQ | REQ, ERROR.
    pub const DONE: u8 = 0xA9;

    pub const REQ: u8 = 1;
    pub const SERIAL: u8 = 2;
    pub const LABEL: u8 = 3;
    pub const SECTORS: u8 = 4;
    pub const BLOCK: u8 = 5;
    pub const SECTOR: u8 = 6;
    pub const COUNT: u8 = 7;
    pub const DATA_FIELD: u8 = 8;
    pub const ERROR: u8 = 9;
    /// Largest READ or WRITE, in bytes.
    pub const MAX_IO: usize = 64 * 1024;
}

/// Clients ↔ vaultd: the object store.
/// Conductor ↔ warden (the broker). Every request carries REQ; events from
/// the warden carry REQ 0.
pub mod warden {
    /// Run a program for AGENT ("reflex"): PROGRAM, [TITLE], AGENT → RESULT.
    pub const RUN: u8 = 0x80;
    /// Run one of Claude's tool calls: NAME, INPUT (JSON) → RESULT.
    pub const TOOL: u8 = 0x81;
    /// The person said "undo" → RESULT.
    pub const UNDO: u8 = 0x82;
    /// The person declined the pending change → RESULT.
    pub const REJECT: u8 = 0x83;
    /// A new request from the person begins: TEXT (taint resets; Reflex may
    /// learn from the turn that just ended) → OK.
    pub const TURN: u8 = 0x84;
    /// An effect made elsewhere: CAUSE, SUMMARY, COUNT → OK.
    pub const RECORD: u8 = 0x85;
    /// The Vault's schema for Claude's system prompt → RESULT (TEXT).
    pub const SCHEMA: u8 = 0x86;
    /// Save one conversation message: WORKSTREAM, ROLE, SEQ, TITLE, CONTENT, ACTOR, CAUSE → OK.
    pub const SAVE: u8 = 0x87;
    /// The saved conversation of WORKSTREAM, in order → ITEMS (CONTENT each).
    pub const HISTORY: u8 = 0x88;
    /// TEXT the person typed, if it is a Reflex built-in (undo, keep this,
    /// open NAME, unpin NAME, /do PROGRAM…) → RESULT; FAILED if not local.
    pub const LOCAL: u8 = 0x89;
    /// Start editing the opened text object on the canvas → RESULT (TEXT = its title).
    pub const EDIT: u8 = 0x8A;
    /// A key for the editor: CODE (input key code) or CHAR → OK.
    pub const KEY: u8 = 0x8B;
    /// Stop editing, saving a revision if anything changed → RESULT.
    pub const STOP: u8 = 0x8C;
    /// Start scrubbing the Seal timeline at the newest entry → RESULT.
    pub const SCRUB: u8 = 0x8D;
    /// A key while scrubbing: CODE (←/→/↑/↓ move, Enter undoes or redoes) → RESULT.
    pub const SCRUB_KEY: u8 = 0x8E;
    /// Stop scrubbing → OK.
    pub const SCRUB_END: u8 = 0x8F;

    pub const RESULT: u8 = 0x90; // TEXT (for the model), LINE (benchmark), ERROR
    pub const OK: u8 = 0x91;
    pub const ITEMS: u8 = 0x92; // ITEM*
    /// Event: the person approved the pending change with the chord: TEXT, LINE.
    pub const APPROVED: u8 = 0x93;
    pub const FAILED: u8 = 0x9F; // TEXT

    pub const REQ: u8 = 1;
    pub const PROGRAM: u8 = 2;
    pub const TITLE: u8 = 3;
    pub const AGENT: u8 = 4;
    pub const NAME: u8 = 5;
    pub const INPUT: u8 = 6;
    pub const TEXT: u8 = 7;
    pub const LINE: u8 = 8;
    pub const ERROR: u8 = 9;
    pub const CAUSE: u8 = 10;
    pub const SUMMARY: u8 = 11;
    pub const COUNT: u8 = 12;
    pub const ROLE: u8 = 13;
    pub const SEQ: u8 = 14;
    pub const CONTENT: u8 = 15;
    pub const ACTOR: u8 = 16;
    pub const WORKSTREAM: u8 = 17;
    pub const ITEM: u8 = 18;
    pub const CODE: u8 = 19;
    pub const CHAR: u8 = 20;
}

pub mod vault {
    // Requests; every request carries REQ.
    pub const PUT: u8 = 0x50; // [ID], TYPE, KEY/VALUE*, CONTENT, ACTOR, CAUSE, [DELETED]
    pub const GET: u8 = 0x51; // ID, [VERSION]
    pub const QUERY: u8 = 0x52; // [TYPE], COND*, [TEXT], [ORDER, DESC], [LIMIT]
    pub const HISTORY: u8 = 0x53; // ID
    pub const REVERT: u8 = 0x54; // CAUSE, ACTOR, NEW_CAUSE
    pub const STATS: u8 = 0x55;
    /// A changeset and its journal record, applied atomically: CHANGESET, ENTRY → COUNT.
    pub const APPLY: u8 = 0x56;
    /// Undo TARGET's cause, record ENTRY, mark TARGET undone, atomically → COUNT, CONFLICTS.
    pub const UNDO: u8 = 0x57;
    /// Record ENTRY (an effect made elsewhere, e.g. an import).
    pub const RECORD: u8 = 0x58;
    /// The journal, oldest first → RESULTS with ITEM = entry.
    pub const JOURNAL: u8 = 0x59;
    /// What CAUSE did to each object → RESULTS with ITEM = diff.
    pub const DIFF: u8 = 0x5A;
    /// Unlock an encrypted vault (or, if new, create it): TEXT = passphrase → OK.
    pub const UNLOCK: u8 = 0x5B;
    /// → OK, FLAG: 0 open, 1 locked (needs its passphrase), 2 new (choose one).
    pub const LOCK_STATE: u8 = 0x5C;
    /// The running system is up: mark its A/B slot good → OK with TEXT.
    pub const BOOT_GOOD: u8 = 0x5D;
    /// Writes a system image into the slot that isn't running and makes it
    /// next to boot, on trial: FLAG 0 = begin (COUNT = size), 1 = data (ID =
    /// offset, CONTENT), 2 = end → OK with TEXT. Broker only.
    pub const INSTALL: u8 = 0x5E;
    /// A TPM-sealed Vault whose startup changed: TEXT = recovery key, VALUE
    /// = the new passphrase → OK (the key is sealed again).
    pub const RECOVER: u8 = 0x5F;
    // Replies; every reply carries REQ.
    pub const OK: u8 = 0x60; // ID, VERSION (put) | COUNT, CONFLICTS (revert) | stats fields
    pub const OBJECT: u8 = 0x61; // ID, VERSION, TYPE, KEY/VALUE*, CONTENT, ACTOR, CAUSE, TIME, DELETED
    pub const RESULTS: u8 = 0x62; // ITEM* (each a nested OBJECT message without CONTENT, with SNIPPET)
    pub const ERROR: u8 = 0x6F; // ERROR (text)

    pub const REQ: u8 = 1;
    pub const ID: u8 = 2;
    pub const VERSION: u8 = 3;
    pub const TYPE: u8 = 4;
    pub const KEY: u8 = 5;
    pub const VALUE: u8 = 6;
    pub const CONTENT: u8 = 7;
    pub const ACTOR: u8 = 8;
    pub const CAUSE: u8 = 9;
    pub const TIME: u8 = 10;
    pub const DELETED: u8 = 11;
    pub const TEXT: u8 = 12;
    /// op byte ('=', '~' contains, '[' range), key, 0, value[, 0, hi]
    pub const COND: u8 = 13;
    pub const ORDER: u8 = 14;
    pub const DESC: u8 = 15;
    pub const LIMIT: u8 = 16;
    pub const ITEM: u8 = 17;
    pub const COUNT: u8 = 18;
    pub const ERROR_TEXT: u8 = 19;
    pub const SNIPPET: u8 = 20;
    pub const NEW_CAUSE: u8 = 21;
    pub const CONFLICTS: u8 = 22;
    pub const USED: u8 = 23;
    pub const CAPACITY: u8 = 24;
    pub const OBJECTS: u8 = 25;
    pub const VERSIONS: u8 = 26;
    /// shell::wire encodings.
    pub const CHANGESET: u8 = 27;
    pub const ENTRY: u8 = 28;
    pub const TARGET: u8 = 29;
    pub const FLAG: u8 = 30;

    use super::{Reader, Writer};
    use alloc::string::String;
    use alloc::vec::Vec;

    /// An object version as carried on the wire (content optional).
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Object {
        pub id: u64,
        pub version: u32,
        pub ty: String,
        pub props: Vec<(String, String)>,
        pub content: Option<Vec<u8>>,
        pub snippet: String,
        pub actor: String,
        pub cause: String,
        pub time: u64,
        pub deleted: bool,
    }

    impl Object {
        pub fn prop(&self, key: &str) -> Option<&str> {
            self.props.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
        }

        pub fn write(&self, mut w: Writer) -> Writer {
            w = w.u64(ID, self.id).u32(VERSION, self.version).str(TYPE, &self.ty);
            for (k, v) in &self.props {
                w = w.str(KEY, k).str(VALUE, v);
            }
            if let Some(c) = &self.content {
                w = w.bytes(CONTENT, c);
            }
            w.str(SNIPPET, &self.snippet)
                .str(ACTOR, &self.actor)
                .str(CAUSE, &self.cause)
                .u64(TIME, self.time)
                .u8(DELETED, self.deleted as u8)
        }

        pub fn read(r: &Reader) -> Object {
            let mut props = Vec::new();
            let mut key: Option<String> = None;
            for (tag, v) in r.fields() {
                match tag {
                    KEY => key = Some(String::from_utf8_lossy(v).into_owned()),
                    VALUE => {
                        if let Some(k) = key.take() {
                            props.push((k, String::from_utf8_lossy(v).into_owned()));
                        }
                    }
                    _ => {}
                }
            }
            Object {
                id: r.u64(ID).unwrap_or(0),
                version: r.u32(VERSION).unwrap_or(0),
                ty: r.string(TYPE),
                props,
                content: r.get(CONTENT).map(|c| c.to_vec()),
                snippet: r.string(SNIPPET),
                actor: r.string(ACTOR),
                cause: r.string(CAUSE),
                time: r.u64(TIME).unwrap_or(0),
                deleted: r.u8(DELETED).unwrap_or(0) != 0,
            }
        }
    }

    /// Encodes a query condition for the COND field.
    pub fn cond(op: u8, key: &str, value: &str, hi: Option<&str>) -> Vec<u8> {
        let mut c = Vec::with_capacity(key.len() + value.len() + 4);
        c.push(op);
        c.extend_from_slice(key.as_bytes());
        c.push(0);
        c.extend_from_slice(value.as_bytes());
        if let Some(h) = hi {
            c.push(0);
            c.extend_from_slice(h.as_bytes());
        }
        c
    }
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

/// A Weft skill in its own process (weftrun) and the broker that started
/// it. The broker sends START; the runner asks FIND, CONTENT and ARG of the
/// broker (which answers from the Vault through the skill's capabilities)
/// and ends with DONE or STOPPED.
pub mod skill {
    /// SOURCE, TODAY, FUEL, ALLOC.
    pub const START: u8 = 0xB0;
    /// TYPE, PROGRAM → OBJS (OBJ*) or FAILED.
    pub const FIND: u8 = 0xB1;
    /// ID → TEXT or FAILED.
    pub const CONTENT: u8 = 0xB2;
    /// NAME → TEXT, or NONE.
    pub const ARG: u8 = 0xB3;
    /// VALUE (as shown), WRITE*, READ (u64s), FUEL.
    pub const DONE: u8 = 0xB4;
    /// LINE, COL, CODE, MSG, HINT.
    pub const STOPPED: u8 = 0xB5;
    pub const OBJS: u8 = 0xB6;
    pub const TEXT_REPLY: u8 = 0xB7;
    pub const NONE: u8 = 0xB8;
    pub const FAILED: u8 = 0xBF;

    pub const SOURCE: u8 = 1;
    pub const TODAY: u8 = 2;
    pub const FUEL: u8 = 3;
    pub const ALLOC: u8 = 4;
    pub const TYPE: u8 = 5;
    pub const PROGRAM: u8 = 6;
    pub const ID: u8 = 7;
    pub const NAME: u8 = 8;
    pub const TEXT: u8 = 9;
    pub const OBJ: u8 = 10;
    pub const VALUE: u8 = 11;
    pub const WRITE: u8 = 12;
    pub const READ: u8 = 13;
    pub const LINE: u8 = 14;
    pub const COL: u8 = 15;
    pub const CODE: u8 = 16;
    pub const MSG: u8 = 17;
    pub const HINT: u8 = 18;
    pub const VERSION: u8 = 19;
    pub const KEY: u8 = 20;
    pub const PROP: u8 = 21;
}
