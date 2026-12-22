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

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;

use crate::config::{Config, QualityPolicy};
use crate::db::Db;
use crate::dedup;
use crate::fetch::ProgressSink;
use crate::library::absolute_path;
use crate::matching::{GroupKind, ReleaseGroup, group_releases, match_key};
use crate::model::{Candidate, Container, Quality, Release, SourceId};
use crate::probe::{ProbeResult, probe};
use crate::quality::{is_worse_than_claim, rank_candidates};
use crate::sources::{
    CandidateObserver, Query, QueryItem, SearchObserver, Source, SourceStatus, enabled_in,
    skip_reason,
};
use crate::tags::{TagMeta, write_tags};

/// Search, candidate ranking and verified downloading over the enabled sources.
pub struct Pipeline {
    config: Config,
    db: Db,
    sources: Vec<Box<dyn Source>>,
}

/// Outcome of one [`Pipeline::download`] call.
#[derive(Clone, Debug, PartialEq)]
pub struct DownloadResult {
    /// Final library path; empty when every candidate was rejected.
    pub path: PathBuf,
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
    /// One `(source, reason)` per source that failed; the chain is flattened
    /// with `{:#}`, so the reason alone tells the whole story.
    pub errors: Vec<(SourceId, String)>,
    /// Candidates that ranking threw away, each with the reason it was
    /// dropped; the winner stays in [`CandidateReport::candidates`].
    pub rejected: Vec<(Candidate, String)>,
}

impl CandidateReport {
    /// Why nothing can be downloaded, naming every source that failed with its
    /// whole cause chain (flattened with `{:#}`).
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
            config,
            db,
            sources,
        }
    }

    /// The library database, for callers that record or read tracks.
    pub fn db(&self) -> &Db {
        &self.db
    }

    pub(crate) fn set_quality_policy(&mut self, policy: QualityPolicy) {
        self.config.download.quality_policy = policy;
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
    /// Every runnable source is queried in parallel. After a source completes,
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
        let by_text = q.text.is_some();
        let sources = self.runnable_sources();
        let tolerance = self.config.matching.duration_tolerance_sec as f64;

        // `FuturesUnordered` is what makes the streaming possible: `join_all`
        // would hand back the answers only after the last source finished.
        let mut pending: FuturesUnordered<_> = sources
            .iter()
            .map(|source| async move {
                let id = source.id();
                let outcome = source_request(self.config.download.timeout_sec, async {
                    if by_text {
                        source.search_observed(q, observer).await
                    } else {
                        source.resolve(q).await
                    }
                })
                .await;
                (id, outcome)
            })
            .collect();

        let mut releases = Vec::new();
        while let Some((id, outcome)) = pending.next().await {
            match outcome {
                Ok(found) => {
                    releases.extend(found);
                    sort_releases(&mut releases);
                    let groups = group_releases(releases.clone(), tolerance);
                    observer.on_partial(&groups);
                }
                Err(err) => {
                    tracing::warn!(source = %id.as_str(), error = %err, "source search failed");
                    observer.on_source_error(id, &format!("{err:#}"));
                }
            }
        }

        sort_releases(&mut releases);
        let groups = group_releases(releases, tolerance);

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
    /// The group's primary release is the one handed to the sources. A source
    /// switched off in the config is not queried; one without credentials is
    /// skipped with the Russian reason from [`skip_reason`]. A source that fails
    /// is reported and skipped.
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
    /// Mirrors [`Self::search_observed`]: every runnable source is asked in
    /// parallel, and after one completes the observer receives the candidates
    /// accumulated so far, so a caller can render while slower sources are
    /// still working. A failing source does not fail the collection: it is
    /// handed to the observer and skipped. The group's primary release is the
    /// one handed to the sources — nothing beyond it is queried.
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
        let sources = self.runnable_sources();
        let primary = &group.primary;
        let total = sources.len();
        let mut pending: FuturesUnordered<_> = sources
            .iter()
            .enumerate()
            .map(|(position, source)| async move {
                let id = source.id();
                let request = source.candidates(primary);
                let result = source_request(self.config.download.timeout_sec, request).await;
                (position, id, result)
            })
            .collect();

        let mut accumulated: Vec<Candidate> = Vec::new();
        let mut answered: Vec<(usize, SourceId, anyhow::Result<Vec<Candidate>>)> = Vec::new();
        while let Some((position, id, outcome)) = pending.next().await {
            match &outcome {
                Ok(found) => {
                    accumulated.extend(found.iter().cloned());
                    observer.on_partial(id, &accumulated, total);
                }
                Err(err) => observer.on_source_error(id, &format!("{err:#}")),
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
                Err(err) => report.errors.push((id, format!("{err:#}"))),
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

    /// Downloads the first candidate that survives verification.
    ///
    /// The candidates are tried in the order given (see
    /// [`rank_candidates`](crate::quality::rank_candidates)). Every attempt is
    /// downloaded into `library/.tmp` under a fresh name, probed, and compared
    /// against the claim: a file that measures worse than the source promised is
    /// deleted and the next candidate is tried. A file that is at least as good
    /// as promised is moved into the library, tagged with the *measured*
    /// quality, and recorded in the database.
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
        let mut lossy_reason = None;

        // Direct callers can bypass the candidate report. Keep the two phases
        // separate even for an unranked slice, preserving order within each.
        let lossless = candidates.iter().filter(|c| c.quality.lossless);
        let lossy = candidates.iter().filter(|c| !c.quality.lossless);
        for candidate in lossless.chain(lossy) {
            if !candidate.quality.lossless && lossy_reason.is_none() {
                let why = if lossless_failures.is_empty() {
                    "lossless не найден".to_string()
                } else {
                    format!("lossless недоступен: {}", lossless_failures.join("; "))
                };
                let denied = match self.config.download.quality_policy {
                    QualityPolicy::LosslessOnly => Some(LOSSLESS_FILTER_REASON),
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

            // A fresh temporary name per attempt: `fetch::download_to_file` writes
            // to a fixed `.part` sibling, so two attempts sharing a destination
            // would overwrite each other. On a `<uuid>.part` path that internal
            // rename is a self-rename, which is harmless.
            let tmp_path = tmp_dir.join(format!("{}.part", uuid::Uuid::new_v4()));

            // A new attempt owns the bytes reported from here on: the sink must
            // reset before the source starts pushing progress.
            sink.on_attempt(candidate.source);

            // Sources that remux on the way in (YouTube) hand back a claim
            // measured from the finished file; everyone else keeps the claim
            // their candidate carried.
            let claim = match source.download_measured(candidate, &tmp_path, sink).await {
                Ok(measured) => measured.unwrap_or_else(|| candidate.quality.clone()),
                Err(err) => {
                    record_failure("ошибка загрузки");
                    let why = format!("download failed: {err:#}");
                    rejected = true;
                    rejected_reasons.push(why.clone());
                    reason = Some(why);
                    discard(&tmp_path).await;
                    continue;
                }
            };

            let probe_input = tmp_path.clone();
            let probed = tokio::task::spawn_blocking(move || probe(&probe_input))
                .await
                .context("probing the downloaded file")?;
            let probed = match probed {
                Ok(result) => result,
                Err(err) => {
                    record_failure("ошибка проверки файла");
                    let why = format!("probe failed: {err:#}");
                    rejected = true;
                    rejected_reasons.push(why.clone());
                    reason = Some(why);
                    discard(&tmp_path).await;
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
                discard(&tmp_path).await;
                continue;
            }

            let final_path = absolute_path(
                &self.config.library.path,
                &candidate.release,
                measured.container.as_str(),
            );
            if let Some(parent) = final_path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            tokio::fs::rename(&tmp_path, &final_path)
                .await
                .with_context(|| {
                    format!("moving {} to {}", tmp_path.display(), final_path.display())
                })?;

            // `YoutubeSource::download` leaves its sidecar next to the temporary
            // file when the remux failed, so the rename above does not carry it.
            if candidate.source == SourceId::Youtube {
                match crate::youtube::move_sidecar(&tmp_path, &final_path) {
                    Ok(Some(sidecar)) => {
                        tracing::debug!(sidecar = %sidecar.display(), "relocated the youtube sidecar");
                    }
                    Ok(None) => {}
                    Err(error) => {
                        // The media file is already in the library; a lost sidecar
                        // is metadata loss, not a failed download.
                        tracing::warn!(error = %error, "failed to relocate the youtube sidecar");
                    }
                }
            }

            // The Soulseek extras were fetched next to the temporary file,
            // because only now is the library folder of the track known.
            if candidate.source == SourceId::Soulseek {
                move_soulseek_extras(&tmp_dir, &final_path);
            }

            let acquired_at = chrono::Utc::now().to_rfc3339();
            let meta = TagMeta {
                title: candidate.release.title.clone(),
                artist: candidate.release.artist.clone(),
                album: candidate.release.album.clone(),
                track_no: candidate.release.track_no,
                year: candidate.release.year,
                isrc: candidate.release.isrc.clone(),
                quality: measured.clone(),
                source: candidate.source,
                acquired_at: acquired_at.clone(),
                quality_comment: String::new(),
            };
            // Tagging touches the file header, so it is blocking but short.
            let tagged = final_path.clone();
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                write_tags(&tagged, &meta)?;
                Ok(())
            })
            .await
            .context("tagging the downloaded file")??;

            // The single writer of `tracks`: it deduplicates, sets `duplicate_of`
            // and journals the download inside one IMMEDIATE transaction.
            if measured.lossless {
                lossy_reason = None;
            }
            dedup::register_with_reason(
                &self.config,
                &self.db,
                candidate,
                &final_path,
                measured.clone(),
                candidate.release.duration_sec,
                lossy_reason.as_deref(),
            )?;

            return Ok(DownloadResult {
                path: final_path,
                quality: measured,
                lossy_reason,
                probe: probed,
                rejected,
                reason,
                rejected_reasons,
                attempts,
            });
        }

        Ok(DownloadResult {
            path: PathBuf::new(),
            quality: Quality::default(),
            lossy_reason: None,
            probe: last_probe.unwrap_or_else(neutral_probe),
            rejected: true,
            reason,
            rejected_reasons,
            attempts,
        })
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

/// Local names a Soulseek extra can take next to the audio; mirrors
/// `soulseek::extra_local_name`, which is the only writer of these.
const SOULSEEK_EXTRA_NAMES: [&str; 4] = ["cover.jpg", "cover.png", "lyrics.txt", "lyrics.lrc"];

/// Moves the extras fetched next to the temporary audio onto the library
/// folder of the track. Best-effort: a lost cover is logged, not fatal — the
/// audio is already in place.
fn move_soulseek_extras(from_dir: &Path, final_audio: &Path) {
    let Some(target_dir) = final_audio.parent() else {
        return;
    };
    for name in SOULSEEK_EXTRA_NAMES {
        let from = from_dir.join(name);
        if !from.exists() {
            continue;
        }
        let to = target_dir.join(name);
        match std::fs::rename(&from, &to) {
            Ok(()) => tracing::debug!(extra = %to.display(), "saved the soulseek extra"),
            Err(error) => {
                tracing::warn!(from = %from.display(), error = %error, "failed to move the soulseek extra");
            }
        }
    }
}

/// Best-effort removal of a temporary file.
///
/// This is the only deletion the pipeline performs; library files are never
/// removed.
async fn discard(path: &Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "failed to remove temporary file");
        }
    }
    // Soulseek extras land next to the temporary audio; a rejected attempt
    // must not leave its cover in `.tmp` for the next candidate or the next
    // track to move into the library.
    if let Some(dir) = path.parent() {
        for name in SOULSEEK_EXTRA_NAMES {
            let _ = tokio::fs::remove_file(dir.join(name)).await;
        }
    }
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
