use crate::desc::*;

#[test]
fn models_are_recognised() {
    assert_eq!(model(0x10C9), Some(("82576", Family::I82576, true)));
    assert_eq!(model(0x15F3).map(|m| m.1), Some(Family::I225));
    assert_eq!(model(0x125B).map(|m| m.0), Some("I226"));
    assert_eq!(model(0x100E), None); // the older e1000 isn't this family
}

#[test]
fn transmit_descriptors_follow_the_advanced_layout() {
    let d = tx_data(0x1234_5000, 60);
    assert_eq!(u64::from_le_bytes(d[0..8].try_into().unwrap()), 0x1234_5000);
    let q1 = u64::from_le_bytes(d[8..16].try_into().unwrap());
    assert_eq!(q1 & 0xFFFF, 60); // DTALEN
    assert_eq!((q1 >> 20) & 0xF, 0b0011); // advanced data descriptor
    assert_eq!((q1 >> 24) & 0xFF, 0b0010_1011); // DEXT, RS, IFCS, EOP
    assert_eq!(q1 >> 46, 60); // PAYLEN
    assert!(!tx_done(&d));
    let mut w = d;
    w[12] |= 1;
    assert!(tx_done(&w));
}

#[test]
fn receive_write_back_is_decoded() {
    let r = rx_read(0x8000);
    assert_eq!(rx_done(&r), None);
    let mut w = [0u8; 16];
    w[8..12].copy_from_slice(&0b11u32.to_le_bytes()); // DD, EOP
    w[12..14].copy_from_slice(&342u16.to_le_bytes());
    assert_eq!(rx_done(&w), Some(Received { len: 342, end_of_packet: true, error: false }));
    w[8..12].copy_from_slice(&(0b11u32 | 1 << 29).to_le_bytes()); // an error bit
    assert!(rx_done(&w).unwrap().error);
}

#[test]
fn mac_address_and_speed() {
    assert_eq!(mac_from(0x5634_1252, 0x8000_5452), Some([0x52, 0x12, 0x34, 0x56, 0x52, 0x54]));
    assert_eq!(mac_from(0x5634_1252, 0x0000_5452), None);
    assert_eq!(speed_mbps(2 << 6, Family::I82576), 1000);
    assert_eq!(speed_mbps(1 << 6, Family::I210), 100);
    assert_eq!(speed_mbps(1 << 22 | 2 << 6, Family::I225), 2500);
}
