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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MatchBasis {
    Isrc,
    TagsAndDuration,
    Tags,
}

impl ReleaseGroup {
    /// The evidence shared by all members, not just the primary release.
    pub(crate) fn match_basis(&self) -> Option<MatchBasis> {
        if self.kind != GroupKind::Release || self.members.len() < 2 {
            return None;
        }
        let first = &self.members[0];
        if code_chars(first).next().is_some()
            && self.members[1..]
                .iter()
                .all(|r| code_chars(first).eq(code_chars(r)))
        {
            Some(MatchBasis::Isrc)
        } else if self.members.iter().all(|r| duration(r).is_some()) {
            Some(MatchBasis::TagsAndDuration)
        } else {
            Some(MatchBasis::Tags)
        }
    }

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

fn strip_bracketed_markers(s: &str, ignore: fn(&str) -> bool) -> String {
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
        if ignore(&out[st + 1..en]) {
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
    let no_brackets = strip_bracketed_markers(&lower, is_known_version_marker);
    words(&strip_numeric_remaster_suffix(&no_brackets))
}

// Unlike library keys, search results must retain the edition and remix name.
pub(crate) fn recording_title(title: &str) -> String {
    let lower = title.nfc().collect::<String>().to_lowercase();
    words(&strip_bracketed_markers(&lower, |label| {
        matches!(
            label.trim(),
            "official audio" | "official video" | "official music video"
        )
    }))
}

fn words(text: &str) -> String {
    let spaced: String = text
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

pub(crate) fn code_chars(r: &Release) -> impl Iterator<Item = char> {
    isrc_chars(r.isrc.as_deref().unwrap_or_default())
}

pub(crate) fn isrc_chars(code: &str) -> impl Iterator<Item = char> {
    code.chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
}

fn duration(r: &Release) -> Option<f64> {
    r.duration_sec.filter(|t| t.is_finite() && *t > 0.0)
}

struct ReleaseKeys {
    isrc: Option<String>,
    artist_title: String,
    album: String,
    duration: Option<f64>,
}

impl ReleaseKeys {
    fn new(r: &Release) -> Self {
        let code: String = code_chars(r).collect();
        ReleaseKeys {
            isrc: (!code.is_empty()).then_some(code),
            artist_title: format!("{}|{}", norm(&r.artist), recording_title(&r.title)),
            album: r.album.as_deref().map(norm).unwrap_or_default(),
            duration: duration(r),
        }
    }
}

#[derive(Default)]
struct GroupBuilder<'a> {
    members: Vec<usize>,
    isrc: Option<&'a str>,
    lengths: Option<(f64, f64)>,
}

impl<'a> GroupBuilder<'a> {
    fn accepts(&self, key: &ReleaseKeys, keys: &[ReleaseKeys], tolerance: f64) -> bool {
        if let (Some(a), Some(b)) = (self.isrc, key.isrc.as_deref()) {
            return a == b;
        }
        // A missing code or an intermediate length must not bridge two recordings.
        if let (Some((min, max)), Some(t)) = (self.lengths, key.duration)
            && max.max(t) - min.min(t) > tolerance
        {
            return false;
        }
        self.members.iter().any(|&i| {
            let other = &keys[i];
            let both_timed = other.duration.is_some() && key.duration.is_some();
            other.artist_title == key.artist_title && (other.album == key.album || both_timed)
        })
    }

    fn push(&mut self, index: usize, key: &'a ReleaseKeys) {
        self.members.push(index);
        self.isrc = self.isrc.or(key.isrc.as_deref());
        if let Some(t) = key.duration {
            let (min, max) = self.lengths.unwrap_or((t, t));
            self.lengths = Some((min.min(t), max.max(t)));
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
    let mut groups: Vec<GroupBuilder<'_>> = Vec::new();
    let mut by_isrc: HashMap<&str, usize> = HashMap::new();
    let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();

    for (index, key) in keys.iter().enumerate() {
        let named = by_name.entry(&key.artist_title).or_default();
        let exact = key.isrc.as_deref().and_then(|code| by_isrc.get(code));
        let target = exact.copied().or_else(|| {
            named
                .iter()
                .copied()
                .find(|&id| groups[id].accepts(key, &keys, duration_tolerance_sec))
        });
        let id = target.unwrap_or_else(|| {
            groups.push(GroupBuilder::default());
            groups.len() - 1
        });
        groups[id].push(index, key);
        if let Some(code) = key.isrc.as_deref() {
            by_isrc.insert(code, id);
        }
        if !named.contains(&id) {
            named.push(id);
        }
    }

    groups
        .into_iter()
        .map(|group| {
            let members: Vec<Release> = group
                .members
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
