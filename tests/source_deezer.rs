use maxfetch::config::DeezerCredentials;
use maxfetch::model::{Container, Release, SourceId};
use maxfetch::sources::AuthState;
use maxfetch::sources::deezer::{DeezerSource, is_arl_rejected, mp3_128_quality};

#[test]
fn mp3_128_is_lossy() {
    let q = mp3_128_quality();
    assert!(!q.lossless);
    assert_eq!(q.container, Container::Mp3);
    assert_eq!(q.bitrate_kbps, Some(128));
}

#[test]
fn expired_arl_is_detected_by_code_four() {
    assert!(is_arl_rejected(
        200,
        r#"{"error":{"type":"OAuthException","message":"x","code":4}}"#
    ));
    assert!(is_arl_rejected(
        200,
        r#"{"error":{"message":"Invalid CSRF token","code":0}}"#
    ));
    assert!(is_arl_rejected(403, "Forbidden"));
    assert!(!is_arl_rejected(200, r#"{"id":1,"title":"ok"}"#));
}

#[test]
fn empty_arl_means_missing_credentials() {
    let source = DeezerSource::new(DeezerCredentials {
        arl: String::new(),
        secret: None,
    });
    assert_eq!(source.auth_state(), AuthState::Missing);
    assert_eq!(source.id(), SourceId::Deezer);
}

#[test]
fn present_arl_starts_ok() {
    let source = DeezerSource::new(DeezerCredentials {
        arl: "FIXTURE_ARL".into(),
        secret: Some("FIXTURE_SECRET".into()),
    });
    assert_eq!(source.auth_state(), AuthState::Ok);
    assert!(!source.capabilities().lossless);
}

#[test]
fn rejected_arl_turns_the_source_expired() {
    let source = DeezerSource::new(DeezerCredentials {
        arl: "FIXTURE_ARL".into(),
        secret: Some("FIXTURE_SECRET".into()),
    });
    source.mark_expired_for_test();
    assert_eq!(source.auth_state(), AuthState::Expired);
}

fn release() -> Release {
    Release {
        title: "Get Lucky".into(),
        artist: "Daft Punk".into(),
        album: Some("Random Access Memories".into()),
        track_no: Some(8),
        duration_sec: Some(369.0),
        isrc: None,
        year: None,
        source: SourceId::Deezer,
        source_item_id: "3135556".into(),
    }
}

// The tier lookup must never fail a release: an `arl` the crate rejects
// locally (the `account()` call never happens, no network is touched) still
// yields the MP3 128 candidate instead of an error.
#[tokio::test]
async fn a_failed_account_lookup_still_yields_the_mp3_candidate() {
    let source = DeezerSource::new(DeezerCredentials {
        arl: "FIXTURE_ARL".into(),
        secret: None,
    });
    let candidates = source.candidates(&release()).await.unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].quality, mp3_128_quality());
    assert_eq!(source.auth_state(), AuthState::Ok);
    // The tier is resolved once and cached as "no HiFi".
    let again = source.candidates(&release()).await.unwrap();
    assert_eq!(again[0].quality, mp3_128_quality());
}
