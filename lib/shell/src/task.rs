//! Tasks (M3.4): work on a schedule. "Every Monday morning, file the
//! previous week's taxi receipts" becomes a `task` object: a schedule, a
//! write program (or a Weft skill) with date slots, and a budget of changes
//! per run. Tasks run on the machine, with no model call, so they cost
//! nothing and work offline.
//!
//! A task is a grant of future authority, so making one, or widening one
//! (its program, schedule or budget, or resuming it), always needs the
//! person's chord. Pausing or cancelling only narrows it, so Claude may do
//! that within the delegation. Each run is mediated like any change, under
//! the task's own budget: a run that would change more waits in the Seal
//! for the person. Runs are journaled ("task 42"), so each one undoes in
//! one step, and the journal is also how the scheduler knows what has run.

use crate::broker::Class;
use crate::change::{Changeset, Op};
use crate::{Outcome, Shell, Store, query};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub const TASK_TYPE: &str = "task";
const DAY: u64 = 86_400;
const WEEKDAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];

/// When a task runs: every day, or one day a week, at a time (UTC).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Every {
    /// None: every day; Some(0..7): Monday..Sunday.
    pub weekday: Option<usize>,
    pub minute: u64,
}

impl Every {
    /// "monday 09:00", "mondays at 9:00", "day 07:30", "every day 7:30".
    pub fn parse(s: &str) -> Result<Every, String> {
        let words: Vec<String> = s.to_lowercase().split_whitespace().filter(|w| !matches!(*w, "every" | "at" | "on")).map(String::from).collect();
        let bad = || format!("“{s}”: say when, as “monday 09:00” or “day 07:30”");
        let [when, time] = words.as_slice() else { return Err(bad()) };
        let weekday = match when.trim_end_matches('s') {
            "day" | "daily" => None,
            w => Some(WEEKDAYS.iter().position(|d| d.starts_with(w) && w.len() >= 3).ok_or_else(bad)?),
        };
        let (h, m) = time.split_once(':').ok_or_else(bad)?;
        let (h, m): (u64, u64) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
        if h > 23 || m > 59 {
            return Err(bad());
        }
        Ok(Every { weekday, minute: h * 60 + m })
    }

    pub fn period(&self) -> u64 {
        if self.weekday.is_some() { 7 * DAY } else { DAY }
    }

    /// The latest time it was due at or before `t` (unix seconds).
    pub fn last_due(&self, t: u64) -> u64 {
        let day = t / DAY;
        let mut due = day * DAY + self.minute * 60;
        if due > t {
            due -= DAY;
        }
        if let Some(w) = self.weekday {
            // 1970-01-01 was a Thursday (index 3).
            let wd = ((due / DAY + 3) % 7) as usize;
            due -= ((wd + 7 - w) % 7) as u64 * DAY;
        }
        due
    }

    pub fn describe(&self) -> String {
        let when = match self.weekday {
            Some(w) => WEEKDAYS[w],
            None => "day",
        };
        format!("every {when} at {:02}:{:02}", self.minute / 60, self.minute % 60)
    }
}

fn date(t: u64) -> String {
    weft::date::iso((t / DAY) as i64)
}

/// "2026-12-07T09:00" (or a date alone) as unix seconds.
pub fn parse_time(s: &str) -> Option<u64> {
    let days = weft::date::days(s.get(..10)?)?;
    let mut t = u64::try_from(days).ok()? * DAY;
    if let Some(hm) = s.get(11..16) {
        let (h, m) = hm.split_once(':')?;
        t += h.parse::<u64>().ok()? * 3600 + m.parse::<u64>().ok()? * 60;
    }
    Some(t)
}

/// The slots of a run due at `due`: {today}, and {from}..{to}, the whole
/// days of the period that just ended (last week, or yesterday).
pub fn slots(every: &Every, due: u64) -> Vec<(String, String)> {
    alloc::vec![
        (String::from("today"), date(due)),
        (String::from("from"), date(due - every.period())),
        (String::from("to"), date(due - DAY)),
    ]
}

/// Fills `{today}`, `{from}` and `{to}`. These are dates the machine
/// makes, never typed text, so they go in as they are.
pub fn fill(run: &str, slots: &[(String, String)]) -> Result<String, String> {
    let mut out = String::from(run);
    for (k, v) in slots {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    if let Some(i) = out.find('{') {
        let slot: String = out[i..].chars().take_while(|c| *c != '}').chain(Some('}')).collect();
        return Err(format!("unknown slot {slot}: a task has {{today}}, {{from}} and {{to}}"));
    }
    Ok(out)
}

pub fn validate(every: &str, run: &str, max: usize) -> Result<Every, String> {
    let e = Every::parse(every)?;
    if max == 0 || max > 1000 {
        return Err(String::from("max_changes is how many things one run may change: 1 to 1000"));
    }
    if crate::app::is_skill(run) {
        weft::compile(run).map_err(|err| format!("the skill does not compile: {}", crate::skill::explain(run, &err)))?;
        return Ok(e);
    }
    let p = fill(run, &slots(&e, 30 * DAY))?;
    match query::parse_many(&p) {
        Ok(ps) if ps.iter().all(|p| p.write.is_some() && !matches!(p.write, Some(query::Write::Export))) => Ok(e),
        Ok(_) => Err(String::from("a task changes things (update, create, append or delete); it can't export")),
        Err(err) => Err(format!("the program does not parse, {err}")),
    }
}

/// One task, as the Vault holds it.
#[derive(Clone, Debug)]
pub struct Task {
    pub id: u64,
    pub version: u32,
    pub title: String,
    pub every: Every,
    pub run: String,
    pub max: usize,
    pub status: String,
    pub since: u64,
}

impl Task {
    pub fn agent(&self) -> String {
        format!("task {}", self.id)
    }
}

pub fn tasks_in(store: &mut dyn Store, workstream: &str) -> Vec<Task> {
    let mut out: Vec<Task> = store
        .rows(Some(TASK_TYPE))
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.prop("workstream").unwrap_or(crate::DEFAULT_WORKSTREAM) == workstream)
        .filter_map(|r| {
            Some(Task {
                id: r.id,
                version: r.version,
                title: r.get("title").unwrap_or_default(),
                every: Every::parse(r.prop("every")?).ok()?,
                run: r.prop("program")?.into(),
                max: r.prop("max_changes").and_then(|m| m.parse().ok()).unwrap_or(20),
                status: r.prop("status").unwrap_or("active").into(),
                since: r.prop("since").and_then(|s| s.parse().ok()).unwrap_or(0),
            })
        })
        .collect();
    out.sort_by(|a, b| a.title.cmp(&b.title));
    out
}

impl Shell {
    pub fn tasks(&self, store: &mut dyn Store) -> Vec<Task> {
        tasks_in(store, &self.workstream)
    }

    /// Makes a task, or changes the one with this title. Always held for
    /// the person's chord: it is authority over the future.
    pub fn save_task(&mut self, store: &mut dyn Store, title: &str, every: &str, run: &str, max: usize, agent: &str, time: u64) -> Outcome {
        let title = title.trim();
        if title.is_empty() {
            return Outcome::Error(String::from("a task needs a title"));
        }
        let e = match validate(every, run, max) {
            Ok(e) => e,
            Err(err) => return Outcome::Error(err),
        };
        let props = alloc::vec![
            (String::from("every"), e.describe()),
            (String::from("program"), String::from(run)),
            (String::from("max_changes"), max.to_string()),
            (String::from("status"), String::from("active")),
        ];
        let existing = self.tasks(store).into_iter().find(|t| t.title.eq_ignore_ascii_case(title));
        let (op, verb) = match existing {
            Some(t) => (Op::Set { id: t.id, version: t.version, props }, "change the task"),
            None => {
                let mut props = props;
                props.insert(0, (String::from("title"), String::from(title)));
                props.push((String::from("since"), time.to_string()));
                props.push((String::from("workstream"), self.workstream.clone()));
                (Op::Create { ty: TASK_TYPE.into(), props, content: String::new() }, "schedule")
            }
        };
        let summary = format!("{verb} “{title}”, {}: {} (up to {max} changes a run)", e.describe(), first_line(run));
        let rows = store.rows(Some(TASK_TYPE)).unwrap_or_default();
        let cs = Changeset { program: String::from(run), summary, ops: alloc::vec![op] };
        self.decide(store, cs, &rows, agent, false, time)
    }

    /// Runs this workstream's tasks that are due at `now`. A task that
    /// missed several runs (the machine was off) runs once, for the latest.
    pub fn tick(&mut self, store: &mut dyn Store, now: u64) -> Vec<Outcome> {
        let mut out = Vec::new();
        for t in self.tasks(store) {
            if t.status != "active" {
                continue;
            }
            let due = t.every.last_due(now);
            let last = self.journal.entries.iter().filter(|e| e.agent == t.agent()).map(|e| e.time).max().unwrap_or(0);
            if due <= t.since || due <= last {
                continue;
            }
            out.push(self.run_task(store, &t, due, now));
        }
        out
    }

    fn run_task(&mut self, store: &mut dyn Store, t: &Task, due: u64, now: u64) -> Outcome {
        let agent = t.agent();
        let slots = slots(&t.every, due);
        // A task starts clean: it read nothing external in this turn.
        let tainted = core::mem::replace(&mut self.tainted, false);
        let busy = self.pending().is_some();
        self.budget = Some(t.max);
        let out = if busy {
            Outcome::Error(String::from("something else is waiting in the Seal"))
        } else if crate::app::is_skill(&t.run) {
            self.run_skill_with(store, &t.run, &agent, &slots[0].1, &slots, now)
        } else {
            match fill(&t.run, &slots) {
                Ok(p) => self.run(store, &p, &agent, None, false, now),
                Err(e) => Outcome::Error(e),
            }
        };
        self.budget = None;
        self.tainted = tainted;
        // A run that changed nothing (or is waiting for the person) is
        // still a run: the journal says so, and it won't run again until next time.
        let note = match &out {
            Outcome::Applied { .. } => None,
            Outcome::NeedsApproval { summary, .. } => Some(format!("task “{}” is waiting for you: {summary}", t.title)),
            Outcome::Denied(why) if why.contains("matches no objects") => Some(format!("task “{}” ran: nothing to change", t.title)),
            Outcome::Error(e) | Outcome::Denied(e) => Some(format!("task “{}” failed: {e}", t.title)),
            _ => Some(format!("task “{}” ran", t.title)),
        };
        if let Some(n) = note {
            let cause = self.next_cause("t");
            let mut e = self.entry(cause, &agent, n.clone(), 0, "on schedule", now);
            e.class = Class::Read;
            if store.record(&e).is_ok() {
                self.journal.push(e);
            }
            if matches!(out, Outcome::Denied(ref why) if why.contains("matches no objects")) {
                return Outcome::Unchanged(n);
            }
        }
        out
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}
