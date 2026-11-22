//! Torrent source: Prowlarr search, quality heuristics and the download seam.
//!
//! Prowlarr is the single gateway to the indexers the user runs, so this
//! source speaks its search API directly (`GET /api/v1/search`) and maps one
//! result record onto one [`Release`] plus one [`Candidate`]. The actual
//! torrent transfer is behind [`TorrentEngine`]: the source never talks to a
//! BitTorrent session itself, which keeps the search side testable offline and
//! lets the real client be injected later.
//!
//! Quality is an honest heuristic over the release title only, because a
//! torrent advertises no audio metadata before it is downloaded.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use serde::Deserialize;

use crate::config::ProwlarrCredentials;
use crate::fetch::ProgressSink;
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::sources::{AuthState, Capabilities, Query, Source};

/// The Russian diagnosis shown while the Prowlarr section is incomplete.
const MISSING_DETAIL: &str = "укажите [prowlarr] url и api_key в credentials.toml";

/// One audio file to pull out of a torrent.
///
/// Everything the engine needs is already resolved here: the info hash, the
/// Prowlarr download proxy (the only path to private indexers), the API key it
/// needs, the title used to pick a file inside the torrent, the destination,
/// and the overall time budget for the transfer phase.
#[derive(Clone, Debug)]
pub struct TorrentFetch {
    /// Hex info hash as Prowlarr reports it.
    pub info_hash: String,
    /// Prowlarr's `.torrent` proxy URL; `None` when the indexer gave no link.
    pub download_url: Option<String>,
    /// Prowlarr API key, sent as `X-Api-Key`.
    pub api_key: String,
    /// Release title, used to choose the audio file inside the torrent.
    pub title: String,
    /// Final file path; the engine writes it atomically.
    pub dest: PathBuf,
    /// Overall limit for the transfer phase, in seconds.
    pub timeout_sec: u64,
}

/// Transfers one audio file out of a torrent into [`TorrentFetch::dest`].
///
/// The engine owns the BitTorrent session: it resolves metadata, picks the
/// audio file, reports progress, writes `dest` atomically and returns the size
/// of the written file. The source only builds the request. The engine speaks
/// through [`ProgressSink::on_progress`]; [`ProgressSink::on_finished`] belongs
/// to the source, which calls it once with the returned size after the engine
/// reports success.
#[async_trait]
pub trait TorrentEngine: Send + Sync {
    /// Downloads the audio file described by `fetch`, reporting progress to
    /// `sink`, and returns the number of bytes written to `fetch.dest`.
    async fn download_audio(
        &self,
        fetch: &TorrentFetch,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<u64>;
}

/// Maps a release title onto a quality guess.
///
/// Prowlarr exposes free text only, so the wider marker wins: 192 kHz beats
/// 24-bit/96 kHz, which beats a plain `FLAC`/`Lossless` tag, which beats
/// `320`. A title without any marker is reported as lossy with unknown
/// numbers rather than guessed into a lossless tier.
pub fn quality_from_title(title: &str) -> Quality {
    let lower = title.to_lowercase();
    if lower.contains("192khz") {
        return flac(24, 192_000);
    }
    if lower.contains("24bit") || lower.contains("96khz") {
        return flac(24, 96_000);
    }
    if lower.contains("flac") || lower.contains("lossless") {
        return flac(16, 44_100);
    }
    if lower.contains("320") {
        return Quality {
            lossless: false,
            container: Container::Mp3,
            bit_depth: None,
            sample_rate: None,
            bitrate_kbps: Some(320),
        };
    }
    // The codec of an unmarked lossy release is unknown; MP3 is the common
    // case, and the probe stage re-derives the real container later.
    Quality {
        lossless: false,
        container: Container::Mp3,
        bit_depth: None,
        sample_rate: None,
        bitrate_kbps: None,
    }
}

/// Splits a release title into artist and title on the first `" - "`.
///
/// Without a separator the whole string stays the title and the artist falls
/// back to the search text, which is all Prowlarr gives us.
fn split_title(record: &str, query: &str) -> (String, String) {
    match record.split_once(" - ") {
        Some((artist, title)) => (artist.trim().to_string(), title.trim().to_string()),
        None => (query.trim().to_string(), record.trim().to_string()),
    }
}

/// The FLAC shape shared by the three lossless heuristics.
fn flac(bit_depth: u8, sample_rate: u32) -> Quality {
    Quality {
        lossless: true,
        container: Container::Flac,
        bit_depth: Some(bit_depth),
        sample_rate: Some(sample_rate),
        bitrate_kbps: None,
    }
}

/// Percent-encodes a value for the query string.
///
/// Only the RFC 3986 unreserved bytes survive; everything else, including
/// every non-ASCII byte of UTF-8, becomes `%XX`.
fn urlencode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// One record of the Prowlarr search answer.
///
/// Only the fields this source consumes are declared; Prowlarr sends many
/// more and they are ignored. `magnetUrl` is part of the documented shape but
/// the magnet is built from the info hash later, so it is only kept for
/// debugging. `title` and `size` are optional because Prowlarr emits `null`
/// for them on some indexers: such a record is skipped, not fatal.
#[derive(Debug, Deserialize)]
struct ProwlarrSearchItem {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    indexer: String,
    #[serde(rename = "infoHash", default)]
    info_hash: Option<String>,
    #[serde(default)]
    seeders: Option<u32>,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(rename = "downloadUrl", default)]
    download_url: Option<String>,
    // Declared to document the shape; magnets are rebuilt from the info hash
    // later (`build_magnet` in the engine task), so nothing reads it yet.
    #[allow(dead_code)]
    #[serde(rename = "magnetUrl", default)]
    magnet_url: Option<String>,
}

impl ProwlarrSearchItem {
    /// The record's info hash, or an empty string when Prowlarr omitted it.
    fn info_hash(&self) -> &str {
        self.info_hash.as_deref().unwrap_or_default()
    }

    /// The record's title, or an empty string when Prowlarr sent `null`.
    fn title(&self) -> &str {
        self.title.as_deref().unwrap_or_default()
    }

    /// Whether this record is a usable torrent result.
    ///
    /// Usenet records are out of scope, a record without an info hash cannot
    /// be addressed again, and a torrent with zero seeders cannot be fetched.
    /// An unknown seeder count (`null`) is kept: Prowlarr reports it for
    /// trackers that do not expose stats, and the release may still work.
    /// A record with a `null` title or size is skipped: there is nothing to
    /// match the audio file against and nothing to rank it by.
    fn is_usable(&self) -> bool {
        let torrent = self
            .protocol
            .as_deref()
            .is_some_and(|protocol| protocol.eq_ignore_ascii_case("torrent"));
        torrent
            && !self.info_hash().is_empty()
            && self.seeders != Some(0)
            && !self.title().trim().is_empty()
            && self.size.is_some()
    }

    /// Builds the release for this record; `query` is the fallback artist.
    fn to_release(&self, query: &str) -> Release {
        let (artist, title) = split_title(self.title(), query);
        Release {
            title,
            artist,
            album: None,
            track_no: None,
            duration_sec: None,
            isrc: None,
            year: None,
            source: SourceId::Torrent,
            source_item_id: self.info_hash().to_string(),
        }
    }

    /// Builds the candidate for this record on top of `release`.
    fn to_candidate(&self, release: &Release) -> Candidate {
        Candidate {
            source: SourceId::Torrent,
            release: release.clone(),
            quality: quality_from_title(self.title()),
            size_bytes: self.size,
            locator: Locator::Prowlarr {
                info_hash: self.info_hash().to_string(),
                seeders: self.seeders,
                indexer: self.indexer.clone(),
                download_url: self.download_url.clone(),
            },
        }
    }
}

/// The Prowlarr-backed source: search, resolution and candidate listing.
///
/// The engine is stored now so the download step can be added without
/// changing the constructor; the search side never touches it.
pub struct TorrentSource {
    credentials: Option<ProwlarrCredentials>,
    engine: Arc<dyn TorrentEngine>,
    timeout_sec: u64,
    http: reqwest::Client,
    /// Prowlarr base URL without a trailing slash; empty without credentials.
    base_url: String,
}

/// Prints the URL but masks the API key held in `credentials`.
impl std::fmt::Debug for TorrentSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TorrentSource")
            .field("url", &self.base_url)
            .field("api_key", &self.credentials.as_ref().map(|_| "***"))
            .field("timeout_sec", &self.timeout_sec)
            .finish()
    }
}

impl TorrentSource {
    /// Builds the source from an optional `[prowlarr]` section.
    ///
    /// A missing or half-filled section starts `Missing`; the constructor
    /// never opens a socket.
    pub fn new(
        credentials: Option<&ProwlarrCredentials>,
        engine: Arc<dyn TorrentEngine>,
        timeout_sec: u64,
    ) -> TorrentSource {
        let credentials = credentials.cloned().filter(Self::is_configured);
        let base_url = credentials
            .as_ref()
            .map(|creds| creds.url.trim_end_matches('/').to_string())
            .unwrap_or_default();
        let http = crate::fetch::http_client(timeout_sec).unwrap_or_else(|error| {
            tracing::warn!(error = %error, "torrent: http client fell back to defaults");
            reqwest::Client::new()
        });
        TorrentSource {
            credentials,
            engine,
            timeout_sec,
            http,
            base_url,
        }
    }

    /// Whether both Prowlarr fields are filled.
    ///
    /// Deliberately no `trim()`: a whitespace-only value is an input mistake
    /// the user should see as rejected rather than have silently rewritten.
    fn is_configured(credentials: &ProwlarrCredentials) -> bool {
        !credentials.url.is_empty() && !credentials.api_key.is_empty()
    }

    /// The API key, or the Russian hint when the section is incomplete.
    fn api_key(&self) -> anyhow::Result<&str> {
        match &self.credentials {
            Some(credentials) => Ok(&credentials.api_key),
            None => bail!("Prowlarr: {MISSING_DETAIL}"),
        }
    }

    /// The base URL, or the Russian hint when the section is incomplete.
    fn require_base_url(&self) -> anyhow::Result<&str> {
        if self.base_url.is_empty() {
            bail!("Prowlarr: {MISSING_DETAIL}");
        }
        Ok(&self.base_url)
    }

    /// The download engine, kept for the transfer step.
    pub fn engine(&self) -> &Arc<dyn TorrentEngine> {
        &self.engine
    }

    /// The transfer time budget handed to the engine, in seconds.
    pub fn timeout_sec(&self) -> u64 {
        self.timeout_sec
    }

    /// One search request, mapped onto the raw records that survived the
    /// filters.
    async fn search_items(&self, text: &str) -> anyhow::Result<Vec<ProwlarrSearchItem>> {
        let base = self.require_base_url()?;
        let api_key = self.api_key()?;
        // `reqwest`'s `query` helper needs a feature this build does not
        // enable, so the query string is assembled here.
        let url = format!(
            "{base}/api/v1/search?query={}&type=music",
            urlencode(text.trim())
        );
        let response = self
            .http
            .get(&url)
            .header("X-Api-Key", api_key)
            .send()
            .await
            .map_err(|error| {
                tracing::warn!(error = %error, "torrent: prowlarr search request failed");
                anyhow!("сервис Prowlarr недоступен: поиск не выполнен")
            })?;

        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            bail!(
                "Prowlarr: ключ API отклонён (HTTP {status}), проверьте [prowlarr] api_key \
                 в credentials.toml"
            );
        }
        if !(200..300).contains(&status) {
            bail!("Prowlarr: сервер ответил HTTP {status}");
        }

        let items: Vec<ProwlarrSearchItem> = response.json().await.map_err(|error| {
            tracing::warn!(error = %error, "torrent: malformed prowlarr answer");
            anyhow!("Prowlarr: непонятный ответ поиска")
        })?;
        Ok(items
            .into_iter()
            .filter(ProwlarrSearchItem::is_usable)
            .collect())
    }

    /// The search text of a query, or a Russian error when it is empty.
    fn query_text(q: &Query) -> anyhow::Result<String> {
        let text = q.text.as_deref().unwrap_or_default().trim().to_string();
        if text.is_empty() {
            bail!("пустой поисковый запрос");
        }
        Ok(text)
    }

    /// The engine request for `candidate`, or a Russian error when the
    /// candidate is not a Prowlarr locator.
    ///
    /// The Prowlarr download proxy is the only path to private indexers, so the
    /// API key travels with the request even though it is also needed for the
    /// search: the engine sends it to `download_url`.
    fn fetch_for(&self, candidate: &Candidate, dest: &Path) -> anyhow::Result<TorrentFetch> {
        let Locator::Prowlarr {
            info_hash,
            download_url,
            ..
        } = &candidate.locator
        else {
            bail!("торрент-источник получил кандидата другого источника");
        };
        Ok(TorrentFetch {
            info_hash: info_hash.clone(),
            download_url: download_url.clone(),
            api_key: self.api_key()?.to_string(),
            title: candidate.release.title.clone(),
            dest: dest.to_path_buf(),
            timeout_sec: self.timeout_sec,
        })
    }
}

#[async_trait]
impl Source for TorrentSource {
    fn id(&self) -> SourceId {
        SourceId::Torrent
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
        if self.credentials.is_some() {
            AuthState::Ok
        } else {
            AuthState::Missing
        }
    }

    fn detail(&self) -> Option<String> {
        match self.auth_state() {
            AuthState::Ok => None,
            _ => Some(MISSING_DETAIL.to_string()),
        }
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let text = Self::query_text(q)?;
        let items = self.search_items(&text).await?;
        Ok(items.iter().map(|item| item.to_release(&text)).collect())
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        // Prowlarr has no per-item endpoint: a text query is the only form.
        self.search(q).await
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        let text = format!("{} {}", release.artist, release.title);
        let items = self.search_items(text.trim()).await?;
        // A torrent release is looked up again by its own info hash; a release
        // from another source is a cross-source fallback, so every torrent is
        // a candidate. No match is an empty list, not an error.
        let selected = items.iter().filter(|item| {
            release.source != SourceId::Torrent || item.info_hash() == release.source_item_id
        });
        Ok(selected.map(|item| item.to_candidate(release)).collect())
    }

    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        // The engine owns the transfer: it resolves metadata, picks the audio
        // file, reports progress, writes `dest` atomically and cleans up its
        // own files. The source only maps the candidate onto the request, then
        // closes the attempt with the size the engine reports, so the sink
        // hears exactly one `on_finished` and only after the rename. An engine
        // error is returned unchanged so its Russian diagnosis reaches the
        // user.
        let fetch = self.fetch_for(candidate, dest)?;
        let written = self.engine.download_audio(&fetch, sink).await?;
        sink.on_finished(written);
        Ok(())
    }
}
