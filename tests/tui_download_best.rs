//! DownloadBest on Results goes through Expand first; rejection reasons stay
//! visible in the Candidates view.
//!
//! The ruling these tests pin: pressing `a` on Results must arm a pending
//! download intent and request candidates (Expand), never submit a download
//! directly; the ranked candidates the Expand returns feed the download, and
//! the user is not left on the Candidates screen. The ranking's rejected
//! candidates are rendered with their reasons, localized for the UI.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maxfetch::config::Config;
use maxfetch::matching::{GroupKind, ReleaseGroup};
use maxfetch::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use maxfetch::tui::{App, Screen};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

const LOSSLESS_FILTER_REASON: &str = "отброшен lossless-фильтром: в выдаче есть lossless-кандидаты";

fn press(app: &mut App, code: KeyCode) {
    app.on_key(KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
}

fn group(title: &str) -> ReleaseGroup {
    ReleaseGroup {
        kind: GroupKind::Release,
        primary: Release {
            title: title.into(),
            artist: "Daft Punk".into(),
            album: None,
            track_no: None,
            duration_sec: None,
            isrc: None,
            year: None,
            source: SourceId::Soulseek,
            source_item_id: "r".into(),
        },
        members: Vec::new(),
        sources: vec![SourceId::Soulseek],
    }
}

fn lossless_candidate() -> Candidate {
    Candidate {
        source: SourceId::Soulseek,
        release: group("Get Lucky").primary,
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
    }
}

fn lossy_candidate() -> Candidate {
    Candidate {
        source: SourceId::Qobuz,
        release: group("Get Lucky").primary,
        quality: Quality {
            lossless: false,
            container: Container::Mp3,
            bit_depth: None,
            sample_rate: Some(44_100),
            bitrate_kbps: Some(128),
        },
        size_bytes: Some(4_000),
        locator: Locator::Qobuz {
            track_id: "q1".into(),
            format_id: 27,
        },
    }
}

fn draw_rows(app: &App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| maxfetch::tui::render(frame, app))
        .unwrap();
    (0..buffer_height(&terminal))
        .map(|y| {
            (0..width)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect()
        })
        .collect()
}

fn buffer_height(terminal: &Terminal<TestBackend>) -> u16 {
    terminal.backend().buffer().area.height
}

fn draw_text(app: &App, width: u16, height: u16) -> String {
    draw_rows(app, width, height).join("\n")
}

#[test]
fn quality_policy_cycles_in_settings_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(Config::default());
    app.screen = Screen::Settings;
    for policy in ["lossless_only", "ask", "best"] {
        press(&mut app, KeyCode::Char('p'));
        let text = draw_text(&app, 80, 24);
        assert!(text.contains(policy), "{text}");
        app.config.save_to(dir.path()).unwrap();
        let config = Config::load_from(dir.path()).unwrap();
        let saved = toml::to_string(&config).unwrap();
        assert!(saved.contains(&format!("quality_policy = \"{policy}\"")));
    }
}

/// `a` on Results must arm the intent and ask for candidates (Expand), not
/// start the download outright: no row, no screen change, intent on record.
#[test]
fn download_best_on_results_triggers_expand_first() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Results;
    app.groups = vec![group("Get Lucky")];

    press(&mut app, KeyCode::Char('a'));

    assert_eq!(
        app.pending_download,
        Some(0),
        "the download intent must be armed for the selected group"
    );
    assert_eq!(
        app.screen,
        Screen::Results,
        "the user stays on Results until Expand answers"
    );
    assert!(
        app.downloads.is_empty(),
        "no download row may appear before Expand returns candidates"
    );
    assert!(
        app.candidates.is_empty(),
        "candidates are not known before Expand answers"
    );
}

/// The rejected candidates of the last ranking must be visible with their
/// reason, spelled in Russian, next to the ranked survivors.
#[test]
fn candidates_view_shows_rejection_reason() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Candidates;
    app.groups = vec![group("Get Lucky")];
    app.expanded = Some(0);
    app.candidates = vec![lossless_candidate()];
    app.rejected = vec![(lossy_candidate(), LOSSLESS_FILTER_REASON.into())];

    let text = draw_text(&app, 120, 30);

    assert!(
        text.contains("Отклонено"),
        "the rejection strip must be titled, buffer was: {text:?}"
    );
    assert!(
        text.contains("отброшен lossless-фильтром"),
        "the pipeline's lossless reason must be shown as-is (already Russian): {text:?}"
    );
}

/// The reason strip must survive a narrow terminal: it may truncate the reason
/// text, but it must not panic, overflow the frame or hide the title.
#[test]
fn candidates_view_keeps_rejections_inside_80_columns() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Candidates;
    app.groups = vec![group("Get Lucky")];
    app.expanded = Some(0);
    app.candidates = vec![lossless_candidate()];
    app.rejected = vec![
        (lossy_candidate(), LOSSLESS_FILTER_REASON.into()),
        (
            lossy_candidate(),
            "download failed: peer went away mid-transfer".into(),
        ),
    ];

    let rows = draw_rows(&app, 80, 24);

    let joined = rows.join("\n");
    assert!(
        joined.contains("Отклонено"),
        "the rejection strip must render even on 80x24: {joined:?}"
    );
    for (y, row) in rows.iter().enumerate() {
        assert!(
            row.chars().count() <= 80,
            "row {y} overflows the terminal: {row:?}"
        );
    }
}

/// A fresh ranking replaces the rejection list; an empty list must not leave a
/// stale strip behind.
#[test]
fn candidates_view_hides_the_strip_without_rejections() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Candidates;
    app.groups = vec![group("Get Lucky")];
    app.expanded = Some(0);
    app.candidates = vec![lossless_candidate()];
    app.rejected = Vec::new();

    let text = draw_text(&app, 80, 24);

    assert!(
        !text.contains("Отклонено"),
        "no rejections means no rejection strip: {text:?}"
    );
}

/// The English probe/download reasons inherited from the pipeline must be
/// localized on the view layer, not in the pipeline itself.
#[test]
fn english_rejection_reasons_are_localized_in_the_view() {
    let mut app = App::new(Config::default());
    app.screen = Screen::Candidates;
    app.groups = vec![group("Get Lucky")];
    app.expanded = Some(0);
    app.candidates = vec![lossless_candidate()];
    app.rejected = vec![(
        lossy_candidate(),
        "claimed 320 kbps, measured 128 kbps".into(),
    )];

    let text = draw_text(&app, 120, 30);

    assert!(
        text.contains("обещано 320 кбит/с, измерено 128 кбит/с"),
        "the claimed/measured reason must be localized: {text:?}"
    );
    assert!(
        !text.contains("claimed 320 kbps"),
        "the English wording must not leak into the view: {text:?}"
    );
}
