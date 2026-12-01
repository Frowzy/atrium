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
                Op::Set { id, .. } | Op::Delete { id, .. } | Op::Append { id, .. } => rows.iter().find(|r| r.id == *id).map(|r| r.ty.as_str()),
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
