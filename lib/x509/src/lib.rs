//! X.509 certificates (RFC 5280) over a minimal DER reader (X.690), PEM
//! decoding (RFC 7468), and server-certificate chain validation for TLS:
//! signatures, validity periods, CA constraints and host names.
#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use crypto::HashAlg;
use crypto::rsa::RsaPublicKey;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Malformed(&'static str),
    UnsupportedKey,
    UnsupportedSignature,
    BadSignature,
    Expired,
    NotYetValid,
    UnknownIssuer,
    NotACa,
    NameMismatch(String),
    ChainTooLong,
}

// ----------------------------------------------------------------------- DER

#[derive(Clone, Copy, Debug)]
pub struct Tlv<'a> {
    pub tag: u8,
    pub value: &'a [u8],
    /// The whole encoding, tag and length included.
    pub raw: &'a [u8],
}

pub fn read_tlv(data: &[u8]) -> Result<(Tlv<'_>, &[u8]), Error> {
    let bad = Error::Malformed("truncated DER");
    let tag = *data.first().ok_or(bad.clone())?;
    if tag & 0x1F == 0x1F {
        return Err(Error::Malformed("high tag number"));
    }
    let first = *data.get(1).ok_or(bad.clone())? as usize;
    let (len, hdr) = if first < 0x80 {
        (first, 2)
    } else {
        let n = first & 0x7F;
        if n == 0 || n > 4 {
            return Err(Error::Malformed("bad DER length"));
        }
        let mut len = 0usize;
        for i in 0..n {
            len = len << 8 | *data.get(2 + i).ok_or(bad.clone())? as usize;
        }
        (len, 2 + n)
    };
    let end = hdr.checked_add(len).ok_or(bad.clone())?;
    let value = data.get(hdr..end).ok_or(bad)?;
    Ok((Tlv { tag, value, raw: &data[..end] }, &data[end..]))
}

/// Iterates over the elements of a constructed value.
pub struct Seq<'a>(&'a [u8]);

impl<'a> Iterator for Seq<'a> {
    type Item = Result<Tlv<'a>, Error>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        match read_tlv(self.0) {
            Ok((t, rest)) => {
                self.0 = rest;
                Some(Ok(t))
            }
            Err(e) => {
                self.0 = &[];
                Some(Err(e))
            }
        }
    }
}

fn expect<'a>(t: Option<Result<Tlv<'a>, Error>>, tag: u8, what: &'static str) -> Result<Tlv<'a>, Error> {
    match t {
        Some(Ok(t)) if t.tag == tag => Ok(t),
        _ => Err(Error::Malformed(what)),
    }
}

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const OID: u8 = 0x06;
const BOOLEAN: u8 = 0x01;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;

const OID_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const OID_SHA256_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
const OID_SHA384_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
const OID_SHA512_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d];
const OID_EC: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const OID_ECDSA_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];

// ---------------------------------------------------------------- certificates

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigAlg {
    RsaPkcs1(HashAlg),
    Ecdsa(HashAlg),
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublicKey {
    Rsa(RsaPublicKey),
    /// Uncompressed EC point (curve not yet supported for verification).
    Ec(Vec<u8>),
    Unsupported,
}

#[derive(Clone, Debug)]
pub struct Certificate<'a> {
    pub raw: &'a [u8],
    pub tbs: &'a [u8],
    pub sig_alg: SigAlg,
    pub signature: &'a [u8],
    pub issuer: &'a [u8],
    pub subject: &'a [u8],
    pub not_before: i64,
    pub not_after: i64,
    pub key: PublicKey,
    pub is_ca: bool,
    pub dns_names: Vec<&'a str>,
    pub common_name: Option<&'a str>,
}

fn sig_alg(alg: &Tlv) -> SigAlg {
    let Some(Ok(oid)) = Seq(alg.value).next() else { return SigAlg::Unknown };
    match oid.value {
        OID_SHA256_RSA => SigAlg::RsaPkcs1(HashAlg::Sha256),
        OID_SHA384_RSA => SigAlg::RsaPkcs1(HashAlg::Sha384),
        OID_SHA512_RSA => SigAlg::RsaPkcs1(HashAlg::Sha512),
        OID_ECDSA_SHA256 => SigAlg::Ecdsa(HashAlg::Sha256),
        OID_ECDSA_SHA384 => SigAlg::Ecdsa(HashAlg::Sha384),
        _ => SigAlg::Unknown,
    }
}

fn bit_string<'a>(t: &Tlv<'a>) -> Result<&'a [u8], Error> {
    match t.value.split_first() {
        Some((0, bits)) => Ok(bits),
        _ => Err(Error::Malformed("bit string with unused bits")),
    }
}

fn parse_key(spki: &Tlv) -> Result<PublicKey, Error> {
    let mut it = Seq(spki.value);
    let alg = expect(it.next(), SEQUENCE, "SPKI algorithm")?;
    let bits = bit_string(&expect(it.next(), BIT_STRING, "SPKI key")?)?;
    let oid = expect(Seq(alg.value).next(), OID, "SPKI OID")?;
    match oid.value {
        OID_RSA => {
            let (seq, _) = read_tlv(bits)?;
            let mut k = Seq(seq.value);
            let n = expect(k.next(), INTEGER, "RSA modulus")?;
            let e = expect(k.next(), INTEGER, "RSA exponent")?;
            Ok(RsaPublicKey::new(n.value, e.value).map(PublicKey::Rsa).unwrap_or(PublicKey::Unsupported))
        }
        OID_EC => Ok(PublicKey::Ec(bits.to_vec())),
        _ => Ok(PublicKey::Unsupported),
    }
}

fn digits(s: &[u8]) -> Result<i64, Error> {
    let mut v = 0i64;
    for &c in s {
        if !c.is_ascii_digit() {
            return Err(Error::Malformed("time digits"));
        }
        v = v * 10 + (c - b'0') as i64;
    }
    Ok(v)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_time(t: &Tlv) -> Result<i64, Error> {
    let s = t.value;
    let (year, rest) = match t.tag {
        UTC_TIME if s.len() == 13 => {
            let yy = digits(&s[0..2])?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, &s[2..])
        }
        GENERALIZED_TIME if s.len() == 15 => (digits(&s[0..4])?, &s[4..]),
        _ => return Err(Error::Malformed("time format")),
    };
    if rest[10] != b'Z' {
        return Err(Error::Malformed("time zone"));
    }
    let (mo, d, h, mi, se) =
        (digits(&rest[0..2])?, digits(&rest[2..4])?, digits(&rest[4..6])?, digits(&rest[6..8])?, digits(&rest[8..10])?);
    Ok(days_from_civil(year, mo, d) * 86_400 + h * 3600 + mi * 60 + se)
}

fn common_name(name: &[u8]) -> Option<&str> {
    for rdn in Seq(name) {
        let rdn = rdn.ok()?;
        if rdn.tag != SET {
            continue;
        }
        for atv in Seq(rdn.value) {
            let atv = atv.ok()?;
            let mut it = Seq(atv.value);
            let oid = it.next()?.ok()?;
            let val = it.next()?.ok()?;
            if oid.value == OID_COMMON_NAME {
                return core::str::from_utf8(val.value).ok();
            }
        }
    }
    None
}

pub fn parse(der: &[u8]) -> Result<Certificate<'_>, Error> {
    let (cert, _) = read_tlv(der)?;
    if cert.tag != SEQUENCE {
        return Err(Error::Malformed("certificate"));
    }
    let mut top = Seq(cert.value);
    let tbs = expect(top.next(), SEQUENCE, "tbsCertificate")?;
    let alg = expect(top.next(), SEQUENCE, "signatureAlgorithm")?;
    let signature = bit_string(&expect(top.next(), BIT_STRING, "signatureValue")?)?;

    let mut it = Seq(tbs.value).peekable();
    if let Some(Ok(t)) = it.peek() {
        if t.tag == 0xA0 {
            it.next(); // version
        }
    }
    expect(it.next(), INTEGER, "serial")?;
    expect(it.next(), SEQUENCE, "signature")?;
    let issuer = expect(it.next(), SEQUENCE, "issuer")?;
    let validity = expect(it.next(), SEQUENCE, "validity")?;
    let subject = expect(it.next(), SEQUENCE, "subject")?;
    let spki = expect(it.next(), SEQUENCE, "subjectPublicKeyInfo")?;

    let mut v = Seq(validity.value);
    let not_before = parse_time(&v.next().ok_or(Error::Malformed("notBefore"))??)?;
    let not_after = parse_time(&v.next().ok_or(Error::Malformed("notAfter"))??)?;

    let mut is_ca = false;
    let mut dns_names = Vec::new();
    for t in it {
        let t = t?;
        if t.tag != 0xA3 {
            continue;
        }
        let exts = expect(Seq(t.value).next(), SEQUENCE, "extensions")?;
        for ext in Seq(exts.value) {
            let ext = ext?;
            let mut e = Seq(ext.value).peekable();
            let oid = expect(e.next(), OID, "extension id")?;
            if let Some(Ok(b)) = e.peek() {
                if b.tag == BOOLEAN {
                    e.next();
                }
            }
            let value = expect(e.next(), OCTET_STRING, "extension value")?;
            match oid.value {
                OID_BASIC_CONSTRAINTS => {
                    let (bc, _) = read_tlv(value.value)?;
                    if let Some(Ok(first)) = Seq(bc.value).next() {
                        is_ca = first.tag == BOOLEAN && first.value.first().is_some_and(|&b| b != 0);
                    }
                }
                OID_SUBJECT_ALT_NAME => {
                    let (names, _) = read_tlv(value.value)?;
                    for n in Seq(names.value) {
                        let n = n?;
                        if n.tag == 0x82 {
                            if let Ok(s) = core::str::from_utf8(n.value) {
                                dns_names.push(s);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(Certificate {
        raw: cert.raw,
        tbs: tbs.raw,
        sig_alg: sig_alg(&alg),
        signature,
        issuer: issuer.raw,
        subject: subject.raw,
        not_before,
        not_after,
        key: parse_key(&spki)?,
        is_ca,
        dns_names,
        common_name: common_name(subject.value),
    })
}

/// Checks that `cert` was signed by `key`.
pub fn verify_signed_by(cert: &Certificate, key: &PublicKey) -> Result<(), Error> {
    match (cert.sig_alg, key) {
        (SigAlg::RsaPkcs1(h), PublicKey::Rsa(k)) => {
            if k.verify_pkcs1v15(h, cert.tbs, cert.signature) { Ok(()) } else { Err(Error::BadSignature) }
        }
        (SigAlg::Unknown, _) | (SigAlg::Ecdsa(_), _) => Err(Error::UnsupportedSignature),
        _ => Err(Error::UnsupportedKey),
    }
}

// -------------------------------------------------------------------- PEM

fn b64_value(c: u8) -> Option<u32> {
    Some(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    } as u32)
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c == b'=' {
            break;
        }
        acc = acc << 6 | b64_value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Every CERTIFICATE block in a PEM bundle, as DER.
pub fn pem_certificates(text: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("-----BEGIN CERTIFICATE-----") {
        let body_start = start + "-----BEGIN CERTIFICATE-----".len();
        let Some(end) = rest[body_start..].find("-----END CERTIFICATE-----") else { break };
        if let Some(der) = base64_decode(&rest[body_start..body_start + end]) {
            out.push(der);
        }
        rest = &rest[body_start + end..];
    }
    out
}

// ---------------------------------------------------------------- validation

#[derive(Default)]
pub struct RootStore {
    roots: Vec<Vec<u8>>,
}

impl RootStore {
    pub fn from_pem(text: &str) -> RootStore {
        let mut s = RootStore::default();
        for der in pem_certificates(text) {
            if parse(&der).is_ok() {
                s.roots.push(der);
            }
        }
        s
    }

    pub fn len(&self) -> usize {
        self.roots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    fn issuers_of<'s>(&'s self, cert: &'s Certificate) -> impl Iterator<Item = Certificate<'s>> + 's {
        self.roots.iter().filter_map(|der| parse(der).ok()).filter(move |r| r.subject == cert.issuer)
    }
}

fn check_time(c: &Certificate, now: i64) -> Result<(), Error> {
    if now < c.not_before {
        Err(Error::NotYetValid)
    } else if now > c.not_after {
        Err(Error::Expired)
    } else {
        Ok(())
    }
}

/// RFC 6125 host matching, with a single left-most wildcard label.
pub fn host_matches(pattern: &str, host: &str) -> bool {
    let (p, h) = (pattern.trim_end_matches('.'), host.trim_end_matches('.'));
    if let Some(suffix) = p.strip_prefix("*.") {
        match h.split_once('.') {
            Some((label, rest)) => !label.is_empty() && rest.eq_ignore_ascii_case(suffix) && suffix.contains('.'),
            None => false,
        }
    } else {
        p.eq_ignore_ascii_case(h)
    }
}

/// Validates a server chain (leaf first) for `host` at Unix time `now`.
/// Returns the leaf certificate's public key on success.
pub fn verify_server_chain(chain: &[Vec<u8>], roots: &RootStore, host: &str, now: i64) -> Result<PublicKey, Error> {
    let leaf_der = chain.first().ok_or(Error::Malformed("empty chain"))?;
    let leaf = parse(leaf_der)?;
    check_time(&leaf, now)?;
    let names_ok = if leaf.dns_names.is_empty() {
        leaf.common_name.is_some_and(|cn| host_matches(cn, host))
    } else {
        leaf.dns_names.iter().any(|n| host_matches(n, host))
    };
    if !names_ok {
        return Err(Error::NameMismatch(String::from(host)));
    }

    let parsed: Vec<Certificate> = chain[1..].iter().filter_map(|d| parse(d).ok()).collect();
    let mut current = leaf.clone();
    for _depth in 0..8 {
        // Anchored by a trusted root?
        for root in roots.issuers_of(&current) {
            if verify_signed_by(&current, &root.key).is_ok() {
                check_time(&root, now)?;
                return Ok(leaf.key);
            }
        }
        // A trusted root identical to the current certificate (self-signed
        // root sent by the server) also anchors the chain.
        if roots.roots.iter().any(|r| r.as_slice() == current.raw) {
            return Ok(leaf.key);
        }
        let next = parsed
            .iter()
            .find(|c| c.subject == current.issuer && verify_signed_by(&current, &c.key).is_ok())
            .ok_or(Error::UnknownIssuer)?;
        if !next.is_ca {
            return Err(Error::NotACa);
        }
        check_time(next, now)?;
        if next.subject == next.issuer && next.raw == current.raw {
            return Err(Error::UnknownIssuer);
        }
        current = next.clone();
    }
    Err(Error::ChainTooLong)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    fn fixture(name: &str) -> std::string::String {
        std::fs::read_to_string(std::format!("{}/../crypto/testdata/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn der(name: &str) -> Vec<u8> {
        pem_certificates(&fixture(name)).remove(0)
    }

    #[test]
    fn parses_real_certificates() {
        let leaf = der("leaf.pem");
        let c = parse(&leaf).unwrap();
        assert_eq!(c.sig_alg, SigAlg::RsaPkcs1(HashAlg::Sha256));
        assert!(matches!(c.key, PublicKey::Rsa(_)));
        assert!(c.dns_names.iter().any(|n| *n == "api.anthropic.com"), "{:?}", c.dns_names);
        assert_eq!(c.common_name, Some("*.anthropic.com"));
        assert!(!c.is_ca);
        let inter = der("intermediate.pem");
        assert!(parse(&inter).unwrap().is_ca);
    }

    #[test]
    fn validates_the_gateway_chain() {
        let chain = std::vec![der("leaf.pem"), der("intermediate.pem"), der("root.pem")];
        let roots = RootStore::from_pem(&fixture("root.pem"));
        assert_eq!(roots.len(), 1);
        let leaf = parse(&chain[0]).unwrap();
        let now = leaf.not_before + 3600;
        assert!(verify_server_chain(&chain, &roots, "api.anthropic.com", now).is_ok());
        // Wrong host, wrong time, missing root, tampered signature.
        assert!(matches!(verify_server_chain(&chain, &roots, "example.com", now), Err(Error::NameMismatch(_))));
        assert_eq!(verify_server_chain(&chain, &roots, "api.anthropic.com", leaf.not_after + 1), Err(Error::Expired));
        assert_eq!(
            verify_server_chain(&chain, &RootStore::default(), "api.anthropic.com", now),
            Err(Error::UnknownIssuer)
        );
        let mut bad = chain.clone();
        let n = bad[0].len();
        bad[0][n - 5] ^= 0x40;
        assert!(verify_server_chain(&bad, &roots, "api.anthropic.com", now).is_err());
    }

    #[test]
    fn wildcard_rules() {
        assert!(host_matches("*.anthropic.com", "api.anthropic.com"));
        assert!(host_matches("API.anthropic.com", "api.Anthropic.com"));
        assert!(!host_matches("*.anthropic.com", "anthropic.com"));
        assert!(!host_matches("*.anthropic.com", "a.b.anthropic.com"));
        assert!(!host_matches("*.com", "anthropic.com"));
    }
}
