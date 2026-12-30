use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use maxfetch::auth::{
    BANDCAMP_LOGIN_HINT, LoginOptions, QOBUZ_LOGIN_HINT, login_qobuz_with, login_with,
};
use maxfetch::config::{
    BandcampCredentials, Config, Credentials, QobuzCredentials, SoundCloudCredentials,
};
use maxfetch::sources::AuthState;
use maxfetch::sources::Source;
use maxfetch::sources::bandcamp::{BandcampSource, NO_PURCHASES_MESSAGE};
use maxfetch::sources::qobuz::{QobuzClient, QobuzFormat, QobuzSession, QobuzTrack};
use maxfetch::sources::soundcloud::SoundCloudSource;

fn fixture(rel: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/{}",
        env!("CARGO_MANIFEST_DIR"),
        rel
    ))
    .unwrap()
}

struct FakeQobuz {
    bundle: bool,
    logins: Arc<AtomicUsize>,
}

#[async_trait]
impl QobuzClient for FakeQobuz {
    async fn fetch_bundle(&self) -> anyhow::Result<String> {
        if self.bundle {
            Ok(fixture("qobuz/bundle.js"))
        } else {
            anyhow::bail!("network error")
        }
    }
    async fn login(
        &self,
        _e: &str,
        _p: &str,
        app_id: &str,
        app_secret: &str,
    ) -> anyhow::Result<QobuzSession> {
        self.logins.fetch_add(1, Ordering::SeqCst);
        assert_eq!(app_id, "950096962", "login must use the scraped app id");
        assert_eq!(
            app_secret, "a1b2c3d4e5f60718293a4b5c6d7e8f90",
            "login must use the scraped app secret"
        );
        Ok(QobuzSession {
            app_id: app_id.into(),
            app_secret: app_secret.into(),
            user_token: "user-token".into(),
            studio: true,
        })
    }
    async fn track(&self, _s: &QobuzSession, _id: &str) -> anyhow::Result<QobuzTrack> {
        anyhow::bail!("not used")
    }
    async fn stream_url(
        &self,
        _s: &QobuzSession,
        _id: &str,
        _format: QobuzFormat,
    ) -> anyhow::Result<String> {
        anyhow::bail!("not used")
    }
}

#[tokio::test]
async fn bandcamp_login_stores_the_identity_cookie() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    let options = LoginOptions {
        dir: dir.path().to_path_buf(),
        input: vec!["abc".into()],
        ..Default::default()
    };
    login_with("bandcamp", &mut creds, options).await.unwrap();
    let cookie = creds
        .bandcamp
        .as_ref()
        .map(|b| b.identity_cookie.as_str())
        .unwrap_or_default();
    assert_eq!(cookie, "abc");
    let written = std::fs::read_to_string(dir.path().join("credentials.toml")).unwrap();
    assert!(written.contains("identity_cookie"), "{written}");
}

#[tokio::test]
async fn an_empty_bandcamp_cookie_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    let options = LoginOptions {
        dir: dir.path().to_path_buf(),
        input: vec![String::new()],
        ..Default::default()
    };
    let err = login_with("bandcamp", &mut creds, options)
        .await
        .unwrap_err();
    assert!(format!("{err}").contains(BANDCAMP_LOGIN_HINT), "{err}");
    assert!(creds.bandcamp.is_none());
}

#[tokio::test]
async fn soundcloud_login_stores_a_non_empty_token() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    let options = LoginOptions {
        dir: dir.path().to_path_buf(),
        input: vec!["oauth-token".into()],
        ..Default::default()
    };
    login_with("soundcloud", &mut creds, options).await.unwrap();
    assert_eq!(
        creds.soundcloud.as_ref().map(|s| s.oauth_token.as_str()),
        Some("oauth-token")
    );
}

#[tokio::test]
async fn an_empty_soundcloud_token_leaves_the_section_alone() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    let options = LoginOptions {
        dir: dir.path().to_path_buf(),
        input: vec![String::new()],
        ..Default::default()
    };
    login_with("soundcloud", &mut creds, options).await.unwrap();
    assert!(creds.soundcloud.is_none(), "no token, no section");
}

#[tokio::test]
async fn a_qobuz_login_verifies_with_the_injected_client() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials {
        qobuz: Some(QobuzCredentials {
            email: "listener@example.com".into(),
            password: "pw".into(),
            app_id: String::new(),
            app_secret: String::new(),
        }),
        ..Credentials::default()
    };
    let options = LoginOptions {
        dir: dir.path().to_path_buf(),
        input: vec!["listener@example.com".into(), "pw".into()],
        ..Default::default()
    };
    login_qobuz_with(
        Box::new(FakeQobuz {
            bundle: true,
            logins: Arc::new(AtomicUsize::new(0)),
        }),
        &mut creds,
        options,
    )
    .await
    .unwrap();
    let qobuz = creds.qobuz.as_ref().expect("qobuz section filled in");
    assert_eq!(qobuz.email, "listener@example.com");
    assert_eq!(qobuz.password, "pw");
    assert_eq!(qobuz.app_id, "950096962");
    assert_eq!(qobuz.app_secret, "a1b2c3d4e5f60718293a4b5c6d7e8f90");
    let written = std::fs::read_to_string(dir.path().join("credentials.toml")).unwrap();
    assert!(written.contains("[qobuz]"), "{written}");
}

#[tokio::test]
async fn a_qobuz_login_without_a_pair_reports_the_missing_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let mut creds = Credentials::default();
    let options = LoginOptions {
        dir: dir.path().to_path_buf(),
        input: vec!["listener@example.com".into(), "pw".into()],
        ..Default::default()
    };
    let err = login_qobuz_with(
        Box::new(FakeQobuz {
            bundle: false,
            logins: Arc::new(AtomicUsize::new(0)),
        }),
        &mut creds,
        options,
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains(QOBUZ_LOGIN_HINT), "{err}");
}

#[tokio::test]
async fn bandcamp_and_soundcloud_status_details_name_the_limit() {
    let bandcamp = BandcampSource::without_credentials();
    assert_eq!(bandcamp.status().detail.as_deref(), Some("нет авторизации"));
    assert_eq!(bandcamp.auth_state(), AuthState::NotNeeded);

    // A cookie marks purchases available; NO_PURCHASES_MESSAGE marks the limit.
    assert_eq!(NO_PURCHASES_MESSAGE, "нет доступа к покупкам");
    let with_cookie = BandcampSource::new(
        &Config::default(),
        &Credentials {
            bandcamp: Some(BandcampCredentials {
                identity_cookie: "abc".into(),
            }),
            ..Credentials::default()
        },
    );
    assert_eq!(
        with_cookie.status().detail.as_deref(),
        Some("покупки доступны")
    );

    // An empty collection flips the state to `Expired`, and the status line
    // must say the purchases are gone rather than reusing the Ok wording.
    let stale = BandcampSource::with_lookups(
        BandcampCredentials {
            identity_cookie: "expired".into(),
        },
        Box::new(|_fan, _title| Ok(fixture("bandcamp/empty_collection.json"))),
    );
    stale
        .lookup_purchases(8453211, "Random Access Memories")
        .await
        .unwrap();
    assert_eq!(stale.purchase_state(), AuthState::Expired);
    assert_eq!(stale.status().detail.as_deref(), Some(NO_PURCHASES_MESSAGE));

    let cloud = SoundCloudSource::without_credentials();
    assert_eq!(
        cloud.status().detail.as_deref(),
        Some("без входа: AAC 96/160 кбит/с, если есть")
    );

    let with_token = SoundCloudSource::with_ytdlp(
        SoundCloudCredentials {
            client_id: "cid".into(),
            oauth_token: "tok".into(),
        },
        "yt-dlp".into(),
    );
    assert_eq!(
        with_token.status().detail.as_deref(),
        Some("вход настроен, оригинал зависит от трека")
    );
}

#[test]
fn local_soundcloud_status_agrees_with_the_source_without_promising_an_original() {
    for token in ["", "  ", "local-test"] {
        let credentials = Credentials {
            soundcloud: Some(SoundCloudCredentials {
                oauth_token: token.into(),
                ..SoundCloudCredentials::default()
            }),
            ..Credentials::default()
        };
        let source = SoundCloudSource::new(&Config::default(), &credentials);
        let status = maxfetch::auth::auth_status(&credentials)
            .into_iter()
            .find(|status| status.id == source.id())
            .unwrap();
        assert_eq!(status.detail, source.status().detail);
        assert_eq!(status.capabilities, source.capabilities());
        assert_eq!(status.capabilities.lossless, !token.trim().is_empty());
    }
}
