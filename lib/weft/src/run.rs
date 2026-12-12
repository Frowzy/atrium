//! The reference interpreter: Weft's meaning. Values are copied on
//! assignment (no aliasing). Every step costs fuel; every text or list built
//! counts against an allocation budget.

use crate::ast::*;
use crate::num;
use crate::{Error, Host, Limits, Obj, Pos, Write};
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Num(i64),
    Text(String),
    Bool(bool),
    Obj(Rc<Obj>),
    Props(Vec<(String, Value)>),
    List(Vec<Value>),
    Map(BTreeMap<String, Value>),
    Read(String),
    Change(String),
    Void,
}

impl Value {
    /// How a value reads in a summary or a property.
    pub fn show(&self) -> String {
        match self {
            Value::Num(n) => num::format(*n),
            Value::Text(t) => t.clone(),
            Value::Bool(b) => if *b { "true".into() } else { "false".into() },
            Value::Obj(o) => alloc::format!("{} #{}", o.ty, o.id),
            Value::Props(p) => alloc::format!("{{{}}}", p.iter().map(|(k, v)| alloc::format!("{k}: {}", v.show())).collect::<Vec<_>>().join(", ")),
            Value::List(xs) => {
                let mut items: Vec<String> = xs.iter().take(20).map(|x| x.show()).collect();
                if xs.len() > 20 {
                    items.push(alloc::format!("… {} more", xs.len() - 20));
                }
                alloc::format!("[{}]", items.join(", "))
            }
            Value::Map(m) => {
                let mut items: Vec<String> = m.iter().take(20).map(|(k, v)| alloc::format!("{k}: {}", v.show())).collect();
                if m.len() > 20 {
                    items.push(alloc::format!("… {} more", m.len() - 20));
                }
                alloc::format!("{{{}}}", items.join(", "))
            }
            Value::Read(t) => alloc::format!("Read<{t}>"),
            Value::Change(t) => alloc::format!("Change<{t}>"),
            Value::Void => String::new(),
        }
    }
}

enum Flow {
    Normal,
    Break,
    Continue,
    Return(Value),
}

pub struct Machine<'a> {
    prog: &'a Program,
    host: &'a mut dyn Host,
    pub(crate) fuel: u64,
    alloc_left: usize,
    depth: usize,
    pub writes: Vec<Write>,
    /// Objects the skill read (for taint).
    pub read: Vec<u64>,
    pub fuel_used: u64,
}

pub(crate) fn rt(pos: Pos, msg: &str, hint: &str) -> Error {
    Error::new(pos, "runtime", msg, hint)
}

type R<T> = Result<T, Error>;

impl<'a> Machine<'a> {
    pub fn new(prog: &'a Program, host: &'a mut dyn Host, limits: Limits) -> Self {
        Machine { prog, host, fuel: limits.fuel, alloc_left: limits.alloc, depth: 0, writes: Vec::new(), read: Vec::new(), fuel_used: 0 }
    }

    pub(crate) fn burn(&mut self, n: u64, pos: Pos) -> R<()> {
        if self.fuel < n {
            return Err(Error::new(pos, "fuel", "the skill ran out of fuel", "it may loop forever, or do far more work than needed"));
        }
        self.fuel -= n;
        self.fuel_used += n;
        Ok(())
    }
    pub(crate) fn alloc(&mut self, bytes: usize, pos: Pos) -> R<()> {
        if self.alloc_left < bytes {
            return Err(Error::new(pos, "memory", "the skill used too much memory", "build smaller lists or texts"));
        }
        self.alloc_left -= bytes;
        Ok(())
    }

    pub fn run_skill(&mut self) -> R<Value> {
        let f = self.prog.skill();
        let mut args = Vec::new();
        for (_, t) in &f.params {
            args.push(match t {
                Type::Read(ty) => Value::Read(ty.clone()),
                Type::Change(ty) => Value::Change(ty.clone()),
                _ => unreachable!("checked"),
            });
        }
        self.call_fn(f, args, f.pos)
    }

    fn call_fn(&mut self, f: &'a Func, args: Vec<Value>, pos: Pos) -> R<Value> {
        self.depth += 1;
        if self.depth > 200 {
            return Err(rt(pos, "functions call each other too deeply", "use a loop instead of recursion"));
        }
        let mut env: Vec<Vec<(String, Value)>> = alloc::vec![f.params.iter().map(|(n, _)| n.clone()).zip(args).collect()];
        let flow = self.block(&f.body, &mut env)?;
        self.depth -= 1;
        Ok(match flow {
            Flow::Return(v) => v,
            _ => Value::Void,
        })
    }

    fn block(&mut self, stmts: &'a [Stmt], env: &mut Vec<Vec<(String, Value)>>) -> R<Flow> {
        env.push(Vec::new());
        let mut out = Flow::Normal;
        for s in stmts {
            match self.stmt(s, env)? {
                Flow::Normal => {}
                f => {
                    out = f;
                    break;
                }
            }
        }
        env.pop();
        Ok(out)
    }

    fn var<'e>(env: &'e mut [Vec<(String, Value)>], name: &str) -> &'e mut Value {
        env.iter_mut().rev().flat_map(|s| s.iter_mut().rev()).find(|(n, _)| n == name).map(|(_, v)| v).expect("checked: declared")
    }

    fn stmt(&mut self, s: &'a Stmt, env: &mut Vec<Vec<(String, Value)>>) -> R<Flow> {
        match s {
            Stmt::Let { name, value, pos, .. } => {
                self.burn(1, *pos)?;
                let v = self.expr(value, env)?;
                env.last_mut().unwrap().push((name.clone(), v));
            }
            Stmt::Assign { name, index, value, pos } => {
                self.burn(1, *pos)?;
                let v = self.expr(value, env)?;
                match index {
                    None => *Self::var(env, name) = v,
                    Some(i) => {
                        let key = self.expr(i, env)?;
                        match (Self::var(env, name), key) {
                            (Value::List(xs), Value::Num(k)) => {
                                let len = xs.len();
                                let slot = index_of(k, len).and_then(|k| xs.get_mut(k)).ok_or_else(|| rt(i.pos, &alloc::format!("index {} is outside the list (length {len})", num::format(k)), "indexes start at 0"))?;
                                *slot = v;
                            }
                            (Value::Map(m), Value::Text(k)) => {
                                self.alloc(k.len() + 16, *pos)?;
                                m.insert(k, v);
                            }
                            _ => unreachable!("checked"),
                        }
                    }
                }
            }
            Stmt::Expr(e) => {
                self.expr(e, env)?;
            }
            Stmt::If { cond, then, otherwise } => {
                let c = self.boolean(cond, env)?;
                return self.block(if c { then } else { otherwise }, env);
            }
            Stmt::For { var, iter, body, pos } => {
                let items: Vec<Value> = match self.expr(iter, env)? {
                    Value::List(xs) => xs,
                    Value::Map(m) => m.into_keys().map(Value::Text).collect(),
                    _ => unreachable!("checked"),
                };
                for item in items {
                    self.burn(1, *pos)?;
                    env.push(alloc::vec![(var.clone(), item)]);
                    let flow = self.block(body, env);
                    env.pop();
                    match flow? {
                        Flow::Break => break,
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                        _ => {}
                    }
                }
            }
            Stmt::While { cond, body } => loop {
                self.burn(1, cond.pos)?;
                if !self.boolean(cond, env)? {
                    break;
                }
                match self.block(body, env)? {
                    Flow::Break => break,
                    Flow::Return(v) => return Ok(Flow::Return(v)),
                    _ => {}
                }
            },
            Stmt::Break(_) => return Ok(Flow::Break),
            Stmt::Continue(_) => return Ok(Flow::Continue),
            Stmt::Return(v, _) => {
                let v = match v {
                    Some(e) => self.expr(e, env)?,
                    None => Value::Void,
                };
                return Ok(Flow::Return(v));
            }
        }
        Ok(Flow::Normal)
    }

    fn boolean(&mut self, e: &'a Expr, env: &mut Vec<Vec<(String, Value)>>) -> R<bool> {
        match self.expr(e, env)? {
            Value::Bool(b) => Ok(b),
            _ => unreachable!("checked"),
        }
    }
    pub(crate) fn text(&mut self, s: String, pos: Pos) -> R<Value> {
        self.alloc(s.len(), pos)?;
        Ok(Value::Text(s))
    }
    pub(crate) fn list(&mut self, xs: Vec<Value>, pos: Pos) -> R<Value> {
        self.alloc(16 * xs.len(), pos)?;
        self.burn(xs.len() as u64 / 8, pos)?;
        Ok(Value::List(xs))
    }

    fn expr(&mut self, e: &'a Expr, env: &mut Vec<Vec<(String, Value)>>) -> R<Value> {
        self.burn(1, e.pos)?;
        let pos = e.pos;
        Ok(match &e.kind {
            ExprKind::Num(n) => Value::Num(*n),
            ExprKind::Str(s) => Value::Text(s.clone()),
            ExprKind::Bool(b) => Value::Bool(*b),
            ExprKind::Var(n) => Self::var(env, n).clone(),
            ExprKind::List(items) => {
                let mut xs = Vec::with_capacity(items.len());
                for i in items {
                    xs.push(self.expr(i, env)?);
                }
                self.list(xs, pos)?
            }
            ExprKind::Props(fields) => {
                let mut out = Vec::new();
                for (k, v) in fields {
                    out.push((k.clone(), self.expr(v, env)?));
                }
                Value::Props(out)
            }
            ExprKind::Unary(op, x) => match (*op, self.expr(x, env)?) {
                ("not", Value::Bool(b)) => Value::Bool(!b),
                (_, Value::Num(n)) => Value::Num(n.checked_neg().ok_or_else(|| rt(pos, "number too large", ""))?),
                _ => unreachable!("checked"),
            },
            ExprKind::Binary(op, l, r) => {
                if *op == "and" {
                    return Ok(Value::Bool(self.boolean(l, env)? && self.boolean(r, env)?));
                }
                if *op == "or" {
                    return Ok(Value::Bool(self.boolean(l, env)? || self.boolean(r, env)?));
                }
                let (a, b) = (self.expr(l, env)?, self.expr(r, env)?);
                self.binary(op, a, b, pos)?
            }
            ExprKind::Index(base, idx) => match (self.expr(base, env)?, self.expr(idx, env)?) {
                (Value::List(xs), Value::Num(k)) => {
                    let len = xs.len();
                    index_of(k, len).and_then(|k| xs.into_iter().nth(k)).ok_or_else(|| rt(idx.pos, &alloc::format!("index {} is outside the list (length {len})", num::format(k)), "indexes start at 0; check len(xs) first"))?
                }
                (Value::Map(mut m), Value::Text(k)) => m.remove(&k).ok_or_else(|| rt(idx.pos, &alloc::format!("the map has no key \"{k}\""), "check has(m, key) first"))?,
                _ => unreachable!("checked"),
            },
            ExprKind::Field(base, name) => {
                let Value::Obj(o) = self.expr(base, env)? else { unreachable!("checked") };
                match name.as_str() {
                    "id" => Value::Num(num::from_int(o.id as i64).unwrap_or(0)),
                    "type" => Value::Text(o.ty.clone()),
                    _ => Value::Text(o.props.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).unwrap_or_default()),
                }
            }
            ExprKind::Method(base, name, args) => self.method(pos, base, name, args, env)?,
            ExprKind::Call(name, args) => {
                if let Some(f) = self.prog.func(name) {
                    let mut vals = Vec::new();
                    for a in args {
                        vals.push(self.expr(a, env)?);
                    }
                    return self.call_fn(f, vals, pos);
                }
                let mut vals = Vec::new();
                for a in args {
                    vals.push(self.expr(a, env)?);
                }
                self.builtin(pos, name, vals)?
            }
        })
    }

    /// A binary operator (not and/or) on evaluated values.
    pub(crate) fn binary(&mut self, op: &str, a: Value, b: Value, pos: Pos) -> R<Value> {
        let big = || rt(pos, "number too large", "");
        Ok(match (op, a, b) {
            ("==", a, b) => Value::Bool(a == b),
            ("!=", a, b) => Value::Bool(a != b),
            (o @ ("<" | "<=" | ">" | ">="), a, b) => {
                let ord = match (a, b) {
                    (Value::Num(x), Value::Num(y)) => x.cmp(&y),
                    (Value::Text(x), Value::Text(y)) => x.cmp(&y),
                    _ => unreachable!("checked"),
                };
                Value::Bool(match o {
                    "<" => ord.is_lt(),
                    "<=" => ord.is_le(),
                    ">" => ord.is_gt(),
                    _ => ord.is_ge(),
                })
            }
            ("+", Value::Text(x), Value::Text(y)) => self.text(x + &y, pos)?,
            ("+", Value::List(mut x), Value::List(y)) => {
                x.extend(y);
                self.list(x, pos)?
            }
            ("+", Value::Num(x), Value::Num(y)) => Value::Num(x.checked_add(y).ok_or_else(big)?),
            ("-", Value::Num(x), Value::Num(y)) => Value::Num(x.checked_sub(y).ok_or_else(big)?),
            ("*", Value::Num(x), Value::Num(y)) => Value::Num(num::mul(x, y).ok_or_else(big)?),
            ("/", Value::Num(x), Value::Num(y)) => {
                if y == 0 {
                    return Err(rt(pos, "division by zero", "check the divisor first: if n > 0 { ... }"));
                }
                Value::Num(num::div(x, y).ok_or_else(big)?)
            }
            ("%", Value::Num(x), Value::Num(y)) => {
                if y == 0 {
                    return Err(rt(pos, "division by zero", ""));
                }
                Value::Num(x.checked_rem(y).ok_or_else(big)?)
            }
            _ => unreachable!("checked"),
        })
    }

    fn method(&mut self, pos: Pos, base: &'a Expr, name: &str, args: &'a [Expr], env: &mut Vec<Vec<(String, Value)>>) -> R<Value> {
        let b = self.expr(base, env)?;
        let mut vals = Vec::new();
        for a in args {
            vals.push(self.expr(a, env)?);
        }
        if let Value::List(_) = b {
            let ExprKind::Var(var) = &base.kind else { unreachable!("checked") };
            self.alloc(16, pos)?;
            if let Value::List(xs) = Self::var(env, var) {
                xs.push(vals.pop().unwrap());
            }
            return Ok(Value::Void);
        }
        let qpos = args.first().map_or(pos, |a| a.pos);
        self.method_vals(pos, qpos, b, name, vals)
    }

    /// A method on evaluated values (all but a list's push, which changes a
    /// variable). `qpos` is where a query argument starts, for its errors.
    pub(crate) fn method_vals(&mut self, pos: Pos, qpos: Pos, b: Value, name: &str, vals: Vec<Value>) -> R<Value> {
        let objs = |m: &mut Self, list: Vec<Obj>| -> R<Value> {
            m.burn(list.len() as u64, pos)?;
            m.read.extend(list.iter().map(|o| o.id));
            let xs: Vec<Value> = list.into_iter().map(|o| Value::Obj(Rc::new(o))).collect();
            m.list(xs, pos)
        };
        match (b, name) {
            (Value::Obj(o), "content") => {
                let c = self.host.content(o.id).map_err(|e| rt(pos, &e, ""))?;
                self.burn(c.len() as u64 / 64, pos)?;
                self.text(c, pos)
            }
            (Value::Obj(o), "has") => Ok(Value::Bool(matches!(&vals[0], Value::Text(k) if o.props.iter().any(|(p, _)| p == k)))),
            (Value::Obj(o), _) => {
                let Value::Text(k) = &vals[0] else { unreachable!() };
                Ok(Value::Text(match k.as_str() {
                    "type" => o.ty.clone(),
                    _ => o.props.iter().find(|(p, _)| p == k).map(|(_, v)| v.clone()).unwrap_or_default(),
                }))
            }
            (Value::Read(ty), "all") => {
                let list = self.host.find(&ty, "").map_err(|e| rt(pos, &e, ""))?;
                objs(self, list)
            }
            (Value::Read(ty), _) => {
                let Value::Text(q) = &vals[0] else { unreachable!() };
                let list = self.host.find(&ty, q).map_err(|e| Error::new(qpos, "query", &e, "a query is a read program in the Vault query language, of this capability's type"))?;
                objs(self, list)
            }
            (Value::Change(ty), "create") => {
                let Value::Props(p) = &vals[0] else { unreachable!() };
                let props: Vec<(String, String)> = p.iter().map(|(k, v)| (k.clone(), v.show())).collect();
                let content = match vals.get(1) {
                    Some(Value::Text(c)) => c.clone(),
                    _ => String::new(),
                };
                self.write(Write::Create { ty, props, content }, pos)?;
                Ok(Value::Void)
            }
            (Value::Change(ty), op) => {
                let Value::Obj(o) = &vals[0] else { unreachable!() };
                if o.ty != ty {
                    return Err(Error::new(pos, "capability", &alloc::format!("this skill may change {ty} objects; this is a {}", o.ty), &alloc::format!("declare a Change<{}> parameter", o.ty)));
                }
                let w = match (op, vals.get(1), vals.get(2)) {
                    ("set", Some(Value::Text(k)), Some(v)) => {
                        if k == "type" || k == "id" || k.is_empty() {
                            return Err(rt(pos, &alloc::format!("'{k}' can't be set"), ""));
                        }
                        Write::Set { id: o.id, version: o.version, ty: ty.clone(), key: k.clone(), value: v.show() }
                    }
                    ("delete", ..) => Write::Delete { id: o.id, version: o.version, ty: ty.clone() },
                    (_, Some(Value::Text(t)), _) => Write::Append { id: o.id, version: o.version, ty: ty.clone(), text: t.clone() },
                    _ => unreachable!("checked"),
                };
                self.write(w, pos)?;
                Ok(Value::Void)
            }
            _ => unreachable!("checked"),
        }
    }

    fn write(&mut self, w: Write, pos: Pos) -> R<()> {
        if self.writes.len() >= 100_000 {
            return Err(rt(pos, "more than 100,000 changes in one run", ""));
        }
        self.writes.push(w);
        Ok(())
    }

    pub(crate) fn builtin(&mut self, pos: Pos, name: &str, mut v: Vec<Value>) -> R<Value> {
        let text = |i: usize, v: &[Value]| match &v[i] {
            Value::Text(t) => t.clone(),
            _ => unreachable!("checked"),
        };
        let numv = |i: usize, v: &[Value]| match &v[i] {
            Value::Num(n) => *n,
            _ => unreachable!("checked"),
        };
        let int = |n: i64| -> R<i64> {
            if n % num::SCALE != 0 {
                return Err(rt(pos, &alloc::format!("{} isn't a whole number", num::format(n)), "use round(n) or floor(n)"));
            }
            Ok(n / num::SCALE)
        };
        let n_of = |k: usize| Value::Num(num::from_int(k as i64).unwrap_or(i64::MAX));
        let date = |t: &str| -> R<i64> { crate::date::days(t).ok_or_else(|| rt(pos, &alloc::format!("\"{t}\" isn't a date"), "dates are written 2026-12-01; check is_date(t) first")) };
        Ok(match name {
            "len" => match &v[0] {
                Value::Text(t) => n_of(t.chars().count()),
                Value::List(xs) => n_of(xs.len()),
                Value::Map(m) => n_of(m.len()),
                _ => unreachable!(),
            },
            "text" => {
                let s = v[0].show();
                self.text(s, pos)?
            }
            "num" => match &v[0] {
                Value::Num(n) => Value::Num(*n),
                Value::Text(t) => Value::Num(num::parse_loose(t).ok_or_else(|| rt(pos, &alloc::format!("\"{t}\" isn't a number"), "check is_num(t) first"))?),
                _ => unreachable!(),
            },
            "is_num" => Value::Bool(num::parse_loose(&text(0, &v)).is_some()),
            "is_date" => Value::Bool(crate::date::days(&text(0, &v)).is_some()),
            "round" => {
                let places = if v.len() == 2 { int(numv(1, &v))? } else { 0 };
                if !(0..=6).contains(&places) {
                    return Err(rt(pos, "round keeps 0 to 6 decimals", ""));
                }
                Value::Num(num::round(numv(0, &v), places as u32))
            }
            "abs" => Value::Num(numv(0, &v).checked_abs().unwrap_or(i64::MAX)),
            "floor" => {
                let n = numv(0, &v);
                Value::Num(n.div_euclid(num::SCALE) * num::SCALE)
            }
            "min" | "max" | "sum" => {
                let xs: Vec<i64> = if v.len() == 2 {
                    alloc::vec![numv(0, &v), numv(1, &v)]
                } else {
                    match &v[0] {
                        Value::List(xs) => xs.iter().map(|x| if let Value::Num(n) = x { *n } else { 0 }).collect(),
                        _ => unreachable!(),
                    }
                };
                self.burn(xs.len() as u64, pos)?;
                match name {
                    "sum" => Value::Num(xs.iter().try_fold(0i64, |a, b| a.checked_add(*b)).ok_or_else(|| rt(pos, "number too large", ""))?),
                    _ if xs.is_empty() => return Err(rt(pos, &alloc::format!("{name} of an empty list"), "check len(xs) > 0 first")),
                    "min" => Value::Num(*xs.iter().min().unwrap()),
                    _ => Value::Num(*xs.iter().max().unwrap()),
                }
            }
            "lines" | "words" => {
                let t = text(0, &v);
                let parts: Vec<Value> = if name == "lines" { t.lines().map(|l| Value::Text(l.into())).collect() } else { t.split_whitespace().map(|w| Value::Text(w.into())).collect() };
                self.alloc(t.len(), pos)?;
                self.list(parts, pos)?
            }
            "split" => {
                let (t, sep) = (text(0, &v), text(1, &v));
                if sep.is_empty() {
                    return Err(rt(pos, "split needs a separator", "use words(t) to split at spaces"));
                }
                self.alloc(t.len(), pos)?;
                let parts = t.split(sep.as_str()).map(|p| Value::Text(p.into())).collect();
                self.list(parts, pos)?
            }
            "join" => {
                let Value::List(xs) = &v[0] else { unreachable!() };
                let s = xs.iter().map(|x| x.show()).collect::<Vec<_>>().join(&text(1, &v));
                self.text(s, pos)?
            }
            "trim" => self.text(text(0, &v).trim().into(), pos)?,
            "lower" => self.text(text(0, &v).to_lowercase(), pos)?,
            "upper" => self.text(text(0, &v).to_uppercase(), pos)?,
            "contains" => match (&v[0], &v[1]) {
                (Value::Text(t), Value::Text(p)) => Value::Bool(t.contains(p.as_str())),
                (Value::List(xs), x) => {
                    self.burn(xs.len() as u64, pos)?;
                    Value::Bool(xs.contains(x))
                }
                _ => unreachable!(),
            },
            "starts_with" => Value::Bool(text(0, &v).starts_with(text(1, &v).as_str())),
            "ends_with" => Value::Bool(text(0, &v).ends_with(text(1, &v).as_str())),
            "replace" => {
                let (from, to) = (text(1, &v), text(2, &v));
                if from.is_empty() {
                    return Err(rt(pos, "replace needs something to replace", ""));
                }
                let s = text(0, &v).replace(from.as_str(), &to);
                self.text(s, pos)?
            }
            "slice" => {
                let (a, b) = (int(numv(1, &v))?, int(numv(2, &v))?);
                let clamp = |k: i64, len: usize| k.clamp(0, len as i64) as usize;
                match v.swap_remove(0) {
                    Value::Text(t) => {
                        let chars: Vec<char> = t.chars().collect();
                        let (a, b) = (clamp(a, chars.len()), clamp(b, chars.len()));
                        self.text(chars[a..b.max(a)].iter().collect(), pos)?
                    }
                    Value::List(xs) => {
                        let (a, b) = (clamp(a, xs.len()), clamp(b, xs.len()));
                        self.list(xs[a..b.max(a)].to_vec(), pos)?
                    }
                    _ => unreachable!(),
                }
            }
            "range" => {
                let (a, b) = (int(numv(0, &v))?, int(numv(1, &v))?);
                if b - a > 10_000_000 {
                    return Err(rt(pos, "range is too long", ""));
                }
                let xs = (a..b.max(a)).map(|k| Value::Num(k * num::SCALE)).collect();
                self.list(xs, pos)?
            }
            "sort" | "reverse" => {
                let Value::List(mut xs) = v.swap_remove(0) else { unreachable!() };
                self.burn(xs.len() as u64 * 4, pos)?;
                if name == "reverse" {
                    xs.reverse();
                } else {
                    xs.sort_by(|a, b| match (a, b) {
                        (Value::Num(x), Value::Num(y)) => x.cmp(y),
                        (Value::Text(x), Value::Text(y)) => x.cmp(y),
                        _ => core::cmp::Ordering::Equal,
                    });
                }
                self.list(xs, pos)?
            }
            "keys" => {
                let Value::Map(m) = v.swap_remove(0) else { unreachable!() };
                let ks = m.into_keys().map(Value::Text).collect();
                self.list(ks, pos)?
            }
            "has" => {
                let Value::Map(m) = &v[0] else { unreachable!() };
                Value::Bool(m.contains_key(&text(1, &v)))
            }
            "map" => Value::Map(BTreeMap::new()),
            "today" => Value::Text(self.host.today()),
            "arg" => {
                let name = text(0, &v);
                match self.host.arg(&name) {
                    Some(a) => Value::Text(a),
                    None => return Err(rt(pos, &alloc::format!("no '{name}' was given"), "arg() reads a field of an app's form; run the skill from its app")),
                }
            }
            "date_add" => {
                let d = date(&text(0, &v))? + int(numv(1, &v))?;
                Value::Text(crate::date::iso(d))
            }
            "days_between" => Value::Num((date(&text(1, &v))? - date(&text(0, &v))?) * num::SCALE),
            "weekday" => Value::Text(crate::date::weekday(date(&text(0, &v))?).into()),
            _ => unreachable!("checked: {name}"),
        })
    }
}

/// A whole, non-negative index inside `len`.
pub(crate) fn index_of(k: i64, len: usize) -> Option<usize> {
    if k < 0 || k % num::SCALE != 0 {
        return None;
    }
    let k = (k / num::SCALE) as usize;
    (k < len).then_some(k)
}
