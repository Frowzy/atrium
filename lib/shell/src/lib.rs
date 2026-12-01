//! The shell core: everything between "the person (or Claude) asked for
//! something" and "the Vault changed / the canvas shows it", with no I/O.
//!
//! The conductor (inside Atrium) and the host simulator (`cargo xtask sim`)
//! both run this same code, so an idea can be tried on Linux in seconds and
//! behave the same way in QEMU. Only the [`Store`] differs: the conductor
//! talks to vaultd over IPC, the simulator owns a `vault::Vault` in memory.
#![no_std]

extern crate alloc;

pub mod broker;
pub mod change;
pub mod query;
pub mod reflex;
pub mod tools;
pub mod vaultstore;
pub mod view;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use broker::{Class, Decision, Delegation, Entry, Journal};
use change::{Changeset, Op};
use view::View;

pub type Props = Vec<(String, String)>;

/// The latest version of one object, as queries see it.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub id: u64,
    pub version: u32,
    pub ty: String,
    pub props: Props,
    /// The start of its text content.
    pub snippet: String,
}

impl Row {
    pub fn prop(&self, key: &str) -> Option<&str> {
        self.props.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// A property, or one of the virtual keys (`id`, `type`, `when`, `title`, `text`).
    pub fn get(&self, key: &str) -> Option<String> {
        match key {
            "id" => Some(self.id.to_string()),
            "type" => Some(self.ty.clone()),
            "when" => ["date", "taken", "month", "modified"].iter().find_map(|k| self.prop(k)).map(|v| v.chars().take(10).collect()),
            "title" => self.prop("title").or(self.prop("filename")).map(String::from),
            "text" => Some(format!("{} {}", self.prop("title").unwrap_or(""), self.snippet)),
            _ => self.prop(key).map(String::from),
        }
    }
}

/// One object write, ready for the Vault.
#[derive(Clone, Debug, PartialEq)]
pub struct Put {
    pub id: Option<u64>,
    pub ty: String,
    pub props: Props,
    pub content: Vec<u8>,
    pub deleted: bool,
}

/// What an operation turns an object into. `current` is (type, props,
/// content) of the object as it is now; None for creates.
pub fn materialize(op: &Op, current: Option<(&str, &Props, &[u8])>) -> Put {
    match (op, current) {
        (Op::Create { ty, props, content }, _) => {
            let mut props = props.clone();
            if !props.iter().any(|(k, _)| k == "title") {
                let t = props.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>().join(" ");
                props.push((String::from("title"), t));
            }
            Put { id: None, ty: ty.clone(), props, content: content.as_bytes().to_vec(), deleted: false }
        }
        (Op::Set { id, props: set, .. }, Some((ty, props, content))) => {
            let mut props = props.clone();
            for (k, v) in set {
                match props.iter_mut().find(|(pk, _)| pk == k) {
                    Some((_, pv)) => *pv = v.clone(),
                    None => props.push((k.clone(), v.clone())),
                }
            }
            Put { id: Some(*id), ty: ty.into(), props, content: content.to_vec(), deleted: false }
        }
        (Op::Delete { id, .. }, Some((ty, props, content))) => {
            Put { id: Some(*id), ty: ty.into(), props: props.clone(), content: content.to_vec(), deleted: true }
        }
        (Op::Append { id, text, .. }, Some((ty, props, content))) => {
            let mut c = content.to_vec();
            if !c.is_empty() && !c.ends_with(b"\n") {
                c.push(b'\n');
            }
            c.extend_from_slice(text.as_bytes());
            c.push(b'\n');
            Put { id: Some(*id), ty: ty.into(), props: props.clone(), content: c, deleted: false }
        }
        (_, None) => Put { id: None, ty: String::new(), props: Props::new(), content: Vec::new(), deleted: false },
    }
}

/// Where objects live. Implementations must apply a changeset atomically
/// under one cause, and refuse it if any object moved past its expected
/// version (someone else changed it since it was read).
pub trait Store {
    fn rows(&mut self, ty: Option<&str>) -> Result<Vec<Row>, String>;
    fn content(&mut self, id: u64) -> Result<Vec<u8>, String>;
    fn apply(&mut self, cs: &Changeset, actor: &str, cause: &str, time: u64) -> Result<usize, String>;
    /// Reverts everything `cause` did; returns (reverted, conflicts).
    fn revert(&mut self, cause: &str, actor: &str, new_cause: &str, time: u64) -> Result<(u32, u32), String>;
}

pub fn plural(ty: &str, n: usize) -> String {
    match (ty, n) {
        (t, 1) => t.into(),
        ("photo", _) => "photos".into(),
        (t, _) if t.ends_with('s') || t.ends_with('x') => format!("{t}es"),
        (t, _) => format!("{t}s"),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Shown(View),
    Applied { cause: String, summary: String, objects: usize },
    NeedsApproval { summary: String, reason: String },
    Denied(String),
    Undone { cause: String, summary: String, reverted: u32, conflicts: u32 },
    Error(String),
}

impl Outcome {
    /// The tool result Claude sees.
    pub fn for_model(&self) -> String {
        match self {
            Outcome::Shown(v) => v.summary(),
            Outcome::Applied { cause, summary, objects } => {
                format!("Applied: {summary} ({objects} object{}), as change {cause}. The person can undo it in one step.", if *objects == 1 { "" } else { "s" })
            }
            Outcome::NeedsApproval { summary, reason } => {
                format!("Waiting for the person's approval in the Seal: {summary} ({reason}). Do not repeat the request.")
            }
            Outcome::Denied(why) => format!("Refused by policy: {why}."),
            Outcome::Undone { summary, reverted, conflicts, .. } => {
                format!("Undid “{summary}”: {reverted} object(s) restored, {conflicts} left alone because they changed later.")
            }
            Outcome::Error(e) => format!("Error: {e}"),
        }
    }
    pub fn is_error(&self) -> bool {
        matches!(self, Outcome::Error(_) | Outcome::Denied(_))
    }
}

struct Pending {
    cs: Changeset,
    agent: String,
    reason: String,
}

/// One workstream's shell state: the canvas, the journal and Reflex.
pub struct Shell {
    pub workstream: String,
    pub journal: Journal,
    pub reflex: reflex::Reflex,
    pub delegation: Delegation,
    /// The canvas, newest first: the current state of the work.
    pub canvas: Vec<View>,
    pending: Option<Pending>,
    seq: u32,
}

impl Shell {
    pub fn new(workstream: &str) -> Self {
        Shell {
            workstream: workstream.into(),
            journal: Journal::default(),
            reflex: reflex::Reflex::default(),
            delegation: Delegation::workstream(workstream),
            canvas: Vec::new(),
            pending: None,
            seq: 0,
        }
    }

    fn next_cause(&mut self, kind: &str) -> String {
        self.seq += 1;
        format!("{}/{kind}{}", self.workstream, self.seq)
    }

    pub fn pending(&self) -> Option<(&str, &str)> {
        self.pending.as_ref().map(|p| (p.cs.summary.as_str(), p.reason.as_str()))
    }

    /// Records an effect made elsewhere (e.g. an import) so it can be undone.
    pub fn record(&mut self, cause: &str, agent: &str, summary: &str, objects: usize, time: u64) {
        self.journal.push(Entry {
            cause: cause.into(),
            intent: self.delegation.intent.clone(),
            agent: agent.into(),
            summary: summary.into(),
            class: Class::Local,
            objects,
            decision: String::from("by the person"),
            time,
            undone_by: None,
        });
    }

    /// Runs one program for `agent`. Reads go to the canvas; writes are
    /// planned, mediated and applied (or held for the Seal).
    pub fn run(&mut self, store: &mut dyn Store, src: &str, agent: &str, title: Option<&str>, tainted: bool, time: u64) -> Outcome {
        let program = match query::parse(src) {
            Ok(p) => p,
            Err(e) => return Outcome::Error(format!("the program does not parse, {e}")),
        };
        let rows = match store.rows(program.query.ty.as_deref()) {
            Ok(r) => r,
            Err(e) => return Outcome::Error(e),
        };
        let selected = query::select(&program.query, &rows);
        if program.write.is_none() {
            let mut content = |id: u64| store.content(id).map(|c| String::from_utf8_lossy(&c).into_owned()).unwrap_or_default();
            let v = view::build(&program, src, &selected, title, &mut content);
            self.canvas.retain(|old| old.program != v.program);
            self.canvas.insert(0, v.clone());
            return Outcome::Shown(v);
        }
        let cs = change::plan(&program, src, &selected).unwrap();
        let types: Vec<&str> = cs.types(&rows);
        let decision = if agent == "person" { Decision::Auto } else { broker::mediate(&cs, &types, &self.delegation, tainted, time) };
        match decision {
            Decision::Deny(why) => Outcome::Denied(why),
            Decision::Ask(reason) => {
                let summary = cs.summary.clone();
                self.pending = Some(Pending { cs, agent: agent.into(), reason: reason.clone() });
                Outcome::NeedsApproval { summary, reason }
            }
            Decision::Auto => self.apply(store, cs, agent, "automatic (within the delegation)", time),
        }
    }

    fn apply(&mut self, store: &mut dyn Store, cs: Changeset, agent: &str, decision: &str, time: u64) -> Outcome {
        let cause = self.next_cause("c");
        match store.apply(&cs, agent, &cause, time) {
            Ok(n) => {
                self.journal.push(Entry {
                    cause: cause.clone(),
                    intent: self.delegation.intent.clone(),
                    agent: agent.into(),
                    summary: cs.summary.clone(),
                    class: Class::Local,
                    objects: n,
                    decision: decision.into(),
                    time,
                    undone_by: None,
                });
                self.refresh(store);
                Outcome::Applied { cause, summary: cs.summary, objects: n }
            }
            Err(e) => Outcome::Error(e),
        }
    }

    /// The person approved the pending change in the Seal.
    pub fn approve(&mut self, store: &mut dyn Store, time: u64) -> Outcome {
        match self.pending.take() {
            Some(p) => self.apply(store, p.cs, &p.agent, "approved in the Seal", time),
            None => Outcome::Error(String::from("nothing is waiting for approval")),
        }
    }

    pub fn reject(&mut self) -> Option<String> {
        self.pending.take().map(|p| p.cs.summary)
    }

    /// Undoes `cause`, or the most recent undoable effect.
    pub fn undo(&mut self, store: &mut dyn Store, cause: Option<&str>, time: u64) -> Outcome {
        let target = match cause {
            Some(c) => self.journal.find(c),
            None => self.journal.last_undoable(),
        };
        let Some(target) = target.cloned() else { return Outcome::Error(String::from("there is nothing to undo")) };
        let new_cause = self.next_cause("undo");
        match store.revert(&target.cause, "person", &new_cause, time) {
            Ok((reverted, conflicts)) => {
                self.journal.mark_undone(&target.cause, &new_cause);
                let summary = format!("undo: {}", target.summary);
                self.journal.push(Entry {
                    cause: new_cause.clone(),
                    intent: target.intent.clone(),
                    agent: String::from("person"),
                    summary: summary.clone(),
                    class: Class::Local,
                    objects: reverted as usize,
                    decision: String::from("by the person"),
                    time,
                    undone_by: None,
                });
                self.refresh(store);
                Outcome::Undone { cause: target.cause, summary: target.summary, reverted, conflicts }
            }
            Err(e) => Outcome::Error(e),
        }
    }

    /// Re-runs every view on the canvas: views are bound to their programs.
    pub fn refresh(&mut self, store: &mut dyn Store) {
        let programs: Vec<(String, String)> = self.canvas.iter().map(|v| (v.program.clone(), v.title.clone())).collect();
        let mut fresh = Vec::new();
        for (src, title) in programs {
            let Ok(p) = query::parse(&src) else { continue };
            let Ok(rows) = store.rows(p.query.ty.as_deref()) else { continue };
            let selected = query::select(&p.query, &rows);
            let mut content = |id: u64| store.content(id).map(|c| String::from_utf8_lossy(&c).into_owned()).unwrap_or_default();
            let keep_title = if title.chars().next().is_some_and(|c| c.is_ascii_digit()) { None } else { Some(title.as_str()) };
            fresh.push(view::build(&p, &src, &selected, keep_title, &mut content));
        }
        self.canvas = fresh;
    }
}

/// Types the shell keeps for itself (the conversation); `*` skips them.
pub const SYSTEM_TYPES: [&str; 1] = ["message"];

/// One line describing an outcome, identical wherever the shell runs: the
/// QEMU harness compares the conductor's lines with the simulator's.
pub fn result_line(out: &Outcome, rows: &[Row]) -> String {
    let digest = |ids: &[u64]| {
        let mut paths: Vec<&str> = ids.iter().filter_map(|id| rows.iter().find(|r| r.id == *id)).map(|r| r.prop("path").unwrap_or("?")).collect();
        paths.sort_unstable();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in paths.join("\n").bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        format!("{h:016x}")
    };
    match out {
        Outcome::Shown(v) => {
            let value = match &v.body {
                view::Body::Table { footer: Some((_, t)), .. } => t.clone(),
                view::Body::Number { value, .. } => value.clone(),
                _ => String::from("-"),
            };
            format!("view n={} value={value} digest={}", v.ids.len(), digest(&v.ids))
        }
        Outcome::Applied { objects, .. } => format!("applied n={objects}"),
        Outcome::NeedsApproval { .. } => String::from("approval"),
        Outcome::Undone { reverted, conflicts, .. } => format!("undone n={reverted} conflicts={conflicts}"),
        Outcome::Denied(_) => String::from("denied"),
        Outcome::Error(_) => String::from("error"),
    }
}

#[cfg(test)]
mod tests;
