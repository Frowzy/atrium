//! Renders the shell's state with glass's own frame code (lib/ui) to a PNG:
//! the state-first canvas (views as cards), the last exchange, and the Seal
//! with its timeline of effects.

use shell::Shell;
use shell::view::Body;
use std::path::Path;
use ui::{Card, Mark, Message, Model, Speaker, Table};

pub fn card(v: &shell::view::View) -> Card {
    let mut c = Card { title: v.title.clone(), ..Default::default() };
    match &v.body {
        Body::Table { cols, rows, footer } => {
            c.table = Some(Table {
                cols: cols.clone(),
                rows: rows.clone(),
                footer: footer.as_ref().map(|(k, t)| format!("total {k}: {t}{}", if v.missing > 0 { format!(" ({} without {k})", v.missing) } else { String::new() })),
            })
        }
        Body::List(items) | Body::Grid(items) => {
            c.table = Some(Table { cols: vec!["".into()], rows: items.iter().map(|i| vec![i.clone()]).collect(), footer: None })
        }
        Body::Number { label, value } => c.rows = vec![(label.clone(), value.clone())],
        Body::Open { title, text } => {
            c.title = title.clone();
            c.table = Some(Table { cols: vec!["".into()], rows: text.lines().map(|l| vec![l.to_string()]).collect(), footer: None });
        }
    }
    // An app's card ends with its actions, as the broker draws it.
    if !v.actions.is_empty() {
        let a = format!("{}: {}", v.title.to_lowercase(), v.actions.join(" · "));
        if let Some(t) = c.table.as_mut() {
            t.footer = Some(match t.footer.take() {
                Some(f) => format!("{f}   {a}"),
                None => a,
            });
        }
    }
    c
}

pub fn model(sh: &Shell, said: &str, answer: &str) -> Model {
    let d = &sh.delegation;
    Model {
        workstreams: vec![sh.workstream.clone()],
        clock: "2026-12-01".into(),
        messages: [(Speaker::You, said), (Speaker::Claude, answer)]
            .into_iter()
            .filter(|(_, t)| !t.is_empty())
            .map(|(speaker, t)| Message { speaker, text: t.into() })
            .collect(),
        cards: sh.canvas.iter().take(3).map(card).collect(),
        placeholder: "ask anything, or type @ to reference something…".into(),
        seal_grants: format!(
            "Claude may: read the Vault · change up to {} things in this workstream ({})",
            d.max_objects,
            if d.delete { "" } else { ", no deletes" }
        ),
        seal_status: match sh.pending() {
            Some((what, why)) => format!("approve? {what} ({why})"),
            None => String::from("0 tasks"),
        },
        timeline: sh.journal.entries.iter().map(|e| Mark { label: e.summary.clone(), undone: e.undone_by.is_some(), external: e.class != shell::broker::Class::Local }).collect(),
        ..Default::default()
    }
}

pub fn render(sh: &Shell, said: &str, path: &Path) -> Result<(), String> {
    let answer = sh.canvas.first().map(|v| v.summary().lines().next().unwrap_or("").to_string()).unwrap_or_default();
    write_png(&model(sh, said, &answer), path)
}

pub fn write_png(m: &Model, path: &Path) -> Result<(), String> {
    let (w, h) = (1280usize, 800usize);
    let mut buf = vec![0u32; w * h];
    let mut s = gfx::Surface::new(&mut buf, w, h, w);
    let mut fonts = ui::Fonts::for_screen(w as i32, h as i32);
    ui::render(m, &mut fonts, &mut s);
    std::fs::write(path, gfx::png::encode_rgb(w, h, &buf, w)).map_err(|e| e.to_string())
}
