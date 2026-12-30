//! Isolated pipeline owner. Dropping the handle signals shutdown, never joins.
mod manager;

pub(super) use manager::{Operation, Stage, now_ms};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Result, anyhow};
use tokio::sync::{Notify, mpsc, watch};

use crate::config::{self, Config, Credentials, QualityPolicy, SourcesConfig};
use crate::db::Db;
use crate::fetch::ProgressSink;
use crate::matching::ReleaseGroup;
use crate::model::{Candidate, SourceId};
use crate::pipeline::{CandidateReport, DownloadResult, Pipeline};
use crate::queue::{self, Store};
use crate::sources::{
    self, CandidateObserver, Query, SearchObserver, SearchProgress, SourceStatus,
};

pub(super) type JobId = u64;

#[derive(Clone, Debug)]
pub(super) struct DownloadRequest {
    pub schedule: queue::Schedule,
    pub stage: Stage,
    pub queue_id: Option<i64>,
    pub restored: bool,
    pub policy: QualityPolicy,
    pub sources: SourcesConfig,
    pub row: u64,
    pub title: String,
    pub source: SourceId,
    pub group: ReleaseGroup,
    pub candidates: Option<Vec<Candidate>>,
}

#[derive(Clone, Debug)]
pub(super) struct LossyPrompt {
    pub track: String,
    pub reason: String,
    pub offer: String,
    pub row: u64,
    pub generation: u64,
}

#[derive(Debug)]
pub(super) enum Work {
    Search(Query, SourcesConfig),
    Expand(ReleaseGroup, QualityPolicy, SourcesConfig),
    /// Resolves the track list of an album or playlist container.
    ExpandContainer(ReleaseGroup, SourcesConfig),
    Downloads(Vec<DownloadRequest>, PathBuf),
    Library(Box<Config>, super::library::Task),
    CheckSources,
}

/// Phase of the transfer that owns a [`DownloadLive`] snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    /// Bytes are still arriving.
    Transferring,
    Resuming(u64),
    Restarted(&'static str),
    /// The transfer ended; the pipeline still has to verify the file.
    Finished,
}

pub(super) type Snapshots = BTreeMap<u64, DownloadLive>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DownloadLive {
    pub job: JobId,
    pub row: u64,
    /// Attempt number within this row, starting at 1 for the first candidate.
    pub attempt: u64,
    pub source: SourceId,
    pub phase: Phase,
    pub transferred: u64,
    pub total: Option<u64>,
    /// Bytes per second, only from measured deltas of this attempt.
    pub speed: Option<u64>,
    pub measured_at: Instant,
}

#[derive(Debug)]
pub(super) enum WorkerEvent {
    Ready(Vec<SourceStatus>),
    Failed(String),
    Search(
        JobId,
        Result<Vec<ReleaseGroup>, String>,
        Vec<SearchProgress>,
    ),
    SearchProgress(JobId, Vec<SearchProgress>),
    /// A full snapshot of the groups found so far, while the job still runs.
    ///
    /// Always a snapshot, never a delta: the newest one replaces the list.
    SearchPartial(JobId, Vec<ReleaseGroup>),
    /// A non-fatal message from inside a running job, for the journal.
    Log(String),
    /// The full candidate report for the expanded group: the ranked survivors
    /// plus the candidates ranking rejected, each with its reason.
    Expand(JobId, Result<CandidateReport, String>),
    /// The track list of an album or playlist container, as plain release
    /// groups the Results screen can show under the container.
    Container(JobId, Result<Vec<ReleaseGroup>, String>),
    /// One more source answered a running Expand, before the terminal event.
    ///
    /// Like [`WorkerEvent::SearchPartial`], always a whole snapshot of the
    /// candidates accumulated so far, never a delta: the newest one replaces
    /// the list the UI shows.
    ExpandPartial {
        job: JobId,
        /// The source whose answer grew the snapshot.
        source: SourceId,
        /// The candidates accumulated so far, across the sources that answered.
        found: Vec<Candidate>,
        /// How many sources were asked in all.
        total: usize,
    },
    Queue(JobId, u64, Stage, queue::Schedule),
    Last(DownloadLive),
    Paused(bool),
    #[cfg(target_os = "linux")]
    Background(Instant, bool),
    #[cfg(target_os = "linux")]
    Idle,
    Notice(String),
    ConfirmLossy(JobId, LossyPrompt),
    Download {
        job: JobId,
        row: u64,
        attempt: u64,
        source: SourceId,
        result: Result<DownloadResult, String>,
    },
    Library(JobId, Result<super::library::Snapshot, String>),
    Statuses(JobId, Vec<SourceStatus>),
    Finished(JobId),
    Cancelled(JobId),
}

#[derive(Default)]
struct Control {
    live: BTreeSet<JobId>,
    cancelled: BTreeSet<JobId>,
    shutdown: bool,
}

pub(super) struct WorkerHandle {
    pub queue: Option<Store>,
    session: queue::Session,
    commands: mpsc::Sender<(JobId, Work)>,
    scheduler: mpsc::Sender<manager::Command>,
    pub events: mpsc::Receiver<WorkerEvent>,
    pub live: watch::Receiver<Snapshots>,
    control: Arc<Mutex<Control>>,
    wake: Arc<Notify>,
}

impl WorkerHandle {
    pub fn submit(&self, id: JobId, work: Work) -> Result<()> {
        if let Work::Downloads(mut requests, mut library) = work {
            let permit = self
                .scheduler
                .try_reserve()
                .map_err(|err| anyhow!("очередь: {err}"))?;
            if let Some(store) = &self.queue {
                if requests.iter().all(|r| !r.restored) {
                    std::fs::create_dir_all(&library)?;
                    library = std::fs::canonicalize(&library)?;
                    let batch = requests.iter().map(|r| (&r.group.primary, r.policy));
                    let ids = queue::enqueue(&store.db, &library, batch)?;
                    for (request, key) in requests.iter_mut().zip(ids) {
                        request.queue_id = Some(key);
                    }
                } else {
                    library = std::fs::canonicalize(&library)?;
                }
            }
            permit.send(manager::Command::Add(id, requests, library));
            return Ok(());
        }
        let mut control = self.control.lock().unwrap();
        if control.shutdown {
            return Err(anyhow!("исполнитель остановлен"));
        }
        let permit = self
            .commands
            .try_reserve()
            .map_err(|err| anyhow!("очередь исполнителя: {err}"))?;
        control.live.insert(id);
        permit.send((id, work));
        Ok(())
    }

    pub fn manage(&self, operation: Operation) -> Result<()> {
        self.scheduler
            .try_send(manager::Command::Control(operation))
            .map_err(|error| anyhow!("очередь: {error}"))
    }

    pub fn cancel(&self, id: JobId) {
        let mut control = self.control.lock().unwrap();
        if control.live.contains(&id) {
            control.cancelled.insert(id);
            self.wake.notify_one();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.session.close();
        self.control.lock().unwrap().shutdown = true;
        self.wake.notify_one();
    }
}

pub(super) fn start(config: Config, credentials: Credentials) -> Result<WorkerHandle> {
    start_with(move || {
        let db = Db::open(&config::state_path())?;
        let sources = sources::registry(&config, &credentials);
        Ok(Pipeline::new(config, db, sources))
    })
}

// The factory runs on the worker thread, including database/source construction.
pub(super) fn start_with(
    factory: impl FnOnce() -> Result<Pipeline> + Send + 'static,
) -> Result<WorkerHandle> {
    let (commands, mut rx) = mpsc::channel(16);
    let (tx, events) = mpsc::channel(64);
    let (live_tx, live_rx) = watch::channel(Snapshots::new());
    let (scheduler, commands_rx) = mpsc::channel(64);
    let control = Arc::new(Mutex::new(Control::default()));
    let wake = Arc::new(Notify::new());
    let state = Arc::clone(&control);
    let signal = Arc::clone(&wake);
    let session = queue::Session::default();
    let worker_session = session.clone();
    std::thread::Builder::new()
        .name("maxfetch-worker".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    let _ = tx.blocking_send(WorkerEvent::Failed(err.to_string()));
                    return;
                }
            };
            runtime.block_on(async move {
                let mut pipeline = match factory() {
                    Ok(pipeline) => pipeline,
                    Err(err) => {
                        let _ = tx.send(WorkerEvent::Failed(err.to_string())).await;
                        return;
                    }
                };
                pipeline.session = worker_session;
                let downloads = match pipeline.fork() {
                    Ok(downloads) => downloads,
                    Err(error) => {
                        let _ = tx.send(WorkerEvent::Failed(error.to_string())).await;
                        return;
                    }
                };
                let events = tx.clone();
                tokio::spawn(async move {
                    let result =
                        manager::run(downloads, commands_rx, live_tx, events.clone()).await;
                    if let Err(error) = result {
                        let _ = events.send(WorkerEvent::Failed(error.to_string())).await;
                    }
                });
                let _ = tx
                    .send(WorkerEvent::Ready(pipeline.source_statuses()))
                    .await;
                loop {
                    let command = tokio::select! {
                        biased;
                        _ = shutdown(&state, &signal) => break,
                        command = rx.recv() => command,
                    };
                    let Some((id, work)) = command else { break };
                    if state.lock().unwrap().cancelled.contains(&id) {
                        // Cancelled while still queued: never start it, but
                        // still deliver exactly one terminal outcome.
                        if !send_terminal(WorkerEvent::Cancelled(id), &tx, &state, &signal).await {
                            break;
                        }
                        release(&state, id);
                        continue;
                    }
                    let cancelled = tokio::select! {
                        biased;
                        _ = interrupted(id, &state, &signal) => true,
                        _ = perform(&mut pipeline, id, work, &tx) => false,
                    };
                    if state.lock().unwrap().shutdown {
                        break;
                    }
                    let terminal = if cancelled {
                        WorkerEvent::Cancelled(id)
                    } else {
                        WorkerEvent::Finished(id)
                    };
                    if !send_terminal(terminal, &tx, &state, &signal).await {
                        break;
                    }
                    release(&state, id);
                }
            });
            // A blocking source may outlive its dropped future. Never wait for it.
            runtime.shutdown_background();
        })?;
    Ok(WorkerHandle {
        queue: None,
        session,
        commands,
        scheduler,
        events,
        live: live_rx,
        control,
        wake,
    })
}

async fn send_terminal(
    terminal: WorkerEvent,
    tx: &mpsc::Sender<WorkerEvent>,
    state: &Mutex<Control>,
    wake: &Notify,
) -> bool {
    tokio::select! {
        biased;
        _ = shutdown(state, wake) => false,
        result = tx.send(terminal) => result.is_ok(),
    }
}

fn release(state: &Mutex<Control>, id: JobId) {
    let mut state = state.lock().unwrap();
    state.live.remove(&id);
    state.cancelled.remove(&id);
}

async fn shutdown(state: &Mutex<Control>, wake: &Notify) {
    loop {
        let notified = wake.notified();
        if state.lock().unwrap().shutdown {
            return;
        }
        notified.await;
    }
}

async fn interrupted(id: JobId, state: &Mutex<Control>, wake: &Notify) {
    loop {
        let notified = wake.notified();
        {
            let state = state.lock().unwrap();
            if state.shutdown || state.cancelled.contains(&id) {
                return;
            }
        }
        notified.await;
    }
}

/// Coalesce byte updates by row without filling the terminal-event channel.
struct LiveSink {
    job: JobId,
    row: u64,
    live: watch::Sender<Snapshots>,
    attempt: AtomicU64,
    state: Mutex<AttemptState>,
}

struct AttemptState {
    source: SourceId,
    phase: Phase,
    last_bytes: u64,
    last_at: Instant,
    speed: Option<u64>,
    transferred: u64,
    total: Option<u64>,
}

/// Minimum window before a byte delta yields a speed; shorter windows would
/// turn scheduler jitter into a wild rate.
const SPEED_WINDOW: f64 = 0.2;

impl LiveSink {
    fn new(
        job: JobId,
        row: u64,
        source: SourceId,
        live: watch::Sender<Snapshots>,
        attempt: u64,
    ) -> Self {
        LiveSink {
            job,
            row,
            live,
            attempt: AtomicU64::new(attempt),
            state: Mutex::new(AttemptState {
                source,
                phase: Phase::Transferring,
                last_bytes: 0,
                last_at: Instant::now(),
                speed: None,
                transferred: 0,
                total: None,
            }),
        }
    }

    fn attempt(&self) -> u64 {
        self.attempt.load(Ordering::SeqCst)
    }

    fn source(&self) -> SourceId {
        self.state.lock().unwrap().source
    }

    fn publish(&self) {
        let state = self.state.lock().unwrap();
        let snapshot = DownloadLive {
            job: self.job,
            row: self.row,
            attempt: self.attempt(),
            source: state.source,
            phase: state.phase,
            transferred: state.transferred,
            total: state.total,
            speed: state.speed,
            measured_at: state.last_at,
        };
        self.live.send_modify(|rows| {
            rows.insert(self.row, snapshot);
        });
    }
}

#[async_trait::async_trait]
impl ProgressSink for LiveSink {
    fn on_attempt(&self, source: SourceId) {
        let attempt = self.attempt.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut state = self.state.lock().unwrap();
            *state = AttemptState {
                source,
                phase: Phase::Transferring,
                last_bytes: 0,
                last_at: Instant::now(),
                speed: None,
                transferred: 0,
                total: None,
            };
        }
        debug_assert!(attempt >= 1);
        self.publish();
    }

    fn on_resume(&self, offset: u64, total: u64) {
        {
            let mut state = self.state.lock().unwrap();
            state.phase = Phase::Resuming(offset);
            state.transferred = offset;
            state.total = Some(total);
            state.last_bytes = offset;
            state.last_at = Instant::now();
            state.speed = None;
        }
        self.publish();
    }

    fn on_restart(&self, reason: &'static str) {
        self.state.lock().unwrap().phase = Phase::Restarted(reason);
        self.publish();
    }

    fn on_progress(&self, transferred: u64, total: Option<u64>) {
        {
            let mut state = self.state.lock().unwrap();
            let now = Instant::now();
            let elapsed = now.duration_since(state.last_at).as_secs_f64();
            if elapsed >= SPEED_WINDOW {
                let delta = transferred.saturating_sub(state.last_bytes);
                state.speed = Some((delta as f64 / elapsed) as u64);
                state.last_bytes = transferred;
                state.last_at = now;
            }
            state.transferred = transferred;
            state.total = total;
        }
        self.publish();
    }

    fn on_finished(&self, transferred: u64) {
        {
            let mut state = self.state.lock().unwrap();
            state.transferred = transferred;
            state.speed = None;
            state.phase = Phase::Finished;
        }
        // The transfer is over, but the pipeline has not verified the file yet.
        self.publish();
    }
}

/// Streams partial search snapshots from the pipeline into the event queue.
///
/// Modeled on [`LiveSink`], but a list cannot replace a single slot, so instead
/// of a watch channel every snapshot is offered to the event queue with a
/// non-blocking `try_send`: a full queue drops the snapshot (the next one
/// catches up), so a partial can neither delay the worker nor take the place of
/// the terminal event, which always travels on the blocking path.
struct SearchStream {
    job: JobId,
    tx: mpsc::Sender<WorkerEvent>,
    progress: Mutex<Vec<SearchProgress>>,
}

impl SearchStream {
    fn new(job: JobId, tx: mpsc::Sender<WorkerEvent>) -> Self {
        Self {
            job,
            tx,
            progress: Mutex::default(),
        }
    }

    fn finish(self, result: Result<Vec<ReleaseGroup>, String>) -> WorkerEvent {
        WorkerEvent::Search(self.job, result, self.progress.into_inner().unwrap())
    }
}

impl SearchObserver for SearchStream {
    fn on_partial(&self, groups: &[ReleaseGroup]) {
        // A full queue is a reason to drop this snapshot, never to wait.
        let _ = self
            .tx
            .try_send(WorkerEvent::SearchPartial(self.job, groups.to_vec()));
    }

    fn on_progress(&self, sources: &[SearchProgress]) {
        *self.progress.lock().unwrap() = sources.to_vec();
        let update = WorkerEvent::SearchProgress(self.job, sources.to_vec());
        let _ = self.tx.try_send(update);
    }
}

/// Streams partial candidate snapshots from the pipeline into the event queue.
///
/// Same contract as [`SearchStream`]: every snapshot is offered with a
/// non-blocking `try_send`, a full queue drops it, and the terminal
/// [`WorkerEvent::Expand`] always travels on the blocking path.
struct ExpandStream {
    job: JobId,
    tx: mpsc::Sender<WorkerEvent>,
}

impl ExpandStream {
    fn new(job: JobId, tx: mpsc::Sender<WorkerEvent>) -> Self {
        ExpandStream { job, tx }
    }
}

impl CandidateObserver for ExpandStream {
    fn on_partial(&self, source: SourceId, found: &[Candidate], total: usize) {
        // A full queue is a reason to drop this snapshot, never to wait.
        let _ = self.tx.try_send(WorkerEvent::ExpandPartial {
            job: self.job,
            source,
            found: found.to_vec(),
            total,
        });
    }

    fn on_source_error(&self, source: SourceId, error: &str) {
        // One failed source does not fail the expand; journal it instead.
        let _ = self.tx.try_send(WorkerEvent::Log(format!(
            "источник {}: кандидаты не получены: {error}",
            source.as_str()
        )));
    }
}

async fn perform(pipeline: &mut Pipeline, id: JobId, work: Work, tx: &mpsc::Sender<WorkerEvent>) {
    let event = match work {
        Work::Search(query, sources) => {
            pipeline.set_sources(sources);
            let observer = SearchStream::new(id, tx.clone());
            let result = pipeline
                .search_observed(&query, &observer)
                .await
                .map_err(|_| "Не удалось сохранить результаты поиска".to_owned());
            observer.finish(result)
        }
        Work::Expand(group, policy, sources) => {
            pipeline.set_sources(sources);
            pipeline.set_quality_policy(policy);
            // The sources answer one by one; each answer is offered as a
            // partial (same try_send pattern as the search snapshots), so the
            // TUI can show candidates while slower sources are still working.
            let observer = ExpandStream::new(id, tx.clone());
            let report = pipeline.candidates_observed(&group, &observer).await;
            // The TUI has no stderr console, so a failure has to travel in the
            // event: the reasons are shown when nothing could be offered, and
            // otherwise the sources that answered stay usable. The whole report
            // travels, so the ranking's rejected candidates stay visible too.
            let outcome = if report.candidates.is_empty() && !report.errors.is_empty() {
                Err(report.absence_reason())
            } else {
                Ok(report)
            };
            WorkerEvent::Expand(id, outcome)
        }
        Work::ExpandContainer(group, sources) => {
            pipeline.set_sources(sources);
            // One source answers with the whole list: there is no per-source
            // streaming to mirror the candidate partials, and the terminal
            // event carries either the tracks or the reason there are none.
            WorkerEvent::Container(
                id,
                pipeline
                    .container_tracks(&group)
                    .await
                    .map_err(|err| format!("{err:#}")),
            )
        }
        Work::Library(config, task) => {
            let db = pipeline.db().for_worker();
            let result = tokio::task::spawn_blocking(move || task.execute(&db?, &config))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
                .map_err(|error| format!("{error:#}"));
            WorkerEvent::Library(id, result)
        }
        Work::CheckSources => WorkerEvent::Statuses(id, pipeline.source_statuses()),
        Work::Downloads(..) => unreachable!("downloads have a separate queue"),
    };
    let _ = tx.send(event).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle(commands: mpsc::Sender<(JobId, Work)>) -> WorkerHandle {
        let (_tx, events) = mpsc::channel(64);
        let (_live_tx, live) = watch::channel(Snapshots::new());
        WorkerHandle {
            queue: None,
            session: queue::Session::default(),
            commands,
            scheduler: mpsc::channel(1).0,
            events,
            live,
            control: Arc::new(Mutex::new(Control::default())),
            wake: Arc::new(Notify::new()),
        }
    }

    #[tokio::test]
    async fn queue_is_bounded_and_cancel_is_out_of_band() {
        let (commands, _rx) = mpsc::channel(16);
        let worker = handle(commands);
        for id in 1..=16 {
            worker.submit(id, Work::CheckSources).unwrap();
        }
        assert!(worker.submit(17, Work::CheckSources).is_err());
        worker.cancel(1);
        assert!(worker.control.lock().unwrap().cancelled.contains(&1));
        assert_eq!(worker.control.lock().unwrap().live.len(), 16);
    }

    #[tokio::test]
    async fn terminal_events_survive_backpressure() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(WorkerEvent::Cancelled(1)).await.unwrap();
        let send = tx.send(WorkerEvent::Finished(2));
        tokio::pin!(send);
        assert!(futures_util::poll!(&mut send).is_pending());
        assert!(matches!(rx.recv().await, Some(WorkerEvent::Cancelled(1))));
        send.await.unwrap();
        assert!(matches!(rx.recv().await, Some(WorkerEvent::Finished(2))));
    }

    /// A `ReleaseGroup` with just a primary release, for adapter tests.
    fn partial(title: &str) -> ReleaseGroup {
        ReleaseGroup {
            primary: crate::model::Release {
                title: title.into(),
                artist: "Daft Punk".into(),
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
            kind: crate::matching::GroupKind::Release,
        }
    }

    /// Every partial becomes one `SearchPartial` carrying its own job id and a
    /// copy of the whole snapshot; ordering is preserved.
    #[tokio::test]
    async fn search_stream_forwards_partials_with_the_job_id() {
        let (tx, mut rx) = mpsc::channel(8);
        let stream = SearchStream::new(11, tx);
        let first = vec![partial("one")];
        let second = vec![partial("one"), partial("two")];

        stream.on_partial(&first);
        stream.on_partial(&second);

        match rx.recv().await {
            Some(WorkerEvent::SearchPartial(job, groups)) => {
                assert_eq!(job, 11, "the snapshot carries the job it belongs to");
                assert_eq!(groups, first);
            }
            other => panic!("expected the first partial, got {other:?}"),
        }
        match rx.recv().await {
            Some(WorkerEvent::SearchPartial(job, groups)) => {
                assert_eq!(job, 11);
                assert_eq!(groups, second, "the snapshot is the whole list");
                assert_eq!(groups.len(), 2);
                assert_eq!(groups[1].primary.title, "two");
            }
            other => panic!("expected the second partial, got {other:?}"),
        }
    }

    /// The observer must survive being called from another thread, which is how
    /// an incremental source reports its snapshots.
    #[tokio::test]
    async fn search_stream_is_send_sync_and_callable_across_threads() {
        fn assert_send_sync<T: Send + Sync>(_: &T) {}
        let (tx, mut rx) = mpsc::channel(4);
        let stream = SearchStream::new(3, tx);
        assert_send_sync(&stream);

        std::thread::spawn(move || stream.on_partial(&[partial("threaded")]))
            .join()
            .expect("the observer thread must not panic");

        match rx.recv().await {
            Some(WorkerEvent::SearchPartial(job, groups)) => {
                assert_eq!(job, 3);
                assert_eq!(groups.len(), 1);
                assert_eq!(groups[0].primary.title, "threaded");
            }
            other => panic!("expected a partial from the other thread, got {other:?}"),
        }
    }

    /// A full queue drops the partial instead of blocking, and the terminal
    /// event still goes through the blocking path afterwards.
    #[tokio::test]
    async fn search_stream_drops_partials_on_a_full_queue() {
        let (tx, mut rx) = mpsc::channel(1);
        let stream = SearchStream::new(5, tx.clone());

        // Fill the only slot, then offer a snapshot that must not block. A
        // blocking implementation would hang this future instead of failing.
        tx.try_send(WorkerEvent::Ready(Vec::new())).unwrap();
        let offered = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::task::spawn_blocking(move || stream.on_partial(&[partial("dropped")])),
        )
        .await
        .expect("a full queue must not block the observer");
        offered.expect("the observer task must not panic");

        // The terminal still waits for capacity and arrives.
        let terminal = tx.send(WorkerEvent::Search(5, Ok(Vec::new()), vec![]));
        tokio::pin!(terminal);
        assert!(
            futures_util::poll!(&mut terminal).is_pending(),
            "the terminal must wait, not be dropped"
        );
        assert!(matches!(rx.recv().await, Some(WorkerEvent::Ready(_))));
        terminal.await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(WorkerEvent::Search(5, Ok(_), _))
        ));
        assert!(
            rx.try_recv().is_err(),
            "the dropped partial must not surface later"
        );
    }

    #[tokio::test]
    async fn search_terminal_recovers_dropped_progress() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(WorkerEvent::Ready(Vec::new())).unwrap();
        let stream = SearchStream::new(9, tx.clone());
        let failed = SearchProgress {
            source: SourceId::Qobuz,
            state: sources::SearchState::Timeout(std::time::Duration::from_secs(1)),
            records: 0,
        };
        stream.on_progress(&[failed]);
        let event = stream.finish(Ok(vec![]));
        assert!(matches!(rx.recv().await, Some(WorkerEvent::Ready(_))));
        tx.send(event).await.unwrap();
        let Some(WorkerEvent::Search(9, Ok(_), progress)) = rx.recv().await else {
            panic!("missing terminal search report");
        };
        assert_eq!(progress, [failed]);
    }

    /// Every candidate snapshot becomes one `ExpandPartial` carrying the job
    /// id, the whole accumulated list and the source total; a failed source is
    /// journaled instead of failing the expand.
    #[tokio::test]
    async fn expand_stream_forwards_partials_and_journals_errors() {
        fn candidate(title: &str) -> Candidate {
            Candidate {
                source: SourceId::Soulseek,
                release: partial(title).primary,
                quality: crate::model::Quality {
                    lossless: true,
                    container: crate::model::Container::Flac,
                    bit_depth: Some(16),
                    sample_rate: Some(44_100),
                    bitrate_kbps: None,
                },
                size_bytes: Some(1024),
                locator: crate::model::Locator::Soulseek {
                    username: "peer".into(),
                    filename: format!("{title}.flac"),
                    size: 1024,
                },
            }
        }

        let (tx, mut rx) = mpsc::channel(8);
        let stream = ExpandStream::new(11, tx);

        stream.on_partial(SourceId::Soulseek, &[candidate("one")], 3);
        stream.on_partial(SourceId::Soulseek, &[candidate("one"), candidate("two")], 3);
        stream.on_source_error(SourceId::Qobuz, "connection refused");

        match rx.recv().await {
            Some(WorkerEvent::ExpandPartial {
                job,
                source,
                found,
                total,
            }) => {
                assert_eq!(job, 11, "the snapshot carries the job it belongs to");
                assert_eq!(source, SourceId::Soulseek);
                assert_eq!(found.len(), 1);
                assert_eq!(total, 3);
            }
            other => panic!("expected the first partial, got {other:?}"),
        }
        match rx.recv().await {
            Some(WorkerEvent::ExpandPartial { found, total, .. }) => {
                assert_eq!(found.len(), 2, "the snapshot is the whole list");
                assert_eq!(total, 3);
            }
            other => panic!("expected the second partial, got {other:?}"),
        }
        match rx.recv().await {
            Some(WorkerEvent::Log(message)) => {
                assert!(message.contains("qobuz"), "{message}");
                assert!(message.contains("connection refused"), "{message}");
            }
            other => panic!("expected a journal line, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn live_sink_coalesces_and_counts_attempts() {
        let (tx, mut rx) = watch::channel(Snapshots::new());
        let sink = LiveSink::new(7, 3, SourceId::Soulseek, tx, 0);

        sink.on_attempt(SourceId::Soulseek);
        sink.on_progress(10, Some(100));
        sink.on_progress(25, Some(100));
        sink.on_progress(60, None);

        let latest = rx.borrow()[&3];
        assert_eq!(
            (latest.job, latest.row, latest.attempt),
            (7, 3, 1),
            "the first candidate is attempt 1"
        );
        assert_eq!((latest.transferred, latest.total), (60, None));
        assert_eq!(latest.phase, Phase::Transferring);

        // A fallback starts a new attempt and resets the transfer.
        sink.on_attempt(SourceId::Qobuz);
        let latest = rx.borrow()[&3];
        assert_eq!((latest.attempt, latest.source), (2, SourceId::Qobuz));
        assert_eq!(
            (latest.transferred, latest.total, latest.speed),
            (0, None, None)
        );

        // Only the newest snapshot is retained: no queue grows behind it.
        sink.on_progress(5, Some(20));
        sink.on_progress(20, Some(20));
        sink.on_finished(20);
        let latest = rx.borrow()[&3];
        assert_eq!(latest.phase, Phase::Finished);
        assert_eq!(latest.transferred, 20);
        assert_eq!(latest.attempt, 2);
        assert_eq!(rx.borrow_and_update().len(), 1);
    }
}
