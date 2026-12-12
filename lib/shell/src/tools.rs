//! Claude's interface to the shell: five tools, a schema summary and the
//! system prompt that teaches the query language.

use crate::{Outcome, Row, Shell, Store};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use web::json::Value;

pub const LANGUAGE: &str = "\
Programs (one per tool call):
  <type> [where <cond> and <cond> ...] [sort <key> [desc]] [limit N] [| <view>]...
  update <query> set k=v[, k=v]   |   delete <query>
  create <type> set k=v[, k=v] [content \"text\"]   |   append <query> \"text\"
  Several changes separated by ; are applied (and undone) together as one change.
  export <query>: copy objects to the attached USB stick. Always needs the person's approval; can't be undone.
Types are names like receipt, note, photo (plurals ok) or * for any type.
Conditions: key = v, != v, ~ v (contains, case-insensitive, alternatives with |), !~ v, < <= > >= v,
  key in A..B (inclusive, by prefix: date in 2026-06..2026-08 is June to August), key in 2026-07, has key, missing key.
Virtual keys: when (the date of anything), title, text (title and start of content), type, id.
Views: table k1 k2 ... | list [k] | grid | count | total k | group k [total k] [streak datekey] | open | read.
  e.g. receipt where when in 2026-06..2026-08 sort date | table date merchant amount | total amount
  Results go to the person's screen and you get a summary. Only `| read` gives you the items' contents
  (up to 20, excerpts): use it when you must judge items one by one, then change them with ; statements.
Lenses: views the person kept (type lens: title, program, pinned). Change one with
  update lens where title = \"...\" set program=\"...\" and it updates on their screen.
Quote values with spaces: merchant = \"Café Lisboa\".
Apps (app_save): a kept view plus actions, for things the person will do again (\"make me a habit tracker\").
  An action is a form: fields the person fills in, and a write program with {field} and {today} slots
  (create habit set name={name}, date={today}, detail={detail}), or a Weft skill reading arg(\"field\").
  The person runs it by typing the app's title, the action and the values: habits log workout \"5 km run\".
  To change an app, read it (app where title = Habits | table title program actions), then app_save it again.
Tasks (task_schedule): work that repeats on a schedule and runs on the machine without you, e.g. every monday 09:00:
  update receipt where merchant ~ taxi and date in {from}..{to} set category=transport
  ({from}..{to} are the whole days of the period that just ended: last week, or yesterday; {today} is today.)
  The person approves a new or changed task in the Seal. List them with task | table title every status;
  pause or stop one with update task where title = \"...\" set status=paused (or cancelled).";

/// Weft, for what the query language can't say: logic per item, arithmetic,
/// parsing text into objects. Kept short: it lives in the cached prompt.
pub const WEFT: &str = "\
Skills (run_skill): small programs in Weft, for what a query can't say (arithmetic per item, parsing
text into objects, rules that compare items). One `skill`, plus optional `fn` helpers:
  skill name(notes: Read<note>, out: Change<habit>) -> num { ... }
Parameters are capabilities, and the only way in: Read<T> has .all() and .find(\"<read query of type T>\");
  Change<T> has .create({k: v, ...}[, content]), .set(obj, \"key\", value), .append(obj, \"text\"), .delete(obj).
  Change<T> does not read: declare Read<T> too to change existing objects.
Types: num (exact decimal, 6 places), text, bool, obj, props {k: v}, [T], map<T>.
Objects: o.key is a property as text (\"\" if missing), o.id, o.type, o.has(\"k\"), o.content() (its text).
Statements: let x = e | let xs: [text] = [] | x = e | xs[i] = e | xs.push(e) | if c { } else if c { } else { }
  | for x in list { } (a map gives its keys, sorted) | while c { } | break | continue | return e.
  Newlines end statements. Values are copied on assignment.
Operators: + - * / % (text + text joins), == != < <= > >=, and or not.
Builtins: len text num is_num round(n[, places]) abs floor min max sum lines words split join trim lower upper
  contains starts_with ends_with replace slice(x, start, end) range(a, b) sort reverse keys has(map, k)
  map() (needs a type: let m: map<num> = map()) today is_date date_add(d, days) days_between(a, b) weekday(d).
num(t) reads \"12,50\", \"€3.20\". Dates are \"YYYY-MM-DD\" text.
Everything the skill changes is one change: the person can undo it in one step. Its return value is
shown to the person and to you. Errors come back with the line and a hint: fix and run again.";

pub fn tool_defs() -> Value {
    let prop = |desc: &str| Value::obj(vec![("type", "string".into()), ("description", desc.into())]);
    let schema = |props: Vec<(&str, Value)>, required: Vec<&str>| {
        Value::obj(vec![
            ("type", "object".into()),
            ("properties", Value::obj(props)),
            ("required", Value::Array(required.into_iter().map(Value::from).collect())),
            ("additionalProperties", Value::Bool(false)),
        ])
    };
    Value::Array(vec![
        Value::obj(vec![
            ("name", "vault_query".into()),
            (
                "description",
                "Read the person's things and show the result on their screen as a view (table, list, grid, number or an opened \
                 object). You get back only a summary: the person sees the full result. Use one program per call."
                    .into(),
            ),
            ("input_schema", schema(vec![("program", prop("A read program in the Vault query language")), ("title", prop("A short title for the view"))], vec!["program"])),
        ]),
        Value::obj(vec![
            ("name", "vault_change".into()),
            (
                "description",
                "Propose a change to the person's things (update, delete, create or append). The OS checks it against what the \
                 person has delegated, applies it as one undoable step, or asks the person in the Seal."
                    .into(),
            ),
            ("input_schema", schema(vec![("program", prop("A write program in the Vault query language"))], vec!["program"])),
        ]),
        Value::obj(vec![
            ("name", "app_save".into()),
            (
                "description",
                "Make an app, or change the one with this title: a kept view plus actions the person runs from the Prompt \
                 without you. Saved as one undoable change; changing an app keeps its old version."
                    .into(),
            ),
            (
                "input_schema",
                schema(
                    vec![
                        ("title", prop("A short name; the person types it to run an action, e.g. Habits")),
                        ("view", prop("A read program in the Vault query language: what the app shows")),
                        (
                            "actions",
                            Value::obj(vec![
                                ("type", "array".into()),
                                (
                                    "items",
                                    schema(
                                        vec![
                                            ("name", prop("One word, e.g. log")),
                                            ("fields", Value::obj(vec![("type", "array".into()), ("items", Value::obj(vec![("type", "string".into())]))])),
                                            ("run", prop("A write program with {field} and {today} slots, or a Weft skill that reads arg(\"field\")")),
                                        ],
                                        vec!["name", "fields", "run"],
                                    ),
                                ),
                            ]),
                        ),
                    ],
                    vec!["title", "view", "actions"],
                ),
            ),
        ]),
        Value::obj(vec![
            ("name", "task_schedule".into()),
            (
                "description",
                "Schedule work that runs on the machine without you or the person: a write program (or a Weft skill) on a \
                 schedule, with a budget of changes per run. The person approves it in the Seal first. Changing a task \
                 with the same title needs approval again; to pause or stop one, update task ... set status=paused (or cancelled)."
                    .into(),
            ),
            (
                "input_schema",
                schema(
                    vec![
                        ("title", prop("A short name, e.g. File taxi receipts")),
                        ("every", prop("When: \"monday 09:00\" (weekly) or \"day 07:30\" (daily), UTC")),
                        ("run", prop("A write program with {today} and {from}..{to} (the days of the period that just ended), or a Weft skill")),
                        ("max_changes", Value::obj(vec![("type", "integer".into()), ("description", "How many things one run may change before it waits for the person".into())])),
                    ],
                    vec!["title", "every", "run", "max_changes"],
                ),
            ),
        ]),
        Value::obj(vec![
            ("name", "run_skill".into()),
            (
                "description",
                "Run a Weft skill: a small program for logic the query language can't express. It reads and changes only \
                 the types its parameters name. Its changes are applied as one undoable step, or the person is asked in the Seal."
                    .into(),
            ),
            ("input_schema", schema(vec![("source", prop("The Weft source of one skill"))], vec!["source"])),
        ]),
    ])
}

/// "receipt (220): amount, currency, date, merchant, …" for each type.
pub fn schema(rows: &[Row]) -> String {
    let mut types: BTreeMap<&str, (usize, Vec<&str>)> = BTreeMap::new();
    for r in rows {
        let e = types.entry(r.ty.as_str()).or_default();
        e.0 += 1;
        for (k, _) in &r.props {
            if !e.1.contains(&k.as_str()) {
                e.1.push(k);
            }
        }
    }
    let mut out = String::new();
    for (t, (n, mut keys)) in types {
        keys.sort();
        out += &format!("{t} ({n}): {}\n", keys.join(", "));
    }
    out
}

pub fn system_prompt(schema: &str, today: &str) -> String {
    format!(
        "You are Claude, the shell of Atrium, a Claude-first operating system. The person has no files or folders: \
their things live in the Vault, and you reach them with two tools that take programs in a small query language. \
Results appear on the person's screen as views; you only get a summary, so don't repeat the data back. \
After a tool call, answer in one short plain sentence. Today is {today}.\n\n{LANGUAGE}\n\n{WEFT}\n\nWhat the Vault holds (type (count): keys):\n{schema}"
    )
}

/// Runs a tool call. Returns the outcome (for the canvas and the journal).
pub fn run(shell: &mut Shell, store: &mut dyn Store, name: &str, input: &Value, time: u64) -> Outcome {
    if name == "app_save" {
        let (Some(title), Some(view)) = (input.str("title"), input.str("view")) else { return Outcome::Error(String::from("app_save needs a title and a view")) };
        return match crate::app::actions_from_json(input.get("actions")) {
            Ok(actions) => shell.save_app(store, title, view, &actions, "claude", time),
            Err(e) => Outcome::Error(String::from(e)),
        };
    }
    if name == "task_schedule" {
        let (Some(title), Some(every), Some(run)) = (input.str("title"), input.str("every"), input.str("run")) else {
            return Outcome::Error(String::from("task_schedule needs title, every, run and max_changes"));
        };
        let max = input.get("max_changes").and_then(|v| v.as_i64()).map_or(20, |m| m.max(0) as usize);
        return shell.save_task(store, title, every, run, max, "claude", time);
    }
    if name == "run_skill" {
        let Some(src) = input.str("source") else { return Outcome::Error(String::from("missing \"source\"")) };
        let today = shell.today.clone();
        return shell.run_skill(store, src, "claude", &today, time);
    }
    let Some(program) = input.str("program") else { return Outcome::Error(String::from("missing \"program\"")) };
    let is_write = match crate::query::parse_many(program) {
        Ok(p) => p[0].write.is_some(),
        Err(e) => return Outcome::Error(format!("the program does not parse, {e}")),
    };
    match (name, is_write) {
        ("vault_query", true) => Outcome::Error(String::from("vault_query only reads; use vault_change to change things")),
        ("vault_change", false) => Outcome::Error(String::from("vault_change needs a write program (update, delete, create or append)")),
        ("vault_query" | "vault_change", _) => shell.run(store, program, "claude", input.str("title"), false, time),
        (other, _) => Outcome::Error(format!("unknown tool {other}")),
    }
}
