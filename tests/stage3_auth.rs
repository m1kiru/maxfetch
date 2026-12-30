//! Stage-3 login branches and source statuses (`src/auth.rs`, `src/sources/deezer.rs`).
//!
//! Every login reads its answers from `LoginOptions::input`, so no test here
//! touches the network or the real `$XDG_CONFIG_HOME`.

use maxfetch::auth::{
    BEATPORT_LOGIN_HINT, DEEZER_LOGIN_HINT, LoginOptions, TIDAL_LOGIN_HINT, login_with,
    stage1b_login_hint,
};
use maxfetch::config::{
    BeatportCredentials, Config, Credentials, DeezerCredentials, TidalCredentials,
};
use maxfetch::model::SourceId;
use maxfetch::sources::deezer::DeezerSource;
use maxfetch::sources::{AuthState, Source, registry, source_statuses};

fn options(dir: &tempfile::TempDir, input: &[&str]) -> LoginOptions {
    LoginOptions {
        dir: dir.path().to_path_buf(),
        input: input.iter().map(|line| (*line).to_string()).collect(),
        ..Default::default()
    }
}

fn written(dir: &tempfile::TempDir) -> String {
    std::fs::read_to_string(dir.path().join("credentials.toml")).unwrap()
}

#[tokio::test]
async fn tidal_login_stores_the_client_pair() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    login_with("tidal", &mut creds, options(&dir, &["cid", "secret", "n"]))
        .await
        .unwrap();

    assert_eq!(
        creds.tidal,
        Some(TidalCredentials {
            client_id: "cid".into(),
            client_secret: "secret".into(),
            hifi: false,
        })
    );
    assert!(written(&dir).contains("[tidal]"));
    assert!(written(&dir).contains("hifi = false"));
    assert_eq!(stage1b_login_hint("tidal"), Some(TIDAL_LOGIN_HINT));
}

#[tokio::test]
async fn tidal_login_records_a_declared_hifi_subscription() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    login_with("tidal", &mut creds, options(&dir, &["cid", "secret", "Y"]))
        .await
        .unwrap();

    let tidal = creds.tidal.expect("the tidal section must be written");
    assert!(tidal.hifi);
    assert!(written(&dir).contains("hifi = true"));
}

#[tokio::test]
async fn tidal_login_accepts_the_russian_yes() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    login_with("tidal", &mut creds, options(&dir, &["cid", "secret", "д"]))
        .await
        .unwrap();

    assert!(creds.tidal.expect("the tidal section must be written").hifi);
}

#[tokio::test]
async fn tidal_login_accepts_the_capital_russian_yes() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    login_with("tidal", &mut creds, options(&dir, &["cid", "secret", "Д"]))
        .await
        .unwrap();

    assert!(creds.tidal.expect("the tidal section must be written").hifi);
    assert!(written(&dir).contains("hifi = true"));
}

#[tokio::test]
async fn an_empty_tidal_pair_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    let err = login_with("tidal", &mut creds, options(&dir, &["cid", ""]))
        .await
        .unwrap_err();

    assert!(format!("{err}").contains(TIDAL_LOGIN_HINT), "{err}");
    assert!(creds.tidal.is_none());
    assert!(!dir.path().join("credentials.toml").exists());
}

#[tokio::test]
async fn deezer_login_stores_the_arl_and_the_secret() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    login_with(
        "deezer",
        &mut creds,
        options(&dir, &["FIXTURE_ARL", "FIXTURE_SECRET"]),
    )
    .await
    .unwrap();

    assert_eq!(
        creds.deezer,
        Some(DeezerCredentials {
            arl: "FIXTURE_ARL".into(),
            secret: Some("FIXTURE_SECRET".into()),
        })
    );
    assert!(written(&dir).contains("[deezer]"));
    assert_eq!(stage1b_login_hint("deezer"), Some(DEEZER_LOGIN_HINT));
}

#[tokio::test]
async fn an_empty_deezer_arl_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    let err = login_with("deezer", &mut creds, options(&dir, &["", "s"]))
        .await
        .unwrap_err();

    assert!(format!("{err}").contains(DEEZER_LOGIN_HINT), "{err}");
    assert!(creds.deezer.is_none());
}

#[tokio::test]
async fn beatport_login_stores_the_pair_and_the_account() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    login_with(
        "beatport",
        &mut creds,
        options(&dir, &["cid", "secret", "user", "pass"]),
    )
    .await
    .unwrap();

    assert_eq!(
        creds.beatport,
        Some(BeatportCredentials {
            client_id: "cid".into(),
            client_secret: "secret".into(),
            username: "user".into(),
            password: "pass".into(),
        })
    );
    assert!(written(&dir).contains("[beatport]"));
    assert_eq!(stage1b_login_hint("beatport"), Some(BEATPORT_LOGIN_HINT));
}

#[tokio::test]
async fn a_beatport_login_without_a_client_pair_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    let err = login_with(
        "beatport",
        &mut creds,
        options(&dir, &["", "secret", "u", "p"]),
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains(BEATPORT_LOGIN_HINT), "{err}");

    // The catalogue works without an account, so empty username/password pass.
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    login_with(
        "beatport",
        &mut creds,
        options(&dir, &["cid", "secret", "", ""]),
    )
    .await
    .unwrap();
    let section = creds.beatport.expect("the section is written");
    assert_eq!(section.client_id, "cid");
    assert_eq!(section.client_secret, "secret");
    assert!(section.username.is_empty());
    assert!(section.password.is_empty());
}

#[test]
fn the_stage3_sources_explain_their_missing_sections() {
    let statuses = source_statuses(&registry(&Config::default(), &Credentials::default()));
    for id in [SourceId::Tidal, SourceId::Deezer, SourceId::Beatport] {
        let status = statuses.iter().find(|s| s.id == id).unwrap();
        let detail = status.detail.as_deref().unwrap_or_default();
        assert!(detail.contains("нет учётных данных"), "{id:?}: {detail}");
        assert_eq!(status.auth, AuthState::Missing);
    }

    // A rejected `arl` wins over the tier note.
    let expired = DeezerSource::new(DeezerCredentials {
        arl: "FIXTURE_ARL".into(),
        secret: None,
    });
    expired.mark_expired_for_test();
    let status = expired.status();
    assert_eq!(status.auth, AuthState::Expired);
    assert_eq!(
        status.detail.as_deref(),
        Some("Deezer: нужна авторизация (cookie arl протухла)")
    );

    // Local configuration alone does not establish a subscription tier.
    let live = DeezerSource::new(DeezerCredentials {
        arl: "FIXTURE_ARL".into(),
        secret: None,
    });
    let detail = live.status().detail.unwrap();
    assert!(detail.contains("не проверен"), "{detail}");
    assert!(!detail.contains("MP3"));
}
