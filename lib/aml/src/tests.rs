//! The interpreter against tables compiled by iasl from tests/*.asl, on a
//! simulated machine.

extern crate std;

use crate::{Aml, Host, Value};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

#[derive(Default)]
struct Machine {
    io: BTreeMap<u16, u8>,
    mem: BTreeMap<u64, u8>,
    pci: BTreeMap<(u8, u8, u8, u16), u8>,
    ec: BTreeMap<u8, u8>,
    /// Every access, as (kind, address, width, value).
    log: Vec<(&'static str, u64, u8, u64)>,
    slept: u64,
}

fn get(m: &BTreeMap<u64, u8>, a: u64, w: u8) -> u64 {
    (0..w as u64).rev().fold(0, |v, i| v << 8 | *m.get(&(a + i)).unwrap_or(&0) as u64)
}

fn put(m: &mut BTreeMap<u64, u8>, a: u64, w: u8, v: u64) {
    for i in 0..w as u64 {
        m.insert(a + i, (v >> (8 * i)) as u8);
    }
}

impl Host for Machine {
    fn read_io(&mut self, port: u16, width: u8) -> u64 {
        let v = (0..width as u16).rev().fold(0u64, |v, i| v << 8 | *self.io.get(&(port + i)).unwrap_or(&0) as u64);
        self.log.push(("in", port as u64, width, v));
        v
    }
    fn write_io(&mut self, port: u16, width: u8, value: u64) {
        self.log.push(("out", port as u64, width, value));
        for i in 0..width as u16 {
            self.io.insert(port + i, (value >> (8 * i)) as u8);
        }
        // A CMOS-style index/data pair at 0x70/0x71 backed by io[0x1000 + index].
        if port == 0x70 {
            let idx = value as u16 & 0xFF;
            let v = *self.io.get(&(0x1000 + idx)).unwrap_or(&0);
            self.io.insert(0x71, v);
        }
        if port == 0x71 {
            let idx = *self.io.get(&0x70).unwrap_or(&0) as u16;
            self.io.insert(0x1000 + idx, value as u8);
        }
    }
    fn read_mem(&mut self, addr: u64, width: u8) -> u64 {
        let v = get(&self.mem, addr, width);
        self.log.push(("rd", addr, width, v));
        v
    }
    fn write_mem(&mut self, addr: u64, width: u8, value: u64) {
        self.log.push(("wr", addr, width, value));
        put(&mut self.mem, addr, width, value);
    }
    fn read_pci(&mut self, _seg: u16, bus: u8, dev: u8, func: u8, off: u16, width: u8) -> u64 {
        (0..width as u16).rev().fold(0, |v, i| v << 8 | *self.pci.get(&(bus, dev, func, off + i)).unwrap_or(&0xFF) as u64)
    }
    fn write_pci(&mut self, _seg: u16, bus: u8, dev: u8, func: u8, off: u16, width: u8, value: u64) {
        for i in 0..width as u16 {
            self.pci.insert((bus, dev, func, off + i), (value >> (8 * i)) as u8);
        }
    }
    fn read_ec(&mut self, address: u8) -> Option<u8> {
        Some(*self.ec.get(&address).unwrap_or(&0))
    }
    fn write_ec(&mut self, address: u8, value: u8) -> bool {
        self.ec.insert(address, value);
        true
    }
    fn sleep_ms(&mut self, ms: u64) {
        self.slept += ms;
    }
    fn stall_us(&mut self, _us: u64) {}
    fn timer_100ns(&mut self) -> u64 {
        12345
    }
    fn debug(&mut self, _m: &str) {}
}

fn load(file: &[u8]) -> (Aml, Machine) {
    let mut m = Machine::default();
    let mut aml = Aml::new();
    aml.load_table(file, &mut m).expect("table loads");
    (aml, m)
}

fn int(aml: &mut Aml, m: &mut Machine, path: &str, args: Vec<Value>) -> u64 {
    match aml.evaluate(path, args, m) {
        Ok(v) => v.as_integer().unwrap_or_else(|| panic!("{path} returned {v:?}")),
        Err(e) => panic!("{path}: {}", e.0),
    }
}

const POWER: &[u8] = include_bytes!("../tests/power.aml");
const FIELDS: &[u8] = include_bytes!("../tests/fields.aml");
const LAPTOP: &[u8] = include_bytes!("../tests/thinkpad.aml");
const REV1: &[u8] = include_bytes!("../tests/rev1.aml");

#[test]
fn sleep_states_are_packages() {
    let (mut aml, mut m) = load(POWER);
    assert_eq!(aml.evaluate("\\_S5", vec![], &mut m).unwrap(), Value::Package(vec![Value::Integer(5), Value::Integer(5), Value::Integer(0), Value::Integer(0)]));
    let s3 = aml.evaluate("\\_S3_", vec![], &mut m).unwrap();
    assert_eq!(s3, Value::Package(vec![Value::Integer(1), Value::Integer(3)]));
}

#[test]
fn devices_are_found_by_hid_and_cid() {
    let (mut aml, mut m) = load(POWER);
    assert_eq!(aml.devices_with_id("PNP0C0C", &mut m), vec![String::from("\\_SB_.PWRB")]);
    assert_eq!(aml.devices_with_id("PNP0C0D", &mut m), vec![String::from("\\_SB_.HIDS")]); // via a _CID package
    assert_eq!(aml.devices_with_id("ATRM0002", &mut m), vec![String::from("\\_SB_.CNT_")]);
    assert_eq!(aml.status("\\_SB.SLPB", &mut m), 0);
    assert_eq!(aml.status("\\_SB.PWRB", &mut m), 0xF);
    assert_eq!(crate::eisa_id(0x0D0C_D041), "PNP0C0D");
}

#[test]
fn initialization_runs_ini_and_osi() {
    let (mut aml, mut m) = load(POWER);
    let ran = aml.initialize(&mut m);
    assert_eq!(ran, 2); // \_SB._INI and CNT._INI
    assert_eq!(int(&mut aml, &mut m, "\\OSYS", vec![]), 2015);
    assert_eq!(int(&mut aml, &mut m, "\\_SB.CNT.COUN", vec![]), 1);
    aml.evaluate("\\_PIC", vec![Value::Integer(1)], &mut m).unwrap();
    assert_eq!(int(&mut aml, &mut m, "\\PICM", vec![]), 1);
}

#[test]
fn methods_compute() {
    let (mut aml, mut m) = load(POWER);
    assert_eq!(int(&mut aml, &mut m, "\\SUMN", vec![Value::Integer(10)]), 55);
    assert_eq!(int(&mut aml, &mut m, "\\SUMN", vec![Value::Integer(100)]), u64::MAX); // early Return (Ones)
    assert_eq!(int(&mut aml, &mut m, "\\BITS", vec![Value::Integer(0xA), Value::Integer(0x35)]), 0xA5);
    assert_eq!(int(&mut aml, &mut m, "\\DIVI", vec![Value::Integer(17), Value::Integer(5)]), 3 << 8 | 2);
    assert_eq!(int(&mut aml, &mut m, "\\NEST", vec![Value::Integer(10)]), 55); // recursion
    assert_eq!(int(&mut aml, &mut m, "\\BRK", vec![]), 3); // Continue, then Break
}

#[test]
fn packages_strings_and_types() {
    let (mut aml, mut m) = load(POWER);
    assert_eq!(int(&mut aml, &mut m, "\\PKG", vec![Value::Integer(2)]), 0x30);
    assert_eq!(aml.evaluate("\\PKG", vec![Value::Integer(3)], &mut m).unwrap(), Value::Package(vec![Value::String("inner".into()), Value::Integer(7)]));
    assert_eq!(int(&mut aml, &mut m, "\\PSET", vec![Value::Integer(1), Value::Integer(0x99)]), 0x99);
    assert_eq!(int(&mut aml, &mut m, "\\PKG", vec![Value::Integer(1)]), 0x99); // the store stuck
    assert_eq!(int(&mut aml, &mut m, "\\SIZE", vec![]), 4 + 5);
    assert_eq!(aml.evaluate("\\STRS", vec![], &mut m).unwrap(), Value::String("lid open".into()));
    assert_eq!(aml.evaluate("\\HEXS", vec![Value::Integer(0x2A)], &mut m).unwrap(), Value::String("0x2A".into()));
    assert_eq!(int(&mut aml, &mut m, "\\MTCH", vec![]), 2); // first element > 6
    assert_eq!(int(&mut aml, &mut m, "\\TYPE", vec![]), 4); // a package
    assert_eq!(int(&mut aml, &mut m, "\\HAS", vec![]), 1); // PWRB exists, NOPE doesn't
}

#[test]
fn gpe_methods_notify() {
    let (mut aml, mut m) = load(POWER);
    aml.evaluate("\\_GPE._L1D", vec![], &mut m).unwrap();
    assert_eq!(aml.notifications, vec![(String::from("\\_SB_.PWRB"), 0x80)]);
}

#[test]
fn io_fields_read_and_write_bits() {
    let (mut aml, mut m) = load(FIELDS);
    m.io.insert(0x400, 0x11);
    m.io.insert(0x401, 0xA5);
    m.io.insert(0x402, 0x08);
    assert_eq!(int(&mut aml, &mut m, "\\B0", vec![]), 0x11);
    assert_eq!(int(&mut aml, &mut m, "\\LO4", vec![]), 0x5);
    assert_eq!(int(&mut aml, &mut m, "\\HI4", vec![]), 0xA);
    assert_eq!(int(&mut aml, &mut m, "\\FLAG", vec![]), 1);
    // Preserve: writing HI4 keeps LO4.
    aml.evaluate_store("\\HI4", 0x3, &mut m);
    assert_eq!(m.io[&0x401], 0x35);
    // A 16-bit field with byte access is two byte writes.
    m.log.clear();
    aml.evaluate_store("\\WRD", 0xBEEF, &mut m);
    assert_eq!((m.io[&0x404], m.io[&0x405]), (0xEF, 0xBE));
    assert_eq!(m.log.iter().filter(|l| l.0 == "out").count(), 2);
    // DWord access, and WriteAsZeros for a partial unit.
    m.io.insert(0x40D, 0xFF);
    m.log.clear();
    aml.evaluate_store("\\PART", 0x7E, &mut m);
    assert_eq!(m.log, vec![("out", 0x40C, 4, 0x7E)]); // no read first
    aml.evaluate_store("\\DW", 0x1234_5678, &mut m);
    assert_eq!(int(&mut aml, &mut m, "\\DW", vec![]), 0x1234_5678);
}

#[test]
fn memory_index_bank_and_pci_fields() {
    let (mut aml, mut m) = load(FIELDS);
    aml.evaluate_store("\\Q64", 0x0102_0304_0506_0708, &mut m);
    assert_eq!(get(&m.mem, 0xFED0_0010, 8), 0x0102_0304_0506_0708);
    assert_eq!(int(&mut aml, &mut m, "\\Q64", vec![]), 0x0102_0304_0506_0708);
    aml.evaluate_store("\\ODD", 0xABC, &mut m);
    assert_eq!(int(&mut aml, &mut m, "\\ODD", vec![]), 0xABC);
    // IndexField through 0x70/0x71.
    m.io.insert(0x1000 + 0x32, 0x20);
    assert_eq!(int(&mut aml, &mut m, "\\CENT", vec![]), 0x20);
    aml.evaluate_store("\\REGA", 0x26, &mut m);
    assert_eq!(m.io[&(0x1000 + 0x0A)], 0x26);
    // BankField: select bank 2, then access.
    aml.evaluate_store("\\BNK2", 0x44, &mut m);
    assert_eq!((m.io[&0x500], m.io[&0x501]), (0x02, 0x44));
    // PCI_Config: bus 0 (from _BBN), device 0x1F function 0 (from _ADR).
    for (i, b) in [0x86u8, 0x80, 0x34, 0x12].iter().enumerate() {
        m.pci.insert((0, 0x1F, 0, i as u16), *b);
    }
    assert_eq!(int(&mut aml, &mut m, "\\_SB.PCI0.LPCB.VID", vec![]), 0x8086);
    assert_eq!(int(&mut aml, &mut m, "\\_SB.PCI0.LPCB.DID", vec![]), 0x1234);
}

#[test]
fn buffer_fields_over_names_and_arguments() {
    let (mut aml, mut m) = load(FIELDS);
    assert_eq!(aml.evaluate("\\BFW", vec![Value::Integer(0xAABB_CCDD)], &mut m).unwrap(), Value::Buffer(vec![0, 0, 0xDD, 0xCC, 0xBB, 0xAA, 0, 0]));
    // _OSC: the caller's capabilities buffer comes back edited.
    let caps = Value::Buffer(vec![0x01, 0, 0, 0, 0xFF, 0x0F, 0, 0]);
    let out = aml.evaluate("\\OSC", vec![Value::Integer(0), Value::Integer(1), Value::Integer(2), caps], &mut m).unwrap();
    assert_eq!(out, Value::Buffer(vec![0x11, 0, 0, 0, 0x1F, 0, 0, 0]));
}

#[test]
fn the_laptop_lid_through_the_embedded_controller() {
    let (mut aml, mut m) = load(LAPTOP);
    // Before _REG, the firmware doesn't touch the EC and says "open".
    assert_eq!(int(&mut aml, &mut m, "\\_SB.LID._LID", vec![]), 1);
    let ecs = aml.devices_with_id("PNP0C09", &mut m);
    assert_eq!(ecs, vec![String::from("\\_SB_.PCI0.LPC_.EC__")]);
    aml.evaluate("\\_SB.PCI0.LPC.EC._REG", vec![Value::Integer(3), Value::Integer(1)], &mut m).unwrap();
    assert_eq!(int(&mut aml, &mut m, "\\_SB.PCI0.LPC.EC._GPE", vec![]), 0x16);
    // The lid closes: the EC clears bit 2 of 0x46 and raises query 0x2A.
    m.ec.insert(0x46, 0b0000_0000);
    aml.evaluate("\\_SB.PCI0.LPC.EC._Q2A", vec![], &mut m).unwrap();
    assert_eq!(aml.notifications, vec![(String::from("\\_SB_.LID_"), 0x80)]);
    assert_eq!(int(&mut aml, &mut m, "\\_SB.LID._LID", vec![]), 0);
    m.ec.insert(0x46, 0b0000_0100);
    assert_eq!(int(&mut aml, &mut m, "\\_SB.LID._LID", vec![]), 1);
}

#[test]
fn revision_1_tables_use_32_bit_integers() {
    let (mut aml, mut m) = load(REV1);
    assert_eq!(int(&mut aml, &mut m, "\\ALL1", vec![]), 0xFFFF_FFFF);
    assert_eq!(int(&mut aml, &mut m, "\\WRP1", vec![]), 1);
    assert_eq!(int(&mut aml, &mut m, "\\NOT1", vec![]), 0xFFFF_FFFF);
}

#[test]
fn bad_input_is_an_error_not_a_crash() {
    let mut m = Machine::default();
    let mut aml = Aml::new();
    assert!(aml.load_table(b"XSDT", &mut m).is_err());
    let mut t = POWER.to_vec();
    t.truncate(120); // cut off mid-term
    t[4..8].copy_from_slice(&120u32.to_le_bytes());
    assert!(aml.load_table(&t, &mut m).is_err());
    assert!(aml.evaluate("\\NOPE", vec![], &mut m).is_err());
}
