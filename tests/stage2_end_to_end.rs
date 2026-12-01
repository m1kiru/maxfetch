use std::path::Path;

use async_trait::async_trait;

use maxfetch::config::{Config, Credentials};
use maxfetch::fetch::ProgressSink;
use maxfetch::model::{Candidate, Release, SourceId};
use maxfetch::pipeline::Pipeline;
use maxfetch::sources::{
    AuthState, Capabilities, Query, Source, SourceStatus, enabled_in, is_enabled, registry,
};

struct StubSource {
    id: SourceId,
    auth: AuthState,
    caps: Capabilities,
    detail: Option<String>,
}

impl StubSource {
    fn new(id: SourceId, auth: AuthState, detail: &str) -> Self {
        Self {
            id,
            auth,
            caps: Capabilities {
                audio: true,
                metadata_only: false,
                lossless: true,
                needs_auth: true,
            },
            detail: Some(detail.into()),
        }
    }
}

#[async_trait]
impl Source for StubSource {
    fn id(&self) -> SourceId {
        self.id
    }

    fn capabilities(&self) -> Capabilities {
        self.caps
    }

    fn auth_state(&self) -> AuthState {
        self.auth
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        // D9: a stub must produce a release for a text query, otherwise the
        // `!groups.is_empty()` assertions are unreachable.
        let Some(text) = q.text.clone() else {
            return Ok(vec![]);
        };
        Ok(vec![Release {
            title: text,
            artist: "stub".into(),
            album: None,
            track_no: None,
            duration_sec: None,
            isrc: None,
            year: None,
            source: self.id,
            source_item_id: format!("{}-1", self.id.as_str()),
        }])
    }

    async fn resolve(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        Ok(vec![])
    }

    async fn candidates(&self, _r: &Release) -> anyhow::Result<Vec<Candidate>> {
        Ok(vec![])
    }

    async fn download(
        &self,
        _c: &Candidate,
        _d: &Path,
        _s: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn status(&self) -> SourceStatus {
        SourceStatus {
            id: self.id,
            capabilities: self.caps,
            auth: self.auth,
            detail: self.detail.clone(),
        }
    }
}

fn caps(audio: bool, metadata_only: bool, lossless: bool) -> Capabilities {
    Capabilities {
        audio,
        metadata_only,
        lossless,
        needs_auth: true,
    }
}

#[test]
fn the_registry_holds_every_registered_source_without_filtering() {
    // Canonical contract: registry() is unfiltered; enabled_in() does the selecting.
    let cfg = Config::default();
    let creds = Credentials::default();
    let sources = registry(&cfg, &creds);
    let ids: Vec<SourceId> = sources.iter().map(|s| s.id()).collect();
    assert!(
        ids.contains(&SourceId::Qobuz),
        "qobuz is registered even without its credentials section"
    );
    assert!(ids.contains(&SourceId::Bandcamp));
    assert!(ids.contains(&SourceId::SoundCloud));
    assert!(ids.contains(&SourceId::Spotify));
}

#[test]
fn is_enabled_selects_by_config_not_by_credentials() {
    let mut cfg = Config::default();
    cfg.sources.enabled = vec!["spotify".into()];
    assert!(is_enabled(&SourceId::Spotify, &cfg));
    assert!(!is_enabled(&SourceId::Qobuz, &cfg), "disabled in config");
    assert!(!is_enabled(&SourceId::Bandcamp, &cfg));
    // `enabled_in` is the selection function the callers use; it agrees with the per-id predicate.
    assert_eq!(
        enabled_in(&[SourceId::Spotify, SourceId::Qobuz], &cfg),
        vec![SourceId::Spotify]
    );
}

#[test]
fn a_source_without_credentials_is_registered_but_reads_as_not_authorized() {
    let cfg = Config::default();
    let sources = registry(&cfg, &Credentials::default());
    let qobuz = sources
        .iter()
        .find(|s| s.id() == SourceId::Qobuz)
        .expect("qobuz is in the registry");
    assert_eq!(qobuz.auth_state(), AuthState::Missing);
    assert!(
        qobuz
            .status()
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("нет учётных данных")
    );
}

#[test]
fn three_broken_sources_do_not_stop_the_pipeline_from_being_built() {
    let sources: Vec<Box<dyn Source>> = vec![
        Box::new(StubSource::new(
            SourceId::Qobuz,
            AuthState::Expired,
            "ключи протухли, обновлены",
        )),
        Box::new(StubSource::new(
            SourceId::Bandcamp,
            AuthState::Expired,
            "нет доступа к покупкам",
        )),
        Box::new(StubSource::new(
            SourceId::Spotify,
            AuthState::Expired,
            "нужна повторная авторизация",
        )),
        Box::new(StubSource::new(
            SourceId::SoundCloud,
            AuthState::Ok,
            "оригинал доступен",
        )),
    ];
    let pipeline = Pipeline::new(
        Config::default(),
        maxfetch::db::Db::open_in_memory().unwrap(),
        sources,
    );
    let statuses = pipeline.source_statuses();
    assert_eq!(statuses.len(), 4);
    assert_eq!(
        statuses
            .iter()
            .filter(|s| s.auth == AuthState::Expired)
            .count(),
        3
    );
    assert!(statuses.iter().any(|s| {
        s.detail
            .as_deref()
            .unwrap_or_default()
            .contains("нет доступа к покупкам")
    }));
    assert!(statuses.iter().any(|s| {
        s.detail
            .as_deref()
            .unwrap_or_default()
            .contains("нужна повторная авторизация")
    }));
}

#[tokio::test]
async fn a_revoked_spotify_token_drops_playlists_and_leaves_other_sources_ok() {
    // Review Focus 3: playlists vanish, the other sources are untouched.
    let spotify = StubSource::new(
        SourceId::Spotify,
        AuthState::Expired,
        "нужна повторная авторизация",
    );
    let sources: Vec<Box<dyn Source>> = vec![
        Box::new(spotify),
        Box::new(StubSource::new(
            SourceId::SoundCloud,
            AuthState::Ok,
            "оригинал доступен",
        )),
        Box::new(StubSource::new(
            SourceId::Bandcamp,
            AuthState::Ok,
            "покупки доступны",
        )),
    ];
    let pipeline = Pipeline::new(
        Config::default(),
        maxfetch::db::Db::open_in_memory().unwrap(),
        sources,
    );
    let statuses = pipeline.source_statuses();
    let spotify_status = statuses.iter().find(|s| s.id == SourceId::Spotify).unwrap();
    assert_eq!(spotify_status.auth, AuthState::Expired);
    assert_eq!(
        spotify_status.detail.as_deref(),
        Some("нужна повторная авторизация")
    );

    let q = Query {
        text: Some("daft punk".into()),
        url: None,
        items: vec![],
        isrc: None,
    };
    let groups = pipeline.search(&q).await.unwrap();
    assert!(
        groups
            .iter()
            .all(|g| !g.sources.contains(&SourceId::Spotify)),
        "no Spotify playlist comes back from an expired token"
    );
    for other in [SourceId::SoundCloud, SourceId::Bandcamp] {
        let s = statuses.iter().find(|s| s.id == other).unwrap();
        assert_eq!(s.auth, AuthState::Ok, "{other:?} must stay untouched");
    }
}

#[tokio::test]
async fn an_expired_bandcamp_cookie_keeps_the_catalogue_working() {
    // Review Focus 4: the catalogue path stays intact; the expired cookie only
    // shows up in the detail, because Bandcamp never needs auth (D2).
    let bandcamp = StubSource::new(
        SourceId::Bandcamp,
        AuthState::NotNeeded,
        "нет доступа к покупкам",
    );
    let sources: Vec<Box<dyn Source>> = vec![Box::new(bandcamp)];
    let pipeline = Pipeline::new(
        Config::default(),
        maxfetch::db::Db::open_in_memory().unwrap(),
        sources,
    );
    let statuses = pipeline.source_statuses();
    let bandcamp_status = statuses
        .iter()
        .find(|s| s.id == SourceId::Bandcamp)
        .unwrap();
    assert_eq!(bandcamp_status.auth, AuthState::NotNeeded);
    assert_eq!(
        bandcamp_status.detail.as_deref(),
        Some("нет доступа к покупкам")
    );

    let q = Query {
        text: Some("night drive".into()),
        url: None,
        items: vec![],
        isrc: None,
    };
    let groups = pipeline.search(&q).await.unwrap();
    assert!(
        !groups.is_empty(),
        "the bandcamp catalogue still produces releases"
    );
    assert!(
        groups
            .iter()
            .all(|g| g.sources.contains(&SourceId::Bandcamp))
    );
}

#[test]
fn status_lines_are_honest_about_each_limit() {
    let mut app = maxfetch::tui::App::new(Config::default());
    app.set_statuses(vec![
        SourceStatus {
            id: SourceId::Qobuz,
            capabilities: caps(true, false, true),
            auth: AuthState::Ok,
            detail: Some("нет подписки Studio, максимум FLAC-CD 16/44.1".into()),
        },
        SourceStatus {
            id: SourceId::Spotify,
            capabilities: caps(false, true, false),
            auth: AuthState::Expired,
            detail: Some("нужна повторная авторизация".into()),
        },
        SourceStatus {
            id: SourceId::Bandcamp,
            capabilities: caps(true, false, true),
            auth: AuthState::Expired,
            detail: Some("нет доступа к покупкам".into()),
        },
        SourceStatus {
            id: SourceId::SoundCloud,
            capabilities: caps(true, false, true),
            auth: AuthState::Ok,
            detail: Some("оригинал доступен".into()),
        },
    ]);
    let lines = app.status_lines();
    assert_eq!(lines.len(), 4);
    assert!(lines[0].starts_with("qobuz"));
    assert!(lines[0].contains("максимум FLAC-CD 16/44.1"));
    assert!(lines[1].contains("нужна повторная авторизация"));
    assert!(lines[2].contains("нет доступа к покупкам"));
    assert!(lines[3].contains("оригинал доступен"));
}

#[test]
fn an_unresolvable_host_is_reported_as_a_network_problem() {
    let app = maxfetch::tui::App::new(Config::default());
    let line = app.render_status_line(SourceStatus {
        id: SourceId::Qobuz,
        capabilities: caps(true, false, true),
        auth: AuthState::Missing,
        detail: Some("api.qobuz.com не резолвится".into()),
    });
    assert!(line.contains("недоступен по сети"), "{line}");
}

#[test]
fn a_missing_credential_section_reads_as_not_authorized() {
    let app = maxfetch::tui::App::new(Config::default());
    let line = app.render_status_line(SourceStatus {
        id: SourceId::Bandcamp,
        capabilities: caps(true, false, true),
        auth: AuthState::Missing,
        detail: None,
    });
    assert!(line.contains("нет авторизации"), "{line}");
}

#[test]
fn source_statuses_preserves_the_order_of_the_registry() {
    let sources: Vec<Box<dyn Source>> = vec![
        Box::new(StubSource::new(
            SourceId::Bandcamp,
            AuthState::Ok,
            "покупки доступны",
        )),
        Box::new(StubSource::new(
            SourceId::SoundCloud,
            AuthState::Ok,
            "оригинал доступен",
        )),
    ];
    let ids: Vec<SourceId> = maxfetch::sources::source_statuses(&sources)
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(ids, vec![SourceId::Bandcamp, SourceId::SoundCloud]);
}
