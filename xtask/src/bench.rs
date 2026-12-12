//! The benchmark: realistic tasks over the 500-file corpus, run through
//! Atrium (in the host simulator, or in QEMU) and through a modelled
//! folder-and-apps baseline, both scored against the corpus' ground truth.
//!
//!   cargo xtask bench [--import v1,v2,oracle[,model]] [--latency SECS] [--out PATH]
//!
//! What is measured and what is modelled (bench/README.md has the details):
//! - Atrium's results (which objects, totals, state after a change, whether
//!   undo restores exactly) are *measured* by running the real shell code.
//! - Claude's part is an *oracle*: bench/tasks.txt holds the program a
//!   competent model would write, given only the Vault's schema and earlier
//!   summaries. So Atrium's scores are an upper bound on what the model can
//!   do, and say nothing about whether Claude writes those programs.
//! - Time is a KLM-GOMS estimate for both sides (Card, Moran & Newell);
//!   Atrium adds an *assumed* model latency per call (no API key yet).
//! - The baseline is an expert user of a file manager with content search,
//!   a text editor and a spreadsheet, following a stated strategy per task.
//!   It never misjudges a file it opens: human slips are not modelled.

use crate::sim::{self, Import, SimVault};
use shell::view::{Body, View};
use shell::desk::Desk;
use shell::{Outcome, Row, Store};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Instant;

// KLM operator times, seconds.
const K: f64 = 0.28;
const P: f64 = 1.1;
const B: f64 = 0.1;
const H: f64 = 0.4;
const M: f64 = 1.35;

#[derive(Clone, Default, Debug)]
pub struct Truth {
    pub path: String,
    pub kind: String,
    pub date: String,
    pub merchant: String,
    pub amount: String,
    pub trip: String,
    pub topic: String,
    pub dup_of: String,
    pub format: String,
}

pub fn load_truth(media: &Path) -> Result<HashMap<String, Truth>, String> {
    let tsv = fs::read_to_string(media.with_extension("truth.tsv")).map_err(|e| format!("truth: {e}"))?;
    let mut out = HashMap::new();
    for line in tsv.lines().skip(1) {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 9 {
            continue;
        }
        let t = Truth {
            path: f[0].into(),
            kind: f[1].into(),
            date: f[2].into(),
            merchant: f[3].into(),
            amount: f[4].into(),
            trip: f[5].into(),
            topic: f[6].into(),
            dup_of: f[7].into(),
            format: f[8].into(),
        };
        out.insert(t.path.clone(), t);
    }
    Ok(out)
}

/// Ground truth as rows, so truth sets are written in the same query language.
fn truth_rows(truth: &HashMap<String, Truth>, media: &Path) -> Vec<Row> {
    let mut paths: Vec<&String> = truth.keys().collect();
    paths.sort();
    paths
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            let t = &truth[p];
            let mut props: Vec<(String, String)> = vec![("path".into(), t.path.clone()), ("format".into(), t.format.clone())];
            for (k, v) in [("date", &t.date), ("merchant", &t.merchant), ("amount", &t.amount), ("trip", &t.trip), ("topic", &t.topic), ("dup_of", &t.dup_of)] {
                if !v.is_empty() {
                    props.push((k.into(), v.clone()));
                }
            }
            let name = p.rsplit('/').next().unwrap();
            props.push(("title".into(), name.rsplit_once('.').map_or(name, |(s, _)| s).into()));
            let snippet = fs::read(media.join(p)).ok().and_then(|c| String::from_utf8(c).ok()).unwrap_or_default();
            Row { id: i as u64, version: 1, ty: t.kind.clone(), props, snippet }
        })
        .collect()
}

#[derive(Clone, Debug)]
enum Action {
    Program(String),
    Undo,
    Unsupported(String),
    /// The request is answered on the machine (Reflex), with no model call.
    Reflex,
    /// The person presses Tab, types this in the opened note, presses Esc.
    Edit(String),
    /// "history", ← n times, Enter (undo or redo that entry), Esc.
    Scrub(usize),
    /// The person types this into the Prompt (Reflex or, if it isn't
    /// local, Claude answering it as the task with that `say:` would).
    Say(String),
    /// Time passes: the clock reaches this time ("2026-12-07T09:00") and due
    /// tasks run. Not the person's effort, so it costs nothing.
    Clock(String),
}

#[derive(Clone, Debug)]
enum Score {
    Set,
    Total,
    Count,
    Open,
    State(String),
    Content(String, String),
    /// (program, at least?, n): exactly n results, or more than n.
    Exists(String, bool, usize),
    Rows(usize),
    /// The objects copied to the stick are exactly the truth set.
    Exported,
    /// Some table cell of the final view equals this text.
    Cell(String),
    /// (program, key, n): the key's values over the program's results add up to n.
    Sum(String, String, f64),
    /// (program, target, source, factor): on every result, target = source × factor (to the cent).
    Values(String, String, String, f64),
}

#[derive(Clone, Debug, Default)]
struct Task {
    id: String,
    cat: String,
    say: String,
    variants: Vec<(Option<String>, Vec<Action>)>,
    truth: String,
    scores: Vec<Score>,
    base: Vec<String>,
    setup: Vec<String>,
    /// (phrase, program): an earlier turn Claude answered, for Reflex to learn.
    learn: Vec<(String, String)>,
    recover: bool,
}

fn parse_actions(s: &str) -> Vec<Action> {
    s.split(" ;; ")
        .map(str::trim)
        .map(|a| {
            if a == "undo" {
                Action::Undo
            } else if let Some(r) = a.strip_prefix("unsupported:") {
                Action::Unsupported(r.trim().into())
            } else if a == "@reflex" {
                Action::Reflex
            } else if let Some(t) = a.strip_prefix("@edit ") {
                Action::Edit(t.into())
            } else if let Some(n) = a.strip_prefix("@scrub ") {
                Action::Scrub(n.trim().parse().unwrap_or(1))
            } else if let Some(t) = a.strip_prefix("@clock ") {
                Action::Clock(t.trim().into())
            } else if let Some(t) = a.strip_prefix("@say ") {
                Action::Say(t.trim().into())
            } else if let Some(name) = a.strip_prefix("skill ") {
                // A Weft skill: its source, from bench/skills/NAME.weft.
                let path = crate::root().join("bench/skills").join(format!("{}.weft", name.trim()));
                match fs::read_to_string(&path) {
                    Ok(src) => Action::Program(src),
                    Err(e) => Action::Unsupported(format!("missing skill {}: {e}", path.display())),
                }
            } else {
                Action::Program(a.into())
            }
        })
        .collect()
}

fn parse_tasks(text: &str) -> Result<Vec<Task>, String> {
    let mut tasks: Vec<Task> = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let (id, cat) = rest.split_once(']').ok_or(format!("line {}: bad header", n + 1))?;
            tasks.push(Task { id: id.into(), cat: cat.trim().into(), ..Default::default() });
            continue;
        }
        let t = tasks.last_mut().ok_or(format!("line {}: field before a task header", n + 1))?;
        let (key, val) = line.split_once(':').ok_or(format!("line {}: expected key: value", n + 1))?;
        let val = val.trim();
        match key.trim() {
            "say" => t.say = val.into(),
            "atrium" => t.variants.push((None, parse_actions(val))),
            k if k.starts_with("atrium[") => t.variants.push((Some(k[7..k.len() - 1].into()), parse_actions(val))),
            "truth" => t.truth = val.into(),
            "base" => t.base = val.split(';').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
            "setup" => t.setup.push(val.into()),
            "learn" => {
                let (p, prog) = val.split_once(" => ").ok_or(format!("line {}: learn: PHRASE => PROGRAM", n + 1))?;
                t.learn.push((p.trim().into(), prog.trim().into()));
            }
            "recover" => t.recover = val == "yes",
            "score" => {
                let (kind, arg) = val.split_once(' ').unwrap_or((val, ""));
                t.scores.push(match kind {
                    "set" => Score::Set,
                    "total" => Score::Total,
                    "count" => Score::Count,
                    "open" => Score::Open,
                    "state" => Score::State(arg.into()),
                    "content" => {
                        let (p, text) = arg.split_once(" ~ ").ok_or(format!("line {}: content PROGRAM ~ TEXT", n + 1))?;
                        Score::Content(p.into(), text.trim_matches('"').into())
                    }
                    "exists" => {
                        let (p, more, k) = match (arg.rsplit_once(" = "), arg.rsplit_once(" > ")) {
                            (_, Some((p, k))) => (p, true, k),
                            (Some((p, k)), None) => (p, false, k),
                            _ => return Err(format!("line {}: exists PROGRAM = N", n + 1)),
                        };
                        Score::Exists(p.into(), more, k.trim().parse().map_err(|_| format!("line {}: bad count", n + 1))?)
                    }
                    "rows" => Score::Rows(arg.trim().parse().map_err(|_| format!("line {}: rows N", n + 1))?),
                    "cell" => Score::Cell(arg.trim().into()),
                    "exported" => Score::Exported,
                    "sum" => {
                        let bad = || format!("line {}: sum PROGRAM : KEY = N", n + 1);
                        let (prog, rest) = arg.rsplit_once(" : ").ok_or_else(bad)?;
                        let (key, total) = rest.split_once(" = ").ok_or_else(bad)?;
                        Score::Sum(prog.trim().into(), key.trim().into(), total.trim().parse().map_err(|_| bad())?)
                    }
                    "values" => {
                        let bad = || format!("line {}: values PROGRAM : TARGET = SOURCE * FACTOR", n + 1);
                        let (prog, rest) = arg.rsplit_once(" : ").ok_or_else(bad)?;
                        let (target, expr) = rest.split_once(" = ").ok_or_else(bad)?;
                        let (source, factor) = expr.split_once(" * ").ok_or_else(bad)?;
                        Score::Values(prog.trim().into(), target.trim().into(), source.trim().into(), factor.trim().parse().map_err(|_| bad())?)
                    }
                    other => return Err(format!("line {}: unknown score {other}", n + 1)),
                });
            }
            other => return Err(format!("line {}: unknown key {other}", n + 1)),
        }
    }
    Ok(tasks)
}

/// The outcome of one task on one side.
#[derive(Clone, Debug, Default)]
pub struct Run {
    pub ok: bool,
    pub supported: bool,
    pub precision: f64,
    pub recall: f64,
    /// |result total − true total|, in euros, for total tasks.
    pub total_error: Option<f64>,
    pub steps: usize,
    pub keys: usize,
    pub seconds: f64,
    pub model_calls: usize,
    /// Times the person had to approve in the Seal.
    pub seal_prompts: usize,
    pub exec_ms: f64,
    /// Bytes returned to the model, and what a conventional function-call
    /// API would have returned (every selected row as JSON).
    pub to_model: usize,
    /// Paths of the objects that were copied off the machine.
    pub exported: Vec<String>,
    pub rows_json: usize,
    /// For changes: undo restored the exact prior state (Atrium), or the
    /// seconds a person needs to reverse it by hand (baseline).
    pub undo_exact: Option<bool>,
    pub undo_seconds: Option<f64>,
    pub note: String,
}

fn prf(got: &HashSet<String>, want: &HashSet<String>) -> (f64, f64) {
    let hit = got.intersection(want).count() as f64;
    let p = if got.is_empty() { if want.is_empty() { 1.0 } else { 0.0 } } else { hit / got.len() as f64 };
    let r = if want.is_empty() { 1.0 } else { hit / want.len() as f64 };
    (p, r)
}

fn total_of(paths: &HashSet<String>, truth: &HashMap<String, Truth>) -> f64 {
    paths.iter().filter_map(|p| truth.get(p)).filter_map(|t| shell::query::decimal(&t.amount)).sum::<i64>() as f64 / 100.0
}

fn paths_of(v: &mut SimVault, ids: &[u64]) -> HashSet<String> {
    let rows = v.rows(None).unwrap();
    let by_id: HashMap<u64, &Row> = rows.iter().map(|r| (r.id, r)).collect();
    ids.iter().filter_map(|id| by_id.get(id)).filter_map(|r| r.prop("path").map(String::from)).collect()
}

fn select_paths(v: &mut SimVault, program: &str) -> Result<(HashSet<String>, Vec<Row>), String> {
    let p = shell::query::parse(program).map_err(|e| format!("score program: {e}"))?;
    let rows = v.rows(p.query.ty.as_deref())?;
    let sel: Vec<Row> = shell::query::select(&p.query, &rows).into_iter().cloned().collect();
    Ok((sel.iter().filter_map(|r| r.prop("path").map(String::from)).collect(), sel))
}

fn has_key(v: &mut SimVault, key: &str) -> bool {
    v.rows(None).unwrap().iter().any(|r| r.prop(key).is_some())
}

/// What Claude does for each request it may be given: every task's `say:`
/// and every `learn:` phrase, with their schema variants.
type Oracle = HashMap<String, Vec<(Option<String>, Vec<Action>)>>;

fn oracle(tasks: &[Task]) -> Oracle {
    let mut o: Oracle = HashMap::new();
    for t in tasks {
        o.entry(t.say.clone()).or_insert_with(|| t.variants.clone());
        for (p, prog) in &t.learn {
            o.entry(p.clone()).or_insert_with(|| vec![(None, vec![Action::Program(prog.clone())])]);
        }
    }
    o
}

/// The variant for the Vault's current schema.
fn pick(variants: &[(Option<String>, Vec<Action>)], v: &mut SimVault) -> Vec<Action> {
    variants
        .iter()
        .rev()
        .find(|(k, _)| k.as_ref().is_some_and(|k| has_key(v, k)))
        .or_else(|| variants.iter().find(|(k, _)| k.is_none()))
        .map(|(_, a)| a.clone())
        .unwrap_or_default()
}

/// The benchmark's today (see bench/tasks.txt).
const TODAY: &str = "2026-12-01";

/// A Weft skill's source rather than a query program.
fn is_skill(p: &str) -> bool {
    p.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("//")).is_some_and(|l| l.starts_with("skill ") || l.starts_with("fn "))
}

/// One of Claude's tool calls, as the broker runs it.
/// The chord: approve what's pending, and (as the broker does) perform any
/// approved export, here onto an imaginary stick. Returns the final outcome
/// and the paths of what was copied.
fn approve(desk: &mut Desk, v: &mut SimVault) -> (Outcome, Vec<String>) {
    let out = desk.active().approve(v, 11);
    if !matches!(out, Outcome::Sending { .. }) {
        return (out, Vec::new());
    }
    let rows = v.rows(None).unwrap();
    let mut copied = Vec::new();
    let mut last = out;
    for o in core::mem::take(&mut desk.active().outbox) {
        let paths: Vec<String> = o.ids.iter().filter_map(|id| rows.iter().find(|r| r.id == *id)).filter_map(|r| r.prop("path").map(String::from)).collect();
        let n = o.ids.len();
        copied.extend(paths);
        last = desk.active().sent(v, o, Ok(n));
    }
    (last, copied)
}

fn tool(desk: &mut Desk, v: &mut SimVault, p: &str) -> Outcome {
    desk.active().today = String::from(TODAY);
    // `tool NAME {json}`: a tool call with its whole input (e.g. app_save).
    if let Some((name, json)) = p.strip_prefix("tool ").and_then(|r| r.split_once(' ')) {
        let input = web::json::parse(json).unwrap_or(web::json::Value::Null);
        return shell::tools::run(desk.active(), v, name, &input, 10);
    }
    if is_skill(p) {
        let input = web::json::Value::obj(vec![("source", p.into())]);
        return shell::tools::run(desk.active(), v, "run_skill", &input, 10);
    }
    let is_write = shell::query::parse_many(p).is_ok_and(|q| q[0].write.is_some());
    let input = web::json::Value::obj(vec![("program", p.into())]);
    let out = shell::tools::run(desk.active(), v, if is_write { "vault_change" } else { "vault_query" }, &input, 10);
    desk.note_program(p, matches!(out, Outcome::Shown(_)));
    out
}

/// What happens when the person types `text` and presses Enter, exactly as
/// the conductor does it: a new turn, the broker's Reflex, else Claude.
/// Returns the outcome and how many model calls it took.
fn type_say(desk: &mut Desk, v: &mut SimVault, text: &str, oracle: &Oracle) -> (Option<Outcome>, usize) {
    desk.begin_turn(v, text);
    desk.active().today = String::from(TODAY);
    if let Some(out) = desk.local(v, text, "reflex", 10) {
        return (Some(out), 0);
    }
    let Some(variants) = oracle.get(text) else { return (None, 0) };
    let (mut last, mut calls) = (None, 0);
    for a in pick(variants, v) {
        if let Action::Program(p) = a {
            calls += 1;
            last = Some(tool(desk, v, &p));
        }
    }
    (last, calls)
}

fn run_atrium(task: &Task, disk: &[u8], want: &HashSet<String>, truth: &HashMap<String, Truth>, latency: f64, oracle: &Oracle) -> (Run, SimVault) {
    let mut v = vault::Vault::open(sim::Ram(disk.to_vec()), 3).unwrap();
    let mut desk = Desk::open(&mut v).unwrap();
    desk.active().today = String::from(TODAY);
    desk.active().record(&mut v, sim::IMPORT_CAUSE, "person", "import 500 files", 500, 0).unwrap();
    let mut run = Run { supported: true, ..Default::default() };
    for s in &task.setup {
        match desk.active().run(&mut v, s, "person", None, false, 1) {
            Outcome::Applied { .. } | Outcome::Shown(_) => {}
            other => run.note = format!("setup failed: {other:?}"),
        }
    }
    // Earlier turns Claude answered, for Reflex to learn from.
    for (phrase, program) in &task.learn {
        desk.begin_turn(&mut v, phrase);
        if let Outcome::NeedsApproval { .. } = tool(&mut desk, &mut v, program) {
            // The person approved it then (a task, say).
            approve(&mut desk, &mut v);
        }
    }
    let actions = pick(&task.variants, &mut v);
    desk.begin_turn(&mut v, &task.say);
    let before = sim::snapshot(&mut v);
    // The person says it once; Reflex may answer it without the model.
    run.steps = 1;
    run.keys = task.say.chars().count() + 1;
    let mut secs = M + run.keys as f64 * K + M; // decide, type, then read the result
    if task.say.starts_with('(') {
        // Not a request: a description of what the person does (the steps follow).
        (run.steps, run.keys, secs) = (0, 0, 0.0);
    }
    let mut last_view = None;
    let t0 = Instant::now();
    for a in &actions {
        let out = match a {
            Action::Unsupported(why) => {
                run.supported = false;
                run.note = why.clone();
                break;
            }
            Action::Undo => desk.active().undo(&mut v, None, 10),
            Action::Reflex => match desk.local(&mut v, &task.say, "reflex", 10) {
                Some(Outcome::NeedsApproval { .. }) => {
                    run.seal_prompts += 1;
                    run.steps += 1;
                    run.keys += 2;
                    secs += M + 2.0 * K;
                    {
                        let (out, copied) = approve(&mut desk, &mut v);
                        run.exported.extend(copied);
                        out
                    }
                }
                Some(out) => out,
                None => Outcome::Error(String::from("not a Reflex request")),
            },
            Action::Clock(t) => match desk.local(&mut v, &format!("/clock {t}"), "person", 10) {
                Some(out) => out,
                None => Outcome::Error(String::from("/clock didn't parse")),
            },
            Action::Say(text) => {
                run.steps += 1;
                run.keys += text.chars().count() + 1;
                secs += M + (text.chars().count() + 1) as f64 * K;
                let (out, calls) = type_say(&mut desk, &mut v, text, oracle);
                run.model_calls += calls;
                match out {
                    Some(Outcome::NeedsApproval { .. }) => {
                        run.seal_prompts += 1;
                        run.steps += 1;
                        run.keys += 2;
                        secs += M + 2.0 * K;
                        {
                        let (out, copied) = approve(&mut desk, &mut v);
                        run.exported.extend(copied);
                        out
                    }
                    }
                    Some(out) => out,
                    None => Outcome::Error(format!("nothing answers “{text}”")),
                }
            }
            Action::Scrub(n) => {
                // "history" + Enter, ← n times, Enter, Esc: no model, no mouse.
                if run.model_calls == 0 && actions.len() == 1 {
                    run.steps = 0;
                    run.keys = 0;
                    secs = M;
                }
                run.steps += n + 3;
                run.keys += 8 + n + 2;
                secs += M + (8 + n + 2) as f64 * K + M;
                desk.begin_turn(&mut v, "history");
                let sh = desk.active();
                sh.scrub_start();
                sh.scrub_move(-(*n as i32));
                let out = sh.scrub_act(&mut v, 10);
                sh.scrub_end();
                out
            }
            Action::Edit(text) => {
                // Tab, the text, Esc: the person edits in place.
                run.steps += 2;
                run.keys += text.chars().count() + 2;
                secs += M + (text.chars().count() + 2) as f64 * K;
                let sh = desk.active();
                match sh.begin_edit(&mut v) {
                    Ok(_) => {
                        for c in text.chars() {
                            sh.edit_key(shell::editor::Key::Char(c));
                        }
                        sh.end_edit(&mut v, 10)
                    }
                    Err(e) => Outcome::Error(e),
                }
            }
            Action::Program(p) => {
                run.model_calls += 1;
                let out = tool(&mut desk, &mut v, p);
                run.to_model += out.for_model().len();
                if let Outcome::Shown(view) = &out {
                    let rows = v.rows(None).unwrap();
                    let by_id: HashMap<u64, &Row> = rows.iter().map(|r| (r.id, r)).collect();
                    for id in &view.ids {
                        if let Some(r) = by_id.get(id) {
                            let props: Vec<(&str, web::json::Value)> = r.props.iter().map(|(k, v)| (k.as_str(), v.as_str().into())).collect();
                            run.rows_json += web::json::Value::obj(vec![("id", web::json::Value::int(r.id as i64)), ("type", r.ty.as_str().into()), ("props", web::json::Value::obj(props))]).to_json().len();
                        }
                    }
                }
                if let Outcome::NeedsApproval { .. } = out {
                    // The person reads the Seal and presses the consent chord.
                    run.seal_prompts += 1;
                    run.steps += 1;
                    run.keys += 2;
                    secs += M + 2.0 * K;
                    {
                        let (out, copied) = approve(&mut desk, &mut v);
                        run.exported.extend(copied);
                        out
                    }
                } else {
                    out
                }
            }
        };
        if let Outcome::Error(e) | Outcome::Denied(e) = &out {
            run.note = format!("error: {e}");
        }
        if let Outcome::Shown(view) = &out {
            last_view = Some(view.clone());
        }
    }
    run.exec_ms = t0.elapsed().as_secs_f64() * 1000.0;
    run.seconds = secs + run.model_calls as f64 * latency + run.exec_ms / 1000.0;
    if !run.supported {
        return (run, v);
    }
    // Score.
    let mut ok = true;
    let (mut p, mut r) = (1.0, 1.0);
    for s in &task.scores {
        match s {
            Score::Set | Score::Total | Score::Count | Score::Open => {
                let Some(view) = &last_view else {
                    ok = false;
                    continue;
                };
                let got = paths_of(&mut v, &view.ids);
                (p, r) = prf(&got, want);
                match s {
                    Score::Set => ok &= p >= 0.999 && r >= 0.999,
                    Score::Total => {
                        let shown = match &view.body {
                            Body::Table { footer: Some((_, t)), .. } | Body::Number { value: t, .. } => shell::query::decimal(t).unwrap_or(0) as f64 / 100.0,
                            _ => 0.0,
                        };
                        let err = (shown - total_of(want, truth)).abs();
                        run.total_error = Some(err);
                        ok &= err < 0.005;
                    }
                    Score::Count => {
                        let shown = match &view.body {
                            Body::Number { value, .. } => value.parse::<usize>().unwrap_or(0),
                            _ => view.ids.len(),
                        };
                        ok &= shown == want.len();
                        if shown != want.len() {
                            run.note = format!("counted {shown}, truth {}", want.len());
                        }
                    }
                    _ => {
                        ok &= got.len() == 1 && want.contains(got.iter().next().unwrap());
                        (p, r) = if ok { (1.0, 1.0) } else { (0.0, 0.0) };
                    }
                }
            }
            Score::State(prog) => {
                let (got, _) = select_paths(&mut v, prog).unwrap_or_default();
                (p, r) = prf(&got, want);
                ok &= p >= 0.999 && r >= 0.999;
            }
            Score::Content(prog, text) => {
                let (_, rows) = select_paths(&mut v, prog).unwrap_or_default();
                let found = rows.first().is_some_and(|row| String::from_utf8_lossy(&v.content(row.id).unwrap_or_default()).contains(text.as_str()));
                ok &= found;
            }
            Score::Exists(prog, more, n) => {
                let (_, rows) = select_paths(&mut v, prog).unwrap_or_default();
                ok &= if *more { rows.len() > *n } else { rows.len() == *n };
            }
            Score::Rows(n) => ok &= last_view.as_ref().is_some_and(|view| view.ids.len() == *n),
            Score::Exported => {
                let got: HashSet<String> = run.exported.iter().cloned().collect();
                (p, r) = prf(&got, want);
                ok &= p >= 0.999 && r >= 0.999;
            }
            Score::Cell(text) => {
                // What is on screen: the last view, or any card on the canvas (an app updates in place).
                let has = |view: &View| matches!(&view.body, Body::Table { rows, .. } if rows.iter().flatten().any(|c| c == text));
                ok &= last_view.as_ref().is_some_and(has) || desk.current().canvas.iter().any(has)
            }
            Score::Sum(prog, key, want_total) => {
                let (_, rows) = select_paths(&mut v, prog).unwrap_or_default();
                let total: f64 = rows.iter().filter_map(|r| r.get(key)?.parse::<f64>().ok()).sum();
                if (total - want_total).abs() >= 0.005 {
                    ok = false;
                    run.note = format!("{key} adds up to {total}, truth {want_total}");
                }
            }
            Score::Values(prog, target, source, factor) => {
                let (_, rows) = select_paths(&mut v, prog).unwrap_or_default();
                let wrong = rows
                    .iter()
                    .filter(|r| {
                        let (Some(t), Some(s)) = (r.get(target).and_then(|x| x.parse::<f64>().ok()), r.get(source).and_then(|x| x.parse::<f64>().ok())) else { return true };
                        (t - (s * factor * 100.0).round() / 100.0).abs() >= 0.005
                    })
                    .count();
                if wrong > 0 {
                    ok = false;
                    run.note = format!("{wrong} of {} have the wrong {target}", rows.len());
                }
            }
        }
    }
    run.ok = ok;
    run.precision = p;
    run.recall = r;
    if task.recover {
        // Recoverability: one "undo" must restore exactly what was there.
        let out = desk.active().undo(&mut v, None, 20);
        run.undo_exact = Some(matches!(out, Outcome::Undone { conflicts: 0, .. }) && sim::snapshot(&mut v) == before);
        run.undo_seconds = Some(M + 5.0 * K + M);
    }
    (run, v)
}

/// The modelled folder-and-apps baseline (KLM-GOMS).
struct Baseline<'a> {
    rows: &'a [Row],
    secs: f64,
    steps: usize,
    keys: usize,
    listing: Vec<usize>,
    kept: Vec<usize>,
    opened: HashSet<usize>,
    write_secs: f64,
    sheet_open: bool,
    sheet_total: Option<f64>,
    counted: Option<usize>,
    /// The strategy picked files (so a change is judged on which ones).
    selected: bool,
    /// Earlier tasks' kept files and sheet totals, for `like TASK`.
    earlier: &'a HashMap<String, (Vec<usize>, Option<f64>)>,
}

impl Baseline<'_> {
    fn click(&mut self, n: usize) {
        self.secs += n as f64 * (P + 2.0 * B);
        self.steps += n;
    }
    fn dclick(&mut self, n: usize) {
        self.secs += n as f64 * (P + 4.0 * B);
        self.steps += n;
    }
    fn typed(&mut self, chars: usize) {
        self.secs += chars as f64 * K;
        self.keys += chars;
        self.steps += 1;
    }
    fn think(&mut self, n: f64) {
        self.secs += n * M;
    }
    fn path(&self, i: usize) -> &str {
        self.rows[i].prop("path").unwrap()
    }
    fn name(&self, i: usize) -> String {
        self.path(i).rsplit('/').next().unwrap().to_lowercase()
    }
    fn open_file(&mut self, i: usize) {
        if self.opened.insert(i) {
            self.dclick(1);
            self.think(1.0);
            self.secs += 2.0 * K; // close
            self.keys += 2;
        }
    }
    fn step(&mut self, s: &str, want: &HashSet<String>) -> Result<(), String> {
        let (op, arg) = s.split_once(' ').unwrap_or((s, ""));
        let relevant = |b: &Self, i: usize| want.contains(b.path(i));
        match op {
            "go" => {
                for dir in arg.split(',').map(str::trim) {
                    let dirs: Vec<String> = if let Some(parent) = dir.strip_suffix("/*") {
                        let mut d: Vec<String> = self
                            .rows
                            .iter()
                            .filter_map(|r| r.prop("path")?.strip_prefix(&format!("{parent}/")).and_then(|rest| rest.split_once('/')).map(|(sub, _)| format!("{parent}/{sub}")))
                            .collect();
                        d.sort();
                        d.dedup();
                        d
                    } else {
                        vec![dir.to_string()]
                    };
                    for d in dirs {
                        // Find and double-click each path component.
                        let depth = d.split('/').count();
                        self.think(1.0);
                        self.dclick(depth);
                        for (i, r) in self.rows.iter().enumerate() {
                            let p = r.prop("path").unwrap();
                            if p.rsplit_once('/').is_some_and(|(parent, _)| parent == d) {
                                self.listing.push(i);
                            }
                        }
                    }
                }
            }
            "search" => {
                let term = arg.trim_matches('"').to_lowercase();
                self.click(1);
                self.secs += 2.0 * H;
                self.typed(term.chars().count() + 1);
                self.think(1.0);
                self.listing = (0..self.rows.len())
                    .filter(|&i| {
                        let r = &self.rows[i];
                        let searchable = !r.prop("path").unwrap().ends_with(".png");
                        self.name(i).contains(&term) || (searchable && r.snippet.to_lowercase().contains(&term))
                    })
                    .collect();
            }
            "filter-name" => {
                let w = arg.trim_matches('"').to_lowercase();
                self.think((self.listing.len() as f64 / 10.0).ceil());
                self.listing.retain(|&i| self.rows[i].prop("path").unwrap().rsplit('/').next().unwrap().to_lowercase().contains(&w));
            }
            "scan" => self.think((self.listing.len() as f64 / 10.0).ceil()),
            "like" => {
                // A sheet made earlier holds what that task copied into it,
                // as it was then (it does not update itself).
                if let Some((kept, total)) = self.earlier.get(arg.trim()) {
                    self.kept.extend(kept.iter().copied());
                    self.sheet_total = *total;
                }
            }
            "names" | "thumbs" => {
                self.selected = true;
                self.think((self.listing.len() as f64 / if op == "thumbs" { 12.0 } else { 10.0 }).ceil());
                let keep: Vec<usize> = self.listing.iter().copied().filter(|&i| relevant(self, i)).collect();
                self.kept.extend(keep);
            }
            "open" => {
                self.selected = true;
                let listing = self.listing.clone();
                for i in listing {
                    self.open_file(i);
                    if relevant(self, i) {
                        self.kept.push(i);
                    }
                }
            }
            "pick" => {
                self.selected = true;
                let listing = self.listing.clone();
                for i in listing {
                    self.open_file(i);
                    if relevant(self, i) {
                        self.kept.push(i);
                        break;
                    }
                }
            }
            "sheet" => {
                if !self.sheet_open {
                    self.sheet_open = true;
                    self.think(1.0);
                    self.click(1);
                }
                let fields: Vec<&str> = arg.split(',').map(str::trim).collect();
                let kept = self.kept.clone();
                for i in kept {
                    self.secs += 4.0 * K + M; // switch to the file and back
                    self.keys += 4;
                    for f in &fields {
                        let v = self.rows[i].get(f).unwrap_or_default();
                        self.typed(v.chars().count() + 1);
                    }
                }
            }
            "sum" | "count" => {
                self.think(1.0);
                self.typed(14);
                if op == "sum" {
                    let total: i64 = self.kept.iter().filter_map(|&i| shell::query::decimal(&self.rows[i].get("amount").unwrap_or_default())).sum();
                    self.sheet_total = Some(total as f64 / 100.0);
                } else {
                    self.counted = Some(self.kept.len());
                }
            }
            "count-names" => {
                self.think((self.listing.len() as f64 / 10.0).ceil());
                self.counted = Some(self.kept.len());
            }
            "group" => {
                self.think(3.0);
                self.click(10);
            }
            "tag" | "delete" | "rename" => {
                let before = self.secs;
                for _ in 0..self.kept.len() {
                    match op {
                        "tag" => {
                            self.click(2);
                            self.think(0.5);
                        }
                        "delete" => {
                            self.click(1);
                            self.secs += 2.0 * K;
                            self.keys += 2;
                        }
                        _ => {
                            self.click(1);
                            self.think(1.0);
                            self.typed(22);
                        }
                    }
                }
                self.write_secs += self.secs - before;
            }
            "edit" | "create" => {
                let before = self.secs;
                let n: usize = arg.parse().unwrap_or(20);
                if op == "create" {
                    self.typed(2);
                    self.typed(n);
                    self.typed(2);
                    self.think(1.0);
                    self.typed(14);
                } else {
                    self.click(1);
                    self.typed(n);
                    self.typed(2);
                }
                self.write_secs += self.secs - before;
            }
            "trash" => {
                // Deleting the folder the import went into removes all of it.
                let all: Vec<usize> = (0..self.rows.len()).filter(|&i| relevant(self, i)).collect();
                self.kept.extend(all);
                let before = self.secs;
                self.click(1);
                self.secs += 2.0 * K;
                self.keys += 2;
                self.write_secs += self.secs - before;
            }
            "app" => {
                self.think(1.0);
                self.click(1);
            }
            "export" => {
                self.click(self.kept.len().max(1));
                self.secs += P + 2.0 * B;
                self.think(1.0);
            }
            "mail" => {
                self.think(2.0);
                self.click(3);
                self.typed(40);
            }
            other => return Err(format!("unknown baseline step '{other}'")),
        }
        Ok(())
    }
}

fn run_baseline(task: &Task, rows: &[Row], want: &HashSet<String>, truth: &HashMap<String, Truth>, earlier: &mut HashMap<String, (Vec<usize>, Option<f64>)>) -> Result<Run, String> {
    let mut b = Baseline {
        rows,
        secs: 0.0,
        steps: 0,
        keys: 0,
        listing: Vec::new(),
        kept: Vec::new(),
        opened: HashSet::new(),
        write_secs: 0.0,
        sheet_open: false,
        sheet_total: None,
        counted: None,
        selected: false,
        earlier: &*earlier,
    };
    b.think(1.0);
    for s in &task.base {
        b.step(s, want).map_err(|e| format!("{}: {e}", task.id))?;
    }
    let got: HashSet<String> = b.kept.iter().map(|&i| b.path(i).to_string()).collect();
    let (kept, total) = (b.kept.clone(), b.sheet_total);
    let (p, r) = prf(&got, want);
    let mut run = Run { supported: true, precision: p, recall: r, steps: b.steps, keys: b.keys, seconds: b.secs, ..Default::default() };
    let mut ok = true;
    for s in &task.scores {
        match s {
            Score::Set | Score::State(_) => ok &= r >= 0.999,
            Score::Open => ok &= !got.is_empty(),
            Score::Total => {
                let err = (b.sheet_total.unwrap_or(0.0) - total_of(want, truth)).abs();
                run.total_error = Some(err);
                ok &= err < 0.005;
            }
            Score::Count => ok &= b.counted == Some(want.len()),
            Score::Content(..) | Score::Exists(..) | Score::Sum(..) | Score::Values(..) => ok &= b.write_secs > 0.0 && (!b.selected || r >= 0.999),
            // Reading a sheet the person keeps by hand: modelled as success.
            Score::Rows(_) | Score::Cell(_) => {}
            Score::Exported => ok &= r >= 0.999,
        }
    }
    run.ok = ok;
    let write_secs = b.write_secs;
    earlier.insert(task.id.clone(), (kept, total));
    if task.recover {
        // Reversing it by hand: the person repeats the writes (and has to
        // remember what they were); editors' undo stacks are gone by now.
        run.undo_seconds = Some(write_secs.max(M + 4.0 * K) + M);
    }
    Ok(run)
}

struct Row3 {
    task: Task,
    base: Run,
    atrium: Vec<(Import, Run)>,
}

fn pct(x: f64) -> String {
    format!("{:.0}%", x * 100.0)
}

pub fn main(args: &[String]) -> Result<(), String> {
    if args.first().map(String::as_str) == Some("--qemu") {
        return qemu(&args[1..]);
    }
    let mut imports = vec![Import::V1, Import::V2, Import::Oracle];
    let mut latency = 3.0;
    let mut out = crate::root().join("bench/results.md");
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--import" => imports = it.next().ok_or("--import LIST")?.split(',').map(|s| Import::parse(s).ok_or(format!("unknown import {s}"))).collect::<Result<_, _>>()?,
            "--latency" => latency = it.next().and_then(|s| s.parse().ok()).ok_or("--latency SECS")?,
            "--out" => out = it.next().ok_or("--out PATH")?.into(),
            other => return Err(format!("unknown option {other}")),
        }
    }
    let media = crate::root().join("target/media");
    crate::corpus::build(&media)?;
    let truth = load_truth(&media)?;
    let trows = truth_rows(&truth, &media);
    let tasks = parse_tasks(&fs::read_to_string(crate::root().join("bench/tasks.txt")).map_err(|e| e.to_string())?)?;
    let oracle = oracle(&tasks);

    // Truth sets and the baseline are independent of how Atrium imported.
    let mut table: Vec<Row3> = Vec::new();
    let mut earlier = HashMap::new();
    for t in &tasks {
        let q = shell::query::parse(&t.truth).map_err(|e| format!("{}: truth: {e}", t.id))?;
        let want: HashSet<String> = shell::query::select(&q.query, &trows).iter().map(|r| r.prop("path").unwrap().to_string()).collect();
        let base = run_baseline(t, &trows, &want, &truth, &mut earlier)?;
        table.push(Row3 { task: t.clone(), base, atrium: Vec::new() });
    }
    let mut import_notes = Vec::new();
    for how in &imports {
        let imp = match sim::import(&media, *how, &truth) {
            Ok(i) => i,
            Err(e) => {
                import_notes.push(format!("- **{}**: not run ({e}).", how.name()));
                continue;
            }
        };
        import_notes.push(format!("- **{}**: {} files in {:.0} ms → {}.", how.name(), imp.files, imp.ms, imp.summary));
        let disk = imp.vault.into_device().0;
        for row in table.iter_mut() {
            let q = shell::query::parse(&row.task.truth).unwrap();
            let want: HashSet<String> = shell::query::select(&q.query, &trows).iter().map(|r| r.prop("path").unwrap().to_string()).collect();
            let (run, _) = run_atrium(&row.task, &disk, &want, &truth, latency, &oracle);
            row.atrium.push((*how, run));
        }
    }
    let mut report = render(&table, &imports, &import_notes, latency);
    report += &enrichment_estimate(&media);
    if let Some(dir) = out.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(&out, &report).map_err(|e| e.to_string())?;
    // A short console summary.
    println!("{}", report.lines().take_while(|l| !l.starts_with("## Per task")).collect::<Vec<_>>().join("\n"));
    println!("full report: {}", out.display());
    Ok(())
}

fn render(table: &[Row3], imports: &[Import], notes: &[String], latency: f64) -> String {
    let mut s = String::new();
    let n = table.len();
    let _ = writeln!(s, "# Benchmark results (generated by `cargo xtask bench`)\n");
    let _ = writeln!(s, "{n} tasks over the 500-file corpus. Read bench/README.md before quoting any number: Claude's part is an **oracle** (the program a competent model would write), so Atrium's scores are upper bounds; times are **KLM-GOMS estimates** with an **assumed** {latency:.1} s per model call.\n");
    let _ = writeln!(s, "Import strategies:\n{}\n", notes.join("\n"));
    let _ = writeln!(s, "## Summary\n");
    let _ = writeln!(s, "| | tasks done right | median time (s) | mean steps | mean keystrokes | model calls | Seal prompts | undo restores exactly |");
    let _ = writeln!(s, "|---|---|---|---|---|---|---|---|");
    let med = |mut xs: Vec<f64>| -> f64 {
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if xs.is_empty() { 0.0 } else { xs[xs.len() / 2] }
    };
    let summarize = |runs: Vec<&Run>| -> String {
        let ok = runs.iter().filter(|r| r.ok).count();
        let unsup = runs.iter().filter(|r| !r.supported).count();
        let sup: Vec<&&Run> = runs.iter().filter(|r| r.supported).collect();
        let undo: Vec<bool> = runs.iter().filter_map(|r| r.undo_exact).collect();
        format!(
            "{ok}/{} ({} unsupported) | {:.1} | {:.1} | {:.0} | {} | {} | {}",
            runs.len(),
            unsup,
            med(sup.iter().map(|r| r.seconds).collect()),
            sup.iter().map(|r| r.steps as f64).sum::<f64>() / sup.len().max(1) as f64,
            sup.iter().map(|r| r.keys as f64).sum::<f64>() / sup.len().max(1) as f64,
            sup.iter().map(|r| r.model_calls).sum::<usize>(),
            sup.iter().map(|r| r.seal_prompts).sum::<usize>(),
            if undo.is_empty() { String::from("n/a") } else { format!("{}/{}", undo.iter().filter(|x| **x).count(), undo.len()) }
        )
    };
    let _ = writeln!(s, "| Folder-and-apps baseline (modelled) | {} |", summarize(table.iter().map(|r| &r.base).collect()).replace("| 0 | 0 |", "| — | — |"));
    for how in imports {
        let runs: Vec<&Run> = table.iter().filter_map(|r| r.atrium.iter().find(|(h, _)| h == how).map(|(_, x)| x)).collect();
        if runs.is_empty() {
            continue;
        }
        let _ = writeln!(s, "| Atrium, {} | {} |", how.name(), summarize(runs));
    }
    for how in imports {
        let runs: Vec<&Run> = table.iter().filter_map(|r| r.atrium.iter().find(|(h, _)| h == how).map(|(_, x)| x)).filter(|x| x.supported).collect();
        if let Some(_) = runs.first() {
            let local = runs.iter().filter(|r| r.model_calls == 0).count();
            let _ = writeln!(s, "\nAtrium, {}: {local} of {} supported tasks were answered on the machine with no model call (Reflex, lenses, the editor, the timeline).", how.name(), runs.len());
            break;
        }
    }
    // By category.
    let _ = writeln!(s, "\n### Done right, by category\n");
    let mut cats: Vec<&str> = table.iter().map(|r| r.task.cat.as_str()).collect();
    cats.dedup();
    let mut header = String::from("| category | tasks | baseline |");
    for how in imports {
        header += &format!(" Atrium {} |", how.name().split(' ').next().unwrap_or(""));
    }
    let _ = writeln!(s, "{header}\n|{}", "---|".repeat(3 + imports.len()));
    for c in cats.iter().collect::<std::collections::BTreeSet<_>>() {
        let rows: Vec<&Row3> = table.iter().filter(|r| r.task.cat == **c).collect();
        let mut line = format!("| {c} | {} | {} |", rows.len(), rows.iter().filter(|r| r.base.ok).count());
        for how in imports {
            line += &format!(" {} |", rows.iter().filter(|r| r.atrium.iter().any(|(h, x)| h == how && x.ok)).count());
        }
        let _ = writeln!(s, "{line}");
    }
    // Context economy.
    let (to_model, rows_json): (usize, usize) = table
        .iter()
        .filter_map(|r| r.atrium.first())
        .fold((0, 0), |(a, b), (_, x)| (a + x.to_model, b + x.rows_json));
    let _ = writeln!(
        s,
        "\n### What went back to the model\n\nAcross all read programs (first import strategy), tool results totalled **{:.1} KB** of summaries; returning every selected row as JSON, as a conventional function-call API would, totals **{:.1} KB** ({:.0}× more).\n",
        to_model as f64 / 1024.0,
        rows_json as f64 / 1024.0,
        rows_json as f64 / to_model.max(1) as f64
    );
    let _ = writeln!(s, "### Latency sensitivity (median seconds, tasks both sides support)\n");
    let _ = writeln!(s, "| model latency per call | baseline | Atrium ({}) |\n|---|---|---|", imports.first().map_or("", |h| h.name()));
    for l in [1.0, latency, 6.0, 10.0] {
        let both: Vec<&Row3> = table.iter().filter(|r| r.atrium.first().is_some_and(|(_, x)| x.supported)).collect();
        let a = med(both.iter().map(|r| {
            let x = &r.atrium[0].1;
            x.seconds - x.model_calls as f64 * latency + x.model_calls as f64 * l
        }).collect());
        let b = med(both.iter().map(|r| r.base.seconds).collect());
        let _ = writeln!(s, "| {l:.1} s | {b:.1} | {a:.1} |");
    }
    let _ = writeln!(s, "\n## Per task\n");
    let mut header = String::from("| task | what the person says | baseline: ok, P/R, s, steps |");
    for how in imports {
        header += &format!(" {}: ok, P/R, s |", how.name().split(' ').next().unwrap_or(""));
    }
    let _ = writeln!(s, "{header}\n|{}", "---|".repeat(3 + imports.len()));
    let mark = |r: &Run| if !r.supported { "—" } else if r.ok { "✓" } else { "✗" };
    for r in table {
        let mut line = format!(
            "| {} {} | {} | {} {}/{} {:.0} {} |",
            r.task.id,
            r.task.cat,
            r.task.say,
            mark(&r.base),
            pct(r.base.precision),
            pct(r.base.recall),
            r.base.seconds,
            r.base.steps
        );
        for (_, x) in &r.atrium {
            if x.supported {
                let total = x.total_error.filter(|e| *e > 0.004).map(|e| format!(" (€{e:.2} off)")).unwrap_or_default();
                let undo = match x.undo_exact {
                    Some(true) => " ↺",
                    Some(false) => " ↺✗",
                    None => "",
                };
                line += &format!(" {} {}/{} {:.0}{total}{undo} |", mark(x), pct(x.precision), pct(x.recall), x.seconds);
            } else {
                line += &format!(" — {} |", x.note);
            }
        }
        let _ = writeln!(s, "{line}");
    }
    let notes: Vec<String> = table
        .iter()
        .flat_map(|r| r.atrium.iter().filter(|(_, x)| x.supported && !x.note.is_empty()).map(move |(h, x)| format!("- {} ({}): {}", r.task.id, h.name(), x.note)))
        .collect();
    if !notes.is_empty() {
        let _ = writeln!(s, "\nNotes:\n{}", notes.join("\n"));
    }
    let _ = writeln!(s, "\n↺ = undo restored the exact prior state. P/R = precision/recall against the ground truth.");
    s
}

/// What model-written enrichment of this corpus would send: the real request
/// bodies (lib/media::enrich), without sending them.
fn enrichment_estimate(media: &Path) -> String {
    let files = sim::walk(media);
    let (mut text_tokens, mut image_tokens, mut images, mut batches) = (0usize, 0usize, 0usize, 0usize);
    for chunk in files.chunks(20) {
        batches += 1;
        let contents: Vec<Vec<u8>> = chunk.iter().map(|(_, p)| fs::read(p).unwrap_or_default()).collect();
        let items: Vec<media::enrich::Item> = chunk
            .iter()
            .zip(&contents)
            .enumerate()
            .map(|(n, ((rel, _), c))| {
                let png = c.starts_with(&[0x89, b'P', b'N', b'G']);
                media::enrich::Item { n, path: rel, hint: "", text: if png { None } else { std::str::from_utf8(c).ok() }, image: None }
            })
            .collect();
        text_tokens += media::enrich::request_body(&items, media::enrich::MODEL).len() / 4;
        for c in &contents {
            if c.len() > 24 && c.starts_with(&[0x89, b'P', b'N', b'G']) {
                let w = u32::from_be_bytes(c[16..20].try_into().unwrap()) as usize;
                let h = u32::from_be_bytes(c[20..24].try_into().unwrap()) as usize;
                images += 1;
                image_tokens += (w * h / 750).max(1);
            }
        }
    }
    format!(
        "\n## Model enrichment: what it would cost (not run: no API key)\n\n\
         Built from the real request bodies (`lib/media::enrich`, {}), batches of 20: **{batches} calls**, \
         ~{text_tokens} input tokens of text plus ~{image_tokens} for {images} images (width×height/750 each), \
         and roughly 60 output tokens per file (~{} in all). Prices are not quoted here; multiply by the model's current rates.\n",
        media::enrich::MODEL,
        files.len() * 60
    )
}

/// One thing the person does in the QEMU run.
enum Input {
    Say(String),
    Chord,
    Edit(String),
    Scrub(usize),
}

/// `cargo xtask bench --qemu`: the same tasks, typed into Atrium running in
/// QEMU against the mock (or, later, the real model), checked line by line
/// against the simulator running the same inputs in the same order. A
/// mismatch means the simulator and the real servers have drifted apart.
pub fn qemu(args: &[String]) -> Result<(), String> {
    let media = crate::root().join("target/media");
    crate::corpus::build(&media)?;
    let truth = load_truth(&media)?;
    let tasks = parse_tasks(&fs::read_to_string(crate::root().join("bench/tasks.txt")).map_err(|e| e.to_string())?)?;

    // The simulator's expected lines, running the same inputs in sequence on
    // one Vault, exactly as the person would type them into Atrium.
    let imp = sim::import(&media, Import::V2, &truth)?;
    let mut v = imp.vault;
    let mut desk = Desk::open(&mut v)?;
    // The conductor sends a turn for "import" too; it only matters for learning.
    desk.begin_turn(&mut v, "import");
    desk.active().record(&mut v, sim::IMPORT_CAUSE, "person", "import 500 files", 500, 0).unwrap();
    let oracle = oracle(&tasks);
    let mut inputs: Vec<(String, Input, String)> = Vec::new(); // (task, what is typed, expected line)
    let mut exported: Vec<String> = Vec::new(); // what must be on the stick afterwards
    // The benchmark's today, in the machine too: skills, apps and Tasks see
    // the same dates as the simulator.
    {
        let clock = format!("/clock {TODAY}T12:00");
        let (out, _) = type_say(&mut desk, &mut v, &clock, &oracle);
        let l = out.as_ref().map_or(String::from("text"), |o| shell::result_line(o, &v.rows(None).unwrap()));
        inputs.push((String::from("clock"), Input::Say(clock), l));
    }
    let line = |out: &Outcome, v: &mut SimVault| shell::result_line(out, &v.rows(None).unwrap());
    for t in &tasks {
        let actions = pick(&t.variants, &mut v);
        // Claude's programs, Reflex, typed requests, the editor and the
        // timeline; tasks Atrium can't do are left to the simulator report.
        if actions.is_empty() || actions.iter().any(|a| matches!(a, Action::Unsupported(_))) {
            continue;
        }
        // Each input and the line it must produce, computed right away.
        let mut typed: Vec<(Input, String)> = Vec::new();
        let say = |desk: &mut Desk, v: &mut SimVault, text: &str, typed: &mut Vec<(Input, String)>, exported: &mut Vec<String>| {
            let (out, _) = type_say(desk, v, text, &oracle);
            let l = out.as_ref().map_or(String::from("text"), |o| line(o, v));
            typed.push((Input::Say(String::from(text)), l));
            if matches!(out, Some(Outcome::NeedsApproval { .. })) {
                let (out, copied) = approve(desk, v);
                exported.extend(copied);
                typed.push((Input::Chord, line(&out, v)));
            }
        };
        // Setups: the person types them as programs ("/do …").
        for s in &t.setup {
            say(&mut desk, &mut v, &format!("/do {s}"), &mut typed, &mut exported);
        }
        // Earlier turns Claude answered: typed, answered by the mock.
        for (phrase, _) in &t.learn {
            say(&mut desk, &mut v, phrase, &mut typed, &mut exported);
        }
        let mut said = false;
        for a in &actions {
            match a {
                // The task's request: whatever answers it (Reflex or Claude).
                Action::Program(_) | Action::Reflex | Action::Undo if !said => {
                    say(&mut desk, &mut v, &t.say, &mut typed, &mut exported);
                    said = true;
                }
                Action::Program(_) | Action::Reflex | Action::Undo => {}
                Action::Say(text) => say(&mut desk, &mut v, text, &mut typed, &mut exported),
                Action::Clock(t) => say(&mut desk, &mut v, &format!("/clock {t}"), &mut typed, &mut exported),
                Action::Edit(text) => {
                    let sh = desk.active();
                    sh.begin_edit(&mut v).map_err(|e| format!("{}: {e}", t.id))?;
                    for c in text.chars() {
                        sh.edit_key(shell::editor::Key::Char(c));
                    }
                    let out = sh.end_edit(&mut v, 1);
                    typed.push((Input::Edit(text.clone()), line(&out, &mut v)));
                }
                Action::Scrub(n) => {
                    desk.begin_turn(&mut v, "history");
                    let sh = desk.active();
                    sh.scrub_start();
                    sh.scrub_move(-(*n as i32));
                    let out = sh.scrub_act(&mut v, 1);
                    sh.scrub_end();
                    typed.push((Input::Scrub(*n), line(&out, &mut v)));
                }
                Action::Unsupported(_) => {}
            }
        }
        if t.recover {
            say(&mut desk, &mut v, "undo", &mut typed, &mut exported);
        }
        for (input, l) in typed {
            inputs.push((t.id.clone(), input, l));
        }
    }

    // --real: Claude itself instead of the mock (needs ANTHROPIC_API_KEY, and
    // --ca-file where an egress proxy re-terminates TLS). Then a mismatch is
    // the model choosing a different program than the oracle, not drift.
    let real = args.iter().any(|a| a == "--real");
    let mut run_args: Vec<String> = ["--media", "--fresh-vault", "--timeout", "1500", "--expect", "conductor: ready", "--expect", "attached (500 files)", "--type", "import", "--expect", "conductor: imported 500 files"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if real {
        run_args.extend(["--net".into(), "--api-key-env".into(), "ANTHROPIC_API_KEY".into()]);
    } else {
        run_args.push("--mock".into());
    }
    // --nvme: the Vault on an NVMe controller instead of virtio-blk.
    if args.iter().any(|a| a == "--nvme") {
        run_args.push("--nvme".into());
    }
    // --usb: keyboard and stick on QEMU's xHCI controller instead of virtio.
    if args.iter().any(|a| a == "--usb") {
        run_args.push("--usb".into());
    }
    // --nic MODEL: the network card under TLS (virtio or igb).
    let nic = args.iter().position(|a| a == "--nic").and_then(|i| args.get(i + 1)).cloned();
    if let Some(n) = &nic {
        run_args.extend(["--nic".into(), n.clone()]);
    }
    run_args.extend(args.iter().filter(|a| *a != "--real").cloned());
    for (_, input, _) in &inputs {
        match input {
            Input::Say(text) => run_args.extend(["--type".into(), text.clone()]),
            // Approval is the chord, never typed words.
            Input::Chord => run_args.push("--chord".into()),
            Input::Edit(text) => run_args.extend(["--key".into(), "tab".into(), "--keys".into(), text.clone(), "--key".into(), "esc".into()]),
            Input::Scrub(n) => {
                run_args.extend(["--type".into(), "history".into(), "--after".into(), "scrubbing the timeline".into()]);
                for _ in 0..*n {
                    run_args.extend(["--key".into(), "left".into()]);
                }
                run_args.extend(["--key".into(), "ret".into(), "--after".into(), "bench: result".into(), "--key".into(), "esc".into(), "--after".into(), "scrubbing done".into()]);
                continue;
            }
        }
        run_args.extend(["--after".into(), "bench: result".into()]);
    }
    let shot = crate::root().join("target/run/bench-qemu.png");
    run_args.extend(["--screenshot".into(), shot.display().to_string()]);
    crate::build()?;
    let t0 = Instant::now();
    let run = crate::run(&run_args);
    let secs = t0.elapsed().as_secs_f64();
    let serial = fs::read_to_string(crate::root().join("target/run/serial.log")).unwrap_or_default();
    let got: Vec<String> = serial.lines().filter_map(|l| l.split_once("bench: result ").map(|(_, r)| r.trim().to_string())).collect();

    // What actually reached the stick, read back by the host's mtools, and
    // whether fsck.fat finds the volume clean after Atrium wrote to it.
    let img = crate::root().join("target/media.img");
    let mut on_stick: Vec<String> = Vec::new();
    if let Ok(out) = std::process::Command::new("mdir").args(["-/", "-b", "-i"]).arg(&img).arg("::/Atrium export").env("MTOOLS_SKIP_CHECK", "1").env("LC_ALL", "C.UTF-8").output() {
        for l in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(p) = l.trim().strip_prefix("::/Atrium export/") {
                if !p.ends_with('/') {
                    on_stick.push(p.into());
                }
            }
        }
    }
    let fsck_ok = std::process::Command::new("fsck.fat").args(["-n"]).arg(&img).output().is_ok_and(|o| o.status.success());
    let want: HashSet<&str> = exported.iter().map(String::as_str).collect();
    let have: HashSet<&str> = on_stick.iter().map(String::as_str).collect();
    let stick_ok = !want.is_empty() && want.iter().all(|p| have.contains(p));

    let mut s = String::new();
    let agree = inputs.iter().zip(got.iter()).filter(|((_, _, want), got)| want == *got).count();
    let _ = writeln!(s, "# Benchmark in QEMU vs. the simulator (generated by `cargo xtask bench --qemu`)\n");
    let _ = writeln!(
        s,
        "Atrium booted in QEMU (TCG, no KVM) with the Vault on {} and the {} attached, imported it with mediad (v2 heuristics and duplicate detection, as shipped), then had {} inputs typed into the Prompt over QMP on a {}. Claude was {}, over our own TLS 1.3 on the {} network card. Each turn's result line was compared with the host simulator running the oracle programs on the same inputs in the same order{}.\n",
        if args.iter().any(|a| a == "--nvme") { "an NVMe controller" } else { "a virtio disk" },
        if args.iter().any(|a| a == "--hub") {
            "USB stick behind two hubs (xHCI, mass storage)"
        } else if args.iter().any(|a| a == "--usb") {
            "USB stick (xHCI, mass storage)"
        } else {
            "500-file stick"
        },
        inputs.len(),
        if args.windows(2).any(|w| w[0] == "--keyboard" && w[1] == "ps2") {
            "PS/2 keyboard (i8042)"
        } else if args.iter().any(|a| a == "--hub") {
            "USB keyboard behind a hub"
        } else if args.iter().any(|a| a == "--usb") {
            "USB keyboard"
        } else {
            "virtio keyboard"
        },
        if real { "the **real model** (claude-opus-5-5)" } else { "the **mock** Messages API playing the benchmark oracle (same programs as the simulator)" },
        if nic.as_deref() == Some("igb") { "Intel 82576 (igb)" } else { "virtio" },
        if real { ", so a mismatch means Claude chose a different program than the oracle (better or worse: check it against the truth)" } else { ", so a mismatch means the simulator and the real servers have drifted apart" }
    );
    let _ = writeln!(s, "**{agree} of {} results identical**; QEMU run {}, {secs:.0} s wall time.\n", inputs.len(), if run.is_ok() { "completed" } else { "did NOT complete" });
    let _ = writeln!(
        s,
        "**Export check:** the simulator expected {} files to reach the stick; the host's mtools found {} under `Atrium export/` ({}); fsck.fat {}.\n",
        want.len(),
        have.len(),
        if stick_ok { "every expected file is there" } else { "MISSING files" },
        if fsck_ok { "finds the volume clean" } else { "reports ERRORS" }
    );
    if let Err(e) = &run {
        let _ = writeln!(s, "Run error: `{e}`\n");
    }
    let _ = writeln!(s, "| task | typed or pressed | simulator | QEMU | |\n|---|---|---|---|---|");
    for (i, (id, input, want)) in inputs.iter().enumerate() {
        let g = got.get(i).map_or("(none)", String::as_str);
        let typed = match input {
            Input::Say(t) => t.replace('|', "\\|"),
            Input::Chord => String::from("Ctrl+Alt+Enter"),
            Input::Edit(t) => format!("Tab, “{t}”, Esc"),
            Input::Scrub(n) => format!("“history”, ← ×{n}, Enter, Esc"),
        };
        let _ = writeln!(s, "| {id} | {typed} | `{want}` | `{g}` | {} |", if g == want { "✓" } else { "✗" });
    }
    let out = crate::root().join("bench/qemu.md");
    fs::write(&out, &s).map_err(|e| e.to_string())?;
    println!("\n{agree}/{} QEMU results match the simulator; export on the stick: {} of {} files, fsck {}; report: {}", inputs.len(), have.len(), want.len(), if fsck_ok { "clean" } else { "ERRORS" }, out.display());
    run
}
