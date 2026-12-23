pub(crate) mod http;

use super::*;

use crate::model::SourceId;

pub(crate) fn release() -> Release {
    Release {
        title: "Track".into(),
        artist: "Artist".into(),
        album: None,
        track_no: None,
        duration_sec: Some(160.0),
        isrc: Some("FR123400001".into()),
        year: None,
        source: SourceId::Bandcamp,
        source_item_id: "https://example.org/audio?token=private".into(),
    }
}

#[test]
fn only_one_tui_owns_the_queue_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let owner = Store::open(&path).unwrap();
    assert!(Store::open(&path).is_err());
    drop(owner);
    assert!(Store::open(&path).is_ok());
}

#[test]
fn the_batch_is_atomic_and_does_not_store_transfer_ids() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    let mut config = Config::default();
    config.library.path = dir.path().into();
    let first = release();
    let mut second = release();
    second.title = "Next".into();
    second.isrc = None;
    second.source = SourceId::Youtube;
    second.source_item_id = "abc-def_123".into();
    let batch = [(&first, QualityPolicy::Ask), (&second, QualityPolicy::Best)];
    db.conn()
        .execute_batch(
            "CREATE TRIGGER reject_second BEFORE INSERT ON download_queue
             WHEN NEW.policy = 'best' BEGIN SELECT RAISE(ABORT, 'no room'); END;",
        )
        .unwrap();
    assert!(enqueue(&db, dir.path(), batch).is_err());
    assert!(restore(&db, &config).unwrap().is_empty());
    db.conn()
        .execute_batch("DROP TRIGGER reject_second")
        .unwrap();
    let ids = enqueue(&db, dir.path(), batch).unwrap();
    let first_run = begin(&db, ids[0]).unwrap();
    let jobs = restore(&db, &config).unwrap();
    assert_eq!(jobs[0].policy, QualityPolicy::Ask);
    assert!(jobs[0].release.source_item_id.is_empty());
    assert_eq!(jobs[1].release, second);
    let current = begin(&db, ids[0]).unwrap();
    assert!(current.run > first_run.run);
    assert!(first_run.fail(&db, false).is_err());
    current.fail(&db, true).unwrap();
    config.library.path = dir.path().join("elsewhere");
    let jobs = restore(&db, &config).unwrap();
    assert_eq!(jobs[0].state, "skipped");
    assert_eq!(jobs[1].state, "paused");
    assert!(!config.library.path.exists());
    config.library.path = dir.path().into();
    assert_eq!(restore(&db, &config).unwrap()[1].state, "pending");
}

#[test]
fn a_different_version_does_not_resume_a_saved_track() {
    let saved = release();
    let mut similar = release();
    similar.title.push_str(" (Live)");
    assert!(!matches_recording(&saved, &similar, 2));
    similar = release();
    similar.isrc = Some("GB123400001".into());
    assert!(!matches_recording(&saved, &similar, 2));
    similar = release();
    similar.duration_sec = Some(180.0);
    assert!(!matches_recording(&saved, &similar, 2));
}

#[test]
fn closing_the_session_fences_off_late_transfer_results() {
    let session = Session::default();
    let transfer = session.clone();
    session.close();
    let result: Result<()> = transfer.write(|| panic!("late write"));
    assert!(result.is_err());
}

#[test]
fn pausing_preserves_the_retry_budget_deadline_and_consent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let mut config = Config::default();
    config.library.path = dir.path().into();
    let db = Db::open(&path).unwrap();
    let id = enqueue(&db, dir.path(), [(&release(), QualityPolicy::Ask)]).unwrap()[0];
    let ticket = begin(&db, id).unwrap();
    let schedule = Schedule {
        retries: 2,
        retry_at: 123456789,
        priority: 10,
        approved: true,
    };
    schedule.save(&db, id, "pending", None).unwrap();
    set_paused(&db, true).unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    assert!(paused(&db).unwrap());
    assert!(begin(&db, id).is_err());
    assert_eq!(restore(&db, &config).unwrap()[0].schedule, schedule);
    set_paused(&db, false).unwrap();
    schedule.save(&db, id, "cancelled", None).unwrap();
    assert!(ticket.fail(&db, false).is_err());
    assert!(schedule.save(&db, id, "pending", None).is_err());
    assert_eq!(restore(&db, &config).unwrap()[0].state, "cancelled");
    config.download.max_concurrency = 0;
    assert!(restore(&db, &config).is_err());
}

#[test]
fn upgrading_v3_creates_empty_checkpoints_without_replacing_a_paused_job() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute_batch("DROP TABLE download_parts; UPDATE schema_version SET version = 3;")
        .unwrap();
    let job = release();
    let id = enqueue(&db, Path::new("music"), [(&job, QualityPolicy::Best)]).unwrap()[0];
    Schedule::default().save(&db, id, "paused", None).unwrap();
    db.migrate().unwrap();
    db.migrate().unwrap();
    let result: (String, i64, i64) = db
        .conn()
        .query_row(
            "SELECT state, (SELECT count(*) FROM download_parts),
             (SELECT version FROM schema_version) FROM download_queue WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(result.0, "paused");
    assert_eq!(result.1, 0);
    assert!(result.2 >= 4);
}
