use std::path::Path;

use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::matching::match_key;
use crate::model::{Container, Quality, Release, SourceId};

/// A track row in the local library state.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TrackRecord {
    pub id: i64,
    pub isrc: Option<String>,
    pub match_key: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub track_no: Option<u32>,
    pub duration_sec: Option<f64>,
    pub lossless: bool,
    pub container: Container,
    pub bit_depth: Option<u8>,
    pub sample_rate: Option<u32>,
    pub bitrate_kbps: Option<u32>,
    pub size_bytes: Option<u64>,
    pub path: String,
    pub source: SourceId,
    pub acquired_at: String,
    pub duplicate_of: Option<i64>,
}

impl TrackRecord {
    /// Качество записи в терминах модели [`Quality`].
    ///
    /// Используется для сравнения файлов при дедупликации: два файла считаются
    /// неотличимыми, когда их [`Quality`] совпадает по `lossless`, `bit_depth`,
    /// `sample_rate` и `bitrate_kbps` (контейнер в сравнении не участвует,
    /// см. [`same_quality`]).
    pub fn quality(&self) -> Quality {
        Quality {
            lossless: self.lossless,
            container: self.container,
            bit_depth: self.bit_depth,
            sample_rate: self.sample_rate,
            bitrate_kbps: self.bitrate_kbps,
        }
    }
}

/// A group of duplicate tracks: one canonical winner and the tracks that lost to it.
#[derive(Clone, Debug, PartialEq)]
pub struct DuplicateGroup {
    pub winner: TrackRecord,
    pub losers: Vec<TrackRecord>,
    /// `true`, когда хотя бы один проигравший неотличим по качеству от
    /// победителя (см. [`DuplicateGroup::indistinguishable_losers`]).
    ///
    /// Такой группе нельзя доверять автоматическое удаление: если два файла
    /// звучат одинаково, выбор «победителя» произволен, а удаление неотличимой
    /// копии необратимо. Поэтому `plan_deletion` (Task 12) обязан исключать
    /// конфликтные группы из автоудаления и требовать ручного решения.
    pub conflict: bool,
}

impl DuplicateGroup {
    /// Проигравшие, качество которых неотличимо от качества победителя.
    ///
    /// Неотличимость определяется теми же правилами, что и [`same_quality`]:
    /// совпадают `lossless`, `bit_depth`, `sample_rate` и `bitrate_kbps`
    /// (поле `container` не сравнивается). Возвращает пустой вектор, когда все
    /// проигравшие строго хуже победителя, и `conflict` тогда равен `false`.
    pub fn indistinguishable_losers(&self) -> Vec<&TrackRecord> {
        self.losers
            .iter()
            .filter(|loser| same_quality(&self.winner, loser))
            .collect()
    }
}

/// SQLite-backed library state.
pub struct Db {
    conn: Connection,
}

const SCHEMA_VERSION: i64 = 4;

const TRACK_COLUMNS: &str = "id, isrc, match_key, title, artist, album, track_no, \
    duration_sec, lossless, container, bit_depth, sample_rate, bitrate_kbps, \
    size_bytes, path, source_id, acquired_at, duplicate_of";

impl Db {
    /// Open the database file, creating parent directories and running migrations.
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("creating parent directories for {}", path.display())
                })?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        let db = Db { conn };
        db.prepare()?;
        db.migrate()?;
        Ok(db)
    }

    /// Each parallel transfer needs a private connection, not another migration.
    pub(crate) fn for_worker(&self) -> Result<Self> {
        let path = self.conn.path().context("нет пути к базе данных")?;
        if path.is_empty() {
            return Self::open_in_memory();
        }
        let db = Self {
            conn: Connection::open(path)?,
        };
        db.prepare()?;
        Ok(db)
    }

    /// Open an in-memory database, used by tests.
    pub fn open_in_memory() -> Result<Db> {
        let conn = Connection::open_in_memory().context("opening in-memory database")?;
        let db = Db { conn };
        db.prepare()?;
        db.migrate()?;
        Ok(db)
    }

    /// Прямой доступ к лежащему в основе [`Connection`].
    ///
    /// Нужен вызывающему коду, который строит свои запросы внутри транзакции:
    /// [`Transaction`] реализует `Deref<Target = Connection>`, поэтому запросы
    /// можно выполнять как на транзакции, так и на самом соединении. Не
    /// используйте это для обхода инвариантов схемы.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Начать транзакцию в режиме `BEGIN IMMEDIATE`.
    ///
    /// Единственный будущий писатель таблицы `tracks` — `dedup::register`
    /// (Task 12), и его шаги обязаны быть атомарны: ISRC lookup, match_key
    /// lookup, сравнение качеств, вставка и простановка `duplicate_of` должны
    /// либо примениться целиком, либо не примениться вовсе. Иначе при
    /// параллельном запуске два процесса могут одновременно решить, что оба
    /// файла канонические, и `tracks` получит двух «победителей».
    ///
    /// `IMMEDIATE` берёт блокировку записи сразу при старте, а не при первом
    /// `INSERT`: этого требует пункт 7.9 спеки (никакого «upgrade» блокировки
    /// посреди чтения). Возвращённая транзакция откатывается при `drop`, если
    /// её не закоммитить явно.
    pub fn transaction(&self) -> Result<Transaction<'_>> {
        Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .context("starting IMMEDIATE transaction")
    }

    fn prepare(&self) -> Result<()> {
        self.conn
            .pragma_update(None, "foreign_keys", true)
            .context("enabling foreign_keys")?;
        // `PRAGMA journal_mode` returns a row, so it cannot go through `pragma_update`.
        let _: String = self
            .conn
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .context("enabling WAL")?;
        Ok(())
    }

    /// Create the schema (or upgrade it in place) and record the schema version.
    pub fn migrate(&self) -> Result<()> {
        let tx = self.transaction()?;
        // SQLite cannot extend the old state CHECK constraint with ALTER COLUMN.
        let upgrade_queue: bool = tx.query_row(
            "SELECT count(*) > 0 AND sum(name = 'priority') = 0
             FROM pragma_table_info('download_queue')",
            [],
            |row| row.get(0),
        )?;
        if upgrade_queue {
            tx.execute("ALTER TABLE download_queue RENAME TO queue_v2", [])?;
        }
        self.conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS tracks (
               id            INTEGER PRIMARY KEY,
               isrc          TEXT,
               match_key     TEXT NOT NULL,
               title         TEXT NOT NULL,
               artist        TEXT NOT NULL,
               album         TEXT,
               track_no      INTEGER,
               duration_sec  REAL,
               lossless      INTEGER NOT NULL,
               container     TEXT NOT NULL,
               bit_depth     INTEGER,
               sample_rate   INTEGER,
               bitrate_kbps  INTEGER,
               size_bytes    INTEGER,
               path          TEXT NOT NULL UNIQUE,
               source_id     TEXT NOT NULL,
               acquired_at   TEXT NOT NULL,
               duplicate_of  INTEGER REFERENCES tracks(id) ON DELETE SET NULL
             );
             CREATE INDEX IF NOT EXISTS idx_tracks_isrc     ON tracks(isrc);
             CREATE INDEX IF NOT EXISTS idx_tracks_matchkey ON tracks(match_key);
             CREATE INDEX IF NOT EXISTS idx_tracks_dup      ON tracks(duplicate_of);
             CREATE TABLE IF NOT EXISTS upgrade_checks (
               track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
               applying INTEGER NOT NULL,
               fingerprint BLOB NOT NULL,
               checked_at INTEGER NOT NULL,
               PRIMARY KEY (track_id, applying)
             );
             CREATE TABLE IF NOT EXISTS upgrade_pending (
               track_id INTEGER PRIMARY KEY,
               root TEXT NOT NULL,
               intent TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS releases (
               key        TEXT PRIMARY KEY,
               match_key  TEXT NOT NULL,
               source_id  TEXT NOT NULL,
               payload    TEXT NOT NULL,
               fetched_at TEXT NOT NULL,
               expires_at TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS downloads (
               id         INTEGER PRIMARY KEY,
               track_id   INTEGER REFERENCES tracks(id) ON DELETE SET NULL,
               source_id  TEXT NOT NULL,
               state      TEXT NOT NULL,
               reason     TEXT,
               started_at TEXT,
               ended_at   TEXT
             );
             CREATE TABLE IF NOT EXISTS download_queue (
               id          INTEGER PRIMARY KEY,
               library     TEXT NOT NULL,
               release     TEXT NOT NULL,
               policy      TEXT NOT NULL CHECK(policy IN ('best','lossless_only','ask')),
               state       TEXT NOT NULL DEFAULT 'pending'
                           CHECK(state IN ('pending','running','paused','publishing',
                                           'completed','skipped','failed','conflict',
                                           'waiting','cancelled')),
               priority    INTEGER NOT NULL DEFAULT 0,
               retries     INTEGER NOT NULL DEFAULT 0,
               retry_at    INTEGER NOT NULL DEFAULT 0,
               approved    INTEGER NOT NULL DEFAULT 0,
               run         INTEGER NOT NULL DEFAULT 0,
               reason      TEXT,
               intent      TEXT,
               track_id    INTEGER REFERENCES tracks(id) ON DELETE SET NULL
             );
             CREATE TABLE IF NOT EXISTS download_parts (
               job_id INTEGER PRIMARY KEY REFERENCES download_queue(id) ON DELETE CASCADE,
               checkpoint TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .context("creating schema")?;

        if upgrade_queue {
            tx.execute_batch(
                "INSERT INTO download_queue (id, library, release, policy, state, run, reason, intent, track_id)
                 SELECT id, library, release, policy, state, run, reason, intent, track_id FROM queue_v2;
                 DROP TABLE queue_v2;",
            )?;
        }

        // In-place upgrade: an older `releases` table has no `expires_at` column.
        if !self.releases_has_expires_at()? {
            self.conn
                .execute(
                    "ALTER TABLE releases ADD COLUMN expires_at TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .context("adding releases.expires_at column")?;
        }

        let recorded: Option<i64> = self
            .conn
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
                row.get(0)
            })
            .optional()
            .context("reading schema version")?;
        if recorded.is_none() {
            self.conn
                .execute(
                    "INSERT INTO schema_version (version) VALUES (?1)",
                    params![SCHEMA_VERSION],
                )
                .context("recording schema version")?;
        } else if recorded < Some(SCHEMA_VERSION) {
            tx.execute("UPDATE schema_version SET version = ?1", [SCHEMA_VERSION])?;
        }
        tx.commit().context("committing schema migration")
    }

    fn releases_has_expires_at(&self) -> Result<bool> {
        let mut stmt = self
            .conn
            .prepare("PRAGMA table_info(releases)")
            .context("inspecting releases table")?;
        let mut rows = stmt.query([]).context("reading releases columns")?;
        while let Some(row) = rows.next().context("reading releases column row")? {
            let name: String = row.get("name").context("reading releases column name")?;
            if name == "expires_at" {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Insert a track, returning its new row id. Fails on a duplicate `path`.
    pub fn insert_track(&self, record: &TrackRecord) -> Result<i64> {
        self.conn
            .execute(
                "INSERT INTO tracks (isrc, match_key, title, artist, album, track_no, \
                 duration_sec, lossless, container, bit_depth, sample_rate, bitrate_kbps, \
                 size_bytes, path, source_id, acquired_at, duplicate_of) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    record.isrc,
                    record.match_key,
                    record.title,
                    record.artist,
                    record.album,
                    record.track_no,
                    record.duration_sec,
                    record.lossless,
                    record.container.as_str(),
                    record.bit_depth,
                    record.sample_rate,
                    record.bitrate_kbps,
                    record.size_bytes.map(|v| v as i64),
                    record.path,
                    record.source.as_str(),
                    record.acquired_at,
                    record.duplicate_of,
                ],
            )
            .map_err(anyhow::Error::from)?;
        Ok(self.conn.last_insert_rowid())
    }

    pub(crate) fn track_by_path(&self, path: &Path) -> Result<Option<TrackRecord>> {
        let path = path.to_str().context("неверный путь файла")?;
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {TRACK_COLUMNS} FROM tracks WHERE path = ?1"),
                [path],
                track_from_row,
            )
            .optional()?)
    }

    pub fn find_by_isrc(&self, isrc: &str) -> Result<Vec<TrackRecord>> {
        self.query_tracks(
            &format!("SELECT {TRACK_COLUMNS} FROM tracks WHERE isrc = ?1"),
            params![isrc],
        )
    }

    pub fn find_by_match_key(&self, key: &str) -> Result<Vec<TrackRecord>> {
        self.query_tracks(
            &format!("SELECT {TRACK_COLUMNS} FROM tracks WHERE match_key = ?1"),
            params![key],
        )
    }

    pub fn all_tracks(&self) -> Result<Vec<TrackRecord>> {
        self.query_tracks(&format!("SELECT {TRACK_COLUMNS} FROM tracks"), [])
    }

    fn query_tracks(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<TrackRecord>> {
        let mut stmt = self.conn.prepare(sql).context("preparing track query")?;
        let rows = stmt
            .query_map(params, track_from_row)
            .context("querying tracks")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("reading tracks")
    }

    /// Mark `loser_id` as a duplicate of `winner_id`.
    pub fn set_duplicate_of(&self, loser_id: i64, winner_id: i64) -> Result<()> {
        self.conn
            .execute(
                "UPDATE tracks SET duplicate_of = ?1 WHERE id = ?2",
                params![winner_id, loser_id],
            )
            .context("setting duplicate_of")?;
        Ok(())
    }

    /// All duplicate groups, one per winner, with the losers that point at it.
    pub fn duplicate_groups(&self) -> Result<Vec<DuplicateGroup>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {TRACK_COLUMNS} FROM tracks WHERE duplicate_of IS NOT NULL ORDER BY duplicate_of, id"
            ))
            .context("preparing duplicate query")?;
        let losers = stmt
            .query_map([], track_from_row)
            .context("querying duplicates")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("reading duplicates")?;

        let mut groups: Vec<DuplicateGroup> = Vec::new();
        for loser in losers {
            let winner_id = loser.duplicate_of.expect("loser has duplicate_of");
            match groups.last_mut() {
                Some(group) if group.winner.id == winner_id => group.losers.push(loser),
                _ => {
                    let Some(winner) = self.track_by_id(winner_id)? else {
                        continue;
                    };
                    groups.push(DuplicateGroup {
                        winner,
                        losers: vec![loser],
                        conflict: false,
                    });
                }
            }
        }
        for group in &mut groups {
            // Конфликт — когда ХОТЯ БЫ ОДИН проигравший неотличим по качеству
            // от победителя: `plan_deletion` обязан исключать такую группу из
            // автоудаления целиком (спека §7.6.5).
            group.conflict = group
                .losers
                .iter()
                .any(|loser| same_quality(&group.winner, loser));
        }
        Ok(groups)
    }

    fn track_by_id(&self, id: i64) -> Result<Option<TrackRecord>> {
        self.conn
            .query_row(
                &format!("SELECT {TRACK_COLUMNS} FROM tracks WHERE id = ?1"),
                params![id],
                track_from_row,
            )
            .optional()
            .context("loading track by id")
    }

    /// Delete a track row. Never touches the file on disk.
    ///
    /// Входящие ссылки обнуляются явно, а не только через `ON DELETE SET NULL`
    /// из DDL: `CREATE TABLE IF NOT EXISTS` не меняет уже существующую таблицу,
    /// поэтому в базах, созданных до этой правки, каскада нет. Явный `UPDATE`
    /// делает удаление безопасным для обоих случаев.
    pub fn delete_track(&self, id: i64) -> Result<()> {
        // Проигравшие, ссылавшиеся на удаляемый трек, становятся каноническими
        // вместо падения на нарушении внешнего ключа.
        self.conn
            .execute(
                "UPDATE tracks SET duplicate_of = NULL WHERE duplicate_of = ?1",
                params![id],
            )
            .context("clearing duplicate_of references")?;
        self.conn
            .execute("DELETE FROM tracks WHERE id = ?1", params![id])
            .context("deleting track")?;
        Ok(())
    }

    /// Append a download journal entry.
    pub fn log_download(
        &self,
        source: SourceId,
        track_id: Option<i64>,
        state: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO downloads (track_id, source_id, state, reason) VALUES (?1, ?2, ?3, ?4)",
                params![track_id, source.as_str(), state, reason],
            )
            .context("logging download")?;
        Ok(())
    }

    /// Upsert a release into the metadata cache, refreshing its 7-day TTL.
    pub fn upsert_release(&self, release: &Release) -> Result<()> {
        let key = match_key(release);
        let payload = serde_json::to_string(release).context("serializing release")?;
        let now = Utc::now();
        let fetched_at = now.to_rfc3339();
        let expires_at = (now + Duration::days(7)).to_rfc3339();
        self.conn
            .execute(
                "INSERT INTO releases (key, match_key, source_id, payload, fetched_at, expires_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT(key) DO UPDATE SET \
                   source_id = excluded.source_id, \
                   payload = excluded.payload, \
                   fetched_at = excluded.fetched_at, \
                   expires_at = excluded.expires_at",
                params![
                    key,
                    key,
                    release.source.as_str(),
                    payload,
                    fetched_at,
                    expires_at
                ],
            )
            .context("upserting release")?;
        Ok(())
    }

    /// Read a cached release by key, or `None` when it is absent.
    pub fn get_release(&self, key: &str) -> Result<Option<Release>> {
        let payload: Option<String> = self
            .conn
            .query_row(
                "SELECT payload FROM releases WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .context("reading cached release")?;
        match payload {
            Some(json) => Ok(Some(
                serde_json::from_str(&json).context("deserializing release")?,
            )),
            None => Ok(None),
        }
    }

    /// True only when a cache row exists and its `expires_at` is later than now.
    pub fn release_is_fresh(&self, key: &str) -> Result<bool> {
        let expires_at: Option<String> = self
            .conn
            .query_row(
                "SELECT expires_at FROM releases WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .context("reading release expiry")?;
        Ok(match expires_at {
            // RFC 3339 UTC timestamps compare lexicographically.
            Some(expires) => expires.as_str() > Utc::now().to_rfc3339().as_str(),
            None => false,
        })
    }
}

fn track_from_row(row: &Row<'_>) -> rusqlite::Result<TrackRecord> {
    let container_str: String = row.get("container")?;
    let container = Container::from_ext(&container_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown container {container_str:?}").into(),
        )
    })?;
    let source_str: String = row.get("source_id")?;
    let source = SourceId::from_str(&source_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown source {source_str:?}").into(),
        )
    })?;
    Ok(TrackRecord {
        id: row.get("id")?,
        isrc: row.get("isrc")?,
        match_key: row.get("match_key")?,
        title: row.get("title")?,
        artist: row.get("artist")?,
        album: row.get("album")?,
        track_no: row.get("track_no")?,
        duration_sec: row.get("duration_sec")?,
        lossless: row.get::<_, i64>("lossless")? != 0,
        container,
        bit_depth: row.get("bit_depth")?,
        sample_rate: row.get("sample_rate")?,
        bitrate_kbps: row.get("bitrate_kbps")?,
        size_bytes: row.get::<_, Option<i64>>("size_bytes")?.map(|v| v as u64),
        path: row.get("path")?,
        source,
        acquired_at: row.get("acquired_at")?,
        duplicate_of: row.get("duplicate_of")?,
    })
}

/// Two tracks have indistinguishable quality when lossless, bit depth, sample
/// rate and bitrate all match. The container is deliberately not compared: a
/// FLAC and a WAV of the same PCM stream are indistinguishable audio-wise.
fn same_quality(a: &TrackRecord, b: &TrackRecord) -> bool {
    let (qa, qb) = (a.quality(), b.quality());
    qa.lossless == qb.lossless
        && qa.bit_depth == qb.bit_depth
        && qa.sample_rate == qb.sample_rate
        && qa.bitrate_kbps == qb.bitrate_kbps
}
