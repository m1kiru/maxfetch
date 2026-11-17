use maxfetch::config::DeezerCredentials;
use maxfetch::model::{Candidate, Locator, Release, SourceId};
use maxfetch::sources::deezer::{DeezerSource, mp3_128_quality};
use maxfetch::sources::{AuthState, Source};
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/deezer")
        .join(name)
}

fn candidate() -> Candidate {
    Candidate {
        source: SourceId::Deezer,
        release: Release {
            title: "Get Lucky".into(),
            artist: "Daft Punk".into(),
            album: Some("Random Access Memories".into()),
            track_no: Some(8),
            duration_sec: Some(369.0),
            isrc: Some("FR123400001".into()),
            year: Some(2013),
            source: SourceId::Deezer,
            source_item_id: "3135556".into(),
        },
        quality: mp3_128_quality(),
        size_bytes: None,
        locator: Locator::Deezer {
            track_id: "3135556".into(),
        },
    }
}

// Review Focus 3: the arl expired between the catalog search and the download.
#[tokio::test]
async fn expired_arl_asks_for_authorization_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.mp3");
    let source = DeezerSource::new(DeezerCredentials {
        arl: "FIXTURE_ARL".into(),
        secret: Some("FIXTURE_SECRET".into()),
    });
    source.mark_expired_for_test();
    let err = source
        .download(&candidate(), &dest, &maxfetch::fetch::NoopSink)
        .await
        .unwrap_err();
    let text = format!("{err}");
    assert!(text.contains("нужна авторизация"), "{text}");
    assert!(!dest.exists());
    assert_eq!(source.auth_state(), AuthState::Expired);
}

// Review Focus 4, first half: a wrong key for a genuine ciphertext.
#[tokio::test]
async fn undecryptable_stream_reports_decryption_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.mp3");
    let source = DeezerSource::new(DeezerCredentials {
        arl: "FIXTURE_ARL".into(),
        secret: Some("FIXTURE_SECRET".into()),
    });
    let mut ciphertext = std::fs::read(fixture("encrypted_track.bin")).unwrap();
    for byte in ciphertext.iter_mut().take(64) {
        *byte ^= 0xAA;
    }
    let path = dir.path().join("broken.bin");
    std::fs::write(&path, &ciphertext).unwrap();
    let err = source
        .download_fixture(&path, &[0x22; 16], &[0u8; 8], &dest)
        .await
        .unwrap_err();
    let text = format!("{err}");
    assert!(text.contains("не расшифрован"), "{text}");
    assert!(!text.contains("нужна авторизация"), "{text}");
    assert!(!dest.exists());
    assert!(!dest.with_extension("part").exists());
    assert_eq!(source.auth_state(), AuthState::Ok);
}

// Review round 1: a failure after the payload is on disk must not leave the
// `.part` behind either.
#[tokio::test]
async fn a_failed_rename_leaves_no_partial_file() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.mp3");
    // A non-empty directory at `dest` makes `rename(2)` fail, while the
    // `.part` sits next to it in a writable directory and is written in full.
    std::fs::create_dir(&dest).unwrap();
    std::fs::write(dest.join("keep"), b"x").unwrap();
    let source = DeezerSource::new(DeezerCredentials {
        arl: "FIXTURE_ARL".into(),
        secret: Some("FIXTURE_SECRET".into()),
    });
    let err = source
        .download_fixture(
            &fixture("encrypted_track.bin"),
            &[0x11; 16],
            &[0u8; 8],
            &dest,
        )
        .await
        .unwrap_err();
    let text = format!("{err}");
    assert!(text.contains("переименовать"), "{text}");
    let part = dest.with_extension("part");
    assert!(!part.exists(), "остался {}", part.display());
    let mut names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["out.mp3".to_string()], "{names:?}");
}

// Review Focus 4, second half: the fetch itself is rejected by Deezer's arl check.
#[tokio::test]
async fn rejected_arl_during_download_says_authorization_not_decryption() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.mp3");
    let source = DeezerSource::new(DeezerCredentials {
        arl: "FIXTURE_ARL".into(),
        secret: Some("FIXTURE_SECRET".into()),
    });
    let err = source
        .download_rejected_for_test(
            200,
            r#"{"error":{"type":"OAuthException","message":"Invalid CSRF token","code":4}}"#,
            &dest,
        )
        .await
        .unwrap_err();
    let text = format!("{err}");
    assert!(text.contains("нужна авторизация"), "{text}");
    assert!(!text.contains("не расшифрован"), "{text}");
    assert!(!dest.exists());
    assert_eq!(source.auth_state(), AuthState::Expired);
}
