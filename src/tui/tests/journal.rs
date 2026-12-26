use super::*;

fn key(app: &mut App, code: KeyCode) {
    app.on_key(KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        key(app, KeyCode::Char(c));
    }
}

fn journal() -> App {
    let mut app = App::new(Config::default());
    app.screen = Screen::Log;
    app.query = "мой запрос".into();
    app
}

#[test]
fn journal_search_is_live_and_never_runs_global_shortcuts() {
    let mut app = journal();
    app.log_line("загрузка", "QS Весна");
    app.log_line("поиск", "зимний трек");
    type_text(&mut app, "/qs ВЕС");
    let text = render_rows(&app, 40, 12).join("\n");
    assert!(text.contains("QS Весна") && !text.contains("зимний трек"));
    assert!(text.contains("1/2") && text.contains("qs ВЕС"));
    assert_eq!(app.screen, Screen::Log);
    assert!(!app.should_quit);
    type_text(&mut app, "x");
    assert!(render_text(&app).contains("Нет совпадений"));
    key(&mut app, KeyCode::Backspace);
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "/?");
    key(&mut app, KeyCode::Esc);
    assert!(!app.help);
    assert!(render_text(&app).contains("1/2"));
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::BackTab);
    assert!(!render_text(&app).contains("зимний трек"));
    key(&mut app, KeyCode::Esc);
    assert!(render_text(&app).contains("зимний трек"));
    assert_eq!(app.query, "мой запрос");
    assert!(app.pending.is_empty());
}

#[test]
fn journal_categories_overlap_on_real_failures_and_combine_with_text() {
    let mut app = journal();
    app.log_line("поиск", "найдено групп: 2");
    app.log_line("загрузка", "готовый трек");
    app.log_line("ошибка", "нет места");
    app.apply_worker_event(WorkerEvent::Log("qobuz: таймаут".into()));
    stage_row(&mut app, 7, &group("broken"));
    app.apply_download(7, 0, 1, SourceId::Soulseek, Err("сбой записи".into()));
    type_text(&mut app, "f");
    let errors = render_rows(&app, 80, 24).join("\n");
    for label in ["Ошибки", "3/5", "нет места", "таймаут", "сбой записи"]
    {
        assert!(errors.contains(label), "{errors}");
    }
    assert!(!errors.contains("готовый трек"));
    type_text(&mut app, "f");
    let downloads = render_text(&app);
    assert!(downloads.contains("готовый трек") && downloads.contains("сбой записи"));
    assert!(!downloads.contains("таймаут"));
    type_text(&mut app, "/BROKEN");
    key(&mut app, KeyCode::Enter);
    assert!(render_text(&app).contains("1/5"));
    type_text(&mut app, "f");
    assert!(render_text(&app).contains("Нет совпадений"));
    key(&mut app, KeyCode::Esc);
    type_text(&mut app, "fff");
    let search = render_text(&app);
    assert!(search.contains("найдено групп: 2") && search.contains("таймаут"));
    assert!(!search.contains("сбой записи"));
    assert_eq!(app.log.len(), 5);
}

#[test]
fn journal_pages_skip_hidden_entries_and_keep_the_reading_position() {
    let mut app = journal();
    for i in 0..20 {
        app.log_line("ошибка", format!("запись {i:02}"));
        app.log_line("поиск", "скрыто");
    }
    type_text(&mut app, "f");
    let backend = ratatui::backend::TestBackend::new(40, 12);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|f| render_live(f, &mut app)).unwrap();
    key(&mut app, KeyCode::PageDown);
    assert_eq!(app.selected, 7);
    app.log_line("поиск", "ещё скрыто");
    assert_eq!(app.selected, 7);
    key(&mut app, KeyCode::Tab);
    app.log_line("ошибка", "свежая ошибка");
    key(&mut app, KeyCode::BackTab);
    assert_eq!(app.selected, 8);
    let text = render_rows(&app, 40, 12).join("\n");
    assert!(text.contains("> ошибка запись 12"), "{text}");
    key(&mut app, KeyCode::PageUp);
    assert_eq!(app.selected, 1);
    key(&mut app, KeyCode::End);
    assert_eq!(app.selected, 20);
    key(&mut app, KeyCode::Home);
    app.log_line("ошибка", "самая новая");
    assert_eq!(app.selected, 0);
    assert!(render_text(&app).contains("> ошибка самая новая"));
}

#[test]
fn hidden_events_can_evict_the_last_filtered_entry() {
    let mut app = journal();
    app.log_line("ошибка", "первая");
    app.log_line("ошибка", "вторая");
    for _ in 2..LOG_LIMIT {
        app.log_line("поиск", "скрыто");
    }
    type_text(&mut app, "f");
    key(&mut app, KeyCode::End);
    assert_eq!(app.selected, 1);
    app.log_line("поиск", "третья");
    assert_eq!(app.selected, 0);
    app.log_line("поиск", "четвёртая");
    assert_eq!(app.log.len(), LOG_LIMIT);
    assert!(render_text(&app).contains("Нет совпадений"));
    app.log_line("ошибка", "новая");
    assert!(render_text(&app).contains("> ошибка новая"));
}

#[test]
fn typing_in_the_journal_defers_a_lossy_prompt() {
    let mut app = journal();
    stage_row(&mut app, 7, &group("song"));
    type_text(&mut app, "/loss");
    let prompt = worker::LossyPrompt {
        track: "song".into(),
        reason: "нет lossless".into(),
        offer: "mp3".into(),
        row: 0,
        generation: 1,
    };
    app.apply_worker_event(WorkerEvent::ConfirmLossy(7, prompt));
    type_text(&mut app, "y");
    assert!(app.deferred.contains_key(&0));
    assert!(app.pending.is_empty());
    assert!(render_text(&app).contains("Фильтр: lossy"));
}
