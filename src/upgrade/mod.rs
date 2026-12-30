//! Compare indexed recordings with a separate, read-only collection.
mod install;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use lofty::file::AudioFile;
use rusqlite::params;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::{Config, Original, QualityPolicy};
use crate::db::{Db, TrackRecord};
use crate::dedup::{release_of, scan_library};
use crate::matching::{code_chars, recording_title};
use crate::model::Quality;
use crate::pipeline::Pipeline;
use crate::publication::{digest, verify_registered};
use crate::quality::quality_decision;

#[derive(Clone, Debug, Default, clap::Args)]
pub struct Options {
    /// Folder containing your original recordings (overrides library.upgrade_from).
    #[arg(long, value_name = "DIR")]
    pub from: Option<PathBuf>,
    /// Install verified improvements. The default is a preview.
    #[arg(long)]
    pub apply: bool,
    /// What to do with the old file (default: backup).
    #[arg(long, value_enum)]
    pub original: Option<Original>,
    /// Allow --original delete on an actual --apply run.
    #[arg(long)]
    pub yes: bool,
    /// Require a lossless replacement.
    #[arg(long)]
    pub lossless_only: bool,
    /// Check lossy originals only.
    #[arg(long)]
    pub lossy_only: bool,
    /// Also allow a higher resolution lossless replacement for lossless files.
    #[arg(long)]
    pub hi_res: bool,
    #[arg(long)]
    pub artist: Option<String>,
    #[arg(long)]
    pub album: Option<String>,
    #[arg(long)]
    pub limit: Option<usize>,
    /// Save checkpoints and skip unchanged checks for seven days.
    #[arg(long)]
    pub resume: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Offer {
    pub path: PathBuf,
    pub quality: Quality,
    #[serde(skip)]
    old_hash: [u8; 32],
    #[serde(skip)]
    new_hash: [u8; 32],
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Item {
    pub id: i64,
    pub path: String,
    pub current: Quality,
    pub source: &'static str,
    pub offer: Option<Offer>,
    pub applied: bool,
    pub error: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct Report {
    pub checked: usize,
    pub available: usize,
    pub applied: usize,
    pub failed: usize,
    pub skipped: usize,
    pub items: Vec<Item>,
}

pub(crate) fn tracks(db: &Db, root: &Path) -> Result<Vec<TrackRecord>> {
    let mut rows = db.all_tracks()?;
    rows.retain(|t| {
        Path::new(&t.path).strip_prefix(root).is_ok_and(|path| {
            path.components().all(|part| {
                matches!(part, Component::Normal(name) if name != ".backup" && name != ".tmp")
            })
        })
    });
    rows.sort_by_key(|t| t.id);
    Ok(rows)
}

fn key(row: &TrackRecord) -> (String, String) {
    (recording_title(&row.artist), recording_title(&row.title))
}

fn close_duration(a: Option<f64>, b: Option<f64>, config: &Config) -> bool {
    let tolerance = f64::from(config.matching.duration_tolerance_sec);
    matches!((a, b), (Some(x), Some(y)) if x > 0.0 && y > 0.0 && (x - y).abs() <= tolerance)
}

fn same_recording(a: &TrackRecord, b: &TrackRecord, config: &Config) -> bool {
    if !close_duration(a.duration_sec, b.duration_sec, config) {
        return false;
    }
    let code = |t: &TrackRecord| code_chars(&release_of(t)).collect::<String>();
    let (left, right) = (code(a), code(b));
    if !left.is_empty() && !right.is_empty() {
        return left == right;
    }
    !config.matching.require_isrc
        && a.album
            .as_ref()
            .zip(b.album.as_ref())
            .is_none_or(|(x, y)| x.trim().to_lowercase() == y.trim().to_lowercase())
        && a.track_no.zip(b.track_no).is_none_or(|(x, y)| x == y)
}

fn better(old: &Quality, new: &Quality, hi_res: bool) -> bool {
    match (old.lossless, new.lossless) {
        (false, true) => true,
        (true, false) => false,
        (true, true) => {
            hi_res
                && matches!((old.bit_depth, new.bit_depth, old.sample_rate, new.sample_rate),
                    (Some(x), Some(y), Some(a), Some(b)) if y >= x && b >= a && (y > x || b > a))
        }
        (false, false) => {
            old.container == new.container
                && matches!((old.bitrate_kbps, new.bitrate_kbps),
                    (Some(x), Some(y)) if y > x.saturating_add(1))
                && new.sample_rate >= old.sample_rate
        }
    }
}

fn audio_quality(row: &TrackRecord) -> Result<Quality> {
    let mut quality = row.quality();
    if !quality.lossless {
        // File size also counts embedded artwork and padding.
        quality.bitrate_kbps = lofty::read_from_path(&row.path)?
            .properties()
            .audio_bitrate();
    }
    Ok(quality)
}

fn checked_file(root: &Path, path: &Path) -> Result<PathBuf> {
    let relative = path.strip_prefix(root)?;
    let resolved = path.canonicalize()?;
    ensure!(
        resolved == root.canonicalize()?.join(relative),
        "ссылка в пути"
    );
    ensure!(fs::symlink_metadata(path)?.is_file(), "необычный файл");
    Ok(resolved)
}

type Index = HashMap<(String, String), Vec<TrackRecord>>;

fn catalogue(dir: &Path) -> Result<Index> {
    let scratch = Db::open_in_memory()?;
    scan_library(&scratch, dir)?;
    let mut index = Index::new();
    for row in scratch.all_tracks()? {
        let (artist, title) = key(&row);
        if !artist.is_empty() && !title.is_empty() {
            index.entry((artist, title)).or_default().push(row);
        }
    }
    for candidates in index.values_mut() {
        candidates.sort_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(index)
}

fn best(
    config: &Config,
    opts: &Options,
    dir: &Path,
    row: &TrackRecord,
    matches: &[TrackRecord],
) -> Result<Option<Offer>> {
    let path = checked_file(&config.library.path, Path::new(&row.path))?;
    let current = verify_registered(row).context("оригинал отличается от индекса")?;
    if matches.is_empty() {
        return Ok(None);
    }
    let old = audio_quality(row)?;
    let lossless = opts.lossless_only || config.download.quality_policy != QualityPolicy::Best;
    let mut winner: Option<(PathBuf, Quality)> = None;
    for file in matches {
        if (lossless && !file.lossless) || !same_recording(row, file, config) {
            continue;
        }
        let source = checked_file(dir, Path::new(&file.path))?;
        let new = audio_quality(file)?;
        if !better(&old, &new, opts.hi_res)
            || winner
                .as_ref()
                .is_some_and(|(_, q)| !quality_decision(&new, q).0.is_gt())
        {
            continue;
        }
        let probe = verify_registered(file).context("изменился файл коллекции")?;
        if probe.channels < current.channels
            || !close_duration(current.duration_sec, probe.duration_sec, config)
        {
            continue;
        }
        winner = Some((source, new));
    }
    let Some((source, quality)) = winner else {
        return Ok(None);
    };
    Ok(Some(Offer {
        old_hash: digest(&path)?,
        new_hash: digest(&source)?,
        path: source,
        quality,
    }))
}

fn fingerprint(rows: &[TrackRecord], row: &TrackRecord, settings: &[u8]) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    hash.update(settings);
    for file in std::iter::once(row).chain(rows) {
        let meta = fs::symlink_metadata(&file.path)?;
        let modified = meta.modified()?.duration_since(std::time::UNIX_EPOCH)?;
        hash.update(file.path.as_bytes());
        hash.update(modified.as_nanos().to_le_bytes());
        hash.update(meta.len().to_le_bytes());
    }
    Ok(hash.finalize().into())
}

fn eligible(row: &TrackRecord, opts: &Options) -> bool {
    let matches = |filter: &Option<String>, field: &str| {
        filter
            .as_ref()
            .is_none_or(|s| field.trim().to_lowercase() == s.trim().to_lowercase())
    };
    row.duplicate_of.is_none()
        && (!row.lossless || (!opts.lossy_only && opts.hi_res))
        && matches(&opts.artist, &row.artist)
        && matches(&opts.album, row.album.as_deref().unwrap_or_default())
}

pub(crate) fn run(pipeline: &Pipeline, opts: &Options) -> Result<Report> {
    check(pipeline.db(), pipeline.config(), opts, None)
}

pub(crate) fn check(
    db: &Db,
    config: &Config,
    opts: &Options,
    selected: Option<&BTreeMap<i64, Option<Offer>>>,
) -> Result<Report> {
    let policy = opts.original.unwrap_or(config.library.original);
    let root = &config.library.path;
    if opts.apply {
        ensure!(
            policy != Original::Delete || opts.yes,
            "для удаления нужен --yes"
        );
        install::recover(db, root)?;
    }
    let mut report = Report::default();
    let rows = tracks(db, root)?;
    let mut catalogue = None;
    for row in rows {
        if !eligible(&row, opts) || selected.is_some_and(|ids| !ids.contains_key(&row.id)) {
            continue;
        }
        if opts.limit.is_some_and(|n| report.checked >= n) {
            break;
        }
        if catalogue.is_none() {
            let dir = opts
                .from
                .as_ref()
                .or(config.library.upgrade_from.as_ref())
                .context("укажите --from DIR или library.upgrade_from для доступа к оригиналам")?
                .canonicalize()
                .context("каталог оригиналов недоступен")?;
            let library = root.canonicalize()?;
            ensure!(
                !dir.starts_with(&library) && !library.starts_with(&dir),
                "укажите отдельный каталог оригиналов вне библиотеки"
            );
            let settings = serde_json::to_vec(&(
                &dir,
                &config.matching,
                config.download.quality_policy,
                opts.lossless_only,
                opts.hi_res,
                policy,
            ))?;
            catalogue = Some((self::catalogue(&dir)?, dir, settings));
        }
        let (index, dir, settings) = catalogue.as_ref().unwrap();
        let matches = index.get(&key(&row)).map(Vec::as_slice).unwrap_or_default();
        let stamp = if opts.resume {
            fingerprint(matches, &row, settings).ok()
        } else {
            None
        };
        if let Some(hash) = stamp {
            let fresh: bool = db.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM upgrade_checks WHERE track_id=?1 AND applying=?2
                 AND fingerprint=?3 AND checked_at > unixepoch() - 604800)",
                params![row.id, opts.apply, hash.as_slice()],
                |r| r.get(0),
            )?;
            if fresh {
                report.skipped += 1;
                continue;
            }
        }
        let mut item = Item {
            id: row.id,
            path: row.path.clone(),
            current: row.quality(),
            source: "local",
            offer: None,
            applied: false,
            error: None,
        };
        let outcome = best(config, opts, dir, &row, matches).and_then(|offer| {
            if opts.apply
                && let Some(selection) = selected
            {
                ensure!(selection.get(&row.id) == Some(&offer), "план изменился");
            }
            item.offer = offer;
            if let Some(offer) = &item.offer {
                report.available += 1;
                if opts.apply {
                    install::apply(db, config, policy, &row, offer)?;
                    item.applied = true;
                    report.applied += 1;
                }
            }
            Ok(())
        });
        if let Err(err) = outcome {
            item.error = Some(format!("{err:#}"));
            report.failed += 1;
        } else if let Some(hash) = stamp {
            db.conn().execute(
                "INSERT OR REPLACE INTO upgrade_checks VALUES (?1, ?2, ?3, unixepoch())",
                params![row.id, opts.apply, hash.as_slice()],
            )?;
        }
        report.checked += 1;
        report.items.push(item);
    }
    Ok(report)
}
