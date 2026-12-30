//! The CLI facade: one `clap` tree over the pipeline, the library and the shell.
//!
//! [`run`] is what `main` calls: it locates the configuration through the XDG
//! helpers in [`crate::config`], loads it and hands everything to
//! [`run_with`]. [`run_with`] is the testable core — the configuration, the
//! credentials and the output writer all come from the caller, so tests never
//! touch the real configuration directory or the real state database.
//!
//! Three rules run through the whole module:
//!
//! * destructive library actions require explicit application and consent;
//! * `--json` and `--ndjson-progress` own stdout completely, so every line a
//!   machine consumer reads is data. Diagnostic messages, including the
//!   credentials-permission warning, go to stderr;
//! * a command line without a subcommand is the third mode: [`should_launch_tui`]
//!   hands it to [`crate::tui::run`], unless `--no-tui` asked for a headless
//!   run, which then has nothing to do and fails with a hint.

use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::auth::describe_status;
use crate::config::{self, Config, Credentials};
use crate::db::{Db, TrackRecord};
use crate::dedup::{self, DeletionPlan};
use crate::fetch::ProgressSink;
use crate::library::absolute_path;
use crate::links::Link;
use crate::matching::{GroupKind, ReleaseGroup, isrc_chars, norm, recording_title};
use crate::model::{Candidate, Quality, SourceId};
use crate::pipeline::{CandidateReport, Pipeline, candidate_error_line};
use crate::sources::soulseek::is_relevant_to;
use crate::sources::{
    self, Capabilities, Query, QueryItem, SearchObserver, SearchProgress, SearchState, SourceIssue,
};

#[cfg(test)]
mod tests;

/// Parsed command line of the `maxfetch` binary.
#[derive(Debug, Parser)]
#[command(
    name = "maxfetch",
    version,
    about = "Скачивание треков в максимально возможном качестве"
)]
pub struct Cli {
    /// Library root; overrides `library.path` in memory only.
    #[arg(long, global = true)]
    pub library: Option<PathBuf>,
    /// Sources to use, comma separated.
    #[arg(long, global = true, value_delimiter = ',')]
    pub source: Vec<String>,
    /// Print the plan, change nothing on disk.
    #[arg(long, global = true)]
    pub dry_run: bool,
    /// Machine-readable output.
    #[arg(long, global = true)]
    pub json: bool,
    /// One JSON progress event per line instead of human-readable output.
    #[arg(long, global = true)]
    pub ndjson_progress: bool,
    /// Never start the interactive shell; without a subcommand this is an error.
    #[arg(long, global = true)]
    pub no_tui: bool,
    /// Omitted, the binary opens the interactive shell unless `--no-tui` is set.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Whether a parsed command line should open the interactive shell.
///
/// The whole decision lives here: `src/main.rs` keeps calling `cli::run`, and
/// `run_with_writers` is the only caller, so tests can pin the truth table
/// without a terminal. `--no-tui` always wins over the absence of a subcommand.
pub fn should_launch_tui(has_subcommand: bool, no_tui: bool) -> bool {
    !has_subcommand && !no_tui
}

/// The six top-level commands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Search the sources for a track.
    Search {
        /// Free-text query or a supported HTTP(S) link.
        query: String,
    },
    /// Find and download tracks.
    Fetch {
        /// Free-text query or a supported HTTP(S) link.
        query: Option<String>,
        /// Playlist URL.
        #[arg(long)]
        playlist: Option<String>,
        /// Spotify track URL.
        #[arg(long)]
        spotify_track: Option<String>,
        /// Spotify playlist URL.
        #[arg(long)]
        spotify_playlist: Option<String>,
        /// Generic page URL.
        #[arg(long)]
        page: Option<String>,
        /// SoundCloud track URL.
        #[arg(long)]
        soundcloud: Option<String>,
        /// CSV file with `artist,title[,album,isrc]` rows.
        #[arg(long)]
        input: Option<String>,
    },
    /// Inspect the local library.
    Library {
        #[command(subcommand)]
        command: LibraryCommand,
    },
    /// Inspect or set up source credentials.
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Inspect the compiled-in sources.
    Sources {
        #[command(subcommand)]
        command: SourcesCommand,
    },
    /// Inspect or change the configuration.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

/// `maxfetch library …`
#[derive(Debug, Subcommand)]
pub enum LibraryCommand {
    /// Index audio files that the database does not know yet.
    Scan,
    /// Plan duplicate removal; deletes only with `--apply --delete`.
    Dedupe {
        /// Combine with `--delete` to actually remove files.
        #[arg(long)]
        apply: bool,
        /// Combine with `--apply` to actually remove files.
        #[arg(long)]
        delete: bool,
        /// Skip the interactive confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Compare indexed tracks with an authorized collection. Preview unless --apply.
    Upgrade(crate::upgrade::Options),
    /// List every indexed track.
    List,
}

/// `maxfetch auth …`
#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Log in to a source.
    Login {
        /// Source id, e.g. `soulseek`.
        source: String,
    },
    /// Show which credential sections are configured.
    Status,
}

/// `maxfetch sources …`
#[derive(Debug, Subcommand)]
pub enum SourcesCommand {
    /// Show the state of every compiled-in source.
    Check,
}

/// `maxfetch config …`
#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Set a configuration key.
    Set {
        /// Key to set; only `library` is supported.
        key: String,
        /// New value.
        value: String,
    },
}

/// One row of a `fetch --input` CSV file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackInput {
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub isrc: Option<String>,
}

/// One NDJSON progress event; `kind` serialises under the key `event`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ExportEvent {
    #[serde(rename = "event")]
    pub kind: String,
    pub detail: String,
}

/// The raw `fetch` arguments, kept together so the command body stays readable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FetchRequest {
    query: Option<String>,
    playlist: Option<String>,
    spotify_track: Option<String>,
    spotify_playlist: Option<String>,
    page: Option<String>,
    soundcloud: Option<String>,
    input: Option<String>,
}

/// What `fetch` was asked to work on.
#[derive(Clone, Debug, PartialEq)]
enum Request {
    /// Rows of a `--input` CSV file, in file order, plus the rows that could
    /// not be parsed.
    Rows(Vec<TrackInput>, Vec<RowError>),
    /// A single text or URL query.
    Query(Query),
}

/// Output switches shared by the commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OutputMode {
    json: bool,
    ndjson: bool,
}

impl OutputMode {
    /// True when stdout must carry machine data only.
    fn machine(&self) -> bool {
        self.json || self.ndjson
    }
}

/// Progress sink that records events as NDJSON lines in an in-memory buffer.
///
/// [`ProgressSink`] is `Send + Sync` and takes `&self`, while the command
/// writes through `&mut dyn Write`, which is neither. The shared buffer bridges
/// the two: the sink pushes finished lines, the command drains them into `out`
/// at step boundaries.
#[derive(Clone, Debug, Default)]
struct NdjsonSink {
    enabled: bool,
    interactive: bool,
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl NdjsonSink {
    fn new(mode: OutputMode) -> NdjsonSink {
        NdjsonSink {
            enabled: mode.ndjson,
            interactive: !mode.machine(),
            buffer: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn push(&self, kind: &str, detail: String) {
        if !self.enabled {
            return;
        }
        let line = ndjson_progress_line(&ExportEvent {
            kind: kind.to_string(),
            detail,
        });
        let mut buffer = self.buffer();
        buffer.extend_from_slice(line.as_bytes());
    }

    /// Writes everything buffered so far into `out` and flushes it.
    fn drain_into(&self, out: &mut dyn Write) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let bytes = {
            let mut buffer = self.buffer();
            std::mem::take(&mut *buffer)
        };
        if bytes.is_empty() {
            return Ok(());
        }
        out.write_all(&bytes)?;
        out.flush()?;
        Ok(())
    }

    /// The buffer, recovered even if another thread panicked while holding it.
    fn buffer(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
        match self.buffer.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

#[async_trait::async_trait]
impl ProgressSink for NdjsonSink {
    async fn confirm_lossy(&self, candidate: &Candidate, reason: &str) -> bool {
        let input = std::io::stdin();
        let mut output = std::io::stderr();
        if !self.interactive || !input.is_terminal() || !output.is_terminal() {
            return false;
        }
        let prompt = format!(
            "{} / {}: {reason}. Разрешить lossy для трека ({}: {})? [y/N] ",
            candidate.release.artist,
            candidate.release.title,
            candidate.source.as_str(),
            show_quality(&candidate.quality),
        );
        if output.write_all(prompt.as_bytes()).is_err() || output.flush().is_err() {
            return false;
        }
        let mut answer = String::new();
        input.read_line(&mut answer).is_ok()
            && matches!(
                answer.trim().to_lowercase().as_str(),
                "y" | "yes" | "д" | "да"
            )
    }

    fn on_progress(&self, transferred: u64, total: Option<u64>) {
        let detail = match total {
            Some(total) => format!("{transferred} из {total} байт"),
            None => format!("{transferred} байт"),
        };
        self.push("progress", detail);
    }

    fn on_finished(&self, transferred: u64) {
        self.push("finished", format!("{transferred} байт"));
    }
}

/// One command's view of its output: the pipeline, the writers and the mode.
struct Session<'a, 'w> {
    pipeline: &'a Pipeline,
    mode: OutputMode,
    sink: NdjsonSink,
    out: &'w mut dyn Write,
    /// Where NDJSON progress events go. `run` points this at stderr so that the
    /// payload on stdout stays clean (ruling 8); `run_with` passes `None`, which
    /// keeps the events in `out`.
    events: Option<&'w mut dyn Write>,
}

impl<'a, 'w> Session<'a, 'w> {
    fn new(
        pipeline: &'a Pipeline,
        mode: OutputMode,
        out: &'w mut dyn Write,
        events: Option<&'w mut dyn Write>,
    ) -> Session<'a, 'w> {
        Session {
            pipeline,
            mode,
            sink: NdjsonSink::new(mode),
            out,
            events,
        }
    }

    /// A human-readable line; suppressed when stdout carries machine data.
    fn human(&mut self, text: &str) -> Result<()> {
        if self.mode.machine() {
            return Ok(());
        }
        writeln!(self.out, "{text}")?;
        Ok(())
    }

    /// A `plan` event, or the same information as a human-readable line.
    fn plan(&mut self, detail: &str) -> Result<()> {
        if self.mode.ndjson {
            self.event("plan", detail.to_string())?;
        } else {
            self.human(&format!("план: {detail}"))?;
        }
        Ok(())
    }

    /// A diagnostic line: stderr, never the payload, and never in a machine
    /// mode. Ruling 5 lives here: a cause the user cannot see is a cause the
    /// user cannot act on.
    fn warn(&mut self, text: &str) -> Result<()> {
        if self.mode.machine() {
            return Ok(());
        }
        let mut stderr = std::io::stderr();
        writeln!(stderr, "{text}")?;
        stderr.flush()?;
        Ok(())
    }

    /// Pushes one event onto the stream and flushes the buffer.
    fn event(&mut self, kind: &str, detail: String) -> Result<()> {
        self.sink.push(kind, detail);
        self.drain()
    }

    /// Flushes the event buffer into the event writer, or into `out` when no
    /// separate event channel was given.
    fn drain(&mut self) -> Result<()> {
        match self.events.as_mut() {
            Some(events) => self.sink.drain_into(&mut **events),
            None => self.sink.drain_into(&mut *self.out),
        }
    }
}

/// Runs the CLI with the on-disk configuration of this user.
///
/// Stdout carries the command payload only; the NDJSON progress stream goes to
/// stderr so that `--ndjson-progress` composes with `--json`.
pub async fn run(cli: Cli) -> Result<()> {
    let dir = config::config_dir();
    let config = Config::load_from(&dir)?;
    let credentials = Credentials::load_from(&dir)?;
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    run_with_writers(cli, config, credentials, &mut stdout, Some(&mut stderr)).await
}

/// Runs the CLI against the given configuration, credentials and writer.
///
/// The credentials guard runs exactly once, here, so `main` and the tests share
/// one code path. With no separate event writer, NDJSON events share `out`.
pub async fn run_with(
    cli: Cli,
    config: Config,
    credentials: Credentials,
    out: &mut dyn Write,
) -> Result<()> {
    run_with_writers(cli, config, credentials, out, None).await
}

async fn run_with_writers<'w>(
    cli: Cli,
    mut config: Config,
    mut credentials: Credentials,
    out: &'w mut dyn Write,
    events: Option<&'w mut dyn Write>,
) -> Result<()> {
    // The guard speaks on stderr: `--json` and `--ndjson-progress` own stdout.
    let mut stderr = std::io::stderr();
    warn_if_credentials_too_open(&config::credentials_path(), &mut stderr)?;

    let Cli {
        library: library_override,
        source,
        dry_run,
        json,
        ndjson_progress,
        no_tui,
        command,
    } = cli;

    // In-memory overrides only: `config.toml` is never rewritten here.
    if let Some(library) = library_override {
        config.library.path = library;
    }
    if !source.is_empty() {
        let mut enabled = Vec::new();
        for name in &source {
            match SourceId::from_str(name) {
                Some(id) => enabled.push(id.as_str().to_string()),
                None => tracing::warn!(name = %name, "unknown source name in --source"),
            }
        }
        if !enabled.is_empty() {
            config.sources.enabled = enabled;
        }
    }

    if should_launch_tui(command.is_some(), no_tui) {
        // `tui::run` loads the credentials and the database itself; the
        // terminal must be the only thing this process holds.
        return crate::tui::run(config).await;
    }
    let Some(command) = command else {
        // `--no-tui` without a subcommand has nothing to do: fail before any
        // database or terminal work, with a hint the user can act on.
        anyhow::bail!("укажите подкоманду или уберите --no-tui");
    };

    // Everything below is synchronous on purpose: `Db` is not `Sync`, so these
    // calls cannot move to `spawn_blocking` without reworking the database
    // layer. A single-threaded CLI driver is acceptable here.
    let db = Db::open(&config::state_path())?;
    let pipeline = Pipeline::new(config.clone(), db, sources::registry(&config, &credentials));
    let library_root = config.library.path.clone();

    let mode = OutputMode {
        json,
        ndjson: ndjson_progress,
    };
    let mut session = Session::new(&pipeline, mode, out, events);

    match command {
        Command::Search { query } => search(&mut session, &query).await,
        Command::Fetch {
            query,
            playlist,
            spotify_track,
            spotify_playlist,
            page,
            soundcloud,
            input,
        } => {
            let request = FetchRequest {
                query,
                playlist,
                spotify_track,
                spotify_playlist,
                page,
                soundcloud,
                input,
            };
            fetch(&mut session, &library_root, request, dry_run).await
        }
        Command::Library { command } => library(&mut session, &library_root, command, dry_run),
        Command::Auth { command } => auth(command, &mut session, &mut credentials).await,
        Command::Sources { command } => {
            let SourcesCommand::Check = command;
            sources_check(&mut session)
        }
        Command::Config { command } => {
            let ConfigCommand::Set { key, value } = command;
            config_set(&mut config, &key, &value, &mut session)
        }
    }
}

/// Prints the credentials-permission warning when the guard had to tighten it.
///
/// [`config::ensure_private`] is idempotent and returns `true` only when the
/// mode was wider than `0600` and has just been narrowed, so `false` — already
/// `0600`, or no file at all — stays silent.
pub fn warn_if_credentials_too_open(credentials_path: &Path, out: &mut dyn Write) -> Result<()> {
    if config::ensure_private(credentials_path)? {
        writeln!(
            out,
            "Внимание: права файла {} были шире 0600, секреты были доступны другим пользователям — выставлены права 0600",
            credentials_path.display()
        )?;
        out.flush()?;
    }
    Ok(())
}

/// Serialises `event` as one NDJSON line.
///
/// Serialising a struct of two `String` fields cannot fail, so the impossible
/// error is a panic with a clear message instead of a `Result` threaded through
/// every [`ProgressSink`] method.
pub fn ndjson_progress_line(event: &ExportEvent) -> String {
    let mut line = serde_json::to_string(event).expect("serialising an ExportEvent cannot fail");
    line.push('\n');
    line
}

/// One row of `fetch --input` that could not be turned into a [`TrackInput`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowError {
    /// One-based position of the data row: the header is not a track, so it is
    /// not numbered.
    pub line: usize,
    /// Human-readable reason, already naming the offending field.
    pub message: String,
}

/// Reads a `fetch --input` CSV file.
///
/// A quoted field may contain commas. The first non-empty row is treated as a
/// header when it names both `artist` and `title`; otherwise the positional
/// order `artist,title,album,isrc` is assumed. A row with an empty `artist` or
/// `title` is reported in [`RowError`] and skipped; the remaining rows are
/// returned so the caller can fetch them instead of aborting the whole file.
pub fn read_input_csv(path: &Path) -> Result<(Vec<TrackInput>, Vec<RowError>)> {
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;

    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(raw.as_bytes());

    let mut rows: Vec<Vec<String>> = Vec::new();
    for record in reader.records() {
        let record = record.with_context(|| format!("parsing {}", path.display()))?;
        let fields: Vec<String> = record
            .iter()
            .map(|field| field.trim().to_string())
            .collect();
        // Blank lines are not tracks.
        if fields.iter().any(|field| !field.is_empty()) {
            rows.push(fields);
        }
    }

    let mut columns = Columns::positional();
    if let Some(first) = rows.first()
        && columns_is_header(first)
    {
        columns = Columns::from_header(first);
        rows.remove(0);
    }

    let mut inputs = Vec::with_capacity(rows.len());
    let mut errors = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let line = index + 1;
        let artist = columns.value(row, Some(columns.artist)).unwrap_or_default();
        if artist.is_empty() {
            errors.push(RowError {
                line,
                message: format!("{}: строка {line}: пустое поле artist", path.display()),
            });
            continue;
        }
        let title = columns.value(row, Some(columns.title)).unwrap_or_default();
        if title.is_empty() {
            errors.push(RowError {
                line,
                message: format!("{}: строка {line}: пустое поле title", path.display()),
            });
            continue;
        }
        inputs.push(TrackInput {
            artist: artist.to_string(),
            title: title.to_string(),
            album: columns.value(row, columns.album).map(str::to_string),
            isrc: columns.value(row, columns.isrc).map(str::to_string),
        });
    }
    Ok((inputs, errors))
}

/// True when `row` looks like a header naming both `artist` and `title`.
fn columns_is_header(row: &[String]) -> bool {
    let names = |name: &str| row.iter().any(|field| field.eq_ignore_ascii_case(name));
    names("artist") && names("title")
}

/// Column positions of a CSV file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Columns {
    artist: usize,
    title: usize,
    album: Option<usize>,
    isrc: Option<usize>,
}

impl Columns {
    fn positional() -> Columns {
        Columns {
            artist: 0,
            title: 1,
            album: Some(2),
            isrc: Some(3),
        }
    }

    fn from_header(row: &[String]) -> Columns {
        let find = |name: &str| {
            row.iter()
                .position(|field| field.eq_ignore_ascii_case(name))
        };
        Columns {
            artist: find("artist").unwrap_or(0),
            title: find("title").unwrap_or(1),
            album: find("album"),
            isrc: find("isrc"),
        }
    }

    /// The trimmed field at `index`, or `None` when absent or empty.
    fn value<'a>(&self, row: &'a [String], index: Option<usize>) -> Option<&'a str> {
        let field = row.get(index?)?.as_str();
        if field.is_empty() { None } else { Some(field) }
    }
}

/// One source that failed during a search, as the CLI reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedSource {
    /// Which source failed.
    pub source: SourceId,
    /// Human-readable reason reported by the source.
    pub error: String,
}

impl FailedSource {
    fn line(&self) -> String {
        format!(
            "источник {}: ошибка поиска: {}",
            self.source.as_str(),
            self.error
        )
    }
}

/// Collector observer for `maxfetch search`: it keeps source failures so the
/// command can report them once, after the results.
///
/// Partial snapshots are deliberately dropped: the terminal prints the final
/// list only, and `--json` stays one payload.
#[derive(Debug, Default)]
pub struct SourceFailures {
    failed: Mutex<Vec<FailedSource>>,
    progress: Mutex<Vec<SearchProgress>>,
}

impl SourceFailures {
    /// The failures collected so far, in arrival order.
    pub fn failed(&self) -> Vec<FailedSource> {
        match self.failed.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

impl SearchObserver for SourceFailures {
    fn on_progress(&self, sources: &[SearchProgress]) {
        *self.progress.lock().unwrap() = sources.to_vec();
    }

    fn on_source_error(&self, source: SourceId, error: &str) {
        let mut failed = match self.failed.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        failed.push(FailedSource {
            source,
            error: error.to_string(),
        });
    }
}

/// The `--json` payload of `maxfetch search`.
///
/// Without source failures the payload is the plain array of results, the shape
/// callers already parse. A search that lost a source switches to an object
/// that carries the failures next to the results, so nothing is silently
/// dropped. `results` keeps the order the pipeline produced.
pub fn search_json_payload(groups: &[ReleaseGroup], failed: &[FailedSource]) -> serde_json::Value {
    search_payload(groups, failed, &[])
}

fn search_payload(
    groups: &[ReleaseGroup],
    failed: &[FailedSource],
    progress: &[SearchProgress],
) -> serde_json::Value {
    let rows: Vec<serde_json::Value> = groups
        .iter()
        .map(|group| {
            serde_json::json!({
                "title": group.primary.title,
                "artist": group.primary.artist,
                "album": group.primary.album,
                "sources": group.sources.iter().map(|id| id.as_str()).collect::<Vec<_>>(),
            })
        })
        .collect();
    if failed.is_empty() {
        return serde_json::Value::Array(rows);
    }
    let failed: Vec<serde_json::Value> = failed
        .iter()
        .map(|failure| {
            let issue = progress
                .iter()
                .find(|p| p.source == failure.source)
                .and_then(|p| p.state.issue())
                .unwrap_or_else(|| SourceIssue::from_message(&failure.error));
            serde_json::json!({
                "source": failure.source.as_str(),
                "kind": issue.code(),
                "error": failure.error,
            })
        })
        .collect();
    serde_json::json!({ "results": rows, "failed": failed })
}

struct SearchReport {
    groups: Vec<ReleaseGroup>,
    failed: Vec<FailedSource>,
    progress: Vec<SearchProgress>,
}

impl SearchReport {
    fn answered(&self) -> bool {
        self.progress
            .iter()
            .any(|p| matches!(p.state, SearchState::Done(_)))
    }
}

async fn collect_search(pipeline: &Pipeline, query: &Query) -> Result<SearchReport> {
    let observer = SourceFailures::default();
    let groups = pipeline.search_observed(query, &observer).await?;
    Ok(SearchReport {
        groups,
        failed: observer.failed.into_inner().unwrap(),
        progress: observer.progress.into_inner().unwrap(),
    })
}

async fn search(session: &mut Session<'_, '_>, text: &str) -> Result<()> {
    let query = Query::from_input(text);
    let report = collect_search(session.pipeline, &query).await?;

    if session.mode.json {
        // Without failures the payload stays the same array as before; only a
        // search with errors switches to an object that carries them.
        let payload = search_payload(&report.groups, &report.failed, &report.progress);
        writeln!(session.out, "{}", serde_json::to_string(&payload)?)?;
        return Ok(());
    }

    // A failed source never hides the answers of the others, so its warning is
    // printed next to the results, not instead of them.
    for failure in &report.failed {
        session.human(&failure.line())?;
    }

    if report.groups.is_empty() {
        if !report.answered() {
            session.human("Нет доступных источников. Проверьте настройки.")?;
        } else if report.failed.is_empty() {
            session.human(&format!("ничего не найдено: {text}"))?;
        } else {
            session.human("Часть источников недоступна, у остальных совпадений нет.")?;
        }
        return Ok(());
    }
    for group in &report.groups {
        session.human(&format!(
            "{} — {}{}",
            group.primary.artist,
            group.primary.title,
            album_suffix(group.primary.album.as_deref())
        ))?;
    }
    Ok(())
}

#[derive(Default)]
struct FetchStats {
    acquired: Vec<serde_json::Value>,
    existing: Vec<serde_json::Value>,
    failed: usize,
}

async fn fetch(
    session: &mut Session<'_, '_>,
    library_root: &Path,
    request: FetchRequest,
    dry_run: bool,
) -> Result<()> {
    let request = if let Some(input) = request.input.as_deref() {
        // `--input` wins over the URL flags and the positional query.
        let (rows, errors) = read_input_csv(Path::new(input))?;
        Request::Rows(rows, errors)
    } else {
        Request::Query(query_from_request(&request)?)
    };

    let mut planned = 0usize;
    let mut stats = FetchStats::default();

    match request {
        Request::Rows(rows, errors) => {
            // A row that could not be parsed is a failed row, not a reason to
            // throw away the rest of the file.
            stats.failed += errors.len();
            let total = rows.len();
            for (index, row) in rows.iter().enumerate() {
                let step = format!("[{}/{}]", index + 1, total);
                let label = format!(
                    "{step} {} — {}{}",
                    row.artist,
                    row.title,
                    album_suffix(row.album.as_deref())
                );
                // The counter is part of every row's line, so a long file
                // cannot look stuck on one track.
                planned += 1;
                if dry_run {
                    // The plan never depends on search results: every row is
                    // planned even when the registry is empty and nothing can
                    // be found.
                    session.plan(&label)?;
                    continue;
                }
                if session.mode.ndjson {
                    session.event("progress", label.clone())?;
                } else {
                    session.human(&label)?;
                }
                let query = row_query(row);
                download_groups(session, &query, Some(row), &mut stats).await?;
            }
            for error in &errors {
                if session.mode.ndjson {
                    session.event("row_error", error.message.clone())?;
                } else {
                    session.human(&format!("ошибка: {}", error.message))?;
                }
            }
            write_fetch_summary(session, planned, &stats, dry_run)?;

            if rows.is_empty() {
                if errors.is_empty() {
                    anyhow::bail!("CSV: нет строк с треками");
                }
                anyhow::bail!("CSV: нет корректных строк, ошибок ввода: {}", errors.len());
            }
            if !dry_run && stats.acquired.is_empty() && stats.existing.is_empty() {
                anyhow::bail!("обработано строк: {planned}, не загружено ни одного трека");
            }
            return Ok(());
        }
        Request::Query(query) => {
            let label = query
                .text
                .clone()
                .or_else(|| query.url.clone())
                .unwrap_or_default();
            if dry_run {
                // Stated before any search: a dry run reports what it was asked
                // for even when no source can answer.
                planned += 1;
                session.plan(&label)?;
                let report = search_for_fetch(session, &query).await?;
                for target in fetch_targets(&query, None, report.groups) {
                    let candidates = target_candidates(session.pipeline, &target).await;
                    // Ruling 5: a dry run that silently drops a broken source
                    // looks like a source with nothing to offer.
                    for (id, error) in &candidates.errors {
                        session.warn(&candidate_error_line(*id, error))?;
                    }
                    if candidates.candidates.is_empty() && !candidates.rejected.is_empty() {
                        session.plan(&candidates.absence_reason())?;
                    }
                    for candidate in &candidates.candidates {
                        let path = absolute_path(
                            library_root,
                            &candidate.release,
                            candidate.quality.container.as_str(),
                        );
                        let detail = format!(
                            "{} — {} [{}] → {}",
                            candidate.release.artist,
                            candidate.release.title,
                            show_quality(&candidate.quality),
                            path.display()
                        );
                        session.plan(&detail)?;
                    }
                }
            } else {
                planned += 1;
                download_groups(session, &query, None, &mut stats).await?;
            }
        }
    }

    write_fetch_summary(session, planned, &stats, dry_run)
}

/// The query of one `--input` row.
///
/// The text keeps the behaviour of a free-text search, so a source that cannot
/// answer an ISRC still finds the track by name. The ISRC travels alongside as
/// a refinement: a hit carrying exactly this ISRC is the requested recording,
/// not a same-name cover.
pub fn row_query(row: &TrackInput) -> Query {
    Query {
        text: Some(format!("{} {}", row.artist, row.title)),
        isrc: row.isrc.clone(),
        ..Query::default()
    }
}

fn group_isrc(group: &ReleaseGroup) -> Option<&str> {
    std::iter::once(&group.primary)
        .chain(&group.members)
        .filter_map(|release| release.isrc.as_deref())
        .find(|code| isrc_chars(code).next().is_some())
}

/// Prefer a confirmed recording over a fuzzy hit, regardless of audio quality.
/// A missing ISRC permits a name match; a conflicting ISRC does not.
pub fn select_for_row(row: &TrackInput, mut groups: Vec<ReleaseGroup>) -> Vec<ReleaseGroup> {
    if let Some(wanted) = row.isrc.as_deref()
        && isrc_chars(wanted).next().is_some()
    {
        let exact = |group: &ReleaseGroup| {
            group_isrc(group).is_some_and(|code| isrc_chars(code).eq(isrc_chars(wanted)))
        };
        if groups.iter().any(exact) {
            groups.retain(exact);
            return groups;
        }
        groups.retain(|group| group_isrc(group).is_none());
    }
    groups.retain(|group| is_relevant_to(&row.artist, &row.title, &group.primary));
    let artist = norm(&row.artist);
    let title = recording_title(&row.title);
    let exact = |group: &ReleaseGroup| {
        norm(&group.primary.artist) == artist && recording_title(&group.primary.title) == title
    };
    if groups.iter().any(exact) {
        groups.retain(exact);
    }
    if let Some(album) = row.album.as_deref() {
        let requested = norm(album);
        let on_album = |group: &ReleaseGroup| {
            group
                .primary
                .album
                .as_deref()
                .is_some_and(|name| norm(name) == requested)
        };
        if groups.iter().any(on_album) {
            groups.retain(on_album);
        }
    }
    groups
}

async fn search_for_fetch(session: &mut Session<'_, '_>, query: &Query) -> Result<SearchReport> {
    let report = collect_search(session.pipeline, query).await?;
    for failure in &report.failed {
        if session.mode.ndjson {
            session.event("source_error", failure.line())?;
        } else {
            session.warn(&format!("предупреждение: {}", failure.line()))?;
        }
    }
    Ok(report)
}

/// A CSV row requests one track even when the search split it by duration.
/// Text search may name several songs. Explicit lists keep their own entries.
fn fetch_targets(
    query: &Query,
    row: Option<&TrackInput>,
    groups: Vec<ReleaseGroup>,
) -> Vec<Vec<ReleaseGroup>> {
    if let Some(row) = row {
        let matches = select_for_row(row, groups);
        return if matches.is_empty() {
            Vec::new()
        } else {
            vec![matches]
        };
    }
    let mut targets: Vec<Vec<ReleaseGroup>> = Vec::new();
    let mut positions = HashMap::new();
    for group in groups {
        if query.text.is_some() && group.kind == GroupKind::Release {
            let artist = norm(&group.primary.artist);
            let title = recording_title(&group.primary.title);
            if !artist.is_empty() && !title.is_empty() {
                let index = *positions.entry((artist, title)).or_insert(targets.len());
                if index < targets.len() {
                    targets[index].push(group);
                    continue;
                }
            }
        }
        targets.push(vec![group]);
    }
    targets
}

async fn target_candidates(pipeline: &Pipeline, target: &[ReleaseGroup]) -> CandidateReport {
    if let [single] = target {
        return pipeline.candidates_reporting(single).await;
    }
    let mut report = CandidateReport::default();
    for group in target {
        let part = pipeline.candidates_reporting(group).await;
        report.candidates.extend(part.candidates);
        report.errors.extend(part.errors);
        report.rejected.extend(part.rejected);
        report.transient_error |= part.transient_error;
    }
    report
        .candidates
        .sort_by(|a, b| crate::quality::compare_quality(b, a));
    report
}

async fn download_groups(
    session: &mut Session<'_, '_>,
    query: &Query,
    request: Option<&TrackInput>,
    stats: &mut FetchStats,
) -> Result<()> {
    let report = search_for_fetch(session, query).await?;
    let answered = report.answered();
    let no_hits = report.groups.is_empty();
    let targets = fetch_targets(query, request, report.groups);

    if let Some(row) = request
        && targets.is_empty()
    {
        stats.failed += 1;
        let reason = if report.progress.is_empty() {
            "нет доступных источников для поиска"
        } else if !answered {
            "поиск завершился ошибкой во всех источниках"
        } else if no_hits {
            "ничего не найдено"
        } else {
            "ни один результат поиска не совпал с запрошенным артистом и треком"
        };
        if session.mode.ndjson {
            session.event(
                "failed",
                format!("{} — {}: {reason}", row.artist, row.title),
            )?;
        } else {
            session.human(&format!(
                "пропущено: {} — {} ({reason})",
                row.artist, row.title
            ))?;
        }
        return Ok(());
    }

    for target in targets {
        let report = target_candidates(session.pipeline, &target).await;
        let result = session
            .pipeline
            .download(&report.candidates, &session.sink)
            .await?;
        session.drain()?;

        if result.path.as_os_str().is_empty() {
            let primary = &target[0].primary;
            let reason = download_failure_reason(result.reason.as_deref(), &report);
            stats.failed += 1;
            if session.mode.ndjson {
                session.event(
                    "failed",
                    format!("{} — {}: {reason}", primary.artist, primary.title),
                )?;
            } else {
                session.human(&format!(
                    "пропущено: {} — {} ({reason})",
                    primary.artist, primary.title
                ))?;
            }
            continue;
        }

        let saved = session
            .pipeline
            .db()
            .track_by_path(&result.path)?
            .context("сохранённый трек отсутствует в библиотеке")?;
        let mut track = serde_json::json!({
            "artist": saved.artist,
            "title": saved.title,
            "path": result.path,
        });
        if result.existing {
            let detail = format!("уже в библиотеке: {}", result.path.display());
            session.human(&detail)?;
            session.event("existing", detail)?;
            stats.existing.push(track);
            continue;
        }
        if let Some(why) = result.lossy_reason {
            let detail = format!("{}: {why}, сохранён lossy", saved.title);
            session.human(&detail)?;
            session.event("lossy", detail)?;
            track["lossy_reason"] = why.into();
        }
        session.human(&format!("добыто: {}", result.path.display()))?;
        stats.acquired.push(track);
    }
    Ok(())
}

/// The reason shown for a track that produced no file.
///
/// The pipeline's own reason wins when it has one. Without one, the sources
/// that failed to offer a candidate are named with their whole cause chain
/// (flattened with `{:#}`), so the user sees "у трека … нет доступных
/// потоков" instead of a generic line.
pub fn download_failure_reason(reason: Option<&str>, report: &CandidateReport) -> String {
    match reason {
        Some(reason) => reason.to_string(),
        None => report.absence_reason(),
    }
}

fn write_fetch_summary(
    session: &mut Session<'_, '_>,
    planned: usize,
    stats: &FetchStats,
    dry_run: bool,
) -> Result<()> {
    let acquired = stats.acquired.len();
    let existing = stats.existing.len();
    let failed = stats.failed;
    let mut totals = format!("добыто: {acquired}, пропущено: {failed}");
    if existing > 0 {
        totals.push_str(&format!(", уже в библиотеке: {existing}"));
    }
    // The event stream and the JSON payload own different channels (`run` points
    // the events at stderr), so `--json --ndjson-progress` yields both.
    if session.mode.ndjson {
        session.event("summary", format!("запланировано: {planned}, {totals}"))?;
    }
    if session.mode.json {
        let mut summary = serde_json::json!({
            "planned": planned,
            "acquired": acquired,
            "failed": failed,
            "tracks": stats.acquired,
        });
        if existing > 0 {
            summary["existing"] = existing.into();
            summary["existing_tracks"] = serde_json::to_value(&stats.existing)?;
        }
        writeln!(session.out, "{}", serde_json::to_string(&summary)?)?;
        return Ok(());
    }
    // `human` is a no-op whenever stdout carries machine data, so the NDJSON-only
    // case stops here.
    if dry_run {
        session.human(&format!("запланировано: {planned}"))
    } else {
        session.human(&totals)
    }
}

/// The query of a `fetch --playlist <url>` run.
pub fn playlist_query(url: &str) -> Query {
    Query {
        url: Some(url.to_string()),
        ..Query::default()
    }
}

/// Builds the single text/URL query of a `fetch` run.
fn query_from_request(request: &FetchRequest) -> Result<Query> {
    if let Some(url) = request.playlist.as_deref() {
        return Ok(playlist_query(url));
    }
    let spotify = request
        .spotify_track
        .as_ref()
        .or(request.spotify_playlist.as_ref());
    if let Some(url) = spotify {
        let link = Link::parse(url)?;
        let track = request.spotify_track.is_some();
        let matches_flag = matches!(
            (track, link.query.items.as_slice()),
            (true, [QueryItem::Track { .. }]) | (false, [QueryItem::Playlist { .. }])
        );
        if link.source != SourceId::Spotify || !matches_flag {
            anyhow::bail!("Тип ссылки Spotify не соответствует флагу");
        }
        return Ok(playlist_query(url));
    }
    if let Some(url) = &request.page {
        return Ok(playlist_query(url));
    }
    if let Some(url) = &request.soundcloud {
        if Link::parse(url)?.source != SourceId::SoundCloud {
            anyhow::bail!("Нужна ссылка SoundCloud");
        }
        return Ok(playlist_query(url));
    }
    match request.query.as_deref() {
        Some(text) => Ok(Query::from_input(text)),
        None => Err(anyhow::anyhow!(
            "no query given: pass a text query, a URL flag or --input <csv>"
        )),
    }
}

fn library(
    session: &mut Session<'_, '_>,
    library_root: &Path,
    command: LibraryCommand,
    dry_run: bool,
) -> Result<()> {
    match command {
        LibraryCommand::Upgrade(mut options) => {
            options.apply &= !dry_run;
            let report = crate::upgrade::run(session.pipeline, &options)?;
            if session.mode.json {
                writeln!(session.out, "{}", serde_json::to_string(&report)?)?;
            } else {
                for item in &report.items {
                    let result = match (&item.offer, &item.error) {
                        (_, Some(err)) => format!("ошибка: {err}"),
                        (Some(offer), _) => format!(
                            "{} {} ({})",
                            if item.applied {
                                "обновлён:"
                            } else {
                                "доступно:"
                            },
                            show_quality(&offer.quality),
                            offer.path.display()
                        ),
                        _ => "улучшений нет".to_string(),
                    };
                    session.human(&format!(
                        "{} [{}] → {result}",
                        item.path,
                        show_quality(&item.current)
                    ))?;
                }
                session.human(&format!(
                    "{}Проверено: {} · улучшений: {} · применено: {} · пропущено: {} · ошибок: {}",
                    if options.apply { "" } else { "План. " },
                    report.checked,
                    report.available,
                    report.applied,
                    report.skipped,
                    report.failed
                ))?;
            }
            anyhow::ensure!(report.failed == 0, "ошибок обновления: {}", report.failed);
            Ok(())
        }
        LibraryCommand::Scan => {
            let inserted = dedup::scan_library(session.pipeline.db(), library_root)?;
            if session.mode.json {
                let value = serde_json::json!({ "indexed": inserted });
                writeln!(session.out, "{}", serde_json::to_string(&value)?)?;
            } else if inserted == 0 {
                session.human("новых файлов не найдено")?;
            } else {
                session.human(&format!("проиндексировано файлов: {inserted}"))?;
            }
            Ok(())
        }
        LibraryCommand::Dedupe { apply, delete, yes } => {
            let plans = dedup::plan_deletion(session.pipeline.db())?;

            if session.mode.json {
                let rows: Vec<serde_json::Value> = plans.iter().map(plan_value).collect();
                writeln!(session.out, "{}", serde_json::to_string(&rows)?)?;
            } else if plans.is_empty() {
                session.human("нечего удалять")?;
            } else {
                for plan in &plans {
                    session.human(&format!(
                        "{} ← оставлен {} ({})",
                        plan.path, plan.winner_path, plan.reason
                    ))?;
                }
            }

            // Deletion needs both flags, a real run, and either `--yes` or an
            // interactive confirmation. Every other combination stays a plan.
            if dry_run || !apply || !delete || plans.is_empty() {
                return Ok(());
            }
            if !yes && !confirm_deletion(session.out)? {
                session.human("удаление отменено")?;
                return Ok(());
            }

            let removed = dedup::apply_deletion(session.pipeline.db(), &plans)?;
            if session.mode.machine() {
                // stdout stays data; the count goes to stderr.
                eprintln!("удалено файлов: {removed}");
            } else {
                session.human(&format!("удалено файлов: {removed}"))?;
            }
            Ok(())
        }
        LibraryCommand::List => {
            let tracks = session.pipeline.db().all_tracks()?;
            if session.mode.json {
                let rows: Vec<serde_json::Value> = tracks.iter().map(track_value).collect();
                writeln!(session.out, "{}", serde_json::to_string(&rows)?)?;
                return Ok(());
            }
            if tracks.is_empty() {
                session.human("библиотека пуста")?;
                return Ok(());
            }
            for track in &tracks {
                let quality = track.quality();
                let duplicate = match track.duplicate_of {
                    Some(winner) => format!(" (проигравший, дубликат #{winner})"),
                    None => String::new(),
                };
                session.human(&format!(
                    "{} — {} [{}] → {}{}",
                    track.artist,
                    track.title,
                    show_quality(&quality),
                    track.path,
                    duplicate
                ))?;
            }
            Ok(())
        }
    }
}

/// Asks the user before deleting anything; reached only in the deletion branch.
fn confirm_deletion(out: &mut dyn Write) -> Result<bool> {
    write!(out, "Удалить перечисленные файлы? [y/N]: ")?;
    out.flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    let answer = answer.trim().to_lowercase();
    Ok(matches!(answer.as_str(), "y" | "yes" | "д" | "да"))
}

async fn auth(
    command: AuthCommand,
    session: &mut Session<'_, '_>,
    credentials: &mut Credentials,
) -> Result<()> {
    match command {
        AuthCommand::Login { source } => {
            match crate::auth::login(&source, credentials).await {
                Ok(()) => {
                    crate::auth::save_credentials(credentials)?;
                    session.human("вход настроен: учётные данные сохранены")?;
                }
                Err(err) => session.human(&format!("{err}"))?,
            }
            Ok(())
        }
        AuthCommand::Status => {
            let statuses = session.pipeline.source_statuses();
            for status in &statuses {
                session.human(&describe_status(status))?;
            }
            // The torrent source has a network check worth doing: a stored URL
            // and key only prove the section parses, not that Prowlarr answers.
            if let Some(line) = crate::auth::prowlarr_status_line(credentials).await {
                session.human(&line)?;
            }
            session.human("для youtube вход не требуется")?;
            Ok(())
        }
    }
}

fn sources_check(session: &mut Session<'_, '_>) -> Result<()> {
    let statuses = session.pipeline.source_statuses();
    if statuses.is_empty() {
        session.human("источников нет")?;
        return Ok(());
    }
    for status in &statuses {
        session.human(&format!(
            "{} · возможности: {}",
            describe_status(status),
            describe_capabilities(&status.capabilities)
        ))?;
    }
    Ok(())
}

fn config_set(
    config: &mut Config,
    key: &str,
    value: &str,
    session: &mut Session<'_, '_>,
) -> Result<()> {
    match key {
        "library" => {
            config.library.path = PathBuf::from(value);
            config.save_to(&config::config_dir())?;
            session.human(&format!("библиотека: {}", config.library.path.display()))?;
            Ok(())
        }
        other => Err(anyhow::anyhow!(
            "unsupported config key '{other}'; supported keys: library"
        )),
    }
}

/// Builds the JSON form of one library row by hand: `TrackRecord` is not
/// `Serialize`, and the database layer is not this task's to change.
fn track_value(track: &TrackRecord) -> serde_json::Value {
    serde_json::json!({
        "id": track.id,
        "artist": track.artist,
        "title": track.title,
        "album": track.album,
        "path": track.path,
        "quality": {
            "lossless": track.lossless,
            "container": track.container.as_str(),
            "bit_depth": track.bit_depth,
            "sample_rate": track.sample_rate,
            "bitrate_kbps": track.bitrate_kbps,
        },
        "duplicate_of": track.duplicate_of,
    })
}

fn plan_value(plan: &DeletionPlan) -> serde_json::Value {
    serde_json::json!({
        "id": plan.id,
        "path": plan.path,
        "winner_path": plan.winner_path,
        "reason": plan.reason,
    })
}

/// Human-readable quality, e.g. `flac 24 bit/96000 Hz`.
fn show_quality(quality: &Quality) -> String {
    let bit_depth = match quality.bit_depth {
        Some(depth) => format!("{depth} bit"),
        None => "-".to_string(),
    };
    let sample_rate = match quality.sample_rate {
        Some(rate) => format!("{rate} Hz"),
        None => "-".to_string(),
    };
    let bitrate = match quality.bitrate_kbps {
        Some(kbps) => format!(" {kbps} kbps"),
        None => String::new(),
    };
    format!(
        "{} {bit_depth}/{sample_rate}{bitrate}",
        quality.container.as_str()
    )
}

fn describe_capabilities(capabilities: &Capabilities) -> String {
    let mut parts = Vec::new();
    if capabilities.audio {
        parts.push("аудио");
    }
    if capabilities.metadata_only {
        parts.push("только метаданные");
    }
    if capabilities.lossless {
        parts.push("lossless");
    }
    if capabilities.needs_auth {
        parts.push("нужна авторизация");
    }
    if parts.is_empty() {
        return "нет".to_string();
    }
    parts.join(", ")
}

fn album_suffix(album: Option<&str>) -> String {
    match album {
        Some(album) => format!(" [{album}]"),
        None => String::new(),
    }
}
