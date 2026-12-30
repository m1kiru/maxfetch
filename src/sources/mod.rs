//! Source contract and the static source registry.
//!
//! This module defines what a source is: its [`Capabilities`], its
//! [`AuthState`], the [`Query`] it can be asked, and the [`Source`] trait it
//! implements. [`registry`] answers "which sources exist in this build" and
//! registers the implementations this build carries; [`enabled_in`] is the
//! single place where `config.sources.enabled` is turned into a list of
//! ready-to-use ids.

pub mod archive;
pub mod bandcamp;
pub mod beatport;
pub mod deezer;
pub mod deezer_crypto;
mod diagnostics;
pub mod jamendo;
pub mod oauth;
pub mod qobuz;
pub mod soulseek;
pub mod soundcloud;
pub mod spotify;
pub mod telegram;
pub mod tidal;
pub mod torrent;
pub mod youtube;

pub use diagnostics::SourceIssue;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::config::{Config, Credentials};
use crate::fetch::ProgressSink;
use crate::matching::ReleaseGroup;
use crate::model::{Candidate, Quality, Release, SourceId};

use archive::ArchiveSource;
use bandcamp::BandcampSource;
use jamendo::JamendoSource;
use qobuz::HttpQobuzClient;
use qobuz::QobuzSource;
use soulseek::SoulseekSource;
use soundcloud::SoundCloudSource;
use spotify::{RspotifyApi, SpotifyApi, SpotifySource, UnconfiguredApi};
use youtube::YoutubeSource;

/// What a source can do, independent of its current configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// The source delivers audio files.
    pub audio: bool,
    /// The source only exposes catalogue metadata.
    pub metadata_only: bool,
    /// The source can deliver lossless audio.
    pub lossless: bool,
    /// The source cannot work without credentials.
    pub needs_auth: bool,
}

impl Capabilities {
    pub(crate) fn public_catalogue(self) -> bool {
        self.metadata_only && !self.needs_auth
    }
}

/// Current authorisation state of a source.
///
/// Obtained without any I/O: the TUI calls it on every redraw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthState {
    /// The source needs no authorisation.
    NotNeeded,
    /// Credentials are absent.
    Missing,
    /// Credentials are present and valid.
    Ok,
    /// The key or token was rejected.
    Expired,
}

/// A single explicitly addressed item.
#[derive(Clone, Debug, PartialEq)]
pub enum QueryItem {
    Track { source: SourceId, id: String },
    Album { source: SourceId, id: String },
    Playlist { source: SourceId, id: String },
}

/// A request addressed by free text, by URL, or by explicit items.
///
/// At most one of the three is expected to be populated; enforcing that is the
/// caller's job, not this type's.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Query {
    pub text: Option<String>,
    pub url: Option<String>,
    pub items: Vec<QueryItem>,
    /// The recording named by a `fetch --input` row, when the CSV carried one.
    ///
    /// Sources may ignore it; the caller uses it to keep only the hits that
    /// carry exactly this ISRC, which is stronger evidence than a fuzzy
    /// artist/title match.
    pub isrc: Option<String>,
}

/// Reported state of one source, as surfaced to the UI.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceStatus {
    pub id: SourceId,
    pub capabilities: Capabilities,
    pub auth: AuthState,
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchState {
    Waiting(Instant),
    Done(Duration),
    Failed(Duration),
    Timeout(Duration),
    Problem(Duration, SourceIssue),
}

impl SearchState {
    pub fn issue(self) -> Option<SourceIssue> {
        match self {
            Self::Failed(_) => Some(SourceIssue::Other),
            Self::Timeout(_) => Some(SourceIssue::Timeout),
            Self::Problem(_, issue) => Some(issue),
            Self::Waiting(_) | Self::Done(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchProgress {
    pub source: SourceId,
    pub state: SearchState,
    /// Number of records in this source's latest answer, before grouping.
    pub records: usize,
}

/// Receives results while a search is still running.
///
/// Every method has an empty default body, so an observer that only cares about
/// one signal implements nothing else. Callbacks must be quick and must not
/// block: they run on the search task, between source polls.
///
/// `Send + Sync` keeps `&dyn SearchObserver` usable across the `Send` future a
/// source's `#[async_trait]` method returns, and lets a source call back from
/// its own worker thread.
pub trait SearchObserver: Send + Sync {
    /// Only sources actually queried, including those yet to answer.
    fn on_progress(&self, _sources: &[SearchProgress]) {}

    /// A replacement snapshot. A failed source can lose its provisional rows.
    fn on_partial(&self, _groups: &[ReleaseGroup]) {}

    /// One source failed; the rest of the search continues.
    fn on_source_error(&self, _source: SourceId, _error: &str) {}
}

/// Receives candidates while a group expansion is still running.
///
/// Mirrors [`SearchObserver`]: every method has an empty default body, the
/// callbacks must be quick and must not block, and `Send + Sync` keeps
/// `&dyn CandidateObserver` usable across the `Send` future an
/// `#[async_trait]` method returns.
pub trait CandidateObserver: Send + Sync {
    /// The full snapshot of the candidates accumulated so far, after one more
    /// source answered. Later calls never shrink the set; `total` is how many
    /// sources were asked in all.
    fn on_partial(&self, _source: SourceId, _candidates: &[Candidate], _total: usize) {}

    /// One source failed; the rest of the collection continues.
    fn on_source_error(&self, _source: SourceId, _error: &str) {}
}

/// The contract every source implements.
#[async_trait]
pub trait Source: Send + Sync {
    /// Identifies the source; pure, no I/O.
    fn id(&self) -> SourceId;

    /// Static capabilities of the source.
    fn capabilities(&self) -> Capabilities;

    /// Current authorisation state; must not touch the network.
    fn auth_state(&self) -> AuthState;

    /// Optional diagnosis to show next to the status; must not touch the network.
    ///
    /// Defaults to "nothing to add"; a source overrides it when the message
    /// depends on its own configuration (for example a configured binary path).
    fn detail(&self) -> Option<String> {
        None
    }

    /// Reports the source's state as one value; must not touch the network.
    ///
    /// Defaults to the three plain accessors above plus [`Source::detail`]. A
    /// source overrides it when its diagnosis depends on more than `detail`
    /// can say (for example a freshly renewed key pair).
    fn status(&self) -> SourceStatus {
        SourceStatus {
            id: self.id(),
            capabilities: self.capabilities(),
            auth: self.auth_state(),
            detail: self.detail(),
        }
    }

    /// Searches by free text, URL or explicit items.
    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>>;

    /// Like [`Source::search`], but a source may report progress to `observer`.
    ///
    /// Defaults to the plain search, so every existing source streams naturally:
    /// its whole answer is one partial snapshot.
    async fn search_observed(
        &self,
        q: &Query,
        _observer: &dyn SearchObserver,
    ) -> anyhow::Result<Vec<Release>> {
        self.search(q).await
    }

    /// Resolves an explicit request into the releases it refers to.
    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>>;

    /// Can look up a recording by metadata when this source has no ID in the group.
    fn supports_cross_source_lookup(&self) -> bool {
        matches!(
            self.id(),
            SourceId::Soulseek | SourceId::Telegram | SourceId::Torrent
        )
    }

    /// Lists the downloadable candidates for `release`.
    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>>;

    /// Only opt in when the body is the final audio file, not an archive or a stream to remux.
    async fn http_request(
        &self,
        _candidate: &Candidate,
    ) -> anyhow::Result<Option<reqwest::RequestBuilder>> {
        Ok(None)
    }

    /// Downloads `candidate` into `dest`, reporting progress to `sink`.
    ///
    /// `dest` is the path already chosen by the caller; creating directories,
    /// `.part` suffixes and the atomic rename are the source's business.
    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        let request = self
            .http_request(candidate)
            .await?
            .ok_or_else(|| anyhow::anyhow!("источник не поддерживает загрузку"))?;
        crate::fetch::download_request(request, dest, sink).await
    }

    /// Downloads `candidate` into `dest` and reports the quality measured from
    /// the bytes on disk, when the source can measure them.
    ///
    /// `Some(quality)` describes the file that was just written, so the
    /// pipeline compares a probe against a probe. `None` means the claim in
    /// `candidate.quality` stands.
    async fn download_measured(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<Option<Quality>> {
        self.download(candidate, dest, sink).await?;
        Ok(None)
    }
}

/// Returns every source compiled into this build.
///
/// The registry never filters by configuration: it answers "what exists",
/// not "what is enabled". Selection happens in [`enabled_in`], so a
/// registered but disabled source stays visible and does not participate
/// in a run. The order is fixed — Soulseek, YouTube, Spotify, Bandcamp,
/// SoundCloud, Qobuz, Tidal, Deezer, Beatport, Torrent, Telegram, Archive,
/// Jamendo — so the CLI and the TUI render a stable list. No constructor
/// opens a socket or reads `credentials.toml`.
pub fn registry(config: &Config, credentials: &Credentials) -> Vec<Box<dyn Source>> {
    let mut sources: Vec<Box<dyn Source>> = Vec::with_capacity(13);

    sources.push(Box::new(SoulseekSource::new(
        credentials.soulseek.clone().unwrap_or_default(),
        config.download.clone(),
    )));
    sources.push(Box::new(YoutubeSource::new(
        &config.youtube,
        &config.media,
        &config.download,
    )));

    let api: Arc<dyn SpotifyApi> = match &credentials.spotify {
        Some(spotify) if !spotify.client_id.is_empty() && !spotify.client_secret.is_empty() => {
            Arc::new(RspotifyApi::new(
                spotify.client_id.clone(),
                spotify.client_secret.clone(),
            ))
        }
        _ => Arc::new(UnconfiguredApi),
    };
    let (client_id, client_secret) = match &credentials.spotify {
        Some(spotify) => (spotify.client_id.clone(), spotify.client_secret.clone()),
        None => (String::new(), String::new()),
    };
    sources.push(Box::new(SpotifySource::new(api, client_id, client_secret)));

    sources.push(Box::new(BandcampSource::new(config, credentials)));
    sources.push(Box::new(SoundCloudSource::new(config, credentials)));
    // Qobuz goes last: its source is always constructed, even without a
    // `[qobuz]` section, so the user can read why it does nothing.
    sources.push(Box::new(QobuzSource::with_dir(
        Box::new(HttpQobuzClient::new(qobuz::DEFAULT_HTTP_TIMEOUT_SEC)),
        credentials.qobuz.clone(),
        &crate::config::config_dir(),
    )));

    // The stage-3 sources are always constructed, even without their section,
    // so the user can read why they do nothing.
    sources.push(Box::new(tidal::TidalSource::new(
        credentials.tidal.clone().unwrap_or_default(),
    )));
    sources.push(Box::new(deezer::DeezerSource::new(
        credentials.deezer.clone().unwrap_or_default(),
    )));
    // Beatport has no `Default`: it takes the `Option` itself.
    sources.push(Box::new(beatport::BeatportSource::new(
        credentials.beatport.clone(),
    )));
    // Torrent goes last: the engine opens its session lazily, so construction
    // stays offline even though the source needs Prowlarr credentials.
    sources.push(Box::new(torrent::TorrentSource::new(
        credentials.prowlarr.as_ref(),
        Arc::new(torrent::RqbitEngine::new()),
        config.download.clone(),
    )));
    sources.push(Box::new(telegram::TelegramSource::new(
        config.telegram.clone(),
        credentials.telegram.clone(),
        crate::config::config_dir().join("telegram.session"),
        config.download.timeout_sec,
    )));
    // The openly published sources go last: Archive needs nothing, Jamendo
    // needs a client id, and both stay quiet until the user enables them.
    sources.push(Box::new(ArchiveSource::new(&config.archive)));
    sources.push(Box::new(JamendoSource::new(
        credentials.jamendo.clone(),
        &config.jamendo,
    )));

    sources
}

/// One status per source, with the Russian diagnosis in `detail`.
///
/// Nothing here touches the network. Each source answers for itself through
/// [`Source::status`]; the fallback hint about the credentials section is only
/// added when the source has nothing to say and its credentials are missing.
pub fn source_statuses(sources: &[Box<dyn Source>]) -> Vec<SourceStatus> {
    sources
        .iter()
        .map(|source| {
            let mut status = source.status();
            if status.detail.is_none() {
                status.detail = credential_hint(status.id, status.auth);
            }
            status
        })
        .collect()
}

/// Points a source without credentials at the section it needs.
///
/// Derived from [`SourceId`] and [`AuthState`] alone, so it needs no `Config`.
fn credential_hint(id: SourceId, auth: AuthState) -> Option<String> {
    if auth != AuthState::Missing {
        return None;
    }
    match id {
        SourceId::Soulseek => Some(
            "нет данных для входа в Soulseek: секция [soulseek] в credentials.toml".to_string(),
        ),
        SourceId::Spotify => Some(
            "нет client_id/client_secret Spotify: секция [spotify] в credentials.toml".to_string(),
        ),
        SourceId::Telegram => {
            Some("нет авторизации Telegram: выполните maxfetch auth login telegram".to_string())
        }
        SourceId::Jamendo => {
            Some("нет client_id Jamendo: секция [jamendo] в credentials.toml".to_string())
        }
        _ => None,
    }
}

/// Why `source` is skipped in this run; `None` when it can be used.
pub fn skip_reason(source: &dyn Source) -> Option<String> {
    if source.capabilities().public_catalogue() {
        return None;
    }
    match source.auth_state() {
        AuthState::Missing => Some(format!(
            "источник {} пропущен: нет авторизации",
            source.id().as_str()
        )),
        AuthState::Expired => Some(format!(
            "источник {} пропущен: ключи протухли",
            source.id().as_str()
        )),
        AuthState::Ok | AuthState::NotNeeded => None,
    }
}

/// Keeps the ids that `config.sources.enabled` lists, in the order of `ids`.
///
/// This is the only selection point; pipeline, TUI and CLI must call it instead
/// of comparing source names themselves. An empty configured list keeps every
/// id, because "no list at all" means "everything enabled".
pub fn enabled_in(ids: &[SourceId], config: &Config) -> Vec<SourceId> {
    if config.sources.enabled.is_empty() {
        return ids.to_vec();
    }

    for name in &config.sources.enabled {
        if SourceId::from_str(name).is_none() {
            tracing::warn!(name = %name, "unknown source name in config.sources.enabled");
        }
    }

    ids.iter()
        .copied()
        .filter(|id| is_enabled(id, config))
        .collect()
}

/// Tells whether `id` appears in `config.sources.enabled`.
///
/// Case-sensitive, like [`SourceId::as_str`]; values in `config.toml` are
/// lower-case by convention.
pub fn is_enabled(id: &SourceId, config: &Config) -> bool {
    config.sources.enabled.iter().any(|e| e == id.as_str())
}
