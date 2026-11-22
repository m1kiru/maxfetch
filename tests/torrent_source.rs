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
use maxfetch::config::{Config, Credentials, ProwlarrCredentials};
use maxfetch::fetch::ProgressSink;
use maxfetch::model::{Candidate, Container, Locator, Release, SourceId};
use maxfetch::sources::torrent::{
    TorrentEngine, TorrentFetch, TorrentSource, build_magnet, choose_file, fetch_torrent_bytes,
};
use maxfetch::sources::{AuthState, Query, Source, registry, skip_reason};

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
        },
    }
}

fn source_with(engine: Arc<dyn TorrentEngine>) -> TorrentSource {
    let creds = ProwlarrCredentials {
        url: "http://127.0.0.1:9696".into(),
        api_key: "secret".into(),
    };
    TorrentSource::new(Some(&creds), engine, 7)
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
    assert_eq!(
        build_magnet(HASH_FLAC),
        format!("magnet:?xt=urn:btih:{HASH_FLAC}")
    );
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
