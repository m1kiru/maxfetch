//! Tidal catalogue source: OAuth2 client credentials, quality tiers and the
//! stale-key transition.
//!
//! The source speaks plain `reqwest` against the catalogue (no client crate):
//! a shared [`TokenCache`] holds the bearer token and
//! [`TidalSource::note_token_failure`] is the single place that turns a
//! rejected pair into `AuthState::Expired`.

use std::path::Path;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use serde::Deserialize;

use crate::config::TidalCredentials;
use crate::fetch::ProgressSink;
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::sources::oauth::{OAuthError, TokenCache, TokenResponse, classify_token_failure};
use crate::sources::{AuthState, Capabilities, Query, QueryItem, Source};

/// Level 0: low-bitrate AAC.
pub const QUALITY_AAC: u8 = 0;
/// Level 1: high-bitrate AAC.
pub const QUALITY_HIGH_AAC: u8 = 1;
/// Level 2: lossless CD FLAC.
pub const QUALITY_LOSSLESS: u8 = 2;
/// Level 3: high-resolution FLAC.
pub const QUALITY_HI_RES: u8 = 3;

/// Catalogue base URL; kept as a field so a future network test can inject
/// another one (D4).
const API_BASE: &str = "https://api.tidal.com/v1";
/// OAuth2 `client_credentials` token endpoint.
const TOKEN_URL: &str = "https://auth.tidal.com/v1/oauth2/token";
/// Refresh margin for the shared token cache (D6).
const TOKEN_MARGIN_SEC: u64 = 60;
/// Timeout for every Tidal HTTP request (D6).
const DEFAULT_HTTP_TIMEOUT_SEC: u64 = 60;

/// Maps the level the source received to the quality the account actually gets.
pub fn quality_for_level(level: u8, has_hifi: bool) -> Quality {
    match level {
        0 | 1 => lossy_aac(),
        2 => cd_flac(),
        3 if has_hifi => Quality {
            lossless: true,
            container: Container::Flac,
            bit_depth: Some(24),
            sample_rate: Some(48000),
            bitrate_kbps: None,
        },
        // Without a HiFi subscription the provider truncates level 3 to CD.
        3 => cd_flac(),
        // An unknown level is reported as the honest lossy default (D9).
        _ => lossy_aac(),
    }
}

/// The best level in `available` that the subscription actually delivers.
///
/// A HiFi account gets the highest level the track advertises. Without HiFi
/// the provider serves at most CD, so every level is capped at
/// [`QUALITY_LOSSLESS`]: a hi-res-only track is still requested at CD instead
/// of being reported as a tier the subscription never delivers.
pub fn pick_level(available: &[u8], has_hifi: bool) -> Option<u8> {
    available
        .iter()
        .copied()
        .map(|level| {
            if has_hifi {
                level
            } else {
                level.min(QUALITY_LOSSLESS)
            }
        })
        .max()
}

/// The Russian downgrade note, or `None` when nothing needs saying.
pub fn detail_for_level(level: u8, has_hifi: bool) -> Option<String> {
    if level == QUALITY_HI_RES && !has_hifi {
        Some("подписка HiFi не активна, отдано CD-качество".to_string())
    } else {
        None
    }
}

/// The downgrade note for a track, keyed by the widest level it advertises.
///
/// The note is about the subscription, not about the request: a non-HiFi
/// account asks for CD ([`pick_level`] caps there), yet the track does offer
/// hi-res, so the user still gets told why it is not served.
pub fn detail_for_track(advertised: &[u8], has_hifi: bool) -> Option<String> {
    advertised
        .iter()
        .copied()
        .max()
        .and_then(|level| detail_for_level(level, has_hifi))
}

/// Percent-encodes a value for a query string or an urlencoded form body.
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

/// The lossy AAC shape shared by levels 0 and 1 and unknown levels.
fn lossy_aac() -> Quality {
    Quality {
        lossless: false,
        container: Container::M4aAac,
        bit_depth: None,
        sample_rate: None,
        bitrate_kbps: None,
    }
}

/// The CD FLAC shape: level 2, and level 3 downgraded without HiFi.
fn cd_flac() -> Quality {
    Quality {
        lossless: true,
        container: Container::Flac,
        bit_depth: Some(16),
        sample_rate: Some(44100),
        bitrate_kbps: None,
    }
}

/// The Tidal source: catalogue metadata over `reqwest`, honest quality tiers.
pub struct TidalSource {
    credentials: TidalCredentials,
    tokens: TokenCache,
    /// Whether the account carries a HiFi subscription. The plain
    /// client-credentials token states no tier, so this is the user-declared
    /// value from `[tidal] hifi` in `credentials.toml`.
    has_hifi: bool,
    state: std::sync::Mutex<AuthState>,
    /// Russian diagnosis shown next to the status (D5).
    detail: Option<String>,
    http: reqwest::Client,
    api_base: String,
}

/// Prints the client id but masks the secret held in `credentials`.
impl std::fmt::Debug for TidalSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TidalSource")
            .field("client_id", &self.credentials.client_id)
            .field("client_secret", &"***")
            .field("has_hifi", &self.has_hifi)
            .field("state", &self.state)
            .field("detail", &self.detail)
            .field("api_base", &self.api_base)
            .finish()
    }
}

impl TidalSource {
    /// Builds the source: an empty pair starts `Missing` with the Russian
    /// diagnosis, a non-empty pair starts `Ok` (plan: no built-in fallback
    /// pair, the keys come only from `[tidal]`).
    pub fn new(credentials: TidalCredentials) -> TidalSource {
        let missing = credentials.client_id.is_empty() || credentials.client_secret.is_empty();
        let detail = missing.then(|| "нет учётных данных Tidal".to_string());
        let http = crate::fetch::http_client(DEFAULT_HTTP_TIMEOUT_SEC).unwrap_or_else(|error| {
            tracing::warn!(error = %error, "tidal: http client fell back to defaults");
            reqwest::Client::new()
        });
        TidalSource {
            has_hifi: credentials.hifi,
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
        }
    }

    /// The single branch that turns a token-endpoint answer into an error
    /// and a state transition (`StaleKey` -> `AuthState::Expired`).
    pub fn note_token_failure(&self, status: u16, body: &str) -> anyhow::Error {
        match classify_token_failure(status, body) {
            OAuthError::StaleKey => {
                *self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = AuthState::Expired;
                self.tokens.invalidate();
                anyhow!(
                    "Tidal: ключ протух, вставьте новую пару client_id/client_secret \
                     в credentials.toml"
                )
            }
            OAuthError::Network(inner) => {
                self.tokens.invalidate();
                anyhow!("сервис Tidal недоступен: {inner}")
            }
        }
    }

    /// The cached bearer token, fetched from the token endpoint when stale.
    async fn token(&self) -> anyhow::Result<String> {
        let client_id = self.credentials.client_id.clone();
        let client_secret = self.credentials.client_secret.clone();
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
                    .post(TOKEN_URL)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(body)
                    .send()
                    .await;
                let response = match response {
                    Ok(response) => response,
                    Err(error) => {
                        tracing::warn!(error = %error, "tidal: token request failed");
                        bail!("сервис Tidal недоступен: запрос токена не выполнен");
                    }
                };
                let status = response.status().as_u16();
                let body = response.text().await.unwrap_or_default();
                if !(200..300).contains(&status) {
                    return Err(self.note_token_failure(status, &body));
                }
                serde_json::from_str::<TokenResponse>(&body).map_err(|error| {
                    tracing::warn!(error = %error, "tidal: malformed token answer");
                    anyhow!("Tidal: непонятный ответ токен-эндпоинта")
                })
            })
            .await
    }

    /// One catalogue track by its id, in the recorded shape.
    async fn fetch_track(&self, id: &str) -> anyhow::Result<Track> {
        let token = self.token().await?;
        let url = format!("{}/tracks/{}", self.api_base, id);
        let response = self
            .http
            .get(&url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|error| {
                tracing::warn!(error = %error, "tidal: track request failed");
                anyhow!("сервис Tidal недоступен: запрос трека не выполнен")
            })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            bail!("Tidal: каталог ответил HTTP {status}");
        }
        response.json::<Track>().await.map_err(|error| {
            tracing::warn!(error = %error, "tidal: malformed track answer");
            anyhow!("Tidal: непонятный ответ каталога")
        })
    }
}

/// Maps a recorded track into the core release; `copyright` has no slot in
/// `Release` and is dropped, `year` is absent from the recorded shape.
fn release_from_track(track: &Track) -> Release {
    Release {
        title: track.title.clone(),
        artist: track
            .artists
            .first()
            .map(|artist| artist.name.clone())
            .unwrap_or_default(),
        album: track.album.as_ref().map(|album| album.title.clone()),
        track_no: track.track_no,
        duration_sec: track.duration,
        isrc: track.isrc.clone(),
        year: None,
        source: SourceId::Tidal,
        source_item_id: track.id.to_string(),
    }
}

/// One recorded quality name (a `mediaMetadata` tag or `audioQuality`) to its
/// level; the widest value across both sources wins (D8).
fn level_for_tag(name: &str) -> u8 {
    match name {
        "HIRES_LOSSLESS" | "HI_RES_LOSSLESS" | "HI_RES_MQA" => QUALITY_HI_RES,
        "LOSSLESS" => QUALITY_LOSSLESS,
        "HIGH" => QUALITY_HIGH_AAC,
        _ => QUALITY_AAC,
    }
}

/// Every level the track advertises, from tags and `audioQuality` (D8).
fn levels_of(track: &Track) -> Vec<u8> {
    let mut levels: Vec<u8> = track
        .media_metadata
        .as_ref()
        .map(|meta| meta.tags.iter().map(|tag| level_for_tag(tag)).collect())
        .unwrap_or_default();
    if let Some(audio) = &track.audio_quality {
        levels.push(level_for_tag(audio));
    }
    levels
}

#[derive(Debug, Deserialize)]
struct Artist {
    name: String,
}

#[derive(Debug, Deserialize)]
struct Album {
    title: String,
}

#[derive(Debug, Deserialize)]
struct MediaMetadata {
    #[serde(default)]
    tags: Vec<String>,
}

/// The recorded track answer; `copyright` and other extras are dropped.
#[derive(Debug, Deserialize)]
struct Track {
    id: u64,
    title: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(rename = "trackNumber", default)]
    track_no: Option<u32>,
    #[serde(default)]
    isrc: Option<String>,
    #[serde(default)]
    artists: Vec<Artist>,
    album: Option<Album>,
    #[serde(rename = "audioQuality", default)]
    audio_quality: Option<String>,
    #[serde(rename = "mediaMetadata", default)]
    media_metadata: Option<MediaMetadata>,
}

/// The recorded catalogue search answer: one page of tracks.
#[derive(Debug, Deserialize)]
struct SearchPage {
    #[serde(default)]
    items: Vec<Track>,
}

#[async_trait]
impl Source for TidalSource {
    fn id(&self) -> SourceId {
        SourceId::Tidal
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            metadata_only: false,
            lossless: false,
            needs_auth: true,
        }
    }

    fn auth_state(&self) -> AuthState {
        if self.credentials.client_id.is_empty() || self.credentials.client_secret.is_empty() {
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
        let token = self.token().await?;
        // `reqwest`'s `query` helper needs a feature this build does not
        // enable, so the query string is assembled here.
        let url = format!(
            "{}/search?query={}&types=TRACKS&limit=25",
            self.api_base,
            urlencode(&query)
        );
        let response = self
            .http
            .get(&url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|error| {
                tracing::warn!(error = %error, "tidal: search request failed");
                anyhow!("сервис Tidal недоступен: поиск не выполнен")
            })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            bail!("Tidal: каталог ответил HTTP {status}");
        }
        let page: SearchPage = response.json().await.map_err(|error| {
            tracing::warn!(error = %error, "tidal: malformed search answer");
            anyhow!("Tidal: непонятный ответ каталога")
        })?;
        Ok(page.items.iter().map(release_from_track).collect())
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let mut releases = Vec::new();
        for item in &q.items {
            let QueryItem::Track {
                source: SourceId::Tidal,
                id,
            } = item
            else {
                continue;
            };
            let track = self.fetch_track(id).await?;
            releases.push(release_from_track(&track));
        }
        Ok(releases)
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        let track = self.fetch_track(&release.source_item_id).await?;
        let levels = levels_of(&track);
        let Some(level) = pick_level(&levels, self.has_hifi) else {
            return Ok(Vec::new());
        };
        if let Some(note) = detail_for_track(&levels, self.has_hifi) {
            tracing::info!(track = %track.id, note = %note, "tidal: serving a downgraded tier");
        }
        Ok(vec![Candidate {
            source: SourceId::Tidal,
            release: release.clone(),
            quality: quality_for_level(level, self.has_hifi),
            // Tidal does not advertise a size before the transfer.
            size_bytes: None,
            locator: Locator::Tidal {
                track_id: track.id.to_string(),
                quality: level,
            },
        }])
    }

    async fn download(
        &self,
        _candidate: &Candidate,
        _dest: &Path,
        _sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        // Streaming download has no task in this stage (D2).
        bail!("Tidal: скачивание треков не поддерживается")
    }
}
