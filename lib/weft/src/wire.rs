//! How a run crosses a process boundary (proto::skill): the broker starts a
//! skill in its own address space and answers its Vault reads; the runner
//! sends back what the run produced.

use crate::{Error, Limits, Obj, Outcome, Pos, Value, Write};
use alloc::string::String;
use alloc::vec::Vec;
use proto::skill as t;
use proto::{Reader, Writer};

pub fn start(src: &str, today: &str, limits: Limits) -> Vec<u8> {
    Writer::new(t::START).str(t::SOURCE, src).str(t::TODAY, today).u64(t::FUEL, limits.fuel).u64(t::ALLOC, limits.alloc as u64).finish()
}

/// (source, today, limits).
pub fn read_start(msg: &[u8]) -> Option<(String, String, Limits)> {
    let r = Reader::new(msg)?;
    (r.kind == t::START).then(|| (r.string(t::SOURCE), r.string(t::TODAY), Limits { fuel: r.u64(t::FUEL).unwrap_or(0), alloc: r.u64(t::ALLOC).unwrap_or(0) as usize }))
}

fn obj(o: &Obj) -> Vec<u8> {
    let mut w = Writer::new(0).u64(t::ID, o.id).u32(t::VERSION, o.version).str(t::TYPE, &o.ty);
    for (k, v) in &o.props {
        w = w.str(t::KEY, k).str(t::PROP, v);
    }
    w.finish()
}

fn read_obj(b: &[u8]) -> Option<Obj> {
    let r = Reader::new(b)?;
    let mut props = Vec::new();
    let mut key = None;
    for (tag, v) in r.fields() {
        let s = String::from_utf8_lossy(v).into_owned();
        match tag {
            t::KEY => key = Some(s),
            t::PROP => props.push((key.take()?, s)),
            _ => {}
        }
    }
    Some(Obj { id: r.u64(t::ID)?, version: r.u32(t::VERSION)?, ty: r.string(t::TYPE), props })
}

pub fn objs(found: &Result<Vec<Obj>, String>) -> Vec<u8> {
    match found {
        Ok(os) => os.iter().fold(Writer::new(t::OBJS), |w, o| w.bytes(t::OBJ, &obj(o))).finish(),
        Err(e) => Writer::new(t::FAILED).str(t::TEXT, e).finish(),
    }
}

pub fn read_objs(msg: &[u8]) -> Result<Vec<Obj>, String> {
    let r = Reader::new(msg).ok_or("an empty reply")?;
    if r.kind != t::OBJS {
        return Err(r.string(t::TEXT));
    }
    r.fields().filter(|(tag, _)| *tag == t::OBJ).map(|(_, b)| read_obj(b).ok_or_else(|| String::from("a malformed object"))).collect()
}

pub fn text(v: &Result<String, String>) -> Vec<u8> {
    match v {
        Ok(s) => Writer::new(t::TEXT_REPLY).str(t::TEXT, s).finish(),
        Err(e) => Writer::new(t::FAILED).str(t::TEXT, e).finish(),
    }
}

pub fn read_text(msg: &[u8]) -> Result<String, String> {
    let r = Reader::new(msg).ok_or("an empty reply")?;
    if r.kind == t::TEXT_REPLY { Ok(r.string(t::TEXT)) } else { Err(r.string(t::TEXT)) }
}

fn write(w: &Write) -> Vec<u8> {
    let (kind, id, version, ty) = match w {
        Write::Set { id, version, ty, .. } => (1, *id, *version, ty),
        Write::Create { ty, .. } => (2, 0, 0, ty),
        Write::Delete { id, version, ty } => (3, *id, *version, ty),
        Write::Append { id, version, ty, .. } => (4, *id, *version, ty),
    };
    let mut out = Writer::new(kind).u64(t::ID, id).u32(t::VERSION, version).str(t::TYPE, ty);
    match w {
        Write::Set { key, value, .. } => out = out.str(t::KEY, key).str(t::PROP, value),
        Write::Create { props, content, .. } => {
            for (k, v) in props {
                out = out.str(t::KEY, k).str(t::PROP, v);
            }
            out = out.str(t::TEXT, content);
        }
        Write::Append { text, .. } => out = out.str(t::TEXT, text),
        Write::Delete { .. } => {}
    }
    out.finish()
}

fn read_write(b: &[u8]) -> Option<Write> {
    let o = read_obj(b)?;
    let r = Reader::new(b)?;
    let (id, version, ty) = (o.id, o.version, o.ty);
    Some(match r.kind {
        1 => {
            let (key, value) = o.props.into_iter().next()?;
            Write::Set { id, version, ty, key, value }
        }
        2 => Write::Create { ty, props: o.props, content: r.string(t::TEXT) },
        3 => Write::Delete { id, version, ty },
        4 => Write::Append { id, version, ty, text: r.string(t::TEXT) },
        _ => return None,
    })
}

/// The run's end. The value travels as it is shown, which is all the
/// broker uses of it.
pub fn done(result: &Result<Outcome, Error>) -> Vec<u8> {
    match result {
        Ok(o) => {
            let read: Vec<u8> = o.read.iter().flat_map(|id| id.to_le_bytes()).collect();
            let w = Writer::new(t::DONE).str(t::VALUE, &o.value.show()).bytes(t::READ, &read).u64(t::FUEL, o.fuel_used);
            o.writes.iter().fold(w, |w, x| w.bytes(t::WRITE, &write(x))).finish()
        }
        Err(e) => Writer::new(t::STOPPED).u32(t::LINE, e.pos.line).u32(t::COL, e.pos.col).str(t::CODE, e.code).str(t::MSG, &e.msg).str(t::HINT, &e.hint).finish(),
    }
}

const CODES: [&str; 8] = ["syntax", "type", "number", "runtime", "fuel", "memory", "query", "capability"];

pub fn read_done(msg: &[u8]) -> Option<Result<Outcome, Error>> {
    let r = Reader::new(msg)?;
    match r.kind {
        t::DONE => {
            let read = r.get(t::READ)?.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
            let writes = r.fields().filter(|(tag, _)| *tag == t::WRITE).map(|(_, b)| read_write(b)).collect::<Option<Vec<_>>>()?;
            Some(Ok(Outcome { value: Value::Text(r.string(t::VALUE)), writes, read, fuel_used: r.u64(t::FUEL)? }))
        }
        t::STOPPED => {
            let code = r.str(t::CODE)?;
            let code = CODES.iter().find(|c| **c == code).copied().unwrap_or("runtime");
            Some(Err(Error { pos: Pos { line: r.u32(t::LINE)?, col: r.u32(t::COL)? }, code, msg: r.string(t::MSG), hint: r.string(t::HINT) }))
        }
        _ => None,
    }
}
