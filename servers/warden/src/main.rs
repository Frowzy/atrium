//! warden: the broker. It is the only process holding the Vault's channel,
//! so every change to the person's things passes through it:
//!
//! - it runs the shell core (lib/shell): programs, views, changesets, the
//!   delegation policy, taint, and the effects journal;
//! - it alone draws the Seal and the canvas (its own channel to glass; glass
//!   ignores Seal and canvas updates from anyone else);
//! - it alone receives the consent chord (Ctrl+Alt+Enter) from inputd, so a
//!   pending change can be approved only by the person's hands, never by
//!   words in the Prompt or by the model.
//!
//! The conductor (which talks to Claude) holds no Vault capability at all:
//! it asks the warden, and gets back what Claude may see.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use rt::proto::{Reader, Writer, input, ui, warden as msg};
use rt::vault::{QuerySpec, VaultClient};
use rt::{Bootstrap, Error, Handle, println};
use shell::broker::Entry;
use shell::change::Changeset;
use shell::view::{Body, View};
use shell::{Outcome, Row, Shell, Store};

rt::entry!(main);

/// [`Store`] over vaultd: reads by query, changes by the atomic requests
/// vaultd runs with the same `shell::vaultstore` code as the simulator.
struct RemoteStore<'a>(&'a mut VaultClient);

impl Store for RemoteStore<'_> {
    fn rows(&mut self, ty: Option<&str>) -> Result<Vec<Row>, String> {
        let q = QuerySpec { ty, limit: 100_000, ..Default::default() };
        Ok(self
            .0
            .query(&q)?
            .into_iter()
            .filter(|o| ty.is_some() || !shell::SYSTEM_TYPES.contains(&o.ty.as_str()))
            .map(|o| Row { id: o.id, version: o.version, ty: o.ty, props: o.props, snippet: o.snippet })
            .collect())
    }
    fn content(&mut self, id: u64) -> Result<Vec<u8>, String> {
        Ok(self.0.get(id)?.content.unwrap_or_default())
    }
    fn apply(&mut self, cs: &Changeset, effect: &Entry) -> Result<usize, String> {
        self.0.apply(&shell::wire::changeset(cs), &shell::wire::entry(effect)).map(|n| n as usize)
    }
    fn revert(&mut self, target: &Entry, effect: &Entry) -> Result<(u32, u32), String> {
        self.0.undo(&shell::wire::entry(target), &shell::wire::entry(effect))
    }
    fn record(&mut self, effect: &Entry) -> Result<(), String> {
        self.0.record(&shell::wire::entry(effect))
    }
    fn journal(&mut self) -> Result<Vec<Entry>, String> {
        Ok(self.0.journal()?.iter().filter_map(|e| shell::wire::read_entry(e)).collect())
    }
    fn diff(&mut self, cause: &str) -> Result<Vec<shell::diff::Diff>, String> {
        Ok(self.0.diff(cause)?.iter().filter_map(|d| shell::wire::read_diff(d)).collect())
    }
}

struct Warden {
    vault: VaultClient,
    shell: Shell,
    /// Our channel to glass: the Seal and the canvas.
    glass: Handle,
    conductor: Handle,
    cards: u32,
}

fn main(mut boot: Bootstrap) {
    let vault = VaultClient::new(boot.take("vault").expect("no vault channel"));
    let glass = boot.take("seal").expect("no seal channel");
    let conductor = boot.take("shell").expect("no shell channel");
    let chord = boot.take("chord");
    let mut w = Warden { vault, shell: Shell::new("Spark"), glass, conductor, cards: 0 };
    match w.shell.load(&mut RemoteStore(&mut w.vault)) {
        Ok(n) => println!("warden: journal has {n} effects; holding the Vault; consent chord {}", if chord.is_some() { "wired" } else { "absent" }),
        Err(e) => println!("warden: cannot read the journal: {e}"),
    }
    let lenses = w.shell.restore(&mut RemoteStore(&mut w.vault));
    println!("warden: {lenses} lens{} back on the canvas", if lenses == 1 { "" } else { "es" });
    w.draw();

    let mut handles = alloc::vec![conductor];
    if let Some(c) = chord {
        handles.push(c);
    }
    loop {
        let which = match rt::wait(&handles, None) {
            Ok(i) => i,
            Err(e) => {
                println!("warden: wait failed: {e:?}");
                return;
            }
        };
        loop {
            match rt::try_recv(handles[which]) {
                Ok((data, _)) => {
                    if which == 0 {
                        let reply = w.request(&data);
                        let _ = rt::send(conductor, &reply, &[]);
                    } else if Reader::new(&data).is_some_and(|r| r.kind == input::CHORD) {
                        w.on_chord();
                    }
                }
                Err(Error::ShouldWait) => break,
                Err(e) => {
                    println!("warden: channel {which} closed ({e:?})");
                    return;
                }
            }
        }
    }
}

impl Warden {
    fn result(&mut self, req: u32, out: &Outcome) -> Vec<u8> {
        let rows = RemoteStore(&mut self.vault).rows(None).unwrap_or_default();
        let line = shell::result_line(out, &rows);
        self.draw();
        Writer::new(msg::RESULT)
            .u32(msg::REQ, req)
            .str(msg::TEXT, &out.for_model())
            .str(msg::LINE, &line)
            .u8(msg::ERROR, out.is_error() as u8)
            .finish()
    }

    fn request(&mut self, data: &[u8]) -> Vec<u8> {
        let Some(r) = Reader::new(data) else { return Writer::new(msg::FAILED).str(msg::TEXT, "malformed").finish() };
        let req = r.u32(msg::REQ).unwrap_or(0);
        let now = rt::unix_time();
        let ok = Writer::new(msg::OK).u32(msg::REQ, req).finish();
        match r.kind {
            msg::RUN => {
                let agent = r.string(msg::AGENT);
                // The conductor may run programs for Reflex, but it can't
                // claim to be the person: their changes are never mediated.
                let agent = if agent == "person" { String::from("reflex") } else { agent };
                let out = self.shell.run(&mut RemoteStore(&mut self.vault), &r.string(msg::PROGRAM), &agent, r.str(msg::TITLE), false, now);
                self.result(req, &out)
            }
            msg::TOOL => {
                let input = web::json::parse(&r.string(msg::INPUT)).unwrap_or(web::json::Value::Null);
                let out = shell::tools::run(&mut self.shell, &mut RemoteStore(&mut self.vault), &r.string(msg::NAME), &input, now);
                self.result(req, &out)
            }
            msg::UNDO => {
                let out = self.shell.undo(&mut RemoteStore(&mut self.vault), None, now);
                self.result(req, &out)
            }
            msg::REJECT => {
                let out = match self.shell.reject() {
                    Some(what) => Outcome::Denied(format!("you declined: {what}")),
                    None => Outcome::Error(String::from("nothing is waiting for approval")),
                };
                self.result(req, &out)
            }
            msg::TURN => {
                self.shell.begin_turn();
                ok
            }
            msg::RECORD => {
                let count = r.u32(msg::COUNT).unwrap_or(0) as usize;
                let _ = self.shell.record(&mut RemoteStore(&mut self.vault), &r.string(msg::CAUSE), "person", &r.string(msg::SUMMARY), count, now);
                self.draw();
                ok
            }
            msg::LOCAL => {
                let text = r.string(msg::TEXT);
                let local = shell::reflex::Reflex::default().lookup(&text).filter(|l| !matches!(l, shell::reflex::Local::Import));
                // Text arrives through the conductor, so it acts as "reflex":
                // mediated, and never able to approve.
                match local.and_then(|l| self.shell.local(&mut RemoteStore(&mut self.vault), l, "reflex", now)) {
                    Some(out) => self.result(req, &out),
                    None => Writer::new(msg::FAILED).u32(msg::REQ, req).str(msg::TEXT, "not local").finish(),
                }
            }
            msg::EDIT => {
                let out = match self.shell.begin_edit(&mut RemoteStore(&mut self.vault)) {
                    Ok(title) => {
                        println!("warden: editing “{title}”");
                        Outcome::Unchanged(title)
                    }
                    Err(e) => Outcome::Error(e),
                };
                self.result(req, &out)
            }
            msg::KEY => {
                use shell::editor::Key;
                let key = match (r.str(msg::CHAR).and_then(|c| c.chars().next()), r.u32(msg::CODE).map(|c| c as u16)) {
                    (Some(c), _) => Some(Key::Char(c)),
                    (None, Some(input::KEY_BACKSPACE)) => Some(Key::Backspace),
                    (None, Some(input::KEY_DELETE)) => Some(Key::Delete),
                    (None, Some(input::KEY_ENTER)) => Some(Key::Enter),
                    (None, Some(input::KEY_LEFT)) => Some(Key::Left),
                    (None, Some(input::KEY_RIGHT)) => Some(Key::Right),
                    (None, Some(input::KEY_UP)) => Some(Key::Up),
                    (None, Some(input::KEY_DOWN)) => Some(Key::Down),
                    (None, Some(input::KEY_HOME)) => Some(Key::Home),
                    (None, Some(input::KEY_END)) => Some(Key::End),
                    _ => None,
                };
                if let Some(k) = key {
                    self.shell.edit_key(k);
                    self.draw();
                }
                ok
            }
            msg::STOP => {
                let out = self.shell.end_edit(&mut RemoteStore(&mut self.vault), now);
                self.result(req, &out)
            }
            msg::SCRUB => {
                let out = if self.shell.scrub_start() {
                    Outcome::Unchanged(self.scrub_text())
                } else {
                    Outcome::Error(String::from("nothing has happened yet"))
                };
                self.result(req, &out)
            }
            msg::SCRUB_KEY => {
                let out = match r.u32(msg::CODE).map(|c| c as u16) {
                    Some(input::KEY_ENTER) => self.shell.scrub_act(&mut RemoteStore(&mut self.vault), now),
                    Some(input::KEY_LEFT | input::KEY_UP) => {
                        self.shell.scrub_move(-1);
                        Outcome::Unchanged(self.scrub_text())
                    }
                    Some(input::KEY_RIGHT | input::KEY_DOWN) => {
                        self.shell.scrub_move(1);
                        Outcome::Unchanged(self.scrub_text())
                    }
                    _ => Outcome::Unchanged(self.scrub_text()),
                };
                self.result(req, &out)
            }
            msg::SCRUB_END => {
                self.shell.scrub_end();
                self.draw();
                ok
            }
            msg::SCHEMA => {
                let rows = RemoteStore(&mut self.vault).rows(None).unwrap_or_default();
                Writer::new(msg::RESULT).u32(msg::REQ, req).str(msg::TEXT, &shell::tools::schema(&rows)).finish()
            }
            msg::SAVE => {
                // The conversation log: the conductor's own record, so not
                // mediated, but it can only ever add `message` objects.
                let props: Vec<(&str, String)> = alloc::vec![
                    ("workstream", r.string(msg::WORKSTREAM)),
                    ("role", r.string(msg::ROLE)),
                    ("seq", r.string(msg::SEQ)),
                    ("title", r.string(msg::TITLE)),
                ];
                let props: Vec<(&str, &str)> = props.iter().map(|(k, v)| (*k, v.as_str())).collect();
                let actor = if r.string(msg::ACTOR) == "user" { "user" } else { "claude" };
                match self.vault.put(None, "message", &props, r.get(msg::CONTENT).unwrap_or(&[]), actor, &r.string(msg::CAUSE)) {
                    Ok(_) => ok,
                    Err(e) => Writer::new(msg::FAILED).u32(msg::REQ, req).str(msg::TEXT, &e).finish(),
                }
            }
            msg::HISTORY => {
                let ws = r.string(msg::WORKSTREAM);
                let q = QuerySpec {
                    ty: Some("message"),
                    conds: alloc::vec![(b'=', "workstream", ws.as_str(), None)],
                    order_by: Some("seq"),
                    limit: 10_000,
                    ..Default::default()
                };
                let mut w = Writer::new(msg::ITEMS).u32(msg::REQ, req);
                for card in self.vault.query(&q).unwrap_or_default() {
                    if let Ok(o) = self.vault.get(card.id) {
                        w = w.bytes(msg::ITEM, o.content.as_deref().unwrap_or(&[]));
                    }
                }
                w.finish()
            }
            _ => Writer::new(msg::FAILED).u32(msg::REQ, req).str(msg::TEXT, "unknown request").finish(),
        }
    }

    /// The consent chord: approve whatever is waiting in the Seal.
    fn on_chord(&mut self) {
        if self.shell.pending().is_none() {
            return;
        }
        let out = self.shell.approve(&mut RemoteStore(&mut self.vault), rt::unix_time());
        println!("warden: approved in the Seal: {}", out.for_model());
        let rows = RemoteStore(&mut self.vault).rows(None).unwrap_or_default();
        let ev = Writer::new(msg::APPROVED)
            .u32(msg::REQ, 0)
            .str(msg::TEXT, &out.for_model())
            .str(msg::LINE, &shell::result_line(&out, &rows))
            .finish();
        let _ = rt::send(self.conductor, &ev, &[]);
        self.draw();
    }

    fn send(&self, data: Vec<u8>) {
        let _ = rt::send(self.glass, &data, &[]);
    }

    /// The canvas (newest views, then the Vault card) and the Seal.
    /// One line about the selected timeline entry.
    fn scrub_text(&self) -> String {
        match (self.shell.scrub, self.shell.scrub_selected()) {
            (Some(i), Some(e)) => format!(
                "{} of {}: {} — {}",
                i + 1,
                self.shell.journal.entries.len(),
                e.summary,
                if e.undone_by.is_some() { "undone (Enter redoes)" } else { "Enter undoes" }
            ),
            _ => String::from("no history"),
        }
    }

    fn draw(&mut self) {
        let mut n = 0u32;
        // The Seal's proposal: exactly what the pending change would do.
        if let Some((summary, reason, diffs)) = self.shell.proposal(&mut RemoteStore(&mut self.vault)) {
            let footer = format!("{reason} · Ctrl+Alt+Enter approves · say “reject” to decline");
            self.send(text_card(n, &format!("Proposed: {summary}"), diffs.iter().map(|d| d.line()), Some(footer), true));
            n += 1;
        }
        // Scrubbing: what the selected entry did, from the Vault's history.
        if let Some(e) = self.shell.scrub_selected().cloned() {
            let diffs = RemoteStore(&mut self.vault).diff(&e.cause).unwrap_or_default();
            let mut lines = alloc::vec![
                format!("by {} · {}", e.agent, e.decision),
                match &e.undone_by {
                    Some(by) => format!("undone ({by}): Enter redoes it"),
                    None => format!("{} object{}: Enter undoes it", e.objects, if e.objects == 1 { "" } else { "s" }),
                },
            ];
            lines.extend(diffs.iter().map(|d| d.line()));
            self.send(text_card(n, &format!("History: {}", e.summary), lines.into_iter(), Some(String::from("←/→ move · Enter undo or redo · Esc done")), true));
            n += 1;
        }
        let views: Vec<View> = self.shell.canvas.iter().take(3usize.saturating_sub(n as usize)).cloned().collect();
        for v in &views {
            self.send(card(n, v));
            n += 1;
        }
        if let Ok((objects, versions, used, capacity)) = self.vault.stats() {
            let w = Writer::new(ui::SET_CARD)
                .u32(ui::INDEX, n)
                .str(ui::TITLE, "Vault")
                .str(ui::KEY, "Objects")
                .str(ui::VALUE, &format!("{objects}"))
                .str(ui::KEY, "Versions")
                .str(ui::VALUE, &format!("{versions}"))
                .str(ui::KEY, "Disk")
                .str(ui::VALUE, &format!("{} KiB of {} MiB", used / 1024, capacity >> 20));
            self.send(w.finish());
        }
        while self.cards > n + 1 {
            self.cards -= 1;
            self.send(Writer::new(ui::SET_CARD).u32(ui::INDEX, self.cards).finish());
        }
        self.cards = n + 1;

        let d = &self.shell.delegation;
        let grants = format!("Claude may: read the Vault · change up to {} things{}", d.max_objects, if d.delete { "" } else { ", no deletes" });
        let status = match self.shell.pending() {
            Some((what, why)) => format!("approve? {what} ({why}) — Ctrl+Alt+Enter"),
            None if self.shell.tainted => String::from("read external content: changes need approval"),
            None => String::from("0 tasks"),
        };
        self.send(Writer::new(ui::SET_SEAL).str(ui::TEXT, &grants).str(ui::STATUS, &status).finish());
        let mut w = Writer::new(ui::SET_TIMELINE);
        for e in &self.shell.journal.entries {
            w = w.str(ui::TEXT, &e.summary).u8(ui::FLAG, e.undone_by.is_some() as u8);
        }
        if let Some(i) = self.shell.scrub {
            w = w.u32(ui::CURSOR, i as u32);
        }
        self.send(w.finish());
    }
}

/// A card of text lines (the Seal's proposal, a history entry).
fn text_card(index: u32, title: &str, lines: impl Iterator<Item = String>, footer: Option<String>, alert: bool) -> Vec<u8> {
    let mut w = Writer::new(ui::SET_CARD).u32(ui::INDEX, index).str(ui::TITLE, title).str(ui::COLUMN, "");
    for l in lines.take(14) {
        w = w.str(ui::CELL, &l);
    }
    if let Some(f) = footer {
        w = w.str(ui::FOOTER, &f);
    }
    if alert {
        w = w.u8(ui::PINNED, 1);
    }
    w.finish()
}

/// A view as a canvas card.
fn card(index: u32, v: &View) -> Vec<u8> {
    let mut w = Writer::new(ui::SET_CARD).u32(ui::INDEX, index);
    if v.lens.is_some() {
        w = w.u8(ui::PINNED, 1);
    }
    if let Some((row, col)) = v.caret {
        w = w.u32(ui::CARET_ROW, row as u32).u32(ui::CARET_COL, col as u32);
    }
    let table = |mut w: Writer, title: &str, cols: &[&str], rows: &mut dyn Iterator<Item = Vec<String>>, footer: Option<String>| {
        w = w.str(ui::TITLE, title);
        for c in cols {
            w = w.str(ui::COLUMN, c);
        }
        for row in rows.take(200) {
            for cell in row {
                w = w.str(ui::CELL, &cell);
            }
        }
        if let Some(f) = footer {
            w = w.str(ui::FOOTER, &f);
        }
        w
    };
    match &v.body {
        Body::Table { cols, rows, footer } => {
            let cols: Vec<&str> = cols.iter().map(String::as_str).collect();
            let footer = footer.as_ref().map(|(k, t)| {
                let missing = if v.missing > 0 { format!(" ({} without {k})", v.missing) } else { String::new() };
                format!("total {k}: {t}{missing}")
            });
            table(w, &v.title, &cols, &mut rows.iter().cloned(), footer)
        }
        Body::List(items) | Body::Grid(items) => table(w, &v.title, &[""], &mut items.iter().map(|i| alloc::vec![i.clone()]), None),
        Body::Number { label, value } => w.str(ui::TITLE, &v.title).str(ui::KEY, label).str(ui::VALUE, value),
        Body::Open { title, text } => table(w, title, &[""], &mut text.lines().map(|l| alloc::vec![String::from(l)]), None),
    }
    .finish()
}
