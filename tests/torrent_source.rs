//! The Torrent source: its id, Prowlarr credentials section and Prowlarr search.
//!
//! Nothing here touches the real network: the search tests run against a
//! `tiny_http` mock bound to `127.0.0.1:0`, and the credential tests only read
//! `Credentials` values.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use maxfetch::auth::auth_status;
use maxfetch::config::{Credentials, ProwlarrCredentials};
use maxfetch::fetch::ProgressSink;
use maxfetch::model::{Container, Locator, SourceId};
use maxfetch::sources::torrent::{TorrentEngine, TorrentFetch, TorrentSource};
use maxfetch::sources::{AuthState, Query, Source};

#[test]
fn source_id_torrent_roundtrip() {
    assert_eq!(SourceId::Torrent.as_str(), "torrent");
    assert_eq!(SourceId::from_str("torrent"), Some(SourceId::Torrent));
}

#[test]
fn auth_state_torrent_missing() {
    let statuses = auth_status(&Credentials::default());
    let torrent = statuses
        .iter()
        .find(|status| status.id == SourceId::Torrent)
        .expect("the torrent source is listed");
    assert_eq!(torrent.auth, AuthState::Missing);

    // An empty section is not enough: both fields have to be filled.
    let empty = Credentials {
        prowlarr: Some(ProwlarrCredentials::default()),
        ..Credentials::default()
    };
    let statuses = auth_status(&empty);
    let torrent = statuses
        .iter()
        .find(|status| status.id == SourceId::Torrent)
        .expect("the torrent source is listed");
    assert_eq!(torrent.auth, AuthState::Missing);
}

#[test]
fn auth_state_torrent_ok() {
    let credentials = Credentials {
        prowlarr: Some(ProwlarrCredentials {
            url: "http://localhost:9696".into(),
            api_key: "secret".into(),
        }),
        ..Credentials::default()
    };
    let statuses = auth_status(&credentials);
    let torrent = statuses
        .iter()
        .find(|status| status.id == SourceId::Torrent)
        .expect("the torrent source is listed");
    assert_eq!(torrent.auth, AuthState::Ok);
}

#[test]
fn prowlarr_credentials_parse() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("credentials.toml"),
        "[prowlarr]\nurl = \"http://localhost:9696\"\napi_key = \"secret\"\n",
    )
    .unwrap();

    let credentials = Credentials::load_from(dir.path()).unwrap();
    let prowlarr = credentials.prowlarr.expect("the [prowlarr] section parses");
    assert_eq!(prowlarr.url, "http://localhost:9696");
    assert_eq!(prowlarr.api_key, "secret");
}

#[test]
fn auth_state_torrent_partial_credentials_missing() {
    // Ruling 4: a half-filled section cannot search, so it must not count as
    // configured in either the pure `auth_status` table or the source itself.
    for partial in [
        ProwlarrCredentials {
            url: "http://localhost:9696".into(),
            api_key: String::new(),
        },
        ProwlarrCredentials {
            url: String::new(),
            api_key: "secret".into(),
        },
    ] {
        let credentials = Credentials {
            prowlarr: Some(partial.clone()),
            ..Credentials::default()
        };
        let statuses = auth_status(&credentials);
        let torrent = statuses
            .iter()
            .find(|status| status.id == SourceId::Torrent)
            .expect("the torrent source is listed");
        assert_eq!(
            torrent.auth,
            AuthState::Missing,
            "partial credentials {partial:?} must not count as configured"
        );

        let source = source_for(Some(partial.clone()));
        assert_eq!(source.auth_state(), AuthState::Missing);
        assert!(
            source.detail().unwrap().contains("[prowlarr]"),
            "the diagnosis must point at the credentials section"
        );
    }
}

// --- Prowlarr search -------------------------------------------------------

const HASH_FLAC: &str = "0123456789abcdef0123456789abcdef01234567";
const HASH_MP3: &str = "89abcdef0123456789abcdef0123456789abcdef";
const HASH_DEAD: &str = "fedcba9876543210fedcba9876543210fedcba98";

/// Three records: FLAC with one seeder, MP3 320 with an unknown seeder count
/// (`null`), and a dead FLAC (`seeders: 0`) that has to be filtered out.
fn fixture() -> String {
    format!(
        r#"[
  {{
    "title": "Daft Punk - Get Lucky (FLAC)",
    "size": 52428800,
    "indexer": "RuTracker",
    "infoHash": "{HASH_FLAC}",
    "seeders": 1,
    "protocol": "torrent",
    "downloadUrl": "http://127.0.0.1:1/api/v1/search/download/1",
    "magnetUrl": "magnet:?xt=urn:btih:{HASH_FLAC}"
  }},
  {{
    "title": "Daft Punk - Get Lucky (MP3 320)",
    "size": 10485760,
    "indexer": "1337x",
    "infoHash": "{HASH_MP3}",
    "seeders": null,
    "protocol": "torrent",
    "downloadUrl": null,
    "magnetUrl": "magnet:?xt=urn:btih:{HASH_MP3}"
  }},
  {{
    "title": "Daft Punk - Get Lucky (FLAC) [dead]",
    "size": 52428800,
    "indexer": "RuTracker",
    "infoHash": "{HASH_DEAD}",
    "seeders": 0,
    "protocol": "torrent",
    "downloadUrl": null,
    "magnetUrl": "magnet:?xt=urn:btih:{HASH_DEAD}"
  }}
]"#
    )
}

#[derive(Clone, Debug)]
struct Recorded {
    url: String,
    api_key: Option<String>,
}

/// A `tiny_http` mock of the Prowlarr search endpoint.
///
/// It answers every request with the same canned body and records the request
/// line and `X-Api-Key`, so a test can prove the query string and the header.
struct MockProwlarr {
    server: Arc<tiny_http::Server>,
    port: u16,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl MockProwlarr {
    fn new(status: u16, body: String) -> MockProwlarr {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let port = server.server_addr().to_ip().unwrap().port();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let worker = Arc::clone(&server);
        let log = Arc::clone(&recorded);
        let handle = std::thread::spawn(move || {
            // `recv_timeout` keeps the loop responsive to `unblock()` in `Drop`.
            while let Ok(Some(request)) = worker.recv_timeout(Duration::from_millis(200)) {
                let api_key = request
                    .headers()
                    .iter()
                    .find(|header| header.field.equiv("X-Api-Key"))
                    .map(|header| header.value.as_str().to_string());
                log.lock().unwrap().push(Recorded {
                    url: request.url().to_string(),
                    api_key,
                });
                let response = tiny_http::Response::from_string(body.clone())
                    .with_status_code(status)
                    .with_header(
                        tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            &b"application/json"[..],
                        )
                        .unwrap(),
                    );
                let _ = request.respond(response);
            }
        });
        MockProwlarr {
            server,
            port,
            recorded,
            worker: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn requests(&self) -> Vec<Recorded> {
        self.recorded.lock().unwrap().clone()
    }
}

impl Drop for MockProwlarr {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// The engine is only declared in Task 2; the search tests never download.
struct StubEngine;

#[async_trait]
impl TorrentEngine for StubEngine {
    async fn download_audio(
        &self,
        _fetch: &TorrentFetch,
        _sink: &dyn ProgressSink,
    ) -> anyhow::Result<u64> {
        anyhow::bail!("движок не должен вызываться в тестах поиска")
    }
}

fn source_for(creds: Option<ProwlarrCredentials>) -> TorrentSource {
    TorrentSource::new(creds.as_ref(), Arc::new(StubEngine), 5)
}

fn text_query(text: &str) -> Query {
    Query {
        text: Some(text.to_string()),
        ..Query::default()
    }
}

#[tokio::test]
async fn search_maps_prowlarr_results() {
    let server = MockProwlarr::new(200, fixture());
    let creds = ProwlarrCredentials {
        url: server.url(),
        api_key: "secret".into(),
    };
    let source = source_for(Some(creds.clone()));

    let releases = source
        .search(&text_query("Daft Punk Get Lucky"))
        .await
        .expect("the mock answers with a JSON array");

    // The dead release (seeders == 0) is gone; the null-seeders one stays.
    assert_eq!(releases.len(), 2, "seeders == 0 must be filtered out");
    assert_eq!(releases[0].source, SourceId::Torrent);
    assert_eq!(releases[0].artist, "Daft Punk");
    assert_eq!(releases[0].title, "Get Lucky (FLAC)");
    assert_eq!(releases[0].source_item_id, HASH_FLAC);
    assert_eq!(releases[1].source_item_id, HASH_MP3);

    let requests = server.requests();
    assert!(
        requests[0].url.starts_with("/api/v1/search?query="),
        "unexpected request line: {}",
        requests[0].url
    );
    assert!(
        requests[0].url.contains("type=music"),
        "the search must be limited to music: {}",
        requests[0].url
    );
    assert_eq!(requests[0].api_key.as_deref(), Some("secret"));

    let flac = source.candidates(&releases[0]).await.unwrap();
    assert_eq!(flac.len(), 1);
    assert!(flac[0].quality.lossless);
    assert_eq!(flac[0].quality.container, Container::Flac);
    assert_eq!(flac[0].quality.bit_depth, Some(16));
    assert_eq!(flac[0].quality.sample_rate, Some(44_100));
    assert_eq!(flac[0].size_bytes, Some(52_428_800));
    match &flac[0].locator {
        Locator::Prowlarr {
            info_hash,
            seeders,
            indexer,
            download_url,
        } => {
            assert_eq!(info_hash, HASH_FLAC);
            assert_eq!(*seeders, Some(1));
            assert_eq!(indexer, "RuTracker");
            assert_eq!(
                download_url.as_deref(),
                Some("http://127.0.0.1:1/api/v1/search/download/1")
            );
        }
        other => panic!("expected a Prowlarr locator, got {other:?}"),
    }

    let mp3 = source.candidates(&releases[1]).await.unwrap();
    assert_eq!(mp3.len(), 1);
    assert!(!mp3[0].quality.lossless);
    assert_eq!(mp3[0].quality.bitrate_kbps, Some(320));
    assert_eq!(mp3[0].size_bytes, Some(10_485_760));
    match &mp3[0].locator {
        Locator::Prowlarr {
            info_hash, seeders, ..
        } => {
            assert_eq!(info_hash, HASH_MP3);
            assert_eq!(*seeders, None, "an unknown seeder count is kept as None");
        }
        other => panic!("expected a Prowlarr locator, got {other:?}"),
    }
}

#[tokio::test]
async fn search_401_russian_error() {
    let server = MockProwlarr::new(401, r#"{"error":"Unauthorized"}"#.to_string());
    let creds = ProwlarrCredentials {
        url: server.url(),
        api_key: "wrong".into(),
    };
    let source = source_for(Some(creds.clone()));

    let error = source
        .search(&text_query("Daft Punk"))
        .await
        .expect_err("a rejected key must be an error, not an empty answer");
    let message = error.to_string().to_lowercase();
    assert!(
        message.contains("ключ") || message.contains("авториза"),
        "the error must name the key/authorisation problem: {message}"
    );
}

#[tokio::test]
async fn search_connection_refused() {
    // Port 9 (discard) is closed on the test host: the request must fail fast
    // instead of hanging on the default client timeout.
    let creds = ProwlarrCredentials {
        url: "http://127.0.0.1:9".into(),
        api_key: "secret".into(),
    };
    let source = source_for(Some(creds.clone()));

    let started = Instant::now();
    let error = source
        .search(&text_query("Daft Punk"))
        .await
        .expect_err("an unreachable Prowlarr must be an error");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the failure took {:?}, which is not a fast failure",
        started.elapsed()
    );
    assert!(
        error.to_string().to_lowercase().contains("недоступ"),
        "the error must say the service is unreachable: {error}"
    );
}

#[tokio::test]
async fn candidates_cross_source() {
    let server = MockProwlarr::new(200, fixture());
    let creds = ProwlarrCredentials {
        url: server.url(),
        api_key: "secret".into(),
    };
    let source = source_for(Some(creds.clone()));

    // A release found on another source: Prowlarr is a cross-source fallback,
    // so every torrent candidate is offered, not only an info-hash match.
    let release = maxfetch::model::Release {
        title: "Get Lucky".into(),
        artist: "Daft Punk".into(),
        album: None,
        track_no: None,
        duration_sec: None,
        isrc: None,
        year: None,
        source: SourceId::SoundCloud,
        source_item_id: "sc-123".into(),
    };

    let candidates = source.candidates(&release).await.unwrap();
    assert_eq!(candidates.len(), 2);
    for candidate in &candidates {
        assert_eq!(candidate.source, SourceId::Torrent);
    }
    let hashes: Vec<String> = candidates
        .iter()
        .map(|candidate| match &candidate.locator {
            Locator::Prowlarr { info_hash, .. } => info_hash.clone(),
            other => panic!("expected a Prowlarr locator, got {other:?}"),
        })
        .collect();
    assert_eq!(hashes, vec![HASH_FLAC.to_string(), HASH_MP3.to_string()]);

    let requests = server.requests();
    assert!(
        requests[0].url.contains("Daft") && requests[0].url.contains("Lucky"),
        "the search must use artist and title: {}",
        requests[0].url
    );
}

#[tokio::test]
async fn candidates_torrent_release_info_hash_match() {
    let server = MockProwlarr::new(200, fixture());
    let creds = ProwlarrCredentials {
        url: server.url(),
        api_key: "secret".into(),
    };
    let source = source_for(Some(creds.clone()));

    let releases = source
        .search(&text_query("Daft Punk Get Lucky"))
        .await
        .unwrap();
    let mp3 = releases
        .iter()
        .find(|release| release.source_item_id == HASH_MP3)
        .expect("the MP3 release survived the filters");

    // A torrent release only accepts its own info hash.
    let candidates = source.candidates(mp3).await.unwrap();
    assert_eq!(candidates.len(), 1);
    match &candidates[0].locator {
        Locator::Prowlarr { info_hash, .. } => assert_eq!(info_hash, HASH_MP3),
        other => panic!("expected a Prowlarr locator, got {other:?}"),
    }
    assert!(!candidates[0].quality.lossless);

    // An info hash the mock does not return is an empty list, never an error.
    let vanished = maxfetch::model::Release {
        source_item_id: HASH_DEAD.into(),
        ..mp3.clone()
    };
    assert!(source.candidates(&vanished).await.unwrap().is_empty());
}
