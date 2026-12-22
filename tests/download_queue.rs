use maxfetch::db::Db;

#[test]
fn upgrading_keeps_the_download_journal_separate_from_the_queue() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE schema_version (version INTEGER NOT NULL);
         INSERT INTO schema_version VALUES (1);
         CREATE TABLE downloads (
             id INTEGER PRIMARY KEY, track_id INTEGER, source_id TEXT NOT NULL,
             state TEXT NOT NULL, reason TEXT, started_at TEXT, ended_at TEXT
         );
         INSERT INTO downloads (source_id, state) VALUES ('youtube', 'acquired');",
    )
    .unwrap();
    drop(old);
    for _ in 0..2 {
        let db = Db::open(&path).unwrap();
        let counts: (i64, i64) = db
            .conn()
            .query_row(
                "SELECT (SELECT count(*) FROM downloads), (SELECT count(*) FROM download_queue)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 0));
    }
}
