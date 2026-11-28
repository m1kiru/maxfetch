//! Deezer catalogue source: the public `api.deezer.com` reads, the `arl`
//! auth-state machine, and the download path.
//!
//! Catalogue calls go through the `deezer-client` crate. Downloads take the
//! crate's already-decrypted track stream (D2) and pass it through the same
//! MP3 gate and atomic write as the fixture path, which runs our own
//! Blowfish-CBC codec (D8). This module never performs I/O in the constructor
//! and keeps no client field: each catalogue call builds an anonymous client
//! of its own (D9).

use std::io::Write;
use std::path::Path;

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use deezer_client::{AudioQuality, DeezerClient, DeezerError, Track};
use futures_util::StreamExt;
use tokio::sync::OnceCell;

use crate::config::DeezerCredentials;
use crate::fetch::ProgressSink;
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::sources::deezer_crypto;
use crate::sources::{AuthState, Capabilities, Query, QueryItem, Source};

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

/// Whether an account with the given `web_lossless` flag counts as HiFi.
///
/// `web_hq` deliberately plays no part: HQ is lossy, so an account without
/// lossless stays on the MP3 128 path even when it streams HQ.
pub fn hifi_from_account(web_lossless: bool) -> bool {
    web_lossless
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

/// The Deezer source: catalogue reads, the `arl` state machine and the
/// decryption-backed download.
pub struct DeezerSource {
    credentials: DeezerCredentials,
    /// The tier is read from the account once, on the first catalogue or
    /// download call; an unfilled cell means "not asked yet".
    has_hifi: OnceCell<bool>,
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
            // The resolved tier (`None` until the first catalogue or download
            // call); the cell alone would print its own type name.
            .field("has_hifi", &self.has_hifi.get())
            .field("state", &self.state)
            .finish()
    }
}

impl DeezerSource {
    /// Builds the source without any I/O: an empty `arl` starts `Missing`,
    /// a present one starts `Ok`. The client is built per call, not here, and
    /// the tier is resolved on the first call that needs it.
    pub fn new(credentials: DeezerCredentials) -> DeezerSource {
        let state = if credentials.arl.is_empty() {
            AuthState::Missing
        } else {
            AuthState::Ok
        };
        DeezerSource {
            credentials,
            has_hifi: OnceCell::new(),
            state: std::sync::Mutex::new(state),
        }
    }

    /// The tier, resolved once from the signed-in account and cached.
    ///
    /// Every failure (no `arl`, a rejected login, a broken account answer)
    /// reads as "no HiFi" and is logged once, so the source keeps working on
    /// the MP3 128 tier instead of failing the release.
    async fn has_hifi(&self) -> bool {
        *self
            .has_hifi
            .get_or_init(|| async {
                if self.credentials.arl.is_empty() {
                    return false;
                }
                match self.account_web_lossless().await {
                    Ok(web_lossless) => hifi_from_account(web_lossless),
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "deezer: не удалось определить тариф аккаунта, отдано MP3 128"
                        );
                        false
                    }
                }
            })
            .await
    }

    /// The one account read behind [`Self::has_hifi`]: log in with the `arl`
    /// and take `web_lossless` from the session.
    async fn account_web_lossless(&self) -> anyhow::Result<bool> {
        let client = DeezerClient::connect(&self.credentials.arl).await?;
        Ok(client.account()?.web_lossless)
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
            quality: quality_for_tier(self.has_hifi().await),
            size_bytes: None,
            locator: Locator::Deezer {
                track_id: release.source_item_id.clone(),
            },
        }])
    }

    /// Maps a track-fetch error into Russian context.
    ///
    /// `Auth`/`SessionExpired` (and an HTTP 403 from the media call) mean the
    /// `arl` is gone: flip to `Expired` so the UI stops retrying. Everything
    /// else — an unavailable track, a non-track id, a server error — leaves
    /// the state alone; the rest of the playlist may still be fine.
    fn note_fetch_error(&self, error: &DeezerError) -> anyhow::Error {
        let rejected = match error {
            DeezerError::Auth(_) | DeezerError::SessionExpired(_) => true,
            DeezerError::Http(inner) => is_arl_rejected(
                inner.status().map(|status| status.as_u16()).unwrap_or(0),
                "",
            ),
            _ => false,
        };
        if rejected {
            self.set_auth_state(AuthState::Expired);
            return anyhow!("Deezer: нужна авторизация (cookie arl протухла)");
        }
        tracing::warn!(error = %error, "deezer: track fetch failed");
        anyhow!("Deezer: трек недоступен: {error}")
    }

    /// Refuses to start a download while the `arl` is known to be rejected:
    /// before any network call and before `dest` is touched.
    fn ensure_authorized(&self) -> anyhow::Result<()> {
        if self.auth_state() == AuthState::Expired {
            bail!("Deezer: нужна авторизация (cookie arl протухла)");
        }
        Ok(())
    }

    /// Classifies the answer that carried the encrypted payload.
    ///
    /// Deezer reports a dead `arl` with HTTP 200 and an `"code":4` body, so
    /// the status alone is never enough. A rejection must always read as an
    /// authorization problem, never as a decryption failure.
    fn accept_fetch_answer(&self, status: u16, body: &str) -> anyhow::Result<()> {
        if is_arl_rejected(status, body) {
            self.set_auth_state(AuthState::Expired);
            bail!("Deezer: нужна авторизация (cookie arl протухла)");
        }
        Ok(())
    }

    /// Step (2) of the shared download path as a single call: the gate on the
    /// known state, then the verdict on the answer.
    fn begin_fetch(&self, status: u16, body: &str) -> anyhow::Result<()> {
        self.ensure_authorized()?;
        self.accept_fetch_answer(status, body)
    }

    /// The only network leg of the download (D2).
    ///
    /// The crate owns the media URLs, the `arl` cookie and the BF_CBC_STRIPE
    /// master key, so it is also the one that decrypts; this collects its
    /// stream. Requesting the tier the account advertises lets the crate walk
    /// its own downgrade ladder when that format is not served.
    async fn fetch_plaintext(&self, track_id: &str) -> anyhow::Result<Vec<u8>> {
        let id: i64 = track_id
            .parse()
            .map_err(|_| anyhow!("Deezer: некорректный идентификатор трека: {track_id}"))?;
        let quality = if self.has_hifi().await {
            AudioQuality::Flac
        } else {
            AudioQuality::Mp3_128
        };
        let client = DeezerClient::connect(&self.credentials.arl)
            .await
            .map_err(|error| self.note_fetch_error(&error))?;
        let session = client
            .track_session(id, Some(quality))
            .await
            .map_err(|error| self.note_fetch_error(&error))?;
        let mut stream = session
            .open(None)
            .await
            .map_err(|error| self.note_fetch_error(&error))?
            .stream;
        let mut plain = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| self.note_fetch_error(&error))?;
            plain.extend_from_slice(&chunk);
        }
        Ok(plain)
    }

    /// The private write path (D6): parent directories, a `.part` next to
    /// `dest`, then one atomic rename.
    ///
    /// Nothing is written before every refusal is ruled out, and a failure
    /// after that point — a short write, a failed flush, a failed rename —
    /// removes the `.part` before the error is returned, so a failed download
    /// leaves neither `dest` nor the temporary file behind. A `dest` already
    /// ending in `.part` (how the pipeline hands its temporary path) renames
    /// onto itself, which is harmless.
    fn store_plaintext(&self, plaintext: &[u8], dest: &Path) -> anyhow::Result<()> {
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("Deezer: не удалось создать каталог {}", parent.display())
            })?;
        }
        let part = dest.with_extension("part");
        let written = (|| -> anyhow::Result<()> {
            let mut file = std::fs::File::create(&part)
                .with_context(|| format!("Deezer: не удалось создать {}", part.display()))?;
            file.write_all(plaintext)
                .with_context(|| format!("Deezer: не удалось записать {}", part.display()))?;
            file.flush()
                .with_context(|| format!("Deezer: не удалось сбросить {}", part.display()))?;
            drop(file);
            std::fs::rename(&part, dest).with_context(|| {
                format!(
                    "Deezer: не удалось переименовать {} в {}",
                    part.display(),
                    dest.display()
                )
            })?;
            Ok(())
        })();
        if written.is_err() {
            // Best effort: the original error is the one worth reporting.
            let _ = std::fs::remove_file(&part);
        }
        written
    }

    /// The MP3 gate plus the write, shared by the fixture and production
    /// paths: a wrong key and a corrupt stream both surface here.
    fn finish_plaintext(&self, plain: &[u8], dest: &Path) -> anyhow::Result<()> {
        if !deezer_crypto::decrypted_looks_like_mp3(plain) {
            bail!("Deezer: трек не расшифрован (неверный ключ или повреждённый поток)");
        }
        self.store_plaintext(plain, dest)
    }

    /// The shared download path driven by a ciphertext on disk instead of the
    /// network: our own codec decrypts with the given key and IV, then the
    /// common gate and write run.
    ///
    /// This is what pins our codec (D8); the production path never runs it,
    /// because the crate already decrypts the live stream.
    pub async fn download_fixture(
        &self,
        ciphertext: &Path,
        key: &[u8; 16],
        iv: &[u8; 8],
        dest: &Path,
    ) -> anyhow::Result<()> {
        self.begin_fetch(200, "")?;
        let encrypted = std::fs::read(ciphertext)
            .with_context(|| format!("Deezer: не удалось прочитать {}", ciphertext.display()))?;
        let plain = deezer_crypto::decrypt_track(key, iv, &encrypted)?;
        self.finish_plaintext(&plain, dest)
    }

    /// Step (2) of the shared path reached without a network, so a test can
    /// hand in the exact status and body a rejected `arl` produces.
    pub async fn download_rejected_for_test(
        &self,
        status: u16,
        body: &str,
        _dest: &Path,
    ) -> anyhow::Result<()> {
        self.begin_fetch(status, body)
    }
}

#[async_trait]
impl Source for DeezerSource {
    fn id(&self) -> SourceId {
        DeezerSource::id(self)
    }

    fn capabilities(&self) -> Capabilities {
        DeezerSource::capabilities(self)
    }

    fn auth_state(&self) -> AuthState {
        DeezerSource::auth_state(self)
    }

    /// The Russian reason instead of an empty line: a stale `arl`, a missing
    /// section or a tier downgrade. Never touches the network.
    fn detail(&self) -> Option<String> {
        match self.auth_state() {
            AuthState::Missing => Some("нет учётных данных Deezer".to_string()),
            AuthState::Expired => {
                Some("Deezer: нужна авторизация (cookie arl протухла)".to_string())
            }
            _ => detail_for_tier(self.has_hifi.get().copied().unwrap_or(false)),
        }
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        DeezerSource::search(self, q).await
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        DeezerSource::resolve(self, q).await
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        DeezerSource::candidates(self, release).await
    }

    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        let Locator::Deezer { track_id } = &candidate.locator else {
            bail!("deezer: локатор не принадлежит этому источнику");
        };
        self.ensure_authorized()?;
        let plain = self.fetch_plaintext(track_id).await?;
        self.finish_plaintext(&plain, dest)?;
        // The one place progress is reported: the file is on disk (D7).
        sink.on_finished(plain.len() as u64);
        Ok(())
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
