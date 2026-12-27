//! Qobuz: offline credential scraping and format ladder, plus the live source.
//!
//! The helpers at the top are network-free. They map Qobuz `format_id` values
//! onto the crate [`Quality`] model (spec §8.5: 5 = MP3 320, 6 = FLAC-CD,
//! 7 = FLAC 24/96, 27 = FLAC 24/192) and extract the `app_id`/`app_secret`
//! pair embedded in the minified Qobuz web bundle. [`HttpQobuzClient`] is the
//! only code in the crate that talks to the Qobuz web API; [`QobuzSource`]
//! layers the key-refresh policy, the session cache and the honest quality
//! ceiling on top of it.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use md5::{Digest, Md5};
use regex::Regex;
use serde_json::Value;

use crate::config::{Credentials, QobuzCredentials};
use crate::fetch;
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::sources::{AuthState, Capabilities, Query, QueryItem, Source, SourceStatus};

#[cfg(test)]
mod tests;

/// The rungs of the Qobuz ladder.
///
/// Rung order by [`QobuzFormat::format_id`] matches quality order:
/// 5 < 6 < 7 < 27.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QobuzFormat {
    /// MP3 320 kbps (`format_id` 5).
    Mp3_320,
    /// FLAC 16-bit / 44.1 kHz (`format_id` 6).
    FlacCd,
    /// FLAC 24-bit / 96 kHz (`format_id` 7).
    FlacHiRes96,
    /// FLAC 24-bit / 192 kHz (`format_id` 27).
    FlacHiRes192,
}

impl QobuzFormat {
    /// Maps a Qobuz `format_id` onto a ladder rung.
    pub fn from_format_id(id: u32) -> Option<QobuzFormat> {
        match id {
            5 => Some(QobuzFormat::Mp3_320),
            6 => Some(QobuzFormat::FlacCd),
            7 => Some(QobuzFormat::FlacHiRes96),
            27 => Some(QobuzFormat::FlacHiRes192),
            _ => None,
        }
    }

    /// The Qobuz `format_id` of this rung.
    pub fn format_id(&self) -> u32 {
        match self {
            QobuzFormat::Mp3_320 => 5,
            QobuzFormat::FlacCd => 6,
            QobuzFormat::FlacHiRes96 => 7,
            QobuzFormat::FlacHiRes192 => 27,
        }
    }
}

/// The [`Quality`] a track gets on this ladder rung.
///
/// The spec pins no sample rate for MP3-320 and no bitrate for the FLAC
/// rungs.
pub fn quality_of(format: QobuzFormat) -> Quality {
    match format {
        QobuzFormat::Mp3_320 => Quality {
            lossless: false,
            container: Container::Mp3,
            bit_depth: None,
            sample_rate: None,
            bitrate_kbps: Some(320),
        },
        QobuzFormat::FlacCd => lossless_flac(16, 44_100),
        QobuzFormat::FlacHiRes96 => lossless_flac(24, 96_000),
        QobuzFormat::FlacHiRes192 => lossless_flac(24, 192_000),
    }
}

/// Scrapes the embedded `appId`/`appSecret` pair out of the minified Qobuz
/// web bundle. Returns the first `(app_id, app_secret)` match, or `None`.
pub fn scrape_app_credentials(bundle_js: &str) -> Option<(String, String)> {
    static APP_CREDENTIALS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"production:\{api:\{appId:"(\d{9})",appSecret:"(\w{32})""#)
            .expect("valid Qobuz app credential pattern")
    });
    let caps = APP_CREDENTIALS.captures(bundle_js)?;
    Some((caps[1].to_string(), caps[2].to_string()))
}

/// The best [`Quality`] a rung can deliver at most.
///
/// Numerically the same as [`quality_of`]; the semantics differ: what the
/// rung can output at its best, not what a track on it promises.
pub fn format_ceiling(format: QobuzFormat) -> Quality {
    quality_of(format)
}

/// The best [`Quality`] the account tier permits: hi-res with Studio,
/// FLAC-CD without it.
pub fn account_ceiling(studio: bool) -> Quality {
    if studio {
        lossless_flac(24, 192_000)
    } else {
        lossless_flac(16, 44_100)
    }
}

/// The best quality a setup can deliver, with an optional honest reason.
#[derive(Clone, Debug, PartialEq)]
pub struct QualityCeiling {
    /// The best [`Quality`] available after combining the limits.
    pub max_lossless: Quality,
    /// Set exactly when something was capped, explaining what was lost.
    pub reason: Option<String>,
}

/// Combines the track's best rung with the account tier into an honest
/// ceiling.
///
/// `reason` is set exactly when the account ceiling ranks strictly below the
/// track ceiling, i.e. when something actually got capped.
pub fn ceiling_from_limits(track_max: QobuzFormat, studio: bool) -> QualityCeiling {
    let track_ceiling = format_ceiling(track_max);
    let account = account_ceiling(studio);
    if compare_quality(&account, &track_ceiling) == Ordering::Less {
        QualityCeiling {
            max_lossless: account,
            reason: Some("нет подписки Studio, максимум FLAC-CD 16/44.1".to_string()),
        }
    } else {
        QualityCeiling {
            max_lossless: track_ceiling,
            reason: None,
        }
    }
}

/// Picks the best rung the ceiling allows: `wanted` when its ceiling fits,
/// otherwise the greatest rung at or below the ceiling.
///
/// `Mp3_320` always fits: a lossy rung never exceeds a lossless ceiling.
pub fn best_format_within(ceiling: &QualityCeiling, wanted: QobuzFormat) -> QobuzFormat {
    let limit = &ceiling.max_lossless;
    let fits =
        |rung: QobuzFormat| compare_quality(&format_ceiling(rung), limit) != Ordering::Greater;
    if fits(wanted) {
        return wanted;
    }
    [
        QobuzFormat::FlacHiRes192,
        QobuzFormat::FlacHiRes96,
        QobuzFormat::FlacCd,
        QobuzFormat::Mp3_320,
    ]
    .into_iter()
    .find(|rung| fits(*rung))
    .unwrap_or(QobuzFormat::Mp3_320)
}

/// §7.4 ordering over [`Quality`]: lossless above lossy; within lossless,
/// bit depth descending then sample rate descending; within lossy, bitrate
/// descending then sample rate. Missing values rank below known ones.
///
/// Private because [`Quality`] carries no `Ord` (the model must stay
/// serde-facing), unlike [`crate::quality::compare_quality`], which orders
/// whole candidates.
fn compare_quality(a: &Quality, b: &Quality) -> Ordering {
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

fn lossless_flac(bit_depth: u8, sample_rate: u32) -> Quality {
    Quality {
        lossless: true,
        container: Container::Flac,
        bit_depth: Some(bit_depth),
        sample_rate: Some(sample_rate),
        bitrate_kbps: None,
    }
}

/// The request timeout used by [`QobuzSource::from_credentials`] (WD9): the
/// same 60 s that `config::default_timeout_sec` puts in a default `config.toml`.
pub const DEFAULT_HTTP_TIMEOUT_SEC: u64 = 60;

/// A logged-in Qobuz session: the credential pair that produced it plus the
/// account tier the server reported.
#[derive(Clone, Debug, PartialEq)]
pub struct QobuzSession {
    pub app_id: String,
    pub app_secret: String,
    pub user_token: String,
    /// The account may stream hi-res (Qobuz "Studio").
    pub studio: bool,
}

/// One track as the catalogue describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct QobuzTrack {
    pub id: String,
    pub title: String,
    pub performer: String,
    pub album: Option<String>,
    pub isrc: Option<String>,
    pub duration_sec: Option<f64>,
    pub year: Option<i32>,
    /// The best rung the track itself offers, before the account tier caps it.
    pub max_format: QobuzFormat,
}

impl From<QobuzTrack> for Release {
    fn from(track: QobuzTrack) -> Self {
        Release {
            title: track.title,
            artist: track.performer,
            album: track.album,
            track_no: None,
            duration_sec: track.duration_sec,
            isrc: track.isrc,
            year: track.year,
            source: SourceId::Qobuz,
            source_item_id: track.id,
        }
    }
}

/// Catalogue operations need only the configured application ID, not a login.
#[async_trait]
pub trait QobuzClient: Send + Sync {
    async fn search_tracks(&self, _app_id: &str, _text: &str) -> anyhow::Result<Vec<Release>> {
        bail!("Qobuz: клиент не поддерживает поиск по каталогу")
    }

    async fn track_metadata(&self, _app_id: &str, _track_id: &str) -> anyhow::Result<Release> {
        bail!("Qobuz: клиент не поддерживает просмотр каталога без входа")
    }

    /// Exchanges e-mail and password for a user token.
    async fn login(
        &self,
        email: &str,
        password: &str,
        app_id: &str,
        app_secret: &str,
    ) -> anyhow::Result<QobuzSession>;

    /// Fetches the web bundle `app_id`/`app_secret` are scraped out of.
    async fn fetch_bundle(&self) -> anyhow::Result<String>;

    /// Reads one track from the catalogue.
    async fn track(&self, session: &QobuzSession, track_id: &str) -> anyhow::Result<QobuzTrack>;

    /// Asks for a signed download URL at `format`.
    async fn stream_url(
        &self,
        session: &QobuzSession,
        track_id: &str,
        format: QobuzFormat,
    ) -> anyhow::Result<String>;
}

/// How long a key refresh blocks further scrapes, so a rejected pair cannot
/// turn every resolve into a bundle download.
pub const KEY_REFRESH_COOLDOWN: Duration = Duration::from_secs(60);

const SEARCH_LIMIT: usize = 50;

/// The base every endpoint hangs off. `api.qobuz.com`, the host the plan
/// named, does not resolve: the web API lives under the `www` host (WD12).
const API_BASE: &str = "https://www.qobuz.com/api.json/0.2/";

/// The production [`QobuzClient`]: the only code that talks to the Qobuz API.
///
/// `qobuz-api` was declined (GPL-3.0-or-later, blocking `&mut` login that hides
/// the raw bundle), so the requests and the MD5 request signature are spelled
/// out here. Catalogue tests use a loopback server.
pub struct HttpQobuzClient {
    http: reqwest::Client,
    api_base: String,
}

impl HttpQobuzClient {
    /// Builds a client with the crate's browser User-Agent and `timeout_sec`.
    pub fn new(timeout_sec: u64) -> HttpQobuzClient {
        let http = fetch::http_client(timeout_sec).unwrap_or_else(|_| reqwest::Client::new());
        HttpQobuzClient {
            http,
            api_base: API_BASE.into(),
        }
    }

    /// GETs `path` (a suffix of [`API_BASE`]) with `query` and parses JSON.
    async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> anyhow::Result<Value> {
        let url = format!("{}{path}", self.api_base);
        // `RequestBuilder::query` sits behind an optional reqwest feature; the
        // crate enables `json`/`stream`/`rustls`/`cookies` only, so the query
        // pairs are appended to the URL instead of widening the dependency.
        let mut parsed =
            reqwest::Url::parse(&url).with_context(|| format!("Qobuz: {url} не разобран"))?;
        parsed.query_pairs_mut().extend_pairs(query.iter().copied());
        let response = self
            .http
            .get(parsed)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Qobuz: запрос {url} не удался"))?;
        let response = response
            .error_for_status()
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Qobuz: сервер отверг запрос {url}"))?;
        response
            .json::<Value>()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Qobuz: ответ {url} не разобран"))
    }
}

#[async_trait]
impl QobuzClient for HttpQobuzClient {
    async fn search_tracks(&self, app_id: &str, text: &str) -> anyhow::Result<Vec<Release>> {
        let response = self
            .get_json(
                "track/search",
                &[
                    ("app_id", app_id),
                    ("query", text),
                    ("limit", &SEARCH_LIMIT.to_string()),
                    ("offset", "0"),
                ],
            )
            .await?;
        if response["status"] == "error" {
            bail!("Qobuz: каталог отклонил запрос");
        }
        let items = response["tracks"]["items"]
            .as_array()
            .context("Qobuz: в ответе каталога нет списка треков")?;
        let mut seen = HashSet::new();
        let tracks: Vec<_> = items
            .iter()
            .take(SEARCH_LIMIT)
            .filter_map(catalogue_release)
            .filter(|r| seen.insert(r.source_item_id.clone()))
            .collect();
        if tracks.is_empty() && !items.is_empty() {
            bail!("Qobuz: в ответе нет треков с корректным ID и названием");
        }
        Ok(tracks)
    }

    async fn track_metadata(&self, app_id: &str, track_id: &str) -> anyhow::Result<Release> {
        let value = self
            .get_json("track/get", &[("app_id", app_id), ("track_id", track_id)])
            .await?;
        catalogue_release(&value)
            .filter(|r| r.source_item_id == track_id)
            .context("Qobuz: каталог не вернул запрошенный трек")
    }

    async fn login(
        &self,
        email: &str,
        password: &str,
        app_id: &str,
        app_secret: &str,
    ) -> anyhow::Result<QobuzSession> {
        let value = self
            .get_json(
                "user/login",
                &[
                    ("email", email),
                    ("password", password),
                    ("app_id", app_id),
                    ("app_secret", app_secret),
                ],
            )
            .await?;
        let user_token = value
            .get("user_auth_token")
            .and_then(Value::as_str)
            .context("Qobuz: в ответе входа нет user_auth_token")?
            .to_string();
        // `hires` marks the Studio tier; older responses only carry `lossless`.
        let parameters = &value["user"]["credential"]["parameters"];
        let studio = parameters
            .get("hires")
            .and_then(Value::as_bool)
            .or_else(|| parameters.get("lossless").and_then(Value::as_bool))
            .unwrap_or(false);
        Ok(QobuzSession {
            app_id: app_id.to_string(),
            app_secret: app_secret.to_string(),
            user_token,
            studio,
        })
    }

    async fn fetch_bundle(&self) -> anyhow::Result<String> {
        let response = self
            .http
            .get("https://play.qobuz.com/bundle.js")
            .send()
            .await
            .context("Qobuz: запрос bundle.js не удался")?;
        response
            .error_for_status()
            .context("Qobuz: сервер отверг запрос bundle.js")?
            .text()
            .await
            .context("Qobuz: тело bundle.js не прочитано")
    }

    async fn track(&self, session: &QobuzSession, track_id: &str) -> anyhow::Result<QobuzTrack> {
        let value = self
            .get_json(
                "track/get",
                &[
                    ("app_id", &session.app_id),
                    ("user_auth_token", &session.user_token),
                    ("track_id", track_id),
                ],
            )
            .await?;
        parse_track(&value, Some(track_id)).context("Qobuz: некорректные данные трека")
    }

    async fn stream_url(
        &self,
        session: &QobuzSession,
        track_id: &str,
        format: QobuzFormat,
    ) -> anyhow::Result<String> {
        let format_id = format.format_id().to_string();
        let request_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string();
        // The signature is MD5 over bare concatenation with literal prefixes
        // and no separators (`track`+`getFileUrl`+`format_id`+…) — the shape
        // qobuz-api, streamrip and qobuz-dl all produce (WD11).
        let request_sig = md5_hex(&format!(
            "trackgetFileUrlformat_id{format_id}intentstreamtrack_id{track_id}{request_ts}{}",
            session.app_secret
        ));
        let value = self
            .get_json(
                "track/getFileUrl",
                &[
                    ("app_id", &session.app_id),
                    ("user_auth_token", &session.user_token),
                    ("track_id", track_id),
                    ("format_id", &format_id),
                    ("intent", "stream"),
                    ("request_ts", &request_ts),
                    ("request_sig", &request_sig),
                ],
            )
            .await?;
        value
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_string)
            .context("Qobuz: в ответе нет ссылки на поток")
    }
}

fn catalogue_release(value: &Value) -> Option<Release> {
    let mut release = Release::from(parse_track(value, None)?);
    release.track_no = value["track_number"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0);
    Some(release)
}

fn parse_track(value: &Value, requested_id: Option<&str>) -> Option<QobuzTrack> {
    let id = match &value["id"] {
        Value::Number(n) => n.as_u64()?,
        Value::String(s) => s.trim().parse().ok()?,
        Value::Null => requested_id?.parse().ok()?,
        _ => return None,
    };
    let mut title = value["title"].as_str()?.trim().to_owned();
    if id == 0 || title.is_empty() {
        return None;
    }
    if let Some(version) = value["version"].as_str().map(str::trim)
        && !version.is_empty()
        && !title.ends_with(&format!("({version})"))
        && !title.ends_with(&format!("[{version}]"))
        && !title.ends_with(&format!(" - {version}"))
    {
        title.push_str(&format!(" ({version})"));
    }
    let album = &value["album"];
    let performer = [&value["performer"], &value["artist"], &album["artist"]]
        .into_iter()
        .filter_map(|artist| artist["name"].as_str())
        .map(str::trim)
        .find(|name| !name.is_empty())
        .unwrap_or_default();
    let year = [value, album].into_iter().find_map(|item| {
        item["release_date_original"]
            .as_str()?
            .get(..4)?
            .parse()
            .ok()
    });
    Some(QobuzTrack {
        id: id.to_string(),
        title,
        performer: performer.into(),
        album: opt_str(album.get("title")),
        isrc: opt_str(value.get("isrc")),
        duration_sec: value["duration"].as_f64().filter(|t| *t > 0.0),
        year,
        max_format: album_max_format(album),
    })
}

fn opt_str(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_string)
}

fn md5_hex(payload: &str) -> String {
    use std::fmt::Write as _;

    let digest = Md5::digest(payload.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Maps an album's catalogue limits onto the best [`QobuzFormat`] rung.
///
/// The API carries no `max_format_id`; it reports `maximum_bit_depth`,
/// `maximum_sampling_rate` and a `hires` flag instead (WD13). Anything above
/// CD resolution counts as hi-res (`Studio`, 27); the rest is `FlacCd` (6).
/// The rate arrives in kHz on the live API and in Hz in some fixtures, so
/// anything at or below 1000 is treated as kHz.
fn album_max_format(album: &Value) -> QobuzFormat {
    let bit_depth = album.get("maximum_bit_depth").and_then(Value::as_u64);
    let sample_rate_hz = album
        .get("maximum_sampling_rate")
        .and_then(Value::as_f64)
        .map(|rate| {
            if rate <= 1_000.0 {
                rate * 1_000.0
            } else {
                rate
            }
        });
    let hires = album.get("hires").and_then(Value::as_bool).unwrap_or(false);
    let above_cd = hires
        || bit_depth.is_some_and(|depth| depth > 16)
        || sample_rate_hz.is_some_and(|rate| rate > 44_100.0);
    if above_cd {
        QobuzFormat::FlacHiRes192
    } else {
        QobuzFormat::FlacCd
    }
}

/// The live Qobuz source: session cache, key refresh and an honest ceiling.
pub struct QobuzSource {
    client: Box<dyn QobuzClient>,
    catalogue_app_id: Option<String>,
    has_account: bool,
    /// The credential pair, updated in memory by every scrape. A plain
    /// `std::sync::Mutex` because `auth_state`/`status` read it without I/O.
    creds: Mutex<Option<QobuzCredentials>>,
    /// Where `credentials.toml` lives; `None` for a source that never persists.
    dir: Option<PathBuf>,
    session: tokio::sync::Mutex<Option<QobuzSession>>,
    last_key_refresh: tokio::sync::Mutex<Option<Instant>>,
    last_error: tokio::sync::Mutex<Option<String>>,
    refreshed: AtomicBool,
    /// Used by [`Source::download`] for file transfers.
    http: reqwest::Client,
    /// The last resolved track's own ceiling, for the status detail (WD3).
    last_max_format: tokio::sync::Mutex<Option<QobuzFormat>>,
}

impl QobuzSource {
    /// Builds a source that never persists: the stored pair is dropped while
    /// the source is constructed, so the first login always starts with a
    /// scrape and the scraped pair stays in memory only (WD4).
    pub fn new(client: Box<dyn QobuzClient>, creds: Option<QobuzCredentials>) -> QobuzSource {
        QobuzSource::build(client, creds, None, true)
    }

    /// Builds a source that persists a scraped pair into `dir` and reuses a
    /// stored one when both fields are non-empty.
    pub fn with_dir(
        client: Box<dyn QobuzClient>,
        creds: Option<QobuzCredentials>,
        dir: &Path,
    ) -> QobuzSource {
        QobuzSource::build(client, creds, Some(dir), false)
    }

    /// The production constructor: [`QobuzSource::with_dir`] over
    /// [`HttpQobuzClient`] with the default timeout.
    pub fn from_credentials(creds: &QobuzCredentials, dir: &Path) -> QobuzSource {
        QobuzSource::with_dir(
            Box::new(HttpQobuzClient::new(DEFAULT_HTTP_TIMEOUT_SEC)),
            Some(creds.clone()),
            dir,
        )
    }

    fn build(
        client: Box<dyn QobuzClient>,
        creds: Option<QobuzCredentials>,
        dir: Option<&Path>,
        drop_pair: bool,
    ) -> QobuzSource {
        let catalogue_app_id = creds
            .as_ref()
            .map(|c| c.app_id.trim())
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let has_account = creds
            .as_ref()
            .is_some_and(|c| !c.email.trim().is_empty() && !c.password.is_empty());
        let mut creds = creds;
        if drop_pair && let Some(creds) = creds.as_mut() {
            creds.app_id.clear();
            creds.app_secret.clear();
        }
        let http =
            fetch::http_client(DEFAULT_HTTP_TIMEOUT_SEC).unwrap_or_else(|_| reqwest::Client::new());
        QobuzSource {
            client,
            catalogue_app_id,
            has_account,
            creds: Mutex::new(creds),
            dir: dir.map(Path::to_path_buf),
            session: tokio::sync::Mutex::new(None),
            last_key_refresh: tokio::sync::Mutex::new(None),
            last_error: tokio::sync::Mutex::new(None),
            refreshed: AtomicBool::new(false),
            http,
            last_max_format: tokio::sync::Mutex::new(None),
        }
    }

    /// Logs in, scraping the bundle first when the pair is missing and once
    /// more when the server answers 401.
    ///
    /// The scrape is the only source of a fresh pair; the cooldown in
    /// [`KEY_REFRESH_COOLDOWN`] keeps a rejected pair from re-scraping on every
    /// call, and the marker is set before the second login so a double failure
    /// still arms it (WD5).
    pub async fn login_with_key_refresh(
        &self,
        email: &str,
        password: &str,
    ) -> anyhow::Result<QobuzSession> {
        let mut pair = match self.creds.lock() {
            Ok(creds) => match creds.as_ref() {
                Some(creds) => (creds.app_id.clone(), creds.app_secret.clone()),
                None => bail!("Qobuz: нет учётных данных"),
            },
            Err(poisoned) => match poisoned.into_inner().as_ref() {
                Some(creds) => (creds.app_id.clone(), creds.app_secret.clone()),
                None => bail!("Qobuz: нет учётных данных"),
            },
        };

        if pair.0.is_empty() || pair.1.is_empty() {
            pair = self.scrape_pair().await?;
            self.remember_pair(&pair).await?;
        }

        let first = self.client.login(email, password, &pair.0, &pair.1).await;
        let first = match first {
            Ok(session) => return Ok(session),
            Err(error) => error,
        };
        if !first.to_string().contains("401") {
            return Err(first);
        }
        if self.key_refresh_is_cooling().await {
            return Err(first);
        }

        let fresh = match self.scrape_pair().await {
            Ok(pair) => pair,
            Err(_) => bail!("Qobuz: ключи протухли, обновить не удалось: {first}"),
        };
        self.remember_pair(&fresh).await?;
        *self.last_key_refresh.lock().await = Some(Instant::now());

        match self.client.login(email, password, &fresh.0, &fresh.1).await {
            Ok(session) => {
                self.refreshed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(session)
            }
            Err(second) => bail!("Qobuz: ключи протухли, повторный вход не удался: {second}"),
        }
    }

    /// Logs in through [`QobuzSource::login_with_key_refresh`] and keeps the
    /// session, so a source built for an interactive login is authorised right
    /// away. `remember_pair` already wrote a freshly scraped pair into
    /// `self.dir`; the caller still writes the e-mail and password.
    pub async fn login_and_persist(
        &self,
        email: &str,
        password: &str,
    ) -> anyhow::Result<QobuzSession> {
        let session = self.login_with_key_refresh(email, password).await?;
        *self.session.lock().await = Some(session.clone());
        Ok(session)
    }

    async fn scrape_pair(&self) -> anyhow::Result<(String, String)> {
        let bundle = self
            .client
            .fetch_bundle()
            .await
            .context("Qobuz: не удалось получить app_id из bundle.js")?;
        scrape_app_credentials(&bundle)
            .ok_or_else(|| anyhow!("Qobuz: не удалось получить app_id из bundle.js"))
    }

    /// Stores `pair` in the in-memory credentials and, when a directory is
    /// known, in the `[qobuz]` section of `credentials.toml`.
    async fn remember_pair(&self, pair: &(String, String)) -> anyhow::Result<()> {
        let snapshot = {
            let mut guard = self
                .creds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(creds) = guard.as_mut() else {
                bail!("Qobuz: нет учётных данных");
            };
            creds.app_id = pair.0.clone();
            creds.app_secret = pair.1.clone();
            creds.clone()
        };
        if let Some(dir) = &self.dir {
            // Reload first so a section this source does not own survives.
            let mut all = Credentials::load_from(dir).unwrap_or_default();
            all.qobuz = Some(snapshot);
            all.save_to(dir)
                .with_context(|| format!("Qobuz: не удалось сохранить {}", dir.display()))?;
        }
        Ok(())
    }

    async fn key_refresh_is_cooling(&self) -> bool {
        match *self.last_key_refresh.lock().await {
            Some(refreshed_at) => refreshed_at.elapsed() < KEY_REFRESH_COOLDOWN,
            None => false,
        }
    }

    /// Returns the cached session, logging in on a miss and recording failures.
    async fn session(&self) -> anyhow::Result<QobuzSession> {
        let cached = self.session.lock().await.clone();
        if let Some(session) = cached {
            return Ok(session);
        }
        let credentials = {
            let guard = self
                .creds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .as_ref()
                .map(|creds| (creds.email.clone(), creds.password.clone()))
        };
        let Some(credentials) = credentials else {
            let message = "Qobuz: нет учётных данных".to_string();
            *self.last_error.lock().await = Some(message.clone());
            bail!(message)
        };
        match self
            .login_with_key_refresh(&credentials.0, &credentials.1)
            .await
        {
            Ok(session) => {
                *self.session.lock().await = Some(session.clone());
                *self.last_error.lock().await = None;
                Ok(session)
            }
            Err(error) => {
                *self.last_error.lock().await = Some(error.to_string());
                Err(error)
            }
        }
    }

    fn catalogue_only(&self) -> bool {
        !self.has_account && self.catalogue_app_id.is_some()
    }

    fn catalogue_id(&self) -> anyhow::Result<&str> {
        self.catalogue_app_id
            .as_deref()
            .context("Qobuz: для поиска укажите app_id в секции [qobuz]")
    }

    fn status_detail(&self) -> Option<String> {
        if self.catalogue_only() {
            return Some("только метаданные: поиск и ссылки на треки".into());
        }
        if !self.has_account {
            return Some("нет учётных данных; для каталога укажите app_id в [qobuz]".into());
        }
        if let Ok(last_error) = self.last_error.try_lock()
            && let Some(error) = last_error.as_ref()
        {
            return Some(error.clone());
        }
        if self.refreshed.load(std::sync::atomic::Ordering::SeqCst) {
            return Some("ключи протухли, обновлены".to_string());
        }
        if self.catalogue_app_id.is_none() {
            return Some("для поиска укажите app_id в [qobuz]".into());
        }
        let max_format = self
            .last_max_format
            .try_lock()
            .ok()
            .and_then(|format| *format);
        if let (Some(max_format), Ok(session)) = (max_format, self.session.try_lock())
            && let Some(session) = session.as_ref()
        {
            return ceiling_from_limits(max_format, session.studio).reason;
        }
        None
    }
}

#[async_trait]
impl Source for QobuzSource {
    fn id(&self) -> SourceId {
        SourceId::Qobuz
    }

    fn capabilities(&self) -> Capabilities {
        let metadata_only = self.catalogue_only();
        Capabilities {
            audio: !metadata_only,
            metadata_only,
            lossless: !metadata_only,
            needs_auth: !metadata_only,
        }
    }

    fn auth_state(&self) -> AuthState {
        if self.catalogue_only() {
            return AuthState::NotNeeded;
        }
        if !self.has_account {
            return AuthState::Missing;
        }
        if matches!(self.session.try_lock().as_deref(), Ok(Some(_))) {
            return AuthState::Ok;
        }
        let failed = self
            .last_error
            .try_lock()
            .ok()
            .is_some_and(|error| error.is_some());
        if failed {
            AuthState::Expired
        } else {
            AuthState::Ok
        }
    }

    fn status(&self) -> SourceStatus {
        SourceStatus {
            id: SourceId::Qobuz,
            capabilities: self.capabilities(),
            auth: self.auth_state(),
            detail: self.status_detail(),
        }
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let text = q.text.as_deref().unwrap_or_default().trim();
        if text.is_empty() {
            return Ok(Vec::new());
        }
        self.client.search_tracks(self.catalogue_id()?, text).await
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let mut releases = Vec::new();
        for item in &q.items {
            let QueryItem::Track {
                source: SourceId::Qobuz,
                id,
            } = item
            else {
                continue;
            };
            if !self.has_account {
                let track = self.client.track_metadata(self.catalogue_id()?, id).await?;
                releases.push(track);
                continue;
            }
            let session = self.session().await?;
            let track = self.client.track(&session, id).await?;
            *self.last_max_format.lock().await = Some(track.max_format);
            releases.push(track.into());
        }
        Ok(releases)
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        if !self.has_account {
            return Ok(Vec::new());
        }
        let session = self.session().await?;
        let track = self.client.track(&session, &release.source_item_id).await?;
        let ceiling = ceiling_from_limits(track.max_format, session.studio);
        let chosen = best_format_within(&ceiling, track.max_format);
        *self.last_max_format.lock().await = Some(track.max_format);
        Ok(vec![Candidate {
            source: SourceId::Qobuz,
            release: release.clone(),
            quality: quality_of(chosen),
            // Qobuz advertises no size before the transfer.
            size_bytes: None,
            locator: Locator::Qobuz {
                track_id: track.id,
                format_id: chosen.format_id(),
            },
        }])
    }

    async fn http_request(
        &self,
        candidate: &Candidate,
    ) -> anyhow::Result<Option<reqwest::RequestBuilder>> {
        let Locator::Qobuz {
            track_id,
            format_id,
        } = &candidate.locator
        else {
            bail!("qobuz: локатор не принадлежит этому источнику");
        };
        let format = QobuzFormat::from_format_id(*format_id)
            .ok_or_else(|| anyhow!("qobuz: неизвестный format_id {format_id}"))?;
        let session = self.session().await?;
        let url = self.client.stream_url(&session, track_id, format).await?;
        Ok(Some(self.http.get(url)))
    }
}
