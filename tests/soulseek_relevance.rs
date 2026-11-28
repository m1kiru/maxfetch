//! Offline tests for the Soulseek search-relevance filter.
//!
//! A Soulseek search answers any peer that shared one word of the query, so
//! `is_relevant` decides which hits may become candidates. Everything here is
//! pure: no client, no socket.

use maxfetch::model::{Release, SourceId};
use maxfetch::sources::soulseek::{is_relevant, matches_query, strip_format_words};

fn release(artist: &str, title: &str) -> Release {
    Release {
        title: title.into(),
        artist: artist.into(),
        album: None,
        track_no: None,
        duration_sec: None,
        isrc: None,
        year: None,
        source: SourceId::Soulseek,
        source_item_id: String::new(),
    }
}

fn request() -> Release {
    release("Sink Saiko", "We Have Wasted The Time Allotted To Us")
}

#[test]
fn exact_artist_and_title_is_relevant() {
    let candidate = release("Sink Saiko", "We Have Wasted The Time Allotted To Us");
    assert!(is_relevant(&request(), &candidate));
}

#[test]
fn another_artist_is_dropped() {
    let candidate = release("Alec Benjamin", "Let Me Down Slowly");
    assert!(!is_relevant(&request(), &candidate));
}

#[test]
fn official_audio_suffix_is_relevant() {
    let candidate = release(
        "Sink Saiko",
        "We Have Wasted The Time Allotted To Us (Official Audio)",
    );
    assert!(is_relevant(&request(), &candidate));
}

#[test]
fn remix_is_dropped_unless_requested() {
    let candidate = release(
        "Sink Saiko",
        "We Have Wasted The Time Allotted To Us (Lastfragment Remix)",
    );
    assert!(!is_relevant(&request(), &candidate));
    assert!(is_relevant(
        &release("Sink Saiko", "We Have Wasted The Time Allotted To Us Remix"),
        &candidate
    ));
}

#[test]
fn full_album_stream_is_dropped() {
    let candidate = release("Sink Saiko", "FULL ALBUM STREAM");
    assert!(!is_relevant(&request(), &candidate));
}

#[test]
fn file_without_artist_matches_on_title_alone() {
    let candidate = release("", "We Have Wasted The Time Allotted To Us");
    assert!(is_relevant(&request(), &candidate));
    // A title that credits another performer is not the requested track.
    let credited = release("", "Somebody Else by Another Artist");
    assert!(!is_relevant(&request(), &credited));
}

#[test]
fn query_words_match_artist_and_title() {
    assert!(matches_query(
        "Daft Punk Get Lucky",
        &release("Daft Punk", "Get Lucky (feat. Pharrell Williams)")
    ));
}

#[test]
fn a_hit_missing_a_query_word_is_dropped() {
    assert!(!matches_query(
        "Daft Punk Random Access Memories",
        &release("Daft Punk", "Get Lucky")
    ));
}

#[test]
fn query_words_ignore_case_and_punctuation() {
    assert!(matches_query(
        "  daft,punk  ",
        &release("Daft Punk", "Get Lucky")
    ));
}

#[test]
fn an_empty_query_keeps_every_hit() {
    let candidate = release("Alec Benjamin", "Let Me Down Slowly");
    assert!(matches_query("", &candidate));
    assert!(matches_query(" - ", &candidate));
}

#[test]
fn format_words_are_removed_from_a_query() {
    assert_eq!(strip_format_words("get lucky flac 320 kbps"), "get lucky");
}

#[test]
fn stripping_format_words_is_idempotent() {
    let once = strip_format_words("get lucky flac 320 kbps");
    assert_eq!(strip_format_words(&once), once);
}

#[test]
fn a_query_of_only_format_words_is_emptied() {
    assert_eq!(strip_format_words("flac 320"), "");
    assert_eq!(strip_format_words("320 kbps FLAC"), "");
}
