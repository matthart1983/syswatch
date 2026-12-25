//! SysWatch Lite — the minimal single-screen view.
//!
//! One screen answering one question: *why is my machine hot, slow, or loud?*
//! Drawn at an 80×24 reference grid with six advertised keys and four colors,
//! it is the deliberate counterpart to the twelve-tab full TUI — a different
//! product for someone with one machine, not the full tool with tabs hidden.
//!
//! It is also the sibling of NetWatch Lite: the same band rows and palette, so
//! muscle memory carries between them. The table differs, because this one has
//! programs in it and their history over the session.
//!
//! Everything positional lives in this file as a `const`, so a layout change
//! is a one-line edit rather than a hunt through render code — and the tests
//! at the bottom assert the fields tile without overlapping and end exactly on
//! the content edge.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::collect::Snapshot;
use crate::insights::Severity;
use crate::programs;
use crate::ui::headline::moment;
use crate::ui::palette as p;
use crate::ui::{graph, kit};

// ── The reference grid ──────────────────────────────────────────────────────
//
// 80×24 is the size the design was drawn at and the size this layout must
// reproduce character-for-character. It is *not* a cap: `Layout` below
// generalises these to whatever terminal is actually attached.

pub const GRID_W: u16 = 80;
pub const GRID_H: u16 = 24;

/// Content starts at col 1 — col 0 and col 79 are padding.
pub const CONTENT_X: u16 = 1;
/// Content width in columns at the reference size.
pub const CONTENT_W: u16 = 78;

pub const ROW_HEADER: u16 = 0;
pub const ROW_CPU_LABEL: u16 = 2;
pub const ROW_CPU_CHART: u16 = 3;
pub const CPU_CHART_H: u16 = 3;
pub const ROW_MEM_LABEL: u16 = 6;
pub const ROW_MEM_CHART: u16 = 7;
pub const MEM_CHART_H: u16 = 2;
pub const ROW_AXIS: u16 = 9;
pub const ROW_VITALS: u16 = 10;
pub const ROW_TABLE_HEAD: u16 = 12;
pub const ROW_RULE: u16 = 13;
pub const ROW_PROCS: u16 = 14;
/// Process rows at the reference size with no detail block open.
pub const PROC_ROWS: u16 = 8;
pub const ROW_PROMPT: u16 = 22;
pub const ROW_FOOTER: u16 = 23;

/// Rows the detail block costs off the bottom of the process list.
pub const DETAIL_ROWS: u16 = 3;

// ── Grid invariants, checked at compile time ────────────────────────────────
//
// These are the constraints that make the reference grid a grid rather than a
// pile of numbers. A `const` assertion means breaking one is a build error at
// the line you edited, not a visual glitch someone notices later.

/// CPU is three rows tall and memory two. The asymmetry is a claim, not an
/// oversight: when a machine feels wrong, CPU is the answer more often than
/// RAM. Do not equalize them.
const _: () = assert!(CPU_CHART_H > MEM_CHART_H);
/// The charts and the axis must not collide.
const _: () = assert!(ROW_CPU_CHART + CPU_CHART_H == ROW_MEM_LABEL);
const _: () = assert!(ROW_MEM_CHART + MEM_CHART_H == ROW_AXIS);
/// The process list runs from its first row to the prompt, and the footer is
/// the last row of the grid.
const _: () = assert!(ROW_PROCS + PROC_ROWS == ROW_PROMPT);
const _: () = assert!(ROW_PROMPT + 1 == ROW_FOOTER);
const _: () = assert!(ROW_FOOTER == GRID_H - 1);
/// The detail block has to fit in the list it displaces.
const _: () = assert!(DETAIL_ROWS < PROC_ROWS);

// ── Headline number geometry ────────────────────────────────────────────────
//
// The two bright numbers are the only things on their rows that change width,
// and their units sit at absolute columns behind them. So they are formatted
// to a fixed width and right-aligned — a percentage that reflows `% cpu` once
// a second is the single most distracting thing this screen could do.

/// CPU percent ends here (width 3: `  7`, ` 24`, `100`).
pub const CPU_VAL_X_END: u16 = 5;
/// `% cpu` starts here, and never moves.
pub const CPU_UNIT_X: u16 = 7;
/// Memory used-GB ends here (width 4: ` 4.2`, `19.8`, ` 128`).
pub const MEM_VAL_X_END: u16 = 6;
/// `GB / <total>` starts here, and never moves.
pub const MEM_UNIT_X: u16 = 8;

/// A headline number must never reach its unit — the whole reason both are
/// fixed-width and fixed-position.
const _: () = assert!(CPU_VAL_X_END < CPU_UNIT_X);
const _: () = assert!(MEM_VAL_X_END < MEM_UNIT_X);

// ── Table columns ───────────────────────────────────────────────────────────

/// One column of the process table at the reference size.
pub struct Field {
    pub header: &'static str,
    pub x: u16,
    pub w: u16,
}

impl Field {
    /// Last column, inclusive.
    pub const fn x_end(&self) -> u16 {
        self.x + self.w - 1
    }
}

/// Process table columns at the reference size. Verified by test to tile
/// without overlap and end exactly on the content edge.
///
/// `Layout` generalises these to the real terminal; the headers are read
/// straight out of here so the two can't disagree about what a column is
/// called.
pub const FIELDS: &[Field] = &[
    Field {
        header: "PROGRAM",
        x: 1,
        w: 24,
    },
    Field {
        header: "PROCS",
        x: 26,
        w: 5,
    },
    Field {
        header: "CPU",
        x: 32,
        w: 10,
    },
    Field {
        header: "MEM",
        x: 43,
        w: 10,
    },
    Field {
        header: "CPU HISTORY",
        x: 55,
        w: 24,
    },
];

/// Index into [`FIELDS`], so render code names a column rather than counting.
pub const F_PROGRAM: usize = 0;
pub const F_PROCS: usize = 1;
pub const F_CPU: usize = 2;
pub const F_MEM: usize = 3;
pub const F_SPARK: usize = 4;

/// The history is the last column and ends exactly on the content edge.
const _: () = assert!(FIELDS[F_SPARK].x_end() == CONTENT_X + CONTENT_W - 1);

// ── Footer ──────────────────────────────────────────────────────────────────

/// Keys advertised in the footer.
///
/// Moving the selection, `p` and `Esc` are left to the `?` overlay: they are
/// conventions, and the row has no space for all of them.
pub const FOOTER_KEYS: &[(&str, &str)] = &[
    ("q", "quit"),
    ("← →", "step"),
    ("[ ]", "incident"),
    ("/", "filter"),
    ("↵", "detail"),
    ("V", "view"),
    ("?", "help"),
];

/// Blank columns between footer key pairs.
pub const FOOTER_GAP: u16 = 3;

/// Right-aligned footer version string.
///
/// Lite is a *mode* of syswatch, not a second binary, so this is the syswatch
/// version rather than a hand-maintained `syswatch-lite 0.1.0`.
pub fn footer_version() -> String {
    format!("syswatch {}", env!("CARGO_PKG_VERSION"))
}

/// Rendered width of the footer key list, in columns.
pub fn footer_keys_width() -> u16 {
    let pairs: u16 = FOOTER_KEYS
        .iter()
        .map(|(k, label)| (k.width() + 1 + label.width()) as u16)
        .sum();
    pairs + FOOTER_GAP * (FOOTER_KEYS.len() as u16 - 1)
}

// ── Adaptive layout ─────────────────────────────────────────────────────────

/// Resolved geometry for the terminal Lite is actually running in.
///
/// The `FIELDS` constants describe the 80×24 reference grid; this generalises
/// them so Lite is a usable mode at any size rather than an 80-column postage
/// stamp in the corner of a wide terminal. The history column absorbs surplus
/// width and the program list surplus height.
///
/// At exactly 80×24 this reproduces `FIELDS` and the row constants
/// character-for-character — locked by `layout_at_reference_size_matches_spec`.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub content_x: u16,
    pub content_w: u16,
    pub x_program: u16,
    pub x_procs: u16,
    pub x_cpu: u16,
    pub x_mem: u16,
    pub x_spark: u16,
    pub w_spark: u16,
    pub row_procs: u16,
    /// Process rows available with no detail block open.
    pub proc_rows: u16,
    pub row_prompt: u16,
    pub row_footer: u16,
}

impl Layout {
    /// Resolve the layout for `area`.
    ///
    /// Saturating throughout, because this is called with sizes that can't
    /// actually render: the key handler needs a layout to clamp scrolling
    /// against, and it runs before the first frame has told anyone how big
    /// the terminal is. A degenerate `Rect` must produce a nonsense layout,
    /// not a panic — `render` is what refuses to draw below the reference
    /// size, and it checks before it gets here.
    pub fn new(area: Rect) -> Self {
        let content_x = area.x + 1;
        let content_w = area.width.saturating_sub(2);
        let x = |field: usize| area.x + FIELDS[field].x;
        let x_spark = x(F_SPARK);

        let row_footer = (area.y + area.height).saturating_sub(1);
        let row_prompt = row_footer.saturating_sub(1);
        let row_procs = area.y + ROW_PROCS;

        Self {
            content_x,
            content_w,
            x_program: x(F_PROGRAM),
            x_procs: x(F_PROCS),
            x_cpu: x(F_CPU),
            x_mem: x(F_MEM),
            x_spark,
            w_spark: (content_x + content_w).saturating_sub(x_spark),
            row_procs,
            proc_rows: row_prompt.saturating_sub(row_procs),
            row_prompt,
            row_footer,
        }
    }

    pub fn content_x_end(&self) -> u16 {
        self.content_x + self.content_w - 1
    }

    /// Process rows available given whether the detail block is open.
    pub fn visible_procs(&self, detail_open: bool) -> u16 {
        if detail_open {
            self.proc_rows.saturating_sub(DETAIL_ROWS)
        } else {
            self.proc_rows
        }
    }
}

/// Temperature at or above which it renders red.
pub const TEMP_WARN_C: f32 = 90.0;
/// Fan RPM at or above which it renders red. A fallback: no platform we
/// collect from reports a reliable maximum RPM, so this is a "screaming"
/// threshold rather than a percentage of spec.
pub const FAN_WARN_RPM: u32 = 4500;

// ── Reading the snapshot ────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure {
    None,
    Warning,
    Critical,
}

impl Pressure {
    pub fn label(self) -> &'static str {
        match self {
            Pressure::None => "none",
            Pressure::Warning => "warning",
            Pressure::Critical => "critical",
        }
    }
}

/// Memory pressure state for the memory label.
///
/// Three sources, best first. Linux has PSI — the kernel's own account of time
/// spent stalled on memory. macOS has `kern.memorystatus_vm_pressure_level`,
/// the same authority in three-state form. Only when neither is readable do we
/// infer from swap and headroom.
///
/// The inference is the weak one on purpose, and must never outrank a kernel
/// that is willing to answer: macOS holds memory full and keeps a swap file as
/// its *normal* operating state, so "swapping at all, with little available"
/// describes a healthy Mac as readily as a struggling one. Firing red on that
/// is how a user learns to disbelieve red.
pub fn mem_pressure(snap: &Snapshot) -> Pressure {
    if let Some(psi) = snap.pressure {
        return if psi.mem_full >= 10.0 {
            Pressure::Critical
        } else if psi.mem_some >= 10.0 {
            Pressure::Warning
        } else {
            Pressure::None
        };
    }
    if let Some(level) = snap.mem.pressure_level {
        return match level {
            crate::collect::MemPressureLevel::Critical => Pressure::Critical,
            crate::collect::MemPressureLevel::Warning => Pressure::Warning,
            crate::collect::MemPressureLevel::Normal => Pressure::None,
        };
    }
    let total = snap.mem.total_bytes;
    if total == 0 {
        return Pressure::None;
    }
    let headroom = snap.mem.available_bytes as f64 / total as f64;
    let swapping = snap.mem.swap_used_bytes > 0;
    if swapping && headroom < 0.10 {
        Pressure::Critical
    } else if swapping || headroom < 0.20 {
        Pressure::Warning
    } else {
        Pressure::None
    }
}

/// Fastest fan currently spinning. One number for a machine that may have
/// several — the question Lite answers is "are the fans screaming?", not
/// "which fan".
pub fn fan_rpm(snap: &Snapshot) -> Option<u32> {
    snap.power
        .fans
        .iter()
        .map(|f| f.rpm)
        .max()
        .filter(|r| *r > 0)
}

pub fn power_w(snap: &Snapshot) -> Option<f32> {
    snap.power.system_power_w.filter(|w| *w > 0.0)
}

pub fn disk_rate(snap: &Snapshot) -> f64 {
    snap.disk_io.read_rate + snap.disk_io.write_rate
}

/// One row of the table: a program, or the CPU no listed process accounts for.
#[derive(Debug, Clone, Default)]
pub struct LiteProc {
    pub name: String,
    pub user: String,
    pub cpu_pct: f32,
    pub mem: u64,
    /// Process ids, busiest first. Empty for the unaccounted row.
    pub pids: Vec<u32>,
    /// Stands in for the history on the unaccounted row.
    pub note: Option<String>,
}

/// Programs by CPU, descending. Lite has exactly one sort order — the full
/// tool's sort keys are among the things Lite cuts.
pub fn collect_procs(snap: &Snapshot) -> Vec<LiteProc> {
    let mut rows: Vec<LiteProc> = programs::group(&snap.procs)
        .into_iter()
        .map(|g| LiteProc {
            user: g.user.unwrap_or_else(|| "several".into()),
            name: g.name,
            cpu_pct: g.cpu_pct,
            mem: g.mem,
            pids: g.pids,
            note: None,
        })
        .collect();
    if let Some(u) = programs::unlisted(snap) {
        let at = rows.partition_point(|r| r.cpu_pct > u.cpu_pct);
        rows.insert(
            at,
            LiteProc {
                name: u.label.into(),
                cpu_pct: u.cpu_pct,
                note: Some(u.detail),
                ..Default::default()
            },
        );
    }
    rows
}

/// Incremental match against program name **or** user, case-insensitive.
pub fn filter_procs(procs: Vec<LiteProc>, query: &str) -> Vec<LiteProc> {
    if query.is_empty() {
        return procs;
    }
    let q = query.to_lowercase();
    procs
        .into_iter()
        .filter(|p| p.name.to_lowercase().contains(&q) || p.user.to_lowercase().contains(&q))
        .collect()
}

// ── Formatters ──────────────────────────────────────────────────────────────

/// CPU percent for the headline number: integer, width 3.
pub fn fmt_cpu_pct(v: f32) -> String {
    format!("{:>3}", v.clamp(0.0, 999.0).round() as u32)
}

/// Memory used for the headline number: width 4 in every regime —
/// `< 10 GB` → ` X.X`, `< 100 GB` → `XX.X`, `>= 100 GB` → ` XXX`.
pub fn fmt_mem_gb(bytes: u64) -> String {
    let gb = bytes as f64 / 1_073_741_824.0;
    if gb >= 100.0 {
        format!("{:>4}", gb.round() as u64)
    } else {
        format!("{:>4.1}", gb)
    }
}

/// Total memory for the `GB / <total>` unit — a rounded integer.
pub fn fmt_total_gb(bytes: u64) -> String {
    format!("{}", (bytes as f64 / 1_073_741_824.0).round() as u64)
}

/// Unavailable vitals render as `--` rather than vanishing: the field keeps
/// its column, so nothing else on the row moves.
pub const UNAVAILABLE: &str = "--";

pub fn fmt_temp(c: Option<f32>) -> String {
    match c {
        Some(c) => format!("{}°C", c.round() as i32),
        None => UNAVAILABLE.into(),
    }
}

pub fn fmt_fan(rpm: Option<u32>) -> String {
    match rpm {
        Some(r) => format!("{}rpm", r),
        None => UNAVAILABLE.into(),
    }
}

pub fn fmt_power(w: Option<f32>) -> String {
    match w {
        Some(w) => format!("{}W", w.round() as u32),
        None => UNAVAILABLE.into(),
    }
}

/// Byte rates on the vitals line and in the detail block.
///
/// **Never wider than 8 columns.** The vitals row is absolute-positioned and
/// the verdict is right-aligned against it, so a rate that renders one column
/// wider than budgeted doesn't wrap — it collides with `memory pressure
/// critical`. Promotion happens at 1000 rather than 1024 so no value can ever
/// round up into a fourth digit (`1024 MB/s` was exactly the 9-column case
/// that overflowed). Units run to PB/s so the contract holds for every input
/// rather than only for plausible ones — the top tier is where a width bound
/// silently stops being true.
pub fn fmt_rate(bytes_per_sec: f64) -> String {
    const UNITS: [&str; 6] = ["B/s", "KB/s", "MB/s", "GB/s", "TB/s", "PB/s"];
    let mut v = bytes_per_sec.max(0.0);
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 || v >= 10.0 {
        format!("{:.0} {}", v, UNITS[u])
    } else {
        format!("{:.1} {}", v, UNITS[u])
    }
}

/// Byte sizes in the table and detail block.
pub fn fmt_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{} {}", b, UNITS[0])
    } else if v >= 100.0 {
        format!("{:.0} {}", v, UNITS[u])
    } else {
        format!("{:.1} {}", v, UNITS[u])
    }
}

/// Clamp to `w` display columns, dropping from the end.
pub fn truncate_end(s: &str, w: u16) -> String {
    let w = w as usize;
    if s.width() <= w {
        return s.to_string();
    }
    if w == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let cw = ch.to_string().width();
        if used + cw > w.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

// ── Drawing primitives ──────────────────────────────────────────────────────

/// Write `s` at `(x, y)`, clipped so it cannot spill past `clip_x_end`.
fn put(f: &mut Frame, x: u16, y: u16, s: &str, style: Style, clip_x_end: u16) {
    if x > clip_x_end {
        return;
    }
    let max = (clip_x_end - x + 1) as usize;
    f.buffer_mut().set_stringn(x, y, s, max, style);
}

/// Draw right-aligned so the string *ends* on `x_end`.
fn put_right(f: &mut Frame, x_end: u16, y: u16, s: &str, style: Style) {
    let w = s.width() as u16;
    let x = x_end.saturating_sub(w.saturating_sub(1));
    put(f, x, y, s, style, x_end);
}

/// Paint the theme's background across the whole view.
///
/// Lite draws straight to cells rather than rendering ratatui widgets, so
/// without this only the cells it actually touches carry a background — and
/// the chart renderers set one per glyph. On any terminal whose own background
/// differs from the theme's, that showed up as a dark fringe hugging the top
/// edge of every bar (the unfilled half of a partial block glyph) and as chart
/// bands in a visibly different shade from the rest of the screen.
///
/// A no-op under the `terminal` theme, where `p::bg()` is `Color::Reset` —
/// which is exactly what an untouched cell already holds, so the theme that
/// promises to pin no colors still pins none.
fn fill_bg(f: &mut Frame, area: Rect) {
    let bg = p::bg();
    for y in area.y..area.y.saturating_add(area.height) {
        for x in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = f.buffer_mut().cell_mut((x, y)) {
                cell.set_bg(bg);
            }
        }
    }
}

/// Tint a full-width row for the selection.
fn tint_row(f: &mut Frame, l: &Layout, y: u16, bg: Color) {
    for x in l.content_x..=l.content_x_end() {
        if let Some(cell) = f.buffer_mut().cell_mut((x, y)) {
            cell.set_bg(bg);
        }
    }
}

// ── Render ──────────────────────────────────────────────────────────────────

pub fn render(f: &mut Frame, app: &App, snap: &Snapshot) {
    let area = f.area();
    // Before anything else: every later writer either sets its own background
    // or deliberately leaves one alone (the selection tint), so this has to be
    // the floor rather than a later pass.
    fill_bg(f, area);
    if area.width < GRID_W || area.height < GRID_H {
        render_too_small(f, area);
        return;
    }

    let l = Layout::new(area);
    let paused = app.paused;

    let all = collect_procs(snap);
    let total = all.len();
    let procs = filter_procs(all, &app.lite.filter_text);
    let matched = procs.len();

    render_header(f, &l, snap, app);
    render_charts(f, &l, snap, app, paused);
    render_axis(f, &l, app);
    render_vitals(f, &l, snap, app);
    render_table(f, &l, app, snap, &procs, paused);

    if app.lite.filter_input {
        render_prompt(f, &l, app, matched, total);
    }
    render_footer(f, &l);
}

fn render_too_small(f: &mut Frame, area: Rect) {
    let msg = format!(
        "syswatch lite needs {}×{} — this terminal is {}×{}",
        GRID_W, GRID_H, area.width, area.height
    );
    let style = Style::default().fg(p::status_warn());
    let y = area.y + area.height / 2;
    let x = area.x + area.width.saturating_sub(msg.width() as u16) / 2;
    put(f, x, y, &msg, style, area.x + area.width.saturating_sub(1));
}

fn chart(f: &mut Frame, app: &App, area: Rect, samples: &[f32], color: Color) {
    graph::render(f, area, samples, app.graph_style, color, app.graph_opts());
}

/// Row 0 — name, host, uptime, and which moment is on screen.
fn render_header(f: &mut Frame, l: &Layout, snap: &Snapshot, app: &App) {
    let y = l.row_procs - ROW_PROCS + ROW_HEADER;
    let end = l.content_x_end();

    let mut x = l.content_x;
    let name = "syswatch";
    put(
        f,
        x,
        y,
        name,
        Style::default()
            .fg(p::text_primary())
            .add_modifier(Modifier::BOLD),
        end,
    );
    x += name.width() as u16;

    let host = format!("  {}", snap.host.hostname);
    put(f, x, y, &host, Style::default().fg(p::status_info()), end);
    x += host.width() as u16;

    let bold = |c| Style::default().fg(c).add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(p::text_muted());
    let mut right: Vec<(String, Style)> = Vec::new();
    if app.recorder.is_some() {
        right.push(("REC".into(), bold(p::status_error())));
    }
    if app.live_state() == crate::app::LiveState::Stalled {
        right.push(("◆ STALLED".into(), bold(p::status_error())));
    } else if app.paused {
        right.push(("◆ PAUSED".into(), bold(p::status_warn())));
    }
    if let Some(m) = moment(app, snap) {
        right.push((m, bold(p::text_primary())));
        right.push(("End newest".into(), dim));
    }
    if right.is_empty() || l.content_w >= 100 {
        right.push((format!("load {:.2}", snap.cpu.load_1), dim));
    }
    let w: usize = right.iter().map(|(s, _)| s.width() + 2).sum::<usize>() - 2;
    let start = (end + 1).saturating_sub(w as u16).max(x + 2);
    let mut rx = start;
    for (s, style) in &right {
        put(f, rx, y, s, *style, end);
        rx += s.width() as u16 + 2;
    }

    let up = format!(" · up {}", fmt_uptime(snap.host.uptime_secs));
    if x + (up.width() as u16) < start {
        put(f, x, y, &up, dim, end);
    }
}

fn fmt_uptime(secs: u64) -> String {
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3600;
    let m = (secs % 3600) / 60;
    if d > 0 {
        format!("{}d {:02}:{:02}", d, h, m)
    } else {
        format!("{:02}:{:02}", h, m)
    }
}

/// Rows 2–8 — two charts sharing one time axis.
fn render_charts(f: &mut Frame, l: &Layout, snap: &Snapshot, app: &App, paused: bool) {
    let top = l.row_procs - ROW_PROCS;
    let end = l.content_x_end();
    let hot = app
        .displayed_findings()
        .iter()
        .any(|i| i.rule == "heat" && i.severity >= Severity::Warn);

    let cpu_color = if paused {
        p::separator()
    } else if hot {
        p::status_error()
    } else {
        p::rx_rate()
    };
    // The memory series uses status_info, not tx_rate: tx_rate is the natural
    // "second series" slot and is what NetWatch Lite uses for upload, but
    // syswatch's themes define it as magenta rather than the designed cyan.
    let mem_color = if paused {
        p::separator()
    } else {
        p::status_info()
    };

    let dim = Style::default().fg(p::text_muted());
    let bright = Style::default()
        .fg(p::text_primary())
        .add_modifier(Modifier::BOLD);

    // ── CPU ──
    let y = top + ROW_CPU_LABEL;
    put(
        f,
        l.content_x,
        y,
        "◵",
        Style::default().fg(cpu_color).add_modifier(Modifier::BOLD),
        end,
    );
    put_right(
        f,
        l.content_x + CPU_VAL_X_END - CONTENT_X,
        y,
        &fmt_cpu_pct(snap.cpu.usage_pct),
        bright,
    );
    put(
        f,
        l.content_x + CPU_UNIT_X - CONTENT_X,
        y,
        "% cpu",
        dim,
        end,
    );

    let cpu_hist: Vec<f32> = app
        .history
        .cpu
        .iter()
        .map(|v| (*v / 100.0).clamp(0.0, 1.0))
        .collect();
    let (peak, avg) = peak_avg(app, &app.history.cpu, l.content_w);
    let cores = if snap.host.cpu_cores > 0 {
        snap.host.cpu_cores as usize
    } else {
        snap.cpu.per_core.len()
    };
    put_right(
        f,
        end,
        y,
        &format!("peak {}  avg {}  {} cores", peak, avg, cores),
        dim,
    );
    chart(
        f,
        app,
        Rect::new(l.content_x, top + ROW_CPU_CHART, l.content_w, CPU_CHART_H),
        &cpu_hist,
        cpu_color,
    );

    // ── Memory ──
    let y = top + ROW_MEM_LABEL;
    put(
        f,
        l.content_x,
        y,
        "▤",
        Style::default().fg(mem_color).add_modifier(Modifier::BOLD),
        end,
    );
    put_right(
        f,
        l.content_x + MEM_VAL_X_END - CONTENT_X,
        y,
        &fmt_mem_gb(snap.mem.used_bytes),
        bright,
    );
    put(
        f,
        l.content_x + MEM_UNIT_X - CONTENT_X,
        y,
        &format!("GB / {}", fmt_total_gb(snap.mem.total_bytes)),
        dim,
        end,
    );
    put_right(
        f,
        end,
        y,
        &format!(
            "swap {}  pressure {}",
            fmt_bytes(snap.mem.swap_used_bytes),
            mem_pressure(snap).label()
        ),
        dim,
    );

    let mem_hist: Vec<f32> = app.history.mem.iter().map(|v| v.clamp(0.0, 1.0)).collect();
    chart(
        f,
        app,
        Rect::new(l.content_x, top + ROW_MEM_CHART, l.content_w, MEM_CHART_H),
        &mem_hist,
        mem_color,
    );
}

/// Peak and average of the samples a chart `width` wide shows, as rounded
/// percentages.
fn peak_avg(app: &App, ring: &crate::collect::Ring<f32>, width: u16) -> (u32, u32) {
    let all = ring.to_vec();
    let slice = app.window(all.len(), width).slice(&all);
    if slice.is_empty() {
        return (0, 0);
    }
    let peak = slice.iter().copied().fold(0.0f32, f32::max);
    let avg = slice.iter().copied().sum::<f32>() / slice.len() as f32;
    (peak.round() as u32, avg.round() as u32)
}

/// Row 9 — the time axis both charts share.
fn render_axis(f: &mut Frame, l: &Layout, app: &App) {
    let y = l.row_procs - ROW_PROCS + ROW_AXIS;
    let rule: String = "─".repeat(l.content_w as usize);
    let style = Style::default().fg(p::separator());
    put(f, l.content_x, y, &rule, style, l.content_x_end());
    let len = app.history.cpu.len();
    let win = app.window(len, l.content_w);
    kit::clock_axis(f, app, Rect::new(l.content_x, y, l.content_w, 1), &win, len);
}

/// Row 10 — what is going on, then the readings that have no chart.
fn render_vitals(f: &mut Frame, l: &Layout, snap: &Snapshot, app: &App) {
    let y = l.row_procs - ROW_PROCS + ROW_VITALS;
    let style = |bad| {
        Style::default().fg(if bad {
            p::status_error()
        } else {
            p::text_primary()
        })
    };
    // A sensor this machine doesn't have takes no room.
    let mut readings: Vec<(String, Style)> = Vec::new();
    if let Some(c) = snap.hottest_sensor().map(|z| z.temp_c) {
        readings.push((fmt_temp(Some(c)), style(c >= TEMP_WARN_C)));
    }
    if let Some(r) = fan_rpm(snap) {
        readings.push((fmt_fan(Some(r)), style(r >= FAN_WARN_RPM)));
    }
    if let Some(w) = power_w(snap) {
        readings.push((fmt_power(Some(w)), style(false)));
    }
    if l.content_w >= 100 {
        readings.push((format!("disk {}", fmt_rate(disk_rate(snap))), style(false)));
    }
    let w: u16 = readings.iter().map(|(s, _)| s.width() as u16 + 3).sum();
    let mut x = (l.content_x + l.content_w).saturating_sub(w);
    let line = Rect::new(l.content_x, y, x.saturating_sub(l.content_x), 1);
    for (s, style) in &readings {
        put(f, x + 3, y, s, *style, l.content_x_end());
        x += s.width() as u16 + 3;
    }
    crate::ui::chrome::status_line(f, line, app, snap);
}

/// Rows 12–21 — the program table, and the detail block when open.
fn render_table(
    f: &mut Frame,
    l: &Layout,
    app: &App,
    snap: &Snapshot,
    procs: &[LiteProc],
    paused: bool,
) {
    let top = l.row_procs - ROW_PROCS;
    let end = l.content_x_end();
    let dim = Style::default().fg(p::text_muted());

    // Header row, at the same positions as the data.
    let head_y = top + ROW_TABLE_HEAD;
    let xs = [l.x_program, l.x_procs, l.x_cpu, l.x_mem, l.x_spark];
    for (i, (field, x)) in FIELDS.iter().zip(xs).enumerate() {
        let text = if i == F_PROGRAM || i == F_SPARK {
            field.header.to_string()
        } else {
            format!("{:>w$}", field.header, w = field.w as usize)
        };
        put(f, x, head_y, &text, dim, end);
    }

    let rule: String = "─".repeat(l.content_w as usize);
    put(
        f,
        l.content_x,
        top + ROW_RULE,
        &rule,
        Style::default().fg(p::separator()),
        end,
    );

    let detail_open = app.lite.detail_open && !procs.is_empty();
    let visible = l.visible_procs(detail_open) as usize;
    let offset = app.lite.offset;
    // Filtering shows matches only, with no selection tint — the question
    // being asked is "which of these exist", not "which one is selected".
    let selected = if app.lite.filter_input {
        None
    } else {
        Some(app.lite.selected)
    };

    let cpu_color = if paused { p::separator() } else { p::rx_rate() };
    let mem_color = if paused {
        p::separator()
    } else {
        p::status_info()
    };

    let win = app.session_window(l.w_spark);
    let on_screen = procs.iter().skip(offset).take(visible);
    let names: crate::collect::QuickSet<&str> =
        on_screen.clone().map(|r| r.name.as_str()).collect();
    let series =
        app.history
            .proc_series(&win, |t| names.get(t.name.as_str()).copied(), |t| t.cpu_pct);
    let scale = kit::top_of(on_screen.filter_map(|r| series.get(r.name.as_str())), 100.0);
    let w = |field: usize| FIELDS[field].w as usize;

    for (i, proc) in procs.iter().skip(offset).take(visible).enumerate() {
        let idx = offset + i;
        let y = l.row_procs + i as u16;
        let is_sel = selected == Some(idx);
        if is_sel {
            tint_row(f, l, y, p::selection_bg());
        }

        // Yellow above one tenth of a core — the one use of attention color in
        // the table. Not red: a busy program is not a broken machine.
        let cpu_style = Style::default().fg(if paused {
            p::separator()
        } else if proc.cpu_pct > 10.0 {
            p::status_warn()
        } else {
            cpu_color
        });
        let cpu = match proc.cpu_pct {
            v if v < 0.05 => String::new(),
            v => format!("{v:.1}%"),
        };
        put(
            f,
            l.x_cpu,
            y,
            &format!("{:>w$}", cpu, w = w(F_CPU)),
            cpu_style,
            end,
        );
        if let Some(note) = &proc.note {
            put(f, l.x_program, y, &proc.name, dim, l.x_cpu + 2);
            put(f, l.x_mem + 2, y, note, dim, end);
            continue;
        }
        put(
            f,
            l.x_program,
            y,
            &truncate_end(&proc.name, FIELDS[F_PROGRAM].w),
            Style::default().fg(p::text_primary()),
            end,
        );
        let count = proc.pids.len().to_string();
        put(
            f,
            l.x_procs,
            y,
            &format!("{:>w$}", count, w = w(F_PROCS)),
            dim,
            end,
        );
        put(
            f,
            l.x_mem,
            y,
            &format!("{:>w$}", fmt_bytes(proc.mem), w = w(F_MEM)),
            Style::default().fg(mem_color),
            end,
        );
        kit::spark(
            f,
            app,
            Rect::new(l.x_spark, y, l.w_spark, 1),
            series.get(proc.name.as_str()),
            &win,
            scale,
            if is_sel { cpu_color } else { p::separator() },
        );
    }

    if detail_open {
        if let Some(proc) = procs.get(app.lite.selected) {
            let rendered = procs.len().saturating_sub(offset).min(visible) as u16;
            let y = l.row_procs + rendered;
            render_detail(f, l, snap, proc, y);
        }
    }
}

/// The three-row expansion under the list. Progressive disclosure: this is
/// what replaces the full TUI's entire Procs tab.
fn render_detail(f: &mut Frame, l: &Layout, snap: &Snapshot, row: &LiteProc, y: u16) {
    let end = l.content_x_end();
    let dim = Style::default().fg(p::text_muted());
    put(
        f,
        l.content_x + 2,
        y,
        "└─",
        Style::default().fg(p::separator()),
        end,
    );

    // The busiest of its processes speaks for the program.
    let tick = |pid: &u32| snap.procs.iter().find(|t| t.pid == *pid);
    let lines = match row.pids.first().and_then(tick) {
        None => vec![
            format!("{:.1} cores went to {}", row.cpu_pct / 100.0, row.name),
            "The process list is read every few seconds; these came and".into(),
            "went in between.".into(),
        ],
        Some(t) => {
            let first = match row.pids.len() {
                1 => format!("pid {}   ppid {}   state {}", t.pid, t.ppid, t.state),
                n => format!("{n} processes, busiest pid {}   state {}", t.pid, t.state),
            };
            let threads = t
                .threads
                .map(|n| format!("{n} threads"))
                .unwrap_or_else(|| "threads --".into());
            vec![
                format!("{first}   user {}", row.user),
                format!(
                    "rss {}   virt {}   read {}   write {}",
                    fmt_bytes(t.mem_rss),
                    fmt_bytes(t.mem_virt),
                    fmt_rate(t.io_read_rate),
                    fmt_rate(t.io_write_rate),
                ),
                format!(
                    "started {}   cpu {:.1}%   {threads}",
                    fmt_started(t.start_time),
                    t.cpu_pct,
                ),
            ]
        }
    };
    for (i, line) in lines.iter().enumerate() {
        put(f, l.content_x + 5, y + i as u16, line, dim, end);
    }
}

fn fmt_started(t: Option<std::time::SystemTime>) -> String {
    match t {
        Some(t) => {
            let dt: chrono::DateTime<chrono::Local> = t.into();
            dt.format("%H:%M").to_string()
        }
        None => UNAVAILABLE.into(),
    }
}

/// Row 22 — the filter prompt, only while typing.
fn render_prompt(f: &mut Frame, l: &Layout, app: &App, matched: usize, total: usize) {
    let y = l.row_prompt;
    let end = l.content_x_end();
    put(
        f,
        l.content_x,
        y,
        "/",
        Style::default()
            .fg(p::status_warn())
            .add_modifier(Modifier::BOLD),
        end,
    );
    let text = &app.lite.filter_text;
    let x = l.content_x + 2;
    put(f, x, y, text, Style::default().fg(p::text_primary()), end);
    put(
        f,
        x + text.width() as u16,
        y,
        "█",
        Style::default().fg(p::text_primary()),
        end,
    );
    put(
        f,
        x + text.width() as u16 + 3,
        y,
        &format!("{} of {} match", matched, total),
        Style::default().fg(p::text_muted()),
        end,
    );
}

/// Row 23 — the entire key surface.
fn render_footer(f: &mut Frame, l: &Layout) {
    let y = l.row_footer;
    let end = l.content_x_end();
    let mut x = l.content_x;
    for (i, (key, label)) in FOOTER_KEYS.iter().enumerate() {
        if i > 0 {
            x += FOOTER_GAP;
        }
        put(
            f,
            x,
            y,
            key,
            Style::default()
                .fg(p::key_hint())
                .add_modifier(Modifier::BOLD),
            end,
        );
        x += key.width() as u16;
        let label = format!(" {}", label);
        put(f, x, y, &label, Style::default().fg(p::text_muted()), end);
        x += label.width() as u16;
    }
    // The keys are the point of the row; the version is a courtesy. On a
    // terminal too narrow for both, the version is what goes.
    let version = footer_version();
    if footer_keys_width() + 1 + version.width() as u16 <= l.content_w {
        put_right(f, end, y, &version, Style::default().fg(p::separator()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference() -> Rect {
        Rect::new(0, 0, GRID_W, GRID_H)
    }

    #[test]
    fn fields_tile_without_overlap_and_end_on_the_content_edge() {
        let mut prev_end = CONTENT_X - 1;
        for f in FIELDS {
            assert!(
                f.x > prev_end,
                "field {} starts at {} but the previous field ended at {}",
                f.header,
                f.x,
                prev_end
            );
            prev_end = f.x_end();
        }
        assert_eq!(
            prev_end,
            CONTENT_X + CONTENT_W - 1,
            "the last field must end exactly on the content edge"
        );
    }

    #[test]
    fn layout_at_reference_size_matches_spec() {
        let l = Layout::new(reference());
        assert_eq!(l.content_x, CONTENT_X);
        assert_eq!(l.content_w, CONTENT_W);
        assert_eq!(l.row_procs, ROW_PROCS);
        assert_eq!(l.proc_rows, PROC_ROWS);
        assert_eq!(l.row_prompt, ROW_PROMPT);
        assert_eq!(l.row_footer, ROW_FOOTER);
        assert_eq!(l.visible_procs(true), PROC_ROWS - DETAIL_ROWS);
    }

    #[test]
    fn layout_columns_match_the_fields_table() {
        let l = Layout::new(reference());
        let xs = [l.x_program, l.x_procs, l.x_cpu, l.x_mem, l.x_spark];
        for (f, x) in FIELDS.iter().zip(xs.iter()) {
            assert_eq!(f.x, *x, "field {} moved", f.header);
        }
    }

    #[test]
    fn rates_never_exceed_their_column_budget() {
        // Every magnitude, including the 1023/1024 rounding boundaries that
        // are exactly where a fourth digit sneaks in.
        let mut v = 0.0f64;
        while v < 1.0e15 {
            let s = fmt_rate(v);
            assert!(
                s.width() <= 8,
                "fmt_rate({}) = {:?} is {} columns",
                v,
                s,
                s.width()
            );
            v = if v == 0.0 { 1.0 } else { v * 1.37 };
        }
        for boundary in [1023.0, 1024.0, 1_048_575.0, 1_048_576.0, 1_073_741_824.0] {
            let s = fmt_rate(boundary);
            assert!(s.width() <= 8, "fmt_rate({}) = {:?}", boundary, s);
        }
        assert!(fmt_rate(1024.0 * 1_048_576.0).ends_with("GB/s"));
    }

    #[test]
    fn headline_numbers_never_reach_their_units() {
        // The whole point of the fixed widths: no value can push the unit.
        for pct in [0.0f32, 7.4, 24.0, 99.6, 100.0] {
            let s = fmt_cpu_pct(pct);
            assert_eq!(s.width(), 3, "cpu {} rendered as {:?}", pct, s);
        }
        for gb in [0.5f64, 4.2, 19.8, 99.9, 128.0, 512.0] {
            let s = fmt_mem_gb((gb * 1_073_741_824.0) as u64);
            assert_eq!(s.width(), 4, "mem {} rendered as {:?}", gb, s);
        }
    }

    /// Lite must sit on the theme's background, not the terminal's — otherwise
    /// the per-glyph backgrounds the chart renderers set show up as a fringe
    /// against whatever the terminal happens to use.
    ///
    /// Under the `terminal` theme the opposite must hold: `p::bg()` is
    /// `Color::Reset` there, and a theme whose entire contract is pinning no
    /// colors must not start painting one now.
    #[test]
    fn the_background_is_filled_by_the_theme_and_reset_under_terminal() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        // The active theme is process-global; take the same turn-taking lock
        // the theme module's own mutating tests use.
        let _guard = crate::ui::theme::exclusive_theme();

        let fill = |theme: &str| {
            crate::ui::theme::set_by_name(theme);
            let mut term = Terminal::new(TestBackend::new(GRID_W, GRID_H)).unwrap();
            term.draw(|f| {
                let a = f.area();
                fill_bg(f, a);
            })
            .unwrap();
            let buf = term.backend().buffer().clone();
            // A corner no other renderer writes to.
            buf[(GRID_W - 1, GRID_H - 1)].bg
        };

        assert_eq!(fill("dark"), crate::ui::theme::by_name("dark").bg);
        assert_ne!(
            fill("dark"),
            Color::Reset,
            "the dark theme really does pin a background, so this test can fail"
        );
        assert_eq!(fill("terminal"), Color::Reset);

        crate::ui::theme::set_by_name("dark");
    }

    #[test]
    fn filter_matches_name_or_user() {
        let mk = |name: &str, user: &str| LiteProc {
            name: name.into(),
            user: user.into(),
            ..Default::default()
        };
        let procs = vec![
            mk("firefox", "jules"),
            mk("Code Helper", "jules"),
            mk("kernel_task", "root"),
        ];
        assert_eq!(filter_procs(procs.clone(), "helper").len(), 1);
        assert_eq!(filter_procs(procs.clone(), "root").len(), 1);
        assert_eq!(filter_procs(procs.clone(), "").len(), 3);
        assert_eq!(filter_procs(procs, "ZZZ").len(), 0);
    }

    #[test]
    fn pressure_falls_back_when_psi_is_absent() {
        let mut snap = Snapshot::default();
        snap.mem.total_bytes = 32 * 1_073_741_824;
        snap.mem.available_bytes = 16 * 1_073_741_824;
        assert_eq!(mem_pressure(&snap), Pressure::None);

        snap.mem.swap_used_bytes = 1_073_741_824;
        assert_eq!(mem_pressure(&snap), Pressure::Warning);

        snap.mem.available_bytes = 1_073_741_824; // ~3% headroom
        assert_eq!(mem_pressure(&snap), Pressure::Critical);
    }

    #[test]
    fn psi_wins_over_the_fallback_when_present() {
        let mut snap = Snapshot::default();
        snap.mem.total_bytes = 32 * 1_073_741_824;
        snap.mem.available_bytes = 16 * 1_073_741_824;
        snap.mem.swap_used_bytes = 1_073_741_824; // would say Warning
        snap.pressure = Some(crate::collect::PressureTick {
            mem_full: 25.0,
            ..Default::default()
        });
        assert_eq!(mem_pressure(&snap), Pressure::Critical);
    }

    /// The shape of an ordinary, healthy Mac: memory held full, a multi-GB
    /// swap file, and a kernel calmly reporting "warning". The swap/headroom
    /// inference calls this Critical and lights the header red; the kernel
    /// must be believed over it, or red stops meaning anything.
    #[test]
    fn the_kernel_level_outranks_the_swap_inference() {
        use crate::collect::MemPressureLevel;

        let mut snap = Snapshot::default();
        snap.mem.total_bytes = 18 * 1_073_741_824;
        snap.mem.available_bytes = 1_073_741_824; // ~6% headroom
        snap.mem.swap_used_bytes = 6 * 1_073_741_824;
        assert_eq!(
            mem_pressure(&snap),
            Pressure::Critical,
            "precondition: the inference alone would fire"
        );

        snap.mem.pressure_level = Some(MemPressureLevel::Warning);
        assert_eq!(mem_pressure(&snap), Pressure::Warning);

        snap.mem.pressure_level = Some(MemPressureLevel::Normal);
        assert_eq!(mem_pressure(&snap), Pressure::None);

        // And it still fires when the kernel genuinely says so.
        snap.mem.pressure_level = Some(MemPressureLevel::Critical);
        assert_eq!(mem_pressure(&snap), Pressure::Critical);
    }

    /// PSI outranks the macOS level too — not that one machine has both, but
    /// the precedence must be total rather than incidental.
    #[test]
    fn psi_outranks_the_kernel_level() {
        let mut snap = Snapshot::default();
        snap.mem.total_bytes = 32 * 1_073_741_824;
        snap.mem.pressure_level = Some(crate::collect::MemPressureLevel::Critical);
        snap.pressure = Some(crate::collect::PressureTick::default());
        assert_eq!(mem_pressure(&snap), Pressure::None);
    }

    #[test]
    fn truncation_is_display_width_aware() {
        assert_eq!(truncate_end("firefox", 15), "firefox");
        assert_eq!(truncate_end("com.apple.WebKit.WebContent", 10).width(), 10);
        // CJK names are two columns per character, so a naive char count
        // would overflow the field by half its width.
        let cjk = "网络监视器进程";
        assert!(truncate_end(cjk, 8).width() <= 8);
    }

    #[test]
    fn a_wide_terminal_gives_the_surplus_to_the_history() {
        let l = Layout::new(Rect::new(0, 0, 160, 40));
        assert_eq!(l.x_spark + l.w_spark - 1, l.content_x_end());
        assert!(l.w_spark > FIELDS[F_SPARK].w);
        assert!(l.proc_rows > PROC_ROWS);
    }

    #[test]
    fn footer_keys_fit_the_reference_size() {
        assert!(footer_keys_width() <= CONTENT_W);
    }

    #[test]
    fn programs_sort_by_cpu_descending() {
        let t = |pid, name: &str, cpu_pct| crate::collect::ProcTick {
            pid,
            name: name.into(),
            cpu_pct,
            ..Default::default()
        };
        let snap = Snapshot {
            procs: vec![t(1, "quiet", 0.4), t(2, "busy", 20.0), t(3, "busy", 22.0)].into(),
            ..Default::default()
        };
        let rows = collect_procs(&snap);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].name.as_str(), rows[0].cpu_pct), ("busy", 42.0));
    }
}
