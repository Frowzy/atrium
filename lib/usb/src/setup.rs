//! Control-transfer SETUP packets (USB 2.0 §9.3, HID §7.2, BOT §3).

/// An 8-byte SETUP packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

pub const DESC_DEVICE: u8 = 1;
pub const DESC_CONFIG: u8 = 2;
pub const DESC_STRING: u8 = 3;

impl Setup {
    /// The packet as it goes on the wire (and into a Setup Stage TRB).
    pub fn bytes(&self) -> [u8; 8] {
        let v = self.value.to_le_bytes();
        let i = self.index.to_le_bytes();
        let l = self.length.to_le_bytes();
        [self.request_type, self.request, v[0], v[1], i[0], i[1], l[0], l[1]]
    }
    pub fn as_u64(&self) -> u64 {
        u64::from_le_bytes(self.bytes())
    }
    /// Data flows device → host.
    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }
    pub fn get_descriptor(kind: u8, index: u8, lang: u16, length: u16) -> Setup {
        Setup { request_type: 0x80, request: 6, value: (kind as u16) << 8 | index as u16, index: lang, length }
    }
    pub fn set_configuration(value: u8) -> Setup {
        Setup { request_type: 0x00, request: 9, value: value as u16, index: 0, length: 0 }
    }
    /// Clears ENDPOINT_HALT on an endpoint (by address, e.g. 0x81).
    pub fn clear_halt(endpoint: u8) -> Setup {
        Setup { request_type: 0x02, request: 1, value: 0, index: endpoint as u16, length: 0 }
    }
    /// HID SET_PROTOCOL: 0 = boot protocol.
    pub fn hid_set_protocol(interface: u8, protocol: u16) -> Setup {
        Setup { request_type: 0x21, request: 0x0B, value: protocol, index: interface as u16, length: 0 }
    }
    /// HID SET_IDLE with duration 0: report only on change.
    pub fn hid_set_idle(interface: u8) -> Setup {
        Setup { request_type: 0x21, request: 0x0A, value: 0, index: interface as u16, length: 0 }
    }
    /// Bulk-Only Mass Storage Reset.
    pub fn bot_reset(interface: u8) -> Setup {
        Setup { request_type: 0x21, request: 0xFF, value: 0, index: interface as u16, length: 0 }
    }
    pub fn bot_get_max_lun(interface: u8) -> Setup {
        Setup { request_type: 0xA1, request: 0xFE, value: 0, index: interface as u16, length: 1 }
    }
}
