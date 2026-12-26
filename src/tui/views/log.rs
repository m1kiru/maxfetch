//! Log screen: the in-memory journal, freshest entry first.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, List, ListItem, ListState};

use crate::tui::App;
use crate::tui::views::{hint_style, render_scrollbar, truncate};

pub fn render(frame: &mut Frame, area: Rect, app: &App) -> usize {
    let entries: Vec<_> = app.journal_entries().collect();
    let count = entries.len();
    let total = app.log.len();
    let category = app.journal.label();
    let title = format!("Журнал · {category} ({count}/{total})");
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let height = usize::from(inner.height);
    if count == 0 {
        let message = if total == 0 {
            "Записей пока нет"
        } else {
            "Нет совпадений · Esc сбросить фильтры"
        };
        frame.render_widget(Line::styled(message, hint_style()), inner);
        return height;
    }

    let selected = app.selected.min(count - 1);
    let width = usize::from(inner.width).saturating_sub(usize::from(count > height));
    let items = entries.into_iter().enumerate().map(|(index, entry)| {
        let marker = if index == selected { ">" } else { " " };
        let label = format!("{marker} {} {}", entry.level, entry.message);
        ListItem::new(Line::from(truncate(&label, width)))
    });
    let list = List::new(items).highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    let mut state = ListState::default().with_selected(Some(selected));
    frame.render_stateful_widget(list, inner, &mut state);
    render_scrollbar(frame, inner, count, state.offset() as u16, 1);
    height
}
