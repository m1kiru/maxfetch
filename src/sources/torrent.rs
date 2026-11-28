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
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use librqbit::api::TorrentIdOrHash;
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, Session};
use serde::Deserialize;
use tokio::sync::OnceCell;

use crate::config::{DownloadConfig, ProwlarrCredentials};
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
    /// The indexer's magnet link when Prowlarr sent one; it may carry the
    /// private tracker's passkey.
    pub magnet_url: Option<String>,
    /// Final file path; the engine writes it atomically.
    pub dest: PathBuf,
    /// Overall limit for the transfer phase, in seconds.
    pub timeout_sec: u64,
    /// Limit for resolving this torrent's metadata, in seconds.
    pub metadata_timeout_sec: u64,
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
/// more and they are ignored. `magnetUrl` is kept because a private indexer
/// puts its passkey there; see [`magnet_link`]. `title` and `size` are optional
/// because Prowlarr emits `null` for them on some indexers: such a record is
/// skipped, not fatal.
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
    /// The indexer's own magnet link, when it sends one.
    ///
    /// A private indexer puts its passkey into this link, so it beats a magnet
    /// rebuilt from the info hash; [`magnet_link`] makes that choice.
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
                magnet_url: self.magnet_url.clone().filter(|magnet| is_magnet(magnet)),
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
    metadata_timeout_sec: u64,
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
        download: DownloadConfig,
    ) -> TorrentSource {
        let credentials = credentials.cloned().filter(Self::is_configured);
        let base_url = credentials
            .as_ref()
            .map(|creds| creds.url.trim_end_matches('/').to_string())
            .unwrap_or_default();
        let http = crate::fetch::http_client(download.timeout_sec).unwrap_or_else(|error| {
            tracing::warn!(error = %error, "torrent: http client fell back to defaults");
            reqwest::Client::new()
        });
        TorrentSource {
            credentials,
            engine,
            timeout_sec: download.timeout_sec,
            metadata_timeout_sec: download.metadata_timeout_sec,
            http,
            base_url,
        }
    }

    /// The configured metadata budget, in seconds.
    pub fn metadata_timeout_sec(&self) -> u64 {
        self.metadata_timeout_sec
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
            magnet_url,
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
            magnet_url: magnet_url.clone(),
            dest: dest.to_path_buf(),
            timeout_sec: self.timeout_sec,
            metadata_timeout_sec: self.metadata_timeout_sec,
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

// --- RqbitEngine -----------------------------------------------------------
//
// The transfer side of the source. librqbit owns the BitTorrent session; this
// module maps one [`TorrentFetch`] onto two `add_torrent` calls (metadata
// first, the chosen file second) and writes the final file atomically.
//
// Ruling 7: the engine reports progress only. `on_finished` belongs to
// [`TorrentSource::download`], which calls it once after the rename.

/// The interval between `stats()` polls while the transfer runs.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Which phase of the attempt ran out of time.
///
/// The two phases differ in what is observable: the metadata phase has no
/// per-torrent peer data at all, while the transfer phase has real progress and
/// peer counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TorrentPhase {
    /// Resolving the info dictionary; no file has been touched yet.
    Metadata,
    /// Copying the chosen file's pieces into the session.
    Transfer,
}

/// Explains a timeout with the facts the phase actually observes.
///
/// `progress_bytes` is the last observed progress of the chosen file (always
/// zero in the metadata phase), `limit_sec` is the limit that actually expired,
/// and `seen_peers` says whether the engine observed any peer of this torrent.
/// `seen_peers` is only meaningful for the transfer phase: librqbit 9.1.0 hands
/// out the per-torrent handle only after `add_torrent` returns, so the metadata
/// phase never has peer data and ignores the flag. Its message states the
/// failure and admits that the cause is unknown instead of blaming an empty
/// swarm.
pub fn stalled_transfer_reason(
    phase: TorrentPhase,
    progress_bytes: u64,
    seen_peers: bool,
    limit_sec: u64,
) -> String {
    match phase {
        TorrentPhase::Metadata => format!(
            "не удалось получить метаданные торрента за {limit_sec} с: причина неизвестна — \
             раздача может быть медленной или мёртвой; попробуйте другого кандидата"
        ),
        TorrentPhase::Transfer if progress_bytes == 0 && seen_peers => format!(
            "раздача не отдала ни байта за {limit_sec} с, хотя пиры были: сидеры не отдают \
             данные — попробуйте другого кандидата"
        ),
        TorrentPhase::Transfer if progress_bytes == 0 => format!(
            "раздача не отдала ни байта за {limit_sec} с: сидеров, вероятно, нет — \
             попробуйте другого кандидата"
        ),
        TorrentPhase::Transfer => format!(
            "раздача отдала {progress_bytes} байт за {limit_sec} с и не успела: соединение \
             слишком медленное — попробуйте другого кандидата"
        ),
    }
}

/// The public trackers appended to every self-built magnet.
///
/// A private tracker often disables DHT, and a magnet without a `tr=` has no
/// way to find peers then. These three are the well-known public ones.
const TRACKERS: [&str; 3] = [
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://exodus.desync.com:6969/announce",
];

/// Whether `value` is a `magnet:` link.
///
/// Some indexers put their proxy URL into `magnetUrl` by mistake; only a real
/// magnet carries the passkey, so an `http(s)` value must never be treated as
/// one and copied into the candidate's `magnet_url`.
fn is_magnet(value: &str) -> bool {
    value.starts_with("magnet:")
}

/// Builds the magnet link for an info hash, with the public trackers.
pub fn build_magnet(info_hash: &str) -> String {
    let mut magnet = format!("magnet:?xt=urn:btih:{info_hash}");
    for tracker in TRACKERS {
        magnet.push_str("&tr=");
        magnet.push_str(&urlencode(tracker));
    }
    magnet
}

/// The magnet to hand the engine: the indexer's own link when it is one,
/// otherwise [`build_magnet`].
///
/// A private indexer embeds its passkey into `magnetUrl`; rebuilding the link
/// from the info hash would lose it, so a value that already starts with
/// `magnet:` wins untouched.
pub fn magnet_link(info_hash: &str, magnet_url: Option<&str>) -> String {
    match magnet_url {
        Some(magnet) if is_magnet(magnet) => magnet.to_string(),
        _ => build_magnet(info_hash),
    }
}

/// Checks that Prowlarr answers with the stored key.
///
/// One `GET {url}/api/v1/indexer`, the cheapest authenticated endpoint. The
/// answer is a Russian sentence for `auth status`: a 401/403 names the key, any
/// other non-2xx or a transport error says the service is unavailable. This
/// function never fails: the status line has to be printable either way.
pub async fn prowlarr_ping(url: &str, api_key: &str) -> String {
    let base = url.trim().trim_end_matches('/');
    let endpoint = format!("{base}/api/v1/indexer");
    let client = match crate::fetch::http_client(PING_TIMEOUT_SEC) {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(error = %error, "torrent: http client for the ping failed");
            return "Prowlarr недоступен".to_string();
        }
    };
    let response = client
        .get(&endpoint)
        .header("X-Api-Key", api_key)
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(error = %error, "torrent: prowlarr ping request failed");
            return "Prowlarr недоступен".to_string();
        }
    };

    match response.status().as_u16() {
        200..=299 => "Prowlarr доступен".to_string(),
        401 | 403 => "Prowlarr: неверный API-ключ".to_string(),
        _ => "Prowlarr недоступен".to_string(),
    }
}

/// How long the `auth status` ping may take, in seconds.
///
/// Short on purpose: `auth status` is interactive and a wrong host must not
/// stall the whole table.
const PING_TIMEOUT_SEC: u64 = 5;

/// Downloads the `.torrent` body behind Prowlarr's proxy link.
///
/// Returns the raw bytes: the answer is bencoded torrent data, not JSON. The
/// API key travels in `X-Api-Key`, the same header the search uses.
pub async fn fetch_torrent_bytes(
    url: &str,
    api_key: &str,
    timeout_sec: u64,
) -> anyhow::Result<Vec<u8>> {
    let http = crate::fetch::http_client(timeout_sec)?;
    let response = http
        .get(url)
        .header("X-Api-Key", api_key)
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "torrent: prowlarr download request failed");
            anyhow!("Prowlarr: не удалось скачать .torrent по ссылке раздачи")
        })?;

    let status = response.status().as_u16();
    if status == 401 || status == 403 {
        bail!(
            "Prowlarr: ключ API отклонён (HTTP {status}), проверьте [prowlarr] api_key \
             в credentials.toml"
        );
    }
    if !(200..300).contains(&status) {
        bail!("Prowlarr: скачивание .torrent ответило HTTP {status}");
    }

    let bytes = response.bytes().await.map_err(|error| {
        tracing::warn!(error = %error, "torrent: prowlarr download body unreadable");
        anyhow!("Prowlarr: не удалось прочитать тело .torrent")
    })?;
    Ok(bytes.to_vec())
}

/// A file inside the torrent: its path relative to the torrent root and size.
type TorrentFile = (String, u64);

/// The quality and packaging tokens stripped before comparing names.
///
/// Prowlarr titles and scene file names are full of them, but they never
/// identify the track, so keeping them kills the substring match.
const QUALITY_TOKENS: [&str; 12] = [
    "flac",
    "24bit",
    "96khz",
    "192khz",
    "320kbps",
    "mp3",
    "lossless",
    "hires",
    "official",
    "video",
    "remastered",
    "remaster",
];

/// Lower-cases a name and drops the parts that do not identify the track:
/// bracketed groups (`(…)`, `[…]`), [`QUALITY_TOKENS`], and extra spaces.
///
/// Both the release title and every torrent file name go through this, so the
/// substring match compares like with like: `"Get Lucky (FLAC) [24bit]"` and
/// `"Get Lucky.flac"` turn into `"get lucky"` and `"get lucky.flac"`, which
/// still meet.
pub fn normalize_title(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut depth = 0u32;
    for ch in text.to_lowercase().chars() {
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            _ => cleaned.push(ch),
        }
    }

    let words: Vec<String> = cleaned
        .split_whitespace()
        .filter(|word| !is_quality_word(word))
        .map(str::to_string)
        .collect();
    words.join(" ")
}

/// Whether a whitespace-delimited word is only quality tags.
///
/// Scene titles glue tags together (`24bit/96khz`, `FLAC/24bit`), so the whole
/// word is checked piece by piece: it counts as noise only when every piece
/// split on `/`, `\`, `|` or `,` is itself a [`QUALITY_TOKENS`] entry or a
/// compact `<number><unit>` tag such as `48khz`, `44100hz` or `16bit`. A plain
/// name such as `lucky.flac` has one piece that is not a token and survives.
fn is_quality_word(word: &str) -> bool {
    if QUALITY_TOKENS.contains(&word) {
        return true;
    }
    word.split(['/', '\\', '|', ','])
        .filter(|piece| !piece.is_empty())
        .all(|piece| QUALITY_TOKENS.contains(&piece) || is_compact_quality(piece))
}

/// Whether `piece` is a bare number followed by a quality unit.
///
/// The enumerated [`QUALITY_TOKENS`] cover the common spellings, but scene
/// names also carry sample rates and depths that would make the list endless
/// (`48khz`, `44100hz`, `88.2khz`, `16bit`). Requiring digits before a known
/// unit keeps titles with numbers (`track 24`) intact.
fn is_compact_quality(piece: &str) -> bool {
    let unit_start = piece
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .unwrap_or(piece.len());
    let (number, unit) = piece.split_at(unit_start);
    !number.is_empty()
        && number.chars().any(|ch| ch.is_ascii_digit())
        && matches!(unit, "bit" | "hz" | "khz" | "kbps")
}

/// Whether two info hashes name the same torrent.
///
/// The indexer and librqbit may disagree on letter case, and a hand-copied
/// value may carry surrounding whitespace, so both sides are trimmed and
/// compared case-insensitively. An empty side means "unknown", which can never
/// be treated as a match: downloading the wrong release silently is worse than
/// failing loudly.
pub fn info_hash_matches(expected: &str, actual: &str) -> bool {
    let expected = expected.trim();
    let actual = actual.trim();
    !expected.is_empty() && !actual.is_empty() && expected.eq_ignore_ascii_case(actual)
}

/// Picks the audio file to pull out of a torrent.
///
/// Every candidate must carry an extension [`Container::from_ext`] knows; the
/// priority is (1) lossless whose name matches the title, (2) the biggest
/// lossless, (3) lossy whose name matches the title, (4) the biggest lossy.
/// Both sides of the name match are run through [`normalize_title`] first, so
/// `"Get Lucky (FLAC) [24bit]"` still finds `Get Lucky.flac`; the comparison
/// itself stays a plain substring test, because a torrent exposes no audio
/// metadata before its files are downloaded.
pub fn choose_file(files: &[TorrentFile], title: &str) -> Option<usize> {
    let needle = normalize_title(title);
    let matches = |path: &str| !needle.is_empty() && normalize_title(path).contains(&needle);

    let mut chosen: [Option<(usize, u64)>; 4] = [None; 4];
    for (index, (path, len)) in files.iter().enumerate() {
        let Some(container) = Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .and_then(Container::from_ext)
        else {
            continue;
        };
        let group = match (container.is_lossless(), matches(path)) {
            (true, true) => 0,
            (true, false) => 1,
            (false, true) => 2,
            (false, false) => 3,
        };
        let slot = &mut chosen[group];
        if slot.is_none_or(|(_, size)| *len > size) {
            *slot = Some((index, *len));
        }
    }

    chosen.into_iter().flatten().next().map(|(index, _)| index)
}

/// The default session folder: `~/.cache/maxfetch/torrents`.
fn torrent_cache_dir() -> PathBuf {
    let base = dirs::cache_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join(".cache")))
        .unwrap_or_else(|| PathBuf::from(".cache"));
    base.join("maxfetch").join("torrents")
}

/// The real engine: a lazily opened librqbit session over the torrent cache.
pub struct RqbitEngine {
    session: OnceCell<Arc<Session>>,
    cache_dir: PathBuf,
}

impl Default for RqbitEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RqbitEngine {
    /// Creates the engine without touching the network: the session is opened
    /// on the first download, so the registry stays a pure constructor.
    pub fn new() -> RqbitEngine {
        RqbitEngine {
            session: OnceCell::new(),
            cache_dir: torrent_cache_dir(),
        }
    }

    /// The lazily created session; DHT stays on, no listener is opened.
    async fn session(&self) -> anyhow::Result<Arc<Session>> {
        self.session
            .get_or_try_init(|| async {
                tokio::fs::create_dir_all(&self.cache_dir)
                    .await
                    .with_context(|| {
                        format!("не удалось создать каталог {}", self.cache_dir.display())
                    })?;
                Session::new(self.cache_dir.clone())
                    .await
                    .context("не удалось открыть сессию BitTorrent")
            })
            .await
            .cloned()
    }

    /// Metadata phase: list the files without downloading them.
    async fn list_files(
        &self,
        session: &Arc<Session>,
        fetch: &TorrentFetch,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<librqbit::ListOnlyResponse> {
        let magnet = magnet_link(&fetch.info_hash, fetch.magnet_url.as_deref());
        let add = match &fetch.download_url {
            Some(url) => match fetch_torrent_bytes(url, &fetch.api_key, fetch.timeout_sec).await {
                Ok(bytes) => AddTorrent::from_bytes(bytes),
                Err(error) => {
                    // A private indexer refuses the proxy often enough that a
                    // magnet fallback is worth the attempt: the info hash is
                    // already known, only the metadata fetch differs.
                    tracing::warn!(
                        error = %error,
                        "torrent: .torrent download failed, falling back to the magnet"
                    );
                    AddTorrent::from_url(magnet.as_str())
                }
            },
            None => AddTorrent::from_url(magnet.as_str()),
        };
        let options = AddTorrentOptions {
            list_only: true,
            ..Default::default()
        };
        // Metadata resolution can take up to `fetch.metadata_timeout_sec` with
        // no bytes moving; one zero-progress event keeps the UI from looking
        // stalled. `on_finished` belongs to the copy phase only.
        //
        // librqbit 9.1.0 hands out a `ManagedTorrentHandle` only after
        // `add_torrent` returns, so no per-torrent peer stats exist while the
        // metadata is still being resolved. `Session::stats_snapshot()` does
        // exist, but it aggregates every torrent of the session, so it cannot
        // say anything about this one (and parallel downloads would poison the
        // signal). The engine therefore reports `seen_peers: false` here and
        // the message admits that the cause of the metadata timeout is unknown
        // instead of inventing swarm data.
        sink.on_progress(0, None);
        let listing = tokio::time::timeout(
            Duration::from_secs(fetch.metadata_timeout_sec),
            session.add_torrent(add, Some(options)),
        )
        .await
        .map_err(|_| {
            anyhow!(stalled_transfer_reason(
                TorrentPhase::Metadata,
                0,
                false,
                fetch.metadata_timeout_sec
            ))
        })?
        .context("не удалось добавить торрент в сессию")?;

        match listing {
            AddTorrentResponse::ListOnly(listing) => Ok(listing),
            AddTorrentResponse::Added(_, _) | AddTorrentResponse::AlreadyManaged(_, _) => {
                bail!("торрент: вместо списка файлов сессия начала загрузку")
            }
        }
    }

    /// Transfer phase: add the torrent with only `index` selected, poll the
    /// progress and copy the finished file into `fetch.dest`.
    ///
    /// The torrent entry is removed from the session in every outcome; the
    /// downloaded files are deleted with it except when the copy itself fails,
    /// because then the per-hash folder is the only copy of the data.
    async fn download_index(
        &self,
        session: &Arc<Session>,
        fetch: &TorrentFetch,
        listing: librqbit::ListOnlyResponse,
        index: usize,
        relative: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<u64> {
        let file_len = listing
            .info
            .iter_file_details()
            .nth(index)
            .map(|file| file.len)
            .unwrap_or(0);
        let torrent_dir = self.cache_dir.join(listing.info_hash.as_string());
        match tokio::fs::remove_dir_all(&torrent_dir).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("не удалось очистить {}", torrent_dir.display()));
            }
        }
        let output_folder = torrent_dir.to_string_lossy().into_owned();
        let options = || AddTorrentOptions {
            only_files: Some(vec![index]),
            output_folder: Some(output_folder.clone()),
            overwrite: false,
            ..Default::default()
        };

        let torrent_bytes = listing.torrent_bytes;
        let mut response = session
            .add_torrent(
                AddTorrent::from_bytes(torrent_bytes.clone()),
                Some(options()),
            )
            .await
            .context("не удалось добавить торрент в сессию")?;
        let (id, handle) = match &response {
            AddTorrentResponse::Added(id, handle) => (*id, handle.clone()),
            AddTorrentResponse::AlreadyManaged(id, _) => {
                // A previous attempt left the hash registered. Our own per-hash
                // folder was just cleared, so dropping the entry (without
                // deleting files) lets the retry start from a clean slate.
                session
                    .delete(TorrentIdOrHash::Id(*id), false)
                    .await
                    .context("не удалось снять прежнюю попытку с сессии")?;
                response = session
                    .add_torrent(AddTorrent::from_bytes(torrent_bytes), Some(options()))
                    .await
                    .context("не удалось добавить торрент в сессию")?;
                match &response {
                    AddTorrentResponse::Added(id, handle) => (*id, handle.clone()),
                    AddTorrentResponse::AlreadyManaged(..) => {
                        bail!("торрент: сессия снова считает раздачу уже добавленной")
                    }
                    AddTorrentResponse::ListOnly(_) => {
                        bail!("торрент: вместо добавления получен список файлов")
                    }
                }
            }
            AddTorrentResponse::ListOnly(_) => {
                bail!("торрент: вместо добавления получен список файлов")
            }
        };

        // The last poll decides how a timeout is explained: bytes that did
        // arrive mean a slow connection, no bytes at all mean an empty swarm.
        let mut last_progress = 0u64;
        let mut last_seen_peers = false;
        let wait = async {
            let completion = handle.wait_until_completed();
            tokio::pin!(completion);
            let poll = async {
                loop {
                    let stats = handle.stats();
                    last_progress = stats.file_progress.get(index).copied().unwrap_or(0);
                    if let Some(live) = &stats.live
                        && live.snapshot.peer_stats.seen > 0
                    {
                        last_seen_peers = true;
                    }
                    sink.on_progress(last_progress, Some(file_len));
                    if stats.finished {
                        return;
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
            };
            tokio::pin!(poll);
            tokio::select! {
                result = &mut completion => result,
                () = &mut poll => Ok(()),
            }
        };
        let completed = tokio::time::timeout(Duration::from_secs(fetch.timeout_sec), wait).await;
        let mut copy_failed = false;
        let outcome = match completed {
            Ok(Ok(())) => {
                // The completion race can beat the last poll; report the whole
                // file before handing the bytes over.
                sink.on_progress(file_len, Some(file_len));
                let copied = copy_file(&torrent_dir.join(relative), &fetch.dest).await;
                copy_failed = copied.is_err();
                copied
            }
            Ok(Err(error)) => Err(error.context("не удалось скачать торрент")),
            Err(_) => Err(anyhow!(stalled_transfer_reason(
                TorrentPhase::Transfer,
                last_progress,
                last_seen_peers,
                fetch.timeout_sec
            ))),
        };

        // The session entry always goes away with its files, except when the
        // copy itself failed: then the per-hash folder is the only copy of the
        // data and stays for inspection (the next attempt clears it anyway).
        if let Err(error) = session.delete(TorrentIdOrHash::Id(id), !copy_failed).await {
            tracing::warn!(error = %error, "torrent: session cleanup failed");
        }
        if !copy_failed && let Err(err) = tokio::fs::remove_dir_all(&torrent_dir).await {
            tracing::debug!(?err, "torrent: не удалось удалить каталог раздачи");
        }

        outcome
    }
}

/// Copies `source` into `dest` through a `.part` sibling, then renames.
///
/// `dest.with_extension("part")` replaces any extension, so when the caller
/// already passes a `.part` path the temporary equals `dest`; the rename is
/// then a no-op, which is intentional and keeps the atomic-write shape.
async fn copy_file(source: &Path, dest: &Path) -> anyhow::Result<u64> {
    let part = dest.with_extension("part");
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("не удалось создать каталог {}", parent.display()))?;
    }
    let written = match tokio::fs::copy(source, &part).await {
        Ok(written) => written,
        Err(error) => {
            if let Err(err) = tokio::fs::remove_file(&part).await {
                tracing::debug!(
                    ?err,
                    path = %part.display(),
                    "torrent: не удалось удалить частичный файл"
                );
            }
            return Err(error)
                .with_context(|| format!("не удалось скопировать {}", source.display()));
        }
    };
    tokio::fs::rename(&part, dest).await.with_context(|| {
        format!(
            "не удалось переименовать {} в {}",
            part.display(),
            dest.display()
        )
    })?;
    Ok(written)
}

#[async_trait]
impl TorrentEngine for RqbitEngine {
    async fn download_audio(
        &self,
        fetch: &TorrentFetch,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<u64> {
        let session = self.session().await?;
        let listing = self.list_files(&session, fetch, sink).await?;

        // The listing must be the torrent the candidate pointed at: a stale or
        // proxied `.torrent` can resolve to a different release, and pulling its
        // audio would silently substitute another recording.
        let actual = listing.info_hash.as_string();
        if !info_hash_matches(&fetch.info_hash, &actual) {
            return Err(anyhow!(
                "Индексер вернул другой торрент: ожидался info_hash {}, получен {}",
                fetch.info_hash.trim(),
                actual
            ));
        }

        let files: Vec<TorrentFile> = listing
            .info
            .iter_file_details()
            .map(|file| {
                (
                    file.filename.to_pathbuf().to_string_lossy().into_owned(),
                    file.len,
                )
            })
            .collect();
        let index = choose_file(&files, &fetch.title)
            .ok_or_else(|| anyhow!("в торренте нет аудиофайла"))?;
        let relative = Path::new(&files[index].0).to_path_buf();

        self.download_index(&session, fetch, listing, index, &relative, sink)
            .await
    }
}
