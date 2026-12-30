//! Per-source authorisation status and the login flows.
//!
//! Spotify runs the PKCE flow over a loopback redirect; Bandcamp takes the
//! purchases cookie, SoundCloud an OAuth token, Qobuz an e-mail/password
//! pair that it trades for an app key, and the stage-3 sources read their
//! own client pairs and cookies from the terminal. Soulseek stores a plain
//! username/password pair; YouTube stays without a flow and answers with the
//! "not implemented" error.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::Result;

use crate::config::{
    self, BandcampCredentials, BeatportCredentials, Credentials, DeezerCredentials,
    JamendoCredentials, SoulseekCredentials, TelegramCredentials, TidalCredentials,
};
use crate::model::SourceId;
use crate::oauth::{LoopbackServer, Pkce, authorization_url, form_body};
use crate::sources::qobuz::{DEFAULT_HTTP_TIMEOUT_SEC, HttpQobuzClient, QobuzClient, QobuzSource};
use crate::sources::spotify::TokenResponse;
use crate::sources::{AuthState, Capabilities, SourceStatus};

/// Spotify's authorization endpoint (spec section 8.4).
pub const SPOTIFY_AUTH_ENDPOINT: &str = "https://accounts.spotify.com/authorize";

/// Spotify's token endpoint, used by the code exchange and by the refresh hook.
pub const SPOTIFY_TOKEN_ENDPOINT: &str = "https://accounts.spotify.com/api/token";

/// The scopes the login asks for: private and collaborative playlist reads.
pub const SPOTIFY_SCOPE: &str = "playlist-read-private playlist-read-collaborative";

/// The line printed while the loopback server waits for the redirect.
pub const WAIT_MESSAGE: &str = "откройте ссылку в браузере и подтвердите доступ";

/// How long the token endpoint may take before the exchange gives up.
pub const TOKEN_TIMEOUT_SEC: u64 = 30;

/// How long the loopback server waits for the browser redirect.
const CALLBACK_TIMEOUT_SEC: u64 = 300;

/// The URL of the login currently waiting for its redirect.
static LAST_LOGIN_URL: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

/// Serialises every write of the shared [`Credentials`] cell.
static CREDS_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The shared `Credentials` cell with one serialised writer.
///
/// `path` is the directory [`Credentials::save_to`] writes `credentials.toml`
/// into, not the file itself.
pub struct PersistedCredentials {
    inner: Arc<tokio::sync::RwLock<Credentials>>,
    path: PathBuf,
}

impl PersistedCredentials {
    /// Loads from `config::config_dir()`.
    pub fn load() -> Result<PersistedCredentials> {
        let path = config::config_dir();
        let credentials = Credentials::load_from(&path)?;
        Ok(PersistedCredentials {
            inner: Arc::new(tokio::sync::RwLock::new(credentials)),
            path,
        })
    }

    pub async fn get(&self) -> Credentials {
        self.inner.read().await.clone()
    }

    pub async fn update(&self, f: impl FnOnce(&mut Credentials) + Send) -> Result<()> {
        let _writer = CREDS_WRITE.lock().await;
        let mut credentials = self.inner.write().await;
        f(&mut credentials);
        credentials.save_to(&self.path)
    }
}

/// Exchanges an authorization code for a token pair.
pub async fn exchange_spotify_code(
    token_endpoint: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<TokenResponse> {
    let body = form_body(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id),
        ("code_verifier", verifier),
    ]);
    let client = crate::fetch::http_client(TOKEN_TIMEOUT_SEC)?;
    let response = client
        .post(token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("обмен кода не удался: {status}");
    }
    Ok(response.json::<TokenResponse>().await?)
}

/// The URL the current `login` is waiting on.
pub fn last_login_url() -> Option<String> {
    LAST_LOGIN_URL
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

/// Per-call overrides; `Default` is production behaviour.
///
/// `input` is the seam a test uses instead of stdin: an empty vector means
/// "read from the terminal", which is what every real login does.
#[derive(Clone, Debug)]
pub struct LoginOptions {
    pub dir: PathBuf,
    pub token_endpoint: Option<String>,
    pub auth_endpoint: Option<String>,
    pub port_range: std::ops::RangeInclusive<u16>,
    pub input: Vec<String>,
}

impl Default for LoginOptions {
    fn default() -> LoginOptions {
        LoginOptions {
            dir: config::config_dir(),
            token_endpoint: None,
            auth_endpoint: None,
            port_range: 42424..=42427,
            input: Vec::new(),
        }
    }
}

/// What a Bandcamp login asks for, in one place so the CLI and the test agree.
pub const BANDCAMP_LOGIN_HINT: &str =
    "вставьте cookie identity из браузера: он даёт доступ к покупкам";

/// What a SoundCloud login asks for, in one place so the CLI and the test agree.
pub const SOUNDCLOUD_LOGIN_HINT: &str = "вставьте oauth_token из приложения SoundCloud";

/// What a Qobuz login asks for, in one place so the CLI and the test agree.
pub const QOBUZ_LOGIN_HINT: &str = "нужны e-mail и пароль Qobuz: ключи приложения подтянутся сами";

/// What a Tidal login asks for, in one place so the CLI and the test agree.
pub const TIDAL_LOGIN_HINT: &str =
    "нужны client_id и client_secret Tidal: это ваша пара из личного кабинета разработчика";

/// What a Deezer login asks for, in one place so the CLI and the test agree.
pub const DEEZER_LOGIN_HINT: &str =
    "нужны cookie arl Deezer и секрет расшифровки: оба ваши, из браузера";

/// What a Beatport login asks for, in one place so the CLI and the test agree.
pub const BEATPORT_LOGIN_HINT: &str =
    "нужны client_id/client_secret Beatport: это ваша пара, и логин с паролем аккаунта";

/// What a Torrent setup asks for: there is no interactive login, only a file.
pub const TORRENT_LOGIN_HINT: &str =
    "для torrent укажите [prowlarr] url и api_key в credentials.toml";

/// What a Jamendo login asks for: the developer id from the Jamendo portal.
pub const JAMENDO_LOGIN_HINT: &str =
    "нужен client_id Jamendo: это ваш ключ из devportal.jamendo.com";

/// What a Soulseek login asks for; the password line is echoed by the terminal.
pub const SOULSEEK_LOGIN_HINT: &str =
    "нужны логин и пароль Soulseek: пароль набирается видимо, экран не скрывает ввод";

/// What a Telegram login needs: the developer API pair and an account phone.
pub const TELEGRAM_LOGIN_HINT: &str = "нужны API ID и API hash с my.telegram.org, затем телефон, код Telegram и пароль 2FA при его наличии";

/// Every source this build knows, in the order of [`SourceId::as_str`].
const ALL: [SourceId; 13] = SourceId::ALL;

/// Static capabilities of `id`, until the registry starts returning sources.
///
/// Values come from the design spec, section 6.6 ("Состав источников").
const fn capabilities(id: SourceId) -> Capabilities {
    match id {
        SourceId::Soulseek => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: true,
        },
        SourceId::Bandcamp => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: true,
        },
        SourceId::Youtube => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: false,
            needs_auth: false,
        },
        SourceId::Spotify => Capabilities {
            audio: false,
            metadata_only: true,
            lossless: false,
            needs_auth: true,
        },
        SourceId::SoundCloud => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: false,
        },
        SourceId::Qobuz => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: true,
        },
        SourceId::Tidal => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: false,
            needs_auth: true,
        },
        SourceId::Deezer => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: false,
            needs_auth: true,
        },
        SourceId::Beatport => Capabilities {
            audio: true,
            metadata_only: false,
            // The anonymous catalogue token has no lossless tier (D8); a
            // lossless download only appears as a candidate after the probe.
            lossless: false,
            needs_auth: true,
        },
        SourceId::Torrent => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: true,
        },
        SourceId::Telegram => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: false,
            needs_auth: true,
        },
        // The Internet Archive serves public-domain and CC audio without an
        // account, so it needs no credentials and stays lossless-capable.
        SourceId::Archive => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: false,
        },
        // Jamendo hands out FLAC for Creative Commons tracks, but only to a
        // developer key the user owns.
        SourceId::Jamendo => Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: true,
        },
    }
}

/// Reports, per source, whether credentials are present. No I/O.
pub fn auth_status(credentials: &Credentials) -> Vec<SourceStatus> {
    ALL.iter()
        .map(|id| SourceStatus {
            id: *id,
            capabilities: capabilities(*id),
            auth: auth_state(*id, credentials),
            detail: stage1b_detail(*id).map(str::to_string),
        })
        .collect()
}

/// The Stage 1b detail line: both sources work without an account.
///
/// Bandcamp serves free promo downloads and SoundCloud serves AAC 160k over a
/// public `client_id`, so neither cares about its credentials section yet.
fn stage1b_detail(id: SourceId) -> Option<&'static str> {
    match id {
        SourceId::Bandcamp => Some("без учётной записи: только бесплатное промо"),
        SourceId::SoundCloud => Some("без учётной записи: только AAC 160k"),
        _ => None,
    }
}

/// One Russian line for a source: id, auth state and the detail when present.
///
/// The wording matches the Sources screen, so the CLI and the TUI show the same
/// string for the same source.
pub fn describe_status(status: &SourceStatus) -> String {
    let state = match status.auth {
        AuthState::Ok if status.id == SourceId::Deezer => "настроен",
        AuthState::Ok | AuthState::NotNeeded => "доступен",
        AuthState::Missing => "нет авторизации",
        AuthState::Expired => "ключ протух",
    };
    match status.detail.as_deref() {
        Some(detail) => format!("{}: {state} — {detail}", status.id.as_str()),
        None => format!("{}: {state}", status.id.as_str()),
    }
}

/// Maps the credential section of `id` onto an [`AuthState`].
///
/// Presence only, except Torrent: an empty section counts as configured,
/// because validating the contents would need I/O and this function must stay
/// pure. Torrent needs both Prowlarr fields filled, since an empty section
/// cannot search.
fn auth_state(id: SourceId, credentials: &Credentials) -> AuthState {
    let present = match id {
        SourceId::Soulseek => credentials.soulseek.is_some(),
        SourceId::Spotify => credentials.spotify.is_some(),
        SourceId::Qobuz => credentials.qobuz.is_some(),
        SourceId::Tidal => credentials.tidal.is_some(),
        SourceId::Deezer => credentials
            .deezer
            .as_ref()
            .is_some_and(|deezer| !deezer.arl.trim().is_empty()),
        SourceId::Beatport => credentials.beatport.is_some(),
        SourceId::Torrent => credentials
            .prowlarr
            .as_ref()
            .is_some_and(|prowlarr| !prowlarr.url.is_empty() && !prowlarr.api_key.is_empty()),
        SourceId::Telegram => credentials.telegram.as_ref().is_some_and(|telegram| {
            telegram.authorized && telegram.api_id > 0 && !telegram.api_hash.is_empty()
        }),
        SourceId::Jamendo => credentials
            .jamendo
            .as_ref()
            .is_some_and(|jamendo| !jamendo.client_id.is_empty()),
        // YouTube needs no account (spec section 6.6, stage 1); Bandcamp and
        // SoundCloud need none in Stage 1b either (spec sections 8.2 and 8.9).
        SourceId::Youtube | SourceId::Bandcamp | SourceId::SoundCloud | SourceId::Archive => {
            return AuthState::NotNeeded;
        }
    };
    if present {
        AuthState::Ok
    } else {
        AuthState::Missing
    }
}

/// What the interactive login of each source asks for.
///
/// Bandcamp, SoundCloud and Qobuz take optional extras; the stage-3 sources
/// take their own client pairs, cookies and account lines. Torrent has no
/// interactive flow either: its hint names the `[prowlarr]` section instead.
/// The text is Russian, like every CLI line. `None` means the source has no
/// flow and no setup hint at all (youtube).
pub fn stage1b_login_hint(source: &str) -> Option<&'static str> {
    match source {
        "bandcamp" => Some(BANDCAMP_LOGIN_HINT),
        "soundcloud" => Some(SOUNDCLOUD_LOGIN_HINT),
        "qobuz" => Some(QOBUZ_LOGIN_HINT),
        "tidal" => Some(TIDAL_LOGIN_HINT),
        "deezer" => Some(DEEZER_LOGIN_HINT),
        "beatport" => Some(BEATPORT_LOGIN_HINT),
        "torrent" => Some(TORRENT_LOGIN_HINT),
        "soulseek" => Some(SOULSEEK_LOGIN_HINT),
        "telegram" => Some(TELEGRAM_LOGIN_HINT),
        "jamendo" => Some(JAMENDO_LOGIN_HINT),
        _ => None,
    }
}

/// The Russian Prowlarr line for `auth status`, or `None` without credentials.
///
/// The ping itself lives in [`crate::sources::torrent::prowlarr_ping`]; this
/// wrapper only decides whether there is anything to ping, so the CLI keeps a
/// single call and a test can drive the whole status line offline.
pub async fn prowlarr_status_line(credentials: &Credentials) -> Option<String> {
    let prowlarr = credentials.prowlarr.as_ref()?;
    if prowlarr.url.is_empty() || prowlarr.api_key.is_empty() {
        return None;
    }
    Some(crate::sources::torrent::prowlarr_ping(&prowlarr.url, &prowlarr.api_key).await)
}

/// Performs the interactive login of `source` and stores the result.
///
/// Bandcamp, SoundCloud and Qobuz read one or two lines and write
/// `credentials.toml`; Spotify runs the PKCE loopback flow; Tidal, Deezer,
/// Beatport and Soulseek read their own pairs and cookies from the terminal;
/// YouTube still fails with the "not implemented" error until its stage plan
/// fills in the real flow.
pub async fn login(source: &str, credentials: &mut Credentials) -> Result<()> {
    login_with(source, credentials, LoginOptions::default()).await
}

/// [`login`] with the endpoints, directories and input a test needs to move.
pub async fn login_with(
    source: &str,
    credentials: &mut Credentials,
    mut options: LoginOptions,
) -> Result<()> {
    match source {
        "bandcamp" => {
            let cookie = next_line(&mut options.input, BANDCAMP_LOGIN_HINT)?;
            if cookie.is_empty() {
                anyhow::bail!(BANDCAMP_LOGIN_HINT);
            }
            credentials.bandcamp = Some(BandcampCredentials {
                identity_cookie: cookie,
            });
            credentials.save_to(&options.dir)?;
            Ok(())
        }
        "soundcloud" => {
            let token = next_line(&mut options.input, SOUNDCLOUD_LOGIN_HINT)?;
            if token.is_empty() {
                // An empty token is the Stage 1b mode, not an error: leave the
                // section alone so a stray Enter cannot erase a working login.
                return Ok(());
            }
            let section = credentials.soundcloud.get_or_insert_with(Default::default);
            section.oauth_token = token;
            credentials.save_to(&options.dir)?;
            Ok(())
        }
        "qobuz" => {
            login_qobuz_with(
                Box::new(HttpQobuzClient::new(DEFAULT_HTTP_TIMEOUT_SEC)),
                credentials,
                options,
            )
            .await
        }
        "spotify" => login_spotify(credentials, options).await,
        "tidal" => {
            let client_id = next_line(&mut options.input, TIDAL_LOGIN_HINT)?;
            let client_secret = next_line(&mut options.input, TIDAL_LOGIN_HINT)?;
            if client_id.is_empty() || client_secret.is_empty() {
                anyhow::bail!(TIDAL_LOGIN_HINT);
            }
            let hifi = next_line(&mut options.input, "Подписка HiFi Plus? [y/N]: ")?;
            let hifi = matches!(hifi.to_lowercase().as_str(), "y" | "д");
            credentials.tidal = Some(TidalCredentials {
                client_id,
                client_secret,
                hifi,
            });
            credentials.save_to(&options.dir)?;
            Ok(())
        }
        "deezer" => {
            let arl = next_line(&mut options.input, DEEZER_LOGIN_HINT)?;
            if arl.is_empty() {
                anyhow::bail!(DEEZER_LOGIN_HINT);
            }
            let secret = next_line(&mut options.input, DEEZER_LOGIN_HINT)?;
            let secret = (!secret.is_empty()).then_some(secret);
            credentials.deezer = Some(DeezerCredentials { arl, secret });
            credentials.save_to(&options.dir)?;
            Ok(())
        }
        "beatport" => {
            let client_id = next_line(&mut options.input, BEATPORT_LOGIN_HINT)?;
            let client_secret = next_line(&mut options.input, BEATPORT_LOGIN_HINT)?;
            if client_id.is_empty() || client_secret.is_empty() {
                anyhow::bail!(BEATPORT_LOGIN_HINT);
            }
            let username = next_line(&mut options.input, BEATPORT_LOGIN_HINT)?;
            let password = next_line(&mut options.input, BEATPORT_LOGIN_HINT)?;
            credentials.beatport = Some(BeatportCredentials {
                client_id,
                client_secret,
                username,
                password,
            });
            credentials.save_to(&options.dir)?;
            Ok(())
        }
        "jamendo" => {
            let client_id = next_line(&mut options.input, JAMENDO_LOGIN_HINT)?;
            if client_id.is_empty() {
                anyhow::bail!(JAMENDO_LOGIN_HINT);
            }
            credentials.jamendo = Some(JamendoCredentials { client_id });
            credentials.save_to(&options.dir)?;
            Ok(())
        }
        "torrent" => anyhow::bail!(TORRENT_LOGIN_HINT),
        "telegram" => {
            let api_id = next_line(&mut options.input, "Telegram API ID: ")?
                .parse::<i32>()
                .map_err(|_| {
                    anyhow::anyhow!("Telegram API ID должен быть положительным целым числом")
                })?;
            let api_hash = next_line(&mut options.input, "Telegram API hash: ")?;
            if api_id <= 0
                || api_hash.len() != 32
                || !api_hash.bytes().all(|b| b.is_ascii_hexdigit())
            {
                anyhow::bail!(TELEGRAM_LOGIN_HINT);
            }
            let session_path = options.dir.join("telegram.session");
            crate::sources::telegram::login_with(api_id, &api_hash, &session_path, |prompt| {
                next_line(&mut options.input, prompt)
            })
            .await?;
            credentials.telegram = Some(TelegramCredentials {
                api_id,
                api_hash,
                authorized: true,
            });
            credentials.save_to(&options.dir)?;
            Ok(())
        }
        "soulseek" => login_soulseek_with(credentials, &mut options.input, &options.dir),
        _ => anyhow::bail!("login for {source} is not implemented in the core build"),
    }
}

/// The Qobuz login, with the client injected so a test answers instead of HTTP.
///
/// The app pair is scraped by [`QobuzSource::login_with_key_refresh`]; this
/// function only collects the e-mail and password and writes the section.
pub async fn login_qobuz_with(
    client: Box<dyn QobuzClient>,
    credentials: &mut Credentials,
    mut options: LoginOptions,
) -> Result<()> {
    let email = next_line(&mut options.input, "укажите e-mail Qobuz: ")?;
    let password = next_line(&mut options.input, "укажите пароль Qobuz: ")?;
    if email.is_empty() || password.is_empty() {
        anyhow::bail!(QOBUZ_LOGIN_HINT);
    }

    let section = credentials.qobuz.clone().unwrap_or_default();
    let source = QobuzSource::with_dir(client, Some(section.clone()), &options.dir);
    let session = source
        .login_and_persist(&email, &password)
        .await
        .map_err(|error| anyhow::anyhow!("{QOBUZ_LOGIN_HINT}: {error}"))?;

    let stored = credentials.qobuz.get_or_insert_with(Default::default);
    stored.email = email;
    stored.password = password;
    stored.app_id = session.app_id;
    stored.app_secret = session.app_secret;
    credentials.save_to(&options.dir)?;
    Ok(())
}

/// The Soulseek login: one username/password pair, saved as is.
///
/// There is no live connection check: Soulseek allows a single session, so a
/// probe here would kick the client that is already downloading.
fn login_soulseek_with(
    credentials: &mut Credentials,
    input: &mut Vec<String>,
    dir: &std::path::Path,
) -> Result<()> {
    let username = next_line(input, "Soulseek логин: ")?;
    let password = next_line(input, "Soulseek пароль: ")?;
    if username.is_empty() || password.is_empty() {
        anyhow::bail!("логин и пароль Soulseek не могут быть пустыми");
    }
    credentials.soulseek = Some(SoulseekCredentials { username, password });
    credentials.save_to(dir)?;
    Ok(())
}

/// One answer for a prompt: the queued line when a test supplied one, else the
/// terminal. Trims the trailing newline so a pasted value is usable as is.
fn next_line(input: &mut Vec<String>, prompt: &str) -> Result<String> {
    if !input.is_empty() {
        return Ok(input.remove(0).trim().to_string());
    }
    // The prompt is the only cue that stdin is about to be read, so it goes to
    // stdout and is flushed before the read: no tracing subscriber is installed
    // in this binary, so a log line here would leave the login hanging silently.
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// The PKCE loopback flow: authorise in the browser, then exchange the code.
async fn login_spotify(credentials: &mut Credentials, options: LoginOptions) -> Result<()> {
    let Some(spotify) = credentials.spotify.as_ref() else {
        anyhow::bail!("нет секции [spotify] в credentials.toml: нужны client_id и client_secret");
    };
    if spotify.client_id.is_empty() || spotify.client_secret.is_empty() {
        anyhow::bail!(
            "нет client_id/client_secret Spotify: добавьте секцию [spotify] в credentials.toml"
        );
    }
    let client_id = spotify.client_id.clone();

    let mut server = None;
    for port in options.port_range.clone() {
        if let Ok(bound) = LoopbackServer::bind(port) {
            server = Some(bound);
            break;
        }
    }
    let Some(mut server) = server else {
        anyhow::bail!(
            "нет свободного порта для входа Spotify в диапазоне {}..={}",
            options.port_range.start(),
            options.port_range.end()
        );
    };

    let pkce = Pkce::generate();
    let state = Pkce::generate().verifier;
    server.expect_state(&state);
    let redirect_uri = server.redirect_uri();
    let auth_endpoint = options
        .auth_endpoint
        .clone()
        .unwrap_or_else(|| SPOTIFY_AUTH_ENDPOINT.to_string());
    let url = authorization_url(
        &auth_endpoint,
        &client_id,
        &redirect_uri,
        SPOTIFY_SCOPE,
        &state,
        &pkce,
    );
    store_login_url(Some(url.clone()));
    tracing::info!("{WAIT_MESSAGE}: {url}");

    let exchange = async {
        let code = server
            .wait_for_code(Duration::from_secs(CALLBACK_TIMEOUT_SEC))
            .await?;
        let token_endpoint = options
            .token_endpoint
            .clone()
            .unwrap_or_else(|| SPOTIFY_TOKEN_ENDPOINT.to_string());
        exchange_spotify_code(
            &token_endpoint,
            &client_id,
            &code,
            &redirect_uri,
            &pkce.verifier,
        )
        .await
    };
    let result = exchange.await;
    store_login_url(None);
    let response = result?;

    if let Some(spotify) = credentials.spotify.as_mut()
        && let Some(rotated) = response.refresh_token.filter(|token| !token.is_empty())
    {
        spotify.refresh_token = rotated;
    }
    credentials.save_to(&options.dir)?;
    Ok(())
}

/// Publishes the waiting URL, ignoring a poisoned lock.
fn store_login_url(url: Option<String>) {
    *LAST_LOGIN_URL
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = url;
}

/// Writes `credentials` to `$XDG_CONFIG_HOME/maxfetch/credentials.toml` (0600).
pub fn save_credentials(credentials: &Credentials) -> Result<()> {
    credentials.save_to(&config::config_dir())
}
