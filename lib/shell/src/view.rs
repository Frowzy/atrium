//! Views: what a read program puts on the canvas. A view is bound to its
//! program, so it can be re-run (kept as a lens) without the model.

use crate::Row;
use crate::query::{Program, Stage, decimal, format_decimal};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Table { cols: Vec<String>, rows: Vec<Vec<String>>, footer: Option<(String, String)> },
    List(Vec<String>),
    Grid(Vec<String>),
    Number { label: String, value: String },
    Open { title: String, text: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub title: String,
    /// The program that produced it: re-running it refreshes the view.
    pub program: String,
    /// The objects shown, in order.
    pub ids: Vec<u64>,
    pub body: Body,
    /// Rows lacking a value the view needed (e.g. receipts without an amount).
    pub missing: usize,
    /// `| read`: the items' contents, which go back to the model.
    pub texts: Vec<String>,
    /// Set when the view is a kept lens (the lens object's id).
    pub lens: Option<u64>,
    /// The editor's caret (line, column) while the person edits this view.
    pub caret: Option<(usize, usize)>,
    /// For an app: its actions, as "log(name, detail)".
    pub actions: Vec<String>,
}

/// How many items `| read` hands the model, and how much of each.
pub const READ_ITEMS: usize = 20;
pub const READ_CHARS: usize = 400;

fn label(r: &Row) -> String {
    r.get("title").unwrap_or_else(|| format!("#{}", r.id))
}

fn total(rows: &[&Row], key: &str) -> (i64, usize) {
    let mut sum = 0i64;
    let mut missing = 0;
    for r in rows {
        match r.get(key).as_deref().and_then(decimal) {
            Some(v) => sum += v,
            None => missing += 1,
        }
    }
    (sum, missing)
}

/// Builds the view for a read program over its selected rows. `content`
/// supplies the full text of an object for `open`.
pub fn build(p: &Program, src: &str, rows: &[&Row], title: Option<&str>, content: &mut dyn FnMut(u64) -> String) -> View {
    let what = p.query.ty.as_deref().map_or_else(|| String::from("things"), |t| crate::plural(t, rows.len()));
    let mut view = View {
        title: title.map_or_else(|| format!("{} {what}", rows.len()), String::from),
        program: src.into(),
        ids: rows.iter().map(|r| r.id).collect(),
        body: Body::List(rows.iter().map(|r| label(r)).collect()),
        missing: 0,
        texts: Vec::new(),
        lens: None,
        caret: None,
        actions: Vec::new(),
    };
    for stage in &p.stages {
        match stage {
            Stage::Table(cols) => {
                let rows = rows.iter().map(|r| cols.iter().map(|c| r.get(c).unwrap_or_default()).collect()).collect();
                view.body = Body::Table { cols: cols.clone(), rows, footer: None };
            }
            Stage::List(key) => {
                view.body = Body::List(rows.iter().map(|r| key.as_ref().and_then(|k| r.get(k)).unwrap_or_else(|| label(r))).collect());
            }
            Stage::Grid => view.body = Body::Grid(rows.iter().map(|r| label(r)).collect()),
            Stage::Count => view.body = Body::Number { label: format!("{what}"), value: format!("{}", rows.len()) },
            Stage::Total(key) => {
                let (sum, missing) = total(rows, key);
                view.missing = missing;
                match &mut view.body {
                    Body::Table { footer, .. } => *footer = Some((key.clone(), format_decimal(sum))),
                    _ => view.body = Body::Number { label: format!("total {key} of {} {what}", rows.len()), value: format_decimal(sum) },
                }
            }
            Stage::Group { key, total: tot, streak } => {
                // (count, total, days seen)
                let mut groups: BTreeMap<String, (usize, i64, Vec<i64>)> = BTreeMap::new();
                for r in rows {
                    let g = groups.entry(r.get(key).unwrap_or_else(|| String::from("(none)"))).or_default();
                    g.0 += 1;
                    if let Some(t) = tot {
                        match r.get(t).as_deref().and_then(decimal) {
                            Some(v) => g.1 += v,
                            None => view.missing += 1,
                        }
                    }
                    if let Some(d) = streak.as_ref().and_then(|k| r.get(k)).as_deref().and_then(crate::query::day_number) {
                        g.2.push(d);
                    }
                }
                let mut cols = alloc::vec![key.clone(), String::from("count")];
                if let Some(t) = tot {
                    cols.push(t.clone());
                }
                if streak.is_some() {
                    cols.push(String::from("streak"));
                }
                let mut grows: Vec<(String, (usize, i64, Vec<i64>))> = groups.into_iter().collect();
                grows.sort_by(|a, b| if tot.is_some() { b.1.1.cmp(&a.1.1) } else { b.1.0.cmp(&a.1.0) });
                let rows = grows
                    .into_iter()
                    .map(|(k, (n, s, mut days))| {
                        let mut row = alloc::vec![k, n.to_string()];
                        if tot.is_some() {
                            row.push(format_decimal(s));
                        }
                        if streak.is_some() {
                            // Consecutive days ending at the latest one.
                            days.sort_unstable();
                            days.dedup();
                            let run = days.windows(2).rev().take_while(|w| w[1] - w[0] == 1).count() + !days.is_empty() as usize;
                            row.push(format!("{run} day{}", if run == 1 { "" } else { "s" }));
                        }
                        row
                    })
                    .collect();
                view.body = Body::Table { cols, rows, footer: None };
            }
            Stage::Read => {
                for r in rows.iter().take(READ_ITEMS) {
                    let text: String = content(r.id).chars().take(READ_CHARS).collect();
                    let path = r.prop("path").map(|p| format!(" path=\"{p}\"")).unwrap_or_default();
                    view.texts.push(format!("id={}{path} title=\"{}\":\n{}", r.id, label(r), text.trim()));
                }
            }
            Stage::Open => {
                if let Some(r) = rows.first() {
                    view.body = Body::Open { title: label(r), text: content(r.id) };
                    view.ids.truncate(1);
                }
            }
        }
    }
    view
}

impl View {
    /// What goes back to the model: counts, totals and a few sample rows,
    /// never the whole result.
    pub fn summary(&self) -> String {
        let mut s = format!("Shown on screen: \"{}\"", self.title);
        match &self.body {
            Body::Table { cols, rows, footer } => {
                s += &format!(" — a table of {} rows ({})", rows.len(), cols.join(", "));
                if let Some((k, v)) = footer {
                    s += &format!("; total {k} = {v}");
                }
                for r in rows.iter().take(3) {
                    s += &format!("\n  {}", r.join(" | "));
                }
                if rows.len() > 3 {
                    s += "\n  …";
                }
            }
            Body::List(items) | Body::Grid(items) => {
                s += &format!(" — {} items", items.len());
                for i in items.iter().take(3) {
                    s += &format!("\n  {i}");
                }
            }
            Body::Number { label, value } => s += &format!(" — {label}: {value}"),
            Body::Open { title, text } => s += &format!(" — opened \"{title}\" ({} characters)", text.chars().count()),
        }
        if self.missing > 0 {
            s += &format!("\n  Note: {} of the rows have no value for the total.", self.missing);
        }
        if !self.texts.is_empty() {
            s += &format!("\nContents of {} of {} items (as you asked with `| read`):", self.texts.len(), self.ids.len());
            for t in &self.texts {
                s += &format!("\n---\n{t}");
            }
            if self.ids.len() > self.texts.len() {
                s += "\n--- (more items: narrow the query to read the rest)";
            }
        }
        s
    }
}
