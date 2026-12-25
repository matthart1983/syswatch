//! The machine at a glance: what is busy, which programs, what was found.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    Frame,
};

use crate::app::{App, Snapshot, TabId};
use crate::collect::QuickSet;
use crate::insights::sensor_name;
use crate::programs;
use crate::tabs::incidents;
use crate::ui::mouse::Hit;
use crate::ui::{
    graph,
    kit::{self, left, right},
    palette as p,
    widgets::{human_bytes, human_rate},
};

pub fn draw(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let wide = area.width >= 110;
    let cpu_h = (area.height * 3 / 10).clamp(5, 14);
    let tile_h = (area.height / 5).clamp(4, 8);
    let [top, tiles, rest] = Layout::vertical([
        Constraint::Length(cpu_h),
        Constraint::Length(tile_h),
        Constraint::Min(0),
    ])
    .areas(area);

    let side = |r: Rect| -> [Rect; 2] {
        Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(if wide { area.width * 7 / 20 } else { 0 }),
        ])
        .areas(r)
    };
    let [cpu, cores] = side(top);
    app.hits.add(cpu, Hit::Tab(TabId::Cpu));
    draw_cpu(f, cpu, app, snap);
    draw_tiles(f, tiles, app, snap);
    let [progs, found] = side(rest);
    app.hits.add(progs, Hit::Tab(TabId::Procs));
    draw_programs(f, progs, app, snap);
    if wide {
        app.hits.add(cores, Hit::Tab(TabId::Cpu));
        draw_cores(f, cores, snap);
        app.hits.add(found, Hit::Tab(TabId::Insights));
        draw_findings(f, found, app);
    }
}

fn draw_cpu(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let len = app.history.cpu.len();
    let win = app.window(len, area.width.saturating_sub(4));
    let peak = app
        .history
        .cpu
        .iter()
        .enumerate()
        .skip(win.start)
        .take(win.end - win.start)
        .fold((0, 0.0f32), |m, (i, v)| if *v > m.1 { (i, *v) } else { m });
    let note = app
        .history
        .times
        .nth_back(len.saturating_sub(peak.0 + 1))
        .map(|t| format!("peak {:.0}% at {}", peak.1, kit::clock(*t)))
        .unwrap_or_default();
    let inner = kit::boxed(f, area, "2 cpu", &note);
    let x = kit::put(
        f,
        inner.x,
        inner.y,
        inner.right(),
        &format!("{:.0}%", snap.cpu.usage_pct),
        kit::bold(),
    );
    kit::put(
        f,
        x + 2,
        inner.y,
        inner.right(),
        &format!(
            "{:.1} of {} cores",
            snap.busy_cores(),
            snap.cpu.per_core.len()
        ),
        kit::muted(),
    );
    kit::put_right(f, x + 24, inner.y, inner.right(), "100%", kit::muted());
    let axis = u16::from(inner.height >= 4);
    let plot = Rect {
        y: inner.y + 1,
        height: inner.height.saturating_sub(1 + axis),
        ..inner
    };
    let series: Vec<f32> = app.history.cpu.iter().map(|v| v / 100.0).collect();
    graph::render(
        f,
        plot,
        &series,
        app.graph_style,
        p::brand(),
        app.graph_opts(),
    );
    if axis > 0 {
        let row = Rect {
            y: plot.bottom(),
            height: 1,
            ..inner
        };
        kit::clock_axis(f, app, row, &win, len);
    }
}

fn draw_cores(f: &mut Frame, area: Rect, snap: &Snapshot) {
    let cores = &snap.cpu.per_core;
    let busiest = cores.iter().copied().fold(0.0, f32::max);
    let inner = kit::boxed(f, area, "2 cores", &format!("busiest {busiest:.0}%"));
    if cores.is_empty() || inner.height == 0 {
        return;
    }
    // Down the columns, as few of them as the height allows.
    let per_col = inner.height as usize;
    let col_n = cores.len().div_ceil(per_col);
    let w = inner.width / col_n as u16;
    for (i, v) in cores.iter().enumerate() {
        let x = inner.x + (i / per_col) as u16 * w;
        let y = inner.y + (i % per_col) as u16;
        let color = level(*v, 60.0, 90.0);
        if w < 12 {
            // No room for a bar: the number alone, in its colour.
            kit::put_right(
                f,
                x,
                y,
                (x + w).saturating_sub(1),
                &format!("{v:.0}"),
                Style::default().fg(color),
            );
            continue;
        }
        kit::put_right(f, x, y, x + 3, &i.to_string(), kit::muted());
        let bar = Rect::new(x + 4, y, w - 10, 1);
        kit::meter(f, bar, v / 100.0, color);
        kit::put_right(
            f,
            bar.right(),
            y,
            x + w - 2,
            &format!("{v:.0}"),
            kit::plain(),
        );
    }
}

struct Tile {
    tab: TabId,
    title: &'static str,
    value: String,
    sub: String,
    series: Vec<f32>,
    color: Color,
}

fn draw_tiles(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let h = &app.history;
    let mem = &snap.mem;
    let mem_frac = mem.used_bytes as f32 / mem.total_bytes.max(1) as f32;
    let mut tiles = vec![Tile {
        tab: TabId::Memory,
        title: "3 memory",
        value: human_bytes(mem.used_bytes),
        sub: format!("of {}", human_bytes(mem.total_bytes)),
        series: h.mem.to_vec(),
        color: level(mem_frac * 100.0, 85.0, 95.0),
    }];
    // Swap earns a tile once it holds something: 0% of it is not news.
    if mem.swap_used_bytes >= 64 << 20 && area.width >= 100 {
        let total = mem.swap_total_bytes.max(1) as f32;
        tiles.push(Tile {
            tab: TabId::Memory,
            title: "3 swap",
            value: human_bytes(mem.swap_used_bytes),
            sub: format!("of {}", human_bytes(mem.swap_total_bytes)),
            series: h.swap.iter().map(|v| *v as f32 / total).collect(),
            color: p::status_warn(),
        });
    }
    let (series, _) = kit::rate_scale(app, h.io_rate.to_vec(), area.width / 4);
    tiles.push(Tile {
        tab: TabId::Disks,
        title: "4 disk",
        value: human_rate(snap.disk_io.read_rate + snap.disk_io.write_rate),
        sub: fullest(snap),
        series,
        color: p::brand(),
    });
    let (series, _) = kit::rate_scale(app, h.net_rate.to_vec(), area.width / 4);
    let (rx, tx) = snap
        .net
        .iter()
        .fold((0.0, 0.0), |a, i| (a.0 + i.rx_rate, a.1 + i.tx_rate));
    tiles.push(Tile {
        tab: TabId::Net,
        title: "9 net",
        value: format!("\u{2193} {}", human_rate(rx)),
        sub: format!("\u{2191} {}", human_rate(tx)),
        series,
        color: p::tx_rate(),
    });
    let gpu = snap.gpus.iter().filter_map(|g| g.util_pct).reduce(f32::max);
    if let Some(z) = snap.hottest_sensor() {
        let mut sub = sensor_name(&z.name);
        if let Some(w) = snap.power.system_power_w {
            sub += &format!("  {w:.0} W");
        }
        if let Some(r) = snap
            .power
            .fans
            .iter()
            .map(|f| f.rpm)
            .max()
            .filter(|r| *r > 0)
        {
            sub += &format!("  fans {r}");
        }
        tiles.push(Tile {
            tab: TabId::Power,
            title: "7 heat",
            value: format!("{:.0}\u{b0}", z.temp_c),
            sub,
            series: h.hottest.iter().map(|v| v / 100.0).collect(),
            color: level(z.temp_c, 85.0, 95.0),
        });
    }
    if let Some(g) = gpu.filter(|_| area.width >= 100 || tiles.len() < 4) {
        tiles.push(Tile {
            tab: TabId::Gpu,
            title: "6 gpu",
            value: format!("{g:.0}%"),
            sub: String::new(),
            series: h.gpu_util.iter().map(|v| v / 100.0).collect(),
            color: p::brand(),
        });
    }

    // In the order of the keys that open them.
    tiles.sort_by_key(|t| t.title);
    let n = tiles.len() as u32;
    let areas = Layout::horizontal((0..n).map(|_| Constraint::Ratio(1, n))).split(area);
    for (t, area) in tiles.iter().zip(areas.iter()) {
        app.hits.add(*area, Hit::Tab(t.tab));
        let inner = kit::boxed(f, *area, t.title, "");
        let x = kit::put(f, inner.x, inner.y, inner.right(), &t.value, kit::bold());
        // As many of the parts as fit, each whole: half a figure helps nobody.
        let mut x = x + 2;
        for part in t.sub.split("  ") {
            if x as usize + part.chars().count() > inner.right() as usize {
                break;
            }
            x = kit::put(f, x, inner.y, inner.right(), part, kit::muted()) + 2;
        }
        let plot = Rect {
            y: inner.y + 1,
            height: inner.height.saturating_sub(1),
            ..inner
        };
        graph::render(
            f,
            plot,
            &t.series,
            app.graph_style,
            t.color,
            app.graph_opts(),
        );
    }
}

/// The volume closest to full, which is the one worth a word.
fn fullest(snap: &Snapshot) -> String {
    snap.disks
        .iter()
        .filter(|d| d.total_bytes > 0 && !d.read_only)
        .max_by(|a, b| a.usage_pct.total_cmp(&b.usage_pct))
        .map(|d| format!("{} {:.0}% full", d.mount_point, d.usage_pct))
        .unwrap_or_default()
}

fn draw_programs(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let list = programs::group(&snap.procs);
    let note = format!(
        "{} processes in {} programs, by cpu",
        snap.procs.len(),
        list.len()
    );
    let inner = kit::boxed(f, area, "5 programs", &note);
    if inner.height < 2 {
        return;
    }
    let cols = [
        left("PROGRAM", 24),
        right("PROCS", 5),
        right("CPU%", 6),
        right("MEMORY", 9),
    ];
    let end = inner.right();
    let sx = kit::head(f, inner.x, inner.y, end, &cols);
    kit::put(f, sx, inner.y, end, "CPU HISTORY", kit::muted());
    let spark_w = end.saturating_sub(sx);
    let win = app.session_window(spark_w);
    let mut y = inner.y + 1;
    let rows = inner.height as usize - 1;
    let shown: QuickSet<&str> = list.iter().take(rows).map(|g| g.name.as_str()).collect();
    let series =
        app.history
            .proc_series(&win, |t| shown.get(t.name.as_str()).copied(), |t| t.cpu_pct);
    let top = kit::top_of(
        list.iter()
            .take(rows)
            .filter_map(|g| series.get(g.name.as_str())),
        100.0,
    );
    let mut unlisted = programs::unlisted(snap);
    for g in &list {
        if unlisted.as_ref().is_some_and(|u| u.cpu_pct > g.cpu_pct) {
            if let Some(u) = unlisted.take().filter(|_| y < inner.bottom()) {
                draw_unlisted(f, inner, y, sx, &u);
                y += 1;
            }
        }
        if y >= inner.bottom() {
            break;
        }
        let v = [
            (g.name.clone(), kit::plain()),
            (g.pids.len().to_string(), kit::muted()),
            (kit::cpu_or_blank(g.cpu_pct), kit::plain()),
            (human_bytes(g.mem), kit::muted()),
        ];
        kit::row(f, inner.x, y, end, &cols, &v);
        kit::spark(
            f,
            app,
            Rect::new(sx, y, spark_w, 1),
            series.get(g.name.as_str()),
            &win,
            top,
            p::brand(),
        );
        y += 1;
    }
}

/// The row for CPU use that no process on the list accounts for.
fn draw_unlisted(f: &mut Frame, inner: Rect, y: u16, detail_x: u16, u: &programs::Unlisted) {
    kit::put(f, inner.x, y, inner.right(), u.label, kit::muted());
    kit::put_right(
        f,
        inner.x + 24,
        y,
        detail_x - 13,
        &format!("{:.0}", u.cpu_pct),
        kit::plain().fg(p::status_warn()),
    );
    kit::put(f, detail_x, y, inner.right(), &u.detail, kit::muted());
}

fn draw_findings(f: &mut Frame, area: Rect, app: &App) {
    let now = app.displayed_findings();
    let note = match now.len() {
        0 => "none".to_string(),
        n => n.to_string(),
    };
    let inner = kit::boxed(f, area, "- findings", &note);
    let end = inner.right();
    let mut y = inner.y;
    if now.is_empty() && y < inner.bottom() {
        kit::put(
            f,
            inner.x,
            y,
            end,
            "\u{2713} nothing needs you",
            Style::default().fg(p::status_good()),
        );
        y += 1;
    }
    for i in now {
        if y >= inner.bottom() {
            return;
        }
        let color = Style::default().fg(kit::severity_color(i.severity));
        let x = kit::put(f, inner.x, y, end, "\u{258c}", color);
        kit::put(f, x, y, end, &i.title, kit::plain());
        y += 1;
        if let Some(b) = i.body.first().filter(|_| y < inner.bottom()) {
            kit::put(f, x, y, end, b, kit::muted());
            y += 1;
        }
    }
    let here = app.history.tick_at(app.scrub_offset);
    let mut rest = incidents::newest_first(app)
        .filter(|(_, i)| !i.contains(here))
        .peekable();
    if rest.peek().is_some() && y + 3 < inner.bottom() {
        kit::put(f, inner.x, y + 1, end, "also in this session", kit::muted());
        let list = Rect {
            y: y + 2,
            height: inner.bottom() - y - 2,
            ..inner
        };
        incidents::draw_list(f, list, app, rest, None);
    }
}

fn level(v: f32, warn: f32, crit: f32) -> Color {
    if v >= crit {
        p::status_error()
    } else if v >= warn {
        p::status_warn()
    } else {
        p::brand()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::{MemTick, ProcTick};
    use ratatui::{backend::TestBackend, Terminal};

    fn text(snap: Snapshot, w: u16, h: u16) -> String {
        let mut app = App::new(
            crate::app::TabId::Overview,
            crate::config::SyswatchConfig::default(),
        );
        app.ingest(snap.clone());
        app.ingest(snap);
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, f.area(), &app, app.displayed_snap().unwrap()))
            .unwrap();
        t.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    fn snap(swap: u64) -> Snapshot {
        Snapshot {
            mem: MemTick {
                total_bytes: 16 << 30,
                used_bytes: 4 << 30,
                swap_total_bytes: 8 << 30,
                swap_used_bytes: swap,
                ..Default::default()
            },
            procs: (1..4)
                .map(|pid| ProcTick {
                    pid,
                    name: "rustc".into(),
                    cpu_pct: 30.0,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn swap_has_a_tile_only_while_it_holds_something() {
        assert!(!text(snap(0), 150, 40).contains("3 swap"));
        assert!(text(snap(1 << 30), 150, 40).contains("3 swap"));
    }

    #[test]
    fn processes_of_a_program_share_a_row() {
        let s = text(snap(0), 80, 24);
        assert_eq!(s.matches("rustc").count(), 1, "{s}");
        assert!(s.contains("90.0"), "{s}");
    }

    #[test]
    fn draws_at_any_size() {
        for (w, h) in [(20, 4), (60, 12), (109, 20), (110, 60), (300, 80)] {
            text(snap(1 << 30), w, h);
        }
    }
}
