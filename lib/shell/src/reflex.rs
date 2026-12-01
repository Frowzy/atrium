//! Reflex: requests answered on the machine, with no model call.
//!
//! Two kinds: a few built-in phrases (undo, import, approve), and phrasings
//! *learned* from Claude: when Claude answers a request with a read program,
//! the exact (normalised) phrasing is remembered, and asking again runs the
//! program locally. Honest limits: matching is exact after normalisation, so
//! it is a cache, not language understanding; and writes are never learned,
//! because "tag these" depends on what "these" was.

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq)]
pub enum Local {
    Undo,
    Import,
    Approve,
    Reject,
    /// "keep this [as NAME]": the newest view becomes a lens.
    Keep(Option<String>),
    /// "open NAME": a lens by name (or, if none matches, a request for Claude).
    Open(String),
    /// "unpin NAME" / "close NAME".
    Unpin(String),
    /// "/do PROGRAM": the person runs a program themselves.
    Do(String),
    /// "history": scrub the Seal timeline with the arrow keys.
    History,
    Program(String),
}

#[derive(Default, Debug)]
pub struct Reflex {
    learned: Vec<(String, String)>,
}

pub fn normalize(text: &str) -> String {
    let lower = text.trim().trim_start_matches('/').to_lowercase();
    let cleaned: String = lower.chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { ' ' }).collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Reflex {
    pub fn lookup(&self, text: &str) -> Option<Local> {
        let raw = text.trim();
        if let Some(p) = raw.strip_prefix("/do ") {
            return Some(Local::Do(p.trim().into()));
        }
        let lower = raw.to_lowercase();
        for prefix in ["keep this as ", "keep it as ", "pin this as ", "save this as "] {
            if lower.starts_with(prefix) {
                return Some(Local::Keep(Some(raw[prefix.len()..].trim().trim_matches('"').into())));
            }
        }
        for (prefix, unpin) in [("open ", false), ("unpin ", true), ("close ", true)] {
            if lower.starts_with(prefix) && raw.len() > prefix.len() {
                let name: String = raw[prefix.len()..].trim().trim_matches('"').into();
                return Some(if unpin { Local::Unpin(name) } else { Local::Open(name) });
            }
        }
        let t = normalize(text);
        if matches!(t.as_str(), "keep this" | "keep it" | "pin this" | "keep that") {
            return Some(Local::Keep(None));
        }
        if matches!(t.as_str(), "history" | "show history" | "timeline" | "show the timeline" | "what changed") {
            return Some(Local::History);
        }
        match t.as_str() {
            "undo" | "undo that" | "undo it" | "revert that" | "take that back" => return Some(Local::Undo),
            "import" | "import the files" | "import these files" | "import everything" => return Some(Local::Import),
            "approve" | "yes do it" | "go ahead" => return Some(Local::Approve),
            "reject" | "no don t" | "cancel" => return Some(Local::Reject),
            _ => {}
        }
        self.learned.iter().find(|(p, _)| *p == t).map(|(_, prog)| Local::Program(prog.clone()))
    }

    /// Remembers a phrasing → read program pair.
    pub fn learn(&mut self, text: &str, program: &str) {
        if crate::query::parse(program).is_ok_and(|p| p.write.is_none()) {
            let t = normalize(text);
            self.learned.retain(|(p, _)| *p != t);
            self.learned.push((t, program.into()));
        }
    }

    pub fn len(&self) -> usize {
        self.learned.len()
    }
    pub fn is_empty(&self) -> bool {
        self.learned.is_empty()
    }
}
