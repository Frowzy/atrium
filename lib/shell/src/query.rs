//! The Vault query language: how Claude (and Reflex) reads and changes the
//! person's things. One small program per request; results go to the screen
//! as a view, and only a short summary goes back to the model.
//!
//! ```text
//! receipt where date in 2026-06..2026-08 sort amount desc | table date merchant amount | total amount
//! photo where path ~ Lisbon | grid
//! note where text ~ garden | open
//! update receipt where date in 2026-07-10..2026-07-19 and merchant ~ "lisboa|belém" set trip=Lisbon
//! create habit set name=workout, date=2026-12-01
//! append note where title = "Garden 4" "Water the tomatoes daily."
//! ```
//!
//! Grammar (keywords are lowercase; values are bare words or "quoted"):
//! ```text
//! program := write | query stages
//! write   := 'update' query 'set' assigns | 'delete' query
//!          | 'create' TYPE 'set' assigns ['content' VALUE] | 'append' query VALUE
//! query   := TYPE ['where' cond ('and' cond)*] ['sort' KEY ['asc'|'desc']] ['limit' N]
//! cond    := KEY op VALUE | KEY 'in' VALUE ['..' VALUE] | 'has' KEY | 'missing' KEY
//! op      := '=' | '!=' | '~' | '!~' | '<' | '<=' | '>' | '>='
//! stages  := ('|' stage)*
//! stage   := 'table' KEY+ | 'list' [KEY] | 'grid' | 'count' | 'total' KEY
//!          | 'group' KEY ['total' KEY] | 'open'
//! ```
//! TYPE is a type name (plurals accepted) or `*`. `~` is a case-insensitive
//! "contains", with `|` separating alternatives. `in` compares by prefix, so
//! `date in 2026-06..2026-08` covers all of June to August. Virtual keys:
//! `when` (date, taken, month or modified), `title`, `text`, `type`, `id`.

use crate::Row;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cmp::Ordering;

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Eq,
    Ne,
    Contains,
    NotContains,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cond {
    Cmp(String, Op, String),
    In(String, String, Option<String>),
    Has(String),
    Missing(String),
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Query {
    /// None means any type.
    pub ty: Option<String>,
    pub conds: Vec<Cond>,
    pub sort: Option<(String, bool)>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Stage {
    Table(Vec<String>),
    List(Option<String>),
    Grid,
    Count,
    Total(String),
    /// Per value of `key`: a count, and optionally a total and a streak
    /// (consecutive days, ending at the group's latest date).
    Group { key: String, total: Option<String>, streak: Option<String> },
    Open,
    /// Gives the model the items' contents (up to 20, excerpts): the
    /// deliberate path for per-item judgement. Everything else stays a summary.
    Read,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Write {
    Update(Vec<(String, String)>),
    Delete,
    Create(String, Vec<(String, String)>, Option<String>),
    Append(String),
    /// Copy the objects off this machine (to the attached USB stick).
    Export,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Program {
    pub query: Query,
    pub stages: Vec<Stage>,
    pub write: Option<Write>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParseError {
    pub at: usize,
    pub message: String,
}

impl core::fmt::Display for ParseError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "at character {}: {}", self.at, self.message)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word(String),
    Str(String),
    Sym(&'static str),
}

const SYMS: [&str; 12] = ["..", "!=", "!~", "<=", ">=", "=", "~", "<", ">", "|", ",", "*"];

fn lex(src: &str) -> Result<Vec<(usize, Tok)>, ParseError> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'"' {
            let start = i;
            let mut s = String::new();
            i += 1;
            loop {
                match b.get(i) {
                    None => return Err(ParseError { at: start, message: "unterminated quoted value".into() }),
                    Some(b'"') => break,
                    Some(b'\\') if i + 1 < b.len() => {
                        s.push(b[i + 1] as char);
                        i += 2;
                    }
                    Some(_) => {
                        let ch = src[i..].chars().next().unwrap();
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            i += 1;
            out.push((start, Tok::Str(s)));
            continue;
        }
        if let Some(sym) = SYMS.iter().find(|s| src[i..].starts_with(**s)) {
            out.push((i, Tok::Sym(sym)));
            i += sym.len();
            continue;
        }
        let start = i;
        while i < b.len() {
            let c = b[i];
            let word_char = !c.is_ascii() || c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':' | b'/' | b'@' | b'#' | b'+' | b'\'');
            if word_char || (c == b'.' && b.get(i + 1) != Some(&b'.')) {
                i += if c.is_ascii() { 1 } else { src[i..].chars().next().unwrap().len_utf8() };
            } else {
                break;
            }
        }
        if i == start {
            return Err(ParseError { at: i, message: format!("unexpected character '{}'", src[i..].chars().next().unwrap()) });
        }
        out.push((start, Tok::Word(src[start..i].to_string())));
    }
    Ok(out)
}

struct Parser {
    toks: Vec<(usize, Tok)>,
    pos: usize,
    len: usize,
}

const KEYWORDS: [&str; 25] = [
    "where", "and", "sort", "asc", "desc", "limit", "in", "has", "missing", "set", "content", "update", "delete", "create",
    "append", "table", "list", "grid", "count", "total", "group", "open", "read", "streak", "export",
];

impl Parser {
    fn at(&self) -> usize {
        self.toks.get(self.pos).map_or(self.len, |t| t.0)
    }
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos).map(|t| &t.1)
    }
    fn err<T>(&self, message: impl Into<String>) -> Result<T, ParseError> {
        Err(ParseError { at: self.at(), message: message.into() })
    }
    fn is_word(&self, w: &str) -> bool {
        matches!(self.peek(), Some(Tok::Word(x)) if x == w)
    }
    fn eat_word(&mut self, w: &str) -> bool {
        let yes = self.is_word(w);
        if yes {
            self.pos += 1;
        }
        yes
    }
    fn eat_sym(&mut self, s: &str) -> bool {
        let yes = matches!(self.peek(), Some(Tok::Sym(x)) if *x == s);
        if yes {
            self.pos += 1;
        }
        yes
    }
    fn key(&mut self, what: &str) -> Result<String, ParseError> {
        match self.peek() {
            Some(Tok::Word(w)) if !KEYWORDS.contains(&w.as_str()) => {
                let w = w.clone();
                self.pos += 1;
                Ok(w)
            }
            _ => self.err(format!("expected {what}")),
        }
    }
    fn value(&mut self) -> Result<String, ParseError> {
        match self.peek() {
            Some(Tok::Word(w)) => {
                let w = w.clone();
                self.pos += 1;
                Ok(w)
            }
            Some(Tok::Str(s)) => {
                let s = s.clone();
                self.pos += 1;
                Ok(s)
            }
            _ => self.err("expected a value (a word or \"quoted text\")"),
        }
    }

    fn query(&mut self) -> Result<Query, ParseError> {
        let mut q = Query::default();
        if !self.eat_sym("*") {
            let t = self.key("a type such as receipt, note or photo, or *")?;
            q.ty = Some(singular(&t));
        }
        if self.eat_word("where") {
            loop {
                q.conds.push(self.cond()?);
                if !self.eat_word("and") {
                    break;
                }
            }
        }
        if self.eat_word("sort") {
            let k = self.key("a key to sort by")?;
            let desc = self.eat_word("desc");
            if !desc {
                self.eat_word("asc");
            }
            q.sort = Some((k, desc));
        }
        if self.eat_word("limit") {
            let v = self.value()?;
            q.limit = Some(v.parse().map_err(|_| ParseError { at: self.at(), message: "limit must be a number".into() })?);
        }
        Ok(q)
    }

    fn cond(&mut self) -> Result<Cond, ParseError> {
        if self.eat_word("has") {
            return Ok(Cond::Has(self.key("a key")?));
        }
        if self.eat_word("missing") {
            return Ok(Cond::Missing(self.key("a key")?));
        }
        let k = self.key("a key such as date, merchant or text")?;
        if self.eat_word("in") {
            let lo = self.value()?;
            let hi = if self.eat_sym("..") { Some(self.value()?) } else { None };
            return Ok(Cond::In(k, lo, hi));
        }
        let op = match self.peek() {
            Some(Tok::Sym(s)) => match *s {
                "=" => Op::Eq,
                "!=" => Op::Ne,
                "~" => Op::Contains,
                "!~" => Op::NotContains,
                "<" => Op::Lt,
                "<=" => Op::Le,
                ">" => Op::Gt,
                ">=" => Op::Ge,
                _ => return self.err("expected an operator (= != ~ !~ < <= > >= in)"),
            },
            _ => return self.err("expected an operator (= != ~ !~ < <= > >= in)"),
        };
        self.pos += 1;
        Ok(Cond::Cmp(k, op, self.value()?))
    }

    fn assigns(&mut self) -> Result<Vec<(String, String)>, ParseError> {
        let mut out = Vec::new();
        loop {
            let k = self.key("a key to set")?;
            if !self.eat_sym("=") {
                return self.err("expected '=' after the key");
            }
            out.push((k, self.value()?));
            if !self.eat_sym(",") {
                break;
            }
        }
        Ok(out)
    }

    fn stage(&mut self) -> Result<Stage, ParseError> {
        let Some(Tok::Word(w)) = self.peek().cloned() else { return self.err("expected a view: table, list, grid, count, total, group, open or read") };
        self.pos += 1;
        Ok(match w.as_str() {
            "table" => {
                let mut cols = Vec::new();
                while let Some(Tok::Word(c)) = self.peek() {
                    if KEYWORDS.contains(&c.as_str()) {
                        break;
                    }
                    cols.push(c.clone());
                    self.pos += 1;
                }
                if cols.is_empty() {
                    return self.err("table needs at least one column");
                }
                Stage::Table(cols)
            }
            "list" => Stage::List(match self.peek() {
                Some(Tok::Word(k)) if !KEYWORDS.contains(&k.as_str()) => Some(self.key("a key")?),
                _ => None,
            }),
            "grid" => Stage::Grid,
            "count" => Stage::Count,
            "total" | "sum" => Stage::Total(self.key("a key to total")?),
            "group" => {
                let key = self.key("a key to group by")?;
                let (mut total, mut streak) = (None, None);
                loop {
                    if self.eat_word("total") {
                        total = Some(self.key("a key to total")?);
                    } else if self.eat_word("streak") {
                        streak = Some(self.key("a date key for the streak")?);
                    } else {
                        break;
                    }
                }
                Stage::Group { key, total, streak }
            }
            "open" => Stage::Open,
            "read" => Stage::Read,
            other => return Err(ParseError { at: self.at(), message: format!("unknown view '{other}'") }),
        })
    }
}

/// "receipts" → "receipt".
pub fn singular(t: &str) -> String {
    let t = t.to_lowercase();
    const ALREADY: [&str; 7] = ["lens", "news", "series", "status", "canvas", "bus", "gas"];
    if ALREADY.contains(&t.as_str()) || t.len() <= 3 {
        return t;
    }
    if t.ends_with("sses") || t.ends_with("ses") && ALREADY.contains(&&t[..t.len() - 2]) || t.ends_with("xes") {
        return t[..t.len() - 2].to_string(); // glasses, lenses, boxes
    }
    if t.ends_with('s') && !t.ends_with("ss") { t[..t.len() - 1].to_string() } else { t }
}

pub fn parse(src: &str) -> Result<Program, ParseError> {
    let toks = lex(src)?;
    let mut p = Parser { toks, pos: 0, len: src.len() };
    let write_kw = ["update", "delete", "create", "append", "export"].into_iter().find(|w| p.is_word(w));
    let (query, write) = match write_kw {
        Some("update") => {
            p.pos += 1;
            let q = p.query()?;
            if !p.eat_word("set") {
                return p.err("expected 'set' after the query");
            }
            (q, Some(Write::Update(p.assigns()?)))
        }
        Some("delete") => {
            p.pos += 1;
            (p.query()?, Some(Write::Delete))
        }
        Some("export") => {
            p.pos += 1;
            (p.query()?, Some(Write::Export))
        }
        Some("create") => {
            p.pos += 1;
            let ty = singular(&p.key("a type to create")?);
            if !p.eat_word("set") {
                return p.err("expected 'set' after the type");
            }
            let props = p.assigns()?;
            let content = if p.eat_word("content") { Some(p.value()?) } else { None };
            (Query { ty: Some(ty.clone()), ..Default::default() }, Some(Write::Create(ty, props, content)))
        }
        Some(_) => {
            p.pos += 1;
            let q = p.query()?;
            (q, Some(Write::Append(p.value()?)))
        }
        None => (p.query()?, None),
    };
    let mut stages = Vec::new();
    while p.eat_sym("|") {
        stages.push(p.stage()?);
    }
    if p.pos < p.toks.len() {
        return p.err("unexpected text here (conditions are joined with 'and'; views come after '|')");
    }
    if write.is_some() && !stages.is_empty() {
        return p.err("a change cannot also have a view");
    }
    Ok(Program { query, stages, write })
}

/// Splits a program into statements at top-level `;` (not inside quotes)
/// and parses each. More than one statement is allowed only for changes,
/// which then become one changeset: one approval, one undo.
pub fn parse_many(src: &str) -> Result<Vec<Program>, ParseError> {
    let mut parts = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (i, c) in src.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ';' if !quoted => {
                parts.push((start, &src[start..i]));
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push((start, &src[start..]));
    let parts: Vec<(usize, &str)> = parts.into_iter().filter(|(_, p)| !p.trim().is_empty()).collect();
    let mut out = Vec::new();
    for (at, part) in &parts {
        let p = parse(part).map_err(|e| ParseError { at: e.at + at, message: e.message })?;
        if parts.len() > 1 && p.write.is_none() {
            return Err(ParseError { at: *at, message: "only changes can be combined with ';' (one read per call)".into() });
        }
        out.push(p);
    }
    if out.is_empty() {
        return Err(ParseError { at: 0, message: "empty program".into() });
    }
    Ok(out)
}

/// Days since 1970 for "YYYY-MM-DD".
pub fn day_number(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (s[..4].parse().ok()?, s[5..7].parse().ok()?, s[8..10].parse().ok()?);
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    Some(era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468)
}

/// Parses "12.40", "-3", "1200.5" into hundredths.
pub fn decimal(s: &str) -> Option<i64> {
    let s = s.trim();
    let (neg, s) = s.strip_prefix('-').map_or((false, s), |r| (true, r));
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if int.is_empty() || !int.bytes().all(|b| b.is_ascii_digit()) || frac.len() > 2 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut n: i64 = int.parse().ok()?;
    n = n * 100 + if frac.is_empty() { 0 } else { frac.parse::<i64>().ok()? * if frac.len() == 1 { 10 } else { 1 } };
    Some(if neg { -n } else { n })
}

pub fn format_decimal(n: i64) -> String {
    let sign = if n < 0 { "-" } else { "" };
    let n = n.abs();
    format!("{sign}{}.{:02}", n / 100, n % 100)
}

/// Compares two values: numerically if both are numbers, otherwise as text.
pub fn compare(a: &str, b: &str) -> Ordering {
    match (decimal(a), decimal(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        _ => a.to_lowercase().cmp(&b.to_lowercase()),
    }
}

fn contains(hay: &str, needles: &str) -> bool {
    let hay = hay.to_lowercase();
    needles.split('|').map(str::trim).filter(|n| !n.is_empty()).any(|n| hay.contains(&n.to_lowercase()))
}

fn cond_matches(row: &Row, c: &Cond) -> bool {
    match c {
        Cond::Has(k) => row.get(k).is_some(),
        Cond::Missing(k) => row.get(k).is_none(),
        Cond::In(k, lo, hi) => {
            let Some(v) = row.get(k) else { return false };
            match hi {
                None => v.to_lowercase().starts_with(&lo.to_lowercase()),
                Some(hi) => {
                    let head: String = v.chars().take(hi.chars().count()).collect();
                    compare(&v, lo) != Ordering::Less && compare(&head, hi) != Ordering::Greater
                }
            }
        }
        Cond::Cmp(k, op, want) => {
            let v = row.get(k);
            match op {
                Op::Ne => v.is_none_or(|v| !v.eq_ignore_ascii_case(want)),
                Op::NotContains => v.is_none_or(|v| !contains(&v, want)),
                _ => {
                    let Some(v) = v else { return false };
                    match op {
                        Op::Eq => compare(&v, want) == Ordering::Equal,
                        Op::Contains => contains(&v, want),
                        Op::Lt => compare(&v, want) == Ordering::Less,
                        Op::Le => compare(&v, want) != Ordering::Greater,
                        Op::Gt => compare(&v, want) == Ordering::Greater,
                        Op::Ge => compare(&v, want) != Ordering::Less,
                        Op::Ne | Op::NotContains => unreachable!(),
                    }
                }
            }
        }
    }
}

/// Runs the query part of a program over rows, returning the matches in order.
pub fn select<'a>(q: &Query, rows: &'a [Row]) -> Vec<&'a Row> {
    let mut hits: Vec<&Row> = rows
        .iter()
        .filter(|r| q.ty.as_ref().is_none_or(|t| &r.ty == t))
        .filter(|r| q.conds.iter().all(|c| cond_matches(r, c)))
        .collect();
    match &q.sort {
        Some((k, desc)) => {
            let key = |r: &Row| r.get(k).unwrap_or_default();
            hits.sort_by(|a, b| {
                let o = compare(&key(a), &key(b));
                if *desc { o.reverse() } else { o }
            });
        }
        // No order asked for: most recent first, then by title, so "open my
        // note about X" opens the latest one, the same way everywhere.
        None => hits.sort_by(|a, b| {
            let (wa, wb) = (a.get("when").unwrap_or_default(), b.get("when").unwrap_or_default());
            wb.cmp(&wa).then_with(|| a.get("title").cmp(&b.get("title")))
        }),
    }
    if let Some(n) = q.limit {
        hits.truncate(n);
    }
    hits
}

/// A boxed predicate, for callers that filter their own data.
pub fn predicate(q: &Query) -> Box<dyn Fn(&Row) -> bool + '_> {
    Box::new(move |r| q.ty.as_ref().is_none_or(|t| &r.ty == t) && q.conds.iter().all(|c| cond_matches(r, c)))
}
