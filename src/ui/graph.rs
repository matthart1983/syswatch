//! Pluggable graph rendering for the multi-row chart tiles.
//!
//! Mirrors netwatch's `graph` module: a `GraphStyle` enum plus a `render`
//! entry point that dispatches to a per-style implementation. Every multi-row
//! sparkline in the app (CPU/Net/Disk aggregate strips, Overview KPI tiles)
//! routes through here so a single toggle (`g`) flips them all.
//!
//! Inputs are pre-normalized `f32` samples in `0..=1` to match what call sites
//! already compute. One-line inline sparklines (timeline strips) keep using
//! `widgets::sparkline` directly because they composite with labels/cursors.
//!
//! `GraphOpts.fade` enables a btop-style right-bright / left-dim gradient on
//! every column plus a faint dot grid behind the data. Call sites build the
//! opts from `App::graph_opts()` so a single config toggle governs the
//! entire UI.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Span,
    Frame,
};

use crate::ui::palette as p;
use crate::ui::theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphStyle {
    /// Solid block glyphs `▁▂▃▄▅▆▇█`, stacked bottom-up over the full row
    /// count, one column per sample.
    Bars,
    /// btop-style braille area plot: every sample is one dot wide, so a
    /// character cell holds two of them, filled bottom-up in quarter rows.
    Dots,
}

impl GraphStyle {
    pub fn label(self) -> &'static str {
        match self {
            GraphStyle::Bars => "bars",
            GraphStyle::Dots => "dots",
        }
    }
    /// Samples side by side in one character cell.
    pub fn per_cell(self) -> usize {
        match self {
            GraphStyle::Bars => 1,
            GraphStyle::Dots => 2,
        }
    }
    pub fn next(self) -> GraphStyle {
        match self {
            GraphStyle::Bars => GraphStyle::Dots,
            GraphStyle::Dots => GraphStyle::Bars,
        }
    }
}

/// Cross-cutting render preferences passed to every chart call site.
/// Fade + grid travel together because users want btop's whole look or
/// none of it.
#[derive(Debug, Clone, Copy)]
pub struct GraphOpts {
    /// Apply right-bright / left-dim color gradient per column AND draw a
    /// faint dot grid behind the data. The `terminal` theme dims the older
    /// half instead and has no grid. Off → original solid-color look.
    pub fade: bool,
    /// How many samples back from the newest the displayed moment is. Above
    /// 0 the graph shows a window that contains that moment and marks it, so
    /// every graph points at the snapshot the numbers come from (issue #67).
    pub back: usize,
}

impl Default for GraphOpts {
    fn default() -> Self {
        Self {
            fade: false,
            back: 0,
        }
    }
}

/// The displayed moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    /// Its sample in the series.
    pub sample: usize,
    /// The column of cells it is in.
    pub col: usize,
    /// What marks it: half a cell where a sample is half a cell wide.
    pub mark: char,
}

/// Which samples a graph of a given width shows, and where in it the
/// displayed moment falls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// Sample range `start..end` of the series, oldest first.
    pub start: usize,
    pub end: usize,
    /// Samples there is room for before the first one.
    pad: usize,
    /// Samples per cell, see [`GraphStyle::per_cell`].
    per: usize,
    /// `None` when the displayed moment is the newest one.
    pub cursor: Option<Cursor>,
}

impl Window {
    /// `width` is in cells and `back` counts from the newest sample. The
    /// window follows the newest samples until the moment reaches the middle
    /// of the graph, then scrolls with it, and stops at the oldest sample.
    pub fn new(len: usize, width: usize, back: usize, per: usize) -> Self {
        let room = width * per;
        if len == 0 || room == 0 {
            return Self {
                start: 0,
                end: 0,
                pad: room,
                per,
                cursor: None,
            };
        }
        let back = back.min(len - 1);
        let hidden = back.saturating_sub(room / 2).min(len.saturating_sub(room));
        let end = len - hidden;
        let start = end.saturating_sub(room);
        let mut win = Self {
            start,
            end,
            pad: room - (end - start),
            per,
            cursor: None,
        };
        if back > 0 {
            let sample = len - 1 - back;
            let slot = win.pad + sample - start;
            win.cursor = Some(Cursor {
                sample,
                col: slot / per,
                mark: match (per, slot % per) {
                    (1, _) => '\u{2503}', // ┃
                    (_, 0) => '\u{258c}', // ▌
                    _ => '\u{2590}',      // ▐
                },
            });
        }
        win
    }

    /// The visible part of `series`.
    pub fn slice<'a, T>(&self, series: &'a [T]) -> &'a [T] {
        &series[self.start.min(series.len())..self.end.min(series.len())]
    }

    /// The column of cells `sample` is drawn in.
    pub fn col(&self, sample: usize) -> Option<usize> {
        (self.start..self.end)
            .contains(&sample)
            .then(|| (self.pad + sample - self.start) / self.per)
    }

    /// The first column with a sample in it.
    pub fn first_col(&self) -> usize {
        self.pad / self.per
    }

    /// The newest sample drawn in column `col`.
    pub fn sample_at(&self, col: usize) -> Option<usize> {
        let slot = col * self.per + self.per - 1;
        let sample = self.start + slot.checked_sub(self.pad)?;
        (sample < self.end).then_some(sample)
    }
}

/// Fraction of its color a sample newer than the displayed moment keeps.
const AFTER_ALPHA: f32 = 0.45;

/// Mark the displayed moment on a drawn graph: a full-height
/// line there, and everything to its right dimmed because it had not happened
/// yet. Works on the finished cells, so every painter in the app shares it.
pub fn mark_moment(buf: &mut Buffer, area: Rect, cursor: Cursor) {
    let Cursor { col, mark, .. } = cursor;
    if col >= area.width as usize {
        return;
    }
    let plain = plain();
    for y in area.top()..area.bottom() {
        for x in area.left() + col as u16..area.right() {
            let Some(cell) = buf.cell_mut((x, y)) else {
                continue;
            };
            if x == area.left() + col as u16 {
                cell.set_char(mark);
                cell.set_style(
                    Style::default()
                        .fg(p::cursor())
                        .add_modifier(Modifier::BOLD),
                );
            } else if plain {
                cell.set_style(Style::default().add_modifier(Modifier::DIM));
            } else if cell.symbol() != " " {
                cell.fg = fade_color(cell.fg, p::bg(), AFTER_ALPHA);
            }
        }
    }
}

/// Lowest fraction of the base color the leftmost (oldest) column receives
/// when fade is on. 0.30 keeps the data visible without dominating.
const MIN_FADE_ALPHA: f32 = 0.30;

/// Lowest fraction of a table row's foreground color the bottommost
/// visible row receives. Higher than the chart fade (0.55 vs 0.30) so
/// table text stays legible at the dim end.
const MIN_ROW_FADE_ALPHA: f32 = 0.55;

/// Smallest chart (cells) where the grid overlay renders. Narrower tiles
/// would look noisy with grid dots overlapping the data.
const GRID_MIN_W: u16 = 16;
const GRID_MIN_H: u16 = 4;

const BLOCK_GLYPHS: [char; 8] = [
    '\u{2581}', '\u{2582}', '\u{2583}', '\u{2584}', '\u{2585}', '\u{2586}', '\u{2587}', '\u{2588}',
];

// Bit position in a braille cell mask for each (sub_col, sub_row).
// Braille pattern dots numbered 1–8 map to bits 0–7; the 4th row uses dots
// 7 and 8 (bits 6 and 7), which is why it's not a straight `row + col*4`.
// Public because the Dense view's `paint::area_graph` addresses the two
// sub-columns independently (two samples per cell) rather than filling both as
// `render_dots` does. Same bit table, different trade: horizontal samples
// instead of a solid area.
pub const BRAILLE_BIT: [[u8; 4]; 2] = [
    [0, 1, 2, 6], // sub_col 0: rows 0..=3 → dots 1, 2, 3, 7
    [3, 4, 5, 7], // sub_col 1: rows 0..=3 → dots 4, 5, 6, 8
];
pub const BRAILLE_BASE: u32 = 0x2800;

/// Render `samples` (each clamped to `0..=1`, the whole series, oldest first)
/// into `area` using `style`. A NaN sample is one that wasn't reported and
/// leaves its column blank.
pub fn render(
    f: &mut Frame,
    area: Rect,
    samples: &[f32],
    style: GraphStyle,
    color: Color,
    opts: GraphOpts,
) {
    let win = Window::new(
        samples.len(),
        area.width as usize,
        opts.back,
        style.per_cell(),
    );
    render_shown(f, area, win.slice(samples), &win, style, color, opts);
}

/// [`render`] for a series already cut to `win`, such as the ones
/// `History::proc_series` builds.
pub fn render_shown(
    f: &mut Frame,
    area: Rect,
    shown: &[f32],
    win: &Window,
    style: GraphStyle,
    color: Color,
    opts: GraphOpts,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if opts.fade && !plain() && area.width >= GRID_MIN_W && area.height >= GRID_MIN_H {
        render_grid(f.buffer_mut(), area);
    }
    match style {
        GraphStyle::Bars => render_bars(f.buffer_mut(), area, shown, color, opts),
        GraphStyle::Dots => render_dots(f.buffer_mut(), area, shown, color, opts),
    }
    if let Some(cursor) = win.cursor {
        mark_moment(f.buffer_mut(), area, cursor);
    }
}

fn render_bars(buf: &mut Buffer, area: Rect, samples: &[f32], base: Color, opts: GraphOpts) {
    let cell_w = area.width as usize;
    let cell_h = area.height as usize;
    if cell_w == 0 || cell_h == 0 || samples.is_empty() {
        return;
    }
    let take = cell_w;
    let slice: &[f32] = if samples.len() > take {
        &samples[samples.len() - take..]
    } else {
        samples
    };
    let n = slice.len();
    let n_minus_1 = n.saturating_sub(1).max(1) as f32;

    // Paint the full chart area with the theme bg first. The pre-fade
    // implementation used a `Paragraph::new(lines).style(.bg(p::bg()))`
    // which covered every cell, including columns past `samples.len()`
    // when the history was short. The per-cell loop below only touches
    // data columns, so without this pass empty leading columns would
    // keep whatever was in the buffer (typically the terminal default —
    // visually close to the theme bg on dark themes but not identical).
    // Skip when fade is on so we don't erase the grid render that ran
    // just before us.
    if !opts.fade {
        for y in 0..cell_h {
            for x in 0..cell_w {
                if let Some(cell) = buf.cell_mut((area.x + x as u16, area.y + y as u16)) {
                    cell.set_char(' ');
                    cell.set_style(Style::default().bg(p::bg()));
                }
            }
        }
    }

    for (i, &v) in slice.iter().enumerate() {
        if v.is_nan() {
            continue;
        }
        let v = v.clamp(0.0, 1.0);
        let ink = column_style(base, i as f32 / n_minus_1, opts, plain());
        let x_offset = cell_w.saturating_sub(n) + i;
        let x = area.x + x_offset as u16;
        // Eighth-rows of fill, stacked bottom-up, so a taller tile reads more
        // finely. A reported sample always shows at least the baseline.
        let eighths = if cell_h == 1 {
            (v * 7.0).round() as usize + 1
        } else {
            ((v * (cell_h * 8) as f32).round() as usize).max(1)
        };
        for cy in 0..cell_h {
            let fill = eighths.saturating_sub((cell_h - 1 - cy) * 8).min(8);
            if fill == 0 {
                continue;
            }
            if let Some(cell) = buf.cell_mut((x, area.y + cy as u16)) {
                cell.set_char(BLOCK_GLYPHS[fill - 1]);
                cell.set_style(ink);
            }
        }
    }
}

fn render_dots(buf: &mut Buffer, area: Rect, samples: &[f32], color: Color, opts: GraphOpts) {
    let cell_w = area.width as usize;
    let cell_h = area.height as usize;
    if cell_w == 0 || cell_h == 0 || samples.is_empty() {
        return;
    }
    let pix_h = cell_h * 4;

    let take = cell_w * 2;
    let slice: &[f32] = if samples.len() > take {
        &samples[samples.len() - take..]
    } else {
        samples
    };

    // Paint BG across the area first so partial fills sit on a clean ground.
    // When fade is on the grid pass already touched the area; this re-paints
    // every cell, so don't run BG-paint when fade is enabled or we'd erase
    // the grid.
    if !opts.fade {
        for y in 0..cell_h {
            for x in 0..cell_w {
                if let Some(cell) = buf.cell_mut((area.x + x as u16, area.y + y as u16)) {
                    cell.set_char(' ');
                    cell.set_style(Style::default().bg(p::bg()));
                }
            }
        }
    }

    let mut masks = vec![vec![0u8; cell_w]; cell_h];
    let n = slice.len();
    // Right-aligned like the bars, so "now" is the right edge from the start.
    let pad = cell_w * 2 - n;

    for (i, &v) in slice.iter().enumerate() {
        if v.is_nan() {
            continue;
        }
        let v = v.clamp(0.0, 1.0);
        let top_pixel_from_bottom = ((v * (pix_h as f32 - 1.0)).round() as usize).min(pix_h - 1);
        for fill in 0..=top_pixel_from_bottom {
            let pix_y_from_top = (pix_h - 1) - fill;
            let cell_y = pix_y_from_top / 4;
            let row_in_cell = pix_y_from_top % 4;
            let slot = pad + i;
            masks[cell_y][slot / 2] |= 1 << BRAILLE_BIT[slot % 2][row_in_cell];
        }
    }

    let n_minus_1 = n.saturating_sub(1).max(1) as f32;

    for (y, row) in masks.iter().enumerate() {
        for (x, &mask) in row.iter().enumerate() {
            if mask == 0 {
                continue;
            }
            let age = ((x * 2 + 1).saturating_sub(pad) as f32 / n_minus_1).min(1.0);
            let ch = char::from_u32(BRAILLE_BASE | mask as u32).unwrap_or(' ');
            if let Some(cell) = buf.cell_mut((area.x + x as u16, area.y + y as u16)) {
                cell.set_char(ch);
                cell.set_style(column_style(color, age, opts, plain()));
            }
        }
    }
}

// ── fade + grid helpers ─────────────────────────────────────────────────────

/// Whether the theme only allows the terminal's own palette.
fn plain() -> bool {
    theme::active().name == "terminal"
}

/// Style of one graph column. `at` runs from 0 at the oldest column to 1 at
/// the newest.
///
/// The `terminal` theme can't blend colors, so its fade is the one step it
/// has: the older half is dim. While looking back, dim already means "after
/// the displayed moment", so the fade gives way to that.
fn column_style(base: Color, at: f32, opts: GraphOpts, plain: bool) -> Style {
    let style = Style::default().fg(base).bg(p::bg());
    if !opts.fade {
        style
    } else if !plain {
        let alpha = MIN_FADE_ALPHA + (1.0 - MIN_FADE_ALPHA) * at;
        style.fg(fade_color_inner(base, p::bg(), alpha, false))
    } else if at < 0.5 && opts.back == 0 {
        style.add_modifier(Modifier::DIM)
    } else {
        style
    }
}

/// Linear-interpolate from `bg` toward `base` at fraction `alpha`. Uses RGB
/// interpolation; ANSI named colors are resolved via a standard xterm
/// palette so the default theme (which uses Color::Green, Color::Cyan, …)
/// still preserves its hue at the dim end instead of fading to grayscale.
pub fn fade_color(base: Color, bg: Color, alpha: f32) -> Color {
    fade_color_inner(base, bg, alpha, theme::active().name == "terminal")
}

/// The decision split out from the theme lookup so it can be tested without
/// mutating the global active theme (which would race the other fade tests).
///
/// `defer_to_terminal` short-circuits the interpolation: the `terminal`
/// theme's whole contract is that syswatch emits nothing but the user's own
/// palette, and interpolating produces 24-bit RGB for every faded cell —
/// with fade on, the majority of the frame. There is no 16-color equivalent
/// of a gradient, so fade degrades to off rather than to wrong and the base
/// color passes through untouched. `bg` is also `Reset` under that theme, so
/// the real background is unknown; fading toward an assumed black would be
/// wrong on a light terminal regardless.
pub fn fade_color_inner(base: Color, bg: Color, alpha: f32, defer_to_terminal: bool) -> Color {
    if defer_to_terminal {
        return base;
    }
    let alpha = alpha.clamp(0.0, 1.0);
    let (br, bgc, bb) = to_rgb_or_default(base, (255, 255, 255));
    let (gr, gg, gb) = to_rgb_or_default(bg, (0, 0, 0));
    Color::Rgb(
        lerp_u8(gr, br, alpha),
        lerp_u8(gg, bgc, alpha),
        lerp_u8(gb, bb, alpha),
    )
}

fn to_rgb_or_default(c: Color, fallback: (u8, u8, u8)) -> (u8, u8, u8) {
    match c {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Reset => fallback,
        Color::Black => (0, 0, 0),
        Color::Red => (170, 0, 0),
        Color::Green => (0, 170, 0),
        Color::Yellow => (170, 85, 0),
        Color::Blue => (0, 0, 170),
        Color::Magenta => (170, 0, 170),
        Color::Cyan => (0, 170, 170),
        Color::Gray => (170, 170, 170),
        Color::DarkGray => (85, 85, 85),
        Color::LightRed => (255, 85, 85),
        Color::LightGreen => (85, 255, 85),
        Color::LightYellow => (255, 255, 85),
        Color::LightBlue => (85, 85, 255),
        Color::LightMagenta => (255, 85, 255),
        Color::LightCyan => (85, 255, 255),
        Color::White => (255, 255, 255),
        _ => fallback,
    }
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t)
        .round()
        .clamp(0.0, 255.0) as u8
}

/// Linear alpha for the `row_idx`-th visible row in a table of `total_rows`
/// rows. Row 0 → 1.0, last row → `MIN_ROW_FADE_ALPHA`. Single-row tables
/// return 1.0 (avoid div-by-zero edge case).
pub fn row_fade_alpha(row_idx: usize, total_rows: usize) -> f32 {
    if total_rows <= 1 {
        return 1.0;
    }
    let denom = (total_rows - 1) as f32;
    1.0 - (1.0 - MIN_ROW_FADE_ALPHA) * (row_idx as f32 / denom)
}

/// Map over every span in `spans`, blending each span's fg toward `bg` at
/// `alpha`. Spans without an explicit fg are left untouched so unstyled
/// text doesn't suddenly pick up a fade color it wasn't supposed to have.
pub fn fade_spans_fg<'a>(spans: Vec<Span<'a>>, bg: Color, alpha: f32) -> Vec<Span<'a>> {
    spans
        .into_iter()
        .map(|mut s| {
            if let Some(fg) = s.style.fg {
                s.style = s.style.fg(fade_color(fg, bg, alpha));
            }
            s
        })
        .collect()
}

/// Faint dot grid behind the chart. Renders before the data so any data
/// cell overwrites a grid cell; the empty regions show the grid through.
fn render_grid(buf: &mut Buffer, area: Rect) {
    let grid_color = fade_color(Color::Rgb(150, 150, 150), p::bg(), 0.20);
    let cell_w = area.width as usize;
    let cell_h = area.height as usize;
    let v_step = (cell_w / 4).max(2);
    let h_step = (cell_h / 4).max(1);

    for x in (v_step..cell_w).step_by(v_step) {
        for cy in 0..cell_h {
            if let Some(cell) = buf.cell_mut((area.x + x as u16, area.y + cy as u16)) {
                cell.set_char('·');
                cell.set_style(Style::default().fg(grid_color).bg(p::bg()));
            }
        }
    }
    for y in (h_step..cell_h).step_by(h_step) {
        for cx in 0..cell_w {
            if let Some(cell) = buf.cell_mut((area.x + cx as u16, area.y + y as u16)) {
                if cell.symbol() != "·" {
                    cell.set_char('·');
                    cell.set_style(Style::default().fg(grid_color).bg(p::bg()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_cycles_styles() {
        assert_eq!(GraphStyle::Bars.next(), GraphStyle::Dots);
        assert_eq!(GraphStyle::Dots.next(), GraphStyle::Bars);
    }

    #[test]
    fn label_is_stable() {
        assert_eq!(GraphStyle::Bars.label(), "bars");
        assert_eq!(GraphStyle::Dots.label(), "dots");
    }

    #[test]
    fn dots_writes_braille_chars_for_nonzero_samples() {
        let area = Rect::new(0, 0, 4, 2);
        let mut buf = Buffer::empty(area);
        render_dots(
            &mut buf,
            area,
            &[1.0, 1.0, 0.5, 0.5, 0.25, 0.25, 0.0, 0.0],
            Color::White,
            GraphOpts::default(),
        );
        let top_left = buf
            .cell((0u16, 0u16))
            .unwrap()
            .symbol()
            .chars()
            .next()
            .unwrap();
        assert!(
            (top_left as u32) >= BRAILLE_BASE && (top_left as u32) < BRAILLE_BASE + 256,
            "expected braille at top-left, got {:?}",
            top_left
        );
        let zero_top = buf
            .cell((3u16, 0u16))
            .unwrap()
            .symbol()
            .chars()
            .next()
            .unwrap();
        assert_eq!(zero_top, ' ');
    }

    fn col(buf: &Buffer, x: u16, h: u16) -> String {
        (0..h).map(|y| buf.cell((x, y)).unwrap().symbol()).collect()
    }

    #[test]
    fn bars_stack_to_the_height_of_the_tile() {
        let area = Rect::new(0, 0, 4, 2);
        let mut buf = Buffer::empty(area);
        render_bars(
            &mut buf,
            area,
            &[0.0, 0.25, 0.75, 1.0],
            Color::White,
            GraphOpts::default(),
        );
        // Quiet samples keep a baseline; the top row only fills above half.
        assert_eq!(col(&buf, 0, 2), " ▁");
        assert_eq!(col(&buf, 1, 2), " ▄");
        assert_eq!(col(&buf, 2, 2), "▄█");
        assert_eq!(col(&buf, 3, 2), "██");
    }

    #[test]
    fn both_styles_right_align_and_leave_unreported_samples_blank() {
        let area = Rect::new(0, 0, 5, 1);
        type Paint = fn(&mut Buffer, Rect, &[f32], Color, GraphOpts);
        let bars = &[1.0, f32::NAN, 1.0][..];
        let dots = &[1.0, 1.0, f32::NAN, f32::NAN, 1.0, 1.0][..];
        for (paint, samples) in [(render_bars as Paint, bars), (render_dots, dots)] {
            let mut buf = Buffer::empty(area);
            paint(&mut buf, area, samples, Color::White, GraphOpts::default());
            let blank: Vec<bool> = (0..5)
                .map(|x| buf.cell((x, 0u16)).unwrap().symbol() == " ")
                .collect();
            assert_eq!(blank, [true, true, false, true, false]);
        }
    }

    #[test]
    fn a_live_window_ends_at_the_newest_sample_and_has_no_cursor() {
        let w = Window::new(200, 50, 0, 1);
        assert_eq!((w.start, w.end, w.pad, w.cursor), (150, 200, 0, None));
        let w = Window::new(10, 50, 0, 1);
        assert_eq!((w.start, w.end, w.pad, w.cursor), (0, 10, 40, None));
        // Two samples to a cell: the same width shows twice as many.
        let w = Window::new(200, 50, 0, 2);
        assert_eq!((w.start, w.end, w.pad, w.cursor), (100, 200, 0, None));
    }

    #[test]
    fn the_cursor_always_falls_on_the_displayed_sample() {
        for per in [1usize, 2] {
            for len in [1usize, 2, 10, 49, 50, 51, 200] {
                for width in [1usize, 2, 7, 50] {
                    for back in 1..len {
                        let w = Window::new(len, width, back, per);
                        let c = w.cursor.expect("scrubbed windows have a cursor");
                        let what = format!("len {len} width {width} back {back}: {w:?}");
                        assert_eq!(c.sample, len - 1 - back, "{what}");
                        assert!(c.col < width, "{what}");
                        assert_eq!(w.col(c.sample), Some(c.col), "{what}");
                        let there = w.sample_at(c.col).expect("a sample");
                        assert!((c.sample..c.sample + per).contains(&there), "{what}");
                        assert_eq!(w.pad + (w.end - w.start), width * per);
                    }
                }
            }
        }
    }

    #[test]
    fn the_window_reaches_the_oldest_sample() {
        for per in [1, 2] {
            let w = Window::new(200, 50, 199, per);
            assert_eq!((w.start, w.cursor.unwrap().col), (0, 0));
        }
    }

    #[test]
    fn a_sample_in_dots_is_one_dot_wide() {
        let area = Rect::new(0, 0, 2, 1);
        let mut buf = Buffer::empty(area);
        // Three samples: the first of the four slots stays empty.
        let samples = [1.0, 0.0, 1.0];
        render_dots(&mut buf, area, &samples, Color::White, GraphOpts::default());
        let bits = |x: u16| buf[(x, 0)].symbol().chars().next().unwrap() as u32 - BRAILLE_BASE;
        assert_eq!(bits(0), 0b1011_1000, "right half full, left half empty");
        assert_eq!(
            bits(1),
            0b0100_0000 | 0b1011_1000,
            "a baseline dot, then full"
        );
    }

    #[test]
    fn the_marker_is_as_wide_as_a_sample() {
        let mark = |back, per| Window::new(20, 10, back, per).cursor.unwrap().mark;
        assert_eq!((mark(1, 2), mark(2, 2)), ('\u{258c}', '\u{2590}'));
        assert_eq!(mark(1, 1), '\u{2503}');
    }

    #[test]
    fn dots_handles_zero_area() {
        let area = Rect::new(0, 0, 0, 0);
        let mut buf = Buffer::empty(Rect::new(0, 0, 1, 1));
        render_dots(&mut buf, area, &[1.0], Color::White, GraphOpts::default());
    }

    #[test]
    fn fade_passes_base_through_untouched_for_terminal_theme() {
        // With fade on, interpolation is applied to most of the frame. If
        // it ran under the `terminal` theme every faded cell would emit
        // 24-bit RGB and the theme would stop honoring the user's palette —
        // measured at 623 truecolor escapes per frame before this guard.
        let base = Color::Cyan;
        for alpha in [0.0, 0.3, 0.55, 1.0] {
            assert_eq!(
                fade_color_inner(base, Color::Reset, alpha, true),
                base,
                "alpha {alpha} must pass through under the terminal theme"
            );
        }
        // Every other theme keeps the gradient.
        assert!(matches!(
            fade_color_inner(Color::Rgb(200, 100, 50), Color::Rgb(0, 0, 0), 0.5, false),
            Color::Rgb(..)
        ));
    }

    #[test]
    fn fade_under_the_terminal_theme_dims_the_older_half() {
        let fade = |back| GraphOpts { fade: true, back };
        let old = column_style(Color::Green, 0.2, fade(0), true);
        assert_eq!(old.fg, Some(Color::Green));
        assert!(old.add_modifier.contains(Modifier::DIM));
        let new = column_style(Color::Green, 0.8, fade(0), true);
        assert!(!new.add_modifier.contains(Modifier::DIM));
        let looking_back = column_style(Color::Green, 0.2, fade(9), true);
        assert!(!looking_back.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn fade_color_endpoints_match_inputs() {
        let base = Color::Rgb(200, 100, 50);
        let bg = Color::Rgb(0, 0, 0);
        assert_eq!(fade_color(base, bg, 1.0), base);
        assert_eq!(fade_color(base, bg, 0.0), bg);
    }

    #[test]
    fn fade_named_green_against_reset_bg_stays_green() {
        // Same regression as netwatch v0.21 — named colors must map to
        // sensible RGB or fade ends up grayscale instead of preserving hue.
        let dim = fade_color(Color::Green, Color::Reset, 0.3);
        match dim {
            Color::Rgb(r, g, b) => {
                assert_eq!(r, 0);
                assert!(g > 0 && g < 170);
                assert_eq!(b, 0);
            }
            _ => panic!("expected Rgb, got {:?}", dim),
        }
    }

    #[test]
    fn row_fade_alpha_endpoints_and_midpoint() {
        assert!((row_fade_alpha(0, 10) - 1.0).abs() < 1e-6);
        assert!((row_fade_alpha(9, 10) - MIN_ROW_FADE_ALPHA).abs() < 1e-6);
        assert!((row_fade_alpha(0, 1) - 1.0).abs() < 1e-6); // single row
    }

    #[test]
    fn bars_with_fade_produces_different_colors_left_to_right() {
        // Regression guard: if a refactor accidentally drops the `if
        // opts.fade` branch in render_bars, this test catches it because
        // the left and right cells would end up with identical colors.
        let area = Rect::new(0, 0, 8, 1);
        let mut buf = Buffer::empty(area);
        let samples = vec![1.0_f32; 8];
        render_bars(
            &mut buf,
            area,
            &samples,
            Color::Rgb(200, 100, 50),
            GraphOpts {
                fade: true,
                ..Default::default()
            },
        );
        let left_fg = buf.cell((0u16, 0u16)).unwrap().fg;
        let right_fg = buf.cell((7u16, 0u16)).unwrap().fg;
        assert_ne!(
            left_fg, right_fg,
            "fade on should produce a per-column gradient; got the same fg on both ends"
        );
        // Right edge should be the full base color (alpha=1.0).
        assert_eq!(right_fg, Color::Rgb(200, 100, 50));
    }

    #[test]
    fn bars_without_fade_uses_uniform_color() {
        let area = Rect::new(0, 0, 8, 1);
        let mut buf = Buffer::empty(area);
        let samples = vec![1.0_f32; 8];
        render_bars(
            &mut buf,
            area,
            &samples,
            Color::Rgb(200, 100, 50),
            GraphOpts::default(),
        );
        let left_fg = buf.cell((0u16, 0u16)).unwrap().fg;
        let right_fg = buf.cell((7u16, 0u16)).unwrap().fg;
        assert_eq!(left_fg, right_fg);
        assert_eq!(left_fg, Color::Rgb(200, 100, 50));
    }
}
