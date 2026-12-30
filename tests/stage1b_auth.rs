use maxfetch::auth::{
    BANDCAMP_LOGIN_HINT, LoginOptions, QOBUZ_LOGIN_HINT, SOUNDCLOUD_LOGIN_HINT, auth_status,
    login_with, stage1b_login_hint,
};
use maxfetch::config::{Config, Credentials};
use maxfetch::model::SourceId;
use maxfetch::sources::{enabled_in, registry};

#[test]
fn stage1b_sources_are_registered_but_disabled_by_the_default_config() {
    let cfg = Config::default();
    let all = registry(&cfg, &Credentials::default());
    let ids: Vec<SourceId> = all.iter().map(|s| s.id()).collect();
    // `registry` is a pure constructor: every implemented source is present,
    // whatever `config.sources.enabled` says.
    assert!(ids.contains(&SourceId::Bandcamp));
    assert!(ids.contains(&SourceId::SoundCloud));
    // `enabled_in` is the only filter; with the default config SoundCloud is off.
    let enabled = enabled_in(&ids, &cfg);
    assert!(enabled.contains(&SourceId::Bandcamp));
    assert!(!enabled.contains(&SourceId::SoundCloud));
}

#[test]
fn an_enabled_soundcloud_is_registered() {
    let mut cfg = Config::default();
    cfg.sources.enabled.push("soundcloud".into());
    let ids: Vec<SourceId> = registry(&cfg, &Credentials::default())
        .iter()
        .map(|s| s.id())
        .collect();
    assert!(ids.contains(&SourceId::Bandcamp));
    assert!(ids.contains(&SourceId::SoundCloud));
    let enabled = enabled_in(&ids, &cfg);
    assert!(enabled.contains(&SourceId::Bandcamp));
    assert!(enabled.contains(&SourceId::SoundCloud));
}

#[test]
fn neither_source_needs_credentials_in_stage1b() {
    let statuses = auth_status(&Credentials::default());
    let bandcamp = statuses
        .iter()
        .find(|s| s.id == SourceId::Bandcamp)
        .unwrap();
    let soundcloud = statuses
        .iter()
        .find(|s| s.id == SourceId::SoundCloud)
        .unwrap();
    assert_eq!(bandcamp.auth, maxfetch::sources::AuthState::NotNeeded);
    assert_eq!(soundcloud.auth, maxfetch::sources::AuthState::NotNeeded);
    assert!(!soundcloud.capabilities.lossless);
    assert_eq!(
        bandcamp.detail.as_deref(),
        Some("без учётной записи: только бесплатное промо")
    );
    assert_eq!(
        soundcloud.detail.as_deref(),
        Some("без входа: AAC 96/160 кбит/с, если есть")
    );
}

#[tokio::test]
async fn the_login_hint_explains_the_stage_two_limit() {
    // D12: the stage 1b hand-off is gone; the same function now carries the
    // three sentences `auth login` prints as its prompts.
    assert_eq!(stage1b_login_hint("bandcamp"), Some(BANDCAMP_LOGIN_HINT));
    assert_eq!(
        stage1b_login_hint("soundcloud"),
        Some(SOUNDCLOUD_LOGIN_HINT)
    );
    assert_eq!(stage1b_login_hint("qobuz"), Some(QOBUZ_LOGIN_HINT));
    assert!(BANDCAMP_LOGIN_HINT.contains("cookie identity"));
    assert!(SOUNDCLOUD_LOGIN_HINT.contains("oauth_token"));

    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    login_with(
        "soundcloud",
        &mut creds,
        LoginOptions {
            dir: dir.path().to_path_buf(),
            input: vec![String::new()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        creds.soundcloud.is_none(),
        "an empty answer does not invent a section"
    );
}
