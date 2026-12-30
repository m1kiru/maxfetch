use super::*;
use crate::model::{Container, Locator, Release};
use crate::sources::{AuthState, Source};

struct Catalogue {
    releases: Vec<Release>,
    attempts: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Source for Catalogue {
    fn id(&self) -> SourceId {
        SourceId::Bandcamp
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: false,
        }
    }

    fn auth_state(&self) -> AuthState {
        AuthState::NotNeeded
    }

    async fn search(&self, _: &Query) -> Result<Vec<Release>> {
        Ok(self.releases.clone())
    }

    async fn resolve(&self, query: &Query) -> Result<Vec<Release>> {
        self.search(query).await
    }

    async fn candidates(&self, release: &Release) -> Result<Vec<Candidate>> {
        Ok(vec![Candidate {
            release: release.clone(),
            source: self.id(),
            quality: Quality {
                lossless: true,
                container: Container::Flac,
                ..Quality::default()
            },
            size_bytes: None,
            locator: Locator::Bandcamp {
                url: release.source_item_id.clone(),
                encoding: "flac".into(),
            },
        }])
    }

    async fn download(&self, item: &Candidate, dest: &Path, _: &dyn ProgressSink) -> Result<()> {
        let id = &item.release.source_item_id;
        self.attempts.lock().unwrap().push(id.clone());
        anyhow::ensure!(!id.starts_with("bad"), "unavailable edition");
        std::fs::copy("tests/fixtures/probe/sine_44100_s16.flac", dest)?;
        Ok(())
    }
}

fn edition(album: &str, seconds: f64) -> Release {
    Release {
        album: Some(album.into()),
        duration_sec: Some(seconds),
        source_item_id: album.into(),
        isrc: None,
        ..crate::queue::tests::release()
    }
}

fn catalogue(root: &Path, releases: Vec<Release>) -> (Pipeline, Arc<Mutex<Vec<String>>>) {
    let mut config = Config::default();
    config.library.path = root.into();
    let attempts = Arc::default();
    let source = Catalogue {
        releases,
        attempts: Arc::clone(&attempts),
    };
    let db = Db::open_in_memory().unwrap();
    (Pipeline::new(config, db, vec![Box::new(source)]), attempts)
}

async fn run_fetch(pipeline: &Pipeline, request: FetchRequest) -> (serde_json::Value, String) {
    let mut out = Vec::new();
    let mut events = Vec::new();
    let mode = OutputMode {
        json: true,
        ndjson: true,
    };
    let mut session = Session::new(pipeline, mode, &mut out, Some(&mut events));
    let root = &pipeline.config().library.path;
    let is_csv = request.input.is_some();
    let result = fetch(&mut session, root, request, false).await;
    let summary: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let empty = summary["acquired"] == 0 && summary["existing"].is_null();
    assert_eq!(result.is_err(), is_csv && empty, "{result:?}");
    (summary, String::from_utf8(events).unwrap())
}

fn csv(root: &Path, row: &str) -> FetchRequest {
    let path = root.join("input.csv");
    std::fs::write(&path, format!("artist,title,album,isrc\n{row}\n")).unwrap();
    FetchRequest {
        input: Some(path.to_str().unwrap().into()),
        ..FetchRequest::default()
    }
}

#[tokio::test]
async fn ten_duration_groups_are_one_csv_download_and_one_library_record() {
    let dir = tempfile::tempdir().unwrap();
    let releases: Vec<_> = (0..10)
        .map(|n| edition(&format!("album{n}"), 120.0 + f64::from(n) * 10.0))
        .collect();
    let (pipeline, attempts) = catalogue(dir.path(), releases.clone());
    let request = csv(dir.path(), "Artist,Track");
    let (summary, events) = run_fetch(&pipeline, request.clone()).await;
    assert_eq!(summary["acquired"], 1, "{summary}");
    assert_eq!(summary["failed"], 0);
    assert!(!events.contains("\"event\":\"failed\""));
    assert_eq!(pipeline.db().all_tracks().unwrap().len(), 1);
    let files = releases
        .iter()
        .filter(|r| absolute_path(dir.path(), r, "flac").is_file())
        .count();
    assert_eq!(files, 1);
    let (again, _) = run_fetch(&pipeline, request).await;
    assert_eq!(again["existing"], 1);
    assert_eq!(again["acquired"], 0);
    assert_eq!(attempts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn csv_fallback_stops_at_success_without_a_failed_row() {
    let dir = tempfile::tempdir().unwrap();
    let releases = vec![
        edition("bad", 140.0),
        edition("second", 160.0),
        edition("third", 180.0),
    ];
    let (pipeline, attempts) = catalogue(dir.path(), releases);
    let (summary, events) = run_fetch(&pipeline, csv(dir.path(), "Artist,Track")).await;
    assert_eq!(attempts.lock().unwrap().as_slice(), ["bad", "second"]);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["acquired"], 1);
    assert!(!events.contains("\"event\":\"failed\""));
}

#[tokio::test]
async fn csv_exhausted_groups_report_one_failure() {
    let dir = tempfile::tempdir().unwrap();
    let releases = vec![edition("bad1", 120.0), edition("bad2", 135.0)];
    let (pipeline, attempts) = catalogue(dir.path(), releases);
    let (summary, events) = run_fetch(&pipeline, csv(dir.path(), "Artist,Track")).await;
    assert_eq!(attempts.lock().unwrap().len(), 2);
    assert_eq!(summary["failed"], 1);
    assert_eq!(events.matches("\"event\":\"failed\"").count(), 1);
    assert!(events.contains("unavailable edition"));
    assert!(pipeline.db().all_tracks().unwrap().is_empty());
}

#[tokio::test]
async fn csv_prefers_requested_album_to_the_first_search_hit() {
    let dir = tempfile::tempdir().unwrap();
    let releases = vec![edition("Anthology", 140.0), edition("Studio", 170.0)];
    let (pipeline, attempts) = catalogue(dir.path(), releases);
    run_fetch(&pipeline, csv(dir.path(), "Artist,Track,Studio")).await;
    assert_eq!(attempts.lock().unwrap().as_slice(), ["Studio"]);
}

#[tokio::test]
async fn text_fetch_keeps_other_songs_but_not_different_lengths_of_one_song() {
    let dir = tempfile::tempdir().unwrap();
    let mut next = edition("other", 160.0);
    next.title = "Another".into();
    let releases = vec![edition("first", 140.0), edition("second", 170.0), next];
    let (pipeline, _) = catalogue(dir.path(), releases);
    let request = FetchRequest {
        query: Some("Artist".into()),
        ..FetchRequest::default()
    };
    let (summary, _) = run_fetch(&pipeline, request).await;
    assert_eq!(summary["acquired"], 2);
    assert_eq!(pipeline.db().all_tracks().unwrap().len(), 2);
}

#[tokio::test]
async fn explicit_playlist_keeps_distinct_editions() {
    let dir = tempfile::tempdir().unwrap();
    let releases = vec![edition("first", 140.0), edition("second", 170.0)];
    let (pipeline, _) = catalogue(dir.path(), releases);
    let request = FetchRequest {
        playlist: Some("https://artist.bandcamp.com/album/collection".into()),
        ..FetchRequest::default()
    };
    let (summary, _) = run_fetch(&pipeline, request).await;
    assert_eq!(summary["acquired"], 2);
}

#[tokio::test]
async fn csv_reuses_a_verified_alternative_even_if_it_is_not_first_anymore() {
    let dir = tempfile::tempdir().unwrap();
    let releases = vec![edition("Collection", 120.0), edition("Studio", 145.0)];
    let (pipeline, attempts) = catalogue(dir.path(), releases);
    run_fetch(&pipeline, csv(dir.path(), "Artist,Track,Studio")).await;
    let (summary, _) = run_fetch(&pipeline, csv(dir.path(), "Artist,Track")).await;
    assert_eq!(attempts.lock().unwrap().as_slice(), ["Studio"]);
    assert_eq!(summary["acquired"], 0);
    assert_eq!(summary["existing"], 1);
    assert_eq!(pipeline.db().all_tracks().unwrap().len(), 1);
}

#[tokio::test]
async fn csv_exact_recording_beats_a_partial_title_in_an_earlier_group() {
    let dir = tempfile::tempdir().unwrap();
    let mut partial = edition("Collection", 140.0);
    partial.title = "Track 2".into();
    let (pipeline, attempts) = catalogue(dir.path(), vec![partial, edition("Studio", 160.0)]);
    let (summary, _) = run_fetch(&pipeline, csv(dir.path(), "Artist,Track")).await;
    assert_eq!(attempts.lock().unwrap().as_slice(), ["Studio"]);
    assert_eq!(summary["tracks"][0]["title"], "Track");
}

#[tokio::test]
async fn csv_recording_code_excludes_conflicting_editions() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = edition("Collection", 140.0);
    other.isrc = Some("FR123400002".into());
    let mut wanted = edition("Studio", 160.0);
    wanted.isrc = Some("FR123400001".into());
    let (pipeline, attempts) = catalogue(dir.path(), vec![other, wanted]);
    let request = csv(dir.path(), "Artist,Track,,fr-123-40-0001");
    run_fetch(&pipeline, request).await;
    let request = csv(dir.path(), "Artist,Track,,FR123499999");
    let (miss, _) = run_fetch(&pipeline, request).await;
    assert_eq!(attempts.lock().unwrap().as_slice(), ["Studio"]);
    assert_eq!(miss["failed"], 1);
    assert_eq!(miss["acquired"], 0);
}

#[tokio::test]
async fn csv_preserves_separate_rows_and_reports_one_outcome_per_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut next = edition("other", 160.0);
    next.title = "Another".into();
    let releases = vec![edition("first", 140.0), edition("second", 170.0), next];
    let (pipeline, _) = catalogue(dir.path(), releases);
    let request = csv(dir.path(), "Artist,Track\nArtist,Another\nArtist,Missing");
    let (summary, events) = run_fetch(&pipeline, request).await;
    assert_eq!(summary["planned"], 3);
    assert_eq!(summary["acquired"], 2);
    assert_eq!(summary["failed"], 1);
    assert_eq!(events.matches("\"event\":\"failed\"").count(), 1);
    assert_eq!(pipeline.db().all_tracks().unwrap().len(), 2);
}
