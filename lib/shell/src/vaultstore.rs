//! [`Store`] over a `vault::Vault` the caller owns (the simulator, tests,
//! and later vaultd itself, which will run changesets server-side).

use crate::change::{Changeset, Op};
use crate::{Row, Store, materialize};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use vault::{BlockDevice, Change, Query, Vault};

fn err(e: vault::Error) -> String {
    format!("vault: {e:?}")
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

    fn apply(&mut self, cs: &Changeset, actor: &str, cause: &str, time: u64) -> Result<usize, String> {
        // Optimistic concurrency: refuse the whole changeset if anything moved.
        for op in &cs.ops {
            if let Op::Set { id, version, .. } | Op::Delete { id, version } | Op::Append { id, version, .. } = op {
                match self.latest(*id) {
                    Some(m) if m.version == *version && !m.deleted => {}
                    Some(_) => return Err(format!("object #{id} changed since it was read; read it again")),
                    None => return Err(format!("object #{id} does not exist")),
                }
            }
        }
        for op in &cs.ops {
            let put = match op {
                Op::Create { .. } => materialize(op, None),
                Op::Set { id, .. } | Op::Delete { id, .. } | Op::Append { id, .. } => {
                    let (meta, content) = self.get(*id, None).map_err(err)?;
                    materialize(op, Some((&meta.ty, &meta.props, &content)))
                }
            };
            self.put(Change {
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
        self.commit().map_err(err)?;
        Ok(cs.ops.len())
    }

    fn revert(&mut self, cause: &str, actor: &str, new_cause: &str, time: u64) -> Result<(u32, u32), String> {
        let r = Vault::revert(self, cause, actor, new_cause, time).map_err(err)?;
        Ok((r.reverted as u32, r.conflicts as u32))
    }
}
