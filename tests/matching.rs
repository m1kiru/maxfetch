use std::time::{Duration, Instant};

use maxfetch::matching::{
    GroupKind, ReleaseGroup, artist_title_key, group_releases, match_key, norm,
};
use maxfetch::model::{Release, SourceId};

fn rel(
    source: SourceId,
    title: &str,
    artist: &str,
    album: Option<&str>,
    isrc: Option<&str>,
    dur: Option<f64>,
) -> Release {
    Release {
        title: title.into(),
        artist: artist.into(),
        album: album.map(|s| s.into()),
        track_no: None,
        duration_sec: dur,
        isrc: isrc.map(|s| s.into()),
        year: None,
        source,
        source_item_id: "id".into(),
    }
}

#[test]
fn norm_strips_case_punctuation_and_version_markers() {
    assert_eq!(
        norm("Get Lucky (feat. Pharrell Williams) [Official Audio]"),
        "get lucky feat pharrell williams"
    );
    assert_eq!(norm("Around The World (2007 Remaster)"), "around the world");
    assert_eq!(norm("One More Time - 2011 Remaster"), "one more time");
    assert_eq!(norm("Daft Punk — Live At Home"), "daft punk live at home");
}

#[test]
fn match_key_includes_album_or_empty_slot() {
    let with = rel(SourceId::Spotify, "T", "A", Some("Alb"), None, None);
    let without = rel(SourceId::Soulseek, "T", "A", None, None, None);
    assert_eq!(match_key(&with), "a|t|alb");
    assert_eq!(match_key(&without), "a|t|");
}

#[test]
fn release_group_default_kind_is_release() {
    let primary = rel(SourceId::Soulseek, "T", "A", None, None, None);
    let g = ReleaseGroup {
        primary,
        members: Vec::new(),
        sources: vec![SourceId::Soulseek],
        kind: GroupKind::Release,
    };
    assert_eq!(g.kind, GroupKind::Release);
    assert_eq!(GroupKind::default(), GroupKind::Release);
}

#[test]
fn grouping_never_produces_container_kinds() {
    let a = rel(
        SourceId::Spotify,
        "Get Lucky",
        "Daft Punk",
        Some("RAM"),
        None,
        Some(369.0),
    );
    let b = rel(
        SourceId::Soulseek,
        "Get Lucky",
        "Daft Punk",
        None,
        None,
        Some(369.0),
    );
    let groups = group_releases(vec![a, b], 2.0);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].kind, GroupKind::Release);
}

#[test]
fn same_isrc_groups_across_sources() {
    let a = rel(
        SourceId::Spotify,
        "Get Lucky",
        "Daft Punk",
        Some("RAM"),
        Some("FR123400001"),
        Some(369.0),
    );
    let b = rel(
        SourceId::Beatport,
        "Get Lucky",
        "Daft Punk",
        Some("RAM"),
        Some("FR123400001"),
        Some(369.0),
    );
    let groups = group_releases(vec![a, b], 2.0);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].sources.len(), 2);
}

#[test]
fn different_isrc_never_groups_even_with_same_name() {
    let a = rel(
        SourceId::Spotify,
        "Get Lucky",
        "Daft Punk",
        Some("RAM"),
        Some("FR123400001"),
        Some(369.0),
    );
    let b = rel(
        SourceId::Beatport,
        "Get Lucky",
        "Daft Punk",
        Some("RAM"),
        Some("FR999999999"),
        Some(369.0),
    );
    assert_eq!(group_releases(vec![a, b], 2.0).len(), 2);
}

#[test]
fn same_name_without_isrc_groups() {
    let a = rel(
        SourceId::Bandcamp,
        "Get Lucky",
        "Daft Punk",
        Some("RAM"),
        None,
        Some(369.0),
    );
    let b = rel(
        SourceId::Soulseek,
        "Get Lucky",
        "Daft Punk",
        Some("RAM"),
        None,
        Some(369.0),
    );
    assert_eq!(group_releases(vec![a, b], 2.0).len(), 1);
}

#[test]
fn different_album_same_track_groups_by_duration() {
    let a = rel(
        SourceId::Spotify,
        "Get Lucky",
        "Daft Punk",
        Some("RAM"),
        None,
        Some(369.0),
    );
    let b = rel(
        SourceId::Soulseek,
        "Get Lucky",
        "Daft Punk",
        Some("Greatest Hits"),
        None,
        Some(370.5),
    );
    assert_eq!(group_releases(vec![a, b], 2.0).len(), 1);
}

#[test]
fn duration_outside_tolerance_does_not_group() {
    let a = rel(
        SourceId::Spotify,
        "Get Lucky",
        "Daft Punk",
        Some("RAM"),
        None,
        Some(369.0),
    );
    let b = rel(
        SourceId::Soulseek,
        "Get Lucky",
        "Daft Punk",
        Some("Greatest Hits"),
        None,
        Some(400.0),
    );
    assert_eq!(group_releases(vec![a, b], 2.0).len(), 2);
}

#[test]
fn primary_prefers_spotify_metadata() {
    let spotify = rel(
        SourceId::Spotify,
        "Get Lucky",
        "Daft Punk",
        Some("RAM"),
        Some("FR123400001"),
        Some(369.0),
    );
    let soulseek = rel(
        SourceId::Soulseek,
        "get lucky ",
        "daft punk",
        None,
        None,
        Some(369.0),
    );
    let groups = group_releases(vec![soulseek, spotify], 2.0);
    assert_eq!(groups[0].primary.source, SourceId::Spotify);
}

// ---------------------------------------------------------------------------
// Grouping at scale
//
// The live Soulseek search regroups the whole result set on every growth, and
// the crate's ceilings allow thousands of files per query. The reference
// implementation below is the historical quadratic algorithm, kept verbatim as
// an oracle: it recomputes every key on every comparison, so it is exact but
// only affordable on small inputs.
// ---------------------------------------------------------------------------

/// The historical quadratic grouping, used as the semantic oracle.
fn reference_groups(releases: &[Release], tol: f64) -> Vec<Vec<usize>> {
    fn same(a: &Release, b: &Release, tol: f64) -> bool {
        match (&a.isrc, &b.isrc) {
            (Some(x), Some(y)) => x == y,
            _ => {
                if match_key(a) == match_key(b) {
                    return true;
                }
                if artist_title_key(a) != artist_title_key(b) {
                    return false;
                }
                match (a.duration_sec, b.duration_sec) {
                    (Some(x), Some(y)) => (x - y).abs() <= tol,
                    _ => false,
                }
            }
        }
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (index, release) in releases.iter().enumerate() {
        let mut placed = false;
        for group in groups.iter_mut() {
            if group
                .iter()
                .any(|member| same(&releases[*member], release, tol))
            {
                group.push(index);
                placed = true;
                break;
            }
        }
        if !placed {
            groups.push(vec![index]);
        }
    }
    groups
}

/// A deterministic mixed dataset: unique rows, exact duplicates, album variants
/// inside and outside the duration tolerance, shared ISRCs, conflicting ISRCs
/// under one name, and chains that only group transitively.
fn synth(n: usize) -> Vec<Release> {
    let mut out: Vec<Release> = Vec::with_capacity(n);
    for i in 0..n {
        let source = match i % 4 {
            0 => SourceId::Soulseek,
            1 => SourceId::Spotify,
            2 => SourceId::Bandcamp,
            _ => SourceId::Beatport,
        };
        let base = i / 8;
        let release = match i % 8 {
            // A fresh, entirely unique name.
            0 => Release {
                artist: format!("Artist {i}"),
                title: format!("Track {i}"),
                album: Some(format!("Album {i}")),
                duration_sec: Some(200.0 + (i % 50) as f64),
                isrc: None,
                ..base_release(source, i)
            },
            // The same name and album: an exact duplicate.
            1 | 2 => Release {
                artist: format!("Artist {}", base * 8),
                title: format!("Track {}", base * 8),
                album: Some(format!("Album {}", base * 8)),
                duration_sec: Some(200.0 + ((base * 8) % 50) as f64),
                isrc: None,
                ..base_release(source, i)
            },
            // Same artist and title, another album: groups by duration.
            3 => Release {
                artist: format!("Artist {}", base * 8),
                title: format!("Track {}", base * 8),
                album: Some(format!("Compilation {base}")),
                duration_sec: Some(201.0 + ((base * 8) % 50) as f64),
                isrc: None,
                ..base_release(source, i)
            },
            // Same artist and title, another album, far outside the tolerance.
            4 => Release {
                artist: format!("Artist {}", base * 8),
                title: format!("Track {}", base * 8),
                album: Some(format!("Live {base}")),
                duration_sec: Some(600.0 + (base % 40) as f64),
                isrc: None,
                ..base_release(source, i)
            },
            // A shared ISRC under a different name: the ISRC wins.
            5 => Release {
                artist: format!("Someone Else {i}"),
                title: format!("Different Name {i}"),
                album: Some(format!("Other {i}")),
                duration_sec: Some(100.0),
                isrc: Some(format!("ISRC{base}")),
                ..base_release(source, i)
            },
            // The same ISRC as the row above, so those two group.
            6 => Release {
                artist: format!("Another Name {i}"),
                title: format!("Yet Another {i}"),
                album: None,
                duration_sec: Some(300.0),
                isrc: Some(format!("ISRC{base}")),
                ..base_release(source, i)
            },
            // The same name and album but a conflicting ISRC: never groups.
            _ => Release {
                artist: format!("Artist {}", base * 8),
                title: format!("Track {}", base * 8),
                album: Some(format!("Album {}", base * 8)),
                duration_sec: Some(200.0 + ((base * 8) % 50) as f64),
                isrc: Some(format!("CONFLICT{i}")),
                ..base_release(source, i)
            },
        };
        out.push(release);
    }
    out
}

fn base_release(source: SourceId, index: usize) -> Release {
    Release {
        title: String::new(),
        artist: String::new(),
        album: None,
        track_no: None,
        duration_sec: None,
        isrc: None,
        year: None,
        source,
        source_item_id: format!("row-{index}"),
    }
}

/// The shape of a grouping, for exact comparison: group order and member order
/// both matter, so the tags are compared as nested vectors.
fn tag_shape(groups: &[ReleaseGroup]) -> Vec<Vec<String>> {
    groups
        .iter()
        .map(|group| {
            group
                .members
                .iter()
                .map(|release| release.source_item_id.clone())
                .collect()
        })
        .collect()
}

fn reference_shape(releases: &[Release], tol: f64) -> Vec<Vec<String>> {
    reference_groups(releases, tol)
        .into_iter()
        .map(|group| {
            group
                .into_iter()
                .map(|index| releases[index].source_item_id.clone())
                .collect()
        })
        .collect()
}

#[test]
fn grouping_matches_the_quadratic_oracle_on_a_mixed_dataset() {
    let releases = synth(320);
    let actual = group_releases(releases.clone(), 2.0);
    let expected = reference_shape(&releases, 2.0);

    assert_eq!(
        tag_shape(&actual),
        expected,
        "grouping must stay semantically identical: same groups, same order"
    );
}

#[test]
fn grouping_matches_the_oracle_on_empty_and_single_inputs() {
    assert!(group_releases(Vec::new(), 2.0).is_empty());
    let one = synth(1);
    assert_eq!(group_releases(one.clone(), 2.0).len(), 1);
    assert_eq!(
        tag_shape(&group_releases(one.clone(), 2.0)),
        reference_shape(&one, 2.0)
    );
}

/// A live search regroups the whole result set on every growth; with the
/// crate's ceilings a query can hold thousands of files. The quadratic pass
/// spent tens of seconds of CPU here, which is what made a search look hung.
#[test]
fn grouping_five_thousand_releases_is_fast() {
    let releases = synth(5_000);
    let total = releases.len();
    let started = Instant::now();
    let groups = group_releases(releases, 2.0);
    let elapsed = started.elapsed();

    // Structural invariants that do not depend on the shape of the fixture:
    // nothing is lost, nothing is duplicated, groups stay non-empty and member
    // order follows input order.
    assert_eq!(
        groups
            .iter()
            .map(|group| group.members.len())
            .sum::<usize>(),
        total,
        "every release must land in exactly one group"
    );
    assert!(groups.iter().all(|group| !group.members.is_empty()));
    assert!(
        groups.iter().all(|group| {
            let mut ids: Vec<&str> = group
                .members
                .iter()
                .map(|release| release.source_item_id.as_str())
                .collect();
            let before = ids.len();
            ids.sort();
            ids.dedup();
            ids.len() == before
        }),
        "a release must never appear twice in one group"
    );

    assert!(
        elapsed < Duration::from_secs(10),
        "grouping {total} releases took {elapsed:?}, which would stall the live search"
    );
}

fn recording(title: &str, code: Option<&str>, seconds: f64) -> Release {
    rel(
        SourceId::Bandcamp,
        title,
        "Artist",
        Some("Album"),
        code,
        Some(seconds),
    )
}

#[test]
fn isrc_formatting_is_ignored_but_original_records_are_preserved() {
    let a = recording("Intro", Some(" gb-abc-23-45678 "), 100.0);
    let mut b = recording("Opening", Some("GBABC2345678"), 100.0);
    b.source = SourceId::Spotify;
    b.source_item_id = "spotify-id".into();
    let groups = group_releases(vec![a.clone(), b.clone()], 2.0);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].primary, b);
    assert_eq!(groups[0].members, [a, b]);
    let blank = recording("Other", Some(" "), 100.0);
    let different = recording("Intro", Some(" "), 100.0);
    assert_eq!(group_releases(vec![blank, different], 2.0).len(), 2);
}

#[test]
fn a_missing_code_cannot_bridge_conflicting_isrcs_in_any_order() {
    let a = recording("Intro", Some("GBABC2345678"), 100.0);
    let b = recording("Intro", Some("GBABC2345679"), 100.0);
    let gap = recording("Intro", None, 100.0);
    for order in [
        [&a, &gap, &b],
        [&b, &gap, &a],
        [&gap, &a, &b],
        [&gap, &b, &a],
        [&a, &b, &gap],
        [&b, &a, &gap],
    ] {
        let groups = group_releases(order.into_iter().cloned().collect(), 2.0);
        assert_eq!(groups.len(), 2);
        for group in groups {
            let codes = group.members.iter().filter(|r| r.isrc.is_some());
            assert_eq!(codes.count(), 1);
        }
    }
}

#[test]
fn an_exact_isrc_outranks_an_earlier_title_match() {
    let first = recording("Intro", None, 100.0);
    let second = recording("Opening", Some("GBABC2345678"), 100.0);
    let third = recording("Intro", Some("GBABC2345678"), 100.0);
    let groups = group_releases(vec![first, second.clone(), third.clone()], 2.0);
    assert_eq!(groups[0].members.len(), 1);
    assert_eq!(groups[1].members, [second, third]);
}

#[test]
fn an_album_match_cannot_hide_incompatible_lengths_or_chain_the_tolerance() {
    for album in [Some("Album"), None] {
        let tracks = [100.0, 102.0, 104.0].map(|time| {
            let mut track = recording("Intro", None, time);
            track.album = album.map(str::to_owned);
            track
        });
        let groups = group_releases(tracks.to_vec(), 2.0);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].members, tracks[..2]);
    }
}

#[test]
fn distinct_versions_do_not_merge_but_equivalent_labels_do() {
    let titles = [
        "Intro",
        "Intro [Official Audio]",
        "Intro (Live)",
        "Intro - Live",
        "Intro (Radio Edit)",
        "Intro (DJ A Remix)",
        "Intro [DJ B Remix]",
        "Intro (Instrumental)",
        "Intro (Alive)",
    ];
    let tracks = titles.map(|title| recording(title, None, 100.0));
    let groups = group_releases(tracks.to_vec(), 2.0);
    assert_eq!(groups.len(), 7);
    assert_eq!(groups[0].members, tracks[..2]);
    assert_eq!(groups[1].members, tracks[2..4]);
}
