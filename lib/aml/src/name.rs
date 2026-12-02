//! Name strings and namespace paths (ACPI 6.5 §20.2.2, §5.3).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// "\\" + segments joined by '.', each segment 4 characters.
pub fn join(scope: &str, seg: &str) -> String {
    if scope == "\\" { format!("\\{seg}") } else { format!("{scope}.{seg}") }
}

pub fn parent(path: &str) -> String {
    match path.rfind('.') {
        Some(i) => String::from(&path[..i]),
        None => String::from("\\"),
    }
}

/// Pads each segment of a hand-written path to four characters
/// ("\\_SB.LID0._LID" → "\\_SB_.LID0._LID").
pub fn normalize(path: &str) -> String {
    let body = path.trim_start_matches('\\');
    let mut out = String::from("\\");
    for (i, seg) in body.split('.').filter(|s| !s.is_empty()).enumerate() {
        if i > 0 {
            out.push('.');
        }
        out.push_str(seg);
        for _ in seg.len()..4 {
            out.push('_');
        }
    }
    out
}

/// A parsed NameString: an absolute path, and whether the search rules
/// apply (a single bare NameSeg).
#[derive(Debug, Clone)]
pub struct NameRef {
    pub path: String,
    pub search: bool,
    /// The last segment, for searching up the tree.
    pub seg: String,
}

fn is_lead(b: u8) -> bool {
    b.is_ascii_uppercase() || b == b'_'
}

/// True if a NameString starts at this byte.
pub fn starts_name(b: u8) -> bool {
    is_lead(b) || b == b'\\' || b == b'^' || b == 0x2E || b == 0x2F
}

/// Parses a NameString at `code[*pos]` relative to `scope`.
pub fn parse(code: &[u8], pos: &mut usize, scope: &str) -> Option<NameRef> {
    let mut base = String::from(scope);
    let mut rooted = false;
    let mut prefixed = false;
    if code.get(*pos) == Some(&b'\\') {
        base = String::from("\\");
        rooted = true;
        *pos += 1;
    } else {
        while code.get(*pos) == Some(&b'^') {
            base = parent(&base);
            prefixed = true;
            *pos += 1;
        }
    }
    let count = match *code.get(*pos)? {
        0x00 => {
            *pos += 1;
            0
        }
        0x2E => {
            *pos += 1;
            2
        }
        0x2F => {
            let n = *code.get(*pos + 1)? as usize;
            *pos += 2;
            n
        }
        _ => 1,
    };
    let mut segs: Vec<String> = Vec::new();
    for _ in 0..count {
        let s = code.get(*pos..*pos + 4)?;
        if !is_lead(s[0]) {
            return None;
        }
        segs.push(String::from_utf8_lossy(s).into_owned());
        *pos += 4;
    }
    let mut path = base;
    for s in &segs {
        path = join(&path, s);
    }
    let seg = segs.last().cloned().unwrap_or_default();
    Some(NameRef { search: !rooted && !prefixed && count == 1, path, seg })
}

/// A PkgLength (§20.2.4); returns the length and advances past its bytes.
pub fn pkg_length(code: &[u8], pos: &mut usize) -> Option<usize> {
    let b0 = *code.get(*pos)?;
    let follow = (b0 >> 6) as usize;
    let mut len = if follow == 0 { (b0 & 0x3F) as usize } else { (b0 & 0x0F) as usize };
    for i in 0..follow {
        len |= (*code.get(*pos + 1 + i)? as usize) << (4 + 8 * i);
    }
    *pos += 1 + follow;
    Some(len)
}

/// Decodes a compressed EISA ID ("PNP0C0D") from its integer form.
pub fn eisa_id(v: u32) -> String {
    let b = v.to_le_bytes();
    let id = (b[0] as u16) << 8 | b[1] as u16;
    let c = |s: u16| (((id >> s) & 0x1F) as u8 + 0x40) as char;
    format!("{}{}{}{:02X}{:02X}", c(10), c(5), c(0), b[2], b[3])
}
