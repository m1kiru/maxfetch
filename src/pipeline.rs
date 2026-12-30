//! The fetch pipeline: the single place where the domain meets the sources.
//!
//! A [`Pipeline`] owns the configuration, the library database and the set of
//! sources. It searches the sources (reporting results as they arrive), ranks
//! the downloadable candidates and downloads them one by one, verifying the
//! measured quality of every file against what the source claimed.
//!
//! Three rules follow from the stage contract:
//!
//! * one failing source never fails the run — it is logged and skipped;
//! * a partial success (three of twelve tracks) is a normal outcome reported in
//!   [`DownloadResult`], not an error;
//! * nothing here transcodes or re-containerises: the measured file is moved
//!   into the library as-is.

mod search;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;

use crate::config::{Config, QualityPolicy, SourcesConfig};
use crate::db::Db;
use crate::fetch::ProgressSink;
use crate::library::absolute_path;
use crate::links::Link;
use crate::matching::{GroupKind, ReleaseGroup, group_releases, match_key};
use crate::model::{Candidate, Container, Quality, Release, SourceId};
use crate::probe::{ProbeResult, probe};
use crate::publication;
use crate::quality::{is_worse_than_claim, rank_candidates};
use crate::queue::{Session, Ticket, matches_recording};
use crate::sources::{
    CandidateObserver, Query, QueryItem, SearchObserver, Source, SourceIssue, SourceStatus,
    enabled_in, skip_reason,
};

/// Search, candidate ranking and verified downloading over the enabled sources.
pub struct Pipeline {
    pub(crate) session: Session,
    config: Config,
    db: Db,
    sources: Arc<Vec<Box<dyn Source>>>,
}

/// Outcome of one [`Pipeline::download`] call.
#[derive(Clone, Debug, PartialEq)]
pub struct DownloadResult {
    /// Final library path; empty when every candidate was rejected.
    pub path: PathBuf,
    /// The file was already in the library. No new download was registered.
    pub existing: bool,
    /// Measured quality of the accepted file.
    pub quality: Quality,
    /// Safe to persist: only source names and failure categories, never download URLs.
    pub lossy_reason: Option<String>,
    /// Raw probe result of the accepted file.
    pub probe: ProbeResult,
    /// True when at least one candidate failed or lied about its quality.
    pub rejected: bool,
    /// Why the last candidate was dropped, if any.
    pub reason: Option<String>,
    /// One reason per dropped candidate, in attempt order: a soft skip, a
    /// failed transfer, a failed probe or a claim that the probe disproved.
    /// A successful run keeps the history of the candidates it left behind.
    pub rejected_reasons: Vec<String>,
    /// How many candidates were actually tried.
    pub attempts: usize,
}

/// Candidates for one group plus the reasons the sources gave for offering none.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CandidateReport {
    /// Ranked candidates from every source that answered.
    pub candidates: Vec<Candidate>,
    /// One `(source, reason)` per failed source, in registration order.
    pub errors: Vec<(SourceId, String)>,
    pub transient_error: bool,
    /// Candidates that ranking threw away, each with the reason it was
    /// dropped; the winner stays in [`CandidateReport::candidates`].
    pub rejected: Vec<(Candidate, String)>,
}

impl CandidateReport {
    /// Why nothing can be downloaded, naming every source that failed.
    ///
    /// This is the text shown when no candidate survived; it says "у трека …
    /// нет доступных потоков" instead of a generic "no candidate".
    pub fn absence_reason(&self) -> String {
        let mut text = String::from("нет подходящего кандидата");
        if let Some((_, reason)) = self.rejected.first() {
            text.push_str(": ");
            text.push_str(reason);
        }
        for (source, error) in &self.errors {
            text.push_str(&format!("; источник {}: {error}", source.as_str()));
        }
        text
    }
}

/// The stderr line for a source that failed while listing candidates.
///
/// Printed by [`Pipeline::candidates`]: no tracing subscriber is installed, so
/// a `tracing::warn!` there would never reach the user.
pub fn candidate_error_line(source: SourceId, error: &str) -> String {
    format!(
        "предупреждение: источник {} не дал кандидатов: {error}",
        source.as_str()
    )
}

#[derive(Default)]
pub(crate) struct Round {
    pub ticket: Option<Ticket>,
    pub retry: bool,
    pub ask_later: bool,
    pub lossy_reason: Option<String>,
}

/// Returning to the scheduler releases the slot, including during a prompt.
pub(crate) enum Outcome {
    Done(DownloadResult),
    Retry(Vec<Candidate>, Option<String>),
    Ask(Vec<Candidate>, String),
}

pub(crate) fn transient(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;

    if let Some(http) = error.downcast_ref::<reqwest::Error>() {
        if let Some(status) = http.status() {
            return matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504);
        }
        return http.is_timeout() || http.is_connect() || http.is_body();
    }
    error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                ErrorKind::TimedOut
                    | ErrorKind::WouldBlock
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionRefused
                    | ErrorKind::NotConnected
                    | ErrorKind::NetworkUnreachable
                    | ErrorKind::HostUnreachable
            )
        })
}

fn candidate_release<'a>(source: &dyn Source, group: &'a ReleaseGroup) -> Option<&'a Release> {
    let caps = source.capabilities();
    if !caps.audio || caps.metadata_only {
        return None;
    }
    let id = source.id();
    let local = std::iter::once(&group.primary)
        .chain(&group.members)
        .find(|release| release.source == id && !release.source_item_id.is_empty());
    if local.is_none() && source.supports_cross_source_lookup() {
        return Some(&group.primary);
    }
    local
}

const LOSSLESS_FILTER_REASON: &str = "lossless_only: загрузка lossy запрещена";

async fn source_request<T>(
    seconds: u64,
    request: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(Duration::from_secs(seconds), request)
        .await
        .with_context(|| format!("таймаут ответа источника: {seconds} с"))?
}

impl Pipeline {
    pub fn new(config: Config, db: Db, sources: Vec<Box<dyn Source>>) -> Pipeline {
        Pipeline {
            session: Session::default(),
            config,
            db,
            sources: Arc::new(sources),
        }
    }

    pub(crate) fn fork(&self) -> anyhow::Result<Self> {
        Ok(Self {
            session: self.session.clone(),
            config: self.config.clone(),
            db: self.db.for_worker()?,
            sources: self.sources.clone(),
        })
    }

    pub(crate) fn limits(&self) -> &crate::config::DownloadConfig {
        &self.config.download
    }

    pub(crate) fn config(&self) -> &Config {
        &self.config
    }

    /// The library database, for callers that record or read tracks.
    pub fn db(&self) -> &Db {
        &self.db
    }

    pub(crate) fn set_sources(&mut self, sources: SourcesConfig) {
        self.config.sources = sources;
    }

    pub(crate) fn set_quality_policy(&mut self, policy: QualityPolicy) {
        self.config.download.quality_policy = policy;
    }

    pub(crate) fn set_library(&mut self, library: PathBuf) {
        self.config.library.path = library;
    }

    /// One status per registered source, in registration order.
    ///
    /// Every source is reported — enabled or not — because the UI shows what
    /// exists next to what is switched on. The Russian diagnosis (a missing
    /// `yt-dlp`, the credentials section to fill in) comes from the source
    /// itself, so no second registry is built.
    pub fn source_statuses(&self) -> Vec<SourceStatus> {
        crate::sources::source_statuses(&self.sources)
    }

    /// Sources that are both enabled in the config and able to answer.
    ///
    /// A source switched off in `config.sources.enabled` is logged at `debug`
    /// and never queried; one without credentials is logged at `warn` with the
    /// Russian reason from [`skip_reason`]. Registration order is preserved.
    fn runnable_sources(&self) -> Vec<&dyn Source> {
        let ids: Vec<SourceId> = self.sources.iter().map(|source| source.id()).collect();
        let enabled = enabled_in(&ids, &self.config);
        self.sources
            .iter()
            .filter_map(|source| {
                let id = source.id();
                if !enabled.contains(&id) {
                    tracing::debug!(source = %id.as_str(), "source disabled in the config");
                    return None;
                }
                match skip_reason(source.as_ref()) {
                    Some(reason) => {
                        tracing::warn!(%reason, "source skipped");
                        None
                    }
                    None => Some(source.as_ref()),
                }
            })
            .collect()
    }

    /// Searches the sources, grouped and merged across sources.
    ///
    /// A wrapper over [`Pipeline::search_observed`] with a no-op observer: the
    /// final groups are identical, only the intermediate snapshots are dropped.
    /// Every text query reaches the sources; the release cache is written back
    /// but never consulted, so a fresh search cannot be masked by a stale row.
    pub async fn search(&self, q: &Query) -> anyhow::Result<Vec<ReleaseGroup>> {
        self.search_observed(q, &NoopObserver).await
    }

    /// Searches the sources, reporting each one as soon as it answers.
    ///
    /// A direct link goes only to its owner. Text search runs in parallel.
    /// After a source completes,
    /// the observer receives the full snapshot of everything accumulated so
    /// far, so a caller can render results while slower sources are still
    /// working. A failing source does not fail the search: it is logged, handed
    /// to the observer and skipped.
    ///
    /// A text query always goes to the sources. The release cache is still
    /// written back for every found group (and read by nothing here), so a
    /// fresh search is never masked by a stale cached answer.
    pub async fn search_observed(
        &self,
        q: &Query,
        observer: &dyn SearchObserver,
    ) -> anyhow::Result<Vec<ReleaseGroup>> {
        let link = match (&q.url, q.items.is_empty()) {
            (Some(url), true) => Some(Link::parse(url)?),
            _ => None,
        };
        let (sources, q) = if let Some(link) = &link {
            let id = link.source;
            let name = id.as_str();
            if enabled_in(&[id], &self.config).is_empty() {
                anyhow::bail!("Источник {name} отключён");
            }
            let source = self
                .sources
                .iter()
                .find(|s| s.id() == id)
                .context("Источник ссылки не зарегистрирован")?;
            if let Some(reason) = skip_reason(source.as_ref()) {
                anyhow::bail!("{reason}");
            }
            (vec![source.as_ref()], &link.query)
        } else {
            (self.runnable_sources(), q)
        };
        let by_text = q.text.is_some();
        let tolerance = self.config.matching.duration_tolerance_sec as f64;
        let search = search::Search::new(&sources, observer, tolerance);
        if sources.is_empty() {
            for source in self.sources.iter() {
                let id = source.id();
                if !enabled_in(&[id], &self.config).is_empty()
                    && skip_reason(source.as_ref()).is_some()
                {
                    observer.on_source_error(id, SourceIssue::Auth.hint());
                }
            }
        }

        // `FuturesUnordered` is what makes the streaming possible: `join_all`
        // would hand back the answers only after the last source finished.
        let mut pending: FuturesUnordered<_> = sources
            .iter()
            .enumerate()
            .map(|(index, source)| {
                let stream = search.source(index);
                async move {
                    let outcome = source_request(self.config.download.timeout_sec, async {
                        if by_text {
                            source.search_observed(q, &stream).await
                        } else {
                            source.resolve(q).await
                        }
                    })
                    .await;
                    (index, outcome)
                }
            })
            .collect();

        while let Some((index, outcome)) = pending.next().await {
            search.finish(index, outcome);
        }

        let groups = search.results();

        for group in &groups {
            self.db.upsert_release(&group.primary)?;
        }

        Ok(groups)
    }

    /// Resolves the track list of an album or playlist container.
    ///
    /// Only the source that named the container is asked: its
    /// `primary.source_item_id` becomes a [`QueryItem::Album`] or
    /// [`QueryItem::Playlist`], and the source's `resolve` returns the plain
    /// track list, which is then grouped the way a search groups its releases.
    /// A release group is not a container and is refused, so an accidental
    /// call can never resolve a single track as a track list.
    ///
    /// A source switched off in the config or without credentials is reported
    /// with the same Russian reason the search uses; an empty answer is an
    /// error, because the caller has nothing to show for it.
    pub async fn container_tracks(
        &self,
        group: &ReleaseGroup,
    ) -> anyhow::Result<Vec<ReleaseGroup>> {
        let primary = &group.primary;
        let item = match group.kind {
            GroupKind::Album => QueryItem::Album {
                source: primary.source,
                id: primary.source_item_id.clone(),
            },
            GroupKind::Playlist => QueryItem::Playlist {
                source: primary.source,
                id: primary.source_item_id.clone(),
            },
            GroupKind::Release => anyhow::bail!("не контейнер: раскрывать нечего"),
        };
        let source = self
            .sources
            .iter()
            .find(|source| source.id() == primary.source)
            .ok_or_else(|| anyhow::anyhow!("источник {} не подключён", primary.source.as_str()))?;
        if !enabled_in(&[primary.source], &self.config).contains(&primary.source) {
            anyhow::bail!("источник {} выключен в настройках", primary.source.as_str());
        }
        if let Some(reason) = skip_reason(source.as_ref()) {
            anyhow::bail!("{reason}");
        }
        let query = Query {
            text: None,
            url: None,
            items: vec![item],
            isrc: None,
        };
        let releases =
            source_request(self.config.download.timeout_sec, source.resolve(&query)).await?;
        if releases.is_empty() {
            anyhow::bail!("источник {} не вернул треков", primary.source.as_str());
        }
        Ok(group_releases(
            releases,
            self.config.matching.duration_tolerance_sec as f64,
        ))
    }

    /// Collects candidates for `group` from every runnable source and ranks them.
    ///
    /// Each catalogue receives its own record. Only sources that can search by
    /// metadata receive another catalogue's record. Disabled or unauthorised
    /// sources are skipped. A failing source is reported and skipped.
    ///
    /// The failures are printed to stderr: no tracing subscriber is installed
    /// by this binary, so a `tracing::warn!` here would be invisible to the
    /// user. Callers that want to fold the reasons into their own message use
    /// [`Pipeline::candidates_reporting`] instead.
    pub async fn candidates(&self, group: &ReleaseGroup) -> anyhow::Result<Vec<Candidate>> {
        let report = self.candidates_reporting(group).await;
        for (id, error) in &report.errors {
            eprintln!("{}", candidate_error_line(*id, error));
        }
        Ok(report.candidates)
    }

    /// Same collection as [`Pipeline::candidates`], with the failures returned
    /// instead of printed.
    ///
    /// Every error keeps its whole cause chain (flattened with `{:#}`), so a
    /// caller can hand the real reason to the user instead of a generic line.
    pub async fn candidates_reporting(&self, group: &ReleaseGroup) -> CandidateReport {
        self.candidates_observed(group, &NoopCollector).await
    }

    /// Same collection as [`Self::candidates_reporting`], reporting each
    /// source as soon as it answers.
    ///
    /// Eligible sources run in parallel. After each answer the observer receives
    /// the accumulated candidates. An error is reported without stopping the
    /// remaining sources.
    ///
    /// The returned report is identical to
    /// [`Self::candidates_reporting`]: candidates are assembled in source
    /// registration order and ranked afterwards, so the timing of the answers
    /// never reorders equal candidates.
    pub async fn candidates_observed(
        &self,
        group: &ReleaseGroup,
        observer: &dyn CandidateObserver,
    ) -> CandidateReport {
        let mut pending: FuturesUnordered<_> = self
            .runnable_sources()
            .into_iter()
            .enumerate()
            .filter_map(|(position, source)| {
                let release = candidate_release(source, group)?;
                Some((position, source, release))
            })
            .map(|(position, source, release)| async move {
                let id = source.id();
                let request = source.candidates(release);
                let result = source_request(self.config.download.timeout_sec, request).await;
                (position, id, result)
            })
            .collect();

        let total = pending.len();
        let mut accumulated: Vec<Candidate> = Vec::new();
        let mut answered: Vec<(usize, SourceId, anyhow::Result<Vec<Candidate>>)> = Vec::new();
        while let Some((position, id, outcome)) = pending.next().await {
            match &outcome {
                Ok(found) => {
                    accumulated.extend(found.iter().cloned());
                    observer.on_partial(id, &accumulated, total);
                }
                Err(err) => {
                    let issue = SourceIssue::classify(err);
                    observer.on_source_error(id, &issue.message(err));
                }
            }
            answered.push((position, id, outcome));
        }

        // The report is assembled in registration order, whatever order the
        // sources answered in: a stable rank of equal candidates must not
        // depend on network timing.
        answered.sort_by_key(|(position, ..)| *position);
        let mut report = CandidateReport::default();
        for (_, id, outcome) in answered {
            match outcome {
                Ok(found) => report.candidates.extend(found),
                Err(err) => {
                    report.transient_error |= transient(&err);
                    let reason = SourceIssue::classify(&err).message(&err);
                    report.errors.push((id, reason));
                }
            }
        }

        report.candidates = rank_candidates(&report.candidates);
        if self.config.download.quality_policy == QualityPolicy::LosslessOnly {
            let boundary = report.candidates.partition_point(|c| c.quality.lossless);
            report.rejected = report
                .candidates
                .drain(boundary..)
                .map(|candidate| (candidate, LOSSLESS_FILTER_REASON.to_string()))
                .collect();
        }
        report
    }

    pub(crate) async fn restored_candidates(
        &self,
        group: &ReleaseGroup,
    ) -> anyhow::Result<CandidateReport> {
        let mut fresh = group.clone();
        let saved = &group.primary;
        let tolerance = self.config.matching.duration_tolerance_sec;
        // Soulseek resolves peers by artist and title. Other sources can need
        // the original item's ID, which may have been a non-persistable URL.
        if saved.source_item_id.is_empty() && saved.source != SourceId::Soulseek {
            let source = self
                .runnable_sources()
                .into_iter()
                .find(|s| s.id() == saved.source)
                .context("исходный каталог недоступен")?;
            let query = Query {
                text: Some(format!("{} {}", saved.artist, saved.title)),
                isrc: saved.isrc.clone(),
                ..Query::default()
            };
            let found =
                source_request(self.config.download.timeout_sec, source.search(&query)).await?;
            let mut exact = found.into_iter().filter(|release| {
                release.source == saved.source && matches_recording(saved, release, tolerance)
            });
            fresh.primary = exact.next().context("исходная запись не найдена")?;
            anyhow::ensure!(exact.next().is_none(), "несколько версий исходной записи");
        }
        let mut report = self.candidates_reporting(&fresh).await;
        report
            .candidates
            .retain(|c| matches_recording(saved, &c.release, tolerance));
        Ok(report)
    }

    /// Downloads the first candidate that survives verification.
    ///
    /// The candidates are tried in the order given (see
    /// [`rank_candidates`](crate::quality::rank_candidates)). Every attempt is
    /// downloaded into `library/.tmp` under a fresh name, probed, and compared
    /// against the claim: a file that measures worse than the source promised is
    /// deleted and the next candidate is tried. A file that is at least as good
    /// as promised is tagged with the *measured* quality before publication
    /// and database registration.
    ///
    /// Reaching the end of the list is not an error — the result then carries
    /// `rejected: true` and an empty path. Every rejection along the way, a
    /// soft skip included, appends its reason to
    /// [`DownloadResult::rejected_reasons`], so the whole fallback story stays
    /// readable even when a later candidate succeeds.
    pub async fn download(
        &self,
        candidates: &[Candidate],
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<DownloadResult> {
        match self
            .download_queued(candidates, sink, Round::default())
            .await?
        {
            Outcome::Done(result) => Ok(result),
            _ => unreachable!("CLI never defers consent or retries"),
        }
    }

    async fn existing_track(
        &self,
        path: &Path,
        release: &Release,
        claim: &Quality,
        ticket: Option<Ticket>,
    ) -> anyhow::Result<Option<(Quality, ProbeResult)>> {
        let Some(record) = self.db.track_by_path(path)? else {
            return Ok(None);
        };
        let tolerance = self.config.matching.duration_tolerance_sec;
        let quality = record.quality();
        if !matches_recording(&crate::dedup::release_of(&record), release, tolerance)
            || is_worse_than_claim(&quality, claim)
        {
            return Ok(None);
        }
        let verified = tokio::task::spawn_blocking(move || {
            publication::verify_registered(&record).map(|probe| (record, probe))
        })
        .await?;
        let Some((record, probe)) = verified else {
            return Ok(None);
        };
        if let Some(ticket) = ticket {
            self.session.write(|| ticket.reuse(&self.db, &record))?;
        }
        Ok(Some((quality, probe)))
    }

    pub(crate) async fn download_queued(
        &self,
        candidates: &[Candidate],
        sink: &dyn ProgressSink,
        round: Round,
    ) -> anyhow::Result<Outcome> {
        let tmp_dir = self.config.library.path.join(".tmp");
        tokio::fs::create_dir_all(&tmp_dir)
            .await
            .with_context(|| format!("creating {}", tmp_dir.display()))?;

        let mut attempts = 0usize;
        let mut rejected = false;
        let mut reason: Option<String> = None;
        let mut rejected_reasons: Vec<String> = Vec::new();
        let mut last_probe: Option<ProbeResult> = None;
        let mut lossless_failures = Vec::new();
        let mut lossy_reason = round.lossy_reason;
        let mut retryable = Vec::new();

        // Direct callers can bypass the candidate report. Keep the two phases
        // separate even for an unranked slice, preserving order within each.
        let lossless = candidates.iter().filter(|c| c.quality.lossless);
        let lossy = candidates.iter().filter(|c| !c.quality.lossless);
        let choices = lossless.chain(lossy.clone());
        // A previous run may have saved a fallback whose rank has since changed.
        // Verify every possible library path before starting the first transfer.
        for candidate in choices.clone() {
            let expected = absolute_path(
                &self.config.library.path,
                &candidate.release,
                candidate.quality.container.as_str(),
            );
            if (candidate.quality.lossless
                || self.config.download.quality_policy != QualityPolicy::LosslessOnly)
                && let Some((quality, probe)) = self
                    .existing_track(
                        &expected,
                        &candidate.release,
                        &candidate.quality,
                        round.ticket,
                    )
                    .await?
            {
                return Ok(Outcome::Done(DownloadResult {
                    path: expected,
                    existing: true,
                    quality,
                    lossy_reason: None,
                    probe,
                    rejected,
                    reason,
                    rejected_reasons,
                    attempts,
                }));
            }
        }

        for candidate in choices {
            if !candidate.quality.lossless && lossy_reason.is_none() {
                if !retryable.is_empty() {
                    retryable.extend(lossy.clone().cloned());
                    return Ok(Outcome::Retry(retryable, None));
                }
                let why = if lossless_failures.is_empty() {
                    "lossless не найден".to_string()
                } else {
                    format!("lossless недоступен: {}", lossless_failures.join("; "))
                };
                let denied = match self.config.download.quality_policy {
                    QualityPolicy::LosslessOnly => Some(LOSSLESS_FILTER_REASON),
                    QualityPolicy::Ask if round.ask_later => {
                        return Ok(Outcome::Ask(lossy.clone().cloned().collect(), why));
                    }
                    QualityPolicy::Ask if !sink.confirm_lossy(candidate, &why).await => {
                        Some("ask: нет согласия на загрузку lossy")
                    }
                    _ => None,
                };
                if let Some(message) = denied {
                    rejected_reasons.push(message.to_string());
                    reason = Some(message.to_string());
                    break;
                }
                lossy_reason = Some(why);
            }
            attempts += 1;
            let mut record_failure = |category: &str| {
                if candidate.quality.lossless {
                    lossless_failures.push(format!("{}: {category}", candidate.source.as_str()));
                }
            };

            let source = self
                .sources
                .iter()
                .find(|source| source.id() == candidate.source)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "no source registered for a candidate from {}",
                        candidate.source.as_str()
                    )
                })?;

            // A candidate from a source that cannot answer is a soft skip, not a
            // failure: `attempts` was already counted above, so the gate does not
            // touch it. It sits before `download` because a source without
            // credentials may block the runtime while logging in.
            if let Some(skip) = skip_reason(source.as_ref()) {
                record_failure("источник недоступен");
                tracing::warn!(reason = %skip, "candidate skipped");
                rejected = true;
                rejected_reasons.push(skip.clone());
                reason = Some(skip);
                continue;
            }

            let staging = tempfile::tempdir_in(&tmp_dir)?;
            let tmp_path = staging.path().join(publication::TRANSFER);

            // A new attempt owns the bytes reported from here on: the sink must
            // reset before the source starts pushing progress.
            sink.on_attempt(candidate.source);

            // Sources that remux on the way in (YouTube) hand back a claim
            // measured from the finished file; everyone else keeps the claim
            // their candidate carried.
            let transfer = if let Some(ticket) = round.ticket {
                let slot = crate::queue::partial::Slot {
                    db: &self.db,
                    session: &self.session,
                    library: &self.config.library.path,
                    ticket,
                };
                crate::fetch::resume::download(slot, source.as_ref(), candidate, &tmp_path, sink)
                    .await
            } else {
                source.download_measured(candidate, &tmp_path, sink).await
            };
            let claim = match transfer {
                Ok(measured) => measured.unwrap_or_else(|| candidate.quality.clone()),
                Err(err) => {
                    if round.retry && transient(&err) {
                        retryable.push(candidate.clone());
                    }
                    record_failure("ошибка загрузки");
                    let why = format!("download failed: {err:#}");
                    rejected = true;
                    rejected_reasons.push(why.clone());
                    reason = Some(why);
                    continue;
                }
            };

            let mut selected = candidate.clone();
            let checked = tokio::task::spawn_blocking(move || {
                let probed = probe(&tmp_path)?;
                if selected.source == SourceId::SoundCloud {
                    crate::sources::soundcloud::fill_embedded_album(
                        &mut selected.release,
                        &tmp_path,
                    );
                }
                Ok::<_, anyhow::Error>((probed, selected))
            })
            .await
            .context("probing the downloaded file")?;
            let (probed, selected) = match checked {
                Ok(result) => result,
                Err(err) => {
                    record_failure("ошибка проверки файла");
                    let why = format!("probe failed: {err:#}");
                    rejected = true;
                    rejected_reasons.push(why.clone());
                    reason = Some(why);
                    continue;
                }
            };

            let measured = Quality {
                lossless: probed.container.is_lossless(),
                container: probed.container,
                bit_depth: probed.bit_depth,
                sample_rate: probed.sample_rate,
                bitrate_kbps: probed.bitrate_kbps,
            };
            last_probe = Some(probed.clone());

            // `is_worse_than_claim` compares the honest measurement against the
            // claim that describes the same file, tolerating only the rounding
            // both sides do when a bitrate is turned into whole kbps.
            let unexpected_lossy = candidate.quality.lossless && !measured.lossless;
            if unexpected_lossy || is_worse_than_claim(&measured, &claim) {
                record_failure("качество ниже заявленного");
                let why = if unexpected_lossy {
                    "источник обещал lossless, получен lossy".to_string()
                } else if claim.lossless {
                    format!(
                        "claimed {} bit / {} Hz, measured {} bit / {} Hz",
                        show(claim.bit_depth),
                        show(claim.sample_rate),
                        show(measured.bit_depth),
                        show(measured.sample_rate),
                    )
                } else {
                    format!(
                        "claimed {} kbps, measured {} kbps",
                        show(claim.bitrate_kbps),
                        show(measured.bitrate_kbps),
                    )
                };
                rejected = true;
                rejected_reasons.push(why.clone());
                reason = Some(why);
                continue;
            }

            let final_path = absolute_path(
                &self.config.library.path,
                &selected.release,
                measured.container.as_str(),
            );
            if let Some((quality, probe)) = self
                .existing_track(&final_path, &selected.release, &measured, round.ticket)
                .await?
            {
                return Ok(Outcome::Done(DownloadResult {
                    path: final_path,
                    existing: true,
                    quality,
                    lossy_reason: None,
                    probe,
                    rejected,
                    reason,
                    rejected_reasons,
                    attempts,
                }));
            }
            if let Some(parent) = final_path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            if measured.lossless {
                lossy_reason = None;
            }
            let quality = measured.clone();
            let target = final_path.clone();
            let why = lossy_reason.clone();
            let ready = tokio::task::spawn_blocking(move || {
                publication::prepare(staging, &selected, &quality, &target, why)
            })
            .await
            .context("подготовка файла к сохранению")??;
            self.session
                .write(|| ready.publish(&self.config, &self.db, round.ticket))?;

            return Ok(Outcome::Done(DownloadResult {
                path: final_path,
                existing: false,
                quality: measured,
                lossy_reason,
                probe: probed,
                rejected,
                reason,
                rejected_reasons,
                attempts,
            }));
        }

        if !retryable.is_empty() {
            return Ok(Outcome::Retry(retryable, lossy_reason));
        }
        Ok(Outcome::Done(DownloadResult {
            path: PathBuf::new(),
            existing: false,
            quality: Quality::default(),
            lossy_reason: None,
            probe: last_probe.unwrap_or_else(neutral_probe),
            rejected: true,
            reason,
            rejected_reasons,
            attempts,
        }))
    }

    /// Convenience wrapper for a single candidate, with identical semantics.
    pub async fn download_one(
        &self,
        candidate: &Candidate,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<DownloadResult> {
        self.download(std::slice::from_ref(candidate), sink).await
    }
}

/// Orders releases independently of which source answered first.
///
/// [`group_releases`] orders groups by the first member they see and keeps
/// members in insertion order, so streaming results would otherwise make the
/// output depend on network timing. The key is the matching identity plus the
/// source and the source item id, which makes the order total and stable.
fn sort_releases(releases: &mut [Release]) {
    releases.sort_by(|a, b| {
        match_key(a)
            .cmp(&match_key(b))
            .then_with(|| a.source.as_str().cmp(b.source.as_str()))
            .then_with(|| a.source_item_id.cmp(&b.source_item_id))
    });
}

/// The observer used by [`Pipeline::search`]: it drops every signal.
struct NoopObserver;

impl SearchObserver for NoopObserver {}

/// The observer used by [`Pipeline::candidates_reporting`]: it drops every
/// signal.
struct NoopCollector;

impl CandidateObserver for NoopCollector {}

/// Formats an optional measurement for the rejection reason.
fn show<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "unknown".to_string(), |value| value.to_string())
}

/// Placeholder probe result for "nothing was measured"; consistent with
/// [`Quality::default`].
fn neutral_probe() -> ProbeResult {
    ProbeResult {
        container: Container::Opus,
        bit_depth: None,
        sample_rate: None,
        bitrate_kbps: None,
        duration_sec: None,
        channels: None,
    }
}
