use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use maxfetch::config::QobuzCredentials;
use maxfetch::fetch::NoopSink;
use maxfetch::model::{Container, Locator, SourceId};
use maxfetch::sources::qobuz::{QobuzClient, QobuzFormat, QobuzSession, QobuzSource, QobuzTrack};
use maxfetch::sources::{AuthState, Query, QueryItem, Source};

fn creds() -> Option<QobuzCredentials> {
    Some(QobuzCredentials {
        email: "listener@example.com".into(),
        password: "pw".into(),
        app_id: "950096962".into(),
        app_secret: "a1b2c3d4e5f60718293a4b5c6d7e8f90".into(),
    })
}

fn track() -> QobuzTrack {
    QobuzTrack {
        id: "987654".into(),
        title: "Get Lucky".into(),
        performer: "Daft Punk".into(),
        album: Some("Random Access Memories".into()),
        isrc: Some("USQX91300888".into()),
        duration_sec: Some(369.0),
        year: Some(2013),
        max_format: QobuzFormat::FlacHiRes192,
    }
}

struct FakeQobuz {
    studio: bool,
    logins: Arc<AtomicUsize>,
    scrapes: Arc<AtomicUsize>,
    fail_upto: usize,
    stream_base: String,
}

#[async_trait]
impl QobuzClient for FakeQobuz {
    async fn fetch_bundle(&self) -> anyhow::Result<String> {
        self.scrapes.fetch_add(1, Ordering::SeqCst);
        Ok(std::fs::read_to_string(format!(
            "{}/tests/fixtures/qobuz/bundle.js",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap())
    }
    async fn login(
        &self,
        _e: &str,
        _p: &str,
        app_id: &str,
        _s: &str,
    ) -> anyhow::Result<QobuzSession> {
        let n = self.logins.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(app_id, "950096962", "login must use the scraped app id");
        if n <= self.fail_upto {
            anyhow::bail!("Qobuz login failed: 401");
        }
        Ok(QobuzSession {
            app_id: app_id.into(),
            app_secret: "s".into(),
            user_token: "t".into(),
            studio: self.studio,
        })
    }
    async fn track(&self, _s: &QobuzSession, _id: &str) -> anyhow::Result<QobuzTrack> {
        Ok(track())
    }
    async fn stream_url(
        &self,
        _s: &QobuzSession,
        _id: &str,
        format: QobuzFormat,
    ) -> anyhow::Result<String> {
        Ok(format!(
            "{}/stream?format={}",
            self.stream_base,
            format.format_id()
        ))
    }
}

fn source(fake: FakeQobuz) -> QobuzSource {
    QobuzSource::new(Box::new(fake), creds())
}

#[tokio::test]
async fn the_scraped_pair_is_persisted_and_reused() {
    let dir = tempfile::tempdir().unwrap();
    let creds = QobuzCredentials {
        email: "listener@example.com".into(),
        password: "pw".into(),
        app_id: String::new(),
        app_secret: String::new(),
    };
    // An absent pair means the first resolve scrapes the bundle and persists the fresh pair.
    let src = QobuzSource::with_dir(Box::new(fake(true)), Some(creds), dir.path());
    src.resolve(&query()).await.unwrap();
    let saved = maxfetch::config::Credentials::load_from(dir.path())
        .unwrap()
        .qobuz
        .unwrap();
    assert_eq!(saved.app_id, "950096962");
    assert_eq!(saved.app_secret, "a1b2c3d4e5f60718293a4b5c6d7e8f90");
    assert_eq!(saved.email, "listener@example.com");
}

#[tokio::test]
async fn a_stored_pair_is_not_scraped_again() {
    let dir = tempfile::tempdir().unwrap();
    let stored = QobuzCredentials {
        email: "listener@example.com".into(),
        password: "pw".into(),
        app_id: "950096962".into(),
        app_secret: "a1b2c3d4e5f60718293a4b5c6d7e8f90".into(),
    };
    let scrapes = Arc::new(AtomicUsize::new(0));
    let src = QobuzSource::with_dir(
        Box::new(FakeQobuz {
            studio: true,
            logins: Default::default(),
            scrapes: scrapes.clone(),
            fail_upto: 0,
            stream_base: "http://127.0.0.1:1".into(),
        }),
        Some(stored),
        dir.path(),
    );
    src.resolve(&query()).await.unwrap();
    assert_eq!(
        scrapes.load(Ordering::SeqCst),
        0,
        "a working stored pair must never be re-scraped"
    );
}

fn query() -> Query {
    Query {
        text: None,
        url: None,
        items: vec![QueryItem::Track {
            source: SourceId::Qobuz,
            id: "987654".into(),
        }],
        isrc: None,
    }
}

fn fake(studio: bool) -> FakeQobuz {
    FakeQobuz {
        studio,
        logins: Default::default(),
        scrapes: Default::default(),
        fail_upto: 0,
        stream_base: "http://127.0.0.1:1".into(),
    }
}

#[tokio::test]
async fn resolve_returns_a_release_with_the_isrc() {
    let src = source(fake(true));
    let releases = src.resolve(&query()).await.unwrap();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].source, SourceId::Qobuz);
    assert_eq!(releases[0].source_item_id, "987654");
    assert_eq!(releases[0].isrc.as_deref(), Some("USQX91300888"));
    assert_eq!(releases[0].year, Some(2013));
}

#[tokio::test]
async fn candidates_report_the_studio_ceiling_honestly() {
    let src = source(fake(false));
    let release = src.resolve(&query()).await.unwrap().remove(0);
    let cands = src.candidates(&release).await.unwrap();
    assert_eq!(cands.len(), 1);
    let q = &cands[0].quality;
    assert!(q.lossless);
    assert_eq!(
        (q.container, q.bit_depth, q.sample_rate),
        (Container::Flac, Some(16), Some(44100))
    );
    assert!(matches!(
        &cands[0].locator,
        Locator::Qobuz { format_id: 6, .. }
    ));
    assert!(src.status().detail.unwrap().contains("нет подписки Studio"));
}

#[tokio::test]
async fn a_studio_account_gets_the_24_bit_candidate() {
    let src = source(fake(true));
    let release = src.resolve(&query()).await.unwrap().remove(0);
    let cands = src.candidates(&release).await.unwrap();
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].quality.bit_depth, Some(24));
    assert!(matches!(
        &cands[0].locator,
        Locator::Qobuz { format_id: 27, .. }
    ));
    assert_eq!(src.status().auth, AuthState::Ok);
}

#[tokio::test]
async fn rotated_keys_are_rescraped_once_and_reported() {
    let logins = Arc::new(AtomicUsize::new(0));
    let scrapes = Arc::new(AtomicUsize::new(0));
    let src = source(FakeQobuz {
        studio: true,
        logins: logins.clone(),
        scrapes: scrapes.clone(),
        fail_upto: 1,
        stream_base: "http://127.0.0.1:1".into(),
    });
    src.resolve(&query()).await.unwrap();
    assert_eq!(logins.load(Ordering::SeqCst), 2);
    assert_eq!(scrapes.load(Ordering::SeqCst), 2);
    assert!(
        src.status()
            .detail
            .unwrap()
            .contains("ключи протухли, обновлены")
    );
}

#[tokio::test]
async fn a_second_failure_after_rescraping_stays_expired_and_is_not_retried_forever() {
    let logins = Arc::new(AtomicUsize::new(0));
    let scrapes = Arc::new(AtomicUsize::new(0));
    let src = source(FakeQobuz {
        studio: true,
        logins: logins.clone(),
        scrapes: scrapes.clone(),
        fail_upto: usize::MAX,
        stream_base: "http://127.0.0.1:1".into(),
    });
    let first = src.resolve(&query()).await;
    assert!(first.is_err(), "both logins fail");
    assert_eq!(
        scrapes.load(Ordering::SeqCst),
        2,
        "one initial scrape plus one refresh"
    );
    assert_eq!(src.auth_state(), AuthState::Expired);

    let second = src.resolve(&query()).await;
    assert!(second.is_err());
    assert_eq!(
        scrapes.load(Ordering::SeqCst),
        2,
        "the cooldown must block a second re-scrape"
    );
    assert_eq!(
        logins.load(Ordering::SeqCst),
        3,
        "one attempt per call, never a loop"
    );
}

#[tokio::test]
async fn missing_credentials_disable_only_this_source() {
    let src = QobuzSource::new(Box::new(fake(true)), None);
    assert_eq!(src.id(), SourceId::Qobuz);
    assert!(src.capabilities().audio);
    assert!(src.capabilities().lossless);
    assert!(src.capabilities().needs_auth);
    assert_eq!(src.auth_state(), AuthState::Missing);
    assert!(src.status().detail.unwrap().contains("нет учётных данных"));
    assert!(src.resolve(&query()).await.is_err());
}

#[tokio::test]
async fn download_writes_the_streamed_bytes_to_dest() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let handle = std::thread::spawn(move || {
        let req = server.recv().unwrap();
        let bytes = std::fs::read(format!(
            "{}/tests/fixtures/probe/sine_44100_s16.flac",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        req.respond(tiny_http::Response::from_data(bytes)).unwrap();
    });
    let mut f = fake(true);
    f.stream_base = format!("http://127.0.0.1:{port}");
    let src = source(f);
    let release = src.resolve(&query()).await.unwrap().remove(0);
    let cand = src.candidates(&release).await.unwrap().remove(0);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("track.flac");
    src.download(&cand, &dest, &NoopSink).await.unwrap();
    assert!(dest.exists());
    assert!(std::fs::metadata(&dest).unwrap().len() > 0);
    handle.join().unwrap();
}
