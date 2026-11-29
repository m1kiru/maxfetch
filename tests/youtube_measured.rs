#![cfg(unix)]

//! `YoutubeSource` downloads the best WebM stream and remuxes it to Ogg Opus,
//! so the claim taken from `yt-dlp` describes a different container than the
//! file the pipeline probes. `download_measured` closes that gap by reporting
//! the quality of the finished file.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use maxfetch::config::Config;
use maxfetch::fetch::NoopSink;
use maxfetch::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use maxfetch::probe::probe;
use maxfetch::quality::is_worse_than_claim;
use maxfetch::sources::Source;
use maxfetch::sources::youtube::YoutubeSource;

/// A 30 second Opus-in-WebM file, the shape `yt-dlp` hands over. Long enough
/// that container overhead is a small part of the file size.
fn webm_source(dir: &Path) -> PathBuf {
    let out = dir.join("source.webm");
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-y", "-f", "lavfi", "-i"])
        .arg("sine=frequency=440:duration=30:sample_rate=48000")
        .args(["-vn", "-c:a", "libopus", "-b:a", "131k"])
        .arg(&out)
        .status()
        .expect("spawn ffmpeg to build the webm input");
    assert!(status.success(), "preparing the webm input failed");
    out
}

/// A `yt-dlp` stub that copies `payload` to the output template the source
/// passes with `-o`.
fn source_with(payload: &Path, ffmpeg: &str) -> (tempfile::TempDir, YoutubeSource) {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("yt-dlp");
    let script = format!(
        "#!/bin/sh\nset -eu\nout=\"${{4%.%(ext)s}}.webm\"\ncp '{payload}' \"$out\"\n",
        payload = payload.display()
    );
    std::fs::write(&binary, script).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = Config::default();
    config.youtube.yt_dlp_path = binary.to_str().unwrap().into();
    config.media.ffmpeg_path = ffmpeg.into();
    let source = YoutubeSource::new(&config.youtube, &config.media, &config.download);
    (dir, source)
}

fn candidate(claim_kbps: u32) -> Candidate {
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
        quality: Quality {
            lossless: false,
            container: Container::Webm,
            bit_depth: None,
            sample_rate: Some(48000),
            bitrate_kbps: Some(claim_kbps),
        },
        size_bytes: None,
        locator: Locator::Youtube {
            url: "https://www.youtube.com/watch?v=abc123".into(),
            video_id: "abc123".into(),
        },
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn download_measured_reports_the_remuxed_bitrate_not_the_webm_claim() {
    let fixtures = tempfile::tempdir().unwrap();
    let webm = webm_source(fixtures.path());
    let claim = probe(&webm)
        .unwrap()
        .bitrate_kbps
        .expect("a bitrate in the webm header");

    let (dir, source) = source_with(&webm, "ffmpeg");
    let dest = dir.path().join("out.part");

    let measured = source
        .download_measured(&candidate(claim), &dest, &NoopSink)
        .await
        .unwrap()
        .expect("the finished file can be measured");

    assert_eq!(measured.container, Container::Opus);
    assert_eq!(measured.sample_rate, Some(48000));
    let measured_kbps = measured.bitrate_kbps.expect("a bitrate in the remux");

    // Both numbers describe the same audio in different containers, so they
    // differ by container overhead rather than by an encoding decision.
    let drift = i64::from(measured_kbps) - i64::from(claim);
    assert!(
        drift.abs() <= 2,
        "the remuxed {measured_kbps} kbps must sit within container overhead of the {claim} kbps WebM claim"
    );

    // Probe against probe is the comparison the pipeline makes once the claim
    // is measured, and the reduced tolerance covers it.
    assert!(
        !is_worse_than_claim(&measured, &measured),
        "a measured claim must never contradict itself"
    );
    assert_eq!(&std::fs::read(&dest).unwrap()[..4], b"OggS");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unprobeable_result_has_no_measured_claim() {
    let dir = tempfile::tempdir().unwrap();
    let garbage = dir.path().join("garbage.webm");
    std::fs::write(&garbage, b"not a container any probe can read").unwrap();
    let (out_dir, source) = source_with(&garbage, "/nonexistent/ffmpeg");
    let dest = out_dir.path().join("out.part");

    let measured = source
        .download_measured(&candidate(131), &dest, &NoopSink)
        .await
        .unwrap();

    assert!(
        measured.is_none(),
        "a failed probe must fall back to the candidate's claim"
    );
    assert!(dest.exists(), "the bytes themselves are still written");
}
