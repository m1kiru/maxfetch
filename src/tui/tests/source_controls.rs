use super::*;

fn key(app: &mut App, code: KeyCode) {
    app.on_key(KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
}

fn sources() -> App {
    let mut config = Config::default();
    config.sources.enabled.clear();
    let mut app = App::new(config);
    app.screen = Screen::Sources;
    app.set_statuses(streaming::catalogs().source_statuses());
    app
}

#[test]
fn space_uses_registry_order_and_preserves_other_sources() {
    let mut app = sources();
    key(&mut app, KeyCode::Char(' '));
    let enabled = crate::sources::enabled_in(&SourceId::ALL, &app.config);
    assert_eq!(enabled.len(), SourceId::ALL.len() - 1);
    assert!(!enabled.contains(&SourceId::Bandcamp));
    assert!(enabled.contains(&SourceId::Soulseek));
    assert!(app.dirty);
    let text = render_text(&app);
    assert!(text.contains("› [ ] bandcamp"));
    assert!(text.contains("[x] soulseek"));
    assert!(text.contains("Tab сохранить"));
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.pending, vec![Action::SaveConfig]);
    let settings = render_text(&app);
    assert!(settings.contains("[ ] bandcamp"));
    assert!(settings.contains("[x] soulseek"));
}

#[test]
fn settings_and_sources_never_turn_the_last_toggle_into_enable_all() {
    let mut app = sources();
    key(&mut app, KeyCode::Tab);
    assert!(render_text(&app).contains("[x] bandcamp"));
    app.config.sources.enabled = vec!["soulseek".into(), "custom".into()];
    key(&mut app, KeyCode::Char(' '));
    assert!(render_text(&app).contains("последний источник"));
    key(&mut app, KeyCode::BackTab);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Char(' '));
    assert_eq!(app.config.sources.enabled, ["soulseek", "custom"]);
    assert!(!app.dirty);
    assert!(app.pending.is_empty());
    key(&mut app, KeyCode::Up);
    key(&mut app, KeyCode::Char(' '));
    let expected = ["soulseek", "custom", "bandcamp"];
    assert_eq!(app.config.sources.enabled, expected);
}

#[test]
fn refresh_keeps_identity_and_separates_login_from_enabled_state() {
    let mut app = sources();
    let mut statuses = app.status.clone();
    statuses.reverse();
    key(&mut app, KeyCode::Char('c'));
    assert_eq!(app.pending.pop(), Some(Action::CheckSources));
    app.sources_job = Some(7);
    app.apply_worker_event(WorkerEvent::Statuses(7, statuses));
    assert_eq!(app.status[app.sources_selected].id, SourceId::Bandcamp);
    key(&mut app, KeyCode::Home);
    key(&mut app, KeyCode::Down);
    let mut status = app.status[app.sources_selected].clone();
    status.detail = Some("проверьте credentials.toml".into());
    status.capabilities.needs_auth = true;
    app.set_statuses(vec![status]);
    assert_eq!(app.sources_selected, 0);
    for (width, height) in [(40, 12), (80, 24), (120, 30)] {
        let text = render_rows(&app, width, height).join("\n");
        assert!(text.contains("› [x] tidal"), "{text}");
        assert!(text.contains("нет авторизации"));
        assert!(text.contains("credentials.toml"));
        assert!(text.contains("lossless"));
    }
    app.set_statuses(vec![]);
    key(&mut app, KeyCode::Char(' '));
    assert!(!app.dirty);
}

#[tokio::test]
async fn the_next_search_uses_the_new_selection_without_restarting_the_worker() {
    let mut app = sources();
    let mut worker = worker::start_with(|| Ok(streaming::catalogs())).unwrap();
    app.query = "song".into();
    app.config.sources.enabled = vec!["bandcamp".into(), "soulseek".into()];
    for (index, expected) in [(0, "beta"), (1, "alpha")] {
        app.sources_selected = index;
        key(&mut app, KeyCode::Char(' '));
        apply_action(&mut app, &worker, Action::Search);
        settle(&mut app, &mut worker).await;
        assert_eq!(app.groups.len(), 1);
        assert_eq!(app.groups[0].primary.title, expected);
        assert_eq!(app.search_progress.as_ref().unwrap().len(), 1);
        key(&mut app, KeyCode::Char(' '));
    }
}

#[tokio::test]
async fn disabled_source_is_not_queried_by_expand_or_new_queue_rows() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_in(dir.path());
    let source = Flaky::new();
    let calls = source.candidates_calls.clone();
    let pipeline = pipeline(source, &cfg);
    let mut worker = worker::start_with(move || Ok(pipeline)).unwrap();
    let mut app = App::new(cfg);
    app.config.sources.enabled = vec!["bandcamp".into()];
    app.groups.push(group("song"));
    app.screen = Screen::Results;
    apply_action(&mut app, &worker, Action::Expand);
    settle(&mut app, &mut worker).await;
    assert_eq!(*calls.lock().unwrap(), 0);
    app.screen = Screen::Results;
    apply_action(&mut app, &worker, Action::DownloadMarked);
    settle(&mut app, &mut worker).await;
    assert_eq!(app.downloads.len(), 1);
    assert_eq!(*calls.lock().unwrap(), 0);
}

#[test]
fn a_switch_discards_obsolete_candidates_but_keeps_confirmed_work() {
    for confirmed in [false, true] {
        let mut app = sources();
        app.groups.push(group("track"));
        app.expand_job = Some((7, app.results_generation, 0, app.groups[0].clone()));
        app.expanded = Some(0);
        app.candidates = vec![candidate(&release("track"), "a.flac", 16, 44100)];
        let report = CandidateReport {
            candidates: app.candidates.clone(),
            ..CandidateReport::default()
        };
        app.pending_download = confirmed.then_some(0);
        key(&mut app, KeyCode::Char(' '));
        app.apply_worker_event(WorkerEvent::Expand(7, Ok(report)));
        assert!(app.expanded.is_none() && app.candidates.is_empty());
        if confirmed {
            assert!(matches!(app.pending[..], [Action::DownloadRanked { .. }]));
        } else {
            assert_eq!(app.pending, [Action::CancelExpand(7)]);
        }
    }
}

#[test]
fn source_pages_use_only_visible_rows_and_help_blocks_toggles() {
    let mut app = sources();
    let backend = ratatui::backend::TestBackend::new(40, 12);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|f| render_live(f, &mut app)).unwrap();
    key(&mut app, KeyCode::PageDown);
    assert_eq!(app.sources_selected, 2);
    key(&mut app, KeyCode::Char('?'));
    key(&mut app, KeyCode::Char(' '));
    assert!(!app.dirty);
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::End);
    let text = render_rows(&app, 40, 12).join("\n");
    assert!(text.contains("› [x] deezer"), "{text}");
}
