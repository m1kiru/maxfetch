//! Candidates screen: every way the pipeline found to deliver one release,
//! including the candidates the ranking threw away and why.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState};

use crate::tui::App;
use crate::tui::views::{
    has_conflict, hint_style, human_size, localized_reason, quality_label, render_scrollbar,
    truncate,
};

/// Column widths: источник, качество, размер, бейджи.
const WIDTHS: [Constraint; 4] = [
    Constraint::Length(12),
    Constraint::Length(18),
    Constraint::Length(12),
    Constraint::Min(10),
];

/// At most this many rejection lines stay visible; the strip counts the rest.
const MAX_REASON_LINES: u16 = 3;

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

    // The ranking's rejects get a strip under the table: a lost candidate with
    // no reason is a decision the user cannot audit.
    let (table_area, reasons_area) = if app.candidates.is_empty() || app.rejected.is_empty() {
        (area, None)
    } else {
        let height = (app.rejected.len() as u16 + 2).min(MAX_REASON_LINES + 2);
        let [table, reasons] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(height)]).areas(area);
        (table, Some(reasons))
    };

    let inner = block.inner(table_area);
    frame.render_widget(block, table_area);

    if app.candidates.is_empty() {
        let message = if let Some((_, reason)) = app.rejected.first() {
            reason.as_str()
        } else {
            "кандидатов нет: выберите релиз на экране Результаты и нажмите Enter"
        };
        let empty = Paragraph::new(Line::styled(message, hint_style()));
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

    if let Some(reasons_area) = reasons_area {
        render_rejections(frame, reasons_area, app);
    }
}

/// Draws the strip of rejected candidates under the table.
///
/// The strip height was already clamped by the caller, so only the first
/// reasons fit; each line is cut to the strip width instead of overflowing.
fn render_rejections(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::bordered().title(format!("Отклонено ({})", app.rejected.len()));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let width = usize::from(inner.width);
    let lines: Vec<Line> = app
        .rejected
        .iter()
        .take(usize::from(MAX_REASON_LINES))
        .map(|(_, reason)| {
            Line::styled(
                truncate(&format!("· {}", localized_reason(reason)), width),
                hint_style(),
            )
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}
