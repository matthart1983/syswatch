//! Building blocks the tabs share: boxes, aligned columns, sparklines and the
//! clock axis. Everything clips to its box and no value can push the next
//! column along.

use std::time::{Duration, SystemTime};

use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    Frame,
};
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::insights::Severity;
use crate::ui::graph::{self, Window};
use crate::ui::mouse::Hit;
use crate::ui::palette as p;
use crate::ui::widgets;

/// A titled box with a note at the right end of its top border. Returns the
/// inside, less one blank column on each side.
pub fn boxed(f: &mut Frame, area: Rect, title: &str, note: &str) -> Rect {
    let mut block = widgets::panel(title);
    // The title wins over the note where both don't fit.
    if !note.is_empty() && title.width() + note.width() + 8 <= area.width as usize {
        block = block.title_top(
            Line::from(Span::styled(
                format!(" {note} "),
                Style::default().fg(p::text_muted()),
            ))
            .right_aligned(),
        );
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(2),
        ..inner
    }
}

pub fn muted() -> Style {
    Style::default().fg(p::text_muted())
}

pub fn plain() -> Style {
    Style::default().fg(p::text_primary())
}

pub fn bold() -> Style {
    plain().add_modifier(Modifier::BOLD)
}

/// Write `s` from column `x`, clipped before `x_end`. Returns the column
/// after it.
pub fn put(f: &mut Frame, x: u16, y: u16, x_end: u16, s: &str, style: Style) -> u16 {
    let area = f.area();
    if x >= x_end || y >= area.bottom() || x >= area.right() {
        return x;
    }
    let room = (x_end.min(area.right()) - x) as usize;
    f.buffer_mut()
        .set_stringn(x, y, truncate(s, room), room, style)
        .0
}

/// Write `s` so that it ends just before `x_end`. Dropped if it would start
/// left of `x_min`.
pub fn put_right(f: &mut Frame, x_min: u16, y: u16, x_end: u16, s: &str, style: Style) {
    let w = s.width() as u16;
    if w <= x_end.saturating_sub(x_min) {
        put(f, x_end - w, y, x_end, s, style);
    }
}

/// `s` cut to `w` display columns, with an ellipsis when something is lost.
pub fn truncate(s: &str, w: usize) -> String {
    crate::ui::lite::truncate_end(s, w as u16)
}

/// One column of a table.
pub struct Col {
    pub head: &'static str,
    pub w: u16,
    pub right: bool,
}

pub const fn left(head: &'static str, w: u16) -> Col {
    Col {
        head,
        w,
        right: false,
    }
}

pub const fn right(head: &'static str, w: u16) -> Col {
    Col {
        head,
        w,
        right: true,
    }
}

const GAP: u16 = 2;

/// Columns a table of `cols` takes, gaps included.
pub fn width(cols: &[Col]) -> u16 {
    cols.iter().map(|c| c.w + GAP).sum()
}

fn cells<'a>(
    f: &mut Frame,
    x: u16,
    y: u16,
    x_end: u16,
    cols: &[Col],
    values: impl Iterator<Item = (&'a str, Style)>,
) -> u16 {
    let mut x = x;
    for (col, (value, style)) in cols.iter().zip(values) {
        let end = (x + col.w).min(x_end);
        if col.right {
            put_right(f, x, y, end, value, style);
        } else {
            put(f, x, y, end, value, style);
        }
        x += col.w + GAP;
    }
    x
}

/// Column titles. Returns the column after the last one.
pub fn head(f: &mut Frame, x: u16, y: u16, x_end: u16, cols: &[Col]) -> u16 {
    cells(f, x, y, x_end, cols, cols.iter().map(|c| (c.head, muted())))
}

/// One row, a value per column.
pub fn row(
    f: &mut Frame,
    x: u16,
    y: u16,
    x_end: u16,
    cols: &[Col],
    values: &[(String, Style)],
) -> u16 {
    cells(
        f,
        x,
        y,
        x_end,
        cols,
        values.iter().map(|(v, s)| (v.as_str(), *s)),
    )
}

/// Shade a selected row.
pub fn select(f: &mut Frame, area: Rect, y: u16) {
    for x in area.left()..area.right() {
        if let Some(cell) = f.buffer_mut().cell_mut((x, y)) {
            cell.set_bg(p::selection_bg());
        }
    }
}

/// A one-row history. `shown` is already cut to `win`; `top` is the value
/// that fills the row.
pub fn spark(
    f: &mut Frame,
    app: &App,
    area: Rect,
    shown: Option<&Vec<f32>>,
    win: &Window,
    top: f32,
    color: Color,
) {
    let scaled: Vec<f32> = match shown {
        Some(v) => v.iter().map(|v| v / top.max(f32::MIN_POSITIVE)).collect(),
        None => vec![f32::NAN; win.end - win.start],
    };
    // The selected row's shading must survive the graph's own background.
    let bg = f
        .buffer_mut()
        .cell((area.x, area.y))
        .map_or(p::bg(), |c| c.bg);
    let opts = graph::GraphOpts {
        fade: false,
        ..app.graph_opts()
    };
    graph::render_shown(f, area, &scaled, win, app.graph_style, color, opts);
    for x in area.left()..area.right() {
        if let Some(cell) = f.buffer_mut().cell_mut((x, area.y)) {
            cell.set_bg(bg);
        }
    }
}

/// Largest value of a set of series, for one scale across a table.
pub fn top_of<'a>(series: impl Iterator<Item = &'a Vec<f32>>, at_least: f32) -> f32 {
    series
        .flatten()
        .copied()
        .fold(at_least, |a, b| if b > a { b } else { a })
}

pub fn clock(t: SystemTime) -> String {
    let t: chrono::DateTime<chrono::Local> = t.into();
    t.format("%H:%M:%S").to_string()
}

/// `45s`, `1m 42s`, `2h 05m`.
pub fn span(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

/// Clock times for the row under a graph `width` columns wide: both ends, and
/// the displayed moment under its cursor (flagged `true`), each with the column
/// it starts in. `len` is the length of the series `win` was cut from.
pub fn clock_labels(app: &App, width: u16, win: &Window, len: usize) -> Vec<(u16, String, bool)> {
    const W: u16 = 8;
    if width < W + 2 || win.end == win.start {
        return Vec::new();
    }
    let at = |sample: usize| {
        app.history
            .times
            .nth_back(len - 1 - sample)
            .map(|t| clock(*t))
            .unwrap_or_default()
    };
    let last = width - W;
    let mut out = Vec::new();
    // The displayed moment goes first; an end label gives way to it.
    let mut taken = (width, width);
    if let Some(cursor) = win.cursor {
        let x = (cursor.col as u16).saturating_sub(W / 2).min(last);
        out.push((x, at(cursor.sample), true));
        taken = (x, x + W);
    }
    let start = win.first_col() as u16;
    if start + W < taken.0 && start + W < last {
        out.push((start, at(win.start), false));
    }
    if win.cursor.is_none() || taken.1 < last {
        out.push((last, at(win.end - 1), false));
    }
    out
}

/// Draw [`clock_labels`].
pub fn clock_axis(f: &mut Frame, app: &App, area: Rect, win: &Window, len: usize) {
    for (x, text, moment) in clock_labels(app, area.width, win, len) {
        let style = if moment { bold() } else { muted() };
        put(f, area.x + x, area.y, area.right(), &text, style);
    }
}

/// A graph with its name and value in a left gutter and its scale at the
/// right, so that several stacked ones share one time axis.
pub struct Track<'a> {
    pub name: &'a str,
    pub value: String,
    pub sub: String,
    /// The value that fills the graph, in words.
    pub top: String,
    /// 0..1, NaN where nothing was reported.
    pub series: Vec<f32>,
    pub color: Color,
}

pub const TRACK_LEFT: u16 = 20;
pub const TRACK_RIGHT: u16 = 7;

/// The part of a track's area its graph covers.
pub fn track_graph(area: Rect) -> Rect {
    Rect {
        x: area.x + TRACK_LEFT,
        width: area.width.saturating_sub(TRACK_LEFT + TRACK_RIGHT),
        ..area
    }
}

pub fn track(f: &mut Frame, app: &App, area: Rect, t: &Track) {
    if area.height == 0 || area.width <= TRACK_LEFT + TRACK_RIGHT {
        return;
    }
    let g = track_graph(area);
    let gutter = area.x + TRACK_LEFT - 1;
    let x = put(f, area.x, area.y, gutter, t.name, muted());
    put_right(f, x + 1, area.y, gutter, &t.value, bold());
    if area.height > 1 {
        put_right(f, area.x, area.y + 1, gutter, &t.sub, muted());
    }
    app.hits.add(g, Hit::Graph(t.series.len()));
    graph::render(f, g, &t.series, app.graph_style, t.color, app.graph_opts());
    put_right(f, g.right(), area.y, area.right(), &t.top, muted());
}

/// `bytes` against a round scale: the value at the top of the graph, and the
/// series divided by it.
pub fn rate_scale(app: &App, series: Vec<f64>, width: u16) -> (Vec<f32>, String) {
    let win = app.window(series.len(), width);
    let peak = win.slice(&series).iter().copied().fold(0.0, f64::max);
    // Under 10 KB/s is background chatter; a graph of it at full height would
    // look like traffic.
    let top = crate::ui::dense::nice_ceil(peak.max(10_240.0) as u64) as f64;
    (
        series.iter().map(|v| (v / top) as f32).collect(),
        short_bytes(top as u64),
    )
}

/// `23M`, for an axis: short enough for its gutter whatever the value.
pub fn short_bytes(b: u64) -> String {
    let mut v = b as f64;
    for unit in ["B", "K", "M", "G", "T"] {
        if v < 999.5 {
            // One decimal only where it says something.
            return if v < 9.95 && v.fract() >= 0.05 {
                format!("{v:.1}{unit}")
            } else {
                format!("{v:.0}{unit}")
            };
        }
        v /= 1024.0;
    }
    format!("{v:.0}P")
}

/// A rate, blank when there is none: a column of `0 B/s` hides the one row
/// that has a figure.
pub fn rate_or_blank(v: f64) -> String {
    if v < 1.0 {
        String::new()
    } else {
        widgets::human_rate(v)
    }
}

/// Percent of one core, blank when idle.
pub fn cpu_or_blank(pct: f32) -> String {
    if pct < 0.05 {
        String::new()
    } else {
        format!("{pct:.1}")
    }
}

/// A line split in a filled and an unfilled part.
pub fn meter(f: &mut Frame, area: Rect, frac: f32, color: Color) {
    let filled = (frac.clamp(0.0, 1.0) * area.width as f32).round() as u16;
    for i in 0..area.width {
        let color = if i < filled { color } else { p::border() };
        put(
            f,
            area.x + i,
            area.y,
            area.right(),
            "\u{2501}",
            Style::default().fg(color),
        );
    }
}

pub fn severity_color(s: Severity) -> Color {
    match s {
        Severity::Crit => p::status_error(),
        Severity::Warn => p::status_warn(),
        Severity::Info => p::status_info(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn spans_read_as_a_person_would_say_them() {
        assert_eq!(span(Duration::from_secs(20)), "20s");
        assert_eq!(span(Duration::from_secs(102)), "1m 42s");
        assert_eq!(span(Duration::from_secs(7500)), "2h 05m");
    }

    #[test]
    fn short_bytes_fit_the_axis_gutter() {
        for shift in 0..50 {
            assert!(short_bytes(1023 << shift).len() < TRACK_RIGHT as usize);
        }
        assert_eq!(short_bytes(200 * 1024), "200K");
    }

    #[test]
    fn a_right_aligned_value_wider_than_its_column_never_spills() {
        let mut t = Terminal::new(TestBackend::new(20, 1)).unwrap();
        t.draw(|f| {
            put(f, 0, 0, 20, "name", plain());
            put_right(f, 5, 0, 10, "1234567", plain());
        })
        .unwrap();
        assert_eq!(
            t.backend().buffer().content()[..10]
                .iter()
                .map(|c| c.symbol())
                .collect::<String>(),
            "name      "
        );
    }

    #[test]
    fn idle_figures_are_blank() {
        assert_eq!(rate_or_blank(0.0), "");
        assert_eq!(cpu_or_blank(0.0), "");
        assert_eq!(cpu_or_blank(3.04), "3.0");
    }
}
