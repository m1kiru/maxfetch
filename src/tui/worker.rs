//! Isolated pipeline owner. Dropping the handle signals shutdown, never joins.
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use tokio::sync::{Notify, mpsc};

use crate::config::{self, Config, Credentials};
use crate::db::Db;
use crate::fetch::NoopSink;
use crate::matching::ReleaseGroup;
use crate::model::{Candidate, SourceId};
use crate::pipeline::{DownloadResult, Pipeline};
use crate::sources::{self, Query, SourceStatus};

pub(super) type JobId = u64;

#[derive(Clone, Debug)]
pub(super) struct DownloadRequest {
    pub row: u64,
    pub attempt: u64,
    pub title: String,
    pub source: SourceId,
    pub group: ReleaseGroup,
    pub candidates: Option<Vec<Candidate>>,
}

#[derive(Debug)]
pub(super) enum Work {
    Search(Query),
    Expand(ReleaseGroup),
    Downloads(Vec<DownloadRequest>),
    CheckSources,
}

#[derive(Debug)]
pub(super) enum WorkerEvent {
    Ready(Vec<SourceStatus>),
    Failed(String),
    Search(JobId, Result<Vec<ReleaseGroup>, String>),
    Expand(JobId, Result<Vec<Candidate>, String>),
    Download {
        job: JobId,
        row: u64,
        attempt: u64,
        source: SourceId,
        result: Result<DownloadResult, String>,
    },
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
    commands: mpsc::Sender<(JobId, Work)>,
    pub events: mpsc::Receiver<WorkerEvent>,
    control: Arc<Mutex<Control>>,
    wake: Arc<Notify>,
}

impl WorkerHandle {
    pub fn submit(&self, id: JobId, work: Work) -> Result<()> {
        let mut control = self.control.lock().unwrap();
        if control.shutdown {
            return Err(anyhow!("исполнитель остановлен"));
        }
        self.commands
            .try_send((id, work))
            .map_err(|err| anyhow!("очередь исполнителя: {err}"))?;
        control.live.insert(id);
        Ok(())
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
    let control = Arc::new(Mutex::new(Control::default()));
    let wake = Arc::new(Notify::new());
    let state = Arc::clone(&control);
    let signal = Arc::clone(&wake);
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
                let pipeline = match factory() {
                    Ok(pipeline) => pipeline,
                    Err(err) => {
                        let _ = tx.send(WorkerEvent::Failed(err.to_string())).await;
                        return;
                    }
                };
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
                    let cancelled = tokio::select! {
                        biased;
                        _ = interrupted(id, &state, &signal) => true,
                        _ = perform(&pipeline, id, work, &tx) => false,
                    };
                    if state.lock().unwrap().shutdown {
                        break;
                    }
                    let terminal = if cancelled {
                        WorkerEvent::Cancelled(id)
                    } else {
                        WorkerEvent::Finished(id)
                    };
                    tokio::select! {
                        biased;
                        _ = shutdown(&state, &signal) => break,
                        result = tx.send(terminal) => if result.is_err() { break },
                    }
                    let mut state = state.lock().unwrap();
                    state.live.remove(&id);
                    state.cancelled.remove(&id);
                }
            });
            // A blocking source may outlive its dropped future. Never wait for it.
            runtime.shutdown_background();
        })?;
    Ok(WorkerHandle {
        commands,
        events,
        control,
        wake,
    })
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

async fn perform(pipeline: &Pipeline, id: JobId, work: Work, tx: &mpsc::Sender<WorkerEvent>) {
    let event = match work {
        Work::Search(query) => {
            WorkerEvent::Search(id, pipeline.search(&query).await.map_err(|e| e.to_string()))
        }
        Work::Expand(group) => WorkerEvent::Expand(
            id,
            pipeline.candidates(&group).await.map_err(|e| e.to_string()),
        ),
        Work::CheckSources => WorkerEvent::Statuses(id, pipeline.source_statuses()),
        Work::Downloads(requests) => {
            for request in requests {
                let candidates = match request.candidates {
                    Some(candidates) => Ok(candidates),
                    None => pipeline.candidates(&request.group).await,
                };
                let source = candidates
                    .as_ref()
                    .ok()
                    .and_then(|c| c.first())
                    .map(|c| c.source)
                    .unwrap_or(request.source);
                let result = match candidates {
                    Ok(candidates) if candidates.is_empty() => {
                        Err(anyhow!("{}: кандидатов нет", request.title))
                    }
                    Ok(candidates) => pipeline.download(&candidates, &NoopSink).await,
                    Err(err) => Err(err),
                }
                .map_err(|err| err.to_string());
                if tx
                    .send(WorkerEvent::Download {
                        job: id,
                        row: request.row,
                        attempt: request.attempt,
                        source,
                        result,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            return;
        }
    };
    let _ = tx.send(event).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queue_is_bounded_and_cancel_is_out_of_band() {
        let (commands, _rx) = mpsc::channel(16);
        let (_tx, events) = mpsc::channel(64);
        let worker = WorkerHandle {
            commands,
            events,
            control: Arc::new(Mutex::new(Control::default())),
            wake: Arc::new(Notify::new()),
        };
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
}
