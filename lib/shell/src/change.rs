//! Changesets: the only way anyone but the person changes the Vault. A write
//! program is *planned* into an explicit changeset first (which objects,
//! which values, at which versions), then mediated by the broker, then
//! applied atomically as one cause — so one undo reverses all of it.

use crate::Row;
use crate::query::{Program, Write};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// Set properties on an object, expecting it to still be at `version`.
    Set { id: u64, version: u32, props: Vec<(String, String)> },
    Delete { id: u64, version: u32 },
    Create { ty: String, props: Vec<(String, String)>, content: String },
    /// Append a paragraph to an object's text content.
    Append { id: u64, version: u32, text: String },
    /// Replace an object's text content (a save from the editor).
    Write { id: u64, version: u32, content: String },
    /// Copy the object off this machine. Not a change to the Vault: an
    /// external effect, which can't be undone.
    Export { id: u64 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Changeset {
    pub program: String,
    pub summary: String,
    pub ops: Vec<Op>,
}

impl Changeset {
    pub fn objects(&self) -> usize {
        self.ops.len()
    }
    pub fn deletes(&self) -> usize {
        self.ops.iter().filter(|o| matches!(o, Op::Delete { .. })).count()
    }
    /// How many objects this copies off the machine.
    pub fn exports(&self) -> usize {
        self.ops.iter().filter(|o| matches!(o, Op::Export { .. })).count()
    }
    pub fn creates(&self) -> usize {
        self.ops.iter().filter(|o| matches!(o, Op::Create { .. })).count()
    }
    pub fn keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = Vec::new();
        for o in &self.ops {
            if let Op::Set { props, .. } | Op::Create { props, .. } = o {
                for (k, _) in props {
                    if !keys.contains(&k.as_str()) {
                        keys.push(k);
                    }
                }
            }
        }
        keys
    }
    pub fn types<'a>(&'a self, rows: &'a [Row]) -> Vec<&'a str> {
        let mut out: Vec<&str> = Vec::new();
        for o in &self.ops {
            let t = match o {
                Op::Create { ty, .. } => Some(ty.as_str()),
                Op::Set { id, .. } | Op::Delete { id, .. } | Op::Append { id, .. } | Op::Write { id, .. } | Op::Export { id } => {
                    rows.iter().find(|r| r.id == *id).map(|r| r.ty.as_str())
                }
            };
            if let Some(t) = t {
                if !out.contains(&t) {
                    out.push(t);
                }
            }
        }
        out
    }
}

/// Plans a write program over the rows it selected.
pub fn plan(p: &Program, src: &str, selected: &[&Row]) -> Option<Changeset> {
    let write = p.write.as_ref()?;
    let ty = p.query.ty.as_deref().unwrap_or("thing");
    let n = selected.len();
    let (ops, summary): (Vec<Op>, String) = match write {
        Write::Update(props) => {
            let sets: Vec<String> = props.iter().map(|(k, v)| format!("{k}={v}")).collect();
            (
                selected.iter().map(|r| Op::Set { id: r.id, version: r.version, props: props.clone() }).collect(),
                format!("set {} on {n} {}", sets.join(", "), crate::plural(ty, n)),
            )
        }
        Write::Delete => (
            selected.iter().map(|r| Op::Delete { id: r.id, version: r.version }).collect(),
            format!("delete {n} {}", crate::plural(ty, n)),
        ),
        Write::Create(ty, props, content) => {
            let sets: Vec<String> = props.iter().map(|(k, v)| format!("{k}={v}")).collect();
            (
                alloc::vec![Op::Create { ty: ty.clone(), props: props.clone(), content: content.clone().unwrap_or_default() }],
                format!("create a {ty} ({})", sets.join(", ")),
            )
        }
        Write::Export => (
            selected.iter().map(|r| Op::Export { id: r.id }).collect(),
            format!("copy {n} {} to the USB stick", crate::plural(ty, n)),
        ),
        Write::Append(text) => (
            selected.iter().take(1).map(|r| Op::Append { id: r.id, version: r.version, text: text.clone() }).collect(),
            match selected.first() {
                Some(r) => format!("add a line to “{}”", r.get("title").unwrap_or_default()),
                None => String::from("add a line (no matching object)"),
            },
        ),
    };
    Some(Changeset { program: src.into(), summary, ops })
}

/// Merges the changesets of a multi-statement program into one, so they are
/// mediated together and applied (and undone) as one step. Setting values
/// on the same object twice merges the values; anything else touching one
/// object twice is refused.
pub fn merge(parts: Vec<Changeset>, src: &str) -> Result<Changeset, String> {
    let mut ops: Vec<Op> = Vec::new();
    let mut summaries = Vec::new();
    for cs in parts {
        summaries.push(cs.summary);
        for op in cs.ops {
            let id = match &op {
                Op::Set { id, .. } | Op::Delete { id, .. } | Op::Append { id, .. } | Op::Write { id, .. } | Op::Export { id } => Some(*id),
                Op::Create { .. } => None,
            };
            let existing = id.and_then(|id| {
                ops.iter_mut().find(|o| matches!(o, Op::Set { id: i, .. } | Op::Delete { id: i, .. } | Op::Append { id: i, .. } | Op::Write { id: i, .. } | Op::Export { id: i } if *i == id))
            });
            match (existing, op) {
                (None, op) => ops.push(op),
                (Some(Op::Set { props, .. }), Op::Set { props: more, .. }) => {
                    for (k, v) in more {
                        match props.iter_mut().find(|(pk, _)| *pk == k) {
                            Some((_, pv)) => *pv = v,
                            None => props.push((k, v)),
                        }
                    }
                }
                (Some(_), _) => return Err(String::from("two statements change the same object in different ways; split them")),
            }
        }
    }
    let summary = if summaries.len() > 3 {
        format!("{} changes ({}; …)", summaries.len(), summaries[..2].join("; "))
    } else {
        summaries.join("; ")
    };
    Ok(Changeset { program: src.into(), summary, ops })
}
