//! Apps (M3.3): a kept view with actions. "Make me a habit tracker" becomes
//! an `app` object: a read program for the view (like a lens) and named
//! actions, each a form whose fields fill a write program or a Weft skill.
//! The person runs an action from the Prompt with no model call
//! ("habits log workout \"5 km run\""), and it is mediated like Claude's
//! changes: the app acts under the workstream's delegation, so a delete
//! still asks. Changing an app ("add a streak counter") is a new version
//! of the same object, so one undo puts the old app back.

use crate::change::{Changeset, Op};
use crate::{Outcome, Shell, Store, query};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub const APP_TYPE: &str = "app";

#[derive(Clone, Debug, PartialEq)]
pub struct Action {
    pub name: String,
    pub fields: Vec<String>,
    /// A write program with `{field}` and `{today}` slots, or a Weft skill
    /// (which reads fields with `arg("field")`).
    pub run: String,
}

impl Action {
    pub fn signature(&self) -> String {
        format!("{}({})", self.name, self.fields.join(", "))
    }
    pub fn is_skill(&self) -> bool {
        is_skill(&self.run)
    }
}

pub fn is_skill(src: &str) -> bool {
    src.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("//")).is_some_and(|l| l.starts_with("skill ") || l.starts_with("fn "))
}

fn is_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !s.starts_with(|c: char| c.is_ascii_digit())
}

/// `name(a, b): body` headers; a body runs to the next header.
fn header(line: &str) -> Option<(String, Vec<String>, &str)> {
    let (name, rest) = line.split_once('(')?;
    let (fields, body) = rest.split_once("):")?;
    if !is_name(name) {
        return None;
    }
    let fields: Vec<String> = fields.split(',').map(str::trim).filter(|f| !f.is_empty()).map(String::from).collect();
    fields.iter().all(|f| is_name(f)).then_some((name.into(), fields, body.trim_start()))
}

/// The `actions` property: one action per header line.
pub fn parse_actions(text: &str) -> Vec<Action> {
    let mut out: Vec<Action> = Vec::new();
    for line in text.lines() {
        match header(line) {
            Some((name, fields, body)) => out.push(Action { name, fields, run: body.into() }),
            None => {
                if let Some(a) = out.last_mut() {
                    a.run.push('\n');
                    a.run.push_str(line);
                }
            }
        }
    }
    for a in &mut out {
        a.run = String::from(a.run.trim_end());
    }
    out
}

pub fn format_actions(actions: &[Action]) -> String {
    actions.iter().map(|a| format!("{}: {}", a.signature(), a.run)).collect::<Vec<_>>().join("\n")
}

/// Quotes a value for the query language.
fn quote(v: &str) -> String {
    let mut s = String::from("\"");
    for c in v.chars() {
        if c == '"' || c == '\\' {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('"');
    s
}

/// Fills an action's slots: each value goes in quoted, so a value can't
/// change the program's shape.
pub fn bind(run: &str, values: &[(String, String)], today: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = run;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i..].find('}') else { return Err(String::from("an unclosed { in the action")) };
        let slot = &rest[i + 1..i + j];
        let v = if slot == "today" { today } else { values.iter().find(|(k, _)| k == slot).map(|(_, v)| v.as_str()).ok_or_else(|| format!("the action uses {{{slot}}}, which is not one of its fields"))? };
        out.push_str(&quote(v));
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Checks a whole app before it is saved.
pub fn validate(view: &str, actions: &[Action]) -> Result<(), String> {
    match query::parse(view) {
        Ok(p) if p.write.is_none() => {}
        Ok(_) => return Err(String::from("the view must be a read program")),
        Err(e) => return Err(format!("the view does not parse, {e}")),
    }
    let mut names: Vec<&str> = Vec::new();
    for a in actions {
        if !is_name(&a.name) || a.fields.iter().any(|f| !is_name(f) || f == "today") {
            return Err(format!("action “{}”: names are letters, digits and _ (and a field can't be called today)", a.name));
        }
        if names.contains(&a.name.as_str()) {
            return Err(format!("two actions are called {}", a.name));
        }
        names.push(&a.name);
        if a.is_skill() {
            weft::compile(&a.run).map_err(|e| format!("action {}: the skill does not compile: {}", a.name, crate::skill::explain(&a.run, &e)))?;
            continue;
        }
        let sample: Vec<(String, String)> = a.fields.iter().map(|f| (f.clone(), String::from("x"))).collect();
        let p = bind(&a.run, &sample, "2026-01-01").map_err(|e| format!("action {}: {e}", a.name))?;
        match query::parse_many(&p) {
            Ok(ps) if ps.iter().all(|p| p.write.is_some()) => {}
            Ok(_) => return Err(format!("action {}: an action changes things (create, update, append or delete)", a.name)),
            Err(e) => return Err(format!("action {}: the program does not parse, {e}", a.name)),
        }
        if ps_exports(&p) {
            return Err(format!("action {}: exports can't be app actions", a.name));
        }
    }
    Ok(())
}

fn ps_exports(p: &str) -> bool {
    query::parse_many(p).is_ok_and(|ps| ps.iter().any(|p| matches!(p.write, Some(query::Write::Export))))
}

/// Splits what the person typed after the action's name: `k=v` sets a
/// field; bare words fill the remaining fields in order, and the last field
/// takes the rest. Quotes group words.
pub fn parse_args(fields: &[String], text: &str) -> Result<Vec<(String, String)>, String> {
    let mut words: Vec<String> = Vec::new();
    let (mut cur, mut quoted, mut any) = (String::new(), false, false);
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    words.push(core::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        words.push(cur);
    }
    let mut out: Vec<(String, String)> = Vec::new();
    let mut bare: Vec<String> = Vec::new();
    for w in words {
        match w.split_once('=') {
            Some((k, v)) if fields.iter().any(|f| f == k) => out.push((k.into(), v.into())),
            _ => bare.push(w),
        }
    }
    let open: Vec<&String> = fields.iter().filter(|f| !out.iter().any(|(k, _)| k == *f)).collect();
    if bare.len() > open.len() && !open.is_empty() {
        let tail = bare.split_off(open.len() - 1).join(" ");
        bare.push(tail);
    }
    if bare.len() > open.len() {
        return Err(String::from("this action has no fields to fill"));
    }
    for (f, v) in open.iter().zip(bare) {
        out.push(((*f).clone(), v));
    }
    if let Some(f) = fields.iter().find(|f| !out.iter().any(|(k, _)| k == *f)) {
        return Err(format!("{f} is missing"));
    }
    Ok(out)
}

impl Shell {
    /// The apps in this workstream, as (id, version, title, view, actions).
    pub fn apps(&self, store: &mut dyn Store) -> Vec<(u64, u32, String, String, Vec<Action>)> {
        let ws = self.workstream.as_str();
        let mut out: Vec<_> = store
            .rows(Some(APP_TYPE))
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.prop("workstream").unwrap_or(crate::DEFAULT_WORKSTREAM) == ws)
            .map(|r| (r.id, r.version, r.get("title").unwrap_or_default(), String::from(r.prop("program").unwrap_or("")), parse_actions(r.prop("actions").unwrap_or(""))))
            .collect();
        out.sort_by(|a, b| a.2.cmp(&b.2));
        out
    }

    /// Makes an app, or changes the one with this title (a new version of
    /// the same object). Mediated like any other change from `agent`.
    pub fn save_app(&mut self, store: &mut dyn Store, title: &str, view: &str, actions: &[Action], agent: &str, time: u64) -> Outcome {
        let title = title.trim();
        if title.is_empty() {
            return Outcome::Error(String::from("an app needs a title"));
        }
        if let Err(e) = validate(view, actions) {
            return Outcome::Error(e);
        }
        let props = alloc::vec![
            (String::from("program"), String::from(view)),
            (String::from("actions"), format_actions(actions)),
            (String::from("pinned"), String::from("yes")),
        ];
        let names: Vec<String> = actions.iter().map(|a| a.name.clone()).collect();
        let existing = self.apps(store).into_iter().find(|a| a.2.eq_ignore_ascii_case(title));
        let (op, summary) = match existing {
            Some((id, version, t, ..)) => (Op::Set { id, version, props }, format!("change the app “{t}” (actions: {})", names.join(", "))),
            None => {
                let mut props = props;
                props.insert(0, (String::from("title"), String::from(title)));
                props.push((String::from("workstream"), self.workstream.clone()));
                (Op::Create { ty: APP_TYPE.into(), props, content: String::new() }, format!("make the app “{title}” (actions: {})", names.join(", ")))
            }
        };
        let rows = store.rows(Some(APP_TYPE)).unwrap_or_default();
        let cs = Changeset { program: format!("app {title}: {view}"), summary, ops: alloc::vec![op] };
        let out = self.decide(store, cs, &rows, agent, false, time);
        if matches!(out, Outcome::Applied { .. }) {
            // Show it first, as the person would expect after asking.
            let _ = self.open_lens(store, title);
        }
        out
    }

    /// "habits log workout \"5 km run\"": an app's action, typed into the
    /// Prompt. None if no app in this workstream starts the text.
    pub fn app_action(&mut self, store: &mut dyn Store, text: &str, time: u64) -> Option<Outcome> {
        let lower = text.trim().to_lowercase();
        let apps = self.apps(store);
        let (_, _, title, _, actions) = apps.into_iter().filter(|a| lower.starts_with(&a.2.to_lowercase()) && lower[a.2.len()..].starts_with(' ')).max_by_key(|a| a.2.len())?;
        let rest = text.trim()[title.len()..].trim_start();
        let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let Some(action) = actions.iter().find(|a| a.name.eq_ignore_ascii_case(name)) else {
            let all: Vec<String> = actions.iter().map(Action::signature).collect();
            return Some(Outcome::Error(format!("“{title}” has no action {name}; it has {}", all.join(", "))));
        };
        let values = match parse_args(&action.fields, args) {
            Ok(v) => v,
            Err(e) => return Some(Outcome::Error(format!("{title} {}: {e}", action.signature()))),
        };
        Some(self.run_action(store, &title, action, &values, time))
    }

    pub fn run_action(&mut self, store: &mut dyn Store, title: &str, action: &Action, values: &[(String, String)], time: u64) -> Outcome {
        let agent = format!("app {title}");
        let today = self.today.clone();
        if action.is_skill() {
            return self.run_skill_with(store, &action.run, &agent, &today, values, time);
        }
        match bind(&action.run, values, &today) {
            Ok(p) => self.run(store, &p, &agent, None, false, time),
            Err(e) => Outcome::Error(e),
        }
    }
}

/// The app tool's input: {title, view, actions: [{name, fields, run}]}.
pub fn actions_from_json(v: Option<&web::json::Value>) -> Result<Vec<Action>, String> {
    use web::json::Value;
    let Some(Value::Array(items)) = v else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for a in items {
        let name = a.str("name").ok_or("each action needs a name")?;
        let run = a.str("run").ok_or("each action needs run: a write program or a skill")?;
        let fields = match a.get("fields") {
            Some(Value::Array(fs)) => fs.iter().filter_map(|f| f.as_str()).map(|f| f.to_string()).collect(),
            _ => Vec::new(),
        };
        out.push(Action { name: name.into(), fields, run: run.into() });
    }
    Ok(out)
}
