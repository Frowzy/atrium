//! The baseline native tier (DESIGN.md §5.9): one pass from the checked
//! syntax tree to x86-64 machine code, tested against the interpreter.
//!
//! Numbers and booleans live in registers and frame slots and are computed
//! natively: arithmetic with overflow checks, comparisons, control flow, the
//! program's own function calls, and fuel. Everything else — texts, lists,
//! maps, objects, capabilities — is a *handle* into the run's arena, and
//! operations on them go through one bridge back into Rust, the same code
//! the interpreter runs. A per-call-site table says what each bridge call
//! is, so machine code carries only small integers.
//!
//! Value semantics without copying on every read: a variable owns its handle;
//! reading a variable lends the handle (`len(xs)`, `xs[i]`, `o.title` don't
//! copy); a copy is made only where a value would otherwise be shared —
//! stored in another variable, passed to a function, returned, or iterated.
//! Handles made while evaluating a statement are swept when it ends, unless a
//! variable kept them.
//!
//! The caller supplies executable memory: on the host, an mmap'd page made
//! read+execute after the code is copied in; in Atrium, a sealed code object
//! from Keel. Machine code is never writable while it can run (W^X).

use crate::ast::*;
use crate::check::{key, Types};
use crate::run::{index_of, rt, Machine, Value};
use crate::{num, Error, Host, Limits, Outcome, Pos, Skill};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// What a value is at machine level.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ty {
    Num,
    Bool,
    Heap,
    Void,
}

fn ty(t: &Type) -> Ty {
    match t {
        Type::Num => Ty::Num,
        Type::Bool => Ty::Bool,
        Type::Void => Ty::Void,
        _ => Ty::Heap,
    }
}

/// One bridge call site. `a` below is the arguments in the order the code
/// pushed them.
#[derive(Debug)]
enum Site {
    /// Overflow, fuel, recursion depth.
    Raise(Error),
    Str(String),
    Builtin { pos: Pos, name: String, args: Vec<Ty> },
    /// a = [base, args..].
    Method { pos: Pos, qpos: Pos, name: String, args: Vec<Ty> },
    /// a = [list, item].
    Push { pos: Pos, item: Ty },
    /// Heap comparisons and joins, and num * / %. a = [l, r].
    Binary { pos: Pos, op: &'static str, arg: Ty },
    /// a = [base, key]; `pos` is the key's.
    Index { pos: Pos, ret: Ty },
    Field(String),
    List { pos: Pos, items: Vec<Ty> },
    Props { keys: Vec<String>, items: Vec<Ty> },
    Clone,
    /// A function argument or return value: no sweep frees it.
    Keep,
    /// A returned value becomes the caller's temporary.
    Temp,
    /// a = [new, old]: a variable takes `new` and lets `old` go.
    Replace,
    Release,
    /// The frame's heap slots, at the function's end (rdx = rbp).
    ReleaseSlots(Vec<usize>),
    /// Where this frame's temporaries start.
    Mark,
    /// a = [mark].
    Sweep,
    /// a = [value, key, container].
    IndexAssign { pos: Pos, kpos: Pos, val: Ty },
    /// a = [list or map] → an owned list to iterate.
    ForPrep,
    /// a = [list] → its length, as a plain count.
    Len,
    /// a = [list, i].
    IterGet(Ty),
}

/// Machine code plus its call-site table.
pub struct Code {
    pub bytes: Vec<u8>,
    entry: usize,
    sites: Vec<Site>,
    ret: Ty,
    nparams: usize,
}

impl Code {
    /// Offset of the entry point in `bytes`.
    pub fn entry(&self) -> usize {
        self.entry
    }
}

// ---- the context the code runs with (r15) ----

#[repr(C)]
struct Ctx {
    fuel: u64,
    err: u64,
    saved_rsp: u64,
    depth: u64,
    bridge: usize,
    rt: *mut (),
}
const FUEL: i32 = 0;
const ERR: i32 = 8;
const SAVED: i32 = 16;
const DEPTH: i32 = 24;
const BRIDGE: i32 = 32;

const RAX: u8 = 0;
const RCX: u8 = 1;
const RBP: u8 = 5;

// ---- the assembler ----

#[derive(Default)]
struct Asm {
    code: Vec<u8>,
    labels: Vec<Option<usize>>,
    fixups: Vec<(usize, usize)>,
}

impl Asm {
    fn b(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }
    fn d32(&mut self, v: i32) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }
    fn label(&mut self) -> usize {
        self.labels.push(None);
        self.labels.len() - 1
    }
    fn bind(&mut self, l: usize) {
        self.labels[l] = Some(self.code.len());
    }
    fn rel(&mut self, l: usize) {
        self.fixups.push((self.code.len(), l));
        self.d32(0);
    }
    fn jmp(&mut self, l: usize) {
        self.b(&[0xE9]);
        self.rel(l);
    }
    fn jcc(&mut self, cc: u8, l: usize) {
        self.b(&[0x0F, 0x80 + cc]);
        self.rel(l);
    }
    fn call(&mut self, l: usize) {
        self.b(&[0xE8]);
        self.rel(l);
    }
    /// REX.W op /r with [base + disp32] (base is rbp or r15).
    fn mem(&mut self, op: u8, reg: u8, base: u8, disp: i32) {
        self.b(&[0x48 | ((reg >> 3) << 2) | (base >> 3), op, 0x80 | ((reg & 7) << 3) | (base & 7)]);
        self.d32(disp);
    }
    fn load(&mut self, reg: u8, base: u8, disp: i32) {
        self.mem(0x8B, reg, base, disp);
    }
    fn store(&mut self, base: u8, disp: i32, reg: u8) {
        self.mem(0x89, reg, base, disp);
    }
    /// push qword [base + disp].
    fn push_mem(&mut self, base: u8, disp: i32) {
        if base >= 8 {
            self.b(&[0x41]);
        }
        self.b(&[0xFF, 0x80 | (6 << 3) | (base & 7)]);
        self.d32(disp);
    }
    fn push_rax(&mut self) {
        self.b(&[0x50]);
    }
    fn pop_rax(&mut self) {
        self.b(&[0x58]);
    }
    fn mov_rax(&mut self, v: i64) {
        if (0..=u32::MAX as i64).contains(&v) {
            self.b(&[0xB8]);
            self.code.extend_from_slice(&(v as u32).to_le_bytes());
        } else {
            self.b(&[0x48, 0xB8]);
            self.code.extend_from_slice(&v.to_le_bytes());
        }
    }
    fn finish(mut self) -> Vec<u8> {
        for (at, l) in core::mem::take(&mut self.fixups) {
            let target = self.labels[l].expect("bound label") as i64;
            let v = (target - (at as i64 + 4)) as i32;
            self.code[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        self.code
    }
}

// ---- code generation ----

struct Gen<'a> {
    a: Asm,
    sites: Vec<Site>,
    types: &'a Types,
    funcs: BTreeMap<&'a str, usize>,
    fail: usize,
    scopes: Vec<Vec<(&'a str, usize, Ty)>>,
    nslots: usize,
    heap_slots: Vec<usize>,
    mark: usize,
    loops: Vec<(usize, usize)>,
    ret: usize,
}

fn slot(s: usize) -> i32 {
    -8 * (s as i32 + 1)
}

impl<'a> Gen<'a> {
    fn t(&self, e: &Expr) -> Ty {
        self.types.get(&key(e)).map_or(Ty::Void, ty)
    }
    fn site(&mut self, s: Site) -> u32 {
        self.sites.push(s);
        (self.sites.len() - 1) as u32
    }

    /// Calls the bridge with `n` pushed arguments; the result is in rax.
    fn bridge(&mut self, s: Site, n: usize) {
        let id = self.site(s);
        // mov rdi, r15; mov esi, id; mov rdx, rsp; mov ecx, n
        self.a.b(&[0x4C, 0x89, 0xFF, 0xBE]);
        self.a.d32(id as i32);
        self.a.b(&[0x48, 0x89, 0xE2, 0xB9]);
        self.a.d32(n as i32);
        self.call_out();
        if n > 0 {
            self.a.b(&[0x48, 0x81, 0xC4]); // add rsp, 8n
            self.a.d32(8 * n as i32);
        }
    }
    /// The aligned call into Rust, then the error check.
    fn call_out(&mut self) {
        // mov rbx, rsp; and rsp, -16; call [r15+BRIDGE]; mov rsp, rbx
        self.a.b(&[0x48, 0x89, 0xE3, 0x48, 0x83, 0xE4, 0xF0, 0x41, 0xFF, 0x97]);
        self.a.d32(BRIDGE);
        self.a.b(&[0x48, 0x89, 0xDC]);
        // cmp qword [r15+ERR], 0; jne fail
        self.a.b(&[0x49, 0x83, 0xBF]);
        self.a.d32(ERR);
        self.a.b(&[0x00]);
        self.a.jcc(5, self.fail);
    }
    /// `jcc` over a raise: if the condition `ok_cc` holds, carry on.
    fn raise_unless(&mut self, ok_cc: u8, e: Error) {
        let ok = self.a.label();
        self.a.jcc(ok_cc, ok);
        self.bridge(Site::Raise(e), 0);
        self.a.bind(ok);
    }
    fn fuel(&mut self, n: u64, pos: Pos) {
        if n == 0 {
            return;
        }
        // sub qword [r15+FUEL], n; jae ok
        self.a.b(&[0x49, 0x81, 0xAF]);
        self.a.d32(FUEL);
        self.a.d32(n.min(i32::MAX as u64) as i32);
        self.raise_unless(3, Error::new(pos, "fuel", "the skill ran out of fuel", "it may loop forever, or do far more work than needed"));
    }

    fn new_slot(&mut self) -> usize {
        self.nslots += 1;
        self.nslots - 1
    }
    fn declare(&mut self, name: &'a str, t: Ty) -> usize {
        let s = self.new_slot();
        if t == Ty::Heap {
            self.heap_slots.push(s);
        }
        self.scopes.last_mut().unwrap().push((name, s, t));
        s
    }
    fn var(&self, name: &str) -> (usize, Ty) {
        self.scopes.iter().rev().flat_map(|s| s.iter().rev()).find(|(n, ..)| *n == name).map(|(_, s, t)| (*s, *t)).expect("checked: declared")
    }

    fn func(&mut self, f: &'a Func) {
        let l = self.funcs[f.name.as_str()];
        self.a.bind(l);
        self.scopes = vec![Vec::new()];
        self.nslots = 0;
        self.heap_slots.clear();
        self.loops.clear();
        self.ret = self.a.label();
        // push rbp; mov rbp, rsp; sub rsp, FRAME
        self.a.b(&[0x55, 0x48, 0x89, 0xE5, 0x48, 0x81, 0xEC]);
        let frame_at = self.a.code.len();
        self.a.d32(0);
        // xor eax, eax; mov rdi, rsp; mov ecx, WORDS; rep stosq
        self.a.b(&[0x31, 0xC0, 0x48, 0x89, 0xE7, 0xB9]);
        let words_at = self.a.code.len();
        self.a.d32(0);
        self.a.b(&[0xF3, 0x48, 0xAB]);
        let n = f.params.len();
        for (i, (name, t)) in f.params.iter().enumerate() {
            let s = self.declare(name, ty(t));
            self.a.load(RAX, RBP, 16 + 8 * (n - 1 - i) as i32);
            self.a.store(RBP, slot(s), RAX);
        }
        self.mark = self.new_slot();
        self.bridge(Site::Mark, 0);
        self.a.store(RBP, slot(self.mark), RAX);
        self.block(&f.body);
        self.a.b(&[0x31, 0xC0]);
        self.a.bind(self.ret);
        self.a.push_rax();
        let id = self.site(Site::ReleaseSlots(self.heap_slots.clone()));
        // mov rdi, r15; mov esi, id; mov rdx, rbp; xor ecx, ecx
        self.a.b(&[0x4C, 0x89, 0xFF, 0xBE]);
        self.a.d32(id as i32);
        self.a.b(&[0x48, 0x89, 0xEA, 0x31, 0xC9]);
        self.call_out();
        self.a.pop_rax();
        self.a.b(&[0xC9, 0xC3]); // leave; ret
        let size = (self.nslots * 8).div_ceil(16) * 16;
        self.a.code[frame_at..frame_at + 4].copy_from_slice(&(size as i32).to_le_bytes());
        self.a.code[words_at..words_at + 4].copy_from_slice(&((size / 8) as i32).to_le_bytes());
    }

    fn block(&mut self, stmts: &'a [Stmt]) {
        self.scopes.push(Vec::new());
        for s in stmts {
            self.stmt(s);
        }
        self.scopes.pop();
    }

    /// Frees this statement's temporaries; rax survives.
    fn sweep(&mut self, keep_rax: bool) {
        if keep_rax {
            self.a.push_rax();
        }
        self.a.push_mem(RBP, slot(self.mark));
        self.bridge(Site::Sweep, 1);
        if keep_rax {
            self.a.pop_rax();
        }
    }
    fn heapy(&self, e: &Expr) -> bool {
        let mut any = false;
        walk(e, &mut |x| any |= self.t(x) == Ty::Heap);
        any
    }

    fn stmt(&mut self, s: &'a Stmt) {
        match s {
            Stmt::Let { name, value, pos, .. } => {
                self.fuel(1 + count(value), *pos);
                let t = self.t(value);
                self.value(value);
                let s = self.declare(name, t);
                self.store_var(s, t);
                if self.heapy(value) {
                    self.sweep(false);
                }
            }
            Stmt::Assign { name, index: None, value, pos } => {
                self.fuel(1 + count(value), *pos);
                let (s, t) = self.var(name);
                self.value(value);
                self.store_var(s, t);
                if self.heapy(value) {
                    self.sweep(false);
                }
            }
            Stmt::Assign { name, index: Some(i), value, pos } => {
                self.fuel(1 + count(value) + count(i), *pos);
                let (s, _) = self.var(name);
                let val = self.t(value);
                self.expr(value);
                self.a.push_rax();
                self.expr(i);
                self.a.push_rax();
                self.a.push_mem(RBP, slot(s));
                self.bridge(Site::IndexAssign { pos: *pos, kpos: i.pos, val }, 3);
                self.sweep(false);
            }
            Stmt::Expr(e) => {
                self.fuel(count(e), e.pos);
                self.expr(e);
                if self.heapy(e) {
                    self.sweep(false);
                }
            }
            Stmt::If { cond, then, otherwise } => {
                self.fuel(count(cond), cond.pos);
                self.cond(cond);
                let (no, end) = (self.a.label(), self.a.label());
                self.a.jcc(4, no);
                self.block(then);
                self.a.jmp(end);
                self.a.bind(no);
                self.block(otherwise);
                self.a.bind(end);
            }
            Stmt::While { cond, body } => {
                let (top, end) = (self.a.label(), self.a.label());
                self.a.bind(top);
                self.fuel(1 + count(cond), cond.pos);
                self.cond(cond);
                self.a.jcc(4, end);
                self.loops.push((top, end));
                self.block(body);
                self.loops.pop();
                self.a.jmp(top);
                self.a.bind(end);
            }
            Stmt::For { var, iter, body, pos } => {
                self.fuel(count(iter), iter.pos);
                let elem = match self.types.get(&key(iter)) {
                    Some(Type::List(t)) => ty(t),
                    _ => Ty::Heap,
                };
                let list = self.new_slot();
                self.heap_slots.push(list);
                let (idx, len) = (self.new_slot(), self.new_slot());
                self.value(iter);
                self.a.push_rax();
                self.bridge(Site::ForPrep, 1);
                self.a.store(RBP, slot(list), RAX);
                self.sweep(false);
                self.a.push_mem(RBP, slot(list));
                self.bridge(Site::Len, 1);
                self.a.store(RBP, slot(len), RAX);
                self.a.b(&[0x48, 0xC7, 0x85]); // mov qword [rbp+idx], 0
                self.a.d32(slot(idx));
                self.a.d32(0);
                let (top, next, end) = (self.a.label(), self.a.label(), self.a.label());
                self.a.bind(top);
                self.a.load(RAX, RBP, slot(idx));
                self.a.load(RCX, RBP, slot(len));
                self.a.b(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
                self.a.jcc(0xD, end); // jge
                self.fuel(1, *pos);
                self.a.push_mem(RBP, slot(list));
                self.a.push_mem(RBP, slot(idx));
                self.bridge(Site::IterGet(elem), 2);
                self.scopes.push(Vec::new());
                let v = self.declare(var, elem);
                self.store_var(v, elem);
                self.loops.push((next, end));
                self.block(body);
                self.loops.pop();
                self.scopes.pop();
                self.a.bind(next);
                self.a.b(&[0x48, 0xFF, 0x85]); // inc qword [rbp+idx]
                self.a.d32(slot(idx));
                self.a.jmp(top);
                self.a.bind(end);
                self.a.push_mem(RBP, slot(list));
                self.bridge(Site::Release, 1);
                self.a.b(&[0x48, 0xC7, 0x85]);
                self.a.d32(slot(list));
                self.a.d32(0);
            }
            Stmt::Break(_) => {
                let (_, end) = *self.loops.last().expect("checked");
                self.a.jmp(end);
            }
            Stmt::Continue(_) => {
                let (next, _) = *self.loops.last().expect("checked");
                self.a.jmp(next);
            }
            Stmt::Return(v, pos) => {
                match v {
                    Some(e) => {
                        self.fuel(count(e), *pos);
                        let t = self.t(e);
                        self.value(e);
                        if t == Ty::Heap {
                            self.a.push_rax();
                            self.bridge(Site::Keep, 1);
                        }
                        self.sweep(true);
                    }
                    None => self.a.b(&[0x31, 0xC0]),
                }
                self.a.jmp(self.ret);
            }
        }
    }

    /// A condition, swept, as flags for `test rax, rax`.
    fn cond(&mut self, e: &'a Expr) {
        self.expr(e);
        if self.heapy(e) {
            self.sweep(true);
        }
        self.a.b(&[0x48, 0x85, 0xC0]);
    }

    /// Stores rax in a variable: a heap value is kept and the old one let go.
    fn store_var(&mut self, s: usize, t: Ty) {
        if t == Ty::Heap {
            self.a.push_rax();
            self.a.push_mem(RBP, slot(s));
            self.bridge(Site::Replace, 2);
        }
        self.a.store(RBP, slot(s), RAX);
    }

    /// An expression whose value will be shared: a variable's is copied.
    fn value(&mut self, e: &'a Expr) {
        self.expr(e);
        if self.t(e) == Ty::Heap && matches!(e.kind, ExprKind::Var(_)) {
            self.a.push_rax();
            self.bridge(Site::Clone, 1);
        }
    }

    fn args(&mut self, args: &'a [Expr]) -> Vec<Ty> {
        let mut tys = Vec::new();
        for x in args {
            self.expr(x);
            self.a.push_rax();
            tys.push(self.t(x));
        }
        tys
    }

    fn expr(&mut self, e: &'a Expr) {
        let pos = e.pos;
        let big = || rt(pos, "number too large", "");
        match &e.kind {
            ExprKind::Num(n) => self.a.mov_rax(*n),
            ExprKind::Bool(b) => self.a.mov_rax(*b as i64),
            ExprKind::Str(s) => self.bridge(Site::Str(s.clone()), 0),
            ExprKind::Var(n) => {
                let (s, _) = self.var(n);
                self.a.load(RAX, RBP, slot(s));
            }
            ExprKind::List(items) => {
                let items_t = self.args(items);
                let n = items.len();
                self.bridge(Site::List { pos, items: items_t }, n);
            }
            ExprKind::Props(fields) => {
                let mut keys = Vec::new();
                let mut items = Vec::new();
                for (k, v) in fields {
                    self.expr(v);
                    self.a.push_rax();
                    keys.push(k.clone());
                    items.push(self.t(v));
                }
                let n = fields.len();
                self.bridge(Site::Props { keys, items }, n);
            }
            ExprKind::Unary(op, x) => {
                self.expr(x);
                if *op == "not" {
                    self.a.b(&[0x83, 0xF0, 0x01]);
                } else {
                    self.a.b(&[0x48, 0xF7, 0xD8]); // neg rax
                    self.raise_unless(1, big());
                }
            }
            ExprKind::Binary(op @ ("and" | "or"), l, r) => {
                let end = self.a.label();
                self.expr(l);
                self.a.b(&[0x48, 0x85, 0xC0]);
                self.a.jcc(if *op == "and" { 4 } else { 5 }, end);
                self.expr(r);
                self.a.bind(end);
            }
            ExprKind::Binary(op, l, r) => {
                let lt = self.t(l);
                self.expr(l);
                self.a.push_rax();
                self.expr(r);
                let native = matches!(lt, Ty::Num | Ty::Bool) && matches!(*op, "==" | "!=" | "<" | "<=" | ">" | ">=" | "+" | "-");
                if !native {
                    self.a.push_rax();
                    self.bridge(Site::Binary { pos, op, arg: lt }, 2);
                    return;
                }
                // mov rcx, rax; pop rax
                self.a.b(&[0x48, 0x89, 0xC1, 0x58]);
                match *op {
                    "+" => {
                        self.a.b(&[0x48, 0x01, 0xC8]);
                        self.raise_unless(1, big());
                    }
                    "-" => {
                        self.a.b(&[0x48, 0x29, 0xC8]);
                        self.raise_unless(1, big());
                    }
                    cmp => {
                        let cc = match cmp {
                            "==" => 0x4,
                            "!=" => 0x5,
                            "<" => 0xC,
                            "<=" => 0xE,
                            ">" => 0xF,
                            _ => 0xD,
                        };
                        // cmp rax, rcx; setcc al; movzx eax, al
                        self.a.b(&[0x48, 0x39, 0xC8, 0x0F, 0x90 + cc, 0xC0, 0x0F, 0xB6, 0xC0]);
                    }
                }
            }
            ExprKind::Index(base, idx) => {
                self.expr(base);
                self.a.push_rax();
                self.expr(idx);
                self.a.push_rax();
                let ret = self.t(e);
                self.bridge(Site::Index { pos: idx.pos, ret }, 2);
            }
            ExprKind::Field(base, name) => {
                self.expr(base);
                self.a.push_rax();
                self.bridge(Site::Field(name.clone()), 1);
            }
            ExprKind::Method(base, name, args) => {
                self.expr(base);
                self.a.push_rax();
                let tys = self.args(args);
                let n = args.len() + 1;
                if self.types.get(&key(base)).is_some_and(|t| matches!(t, Type::List(_))) {
                    self.bridge(Site::Push { pos, item: tys[0] }, n);
                } else {
                    let qpos = args.first().map_or(pos, |a| a.pos);
                    self.bridge(Site::Method { pos, qpos, name: name.clone(), args: tys }, n);
                }
            }
            ExprKind::Call(name, args) => {
                if let Some(&l) = self.funcs.get(name.as_str()) {
                    // inc qword [r15+DEPTH]; cmp qword [r15+DEPTH], 200; jle ok
                    self.a.b(&[0x49, 0xFF, 0x87]);
                    self.a.d32(DEPTH);
                    self.a.b(&[0x49, 0x81, 0xBF]);
                    self.a.d32(DEPTH);
                    self.a.d32(200);
                    self.raise_unless(0xE, rt(pos, "functions call each other too deeply", "use a loop instead of recursion"));
                    for x in args {
                        self.value(x);
                        if self.t(x) == Ty::Heap {
                            self.a.push_rax();
                            self.bridge(Site::Keep, 1);
                        }
                        self.a.push_rax();
                    }
                    self.a.call(l);
                    if !args.is_empty() {
                        self.a.b(&[0x48, 0x81, 0xC4]);
                        self.a.d32(8 * args.len() as i32);
                    }
                    self.a.b(&[0x49, 0xFF, 0x8F]); // dec qword [r15+DEPTH]
                    self.a.d32(DEPTH);
                    if self.t(e) == Ty::Heap {
                        self.a.push_rax();
                        self.bridge(Site::Temp, 1);
                    }
                    return;
                }
                let tys = self.args(args);
                self.bridge(Site::Builtin { pos, name: name.clone(), args: tys }, args.len());
            }
        }
    }
}

fn walk(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    match &e.kind {
        ExprKind::List(xs) | ExprKind::Call(_, xs) => xs.iter().for_each(|x| walk(x, f)),
        ExprKind::Props(fs) => fs.iter().for_each(|(_, x)| walk(x, f)),
        ExprKind::Method(b, _, xs) => {
            walk(b, f);
            xs.iter().for_each(|x| walk(x, f));
        }
        ExprKind::Field(b, _) | ExprKind::Unary(_, b) => walk(b, f),
        ExprKind::Index(a, b) | ExprKind::Binary(_, a, b) => {
            walk(a, f);
            walk(b, f);
        }
        _ => {}
    }
}

/// Fuel for evaluating an expression: one per node, like the interpreter.
fn count(e: &Expr) -> u64 {
    let mut n = 0;
    walk(e, &mut |_| n += 1);
    n
}

/// Compiles a checked skill to machine code.
pub fn compile(skill: &Skill) -> Code {
    let prog = &skill.prog;
    let mut a = Asm::default();
    let fail = a.label();
    let mut funcs = BTreeMap::new();
    for f in &prog.funcs {
        funcs.insert(f.name.as_str(), a.label());
    }
    let entry_fn = funcs[prog.skill().name.as_str()];
    let mut g = Gen { a, sites: Vec::new(), types: &skill.types, funcs, fail, scopes: Vec::new(), nslots: 0, heap_slots: Vec::new(), mark: 0, loops: Vec::new(), ret: 0 };
    for f in &prog.funcs {
        g.func(f);
    }
    // The entry: extern "sysv64" fn(ctx: *mut Ctx) -> u64.
    let entry = g.a.code.len();
    let done = g.a.label();
    // push rbx, rbp, r12, r13, r14, r15; mov r15, rdi; mov [r15+SAVED], rsp
    g.a.b(&[0x53, 0x55, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57, 0x49, 0x89, 0xFF, 0x49, 0x89, 0xA7]);
    g.a.d32(SAVED);
    let nparams = prog.skill().params.len();
    for i in 0..nparams {
        g.a.b(&[0x68]); // push imm32: capability handles are 1..=n
        g.a.d32(i as i32 + 1);
    }
    g.a.call(entry_fn);
    g.a.bind(done);
    g.a.b(&[0x49, 0x8B, 0xA7]); // mov rsp, [r15+SAVED]
    g.a.d32(SAVED);
    g.a.b(&[0x41, 0x5F, 0x41, 0x5E, 0x41, 0x5D, 0x41, 0x5C, 0x5D, 0x5B, 0xC3]);
    g.a.bind(fail);
    g.a.b(&[0x31, 0xC0]);
    g.a.jmp(done);
    let ret = ty(&prog.skill().ret);
    let sites = g.sites;
    Code { bytes: g.a.finish(), entry, sites, ret, nparams }
}

// ---- the runtime ----

struct Runtime<'a> {
    m: Machine<'a>,
    sites: &'a [Site],
    arena: Vec<Option<Value>>,
    owned: Vec<bool>,
    free: Vec<u32>,
    temps: Vec<u32>,
    error: Option<Error>,
}

type R<T> = Result<T, Error>;

impl Runtime<'_> {
    fn new_handle(&mut self, v: Value) -> u64 {
        let h = match self.free.pop() {
            Some(h) => {
                self.arena[h as usize] = Some(v);
                self.owned[h as usize] = false;
                h
            }
            None => {
                self.arena.push(Some(v));
                self.owned.push(false);
                (self.arena.len() - 1) as u32
            }
        };
        self.temps.push(h);
        h as u64
    }
    fn get(&self, h: u64) -> &Value {
        self.arena[h as usize].as_ref().expect("a live handle")
    }
    fn release(&mut self, h: u64) {
        if h != 0 && self.arena[h as usize].take().is_some() {
            self.free.push(h as u32);
        }
    }
    fn val(&self, raw: u64, t: Ty) -> Value {
        match t {
            Ty::Num => Value::Num(raw as i64),
            Ty::Bool => Value::Bool(raw != 0),
            Ty::Void => Value::Void,
            Ty::Heap => self.get(raw).clone(),
        }
    }
    fn vals(&self, raw: &[u64], tys: &[Ty]) -> Vec<Value> {
        raw.iter().zip(tys).map(|(r, t)| self.val(*r, *t)).collect()
    }
    fn raw(&mut self, v: Value) -> u64 {
        match v {
            Value::Num(n) => n as u64,
            Value::Bool(b) => b as u64,
            Value::Void => 0,
            v => self.new_handle(v),
        }
    }

    fn site(&mut self, id: usize, a: &[u64], frame: *const u64) -> R<u64> {
        let sites = self.sites;
        Ok(match &sites[id] {
            Site::Raise(e) => return Err(e.clone()),
            Site::Str(s) => self.new_handle(Value::Text(s.clone())),
            Site::Builtin { pos, name, args } => {
                // Reading builtins look at the value in place.
                match (name.as_str(), a.first().zip(args.first()).and_then(|(r, t)| self.get_ref(*r, *t))) {
                    ("len", Some(v)) => {
                        let n = match v {
                            Value::Text(t) => t.chars().count(),
                            Value::List(xs) => xs.len(),
                            Value::Map(m) => m.len(),
                            _ => 0,
                        };
                        return Ok(num::from_int(n as i64).unwrap_or(i64::MAX) as u64);
                    }
                    ("has", Some(Value::Map(m))) => {
                        let Value::Text(k) = self.get(a[1]) else { unreachable!() };
                        return Ok(m.contains_key(k) as u64);
                    }
                    _ => {}
                }
                let vals = self.vals(a, args);
                let v = self.m.builtin(*pos, name, vals)?;
                self.raw(v)
            }
            Site::Method { pos, qpos, name, args } => {
                let base = self.get(a[0]).clone();
                let vals = self.vals(&a[1..], args);
                let v = self.m.method_vals(*pos, *qpos, base, name, vals)?;
                self.raw(v)
            }
            Site::Push { pos, item } => {
                self.m.alloc(16, *pos)?;
                let v = self.val(a[1], *item);
                if let Some(Value::List(xs)) = self.arena[a[0] as usize].as_mut() {
                    xs.push(v);
                }
                0
            }
            Site::Binary { pos, op, arg } => {
                if *arg == Ty::Heap && matches!(*op, "==" | "!=" | "<" | "<=" | ">" | ">=") {
                    let (x, y) = (self.get(a[0]), self.get(a[1]));
                    let r = match *op {
                        "==" => x == y,
                        "!=" => x != y,
                        o => {
                            let ord = match (x, y) {
                                (Value::Text(x), Value::Text(y)) => x.cmp(y),
                                _ => unreachable!("checked"),
                            };
                            match o {
                                "<" => ord.is_lt(),
                                "<=" => ord.is_le(),
                                ">" => ord.is_gt(),
                                _ => ord.is_ge(),
                            }
                        }
                    };
                    return Ok(r as u64);
                }
                let (x, y) = (self.val(a[0], *arg), self.val(a[1], *arg));
                let v = self.m.binary(op, x, y, *pos)?;
                self.raw(v)
            }
            Site::Index { pos, ret } => {
                let v = match (self.get(a[0]), ret) {
                    (Value::List(xs), _) => {
                        let k = a[1] as i64;
                        let len = xs.len();
                        index_of(k, len).map(|k| xs[k].clone()).ok_or_else(|| rt(*pos, &alloc::format!("index {} is outside the list (length {len})", num::format(k)), "indexes start at 0; check len(xs) first"))?
                    }
                    (Value::Map(m), _) => {
                        let Value::Text(k) = self.get(a[1]) else { unreachable!() };
                        m.get(k).cloned().ok_or_else(|| rt(*pos, &alloc::format!("the map has no key \"{k}\""), "check has(m, key) first"))?
                    }
                    _ => unreachable!("checked"),
                };
                self.raw(v)
            }
            Site::Field(name) => {
                let Value::Obj(o) = self.get(a[0]) else { unreachable!("checked") };
                let v = match name.as_str() {
                    "id" => Value::Num(num::from_int(o.id as i64).unwrap_or(0)),
                    "type" => Value::Text(o.ty.clone()),
                    _ => Value::Text(o.props.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).unwrap_or_default()),
                };
                self.raw(v)
            }
            Site::List { pos, items } => {
                let xs = self.vals(a, items);
                let v = self.m.list(xs, *pos)?;
                self.raw(v)
            }
            Site::Props { keys, items } => {
                let vs = self.vals(a, items);
                let v = Value::Props(keys.iter().cloned().zip(vs).collect());
                self.raw(v)
            }
            Site::Clone => {
                let v = self.get(a[0]).clone();
                self.new_handle(v)
            }
            Site::Keep => {
                self.owned[a[0] as usize] = true;
                a[0]
            }
            Site::Temp => {
                self.owned[a[0] as usize] = false;
                self.temps.push(a[0] as u32);
                a[0]
            }
            Site::Replace => {
                self.owned[a[0] as usize] = true;
                self.release(a[1]);
                a[0]
            }
            Site::Release => {
                self.release(a[0]);
                0
            }
            Site::ReleaseSlots(slots) => {
                for s in slots {
                    // SAFETY: `frame` is the caller's rbp; its slots lie below it.
                    let h = unsafe { *frame.sub(s + 1) };
                    self.release(h);
                }
                0
            }
            Site::Mark => self.temps.len() as u64,
            Site::Sweep => {
                let mark = a[0] as usize;
                while self.temps.len() > mark {
                    let h = self.temps.pop().unwrap() as u64;
                    if !self.owned[h as usize] {
                        self.release(h);
                    }
                }
                0
            }
            Site::IndexAssign { pos, kpos, val } => {
                let v = self.val(a[0], *val);
                let key = match self.arena[a[2] as usize] {
                    Some(Value::Map(_)) => {
                        let Value::Text(k) = self.get(a[1]) else { unreachable!() };
                        Some(k.clone())
                    }
                    _ => None,
                };
                if let Some(k) = &key {
                    self.m.alloc(k.len() + 16, *pos)?;
                }
                match (self.arena[a[2] as usize].as_mut(), key) {
                    (Some(Value::Map(m)), Some(k)) => {
                        m.insert(k, v);
                    }
                    (Some(Value::List(xs)), _) => {
                        let k = a[1] as i64;
                        let len = xs.len();
                        let slot = index_of(k, len).and_then(|k| xs.get_mut(k)).ok_or_else(|| rt(*kpos, &alloc::format!("index {} is outside the list (length {len})", num::format(k)), "indexes start at 0"))?;
                        *slot = v;
                    }
                    _ => unreachable!("checked"),
                }
                0
            }
            Site::ForPrep => {
                let h = match self.get(a[0]) {
                    Value::Map(m) => {
                        let ks = m.keys().cloned().map(Value::Text).collect();
                        self.new_handle(Value::List(ks))
                    }
                    _ => a[0],
                };
                self.owned[h as usize] = true;
                h
            }
            Site::Len => match self.get(a[0]) {
                Value::List(xs) => xs.len() as u64,
                _ => 0,
            },
            Site::IterGet(t) => {
                let Value::List(xs) = self.get(a[0]) else { unreachable!() };
                let v = xs[a[1] as usize].clone();
                let _ = t;
                self.raw(v)
            }
        })
    }

    fn get_ref(&self, raw: u64, t: Ty) -> Option<&Value> {
        (t == Ty::Heap).then(|| self.get(raw))
    }
}

extern "sysv64" fn bridge(ctx: *mut Ctx, site: u64, argv: *const u64, argc: u64) -> u64 {
    // SAFETY: the generated code passes the context it was given, whose
    // runtime outlives the run; argv points at argc pushed words.
    let ctx = unsafe { &mut *ctx };
    let r = unsafe { &mut *(ctx.rt as *mut Runtime) };
    let mut a: [u64; 16] = [0; 16];
    let mut big = Vec::new();
    let args: &[u64] = if argc as usize <= a.len() {
        for i in 0..argc as usize {
            a[i] = unsafe { *argv.add(argc as usize - 1 - i) };
        }
        &a[..argc as usize]
    } else {
        big.extend((0..argc as usize).map(|i| unsafe { *argv.add(argc as usize - 1 - i) }));
        &big
    };
    r.m.fuel = ctx.fuel;
    let out = r.site(site as usize, args, argv);
    ctx.fuel = r.m.fuel;
    match out {
        Ok(v) => v,
        Err(e) => {
            r.error = Some(e);
            ctx.err = 1;
            0
        }
    }
}

/// Runs compiled code.
///
/// # Safety
/// `exec` must point at a copy of `code.bytes` in memory that may be
/// executed, made from the same `skill`.
pub unsafe fn run(code: &Code, exec: *const u8, skill: &Skill, host: &mut dyn Host, limits: Limits) -> Result<Outcome, Error> {
    let mut rt = Runtime { m: Machine::new(&skill.prog, host, limits), sites: &code.sites, arena: vec![None], owned: vec![true], free: Vec::new(), temps: Vec::new(), error: None };
    for (_, t) in &skill.prog.skill().params {
        rt.arena.push(Some(match t {
            Type::Read(ty) => Value::Read(ty.clone()),
            Type::Change(ty) => Value::Change(ty.clone()),
            _ => unreachable!("checked"),
        }));
        rt.owned.push(true);
    }
    debug_assert_eq!(rt.arena.len(), code.nparams + 1);
    let mut ctx = Ctx { fuel: limits.fuel, err: 0, saved_rsp: 0, depth: 1, bridge: bridge as *const () as usize, rt: &mut rt as *mut Runtime as *mut () };
    // SAFETY: per the contract, `exec + entry` is the entry stub.
    let f: extern "sysv64" fn(*mut Ctx) -> u64 = unsafe { core::mem::transmute(exec.add(code.entry)) };
    let raw = f(&mut ctx);
    if ctx.err != 0 {
        return Err(rt.error.take().expect("an error was recorded"));
    }
    let value = rt.val(raw, code.ret);
    #[cfg(test)]
    {
        // Everything but the returned value has been let go.
        let live = rt.arena.iter().filter(|v| v.is_some()).count();
        assert!(live <= 1, "{live} handles still live");
    }
    let fuel_used = limits.fuel - ctx.fuel;
    Ok(Outcome { value, writes: core::mem::take(&mut rt.m.writes), read: core::mem::take(&mut rt.m.read), fuel_used })
}
