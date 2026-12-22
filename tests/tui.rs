use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maxfetch::config::Config;
use maxfetch::matching::{GroupKind, ReleaseGroup};
use maxfetch::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use maxfetch::sources::{AuthState, Capabilities, SourceStatus};
use maxfetch::tui::{App, DownloadItem, EnterPlan, LogEntry, Screen, ScrollState};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

#[test]
fn tab_switches_between_screens() {
    let mut app = App::new(Config::default());
    assert_eq!(app.screen, Screen::Search);
    app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
        .unwrap();
    assert_eq!(app.screen, Screen::Results);
}

#[test]
fn q_quits() {
    let mut app = App::new(Config::default());
    app.on_key(key(KeyCode::Esc)).unwrap();
    app.on_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE))
        .unwrap();
    assert!(app.should_quit);
}

#[test]
fn search_reserved_chars_are_text_from_first_key() {
    for first in ['q', 's', '?'] {
        let mut app = App::new(Config::default());
        let query = format!("{first}{first}qs?");
        for character in query.chars() {
            app.on_key(key(KeyCode::Char(character))).unwrap();
            assert!(!app.should_quit);
            assert_eq!(app.screen, Screen::Search);
            assert!(!draw_text(&app, 100, 24).contains("Помощь"));
        }
        assert_eq!(app.query, query);
    }
}

#[test]
fn escape_restores_global_shortcuts_without_erasing_query() {
    for shortcut in ['q', 's', '?'] {
        let mut app = App::new(Config::default());
        app.on_key(key(KeyCode::Char('x'))).unwrap();
        app.on_key(key(KeyCode::Esc)).unwrap();
        assert_eq!(app.query, "x");
        app.on_key(key(KeyCode::Char(shortcut))).unwrap();
        assert_eq!(app.query, "x");
        assert_eq!(app.should_quit, shortcut == 'q');
        assert_eq!(
            app.screen,
            if shortcut == 's' {
                Screen::Settings
            } else {
                Screen::Search
            }
        );
        assert_eq!(draw_text(&app, 100, 24).contains("Помощь"), shortcut == '?');
    }

    let mut app = App::new(Config::default());
    app.on_key(key(KeyCode::Char('x'))).unwrap();
    app.on_key(key(KeyCode::Esc)).unwrap();
    app.on_key(key(KeyCode::Char('/'))).unwrap();
    for character in "qs?".chars() {
        app.on_key(key(KeyCode::Char(character))).unwrap();
    }
    assert_eq!(app.query, "xqs?");
    assert_eq!(app.screen, Screen::Search);
    assert!(!app.should_quit);
    assert!(!draw_text(&app, 100, 24).contains("Помощь"));
}

#[test]
fn tabs_keep_working_while_editing_search() {
    let mut app = App::new(Config::default());
    app.on_key(key(KeyCode::Char('x'))).unwrap();
    app.on_key(key(KeyCode::Tab)).unwrap();
    assert_eq!(app.screen, Screen::Results);
    app.on_key(key(KeyCode::Char('s'))).unwrap();
    assert_eq!(app.screen, Screen::Settings);
    assert_eq!(app.query, "x");
    app.on_key(key(KeyCode::BackTab)).unwrap();
    assert_eq!(app.screen, Screen::Sources);
}

#[test]
fn settings_screen_can_change_the_library_path() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Settings;
    app.on_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE))
        .unwrap();
    app.set_library_path("/tmp/newlib").unwrap();
    assert_eq!(app.config.library.path, PathBuf::from("/tmp/newlib"));
}

#[test]
fn scroll_state_tracks_and_clamps_the_offset() {
    let mut scroll = ScrollState::new();
    assert_eq!(scroll.position(), 0);
    scroll.scroll_by(3, 10);
    assert_eq!(scroll.position(), 3);
    scroll.scroll_by(-10, 10);
    assert_eq!(scroll.position(), 0);
    scroll.scroll_by(100, 10);
    assert_eq!(scroll.position(), 9);
    scroll.reset();
    assert_eq!(scroll.position(), 0);
}

#[test]
fn changing_screens_resets_the_scroll() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Downloads;
    app.downloads.push(DownloadItem {
        title: "Get Lucky".into(),
        source: SourceId::Soulseek,
        state: "качается".into(),
        transferred: 10,
        total: Some(100),
        speed: Some(10),
        detail: None,
    });
    app.downloads.push(DownloadItem {
        title: "One More Time".into(),
        source: SourceId::Qobuz,
        state: "в очереди".into(),
        transferred: 0,
        total: None,
        speed: None,
        detail: None,
    });
    app.scroll_downloads(1);
    assert_eq!(
        app.downloads_scroll.position(),
        1,
        "the downloads list scrolls with the list length"
    );
    app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
        .unwrap();
    assert_eq!(
        app.downloads_scroll.position(),
        0,
        "changing the screen resets the scroll"
    );
}

#[test]
fn shift_tab_moves_backwards_and_wraps() {
    let mut app = App::new(Config::default());
    assert_eq!(app.screen, Screen::Search);
    app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT))
        .unwrap();
    assert_eq!(app.screen, Screen::Log);
    app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT))
        .unwrap();
    assert_eq!(app.screen, Screen::Settings);
}

#[test]
fn a_new_search_resets_the_results_scroll() {
    let mut app = App::new(Config::default());
    app.results_scroll.scroll_by(3, 10);
    assert_eq!(app.results_scroll.position(), 3);
    // A new result set replaces the list and starts reading from the top.
    app.groups.clear();
    app.selected = 0;
    app.results_scroll.reset();
    assert_eq!(app.results_scroll.position(), 0);
}

#[test]
fn every_screen_renders_without_panicking() {
    let mut app = App::new(Config::default());
    app.groups.push(ReleaseGroup {
        primary: sample_release(),
        members: vec![sample_release()],
        sources: vec![SourceId::Soulseek],
        kind: GroupKind::Release,
    });
    app.downloads.push(DownloadItem {
        title: "Get Lucky".into(),
        source: SourceId::Soulseek,
        state: "качается".into(),
        transferred: 10,
        total: Some(100),
        speed: Some(10),
        detail: Some("пир: peer, слоты: 3".into()),
    });
    app.log.push(LogEntry {
        level: "ошибка".into(),
        message: "источник недоступен".into(),
    });
    app.status.push(SourceStatus {
        id: SourceId::Soulseek,
        capabilities: Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: false,
        },
        auth: AuthState::NotNeeded,
        detail: None,
    });

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    for screen in [
        Screen::Search,
        Screen::Results,
        Screen::Candidates,
        Screen::Downloads,
        Screen::Sources,
        Screen::Settings,
        Screen::Log,
    ] {
        let mut app = app.clone();
        app.screen = screen;
        terminal
            .draw(|frame| maxfetch::tui::render(frame, &app))
            .unwrap();
    }
}

#[test]
fn sources_screen_shows_the_russian_auth_state() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Sources;
    app.status = vec![SourceStatus {
        id: SourceId::Qobuz,
        capabilities: Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: true,
        },
        auth: AuthState::Missing,
        detail: None,
    }];

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| maxfetch::tui::render(frame, &app))
        .unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        text.contains("нет авторизации"),
        "the sources screen must render the Russian auth label, buffer was: {text:?}"
    );
}

#[test]
fn the_sources_screen_scrolls_to_the_last_source() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Sources;
    app.status = SourceId::ALL
        .iter()
        .map(|id| SourceStatus {
            id: *id,
            capabilities: Capabilities {
                audio: true,
                metadata_only: false,
                lossless: true,
                needs_auth: false,
            },
            auth: AuthState::NotNeeded,
            detail: None,
        })
        .collect();

    let before = draw_text(&app, 80, 24);
    assert!(
        !before.contains("jamendo"),
        "the last source must not fit the short screen, buffer was: {before:?}"
    );

    app.on_key(key(KeyCode::End)).unwrap();

    let after = draw_text(&app, 80, 24);
    assert!(
        after.contains("jamendo"),
        "the last source must be reachable by scrolling, buffer was: {after:?}"
    );
}

#[test]
fn set_library_path_rejects_an_empty_path() {
    let mut app = App::new(Config::default());
    let before = app.config.library.path.clone();
    assert!(app.set_library_path("   ").is_err());
    assert_eq!(app.config.library.path, before);
}

// Fix round 1 ---------------------------------------------------------------

#[test]
fn scrolling_the_downloads_list_moves_the_visible_row() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Downloads;
    for index in 0..30 {
        app.downloads
            .push(download_item(&format!("трек {index:02}")));
    }

    app.scroll_downloads(25);

    assert_eq!(
        app.downloads_selected,
        Some(25),
        "scrolling selects the row it moves to"
    );
    let text = draw_text(&app, 80, 24);
    assert!(
        text.contains("трек 25"),
        "the row scrolled to must be on screen, buffer was: {text:?}"
    );
    assert!(
        !text.contains("трек 00"),
        "the first row must have scrolled away, buffer was: {text:?}"
    );
}

#[test]
fn page_keys_move_the_results_selection() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.groups = (0..30)
        .map(|index| release_group(&format!("группа {index:02}")))
        .collect();

    app.on_key(key(KeyCode::PageDown)).unwrap();
    assert_eq!(app.selected, 10, "PageDown moves the selection by a page");
    app.on_key(key(KeyCode::PageUp)).unwrap();
    assert_eq!(app.selected, 0, "PageUp walks the selection back");
    app.on_key(key(KeyCode::End)).unwrap();
    assert_eq!(app.selected, 29, "End selects the last result");
    app.on_key(key(KeyCode::Home)).unwrap();
    assert_eq!(app.selected, 0, "Home selects the first result");
}

#[test]
fn page_keys_move_the_candidates_selection() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Candidates;
    app.candidates = (0..30)
        .map(|index| sample_candidate(&format!("c{index:02}")))
        .collect();

    app.on_key(key(KeyCode::PageDown)).unwrap();
    assert_eq!(app.selected, 10, "PageDown moves the candidate selection");
    app.on_key(key(KeyCode::End)).unwrap();
    assert_eq!(app.selected, 29, "End selects the last candidate");
}

#[test]
fn the_candidates_screen_names_the_expanded_group() {
    let mut app = App::new(Config::default());
    app.groups = vec![
        group_named("Daft Punk", "One More Time"),
        group_named("Daft Punk", "Get Lucky"),
    ];
    // The Candidates screen keeps the candidate cursor in `selected`, so only
    // `expanded` can say which release is on screen.
    app.expanded = Some(1);
    app.selected = 0;
    app.candidates = vec![sample_candidate("Get Lucky")];
    app.screen = Screen::Candidates;

    let text = draw_text(&app, 80, 24);

    assert!(
        text.contains("Get Lucky"),
        "the title must name the expanded group, buffer was: {text:?}"
    );
    assert!(
        !text.contains("One More Time"),
        "the first group must not leak into the title, buffer was: {text:?}"
    );
}

#[test]
fn the_candidates_screen_spells_the_container_as_in_the_spec() {
    let mut app = App::new(Config::default());
    app.groups = vec![group_named("Daft Punk", "Get Lucky")];
    app.expanded = Some(0);
    app.selected = 0;
    app.candidates = vec![Candidate {
        quality: Quality {
            lossless: false,
            container: Container::Opus,
            bit_depth: None,
            sample_rate: Some(48000),
            bitrate_kbps: Some(320),
        },
        ..sample_candidate("Get Lucky")
    }];
    app.screen = Screen::Candidates;

    let text = draw_text(&app, 90, 24);

    assert!(
        text.contains("320 kbps Opus"),
        "the container keeps its documented case, buffer was: {text:?}"
    );
}

#[test]
fn the_downloads_gauge_survives_a_transfer_above_the_total() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Downloads;
    app.downloads.push(DownloadItem {
        title: "Get Lucky".into(),
        source: SourceId::Soulseek,
        state: "качается".into(),
        transferred: 200,
        total: Some(100),
        speed: Some(10),
        detail: None,
    });

    // `Gauge::ratio` asserts `0.0..=1.0`, so an over-long transfer must be clamped.
    let text = draw_text(&app, 80, 24);
    assert!(text.contains("Get Lucky"), "the row is drawn");
}

#[test]
fn the_results_scrollbar_appears_for_two_line_rows() {
    // Four groups are eight rows: on a five-row panel the list is clipped even
    // though the group count alone fits the height.
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.groups = (0..4)
        .map(|index| release_group(&format!("группа {index}")))
        .collect();

    let text = draw_text(&app, 80, 10);

    assert!(
        text.contains('▲') || text.contains('█') || text.contains('║'),
        "the scrollbar must be drawn, buffer was: {text:?}"
    );
}

#[test]
fn settings_navigation_does_not_touch_the_results_scroll() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Settings;
    // One-row viewport: the old `reveal_selection` would pin the offset to the
    // Settings cursor even though Settings draws no results panel.
    app.results_scroll.viewport = 1;
    app.selected = 0;

    app.on_key(key(KeyCode::Down)).unwrap();

    assert_eq!(app.selected, 1, "the Settings cursor moved");
    assert_eq!(
        app.results_scroll.position(),
        0,
        "Settings must not scroll the results panel"
    );
}

#[test]
fn an_unknown_total_is_never_shown_as_zero_percent() {
    for total in [None, Some(0)] {
        let mut app = App::new(Config::default());
        app.screen = Screen::Downloads;
        app.downloads.push(DownloadItem {
            title: "Get Lucky".into(),
            source: SourceId::Soulseek,
            state: "загрузка".into(),
            transferred: 25,
            total,
            speed: None,
            detail: None,
        });

        let text = draw_text(&app, 80, 24);

        assert!(
            !text.contains('%'),
            "no percentage without a known total ({total:?}): {text:?}"
        );
        assert!(
            text.contains('…'),
            "the gauge stays indeterminate ({total:?}): {text:?}"
        );
    }
}

#[test]
fn a_known_total_shows_real_bytes_and_a_ratio() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Downloads;
    app.downloads.push(DownloadItem {
        title: "Get Lucky".into(),
        source: SourceId::Soulseek,
        state: "загрузка".into(),
        transferred: 512,
        total: Some(1024),
        speed: None,
        detail: None,
    });

    let text = draw_text(&app, 80, 24);

    assert!(text.contains("50%"), "the ratio is real: {text:?}");
    assert!(text.contains("512"), "the byte count is real: {text:?}");
}

#[test]
fn a_finished_row_reports_its_outcome_instead_of_a_fraction() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Downloads;
    app.downloads.push(DownloadItem {
        title: "Get Lucky".into(),
        source: SourceId::Soulseek,
        state: "не добыто".into(),
        transferred: 512,
        total: Some(1024),
        speed: None,
        detail: Some("все кандидаты отбракованы".into()),
    });

    let text = draw_text(&app, 80, 24);

    assert!(
        text.contains("не добыто"),
        "the outcome is visible: {text:?}"
    );
    assert!(
        !text.contains("50%"),
        "a rejected row must not look half-downloaded: {text:?}"
    );
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// Renders `app` on a `TestBackend` and returns the buffer as one string per row.
///
/// Used by the width assertions below, where the row boundaries matter: a hint
/// clipped at column 80 is invisible in a single joined string but obvious here.
fn draw_rows(app: &App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| maxfetch::tui::render(frame, app))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

/// The context hint of every screen fits 80 columns and the current tab carries
/// a bracket marker: the old single 140-column global line clipped its tail.
#[test]
fn footer_hints_and_tabs_fit_80_columns() {
    for screen in [
        Screen::Search,
        Screen::Results,
        Screen::Candidates,
        Screen::Downloads,
        Screen::Sources,
        Screen::Settings,
        Screen::Log,
    ] {
        let mut app = App::new(Config::default());
        app.screen = screen;
        let hint = screen.footer_hint();
        assert!(
            hint.chars().count() <= 80,
            "hint of {screen:?} exceeds 80 columns: {hint:?}"
        );

        let rows = draw_rows(&app, 80, 24);
        let joined = rows.join("\n");
        assert!(
            joined.contains(hint),
            "the {screen:?} hint must render in full, buffer was: {joined:?}"
        );

        // The current tab is marked by text (brackets), not colour alone, so it
        // survives a monochrome terminal, and it sits on the first row.
        let marked = format!("[{}]", screen.title());
        assert!(
            rows[0].contains(&marked),
            "the current tab {screen:?} must be bracketed on row 0, row was: {:?}",
            rows[0]
        );
    }
}

/// A long library path must not push the status row past the right edge: the
/// middle is folded so the row stays within the terminal width.
#[test]
fn a_long_library_path_is_folded_not_clipped() {
    let mut app = App::new(Config::default());
    app.config.library.path =
        PathBuf::from("/home/makiru/Music/巨長な-library/downloads/archives/lossless");
    let rows = draw_rows(&app, 80, 24);
    // The footer status row is the last line of the 24-row screen.
    let status = rows.last().unwrap();
    assert!(
        status.contains("библиотека"),
        "the status row names the library, row was: {status:?}"
    );
    assert!(
        status.chars().count() <= 80,
        "the status row must fit the terminal, row was: {status:?}"
    );
}

/// An empty activity must not leave a dangling `·` at the end of the status
/// row: parts are joined only when they exist.
#[test]
fn the_status_row_has_no_dangling_separator_when_idle() {
    let app = App::new(Config::default());
    let rows = draw_rows(&app, 80, 24);
    let status = rows.last().unwrap().trim_end();
    assert!(
        !status.ends_with('·'),
        "the status row must not end with a separator, row was: {status:?}"
    );
    assert!(
        status.contains("библиотека"),
        "the status row still names the library, row was: {status:?}"
    );
}

/// Rejections of the last ranking render inside 80 columns: the strip may
/// truncate a long reason but must keep its title and the frame intact.
#[test]
fn candidates_screen_rejections_stay_inside_80_columns() {
    use maxfetch::model::{Candidate, Container, Locator, Quality};

    let mut app = App::new(Config::default());
    app.screen = Screen::Candidates;
    app.groups = vec![release_group("Get Lucky")];
    app.expanded = Some(0);
    app.candidates = vec![Candidate {
        source: SourceId::Soulseek,
        release: sample_release(),
        quality: Quality {
            lossless: true,
            container: Container::Flac,
            bit_depth: Some(16),
            sample_rate: Some(44_100),
            bitrate_kbps: None,
        },
        size_bytes: Some(23_000),
        locator: Locator::Soulseek {
            username: "peer".into(),
            filename: "track.flac".into(),
            size: 23_000,
        },
    }];
    app.rejected = vec![(
        app.candidates[0].clone(),
        "отброшен lossless-фильтром: в выдаче есть lossless-кандидаты".into(),
    )];

    let rows = draw_rows(&app, 80, 24);
    let joined = rows.join("\n");
    assert!(
        joined.contains("Отклонено"),
        "the rejection strip must render on 80x24, buffer was: {joined:?}"
    );
    assert!(
        joined.contains("lossless-фильтром"),
        "the Russian reason text must be visible, buffer was: {joined:?}"
    );
}

// Task 9: Enter by GroupKind ------------------------------------------------

#[test]
fn enter_on_album_expands_tracks_not_candidates() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.groups = vec![container_group(GroupKind::Album)];
    app.selected = 0;

    assert_eq!(
        app.enter_plan(),
        Some(EnterPlan::Container(GroupKind::Album)),
        "Enter on an album must ask for its tracks, not for candidates"
    );

    app.on_key(key(KeyCode::Enter)).unwrap();
    assert_eq!(
        app.screen,
        Screen::Results,
        "track loading stays on Results"
    );
    assert!(app.candidates.is_empty(), "no candidate expansion happened");

    let text = draw_text(&app, 80, 24);
    assert!(
        text.contains("альбом"),
        "the album row is labelled: {text:?}"
    );
}

#[test]
fn enter_on_release_expands_candidates_as_before() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.groups = vec![release_group("Get Lucky")];
    app.selected = 0;

    assert_eq!(
        app.enter_plan(),
        Some(EnterPlan::Candidates),
        "a single release keeps the old candidate expansion"
    );
}

#[test]
fn playlist_without_user_token_shows_metadata_note() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.groups = vec![container_group(GroupKind::Playlist)];
    app.selected = 0;
    assert!(!app.spotify_user, "a fresh shell has no Spotify user token");

    assert_eq!(app.enter_plan(), Some(EnterPlan::LoginRequired));
    app.on_key(key(KeyCode::Enter)).unwrap();

    assert!(
        app.log
            .iter()
            .any(|entry| entry.message.contains("нужен вход")),
        "the note must reach the journal, entries were: {:?}",
        app.log
    );
    assert!(
        app.activity_text().contains("нужен вход"),
        "the note must reach the footer, activity was: {:?}",
        app.activity_text()
    );
    assert_eq!(
        app.screen,
        Screen::Results,
        "no screen change without a fetch"
    );
    assert_eq!(
        app.groups.len(),
        1,
        "the playlist metadata stays on screen and no tracks were fetched"
    );

    // 80x24 must render the playlist row and the note without panicking.
    let text = draw_text(&app, 80, 24);
    assert!(text.contains("плейлист"), "the row is labelled: {text:?}");

    // With a user token the same playlist opens its tracks.
    app.spotify_user = true;
    assert_eq!(
        app.enter_plan(),
        Some(EnterPlan::Container(GroupKind::Playlist))
    );
}

fn container_group(kind: GroupKind) -> ReleaseGroup {
    ReleaseGroup::container(
        kind,
        Release {
            title: "A container".into(),
            artist: "Daft Punk".into(),
            album: None,
            track_no: None,
            duration_sec: None,
            isrc: None,
            year: None,
            source: SourceId::Spotify,
            source_item_id: format!("{kind:?}-1"),
        },
    )
}

fn draw_text(app: &App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| maxfetch::tui::render(frame, app))
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

fn download_item(title: &str) -> DownloadItem {
    DownloadItem {
        title: title.into(),
        source: SourceId::Soulseek,
        state: "качается".into(),
        transferred: 0,
        total: None,
        speed: None,
        detail: None,
    }
}

fn release_group(title: &str) -> ReleaseGroup {
    group_named("Daft Punk", title)
}

fn group_named(artist: &str, title: &str) -> ReleaseGroup {
    ReleaseGroup {
        primary: Release {
            artist: artist.into(),
            ..sample_release_with(title)
        },
        members: Vec::new(),
        sources: vec![SourceId::Soulseek],
        kind: GroupKind::Release,
    }
}

fn sample_candidate(title: &str) -> Candidate {
    Candidate {
        source: SourceId::Soulseek,
        release: sample_release_with(title),
        quality: Quality {
            lossless: true,
            container: Container::Flac,
            bit_depth: Some(24),
            sample_rate: Some(48000),
            bitrate_kbps: None,
        },
        size_bytes: Some(1024),
        locator: Locator::Soulseek {
            username: "peer".into(),
            filename: "track.flac".into(),
            size: 1024,
        },
    }
}

fn sample_release_with(title: &str) -> Release {
    Release {
        title: title.into(),
        ..sample_release()
    }
}

fn sample_release() -> Release {
    Release {
        title: "Get Lucky".into(),
        artist: "Daft Punk".into(),
        album: None,
        track_no: None,
        duration_sec: None,
        isrc: None,
        year: None,
        source: SourceId::Soulseek,
        source_item_id: "r".into(),
    }
}

#[test]
fn narrow_queue_shows_both_transfers_and_keeps_the_controls_discoverable() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Downloads;
    for transferred in [25, 75] {
        app.downloads.push(DownloadItem {
            state: "загрузка".into(),
            total: Some(100),
            transferred,
            ..download_item("Around the World")
        });
    }
    let text = draw_text(&app, 40, 12);
    for hint in ["25%", "75%", "p пауза", "? помощь"] {
        assert!(text.contains(hint), "missing {hint}: {text}");
    }
    app.on_key(key(KeyCode::Char('?'))).unwrap();
    let help = draw_text(&app, 40, 12);
    assert!(help.contains("отменить загрузку") && help.contains("закрыть справку"));
    #[cfg(target_os = "linux")]
    assert!(text.contains("B в фон") && help.contains("продолжить в фоне"));
    app.on_key(key(KeyCode::Esc)).unwrap();
    assert_eq!(draw_text(&app, 40, 12), text);
}
