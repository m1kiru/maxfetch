use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use maxfetch::config::Config;
use maxfetch::db::Db;
use maxfetch::fetch::{NoopSink, ProgressSink};
use maxfetch::matching::{GroupKind, ReleaseGroup, match_key};
use maxfetch::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use maxfetch::pipeline::{DownloadResult, Pipeline};
use maxfetch::sources::{AuthState, Capabilities, Query, SearchObserver, Source};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/probe")
        .join(name)
}

fn flac_bytes(name: &str) -> Vec<u8> {
    std::fs::read(fixture(name)).expect("reading a probe fixture")
}

/// Configuration for the tests: every source id used by the fakes must be
/// listed explicitly, because `sources::enabled_in` is a pure filter — a list
/// without the needed id would silently leave the fakes out of the pipeline.
fn cfg_in(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.library.path = dir.join("library");
    cfg.sources.enabled = vec![
        "soulseek".into(),
        "bandcamp".into(),
        "qobuz".into(),
        "beatport".into(),
    ];
    cfg
}

fn rel(source: SourceId) -> Release {
    Release {
        title: "Get Lucky".to_string(),
        artist: "Daft Punk".to_string(),
        album: Some("Random Access Memories".to_string()),
        track_no: Some(8),
        duration_sec: Some(369.0),
        isrc: Some("FR123400001".to_string()),
        year: Some(2013),
        source,
        source_item_id: format!("{}-1", source.as_str()),
    }
}

fn quality(bit_depth: u8, sample_rate: u32) -> Quality {
    Quality {
        lossless: true,
        container: Container::Flac,
        bit_depth: Some(bit_depth),
        sample_rate: Some(sample_rate),
        bitrate_kbps: None,
    }
}

fn lossy_quality(kbps: u32, sample_rate: u32) -> Quality {
    Quality {
        lossless: false,
        container: Container::Mp3,
        bit_depth: None,
        sample_rate: Some(sample_rate),
        bitrate_kbps: Some(kbps),
    }
}

fn locator(source: SourceId) -> Locator {
    match source {
        SourceId::Soulseek => Locator::Soulseek {
            username: "peer".to_string(),
            filename: "track.flac".to_string(),
            size: 23_000,
        },
        SourceId::Qobuz => Locator::Qobuz {
            track_id: "q1".to_string(),
            format_id: 27,
        },
        SourceId::Bandcamp => Locator::Bandcamp {
            url: "https://bandcamp.example/track/1".to_string(),
            encoding: "flac".to_string(),
        },
        SourceId::Beatport => Locator::Beatport {
            track_id: "b1".to_string(),
        },
        other => Locator::Spotify {
            track_id: other.as_str().to_string(),
        },
    }
}

struct Fake {
    id: SourceId,
    releases: Vec<Release>,
    quality: Quality,
    bytes: Vec<u8>,
    fail_search: bool,
    /// How long `search`/`resolve` wait before answering; `None` answers at once.
    delay: Option<std::time::Duration>,
}

impl Fake {
    fn flac(id: SourceId, releases: Vec<Release>, quality: Quality, fixture_name: &str) -> Fake {
        Fake {
            id,
            releases,
            quality,
            bytes: flac_bytes(fixture_name),
            fail_search: false,
            delay: None,
        }
    }

    /// The same fake, answering only after `delay`: a slow source in a stream.
    fn slow(mut self, delay: std::time::Duration) -> Fake {
        self.delay = Some(delay);
        self
    }
}

#[async_trait]
impl Source for Fake {
    fn id(&self) -> SourceId {
        self.id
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

    async fn search(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        if self.fail_search {
            anyhow::bail!("fake search failure");
        }
        Ok(self.releases.clone())
    }

    async fn resolve(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        if self.fail_search {
            anyhow::bail!("fake resolve failure");
        }
        Ok(self.releases.clone())
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        if self.fail_search {
            anyhow::bail!("fake candidates failure");
        }
        Ok(vec![Candidate {
            source: self.id,
            release: release.clone(),
            quality: self.quality.clone(),
            size_bytes: Some(self.bytes.len() as u64),
            locator: locator(self.id),
        }])
    }

    async fn download(
        &self,
        _candidate: &Candidate,
        dest: &Path,
        _sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        std::fs::write(dest, &self.bytes)?;
        Ok(())
    }
}

/// A source that counts how many times it was searched, delegating everything.
struct Counting {
    inner: Fake,
    searches: Arc<AtomicUsize>,
}

#[async_trait]
impl Source for Counting {
    fn id(&self) -> SourceId {
        self.inner.id()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn auth_state(&self) -> AuthState {
        self.inner.auth_state()
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        self.searches.fetch_add(1, Ordering::SeqCst);
        self.inner.search(q).await
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        self.inner.resolve(q).await
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        self.inner.candidates(release).await
    }

    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        self.inner.download(candidate, dest, sink).await
    }
}

/// A source that reports missing credentials and counts whether it was queried.
struct Unauthorized {
    inner: Fake,
    searches: Arc<AtomicUsize>,
}

#[async_trait]
impl Source for Unauthorized {
    fn id(&self) -> SourceId {
        self.inner.id()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn auth_state(&self) -> AuthState {
        AuthState::Missing
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        self.searches.fetch_add(1, Ordering::SeqCst);
        self.inner.search(q).await
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        self.searches.fetch_add(1, Ordering::SeqCst);
        self.inner.resolve(q).await
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        self.inner.candidates(release).await
    }

    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        self.inner.download(candidate, dest, sink).await
    }
}

/// A YouTube fake: writes the media bytes and the JSON sidecar next to them,
/// the way [`maxfetch::youtube::finalize`] does when the remux fails.
struct SidecarFake {
    bytes: Vec<u8>,
}

#[async_trait]
impl Source for SidecarFake {
    fn id(&self) -> SourceId {
        SourceId::Youtube
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            metadata_only: false,
            lossless: false,
            needs_auth: false,
        }
    }

    fn auth_state(&self) -> AuthState {
        AuthState::NotNeeded
    }

    async fn search(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        Ok(Vec::new())
    }

    async fn resolve(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        Ok(Vec::new())
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        Ok(vec![Candidate {
            source: SourceId::Youtube,
            release: release.clone(),
            quality: Quality {
                lossless: false,
                container: Container::Opus,
                bit_depth: None,
                sample_rate: Some(48_000),
                bitrate_kbps: Some(160),
            },
            size_bytes: Some(self.bytes.len() as u64),
            locator: Locator::Youtube {
                url: "https://www.youtube.com/watch?v=abc123".to_string(),
                video_id: "abc123".to_string(),
            },
        }])
    }

    async fn download(
        &self,
        _candidate: &Candidate,
        dest: &Path,
        _sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        std::fs::write(dest, &self.bytes)?;
        let mut sidecar = dest.as_os_str().to_os_string();
        sidecar.push(".json");
        std::fs::write(PathBuf::from(sidecar), b"{}")?;
        Ok(())
    }
}

fn text_query(text: &str) -> Query {
    Query {
        text: Some(text.to_string()),
        ..Default::default()
    }
}

/// Records the source of every attempt the pipeline opens.
#[derive(Default)]
struct Attempts {
    opens: Mutex<Vec<SourceId>>,
    progress: AtomicUsize,
    finished: AtomicUsize,
}

impl Attempts {
    fn opens(&self) -> Vec<SourceId> {
        self.opens.lock().expect("attempt lock").clone()
    }
}

impl ProgressSink for Attempts {
    fn on_attempt(&self, source: SourceId) {
        self.opens.lock().expect("attempt lock").push(source);
    }

    fn on_progress(&self, _transferred: u64, _total: Option<u64>) {
        self.progress.fetch_add(1, Ordering::SeqCst);
    }

    fn on_finished(&self, _transferred: u64) {
        self.finished.fetch_add(1, Ordering::SeqCst);
    }
}

/// Each fallback candidate opens its own attempt, in the ranked order, and the
/// sink is told which source is being tried.
#[tokio::test]
async fn on_attempt_fires_for_every_fallback_source_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let lying = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        quality(24, 96000),
        "sine_44100_s16.flac",
    );
    let honest = Fake::flac(
        SourceId::Qobuz,
        vec![rel(SourceId::Qobuz)],
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(lying), Box::new(honest)],
    );
    let groups = pipeline
        .search(&text_query("daft punk get lucky"))
        .await
        .unwrap();
    let candidates = pipeline.candidates(&groups[0]).await.unwrap();
    assert_eq!(candidates.len(), 2);

    let sink = Attempts::default();
    let result = pipeline.download(&candidates, &sink).await.unwrap();

    assert!(result.rejected, "the 24/96 claim must be rejected");
    assert_eq!(
        sink.opens(),
        vec![SourceId::Soulseek, SourceId::Qobuz],
        "one attempt per candidate, in the ranked order"
    );
    assert_eq!(result.attempts, 2);
}

/// A retry of the same source opens a second attempt: the hook marks every
/// transfer boundary, not just a change of source.
#[tokio::test]
async fn on_attempt_fires_for_a_retry_of_the_same_source() {
    let dir = tempfile::tempdir().unwrap();
    let lying = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        quality(24, 96000),
        "sine_44100_s16.flac",
    );
    let honest = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(lying), Box::new(honest)],
    );
    let groups = pipeline
        .search(&text_query("daft punk get lucky"))
        .await
        .unwrap();
    let candidates = pipeline.candidates(&groups[0]).await.unwrap();
    assert_eq!(candidates.len(), 2, "both fakes answer from one source id");

    let sink = Attempts::default();
    let result = pipeline.download(&candidates, &sink).await.unwrap();

    assert_eq!(
        sink.opens(),
        vec![SourceId::Soulseek, SourceId::Soulseek],
        "the retry opens a second attempt on the same source"
    );
    assert_eq!(result.attempts, 2);
    assert!(!result.path.as_os_str().is_empty());
}

/// A source that never provides progress bytes still gets its attempt opened;
/// the pipeline reports no finished transfer on a failed attempt.
#[tokio::test]
async fn a_failed_attempt_opens_once_and_never_reports_finished() {
    struct Failing;

    #[async_trait]
    impl Source for Failing {
        fn id(&self) -> SourceId {
            SourceId::Soulseek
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

        async fn search(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
            Ok(Vec::new())
        }

        async fn resolve(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
            Ok(Vec::new())
        }

        async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
            Ok(vec![Candidate {
                source: SourceId::Soulseek,
                release: release.clone(),
                quality: quality(16, 44100),
                size_bytes: Some(1),
                locator: locator(SourceId::Soulseek),
            }])
        }

        async fn download(
            &self,
            _candidate: &Candidate,
            _dest: &Path,
            _sink: &dyn ProgressSink,
        ) -> anyhow::Result<()> {
            anyhow::bail!("peer went away")
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(Failing)],
    );
    let candidate = Candidate {
        source: SourceId::Soulseek,
        release: rel(SourceId::Soulseek),
        quality: quality(16, 44100),
        size_bytes: Some(1),
        locator: locator(SourceId::Soulseek),
    };

    let sink = Attempts::default();
    let result = pipeline
        .download(std::slice::from_ref(&candidate), &sink)
        .await
        .unwrap();

    assert!(result.rejected);
    assert_eq!(sink.opens(), vec![SourceId::Soulseek]);
    assert_eq!(sink.progress.load(Ordering::SeqCst), 0);
    assert_eq!(
        sink.finished.load(Ordering::SeqCst),
        0,
        "on_finished belongs to a complete transfer only"
    );
}

#[tokio::test]
async fn each_source_has_its_own_search_and_candidate_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = cfg_in(dir.path());
    config.download.timeout_sec = 1;
    let slow = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        quality(24, 96000),
        "sine_48000_s24.flac",
    )
    .slow(std::time::Duration::from_secs(3));
    let fast = Fake::flac(
        SourceId::Qobuz,
        vec![rel(SourceId::Qobuz)],
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        config,
        Db::open_in_memory().unwrap(),
        vec![Box::new(slow), Box::new(fast)],
    );
    let groups = pipeline.search(&text_query("Get Lucky")).await.unwrap();
    assert_eq!(groups[0].sources, vec![SourceId::Qobuz]);
    let report = pipeline.candidates_reporting(&groups[0]).await;
    assert_eq!(report.candidates.len(), 1);
    assert_eq!(report.candidates[0].source, SourceId::Qobuz);
    assert_eq!(report.errors[0].0, SourceId::Soulseek);
    assert!(report.errors[0].1.contains("таймаут"));
}

#[tokio::test]
async fn a_failing_source_does_not_break_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let failing = Fake {
        fail_search: true,
        ..Fake::flac(
            SourceId::Beatport,
            vec![rel(SourceId::Beatport)],
            quality(16, 44100),
            "sine_44100_s16.flac",
        )
    };
    let healthy = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(failing), Box::new(healthy)],
    );

    let groups = pipeline
        .search(&text_query("daft punk get lucky"))
        .await
        .unwrap();

    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].sources, vec![SourceId::Soulseek]);
}

#[tokio::test]
async fn download_probes_tags_and_records_the_track() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(fake)],
    );

    let groups = pipeline
        .search(&text_query("daft punk get lucky"))
        .await
        .unwrap();
    let candidates = pipeline.candidates(&groups[0]).await.unwrap();
    let result = pipeline.download(&candidates, &NoopSink).await.unwrap();

    assert!(result.path.exists());
    assert!(!result.rejected);
    assert_eq!(result.attempts, 1);
    assert_eq!(result.quality.bit_depth, Some(16));

    let tracks = pipeline.db().all_tracks().unwrap();
    assert_eq!(tracks.len(), 1);
    // The extension comes from the measured container, not from the claim.
    assert!(tracks[0].path.ends_with(".flac"));
}

#[tokio::test]
async fn rejects_a_claimed_24_96_that_is_really_16_44_1_and_tries_the_next_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let lying = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        quality(24, 96000),
        "sine_44100_s16.flac",
    );
    let honest = Fake::flac(
        SourceId::Qobuz,
        vec![rel(SourceId::Qobuz)],
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(lying), Box::new(honest)],
    );

    let groups = pipeline
        .search(&text_query("daft punk get lucky"))
        .await
        .unwrap();
    assert_eq!(groups.len(), 1);
    let candidates = pipeline.candidates(&groups[0]).await.unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0].quality.bit_depth, Some(24));

    let result = pipeline.download(&candidates, &NoopSink).await.unwrap();

    assert!(result.rejected);
    assert_eq!(result.attempts, 2);
    assert!(result.reason.unwrap().contains("24"));

    let tracks = pipeline.db().all_tracks().unwrap();
    assert_eq!(tracks.len(), 1);
    // The measured quality lands in the database, never the claim.
    assert_eq!(tracks[0].bit_depth, Some(16));
    assert_eq!(tracks[0].sample_rate, Some(44100));
}

/// The real numbers of a lossy fixture, so the tests below assert about drift
/// rather than about the encoder's exact bitrate.
fn probed_lossy_fixture(name: &str) -> (u32, u32) {
    let probed = maxfetch::probe::probe(&fixture(name)).unwrap();
    (
        probed
            .bitrate_kbps
            .expect("a bitrate in the fixture header"),
        probed
            .sample_rate
            .expect("a sample rate in the fixture header"),
    )
}

#[tokio::test]
async fn accepts_a_lossy_download_within_one_kbps_of_claim() {
    let dir = tempfile::tempdir().unwrap();
    let (bitrate, sample_rate) = probed_lossy_fixture("sine_128k.mp3");
    let fake = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        lossy_quality(bitrate + 1, sample_rate),
        "sine_128k.mp3",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(fake)],
    );

    let groups = pipeline
        .search(&text_query("daft punk get lucky"))
        .await
        .unwrap();
    let candidates = pipeline.candidates(&groups[0]).await.unwrap();
    let result = pipeline.download(&candidates, &NoopSink).await.unwrap();

    assert!(!result.rejected);
    assert!(result.path.exists());
}

#[tokio::test]
async fn rejects_a_lossy_claim_far_above_measured() {
    let dir = tempfile::tempdir().unwrap();
    let (bitrate, sample_rate) = probed_lossy_fixture("sine_128k.mp3");
    let fake = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        lossy_quality(bitrate + 50, sample_rate),
        "sine_128k.mp3",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(fake)],
    );

    let groups = pipeline
        .search(&text_query("daft punk get lucky"))
        .await
        .unwrap();
    let candidates = pipeline.candidates(&groups[0]).await.unwrap();
    let result = pipeline.download(&candidates, &NoopSink).await.unwrap();

    assert!(result.rejected);
    assert!(result.reason.unwrap().contains("kbps"));
}

#[tokio::test]
async fn a_three_of_twelve_release_is_a_partial_success_and_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let wanted: Vec<Release> = (1..=12)
        .map(|n| Release {
            title: format!("Track {n:02}"),
            track_no: Some(n),
            source_item_id: format!("t{n}"),
            isrc: Some(format!("FR1234000{n:02}")),
            ..rel(SourceId::Bandcamp)
        })
        .collect();
    let fake = Fake::flac(
        SourceId::Bandcamp,
        wanted[..3].to_vec(),
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(fake)],
    );

    let query = text_query("daft punk random access memories");
    let groups = pipeline.search(&query).await.unwrap();
    assert_eq!(groups.len(), 3);

    let mut acquired = 0;
    let mut failed = 0;
    for group in &groups {
        let candidates = pipeline.candidates(group).await.unwrap();
        match pipeline.download(&candidates, &NoopSink).await {
            Ok(result) if !result.rejected => acquired += 1,
            _ => failed += 1,
        }
    }

    assert_eq!(acquired, 3);
    assert_eq!(failed, 0);
    assert_eq!(pipeline.db().all_tracks().unwrap().len(), 3);
}

#[tokio::test]
async fn a_repeated_text_search_requeries_the_sources_and_keeps_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let searches = Arc::new(AtomicUsize::new(0));
    let counting = Counting {
        inner: Fake::flac(
            SourceId::Soulseek,
            vec![rel(SourceId::Soulseek)],
            quality(16, 44100),
            "sine_44100_s16.flac",
        ),
        searches: searches.clone(),
    };
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(counting)],
    );
    let query = text_query("daft punk get lucky");

    // A synthetic query row left by an older build must survive; it is no
    // longer written, but nothing deletes it either.
    let synthetic = Release {
        title: "daft punk get lucky".to_string(),
        artist: String::new(),
        album: None,
        track_no: None,
        duration_sec: None,
        isrc: None,
        year: None,
        source: SourceId::Soulseek,
        source_item_id: String::new(),
    };
    pipeline.db().upsert_release(&synthetic).unwrap();

    let first = pipeline.search(&query).await.unwrap();
    assert_eq!(first.len(), 1);
    let after_first = searches.load(Ordering::SeqCst);
    assert!(after_first >= 1);

    // A fresh text search always reaches the sources: the cached answer never
    // masks the network.
    let second = pipeline.search(&query).await.unwrap();
    assert_eq!(second.len(), 1);
    assert!(
        searches.load(Ordering::SeqCst) > after_first,
        "the second search must query the source again"
    );

    // The real release stays cached, and the old synthetic row is untouched.
    assert!(
        pipeline
            .db()
            .get_release(&match_key(&rel(SourceId::Soulseek)))
            .unwrap()
            .is_some(),
        "the found release must stay in the cache"
    );
    assert!(
        pipeline
            .db()
            .get_release(&match_key(&synthetic))
            .unwrap()
            .is_some()
    );
}

/// Records every partial snapshot and every source error, in arrival order.
#[derive(Default)]
struct Recorded {
    partials: Mutex<Vec<Vec<(String, SourceId)>>>,
    errors: Mutex<Vec<(SourceId, String)>>,
}

impl Recorded {
    fn sizes(&self) -> Vec<usize> {
        self.partials
            .lock()
            .expect("partials lock")
            .iter()
            .map(Vec::len)
            .collect()
    }

    fn sources_at(&self, index: usize) -> Vec<SourceId> {
        self.partials.lock().expect("partials lock")[index]
            .iter()
            .map(|(_, source)| *source)
            .collect()
    }

    fn titles_at(&self, index: usize) -> Vec<String> {
        self.partials.lock().expect("partials lock")[index]
            .iter()
            .map(|(title, _)| title.clone())
            .collect()
    }

    fn errors(&self) -> Vec<(SourceId, String)> {
        self.errors.lock().expect("errors lock").clone()
    }
}

impl SearchObserver for Recorded {
    fn on_partial(&self, groups: &[ReleaseGroup]) {
        self.partials.lock().expect("partials lock").push(
            groups
                .iter()
                .map(|group| (group.primary.title.clone(), group.primary.source))
                .collect(),
        );
    }

    fn on_source_error(&self, source: SourceId, error: &str) {
        self.errors
            .lock()
            .expect("errors lock")
            .push((source, error.to_string()));
    }
}

/// Two slow sources start together and answer in a fixed order. The run takes
/// about as long as the slower one, not their sum: 300 ms and 400 ms in
/// parallel stay well under the 600 ms a sequential run would need.
#[tokio::test]
async fn partial_results_arrive_as_each_source_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let mut other_release = rel(SourceId::Qobuz);
    other_release.title = "One More Time".to_string();
    other_release.source_item_id = "qobuz-2".to_string();
    // A genuinely different track: no shared ISRC and no shared match key.
    other_release.isrc = None;
    other_release.duration_sec = None;
    let first = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        quality(16, 44100),
        "sine_44100_s16.flac",
    )
    .slow(std::time::Duration::from_millis(300));
    let second = Fake::flac(
        SourceId::Qobuz,
        vec![other_release],
        quality(24, 96000),
        "sine_48000_s24.flac",
    )
    .slow(std::time::Duration::from_millis(400));
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(first), Box::new(second)],
    );
    let observer = Recorded::default();

    let started = std::time::Instant::now();
    let groups = pipeline
        .search_observed(&text_query("daft punk"), &observer)
        .await
        .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(groups.len(), 2);
    assert_eq!(
        observer.sizes(),
        vec![1, 2],
        "one snapshot per source, growing as results accumulate"
    );
    assert_eq!(observer.sources_at(0), vec![SourceId::Soulseek]);
    // The final snapshot holds both groups in the stable (sorted) order, which
    // is why the source that answered second is not necessarily the last one.
    assert_eq!(
        observer.sources_at(1),
        vec![SourceId::Soulseek, SourceId::Qobuz]
    );
    assert_eq!(
        observer.titles_at(1),
        vec!["Get Lucky".to_string(), "One More Time".to_string()]
    );
    assert!(observer.errors().is_empty());
    // The sequential floor is 700 ms; the parallel run costs about 400 ms.
    assert!(
        elapsed < std::time::Duration::from_millis(600),
        "sources must run in parallel, took {elapsed:?}"
    );
}

/// Same sources, opposite completion orders: the final list and the member
/// order inside a merged group must not depend on who answered first.
#[tokio::test]
async fn the_final_order_does_not_depend_on_which_source_finishes_first() {
    let dir = tempfile::tempdir().unwrap();

    // Both sources report the same track (shared ISRC) plus one of their own,
    // so the merged group has two members whose order is at stake.
    let soulseek = || {
        let mut shared = rel(SourceId::Soulseek);
        shared.source_item_id = "soulseek-1".to_string();
        let mut own = rel(SourceId::Soulseek);
        own.title = "Aerodynamic".to_string();
        own.source_item_id = "soulseek-2".to_string();
        own.isrc = Some("FR123400002".to_string());
        own.duration_sec = Some(200.0);
        (shared, own)
    };
    let shared_from_qobuz = || {
        let mut shared = rel(SourceId::Qobuz);
        shared.source_item_id = "qobuz-1".to_string();
        shared
    };

    let run = |soulseek_delay: u64, qobuz_delay: u64, dir: &Path| {
        let (shared, own) = soulseek();
        let qobuz_shared = shared_from_qobuz();
        let first = Fake::flac(
            SourceId::Soulseek,
            vec![shared, own],
            quality(16, 44100),
            "sine_44100_s16.flac",
        );
        let first = if soulseek_delay == 0 {
            first
        } else {
            first.slow(std::time::Duration::from_millis(soulseek_delay))
        };
        let second = Fake::flac(
            SourceId::Qobuz,
            vec![qobuz_shared],
            quality(24, 96000),
            "sine_48000_s24.flac",
        );
        let second = if qobuz_delay == 0 {
            second
        } else {
            second.slow(std::time::Duration::from_millis(qobuz_delay))
        };
        Pipeline::new(
            cfg_in(dir),
            Db::open_in_memory().unwrap(),
            vec![Box::new(first), Box::new(second)],
        )
    };

    let slow_soulseek = run(150, 0, dir.path());
    let slow_qobuz = run(0, 150, dir.path());
    let query = text_query("daft punk");

    let first = slow_soulseek.search(&query).await.unwrap();
    let second = slow_qobuz.search(&query).await.unwrap();

    assert_eq!(group_titles(&first), group_titles(&second));
    assert_eq!(member_sources(&first), member_sources(&second));
    assert_eq!(group_titles(&first), vec!["Aerodynamic", "Get Lucky"]);
}

/// `(title, member sources)` per group, flattened for an order comparison.
fn member_sources(groups: &[ReleaseGroup]) -> Vec<(String, Vec<SourceId>)> {
    groups
        .iter()
        .map(|group| {
            (
                group.primary.title.clone(),
                group.members.iter().map(|member| member.source).collect(),
            )
        })
        .collect()
}

fn group_titles(groups: &[ReleaseGroup]) -> Vec<String> {
    groups
        .iter()
        .map(|group| group.primary.title.clone())
        .collect()
}

#[tokio::test]
async fn a_failing_source_reports_an_error_and_keeps_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let failing = Fake {
        fail_search: true,
        ..Fake::flac(
            SourceId::Beatport,
            vec![rel(SourceId::Beatport)],
            quality(16, 44100),
            "sine_44100_s16.flac",
        )
    };
    let healthy = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(failing), Box::new(healthy)],
    );
    let observer = Recorded::default();

    let groups = pipeline
        .search_observed(&text_query("daft punk get lucky"), &observer)
        .await
        .unwrap();

    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].sources, vec![SourceId::Soulseek]);
    let errors = observer.errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].0, SourceId::Beatport);
    assert!(
        errors[0].1.contains("fake search failure"),
        "{}",
        errors[0].1
    );

    // The CLI collector sees the same failure and renders it for `--json`.
    let failures = maxfetch::cli::SourceFailures::default();
    let groups = pipeline
        .search_observed(&text_query("daft punk get lucky"), &failures)
        .await
        .unwrap();
    assert_eq!(groups.len(), 1);
    let failed = failures.failed();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].source.as_str(), "beatport");
    assert!(
        failed[0].error.contains("fake search failure"),
        "{}",
        failed[0].error
    );
    assert!(!failed[0].error.is_empty());
}

#[tokio::test]
async fn source_statuses_reports_one_status_per_source() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg_in(dir.path());
    let pipeline = Pipeline::new(
        cfg.clone(),
        Db::open_in_memory().unwrap(),
        vec![
            Box::new(Fake::flac(
                SourceId::Soulseek,
                vec![rel(SourceId::Soulseek)],
                quality(16, 44100),
                "sine_44100_s16.flac",
            )),
            Box::new(Fake::flac(
                SourceId::Qobuz,
                vec![rel(SourceId::Qobuz)],
                quality(24, 96000),
                "sine_48000_s24.flac",
            )),
        ],
    );

    let statuses = pipeline.source_statuses();
    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses[0].id, SourceId::Soulseek);
    assert_eq!(statuses[1].id, SourceId::Qobuz);
    assert!(statuses.iter().all(|status| status.detail.is_none()));

    let empty = Pipeline::new(cfg, Db::open_in_memory().unwrap(), Vec::new());
    assert!(empty.source_statuses().is_empty());
}

// An empty `config.sources.enabled` means "everything enabled", so the single
// registered fake is queried instead of being skipped.
#[tokio::test]
async fn an_empty_enabled_list_queries_every_source() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = cfg_in(dir.path());
    cfg.sources.enabled = Vec::new();
    let searches = Arc::new(AtomicUsize::new(0));
    let counting = Counting {
        inner: Fake::flac(
            SourceId::Soulseek,
            vec![rel(SourceId::Soulseek)],
            quality(16, 44100),
            "sine_44100_s16.flac",
        ),
        searches: searches.clone(),
    };
    let pipeline = Pipeline::new(cfg, Db::open_in_memory().unwrap(), vec![Box::new(counting)]);

    let groups = pipeline
        .search(&text_query("daft punk get lucky"))
        .await
        .unwrap();

    assert_eq!(groups.len(), 1);
    assert!(searches.load(Ordering::SeqCst) >= 1);
}

// A source that reports `AuthState::Missing` is never queried: the run would
// otherwise try to log in with absent credentials, which aborts on runtimes
// that cannot block.
#[tokio::test]
async fn a_source_without_credentials_is_not_queried() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg_in(dir.path());
    let searches = Arc::new(AtomicUsize::new(0));
    let unauthorized = Unauthorized {
        inner: Fake::flac(
            SourceId::Soulseek,
            vec![rel(SourceId::Soulseek)],
            quality(16, 44100),
            "sine_44100_s16.flac",
        ),
        searches: searches.clone(),
    };
    let pipeline = Pipeline::new(
        cfg,
        Db::open_in_memory().unwrap(),
        vec![Box::new(unauthorized)],
    );

    let groups = pipeline
        .search(&text_query("daft punk get lucky"))
        .await
        .unwrap();

    assert!(groups.is_empty());
    assert_eq!(searches.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn download_one_delegates_to_the_slice_form() {
    let dir_slice = tempfile::tempdir().unwrap();
    let dir_one = tempfile::tempdir().unwrap();

    let slice = download_with(dir_slice.path(), false).await;
    let one = download_with(dir_one.path(), true).await;

    assert_eq!(slice.attempts, one.attempts);
    assert_eq!(slice.rejected, one.rejected);
    assert_eq!(slice.quality, one.quality);
    assert_eq!(slice.path.file_name(), one.path.file_name());
    assert_ne!(slice.path, one.path);
}

/// Runs the whole search → candidates → download path once; `single` selects
/// `download_one` over the slice form.
async fn download_with(dir: &Path, single: bool) -> DownloadResult {
    let fake = Fake::flac(
        SourceId::Soulseek,
        vec![rel(SourceId::Soulseek)],
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir),
        Db::open_in_memory().unwrap(),
        vec![Box::new(fake)],
    );

    let groups = pipeline
        .search(&text_query("daft punk get lucky"))
        .await
        .unwrap();
    let candidates = pipeline.candidates(&groups[0]).await.unwrap();

    if single {
        pipeline
            .download_one(&candidates[0], &NoopSink)
            .await
            .unwrap()
    } else {
        pipeline.download(&candidates, &NoopSink).await.unwrap()
    }
}

// A source without credentials never sees the candidate query: `runnable_sources`
// drops it before `Source::candidates` is called.
#[tokio::test]
async fn an_unauthorized_source_is_not_asked_for_candidates() {
    let dir = tempfile::tempdir().unwrap();
    let searches = Arc::new(AtomicUsize::new(0));
    let unauthorized = Unauthorized {
        inner: Fake::flac(
            SourceId::Soulseek,
            vec![rel(SourceId::Soulseek)],
            quality(16, 44100),
            "sine_44100_s16.flac",
        ),
        searches: searches.clone(),
    };
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(unauthorized)],
    );
    let group = ReleaseGroup {
        primary: rel(SourceId::Soulseek),
        members: Vec::new(),
        sources: vec![SourceId::Soulseek],
        kind: GroupKind::Release,
    };

    let candidates = pipeline.candidates(&group).await.unwrap();

    // Before the gate `Unauthorized::candidates` delegates to `Fake` and returns
    // one candidate, so an empty vector pins the gate itself.
    assert!(candidates.is_empty());
}

// A candidate from an unauthorized source is dropped with the Russian reason
// instead of being downloaded; the library stays empty.
#[tokio::test]
async fn a_download_from_an_unauthorized_source_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let searches = Arc::new(AtomicUsize::new(0));
    let unauthorized = Unauthorized {
        inner: Fake::flac(
            SourceId::Soulseek,
            vec![rel(SourceId::Soulseek)],
            quality(16, 44100),
            "sine_44100_s16.flac",
        ),
        searches: searches.clone(),
    };
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(unauthorized)],
    );
    let candidate = Candidate {
        source: SourceId::Soulseek,
        release: rel(SourceId::Soulseek),
        quality: quality(16, 44100),
        size_bytes: Some(1),
        locator: locator(SourceId::Soulseek),
    };

    let result = pipeline
        .download(std::slice::from_ref(&candidate), &NoopSink)
        .await
        .unwrap();

    assert!(result.rejected);
    assert!(result.path.as_os_str().is_empty());
    assert!(result.attempts >= 1);
    let reason = result.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("нет авторизации"), "{reason}");
    // The library holds no regular file: `.tmp` is created but stays empty.
    assert!(library_files(&dir.path().join("library")).is_empty());
    assert!(pipeline.db().all_tracks().unwrap().is_empty());
}

// The sidecar `YoutubeSource::download` leaves next to the temporary file moves
// into the library together with the media file.
#[tokio::test]
async fn a_youtube_sidecar_follows_the_file_into_the_library() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = cfg_in(dir.path());
    cfg.sources.enabled.push("youtube".into());
    let fake = SidecarFake {
        bytes: flac_bytes("sine_44100_s16.flac"),
    };
    let pipeline = Pipeline::new(cfg, Db::open_in_memory().unwrap(), vec![Box::new(fake)]);
    let group = ReleaseGroup {
        primary: rel(SourceId::Youtube),
        members: Vec::new(),
        sources: vec![SourceId::Youtube],
        kind: GroupKind::Release,
    };

    let candidates = pipeline.candidates(&group).await.unwrap();
    assert_eq!(candidates.len(), 1);
    let result = pipeline.download(&candidates, &NoopSink).await.unwrap();

    assert!(!result.rejected);
    assert!(result.path.exists());
    let sidecar = PathBuf::from(format!("{}.json", result.path.display()));
    assert!(sidecar.exists(), "{}", sidecar.display());
    assert_eq!(std::fs::read(&sidecar).unwrap(), b"{}");
}

/// A source that hands out one candidate and then fails the transfer with a
/// wrapped cause, the way the YouTube wrapper does.
struct ChainedFailure;

#[async_trait]
impl Source for ChainedFailure {
    fn id(&self) -> SourceId {
        SourceId::Soulseek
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

    async fn search(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        Ok(Vec::new())
    }

    async fn resolve(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        Ok(Vec::new())
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        Ok(vec![Candidate {
            source: SourceId::Soulseek,
            release: release.clone(),
            quality: quality(16, 44100),
            size_bytes: Some(1),
            locator: locator(SourceId::Soulseek),
        }])
    }

    async fn download(
        &self,
        _candidate: &Candidate,
        _dest: &Path,
        _sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        Err(anyhow::anyhow!("yt-dlp превысил таймаут 5 с")
            .context("скачивание с YouTube не удалось: https://example/watch?v=abc"))
    }
}

/// A source that cannot even list candidates, e.g. a track without streams.
struct BrokenCandidates;

#[async_trait]
impl Source for BrokenCandidates {
    fn id(&self) -> SourceId {
        SourceId::Soulseek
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

    async fn search(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        Ok(Vec::new())
    }

    async fn resolve(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        Ok(Vec::new())
    }

    async fn candidates(&self, _release: &Release) -> anyhow::Result<Vec<Candidate>> {
        Err(
            anyhow::anyhow!("у трека soundcloud-1 нет доступных потоков")
                .context("soundcloud candidates"),
        )
    }

    async fn download(
        &self,
        _candidate: &Candidate,
        _dest: &Path,
        _sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        unreachable!("no candidate can be offered")
    }
}

#[tokio::test]
async fn a_failed_download_reports_the_whole_cause_chain() {
    let dir = tempfile::tempdir().unwrap();
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(ChainedFailure)],
    );
    let group = ReleaseGroup {
        primary: rel(SourceId::Soulseek),
        members: Vec::new(),
        sources: vec![SourceId::Soulseek],
        kind: GroupKind::Release,
    };

    let candidates = pipeline.candidates(&group).await.unwrap();
    let result = pipeline.download(&candidates, &NoopSink).await.unwrap();

    assert!(result.rejected);
    let reason = result.reason.unwrap_or_default();
    assert!(
        reason.contains("скачивание с YouTube не удалось"),
        "the wrapper must survive: {reason}"
    );
    assert!(
        reason.contains("yt-dlp превысил таймаут"),
        "the cause must not be masked by the wrapper: {reason}"
    );
}

#[tokio::test]
async fn a_failed_candidate_source_is_reported_with_its_cause() {
    let dir = tempfile::tempdir().unwrap();
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(BrokenCandidates)],
    );
    let group = ReleaseGroup {
        primary: rel(SourceId::Soulseek),
        members: Vec::new(),
        sources: vec![SourceId::Soulseek],
        kind: GroupKind::Release,
    };

    let report = pipeline.candidates_reporting(&group).await;

    assert!(report.candidates.is_empty());
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].0, SourceId::Soulseek);
    assert!(report.errors[0].1.contains("soundcloud candidates"));
    assert!(report.errors[0].1.contains("нет доступных потоков"));
    let absence = report.absence_reason();
    assert!(absence.contains("нет доступных потоков"), "{absence}");
    assert!(absence.contains("soulseek"), "{absence}");
}

/// Every regular file under `root`, recursively; a missing root is empty.
fn library_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(library_files(&path));
        } else {
            found.push(path);
        }
    }
    found
}

#[tokio::test]
async fn an_existing_library_file_is_never_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg_in(dir.path());
    let release = rel(SourceId::Soulseek);
    let path = maxfetch::library::absolute_path(&cfg.library.path, &release, "flac");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"original").unwrap();
    let fake = Fake::flac(
        SourceId::Soulseek,
        vec![release],
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(cfg, Db::open_in_memory().unwrap(), vec![Box::new(fake)]);
    let groups = pipeline.search(&text_query("Get Lucky")).await.unwrap();
    let candidates = pipeline.candidates(&groups[0]).await.unwrap();
    let result = pipeline.download(&candidates, &NoopSink).await;
    assert!(result.is_err(), "must report the occupied path");
    assert_eq!(std::fs::read(path).unwrap(), b"original");
    assert!(pipeline.db().all_tracks().unwrap().is_empty());
}

#[tokio::test]
async fn repeated_download_reuses_only_an_intact_registered_recording() {
    let dir = tempfile::tempdir().unwrap();
    let release = rel(SourceId::Soulseek);
    let fake = Fake::flac(
        release.source,
        vec![release.clone()],
        quality(16, 44100),
        "sine_44100_s16.flac",
    );
    let mut candidate = fake.candidates(&release).await.unwrap().remove(0);
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(fake)],
    );
    let first = pipeline.download_one(&candidate, &NoopSink).await.unwrap();
    let original = std::fs::read(&first.path).unwrap();
    let tracks = pipeline.db().all_tracks().unwrap();
    let second = pipeline.download_one(&candidate, &NoopSink).await.unwrap();
    assert_eq!(second.path, first.path);
    assert_eq!(second.attempts, 0);
    assert!(!second.rejected);
    assert_eq!(second.quality, first.quality);
    assert_eq!(pipeline.db().all_tracks().unwrap(), tracks);

    candidate.release.isrc = Some("ZZ0000000000".into());
    assert!(pipeline.download_one(&candidate, &NoopSink).await.is_err());
    assert_eq!(std::fs::read(&first.path).unwrap(), original);
    candidate.release = release;
    std::fs::write(&first.path, b"not the registered file").unwrap();
    assert!(pipeline.download_one(&candidate, &NoopSink).await.is_err());
    assert_eq!(
        std::fs::read(&first.path).unwrap(),
        b"not the registered file"
    );
    std::fs::remove_file(&first.path).unwrap();
    assert!(pipeline.download_one(&candidate, &NoopSink).await.is_err());
    assert!(!first.path.exists());
    assert_eq!(pipeline.db().all_tracks().unwrap(), tracks);
}

#[tokio::test]
async fn soundcloud_keeps_unicode_album_and_track_number_from_embedded_mp3_tags() {
    use maxfetch::tags::{read_tags, write_tags};

    let dir = tempfile::tempdir().unwrap();
    let mut release = rel(SourceId::SoundCloud);
    release.album = None;
    release.track_no = None;
    let path = dir.path().join("input.mp3");
    std::fs::copy(fixture("sine_128k.mp3"), &path).unwrap();
    let mut tags = read_tags(&path).unwrap();
    tags.title = release.title.clone();
    tags.artist = release.artist.clone();
    tags.album = Some("(☆▽☆)".into());
    tags.track_no = Some(7);
    tags.source = release.source;
    write_tags(&path, &tags).unwrap();
    assert_eq!(read_tags(&path).unwrap().album, tags.album);

    let mut fake = Fake::flac(
        release.source,
        vec![release.clone()],
        lossy_quality(96, 44100),
        "sine_128k.mp3",
    );
    fake.bytes = std::fs::read(path).unwrap();
    let candidate = fake.candidates(&release).await.unwrap().remove(0);
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(fake)],
    );
    let saved = pipeline.download_one(&candidate, &NoopSink).await.unwrap();
    assert!(saved.path.ends_with("(☆▽☆)/07 Get Lucky.mp3"), "{saved:?}");
    let saved_tags = read_tags(&saved.path).unwrap();
    assert_eq!(saved_tags.album, tags.album);
    assert_eq!(saved_tags.track_no, Some(7));
    let tracks = pipeline.db().all_tracks().unwrap();
    assert_eq!(tracks[0].album, tags.album);
    assert_eq!(tracks[0].track_no, Some(7));
    assert_eq!(Path::new(&tracks[0].path), saved.path);
}
