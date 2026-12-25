//! What the rules found at the displayed moment, what they found earlier, and
//! what they looked at and passed over.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::Line,
    widgets::{Paragraph, Wrap},
    Frame,
};

use crate::app::{App, Snapshot, TabId};
use crate::insights::{self, Insight, RULES};
use crate::tabs::incidents;
use crate::ui::mouse::Hit;
use crate::ui::{graph, kit, palette as p, widgets::human_bytes};

/// Where Enter goes from a selected line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub tab: TabId,
    /// The moment to go to; `None` stays at the displayed one.
    pub tick: Option<u64>,
}

/// Everything the cursor can be on: current findings, then the other
/// incidents of the session.
pub fn targets(app: &App) -> Vec<Target> {
    let now = app.displayed_findings().iter().map(|i| Target {
        tab: i.suggested_tab,
        tick: None,
    });
    let rest = other_incidents(app).map(|(_, i)| Target {
        tab: i.tab,
        tick: Some(i.start),
    });
    now.chain(rest).collect()
}

fn other_incidents(app: &App) -> impl Iterator<Item = (usize, &insights::Incident)> {
    let here = app.history.tick_at(app.scrub_offset);
    incidents::newest_first(app).filter(move |(_, i)| !i.contains(here))
}

pub fn draw(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let now = app.displayed_findings();
    let last = targets(app).len().saturating_sub(1);
    let sel = app.insight_sel.min(last);

    // Graphs are what the spare rows are for, up to a point.
    let wanted: u16 = now.iter().map(|i| lines(i).len() as u16 + 1).sum::<u16>() + 2;
    let top = match now {
        [] => 3,
        _ => (wanted + 6 * now.len().min(2) as u16)
            .min(area.height * 3 / 5)
            .max(5),
    }
    .min(area.height);
    let [upper, lower] =
        Layout::vertical([Constraint::Length(top), Constraint::Min(0)]).areas(area);
    draw_now(f, upper, app, now, sel);
    let [earlier, checked] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(lower);
    draw_earlier(f, earlier, app, sel.checked_sub(now.len()));
    draw_checked(f, checked, now, snap);
}

fn lines(i: &Insight) -> Vec<String> {
    let mut out: Vec<String> = i.body.iter().filter(|b| !b.is_empty()).cloned().collect();
    out.push(format!("Enter opens {}", i.suggested_tab.title()));
    out
}

fn draw_now(f: &mut Frame, area: Rect, app: &App, now: &[Insight], sel: usize) {
    let title = match app.displayed_snap() {
        Some(s) if app.scrub_offset > 0 => format!("at {}", kit::clock(s.t)),
        _ => "now".into(),
    };
    let note = match now.len() {
        0 => "nothing found".to_string(),
        1 => "1 finding".into(),
        n => format!("{n} findings"),
    };
    let inner = kit::boxed(f, area, &title, &note);
    let end = inner.right();
    if now.is_empty() {
        kit::put(
            f,
            inner.x,
            inner.y,
            end,
            "\u{2713} nothing needs you",
            Style::default().fg(p::status_good()),
        );
        return;
    }
    let text: u16 = now.iter().map(|i| lines(i).len() as u16 + 1).sum();
    // The findings that get a graph, and how high it is.
    let spare = inner.height.saturating_sub(text);
    let charts = now.iter().filter(|i| series(app, i).is_some()).count() as u16;
    let chart_h = spare.checked_div(charts).unwrap_or(0).min(8);

    let mut y = inner.y;
    // Start with the selected one where not all fit.
    let skip = if text > inner.height {
        sel.min(now.len() - 1)
    } else {
        0
    };
    for (n, i) in now.iter().enumerate().skip(skip) {
        if y >= inner.bottom() {
            break;
        }
        let text = Rect {
            y,
            height: lines(i).len() as u16 + 1,
            ..inner
        };
        app.hits.add(text.intersection(inner), Hit::Finding(n));
        if n == sel {
            kit::select(
                f,
                Rect {
                    y,
                    height: 1,
                    ..inner
                },
                y,
            );
        }
        let color = Style::default()
            .fg(kit::severity_color(i.severity))
            .add_modifier(Modifier::BOLD);
        kit::put(
            f,
            inner.x,
            y,
            end,
            &i.severity.label().to_lowercase(),
            color,
        );
        kit::put(f, inner.x + 6, y, end, &i.title, kit::bold());
        let here = app.history.tick_at(app.scrub_offset);
        let since = app
            .history
            .incidents
            .iter()
            .rev()
            .find(|inc| inc.rule == i.rule && inc.contains(here));
        if let Some(inc) = since {
            kit::put_right(
                f,
                inner.x + 8 + i.title.chars().count() as u16,
                y,
                end,
                &format!("since {}", kit::clock(inc.started)),
                kit::muted(),
            );
        }
        y += 1;
        for l in lines(i) {
            if y < inner.bottom() {
                kit::put(f, inner.x + 6, y, end, &l, kit::muted());
            }
            y += 1;
        }
        if chart_h >= 3 {
            if let Some((s, top)) = series(app, i) {
                let area = Rect {
                    x: inner.x + 6,
                    y,
                    width: inner.width.saturating_sub(6 + 7),
                    height: chart_h - 1,
                };
                if area.bottom() < inner.bottom() {
                    app.hits.add(area, Hit::Graph(s.len()));
                    graph::render(
                        f,
                        area,
                        &s,
                        app.graph_style,
                        kit::severity_color(i.severity),
                        app.graph_opts(),
                    );
                    kit::put_right(f, area.right(), y, end, &top, kit::muted());
                    let win = app.window(s.len(), area.width);
                    kit::clock_axis(
                        f,
                        app,
                        Rect {
                            y: area.bottom(),
                            height: 1,
                            ..area
                        },
                        &win,
                        s.len(),
                    );
                    y += chart_h;
                }
            }
        }
    }
}

/// The history a finding is about, scaled, with the value at the top.
fn series(app: &App, i: &Insight) -> Option<(Vec<f32>, String)> {
    let h = &app.history;
    let pct = |r: &crate::collect::Ring<f32>| r.iter().map(|v| v / 100.0).collect();
    Some(match i.rule {
        "cpu" | "cpu_unusual" | "load" | "runaway" => (pct(&h.cpu), "100%".into()),
        "heat" => (pct(&h.hottest), "100\u{b0}".into()),
        "memory" | "memory_jump" | "memory_stall" | "leak" => (
            h.mem.to_vec(),
            app.displayed_snap()
                .map(|s| kit::short_bytes(s.mem.total_bytes))
                .unwrap_or_default(),
        ),
        "swap" => {
            let total = app.displayed_snap()?.mem.swap_total_bytes.max(1);
            (
                h.swap.iter().map(|v| *v as f32 / total as f32).collect(),
                kit::short_bytes(total),
            )
        }
        "disk_stall" => kit::rate_scale(app, h.io_rate.to_vec(), 200),
        "gpu_busy" => (pct(&h.gpu_util), "100%".into()),
        _ => return None,
    })
}

fn draw_earlier(f: &mut Frame, area: Rect, app: &App, sel: Option<usize>) {
    let n = other_incidents(app).count();
    let inner = kit::boxed(f, area, "other incidents in this session", &n.to_string());
    if n == 0 {
        kit::put(f, inner.x, inner.y, inner.right(), "none", kit::muted());
        return;
    }
    incidents::draw_list(f, inner, app, other_incidents(app), sel);
}

fn draw_checked(f: &mut Frame, area: Rect, now: &[Insight], snap: &Snapshot) {
    let passed = insights::not_raised(snap);
    let inner = kit::boxed(f, area, "checked and not raised", &passed.len().to_string());
    let mut text: Vec<Line> = Vec::new();
    for n in &passed {
        text.push(Line::styled(n.title.clone(), kit::plain()));
        text.extend(
            n.reason
                .iter()
                .map(|r| Line::styled(r.clone(), kit::muted())),
        );
        text.push(Line::default());
    }
    let quiet: Vec<&str> = RULES
        .iter()
        .filter(|(rule, _)| now.iter().all(|i| i.rule != *rule))
        .map(|(_, name)| *name)
        .collect();
    text.push(Line::styled("quiet", kit::plain()));
    text.push(Line::styled(quiet.join(", "), kit::muted()));
    text.push(Line::styled(
        format!(
            "{} free, fullest volume {:.0}%",
            human_bytes(snap.mem.available_bytes),
            snap.disks
                .iter()
                .filter(|d| !d.read_only)
                .map(|d| d.usage_pct)
                .fold(0.0, f32::max)
        ),
        kit::muted(),
    ));
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::CpuTick;
    use crate::config::SyswatchConfig;
    use ratatui::{backend::TestBackend, Terminal};
    use std::time::{Duration, SystemTime};

    fn app() -> App {
        let mut app = App::new(TabId::Insights, SyswatchConfig::default());
        let usage = [[2.0; 10], [80.0; 10], [2.0; 10]].concat();
        for (i, u) in usage.into_iter().enumerate() {
            app.ingest(Snapshot {
                t: SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64),
                cpu: CpuTick {
                    usage_pct: u,
                    per_core: vec![u; 4],
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        app
    }

    fn text(app: &App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, f.area(), app, app.displayed_snap().unwrap()))
            .unwrap();
        let buf = t.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect()
    }

    #[test]
    fn a_quiet_moment_says_so_and_still_lists_what_cleared() {
        let app = app();
        let s = text(&app, 120, 36);
        assert!(s.contains("nothing needs you"), "{s}");
        assert!(s.contains("cpu 80% of the machine"), "{s}");
        let t = targets(&app);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].tick, Some(12));
    }

    #[test]
    fn looking_back_shows_the_finding_of_then() {
        let mut app = app();
        app.look_at(15);
        let s = text(&app, 120, 36);
        assert!(
            s.contains("1 finding") && !s.contains("nothing needs you"),
            "{s}"
        );
        assert_eq!(targets(&app)[0].tick, None);
    }

    #[test]
    fn draws_at_any_size() {
        let mut app = app();
        for back in [0, 15] {
            app.look_at(back);
            for (w, h) in [(20, 4), (80, 20), (150, 40), (300, 80)] {
                text(&app, w, h);
            }
        }
    }
}
