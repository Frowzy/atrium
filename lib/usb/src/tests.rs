use crate::bot::{self, Command, Status};
use crate::ctx::{self, Input};
use crate::desc::{self, Transfer};
use crate::hid::{self, Keyboard};
use crate::ring::{EventRing, Ring, TrbMem};
use crate::setup::{DESC_DEVICE, Setup};
use crate::trb::{self, Event, Trb};
use alloc::vec;
use alloc::vec::Vec;

#[test]
fn setup_packets_match_the_spec_layout() {
    assert_eq!(Setup::get_descriptor(DESC_DEVICE, 0, 0, 18).bytes(), [0x80, 6, 0, 1, 0, 0, 18, 0]);
    assert_eq!(Setup::set_configuration(1).bytes(), [0, 9, 1, 0, 0, 0, 0, 0]);
    assert_eq!(Setup::hid_set_protocol(0, 0).bytes(), [0x21, 0x0B, 0, 0, 0, 0, 0, 0]);
    assert_eq!(Setup::bot_get_max_lun(2).bytes(), [0xA1, 0xFE, 0, 0, 2, 0, 1, 0]);
    assert_eq!(Setup::clear_halt(0x81).bytes(), [0x02, 1, 0, 0, 0x81, 0, 0, 0]);
    assert_eq!(Setup::get_descriptor(DESC_DEVICE, 0, 0, 18).as_u64(), 0x0012_0000_0100_0680);
}

#[test]
fn device_descriptors_parse_even_when_short() {
    let d = [0x12, 0x01, 0x00, 0x02, 0, 0, 0, 0x40, 0x27, 0x06, 0x01, 0x00, 0, 0, 1, 2, 3, 1];
    let dev = desc::device(&d).unwrap();
    assert_eq!((dev.usb_version, dev.max_packet0, dev.vendor, dev.product, dev.serial_index), (0x200, 64, 0x0627, 1, 3));
    let short = desc::device(&d[..8]).unwrap();
    assert_eq!((short.max_packet0, short.vendor), (64, 0));
    assert!(desc::device(&[0x12, 0x02, 0, 0, 0, 0, 0, 0]).is_none());
}

#[test]
fn a_keyboard_configuration_yields_its_interrupt_endpoint() {
    let mut c = vec![0x09, 0x02, 34, 0, 1, 1, 0, 0xA0, 50];
    c.extend([0x09, 0x04, 0, 0, 1, 3, 1, 1, 0]); // HID, boot, keyboard
    c.extend([0x09, 0x21, 0x11, 0x01, 0, 1, 0x22, 0x3F, 0]); // HID descriptor (skipped)
    c.extend([0x07, 0x05, 0x81, 0x03, 8, 0, 10]); // EP1 IN interrupt, 8 bytes, 10 ms
    let cfg = desc::config(&c).unwrap();
    assert_eq!(cfg.value, 1);
    assert_eq!(cfg.interfaces.len(), 1);
    let i = &cfg.interfaces[0];
    assert_eq!((i.class, i.subclass, i.protocol), (3, 1, 1));
    let e = i.endpoints[0];
    assert_eq!((e.address, e.transfer, e.max_packet, e.interval, e.dci()), (0x81, Transfer::Interrupt, 8, 10, 3));
}

#[test]
fn a_mass_storage_configuration_with_superspeed_companions() {
    let mut c = vec![0x09, 0x02, 44, 0, 1, 1, 0, 0x80, 50];
    c.extend([0x09, 0x04, 0, 0, 2, 8, 6, 0x50, 0]);
    c.extend([0x07, 0x05, 0x81, 0x02, 0x00, 0x04, 0]); // bulk IN, 1024
    c.extend([0x06, 0x30, 15, 0, 0, 0]); // companion: burst 15
    c.extend([0x07, 0x05, 0x02, 0x02, 0x00, 0x04, 0]); // bulk OUT
    c.extend([0x06, 0x30, 15, 0, 0, 0]);
    let cfg = desc::config(&c).unwrap();
    let i = &cfg.interfaces[0];
    assert_eq!((i.class, i.subclass, i.protocol), (8, bot::SUBCLASS_SCSI, bot::PROTOCOL_BULK_ONLY));
    assert_eq!(i.endpoints.len(), 2);
    assert_eq!((i.endpoints[0].dci(), i.endpoints[0].max_packet, i.endpoints[0].max_burst), (3, 1024, 15));
    assert_eq!((i.endpoints[1].dci(), i.endpoints[1].is_in()), (4, false));
    // Alternate settings other than 0 are ignored; a truncated tail is tolerated.
    let mut alt = c.clone();
    alt.extend([0x09, 0x04, 0, 1, 0, 8, 6, 0x62, 0]);
    alt[2] = alt.len() as u8;
    assert_eq!(desc::config(&alt).unwrap().interfaces.len(), 1);
    assert_eq!(desc::config(&c[..20]).unwrap().interfaces[0].endpoints.len(), 0);
}

#[test]
fn string_descriptors_decode_utf16() {
    assert_eq!(desc::string(&[10, 3, b'Q', 0, b'E', 0, b'M', 0, b'U', 0]).as_deref(), Some("QEMU"));
    assert_eq!(desc::string(&[6, 3, 0xFC, 0, b' ', 0]).as_deref(), Some("ü"));
    assert_eq!(desc::first_language(&[4, 3, 0x09, 0x04]), Some(0x0409));
}

#[test]
fn hid_usages_map_to_linux_key_codes() {
    let cases = [(0x04, 30), (0x1D, 44), (0x1E, 2), (0x27, 11), (0x28, 28), (0x29, 1), (0x2A, 14), (0x2B, 15), (0x2C, 57), (0x31, 43), (0x38, 53), (0x39, 58), (0x45, 88), (0x4F, 106), (0x50, 105), (0x51, 108), (0x52, 103), (0x58, 96)];
    for (usage, code) in cases {
        assert_eq!(hid::keycode(usage), Some(code), "usage {usage:#x}");
    }
    assert_eq!(hid::keycode(0x00), None);
    assert_eq!(hid::keycode(0xE0), None);
}

#[test]
fn reports_become_presses_and_releases() {
    let mut k = Keyboard::default();
    let mut ev = Vec::new();
    k.report(&[0, 0, 0x04, 0, 0, 0, 0, 0], &mut ev);
    k.report(&[0, 0, 0x04, 0x05, 0, 0, 0, 0], &mut ev); // a held, b pressed
    k.report(&[0, 0, 0x05, 0, 0, 0, 0, 0], &mut ev); // a released (b moved slots)
    k.report(&[0; 8], &mut ev);
    assert_eq!(ev, vec![(30, true), (48, true), (30, false), (48, false)]);
}

#[test]
fn the_consent_chord_keeps_its_order() {
    let mut k = Keyboard::default();
    let mut ev = Vec::new();
    // Ctrl+Alt+Enter in one report, then everything released at once.
    k.report(&[0x05, 0, 0x28, 0, 0, 0, 0, 0], &mut ev);
    assert_eq!(ev, vec![(29, true), (56, true), (28, true)]);
    ev.clear();
    k.report(&[0; 8], &mut ev);
    assert_eq!(ev, vec![(28, false), (29, false), (56, false)]);
    // Shift held across keys, right-side modifiers.
    ev.clear();
    k.report(&[0x20, 0, 0x04, 0, 0, 0, 0, 0], &mut ev);
    assert_eq!(ev, vec![(54, true), (30, true)]);
}

#[test]
fn rollover_reports_change_nothing() {
    let mut k = Keyboard::default();
    let mut ev = Vec::new();
    k.report(&[0, 0, 0x04, 0, 0, 0, 0, 0], &mut ev);
    k.report(&[0, 0, 1, 1, 1, 1, 1, 1], &mut ev);
    k.report(&[0, 0, 0x04, 0, 0, 0, 0, 0], &mut ev);
    assert_eq!(ev, vec![(30, true)]);
    ev.clear();
    k.release_all(&mut ev);
    assert_eq!(ev, vec![(30, false)]);
}

#[test]
fn command_block_wrappers_follow_bot() {
    let cbw = Command::read10(0x1234_5678, 8, 512).cbw(7, 0);
    let want = [
        0x55, 0x53, 0x42, 0x43, 7, 0, 0, 0, 0x00, 0x10, 0, 0, 0x80, 0, 10, // signature, tag, 4096 bytes, IN, LUN 0, 10-byte CDB
        0x28, 0, 0x12, 0x34, 0x56, 0x78, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0,
    ];
    assert_eq!(cbw, want);
    let w = Command::write10(1, 1, 512);
    assert!(!w.data_in);
    assert_eq!(w.cbw(1, 0)[12], 0);
    assert_eq!(Command::inquiry().cbw(2, 0)[14], 6);
}

#[test]
fn status_and_capacity_parse() {
    let csw = [0x55, 0x53, 0x42, 0x53, 7, 0, 0, 0, 0x10, 0, 0, 0, 1];
    assert_eq!(bot::csw(&csw), Some(bot::Csw { tag: 7, residue: 16, status: Status::Failed }));
    let mut bad = csw;
    bad[3] = 0x43;
    assert_eq!(bot::csw(&bad), None);
    assert_eq!(bot::capacity(&[0, 0, 0xFF, 0xFF, 0, 0, 2, 0]), Some((65536, 512)));
    let mut inq = [0u8; 36];
    inq[8..16].copy_from_slice(b"QEMU    ");
    inq[16..32].copy_from_slice(b"QEMU HARDDISK   ");
    assert_eq!(bot::inquiry(&inq), Some(("QEMU".into(), "QEMU HARDDISK".into())));
    let mut s = [0u8; 18];
    s[0] = 0x70;
    s[2] = 0x02;
    s[12] = 0x3A;
    assert_eq!(bot::sense(&s), Some((2, 0x3A, 0))); // not ready: medium not present
}

#[test]
fn control_transfer_trbs() {
    let get = Setup::get_descriptor(DESC_DEVICE, 0, 0, 18);
    let s = Trb::setup_stage(&get);
    assert_eq!((s.kind(), s.status, s.control & trb::IDT != 0, (s.control >> 16) & 3), (trb::SETUP_STAGE, 8, true, 3));
    assert_eq!(s.param, get.as_u64());
    let d = Trb::data_stage(0x1000, 18, true);
    assert_eq!((d.kind(), d.status, d.control & trb::DIR_IN != 0), (trb::DATA_STAGE, 18, true));
    // Status runs opposite to the data, and IN when there's no data stage.
    assert_eq!(Trb::status_stage(true, true).control & trb::DIR_IN, 0);
    assert_ne!(Trb::status_stage(false, false).control & trb::DIR_IN, 0);
    assert_ne!(Trb::status_stage(false, true).control & trb::DIR_IN, 0);
    let set = Trb::setup_stage(&Setup::set_configuration(1));
    assert_eq!((set.control >> 16) & 3, 0);
}

#[test]
fn events_decode() {
    let t = Trb { param: 0xABC0, status: 1 << 24 | 5, control: 32 << 10 | 3 << 16 | 1 << 24 | 1 };
    assert_eq!(trb::event(&t), Event::Transfer { slot: 1, dci: 3, code: 1, trb: 0xABC0, residue: 5 });
    let c = Trb { param: 0x2000, status: 1 << 24, control: 33 << 10 | 4 << 24 | 1 };
    assert_eq!(trb::event(&c), Event::Command { code: 1, trb: 0x2000, slot: 4 });
    let p = Trb { param: 5 << 24, status: 1 << 24, control: 34 << 10 | 1 };
    assert_eq!(trb::event(&p), Event::Port { port: 5 });
    let t2 = Trb::from_bytes(&t.to_bytes());
    assert_eq!(t2, t);
}

#[test]
fn buffers_split_at_64k_boundaries() {
    assert_eq!(trb::pieces(0xFFF0, 0x20), vec![(0xFFF0, 0x10), (0x10000, 0x10)]);
    assert_eq!(trb::pieces(0x10000, 0x20000), vec![(0x10000, 0x10000), (0x20000, 0x10000)]);
    assert_eq!(trb::pieces(0x1000, 31), vec![(0x1000, 31)]);
}

#[test]
fn intervals_and_endpoint_types() {
    let ep = |transfer, address, interval| desc::Endpoint { address, transfer, max_packet: 8, interval, max_burst: 0 };
    assert_eq!(ctx::interval(ctx::FULL_SPEED, &ep(Transfer::Interrupt, 0x81, 10)), 6); // 10 ms ≈ 2^6 × 125 µs
    assert_eq!(ctx::interval(ctx::FULL_SPEED, &ep(Transfer::Interrupt, 0x81, 1)), 3);
    assert_eq!(ctx::interval(ctx::HIGH_SPEED, &ep(Transfer::Interrupt, 0x81, 4)), 3);
    assert_eq!(ctx::interval(ctx::HIGH_SPEED, &ep(Transfer::Bulk, 0x81, 0)), 0);
    assert_eq!(ctx::endpoint_type(&ep(Transfer::Bulk, 0x81, 0)), 6);
    assert_eq!(ctx::endpoint_type(&ep(Transfer::Bulk, 0x02, 0)), 2);
    assert_eq!(ctx::endpoint_type(&ep(Transfer::Interrupt, 0x81, 0)), 7);
    assert_eq!(ctx::max_packet0_from_descriptor(ctx::SUPER_SPEED, 9), 512);
    assert_eq!(ctx::max_packet0_from_descriptor(ctx::FULL_SPEED, 64), 64);
}

#[test]
fn input_contexts_land_where_the_controller_reads_them() {
    for size in [32usize, 64] {
        let mut buf = vec![0u8; Input::bytes(size)];
        let mut i = Input { buf: &mut buf, size };
        i.set_add(0b11);
        i.slot(ctx::HIGH_SPEED, 2, 1);
        i.endpoint(1, ctx::EP_CONTROL, 64, 0, 0, 0x1_2345_6000, 8);
        i.slot_entries(3);
        i.ep0_max_packet(8);
        let dw = |off: usize, n: usize| u32::from_le_bytes(buf[off + n * 4..off + n * 4 + 4].try_into().unwrap());
        assert_eq!(dw(0, 1), 0b11);
        assert_eq!(dw(size, 0), 3 << 20 | 3 << 27);
        assert_eq!(dw(size, 1), 2 << 16);
        let ep0 = 2 * size;
        assert_eq!(dw(ep0, 1), 3 << 1 | 4 << 3 | 8 << 16);
        assert_eq!((dw(ep0, 2), dw(ep0, 3), dw(ep0, 4)), (0x2345_6001, 1, 8));
    }
    let mut dev = [0u8; 32];
    dev[12..16].copy_from_slice(&(2u32 << 27 | 5).to_le_bytes());
    assert_eq!(ctx::slot_state(&dev), (2, 5));
}

#[test]
fn producer_rings_wrap_through_the_link_trb() {
    let mut mem = vec![0u8; 4 * 16];
    let mut r = Ring::new(0x8000, 4);
    for i in 0..3 {
        let at = r.push(&mut mem[..], Trb::with_type(trb::NOOP_COMMAND));
        assert_eq!(at, 0x8000 + i * 16);
    }
    let link = mem[..].read_trb(3);
    assert_eq!((link.kind(), link.param, link.cycle(), link.control & trb::TOGGLE_CYCLE != 0), (trb::LINK, 0x8000, true, true));
    assert_eq!((r.enqueue, r.cycle), (0, false));
    r.push(&mut mem[..], Trb::with_type(trb::NOOP_COMMAND));
    assert!(!mem[..].read_trb(0).cycle());
    assert_eq!(r.dequeue_pointer(), (0x8010, false));
}

#[test]
fn a_td_across_the_link_is_chained_and_published_first_trb_last() {
    let mut mem = vec![0u8; 4 * 16];
    let mut r = Ring::new(0, 4);
    r.push(&mut mem[..], Trb::with_type(trb::NOOP));
    r.push(&mut mem[..], Trb::with_type(trb::NOOP));
    let last = r.push_td(&mut mem[..], &[Trb::normal(0x1000, 512, true), Trb::normal(0x2000, 512, false)]);
    assert_eq!(last, 0); // the second TRB wrapped to slot 0
    let (a, link, b) = (mem[..].read_trb(2), mem[..].read_trb(3), mem[..].read_trb(0));
    assert!(a.cycle() && link.cycle() && link.control & trb::CHAIN != 0);
    assert!(!b.cycle()); // new lap: cycle 0
    assert_eq!(b.param, 0x2000);
}

#[test]
fn event_rings_stop_at_the_cycle_boundary_and_wrap() {
    let mut mem = vec![0u8; 2 * 16];
    let mut e = EventRing::new(0x9000, 2);
    assert!(e.pop(&mem[..]).is_none());
    mem[..].write_trb(0, Trb { param: 1, status: 0, control: 33 << 10 | 1 });
    mem[..].write_trb(1, Trb { param: 2, status: 0, control: 33 << 10 | 1 });
    assert_eq!(e.pop(&mem[..]).unwrap().param, 1);
    assert_eq!(e.dequeue_pointer(), 0x9010);
    assert_eq!(e.pop(&mem[..]).unwrap().param, 2);
    assert!(e.pop(&mem[..]).is_none()); // old lap's cycle bit
    mem[..].write_trb(0, Trb { param: 3, status: 0, control: 33 << 10 });
    assert_eq!(e.pop(&mem[..]).unwrap().param, 3);
}

#[test]
fn hub_descriptors_and_requests() {
    use crate::hub::{self, PORT_RESET};
    // 4 ports; per-port power and over-current; TT think time 16 bit times;
    // 100 ms to power good; no removable bitmap trimming.
    let d = [9, 0x29, 4, 0x29, 0x00, 50, 100, 0x00, 0xFF];
    assert_eq!(hub::descriptor(&d), Some(hub::HubDescriptor { ports: 4, think_time: 1, power_on_ms: 100 }));
    assert!(hub::descriptor(&[9, 0x2A, 4, 0, 0, 50, 0, 0, 0]).is_none(), "the SuperSpeed hub descriptor is another format");
    assert_eq!(Setup::hub_get_descriptor(71).bytes(), [0xA0, 6, 0, 0x29, 0, 0, 71, 0]);
    assert_eq!(Setup::hub_port_status(3).bytes(), [0xA3, 0, 0, 0, 3, 0, 4, 0]);
    assert_eq!(Setup::hub_set_port_feature(2, PORT_RESET).bytes(), [0x23, 3, 4, 0, 2, 0, 0, 0]);
    assert_eq!(Setup::hub_clear_port_feature(2, hub::C_PORT_RESET).bytes(), [0x23, 1, 20, 0, 2, 0, 0, 0]);
}

#[test]
fn hub_port_status_and_change_bitmaps() {
    use crate::hub::{self, PortStatus};
    // Connected, enabled, powered, high-speed; connection and reset changed.
    let s = PortStatus::parse(&[0x03, 0x05, 0x11, 0x00]).unwrap();
    assert!(s.connected() && s.enabled() && !s.resetting() && s.reset_done());
    assert_eq!(s.speed(), ctx::HIGH_SPEED);
    assert_eq!(s.changes_to_clear().collect::<Vec<_>>(), vec![hub::C_PORT_CONNECTION, hub::C_PORT_RESET]);
    assert_eq!(PortStatus::parse(&[0x01, 0x03, 0, 0]).unwrap().speed(), ctx::LOW_SPEED);
    assert_eq!(PortStatus::parse(&[0x01, 0x01, 0, 0]).unwrap().speed(), ctx::FULL_SPEED);
    // Bit 0 is the hub; ports 1, 7 and 8 changed.
    assert_eq!(hub::changed_ports(&[0b1000_0011, 0b0000_0001], 8).collect::<Vec<_>>(), vec![1, 7, 8]);
    assert_eq!(hub::changed_ports(&[0b0000_0001], 4).count(), 0);
}

#[test]
fn route_strings_and_translators() {
    use crate::hub::Location;
    use alloc::string::ToString;
    let root = Location::root(3);
    // A high-speed hub on root port 3 (slot 5); a full-speed keyboard on its port 2.
    let hub = root.child(0, ctx::HIGH_SPEED, 1, ctx::HIGH_SPEED).unwrap();
    assert_eq!((hub.route, hub.tier, hub.tt), (1, 1, None));
    let kbd = hub.child(5, ctx::HIGH_SPEED, 2, ctx::FULL_SPEED).unwrap();
    assert_eq!((kbd.route, kbd.tier, kbd.tt), (0x21, 2, Some((5, 2))));
    assert_eq!(kbd.to_string(), "3.1.2");
    // A full-speed hub behind it keeps the high-speed hub's translator.
    let fs_hub = hub.child(5, ctx::HIGH_SPEED, 4, ctx::FULL_SPEED).unwrap();
    let mouse = fs_hub.child(9, ctx::FULL_SPEED, 1, ctx::LOW_SPEED).unwrap();
    assert_eq!((mouse.route, mouse.tt), (0x141, Some((5, 4))));
    // A full-speed hub straight on a root port: the controller translates.
    let direct = Location::root(1).child(2, ctx::FULL_SPEED, 1, ctx::FULL_SPEED).unwrap();
    assert_eq!((direct.route, direct.tt), (1, None));
    // Five tiers at most; ports 1-15.
    let mut deep = Location::root(1);
    for _ in 0..5 {
        deep = deep.child(1, ctx::HIGH_SPEED, 15, ctx::HIGH_SPEED).unwrap();
    }
    assert_eq!(deep.route, 0xFFFFF);
    assert!(deep.child(1, ctx::HIGH_SPEED, 1, ctx::HIGH_SPEED).is_none());
    assert!(root.child(1, ctx::HIGH_SPEED, 16, ctx::HIGH_SPEED).is_none());
}

#[test]
fn hub_slot_contexts() {
    use crate::hub::Location;
    let mut buf = vec![0u8; Input::bytes(32)];
    let mut i = Input { buf: &mut buf, size: 32 };
    let at = Location { root_port: 2, route: 0x31, tier: 2, tt: Some((4, 3)) };
    i.slot_at(ctx::FULL_SPEED, &at, 3, Some(ctx::HubInfo { ports: 7, think_time: 2 }));
    let dw = |n: usize| u32::from_le_bytes(buf[32 + n * 4..36 + n * 4].try_into().unwrap());
    assert_eq!(dw(0), 0x31 | 1 << 20 | 1 << 26 | 3 << 27);
    assert_eq!(dw(1), 2 << 16 | 7 << 24);
    assert_eq!(dw(2), 4 | 3 << 8 | 2 << 16);
}
