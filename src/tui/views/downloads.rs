//! Two lines per track, with a gauge for the selected row.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Gauge, List, ListItem, ListState, Paragraph};

use std::time::{Duration, Instant};

use crate::sources::soulseek::PeerCandidate;
use crate::tui::views::{hint_style, human_size, render_scrollbar};
use crate::tui::{App, DownloadItem, DownloadRow, worker};

/// A speed sample older than this no longer describes the transfer.
const SPEED_FRESH: Duration = Duration::from_secs(3);

fn fresh_speed(app: &App, item: &DownloadItem, row: Option<&DownloadRow>) -> Option<u64> {
    let speed = item.speed.filter(|speed| *speed > 0)?;
    if app.queue_paused || item.state != "загрузка" {
        return None;
    }
    if let Some(row) = row
        && let Some(at) = row.transfer_at
        && Instant::now().saturating_duration_since(at) > SPEED_FRESH
    {
        return None;
    }
    Some(speed)
}

/// Draws the download queue.
pub fn render(frame: &mut Frame, area: Rect, app: &App) {
    let count = app.downloads.len();
    let active = app
        .downloads
        .iter()
        .filter(|item| matches!(item.state.as_str(), "подбор" | "загрузка" | "проверка"))
        .count();
    let limit = app.config.download.max_concurrency;
    let title = if app.queue_paused {
        format!("Загрузки ({count}) · пауза · P продолжить")
    } else {
        format!("Загрузки ({count}) · занято {active}/{limit}")
    };
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.downloads.is_empty() {
        let empty = Paragraph::new(Line::styled(
            "загрузок нет: отметьте релиз на экране Результаты (Space) и нажмите d",
            hint_style(),
        ));
        frame.render_widget(empty, inner);
        return;
    }

    let height = if inner.height < 10 { 0 } else { 1 };
    let [gauge_area, list_area] =
        Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(inner);

    // The gauge tracks the highlighted row, not a separate offset.
    let selected = app
        .downloads_selected
        .unwrap_or_default()
        .min(app.downloads.len() - 1);
    let current = &app.downloads[selected];
    frame.render_widget(
        Gauge::default()
            .ratio(progress_ratio(current))
            .label(progress_label(current)),
        gauge_area,
    );

    let mut rows = app.download_rows.iter().peekable();
    let items: Vec<ListItem> = app
        .downloads
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let row = rows.next_if(|r| r.index == index);
            let main = headline(item, row, usize::from(list_area.width.saturating_sub(1)));
            ListItem::new(vec![main, details(item, row, fresh_speed(app, item, row))])
        })
        .collect();
    let list = List::new(items).highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    let mut state = ListState::default().with_selected(Some(selected));
    frame.render_stateful_widget(list, list_area, &mut state);

    render_scrollbar(
        frame,
        list_area,
        app.downloads.len(),
        state.offset() as u16,
        2,
    );
}

pub(crate) fn help(frame: &mut Frame, area: Rect) {
    let keys = [
        "↑↓     выбрать трек",
        "p      пауза или пуск трека",
        "P      пауза или пуск очереди",
        "!      поставить первым",
        "x      отменить загрузку",
        "r      повторить после ошибки",
        "Enter  ответить про lossy",
        "Tab    отложить ответ в диалоге",
        #[cfg(target_os = "linux")]
        "B      продолжить в фоне и выйти",
        "Esc    закрыть справку",
    ];
    let width = area.width.min(38);
    let height = area.height.min(keys.len() as u16 + 2);
    let card = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let help = Paragraph::new(keys.join("\n")).block(Block::bordered().title("Помощь: загрузки"));
    frame.render_widget(Clear, card);
    frame.render_widget(help, card);
}

/// The one line the Downloads screen prints per active transfer.
///
/// A peer with no free slots is reported as unusable: the transfer is still
/// running, but the line says why it makes no progress.
pub fn transfer_line(peer: &PeerCandidate, title: &str) -> String {
    if peer.slots == 0 {
        format!("{title}: пир {} недоступен (0 слотов)", peer.username)
    } else {
        format!(
            "{title}: пир {}, слотов {}, скорость {}",
            peer.username, peer.slots, peer.speed
        )
    }
}

fn headline(item: &DownloadItem, row: Option<&DownloadRow>, width: usize) -> Line<'static> {
    let mut status = item.state.clone();
    if let Some(row) = row
        && !row.done
    {
        if row.schedule.retry_at > 0 && item.state == "повтор" {
            let left = (row.schedule.retry_at - worker::now_ms()).max(0);
            status = format!(
                "повтор {} через {} с",
                row.schedule.retries,
                (left + 999) / 1000
            );
        } else if row.schedule.priority > 0 && item.state == "ожидание" {
            status = "приоритет".into();
        }
    }
    let source = item.source.as_str();
    let label = if width < 50 {
        format!("{status} · {}", item.title)
    } else {
        format!("{status} · {source} · {}", item.title)
    };
    Line::from(super::truncate(&label, width))
}

fn details(item: &DownloadItem, row: Option<&DownloadRow>, speed: Option<u64>) -> Line<'static> {
    let mut parts: Vec<String> = Vec::new();
    if matches!(item.state.as_str(), "загрузка" | "проверка") {
        parts.push(progress_label(item));
    } else if item.state == "готово" && item.transferred > 0 {
        parts.push(human_size(item.transferred));
    }
    if let Some(speed) = speed {
        parts.push(format!("{}/с", human_size(speed)));
    }
    if let Some(eta) = eta_secs(item) {
        parts.push(format!("~{eta} с"));
    }
    if let Some(row) = row
        && row.attempt > 0
        && !row.done
    {
        parts.push(format!("попытка {}", row.attempt));
    }
    if let Some(detail) = &item.detail {
        if item.state == "загрузка" {
            parts.insert(0, detail.clone());
        } else {
            parts.push(detail.clone());
        }
    }
    Line::from(format!("  {}", parts.join(" · ")))
}

/// Seconds left at the current speed, when both size and speed are known.
fn eta_secs(item: &DownloadItem) -> Option<u64> {
    let total = item.total?;
    let speed = item.speed.filter(|speed| *speed > 0)?;
    let left = total.saturating_sub(item.transferred);
    Some(left / speed)
}

/// Filled fraction of the gauge, `0.0` when the total is unknown.
///
/// Clamped because `Gauge::ratio` asserts `0.0..=1.0` and a transfer can
/// overshoot its announced total.
fn progress_ratio(item: &DownloadItem) -> f64 {
    match item.total {
        Some(total) if total > 0 => (item.transferred as f64 / total as f64).clamp(0.0, 1.0),
        _ => 0.0,
    }
}

/// Gauge label: a real percentage only for a known positive total.
///
/// An unknown or zero total stays indeterminate — showing `0%` there would
/// claim knowledge the transfer does not have. A finished row prints its
/// outcome instead of a fraction, because the final file size is not the
/// transferred size.
pub(super) fn progress_label(item: &DownloadItem) -> String {
    if !matches!(item.state.as_str(), "загрузка" | "проверка") {
        return item.state.clone();
    }
    match item.total {
        Some(total) if total > 0 => format!(
            "{}% · {} из {}",
            item.transferred
                .saturating_mul(100)
                .checked_div(total)
                .unwrap_or(0)
                .min(100),
            human_size(item.transferred),
            human_size(total)
        ),
        _ => format!("… · {}", human_size(item.transferred)),
    }
}
