use super::*;
use crate::config::QualityPolicy;
use crate::model::{Container, Locator};
use crate::queue::{self, tests::release};

fn pending(root: &Path) -> (Db, Config, Ticket, Prepared) {
    let db = Db::open(&root.join("state.db")).unwrap();
    let mut config = Config::default();
    config.library.path = root.to_owned();
    let release = release();
    let id = queue::enqueue(&db, root, [(&release, QualityPolicy::Best)]).unwrap()[0];
    let ticket = queue::begin(&db, id).unwrap();
    let quality = Quality {
        container: Container::Flac,
        lossless: true,
        bit_depth: Some(16),
        sample_rate: Some(44100),
        bitrate_kbps: None,
    };
    let candidate = Candidate {
        release,
        source: SourceId::Bandcamp,
        quality: quality.clone(),
        size_bytes: None,
        locator: Locator::Bandcamp {
            url: "https://example.org/audio?key=private".into(),
            encoding: "flac".into(),
        },
    };
    fs::create_dir(root.join(".tmp")).unwrap();
    let dir = tempfile::tempdir_in(root.join(".tmp")).unwrap();
    fs::copy(
        "tests/fixtures/probe/sine_44100_s16.flac",
        dir.path().join(TRANSFER),
    )
    .unwrap();
    let ready = prepare(dir, &candidate, &quality, &root.join("track.flac"), None).unwrap();
    (db, config, ticket, ready)
}

#[test]
fn interrupted_publication_finishes_exactly_once_without_network() {
    for linked in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (db, config, ticket, ready) = pending(root.path());
        ready.intent.save(&db, ticket).unwrap();
        let encoded = serde_json::to_string(&ready.intent).unwrap();
        assert!(!encoded.contains("private"));
        if linked {
            ready.intent.link(ready.dir.path()).unwrap();
        }
        let _ = ready.dir.keep();
        drop(db);
        for _ in 0..2 {
            let db = Db::open(&root.path().join("state.db")).unwrap();
            let jobs = queue::restore(&db, &config).unwrap();
            assert_eq!(jobs[0].state, "completed");
            assert_eq!(db.all_tracks().unwrap().len(), 1);
            let count: i64 = db
                .conn()
                .query_row("SELECT count(*) FROM downloads", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 1);
            let file = fs::metadata(root.path().join("track.flac")).unwrap();
            assert_eq!(jobs[0].size, Some(file.len()));
        }
    }
}

#[test]
fn changed_files_conflict_instead_of_becoming_a_library_record() {
    for linked in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (db, config, ticket, ready) = pending(root.path());
        ready.intent.save(&db, ticket).unwrap();
        let path = if linked {
            ready.intent.link(ready.dir.path()).unwrap();
            root.path().join("track.flac")
        } else {
            ready.intent.staged(ready.dir.path())
        };
        let _ = ready.dir.keep();
        fs::write(&path, b"changed").unwrap();
        let jobs = queue::restore(&db, &config).unwrap();
        assert_eq!(jobs[0].state, "conflict");
        assert!(db.all_tracks().unwrap().is_empty());
        assert_eq!(fs::read(path).unwrap(), b"changed");
    }
}

#[test]
fn a_failed_queue_receipt_rolls_back_the_track_and_journal() {
    let root = tempfile::tempdir().unwrap();
    let (db, config, ticket, ready) = pending(root.path());
    db.conn()
        .execute_batch(
            "CREATE TRIGGER reject_commit BEFORE UPDATE ON download_queue
             WHEN NEW.state = 'completed' BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    assert!(ready.publish(&config, &db, Some(ticket)).is_err());
    assert!(db.all_tracks().unwrap().is_empty());
    let count: i64 = db
        .conn()
        .query_row("SELECT count(*) FROM downloads", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
    let other = release();
    queue::enqueue(&db, root.path(), [(&other, QualityPolicy::Ask)]).unwrap();
    let jobs = queue::restore(&db, &config).unwrap();
    assert_eq!(jobs[0].state, "publishing");
    assert_eq!(jobs[1].state, "pending");
    db.conn()
        .execute_batch("DROP TRIGGER reject_commit")
        .unwrap();
    let jobs = queue::restore(&db, &config).unwrap();
    assert_eq!(jobs[0].state, "completed");
}

#[test]
fn a_missing_file_with_an_indexed_path_is_not_silently_replaced() {
    let root = tempfile::tempdir().unwrap();
    let (db, config, ticket, ready) = pending(root.path());
    db.insert_track(&ready.intent.record).unwrap();
    assert!(ready.publish(&config, &db, Some(ticket)).is_err());
    assert!(!root.path().join("track.flac").exists());
    let jobs = queue::restore(&db, &config).unwrap();
    assert_eq!(jobs[0].state, "conflict");
    assert_eq!(db.all_tracks().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn recovery_does_not_remove_a_replacement_in_the_staging_directory() {
    let root = tempfile::tempdir().unwrap();
    let (db, config, ticket, ready) = pending(root.path());
    ready.intent.save(&db, ticket).unwrap();
    ready.intent.link(ready.dir.path()).unwrap();
    let staged = ready.intent.staged(ready.dir.path());
    let _ = ready.dir.keep();
    fs::remove_file(&staged).unwrap();
    fs::write(&staged, b"other").unwrap();
    let jobs = queue::restore(&db, &config).unwrap();
    assert_eq!(jobs[0].state, "conflict");
    assert_eq!(fs::read(staged).unwrap(), b"other");
}
