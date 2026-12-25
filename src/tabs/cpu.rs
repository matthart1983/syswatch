use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use crate::app::{App, Snapshot};
use crate::ui::mouse::Hit;
use crate::ui::{graph, palette as p, widgets::panel};

pub fn draw(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length((area.height / 3).max(8)),
            Constraint::Min(0),
        ])
        .split(area);

    draw_aggregate(f, v[0], app, snap);
    draw_per_core(f, v[1], app, snap);
}

fn draw_aggregate(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let block = panel("cpu, whole machine");
    let inner = block.inner(area);
    f.render_widget(block, area);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(70), Constraint::Percentage(30)])
        .split(inner);

    // Chart strip.
    let series = app.history.cpu.to_vec();
    let normalized: Vec<f32> = series.iter().map(|v| (v / 100.0).clamp(0.0, 1.0)).collect();

    let spark_area = Rect {
        x: cols[0].x,
        y: cols[0].y + 1,
        width: cols[0].width,
        height: cols[0].height.saturating_sub(2),
    };
    let win = app.window(series.len(), spark_area.width);
    let axis = Rect {
        y: spark_area.bottom(),
        height: 1,
        ..spark_area
    };
    app.hits.add(spark_area, Hit::Graph(series.len()));
    crate::ui::kit::clock_axis(f, app, axis, &win, series.len());
    graph::render(
        f,
        spark_area,
        &normalized,
        app.graph_style,
        p::brand(),
        app.graph_opts(),
    );

    // Counters panel.
    let mut counters = vec![
        kv("usage", format!("{:>5.1}%", snap.cpu.usage_pct), p::brand()),
        kv(
            "load",
            format!(
                "{:.2} / {:.2} / {:.2}",
                snap.cpu.load_1, snap.cpu.load_5, snap.cpu.load_15
            ),
            p::text_primary(),
        ),
        kv(
            "cores",
            format!("{}", snap.cpu.per_core.len()),
            p::text_primary(),
        ),
        kv("model", snap.host.cpu_model.clone(), p::text_muted()),
    ];
    // PSI: % of time ≥1 runnable task waited for a CPU — distinguishes
    // "busy but keeping up" from actual contention, which load average
    // alone can't.
    if let Some(psi) = &snap.pressure {
        counters.push(kv(
            "stall",
            format!("{:.1}% some (psi avg10)", psi.cpu_some),
            if psi.cpu_some >= 25.0 {
                p::status_warn()
            } else {
                p::text_primary()
            },
        ));
    }
    f.render_widget(
        Paragraph::new(counters).style(Style::default().bg(p::bg())),
        cols[1],
    );
}

/// Every core with its own history: which ones are busy, and for how long.
fn draw_per_core(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    use crate::ui::kit;
    let cores = &snap.cpu.per_core;
    let busiest = cores.iter().copied().fold(0.0, f32::max);
    let inner = kit::boxed(f, area, "each core", &format!("busiest {busiest:.0}%"));
    if inner.height == 0 || cores.is_empty() {
        return;
    }
    let per_col = inner.height as usize;
    let columns = cores.len().div_ceil(per_col) as u16;
    let w = inner.width / columns;
    for (i, pct) in cores.iter().enumerate() {
        let x = inner.x + (i / per_col) as u16 * w;
        let y = inner.y + (i % per_col) as u16;
        let color = if *pct >= 85.0 {
            p::status_error()
        } else if *pct >= 60.0 {
            p::status_warn()
        } else {
            p::status_good()
        };
        let end = (x + w).saturating_sub(2).max(x);
        kit::put_right(f, x, y, (x + 3).min(end), &i.to_string(), kit::muted());
        let fg = Style::default().fg(color).add_modifier(Modifier::BOLD);
        kit::put_right(f, x + 3, y, (x + 8).min(end), &format!("{pct:.0}%"), fg);
        let spark = Rect::new(x + 9, y, end.saturating_sub(x + 9), 1);
        if let Some(ring) = app.history.per_core.get(i).filter(|_| spark.width >= 4) {
            let series: Vec<f32> = ring.iter().map(|v| v / 100.0).collect();
            app.hits.add(spark, Hit::Graph(series.len()));
            graph::render(f, spark, &series, app.graph_style, color, app.graph_opts());
        }
    }
}

fn kv(k: &str, v: String, val_color: ratatui::style::Color) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{:<8}", k), Style::default().fg(p::text_muted())),
        Span::styled(v, Style::default().fg(val_color)),
    ])
}
