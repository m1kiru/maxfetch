use std::collections::HashMap;

use unicode_normalization::UnicodeNormalization;

use crate::model::{Release, SourceId};

/// What a [`ReleaseGroup`] stands for.
///
/// A [`GroupKind::Release`] group is one recording and expands into candidates.
/// An [`GroupKind::Album`] or [`GroupKind::Playlist`] group is a container: its
/// tracks stay empty until the user expands it, so a search never pays for a
/// metadata walk nobody asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GroupKind {
    /// A single recording; the primary release names it.
    #[default]
    Release,
    /// An album container; `primary.source_item_id` is the source's album id.
    Album,
    /// A playlist container; `primary.source_item_id` is the playlist id.
    Playlist,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReleaseGroup {
    pub primary: Release,
    pub members: Vec<Release>,
    pub sources: Vec<SourceId>,
    pub kind: GroupKind,
}

impl ReleaseGroup {
    /// A container group standing for a whole album or playlist.
    ///
    /// `primary` carries the container: its `source_item_id` is the album or
    /// playlist id that `QueryItem::Album`/`QueryItem::Playlist` resolves, and
    /// `sources` is the one source that named it. `members` stays empty: the
    /// tracks are fetched only when the user expands the container.
    pub fn container(kind: GroupKind, primary: Release) -> Self {
        ReleaseGroup {
            sources: vec![primary.source],
            primary,
            members: Vec::new(),
            kind,
        }
    }
}

const KNOWN_MARKERS: &[&str] = &[
    "remaster",
    "live",
    "remix",
    "radio edit",
    "edit",
    "mono",
    "stereo",
    "demo",
    "instrumental",
    "version",
    "bonus",
    "deluxe",
    "anniversary",
    "reissue",
    "official audio",
    "official video",
    "explicit",
];

pub fn is_known_version_marker(text: &str) -> bool {
    let lower = text.to_lowercase();
    KNOWN_MARKERS.iter().any(|m| lower.contains(m))
}

fn strip_bracketed_markers(s: &str) -> String {
    let mut out = s.to_string();
    let mut cursor = 0;
    loop {
        let bytes = out.as_bytes();
        let mut start: Option<usize> = None;
        let mut open = '\0';
        let mut found: Option<(usize, usize)> = None;
        let mut i = cursor;
        while i < bytes.len() {
            let c = bytes[i] as char;
            if c == '(' || c == '[' {
                start = Some(i);
                open = c;
            } else if (c == ')' && open == '(') || (c == ']' && open == '[') {
                if let Some(st) = start {
                    found = Some((st, i));
                    break;
                }
            }
            i += 1;
        }
        let Some((st, en)) = found else { break };
        let inner = out[st + 1..en].to_string();
        if is_known_version_marker(&inner) {
            out.replace_range(st..=en, " ");
            cursor = st;
        } else {
            cursor = en + 1;
        }
    }
    out
}

fn strip_numeric_remaster_suffix(s: &str) -> String {
    // Remove a standalone " - <digits> remaster" suffix (already lowercased).
    if let Some(idx) = s.rfind(" - ") {
        let tail = &s[idx + 3..];
        let mut parts = tail.split_whitespace();
        let digits = parts.next().unwrap_or("");
        let word = parts.next().unwrap_or("");
        if parts.next().is_none()
            && !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit())
            && word == "remaster"
        {
            return s[..idx].to_string();
        }
    }
    s.to_string()
}

pub fn norm(s: &str) -> String {
    let nfc: String = s.nfc().collect();
    let lower = nfc.to_lowercase();
    let no_brackets = strip_bracketed_markers(&lower);
    let no_suffix = strip_numeric_remaster_suffix(&no_brackets);
    let spaced: String = no_suffix
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn artist_title_key(r: &Release) -> String {
    format!("{}|{}", norm(&r.artist), norm(&r.title))
}

pub fn match_key(r: &Release) -> String {
    let album = r.album.as_deref().map(norm).unwrap_or_default();
    format!("{}|{}|{}", norm(&r.artist), norm(&r.title), album)
}

/// Cached comparison keys for one release, mirroring what `same_release`
/// compared (greedy first-match grouping, non-transitive semantics).
struct ReleaseKeys {
    isrc: Option<String>,
    match_key: String,
    artist_title_key: String,
    duration_sec: Option<f64>,
}

impl ReleaseKeys {
    fn new(r: &Release) -> Self {
        ReleaseKeys {
            isrc: r.isrc.clone(),
            match_key: match_key(r),
            artist_title_key: artist_title_key(r),
            duration_sec: r.duration_sec,
        }
    }
}

fn keys_match(a: &ReleaseKeys, b: &ReleaseKeys, tol: f64) -> bool {
    match (&a.isrc, &b.isrc) {
        (Some(x), Some(y)) => x == y,
        _ => {
            if a.match_key == b.match_key {
                return true;
            }
            if a.artist_title_key != b.artist_title_key {
                return false;
            }
            match (a.duration_sec, b.duration_sec) {
                (Some(x), Some(y)) => (x - y).abs() <= tol,
                _ => false,
            }
        }
    }
}

fn completeness(r: &Release) -> usize {
    [
        r.album.is_some(),
        r.track_no.is_some(),
        r.duration_sec.is_some(),
        r.isrc.is_some(),
        r.year.is_some(),
    ]
    .iter()
    .filter(|b| **b)
    .count()
}

fn pick_primary(members: &[Release]) -> Release {
    if let Some(s) = members.iter().find(|r| r.source == SourceId::Spotify) {
        return s.clone();
    }
    members
        .iter()
        .max_by(|a, b| {
            completeness(a)
                .cmp(&completeness(b))
                .then_with(|| b.source_item_id.cmp(&a.source_item_id))
        })
        .expect("non-empty group")
        .clone()
}

pub fn group_releases(releases: Vec<Release>, duration_tolerance_sec: f64) -> Vec<ReleaseGroup> {
    let keys: Vec<ReleaseKeys> = releases.iter().map(ReleaseKeys::new).collect();
    // Member indices per group, in group creation order.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    // Group id of each placed release.
    let mut group_of: Vec<usize> = Vec::with_capacity(releases.len());
    // Key -> release indices sharing that key (placed releases only).
    let mut by_isrc: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut by_match_key: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut by_artist_title: HashMap<&str, Vec<usize>> = HashMap::new();

    for idx in 0..releases.len() {
        let k = &keys[idx];
        // Superset of groups that could match under `keys_match`: candidates
        // via equal ISRC, equal match key, or equal artist+title key.
        let mut candidate_groups: Vec<usize> = Vec::new();
        let mut push_candidates = |map: &HashMap<&str, Vec<usize>>, key: &str| {
            if let Some(indices) = map.get(key) {
                candidate_groups.extend(indices.iter().filter_map(|j| group_of.get(*j).copied()));
            }
        };
        if let Some(isrc) = &k.isrc {
            push_candidates(&by_isrc, isrc);
        }
        push_candidates(&by_match_key, &k.match_key);
        push_candidates(&by_artist_title, &k.artist_title_key);
        candidate_groups.sort_unstable();
        candidate_groups.dedup();

        let target = candidate_groups.into_iter().find(|gid| {
            groups[*gid]
                .iter()
                .any(|m| keys_match(&keys[*m], k, duration_tolerance_sec))
        });

        let gid = match target {
            Some(gid) => {
                groups[gid].push(idx);
                gid
            }
            None => {
                groups.push(vec![idx]);
                groups.len() - 1
            }
        };
        group_of.push(gid);

        // Only now make this release discoverable to later releases.
        if let Some(isrc) = &k.isrc {
            by_isrc.entry(isrc.as_str()).or_default().push(idx);
        }
        by_match_key
            .entry(k.match_key.as_str())
            .or_default()
            .push(idx);
        by_artist_title
            .entry(k.artist_title_key.as_str())
            .or_default()
            .push(idx);
    }

    groups
        .into_iter()
        .map(|member_indices| {
            let members: Vec<Release> = member_indices
                .into_iter()
                .map(|i| releases[i].clone())
                .collect();
            let primary = pick_primary(&members);
            let mut sources: Vec<SourceId> = members.iter().map(|r| r.source).collect();
            sources.sort_by_key(|s| s.as_str());
            sources.dedup();
            ReleaseGroup {
                primary,
                members,
                sources,
                kind: GroupKind::Release,
            }
        })
        .collect()
}
