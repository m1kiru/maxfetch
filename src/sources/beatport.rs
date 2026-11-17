//! Beatport catalogue source: OAuth2 client credentials over the public v4
//! catalogue, field mapping into [`Release`]/[`ReleaseMeta`], and an album
//! resolution path.
//!
//! The anonymous catalogue token carries no bitrate or format data, so
//! `candidates` reports the honest `unknown_quality()` (D3); downloading is
//! a stub until the purchase task.

use std::path::Path;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use serde_json::Value;

use crate::config::BeatportCredentials;
use crate::fetch::ProgressSink;
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::sources::oauth::{OAuthError, TokenCache, TokenResponse, classify_token_failure};
use crate::sources::{AuthState, Capabilities, Query, QueryItem, Source};

/// Catalogue base URL; kept as a field so a future network test can inject
/// another one.
const API_BASE: &str = "https://api.beatport.com";
/// OAuth2 `client_credentials` token endpoint (spec section 8.8, D6).
const TOKEN_URL: &str = "https://api.beatport.com/v4/auth/o/token/";
/// Refresh margin for the shared token cache.
const TOKEN_MARGIN_SEC: u64 = 60;
/// Timeout for every Beatport HTTP request.
const DEFAULT_HTTP_TIMEOUT_SEC: u64 = 60;

/// `length_ms` as seconds; the fractional part is preserved.
pub fn length_ms_to_sec(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

/// `"{name} ({mix})"` when a non-empty mix name exists, plain `name` otherwise.
pub fn display_title(name: &str, mix_name: Option<&str>) -> String {
    match mix_name {
        Some(mix) if !mix.is_empty() => format!("{name} ({mix})"),
        _ => name.to_string(),
    }
}

/// Quality { lossless: false, container: Container::Mp3,
///           bit_depth: None, sample_rate: None, bitrate_kbps: None }
pub fn unknown_quality() -> Quality {
    Quality {
        lossless: false,
        container: Container::Mp3,
        bit_depth: None,
        sample_rate: None,
        bitrate_kbps: None,
    }
}

/// Quality { lossless: true, container: Container::Flac,
///           bit_depth: Some(bit_depth), sample_rate: Some(sample_rate),
///           bitrate_kbps: None }
/// Вызывается только после probe; каталогом не вызывается (в этой задаче — только тестами).
pub fn known_quality(bit_depth: u8, sample_rate: u32) -> Quality {
    Quality {
        lossless: true,
        container: Container::Flac,
        bit_depth: Some(bit_depth),
        sample_rate: Some(sample_rate),
        bitrate_kbps: None,
    }
}

/// The track id as a string: numbers become their decimal form.
fn id_to_string(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The first four characters of a date like `2013-05-17` as a year.
fn year_of(date: Option<&str>) -> Option<i32> {
    date.and_then(|text| text.get(..4))
        .and_then(|prefix| prefix.parse::<i32>().ok())
}

/// Maps one catalogue track object into the core release.
///
/// Requires `id`, `name` and a non-empty `artists` array; `label`,
/// `catalog_number`, `bpm` and the camelot key exist only for the log and
/// have no slot in [`Release`].
pub fn release_from_track_json(v: &Value) -> anyhow::Result<Release> {
    let id = v
        .get("id")
        .ok_or_else(|| anyhow!("Beatport: в треке нет id"))?;
    let name = v
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Beatport: в треке нет name"))?;
    let artists = v
        .get("artists")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Beatport: в треке нет artists"))?;
    let artist = artists
        .first()
        .and_then(|artist| artist.get("name"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Beatport: у трека нет artists[0].name"))?;

    let release = v.get("release");
    let album = release
        .and_then(|release| release.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let publish_date = release
        .and_then(|release| release.get("publish_date"))
        .and_then(Value::as_str);
    let year = year_of(publish_date)
        .or_else(|| year_of(v.get("new_release_date").and_then(Value::as_str)));

    // The catalogue extras have no `Release` slot; they are logged so a
    // field-mapping change stays observable without a network test.
    tracing::debug!(
        label = ?release
            .and_then(|release| release.get("label"))
            .and_then(|label| label.get("name")),
        catalog_number = ?release
            .and_then(|release| release.get("catalog_number"))
            .and_then(|value| value.as_str()),
        bpm = ?v.get("bpm"),
        camelot = ?v.get("key"),
        "beatport: track extras dropped from Release"
    );

    Ok(Release {
        title: display_title(name, v.get("mix_name").and_then(Value::as_str)),
        artist: artist.to_string(),
        album,
        track_no: v.get("number").and_then(Value::as_u64).map(|n| n as u32),
        duration_sec: v
            .get("length_ms")
            .and_then(Value::as_u64)
            .map(length_ms_to_sec),
        isrc: v.get("isrc").and_then(Value::as_str).map(str::to_string),
        year,
        source: SourceId::Beatport,
        source_item_id: id_to_string(id),
    })
}

/// Album-level metadata for the album output path.
#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseMeta {
    /// The catalogue id as a string ("1001" for a numeric id).
    pub id: String,
    /// The release name.
    pub name: String,
    /// `label.name`, when the catalogue sends one.
    pub label: Option<String>,
    /// The catalogue number, when present.
    pub catalog_number: Option<String>,
    /// The publish date as the catalogue records it.
    pub publish_date: Option<String>,
    /// How many tracks the release advertises.
    pub track_count: Option<usize>,
}

/// Maps one release object into [`ReleaseMeta`]; requires `id` and `name`.
pub fn release_meta_from_json(v: &Value) -> anyhow::Result<ReleaseMeta> {
    let id = v
        .get("id")
        .ok_or_else(|| anyhow!("Beatport: в релизе нет id"))?;
    let name = v
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Beatport: в релизе нет name"))?;
    Ok(ReleaseMeta {
        id: id_to_string(id),
        name: name.to_string(),
        label: v
            .pointer("/label/name")
            .and_then(Value::as_str)
            .map(str::to_string),
        catalog_number: v
            .get("catalog_number")
            .and_then(Value::as_str)
            .map(str::to_string),
        publish_date: v
            .get("publish_date")
            .and_then(Value::as_str)
            .map(str::to_string),
        track_count: v
            .get("track_count")
            .and_then(Value::as_u64)
            .map(|n| n as usize),
    })
}

/// Maps a `results[]` page into the album tracklist.
///
/// Every element goes through [`release_from_track_json`]; when an element
/// carries no `release.name`, the enclosing page's `release.name` (D7) is
/// used instead, and [`resolve_release`] fills any remaining gap with the
/// fetched [`ReleaseMeta`].
pub fn release_tracks_from_json(v: &Value) -> anyhow::Result<Vec<Release>> {
    let results = v
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Beatport: непонятный ответ каталога"))?;
    let enclosing = v
        .pointer("/release/name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut tracks = Vec::with_capacity(results.len());
    for item in results {
        let mut track = release_from_track_json(item)?;
        if track.album.is_none() {
            track.album = enclosing.clone();
        }
        tracks.push(track);
    }
    Ok(tracks)
}

/// The Beatport source: catalogue metadata over `reqwest`, no download.
pub struct BeatportSource {
    credentials: Option<BeatportCredentials>,
    tokens: TokenCache,
    state: std::sync::Mutex<AuthState>,
    /// Russian diagnosis shown next to the status.
    detail: Option<String>,
    http: reqwest::Client,
    api_base: String,
    token_url: String,
}

/// Prints the client id but masks `client_secret` and `password`.
impl std::fmt::Debug for BeatportSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BeatportSource")
            .field(
                "client_id",
                &self.credentials.as_ref().map(|c| &c.client_id),
            )
            .field("client_secret", &"***")
            .field("username", &self.credentials.as_ref().map(|c| &c.username))
            .field("password", &"***")
            .field("state", &self.state)
            .field("detail", &self.detail)
            .field("api_base", &self.api_base)
            .field("token_url", &self.token_url)
            .finish()
    }
}

/// Percent-encodes a value for a query string or an urlencoded form body.
///
/// Copy of `tidal::urlencode` (that helper is private, D10): only the RFC 3986
/// unreserved bytes survive; everything else becomes `%XX`.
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

impl BeatportSource {
    /// Builds the source: no pair or an empty `client_id`/`client_secret`
    /// starts `Missing` with the Russian diagnosis; `username`/`password` do
    /// not gate the catalogue.
    pub fn new(credentials: Option<BeatportCredentials>) -> BeatportSource {
        let missing = Self::pair_missing(credentials.as_ref());
        let detail = missing.then(|| "нет учётных данных Beatport".to_string());
        let http = crate::fetch::http_client(DEFAULT_HTTP_TIMEOUT_SEC).unwrap_or_else(|error| {
            tracing::warn!(error = %error, "beatport: http client fell back to defaults");
            reqwest::Client::new()
        });
        BeatportSource {
            credentials,
            tokens: TokenCache::new(),
            state: std::sync::Mutex::new(if missing {
                AuthState::Missing
            } else {
                AuthState::Ok
            }),
            detail,
            http,
            api_base: API_BASE.to_string(),
            token_url: TOKEN_URL.to_string(),
        }
    }

    /// Whether the client pair is absent or empty.
    fn pair_missing(credentials: Option<&BeatportCredentials>) -> bool {
        match credentials {
            None => true,
            Some(credentials) => {
                credentials.client_id.is_empty() || credentials.client_secret.is_empty()
            }
        }
    }

    /// The catalogue gate: no pair means no request, before any I/O.
    fn ensure_pair(&self) -> anyhow::Result<()> {
        if Self::pair_missing(self.credentials.as_ref()) {
            bail!("нет учётных данных Beatport");
        }
        Ok(())
    }

    /// The single branch that turns a token-endpoint answer into an error
    /// and a state transition (`StaleKey` -> `AuthState::Expired`).
    fn note_token_failure(&self, status: u16, body: &str) -> anyhow::Error {
        match classify_token_failure(status, body) {
            OAuthError::StaleKey => {
                *self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = AuthState::Expired;
                self.tokens.invalidate();
                anyhow!(
                    "Beatport: ключ протух, вставьте новую пару client_id/client_secret \
                     в credentials.toml"
                )
            }
            OAuthError::Network(inner) => {
                self.tokens.invalidate();
                anyhow!("сервис Beatport недоступен: {inner}")
            }
        }
    }

    /// The cached bearer token, fetched from the token endpoint when stale.
    async fn token(&self) -> anyhow::Result<String> {
        let Some(credentials) = self.credentials.as_ref() else {
            bail!("нет учётных данных Beatport");
        };
        let client_id = credentials.client_id.clone();
        let client_secret = credentials.client_secret.clone();
        self.tokens
            .get_or_fetch(TOKEN_MARGIN_SEC, || async move {
                // `reqwest`'s `form` helper needs a feature this build does not
                // enable, so the urlencoded body is assembled here.
                let body = format!(
                    "grant_type=client_credentials&client_id={}&client_secret={}",
                    urlencode(&client_id),
                    urlencode(&client_secret)
                );
                let response = self
                    .http
                    .post(&self.token_url)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(body)
                    .send()
                    .await;
                let response = match response {
                    Ok(response) => response,
                    Err(error) => {
                        tracing::warn!(error = %error, "beatport: token request failed");
                        bail!("сервис Beatport недоступен: запрос токена не выполнен");
                    }
                };
                let status = response.status().as_u16();
                let body = response.text().await.unwrap_or_default();
                if !(200..300).contains(&status) {
                    return Err(self.note_token_failure(status, &body));
                }
                serde_json::from_str::<TokenResponse>(&body).map_err(|error| {
                    tracing::warn!(error = %error, "beatport: malformed token answer");
                    anyhow!("Beatport: непонятный ответ токен-эндпоинта")
                })
            })
            .await
    }

    /// One catalogue JSON document by its API path, bearer-authenticated.
    async fn get_json(&self, path: &str) -> anyhow::Result<Value> {
        let token = self.token().await?;
        let url = format!("{}{path}", self.api_base);
        let response = self
            .http
            .get(&url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|error| {
                tracing::warn!(error = %error, "beatport: catalogue request failed");
                anyhow!("сервис Beatport недоступен: запрос каталога не выполнен")
            })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            bail!("Beatport: каталог ответил HTTP {status}");
        }
        response.json::<Value>().await.map_err(|error| {
            tracing::warn!(error = %error, "beatport: malformed catalogue answer");
            anyhow!("Beatport: непонятный ответ каталога")
        })
    }

    /// Album metadata plus tracklist in one call (album output path).
    pub async fn resolve_release(
        &self,
        release_id: &str,
    ) -> anyhow::Result<(ReleaseMeta, Vec<Release>)> {
        self.ensure_pair()?;
        let meta_value = self
            .get_json(&format!("/v4/catalog/releases/{release_id}/"))
            .await?;
        let meta = release_meta_from_json(&meta_value)?;
        let tracks_value = self
            .get_json(&format!("/v4/catalog/releases/{release_id}/tracks/"))
            .await?;
        let mut tracks = release_tracks_from_json(&tracks_value)?;
        for track in &mut tracks {
            if track.album.is_none() {
                track.album = Some(meta.name.clone());
            }
        }
        Ok((meta, tracks))
    }

    /// Кандидат для `release` с unknown-качеством: анонимный токен каталога
    /// `audio_format` не отдаёт (всегда null), поэтому особых веток нет.
    pub fn candidate_for(&self, release: &Release) -> Candidate {
        Candidate {
            source: SourceId::Beatport,
            release: release.clone(),
            quality: unknown_quality(),
            // Beatport does not publish a size before the transfer.
            size_bytes: None,
            locator: Locator::Beatport {
                track_id: release.source_item_id.clone(),
            },
        }
    }
}

#[async_trait]
impl Source for BeatportSource {
    fn id(&self) -> SourceId {
        SourceId::Beatport
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            metadata_only: false,
            // The anonymous catalogue token advertises no lossless tier (D8).
            lossless: false,
            needs_auth: true,
        }
    }

    fn auth_state(&self) -> AuthState {
        if Self::pair_missing(self.credentials.as_ref()) {
            return AuthState::Missing;
        }
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn detail(&self) -> Option<String> {
        self.detail.clone()
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        self.ensure_pair()?;
        let query = q
            .text
            .as_deref()
            .or(q.url.as_deref())
            .unwrap_or_default()
            .trim()
            .to_string();
        if query.is_empty() {
            bail!("пустой поисковый запрос");
        }
        let page = self
            .get_json(&format!(
                "/v4/catalog/search/?q={}&type=tracks",
                urlencode(&query)
            ))
            .await?;
        release_tracks_from_json(&page)
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        self.ensure_pair()?;
        let mut releases = Vec::new();
        for item in &q.items {
            let QueryItem::Track {
                source: SourceId::Beatport,
                id,
            } = item
            else {
                continue;
            };
            let value = self.get_json(&format!("/v4/catalog/tracks/{id}/")).await?;
            releases.push(release_from_track_json(&value)?);
        }
        Ok(releases)
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        self.ensure_pair()?;
        let value = self
            .get_json(&format!("/v4/catalog/tracks/{}/", release.source_item_id))
            .await?;
        // The anonymous token reports `audio_format: null`; the shape is
        // logged while the quality stays honestly unknown (D3).
        tracing::debug!(
            track = %release.source_item_id,
            audio_format = ?value.get("audio_format"),
            "beatport: unknown quality until probe measures it"
        );
        Ok(vec![self.candidate_for(release)])
    }

    async fn download(
        &self,
        _candidate: &Candidate,
        _dest: &Path,
        _sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        // Purchased-download support has no task in this stage (D5).
        bail!("Beatport: скачивание треков не поддерживается")
    }
}
