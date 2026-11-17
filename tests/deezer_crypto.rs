use std::path::PathBuf;

use maxfetch::sources::deezer_crypto::{
    decrypt_track, decrypted_looks_like_mp3, derive_key, encrypt_track,
};

const FIXTURE_KEY: [u8; 16] = [0x11; 16];
const FIXTURE_IV: [u8; 8] = [0u8; 8];

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(fixture_dir().join(name)).unwrap()
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/deezer")
}

fn synthetic_mp3() -> Vec<u8> {
    let mut bytes = b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec();
    while bytes.len() < 4096 {
        bytes.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    bytes.truncate(4096);
    bytes
}

#[test]
fn fixtures_are_reproducible_and_decrypt_back() {
    let dir = fixture_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let plain = synthetic_mp3();
    let ciphertext = encrypt_track(&FIXTURE_KEY, &FIXTURE_IV, &plain).unwrap();
    assert_eq!(ciphertext.len() % 8, 0);
    std::fs::write(dir.join("encrypted_track.bin"), &ciphertext).unwrap();
    std::fs::write(dir.join("encrypted_track_plain.bin"), &plain).unwrap();
    std::fs::write(dir.join("encrypted_track.key"), FIXTURE_KEY).unwrap();
    assert_eq!(
        decrypt_track(&FIXTURE_KEY, &FIXTURE_IV, &ciphertext).unwrap(),
        plain
    );
    assert!(plain.starts_with(b"ID3"));
}

#[test]
fn decryption_matches_the_recorded_plaintext() {
    let out = decrypt_track(&FIXTURE_KEY, &FIXTURE_IV, &fixture("encrypted_track.bin")).unwrap();
    assert_eq!(out, fixture("encrypted_track_plain.bin"));
}

#[test]
fn a_truncated_ciphertext_is_rejected() {
    let mut bad = fixture("encrypted_track.bin");
    bad.pop();
    assert!(decrypt_track(&FIXTURE_KEY, &FIXTURE_IV, &bad).is_err());
}

#[test]
fn key_derivation_is_the_md5_prefix_rule() {
    // md5("3135556FIXTURE_SECRET") = 819ac3ed4ad8b8af17a8860a756d9b0b
    assert_eq!(
        derive_key("3135556", "FIXTURE_SECRET"),
        *b"819ac3ed4ad8b8af"
    );
    assert_ne!(
        derive_key("3135557", "FIXTURE_SECRET"),
        *b"819ac3ed4ad8b8af"
    );
    assert_ne!(derive_key("3135556", "OTHER_SECRET"), *b"819ac3ed4ad8b8af");
}

#[test]
fn mp3_detection_accepts_id3_and_frame_sync() {
    let plain = fixture("encrypted_track_plain.bin");
    assert!(decrypted_looks_like_mp3(&plain));
    assert!(decrypted_looks_like_mp3(&[0xFF, 0xFB, 0x90, 0x00]));
    assert!(!decrypted_looks_like_mp3(&[0x00, 0x01, 0x02, 0x03]));
}
