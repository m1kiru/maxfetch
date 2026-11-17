use maxfetch::model::SourceId;
use maxfetch::sources::beatport::{
    BeatportSource, display_title, length_ms_to_sec, release_from_track_json,
    release_meta_from_json, release_tracks_from_json,
};
use maxfetch::sources::{AuthState, Source};

fn fixture_json(name: &str) -> serde_json::Value {
    let raw = std::fs::read_to_string(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/beatport")
            .join(name),
    )
    .unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn length_ms_becomes_seconds() {
    assert_eq!(length_ms_to_sec(369000), 369.0);
    assert!((length_ms_to_sec(12345) - 12.345).abs() < 1e-9);
}

#[test]
fn display_title_joins_the_mix_name() {
    assert_eq!(
        display_title("Get Lucky", Some("Album Mix")),
        "Get Lucky (Album Mix)"
    );
    assert_eq!(display_title("Get Lucky", None), "Get Lucky");
    assert_eq!(display_title("Get Lucky", Some("")), "Get Lucky");
}

#[test]
fn track_json_maps_to_a_release_with_isrc_and_duration() {
    let v = fixture_json("track.json");
    let r = release_from_track_json(&v).unwrap();
    assert_eq!(r.title, "Get Lucky (Album Mix)");
    assert_eq!(r.artist, "Daft Punk");
    assert_eq!(r.album.as_deref(), Some("Random Access Memories"));
    assert_eq!(r.isrc.as_deref(), Some("FR123400001"));
    assert_eq!(r.duration_sec, Some(369.0));
    assert_eq!(r.year, Some(2013));
    assert_eq!(r.source, SourceId::Beatport);
    assert_eq!(r.source_item_id, "900001");
}

#[test]
fn missing_required_field_is_an_error() {
    let v = serde_json::json!({ "mix_name": "x" });
    assert!(release_from_track_json(&v).is_err());
}

#[test]
fn release_json_maps_to_release_metadata() {
    let meta = release_meta_from_json(&fixture_json("release.json")).unwrap();
    assert_eq!(meta.id, "1001");
    assert_eq!(meta.name, "Random Access Memories");
    assert_eq!(meta.label.as_deref(), Some("Daft Life"));
    assert_eq!(meta.catalog_number.as_deref(), Some("DRL0001"));
    assert_eq!(meta.publish_date.as_deref(), Some("2013-05-17"));
    assert_eq!(meta.track_count, Some(2));
}

#[test]
fn release_tracks_json_maps_to_an_album_tracklist() {
    let tracks = release_tracks_from_json(&fixture_json("release_tracks.json")).unwrap();
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].title, "Get Lucky (Album Mix)");
    assert_eq!(tracks[0].track_no, Some(8));
    assert_eq!(tracks[0].album.as_deref(), Some("Random Access Memories"));
    assert_eq!(tracks[0].source_item_id, "900001");
    assert_eq!(tracks[1].title, "Doin' it Right");
    assert_eq!(tracks[1].track_no, Some(9));
    assert_eq!(tracks[1].isrc.as_deref(), Some("FR123400002"));
    assert_eq!(tracks[1].duration_sec, Some(251.0));
    assert!(tracks.iter().all(|t| t.source == SourceId::Beatport));
}

#[test]
fn release_json_without_a_name_is_an_error() {
    let v = serde_json::json!({ "id": 1001 });
    assert!(release_meta_from_json(&v).is_err());
    let v = serde_json::json!({ "results": [{ "mix_name": "x" }] });
    assert!(release_tracks_from_json(&v).is_err());
}

// `assert_eq!` with a literal `false` is kept verbatim from the brief; the
// clippy lint below would otherwise be a new warning in a task file.
#[allow(clippy::bool_assert_comparison)]
#[test]
fn plain_credentials_are_ok_and_absent_ones_are_missing() {
    let with = BeatportSource::new(Some(maxfetch::config::BeatportCredentials {
        client_id: "a".into(),
        client_secret: "b".into(),
        username: String::new(),
        password: String::new(),
    }));
    assert_eq!(with.auth_state(), AuthState::Ok);
    let without = BeatportSource::new(Some(maxfetch::config::BeatportCredentials {
        client_id: String::new(),
        client_secret: String::new(),
        username: String::new(),
        password: String::new(),
    }));
    assert_eq!(without.auth_state(), AuthState::Missing);
    assert_eq!(without.id(), SourceId::Beatport);
    assert_eq!(without.capabilities().lossless, false);
}
