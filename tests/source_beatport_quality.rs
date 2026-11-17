use maxfetch::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use maxfetch::quality::{compare_quality, rank_candidates};
use maxfetch::sources::beatport::{known_quality, unknown_quality};

fn cand(quality: Quality, isrc: Option<&str>) -> Candidate {
    Candidate {
        source: SourceId::Beatport,
        release: Release {
            title: "Get Lucky".into(),
            artist: "Daft Punk".into(),
            album: Some("RAM".into()),
            track_no: Some(8),
            duration_sec: Some(369.0),
            isrc: isrc.map(|s| s.into()),
            year: Some(2013),
            source: SourceId::Beatport,
            source_item_id: "900001".into(),
        },
        quality,
        size_bytes: None,
        locator: Locator::Beatport {
            track_id: "900001".into(),
        },
    }
}

#[test]
fn unknown_quality_ranks_below_a_known_one() {
    let unknown = cand(unknown_quality(), Some("FR1"));
    let known = cand(known_quality(16, 44100), Some("FR1"));
    assert_eq!(compare_quality(&unknown, &known), std::cmp::Ordering::Less);
    let ranked = rank_candidates(&[unknown, known]);
    assert_eq!(ranked[0].quality.bit_depth, Some(16));
}

#[test]
fn unknown_quality_ranks_below_a_known_lossy_bitrate_too() {
    let unknown = cand(unknown_quality(), None);
    let known_mp3 = cand(
        Quality {
            lossless: false,
            container: Container::Mp3,
            bit_depth: None,
            sample_rate: Some(44100),
            bitrate_kbps: Some(320),
        },
        None,
    );
    let ranked = rank_candidates(&[unknown, known_mp3]);
    assert_eq!(ranked[0].quality.bitrate_kbps, Some(320));
}

#[test]
fn unknown_quality_never_claims_lossless() {
    let q = unknown_quality();
    assert!(!q.lossless);
    assert_eq!(q.bit_depth, None);
    assert_eq!(q.sample_rate, None);
    assert_eq!(q.bitrate_kbps, None);
}
