extern crate std;

use super::*;
use alloc::vec;
use query::{Cond, Op as QOp, Stage, Write, parse};
use vault::{BlockDevice, Change, Vault};
use view::Body;

struct Ram(Vec<u8>);
impl BlockDevice for Ram {
    fn sectors(&self) -> u64 {
        (self.0.len() / 512) as u64
    }
    fn read(&mut self, s: u64, buf: &mut [u8]) -> Result<(), vault::Error> {
        let at = s as usize * 512;
        buf.copy_from_slice(&self.0[at..at + buf.len()]);
        Ok(())
    }
    fn write(&mut self, s: u64, buf: &[u8]) -> Result<(), vault::Error> {
        let at = s as usize * 512;
        self.0[at..at + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), vault::Error> {
        Ok(())
    }
}

fn sample() -> Vault<Ram> {
    let mut v = Vault::format(Ram(vec![0; 4 << 20]), 7, 0).unwrap();
    let receipts = [
        ("2026-06-03", "Café Lisboa", "12.40"),
        ("2026-07-14", "Taxi Lisboa", "23.00"),
        ("2026-07-15", "Corner Bakery", "4.10"),
        ("2026-09-01", "Metro Taxi", "18.50"),
        ("2025-07-02", "Café Lisboa", "9.90"),
    ];
    for (d, m, a) in receipts {
        let props = vec![("date".into(), d.into()), ("merchant".into(), m.into()), ("amount".into(), a.into()), ("title".into(), alloc::format!("{d} {m}"))];
        v.put(Change { ty: "receipt".into(), props, content: b"r".to_vec(), actor: "import".into(), cause: "import/1".into(), ..Default::default() }).unwrap();
    }
    let note = vec![("title".into(), "Garden 4".into()), ("modified".into(), "2026-05-01T10:00:00".into())];
    v.put(Change { ty: "note".into(), props: note, content: b"Planted garlic.".to_vec(), actor: "import".into(), cause: "import/1".into(), ..Default::default() }).unwrap();
    v.commit().unwrap();
    v
}

#[test]
fn parses_the_documented_examples() {
    let p = parse("receipt where date in 2026-06..2026-08 sort amount desc | table date merchant amount | total amount").unwrap();
    assert_eq!(p.query.ty.as_deref(), Some("receipt"));
    assert_eq!(p.query.conds, vec![Cond::In("date".into(), "2026-06".into(), Some("2026-08".into()))]);
    assert_eq!(p.query.sort, Some(("amount".into(), true)));
    assert_eq!(p.stages, vec![Stage::Table(vec!["date".into(), "merchant".into(), "amount".into()]), Stage::Total("amount".into())]);
    let p = parse("update receipts where merchant ~ \"lisboa|belém\" and when >= 2026-07-10 set trip=Lisbon, checked=yes").unwrap();
    assert_eq!(p.query.conds[0], Cond::Cmp("merchant".into(), QOp::Contains, "lisboa|belém".into()));
    assert_eq!(p.write, Some(Write::Update(vec![("trip".into(), "Lisbon".into()), ("checked".into(), "yes".into())])));
    assert!(matches!(parse("append note where title = \"Garden 4\" \"Water daily.\"").unwrap().write, Some(Write::Append(t)) if t == "Water daily."));
    assert!(parse("create habit set name=workout, date=2026-12-01").is_ok());
    assert!(parse("* where text ~ garden | list").is_ok());
}

#[test]
fn errors_point_at_the_problem() {
    let e = parse("receipt where date between 1 and 2").unwrap_err();
    assert!(e.message.contains("operator"), "{e}");
    let e = parse("receipt | chart").unwrap_err();
    assert!(e.message.contains("unknown view"), "{e}");
    assert!(parse("update receipt set").is_err());
    assert!(parse("delete receipt | table a").is_err());
}

#[test]
fn reads_show_views_and_summaries() {
    let mut v = sample();
    let mut sh = Shell::new("ws");
    let out = sh.run(&mut v, "receipt where date in 2026-06..2026-08 sort date | table date merchant amount | total amount", "claude", None, false, 0);
    let Outcome::Shown(view) = out else { panic!("{out:?}") };
    let Body::Table { rows, footer, .. } = &view.body else { panic!() };
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0][1], "Café Lisboa");
    assert_eq!(footer.as_ref().unwrap().1, "39.50");
    assert!(view.summary().contains("total amount = 39.50"));
    let Outcome::Shown(g) = sh.run(&mut v, "receipt | group merchant total amount", "claude", None, false, 0) else { panic!() };
    let Body::Table { rows, .. } = g.body else { panic!() };
    assert_eq!(rows[0], vec!["Taxi Lisboa".to_string(), "1".into(), "23.00".into()]);
    let Outcome::Shown(o) = sh.run(&mut v, "note where text ~ garden | open", "claude", None, false, 0) else { panic!() };
    assert!(matches!(o.body, Body::Open { ref text, .. } if text == "Planted garlic."));
    let Outcome::Shown(n) = sh.run(&mut v, "* where when in 2026-05 | count", "claude", None, false, 0) else { panic!() };
    assert!(matches!(n.body, Body::Number { ref value, .. } if value == "1"));
    assert_eq!(sh.canvas.len(), 4);
}

#[test]
fn changes_are_mediated_applied_and_undone_as_one_step() {
    let mut v = sample();
    let mut sh = Shell::new("ws");
    sh.run(&mut v, "receipt where trip = Lisbon | count", "claude", Some("Lisbon receipts"), false, 0);
    let out = sh.run(&mut v, "update receipt where merchant ~ lisboa and date in 2026 set trip=Lisbon", "claude", None, false, 1);
    let Outcome::Applied { cause, objects, .. } = &out else { panic!("{out:?}") };
    assert_eq!(*objects, 2);
    // The bound view refreshed itself.
    assert!(matches!(&sh.canvas[0].body, Body::Number { value, .. } if value == "2"));
    // A delete needs the Seal.
    let out = sh.run(&mut v, "delete receipt where merchant ~ taxi", "claude", None, false, 2);
    assert!(matches!(out, Outcome::NeedsApproval { .. }), "{out:?}");
    assert!(matches!(sh.approve(&mut v, 3), Outcome::Applied { objects: 2, .. }));
    assert_eq!(v.rows(Some("receipt")).unwrap().len(), 3);
    // Undo the delete, then the tagging.
    assert!(matches!(sh.undo(&mut v, None, 4), Outcome::Undone { reverted: 2, conflicts: 0, .. }));
    assert_eq!(v.rows(Some("receipt")).unwrap().len(), 5);
    let out = sh.undo(&mut v, Some(cause), 5);
    assert!(matches!(out, Outcome::Undone { reverted: 2, .. }), "{out:?}");
    assert!(matches!(&sh.canvas[0].body, Body::Number { value, .. } if value == "0"));
    assert_eq!(sh.journal.entries.len(), 4);
}

#[test]
fn stale_changesets_are_refused() {
    let mut v = sample();
    let p = parse("update receipt where merchant = \"Metro Taxi\" set category=transport").unwrap();
    let rows = v.rows(Some("receipt")).unwrap();
    let cs = change::plan(&p, "", &query::select(&p.query, &rows)).unwrap();
    // Someone edits the object after it was read.
    let id = match cs.ops[0] {
        change::Op::Set { id, .. } => id,
        _ => unreachable!(),
    };
    let (m, c) = v.get(id, None).unwrap();
    v.put(Change { id: Some(id), ty: m.ty, props: m.props, content: c, actor: "person".into(), cause: "edit".into(), ..Default::default() }).unwrap();
    assert!(v.apply(&cs, "claude", "x", 0).unwrap_err().contains("changed since"));
}

#[test]
fn policy_denies_outside_the_delegation() {
    let mut v = sample();
    let mut sh = Shell::new("ws");
    sh.delegation.types = vec!["receipt".into()];
    sh.delegation.keys = vec!["trip".into()];
    assert!(matches!(sh.run(&mut v, "update note set trip=x", "claude", None, false, 0), Outcome::Denied(_)));
    assert!(matches!(sh.run(&mut v, "update receipt set amount=0", "claude", None, false, 0), Outcome::Denied(_)));
    assert!(matches!(sh.run(&mut v, "update receipt where merchant ~ bakery set trip=x", "claude", None, true, 0), Outcome::NeedsApproval { .. }));
    // The person's own programs are not mediated.
    assert!(matches!(sh.run(&mut v, "update note set trip=x", "person", None, false, 0), Outcome::Applied { .. }));
}

#[test]
fn reflex_learns_reads_only() {
    let mut r = reflex::Reflex::default();
    assert_eq!(r.lookup("Undo that!"), Some(reflex::Local::Undo));
    r.learn("Show last summer's receipts", "receipt where date in 2026-06..2026-08 | table date merchant amount");
    r.learn("tag them", "update receipt set trip=x");
    assert!(matches!(r.lookup("show last summer s receipts"), Some(reflex::Local::Program(_))));
    assert_eq!(r.lookup("tag them"), None);
    assert_eq!(r.len(), 1);
}

#[test]
fn tool_calls_check_read_versus_write() {
    let mut v = sample();
    let mut sh = Shell::new("ws");
    let input = web::json::parse("{\"program\":\"update receipt set x=1\"}").unwrap();
    assert!(tools::run(&mut sh, &mut v, "vault_query", &input, 0).is_error());
    assert_eq!(v.rows(Some("receipt")).unwrap().iter().filter(|r| r.prop("x").is_some()).count(), 0);
    let input = web::json::parse("{\"program\":\"receipt | count\"}").unwrap();
    assert!(matches!(tools::run(&mut sh, &mut v, "vault_query", &input, 0), Outcome::Shown(_)));
    assert!(tools::schema(&v.rows(None).unwrap()).contains("receipt (5): amount, date, merchant, title"));
    assert!(tools::tool_defs().to_json().contains("vault_change"));
}
