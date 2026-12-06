//! Telegram MTProto source: global public-message search and original media downloads.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use grammers_client::media::{Document, Media};
use grammers_client::peer::{Channel, Peer};
use grammers_client::session::types::{
    ChannelState, DcOption, PeerId, PeerInfo, UpdateState, UpdatesState,
};
use grammers_client::session::{Session, SessionData};
use grammers_client::{Client, SenderPool};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::task::JoinHandle;

use crate::config::{TelegramConfig, TelegramCredentials};
use crate::fetch::ProgressSink;
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::probe::probe;
use crate::sources::{AuthState, Capabilities, Query, Source};

#[path = "telegram_login.rs"]
mod telegram_login;

const MAX_SEARCH_RESULTS: usize = 100;
const MAX_CANDIDATES: usize = 10;

/// Owns one MTProto client and its background network runner.
struct TelegramConnection {
    client: Client,
    runner: JoinHandle<()>,
    _session: Arc<PersistedSession>,
}

impl Drop for TelegramConnection {
    fn drop(&mut self) {
        self.client.disconnect();
        self.runner.abort();
    }
}

/// JSON-compatible snapshot of the grammers session state.
/// Authorization keys are stored in the private session file, never in credentials.toml.
#[derive(Serialize, Deserialize)]
struct SessionSnapshot {
    version: u32,
    home_dc: i32,
    dc_options: Vec<DcOption>,
    peer_infos: Vec<PeerInfo>,
    updates_state: UpdatesState,
}

/// A file-backed implementation of grammers' Session trait.
///
/// Every mutation is atomically persisted, so interruptions do not require a
/// new Telegram login on the next invocation.
struct PersistedSession {
    path: PathBuf,
    data: std::sync::Mutex<SessionData>,
}

impl PersistedSession {
    const VERSION: u32 = 1;

    fn open(path: &Path) -> anyhow::Result<Self> {
        let data = if path.exists() {
            let bytes = fs::read(path).with_context(|| {
                format!("не удалось прочитать Telegram-сессию {}", path.display())
            })?;
            let snapshot: SessionSnapshot = serde_json::from_slice(&bytes)
                .with_context(|| format!("повреждён файл Telegram-сессии {}", path.display()))?;
            if snapshot.version != Self::VERSION {
                bail!(
                    "неподдерживаемая версия Telegram-сессии: {}",
                    snapshot.version
                );
            }

            let mut dc_options = HashMap::new();
            for option in snapshot.dc_options {
                dc_options.insert(option.id, option);
            }
            let mut peer_infos = HashMap::new();
            for peer in snapshot.peer_infos {
                peer_infos.insert(peer_id(&peer)?, peer);
            }
            SessionData {
                home_dc: snapshot.home_dc,
                dc_options,
                peer_infos,
                updates_state: snapshot.updates_state,
            }
        } else {
            SessionData::default()
        };

        Ok(Self {
            path: path.to_path_buf(),
            data: std::sync::Mutex::new(data),
        })
    }

    fn lock(&self) -> io::Result<std::sync::MutexGuard<'_, SessionData>> {
        self.data
            .lock()
            .map_err(|_| io::Error::other("Telegram session mutex poisoned"))
    }

    fn persist(&self, data: &SessionData) -> io::Result<()> {
        let snapshot = SessionSnapshot {
            version: Self::VERSION,
            home_dc: data.home_dc,
            dc_options: data.dc_options.values().cloned().collect(),
            peer_infos: data.peer_infos.values().cloned().collect(),
            updates_state: data.updates_state.clone(),
        };
        let bytes = serde_json::to_vec(&snapshot)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

        let temporary = self
            .path
            .with_extension(format!("session.{}.tmp", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("не удалось создать {}: {error}", temporary.display()),
            )
        })?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&temporary, &self.path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("не удалось сохранить {}: {error}", self.path.display()),
            )
        })?;
        Ok(())
    }

    fn mutate<T>(&self, update: impl FnOnce(&mut SessionData) -> io::Result<T>) -> io::Result<T> {
        let mut data = self.lock()?;
        let result = update(&mut data)?;
        self.persist(&data)?;
        Ok(result)
    }
}

fn peer_id(peer: &PeerInfo) -> anyhow::Result<PeerId> {
    match peer {
        PeerInfo::User {
            id: _,
            is_self: Some(true),
            ..
        } => Ok(PeerId::self_user()),
        PeerInfo::User { id, .. } => PeerId::user(*id)
            .ok_or_else(|| anyhow::anyhow!("Telegram вернул некорректный user id: {id}")),
        PeerInfo::Chat { id } => PeerId::chat(*id)
            .ok_or_else(|| anyhow::anyhow!("Telegram вернул некорректный chat id: {id}")),
        PeerInfo::Channel { id, .. } => PeerId::channel(*id)
            .ok_or_else(|| anyhow::anyhow!("Telegram вернул некорректный channel id: {id}")),
    }
}

impl Session for PersistedSession {
    type Error = io::Error;

    fn home_dc_id(&self) -> Result<i32, Self::Error> {
        Ok(self.lock()?.home_dc)
    }

    fn set_home_dc_id(
        &self,
        dc_id: i32,
    ) -> grammers_client::session::BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            self.mutate(|data| {
                data.home_dc = dc_id;
                Ok(())
            })
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {        Ok(self.lock()?.dc_options.get(&dc_id).cloned())
    }

    fn set_dc_option(
        &self,
        dc_option: &DcOption,
    ) -> grammers_client::session::BoxFuture<'_, Result<(), Self::Error>> {
        let dc_option = dc_option.clone();
        Box::pin(async move {
            self.mutate(|data| {
                data.dc_options.insert(dc_option.id, dc_option);
                Ok(())
            })
        })
    }

    fn peer(
        &self,
        peer: PeerId,
    ) -> grammers_client::session::BoxFuture<'_, Result<Option<PeerInfo>, Self::Error>> {
        Box::pin(async move { Ok(self.lock()?.peer_infos.get(&peer).cloned()) })
    }

    fn cache_peer(
        &self,
        peer: PeerInfo,
    ) -> grammers_client::session::BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            self.mutate(|data| {
                let id = peer_id(&peer)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                data.peer_infos.insert(id, peer);
                Ok(())
            })
        })
    }

    fn updates_state(
        &self,
    ) -> grammers_client::session::BoxFuture<'_, Result<UpdatesState, Self::Error>> {
        Box::pin(async move { Ok(self.lock()?.updates_state.clone()) })
    }

    fn set_update_state(
        &self,
        update: UpdateState,
    ) -> grammers_client::session::BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            self.mutate(|data| {
                match update {
                    UpdateState::All(state) => data.updates_state = state,
                    UpdateState::Primary { pts, date, seq } => {
                        data.updates_state.pts = pts;
                        data.updates_state.date = date;
                        data.updates_state.seq = seq;
                    }
                    UpdateState::Secondary { qts } => data.updates_state.qts = qts,
                    UpdateState::Channel { id, pts } => {
                        data.updates_state
                            .channels
                            .retain(|channel| channel.id != id);
                        data.updates_state.channels.push(ChannelState { id, pts });
                    }
                }
                Ok(())
            })
        })
    }
}

/// A Telegram source. Construction is offline; the session opens lazily per operation.
pub struct TelegramSource {
    config: TelegramConfig,
    credentials: Option<TelegramCredentials>,
    session_path: PathBuf,
    session: std::sync::OnceLock<Arc<PersistedSession>>,
    timeout_sec: u64,
}

impl TelegramSource {
    pub fn new(
        config: TelegramConfig,
        credentials: Option<TelegramCredentials>,
        session_path: PathBuf,
        timeout_sec: u64,
    ) -> Self {
        Self {
            config,
            credentials,
            session_path,
            session: std::sync::OnceLock::new(),
            timeout_sec: timeout_sec.max(1),
        }
    }

    fn credentials(&self) -> anyhow::Result<&TelegramCredentials> {
        let credentials = self.credentials.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Telegram не настроен: выполните maxfetch auth login telegram")
        })?;
        if credentials.api_id <= 0 || credentials.api_hash.is_empty() || !credentials.authorized {
            bail!("Telegram не авторизован: выполните maxfetch auth login telegram");
        }
        Ok(credentials)
    }

    fn persisted_session(&self) -> anyhow::Result<Arc<PersistedSession>> {
        if let Some(session) = self.session.get() {
            return Ok(Arc::clone(session));
        }

        let session = open_persisted_session(&self.session_path)?;
        if self.session.set(Arc::clone(&session)).is_ok() {
            return Ok(session);
        }

        // Another concurrent request won initialization. Every active client
        // must share the same in-memory state and persistence lock.
        self.session
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("не удалось инициализировать Telegram-сессию"))
    }

    async fn connection(&self) -> anyhow::Result<TelegramConnection> {
        let credentials = self.credentials()?;
        open_connection(credentials.api_id, self.persisted_session()?).await
    }

    fn allowed_channels(&self) -> Option<HashSet<String>> {
        if self.config.channels.is_empty() {
            return None;
        }
        Some(
            self.config
                .channels
                .iter()
                .filter_map(|channel| normalize_channel(channel))
                .collect(),
        )
    }

    fn max_results(&self) -> usize {
        self.config.max_search_results.clamp(1, MAX_SEARCH_RESULTS)
    }

    async fn resolve_url_with_client(
        &self,
        client: &Client,
        url: &str,
    ) -> anyhow::Result<Vec<Release>> {
        let (username, message_id) = parse_message_url(url)
            .ok_or_else(|| anyhow::anyhow!("ожидается публичная ссылка t.me/channel/message_id"))?;
        if !self.channel_allowed(&username) {
            bail!("канал @{username} отсутствует в telegram.channels");
        }

        let (peer, message) =
            get_public_message(client, &username, message_id, self.timeout_sec).await?;
        let Peer::Channel(channel) = peer else {
            bail!("ссылка Telegram ведёт не на канал");
        };
        let document = message_document(&message)
            .ok_or_else(|| anyhow::anyhow!("сообщение Telegram не содержит файл"))?;
        let release = release_from_document(&message, &channel, &document)
            .ok_or_else(|| anyhow::anyhow!("сообщение не содержит аудиофайл"))?;
        Ok(vec![release])
    }

    fn channel_allowed(&self, username: &str) -> bool {
        self.allowed_channels()
            .is_none_or(|channels| channels.contains(&username.to_ascii_lowercase()))
    }

    async fn search_with_client(
        &self,
        client: &Client,
        text: &str,
    ) -> anyhow::Result<Vec<Release>> {
        let mut messages = client.search_all_messages().query(text);
        let mut releases = Vec::new();
        let mut seen = HashSet::new();

        for _ in 0..self.max_results() {
            let next = tokio::time::timeout(Duration::from_secs(self.timeout_sec), messages.next())
                .await
                .context("превышено время ожидания поиска Telegram")?;
            let Some(message) = next.context("ошибка глобального поиска Telegram")?
            else {
                break;
            };
            let Some(peer) = message.peer() else {
                continue;
            };
            let Peer::Channel(channel) = peer else {
                continue;
            };
            let Some(username) = channel.username() else {
                continue;
            };
            if !self.channel_allowed(username) {                continue;
            }
            let Some(document) = message_document(&message) else {
                continue;
            };
            let Some(release) = release_from_document(&message, &channel, &document) else {
                continue;
            };
            if seen.insert(release.source_item_id.clone()) {
                releases.push(release);
            }
        }

        Ok(releases)
    }

    async fn search_candidates(
        &self,
        client: &Client,
        query: &str,
        expected: Option<&Release>,
    ) -> anyhow::Result<Vec<Candidate>> {
        let mut messages = client.search_all_messages().query(query);
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();

        for _ in 0..self.max_results() {
            let next = tokio::time::timeout(Duration::from_secs(self.timeout_sec), messages.next())
                .await
                .context("превышено время ожидания поиска файлов Telegram")?;
            let Some(message) = next.context("ошибка поиска файлов Telegram")?
            else {
                break;
            };
            let Some(candidate) = candidate_from_message(&message, &self.config.channels) else {
                continue;
            };
            if let Some(expected) = expected
                && !crate::sources::soulseek::is_relevant_to(
                    &expected.artist,
                    &expected.title,
                    &candidate.release,
                )
            {
                continue;
            }
            if seen.insert(candidate.release.source_item_id.clone()) {
                candidates.push(candidate);
            }
            if candidates.len() >= MAX_CANDIDATES {
                break;
            }
        }

        Ok(candidates)
    }
}

#[async_trait]
impl Source for TelegramSource {
    fn id(&self) -> SourceId {
        SourceId::Telegram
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
        match self.credentials.as_ref() {
            Some(credentials)
                if credentials.authorized
                    && credentials.api_id > 0
                    && !credentials.api_hash.is_empty() =>
            {
                AuthState::Ok
            }
            _ => AuthState::Missing,
        }
    }

    fn detail(&self) -> Option<String> {
        if self.config.channels.is_empty() {
            Some("глобальный поиск по публичным каналам".to_string())
        } else {
            Some(format!(
                "поиск в настроенных публичных каналах: {}",
                self.config.channels.len()
            ))
        }
    }

    async fn search(&self, query: &Query) -> anyhow::Result<Vec<Release>> {
        if let Some(url) = query.url.as_deref().filter(|url| !url.trim().is_empty()) {
            if parse_message_url(url).is_none() {
                return Ok(Vec::new());
            }
            let connection = self.connection().await?;
            return self.resolve_url_with_client(&connection.client, url).await;
        }

        let text = query
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| anyhow::anyhow!("пустой поисковый запрос Telegram"))?;

        let connection = self.connection().await?;
        self.search_with_client(&connection.client, text).await
    }

    async fn resolve(&self, query: &Query) -> anyhow::Result<Vec<Release>> {
        let url = query
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| anyhow::anyhow!("пустая ссылка Telegram"))?;
        if parse_message_url(url).is_none() {
            return Ok(Vec::new());
        }
        let connection = self.connection().await?;
        self.resolve_url_with_client(&connection.client, url).await
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        let connection = self.connection().await?;
        if release.source == SourceId::Telegram {
            let (channel, message_id) = parse_source_item_id(&release.source_item_id)
                .ok_or_else(|| anyhow::anyhow!("повреждён идентификатор Telegram-трека"))?;
            let (_, message) =
                get_public_message(&connection.client, &channel, message_id, self.timeout_sec)
                    .await?;
            let candidate =
                candidate_from_message(&message, &self.config.channels).ok_or_else(|| {
                    anyhow::anyhow!("сообщение Telegram больше не содержит аудиофайл")
                })?;
            return Ok(vec![candidate]);
        }

        let query = format!("{} {}", release.artist, release.title);
        self.search_candidates(&connection.client, &query, Some(release))
            .await
    }

    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        let Locator::Telegram {
            channel,
            message_id,
            ..
        } = &candidate.locator
        else {
            bail!("кандидат не принадлежит Telegram");
        };

        let connection = self.connection().await?;
        let (_, message) =
            get_public_message(&connection.client, channel, *message_id, self.timeout_sec).await?;
        let document = message_document(&message)
            .ok_or_else(|| anyhow::anyhow!("сообщение Telegram не содержит аудиофайл"))?;

        if let Some(parent) = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("не удалось создать {}", parent.display()))?;
        }

        let part = dest.with_extension("telegram-part");
        let transfer = async {
            let mut file = tokio::fs::File::create(&part)
                .await
                .with_context(|| format!("не удалось создать {}", part.display()))?;
            let mut downloaded = connection.client.iter_download(&document);
            let mut transferred = 0_u64;

            loop {
                let next =
                    tokio::time::timeout(Duration::from_secs(self.timeout_sec), downloaded.next())
                        .await
                        .context("превышено время ожидания загрузки Telegram")?;
                let Some(chunk) = next.context("ошибка загрузки файла Telegram")?
                else {
                    break;
                };
                file.write_all(&chunk)
                    .await                    .with_context(|| format!("ошибка записи {}", part.display()))?;
                transferred += chunk.len() as u64;
                sink.on_progress(transferred, None);
            }

            if transferred == 0 {
                bail!("Telegram вернул пустой файл");
            }
            file.flush().await?;
            drop(file);
            tokio::fs::rename(&part, dest).await.with_context(|| {
                format!(
                    "не удалось переместить {} в {}",
                    part.display(),
                    dest.display()
                )
            })?;
            sink.on_finished(transferred);
            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(error) = transfer {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(error);
        }
        Ok(())
    }

    async fn download_measured(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<Option<Quality>> {
        self.download(candidate, dest, sink).await?;
        let path = dest.to_path_buf();
        let measured = tokio::task::spawn_blocking(move || probe(&path))
            .await
            .context("ошибка фоновой задачи проверки файла Telegram")??;

        Ok(Some(Quality {
            lossless: measured.container.is_lossless(),
            container: measured.container,
            bit_depth: measured.bit_depth,
            sample_rate: measured.sample_rate,
            bitrate_kbps: measured.bitrate_kbps,
        }))
    }
}

/// Open a persistent MTProto client. The session file is always private on Unix.
fn open_persisted_session(path: &Path) -> anyhow::Result<Arc<PersistedSession>> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("у пути Telegram-сессии нет родительского каталога"))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("не удалось создать {}", parent.display()))?;
    Ok(Arc::new(PersistedSession::open(path)?))
}

async fn open_connection(
    api_id: i32,
    session: Arc<PersistedSession>,
) -> anyhow::Result<TelegramConnection> {
    let SenderPool { runner, handle, .. } = SenderPool::new(Arc::clone(&session), api_id);
    let client = Client::new(handle);
    let runner = tokio::spawn(runner.run());

    Ok(TelegramConnection {
        client,
        runner,
        _session: session,
    })
}

/// Interactive Telegram user authorization with delivery feedback and bounded resends.
pub async fn login_with<F>(
    api_id: i32,
    api_hash: &str,
    session_path: &Path,
    prompt: F,
) -> anyhow::Result<()>
where
    F: FnMut(&str) -> anyhow::Result<String>,
{
    telegram_login::login_with(api_id, api_hash, session_path, prompt).await
}

async fn get_public_message(
    client: &Client,
    username: &str,
    message_id: i32,
    timeout_sec: u64,
) -> anyhow::Result<(Peer, grammers_client::message::Message)> {
    let peer = tokio::time::timeout(
        Duration::from_secs(timeout_sec),
        client.resolve_username(username),
    )
    .await
    .context("превышено время разрешения username Telegram")?
    .context("Telegram не смог разрешить username")?
    .ok_or_else(|| anyhow::anyhow!("публичный канал @{username} не найден"))?;

    if !matches!(&peer, Peer::Channel(_)) {
        bail!("@{username} не является каналом Telegram");
    }
    let peer_ref = peer
        .to_ref()
        .await
        .map_err(|error| {
            anyhow::anyhow!("не удалось подготовить ссылку на канал Telegram: {error}")
        })?
        .ok_or_else(|| anyhow::anyhow!("Telegram не вернул ссылку на канал"))?;

    let mut messages = tokio::time::timeout(
        Duration::from_secs(timeout_sec),
        client.get_messages_by_id(peer_ref, &[message_id]),
    )
    .await
    .context("превышено время получения сообщения Telegram")?
    .context("не удалось получить сообщение Telegram")?;
    let message = messages
        .pop()
        .flatten()
        .ok_or_else(|| anyhow::anyhow!("сообщение Telegram не найдено или недоступно"))?;
    Ok((peer, message))
}

fn message_document(message: &grammers_client::message::Message) -> Option<Document> {
    match message.media()? {
        Media::Document(document) => Some(document),
        _ => None,
    }
}

fn candidate_from_message(
    message: &grammers_client::message::Message,
    allowed_channels: &[String],
) -> Option<Candidate> {
    let peer = message.peer()?;
    let Peer::Channel(channel) = peer else {
        return None;
    };
    let username = channel.username()?;
    if !channel_is_allowed(username, allowed_channels) {
        return None;
    }
    let document = message_document(message)?;
    let release = release_from_document(message, &channel, &document)?;
    let filename = document_filename(&document);
    let quality = quality_from_document(&document, &filename);

    Some(Candidate {