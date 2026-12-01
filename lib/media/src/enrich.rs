//! Model-written enrichment (the "semantic import" spike).
//!
//! Import sends batches of files (text excerpts, and images as images) to a
//! small, fast model, which answers with one JSON object per file: its type,
//! date, merchant, amount, topic, trip and a one-line description. The answer
//! is merged *under* what the file's own text says: the model fills gaps and
//! never overrides a value parsed from the source, and every key it supplied
//! is recorded in `enriched_by_model`, so provenance survives.

use crate::{Props, prop, set_prop};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use web::json::{self, Value};

pub const MODEL: &str = "claude-haiku-5-5";

pub const SYSTEM: &str = "You catalogue files a person imported from a USB stick into their personal data store. \
For every file you are shown, output exactly one line of JSON and nothing else, in this form: \
{\"n\":<file number>,\"type\":\"receipt|note|photo|document|statement|other\",\"date\":\"YYYY-MM-DD or YYYY-MM\",\
\"merchant\":\"...\",\"amount\":\"12.40\",\"currency\":\"EUR\",\"topic\":\"...\",\"description\":\"one short sentence\"}. \
Omit keys you cannot determine; never guess an amount or a date that is not written in the file. \
A photographed receipt is a receipt. Dates written day-first (14/07/2026) are European.";

const KEYS: [&str; 6] = ["date", "merchant", "amount", "currency", "topic", "description"];

pub struct Item<'a> {
    pub n: usize,
    pub path: &'a str,
    /// The local heuristic's type, as a hint.
    pub hint: &'a str,
    /// Up to ~600 characters of text content.
    pub text: Option<&'a str>,
    /// ("image/png", bytes) for pictures.
    pub image: Option<(&'a str, &'a [u8])>,
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            out.push(if k <= c.len() { T[(n >> (18 - 6 * k)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

/// The Messages API request body for one batch.
pub fn request_body(items: &[Item], model: &str) -> String {
    let mut blocks = Vec::new();
    for it in items {
        let mut header = format!("File {}: {} (looks like: {})", it.n, it.path, it.hint);
        if let Some(t) = it.text {
            let excerpt: String = t.chars().take(600).collect();
            header += &format!("\n---\n{excerpt}\n---");
        }
        blocks.push(Value::obj(alloc::vec![("type", "text".into()), ("text", header.as_str().into())]));
        if let Some((mime, bytes)) = it.image {
            let source = Value::obj(alloc::vec![("type", "base64".into()), ("media_type", mime.into()), ("data", base64(bytes).as_str().into())]);
            blocks.push(Value::obj(alloc::vec![("type", "image".into()), ("source", source)]));
        }
    }
    Value::obj(alloc::vec![
        ("model", model.into()),
        ("max_tokens", Value::int(64 * items.len() as i64 + 256)),
        ("system", SYSTEM.into()),
        ("messages", Value::Array(alloc::vec![Value::obj(alloc::vec![("role", "user".into()), ("content", Value::Array(blocks))])])),
    ])
    .to_json()
}

/// Parses the model's JSON lines into (file number, type, props).
pub fn parse(text: &str) -> Vec<(usize, String, Props)> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| l.starts_with('{')) {
        let Ok(v) = json::parse(line) else { continue };
        let Some(n) = v.get("n").and_then(Value::as_i64) else { continue };
        let ty = v.str("type").unwrap_or("other").to_string();
        let mut props = Props::new();
        for k in KEYS {
            let val = match v.get(k) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(s)) => s.clone(),
                _ => continue,
            };
            if !val.is_empty() {
                props.push((k.into(), val));
            }
        }
        out.push((n as usize, ty, props));
    }
    out
}

/// Merges a model's answer under the source-derived properties.
pub fn merge(ty: &mut String, props: &mut Props, model_ty: &str, model: &Props) {
    let mut supplied = Vec::new();
    // The type is a judgment, but a receipt or statement parsed from its own
    // text keeps its type.
    if !matches!(ty.as_str(), "receipt" | "statement") && matches!(model_ty, "receipt" | "note" | "document" | "statement" | "photo") && ty != model_ty {
        *ty = model_ty.into();
        supplied.push("type");
    }
    for (k, v) in model {
        if prop(props, k).is_none() {
            set_prop(props, k, v);
            supplied.push(k.as_str());
        }
    }
    if !supplied.is_empty() {
        set_prop(props, "enriched_by_model", &supplied.join(","));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn parse_and_merge_keep_source_values_first() {
        let answer = "{\"n\":0,\"type\":\"receipt\",\"date\":\"2026-07-14\",\"amount\":\"3.80\",\"merchant\":\"Pastelaria Belém\"}\n\
                      garbage line\n{\"n\":1,\"type\":\"note\",\"topic\":\"Garden\"}";
        let got = parse(answer);
        assert_eq!(got.len(), 2);
        let mut ty = String::from("photo");
        let mut props: Props = alloc::vec![("date".into(), "2026-07-15".into())];
        merge(&mut ty, &mut props, &got[0].1, &got[0].2);
        assert_eq!(ty, "receipt");
        assert_eq!(prop(&props, "date"), Some("2026-07-15"), "the source's own value wins");
        assert_eq!(prop(&props, "amount"), Some("3.80"));
        assert_eq!(prop(&props, "enriched_by_model"), Some("type,merchant,amount"));
        let body = request_body(&[Item { n: 0, path: "DCIM/IMG_1.png", hint: "photo", text: None, image: Some(("image/png", b"x")) }], MODEL);
        assert!(body.contains("\"media_type\":\"image/png\"") && body.contains(MODEL));
    }
}
