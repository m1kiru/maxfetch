use std::sync::Mutex;
use std::time::Instant;

use super::{Release, ReleaseGroup, SearchObserver, Source, group_releases, sort_releases};
use crate::sources::{SearchProgress, SearchState};

struct Slot {
    progress: SearchProgress,
    releases: Vec<Release>,
}

pub(super) struct Search<'a> {
    observer: &'a dyn SearchObserver,
    tolerance: f64,
    slots: Mutex<Vec<Slot>>,
}

impl<'a> Search<'a> {
    pub(super) fn new(
        sources: &[&dyn Source],
        observer: &'a dyn SearchObserver,
        tolerance: f64,
    ) -> Self {
        let slots: Vec<_> = sources
            .iter()
            .map(|source| Slot {
                progress: SearchProgress {
                    source: source.id(),
                    state: SearchState::Waiting(Instant::now()),
                    records: 0,
                },
                releases: Vec::new(),
            })
            .collect();
        observer.on_progress(&progress(&slots));
        Self {
            observer,
            tolerance,
            slots: Mutex::new(slots),
        }
    }

    pub(super) fn source(&self, index: usize) -> impl SearchObserver + '_ {
        Partial {
            search: self,
            index,
        }
    }

    pub(super) fn finish(&self, index: usize, result: anyhow::Result<Vec<Release>>) {
        self.update(index, |slot| {
            let SearchState::Waiting(start) = slot.progress.state else {
                return false;
            };
            let elapsed = start.elapsed();
            match result {
                Ok(releases) => {
                    slot.progress.state = SearchState::Done(elapsed);
                    slot.progress.records = releases.len();
                    slot.releases = releases;
                    true
                }
                Err(error) => {
                    let id = slot.progress.source;
                    tracing::warn!(source = %id.as_str(), %error, "source search failed");
                    self.observer.on_source_error(id, &format!("{error:#}"));
                    slot.progress.state = if timed_out(&error) {
                        SearchState::Timeout(elapsed)
                    } else {
                        SearchState::Failed(elapsed)
                    };
                    // The engine rejects the entire provisional set on failure.
                    let changed = !slot.releases.is_empty();
                    slot.releases.clear();
                    changed
                }
            }
        });
    }

    fn update(&self, index: usize, change: impl FnOnce(&mut Slot) -> bool) {
        // A streaming source may call back on another thread. Publish in the
        // same order as replacements so an earlier snapshot cannot arrive last.
        let mut slots = self.slots.lock().unwrap();
        let changed = change(&mut slots[index]);
        self.observer.on_progress(&progress(&slots));
        if changed {
            self.observer.on_partial(&self.groups(&slots));
        }
    }

    fn groups(&self, slots: &[Slot]) -> Vec<ReleaseGroup> {
        let mut releases: Vec<_> = slots.iter().flat_map(|s| &s.releases).cloned().collect();
        sort_releases(&mut releases);
        group_releases(releases, self.tolerance)
    }

    pub(super) fn results(&self) -> Vec<ReleaseGroup> {
        self.groups(&self.slots.lock().unwrap())
    }
}

fn progress(slots: &[Slot]) -> Vec<SearchProgress> {
    slots.iter().map(|s| s.progress).collect()
}

fn timed_out(error: &anyhow::Error) -> bool {
    error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<reqwest::Error>().is_some_and(|http| {
            let status = http.status().map(|s| s.as_u16());
            http.is_timeout() || matches!(status, Some(408 | 504))
        })
        || error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
}

struct Partial<'a> {
    search: &'a Search<'a>,
    index: usize,
}

impl SearchObserver for Partial<'_> {
    fn on_partial(&self, groups: &[ReleaseGroup]) {
        self.search.update(self.index, |slot| {
            slot.releases.clear();
            for group in groups {
                if group.members.is_empty() {
                    slot.releases.push(group.primary.clone());
                } else {
                    slot.releases.extend_from_slice(&group.members);
                }
            }
            slot.progress.records = slot.releases.len();
            true
        });
    }
}
