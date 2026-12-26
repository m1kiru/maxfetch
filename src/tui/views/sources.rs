//! Registry diagnostics are local, not a connectivity probe.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};

use crate::sources::{AuthState, SourceStatus};
use crate::tui::App;
use crate::tui::views::{hint_style, render_scrollbar, search, truncate};

pub fn render(frame: &mut Frame, area: Rect, app: &App) -> usize {
    let enabled = search::enabled(app);
    let total = app.status.len();
    let on = if total == 0 { 0 } else { enabled.len() };
    let title = format!("Источники · включено {on}/{total}");
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if total == 0 {
        let message = "Нет данных · c обновить статус";
        frame.render_widget(Line::styled(message, hint_style()), inner);
        return 0;
    }

    let selected = app.sources_selected.min(total - 1);
    let current = &app.status[selected];
    let detail_height = match inner.height {
        0..=4 => 0,
        5..=8 => inner.height - 4,
        _ => 3,
    };
    let [list, details] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(detail_height)]).areas(inner);
    let viewport = usize::from(list.height / 2).max(1);
    let width = usize::from(list.width).saturating_sub(usize::from(total > viewport));
    let items = app.status.iter().enumerate().map(|(i, status)| {
        let cursor = if i == selected { "›" } else { " " };
        let mark = if enabled.contains(&status.id) {
            "[x]"
        } else {
            "[ ]"
        };
        let auth = match status.auth {
            AuthState::Ok => "вход выполнен",
            AuthState::NotNeeded => "вход не нужен",
            AuthState::Missing => "нет авторизации",
            AuthState::Expired => "войдите снова",
        };
        let name = status.id.as_str();
        let title = format!("{cursor} {mark} {name} · {auth}");
        let mut headline = Line::from(truncate(&title, width));
        if i == selected {
            headline = headline.style(Style::new().add_modifier(Modifier::REVERSED));
        }
        let caps = format!("    {}", capabilities(status));
        ListItem::new(vec![
            headline,
            Line::styled(truncate(&caps, width), hint_style()),
        ])
    });
    let mut state = ListState::default().with_selected(Some(selected));
    frame.render_stateful_widget(List::new(items), list, &mut state);
    render_scrollbar(frame, list, total, state.offset() as u16, 2);

    let description = current.detail.as_deref().unwrap_or(match current.auth {
        AuthState::Missing => "Проверьте настройки входа в credentials.toml",
        AuthState::Expired => "Обновите данные для входа",
        _ => "Локальный статус · сеть не проверялась",
    });
    let detail = Paragraph::new(description).wrap(Wrap { trim: true });
    frame.render_widget(detail, details);
    viewport
}

fn capabilities(status: &SourceStatus) -> &'static str {
    let caps = &status.capabilities;
    if caps.metadata_only {
        "только метаданные"
    } else if caps.audio && caps.lossless {
        "аудио · lossless"
    } else if caps.audio {
        "аудио"
    } else {
        "нет аудио"
    }
}
