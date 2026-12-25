use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::Span,
    Frame,
};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, LiveState, Snapshot, TabId, ViewMode, ALL_TABS};
use crate::ui::headline::headline;
use crate::ui::mouse::Hit;
use crate::ui::{kit, palette as p};

/// Render the configured sample interval compactly: `1s`, `1.5s`, `250ms`.
fn fmt_rate(tick_ms: u64) -> String {
    if tick_ms >= 1000 {
        if tick_ms.is_multiple_of(1000) {
            format!("{}s", tick_ms / 1000)
        } else {
            format!("{:.1}s", tick_ms as f32 / 1000.0)
        }
    } else {
        format!("{}ms", tick_ms)
    }
}

/// One row: the machine on the left, which moment is on screen on the right.
pub fn draw_header(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    fill(f, area);
    let end = area.right().saturating_sub(1);
    let key = Style::default()
        .fg(p::key_hint())
        .add_modifier(Modifier::BOLD);

    let newest = app.history.times.nth_back(0).copied().unwrap_or(snap.t);
    let mut right: Vec<Span> = Vec::new();
    let badge = |text: &str, color| {
        Span::styled(
            format!("{text}  "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )
    };
    if app.recorder.is_some() {
        right.push(badge("\u{23FA} REC", p::status_error()));
    }
    match app.live_state() {
        LiveState::Stalled => right.push(badge("\u{25cf} STALLED", p::status_error())),
        LiveState::Replay => right.push(badge("REPLAY", p::tx_rate())),
        _ if app.paused => right.push(badge("PAUSED", p::status_warn())),
        _ => {}
    }
    if app.scrub_offset > 0 {
        let ago = newest.duration_since(snap.t).unwrap_or_default();
        right.push(Span::styled(
            format!("at {}", kit::clock(snap.t)),
            Style::default()
                .fg(p::text_primary())
                .bg(p::selection_bg())
                .add_modifier(Modifier::BOLD),
        ));
        right.push(Span::styled(
            format!("  {} ago  ", kit::span(ago)),
            kit::muted(),
        ));
        if app.pin_lost {
            right.push(Span::styled("oldest kept  ", kit::muted()));
        }
        right.push(Span::styled("End", key));
        if area.width >= 100 {
            right.push(Span::styled(" back to newest", kit::muted()));
        }
    } else {
        if app.live_state() == LiveState::Live {
            right.push(badge("\u{25cf} live", p::status_good()));
        }
        if !app.replay_mode {
            right.push(Span::styled(
                format!("every {}  ", fmt_rate(app.user_config.tick_ms)),
                kit::muted(),
            ));
        }
        right.push(Span::styled(kit::clock(snap.t), kit::plain()));
    }
    let right_w: u16 = right.iter().map(|s| s.content.width() as u16).sum();
    let mut x = end.saturating_sub(right_w).max(area.x);
    for s in &right {
        x = kit::put(f, x, area.y, area.right(), &s.content, s.style);
    }

    // As much of the machine as fits beside it, most useful first.
    let room = end.saturating_sub(right_w + 2);
    let load = format!(
        "load {:.1} of {} cores",
        snap.cpu.load_1,
        snap.cpu.per_core.len()
    );
    let parts = [
        ("syswatch".to_string(), kit::bold().fg(p::brand())),
        (snap.host.hostname.clone(), kit::plain()),
        (snap.host.os.clone(), kit::muted()),
        (
            format!("up {}", format_uptime(snap.host.uptime_secs)),
            kit::muted(),
        ),
        (load, kit::muted()),
    ];
    let mut x = area.x + 1;
    for (text, style) in parts {
        if x + text.width() as u16 > room {
            break;
        }
        x = kit::put(f, x, area.y, room, &text, style) + 2;
    }
}

/// One row of tab names, each behind the key that opens it. Without room for
/// all names, only the open tab keeps its own.
pub fn draw_tab_bar(f: &mut Frame, area: Rect, app: &App) {
    let active = app.active;
    let findings = app.displayed_findings();
    fill(f, area);
    let badge = match findings.len() {
        0 => String::new(),
        n => format!(" {n}"),
    };
    let worst = findings.iter().map(|i| i.severity).max();
    let suffix = |t: TabId| if t == TabId::Insights { badge.len() } else { 0 };
    let full: usize = ALL_TABS
        .iter()
        .map(|t| t.glyph().len() + t.title().len() + 4 + suffix(*t))
        .sum();
    let wide = full <= area.width as usize;
    let end = area.right();
    let mut x = area.x + 1;
    for tab in ALL_TABS {
        let open = *tab == active;
        let from = x;
        let (key_style, name_style) = if open {
            let s = Style::default()
                .fg(p::active_tab())
                .bg(p::selection_bg())
                .add_modifier(Modifier::BOLD);
            (s, s)
        } else {
            (
                Style::default().fg(p::key_hint()),
                Style::default().fg(p::inactive_tab()),
            )
        };
        if open {
            x = kit::put(f, x, area.y, end, " ", name_style);
        } else {
            x += 1;
        }
        x = kit::put(f, x, area.y, end, tab.glyph(), key_style);
        if wide || open {
            x = kit::put(f, x, area.y, end, &format!(" {}", tab.title()), name_style);
        }
        if *tab == TabId::Insights {
            if let Some(worst) = worst {
                x = kit::put(
                    f,
                    x,
                    area.y,
                    end,
                    &badge,
                    name_style
                        .fg(kit::severity_color(worst))
                        .add_modifier(Modifier::BOLD),
                );
            }
        }
        if open {
            x = kit::put(f, x, area.y, end, " ", name_style);
        } else {
            x += 1;
        }
        let label = Rect::new(from, area.y, x.saturating_sub(from), 1);
        app.hits.add(label.intersection(area), Hit::Tab(*tab));
    }
}

/// The verdict on the displayed moment, in one sentence.
pub fn draw_status(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    fill(f, area);
    status_line(f, area, app, snap);
}

/// [`draw_status`] on a row the caller has already painted. In the views
/// without a footer line a message that was just flashed takes its place.
pub fn status_line(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let end = area.right();
    if let Some(msg) = app.flash_text().filter(|_| app.view_mode != ViewMode::Full) {
        kit::put(f, area.x, area.y, end, msg, kit::bold());
        return;
    }
    let h = headline(app, snap);
    let x = kit::put(
        f,
        area.x,
        area.y,
        end,
        "\u{258c}",
        Style::default().fg(h.color),
    );
    let title = if h.quiet {
        Style::default().fg(h.color)
    } else {
        Style::default().fg(h.color).add_modifier(Modifier::BOLD)
    };
    let x = kit::put(f, x, area.y, end, &h.title, title);
    kit::put(f, x + 2, area.y, end, &h.detail, kit::muted());
}

/// The keys that do something on this tab, most useful first; what doesn't
/// fit is in the help.
fn footer_keys(app: &App) -> Vec<(&'static str, &'static str)> {
    let mut keys: Vec<(&str, &str)> = match app.active {
        TabId::Procs => vec![
            ("\u{2191}\u{2193}", "select"),
            ("Enter", "open"),
            ("/", "filter"),
            ("s", "sort"),
            ("G", if app.proc_grouped { "ungroup" } else { "group" }),
            ("d", "details"),
        ],
        TabId::Memory => vec![("/", "filter")],
        TabId::Services => vec![
            ("\u{2191}\u{2193}", "select"),
            ("/", "filter"),
            ("s", "sort"),
            ("a", if app.services_all { "running" } else { "all" }),
        ],
        TabId::Timeline => vec![("Enter", "programs at this moment")],
        TabId::Insights => vec![("\u{2191}\u{2193}", "select"), ("Enter", "go there")],
        _ => vec![],
    };
    if app.scrub_offset > 0 {
        keys.extend([
            ("\u{2190} \u{2192}", "step"),
            ("[ ]", "incident"),
            ("End", "newest"),
        ]);
    } else {
        keys.push(("\u{2190} \u{2192}", "look back"));
        if !app.history.incidents.is_empty() {
            keys.push(("[", "last incident"));
        }
    }
    keys.extend([("V", "view"), ("R", "record"), ("S", "snapshot")]);
    keys
}

pub fn draw_footer(f: &mut Frame, area: Rect, app: &App, flash: Option<&str>) {
    fill(f, area);
    if let Some(msg) = flash {
        let style = Style::default()
            .fg(p::status_good())
            .add_modifier(Modifier::BOLD);
        kit::put(f, area.x + 1, area.y, area.right(), msg, style);
        return;
    }
    let key = Style::default()
        .fg(p::key_hint())
        .add_modifier(Modifier::BOLD);
    let mut end = area.right().saturating_sub(1);
    for (k, label) in [("q", "quit"), ("?", "help")] {
        let w = (k.len() + 1 + label.len()) as u16;
        let x = end.saturating_sub(w).max(area.x);
        let after = kit::put(f, x, area.y, end, k, key);
        kit::put(f, after + 1, area.y, end, label, kit::muted());
        end = x.saturating_sub(3);
    }
    let mut x = area.x + 1;
    for (k, label) in footer_keys(app) {
        if x + (k.width() + 1 + label.width()) as u16 > end {
            break;
        }
        x = kit::put(f, x, area.y, end, k, key);
        x = kit::put(f, x + 1, area.y, end, label, kit::muted()) + 3;
    }
}

fn fill(f: &mut Frame, area: Rect) {
    f.buffer_mut().set_style(area, Style::default().bg(p::bg()));
}

fn format_uptime(secs: u64) -> String {
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if d > 0 {
        format!("{}d {:02}:{:02}", d, h, m)
    } else {
        format!("{:02}:{:02}:{:02}", h, m, s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_uptime_under_day_uses_hms() {
        assert_eq!(format_uptime(0), "00:00:00");
        assert_eq!(format_uptime(59), "00:00:59");
        assert_eq!(format_uptime(60), "00:01:00");
        assert_eq!(format_uptime(3661), "01:01:01");
    }

    #[test]
    fn format_uptime_last_second_before_day_rollover() {
        // 86399 = 23:59:59 — final second before the day-format takes over.
        assert_eq!(format_uptime(86_399), "23:59:59");
    }

    #[test]
    fn format_uptime_one_day_drops_seconds() {
        // The day format intentionally hides seconds — at this scale the
        // header has too much else to fit and second-precision is noise.
        assert_eq!(format_uptime(86_400), "1d 00:00");
    }

    #[test]
    fn format_uptime_multi_day_composition() {
        // 3 days, 4 hours, 5 minutes (+ 6 seconds that should drop).
        let secs = 3 * 86_400 + 4 * 3600 + 5 * 60 + 6;
        assert_eq!(format_uptime(secs), "3d 04:05");
    }

    #[test]
    fn format_uptime_zero_pads_hms_components() {
        // Single-digit hours/minutes must zero-pad so column alignment
        // doesn't shift across ticks in the header.
        assert_eq!(format_uptime(3600), "01:00:00");
    }

    #[test]
    fn fmt_rate_formats_sub_second_and_whole_and_fractional() {
        assert_eq!(fmt_rate(250), "250ms");
        assert_eq!(fmt_rate(1000), "1s");
        assert_eq!(fmt_rate(2000), "2s");
        assert_eq!(fmt_rate(1500), "1.5s");
    }
}
