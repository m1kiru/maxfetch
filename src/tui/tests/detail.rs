use super::*;

fn lossy(bitrate: u32) -> Candidate {
    Candidate {
        quality: Quality {
            lossless: false,
            container: Container::Mp3,
            bit_depth: None,
            sample_rate: Some(48_000),
            bitrate_kbps: Some(bitrate),
        },
        ..candidate(&release("track"), "lossy.mp3", 16, 48_000)
    }
}

fn candidates() -> App {
    let mut app = App::new(Config::default());
    app.screen = Screen::Candidates;
    app.groups = vec![group("track")];
    app.expanded = Some(0);
    app.selected = 1;
    let mut flac = candidate(&release("track"), "better.flac", 24, 96_000);
    flac.quality.container = Container::Flac;
    flac.size_bytes = Some(60 * 1024 * 1024);
    flac.locator = Locator::Soulseek {
        username: "peer".into(),
        filename: "better.flac".into(),
        size: 60 * 1024 * 1024,
    };
    flac.source = SourceId::Bandcamp;
    app.candidates = vec![flac, lossy(320)];
    app
}

fn downloads() -> App {
    let mut app = App::new(Config::default());
    app.screen = Screen::Downloads;
    for name in ["alpha", "beta"] {
        stage_row(&mut app, 7, &group(name));
    }
    app
}

#[test]
fn candidates_show_rank_decision_and_original_size() {
    let mut app = candidates();
    app.rejected = vec![(
        lossy(96),
        "отброшен lossless-фильтром: в выдаче есть lossless-кандидаты".into(),
    )];
    let wide = render_rows(&app, 120, 30).join("\n");
    for field in ["№", "мотив", "выбран", "60,0 МиБ", "320 kbps MP3"] {
        assert!(wide.contains(field), "{field} missing:\n{wide}");
    }
    assert!(wide.contains("порядок: 24/96 FLAC"), "{wide}");
    let narrow = render_rows(&app, 40, 12).join("\n");
    assert!(
        narrow.contains("выбран") && !narrow.contains("мотив"),
        "{narrow}"
    );
    assert!(wide.contains("lossless-фильтром"), "{wide}");
}

#[test]
fn stages_are_named_and_waiting_rows_explain_themselves() {
    let mut app = downloads();
    app.apply_live(Some(DownloadLive {
        phase: Phase::Resuming(4096),
        speed: Some(2048),
        ..finished_live(7, 0, 1)
    }));
    app.apply_live(Some(DownloadLive {
        phase: Phase::Finished,
        ..finished_live(7, 0, 1)
    }));
    let text = render_rows(&app, 100, 30).join("\n");
    assert!(text.contains("проверка"), "{text}");
    app.config.download.max_concurrency = 1;
    app.apply_live(Some(DownloadLive {
        phase: Phase::Transferring,
        ..finished_live(7, 0, 1)
    }));
    app.queue_status(7, 1, Stage::Pending, Default::default());
    let text = render_rows(&app, 100, 30).join("\n");
    assert!(text.contains("ждёт слота"), "{text}");
}

#[test]
fn a_live_stage_keeps_the_measured_speed_of_its_own_snapshot() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Downloads;
    stage_row(&mut app, 9, &group("measured"));
    app.apply_live(Some(DownloadLive {
        phase: Phase::Transferring,
        transferred: 512 * 1024,
        total: Some(4 * 1024 * 1024),
        speed: Some(1024 * 1024 + 512 * 1024),
        ..finished_live(9, 0, 1)
    }));
    let text = render_rows(&app, 100, 30).join("\n");
    assert!(
        text.contains("1.5 МиБ/с"),
        "own measurement must paint:\n{text}"
    );
}

#[test]
fn a_scheduled_retry_counts_down() {
    let mut app = downloads();
    let now = worker::now_ms();
    app.queue_status(
        7,
        0,
        Stage::Pending,
        crate::queue::Schedule {
            retries: 2,
            retry_at: now + 3_000,
            ..Default::default()
        },
    );
    let text = render_rows(&app, 120, 30).join("\n");
    assert!(text.contains("повтор 2 через 3 с"), "{text}");
}
