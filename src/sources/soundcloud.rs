//! SoundCloud scraping and parsing: the pure seam between Task 6 and the
//! later `SoundCloudSource`.
//!
//! Everything here is stateless: a scraper that extracts the public
//! `client_id` from the web page bundles the way `yt-dlp` does (§8.9), a
//! credentials-file cache around it, and a thin typed layer over the
//! `GET /users/{id}` profile endpoint. No retry logic lives here either: the
//! `SoundCloudSource` at the bottom of this module wraps these helpers with
//! `http_client` and its own 401/403 re-scrape retry policy.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::{Config, Credentials, SoundCloudCredentials};
use crate::fetch::{ProgressSink, http_client};
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::sources::{AuthState, Capabilities, Query, QueryItem, Source, SourceStatus};
use crate::youtube::run_json;

/// The one `client_id` pattern shared by the scraper and its documentation.
pub const CLIENT_ID_REGEX: &str = r#"client_id\s*:\s*"([0-9a-zA-Z]{32})""#;

fn client_id_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX
        .get_or_init(|| Regex::new(CLIENT_ID_REGEX).expect("CLIENT_ID_REGEX must be a valid regex"))
}

/// The first 32-character `client_id` literal in `js`, if any.
pub fn find_client_id(js: &str) -> Option<String> {
    client_id_regex()
        .captures(js)
        .and_then(|captures| captures.get(1))
        .map(|hit| hit.as_str().to_string())
}

/// Every `<script src=...>` target, in document order.
pub fn script_urls(html: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut rest = html;
    while let Some((_, tail)) = rest.split_once("<script") {
        let tag = tag_end(tail);
        if let Some(url) = script_src(tag) {
            urls.push(url);
        }
        rest = tail;
    }
    urls
}

/// The text of the `<script ...>` tag: from the match to its closing `>`.
fn tag_end(tail_after_open: &str) -> &str {
    match tail_after_open.find('>') {
        Some(end) => &tail_after_open[..end],
        None => tail_after_open,
    }
}

/// The value of the first `src="..."` attribute inside one tag, if any.
fn script_src(tag: &str) -> Option<String> {
    let mut rest = tag;
    while let Some((_, tail)) = rest.split_once("src=") {
        if let Some(value) = quoted(tail) {
            return Some(value);
        }
        rest = tail;
    }
    None
}

/// A `"..."` value at the start of `tail`, if the quote is there and closed.
fn quoted(tail: &str) -> Option<String> {
    let tail = tail.strip_prefix('"')?;
    tail.find('"').map(|end| tail[..end].to_string())
}

/// Web, API and script-CDN roots of SoundCloud.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundCloudEndpoints {
    pub web_base: String,
    pub api_base: String,
    pub script_base: String,
}

impl SoundCloudEndpoints {
    pub fn production() -> SoundCloudEndpoints {
        SoundCloudEndpoints {
            web_base: "https://soundcloud.com".to_string(),
            api_base: "https://api-v2.soundcloud.com".to_string(),
            script_base: "https://a-v2.sndcdn.com".to_string(),
        }
    }
}

/// Fetches the web page and pulls the `client_id` out of its bundles.
///
/// Bundles are walked in reverse order of appearance, matching the way
/// `yt-dlp` looks for the id in the newest chunk first. A transport failure on
/// one bundle only logs and the walk continues; only the home page failing is
/// a hard error, because there is no way forward without it.
pub async fn scrape_client_id(
    client: &reqwest::Client,
    endpoints: &SoundCloudEndpoints,
) -> anyhow::Result<String> {
    let home_url = format!("{}/", endpoints.web_base);
    let home = client
        .get(&home_url)
        .send()
        .await
        .with_context(|| format!("не удалось скачать страницу {home_url}"))?
        .error_for_status()
        .with_context(|| format!("страница {home_url} ответила ошибкой"))?
        .text()
        .await
        .with_context(|| format!("не удалось прочитать тело страницы {home_url}"))?;

    for url in script_urls(&home).into_iter().rev() {
        let path = bundle_path(&url);
        let bundle_url = format!("{}{}", endpoints.script_base, path);
        let body = match client.get(&bundle_url).send().await {
            Ok(response) => match response.text().await {
                Ok(text) => text,
                Err(err) => {
                    tracing::debug!("soundcloud: скрипт {bundle_url} недоступен: {err}");
                    continue;
                }
            },
            Err(err) => {
                tracing::debug!("soundcloud: скрипт {bundle_url} недоступен: {err}");
                continue;
            }
        };
        if let Some(client_id) = find_client_id(&body) {
            return Ok(client_id);
        }
    }

    anyhow::bail!("soundcloud: client_id not found in the page bundles")
}

/// Everything from the first `/` after scheme and host: the path of a URL.
fn bundle_path(url: &str) -> &str {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    match after_scheme.find('/') {
        Some(start) => &after_scheme[start..],
        None => "/",
    }
}

/// The `client_id` cached in `credentials.toml`, if a non-empty one is there.
///
/// A missing, unreadable or unparsable file simply means "no cache".
pub fn cached_client_id(dir: &Path) -> Option<String> {
    let client_id = Credentials::load_from(dir).ok()?.soundcloud?.client_id;
    if client_id.is_empty() {
        None
    } else {
        Some(client_id)
    }
}

/// Writes `client_id` into the `[soundcloud]` section of `credentials.toml`,
/// leaving every other credential, including `oauth_token`, untouched.
pub fn store_client_id(dir: &Path, client_id: &str) -> anyhow::Result<()> {
    let mut creds = Credentials::load_from(dir)?;
    let section = creds
        .soundcloud
        .get_or_insert_with(SoundCloudCredentials::default);
    section.client_id = client_id.to_string();
    creds.save_to(dir)
}

/// The cached id when there is one, a fresh scrape otherwise (then cached).
pub async fn ensure_client_id(
    dir: &Path,
    client: &reqwest::Client,
    endpoints: &SoundCloudEndpoints,
) -> anyhow::Result<String> {
    if let Some(client_id) = cached_client_id(dir) {
        return Ok(client_id);
    }
    let client_id = scrape_client_id(client, endpoints).await?;
    store_client_id(dir, &client_id)?;
    Ok(client_id)
}

/// The §8.9 `GET /users/{id}` profile that `yt-dlp` cannot give us.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundCloudUser {
    pub id: u64,
    pub username: String,
    pub permalink: String,
    pub followers_count: u64,
    pub city: Option<String>,
    pub country: Option<String>,
}

/// Parses one SoundCloud user profile JSON body.
///
/// Extra fields are ignored on purpose: the real API returns far more than
/// the five fields this build reads.
pub fn parse_user(json: &str) -> anyhow::Result<SoundCloudUser> {
    let value: Value = serde_json::from_str(json)?;

    let id = value
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("у профиля SoundCloud нет поля id"))?;
    let username = value
        .get("username")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("у профиля SoundCloud нет поля username"))?
        .to_string();
    let permalink = value
        .get("permalink")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("у профиля SoundCloud нет поля permalink"))?
        .to_string();

    Ok(SoundCloudUser {
        id,
        username,
        permalink,
        followers_count: value
            .get("followers_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        city: value
            .get("city")
            .and_then(Value::as_str)
            .map(str::to_string),
        country: value
            .get("country")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// One `GET /users/{id}?client_id=...` call, parsed into a [`SoundCloudUser`].
pub async fn get_user(
    client: &reqwest::Client,
    endpoints: &SoundCloudEndpoints,
    client_id: &str,
    user_id: u64,
) -> anyhow::Result<SoundCloudUser> {
    let url = format!(
        "{}/users/{}?client_id={}",
        endpoints.api_base, user_id, client_id
    );
    let body = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("не удалось скачать профиль {url}"))?
        .error_for_status()
        .with_context(|| format!("профиль {url} ответил ошибкой"))?
        .text()
        .await
        .with_context(|| format!("не удалось прочитать тело профиля {url}"))?;
    parse_user(&body)
}

// ─── Track catalog (§8.9, `GET /tracks/{id}`) ────────────────────────────────
//
// Pure parsing and classification only: fetching the body is Task 8. Extra
// body fields are ignored on purpose, mirroring `parse_user`.

/// One `media.transcodings[]` entry: a stream variant the API offers.
#[derive(Clone, Debug, PartialEq)]
pub struct Transcoding {
    pub preset: String,
    pub protocol: String,
    pub mime_type: String,
}

/// The `GET /tracks/{id}` body reduced to the fields this build reads.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundCloudTrack {
    pub id: u64,
    pub title: String,
    pub duration_ms: u64,
    pub created_at: String,
    pub genre: Option<String>,
    pub license: Option<String>,
    pub permalink_url: String,
    pub isrc: Option<String>,
    pub publisher_artist: Option<String>,
    pub album: Option<String>,
    pub track_no: Option<u32>,
    pub label_name: Option<String>,
    pub user_id: u64,
    pub username: String,
    pub user_permalink: String,
    pub downloadable: bool,
    pub has_downloads_left: bool,
    pub transcodings: Vec<Transcoding>,
}

impl SoundCloudTrack {
    /// The canonical `Release` converter for SoundCloud tracks: stage 2
    /// reuses exactly this method and defines no second converter.
    pub fn release_from_track(&self) -> Release {
        let artist = match self.publisher_artist.as_deref() {
            Some(artist) if !artist.is_empty() => artist.to_string(),
            _ => self.username.clone(),
        };
        Release {
            title: self.title.clone(),
            artist,
            album: self.album.clone(),
            track_no: self.track_no,
            duration_sec: Some(self.duration_ms as f64 / 1000.0),
            isrc: self.isrc.clone(),
            year: self.created_at.get(..4).and_then(|s| s.parse::<i32>().ok()),
            source: SourceId::SoundCloud,
            source_item_id: self.id.to_string(),
        }
    }
}

fn fill_album(release: &mut Release, album: Option<&str>, number: Option<u32>) {
    if let Some(album) = album.map(str::trim).filter(|name| !name.is_empty()) {
        if release.album.as_deref().is_some_and(|name| name != album) {
            return;
        }
        release.album.get_or_insert_with(|| album.to_owned());
    }
    if release.track_no.is_none() {
        release.track_no = number.filter(|n| *n > 0);
    }
}

pub(crate) fn fill_embedded_album(release: &mut Release, path: &Path) {
    if (release.album.is_none() || release.track_no.is_none())
        && let Some((album, number)) = crate::tags::embedded_album(path)
    {
        fill_album(release, album.as_deref(), number);
    }
}

/// A required track field by dot path (`user.id`), missing as in `parse_user`.
fn track_field<'a>(value: &'a Value, path: &str) -> anyhow::Result<&'a Value> {
    let mut current = value;
    for segment in path.split('.') {
        current = current
            .get(segment)
            .ok_or_else(|| anyhow::anyhow!("у трека SoundCloud нет поля {path}"))?;
    }
    Ok(current)
}

/// A required `u64` track field by dot path.
fn track_u64(value: &Value, path: &str) -> anyhow::Result<u64> {
    track_field(value, path)?
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("у трека SoundCloud нет поля {path}"))
}

/// A required string track field by dot path.
fn track_str(value: &Value, path: &str) -> anyhow::Result<String> {
    track_field(value, path)?
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("у трека SoundCloud нет поля {path}"))
}

/// `media.transcodings[]` as typed entries: a missing array degrades to an
/// empty `Vec`, a broken entry to an unknown transcoding (never an error).
fn track_transcodings(value: &Value) -> Vec<Transcoding> {
    value
        .get("media")
        .and_then(|media| media.get("transcodings"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| Transcoding {
                    preset: item
                        .get("preset")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    protocol: item
                        .get("format")
                        .and_then(|format| format.get("protocol"))
                        .and_then(Value::as_str)
                        .or_else(|| item.get("protocol").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_string(),
                    mime_type: item
                        .get("format")
                        .and_then(|format| format.get("mime_type"))
                        .and_then(Value::as_str)
                        .or_else(|| item.get("mime_type").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Parses one SoundCloud track JSON body (`GET /tracks/{id}`).
pub fn parse_track(json: &str) -> anyhow::Result<SoundCloudTrack> {
    let value: Value = serde_json::from_str(json)?;

    let id = track_u64(&value, "id")?;
    let title = track_str(&value, "title")?;
    let duration_ms = track_u64(&value, "duration")?;
    let created_at = track_str(&value, "created_at")?;
    let permalink_url = track_str(&value, "permalink_url")?;

    let publisher_metadata = value.get("publisher_metadata");
    let isrc = publisher_metadata
        .and_then(|metadata| metadata.get("isrc"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let publisher_artist = publisher_metadata
        .and_then(|metadata| metadata.get("artist"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let album = publisher_metadata
        .and_then(|metadata| metadata.get("album_title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let track_no = publisher_metadata
        .and_then(|metadata| metadata.get("track_number"))
        .and_then(|value| match value {
            Value::String(text) => text.trim().parse::<u32>().ok(),
            _ => u32::try_from(value.as_u64()?).ok(),
        })
        .filter(|number| *number > 0);

    Ok(SoundCloudTrack {
        id,
        title,
        duration_ms,
        created_at,
        genre: value
            .get("genre")
            .and_then(Value::as_str)
            .map(str::to_string),
        license: value
            .get("license")
            .and_then(Value::as_str)
            .map(str::to_string),
        permalink_url,
        isrc,
        publisher_artist,
        album,
        track_no,
        label_name: value
            .get("label_name")
            .and_then(Value::as_str)
            .map(str::to_string),
        user_id: track_u64(&value, "user.id")?,
        username: track_str(&value, "user.username")?,
        user_permalink: track_str(&value, "user.permalink")?,
        downloadable: value
            .get("downloadable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        has_downloads_left: value
            .get("has_downloads_left")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        transcodings: track_transcodings(&value),
    })
}

/// The locator field that distinguishes the lossless original from the
/// lossy AAC transcodes sharing one `track_id`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SoundCloudFormat {
    Original,
    Aac160,
    Aac96,
    M3u8,
}

/// One downloadable audio stream of a track, classified.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioFormat {
    LossyAac { bitrate_kbps: u32 },
    ProgressiveOriginal { protocol: String },
}

impl AudioFormat {
    /// Classifies one transcoding entry; `None` for unknown presets or
    /// protocols.
    pub fn from_transcoding(t: &Transcoding) -> Option<AudioFormat> {
        match (t.preset.as_str(), t.protocol.as_str()) {
            ("aac_160k", "hls") => Some(AudioFormat::LossyAac { bitrate_kbps: 160 }),
            ("aac_96k", "hls") => Some(AudioFormat::LossyAac { bitrate_kbps: 96 }),
            (_, "http_mp3" | "http_opus" | "http_aac" | "progressive") => {
                Some(AudioFormat::ProgressiveOriginal {
                    protocol: t.protocol.clone(),
                })
            }
            _ => None,
        }
    }

    /// Picks the best stream: the first progressive original, if any,
    /// otherwise the highest-bitrate lossy AAC. Empty input yields `None`.
    pub fn pick(transcodings: &[Transcoding]) -> Option<AudioFormat> {
        let classified: Vec<AudioFormat> = transcodings
            .iter()
            .filter_map(AudioFormat::from_transcoding)
            .collect();
        if let Some(original) = classified
            .iter()
            .find(|format| matches!(format, AudioFormat::ProgressiveOriginal { .. }))
        {
            return Some(original.clone());
        }
        classified
            .into_iter()
            .filter_map(|format| match format {
                AudioFormat::LossyAac { bitrate_kbps } => Some((bitrate_kbps, format)),
                AudioFormat::ProgressiveOriginal { .. } => None,
            })
            .max_by_key(|(bitrate_kbps, _)| *bitrate_kbps)
            .map(|(_, format)| format)
    }

    /// The `Quality` this stream offers.
    ///
    /// For a progressive original the container is preliminary: the pipeline
    /// replaces it with the probed quality before anything is written, and
    /// Task 9 asserts the scanned (not this preliminary) container in the DB.
    pub fn quality(&self) -> Quality {
        match self {
            AudioFormat::LossyAac { bitrate_kbps } => Quality {
                lossless: false,
                container: Container::M4aAac,
                bit_depth: None,
                sample_rate: None,
                bitrate_kbps: Some(*bitrate_kbps),
            },
            AudioFormat::ProgressiveOriginal { protocol } => match protocol.as_str() {
                "http_mp3" => original_quality(Container::Mp3),
                "http_opus" => original_quality(Container::Opus),
                "http_aac" => original_quality(Container::M4aAac),
                "progressive" => original_quality(Container::Flac),
                // Unreachable from `from_transcoding`; kept total because the
                // protocol is an open `String`. A neutral fallback, not a panic.
                _ => Quality::default(),
            },
        }
    }
}

/// A lossless-original `Quality` with everything unprobed left empty.
fn original_quality(container: Container) -> Quality {
    Quality {
        lossless: true,
        container,
        bit_depth: None,
        sample_rate: None,
        bitrate_kbps: None,
    }
}

/// The `yt-dlp -f` format name for a classified stream (consumed by Task 8).
pub fn ytdlp_format(format: &AudioFormat) -> &'static str {
    match format {
        AudioFormat::LossyAac { bitrate_kbps: 160 } => "hls_aac_160k",
        AudioFormat::LossyAac { bitrate_kbps: 96 } => "hls_aac_96k",
        // Only 160/96 arise from `from_transcoding`; kept total because the
        // bitrate is an open `u32`.
        AudioFormat::LossyAac { .. } => "hls_aac_96k",
        AudioFormat::ProgressiveOriginal { .. } => "bestaudio",
    }
}

/// The locator `format` field naming the picked stream. `M3u8` is not
/// produced here: it is the stage 2 slot for an HLS playlist that is neither
/// 160k nor 96k.
pub fn format_of(audio_format: &AudioFormat) -> SoundCloudFormat {
    match audio_format {
        AudioFormat::LossyAac { bitrate_kbps: 160 } => SoundCloudFormat::Aac160,
        AudioFormat::LossyAac { bitrate_kbps: 96 } => SoundCloudFormat::Aac96,
        // Only 160/96 arise from `from_transcoding`; kept total because the
        // bitrate is an open `u32`.
        AudioFormat::LossyAac { .. } => SoundCloudFormat::Aac96,
        AudioFormat::ProgressiveOriginal { .. } => SoundCloudFormat::Original,
    }
}

// ─── The source (Task 8) ─────────────────────────────────────────────────────

/// What a user typed for SoundCloud: a bare track id, a permalink-style URL
/// or free-form search text.
#[derive(Clone, Debug, PartialEq)]
pub enum SoundCloudInput {
    Id(u64),
    Url(String),
    Text(String),
}

/// Classifies `s`: an all-digit string is a bare [`SoundCloudInput::Id`],
/// something starting with `http` or mentioning `soundcloud.com` is a
/// [`SoundCloudInput::Url`], everything else is free-form
/// [`SoundCloudInput::Text`].
pub fn classify_input(s: &str) -> SoundCloudInput {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        return SoundCloudInput::Id(s.parse().unwrap());
    }
    if s.starts_with("http") || s.contains("soundcloud.com") {
        return SoundCloudInput::Url(s.to_string());
    }
    SoundCloudInput::Text(s.to_string())
}

/// The `yt-dlp` search argument for `query`: the `scsearch` prefix with the
/// result limit, as `yt-dlp` expects it.
pub fn search_arg(query: &str, limit: u32) -> String {
    format!("scsearch{limit}:{query}")
}

fn ytdlp_tracks(value: &Value) -> impl Iterator<Item = (usize, u64)> + '_ {
    let entries: &[Value] = match value.get("entries") {
        Some(Value::Array(entries)) => entries,
        Some(_) => &[],
        None => std::slice::from_ref(value),
    };
    entries.iter().enumerate().filter_map(|(index, entry)| {
        let id = match entry.get("id")? {
            Value::String(text) => text.parse().ok()?,
            number => number.as_u64()?,
        };
        Some((index + 1, id))
    })
}

/// A set's own numeric id belongs to the set, not to a track.
pub fn parse_ytdlp_ids(json: &str) -> Vec<u64> {
    let Ok(value) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    ytdlp_tracks(&value).map(|(_, id)| id).collect()
}

/// The original file `yt-dlp -J` reported for a track.
///
/// Only OAuth-authorized `yt-dlp` runs report `original`; an anonymous run
/// sees the lossy AAC transcodes only (§8.9).
#[derive(Clone, Debug, PartialEq)]
pub struct OriginalDownload {
    pub url: String,
    pub ext: String,
    pub format_id: String,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub lossless: bool,
}

/// The lossless containers `yt-dlp` can report for an original; `m4a` is not
/// one of them ([`Container::M4aAac`] is lossy).
const ORIGINAL_LOSSLESS_EXTS: [&str; 4] = ["flac", "wav", "aiff", "alac"];

/// Parses one `yt-dlp -J` body for a track's original file (`§8.9`).
///
/// `url`, `ext` and `format_id` are mandatory; `abr`, `asr`, `audio_bitdepth`
/// and `vcodec` are optional and degrade to `None`/`false`. The result is
/// lossless only for a lossless extension with `vcodec == "none"`, and a
/// lossless parse never carries a bitrate, because a bitrate does not describe
/// a lossless stream.
pub fn parse_ytdlp_json(json: &str) -> anyhow::Result<OriginalDownload> {
    let value: Value = serde_json::from_str(json)?;

    fn required_str(value: &Value, field: &str) -> anyhow::Result<String> {
        value
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("yt-dlp не сообщил поле {field} для оригинала"))
    }

    let url = required_str(&value, "url")?;
    let ext = required_str(&value, "ext")?;
    let format_id = required_str(&value, "format_id")?;
    let bitrate_kbps = value
        .get("abr")
        .and_then(Value::as_f64)
        .map(|abr| abr.round() as u32);
    let sample_rate = value
        .get("asr")
        .and_then(Value::as_u64)
        .and_then(|asr| u32::try_from(asr).ok());
    let bit_depth = value
        .get("audio_bitdepth")
        .and_then(Value::as_u64)
        .and_then(|depth| u8::try_from(depth).ok());
    let vcodec = value.get("vcodec").and_then(Value::as_str);

    let lossless = ORIGINAL_LOSSLESS_EXTS
        .iter()
        .any(|lossless_ext| ext.eq_ignore_ascii_case(lossless_ext))
        && vcodec == Some("none");

    Ok(OriginalDownload {
        url,
        ext,
        format_id,
        bitrate_kbps: if lossless { None } else { bitrate_kbps },
        sample_rate,
        bit_depth,
        lossless,
    })
}

/// The live SoundCloud source: a scraped, credentials-cached `client_id` with
/// exactly one re-scrape retry on 401/403, the `GET /tracks/{id}` catalog and
/// `yt-dlp` for everything the plain API cannot answer (search, sets,
/// downloads).
pub struct SoundCloudSource {
    endpoints: SoundCloudEndpoints,
    client: reqwest::Client,
    credentials_dir: PathBuf,
    yt_dlp_path: String,
    oauth_token: String,
    /// Bound for every `yt-dlp` call: a hung binary must not hang the run.
    timeout_sec: u64,
    /// The §8.9 profile of the last resolved track, kept for enrichment;
    /// `std::sync::Mutex` is not `Clone`, so the tokio one guards it.
    profile: Mutex<Option<SoundCloudUser>>,
}

/// The `yt-dlp` bound for the constructors that take no `Config`; it matches
/// `config::default_timeout_sec`.
const DEFAULT_YTDLP_TIMEOUT_SEC: u64 = 60;

// A derived `Clone` is impossible: unlike the brief assumed, neither
// `std::sync::Mutex` nor `tokio::sync::Mutex` implements it, and the tokio
// lock cannot be taken from the synchronous `clone`. A clone therefore starts
// with an empty profile cache and shares nothing but immutable config.
impl Clone for SoundCloudSource {
    fn clone(&self) -> Self {
        SoundCloudSource {
            endpoints: self.endpoints.clone(),
            client: self.client.clone(),
            credentials_dir: self.credentials_dir.clone(),
            yt_dlp_path: self.yt_dlp_path.clone(),
            oauth_token: self.oauth_token.clone(),
            timeout_sec: self.timeout_sec,
            profile: Mutex::new(None),
        }
    }
}

impl SoundCloudSource {
    /// The production source: the real SoundCloud hosts, the default
    /// credentials cache and the configured `yt-dlp`.
    ///
    /// No I/O happens here: the `client_id` is scraped on first use.
    pub fn new(config: &Config, credentials: &Credentials) -> SoundCloudSource {
        let client = match http_client(config.download.timeout_sec) {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!("не удалось создать HTTP-клиент SoundCloud: {error}");
                reqwest::Client::new()
            }
        };
        SoundCloudSource {
            endpoints: SoundCloudEndpoints::production(),
            client,
            credentials_dir: crate::config::config_dir(),
            yt_dlp_path: config.youtube.yt_dlp_path.clone(),
            oauth_token: credentials
                .soundcloud
                .as_ref()
                .map(|section| section.oauth_token.clone())
                .unwrap_or_default(),
            timeout_sec: config.download.timeout_sec,
            profile: Mutex::new(None),
        }
    }

    /// A source pointed at `api_base` — all three hosts collapsed onto it, as
    /// a loopback test server requires — with an explicit credentials cache
    /// root and `yt_dlp_path`, and without an OAuth token.
    pub fn with_api_base(
        api_base: &str,
        credentials_dir: &Path,
        yt_dlp_path: &str,
    ) -> SoundCloudSource {
        let base = api_base.trim_end_matches('/');
        SoundCloudSource {
            endpoints: SoundCloudEndpoints {
                web_base: base.to_string(),
                api_base: base.to_string(),
                script_base: base.to_string(),
            },
            client: reqwest::Client::new(),
            credentials_dir: credentials_dir.to_path_buf(),
            yt_dlp_path: yt_dlp_path.to_string(),
            oauth_token: String::new(),
            timeout_sec: DEFAULT_YTDLP_TIMEOUT_SEC,
            profile: Mutex::new(None),
        }
    }

    /// A source with `creds` as its OAuth token source and an explicit
    /// `yt-dlp` binary: production endpoints, and no HTTP I/O until
    /// [`SoundCloudSource::api_get`] or a `Source` method is called.
    ///
    /// The `client_id` is still scraped lazily, exactly as in [`Self::new`].
    pub fn with_ytdlp(creds: SoundCloudCredentials, yt_dlp_path: String) -> SoundCloudSource {
        SoundCloudSource {
            endpoints: SoundCloudEndpoints::production(),
            client: reqwest::Client::new(),
            credentials_dir: crate::config::config_dir(),
            yt_dlp_path,
            oauth_token: creds.oauth_token,
            timeout_sec: DEFAULT_YTDLP_TIMEOUT_SEC,
            profile: Mutex::new(None),
        }
    }

    /// A source with no OAuth token and no API client setup: the only thing it
    /// would ever spawn is `yt-dlp`, and every OAuth path bails first.
    pub fn without_credentials() -> SoundCloudSource {
        Self::with_ytdlp(SoundCloudCredentials::default(), "yt-dlp".to_string())
    }

    /// The `Release` of `track`; delegates to the one converter
    /// [`SoundCloudTrack::release_from_track`].
    pub fn release_from_track(&self, track: &SoundCloudTrack) -> Release {
        track.release_from_track()
    }

    /// The original file `yt-dlp` reports for `track_url` (OAuth only, §8.9).
    ///
    /// Without a token this bails before spawning anything: an anonymous
    /// `yt-dlp` run only ever sees the lossy AAC transcodes.
    pub async fn original_download(&self, track_url: &str) -> anyhow::Result<OriginalDownload> {
        if self.oauth_token.is_empty() {
            anyhow::bail!("оригинальный файл доступен только с авторизацией SoundCloud");
        }
        let output = tokio::process::Command::new(&self.yt_dlp_path)
            .args([
                "-J",
                "--no-playlist",
                "--username",
                "oauth",
                "--password",
                &self.oauth_token,
                track_url,
            ])
            .output()
            .await
            .with_context(|| format!("не удалось запустить yt-dlp: {}", self.yt_dlp_path))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("yt-dlp не смог получить оригинал: {}", stderr.trim());
        }
        parse_ytdlp_json(&String::from_utf8_lossy(&output.stdout))
    }

    /// The candidate for `original`: lossless when the parse says so, lossy
    /// with its bitrate otherwise. The locator keeps the track distinguishable
    /// from the AAC transcode that shares its `track_id`.
    pub fn original_candidate(&self, release: &Release, original: &OriginalDownload) -> Candidate {
        let container = Container::from_ext(&original.ext).unwrap_or(Container::Mp3);
        let quality = if original.lossless {
            Quality {
                lossless: true,
                container,
                bit_depth: original.bit_depth,
                sample_rate: original.sample_rate,
                bitrate_kbps: None,
            }
        } else {
            Quality {
                lossless: false,
                container,
                bit_depth: None,
                sample_rate: original.sample_rate,
                bitrate_kbps: original.bitrate_kbps,
            }
        };
        Candidate {
            source: SourceId::SoundCloud,
            release: release.clone(),
            quality,
            // SoundCloud does not advertise a size before the transfer.
            size_bytes: None,
            locator: Locator::SoundCloud {
                track_id: release.source_item_id.clone(),
                format: SoundCloudFormat::Original,
            },
        }
    }

    /// The stage 1b `aac_160k` HLS transcode as a lossy candidate.
    ///
    /// Always `Some`: every public track carries `aac_160k` (§8.9), and a
    /// `Release` does not hold `transcodings`, so absence cannot be proven
    /// without an HTTP call. The `Option` is kept for the planned signature.
    pub fn aac_candidate(&self, release: &Release) -> Option<Candidate> {
        Some(Candidate {
            source: SourceId::SoundCloud,
            release: release.clone(),
            quality: AudioFormat::LossyAac { bitrate_kbps: 160 }.quality(),
            size_bytes: None,
            locator: Locator::SoundCloud {
                track_id: release.source_item_id.clone(),
                format: SoundCloudFormat::Aac160,
            },
        })
    }

    /// The candidates `transcodings` yield, best first.
    ///
    /// The progressive original is only offered when an OAuth token is
    /// configured: without one [`Self::download_original`] bails, so offering
    /// it would burn an attempt and hide the AAC transcode behind it. The AAC
    /// transcode follows the original so the pipeline can fall back to it.
    pub fn candidates_from_transcodings(
        &self,
        release: &Release,
        transcodings: &[Transcoding],
    ) -> anyhow::Result<Vec<Candidate>> {
        if transcodings.is_empty() {
            anyhow::bail!(
                "у трека SoundCloud {} нет доступных потоков",
                release.source_item_id
            );
        }
        let original = transcodings
            .iter()
            .filter_map(AudioFormat::from_transcoding)
            .find(|format| matches!(format, AudioFormat::ProgressiveOriginal { .. }));
        let aac = self.aac_fallback(release, transcodings);
        if aac.is_none() {
            if original.is_none() {
                anyhow::bail!("форматы потоков этого трека SoundCloud не поддерживаются");
            }
            if self.oauth_token.is_empty() {
                anyhow::bail!("для оригинала SoundCloud нужна авторизация, доступного AAC нет");
            }
        }
        let mut candidates = Vec::with_capacity(2);
        if let Some(original) = original.as_ref().filter(|_| !self.oauth_token.is_empty()) {
            candidates.push(Candidate {
                source: SourceId::SoundCloud,
                release: release.clone(),
                quality: original.quality(),
                // SoundCloud does not advertise a size before the transfer.
                size_bytes: None,
                locator: Locator::SoundCloud {
                    track_id: release.source_item_id.clone(),
                    format: format_of(original),
                },
            });
        }
        if let Some(aac) = aac {
            candidates.push(aac);
        }
        Ok(candidates)
    }

    /// The best AAC transcode of `transcodings` as a lossy candidate, or `None`
    /// when the track carries none.
    ///
    /// Unlike [`Self::aac_candidate`], this one is driven by the list the API
    /// just returned, so the pipeline never retries a preset the track lacks.
    fn aac_fallback(&self, release: &Release, transcodings: &[Transcoding]) -> Option<Candidate> {
        let picked = transcodings
            .iter()
            .filter_map(AudioFormat::from_transcoding)
            .filter_map(|format| match format {
                AudioFormat::LossyAac { bitrate_kbps } => Some((bitrate_kbps, format)),
                AudioFormat::ProgressiveOriginal { .. } => None,
            })
            .max_by_key(|(bitrate_kbps, _)| *bitrate_kbps)
            .map(|(_, format)| format)?;
        Some(Candidate {
            source: SourceId::SoundCloud,
            release: release.clone(),
            quality: picked.quality(),
            size_bytes: None,
            locator: Locator::SoundCloud {
                track_id: release.source_item_id.clone(),
                format: format_of(&picked),
            },
        })
    }

    /// Downloads and probes `candidate`'s original into `dest` (§7.5).
    ///
    /// The file only counts once [`probe`] confirms it: a probe failure
    /// removes `dest` and returns the probe error, and [`ProgressSink::on_finished`]
    /// is called exactly once, after the probe passed.
    pub async fn download_original(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        let Locator::SoundCloud {
            track_id,
            format: SoundCloudFormat::Original,
        } = &candidate.locator
        else {
            anyhow::bail!("soundcloud: кандидат не является оригиналом");
        };
        if self.oauth_token.is_empty() {
            anyhow::bail!("оригинальный файл доступен только с авторизацией SoundCloud");
        }
        // `yt-dlp -J` accepts `api.soundcloud.com/tracks/{id}` as a track input,
        // and the locator carries nothing but the id (no permalink).
        let track_url = format!("https://api.soundcloud.com/tracks/{track_id}");
        let original = self.original_download(&track_url).await?;
        let dest_str = dest.to_string_lossy().into_owned();
        let output = tokio::process::Command::new(&self.yt_dlp_path)
            .args([
                "-f",
                &original.format_id,
                "-o",
                &dest_str,
                "--no-playlist",
                "--username",
                "oauth",
                "--password",
                &self.oauth_token,
                &original.url,
            ])
            .output()
            .await
            .with_context(|| format!("не удалось запустить yt-dlp: {}", self.yt_dlp_path))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("yt-dlp не смог скачать оригинал: {}", stderr.trim());
        }
        if let Err(error) = crate::probe::probe(dest) {
            let _ = std::fs::remove_file(dest);
            return Err(error);
        }
        sink.on_finished(std::fs::metadata(dest)?.len());
        Ok(())
    }

    /// One `GET {api_base}{path}?client_id=...` call: the only place this
    /// source talks to the API.
    ///
    /// The `client_id` comes from [`ensure_client_id`] (cache first, scrape
    /// otherwise). A 401/403 triggers one fresh scrape, stores the new id and
    /// retries the request exactly once; a second rejection is a hard error.
    /// Other non-2xx statuses fail with the status in the message.
    pub async fn api_get(&self, path: &str) -> anyhow::Result<String> {
        let client_id =
            ensure_client_id(&self.credentials_dir, &self.client, &self.endpoints).await?;
        let url = self.api_url(path, &client_id);
        let first = self
            .client
            .get(&url)
            .send()
            .await
            .with_context(|| format!("не удалось скачать {url}"))?;
        if !matches!(
            first.status(),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            return body_text(first, &url).await;
        }
        let fresh = scrape_client_id(&self.client, &self.endpoints).await?;
        store_client_id(&self.credentials_dir, &fresh)?;
        let url = self.api_url(path, &fresh);
        let retried = self
            .client
            .get(&url)
            .send()
            .await
            .with_context(|| format!("не удалось скачать {url}"))?;
        if matches!(
            retried.status(),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            anyhow::bail!("soundcloud: client_id rejected after a re-scrape");
        }
        body_text(retried, &url).await
    }

    /// The URL of one API call: `{api_base}{path}?client_id={id}`, or
    /// `&client_id=` when `path` already carries a query.
    fn api_url(&self, path: &str, client_id: &str) -> String {
        let separator = if path.contains('?') { '&' } else { '?' };
        format!(
            "{}{path}{separator}client_id={client_id}",
            self.endpoints.api_base
        )
    }

    /// One `GET /tracks/{id}` release plus the §8.9 profile enrichment.
    ///
    /// A profile failure only logs and never fails the resolve: it is
    /// enrichment, not the payload.
    async fn fetch_track(&self, id: &str) -> anyhow::Result<Release> {
        let track = parse_track(&self.api_get(&format!("/tracks/{id}")).await?)?;
        let release = track.release_from_track();
        let profile = self
            .api_get(&format!("/users/{}", track.user_id))
            .await
            .and_then(|body| parse_user(&body));
        match profile {
            Ok(user) => *self.profile.lock().await = Some(user),
            Err(error) => {
                tracing::debug!("soundcloud: профиль {} недоступен: {error}", track.user_id)
            }
        }
        Ok(release)
    }

    /// Resolves every id `yt-dlp` reports for `target` (a URL, a set id or a
    /// `scsearch` argument), one `GET /tracks/{id}` each.
    ///
    /// A broken or missing `yt-dlp` only logs and yields an empty list: it
    /// must not abort the run.
    async fn fetch_ytdlp_ids(&self, target: &str) -> anyhow::Result<Vec<Release>> {
        let json = match run_json(
            &self.yt_dlp_path,
            &["-J", "--flat-playlist", target],
            Duration::from_secs(self.timeout_sec),
        )
        .await
        {
            Ok(json) => json,
            Err(error) => {
                tracing::warn!("soundcloud: yt-dlp не смог разобрать {target}: {error}");
                return Ok(Vec::new());
            }
        };
        let album = match json.get("album_type").and_then(Value::as_str) {
            Some("album" | "ep") if json.get("entries").is_some() => json
                .get("album")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty()),
            _ => None,
        };
        let mut releases = Vec::new();
        for (position, id) in ytdlp_tracks(&json) {
            let mut release = self.fetch_track(&id.to_string()).await?;
            if let Some(name) = album {
                fill_album(&mut release, Some(name), u32::try_from(position).ok());
            }
            releases.push(release);
        }
        Ok(releases)
    }

    /// The one routing `search` and `resolve` delegate to: explicit items
    /// first (tracks through the API, sets through `yt-dlp`), then a URL,
    /// then free text as a `scsearch`.
    async fn fetch_query(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let mut releases = Vec::new();
        for item in &q.items {
            match item {
                QueryItem::Track { source, id } if *source == self.id() => {
                    releases.push(self.fetch_track(id).await?);
                }
                QueryItem::Album { source, id } | QueryItem::Playlist { source, id }
                    if *source == self.id() =>
                {
                    releases.extend(self.fetch_ytdlp_ids(id).await?);
                }
                _ => {}
            }
        }
        if let Some(url) = &q.url {
            releases.extend(self.fetch_ytdlp_ids(url).await?);
        }
        if let Some(text) = &q.text {
            releases.extend(self.fetch_ytdlp_ids(&search_arg(text, 10)).await?);
        }
        Ok(releases)
    }
}

/// Reads the body of a finished response; non-2xx becomes a Russian error in
/// the style of `get_user`.
async fn body_text(response: reqwest::Response, url: &str) -> anyhow::Result<String> {
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("{url} ответил ошибкой {status}");
    }
    response
        .text()
        .await
        .with_context(|| format!("не удалось прочитать тело {url}"))
}

#[async_trait]
impl Source for SoundCloudSource {
    fn id(&self) -> SourceId {
        SourceId::SoundCloud
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            metadata_only: false,
            // Lossless originals sit behind OAuth-protected downloads; an
            // anonymous client only ever sees the lossy AAC transcodes.
            lossless: !self.oauth_token.is_empty(),
            needs_auth: false,
        }
    }

    fn auth_state(&self) -> AuthState {
        AuthState::NotNeeded
    }

    /// SoundCloud needs no login either, but the token decides whether the
    /// lossless originals are reachable, so the line says which mode it is in.
    fn status(&self) -> SourceStatus {
        let detail = if self.oauth_token.is_empty() {
            "только AAC 160k: нет oauth_token"
        } else {
            "оригинал доступен"
        };
        SourceStatus {
            id: SourceId::SoundCloud,
            capabilities: self.capabilities(),
            auth: self.auth_state(),
            detail: Some(detail.to_string()),
        }
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        self.fetch_query(q).await
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        self.fetch_query(q).await
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        let track_id = release.source_item_id.clone();
        let track = parse_track(&self.api_get(&format!("/tracks/{track_id}")).await?)?;
        self.candidates_from_transcodings(release, &track.transcodings)
    }

    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        let Locator::SoundCloud { track_id, format } = &candidate.locator else {
            anyhow::bail!("soundcloud: локатор не принадлежит этому источнику");
        };
        // The original has its own path: it resolves through `yt-dlp -J`, gates
        // on the OAuth token and probes the file, so it must not fall through
        // to the lossy preset below.
        if matches!(format, SoundCloudFormat::Original) {
            return self.download_original(candidate, dest, sink).await;
        }
        // The candidate carries only the locator format (WD7); `M3u8` is the
        // stage 2 slot and is never produced here.
        let preset = match format {
            SoundCloudFormat::Aac160 => "hls_aac_160k",
            SoundCloudFormat::Aac96 => "hls_aac_96k",
            // `Original` returned above through `download_original`.
            SoundCloudFormat::Original => {
                unreachable!("soundcloud: Original уходит в download_original")
            }
            SoundCloudFormat::M3u8 => anyhow::bail!("soundcloud: HLS-плейлист появится в этапе 2"),
        };
        // The permalink is not part of the locator (WD8): refetch the track.
        let track = parse_track(&self.api_get(&format!("/tracks/{track_id}")).await?)?;
        let dest_str = dest.to_string_lossy().into_owned();
        let output = tokio::process::Command::new(&self.yt_dlp_path)
            .args([
                "-f",
                preset,
                "-o",
                &dest_str,
                "--no-playlist",
                &track.permalink_url,
            ])
            .output()
            .await
            .with_context(|| format!("не удалось запустить yt-dlp: {}", self.yt_dlp_path))?;
        if !output.status.success() {
            let tail: String = String::from_utf8_lossy(&output.stderr)
                .chars()
                .rev()
                .take(500)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            anyhow::bail!(
                "yt-dlp завершился с кодом {}: {}",
                output.status,
                tail.trim()
            );
        }
        sink.on_finished(std::fs::metadata(dest)?.len());
        Ok(())
    }
}
