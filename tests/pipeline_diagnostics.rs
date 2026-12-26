//! Diagnostics: what the pipeline threw away must stay visible.
//!
//! The rejection decisions were previously invisible: a candidate dropped by
//! the lossless ranking rule or by the probe verification disappeared without
//! a trace, so the user could not tell why a source was not used. These tests
//! pin the collected reasons, not the selection semantics.

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use maxfetch::config::Config;
use maxfetch::db::Db;
use maxfetch::fetch::{NoopSink, ProgressSink};
use maxfetch::matching::{GroupKind, ReleaseGroup};
use maxfetch::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use maxfetch::pipeline::Pipeline;
use maxfetch::sources::{AuthState, Capabilities, Query, Source};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/probe")
        .join(name)
}

fn flac_bytes(name: &str) -> Vec<u8> {
    std::fs::read(fixture(name)).expect("reading a probe fixture")
}

/// Every fake id is listed explicitly: `sources::enabled_in` is a pure filter,
/// so an id missing from the list would silently drop the fake from the run.
fn cfg_in(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.library.path = dir.join("library");
    cfg.sources.enabled = vec!["soulseek".into(), "qobuz".into()];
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

fn lossless_quality(bit_depth: u8, sample_rate: u32) -> Quality {
    Quality {
        lossless: true,
        container: Container::Flac,
        bit_depth: Some(bit_depth),
        sample_rate: Some(sample_rate),
        bitrate_kbps: None,
    }
}

fn lossy_quality(kbps: u32) -> Quality {
    Quality {
        lossless: false,
        container: Container::Mp3,
        bit_depth: None,
        sample_rate: Some(44_100),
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
        other => Locator::Spotify {
            track_id: other.as_str().to_string(),
        },
    }
}

fn group(source: SourceId) -> ReleaseGroup {
    ReleaseGroup {
        primary: rel(source),
        members: vec![rel(SourceId::Soulseek), rel(SourceId::Qobuz)],
        sources: vec![SourceId::Qobuz, SourceId::Soulseek],
        kind: GroupKind::Release,
    }
}

/// One candidate per source, with the bytes its `download` writes out.
struct Fake {
    id: SourceId,
    quality: Quality,
    bytes: Vec<u8>,
    auth: AuthState,
}

impl Fake {
    fn flac(id: SourceId, quality: Quality, fixture_name: &str) -> Fake {
        Fake {
            id,
            quality,
            bytes: flac_bytes(fixture_name),
            auth: AuthState::NotNeeded,
        }
    }

    fn with_auth(mut self, auth: AuthState) -> Fake {
        self.auth = auth;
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
            lossless: self.quality.lossless,
            needs_auth: false,
        }
    }

    fn auth_state(&self) -> AuthState {
        self.auth.clone()
    }

    async fn search(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        Ok(Vec::new())
    }

    async fn resolve(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
        Ok(Vec::new())
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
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
        _sink: &dyn maxfetch::fetch::ProgressSink,
    ) -> anyhow::Result<()> {
        std::fs::write(dest, &self.bytes)?;
        Ok(())
    }
}

fn with_policy(dir: &Path, policy: &str) -> Config {
    let raw = format!("[download]\nquality_policy = '{policy}'");
    let parsed: Config = toml::from_str(&raw).unwrap();
    let mut config = cfg_in(dir);
    config.download = parsed.download;
    config
}

fn mp3() -> Fake {
    Fake::flac(SourceId::Qobuz, lossy_quality(96), "sine_128k.mp3")
}

#[derive(Default)]
struct Consent(std::sync::atomic::AtomicUsize);

#[async_trait]
impl ProgressSink for Consent {
    async fn confirm_lossy(&self, candidate: &Candidate, reason: &str) -> bool {
        assert!(!candidate.quality.lossless);
        assert!(reason.contains("lossless"));
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        true
    }

    fn on_progress(&self, _: u64, _: Option<u64>) {}

    fn on_finished(&self, _: u64) {}
}

#[tokio::test]
async fn ask_confirms_once_for_all_lossy_attempts_but_never_for_a_good_flac() {
    for (lossless, expected) in [(true, 0), (false, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let first = if lossless {
            Fake::flac(
                SourceId::Soulseek,
                lossless_quality(16, 44_100),
                "sine_44100_s16.flac",
            )
        } else {
            Fake::flac(SourceId::Soulseek, lossy_quality(320), "sine_128k.mp3")
        };
        let pipeline = Pipeline::new(
            with_policy(dir.path(), "ask"),
            Db::open_in_memory().unwrap(),
            vec![Box::new(mp3()), Box::new(first)],
        );
        let candidates = pipeline.candidates(&group(SourceId::Qobuz)).await.unwrap();
        let consent = Consent::default();
        let result = pipeline.download(&candidates, &consent).await.unwrap();
        assert_eq!(
            consent.0.load(std::sync::atomic::Ordering::SeqCst),
            expected
        );
        assert_eq!(result.attempts, 1 + expected);
        assert!(result.path.is_file());
        assert_eq!(result.quality.lossless, lossless);
        assert_eq!(result.lossy_reason.is_some(), !lossless);
    }
}

#[tokio::test]
async fn best_saves_the_mp3_and_reason_after_a_bad_flac() {
    let dir = tempfile::tempdir().unwrap();
    let lying = Fake::flac(
        SourceId::Soulseek,
        lossless_quality(24, 96_000),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(mp3()), Box::new(lying)],
    );
    let report = pipeline
        .candidates_reporting(&group(SourceId::Soulseek))
        .await;
    assert_eq!(report.candidates.len(), 2);
    assert!(report.rejected.is_empty());
    let result = pipeline
        .download(&report.candidates, &NoopSink)
        .await
        .unwrap();
    assert!(result.path.is_file());
    assert_eq!(result.quality.container, Container::Mp3);
    assert_eq!(result.attempts, 2);
    assert!(result.rejected_reasons[0].contains("claimed"));
    let reason: String = pipeline
        .db()
        .conn()
        .query_row("SELECT reason FROM downloads", [], |row| row.get(0))
        .unwrap();
    assert!(reason.contains("lossless"), "{reason}");
    assert!(reason.contains("soulseek"), "{reason}");
}

#[tokio::test]
async fn strict_never_offers_or_downloads_a_lone_mp3() {
    let dir = tempfile::tempdir().unwrap();
    let pipeline = Pipeline::new(
        with_policy(dir.path(), "lossless_only"),
        Db::open_in_memory().unwrap(),
        vec![Box::new(mp3())],
    );
    let report = pipeline.candidates_reporting(&group(SourceId::Qobuz)).await;
    assert!(report.candidates.is_empty());
    assert!(report.absence_reason().contains("lossless_only"));
    let candidate = &report.rejected[0].0;
    let result = pipeline.download_one(candidate, &NoopSink).await.unwrap();
    assert_eq!(result.attempts, 0);
    assert!(result.path.as_os_str().is_empty());
}

#[tokio::test]
async fn ask_without_consent_does_not_start_the_transfer() {
    let dir = tempfile::tempdir().unwrap();
    let pipeline = Pipeline::new(
        with_policy(dir.path(), "ask"),
        Db::open_in_memory().unwrap(),
        vec![Box::new(mp3())],
    );
    let candidates = pipeline.candidates(&group(SourceId::Qobuz)).await.unwrap();
    let result = pipeline.download(&candidates, &NoopSink).await.unwrap();
    assert_eq!(result.attempts, 0);
    assert!(result.path.as_os_str().is_empty());
    assert!(pipeline.db().all_tracks().unwrap().is_empty());
}

#[tokio::test]
async fn candidate_report_preserves_rejected_with_reason() {
    let dir = tempfile::tempdir().unwrap();
    let lossless = Fake::flac(
        SourceId::Soulseek,
        lossless_quality(16, 44_100),
        "sine_44100_s16.flac",
    );
    let lossy = Fake::flac(SourceId::Qobuz, lossy_quality(128), "sine_128k.mp3");
    let pipeline = Pipeline::new(
        with_policy(dir.path(), "lossless_only"),
        Db::open_in_memory().unwrap(),
        vec![Box::new(lossless), Box::new(lossy)],
    );

    let report = pipeline
        .candidates_reporting(&group(SourceId::Soulseek))
        .await;

    assert_eq!(
        report.candidates.len(),
        1,
        "only the lossless candidate survives ranking"
    );
    assert!(report.candidates[0].quality.lossless);
    assert_eq!(report.candidates[0].source, SourceId::Soulseek);

    assert_eq!(
        report.rejected.len(),
        1,
        "the lossy candidate must be kept in the report"
    );
    let (dropped, reason) = &report.rejected[0];
    assert_eq!(dropped.source, SourceId::Qobuz);
    assert!(!dropped.quality.lossless);
    assert!(!reason.is_empty());
    assert!(
        reason.contains("lossless"),
        "the reason must name the lossless filter: {reason}"
    );
}

/// A candidate that claims lossless quality but measures worse must leave its
/// reason in `rejected_reasons`, not only in the last-attempt `reason`.
#[tokio::test]
async fn download_result_includes_probe_rejection_reason() {
    let dir = tempfile::tempdir().unwrap();
    // Claims 24/96, delivers a real 16/44.1 file: the probe must catch the lie.
    let lying = Fake::flac(
        SourceId::Soulseek,
        lossless_quality(24, 96_000),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(lying)],
    );
    let candidates = pipeline
        .candidates(&group(SourceId::Soulseek))
        .await
        .unwrap();
    assert_eq!(candidates.len(), 1);

    let result = pipeline.download(&candidates, &NoopSink).await.unwrap();

    assert!(result.rejected);
    assert_eq!(result.attempts, 1);
    assert_eq!(
        result.rejected_reasons.len(),
        1,
        "one rejected candidate, one collected reason"
    );
    let reason = &result.rejected_reasons[0];
    assert!(reason.contains("claimed"), "{reason}");
    assert!(reason.contains("measured"), "{reason}");
    assert_eq!(
        result.reason.as_deref(),
        Some(reason.as_str()),
        "the last-attempt reason and the collected log must agree"
    );
}

/// The reasons accumulate over the whole attempt list, in order: a soft skip
/// and a probe lie stay visible even after a later candidate succeeds.
///
/// The skip is exercised the way it happens in practice: a candidate was
/// offered while the source could still answer, but by download time its
/// credentials are gone — so the stale candidate heads the list, followed by
/// the report's own ranked candidates.
#[tokio::test]
async fn rejected_reasons_accumulate_across_attempts() {
    let dir = tempfile::tempdir().unwrap();
    // No longer able to answer: its candidate is stale by download time.
    let expired = Fake::flac(
        SourceId::Soulseek,
        lossless_quality(16, 44_100),
        "sine_44100_s16.flac",
    )
    .with_auth(AuthState::Missing);
    // Claims 24/96, delivers 16/44.1: the probe rejects it.
    let lying = Fake::flac(
        SourceId::Qobuz,
        lossless_quality(24, 96_000),
        "sine_44100_s16.flac",
    );
    // Claims what it delivers: the run ends in success.
    let honest = Fake::flac(
        SourceId::Qobuz,
        lossless_quality(16, 44_100),
        "sine_44100_s16.flac",
    );
    let pipeline = Pipeline::new(
        cfg_in(dir.path()),
        Db::open_in_memory().unwrap(),
        vec![Box::new(expired), Box::new(lying), Box::new(honest)],
    );

    // The expired source is never queried for candidates (`runnable_sources`
    // drops it before the query), so the report holds the two Qobuz candidates.
    let report = pipeline
        .candidates_reporting(&group(SourceId::Soulseek))
        .await;
    assert_eq!(
        report.candidates.len(),
        2,
        "only the runnable sources are asked for candidates"
    );

    let stale = Candidate {
        source: SourceId::Soulseek,
        release: rel(SourceId::Soulseek),
        quality: lossless_quality(16, 44_100),
        size_bytes: Some(1),
        locator: locator(SourceId::Soulseek),
    };
    let mut candidates = vec![stale];
    candidates.extend(report.candidates);
    assert_eq!(
        candidates.len(),
        3,
        "stale candidate first, then the ranked pair"
    );

    let result = pipeline.download(&candidates, &NoopSink).await.unwrap();

    // `rejected` means "at least one candidate was dropped", not "nothing was
    // delivered": the honest attempt still marks the result.
    assert!(
        result.rejected,
        "a skip and a probe lie mark the result even after a success"
    );
    assert!(
        !result.path.as_os_str().is_empty(),
        "the honest candidate must deliver the file"
    );
    assert_eq!(result.attempts, 3);
    // The sticky `reason` keeps the LAST rejection even after a success; the
    // collected log keeps the whole ordered history.
    assert_eq!(
        result.reason.as_deref(),
        Some(result.rejected_reasons[1].as_str()),
        "the last-attempt reason is the probe lie, not the earlier skip"
    );
    assert_eq!(
        result.rejected_reasons.len(),
        2,
        "the skip and the probe lie must both be collected: {:?}",
        result.rejected_reasons
    );
    assert!(
        result.rejected_reasons[0].contains("нет авторизации"),
        "{}",
        result.rejected_reasons[0]
    );
    assert!(
        result.rejected_reasons[1].contains("claimed")
            && result.rejected_reasons[1].contains("measured"),
        "{}",
        result.rejected_reasons[1]
    );
    assert_eq!(pipeline.db().all_tracks().unwrap().len(), 1);
}
