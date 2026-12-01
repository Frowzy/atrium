//! One HTTPS connection: DNS → TCP (via netd) → TLS 1.3, all event-driven.

use crate::netclient::{Net, NetEvent};
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use crypto::drbg::Drbg;
use x509::RootStore;

pub enum Event {
    Ready,
    Data(Vec<u8>),
    Closed(Option<String>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Idle,
    Resolving(u32),
    Connecting(u32),
    Handshaking,
    Ready,
    Closed,
}

pub struct Https {
    pub host: String,
    port: u16,
    roots: Arc<RootStore>,
    rng: Drbg,
    phase: Phase,
    sock: u32,
    tls: Option<tls::Client>,
    pub suite: Option<&'static str>,
    started_us: u64,
    pub handshake_ms: u64,
    /// Fixed address (skips DNS); used to point dev builds at a mock server.
    pub addr: Option<[u8; 4]>,
}

impl Https {
    pub fn new(host: &str, port: u16, roots: Arc<RootStore>) -> Https {
        let mut seed = [0u8; 48];
        rt::fill_random(&mut seed);
        Https {
            host: host.to_string(),
            port,
            roots,
            rng: Drbg::new(&seed),
            phase: Phase::Idle,
            sock: 0,
            tls: None,
            suite: None,
            started_us: 0,
            handshake_ms: 0,
            addr: None,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    pub fn is_idle(&self) -> bool {
        matches!(self.phase, Phase::Idle | Phase::Closed)
    }

    pub fn open(&mut self, net: &mut Net) {
        let mut entropy = [0u8; 32];
        rt::fill_random(&mut entropy);
        self.rng.reseed(&entropy);
        self.started_us = rt::now_us();
        self.sock = 0;
        self.phase = match self.addr {
            Some(ip) => Phase::Connecting(net.connect(ip, self.port)),
            None => Phase::Resolving(net.resolve(&self.host)),
        };
    }

    fn flush(&mut self, net: &Net) {
        if let Some(t) = self.tls.as_mut() {
            let out = t.take_output();
            if !out.is_empty() {
                net.send(self.sock, &out);
            }
        }
    }

    pub fn send(&mut self, net: &Net, data: &[u8]) -> Result<(), String> {
        let t = self.tls.as_mut().ok_or_else(|| "not connected".to_string())?;
        t.write(data).map_err(|e| alloc::format!("{e:?}"))?;
        self.flush(net);
        Ok(())
    }

    pub fn close(&mut self, net: &Net) {
        if let Some(t) = self.tls.as_mut() {
            t.close();
        }
        self.flush(net);
        if self.sock != 0 {
            net.close(self.sock);
        }
        self.tls = None;
        self.phase = Phase::Closed;
    }

    fn fail(&mut self, net: &Net, why: String) -> Vec<Event> {
        if self.sock != 0 {
            net.close(self.sock);
        }
        self.tls = None;
        self.phase = Phase::Closed;
        alloc::vec![Event::Closed(Some(why))]
    }

    pub fn on_net(&mut self, net: &mut Net, ev: &NetEvent) -> Vec<Event> {
        let mut out = Vec::new();
        match ev {
            NetEvent::Resolved { req, result } if self.phase == Phase::Resolving(*req) => match result {
                Ok(ip) => self.phase = Phase::Connecting(net.connect(*ip, self.port)),
                Err(e) => return self.fail(net, alloc::format!("cannot resolve {}: {e}", self.host)),
            },
            NetEvent::Connected { req, result } if self.phase == Phase::Connecting(*req) => match result {
                Ok(sock) => {
                    self.sock = *sock;
                    let now = rt::unix_time() as i64;
                    self.tls = Some(tls::Client::new(&self.host, self.roots.clone(), now, &mut self.rng, Some("http/1.1")));
                    self.flush(net);
                    self.phase = Phase::Handshaking;
                }
                Err(e) => return self.fail(net, alloc::format!("cannot connect to {}: {e}", self.host)),
            },
            NetEvent::Data { sock, data } if *sock == self.sock && self.tls.is_some() => {
                let t = self.tls.as_mut().unwrap();
                if let Err(e) = t.feed(data) {
                    return self.fail(net, alloc::format!("TLS error: {e:?}"));
                }
                self.flush(net);
                let t = self.tls.as_mut().unwrap();
                if self.phase == Phase::Handshaking && t.is_connected() {
                    self.phase = Phase::Ready;
                    self.suite = t.suite().map(|s| s.name());
                    self.handshake_ms = (rt::now_us() - self.started_us) / 1000;
                    out.push(Event::Ready);
                }
                let t = self.tls.as_mut().unwrap();
                let plain = t.take_plaintext();
                if !plain.is_empty() {
                    out.push(Event::Data(plain));
                }
                if t.is_closed() {
                    self.close(net);
                    out.push(Event::Closed(None));
                }
            }
            NetEvent::Closed { sock, error } if *sock == self.sock && self.phase != Phase::Closed => {
                self.tls = None;
                self.phase = Phase::Closed;
                out.push(Event::Closed(error.clone()));
            }
            _ => {}
        }
        out
    }
}
