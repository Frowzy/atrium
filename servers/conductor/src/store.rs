//! The shell's [`shell::Store`] over vaultd. (Interim: the conductor still
//! holds the Vault channel. In M1.3 proper this moves into a separate broker
//! server, so the model-facing process holds no write capability at all.)

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use rt::vault::{PutItem, QuerySpec, VaultClient};
use shell::change::{Changeset, Op};
use shell::{Row, Store, materialize};

pub struct VaultStore<'a>(pub &'a mut VaultClient);

impl Store for VaultStore<'_> {
    fn rows(&mut self, ty: Option<&str>) -> Result<Vec<Row>, String> {
        let q = QuerySpec { ty, limit: 100_000, ..Default::default() };
        Ok(self
            .0
            .query(&q)?
            .into_iter()
            .filter(|o| ty.is_some() || !shell::SYSTEM_TYPES.contains(&o.ty.as_str()))
            .map(|o| Row { id: o.id, version: o.version, ty: o.ty, props: o.props, snippet: o.snippet })
            .collect())
    }

    fn content(&mut self, id: u64) -> Result<Vec<u8>, String> {
        Ok(self.0.get(id)?.content.unwrap_or_default())
    }

    fn apply(&mut self, cs: &Changeset, actor: &str, cause: &str, _time: u64) -> Result<usize, String> {
        let mut puts = Vec::new();
        for op in &cs.ops {
            let put = match op {
                Op::Create { .. } => materialize(op, None),
                Op::Set { id, version, .. } | Op::Delete { id, version } | Op::Append { id, version, .. } => {
                    let o = self.0.get(*id)?;
                    if o.version != *version || o.deleted {
                        return Err(format!("object #{id} changed since it was read; read it again"));
                    }
                    materialize(op, Some((&o.ty, &o.props, o.content.as_deref().unwrap_or(&[]))))
                }
            };
            puts.push(put);
        }
        let items: Vec<PutItem> =
            puts.iter().map(|p| PutItem { id: p.id, ty: &p.ty, props: &p.props, content: &p.content, deleted: p.deleted }).collect();
        self.0.put_items(&items, actor, cause)?;
        Ok(items.len())
    }

    fn revert(&mut self, cause: &str, actor: &str, new_cause: &str, _time: u64) -> Result<(u32, u32), String> {
        self.0.revert(cause, actor, new_cause)
    }
}
