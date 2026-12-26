use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph, Wrap};

use super::dashboard::{Mode, with_queue};
use super::{hint_style, truncate_middle};
use crate::model::SourceId;
use crate::sources::{AuthState, enabled_in};
use crate::tui::App;

pub(in crate::tui) fn enabled(app: &App) -> Vec<SourceId> {
    if app.status.is_empty() {
        return enabled_in(&SourceId::ALL, &app.config);
    }
    let registered: Vec<_> = app.status.iter().map(|s| s.id).collect();
    enabled_in(&registered, &app.config)
}

pub fn render(frame: &mut Frame, area: Rect, app: &App) {
    let (mode, main) = with_queue(frame, area, app);
    let compact = mode == Mode::Compact;
    let [input, hints, sources] = Layout::vertical([
        Constraint::Length(if compact { 1 } else { 3 }),
        Constraint::Length(if compact { 1 } else { 2 }),
        Constraint::Min(0),
    ])
    .areas(main);
    let cursor = if app.editing || !app.search_command_mode {
        "_"
    } else {
        ""
    };
    let field = format!("Запрос: {}{cursor}", app.query);
    let mut block = Block::default();
    if !compact {
        block = Block::bordered().title("Поиск");
    }
    let width = usize::from(block.inner(input).width);
    let field = truncate_middle(&field, width);
    frame.render_widget(Paragraph::new(field).block(block), input);
    let hint = if let Some(error) = app.input_error.as_deref() {
        error
    } else if compact {
        "Трек, исполнитель, ссылка или ISRC"
    } else {
        "Введите название трека, исполнителя, ссылку или ISRC."
    };
    frame.render_widget(Line::styled(hint, hint_style()), hints);

    let ids = enabled(app);
    let mut ready = Vec::new();
    let mut unavailable = Vec::new();
    for source in app.status.iter().filter(|s| ids.contains(&s.id)) {
        match source.auth {
            AuthState::Ok | AuthState::NotNeeded => ready.push(source.id.as_str()),
            AuthState::Missing | AuthState::Expired => unavailable.push(source.id.as_str()),
        }
    }
    let mut lines = Vec::new();
    let title = if app.status.is_empty() && !ids.is_empty() {
        "Проверяем источники".into()
    } else {
        format!("Доступно: {}/{}", ready.len(), ids.len())
    };
    if !ready.is_empty() {
        lines.push(Line::from(ready.join(", ")));
    } else if !app.status.is_empty() || ids.is_empty() {
        lines.push(Line::from("Проверьте вкладку «Источники»"));
    }
    if !unavailable.is_empty() {
        lines.push(Line::from(format!(
            "Нужен вход: {}",
            unavailable.join(", ")
        )));
    }
    let panel = Paragraph::new(lines)
        .block(Block::bordered().title(title))
        .wrap(Wrap { trim: true });
    frame.render_widget(panel, sources);
}
