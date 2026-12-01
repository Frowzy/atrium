//! What an imported file *is*: shared by mediad (in Atrium) and the host
//! simulator, so both import exactly the same way.
//!
//! Three strategies, compared by the benchmark (bench/README.md):
//! - [`classify`]: v1 heuristics, what M1.2 shipped;
//! - [`tolerant`]: v2 heuristics, a more forgiving local parser (no model);
//! - [`enrich`]: model-written enrichment (the "semantic import" spike).
#![no_std]

extern crate alloc;

pub mod classify;
pub mod enrich;
pub mod tolerant;

pub use classify::{classify, plural};

use alloc::string::String;
use alloc::vec::Vec;

pub type Props = Vec<(String, String)>;

/// What import knows about a file besides its bytes.
pub struct FileInfo<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub size: u64,
    /// Last-modified time as "YYYY-MM-DDTHH:MM:SS".
    pub modified: Option<String>,
}

pub fn prop<'a>(props: &'a Props, key: &str) -> Option<&'a str> {
    props.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

pub fn set_prop(props: &mut Props, key: &str, value: &str) {
    match props.iter_mut().find(|(k, _)| k == key) {
        Some((_, v)) => *v = value.into(),
        None => props.push((key.into(), value.into())),
    }
}

/// FNV-1a over the content: enough to spot byte-identical duplicates.
pub fn digest(content: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in content {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    alloc::format!("{h:016x}")
}
