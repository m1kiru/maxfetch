use std::cmp::Reverse;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph};

use super::dashboard::{Mode, with_queue};
use super::{columns, hint_style, render_scrollbar, truncate};
use crate::matching::{GroupKind, MatchBasis, ReleaseGroup};
use crate::sources::{SearchProgress, SearchState};
use crate::tui::{App, plural_ru};

pub fn render(frame: &mut Frame, area: Rect, app: &App) -> usize {
    let (mode, main) = with_queue(frame, area, app);
    let compact = mode == Mode::Compact;
    let [query, progress, content] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(main);
    let label = format!("Запрос: {}", app.results_query);
    let marks = format!("Отмечено: {}", app.marked.len());
    frame.render_widget(Line::from(columns(&label, &marks, query.width)), query);

    let now = Instant::now();
    let mut sources = app.search_progress.clone().unwrap_or_default();
    sources.sort_by_key(|source| match source.state {
        SearchState::Waiting(start) => (0, Reverse(now.saturating_duration_since(start))),
        SearchState::Failed(time) | SearchState::Timeout(time) | SearchState::Problem(time, _) => {
            (1, Reverse(time))
        }
        SearchState::Done(time) => (2, Reverse(time)),
    });
    let status = summary(app, &sources, compact, now);
    frame.render_widget(
        Line::from(truncate(&status, progress.width.into())),
        progress,
    );

    let list = if mode == Mode::Wide {
        let [list, aside] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(42)]).areas(content);
        sidebar(frame, aside, app, &sources, now);
        list
    } else {
        content
    };
    let title = format!("Результаты ({})", app.groups.len());
    let inner = if compact {
        let [heading, inner] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(list);
        let current = app.selected.saturating_add(1).min(app.groups.len());
        let position = format!("{current}/{}", app.groups.len());
        frame.render_widget(Line::from(columns(&title, &position, list.width)), heading);
        inner
    } else {
        let block = Block::bordered().title(title);
        let inner = block.inner(list);
        frame.render_widget(block, list);
        inner
    };
    let height = if compact { 1 } else { 2 };
    let page = usize::from(inner.height / height);
    if app.groups.is_empty() {
        let hint = empty_message(app, &sources);
        frame.render_widget(Paragraph::new(hint), inner);
    } else if page > 0 {
        draw_list(frame, inner, app, page, height);
    }
    page.max(1)
}

fn draw_list(frame: &mut Frame, area: Rect, app: &App, page: usize, height: u16) {
    let count = app.groups.len();
    let selected = app.selected.min(count - 1);
    let first = selected
        .saturating_sub(page / 2)
        .min(count.saturating_sub(page));
    let width = area.width.saturating_sub(u16::from(page < count));
    let mut lines = Vec::with_capacity(area.height.into());
    for (index, group) in app.groups.iter().enumerate().skip(first).take(page) {
        let cursor = if selected == index { '>' } else { ' ' };
        let mark = if app.marked.contains(&index) {
            'x'
        } else {
            ' '
        };
        let nested = app
            .expanded_container
            .is_some_and(|(start, n)| index > start && index <= start + n);
        let pad = if nested { "  " } else { "" };
        let track = &group.primary;
        let title = format!("{cursor} [{mark}] {pad}{} / {}", track.artist, track.title);
        let suffix = match group.kind {
            GroupKind::Album => "альбом".into(),
            GroupKind::Playlist => "плейлист".into(),
            GroupKind::Release => duration(group).unwrap_or_default(),
        };
        let style = if index == selected {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        lines.push(Line::styled(columns(&title, &suffix, width), style));
        if height == 2 {
            let mut detail = metadata(group);
            if let Some(isrc) = track.isrc.as_deref().filter(|s| !s.is_empty()) {
                detail.push(format!("ISRC {isrc}"));
            }
            let album = format!("      {pad}{}", detail.join(" · "));
            let info = columns(&album, &source_names(group), width);
            lines.push(Line::styled(info, hint_style()));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
    render_scrollbar(frame, area, count, first as u16, height);
}

fn source_names(group: &ReleaseGroup) -> String {
    group
        .sources
        .iter()
        .map(|id| id.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn metadata(group: &ReleaseGroup) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(album) = group.primary.album.as_ref().filter(|s| !s.is_empty()) {
        parts.push(album.clone());
    }
    if let Some(year) = group.primary.year {
        parts.push(year.to_string());
    }
    parts
}

fn duration(group: &ReleaseGroup) -> Option<String> {
    let time = group.primary.duration_sec?;
    if !time.is_finite() || time <= 0.0 {
        return None;
    }
    let seconds = time.round() as u64;
    Some(format!("{}:{:02}", seconds / 60, seconds % 60))
}

fn summary(app: &App, sources: &[SearchProgress], compact: bool, now: Instant) -> String {
    if sources.is_empty() {
        return match (app.search_job, &app.search_progress) {
            (Some(_), _) => "Ждём первых ответов".into(),
            (None, Some(_)) => "Нет доступных источников".into(),
            (None, None) if !app.results_query.is_empty() => "Поиск прерван".into(),
            _ => String::new(),
        };
    }
    let waiting = sources
        .iter()
        .filter(|p| matches!(p.state, SearchState::Waiting(_)))
        .count();
    let errors = sources.iter().filter(|p| p.state.issue().is_some()).count();
    let total = sources.len();
    let mut line = if compact {
        format!("{}/{total}", total - waiting)
    } else {
        format!("Источники: {}/{total}", total - waiting)
    };
    if errors > 0 {
        if compact {
            let noun = plural_ru(errors, "ошибка", "ошибки", "ошибок");
            line.push_str(&format!(" {errors} {noun}"));
        } else {
            line.push_str(&format!(" · ошибок: {errors}"));
        }
    }
    if let SearchState::Waiting(start) = sources[0].state {
        let seconds = now.saturating_duration_since(start).as_secs();
        let name = sources[0].source.as_str();
        if compact {
            line.push_str(&format!(" Ждём {name} {seconds}с"));
        } else {
            line.push_str(&format!(" · Ждём {name} {seconds} с"));
        }
        if waiting > 1 {
            line.push_str(&format!(" +{}", waiting - 1));
        }
    } else if let Some(issue) = sources[0].state.issue() {
        let name = sources[0].source.as_str();
        line.push_str(&format!(" · {name}: {}", issue.label()));
    }
    line
}

fn empty_message(app: &App, sources: &[SearchProgress]) -> &'static str {
    if app.search_job.is_some() {
        "Ждём результаты поиска"
    } else if app.search_progress.is_none() && !app.results_query.is_empty() {
        "Повторите поиск (/)"
    } else if app.search_progress.is_none() {
        "Введите запрос на экране «Поиск» (/)"
    } else if sources.is_empty() {
        "Проверьте вкладку «Источники»"
    } else if sources.iter().all(|p| p.state.issue().is_some()) {
        "Все источники недоступны.\nПричины на вкладке «Журнал»"
    } else if sources.iter().any(|p| p.state.issue().is_some()) {
        "Часть источников недоступна.\nУ остальных совпадений нет."
    } else {
        "Совпадений нет. Уточните запрос (/)"
    }
}

fn sidebar(frame: &mut Frame, area: Rect, app: &App, sources: &[SearchProgress], now: Instant) {
    let mut panel = area;
    if let Some(group) = app.groups.get(app.selected) {
        let (kind, action) = match group.kind {
            GroupKind::Release => ("трек", "Enter: открыть варианты"),
            GroupKind::Album => ("альбом", "Enter: раскрыть треки"),
            GroupKind::Playlist => ("плейлист", "Enter: раскрыть треки"),
        };
        let width = area.width.saturating_sub(2);
        let track = &group.primary;
        let time = duration(group).unwrap_or_default();
        let mut lines = vec![columns(&track.title, &time, width), track.artist.clone()];
        lines.push(metadata(group).join(" · "));
        lines.push(source_names(group));
        if let Some(basis) = group.match_basis() {
            let reason = match basis {
                MatchBasis::Isrc => "ISRC",
                MatchBasis::TagsAndDuration => "теги и длительность",
                MatchBasis::Tags => "только теги",
            };
            lines.push(format!("Совпадение: {reason}"));
        }
        if app.search_job.is_none() {
            lines.push(action.into());
        }
        lines.retain(|s| !s.is_empty());
        let [card, rest] = Layout::vertical([
            Constraint::Length(lines.len() as u16 + 2),
            Constraint::Min(0),
        ])
        .areas(area);
        let block = Block::bordered().title(format!("Карточка · {kind}"));
        let content: Vec<_> = lines
            .iter()
            .map(|s| Line::from(truncate(s, width.into())))
            .collect();
        frame.render_widget(Paragraph::new(content).block(block), card);
        panel = rest;
    }
    if sources.is_empty() {
        return;
    }
    let block = Block::bordered().title("Источники · записей до объединения");
    let inner = block.inner(panel);
    frame.render_widget(block, panel);
    let room = usize::from(inner.height);
    let visible = room.saturating_sub(usize::from(sources.len() > room));
    let mut lines = Vec::new();
    for source in sources.iter().take(visible) {
        let (label, elapsed) = match source.state {
            SearchState::Waiting(start) => ("ждём", now.saturating_duration_since(start)),
            SearchState::Done(t) if source.records == 0 => ("пусто", t),
            SearchState::Done(t) => ("готово", t),
            SearchState::Failed(t) => ("! ошибка", t),
            SearchState::Timeout(t) => ("! таймаут", t),
            SearchState::Problem(t, issue) => (issue.label(), t),
        };
        let state = format!("{:<12} {label}", source.source.as_str());
        let stats = format!("{:>5} {:>8}", source.records, elapsed_label(elapsed));
        lines.push(Line::from(columns(&state, &stats, inner.width)));
    }
    if sources.len() > visible {
        lines.push(Line::from(format!("ещё {}", sources.len() - visible)));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn elapsed_label(elapsed: Duration) -> String {
    if elapsed.as_secs() == 0 {
        format!("{} мс", elapsed.as_millis())
    } else {
        format!("{} с", elapsed.as_secs())
    }
}
