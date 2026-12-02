//! An ACPI Machine Language interpreter, written from the ACPI 6.5
//! specification (chapter 20, "ACPI Machine Language Specification"),
//! covering what an OS needs for power: loading DSDT/SSDTs into a
//! namespace, evaluating objects and methods (\_S5, _STA, _LID, _Lxx,
//! EC _Qxx...), operation-region fields on system memory, I/O ports, PCI
//! configuration space and the embedded controller, and Notify.
//!
//! Hardware access goes through [`Host`], so the interpreter is tested on
//! the host against tables compiled by `iasl`.
#![no_std]

extern crate alloc;

mod exec;
mod field;
mod name;

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub use name::eisa_id;

/// What the interpreter needs from the OS. Widths are in bytes (1, 2, 4, 8).
pub trait Host {
    fn read_io(&mut self, port: u16, width: u8) -> u64;
    fn write_io(&mut self, port: u16, width: u8, value: u64);
    fn read_mem(&mut self, addr: u64, width: u8) -> u64;
    fn write_mem(&mut self, addr: u64, width: u8, value: u64);
    fn read_pci(&mut self, segment: u16, bus: u8, device: u8, function: u8, offset: u16, width: u8) -> u64;
    fn write_pci(&mut self, segment: u16, bus: u8, device: u8, function: u8, offset: u16, width: u8, value: u64);
    /// Embedded controller space (the OS's EC driver).
    fn read_ec(&mut self, address: u8) -> Option<u8>;
    fn write_ec(&mut self, address: u8, value: u8) -> bool;
    fn sleep_ms(&mut self, ms: u64);
    fn stall_us(&mut self, us: u64);
    /// A monotonic clock in 100 ns units (the Timer opcode).
    fn timer_100ns(&mut self) -> u64;
    fn debug(&mut self, message: &str);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(pub String);

impl Error {
    pub(crate) fn new(s: impl Into<String>) -> Error {
        Error(s.into())
    }
}

pub type Result<T> = core::result::Result<T, Error>;

/// An AML value.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Value {
    #[default]
    Uninitialized,
    Integer(u64),
    String(String),
    Buffer(Vec<u8>),
    Package(Vec<Value>),
    /// A reference to a named object (from a package element, RefOf, or
    /// a device used as a value).
    Reference(String),
}

impl Value {
    pub fn as_integer(&self) -> Option<u64> {
        match self {
            Value::Integer(v) => Some(*v),
            Value::Buffer(b) => Some(b.iter().take(8).rev().fold(0u64, |a, x| a << 8 | *x as u64)),
            Value::String(s) => parse_int(s),
            _ => None,
        }
    }
}

fn parse_int(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()
    } else {
        s.parse().ok()
    }
}

/// Where a method's code lives.
#[derive(Clone, Debug)]
pub(crate) struct Code {
    pub table: usize,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FieldUnit {
    Region(String),
    Index { index: String, data: String },
    Bank { region: String, bank: String, value: u64 },
}

#[derive(Clone, Debug)]
pub(crate) enum Object {
    /// \, \_SB_, a Scope target: a plain container.
    Scope,
    Device,
    Processor,
    PowerResource,
    ThermalZone,
    Name(Value),
    Method { code: Code, args: u8 },
    /// \_OSI: what OS interfaces we claim.
    Osi,
    Region { space: u8, offset: u64, length: u64 },
    Field { unit: FieldUnit, bit_offset: u64, bit_len: u64, access: u8, update: u8 },
    /// A field over a buffer (CreateDWordField & co.).
    BufferField { source: String, bit_offset: u64, bit_len: u64 },
    Mutex,
    Event,
    Alias(String),
}

/// Region spaces (ACPI 6.5 §19.6.100).
pub const SPACE_MEMORY: u8 = 0;
pub const SPACE_IO: u8 = 1;
pub const SPACE_PCI: u8 = 2;
pub const SPACE_EC: u8 = 3;

/// A loaded namespace.
pub struct Aml {
    tables: Vec<Rc<Vec<u8>>>,
    pub(crate) ns: BTreeMap<String, Object>,
    /// Integers are 64 bits wide unless the DSDT is revision 1.
    pub(crate) wide: bool,
    /// Notify(object, value) calls made by the code that ran.
    pub notifications: Vec<(String, u64)>,
    pub(crate) depth: usize,
    /// Every opcode we didn't implement, once each (for diagnostics).
    pub unsupported: Vec<String>,
}

impl Default for Aml {
    fn default() -> Self {
        Self::new()
    }
}

impl Aml {
    pub fn new() -> Aml {
        let mut ns = BTreeMap::new();
        for p in ["\\", "\\_GPE", "\\_PR_", "\\_SB_", "\\_SI_", "\\_TZ_"] {
            ns.insert(p.to_string(), Object::Scope);
        }
        ns.insert("\\_OSI".to_string(), Object::Osi);
        ns.insert("\\_OS_".to_string(), Object::Name(Value::String("Microsoft Windows NT".into())));
        ns.insert("\\_REV".to_string(), Object::Name(Value::Integer(2)));
        ns.insert("\\_GL_".to_string(), Object::Mutex);
        Aml { tables: Vec::new(), ns, wide: true, notifications: Vec::new(), depth: 0, unsupported: Vec::new() }
    }

    /// Loads a DSDT or SSDT (with its 36-byte header) into the namespace.
    pub fn load_table(&mut self, table: &[u8], host: &mut dyn Host) -> Result<()> {
        if table.len() < 36 || !(table.starts_with(b"DSDT") || table.starts_with(b"SSDT")) {
            return Err(Error::new("not a DSDT or SSDT"));
        }
        let len = (u32::from_le_bytes(table[4..8].try_into().unwrap()) as usize).min(table.len());
        if table.starts_with(b"DSDT") && table[8] < 2 {
            self.wide = false;
        }
        self.tables.push(Rc::new(table[..len].to_vec()));
        let index = self.tables.len() - 1;
        self.run_code(Code { table: index, start: 36, end: len }, "\\", alloc::vec![], host, true).map(|_| ())
    }

    pub(crate) fn table(&self, i: usize) -> Rc<Vec<u8>> {
        self.tables[i].clone()
    }

    /// Does this absolute path name an object?
    pub fn exists(&self, path: &str) -> bool {
        self.ns.contains_key(path)
    }

    /// Every object path, sorted (for diagnostics).
    pub fn paths(&self) -> impl Iterator<Item = &String> {
        self.ns.keys()
    }

    /// Number of objects in the namespace.
    pub fn len(&self) -> usize {
        self.ns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ns.is_empty()
    }

    /// Evaluates an object by absolute path ("\\_SB_.LID0._LID" or
    /// "\\_SB.LID0._LID"): runs a method with `args`, or returns a value.
    pub fn evaluate(&mut self, path: &str, args: Vec<Value>, host: &mut dyn Host) -> Result<Value> {
        let path = name::normalize(path);
        self.call(&path, args, host)
    }

    /// Like `evaluate`, but None if the object doesn't exist.
    pub fn evaluate_if(&mut self, path: &str, args: Vec<Value>, host: &mut dyn Host) -> Result<Option<Value>> {
        let path = name::normalize(path);
        if !self.ns.contains_key(&path) {
            return Ok(None);
        }
        self.call(&path, args, host).map(Some)
    }

    /// Devices (by path) whose _HID or _CID is `id` ("PNP0C0D", ...).
    pub fn devices_with_id(&mut self, id: &str, host: &mut dyn Host) -> Vec<String> {
        let devices: Vec<String> = self.ns.iter().filter(|(_, o)| matches!(o, Object::Device)).map(|(p, _)| p.clone()).collect();
        let mut out = Vec::new();
        for d in devices {
            for key in ["_HID", "_CID"] {
                let p = name::join(&d, key);
                if !self.ns.contains_key(&p) {
                    continue;
                }
                let ids = match self.call(&p, Vec::new(), host) {
                    Ok(Value::Package(v)) => v,
                    Ok(v) => alloc::vec![v],
                    Err(_) => continue,
                };
                if ids.iter().any(|v| id_matches(v, id)) {
                    out.push(d.clone());
                    break;
                }
            }
        }
        out
    }

    /// _STA (present, enabled, ...); 0xF when there is none.
    pub fn status(&mut self, device: &str, host: &mut dyn Host) -> u64 {
        let p = name::join(&name::normalize(device), "_STA");
        if !self.ns.contains_key(&p) {
            return 0xF;
        }
        self.call(&p, Vec::new(), host).ok().and_then(|v| v.as_integer()).unwrap_or(0xF)
    }

    /// Runs \_SB._INI and each present device's _INI, top-down, as an OS
    /// does after loading the tables. Returns how many ran.
    pub fn initialize(&mut self, host: &mut dyn Host) -> usize {
        let mut ran = 0;
        if self.ns.contains_key("\\_SB_._INI") && self.call("\\_SB_._INI", Vec::new(), host).is_ok() {
            ran += 1;
        }
        let devices: Vec<String> = self.ns.iter().filter(|(_, o)| matches!(o, Object::Device)).map(|(p, _)| p.clone()).collect();
        for d in devices {
            let ini = name::join(&d, "_INI");
            if self.ns.contains_key(&ini) && self.status(&d, host) & 1 != 0 && self.call(&ini, Vec::new(), host).is_ok() {
                ran += 1;
            }
        }
        ran
    }
}

fn id_matches(v: &Value, id: &str) -> bool {
    match v {
        Value::Integer(n) => eisa_id(*n as u32) == id,
        Value::String(s) => s == id,
        _ => false,
    }
}

#[cfg(test)]
mod tests;

impl Aml {
    /// Stores an integer into a named object (a field or a Name), as
    /// `Store (value, Path)` would.
    pub fn evaluate_store(&mut self, path: &str, value: u64, host: &mut dyn Host) -> bool {
        let path = name::normalize(path);
        let mut f = exec::Frame::new(name::parent(&path));
        self.store(&exec::Loc::Named(path), Value::Integer(value), &mut f, host).is_ok()
    }
}
