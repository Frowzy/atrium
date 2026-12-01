//! HID boot-protocol keyboards (HID 1.11 Appendix B): 8-byte reports
//! turned into key presses and releases with Linux key codes, which is what
//! inputd already understands.

/// Modifier bits 0-7 of byte 0: LCtrl, LShift, LAlt, LGUI, RCtrl, RShift, RAlt, RGUI.
const MODIFIERS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

/// HID Usage Tables, Keyboard/Keypad page (0x07), usages 0x00-0x65 →
/// Linux key codes (0 = no key).
const USAGE: [u8; 0x66] = [
    0, 0, 0, 0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, // 0x00-0x0F: a-l
    50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44, 2, 3, // 0x10-0x1F: m-z, 1, 2
    4, 5, 6, 7, 8, 9, 10, 11, 28, 1, 14, 15, 57, 12, 13, 26, // 0x20-0x2F: 3-0, Enter, Esc, BS, Tab, Space, - = [
    27, 43, 43, 39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64, // 0x30-0x3F: ] \ # ; ' ` , . / Caps F1-F6
    65, 66, 67, 68, 87, 88, 99, 70, 119, 110, 102, 104, 111, 107, 109, 106, // 0x40-0x4F: F7-F12 PrtSc ScrLk Pause Ins Home PgUp Del End PgDn Right
    105, 108, 103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71, // 0x50-0x5F: Left Down Up NumLk KP/ * - + Enter 1-6 7
    72, 73, 82, 83, 86, 127, // 0x60-0x65: KP8 KP9 KP0 KP. 102nd Compose
];

/// The Linux key code for a keyboard-page usage, if it has one.
pub fn keycode(usage: u8) -> Option<u16> {
    USAGE.get(usage as usize).copied().filter(|&c| c != 0).map(u16::from)
}

/// A key changed state: (Linux key code, pressed).
pub type KeyEvent = (u16, bool);

/// Tracks the last report and turns each new one into key events.
#[derive(Default, Clone)]
pub struct Keyboard {
    last: [u8; 8],
}

impl Keyboard {
    /// Events for a new report, in an order that keeps chords intact:
    /// modifier presses, key releases, key presses, modifier releases.
    /// Rollover reports (usage 0x01: too many keys down) change nothing.
    pub fn report(&mut self, report: &[u8], out: &mut alloc::vec::Vec<KeyEvent>) {
        if report.len() < 3 {
            return;
        }
        let mut r = [0u8; 8];
        let n = report.len().min(8);
        r[..n].copy_from_slice(&report[..n]);
        if r[2..].contains(&1) {
            return;
        }
        let (old_mods, new_mods) = (self.last[0], r[0]);
        for (bit, code) in MODIFIERS.iter().enumerate() {
            if new_mods & !old_mods & (1 << bit) != 0 {
                out.push((*code, true));
            }
        }
        let down = |rep: &[u8; 8], u: u8| u > 3 && rep[2..].contains(&u);
        for &u in &self.last[2..] {
            if u > 3 && !down(&r, u) {
                if let Some(c) = keycode(u) {
                    out.push((c, false));
                }
            }
        }
        for &u in &r[2..] {
            if u > 3 && !down(&self.last, u) {
                if let Some(c) = keycode(u) {
                    out.push((c, true));
                }
            }
        }
        for (bit, code) in MODIFIERS.iter().enumerate() {
            if old_mods & !new_mods & (1 << bit) != 0 {
                out.push((*code, false));
            }
        }
        self.last = r;
    }

    /// Releases for everything still held (the keyboard went away).
    pub fn release_all(&mut self, out: &mut alloc::vec::Vec<KeyEvent>) {
        self.report(&[0u8; 8], out);
    }
}
