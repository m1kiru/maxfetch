//! Only the current queue run can extend or retire a saved HTTP prefix.
use std::fs::{self, File, Metadata};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Db, Session, Ticket};

pub(crate) type Fingerprint = [u8; 32];

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    name: String,
    object: Fingerprint,
    validator: Fingerprint,
    total: u64,
    offset: u64,
    digest: Fingerprint,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
}

#[cfg(unix)]
fn identity(meta: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

impl Checkpoint {
    fn read(db: &Db, id: i64) -> Result<Option<serde_json::Result<Self>>> {
        let data: Option<String> = db
            .conn()
            .query_row(
                "SELECT checkpoint FROM download_parts WHERE job_id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(data.map(|value| serde_json::from_str(&value)))
    }

    fn matches(&self, meta: &Metadata) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if identity(meta) != self.identity || meta.nlink() != 1 {
                return false;
            }
        }
        meta.is_file() && meta.len() == self.offset && meta.modified().ok() == Some(self.modified)
    }

    fn path(&self, library: &Path) -> Option<PathBuf> {
        let name = Path::new(&self.name);
        if !self.name.starts_with("maxfetch-")
            || !self.name.ends_with(".part")
            || !name.components().eq([Component::Normal(name.as_os_str())])
        {
            return None;
        }
        let path = library.join(".tmp").join(name);
        self.matches(&fs::symlink_metadata(&path).ok()?)
            .then_some(path)
    }
}

pub(crate) fn discard(db: &Db, library: &Path, id: i64) -> Result<bool> {
    if let Some(Ok(saved)) = Checkpoint::read(db, id)?
        && let Some(path) = saved.path(library)
    {
        fs::remove_file(path)?;
    }
    forget(db, id)
}

fn forget(db: &Db, id: i64) -> Result<bool> {
    let removed = db
        .conn()
        .execute("DELETE FROM download_parts WHERE job_id = ?1", [id])?;
    Ok(removed != 0)
}

// Shutdown can fall between committing a cancellation and removing its prefix.
pub(super) fn clean_retired(db: &Db, library: &Path) -> Result<()> {
    let mut stmt = db.conn().prepare(
        "SELECT p.job_id FROM download_parts p JOIN download_queue q ON q.id = p.job_id
         WHERE q.library = ?1 AND (q.state IN ('cancelled','completed') OR
           (q.state = 'skipped' AND q.reason = 'отказ от lossy'))",
    )?;
    let ids = stmt
        .query_map([library.to_string_lossy()], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        if let Err(error) = discard(db, library, id) {
            tracing::warn!(id, %error, "не удалось убрать часть завершённой загрузки");
        }
    }
    Ok(())
}

pub(crate) struct Slot<'a> {
    pub db: &'a Db,
    pub session: &'a Session,
    pub library: &'a Path,
    pub ticket: Ticket,
}

impl Slot<'_> {
    fn write<T>(&self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        self.session.write(|| {
            let running: bool = self.db.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM download_queue
                 WHERE id = ?1 AND run = ?2 AND state = 'running')",
                params![self.ticket.id, self.ticket.run],
                |row| row.get(0),
            )?;
            ensure!(running, "передача остановлена");
            action()
        })
    }

    pub fn clear(&self) -> Result<bool> {
        self.write(|| discard(self.db, self.library, self.ticket.id))
    }

    pub fn reopen(
        &self,
        key: Fingerprint,
        restart: impl FnOnce(&'static str),
    ) -> Result<Option<Part>> {
        let Some(saved) = Checkpoint::read(self.db, self.ticket.id)? else {
            if self.ticket.run > 1 {
                restart("нет сохранённой части");
            }
            return Ok(None);
        };
        let reason = match saved {
            Ok(saved) if saved.object != key => {
                self.clear()?;
                "другой файл или формат"
            }
            Ok(saved) if saved.offset == 0 || saved.offset >= saved.total => {
                self.clear()?;
                "нет подходящей части"
            }
            data => {
                if let Ok(saved) = data
                    && let Some(part) = Part::verify(self.library, saved)
                {
                    return Ok(Some(part));
                }
                // Unknown ownership: drop the receipt, never the file.
                self.write(|| forget(self.db, self.ticket.id))?;
                "часть не прошла проверку"
            }
        };
        restart(reason);
        Ok(None)
    }

    pub fn create(&self, key: Fingerprint, tag: Fingerprint, total: u64) -> Result<Part> {
        self.write(|| {
            let tmp = tempfile::Builder::new()
                .prefix("maxfetch-")
                .suffix(".part")
                .tempfile_in(self.library.join(".tmp"))?;
            let meta = tmp.as_file().metadata()?;
            let saved = Checkpoint {
                name: tmp
                    .path()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                object: key,
                validator: tag,
                total,
                offset: 0,
                digest: Sha256::digest([]).into(),
                modified: meta.modified()?,
                #[cfg(unix)]
                identity: identity(&meta),
            };
            self.db.conn().execute(
                "INSERT INTO download_parts (job_id, checkpoint) VALUES (?1, ?2)",
                params![self.ticket.id, serde_json::to_string(&saved)?],
            )?;
            let (file, _) = tmp.keep()?;
            Ok(Part {
                file,
                saved,
                hash: Sha256::new(),
            })
        })
    }
}

pub(crate) struct Part {
    file: File,
    saved: Checkpoint,
    hash: Sha256,
}

impl Part {
    fn verify(library: &Path, saved: Checkpoint) -> Option<Self> {
        let path = saved.path(library)?;
        let mut file = File::options().read(true).append(true).open(path).ok()?;
        if !saved.matches(&file.metadata().ok()?) {
            return None;
        }
        let mut hash = Sha256::new();
        let mut buf = [0; 64 * 1024];
        loop {
            let n = file.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        let digest: Fingerprint = hash.clone().finalize().into();
        (digest == saved.digest).then_some(Self { file, saved, hash })
    }

    pub fn offset(&self) -> u64 {
        self.saved.offset
    }

    pub fn total(&self) -> u64 {
        self.saved.total
    }

    pub fn tag(&self) -> Fingerprint {
        self.saved.validator
    }

    pub fn append(&mut self, slot: &Slot<'_>, bytes: &[u8]) -> Result<()> {
        ensure!(
            bytes.len() as u64 <= self.total() - self.offset(),
            "лишние байты"
        );
        slot.write(|| {
            ensure!(self.saved.matches(&self.file.metadata()?), "часть заменена");
            self.file.write_all(bytes)?;
            self.hash.update(bytes);
            self.saved.offset += bytes.len() as u64;
            self.saved.modified = self.file.metadata()?.modified()?;
            self.saved.digest = self.hash.clone().finalize().into();
            let updated = slot.db.conn().execute(
                "UPDATE download_parts SET checkpoint = ?1 WHERE job_id = ?2",
                params![serde_json::to_string(&self.saved)?, slot.ticket.id],
            )?;
            ensure!(updated == 1, "задание потеряло сохранённую часть");
            Ok(())
        })
    }

    pub fn finish(self, slot: &Slot<'_>, dest: &Path) -> Result<()> {
        ensure!(self.offset() == self.total(), "неполный ответ сервера");
        drop(self.file);
        slot.write(|| {
            let path = self.saved.path(slot.library).context("часть заменена")?;
            fs::rename(path, dest)?;
            forget(slot.db, slot.ticket.id)?;
            Ok(())
        })
    }
}
