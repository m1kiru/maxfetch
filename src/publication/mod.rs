//! Keep the verified file in the staging directory until the database commits.
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::config::Config;
use crate::db::{Db, TrackRecord};
use crate::dedup;
use crate::model::{Candidate, Quality, SourceId};
use crate::probe::{ProbeResult, probe};
use crate::queue::Ticket;
use crate::tags::{TagMeta, write_tags};

#[cfg(test)]
mod tests;

pub(crate) const TRANSFER: &str = "audio.part";
const EXTRAS: [&str; 4] = ["cover.jpg", "cover.png", "lyrics.txt", "lyrics.lrc"];

#[derive(Serialize, Deserialize)]
struct Intent {
    directory: String,
    record: TrackRecord,
    reason: Option<String>,
    digest: [u8; 32],
    #[cfg(unix)]
    identity: (u64, u64),
}

pub(crate) struct Prepared {
    dir: TempDir,
    intent: Intent,
}

pub(crate) fn digest(path: &Path) -> Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hash.finalize().into());
        }
        hash.update(&buf[..n]);
    }
}

#[cfg(unix)]
fn identity(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

pub(crate) fn verify_registered(record: &TrackRecord) -> Option<ProbeResult> {
    let path = Path::new(&record.path);
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || record.size_bytes != Some(metadata.len()) {
        return None;
    }
    let measured = probe(path).ok()?;
    if measured.container != record.container
        || measured.bit_depth != record.bit_depth
        || measured.sample_rate != record.sample_rate
    {
        return None;
    }
    let tags = crate::tags::read_tags(path).ok()?;
    if tags.artist != record.artist || tags.title != record.title {
        return None;
    }
    if tags.album != record.album || tags.track_no != record.track_no {
        return None;
    }
    if let (Some(tag), Some(code)) = (&tags.isrc, &record.isrc)
        && tag.trim() != code
    {
        return None;
    }
    Some(measured)
}

pub(crate) fn prepare(
    dir: TempDir,
    candidate: &Candidate,
    measured: &Quality,
    target: &Path,
    reason: Option<String>,
) -> Result<Prepared> {
    let audio = dir.path().join(TRANSFER);
    ensure!(fs::symlink_metadata(&audio)?.is_file(), "необычный файл");
    let staged = audio.with_extension(measured.container.as_str());
    fs::rename(&audio, &staged)?;
    let release = &candidate.release;
    let meta = TagMeta {
        title: release.title.clone(),
        artist: release.artist.clone(),
        album: release.album.clone(),
        track_no: release.track_no,
        year: release.year,
        isrc: release.isrc.clone(),
        quality: measured.clone(),
        source: candidate.source,
        acquired_at: chrono::Utc::now().to_rfc3339(),
        quality_comment: String::new(),
    };
    write_tags(&staged, &meta)?;
    let mut record = dedup::record_from(candidate, &staged, measured, release.duration_sec);
    record.path = target.to_str().context("неверный путь файла")?.to_owned();
    let intent = Intent {
        directory: dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        record,
        reason,
        digest: digest(&staged)?,
        #[cfg(unix)]
        identity: identity(&fs::metadata(&staged)?),
    };
    Ok(Prepared { dir, intent })
}

impl Intent {
    fn staged(&self, dir: &Path) -> PathBuf {
        dir.join(TRANSFER)
            .with_extension(self.record.container.as_str())
    }

    fn save(&self, db: &Db, ticket: Ticket) -> Result<()> {
        let updated = db.conn().execute(
            "UPDATE download_queue SET state = 'publishing', intent = ?3
             WHERE id = ?1 AND run = ?2 AND state = 'running'",
            params![ticket.id, ticket.run, serde_json::to_string(self)?],
        )?;
        ensure!(updated == 1, "устаревшая попытка сохранения");
        Ok(())
    }

    fn check_index(&self, db: &Db) -> Result<()> {
        let indexed: bool = db.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM tracks WHERE path = ?1)",
            [&self.record.path],
            |row| row.get(0),
        )?;
        ensure!(!indexed, "путь уже зарегистрирован: {}", self.record.path);
        Ok(())
    }

    fn link(&self, dir: &Path) -> Result<()> {
        // Unlike rename, hard_link cannot replace even a racing destination.
        fs::hard_link(self.staged(dir), &self.record.path)
            .with_context(|| format!("не удалось создать файл: {}", self.record.path))
    }

    fn register(&self, config: &Config, db: &Db, ticket: Option<Ticket>) -> Result<()> {
        let tx = db.transaction()?;
        let (_, track) =
            dedup::register_record(config, db, &tx, &self.record, self.reason.as_deref())?;
        if let Some(ticket) = ticket {
            let updated = tx.execute(
                "UPDATE download_queue SET state = 'completed', track_id = ?3, intent = NULL
                 WHERE id = ?1 AND run = ?2 AND state = 'publishing'",
                params![ticket.id, ticket.run, track],
            )?;
            ensure!(updated == 1, "устаревшая попытка регистрации");
        }
        tx.commit()?;
        Ok(())
    }

    fn extras(&self, dir: &Path) {
        let target = Path::new(&self.record.path);
        if self.record.source == SourceId::Youtube
            && let Err(error) = crate::youtube::move_sidecar(&dir.join(TRANSFER), target)
        {
            tracing::warn!(%error, "failed to relocate youtube metadata");
        }
        if self.record.source == SourceId::Soulseek {
            for name in EXTRAS {
                let src = dir.join(name);
                if src.is_file()
                    && let Err(error) = fs::hard_link(&src, target.with_file_name(name))
                {
                    tracing::warn!(%error, "failed to save soulseek extra");
                }
            }
        }
    }

    fn reconcile(&self, root: &Path) -> Result<PathBuf> {
        let name = Path::new(&self.directory);
        ensure!(
            matches!(name.components().next(), Some(Component::Normal(_)))
                && name.components().count() == 1,
            "неверный временный каталог"
        );
        let dir = root.join(".tmp").join(name);
        if dir.try_exists()? {
            ensure!(fs::canonicalize(&dir)? == dir, "временный каталог заменён");
        }
        let staged = self.staged(&dir);
        let target = Path::new(&self.record.path);
        let parent = target.parent().context("отсутствует каталог файла")?;
        ensure!(
            fs::canonicalize(parent)?.starts_with(root),
            "другая библиотека"
        );
        let (path, metadata) = match fs::symlink_metadata(target) {
            Ok(metadata) => (target, metadata),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                (staged.as_path(), fs::symlink_metadata(&staged)?)
            }
            Err(err) => return Err(err.into()),
        };
        ensure!(metadata.is_file(), "ожидался обычный файл");
        #[cfg(unix)]
        ensure!(identity(&metadata) == self.identity, "файл заменён");
        ensure!(digest(path)? == self.digest, "файл изменён");
        if path == staged {
            self.link(&dir)?;
        } else if staged.try_exists()? {
            // Cleanup must not unlink somebody else's file at the old staging path.
            let other = fs::symlink_metadata(&staged)?;
            ensure!(other.is_file(), "временный файл заменён");
            #[cfg(unix)]
            ensure!(identity(&other) == self.identity, "временный файл заменён");
            #[cfg(not(unix))]
            ensure!(digest(&staged)? == self.digest, "временный файл изменён");
        }
        Ok(dir)
    }
}

impl Prepared {
    // There is no await point between saving intent and committing the receipt.
    pub fn publish(self, config: &Config, db: &Db, ticket: Option<Ticket>) -> Result<()> {
        let Self { dir, intent } = self;
        if let Some(ticket) = ticket {
            intent.save(db, ticket)?;
        }
        let linked = intent.check_index(db).and_then(|_| intent.link(dir.path()));
        if let Err(err) = linked {
            if let Some(ticket) = ticket {
                conflict(db, ticket)?;
            }
            return Err(err);
        }
        intent.extras(dir.path());
        if let Err(err) = intent.register(config, db, ticket) {
            if ticket.is_some() {
                let _ = dir.keep();
            }
            return Err(err);
        }
        Ok(())
    }
}

fn conflict(db: &Db, ticket: Ticket) -> Result<()> {
    db.conn().execute(
        "UPDATE download_queue SET state = 'conflict', reason = 'проверьте файл в библиотеке'
         WHERE id = ?1 AND run = ?2 AND state = 'publishing'",
        params![ticket.id, ticket.run],
    )?;
    Ok(())
}

pub(crate) fn recover(db: &Db, config: &Config, root: &Path) -> Result<()> {
    let mut stmt = db.conn().prepare(
        "SELECT id, run, intent FROM download_queue WHERE state = 'publishing' AND library = ?1",
    )?;
    let pending = stmt
        .query_map(
            [root.to_str().context("неверный путь библиотеки")?],
            |row| {
                let ticket = Ticket {
                    id: row.get(0)?,
                    run: row.get(1)?,
                };
                Ok((ticket, row.get::<_, String>(2)?))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (ticket, encoded) in pending {
        let Ok(intent) = serde_json::from_str::<Intent>(&encoded) else {
            conflict(db, ticket)?;
            continue;
        };
        match intent.check_index(db).and_then(|_| intent.reconcile(root)) {
            Ok(dir) => {
                intent.extras(&dir);
                if let Err(error) = intent.register(config, db, Some(ticket)) {
                    tracing::warn!(%error, job = ticket.id, "registration remains pending");
                    continue;
                }
                let _ = fs::remove_file(intent.staged(&dir));
                let _ = fs::remove_dir(dir);
            }
            Err(error) => {
                tracing::warn!(%error, job = ticket.id, "cannot verify interrupted publication");
                conflict(db, ticket)?;
            }
        }
    }
    Ok(())
}
