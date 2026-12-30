use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use maxfetch::config::SoundCloudCredentials;
use maxfetch::fetch::{NoopSink, ProgressSink};
use maxfetch::model::{Container, Locator, Quality, Release, SourceId};
use maxfetch::quality::rank_candidates;
use maxfetch::sources::Source;

/// Counts `on_finished` calls so a double report is visible.
struct CountingSink {
    finished: Arc<AtomicUsize>,
}

impl ProgressSink for CountingSink {
    fn on_progress(&self, _transferred: u64, _total: Option<u64>) {}

    fn on_finished(&self, _transferred: u64) {
        self.finished.fetch_add(1, Ordering::SeqCst);
    }
}
use maxfetch::sources::soundcloud::{
    SoundCloudFormat, SoundCloudSource, parse_track, parse_ytdlp_json,
};

fn fixture(rel: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/soundcloud/{}",
        env!("CARGO_MANIFEST_DIR"),
        rel
    ))
    .unwrap()
}

fn fake_ytdlp() -> String {
    let path = format!(
        "{}/tests/fixtures/soundcloud/fake_ytdlp.sh",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

fn release() -> Release {
    Release {
        title: "Ambient One".into(),
        artist: "Test Artist".into(),
        album: None,
        track_no: None,
        duration_sec: Some(214.0),
        isrc: Some("DEP960300042".into()),
        year: None,
        source: SourceId::SoundCloud,
        source_item_id: "123456789".into(),
    }
}

#[test]
fn the_original_json_is_parsed_as_lossless() {
    let orig = parse_ytdlp_json(&fixture("ytdlp_original.json")).unwrap();
    assert_eq!(orig.ext, "flac");
    assert_eq!(orig.format_id, "original");
    assert_eq!(orig.sample_rate, Some(44100));
    assert_eq!(orig.bit_depth, Some(24));
    assert_eq!(orig.bitrate_kbps, None);
    assert!(orig.lossless);
}

#[test]
fn a_lossy_original_json_is_not_lossless() {
    let json = r#"{ "url": "https://cf-media.sndcdn.com/x.mp3", "ext": "mp3", "vcodec": "none", "acodec": "mp3", "abr": 256, "asr": 44100, "format_id": "http_mp3" }"#;
    let orig = parse_ytdlp_json(json).unwrap();
    assert!(!orig.lossless);
    assert_eq!(orig.bitrate_kbps, Some(256));
    assert_eq!(orig.bit_depth, None);
}

#[test]
fn the_original_candidate_is_lossless_and_keeps_the_isrc() {
    let src = SoundCloudSource::without_credentials();
    let orig = parse_ytdlp_json(&fixture("ytdlp_original.json")).unwrap();
    let cand = src.original_candidate(&release(), &orig);
    assert!(cand.quality.lossless);
    assert_eq!(cand.quality.container, Container::Flac);
    assert_eq!(cand.quality.bit_depth, Some(24));
    assert_eq!(cand.release.isrc.as_deref(), Some("DEP960300042"));
    assert!(matches!(
        cand.locator,
        Locator::SoundCloud { ref track_id, format: SoundCloudFormat::Original } if track_id == "123456789"
    ));
}

#[test]
fn the_original_outranks_the_aac_transcode() {
    let src = SoundCloudSource::without_credentials();
    let orig = parse_ytdlp_json(&fixture("ytdlp_original.json")).unwrap();
    let lossless = src.original_candidate(&release(), &orig);
    let aac = src
        .aac_candidate(&release())
        .expect("the fixture carries an aac_160k transcode");
    let ranked = rank_candidates(&[aac.clone(), lossless]);
    assert_eq!(ranked.len(), 2);
    assert!(ranked[0].quality.lossless);
    assert_eq!(ranked[0].quality.bit_depth, Some(24));
    assert_eq!(ranked[1], aac);
    assert!(matches!(
        aac.locator,
        Locator::SoundCloud {
            format: SoundCloudFormat::Aac160,
            ..
        }
    ));
}

#[tokio::test]
async fn the_original_needs_a_token() {
    let src = SoundCloudSource::without_credentials();
    let err = src
        .original_download("https://soundcloud.com/test-artist/ambient-one")
        .await
        .unwrap_err();
    assert!(format!("{err}").contains("только с авторизацией"));
}

#[tokio::test]
async fn the_fake_ytdlp_yields_a_probed_lossless_file() {
    let src = SoundCloudSource::with_ytdlp(
        SoundCloudCredentials {
            client_id: "cid".into(),
            oauth_token: "tok".into(),
        },
        fake_ytdlp(),
    );
    let orig = src
        .original_download("https://soundcloud.com/test-artist/ambient-one")
        .await
        .unwrap();
    let cand = src.original_candidate(&release(), &orig);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("track.flac");
    src.download_original(&cand, &dest, &NoopSink)
        .await
        .unwrap();
    let probed = maxfetch::probe::probe(&dest).unwrap();
    assert!(probed.container.is_lossless());
    assert_eq!(probed.sample_rate, Some(44100));
}

#[tokio::test]
async fn a_track_without_an_original_still_offers_aac() {
    let src = SoundCloudSource::without_credentials();
    let track = parse_track(&fixture("track_lossless.json")).unwrap();
    let rel = src.release_from_track(&track);
    let aac = src.aac_candidate(&rel).unwrap();
    assert_eq!(
        aac.quality,
        Quality {
            lossless: false,
            container: Container::M4aAac,
            bit_depth: None,
            sample_rate: None,
            bitrate_kbps: Some(160)
        }
    );
}

#[tokio::test]
async fn an_empty_oauth_token_is_treated_as_no_token() {
    let src = SoundCloudSource::with_ytdlp(
        SoundCloudCredentials {
            client_id: "cid".into(),
            oauth_token: String::new(),
        },
        fake_ytdlp(),
    );
    assert!(!src.capabilities().lossless);
    let err = src
        .original_download("https://soundcloud.com/test-artist/ambient-one")
        .await
        .unwrap_err();
    assert!(format!("{err}").contains("только с авторизацией"));
}

#[tokio::test]
async fn an_original_locator_downloads_through_the_oauth_path() {
    // D4: an `Original` locator reaching `Source::download` must take the
    // authenticated yt-dlp path, not the `bestaudio` preset without OAuth.
    let finished = Arc::new(AtomicUsize::new(0));
    let sink = CountingSink {
        finished: finished.clone(),
    };
    let src = SoundCloudSource::with_ytdlp(
        SoundCloudCredentials {
            client_id: "cid".into(),
            oauth_token: "tok".into(),
        },
        fake_ytdlp(),
    );
    let orig = src
        .original_download("https://soundcloud.com/test-artist/ambient-one")
        .await
        .unwrap();
    let cand = src.original_candidate(&release(), &orig);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("track.flac");
    src.download(&cand, &dest, &sink).await.unwrap();
    assert_eq!(
        finished.load(Ordering::SeqCst),
        1,
        "the download reports finished exactly once"
    );
    let probed = maxfetch::probe::probe(&dest).unwrap();
    assert!(probed.container.is_lossless());
    assert_eq!(probed.sample_rate, Some(44100));
}

#[tokio::test]
async fn a_track_with_an_original_lists_it_before_the_aac_fallback() {
    // DIK-57: the candidate list keeps the lossless original first and the
    // 160k AAC transcode second, so the pipeline can fall back when the
    // original download fails.
    let src = SoundCloudSource::with_ytdlp(
        SoundCloudCredentials {
            client_id: "cid".into(),
            oauth_token: "tok".into(),
        },
        fake_ytdlp(),
    );
    let track = parse_track(&fixture("track_progressive.json")).unwrap();
    let rel = src.release_from_track(&track);
    let candidates = src
        .candidates_from_transcodings(&rel, &track.transcodings)
        .unwrap();
    assert_eq!(candidates.len(), 2, "original plus the AAC fallback");
    assert!(
        matches!(
            candidates[0].locator,
            Locator::SoundCloud {
                format: SoundCloudFormat::Original,
                ..
            }
        ),
        "the lossless original comes first"
    );
    assert_eq!(
        candidates[1].locator,
        Locator::SoundCloud {
            track_id: "880018".into(),
            format: SoundCloudFormat::Aac160
        }
    );
}

#[tokio::test]
async fn a_track_without_an_oauth_token_lists_only_the_aac_fallback() {
    let src = SoundCloudSource::without_credentials();
    let track = parse_track(&fixture("track_progressive.json")).unwrap();
    let rel = src.release_from_track(&track);
    let candidates = src
        .candidates_from_transcodings(&rel, &track.transcodings)
        .unwrap();
    assert_eq!(
        candidates.len(),
        1,
        "the OAuth-only original is not offered without a token"
    );
    assert!(matches!(
        candidates[0].locator,
        Locator::SoundCloud {
            format: SoundCloudFormat::Aac160,
            ..
        }
    ));
}

#[tokio::test]
async fn a_track_with_no_usable_transcoding_is_an_error() {
    let src = SoundCloudSource::without_credentials();
    let err = src
        .candidates_from_transcodings(&release(), &[])
        .unwrap_err();
    assert!(format!("{err}").contains("нет доступных потоков"));
}

#[test]
fn missing_account_and_unknown_streams_have_distinct_diagnostics() {
    let src = SoundCloudSource::without_credentials();
    let track = parse_track(&fixture("track_progressive.json")).unwrap();
    let mut stream = track.transcodings[0].clone();
    stream.protocol = "progressive".into();
    let error = src
        .candidates_from_transcodings(&release(), &[stream.clone()])
        .unwrap_err();
    assert!(error.to_string().contains("авторизац"), "{error}");
    stream.protocol = "unknown".into();
    let error = src
        .candidates_from_transcodings(&release(), &[stream])
        .unwrap_err();
    assert!(error.to_string().contains("не поддержива"), "{error}");
}
