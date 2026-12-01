//! Changesets and journal entries on the wire (broker ↔ vaultd), as nested
//! TLV messages. Kept here, next to the types, so both ends agree.

use crate::broker::Entry;
use crate::change::{Changeset, Op};
use alloc::string::String;
use alloc::vec::Vec;
use proto::{Reader, Writer};

const OP_SET: u8 = 1;
const OP_DELETE: u8 = 2;
const OP_CREATE: u8 = 3;
const OP_APPEND: u8 = 4;
const OP_WRITE: u8 = 5;
const OP_EXPORT: u8 = 6;

// Field tags inside the nested messages.
const KIND: u8 = 1;
const ID: u8 = 2;
const VERSION: u8 = 3;
const TYPE: u8 = 4;
const KEY: u8 = 5;
const VALUE: u8 = 6;
const TEXT: u8 = 7;
const PROGRAM: u8 = 8;
const SUMMARY: u8 = 9;
const OP: u8 = 10;

fn props(r: &Reader) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut key = None;
    for (tag, v) in r.fields() {
        let s = String::from_utf8_lossy(v).into_owned();
        match tag {
            KEY => key = Some(s),
            VALUE => {
                if let Some(k) = key.take() {
                    out.push((k, s));
                }
            }
            _ => {}
        }
    }
    out
}

fn with_props(mut w: Writer, props: &[(String, String)]) -> Writer {
    for (k, v) in props {
        w = w.str(KEY, k).str(VALUE, v);
    }
    w
}

pub fn changeset(cs: &Changeset) -> Vec<u8> {
    let mut w = Writer::new(0).str(PROGRAM, &cs.program).str(SUMMARY, &cs.summary);
    for op in &cs.ops {
        let o = match op {
            Op::Set { id, version, props } => with_props(Writer::new(0).u8(KIND, OP_SET).u64(ID, *id).u32(VERSION, *version), props),
            Op::Delete { id, version } => Writer::new(0).u8(KIND, OP_DELETE).u64(ID, *id).u32(VERSION, *version),
            Op::Create { ty, props, content } => with_props(Writer::new(0).u8(KIND, OP_CREATE).str(TYPE, ty), props).str(TEXT, content),
            Op::Append { id, version, text } => Writer::new(0).u8(KIND, OP_APPEND).u64(ID, *id).u32(VERSION, *version).str(TEXT, text),
            Op::Write { id, version, content } => Writer::new(0).u8(KIND, OP_WRITE).u64(ID, *id).u32(VERSION, *version).str(TEXT, content),
            Op::Export { id } => Writer::new(0).u8(KIND, OP_EXPORT).u64(ID, *id),
        };
        w = w.bytes(OP, &o.finish());
    }
    w.finish()
}

pub fn read_changeset(data: &[u8]) -> Option<Changeset> {
    let r = Reader::new(data)?;
    let mut ops = Vec::new();
    for (tag, v) in r.fields() {
        if tag != OP {
            continue;
        }
        let o = Reader::new(v)?;
        let (id, version) = (o.u64(ID).unwrap_or(0), o.u32(VERSION).unwrap_or(0));
        ops.push(match o.u8(KIND)? {
            OP_SET => Op::Set { id, version, props: props(&o) },
            OP_DELETE => Op::Delete { id, version },
            OP_CREATE => Op::Create { ty: o.string(TYPE), props: props(&o), content: o.string(TEXT) },
            OP_APPEND => Op::Append { id, version, text: o.string(TEXT) },
            OP_WRITE => Op::Write { id, version, content: o.string(TEXT) },
            OP_EXPORT => Op::Export { id },
            _ => return None,
        });
    }
    Some(Changeset { program: r.string(PROGRAM), summary: r.string(SUMMARY), ops })
}

pub fn entry(e: &Entry) -> Vec<u8> {
    with_props(Writer::new(0), &e.to_props(0)).finish()
}

pub fn read_entry(data: &[u8]) -> Option<Entry> {
    Some(Entry::from_props(&props(&Reader::new(data)?)))
}

const DIFF_KIND: u8 = 11;
const CONTENT_CHANGED: u8 = 12;
const BEFORE: u8 = 13;
const AFTER: u8 = 14;

pub fn diff(d: &crate::diff::Diff) -> Vec<u8> {
    use crate::diff::Kind;
    let kind = match d.kind {
        Kind::Created => 1,
        Kind::Deleted => 2,
        Kind::Changed => 3,
        Kind::Restored => 4,
        Kind::Exported => 5,
    };
    let mut w = Writer::new(0).u64(ID, d.id).str(TEXT, &d.title).u8(DIFF_KIND, kind).u8(CONTENT_CHANGED, d.content as u8);
    for (k, a, b) in &d.props {
        w = w.str(KEY, k).str(BEFORE, a).str(AFTER, b);
    }
    w.finish()
}

pub fn read_diff(data: &[u8]) -> Option<crate::diff::Diff> {
    use crate::diff::Kind;
    let r = Reader::new(data)?;
    let kind = match r.u8(DIFF_KIND)? {
        1 => Kind::Created,
        2 => Kind::Deleted,
        4 => Kind::Restored,
        5 => Kind::Exported,
        _ => Kind::Changed,
    };
    let mut props = Vec::new();
    let (mut k, mut a) = (None, None);
    for (tag, v) in r.fields() {
        let s = String::from_utf8_lossy(v).into_owned();
        match tag {
            KEY => k = Some(s),
            BEFORE => a = Some(s),
            AFTER => {
                if let (Some(key), Some(before)) = (k.take(), a.take()) {
                    props.push((key, before, s));
                }
            }
            _ => {}
        }
    }
    Some(crate::diff::Diff { id: r.u64(ID).unwrap_or(0), title: r.string(TEXT), kind, props, content: r.u8(CONTENT_CHANGED) == Some(1) })
}
