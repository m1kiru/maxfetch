//! The Torrent source: its id, Prowlarr credentials section and Prowlarr search.
//!
//! Nothing here touches the real network: the search tests run against a
//! `tiny_http` mock bound to `127.0.0.1:0`, and the credential tests only read
//! `Credentials` values.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use maxfetch::auth::auth_status;
use maxfetch::config::{Config, Credentials, DownloadConfig, ProwlarrCredentials};
use maxfetch::fetch::ProgressSink;
use maxfetch::model::{Candidate, Container, Locator, Release, SourceId};
use maxfetch::sources::torrent::{
    TorrentEngine, TorrentFetch, TorrentPhase, TorrentSource, build_magnet, choose_file,
    fetch_torrent_bytes, info_hash_matches, magnet_link, normalize_title, prowlarr_ping,
    stalled_transfer_reason,
};
use maxfetch::sources::{AuthState, Query, Source, enabled_in, registry, skip_reason};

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
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl MockProwlarr {
    fn new(status: u16, body: String) -> MockProwlarr {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let port = server.server_addr().to_ip().unwrap().port();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = Arc::clone(&server);
        let log = Arc::clone(&recorded);
        let halt = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            // `recv_timeout` keeps the loop responsive to the shutdown flag in
            // `Drop`. An idle tick (`Ok(None)`) or a recoverable accept error
            // (`Err`) must not end the worker: it keeps waiting for the next
            // request until the test tears the mock down.
            while !halt.load(Ordering::SeqCst) {
                let request = match worker.recv_timeout(Duration::from_millis(200)) {
                    Ok(Some(request)) => request,
                    Ok(None) | Err(_) => continue,
                };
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
            stop,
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
        // The flag is what actually ends the loop; `unblock()` only wakes the
        // worker out of its `recv_timeout` wait so the join is immediate.
        self.stop.store(true, Ordering::SeqCst);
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
    TorrentSource::new(
        creds.as_ref(),
        Arc::new(StubEngine),
        DownloadConfig {
            timeout_sec: 5,
            ..DownloadConfig::default()
        },
    )
}

#[test]
fn metadata_timeout_comes_from_the_download_config() {
    let download = DownloadConfig {
        metadata_timeout_sec: 7,
        ..DownloadConfig::default()
    };
    let source = TorrentSource::new(None, Arc::new(StubEngine), download);
    assert_eq!(source.metadata_timeout_sec(), 7);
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
            magnet_url,
        } => {
            assert_eq!(info_hash, HASH_FLAC);
            assert_eq!(*seeders, Some(1));
            assert_eq!(indexer, "RuTracker");
            assert_eq!(
                download_url.as_deref(),
                Some("http://127.0.0.1:1/api/v1/search/download/1")
            );
            assert_eq!(
                magnet_url.as_deref(),
                Some(format!("magnet:?xt=urn:btih:{HASH_FLAC}").as_str()),
                "the indexer magnet reaches the locator"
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
    let release = Release {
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
    let vanished = Release {
        source_item_id: HASH_DEAD.into(),
        ..mp3.clone()
    };
    assert!(source.candidates(&vanished).await.unwrap().is_empty());
}

// --- Ruling 6: protocol filter and null records -----------------------------

#[tokio::test]
async fn search_filters_non_torrent_protocol() {
    let body = format!(
        r#"[
  {{
    "title": "Daft Punk - Get Lucky (FLAC)",
    "size": 52428800,
    "indexer": "UsenetIndexer",
    "infoHash": "{HASH_FLAC}",
    "seeders": 10,
    "protocol": "usenet",
    "downloadUrl": null
  }},
  {{
    "title": "Daft Punk - Get Lucky (MP3 320)",
    "size": 10485760,
    "indexer": "1337x",
    "infoHash": "{HASH_MP3}",
    "seeders": 10,
    "protocol": "torrent",
    "downloadUrl": null
  }}
]"#
    );
    let server = MockProwlarr::new(200, body);
    let creds = ProwlarrCredentials {
        url: server.url(),
        api_key: "secret".into(),
    };
    let source = source_for(Some(creds));

    let releases = source
        .search(&text_query("Daft Punk Get Lucky"))
        .await
        .unwrap();

    assert_eq!(releases.len(), 1, "a usenet record is not a torrent result");
    assert_eq!(releases[0].source_item_id, HASH_MP3);
}

#[tokio::test]
async fn search_skips_null_title_and_size() {
    // Prowlarr may send `null` for either field; a single such record must not
    // poison the whole answer.
    let body = format!(
        r#"[
  {{
    "title": null,
    "size": 52428800,
    "indexer": "RuTracker",
    "infoHash": "{HASH_FLAC}",
    "seeders": 3,
    "protocol": "torrent",
    "downloadUrl": null
  }},
  {{
    "title": "Daft Punk - Get Lucky (FLAC)",
    "size": null,
    "indexer": "RuTracker",
    "infoHash": "{HASH_DEAD}",
    "seeders": 3,
    "protocol": "torrent",
    "downloadUrl": null
  }},
  {{
    "title": "Daft Punk - Get Lucky (MP3 320)",
    "size": 10485760,
    "indexer": "1337x",
    "infoHash": "{HASH_MP3}",
    "seeders": 3,
    "protocol": "torrent",
    "downloadUrl": null
  }}
]"#
    );
    let server = MockProwlarr::new(200, body);
    let creds = ProwlarrCredentials {
        url: server.url(),
        api_key: "secret".into(),
    };
    let source = source_for(Some(creds));

    let releases = source
        .search(&text_query("Daft Punk Get Lucky"))
        .await
        .expect("a null field must not fail the whole answer");

    assert_eq!(
        releases.len(),
        1,
        "records with a null title or size are skipped"
    );
    assert_eq!(releases[0].source_item_id, HASH_MP3);
}

// --- Locator magnet filter -------------------------------------------------

#[tokio::test]
async fn candidates_drop_a_non_magnet_magnet_url() {
    // Some indexers put the proxy URL into `magnetUrl` by mistake. Copying an
    // http(s) link into `magnet_url` would make `magnet_link` think it has a
    // usable magnet, so the field stays `None` and `build_magnet` takes over.
    let body = format!(
        r#"[{{
    "title": "Daft Punk - Get Lucky (FLAC)",
    "size": 52428800,
    "indexer": "RuTracker",
    "infoHash": "{HASH_FLAC}",
    "seeders": 4,
    "protocol": "torrent",
    "downloadUrl": "http://127.0.0.1:1/api/v1/search/download/1",
    "magnetUrl": "http://127.0.0.1:1/api/v1/search/download/1"
  }}]"#
    );
    let server = MockProwlarr::new(200, body);
    let creds = ProwlarrCredentials {
        url: server.url(),
        api_key: "secret".into(),
    };
    let source = source_for(Some(creds));

    let releases = source
        .search(&text_query("Daft Punk Get Lucky"))
        .await
        .unwrap();
    assert_eq!(releases.len(), 1);
    let candidates = source.candidates(&releases[0]).await.unwrap();
    assert_eq!(candidates.len(), 1);
    match &candidates[0].locator {
        Locator::Prowlarr {
            download_url,
            magnet_url,
            ..
        } => {
            assert_eq!(
                download_url.as_deref(),
                Some("http://127.0.0.1:1/api/v1/search/download/1"),
                "the http download link still reaches the locator"
            );
            assert_eq!(
                magnet_url.as_deref(),
                None,
                "a non-magnet magnetUrl must not be copied into magnet_url"
            );
        }
        other => panic!("expected a Prowlarr locator, got {other:?}"),
    }
}

// --- Download through TorrentEngine ----------------------------------------

const DOWNLOAD_URL: &str = "http://127.0.0.1:9696/api/v1/search/download/1";

/// A scripted engine: writes `bytes` atomically, replays the configured
/// progress events, or fails with `error` before touching the disk.
struct FakeEngine {
    bytes: Vec<u8>,
    progress: Vec<(u64, Option<u64>)>,
    error: Option<String>,
    seen: Mutex<Option<TorrentFetch>>,
}

impl FakeEngine {
    fn new(bytes: &[u8], progress: &[(u64, Option<u64>)]) -> FakeEngine {
        FakeEngine {
            bytes: bytes.to_vec(),
            progress: progress.to_vec(),
            error: None,
            seen: Mutex::new(None),
        }
    }

    fn failing(message: &str) -> FakeEngine {
        FakeEngine {
            bytes: Vec::new(),
            progress: Vec::new(),
            error: Some(message.to_string()),
            seen: Mutex::new(None),
        }
    }

    fn seen(&self) -> Option<TorrentFetch> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl TorrentEngine for FakeEngine {
    async fn download_audio(
        &self,
        fetch: &TorrentFetch,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<u64> {
        *self.seen.lock().unwrap() = Some(fetch.clone());
        if let Some(message) = &self.error {
            anyhow::bail!("{message}");
        }
        let part = fetch.dest.with_extension("part");
        if let Some(parent) = fetch.dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&part, &self.bytes)?;
        for (transferred, total) in &self.progress {
            sink.on_progress(*transferred, *total);
        }
        std::fs::rename(&part, &fetch.dest)?;
        Ok(self.bytes.len() as u64)
    }
}

#[derive(Default)]
struct RecordingSink {
    progress: Mutex<Vec<(u64, Option<u64>)>>,
    finished: Mutex<Vec<u64>>,
}

impl ProgressSink for RecordingSink {
    fn on_progress(&self, transferred: u64, total: Option<u64>) {
        self.progress.lock().unwrap().push((transferred, total));
    }

    fn on_finished(&self, transferred: u64) {
        self.finished.lock().unwrap().push(transferred);
    }
}

fn torrent_candidate() -> Candidate {
    Candidate {
        source: SourceId::Torrent,
        release: Release {
            title: "Get Lucky (FLAC)".into(),
            artist: "Daft Punk".into(),
            album: None,
            track_no: None,
            duration_sec: None,
            isrc: None,
            year: None,
            source: SourceId::Torrent,
            source_item_id: HASH_FLAC.into(),
        },
        quality: maxfetch::sources::torrent::quality_from_title("Get Lucky (FLAC)"),
        size_bytes: Some(52_428_800),
        locator: Locator::Prowlarr {
            info_hash: HASH_FLAC.into(),
            seeders: Some(1),
            indexer: "RuTracker".into(),
            download_url: Some(DOWNLOAD_URL.into()),
            magnet_url: None,
        },
    }
}

fn source_with(engine: Arc<dyn TorrentEngine>) -> TorrentSource {
    let creds = ProwlarrCredentials {
        url: "http://127.0.0.1:9696".into(),
        api_key: "secret".into(),
    };
    TorrentSource::new(
        Some(&creds),
        engine,
        DownloadConfig {
            timeout_sec: 7,
            ..DownloadConfig::default()
        },
    )
}

/// A configured source over a panic-on-call engine: enough to build a fetch.
#[tokio::test]
async fn download_carries_the_indexer_magnet() {
    // A private indexer's magnet carries its passkey, so the locator has to
    // keep it and the fetch has to hand it to the engine.
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("track.flac");
    let bytes = b"fLaC-fake-audio-payload";
    let given = format!("magnet:?xt=urn:btih:{HASH_FLAC}&tr=http%3A%2F%2Fprivate");

    let mut candidate = torrent_candidate();
    if let Locator::Prowlarr { magnet_url, .. } = &mut candidate.locator {
        *magnet_url = Some(given.clone());
    }
    let engine = Arc::new(FakeEngine::new(
        bytes,
        &[(bytes.len() as u64, Some(bytes.len() as u64))],
    ));
    let source = source_with(engine.clone());
    source
        .download(&candidate, &dest, &RecordingSink::default())
        .await
        .unwrap();
    assert_eq!(
        engine.seen().unwrap().magnet_url.as_deref(),
        Some(given.as_str())
    );

    // A locator without the field leaves the engine to build its own magnet.
    let (dest2, engine2) = (
        dir.path().join("second.flac"),
        Arc::new(FakeEngine::new(bytes, &[])),
    );
    let source = source_with(engine2.clone());
    source
        .download(&torrent_candidate(), &dest2, &RecordingSink::default())
        .await
        .unwrap();
    assert_eq!(engine2.seen().unwrap().magnet_url, None);
}

#[tokio::test]
async fn download_copies_and_renames() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("track.flac");
    let bytes = b"fLaC-fake-audio-payload";
    let total = bytes.len() as u64;
    let engine = Arc::new(FakeEngine::new(
        bytes,
        &[(6, Some(total)), (total, Some(total))],
    ));
    let source = source_with(engine.clone());
    let sink = RecordingSink::default();

    source
        .download(&torrent_candidate(), &dest, &sink)
        .await
        .expect("the fake engine writes the file");

    assert_eq!(std::fs::read(&dest).unwrap(), bytes);
    assert!(
        !dest.with_extension("part").exists(),
        "the engine must rename its .part into place"
    );
    assert!(
        sink.progress.lock().unwrap().len() >= 2,
        "at least two progress events are forwarded"
    );
    assert_eq!(*sink.finished.lock().unwrap(), vec![total]);

    let fetch = engine.seen().expect("the engine was called");
    assert_eq!(fetch.info_hash, HASH_FLAC);
    assert_eq!(fetch.download_url.as_deref(), Some(DOWNLOAD_URL));
    assert_eq!(fetch.api_key, "secret");
    assert_eq!(fetch.title, "Get Lucky (FLAC)");
    assert_eq!(fetch.dest, dest);
    assert_eq!(fetch.timeout_sec, 7);
}

#[tokio::test]
async fn download_engine_timeout_error() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("track.flac");
    let message = "не удалось скачать торрент за 60 с";
    let source = source_with(Arc::new(FakeEngine::failing(message)));
    let sink = RecordingSink::default();

    let error = source
        .download(&torrent_candidate(), &dest, &sink)
        .await
        .expect_err("an engine timeout must surface as an error");

    assert_eq!(error.to_string(), message, "the engine text is propagated");
    assert!(
        !dest.exists(),
        "a failed transfer leaves no destination file"
    );
    assert!(sink.finished.lock().unwrap().is_empty());
}

#[tokio::test]
async fn download_no_audio_error() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("track.flac");
    let message = "в торренте нет аудиофайла";
    let source = source_with(Arc::new(FakeEngine::failing(message)));
    let sink = RecordingSink::default();

    let error = source
        .download(&torrent_candidate(), &dest, &sink)
        .await
        .expect_err("a torrent without audio must be an error");

    assert_eq!(error.to_string(), message);
    assert!(!dest.exists());
    assert!(sink.finished.lock().unwrap().is_empty());
}

#[tokio::test]
async fn download_overwrites_stale_part() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("track.flac");
    let stale = dest.with_extension("part");
    std::fs::write(&stale, b"stale garbage from a previous attempt").unwrap();

    let bytes = b"fresh-audio-payload";
    let engine = Arc::new(FakeEngine::new(
        bytes,
        &[(bytes.len() as u64, Some(bytes.len() as u64))],
    ));
    let source = source_with(engine);
    let sink = RecordingSink::default();

    source
        .download(&torrent_candidate(), &dest, &sink)
        .await
        .expect("a stale .part must not block the transfer");

    assert_eq!(std::fs::read(&dest).unwrap(), bytes);
    assert!(!stale.exists(), "the stale .part is replaced and renamed");
}

// --- RqbitEngine helpers (no network) --------------------------------------

#[test]
fn build_magnet_from_info_hash() {
    let magnet = build_magnet(HASH_FLAC);
    assert!(
        magnet.starts_with(&format!("magnet:?xt=urn:btih:{HASH_FLAC}&tr=")),
        "the info hash comes first, then the trackers: {magnet}"
    );
    // A DHT-disabled private tracker only resolves when the magnet names a
    // tracker, so the three public ones travel with every built link.
    for tracker in [
        "tracker.opentrackr.org",
        "open.demonii.com",
        "exodus.desync.com",
    ] {
        assert!(magnet.contains(tracker), "missing {tracker} in {magnet}");
    }
    assert_eq!(magnet.matches("&tr=").count(), 3);
}

#[test]
fn magnet_link_prefers_the_indexer_magnet() {
    // Prowlarr's own magnet carries the indexer passkey, so it wins whenever
    // it is a magnet at all.
    let given = format!("magnet:?xt=urn:btih:{HASH_FLAC}&tr=http%3A%2F%2Fprivate");
    assert_eq!(magnet_link(HASH_FLAC, Some(&given)), given);

    // A non-magnet value (a plain download URL) is ignored.
    assert_eq!(
        magnet_link(HASH_FLAC, Some("http://127.0.0.1:1/download/1")),
        build_magnet(HASH_FLAC)
    );
    assert_eq!(magnet_link(HASH_FLAC, None), build_magnet(HASH_FLAC));
}

#[test]
fn info_hash_matches_ignores_case_and_space() {
    // Prowlarr reports the hash in whatever case the indexer used, and a
    // pasted value may carry surrounding whitespace; both are the same torrent.
    let upper = HASH_FLAC.to_uppercase();
    assert!(info_hash_matches(HASH_FLAC, &upper));
    assert!(info_hash_matches(&format!("  {HASH_FLAC}  "), &upper));
    assert!(info_hash_matches(
        &format!("\t{upper}\n"),
        &format!(" {HASH_FLAC} ")
    ));
}

#[test]
fn info_hash_matches_rejects_different_or_empty() {
    // A different release is a different hash, so the audio must not be pulled.
    assert!(!info_hash_matches(HASH_FLAC, HASH_DEAD));
    // An absent hash cannot be verified, on either side.
    assert!(!info_hash_matches("", HASH_FLAC));
    assert!(!info_hash_matches(HASH_FLAC, ""));
    assert!(!info_hash_matches("", ""));
    assert!(!info_hash_matches("   ", "   "));
}

const FLAC_SMALL: u64 = 1_000;
const FLAC_BIG: u64 = 9_000;
const MP3_SMALL: u64 = 100;
const MP3_BIG: u64 = 900;

#[test]
fn choose_file_prefers_lossless_name_match() {
    // A lossy file matches the title and is bigger than nothing; the lossless
    // name match still wins, and the biggest non-matching lossless loses too.
    let files = vec![
        ("Album/Get Lucky.flac".to_string(), FLAC_SMALL),
        ("Album/Other Big.flac".to_string(), FLAC_BIG),
        ("Album/Get Lucky.mp3".to_string(), MP3_SMALL),
    ];
    assert_eq!(choose_file(&files, "Get Lucky"), Some(0));
}

#[test]
fn choose_file_falls_back_to_biggest_lossless() {
    let files = vec![
        ("Album/One.flac".to_string(), FLAC_SMALL),
        ("Album/Two.flac".to_string(), FLAC_BIG),
        ("Album/Get Lucky.mp3".to_string(), MP3_BIG),
    ];
    assert_eq!(
        choose_file(&files, "Get Lucky"),
        Some(1),
        "without a lossless name match the biggest lossless file wins"
    );
}

#[test]
fn choose_file_lossy_name_match_before_biggest_lossy() {
    let files = vec![
        ("Album/Get Lucky.mp3".to_string(), MP3_SMALL),
        ("Album/Other.mp3".to_string(), MP3_BIG),
    ];
    assert_eq!(choose_file(&files, "Get Lucky"), Some(0));
}

#[test]
fn choose_file_falls_back_to_biggest_lossy() {
    let files = vec![
        ("Album/One.mp3".to_string(), MP3_SMALL),
        ("Album/Two.mp3".to_string(), MP3_BIG),
    ];
    assert_eq!(choose_file(&files, "Get Lucky"), Some(1));
}

#[test]
fn choose_file_matches_the_title_inside_its_tags() {
    // The release title carries tags; the file inside the torrent does not.
    // Only normalisation makes them meet.
    let files = vec![
        ("Album/Get Lucky.flac".to_string(), FLAC_SMALL),
        ("Album/Another Track.flac".to_string(), FLAC_BIG),
    ];
    assert_eq!(
        choose_file(&files, "Get Lucky (FLAC) [24bit/96kHz]"),
        Some(0)
    );
}

#[test]
fn choose_file_matches_a_title_with_glued_quality_tokens() {
    // A scene title glues the quality tokens together with slashes; they never
    // identify the track, so they must not survive normalisation and kill the
    // name match (which would silently pick the biggest file instead).
    let files = vec![
        ("Album/Get Lucky.flac".to_string(), FLAC_SMALL),
        ("Album/Another Track.flac".to_string(), FLAC_BIG),
    ];
    assert_eq!(choose_file(&files, "Get Lucky FLAC/24bit"), Some(0));
}

#[test]
fn choose_file_matches_a_plain_file_name() {
    // A plain `lucky.flac` carries no glued token, so its stem must survive:
    // only every-piece-is-a-token words are dropped.
    let files = vec![
        ("Album/Lucky.flac".to_string(), FLAC_SMALL),
        ("Album/Other.flac".to_string(), FLAC_BIG),
    ];
    assert_eq!(choose_file(&files, "Lucky"), Some(0));
}

#[test]
fn choose_file_ignores_quality_tokens_and_brackets_in_names() {
    let files = vec![
        (
            "Album/Get Lucky [Official Video] (Remastered).flac".to_string(),
            FLAC_SMALL,
        ),
        ("Album/Other Lossless 320kbps.flac".to_string(), FLAC_BIG),
    ];
    assert_eq!(choose_file(&files, "Get Lucky"), Some(0));
}

#[test]
fn choose_file_normalises_case_on_both_sides() {
    let files = vec![("ALBUM/GET LUCKY.FLAC".to_string(), FLAC_SMALL)];
    assert_eq!(choose_file(&files, "get lucky (hires)"), Some(0));
}

#[test]
fn normalize_title_strips_tags_and_quality_tokens() {
    assert_eq!(
        normalize_title("Daft Punk - Get Lucky (FLAC) [Official Video]"),
        "daft punk - get lucky"
    );
    assert_eq!(
        normalize_title(
            "Get Lucky FLAC 24bit 96khz 192khz 320kbps mp3 lossless hires remaster remastered"
        ),
        "get lucky"
    );
    assert_eq!(normalize_title("  Get   Lucky  "), "get lucky");
}

#[test]
fn normalize_title_drops_words_made_only_of_quality_tokens() {
    // Slash/pipe/comma-glued quality tags are one whitespace-delimited word;
    // they are dropped when every piece is a known token.
    assert_eq!(normalize_title("Get Lucky 24bit/96khz"), "get lucky");
    assert_eq!(normalize_title("Get Lucky FLAC/24bit"), "get lucky");
    assert_eq!(normalize_title("Get Lucky flac|320kbps"), "get lucky");
    assert_eq!(normalize_title("Get Lucky flac,mp3"), "get lucky");
    // An ordinary name is not a token, even with its extension attached.
    assert_eq!(normalize_title("lucky.flac"), "lucky.flac");
    assert_eq!(normalize_title("Get Lucky.flac"), "get lucky.flac");
}

#[test]
fn normalize_title_drops_compact_quality_tags_without_brackets() {
    // Sample rates and depths are not all enumerated, so any `<number><unit>`
    // piece is noise wherever it appears.
    assert_eq!(
        normalize_title("Track Name 24bit 96khz"),
        "track name",
        "bare bit depth and sample rate must not survive"
    );
    assert_eq!(
        normalize_title("Get Lucky 48khz 44100hz 88.2khz 16bit"),
        "get lucky"
    );
    // A number without a unit still belongs to the name.
    assert_eq!(normalize_title("Track 24 96"), "track 24 96");
}

#[test]
fn choose_file_none_without_audio() {
    let files = vec![
        ("Album/cover.jpg".to_string(), MP3_BIG),
        ("Album/notes.txt".to_string(), MP3_SMALL),
    ];
    assert_eq!(choose_file(&files, "Get Lucky"), None);
}

#[tokio::test]
async fn fetch_torrent_bytes_sends_api_key() {
    // The mock answers with the body as-is; `.torrent` payloads are binary, so
    // the helper must hand back bytes, not parsed JSON.
    let body = "d8:announce4:http4:infod4:name8:track.flacee";
    let server = MockProwlarr::new(200, body.to_string());
    let url = format!("{}/api/v1/search/download/1", server.url());

    let bytes = fetch_torrent_bytes(&url, "secret", 5)
        .await
        .expect("a 200 answer yields the torrent bytes");

    assert_eq!(bytes, body.as_bytes());
    let requests = server.requests();
    assert_eq!(
        requests[0].api_key.as_deref(),
        Some("secret"),
        "the Prowlarr proxy needs the API key"
    );
}

#[tokio::test]
async fn fetch_torrent_bytes_401_is_an_error() {
    let server = MockProwlarr::new(401, r#"{"error":"Unauthorized"}"#.to_string());
    let url = format!("{}/api/v1/search/download/1", server.url());

    let error = fetch_torrent_bytes(&url, "wrong", 5)
        .await
        .expect_err("a rejected key must be an error");

    let message = error.to_string().to_lowercase();
    assert!(
        message.contains("ключ") || message.contains("авториза"),
        "the error must name the key/authorisation problem: {message}"
    );
}

#[tokio::test]
async fn prowlarr_ping_ok() {
    let server = MockProwlarr::new(200, "[]".to_string());
    let line = prowlarr_ping(&server.url(), "secret").await;
    assert!(
        line.contains("доступен"),
        "a 200 answer must report the service is available: {line}"
    );
    let requests = server.requests();
    assert!(
        requests[0].url.starts_with("/api/v1/indexer"),
        "the ping must hit the indexer listing: {}",
        requests[0].url
    );
    assert_eq!(requests[0].api_key.as_deref(), Some("secret"));
}

#[tokio::test]
async fn prowlarr_ping_rejects_the_key() {
    let server = MockProwlarr::new(401, r#"{"error":"Unauthorized"}"#.to_string());
    let line = prowlarr_ping(&server.url(), "wrong").await;
    assert!(
        line.contains("ключ"),
        "a 401 must name the API key problem: {line}"
    );

    let forbidden = MockProwlarr::new(403, "{}".to_string());
    let line = prowlarr_ping(&forbidden.url(), "wrong").await;
    assert!(
        line.contains("ключ"),
        "a 403 must name the API key problem: {line}"
    );
}

#[tokio::test]
async fn prowlarr_ping_unreachable() {
    let line = prowlarr_ping("http://127.0.0.1:9", "secret").await;
    assert!(
        line.contains("недоступен"),
        "a refused connection must say the service is unreachable: {line}"
    );
}

// --- CLI auth status line ------------------------------------------------

#[tokio::test]
async fn auth_status_pings_prowlarr_when_configured() {
    let server = MockProwlarr::new(200, "[]".to_string());
    let credentials = Credentials {
        prowlarr: Some(ProwlarrCredentials {
            url: server.url(),
            api_key: "secret".into(),
        }),
        ..Credentials::default()
    };

    let line = maxfetch::auth::prowlarr_status_line(&credentials)
        .await
        .expect("configured Prowlarr credentials produce a status line");
    assert!(
        line.contains("доступен"),
        "the status line must carry the ping result: {line}"
    );
    assert_eq!(
        server.requests()[0].api_key.as_deref(),
        Some("secret"),
        "the ping must send the stored key"
    );
}

#[tokio::test]
async fn auth_status_skips_the_ping_without_credentials() {
    assert!(
        maxfetch::auth::prowlarr_status_line(&Credentials::default())
            .await
            .is_none(),
        "without a [prowlarr] section there is nothing to ping"
    );
}

#[test]
fn torrent_login_hint_points_at_the_credentials_file() {
    let hint = maxfetch::auth::stage1b_login_hint("torrent")
        .expect("torrent has a hint even without an interactive login");
    assert!(
        hint.contains("[prowlarr]"),
        "the hint names the section: {hint}"
    );
    assert!(
        hint.contains("credentials.toml"),
        "the hint names the file: {hint}"
    );
}

#[test]
fn empty_enabled_list_includes_torrent() {
    // An empty `sources.enabled` means "everything the registry has", so the
    // torrent source is switched on without being named in the config.
    let mut cfg = Config::default();
    cfg.sources.enabled = Vec::new();
    let ids: Vec<SourceId> = registry(&cfg, &Credentials::default())
        .iter()
        .map(|source| source.id())
        .collect();
    assert!(enabled_in(&ids, &cfg).contains(&SourceId::Torrent));
}

// --- Registry integration --------------------------------------------------

#[test]
fn registry_contains_torrent() {
    let sources = registry(&Config::default(), &Credentials::default());
    assert!(
        sources
            .iter()
            .any(|source| source.id() == SourceId::Torrent),
        "the torrent source must be registered"
    );
}

#[test]
fn torrent_skip_reason_without_creds() {
    let sources = registry(&Config::default(), &Credentials::default());
    let torrent = sources
        .iter()
        .find(|source| source.id() == SourceId::Torrent)
        .expect("the torrent source is registered");
    assert_eq!(torrent.auth_state(), AuthState::Missing);
    let reason = skip_reason(torrent.as_ref()).expect("a source without creds is skipped");
    assert!(
        reason.contains("нет авторизации"),
        "the skip reason must be a Russian sentence: {reason}"
    );
}

// --- Timeout diagnosis -----------------------------------------------------
//
// A timeout means the torrent is dead, the torrent is slow, or the swarm never
// answered and nobody knows which. The metadata phase has no per-torrent peer
// data at all, so its message must state the fact and admit the cause is
// unknown. The transfer phase does have real progress and peer counters, so it
// can tell a dead swarm from a merely slow one. Every message must carry the
// limit that actually expired.

#[test]
fn stalled_metadata_admits_the_cause_is_unknown() {
    let message = stalled_transfer_reason(TorrentPhase::Metadata, 0, false, 60);
    assert!(
        message.contains("метаданные"),
        "the phase must be named: {message}"
    );
    assert!(
        message.contains("60"),
        "the real metadata limit must be in the text: {message}"
    );
    assert!(
        message.contains("причина неизвестна"),
        "no peer data exists in this phase, so the cause must be admitted unknown: {message}"
    );
    assert!(
        message.contains("кандидат"),
        "the user should be pointed at another candidate: {message}"
    );
    for claim in ["без сидеров", "мертва", "ретрай вряд ли поможет"]
    {
        assert!(
            !message.contains(claim),
            "the metadata phase must not claim {claim:?} without swarm evidence: {message}"
        );
    }
}

#[test]
fn stalled_transfer_without_bytes_points_at_the_seeders() {
    let message = stalled_transfer_reason(TorrentPhase::Transfer, 0, false, 45);
    assert!(
        message.contains("ни байта"),
        "zero progress must be stated: {message}"
    );
    assert!(
        message.contains("45"),
        "the real transfer limit must be in the text: {message}"
    );
    assert!(
        message.contains("сидер"),
        "the diagnosis must point at the seeders: {message}"
    );
}

#[test]
fn stalled_transfer_without_bytes_but_with_peers_blames_the_seeders() {
    let message = stalled_transfer_reason(TorrentPhase::Transfer, 0, true, 45);
    assert!(
        message.contains("ни байта"),
        "zero progress must be stated: {message}"
    );
    assert!(
        message.contains("пиры были"),
        "the observed peers must not be hidden: {message}"
    );
    assert!(
        message.contains("45"),
        "the real transfer limit must be in the text: {message}"
    );
}

#[test]
fn stalled_transfer_with_bytes_reports_the_progress() {
    let message = stalled_transfer_reason(TorrentPhase::Transfer, 1_048_576, false, 45);
    assert!(
        message.contains("1048576"),
        "the bytes that did arrive must be shown: {message}"
    );
    assert!(
        message.contains("45"),
        "the real transfer limit must be in the text: {message}"
    );
    assert!(
        message.contains("медленн"),
        "the slow connection must be named: {message}"
    );
    assert!(
        message.contains("кандидат"),
        "a slow torrent should suggest another candidate: {message}"
    );
}
