//! Claude's interface to the shell: two tools, a schema summary and the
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
Quote values with spaces: merchant = \"Café Lisboa\".";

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
After a tool call, answer in one short plain sentence. Today is {today}.\n\n{LANGUAGE}\n\nWhat the Vault holds (type (count): keys):\n{schema}"
    )
}

/// Runs a tool call. Returns the outcome (for the canvas and the journal).
pub fn run(shell: &mut Shell, store: &mut dyn Store, name: &str, input: &Value, time: u64) -> Outcome {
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
