use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph};

use super::{columns, downloads, human_speed};
use crate::tui::{App, DownloadRow, Stage};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Wide,
    Standard,
    Compact,
}

impl Mode {
    pub(super) fn for_size(size: Rect) -> Self {
        match (size.width, size.height) {
            (112.., 26..) => Self::Wide,
            (72.., 18..) => Self::Standard,
            _ => Self::Compact,
        }
    }
}

pub(super) fn speed(app: &App, row: &DownloadRow, now: Instant) -> Option<u64> {
    let sample = row.transfer_at?;
    if row.done || app.queue_paused || row.stage != Stage::Running {
        return None;
    }
    if now.saturating_duration_since(sample) > Duration::from_secs(3) {
        return None;
    }
    app.downloads[row.index].speed.filter(|&rate| rate > 0)
}

pub(super) fn total_speed(app: &App, now: Instant) -> String {
    if app.queue_paused {
        return "общая пауза".into();
    }
    let mut active = 0;
    let mut measured = 0;
    let mut sum = 0u64;
    for row in &app.download_rows {
        if row.done || row.transfer_at.is_none() {
            continue;
        }
        active += 1;
        if let Some(rate) = speed(app, row, now) {
            sum = sum.saturating_add(rate);
            measured += 1;
        }
    }
    match measured {
        0 if active == 0 => String::new(),
        0 => "скорость неизвестна".into(),
        n if n < active => format!("{} (частично)", human_speed(sum)),
        _ => human_speed(sum),
    }
}

pub(super) fn with_queue(frame: &mut Frame, area: Rect, app: &App) -> (Mode, Rect) {
    let mode = Mode::for_size(frame.area());
    let mut rows: Vec<_> = app.download_rows.iter().filter(|r| !r.done).collect();
    if rows.is_empty() || area.height < 6 {
        return (mode, area);
    }
    let now = Instant::now();
    let total = total_speed(app, now);
    let visible = rows.len().min(3);
    let height = if mode == Mode::Wide {
        visible as u16 + 2
    } else {
        1
    };
    let [main, queue] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(height)]).areas(area);
    let mut title = format!("Загрузки: {}", rows.len());
    if mode != Mode::Wide {
        let paused = rows.iter().filter(|r| r.stage == Stage::Paused).count();
        if paused > 0 {
            title.push_str(&format!(" · пауза: {paused}"));
        }
        let summary = columns(&title, &total, queue.width);
        frame.render_widget(Line::from(summary), queue);
        return (mode, main);
    }

    rows.sort_by_key(|row| match (row.transfer_at, row.stage) {
        (Some(_), _) => 0,
        (_, Stage::Waiting) => 1,
        _ => 2,
    });
    if rows.len() > visible {
        title.push_str(&format!(" · ещё {}", rows.len() - visible));
    }
    let block = Block::bordered().title(title);
    let inner = block.inner(queue);
    frame.render_widget(block, queue);
    let lines: Vec<_> = rows
        .into_iter()
        .take(visible)
        .map(|row| {
            let item = &app.downloads[row.index];
            let left = format!("{} · {}", item.title, item.source.as_str());
            let mut right = downloads::progress_label(item, false);
            if let Some(rate) = speed(app, row, now) {
                right.push_str(&format!(" · {}", human_speed(rate)));
            }
            Line::from(columns(&left, &right, inner.width))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
    if !total.is_empty() {
        let summary = Line::styled(total, Style::new().add_modifier(Modifier::BOLD));
        let right = Rect::new(queue.x + 1, queue.y, inner.width, 1);
        frame.render_widget(summary.right_aligned(), right);
    }
    (mode, main)
}
