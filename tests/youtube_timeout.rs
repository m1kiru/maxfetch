#![cfg(unix)]

//! `yt-dlp` is an external binary that can stall on a bad network read, so
//! every call is bounded by `download.timeout_sec`. These cases live in their
//! own test binary: they write an executable stub, and two tests doing that in
//! parallel can race the kernel into `ETXTBSY`, which is unrelated to what is
//! under test.

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use maxfetch::config::Config;
use maxfetch::fetch::NoopSink;
use maxfetch::model::{Candidate, Locator, Quality, Release, SourceId};
use maxfetch::sources::youtube::YoutubeSource;
use maxfetch::sources::{Query, Source};

/// A `yt-dlp` that sleeps far past any reasonable timeout.
fn hanging_source(timeout_sec: u64) -> (tempfile::TempDir, YoutubeSource) {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("yt-dlp");
    std::fs::write(&binary, "#!/bin/sh\nexec sleep 300\n").unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = Config::default();
    config.youtube.yt_dlp_path = binary.to_str().unwrap().into();
    config.download.timeout_sec = timeout_sec;
    let source = YoutubeSource::new(&config.youtube, &config.media, &config.download);
    (dir, source)
}

fn candidate() -> Candidate {
    Candidate {
        source: SourceId::Youtube,
        release: Release {
            title: "Get Lucky".into(),
            artist: "Daft Punk".into(),
            album: None,
            track_no: None,
            duration_sec: None,
            isrc: None,
            year: None,
            source: SourceId::Youtube,
            source_item_id: "abc123".into(),
        },
        quality: Quality::default(),
        size_bytes: None,
        locator: Locator::Youtube {
            url: "https://www.youtube.com/watch?v=abc123".into(),
            video_id: "abc123".into(),
        },
    }
}

#[tokio::test]
async fn a_hanging_metadata_call_is_killed_at_the_configured_timeout() {
    let (_dir, source) = hanging_source(1);
    let started = Instant::now();
    let err = source
        .search(&Query {
            text: Some("anything".into()),
            ..Query::default()
        })
        .await
        .unwrap_err();
    assert!(
        format!("{err}").contains("превысил таймаут"),
        "a hanging call must report the timeout: {err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the call must return when the timeout fires, not when yt-dlp exits"
    );
}

#[tokio::test]
async fn a_hanging_download_is_killed_at_the_configured_timeout() {
    let (dir, source) = hanging_source(1);
    let dest = dir.path().join("out.flac");
    let started = Instant::now();
    let err = source
        .download(&candidate(), &dest, &NoopSink)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("превысил таймаут"),
        "a hanging download must report the timeout: {err:#}"
    );
    assert!(!dest.exists(), "a killed download writes nothing");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the download must return when the timeout fires"
    );
}

#[tokio::test]
async fn a_hanging_download_reports_the_timeout_in_the_plain_message() {
    let (dir, source) = hanging_source(1);
    let dest = dir.path().join("out.flac");
    let err = source
        .download(&candidate(), &dest, &NoopSink)
        .await
        .unwrap_err();
    // The pipeline stores `reason` as `format!("{err:#}")`, but the wrapper is
    // also read directly by callers that show only `Display`, so the cause has
    // to be inside the message itself, not only in the alternate form.
    let plain = format!("{err}");
    assert!(
        plain.contains("превысил таймаут"),
        "the wrapper must carry the yt-dlp timeout in its own text: {plain}"
    );
    assert!(
        plain.contains("скачивание с YouTube не удалось"),
        "the Russian wrapper must stay readable: {plain}"
    );
}

#[tokio::test]
async fn the_child_is_gone_after_the_timeout_fires() {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("yt-dlp");
    let pidfile = dir.path().join("pid");
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 300\n",
            pidfile.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = Config::default();
    config.youtube.yt_dlp_path = binary.to_str().unwrap().into();
    config.download.timeout_sec = 1;
    let source = YoutubeSource::new(&config.youtube, &config.media, &config.download);

    let err = source
        .search(&Query {
            text: Some("anything".into()),
            ..Query::default()
        })
        .await
        .unwrap_err();
    assert!(format!("{err}").contains("превысил таймаут"), "{err}");

    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // Poll with the async timer: a blocking `thread::sleep` would starve the
    // runtime that reaps the killed child, leaving it as a zombie.
    let alive = || std::path::Path::new(&format!("/proc/{pid}")).exists();
    for _ in 0..50 {
        if !alive() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("yt-dlp (pid {pid}) outlived the timeout");
}
