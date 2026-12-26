mod support;

use maxfetch::config::Config;
use maxfetch::db::Db;
use maxfetch::fetch::NoopSink;
use maxfetch::matching::group_releases;
use maxfetch::model::{Locator, SourceId};
use maxfetch::pipeline::Pipeline;
use maxfetch::sources::bandcamp::BandcampSource;
use maxfetch::sources::soundcloud::SoundCloudSource;
use maxfetch::sources::{Query, QueryItem, Source};

use support::{MockServer, Reply, Route, fixture, write_zip};

fn read(rel: &str) -> String {
    std::fs::read_to_string(fixture(rel)).unwrap()
}

#[tokio::test]
async fn a_bandcamp_flac_wins_over_a_soundcloud_aac_track() {
    let audio = std::fs::read(fixture("probe/sine_44100_s16.flac")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let zip_path = dir.path().join("promo.zip");
    write_zip(&zip_path, &[("01 Neon.flac", audio.as_slice())]).unwrap();
    let zip_bytes = std::fs::read(&zip_path).unwrap();
    let page = read("bandcamp/album_page.html");
    let mut album: serde_json::Value = serde_json::from_str(&support::tralbum_json(1)).unwrap();
    album["tracks"][0]["title"] = "Neon".into();
    album["tracks"][0]["duration"] = 214.into();
    let retry = read("bandcamp/statdownload_result.txt");

    let server = MockServer::start_with(move |base: &str| {
        vec![
            Route::new(
                "/album/night-drive",
                vec![Reply::ok(
                    "text/html",
                    page.replace("https://nightwave.bandcamp.com", base),
                )],
            ),
            Route::new(
                "/album/night-drive/statdownload",
                vec![Reply::ok(
                    "text/plain",
                    retry.replace("https://nightwave.bandcamp.com", base),
                )],
            ),
            Route::new(
                "/download/album",
                vec![Reply::status(200, zip_bytes.clone())],
            ),
            Route::new(
                "/api/mobile/25/tralbum_details",
                vec![Reply::ok("application/json", album.to_string())],
            ),
            Route::new(
                "/tracks/880017",
                vec![Reply::ok("application/json", read("soundcloud/track.json"))],
            ),
            Route::new(
                "/users/77",
                vec![Reply::ok("application/json", read("soundcloud/user.json"))],
            ),
            Route::new(
                "/",
                vec![Reply::ok("text/html", read("soundcloud/home.html"))],
            ),
            Route::new(
                "/assets/50-late.js",
                vec![Reply::ok(
                    "application/javascript",
                    read("soundcloud/bundle_late.js"),
                )],
            ),
        ]
    })
    .await;

    let lib = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.library.path = lib.path().to_path_buf();
    cfg.sources.enabled.push("soundcloud".into());
    let cache = tempfile::tempdir().unwrap();
    let bandcamp = BandcampSource::with_api_base(&server.base_url(), cache.path());
    let soundcloud = SoundCloudSource::with_api_base(&server.base_url(), lib.path(), "yt-dlp");

    let db = Db::open_in_memory().unwrap();
    let album_query = Query {
        url: Some(format!("{}/album/night-drive", server.base_url())),
        ..Query::default()
    };
    let mut members = bandcamp.resolve(&album_query).await.unwrap();
    members.push(soundcloud_track());
    let groups = group_releases(members, 2.0);
    assert_eq!(groups.len(), 1);
    let p = Pipeline::new(cfg, db, vec![Box::new(bandcamp), Box::new(soundcloud)]);
    let candidates = p.candidates(&groups[0]).await.unwrap();
    assert!(candidates[0].quality.lossless);
    assert_eq!(candidates[0].source, SourceId::Bandcamp);
    assert!(candidates.iter().any(|c| c.source == SourceId::SoundCloud));
    let result = p.download_one(&candidates[0], &NoopSink).await.unwrap();
    assert!(!result.rejected);
    let tracks = p.db().all_tracks().unwrap();
    assert_eq!(tracks.len(), 1);
    assert!(tracks[0].lossless);
    assert_eq!(tracks[0].source, SourceId::Bandcamp);
    assert!(tracks[0].path.ends_with(".flac"));
}

fn soundcloud_track() -> maxfetch::model::Release {
    maxfetch::sources::soundcloud::parse_track(&read("soundcloud/track.json"))
        .unwrap()
        .release_from_track()
}

async fn soundcloud_server() -> MockServer {
    MockServer::start(vec![
        Route::new(
            "/tracks/880017",
            vec![Reply::ok("application/json", read("soundcloud/track.json"))],
        ),
        Route::new(
            "/users/77",
            vec![Reply::ok("application/json", read("soundcloud/user.json"))],
        ),
        Route::new(
            "/",
            vec![Reply::ok("text/html", read("soundcloud/home.html"))],
        ),
        Route::new(
            "/assets/50-late.js",
            vec![Reply::ok(
                "application/javascript",
                read("soundcloud/bundle_late.js"),
            )],
        ),
    ])
    .await
}

#[tokio::test]
async fn merged_releases_use_the_local_catalogue_id_or_skip_the_source() {
    let server = soundcloud_server().await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.sources.enabled = vec!["soundcloud".into()];
    let source = SoundCloudSource::with_api_base(&server.base_url(), dir.path(), "yt-dlp");
    let foreign = Query {
        items: vec![QueryItem::Track {
            source: SourceId::Spotify,
            id: "foreign-42".into(),
        }],
        ..Query::default()
    };
    assert!(source.resolve(&foreign).await.unwrap().is_empty());
    let pipeline = Pipeline::new(cfg, Db::open_in_memory().unwrap(), vec![Box::new(source)]);
    let local = soundcloud_track();
    let mut primary = local.clone();
    primary.source = SourceId::Spotify;
    primary.source_item_id = "foreign-42".into();
    let groups = group_releases(vec![primary.clone(), local.clone()], 2.0);
    assert_eq!(groups[0].primary.source, SourceId::Spotify);
    let report = pipeline.candidates_reporting(&groups[0]).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.candidates.len(), 1);
    assert_eq!(report.candidates[0].release, local);
    assert!(matches!(
        &report.candidates[0].locator,
        Locator::SoundCloud { track_id, .. } if track_id == "880017"
    ));
    let alone = group_releases(vec![primary], 2.0);
    let missing = pipeline.candidates_reporting(&alone[0]).await;
    assert!(missing.candidates.is_empty() && missing.errors.is_empty());
    assert_eq!(server.request_count("/tracks/foreign-42"), 0);
    assert_eq!(server.request_count("/tracks/880017"), 1);
}

#[tokio::test]
async fn a_soundcloud_only_run_records_an_honest_lossy_track() {
    let server = soundcloud_server().await;
    let lib = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    // WD2: the default config does not enable SoundCloud, so the only
    // registered source would be filtered out of the run.
    cfg.sources.enabled.push("soundcloud".into());
    cfg.library.path = lib.path().to_path_buf();
    cfg.youtube.yt_dlp_path = fixture("bin/fake-yt-dlp-lossy.sh")
        .to_str()
        .unwrap()
        .to_string();
    let soundcloud =
        SoundCloudSource::with_api_base(&server.base_url(), lib.path(), &cfg.youtube.yt_dlp_path);
    let db = Db::open_in_memory().unwrap();
    let p = Pipeline::new(cfg, db, vec![Box::new(soundcloud)]);
    let groups = p
        .search(&Query {
            text: None,
            url: None,
            items: vec![QueryItem::Track {
                source: SourceId::SoundCloud,
                id: "880017".into(),
            }],
            isrc: None,
        })
        .await
        .unwrap();
    let candidates = p.candidates(&groups[0]).await.unwrap();
    assert!(!candidates[0].quality.lossless);
    let result = p.download_one(&candidates[0], &NoopSink).await.unwrap();
    assert!(!result.rejected);
    let tracks = p.db().all_tracks().unwrap();
    assert_eq!(tracks[0].isrc.as_deref(), Some("DEP960300042"));
    assert!(!tracks[0].lossless, "the measured bytes are lossy");
    let comment = maxfetch::tags::read_tags(std::path::Path::new(&tracks[0].path))
        .unwrap()
        .quality_comment;
    assert!(comment.contains("source=lossy"));
    assert!(!comment.contains("source=lossless"));
}
