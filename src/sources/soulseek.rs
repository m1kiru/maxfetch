//! Soulseek peer model, attribute parsing, ranking and blocking client.
//!
//! The peer selection layer is pure: no network, no `soulseek_rs::Client`; it
//! only decides which peer to try and what the file claims to be. The client
//! layer sits behind [`Transfer`], so tests never open a socket.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use soulseek_rs::{Client, ClientSettings, DownloadStatus, SearchResult, SessionLoss};
use tokio::sync::watch;

use crate::config::{DownloadConfig, SoulseekCredentials};
use crate::fetch::{NoopSink, ProgressSink};
use crate::library::UNKNOWN_ARTIST;
use crate::matching::{group_releases, norm};
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::sources::{AuthState, Capabilities, Query, SearchObserver, Source};

/// Attribute code: bitrate in kbit/s, `0` for FLAC.
pub const ATTR_BITRATE: u32 = 0;
/// Attribute code: track length in seconds. Declared for completeness, unused.
pub const ATTR_DURATION: u32 = 1;
/// Attribute code: sample rate in Hz.
pub const ATTR_SAMPLE_RATE: u32 = 4;
/// Attribute code: bit depth.
pub const ATTR_BIT_DEPTH: u32 = 5;

/// Port the search client announces to peers; matches the crate default.
const DEFAULT_LISTEN_PORT: u16 = 2234;

/// One peer/file pair as returned by a search.
#[derive(Clone, Debug, PartialEq)]
pub struct PeerCandidate {
    pub username: String,
    pub filename: String,
    pub size: u64,
    pub slots: u8,
    pub speed: u32,
    pub quality: Quality,
}

/// Raw attribute lookup; `None` when the code is absent from the map.
pub fn attrib(attribs: &HashMap<u32, u32>, code: u32) -> Option<u32> {
    attribs.get(&code).copied()
}

/// `ext` is a lowercase extension without the dot.
pub fn lossless_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "flac" | "wav" | "alac" | "aiff" | "ape" | "wv"
    )
}

/// Quality claimed by `name` plus `attribs`; `None` when the extension has no
/// `Container` mapping, i.e. the file cannot be laid out in the library.
pub fn quality_from_attributes(name: &str, attribs: &HashMap<u32, u32>) -> Option<Quality> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    let container = Container::from_ext(&ext)?;
    let lossless = container.is_lossless();
    let bitrate_kbps = if lossless {
        None
    } else {
        attrib(attribs, ATTR_BITRATE).filter(|kbps| *kbps > 0)
    };
    Some(Quality {
        lossless,
        container,
        bit_depth: attrib(attribs, ATTR_BIT_DEPTH).map(|depth| depth as u8),
        sample_rate: attrib(attribs, ATTR_SAMPLE_RATE),
        bitrate_kbps,
    })
}

/// One peer/file pair; `None` when [`quality_from_attributes`] yields `None`.
pub fn peer_from_file(
    username: &str,
    slots: u8,
    speed: u32,
    filename: &str,
    size: u64,
    attribs: &HashMap<u32, u32>,
) -> Option<PeerCandidate> {
    let quality = quality_from_attributes(filename, attribs)?;
    Some(PeerCandidate {
        username: username.into(),
        filename: filename.into(),
        size,
        slots,
        speed,
        quality,
    })
}

/// Drops `slots == 0`, then sorts best first: quality, slots, speed, size.
pub fn rank_peers(candidates: &[PeerCandidate]) -> Vec<PeerCandidate> {
    let mut kept: Vec<PeerCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.slots > 0)
        .cloned()
        .collect();
    kept.sort_by(|a, b| {
        cmp_quality(&b.quality, &a.quality)
            .then_with(|| b.slots.cmp(&a.slots))
            .then_with(|| b.speed.cmp(&a.speed))
            .then_with(|| b.size.cmp(&a.size))
    });
    kept
}

/// Builds the pipeline candidate with [`Locator::Soulseek`].
pub fn into_candidate(peer: &PeerCandidate, release: &Release) -> Candidate {
    Candidate {
        source: SourceId::Soulseek,
        release: release.clone(),
        quality: peer.quality.clone(),
        size_bytes: Some(peer.size),
        locator: Locator::Soulseek {
            username: peer.username.clone(),
            filename: peer.filename.clone(),
            size: peer.size,
        },
    }
}

/// `"пир <username>: скорость <speed>, слотов <slots>"` (user-facing, RU).
pub fn describe_peer(peer: &PeerCandidate) -> String {
    format!(
        "пир {}: скорость {}, слотов {}",
        peer.username, peer.speed, peer.slots
    )
}

/// Mirrors `quality::compare_quality` for a bare [`Quality`]; `Greater` = better.
fn cmp_quality(a: &Quality, b: &Quality) -> Ordering {
    match (a.lossless, b.lossless) {
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        _ => {}
    }
    if a.lossless {
        cmp_opt_desc(a.bit_depth, b.bit_depth)
            .then_with(|| cmp_opt_desc(a.sample_rate, b.sample_rate))
    } else {
        cmp_opt_desc(a.bitrate_kbps, b.bitrate_kbps)
            .then_with(|| cmp_opt_desc(a.sample_rate, b.sample_rate))
    }
}

fn cmp_opt_desc<T: Ord>(a: Option<T>, b: Option<T>) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

/// Drains the crate's status channel until a terminal status arrives.
///
/// Blocking: `recv_timeout(stall_timeout)` is the whole stall guard, so a
/// peer that simply stops sending samples is detected here and not by the
/// caller. Progress samples are forwarded to `sink`.
///
/// Known limitation: `soulseek-rs-lib` 20.0.0 never publishes `Queued` or
/// `Paused` on a transfer's own status channel, so those arms only keep the
/// match exhaustive. A legitimate queue wait longer than `stall_timeout`
/// therefore looks like `transfer stalled`, and the caller fails over.
pub fn drain_transfer(
    events: Receiver<DownloadStatus>,
    stall_timeout: Duration,
    sink: &dyn ProgressSink,
) -> anyhow::Result<u64> {
    let mut total: u64 = 0;
    loop {
        match events.recv_timeout(stall_timeout) {
            Ok(DownloadStatus::InProgress {
                bytes_downloaded,
                total_bytes,
                speed_bytes_per_sec,
            }) => {
                sink.on_progress(bytes_downloaded, Some(total_bytes));
                total = total_bytes;
                tracing::trace!(speed = speed_bytes_per_sec, "soulseek transfer progress");
            }
            Ok(DownloadStatus::Queued | DownloadStatus::Paused { .. }) => {}
            Ok(DownloadStatus::Completed) => {
                sink.on_finished(total);
                return Ok(total);
            }
            Ok(DownloadStatus::Failed(Some(message))) => anyhow::bail!("{message}"),
            Ok(DownloadStatus::Failed(None)) => anyhow::bail!("transfer failed"),
            Ok(DownloadStatus::Cancelled) => anyhow::bail!("transfer cancelled"),
            Ok(DownloadStatus::TimedOut) => {
                return Err(io::Error::new(ErrorKind::TimedOut, "transfer timed out").into());
            }
            Err(RecvTimeoutError::Timeout) => {
                let reason = format!("transfer stalled after {}s", stall_timeout.as_secs());
                return Err(io::Error::new(ErrorKind::TimedOut, reason).into());
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(ErrorKind::ConnectionReset, "peer disconnected").into());
            }
        }
    }
}

/// One upload slot on one peer; the only seam that touches the network.
pub trait Transfer: Send + Sync {
    /// Writes the complete file at `dest` and returns the byte count.
    ///
    /// Implementations must delete anything already at `dest` before they
    /// start. The crate can resume a `.part` file, but here a leftover file
    /// is never a valid resume point: [`download_ranked`] renames its own
    /// `.part` into place, so whatever sits at `dest` came from a different
    /// peer, a different size or a failed attempt. An interrupted transfer
    /// always restarts from zero.
    fn fetch(
        &self,
        peer: &PeerCandidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<u64>;
}

/// Tries every ranked peer in order and returns the one that delivered.
pub fn download_ranked(
    transfer: &dyn Transfer,
    ranked: &[PeerCandidate],
    dest: &Path,
    sink: &dyn ProgressSink,
) -> anyhow::Result<PeerCandidate> {
    let part = dest.with_extension("part");
    let mut last_err = None;

    for peer in ranked {
        // The crate streams into `dir/<basename>.part` and renames it to
        // `dir/<basename>` only on a complete transfer, and it deliberately
        // keeps the `.part` when a transfer breaks off. Both must be gone
        // before the attempt: the crate resumes whatever `.part` it finds,
        // whoever wrote it, so bytes of another peer or another size would be
        // appended to instead of restarting from zero.
        remove_stale(&remote_path(&part, &peer.filename));
        match transfer.fetch(peer, &part, sink) {
            Ok(_bytes) => {
                let moved = std::fs::rename(&part, dest)
                    .with_context(|| format!("failed to move {} into place", part.display()));
                if let Err(err) = moved {
                    let _ = std::fs::remove_file(&part);
                    return Err(err);
                }
                return Ok(peer.clone());
            }
            Err(err) => {
                tracing::warn!(peer = %peer.username, error = %err, "soulseek peer failed");
                if part.exists() {
                    let _ = std::fs::remove_file(&part);
                }
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("нет кандидатов со свободными слотами")))
}

/// [`download_ranked`], then the winner's extras written next to the audio.
///
/// Extras are fetched only after a successful audio transfer: a failed or
/// abandoned download leaves no covers or lyrics behind. An extra that fails
/// to transfer never fails the download — the audio is already delivered.
pub fn download_with_extras(
    transfer: &dyn Transfer,
    ranked: &[PeerCandidate],
    extras: &[PeerExtra],
    dest: &Path,
    sink: &dyn ProgressSink,
) -> anyhow::Result<PeerCandidate> {
    let winner = download_ranked(transfer, ranked, dest, sink)?;
    save_extras(transfer, extras, dest);
    Ok(winner)
}

/// Fetches `extras` and writes them next to the audio at `dest`, under their
/// [`PeerExtra::local_name`]. Best-effort: a failed extra is logged and
/// skipped, and a partial transfer's leftover at the target is removed.
fn save_extras(transfer: &dyn Transfer, extras: &[PeerExtra], dest: &Path) {
    let dir = match dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        Some(dir) => dir,
        None => return,
    };
    for extra in extras {
        let target = dir.join(&extra.local_name);
        let peer = PeerCandidate {
            username: extra.username.clone(),
            filename: extra.remote.clone(),
            size: extra.size,
            slots: 1,
            speed: 0,
            quality: Quality::default(),
        };
        // Extras report no progress: the audio transfer already closed the
        // sink's attempt, and a cover must not reopen it.
        if let Err(err) = transfer.fetch(&peer, &target, &NoopSink) {
            let _ = std::fs::remove_file(&target);
            tracing::warn!(extra = %extra.remote, error = %err, "soulseek extra failed");
        }
    }
}

/// `"Artist - Title.flac"` -> `(Some("Artist"), "Title")`;
/// `"Title.mp3"` -> `(None, "Title")`.
pub fn release_from_filename(filename: &str) -> (Option<String>, String) {
    let stem = filename.rsplit_once('.').map_or(filename, |(head, _)| head);
    match stem.split_once(" - ") {
        Some((artist, title)) => (Some(artist.trim().to_string()), title.trim().to_string()),
        None => (None, stem.to_string()),
    }
}

/// Markers of search hits that are never the requested recording: whole-album
/// uploads, spoken-word dumps and a long-running rip collection. Compared
/// against the raw title, lowercased, so casing and surrounding punctuation do
/// not matter.
const IRRELEVANT_TITLE_MARKERS: &[&str] = &[
    "full album",
    "audiobook",
    "audiobooks",
    "megalopaedia",
    "megalopedia",
    "discography",
    "podcast",
    "spoken word",
];

/// Markers of a version other than the one asked for: a remix, a bootleg, a
/// slowed or sped-up edit. Such a hit is accepted only when the request itself
/// carries the same marker.
const ALTERNATE_VERSION_MARKERS: &[&str] = &[
    "remix",
    "bootleg",
    "mashup",
    "mash up",
    "flip",
    "vip",
    "sped up",
    "slowed",
    "nightcore",
];

/// Placeholder a source uses when the hit names no artist (YouTube derives it
/// from the channel and falls back to this). Normalised, so it compares like
/// the empty string and the title alone decides.
const UNKNOWN_ARTIST_PLACEHOLDER: &str = "unknown artist";

/// Quality descriptors, not part of a title: the Soulseek server ANDs every
/// word of a query, so asking for "flac 320" narrows it to nothing.
const FORMAT_WORDS: &[&str] = &[
    "flac", "mp3", "320", "192", "256", "128", "kbps", "24bit", "16bit", "lossless", "hires",
    "wav", "alac", "m4a", "ogg", "aac",
];

/// Case-insensitive substring scan for one of `markers`.
fn has_marker(text: &str, markers: &[&str]) -> bool {
    let lower = text.to_lowercase();
    markers.iter().any(|marker| lower.contains(marker))
}

/// Drops alternate-version markers from an already-normalised title, so a
/// request that asks for a remix still matches the plain title.
fn strip_alternate_markers(text: &str) -> String {
    let mut out = text.to_string();
    for marker in ALTERNATE_VERSION_MARKERS {
        while let Some(pos) = out.find(marker) {
            out.replace_range(pos..pos + marker.len(), " ");
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whole-phrase containment on already-normalised text, so `"live"` does not
/// match inside `"delivery"`.
fn contains_phrase(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack == needle || format!(" {haystack} ").contains(&format!(" {needle} "))
}

/// A title that credits a performer with `" by <name>"` names somebody other
/// than the requested artist; without a parsed artist there is nothing else to
/// compare it against.
fn credits_another_performer(title: &str, requested_title: &str) -> bool {
    let lower = title.to_lowercase();
    lower.contains(" by ") && !requested_title.to_lowercase().contains(" by ")
}

/// True when a search hit can plausibly be the requested recording.
///
/// The candidate's artist must match the request's, and the request's title
/// must be the candidate's title or a whole phrase inside it, so
/// `Title (Remastered 2011)` and `Title [Official Audio]` pass while
/// `Title (Lastfragment Remix)` does not unless the request asks for that
/// remix. A file name without an `"Artist - "` prefix has no artist to compare:
/// it passes on the title alone, and only when the title does not credit
/// another performer.
pub fn is_relevant(request: &Release, candidate: &Release) -> bool {
    is_relevant_to(&request.artist, &request.title, candidate)
}

/// [`is_relevant`] with the request split into plain strings, for callers that
/// hold a CSV row rather than a [`Release`].
pub fn is_relevant_to(request_artist: &str, request_title: &str, candidate: &Release) -> bool {
    let requested_title = norm(request_title);
    let candidate_title = norm(&candidate.title);
    // An empty side carries no claim to check; keep the hit rather than drop
    // everything for a request that says nothing.
    if requested_title.is_empty() || candidate_title.is_empty() {
        return true;
    }
    if has_marker(&candidate.title, IRRELEVANT_TITLE_MARKERS) {
        return false;
    }
    let wants_alternate = has_marker(request_title, ALTERNATE_VERSION_MARKERS);
    if !wants_alternate && has_marker(&candidate.title, ALTERNATE_VERSION_MARKERS) {
        return false;
    }
    // `norm` already removes bracketed version markers, but an unbracketed
    // `Title Remix` keeps its marker; drop the marker the request asked for
    // before comparing, so the plain candidate title still matches.
    let title_to_match = if wants_alternate {
        strip_alternate_markers(&requested_title)
    } else {
        requested_title.clone()
    };
    let title_matches = contains_phrase(&candidate_title, &title_to_match);

    let requested_artist = norm(request_artist);
    let candidate_artist = norm(&candidate.artist);
    if candidate_artist.is_empty() || candidate_artist == UNKNOWN_ARTIST_PLACEHOLDER {
        return title_matches && !credits_another_performer(&candidate.title, request_title);
    }
    let artist_matches = requested_artist.is_empty()
        || candidate_artist == requested_artist
        || contains_phrase(&candidate_artist, &requested_artist);
    artist_matches && title_matches
}

/// True when every word of a free-text query appears in the hit's artist or
/// title.
///
/// [`is_relevant_to`] needs a request split into artist and title, but
/// [`Source::search`] receives a search box: the query is
/// `"daft punk get lucky"` while the file name carries
/// `"Daft Punk - Get Lucky.flac"`. A whole-phrase check would drop that hit, so
/// the words are matched one at a time, with case and punctuation normalised by
/// [`norm`]. A query with no words at all keeps every hit.
pub fn matches_query(query: &str, candidate: &Release) -> bool {
    let haystack = norm(&format!("{} {}", candidate.artist, candidate.title));
    let words: Vec<String> = query.split_whitespace().map(norm).collect();
    let words: Vec<&str> = words
        .iter()
        .map(String::as_str)
        .filter(|w| !w.is_empty() && !FORMAT_WORDS.contains(w))
        .collect();
    words.iter().all(|word| contains_phrase(&haystack, word))
}

/// Drops quality descriptors from a free-text query, since the server ANDs
/// every word; a query made only of them comes back empty for the caller to
/// reject.
pub fn strip_format_words(q: &str) -> String {
    let kept: Vec<&str> = q
        .split_whitespace()
        .filter(|word| !FORMAT_WORDS.contains(&norm(word).as_str()))
        .collect();
    kept.join(" ")
}

/// Last path component of a remote Soulseek path, both separators handled.
fn remote_basename(remote: &str) -> &str {
    remote.rsplit(['/', '\\']).next().unwrap_or(remote)
}

/// Where the crate itself writes the transfer for `filename`, given the path
/// handed to [`Transfer::fetch`]: the same directory, remote basename.
fn remote_path(dest: &Path, filename: &str) -> std::path::PathBuf {
    dest.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(
            || std::path::PathBuf::from(remote_basename(filename)),
            |parent| parent.join(remote_basename(filename)),
        )
}

/// Deletes `path` and `path.part`, ignoring "not found" and other failures:
/// leftovers of a previous attempt are best-effort cleanup, not the goal.
fn remove_stale(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{}.part", path.display()));
}

/// Blocking real client. Constructed per `fetch` call, dropped after it.
struct LibSoulseekTransfer {
    credentials: SoulseekCredentials,
    download: DownloadConfig,
}

impl Transfer for LibSoulseekTransfer {
    fn fetch(
        &self,
        peer: &PeerCandidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<u64> {
        // untested: requires network
        let _ = std::fs::remove_file(dest);

        let dir = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(
                || ".".to_string(),
                |parent| parent.to_string_lossy().into_owned(),
            );
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create download directory {dir}"))?;

        // The crate ignores `dest`: it streams into `dir/<basename>.part` and
        // renames that to `dir/<basename>` on success. It also resumes any
        // `.part` shorter than `peer.size`, so whatever an earlier attempt left
        // at either path has to go before `client.download` picks an offset --
        // otherwise bytes of a different peer or size are appended to.
        let written = Path::new(&dir).join(remote_basename(&peer.filename));
        remove_stale(&written);

        let settings = ClientSettings {
            username: self.credentials.username.clone(),
            password: self.credentials.password.clone(),
            enable_listen: false,
            ..ClientSettings::default()
        };
        let mut client = Client::with_settings(settings);
        client.connect().context("soulseek connect failed")?;
        if !client.login().context("soulseek login failed")? {
            anyhow::bail!("Soulseek отклонил логин");
        }

        // Space search and download so the server does not treat us as flooding.
        std::thread::sleep(Duration::from_millis(500));

        // `_download` is a snapshot of the client's download-store entry, not a
        // guard: there is no `Drop`-based cancellation in 20.0.0. A transfer
        // stops only through the store (`Client::cancel_download` ->
        // `cancel_by_file`), so this binding is kept for the token and status.
        let (_download, events) =
            client.download(peer.filename.clone(), peer.username.clone(), peer.size, dir)?;
        let bytes = drain_transfer(
            events,
            Duration::from_secs(self.download.stall_timeout_sec),
            sink,
        )?;

        if written.as_path() != dest {
            std::fs::rename(&written, dest)
                .with_context(|| format!("failed to move {} into place", written.display()))?;
        }
        Ok(bytes)
    }
}

/// Settings for the search client.
///
/// The search client must listen: peers answer a `FileSearchResponse` by
/// connecting back to the port announced via `SetWaitPort`, and a client that
/// never binds (`enable_listen: false`) never sends it, so every search comes
/// back empty. Port 2234 is what `soulseek-rs-lib` uses by default.
fn client_settings(username: &str, password: &str) -> ClientSettings {
    ClientSettings {
        username: username.to_string(),
        password: password.to_string(),
        enable_listen: true,
        listen_port: DEFAULT_LISTEN_PORT,
        ..ClientSettings::default()
    }
}

/// How long the live search keeps waiting after the result count stopped
/// growing; measured from the last growth, not from the start of the search.
pub const IDLE_EXIT: Duration = Duration::from_secs(10);

/// Timing knobs of [`stream_until_idle`], collected so tests can drive the
/// loop without sleeping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollWindows {
    /// Exit once this much time passes without the result count growing.
    pub idle: Duration,
    /// Sleep between polls.
    pub poll: Duration,
}

impl Default for PollWindows {
    fn default() -> Self {
        PollWindows {
            idle: IDLE_EXIT,
            poll: Duration::from_millis(500),
        }
    }
}

/// Why [`stream_until_idle`] stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// The idle window expired: no new results for `windows.idle`.
    Idle,
    /// The search itself finished (the window ran out or it was cancelled).
    Completed,
}

/// The live-search polling loop, with every effect injected.
///
/// `count` reports how many raw results the search holds now, `read` returns
/// them all, `emit` receives a full snapshot whenever that count grows, `now`
/// is the clock and `finished` says whether the search operation has returned.
/// The returned peers come from one final `read`, so results that landed after
/// the last poll are still included.
///
/// Snapshots are only emitted on growth, so they are cumulative and never
/// repeat or shrink.
pub fn stream_until_idle<C, R, G, N, F>(
    mut count: C,
    read: R,
    mut emit: G,
    now: N,
    finished: F,
    windows: PollWindows,
) -> (Vec<PeerCandidate>, StopReason)
where
    C: FnMut() -> usize,
    R: Fn() -> Vec<PeerCandidate>,
    G: FnMut(&[PeerCandidate]),
    N: Fn() -> Instant,
    F: Fn() -> bool,
{
    let mut seen = 0usize;
    let mut last_growth = now();
    let reason = loop {
        let found = count();
        if found > seen {
            seen = found;
            let snapshot = read();
            emit(&snapshot);
            // Set after emitting: a slow emit must not eat the idle budget.
            last_growth = now();
        }
        if finished() {
            break StopReason::Completed;
        }
        if now().saturating_duration_since(last_growth) >= windows.idle {
            break StopReason::Idle;
        }
        if !windows.poll.is_zero() {
            std::thread::sleep(windows.poll);
        }
    };
    (read(), reason)
}

/// Maps the crate's search results onto ranked-agnostic [`PeerCandidate`]s.
///
/// Shared by the classic search and the live one, so both agree on which files
/// count and what quality they claim.
pub fn peers_from_results(results: &[SearchResult]) -> Vec<PeerCandidate> {
    let mut peers = Vec::new();
    for result in results {
        for file in &result.files {
            if let Some(peer) = peer_from_file(
                &result.username,
                result.slots,
                result.speed,
                &file.name,
                file.size,
                &file.attribs,
            ) {
                peers.push(peer);
            }
        }
    }
    peers
}

/// An extra (non-audio) file a peer shares next to the audio: a cover image
/// or lyrics.
///
/// An extra never becomes a [`Candidate`]: it is fetched and written next to
/// the downloaded audio only after the audio transfer succeeded, under its
/// [`PeerExtra::local_name`].
#[derive(Clone, Debug, PartialEq)]
pub struct PeerExtra {
    /// Full remote path on the peer's share, as the search returned it.
    pub remote: String,
    /// Peer that shares the file.
    pub username: String,
    /// Claimed size in bytes.
    pub size: u64,
    /// Local file name next to the audio: `cover.<ext>` or `lyrics.<ext>`.
    pub local_name: String,
}

/// Local name for an extra file, decided by the extension alone: `jpg`/`png`
/// become `cover.<ext>` (case preserved in the extension), `txt`/`lrc` become
/// `lyrics.<ext>`. Everything else, an audio file included, is not an extra.
pub fn extra_local_name(remote: &str) -> Option<String> {
    let basename = remote_basename(remote);
    let ext = basename.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "png" => Some(format!("cover.{ext}")),
        "txt" | "lrc" => Some(format!("lyrics.{ext}")),
        _ => None,
    }
}

/// Extras (covers, lyrics) shared in the same search result as the audio,
/// keyed by the audio file's remote path.
///
/// A search result is the whole answer of one peer: the files it shares, the
/// audio among them, the covers and lyrics beside it. Extras of a result with
/// no audio have nothing to attach to and are dropped, so a stray shared
/// `cover.jpg` never reaches the library.
pub fn extras_from_results(results: &[SearchResult]) -> HashMap<String, Vec<PeerExtra>> {
    let mut by_audio: HashMap<String, Vec<PeerExtra>> = HashMap::new();
    for result in results {
        let mut extras: Vec<PeerExtra> = Vec::new();
        let mut audio: Vec<String> = Vec::new();
        for file in &result.files {
            if quality_from_attributes(&file.name, &file.attribs).is_some() {
                audio.push(file.name.clone());
            } else if let Some(local_name) = extra_local_name(&file.name) {
                extras.push(PeerExtra {
                    username: result.username.clone(),
                    remote: file.name.clone(),
                    size: file.size,
                    local_name,
                });
            }
        }
        for name in audio {
            by_audio
                .entry(name)
                .or_default()
                .extend(extras.iter().cloned());
        }
    }
    by_audio
}

/// Builds and logs in a client through [`client_settings`]; the one place
/// where search-side credentials touch the network.
fn connect_client(credentials: &SoulseekCredentials) -> anyhow::Result<Client> {
    // untested: requires network
    let settings = client_settings(&credentials.username, &credentials.password);
    let mut client = Client::with_settings(settings);
    client.connect().context("soulseek connect failed")?;
    if !client.login().context("soulseek login failed")? {
        anyhow::bail!("Soulseek отклонил логин");
    }
    Ok(client)
}

/// Hold the same lock for searches and transfers, including separate CLI processes.
async fn session_slot(path: &Path, wait: Duration) -> anyhow::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(err)) => return Err(err.into()),
            Err(TryLockError::WouldBlock) => {
                let left = wait.saturating_sub(start.elapsed());
                if left.is_zero() {
                    let reason = "Soulseek: сессия занята другой операцией maxfetch";
                    return Err(io::Error::new(ErrorKind::WouldBlock, reason).into());
                }
                tokio::time::sleep(left.min(Duration::from_millis(100))).await;
            }
        }
    }
}

struct SearchHits {
    peers: Vec<PeerCandidate>,
    extras: HashMap<String, Vec<PeerExtra>>,
    loss: Option<SessionLoss>,
}

fn check_session(loss: Option<SessionLoss>, has_hits: bool) -> anyhow::Result<()> {
    if has_hits {
        return Ok(());
    }
    match loss {
        Some(SessionLoss::Displaced) => {
            anyhow::bail!("Soulseek: другой клиент вошёл под тем же именем")
        }
        Some(SessionLoss::Disconnected) => {
            let reason = "Soulseek: сервер закрыл соединение";
            Err(io::Error::new(ErrorKind::ConnectionAborted, reason).into())
        }
        None => Ok(()),
    }
}

/// Live search: one `FileSearch` on the wire for the whole window, results
/// polled in the calling thread while a helper thread owns the window.
///
/// `search_with_cancel` both sends the query and sleeps out `FULL_WINDOW`, so it
/// cannot be used as the poller itself: each call would register the query
/// again and send another `FileSearch`. Running it once on a helper thread is
/// what keeps the poller free. `Client` is `Send + Sync` (its shared state sits
/// behind `Arc<RwLock<_>>`), so the same client can be read while the helper
/// waits; no results are lost because the idempotent `get_search_results` read
/// does not touch the search registration.
fn search_streaming(
    credentials: &SoulseekCredentials,
    query: &str,
    start: Instant,
    budget: Duration,
    snapshots: &watch::Sender<Vec<PeerCandidate>>,
) -> anyhow::Result<SearchHits> {
    if snapshots.is_closed() || start.elapsed() >= budget {
        return Err(io::Error::from(ErrorKind::TimedOut).into());
    }
    let client = Arc::new(connect_client(credentials)?);
    let cleanup = Duration::from_secs(1).min(budget / 4);
    let window = budget.saturating_sub(start.elapsed() + cleanup);
    if window.is_zero() || snapshots.is_closed() {
        return Err(io::Error::from(ErrorKind::TimedOut).into());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let search_thread = {
        let client = Arc::clone(&client);
        let cancel = Arc::clone(&cancel);
        let query = query.to_string();
        std::thread::spawn(move || client.search_with_cancel(&query, window, Some(cancel)))
    };

    stream_until_idle(
        || client.get_search_results_count(query),
        || peers_from_results(&client.get_search_results(query)),
        |snapshot| {
            let _ = snapshots.send(snapshot.to_vec());
        },
        Instant::now,
        || search_thread.is_finished() || snapshots.is_closed() || client.session_loss().is_some(),
        PollWindows::default(),
    );

    if !search_thread.is_finished() {
        cancel.store(true, AtomicOrdering::Relaxed);
    }
    match search_thread.join() {
        Ok(Ok(_results)) => {}
        // The final read below is authoritative; the crate's answer is only
        // used to surface a failure.
        Ok(Err(err)) if client.session_loss().is_none() => {
            return Err(anyhow::Error::new(err).context("soulseek search failed"));
        }
        Ok(Err(_)) => {}
        Err(_) => anyhow::bail!("soulseek search thread panicked"),
    }

    let final_results = client.get_search_results(query);
    Ok(SearchHits {
        peers: peers_from_results(&final_results),
        extras: extras_from_results(&final_results),
        loss: client.session_loss(),
    })
}

/// Maps one search hit onto the pipeline's [`Release`].
///
/// A Soulseek search response carries no artist or title attributes, only the
/// remote file name, so both fields are parsed from its last component: a
/// directory such as `Music\\` must not end up inside the artist. The two
/// fields are always returned together, with `Unknown Artist` when the name has
/// no `"Artist - "` prefix.
pub fn release_from_peer(peer: &PeerCandidate) -> Release {
    let basename = remote_basename(&peer.filename);
    let (artist, title) = release_from_filename(basename);
    Release {
        title,
        artist: artist.unwrap_or_else(|| UNKNOWN_ARTIST.to_string()),
        album: None,
        track_no: None,
        duration_sec: None,
        isrc: None,
        year: None,
        source: SourceId::Soulseek,
        source_item_id: format!("peer:{}:{}", peer.username, peer.filename),
    }
}

/// Soulseek as a [`Source`]: search on demand, download from ranked peers.
#[derive(Debug)]
pub struct SoulseekSource {
    credentials: SoulseekCredentials,
    download: DownloadConfig,
    peers: Mutex<Vec<PeerCandidate>>,
    /// Extras of the most recent search, keyed by the audio file's remote
    /// path; the same snapshot semantics as `peers`.
    extras: Mutex<HashMap<String, Vec<PeerExtra>>>,
}

impl SoulseekSource {
    /// Never touches the network and never constructs a `Client`.
    pub fn new(credentials: SoulseekCredentials, download: DownloadConfig) -> SoulseekSource {
        SoulseekSource {
            credentials,
            download,
            peers: Mutex::new(Vec::new()),
            extras: Mutex::new(HashMap::new()),
        }
    }

    /// Snapshot of the peer set produced by the most recent search.
    pub fn peers(&self) -> Vec<PeerCandidate> {
        self.peers
            .lock()
            .map(|peers| peers.clone())
            .unwrap_or_default()
    }

    /// Replaces the snapshot; a poisoned mutex only loses the snapshot.
    fn store_peers(&self, peers: Vec<PeerCandidate>) {
        if let Ok(mut slot) = self.peers.lock() {
            *slot = peers;
        }
    }

    /// Replaces both search snapshots; a poisoned mutex only loses them.
    fn store_search(&self, peers: Vec<PeerCandidate>, extras: HashMap<String, Vec<PeerExtra>>) {
        self.store_peers(peers);
        if let Ok(mut slot) = self.extras.lock() {
            *slot = extras;
        }
    }

    /// Extras recorded next to `filename` by the most recent search; a
    /// poisoned mutex only loses them.
    fn extras_for(&self, filename: &str) -> Vec<PeerExtra> {
        self.extras
            .lock()
            .ok()
            .and_then(|map| map.get(filename).cloned())
            .unwrap_or_default()
    }

    async fn reserve_session(&self) -> anyhow::Result<File> {
        let path = crate::config::state_path().with_extension("soulseek.lock");
        let wait = Duration::from_secs(self.download.timeout_sec) / 2;
        session_slot(&path, wait).await
    }

    async fn find_peers(
        &self,
        query: &str,
        observer: Option<&dyn SearchObserver>,
        accept: impl Fn(&PeerCandidate) -> bool + Send,
    ) -> anyhow::Result<Vec<PeerCandidate>> {
        let start = Instant::now();
        let slot = self.reserve_session().await?;
        let credentials = self.credentials.clone();
        let budget = Duration::from_secs(self.download.timeout_sec);
        let text = query.to_owned();
        let (updates, mut snapshots) = watch::channel(Vec::new());
        let task = tokio::task::spawn_blocking(move || {
            // A cancelled request must not release the slot before the client disconnects.
            let _slot = slot;
            search_streaming(&credentials, &text, start, budget, &updates)
        });
        while snapshots.changed().await.is_ok() {
            if let Some(observer) = observer {
                let releases = snapshots
                    .borrow_and_update()
                    .iter()
                    .filter(|peer| accept(peer))
                    .map(release_from_peer)
                    .collect();
                observer.on_partial(&group_releases(releases, 0.0));
            }
        }
        let mut hits = task.await??;
        hits.peers.retain(accept);
        check_session(hits.loss, !hits.peers.is_empty())?;
        self.store_search(hits.peers.clone(), hits.extras);
        Ok(hits.peers)
    }

    async fn text_search(
        &self,
        q: &Query,
        observer: Option<&dyn SearchObserver>,
    ) -> anyhow::Result<Vec<Release>> {
        let query = q
            .text
            .as_deref()
            .or(q.url.as_deref())
            .unwrap_or_default()
            .trim();
        if query.is_empty() {
            anyhow::bail!("пустой поисковый запрос");
        }
        // One canonical string, so the wire registration and the filter agree.
        let query = strip_format_words(query);
        if query.is_empty() {
            anyhow::bail!(
                "запрос состоит только из форматных слов, укажите исполнителя или название"
            );
        }
        let peers = self
            .find_peers(&query, observer, |peer| {
                matches_query(&query, &release_from_peer(peer))
            })
            .await?;
        Ok(peers.iter().map(release_from_peer).collect())
    }
}

#[async_trait::async_trait]
impl Source for SoulseekSource {
    fn id(&self) -> SourceId {
        SourceId::Soulseek
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: true,
        }
    }

    fn auth_state(&self) -> AuthState {
        if self.credentials.username.is_empty() || self.credentials.password.is_empty() {
            AuthState::Missing
        } else {
            AuthState::Ok
        }
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        self.text_search(q, None).await
    }

    async fn search_observed(
        &self,
        q: &Query,
        observer: &dyn SearchObserver,
    ) -> anyhow::Result<Vec<Release>> {
        self.text_search(q, Some(observer)).await
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let query = q.url.as_deref().unwrap_or_default().trim();
        if query.is_empty() {
            anyhow::bail!("пустой поисковый запрос");
        }
        let peers = self.find_peers(query, None, |_| true).await?;
        Ok(peers.iter().map(release_from_peer).collect())
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        let query = format!("{} {}", release.artist, release.title);
        let peers = self
            .find_peers(query.trim(), None, |peer| {
                is_relevant(release, &release_from_peer(peer))
            })
            .await?;
        Ok(rank_peers(&peers)
            .iter()
            .map(|peer| into_candidate(peer, release))
            .collect())
    }

    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        let Locator::Soulseek {
            username,
            filename,
            size,
        } = &candidate.locator
        else {
            anyhow::bail!("кандидат не принадлежит Soulseek");
        };

        let _slot = self.reserve_session().await?;
        let mut peers: Vec<PeerCandidate> = rank_peers(&self.peers())
            .into_iter()
            .filter(|peer| peer.filename == *filename)
            .collect();
        if peers.is_empty() {
            peers.push(PeerCandidate {
                username: username.clone(),
                filename: filename.clone(),
                size: *size,
                slots: 1,
                speed: 0,
                quality: candidate.quality.clone(),
            });
        }

        let transfer = LibSoulseekTransfer {
            credentials: self.credentials.clone(),
            download: self.download.clone(),
        };
        let extras = self.extras_for(filename);
        tokio::task::block_in_place(|| {
            download_with_extras(&transfer, &peers, &extras, dest, sink)
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn competing_operations_wait_for_disconnect_and_release_the_slot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.soulseek.lock");
        let first = session_slot(&path, Duration::ZERO).await.unwrap();
        let busy = session_slot(&path, Duration::ZERO).await.unwrap_err();
        assert!(busy.to_string().contains("занята"));
        assert!(crate::pipeline::transient(&busy));
        let second = session_slot(&path, Duration::from_secs(1));
        tokio::pin!(second);
        assert!(futures_util::poll!(&mut second).is_pending());
        drop(first);
        drop(second.await.unwrap());
        assert!(session_slot(&path, Duration::ZERO).await.is_ok());
    }

    #[test]
    fn a_lost_session_is_not_an_empty_search_or_a_reason_to_discard_hits() {
        assert!(check_session(None, false).is_ok());
        let lost = Some(SessionLoss::Disconnected);
        let err = check_session(lost, false).unwrap_err();
        assert!(crate::pipeline::transient(&err));
        assert!(check_session(lost, true).is_ok());
        let displaced = check_session(Some(SessionLoss::Displaced), false).unwrap_err();
        assert!(!crate::pipeline::transient(&displaced));
        assert!(displaced.to_string().contains("другой клиент"));
    }

    #[test]
    fn dropped_peer_and_transfer_timeouts_reach_the_retry_policy() {
        for status in [None, Some(DownloadStatus::TimedOut)] {
            let (tx, rx) = std::sync::mpsc::channel();
            if let Some(status) = status {
                tx.send(status).unwrap();
            }
            drop(tx);
            let error = drain_transfer(rx, Duration::ZERO, &NoopSink).unwrap_err();
            assert!(crate::pipeline::transient(&error), "{error}");
        }
    }

    /// The live search reads the same client from the poller while a helper
    /// thread owns the search window; without `Sync` that split is unsound.
    #[test]
    fn client_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Client>();
    }

    /// A client that does not listen never sends `SetWaitPort`, so peers never
    /// answer a search; the port is what the crate announces by default.
    #[test]
    fn search_client_listens_on_default_port() {
        let settings = client_settings("user", "pass");
        assert!(settings.enable_listen, "search client must listen");
        assert_eq!(settings.listen_port, 2234);
        assert_eq!(settings.username, "user");
        assert_eq!(settings.password, "pass");
    }
}
