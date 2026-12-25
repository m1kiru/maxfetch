use super::*;
use crate::queue::Schedule;

const MIB: u64 = 1024 * 1024;

fn queue(count: usize) -> App {
    let mut app = App::new(Config::default());
    app.screen = Screen::Downloads;
    app.config.download.max_concurrency = 2;
    for index in 0..count {
        stage_row(&mut app, 1, &group(&format!("track {index}")));
    }
    app
}

fn transfer(row: u64, rate: u64) -> DownloadLive {
    DownloadLive {
        phase: Phase::Transferring,
        transferred: MIB,
        total: Some(4 * MIB),
        speed: Some(rate),
        ..finished_live(1, row, 1)
    }
}

#[test]
fn stale_samples_keep_bytes_but_lose_speed_and_eta() {
    let mut app = queue(1);
    let old = DownloadLive {
        measured_at: Instant::now() - Duration::from_secs(5),
        ..transfer(0, MIB)
    };
    app.apply_live(Some(old));
    app.apply_live(Some(old));
    let text = render_text(&app);
    assert!(text.contains("25% · 1.0 МиБ из 4.0 МиБ"));
    assert!(!text.contains("МиБ/с") && !text.contains('~'));
    assert!(text.contains("скорость неизвестна"));
}

#[test]
fn eta_rounds_up_only_for_remaining_bytes() {
    let mut app = queue(1);
    let live = transfer(0, 2 * MIB);
    app.apply_live(Some(live));
    assert!(render_text(&app).contains("2.0 МиБ/с · ~2 с"));
    for total in [None, Some(0), Some(MIB), Some(MIB - 1)] {
        app.apply_live(Some(DownloadLive { total, ..live }));
        let text = render_text(&app);
        assert!(text.contains("2.0 МиБ/с") && !text.contains('~'));
    }
}

#[test]
fn verification_and_global_pause_hide_the_last_sample() {
    let mut app = queue(1);
    let live = transfer(0, MIB);
    app.apply_live(Some(live));
    app.apply_worker_event(WorkerEvent::Paused(true));
    let paused = render_text(&app);
    assert!(!paused.contains("МиБ/с") && !paused.contains('~'));
    app.apply_worker_event(WorkerEvent::Paused(false));
    app.apply_live(Some(DownloadLive {
        phase: Phase::Finished,
        ..live
    }));
    let checking = render_text(&app);
    assert!(checking.contains("проверка"));
    assert!(!checking.contains("МиБ/с") && !checking.contains('~'));
}

#[test]
fn total_includes_offscreen_rows_and_marks_missing_rates() {
    let mut app = queue(20);
    app.apply_live(Some(transfer(0, MIB)));
    app.apply_live(Some(transfer(19, 2 * MIB)));
    let text = render_rows(&app, 80, 18).join("\n");
    assert!(!text.contains("track 19"));
    assert!(text.contains("занято 2/2 · 3.0 МиБ/с"), "{text}");
    app.apply_live(Some(transfer(19, 0)));
    for screen in [Screen::Downloads, Screen::Results] {
        app.screen = screen;
        let partial = render_text(&app);
        assert!(partial.contains("1.0 МиБ/с (частично)"), "{partial}");
    }
}

#[test]
fn waiting_for_a_slot_tracks_other_rows_without_a_pending_event() {
    let mut app = queue(3);
    app.queue_status(1, 0, Stage::Running, Schedule::default());
    app.apply_live(Some(transfer(1, MIB)));
    assert!(render_text(&app).contains("ждёт слота"));
    app.queue_status(1, 0, Stage::Waiting, Schedule::default());
    let free = render_text(&app);
    assert!(free.contains("ждёт подтверждения") && !free.contains("ждёт слота"));
    app.queue_status(1, 0, Stage::Running, Schedule::default());
    let mut retry = Schedule {
        retry_at: worker::now_ms() + 30_000,
        retries: 2,
        ..Schedule::default()
    };
    app.queue_status(1, 2, Stage::Pending, retry);
    let delayed = render_text(&app);
    assert!(delayed.contains("повтор 2 через") && !delayed.contains("ждёт слота"));
    retry.retry_at = worker::now_ms() - 1;
    app.queue_status(1, 2, Stage::Pending, retry);
    let ready = render_text(&app);
    assert!(ready.contains("ждёт слота") && !ready.contains("через 0 с"));
    app.apply_worker_event(WorkerEvent::Paused(true));
    assert!(!render_text(&app).contains("ждёт слота"));
}

#[test]
fn narrow_queue_keeps_progress_and_rate_for_each_transfer() {
    let mut app = queue(2);
    app.apply_live(Some(transfer(0, MIB)));
    app.apply_live(Some(DownloadLive {
        transferred: 3 * MIB,
        ..transfer(1, 2 * MIB)
    }));
    let rows = render_rows(&app, 40, 12);
    for (percent, speed) in [("25%", "1.0 МиБ/с · ~3 с"), ("75%", "2.0 МиБ/с · ~1 с")] {
        let line = rows.iter().find(|line| line.contains(percent)).unwrap();
        assert!(line.contains(speed), "{line}");
    }
}
