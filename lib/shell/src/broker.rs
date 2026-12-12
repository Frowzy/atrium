//! The broker's policy core: delegations, mediation and the effects journal.
//!
//! Authority comes from the person's intent, not from whichever process asks:
//! a delegation is a narrowed, expiring grant derived from an intent, and
//! every changeset is checked against it before anything changes. Every
//! effect lands in the journal, which is both the audit trail (the old
//! "Ledger") and the undo timeline shown in the Seal.

use crate::change::Changeset;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Read,
    /// Local and reversible by cause: the only class M1 can produce.
    Local,
    /// Leaves the machine (e-mail, upload): not undoable. M2+.
    External,
    Financial,
}

#[derive(Clone, Debug)]
pub struct Delegation {
    pub intent: String,
    /// Object types it may touch; empty means any.
    pub types: Vec<String>,
    /// Keys it may set; empty means any.
    pub keys: Vec<String>,
    pub create: bool,
    pub delete: bool,
    /// Above this many objects the person is asked.
    pub max_objects: usize,
    /// Unix seconds; 0 means "until the workstream ends".
    pub expires: u64,
}

impl Delegation {
    /// What the person's own request in a workstream grants by default:
    /// local, reversible edits of modest size.
    pub fn workstream(intent: &str) -> Self {
        Delegation { intent: intent.into(), types: Vec::new(), keys: Vec::new(), create: true, delete: false, max_objects: 100, expires: 0 }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Auto,
    /// Needs the person's approval in the Seal, with the reason shown.
    Ask(String),
    Deny(String),
}

/// Decides what happens to a proposed changeset. `tainted` means the agent
/// read external content (web, e-mail, imported text) in this turn.
pub fn mediate(cs: &Changeset, types: &[&str], d: &Delegation, tainted: bool, now: u64) -> Decision {
    if d.expires != 0 && now > d.expires {
        return Decision::Deny(format!("the delegation for “{}” has expired", d.intent));
    }
    if let Some(t) = types.iter().find(|t| !d.types.is_empty() && !d.types.iter().any(|a| a == *t)) {
        return Decision::Deny(format!("“{}” does not cover {t} objects", d.intent));
    }
    if let Some(k) = cs.keys().into_iter().find(|k| !d.keys.is_empty() && !d.keys.iter().any(|a| a == k)) {
        return Decision::Deny(format!("“{}” does not allow setting {k}", d.intent));
    }
    if cs.creates() > 0 && !d.create {
        return Decision::Deny(String::from("this delegation may not create objects"));
    }
    if cs.ops.is_empty() {
        return Decision::Deny(String::from("the change matches no objects"));
    }
    // What anyone may do is the person's decision: changing a workstream's
    // policy (anything but its title or goal) always needs the chord.
    if types.contains(&crate::WORKSTREAM_TYPE) && cs.keys().iter().any(|k| !matches!(*k, "title" | "goal")) {
        return Decision::Ask(String::from("changes what Claude may do in a workstream"));
    }
    // A task is authority over the future: making one, or widening one
    // (anything but its title, or pausing/cancelling it), needs the chord.
    if types.contains(&crate::task::TASK_TYPE) && cs.ops.iter().any(widens_task) {
        return Decision::Ask(String::from("schedules work that runs without you"));
    }
    if cs.deletes() > 0 && !d.delete {
        return Decision::Ask(format!("deletes {} object{}", cs.deletes(), if cs.deletes() == 1 { "" } else { "s" }));
    }
    if cs.objects() > d.max_objects {
        return Decision::Ask(format!("changes {} objects", cs.objects()));
    }
    if tainted {
        return Decision::Ask(String::from("proposed after reading external content"));
    }
    Decision::Auto
}

fn widens_task(op: &crate::change::Op) -> bool {
    use crate::change::Op;
    match op {
        Op::Create { ty, .. } => ty == crate::task::TASK_TYPE,
        Op::Set { props, .. } => props.iter().any(|(k, v)| match k.as_str() {
            "title" => false,
            "status" => v == "active",
            _ => true,
        }),
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub cause: String,
    pub intent: String,
    /// "person", "claude", "reflex", "import"…
    pub agent: String,
    pub summary: String,
    pub class: Class,
    pub objects: usize,
    pub decision: String,
    pub time: u64,
    /// Set when a later undo reversed this entry.
    pub undone_by: Option<String>,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Read => "read",
            Class::Local => "local",
            Class::External => "external",
            Class::Financial => "financial",
        }
    }
    pub fn parse(s: &str) -> Class {
        match s {
            "read" => Class::Read,
            "external" => Class::External,
            "financial" => Class::Financial,
            _ => Class::Local,
        }
    }
}

/// Journal entries are kept in the Vault as `effect` objects (written under
/// the Vault cause [`JOURNAL_CAUSE`], so undoing an effect never removes its
/// own record), in the same commit as the change they describe.
pub const JOURNAL_TYPE: &str = "effect";
pub const JOURNAL_CAUSE: &str = "journal";

impl Entry {
    pub fn to_props(&self, seq: u32) -> Vec<(String, String)> {
        let mut p = alloc::vec![
            (String::from("cause"), self.cause.clone()),
            (String::from("intent"), self.intent.clone()),
            (String::from("agent"), self.agent.clone()),
            (String::from("summary"), self.summary.clone()),
            (String::from("title"), self.summary.clone()),
            (String::from("class"), String::from(self.class.name())),
            (String::from("objects"), format!("{}", self.objects)),
            (String::from("decision"), self.decision.clone()),
            (String::from("time"), format!("{}", self.time)),
            (String::from("seq"), format!("{seq:08}")),
        ];
        if let Some(by) = &self.undone_by {
            p.push((String::from("undone_by"), by.clone()));
        }
        p
    }

    pub fn from_props(props: &[(String, String)]) -> Entry {
        let get = |k: &str| props.iter().find(|(pk, _)| pk == k).map(|(_, v)| v.clone()).unwrap_or_default();
        Entry {
            cause: get("cause"),
            intent: get("intent"),
            agent: get("agent"),
            summary: get("summary"),
            class: Class::parse(&get("class")),
            objects: get("objects").parse().unwrap_or(0),
            decision: get("decision"),
            time: get("time").parse().unwrap_or(0),
            undone_by: props.iter().find(|(k, _)| k == "undone_by").map(|(_, v)| v.clone()),
        }
    }
}

#[derive(Default, Debug)]
pub struct Journal {
    pub entries: Vec<Entry>,
}

impl Journal {
    pub fn push(&mut self, e: Entry) {
        self.entries.push(e);
    }
    /// The most recent effect that can still be undone.
    pub fn last_undoable(&self) -> Option<&Entry> {
        self.entries.iter().rev().find(|e| e.undone_by.is_none() && e.class == Class::Local)
    }
    pub fn find(&self, cause: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.cause == cause)
    }
    pub fn mark_undone(&mut self, cause: &str, by: &str) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.cause == cause) {
            e.undone_by = Some(by.into());
        }
    }
}
