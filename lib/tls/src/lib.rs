//! A TLS 1.3 client (RFC 8446), sans-IO: feed it bytes from the socket, send
//! the bytes it produces, read and write application data.
//!
//! Supported: X25519 key exchange; TLS_AES_128_GCM_SHA256,
//! TLS_AES_256_GCM_SHA384 and TLS_CHACHA20_POLY1305_SHA256; RSA-PSS
//! CertificateVerify; RSA certificate chains validated with `x509`; SNI and
//! ALPN; KeyUpdate. Not supported (yet): HelloRetryRequest, PSK/resumption,
//! client certificates, ECDSA certificates.
#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use crypto::aes::AesGcm;
use crypto::drbg::Drbg;
use crypto::{HashAlg, chacha, hkdf_expand, hkdf_extract, hmac, x25519};
use x509::{PublicKey, RootStore};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The peer sent a fatal alert with this description code.
    Alert(u8),
    Protocol(&'static str),
    Certificate(x509::Error),
    BadSignature,
    Decrypt,
    Closed,
}

const CT_CHANGE_CIPHER_SPEC: u8 = 20;
const CT_ALERT: u8 = 21;
const CT_HANDSHAKE: u8 = 22;
const CT_APPLICATION_DATA: u8 = 23;

const HS_CLIENT_HELLO: u8 = 1;
const HS_SERVER_HELLO: u8 = 2;
const HS_NEW_SESSION_TICKET: u8 = 4;
const HS_ENCRYPTED_EXTENSIONS: u8 = 8;
const HS_CERTIFICATE: u8 = 11;
const HS_CERTIFICATE_REQUEST: u8 = 13;
const HS_CERTIFICATE_VERIFY: u8 = 15;
const HS_FINISHED: u8 = 20;
const HS_KEY_UPDATE: u8 = 24;

const HRR_RANDOM: [u8; 32] = [
    0xCF, 0x21, 0xAD, 0x74, 0xE5, 0x9A, 0x61, 0x11, 0xBE, 0x1D, 0x8C, 0x02, 0x1E, 0x65, 0xB8, 0x91, 0xC2, 0xA2, 0x11,
    0x16, 0x7A, 0xBB, 0x8C, 0x5E, 0x07, 0x9E, 0x09, 0xE2, 0xC8, 0xA8, 0x33, 0x9C,
];

const MAX_RECORD: usize = 16384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suite {
    Aes128Gcm,
    Aes256Gcm,
    ChaCha20Poly1305,
}

impl Suite {
    fn from_id(id: u16) -> Option<Suite> {
        match id {
            0x1301 => Some(Suite::Aes128Gcm),
            0x1302 => Some(Suite::Aes256Gcm),
            0x1303 => Some(Suite::ChaCha20Poly1305),
            _ => None,
        }
    }
    fn hash(self) -> HashAlg {
        if self == Suite::Aes256Gcm { HashAlg::Sha384 } else { HashAlg::Sha256 }
    }
    fn key_len(self) -> usize {
        if self == Suite::Aes128Gcm { 16 } else { 32 }
    }
    pub fn name(self) -> &'static str {
        match self {
            Suite::Aes128Gcm => "TLS_AES_128_GCM_SHA256",
            Suite::Aes256Gcm => "TLS_AES_256_GCM_SHA384",
            Suite::ChaCha20Poly1305 => "TLS_CHACHA20_POLY1305_SHA256",
        }
    }
}

enum Aead {
    Aes(AesGcm),
    ChaCha([u8; 32]),
}

struct Keys {
    aead: Aead,
    iv: [u8; 12],
    seq: u64,
}

fn expand_label(alg: HashAlg, secret: &[u8], label: &str, context: &[u8], len: usize) -> Vec<u8> {
    let mut info = Vec::with_capacity(10 + label.len() + context.len());
    info.extend_from_slice(&(len as u16).to_be_bytes());
    info.push((6 + label.len()) as u8);
    info.extend_from_slice(b"tls13 ");
    info.extend_from_slice(label.as_bytes());
    info.push(context.len() as u8);
    info.extend_from_slice(context);
    hkdf_expand(alg, secret, &info, len)
}

impl Keys {
    fn new(suite: Suite, secret: &[u8]) -> Keys {
        let alg = suite.hash();
        let key = expand_label(alg, secret, "key", &[], suite.key_len());
        let iv: [u8; 12] = expand_label(alg, secret, "iv", &[], 12).try_into().unwrap();
        let aead = match suite {
            Suite::ChaCha20Poly1305 => Aead::ChaCha(key.try_into().unwrap()),
            _ => Aead::Aes(AesGcm::new(&key).unwrap()),
        };
        Keys { aead, iv, seq: 0 }
    }

    fn nonce(&self) -> [u8; 12] {
        let mut n = self.iv;
        for (i, b) in self.seq.to_be_bytes().iter().enumerate() {
            n[4 + i] ^= b;
        }
        n
    }

    fn seal(&mut self, content_type: u8, data: &[u8]) -> Vec<u8> {
        let mut inner = Vec::with_capacity(data.len() + 17);
        inner.extend_from_slice(data);
        inner.push(content_type);
        let len = (inner.len() + 16) as u16;
        let header = [CT_APPLICATION_DATA, 3, 3, (len >> 8) as u8, len as u8];
        let nonce = self.nonce();
        match &self.aead {
            Aead::Aes(g) => g.seal(&nonce, &header, &mut inner),
            Aead::ChaCha(k) => chacha::seal(k, &nonce, &header, &mut inner),
        }
        self.seq += 1;
        let mut rec = Vec::with_capacity(5 + inner.len());
        rec.extend_from_slice(&header);
        rec.extend_from_slice(&inner);
        rec
    }

    /// Decrypts a record; returns (content type, content).
    fn open(&mut self, header: &[u8], payload: &[u8]) -> Result<(u8, Vec<u8>), Error> {
        let nonce = self.nonce();
        let mut data = payload.to_vec();
        let ok = match &self.aead {
            Aead::Aes(g) => g.open(&nonce, header, &mut data),
            Aead::ChaCha(k) => chacha::open(k, &nonce, header, &mut data),
        };
        if !ok {
            return Err(Error::Decrypt);
        }
        self.seq += 1;
        while data.last() == Some(&0) {
            data.pop();
        }
        let ty = data.pop().ok_or(Error::Protocol("empty inner plaintext"))?;
        Ok((ty, data))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    ServerHello,
    EncryptedExtensions,
    Certificate,
    CertificateVerify,
    Finished,
    Connected,
    Closed,
}

pub struct Client {
    host: String,
    roots: Arc<RootStore>,
    now: i64,
    state: State,
    private: [u8; 32],
    session_id: [u8; 32],
    suite: Option<Suite>,
    transcript: Vec<u8>,
    handshake_secret: Vec<u8>,
    client_hs: Vec<u8>,
    server_hs: Vec<u8>,
    client_app: Vec<u8>,
    server_app: Vec<u8>,
    read: Option<Keys>,
    write: Option<Keys>,
    inbuf: Vec<u8>,
    hsbuf: Vec<u8>,
    out: Vec<u8>,
    app_in: Vec<u8>,
    certs: Vec<Vec<u8>>,
    leaf_key: Option<PublicKey>,
    pub alpn: Option<String>,
}

fn u16_at(b: &[u8], o: usize) -> Result<u16, Error> {
    Ok(u16::from_be_bytes([*b.get(o).ok_or(DECODE)?, *b.get(o + 1).ok_or(DECODE)?]))
}
fn u24_at(b: &[u8], o: usize) -> Result<usize, Error> {
    let s = b.get(o..o + 3).ok_or(DECODE)?;
    Ok((s[0] as usize) << 16 | (s[1] as usize) << 8 | s[2] as usize)
}
const DECODE: Error = Error::Protocol("malformed handshake message");

fn push_u16(v: &mut Vec<u8>, x: usize) {
    v.extend_from_slice(&(x as u16).to_be_bytes());
}

fn handshake(ty: u8, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(4 + body.len());
    m.push(ty);
    m.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    m.extend_from_slice(body);
    m
}

impl Client {
    /// Starts a handshake with `host`; the ClientHello is ready in
    /// [`Client::take_output`] immediately.
    pub fn new(host: &str, roots: Arc<RootStore>, now_unix: i64, rng: &mut Drbg, alpn: Option<&str>) -> Client {
        let private: [u8; 32] = rng.bytes();
        let random: [u8; 32] = rng.bytes();
        let session_id: [u8; 32] = rng.bytes();
        let mut c = Client {
            host: String::from(host),
            roots,
            now: now_unix,
            state: State::ServerHello,
            private,
            session_id,
            suite: None,
            transcript: Vec::new(),
            handshake_secret: Vec::new(),
            client_hs: Vec::new(),
            server_hs: Vec::new(),
            client_app: Vec::new(),
            server_app: Vec::new(),
            read: None,
            write: None,
            inbuf: Vec::new(),
            hsbuf: Vec::new(),
            out: Vec::new(),
            app_in: Vec::new(),
            certs: Vec::new(),
            leaf_key: None,
            alpn: None,
        };
        let hello = c.client_hello(&random, alpn);
        c.transcript.extend_from_slice(&hello);
        c.out.extend_from_slice(&[CT_HANDSHAKE, 3, 1]);
        push_u16(&mut c.out, hello.len());
        c.out.extend_from_slice(&hello);
        c
    }

    fn client_hello(&self, random: &[u8; 32], alpn: Option<&str>) -> Vec<u8> {
        let mut b = Vec::with_capacity(512);
        b.extend_from_slice(&[3, 3]);
        b.extend_from_slice(random);
        b.push(32);
        b.extend_from_slice(&self.session_id);
        // AES-GCM first when the CPU accelerates it, else ChaCha20 first.
        let suites: [u16; 3] = if crypto::aes::has_aesni() { [0x1301, 0x1302, 0x1303] } else { [0x1303, 0x1301, 0x1302] };
        push_u16(&mut b, 6);
        for s in suites {
            b.extend_from_slice(&s.to_be_bytes());
        }
        b.extend_from_slice(&[1, 0]); // compression: null
        let mut ext = Vec::with_capacity(256);
        // server_name
        let host = self.host.as_bytes();
        ext.extend_from_slice(&[0, 0]);
        push_u16(&mut ext, host.len() + 5);
        push_u16(&mut ext, host.len() + 3);
        ext.push(0);
        push_u16(&mut ext, host.len());
        ext.extend_from_slice(host);
        // supported_groups: x25519
        ext.extend_from_slice(&[0, 10, 0, 4, 0, 2, 0, 0x1d]);
        // signature_algorithms: RSA-PSS (CertificateVerify), PKCS#1 (certificates)
        let algs: [u16; 6] = [0x0804, 0x0805, 0x0806, 0x0401, 0x0501, 0x0601];
        ext.extend_from_slice(&[0, 13]);
        push_u16(&mut ext, 2 + 2 * algs.len());
        push_u16(&mut ext, 2 * algs.len());
        for a in algs {
            ext.extend_from_slice(&a.to_be_bytes());
        }
        // supported_versions: TLS 1.3
        ext.extend_from_slice(&[0, 43, 0, 3, 2, 3, 4]);
        // key_share: x25519
        let public = x25519::public_key(&self.private);
        ext.extend_from_slice(&[0, 51, 0, 38, 0, 36, 0, 0x1d, 0, 32]);
        ext.extend_from_slice(&public);
        if let Some(p) = alpn {
            ext.extend_from_slice(&[0, 16]);
            push_u16(&mut ext, p.len() + 3);
            push_u16(&mut ext, p.len() + 1);
            ext.push(p.len() as u8);
            ext.extend_from_slice(p.as_bytes());
        }
        push_u16(&mut b, ext.len());
        b.extend_from_slice(&ext);
        handshake(HS_CLIENT_HELLO, &b)
    }

    pub fn is_connected(&self) -> bool {
        self.state == State::Connected
    }

    pub fn is_closed(&self) -> bool {
        self.state == State::Closed
    }

    pub fn suite(&self) -> Option<Suite> {
        self.suite
    }

    /// Bytes to send to the server.
    pub fn take_output(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.out)
    }

    /// Decrypted application data received so far.
    pub fn take_plaintext(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.app_in)
    }

    /// Encrypts application data (only once connected).
    pub fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        if self.state != State::Connected {
            return Err(Error::Protocol("not connected"));
        }
        let keys = self.write.as_mut().ok_or(Error::Protocol("no keys"))?;
        for chunk in data.chunks(MAX_RECORD) {
            let rec = keys.seal(CT_APPLICATION_DATA, chunk);
            self.out.extend_from_slice(&rec);
        }
        Ok(())
    }

    /// Sends close_notify.
    pub fn close(&mut self) {
        if let Some(keys) = self.write.as_mut() {
            let rec = keys.seal(CT_ALERT, &[1, 0]);
            self.out.extend_from_slice(&rec);
        }
        self.state = State::Closed;
    }

    /// Processes bytes received from the server.
    pub fn feed(&mut self, data: &[u8]) -> Result<(), Error> {
        self.inbuf.extend_from_slice(data);
        loop {
            if self.inbuf.len() < 5 {
                return Ok(());
            }
            let len = u16_at(&self.inbuf, 3)? as usize;
            if len > MAX_RECORD + 256 {
                return Err(Error::Protocol("record too long"));
            }
            if self.inbuf.len() < 5 + len {
                return Ok(());
            }
            let record: Vec<u8> = self.inbuf.drain(..5 + len).collect();
            let (header, payload) = record.split_at(5);
            match header[0] {
                CT_CHANGE_CIPHER_SPEC if self.state != State::Connected => {}
                CT_ALERT if self.read.is_none() => {
                    return Err(Error::Alert(*payload.get(1).unwrap_or(&0)));
                }
                CT_HANDSHAKE if self.read.is_none() => {
                    self.hsbuf.extend_from_slice(payload);
                    self.process_handshake()?;
                }
                CT_APPLICATION_DATA => {
                    let keys = self.read.as_mut().ok_or(Error::Protocol("encrypted record before keys"))?;
                    let (ty, content) = keys.open(header, payload)?;
                    match ty {
                        CT_HANDSHAKE => {
                            self.hsbuf.extend_from_slice(&content);
                            self.process_handshake()?;
                        }
                        CT_APPLICATION_DATA if self.state == State::Connected => {
                            self.app_in.extend_from_slice(&content)
                        }
                        CT_ALERT => {
                            let desc = *content.get(1).unwrap_or(&0);
                            self.state = State::Closed;
                            return if desc == 0 { Ok(()) } else { Err(Error::Alert(desc)) };
                        }
                        _ => return Err(Error::Protocol("unexpected record type")),
                    }
                }
                _ => return Err(Error::Protocol("unexpected record")),
            }
        }
    }

    fn transcript_hash(&self) -> Vec<u8> {
        self.suite.map(Suite::hash).unwrap_or(HashAlg::Sha256).digest(&self.transcript)
    }

    fn process_handshake(&mut self) -> Result<(), Error> {
        while self.hsbuf.len() >= 4 {
            let len = u24_at(&self.hsbuf, 1)?;
            if self.hsbuf.len() < 4 + len {
                return Ok(());
            }
            let msg: Vec<u8> = self.hsbuf.drain(..4 + len).collect();
            let (ty, body) = (msg[0], &msg[4..]);
            match (self.state, ty) {
                (State::ServerHello, HS_SERVER_HELLO) => self.on_server_hello(body, &msg)?,
                (State::EncryptedExtensions, HS_ENCRYPTED_EXTENSIONS) => {
                    self.on_encrypted_extensions(body)?;
                    self.transcript.extend_from_slice(&msg);
                    self.state = State::Certificate;
                }
                (State::Certificate, HS_CERTIFICATE_REQUEST) => {
                    return Err(Error::Protocol("client certificates are not supported"));
                }
                (State::Certificate, HS_CERTIFICATE) => {
                    self.on_certificate(body)?;
                    self.transcript.extend_from_slice(&msg);
                    self.state = State::CertificateVerify;
                }
                (State::CertificateVerify, HS_CERTIFICATE_VERIFY) => {
                    self.on_certificate_verify(body)?;
                    self.transcript.extend_from_slice(&msg);
                    self.state = State::Finished;
                }
                (State::Finished, HS_FINISHED) => self.on_finished(body, &msg)?,
                (State::Connected, HS_NEW_SESSION_TICKET) => {}
                (State::Connected, HS_KEY_UPDATE) => self.on_key_update(body)?,
                _ => return Err(Error::Protocol("unexpected handshake message")),
            }
        }
        Ok(())
    }

    fn on_server_hello(&mut self, b: &[u8], msg: &[u8]) -> Result<(), Error> {
        if b.len() < 38 || u16_at(b, 0)? != 0x0303 {
            return Err(DECODE);
        }
        if b[2..34] == HRR_RANDOM {
            return Err(Error::Protocol("HelloRetryRequest is not supported"));
        }
        let sid_len = b[34] as usize;
        if b.get(35..35 + sid_len) != Some(&self.session_id[..]) {
            return Err(Error::Protocol("session id echo mismatch"));
        }
        let mut p = 35 + sid_len;
        let suite = Suite::from_id(u16_at(b, p)?).ok_or(Error::Protocol("unsupported cipher suite"))?;
        p += 3; // suite + compression
        let ext_len = u16_at(b, p)? as usize;
        p += 2;
        let exts = b.get(p..p + ext_len).ok_or(DECODE)?;
        let (mut version_ok, mut server_key) = (false, None);
        let mut q = 0;
        while q + 4 <= exts.len() {
            let (ty, len) = (u16_at(exts, q)?, u16_at(exts, q + 2)? as usize);
            let data = exts.get(q + 4..q + 4 + len).ok_or(DECODE)?;
            match ty {
                43 => version_ok = data == [3, 4],
                51 if data.len() == 36 && data[..4] == [0, 0x1d, 0, 32] => {
                    server_key = Some(<[u8; 32]>::try_from(&data[4..36]).unwrap())
                }
                _ => {}
            }
            q += 4 + len;
        }
        if !version_ok {
            return Err(Error::Protocol("server did not negotiate TLS 1.3"));
        }
        let server_key = server_key.ok_or(Error::Protocol("no x25519 key share"))?;
        let shared = x25519::x25519(&self.private, &server_key);
        if shared == [0u8; 32] {
            return Err(Error::Protocol("degenerate key share"));
        }
        self.suite = Some(suite);
        self.transcript.extend_from_slice(msg);

        let alg = suite.hash();
        let zeros = alloc::vec![0u8; alg.len()];
        let early = hkdf_extract(alg, &[], &zeros);
        let derived = expand_label(alg, &early, "derived", &alg.digest(&[]), alg.len());
        self.handshake_secret = hkdf_extract(alg, &derived, &shared);
        let th = self.transcript_hash();
        self.client_hs = expand_label(alg, &self.handshake_secret, "c hs traffic", &th, alg.len());
        self.server_hs = expand_label(alg, &self.handshake_secret, "s hs traffic", &th, alg.len());
        self.read = Some(Keys::new(suite, &self.server_hs));
        self.private = [0; 32];
        self.state = State::EncryptedExtensions;
        Ok(())
    }

    fn on_encrypted_extensions(&mut self, b: &[u8]) -> Result<(), Error> {
        let len = u16_at(b, 0)? as usize;
        let exts = b.get(2..2 + len).ok_or(DECODE)?;
        let mut q = 0;
        while q + 4 <= exts.len() {
            let (ty, l) = (u16_at(exts, q)?, u16_at(exts, q + 2)? as usize);
            let data = exts.get(q + 4..q + 4 + l).ok_or(DECODE)?;
            if ty == 16 && data.len() >= 3 {
                let n = data[2] as usize;
                if let Some(p) = data.get(3..3 + n) {
                    self.alpn = Some(String::from_utf8_lossy(p).into_owned());
                }
            }
            q += 4 + l;
        }
        Ok(())
    }

    fn on_certificate(&mut self, b: &[u8]) -> Result<(), Error> {
        let ctx = *b.first().ok_or(DECODE)? as usize;
        let mut p = 1 + ctx;
        let list_len = u24_at(b, p)?;
        p += 3;
        let end = p + list_len;
        while p < end {
            let len = u24_at(b, p)?;
            p += 3;
            self.certs.push(b.get(p..p + len).ok_or(DECODE)?.to_vec());
            p += len;
            let ext = u16_at(b, p)? as usize;
            p += 2 + ext;
        }
        let key = x509::verify_server_chain(&self.certs, &self.roots, &self.host, self.now)
            .map_err(Error::Certificate)?;
        self.leaf_key = Some(key);
        Ok(())
    }

    fn on_certificate_verify(&mut self, b: &[u8]) -> Result<(), Error> {
        let scheme = u16_at(b, 0)?;
        let len = u16_at(b, 2)? as usize;
        let sig = b.get(4..4 + len).ok_or(DECODE)?;
        let mut content = alloc::vec![0x20u8; 64];
        content.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
        content.extend_from_slice(&self.transcript_hash());
        let ok = match (scheme, &self.leaf_key) {
            (0x0804, Some(PublicKey::Rsa(k))) => k.verify_pss(HashAlg::Sha256, &content, sig),
            (0x0805, Some(PublicKey::Rsa(k))) => k.verify_pss(HashAlg::Sha384, &content, sig),
            (0x0806, Some(PublicKey::Rsa(k))) => k.verify_pss(HashAlg::Sha512, &content, sig),
            _ => return Err(Error::Protocol("unsupported CertificateVerify scheme")),
        };
        if ok { Ok(()) } else { Err(Error::BadSignature) }
    }

    fn on_finished(&mut self, b: &[u8], msg: &[u8]) -> Result<(), Error> {
        let suite = self.suite.ok_or(DECODE)?;
        let alg = suite.hash();
        let finished_key = expand_label(alg, &self.server_hs, "finished", &[], alg.len());
        let expected = hmac(alg, &finished_key, &[&self.transcript_hash()]);
        if !crypto::ct_eq(&expected, b) {
            return Err(Error::Protocol("server Finished does not verify"));
        }
        self.transcript.extend_from_slice(msg);

        // Application traffic secrets bind the transcript through server Finished.
        let zeros = alloc::vec![0u8; alg.len()];
        let derived = expand_label(alg, &self.handshake_secret, "derived", &alg.digest(&[]), alg.len());
        let master = hkdf_extract(alg, &derived, &zeros);
        let th = self.transcript_hash();
        self.client_app = expand_label(alg, &master, "c ap traffic", &th, alg.len());
        self.server_app = expand_label(alg, &master, "s ap traffic", &th, alg.len());

        // Client Finished, protected with the client handshake keys.
        let client_finished_key = expand_label(alg, &self.client_hs, "finished", &[], alg.len());
        let verify = hmac(alg, &client_finished_key, &[&th]);
        let fin = handshake(HS_FINISHED, &verify);
        self.out.extend_from_slice(&[CT_CHANGE_CIPHER_SPEC, 3, 3, 0, 1, 1]);
        let mut hs_keys = Keys::new(suite, &self.client_hs);
        let rec = hs_keys.seal(CT_HANDSHAKE, &fin);
        self.out.extend_from_slice(&rec);
        self.transcript.extend_from_slice(&fin);

        self.write = Some(Keys::new(suite, &self.client_app));
        self.read = Some(Keys::new(suite, &self.server_app));
        self.handshake_secret.fill(0);
        self.state = State::Connected;
        Ok(())
    }

    fn on_key_update(&mut self, b: &[u8]) -> Result<(), Error> {
        let suite = self.suite.ok_or(DECODE)?;
        let alg = suite.hash();
        self.server_app = expand_label(alg, &self.server_app, "traffic upd", &[], alg.len());
        self.read = Some(Keys::new(suite, &self.server_app));
        if b.first() == Some(&1) {
            let keys = self.write.as_mut().ok_or(DECODE)?;
            let rec = keys.seal(CT_HANDSHAKE, &handshake(HS_KEY_UPDATE, &[0]));
            self.out.extend_from_slice(&rec);
            self.client_app = expand_label(alg, &self.client_app, "traffic upd", &[], alg.len());
            self.write = Some(Keys::new(suite, &self.client_app));
        }
        Ok(())
    }
}
