use maxfetch::sources::beatport::{authorization_code_from_location, classify_download_failure};

#[test]
fn code_is_parsed_from_the_redirect_location() {
    assert_eq!(
        authorization_code_from_location(
            "https://api.beatport.com/v4/auth/o/post-message/?code=abc123&state=x"
        ),
        Some("abc123".into())
    );
    assert_eq!(
        authorization_code_from_location(
            "https://api.beatport.com/v4/auth/o/post-message/?error=denied"
        ),
        None
    );
}

#[test]
fn forbidden_means_not_owned() {
    assert_eq!(classify_download_failure(403), Some("трек не куплен"));
}

#[test]
fn unauthorized_means_login_needed() {
    assert_eq!(classify_download_failure(401), Some("нужна авторизация"));
}

#[test]
fn other_codes_are_not_classified() {
    assert_eq!(classify_download_failure(500), None);
    assert_eq!(classify_download_failure(200), None);
}

#[tokio::test]
async fn download_without_credentials_says_it_requires_login() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("t.mp3");
    let source = maxfetch::sources::beatport::BeatportSource::new(Some(
        maxfetch::config::BeatportCredentials {
            client_id: "a".into(),
            client_secret: "b".into(),
            username: String::new(),
            password: String::new(),
        },
    ));
    let cand = maxfetch::model::Candidate {
        source: maxfetch::model::SourceId::Beatport,
        release: maxfetch::model::Release {
            title: "T".into(),
            artist: "A".into(),
            album: None,
            track_no: None,
            duration_sec: None,
            isrc: None,
            year: None,
            source: maxfetch::model::SourceId::Beatport,
            source_item_id: "900001".into(),
        },
        quality: maxfetch::sources::beatport::unknown_quality(),
        size_bytes: None,
        locator: maxfetch::model::Locator::Beatport {
            track_id: "900001".into(),
        },
    };
    let err =
        maxfetch::sources::Source::download(&source, &cand, &dest, &maxfetch::fetch::NoopSink)
            .await
            .unwrap_err();
    assert!(format!("{err}").contains("требует логина"));
    assert!(!dest.exists());
}
