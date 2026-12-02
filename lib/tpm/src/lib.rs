//! A TPM 2.0 client: the commands Atrium needs to seal a secret to the
//! boot state, marshalled from the TPM 2.0 Library specification, Part 3
//! ("Commands") and Part 2 ("Structures"). The transport (the CRB
//! registers on Atrium, a TCP socket to swtpm on the host) is a trait, so
//! the same code is tested against a software TPM on the host.
#![no_std]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The transport failed.
    Io,
    /// The TPM answered with this response code.
    Rc(u32),
    /// The response didn't parse.
    Malformed,
}

impl Error {
    /// TPM_RC_AUTH_FAIL: the authorization value (the passphrase) was wrong.
    pub fn is_auth_fail(&self) -> bool {
        matches!(self, Error::Rc(rc) if rc & 0x80 != 0 && rc & 0x3F == 0x0E)
    }
    /// TPM_RC_POLICY_FAIL: the policy (the boot state) doesn't match.
    pub fn is_policy_fail(&self) -> bool {
        matches!(self, Error::Rc(rc) if rc & 0x80 != 0 && rc & 0x3F == 0x1D)
    }
    /// TPM_RC_LOCKOUT: too many wrong authorizations; the TPM is waiting.
    pub fn is_lockout(&self) -> bool {
        matches!(self, Error::Rc(0x921))
    }
}

pub type Result<T> = core::result::Result<T, Error>;

/// Sends one command, returns the response.
pub trait Transport {
    fn exchange(&mut self, command: &[u8]) -> Result<Vec<u8>>;
}

pub type Handle = u32;

const ST_NO_SESSIONS: u16 = 0x8001;
const ST_SESSIONS: u16 = 0x8002;
const RH_OWNER: u32 = 0x4000_0001;
const RH_NULL: u32 = 0x4000_0007;
const RS_PW: u32 = 0x4000_0009;
const ALG_SHA256: u16 = 0x000B;
const ALG_NULL: u16 = 0x0010;
const ALG_ECC: u16 = 0x0023;
const ALG_KEYEDHASH: u16 = 0x0008;
const ALG_AES: u16 = 0x0006;
const ALG_CFB: u16 = 0x0043;
const ECC_NIST_P256: u16 = 0x0003;

const CC_STARTUP: u32 = 0x144;
const CC_SHUTDOWN: u32 = 0x145;
const CC_CREATE_PRIMARY: u32 = 0x131;
const CC_CREATE: u32 = 0x153;
const CC_LOAD: u32 = 0x157;
const CC_UNSEAL: u32 = 0x15E;
const CC_FLUSH: u32 = 0x165;
const CC_START_AUTH_SESSION: u32 = 0x176;
const CC_GET_RANDOM: u32 = 0x17B;
const CC_PCR_READ: u32 = 0x17E;
const CC_POLICY_PCR: u32 = 0x17F;
const CC_PCR_EXTEND: u32 = 0x182;
const CC_POLICY_GET_DIGEST: u32 = 0x189;
const CC_POLICY_PASSWORD: u32 = 0x18C;

/// A command being built (big-endian, as all TPM structures are).
struct Cmd {
    b: Vec<u8>,
    sessions: bool,
}

impl Cmd {
    fn new(cc: u32, sessions: bool) -> Cmd {
        let mut b = Vec::new();
        b.extend_from_slice(&(if sessions { ST_SESSIONS } else { ST_NO_SESSIONS }).to_be_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&cc.to_be_bytes());
        Cmd { b, sessions }
    }
    fn u8(mut self, v: u8) -> Self {
        self.b.push(v);
        self
    }
    fn u16(mut self, v: u16) -> Self {
        self.b.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u32(mut self, v: u32) -> Self {
        self.b.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn raw(mut self, v: &[u8]) -> Self {
        self.b.extend_from_slice(v);
        self
    }
    /// A TPM2B: u16 size, then the bytes.
    fn tpm2b(self, v: &[u8]) -> Self {
        self.u16(v.len() as u16).raw(v)
    }
    /// One authorization: a session handle and its HMAC/password field.
    fn auth(self, session: u32, attributes: u8, hmac: &[u8]) -> Self {
        let mut a = Vec::new();
        a.extend_from_slice(&session.to_be_bytes());
        a.extend_from_slice(&0u16.to_be_bytes()); // nonce
        a.push(attributes);
        a.extend_from_slice(&(hmac.len() as u16).to_be_bytes());
        a.extend_from_slice(hmac);
        self.u32(a.len() as u32).raw(&a)
    }
    fn finish(mut self) -> Vec<u8> {
        let n = self.b.len() as u32;
        self.b[2..6].copy_from_slice(&n.to_be_bytes());
        let _ = self.sessions;
        self.b
    }
}

/// Reads a response.
struct Rsp<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Rsp<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let s = self.b.get(self.at..self.at + n).ok_or(Error::Malformed)?;
        self.at += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn tpm2b(&mut self) -> Result<&'a [u8]> {
        let n = self.u16()? as usize;
        self.take(n)
    }
}

/// A PCR selection for the SHA-256 bank (TPML_PCR_SELECTION).
fn pcr_selection(pcrs: &[u8]) -> Vec<u8> {
    let mut bits = [0u8; 3];
    for p in pcrs {
        bits[(*p / 8) as usize] |= 1 << (p % 8);
    }
    let mut v = Vec::new();
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&ALG_SHA256.to_be_bytes());
    v.push(3);
    v.extend_from_slice(&bits);
    v
}

/// The storage primary key's template: ECC P-256, restricted decryption,
/// AES-128-CFB for its children (the usual "SRK" shape).
fn storage_template() -> Vec<u8> {
    let attrs: u32 = 1 << 1 | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 10 | 1 << 16 | 1 << 17; // fixedTPM fixedParent sensitiveDataOrigin userWithAuth noDA restricted decrypt
    let mut t = Vec::new();
    t.extend_from_slice(&ALG_ECC.to_be_bytes());
    t.extend_from_slice(&ALG_SHA256.to_be_bytes());
    t.extend_from_slice(&attrs.to_be_bytes());
    t.extend_from_slice(&0u16.to_be_bytes()); // authPolicy
    t.extend_from_slice(&ALG_AES.to_be_bytes());
    t.extend_from_slice(&128u16.to_be_bytes());
    t.extend_from_slice(&ALG_CFB.to_be_bytes());
    t.extend_from_slice(&ALG_NULL.to_be_bytes()); // scheme
    t.extend_from_slice(&ECC_NIST_P256.to_be_bytes());
    t.extend_from_slice(&ALG_NULL.to_be_bytes()); // kdf
    t.extend_from_slice(&0u16.to_be_bytes()); // unique.x
    t.extend_from_slice(&0u16.to_be_bytes()); // unique.y
    t
}

/// A sealed data object: released only through `policy`, never by
/// password alone (userWithAuth clear), and bound to this TPM.
fn sealed_template(policy: &[u8; 32]) -> Vec<u8> {
    let attrs: u32 = 1 << 1 | 1 << 4 | 1 << 7; // fixedTPM fixedParent adminWithPolicy
    let mut t = Vec::new();
    t.extend_from_slice(&ALG_KEYEDHASH.to_be_bytes());
    t.extend_from_slice(&ALG_SHA256.to_be_bytes());
    t.extend_from_slice(&attrs.to_be_bytes());
    t.extend_from_slice(&32u16.to_be_bytes());
    t.extend_from_slice(policy);
    t.extend_from_slice(&ALG_NULL.to_be_bytes()); // keyedHash scheme
    t.extend_from_slice(&0u16.to_be_bytes()); // unique
    t
}

fn sensitive_create(auth: &[u8], data: &[u8]) -> Vec<u8> {
    let mut s = Vec::new();
    s.extend_from_slice(&(auth.len() as u16).to_be_bytes());
    s.extend_from_slice(auth);
    s.extend_from_slice(&(data.len() as u16).to_be_bytes());
    s.extend_from_slice(data);
    s
}

/// A sealed object as stored on disk: its public and private areas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sealed {
    pub public: Vec<u8>,
    pub private: Vec<u8>,
}

impl Sealed {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&(self.public.len() as u16).to_be_bytes());
        v.extend_from_slice(&self.public);
        v.extend_from_slice(&(self.private.len() as u16).to_be_bytes());
        v.extend_from_slice(&self.private);
        v
    }
    pub fn from_bytes(b: &[u8]) -> Option<Sealed> {
        let mut r = Rsp { b, at: 0 };
        let public = r.tpm2b().ok()?.to_vec();
        let private = r.tpm2b().ok()?.to_vec();
        Some(Sealed { public, private })
    }
}

pub struct Tpm<T: Transport> {
    pub transport: T,
}

impl<T: Transport> Tpm<T> {
    pub fn new(transport: T) -> Self {
        Tpm { transport }
    }

    /// Sends a command; returns the response after the header (handles and
    /// parameters, with the parameter size dropped for session responses).
    fn run(&mut self, cmd: Cmd, handles_out: usize) -> Result<(Vec<u32>, Vec<u8>)> {
        let sessions = cmd.sessions;
        let bytes = cmd.finish();
        // TPM_RC_RETRY, YIELDED and TESTING mean "send it again".
        let mut rsp = self.transport.exchange(&bytes)?;
        for _ in 0..20 {
            let rc = rsp.get(6..10).map(|b| u32::from_be_bytes(b.try_into().unwrap())).unwrap_or(0);
            if !matches!(rc, 0x922 | 0x908 | 0x90A) {
                break;
            }
            rsp = self.transport.exchange(&bytes)?;
        }
        let mut r = Rsp { b: &rsp, at: 0 };
        let _tag = r.u16()?;
        let size = r.u32()? as usize;
        let rc = r.u32()?;
        if rc != 0 {
            return Err(Error::Rc(rc));
        }
        if size > rsp.len() {
            return Err(Error::Malformed);
        }
        let mut handles = Vec::new();
        for _ in 0..handles_out {
            handles.push(r.u32()?);
        }
        let params = if sessions {
            let n = r.u32()? as usize;
            r.take(n)?.to_vec()
        } else {
            rsp[r.at..size].to_vec()
        };
        Ok((handles, params))
    }

    /// TPM2_Startup(CLEAR). Firmware usually did it already (TPM_RC_INITIALIZE).
    pub fn startup(&mut self) -> Result<()> {
        match self.run(Cmd::new(CC_STARTUP, false).u16(0), 0) {
            Ok(_) | Err(Error::Rc(0x100)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// TPM2_Shutdown(CLEAR): the next reset is orderly. Without it, every
    /// reset counts against the dictionary-attack limit (Part 1, §19.8),
    /// so a caller that is done with the TPM says so.
    pub fn shutdown(&mut self) -> Result<()> {
        self.run(Cmd::new(CC_SHUTDOWN, false).u16(0), 0).map(|_| ())
    }

    pub fn get_random(&mut self, n: u16) -> Result<Vec<u8>> {
        let (_, p) = self.run(Cmd::new(CC_GET_RANDOM, false).u16(n), 0)?;
        Ok(Rsp { b: &p, at: 0 }.tpm2b()?.to_vec())
    }

    /// The SHA-256 bank's values for `pcrs` (ascending order).
    pub fn pcr_read(&mut self, pcrs: &[u8]) -> Result<Vec<[u8; 32]>> {
        let (_, p) = self.run(Cmd::new(CC_PCR_READ, false).raw(&pcr_selection(pcrs)), 0)?;
        let mut r = Rsp { b: &p, at: 0 };
        let _counter = r.u32()?;
        let sels = r.u32()?;
        for _ in 0..sels {
            r.take(2)?;
            let n = r.take(1)?[0] as usize;
            r.take(n)?;
        }
        let count = r.u32()?;
        let mut out = Vec::new();
        for _ in 0..count {
            out.push(r.tpm2b()?.try_into().map_err(|_| Error::Malformed)?);
        }
        Ok(out)
    }

    pub fn pcr_extend(&mut self, pcr: u8, digest: &[u8; 32]) -> Result<()> {
        let c = Cmd::new(CC_PCR_EXTEND, true).u32(pcr as u32).auth(RS_PW, 0, &[]).u32(1).u16(ALG_SHA256).raw(digest);
        self.run(c, 0).map(|_| ())
    }

    /// The owner hierarchy's storage key (the same every time for one TPM).
    pub fn create_primary(&mut self) -> Result<Handle> {
        let tpl = storage_template();
        let c = Cmd::new(CC_CREATE_PRIMARY, true)
            .u32(RH_OWNER)
            .auth(RS_PW, 0, &[])
            .tpm2b(&sensitive_create(&[], &[]))
            .tpm2b(&tpl)
            .tpm2b(&[])
            .u32(0); // creationPCR: none
        Ok(self.run(c, 1)?.0[0])
    }

    /// Seals `secret` under `parent`, releasable only through `policy`, with
    /// `auth` as its authorization value (the TPM counts wrong ones).
    pub fn seal(&mut self, parent: Handle, secret: &[u8], auth: &[u8], policy: &[u8; 32]) -> Result<Sealed> {
        let c = Cmd::new(CC_CREATE, true)
            .u32(parent)
            .auth(RS_PW, 0, &[])
            .tpm2b(&sensitive_create(auth, secret))
            .tpm2b(&sealed_template(policy))
            .tpm2b(&[])
            .u32(0);
        let (_, p) = self.run(c, 0)?;
        let mut r = Rsp { b: &p, at: 0 };
        let private = r.tpm2b()?.to_vec();
        let public = r.tpm2b()?.to_vec();
        Ok(Sealed { public, private })
    }

    pub fn load(&mut self, parent: Handle, s: &Sealed) -> Result<Handle> {
        let c = Cmd::new(CC_LOAD, true).u32(parent).auth(RS_PW, 0, &[]).tpm2b(&s.private).tpm2b(&s.public);
        Ok(self.run(c, 1)?.0[0])
    }

    /// An unbound, unsalted policy session (a trial session only computes).
    pub fn start_session(&mut self, trial: bool) -> Result<Handle> {
        let c = Cmd::new(CC_START_AUTH_SESSION, false)
            .u32(RH_NULL)
            .u32(RH_NULL)
            .tpm2b(&[0x55; 16])
            .tpm2b(&[])
            .u8(if trial { 3 } else { 1 })
            .u16(ALG_NULL)
            .u16(ALG_SHA256);
        Ok(self.run(c, 1)?.0[0])
    }

    /// PolicyPCR with the TPM's current values for `pcrs`.
    pub fn policy_pcr(&mut self, session: Handle, pcrs: &[u8]) -> Result<()> {
        self.run(Cmd::new(CC_POLICY_PCR, false).u32(session).tpm2b(&[]).raw(&pcr_selection(pcrs)), 0).map(|_| ())
    }

    pub fn policy_password(&mut self, session: Handle) -> Result<()> {
        self.run(Cmd::new(CC_POLICY_PASSWORD, false).u32(session), 0).map(|_| ())
    }

    pub fn policy_digest(&mut self, session: Handle) -> Result<[u8; 32]> {
        let (_, p) = self.run(Cmd::new(CC_POLICY_GET_DIGEST, false).u32(session), 0)?;
        Rsp { b: &p, at: 0 }.tpm2b()?.try_into().map_err(|_| Error::Malformed)
    }

    /// Unseals with a policy session; `auth` goes in its password field
    /// (PolicyPassword). The session is used up.
    pub fn unseal(&mut self, item: Handle, session: Handle, auth: &[u8]) -> Result<Vec<u8>> {
        let (_, p) = self.run(Cmd::new(CC_UNSEAL, true).u32(item).auth(session, 0, auth), 0)?;
        Ok(Rsp { b: &p, at: 0 }.tpm2b()?.to_vec())
    }

    pub fn flush(&mut self, h: Handle) {
        let _ = self.run(Cmd::new(CC_FLUSH, false).u32(h), 0);
    }

    /// The policy "these PCRs as they are now, and the password".
    pub fn pcr_password_policy(&mut self, pcrs: &[u8]) -> Result<[u8; 32]> {
        let s = self.start_session(true)?;
        let r = (|| {
            self.policy_pcr(s, pcrs)?;
            self.policy_password(s)?;
            self.policy_digest(s)
        })();
        self.flush(s);
        r
    }

    /// Seals `secret` to the current values of `pcrs` plus `auth`.
    pub fn seal_to_pcrs(&mut self, secret: &[u8], auth: &[u8], pcrs: &[u8]) -> Result<Sealed> {
        let policy = self.pcr_password_policy(pcrs)?;
        let primary = self.create_primary()?;
        let r = self.seal(primary, secret, auth, &policy);
        self.flush(primary);
        r
    }

    /// Unseals: fails with a policy error if the PCRs changed, an auth
    /// error if `auth` is wrong, and a load error on another TPM.
    pub fn unseal_with_pcrs(&mut self, s: &Sealed, auth: &[u8], pcrs: &[u8]) -> Result<Vec<u8>> {
        let primary = self.create_primary()?;
        let item = match self.load(primary, s) {
            Ok(h) => h,
            Err(e) => {
                self.flush(primary);
                return Err(e);
            }
        };
        let r = (|| {
            let session = self.start_session(false)?;
            let r = self.policy_pcr(session, pcrs).and_then(|_| self.policy_password(session)).and_then(|_| self.unseal(item, session, auth));
            if r.is_err() {
                self.flush(session);
            }
            r
        })();
        self.flush(item);
        self.flush(primary);
        r
    }
}

/// The expected policy digest, computed the way the TPM does (Part 3,
/// PolicyPCR and PolicyPassword) — for tests, and to predict a policy.
pub fn expected_policy(pcr_values: &[[u8; 32]], pcrs: &[u8], sha256: impl Fn(&[u8]) -> [u8; 32]) -> [u8; 32] {
    let concat: Vec<u8> = pcr_values.iter().flat_map(|v| v.iter().copied()).collect();
    let pcr_digest = sha256(&concat);
    let mut m = vec![0u8; 32];
    m.extend_from_slice(&CC_POLICY_PCR.to_be_bytes());
    m.extend_from_slice(&pcr_selection(pcrs));
    m.extend_from_slice(&pcr_digest);
    let d1 = sha256(&m);
    let mut m = d1.to_vec();
    m.extend_from_slice(&0x0000_016Bu32.to_be_bytes()); // PolicyPassword extends as PolicyAuthValue
    sha256(&m)
}
