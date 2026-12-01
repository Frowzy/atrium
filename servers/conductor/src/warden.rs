//! Client side of the broker (warden). The conductor holds no Vault
//! capability: everything it reads or changes goes through here, and what
//! comes back is what Claude may see.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use rt::proto::{Reader, Writer, warden as msg};
use rt::{Error, Handle};

pub struct Warden {
    pub ch: Handle,
    next: u32,
    /// Events (REQ 0) that arrived while waiting for a reply.
    events: VecDeque<Vec<u8>>,
}

/// What the warden made of a request: the text for the model, the
/// benchmark line, and whether it failed.
pub struct Reply {
    pub text: String,
    pub line: String,
    pub error: bool,
}

impl Warden {
    pub fn new(ch: Handle) -> Self {
        Warden { ch, next: 0, events: VecDeque::new() }
    }

    pub fn call(&mut self, kind: u8, build: impl FnOnce(Writer) -> Writer) -> Result<Vec<u8>, String> {
        self.next += 1;
        let req = self.next;
        let m = build(Writer::new(kind).u32(msg::REQ, req)).finish();
        rt::send(self.ch, &m, &[]).map_err(|e| alloc::format!("broker unreachable: {e:?}"))?;
        loop {
            match rt::try_recv(self.ch) {
                Ok((data, _)) => {
                    let Some(r) = Reader::new(&data) else { continue };
                    match r.u32(msg::REQ) {
                        Some(n) if n == req => {
                            if r.kind == msg::FAILED {
                                return Err(r.string(msg::TEXT));
                            }
                            return Ok(data);
                        }
                        Some(0) => self.events.push_back(data),
                        _ => {}
                    }
                }
                Err(Error::ShouldWait) => {
                    // No timeout: the broker may be waiting for the person
                    // to unlock the Vault.
                    rt::wait(&[self.ch], None).map_err(|e| alloc::format!("broker channel: {e:?}"))?;
                }
                Err(e) => return Err(alloc::format!("broker channel: {e:?}")),
            }
        }
    }

    /// A request answered with RESULT.
    pub fn ask(&mut self, kind: u8, build: impl FnOnce(Writer) -> Writer) -> Reply {
        match self.call(kind, build) {
            Ok(data) => {
                let r = Reader::new(&data).unwrap();
                Reply { text: r.string(msg::TEXT), line: r.string(msg::LINE), error: r.u8(msg::ERROR).unwrap_or(0) != 0 }
            }
            Err(e) => Reply { text: alloc::format!("Error: {e}"), line: String::from("error"), error: true },
        }
    }

    /// Events that arrived on the channel (APPROVED), oldest first.
    pub fn events(&mut self) -> Vec<Vec<u8>> {
        while let Ok((data, _)) = rt::try_recv(self.ch) {
            if Reader::new(&data).is_some_and(|r| r.u32(msg::REQ) == Some(0)) {
                self.events.push_back(data);
            }
        }
        self.events.drain(..).collect()
    }
}
