//! One module per screen; each exposes `render(frame, area, app)`.

pub mod candidates;
pub mod downloads;
pub mod log;
pub mod results;
pub mod search;
pub mod settings;
pub mod sources;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget};

use crate::model::{Candidate, Container, Quality};

/// Renders `scrollbar` over the right edge of `area` when the content is taller
/// than the panel, and does nothing otherwise so short lists keep a clean edge.
///
/// `lines_per_item` is how many rows one list entry occupies: Results and
/// Downloads draw two lines per entry, so comparing the item count against the
/// panel height alone would hide the scrollbar on a list that does overflow.
pub(crate) fn render_scrollbar(
    frame: &mut Frame,
    area: Rect,
    len: usize,
    position: u16,
    lines_per_item: u16,
) {
    let rows = len.saturating_mul(usize::from(lines_per_item.max(1)));
    if rows <= area.height as usize || area.height == 0 {
        return;
    }
    let column = Rect {
        x: area.right().saturating_sub(1),
        y: area.y,
        width: 1,
        height: area.height,
    };
    let mut state = ScrollbarState::new(len).position(position as usize);
    Scrollbar::new(ScrollbarOrientation::VerticalRight).render(
        column,
        frame.buffer_mut(),
        &mut state,
    );
}

/// Formats a byte count as `б`, `КиБ`, `МиБ` or `ГиБ`.
pub(crate) fn human_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KIB {
        return format!("{bytes} б");
    }
    if value < KIB * KIB {
        return format!("{:.1} КиБ", value / KIB);
    }
    if value < KIB * KIB * KIB {
        return format!("{:.1} МиБ", value / (KIB * KIB));
    }
    format!("{:.2} ГиБ", value / (KIB * KIB * KIB))
}

/// Formats a transition speed as `КиБ/с` or `МиБ/с`.
pub(crate) fn human_speed(bytes_per_sec: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes_per_sec as f64;
    if value < KIB {
        return format!("{bytes_per_sec} б/с");
    }
    if value < KIB * KIB {
        return format!("{:.0} КиБ/с", value / KIB);
    }
    format!("{:.1} МиБ/с", value / (KIB * KIB))
}

/// The quality badge of `quality`: `24/48 FLAC` when lossless, `320 kbps Opus`
/// otherwise, with `?` wherever the source did not say (never invented).
pub(crate) fn quality_label(quality: &Quality) -> String {
    let container = container_label(quality.container);
    if quality.lossless {
        let depth = quality
            .bit_depth
            .map_or_else(|| "?".to_string(), |bits| bits.to_string());
        let rate = quality
            .sample_rate
            .map_or_else(|| "?".to_string(), |hz| (hz / 1000).to_string());
        format!("{depth}/{rate} {container}")
    } else {
        let bitrate = quality
            .bitrate_kbps
            .map_or_else(|| "?".to_string(), |kbps| kbps.to_string());
        format!("{bitrate} kbps {container}")
    }
}

/// How a container is spelled for the user: `FLAC`, `Opus`, `MP3`.
///
/// The spec asks for `24/48 FLAC` and `320 kbps Opus`, so acronyms stay upper
/// case while names that are words keep a leading capital.
fn container_label(container: Container) -> &'static str {
    match container {
        Container::Flac => "FLAC",
        Container::Wav => "WAV",
        Container::Aiff => "AIFF",
        Container::Alac => "ALAC",
        Container::M4aAac => "M4A",
        Container::Mp3 => "MP3",
        Container::Opus => "Opus",
        Container::Webm => "WebM",
    }
}

/// Tells whether `candidate` shares its quality with another candidate in `all`.
///
/// `Candidate` carries no `conflict` flag of its own; the badge is a property of
/// the set currently on screen, so it is computed here.
pub(crate) fn has_conflict(candidate: &Candidate, all: &[Candidate]) -> bool {
    all.iter().any(|other| {
        other.source != candidate.source
            && other.release.source_item_id != candidate.release.source_item_id
            && same_quality(&other.quality, &candidate.quality)
    })
}

fn same_quality(left: &Quality, right: &Quality) -> bool {
    left.lossless == right.lossless
        && left.bit_depth == right.bit_depth
        && left.sample_rate == right.sample_rate
        && left.bitrate_kbps == right.bitrate_kbps
}

/// A dim style for hints and empty-list placeholders.
pub(crate) fn hint_style() -> Style {
    Style::new().add_modifier(ratatui::style::Modifier::DIM)
}

/// Why a candidate was dropped, in the language the UI speaks.
///
/// The pipeline keeps its own wording for the ndjson stream and the English
/// fallback texts it inherited (`download failed: …`, `claimed X bit / Y Hz, …`);
/// those are translated here, at the view layer only. Reasons that are already
/// Russian (the lossless filter, source skips) pass through unchanged.
pub(crate) fn localized_reason(reason: &str) -> String {
    if let Some(rest) = reason.strip_prefix("download failed: ") {
        return format!("загрузка не удалась: {rest}");
    }
    if let Some(rest) = reason.strip_prefix("probe failed: ") {
        return format!("проверка не удалась: {rest}");
    }
    if let Some(localized) = localize_claim(reason) {
        return localized;
    }
    reason.to_string()
}

/// Translates a `claimed …, measured …` mismatch line into Russian.
///
/// `None` when the text is not one of the two claim shapes the pipeline
/// prints, so unknown future reasons fall through untranslated instead of
/// being mangled.
fn localize_claim(reason: &str) -> Option<String> {
    let rest = reason.strip_prefix("claimed ")?;
    let (claim, measured) = rest.split_once(", measured ")?;
    if let Some((bits, rate)) = claim.split_once(" bit / ")
        && let Some(hz) = rate.strip_suffix(" Hz")
        && let Some((m_bits, m_rate)) = measured.split_once(" bit / ")
        && let Some(m_hz) = m_rate.strip_suffix(" Hz")
    {
        return Some(format!(
            "обещано {bits} бит / {hz} Гц, измерено {m_bits} бит / {m_hz} Гц"
        ));
    }
    let kbps = claim.strip_suffix(" kbps")?;
    let m_kbps = measured.strip_suffix(" kbps")?;
    Some(format!("обещано {kbps} кбит/с, измерено {m_kbps} кбит/с"))
}

/// One line that tells the whole fallback story: every reason a candidate was
/// dropped, localized, or `None` when nothing was rejected.
pub(crate) fn rejection_summary(reasons: &[String]) -> Option<String> {
    if reasons.is_empty() {
        return None;
    }
    let localized: Vec<String> = reasons
        .iter()
        .map(|reason| localized_reason(reason))
        .collect();
    Some(format!("отброшено: {}", localized.join("; ")))
}

/// Cuts `text` to `width` display columns, appending `…` when it was cut.
///
/// The shell renders Cyrillic, ASCII paths, and single-column glyphs (`↑↓ · …`)
/// only, so one character is one column and counting characters is exact here.
pub(crate) fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut kept: String = text.chars().take(width.saturating_sub(1)).collect();
    kept.push('…');
    kept
}

/// Keeps the head and tail of `text`, folding the middle into `…`.
///
/// Used for the status row so a long library path cannot push the live activity
/// text off the right edge of a narrow terminal.
pub(crate) fn truncate_middle(text: &str, width: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= width {
        return text.to_string();
    }
    if width <= 1 {
        return "…".repeat(width);
    }
    let head = width / 2;
    let tail = width - head - 1;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(chars[chars.len() - tail..].iter());
    out
}
