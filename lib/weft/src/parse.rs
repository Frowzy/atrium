//! A recursive-descent parser. Statements need no separators; `(` and `[`
//! continue an expression only on the same line, so a new line starting with
//! `(` or `[` is a new statement.

use crate::ast::*;
use crate::lex::{Tok, Token};
use crate::{Error, Pos};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

const KEYWORDS: [&str; 16] = ["skill", "fn", "let", "if", "else", "for", "in", "while", "break", "continue", "return", "and", "or", "not", "true", "false"];

struct P {
    toks: Vec<Token>,
    at: usize,
}

fn err(pos: Pos, msg: &str, hint: &str) -> Error {
    Error::new(pos, "syntax", msg, hint)
}

fn describe(t: &Tok) -> String {
    match t {
        Tok::Ident(s) => alloc::format!("'{s}'"),
        Tok::Num(n) => crate::num::format(*n),
        Tok::Str(s) => alloc::format!("\"{s}\""),
        Tok::P(p) => alloc::format!("'{p}'"),
        Tok::Eof => "the end".into(),
    }
}

impl P {
    fn peek(&self) -> &Tok {
        &self.toks[self.at].tok
    }
    fn pos(&self) -> Pos {
        self.toks[self.at].pos
    }
    fn prev_line(&self) -> u32 {
        if self.at == 0 { 0 } else { self.toks[self.at - 1].pos.line }
    }
    fn next(&mut self) -> Tok {
        let t = self.toks[self.at].tok.clone();
        if self.at + 1 < self.toks.len() {
            self.at += 1;
        }
        t
    }
    fn is(&self, p: &str) -> bool {
        matches!(self.peek(), Tok::P(q) if *q == p)
    }
    fn is_kw(&self, k: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s == k)
    }
    fn eat(&mut self, p: &str) -> bool {
        if self.is(p) {
            self.next();
            true
        } else {
            false
        }
    }
    fn eat_kw(&mut self, k: &str) -> bool {
        if self.is_kw(k) {
            self.next();
            true
        } else {
            false
        }
    }
    fn expect(&mut self, p: &str) -> Result<(), Error> {
        if self.eat(p) {
            Ok(())
        } else {
            Err(err(self.pos(), &alloc::format!("expected '{p}', found {}", describe(self.peek())), ""))
        }
    }
    fn ident(&mut self, what: &str) -> Result<String, Error> {
        match self.peek().clone() {
            Tok::Ident(s) if !KEYWORDS.contains(&s.as_str()) => {
                self.next();
                Ok(s)
            }
            t => Err(err(self.pos(), &alloc::format!("expected {what}, found {}", describe(&t)), "")),
        }
    }

    fn program(&mut self) -> Result<Program, Error> {
        let mut funcs: Vec<Func> = Vec::new();
        while *self.peek() != Tok::Eof {
            let pos = self.pos();
            let skill = if self.eat_kw("skill") {
                true
            } else if self.eat_kw("fn") {
                false
            } else {
                return Err(err(pos, &alloc::format!("expected 'skill' or 'fn', found {}", describe(self.peek())), "a program is one `skill name(...) { ... }` and any number of `fn` helpers"));
            };
            let name = self.ident("a name")?;
            self.expect("(")?;
            let mut params = Vec::new();
            while !self.eat(")") {
                let p = self.ident("a parameter name")?;
                self.expect(":")?;
                params.push((p, self.ty()?));
                if !self.is(")") {
                    self.expect(",")?;
                }
            }
            let ret = if self.eat("->") { self.ty()? } else { Type::Void };
            let body = self.block()?;
            funcs.push(Func { name, params, ret, body, pos, skill });
        }
        Ok(Program { funcs })
    }

    fn ty(&mut self) -> Result<Type, Error> {
        let pos = self.pos();
        if self.eat("[") {
            let t = self.ty()?;
            self.expect("]")?;
            return Ok(Type::List(Box::new(t)));
        }
        let name = self.ident("a type")?;
        Ok(match name.as_str() {
            "num" => Type::Num,
            "text" => Type::Text,
            "bool" => Type::Bool,
            "obj" => Type::Obj,
            "props" => Type::Props,
            "map" | "Read" | "Change" => {
                self.expect("<")?;
                let t = match name.as_str() {
                    "map" => Type::Map(Box::new(self.ty()?)),
                    "Read" => Type::Read(self.ident("a Vault type, such as note or receipt")?),
                    _ => Type::Change(self.ident("a Vault type, such as note or receipt")?),
                };
                self.expect(">")?;
                t
            }
            other => {
                let hint = match other {
                    "int" | "float" | "number" | "decimal" => "the number type is num",
                    "string" | "str" => "the text type is text",
                    "list" | "List" | "Vec" => "a list of T is written [T]",
                    _ => "types are num, text, bool, obj, props, [T], map<T>, Read<type>, Change<type>",
                };
                return Err(err(pos, &alloc::format!("unknown type '{other}'"), hint));
            }
        })
    }

    fn block(&mut self) -> Result<Vec<Stmt>, Error> {
        self.expect("{")?;
        let mut out = Vec::new();
        while !self.eat("}") {
            if *self.peek() == Tok::Eof {
                return Err(err(self.pos(), "this block never ends", "close it with }"));
            }
            if self.eat(";") {
                continue;
            }
            out.push(self.stmt()?);
        }
        Ok(out)
    }

    fn stmt(&mut self) -> Result<Stmt, Error> {
        let pos = self.pos();
        if self.eat_kw("let") {
            let name = self.ident("a variable name")?;
            let ty = if self.eat(":") { Some(self.ty()?) } else { None };
            self.expect("=")?;
            return Ok(Stmt::Let { name, ty, value: self.expr()?, pos });
        }
        if self.eat_kw("if") {
            return self.if_rest();
        }
        if self.eat_kw("for") {
            let var = self.ident("a loop variable")?;
            if !self.eat_kw("in") {
                return Err(err(self.pos(), "expected 'in'", "for x in list { ... }"));
            }
            let iter = self.expr()?;
            return Ok(Stmt::For { var, iter, body: self.block()?, pos });
        }
        if self.eat_kw("while") {
            let cond = self.expr()?;
            return Ok(Stmt::While { cond, body: self.block()? });
        }
        if self.eat_kw("break") {
            return Ok(Stmt::Break(pos));
        }
        if self.eat_kw("continue") {
            return Ok(Stmt::Continue(pos));
        }
        if self.eat_kw("return") {
            let line = self.prev_line();
            let value = if self.is("}") || self.pos().line != line { None } else { Some(self.expr()?) };
            return Ok(Stmt::Return(value, pos));
        }
        let e = self.expr()?;
        if self.is("=") {
            let p = self.pos();
            self.next();
            let value = self.expr()?;
            return match e.kind {
                ExprKind::Var(name) => Ok(Stmt::Assign { name, index: None, value, pos }),
                ExprKind::Index(base, idx) => match base.kind {
                    ExprKind::Var(name) => Ok(Stmt::Assign { name, index: Some(*idx), value, pos }),
                    _ => Err(err(p, "only a variable, or one index of it, can be assigned", "")),
                },
                ExprKind::Field(..) => Err(err(p, "objects are read-only", "change them through a Change capability: out.set(o, \"key\", value)")),
                _ => Err(err(p, "this can't be assigned to", "")),
            };
        }
        Ok(Stmt::Expr(e))
    }

    fn if_rest(&mut self) -> Result<Stmt, Error> {
        let cond = self.expr()?;
        let then = self.block()?;
        let otherwise = if self.eat_kw("else") {
            if self.eat_kw("if") { alloc::vec![self.if_rest()?] } else { self.block()? }
        } else {
            Vec::new()
        };
        Ok(Stmt::If { cond, then, otherwise })
    }

    fn expr(&mut self) -> Result<Expr, Error> {
        self.or()
    }
    fn or(&mut self) -> Result<Expr, Error> {
        let mut l = self.and()?;
        while self.is_kw("or") {
            let pos = self.pos();
            self.next();
            let r = self.and()?;
            l = Expr { kind: ExprKind::Binary("or", Box::new(l), Box::new(r)), pos };
        }
        Ok(l)
    }
    fn and(&mut self) -> Result<Expr, Error> {
        let mut l = self.not()?;
        while self.is_kw("and") {
            let pos = self.pos();
            self.next();
            let r = self.not()?;
            l = Expr { kind: ExprKind::Binary("and", Box::new(l), Box::new(r)), pos };
        }
        Ok(l)
    }
    fn not(&mut self) -> Result<Expr, Error> {
        let pos = self.pos();
        if self.eat_kw("not") {
            let e = self.not()?;
            return Ok(Expr { kind: ExprKind::Unary("not", Box::new(e)), pos });
        }
        self.cmp()
    }
    fn cmp(&mut self) -> Result<Expr, Error> {
        let l = self.add()?;
        for op in ["==", "!=", "<=", ">=", "<", ">"] {
            if self.is(op) {
                let pos = self.pos();
                self.next();
                let r = self.add()?;
                if ["==", "!=", "<=", ">=", "<", ">"].iter().any(|o| self.is(o)) {
                    return Err(err(self.pos(), "comparisons don't chain", "write a < b and b < c"));
                }
                return Ok(Expr { kind: ExprKind::Binary(op, Box::new(l), Box::new(r)), pos });
            }
        }
        Ok(l)
    }
    fn add(&mut self) -> Result<Expr, Error> {
        let mut l = self.mul()?;
        loop {
            let op = if self.is("+") { "+" } else if self.is("-") { "-" } else { return Ok(l) };
            let pos = self.pos();
            self.next();
            let r = self.mul()?;
            l = Expr { kind: ExprKind::Binary(op, Box::new(l), Box::new(r)), pos };
        }
    }
    fn mul(&mut self) -> Result<Expr, Error> {
        let mut l = self.unary()?;
        loop {
            let op = if self.is("*") { "*" } else if self.is("/") { "/" } else if self.is("%") { "%" } else { return Ok(l) };
            let pos = self.pos();
            self.next();
            let r = self.unary()?;
            l = Expr { kind: ExprKind::Binary(op, Box::new(l), Box::new(r)), pos };
        }
    }
    fn unary(&mut self) -> Result<Expr, Error> {
        let pos = self.pos();
        if self.eat("-") {
            let e = self.unary()?;
            return Ok(Expr { kind: ExprKind::Unary("-", Box::new(e)), pos });
        }
        self.postfix()
    }
    fn postfix(&mut self) -> Result<Expr, Error> {
        let mut e = self.primary()?;
        loop {
            let pos = self.pos();
            let same_line = pos.line == self.prev_line();
            if self.eat(".") {
                let name = self.ident("a property or method name")?;
                if self.is("(") && self.pos().line == self.prev_line() {
                    self.next();
                    let args = self.args(")")?;
                    e = Expr { kind: ExprKind::Method(Box::new(e), name, args), pos };
                } else {
                    e = Expr { kind: ExprKind::Field(Box::new(e), name), pos };
                }
            } else if same_line && self.eat("[") {
                let i = self.expr()?;
                self.expect("]")?;
                e = Expr { kind: ExprKind::Index(Box::new(e), Box::new(i)), pos };
            } else {
                return Ok(e);
            }
        }
    }
    fn args(&mut self, close: &str) -> Result<Vec<Expr>, Error> {
        let mut args = Vec::new();
        while !self.eat(close) {
            args.push(self.expr()?);
            if !self.is(close) {
                self.expect(",")?;
            }
        }
        Ok(args)
    }
    fn primary(&mut self) -> Result<Expr, Error> {
        let pos = self.pos();
        match self.next() {
            Tok::Num(n) => Ok(Expr { kind: ExprKind::Num(n), pos }),
            Tok::Str(s) => Ok(Expr { kind: ExprKind::Str(s), pos }),
            Tok::P("(") => {
                let e = self.expr()?;
                self.expect(")")?;
                Ok(e)
            }
            Tok::P("[") => Ok(Expr { kind: ExprKind::List(self.args("]")?), pos }),
            Tok::P("{") => {
                let mut fields = Vec::new();
                while !self.eat("}") {
                    let key = match self.next() {
                        Tok::Ident(s) => s,
                        Tok::Str(s) => s,
                        t => return Err(err(self.pos(), &alloc::format!("expected a property name, found {}", describe(&t)), "{name: \"workout\", km: 5}")),
                    };
                    self.expect(":")?;
                    fields.push((key, self.expr()?));
                    if !self.is("}") {
                        self.expect(",")?;
                    }
                }
                Ok(Expr { kind: ExprKind::Props(fields), pos })
            }
            Tok::Ident(s) if s == "true" || s == "false" => Ok(Expr { kind: ExprKind::Bool(s == "true"), pos }),
            Tok::Ident(s) if !KEYWORDS.contains(&s.as_str()) => {
                if self.is("(") && self.pos().line == pos.line {
                    self.next();
                    let args = self.args(")")?;
                    Ok(Expr { kind: ExprKind::Call(s, args), pos })
                } else {
                    Ok(Expr { kind: ExprKind::Var(s), pos })
                }
            }
            t => {
                let hint = match &t {
                    Tok::Ident(k) if k == "else" => "else must follow the } of an if on the same statement",
                    Tok::P("&") | Tok::P("|") => "write and, or",
                    _ => "",
                };
                Err(err(pos, &alloc::format!("expected a value, found {}", describe(&t)), hint))
            }
        }
    }
}

pub fn parse(toks: Vec<Token>) -> Result<Program, Error> {
    let mut p = P { toks, at: 0 };
    let prog = p.program()?;
    let skills: Vec<&Func> = prog.funcs.iter().filter(|f| f.skill).collect();
    match skills.len() {
        0 => return Err(err(Pos { line: 1, col: 1 }, "no skill", "a program has exactly one `skill name(...) { ... }`: the entry point")),
        1 => {}
        _ => return Err(err(skills[1].pos, "a second skill", "a program has exactly one skill; make the others fn helpers")),
    }
    for (i, f) in prog.funcs.iter().enumerate() {
        if prog.funcs[..i].iter().any(|g| g.name == f.name) {
            return Err(err(f.pos, &alloc::format!("'{}' is defined twice", f.name), ""));
        }
    }
    Ok(prog)
}
