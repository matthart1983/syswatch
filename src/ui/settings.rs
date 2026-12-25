//! Settings popup. Shape mirrors netwatch's `ui::settings`: a centered
//! modal listing rows of label/value, ↑↓ to move, ←→ to change a choice,
//! Enter to edit a number, S to save to disk, Esc to close. Changes apply at
//! once; the title says whether they are on disk too.
//!
//! All mutation flows through `apply_edit` so the row→config mapping
//! lives in one place and stays unit-testable.

use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear},
    Frame,
};
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::config::{SyswatchConfig, MAX_TICK_MS, MIN_TICK_MS};
use crate::ui::mouse::Hit;
use crate::ui::theme;
use crate::ui::{kit, palette as p};

/// Tab-name strings accepted by `default_tab`. Kept in sync with
/// `app::TabId::from_str_loose`. Order = cycle order in the popup.
pub const TAB_NAMES: &[&str] = &[
    "overview", "cpu", "memory", "disks", "procs", "gpu", "power", "services", "net", "timeline",
    "insights",
];

pub mod cursor {
    pub const THEME: usize = 0;
    pub const GRAPH_STYLE: usize = 1;
    pub const GRAPH_FADE: usize = 2;
    pub const DEFAULT_TAB: usize = 3;
    pub const MOUSE: usize = 4;
    pub const TICK_MS: usize = 5;
}

pub const ROWS: usize = 6;

/// Whether the row at `idx` is enum-cycled (←→) vs free-text (Enter).
pub fn is_enum_row(idx: usize) -> bool {
    matches!(
        idx,
        cursor::THEME
            | cursor::GRAPH_STYLE
            | cursor::GRAPH_FADE
            | cursor::DEFAULT_TAB
            | cursor::MOUSE
    )
}

/// Label and value of each row, in cursor order.
fn build_rows(cfg: &SyswatchConfig) -> [(&'static str, String); ROWS] {
    let on = |b: bool| if b { "on" } else { "off" }.to_string();
    [
        ("Theme", cfg.theme.clone()),
        ("Graph style", cfg.graph_style.clone()),
        ("Graph fade", on(cfg.graph_fade)),
        ("Opens on", cfg.default_tab.clone()),
        ("Mouse", on(cfg.mouse)),
        ("Sample every", format!("{} ms", cfg.tick_ms)),
    ]
}

/// What the selected setting does, in two lines at most.
fn describe(cfg: &SyswatchConfig, cursor: usize) -> [String; 2] {
    let two = |a: &str, b: &str| [a.to_string(), b.to_string()];
    let own_colors = cfg.theme == "terminal";
    match cursor {
        cursor::THEME if own_colors => two(
            "Only the 16 colors your terminal is set to.",
            "They can't be blended, so graphs have no gradient.",
        ),
        cursor::THEME => two("Colors of every view.", "t changes it without this menu."),
        cursor::GRAPH_STYLE if cfg.graph_style == "bars" => two(
            "Solid blocks, one character per sample.",
            "g changes it without this menu.",
        ),
        cursor::GRAPH_STYLE => two(
            "One column of dots per sample: twice the history of bars.",
            "g changes it without this menu.",
        ),
        cursor::GRAPH_FADE if own_colors => two("Dims the older half of each graph.", ""),
        cursor::GRAPH_FADE => two(
            "Older samples fade out, over a faint grid.",
            "Long tables fade towards the bottom.",
        ),
        cursor::DEFAULT_TAB => two("The tab syswatch starts on.", "--tab overrides it."),
        cursor::MOUSE => two(
            "Click tabs, rows and graphs; the wheel moves the selection.",
            "While on, hold Shift to select text in most terminals.",
        ),
        _ => {
            let kept = cfg.tick_ms * crate::app::SESSION_CAP as u64;
            [
                format!("{MIN_TICK_MS} to {MAX_TICK_MS} ms."),
                format!(
                    "You can look back over the last {}.",
                    kit::span(std::time::Duration::from_millis(kept))
                ),
            ]
        }
    }
}

const POPUP_W: u16 = 66;
/// Rows of text around the settings: a blank line above and below them, two
/// lines of description, a blank one and the keys.
const AROUND: u16 = 6;
const VALUE_X: u16 = 19;

pub fn render(f: &mut Frame, app: &App, area: Rect) {
    let popup_w = POPUP_W.min(area.width.saturating_sub(4));
    let popup_h = (ROWS as u16 + AROUND + 2).min(area.height.saturating_sub(2));
    if popup_w < 12 || popup_h < 4 {
        return;
    }
    let popup = Rect::new(
        area.x + (area.width - popup_w) / 2,
        area.y + (area.height - popup_h) / 2,
        popup_w,
        popup_h,
    );
    f.render_widget(Clear, popup);

    let cfg = &app.user_config;
    let (state, state_style) = if *cfg == app.saved_config {
        (" saved ", kit::muted())
    } else {
        (" not saved ", Style::default().fg(p::status_warn()))
    };
    let mut block = Block::default()
        .title(Line::from(Span::styled(
            " Settings ",
            Style::default()
                .fg(p::active_tab())
                .add_modifier(Modifier::BOLD),
        )))
        .title_top(Line::from(Span::styled(state, state_style)).right_aligned())
        .borders(Borders::ALL)
        .border_style(Style::default().fg(p::brand()))
        .style(Style::default().bg(p::bg()));
    if let Some(path) = SyswatchConfig::path() {
        let path = short_path(&path, popup_w.saturating_sub(6) as usize);
        block = block.title_bottom(Line::from(Span::styled(format!(" {path} "), kit::muted())));
    }
    let inner = block.inner(popup);
    f.render_widget(block, popup);

    // On a short terminal the description goes first, then the blank lines,
    // and then the list scrolls. The keys always stay.
    let roomy = inner.height >= ROWS as u16 + AROUND;
    let spare = inner
        .height
        .saturating_sub(1 + u16::from(roomy) * (AROUND - 1));
    let visible = (spare as usize).min(ROWS);
    let first = (app.settings_cursor + 1).saturating_sub(visible);
    let end = inner.right().saturating_sub(1);
    let value_x = (inner.x + VALUE_X).min(inner.x + inner.width / 2);

    let mut y = inner.y + u16::from(roomy);
    let rows = build_rows(cfg);
    for (i, (label, value)) in rows.iter().enumerate().skip(first).take(visible) {
        let row = Rect::new(inner.x, y, inner.width, 1);
        app.hits.add(row, Hit::Setting(i));
        let selected = i == app.settings_cursor;
        let mut style = kit::plain();
        if selected {
            kit::select(f, row, y);
            style = kit::bold();
        }
        let hint = Style::default().fg(p::key_hint());
        kit::put(f, inner.x + 2, y, value_x - 1, label, style);
        if selected && app.settings_editing {
            let x = kit::put(f, value_x, y, end, &app.settings_edit_buf, style);
            let x = kit::put(f, x, y, end, "\u{258f}", hint);
            kit::put(f, x, y, end, "ms", kit::muted());
        } else if selected && is_enum_row(i) {
            // The arrows sit outside the column, so the values stay aligned.
            kit::put(f, value_x - 2, y, end, "\u{25c2}", hint);
            let x = kit::put(f, value_x, y, end, value, style);
            kit::put(f, x + 1, y, end, "\u{25b8}", hint);
        } else {
            kit::put(f, value_x, y, end, value, style);
        }
        y += 1;
    }

    if roomy {
        y += 1;
        let text = match &app.settings_status {
            Some(Ok(done)) => [(done.clone(), p::status_good()), Default::default()],
            Some(Err(error)) => [(error.clone(), p::status_error()), Default::default()],
            None => describe(cfg, app.settings_cursor).map(|l| (l, p::text_muted())),
        };
        for (line, color) in &text {
            kit::put(f, inner.x + 2, y, end, line, Style::default().fg(*color));
            y += 1;
        }
    }

    let y = inner.bottom() - 1;
    // Without room for the message its own line, it takes the keys' line.
    if let (false, Some(status)) = (roomy, &app.settings_status) {
        let (text, color) = match status {
            Ok(done) => (done, p::status_good()),
            Err(error) => (error, p::status_error()),
        };
        kit::put(f, inner.x + 2, y, end, text, Style::default().fg(color));
        return;
    }
    let keys: &[(&str, &str)] = if app.settings_editing {
        &[("Enter", "apply"), ("Esc", "cancel")]
    } else if is_enum_row(app.settings_cursor) {
        &[
            ("Esc", "close"),
            ("S", "save"),
            ("\u{2190} \u{2192}", "change"),
            ("\u{2191} \u{2193}", "move"),
        ]
    } else {
        &[
            ("Esc", "close"),
            ("S", "save"),
            ("Enter", "edit"),
            ("\u{2191} \u{2193}", "move"),
        ]
    };
    let mut x = inner.x + 2;
    for (key, what) in keys {
        // Whole or not at all.
        if x as usize + key.width() + 1 + what.width() > end as usize {
            break;
        }
        let bold = Style::default()
            .fg(p::key_hint())
            .add_modifier(Modifier::BOLD);
        x = kit::put(f, x, y, end, key, bold);
        x = kit::put(f, x + 1, y, end, what, kit::muted()) + 3;
    }
}

/// `path` with the home directory as `~`, and its start cut where it is
/// longer than `room`: the end is what tells one file from another.
fn short_path(path: &std::path::Path, room: usize) -> String {
    let home = dirs::home_dir().and_then(|h| path.strip_prefix(h).ok().map(|r| r.to_path_buf()));
    let text = match home {
        Some(rest) => format!("~/{}", crate::display_path::display_path(&rest)),
        None => crate::display_path::display_path(path).to_string(),
    };
    if text.width() <= room {
        return text;
    }
    let mut tail = String::new();
    for c in text.chars().rev() {
        if tail.width() + 2 > room {
            break;
        }
        tail.insert(0, c);
    }
    format!("\u{2026}{tail}")
}

/// Cycle to the next value for an enum row. No-op for non-enum rows.
pub fn cycle_next(cfg: &mut SyswatchConfig, cursor: usize) {
    match cursor {
        c if c == cursor::THEME => {
            let i = theme::THEME_NAMES
                .iter()
                .position(|n| **n == cfg.theme)
                .unwrap_or(0);
            cfg.theme = theme::THEME_NAMES[(i + 1) % theme::THEME_NAMES.len()].into();
        }
        c if c == cursor::GRAPH_STYLE => {
            cfg.graph_style = if cfg.graph_style == "bars" {
                "dots".into()
            } else {
                "bars".into()
            };
        }
        c if c == cursor::GRAPH_FADE => {
            cfg.graph_fade = !cfg.graph_fade;
        }
        c if c == cursor::MOUSE => cfg.mouse = !cfg.mouse,
        c if c == cursor::DEFAULT_TAB => {
            let i = TAB_NAMES
                .iter()
                .position(|n| **n == cfg.default_tab)
                .unwrap_or(0);
            cfg.default_tab = TAB_NAMES[(i + 1) % TAB_NAMES.len()].into();
        }
        _ => {}
    }
}

pub fn cycle_prev(cfg: &mut SyswatchConfig, cursor: usize) {
    match cursor {
        c if c == cursor::THEME => {
            let i = theme::THEME_NAMES
                .iter()
                .position(|n| **n == cfg.theme)
                .unwrap_or(0);
            let prev = (i + theme::THEME_NAMES.len() - 1) % theme::THEME_NAMES.len();
            cfg.theme = theme::THEME_NAMES[prev].into();
        }
        c if c == cursor::GRAPH_STYLE => cycle_next(cfg, cursor), // 2-state, same direction
        c if c == cursor::GRAPH_FADE => cycle_next(cfg, cursor),  // toggle
        c if c == cursor::MOUSE => cycle_next(cfg, cursor),       // toggle
        c if c == cursor::DEFAULT_TAB => {
            let i = TAB_NAMES
                .iter()
                .position(|n| **n == cfg.default_tab)
                .unwrap_or(0);
            let prev = (i + TAB_NAMES.len() - 1) % TAB_NAMES.len();
            cfg.default_tab = TAB_NAMES[prev].into();
        }
        _ => {}
    }
}

/// Apply a free-text edit (numerics) to the config. Returns Err with a
/// human-readable message on validation failure; caller surfaces it via
/// `App::settings_status`.
pub fn apply_edit(cfg: &mut SyswatchConfig, cursor: usize, value: &str) -> Result<(), String> {
    match cursor {
        c if c == cursor::TICK_MS => {
            let v: u64 = value
                .trim()
                .parse()
                .map_err(|_| "Enter a whole number of milliseconds.".to_string())?;
            if !(MIN_TICK_MS..=MAX_TICK_MS).contains(&v) {
                return Err(format!("Enter {} to {} ms.", MIN_TICK_MS, MAX_TICK_MS));
            }
            cfg.tick_ms = v;
            Ok(())
        }
        _ => Err("This row is enum-only — use ←/→ to cycle.".into()),
    }
}

/// Pre-fill the edit buffer with the current value at `cursor`.
pub fn edit_value(cfg: &SyswatchConfig, cursor: usize) -> String {
    match cursor {
        c if c == cursor::TICK_MS => cfg.tick_ms.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(app: &App, w: u16, h: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(w, h);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| render(f, app, f.area())).unwrap();
        let buf = term.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect()
    }

    fn open() -> App {
        let mut app = App::new(crate::app::TabId::Overview, cfg());
        app.open_settings();
        app
    }

    #[test]
    fn every_label_is_clear_of_its_value_and_values_line_up() {
        let mut app = open();
        for sel in 0..ROWS {
            app.settings_cursor = sel;
            let s = screen(&app, 80, 24);
            let starts: Vec<usize> = build_rows(&app.user_config)
                .iter()
                .map(|(label, value)| {
                    let line = s.lines().find(|l| l.contains(label)).expect(label);
                    let chars: Vec<char> = line.chars().collect();
                    let label_at = line[..line.find(label).unwrap()].chars().count();
                    let after = label_at + label.len();
                    assert_eq!(chars[after], ' ', "{line}");
                    let rest: String = chars[after..].iter().collect();
                    after + rest[..rest.find(value.as_str()).unwrap()].chars().count()
                })
                .collect();
            assert!(starts.iter().all(|x| *x == starts[0]), "{starts:?}\n{s}");
        }
    }

    #[test]
    fn descriptions_fit_the_popup() {
        for theme in ["dark", "terminal"] {
            for style in ["dots", "bars"] {
                let c = SyswatchConfig {
                    theme: theme.into(),
                    graph_style: style.into(),
                    ..cfg()
                };
                for row in 0..ROWS {
                    for line in describe(&c, row) {
                        assert!(line.width() <= POPUP_W as usize - 5, "{line}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_title_says_whether_the_settings_are_on_disk() {
        let mut app = open();
        assert!(screen(&app, 80, 24).contains(" saved "));
        cycle_next(&mut app.user_config, cursor::MOUSE);
        assert!(screen(&app, 80, 24).contains(" not saved "));
    }

    #[test]
    fn the_selected_row_and_the_way_out_show_at_any_size() {
        let mut app = open();
        for sel in 0..ROWS {
            app.settings_cursor = sel;
            let label = build_rows(&app.user_config)[sel].0;
            for (w, h) in [(40, 6), (40, 9), (60, 12), (80, 24)] {
                let s = screen(&app, w, h);
                assert!(s.contains(label) && s.contains("Esc close"), "{w}x{h}\n{s}");
            }
        }
    }

    #[test]
    fn a_long_path_keeps_its_end() {
        let path = std::path::Path::new("/a/very/long/way/down/syswatch/config.toml");
        let short = short_path(path, 24);
        assert!(
            short.width() <= 24 && short.starts_with('\u{2026}'),
            "{short}"
        );
        assert!(short.ends_with("syswatch/config.toml"), "{short}");
        assert_eq!(short_path(path, 80), path.display().to_string());
    }

    fn cfg() -> SyswatchConfig {
        SyswatchConfig::default()
    }

    #[test]
    fn cycle_theme_walks_full_list() {
        let mut c = cfg();
        let start = c.theme.clone();
        for _ in 0..theme::THEME_NAMES.len() {
            cycle_next(&mut c, cursor::THEME);
        }
        assert_eq!(c.theme, start, "full cycle should return to start");
    }

    #[test]
    fn cycle_graph_style_toggles() {
        let mut c = cfg();
        assert_eq!(c.graph_style, "dots");
        cycle_next(&mut c, cursor::GRAPH_STYLE);
        assert_eq!(c.graph_style, "bars");
        cycle_next(&mut c, cursor::GRAPH_STYLE);
        assert_eq!(c.graph_style, "dots");
    }

    #[test]
    fn cycle_prev_theme_walks_backwards() {
        let mut c = cfg();
        cycle_next(&mut c, cursor::THEME);
        let after_next = c.theme.clone();
        cycle_prev(&mut c, cursor::THEME);
        assert_eq!(c.theme, "dark", "prev from second theme returns to dark");
        cycle_next(&mut c, cursor::THEME);
        assert_eq!(c.theme, after_next);
    }

    #[test]
    fn cycle_default_tab_visits_every_tab() {
        let mut c = cfg();
        let mut seen = Vec::new();
        for _ in 0..TAB_NAMES.len() {
            cycle_next(&mut c, cursor::DEFAULT_TAB);
            seen.push(c.default_tab.clone());
        }
        let mut sorted = seen.clone();
        sorted.sort();
        let mut expected: Vec<String> = TAB_NAMES.iter().map(|s| s.to_string()).collect();
        expected.sort();
        assert_eq!(sorted, expected);
    }

    #[test]
    fn apply_edit_tick_accepts_in_range() {
        let mut c = cfg();
        assert!(apply_edit(&mut c, cursor::TICK_MS, "500").is_ok());
        assert_eq!(c.tick_ms, 500);
    }

    #[test]
    fn apply_edit_tick_rejects_out_of_range() {
        let mut c = cfg();
        assert!(apply_edit(&mut c, cursor::TICK_MS, "50").is_err());
        assert!(apply_edit(&mut c, cursor::TICK_MS, "10000").is_err());
        assert!(apply_edit(&mut c, cursor::TICK_MS, "abc").is_err());
        // None of the failed edits should have mutated the value.
        assert_eq!(c.tick_ms, 1000);
    }

    #[test]
    fn apply_edit_enum_row_returns_helpful_error() {
        let mut c = cfg();
        let err = apply_edit(&mut c, cursor::THEME, "dracula").unwrap_err();
        assert!(err.contains("←") || err.contains("cycle"));
    }

    #[test]
    fn edit_value_returns_current_tick() {
        let c = SyswatchConfig {
            tick_ms: 750,
            ..Default::default()
        };
        assert_eq!(edit_value(&c, cursor::TICK_MS), "750");
    }
}
