//! Reflex: requests answered on the machine, with no model call.
//!
//! Two kinds: built-in phrases (undo, import, keep this, history…), and
//! phrasings *learned* from Claude. When Claude answers a request with one
//! read program, the phrasing becomes a template: words of the request that
//! also appear in the program become slots. "my taxi receipts from this year"
//! → `receipt where merchant ~ taxi and when in 2026` teaches
//! "my {0} receipts from this year", so "my bakery receipts from this year"
//! runs locally with no model call.
//!
//! Honest limits: matching is word-for-word apart from the slots, so a
//! paraphrase ("the receipts for taxis") still goes to Claude; a slot is one
//! word; and writes are never learned, because "tag these" depends on what
//! "these" was.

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
    /// "new workstream NAME".
    NewWorkstream(String),
    /// "switch to NAME".
    Switch(String),
    Program(String),
    /// "/clock 2026-12-07T09:00": the time is now that, and due tasks run
    /// (for tests and demos: the machine's clock may be wrong or early).
    Clock(String),
}

/// A learned phrasing: words (a slot is `None`) and the program, in which
/// `{i}` stands for slot i.
#[derive(Clone, Debug, PartialEq)]
struct Template {
    words: Vec<Option<String>>,
    /// The slot words in the phrase that taught it, in slot order.
    slots: Vec<String>,
    program: String,
}

#[derive(Default, Debug)]
pub struct Reflex {
    learned: Vec<Template>,
    /// (phrase, program) as taught, for persistence.
    pub taught: Vec<(String, String)>,
}

/// Words that never become slots.
const FIXED: [&str; 28] = [
    "the", "and", "for", "from", "with", "this", "that", "these", "show", "list", "open", "find", "what", "how", "much", "many",
    "all", "my", "me", "of", "in", "on", "a", "an", "to", "is", "where", "sort",
];

/// The program's words, lower-case, split at anything not alphanumeric.
fn program_words(p: &str) -> Vec<String> {
    p.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// Replaces whole-word occurrences of `word` (case-insensitive) in `program`.
fn replace_word(program: &str, word: &str, with: &str) -> String {
    let lower = program.to_lowercase();
    let (mut out, mut at) = (String::new(), 0);
    let bytes = lower.as_bytes();
    while let Some(i) = lower[at..].find(word).map(|i| i + at) {
        let end = i + word.len();
        let before_ok = i == 0 || !lower[..i].chars().next_back().is_some_and(char::is_alphanumeric);
        let after_ok = end >= bytes.len() || !lower[end..].chars().next().is_some_and(char::is_alphanumeric);
        out.push_str(&program[at..i]);
        out.push_str(if before_ok && after_ok { with } else { &program[i..end] });
        at = end;
    }
    out.push_str(&program[at..]);
    out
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
        if let Some(t) = raw.strip_prefix("/clock ") {
            return Some(Local::Clock(t.trim().into()));
        }
        let lower = raw.to_lowercase();
        for prefix in ["keep this as ", "keep it as ", "pin this as ", "save this as "] {
            if lower.starts_with(prefix) {
                return Some(Local::Keep(Some(raw[prefix.len()..].trim().trim_matches('"').into())));
            }
        }
        for prefix in ["new workstream ", "start a workstream ", "start workstream "] {
            if lower.starts_with(prefix) && raw.len() > prefix.len() {
                return Some(Local::NewWorkstream(raw[prefix.len()..].trim().trim_matches('"').into()));
            }
        }
        for prefix in ["switch to ", "go to "] {
            if lower.starts_with(prefix) && raw.len() > prefix.len() {
                return Some(Local::Switch(raw[prefix.len()..].trim().trim_matches('"').into()));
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
        let words: Vec<&str> = t.split(' ').collect();
        // Exact phrasings first, then templates with the fewest slots.
        let mut best: Option<(usize, String)> = None;
        for tpl in &self.learned {
            if tpl.words.len() != words.len() {
                continue;
            }
            let mut filled = tpl.program.clone();
            let mut ok = true;
            let mut slot = 0;
            for (w, t) in words.iter().zip(&tpl.words) {
                match t {
                    Some(fixed) if fixed == w => {}
                    Some(_) => {
                        ok = false;
                        break;
                    }
                    None => {
                        filled = filled.replace(&alloc::format!("{{{slot}}}"), w);
                        slot += 1;
                    }
                }
            }
            if ok && best.as_ref().is_none_or(|(n, _)| tpl.slots.len() < *n) {
                best = Some((tpl.slots.len(), filled));
            }
        }
        best.map(|(_, p)| Local::Program(p))
    }

    /// Learns a phrasing → read program pair (as a template). Returns
    /// whether it was learned (only single read programs are).
    pub fn learn(&mut self, text: &str, program: &str) -> bool {
        if !crate::query::parse(program).is_ok_and(|p| p.write.is_none()) || self.lookup(text).is_some_and(|l| !matches!(l, Local::Program(_))) {
            return false;
        }
        let t = normalize(text);
        let pw = program_words(program);
        let mut words = Vec::new();
        let mut slots: Vec<String> = Vec::new();
        let mut templ = String::from(program);
        for w in t.split(' ') {
            let slot = w.chars().count() >= 3 && !FIXED.contains(&w) && pw.iter().any(|p| p == w) && !slots.iter().any(|s| s == w);
            if slot {
                templ = replace_word(&templ, w, &alloc::format!("{{{}}}", slots.len()));
                slots.push(String::from(w));
                words.push(None);
            } else {
                words.push(Some(String::from(w)));
            }
        }
        let exact = Template { words: t.split(' ').map(|w| Some(String::from(w))).collect(), slots: Vec::new(), program: program.into() };
        let general = Template { words, slots, program: templ };
        self.learned.retain(|x| x.words != exact.words && x.words != general.words);
        self.learned.push(exact);
        if !general.slots.is_empty() {
            self.learned.push(general);
        }
        self.taught.retain(|(p, _)| normalize(p) != t);
        self.taught.push((String::from(text), String::from(program)));
        true
    }

    /// How many phrasings were taught.
    pub fn len(&self) -> usize {
        self.taught.len()
    }
    pub fn is_empty(&self) -> bool {
        self.taught.is_empty()
    }
}
