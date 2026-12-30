use super::*;

fn key(app: &mut App, code: KeyCode) {
    app.on_key(KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
}

fn searching(groups: Vec<ReleaseGroup>) -> App {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.search_job = Some(1);
    app.groups = groups;
    app
}

fn merged(a: &str, b: &str) -> ReleaseGroup {
    let mut result = group(a);
    result.members = vec![release(a), release(b)];
    result
}

#[test]
fn late_answer_keeps_cursor_and_marks() {
    let mut app = searching(vec![group("a"), group("b"), group("c")]);
    app.selected = 2;
    key(&mut app, KeyCode::Char(' '));
    let updated = vec![group("x"), group("a"), group("b"), merged("d", "c")];
    app.apply_worker_event(WorkerEvent::SearchPartial(1, updated));
    assert_eq!(app.selected, 3);
    assert_eq!(app.marked, BTreeSet::from([3]));
    key(&mut app, KeyCode::Char('d'));
    assert_eq!(app.pending.pop(), Some(Action::DownloadMarked));
    app.screen = Screen::Downloads;
    let final_groups = vec![group("b"), merged("c", "d"), group("x")];
    app.apply_worker_event(WorkerEvent::Search(1, Ok(final_groups), vec![]));
    assert_eq!(app.screen, Screen::Downloads);
    assert_eq!(app.selected, 1);
    assert_eq!(app.marked, BTreeSet::from([1]));
}

#[test]
fn split_or_missing_marks_block_download() {
    let mut app = searching(vec![group("a"), group("b")]);
    app.marked = BTreeSet::from([0, 1]);
    app.apply_worker_event(WorkerEvent::SearchPartial(1, vec![merged("b", "a")]));
    assert_eq!(app.marked, BTreeSet::from([0]));
    let split = vec![group("b"), group("a")];
    app.apply_worker_event(WorkerEvent::Search(1, Ok(split), vec![]));
    assert!(app.marked.is_empty());
    assert!(render_text(&app).contains("Отметка снята. Выберите трек заново"));
    for width in [40, 120] {
        render_rows(&app, width, 30);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Char('d'));
        key(&mut app, KeyCode::Char('a'));
        assert!(app.pending.is_empty());
        assert!(app.pending_download.is_none());
    }
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Char('d'));
    assert_eq!(app.pending, vec![Action::DownloadMarked]);
}

#[test]
fn titles_blank_ids_and_ambiguous_ids_do_not_prove_identity() {
    let track = group("same title");
    let mut other = track.clone();
    other.primary.source_item_id = "different".into();
    let mut blank = track.clone();
    blank.primary.source_item_id.clear();
    let album = ReleaseGroup::container(GroupKind::Album, track.primary.clone());
    for (before, after) in [
        (vec![track.clone()], vec![other]),
        (vec![blank.clone()], vec![blank]),
        (vec![track.clone()], vec![album]),
        (vec![track.clone()], vec![track.clone(), track.clone()]),
        (vec![track.clone(), track.clone()], vec![track]),
    ] {
        let mut app = searching(before);
        key(&mut app, KeyCode::Char(' '));
        app.apply_worker_event(WorkerEvent::Search(1, Ok(after), vec![]));
        key(&mut app, KeyCode::Char('d'));
        assert!(app.pending.is_empty());
        key(&mut app, KeyCode::Char(' '));
        key(&mut app, KeyCode::Char('d'));
        assert_eq!(app.pending, vec![Action::DownloadMarked]);
    }
}

#[test]
fn search_keys_preserve_focus() {
    let mut app = App::new(Config::default());
    key(&mut app, KeyCode::Char(' '));
    key(&mut app, KeyCode::Enter);
    assert!(app.pending.is_empty());
    key(&mut app, KeyCode::Char('q'));
    assert!(!app.should_quit);
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Results);
    assert_eq!(app.pending.pop(), Some(Action::Search));
    app.search_job = Some(1);
    app.groups = vec![group("previous")];
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Char('a'));
    assert!(app.pending.is_empty());
    assert!(app.pending_download.is_none());
    assert!(render_text(&app).contains("после поиска"));
    key(&mut app, KeyCode::Char('/'));
    key(&mut app, KeyCode::Char('q'));
    assert_eq!(app.screen, Screen::Search);
    assert_eq!(app.query, " qq");
    app.apply_worker_event(WorkerEvent::Search(1, Ok(vec![group("final")]), vec![]));
    assert_eq!(app.screen, Screen::Search);
    key(&mut app, KeyCode::Esc);
    assert_eq!(app.screen, Screen::Results);
    assert_eq!(app.query, " q");
    assert_eq!(app.groups[0].primary.title, "final");
    assert!(app.pending.is_empty());
}

fn dashboard() -> App {
    let mut app = searching((0..20).map(|n| group(&format!("трек {n}"))).collect());
    app.results_query = "смена".into();
    app.selected = 10;
    app.marked.insert(10);
    let track = &mut app.groups[10].primary;
    track.album = Some("Огни".into());
    track.year = Some(2025);
    track.duration_sec = Some(201.0);
    app.search_progress = Some(vec![
        SearchProgress {
            source: SourceId::Jamendo,
            state: SearchState::Done(Duration::from_secs(1)),
            records: 21,
        },
        SearchProgress {
            source: SourceId::Soulseek,
            state: SearchState::Waiting(std::time::Instant::now()),
            records: 0,
        },
    ]);
    for name in ["first", "second", "third"] {
        stage_row(&mut app, 42, &group(name));
    }
    app
}

#[test]
fn adaptive_results_keep_the_selected_record() {
    let app = dashboard();
    for (width, height, count, card) in [
        (120, 30, 9, true),
        (80, 24, 8, false),
        (40, 12, 5, false),
        (120, 12, 5, false),
        (112, 26, 7, true),
        (111, 26, 9, false),
        (112, 25, 8, false),
        (72, 18, 5, false),
        (71, 18, 11, false),
        (72, 17, 10, false),
        (120, 30, 9, true),
    ] {
        let rows = render_rows(&app, width, height);
        let text = rows.join("\n");
        let visible = text.matches("[ ] ").count() + text.matches("[x] ").count();
        assert_eq!(visible, count, "{width}x{height}\n{text}");
        let line = rows.iter().find(|r| r.contains("> [x] ")).unwrap();
        assert!(line.contains("трек 10"), "{text}");
        assert!(text.contains("смена") && text.contains("1/2"), "{text}");
        assert!(text.contains("soulseek") && text.contains("Загрузки"));
        assert_eq!(text.contains("Карточка"), card, "{text}");
        if card {
            for field in ["Огни", "2025", "3:21", "jamendo", "21", "third"] {
                assert!(text.contains(field), "{field}\n{text}");
            }
            assert!(!text.contains("FLAC"));
        }
        if width < 72 {
            assert!(rows[0].contains("2/8"), "{text}");
        }
    }
}

#[test]
fn empty_results_explain_the_actual_search_outcome() {
    let mut app = searching(vec![]);
    let initial = render_text(&app);
    assert!(initial.contains("Ждём"));
    assert!(!initial.contains("введите запрос"));
    app.search_job = None;
    app.search_progress = Some(vec![]);
    assert!(render_text(&app).contains("Нет доступных источников"));
    let outcome = |state| SearchProgress {
        source: SourceId::Tidal,
        state,
        records: 0,
    };
    let empty = outcome(SearchState::Done(Duration::ZERO));
    let failure = outcome(SearchState::Timeout(Duration::from_secs(2)));
    app.search_progress = Some(vec![empty]);
    assert!(render_text(&app).contains("Уточните запрос"));
    app.search_progress = Some(vec![failure]);
    assert!(render_text(&app).contains("Все источники"));
    app.search_progress = Some(vec![empty, failure]);
    app.groups.push(group("kept"));
    let frame = render_rows(&app, 80, 24).join("\n");
    assert!(frame.contains("kept") && frame.contains("ошибок: 1"));
    assert!(frame.contains("таймаут"), "{frame}");
}

#[test]
fn empty_config_allows_every_ready_source() {
    let mut app = App::new(Config::default());
    app.config.sources.enabled.clear();
    app.status = streaming::catalogs().source_statuses();
    let screen = render_rows(&app, 80, 24).join("\n");
    assert!(screen.contains("Доступно: 5/6"), "{screen}");
    assert!(screen.contains("jamendo") && screen.contains("tidal"));
    assert!(!screen.contains("источников не включено"));
}

#[test]
fn queue_summary_counts_hidden_transfers() {
    let mut app = dashboard();
    for name in ["fourth", "fifth"] {
        stage_row(&mut app, 42, &group(name));
    }
    app.queue_status(42, 0, Stage::Waiting, Default::default());
    for row in 1..5 {
        app.apply_live(Some(DownloadLive {
            phase: Phase::Transferring,
            total: None,
            speed: Some(1024 * 1024),
            ..finished_live(42, row, 1)
        }));
    }
    let wide = render_text(&app);
    assert!(wide.contains("4.0 МиБ/с") && wide.contains("ещё 2"));
    assert!(!wide.contains("first") && !wide.contains("fifth"));
    assert!(!wide.contains("0%"));
    app.downloads[4].speed = None;
    let partial = render_text(&app);
    assert!(partial.contains("3.0 МиБ/с") && partial.contains("частично"));
    app.queue_status(42, 1, Stage::Paused, Default::default());
    app.queue_status(42, 2, Stage::Paused, Default::default());
    let waiting = render_text(&app);
    assert!(waiting.contains("first") && waiting.contains("fifth"));
    assert!(!waiting.contains("second"));
}

#[test]
fn narrow_cells_and_tiny_terminals() {
    let mut app = dashboard();
    app.groups[10].primary.title = "夜の長い曲名".repeat(30);
    for (width, height) in [(1, 1), (24, 7), (39, 11), (40, 12), (80, 20)] {
        let rows = render_rows(&app, width, height);
        if width >= 40 {
            assert!(rows.iter().any(|line| line.contains('夜')));
        }
    }
    assert_eq!(views::truncate("夜の曲名", 5), "夜の…");
    let folded = views::truncate_middle("長いタイトルの末尾", 9);
    assert!(folded.ends_with("末尾") && Line::from(folded).width() <= 9);
    key(&mut app, KeyCode::Char('q'));
    assert!(app.should_quit);
}

#[test]
fn replayed_progress_never_renews_a_speed_sample() {
    let mut app = dashboard();
    let stale = DownloadLive {
        phase: Phase::Transferring,
        measured_at: Instant::now() - Duration::from_secs(30),
        speed: Some(2048),
        ..finished_live(42, 1, 1)
    };
    for _ in 0..2 {
        app.apply_live(Some(stale));
        let screen = render_text(&app);
        assert!(screen.contains("скорость неизвестна"));
        assert!(!screen.contains("КиБ/с"));
    }
}

#[test]
fn pages_follow_the_current_viewport_and_reclaim_empty_queue_space() {
    let mut app = dashboard();
    for (width, height, step) in [(120, 30, 9), (80, 24, 8), (40, 12, 5), (120, 30, 9)] {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| render_live(f, &mut app)).unwrap();
        assert_eq!(app.selected, 10);
        key(&mut app, KeyCode::PageDown);
        assert_eq!(app.selected, 10 + step);
        key(&mut app, KeyCode::PageUp);
        assert_eq!(app.selected, 10);
    }
    app.download_rows.clear();
    let screen = render_rows(&app, 40, 12).join("\n");
    assert!(!screen.contains("Загрузки"));
    assert_eq!(screen.matches("[ ] ").count(), 5);
}

#[test]
fn compact_summary_keeps_the_slowest_source_and_remaining_count() {
    let mut app = dashboard();
    let now = Instant::now();
    let progress = SourceId::ALL.into_iter().map(|source| {
        let state = match source {
            SourceId::SoundCloud => SearchState::Waiting(now - Duration::from_secs(125)),
            SourceId::Jamendo | SourceId::Tidal => SearchState::Waiting(now),
            _ => SearchState::Failed(Duration::from_secs(1)),
        };
        SearchProgress {
            source,
            state,
            records: 0,
        }
    });
    app.search_progress = Some(progress.collect());
    let rows = render_rows(&app, 40, 12);
    let summary = rows.iter().find(|s| s.contains("Ждём")).unwrap();
    assert!(summary.contains("soundcloud"), "{summary}");
    assert!(
        summary.contains("ошибок") && summary.contains("+2"),
        "{summary}"
    );
}

#[test]
fn disconnected_worker_stops_the_search_clock() {
    let mut app = dashboard();
    app.groups.clear();
    app.apply_worker_event(WorkerEvent::Failed("исполнитель отключился".into()));
    let frame = render_text(&app);
    assert!(frame.contains("исполнитель отключился"));
    assert!(!frame.to_lowercase().contains("ждём"));
    assert!(!frame.contains("Уточните запрос"));
}

#[test]
fn search_hint_only_advertises_quit_in_command_mode() {
    let mut app = App::new(Config::default());
    for width in [40, 80] {
        let frame = render_rows(&app, width, 24).join("\n");
        assert!(frame.contains("Esc") && !frame.contains("q выход"));
        key(&mut app, KeyCode::Esc);
        let commands = render_rows(&app, width, 24).join("\n");
        assert!(commands.contains("q выход"));
        key(&mut app, KeyCode::Char('/'));
    }
}

#[test]
fn background_search_moves_only_the_results_cursor() {
    let mut app = searching(vec![group("a"), group("b"), group("c")]);
    app.selected = 2;
    key(&mut app, KeyCode::Char(' '));
    key(&mut app, KeyCode::Char('s'));
    key(&mut app, KeyCode::Down);
    let source = app.selected;
    let partial = vec![group("x"), group("a"), group("b"), group("c")];
    app.apply_worker_event(WorkerEvent::SearchPartial(1, partial));
    assert_eq!(app.selected, source);
    let groups = vec![group("c"), group("b"), group("a")];
    app.apply_worker_event(WorkerEvent::Search(1, Ok(groups), vec![]));
    assert_eq!(app.screen, Screen::Settings);
    assert_eq!(app.selected, source);
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.screen, Screen::Log);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.screen, Screen::Results);
    assert_eq!(app.selected, 0);
    assert_eq!(app.marked, BTreeSet::from([0]));
}

#[test]
fn leaving_candidates_restores_the_expanded_track() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.groups = vec![group("a"), group("b"), group("c")];
    app.selected = 2;
    app.expand_job = Some((7, app.results_generation, 2, app.groups[2].clone()));
    let report = CandidateReport {
        candidates: vec![
            candidate(&release("c"), "one.flac", 24, 96000),
            candidate(&release("c"), "two.flac", 16, 44100),
        ],
        ..CandidateReport::default()
    };
    app.apply_worker_event(WorkerEvent::Expand(7, Ok(report)));
    assert_eq!(app.screen, Screen::Candidates);
    key(&mut app, KeyCode::Down);
    assert_eq!(app.selected, 1);
    key(&mut app, KeyCode::Esc);
    assert_eq!(app.screen, Screen::Results);
    assert_eq!(app.selected, 2);
    key(&mut app, KeyCode::Char('a'));
    assert_eq!(app.pending_download, Some(2));
}

#[test]
fn late_ranking_does_not_reopen_dismissed_candidates() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.groups = vec![group("a"), group("b")];
    app.selected = 1;
    app.expand_job = Some((7, app.results_generation, 1, app.groups[1].clone()));
    let partial = || WorkerEvent::ExpandPartial {
        job: 7,
        source: SourceId::Soulseek,
        found: vec![candidate(&release("b"), "one.flac", 16, 44100)],
        total: 2,
    };
    app.apply_worker_event(partial());
    assert_eq!(app.screen, Screen::Candidates);
    key(&mut app, KeyCode::Esc);
    app.apply_worker_event(partial());
    assert_eq!(app.screen, Screen::Results);
    app.apply_worker_event(WorkerEvent::Expand(7, Ok(CandidateReport::default())));
    assert_eq!(app.screen, Screen::Results);
    assert_eq!(app.selected, 1);
    assert!(app.expanded.is_none());
    assert!(app.expand_job.is_none());
}

#[test]
fn switching_tabs_keeps_ranking_in_the_background() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.groups = vec![group("a"), group("b")];
    app.selected = 1;
    app.expand_job = Some((7, app.results_generation, 1, app.groups[1].clone()));
    key(&mut app, KeyCode::Char('s'));
    key(&mut app, KeyCode::Down);
    let best = candidate(&release("b"), "best.flac", 24, 96000);
    app.apply_worker_event(WorkerEvent::ExpandPartial {
        job: 7,
        source: SourceId::Soulseek,
        found: vec![best.clone()],
        total: 2,
    });
    assert_eq!(app.screen, Screen::Settings);
    assert_eq!(app.selected, 1);
    let report = CandidateReport {
        candidates: vec![best.clone()],
        ..CandidateReport::default()
    };
    app.apply_worker_event(WorkerEvent::Expand(7, Ok(report)));
    assert_eq!(app.screen, Screen::Settings);
    assert_eq!(app.selected, 1);
    for _ in 0..4 {
        key(&mut app, KeyCode::BackTab);
    }
    assert_eq!(app.screen, Screen::Candidates);
    assert_eq!(app.selected, 0);
    assert_eq!(app.expanded, Some(1));
    assert_eq!(app.candidates, vec![best]);
}

#[test]
fn leaving_candidates_keeps_an_already_requested_download() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.groups = vec![group("a"), group("b")];
    app.selected = 1;
    app.expand_job = Some((7, app.results_generation, 1, app.groups[1].clone()));
    app.apply_worker_event(WorkerEvent::ExpandPartial {
        job: 7,
        source: SourceId::Soulseek,
        found: vec![candidate(&release("b"), "one.flac", 16, 44100)],
        total: 2,
    });
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Up);
    let best = candidate(&release("b"), "best.flac", 24, 96000);
    let report = CandidateReport {
        candidates: vec![best.clone()],
        ..CandidateReport::default()
    };
    app.apply_worker_event(WorkerEvent::Expand(7, Ok(report)));
    assert_eq!(app.screen, Screen::Results);
    assert_eq!(app.selected, 0);
    assert!(app.candidates.is_empty());
    assert_eq!(
        app.pending,
        vec![Action::DownloadRanked {
            index: 1,
            candidates: vec![best],
        }]
    );
}

#[test]
fn result_card_explains_how_catalogues_were_matched() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    let mut a = release("Intro");
    a.isrc = Some("GB-ABC-23-45678".into());
    a.duration_sec = Some(100.0);
    let mut b = a.clone();
    b.source = SourceId::Spotify;
    b.isrc = Some("gbabc2345678".into());
    let card = |app: &App| render_rows(app, 120, 30).join("\n");
    app.groups = crate::matching::group_releases(vec![a.clone(), b.clone()], 2.0);
    assert!(card(&app).contains("Совпадение: ISRC"));
    b.isrc = None;
    b.duration_sec = Some(101.5);
    app.groups = crate::matching::group_releases(vec![a.clone(), b.clone()], 2.0);
    assert!(card(&app).contains("Совпадение: теги и длительность"));
    b.duration_sec = None;
    app.groups = crate::matching::group_releases(vec![a.clone(), b], 2.0);
    assert!(card(&app).contains("Совпадение: только теги"));
    app.groups = crate::matching::group_releases(vec![a], 2.0);
    assert!(!card(&app).contains("Совпадение:"));
}
