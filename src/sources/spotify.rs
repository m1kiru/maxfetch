//! Spotify as a metadata source: JSON mapping and the HTTP seam.
//!
//! The pure mappers take the JSON that the Spotify Web API returns, so they are
//! testable without a network. `SpotifyApi` is the one seam the real client and
//! the unconfigured stub share. [`SpotifySource`] is catalogue-only: it lists no
//! candidates and refuses to download. Playlists are readable only in
//! [`SpotifyMode::User`], where [`SpotifySource::fetch_playlist`] pages through
//! `GET /v1/playlists/{id}/items` with the user's access token.

use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::anyhow;
use async_trait::async_trait;
use rspotify::clients::BaseClient as _;
use rspotify::model::{AlbumId, PlaylistId, SearchType, TrackId};

use crate::config::SpotifyCredentials;
use crate::fetch::ProgressSink;
use crate::matching::{GroupKind, ReleaseGroup, match_key};
use crate::model::{Candidate, Release, SourceId};
use crate::sources::{AuthState, Capabilities, Query, QueryItem, Source, SourceStatus};

/// The one seam between the source and Spotify: one object-safe trait, two
/// implementations.
pub trait SpotifyApi: Send + Sync + std::fmt::Debug {
    fn search_tracks(&self, query: &str) -> anyhow::Result<Vec<serde_json::Value>>;
    fn track(&self, id: &str) -> anyhow::Result<serde_json::Value>;
    fn album(&self, id: &str) -> anyhow::Result<Vec<serde_json::Value>>;
    fn playlist_items(&self, id: &str) -> anyhow::Result<Vec<serde_json::Value>>;
}

/// The one string shared by the token parser, the log line and the UI wording.
pub const SPOTIFY_KEYS_REJECTED: &str = "ключи Spotify отклонены";

/// Which Spotify mode the source is in: the catalogue or a user token.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpotifyMode {
    ClientCredentials,
    User,
}

/// The one wording for "the refresh token is dead, log in again".
pub const REAUTH_MESSAGE: &str = "нужна повторная авторизация";

/// The production API host; tests point the reader elsewhere.
const API_BASE: &str = "https://api.spotify.com";

/// The playlist page size, and the hard cap on pages read in one call.
const PLAYLIST_PAGE_SIZE: usize = 100;
const PLAYLIST_MAX_PAGES: usize = 100;

/// The playlist read timeout: a page must never hang a search.
const PLAYLIST_TIMEOUT_SEC: u64 = 10;

/// One entry of a Spotify playlist, mapped from the Web API JSON.
#[derive(Clone, Debug, PartialEq)]
pub struct PlaylistItem {
    pub track_id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
}

/// The `accounts.spotify.com/api/token` response body.
#[derive(Debug, serde::Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub expires_in: u32,
    #[serde(default)]
    pub refresh_token: Option<String>,
}

/// A refreshed token: the rotated credentials plus the bearer they unlock.
///
/// The access token is only valid for an hour, so it lives beside the
/// credentials rather than inside them: `credentials.toml` never stores it.
#[derive(Clone, Debug)]
pub struct RefreshedToken {
    pub creds: SpotifyCredentials,
    pub access_token: String,
}

/// The pure refresh: rotates `refresh_token` when the response carries one.
///
/// `exchange` receives the endpoint and the already encoded form body, so the
/// network stays outside this function and a test can answer it directly.
pub fn apply_refresh(
    base_url: &str,
    creds: &SpotifyCredentials,
    exchange: impl FnOnce(&str, &str) -> anyhow::Result<TokenResponse>,
) -> anyhow::Result<RefreshedToken> {
    let body = crate::oauth::form_body(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", creds.refresh_token.as_str()),
        ("client_id", creds.client_id.as_str()),
        ("client_secret", creds.client_secret.as_str()),
    ]);
    let response = exchange(base_url, &body)?;
    let rotated = response
        .refresh_token
        .filter(|token| !token.is_empty())
        .unwrap_or_else(|| creds.refresh_token.clone());
    Ok(RefreshedToken {
        creds: SpotifyCredentials {
            refresh_token: rotated,
            ..creds.clone()
        },
        access_token: response.access_token,
    })
}

/// The ISRC of a track, from `external_ids.isrc`; an empty value is no value.
pub fn isrc(track: &serde_json::Value) -> Option<String> {
    track
        .get("external_ids")?
        .get("isrc")?
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// The duration in seconds, keeping the fraction that Spotify reports.
pub fn duration_sec(track: &serde_json::Value) -> Option<f64> {
    Some(track.get("duration_ms")?.as_f64()? / 1000.0)
}

/// Maps one track object to a [`Release`].
///
/// `source_item_id` is passed in rather than read from `id`: the id is only
/// validated, because a local or unavailable track has none and cannot be
/// downloaded. Nothing is invented: a missing album, track number or year stays
/// `None`.
pub fn release_from_track(
    track: &serde_json::Value,
    source_item_id: &str,
) -> anyhow::Result<Release> {
    let title = track
        .get("name")
        .and_then(|value| value.as_str())
        .ok_or_else(|| anyhow!("у трека Spotify нет поля name"))?;

    if track.get("id").and_then(|value| value.as_str()).is_none() {
        anyhow::bail!("у трека Spotify нет поля id: такой трек нельзя скачать");
    }

    let artist = track
        .get("artists")
        .and_then(|value| value.as_array())
        .and_then(|artists| artists.first())
        .and_then(|artist| artist.get("name"))
        .and_then(|value| value.as_str())
        .ok_or_else(|| anyhow!("у трека Spotify нет артиста (artists[0].name)"))?;

    let album = track
        .get("album")
        .and_then(|value| value.get("name"))
        .and_then(|value| value.as_str())
        .map(str::to_string);

    let track_no = track
        .get("track_number")
        .and_then(|value| value.as_u64())
        .and_then(|number| u32::try_from(number).ok());

    Ok(Release {
        title: title.to_string(),
        artist: artist.to_string(),
        album,
        track_no,
        duration_sec: duration_sec(track),
        isrc: isrc(track),
        year: year(track),
        source: SourceId::Spotify,
        source_item_id: source_item_id.to_string(),
    })
}

/// The release year, from the first four characters of `album.release_date`.
///
/// An absent, short, non-ASCII or non-numeric date yields `None`; the current
/// year is never substituted.
fn year(track: &serde_json::Value) -> Option<i32> {
    let date = track.get("album")?.get("release_date")?.as_str()?;
    date.get(..4)?.parse().ok()
}

/// Reads the `client_credentials` response body.
///
/// An `error` member is checked first, so a body such as
/// `{"error": "invalid_client"}` is never mistaken for a successful login, even
/// under HTTP 200.
pub fn parse_token_response(body: &serde_json::Value) -> anyhow::Result<String> {
    if body.get("error").is_some() {
        return Err(anyhow!("{SPOTIFY_KEYS_REJECTED}"));
    }

    match body.get("access_token").and_then(|value| value.as_str()) {
        Some(token) if !token.is_empty() => Ok(token.to_string()),
        _ => Err(anyhow!("в ответе Spotify нет поля access_token")),
    }
}

/// Errors on every call; used when no credentials are configured.
#[derive(Clone, Debug)]
pub struct UnconfiguredApi;

impl SpotifyApi for UnconfiguredApi {
    fn search_tracks(&self, _query: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        anyhow::bail!("Spotify не настроен: нет client_id/client_secret")
    }

    fn track(&self, _id: &str) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("Spotify не настроен: нет client_id/client_secret")
    }

    fn album(&self, _id: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        anyhow::bail!("Spotify не настроен: нет client_id/client_secret")
    }

    fn playlist_items(&self, _id: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        anyhow::bail!("Spotify не настроен: нет client_id/client_secret")
    }
}

/// The refresh seam: given the credentials, return the rotated pair and the
/// bearer they unlock.
///
/// Synchronous by design (the production hook bridges its HTTP call itself),
/// so the source never holds a lock across an `await`.
pub type RefreshHook = dyn Fn(&SpotifyCredentials) -> anyhow::Result<RefreshedToken> + Send + Sync;

/// Spotify as a metadata-only catalogue; see [`Source`] for its behaviour.
#[derive(Clone)]
pub struct SpotifySource {
    api: Arc<dyn SpotifyApi>,
    creds: Arc<Mutex<SpotifyCredentials>>,
    reauth: Arc<Mutex<Option<String>>>,
    refresh_hook: Option<Arc<RefreshHook>>,
    api_base: String,
    access_token: Arc<Mutex<String>>,
    http: reqwest::Client,
}

/// Locks a mutex, recovering the data when a previous holder panicked.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Masks `client_secret` so a logged or formatted source never leaks it.
impl std::fmt::Debug for SpotifySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let creds = lock(&self.creds);
        f.debug_struct("SpotifySource")
            .field("api", &self.api)
            .field("client_id", &creds.client_id)
            .field("client_secret", &"***")
            .field(
                "refresh_token",
                &if creds.refresh_token.is_empty() {
                    "<none>"
                } else {
                    "***"
                },
            )
            .field("reauth", &*lock(&self.reauth))
            .field(
                "refresh_hook",
                &match self.refresh_hook {
                    Some(_) => "Some(..)",
                    None => "None",
                },
            )
            .field("api_base", &self.api_base)
            .field(
                "access_token",
                &if lock(&self.access_token).is_empty() {
                    "<none>"
                } else {
                    "***"
                },
            )
            .finish()
    }
}

impl SpotifySource {
    pub fn new(
        api: Arc<dyn SpotifyApi>,
        client_id: String,
        client_secret: String,
    ) -> SpotifySource {
        SpotifySource {
            api,
            creds: Arc::new(Mutex::new(SpotifyCredentials {
                client_id,
                client_secret,
                refresh_token: String::new(),
            })),
            reauth: Arc::new(Mutex::new(None)),
            refresh_hook: None,
            api_base: API_BASE.to_string(),
            access_token: Arc::new(Mutex::new(String::new())),
            http: playlist_client(),
        }
    }

    /// Builds the source from a credentials section; picks the API like `registry` does.
    pub fn with_credentials(creds: SpotifyCredentials) -> SpotifySource {
        SpotifySource {
            api: api_for(&creds),
            creds: Arc::new(Mutex::new(creds)),
            reauth: Arc::new(Mutex::new(None)),
            refresh_hook: Some(Arc::new(http_refresh_hook)),
            api_base: API_BASE.to_string(),
            access_token: Arc::new(Mutex::new(String::new())),
            http: playlist_client(),
        }
    }

    /// The test seam: the refresh is whatever `hook` says it is.
    pub fn with_refresh_hook(creds: SpotifyCredentials, hook: Box<RefreshHook>) -> SpotifySource {
        SpotifySource {
            api: api_for(&creds),
            creds: Arc::new(Mutex::new(creds)),
            reauth: Arc::new(Mutex::new(None)),
            refresh_hook: Some(Arc::from(hook)),
            api_base: API_BASE.to_string(),
            access_token: Arc::new(Mutex::new(String::new())),
            http: playlist_client(),
        }
    }

    /// The test constructor: a fixed base URL and a pre-issued token.
    pub fn with_api_base(
        creds: SpotifyCredentials,
        base: String,
        access_token: &str,
    ) -> SpotifySource {
        SpotifySource {
            api: api_for(&creds),
            creds: Arc::new(Mutex::new(creds)),
            reauth: Arc::new(Mutex::new(None)),
            refresh_hook: Some(Arc::new(http_refresh_hook)),
            api_base: base,
            access_token: Arc::new(Mutex::new(access_token.to_string())),
            http: playlist_client(),
        }
    }

    /// The test constructor: a fixed base URL, a pre-issued token and a hook.
    pub fn with_api_base_and_hook(
        creds: SpotifyCredentials,
        api_base: &str,
        access_token: &str,
        hook: Box<RefreshHook>,
    ) -> SpotifySource {
        SpotifySource {
            api: api_for(&creds),
            creds: Arc::new(Mutex::new(creds)),
            reauth: Arc::new(Mutex::new(None)),
            refresh_hook: Some(Arc::from(hook)),
            api_base: api_base.to_string(),
            access_token: Arc::new(Mutex::new(access_token.to_string())),
            http: playlist_client(),
        }
    }

    /// `User` only while a refresh token is present and not revoked.
    pub fn mode(&self) -> SpotifyMode {
        let creds = lock(&self.creds);
        let reauth = lock(&self.reauth);
        if !creds.refresh_token.is_empty() && reauth.is_none() {
            SpotifyMode::User
        } else {
            SpotifyMode::ClientCredentials
        }
    }

    /// Runs the hook once; only `invalid_grant` counts as a revocation.
    ///
    /// The bearer from a successful refresh replaces the one in memory, so the
    /// retry after a `401` carries the new token rather than the stale one.
    pub async fn refresh_user_token(&self) -> anyhow::Result<SpotifyMode> {
        let snapshot = lock(&self.creds).clone();
        if snapshot.refresh_token.is_empty() {
            return Ok(SpotifyMode::ClientCredentials);
        }
        let Some(hook) = self.refresh_hook.clone() else {
            anyhow::bail!("у источника Spotify нет обработчика обновления токена");
        };

        match hook(&snapshot) {
            Ok(refreshed) => {
                *lock(&self.creds) = refreshed.creds;
                *lock(&self.access_token) = refreshed.access_token;
                *lock(&self.reauth) = None;
                Ok(SpotifyMode::User)
            }
            Err(error) if error.to_string().contains("invalid_grant") => {
                *lock(&self.reauth) = Some(REAUTH_MESSAGE.to_string());
                Ok(SpotifyMode::ClientCredentials)
            }
            Err(error) => Err(error),
        }
    }

    /// The "log in again" line, once a refresh has been refused.
    pub fn reauth_hint(&self) -> Option<String> {
        lock(&self.reauth).clone()
    }

    /// Parses the `items` of a `GET /v1/playlists/{id}/items` page.
    ///
    /// Both wrapper shapes are accepted (`items[].item` and `items[].track`),
    /// because the Web API renamed the field. Nothing is invented: an entry
    /// without a track, an id or a name is dropped, and a root without `items`
    /// is an error rather than an empty playlist.
    pub fn parse_playlist_items(json: &str) -> anyhow::Result<Vec<PlaylistItem>> {
        let root: serde_json::Value = serde_json::from_str(json)
            .map_err(|error| anyhow!("Spotify: страница плейлиста не разобрана: {error}"))?;
        let entries = root
            .get("items")
            .and_then(|value| value.as_array())
            .ok_or_else(|| anyhow!("Spotify: в ответе плейлиста нет поля items"))?;
        Ok(entries.iter().filter_map(playlist_item).collect())
    }

    /// Reads every page of the playlist; needs a user token.
    pub async fn fetch_playlist(&self, playlist_id: &str) -> anyhow::Result<Vec<PlaylistItem>> {
        if self.mode() != SpotifyMode::User {
            anyhow::bail!("{REAUTH_MESSAGE}: плейлисты Spotify требуют авторизации");
        }
        if lock(&self.access_token).is_empty() {
            // A token lives for an hour and is never written to disk, so a
            // fresh process starts without one: refresh once instead of asking
            // the user to log in again.
            if self.refresh_hook.is_none() {
                anyhow::bail!("Spotify: нет access_token Spotify: выполните вход заново");
            }
            if self.refresh_user_token().await? != SpotifyMode::User {
                anyhow::bail!("{REAUTH_MESSAGE}: плейлисты Spotify требуют авторизации");
            }
            if lock(&self.access_token).is_empty() {
                anyhow::bail!("Spotify: нет access_token Spotify: выполните вход заново");
            }
        }

        let mut items = Vec::new();
        let mut offset = 0;
        for _ in 0..PLAYLIST_MAX_PAGES {
            let url = format!(
                "{}/v1/playlists/{playlist_id}/items?limit={PLAYLIST_PAGE_SIZE}&offset={offset}",
                self.api_base.trim_end_matches('/')
            );
            let page = self.playlist_page(&url).await?;
            let entries = page
                .get("items")
                .and_then(|value| value.as_array())
                .ok_or_else(|| anyhow!("Spotify: в ответе плейлиста нет поля items"))?;

            let received = entries.len();
            let next = page.get("next").is_some_and(|value| !value.is_null());
            items.extend(entries.iter().filter_map(playlist_item));
            if received < PLAYLIST_PAGE_SIZE || !next {
                break;
            }
            offset += PLAYLIST_PAGE_SIZE;
        }
        Ok(items)
    }

    /// One [`Release`] per readable item; `track_no` and `year` stay `None`.
    pub async fn playlist_releases(&self, playlist_id: &str) -> anyhow::Result<Vec<Release>> {
        Ok(self
            .fetch_playlist(playlist_id)
            .await?
            .into_iter()
            .map(release_from_playlist_item)
            .collect())
    }

    /// GETs one playlist page; refreshes the token once on a 401.
    async fn playlist_page(&self, url: &str) -> anyhow::Result<serde_json::Value> {
        let (mut status, mut body) = self.playlist_response(url).await?;
        if status == 401 {
            if self.refresh_user_token().await? != SpotifyMode::User {
                anyhow::bail!("Spotify: {REAUTH_MESSAGE}: плейлисты Spotify требуют авторизации");
            }
            (status, body) = self.playlist_response(url).await?;
            if status == 401 {
                anyhow::bail!("Spotify: {REAUTH_MESSAGE}: токен плейлиста отклонён");
            }
        }
        if !(200..300).contains(&status) {
            anyhow::bail!("Spotify: плейлист вернул статус {status}");
        }
        serde_json::from_str(&body)
            .map_err(|error| anyhow!("Spotify: страница плейлиста не разобрана: {error}"))
    }

    /// One GET with the current bearer token: the status and the raw body.
    async fn playlist_response(&self, url: &str) -> anyhow::Result<(u16, String)> {
        let token = lock(&self.access_token).clone();
        let response = self
            .http
            .get(url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|error| anyhow!("Spotify: запрос плейлиста не удался: {error}"))?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|error| anyhow!("Spotify: ответ плейлиста не прочитан: {error}"))?;
        Ok((status, body))
    }

    /// Maps the JSON records that carry an id, dropping the rest with a log.
    fn releases_from(records: &[serde_json::Value]) -> Vec<Release> {
        records
            .iter()
            .filter_map(|record| {
                let Some(id) = record["id"].as_str() else {
                    tracing::warn!("spotify: dropping a record without an id");
                    return None;
                };
                match release_from_track(record, id) {
                    Ok(release) => Some(release),
                    Err(error) => {
                        tracing::warn!(id = %id, error = %error, "spotify: dropping an unmappable record");
                        None
                    }
                }
            })
            .collect()
    }

    /// One [`ReleaseGroup`] per distinct album named by the hits, in hit order.
    ///
    /// The container is a real group, not a track: `source_item_id` is the album
    /// id from the hit's `album.id`, which is what `QueryItem::Album` later
    /// resolves. A hit whose album has no id or no name is skipped with a log
    /// rather than guessed at, and an album seen twice is listed once.
    fn albums_from(records: &[serde_json::Value]) -> Vec<ReleaseGroup> {
        let mut seen: Vec<String> = Vec::new();
        let mut groups = Vec::new();
        for record in records {
            let album = record.get("album").filter(|value| !value.is_null());
            let Some(album) = album else { continue };
            let Some(id) = album.get("id").and_then(|value| value.as_str()) else {
                continue;
            };
            let Some(name) = album.get("name").and_then(|value| value.as_str()) else {
                continue;
            };
            if seen.iter().any(|known| known == id) {
                continue;
            }
            seen.push(id.to_string());
            let artist = album
                .get("artists")
                .and_then(|value| value.as_array())
                .and_then(|artists| artists.first())
                .and_then(|artist| artist.get("name"))
                .and_then(|value| value.as_str())
                .or_else(|| {
                    record
                        .get("artists")
                        .and_then(|value| value.as_array())
                        .and_then(|artists| artists.first())
                        .and_then(|artist| artist.get("name"))
                        .and_then(|value| value.as_str())
                });
            let Some(artist) = artist else {
                tracing::warn!(album = %id, "spotify: dropping an album container without an artist");
                continue;
            };
            groups.push(ReleaseGroup::container(
                GroupKind::Album,
                Release {
                    title: name.to_string(),
                    artist: artist.to_string(),
                    album: Some(name.to_string()),
                    track_no: None,
                    duration_sec: None,
                    isrc: None,
                    year: album_year(album),
                    source: SourceId::Spotify,
                    source_item_id: id.to_string(),
                },
            ));
        }
        groups
    }

    /// The tracks of a search, plus one container group per album the hits name.
    ///
    /// A hit carries its album's `name`, `release_date` and (when Spotify sends
    /// it) the album object with an `id`. That is enough to show "this whole
    /// album is here" without a second request: the container carries the album
    /// id, and its tracks are resolved only when the user expands it. The
    /// plain track list is unchanged, so nothing that relied on `search` moves.
    pub fn search_groups(&self, q: &Query) -> anyhow::Result<Vec<ReleaseGroup>> {
        let hits = search_records(&self.api, q)?;
        let mut groups: Vec<ReleaseGroup> = Self::releases_from(&hits)
            .into_iter()
            .map(|release| ReleaseGroup {
                members: vec![release.clone()],
                primary: release,
                sources: vec![SourceId::Spotify],
                kind: GroupKind::Release,
            })
            .collect();
        groups.extend(Self::albums_from(&hits));
        Ok(groups)
    }
}

/// The raw records of a text search; an empty query is turned away first.
fn search_records(api: &Arc<dyn SpotifyApi>, q: &Query) -> anyhow::Result<Vec<serde_json::Value>> {
    let query = q
        .text
        .as_deref()
        .or(q.url.as_deref())
        .unwrap_or_default()
        .trim();
    if query.is_empty() {
        anyhow::bail!("пустой поисковый запрос");
    }
    api.search_tracks(query)
}

/// The album year from `album.release_date`, read the same way as a track's.
fn album_year(album: &serde_json::Value) -> Option<i32> {
    let date = album.get("release_date")?.as_str()?;
    date.get(..4)?.parse().ok()
}

/// Picks the API the way the registry does: a full key pair or the stub.
fn api_for(creds: &SpotifyCredentials) -> Arc<dyn SpotifyApi> {
    if creds.client_id.is_empty() || creds.client_secret.is_empty() {
        Arc::new(UnconfiguredApi)
    } else {
        Arc::new(RspotifyApi::new(
            creds.client_id.clone(),
            creds.client_secret.clone(),
        ))
    }
}

/// The HTTP client for playlist pages; a failed build keeps a plain client.
fn playlist_client() -> reqwest::Client {
    crate::fetch::http_client(PLAYLIST_TIMEOUT_SEC).unwrap_or_else(|error| {
        tracing::warn!(error = %error, "spotify: playlist client fell back to defaults");
        reqwest::Client::new()
    })
}

/// Maps one playlist entry, accepting both wrapper shapes the API uses.
///
/// A `null` track (the API does that for local files and deleted tracks), a
/// missing id or a missing name drops the entry instead of inventing one.
fn playlist_item(entry: &serde_json::Value) -> Option<PlaylistItem> {
    let track = entry.get("item").or_else(|| entry.get("track"))?;
    if track.is_null() {
        return None;
    }
    let track_id = track
        .get("id")
        .and_then(|value| value.as_str())?
        .to_string();
    let title = track
        .get("name")
        .and_then(|value| value.as_str())?
        .to_string();

    let artist = track
        .get("artists")
        .and_then(|value| value.as_array())
        .and_then(|artists| artists.first())
        .and_then(|artist| artist.get("name"))
        .and_then(|value| value.as_str())
        .unwrap_or("Unknown")
        .to_string();

    Some(PlaylistItem {
        track_id,
        title,
        artist,
        album: track
            .get("album")
            .and_then(|value| value.get("name"))
            .and_then(|value| value.as_str())
            .map(str::to_string),
        duration_ms: track.get("duration_ms").and_then(|value| value.as_u64()),
        isrc: isrc(track),
    })
}

/// Turns one playlist entry into a [`Release`].
///
/// `year` stays `None`: a playlist page carries no `album.release_date`, and a
/// guessed year would poison the match keys downstream.
fn release_from_playlist_item(item: PlaylistItem) -> Release {
    Release {
        title: item.title,
        artist: item.artist,
        album: item.album,
        track_no: None,
        duration_sec: item.duration_ms.map(|ms| ms as f64 / 1000.0),
        isrc: item.isrc,
        year: None,
        source: SourceId::Spotify,
        source_item_id: item.track_id,
    }
}

/// POSTs the refresh form and parses [`TokenResponse`]; blocking by design.
///
/// The hook is synchronous, so the HTTP call is bridged through
/// `block_in_place` exactly like [`RspotifyApi::block`], which keeps the
/// multi-thread runtime requirement in one place. The response body is part of
/// the error, so an `invalid_grant` stays recognisable upstream.
fn http_refresh_hook(creds: &SpotifyCredentials) -> anyhow::Result<RefreshedToken> {
    apply_refresh(crate::auth::SPOTIFY_TOKEN_ENDPOINT, creds, |url, body| {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let client = crate::fetch::http_client(crate::auth::TOKEN_TIMEOUT_SEC)?;
                let response = client
                    .post(url)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(body.to_string())
                    .send()
                    .await?;
                let status = response.status();
                let text = response.text().await?;
                if !status.is_success() {
                    anyhow::bail!("{status} {text}");
                }
                Ok(serde_json::from_str::<TokenResponse>(&text)?)
            })
        })
    })
}

/// The one wording for "Spotify playlists need user auth, which stage 2 brings".
pub fn playlist_requires_auth_message() -> &'static str {
    "нужна авторизация Spotify, она появится на этапе 2"
}

/// Lets a Spotify description override a worse description of the same release.
///
/// Adoption needs equal ISRCs, or no ISRC on either side plus an equal
/// [`match_key`]. The return value reports that the condition held, not that
/// bytes changed.
pub fn adopt_reference(target: &mut Release, reference: &Release) -> bool {
    let accepted = match (&target.isrc, &reference.isrc) {
        (Some(left), Some(right)) => left == right,
        (None, None) => match_key(target) == match_key(reference),
        _ => false,
    };
    if !accepted {
        return false;
    }
    target.title = reference.title.clone();
    target.artist = reference.artist.clone();
    target.album = reference.album.clone();
    target.isrc = reference.isrc.clone();
    true
}

#[async_trait]
impl Source for SpotifySource {
    fn id(&self) -> SourceId {
        SourceId::Spotify
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: false,
            metadata_only: true,
            lossless: false,
            needs_auth: true,
        }
    }

    fn auth_state(&self) -> AuthState {
        // Hybrid semantics: the client pair is self-sufficient for search and
        // metadata, so it alone means `Ok`. A revoked user token only counts as
        // `Expired` when nothing else can answer.
        let creds = lock(&self.creds);
        let reauth = lock(&self.reauth);
        if !creds.client_id.is_empty() && !creds.client_secret.is_empty() {
            AuthState::Ok
        } else if reauth.is_some() {
            AuthState::Expired
        } else if creds.refresh_token.is_empty() {
            AuthState::Missing
        } else {
            AuthState::Ok
        }
    }

    /// Says what Spotify can do here: the whole catalogue needs the client
    /// pair, and a refused user token costs the playlists alone.
    fn status(&self) -> SourceStatus {
        let auth = self.auth_state();
        let detail = if self.reauth_hint().is_some() {
            Some(REAUTH_MESSAGE.to_string())
        } else if auth == AuthState::Missing {
            Some("нет авторизации: только поиск и метаданные".to_string())
        } else {
            None
        };
        SourceStatus {
            id: SourceId::Spotify,
            capabilities: self.capabilities(),
            auth,
            detail,
        }
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let hits = search_records(&self.api, q)?;
        Ok(Self::releases_from(&hits))
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        // Turned away before the API is touched: playlists need a user token.
        if self.mode() != SpotifyMode::User {
            for item in &q.items {
                if let QueryItem::Playlist {
                    source: SourceId::Spotify,
                    ..
                } = item
                {
                    return Err(anyhow!("{}", playlist_requires_auth_message()));
                }
            }
        }

        let mut releases = Vec::new();
        for item in &q.items {
            match item {
                QueryItem::Track {
                    source: SourceId::Spotify,
                    id,
                } => {
                    let track = self.api.track(id)?;
                    releases.push(release_from_track(&track, id)?);
                }
                QueryItem::Album {
                    source: SourceId::Spotify,
                    id,
                } => {
                    let tracks = self.api.album(id)?;
                    releases.extend(Self::releases_from(&tracks));
                }
                QueryItem::Playlist {
                    source: SourceId::Spotify,
                    id,
                } => releases.extend(self.playlist_releases(id).await?),
                _ => {}
            }
        }
        Ok(releases)
    }

    async fn candidates(&self, _release: &Release) -> anyhow::Result<Vec<Candidate>> {
        Ok(Vec::new())
    }

    async fn download(
        &self,
        _candidate: &Candidate,
        _dest: &Path,
        _sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        anyhow::bail!("Spotify не отдаёт аудио: источник только для метаданных")
    }
}

/// Real client over `rspotify` with the `client_credentials` flow.
#[derive(Clone)]
pub struct RspotifyApi {
    client: rspotify::ClientCredsSpotify,
}

/// Prints the client id but never the secret held inside `rspotify`.
///
/// `ClientCredsSpotify` derives `Debug` and prints `Credentials { secret: … }`,
/// so the derived output would leak the secret through any log line.
impl std::fmt::Debug for RspotifyApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RspotifyApi")
            .field("client_id", &self.client.creds.id)
            .field("client_secret", &"***")
            .finish_non_exhaustive()
    }
}

impl RspotifyApi {
    pub fn new(client_id: String, client_secret: String) -> RspotifyApi {
        RspotifyApi {
            client: rspotify::ClientCredsSpotify::new(rspotify::Credentials::new(
                &client_id,
                &client_secret,
            )),
        }
    }

    /// Bridges the synchronous seam onto `rspotify`'s async client.
    ///
    /// `block_in_place` keeps the runtime from panicking, but it requires a
    /// multi-thread runtime, the same requirement `SoulseekSource` and
    /// `YoutubeSource` already carry.
    fn block<F: Future>(&self, future: F) -> F::Output {
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(future))
    }

    /// Makes sure the shared token slot is filled; `rspotify` keeps the token
    /// itself, so there is no second copy here.
    async fn ensure_token(&self) -> anyhow::Result<()> {
        let cached = match self.client.get_token().lock().await {
            Ok(slot) => slot.is_some(),
            Err(_) => false,
        };
        if cached {
            return Ok(());
        }
        self.request_token().await
    }

    /// Requests a fresh token, mapping a rejected exchange to the shared
    /// message so bad keys always read the same way.
    async fn request_token(&self) -> anyhow::Result<()> {
        match self.client.request_token().await {
            Ok(()) => Ok(()),
            Err(error) => Err(self.token_error(error)),
        }
    }

    /// Turns a token-exchange failure into a readable error.
    ///
    /// `rspotify` hands over the response, not its body, and the body can only
    /// be read asynchronously, hence the `&self` helper over [`Self::block`].
    fn token_error(&self, error: rspotify::ClientError) -> anyhow::Error {
        let detail = error.to_string();

        let rspotify::ClientError::Http(http) = error else {
            return anyhow!("{detail}");
        };
        let rspotify::http::HttpError::StatusCode(response) = *http else {
            return anyhow!("{detail}");
        };

        let Ok(text) = self.block(async { response.text().await }) else {
            return anyhow!("{detail}");
        };
        let Ok(body) = serde_json::from_str::<serde_json::Value>(&text) else {
            return anyhow!("{detail}");
        };

        match parse_token_response(&body) {
            Err(error) => error,
            Ok(_) => anyhow!("{detail}"),
        }
    }

    /// Runs one API call, retrying it once if the token has expired.
    ///
    /// `rspotify` refreshes on its own schedule but not on a 401, so exactly one
    /// retry after a fresh token is the whole policy.
    fn with_retry<T, F, Fut>(&self, call: F) -> anyhow::Result<T>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = rspotify::ClientResult<T>>,
    {
        self.block(async {
            self.ensure_token().await?;

            match call().await {
                Ok(value) => Ok(value),
                Err(error) if is_unauthorized(&error) => {
                    self.request_token().await?;
                    call().await.map_err(api_error)
                }
                Err(error) => Err(api_error(error)),
            }
        })
    }
}

impl SpotifyApi for RspotifyApi {
    fn search_tracks(&self, query: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        let result = self.with_retry(|| {
            self.client.search_multiple(
                query,
                [SearchType::Track, SearchType::Album, SearchType::Artist],
                None,
                None,
                Some(10),
                None,
            )
        })?;

        match result.tracks {
            Some(page) => values(page.items),
            None => Ok(Vec::new()),
        }
    }

    fn track(&self, id: &str) -> anyhow::Result<serde_json::Value> {
        let track_id =
            TrackId::from_id(id).map_err(|error| anyhow!("неверный id трека Spotify: {error}"))?;
        let track = self.with_retry(|| self.client.track(track_id.clone(), None))?;
        Ok(serde_json::to_value(track)?)
    }

    fn album(&self, id: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        let album_id = AlbumId::from_id(id)
            .map_err(|error| anyhow!("неверный id альбома Spotify: {error}"))?;
        let album = self.with_retry(|| self.client.album(album_id.clone(), None))?;
        values(album.tracks.items)
    }

    fn playlist_items(&self, id: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        let playlist_id = PlaylistId::from_id(id)
            .map_err(|error| anyhow!("неверный id плейлиста Spotify: {error}"))?;
        let page = self.with_retry(|| {
            self.client
                .playlist_items_manual(playlist_id.clone(), None, None, Some(50), Some(0))
        })?;
        values(page.items)
    }
}

/// Serialises model objects back to the JSON the mappers understand.
fn values<T: serde::Serialize>(items: Vec<T>) -> anyhow::Result<Vec<serde_json::Value>> {
    items
        .into_iter()
        .map(|item| serde_json::to_value(item).map_err(anyhow::Error::from))
        .collect()
}

/// Whether the request failed because the token is no longer accepted.
fn is_unauthorized(error: &rspotify::ClientError) -> bool {
    match error {
        rspotify::ClientError::Http(http) => match http.as_ref() {
            rspotify::http::HttpError::StatusCode(response) => response.status().as_u16() == 401,
            _ => false,
        },
        _ => false,
    }
}

/// Wraps a failed API call with a user-facing message.
fn api_error(error: rspotify::ClientError) -> anyhow::Error {
    if let rspotify::ClientError::Http(http) = &error
        && let rspotify::http::HttpError::StatusCode(response) = http.as_ref()
    {
        return anyhow!("Spotify: HTTP {}", response.status().as_u16());
    }
    anyhow!("запрос к Spotify не удался: {error}")
}
