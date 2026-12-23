mod resume;

use super::*;
use std::io::ErrorKind;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

pub(super) struct Transfer {
    title: String,
    lossless: bool,
    finish: oneshot::Sender<Result<(), ErrorKind>>,
}

pub(super) type Transfers = mpsc::UnboundedSender<Transfer>;

pub(super) async fn transfer(
    tx: &Transfers,
    candidate: &Candidate,
    sink: &dyn ProgressSink,
) -> Result<()> {
    let title = candidate.release.title.clone();
    sink.on_progress(if title == "A" { 25 } else { 75 }, Some(100));
    let (finish, rx) = oneshot::channel();
    let _ = tx.send(Transfer {
        title,
        lossless: candidate.quality.lossless,
        finish,
    });
    rx.await?.map_err(std::io::Error::from)?;
    Ok(())
}

struct Harness {
    app: App,
    worker: WorkerHandle,
    transfers: mpsc::UnboundedReceiver<Transfer>,
}

impl Harness {
    fn new(config: Config, path: &Path) -> Self {
        let (tx, transfers) = mpsc::unbounded_channel();
        let source = Flaky {
            transfers: Some(tx),
            single: true,
            ..Flaky::new()
        };
        Self::with_source(config, path, Box::new(source), transfers)
    }

    fn with_source(
        config: Config,
        path: &Path,
        source: Box<dyn Source>,
        transfers: mpsc::UnboundedReceiver<Transfer>,
    ) -> Self {
        let db = Db::open(path).unwrap();
        let jobs = crate::queue::restore(&db, &config).unwrap();
        let initial = config.clone();
        let mut worker =
            worker::start_with(move || Ok(Pipeline::new(initial, db, vec![source]))).unwrap();
        worker.queue = Some(crate::queue::Store::open(path).unwrap());
        let mut app = App::new(config);
        restore_queue(&mut app, &worker, jobs).unwrap();
        app.screen = Screen::Downloads;
        Self {
            app,
            worker,
            transfers,
        }
    }

    fn add(&mut self, titles: &[&str]) {
        self.app.groups = titles.iter().map(|s| group(s)).collect();
        self.app.marked = (0..titles.len()).collect();
        apply_action(&mut self.app, &self.worker, Action::DownloadMarked);
    }

    fn ranked(&mut self, title: &str, lossless: bool) {
        self.app.groups = vec![group(title)];
        let release = &self.app.groups[0].primary;
        let mut lossy = candidate(release, "second.mp3", 0, 0);
        lossy.quality = Quality::default();
        let mut candidates = vec![lossy];
        if lossless {
            candidates.insert(0, candidate(release, "second.flac", 16, 44100));
        }
        let action = Action::DownloadRanked {
            index: 0,
            candidates,
        };
        apply_action(&mut self.app, &self.worker, action);
    }

    async fn next(&mut self) -> Transfer {
        timeout(Duration::from_secs(3), self.transfers.recv())
            .await
            .expect("free slot must start the next transfer")
            .unwrap()
    }

    async fn until(&mut self, condition: impl Fn(&App) -> bool) {
        timeout(Duration::from_secs(5), async {
            while !condition(&self.app) {
                let event = tokio::select! {
                    event = self.worker.events.recv() => UiEvent::Worker(event),
                    _ = tokio::time::sleep(Duration::from_millis(20)) => UiEvent::Tick,
                };
                step(&mut self.app, &self.worker, event).unwrap();
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing queue transition: {:?}", self.app.downloads));
    }

    fn key(&mut self, row: usize, key: char) {
        self.app.screen = Screen::Downloads;
        self.app.downloads_selected = Some(row);
        let key = KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE);
        step(&mut self.app, &self.worker, UiEvent::Key(key)).unwrap();
    }
}

#[tokio::test]
async fn parallel_batches_share_a_limit_not_progress_or_search() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path());
    config.download.max_concurrency = 2;
    let mut h = Harness::new(config, &dir.path().join("state.db"));
    h.add(&["A", "B", "C"]);
    let a = h.next().await;
    let b = h.next().await;
    let (a, b) = if a.title == "A" { (a, b) } else { (b, a) };
    assert_eq!(b.title, "B");
    h.add(&["A", "D"]);
    assert_eq!(h.app.downloads.len(), 4);
    h.until(|app| app.downloads[0].transferred == 25 && app.downloads[1].transferred == 75)
        .await;
    let visible = render_text(&h.app);
    assert!(visible.contains("25%") && visible.contains("75%"));
    apply_action(&mut h.app, &h.worker, Action::Search);
    h.until(|app| app.search_job.is_none()).await;
    assert!(h.transfers.try_recv().is_err());
    h.key(3, '!');
    h.key(0, 'p');
    let d = h.next().await;
    assert_eq!(d.title, "D");
    assert!(a.finish.is_closed());
    h.key(3, 'x');
    let c = h.next().await;
    assert_eq!(c.title, "C");
    assert!(d.finish.is_closed());
    h.key(0, 'p');
    b.finish.send(Ok(())).unwrap();
    let resumed = h.next().await;
    assert_eq!(resumed.title, "A");
    resumed.finish.send(Ok(())).unwrap();
    c.finish.send(Ok(())).unwrap();
    h.until(|app| {
        let ready = app.downloads.iter().filter(|d| d.state == "готово");
        ready.count() == 3
    })
    .await;
    assert_eq!(h.app.downloads[3].state, CANCELLED);
    let temp = dir.path().join("library/.tmp");
    assert_eq!(std::fs::read_dir(temp).unwrap().count(), 0);
}

#[tokio::test]
async fn global_pause_survives_restart_without_resuming_individual_pauses() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path());
    config.download.max_concurrency = 1;
    let path = dir.path().join("state.db");
    let mut h = Harness::new(config.clone(), &path);
    h.add(&["A", "B", "C", "D"]);
    let first = h.next().await;
    h.key(1, 'p');
    h.key(2, 'x');
    h.key(3, '!');
    h.key(0, 'P');
    h.until(|app| app.downloads[0].state == "общая пауза").await;
    assert_eq!(h.app.downloads[1].state, "пауза");
    drop(h);
    drop(first);
    let mut h = Harness::new(config, &path);
    h.until(|app| app.downloads[0].state == "общая пауза").await;
    assert!(h.transfers.try_recv().is_err());
    h.key(0, 'P');
    let d = h.next().await;
    assert_eq!(d.title, "D");
    d.finish.send(Ok(())).unwrap();
    let a = h.next().await;
    assert_eq!(a.title, "A");
    a.finish.send(Ok(())).unwrap();
    h.until(|app| app.downloads[0].state == "готово").await;
    assert_eq!(h.app.downloads[1].state, "пауза");
    assert_eq!(h.app.downloads[2].state, CANCELLED);
}

#[tokio::test]
async fn retry_releases_slot_before_lowering_quality_and_does_not_retry_denied() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path());
    config.download.max_concurrency = 1;
    config.download.retry_attempts = 1;
    let mut h = Harness::new(config, &dir.path().join("state.db"));
    h.ranked("A", true);
    let a = h.next().await;
    h.add(&["B"]);
    a.finish.send(Err(ErrorKind::TimedOut)).unwrap();
    let b = h.next().await;
    assert_eq!(b.title, "B");
    b.finish.send(Err(ErrorKind::PermissionDenied)).unwrap();
    let retry = h.next().await;
    assert_eq!(retry.title, "A");
    assert!(retry.lossless);
    retry.finish.send(Err(ErrorKind::ConnectionReset)).unwrap();
    let fallback = h.next().await;
    assert!(!fallback.lossless);
    fallback.finish.send(Ok(())).unwrap();
    h.until(|app| app.downloads[0].state == "готово").await;
    assert_eq!(h.app.downloads[1].state, "не добыто");
    h.key(1, 'r');
    let manual = h.next().await;
    assert_eq!(manual.title, "B");
    manual.finish.send(Ok(())).unwrap();
    h.until(|app| app.downloads[1].state == "готово").await;
}

#[tokio::test]
async fn two_questions_do_not_hold_a_slot_or_answer_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path());
    config.download.max_concurrency = 1;
    config.download.quality_policy = QualityPolicy::Ask;
    let mut h = Harness::new(config, &dir.path().join("state.db"));
    h.ranked("A", false);
    h.ranked("B", false);
    h.add(&["C"]);
    let active = h.next().await;
    assert_eq!(active.title, "C");
    h.until(|app| app.downloads[1].state == "ждёт подтверждения")
        .await;
    assert!(render_text(&h.app).contains("Daft Punk / A"));
    h.key(0, 'n');
    assert!(render_text(&h.app).contains("Daft Punk / B"));
    h.key(1, 'y');
    active.finish.send(Ok(())).unwrap();
    let accepted = h.next().await;
    assert_eq!(accepted.title, "B");
    accepted.finish.send(Ok(())).unwrap();
    h.until(|app| app.downloads[1].state == "готово").await;
    assert_eq!(h.app.downloads[0].state, "пропущено");
}

#[tokio::test]
async fn defer_lossy_without_blocking_search_or_answering_another_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path());
    config.download.quality_policy = QualityPolicy::Ask;
    config.download.max_concurrency = 1;
    let mut h = Harness::new(config, &dir.path().join("state.db"));
    h.ranked("A", false);
    h.ranked("B", false);
    h.until(|app| app.downloads[1].state == "ждёт подтверждения")
        .await;
    let key = |code| UiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));
    step(&mut h.app, &h.worker, key(KeyCode::Tab)).unwrap();
    assert!(!render_text(&h.app).contains("Разрешить lossy"));
    h.app.switch_screen(Screen::Search);
    step(&mut h.app, &h.worker, key(KeyCode::Char('y'))).unwrap();
    assert_eq!(h.app.query, "y");
    assert!(h.transfers.try_recv().is_err());
    h.app.switch_screen(Screen::Downloads);
    h.app.scroll_downloads(1);
    step(&mut h.app, &h.worker, key(KeyCode::Enter)).unwrap();
    assert!(render_text(&h.app).contains("Daft Punk / B"));
    h.key(1, 'y');
    let b = h.next().await;
    assert_eq!(b.title, "B");
    h.key(0, 'x');
    b.finish.send(Ok(())).unwrap();
    h.until(|app| app.downloads[0].state == CANCELLED && app.downloads[1].state == "готово")
        .await;
    assert!(!render_text(&h.app).contains("Разрешить lossy"));
    assert!(h.transfers.try_recv().is_err());
}

#[test]
fn pending_row_ignores_a_snapshot_from_the_interrupted_transfer() {
    let mut app = App::new(Config::default());
    let (row, _, source) = stage_row(&mut app, 1, &group("A"));
    let old = DownloadLive {
        job: 1,
        row,
        attempt: 1,
        source,
        phase: Phase::Transferring,
        transferred: 25,
        total: Some(100),
        speed: Some(15),
        measured_at: std::time::Instant::now(),
    };
    app.apply_live(Some(old));
    app.queue_status(1, row, Stage::Paused, Default::default());
    app.queue_status(1, row, Stage::Pending, Default::default());
    app.apply_live(Some(old));
    assert_eq!(app.downloads[0].state, "ожидание");
    assert_eq!(app.downloads[0].transferred, 0);
    assert_eq!(app.downloads[0].speed, None);
}

#[tokio::test]
async fn a_background_question_does_not_take_over_a_search_field() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path());
    config.download.quality_policy = QualityPolicy::Ask;
    let mut h = Harness::new(config, &dir.path().join("state.db"));
    h.ranked("A", false);
    h.app.switch_screen(Screen::Search);
    h.until(|app| app.downloads[0].state == "ждёт подтверждения")
        .await;
    assert!(!render_text(&h.app).contains("Разрешить lossy"));
    for c in "nylon".chars() {
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        step(&mut h.app, &h.worker, UiEvent::Key(key)).unwrap();
    }
    assert_eq!(h.app.query, "nylon");
    assert!(h.transfers.try_recv().is_err());
    h.app.switch_screen(Screen::Downloads);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    step(&mut h.app, &h.worker, UiEvent::Key(enter)).unwrap();
    assert!(render_text(&h.app).contains("Daft Punk / A"));
    h.key(0, 'n');
    h.until(|app| app.downloads[0].state == "пропущено").await;
    assert!(h.transfers.try_recv().is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn reconnect_keeps_the_transfer_and_idle_releases_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let mut h = Harness::new(config_in(dir.path()), &path);
    h.add(&["A"]);
    let a = h.next().await;
    h.until(|app| app.downloads[0].transferred == 25).await;
    let (mut console, owner) = background::testing::Console::start(dir.path(), h.app, h.worker);
    let user = async {
        console.expect("25%").await;
        console.check_busy().await;
        console.detach().await;
        console.check_reconnect().await;
        console.expect("25%").await;
        assert!(!a.finish.is_closed());
        console.detach().await;
        a.finish.send(Ok(())).unwrap();
    };
    let ((), result) = timeout(Duration::from_secs(5), async { tokio::join!(user, owner) })
        .await
        .unwrap();
    result.unwrap();
    assert!(h.transfers.try_recv().is_err());
    let store = crate::queue::Store::open(&path).unwrap();
    let receipt: (i64, String) = store
        .db
        .conn()
        .query_row("SELECT run, state FROM download_queue", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(receipt, (1, "completed".into()));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn background_leaves_lossy_waiting_without_a_transfer_or_a_live_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let mut config = config_in(dir.path());
    config.download.quality_policy = QualityPolicy::Ask;
    config.download.max_concurrency = 1;
    let mut h = Harness::new(config, &path);
    h.add(&["A"]);
    let a = h.next().await;
    h.ranked("B", false);
    let (mut console, owner) = background::testing::Console::start(dir.path(), h.app, h.worker);
    let user = async {
        console.detach().await;
        a.finish.send(Ok(())).unwrap();
    };
    let ((), result) = timeout(Duration::from_secs(5), async { tokio::join!(user, owner) })
        .await
        .unwrap();
    result.unwrap();
    assert!(h.transfers.try_recv().is_err());
    let store = crate::queue::Store::open(&path).unwrap();
    let waiting: i64 = store
        .db
        .conn()
        .query_row(
            "SELECT count(*) FROM download_queue WHERE state='waiting' AND approved=0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(waiting, 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn pause_before_background_refuses_detach_and_preserves_control() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let mut h = Harness::new(config_in(dir.path()), &path);
    h.add(&["A"]);
    let _a = h.next().await;
    let (mut console, owner) = background::testing::Console::start(dir.path(), h.app, h.worker);
    let user = async {
        console.key('P').await;
        console.key('B').await;
        console.expect("Нажмите P").await;
        console.key('q').await;
    };
    let ((), result) = timeout(Duration::from_secs(5), async { tokio::join!(user, owner) })
        .await
        .unwrap();
    result.unwrap();
    let store = crate::queue::Store::open(&path).unwrap();
    assert!(crate::queue::paused(&store.db).unwrap());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_late_background_approval_cannot_detach_after_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let mut h = Harness::new(config_in(dir.path()), &path);
    h.add(&["A"]);
    let _a = h.next().await;
    h.key(0, 'B');
    h.app.worker_failed("нет ответа от очереди".into());
    // The manager replies to B before it sends the subsequent pause event.
    h.worker.manage(Operation::ToggleAll).unwrap();
    let (mut console, owner) = background::testing::Console::start(dir.path(), h.app, h.worker);
    let user = async {
        console.expect("P продолжить").await;
        console.key('q').await;
    };
    let ((), result) = timeout(Duration::from_secs(5), async { tokio::join!(user, owner) })
        .await
        .unwrap();
    result.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn expired_background_request_keeps_the_console_and_allows_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let mut h = Harness::new(config_in(dir.path()), &path);
    h.add(&["A"]);
    let a = h.next().await;
    let sent = std::time::Instant::now() - Duration::from_secs(6);
    let request = Action::Manage(Operation::Background(sent));
    apply_action(&mut h.app, &h.worker, request);
    let (mut console, owner) = background::testing::Console::start(dir.path(), h.app, h.worker);
    let user = async {
        console.expect("Нет ответа от очереди").await;
        console.detach().await;
        a.finish.send(Ok(())).unwrap();
    };
    let ((), result) = timeout(Duration::from_secs(5), async { tokio::join!(user, owner) })
        .await
        .unwrap();
    result.unwrap();
}
