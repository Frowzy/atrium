//! Known-answer tests from the specifications (FIPS 180-4, RFC 4231, RFC 5869,
//! RFC 7748, RFC 8439, FIPS 197, the GCM spec) plus RSA signatures produced
//! by an independent implementation on the development host.

extern crate std;

use super::*;
use std::vec::Vec;

fn h(s: &str) -> Vec<u8> {
    unhex(s)
}

#[test]
fn sha256_vectors() {
    assert_eq!(hex(&sha2::Sha256::digest(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(hex(&sha2::Sha256::digest(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    assert_eq!(hex(&sha2::Sha256::digest(long)), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
    // Streaming in odd pieces must match one-shot.
    let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
    let mut s = sha2::Sha256::new();
    for c in data.chunks(7) {
        s.update(c);
    }
    assert_eq!(s.finish(), sha2::Sha256::digest(&data));
}

#[test]
fn sha384_sha512_vectors() {
    assert_eq!(
        hex(&HashAlg::Sha384.digest(b"abc")),
        "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
    );
    assert_eq!(
        hex(&HashAlg::Sha512.digest(b"abc")),
        "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
    );
}

#[test]
fn hmac_rfc4231_case1() {
    let key = [0x0bu8; 20];
    assert_eq!(
        hex(&hmac(HashAlg::Sha256, &key, &[b"Hi There"])),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
}

#[test]
fn hkdf_rfc5869_case1() {
    let ikm = [0x0bu8; 22];
    let salt = h("000102030405060708090a0b0c");
    let info = h("f0f1f2f3f4f5f6f7f8f9");
    let prk = hkdf_extract(HashAlg::Sha256, &salt, &ikm);
    assert_eq!(hex(&prk), "077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5");
    let okm = hkdf_expand(HashAlg::Sha256, &prk, &info, 42);
    assert_eq!(hex(&okm), "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865");
}

#[test]
fn x25519_rfc7748() {
    let k: [u8; 32] = h("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4").try_into().unwrap();
    let u: [u8; 32] = h("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c").try_into().unwrap();
    assert_eq!(hex(&x25519::x25519(&k, &u)), "c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552");

    let a: [u8; 32] = h("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a").try_into().unwrap();
    let b: [u8; 32] = h("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb").try_into().unwrap();
    let pa = x25519::public_key(&a);
    let pb = x25519::public_key(&b);
    assert_eq!(hex(&pa), "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
    assert_eq!(hex(&pb), "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
    let shared = x25519::x25519(&a, &pb);
    assert_eq!(shared, x25519::x25519(&b, &pa));
    assert_eq!(hex(&shared), "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
}

#[test]
fn x25519_iterated_1000() {
    // RFC 7748 §5.2: k = u = 9; repeat k, u = X25519(k, u), k.
    let mut k = x25519::BASE_POINT;
    let mut u = x25519::BASE_POINT;
    for i in 1..=1000 {
        let r = x25519::x25519(&k, &u);
        u = k;
        k = r;
        if i == 1 {
            assert_eq!(hex(&k), "422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079");
        }
    }
    assert_eq!(hex(&k), "684cf59ba83309552800ef566f2f4d3c1c3887c49360e3875f2eb94d99532c51");
}

#[test]
fn chacha20_block_rfc8439() {
    let key: [u8; 32] = core::array::from_fn(|i| i as u8);
    let nonce: [u8; 12] = h("000000090000004a00000000").try_into().unwrap();
    let block = chacha::chacha20_block(&key, 1, &nonce);
    assert_eq!(hex(&block[..16]), "10f1e7e4d13b5915500fdd1fa32071c4");
}

#[test]
fn poly1305_rfc8439() {
    let key: [u8; 32] = h("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b").try_into().unwrap();
    let mut p = chacha::Poly1305::new(&key);
    p.update(b"Cryptographic Forum Research Group");
    assert_eq!(hex(&p.finish()), "a8061dc1305136c6c22b8baf0c0127a9");
}

#[test]
fn chacha20poly1305_aead_rfc8439() {
    let key: [u8; 32] = core::array::from_fn(|i| 0x80 + i as u8);
    let nonce: [u8; 12] = h("070000004041424344454647").try_into().unwrap();
    let aad = h("50515253c0c1c2c3c4c5c6c7");
    let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
    let mut data = pt.to_vec();
    chacha::seal(&key, &nonce, &aad, &mut data);
    assert_eq!(hex(&data[..16]), "d31a8d34648e60db7b86afbc53ef7ec2");
    assert_eq!(hex(&data[data.len() - 16..]), "1ae10b594f09e26a7e902ecbd0600691");
    assert!(chacha::open(&key, &nonce, &aad, &mut data));
    assert_eq!(&data[..], &pt[..]);
    data.push(0);
    assert!(!chacha::open(&key, &nonce, &aad, &mut data));
}

#[test]
fn aes_fips197() {
    let pt: [u8; 16] = h("00112233445566778899aabbccddeeff").try_into().unwrap();
    let key128: Vec<u8> = (0..16).collect();
    let key256: Vec<u8> = (0..32).collect();
    for portable in [false, true] {
        let mk = |k: &[u8]| {
            let a = aes::Aes::new(k).unwrap();
            if portable { a.portable() } else { a }
        };
        let mut b = pt;
        mk(&key128).encrypt_block(&mut b);
        assert_eq!(hex(&b), "69c4e0d86a7b0430d8cdb78070b4c55a", "AES-128 portable={portable}");
        let mut b = pt;
        mk(&key256).encrypt_block(&mut b);
        assert_eq!(hex(&b), "8ea2b7ca516745bfeafc49904b496089", "AES-256 portable={portable}");
    }
}

#[test]
fn aes_gcm_spec_cases() {
    for portable in [false, true] {
        let mk = |k: &[u8]| {
            let g = aes::AesGcm::new(k).unwrap();
            if portable { g.portable() } else { g }
        };
        // Test case 1: empty plaintext.
        let g = mk(&[0u8; 16]);
        let mut d = Vec::new();
        g.seal(&[0u8; 12], &[], &mut d);
        assert_eq!(hex(&d), "58e2fccefa7e3061367f1d57a4e7455a");
        // Test case 2: one zero block.
        let mut d = std::vec![0u8; 16];
        g.seal(&[0u8; 12], &[], &mut d);
        assert_eq!(hex(&d), "0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf");
        assert!(g.open(&[0u8; 12], &[], &mut d));
        assert_eq!(d, std::vec![0u8; 16]);
        // Test case 4: key, IV, AAD and 60 bytes of plaintext.
        let g = mk(&h("feffe9928665731c6d6a8f9467308308"));
        let nonce: [u8; 12] = h("cafebabefacedbaddecaf888").try_into().unwrap();
        let aad = h("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let pt = h("d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39");
        let mut d = pt.clone();
        g.seal(&nonce, &aad, &mut d);
        assert_eq!(
            hex(&d),
            "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e0915bc94fbc3221a5db94fae95ae7121a47"
        );
        assert!(g.open(&nonce, &aad, &mut d));
        assert_eq!(d, pt);
    }
}

fn testdata(name: &str) -> std::string::String {
    std::fs::read_to_string(std::format!("{}/testdata/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn rsa_signatures_from_an_independent_implementation() {
    let n = h(&testdata("n.hex"));
    let key = rsa::RsaPublicKey::new(&n, &[1, 0, 1]).unwrap();
    assert_eq!(key.bits(), 2048);
    let msg = b"Atrium test message";
    let pkcs1 = h(&testdata("pkcs1.hex"));
    let pss = h(&testdata("pss.hex"));
    assert!(key.verify_pkcs1v15(HashAlg::Sha256, msg, &pkcs1));
    assert!(key.verify_pss(HashAlg::Sha256, msg, &pss));
    assert!(!key.verify_pkcs1v15(HashAlg::Sha256, b"Atrium test messagf", &pkcs1));
    assert!(!key.verify_pss(HashAlg::Sha256, b"tampered", &pss));
    assert!(!key.verify_pkcs1v15(HashAlg::Sha256, msg, &pss));
    let mut bad = pss.clone();
    bad[100] ^= 1;
    assert!(!key.verify_pss(HashAlg::Sha256, msg, &bad));
}

#[test]
fn drbg_is_deterministic_per_seed() {
    let mut a = drbg::Drbg::new(b"seed one");
    let mut b = drbg::Drbg::new(b"seed one");
    let mut c = drbg::Drbg::new(b"seed two");
    let (x, y, z): ([u8; 48], [u8; 48], [u8; 48]) = (a.bytes(), b.bytes(), c.bytes());
    assert_eq!(x, y);
    assert_ne!(x, z);
    let x2: [u8; 48] = a.bytes();
    assert_ne!(x, x2);
}

#[test]
fn pbkdf2_sha256_matches_known_vectors() {
    // Vectors from Python's hashlib.pbkdf2_hmac (an independent implementation).
    assert_eq!(crate::hex(&crate::pbkdf2_sha256(b"password", b"salt", 1)), "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b");
    assert_eq!(crate::hex(&crate::pbkdf2_sha256(b"password", b"salt", 4096)), "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a");
    assert_eq!(crate::hex(&crate::pbkdf2_sha256(b"correct horse battery staple", &[0; 16], 1000)), "f8dd1a881bb76f3df8d0482c6815aeb91aa75a2a2c84cba585aecee1103a93bf");
}

mod ed25519_rfc8032 {
    use crate::ed25519::{public_key, sign, verify};
    use crate::unhex;

    fn arr<const N: usize>(h: &str) -> [u8; N] {
        unhex(h).try_into().unwrap()
    }

    // RFC 8032 §7.1, tests 1-3.
    const CASES: [(&str, &str, &str, &str); 3] = [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
        (
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        ),
    ];

    #[test]
    fn rfc8032_keys_and_signatures() {
        for (seed, public, msg, sig) in CASES {
            let seed: [u8; 32] = arr(seed);
            let public: [u8; 32] = arr(public);
            let msg = unhex(msg);
            let sig: [u8; 64] = arr(sig);
            assert_eq!(public_key(&seed), public);
            assert_eq!(sign(&seed, &msg), sig);
            assert!(verify(&public, &msg, &sig));
        }
    }

    #[test]
    fn tampering_is_caught() {
        let (seed, public, _, _) = CASES[2];
        let seed: [u8; 32] = arr(seed);
        let public: [u8; 32] = arr(public);
        let msg = b"atrium system image";
        let sig = sign(&seed, msg);
        assert!(verify(&public, msg, &sig));
        assert!(!verify(&public, b"atrium system imagf", &sig));
        let mut bad = sig;
        bad[10] ^= 1;
        assert!(!verify(&public, msg, &bad));
        let mut bad = sig;
        bad[40] ^= 1;
        assert!(!verify(&public, msg, &bad));
        let other: [u8; 32] = arr(CASES[0].1);
        assert!(!verify(&other, msg, &sig));
        // S ≥ L is refused (malleability).
        let mut big = sig;
        big[63] |= 0xF0;
        assert!(!verify(&public, msg, &big));
    }
}
