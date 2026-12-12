use crate::*;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

struct Mock {
    objs: Vec<(Obj, String)>,
    queries: Vec<String>,
}

impl Host for Mock {
    fn find(&mut self, ty: &str, program: &str) -> Result<Vec<Obj>, String> {
        self.queries.push(program.into());
        if program.contains("@@") {
            return Err("unknown property '@@'".into());
        }
        Ok(self.objs.iter().filter(|(o, _)| o.ty == ty).map(|(o, _)| o.clone()).collect())
    }
    fn content(&mut self, id: u64) -> Result<String, String> {
        self.objs.iter().find(|(o, _)| o.id == id).map(|(_, c)| c.clone()).ok_or_else(|| "gone".into())
    }
    fn today(&self) -> String {
        "2026-12-11".into()
    }
}

fn obj(id: u64, ty: &str, props: &[(&str, &str)], content: &str) -> (Obj, String) {
    (Obj { id, version: 1, ty: ty.into(), props: props.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }, content.into())
}

fn mock() -> Mock {
    Mock {
        objs: vec![
            obj(1, "note", &[("title", "Workout log")], "2026-11-02 run 5 km\n2026-11-04 ride 20 km\nfelt good\n2026-11-06 run 5.5 km"),
            obj(2, "note", &[("title", "Groceries")], "milk\neggs"),
            obj(10, "receipt", &[("merchant", "Taxi Lisboa"), ("amount", "12,50"), ("date", "2026-12-02")], ""),
            obj(11, "receipt", &[("merchant", "Taxi Lisboa"), ("amount", "14.00"), ("date", "2026-12-03")], ""),
            obj(12, "receipt", &[("merchant", "Taxi Lisboa"), ("amount", "61"), ("date", "2026-12-04")], ""),
            obj(13, "receipt", &[("merchant", "Café"), ("amount", "3.20")], ""),
        ],
        queries: Vec::new(),
    }
}

/// Runs on the interpreter and as native code, and checks they agree.
fn both(s: &Skill, limits: Limits) -> Result<Outcome, Error> {
    let a = run(s, &mut mock(), limits);
    let b = exec::native(s, &mut mock(), limits);
    match (&a, &b) {
        (Ok(x), Ok(y)) => {
            assert_eq!(x.value, y.value, "value");
            assert_eq!(x.writes, y.writes, "writes");
            assert_eq!(x.read, y.read, "reads");
        }
        (Err(x), Err(y)) if x.code == "fuel" => assert_eq!(x.code, y.code),
        (Err(x), Err(y)) => assert_eq!(x, y),
        _ => panic!("interpreter: {a:?}\nnative: {b:?}"),
    }
    a
}

fn go(src: &str) -> Result<Outcome, Error> {
    let s = compile(src)?;
    both(&s, Limits::default())
}

fn value(src: &str) -> String {
    match go(src) {
        Ok(o) => o.value.show(),
        Err(e) => panic!("{e}\n{src}"),
    }
}

fn fails(src: &str) -> Error {
    match go(src) {
        Ok(o) => panic!("expected an error, got {}", o.value.show()),
        Err(e) => e,
    }
}

fn expr(e: &str) -> String {
    value(&alloc::format!("skill t() -> text {{ return text({e}) }}"))
}

#[test]
fn numbers_are_exact() {
    assert_eq!(expr("0.1 + 0.2"), "0.3");
    assert_eq!(expr("1 / 3"), "0.333333");
    assert_eq!(expr("2 / 3"), "0.666667");
    assert_eq!(expr("-2 / 3"), "-0.666667");
    assert_eq!(expr("12.5 * 1.08"), "13.5");
    assert_eq!(expr("round(2.345, 2)"), "2.35");
    assert_eq!(expr("round(-2.345, 2)"), "-2.35");
    assert_eq!(expr("7 % 3"), "1");
    assert_eq!(expr("floor(-1.5)"), "-2");
    assert_eq!(expr("num(\"€1.234,50\")"), "1234.5");
    assert_eq!(expr("num(\"12,50\")"), "12.5");
    assert_eq!(fails("skill t() -> num { return 1 / 0 }").code, "runtime");
    assert_eq!(fails("skill t() -> num { return 0.0000001 }").code, "number");
}

#[test]
fn text_and_lists() {
    assert_eq!(expr("upper(\"km\") + \"!\""), "KM!");
    assert_eq!(expr("join(sort(words(\"c a b\")), \",\")"), "a,b,c");
    assert_eq!(expr("len(lines(\"a\\nb\\n\"))"), "2");
    assert_eq!(expr("slice(\"workout\", 0, 4)"), "work");
    assert_eq!(expr("sum([1, 2.5, 3])"), "6.5");
    assert_eq!(expr("max([4, 9, 2])"), "9");
    assert_eq!(expr("contains([1, 2], 2)"), "true");
    assert_eq!(expr("replace(\"a-b-c\", \"-\", \"+\")"), "a+b+c");
    assert_eq!(expr("len(range(0, 5))"), "5");
}

#[test]
fn dates() {
    assert_eq!(expr("date_add(\"2026-12-28\", 7)"), "2027-01-04");
    assert_eq!(expr("days_between(\"2024-02-28\", \"2024-03-01\")"), "2");
    assert_eq!(expr("weekday(\"2026-12-07\")"), "monday");
    assert_eq!(expr("is_date(\"2026-02-30\")"), "false");
    assert_eq!(expr("today()"), "2026-12-11");
    assert_eq!(date::iso(date::days("1969-12-31").unwrap()), "1969-12-31");
}

#[test]
fn values_are_copied() {
    let v = value(
        "skill t() -> text {
            let a = [1, 2]
            let b = a
            b.push(3)
            a[0] = 9
            return text(len(a)) + \" \" + text(a[0]) + \" \" + text(len(b)) + \" \" + text(b[0])
        }",
    );
    assert_eq!(v, "2 9 3 1");
}

#[test]
fn control_flow_and_functions() {
    let v = value(
        "fn fib(n: num) -> num {
            if n < 2 { return n }
            return fib(n - 1) + fib(n - 2)
        }
        skill t() -> num {
            let total = 0
            for i in range(0, 20) {
                if i % 2 == 1 { continue }
                if i > 10 { break }
                total = total + fib(i)
            }
            let k = 0
            while k < 3 { k = k + 1 }
            return total + k
        }",
    );
    // fib(0,2,4,6,8,10) = 0+1+3+8+21+55
    assert_eq!(v, "91");
}

#[test]
fn maps_iterate_in_key_order() {
    let v = value(
        "skill t() -> text {
            let m: map<num> = map()
            for w in words(\"b a b c b\") {
                if has(m, w) { m[w] = m[w] + 1 } else { m[w] = 1 }
            }
            let out: [text] = []
            for k in m { out.push(k + \"=\" + text(m[k])) }
            return join(out, \" \")
        }",
    );
    assert_eq!(v, "a=1 b=3 c=1");
}

/// The C01 shape: logs in notes become habit entries.
#[test]
fn workout_logs_become_habits() {
    let o = go("skill workouts(notes: Read<note>, out: Change<habit>) -> num {
            let n = 0
            for note in notes.find(\"note where text ~ \\\"workout log\\\"\") {
                for line in lines(note.content()) {
                    let w = words(line)
                    if len(w) == 4 and is_date(w[0]) and w[3] == \"km\" and is_num(w[2]) {
                        out.create({name: \"workout\", date: w[0], detail: w[1], km: num(w[2])})
                        n = n + 1
                    }
                }
            }
            return n
        }")
    .unwrap();
    assert_eq!(o.value.show(), "3");
    assert_eq!(o.writes.len(), 3);
    match &o.writes[2] {
        Write::Create { ty, props, .. } => {
            assert_eq!(ty, "habit");
            assert!(props.contains(&("km".into(), "5.5".into())));
            assert!(props.contains(&("date".into(), "2026-11-06".into())));
        }
        w => panic!("{w:?}"),
    }
    assert_eq!(o.read, vec![1, 2]);
}

/// The C02/C03 shape: derived amounts, and outliers per merchant.
#[test]
fn receipts_by_merchant() {
    let o = go("skill flag(rs: Read<receipt>, out: Change<receipt>) -> text {
            let totals: map<num> = map()
            let counts: map<num> = map()
            for r in rs.all() {
                let m = r.merchant
                if not has(totals, m) { totals[m] = 0
                    counts[m] = 0 }
                totals[m] = totals[m] + num(r.amount)
                counts[m] = counts[m] + 1
                out.set(r, \"amount_usd\", round(num(r.amount) * 1.08, 2))
            }
            let flagged = 0
            for r in rs.all() {
                let m = r.merchant
                if counts[m] > 2 and num(r.amount) > 2 * (totals[m] - num(r.amount)) / (counts[m] - 1) {
                    out.set(r, \"flag\", \"unusual\")
                    flagged = flagged + 1
                }
            }
            return text(flagged) + \" flagged\"
        }")
    .unwrap();
    assert_eq!(o.value.show(), "1 flagged");
    let usd: Vec<_> = o.writes.iter().filter_map(|w| match w { Write::Set { id, key, value, .. } if key == "amount_usd" => Some((*id, value.clone())), _ => None }).collect();
    assert_eq!(usd[0], (10, "13.5".into()));
    assert!(o.writes.iter().any(|w| matches!(w, Write::Set { id: 12, key, value, .. } if key == "flag" && value == "unusual")));
}

#[test]
fn capabilities_are_the_only_way_in() {
    // A skill can't touch a type it wasn't given.
    let e = fails("skill t(rs: Read<receipt>) -> num { return len(rs.all()) + x }");
    assert_eq!(e.code, "type");
    // Change doesn't imply Read.
    let e = fails("skill t(out: Change<habit>) -> num { return len(out.all()) }");
    assert!(e.msg.contains("no method 'all'"), "{e}");
    // Parameters must be capabilities; capabilities can't escape.
    assert_eq!(fails("skill t(n: num) -> num { return n }").code, "type");
    assert_eq!(fails("skill t(r: Read<note>) -> Read<note> { return r }").code, "type");
    // A bad query is the host's error, at the call.
    let e = fails("skill t(r: Read<note>) -> num { return len(r.find(\"note where @@\")) }");
    assert_eq!(e.code, "query");
    assert_eq!(e.pos.line, 1);
}

#[test]
fn errors_teach() {
    let e = fails("skill t() -> num { return lenn(\"ab\") }");
    assert_eq!(e.hint, "did you mean len?");
    let e = fails("skill t() -> num {\n  let total = 1\n  return totl\n}");
    assert_eq!((e.pos.line, e.hint.as_str()), (3, "did you mean total?"));
    let e = fails("skill t() -> bool { return 1 && 2 }");
    assert_eq!(e.code, "syntax");
    assert!(e.hint.contains("and"), "{e}");
    let e = fails("skill t() -> num { let xs = []\n return 1 }");
    assert!(e.hint.contains(":"), "{e}");
    let e = fails("skill t() -> num { if true { return 1 } }");
    assert_eq!(e.code, "type");
    assert_eq!(fails("skill t() -> text { return \"a\" + 1 }").code, "type");
    assert_eq!(fails("fn f() {}").code, "syntax");
    assert!(fails("skill split() -> num { return 1 }").msg.contains("builtin"));
    let e = fails("skill t() -> num { let xs = [1]\n return xs[3] }");
    assert_eq!((e.code, e.pos.line), ("runtime", 2));
}

#[test]
fn limits_hold() {
    let s = compile("skill t() -> num { let i = 0\n while true { i = i + 1 }\n return i }").unwrap();
    let e = both(&s, Limits { fuel: 10_000, alloc: 1 << 20 }).unwrap_err();
    assert_eq!(e.code, "fuel");
    let s = compile("skill grow() -> num { let t = \"x\"\n while true { t = t + t }\n return 0 }").unwrap();
    let e = both(&s, Limits { fuel: 1 << 40, alloc: 1 << 20 }).unwrap_err();
    assert_eq!(e.code, "memory");
    let s = compile("fn f(n: num) -> num { return f(n + 1) }\nskill t() -> num { return f(0) }").unwrap();
    let e = both(&s, Limits::default()).unwrap_err();
    assert!(e.code == "memory" || e.code == "runtime", "{e}");
}

#[test]
fn args_come_from_the_host() {
    let e = fails("skill t() -> text { return arg(\"name\") }");
    assert_eq!(e.code, "runtime");
    assert!(e.msg.contains("'name'"), "{e}");
    assert_eq!(fails("skill t() -> text { return arg(1) }").code, "type");
}

/// Executable memory on the Linux host, by raw system calls: written,
/// then made read+execute (never both).
pub(crate) mod exec {
    use crate::*;
    use core::arch::asm;

    unsafe fn sys(n: usize, a: [usize; 6]) -> isize {
        let r: isize;
        unsafe {
            asm!("syscall", inlateout("rax") n as isize => r, in("rdi") a[0], in("rsi") a[1], in("rdx") a[2], in("r10") a[3], in("r8") a[4], in("r9") a[5], lateout("rcx") _, lateout("r11") _, options(nostack));
        }
        r
    }

    pub fn native(s: &Skill, host: &mut dyn Host, limits: Limits) -> Result<Outcome, Error> {
        let code = native::compile(s);
        let len = code.bytes.len().div_ceil(4096) * 4096;
        unsafe {
            let p = sys(9, [0, len, 3, 0x22, usize::MAX, 0]);
            assert!(p > 0, "mmap");
            core::ptr::copy_nonoverlapping(code.bytes.as_ptr(), p as *mut u8, code.bytes.len());
            assert_eq!(sys(10, [p as usize, len, 5, 0, 0, 0]), 0, "mprotect");
            let out = native::run(&code, p as *const u8, s, host, limits);
            sys(11, [p as usize, len, 0, 0, 0, 0]);
            out
        }
    }
}

/// Programs that stress what the native tier does differently: handles,
/// copies, sweeping, loops and calls.
#[test]
fn native_agrees_on_edges() {
    let programs = [
        // Copies: a variable, an argument, a return, an iteration.
        "fn add(xs: [num]) -> [num] { xs.push(9)\n return xs }
         skill t() -> text {
            let a = [1, 2]
            let b = add(a)
            for x in a { a.push(x) }
            return text(sum(a) * 100 + len(a)) + \"|\" + text(sum(b) * 100 + len(b))
         }",
        // Return from inside nested loops, with lists alive.
        "fn find(xs: [text], w: text) -> num {
            let i = 0
            for x in xs { for y in [x, x + \"!\"] { if y == w { return i } }\n i = i + 1 }
            return -1
         }
         skill t() -> num { return find([\"a\", \"b\", \"c\"], \"b!\") * 10 + find([\"q\"], \"z\") }",
        // break and continue, while.
        "skill t() -> text {
            let out: [text] = []
            let i = 0
            while true {
                i = i + 1
                if i % 2 == 0 { continue }
                if i > 9 { break }
                out.push(text(i))
            }
            return join(out, \",\")
         }",
        // Maps: assignment, iteration in key order, indexing.
        "skill t() -> text {
            let m: map<num> = map()
            for w in words(\"b a c a b a\") {
                if has(m, w) { m[w] = m[w] + 1 } else { m[w] = 1 }
            }
            let s = \"\"
            for k in m { s = s + k + \"=\" + text(m[k]) + \" \" }
            return trim(s)
         }",
        // Lists of lists and index assignment.
        "skill t() -> text {
            let g = [[0, 0], [0, 0]]
            let row = g[1]
            row[0] = 5
            g[0] = row
            return text(sum(g[0]) * 10 + sum(g[1])) + text(row[0] == g[0][0])
         }",
        // Recursion.
        "fn fib(n: num) -> num { if n < 2 { return n }\n return fib(n - 1) + fib(n - 2) }
         skill t() -> num { return fib(15) }",
        // Text comparison and booleans.
        "skill t() -> text { return text(\"apple\" < \"banana\") + text(not (1 >= 2) and (\"x\" == \"x\" or false)) }",
        // Objects.
        "skill t(r: Read<receipt>) -> text {
            let s = \"\"
            for o in r.all() { if o.has(\"date\") { s = s + o.merchant + \"/\" + o.get(\"amount\") + \"#\" + text(o.id) + \" \" } }
            return s
         }",
        // Writes.
        "skill t(r: Read<receipt>, c: Change<receipt>) -> num {
            let n = 0
            for o in r.find(\"receipt where merchant ~ taxi\") { c.set(o, \"category\", \"transport\")\n n = n + num(o.amount) }
            c.create({merchant: \"x\", amount: n}, \"made\")
            return n
         }",
        // Errors: each must match the interpreter's exactly.
        "skill t() -> num { let xs = [1]\n return xs[3] }",
        "skill t() -> num { let m: map<num> = map()\n m[\"a\"] = 1\n return m[\"b\"] }",
        "skill t() -> num { return 9000000000000 * 9000000000000 }",
        "skill t() -> num { let x = 9000000000000\n return x + x }",
        "skill t() -> num { let x = 0 - 9000000000000\n return x - 9000000000000 }",
        "skill t() -> num { return 1 / (2 - 2) }",
        "fn f(n: num) -> num { return f(n + 1) }\n skill t() -> num { return f(0) }",
        "skill t() -> num { let n = 0\n while true { n = n + 1 } \n return n }",
        "skill t(r: Read<receipt>) -> num { return len(r.find(\"receipt where @@ = 1\")) }",
        "skill t(n: Read<note>, c: Change<receipt>) -> num { for o in n.all() { c.delete(o) }\n return 0 }",
    ];
    for p in programs {
        let s = compile(p).unwrap_or_else(|e| panic!("{e}\n{p}"));
        let _ = both(&s, Limits::default());
    }
    // Running out of fuel or memory, in a loop that makes garbage.
    let s = compile("skill t() -> num { let n = 0\n while true { let s = text(n) + \"x\"\n n = n + 1 }\n return n }").unwrap();
    assert_eq!(both(&s, Limits { fuel: 50_000, alloc: 1 << 30 }).unwrap_err().code, "fuel");
    let s = compile("skill t() -> num { let xs: [text] = []\n while true { xs.push(\"some text\") }\n return 0 }").unwrap();
    assert_eq!(both(&s, Limits { fuel: 1 << 40, alloc: 1 << 16 }).unwrap_err().code, "memory");
}

#[test]
fn native_agrees_on_bench_skills() {
    for src in [include_str!("../../../bench/skills/C01.weft"), include_str!("../../../bench/skills/C02.weft"), include_str!("../../../bench/skills/C03.weft")] {
        let s = compile(src).unwrap();
        let _ = both(&s, Limits::default());
    }
}

/// `cargo test -p weft --release native_is_faster -- --nocapture` prints the ratio.
#[test]
fn native_is_faster() {
    extern crate std;
    let s = compile(
        "fn collatz(n: num) -> num {
            let steps = 0
            while n != 1 { if n % 2 == 0 { n = n / 2 } else { n = 3 * n + 1 }\n steps = steps + 1 }
            return steps
         }
         skill t() -> num {
            let best = 0
            let i = 1
            while i < 3000 { let c = collatz(i)\n if c > best { best = c }\n i = i + 1 }
            let total = 0
            let xs = range(0, 20000)
            for x in xs { if x % 3 == 0 { total = total + x } }
            return best * 1000000000 + total
         }",
    )
    .unwrap();
    let t0 = std::time::Instant::now();
    let a = run(&s, &mut mock(), Limits::default()).unwrap();
    let t1 = std::time::Instant::now();
    let b = exec::native(&s, &mut mock(), Limits::default()).unwrap();
    let t2 = std::time::Instant::now();
    assert_eq!(a.value, b.value);
    std::println!("interpreter {:?}, native {:?}, {:.1}x", t1 - t0, t2 - t1, (t1 - t0).as_secs_f64() / (t2 - t1).as_secs_f64());
}

#[test]
fn runs_cross_the_wire() {
    let s = compile(
        "skill t(r: Read<receipt>, c: Change<receipt>) -> text {
            for o in r.find(\"receipt where merchant ~ taxi\") { c.set(o, \"category\", \"transport\") }
            let all = r.all()
            c.append(all[3], \"checked\")
            c.delete(all[2])
            c.create({merchant: \"x\", amount: 2.5}, \"made\")
            return \"ok\"
         }",
    )
    .unwrap();
    let out = exec::native(&s, &mut mock(), Limits::default());
    let back = wire::read_done(&wire::done(&out)).unwrap().unwrap();
    let out = out.unwrap();
    assert_eq!((back.value.show(), &back.writes, &back.read, back.fuel_used), (out.value.show(), &out.writes, &out.read, out.fuel_used));
    let e = Error::new(Pos { line: 3, col: 4 }, "query", "unknown property", "a hint");
    assert_eq!(wire::read_done(&wire::done(&Err(e.clone()))).unwrap().unwrap_err(), e);
    let objs = mock().find("receipt", "").unwrap();
    assert_eq!(wire::read_objs(&wire::objs(&Ok(objs.clone()))).unwrap(), objs);
    assert_eq!(wire::read_objs(&wire::objs(&Err("no".into()))).unwrap_err(), "no");
    assert_eq!(wire::read_text(&wire::text(&Ok("hi".into()))).unwrap(), "hi");
    let (src, today, l) = wire::read_start(&wire::start("x", "2026-12-12", Limits { fuel: 5, alloc: 6 })).unwrap();
    assert_eq!((src.as_str(), today.as_str(), l.fuel, l.alloc), ("x", "2026-12-12", 5, 6));
}
