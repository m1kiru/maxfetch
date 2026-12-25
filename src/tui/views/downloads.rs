//! Two lines per track, with a gauge for the selected row.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Gauge, List, ListItem, ListState, Paragraph};

use crate::sources::soulseek::PeerCandidate;
use crate::tui::views::{hint_style, human_size, human_speed, render_scrollbar};
use crate::tui::{App, DownloadItem, DownloadRow, Stage, worker};

/// Draws the download queue.
pub fn render(frame: &mut Frame, area: Rect, app: &App) {
    let now = std::time::Instant::now();
    let count = app.downloads.len();
    let active = app
        .download_rows
        .iter()
        .filter(|row| !row.done && row.stage == Stage::Running)
        .count();
    let limit = app.config.download.max_concurrency;
    let title = if app.queue_paused {
        format!("Загрузки ({count}) · пауза · P продолжить")
    } else {
        let title = format!("Загрузки ({count}) · занято {active}/{limit}");
        let total = super::dashboard::total_speed(app, now);
        let full = format!("{title} · {total}");
        let available = usize::from(area.width.saturating_sub(2));
        if !total.is_empty() && Line::from(full.as_str()).width() <= available {
            full
        } else {
            title
        }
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
    let width = usize::from(list_area.width.saturating_sub(1));
    let now_ms = worker::now_ms();
    let mut rows = app.download_rows.iter().peekable();
    let items: Vec<ListItem> = app
        .downloads
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let row = rows.next_if(|r| r.index == index);
            let speed = row.and_then(|row| super::dashboard::speed(app, row, now));
            let status = match row {
                Some(row) if !row.done && row.stage == Stage::Pending => {
                    pending_status(row, app.queue_paused, active >= limit, now_ms)
                }
                _ => item.state.clone(),
            };
            if index == selected {
                let label = if matches!(item.state.as_str(), "загрузка" | "проверка")
                {
                    progress_label(item, false)
                } else {
                    status.clone()
                };
                frame.render_widget(
                    Gauge::default().ratio(progress_ratio(item)).label(label),
                    gauge_area,
                );
            }
            let main = headline(item, &status, width);
            ListItem::new(vec![main, details(item, row, speed, width)])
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

fn pending_status(row: &DownloadRow, paused: bool, full: bool, now: i64) -> String {
    if paused {
        return "общая пауза".into();
    }
    let schedule = row.schedule;
    if schedule.retry_at > now {
        let secs = schedule.retry_at.abs_diff(now).div_ceil(1000);
        return format!("повтор {} через {secs} с", schedule.retries);
    }
    match (full, schedule.priority > 0) {
        (true, true) => "ждёт слота · приоритет",
        (true, false) => "ждёт слота",
        (false, true) => "приоритет",
        (false, false) => "ожидание",
    }
    .into()
}

fn headline(item: &DownloadItem, status: &str, width: usize) -> Line<'static> {
    let source = item.source.as_str();
    let label = if width < 50 {
        format!("{status} · {}", item.title)
    } else {
        format!("{status} · {source} · {}", item.title)
    };
    Line::from(super::truncate(&label, width))
}

fn details(
    item: &DownloadItem,
    row: Option<&DownloadRow>,
    speed: Option<u64>,
    width: usize,
) -> Line<'static> {
    let mut parts: Vec<String> = Vec::new();
    if matches!(item.state.as_str(), "загрузка" | "проверка") {
        parts.push(progress_label(item, width < 50 && speed.is_some()));
    } else if item.state == "готово" && item.transferred > 0 {
        parts.push(human_size(item.transferred));
    }
    if let Some(speed) = speed {
        parts.push(human_speed(speed));
        if let Some(eta) = eta_secs(item, speed) {
            parts.push(format!("~{eta} с"));
        }
    }
    if let Some(row) = row
        && (row.attempt > 1 || width >= 50)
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
    let line = format!("  {}", parts.join(" · "));
    Line::from(super::truncate(&line, width))
}

/// Seconds left at the current speed, when both size and speed are known.
fn eta_secs(item: &DownloadItem, speed: u64) -> Option<u64> {
    let total = item.total?;
    if total <= item.transferred || speed == 0 {
        return None;
    }
    Some((total - item.transferred).div_ceil(speed))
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
pub(super) fn progress_label(item: &DownloadItem, compact: bool) -> String {
    if !matches!(item.state.as_str(), "загрузка" | "проверка") {
        return item.state.clone();
    }
    let Some(total) = item.total.filter(|&total| total > 0) else {
        return format!("… · {}", human_size(item.transferred));
    };
    let percent = u128::from(item.transferred.min(total)) * 100 / u128::from(total);
    if compact {
        return format!("{percent}%");
    }
    format!(
        "{percent}% · {} из {}",
        human_size(item.transferred),
        human_size(total)
    )
}
