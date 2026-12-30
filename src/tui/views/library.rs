use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::Block;

use super::{columns, human_size, quality_label, render_scrollbar, truncate, truncate_middle};
use crate::config::Original;
use crate::tui::App;
use crate::tui::library::Task;

pub fn render(frame: &mut Frame, area: Rect, app: &App) -> usize {
    let lib = &app.library;
    let count = lib.visible.len();
    let total = lib.rows.len();
    let title = format!(
        "{} · {count}/{total} · меток: {}",
        lib.label(),
        lib.marks.len()
    );
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = usize::from(inner.width);
    let [summary, status, rows, detail] = Layout::vertical([
        Constraint::Length(u16::from(inner.height >= 5)),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(u16::from(inner.height >= 6)),
    ])
    .areas(inner);
    let stats = format!(
        "Lossless {} · Lossy {} · {}",
        lib.lossless,
        total - lib.lossless,
        human_size(lib.bytes)
    );
    frame.render_widget(Line::from(truncate(&stats, width)), summary);
    let note = if let Some(Task::Apply(selected, policy)) = &lib.confirm {
        let yes = if *policy == Original::Delete {
            'D'
        } else {
            'y'
        };
        format!(
            "{yes} да · Esc нет · {} · {}",
            lib.original(),
            selected.len()
        )
    } else if lib.note.is_empty() {
        format!("Оригинал: {} · o изменить", lib.original())
    } else {
        lib.note.clone()
    };
    let active = Style::new().add_modifier(Modifier::REVERSED);
    let style = if lib.confirm.is_some() {
        active
    } else {
        Style::new()
    };
    frame.render_widget(Line::styled(truncate(&note, width), style), status);
    let height = usize::from(rows.height);
    if count == 0 {
        let hint = if total == 0 && lib.job.is_none() {
            "Индекс пуст · s сканировать"
        } else if total == 0 {
            "Чтение библиотеки…"
        } else {
            "Нет записей · f сменить фильтр"
        };
        frame.render_widget(Line::from(hint), rows);
        return height;
    }
    let selected = app.selected.min(count - 1);
    let offset = selected
        .saturating_sub(height / 2)
        .min(count.saturating_sub(height));
    let available = rows.width.saturating_sub(u16::from(count > height));
    for (y, index) in (offset..count).take(height).enumerate() {
        let row = &lib.rows[lib.visible[index]];
        let cursor = if index == selected { '>' } else { ' ' };
        let marked = lib.marks.contains(&row.id);
        let mark = if marked { 'x' } else { ' ' };
        let label = format!("{cursor} [{mark}] {} · {}", row.artist, row.title);
        let current = quality_label(&row.quality());
        let checked = lib.checked.get(&row.id);
        let quality = if let Some(offer) = lib.offer(row.id) {
            let next = quality_label(&offer.quality);
            if width < 64 {
                format!("→ {next}")
            } else {
                format!("{current} → {next}")
            }
        } else if row.duplicate_of.is_some() {
            format!("{current} · дубль")
        } else if checked.is_some_and(|item| item.error.is_some()) {
            format!("{current} · ошибка")
        } else if checked.is_some_and(|item| item.applied) {
            format!("{current} · обновлён")
        } else if checked.is_some() && width >= 64 {
            format!("{current} · лучше нет")
        } else {
            current
        };
        let line = columns(&label, &quality, available);
        let rect = Rect::new(rows.x, rows.y + y as u16, available, 1);
        if index == selected {
            let info = if let Some(error) = checked.and_then(|i| i.error.as_ref()) {
                error.clone()
            } else if let Some(offer) = lib.offer(row.id) {
                format!("{} → {}", row.path, offer.path.display())
            } else {
                row.path.clone()
            };
            frame.render_widget(Line::from(truncate_middle(&info, width)), detail);
            frame.render_widget(Line::styled(line, active), rect);
        } else {
            frame.render_widget(Line::from(line), rect);
        }
    }
    render_scrollbar(frame, rows, count, offset as u16, 1);
    height
}
