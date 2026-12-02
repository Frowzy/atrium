// The dev signing key: made once per checkout under target/keys (never
// committed), its public half compiled into Ignition. The dev tool signs
// system images with the secret half. Release keys would live offline.
use std::fs;
use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("..");
    let keys = root.join("target/keys");
    let seed_path = keys.join("dev-signing.seed");
    if !seed_path.exists() {
        fs::create_dir_all(&keys).unwrap();
        let mut seed = [0u8; 32];
        let mut f = fs::File::open("/dev/urandom").unwrap();
        std::io::Read::read_exact(&mut f, &mut seed).unwrap();
        fs::write(&seed_path, seed).unwrap();
    }
    let seed: [u8; 32] = fs::read(&seed_path).unwrap().try_into().expect("a 32-byte seed");
    let public = crypto::ed25519::public_key(&seed);
    fs::write(keys.join("dev-signing.pub"), public).unwrap();
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("signing_key.rs");
    fs::write(out, format!("/// The public key system images must be signed with.\npub const SIGNING_KEY: [u8; 32] = {public:?};\n")).unwrap();
    println!("cargo:rerun-if-changed={}", seed_path.display());
    println!("cargo:rerun-if-env-changed=ATRIUM_IGNITION_TAG");
}
