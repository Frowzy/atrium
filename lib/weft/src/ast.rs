//! The syntax tree.

use crate::Pos;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq)]
pub enum Type {
    Num,
    Text,
    Bool,
    /// A Vault object (a read-only snapshot).
    Obj,
    /// Properties for `create`: text keys, scalar values.
    Props,
    List(Box<Type>),
    /// Keyed by text; `keys(m)` lists keys in sorted order.
    Map(Box<Type>),
    /// Capabilities, given to the skill by the OS, only as skill parameters.
    Read(String),
    Change(String),
    Void,
}

impl Type {
    pub fn name(&self) -> String {
        match self {
            Type::Num => "num".into(),
            Type::Text => "text".into(),
            Type::Bool => "bool".into(),
            Type::Obj => "obj".into(),
            Type::Props => "props".into(),
            Type::List(t) => alloc::format!("[{}]", t.name()),
            Type::Map(t) => alloc::format!("map<{}>", t.name()),
            Type::Read(t) => alloc::format!("Read<{t}>"),
            Type::Change(t) => alloc::format!("Change<{t}>"),
            Type::Void => "nothing".into(),
        }
    }
    pub fn is_scalar(&self) -> bool {
        matches!(self, Type::Num | Type::Text | Type::Bool)
    }
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub pos: Pos,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Num(i64),
    Str(String),
    Bool(bool),
    Var(String),
    List(Vec<Expr>),
    Props(Vec<(String, Expr)>),
    /// A function call: a builtin or one of the program's `fn`s.
    Call(String, Vec<Expr>),
    /// `x.name(args)`.
    Method(Box<Expr>, String, Vec<Expr>),
    /// `x.name`: an object's property (text) or `id`/`type`.
    Field(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Unary(&'static str, Box<Expr>),
    Binary(&'static str, Box<Expr>, Box<Expr>),
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Let { name: String, ty: Option<Type>, value: Expr, pos: Pos },
    /// `name = v`, `name[i] = v`.
    Assign { name: String, index: Option<Expr>, value: Expr, pos: Pos },
    Expr(Expr),
    If { cond: Expr, then: Vec<Stmt>, otherwise: Vec<Stmt> },
    For { var: String, iter: Expr, body: Vec<Stmt>, pos: Pos },
    While { cond: Expr, body: Vec<Stmt> },
    Break(Pos),
    Continue(Pos),
    Return(Option<Expr>, Pos),
}

#[derive(Clone, Debug)]
pub struct Func {
    pub name: String,
    pub params: Vec<(String, Type)>,
    pub ret: Type,
    pub body: Vec<Stmt>,
    pub pos: Pos,
    /// The entry point: `skill name(...)`.
    pub skill: bool,
}

#[derive(Clone, Debug)]
pub struct Program {
    pub funcs: Vec<Func>,
}

impl Program {
    pub fn skill(&self) -> &Func {
        self.funcs.iter().find(|f| f.skill).expect("checked: one skill")
    }
    pub fn func(&self, name: &str) -> Option<&Func> {
        self.funcs.iter().find(|f| f.name == name)
    }
}
