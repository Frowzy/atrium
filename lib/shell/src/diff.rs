//! What a change does to each object, in words a person can check: for a
//! proposed changeset (before it is approved) and for any journal entry
//! (when scrubbing the timeline).

use crate::Row;
use crate::change::{Changeset, Op};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Created,
    Deleted,
    Changed,
    /// Brought back (a delete undone).
    Restored,
    /// Copied off this machine.
    Exported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diff {
    pub id: u64,
    pub title: String,
    pub kind: Kind,
    /// (key, before, after); "" means absent.
    pub props: Vec<(String, String, String)>,
    /// The text content changed.
    pub content: bool,
}

impl Diff {
    /// "“Untitled 3”: title Untitled 3 → Bike lights idea".
    pub fn line(&self) -> String {
        let what = match self.kind {
            Kind::Created => String::from("created"),
            Kind::Deleted => String::from("deleted"),
            Kind::Restored => String::from("restored"),
            Kind::Exported => String::from("copied to the USB stick (can't be undone)"),
            Kind::Changed => {
                let mut parts: Vec<String> = self
                    .props
                    .iter()
                    .map(|(k, a, b)| match (a.is_empty(), b.is_empty()) {
                        (true, _) => format!("{k} = {b}"),
                        (_, true) => format!("{k} removed"),
                        _ => format!("{k} {a} → {b}"),
                    })
                    .collect();
                if self.content {
                    parts.push(String::from("text changed"));
                }
                parts.join(", ")
            }
        };
        format!("“{}”: {what}", self.title)
    }
}

fn props_diff(before: &[(String, String)], after: &[(String, String)]) -> Vec<(String, String, String)> {
    let get = |p: &[(String, String)], k: &str| p.iter().find(|(pk, _)| pk == k).map(|(_, v)| v.clone()).unwrap_or_default();
    let mut keys: Vec<&str> = Vec::new();
    for (k, _) in before.iter().chain(after) {
        if !keys.contains(&k.as_str()) {
            keys.push(k);
        }
    }
    keys.into_iter()
        .filter_map(|k| {
            let (a, b) = (get(before, k), get(after, k));
            (a != b).then(|| (String::from(k), a, b))
        })
        .collect()
}

/// Compares two states of one object: (type, props, deleted, content).
pub fn compare(id: u64, before: Option<(&[(String, String)], bool, &[u8])>, after: (&[(String, String)], bool, &[u8])) -> Diff {
    let title_of = |p: &[(String, String)]| {
        p.iter().find(|(k, _)| k == "title" || k == "filename").map(|(_, v)| v.clone()).unwrap_or_else(|| format!("#{id}"))
    };
    let (props, deleted, content) = after;
    let title = title_of(before.map_or(props, |b| b.0));
    match before {
        None => Diff { id, title, kind: Kind::Created, props: Vec::new(), content: false },
        Some((_, false, _)) if deleted => Diff { id, title, kind: Kind::Deleted, props: Vec::new(), content: false },
        Some((_, true, _)) if !deleted => Diff { id, title, kind: Kind::Restored, props: Vec::new(), content: false },
        Some((bp, _, bc)) => Diff { id, title, kind: Kind::Changed, props: props_diff(bp, props), content: bc != content },
    }
}

/// What a proposed changeset would do, against the current rows. `content`
/// supplies an object's text when an op changes it.
pub fn preview(cs: &Changeset, rows: &[Row]) -> Vec<Diff> {
    let find = |id: u64| rows.iter().find(|r| r.id == id);
    cs.ops
        .iter()
        .map(|op| match op {
            Op::Create { props, .. } => {
                let title = props.iter().find(|(k, _)| k == "title").map(|(_, v)| v.clone()).unwrap_or_else(|| {
                    props.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
                });
                Diff { id: 0, title, kind: Kind::Created, props: Vec::new(), content: false }
            }
            Op::Delete { id, .. } => {
                let title = find(*id).map_or_else(|| format!("#{id}"), |r| r.get("title").unwrap_or_default());
                Diff { id: *id, title, kind: Kind::Deleted, props: Vec::new(), content: false }
            }
            Op::Set { id, props, .. } => {
                let r = find(*id);
                let before = r.map(|r| r.props.clone()).unwrap_or_default();
                let mut after = before.clone();
                for (k, v) in props {
                    match after.iter_mut().find(|(pk, _)| pk == k) {
                        Some((_, pv)) => *pv = v.clone(),
                        None => after.push((k.clone(), v.clone())),
                    }
                }
                let title = r.map_or_else(|| format!("#{id}"), |r| r.get("title").unwrap_or_default());
                Diff { id: *id, title, kind: Kind::Changed, props: props_diff(&before, &after), content: false }
            }
            Op::Export { id } => {
                let title = find(*id).map_or_else(|| format!("#{id}"), |r| r.get("title").unwrap_or_default());
                Diff { id: *id, title, kind: Kind::Exported, props: Vec::new(), content: false }
            }
            Op::Append { id, .. } | Op::Write { id, .. } => {
                let title = find(*id).map_or_else(|| format!("#{id}"), |r| r.get("title").unwrap_or_default());
                Diff { id: *id, title, kind: Kind::Changed, props: Vec::new(), content: true }
            }
        })
        .collect()
}
