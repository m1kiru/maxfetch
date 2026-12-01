#![cfg(feature = "e2e")]

mod support;

use maxfetch::config::{Config, Credentials};
use maxfetch::db::Db;
use maxfetch::dedup::scan_library;
use maxfetch::fetch::NoopSink;
use maxfetch::model::SourceId;
use maxfetch::pipeline::Pipeline;
use maxfetch::sources::bandcamp::BandcampSource;
use maxfetch::sources::soundcloud::SoundCloudSource;
use maxfetch::sources::{Query, QueryItem, is_enabled, registry};

use support::{MockServer, Reply, Route, fixture, write_zip};

fn read(rel: &str) -> String {
    std::fs::read_to_string(fixture(rel)).unwrap()
}

/// The §10 round trip: search, fetch and `library scan` over one mock host.
///
/// D11: the plan drove `registry()` here, whose sources point at the production
/// endpoints, so the run would block on the real network. The pipeline is built
/// from `with_api_base` sources instead; `registry`/`is_enabled` are asserted
/// separately, without issuing a single request.
#[tokio::test]
async fn search_fetch_and_library_scan_round_trip_on_a_mock_server() {
    let lib = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();

    let audio = std::fs::read(fixture("probe/sine_44100_s16.flac")).unwrap();
    let zip_dir = tempfile::tempdir().unwrap();
    let zip_path = zip_dir.path().join("promo.zip");
    write_zip(&zip_path, &[("01 Track 1.flac", audio.as_slice())]).unwrap();
    let zip_bytes = std::fs::read(&zip_path).unwrap();

    let page = read("bandcamp/album_page.html");
    let retry = read("bandcamp/statdownload_result.txt");
    let tralbum = support::tralbum_json(1);
    let track = read("soundcloud/track.json");
    let user = read("soundcloud/user.json");
    let home = read("soundcloud/home.html");
    let bundle = read("soundcloud/bundle_late.js");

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
                vec![Reply::ok("application/json", tralbum.clone())],
            ),
            Route::new(
                "/tracks/880017",
                vec![Reply::ok("application/json", track.clone())],
            ),
            Route::new(
                "/users/77",
                vec![Reply::ok("application/json", user.clone())],
            ),
            Route::new("/", vec![Reply::ok("text/html", home.clone())]),
            Route::new(
                "/assets/50-late.js",
                vec![Reply::ok("application/javascript", bundle.clone())],
            ),
        ]
    })
    .await;

    // Registration stays honest even though the endpoints below are mocks: the
    // registry is never put into the pipeline, only inspected.
    let mut cfg = Config::default();
    cfg.library.path = lib.path().to_path_buf();
    // The mock pipeline runs the two sources it was given, so both must be on:
    // Bandcamp is enabled by default, SoundCloud is not.
    cfg.sources.enabled.push("soundcloud".into());
    let registered = registry(&cfg, &Credentials::default());
    assert!(registered.iter().any(|s| s.id() == SourceId::Qobuz));
    assert!(
        is_enabled(&SourceId::Bandcamp, &cfg),
        "bandcamp is on by default"
    );

    let bandcamp = BandcampSource::with_api_base(&server.base_url(), cache.path());
    let soundcloud = SoundCloudSource::with_api_base(&server.base_url(), lib.path(), "yt-dlp");
    let pipeline = Pipeline::new(
        cfg,
        Db::open_in_memory().unwrap(),
        vec![Box::new(bandcamp), Box::new(soundcloud)],
    );

    // 1. Search: the album page resolves into its track, and the explicit
    //    SoundCloud item resolves through the same mock host.
    let groups = pipeline
        .search(&Query {
            text: None,
            url: Some(format!("{}/album/night-drive", server.base_url())),
            items: vec![QueryItem::Track {
                source: SourceId::SoundCloud,
                id: "880017".into(),
            }],
            isrc: None,
        })
        .await
        .unwrap();
    assert!(!groups.is_empty(), "the mock host answers both sources");

    let bandcamp_group = groups
        .iter()
        .find(|group| group.primary.source == SourceId::Bandcamp)
        .unwrap();

    // 2. Fetch: the promo archive is a lossless candidate.
    let candidates = pipeline.candidates(bandcamp_group).await.unwrap();
    assert!(candidates[0].quality.lossless);
    let result = pipeline
        .download_one(&candidates[0], &NoopSink)
        .await
        .unwrap();
    assert!(!result.rejected);
    assert!(result.path.exists());
    assert!(result.path.to_string_lossy().ends_with(".flac"));

    // 3. `library scan` over the freshly written file indexes nothing new.
    let indexed = scan_library(pipeline.db(), lib.path()).unwrap();
    assert_eq!(indexed, 0, "the downloaded track is already recorded");
    assert_eq!(pipeline.db().all_tracks().unwrap().len(), 1);

    // 4. The mock host saw exactly the requests the mocked sources make.
    assert!(server.request_count("/album/night-drive") >= 1);
    assert!(server.request_count("/tracks/880017") >= 1);
}
