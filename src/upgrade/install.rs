use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use lofty::config::WriteOptions;
use lofty::file::TaggedFileExt;
use lofty::tag::{ItemKey, TagExt};
use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::{Offer, checked_file, close_duration};
use crate::config::{Config, Original};
use crate::db::{Db, TrackRecord};
use crate::model::Quality;
use crate::probe::probe;
use crate::publication::{digest, verify_registered};
use crate::tags::tag_type_for_container;

fn copy_tags(old: &Path, new: &Path, quality: &Quality) -> Result<()> {
    let source = lofty::read_from_path(old)?;
    let mut tag = source
        .primary_tag()
        .or_else(|| source.first_tag())
        .context("нет тегов оригинала")?
        .clone();
    tag.retain(|item| {
        item.key() != ItemKey::Comment
            || !item
                .value()
                .text()
                .is_some_and(|s| s.starts_with("maxfetch: source=lossy;"))
    });
    let target =
        tag_type_for_container(quality.container).context("формат не поддерживает теги")?;
    if tag.tag_type() != target {
        let count = tag.items().len();
        tag.re_map(target);
        ensure!(tag.items().len() == count, "не все теги можно перенести");
    }
    tag.save_to_path(new, WriteOptions::new())?;
    let saved = lofty::read_from_path(new)?;
    let saved = saved
        .tag(target)
        .context("не удалось прочитать новые теги")?;
    for item in tag.items() {
        ensure!(
            saved
                .items()
                .any(|i| i.key() == item.key() && i.value() == item.value()),
            "не сохранился тег {:?}",
            item.key()
        );
    }
    for picture in tag.pictures() {
        ensure!(
            saved.pictures().iter().any(|p| p.data() == picture.data()),
            "не сохранилась обложка"
        );
    }
    Ok(())
}

fn verify_audio(config: &Config, old: &TrackRecord, staged: &Path, offer: &Offer) -> Result<f64> {
    let audio = probe(staged)?;
    ensure!(
        audio.container == offer.quality.container
            && audio.bit_depth == offer.quality.bit_depth
            && audio.sample_rate == offer.quality.sample_rate
            && close_duration(old.duration_sec, audio.duration_sec, config),
        "изменились параметры аудио"
    );
    let output = Command::new(&config.media.ffmpeg_path)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(staged)
        .args(["-map", "0:a:0", "-progress", "pipe:1", "-f", "null", "-"])
        .output()
        .context("проверка аудио требует ffmpeg")?;
    let duration = audio.duration_sec.context("нет длительности")?;
    let decoded = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("out_time_us=")?.parse::<u64>().ok())
        .max()
        .unwrap_or(0) as f64
        / 1_000_000.0;
    ensure!(
        output.status.success() && decoded > 0.0 && (duration - decoded).abs() < 0.5,
        "не удалось декодировать весь трек"
    );
    Ok(duration)
}

fn directory(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut dir = root.to_owned();
    for part in relative.components() {
        let Component::Normal(name) = part else {
            anyhow::bail!("неверный путь в библиотеке");
        };
        dir.push(name);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        ensure!(fs::symlink_metadata(&dir)?.is_dir(), "небезопасный каталог");
    }
    Ok(dir)
}

fn vacant(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => anyhow::bail!("путь занят: {}", path.display()),
    }
}

fn same_file(a: &Path, b: &Path) -> Result<bool> {
    let a_meta = fs::symlink_metadata(a)?;
    let b_meta = fs::symlink_metadata(b)?;
    if !a_meta.is_file() || !b_meta.is_file() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(a_meta.dev() == b_meta.dev() && a_meta.ino() == b_meta.ino())
    }
    #[cfg(not(unix))]
    Ok(digest(a)? == digest(b)?)
}

#[derive(Serialize, Deserialize)]
struct Intent {
    old: PathBuf,
    new: PathBuf,
    backup: Option<PathBuf>,
    saved: PathBuf,
    staged: PathBuf,
    old_hash: [u8; 32],
    new_hash: [u8; 32],
}

impl Intent {
    fn publish(&self, keep: bool) -> Result<()> {
        ensure!(
            same_file(&self.saved, &self.old)? && digest(&self.old)? == self.old_hash,
            "оригинал изменился"
        );
        if let Some(backup) = &self.backup {
            fs::hard_link(&self.saved, backup)?;
        }
        if self.old != self.new {
            fs::hard_link(&self.staged, &self.new)?;
        }
        if !keep {
            ensure!(same_file(&self.saved, &self.old)?, "оригинал подменён");
            fs::remove_file(&self.old)?;
        }
        if self.old == self.new {
            fs::hard_link(&self.staged, &self.new)?;
        }
        ensure!(digest(&self.new)? == self.new_hash, "новый файл изменился");
        Ok(())
    }

    fn rollback(&self, root: &Path) -> Result<()> {
        for file in [&self.saved, &self.staged, &self.old, &self.new]
            .into_iter()
            .chain(&self.backup)
        {
            let parent = file.parent().context("нет каталога")?;
            ensure!(
                parent.starts_with(root) && parent.canonicalize()? == parent,
                "каталог изменился: {}",
                parent.display()
            );
        }
        ensure!(
            digest(&self.saved)? == self.old_hash,
            "изменена копия оригинала"
        );
        if self.new.try_exists()? && same_file(&self.new, &self.staged)? {
            ensure!(digest(&self.new)? == self.new_hash, "новый файл изменён");
            fs::remove_file(&self.new)?;
        }
        if !self.old.try_exists()? {
            fs::hard_link(&self.saved, &self.old)?;
        }
        ensure!(same_file(&self.old, &self.saved)?, "путь оригинала занят");
        if let Some(backup) = &self.backup
            && backup.try_exists()?
            && same_file(backup, &self.saved)?
        {
            fs::remove_file(backup)?;
        }
        Ok(())
    }

    fn cleanup(&self) {
        let _ = fs::remove_file(&self.saved);
        let _ = fs::remove_file(&self.staged);
        if let Some(dir) = self.saved.parent() {
            let _ = fs::remove_dir(dir);
        }
    }
}

// The intent disappears in the same commit as the new track. Any remaining
// intent therefore belongs to an uncommitted replacement, never a winner.
pub(super) fn recover(db: &Db, root: &Path) -> Result<()> {
    if !root.try_exists()? {
        return Ok(());
    }
    let root = root.canonicalize()?;
    let tx = db.transaction()?;
    let mut pending = Vec::new();
    {
        let mut stmt = tx.prepare("SELECT intent FROM upgrade_pending WHERE root=?1")?;
        let intents = stmt.query_map([root.to_string_lossy()], |r| r.get::<_, String>(0))?;
        for json in intents {
            let intent: Intent = serde_json::from_str(&json?)?;
            intent.rollback(&root)?;
            pending.push(intent);
        }
    }
    tx.execute(
        "DELETE FROM upgrade_pending WHERE root=?1",
        [root.to_string_lossy()],
    )?;
    tx.commit()?;
    for intent in pending {
        intent.cleanup();
    }
    Ok(())
}

pub(super) fn apply(
    db: &Db,
    config: &Config,
    policy: Original,
    row: &TrackRecord,
    offer: &Offer,
) -> Result<()> {
    let library = &config.library.path;
    let root = library.canonicalize()?;
    let path = Path::new(&row.path);
    let old = checked_file(library, path)?;
    let ext = offer.quality.container.as_str();
    let mut target = if row.container == offer.quality.container {
        path.to_owned()
    } else {
        path.with_extension(ext)
    };
    let keep = policy == Original::Keep;
    if keep && path == target {
        target.set_extension(format!("upgrade.{ext}"));
    }
    let new = root.join(target.strip_prefix(library)?);
    if new != old {
        vacant(&new)?;
    }
    let backup = if policy == Original::Backup {
        let relative = Path::new(".backup").join(old.strip_prefix(&root)?);
        directory(&root, relative.parent().unwrap())?;
        let backup = root.join(relative);
        vacant(&backup)?;
        Some(backup)
    } else {
        None
    };
    let tmp = directory(&root, Path::new(".tmp"))?;
    let dir = tempfile::tempdir_in(tmp)?;
    let staged = dir.path().join(format!("new.{ext}"));
    let saved = dir.path().join("original");
    fs::copy(&offer.path, &staged)?;
    ensure!(digest(&staged)? == offer.new_hash, "источник изменился");
    fs::set_permissions(&staged, fs::metadata(&old)?.permissions())?;
    copy_tags(&old, &staged, &offer.quality)?;
    let duration = verify_audio(config, row, &staged, offer)?;
    File::open(&staged)?.sync_all()?;
    fs::hard_link(&old, &saved)?;
    let intent = Intent {
        old,
        new,
        backup,
        saved,
        old_hash: offer.old_hash,
        new_hash: digest(&staged)?,
        staged,
    };
    let json = serde_json::to_string(&intent)?;
    db.conn().execute(
        "INSERT INTO upgrade_pending VALUES (?1, ?2, ?3)",
        params![row.id, root.to_string_lossy(), json],
    )?;
    let _ = dir.keep();
    let result = (|| -> Result<()> {
        let tx = db.transaction()?;
        ensure!(
            tx.execute(
                "DELETE FROM upgrade_pending WHERE track_id=?1 AND intent=?2",
                params![row.id, json],
            )? == 1,
            "замена уже отменена"
        );
        ensure!(
            db.track_by_path(path)?.as_ref() == Some(row),
            "индекс изменился"
        );
        if path != target {
            ensure!(
                db.track_by_path(&target)?.is_none(),
                "путь уже зарегистрирован"
            );
        }
        let q = &offer.quality;
        let size = i64::try_from(fs::metadata(&intent.staged)?.len())?;
        tx.execute(
            "UPDATE tracks SET path=?1, lossless=?2, container=?3, bit_depth=?4,
             sample_rate=?5, bitrate_kbps=?6, size_bytes=?7, duration_sec=?8,
             acquired_at=?9 WHERE id=?10",
            params![
                target.to_str().context("неверный путь файла")?,
                q.lossless,
                q.container.as_str(),
                q.bit_depth,
                q.sample_rate,
                q.bitrate_kbps,
                size,
                duration,
                chrono::Utc::now().to_rfc3339(),
                row.id,
            ],
        )?;
        if keep {
            let mut duplicate = row.clone();
            duplicate.duplicate_of = Some(row.id);
            db.insert_track(&duplicate)?;
        }
        db.log_download(row.source, Some(row.id), "upgraded", Some("local"))?;
        intent.publish(keep)?;
        let updated = db
            .track_by_path(&target)?
            .context("нет записи после замены")?;
        verify_registered(&updated).context("проверка после замены")?;
        tx.commit()?;
        Ok(())
    })();
    match result {
        Ok(()) => intent.cleanup(),
        Err(_) => recover(db, library)?,
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_recovery_restores_a_replaced_file_before_sql_commit() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let db = Db::open_in_memory().unwrap();
        let old = root.join("song.mp3");
        let tmp = directory(&root, Path::new(".tmp/upgrade")).unwrap();
        let saved = tmp.join("saved");
        let staged = tmp.join("new.mp3");
        let backup = directory(&root, Path::new(".backup"))
            .unwrap()
            .join("song.mp3");
        fs::write(&old, b"original").unwrap();
        fs::write(&staged, b"replacement").unwrap();
        fs::hard_link(&old, &saved).unwrap();
        let intent = Intent {
            old: old.clone(),
            new: old.clone(),
            backup: Some(backup.clone()),
            old_hash: digest(&saved).unwrap(),
            new_hash: digest(&staged).unwrap(),
            saved,
            staged,
        };
        let json = serde_json::to_string(&intent).unwrap();
        db.conn()
            .execute(
                "INSERT INTO upgrade_pending VALUES (1, ?1, ?2)",
                params![root.to_string_lossy(), json],
            )
            .unwrap();
        intent.publish(false).unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"replacement");
        assert_eq!(fs::read(&backup).unwrap(), b"original");
        let scan = crate::dedup::scan_library(&db, &root);
        assert!(scan.is_err(), "scan must not index uncommitted files");
        recover(&db, &root).unwrap();
        recover(&db, &root).unwrap();
        assert_eq!(fs::read(old).unwrap(), b"original");
        assert!(!backup.exists());
        assert!(!tmp.exists());
    }
}
