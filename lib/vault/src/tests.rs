//! Host tests, including power-cut injection: a simulated disk loses or tears
//! unflushed writes at random points, and the reopened vault must contain
//! exactly a committed prefix of history, never garbage.

extern crate std;

use super::*;
use std::string::ToString;
use std::vec::Vec;

/// A disk that remembers which writes have been flushed.
#[derive(Clone)]
struct MemDisk {
    durable: Vec<u8>,
    pending: Vec<(u64, Vec<u8>)>,
    /// When set, flush does nothing: the power cut happens during it.
    hold: bool,
}

impl MemDisk {
    fn new(sectors: usize) -> Self {
        MemDisk { durable: vec![0; sectors * SECTOR], pending: Vec::new(), hold: false }
    }

    /// Power cut: keep the first `keep` unflushed writes, tear the next one
    /// after `torn_bytes`, lose the rest.
    fn crash(mut self, keep: usize, torn_bytes: usize) -> MemDisk {
        let pending = core::mem::take(&mut self.pending);
        for (i, (sector, data)) in pending.into_iter().enumerate() {
            let at = sector as usize * SECTOR;
            if i < keep {
                self.durable[at..at + data.len()].copy_from_slice(&data);
            } else if i == keep {
                let n = torn_bytes.min(data.len());
                self.durable[at..at + n].copy_from_slice(&data[..n]);
            }
        }
        self
    }
}

impl BlockDevice for MemDisk {
    fn sectors(&self) -> u64 {
        (self.durable.len() / SECTOR) as u64
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error> {
        let at = sector as usize * SECTOR;
        buf.copy_from_slice(self.durable.get(at..at + buf.len()).ok_or(Error::Io)?);
        // Reads see pending writes too (as a real disk cache would).
        for (s, data) in &self.pending {
            let (ws, we) = (*s as usize * SECTOR, *s as usize * SECTOR + data.len());
            let (rs, re) = (at, at + buf.len());
            let (lo, hi) = (ws.max(rs), we.min(re));
            if lo < hi {
                buf[lo - rs..hi - rs].copy_from_slice(&data[lo - ws..hi - ws]);
            }
        }
        Ok(())
    }
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), Error> {
        if sector as usize * SECTOR + buf.len() > self.durable.len() {
            return Err(Error::Io);
        }
        self.pending.push((sector, buf.to_vec()));
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Error> {
        if self.hold {
            return Ok(());
        }
        for (sector, data) in core::mem::take(&mut self.pending) {
            let at = sector as usize * SECTOR;
            self.durable[at..at + data.len()].copy_from_slice(&data);
        }
        Ok(())
    }
}

fn receipt(n: u32, cause: &str) -> Change {
    Change {
        id: None,
        ty: "receipt".into(),
        props: vec![
            ("title".into(), std::format!("Receipt {n}")),
            ("date".into(), std::format!("2026-{:02}-{:02}", 1 + n % 12, 1 + n % 28)),
            ("amount".into(), std::format!("{}.{:02}", 5 + n * 3, n % 100)),
        ],
        content: std::format!("Store #{n}\nTotal: {}.{:02} EUR\n", 5 + n * 3, n % 100).into_bytes(),
        actor: "import".into(),
        cause: cause.into(),
        time: 1_000 + n as u64,
        deleted: false,
    }
}

#[test]
fn put_get_query_and_persist() {
    let mut v = Vault::format(MemDisk::new(4096), 7, 1).unwrap();
    let mut ids = Vec::new();
    for n in 0..50 {
        ids.push(v.put(receipt(n, "import/1")).unwrap().0);
    }
    v.commit().unwrap();
    let (meta, content) = v.get(ids[3], None).unwrap();
    assert_eq!(meta.prop("title"), Some("Receipt 3"));
    assert!(std::str::from_utf8(&content).unwrap().contains("Total"));

    // Summer receipts, most expensive first.
    let q = Query {
        ty: Some("receipt".into()),
        conds: vec![Cond::Range { key: "date".into(), lo: Some("2026-06-01".into()), hi: Some("2026-08-31".into()) }],
        order_by: Some("amount".into()),
        desc: true,
        ..Default::default()
    };
    let hits = v.query(&q);
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|(_, m)| ("2026-06-01".."2026-09").contains(&m.prop("date").unwrap())));
    let amounts: Vec<i128> = hits.iter().map(|(_, m)| as_number(m.prop("amount").unwrap()).unwrap()).collect();
    assert!(amounts.windows(2).all(|w| w[0] >= w[1]), "numeric ordering");

    // Text search over the snippet.
    let q = Query { text: Some("store #42".into()), ..Default::default() };
    assert_eq!(v.query(&q).len(), 1);

    // Reopen from the same disk: identical state.
    let before = v.stats();
    let disk = v.into_device();
    let mut v2 = Vault::open(disk, 9).unwrap();
    assert_eq!(v2.stats().objects, before.objects);
    assert_eq!(v2.get(ids[49], None).unwrap().0.prop("title"), Some("Receipt 49"));
}

#[test]
fn versions_and_revert_by_cause() {
    let mut v = Vault::format(MemDisk::new(4096), 3, 1).unwrap();
    let a = v.put(receipt(1, "turn1")).unwrap().0;
    let b = v.put(receipt(2, "turn1")).unwrap().0;
    // turn2 edits a and creates c.
    let mut edit = receipt(1, "turn2");
    edit.id = Some(a);
    edit.props[0].1 = "Receipt 1 (renamed)".into();
    v.put(edit).unwrap();
    let c = v.put(receipt(3, "turn2")).unwrap().0;
    v.commit().unwrap();
    assert_eq!(v.changes_by("turn2").len(), 2);

    let r = v.revert("turn2", "user", "undo:turn2", 50).unwrap();
    assert_eq!(r, RevertReport { reverted: 2, conflicts: 0 });
    assert_eq!(v.latest(a).unwrap().prop("title"), Some("Receipt 1"));
    assert!(v.latest(c).unwrap().deleted);
    assert!(!v.latest(b).unwrap().deleted);
    assert_eq!(v.history(a).len(), 3); // created, edited, restored

    // Undo the undo.
    v.revert("undo:turn2", "user", "redo", 51).unwrap();
    assert_eq!(v.latest(a).unwrap().prop("title"), Some("Receipt 1 (renamed)"));
    assert!(!v.latest(c).unwrap().deleted);

    // A later edit by someone else turns the old cause into a conflict.
    let mut later = receipt(2, "turn3");
    later.id = Some(b);
    later.props[0].1 = "Receipt 2 (edited)".into();
    v.put(later).unwrap();
    let r = v.revert("turn1", "user", "undo:turn1", 60).unwrap();
    assert_eq!(r.conflicts, 2); // a (changed by redo) and b (changed by turn3)

    // A later change that was itself undone leaves nothing to conflict with.
    let d = v.put(receipt(4, "turn4")).unwrap().0;
    let mut del = receipt(4, "turn5");
    del.id = Some(d);
    del.deleted = true;
    v.put(del).unwrap();
    v.revert("turn5", "user", "undo:turn5", 70).unwrap();
    assert_eq!(v.revert("turn4", "user", "undo:turn4", 71).unwrap(), RevertReport { reverted: 1, conflicts: 0 });
    assert!(v.latest(d).unwrap().deleted);
}

#[test]
fn power_cut_injection() {
    // Build a history of committed batches, then crash at every point inside
    // an uncommitted batch, including torn writes.
    let mut seed = 0x1234_5678u64;
    let mut rand = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let base = {
        let mut v = Vault::format(MemDisk::new(8192), 11, 1).unwrap();
        for n in 0..20 {
            v.put(receipt(n, "committed")).unwrap();
        }
        v.commit().unwrap();
        v.into_device()
    };
    for trial in 0..200 {
        let mut v = Vault::open(base.clone(), 1).unwrap();
        let batch = 1 + (rand() % 8) as usize;
        for n in 0..batch {
            let mut c = receipt(100 + n as u32, "uncommitted");
            c.content.extend(core::iter::repeat_n(b'x', (rand() % 3000) as usize));
            v.put(c).unwrap();
        }
        let disk = v.into_device();
        let keep = (rand() % (batch as u64 + 1)) as usize;
        let torn = (rand() % 4096) as usize;
        let crashed = disk.crash(keep, torn);
        let v2 = Vault::open(crashed, 2).unwrap_or_else(|e| panic!("trial {trial}: reopen failed: {e:?}"));
        let committed = v2.query(&Query { conds: vec![], ..Default::default() });
        let n_committed = committed.iter().filter(|(_, m)| m.cause == "committed").count();
        let n_after = committed.iter().filter(|(_, m)| m.cause == "uncommitted").count();
        assert_eq!(n_committed, 20, "trial {trial}: committed data lost");
        assert_eq!(n_after, 0, "trial {trial}: an uncommitted record survived (keep {keep} of {batch})");
        // Everything recovered is intact and readable.
        let mut v2 = v2;
        let ids: Vec<u64> = v2.query(&Query::default()).iter().map(|(id, _)| *id).collect();
        for id in ids {
            let (m, content) = v2.get(id, None).unwrap();
            assert_eq!(content.len(), m.content_len as usize);
        }
        // And the log is still writable after recovery.
        v2.put(receipt(999, "after-crash")).unwrap();
        v2.commit().unwrap();
        let reopened = Vault::open(v2.into_device(), 3).unwrap();
        assert_eq!(reopened.query(&Query { text: Some("Receipt 999".to_string()), ..Default::default() }).len(), 1);
    }
}

#[test]
fn reformat_hides_old_log() {
    let mut v = Vault::format(MemDisk::new(2048), 5, 1).unwrap();
    for n in 0..10 {
        v.put(receipt(n, "old")).unwrap();
    }
    v.commit().unwrap();
    let disk = v.into_device();
    let v = Vault::format(disk, 6, 2).unwrap();
    let v = Vault::open(v.into_device(), 7).unwrap();
    assert_eq!(v.stats().versions, 0);
}

#[test]
fn a_commit_survives_whole_or_not_at_all() {
    let base = {
        let mut v = Vault::format(MemDisk::new(8192), 5, 1).unwrap();
        v.put(receipt(1, "before")).unwrap();
        v.commit().unwrap();
        v.into_device()
    };
    for batch in 1..6usize {
        // The batch's records plus its commit record are the pending writes.
        for keep in 0..=batch + 1 {
            for torn in [0usize, 7, 300, 4096] {
                let mut d = base.clone();
                d.hold = true; // the power cut happens during the flush
                let mut v = Vault::open(d, 1).unwrap();
                for n in 0..batch {
                    v.put(receipt(10 + n as u32, "changeset")).unwrap();
                }
                v.commit().unwrap();
                let mut disk = v.into_device().crash(keep, torn);
                disk.hold = false;
                let v2 = Vault::open(disk, 2).unwrap();
                let n = v2.changes_by("changeset").len();
                assert!(n == 0 || n == batch, "batch {batch}, keep {keep}, torn {torn}: {n} of {batch} survived");
                // The commit record is header-only: it counts once its 48 bytes are on disk.
                let committed = keep > batch || (keep == batch && torn >= 48);
                assert_eq!(n == batch, committed, "batch {batch}, keep {keep}, torn {torn}: the commit record decides");
                assert_eq!(v2.changes_by("before").len(), 1);
            }
        }
    }
}

#[test]
fn stale_records_after_a_crash_never_come_back() {
    let mut v = Vault::format(MemDisk::new(8192), 9, 1).unwrap();
    v.put(receipt(1, "kept")).unwrap();
    v.commit().unwrap();
    // An uncommitted tail of equal-sized records, then a crash that keeps it.
    for n in 0..4 {
        v.put(receipt(100 + n, "stale")).unwrap();
    }
    let disk = v.into_device().crash(4, 0);
    let mut v = Vault::open(disk, 2).unwrap();
    assert_eq!(v.changes_by("stale").len(), 0);
    // New records of the same size land on top of the old tail.
    v.put(receipt(200, "fresh")).unwrap();
    v.commit().unwrap();
    let v = Vault::open(v.into_device(), 3).unwrap();
    assert_eq!(v.changes_by("stale").len(), 0, "a stale record was replayed");
    assert_eq!(v.changes_by("fresh").len(), 1);
}

#[test]
fn rollback_forgets_a_half_written_change() {
    let mut v = Vault::format(MemDisk::new(8192), 4, 1).unwrap();
    let a = v.put(receipt(1, "base")).unwrap().0;
    v.commit().unwrap();
    let mark = v.mark();
    let mut edit = receipt(1, "half");
    edit.id = Some(a);
    edit.props[0].1 = "changed".into();
    v.put(edit).unwrap();
    v.put(receipt(2, "half")).unwrap();
    v.rollback(mark);
    assert_eq!(v.latest(a).unwrap().cause, "base");
    assert_eq!(v.changes_by("half").len(), 0);
    v.put(receipt(3, "after")).unwrap();
    v.commit().unwrap();
    let v = Vault::open(v.into_device(), 2).unwrap();
    assert_eq!(v.changes_by("half").len(), 0);
    assert_eq!(v.changes_by("after").len(), 1);
}

#[test]
fn an_encrypted_vault_needs_its_passphrase_and_leaks_nothing_to_disk() {
    let pass = b"correct horse battery staple";
    let mut v = Vault::format_encrypted(MemDisk::new(4096), 77, 1, pass, 1000).unwrap();
    assert!(v.is_encrypted());
    let mut secret = receipt(1, "import/1");
    secret.props[0].1 = "Lease with Ms Hargreaves".into();
    secret.content = b"Account 4471-9920, rent 1450 EUR".to_vec();
    let id = v.put(secret).unwrap().0;
    v.commit().unwrap();
    let disk = v.into_device();
    // Nothing readable on the disk: not the title, not the content.
    for needle in [&b"Hargreaves"[..], b"4471-9920", b"Receipt", b"receipt"] {
        assert!(!disk.durable.windows(needle.len()).any(|w| w == needle), "{:?} is on the disk in plaintext", core::str::from_utf8(needle));
    }
    let mut d = disk.clone();
    assert_eq!(Vault::<MemDisk>::inspect(&mut d).unwrap(), Kind::Encrypted);
    assert!(matches!(Vault::open(disk.clone(), 2), Err(Error::Locked)));
    assert!(matches!(Vault::open_with(disk.clone(), 2, Some(b"wrong horse")), Err(Error::WrongKey)));
    let mut v = Vault::open_with(disk, 2, Some(pass)).unwrap();
    let (meta, content) = v.get(id, None).unwrap();
    assert_eq!(meta.prop("title"), Some("Lease with Ms Hargreaves"));
    assert_eq!(content, b"Account 4471-9920, rent 1450 EUR");
    // Revert and new writes keep working, and survive another reopen.
    v.put(receipt(2, "turn1")).unwrap();
    v.commit().unwrap();
    v.revert("turn1", "user", "undo", 3).unwrap();
    v.commit().unwrap();
    let v = Vault::open_with(v.into_device(), 3, Some(pass)).unwrap();
    assert_eq!(v.stats().objects, 1, "the reverted creation is gone");
    assert!(v.latest(id).is_some());
}

#[test]
fn encrypted_commits_are_still_all_or_nothing_and_tampering_stops_replay() {
    let pass = b"pw";
    let base = {
        let mut v = Vault::format_encrypted(MemDisk::new(8192), 5, 1, pass, 100).unwrap();
        v.put(receipt(1, "before")).unwrap();
        v.commit().unwrap();
        v.into_device()
    };
    for keep in 0..=4 {
        let mut d = base.clone();
        d.hold = true;
        let mut v = Vault::open_with(d, 1, Some(pass)).unwrap();
        for n in 0..3 {
            v.put(receipt(10 + n, "changeset")).unwrap();
        }
        v.commit().unwrap();
        let mut disk = v.into_device().crash(keep, 0);
        disk.hold = false;
        let v2 = Vault::open_with(disk, 2, Some(pass)).unwrap();
        let n = v2.changes_by("changeset").len();
        assert_eq!(n, if keep > 3 { 3 } else { 0 }, "keep {keep}");
    }
    // Flip one byte inside the sealed record: authentication fails, replay stops there.
    let mut v = Vault::open_with(base.clone(), 3, Some(pass)).unwrap();
    v.put(receipt(7, "later")).unwrap();
    v.commit().unwrap();
    let mut disk = v.into_device();
    let at = 8 * SECTOR + 48 + 20; // inside the first record's sealed payload
    disk.durable[at] ^= 1;
    let v = Vault::open_with(disk, 4, Some(pass)).unwrap();
    assert_eq!(v.stats().objects, 0, "a tampered record is not trusted, nor anything after it");
}

#[test]
fn a_keyed_vault_needs_its_key_and_keeps_the_key_area() {
    let key = [0x42u8; 32];
    let mut v = Vault::format_keyed(MemDisk::new(2048), 7, 1000, &key, b"slots and a sealed blob").unwrap();
    let mut c = receipt(1, "c1");
    c.content = b"code 4417".to_vec();
    v.put(c).unwrap();
    v.commit().unwrap();
    let mut disk = v.into_device();
    assert_eq!(Vault::<MemDisk>::inspect(&mut disk).unwrap(), Kind::Encrypted);
    assert_eq!(Vault::<MemDisk>::key_area(&mut disk).unwrap().as_deref(), Some(&b"slots and a sealed blob"[..]));
    disk.flush().unwrap();
    assert!(!disk.durable.windows(9).any(|w| w == b"code 4417"));
    assert!(matches!(Vault::open_with(disk.clone(), 9, Some(b"anything")), Err(_)));
    assert!(matches!(Vault::open_keyed(disk.clone(), 9, &[0x43; 32]), Err(Error::WrongKey)));
    let mut v = Vault::open_keyed(disk, 9, &key).unwrap();
    assert_eq!(v.stats().objects, 1);
    v.set_key_area(b"re-wrapped").unwrap();
    let mut disk = v.into_device();
    assert_eq!(Vault::<MemDisk>::key_area(&mut disk).unwrap().as_deref(), Some(&b"re-wrapped"[..]));
}
