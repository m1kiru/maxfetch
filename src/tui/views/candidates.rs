//! Candidates screen: every way the pipeline found to deliver one release.

use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState};

use crate::tui::App;
use crate::tui::views::{
    has_conflict, hint_style, human_size, quality_label, render_scrollbar, truncate,
};

/// Column widths: источник, качество, размер, бейджи.
const WIDTHS: [Constraint; 4] = [
    Constraint::Length(12),
    Constraint::Length(18),
    Constraint::Length(12),
    Constraint::Min(10),
];

/// Draws the candidates of the expanded release as a table.
pub fn render(frame: &mut Frame, area: Rect, app: &App) {
    // `selected` is the candidate cursor; the release on screen is `expanded`.
    let title = match app.expanded.and_then(|index| app.groups.get(index)) {
        Some(group) => format!(
            "Кандидаты: {} — {} ({})",
            group.primary.artist,
            group.primary.title,
            app.candidates.len()
        ),
        None => format!("Кандидаты ({})", app.candidates.len()),
    };
    // The artist-title pair can be long; cut it to the panel width so the
    // borders of a narrow terminal stay closed instead of being pushed aside.
    let title = truncate(&title, usize::from(area.width).saturating_sub(4));
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.candidates.is_empty() {
        let empty = Paragraph::new(Line::styled(
            "кандидатов нет: выберите релиз на экране Результаты и нажмите Enter",
            hint_style(),
        ));
        frame.render_widget(empty, inner);
        return;
    }

    let header = Row::new(vec!["источник", "качество", "размер", "бейджи"])
        .style(Style::new().add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = app
        .candidates
        .iter()
        .map(|candidate| {
            let mut badges: Vec<&str> = Vec::new();
            if let Some(badge) = app.candidate_badge(candidate, None) {
                badges.push(badge);
            }
            if has_conflict(candidate, &app.candidates) {
                badges.push("конфликт");
            }
            Row::new(vec![
                Cell::from(candidate.source.as_str()),
                Cell::from(quality_label(&candidate.quality)),
                Cell::from(
                    candidate
                        .size_bytes
                        .map_or_else(|| "?".to_string(), human_size),
                ),
                Cell::from(badges.join(" ")),
            ])
        })
        .collect();

    let table = Table::new(rows, WIDTHS)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    // No explicit offset: `Table` derives it from the selected row.
    let mut state =
        TableState::default().with_selected(Some(app.selected.min(app.candidates.len() - 1)));
    frame.render_stateful_widget(table, inner, &mut state);

    render_scrollbar(frame, inner, app.candidates.len(), state.offset() as u16, 1);
}
