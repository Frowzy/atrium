//! The desk: every workstream's shell, the one that is active, and Reflex
//! (the person's phrasings belong to them, not to one workstream). The broker
//! and the simulator both run this, so switching behaves the same in both.

use crate::reflex::{Local, Reflex};
use crate::{DEFAULT_WORKSTREAM, Outcome, PHRASE_TYPE, Shell, Store, WORKSTREAM_TYPE};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub struct Desk {
    pub shells: Vec<Shell>,
    pub active: usize,
    pub reflex: Reflex,
    /// The current turn: what the person said, and the programs Claude ran.
    turn: Option<(String, Vec<(String, bool)>)>,
    /// Seconds added to the machine's clock (`/clock`).
    pub clock_offset: i64,
}

impl Desk {
    /// Opens the default workstream: its journal, policy and lenses, and the
    /// phrasings Reflex learned before.
    pub fn open(store: &mut dyn Store) -> Result<Desk, String> {
        let mut sh = Shell::new(DEFAULT_WORKSTREAM);
        sh.load(store)?;
        sh.restore(store);
        let mut reflex = Reflex::default();
        for r in store.rows(Some(PHRASE_TYPE))? {
            if let (Some(p), Some(prog)) = (r.prop("phrase"), r.prop("program")) {
                reflex.learn(p, prog);
            }
        }
        Ok(Desk { shells: alloc::vec![sh], active: 0, reflex, turn: None, clock_offset: 0 })
    }

    pub fn active(&mut self) -> &mut Shell {
        &mut self.shells[self.active]
    }

    pub fn current(&self) -> &Shell {
        &self.shells[self.active]
    }

    /// Every workstream, the default first.
    pub fn workstreams(&self, store: &mut dyn Store) -> Vec<String> {
        let mut out = alloc::vec![String::from(DEFAULT_WORKSTREAM)];
        for r in store.rows(Some(WORKSTREAM_TYPE)).unwrap_or_default() {
            if let Some(t) = r.get("title") {
                if !out.contains(&t) {
                    out.push(t);
                }
            }
        }
        out
    }

    /// Switches to `name`, creating it if asked to. The new workstream's own
    /// journal records its creation, so undoing there removes it again.
    pub fn switch(&mut self, store: &mut dyn Store, name: &str, create: bool, agent: &str, time: u64) -> Outcome {
        let name = name.trim();
        let existing = self.workstreams(store).into_iter().find(|w| w.eq_ignore_ascii_case(name));
        if let Some(i) = self.shells.iter().position(|s| existing.as_deref() == Some(s.workstream.as_str())) {
            self.active = i;
            self.active().refresh(store);
            return Outcome::Switched { name: self.current().workstream.clone(), created: false };
        }
        let (title, created) = match existing {
            Some(t) => (t, false),
            None if create => (String::from(name), true),
            None => return Outcome::Error(format!("there is no workstream called “{name}”; say “new workstream {name}” to start one")),
        };
        let mut sh = Shell::new(&title);
        if created {
            let out = sh.run(store, &format!("create workstream set title=\"{}\"", title.replace('"', "'")), agent, None, false, time);
            if out.is_error() {
                return out;
            }
        }
        if let Err(e) = sh.load(store) {
            return Outcome::Error(e);
        }
        sh.restore(store);
        self.shells.push(sh);
        self.active = self.shells.len() - 1;
        Outcome::Switched { name: title, created }
    }

    /// Runs the tasks due at `now` in every workstream, loading a
    /// workstream's shell (without switching to it) if it has tasks.
    pub fn tick(&mut self, store: &mut dyn Store, now: u64) -> Vec<Outcome> {
        let mut names: Vec<String> = Vec::new();
        for r in store.rows(Some(crate::task::TASK_TYPE)).unwrap_or_default() {
            let ws = String::from(r.prop("workstream").unwrap_or(DEFAULT_WORKSTREAM));
            if r.prop("status").unwrap_or("active") == "active" && !names.contains(&ws) {
                names.push(ws);
            }
        }
        let mut out = Vec::new();
        for ws in names {
            let i = match self.shells.iter().position(|s| s.workstream == ws) {
                Some(i) => i,
                None => {
                    let mut sh = Shell::new(&ws);
                    if sh.load(store).is_err() {
                        continue;
                    }
                    sh.restore(store);
                    self.shells.push(sh);
                    self.shells.len() - 1
                }
            };
            let today = self.shells[self.active].today.clone();
            self.shells[i].today = today;
            out.extend(self.shells[i].tick(store, now));
        }
        out
    }

    /// A new request from the person. The previous turn is over: if Claude
    /// answered it with exactly one read that showed something, Reflex
    /// learns the phrasing (and keeps it in the Vault).
    pub fn begin_turn(&mut self, store: &mut dyn Store, said: &str) {
        if let Some((text, programs)) = self.turn.take() {
            if let [(program, true)] = programs.as_slice() {
                if self.reflex.learn(&text, program) {
                    let props = alloc::vec![(String::from("phrase"), text.clone()), (String::from("program"), program.clone())];
                    let _ = store.keep(PHRASE_TYPE, &props);
                }
            }
        }
        self.turn = Some((String::from(said), Vec::new()));
        self.active().begin_turn();
    }

    /// Claude ran `program` in this turn; `shown` if it put a view on screen.
    pub fn note_program(&mut self, program: &str, shown: bool) {
        if let Some((_, programs)) = self.turn.as_mut() {
            programs.push((String::from(program), shown));
        }
    }

    /// A Reflex answer for `text`, if there is one (learned phrasings run as
    /// "reflex": mediated like anything else, and announced as local).
    pub fn local(&mut self, store: &mut dyn Store, text: &str, agent: &str, time: u64) -> Option<Outcome> {
        // An app's action ("habits log workout 5 km run"), with no model call.
        if let Some(out) = self.active().app_action(store, text, time) {
            return Some(out);
        }
        match self.reflex.lookup(text)? {
            Local::NewWorkstream(n) => Some(self.switch(store, &n, true, agent, time)),
            Local::Switch(n) => Some(self.switch(store, &n, false, agent, time)),
            Local::Clock(t) => Some(match crate::task::parse_time(&t) {
                Some(at) => {
                    // `time` already includes the offset: move it by the difference.
                    self.clock_offset += at as i64 - time as i64;
                    let ran = self.tick(store, at);
                    let n = ran.len();
                    ran.into_iter().rev().find(|o| !o.is_error()).unwrap_or(Outcome::Unchanged(format!(
                        "the time is now {t}; {}",
                        if n == 0 { String::from("no task was due") } else { format!("{n} task{} failed", if n == 1 { "" } else { "s" }) }
                    )))
                }
                None => Outcome::Error(String::from("/clock YYYY-MM-DDTHH:MM")),
            }),
            l => self.active().local(store, l, agent, time),
        }
    }
}
