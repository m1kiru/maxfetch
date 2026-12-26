//! The scheduler owns the ready list and the durable transitions. Sources may
//! block their caller, so neither selection nor search runs on a transfer thread.
use std::cmp::Reverse;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::oneshot;
use tokio::task::JoinSet;

use super::*;
use crate::pipeline::{Outcome, Round, transient};
use crate::queue::{Schedule, Ticket};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    #[cfg(target_os = "linux")]
    Background(Instant),
    ToggleAll,
    Toggle(u64),
    Cancel(u64),
    Promote(u64),
    Retry(u64),
    Answer(u64, u64, bool),
}

pub(super) enum Command {
    Add(JobId, Vec<DownloadRequest>, PathBuf),
    Control(Operation),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Stage {
    #[default]
    Pending,
    Running,
    Paused,
    Waiting,
    Cancelled,
    Declined,
    Failed,
}

impl Stage {
    fn state(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Waiting => "waiting",
            Self::Cancelled => "cancelled",
            Self::Declined => "skipped",
            Self::Failed => "failed",
        }
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

struct Active {
    ticket: Option<Ticket>,
    stop: Option<oneshot::Sender<()>>,
}

struct Task {
    job: JobId,
    request: DownloadRequest,
    library: PathBuf,
    active: Option<Active>,
    generation: u64,
    attempt: u64,
    lossy_reason: Option<String>,
}

impl Task {
    fn ready(&self) -> bool {
        self.active.is_none() && self.request.stage == Stage::Pending
    }

    fn status(&self) -> WorkerEvent {
        let req = &self.request;
        WorkerEvent::Queue(self.job, req.row, req.stage, req.schedule)
    }

    fn transition(
        &mut self,
        pipeline: &Pipeline,
        stage: Stage,
        schedule: Schedule,
        reason: Option<&str>,
    ) -> Result<()> {
        if let Some(id) = self.request.queue_id {
            pipeline
                .session
                .write(|| schedule.save(pipeline.db(), id, stage.state(), reason))?;
        }
        self.request.stage = stage;
        self.request.schedule = schedule;
        Ok(())
    }

    fn interrupt(&mut self, pipeline: &Pipeline, stage: Stage) -> Result<()> {
        self.transition(pipeline, stage, self.request.schedule, None)?;
        if let Some(active) = &mut self.active {
            // Keep the slot until join: a synchronous source can still be
            // returning from a blocking call when the user resumes the track.
            active.stop.take();
        }
        self.request.candidates = None;
        self.lossy_reason = None;
        Ok(())
    }

    fn control(&mut self, pipeline: &Pipeline, op: Operation, priority: i64) -> Result<()> {
        let stage = self.request.stage;
        let mut schedule = self.request.schedule;
        match op {
            Operation::Toggle(_) if stage == Stage::Paused => {
                self.transition(pipeline, Stage::Pending, schedule, None)?;
            }
            Operation::Toggle(_) if matches!(stage, Stage::Pending | Stage::Running) => {
                self.interrupt(pipeline, Stage::Paused)?;
            }
            Operation::Cancel(_)
                if matches!(
                    stage,
                    Stage::Pending
                        | Stage::Paused
                        | Stage::Running
                        | Stage::Waiting
                        | Stage::Failed
                ) =>
            {
                self.interrupt(pipeline, Stage::Cancelled)?;
            }
            Operation::Promote(_) if matches!(stage, Stage::Pending | Stage::Paused) => {
                schedule.priority = priority;
                self.transition(pipeline, stage, schedule, None)?;
            }
            Operation::Retry(_) if matches!(stage, Stage::Failed | Stage::Declined) => {
                schedule.retries = 0;
                schedule.retry_at = 0;
                self.transition(pipeline, Stage::Pending, schedule, None)?;
                self.request.candidates = None;
                self.lossy_reason = None;
            }
            Operation::Answer(_, generation, allow)
                if stage == Stage::Waiting && generation == self.generation =>
            {
                if allow {
                    schedule.approved = true;
                    self.transition(pipeline, Stage::Pending, schedule, None)?;
                } else {
                    self.transition(pipeline, Stage::Declined, schedule, Some("отказ от lossy"))?;
                    self.request.candidates = None;
                }
            }
            _ => anyhow::bail!("команда недоступна для этого трека"),
        }
        Ok(())
    }
}

struct Completion {
    row: u64,
    attempt: u64,
    source: SourceId,
    outcome: Option<Result<Outcome>>,
}

struct Manager {
    pipeline: Pipeline,
    tasks: BTreeMap<u64, Task>,
    active: JoinSet<Completion>,
    live: watch::Sender<Snapshots>,
    paused: bool,
    priority: i64,
    events: Vec<WorkerEvent>,
    #[cfg(target_os = "linux")]
    notify_idle: bool,
}

pub(super) async fn run(
    pipeline: Pipeline,
    mut commands: mpsc::Receiver<Command>,
    live: watch::Sender<Snapshots>,
    tx: mpsc::Sender<WorkerEvent>,
) -> Result<()> {
    let paused = queue::paused(pipeline.db())?;
    let mut manager = Manager {
        pipeline,
        tasks: BTreeMap::new(),
        active: JoinSet::new(),
        live,
        paused,
        priority: 0,
        events: Vec::new(),
        #[cfg(target_os = "linux")]
        notify_idle: false,
    };
    if paused {
        manager.events.push(WorkerEvent::Paused(true));
    }
    loop {
        let delay = manager.schedule()?;
        #[cfg(target_os = "linux")]
        if manager.notify_idle && !manager.has_work() {
            manager.notify_idle = false;
            manager.events.push(WorkerEvent::Idle);
        }
        for event in manager.events.drain(..) {
            if tx.send(event).await.is_err() {
                return Ok(());
            }
        }
        tokio::select! {
            command = commands.recv() => match command {
                None => return Ok(()),
                Some(Command::Add(job, batch, library)) => manager.add(job, batch, library),
                Some(Command::Control(op)) => {
                    if let Err(error) = manager.control(op) {
                        manager.events.push(WorkerEvent::Notice(error.to_string()));
                    }
                }
            },
            Some(joined) = manager.active.join_next(), if !manager.active.is_empty() => {
                manager.finish(joined?)?;
            }
            _ = tokio::time::sleep(delay.unwrap_or_default()), if delay.is_some() => {}
        }
    }
}

impl Manager {
    fn add(&mut self, job: JobId, requests: Vec<DownloadRequest>, library: PathBuf) {
        for request in requests {
            self.priority = self.priority.max(request.schedule.priority);
            let task = Task {
                job,
                request,
                library: library.clone(),
                active: None,
                generation: 0,
                attempt: 0,
                lossy_reason: None,
            };
            if self.paused || task.request.schedule.retry_at > 0 {
                self.events.push(task.status());
            }
            self.tasks.insert(task.request.row, task);
        }
    }

    #[cfg(target_os = "linux")]
    fn has_work(&self) -> bool {
        !self.paused
            && self
                .tasks
                .values()
                .any(|task| matches!(task.request.stage, Stage::Pending | Stage::Running))
    }

    fn control(&mut self, op: Operation) -> Result<()> {
        let row = match op {
            #[cfg(target_os = "linux")]
            Operation::Background(sent) => {
                // This decision is ordered after all earlier add/pause/cancel commands.
                self.notify_idle = self.has_work();
                self.events
                    .push(WorkerEvent::Background(sent, self.notify_idle));
                return Ok(());
            }
            Operation::ToggleAll => {
                let paused = !self.paused;
                self.pipeline
                    .session
                    .write(|| queue::set_paused(self.pipeline.db(), paused))?;
                self.paused = paused;
                self.events.push(WorkerEvent::Paused(paused));
                for task in self.tasks.values_mut() {
                    if paused
                        && task.request.stage == Stage::Running
                        && let Err(error) = task.interrupt(&self.pipeline, Stage::Pending)
                    {
                        self.events.push(WorkerEvent::Notice(error.to_string()));
                        continue;
                    }
                    if task.request.stage == Stage::Pending {
                        self.events.push(task.status());
                    }
                }
                return Ok(());
            }
            Operation::Promote(row) => {
                self.priority = self.priority.saturating_add(1);
                row
            }
            Operation::Cancel(row)
            | Operation::Toggle(row)
            | Operation::Retry(row)
            | Operation::Answer(row, ..) => row,
        };
        let Some(task) = self.tasks.get_mut(&row) else {
            anyhow::bail!("задание уже завершено или недоступно");
        };
        task.control(&self.pipeline, op, self.priority)?;
        // The durable state has changed; the previous run can no longer append bytes.
        if matches!(task.request.stage, Stage::Cancelled | Stage::Declined)
            && let Some(id) = task.request.queue_id
            && let Err(error) = self
                .pipeline
                .session
                .write(|| queue::partial::discard(self.pipeline.db(), &task.library, id))
        {
            self.events.push(WorkerEvent::Notice(format!(
                "не удалось удалить часть файла: {error}"
            )));
        }
        self.events.push(task.status());
        if task.request.stage == Stage::Cancelled && task.active.is_none() {
            self.tasks.remove(&row);
        }
        Ok(())
    }

    fn schedule(&mut self) -> Result<Option<Duration>> {
        if self.paused {
            return Ok(None);
        }
        let limit = self.pipeline.limits().max_concurrency;
        anyhow::ensure!(
            limit > 0,
            "download.max_concurrency должен быть больше нуля"
        );
        while self.active.len() < limit {
            let now = now_ms();
            let ready = self.tasks.values_mut().filter(|t| t.ready());
            let next = ready
                .filter(|t| t.request.schedule.retry_at <= now)
                .max_by_key(|t| (t.request.schedule.priority, Reverse(t.request.row)));
            let Some(task) = next else {
                let deadline = self
                    .tasks
                    .values()
                    .filter(|t| t.ready())
                    .map(|t| t.request.schedule.retry_at)
                    .min();
                return Ok(deadline.map(|at| Duration::from_millis((at - now) as u64)));
            };
            let mut pipeline = self.pipeline.fork()?;
            let req = &mut task.request;
            pipeline.set_library(task.library.clone());
            pipeline.set_sources(req.sources.clone());
            let policy = if req.schedule.approved {
                QualityPolicy::Best
            } else {
                req.policy
            };
            pipeline.set_quality_policy(policy);
            let ticket = req
                .queue_id
                .map(|id| pipeline.session.write(|| queue::begin(pipeline.db(), id)))
                .transpose()?;
            let (stop, stopped) = oneshot::channel();
            task.active = Some(Active {
                ticket,
                stop: Some(stop),
            });
            task.generation += 1;
            req.stage = Stage::Running;
            req.schedule.retry_at = 0;
            let request = req.clone();
            req.candidates = None;
            let round = Round {
                ticket,
                retry: req.schedule.retries < pipeline.limits().retry_attempts,
                ask_later: true,
                lossy_reason: task.lossy_reason.take(),
            };
            let sink = LiveSink::new(
                task.job,
                req.row,
                req.source,
                self.live.clone(),
                task.attempt,
            );
            self.events.push(task.status());
            let runtime = tokio::runtime::Handle::current();
            self.active.spawn_blocking(move || {
                let outcome = runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = stopped => None,
                        result = download(&pipeline, request, &sink, round) => Some(result),
                    }
                });
                Completion {
                    row: sink.row,
                    attempt: sink.attempt(),
                    source: sink.source(),
                    outcome,
                }
            });
        }
        Ok(None)
    }

    fn finish(&mut self, completion: Completion) -> Result<()> {
        let Completion {
            row,
            attempt,
            source,
            outcome,
        } = completion;
        let mut last = None;
        self.live
            .send_modify(|snapshots| last = snapshots.remove(&row));
        let Some(task) = self.tasks.get_mut(&row) else {
            return Ok(());
        };
        let Some(active) = task.active.take() else {
            return Ok(());
        };
        task.attempt = attempt;
        if task.request.stage == Stage::Cancelled {
            self.tasks.remove(&row);
            return Ok(());
        }
        if active.stop.is_none() {
            return Ok(());
        }
        let Some(outcome) = outcome else {
            return Ok(());
        };
        if let Some(snapshot) = last {
            self.events.push(WorkerEvent::Last(snapshot));
        }
        let mut schedule = task.request.schedule;
        let job = task.job;
        match outcome {
            Ok(Outcome::Retry(candidates, reason)) => {
                schedule.retries += 1;
                let delay = 1000_i64 << (schedule.retries - 1).min(5);
                schedule.retry_at = now_ms() + delay;
                task.transition(
                    &self.pipeline,
                    Stage::Pending,
                    schedule,
                    Some("временная ошибка сети"),
                )?;
                task.request.candidates = (!candidates.is_empty()).then_some(candidates);
                task.lossy_reason = reason;
                self.events.push(task.status());
            }
            Ok(Outcome::Ask(candidates, reason)) => {
                task.transition(&self.pipeline, Stage::Waiting, schedule, None)?;
                let first = &candidates[0];
                let prompt = LossyPrompt {
                    row,
                    generation: task.generation,
                    track: format!("{} / {}", first.release.artist, first.release.title),
                    offer: format!(
                        "{}: {}",
                        first.source.as_str(),
                        super::super::views::quality_label(&first.quality)
                    ),
                    reason: reason.clone(),
                };
                task.request.candidates = Some(candidates);
                task.lossy_reason = Some(reason);
                self.events.push(WorkerEvent::ConfirmLossy(job, prompt));
            }
            result => {
                let result = result.map(|outcome| match outcome {
                    Outcome::Done(result) => result,
                    _ => unreachable!(),
                });
                let skipped = result
                    .as_ref()
                    .is_ok_and(|outcome| outcome.path.as_os_str().is_empty());
                if skipped || result.is_err() {
                    if let Some(ticket) = active.ticket {
                        self.pipeline
                            .session
                            .write(|| ticket.fail(self.pipeline.db(), skipped))?;
                    }
                    task.request.stage = Stage::Failed;
                } else {
                    self.tasks.remove(&row);
                }
                self.events.push(WorkerEvent::Download {
                    job,
                    row,
                    attempt,
                    source,
                    result: result.map_err(|error| error.to_string()),
                });
            }
        }
        Ok(())
    }
}

async fn download(
    pipeline: &Pipeline,
    request: DownloadRequest,
    sink: &LiveSink,
    round: Round,
) -> Result<Outcome> {
    let report = match request.candidates {
        Some(candidates) => CandidateReport {
            candidates,
            ..CandidateReport::default()
        },
        None if request.restored => match pipeline.restored_candidates(&request.group).await {
            Err(error) if round.retry && transient(&error) => {
                return Ok(Outcome::Retry(Vec::new(), None));
            }
            result => result?,
        },
        None => pipeline.candidates_reporting(&request.group).await,
    };
    if report.candidates.is_empty() {
        if round.retry && report.transient_error {
            return Ok(Outcome::Retry(Vec::new(), None));
        }
        return Err(anyhow!("{}: {}", request.title, report.absence_reason()));
    }
    pipeline
        .download_queued(&report.candidates, sink, round)
        .await
}
