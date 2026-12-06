use maxfetch::config::ArchiveConfig;
use maxfetch::model::{Container, Locator, SourceId};
use maxfetch::sources::archive::{
    ArchiveFile, ArchiveSource, candidate_from_files, download_url, identifier_from_url,
    metadata_url, parse_files, parse_search_response, pick_best_file, quality_for_file,
    release_from_item, search_url, status_error,
};
use maxfetch::sources::{AuthState, Source};

/// A metadata answer of one audio item, as the Internet Archive sends it.
const ITEM_METADATA: &str = r#"{
    "created": 1300000000,
    "dir": "/27/items/gd1977-05-08",
    "files": [
        {"name": "gd1977-05-08.flac", "format": "16-bit FLAC", "size": "123456789",
         "length": "2100.5", "track": "1", "title": "Bertha", "source": "original"},
        {"name": "gd1977-05-08.mp3", "format": "128K MP3", "size": "20000000",
         "length": "2100.5", "track": "1", "title": "Bertha", "source": "derivative"},
        {"name": "gd1977-05-08.flac.md5", "format": "MD5", "size": "32"},
        {"name": "gd1977-05-08.jpg", "format": "JPEG Thumb", "size": "9876"}
    ],
    "metadata": {
        "identifier": "gd1977-05-08",
        "title": "Grateful Dead 1977-05-08",
        "creator": ["Grateful Dead"],
        "date": "1977-05-08",
        "collection": ["etree", "audio_music"],
        "mediatype": "audio"
    }
}"#;

/// An advanced-search answer, as the Internet Archive sends it.
const SEARCH_ANSWER: &str = r#"{
    "responseHeader": {"status": 0, "QTime": 11},
    "response": {
        "numFound": 2,
        "start": 0,
        "docs": [
            {"identifier": "gd1977-05-08", "title": "Grateful Dead 1977-05-08",
             "creator": ["Grateful Dead"], "date": "1977-05-08",
             "collection": ["etree"]},
            {"identifier": "gd1977-05-09", "title": "Grateful Dead 1977-05-09",
             "creator": "Grateful Dead", "date": ["1977"], "collection": "etree"}
        ]
    }
}"#;

#[test]
fn the_source_needs_no_account() {
    let source = ArchiveSource::new(&ArchiveConfig::default());
    assert_eq!(source.id(), SourceId::Archive);
    assert_eq!(source.auth_state(), AuthState::NotNeeded);
    let capabilities = source.capabilities();
    assert!(capabilities.audio);
    assert!(!capabilities.metadata_only);
    assert!(capabilities.lossless);
    assert!(!capabilities.needs_auth);
    assert_eq!(
        source.detail().as_deref(),
        Some("без учётной записи: lossless, когда файл есть в оригинале")
    );
}

#[test]
fn rate_limited_answer_is_an_error_not_a_panic() {
    // A failing status is an error with a readable cause, so the run continues
    // with the other sources instead of breaking.
    let error = std::panic::catch_unwind(|| status_error(429, "поиск"));
    let error = error.expect("the status handling never panics");
    let text = error.to_string();
    assert!(text.contains("Internet Archive"), "{text}");
    assert!(text.contains("429"), "{text}");
    assert!(text.contains("слишком много запросов"), "{text}");

    let busy = status_error(503, "поиск").to_string();
    assert!(busy.contains("503"), "{busy}");
}

#[test]
fn item_without_audio_has_no_candidates() {
    let body = r#"{
        "metadata": {"identifier": "a-text-book", "title": "A Book"},
        "files": [
            {"name": "a-text-book_djvu.txt", "format": "DjVuTXT", "size": "123456"},
            {"name": "a-text-book.pdf", "format": "Text PDF", "size": "654321"},
            {"name": "__ia_thumb.jpg", "format": "JPEG Thumb", "size": "9876"}
        ]
    }"#;
    let value: serde_json::Value = serde_json::from_str(body).unwrap();
    let files = parse_files(&value);
    assert_eq!(files.len(), 3);
    assert!(pick_best_file(&files).is_none());

    let release = release_from_item(&value, "a-text-book");
    assert!(candidate_from_files(&release, &files).is_none());
}

#[test]
fn array_fields_take_the_first_usable_value() {
    let body = r#"{"response": {"docs": [
        {"identifier": "first", "title": "First", "creator": ["Grateful Dead", "Jerry Garcia"],
         "date": ["1977-05-08", "1977"]},
        {"identifier": "second", "title": "Second", "creator": ["", "   ", "Nobody"],
         "date": ["not a date", "1999"]}
    ]}}"#;
    let releases = parse_search_response(body).expect("the answer parses");
    assert_eq!(releases.len(), 2);
    assert_eq!(releases[0].artist, "Grateful Dead");
    assert_eq!(releases[0].year, Some(1977));
    assert_eq!(releases[1].artist, "Nobody");
    assert_eq!(releases[1].year, Some(1999));
}

#[test]
fn the_search_answer_becomes_releases() {
    let releases = parse_search_response(SEARCH_ANSWER).expect("the answer parses");
    assert_eq!(releases.len(), 2);
    let release = &releases[0];
    assert_eq!(release.title, "Grateful Dead 1977-05-08");
    assert_eq!(release.artist, "Grateful Dead");
    assert_eq!(release.year, Some(1977));
    assert_eq!(release.source, SourceId::Archive);
    assert_eq!(release.source_item_id, "gd1977-05-08");
    assert_eq!(release.album, None);
    assert_eq!(release.track_no, None);
    assert_eq!(release.duration_sec, None);
    assert_eq!(releases[1].year, Some(1977));
}

#[test]
fn a_broken_search_answer_is_an_error() {
    assert!(parse_search_response("not json").is_err());
    assert!(parse_search_response("{}").is_err());
    let empty = parse_search_response(r#"{"response": {"numFound": 0, "docs": []}}"#)
        .expect("an empty answer parses");
    assert!(empty.is_empty());
}

#[test]
fn the_release_is_built_from_the_metadata() {
    let value: serde_json::Value = serde_json::from_str(ITEM_METADATA).unwrap();
    let release = release_from_item(&value, "gd1977-05-08");
    assert_eq!(release.title, "Grateful Dead 1977-05-08");
    assert_eq!(release.artist, "Grateful Dead");
    assert_eq!(release.year, Some(1977));
    assert_eq!(release.source, SourceId::Archive);
    assert_eq!(release.source_item_id, "gd1977-05-08");
    assert_eq!(release.duration_sec, None);

    // The metadata object itself is accepted as well.
    let fields = release_from_item(&value["metadata"], "gd1977-05-08");
    assert_eq!(fields, release);
}

#[test]
fn the_file_list_is_read_from_the_metadata() {
    let value: serde_json::Value = serde_json::from_str(ITEM_METADATA).unwrap();
    let files = parse_files(&value);
    assert_eq!(files.len(), 4);
    assert_eq!(files[0].name, "gd1977-05-08.flac");
    assert_eq!(files[0].format, "16-bit FLAC");
    assert_eq!(files[0].size, Some(123_456_789));
    assert_eq!(files[0].length, Some(2100.5));
    assert_eq!(files[0].source.as_deref(), Some("original"));
    assert_eq!(files[1].source.as_deref(), Some("derivative"));
    assert_eq!(files[2].length, None);
}

#[test]
fn the_original_flac_wins_over_the_derived_mp3() {
    let value: serde_json::Value = serde_json::from_str(ITEM_METADATA).unwrap();
    let files = parse_files(&value);
    let best = pick_best_file(&files).expect("the item carries audio");
    assert_eq!(best.name, "gd1977-05-08.flac");
    assert!(quality_for_file(&best).lossless);

    // An item whose only audio is the derived MP3 still offers it, but as the
    // lossy file it is.
    let derived = vec![files[1].clone()];
    let best = pick_best_file(&derived).expect("the item carries audio");
    assert_eq!(best.name, "gd1977-05-08.mp3");
    assert!(!quality_for_file(&best).lossless);
}

#[test]
fn the_quality_claims_only_the_container() {
    let flac = ArchiveFile {
        name: "gd1977-05-08.flac".to_string(),
        format: "24-bit FLAC".to_string(),
        size: None,
        length: None,
        source: None,
    };
    let quality = quality_for_file(&flac);
    assert!(quality.lossless);
    assert_eq!(quality.container, Container::Flac);
    // The Internet Archive states no bit depth, no sample rate and no bitrate.
    assert_eq!(quality.bit_depth, None);
    assert_eq!(quality.sample_rate, None);
    assert_eq!(quality.bitrate_kbps, None);

    let mp3 = ArchiveFile {
        name: "gd1977-05-08.mp3".to_string(),
        format: "VBR MP3".to_string(),
        size: None,
        length: None,
        source: Some("derivative".to_string()),
    };
    let quality = quality_for_file(&mp3);
    assert!(!quality.lossless);
    assert_eq!(quality.container, Container::Mp3);
}

#[test]
fn the_candidate_carries_the_file_and_its_length() {
    let value: serde_json::Value = serde_json::from_str(ITEM_METADATA).unwrap();
    let files = parse_files(&value);
    let release = release_from_item(&value, "gd1977-05-08");
    let candidate = candidate_from_files(&release, &files).expect("the item carries audio");
    assert_eq!(candidate.source, SourceId::Archive);
    assert_eq!(candidate.size_bytes, Some(123_456_789));
    assert!(candidate.quality.lossless);
    assert_eq!(candidate.release.duration_sec, Some(2100.5));
    assert_eq!(
        candidate.locator,
        Locator::Archive {
            identifier: "gd1977-05-08".to_string(),
            file_name: "gd1977-05-08.flac".to_string(),
        }
    );
}

#[test]
fn an_item_url_names_the_identifier() {
    assert_eq!(
        identifier_from_url("https://archive.org/details/gd1977-05-08").as_deref(),
        Some("gd1977-05-08")
    );
    assert_eq!(
        identifier_from_url("https://archive.org/details/gd1977-05-08/").as_deref(),
        Some("gd1977-05-08")
    );
    assert_eq!(
        identifier_from_url("https://archive.org/download/gd1977-05-08/gd1977-05-08.flac")
            .as_deref(),
        Some("gd1977-05-08")
    );
    assert_eq!(
        identifier_from_url("https://example.com/gd1977-05-08"),
        None
    );
    assert_eq!(
        identifier_from_url("https://web.archive.org/details/gd1977-05-08"),
        None,
        "a link of another service is not an item address"
    );
}

#[test]
fn the_urls_name_the_endpoints_of_the_internet_archive() {
    let search = search_url("grateful dead 1977", 25);
    assert!(
        search.starts_with("https://archive.org/advancedsearch.php?q="),
        "{search}"
    );
    assert!(search.contains("grateful%20dead%201977"), "{search}");
    assert!(search.contains("+AND+mediatype:audio"), "{search}");
    assert!(search.contains("fl[]=identifier"), "{search}");
    assert!(search.contains("rows=25"), "{search}");
    assert!(search.contains("output=json"), "{search}");

    assert_eq!(
        metadata_url("gd1977-05-08"),
        "https://archive.org/metadata/gd1977-05-08"
    );
    assert_eq!(
        download_url("gd1977-05-08", "gd1977-05-08.flac"),
        "https://archive.org/download/gd1977-05-08/gd1977-05-08.flac"
    );
    // The names the Internet Archive keeps are encoded before they go into
    // the URL.
    assert_eq!(
        download_url("gd1977-05-08", "Track 01.flac"),
        "https://archive.org/download/gd1977-05-08/Track%2001.flac"
    );
}
