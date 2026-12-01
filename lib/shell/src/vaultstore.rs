//! [`Store`] over a `vault::Vault` the caller owns. The host simulator uses
//! it directly; vaultd runs this same code for the broker's requests, so a
//! changeset and its journal record land in one atomic commit in both.

use crate::broker::{Entry, JOURNAL_CAUSE, JOURNAL_TYPE};
use crate::change::{Changeset, Op};
use crate::{Row, Store, materialize};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use vault::{BlockDevice, Change, Query, Vault};

fn err(e: vault::Error) -> String {
    format!("vault: {e:?}")
}

/// Runs `f`, then commits; rolls everything back if `f` fails half-way.
fn atomically<D: BlockDevice, T>(v: &mut Vault<D>, f: impl FnOnce(&mut Vault<D>) -> Result<T, String>) -> Result<T, String> {
    let mark = v.mark();
    match f(v) {
        Ok(t) => {
            v.commit().map_err(err)?;
            Ok(t)
        }
        Err(e) => {
            v.rollback(mark);
            Err(e)
        }
    }
}

/// The journal record for `cause`, if any: (object id, entry).
fn find_effect<D: BlockDevice>(v: &Vault<D>, cause: &str) -> Option<(u64, Entry)> {
    let q = Query { ty: Some(JOURNAL_TYPE.into()), conds: alloc::vec![vault::Cond::Eq("cause".into(), cause.into())], ..Default::default() };
    v.query(&q).into_iter().next().map(|(id, m)| (id, Entry::from_props(&m.props)))
}

fn put_effect<D: BlockDevice>(v: &mut Vault<D>, id: Option<u64>, e: &Entry, seq: Option<u32>) -> Result<(), String> {
    let seq = match (seq, id) {
        (Some(s), _) => s,
        (None, Some(id)) => v.latest(id).and_then(|m| m.prop("seq")).and_then(|s| s.parse().ok()).unwrap_or(0),
        (None, None) => v.query(&Query { ty: Some(JOURNAL_TYPE.into()), ..Default::default() }).len() as u32 + 1,
    };
    v.put(Change {
        id,
        ty: JOURNAL_TYPE.into(),
        props: e.to_props(seq),
        content: Vec::new(),
        actor: String::from("broker"),
        cause: JOURNAL_CAUSE.into(),
        time: e.time,
        deleted: false,
    })
    .map_err(err)?;
    Ok(())
}

/// Applies a changeset's operations to a Vault without committing.
pub fn apply_ops<D: BlockDevice>(v: &mut Vault<D>, cs: &Changeset, actor: &str, cause: &str, time: u64) -> Result<(), String> {
    // Optimistic concurrency: refuse the whole changeset if anything moved.
    for op in &cs.ops {
        if let Op::Set { id, version, .. } | Op::Delete { id, version } | Op::Append { id, version, .. } | Op::Write { id, version, .. } = op {
            match v.latest(*id) {
                Some(m) if m.version == *version && !m.deleted => {}
                Some(_) => return Err(format!("object #{id} changed since it was read; read it again")),
                None => return Err(format!("object #{id} does not exist")),
            }
        }
    }
    for op in &cs.ops {
        let put = match op {
            Op::Create { .. } => materialize(op, None),
            Op::Set { id, .. } | Op::Delete { id, .. } | Op::Append { id, .. } | Op::Write { id, .. } => {
                let (meta, content) = v.get(*id, None).map_err(err)?;
                materialize(op, Some((&meta.ty, &meta.props, &content)))
            }
        };
        v.put(Change {
            id: put.id,
            ty: put.ty,
            props: put.props,
            content: put.content,
            actor: actor.into(),
            cause: cause.into(),
            time,
            deleted: put.deleted,
        })
        .map_err(err)?;
    }
    Ok(())
}

impl<D: BlockDevice> Store for Vault<D> {
    fn rows(&mut self, ty: Option<&str>) -> Result<Vec<Row>, String> {
        let q = Query { ty: ty.map(String::from), ..Default::default() };
        Ok(self
            .query(&q)
            .into_iter()
            .filter(|(_, m)| ty.is_some() || !crate::SYSTEM_TYPES.contains(&m.ty.as_str()))
            .map(|(id, m)| Row { id, version: m.version, ty: m.ty.clone(), props: m.props.clone(), snippet: m.snippet.clone() })
            .collect())
    }

    fn content(&mut self, id: u64) -> Result<Vec<u8>, String> {
        self.get(id, None).map(|(_, c)| c).map_err(err)
    }

    fn apply(&mut self, cs: &Changeset, effect: &Entry) -> Result<usize, String> {
        atomically(self, |v| {
            apply_ops(v, cs, &effect.agent, &effect.cause, effect.time)?;
            put_effect(v, None, effect, None)?;
            Ok(cs.ops.len())
        })
    }

    fn revert(&mut self, target: &Entry, effect: &Entry) -> Result<(u32, u32), String> {
        atomically(self, |v| {
            let r = v.revert(&target.cause, &effect.agent, &effect.cause, effect.time).map_err(err)?;
            let mut e = effect.clone();
            e.objects = r.reverted;
            put_effect(v, None, &e, None)?;
            if let Some((id, mut t)) = find_effect(v, &target.cause) {
                t.undone_by = Some(effect.cause.clone());
                put_effect(v, Some(id), &t, None)?;
            }
            Ok((r.reverted as u32, r.conflicts as u32))
        })
    }

    fn record(&mut self, effect: &Entry) -> Result<(), String> {
        atomically(self, |v| put_effect(v, None, effect, None))
    }

    fn journal(&mut self) -> Result<Vec<Entry>, String> {
        let mut rows: Vec<(String, Entry)> = self
            .query(&Query { ty: Some(JOURNAL_TYPE.into()), ..Default::default() })
            .into_iter()
            .map(|(_, m)| (m.prop("seq").unwrap_or("").into(), Entry::from_props(&m.props)))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(rows.into_iter().map(|(_, e)| e).collect())
    }
}
