//! Deezer catalogue source: the public `api.deezer.com` reads and the `arl`
//! auth-state machine.
//!
//! Catalogue calls go through the `deezer-client` crate; the encrypted-track
//! fetch, `impl Source` and `download` arrive with the decryption task. This
//! module never performs I/O in the constructor and keeps no client field:
//! each catalogue call builds an anonymous client of its own (D9).

use anyhow::{anyhow, bail};
use deezer_client::{DeezerClient, DeezerError, Track};

use crate::config::DeezerCredentials;
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::sources::{AuthState, Capabilities, Query, QueryItem};

/// Whether an answer from Deezer counts as a rejected `arl`.
///
/// True for HTTP 403, for a body carrying `"code":4` once whitespace is
/// stripped, or for the literal `Invalid CSRF token`.
pub fn is_arl_rejected(status: u16, body: &str) -> bool {
    // Whitespace stripping only serves the `"code":4` probe (JSON may space
    // it out); the CSRF literal is matched against the original body so its
    // own spaces survive.
    let compact: String = body.split_whitespace().collect();
    status == 403 || compact.contains(r#""code":4"#) || body.contains("Invalid CSRF token")
}

/// The fixed MP3 128 shape: what Deezer serves without a HiFi subscription.
pub fn mp3_128_quality() -> Quality {
    Quality {
        lossless: false,
        container: Container::Mp3,
        bit_depth: None,
        sample_rate: Some(44100),
        bitrate_kbps: Some(128),
    }
}

/// The Deezer tier for the account: fixed MP3 128 without a HiFi
/// subscription, CD FLAC with one (plan: the API states no bitrate itself).
pub fn quality_for_tier(hifi: bool) -> Quality {
    if hifi {
        Quality {
            lossless: true,
            container: Container::Flac,
            bit_depth: Some(16),
            sample_rate: Some(44100),
            bitrate_kbps: None,
        }
    } else {
        mp3_128_quality()
    }
}

/// The Russian downgrade note for `SourceStatus::detail`, or `None` when
/// the tier was not downgraded.
pub fn detail_for_tier(hifi: bool) -> Option<String> {
    if hifi {
        None
    } else {
        Some("подписка HiFi не активна, отдано MP3 128".to_string())
    }
}

/// The Deezer source: catalogue reads plus the `arl` state machine.
///
/// Deliberately not a `Source` yet — the trait requires `download`, and
/// Deezer's download only becomes meaningful with the decryption path.
pub struct DeezerSource {
    credentials: DeezerCredentials,
    has_hifi: bool,
    state: std::sync::Mutex<AuthState>,
}

/// Prints neither the `arl` cookie nor the key-derivation secret (D6); only
/// their presence is visible.
impl std::fmt::Debug for DeezerSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let arl: &str = if self.credentials.arl.is_empty() {
            "(missing)"
        } else {
            "***"
        };
        let secret: &str = if self.credentials.secret.is_some() {
            "***"
        } else {
            "(missing)"
        };
        f.debug_struct("DeezerSource")
            .field("arl", &arl)
            .field("secret", &secret)
            .field("has_hifi", &self.has_hifi)
            .field("state", &self.state)
            .finish()
    }
}

impl DeezerSource {
    /// Builds the source without any I/O: an empty `arl` starts `Missing`,
    /// a present one starts `Ok`. The client is built per call, not here.
    pub fn new(credentials: DeezerCredentials) -> DeezerSource {
        let state = if credentials.arl.is_empty() {
            AuthState::Missing
        } else {
            AuthState::Ok
        };
        DeezerSource {
            credentials,
            has_hifi: false,
            state: std::sync::Mutex::new(state),
        }
    }

    /// The Deezer source id; pure, no I/O.
    pub fn id(&self) -> SourceId {
        SourceId::Deezer
    }

    /// Deezer serves audio, never lossless through this path, and needs the
    /// `arl` cookie for the download half.
    pub fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            metadata_only: false,
            lossless: false,
            needs_auth: true,
        }
    }

    /// Current `arl` state; reads the mutex and never touches the network.
    pub fn auth_state(&self) -> AuthState {
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Test hook: the same private setter the production rejection branch
    /// uses when [`is_arl_rejected`] fires.
    pub fn mark_expired_for_test(&self) {
        self.set_auth_state(AuthState::Expired);
    }

    /// The single place a catalogue error becomes a state transition (D4).
    ///
    /// A rejected `arl` flips the state to `Expired` and returns the exact
    /// Russian message; anything else is passed on with Russian context and
    /// leaves the state alone.
    fn note_client_error(&self, error: &DeezerError) -> anyhow::Error {
        let rejected = match error {
            DeezerError::Http(inner) => is_arl_rejected(
                inner.status().map(|status| status.as_u16()).unwrap_or(0),
                &error.to_string(),
            ),
            DeezerError::Auth(_) | DeezerError::SessionExpired(_) => true,
            DeezerError::Api(message) => is_arl_rejected(0, message),
            _ => false,
        };
        if rejected {
            self.set_auth_state(AuthState::Expired);
            return anyhow!("Deezer: нужна авторизация (cookie arl протухла)");
        }
        tracing::warn!(error = %error, "deezer: catalogue request failed");
        anyhow!("Deezer: каталог недоступен: {error}")
    }

    /// The private setter shared by the production branch and the test hook.
    fn set_auth_state(&self, state: AuthState) {
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state;
    }

    /// Free-text (or URL) track search over the public catalogue.
    pub async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let text = q
            .text
            .as_deref()
            .or(q.url.as_deref())
            .unwrap_or_default()
            .trim()
            .to_string();
        if text.is_empty() {
            bail!("пустой поисковый запрос");
        }
        let client = DeezerClient::anonymous().map_err(|error| self.note_client_error(&error))?;
        let results = client
            .search(&text)
            .await
            .map_err(|error| self.note_client_error(&error))?;
        Ok(results.iter().map(release_from_track).collect())
    }

    /// Resolves explicit Deezer track items; other items are skipped.
    pub async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let mut ids = Vec::new();
        for item in &q.items {
            let QueryItem::Track {
                source: SourceId::Deezer,
                id,
            } = item
            else {
                continue;
            };
            let track_id = id
                .parse::<i64>()
                .map_err(|_| anyhow!("Deezer: некорректный идентификатор трека: {id}"))?;
            ids.push(track_id);
        }
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let client = DeezerClient::anonymous().map_err(|error| self.note_client_error(&error))?;
        let mut releases = Vec::with_capacity(ids.len());
        for id in ids {
            let track = client
                .get_track(id)
                .await
                .map_err(|error| self.note_client_error(&error))?;
            releases.push(release_from_track(&track));
        }
        Ok(releases)
    }

    /// One candidate for `release`, without a network call: the catalogue
    /// already told us the track exists, Deezer advertises no size before
    /// the transfer (D10), and the quality follows the account's tier.
    pub async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        Ok(vec![Candidate {
            source: SourceId::Deezer,
            release: release.clone(),
            quality: quality_for_tier(self.has_hifi),
            size_bytes: None,
            locator: Locator::Deezer {
                track_id: release.source_item_id.clone(),
            },
        }])
    }
}

/// Maps a catalogue track into the core release; `year` is absent from the
/// public track shape and stays `None`.
fn release_from_track(track: &Track) -> Release {
    Release {
        title: track.title.clone(),
        artist: track.artist.name.clone(),
        album: track.album.as_ref().map(|album| album.title.clone()),
        track_no: track
            .track_position
            .and_then(|position| u32::try_from(position).ok()),
        duration_sec: track.duration.map(|seconds| seconds as f64),
        isrc: track.isrc.clone(),
        year: None,
        source: SourceId::Deezer,
        source_item_id: track.id.to_string(),
    }
}
