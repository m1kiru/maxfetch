use maxfetch::model::Container;
use maxfetch::sources::tidal::{
    TidalSource, detail_for_level, detail_for_track, pick_level, quality_for_level,
};
use maxfetch::sources::{AuthState, Source};

#[test]
fn levels_zero_and_one_are_lossy_aac() {
    for level in [0u8, 1u8] {
        let q = quality_for_level(level, true);
        assert!(!q.lossless);
        assert_eq!(q.container, Container::M4aAac);
        assert_eq!(q.bit_depth, None);
        assert_eq!(q.bitrate_kbps, None);
    }
}

#[test]
fn level_two_is_lossless_flac() {
    let q = quality_for_level(2, true);
    assert!(q.lossless);
    assert_eq!(q.container, Container::Flac);
    assert_eq!(q.bit_depth, Some(16));
    assert_eq!(q.sample_rate, Some(44100));
}

#[test]
fn level_three_is_hires_lossless_flac() {
    let q = quality_for_level(3, true);
    assert!(q.lossless);
    assert_eq!(q.container, Container::Flac);
    assert_eq!(q.bit_depth, Some(24));
}

#[test]
fn no_hifi_subscription_serves_hi_res_at_cd_quality() {
    let q = quality_for_level(3, false);
    assert!(q.lossless);
    assert_eq!(q.container, Container::Flac);
    assert_eq!(q.bit_depth, Some(16));
    assert_eq!(q.sample_rate, Some(44100));
    assert_eq!(q.bitrate_kbps, None);
}

#[test]
fn no_hifi_subscription_keeps_lossless_at_cd_quality() {
    let q = quality_for_level(2, false);
    assert!(q.lossless);
    assert_eq!(q.container, Container::Flac);
    assert_eq!(q.bit_depth, Some(16));
    assert_eq!(q.sample_rate, Some(44100));
}

#[test]
fn pick_level_takes_the_best_available_tier() {
    assert_eq!(pick_level(&[0, 1, 2, 3], true), Some(3));
    assert_eq!(pick_level(&[0, 1], true), Some(1));
    assert_eq!(pick_level(&[0], false), Some(0));
    assert_eq!(pick_level(&[], true), None);
}

#[test]
fn pick_level_without_hifi_stops_at_lossless() {
    assert_eq!(pick_level(&[0, 1, 2, 3], false), Some(2));
    assert_eq!(pick_level(&[0, 1], false), Some(1));
    assert_eq!(pick_level(&[], false), None);
    // A hi-res-only track is still playable: the cap happens per level, so the
    // request goes to CD instead of the list being filtered to nothing.
    assert_eq!(pick_level(&[3], false), Some(2));
}

#[test]
fn the_downgrade_note_survives_the_tier_cap() {
    let advertised = [0u8, 1, 2, 3];
    assert_eq!(pick_level(&advertised, false), Some(2));
    assert_eq!(
        detail_for_track(&advertised, false).as_deref(),
        Some("подписка HiFi не активна, отдано CD-качество")
    );
    assert_eq!(
        detail_for_track(&[3], false).as_deref(),
        Some("подписка HiFi не активна, отдано CD-качество")
    );
    // A track that tops out at CD needs no note, and a HiFi account is never
    // told about a downgrade.
    assert_eq!(detail_for_track(&[0, 1, 2], false), None);
    assert_eq!(detail_for_track(&advertised, true), None);
    assert_eq!(detail_for_track(&[], false), None);
}

#[test]
fn downgrade_is_reported_in_russian() {
    assert_eq!(detail_for_level(0, false), None);
    assert_eq!(detail_for_level(1, false), None);
    assert_eq!(detail_for_level(2, false), None);
    assert_eq!(
        detail_for_level(3, false).as_deref(),
        Some("подписка HiFi не активна, отдано CD-качество")
    );
    assert_eq!(detail_for_level(2, true), None);
    assert_eq!(detail_for_level(3, true), None);
}

#[test]
fn old_tidal_credentials_parse_without_hifi() {
    let creds: maxfetch::config::Credentials =
        toml::from_str("[tidal]\nclient_id = \"a\"\nclient_secret = \"b\"\n").unwrap();
    let tidal = creds.tidal.expect("the [tidal] section must parse");
    assert_eq!(tidal.client_id, "a");
    assert_eq!(tidal.client_secret, "b");
    assert!(!tidal.hifi);
}

#[tokio::test]
async fn stale_key_reports_the_rotated_pair() {
    let source = TidalSource::new(maxfetch::config::TidalCredentials {
        client_id: "old".into(),
        client_secret: "old".into(),
        hifi: false,
    });
    // The token endpoint answers the way a rotated pair does: 401 with an
    // invalid_client body, which `classify_token_failure` maps to `StaleKey`.
    let explain = source
        .note_token_failure(401, r#"{"error":"invalid_client"}"#)
        .to_string();
    assert!(explain.contains("протух"), "{explain}");
    assert!(explain.contains("credentials.toml"), "{explain}");
    assert_eq!(source.auth_state(), AuthState::Expired);
}

#[tokio::test]
async fn a_transport_failure_keeps_the_key_and_never_names_the_host() {
    let source = TidalSource::new(maxfetch::config::TidalCredentials {
        client_id: "a".into(),
        client_secret: "b".into(),
        hifi: false,
    });
    let explain = source.note_token_failure(503, "upstream").to_string();
    assert!(explain.contains("сервис Tidal недоступен"), "{explain}");
    assert!(!explain.contains("протух"), "{explain}");
    assert!(!explain.contains("openapi"), "{explain}");
    assert_eq!(source.auth_state(), AuthState::Ok);
}

#[tokio::test]
async fn source_without_credentials_is_missing() {
    let source = TidalSource::new(maxfetch::config::TidalCredentials {
        client_id: String::new(),
        client_secret: String::new(),
        hifi: false,
    });
    assert_eq!(source.auth_state(), AuthState::Missing);
}
