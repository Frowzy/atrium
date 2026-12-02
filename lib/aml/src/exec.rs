//! Loading and executing AML: one recursive-descent pass that executes
//! as it parses (ACPI 6.5 §20.2 for the grammar, §19.6 for what each
//! operator does).

use crate::name::{self, NameRef, join};
use crate::{Aml, Code, Error, FieldUnit, Host, Object, Result, Value};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

/// One method invocation (or a table being loaded).
pub(crate) struct Frame {
    pub scope: String,
    pub locals: [Value; 8],
    pub args: Vec<Value>,
    /// Names a method created; they go away when it returns.
    created: Vec<String>,
    load: bool,
}

impl Frame {
    pub(crate) fn new(scope: String) -> Frame {
        Frame { scope, locals: Default::default(), args: Vec::new(), created: Vec::new(), load: false }
    }
}

enum Flow {
    Next,
    Return(Value),
    Break,
    Continue,
}

/// Something a value can be stored into (a SuperName or Target).
#[derive(Clone, Debug)]
pub(crate) enum Loc {
    Null,
    Local(usize),
    Arg(usize),
    Named(String),
    Debug,
    Element(Box<Loc>, usize),
    /// A computed value with nowhere to write back to.
    Value(Value),
}

/// The bytes being executed and where we are in them.
struct Cur {
    code: alloc::rc::Rc<Vec<u8>>,
    table: usize,
    pos: usize,
}

impl Cur {
    fn byte(&mut self) -> Result<u8> {
        let b = *self.code.get(self.pos).ok_or_else(|| Error::new("unexpected end of AML"))?;
        self.pos += 1;
        Ok(b)
    }
    fn peek(&self) -> Option<u8> {
        self.code.get(self.pos).copied()
    }
    fn peek2(&self) -> Option<u8> {
        self.code.get(self.pos + 1).copied()
    }
    fn le(&mut self, n: usize) -> Result<u64> {
        let b = self.code.get(self.pos..self.pos + n).ok_or_else(|| Error::new("unexpected end of AML"))?;
        self.pos += n;
        Ok(b.iter().rev().fold(0u64, |a, x| a << 8 | *x as u64))
    }
    /// A PkgLength; returns where the package ends.
    fn pkg_end(&mut self) -> Result<usize> {
        let start = self.pos;
        let len = name::pkg_length(&self.code, &mut self.pos).ok_or_else(|| Error::new("bad PkgLength"))?;
        let end = start + len;
        if end > self.code.len() {
            return Err(Error::new(format!("PkgLength runs past the table at {start:#x}")));
        }
        Ok(end)
    }
    fn name(&mut self, scope: &str) -> Result<NameRef> {
        let at = self.pos;
        name::parse(&self.code, &mut self.pos, scope).ok_or_else(|| Error::new(format!("bad NameString at {at:#x}")))
    }
}

const MAX_DEPTH: usize = 64;
const MAX_LOOPS: u64 = 1_000_000;

impl Aml {
    fn trunc(&self, v: u64) -> u64 {
        if self.wide { v } else { v & 0xFFFF_FFFF }
    }
    fn ones(&self) -> u64 {
        self.trunc(u64::MAX)
    }
    fn boolean(&self, b: bool) -> Value {
        Value::Integer(if b { self.ones() } else { 0 })
    }
    fn int_width(&self) -> usize {
        if self.wide { 8 } else { 4 }
    }

    /// Finds a name using the search rules (§5.3): a bare NameSeg is looked
    /// for in the scope, then each parent up to the root.
    pub(crate) fn lookup(&self, scope: &str, n: &NameRef) -> Option<String> {
        let found = if !n.search {
            self.ns.contains_key(&n.path).then(|| n.path.clone())
        } else {
            let mut s = String::from(scope);
            loop {
                let p = join(&s, &n.seg);
                if self.ns.contains_key(&p) {
                    break Some(p);
                }
                if s == "\\" {
                    break None;
                }
                s = name::parent(&s);
            }
        };
        match found.as_ref().and_then(|p| self.ns.get(p)) {
            Some(Object::Alias(target)) => Some(target.clone()),
            _ => found,
        }
    }

    fn define(&mut self, f: &mut Frame, path: String, obj: Object) {
        if !f.load && !self.ns.contains_key(&path) {
            f.created.push(path.clone());
        }
        self.ns.insert(path, obj);
    }

    pub(crate) fn run_code(&mut self, code: Code, scope: &str, args: Vec<Value>, host: &mut dyn Host, load: bool) -> Result<Value> {
        let mut c = Cur { code: self.table(code.table), table: code.table, pos: code.start };
        let mut f = Frame { scope: scope.to_string(), locals: Default::default(), args, created: Vec::new(), load };
        let flow = self.term_list(&mut c, code.end, &mut f, host);
        for n in f.created.drain(..) {
            self.ns.remove(&n);
        }
        match flow? {
            Flow::Return(v) => Ok(v),
            _ => Ok(Value::Uninitialized),
        }
    }

    /// Evaluates a named object: runs a method, reads a field, or returns a value.
    pub(crate) fn call(&mut self, path: &str, args: Vec<Value>, host: &mut dyn Host) -> Result<Value> {
        let obj = self.ns.get(path).cloned().ok_or_else(|| Error::new(format!("{path} doesn't exist")))?;
        match obj {
            Object::Method { code, args: want } => {
                if self.depth >= MAX_DEPTH {
                    return Err(Error::new(format!("calls nested too deeply at {path}")));
                }
                let mut args = args;
                args.resize(want as usize, Value::Uninitialized);
                self.depth += 1;
                let r = self.run_code(code, path, args, host, false);
                self.depth -= 1;
                r.map_err(|e| Error::new(format!("{path}: {}", e.0)))
            }
            Object::Osi => {
                let s = match args.first() {
                    Some(Value::String(s)) => s.clone(),
                    _ => String::new(),
                };
                Ok(self.boolean(osi(&s)))
            }
            Object::Alias(t) => self.call(&t, args, host),
            Object::Name(v) => Ok(v),
            Object::Field { .. } | Object::BufferField { .. } => {
                self.read_field(path, &Frame::new(name::parent(path)), host)
            }
            _ => Ok(Value::Reference(path.to_string())),
        }
    }

    fn term_list(&mut self, c: &mut Cur, end: usize, f: &mut Frame, host: &mut dyn Host) -> Result<Flow> {
        while c.pos < end {
            let flow = self.term(c, end, f, host)?;
            if !matches!(flow, Flow::Next) {
                return Ok(flow);
            }
        }
        Ok(Flow::Next)
    }

    /// Runs a term list inside a new scope (Scope, Device, ...).
    fn in_scope(&mut self, c: &mut Cur, end: usize, scope: String, f: &mut Frame, host: &mut dyn Host) -> Result<Flow> {
        let saved = core::mem::replace(&mut f.scope, scope);
        let flow = self.term_list(c, end, f, host);
        f.scope = saved;
        c.pos = end;
        flow
    }

    fn term(&mut self, c: &mut Cur, list_end: usize, f: &mut Frame, host: &mut dyn Host) -> Result<Flow> {
        let at = c.pos;
        match c.peek().unwrap_or(0) {
            0x10 => {
                c.pos += 1;
                let end = c.pkg_end()?;
                let n = c.name(&f.scope)?;
                let target = self.lookup(&f.scope, &n).unwrap_or(n.path);
                if !self.ns.contains_key(&target) {
                    self.define(f, target.clone(), Object::Scope);
                }
                self.in_scope(c, end, target, f, host)
            }
            0x08 => {
                c.pos += 1;
                let n = c.name(&f.scope)?;
                let v = self.term_arg(c, f, host)?;
                self.define(f, n.path, Object::Name(v));
                Ok(Flow::Next)
            }
            0x14 => {
                c.pos += 1;
                let end = c.pkg_end()?;
                let n = c.name(&f.scope)?;
                let flags = c.byte()?;
                let code = Code { table: c.table, start: c.pos, end };
                self.define(f, n.path, Object::Method { code, args: flags & 7 });
                c.pos = end;
                Ok(Flow::Next)
            }
            0x06 => {
                c.pos += 1;
                let src = c.name(&f.scope)?;
                let alias = c.name(&f.scope)?;
                let target = self.lookup(&f.scope, &src).unwrap_or(src.path);
                self.define(f, alias.path, Object::Alias(target));
                Ok(Flow::Next)
            }
            0x15 => {
                // External: a declaration only.
                c.pos += 1;
                c.name(&f.scope)?;
                c.pos += 2;
                Ok(Flow::Next)
            }
            0x5B => self.ext_term(c, f, host),
            0xA0 => {
                c.pos += 1;
                let end = c.pkg_end()?;
                let pred = self.int_arg(c, f, host)? != 0;
                let has_else = end < list_end && c.code.get(end) == Some(&0xA1);
                if pred {
                    let flow = self.term_list(c, end, f, host)?;
                    c.pos = end;
                    if has_else {
                        c.pos += 1;
                        c.pos = c.pkg_end()?;
                    }
                    Ok(flow)
                } else {
                    c.pos = end;
                    if has_else {
                        c.pos += 1;
                        let else_end = c.pkg_end()?;
                        let flow = self.term_list(c, else_end, f, host)?;
                        c.pos = else_end;
                        return Ok(flow);
                    }
                    Ok(Flow::Next)
                }
            }
            0xA1 => {
                // An Else whose If was true (skipped above) or stray: skip it.
                c.pos += 1;
                c.pos = c.pkg_end()?;
                Ok(Flow::Next)
            }
            0xA2 => {
                c.pos += 1;
                let end = c.pkg_end()?;
                let pred_at = c.pos;
                let mut n = 0u64;
                loop {
                    c.pos = pred_at;
                    if self.int_arg(c, f, host)? == 0 {
                        break;
                    }
                    match self.term_list(c, end, f, host)? {
                        Flow::Break => break,
                        Flow::Return(v) => {
                            c.pos = end;
                            return Ok(Flow::Return(v));
                        }
                        _ => {}
                    }
                    n += 1;
                    if n > MAX_LOOPS {
                        return Err(Error::new(format!("While loop at {at:#x} ran over {MAX_LOOPS} times")));
                    }
                }
                c.pos = end;
                Ok(Flow::Next)
            }
            0xA4 => {
                c.pos += 1;
                let v = self.term_arg(c, f, host)?;
                // Returning a name returns what it refers to.
                let v = match v {
                    Value::Reference(p) if matches!(self.ns.get(&p), Some(Object::Name(_))) => self.call(&p, Vec::new(), host)?,
                    v => v,
                };
                Ok(Flow::Return(v))
            }
            0xA5 => {
                c.pos += 1;
                Ok(Flow::Break)
            }
            0x9F => {
                c.pos += 1;
                Ok(Flow::Continue)
            }
            0xA3 | 0xCC => {
                c.pos += 1;
                Ok(Flow::Next)
            }
            0x86 => {
                c.pos += 1;
                let target = self.super_name(c, f, host)?;
                let v = self.int_arg(c, f, host)?;
                let path = match target {
                    Loc::Named(p) => p,
                    l => match self.read_loc(&l, f, host)? {
                        Value::Reference(p) => p,
                        other => return Err(Error::new(format!("Notify on {other:?}"))),
                    },
                };
                self.notifications.push((path, v));
                Ok(Flow::Next)
            }
            _ => {
                self.term_arg(c, f, host)?;
                Ok(Flow::Next)
            }
        }
    }

    fn ext_term(&mut self, c: &mut Cur, f: &mut Frame, host: &mut dyn Host) -> Result<Flow> {
        let op = c.peek2().unwrap_or(0);
        match op {
            0x82 | 0x85 | 0x83 | 0x84 => {
                c.pos += 2;
                let end = c.pkg_end()?;
                let n = c.name(&f.scope)?;
                let obj = match op {
                    0x82 => Object::Device,
                    0x85 => Object::ThermalZone,
                    0x83 => {
                        c.pos += 6; // ProcID, PblkAddr, PblkLen
                        Object::Processor
                    }
                    _ => {
                        c.pos += 3; // SystemLevel, ResourceOrder
                        Object::PowerResource
                    }
                };
                // A Device may follow a Scope that created it as a plain scope.
                self.define(f, n.path.clone(), obj);
                self.in_scope(c, end, n.path, f, host)
            }
            0x80 => {
                c.pos += 2;
                let n = c.name(&f.scope)?;
                let space = c.byte()?;
                let offset = self.int_arg(c, f, host)?;
                let length = self.int_arg(c, f, host)?;
                self.define(f, n.path, Object::Region { space, offset, length });
                Ok(Flow::Next)
            }
            0x81 | 0x86 | 0x87 => {
                c.pos += 2;
                let end = c.pkg_end()?;
                let unit = match op {
                    0x81 => {
                        let r = c.name(&f.scope)?;
                        FieldUnit::Region(self.lookup(&f.scope, &r).unwrap_or(r.path))
                    }
                    0x86 => {
                        let i = c.name(&f.scope)?;
                        let d = c.name(&f.scope)?;
                        FieldUnit::Index { index: self.lookup(&f.scope, &i).unwrap_or(i.path), data: self.lookup(&f.scope, &d).unwrap_or(d.path) }
                    }
                    _ => {
                        let r = c.name(&f.scope)?;
                        let b = c.name(&f.scope)?;
                        let value = self.int_arg(c, f, host)?;
                        FieldUnit::Bank { region: self.lookup(&f.scope, &r).unwrap_or(r.path), bank: self.lookup(&f.scope, &b).unwrap_or(b.path), value }
                    }
                };
                let flags = c.byte()?;
                self.field_list(c, end, unit, flags, f)?;
                c.pos = end;
                Ok(Flow::Next)
            }
            0x01 => {
                c.pos += 2;
                let n = c.name(&f.scope)?;
                c.pos += 1;
                self.define(f, n.path, Object::Mutex);
                Ok(Flow::Next)
            }
            0x02 => {
                c.pos += 2;
                let n = c.name(&f.scope)?;
                self.define(f, n.path, Object::Event);
                Ok(Flow::Next)
            }
            0x13 => {
                c.pos += 2;
                let src = self.buffer_source(c, f, host)?;
                let bit = self.int_arg(c, f, host)?;
                let bits = self.int_arg(c, f, host)?;
                let n = c.name(&f.scope)?;
                self.define(f, n.path, Object::BufferField { source: src, bit_offset: bit, bit_len: bits });
                Ok(Flow::Next)
            }
            0x21 | 0x22 => {
                c.pos += 2;
                let v = self.int_arg(c, f, host)?;
                if op == 0x21 { host.stall_us(v.min(100)) } else { host.sleep_ms(v.min(10_000)) }
                Ok(Flow::Next)
            }
            0x27 | 0x24 | 0x26 => {
                c.pos += 2;
                self.super_name(c, f, host)?;
                Ok(Flow::Next)
            }
            0x32 => {
                c.pos += 2;
                let kind = c.byte()?;
                let code = c.le(4)?;
                let arg = self.int_arg(c, f, host)?;
                Err(Error::new(format!("firmware Fatal({kind:#x}, {code:#x}, {arg:#x})")))
            }
            _ => {
                self.term_arg(c, f, host)?;
                Ok(Flow::Next)
            }
        }
    }

    fn field_list(&mut self, c: &mut Cur, end: usize, unit: FieldUnit, flags: u8, f: &mut Frame) -> Result<()> {
        let mut bit = 0u64;
        let mut access = flags & 0x0F;
        let update = (flags >> 5) & 3;
        while c.pos < end {
            match c.peek().unwrap_or(0) {
                0x00 => {
                    c.pos += 1;
                    bit += name::pkg_length(&c.code, &mut c.pos).ok_or_else(|| Error::new("bad field length"))? as u64;
                }
                0x01 => {
                    c.pos += 1;
                    access = c.byte()? & 0x0F;
                    c.pos += 1; // AccessAttrib
                }
                0x03 => {
                    c.pos += 1;
                    access = c.byte()? & 0x0F;
                    c.pos += 2;
                }
                0x02 => return Err(Error::new("Connection fields (GPIO/serial bus) aren't supported")),
                _ => {
                    let seg = c.code.get(c.pos..c.pos + 4).ok_or_else(|| Error::new("truncated field"))?;
                    let seg = String::from_utf8_lossy(seg).into_owned();
                    c.pos += 4;
                    let len = name::pkg_length(&c.code, &mut c.pos).ok_or_else(|| Error::new("bad field length"))? as u64;
                    let path = join(&f.scope, &seg);
                    self.define(f, path, Object::Field { unit: unit.clone(), bit_offset: bit, bit_len: len, access, update });
                    bit += len;
                }
            }
        }
        Ok(())
    }

    fn int_arg(&mut self, c: &mut Cur, f: &mut Frame, host: &mut dyn Host) -> Result<u64> {
        let v = self.term_arg(c, f, host)?;
        self.to_int(&v, host)
    }

    pub(crate) fn to_int(&mut self, v: &Value, host: &mut dyn Host) -> Result<u64> {
        match v {
            Value::Reference(p) => {
                let inner = self.call(&p.clone(), Vec::new(), host)?;
                if matches!(inner, Value::Reference(_)) {
                    return Err(Error::new(format!("{p} isn't a number")));
                }
                self.to_int(&inner, host)
            }
            v => v.as_integer().map(|x| self.trunc(x)).ok_or_else(|| Error::new(format!("expected a number, got {v:?}"))),
        }
    }

    /// The source of a buffer field: a named buffer, an argument or a local.
    fn buffer_source(&mut self, c: &mut Cur, f: &mut Frame, host: &mut dyn Host) -> Result<String> {
        match self.super_name(c, f, host)? {
            Loc::Named(p) => Ok(p),
            Loc::Local(i) => Ok(format!("%L{i}")),
            Loc::Arg(i) => Ok(format!("%A{i}")),
            other => Err(Error::new(format!("buffer field over {other:?}"))),
        }
    }

    /// A SuperName or Target.
    fn super_name(&mut self, c: &mut Cur, f: &mut Frame, host: &mut dyn Host) -> Result<Loc> {
        let b = c.peek().ok_or_else(|| Error::new("unexpected end of AML"))?;
        match b {
            0x00 => {
                c.pos += 1;
                Ok(Loc::Null)
            }
            0x60..=0x67 => {
                c.pos += 1;
                Ok(Loc::Local((b - 0x60) as usize))
            }
            0x68..=0x6E => {
                c.pos += 1;
                Ok(Loc::Arg((b - 0x68) as usize))
            }
            0x5B if c.peek2() == Some(0x31) => {
                c.pos += 2;
                Ok(Loc::Debug)
            }
            0x88 => {
                c.pos += 1;
                let base = self.operand_loc(c, f, host)?;
                let i = self.int_arg(c, f, host)? as usize;
                self.super_name(c, f, host)?; // its own target, normally none
                Ok(Loc::Element(Box::new(base), i))
            }
            0x83 | 0x71 => {
                c.pos += 1;
                let v = if b == 0x83 { self.term_arg(c, f, host)? } else { self.loc_value(c, f, host)? };
                match v {
                    Value::Reference(p) => Ok(Loc::Named(p)),
                    Value::String(s) => Ok(Loc::Named(name::normalize(&s))),
                    v => Ok(Loc::Value(v)),
                }
            }
            b if name::starts_name(b) => {
                let n = c.name(&f.scope)?;
                let p = self.lookup(&f.scope, &n).ok_or_else(|| Error::new(format!("{} doesn't exist", n.path)))?;
                // A method used where a name is expected is a call.
                if let Some(Object::Method { args, .. }) = self.ns.get(&p) {
                    let n_args = *args as usize;
                    let mut a = Vec::new();
                    for _ in 0..n_args {
                        a.push(self.term_arg(c, f, host)?);
                    }
                    return Ok(Loc::Value(self.call(&p, a, host)?));
                }
                Ok(Loc::Named(p))
            }
            _ => Ok(Loc::Value(self.term_arg(c, f, host)?)),
        }
    }

    /// RefOf's operand as a value: a reference for names, else the value.
    fn loc_value(&mut self, c: &mut Cur, f: &mut Frame, host: &mut dyn Host) -> Result<Value> {
        match self.super_name(c, f, host)? {
            Loc::Named(p) => Ok(Value::Reference(p)),
            l => self.read_loc(&l, f, host),
        }
    }

    /// Index's first operand, as somewhere we could write back to.
    fn operand_loc(&mut self, c: &mut Cur, f: &mut Frame, host: &mut dyn Host) -> Result<Loc> {
        match c.peek().unwrap_or(0) {
            0x60..=0x6E => self.super_name(c, f, host),
            b if name::starts_name(b) => self.super_name(c, f, host),
            _ => Ok(Loc::Value(self.term_arg(c, f, host)?)),
        }
    }

    pub(crate) fn read_loc(&mut self, l: &Loc, f: &Frame, host: &mut dyn Host) -> Result<Value> {
        Ok(match l {
            Loc::Null | Loc::Debug => Value::Uninitialized,
            Loc::Local(i) => f.locals[*i].clone(),
            Loc::Arg(i) => f.args.get(*i).cloned().unwrap_or(Value::Uninitialized),
            Loc::Value(v) => v.clone(),
            Loc::Named(p) => match self.ns.get(p) {
                Some(Object::Name(v)) => v.clone(),
                Some(Object::Field { .. }) | Some(Object::BufferField { .. }) => self.read_field(p, f, host)?,
                Some(_) => Value::Reference(p.clone()),
                None => return Err(Error::new(format!("{p} doesn't exist"))),
            },
            Loc::Element(base, i) => {
                let b = self.read_loc(base, f, host)?;
                let b = self.deref(b, host)?;
                index_of(&b, *i)?
            }
        })
    }

    /// Follows a reference to the value of what it names.
    fn deref(&mut self, v: Value, host: &mut dyn Host) -> Result<Value> {
        match v {
            Value::Reference(p) => match self.ns.get(&p) {
                Some(Object::Name(v)) => Ok(v.clone()),
                Some(Object::Field { .. }) | Some(Object::BufferField { .. }) | Some(Object::Method { .. }) => self.call(&p, Vec::new(), host),
                _ => Ok(Value::Reference(p)),
            },
            v => Ok(v),
        }
    }

    pub(crate) fn store(&mut self, l: &Loc, v: Value, f: &mut Frame, host: &mut dyn Host) -> Result<()> {
        match l {
            Loc::Null | Loc::Value(_) => Ok(()),
            Loc::Debug => {
                host.debug(&format!("{v:?}"));
                Ok(())
            }
            Loc::Local(i) => {
                f.locals[*i] = v;
                Ok(())
            }
            Loc::Arg(i) => {
                // An argument holding a reference is written through.
                if let Some(Value::Reference(p)) = f.args.get(*i).cloned() {
                    return self.store(&Loc::Named(p), v, f, host);
                }
                if *i >= f.args.len() {
                    f.args.resize(*i + 1, Value::Uninitialized);
                }
                f.args[*i] = v;
                Ok(())
            }
            Loc::Named(p) => match self.ns.get(p).cloned() {
                Some(Object::Field { .. }) | Some(Object::BufferField { .. }) => self.write_field(p, &v, f, host),
                Some(Object::Name(old)) => {
                    let new = self.convert_like(&old, v, host)?;
                    self.ns.insert(p.clone(), Object::Name(new));
                    Ok(())
                }
                Some(_) | None => {
                    self.ns.insert(p.clone(), Object::Name(v));
                    Ok(())
                }
            },
            Loc::Element(base, i) => {
                let b = self.read_loc(base, f, host)?;
                let b = self.deref(b, host)?;
                let updated = match b {
                    Value::Package(mut items) => {
                        *items.get_mut(*i).ok_or_else(|| Error::new("package index out of range"))? = v;
                        Value::Package(items)
                    }
                    Value::Buffer(mut bytes) => {
                        let x = self.to_int(&v, host)?;
                        *bytes.get_mut(*i).ok_or_else(|| Error::new("buffer index out of range"))? = x as u8;
                        Value::Buffer(bytes)
                    }
                    other => return Err(Error::new(format!("Index into {other:?}"))),
                };
                self.store(base, updated, f, host)
            }
        }
    }

    /// Implicit conversion when storing into a named object (§19.3.5).
    fn convert_like(&mut self, old: &Value, v: Value, host: &mut dyn Host) -> Result<Value> {
        Ok(match (old, v) {
            (Value::Integer(_), v @ (Value::Integer(_) | Value::Buffer(_) | Value::String(_))) => Value::Integer(self.to_int(&v, host)?),
            (Value::Buffer(b), Value::Integer(x)) => {
                let mut out = vec![0u8; b.len()];
                for (i, byte) in out.iter_mut().enumerate().take(8) {
                    *byte = (x >> (8 * i)) as u8;
                }
                Value::Buffer(out)
            }
            (_, v) => v,
        })
    }

    fn package_elements(&mut self, c: &mut Cur, end: usize, count: usize, f: &mut Frame, host: &mut dyn Host) -> Result<Value> {
        let mut items = Vec::new();
        while c.pos < end {
            let b = c.peek().unwrap_or(0);
            if name::starts_name(b) {
                let n = c.name(&f.scope)?;
                items.push(Value::Reference(self.lookup(&f.scope, &n).unwrap_or(n.path)));
            } else {
                items.push(self.term_arg(c, f, host)?);
            }
        }
        c.pos = end;
        if items.len() < count {
            items.resize(count, Value::Uninitialized);
        }
        Ok(Value::Package(items))
    }

    /// A TermArg: anything that produces a value.
    fn term_arg(&mut self, c: &mut Cur, f: &mut Frame, host: &mut dyn Host) -> Result<Value> {
        let at = c.pos;
        let op = c.byte()?;
        Ok(match op {
            0x00 => Value::Integer(0),
            0x01 => Value::Integer(1),
            0xFF => Value::Integer(self.ones()),
            0x0A => Value::Integer(c.le(1)?),
            0x0B => Value::Integer(c.le(2)?),
            0x0C => Value::Integer(c.le(4)?),
            0x0E => Value::Integer(self.trunc(c.le(8)?)),
            0x0D => {
                let start = c.pos;
                while c.peek().is_some_and(|b| b != 0) {
                    c.pos += 1;
                }
                let s = String::from_utf8_lossy(&c.code[start..c.pos]).into_owned();
                c.pos += 1;
                Value::String(s)
            }
            0x11 => {
                let end = c.pkg_end()?;
                let size = self.int_arg(c, f, host)? as usize;
                let init = &c.code[c.pos.min(end)..end];
                let mut b = vec![0u8; size.max(init.len().min(size))];
                let n = init.len().min(size);
                b[..n].copy_from_slice(&init[..n]);
                c.pos = end;
                Value::Buffer(b)
            }
            0x12 => {
                let end = c.pkg_end()?;
                let count = c.byte()? as usize;
                self.package_elements(c, end, count, f, host)?
            }
            0x13 => {
                let end = c.pkg_end()?;
                let count = self.int_arg(c, f, host)? as usize;
                self.package_elements(c, end, count, f, host)?
            }
            0x60..=0x67 => f.locals[(op - 0x60) as usize].clone(),
            0x68..=0x6E => f.args.get((op - 0x68) as usize).cloned().unwrap_or(Value::Uninitialized),
            0x70 => {
                let v = self.term_arg(c, f, host)?;
                let v = self.deref_for_store(v, host)?;
                let t = self.super_name(c, f, host)?;
                self.store(&t, v.clone(), f, host)?;
                v
            }
            0x71 => self.loc_value(c, f, host)?,
            0x72 | 0x74 | 0x77 | 0x79 | 0x7A | 0x7B | 0x7C | 0x7D | 0x7E | 0x7F | 0x85 => {
                let a = self.int_arg(c, f, host)?;
                let b = self.int_arg(c, f, host)?;
                let r = match op {
                    0x72 => a.wrapping_add(b),
                    0x74 => a.wrapping_sub(b),
                    0x77 => a.wrapping_mul(b),
                    0x79 => if b >= 64 { 0 } else { a << b },
                    0x7A => if b >= 64 { 0 } else { a >> b },
                    0x7B => a & b,
                    0x7C => !(a & b),
                    0x7D => a | b,
                    0x7E => !(a | b),
                    0x7F => a ^ b,
                    _ => {
                        if b == 0 {
                            return Err(Error::new("Mod by zero"));
                        }
                        a % b
                    }
                };
                let r = Value::Integer(self.trunc(r));
                let t = self.super_name(c, f, host)?;
                self.store(&t, r.clone(), f, host)?;
                r
            }
            0x78 => {
                let a = self.int_arg(c, f, host)?;
                let b = self.int_arg(c, f, host)?;
                if b == 0 {
                    return Err(Error::new("Divide by zero"));
                }
                let rem = self.super_name(c, f, host)?;
                let quo = self.super_name(c, f, host)?;
                self.store(&rem, Value::Integer(a % b), f, host)?;
                self.store(&quo, Value::Integer(a / b), f, host)?;
                Value::Integer(a / b)
            }
            0x75 | 0x76 => {
                let t = self.super_name(c, f, host)?;
                let v = self.read_loc(&t, f, host)?;
                let v = self.to_int(&v, host)?;
                let r = Value::Integer(self.trunc(if op == 0x75 { v.wrapping_add(1) } else { v.wrapping_sub(1) }));
                self.store(&t, r.clone(), f, host)?;
                r
            }
            0x80 | 0x81 | 0x82 => {
                let a = self.int_arg(c, f, host)?;
                let r = match op {
                    0x80 => self.trunc(!a),
                    0x81 => if a == 0 { 0 } else { 64 - a.leading_zeros() as u64 },
                    _ => if a == 0 { 0 } else { a.trailing_zeros() as u64 + 1 },
                };
                let t = self.super_name(c, f, host)?;
                self.store(&t, Value::Integer(r), f, host)?;
                Value::Integer(r)
            }
            0x73 | 0x84 => {
                let a = self.term_arg(c, f, host)?;
                let a = self.deref(a, host)?;
                let b = self.term_arg(c, f, host)?;
                let b = self.deref(b, host)?;
                let r = if op == 0x84 { concat_resources(&a, &b) } else { self.concat(&a, &b) };
                let t = self.super_name(c, f, host)?;
                self.store(&t, r.clone(), f, host)?;
                r
            }
            0x83 => {
                let v = self.term_arg(c, f, host)?;
                match v {
                    Value::String(s) => self.call(&name::normalize(&s), Vec::new(), host)?,
                    v => self.deref(v, host)?,
                }
            }
            0x87 => {
                let l = self.super_name(c, f, host)?;
                let v = self.read_loc(&l, f, host)?;
                let v = self.deref(v, host)?;
                Value::Integer(match &v {
                    Value::Buffer(b) => b.len() as u64,
                    Value::String(s) => s.len() as u64,
                    Value::Package(p) => p.len() as u64,
                    other => return Err(Error::new(format!("SizeOf {other:?}"))),
                })
            }
            0x88 => {
                let base = self.term_arg(c, f, host)?;
                let base = self.deref(base, host)?;
                let i = self.int_arg(c, f, host)? as usize;
                let v = index_of(&base, i)?;
                let t = self.super_name(c, f, host)?;
                self.store(&t, v.clone(), f, host)?;
                v
            }
            0x89 => {
                let pkg = self.term_arg(c, f, host)?;
                let pkg = self.deref(pkg, host)?;
                let op1 = c.byte()?;
                let v1 = self.int_arg(c, f, host)?;
                let op2 = c.byte()?;
                let v2 = self.int_arg(c, f, host)?;
                let start = self.int_arg(c, f, host)? as usize;
                let Value::Package(items) = pkg else { return Err(Error::new("Match on a non-package")) };
                let mut found = self.ones();
                for (i, item) in items.iter().enumerate().skip(start) {
                    let Some(x) = item.as_integer() else { continue };
                    if match_op(op1, x, v1) && match_op(op2, x, v2) {
                        found = i as u64;
                        break;
                    }
                }
                Value::Integer(found)
            }
            0x8A | 0x8B | 0x8C | 0x8D | 0x8F => {
                let src = self.buffer_source(c, f, host)?;
                let index = self.int_arg(c, f, host)?;
                let n = c.name(&f.scope)?;
                let (bit_offset, bit_len) = match op {
                    0x8A => (index * 8, 32),
                    0x8B => (index * 8, 16),
                    0x8C => (index * 8, 8),
                    0x8D => (index, 1),
                    _ => (index * 8, 64),
                };
                self.define(f, n.path, Object::BufferField { source: src, bit_offset, bit_len });
                Value::Uninitialized
            }
            0x8E => {
                let l = self.super_name(c, f, host)?;
                let t = match &l {
                    Loc::Named(p) => match self.ns.get(p) {
                        Some(Object::Name(v)) => value_type(v),
                        Some(Object::Field { .. }) => 5,
                        Some(Object::Device) => 6,
                        Some(Object::Event) => 7,
                        Some(Object::Method { .. }) | Some(Object::Osi) => 8,
                        Some(Object::Mutex) => 9,
                        Some(Object::Region { .. }) => 10,
                        Some(Object::PowerResource) => 11,
                        Some(Object::Processor) => 12,
                        Some(Object::ThermalZone) => 13,
                        Some(Object::BufferField { .. }) => 14,
                        _ => 0,
                    },
                    l => value_type(&self.read_loc(l, f, host)?),
                };
                Value::Integer(t)
            }
            0x90 | 0x91 => {
                let a = self.int_arg(c, f, host)? != 0;
                let b = self.int_arg(c, f, host)? != 0;
                self.boolean(if op == 0x90 { a && b } else { a || b })
            }
            0x92 => {
                let a = self.int_arg(c, f, host)?;
                self.boolean(a == 0)
            }
            0x93 | 0x94 | 0x95 => {
                let a = self.term_arg(c, f, host)?;
                let a = self.deref(a, host)?;
                let b = self.term_arg(c, f, host)?;
                let b = self.deref(b, host)?;
                let ord = self.compare(&a, &b, host)?;
                self.boolean(match op {
                    0x93 => ord == Ordering::Equal,
                    0x94 => ord == Ordering::Greater,
                    _ => ord == Ordering::Less,
                })
            }
            0x96 | 0x97 | 0x98 | 0x99 => {
                let a = self.term_arg(c, f, host)?;
                let a = self.deref(a, host)?;
                let r = match op {
                    0x96 => Value::Buffer(self.to_buffer(&a)),
                    0x97 => Value::String(match &a {
                        Value::Buffer(b) => b.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(","),
                        v => format!("{}", self.to_int(v, host)?),
                    }),
                    0x98 => Value::String(match &a {
                        Value::Buffer(b) => b.iter().map(|x| format!("0x{x:02X}")).collect::<Vec<_>>().join(","),
                        Value::String(s) => s.clone(),
                        v => format!("0x{:X}", self.to_int(v, host)?),
                    }),
                    _ => Value::Integer(self.to_int(&a, host)?),
                };
                let t = self.super_name(c, f, host)?;
                self.store(&t, r.clone(), f, host)?;
                r
            }
            0x9C => {
                let a = self.term_arg(c, f, host)?;
                let a = self.deref(a, host)?;
                let len = self.int_arg(c, f, host)? as usize;
                let bytes = match &a {
                    Value::Buffer(b) => b.clone(),
                    Value::String(s) => s.as_bytes().to_vec(),
                    _ => return Err(Error::new("ToString of a non-buffer")),
                };
                let n = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len()).min(len);
                let r = Value::String(String::from_utf8_lossy(&bytes[..n]).into_owned());
                let t = self.super_name(c, f, host)?;
                self.store(&t, r.clone(), f, host)?;
                r
            }
            0x9D => {
                let a = self.term_arg(c, f, host)?;
                let t = self.super_name(c, f, host)?;
                match &t {
                    Loc::Named(p) if matches!(self.ns.get(p), Some(Object::Name(_))) => {
                        self.ns.insert(p.clone(), Object::Name(a.clone()));
                    }
                    t => self.store(t, a.clone(), f, host)?,
                }
                a
            }
            0x9E => {
                let a = self.term_arg(c, f, host)?;
                let a = self.deref(a, host)?;
                let i = self.int_arg(c, f, host)? as usize;
                let n = self.int_arg(c, f, host)? as usize;
                let r = match a {
                    Value::Buffer(b) => Value::Buffer(b.get(i.min(b.len())..(i + n).min(b.len())).unwrap_or(&[]).to_vec()),
                    Value::String(s) => Value::String(s.get(i.min(s.len())..(i + n).min(s.len())).unwrap_or("").into()),
                    other => return Err(Error::new(format!("Mid of {other:?}"))),
                };
                let t = self.super_name(c, f, host)?;
                self.store(&t, r.clone(), f, host)?;
                r
            }
            0x5B => {
                let ext = c.byte()?;
                match ext {
                    0x12 => {
                        // CondRefOf: does the name exist? (It may not, so don't fail.)
                        let found = if c.peek().is_some_and(name::starts_name) {
                            let n = c.name(&f.scope)?;
                            self.lookup(&f.scope, &n)
                        } else {
                            match self.super_name(c, f, host)? {
                                Loc::Named(p) => Some(p),
                                _ => None,
                            }
                        };
                        let t = self.super_name(c, f, host)?;
                        if let Some(p) = &found {
                            self.store(&t, Value::Reference(p.clone()), f, host)?;
                        }
                        self.boolean(found.is_some())
                    }
                    0x23 => {
                        self.super_name(c, f, host)?;
                        c.pos += 2;
                        Value::Integer(0) // acquired (single-threaded)
                    }
                    0x25 => {
                        self.super_name(c, f, host)?;
                        self.int_arg(c, f, host)?;
                        Value::Integer(0)
                    }
                    0x28 | 0x29 => {
                        let a = self.int_arg(c, f, host)?;
                        let r = if ext == 0x28 { from_bcd(a) } else { to_bcd(a) };
                        let t = self.super_name(c, f, host)?;
                        self.store(&t, Value::Integer(r), f, host)?;
                        Value::Integer(r)
                    }
                    0x30 => Value::Integer(0x2023_0628),
                    0x33 => Value::Integer(host.timer_100ns()),
                    0x31 => Value::Uninitialized,
                    _ => {
                        c.pos -= 2;
                        let flow = self.ext_term(c, f, host)?;
                        let _ = flow;
                        Value::Uninitialized
                    }
                }
            }
            b if name::starts_name(b) => {
                c.pos -= 1;
                let n = c.name(&f.scope)?;
                let Some(p) = self.lookup(&f.scope, &n) else {
                    return Err(Error::new(format!("{} doesn't exist (at {at:#x})", n.path)));
                };
                match self.ns.get(&p).cloned() {
                    Some(Object::Method { args, .. }) => {
                        let mut a = Vec::new();
                        for _ in 0..args {
                            a.push(self.term_arg(c, f, host)?);
                        }
                        self.call(&p, a, host)?
                    }
                    Some(Object::Osi) => {
                        let a = self.term_arg(c, f, host)?;
                        self.call(&p, vec![a], host)?
                    }
                    Some(Object::Name(v)) => v,
                    Some(Object::Field { .. }) | Some(Object::BufferField { .. }) => self.read_field(&p, f, host)?,
                    _ => Value::Reference(p),
                }
            }
            0x06 | 0x08 | 0x10 | 0x14 | 0x15 | 0xA0 | 0xA2 | 0xA4 | 0x86 => {
                return Err(Error::new(format!("statement {op:#04x} where a value was expected (at {at:#x})")));
            }
            other => {
                let msg = format!("opcode {other:#04x}");
                if !self.unsupported.contains(&msg) {
                    self.unsupported.push(msg.clone());
                }
                return Err(Error::new(format!("unsupported {msg} at {at:#x}")));
            }
        })
    }

    /// Store copies values, not references to named data.
    fn deref_for_store(&mut self, v: Value, host: &mut dyn Host) -> Result<Value> {
        match &v {
            Value::Reference(p) if matches!(self.ns.get(p), Some(Object::Name(_))) => self.deref(v, host),
            _ => Ok(v),
        }
    }

    fn compare(&mut self, a: &Value, b: &Value, host: &mut dyn Host) -> Result<Ordering> {
        Ok(match a {
            Value::String(s) => {
                let t = match b {
                    Value::String(t) => t.clone(),
                    Value::Buffer(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                    v => format!("{:X}", self.to_int(v, host)?),
                };
                s.as_str().cmp(t.as_str())
            }
            Value::Buffer(x) => x.as_slice().cmp(self.to_buffer(b).as_slice()),
            a => {
                let x = self.to_int(a, host)?;
                let y = self.to_int(b, host)?;
                x.cmp(&y)
            }
        })
    }

    pub(crate) fn to_buffer(&self, v: &Value) -> Vec<u8> {
        match v {
            Value::Integer(x) => x.to_le_bytes()[..self.int_width()].to_vec(),
            Value::String(s) => {
                let mut b = s.as_bytes().to_vec();
                b.push(0);
                b
            }
            Value::Buffer(b) => b.clone(),
            _ => Vec::new(),
        }
    }

    fn concat(&self, a: &Value, b: &Value) -> Value {
        match a {
            Value::String(s) => {
                let t = match b {
                    Value::String(t) => t.clone(),
                    Value::Integer(x) => format!("{x:X}"),
                    Value::Buffer(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                    _ => String::new(),
                };
                Value::String(format!("{s}{t}"))
            }
            a => {
                let mut x = self.to_buffer(a);
                x.extend(self.to_buffer(b));
                Value::Buffer(x)
            }
        }
    }
}

fn index_of(v: &Value, i: usize) -> Result<Value> {
    match v {
        Value::Package(p) => p.get(i).cloned().ok_or_else(|| Error::new("package index out of range")),
        Value::Buffer(b) => b.get(i).map(|x| Value::Integer(*x as u64)).ok_or_else(|| Error::new("buffer index out of range")),
        Value::String(s) => s.as_bytes().get(i).map(|x| Value::Integer(*x as u64)).ok_or_else(|| Error::new("string index out of range")),
        other => Err(Error::new(format!("Index into {other:?}"))),
    }
}

fn value_type(v: &Value) -> u64 {
    match v {
        Value::Uninitialized => 0,
        Value::Integer(_) => 1,
        Value::String(_) => 2,
        Value::Buffer(_) => 3,
        Value::Package(_) => 4,
        Value::Reference(_) => 0,
    }
}

fn match_op(op: u8, x: u64, v: u64) -> bool {
    match op {
        0 => true,
        1 => x == v,
        2 => x <= v,
        3 => x < v,
        4 => x >= v,
        _ => x > v,
    }
}

/// ConcatenateResTemplate: drop the first template's end tag.
fn concat_resources(a: &Value, b: &Value) -> Value {
    let strip = |v: &Value| -> Vec<u8> {
        match v {
            Value::Buffer(x) if x.len() >= 2 && x[x.len() - 2] == 0x79 => x[..x.len() - 2].to_vec(),
            Value::Buffer(x) => x.clone(),
            _ => Vec::new(),
        }
    };
    let mut out = strip(a);
    out.extend(strip(b));
    out.extend([0x79, 0]);
    Value::Buffer(out)
}

fn from_bcd(mut v: u64) -> u64 {
    let (mut r, mut m) = (0, 1);
    while v != 0 {
        r += (v & 0xF) * m;
        m *= 10;
        v >>= 4;
    }
    r
}

fn to_bcd(mut v: u64) -> u64 {
    let (mut r, mut s) = (0, 0);
    while v != 0 && s < 64 {
        r |= (v % 10) << s;
        v /= 10;
        s += 4;
    }
    r
}

/// The interfaces \_OSI says yes to: what firmware expects of a modern OS.
fn osi(s: &str) -> bool {
    matches!(
        s,
        "Windows 2000"
            | "Windows 2001"
            | "Windows 2001 SP1"
            | "Windows 2001 SP2"
            | "Windows 2001.1"
            | "Windows 2006"
            | "Windows 2006 SP1"
            | "Windows 2009"
            | "Windows 2012"
            | "Windows 2013"
            | "Windows 2015"
            | "Windows 2016"
            | "Windows 2017"
            | "Windows 2017.2"
            | "Windows 2018"
            | "Windows 2018.2"
            | "Windows 2019"
            | "Windows 2020"
            | "Windows 2021"
            | "Windows 2022"
            | "Module Device"
            | "Processor Device"
            | "3.0 _SCP Extensions"
            | "Processor Aggregator Device"
    )
}
