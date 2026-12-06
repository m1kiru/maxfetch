use maxfetch::model::{Container, SourceId};
use maxfetch::sources::jamendo::{
    JamendoTrack, album_url, candidate_from_track, format_of_download, parse_tracks,
    quality_for_format, release_from_track, search_url, track_id_from_url, track_url,
};

fn track(id: &str, format: Option<&str>) -> JamendoTrack {
    JamendoTrack {
        id: id.to_string(),
        name: "Test Track".to_string(),
        artist_name: "Test Artist".to_string(),
        album_name: Some("Test Album".to_string()),
        duration: Some(215.0),
        releasedate: Some("2019-05-06".to_string()),
        audiodownload_allowed: true,
        audiodownload: match format {
            Some(format) => format!(
                "https://prod-1.storage.jamendo.com/?track_id={id}&format={format}&download=true"
            ),
            None => String::new(),
        },
    }
}

#[test]
fn the_results_array_is_read() {
    let body = r#"{"results":[{"id":"1214936","name":"Song","duration":215,"artist_name":"Artist","album_name":"Album","releasedate":"2019-05-06","audiodownload_allowed":true,"audiodownload":"https://x/?track_id=1&format=flac"}],"headers":{"limit":10}}"#;
    let tracks = parse_tracks(body).unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].id, "1214936");
    assert_eq!(tracks[0].artist_name, "Artist");
    assert_eq!(tracks[0].album_name.as_deref(), Some("Album"));
    assert_eq!(tracks[0].duration, Some(215.0));
    assert!(tracks[0].audiodownload_allowed);
}

#[test]
fn an_empty_catalogue_is_not_an_error() {
    let tracks = parse_tracks(r#"{"results":[],"headers":{}}"#).unwrap();
    assert!(tracks.is_empty());
}

#[test]
fn a_malformed_answer_is_an_error() {
    assert!(parse_tracks("not json").is_err());
}

#[test]
fn an_error_answer_is_an_error() {
    let error = parse_tracks(r#"{"error":{"error_desc":"invalid client_id"}}"#).unwrap_err();
    assert!(error.to_string().contains("invalid client_id"));
}

#[test]
fn the_year_comes_from_the_release_date() {
    let release = release_from_track(&track("1", Some("flac")));
    assert_eq!(release.year, Some(2019));
    assert_eq!(release.source, SourceId::Jamendo);
    assert_eq!(release.source_item_id, "1");
    assert_eq!(release.duration_sec, Some(215.0));
    // Jamendo publishes no ISRC, so none is invented.
    assert_eq!(release.isrc, None);
}

#[test]
fn a_track_without_an_album_has_none() {
    let mut item = track("1", Some("flac"));
    item.album_name = None;
    assert_eq!(release_from_track(&item).album, None);
}

#[test]
fn tracks_without_download_permission_are_skipped() {
    let mut item = track("1", Some("flac"));
    item.audiodownload_allowed = false;
    assert!(candidate_from_track(&item).is_none());

    let mut item = track("2", None);
    item.audiodownload_allowed = true;
    assert!(candidate_from_track(&item).is_none());
}

#[test]
fn a_flac_track_is_lossless() {
    let candidate = candidate_from_track(&track("1", Some("flac"))).unwrap();
    assert!(candidate.quality.lossless);
    assert_eq!(candidate.quality.container, Container::Flac);
    // The catalogue states no bit depth and no sample rate.
    assert_eq!(candidate.quality.bit_depth, None);
    assert_eq!(candidate.quality.sample_rate, None);
    assert_eq!(candidate.source, SourceId::Jamendo);
}

#[test]
fn an_mp3_only_track_is_lossy() {
    let candidate = candidate_from_track(&track("1", Some("mp32"))).unwrap();
    assert!(!candidate.quality.lossless);
    assert_eq!(candidate.quality.container, Container::Mp3);
}

#[test]
fn an_unknown_format_is_not_lossless() {
    assert!(!quality_for_format(None).lossless);
    assert!(!quality_for_format(Some("ogg")).lossless);
    assert!(quality_for_format(Some("flac")).lossless);
}

#[test]
fn the_download_format_comes_from_the_query_string() {
    assert_eq!(
        format_of_download(
            "https://prod-1.storage.jamendo.com/?track_id=1&format=flac&download=true"
        )
        .as_deref(),
        Some("flac")
    );
    assert_eq!(format_of_download("https://x/download").as_deref(), None);
}

#[test]
fn the_search_url_carries_the_client_id_and_the_limit() {
    let url = search_url("client", "daft punk", 40);
    assert!(url.contains("client_id=client"));
    assert!(url.contains("limit=40"));
    assert!(url.contains("search=daft+punk"));
    assert!(url.contains("audiodlformat=flac"));
}

#[test]
fn the_limit_stays_inside_the_catalogue_bounds() {
    assert!(search_url("client", "x", 1000).contains("limit=200"));
    assert!(search_url("client", "x", 0).contains("limit=1"));
}

#[test]
fn the_track_and_album_urls_name_the_item() {
    assert!(track_url("client", "1214936").contains("id=1214936"));
    assert!(album_url("client", "77").contains("album_id=77"));
}

#[test]
fn a_track_url_is_recognised() {
    assert_eq!(
        track_id_from_url("https://www.jamendo.com/track/1214936").as_deref(),
        Some("1214936")
    );
    assert_eq!(
        track_id_from_url("https://www.jamendo.com/track/1214936/song").as_deref(),
        Some("1214936")
    );
    assert_eq!(
        track_id_from_url("https://www.jamendo.com/artist/1").as_deref(),
        None
    );
    assert_eq!(
        track_id_from_url("https://example.com/track/1").as_deref(),
        None
    );
}
