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
use grammers_client::tl;
use grammers_client::{Client, InvocationError, SenderPool};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::task::JoinHandle;

use crate::config::{TelegramConfig, TelegramCredentials};
use crate::fetch::ProgressSink;
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::probe::probe;
use crate::sources::{AuthState, Capabilities, Query, Source};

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

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {
        Ok(self.lock()?.dc_options.get(&dc_id).cloned())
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
            if !self.channel_allowed(username) {
                continue;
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
                    .await
                    .with_context(|| format!("ошибка записи {}", part.display()))?;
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

/// Describes the delivery route returned by Telegram's auth.SentCode response.
fn describe_code_delivery(code_type: &tl::enums::auth::SentCodeType) -> String {
    use tl::enums::auth::SentCodeType;

    match code_type {
        SentCodeType::App(_) => "в другое авторизованное приложение Telegram".to_string(),
        SentCodeType::Sms(_) => "по SMS".to_string(),
        SentCodeType::Call(_) => "автоматическим телефонным звонком".to_string(),
        SentCodeType::FlashCall(_) => "проверочным звонком (по входящему номеру)".to_string(),
        SentCodeType::MissedCall(_) => "пропущенным звонком".to_string(),
        SentCodeType::EmailCode(details) => {
            format!("на электронную почту {}", details.email_pattern)
        }
        SentCodeType::SetUpEmailRequired(_) => "после настройки электронной почты".to_string(),
        SentCodeType::FragmentSms(_) => "по SMS через Fragment".to_string(),
        SentCodeType::FirebaseSms(_) => "по SMS через Firebase".to_string(),
        SentCodeType::SmsWord(_) => "по SMS (код в виде слова)".to_string(),
        SentCodeType::SmsPhrase(_) => "по SMS (код в виде фразы)".to_string(),
    }
}

fn describe_next_code_delivery(code_type: &tl::enums::auth::CodeType) -> &'static str {
    use tl::enums::auth::CodeType;

    match code_type {
        CodeType::Sms => "SMS",
        CodeType::Call => "телефонный звонок",
        CodeType::FlashCall => "проверочный звонок",
        CodeType::MissedCall => "пропущенный звонок",
        CodeType::FragmentSms => "SMS через Fragment",
    }
}

/// Requests a single login code and preserves Telegram's delivery metadata.
/// The high-level request_login_code API discards this metadata.
async fn request_login_code_with_details(
    client: &Client,
    session: &PersistedSession,
    api_id: i32,
    api_hash: &str,
    phone: &str,
) -> anyhow::Result<tl::types::auth::SentCode> {
    let request = tl::functions::auth::SendCode {
        phone_number: phone.to_string(),
        api_id,
        api_hash: api_hash.to_string(),
        settings: tl::types::CodeSettings {
            allow_flashcall: false,
            current_number: false,
            allow_app_hash: false,
            allow_missed_call: false,
            allow_firebase: false,
            logout_tokens: None,
            token: None,
            app_sandbox: None,
            unknown_number: false,
        }
        .into(),
    };

    use tl::enums::auth::SentCode as SentCodeResponse;

    let response = match client.invoke(&request).await {
        Ok(response) => response,
        Err(InvocationError::Rpc(error)) if error.code == 303 => {
            let new_dc_id = error
                .value
                .ok_or_else(|| anyhow::anyhow!("Telegram не указал целевой дата-центр"))?
                as i32;
            session
                .set_home_dc_id(new_dc_id)
                .await
                .context("не удалось переключить дата-центр Telegram")?;
            client
                .invoke(&request)
                .await
                .context("Telegram не смог запросить код после переключения дата-центра")?
        }
        Err(error) if error.is("FLOOD_WAIT_*") || error.is("PHONE_NUMBER_FLOOD") => {
            bail!(
                "Telegram ограничил новые запросы кода: {error}. Не запрашивайте код повторно, дождитесь окончания ограничения"
            );
        }
        Err(error) => {
            return Err(error).context("Telegram не смог запросить код подтверждения");
        }
    };

    match response {
        SentCodeResponse::Code(code) => Ok(code),
        SentCodeResponse::Success(_) => {
            bail!("Telegram сообщил об успешной авторизации без запроса кода")
        }
        SentCodeResponse::PaymentRequired(_) => {
            bail!("Telegram требует оплату за отправку кода; этот способ пока не поддерживается")
        }
    }
}

/// Persists the update cursor after the raw auth.signIn call succeeds.
async fn persist_login_update_state(
    client: &Client,
    session: &PersistedSession,
) -> anyhow::Result<()> {
    if let Ok(tl::enums::updates::State::State(state)) =
        client.invoke(&tl::functions::updates::GetState {}).await
    {
        session
            .set_update_state(UpdateState::All(UpdatesState {
                pts: state.pts,
                qts: state.qts,
                date: state.date,
                seq: state.seq,
                channels: Vec::new(),
            }))
            .await
            .context("не удалось сохранить состояние обновлений Telegram")?;
    }

    Ok(())
}

/// Completes login with the hash returned by auth.sendCode.
async fn sign_in_with_code(
    client: &Client,
    session: &PersistedSession,
    phone: &str,
    phone_code_hash: &str,
    code: &str,
    prompt: &mut impl FnMut(&str) -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    let request = tl::functions::auth::SignIn {
        phone_number: phone.to_string(),
        phone_code_hash: phone_code_hash.to_string(),
        phone_code: Some(code.to_string()),
        email_verification: None,
    };

    match client.invoke(&request).await {
        Ok(tl::enums::auth::Authorization::Authorization(_)) => {
            persist_login_update_state(client, session).await
        }
        Ok(tl::enums::auth::Authorization::SignUpRequired(_)) => {
            bail!("этот номер Telegram требует регистрации; maxfetch не создаёт новые аккаунты")
        }
        Err(error) if error.is("SESSION_PASSWORD_NEEDED") => {
            let password: tl::types::account::Password = client
                .invoke(&tl::functions::account::GetPassword {})
                .await
                .context("не удалось получить параметры двухэтапной проверки Telegram")?
                .into();
            let password_token = grammers_client::client::PasswordToken::new(password);
            let password = prompt("Пароль двухэтапной проверки Telegram: ")?
                .trim()
                .to_string();
            if password.is_empty() {
                bail!("пароль двухэтапной проверки Telegram не может быть пустым");
            }
            client
                .check_password(password_token, password)
                .await
                .context("Telegram отклонил пароль двухэтапной проверки")?;
            Ok(())
        }
        Err(error) if error.is("PHONE_CODE_*") => {
            bail!(
                "Telegram отклонил код: {error}. Проверьте, что введён код именно от последнего запроса"
            )
        }
        Err(error) => Err(error).context("не удалось войти в Telegram"),
    }
}

/// Interactive user authorization. The prompt callback keeps terminal input testable.
pub async fn login_with<F>(
    api_id: i32,
    api_hash: &str,
    session_path: &Path,
    mut prompt: F,
) -> anyhow::Result<()>
where
    F: FnMut(&str) -> anyhow::Result<String>,
{
    if api_id <= 0 || api_hash.len() != 32 || !api_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Telegram API ID/API hash имеют неверный формат");
    }

    let session = open_persisted_session(session_path)?;
    let connection = open_connection(api_id, Arc::clone(&session)).await?;
    if connection
        .client
        .is_authorized()
        .await
        .context("не удалось проверить авторизацию Telegram")?
    {
        return Ok(());
    }

    let phone = prompt("Телефон Telegram в международном формате: ")?
        .trim()
        .to_string();
    if phone.is_empty() {
        bail!("номер телефона Telegram не может быть пустым");
    }

    let sent_code =
        request_login_code_with_details(&connection.client, &session, api_id, api_hash, &phone)
            .await?;

    println!(
        "Telegram сообщил способ доставки кода: {}.",
        describe_code_delivery(&sent_code.r#type)
    );
    if let Some(next_type) = sent_code.next_type.as_ref() {
        println!(
            "Следующий способ, доступный по ответу Telegram: {}.",
            describe_next_code_delivery(next_type)
        );
    }
    if let Some(timeout) = sent_code.timeout.filter(|seconds| *seconds > 0) {
        println!("До возможности запросить следующий способ: {timeout} сек.");
    }
    println!(
        "Это способ, указанный Telegram API, а не подтверждение фактической доставки. Не запрашивайте новые коды подряд."
    );

    let code = prompt("Код подтверждения Telegram: ")?.trim().to_string();
    if code.is_empty() {
        bail!("код подтверждения Telegram не может быть пустым");
    }

    sign_in_with_code(
        &connection.client,
        &session,
        &phone,
        &sent_code.phone_code_hash,
        &code,
        &mut prompt,
    )
    .await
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
        source: SourceId::Telegram,
        release,
        quality,
        size_bytes: None,
        locator: Locator::Telegram {
            channel: username.to_string(),
            message_id: message.id(),
            filename,
        },
    })
}

fn release_from_document(
    message: &grammers_client::message::Message,
    channel: &Channel,
    document: &Document,
) -> Option<Release> {
    let filename = document_filename(document);
    if !is_audio_document(document, &filename) {
        return None;
    }

    let stem = Path::new(&filename)
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("Unknown Track")
        .trim()
        .to_string();
    let parsed = crate::sources::youtube::split_artist_title(&stem);
    let title = document
        .audio_title()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .or_else(|| parsed.as_ref().map(|(_, title)| title.clone()))
        .or_else(|| {
            let caption = message.text().trim();
            (!caption.is_empty()).then(|| caption.to_string())
        })
        .unwrap_or_else(|| stem.clone());
    let artist = document
        .performer()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .or_else(|| parsed.as_ref().map(|(artist, _)| artist.clone()))
        .unwrap_or_else(|| channel.title().to_string());
    let username = channel.username()?.to_string();

    Some(Release {
        title,
        artist,
        album: None,
        track_no: None,
        duration_sec: None,
        isrc: None,
        year: None,
        source: SourceId::Telegram,
        source_item_id: format!("{username}:{}", message.id()),
    })
}

fn document_filename(document: &Document) -> String {
    document
        .name()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("telegram-audio")
        .to_string()
}

fn is_audio_document(document: &Document, filename: &str) -> bool {
    document.audio_title().is_some()
        || document.performer().is_some()
        || document
            .mime_type()
            .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("audio/"))
        || Path::new(filename)
            .extension()
            .and_then(|extension| extension.to_str())
            .and_then(Container::from_ext)
            .is_some()
}

fn quality_from_document(document: &Document, filename: &str) -> Quality {
    let by_extension = Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(Container::from_ext);
    let by_mime = document.mime_type().and_then(container_from_mime);
    let container = by_extension.or(by_mime).unwrap_or(Container::Opus);
    Quality {
        lossless: container.is_lossless(),
        container,
        bit_depth: None,
        sample_rate: None,
        bitrate_kbps: None,
    }
}

fn container_from_mime(mime: &str) -> Option<Container> {
    match mime.to_ascii_lowercase().as_str() {
        "audio/flac" | "audio/x-flac" => Some(Container::Flac),
        "audio/mpeg" | "audio/mp3" => Some(Container::Mp3),
        "audio/mp4" | "audio/x-m4a" => Some(Container::M4aAac),
        "audio/aiff" | "audio/x-aiff" => Some(Container::Aiff),
        "audio/wav" | "audio/x-wav" => Some(Container::Wav),
        "audio/opus" => Some(Container::Opus),
        _ => None,
    }
}

/// Parses public Telegram message URLs, including the mobile-preview /s/ path.
pub fn parse_message_url(url: &str) -> Option<(String, i32)> {
    let trimmed = url.trim().split(['?', '#']).next()?.trim_end_matches('/');
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let host_path = without_scheme
        .strip_prefix("www.")
        .unwrap_or(without_scheme);
    let path = host_path
        .strip_prefix("t.me/")
        .or_else(|| host_path.strip_prefix("telegram.me/"))?;
    let mut parts = path.split('/');
    let first = parts.next()?;
    let (channel, id) = if first == "s" {
        (parts.next()?, parts.next()?)
    } else {
        (first, parts.next()?)
    };
    if channel.is_empty() || channel == "c" || channel.starts_with('+') {
        return None;
    }
    let message_id = id.parse::<i32>().ok()?;
    (message_id > 0).then(|| (channel.to_ascii_lowercase(), message_id))
}

fn parse_source_item_id(value: &str) -> Option<(String, i32)> {
    let (channel, message_id) = value.rsplit_once(':')?;
    let message_id = message_id.parse::<i32>().ok()?;
    if channel.is_empty() || message_id <= 0 {
        return None;
    }
    Some((channel.to_string(), message_id))
}

/// Normalizes @username, bare usernames and public t.me channel URLs.
pub fn normalize_channel(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value = if let Some((channel, _)) = parse_message_url(&format!("{}/1", trimmed)) {
        channel
    } else {
        let without_at = trimmed.strip_prefix('@').unwrap_or(trimmed);
        let without_scheme = without_at
            .strip_prefix("https://")
            .or_else(|| without_at.strip_prefix("http://"))
            .unwrap_or(without_at);
        let host_path = without_scheme
            .strip_prefix("www.")
            .unwrap_or(without_scheme);
        let path = host_path
            .strip_prefix("t.me/")
            .or_else(|| host_path.strip_prefix("telegram.me/"))
            .unwrap_or(host_path);
        let channel = path
            .trim_matches('/')
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default();
        if channel.is_empty() || channel == "s" || channel == "c" || channel.starts_with('+') {
            return None;
        }
        channel.to_string()
    };
    Some(value.to_ascii_lowercase())
}

fn channel_is_allowed(username: &str, allowed_channels: &[String]) -> bool {
    allowed_channels.is_empty()
        || allowed_channels
            .iter()
            .filter_map(|channel| normalize_channel(channel))
            .any(|channel| channel == username.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::{
        PersistedSession, describe_code_delivery, describe_next_code_delivery, normalize_channel,
        parse_message_url, parse_source_item_id, tl,
    };
    use grammers_client::session::Session;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

    #[tokio::test]
    async fn persistent_session_restores_dc_keys_and_permissions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("telegram.session");
        let option = super::DcOption {
            id: 5,
            ipv4: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 443),
            ipv6: SocketAddrV6::new(Ipv6Addr::LOCALHOST, 443, 0, 0),
            auth_key: Some([0x5a; 256]),
        };

        let session = PersistedSession::open(&path).unwrap();
        session.set_home_dc_id(5).await.unwrap();
        session.set_dc_option(&option).await.unwrap();
        drop(session);

        let restored = PersistedSession::open(&path).unwrap();
        assert_eq!(restored.home_dc_id().unwrap(), 5);
        assert_eq!(restored.dc_option(5).unwrap(), Some(option));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "Telegram authorization keys must stay private");
        }
    }

    #[test]
    fn describes_telegram_code_delivery_methods() {
        let sms =
            tl::enums::auth::SentCodeType::Sms(tl::types::auth::SentCodeTypeSms { length: 5 });
        assert_eq!(describe_code_delivery(&sms), "по SMS");
        assert_eq!(
            describe_next_code_delivery(&tl::enums::auth::CodeType::FragmentSms),
            "SMS через Fragment"
        );
        assert_eq!(
            describe_next_code_delivery(&tl::enums::auth::CodeType::Call),
            "телефонный звонок"
        );
    }

    #[test]
    fn parses_public_message_urls() {
        assert_eq!(
            parse_message_url("https://t.me/artist_channel/12345"),
            Some(("artist_channel".to_string(), 12345))
        );
        assert_eq!(
            parse_message_url("https://t.me/s/artist_channel/12345?single"),
            Some(("artist_channel".to_string(), 12345))
        );
        assert_eq!(
            parse_message_url("http://telegram.me/artist_channel/7/"),
            Some(("artist_channel".to_string(), 7))
        );
    }

    #[test]
    fn rejects_private_and_malformed_message_urls() {
        assert_eq!(parse_message_url("https://t.me/c/123456/77"), None);
        assert_eq!(parse_message_url("https://t.me/+invitehash"), None);
        assert_eq!(parse_message_url("https://t.me/channel/not-a-number"), None);
        assert_eq!(parse_message_url("https://example.com/channel/1"), None);
    }

    #[test]
    fn normalizes_configured_channel_names() {
        assert_eq!(
            normalize_channel("@Artist_Channel"),
            Some("artist_channel".into())
        );
        assert_eq!(
            normalize_channel("https://t.me/Artist_Channel"),
            Some("artist_channel".into())
        );
        assert_eq!(normalize_channel(""), None);
        assert_eq!(normalize_channel("https://t.me/+invite"), None);
    }

    #[test]
    fn parses_internal_message_identifiers() {
        assert_eq!(
            parse_source_item_id("artist_channel:42"),
            Some(("artist_channel".into(), 42))
        );
        assert_eq!(parse_source_item_id("artist_channel:0"), None);
        assert_eq!(parse_source_item_id("broken"), None);
    }
}
