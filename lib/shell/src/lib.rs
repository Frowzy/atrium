//! The shell core: everything between "the person (or Claude) asked for
//! something" and "the Vault changed / the canvas shows it", with no I/O.
//!
//! The conductor (inside Atrium) and the host simulator (`cargo xtask sim`)
//! both run this same code, so an idea can be tried on Linux in seconds and
//! behave the same way in QEMU. Only the [`Store`] differs: the conductor
//! talks to vaultd over IPC, the simulator owns a `vault::Vault` in memory.
#![no_std]

extern crate alloc;

pub mod app;
pub mod broker;
pub mod change;
pub mod desk;
pub mod diff;
pub mod editor;
pub mod query;
pub mod reflex;
pub mod skill;
pub mod task;
pub mod tools;
pub mod vaultstore;
pub mod view;
pub mod wire;

/// Weft, for whoever runs skills (the broker, the simulator).
pub use weft;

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
        (Op::Write { id, content, .. }, Some((ty, props, _))) => {
            Put { id: Some(*id), ty: ty.into(), props: props.clone(), content: content.as_bytes().to_vec(), deleted: false }
        }
        // Exports never change the Vault (vaultstore refuses them).
        (Op::Export { id }, Some((ty, props, content))) => {
            Put { id: Some(*id), ty: ty.into(), props: props.clone(), content: content.to_vec(), deleted: false }
        }
        (_, None) => Put { id: None, ty: String::new(), props: Props::new(), content: Vec::new(), deleted: false },
    }
}

/// Where objects live. Implementations must apply a changeset atomically,
/// *together with its journal record*, and refuse it if any object moved
/// past its expected version (someone else changed it since it was read).
/// `vaultstore` implements this over `vault::Vault`; vaultd runs that same
/// code, and the broker reaches it over IPC.
pub trait Store {
    fn rows(&mut self, ty: Option<&str>) -> Result<Vec<Row>, String>;
    fn content(&mut self, id: u64) -> Result<Vec<u8>, String>;
    /// Applies `cs` under `effect.cause` (actor `effect.agent`) and records `effect`.
    fn apply(&mut self, cs: &Changeset, effect: &Entry) -> Result<usize, String>;
    /// Reverts `target.cause`, records `effect`, marks `target` undone by it.
    /// Returns (reverted, conflicts).
    fn revert(&mut self, target: &Entry, effect: &Entry) -> Result<(u32, u32), String>;
    /// Records an effect made elsewhere (an import).
    fn record(&mut self, effect: &Entry) -> Result<(), String>;
    /// The journal, oldest first.
    fn journal(&mut self) -> Result<Vec<Entry>, String>;
    /// What the change made under `cause` did to each object.
    fn diff(&mut self, cause: &str) -> Result<Vec<diff::Diff>, String>;
    /// Keeps a bookkeeping object (a learned phrasing): not a change to the
    /// person's things, so not journaled.
    fn keep(&mut self, ty: &str, props: &[(String, String)]) -> Result<(), String>;
}

/// True for objects whose content came from outside the person's own things
/// (the web, mail, connectors). The person's own media count as their own:
/// a choice, written down in docs/m1.md.
pub fn is_external(r: &Row) -> bool {
    r.prop("source").is_some_and(|s| !s.starts_with("media:"))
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
    NeedsApproval { summary: String, reason: String, objects: usize },
    Denied(String),
    Undone { cause: String, summary: String, reverted: u32, conflicts: u32 },
    /// Nothing changed (e.g. the editor closed without edits).
    Unchanged(String),
    /// Now working in another workstream.
    Switched { name: String, created: bool },
    /// Approved and handed to whoever performs it (see [`Shell::outbox`]).
    Sending { summary: String, objects: usize },
    /// Done, off this machine, recorded in the journal as external.
    Sent { summary: String, objects: usize },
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
            Outcome::NeedsApproval { summary, reason, .. } => {
                format!("Waiting for the person's approval in the Seal: {summary} ({reason}). Do not repeat the request.")
            }
            Outcome::Denied(why) => format!("Refused by policy: {why}."),
            Outcome::Undone { summary, reverted, conflicts, .. } => {
                format!("Undid “{summary}”: {reverted} object(s) restored, {conflicts} left alone because they changed later.")
            }
            Outcome::Unchanged(why) => String::from(why.as_str()),
            Outcome::Switched { name, created } => format!("{} workstream “{name}”.", if *created { "Started" } else { "Switched to" }),
            Outcome::Sending { summary, .. } => format!("Approved: {summary}. Copying now."),
            Outcome::Sent { summary, objects } => format!("Done: {summary} ({objects} copied). This left the machine and can't be undone."),
            Outcome::Error(e) => format!("Error: {e}"),
        }
    }
    pub fn is_error(&self) -> bool {
        matches!(self, Outcome::Error(_) | Outcome::Denied(_))
    }
}

/// An approved external effect, waiting for the broker to perform it.
#[derive(Clone, Debug)]
pub struct Outbound {
    pub cause: String,
    pub summary: String,
    pub ids: Vec<u64>,
    pub agent: String,
    pub time: u64,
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
    pub delegation: Delegation,
    /// The canvas, newest first: the current state of the work.
    pub canvas: Vec<View>,
    /// External content reached the model this turn (see [`is_external`]):
    /// changes proposed now need the person's approval.
    pub tainted: bool,
    /// The text object being edited on the canvas, if any.
    pub editing: Option<editor::Editor>,
    /// Scrubbing the timeline: the selected journal entry.
    pub scrub: Option<usize>,
    /// Approved external effects waiting to be performed by the broker
    /// (which then reports back with [`Shell::sent`]).
    pub outbox: Vec<Outbound>,
    /// Today's date ("YYYY-MM-DD"), as skills see it; set by whoever owns the clock.
    pub today: String,
    /// While a task runs: how many things one run may change.
    budget: Option<usize>,
    pending: Option<Pending>,
    seq: u32,
}

impl Shell {
    pub fn new(workstream: &str) -> Self {
        Shell {
            workstream: workstream.into(),
            journal: Journal::default(),
            delegation: Delegation::workstream(workstream),
            canvas: Vec::new(),
            tainted: false,
            editing: None,
            scrub: None,
            outbox: Vec::new(),
            today: String::new(),
            budget: None,
            pending: None,
            seq: 0,
        }
    }

    /// Picks up this workstream's journal and policy from the Vault.
    pub fn load(&mut self, store: &mut dyn Store) -> Result<usize, String> {
        let ws = self.workstream.clone();
        self.journal.entries = store.journal()?.into_iter().filter(|e| e.intent == ws).collect();
        self.load_policy(store);
        let prefix = format!("{}/", self.workstream);
        for e in &self.journal.entries {
            if let Some(rest) = e.cause.strip_prefix(&prefix) {
                let n: u32 = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic()).parse().unwrap_or(0);
                self.seq = self.seq.max(n);
            }
        }
        Ok(self.journal.entries.len())
    }

    /// The workstream's policy (its object's may_delete, max_objects, types,
    /// keys), over the defaults. Only the person, with the chord, changes it.
    pub fn load_policy(&mut self, store: &mut dyn Store) {
        let mut d = Delegation::workstream(&self.workstream);
        if let Some(w) = store.rows(Some(WORKSTREAM_TYPE)).unwrap_or_default().into_iter().find(|r| r.get("title").as_deref() == Some(self.workstream.as_str())) {
            let list = |k: &str| w.prop(k).map(|v| v.split(',').map(|x| String::from(x.trim())).filter(|x| !x.is_empty()).collect()).unwrap_or_default();
            d.delete = w.prop("may_delete") == Some("yes");
            d.max_objects = w.prop("max_objects").and_then(|v| v.parse().ok()).unwrap_or(d.max_objects);
            d.types = list("types");
            d.keys = list("keys");
        }
        self.delegation = d;
    }

    /// A new request from the person: taint from the last turn ends here.
    pub fn begin_turn(&mut self) {
        self.tainted = false;
    }

    fn next_cause(&mut self, kind: &str) -> String {
        self.seq += 1;
        format!("{}/{kind}{}", self.workstream, self.seq)
    }

    fn entry(&self, cause: String, agent: &str, summary: String, objects: usize, decision: &str, time: u64) -> Entry {
        Entry {
            cause,
            intent: self.delegation.intent.clone(),
            agent: agent.into(),
            summary,
            class: Class::Local,
            objects,
            decision: decision.into(),
            time,
            undone_by: None,
        }
    }

    pub fn pending(&self) -> Option<(&str, &str)> {
        self.pending.as_ref().map(|p| (p.cs.summary.as_str(), p.reason.as_str()))
    }

    /// The pending change, object by object, as the Seal shows it before the
    /// person approves: (summary, reason, what happens to each object).
    pub fn proposal(&self, store: &mut dyn Store) -> Option<(String, String, Vec<diff::Diff>)> {
        let p = self.pending.as_ref()?;
        let mut rows = store.rows(None).unwrap_or_default();
        rows.extend(store.rows(Some(LENS_TYPE)).unwrap_or_default());
        Some((p.cs.summary.clone(), p.reason.clone(), diff::preview(&p.cs, &rows)))
    }

    /// Starts scrubbing the timeline at the newest entry.
    pub fn scrub_start(&mut self) -> bool {
        self.scrub = self.journal.entries.len().checked_sub(1);
        self.scrub.is_some()
    }

    pub fn scrub_move(&mut self, delta: i32) {
        if let Some(i) = self.scrub {
            let n = self.journal.entries.len() as i32;
            self.scrub = Some((i as i32 + delta).clamp(0, n - 1) as usize);
        }
    }

    pub fn scrub_selected(&self) -> Option<&Entry> {
        self.scrub.and_then(|i| self.journal.entries.get(i))
    }

    pub fn scrub_end(&mut self) {
        self.scrub = None;
    }

    /// Enter on the selected entry: undo it, or redo it if it was undone
    /// (by undoing its undo). The cursor stays where it is.
    pub fn scrub_act(&mut self, store: &mut dyn Store, time: u64) -> Outcome {
        let Some(e) = self.scrub_selected().cloned() else { return Outcome::Error(String::from("nothing selected")) };
        let target = e.undone_by.clone().unwrap_or(e.cause.clone());
        let keep = self.scrub;
        let out = self.undo(store, Some(&target), time);
        self.scrub = keep;
        out
    }

    /// Records an effect made elsewhere (e.g. an import) so it can be undone.
    pub fn record(&mut self, store: &mut dyn Store, cause: &str, agent: &str, summary: &str, objects: usize, time: u64) -> Result<(), String> {
        let e = self.entry(cause.into(), agent, summary.into(), objects, "by the person", time);
        store.record(&e)?;
        self.journal.push(e);
        Ok(())
    }

    /// Runs one program for `agent`. Reads go to the canvas; writes are
    /// planned, mediated and applied (or held for the Seal). Several change
    /// statements separated by `;` become one changeset.
    pub fn run(&mut self, store: &mut dyn Store, src: &str, agent: &str, title: Option<&str>, tainted: bool, time: u64) -> Outcome {
        let programs = match query::parse_many(src) {
            Ok(p) => p,
            Err(e) => return Outcome::Error(format!("the program does not parse, {e}")),
        };
        let rows = match store.rows(if programs.len() == 1 { programs[0].query.ty.as_deref() } else { None }) {
            Ok(r) => r,
            Err(e) => return Outcome::Error(e),
        };
        let program = &programs[0];
        if program.write.is_none() {
            let selected = query::select(&program.query, &rows);
            if agent != "person" && selected.iter().any(|r| is_external(r)) {
                self.tainted = true;
            }
            let mut content = |id: u64| store.content(id).map(|c| String::from_utf8_lossy(&c).into_owned()).unwrap_or_default();
            let v = view::build(program, src, &selected, title, &mut content);
            self.show(v.clone());
            return Outcome::Shown(v);
        }
        let mut parts = Vec::new();
        for p in &programs {
            parts.push(change::plan(p, src, &query::select(&p.query, &rows)).unwrap());
        }
        let cs = if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            match change::merge(parts, src) {
                Ok(cs) => cs,
                Err(e) => return Outcome::Error(e),
            }
        };
        self.decide(store, cs, &rows, agent, tainted, time)
    }

    /// Mediates a planned changeset: applies it, holds it for the Seal, or refuses it.
    fn decide(&mut self, store: &mut dyn Store, cs: Changeset, rows: &[Row], agent: &str, tainted: bool, time: u64) -> Outcome {
        let types: Vec<&str> = cs.types(rows);
        let tainted = tainted || self.tainted;
        let decision = if cs.exports() > 0 {
            // Anything leaving the machine always goes through the Seal.
            if cs.exports() != cs.objects() {
                return Outcome::Error(String::from("an export can't be combined with changes"));
            }
            Decision::Ask(format!("copies {} thing{} off this machine; this can't be undone", cs.exports(), if cs.exports() == 1 { "" } else { "s" }))
        } else if agent == "person" {
            Decision::Auto
        } else {
            match (broker::mediate(&cs, &types, &self.delegation, tainted, time), self.budget) {
                (Decision::Auto, Some(max)) if cs.objects() > max => Decision::Ask(format!("over the task's budget of {max} changes a run")),
                (d, _) => d,
            }
        };
        match decision {
            Decision::Deny(why) => Outcome::Denied(why),
            Decision::Ask(reason) => {
                let (summary, objects) = (cs.summary.clone(), cs.objects());
                self.pending = Some(Pending { cs, agent: agent.into(), reason: reason.clone() });
                Outcome::NeedsApproval { summary, reason, objects }
            }
            Decision::Auto => self.apply(store, cs, agent, "automatic (within the delegation)", time),
        }
    }

    /// Puts a view on the canvas: newest first, lenses stay, and only the
    /// last few temporary views are kept.
    fn show(&mut self, v: View) {
        self.canvas.retain(|old| old.program != v.program || old.lens.is_some() != v.lens.is_some());
        self.canvas.insert(0, v);
        let mut temporary = 0;
        self.canvas.retain(|old| {
            if old.lens.is_some() {
                return true;
            }
            temporary += 1;
            temporary <= EPHEMERAL_VIEWS
        });
    }

    /// This workstream's pinned lenses, as (id, title, program).
    /// Apps count as lenses here: a kept view with actions.
    fn lenses(&self, store: &mut dyn Store) -> Vec<(u64, String, String)> {
        let ws = self.workstream.as_str();
        let mut rows = store.rows(Some(LENS_TYPE)).unwrap_or_default();
        rows.extend(store.rows(Some(app::APP_TYPE)).unwrap_or_default());
        let mut out: Vec<(u64, String, String)> = rows
            .into_iter()
            .filter(|r| r.prop("pinned") != Some("no"))
            .filter(|r| r.prop("workstream").unwrap_or(DEFAULT_WORKSTREAM) == ws)
            .map(|r| (r.id, r.get("title").unwrap_or_default(), r.prop("program").unwrap_or("").into()))
            .collect();
        out.sort_by(|a, b| a.1.cmp(&b.1));
        out
    }

    fn lens_view(store: &mut dyn Store, id: u64, title: &str, program: &str) -> Option<View> {
        let p = query::parse(program).ok().filter(|p| p.write.is_none())?;
        let rows = store.rows(p.query.ty.as_deref()).ok()?;
        let selected = query::select(&p.query, &rows);
        let mut content = |id: u64| store.content(id).map(|c| String::from_utf8_lossy(&c).into_owned()).unwrap_or_default();
        let mut v = view::build(&p, program, &selected, Some(title), &mut content);
        v.lens = Some(id);
        if let Some(r) = store.rows(Some(app::APP_TYPE)).ok()?.into_iter().find(|r| r.id == id) {
            v.actions = app::parse_actions(r.prop("actions").unwrap_or("")).iter().map(app::Action::signature).collect();
        }
        Some(v)
    }

    /// Puts the pinned lenses back on the canvas (after a reboot).
    pub fn restore(&mut self, store: &mut dyn Store) -> usize {
        let mut n = 0;
        for (id, title, program) in self.lenses(store) {
            if let Some(v) = Self::lens_view(store, id, &title, &program) {
                self.canvas.push(v);
                n += 1;
            }
        }
        n
    }

    /// "Keep this": the newest temporary view becomes a lens.
    pub fn keep(&mut self, store: &mut dyn Store, name: Option<&str>, time: u64) -> Outcome {
        let Some(v) = self.canvas.iter().find(|v| v.lens.is_none()).cloned() else {
            return Outcome::Error(String::from("there is no view to keep: ask for one first"));
        };
        let title = String::from(name.unwrap_or(&v.title));
        let cs = Changeset {
            program: v.program.clone(),
            summary: format!("keep “{title}” as a lens"),
            ops: alloc::vec![Op::Create {
                ty: LENS_TYPE.into(),
                props: alloc::vec![
                    (String::from("title"), title.clone()),
                    (String::from("program"), v.program.clone()),
                    (String::from("pinned"), String::from("yes")),
                    (String::from("workstream"), self.workstream.clone()),
                ],
                content: String::new(),
            }],
        };
        let out = self.apply(store, cs, "person", "by the person", time);
        if matches!(out, Outcome::Applied { .. }) {
            self.canvas.retain(|c| c.program != v.program || c.lens.is_some());
            if let Some((id, t, p)) = self.lenses(store).into_iter().find(|(_, t, p)| *t == title && *p == v.program) {
                // The refresh after applying may have put it back already: once, first.
                self.canvas.retain(|c| c.lens != Some(id));
                if let Some(lv) = Self::lens_view(store, id, &t, &p) {
                    self.canvas.insert(0, lv);
                }
            }
        }
        out
    }

    fn find_lens(&self, store: &mut dyn Store, name: &str) -> Option<(u64, String, String)> {
        let want = name.trim().to_lowercase();
        let lenses = self.lenses(store);
        lenses.iter().find(|(_, t, _)| t.to_lowercase() == want).or_else(|| lenses.iter().find(|(_, t, _)| t.to_lowercase().contains(&want))).cloned()
    }

    /// "Open Summer receipts": a lens, by name, with no model call. None if
    /// no lens has that name (the request then goes to Claude).
    pub fn open_lens(&mut self, store: &mut dyn Store, name: &str) -> Option<Outcome> {
        let (id, title, program) = self.find_lens(store, name)?;
        let v = Self::lens_view(store, id, &title, &program)?;
        self.canvas.retain(|c| c.lens != Some(id));
        self.canvas.insert(0, v.clone());
        Some(Outcome::Shown(v))
    }

    /// "Unpin Summer receipts": the lens leaves the canvas (and stays in
    /// the Vault, unpinned, so it can come back; the change is undoable).
    pub fn unpin(&mut self, store: &mut dyn Store, name: &str, time: u64) -> Option<Outcome> {
        let (id, title, _) = self.find_lens(store, name)?;
        let mut rows = store.rows(Some(LENS_TYPE)).ok()?;
        rows.extend(store.rows(Some(app::APP_TYPE)).ok()?);
        let version = rows.into_iter().find(|r| r.id == id)?.version;
        let cs = Changeset {
            program: String::new(),
            summary: format!("unpin “{title}”"),
            ops: alloc::vec![Op::Set { id, version, props: alloc::vec![(String::from("pinned"), String::from("no"))] }],
        };
        Some(self.apply(store, cs, "person", "by the person", time))
    }

    /// Starts editing the newest opened text object on the canvas.
    pub fn begin_edit(&mut self, store: &mut dyn Store) -> Result<String, String> {
        let Some(v) = self.canvas.iter().find(|v| matches!(v.body, view::Body::Open { .. })) else {
            return Err(String::from("nothing is open to edit: open a note first"));
        };
        let id = *v.ids.first().ok_or_else(|| String::from("nothing is open"))?;
        let row = store.rows(None)?.into_iter().find(|r| r.id == id).ok_or_else(|| String::from("that object is gone"))?;
        let text = String::from_utf8_lossy(&store.content(id)?).into_owned();
        let title = row.get("title").unwrap_or_default();
        self.editing = Some(editor::Editor::new(id, row.version, &title, &text));
        self.sync_editor();
        Ok(title)
    }

    pub fn edit_key(&mut self, k: editor::Key) {
        if let Some(e) = self.editing.as_mut() {
            e.key(k);
            self.sync_editor();
        }
    }

    /// Shows the editor's text and caret in its view.
    fn sync_editor(&mut self) {
        let Some(e) = &self.editing else { return };
        for v in self.canvas.iter_mut() {
            if let view::Body::Open { text, .. } = &mut v.body {
                if v.ids.first() == Some(&e.id) {
                    *text = e.text();
                    v.caret = Some(e.caret());
                }
            }
        }
    }

    /// Stops editing; saves a new revision if anything changed.
    pub fn end_edit(&mut self, store: &mut dyn Store, time: u64) -> Outcome {
        let Some(e) = self.editing.take() else { return Outcome::Error(String::from("nothing is being edited")) };
        for v in self.canvas.iter_mut() {
            v.caret = None;
        }
        if !e.dirty {
            return Outcome::Unchanged(format!("“{}” is unchanged", e.title));
        }
        let cs = Changeset {
            program: String::new(),
            summary: format!("edit “{}”", e.title),
            ops: alloc::vec![Op::Write { id: e.id, version: e.version, content: e.text() }],
        };
        self.apply(store, cs, "person", "by the person", time)
    }

    /// Requests Reflex answers on the machine. None means "not local after
    /// all" (e.g. "open X" when no lens is called X): ask Claude instead.
    pub fn local(&mut self, store: &mut dyn Store, l: reflex::Local, agent: &str, time: u64) -> Option<Outcome> {
        use reflex::Local;
        Some(match l {
            Local::Undo => self.undo(store, None, time),
            // Only the person's own hands approve: the chord, never text
            // that came through the conductor.
            Local::Approve if agent == "person" => self.approve(store, time),
            Local::Approve => Outcome::Error(String::from("to approve, press Ctrl+Alt+Enter")),
            Local::Reject => match self.reject() {
                Some(what) => Outcome::Denied(format!("you declined: {what}")),
                None => Outcome::Error(String::from("nothing is waiting for approval")),
            },
            Local::Keep(name) => self.keep(store, name.as_deref(), time),
            Local::Open(name) => return self.open_lens(store, &name),
            Local::Unpin(name) => return self.unpin(store, &name, time),
            Local::Do(p) => self.run(store, &p, agent, None, false, time),
            Local::Program(p) => self.run(store, &p, "reflex", None, false, time),
            Local::Import | Local::History | Local::NewWorkstream(_) | Local::Switch(_) | Local::Clock(_) => return None,
        })
    }

    fn apply(&mut self, store: &mut dyn Store, cs: Changeset, agent: &str, decision: &str, time: u64) -> Outcome {
        let cause = self.next_cause("c");
        let effect = self.entry(cause.clone(), agent, cs.summary.clone(), cs.objects(), decision, time);
        match store.apply(&cs, &effect) {
            Ok(n) => {
                self.journal.push(effect);
                self.refresh(store);
                Outcome::Applied { cause, summary: cs.summary, objects: n }
            }
            Err(e) => Outcome::Error(e),
        }
    }

    /// The person approved the pending change in the Seal.
    pub fn approve(&mut self, store: &mut dyn Store, time: u64) -> Outcome {
        match self.pending.take() {
            Some(p) if p.cs.exports() > 0 => {
                let ids: Vec<u64> = p.cs.ops.iter().filter_map(|o| if let Op::Export { id } = o { Some(*id) } else { None }).collect();
                let out = Outcome::Sending { summary: p.cs.summary.clone(), objects: ids.len() };
                let cause = self.next_cause("x");
                self.outbox.push(Outbound { cause, summary: p.cs.summary, ids, agent: p.agent, time });
                out
            }
            Some(p) => self.apply(store, p.cs, &p.agent, "approved in the Seal", time),
            None => Outcome::Error(String::from("nothing is waiting for approval")),
        }
    }

    /// The broker performed an external effect from the outbox: record it
    /// in the journal as external (never undoable), or report the failure.
    pub fn sent(&mut self, store: &mut dyn Store, out: Outbound, result: Result<usize, String>) -> Outcome {
        match result {
            Ok(n) => {
                let mut e = self.entry(out.cause, &out.agent, out.summary.clone(), n, "approved in the Seal", out.time);
                e.class = Class::External;
                match store.record(&e) {
                    Ok(()) => {
                        self.journal.push(e);
                        Outcome::Sent { summary: out.summary, objects: n }
                    }
                    Err(err) => Outcome::Error(format!("copied, but the journal could not record it: {err}")),
                }
            }
            Err(e) => Outcome::Error(format!("the copy failed: {e}")),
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
        if target.class == Class::Read {
            return Outcome::Error(format!("“{}” changed nothing, so there is nothing to undo", target.summary));
        }
        if target.class != Class::Local {
            return Outcome::Error(format!("“{}” left this machine: it can't be undone", target.summary));
        }
        let new_cause = self.next_cause("undo");
        let mut effect = self.entry(new_cause.clone(), "person", format!("undo: {}", target.summary), target.objects, "by the person", time);
        effect.intent = target.intent.clone();
        match store.revert(&target, &effect) {
            Ok((reverted, conflicts)) => {
                self.journal.mark_undone(&target.cause, &new_cause);
                // Undoing an undo is a redo: the entry it had undone is live again.
                for e in self.journal.entries.iter_mut().filter(|e| e.undone_by.as_deref() == Some(target.cause.as_str())) {
                    e.undone_by = None;
                }
                effect.objects = reverted as usize;
                self.journal.push(effect);
                self.refresh(store);
                Outcome::Undone { cause: target.cause, summary: target.summary, reverted, conflicts }
            }
            Err(e) => Outcome::Error(e),
        }
    }

    /// Re-runs every view on the canvas: views are bound to their programs,
    /// and lenses re-read theirs (Claude or the person may have changed it,
    /// or unpinned the lens).
    pub fn refresh(&mut self, store: &mut dyn Store) {
        let old = core::mem::take(&mut self.canvas);
        let lenses = self.lenses(store);
        for v in old {
            if let Some(id) = v.lens {
                if let Some((_, title, program)) = lenses.iter().find(|(l, _, _)| *l == id) {
                    if let Some(nv) = Self::lens_view(store, id, title, program) {
                        self.canvas.push(nv);
                    }
                }
                continue;
            }
            let Ok(p) = query::parse(&v.program) else { continue };
            let Ok(rows) = store.rows(p.query.ty.as_deref()) else { continue };
            let selected = query::select(&p.query, &rows);
            let mut content = |id: u64| store.content(id).map(|c| String::from_utf8_lossy(&c).into_owned()).unwrap_or_default();
            let keep_title = if v.title.chars().next().is_some_and(|c| c.is_ascii_digit()) { None } else { Some(v.title.as_str()) };
            self.canvas.push(view::build(&p, &v.program, &selected, keep_title, &mut content));
        }
        self.load_policy(store);
        // A lens pinned since (or by undoing an unpin) comes back.
        for (id, title, program) in lenses {
            if !self.canvas.iter().any(|v| v.lens == Some(id)) {
                if let Some(v) = Self::lens_view(store, id, &title, &program) {
                    self.canvas.push(v);
                }
            }
        }
        self.sync_editor();
    }
}

/// Types the shell keeps for itself (the conversation); `*` skips them.
pub const SYSTEM_TYPES: [&str; 7] = ["message", broker::JOURNAL_TYPE, LENS_TYPE, app::APP_TYPE, task::TASK_TYPE, WORKSTREAM_TYPE, PHRASE_TYPE];

/// Workstreams: a goal with its own canvas, conversation, journal and policy.
pub const WORKSTREAM_TYPE: &str = "workstream";
/// The workstream everything belonged to before there were several.
pub const DEFAULT_WORKSTREAM: &str = "Spark";
/// Phrasings Reflex learned (phrase, program).
pub const PHRASE_TYPE: &str = "phrase";

/// Kept views: a lens is a program (query + layout) with a name, stored as
/// an object. It renders with no model call, owns no data, and Claude can
/// change it like anything else (`update lens where title = … set program=…`).
pub const LENS_TYPE: &str = "lens";

/// How many temporary views the canvas keeps besides the lenses.
pub const EPHEMERAL_VIEWS: usize = 2;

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
        Outcome::NeedsApproval { objects, .. } => format!("approval n={objects}"),
        Outcome::Undone { reverted, conflicts, .. } => format!("undone n={reverted} conflicts={conflicts}"),
        Outcome::Denied(_) => String::from("denied"),
        Outcome::Unchanged(_) => String::from("unchanged"),
        Outcome::Switched { name, created } => format!("workstream {name}{}", if *created { " (new)" } else { "" }),
        Outcome::Sending { objects, .. } => format!("sending n={objects}"),
        Outcome::Sent { objects, .. } => format!("sent n={objects}"),
        Outcome::Error(_) => String::from("error"),
    }
}

#[cfg(test)]
mod tests;
