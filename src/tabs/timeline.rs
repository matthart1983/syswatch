//! The whole machine on one time axis, the incidents on it, and what the
//! programs were doing at the displayed moment.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::Style,
    Frame,
};

use crate::app::{App, Snapshot};
use crate::insights::Severity;
use crate::programs;
use crate::tabs::incidents;
use crate::ui::{
    graph::Window,
    kit::{self, left, right, Track},
    palette as p,
    widgets::{human_bytes, human_rate},
};

pub fn draw(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let tracks = tracks(app, snap, area.width);
    // The lower boxes need ten rows to say anything; the graphs share the rest.
    let fixed = 2 + 2; // border, incident lane, clock
    let lower = if area.height >= 24 {
        (area.height * 2 / 5).max(10)
    } else {
        0
    };
    let [top, bottom] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(lower)]).areas(area);
    draw_tracks(f, top, app, &tracks, top.height.saturating_sub(fixed));
    if lower > 0 {
        let [list, table] =
            Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
                .areas(bottom);
        draw_incidents(f, list, app);
        draw_programs(f, table, app, snap);
    }
}

/// The metrics this machine reports, most telling first.
fn tracks<'a>(app: &App, snap: &Snapshot, width: u16) -> Vec<Track<'a>> {
    let h = &app.history;
    let graph_w = kit::track_graph(Rect::new(0, 0, width.saturating_sub(4), 1)).width;
    let cores = snap.cpu.per_core.len();
    let mut out = vec![
        Track {
            name: "cpu",
            value: format!("{:.0}%", snap.cpu.usage_pct),
            sub: format!("{:.1} of {cores} cores", snap.busy_cores()),
            top: "100%".into(),
            series: h.cpu.iter().map(|v| v / 100.0).collect(),
            color: p::brand(),
        },
        Track {
            name: "mem",
            value: human_bytes(snap.mem.used_bytes),
            sub: format!("of {}", human_bytes(snap.mem.total_bytes)),
            top: kit::short_bytes(snap.mem.total_bytes),
            series: h.mem.to_vec(),
            color: p::status_good(),
        },
    ];
    let (io, top) = kit::rate_scale(app, h.io_rate.to_vec(), graph_w);
    out.push(Track {
        name: "disk",
        value: human_rate(snap.disk_io.read_rate + snap.disk_io.write_rate),
        sub: String::new(),
        top,
        series: io,
        color: p::brand(),
    });
    let (net, top) = kit::rate_scale(app, h.net_rate.to_vec(), graph_w);
    out.push(Track {
        name: "net",
        value: human_rate(snap.net.iter().map(|i| i.rx_rate + i.tx_rate).sum()),
        sub: String::new(),
        top,
        series: net,
        color: p::tx_rate(),
    });
    let gpu = snap.gpus.iter().filter_map(|g| g.util_pct).reduce(f32::max);
    if let Some(gpu) = gpu {
        out.push(Track {
            name: "gpu",
            value: format!("{gpu:.0}%"),
            sub: String::new(),
            top: "100%".into(),
            series: h.gpu_util.iter().map(|v| v / 100.0).collect(),
            color: p::brand(),
        });
    }
    if let Some(z) = snap.hottest_sensor() {
        out.push(Track {
            name: "hottest",
            value: format!("{:.0}\u{b0}", z.temp_c),
            sub: crate::insights::sensor_name(&z.name),
            top: "100\u{b0}".into(),
            series: h.hottest.iter().map(|v| v / 100.0).collect(),
            color: p::status_warn(),
        });
    }
    out
}

/// Rows per track: one each, then the spare ones to the front of the list,
/// where the more telling metrics are.
fn heights(tracks: usize, rows: u16) -> Vec<u16> {
    let mut out: Vec<u16> = (0..tracks).map(|i| u16::from((i as u16) < rows)).collect();
    let mut spare = rows.saturating_sub(tracks as u16);
    while spare > 0 && tracks > 0 {
        for h in &mut out {
            if spare == 0 {
                break;
            }
            *h += 1;
            spare -= 1;
        }
    }
    out
}

fn draw_tracks(f: &mut Frame, area: Rect, app: &App, tracks: &[Track], rows: u16) {
    let len = app.history.cpu.len();
    let graph = kit::track_graph(Rect {
        x: area.x + 2,
        width: area.width.saturating_sub(4),
        ..area
    });
    let win = app.window(len, graph.width);
    let shown = win.end - win.start;
    let secs = window_secs(app, &win, len);
    let note = if shown == len {
        format!("whole session, {}", kit::span(secs))
    } else {
        let all = Window::new(len, len, 0, 1);
        format!(
            "{} of {}",
            kit::span(secs),
            kit::span(window_secs(app, &all, len))
        )
    };
    let inner = kit::boxed(f, area, "timeline", &note);
    let mut y = inner.y;
    for (t, h) in tracks.iter().zip(heights(tracks.len(), rows)) {
        kit::track(
            f,
            app,
            Rect {
                y,
                height: h,
                ..inner
            },
            t,
        );
        y += h;
    }
    let lane = Rect {
        y,
        height: 1,
        ..graph
    };
    if y < inner.bottom() {
        kit::put(f, inner.x, y, graph.x, "incidents", kit::muted());
        draw_lane(f, lane, app, &win, len);
    }
    if y + 1 < inner.bottom() {
        kit::clock_axis(f, app, Rect { y: y + 1, ..lane }, &win, len);
    }
}

fn window_secs(app: &App, win: &Window, len: usize) -> std::time::Duration {
    if win.end <= win.start {
        return Default::default();
    }
    let at = |i: usize| app.history.times.nth_back(len - 1 - i).copied();
    match (at(win.start), at(win.end - 1)) {
        (Some(a), Some(b)) => b.duration_since(a).unwrap_or_default(),
        _ => Default::default(),
    }
}

/// Each incident as a bar under the graphs, with its number where it starts.
fn draw_lane(f: &mut Frame, area: Rect, app: &App, win: &Window, len: usize) {
    let end = area.right();
    for i in win.first_col()..area.width as usize {
        kit::put(f, area.x + i as u16, area.y, end, "\u{b7}", kit::muted());
    }
    let column = |tick: u64| -> Option<usize> {
        let back = app.history.ticks.checked_sub(1)?.checked_sub(tick)? as usize;
        let sample = len.checked_sub(1 + back)?;
        win.col(sample)
    };
    // Milder ones first, so that the worst is on top where they overlap.
    for level in [Severity::Info, Severity::Warn, Severity::Crit] {
        let style = Style::default().fg(kit::severity_color(level));
        for inc in app.history.incidents.iter().filter(|i| i.severity == level) {
            for col in (inc.start..=inc.end).filter_map(column) {
                kit::put(f, area.x + col as u16, area.y, end, "\u{2501}", style);
            }
        }
    }
    for (n, inc) in incidents::newest_first(app) {
        if let Some(col) = column(inc.start) {
            let style = Style::default().fg(kit::severity_color(inc.severity));
            kit::put(f, area.x + col as u16, area.y, end, &n.to_string(), style);
        }
    }
    if let Some(cursor) = win.cursor {
        crate::ui::graph::mark_moment(f.buffer_mut(), area, cursor);
    }
}

fn draw_incidents(f: &mut Frame, area: Rect, app: &App) {
    let n = app.history.incidents.len();
    let inner = kit::boxed(f, area, "incidents", &format!("{n}"));
    if n == 0 {
        kit::put(
            f,
            inner.x,
            inner.y,
            inner.right(),
            "none so far",
            kit::muted(),
        );
        return;
    }
    let list = Rect {
        height: inner.height.saturating_sub(1),
        ..inner
    };
    let here = app.history.tick_at(app.scrub_offset);
    let at = incidents::newest_first(app).position(|(_, i)| i.contains(here));
    incidents::draw_list(f, list, app, incidents::newest_first(app), at);
    let x = kit::put(
        f,
        inner.x,
        list.bottom(),
        inner.right(),
        "[ ]",
        Style::default().fg(p::key_hint()),
    );
    kit::put(
        f,
        x + 1,
        list.bottom(),
        inner.right(),
        "jump between them",
        kit::muted(),
    );
}

/// Programs at the moment on screen, beside what they used before the
/// incident began.
fn draw_programs(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let incident = incidents::current(app);
    let before = incident
        .and_then(|i| i.start.checked_sub(1))
        .and_then(|tick| app.history.back_to(tick))
        .and_then(|back| app.history.session.nth_back(back));
    let note = before
        .map(|b| format!("compared with {}, before it started", kit::clock(b.t)))
        .unwrap_or_default();
    let inner = kit::boxed(f, area, &format!("at {}", kit::clock(snap.t)), &note);
    if inner.height < 3 {
        return;
    }

    let mut cols = vec![left("PROGRAM", 22), right("PROCS", 5), right("CORES", 6)];
    if before.is_some() {
        cols.push(right("WAS", 6));
    }
    cols.push(right("MEMORY", 9));
    if before.is_some() {
        cols.push(right("WAS", 9));
    }
    let end = inner.right();
    kit::head(f, inner.x, inner.y, end, &cols);

    let mut now = programs::group(&snap.procs);
    let was = before.map(|b| programs::group(&b.procs));
    let earlier = |name: &str| was.as_ref()?.iter().find(|g| g.name == name);
    // What changed most is what the incident is about.
    if before.is_some() {
        let change = |g: &programs::Program| {
            let e = earlier(&g.name);
            let cpu = (g.cpu_pct - e.map_or(0.0, |e| e.cpu_pct)).abs();
            let mem = g.mem.abs_diff(e.map_or(0, |e| e.mem)) as f64;
            // A core and a fiftieth of the memory weigh the same.
            cpu as f64 / 100.0 + 50.0 * mem / snap.mem.total_bytes.max(1) as f64
        };
        now.sort_by(|a, b| {
            change(b)
                .total_cmp(&change(a))
                .then(b.cpu_pct.total_cmp(&a.cpu_pct))
        });
    }
    let unlisted = programs::unlisted(snap);
    let cores = |pct: f32| {
        if pct < 0.5 {
            String::new()
        } else {
            format!("{:.2}", pct / 100.0)
        }
    };
    let fit = inner
        .height
        .saturating_sub(3 + u16::from(unlisted.is_some())) as usize;
    let mut y = inner.y + 1;
    for g in now.iter().take(fit) {
        let e = earlier(&g.name);
        let mut v = vec![
            (g.name.clone(), kit::plain()),
            (g.pids.len().to_string(), kit::muted()),
            (cores(g.cpu_pct), kit::plain()),
        ];
        let old = |s: Option<String>| (s.unwrap_or_else(|| "new".into()), kit::muted());
        if before.is_some() {
            v.push(old(e.map(|e| cores(e.cpu_pct))));
        }
        v.push((human_bytes(g.mem), kit::plain()));
        if before.is_some() {
            v.push(old(e.map(|e| human_bytes(e.mem))));
        }
        kit::row(f, inner.x, y, end, &cols, &v);
        y += 1;
    }
    if let Some(u) = unlisted {
        kit::row(
            f,
            inner.x,
            y,
            end,
            &cols[..3],
            &[
                (u.label.into(), kit::muted()),
                (String::new(), kit::muted()),
                (cores(u.cpu_pct), kit::plain().fg(p::status_warn())),
            ],
        );
        let x = inner.x + kit::width(&cols[..3]);
        kit::put(f, x, y, end, &u.detail, kit::muted());
        y += 1;
    }
    // The machine as a whole, in line with the columns.
    let mut v = vec![
        ("whole machine".to_string(), kit::muted()),
        (snap.procs.len().to_string(), kit::muted()),
        (cores(snap.busy_cores() * 100.0), kit::bold()),
    ];
    if let Some(b) = before {
        v.push((cores(b.busy_cores() * 100.0), kit::muted()));
    }
    v.push((human_bytes(snap.mem.used_bytes), kit::bold()));
    if let Some(b) = before {
        v.push((human_bytes(b.mem.used_bytes), kit::muted()));
    }
    kit::row(f, inner.x, y.max(inner.bottom() - 1), end, &cols, &v);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::TabId;
    use crate::collect::CpuTick;
    use crate::config::SyswatchConfig;
    use ratatui::{backend::TestBackend, Terminal};
    use std::time::{Duration, SystemTime};

    fn app(usage: &[f32]) -> App {
        let mut app = App::new(TabId::Timeline, SyswatchConfig::default());
        for (i, u) in usage.iter().enumerate() {
            app.ingest(Snapshot {
                t: SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64),
                cpu: CpuTick {
                    usage_pct: *u,
                    per_core: vec![*u; 4],
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        app
    }

    fn render(app: &App, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, f.area(), app, app.displayed_snap().unwrap()))
            .unwrap();
        t.backend().buffer().clone()
    }

    fn columns_with(buf: &ratatui::buffer::Buffer, y: u16, glyph: &str) -> Vec<u16> {
        (0..buf.area.width)
            .filter(|x| buf[(*x, y)].symbol() == glyph)
            .collect()
    }

    #[test]
    fn spare_rows_go_to_the_first_tracks() {
        assert_eq!(heights(4, 10), vec![3, 3, 2, 2]);
        assert_eq!(heights(4, 3), vec![1, 1, 1, 0]);
        assert_eq!(heights(0, 5), Vec::<u16>::new());
    }

    /// Issue #67: one marker, in the same column of every graph, on the
    /// sample the figures come from.
    #[test]
    fn the_marker_is_in_one_column_of_every_track() {
        let mut app = app(&[1.0; 50]);
        app.look_at(20);
        let buf = render(&app, 120, 24);
        let cursor = app.window(50, 91).cursor.unwrap().mark.to_string();
        let marked: Vec<Vec<u16>> = (0..24)
            .map(|y| columns_with(&buf, y, &cursor))
            .filter(|c| !c.is_empty())
            .collect();
        assert!(marked.len() >= 5, "tracks and the lane: {marked:?}");
        let graph = kit::track_graph(Rect::new(2, 0, 116, 1));
        let expected = graph.right() - 1 - 10;
        assert!(marked.iter().all(|c| *c == vec![expected]), "{marked:?}");
    }

    #[test]
    fn an_incident_is_on_the_lane_under_its_samples() {
        let mut usage = vec![2.0; 30];
        usage.extend([80.0; 6]);
        usage.extend([2.0; 10]);
        let app = app(&usage);
        assert_eq!(app.history.incidents.len(), 1);
        let buf = render(&app, 120, 30);
        let lane = (0..30)
            .find(|y| buf[(2, *y)].symbol() == "i" && buf[(3, *y)].symbol() == "n")
            .expect("incident lane");
        // Three samples have to be high before the rule fires, so the incident
        // is four long: two columns, the first of which has its number.
        assert_eq!(columns_with(&buf, lane, "\u{2501}").len(), 1);
    }

    #[test]
    fn draws_at_any_size() {
        let mut app = app(&[60.0; 200]);
        for back in [0, 7, usize::MAX] {
            app.look_at(back);
            for (w, h) in [(20, 6), (40, 10), (80, 20), (150, 40), (300, 80)] {
                render(&app, w, h);
            }
        }
    }
}
