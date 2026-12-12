//! Running Weft skills (DESIGN.md §5.9) in the shell. A skill sees the
//! Vault only through the capabilities its parameters name; whatever it
//! asks to change becomes one changeset, mediated by the broker like any
//! other: one undo reverses all of it, and the Seal shows it first when
//! the delegation doesn't cover it.

use crate::change::{Changeset, Op};
use crate::view::{Body, View};
use crate::{Outcome, Row, Shell, Store, is_external, query};
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// What one run may cost: about a second of interpreted work.
pub const LIMITS: weft::Limits = weft::Limits { fuel: 20_000_000, alloc: 64 << 20 };

/// Runs a checked skill against a host. In Atrium the broker installs one
/// that runs each skill as native code in a process of its own; without
/// one (host tests, the simulator) skills run on the interpreter here.
pub type Runner = fn(&weft::Skill, &str, &mut dyn weft::Host, weft::Limits) -> Result<weft::Outcome, weft::Error>;

static RUNNER: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

pub fn set_runner(r: Runner) {
    RUNNER.store(r as usize, core::sync::atomic::Ordering::SeqCst);
}

fn runner() -> Runner {
    match RUNNER.load(core::sync::atomic::Ordering::SeqCst) {
        0 => |s, _, h, l| weft::run(s, h, l),
        // SAFETY: only set_runner stores here, from a Runner.
        p => unsafe { core::mem::transmute::<usize, Runner>(p) },
    }
}

/// The Vault as one skill sees it.
struct VaultHost<'a> {
    store: &'a mut dyn Store,
    reads: Vec<String>,
    today: String,
    /// The fields of an app's form, when the skill is an app's action.
    args: Vec<(String, String)>,
    /// Objects the skill was handed: only their content can be read.
    seen: BTreeSet<u64>,
    external: bool,
    rows: Vec<Row>,
}

impl weft::Host for VaultHost<'_> {
    fn find(&mut self, ty: &str, program: &str) -> Result<Vec<weft::Obj>, String> {
        if !self.reads.iter().any(|t| t == ty) {
            return Err(format!("this skill may not read {ty} objects"));
        }
        let mut q = if program.trim().is_empty() {
            query::Query { ty: Some(ty.into()), conds: Vec::new(), sort: None, limit: None }
        } else {
            let p = query::parse(program).map_err(|e| format!("{e}"))?;
            if p.write.is_some() || !p.stages.is_empty() {
                return Err(String::from("a query here only selects: leave out views (| ...) and changes"));
            }
            p.query
        };
        match &q.ty {
            None => q.ty = Some(ty.into()),
            Some(t) if t != ty => return Err(format!("this reads {ty} objects, but the query selects {t}")),
            _ => {}
        }
        let rows = self.store.rows(Some(ty))?;
        let hits = query::select(&q, &rows);
        let mut out = Vec::new();
        for r in hits {
            self.seen.insert(r.id);
            self.external |= is_external(r);
            out.push(weft::Obj { id: r.id, version: r.version, ty: r.ty.clone(), props: r.props.clone() });
        }
        for r in rows {
            if self.seen.contains(&r.id) && !self.rows.iter().any(|x| x.id == r.id) {
                self.rows.push(r);
            }
        }
        Ok(out)
    }
    fn content(&mut self, id: u64) -> Result<String, String> {
        if !self.seen.contains(&id) {
            return Err(String::from("not an object this skill was given"));
        }
        self.store.content(id).map(|c| String::from_utf8_lossy(&c).into_owned())
    }
    fn today(&self) -> String {
        self.today.clone()
    }
    fn arg(&self, name: &str) -> Option<String> {
        self.args.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }
}

/// One error, as the model sees it: where, what, and how to fix it.
pub fn explain(src: &str, e: &weft::Error) -> String {
    let line = src.lines().nth(e.pos.line.saturating_sub(1) as usize).unwrap_or("").trim_end();
    let mut s = format!("{e}");
    if !line.is_empty() {
        s += &format!("\n  {} | {line}", e.pos.line);
    }
    s
}

/// Merges a skill's writes into one changeset: sets on one object become
/// one operation; anything else touching an object twice is refused.
pub fn changeset(name: &str, src: &str, writes: Vec<weft::Write>) -> Result<Changeset, String> {
    let mut ops: Vec<Op> = Vec::new();
    let (mut sets, mut creates, mut deletes, mut appends) = (0usize, 0usize, 0usize, 0usize);
    let mut keys: Vec<String> = Vec::new();
    let mut ctypes: Vec<String> = Vec::new();
    let target = |op: &Op| match op {
        Op::Set { id, .. } | Op::Delete { id, .. } | Op::Append { id, .. } | Op::Write { id, .. } | Op::Export { id } => Some(*id),
        Op::Create { .. } => None,
    };
    for w in writes {
        match w {
            weft::Write::Set { id, version, key, value, .. } => {
                if !keys.contains(&key) {
                    keys.push(key.clone());
                }
                match ops.iter_mut().find(|o| target(o) == Some(id)) {
                    Some(Op::Set { props, .. }) => match props.iter_mut().find(|(k, _)| *k == key) {
                        Some((_, v)) => *v = value,
                        None => props.push((key, value)),
                    },
                    Some(_) => return Err(format!("the skill changes object #{id} in two different ways")),
                    None => {
                        sets += 1;
                        ops.push(Op::Set { id, version, props: alloc::vec![(key, value)] });
                    }
                }
            }
            weft::Write::Create { ty, props, content } => {
                creates += 1;
                if !ctypes.contains(&ty) {
                    ctypes.push(ty.clone());
                }
                ops.push(Op::Create { ty, props, content });
            }
            weft::Write::Delete { id, version, .. } | weft::Write::Append { id, version, .. } if ops.iter().any(|o| target(o) == Some(id)) => {
                let _ = version;
                return Err(format!("the skill changes object #{id} in two different ways"));
            }
            weft::Write::Delete { id, version, .. } => {
                deletes += 1;
                ops.push(Op::Delete { id, version });
            }
            weft::Write::Append { id, version, text, .. } => {
                appends += 1;
                ops.push(Op::Append { id, version, text });
            }
        }
    }
    let mut parts = Vec::new();
    if creates > 0 {
        parts.push(format!("create {creates} {}", if ctypes.len() == 1 { crate::plural(&ctypes[0], creates) } else { String::from("objects") }));
    }
    if sets > 0 {
        parts.push(format!("set {} on {sets} object{}", keys.join(", "), if sets == 1 { "" } else { "s" }));
    }
    if appends > 0 {
        parts.push(format!("add lines to {appends}"));
    }
    if deletes > 0 {
        parts.push(format!("delete {deletes}"));
    }
    Ok(Changeset { program: src.into(), summary: format!("skill {name}: {}", parts.join(", ")), ops })
}

impl Shell {
    /// Compiles and runs a Weft skill for `agent`. A skill that changes
    /// nothing puts its result on the canvas; one that does is mediated
    /// and applied (or held for the Seal) as one change.
    pub fn run_skill(&mut self, store: &mut dyn Store, src: &str, agent: &str, today: &str, time: u64) -> Outcome {
        self.run_skill_with(store, src, agent, today, &[], time)
    }

    /// Runs a skill with the fields of an app's form (read with `arg`).
    pub fn run_skill_with(&mut self, store: &mut dyn Store, src: &str, agent: &str, today: &str, args: &[(String, String)], time: u64) -> Outcome {
        let skill = match weft::compile(src) {
            Ok(s) => s,
            Err(e) => return Outcome::Error(format!("the skill does not compile: {}", explain(src, &e))),
        };
        let reads: Vec<String> = skill.reads().into_iter().map(String::from).collect();
        let mut host = VaultHost { store, reads, today: today.into(), args: args.to_vec(), seen: BTreeSet::new(), external: false, rows: Vec::new() };
        let result = runner()(&skill, src, &mut host, LIMITS);
        let (external, rows) = (host.external, core::mem::take(&mut host.rows));
        if external && agent != "person" {
            self.tainted = true;
        }
        let out = match result {
            Ok(o) => o,
            Err(e) => return Outcome::Error(format!("the skill stopped: {}", explain(src, &e))),
        };
        let shown = out.value.show();
        if out.writes.is_empty() {
            let v = View {
                title: String::from(skill.name()),
                program: src.into(),
                ids: out.read,
                body: Body::Number { label: String::from(skill.name()), value: if shown.is_empty() { String::from("done") } else { shown } },
                missing: 0,
                texts: Vec::new(),
                lens: None,
                caret: None,
                actions: Vec::new(),
            };
            self.show(v.clone());
            return Outcome::Shown(v);
        }
        let mut cs = match changeset(skill.name(), src, out.writes) {
            Ok(cs) => cs,
            Err(e) => return Outcome::Error(e),
        };
        if !shown.is_empty() {
            cs.summary += &format!(" (result: {shown})");
        }
        self.decide(store, cs, &rows, agent, false, time)
    }
}
