//! Field access (ACPI 6.5 §19.6.48 Field, §19.6.64 IndexField,
//! §19.6.7 BankField, §5.5.2.4 access to operation regions).

use crate::exec::{Frame, Loc};
use crate::{Aml, Error, FieldUnit, Host, Object, Result, Value};
use crate::{SPACE_EC, SPACE_IO, SPACE_MEMORY, SPACE_PCI};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// How one access unit is read or written.
enum Access {
    Region { space: u8, base: u64, len: u64, pci: (u16, u8, u8, u8) },
    Index { index: String, data: String },
}

/// Bytes per access for an AccessType (Any picks the smallest natural
/// width that holds the field without crossing an alignment boundary).
fn width(access: u8, bit_offset: u64, bit_len: u64, space: u8) -> u8 {
    if space == SPACE_EC {
        return 1;
    }
    match access {
        1 => 1,
        2 => 2,
        3 => 4,
        4 => 8,
        _ => [1u8, 2, 4, 8]
            .into_iter()
            .find(|w| {
                let bits = *w as u64 * 8;
                bit_offset % bits + bit_len <= bits
            })
            .unwrap_or(1),
    }
}

fn get_bit(bytes: &[u8], i: u64) -> bool {
    bytes.get((i / 8) as usize).is_some_and(|b| b >> (i % 8) & 1 != 0)
}

fn set_bit(bytes: &mut [u8], i: u64, on: bool) {
    if let Some(b) = bytes.get_mut((i / 8) as usize) {
        if on {
            *b |= 1 << (i % 8);
        } else {
            *b &= !(1 << (i % 8));
        }
    }
}

/// A field's bits as a value: an Integer up to the integer width, else a Buffer.
fn to_value(bytes: Vec<u8>, bit_len: u64, wide: bool) -> Value {
    let int_bits = if wide { 64 } else { 32 };
    if bit_len <= int_bits {
        Value::Integer(bytes.iter().take(8).rev().fold(0u64, |a, x| a << 8 | *x as u64))
    } else {
        Value::Buffer(bytes)
    }
}

impl Aml {
    fn value_bytes(&mut self, v: &Value, n: usize, host: &mut dyn Host) -> Result<Vec<u8>> {
        let mut out = match v {
            Value::Buffer(b) => b.clone(),
            Value::String(s) => s.as_bytes().to_vec(),
            v => self.to_int(v, host)?.to_le_bytes().to_vec(),
        };
        out.resize(n, 0);
        Ok(out)
    }

    /// The PCI address of a PCI_Config region: _SEG/_BBN of the root
    /// bridge above it, and _ADR of the device it sits in.
    fn pci_address(&mut self, region: &str, host: &mut dyn Host) -> (u16, u8, u8, u8) {
        let device = crate::name::parent(region);
        let adr = self.call(&crate::name::join(&device, "_ADR"), Vec::new(), host).ok().and_then(|v| v.as_integer()).unwrap_or(0);
        let (mut seg, mut bus) = (0u16, 0u8);
        let mut p = device.clone();
        while p != "\\" {
            let bbn = crate::name::join(&p, "_BBN");
            if self.ns.contains_key(&bbn) {
                bus = self.call(&bbn, Vec::new(), host).ok().and_then(|v| v.as_integer()).unwrap_or(0) as u8;
                let s = crate::name::join(&p, "_SEG");
                if self.ns.contains_key(&s) {
                    seg = self.call(&s, Vec::new(), host).ok().and_then(|v| v.as_integer()).unwrap_or(0) as u16;
                }
                break;
            }
            p = crate::name::parent(&p);
        }
        (seg, bus, (adr >> 16) as u8, adr as u8)
    }

    fn region_access(&mut self, region: &str, host: &mut dyn Host) -> Result<(Access, u8)> {
        match self.ns.get(region).cloned() {
            Some(Object::Region { space, offset, length }) => {
                let pci = if space == SPACE_PCI { self.pci_address(region, host) } else { (0, 0, 0, 0) };
                Ok((Access::Region { space, base: offset, len: length, pci }, space))
            }
            _ => Err(Error::new(format!("{region} isn't an operation region"))),
        }
    }

    fn unit_read(&mut self, a: &Access, byte_off: u64, w: u8, host: &mut dyn Host) -> Result<u64> {
        match a {
            Access::Region { len, .. } if byte_off + w as u64 > *len => Err(Error::new("field reaches past its operation region")),
            Access::Region { space, base, pci, .. } => match *space {
                SPACE_MEMORY => Ok(host.read_mem(base + byte_off, w)),
                SPACE_IO => Ok(host.read_io((base + byte_off) as u16, w)),
                SPACE_PCI => Ok(host.read_pci(pci.0, pci.1, pci.2, pci.3, (base + byte_off) as u16, w)),
                SPACE_EC => host.read_ec((base + byte_off) as u8).map(|v| v as u64).ok_or_else(|| Error::new("embedded controller didn't answer")),
                s => Err(Error::new(format!("operation region space {s} isn't supported"))),
            },
            Access::Index { index, data } => {
                let (index, data) = (index.clone(), data.clone());
                let mut f = Frame::empty();
                self.write_field(&index, &Value::Integer(byte_off), &mut f, host)?;
                let v = self.read_field(&data, &f, host)?;
                self.to_int(&v, host)
            }
        }
    }

    fn unit_write(&mut self, a: &Access, byte_off: u64, w: u8, v: u64, host: &mut dyn Host) -> Result<()> {
        match a {
            Access::Region { len, .. } if byte_off + w as u64 > *len => Err(Error::new("field reaches past its operation region")),
            Access::Region { space, base, pci, .. } => match *space {
                SPACE_MEMORY => Ok(host.write_mem(base + byte_off, w, v)),
                SPACE_IO => Ok(host.write_io((base + byte_off) as u16, w, v)),
                SPACE_PCI => Ok(host.write_pci(pci.0, pci.1, pci.2, pci.3, (base + byte_off) as u16, w, v)),
                SPACE_EC => {
                    if host.write_ec((base + byte_off) as u8, v as u8) { Ok(()) } else { Err(Error::new("embedded controller didn't answer")) }
                }
                s => Err(Error::new(format!("operation region space {s} isn't supported"))),
            },
            Access::Index { index, data } => {
                let (index, data) = (index.clone(), data.clone());
                let mut f = Frame::empty();
                self.write_field(&index, &Value::Integer(byte_off), &mut f, host)?;
                self.write_field(&data, &Value::Integer(v), &mut f, host)
            }
        }
    }

    fn field_access(&mut self, unit: &FieldUnit, host: &mut dyn Host) -> Result<(Access, u8)> {
        match unit {
            FieldUnit::Region(r) => self.region_access(r, host),
            FieldUnit::Index { index, data } => Ok((Access::Index { index: index.clone(), data: data.clone() }, 255)),
            FieldUnit::Bank { region, bank, value } => {
                let mut f = Frame::empty();
                self.write_field(&bank.clone(), &Value::Integer(*value), &mut f, host)?;
                self.region_access(&region.clone(), host)
            }
        }
    }

    pub(crate) fn read_field(&mut self, path: &str, f: &Frame, host: &mut dyn Host) -> Result<Value> {
        match self.ns.get(path).cloned() {
            Some(Object::Field { unit, bit_offset, bit_len, access, .. }) => {
                let (a, space) = self.field_access(&unit, host)?;
                let w = width(access, bit_offset, bit_len, space);
                let wb = w as u64 * 8;
                let mut out = vec![0u8; bit_len.div_ceil(8) as usize];
                let mut k = 0u64;
                for unit in bit_offset / wb..=(bit_offset + bit_len.max(1) - 1) / wb {
                    let v = self.unit_read(&a, unit * w as u64, w, host)?;
                    let start = unit * wb;
                    let lo = bit_offset.max(start) - start;
                    let hi = (bit_offset + bit_len).min(start + wb) - start;
                    for b in lo..hi {
                        set_bit(&mut out, k, v >> b & 1 != 0);
                        k += 1;
                    }
                }
                Ok(to_value(out, bit_len, self.wide))
            }
            Some(Object::BufferField { source, bit_offset, bit_len }) => {
                let buf = self.buffer_of(&source, f, host)?;
                let mut out = vec![0u8; bit_len.div_ceil(8) as usize];
                for i in 0..bit_len {
                    set_bit(&mut out, i, get_bit(&buf, bit_offset + i));
                }
                Ok(to_value(out, bit_len, self.wide))
            }
            _ => Err(Error::new(format!("{path} isn't a field"))),
        }
    }

    pub(crate) fn write_field(&mut self, path: &str, v: &Value, f: &mut Frame, host: &mut dyn Host) -> Result<()> {
        match self.ns.get(path).cloned() {
            Some(Object::Field { unit, bit_offset, bit_len, access, update }) => {
                let data = self.value_bytes(v, bit_len.div_ceil(8) as usize, host)?;
                let (a, space) = self.field_access(&unit, host)?;
                let w = width(access, bit_offset, bit_len, space);
                let wb = w as u64 * 8;
                let mut k = 0u64;
                for unit in bit_offset / wb..=(bit_offset + bit_len.max(1) - 1) / wb {
                    let start = unit * wb;
                    let lo = bit_offset.max(start) - start;
                    let hi = (bit_offset + bit_len).min(start + wb) - start;
                    let whole = lo == 0 && hi == wb;
                    let mut cur = if whole {
                        0
                    } else {
                        match update {
                            0 => self.unit_read(&a, unit * w as u64, w, host)?,
                            1 => u64::MAX,
                            _ => 0,
                        }
                    };
                    for b in lo..hi {
                        if get_bit(&data, k) {
                            cur |= 1 << b;
                        } else {
                            cur &= !(1u64 << b);
                        }
                        k += 1;
                    }
                    if wb < 64 {
                        cur &= (1u64 << wb) - 1;
                    }
                    self.unit_write(&a, unit * w as u64, w, cur, host)?;
                }
                Ok(())
            }
            Some(Object::BufferField { source, bit_offset, bit_len }) => {
                let data = self.value_bytes(v, bit_len.div_ceil(8) as usize, host)?;
                let mut buf = self.buffer_of(&source, f, host)?;
                if (bit_offset + bit_len).div_ceil(8) as usize > buf.len() {
                    return Err(Error::new(format!("{path} runs past its buffer")));
                }
                for i in 0..bit_len {
                    set_bit(&mut buf, bit_offset + i, get_bit(&data, i));
                }
                self.put_buffer(&source, buf, f)
            }
            _ => Err(Error::new(format!("{path} isn't a field"))),
        }
    }

    /// A buffer field's source: "%L0"/"%A3" (this frame) or a named buffer.
    fn buffer_of(&mut self, source: &str, f: &Frame, host: &mut dyn Host) -> Result<Vec<u8>> {
        let v = if let Some(i) = source.strip_prefix("%L") {
            f.locals.get(i.parse::<usize>().unwrap_or(9)).cloned().unwrap_or(Value::Uninitialized)
        } else if let Some(i) = source.strip_prefix("%A") {
            f.args.get(i.parse::<usize>().unwrap_or(9)).cloned().unwrap_or(Value::Uninitialized)
        } else {
            self.read_loc(&Loc::Named(source.into()), f, host)?
        };
        match v {
            Value::Buffer(b) => Ok(b),
            Value::Reference(p) => match self.ns.get(&p) {
                Some(Object::Name(Value::Buffer(b))) => Ok(b.clone()),
                _ => Err(Error::new(format!("{p} isn't a buffer"))),
            },
            other => Err(Error::new(format!("buffer field over {other:?}"))),
        }
    }

    fn put_buffer(&mut self, source: &str, buf: Vec<u8>, f: &mut Frame) -> Result<()> {
        if let Some(i) = source.strip_prefix("%L") {
            if let Some(slot) = f.locals.get_mut(i.parse::<usize>().unwrap_or(9)) {
                *slot = Value::Buffer(buf);
            }
            return Ok(());
        }
        if let Some(i) = source.strip_prefix("%A") {
            if let Some(slot) = f.args.get_mut(i.parse::<usize>().unwrap_or(9)) {
                *slot = Value::Buffer(buf);
            }
            return Ok(());
        }
        self.ns.insert(source.into(), Object::Name(Value::Buffer(buf)));
        Ok(())
    }
}

impl Frame {
    pub(crate) fn empty() -> Frame {
        Frame::new(String::from("\\"))
    }
}
