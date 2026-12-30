//! Durable TUI requests. Only the worker owning the file lock may replay them.
use std::fs::{self, File};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use rusqlite::params;

use crate::config::{Config, QualityPolicy};
use crate::db::Db;
use crate::model::{Release, SourceId};
use crate::publication;

pub(crate) mod partial;
#[cfg(test)]
pub(crate) mod tests;

/// Shutdown waits for a commit in progress, never for a blocking source.
#[derive(Clone, Default)]
pub(crate) struct Session(Arc<Mutex<bool>>);

impl Session {
    pub fn close(&self) {
        *self.0.lock().unwrap_or_else(|err| err.into_inner()) = true;
    }

    pub fn write<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        let closed = self.0.lock().unwrap_or_else(|err| err.into_inner());
        ensure!(!*closed, "исполнитель остановлен");
        operation()
    }
}

pub(crate) struct Store {
    pub db: Db,
    _owner: File,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Db::open(path)?;
        let owner = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("queue.lock"))?;
        owner
            .try_lock()
            .context("не удалось занять очередь: проверьте, не запущен ли другой TUI")?;
        Ok(Self { db, _owner: owner })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Schedule {
    pub priority: i64,
    pub retries: u32,
    /// Unix milliseconds. A zero deadline means ready now.
    pub retry_at: i64,
    pub approved: bool,
}

pub(crate) fn paused(db: &Db) -> Result<bool> {
    Ok(db.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM settings WHERE key = 'queue.paused' AND value = '1')",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn set_paused(db: &Db, paused: bool) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('queue.paused', ?1)",
        [if paused { "1" } else { "0" }],
    )?;
    if paused {
        tx.execute(
            "UPDATE download_queue SET state = 'pending' WHERE state = 'running'",
            [],
        )?;
    }
    tx.commit()?;
    Ok(())
}

impl Schedule {
    /// Publication and cancellation compete for the running row. Once an
    /// intent exists, only publication recovery may decide its outcome.
    pub fn save(&self, db: &Db, id: i64, state: &str, reason: Option<&str>) -> Result<()> {
        let changed = db.conn().execute(
            "UPDATE download_queue SET state = ?2, priority = ?3, retries = ?4,
             retry_at = ?5, approved = ?6, reason = ?7
             WHERE id = ?1 AND state IN ('pending','running','paused','waiting','failed','skipped')",
            params![
                id,
                state,
                self.priority,
                self.retries,
                self.retry_at,
                self.approved,
                reason,
            ],
        )?;
        ensure!(changed == 1, "сохранение файла уже началось");
        Ok(())
    }
}

pub(crate) struct Job {
    pub schedule: Schedule,
    pub available: bool,
    pub id: i64,
    pub release: Release,
    pub policy: QualityPolicy,
    pub state: String,
    pub detail: Option<String>,
    pub size: Option<u64>,
}

// Some sources put a whole URL, a peer filename or redownload data in the ID.
// Only copy well-defined catalogue identifiers, never serialize a Candidate.
fn saved_release(release: &Release) -> Result<String> {
    let mut saved = release.clone();
    let id = &saved.source_item_id;
    let slug = id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    let stable = match saved.source {
        SourceId::Youtube => id.len() == 11 && slug,
        SourceId::Spotify => id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()),
        SourceId::Archive => id.len() <= 100 && slug,
        SourceId::Qobuz
        | SourceId::Tidal
        | SourceId::SoundCloud
        | SourceId::Deezer
        | SourceId::Beatport
        | SourceId::Jamendo => id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit()),
        _ => false,
    };
    if !stable {
        saved.source_item_id.clear();
    }
    Ok(serde_json::to_string(&saved)?)
}

pub(crate) fn matches_recording(saved: &Release, found: &Release, tolerance: u32) -> bool {
    saved.title.trim().to_lowercase() == found.title.trim().to_lowercase()
        && saved.artist.trim().to_lowercase() == found.artist.trim().to_lowercase()
        && [&saved.isrc, &saved.album]
            .into_iter()
            .zip([&found.isrc, &found.album])
            .all(|(a, b)| a.as_ref().zip(b.as_ref()).is_none_or(|(a, b)| a == b))
        && saved
            .track_no
            .zip(found.track_no)
            .is_none_or(|(a, b)| a == b)
        && saved.year.zip(found.year).is_none_or(|(a, b)| a == b)
        && saved
            .duration_sec
            .zip(found.duration_sec)
            .is_none_or(|(a, b)| (a - b).abs() <= f64::from(tolerance))
}

pub(crate) fn enqueue<'a>(
    db: &Db,
    library: &Path,
    batch: impl IntoIterator<Item = (&'a Release, QualityPolicy)>,
) -> Result<Vec<i64>> {
    let library = library.to_str().context("неверный путь библиотеки")?;
    let tx = db.transaction()?;
    let mut ids = Vec::new();
    for (release, policy) in batch {
        tx.execute(
            "INSERT INTO download_queue (library, release, policy) VALUES (?1, ?2, ?3)",
            params![library, saved_release(release)?, policy.as_str()],
        )?;
        ids.push(tx.last_insert_rowid());
    }
    tx.commit()?;
    Ok(ids)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Ticket {
    pub id: i64,
    pub run: i64,
}

pub(crate) fn begin(db: &Db, id: i64) -> Result<Ticket> {
    let run = db.conn().query_row(
        "UPDATE download_queue SET state = 'running', run = run + 1, reason = NULL
         WHERE id = ?1 AND state = 'pending'
         AND NOT EXISTS(SELECT 1 FROM settings WHERE key = 'queue.paused' AND value = '1')
         RETURNING run",
        [id],
        |row| row.get(0),
    )?;
    Ok(Ticket { id, run })
}

impl Ticket {
    pub(crate) fn reuse(self, db: &Db, track: &crate::db::TrackRecord) -> Result<()> {
        let changed = db.conn().execute(
            "UPDATE download_queue SET state = 'completed', track_id = ?3, intent = NULL
             WHERE id = ?1 AND run = ?2 AND state = 'running'
             AND EXISTS(SELECT 1 FROM tracks WHERE id = ?3 AND path = ?4 AND acquired_at = ?5)",
            params![self.id, self.run, track.id, track.path, track.acquired_at],
        )?;
        ensure!(changed == 1, "устаревшая попытка завершения загрузки");
        Ok(())
    }

    pub fn fail(self, db: &Db, skipped: bool) -> Result<()> {
        let (state, reason) = if skipped {
            (
                "skipped",
                "нет подходящего кандидата или нет согласия на lossy",
            )
        } else {
            ("failed", "не удалось получить или сохранить запись")
        };
        let changed = db.conn().execute(
            "UPDATE download_queue SET state = ?3, reason = ?4
             WHERE id = ?1 AND run = ?2 AND state = 'running'",
            params![self.id, self.run, state, reason],
        )?;
        if changed == 0 {
            // A link or registration failure leaves its own durable recovery state.
            let publishing: bool = db.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM download_queue WHERE id = ?1 AND run = ?2
                 AND state IN ('publishing','conflict'))",
                params![self.id, self.run],
                |row| row.get(0),
            )?;
            ensure!(publishing, "попытка уже завершена или устарела");
        }
        Ok(())
    }
}

pub(crate) fn restore(db: &Db, config: &Config) -> Result<Vec<Job>> {
    ensure!(
        config.download.max_concurrency > 0,
        "download.max_concurrency должен быть больше нуля"
    );
    let root = fs::canonicalize(&config.library.path).ok();
    // A pending publication must be reconciled before the network queue is built.
    if let Some(root) = &root {
        publication::recover(db, config, root)?;
        partial::clean_retired(db, root)?;
    }
    db.conn().execute(
        "UPDATE download_queue SET state = 'pending', reason = 'повторный подбор файла'
         WHERE state IN ('running','waiting')",
        [],
    )?;
    let mut stmt = db.conn().prepare(
        "SELECT q.id, q.release, q.library, q.policy, q.state, q.reason,
                t.path, t.source_id, t.size_bytes, q.priority, q.retries, q.retry_at, q.approved
         FROM download_queue q LEFT JOIN tracks t ON q.track_id = t.id
         WHERE q.state IN ('pending','paused','publishing','conflict') OR q.id IN (
            SELECT id FROM download_queue ORDER BY id DESC LIMIT 100
         ) ORDER BY q.id",
    )?;
    let mut rows = stmt.query([])?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next()? {
        let mut release: Release = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let library: String = row.get(2)?;
        let policy = match row.get::<_, String>(3)?.as_str() {
            "best" => QualityPolicy::Best,
            "lossless_only" => QualityPolicy::LosslessOnly,
            "ask" => QualityPolicy::Ask,
            _ => anyhow::bail!("неизвестная политика качества в очереди"),
        };
        let mut state: String = row.get(4)?;
        let mut detail = row.get(5)?;
        let available = root.as_deref() == Some(Path::new(&library));
        if state == "completed" {
            detail = row.get(6)?;
            if let Some(source) = row.get::<_, Option<String>>(7)? {
                release.source = SourceId::from_str(&source).unwrap_or(release.source);
            }
        } else if matches!(state.as_str(), "pending" | "paused" | "publishing") && !available {
            state = "paused".into();
            detail = Some(format!("нужна исходная библиотека: {library}"));
        } else if state == "publishing" {
            detail = Some("повтор регистрации при следующем запуске".into());
        }
        let size: Option<i64> = row.get(8)?;
        jobs.push(Job {
            schedule: Schedule {
                priority: row.get(9)?,
                retries: row.get(10)?,
                retry_at: row.get(11)?,
                approved: row.get(12)?,
            },
            available,
            id: row.get(0)?,
            release,
            policy,
            state,
            detail,
            size: size.map(u64::try_from).transpose()?,
        });
    }
    Ok(jobs)
}
