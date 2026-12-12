//! The type checker. Types flow from literals, parameters and builtins;
//! a `let` needs a type only for an empty list or map.

use crate::ast::*;
use crate::{Error, Pos};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

fn err(pos: Pos, msg: &str, hint: &str) -> Error {
    Error::new(pos, "type", msg, hint)
}

/// Every builtin function, for messages and suggestions.
pub const BUILTINS: [&str; 34] = [
    "len", "text", "num", "is_num", "round", "abs", "floor", "min", "max", "sum", "lines", "words", "split", "join", "trim", "lower", "upper",
    "contains", "starts_with", "ends_with", "replace", "slice", "range", "sort", "reverse", "keys", "has", "map", "today", "is_date", "date_add",
    "days_between", "weekday", "arg",
];

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for j in 0..b.len() {
            let cur = row[j + 1];
            row[j + 1] = (prev + (ca != b[j]) as usize).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

pub fn closest<'a>(name: &str, options: impl Iterator<Item = &'a str>) -> String {
    let best = options.map(|o| (distance(name, o), o)).filter(|(d, o)| *d <= 2.max(o.len() / 3)).min_by_key(|(d, _)| *d);
    best.map(|(_, o)| alloc::format!("did you mean {o}?")).unwrap_or_default()
}

struct Checker<'a> {
    prog: &'a Program,
    scopes: Vec<Vec<(String, Type)>>,
    ret: Type,
    loops: usize,
    types: &'a mut Types,
}

/// Every expression's type, by the expression's address in the program
/// (which doesn't move once parsed): what the native compiler needs.
pub type Types = alloc::collections::BTreeMap<usize, Type>;

pub fn key(e: &Expr) -> usize {
    e as *const Expr as usize
}

fn list(t: Type) -> Type {
    Type::List(Box::new(t))
}

impl Checker<'_> {
    fn lookup(&self, name: &str) -> Option<&Type> {
        self.scopes.iter().rev().flat_map(|s| s.iter().rev()).find(|(n, _)| n == name).map(|(_, t)| t)
    }
    fn names(&self) -> impl Iterator<Item = &str> {
        self.scopes.iter().flat_map(|s| s.iter().map(|(n, _)| n.as_str()))
    }
    fn declare(&mut self, name: &str, t: Type, pos: Pos) -> Result<(), Error> {
        if BUILTINS.contains(&name) || self.prog.func(name).is_some() {
            return Err(err(pos, &alloc::format!("'{name}' is already a function's name"), "choose another variable name"));
        }
        if self.scopes.last().unwrap().iter().any(|(n, _)| n == name) {
            return Err(err(pos, &alloc::format!("'{name}' is already declared here"), "assign to it with name = value, without let"));
        }
        self.scopes.last_mut().unwrap().push((name.into(), t));
        Ok(())
    }

    fn block(&mut self, stmts: &[Stmt]) -> Result<(), Error> {
        self.scopes.push(Vec::new());
        for s in stmts {
            self.stmt(s)?;
        }
        self.scopes.pop();
        Ok(())
    }

    fn stmt(&mut self, s: &Stmt) -> Result<(), Error> {
        match s {
            Stmt::Let { name, ty, value, pos } => {
                let t = self.expr(value, ty.as_ref())?;
                if let Some(want) = ty {
                    if *want != t {
                        return Err(err(value.pos, &alloc::format!("'{name}' is declared {} but this is {}", want.name(), t.name()), ""));
                    }
                }
                if t == Type::Void {
                    return Err(err(value.pos, "this gives no value", ""));
                }
                self.declare(name, t, *pos)
            }
            Stmt::Assign { name, index, value, pos } => {
                let Some(t) = self.lookup(name).cloned() else {
                    return Err(err(*pos, &alloc::format!("unknown variable '{name}'"), "declare it first: let name = value"));
                };
                if matches!(t, Type::Read(_) | Type::Change(_)) {
                    return Err(err(*pos, "capabilities can't be reassigned", ""));
                }
                let target = match index {
                    None => t,
                    Some(i) => match t {
                        Type::List(e) => {
                            self.want(i, &Type::Num, "a list index")?;
                            *e
                        }
                        Type::Map(e) => {
                            self.want(i, &Type::Text, "a map key")?;
                            *e
                        }
                        other => return Err(err(*pos, &alloc::format!("{} can't be indexed", other.name()), "")),
                    },
                };
                let got = self.expr(value, Some(&target))?;
                if got != target {
                    return Err(err(value.pos, &alloc::format!("this is {} but '{name}' holds {}", got.name(), target.name()), hint_convert(&got, &target)));
                }
                Ok(())
            }
            Stmt::Expr(e) => {
                let t = self.expr(e, None)?;
                if t != Type::Void && !matches!(e.kind, ExprKind::Call(..) | ExprKind::Method(..)) {
                    return Err(err(e.pos, "this value isn't used", "assign it with let, or return it"));
                }
                Ok(())
            }
            Stmt::If { cond, then, otherwise } => {
                self.want(cond, &Type::Bool, "a condition")?;
                self.block(then)?;
                self.block(otherwise)
            }
            Stmt::For { var, iter, body, pos } => {
                let elem = match self.expr(iter, None)? {
                    Type::List(e) => *e,
                    Type::Map(_) => Type::Text,
                    other => return Err(err(iter.pos, &alloc::format!("can't loop over {}", other.name()), "loop over a list, a map's keys, or range(a, b)")),
                };
                self.scopes.push(Vec::new());
                self.declare(var, elem, *pos)?;
                self.loops += 1;
                for s in body {
                    self.stmt(s)?;
                }
                self.loops -= 1;
                self.scopes.pop();
                Ok(())
            }
            Stmt::While { cond, body } => {
                self.want(cond, &Type::Bool, "a condition")?;
                self.loops += 1;
                self.block(body)?;
                self.loops -= 1;
                Ok(())
            }
            Stmt::Break(pos) | Stmt::Continue(pos) => {
                if self.loops == 0 {
                    return Err(err(*pos, "break and continue only work inside a loop", ""));
                }
                Ok(())
            }
            Stmt::Return(v, pos) => {
                let ret = self.ret.clone();
                match (v, &ret) {
                    (None, Type::Void) => Ok(()),
                    (None, t) => Err(err(*pos, &alloc::format!("this must return {}", t.name()), "")),
                    (Some(e), Type::Void) => Err(err(e.pos, "this function returns nothing", "declare it with -> type to return a value")),
                    (Some(e), t) => {
                        let got = self.expr(e, Some(t))?;
                        if got != *t {
                            return Err(err(e.pos, &alloc::format!("this returns {} but the function returns {}", got.name(), t.name()), hint_convert(&got, t)));
                        }
                        Ok(())
                    }
                }
            }
        }
    }

    fn want(&mut self, e: &Expr, t: &Type, what: &str) -> Result<(), Error> {
        let got = self.expr(e, Some(t))?;
        if got != *t {
            return Err(err(e.pos, &alloc::format!("{what} must be {}, this is {}", t.name(), got.name()), hint_convert(&got, t)));
        }
        Ok(())
    }

    fn expr(&mut self, e: &Expr, expected: Option<&Type>) -> Result<Type, Error> {
        let t = self.expr_type(e, expected)?;
        self.types.insert(key(e), t.clone());
        Ok(t)
    }

    fn expr_type(&mut self, e: &Expr, expected: Option<&Type>) -> Result<Type, Error> {
        Ok(match &e.kind {
            ExprKind::Num(_) => Type::Num,
            ExprKind::Str(_) => Type::Text,
            ExprKind::Bool(_) => Type::Bool,
            ExprKind::Var(n) => match self.lookup(n) {
                Some(t) => t.clone(),
                None => {
                    let hint = closest(n, self.names().chain(BUILTINS.iter().copied()));
                    return Err(err(e.pos, &alloc::format!("unknown name '{n}'"), &hint));
                }
            },
            ExprKind::List(items) => {
                let Some(first) = items.first() else {
                    return match expected {
                        Some(t @ Type::List(_)) => Ok(t.clone()),
                        _ => Err(err(e.pos, "an empty list needs its type", "let xs: [num] = []")),
                    };
                };
                let want = match expected {
                    Some(Type::List(t)) => Some((**t).clone()),
                    _ => None,
                };
                let t = self.expr(first, want.as_ref())?;
                for i in &items[1..] {
                    self.want(i, &t, "every item of a list")?;
                }
                list(t)
            }
            ExprKind::Props(fields) => {
                for (k, v) in fields {
                    let t = self.expr(v, None)?;
                    if !t.is_scalar() {
                        return Err(err(v.pos, &alloc::format!("'{k}' is {}; properties hold num, text or bool", t.name()), ""));
                    }
                }
                Type::Props
            }
            ExprKind::Unary(op, x) => {
                if *op == "not" {
                    self.want(x, &Type::Bool, "not's operand")?;
                    Type::Bool
                } else {
                    self.want(x, &Type::Num, "a negated value")?;
                    Type::Num
                }
            }
            ExprKind::Binary(op, l, r) => {
                let lt = self.expr(l, None)?;
                match *op {
                    "and" | "or" => {
                        if lt != Type::Bool {
                            return Err(err(l.pos, &alloc::format!("{op} needs bool on both sides, this is {}", lt.name()), ""));
                        }
                        self.want(r, &Type::Bool, &alloc::format!("{op}'s right side"))?;
                        Type::Bool
                    }
                    "==" | "!=" => {
                        let rt = self.expr(r, Some(&lt))?;
                        if lt != rt || !lt.is_scalar() {
                            return Err(err(e.pos, &alloc::format!("can't compare {} with {}", lt.name(), rt.name()), hint_convert(&rt, &lt)));
                        }
                        Type::Bool
                    }
                    "<" | "<=" | ">" | ">=" => {
                        let rt = self.expr(r, Some(&lt))?;
                        if lt != rt || !matches!(lt, Type::Num | Type::Text) {
                            return Err(err(e.pos, &alloc::format!("can't order {} and {}", lt.name(), rt.name()), "compare two nums, or two texts (dates compare as text)"));
                        }
                        Type::Bool
                    }
                    "+" => {
                        let rt = self.expr(r, Some(&lt))?;
                        match (&lt, &rt) {
                            (Type::Num, Type::Num) => Type::Num,
                            (Type::Text, Type::Text) => Type::Text,
                            (Type::List(a), Type::List(b)) if a == b => lt.clone(),
                            (Type::Text, _) | (_, Type::Text) => return Err(err(e.pos, &alloc::format!("can't add {} and {}", lt.name(), rt.name()), "turn the number into text first: \"km: \" + text(n)")),
                            _ => return Err(err(e.pos, &alloc::format!("can't add {} and {}", lt.name(), rt.name()), "")),
                        }
                    }
                    _ => {
                        let rt = self.expr(r, Some(&Type::Num))?;
                        if lt != Type::Num || rt != Type::Num {
                            return Err(err(e.pos, &alloc::format!("{op} works on nums, not {} and {}", lt.name(), rt.name()), if lt == Type::Text || rt == Type::Text { "read a number from text with num(t)" } else { "" }));
                        }
                        Type::Num
                    }
                }
            }
            ExprKind::Index(base, idx) => match self.expr(base, None)? {
                Type::List(t) => {
                    self.want(idx, &Type::Num, "a list index")?;
                    *t
                }
                Type::Map(t) => {
                    self.want(idx, &Type::Text, "a map key")?;
                    *t
                }
                Type::Text => return Err(err(e.pos, "text can't be indexed", "use slice(t, start, end), or words(t)[i]")),
                other => return Err(err(e.pos, &alloc::format!("{} can't be indexed", other.name()), "")),
            },
            ExprKind::Field(base, name) => match self.expr(base, None)? {
                Type::Obj => match name.as_str() {
                    "id" => Type::Num,
                    _ => Type::Text,
                },
                other => {
                    return Err(err(e.pos, &alloc::format!("{} has no property '{name}'", other.name()), if matches!(other, Type::List(_) | Type::Text | Type::Map(_)) { "use len(x) for the length" } else { "" }));
                }
            },
            ExprKind::Method(base, name, args) => self.method(e.pos, base, name, args)?,
            ExprKind::Call(name, args) => self.call(e.pos, name, args, expected)?,
        })
    }

    fn method(&mut self, pos: Pos, base: &Expr, name: &str, args: &[Expr]) -> Result<Type, Error> {
        let bt = self.expr(base, None)?;
        let arity = |n: usize| -> Result<(), Error> {
            if args.len() != n {
                return Err(err(pos, &alloc::format!("{}.{name} takes {n} argument{}", bt.name(), if n == 1 { "" } else { "s" }), ""));
            }
            Ok(())
        };
        let options: &[&str] = match &bt {
            Type::Obj => &["content", "has", "get"],
            Type::Read(_) => &["all", "find"],
            Type::Change(_) => &["set", "create", "delete", "append"],
            Type::List(_) => &["push"],
            _ => &[],
        };
        if !options.contains(&name) {
            let hint = if options.is_empty() { String::from("use the builtin functions, such as len(x) or lower(t)") } else { alloc::format!("{} has {}", bt.name(), options.join(", ")) };
            return Err(err(pos, &alloc::format!("{} has no method '{name}'", bt.name()), &hint));
        }
        match (&bt, name) {
            (Type::Obj, "content") => {
                arity(0)?;
                Ok(Type::Text)
            }
            (Type::Obj, "has") => {
                arity(1)?;
                self.want(&args[0], &Type::Text, "a property name")?;
                Ok(Type::Bool)
            }
            (Type::Obj, _) => {
                arity(1)?;
                self.want(&args[0], &Type::Text, "a property name")?;
                Ok(Type::Text)
            }
            (Type::Read(_), "all") => {
                arity(0)?;
                Ok(list(Type::Obj))
            }
            (Type::Read(_), _) => {
                arity(1)?;
                self.want(&args[0], &Type::Text, "a query")?;
                Ok(list(Type::Obj))
            }
            (Type::Change(_), "set") => {
                arity(3)?;
                self.want(&args[0], &Type::Obj, "the object")?;
                self.want(&args[1], &Type::Text, "the property name")?;
                let t = self.expr(&args[2], None)?;
                if !t.is_scalar() {
                    return Err(err(args[2].pos, &alloc::format!("a property holds num, text or bool, not {}", t.name()), ""));
                }
                Ok(Type::Void)
            }
            (Type::Change(_), "create") => {
                if args.is_empty() || args.len() > 2 {
                    return Err(err(pos, "create takes the properties, and optionally the text content", "out.create({name: \"workout\", date: d})"));
                }
                self.want(&args[0], &Type::Props, "the properties")?;
                if let Some(c) = args.get(1) {
                    self.want(c, &Type::Text, "the content")?;
                }
                Ok(Type::Void)
            }
            (Type::Change(_), "delete") => {
                arity(1)?;
                self.want(&args[0], &Type::Obj, "the object")?;
                Ok(Type::Void)
            }
            (Type::Change(_), _) => {
                arity(2)?;
                self.want(&args[0], &Type::Obj, "the object")?;
                self.want(&args[1], &Type::Text, "the text to append")?;
                Ok(Type::Void)
            }
            (Type::List(t), _) => {
                arity(1)?;
                if !matches!(base.kind, ExprKind::Var(_)) {
                    return Err(err(pos, "push needs a variable", "let xs = ...; xs.push(x)"));
                }
                let t = (**t).clone();
                self.want(&args[0], &t, "the pushed item")?;
                Ok(Type::Void)
            }
            _ => unreachable!(),
        }
    }

    fn call(&mut self, pos: Pos, name: &str, args: &[Expr], expected: Option<&Type>) -> Result<Type, Error> {
        if let Some(f) = self.prog.func(name) {
            if f.skill {
                return Err(err(pos, "the skill is the entry point and can't be called", "move shared code into an fn"));
            }
            if args.len() != f.params.len() {
                return Err(err(pos, &alloc::format!("{name} takes {} argument{}", f.params.len(), if f.params.len() == 1 { "" } else { "s" }), ""));
            }
            for (a, (pn, pt)) in args.iter().zip(&f.params) {
                self.want(a, pt, &alloc::format!("{name}'s '{pn}'"))?;
            }
            return Ok(f.ret.clone());
        }
        let mut ts = Vec::new();
        // Arguments are checked first, except where the expected type matters.
        let n = args.len();
        let bad = |want: &str| err(pos, &alloc::format!("{name}({want})"), "");
        let arg = |c: &mut Self, i: usize, exp: Option<&Type>| c.expr(&args[i], exp);
        if !BUILTINS.contains(&name) {
            let hint = closest(name, BUILTINS.iter().copied().chain(self.prog.funcs.iter().map(|f| f.name.as_str())));
            return Err(err(pos, &alloc::format!("unknown function '{name}'"), &hint));
        }
        if name == "map" {
            if n != 0 {
                return Err(bad(""));
            }
            return match expected {
                Some(t @ Type::Map(_)) => Ok(t.clone()),
                _ => Err(err(pos, "map() needs its type", "let totals: map<num> = map()")),
            };
        }
        for i in 0..n {
            let exp = match (name, i) {
                ("sum" | "min" | "max", 0) if n == 1 => Some(list(Type::Num)),
                _ => None,
            };
            ts.push(arg(self, i, exp.as_ref())?);
        }
        use Type::*;
        let t = |i: usize| ts.get(i).cloned().unwrap_or(Void);
        let sig = |want: &[Type]| ts.len() == want.len() && ts.iter().zip(want).all(|(a, b)| a == b);
        let out = match name {
            "len" if n == 1 && matches!(t(0), Text | List(_) | Map(_)) => Num,
            "text" if n == 1 && t(0).is_scalar() => Text,
            "num" if n == 1 && matches!(t(0), Text | Num) => Num,
            "is_num" | "is_date" | "trim" | "lower" | "upper" | "lines" | "words" | "weekday" if sig(&[Text]) => match name {
                "is_num" | "is_date" => Bool,
                "lines" | "words" => list(Text),
                _ => Text,
            },
            "round" if sig(&[Num]) || sig(&[Num, Num]) => Num,
            "abs" | "floor" if sig(&[Num]) => Num,
            "min" | "max" if sig(&[Num, Num]) || sig(&[list(Num)]) => Num,
            "sum" if sig(&[list(Num)]) => Num,
            "split" if sig(&[Text, Text]) => list(Text),
            "join" if sig(&[list(Text), Text]) => Text,
            "contains" if sig(&[Text, Text]) => Bool,
            "contains" if n == 2 && matches!(&t(0), List(e) if **e == t(1) && t(1).is_scalar()) => Bool,
            "starts_with" | "ends_with" if sig(&[Text, Text]) => Bool,
            "replace" if sig(&[Text, Text, Text]) => Text,
            "slice" if n == 3 && matches!(t(0), Text | List(_)) && t(1) == Num && t(2) == Num => t(0),
            "range" if sig(&[Num, Num]) => list(Num),
            "sort" | "reverse" if n == 1 && matches!(&t(0), List(e) if matches!(**e, Num | Text) || name == "reverse") => t(0),
            "keys" if n == 1 && matches!(t(0), Map(_)) => list(Text),
            "has" if n == 2 && matches!(t(0), Map(_)) && t(1) == Text => Bool,
            "today" if n == 0 => Text,
            "arg" if sig(&[Text]) => Text,
            "date_add" if sig(&[Text, Num]) => Text,
            "days_between" if sig(&[Text, Text]) => Num,
            _ => {
                let got: Vec<String> = ts.iter().map(|t| t.name()).collect();
                let usage = match name {
                    "len" => "len(text or list or map)",
                    "num" => "num(text): reads a number; is_num(t) says whether it can",
                    "round" => "round(n) or round(n, decimals)",
                    "min" | "max" => "min(a, b) or min(list of nums)",
                    "split" => "split(text, separator)",
                    "join" => "join(list of text, separator)",
                    "contains" => "contains(text, part) or contains(list, item)",
                    "replace" => "replace(text, old, new)",
                    "slice" => "slice(text or list, start, end)",
                    "sort" => "sort(list of num or text)",
                    "has" => "has(map, key); objects use o.has(key)",
                    "date_add" => "date_add(date, days)",
                    "arg" => "arg(\"field\"): what the person typed in that field of an app's form",
                    "days_between" => "days_between(from date, to date)",
                    _ => "",
                };
                return Err(err(pos, &alloc::format!("{name} can't take ({})", got.join(", ")), usage));
            }
        };
        Ok(out)
    }
}

fn hint_convert(got: &Type, want: &Type) -> &'static str {
    match (got, want) {
        (Type::Text, Type::Num) => "read a number from text with num(t)",
        (Type::Num, Type::Text) => "write a number as text with text(n)",
        _ => "",
    }
}

fn returns(stmts: &[Stmt]) -> bool {
    match stmts.last() {
        Some(Stmt::Return(..)) => true,
        Some(Stmt::If { then, otherwise, .. }) => returns(then) && returns(otherwise),
        _ => false,
    }
}

pub fn check(prog: &Program) -> Result<Types, Error> {
    let mut types = Types::new();
    for f in &prog.funcs {
        if BUILTINS.contains(&f.name.as_str()) {
            return Err(err(f.pos, &alloc::format!("'{}' is a builtin's name", f.name), "choose another name"));
        }
        let mut c = Checker { prog, scopes: alloc::vec![Vec::new()], ret: f.ret.clone(), loops: 0, types: &mut types };
        for (name, t) in &f.params {
            if f.skill && !matches!(t, Type::Read(_) | Type::Change(_)) {
                return Err(err(f.pos, &alloc::format!("the skill's parameter '{name}' is {}", t.name()), "a skill's parameters are the capabilities it needs: Read<type> or Change<type>"));
            }
            c.declare(name, t.clone(), f.pos)?;
        }
        if matches!(f.ret, Type::Read(_) | Type::Change(_)) {
            return Err(err(f.pos, "capabilities can't be returned", ""));
        }
        c.block(&f.body)?;
        if f.ret != Type::Void && !returns(&f.body) {
            return Err(err(f.pos, &alloc::format!("{} must end by returning {}", f.name, f.ret.name()), "end with return value (in every branch of a final if/else)"));
        }
    }
    Ok(types)
}
