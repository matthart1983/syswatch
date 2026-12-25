//! Help popup. `?` toggles a centered modal listing every hotkey
//! grouped by scope. Single source of truth for hotkey docs so the
//! footer hint strip and this dialog stay aligned.

use std::cell::Cell;

use ratatui::{
    layout::{Alignment, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

use crate::ui::palette as p;

/// One hotkey row inside a group.
struct Row {
    keys: &'static str,
    label: &'static str,
}

struct Group {
    title: &'static str,
    rows: &'static [Row],
}

/// All hotkeys, grouped by scope. Adding a new binding in App::handle_key
/// should add a row here too — the test below enforces non-emptiness as
/// a soft reminder, but the source-of-truth is this file.
const GROUPS: &[Group] = &[
    Group {
        title: "Global",
        rows: &[
            Row {
                keys: "1-9 0 -",
                label: "Switch tab",
            },
            Row {
                keys: "Tab / Shift-Tab",
                label: "Next / previous tab",
            },
            Row {
                keys: "p",
                label: "Pause / resume sampling",
            },
            Row {
                keys: "g",
                label: "Cycle graph style (bars / dots)",
            },
            Row {
                keys: "t",
                label: "Cycle theme",
            },
            Row {
                keys: ",",
                label: "Open the settings (every view)",
            },
            Row {
                keys: "S",
                label: "Snapshot current sample → JSON file",
            },
            Row {
                keys: "R",
                label: "Toggle session recording → .swr file",
            },
            Row {
                keys: "V",
                label: "Cycle views: Full → Lite → Dense",
            },
            Row {
                keys: "L",
                label: "Jump straight to the Lite view",
            },
            Row {
                keys: "?",
                label: "Toggle this help",
            },
            Row {
                keys: "q / Ctrl-C",
                label: "Quit",
            },
        ],
    },
    Group {
        title: "Look back (every view and tab)",
        rows: &[
            Row {
                keys: "← / →",
                label: "One sample back / forward",
            },
            Row {
                keys: "[ / ]",
                label: "Start of the previous / next incident",
            },
            Row {
                keys: "Home / End",
                label: "Oldest kept sample / back to the newest",
            },
            Row {
                keys: "Enter",
                label: "On Timeline: the programs at that moment",
            },
        ],
    },
    Group {
        title: "Mouse",
        rows: &[
            Row {
                keys: "Click",
                label: "Open a tab or box; select a row, again opens",
            },
            Row {
                keys: "Click a graph",
                label: "Look at that moment; the top line goes back",
            },
            Row {
                keys: "Wheel",
                label: "Move the selection (every view)",
            },
        ],
    },
    // Lite's footer has no room for these: conventions from less/vim/top, so
    // they cost a user nothing to not see.
    Group {
        title: "Lite view (L)",
        rows: &[
            Row {
                keys: "↑ ↓ / j k",
                label: "Move the selection",
            },
            Row {
                keys: "Enter",
                label: "Expand the selected program in place",
            },
            Row {
                keys: "/",
                label: "Filter by program name or user",
            },
            Row {
                keys: "Esc",
                label: "Close detail, then clear the filter",
            },
            Row {
                keys: "L",
                label: "Back to the full tabbed view",
            },
        ],
    },
    // Dense advertises its keys in its own box borders, so this group only
    // lists the ones the borders have no room for.
    Group {
        title: "Dense view (V)",
        rows: &[
            Row {
                keys: "1 – 6",
                label: "Zoom that box; same key or Esc to go back",
            },
            Row {
                keys: "↑ ↓ / j k",
                label: "Move the selection; the details follow it",
            },
            Row {
                keys: "PgUp / PgDn",
                label: "Move the selection a page at a time",
            },
            Row {
                keys: "t",
                label: "Cycle the theme",
            },
        ],
    },
    Group {
        title: "Filter — Procs, Memory, Services",
        rows: &[
            Row {
                keys: "/ or f",
                label: "Filter the table (case-insensitive substring)",
            },
            Row {
                keys: "Enter",
                label: "Apply and leave the input box",
            },
            Row {
                keys: "Esc",
                label: "Cancel — clears the filter too",
            },
            Row {
                keys: "",
                label: "The filter follows you between those tabs",
            },
        ],
    },
    Group {
        title: "Procs tab",
        rows: &[
            Row {
                keys: "↑ / ↓",
                label: "Move selection",
            },
            Row {
                keys: "s",
                label: "Sort: cpu, mem, io, start, name, gpu, net",
            },
            Row {
                keys: "Enter",
                label: "Open a program, or the details of a process",
            },
            Row {
                keys: "G",
                label: "One row per program, or one per process",
            },
            Row {
                keys: "d",
                label: "Show or hide the details",
            },
        ],
    },
    Group {
        title: "Services tab",
        rows: &[
            Row {
                keys: "↑ / ↓",
                label: "Move selection",
            },
            Row {
                keys: "s",
                label: "Cycle sort (memory / name / status / pid)",
            },
            Row {
                keys: "a",
                label: "All units, or only the failed and running ones",
            },
        ],
    },
    Group {
        title: "Settings popup",
        rows: &[
            Row {
                keys: "↑ / ↓",
                label: "Move cursor",
            },
            Row {
                keys: "← / →",
                label: "Change the value",
            },
            Row {
                keys: "Enter",
                label: "Change a choice, or edit the number",
            },
            Row {
                keys: "S",
                label: "Save to disk",
            },
            Row {
                keys: "Esc",
                label: "Close",
            },
        ],
    },
];

/// Columns of a line before its label.
const KEYS_W: usize = 18;
/// Room for the longest line in one column, borders included.
const POPUP_W: u16 = 84;

fn lines() -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for group in GROUPS {
        if !lines.is_empty() {
            lines.push(Line::raw(""));
        }
        lines.push(Line::from(Span::styled(
            format!(" {}", group.title),
            Style::default().fg(p::active_tab()).bold(),
        )));
        for row in group.rows {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {:<w$}", row.keys, w = KEYS_W - 2),
                    Style::default().fg(p::key_hint()).bold(),
                ),
                Span::styled(row.label, Style::default().fg(p::text_primary())),
            ]));
        }
    }
    lines
}

/// Draw the help over `area`, from line `scroll` where it doesn't fit.
pub fn render(f: &mut Frame, area: Rect, scroll: &Cell<usize>) {
    let mut left = lines();
    // Borders and the line of keys.
    let room = (area.height.saturating_sub(2 + 3) as usize).max(1);
    // Side by side where that shows all of it; otherwise one column to scroll.
    let split = (left.len() / 2..left.len())
        .find(|i| left[*i].width() == 0)
        .filter(|i| left.len() > room && area.width >= 140 && *i <= room);
    let mut right = Vec::new();
    if let Some(i) = split {
        right = left.split_off(i);
        right.remove(0);
    }
    let popup_w = match split {
        Some(_) => 2 * POPUP_W,
        None => POPUP_W,
    }
    .min(area.width.saturating_sub(4));
    let popup_h = (left.len().max(right.len()).min(room) as u16 + 3).min(area.height);
    let popup = Rect::new(
        area.x + (area.width - popup_w) / 2,
        area.y + (area.height - popup_h) / 2,
        popup_w,
        popup_h,
    );
    let body_h = popup_h.saturating_sub(3) as usize;
    let hidden = left.len() - left.len().min(body_h);
    let first = scroll.get().min(hidden);
    scroll.set(first);

    f.render_widget(Clear, popup);
    let mut block = Block::default()
        .title(" Help ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(p::brand()))
        .style(Style::default().bg(p::bg()));
    if hidden > 0 {
        let note = format!(" {}-{} of {} ", first + 1, first + body_h, left.len());
        block = block.title_top(
            Line::from(Span::styled(note, Style::default().fg(p::text_muted()))).right_aligned(),
        );
    }
    let inner = block.inner(popup);
    f.render_widget(block, popup);

    let mut body = Rect {
        height: body_h as u16,
        ..inner
    };
    if split.is_some() {
        body.width /= 2;
        let x = body.right();
        f.render_widget(Paragraph::new(right), Rect { x, ..body });
    }
    let shown: Vec<Line> = left.into_iter().skip(first).take(body_h).collect();
    f.render_widget(Paragraph::new(shown), body);

    let mut footer = Vec::new();
    let mut hint = |key: &'static str, what: &'static str| {
        footer.push(Span::styled(key, Style::default().fg(p::key_hint()).bold()));
        footer.push(Span::styled(what, Style::default().fg(p::text_muted())));
    };
    if hidden > 0 {
        hint("\u{2191} \u{2193}", " scroll   ");
    }
    hint("Esc", " close");
    let y = inner.bottom().saturating_sub(1);
    f.render_widget(
        Paragraph::new(Line::from(footer)).alignment(Alignment::Center),
        Rect::new(inner.x, y, inner.width, inner.height.min(1)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_group_has_at_least_one_row() {
        for g in GROUPS {
            assert!(!g.rows.is_empty(), "group {:?} has no rows", g.title);
        }
    }

    #[test]
    fn labels_fit_beside_each_other_at_140_columns() {
        for row in GROUPS.iter().flat_map(|g| g.rows) {
            let len = row.label.chars().count();
            assert!(len <= 67 - KEYS_W, "{:?} is {len} wide", row.label);
            assert!(row.keys.chars().count() < KEYS_W - 2, "{:?}", row.keys);
        }
    }

    #[test]
    fn at_least_the_global_essentials_are_documented() {
        // A regression check that future-me doesn't accidentally drop
        // the most-used keys when reorganizing.
        let global = GROUPS
            .iter()
            .find(|g| g.title == "Global")
            .expect("Global group present");
        let keys: String = global
            .rows
            .iter()
            .map(|r| r.keys)
            .collect::<Vec<_>>()
            .join("|");
        for needle in ["q", "p", "g", "t", "?", ","] {
            assert!(
                keys.contains(needle),
                "Global help missing essential key {:?}",
                needle
            );
        }
    }
}
