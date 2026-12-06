//! Jamendo source: the Creative Commons catalogue.
//!
//! Jamendo publishes tracks their artists released under a Creative Commons
//! licence. A developer `client_id` unlocks the catalogue; every track that
//! allows downloads carries its own file URL, and the format of that URL is
//! named in the query string (`format=flac`), not in the file name.
//!
//! The answers are read by pure functions (`parse_tracks`,
//! `release_from_track`, `candidate_from_track`, `format_of_download`) and
//! the network stays behind the HTTP client, so the tests never touch it.

use std::path::Path;

use anyhow::anyhow;
use async_trait::async_trait;
use serde_json::Value;

use crate::config::{JamendoConfig, JamendoCredentials};
use crate::fetch::ProgressSink;
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::sources::{AuthState, Capabilities, Query, QueryItem, Source};

/// The public Jamendo catalogue endpoint.
const API_BASE: &str = "https://api.jamendo.com/v3.0";

/// How long one catalogue request may take.
const DEFAULT_HTTP_TIMEOUT_SEC: u64 = 60;

/// The catalogue answers at most this many tracks.
const MAX_RESULTS: usize = 200;

/// One track of the catalogue.
#[derive(Clone, Debug, PartialEq)]
pub struct JamendoTrack {
    /// The catalogue id of the track.
    pub id: String,
    /// The track title.
    pub name: String,
    /// The artist name as the catalogue spells it.
    pub artist_name: String,
    /// The album name; a single has none.
    pub album_name: Option<String>,
    /// The track length in seconds.
    pub duration: Option<f64>,
    /// The release date, `yyyy-mm-dd`.
    pub releasedate: Option<String>,
    /// Whether the artist allows the file to be offered for download.
    pub audiodownload_allowed: bool,
    /// The download URL; empty when the download is not allowed.
    pub audiodownload: String,
}

/// An item the catalogue can be asked about.
#[derive(Clone, Debug, PartialEq, Eq)]
enum JamendoItem {
    /// One track, by its id.
    Track(String),
    /// One album, by its id.
    Album(String),
}

/// The Jamendo source: a Creative Commons catalogue behind a client id.
pub struct JamendoSource {
    client: reqwest::Client,
    client_id: Option<String>,
    max_results: usize,
}

impl JamendoSource {
    /// Builds the source from the credentials and the configuration.
    ///
    /// The constructor only prepares the HTTP client and reads the settings;
    /// no request is made here, so the source can be listed offline. An
    /// absent `client_id` leaves the source unauthorized instead of broken.
    pub fn new(credentials: Option<JamendoCredentials>, config: &JamendoConfig) -> Self {
        let client_id = credentials
            .map(|credentials| credentials.client_id)
            .map(|client_id| client_id.trim().to_string())
            .filter(|client_id| !client_id.is_empty());
        let client = crate::fetch::http_client(DEFAULT_HTTP_TIMEOUT_SEC).unwrap_or_else(|error| {
            tracing::warn!(error = %error, "jamendo: http client fell back to defaults");
            reqwest::Client::new()
        });
        JamendoSource {
            client,
            client_id,
            max_results: config.max_results,
        }
    }

    /// The client id, when the section carries one.
    fn client_id(&self) -> Option<&str> {
        self.client_id.as_deref()
    }

    /// Fetches a text answer and checks the status of the response.
    ///
    /// A failing status becomes an error with a readable cause, never a
    /// panic: the pipeline logs it and moves on to the next source.
    async fn get_text(&self, url: &str, what: &str) -> anyhow::Result<String> {
        let response = self.client.get(url).send().await.map_err(|error| {
            tracing::warn!(error = %error, url = %url, "jamendo: request failed");
            anyhow!("Jamendo недоступен: запрос не выполнен ({what})")
        })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            tracing::warn!(status, url = %url, "jamendo: unexpected status");
            anyhow::bail!("Jamendo вернул ошибку {status} ({what})");
        }
        response.text().await.map_err(|error| {
            tracing::warn!(error = %error, url = %url, "jamendo: body read failed");
            anyhow!("Jamendo: ответ не прочитан ({what})")
        })
    }

    /// The releases of one item of the catalogue.
    async fn item_releases(&self, item: &JamendoItem) -> anyhow::Result<Vec<Release>> {
        let url = self.item_url(item)?;
        let body = self.get_text(&url, "карточка каталога").await?;
        let tracks = parse_tracks(&body)?;
        Ok(tracks.iter().map(release_from_track).collect())
    }

    /// The catalogue URL of one item.
    fn item_url(&self, item: &JamendoItem) -> anyhow::Result<String> {
        let client_id = self
            .client_id()
            .ok_or_else(|| anyhow!("Jamendo: нет client_id, задайте секцию [jamendo]"))?;
        Ok(match item {
            JamendoItem::Track(id) => track_url(client_id, id),
            JamendoItem::Album(id) => album_url(client_id, id),
        })
    }
}

/// The catalogue URL of a text search.
pub fn search_url(client_id: &str, text: &str, max_results: usize) -> String {
    format!(
        "{API_BASE}/tracks/?client_id={}&format=json&limit={}&search={}&include=musicinfo&audioformat=flac&audiodlformat=flac",
        encode(client_id),
        max_results.clamp(1, MAX_RESULTS),
        encode(text)
    )
}

/// The catalogue URL of one track.
pub fn track_url(client_id: &str, id: &str) -> String {
    format!(
        "{API_BASE}/tracks/?client_id={}&format=json&id={}&include=musicinfo&audioformat=flac&audiodlformat=flac",
        encode(client_id),
        encode(id)
    )
}

/// The catalogue URL of the tracks of one album.
pub fn album_url(client_id: &str, id: &str) -> String {
    format!(
        "{API_BASE}/tracks/?client_id={}&format=json&album_id={}&include=musicinfo&audioformat=flac&audiodlformat=flac",
        encode(client_id),
        encode(id)
    )
}

/// Reads the tracks of a catalogue answer.
///
/// The answer carries a `results` array and, beside it, the paging headers.
/// An answer without tracks is not an error: it is an empty catalogue.
pub fn parse_tracks(body: &str) -> anyhow::Result<Vec<JamendoTrack>> {
    let value: Value = serde_json::from_str(body).map_err(|error| {
        tracing::warn!(error = %error, "jamendo: malformed answer");
        anyhow!("Jamendo: непонятный ответ каталога")
    })?;
    if let Some(error) = error_text(&value) {
        anyhow::bail!("Jamendo: {error}");
    }
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .map(|results| results.iter().filter_map(parse_track).collect())
        .unwrap_or_default();
    Ok(results)
}

/// The error message of a catalogue answer, when it carries one.
fn error_text(value: &Value) -> Option<String> {
    let error = value.get("error")?;
    let text = match error {
        Value::String(text) => text.clone(),
        Value::Object(_) => error
            .get("error_desc")
            .or_else(|| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("неизвестная ошибка")
            .to_string(),
        _ => return None,
    };
    Some(text)
}

/// Reads one track of a catalogue answer.
fn parse_track(value: &Value) -> Option<JamendoTrack> {
    let id = value.get("id").and_then(id_text)?;
    Some(JamendoTrack {
        id,
        name: text_field(value, "name").unwrap_or_default(),
        artist_name: text_field(value, "artist_name").unwrap_or_default(),
        album_name: text_field(value, "album_name"),
        duration: value.get("duration").and_then(Value::as_f64),
        releasedate: text_field(value, "releasedate"),
        audiodownload_allowed: value
            .get("audiodownload_allowed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        audiodownload: text_field(value, "audiodownload").unwrap_or_default(),
    })
}

/// The id of a catalogue item; it is a string, but a number is accepted too.
fn id_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// A text field, trimmed; an empty text is no value at all.
fn text_field(value: &Value, key: &str) -> Option<String> {
    let text = value.get(key)?.as_str()?.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

/// The release of one track.
pub fn release_from_track(track: &JamendoTrack) -> Release {
    Release {
        title: track.name.clone(),
        artist: track.artist_name.clone(),
        album: track.album_name.clone(),
        track_no: None,
        duration_sec: track.duration,
        // Jamendo publishes no ISRC, so none is invented here.
        isrc: None,
        year: track.releasedate.as_deref().and_then(year_from_text),
        source: SourceId::Jamendo,
        source_item_id: track.id.clone(),
    }
}

/// The candidate of one track, when the track may be downloaded.
///
/// A track whose artist forbids the download carries an empty
/// `audiodownload`, and such a track is no candidate at all.
pub fn candidate_from_track(track: &JamendoTrack) -> Option<Candidate> {
    if !track.audiodownload_allowed || track.audiodownload.is_empty() {
        return None;
    }
    let format = format_of_download(&track.audiodownload);
    Some(Candidate {
        source: SourceId::Jamendo,
        release: release_from_track(track),
        quality: quality_for_format(format.as_deref()),
        size_bytes: None,
        locator: Locator::Jamendo {
            track_id: track.id.clone(),
            url: track.audiodownload.clone(),
        },
    })
}

/// The format of a download URL.
///
/// Jamendo names the format in the query string, so the file name itself says
/// nothing about it.
pub fn format_of_download(url: &str) -> Option<String> {
    let query = url.split_once('?').map(|(_, query)| query).unwrap_or("");
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if key.eq_ignore_ascii_case("format") {
            Some(value.trim().to_lowercase())
        } else {
            None
        }
    })
}

/// The quality of a file of the given format.
///
/// Only FLAC is lossless. A format the catalogue did not name is reported as
/// lossy, because claiming more than the answer proves would be a lie.
pub fn quality_for_format(format: Option<&str>) -> Quality {
    match format.map(str::to_ascii_lowercase).as_deref() {
        Some("flac") => Quality {
            lossless: true,
            container: Container::Flac,
            bit_depth: None,
            sample_rate: None,
            bitrate_kbps: None,
        },
        _ => Quality {
            lossless: false,
            container: Container::Mp3,
            bit_depth: None,
            sample_rate: None,
            bitrate_kbps: None,
        },
    }
}

/// The year of a release date.
fn year_from_text(text: &str) -> Option<i32> {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    if digits.len() < 4 {
        return None;
    }
    digits[..4].parse().ok()
}

/// The id of a track behind a Jamendo URL.
pub fn track_id_from_url(url: &str) -> Option<String> {
    let without_scheme = url.split("://").nth(1).unwrap_or(url);
    let path = without_scheme.split(['?', '#']).next().unwrap_or("");
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let host = parts.next()?;
    if !host.eq_ignore_ascii_case("jamendo.com") && !host.ends_with(".jamendo.com") {
        return None;
    }
    while let Some(part) = parts.next() {
        if part == "track" {
            return parts.next().map(str::to_string).filter(|id| !id.is_empty());
        }
    }
    None
}

/// The item a query names, when it names a Jamendo item.
fn item_of(query: &Query) -> Option<JamendoItem> {
    if let Some(url) = query.url.as_deref()
        && let Some(id) = track_id_from_url(url)
    {
        return Some(JamendoItem::Track(id));
    }
    for item in &query.items {
        match item {
            QueryItem::Track { source, id } if *source == SourceId::Jamendo => {
                return Some(JamendoItem::Track(id.clone()));
            }
            QueryItem::Album { source, id } if *source == SourceId::Jamendo => {
                return Some(JamendoItem::Album(id.clone()));
            }
            _ => {}
        }
    }
    None
}

/// Percent-encodes one query value.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[async_trait]
impl Source for JamendoSource {
    fn id(&self) -> SourceId {
        SourceId::Jamendo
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
        match self.client_id() {
            Some(_) => AuthState::Ok,
            None => AuthState::Missing,
        }
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        if let Some(item) = item_of(q) {
            return self.item_releases(&item).await;
        }
        let Some(text) = q
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            return Ok(Vec::new());
        };
        let client_id = self
            .client_id()
            .ok_or_else(|| anyhow!("Jamendo: нет client_id, задайте секцию [jamendo]"))?;
        let url = search_url(client_id, text, self.max_results);
        let body = self.get_text(&url, "поиск по каталогу").await?;
        Ok(parse_tracks(&body)?
            .iter()
            .map(release_from_track)
            .collect())
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        match item_of(q) {
            Some(item) => self.item_releases(&item).await,
            None => Ok(Vec::new()),
        }
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        let client_id = self
            .client_id()
            .ok_or_else(|| anyhow!("Jamendo: нет client_id, задайте секцию [jamendo]"))?;
        let url = track_url(client_id, &release.source_item_id);
        let body = self.get_text(&url, "карточка трека").await?;
        Ok(parse_tracks(&body)?
            .iter()
            .filter_map(candidate_from_track)
            .collect())
    }

    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        let Locator::Jamendo { url, .. } = &candidate.locator else {
            anyhow::bail!("jamendo: кандидат без локатора Jamendo");
        };
        crate::fetch::download_to_file(&self.client, url, dest, sink).await
    }
}
