//! Interactive terminal shell over the fetch pipeline.
//!
//! [`App`] is input state only: it never touches the network or the disk, so
//! every screen can be rendered and every key pressed from a test. Work that
//! needs the pipeline is expressed as an [`Action`] and performed by the
//! [`run`] event loop, which dispatches to an isolated pipeline worker.

#[cfg(target_os = "linux")]
mod background;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub use background::{OWNER_ARG, run_owner};
mod journal;
mod library;
mod queue_ui;
mod selection;
mod views;
mod worker;

pub use views::downloads::transfer_line;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
#[cfg(not(target_os = "linux"))]
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::crossterm::event::EventStream;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Paragraph, Tabs};

use crate::config::{self, Config, Credentials, QualityPolicy};
use crate::matching::{GroupKind, ReleaseGroup};
use crate::model::{Candidate, SourceId};
use crate::pipeline::DownloadResult;
use crate::sources::{AuthState, Query, SearchProgress, SearchState, SourceStatus, spotify};
use worker::{
    DownloadLive, DownloadRequest, JobId, Operation, Phase, Stage, Work, WorkerEvent, WorkerHandle,
};

/// How many log lines the in-memory journal keeps.
const LOG_LIMIT: usize = 500;

/// Status text of a job the user cancelled.
pub(crate) const CANCELLED: &str = "отменено";

/// The note a playlist shows while Spotify has no user token.
///
/// Stage 2 brings the user flow; until then the playlist itself stays on screen
/// with its metadata, and only its track list is missing. Exposed so the view
/// and the tests share one wording.
pub const PLAYLIST_LOGIN_NOTE: &str =
    "нужен вход: плейлист раскроется после авторизации Spotify (этап 2)";

/// The screens of the shell, in `Tab` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Search,
    Results,
    Candidates,
    Downloads,
    Library,
    Sources,
    Settings,
    Log,
}

impl Screen {
    /// Every screen, in `Tab` order.
    const ALL: [Screen; 8] = [
        Screen::Search,
        Screen::Results,
        Screen::Candidates,
        Screen::Downloads,
        Screen::Library,
        Screen::Sources,
        Screen::Settings,
        Screen::Log,
    ];

    /// Russian tab title (user-facing).
    pub fn title(self) -> &'static str {
        match self {
            Screen::Search => "Поиск",
            Screen::Results => "Результаты",
            Screen::Candidates => "Кандидаты",
            Screen::Downloads => "Загрузки",
            Screen::Library => "Библиотека",
            Screen::Sources => "Источники",
            Screen::Settings => "Настройки",
            Screen::Log => "Журнал",
        }
    }

    /// The keys that do something on this screen, written for one terminal row.
    ///
    /// A single global hint line would not fit 80 columns, so each screen names
    /// only its own actions; `?` lists the whole set. Every line is kept under
    /// 80 columns so nothing is clipped at the terminal edge.
    pub fn footer_hint(self) -> &'static str {
        match self {
            Screen::Search => "Enter поиск · Esc команды · Tab экраны",
            Screen::Results => {
                "↑↓ выбор · Space метка · Enter открыть · d скачать · a лучшее · / запрос · ?"
            }
            Screen::Candidates => {
                "↑↓ сравнить · Enter скачать по порядку · Esc назад · Tab экраны · ? справка"
            }
            #[cfg(target_os = "linux")]
            Screen::Downloads => {
                "↑↓ трек · p пауза · P все · ! первым · x отмена · B в фон · ? помощь · q выход"
            }
            #[cfg(not(target_os = "linux"))]
            Screen::Downloads => {
                "↑↓ трек · p пауза · P все · ! первым · x отмена · r повтор · ? помощь · q выход"
            }
            Screen::Library => {
                "s скан · f фильтр · Space метка · u проверить · a применить · o оригинал · ?"
            }
            Screen::Sources => {
                "↑↓ выбор · Space вкл/выкл · c обновить статус · Tab сохранить · ? справка"
            }
            Screen::Settings => {
                "↑↓ выбор · Space источник · p качество · e путь · Tab сохранить · q выход"
            }
            Screen::Log => {
                "f категория · / фильтр · Esc сброс · ↑↓ PgUp/PgDn · Tab экраны · q выход"
            }
        }
    }

    /// Position of the screen in [`Screen::ALL`].
    fn ordinal(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }

    // Search has no list cursor; Downloads and Sources have their own highlights.
    fn cursor_slot(self) -> usize {
        match self {
            Self::Candidates | Self::Settings | Self::Library | Self::Log => self.ordinal(),
            _ => Self::Results.ordinal(),
        }
    }

    /// Next screen, wrapping around (the `Tab` order).
    pub fn next(self) -> Screen {
        Self::ALL[(self.ordinal() + 1) % Self::ALL.len()]
    }

    /// Previous screen, wrapping around (`Shift+Tab`).
    pub fn previous(self) -> Screen {
        Self::ALL[(self.ordinal() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Scroll offset of one panel, clamped against the length of its list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollState {
    pub offset: usize,
    /// Panel height in rows; written by the event loop, read by the views.
    pub viewport: usize,
}

impl ScrollState {
    /// A scroll state at the top of an empty list.
    pub fn new() -> ScrollState {
        ScrollState {
            offset: 0,
            viewport: 0,
        }
    }

    /// Returns to the top of the list; the viewport is left alone.
    pub fn reset(&mut self) {
        self.offset = 0;
    }

    /// Moves by `delta` rows, clamped to `0..=len - 1`.
    pub fn scroll_by(&mut self, delta: isize, len: usize) {
        let limit = len.saturating_sub(1);
        let next = if delta.is_negative() {
            self.offset.saturating_sub(delta.unsigned_abs())
        } else {
            self.offset.saturating_add(delta as usize)
        };
        self.offset = next.min(limit);
    }

    /// Offset as the `u16` the ratatui scrollbar state takes.
    pub fn position(&self) -> u16 {
        u16::try_from(self.offset).unwrap_or(u16::MAX)
    }
}

/// One row of the Downloads screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadItem {
    pub title: String,
    pub source: SourceId,
    pub state: String,
    pub transferred: u64,
    pub total: Option<u64>,
    pub speed: Option<u64>,
    pub detail: Option<String>,
}

/// One line of the in-memory journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub level: String,
    pub message: String,
}

/// Work the event loop must perform; `on_key` is synchronous, the pipeline is not.
///
/// `Eq` is not derivable: `DownloadRanked` carries candidates, and a candidate
/// compares with `PartialEq` only (its release has a float duration).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    Search,
    Expand,
    CancelExpand(JobId),
    CheckSources,
    DownloadMarked,
    DownloadBest,
    /// Downloads the ranked candidates Expand produced for `index`.
    ///
    /// The pending-download intent consumes the Expand outcome: the download
    /// reuses the ranked list instead of querying the sources a second time.
    DownloadRanked {
        index: usize,
        candidates: Vec<Candidate>,
    },
    Library(library::Task),
    Manage(Operation),
    SaveConfig,
}

/// What `Enter` on Results does for the selected group.
///
/// Exposed so a test can pin the branching without starting a worker: the
/// screen-level decision is pure, the pipeline call is not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnterPlan {
    /// A single release: expand it into ranked candidates, as before.
    Candidates,
    /// An album or playlist container: resolve its track list.
    Container(GroupKind),
    /// A Spotify playlist while Spotify has no user token: show the note
    /// instead of asking the source for tracks it would refuse to give.
    LoginRequired,
}

/// Where a Downloads row came from: which job owns it and which item it maps to.
#[derive(Clone, Debug)]
struct DownloadRow {
    primary: crate::model::Release,
    policy: QualityPolicy,
    library: PathBuf,
    stage: Stage,
    schedule: crate::queue::Schedule,
    job: JobId,
    row: u64,
    index: usize,
    /// Attempt applied last; older attempts are stale and must not paint.
    attempt: u64,
    /// Set only during a transfer. Reading the watch channel again must not renew it.
    transfer_at: Option<Instant>,
    /// A terminal outcome was applied; live snapshots are ignored afterwards.
    done: bool,
}

/// How a job ended. Every variant clears the busy state of its job.
#[derive(Clone, Debug)]
enum Terminal {
    /// The work ran to completion, whatever the per-row outcome.
    Done,
    /// The user cancelled; never reported as success.
    Cancelled,
    /// The work failed; the message is shown and journalled.
    Failed(String),
}

impl Terminal {
    /// The message logged and shown for this outcome; `None` for success.
    fn message(&self) -> Option<String> {
        match self {
            Terminal::Done => None,
            Terminal::Cancelled => Some(CANCELLED.into()),
            Terminal::Failed(error) => Some(error.clone()),
        }
    }
}

/// Everything the shell knows: the screens read it, the event loop fills it.
#[derive(Clone, Debug)]
pub struct App {
    pub screen: Screen,
    pub query: String,
    pub groups: Vec<ReleaseGroup>,
    pub selected: usize,
    saved_cursors: [usize; Screen::ALL.len()],
    /// Index into `groups` of the release shown on the Candidates screen.
    ///
    /// `selected` is the candidate cursor while Candidates is on screen, so the
    /// expanded release needs an index of its own.
    pub expanded: Option<usize>,
    /// True when Spotify holds a user token, so playlists can be resolved.
    ///
    /// Client credentials alone are enough for albums; only playlists need the
    /// user flow of stage 2. The flag is the shell's view of that difference,
    /// because `SourceStatus` reports both token kinds as `AuthState::Ok`.
    pub spotify_user: bool,
    /// Index of the container whose tracks were inserted into `groups`, with
    /// the number of inserted rows; `None` while no album or playlist is open.
    expanded_container: Option<(usize, usize)>,
    pub candidates: Vec<Candidate>,
    /// Candidates the ranking threw away in the last Expand, each with its
    /// reason; shown on the Candidates screen so a loss is auditable.
    pub rejected: Vec<(Candidate, String)>,
    /// Group index of a DownloadBest issued from Results, waiting for Expand.
    ///
    /// `Some` while the Expand started by `a` is in flight; the completion
    /// consumes it and starts the download of the ranked candidates instead of
    /// switching to the Candidates screen.
    pub pending_download: Option<usize>,
    pub downloads: Vec<DownloadItem>,
    library: library::Library,
    pub log: Vec<LogEntry>,
    journal: journal::JournalFilter,
    pub config: Config,
    pub status: Vec<SourceStatus>,
    pub results_scroll: ScrollState,
    pub downloads_scroll: ScrollState,
    /// Highlighted Downloads row; `None` until the list has an item to show.
    pub downloads_selected: Option<usize>,
    /// Highlighted Sources row; the list is taller than a short terminal.
    pub sources_selected: usize,
    pub should_quit: bool,
    #[cfg(target_os = "linux")]
    detach: background::Detach,
    pub(crate) marked: BTreeSet<usize>,
    pub(crate) pending: Vec<Action>,
    pub(crate) editing: bool,
    /// Esc keeps Search in command mode until `/` explicitly resumes input.
    search_command_mode: bool,
    results_query: String,
    input_error: Option<String>,
    editing_results: bool,
    selection_warning: Option<&'static str>,
    pub(crate) dirty: bool,
    pub(crate) help: bool,
    next_job: JobId,
    search_job: Option<JobId>,
    search_progress: Option<Vec<SearchProgress>>,
    /// Groups the last search partial held, while a search is running; the
    /// footer counter reads it.
    search_found: Option<usize>,
    expand_job: Option<(JobId, JobId, usize, ReleaseGroup)>,
    /// The container expand in flight, if any: its job, the results generation,
    /// the container index and the group it was started for.
    container_job: Option<(JobId, JobId, usize, ReleaseGroup)>,
    /// Candidates the last expand partial held, while an expand is running;
    /// the footer counter reads it.
    expand_found: Option<usize>,
    expand_in_background: bool,
    results_generation: JobId,
    queue_paused: bool,
    prompts: VecDeque<worker::LossyPrompt>,
    deferred: BTreeMap<u64, worker::LossyPrompt>,
    download_rows: Vec<DownloadRow>,
    sources_job: Option<JobId>,
    activity: String,
    /// Terminal note of the last finished job; shown when nothing is running.
    note: String,
}

impl App {
    /// A fresh shell on the Search screen; performs no I/O.
    pub fn new(config: Config) -> App {
        App {
            screen: Screen::Search,
            query: String::new(),
            groups: Vec::new(),
            selected: 0,
            saved_cursors: [0; Screen::ALL.len()],
            expanded: None,
            spotify_user: false,
            expanded_container: None,
            candidates: Vec::new(),
            rejected: Vec::new(),
            pending_download: None,
            downloads: Vec::new(),
            library: library::Library::new(config.library.original),
            log: Vec::new(),
            journal: journal::JournalFilter::default(),
            config,
            status: Vec::new(),
            results_scroll: ScrollState::new(),
            downloads_scroll: ScrollState::new(),
            downloads_selected: None,
            sources_selected: 0,
            should_quit: false,
            #[cfg(target_os = "linux")]
            detach: background::Detach::Attached,
            marked: BTreeSet::new(),
            pending: Vec::new(),
            editing: false,
            search_command_mode: false,
            results_query: String::new(),
            input_error: None,
            editing_results: false,
            selection_warning: None,
            dirty: false,
            help: false,
            next_job: 0,
            search_job: None,
            search_progress: None,
            search_found: None,
            expand_job: None,
            container_job: None,
            expand_found: None,
            expand_in_background: false,
            results_generation: 0,
            queue_paused: false,
            prompts: VecDeque::new(),
            deferred: BTreeMap::new(),
            download_rows: Vec::new(),
            sources_job: None,
            activity: String::new(),
            note: String::new(),
        }
    }

    /// One `auth::describe_status` line per entry of `self.status`.
    pub fn source_rows(&self) -> Vec<String> {
        self.status
            .iter()
            .map(crate::auth::describe_status)
            .collect()
    }

    /// The live activity line the footer shows: running phases or the last note.
    pub fn activity_text(&self) -> &str {
        &self.activity
    }

    /// Replaces the status list, keeping the caller's order.
    pub fn set_statuses(&mut self, statuses: Vec<SourceStatus>) {
        let selected = self.status.get(self.sources_selected).map(|s| s.id);
        self.sources_selected = selected
            .and_then(|id| statuses.iter().position(|s| s.id == id))
            .unwrap_or_else(|| self.sources_selected.min(statuses.len().saturating_sub(1)));
        self.status = statuses;
    }

    /// One honest line per source: what it can do here, and what it cannot.
    pub fn status_lines(&self) -> Vec<String> {
        self.status
            .iter()
            .map(|status| self.render_status_line(status.clone()))
            .collect()
    }

    /// Renders one status as `"<id> — <text>"`.
    ///
    /// The text prefers the source's own diagnosis. A detail that names a
    /// network failure is translated, because the resolver message is not
    /// something a user can act on; a missing credential with nothing else to
    /// say becomes "нет авторизации"; and a source that simply works says so
    /// rather than showing an empty line.
    pub fn render_status_line(&self, status: SourceStatus) -> String {
        let text = match status.detail.as_deref() {
            Some(detail) if detail.contains("не резолвится") => {
                "недоступен по сети".to_string()
            }
            Some(detail) => detail.to_string(),
            None if status.auth == AuthState::Missing => "нет авторизации".to_string(),
            None if status.auth == AuthState::Expired => "ключ протух".to_string(),
            None => "доступен".to_string(),
        };
        format!("{} — {text}", status.id.as_str())
    }

    /// `UNTAGGED` for a delivered YouTube file that kept its sidecar, `LOSSY`
    /// for another lossy candidate, `None` for a lossless one.
    ///
    /// The final path of a download is only known to the caller that performed
    /// it, so `downloaded` is `None` wherever the badge is drawn from the
    /// candidate alone.
    pub fn candidate_badge(
        &self,
        candidate: &Candidate,
        downloaded: Option<&Path>,
    ) -> Option<&'static str> {
        if let Some(path) = downloaded
            && crate::youtube::untagged(path)
        {
            return Some("UNTAGGED");
        }
        if !candidate.quality.lossless {
            Some("LOSSY")
        } else {
            None
        }
    }

    /// Handles one key press; performs no I/O and no network access.
    pub fn on_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.kind != KeyEventKind::Press {
            return Ok(());
        }

        #[cfg(target_os = "linux")]
        match self.detach {
            background::Detach::Checking(_) if key.code != KeyCode::Char('q') => return Ok(()),
            _ => self.detach = background::Detach::Attached,
        }

        if let Some(prompt) = self.prompts.front() {
            let allow = match key.code {
                KeyCode::Tab => {
                    self.deferred
                        .extend(self.prompts.drain(..).map(|p| (p.row, p)));
                    self.refresh_activity();
                    return Ok(());
                }
                KeyCode::Char('y' | 'Y' | 'д' | 'Д') => true,
                KeyCode::Char('n' | 'N' | 'н' | 'Н') | KeyCode::Esc | KeyCode::Enter => false,
                KeyCode::Char('q') => {
                    self.should_quit = true;
                    return Ok(());
                }
                _ => return Ok(()),
            };
            self.pending.push(Action::Manage(Operation::Answer(
                prompt.row,
                prompt.generation,
                allow,
            )));
            return Ok(());
        }

        if self.help && matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
            self.help = false;
            return Ok(());
        }
        if self.help
            && matches!(
                self.screen,
                Screen::Downloads | Screen::Log | Screen::Sources | Screen::Library
            )
            && key.code != KeyCode::Char('q')
        {
            return Ok(());
        }

        // Screen navigation stays available even while editing.
        match key.code {
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.switch_screen(self.screen.previous());
                return Ok(());
            }
            KeyCode::BackTab => {
                self.switch_screen(self.screen.previous());
                return Ok(());
            }
            KeyCode::Tab => {
                self.switch_screen(self.screen.next());
                return Ok(());
            }
            _ => {}
        }

        if self.screen == Screen::Log && self.editing {
            self.edit_journal(key.code);
            return Ok(());
        }
        if self.editing || (self.screen == Screen::Search && !self.search_command_mode) {
            self.input_error = None;
            match key.code {
                KeyCode::Char('/') if !self.editing => self.editing = true,
                KeyCode::Char(c) => {
                    self.query.push(c);
                    self.editing = true;
                }
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Esc => {
                    self.editing = false;
                    self.search_command_mode = true;
                    if self.editing_results {
                        self.query.clone_from(&self.results_query);
                        self.switch_screen(Screen::Results);
                    }
                }
                KeyCode::Enter => self.commit_edit(),
                _ => {}
            }
            return Ok(());
        }

        if self.screen == Screen::Library
            && (self.library.confirm.is_some() || key.code == KeyCode::Char('s'))
        {
            self.library_key(key.code);
            return Ok(());
        }

        // Character shortcuts apply only outside text input.
        match key.code {
            KeyCode::Char('q') => {
                self.should_quit = true;
                return Ok(());
            }
            KeyCode::Char('?') => {
                self.help = !self.help;
                return Ok(());
            }
            KeyCode::Char('s') => {
                self.switch_screen(Screen::Settings);
                return Ok(());
            }
            _ => {}
        }

        match self.screen {
            Screen::Search => match key.code {
                KeyCode::Char('/') => {
                    self.search_command_mode = false;
                    self.editing = true;
                }
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Enter => self.commit_edit(),
                _ => {}
            },
            Screen::Results => match key.code {
                KeyCode::Char('/') => {
                    self.switch_screen(Screen::Search);
                    self.query.clone_from(&self.results_query);
                    self.editing = true;
                    self.editing_results = true;
                }
                KeyCode::Enter | KeyCode::Char('a') if self.search_job.is_some() => {}
                KeyCode::Char('d' | 'a') if self.needs_reselection() => {}
                KeyCode::Up => self.move_results_selection(-1),
                KeyCode::Down => self.move_results_selection(1),
                KeyCode::PageUp => {
                    let step = self.page_step();
                    self.scroll_results(-step);
                }
                KeyCode::PageDown => {
                    let step = self.page_step();
                    self.scroll_results(step);
                }
                KeyCode::Home => {
                    let len = self.groups.len() as isize;
                    self.scroll_results(-len);
                }
                KeyCode::End => {
                    let len = self.groups.len() as isize;
                    self.scroll_results(len);
                }
                KeyCode::Enter => match self.enter_plan() {
                    // A Spotify playlist without the user token only explains
                    // why it cannot open; the source would refuse the fetch.
                    Some(EnterPlan::LoginRequired) => self.note_playlist_login(),
                    _ => self.pending.push(Action::Expand),
                },
                KeyCode::Char(' ') => self.toggle_mark(),
                KeyCode::Char('d') => self.pending.push(Action::DownloadMarked),
                KeyCode::Char('a') => {
                    // `a` ranks a single recording; a container has no one
                    // "best" track, so it points at Enter instead of arming a
                    // download that would query the container as a release.
                    match self.enter_plan() {
                        Some(EnterPlan::Container(_)) => self.log_line(
                            "заметка",
                            "альбом или плейлист: Enter раскроет треки, d скачает отмеченные",
                        ),
                        Some(EnterPlan::LoginRequired) => self.note_playlist_login(),
                        _ => {
                            // `a` downloads the best of a release that is not
                            // expanded yet: arm the intent and let Expand
                            // produce the ranked candidates the download reuses.
                            self.pending_download = Some(self.selected);
                            self.pending.push(Action::DownloadBest);
                        }
                    }
                }
                _ => {}
            },
            Screen::Candidates => match key.code {
                KeyCode::Up => self.move_selection(self.candidates.len(), -1),
                KeyCode::Down => self.move_selection(self.candidates.len(), 1),
                KeyCode::PageUp => {
                    let step = self.page_step();
                    self.scroll_results(-step);
                }
                KeyCode::PageDown => {
                    let step = self.page_step();
                    self.scroll_results(step);
                }
                KeyCode::Home => {
                    let len = self.candidates.len() as isize;
                    self.scroll_results(-len);
                }
                KeyCode::End => {
                    let len = self.candidates.len() as isize;
                    self.scroll_results(len);
                }
                KeyCode::Enter | KeyCode::Char('d') => {
                    if self.expand_job.is_some() {
                        self.pending_download = self.expanded;
                    } else if !self.candidates.is_empty() {
                        self.pending.push(Action::DownloadMarked);
                    }
                }
                KeyCode::Esc => {
                    if self.pending_download.is_none()
                        && let Some((job, ..)) = self.expand_job.take()
                    {
                        self.pending.push(Action::CancelExpand(job));
                        self.expand_found = None;
                        self.refresh_activity();
                    }
                    self.expanded = None;
                    self.candidates.clear();
                    self.rejected.clear();
                    self.switch_screen(Screen::Results);
                }
                _ => {}
            },
            Screen::Downloads => match key.code {
                KeyCode::Char(c) => self.queue_key(c),
                KeyCode::Enter => {
                    if let Some(index) = self.downloads_selected
                        && let Some(prompt) = self.deferred.remove(&(index as u64))
                    {
                        self.prompts.push_front(prompt);
                        self.refresh_activity();
                    }
                }
                KeyCode::Up => self.scroll_downloads(-1),
                KeyCode::Down => self.scroll_downloads(1),
                KeyCode::PageUp => {
                    let step = self.page_step();
                    self.scroll_downloads(-step);
                }
                KeyCode::PageDown => {
                    let step = self.page_step();
                    self.scroll_downloads(step);
                }
                KeyCode::Home => {
                    let len = self.downloads.len() as isize;
                    self.scroll_downloads(-len);
                }
                KeyCode::End => {
                    let len = self.downloads.len() as isize;
                    self.scroll_downloads(len);
                }
                _ => {}
            },
            Screen::Library => self.library_key(key.code),
            Screen::Sources => match key.code {
                KeyCode::Char(' ') => {
                    if let Some(status) = self.status.get(self.sources_selected) {
                        self.toggle_source(status.id.as_str().to_owned());
                    }
                }
                KeyCode::Up => self.scroll_sources(-1),
                KeyCode::Down => self.scroll_sources(1),
                KeyCode::PageUp => {
                    let step = self.page_step();
                    self.scroll_sources(-step);
                }
                KeyCode::PageDown => {
                    let step = self.page_step();
                    self.scroll_sources(step);
                }
                KeyCode::Home => {
                    let len = self.status.len() as isize;
                    self.scroll_sources(-len);
                }
                KeyCode::End => {
                    let len = self.status.len() as isize;
                    self.scroll_sources(len);
                }
                KeyCode::Char('c') => {
                    self.pending.push(Action::CheckSources);
                }
                _ => {}
            },
            Screen::Settings => match key.code {
                KeyCode::Char('e') => {
                    self.query = self.config.library.path.display().to_string();
                    self.editing = true;
                }
                KeyCode::Up => self.move_settings_selection(-1),
                KeyCode::Down => self.move_settings_selection(1),
                KeyCode::Char('p') => {
                    let policy = &mut self.config.download.quality_policy;
                    *policy = match *policy {
                        QualityPolicy::Best => QualityPolicy::LosslessOnly,
                        QualityPolicy::LosslessOnly => QualityPolicy::Ask,
                        QualityPolicy::Ask => QualityPolicy::Best,
                    };
                    self.expanded = None;
                    self.candidates.clear();
                    self.rejected.clear();
                    self.dirty = true;
                }
                KeyCode::Char(' ') => {
                    let names = source_names(&self.config);
                    if let Some(name) = names.get(self.selected) {
                        self.toggle_source(name.clone());
                    }
                }
                _ => {}
            },
            Screen::Log => self.journal_key(key.code),
        }

        Ok(())
    }

    /// Points the library at `path`; the file is written when Settings is left.
    pub fn set_library_path(&mut self, path: &str) -> Result<()> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("library path must not be empty"));
        }
        self.config.library.path = PathBuf::from(trimmed);
        self.library = library::Library::new(self.config.library.original);
        self.dirty = true;
        Ok(())
    }

    /// Scrolls the results panel by moving its selection: `ratatui` derives the
    /// first visible row from the selected index, so an offset alone is ignored.
    pub fn scroll_results(&mut self, delta: isize) {
        if self.screen == Screen::Candidates {
            self.move_selection(self.candidates.len(), delta);
        } else {
            self.move_results_selection(delta);
        }
    }

    /// Scrolls the downloads panel by moving its highlight.
    pub fn scroll_downloads(&mut self, delta: isize) {
        let len = self.downloads.len();
        if len == 0 {
            self.downloads_selected = None;
            self.downloads_scroll.offset = 0;
            return;
        }
        let current = self.downloads_selected.unwrap_or(0);
        let next = if delta.is_negative() {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current.saturating_add(delta as usize)
        };
        let next = next.min(len - 1);
        self.downloads_selected = Some(next);
        // The gauge and the scrollbar follow the highlight rather than their own
        // offset, so both stay on the row the user is looking at.
        self.downloads_scroll.offset = next;
    }

    fn cursor(&mut self, screen: Screen) -> &mut usize {
        let slot = screen.cursor_slot();
        if slot == self.screen.cursor_slot() {
            &mut self.selected
        } else {
            &mut self.saved_cursors[slot]
        }
    }

    fn focus(&mut self, screen: Screen) {
        self.saved_cursors[self.screen.cursor_slot()] = self.selected;
        self.screen = screen;
        self.selected = self.saved_cursors[screen.cursor_slot()];
    }

    /// Changes the screen and starts both panels from the top.
    fn switch_screen(&mut self, screen: Screen) {
        if self.dirty
            && self.screen != screen
            && matches!(self.screen, Screen::Settings | Screen::Sources)
        {
            self.pending.push(Action::SaveConfig);
        }
        self.editing = false;
        self.editing_results = false;
        if self.expand_job.is_some() {
            self.expand_in_background = true;
        }
        self.library.confirm = None;
        self.focus(screen);
        if screen == Screen::Library && self.library.job.is_none() {
            self.pending.push(Action::Library(library::Task::List));
        }
        self.results_scroll.reset();
        self.downloads_scroll.reset();
        // Both panels start from the top; the Downloads highlight follows the
        // offset so the gauge and the list cannot disagree.
        self.downloads_selected = if self.downloads.is_empty() {
            None
        } else {
            Some(0)
        };
    }

    /// Appends a Downloads row and keeps the panel highlight inside the list.
    fn push_download(&mut self, item: DownloadItem) {
        self.downloads.push(item);
        let len = self.downloads.len();
        let selected = self.downloads_selected.unwrap_or(len - 1).min(len - 1);
        self.downloads_selected = Some(selected);
        // Keep the public scroll state a mirror of the highlight: the list itself
        // derives its first visible row from the selection.
        self.downloads_scroll.offset = selected;
    }

    fn needs_reselection(&self) -> bool {
        self.selection_warning.is_some() && self.marked.is_empty()
    }

    /// `Space` on the Results screen: mark or unmark the selected group.
    fn toggle_mark(&mut self) {
        if self.selected >= self.groups.len() {
            return;
        }
        self.selection_warning = None;
        if !self.marked.remove(&self.selected) {
            self.marked.insert(self.selected);
        }
    }

    /// What `Enter` on Results would do for the selected row; `None` on an
    /// empty list.
    ///
    /// Pure on purpose: the tests pin the branching by kind without starting a
    /// worker, and `expand_work` asks the same question before it submits work.
    pub fn enter_plan(&self) -> Option<EnterPlan> {
        let group = self.groups.get(self.selected)?;
        Some(self.plan_for(group))
    }

    /// The Enter decision for one group, independent of the cursor.
    fn plan_for(&self, group: &ReleaseGroup) -> EnterPlan {
        match group.kind {
            GroupKind::Release => EnterPlan::Candidates,
            GroupKind::Album => EnterPlan::Container(GroupKind::Album),
            GroupKind::Playlist => {
                // Albums resolve with client credentials alone; playlists need
                // the stage-2 user flow, and asking the source would only make
                // it refuse. Other sources are not gated here.
                if group.primary.source == SourceId::Spotify && !self.spotify_user {
                    EnterPlan::LoginRequired
                } else {
                    EnterPlan::Container(GroupKind::Playlist)
                }
            }
        }
    }

    /// Shows the metadata note for a playlist that needs the user token.
    fn note_playlist_login(&mut self) {
        self.note = PLAYLIST_LOGIN_NOTE.into();
        self.log_line("заметка", PLAYLIST_LOGIN_NOTE);
        self.refresh_activity();
    }

    /// Removes the track rows of the container opened last, if any.
    ///
    /// The block is `expanded_container`: the container index plus how many
    /// rows were inserted right after it. Marks and the cursor are shifted so
    /// they keep naming the same groups; a cursor inside the block collapses
    /// onto the container.
    fn collapse_container(&mut self) {
        let Some((index, count)) = self.expanded_container.take() else {
            return;
        };
        let start = index + 1;
        if start >= self.groups.len() {
            return;
        }
        let end = (start + count).min(self.groups.len());
        self.groups.drain(start..end);
        let removed = end - start;
        self.marked = self
            .marked
            .iter()
            .filter_map(|mark| {
                if *mark < start {
                    Some(*mark)
                } else if *mark >= end {
                    Some(*mark - removed)
                } else {
                    None
                }
            })
            .collect();
        let selected = self.cursor(Screen::Results);
        if *selected >= end {
            *selected -= removed;
        } else if *selected >= start {
            *selected = index;
        }
        if let Some(expanded) = self.expanded {
            self.expanded = if expanded < start {
                Some(expanded)
            } else if expanded >= end {
                Some(expanded - removed)
            } else {
                None
            };
        }
        self.results_scroll.scroll_by(0, self.groups.len());
    }

    /// Inserts resolved container tracks after the container at `index`.
    ///
    /// A playlist marks every inserted row right away: the group download is
    /// the existing `DownloadMarked` over those rows. An album stays unmarked,
    /// so `d` on a track still downloads just that track.
    fn insert_tracks(&mut self, index: usize, tracks: Vec<ReleaseGroup>) {
        let count = tracks.len();
        if count == 0 {
            return;
        }
        let start = index + 1;
        self.marked = self
            .marked
            .iter()
            .map(|mark| if *mark >= start { *mark + count } else { *mark })
            .collect();
        let selected = self.cursor(Screen::Results);
        if *selected >= start {
            *selected += count;
        }
        if let Some(expanded) = self.expanded
            && expanded >= start
        {
            self.expanded = Some(expanded + count);
        }
        self.groups.splice(start..start, tracks);
        self.expanded_container = Some((index, count));
        if self.groups[index].kind == GroupKind::Playlist {
            for offset in 0..count {
                self.marked.insert(start + offset);
            }
        }
        self.results_scroll.scroll_by(0, self.groups.len());
    }

    fn check_search_link(&self) -> Result<()> {
        let Some(url) = Query::from_input(&self.query).url else {
            return Ok(());
        };
        let source = crate::links::Link::parse(&url)?.source;
        let name = source.as_str();
        if crate::sources::enabled_in(&[source], &self.config).is_empty() {
            return Err(anyhow!("Источник {name} отключён"));
        }
        if let Some(status) = self.status.iter().find(|s| s.id == source)
            && !status.capabilities.public_catalogue()
        {
            match status.auth {
                AuthState::Missing => return Err(anyhow!("{name}: нет авторизации")),
                AuthState::Expired => return Err(anyhow!("{name}: войдите снова")),
                _ => {}
            }
        }
        Ok(())
    }

    fn commit_edit(&mut self) {
        self.editing = false;
        if self.screen == Screen::Search {
            if self.query.trim().is_empty() {
                self.editing = true;
                return;
            }
            if let Err(err) = self.check_search_link() {
                self.editing = true;
                self.input_error = Some(err.to_string());
                return;
            }
            self.search_command_mode = true;
            self.results_query.clone_from(&self.query);
            self.switch_screen(Screen::Results);
            self.pending.push(Action::Search);
            return;
        }
        // The new path becomes an unsaved change; `switch_screen` writes it when
        // Settings is left, so Enter alone never touches the real config file.
        let path = self.query.clone();
        match self.set_library_path(&path) {
            Ok(()) => self.query.clear(),
            Err(err) => {
                tracing::warn!(error = %err, "library path rejected");
                self.log_line("ошибка", err.to_string());
            }
        }
    }

    /// Moves the selection inside `0..len`.
    ///
    /// The panels derive their first visible row from this index while rendering
    /// (`ratatui` re-computes it from `selected`), so navigation touches no
    /// scroll state — Settings and Log therefore cannot move the results panel.
    fn move_selection(&mut self, len: usize, delta: isize) {
        if len == 0 {
            self.selected = 0;
            return;
        }
        let next = if delta.is_negative() {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected.saturating_add(delta as usize)
        };
        self.selected = next.min(len - 1);
    }

    /// `Up`/`Down` on Results: moving the cursor forgets the opened release.
    fn move_results_selection(&mut self, delta: isize) {
        let previous = self.selected;
        self.move_selection(self.groups.len(), delta);
        if self.selected != previous {
            self.selection_warning = None;
        }
        self.expanded = None;
    }

    fn page_step(&self) -> isize {
        match self.results_scroll.viewport {
            0 => 10,
            viewport if self.screen != Screen::Downloads => viewport as isize,
            viewport if viewport > 1 => (viewport - 1) as isize,
            _ => 10,
        }
    }

    /// `Up`/`Down` on the Sources screen: move the highlight over the sources.
    ///
    /// The list of sources is taller than a short terminal, so the highlight is
    /// what keeps the lower sources reachable.
    pub fn scroll_sources(&mut self, delta: isize) {
        let len = self.status.len();
        if len == 0 {
            self.sources_selected = 0;
            return;
        }
        let current = self.sources_selected;
        let next = if delta.is_negative() {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current.saturating_add(delta as usize)
        };
        self.sources_selected = next.min(len - 1);
    }

    /// Moves the Settings selection over the source toggles.
    fn move_settings_selection(&mut self, delta: isize) {
        let len = source_names(&self.config).len();
        self.move_selection(len, delta);
    }

    fn toggle_source(&mut self, name: String) {
        let mut enabled = if self.config.sources.enabled.is_empty() {
            source_names(&self.config)
        } else {
            self.config.sources.enabled.clone()
        };
        if enabled.contains(&name) {
            enabled.retain(|entry| *entry != name);
            if !enabled.iter().any(|id| SourceId::from_str(id).is_some()) {
                self.note = "Нельзя отключить последний источник".into();
                self.refresh_activity();
                return;
            }
        } else {
            enabled.push(name);
        }
        self.config.sources.enabled = enabled;
        self.dirty = true;
        self.note = "Источники изменены · Tab сохранить".into();
        if self.pending_download.is_none()
            && let Some((job, ..)) = self.expand_job.take()
        {
            self.pending.push(Action::CancelExpand(job));
            self.expand_found = None;
        }
        self.expanded = None;
        self.candidates.clear();
        self.rejected.clear();
        self.refresh_activity();
    }
}

/// Source names offered as toggles on the Settings screen.
///
/// Derived from [`SourceId::ALL`], so a source added to the enum cannot be
/// silently missing from the screen, plus any extra names the config carries.
/// Selection itself stays in [`sources::enabled_in`].
pub(crate) fn source_names(config: &Config) -> Vec<String> {
    let mut names: Vec<String> = SourceId::ALL
        .iter()
        .map(|id| id.as_str().to_string())
        .collect();
    for name in &config.sources.enabled {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

/// Correct Russian plural form for countable nouns: `1 источник`, `3 источника`.
///
/// Picks one of three genitive forms by the last digits of `count`, the usual
/// rule that keeps the footer's source count grammatical for any number.
fn plural_ru<'a>(count: usize, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let last = count % 10;
    let last_two = count % 100;
    if last == 1 && last_two != 11 {
        one
    } else if (2..=4).contains(&last) && !(12..=14).contains(&last_two) {
        few
    } else {
        many
    }
}

/// Draws the tabs, the current screen, the footer and the help overlay.
pub fn render(frame: &mut Frame, app: &App) {
    render_frame(frame, app);
}

fn render_live(frame: &mut Frame, app: &mut App) {
    app.downloads_scroll.viewport = frame.area().height.saturating_sub(3).into();
    app.results_scroll.viewport = render_frame(frame, app);
}

fn render_frame(frame: &mut Frame, app: &App) -> usize {
    let area = frame.area();
    let [tabs_area, body, footer_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(2),
    ])
    .areas(area);

    let titles: Vec<Line> = Screen::ALL
        .iter()
        .map(|screen| {
            let title = screen.title();
            if *screen == app.screen {
                Line::from(format!("[{title}]"))
            } else {
                Line::from(title)
            }
        })
        .collect();
    let tab_width = titles.iter().map(Line::width).sum::<usize>() + 3 * titles.len() - 1;
    let active = Style::new().add_modifier(Modifier::REVERSED);
    if tab_width <= usize::from(tabs_area.width) {
        let tabs = Tabs::new(titles)
            .select(app.screen.ordinal())
            .divider(" ")
            .highlight_style(active);
        frame.render_widget(tabs, tabs_area);
    } else {
        let current = format!(
            "[{}] {}/{}",
            app.screen.title(),
            app.screen.ordinal() + 1,
            Screen::ALL.len()
        );
        frame.render_widget(Line::styled(current, active), tabs_area);
    }

    let mut viewport = usize::from(body.height);
    match app.screen {
        Screen::Search | Screen::Results if area.width < 36 || area.height < 9 => {
            frame.render_widget(Paragraph::new("Увеличьте окно до 40×12"), body);
        }
        Screen::Search => views::search::render(frame, body, app),
        Screen::Results => viewport = views::results::render(frame, body, app),
        Screen::Candidates => viewport = views::candidates::render(frame, body, app),
        Screen::Downloads => views::downloads::render(frame, body, app),
        Screen::Library => viewport = views::library::render(frame, body, app),
        Screen::Sources => viewport = views::sources::render(frame, body, app),
        Screen::Settings => views::settings::render(frame, body, app),
        Screen::Log => viewport = views::log::render(frame, body, app),
    }

    let width = usize::from(footer_area.width);
    // The context hint names only the keys for this screen, so it fits 80
    // columns; the global line it replaces was 140 and clipped its tail.
    let hint = match (app.screen, width) {
        (Screen::Search, _) if app.editing_results => "Enter поиск · Esc к результатам",
        (Screen::Search, _) if app.search_command_mode && !app.editing => {
            "/ ввод · Enter поиск · ? · q выход"
        }
        (Screen::Results, _) if app.selection_warning.is_some() => {
            app.selection_warning.unwrap_or_default()
        }
        (Screen::Results, 0..64) if app.search_job.is_some() => {
            "d скачать · Enter и a после поиска"
        }
        (Screen::Results, _) if app.search_job.is_some() => {
            "Enter и a после поиска · Space метка · d скачать · / запрос · ?"
        }
        (Screen::Results, 0..76) => "↑↓ выбор · Space метка · Enter трек · ?",
        (Screen::Candidates, 0..76) => "↑↓ сравнить · Enter скачать · Esc назад",
        (Screen::Library, 0..76) => "s скан · u план · a применить · ?",
        (Screen::Sources, 0..74) => "Space вкл · c статус · Tab сохранить",
        (Screen::Log, _) if app.editing => "Enter применить · Esc отменить",
        (Screen::Log, 0..74) => "f категория · / фильтр · Esc сброс",
        (Screen::Downloads, 0..36) => "p пауза · ? помощь",
        #[cfg(target_os = "linux")]
        (Screen::Downloads, 36..80) => "p пауза · B в фон · ? помощь · q выход",
        #[cfg(not(target_os = "linux"))]
        (Screen::Downloads, 36..80) => "p пауза · P все · ? помощь · q выход",
        _ => app.screen.footer_hint(),
    };
    let hint = views::truncate(hint, width);
    // Middle-elide keeps the live activity (always last) visible when the
    // library path is long: cutting the centre preserves both edges.
    let count = views::search::enabled(app).len();
    let sources = format!(
        "{} {}",
        count,
        plural_ru(count, "источник", "источника", "источников"),
    );
    let status = [
        format!("библиотека {}", app.config.library.path.display()),
        sources,
        app.activity.clone(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    #[cfg(target_os = "linux")]
    let status = match app.detach {
        background::Detach::Checking(_) => "Проверяю очередь перед выходом в фон".into(),
        background::Detach::Refused(reason) => reason.into(),
        background::Detach::Attached => status,
    };
    let status = if app.screen == Screen::Log {
        app.journal_status()
    } else {
        status
    };
    let footer = vec![
        Line::styled(hint, views::hint_style()),
        Line::styled(views::truncate_middle(&status, width), views::hint_style()),
    ];
    frame.render_widget(Paragraph::new(footer), footer_area);

    if app.help && app.screen == Screen::Downloads {
        views::downloads::help(frame, area);
    } else if app.help {
        render_help(frame, area);
    }
    if let Some(prompt) = app.prompts.front() {
        let width = area.width.min(76);
        let height = area.height.min(6);
        let card = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };
        let inner = usize::from(width.saturating_sub(2));
        let lines = vec![
            Line::from(views::truncate(&prompt.track, inner)),
            Line::from(views::truncate(&prompt.reason, inner)),
            Line::from(views::truncate(&prompt.offer, inner)),
            Line::from(if inner < 56 {
                "y да · n нет · Tab позже · q выход"
            } else {
                "y да · n / Esc / Enter нет · Tab позже · q выход"
            }),
        ];
        let block = Block::bordered().title("Разрешить lossy для трека?");
        frame.render_widget(Clear, card);
        frame.render_widget(Paragraph::new(lines).block(block), card);
    }
    viewport
}

/// The `?` overlay: every key on one card.
fn render_help(frame: &mut Frame, area: Rect) {
    let [_, middle, _] = Layout::vertical([
        Constraint::Percentage(15),
        Constraint::Percentage(70),
        Constraint::Percentage(15),
    ])
    .areas(area);
    let [_, card, _] = Layout::horizontal([
        Constraint::Percentage(15),
        Constraint::Percentage(70),
        Constraint::Percentage(15),
    ])
    .areas(middle);

    let keys = vec![
        Line::from("Tab / Shift+Tab — переключение экранов"),
        Line::from("/ — ввод запроса, Enter — поиск или раскрытие"),
        Line::from("Space — отметить релиз, d — скачать отмеченное"),
        Line::from("a — скачать лучшее, c — проверить источники"),
        Line::from("e — правка пути библиотеки, s — настройки"),
        Line::from("↑↓ — прокрутка списков, PgUp/PgDn — страница"),
        Line::from("Библиотека: s скан, r перечитать, f фильтр"),
        Line::from("u проверить выбор, U весь фильтр, a применить"),
        Line::from("o судьба оригинала, Esc сбросить отметки"),
        Line::from("Источники: Space вкл/выкл, c статус"),
        Line::from("Журнал: f категория, / фильтр, Esc сброс"),
        Line::from("Загрузки: p пауза/пуск, P вся очередь"),
        Line::from("! первым в очереди, x отмена, r повтор"),
        #[cfg(target_os = "linux")]
        Line::from("Загрузки: B продолжить в фоне и выйти"),
        Line::from("? — эта справка, q — выход"),
    ];
    frame.render_widget(Clear, card);
    frame.render_widget(
        Paragraph::new(keys).block(Block::bordered().title("Помощь")),
        card,
    );
}

/// Runs the shell; the UI never owns a Pipeline or awaits a network operation.
pub async fn run(config: Config) -> Result<()> {
    #[cfg(target_os = "linux")]
    return background::connect(config).await;

    #[cfg(not(target_os = "linux"))]
    {
        let (mut app, mut worker) = open_session(config)?;
        let mut terminal = ratatui::try_init()?;
        let outcome = event_loop(&mut terminal, &mut app, &mut worker).await;
        ratatui::restore();
        outcome
    }
}

fn open_session(config: Config) -> Result<(App, WorkerHandle)> {
    let credentials = Credentials::load_from(&config::config_dir())?;
    // A user refresh token is what lets Spotify resolve playlists; client
    // credentials alone are enough for albums and single tracks.
    let spotify_user = credentials
        .spotify
        .as_ref()
        .is_some_and(|spotify| !spotify.refresh_token.trim().is_empty());
    let store = crate::queue::Store::open(&config::state_path())?;
    let jobs = crate::queue::restore(&store.db, &config)?;
    let mut worker = worker::start(config.clone(), credentials)?;
    worker.queue = Some(store);
    let mut app = App::new(config);
    app.spotify_user = spotify_user;
    restore_queue(&mut app, &worker, jobs)?;
    Ok((app, worker))
}

fn restore_queue(app: &mut App, worker: &WorkerHandle, jobs: Vec<crate::queue::Job>) -> Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }
    app.next_job += 1;
    let job = app.next_job;
    let mut pending = Vec::new();
    for saved in jobs {
        let source = saved.release.source;
        if saved.available
            && matches!(
                saved.state.as_str(),
                "pending" | "paused" | "failed" | "skipped"
            )
        {
            let group = ReleaseGroup {
                primary: saved.release,
                members: Vec::new(),
                sources: vec![source],
                kind: GroupKind::Release,
            };
            let (row, title, source) = stage_row(app, job, &group);
            let stage = match saved.state.as_str() {
                "paused" => Stage::Paused,
                "failed" | "skipped" => Stage::Failed,
                _ => Stage::Pending,
            };
            let entry = app.download_rows.last_mut().unwrap();
            entry.policy = saved.policy;
            entry.stage = stage;
            entry.schedule = saved.schedule;
            entry.done = stage == Stage::Failed;
            let item = &mut app.downloads[row as usize];
            item.detail = saved.detail;
            item.state = match saved.state.as_str() {
                "paused" => "пауза",
                "skipped" if item.detail.as_deref() == Some("отказ от lossy") => "пропущено",
                "skipped" => "не добыто",
                "failed" => "ошибка",
                _ => "ожидание",
            }
            .into();
            pending.push(DownloadRequest {
                schedule: saved.schedule,
                stage,
                queue_id: Some(saved.id),
                restored: true,
                policy: saved.policy,
                sources: app.config.sources.clone(),
                row,
                title,
                source,
                group,
                candidates: None,
            });
            continue;
        }
        let state = match saved.state.as_str() {
            "completed" => "готово",
            "cancelled" => CANCELLED,
            "skipped" => "не добыто",
            "paused" => "пауза",
            "conflict" => "конфликт",
            _ => "ошибка",
        };
        app.push_download(DownloadItem {
            title: format!("{} — {}", saved.release.artist, saved.release.title),
            source,
            state: state.into(),
            transferred: saved.size.unwrap_or_default(),
            total: saved.size,
            speed: None,
            detail: saved.detail,
        });
    }
    if let Some(first) = pending
        .iter()
        .find(|r| r.stage == Stage::Pending)
        .or_else(|| pending.first())
    {
        app.downloads_selected = Some(first.row as usize);
        app.downloads_scroll.offset = first.row as usize;
        app.log_line(
            "загрузка",
            format!("восстановлено заданий: {}", pending.len()),
        );
        worker.submit(
            job,
            Work::Downloads(pending, app.config.library.path.clone()),
        )?;
        app.refresh_activity();
    }
    Ok(())
}

enum UiEvent {
    Key(KeyEvent),
    Tick,
    Worker(Option<WorkerEvent>),
}

#[cfg(any(test, not(target_os = "linux")))]
async fn select_event(
    input: impl std::future::Future<Output = Option<std::io::Result<Event>>>,
    tick: impl std::future::Future<Output = ()>,
    worker: impl std::future::Future<Output = Option<WorkerEvent>>,
) -> Option<UiEvent> {
    tokio::select! {
        event = input => match event {
            Some(Ok(Event::Key(key))) => Some(UiEvent::Key(key)),
            Some(Ok(_)) => Some(UiEvent::Tick),
            Some(Err(err)) => { tracing::warn!(error = %err, "terminal event stream failed"); Some(UiEvent::Tick) },
            None => None,
        },
        event = worker => Some(UiEvent::Worker(event)),
        _ = tick => Some(UiEvent::Tick),
    }
}

// Both the real event loop and deterministic test driver use this reducer/dispatch.
fn step(app: &mut App, worker: &WorkerHandle, event: UiEvent) -> Result<()> {
    match event {
        UiEvent::Key(key) => app.on_key(key)?,
        UiEvent::Tick => {}
        UiEvent::Worker(Some(event)) => app.apply_worker_event(event),
        UiEvent::Worker(None) => app.worker_failed("исполнитель отключился".into()),
    }
    for snapshot in worker.live.borrow().values() {
        app.apply_live(Some(*snapshot));
    }
    if !app.should_quit {
        for action in std::mem::take(&mut app.pending) {
            apply_action(app, worker, action);
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn event_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    worker: &mut WorkerHandle,
) -> Result<()> {
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let mut live = worker.live.clone();
    let mut connected = true;
    while !app.should_quit {
        terminal.draw(|frame| render_live(frame, app))?;
        let event = tokio::select! {
            event = select_event(
                events.next(),
                async {
                    tick.tick().await;
                },
                async {
                    if connected {
                        worker.events.recv().await
                    } else {
                        std::future::pending().await
                    }
                },
            ) => event,
            // A fresh transfer snapshot wakes the loop without a terminal event.
            Ok(()) = live.changed(), if connected => {
                // Mark the change seen on this receiver, or `changed()` would
                // resolve again forever; `step` reads the value itself.
                let _ = live.borrow_and_update();
                Some(UiEvent::Tick)
            }
        };
        let Some(event) = event else {
            break;
        };
        if matches!(event, UiEvent::Worker(None)) {
            connected = false;
        }
        step(app, worker, event)?;
    }
    Ok(())
}

fn apply_action(app: &mut App, worker: &WorkerHandle, action: Action) {
    app.next_job += 1;
    let id = app.next_job;
    let work = match action {
        Action::Search => {
            if let Some(old) = app.search_job.take() {
                worker.cancel(old);
            }
            if let Some((old, ..)) = app.expand_job.take() {
                worker.cancel(old);
            }
            if let Some((old, ..)) = app.container_job.take() {
                worker.cancel(old);
            }
            app.search_job = Some(id);
            app.search_progress = None;
            app.results_generation = id;
            app.groups.clear();
            app.marked.clear();
            app.selection_warning = None;
            *app.cursor(Screen::Results) = 0;
            *app.cursor(Screen::Candidates) = 0;
            app.results_scroll.reset();
            app.expanded = None;
            app.expanded_container = None;
            app.candidates.clear();
            app.rejected.clear();
            app.pending_download = None;
            app.search_found = None;
            let query = Query::from_input(&app.query);
            Some(Work::Search(query, app.config.sources.clone()))
        }
        Action::Expand => {
            // An explicit Expand answers to the user, not to a pending download.
            app.pending_download = None;
            expand_work(app, worker, id)
        }
        Action::CancelExpand(job) => {
            worker.cancel(job);
            return;
        }
        Action::DownloadBest if app.screen == Screen::Results => {
            // The intent was armed in `on_key`; the Expand it starts is consumed
            // by the download. Any bail-out here disarms it again.
            // A container has no single "best" track: never arm a download for
            // it, whatever key got here.
            match app.enter_plan() {
                Some(EnterPlan::Container(_)) => {
                    app.pending_download = None;
                    app.log_line(
                        "заметка",
                        "альбом или плейлист: Enter раскроет треки, d скачает отмеченные",
                    );
                    return;
                }
                Some(EnterPlan::LoginRequired) => {
                    app.pending_download = None;
                    app.note_playlist_login();
                    return;
                }
                _ => {}
            }
            let work = expand_work(app, worker, id);
            if work.is_none() {
                app.pending_download = None;
            }
            work
        }
        Action::DownloadMarked | Action::DownloadBest => {
            let candidates_screen = app.screen == Screen::Candidates;
            let indices = if candidates_screen {
                app.expanded.into_iter().collect::<Vec<_>>()
            } else if action == Action::DownloadBest || app.marked.is_empty() {
                vec![app.selected]
            } else {
                app.marked.iter().copied().collect()
            };
            let mut requests = Vec::new();
            let mut duplicate = false;
            let mut saw_container = false;
            for index in indices {
                let Some(group) = app.groups.get(index).cloned() else {
                    continue;
                };
                // A container is a list of tracks, not a downloadable release:
                // its tracks arrived as their own rows and are marked (playlist)
                // or picked one by one (album). Never query it as a release.
                if group.kind != GroupKind::Release {
                    saw_container = true;
                    continue;
                }
                if app.select_duplicate(&group) {
                    duplicate = true;
                    continue;
                }
                let (row, title, source) = stage_row(app, id, &group);
                requests.push(DownloadRequest {
                    schedule: crate::queue::Schedule::default(),
                    stage: Stage::Pending,
                    queue_id: None,
                    restored: false,
                    policy: app.config.download.quality_policy,
                    sources: app.config.sources.clone(),
                    row,
                    title,
                    source,
                    group,
                    candidates: candidates_screen.then(|| app.candidates.clone()),
                });
            }
            if requests.is_empty() {
                if duplicate {
                    return;
                }
                if saw_container {
                    app.log_line(
                        "заметка",
                        "контейнер: Enter раскроет треки, отметьте их и нажмите d",
                    );
                } else {
                    app.log_line("ошибка", "нечего качать");
                }
                return;
            }
            Some(Work::Downloads(requests, app.config.library.path.clone()))
        }
        Action::DownloadRanked { index, candidates } => {
            app.pending_download = None;
            let Some(group) = app.groups.get(index).cloned() else {
                return;
            };
            if app.select_duplicate(&group) {
                return;
            }
            let (row, title, source) = stage_row(app, id, &group);
            let request = DownloadRequest {
                schedule: crate::queue::Schedule::default(),
                stage: Stage::Pending,
                queue_id: None,
                restored: false,
                policy: app.config.download.quality_policy,
                sources: app.config.sources.clone(),
                row,
                title,
                source,
                group,
                // The ranked list Expand produced: no second source query.
                candidates: Some(candidates),
            };
            Some(Work::Downloads(
                vec![request],
                app.config.library.path.clone(),
            ))
        }
        Action::CheckSources => {
            if app.sources_job.is_some() {
                return;
            }
            app.sources_job = Some(id);
            Some(Work::CheckSources)
        }
        Action::Library(task) => {
            if app.library.job.is_some() {
                return;
            }
            app.library.job = Some(id);
            app.library.note = match task {
                library::Task::List => "Чтение индекса…",
                library::Task::Scan => "Сканирование…",
                library::Task::Preview(_) => "Проверка улучшений…",
                library::Task::Apply(..) => "Обновление файлов…",
            }
            .into();
            Some(Work::Library(Box::new(app.config.clone()), task))
        }
        Action::Manage(op) => {
            match (op, worker.manage(op)) {
                #[cfg(target_os = "linux")]
                (Operation::Background(sent), Ok(())) => {
                    app.detach = background::Detach::Checking(sent);
                }
                (Operation::Answer(..), Ok(())) => {
                    app.prompts.pop_front();
                }
                (_, Ok(())) => {}
                (_, Err(error)) => app.apply_worker_event(WorkerEvent::Notice(error.to_string())),
            }
            return;
        }
        Action::SaveConfig => {
            match app.config.save_to(&config::config_dir()) {
                Ok(()) => {
                    app.dirty = false;
                    app.note = "Конфигурация сохранена".into();
                    app.log_line("настройки", "конфигурация сохранена");
                }
                Err(err) => {
                    app.note = format!("Настройки не сохранены: {err}");
                    app.log_line("ошибка", app.note.clone());
                }
            }
            app.refresh_activity();
            return;
        }
    };
    let Some(work) = work else {
        return;
    };
    if let Err(err) = worker.submit(id, work) {
        app.finish_job(id, Terminal::Failed(err.to_string()));
    }
    app.refresh_activity();
}

/// Registers an Expand for the selected group and returns its work.
///
/// Shared by the explicit Expand (`Enter`) and by DownloadBest from Results,
/// which arms a pending download before calling this.
fn expand_work(app: &mut App, worker: &WorkerHandle, id: JobId) -> Option<Work> {
    if app.search_job.is_some() {
        return None;
    }
    let Some(group) = app.groups.get(app.selected).cloned() else {
        app.log_line("ошибка", "нечего раскрывать");
        return None;
    };
    match app.plan_for(&group) {
        // Answered without work: the source would only refuse the fetch.
        EnterPlan::LoginRequired => {
            app.note_playlist_login();
            None
        }
        EnterPlan::Container(_) => {
            if let Some((old, ..)) = app.expand_job.take() {
                worker.cancel(old);
            }
            if let Some((old, ..)) = app.container_job.take() {
                worker.cancel(old);
            }
            // Re-expanding the open container collapses its tracks first, so
            // the list never grows a second copy.
            app.collapse_container();
            let index = app.selected;
            app.container_job = Some((id, app.results_generation, index, group.clone()));
            Some(Work::ExpandContainer(group, app.config.sources.clone()))
        }
        EnterPlan::Candidates => {
            if let Some((old, ..)) = app.container_job.take() {
                worker.cancel(old);
            }
            if let Some((old, ..)) = app.expand_job.take() {
                worker.cancel(old);
            }
            app.expand_job = Some((id, app.results_generation, app.selected, group.clone()));
            // A new expand counts from nothing; the footer must not carry the
            // previous expansion's counter.
            app.expand_found = None;
            app.expand_in_background = false;
            *app.cursor(Screen::Candidates) = 0;
            Some(Work::Expand(
                group,
                app.config.download.quality_policy,
                app.config.sources.clone(),
            ))
        }
    }
}

/// Stages one Downloads row for `group` and returns what the request needs.
fn stage_row(app: &mut App, job: JobId, group: &ReleaseGroup) -> (u64, String, SourceId) {
    let row = app.downloads.len() as u64;
    let title = format!("{} — {}", group.primary.artist, group.primary.title);
    let source = group.primary.source;
    app.push_download(DownloadItem {
        title: title.clone(),
        source,
        state: "ожидание".into(),
        transferred: 0,
        total: None,
        speed: None,
        detail: None,
    });
    app.download_rows.push(DownloadRow {
        primary: group.primary.clone(),
        library: app.config.library.path.clone(),
        policy: app.config.download.quality_policy,
        stage: Stage::Pending,
        schedule: crate::queue::Schedule::default(),
        job,
        row,
        index: row as usize,
        attempt: 0,
        transfer_at: None,
        done: false,
    });
    (row, title, source)
}

impl App {
    /// What the footer says: running phases, or the note of the last outcome.
    fn refresh_activity(&mut self) {
        let mut phases = Vec::new();
        if self.search_job.is_some() {
            phases.push(match self.search_found {
                Some(found) => format!("поиск… · найдено {found}"),
                None => "поиск…".to_string(),
            });
        }
        if self.expand_job.is_some() {
            phases.push(match self.expand_found {
                Some(found) => format!("кандидаты… · найдено {found}"),
                None => "кандидаты…".to_string(),
            });
        }
        if let Some((_, _, _, group)) = &self.container_job {
            let label = if group.kind == GroupKind::Playlist {
                "треки плейлиста…"
            } else {
                "треки альбома…"
            };
            phases.push(label.to_string());
        }
        if self.queue_paused {
            phases.push("очередь на паузе".to_string());
        } else if self.active_download().is_some() {
            phases.push("загрузка…".to_string());
        }
        if !self.deferred.is_empty() {
            phases.push(format!("Загрузки: ждут ответа ({})", self.deferred.len()));
        }
        if self.library.job.is_some() {
            phases.push(self.library.note.clone());
        }
        if self.sources_job.is_some() {
            phases.push("источники…".to_string());
        }
        // `activity` mirrors the live phases exactly: a finished phase must not
        // linger, so the terminal note takes over as soon as nothing runs.
        self.activity = if phases.is_empty() {
            self.note.clone()
        } else {
            phases.join(" · ")
        };
    }

    fn record_progress(&mut self, progress: Vec<SearchProgress>) {
        let previous = self.search_progress.take().unwrap_or_default();
        for source in &progress {
            if previous.contains(source) {
                continue;
            }
            if let Some(issue) = source.state.issue() {
                let name = source.source.as_str();
                self.log_line("источник", format!("{name}: поиск: {}", issue.hint()));
            }
        }
        self.search_progress = Some(progress);
    }

    /// Applies a partial search snapshot; only the job that still owns the
    /// results may update them, and busy is never cleared here.
    fn apply_partial(&mut self, id: JobId, groups: Vec<ReleaseGroup>) {
        if self.should_quit || self.search_job != Some(id) {
            return;
        }
        let before = self.groups.len();
        self.replace_groups(groups);
        // The counter follows the snapshot, so the footer shows live progress.
        self.search_found = Some(self.groups.len());
        if self.groups.len() != before {
            self.log_line(
                "поиск",
                format!("промежуточно групп: {}", self.groups.len()),
            );
        }
        self.refresh_activity();
    }

    fn show_candidates(&mut self, index: usize) {
        self.expanded = Some(index);
        if !self.expand_in_background {
            self.focus(Screen::Candidates);
        }
    }

    /// Applies a partial Expand snapshot: one more source answered.
    ///
    /// A stale or superseded expand paints nothing; its terminal event cleans
    /// up. With a download intent armed (`a` on Results) the intent owns the
    /// outcome: only the footer counter moves, the screen stays put and the
    /// ranked list is left to the terminal event. Switching tabs lets the
    /// provisional list update in the background without taking focus.
    fn apply_expand_partial(
        &mut self,
        id: JobId,
        source: SourceId,
        found: Vec<Candidate>,
        total: usize,
    ) {
        if self.should_quit {
            return;
        }
        let Some((job, generation, index, group)) = self.expand_job.clone() else {
            return;
        };
        if job != id
            || generation != self.results_generation
            || self.groups.get(index) != Some(&group)
        {
            return;
        }
        let before = self.expand_found.unwrap_or(0);
        self.expand_found = Some(found.len());
        if found.len() != before {
            self.log_line(
                "кандидаты",
                format!(
                    "источник {}: промежуточно кандидатов: {} из {total} источников",
                    source.as_str(),
                    found.len()
                ),
            );
        }
        // A pending download consumes the terminal outcome: no provisional
        // list, no screen change — the user stays where they are.
        if self.pending_download.is_some() {
            self.refresh_activity();
            return;
        }
        self.candidates = found;
        // Provisional: the ranking's rejects arrive with the terminal event.
        self.rejected.clear();
        self.show_candidates(index);
        let last = self.candidates.len().saturating_sub(1);
        let selected = self.cursor(Screen::Candidates);
        *selected = (*selected).min(last);
        self.refresh_activity();
    }

    /// Applies the latest transfer snapshot; stale attempts change nothing.
    fn apply_live(&mut self, snapshot: Option<DownloadLive>) {
        let Some(live) = snapshot else { return };
        if self.should_quit || self.queue_paused {
            return;
        }
        let Some(row) = self
            .download_rows
            .iter_mut()
            .find(|row| row.job == live.job && row.row == live.row)
        else {
            return;
        };
        if row.done || matches!(row.stage, Stage::Paused | Stage::Waiting) {
            return;
        }
        // A late snapshot of a superseded attempt belongs to a transfer that was
        // already abandoned; painting it would show foreign bytes.
        if live.attempt < row.attempt
            || (row.stage == Stage::Pending && live.attempt == row.attempt)
        {
            return;
        }
        row.attempt = live.attempt;
        row.stage = Stage::Running;
        row.transfer_at = (live.phase != Phase::Finished).then_some(live.measured_at);
        let item = &mut self.downloads[row.index];
        item.source = live.source;
        item.transferred = live.transferred;
        item.total = live.total;
        item.speed = live.speed;
        item.state = match live.phase {
            Phase::Finished => "проверка".into(),
            _ => "загрузка".into(),
        };
        item.detail = match live.phase {
            Phase::Resuming(offset) => Some(format!("докачка с {}", views::human_size(offset))),
            Phase::Restarted(reason) => Some(format!("с нуля: {reason}")),
            _ => None,
        };
        self.refresh_activity();
    }

    fn finish_job(&mut self, id: JobId, terminal: Terminal) {
        let failure = terminal.message();
        let mut matched = false;
        if self.search_job == Some(id) {
            self.search_job = None;
            self.search_found = None;
            // On disconnect there is no final report to stop the waiting clocks.
            if self
                .search_progress
                .iter()
                .flatten()
                .any(|p| matches!(p.state, SearchState::Waiting(_)))
            {
                self.search_progress = None;
            }
            matched = true;
        }
        if self.expand_job.as_ref().is_some_and(|job| job.0 == id) {
            if failure.is_some() {
                self.candidates.clear();
                self.rejected.clear();
                self.expanded = None;
                self.pending_download = None;
            }
            self.expand_job = None;
            self.expand_found = None;
            matched = true;
        }
        if self.container_job.as_ref().is_some_and(|job| job.0 == id) {
            self.container_job = None;
            matched = true;
        }
        if self.library.job == Some(id) {
            self.library.job = None;
            if let Some(error) = failure.as_ref() {
                self.library.note.clone_from(error);
            }
            matched = true;
        }
        if self.sources_job == Some(id) {
            self.sources_job = None;
            matched = true;
        }
        if self.download_rows.iter().any(|r| r.job == id) {
            matched = true;
            let state = match &terminal {
                Terminal::Cancelled => CANCELLED,
                _ => "ошибка",
            };
            // Any non-success row of this job, already terminal or not, must be
            // reflected in the footer once the job ends: "завершено" over failed
            // downloads would claim a success the job did not have.
            let mut row_error = self
                .download_rows
                .iter()
                .filter(|row| row.job == id)
                .filter_map(|row| {
                    let item = &self.downloads[row.index];
                    if matches!(item.state.as_str(), "ошибка" | "не добыто") {
                        item.detail.clone()
                    } else {
                        None
                    }
                })
                .next();
            for row in &self.download_rows {
                if row.job != id || row.done {
                    continue;
                }
                if let Some(item) = self.downloads.get_mut(row.index) {
                    // A row that already reached a terminal outcome keeps it.
                    item.state = state.into();
                    item.speed = None;
                    item.detail = Some(
                        failure
                            .clone()
                            .unwrap_or_else(|| "загрузка не завершена".into()),
                    );
                    row_error = item.detail.clone();
                }
            }
            self.download_rows.retain(|row| row.job != id);
            if matched && matches!(terminal, Terminal::Done) && row_error.is_some() {
                // The footer must not claim success over rows that failed.
                self.note = row_error.unwrap_or_default();
                self.refresh_activity();
                return;
            }
        }
        if matched {
            self.note = match &terminal {
                Terminal::Done => "завершено".into(),
                Terminal::Cancelled => CANCELLED.into(),
                Terminal::Failed(error) => error.clone(),
            };
            if let Some(failure) = failure {
                self.log_line("ошибка", failure);
            }
        }
        self.refresh_activity();
    }

    fn worker_failed(&mut self, error: String) {
        #[cfg(target_os = "linux")]
        {
            self.detach = background::Detach::Attached;
        }
        self.pending_download = None;
        self.prompts.clear();
        self.deferred.clear();
        let downloads: BTreeSet<_> = self
            .download_rows
            .iter()
            .filter(|r| !r.done)
            .map(|r| r.job)
            .collect();
        for id in downloads {
            self.finish_job(id, Terminal::Failed(error.clone()));
        }
        let jobs = [
            self.search_job,
            self.expand_job.as_ref().map(|job| job.0),
            self.container_job.as_ref().map(|job| job.0),
            self.sources_job,
            self.library.job,
        ];
        for id in jobs.into_iter().flatten() {
            self.finish_job(id, Terminal::Failed(error.clone()));
        }
        self.note = error;
        self.refresh_activity();
    }

    /// Applies the terminal outcome of one download row.
    fn apply_download(
        &mut self,
        job: JobId,
        row: u64,
        attempt: u64,
        source: SourceId,
        result: std::result::Result<DownloadResult, String>,
    ) {
        if self.should_quit {
            return;
        }
        let Some(entry) = self
            .download_rows
            .iter_mut()
            .find(|entry| entry.job == job && entry.row == row)
        else {
            return;
        };
        // A terminal for an attempt older than the one already painted is stale.
        if entry.done || attempt < entry.attempt {
            return;
        }
        entry.attempt = attempt;
        entry.done = true;
        let index = entry.index;
        let item = &mut self.downloads[index];
        item.source = source;
        item.speed = None;
        match result {
            // Success is the verified, non-empty library path — never the mere
            // end of a transfer, and never a rejected candidate. A history of
            // fallbacks stays readable next to the path.
            Ok(result) if !result.path.as_os_str().is_empty() => {
                item.state = "готово".into();
                let mut path = result.path.display().to_string();
                if result.existing {
                    path = format!("уже в библиотеке · {path}");
                }
                if let Some(why) = result.lossy_reason {
                    path = format!("lossy ({why}) · {path}");
                }
                item.detail = Some(match views::rejection_summary(&result.rejected_reasons) {
                    Some(summary) => format!("{path} ({summary})"),
                    None => path,
                });
            }
            Ok(result) => {
                item.state = "не добыто".into();
                item.detail = Some(
                    views::rejection_summary(&result.rejected_reasons)
                        .or_else(|| result.reason.map(|reason| views::localized_reason(&reason)))
                        .unwrap_or_else(|| "все кандидаты отбракованы".into()),
                );
            }
            Err(err) => {
                item.state = "ошибка".into();
                item.detail = Some(err);
            }
        }
        let message = format!(
            "{}: {} ({})",
            item.title,
            item.state,
            item.detail.as_deref().unwrap_or("")
        );
        self.note = message.clone();
        let level = if item.state == "готово" {
            "загрузка"
        } else {
            "сбой загрузки"
        };
        self.log_line(level, message);
        self.refresh_activity();
    }

    fn apply_worker_event(&mut self, event: WorkerEvent) {
        if self.should_quit {
            return;
        }
        match event {
            WorkerEvent::Ready(statuses) => self.set_statuses(statuses),
            WorkerEvent::Failed(error) => self.worker_failed(error),
            WorkerEvent::SearchProgress(id, progress) if self.search_job == Some(id) => {
                self.record_progress(progress);
            }
            WorkerEvent::Search(id, result, progress) if self.search_job == Some(id) => {
                self.record_progress(progress);
                match result {
                    Ok(groups) => {
                        self.replace_groups(groups);
                        self.log_line("поиск", format!("найдено групп: {}", self.groups.len()));
                        self.finish_job(id, Terminal::Done);
                    }
                    Err(err) => self.finish_job(id, Terminal::Failed(err)),
                }
            }
            WorkerEvent::SearchPartial(id, groups) => self.apply_partial(id, groups),
            WorkerEvent::ExpandPartial {
                job,
                source,
                found,
                total,
            } => self.apply_expand_partial(job, source, found, total),
            WorkerEvent::Log(message) => self.log_line("источник", message),
            WorkerEvent::Container(id, result)
                if self.container_job.as_ref().is_some_and(|job| job.0 == id) =>
            {
                let (_, generation, index, group) = self.container_job.as_ref().unwrap();
                if *generation != self.results_generation || self.groups.get(*index) != Some(group)
                {
                    self.finish_job(id, Terminal::Failed("раскрытие устарело".into()));
                    return;
                }
                let index = *index;
                match result {
                    Ok(tracks) => {
                        let count = tracks.len();
                        // A refreshed list must never stack a second block.
                        self.collapse_container();
                        self.insert_tracks(index, tracks);
                        self.log_line("треки", format!("треков: {count}"));
                        // The cursor lands on the first track, so Up/Down walk
                        // the list instead of re-selecting the container.
                        let first = (index + 1).min(self.groups.len().saturating_sub(1));
                        *self.cursor(Screen::Results) = first;
                        self.finish_job(id, Terminal::Done);
                    }
                    Err(err) => {
                        // One wording for the stage-2 gate, whether the shell
                        // refused the fetch or the source did.
                        if err.contains(spotify::playlist_requires_auth_message()) {
                            self.finish_job(id, Terminal::Done);
                            self.note_playlist_login();
                        } else {
                            self.finish_job(id, Terminal::Failed(err));
                        }
                    }
                }
            }
            WorkerEvent::Expand(id, result)
                if self.expand_job.as_ref().is_some_and(|job| job.0 == id) =>
            {
                let (_, generation, index, group) = self.expand_job.as_ref().unwrap();
                if *generation != self.results_generation || self.groups.get(*index) != Some(group)
                {
                    self.finish_job(id, Terminal::Failed("раскрытие устарело".into()));
                    self.pending_download = None;
                    return;
                }
                let index = *index;
                // Only the Expand this intent armed may consume it.
                let intent = if self.pending_download == Some(index) {
                    self.pending_download.take()
                } else {
                    None
                };
                match result {
                    Ok(report) => {
                        let count = report.candidates.len();
                        self.log_line("кандидаты", format!("кандидатов: {count}"));
                        if intent.is_some() {
                            if self.expanded == Some(index) {
                                self.candidates.clone_from(&report.candidates);
                                self.rejected.clone_from(&report.rejected);
                            }
                            if report.candidates.is_empty() {
                                let absence = report.absence_reason();
                                self.log_line("ошибка", format!("кандидатов нет: {absence}"));
                            } else {
                                self.pending.push(Action::DownloadRanked {
                                    index,
                                    candidates: report.candidates,
                                });
                            }
                        } else {
                            self.candidates = report.candidates;
                            self.rejected = report.rejected;
                            self.show_candidates(index);
                            *self.cursor(Screen::Candidates) = 0;
                            if self.screen == Screen::Candidates {
                                self.results_scroll.reset();
                            }
                        }
                        self.finish_job(id, Terminal::Done);
                    }
                    Err(err) => {
                        self.pending_download = None;
                        self.finish_job(id, Terminal::Failed(err));
                    }
                }
            }
            WorkerEvent::Queue(job, row, stage, schedule) => {
                self.queue_status(job, row, stage, schedule);
            }
            WorkerEvent::Paused(paused) => {
                self.queue_paused = paused;
                self.refresh_activity();
            }
            WorkerEvent::Notice(message) => {
                self.log_line("очередь", message.clone());
                self.activity = message;
            }
            WorkerEvent::Last(snapshot) => self.apply_live(Some(snapshot)),
            WorkerEvent::ConfirmLossy(job, prompt) => {
                if let Some(entry) = self
                    .download_rows
                    .iter()
                    .find(|entry| entry.job == job && entry.row == prompt.row && !entry.done)
                {
                    self.queue_status(job, prompt.row, Stage::Waiting, entry.schedule);
                    // A keystroke meant for the search field is not consent.
                    if self.editing
                        || (self.screen == Screen::Search && !self.search_command_mode)
                        || self.help
                        || !self.deferred.is_empty()
                    {
                        self.deferred.insert(prompt.row, prompt);
                        self.refresh_activity();
                    } else {
                        self.prompts.push_back(prompt);
                    }
                }
            }
            WorkerEvent::Download {
                job,
                row,
                attempt,
                source,
                result,
            } => {
                self.apply_download(job, row, attempt, source, result);
            }
            WorkerEvent::Library(id, result) if self.library.job == Some(id) => match result {
                Ok(snapshot) => {
                    self.library_result(snapshot);
                    self.finish_job(id, Terminal::Done);
                }
                Err(error) => self.finish_job(id, Terminal::Failed(error)),
            },
            WorkerEvent::Statuses(id, statuses) if self.sources_job == Some(id) => {
                self.set_statuses(statuses);
                self.finish_job(id, Terminal::Done);
            }
            WorkerEvent::Finished(id) => self.finish_job(id, Terminal::Done),
            WorkerEvent::Cancelled(id) => self.finish_job(id, Terminal::Cancelled),
            _ => {}
        }
    }
}
#[cfg(test)]
mod tests {
    //! Unit tests for the parts `on_key`/`render` cannot reach: the async
    //! download path, which needs a [`Pipeline`] and a real source.

    use std::path::{Path, PathBuf};

    use async_trait::async_trait;

    use super::*;
    use crate::db::Db;
    use crate::fetch::ProgressSink;
    use crate::matching::{GroupKind, ReleaseGroup, group_releases};
    use crate::model::{Container, Locator, Quality, Release};
    use crate::pipeline::CandidateReport;
    use crate::pipeline::Pipeline;
    use crate::sources::{AuthState, Capabilities, SearchObserver, Source};

    mod adaptive;
    mod candidates;
    mod downloads;
    mod journal;
    mod library_upgrade;
    mod queue;
    mod source_controls;
    mod streaming;

    /// The first candidate of the group fails, the second is accepted, so
    /// "не добыто" means the list was truncated to one entry.
    struct Flaky {
        transfers: Option<queue::Transfers>,
        requested: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        gate: Option<std::sync::Arc<tokio::sync::Notify>>,
        entered: Option<std::sync::Arc<tokio::sync::Notify>>,
        candidates_gate: bool,
        /// Return only the accepted candidate, for a single-transfer scenario.
        single: bool,
        /// Report these bytes before writing the file.
        progress: Option<(u64, Option<u64>)>,
        /// Hold the transfer open after reporting progress.
        download_gate: Option<std::sync::Arc<tokio::sync::Notify>>,
        /// Fail every transfer with this message instead of writing a file.
        fail_download: Option<String>,
        /// How many times the sources were queried for candidates; a download
        /// that reuses the ranked Expand output must not query again.
        candidates_calls: std::sync::Arc<std::sync::Mutex<usize>>,
        /// Titles a container resolve returns, one release each.
        container_tracks: Vec<String>,
    }

    impl Flaky {
        fn new() -> Flaky {
            Flaky {
                transfers: None,
                requested: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                gate: None,
                entered: None,
                candidates_gate: false,
                single: false,
                progress: None,
                download_gate: None,
                fail_download: None,
                candidates_calls: std::sync::Arc::new(std::sync::Mutex::new(0)),
                container_tracks: Vec::new(),
            }
        }

        /// A fake that reports one progress chunk, then waits for `gate`.
        fn live_progress(
            progress: (u64, Option<u64>),
            gate: std::sync::Arc<tokio::sync::Notify>,
            entered: std::sync::Arc<tokio::sync::Notify>,
        ) -> Flaky {
            let mut source = Flaky::new();
            source.single = true;
            source.progress = Some(progress);
            source.download_gate = Some(gate);
            source.entered = Some(entered);
            source
        }
    }

    #[async_trait]
    impl Source for Flaky {
        fn id(&self) -> SourceId {
            SourceId::Soulseek
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                audio: true,
                metadata_only: false,
                lossless: true,
                needs_auth: false,
            }
        }

        fn auth_state(&self) -> AuthState {
            AuthState::NotNeeded
        }

        async fn search(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
            if let Some(gate) = &self.gate {
                if let Some(entered) = &self.entered {
                    entered.notify_one();
                }
                gate.notified().await;
            }
            Ok(Vec::new())
        }

        async fn resolve(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
            Ok(self
                .container_tracks
                .iter()
                .map(|title| release(title))
                .collect())
        }

        async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
            *self.candidates_calls.lock().unwrap() += 1;
            if self.candidates_gate
                && let Some(gate) = &self.gate
            {
                if let Some(entered) = &self.entered {
                    entered.notify_one();
                }
                gate.notified().await;
            }
            if self.single {
                return Ok(vec![candidate(release, "second.flac", 16, 44_100)]);
            }
            Ok(vec![
                candidate(release, "first.flac", 24, 96_000),
                candidate(release, "second.flac", 16, 44_100),
            ])
        }

        async fn download(
            &self,
            candidate: &Candidate,
            dest: &Path,
            sink: &dyn ProgressSink,
        ) -> anyhow::Result<()> {
            if let Ok(mut log) = self.requested.lock() {
                log.push(match &candidate.locator {
                    Locator::Soulseek { filename, .. } => filename.clone(),
                    _ => "other".to_string(),
                });
            }
            if let Some(transfers) = &self.transfers {
                queue::transfer(transfers, candidate, sink).await?;
            }
            if let Some(message) = &self.fail_download {
                anyhow::bail!("{message}");
            }
            if let Some((transferred, total)) = self.progress {
                sink.on_progress(transferred, total);
            }
            if let Some(gate) = &self.download_gate {
                if let Some(entered) = &self.entered {
                    entered.notify_one();
                }
                gate.notified().await;
            }
            if let Locator::Soulseek { filename, .. } = &candidate.locator
                && filename == "first.flac"
            {
                anyhow::bail!("peer went away");
            }
            let bytes = std::fs::read(fixture())?;
            std::fs::write(dest, bytes)?;
            Ok(())
        }
    }

    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/probe/sine_44100_s16.flac")
    }

    fn candidate(release: &Release, filename: &str, depth: u8, rate: u32) -> Candidate {
        Candidate {
            source: SourceId::Soulseek,
            release: release.clone(),
            quality: Quality {
                lossless: true,
                container: Container::Flac,
                bit_depth: Some(depth),
                sample_rate: Some(rate),
                bitrate_kbps: None,
            },
            size_bytes: Some(1),
            locator: Locator::Soulseek {
                username: "peer".to_string(),
                filename: filename.to_string(),
                size: 1,
            },
        }
    }

    fn group(title: &str) -> ReleaseGroup {
        ReleaseGroup {
            primary: Release {
                title: title.to_string(),
                artist: "Daft Punk".to_string(),
                album: None,
                track_no: None,
                duration_sec: None,
                isrc: None,
                year: None,
                source: SourceId::Soulseek,
                source_item_id: format!("{title}-1"),
            },
            members: Vec::new(),
            sources: vec![SourceId::Soulseek],
            kind: GroupKind::Release,
        }
    }

    /// A fake source that streams two snapshots through `search_observed`, then
    /// waits for `gate` before answering, so a test can observe partials while
    /// the search is still running.
    struct Streaming {
        gate: std::sync::Arc<tokio::sync::Notify>,
        entered: std::sync::Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Source for Streaming {
        fn id(&self) -> SourceId {
            SourceId::Soulseek
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                audio: true,
                metadata_only: false,
                lossless: true,
                needs_auth: false,
            }
        }

        fn auth_state(&self) -> AuthState {
            AuthState::NotNeeded
        }

        async fn search(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
            Ok(Vec::new())
        }

        /// Reports one release, then a second one, then blocks: the caller sees
        /// two full snapshots before the search finishes.
        async fn search_observed(
            &self,
            _q: &Query,
            observer: &dyn SearchObserver,
        ) -> anyhow::Result<Vec<Release>> {
            let first = release("one");
            observer.on_partial(&group_releases(vec![first.clone()], 0.0));
            let mut found = vec![first.clone(), release("two")];
            observer.on_partial(&group_releases(found.clone(), 0.0));
            self.entered.notify_one();
            self.gate.notified().await;
            found.push(release("three"));
            Ok(found)
        }

        async fn resolve(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
            Ok(Vec::new())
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
            Ok(())
        }
    }

    fn release(title: &str) -> Release {
        Release {
            title: title.to_string(),
            artist: "Daft Punk".to_string(),
            album: None,
            track_no: None,
            duration_sec: None,
            isrc: None,
            year: None,
            source: SourceId::Soulseek,
            source_item_id: format!("{title}-1"),
        }
    }

    fn config_in(root: &Path) -> Config {
        let mut config = Config::default();
        config.library.path = root.join("library");
        config.sources.enabled = vec!["soulseek".to_string()];
        config
    }

    fn pipeline(source: Flaky, config: &Config) -> Pipeline {
        Pipeline::new(
            config.clone(),
            Db::open_in_memory().expect("in-memory database"),
            vec![Box::new(source)],
        )
    }

    fn pipeline_generic(source: Box<dyn Source>, config: &Config) -> Pipeline {
        Pipeline::new(
            config.clone(),
            Db::open_in_memory().expect("in-memory database"),
            vec![source],
        )
    }

    /// The visible text of a drawn frame, for assertions on what a user sees.
    fn render_text(app: &App) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn finished_live(job: JobId, row: u64, attempt: u64) -> DownloadLive {
        DownloadLive {
            job,
            row,
            attempt,
            source: SourceId::Soulseek,
            phase: Phase::Finished,
            transferred: 100,
            total: Some(100),
            speed: None,
            measured_at: Instant::now(),
        }
    }

    /// A `DownloadResult` for "every candidate was rejected".
    fn empty_result(reason: &str) -> DownloadResult {
        DownloadResult {
            path: PathBuf::new(),
            existing: false,
            quality: Quality::default(),
            lossy_reason: None,
            probe: crate::probe::ProbeResult {
                container: Container::Opus,
                bit_depth: None,
                sample_rate: None,
                bitrate_kbps: None,
                duration_sec: None,
                channels: None,
            },
            rejected: true,
            reason: Some(reason.to_string()),
            rejected_reasons: vec![reason.to_string()],
            attempts: 1,
        }
    }

    fn gated_worker(
        config: Config,
        candidates: bool,
    ) -> (
        WorkerHandle,
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    ) {
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut source = Flaky::new();
        source.gate = Some(gate.clone());
        source.entered = Some(entered.clone());
        source.candidates_gate = candidates;
        let worker = worker::start_with(move || Ok(pipeline(source, &config))).unwrap();
        (worker, entered, gate)
    }

    fn draw_test(app: &App) {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
    }

    async fn live_input_and_tick(app: &mut App, worker: &mut WorkerHandle, key: KeyCode) {
        let event = select_event(
            std::future::ready(Some(Ok(Event::Key(KeyEvent::new(key, KeyModifiers::NONE))))),
            std::future::pending(),
            std::future::pending(),
        )
        .await
        .unwrap();
        step(app, worker, event).unwrap();
        let event = select_event(
            std::future::pending(),
            std::future::ready(()),
            std::future::pending(),
        )
        .await
        .unwrap();
        step(app, worker, event).unwrap();
        draw_test(app);
    }

    async fn settle(app: &mut App, worker: &mut WorkerHandle) {
        // Timeout is only a failure guard; successful advancement is event-driven.
        tokio::time::timeout(Duration::from_secs(10), async {
            while app.search_job.is_some()
                || app.expand_job.is_some()
                || app.container_job.is_some()
                || app.active_download().is_some()
                || app.sources_job.is_some()
            {
                let event = worker.events.recv().await;
                step(app, worker, UiEvent::Worker(event)).unwrap();
            }
        })
        .await
        .expect("worker must deliver a terminal outcome");
    }

    #[tokio::test]
    async fn restart_only_transfers_unfinished_queue_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_in(dir.path());
        config.download.max_concurrency = 1;
        let path = dir.path().join("state.db");
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let source = Flaky::live_progress((1, Some(100)), gate.clone(), entered.clone());
        let initial = config.clone();
        let db = Db::open(&path).unwrap();
        let mut worker =
            worker::start_with(move || Ok(Pipeline::new(initial, db, vec![Box::new(source)])))
                .unwrap();
        worker.queue = Some(crate::queue::Store::open(&path).unwrap());
        let mut app = App::new(config.clone());
        app.screen = Screen::Results;
        app.groups = vec![group("One"), group("Two"), group("Three"), group("Four")];
        app.groups.push(group("One"));
        app.marked.extend(0..5);
        apply_action(&mut app, &worker, Action::DownloadMarked);
        assert_eq!(app.downloads.len(), 4);
        tokio::time::timeout(Duration::from_secs(10), async {
            for _ in 0..2 {
                entered.notified().await;
                gate.notify_one();
            }
            entered.notified().await;
        })
        .await
        .unwrap();
        drop(worker);

        let db = Db::open(&path).unwrap();
        assert_eq!(db.all_tracks().unwrap().len(), 2);
        db.conn()
            .execute(
                "UPDATE download_queue SET state = 'paused' WHERE id = 4",
                [],
            )
            .unwrap();
        let jobs = crate::queue::restore(&db, &config).unwrap();
        let source = Flaky {
            single: true,
            ..Flaky::new()
        };
        let calls = source.candidates_calls.clone();
        let initial = config.clone();
        let mut worker =
            worker::start_with(move || Ok(Pipeline::new(initial, db, vec![Box::new(source)])))
                .unwrap();
        worker.queue = Some(crate::queue::Store::open(&path).unwrap());
        let mut app = App::new(config);
        restore_queue(&mut app, &worker, jobs).unwrap();
        settle(&mut app, &mut worker).await;
        drop(worker);
        assert_eq!(*calls.lock().unwrap(), 1);
        assert_eq!(app.downloads.len(), 4);
        assert_eq!(app.downloads[2].state, "готово");
        assert_eq!(app.downloads[3].state, "пауза");
        assert_eq!(Db::open(&path).unwrap().all_tracks().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn background_candidates_keeps_input_live() {
        let config = Config::default();
        let (mut worker, entered, gate) = gated_worker(config.clone(), true);
        let mut app = App::new(config);
        app.screen = Screen::Results;
        app.groups = vec![group("One")];
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        )
        .unwrap();
        entered.notified().await;
        live_input_and_tick(&mut app, &mut worker, KeyCode::Down).await;
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        )
        .unwrap();
        step(&mut app, &worker, UiEvent::Tick).unwrap();
        draw_test(&app);
        assert_eq!(app.screen, Screen::Candidates);
        assert!(app.expand_job.is_some());
        gate.notify_one();
        settle(&mut app, &mut worker).await;
        assert_eq!(app.candidates.len(), 2);
    }

    #[tokio::test]
    async fn superseded_results_are_ignored() {
        let config = Config::default();
        let (mut worker, entered, gate) = gated_worker(config.clone(), false);
        let mut app = App::new(config);
        apply_action(&mut app, &worker, Action::Search);
        entered.notified().await;
        let old = app.search_job.unwrap();
        apply_action(&mut app, &worker, Action::Search);
        let current = app.search_job.unwrap();
        let stale = Ok(vec![group("stale")]);
        app.apply_worker_event(WorkerEvent::Search(old, stale, vec![]));
        app.apply_worker_event(WorkerEvent::Finished(old));
        assert!(app.groups.is_empty());
        assert_eq!(app.search_job, Some(current));
        entered.notified().await; // replacement starts without opening the old gate
        gate.notify_one();
        settle(&mut app, &mut worker).await;
        app.groups = vec![group("one"), group("two")];
        apply_action(&mut app, &worker, Action::Expand);
        let old = app.expand_job.as_ref().unwrap().0;
        app.selected = 1;
        apply_action(&mut app, &worker, Action::Expand);
        let new = app.expand_job.as_ref().unwrap().0;
        app.apply_worker_event(WorkerEvent::Expand(old, Ok(CandidateReport::default())));
        assert_eq!(app.expand_job.as_ref().unwrap().0, new);
        app.groups[1] = group("changed identity");
        app.apply_worker_event(WorkerEvent::Expand(new, Ok(CandidateReport::default())));
        assert!(app.expanded.is_none());
        assert!(app.expand_job.is_none());
    }

    #[tokio::test]
    async fn worker_failure_clears_busy() {
        let mut worker =
            worker::start_with(|| anyhow::bail!("controlled startup failure")).unwrap();
        let mut app = App::new(Config::default());
        apply_action(&mut app, &worker, Action::Search);
        let event = worker.events.recv().await;
        step(&mut app, &worker, UiEvent::Worker(event)).unwrap();
        assert!(app.search_job.is_none());
        assert!(app.activity.contains("failure"));
        app.search_job = Some(42);
        app.expand_job = Some((43, 0, 0, group("one")));
        step(&mut app, &worker, UiEvent::Worker(None)).unwrap();
        assert!(app.search_job.is_none());
        assert!(app.expand_job.is_none());
    }

    #[tokio::test]
    async fn quit_does_not_wait_for_worker() {
        let config = Config::default();
        let (mut worker, entered, _gate) = gated_worker(config.clone(), false);
        let mut app = App::new(config);
        apply_action(&mut app, &worker, Action::Search);
        entered.notified().await;
        live_input_and_tick(&mut app, &mut worker, KeyCode::Char('/')).await;
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        )
        .unwrap();
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
        )
        .unwrap();
        assert!(app.should_quit);
        drop(worker); // no join and no source gate release
        app.apply_worker_event(WorkerEvent::Search(1, Ok(vec![group("late")]), vec![]));
        assert!(app.groups.is_empty());
    }

    #[tokio::test]
    async fn download_snapshot_deduplicates_and_survives_navigation() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let (mut worker, entered, gate) = gated_worker(config.clone(), true);
        let mut app = App::new(config);
        // DownloadBest from Results expands first now; this test is about the
        // transfer snapshots, so it starts the direct download instead.
        app.screen = Screen::Downloads;
        app.groups = vec![group("snapshot")];
        apply_action(&mut app, &worker, Action::DownloadBest);
        entered.notified().await;
        let job = app.active_download().unwrap();
        apply_action(&mut app, &worker, Action::DownloadMarked);
        assert_eq!(app.downloads.len(), 1);
        assert_eq!(app.active_download(), Some(job));
        app.groups.clear();
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        )
        .unwrap();
        gate.notify_one();
        settle(&mut app, &mut worker).await;
        assert_eq!(app.downloads[0].title, "Daft Punk — snapshot");
        assert_ne!(app.downloads[0].state, "ожидание");
    }

    #[tokio::test]
    async fn background_search_keeps_input_and_ticks_live() {
        let config = Config::default();
        let (mut worker, entered, gate) = gated_worker(config.clone(), false);
        let mut app = App::new(config);
        app.query = "first".into();
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        )
        .unwrap();
        entered.notified().await;
        live_input_and_tick(&mut app, &mut worker, KeyCode::Char('/')).await;
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
        )
        .unwrap();
        step(&mut app, &worker, UiEvent::Tick).unwrap();
        draw_test(&app);
        assert_eq!(app.query, "firstx");
        assert!(app.search_job.is_some());
        gate.notify_one();
        settle(&mut app, &mut worker).await;
        assert!(app.search_job.is_none());
    }

    #[test]
    fn quitting_during_confirmation_does_not_decline_the_download() {
        let mut app = App::new(Config::default());
        app.prompts.push_back(worker::LossyPrompt {
            track: "Track".into(),
            reason: "lossless недоступен".into(),
            offer: "mp3".into(),
            row: 0,
            generation: 1,
        });
        app.on_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.should_quit);
        assert!(app.pending.is_empty());
        assert_eq!(app.prompts.len(), 1);
    }

    /// `a` must hand the whole ranked list to the pipeline so a failed first
    /// candidate falls back instead of reporting "не добыто".
    #[tokio::test]
    async fn ask_pauses_the_worker_until_the_user_chooses() {
        for (key, expected) in [(KeyCode::Esc, 1), (KeyCode::Char('y'), 2)] {
            let dir = tempfile::tempdir().unwrap();
            let config = config_in(dir.path());
            let source = Flaky::new();
            let requested = std::sync::Arc::clone(&source.requested);
            let initial = config.clone();
            let mut worker = worker::start_with(move || Ok(pipeline(source, &initial))).unwrap();
            let mut app = App::new(config);
            let parsed: Config = toml::from_str("[download]\nquality_policy = 'ask'").unwrap();
            app.config.download = parsed.download;
            app.screen = Screen::Candidates;
            app.groups = vec![group("Get Lucky")];
            app.expanded = Some(0);
            let release = &app.groups[0].primary;
            let mut lossy = candidate(release, "second.mp3", 0, 0);
            lossy.quality = Quality::default();
            app.candidates = vec![candidate(release, "first.flac", 24, 96000), lossy];
            apply_action(&mut app, &worker, Action::DownloadBest);

            tokio::time::timeout(Duration::from_secs(5), async {
                while !render_text(&app).contains("Разрешить lossy") {
                    assert!(app.active_download().is_some(), "expected a question");
                    let event = worker.events.recv().await;
                    step(&mut app, &worker, UiEvent::Worker(event)).unwrap();
                }
            })
            .await
            .unwrap();
            assert_eq!(requested.lock().unwrap().len(), 1);
            live_input_and_tick(&mut app, &mut worker, key).await;
            settle(&mut app, &mut worker).await;
            assert_eq!(requested.lock().unwrap().len(), expected);
            assert!(!render_text(&app).contains("Разрешить lossy"));
            assert_eq!(app.downloads[0].state == "готово", expected == 2);
        }
    }

    #[tokio::test]
    async fn best_download_keeps_every_candidate_for_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let source = Flaky::new();
        let requested = std::sync::Arc::clone(&source.requested);
        let worker_config = config.clone();
        let mut worker = worker::start_with(move || Ok(pipeline(source, &worker_config))).unwrap();

        let mut app = App::new(config);
        app.groups = vec![group("Get Lucky")];
        app.selected = 0;

        apply_action(&mut app, &worker, Action::DownloadBest);
        settle(&mut app, &mut worker).await;

        let attempted: Vec<String> = requested.lock().map(|log| log.clone()).unwrap_or_default();
        assert_eq!(app.downloads.len(), 1, "one row per group");
        assert_eq!(
            app.downloads[0].state, "готово",
            "the second candidate must be tried after the first fails: {attempted:?} detail={:?}",
            app.downloads[0].detail,
        );
        assert_eq!(attempted.len(), 2, "both candidates were attempted");
        assert_eq!(
            app.log.first().map(|entry| entry.level.as_str()),
            Some("загрузка"),
        );
    }

    /// The Candidates screen keeps the candidate cursor in `selected`, so the
    /// download must address the group named by `expanded`.
    #[tokio::test]
    async fn the_candidates_screen_downloads_the_expanded_group() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let worker_config = config.clone();
        let mut worker =
            worker::start_with(move || Ok(pipeline(Flaky::new(), &worker_config))).unwrap();

        let mut app = App::new(config);
        app.groups = vec![group("One More Time"), group("Get Lucky")];
        app.expanded = Some(1);
        app.selected = 0;
        app.candidates = vec![
            candidate(&group("Get Lucky").primary, "second.flac", 16, 44_100),
            candidate(&group("Another").primary, "second.flac", 16, 44_100),
        ];
        app.screen = Screen::Candidates;

        apply_action(&mut app, &worker, Action::DownloadMarked);
        settle(&mut app, &mut worker).await;

        assert_eq!(app.downloads.len(), 1);
        assert_eq!(
            app.downloads[0].title, "Daft Punk — Get Lucky",
            "the row must be named after the expanded release",
        );
    }

    /// `a` on Results must go through Expand: the pending intent arms the
    /// expansion, and its ranked output starts the download. The sources are
    /// queried once — the download reuses the ranked list — and the user stays
    /// on Results instead of being dropped on the Candidates screen.
    #[tokio::test]
    async fn download_best_from_results_expands_then_downloads_ranked() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let source = Flaky::new();
        let calls = source.candidates_calls.clone();
        let worker_config = config.clone();
        let mut worker = worker::start_with(move || Ok(pipeline(source, &worker_config))).unwrap();

        let mut app = App::new(config);
        app.screen = Screen::Results;
        app.groups = vec![group("Get Lucky")];
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        )
        .unwrap();

        assert_eq!(
            app.pending_download,
            Some(0),
            "the download intent is armed while Expand runs"
        );
        assert!(
            app.expand_job.is_some(),
            "Expand, not a download, is in flight"
        );
        assert!(
            app.active_download().is_none(),
            "no download before Expand answers"
        );
        assert_eq!(
            app.screen,
            Screen::Results,
            "the user is not moved to Candidates by `a`"
        );
        assert!(
            app.downloads.is_empty(),
            "no row is staged before candidates exist"
        );

        settle(&mut app, &mut worker).await;

        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "the download must reuse the ranked Expand output, not query sources again"
        );
        assert_eq!(app.downloads.len(), 1, "one row for the best-of download");
        assert_eq!(app.downloads[0].title, "Daft Punk — Get Lucky");
        assert_eq!(
            app.screen,
            Screen::Results,
            "the intent consumes Expand: the user is not left on Candidates"
        );
        assert_eq!(app.pending_download, None, "the intent is consumed");
        drop(worker);
    }

    /// Pressing Enter (a plain Expand) after `a` is the user asking for the
    /// Candidates screen: the pending download is dropped, not auto-started.
    #[tokio::test]
    async fn an_explicit_expand_cancels_pending_download_best() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let worker_config = config.clone();
        let mut worker =
            worker::start_with(move || Ok(pipeline(Flaky::new(), &worker_config))).unwrap();

        let mut app = App::new(config);
        app.screen = Screen::Results;
        app.groups = vec![group("Get Lucky")];
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        )
        .unwrap();
        assert_eq!(app.pending_download, Some(0));
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        )
        .unwrap();
        assert_eq!(
            app.pending_download, None,
            "an explicit Expand supersedes the pending download"
        );

        settle(&mut app, &mut worker).await;

        assert_eq!(
            app.screen,
            Screen::Candidates,
            "the user asked for the Candidates screen and gets it"
        );
        assert!(
            app.downloads.is_empty(),
            "no download may start behind the user's back"
        );
        drop(worker);
    }

    /// A new search invalidates everything built on the old results, the
    /// pending best-of download included.
    #[tokio::test]
    async fn a_new_search_cancels_pending_download_best() {
        let config = Config::default();
        let (mut worker, _entered, gate) = gated_worker(config.clone(), false);
        let mut app = App::new(config);
        app.screen = Screen::Results;
        app.groups = vec![group("One")];
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        )
        .unwrap();
        assert_eq!(app.pending_download, Some(0));

        apply_action(&mut app, &worker, Action::Search);
        assert_eq!(
            app.pending_download, None,
            "a new search supersedes the pending download"
        );
        gate.notify_one();
        settle(&mut app, &mut worker).await;
        assert!(
            app.downloads.is_empty(),
            "no download may survive its own result set"
        );
    }

    /// Every inherited English reason is translated on the view layer; the
    /// already-Russian pipeline reasons pass through untouched.
    #[test]
    fn rejection_reasons_are_localized_for_the_ui() {
        let localize = super::views::localized_reason;
        assert_eq!(
            localize("download failed: peer went away"),
            "загрузка не удалась: peer went away"
        );
        assert_eq!(
            localize("probe failed: bad header"),
            "проверка не удалась: bad header"
        );
        assert_eq!(
            localize("claimed 24 bit / 96000 Hz, measured 16 bit / 44100 Hz"),
            "обещано 24 бит / 96000 Гц, измерено 16 бит / 44100 Гц"
        );
        assert_eq!(
            localize("claimed 320 kbps, measured 128 kbps"),
            "обещано 320 кбит/с, измерено 128 кбит/с"
        );
        assert_eq!(
            localize("отброшен lossless-фильтром: в выдаче есть lossless-кандидаты"),
            "отброшен lossless-фильтром: в выдаче есть lossless-кандидаты"
        );
        assert_eq!(
            localize("mystery"),
            "mystery",
            "unknown text is not mangled"
        );
    }

    /// A fully rejected download tells the whole fallback story in the row
    /// detail, localized; nothing of the English pipeline wording leaks out.
    #[tokio::test]
    async fn rejected_download_names_every_reason_in_russian() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let worker_config = config.clone();
        let worker =
            worker::start_with(move || Ok(pipeline(Flaky::new(), &worker_config))).unwrap();

        let mut app = App::new(config);
        app.screen = Screen::Downloads;
        app.groups = vec![group("Get Lucky")];
        apply_action(&mut app, &worker, Action::DownloadBest);
        let job = app.active_download().unwrap();

        app.apply_worker_event(WorkerEvent::Download {
            job,
            row: 0,
            attempt: 1,
            source: SourceId::Soulseek,
            result: Ok(DownloadResult {
                path: PathBuf::new(),
                existing: false,
                quality: Quality::default(),
                lossy_reason: None,
                probe: crate::probe::ProbeResult {
                    container: Container::Opus,
                    bit_depth: None,
                    sample_rate: None,
                    bitrate_kbps: None,
                    duration_sec: None,
                    channels: None,
                },
                rejected: true,
                reason: Some("probe failed: bad header".into()),
                rejected_reasons: vec![
                    "download failed: peer went away".into(),
                    "probe failed: bad header".into(),
                ],
                attempts: 2,
            }),
        });

        assert_eq!(app.downloads[0].state, "не добыто");
        assert_eq!(
            app.downloads[0].detail.as_deref(),
            Some("отброшено: загрузка не удалась: peer went away; проверка не удалась: bad header"),
            "the full fallback story is localized and joined"
        );

        let text = render_text(&app);
        assert!(
            text.contains("отброшено"),
            "the summary is visible: {text:?}"
        );
        assert!(
            !text.contains("probe failed"),
            "English wording must not leak into the view: {text:?}"
        );
        drop(worker);
    }

    /// A download that succeeded after fallbacks keeps the history next to the
    /// library path, so the losses stay auditable.
    #[tokio::test]
    async fn accepted_download_keeps_rejection_history() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let worker_config = config.clone();
        let worker =
            worker::start_with(move || Ok(pipeline(Flaky::new(), &worker_config))).unwrap();

        let mut app = App::new(config);
        app.screen = Screen::Downloads;
        app.groups = vec![group("Get Lucky")];
        apply_action(&mut app, &worker, Action::DownloadBest);
        let job = app.active_download().unwrap();

        let path = dir
            .path()
            .join("library")
            .join("Daft Punk")
            .join("Get Lucky.flac");
        app.apply_worker_event(WorkerEvent::Download {
            job,
            row: 0,
            attempt: 2,
            source: SourceId::Soulseek,
            result: Ok(DownloadResult {
                path: path.clone(),
                existing: false,
                quality: Quality::default(),
                lossy_reason: None,
                probe: crate::probe::ProbeResult {
                    container: Container::Flac,
                    bit_depth: Some(16),
                    sample_rate: Some(44_100),
                    bitrate_kbps: None,
                    duration_sec: None,
                    channels: None,
                },
                rejected: false,
                reason: None,
                rejected_reasons: vec!["download failed: first peer offline".into()],
                attempts: 2,
            }),
        });

        assert_eq!(app.downloads[0].state, "готово");
        let expected = format!(
            "{} (отброшено: загрузка не удалась: first peer offline)",
            path.display()
        );
        assert_eq!(
            app.downloads[0].detail.as_deref(),
            Some(expected.as_str()),
            "the path leads, the rejection history follows"
        );
        drop(worker);
    }

    /// The row exists before completion and the reducer paints real bytes.
    #[tokio::test]
    async fn download_progress_is_visible_before_completion() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let source = Flaky::live_progress((25, Some(100)), gate.clone(), entered.clone());
        let worker_config = config.clone();
        let mut worker = worker::start_with(move || Ok(pipeline(source, &worker_config))).unwrap();

        let mut app = App::new(config);
        app.screen = Screen::Downloads;
        app.groups = vec![group("Get Lucky")];
        apply_action(&mut app, &worker, Action::DownloadBest);

        // The row is created on submit, before any byte arrives.
        assert_eq!(app.downloads.len(), 1, "the row appears immediately");
        assert_eq!(app.downloads[0].state, "ожидание");

        // The fake reports 25/100 and blocks; the live snapshot must land.
        entered.notified().await;
        let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(live) = worker.live.borrow().get(&0).copied()
                    && live.transferred == 25
                {
                    return live;
                }
                worker.live.changed().await.unwrap();
            }
        })
        .await
        .expect("the fake must publish progress");
        app.apply_live(Some(snapshot));

        assert_eq!(app.downloads[0].transferred, 25);
        assert_eq!(app.downloads[0].total, Some(100));
        assert_eq!(app.downloads[0].state, "загрузка");
        assert_eq!(app.downloads.len(), 1, "no duplicate row while running");

        let text = render_text(&app);
        assert!(
            text.contains("25%"),
            "the gauge shows a real ratio: {text:?}"
        );
        assert!(text.contains("Get Lucky"));

        // Navigation and quit stay live while the transfer is blocked.
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        )
        .unwrap();
        assert_ne!(
            app.screen,
            Screen::Downloads,
            "navigation must work while the transfer is blocked"
        );
        step(
            &mut app,
            &worker,
            UiEvent::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
        )
        .unwrap();
        assert!(app.should_quit, "quit must not wait for the transfer");
        drop(worker); // the blocking source is left behind on purpose
    }

    /// An unknown total is indeterminate: never `0%`, never a fake ratio.
    #[test]
    fn unknown_total_never_shows_percent() {
        for total in [None, Some(0)] {
            let mut app = App::new(Config::default());
            app.screen = Screen::Downloads;
            app.downloads.push(DownloadItem {
                title: "Get Lucky".into(),
                source: SourceId::Soulseek,
                state: "загрузка".into(),
                transferred: 25,
                total,
                speed: None,
                detail: None,
            });
            app.downloads_selected = Some(0);

            let text = render_text(&app);
            assert!(
                !text.contains('%'),
                "an unknown total must not claim a percentage ({total:?}): {text:?}"
            );
            assert!(
                text.contains("25"),
                "the real byte count stays visible ({total:?}): {text:?}"
            );
        }
    }

    /// A fallback attempt replaces the transfer: old bytes never leak forward.
    #[tokio::test]
    async fn fallback_resets_attempt_progress() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let source = Flaky::new();
        let worker_config = config.clone();
        let worker = worker::start_with(move || Ok(pipeline(source, &worker_config))).unwrap();

        let mut app = App::new(Config::default());
        app.screen = Screen::Downloads;
        app.groups = vec![group("Get Lucky")];
        apply_action(&mut app, &worker, Action::DownloadBest);
        let job = app.active_download().unwrap();

        // First attempt: 90 of 100 bytes, then it is abandoned.
        app.apply_live(Some(DownloadLive {
            job,
            row: 0,
            attempt: 1,
            source: SourceId::Soulseek,
            phase: Phase::Transferring,
            transferred: 90,
            total: Some(100),
            speed: Some(10),
            measured_at: Instant::now(),
        }));
        assert_eq!(app.downloads[0].transferred, 90);

        // Second attempt starts on another source and must start from zero.
        app.apply_live(Some(DownloadLive {
            job,
            row: 0,
            attempt: 2,
            source: SourceId::Qobuz,
            phase: Phase::Transferring,
            transferred: 0,
            total: None,
            speed: None,
            measured_at: Instant::now(),
        }));
        assert_eq!(app.downloads[0].transferred, 0, "bytes reset per attempt");
        assert_eq!(app.downloads[0].total, None, "total resets per attempt");
        assert_eq!(app.downloads[0].speed, None, "speed resets per attempt");
        assert_eq!(app.downloads[0].source, SourceId::Qobuz, "source follows");

        // A late event from the abandoned attempt changes nothing.
        app.apply_live(Some(DownloadLive {
            job,
            row: 0,
            attempt: 1,
            source: SourceId::Soulseek,
            phase: Phase::Transferring,
            transferred: 95,
            total: Some(100),
            speed: Some(10),
            measured_at: Instant::now(),
        }));
        assert_eq!(app.downloads[0].transferred, 0, "stale attempt ignored");
        assert_eq!(app.downloads[0].source, SourceId::Qobuz);

        // Overshoot is clamped by the view, not asserted away.
        app.apply_live(Some(DownloadLive {
            job,
            row: 0,
            attempt: 2,
            source: SourceId::Qobuz,
            phase: Phase::Transferring,
            transferred: 150,
            total: Some(100),
            speed: None,
            measured_at: Instant::now(),
        }));
        let text = render_text(&app);
        assert!(text.contains("100%"), "overshoot clamps to 100%: {text:?}");
        assert_eq!(app.downloads.len(), 1, "one row survives the fallback");
    }

    /// A finished transfer is not a verified file: the phase becomes "проверка".
    #[tokio::test]
    async fn transfer_finished_is_not_verified_success() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let source = Flaky {
            single: true,
            ..Flaky::new()
        };
        let worker_config = config.clone();
        let worker = worker::start_with(move || Ok(pipeline(source, &worker_config))).unwrap();

        let mut app = App::new(Config::default());
        app.groups = vec![group("Get Lucky")];
        apply_action(&mut app, &worker, Action::DownloadBest);
        let job = app.active_download().unwrap();

        app.apply_live(Some(finished_live(job, 0, 1)));
        assert_eq!(
            app.downloads[0].state, "проверка",
            "the transfer finished, verification did not run yet"
        );
        assert_ne!(app.downloads[0].state, "готово");

        // A rejected result with an empty path is never a success, even when the
        // pipeline reports a `rejected` outcome with a reason.
        app.apply_worker_event(WorkerEvent::Download {
            job,
            row: 0,
            attempt: 1,
            source: SourceId::Soulseek,
            result: Ok(empty_result("все кандидаты отбракованы")),
        });
        assert_eq!(app.downloads[0].state, "не добыто");
        drop(worker);
    }

    /// Every terminal outcome clears busy and leaves a clear status behind.
    #[tokio::test]
    async fn download_terminal_outcomes_clear_busy() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let worker_config = config.clone();
        let source = Flaky {
            fail_download: Some("peer went away".into()),
            ..Flaky::new()
        };
        let worker = worker::start_with(move || Ok(pipeline(source, &worker_config))).unwrap();

        let mut app = App::new(config);
        app.groups = vec![group("Get Lucky")];
        apply_action(&mut app, &worker, Action::DownloadBest);
        let job = app.active_download().unwrap();

        // An error outcome from the pipeline.
        app.apply_worker_event(WorkerEvent::Download {
            job,
            row: 0,
            attempt: 1,
            source: SourceId::Soulseek,
            result: Err("download failed: peer went away".into()),
        });
        assert_eq!(app.downloads[0].state, "ошибка");
        assert!(app.downloads[0].detail.is_some(), "the reason is visible");

        // The job terminal releases busy for the whole queue.
        app.apply_worker_event(WorkerEvent::Finished(job));
        assert_eq!(app.active_download(), None, "busy is cleared");
        assert!(!app.activity.contains("загрузка…"), "no stale phase");
        assert!(app.activity.contains("peer"), "{}", app.activity);
        drop(worker);
    }

    /// A queued job cancelled before it is dequeued still yields one terminal.
    #[tokio::test]
    async fn cancelling_a_queued_job_still_delivers_one_cancelled_terminal() {
        let config = Config::default();
        let (mut worker, entered, gate) = gated_worker(config.clone(), false);
        let mut app = App::new(config);
        // The first search blocks inside its source gate, so the second command
        // waits in the queue; cancelling it must not drop its terminal outcome.
        apply_action(&mut app, &worker, Action::Search);
        entered.notified().await;
        apply_action(&mut app, &worker, Action::CheckSources);
        let cancelled = app.sources_job.expect("the second job is queued");
        worker.cancel(cancelled);
        // Release the blocked search so the loop dequeues the cancelled command.
        gate.notify_one();

        let mut cancellations = 0;
        let mut finished = 0;
        tokio::time::timeout(Duration::from_secs(10), async {
            while cancellations + finished == 0 {
                let Some(event) = worker.events.recv().await else {
                    break;
                };
                match event {
                    WorkerEvent::Cancelled(id) if id == cancelled => cancellations += 1,
                    WorkerEvent::Finished(id) if id == cancelled => finished += 1,
                    _ => {}
                }
            }
        })
        .await
        .expect("the cancelled queued job must report a terminal outcome");
        drop(worker);
        assert_eq!(cancellations, 1, "exactly one Cancelled terminal");
        assert_eq!(finished, 0, "a cancelled job is never reported finished");
    }

    /// A partial snapshot paints the results while the job still runs: busy
    /// stays, and the terminal event is the only thing that clears it.
    #[tokio::test]
    async fn search_partial_updates_groups_but_keeps_search_busy() {
        let config = Config::default();
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let source = Streaming {
            gate: gate.clone(),
            entered: entered.clone(),
        };
        let worker_config = config.clone();
        let mut worker =
            worker::start_with(move || Ok(pipeline_generic(Box::new(source), &worker_config)))
                .unwrap();

        let mut app = App::new(config);
        app.screen = Screen::Results;
        apply_action(&mut app, &worker, Action::Search);
        let job = app.search_job.expect("the search is running");
        entered.notified().await;

        // Drain the two partials the fake offered before blocking.
        let mut seen = 0;
        tokio::time::timeout(Duration::from_secs(10), async {
            while seen < 2 {
                let Some(event) = worker.events.recv().await else {
                    panic!("the worker must keep streaming");
                };
                let WorkerEvent::SearchPartial(id, groups) = event else {
                    // Startup and footer events may interleave; they are not the
                    // subject of this test.
                    step(&mut app, &worker, UiEvent::Worker(Some(event))).unwrap();
                    continue;
                };
                assert_eq!(id, job);
                assert_eq!(groups.len(), seen + 1, "the snapshot is the whole list");
                step(
                    &mut app,
                    &worker,
                    UiEvent::Worker(Some(WorkerEvent::SearchPartial(id, groups))),
                )
                .unwrap();
                seen += 1;
            }
        })
        .await
        .expect("the fake must stream two partials");

        assert_eq!(app.groups.len(), 2, "partials reach the results list");
        assert_eq!(app.groups[1].primary.title, "two");
        assert_eq!(app.search_job, Some(job), "partials never clear busy");
        assert!(app.activity.contains("поиск…"), "{}", app.activity);
        assert!(!app.should_quit);
        draw_test(&app);

        // The terminal event finalizes: it lands last and clears busy.
        gate.notify_one();
        let mut finished = false;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !finished {
                let event = worker.events.recv().await;
                if matches!(event, Some(WorkerEvent::Finished(id)) if id == job) {
                    finished = true;
                }
                step(&mut app, &worker, UiEvent::Worker(event)).unwrap();
            }
        })
        .await
        .expect("the terminal must arrive after the partials");
        assert!(app.search_job.is_none(), "the terminal clears busy");
        assert_eq!(app.groups.len(), 3, "the terminal list is authoritative");
        assert_eq!(app.selected, 0);
    }

    /// A partial of a superseded job is dropped and cannot repaint the list.
    #[tokio::test]
    async fn stale_search_partial_is_dropped() {
        let mut app = App::new(Config::default());
        app.search_job = Some(5);
        app.results_generation = 5;
        app.groups = vec![group("current")];

        app.apply_worker_event(WorkerEvent::SearchPartial(4, vec![group("stale")]));
        assert_eq!(app.groups.len(), 1);
        assert_eq!(app.groups[0].primary.title, "current");

        // A partial that matched, then a newer search, then the same job again:
        // the old id must stay dead for good.
        app.apply_worker_event(WorkerEvent::SearchPartial(5, vec![group("fresh")]));
        assert_eq!(app.groups[0].primary.title, "fresh");
        app.search_job = Some(6);
        app.apply_worker_event(WorkerEvent::SearchPartial(5, vec![group("late")]));
        assert_eq!(app.groups[0].primary.title, "fresh", "late staleness wins");
    }

    /// Clamping keeps the cursor in range and never invents a selection.
    #[test]
    fn search_partial_clamps_the_selection_and_marked_rows() {
        let mut app = App::new(Config::default());
        app.search_job = Some(3);
        app.groups = vec![group("a"), group("b"), group("c")];
        app.selected = 2;
        app.marked = [0, 1, 2].into_iter().collect();

        app.apply_worker_event(WorkerEvent::SearchPartial(3, vec![group("a")]));
        assert_eq!(app.groups.len(), 1);
        assert_eq!(app.selected, 0, "the cursor clamps into the new length");
        assert_eq!(app.marked, [0].into_iter().collect(), "marks are clamped");

        // A snapshot that still holds the selected row keeps the cursor.
        app.groups = vec![group("a"), group("b")];
        app.selected = 1;
        app.apply_worker_event(WorkerEvent::SearchPartial(
            3,
            vec![group("a"), group("b"), group("c")],
        ));
        assert_eq!(app.selected, 1);
    }

    /// A partial never resurrects a cancelled job or a quit shell.
    #[test]
    fn search_partial_is_ignored_for_a_cancelled_or_quit_job() {
        let mut app = App::new(Config::default());
        app.search_job = Some(8);
        app.groups = vec![group("before")];
        app.search_job = None; // cancelled
        app.apply_worker_event(WorkerEvent::SearchPartial(8, vec![group("after")]));
        assert_eq!(app.groups[0].primary.title, "before");

        app.search_job = Some(9);
        app.should_quit = true;
        app.apply_worker_event(WorkerEvent::SearchPartial(9, vec![group("after")]));
        assert_eq!(app.groups[0].primary.title, "before");
    }

    /// A source error inside a running search is journaled, never terminal.
    #[test]
    fn source_error_is_journaled_without_breaking_the_search() {
        let mut app = App::new(Config::default());
        app.search_job = Some(12);
        app.apply_worker_event(WorkerEvent::Log(
            "источник qobuz: поиск не удался: connection refused".into(),
        ));
        assert_eq!(app.search_job, Some(12), "the search keeps running");
        let line = app
            .log
            .iter()
            .find(|entry| entry.message.contains("qobuz"))
            .expect("the failure must reach the journal");
        assert_eq!(line.level, "источник");
    }

    /// The Settings toggles come from the registry itself, so a source added to
    /// `SourceId` cannot be silently missing from the screen.
    #[test]
    fn source_names_cover_every_registered_source() {
        let config = Config::default();
        let names = source_names(&config);
        for source in crate::sources::registry(&config, &crate::config::Credentials::default()) {
            let id = source.id().as_str();
            assert!(
                names.iter().any(|name| name == id),
                "the settings screen must offer {id}: {names:?}"
            );
        }
    }

    /// `torrent` is a known toggle but stays off by default.
    #[test]
    fn source_names_include_torrent_but_not_by_default() {
        let config = Config::default();
        let names = source_names(&config);
        assert!(
            names.iter().any(|name| name == "torrent"),
            "torrent must be togglable: {names:?}"
        );
        assert!(
            !config.sources.enabled.iter().any(|name| name == "torrent"),
            "torrent must not be enabled by default"
        );
    }

    /// The drawn frame as one string per row, for width assertions.
    fn render_rows(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    /// A partial Expand moves the footer counter. With a download intent armed
    /// (`a` on Results), nothing else moves: the screen stays on Results and
    /// the ranked list is left to the terminal event.
    #[test]
    fn expand_partial_updates_activity_with_counter() {
        let mut app = App::new(Config::default());
        app.screen = Screen::Results;
        app.groups = vec![group("Get Lucky")];
        app.expand_job = Some((7, app.results_generation, 0, app.groups[0].clone()));
        app.pending_download = Some(0);

        app.apply_worker_event(WorkerEvent::ExpandPartial {
            job: 7,
            source: SourceId::Soulseek,
            found: vec![candidate(&app.groups[0].primary, "live.flac", 16, 44_100)],
            total: 2,
        });

        assert!(app.activity.contains("кандидаты…"), "{}", app.activity);
        assert!(app.activity.contains("найдено 1"), "{}", app.activity);
        assert_eq!(
            app.screen,
            Screen::Results,
            "a background Expand must not move the screen"
        );
        assert!(
            app.candidates.is_empty(),
            "the ranked list waits for the terminal event"
        );
        assert!(app.expand_job.is_some(), "partials never clear busy");

        // A fuller snapshot raises the counter.
        app.apply_worker_event(WorkerEvent::ExpandPartial {
            job: 7,
            source: SourceId::Qobuz,
            found: vec![
                candidate(&app.groups[0].primary, "one.flac", 24, 96_000),
                candidate(&app.groups[0].primary, "two.flac", 16, 44_100),
            ],
            total: 2,
        });
        assert!(app.activity.contains("найдено 2"), "{}", app.activity);
    }

    /// The search footer shows how many groups the partial snapshot holds: the
    /// count is visible without opening the journal.
    #[test]
    fn search_partial_shows_in_footer_not_only_log() {
        let mut app = App::new(Config::default());
        app.search_job = Some(4);
        app.apply_worker_event(WorkerEvent::SearchPartial(4, vec![group("a"), group("b")]));

        assert!(app.activity.contains("поиск…"), "{}", app.activity);
        assert!(
            app.activity.contains("найдено 2"),
            "the footer reflects the partial count: {}",
            app.activity
        );
        assert!(
            app.log
                .iter()
                .any(|entry| entry.message.contains("промежуточно групп: 2")),
            "the journal keeps its line too"
        );

        // A snapshot of another job moves neither the list nor the counter.
        app.apply_worker_event(WorkerEvent::SearchPartial(3, vec![group("late")]));
        assert_eq!(app.groups.len(), 2);
        assert!(
            app.activity.contains("найдено 2"),
            "a stale partial must not move the counter: {}",
            app.activity
        );
    }

    /// The live counter and the partial list must not push the frame past
    /// 80x24: every row stays inside the width, the footer keeps its counter
    /// and the candidates table shows the snapshot with its quality.
    #[test]
    fn expand_partial_does_not_break_80x24() {
        let mut app = App::new(Config::default());
        app.screen = Screen::Candidates;
        app.groups = vec![group("Get Lucky")];
        app.expand_job = Some((9, app.results_generation, 0, app.groups[0].clone()));

        app.apply_worker_event(WorkerEvent::ExpandPartial {
            job: 9,
            source: SourceId::Soulseek,
            found: vec![
                candidate(&app.groups[0].primary, "live-one.flac", 24, 96_000),
                candidate(&app.groups[0].primary, "live-two.flac", 16, 44_100),
            ],
            total: 3,
        });

        let rows = render_rows(&app, 80, 24);
        for (y, row) in rows.iter().enumerate() {
            assert!(
                row.chars().count() <= 80,
                "row {y} overflows 80 columns: {row:?}"
            );
        }
        let footer = rows.last().unwrap().clone();
        assert!(
            footer.contains("найдено 2"),
            "the live counter is on the status row: {footer:?}"
        );
        let joined = rows.join("\n");
        assert!(
            joined.contains("24/96 FLAC"),
            "the partial candidate shows its quality: {joined:?}"
        );
        assert!(
            joined.contains("Get Lucky"),
            "the title still names the expanded group: {joined:?}"
        );
    }

    #[test]
    fn enter_on_partial_candidates_waits_for_the_final_ranking() {
        let mut app = App::new(Config::default());
        app.groups = vec![group("Get Lucky")];
        app.expand_job = Some((7, app.results_generation, 0, app.groups[0].clone()));
        app.apply_worker_event(WorkerEvent::ExpandPartial {
            job: 7,
            source: SourceId::Soulseek,
            found: vec![candidate(&app.groups[0].primary, "slow.flac", 16, 44100)],
            total: 2,
        });
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.pending_download, Some(0));
        assert!(app.pending.is_empty());
        let best = candidate(&app.groups[0].primary, "best.flac", 24, 96000);
        app.apply_worker_event(WorkerEvent::Expand(
            7,
            Ok(CandidateReport {
                candidates: vec![best.clone()],
                ..CandidateReport::default()
            }),
        ));
        assert!(matches!(
            &app.pending[..],
            [Action::DownloadRanked { candidates, .. }] if candidates[0] == best
        ));
    }

    /// An explicit Expand shows the candidates as the sources answer, before
    /// the terminal event ranks them.
    #[test]
    fn expand_partial_shows_live_candidates_on_an_explicit_expand() {
        let mut app = App::new(Config::default());
        app.screen = Screen::Results;
        app.groups = vec![group("Get Lucky")];
        app.selected = 0;
        app.expand_job = Some((7, app.results_generation, 0, app.groups[0].clone()));

        app.apply_worker_event(WorkerEvent::ExpandPartial {
            job: 7,
            source: SourceId::Soulseek,
            found: vec![candidate(&app.groups[0].primary, "live.flac", 16, 44_100)],
            total: 2,
        });

        assert_eq!(
            app.screen,
            Screen::Candidates,
            "the live list is shown as it fills"
        );
        assert_eq!(app.expanded, Some(0));
        assert_eq!(app.candidates.len(), 1);
        assert!(app.expand_job.is_some(), "busy stays until the terminal");
        let text = render_text(&app);
        assert!(
            text.contains("16/44 FLAC"),
            "the live row carries its quality: {text:?}"
        );

        // The snapshot replaces the list wholesale; the cursor clamps.
        app.selected = 5;
        app.apply_worker_event(WorkerEvent::ExpandPartial {
            job: 7,
            source: SourceId::Soulseek,
            found: Vec::new(),
            total: 2,
        });
        assert!(app.candidates.is_empty());
        assert_eq!(app.selected, 0, "the cursor clamps into the new length");
        assert!(app.activity.contains("найдено 0"), "{}", app.activity);
    }

    /// A stale Expand partial paints nothing: another job's snapshot, a
    /// superseded generation and a changed selection are all dead.
    #[test]
    fn stale_expand_partial_paints_nothing() {
        let mut app = App::new(Config::default());
        app.screen = Screen::Results;
        app.groups = vec![group("Get Lucky")];
        app.expand_job = Some((7, app.results_generation, 0, app.groups[0].clone()));

        // Another job's partial.
        app.apply_worker_event(WorkerEvent::ExpandPartial {
            job: 6,
            source: SourceId::Soulseek,
            found: vec![candidate(&app.groups[0].primary, "stale.flac", 16, 44_100)],
            total: 1,
        });
        assert!(app.candidates.is_empty());
        assert!(
            !app.activity.contains("найдено"),
            "a foreign partial moves no counter: {}",
            app.activity
        );

        // The selection changed under the job: the snapshot is outdated.
        app.groups = vec![group("Another")];
        app.apply_worker_event(WorkerEvent::ExpandPartial {
            job: 7,
            source: SourceId::Soulseek,
            found: vec![candidate(&app.groups[0].primary, "late.flac", 16, 44_100)],
            total: 1,
        });
        assert!(app.candidates.is_empty(), "a stale snapshot paints nothing");
        assert_eq!(app.screen, Screen::Results);
    }

    /// The candidate sources answer one by one: the observer sees every
    /// snapshot as it grows, and the final report equals the unobserved
    /// collection.
    #[tokio::test]
    async fn candidate_partials_stream_and_the_final_report_matches() {
        use crate::sources::CandidateObserver;

        #[derive(Default)]
        struct Recording(std::sync::Mutex<Vec<(usize, usize)>>);
        impl CandidateObserver for Recording {
            fn on_partial(&self, _source: SourceId, found: &[Candidate], total: usize) {
                if let Ok(mut seen) = self.0.lock() {
                    seen.push((found.len(), total));
                }
            }
        }

        /// A source whose candidate list answers after an optional gate. The
        /// gate blocks the first call only: a second collection (the
        /// unobserved comparison) must not wait for a release nobody will
        /// send.
        struct Stalled {
            found: Vec<Candidate>,
            gate: Option<std::sync::Arc<tokio::sync::Notify>>,
            entered: Option<std::sync::Arc<tokio::sync::Notify>>,
            blocked: std::sync::atomic::AtomicBool,
        }

        #[async_trait]
        impl Source for Stalled {
            fn id(&self) -> SourceId {
                SourceId::Soulseek
            }

            fn capabilities(&self) -> Capabilities {
                Capabilities {
                    audio: true,
                    metadata_only: false,
                    lossless: true,
                    needs_auth: false,
                }
            }

            fn auth_state(&self) -> AuthState {
                AuthState::NotNeeded
            }

            async fn search(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
                Ok(Vec::new())
            }

            async fn resolve(&self, _q: &Query) -> anyhow::Result<Vec<Release>> {
                Ok(Vec::new())
            }

            async fn candidates(&self, _release: &Release) -> anyhow::Result<Vec<Candidate>> {
                if let (Some(gate), Some(entered)) = (&self.gate, &self.entered)
                    && !self.blocked.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    entered.notify_one();
                    gate.notified().await;
                }
                Ok(self.found.clone())
            }

            async fn download(
                &self,
                _candidate: &Candidate,
                _dest: &Path,
                _sink: &dyn ProgressSink,
            ) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path());
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = group("Get Lucky").primary;
        let fast = Stalled {
            found: vec![candidate(&release, "fast.flac", 16, 44_100)],
            gate: None,
            entered: None,
            blocked: false.into(),
        };
        let slow = Stalled {
            found: vec![
                candidate(&release, "slow-one.flac", 24, 96_000),
                candidate(&release, "slow-two.flac", 16, 44_100),
            ],
            gate: Some(gate.clone()),
            entered: Some(entered.clone()),
            blocked: false.into(),
        };
        let pipeline = Pipeline::new(
            config.clone(),
            Db::open_in_memory().expect("in-memory database"),
            vec![Box::new(fast), Box::new(slow)],
        );
        let recorder = Recording::default();

        // Release the gate as soon as the slow source reaches it.
        let gate_for_task = gate.clone();
        let entered_for_task = entered.clone();
        tokio::spawn(async move {
            entered_for_task.notified().await;
            gate_for_task.notify_one();
        });

        let group = group("Get Lucky");
        let report = pipeline.candidates_observed(&group, &recorder).await;

        let snapshots = recorder.0.lock().unwrap().clone();
        assert_eq!(
            snapshots,
            vec![(1, 2), (3, 2)],
            "each source answer grows the snapshot; total counts the sources"
        );
        assert_eq!(report.candidates.len(), 3, "every candidate is collected");
        assert!(
            report.candidates[0].quality.bit_depth == Some(24),
            "the final report is ranked"
        );
        // The observed run equals the unobserved one, whatever the timing was.
        let again = pipeline.candidates_reporting(&group).await;
        assert_eq!(report, again, "the report does not depend on the observer");
    }

    fn container(kind: GroupKind) -> ReleaseGroup {
        ReleaseGroup::container(
            kind,
            Release {
                title: "container".to_string(),
                artist: "Daft Punk".to_string(),
                album: None,
                track_no: None,
                duration_sec: None,
                isrc: None,
                year: None,
                source: SourceId::Soulseek,
                source_item_id: "container-1".to_string(),
            },
        )
    }

    /// A worker whose fake source resolves these titles for a container.
    fn container_worker(config: Config, titles: &[&str]) -> WorkerHandle {
        let mut source = Flaky::new();
        source.container_tracks = titles.iter().map(|title| title.to_string()).collect();
        worker::start_with(move || Ok(pipeline(source, &config))).unwrap()
    }

    /// Enter on an album inserts its tracks under the container, one row each,
    /// and the container itself stays where it was.
    #[tokio::test]
    async fn album_enter_inserts_tracks_under_the_container() {
        let config = Config::default();
        let mut worker = container_worker(config.clone(), &["One More Time", "Aerodynamic"]);
        let mut app = App::new(config);
        app.screen = Screen::Results;
        app.groups = vec![group("first"), container(GroupKind::Album), group("last")];
        app.selected = 1;

        apply_action(&mut app, &worker, Action::Expand);
        assert!(
            app.container_job.is_some(),
            "the container expand is in flight"
        );
        settle(&mut app, &mut worker).await;

        assert_eq!(app.groups.len(), 5, "two tracks were inserted");
        assert_eq!(
            app.groups[1].kind,
            GroupKind::Album,
            "the container stayed put"
        );
        assert_eq!(app.groups[2].primary.title, "One More Time");
        assert_eq!(app.groups[3].primary.title, "Aerodynamic");
        assert_eq!(
            app.groups[4].primary.title, "last",
            "rows after keep their order"
        );
        assert_eq!(app.selected, 2, "the cursor lands on the first track");
        assert!(app.candidates.is_empty(), "no candidate expansion ran");
        assert!(app.expand_job.is_none());

        // A second Enter on the same container replaces the block, never stacks it.
        app.selected = 1;
        apply_action(&mut app, &worker, Action::Expand);
        settle(&mut app, &mut worker).await;
        assert_eq!(app.groups.len(), 5, "no duplicate block on re-expansion");

        let text = render_text(&app);
        assert!(text.contains("альбом"), "the row is labelled: {text:?}");
        drop(worker);
    }

    /// A playlist marks every inserted track, so `d` stages one download per
    /// track and never the container itself.
    #[tokio::test]
    async fn playlist_enter_marks_every_track_for_group_download() {
        let config = Config::default();
        let mut worker = container_worker(config.clone(), &["track one", "track two"]);
        let mut app = App::new(config);
        app.screen = Screen::Results;
        app.groups = vec![container(GroupKind::Playlist)];
        app.selected = 0;

        apply_action(&mut app, &worker, Action::Expand);
        settle(&mut app, &mut worker).await;

        assert_eq!(app.groups.len(), 3);
        assert_eq!(app.groups[0].kind, GroupKind::Playlist);
        assert!(app.marked.contains(&1) && app.marked.contains(&2));
        assert!(app.candidates.is_empty());

        // The group download is the existing DownloadMarked over the marked rows.
        let downloads_before = app.downloads.len();
        apply_action(&mut app, &worker, Action::DownloadMarked);
        assert_eq!(
            app.downloads.len() - downloads_before,
            2,
            "one row per track, none for the container"
        );
        drop(worker);
    }

    /// Without a Spotify user token a playlist is refused before any work is
    /// submitted: no job starts, nothing panics, the note explains why.
    #[tokio::test]
    async fn playlist_without_user_token_does_not_start_work() {
        let config = Config::default();
        let worker = container_worker(config.clone(), &["track one"]);
        let mut app = App::new(config);
        app.screen = Screen::Results;
        app.groups = vec![ReleaseGroup::container(
            GroupKind::Playlist,
            Release {
                source: SourceId::Spotify,
                ..container(GroupKind::Playlist).primary
            },
        )];

        assert_eq!(app.enter_plan(), Some(EnterPlan::LoginRequired));
        apply_action(&mut app, &worker, Action::Expand);

        assert!(app.container_job.is_none(), "the source was never asked");
        assert_eq!(app.groups.len(), 1, "no tracks arrived");
        assert!(
            app.log
                .iter()
                .any(|entry| entry.message == PLAYLIST_LOGIN_NOTE),
            "the note is journalled: {:?}",
            app.log
        );
        draw_test(&app);
        drop(worker);
    }
}
