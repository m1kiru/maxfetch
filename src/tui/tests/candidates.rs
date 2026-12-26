use super::*;

fn flac(bits: u8, hz: u32) -> Candidate {
    candidate(&release("track"), "file.flac", bits, hz)
}

fn mp3(kbps: u32) -> Candidate {
    Candidate {
        source: SourceId::Deezer,
        quality: Quality {
            container: Container::Mp3,
            bitrate_kbps: Some(kbps),
            ..Quality::default()
        },
        ..candidate(&release("track"), "file.mp3", 0, 44100)
    }
}

fn ranked(files: &[Candidate]) -> App {
    let mut app = App::new(Config::default());
    app.screen = Screen::Candidates;
    app.groups = vec![group("track")];
    app.expanded = Some(0);
    app.candidates = crate::quality::rank_candidates(files);
    app
}

#[test]
fn ranking_explains_the_deciding_field_not_the_file_size() {
    let mut unknown = flac(16, 96000);
    unknown.quality.bit_depth = None;
    let best = flac(24, 48000);
    for (other, reason) in [
        (flac(16, 96000), "24 > 16 бит"),
        (flac(24, 44100), "48000 > 44100 Гц"),
        (mp3(320), "lossless перед lossy"),
        (unknown, "разрядность неизвестна у №2"),
        (best.clone(), "равное качество"),
    ] {
        let app = ranked(&[best.clone(), other]);
        let text = render_text(&app);
        assert!(text.contains(reason), "{reason}: {text}");
    }
    let app = ranked(&[mp3(128), mp3(320)]);
    assert!(render_text(&app).contains("320 > 128 кбит/с"));
}

#[test]
fn inspecting_an_alternative_does_not_change_the_first_attempt() {
    let mut first = flac(24, 48000);
    first.size_bytes = Some(60 * 1024 * 1024);
    let mut app = ranked(&[mp3(320), flac(16, 96000), first]);
    app.selected = 2;
    let rows = render_rows(&app, 120, 30);
    let top = rows
        .iter()
        .find(|line| line.contains("24/48 FLAC"))
        .unwrap();
    assert!(top.contains("60.0 МиБ") && top.contains("первый"));
    let third = rows
        .iter()
        .find(|line| line.contains("320 kbps MP3"))
        .unwrap();
    for label in ["> 3", "deezer", "резерв", "LOSSY"] {
        assert!(third.contains(label), "{third}");
    }
    let text = rows.join("\n");
    assert!(text.contains("№1 перед №3: lossless перед lossy"));
    app.config.download.quality_policy = QualityPolicy::Ask;
    assert!(render_text(&app).contains("нужно согласие"));
}

#[test]
fn provisional_answers_have_no_rank_or_winner() {
    let mut app = ranked(&[]);
    app.expand_job = Some((7, app.results_generation, 0, app.groups[0].clone()));
    let files = vec![mp3(128), flac(24, 96000)];
    app.apply_worker_event(WorkerEvent::ExpandPartial {
        job: 7,
        source: SourceId::Soulseek,
        found: files.clone(),
        total: 3,
    });
    let draft = render_text(&app);
    assert!(draft.contains("Идёт подбор") && draft.contains("128 kbps MP3"));
    for label in ["№1", "первый", "резерв"] {
        assert!(!draft.contains(label), "{draft}");
    }
    let report = CandidateReport {
        candidates: crate::quality::rank_candidates(&files),
        ..CandidateReport::default()
    };
    app.apply_worker_event(WorkerEvent::Expand(7, Ok(report)));
    let text = render_text(&app);
    assert!(text.contains("№1 перед №2: lossless перед lossy"));
    assert!(!text.contains("Идёт подбор"));
}

#[test]
fn rejections_name_the_file_even_when_nothing_survives() {
    let mut app = ranked(&[]);
    app.rejected = vec![(mp3(192), "lossless_only: загрузка lossy запрещена".into())];
    for width in [80, 120] {
        let text = render_rows(&app, width, 24).join("\n");
        for label in ["Отклонено (1)", "deezer", "192 kbps MP3", "lossless_only"] {
            assert!(text.contains(label), "{label}: {text}");
        }
    }
}

#[test]
fn compact_table_keeps_two_choices_and_a_rejection_visible() {
    let mut app = ranked(&[flac(24, 96000), flac(16, 44100)]);
    app.selected = 1;
    app.rejected =
        vec![(mp3(128), "lossless_only: загрузка lossy запрещена".into()); 5];
    for (width, height) in [(40, 12), (80, 24), (120, 30)] {
        let text = render_rows(&app, width, height).join("\n");
        assert!(text.contains("Отклонено (5)") && text.contains("lossless_only"));
        for label in ["24/96 FLAC", "16/44 FLAC", "> 2"] {
            assert!(text.contains(label), "{label}: {text}");
        }
    }
    for (width, height) in [(1, 1), (20, 6), (39, 10)] {
        render_rows(&app, width, height);
    }
}

#[test]
fn failed_ranking_cannot_turn_a_preview_into_a_download() {
    let mut app = ranked(&[]);
    app.expand_job = Some((7, app.results_generation, 0, app.groups[0].clone()));
    app.apply_worker_event(WorkerEvent::ExpandPartial {
        job: 7,
        source: SourceId::Soulseek,
        found: vec![mp3(128)],
        total: 2,
    });
    app.apply_worker_event(WorkerEvent::Expand(7, Err("сбой подбора".into())));
    assert!(app.candidates.is_empty());
    assert!(!render_text(&app).contains("первый"));
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    assert!(app.pending.is_empty());
}

#[test]
fn page_down_uses_the_number_of_visible_attempts() {
    let mut app = ranked(&vec![flac(24, 96000); 15]);
    app.rejected = vec![(mp3(128), "lossless_only".into()); 4];
    let backend = ratatui::backend::TestBackend::new(40, 12);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|f| render_live(f, &mut app)).unwrap();
    app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE))
        .unwrap();
    assert_eq!(app.selected, 2);
    let text = render_rows(&app, 40, 12).join("\n");
    assert!(text.contains("> 3"), "{text}");
}
