//! Weft: the language Claude writes skills in (DESIGN.md §5.9). A skill is
//! a small program the OS checks, runs with exactly the capabilities its
//! parameters name, meters with fuel, and turns into one changeset that
//! goes through the broker like any other change.
//!
//! ```text
//! // Turn workout logs in notes into habit entries.
//! skill workout_logs(notes: Read<note>, out: Change<habit>) -> num {
//!     let n = 0
//!     for note in notes.find("note where text ~ \"workout log\"") {
//!         for line in lines(note.content()) {
//!             let w = words(line)
//!             if len(w) == 4 and is_date(w[0]) and w[3] == "km" {
//!                 out.create({name: "workout", date: w[0], detail: w[1] + " " + w[2] + " km", km: w[2]})
//!                 n = n + 1
//!             }
//!         }
//!     }
//!     return n
//! }
//! ```
//!
//! This crate is the reference: lexer, parser, type checker and a
//! tree-walking interpreter, the meaning of the language; `native` compiles
//! to x86-64 and is tested against it.
#![no_std]

extern crate alloc;

pub mod ast;
mod check;
pub mod date;
mod lex;
#[cfg(target_arch = "x86_64")]
pub mod native;
pub mod num;
mod parse;
mod run;
pub mod wire;
#[cfg(test)]
mod tests;

pub use ast::Program;
pub use run::Value;

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pos {
    pub line: u32,
    pub col: u32,
}

/// An error at a place, structured for Claude's fix loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub pos: Pos,
    /// syntax, type, number, runtime, fuel, memory, query or capability.
    pub code: &'static str,
    pub msg: String,
    pub hint: String,
}

impl Error {
    pub fn new(pos: Pos, code: &'static str, msg: &str, hint: &str) -> Error {
        Error { pos, code, msg: msg.into(), hint: hint.into() }
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "line {}, column {}: {} error: {}", self.pos.line, self.pos.col, self.code, self.msg)?;
        if !self.hint.is_empty() {
            write!(f, " ({})", self.hint)?;
        }
        Ok(())
    }
}

/// A Vault object as a skill sees it: a snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct Obj {
    pub id: u64,
    pub version: u32,
    pub ty: String,
    pub props: Vec<(String, String)>,
}

/// What a skill asked to change. The OS turns these into one changeset.
#[derive(Clone, Debug, PartialEq)]
pub enum Write {
    Set { id: u64, version: u32, ty: String, key: String, value: String },
    Create { ty: String, props: Vec<(String, String)>, content: String },
    Delete { id: u64, version: u32, ty: String },
    Append { id: u64, version: u32, ty: String, text: String },
}

/// The world a skill runs in: the Vault through its capabilities.
pub trait Host {
    /// Objects of type `ty` selected by a read program in the query
    /// language (empty: all of them). The host refuses other types.
    fn find(&mut self, ty: &str, program: &str) -> Result<Vec<Obj>, String>;
    fn content(&mut self, id: u64) -> Result<String, String>;
    /// "YYYY-MM-DD", fixed for the whole run.
    fn today(&self) -> String;
    /// A field the person filled in, when the skill runs as an app's action.
    fn arg(&self, _name: &str) -> Option<String> {
        None
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Steps (roughly one per expression evaluated).
    pub fuel: u64,
    /// Bytes of text and list built, in total.
    pub alloc: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { fuel: 20_000_000, alloc: 64 << 20 }
    }
}

/// A checked program and what it needs.
pub struct Skill {
    pub prog: Program,
    /// Each expression's type (see check::Types), for the native compiler.
    pub(crate) types: check::Types,
}

impl Skill {
    pub fn name(&self) -> &str {
        &self.prog.skill().name
    }
    /// The Vault types it reads and changes, from its parameters.
    pub fn reads(&self) -> Vec<&str> {
        self.prog.skill().params.iter().filter_map(|(_, t)| if let ast::Type::Read(ty) = t { Some(ty.as_str()) } else { None }).collect()
    }
    pub fn changes(&self) -> Vec<&str> {
        self.prog.skill().params.iter().filter_map(|(_, t)| if let ast::Type::Change(ty) = t { Some(ty.as_str()) } else { None }).collect()
    }
}

/// Parses and type-checks.
pub fn compile(src: &str) -> Result<Skill, Error> {
    let prog = parse::parse(lex::lex(src)?)?;
    let types = check::check(&prog)?;
    Ok(Skill { prog, types })
}

/// What a run produced.
#[derive(Debug)]
pub struct Outcome {
    /// The skill's return value, if any.
    pub value: Value,
    pub writes: Vec<Write>,
    pub read: Vec<u64>,
    pub fuel_used: u64,
}

pub fn run(skill: &Skill, host: &mut dyn Host, limits: Limits) -> Result<Outcome, Error> {
    let mut m = run::Machine::new(&skill.prog, host, limits);
    let value = m.run_skill()?;
    Ok(Outcome { value, writes: m.writes, read: m.read, fuel_used: m.fuel_used })
}
