//! Client side of vaultd's protocol. Calls are synchronous: the Vault is a
//! local service, so a round trip takes milliseconds.

use alloc::string::String;
use alloc::vec::Vec;
use crate::proto::vault::{self as msg, Object};
use crate::proto::{Reader, Writer};
use crate::{Error, Handle};

pub struct VaultClient {
    ch: Handle,
    next: u32,
}

/// One object write for [`VaultClient::put_items`].
pub struct PutItem<'a> {
    pub id: Option<u64>,
    pub ty: &'a str,
    pub props: &'a [(String, String)],
    pub content: &'a [u8],
    pub deleted: bool,
}

pub struct QuerySpec<'a> {
    pub ty: Option<&'a str>,
    /// (op, key, value, hi): op is '=', '~' (contains) or '[' (range).
    pub conds: Vec<(u8, &'a str, &'a str, Option<&'a str>)>,
    pub text: Option<&'a str>,
    pub order_by: Option<&'a str>,
    pub desc: bool,
    pub limit: u32,
}

impl Default for QuerySpec<'_> {
    fn default() -> Self {
        QuerySpec { ty: None, conds: Vec::new(), text: None, order_by: None, desc: false, limit: 200 }
    }
}

impl VaultClient {
    pub fn new(ch: Handle) -> Self {
        VaultClient { ch, next: 1 }
    }

    fn call(&mut self, kind: u8, build: impl FnOnce(Writer) -> Writer) -> Result<Vec<u8>, String> {
        self.next += 1;
        let req = self.next;
        let m = build(Writer::new(kind).u32(msg::REQ, req)).finish();
        crate::send(self.ch, &m, &[]).map_err(|e| alloc::format!("vault unreachable: {e:?}"))?;
        loop {
            match crate::try_recv(self.ch) {
                Ok((data, _)) => {
                    let Some(r) = Reader::new(&data) else { continue };
                    if r.u32(msg::REQ) != Some(req) {
                        continue;
                    }
                    if r.kind == msg::ERROR {
                        return Err(r.string(msg::ERROR_TEXT));
                    }
                    return Ok(data);
                }
                Err(Error::ShouldWait) => {
                    crate::wait(&[self.ch], Some(10_000_000)).map_err(|e| alloc::format!("vault timeout: {e:?}"))?;
                }
                Err(e) => return Err(alloc::format!("vault channel: {e:?}")),
            }
        }
    }

    /// Writes many objects in one pipelined burst (vaultd commits them
    /// together). Returns the new ids in order.
    pub fn put_many(&mut self, items: &[(&str, Vec<(String, String)>, Vec<u8>)], actor: &str, cause: &str) -> Result<Vec<u64>, String> {
        let items: Vec<PutItem> = items.iter().map(|(ty, props, content)| PutItem { id: None, ty, props, content, deleted: false }).collect();
        self.put_items(&items, actor, cause)
    }

    /// Writes new versions (or new objects) in one pipelined burst under one
    /// cause, so vaultd group-commits them together.
    pub fn put_items(&mut self, items: &[PutItem], actor: &str, cause: &str) -> Result<Vec<u64>, String> {
        let first = self.next + 1;
        for it in items {
            self.next += 1;
            let mut w = Writer::new(msg::PUT).u32(msg::REQ, self.next).str(msg::TYPE, it.ty);
            if let Some(id) = it.id {
                w = w.u64(msg::ID, id);
            }
            for (k, v) in it.props {
                w = w.str(msg::KEY, k).str(msg::VALUE, v);
            }
            if it.deleted {
                w = w.u8(msg::DELETED, 1);
            }
            let m = w.bytes(msg::CONTENT, it.content).str(msg::ACTOR, actor).str(msg::CAUSE, cause).finish();
            crate::send(self.ch, &m, &[]).map_err(|e| alloc::format!("vault unreachable: {e:?}"))?;
        }
        let mut ids = alloc::vec![0u64; items.len()];
        let mut got = 0;
        while got < items.len() {
            match crate::try_recv(self.ch) {
                Ok((data, _)) => {
                    let Some(r) = Reader::new(&data) else { continue };
                    let Some(req) = r.u32(msg::REQ) else { continue };
                    if req < first || req > self.next {
                        continue;
                    }
                    if r.kind == msg::ERROR {
                        return Err(r.string(msg::ERROR_TEXT));
                    }
                    ids[(req - first) as usize] = r.u64(msg::ID).unwrap_or(0);
                    got += 1;
                }
                Err(Error::ShouldWait) => {
                    crate::wait(&[self.ch], Some(30_000_000)).map_err(|e| alloc::format!("vault timeout: {e:?}"))?;
                }
                Err(e) => return Err(alloc::format!("vault channel: {e:?}")),
            }
        }
        Ok(ids)
    }

    pub fn put(
        &mut self,
        id: Option<u64>,
        ty: &str,
        props: &[(&str, &str)],
        content: &[u8],
        actor: &str,
        cause: &str,
    ) -> Result<(u64, u32), String> {
        let data = self.call(msg::PUT, |mut w| {
            if let Some(id) = id {
                w = w.u64(msg::ID, id);
            }
            w = w.str(msg::TYPE, ty);
            for (k, v) in props {
                w = w.str(msg::KEY, k).str(msg::VALUE, v);
            }
            w.bytes(msg::CONTENT, content).str(msg::ACTOR, actor).str(msg::CAUSE, cause)
        })?;
        let r = Reader::new(&data).unwrap();
        Ok((r.u64(msg::ID).unwrap_or(0), r.u32(msg::VERSION).unwrap_or(0)))
    }

    pub fn get(&mut self, id: u64) -> Result<Object, String> {
        let data = self.call(msg::GET, |w| w.u64(msg::ID, id))?;
        Ok(Object::read(&Reader::new(&data).unwrap()))
    }

    pub fn query(&mut self, q: &QuerySpec) -> Result<Vec<Object>, String> {
        let data = self.call(msg::QUERY, |mut w| {
            if let Some(t) = q.ty {
                w = w.str(msg::TYPE, t);
            }
            for (op, k, v, hi) in &q.conds {
                w = w.bytes(msg::COND, &msg::cond(*op, k, v, *hi));
            }
            if let Some(t) = q.text {
                w = w.str(msg::TEXT, t);
            }
            if let Some(o) = q.order_by {
                w = w.str(msg::ORDER, o).u8(msg::DESC, q.desc as u8);
            }
            w.u32(msg::LIMIT, q.limit)
        })?;
        let r = Reader::new(&data).unwrap();
        Ok(r.fields()
            .filter(|(t, _)| *t == msg::ITEM)
            .filter_map(|(_, item)| Reader::new(item).map(|ir| Object::read(&ir)))
            .collect())
    }

    /// Undoes everything `cause` did; returns (reverted, conflicts).
    pub fn revert(&mut self, cause: &str, actor: &str, new_cause: &str) -> Result<(u32, u32), String> {
        let data = self.call(msg::REVERT, |w| w.str(msg::CAUSE, cause).str(msg::ACTOR, actor).str(msg::NEW_CAUSE, new_cause))?;
        let r = Reader::new(&data).unwrap();
        Ok((r.u32(msg::COUNT).unwrap_or(0), r.u32(msg::CONFLICTS).unwrap_or(0)))
    }

    /// Applies an encoded changeset with its journal record (shell::wire).
    pub fn apply(&mut self, changeset: &[u8], entry: &[u8]) -> Result<u32, String> {
        let data = self.call(msg::APPLY, |w| w.bytes(msg::CHANGESET, changeset).bytes(msg::ENTRY, entry))?;
        Ok(Reader::new(&data).unwrap().u32(msg::COUNT).unwrap_or(0))
    }

    /// Undoes `target`'s cause and records `entry` (shell::wire encodings).
    pub fn undo(&mut self, target: &[u8], entry: &[u8]) -> Result<(u32, u32), String> {
        let data = self.call(msg::UNDO, |w| w.bytes(msg::TARGET, target).bytes(msg::ENTRY, entry))?;
        let r = Reader::new(&data).unwrap();
        Ok((r.u32(msg::COUNT).unwrap_or(0), r.u32(msg::CONFLICTS).unwrap_or(0)))
    }

    /// 0 open, 1 locked (needs its passphrase), 2 new (choose a passphrase).
    /// Writes a system image into the slot that isn't running (1 MiB at a
    /// time); it boots next, on trial.
    pub fn install(&mut self, image: &[u8]) -> Result<String, String> {
        self.call(msg::INSTALL, |w| w.u8(msg::FLAG, 0).u64(msg::COUNT, image.len() as u64))?;
        for (i, chunk) in image.chunks(1 << 20).enumerate() {
            self.call(msg::INSTALL, |w| w.u8(msg::FLAG, 1).u64(msg::ID, (i << 20) as u64).bytes(msg::CONTENT, chunk))?;
        }
        let data = self.call(msg::INSTALL, |w| w.u8(msg::FLAG, 2))?;
        Ok(Reader::new(&data).map(|r| r.string(msg::TEXT)).unwrap_or_default())
    }

    /// Marks the running A/B slot good (the system came up).
    pub fn boot_good(&mut self) -> Result<String, String> {
        let data = self.call(msg::BOOT_GOOD, |w| w)?;
        Ok(Reader::new(&data).map(|r| r.string(msg::TEXT)).unwrap_or_default())
    }

    pub fn lock_state(&mut self) -> Result<u8, String> {
        let data = self.call(msg::LOCK_STATE, |w| w)?;
        Ok(Reader::new(&data).unwrap().u8(msg::FLAG).unwrap_or(0))
    }

    /// Unlocks (or creates) the encrypted vault. The passphrase is wiped from
    /// this buffer by the caller; it is never logged.
    /// A Vault sealed to the TPM whose startup changed: open it with the
    /// recovery key and seal it again under a new passphrase.
    pub fn recover(&mut self, recovery: &[u8], passphrase: &[u8]) -> Result<(), String> {
        self.call(msg::RECOVER, |w| w.bytes(msg::TEXT, recovery).bytes(msg::VALUE, passphrase)).map(|_| ())
    }

    /// Unlocks (or creates) an encrypted Vault. A new Vault sealed to the
    /// TPM returns its recovery key, to show the person once.
    pub fn unlock(&mut self, passphrase: &[u8]) -> Result<String, String> {
        let data = self.call(msg::UNLOCK, |w| w.bytes(msg::TEXT, passphrase))?;
        Ok(Reader::new(&data).map(|r| r.string(msg::TEXT)).unwrap_or_default())
    }

    /// What `cause` did to each object (shell::wire diff encodings).
    pub fn diff(&mut self, cause: &str) -> Result<Vec<Vec<u8>>, String> {
        let data = self.call(msg::DIFF, |w| w.str(msg::CAUSE, cause))?;
        let r = Reader::new(&data).unwrap();
        Ok(r.fields().filter(|(t, _)| *t == msg::ITEM).map(|(_, v)| v.to_vec()).collect())
    }

    pub fn record(&mut self, entry: &[u8]) -> Result<(), String> {
        self.call(msg::RECORD, |w| w.bytes(msg::ENTRY, entry)).map(|_| ())
    }

    /// The journal entries, oldest first (shell::wire encodings).
    pub fn journal(&mut self) -> Result<Vec<Vec<u8>>, String> {
        let data = self.call(msg::JOURNAL, |w| w)?;
        let r = Reader::new(&data).unwrap();
        Ok(r.fields().filter(|(t, _)| *t == msg::ITEM).map(|(_, v)| v.to_vec()).collect())
    }

    /// (objects, versions, used bytes, capacity bytes)
    pub fn stats(&mut self) -> Result<(u64, u64, u64, u64), String> {
        let data = self.call(msg::STATS, |w| w)?;
        let r = Reader::new(&data).unwrap();
        Ok((
            r.u64(msg::OBJECTS).unwrap_or(0),
            r.u64(msg::VERSIONS).unwrap_or(0),
            r.u64(msg::USED).unwrap_or(0),
            r.u64(msg::CAPACITY).unwrap_or(0),
        ))
    }
}
