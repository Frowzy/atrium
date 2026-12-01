//! Import heuristics v1: local, deterministic typing of imported files. It
//! works offline and costs nothing; it is the floor the benchmark measures
//! the other import strategies against.

use crate::FileInfo;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub(crate) fn ext(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
}

pub(crate) fn stem(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(s, _)| s)
}

/// Value of a "Key: value" line, case-insensitive key.
pub(crate) fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(key).then(|| v.trim())
    })
}

pub(crate) fn is_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 10 && b[4] == b'-' && b[7] == b'-' && b[..4].iter().chain(&b[5..7]).chain(&b[8..10]).all(u8::is_ascii_digit)
}

/// (width, height) from a PNG IHDR or a JPEG SOF marker.
pub(crate) fn image_size(d: &[u8]) -> Option<(u32, u32)> {
    if d.len() >= 24 && d.starts_with(&[0x89, b'P', b'N', b'G']) {
        let w = u32::from_be_bytes(d[16..20].try_into().ok()?);
        let h = u32::from_be_bytes(d[20..24].try_into().ok()?);
        return Some((w, h));
    }
    if d.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2;
        while i + 9 < d.len() {
            if d[i] != 0xFF {
                return None;
            }
            let marker = d[i + 1];
            let len = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
            if matches!(marker, 0xC0..=0xC3) {
                let h = u16::from_be_bytes([d[i + 5], d[i + 6]]) as u32;
                let w = u16::from_be_bytes([d[i + 7], d[i + 8]]) as u32;
                return Some((w, h));
            }
            i += 2 + len;
        }
    }
    None
}

pub fn plural(ty: &str, n: usize) -> String {
    match (ty, n) {
        (t, 1) => t.to_string(),
        ("photo", _) => "photos".into(),
        (t, _) => alloc::format!("{t}s"),
    }
}

/// Object type and properties for an imported file.
pub fn classify(e: &FileInfo, content: &[u8]) -> (&'static str, Vec<(String, String)>) {
    let name = e.name;
    let mut props: Vec<(String, String)> = Vec::new();
    let mut p = |k: &str, v: &str| props.push((k.to_string(), v.to_string()));
    p("title", stem(name));
    p("filename", name);
    p("path", e.path);
    p("size", &alloc::format!("{}", e.size));
    if let Some(m) = &e.modified {
        p("modified", m);
    }
    let text = core::str::from_utf8(content).ok();
    let ty = match ext(name).as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" => {
            if let Some((w, h)) = image_size(content) {
                p("width", &alloc::format!("{w}"));
                p("height", &alloc::format!("{h}"));
            }
            if let Some(m) = &e.modified {
                p("taken", &m[..10]);
            }
            "photo"
        }
        "pdf" => "pdf",
        "csv" => "dataset",
        "txt" | "md" | "text" => {
            let t = text.unwrap_or("");
            let date = field(t, "date").filter(|d| is_iso_date(d));
            let total = field(t, "total");
            if let (Some(date), Some(total)) = (date, total) {
                let mut parts = total.split_whitespace();
                let amount = parts.next().unwrap_or("").replace(',', ".");
                p("date", &date[..10]);
                p("amount", &amount);
                if let Some(cur) = parts.next() {
                    p("currency", cur);
                }
                if let Some(m) = field(t, "merchant") {
                    p("merchant", m);
                }
                "receipt"
            } else if name.ends_with(".md") {
                "note"
            } else {
                "document"
            }
        }
        _ => "file",
    };
    (ty, props)
}
