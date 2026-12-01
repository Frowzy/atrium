//! Client side of netd's socket protocol.

use alloc::string::String;
use alloc::vec::Vec;
use rt::Handle;
use rt::proto::{Reader, Writer, net as msg};

pub struct Net {
    pub ch: Handle,
    next_req: u32,
}

pub enum NetEvent {
    LinkUp(String),
    Resolved { req: u32, result: Result<[u8; 4], String> },
    Connected { req: u32, result: Result<u32, String> },
    Data { sock: u32, data: Vec<u8> },
    Closed { sock: u32, error: Option<String> },
}

impl Net {
    pub fn new(ch: Handle) -> Self {
        Net { ch, next_req: 1 }
    }

    fn req(&mut self) -> u32 {
        self.next_req += 1;
        self.next_req
    }

    pub fn resolve(&mut self, host: &str) -> u32 {
        let req = self.req();
        let m = Writer::new(msg::RESOLVE).u32(msg::REQ, req).str(msg::HOST, host).finish();
        let _ = rt::send(self.ch, &m, &[]);
        req
    }

    pub fn connect(&mut self, ip: [u8; 4], port: u16) -> u32 {
        let req = self.req();
        let m = Writer::new(msg::CONNECT).u32(msg::REQ, req).bytes(msg::ADDR, &ip).u32(msg::PORT, port as u32).finish();
        let _ = rt::send(self.ch, &m, &[]);
        req
    }

    pub fn send(&self, sock: u32, data: &[u8]) {
        for chunk in data.chunks(60 * 1024) {
            let m = Writer::new(msg::SEND).u32(msg::SOCK, sock).bytes(msg::DATA_FIELD, chunk).finish();
            let _ = rt::send(self.ch, &m, &[]);
        }
    }

    pub fn close(&self, sock: u32) {
        let _ = rt::send(self.ch, &Writer::new(msg::CLOSE).u32(msg::SOCK, sock).finish(), &[]);
    }
}

pub fn decode(data: &[u8]) -> Option<NetEvent> {
    let r = Reader::new(data)?;
    let error = r.str(msg::ERROR).map(String::from);
    Some(match r.kind {
        msg::LINK_UP => NetEvent::LinkUp(r.string(msg::TEXT)),
        msg::RESOLVED => {
            let req = r.u32(msg::REQ)?;
            let result = match error {
                Some(e) => Err(e),
                None => Ok(<[u8; 4]>::try_from(r.get(msg::ADDR)?).ok()?),
            };
            NetEvent::Resolved { req, result }
        }
        msg::CONNECTED => {
            let req = r.u32(msg::REQ)?;
            let result = match error {
                Some(e) => Err(e),
                None => Ok(r.u32(msg::SOCK)?),
            };
            NetEvent::Connected { req, result }
        }
        msg::DATA => NetEvent::Data { sock: r.u32(msg::SOCK)?, data: r.get(msg::DATA_FIELD)?.to_vec() },
        msg::CLOSED => NetEvent::Closed { sock: r.u32(msg::SOCK)?, error },
        _ => return None,
    })
}
