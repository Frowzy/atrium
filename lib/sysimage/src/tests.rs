use crate::bcb::{Bcb, TRIES};
use crate::{crc32::crc32, gpt, image};

const SEED: [u8; 32] = [7; 32];

#[test]
fn crc32_matches_the_standard_check_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
}

#[test]
fn images_verify_and_tampering_is_caught() {
    let public = crypto::ed25519::public_key(&SEED);
    let img = image::build(b"KERNEL-ELF", b"BUNDLE", "2026.12.2", &SEED);
    let h = image::verify_header(&img, &public).unwrap();
    assert_eq!(h.version_str(), "2026.12.2");
    assert_eq!((h.kernel, h.bundle, h.payload_len), ((0, 10), (10, 6), 16));
    assert_eq!(h.key_id, image::key_id(&public));
    image::verify_payload(&h, &img[image::HEADER..]).unwrap();
    // A changed payload byte fails the hash; a changed header fails the signature.
    let mut bad = img.clone();
    bad[image::HEADER + 3] ^= 1;
    assert_eq!(image::verify_payload(&h, &bad[image::HEADER..]), Err(image::Error::BadHash));
    let mut bad = img.clone();
    bad[50] ^= 1;
    assert_eq!(image::verify_header(&bad, &public), Err(image::Error::BadSignature));
    // Someone else's key.
    let other = crypto::ed25519::public_key(&[9; 32]);
    assert_eq!(image::verify_header(&img, &other), Err(image::Error::BadSignature));
    assert_eq!(image::verify_header(&[0u8; 512], &public), Err(image::Error::NotAnImage));
}

#[test]
fn bcb_round_trips_and_rejects_corruption() {
    let b = Bcb { active: 1, tries: [0, 2], good: [true, false], generation: 41 };
    let s = b.encode();
    assert_eq!(Bcb::decode(&s), Some(b));
    let mut bad = s;
    bad[9] ^= 1;
    assert_eq!(Bcb::decode(&bad), None);
    assert_eq!(Bcb::decode(&[0u8; 512]), None);
}

#[test]
fn a_new_image_gets_three_tries_then_rolls_back() {
    let b = Bcb::fresh().install(1); // update written to B
    assert_eq!((b.active, b.tries[1], b.good), (1, TRIES, [true, false]));
    // Three boots of B that never come up...
    let mut cur = b;
    for left in (0..TRIES).rev() {
        let (slot, next) = cur.choose().unwrap();
        assert_eq!(slot, 1);
        assert_eq!(next.tries[1], left);
        cur = next;
    }
    // ...then A again, and it stays A.
    let (slot, next) = cur.choose().unwrap();
    assert_eq!((slot, next.active), (0, 0));
    assert_eq!(next.choose().unwrap().0, 0);
}

#[test]
fn a_good_boot_sticks() {
    let (slot, b) = Bcb::fresh().install(1).choose().unwrap();
    assert_eq!(slot, 1);
    let b = b.mark_good();
    assert_eq!(b.good, [true, true]);
    for _ in 0..5 {
        let (slot, n) = b.choose().unwrap();
        assert_eq!((slot, n.tries[1]), (1, 0));
    }
}

#[test]
fn a_bad_image_is_abandoned_at_once() {
    let b = Bcb::fresh().install(1);
    let (slot, b) = b.choose().unwrap();
    assert_eq!(slot, 1);
    let b = b.mark_bad(1);
    assert_eq!(b.choose().unwrap().0, 0);
    // Neither slot usable: nothing to boot.
    assert_eq!(Bcb { active: 0, tries: [0, 0], good: [false, false], generation: 0 }.choose(), None);
}

#[test]
fn gpt_built_here_reads_back() {
    let sectors = 256 * 2048; // 256 MiB
    let parts = [
        gpt::NewPartition { name: "EFI system", type_guid: gpt::TYPE_ESP, sectors: 32 * 2048 },
        gpt::NewPartition { name: "atrium-boot", type_guid: gpt::TYPE_ATRIUM_BOOT, sectors: 2048 },
        gpt::NewPartition { name: "atrium-a", type_guid: gpt::TYPE_ATRIUM_SYSTEM, sectors: 32 * 2048 },
        gpt::NewPartition { name: "atrium-b", type_guid: gpt::TYPE_ATRIUM_SYSTEM, sectors: 32 * 2048 },
        gpt::NewPartition { name: "atrium-vault", type_guid: gpt::TYPE_ATRIUM_VAULT, sectors: 0 },
    ];
    let (start, end, firsts) = gpt::build(sectors, &parts, [0x42; 16]);
    assert_eq!(firsts, vec![2048, 67584, 69632, 135168, 200704]);
    assert_eq!(&start[510..512], &[0x55, 0xAA]);
    let t = gpt::header(&start[512..1024]).expect("primary header is valid");
    let entries = &start[1024..];
    let a = gpt::find(entries, &t, "atrium-a").unwrap();
    assert_eq!((a.first, a.sectors(), a.type_guid), (69632, 32 * 2048, gpt::TYPE_ATRIUM_SYSTEM));
    let v = gpt::find(entries, &t, "atrium-vault").unwrap();
    assert_eq!(v.last, sectors - 34); // up to the backup entries
    assert!(gpt::find(entries, &t, "atrium-c").is_none());
    // The backup header at the last sector is valid too.
    let backup = gpt::header(&end[end.len() - 512..]).expect("backup header is valid");
    assert_eq!(backup.entries_lba, sectors - 33);
    // A flipped bit in the header is caught by its CRC.
    let mut bad = start[512..1024].to_vec();
    bad[80] ^= 1;
    assert!(gpt::header(&bad).is_none());
}

use alloc::vec;
