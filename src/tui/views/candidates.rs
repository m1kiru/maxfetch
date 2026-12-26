//! Candidate previews arrive in source response order; only the final report is ranked.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState};

use crate::config::QualityPolicy;
use crate::model::Quality;
use crate::quality::{Criterion, quality_decision};
use crate::tui::App;
use crate::tui::views::{
    has_conflict, hint_style, human_size, localized_reason, quality_label, render_scrollbar,
    truncate,
};

fn difference<T: std::fmt::Display>(
    first: Option<T>,
    other: Option<T>,
    unit: &str,
    field: &str,
    rank: usize,
) -> String {
    match (first, other) {
        (Some(a), Some(b)) => format!("{a} > {b} {unit}"),
        _ => format!("{field} неизвестна у №{rank}"),
    }
}

fn comparison(first: &Quality, other: &Quality, rank: usize) -> String {
    let reason = match quality_decision(first, other).1 {
        Criterion::Lossless => "lossless перед lossy".into(),
        Criterion::BitDepth => difference(
            first.bit_depth,
            other.bit_depth,
            "бит",
            "разрядность",
            rank,
        ),
        Criterion::SampleRate => difference(
            first.sample_rate,
            other.sample_rate,
            "Гц",
            "частота",
            rank,
        ),
        Criterion::Bitrate => difference(
            first.bitrate_kbps,
            other.bitrate_kbps,
            "кбит/с",
            "скорость потока",
            rank,
        ),
        Criterion::Tie => "равное качество, исходный порядок".into(),
    };
    format!("№1 перед №{rank}: {reason}")
}

fn explanation(app: &App, selected: usize) -> String {
    if app.expand_job.is_some() {
        return "Идёт подбор · порядок не окончательный".into();
    }
    let first = &app.candidates[0].quality;
    let index = selected.max(1);
    match app.candidates.get(index) {
        Some(other) => comparison(first, &other.quality, index + 1),
        None => "№1 · единственный вариант".into(),
    }
}

pub fn render(frame: &mut Frame, area: Rect, app: &App) -> usize {
    let count = app.candidates.len();
    let title = match app.expanded.and_then(|index| app.groups.get(index)) {
        Some(group) => format!(
            "Кандидаты: {} — {} ({count})",
            group.primary.artist, group.primary.title
        ),
        None => format!("Кандидаты ({count})"),
    };
    let title = truncate(&title, usize::from(area.width).saturating_sub(4));
    let block = Block::bordered().title(title);
    if count == 0 {
        if !app.rejected.is_empty() {
            render_rejections(frame, area, app);
        } else {
            let message = if app.expand_job.is_some() {
                "Идёт подбор · ждём ответы источников"
            } else if app.expanded.is_some() {
                "Источники не предложили файлов"
            } else {
                "Выберите релиз на экране «Результаты» и нажмите Enter"
            };
            let inner = block.inner(area);
            frame.render_widget(block, area);
            frame.render_widget(Line::styled(message, hint_style()), inner);
        }
        return 0;
    }

    // Keep two attempts visible even with a rejection panel at 40×12.
    let panel = if app.rejected.is_empty() || area.height < 9 {
        0
    } else {
        (app.rejected.len().min(3) as u16 + 2).min(area.height - 6)
    };
    let [table, reasons] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(panel)]).areas(area);
    if panel > 0 {
        render_rejections(frame, reasons, app);
    }
    let inner = block.inner(table);
    frame.render_widget(block, table);
    let selected = app.selected.min(count - 1);
    let hint = u16::from(inner.height >= 3);
    let [summary, mut list] =
        Layout::vertical([Constraint::Length(hint), Constraint::Min(0)]).areas(inner);
    let message = truncate(&explanation(app, selected), usize::from(summary.width));
    frame.render_widget(Line::styled(message, hint_style()), summary);
    let viewport = usize::from(list.height.saturating_sub(1));
    if viewport == 0 || list.width == 0 {
        return 0;
    }
    let body = Rect::new(list.x, list.y + 1, list.width, list.height - 1);
    if count > viewport {
        list.width = list.width.saturating_sub(1);
    }
    let ranked = app.expand_job.is_none();
    let wide = list.width >= 62;
    let mut headers = vec![if ranked { "№" } else { "" }, "источник", "качество"];
    let mut widths = vec![
        Constraint::Length(5),
        Constraint::Length(10),
        Constraint::Length(14),
    ];
    if wide {
        headers.push("размер");
        widths.push(Constraint::Length(11));
    }
    headers.push(if wide { "статус" } else { "" });
    widths.push(Constraint::Min(0));
    let header = Row::new(headers).style(Style::new().add_modifier(Modifier::BOLD));
    let rows = app.candidates.iter().enumerate().map(|(index, candidate)| {
        let cursor = if index == selected { ">" } else { " " };
        let number = if ranked {
            format!("{cursor} {}", index + 1)
        } else {
            cursor.to_string()
        };
        let mut cells = vec![
            Cell::from(number),
            Cell::from(candidate.source.as_str()),
            Cell::from(quality_label(&candidate.quality)),
        ];
        if wide {
            let size = candidate.size_bytes.map_or_else(|| "?".into(), human_size);
            cells.push(Cell::from(size));
        }
        let mut badges = Vec::new();
        if ranked && wide {
            badges.push(if index == 0 { "первый" } else { "резерв" });
        }
        if let Some(badge) = app.candidate_badge(candidate, None) {
            badges.push(badge);
            if ranked && app.config.download.quality_policy == QualityPolicy::Ask {
                badges.push("нужно согласие");
            }
        }
        if has_conflict(candidate, &app.candidates) {
            badges.push("конфликт");
        }
        cells.push(Cell::from(badges.join(" · ")));
        Row::new(cells)
    });
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    let mut state = TableState::default().with_selected(Some(selected));
    frame.render_stateful_widget(table, list, &mut state);
    render_scrollbar(frame, body, count, state.offset() as u16, 1);
    viewport
}

fn render_rejections(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::bordered().title(format!("Отклонено ({})", app.rejected.len()));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = usize::from(inner.width);
    let lines: Vec<_> = app
        .rejected
        .iter()
        .take(usize::from(inner.height))
        .map(|(file, reason)| {
            let source = file.source.as_str();
            let reason = localized_reason(reason);
            let label = if width >= 60 {
                let quality = quality_label(&file.quality);
                format!("{source} · {quality} · {reason}")
            } else {
                format!("{source} · {reason}")
            };
            Line::styled(truncate(&label, width), hint_style())
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}
