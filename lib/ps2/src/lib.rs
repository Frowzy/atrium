//! PS/2 keyboards through an i8042 controller with translation on: Scan
//! Code Set 1 (IBM PC/AT Technical Reference; the set the controller
//! translates to). A make code's low 7 bits are the Linux key code for the
//! main block (Linux's codes were taken from this set); E0-prefixed codes
//! are the extended keys. Break codes add 0x80. Held keys repeat in
//! hardware, as repeated make codes.
#![no_std]

/// E0-prefixed make codes → Linux key codes.
fn extended(code: u8) -> Option<u16> {
    Some(match code {
        0x1C => 96,  // keypad Enter
        0x1D => 97,  // right Ctrl
        0x35 => 98,  // keypad /
        0x38 => 100, // right Alt (AltGr)
        0x47 => 102, // Home
        0x48 => 103, // Up
        0x49 => 104, // Page Up
        0x4B => 105, // Left
        0x4D => 106, // Right
        0x4F => 107, // End
        0x50 => 108, // Down
        0x51 => 109, // Page Down
        0x52 => 110, // Insert
        0x53 => 111, // Delete
        0x5B => 125, // left GUI
        0x5C => 126, // right GUI
        0x5D => 127, // Menu
        _ => return None,
    })
}

/// Turns the byte stream into (Linux key code, value): 1 pressed, 0
/// released, 2 repeated.
#[derive(Default)]
pub struct Decoder {
    e0: bool,
    /// E1 (Pause) sends 6 bytes we skip.
    skip: u8,
    down: [u64; 4],
}

impl Decoder {
    fn held(&self, code: u16) -> bool {
        self.down[(code / 64) as usize % 4] >> (code % 64) & 1 != 0
    }
    fn set(&mut self, code: u16, on: bool) {
        let w = &mut self.down[(code / 64) as usize % 4];
        if on {
            *w |= 1 << (code % 64);
        } else {
            *w &= !(1 << (code % 64));
        }
    }

    pub fn feed(&mut self, byte: u8) -> Option<(u16, u32)> {
        if self.skip > 0 {
            self.skip -= 1;
            return None;
        }
        match byte {
            0xE0 => {
                self.e0 = true;
                return None;
            }
            0xE1 => {
                self.skip = 5;
                return None;
            }
            // 0xAA is both left Shift's release and the keyboard's "self-test
            // passed" (after a reset or a hot-plug): a release only while
            // Shift is down.
            0xAA if !self.e0 && !self.held(42) => return None,
            // Controller and keyboard replies (ACK, resend, echo, errors).
            0xFA | 0xFE | 0xFF | 0x00 | 0xEE | 0xFC | 0xFD => {
                self.e0 = false;
                return None;
            }
            _ => {}
        }
        let e0 = core::mem::take(&mut self.e0);
        let make = byte & 0x7F;
        let released = byte & 0x80 != 0;
        let code = if e0 {
            // E0 2A / E0 AA: the "fake shifts" around Print Screen and others.
            if make == 0x2A || make == 0x36 {
                return None;
            }
            extended(make)?
        } else if make <= 0x58 {
            make as u16
        } else {
            return None;
        };
        if released {
            self.set(code, false);
            Some((code, 0))
        } else {
            let again = self.held(code);
            self.set(code, true);
            Some((code, if again { 2 } else { 1 }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Decoder;

    fn run(bytes: &[u8]) -> [(u16, u32); 8] {
        let mut d = Decoder::default();
        let mut out = [(0u16, 0u32); 8];
        let mut n = 0;
        for b in bytes {
            if let Some(e) = d.feed(*b) {
                out[n] = e;
                n += 1;
            }
        }
        out
    }

    #[test]
    fn letters_and_digits_are_linux_codes() {
        // 'a' down/up, '1' down/up, Enter down.
        let r = run(&[0x1E, 0x9E, 0x02, 0x82, 0x1C]);
        assert_eq!(&r[..5], &[(30, 1), (30, 0), (2, 1), (2, 0), (28, 1)]);
    }

    #[test]
    fn extended_keys_and_hardware_repeat() {
        // Right Ctrl, Up held (repeat), Up released, keypad Enter.
        let r = run(&[0xE0, 0x1D, 0xE0, 0x48, 0xE0, 0x48, 0xE0, 0xC8, 0xE0, 0x9D, 0xE0, 0x1C]);
        assert_eq!(&r[..6], &[(97, 1), (103, 1), (103, 2), (103, 0), (97, 0), (96, 1)]);
    }

    #[test]
    fn left_shift_release_is_not_a_self_test_reply() {
        // Shift down, 'a', Shift up (0xAA), 'a': then a real self-test reply.
        let r = run(&[0x2A, 0x1E, 0x9E, 0xAA, 0x1E, 0x9E, 0xAA]);
        assert_eq!(&r[..7], &[(42, 1), (30, 1), (30, 0), (42, 0), (30, 1), (30, 0), (0, 0)]);
    }

    #[test]
    fn the_consent_chord() {
        // Left Ctrl, left Alt, Enter, then releases.
        let r = run(&[0x1D, 0x38, 0x1C, 0x9C, 0xB8, 0x9D]);
        assert_eq!(&r[..6], &[(29, 1), (56, 1), (28, 1), (28, 0), (56, 0), (29, 0)]);
    }

    #[test]
    fn replies_and_pause_are_skipped() {
        // ACK, self-test passed, Pause (E1 1D 45 E1 9D C5), then 'q'.
        let r = run(&[0xFA, 0xAA, 0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5, 0x10]);
        assert_eq!(r[0], (16, 1));
        // Print Screen's fake shift is dropped; its own code isn't mapped.
        let r = run(&[0xE0, 0x2A, 0xE0, 0x37, 0x1E]);
        assert_eq!(r[0], (30, 1));
    }
}
