use maxfetch::config::{
    BeatportCredentials, Config, Credentials, DeezerCredentials, TidalCredentials,
};
use maxfetch::model::SourceId;
use maxfetch::sources::{AuthState, enabled_in, registry};

fn creds_all() -> Credentials {
    Credentials {
        tidal: Some(TidalCredentials {
            client_id: "a".into(),
            client_secret: "b".into(),
            hifi: false,
        }),
        deezer: Some(DeezerCredentials {
            arl: "FIXTURE_ARL".into(),
            secret: Some("FIXTURE_SECRET".into()),
        }),
        beatport: Some(BeatportCredentials {
            client_id: "a".into(),
            client_secret: "b".into(),
            username: String::new(),
            password: String::new(),
        }),
        ..Credentials::default()
    }
}

fn all_ids() -> Vec<SourceId> {
    vec![
        SourceId::Soulseek,
        SourceId::Youtube,
        SourceId::Spotify,
        SourceId::Bandcamp,
        SourceId::SoundCloud,
        SourceId::Qobuz,
        SourceId::Tidal,
        SourceId::Deezer,
        SourceId::Beatport,
        SourceId::Torrent,
        SourceId::Telegram,
        SourceId::Archive,
        SourceId::Jamendo,
    ]
}

#[test]
fn the_registry_holds_every_source_and_filters_nothing() {
    let mut cfg = Config::default();
    cfg.sources.enabled = vec!["tidal".into(), "deezer".into(), "beatport".into()];
    let ids: Vec<SourceId> = registry(&cfg, &creds_all())
        .iter()
        .map(|s| s.id())
        .collect();
    assert_eq!(ids, all_ids());

    // The configured list does not change what the registry returns.
    cfg.sources.enabled = vec!["beatport".into()];
    let again: Vec<SourceId> = registry(&cfg, &creds_all())
        .iter()
        .map(|s| s.id())
        .collect();
    assert_eq!(again, all_ids());
}

#[test]
fn enabled_in_is_the_only_filter() {
    let mut cfg = Config::default();
    cfg.sources.enabled = vec!["tidal".into(), "beatport".into()];
    assert_eq!(
        enabled_in(&all_ids(), &cfg),
        vec![SourceId::Tidal, SourceId::Beatport]
    );

    cfg.sources.enabled = vec!["deezer".into()];
    assert_eq!(enabled_in(&all_ids(), &cfg), vec![SourceId::Deezer]);

    // An empty enabled list means "everything enabled", in the input order.
    cfg.sources.enabled = Vec::new();
    assert_eq!(enabled_in(&all_ids(), &cfg), all_ids());
}

#[test]
fn missing_credentials_do_not_remove_the_source() {
    let cfg = Config::default();
    let sources = registry(&cfg, &Credentials::default());
    assert_eq!(sources.len(), all_ids().len());
    let tidal = sources.iter().find(|s| s.id() == SourceId::Tidal).unwrap();
    assert_eq!(tidal.auth_state(), AuthState::Missing);
    let beatport = sources
        .iter()
        .find(|s| s.id() == SourceId::Beatport)
        .unwrap();
    assert_eq!(beatport.auth_state(), AuthState::Missing);
}

#[test]
fn metadata_only_sources_never_advertise_audio_files() {
    let sources = registry(&Config::default(), &creds_all());
    for source in sources {
        let caps = source.capabilities();
        let catalog = matches!(source.id(), SourceId::Spotify | SourceId::Tidal);
        assert_eq!(caps.metadata_only, catalog, "{:?}", source.id());
        assert_eq!(caps.audio, !catalog, "{:?}", source.id());
    }
}

#[test]
fn only_metadata_lookup_sources_accept_another_catalogues_record() {
    let sources = registry(&Config::default(), &Credentials::default());
    let ids: Vec<_> = sources
        .iter()
        .filter(|source| source.supports_cross_source_lookup())
        .map(|source| source.id())
        .collect();
    let expected = [SourceId::Soulseek, SourceId::Torrent, SourceId::Telegram];
    assert_eq!(ids, expected);
}
