#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;

use maxfetch::config::Config;
use maxfetch::model::SourceId;
use maxfetch::sources::youtube::YoutubeSource;
use maxfetch::sources::{Query, Source};

fn source(args: &[&str], fixture: &str) -> (tempfile::TempDir, YoutubeSource) {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("yt-dlp");
    let mut script = format!("#!/bin/sh\nset -eu\ntest \"$#\" = {}\n", args.len());
    for arg in args {
        script.push_str(&format!("test \"$1\" = '{arg}'\nshift\n"));
    }
    script.push_str(&format!(
        "cat '{}/tests/fixtures/youtube/{fixture}'\n",
        env!("CARGO_MANIFEST_DIR")
    ));
    std::fs::write(&binary, script).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = Config::default();
    config.youtube.yt_dlp_path = binary.to_str().unwrap().into();
    let source = YoutubeSource::new(&config.youtube, &config.media, &config.download);
    (dir, source)
}

#[tokio::test]
async fn text_search_uses_ten_flat_results_and_maps_video_metadata() {
    let (_dir, source) = source(
        &["-J", "--flat-playlist", "ytsearch10:Daft Punk Get Lucky"],
        "playlist.json",
    );
    let releases = source
        .search(&Query {
            text: Some("Daft Punk Get Lucky".into()),
            ..Query::default()
        })
        .await
        .unwrap();
    assert_eq!(releases.len(), 2);
    assert_eq!(releases[0].source, SourceId::Youtube);
    assert_eq!(releases[0].source_item_id, "abc123");
    assert_eq!(releases[0].artist, "Daft Punk");
    assert_eq!(releases[0].title, "Get Lucky");
    assert_eq!(releases[0].duration_sec, Some(369.0));
}

#[tokio::test]
async fn playlist_url_search_still_uses_the_url_instead_of_text() {
    let url = "https://www.youtube.com/playlist?list=PL1";
    let (_dir, source) = source(&["-J", "--flat-playlist", url], "playlist.json");
    let releases = source
        .search(&Query {
            text: Some("ignored text".into()),
            url: Some(format!(" {url} ")),
            ..Query::default()
        })
        .await
        .unwrap();
    assert_eq!(releases.len(), 2);
    assert_eq!(releases[0].source_item_id, "abc123");
}

#[tokio::test]
async fn video_url_search_still_uses_single_video_metadata() {
    let url = "https://www.youtube.com/watch?v=abc123";
    let (_dir, source) = source(&["-J", url], "video.json");
    let releases = source
        .search(&Query {
            url: Some(url.into()),
            ..Query::default()
        })
        .await
        .unwrap();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].title, "Get Lucky");
    assert_eq!(releases[0].album.as_deref(), Some("Random Access Memories"));
}

#[tokio::test]
async fn resolve_still_rejects_a_text_only_query() {
    let (_dir, source) = source(&[], "playlist.json");
    assert!(
        source
            .resolve(&Query {
                text: Some("Daft Punk".into()),
                ..Query::default()
            })
            .await
            .is_err()
    );
}
