//! How full the memory is, what fills it, and which programs hold it.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    widgets::Paragraph,
    Frame,
};

use crate::app::{App, Snapshot};
use crate::collect::{MemTick, ProcTick, QuickSet};
use crate::programs::{self, mem_of};
use crate::ui::mouse::Hit;
use crate::ui::{
    graph,
    kit::{self, left, right},
    palette as p,
    widgets::human_bytes,
};

pub fn draw(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let parts_h = if area.height >= 20 { 6 } else { 0 };
    let hist_h = (area.height / 3).clamp(5, 16);
    let [hist, parts, table] = Layout::vertical([
        Constraint::Length(hist_h),
        Constraint::Length(parts_h),
        Constraint::Min(0),
    ])
    .areas(area);
    draw_history(f, hist, app, snap);
    if parts_h > 0 {
        draw_parts(f, parts, snap);
    }
    draw_programs(f, table, app, snap);
}

fn draw_history(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let mem = &snap.mem;
    let note = format!("{} total", human_bytes(mem.total_bytes));
    let inner = kit::boxed(f, area, "memory", &note);
    let frac = mem.used_bytes as f32 / mem.total_bytes.max(1) as f32;
    let color = if frac >= 0.95 {
        p::status_error()
    } else if frac >= 0.85 {
        p::status_warn()
    } else {
        p::status_good()
    };
    let end = inner.right();
    let mut x = kit::put(
        f,
        inner.x,
        inner.y,
        end,
        &format!("{} used", human_bytes(mem.used_bytes)),
        kit::bold(),
    );
    let mut facts = vec![format!("{} available", human_bytes(mem.available_bytes))];
    // Swap that doesn't exist needs no words (issue #12).
    if mem.swap_total_bytes > 0 {
        facts.push(format!(
            "swap {} of {}",
            human_bytes(mem.swap_used_bytes),
            human_bytes(mem.swap_total_bytes)
        ));
    }
    // Stall time is the honest pressure signal: memory can be nearly full
    // while nothing waits for it, and the other way round.
    if let Some(psi) = &snap.pressure {
        facts.push(format!(
            "programs wait for memory {:.0}% of the time",
            psi.mem_some
        ));
    }
    for fact in facts {
        x = kit::put(f, x + 3, inner.y, end, &fact, kit::muted());
    }
    let plot = Rect {
        y: inner.y + 1,
        height: inner.height.saturating_sub(2),
        ..inner
    };
    let series = app.history.mem.to_vec();
    app.hits.add(plot, Hit::Graph(series.len()));
    graph::render(f, plot, &series, app.graph_style, color, app.graph_opts());
    let win = app.window(series.len(), plot.width);
    let axis = Rect {
        y: plot.bottom(),
        height: 1,
        ..plot
    };
    kit::clock_axis(f, app, axis, &win, series.len());
}

/// All of the memory split into parts that add up to it. `held` is what the
/// processes hold together.
fn parts(mem: &MemTick, held: u64) -> Vec<(&'static str, u64)> {
    let used = mem.total_bytes.saturating_sub(mem.available_bytes);
    let shared = mem.shmem_bytes.unwrap_or(0).min(used);
    // Where only RSS is known, shared pages count once per process and the sum
    // can pass what is in use.
    let programs = held.min(used - shared);
    let mut out = vec![("programs", programs)];
    if mem.shmem_bytes.is_some() {
        out.push(("files in memory and shared", shared));
    }
    out.push(("kernel and other", used - shared - programs));
    out.push(("available", mem.total_bytes - used));
    out
}

fn draw_parts(f: &mut Frame, area: Rect, snap: &Snapshot) {
    let held = snap.procs.iter().map(mem_of).sum();
    let parts = parts(&snap.mem, held);
    let inner = kit::boxed(f, area, "breakdown", "");
    let total = snap.mem.total_bytes.max(1);
    let colors: [Color; 3] = [p::status_good(), p::status_warn(), p::tx_rate()];
    // Column boundaries from the running sum, so rounding never leaves a gap.
    let mut done = 0u64;
    let col = |b: u64| inner.x + (b as u128 * inner.width as u128 / total as u128) as u16;
    let mut lx = inner.x;
    for (i, (name, bytes)) in parts.iter().enumerate() {
        let color = match i + 1 == parts.len() {
            true => p::border(),
            false => colors[i % colors.len()],
        };
        let style = Style::default().fg(color);
        for x in col(done)..col(done + bytes) {
            for y in [inner.y, inner.y + 1] {
                kit::put(f, x, y, inner.right(), "\u{2588}", style);
            }
        }
        done += bytes;
        let y = inner.y + 2;
        lx = kit::put(f, lx, y, inner.right(), "\u{25a0} ", style);
        lx = kit::put(f, lx, y, inner.right(), name, kit::muted());
        lx = kit::put(
            f,
            lx + 1,
            y,
            inner.right(),
            &human_bytes(*bytes),
            kit::plain(),
        ) + 3;
    }
    let shared = snap.mem.shmem_bytes.unwrap_or(0);
    if shared >= total / 10 {
        kit::put(
            f,
            inner.x,
            inner.y + 3,
            inner.right(),
            "Files in /tmp and /dev/shm stay in memory until they are deleted; no program holds them.",
            kit::muted(),
        );
    }
}

fn draw_programs(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let filter = app.filter_active.as_deref();
    let procs = filtered_procs(&snap.procs, filter);
    let mut list = programs::group(procs.iter().copied());
    list.sort_by(|a, b| b.mem.cmp(&a.mem).then_with(|| a.name.cmp(&b.name)));
    let exact = snap
        .procs
        .iter()
        .any(|p| p.mem_pss.is_some() || p.mem_footprint.is_some());
    let note = match filter {
        Some(text) => format!(
            "{} of {}   filter \"{text}\"",
            procs.len(),
            snap.procs.len()
        ),
        // Other users' processes only show RSS without root.
        None if exact => "shared pages counted once where they can be read".into(),
        None => "resident memory; shared pages count in every process".into(),
    };
    let inner = kit::boxed(f, area, "programs", &note);
    let end = inner.right();
    let mut y = inner.y;
    if app.filter_input {
        f.render_widget(
            Paragraph::new(crate::ui::widgets::filter_input_line(&app.filter_buf)),
            Rect { height: 1, ..inner },
        );
        y += 1;
    }
    if y >= inner.bottom() {
        return;
    }
    let mut cols = vec![left("PROGRAM", 24), right("PROCS", 5), right("MEMORY", 9)];
    let private = list.iter().any(|g| g.private.is_some());
    // Only for a program with a single process: the peaks of several were not
    // at the same moment, so neither their sum nor the highest is the program's.
    let peak_of = |g: &programs::Program| g.peak.filter(|_| g.pids.len() == 1);
    let peak = list.iter().any(|g| peak_of(g).is_some()) && inner.width >= 90;
    if private {
        cols.push(right("FREED ON EXIT", 13));
    }
    if peak {
        cols.push(right("PEAK", 9));
    }
    let sx = kit::head(f, inner.x, y, end, &cols);
    kit::put(f, sx, y, end, "MEMORY HISTORY", kit::muted());
    y += 1;
    let win = app.session_window(end.saturating_sub(sx));
    let fit = inner.bottom().saturating_sub(y) as usize;
    let shown: QuickSet<&str> = list.iter().take(fit).map(|g| g.name.as_str()).collect();
    let series = app.history.proc_series(
        &win,
        |t| shown.get(t.name.as_str()).copied(),
        |t| mem_of(t) as f32,
    );
    let on_screen = list.iter().take(fit);
    let top = kit::top_of(on_screen.filter_map(|g| series.get(g.name.as_str())), 1.0);
    for g in list.iter().take(fit) {
        let opt = |v: Option<u64>| (v.map(human_bytes).unwrap_or_default(), kit::muted());
        let mut v = vec![
            (g.name.clone(), kit::plain()),
            (g.pids.len().to_string(), kit::muted()),
            (human_bytes(g.mem), kit::plain()),
        ];
        if private {
            v.push(opt(g.private));
        }
        if peak {
            v.push(opt(peak_of(g)));
        }
        kit::row(f, inner.x, y, end, &cols, &v);
        let shown = series.get(g.name.as_str());
        let area = Rect::new(sx, y, end.saturating_sub(sx), 1);
        kit::spark(f, app, area, shown, &win, top, p::status_good());
        y += 1;
    }
}

/// Narrow the process list by the shared filter, preserving input order —
/// the breakdown does its own memory-weighted sort afterwards, so unlike
/// the Procs tab this must not impose one.
fn filtered_procs<'a>(
    procs: impl IntoIterator<Item = &'a ProcTick>,
    filter: Option<&str>,
) -> Vec<&'a ProcTick> {
    let needle = filter.map(|s| s.to_lowercase());
    procs
        .into_iter()
        .filter(|p| match needle.as_deref() {
            None => true,
            Some(n) => crate::tabs::procs::proc_matches(p, n),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, name: &str, cmd: &str, user: &str, rss: u64) -> ProcTick {
        ProcTick {
            pid,
            name: name.into(),
            cmd: cmd.into(),
            user: user.into(),
            mem_rss: rss,
            ..Default::default()
        }
    }

    fn fixture() -> Vec<ProcTick> {
        vec![
            proc(1, "kernel_task", "", "root", 900),
            proc(
                2,
                "Chrome Helper",
                "/Applications/Chrome --renderer",
                "matt",
                500,
            ),
            proc(3, "postgres", "postgres: writer", "postgres", 300),
        ]
    }

    fn names<T: std::borrow::Borrow<ProcTick>>(v: &[T]) -> Vec<&str> {
        v.iter().map(|p| p.borrow().name.as_str()).collect()
    }

    // ── filter (issue #20) ──────────────────────────────────────────────

    #[test]
    fn no_filter_keeps_every_proc() {
        assert_eq!(filtered_procs(&fixture(), None).len(), 3);
    }

    #[test]
    fn filter_matches_name_cmd_or_user_case_insensitively() {
        assert_eq!(
            names(&filtered_procs(&fixture(), Some("CHROME"))),
            ["Chrome Helper"]
        );
        assert_eq!(
            names(&filtered_procs(&fixture(), Some("renderer"))),
            ["Chrome Helper"]
        );
        assert_eq!(
            names(&filtered_procs(&fixture(), Some("root"))),
            ["kernel_task"]
        );
    }

    /// The breakdown re-sorts by footprint/PSS/RSS afterwards, so the
    /// filter must leave input order alone — imposing the Procs tab's
    /// sort here would silently reorder the memory ranking.
    #[test]
    fn filter_preserves_input_order() {
        let all = fixture();
        let out = filtered_procs(&all, Some("e"));
        assert_eq!(names(&out), ["kernel_task", "Chrome Helper", "postgres"]);
    }

    #[test]
    fn filter_with_no_matches_is_empty() {
        assert!(filtered_procs(&fixture(), Some("zzz")).is_empty());
    }

    #[test]
    fn the_parts_add_up_to_all_of_the_memory() {
        let mut mem = MemTick {
            total_bytes: 100,
            available_bytes: 40,
            shmem_bytes: Some(20),
            ..Default::default()
        };
        let sum = |v: &[(&str, u64)]| v.iter().map(|p| p.1).sum::<u64>();
        let v = parts(&mem, 25);
        assert_eq!(sum(&v), 100);
        assert_eq!((v[0].1, v[1].1, v[2].1), (25, 20, 15));
        // RSS sums can exceed what is in use.
        assert_eq!(sum(&parts(&mem, 500)), 100);
        mem.shmem_bytes = None;
        assert_eq!(parts(&mem, 25).len(), 3);
    }
}
