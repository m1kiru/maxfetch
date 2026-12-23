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
