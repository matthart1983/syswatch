//! Processes, grouped by program or one per row, at the displayed moment.

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use crate::app::{App, ProcSort, Snapshot};
use crate::collect::{ProcTick, QuickSet};
use crate::programs::{self, Program, Unlisted};
use crate::ui::mouse::Hit;
use crate::ui::{
    graph,
    kit::{self, left, right, Col},
    palette as p,
    widgets::{human_bytes, human_rate, mem_pct},
};

/// What a row stands for, stable while the table re-sorts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKey {
    Program(String),
    Pid(u32),
    Unlisted,
}

#[derive(Debug, Clone)]
pub enum Row {
    /// Several processes of one name; `ended` counts those gone since the
    /// session began.
    Program {
        program: Program,
        ended: usize,
        open: bool,
    },
    Process {
        tick: Box<ProcTick>,
        nested: bool,
        /// Last sample it was in, once it has ended.
        last_seen: Option<SystemTime>,
    },
    Unlisted(Unlisted),
}

impl Row {
    pub fn key(&self) -> RowKey {
        match self {
            Row::Program { program, .. } => RowKey::Program(program.name.clone()),
            Row::Process { tick, .. } => RowKey::Pid(tick.pid),
            Row::Unlisted(_) => RowKey::Unlisted,
        }
    }
}

/// Snapshots looked through for processes that have ended. A replay can hold
/// a day of them.
const ENDED_WITHIN: usize = 360;
/// Ended rows listed under a program.
const MAX_ENDED: usize = 12;

/// Processes seen earlier in the session that are gone at the displayed
/// moment, with their last sample.
fn ended<'a>(app: &'a App, snap: &Snapshot) -> Vec<(&'a ProcTick, SystemTime)> {
    let mut seen: QuickSet<u32> = snap.procs.iter().map(|p| p.pid).collect();
    let mut out = Vec::new();
    for back in 1..=ENDED_WITHIN {
        let Some(s) = app.history.session.nth_back(app.scrub_offset + back) else {
            break;
        };
        for p in &s.procs {
            if seen.insert(p.pid) {
                out.push((p, s.t));
            }
        }
    }
    out
}

/// The table's rows in the order they are drawn. The key handler moves over
/// this same list, so the cursor can't land on something that isn't there.
pub fn rows(app: &App, snap: &Snapshot) -> Vec<Row> {
    let filter = app.filter_active.as_deref();
    let needle = filter.map(str::to_lowercase);
    let matches = |t: &ProcTick| needle.as_deref().is_none_or(|n| proc_matches(t, n));
    let live = |t: &ProcTick, nested| Row::Process {
        tick: Box::new(t.clone()),
        nested,
        last_seen: None,
    };

    let sorted = filtered_sorted(&snap.procs, app.proc_sort, filter);
    let mut out: Vec<Row> = Vec::new();
    if app.proc_grouped {
        let mut gone: HashMap<&str, Vec<(&ProcTick, SystemTime)>> = HashMap::new();
        for (t, at) in ended(app, snap) {
            if matches(t) {
                gone.entry(t.name.as_str()).or_default().push((t, at));
            }
        }
        let mut programs = programs::group(sorted.iter().copied());
        sort_programs(&mut programs, app.proc_sort);
        let listed: HashSet<String> = programs.iter().map(|p| p.name.clone()).collect();

        // Programs that are gone altogether, if they mattered while they ran.
        let mut past: Vec<Program> = gone
            .iter()
            .filter(|(name, _)| !listed.contains(**name))
            .map(|(name, list)| (name, programs::group(list.iter().map(|(t, _)| *t))))
            .filter_map(|(_, mut g)| g.pop())
            .filter(|g| g.cpu_pct >= 10.0 || g.mem >= 100 << 20)
            .collect();
        sort_programs(&mut past, app.proc_sort);
        past.truncate(MAX_ENDED);
        for g in &mut past {
            // It uses nothing now; the history column tells the rest.
            *g = Program {
                name: std::mem::take(&mut g.name),
                user: g.user.take(),
                started: g.started,
                ..Default::default()
            };
        }

        for g in programs.into_iter().chain(past) {
            let mut dead = gone.remove(g.name.as_str()).unwrap_or_default();
            if g.pids.len() == 1 && dead.is_empty() {
                out.extend(
                    sorted
                        .iter()
                        .find(|t| t.pid == g.pids[0])
                        .map(|t| live(t, false)),
                );
                continue;
            }
            let open = app.proc_open.contains(&g.name);
            let pids: HashSet<u32> = g.pids.iter().copied().collect();
            out.push(Row::Program {
                program: g,
                ended: dead.len(),
                open,
            });
            if open {
                out.extend(
                    sorted
                        .iter()
                        .filter(|t| pids.contains(&t.pid))
                        .map(|t| live(t, true)),
                );
                dead.sort_by_key(|(t, at)| std::cmp::Reverse((*at, t.pid)));
                out.extend(
                    dead.into_iter()
                        .take(MAX_ENDED)
                        .map(|(t, at)| Row::Process {
                            tick: Box::new(t.clone()),
                            nested: true,
                            last_seen: Some(at),
                        }),
                );
            }
        }
    } else {
        out.extend(sorted.iter().map(|t| live(t, false)));
    }

    if filter.is_none() && app.proc_sort == ProcSort::Cpu {
        if let Some(u) = programs::unlisted(snap) {
            // In rank, but only between top-level rows.
            let at = out
                .iter()
                .position(|r| match r {
                    Row::Program { program, .. } => program.cpu_pct < u.cpu_pct,
                    Row::Process { tick, nested, .. } => !nested && tick.cpu_pct < u.cpu_pct,
                    Row::Unlisted(_) => false,
                })
                .unwrap_or(out.len());
            out.insert(at, Row::Unlisted(u));
        }
    }
    out
}

/// The row the cursor is on: the chosen process or program wherever it has
/// moved to, and the program of a process that has been folded away.
pub fn selected(app: &App, rows: &[Row]) -> usize {
    let last = rows.len().saturating_sub(1);
    let Some(key) = &app.proc_key else {
        return app.proc_sel.min(last);
    };
    rows.iter()
        .position(|r| r.key() == *key)
        .or_else(|| {
            rows.iter().position(|r| match (r, key) {
                (Row::Program { program, .. }, RowKey::Pid(pid)) => program.pids.contains(pid),
                (Row::Process { tick, nested, .. }, RowKey::Program(name)) => {
                    !nested && tick.name == *name
                }
                _ => false,
            })
        })
        .unwrap_or(app.proc_sel.min(last))
}

fn sort_programs(list: &mut [Program], key: ProcSort) {
    let io = |p: &Program| p.io_read + p.io_write;
    let net = |p: &Program| p.net_rx.unwrap_or(0.0) + p.net_tx.unwrap_or(0.0);
    match key {
        // `group` already ranks by cpu, then memory.
        ProcSort::Cpu => {}
        ProcSort::Rss => list.sort_by_key(|p| std::cmp::Reverse(p.mem)),
        ProcSort::Io => list.sort_by(|a, b| io(b).total_cmp(&io(a))),
        ProcSort::Start => list.sort_by_key(|p| std::cmp::Reverse(p.started)),
        ProcSort::Name => list.sort_by_key(|p| p.name.to_lowercase()),
        ProcSort::Gpu => list.sort_by(|a, b| {
            b.gpu_pct
                .unwrap_or(0.0)
                .total_cmp(&a.gpu_pct.unwrap_or(0.0))
        }),
        ProcSort::Net => list.sort_by(|a, b| net(b).total_cmp(&net(a))),
    }
}

pub fn draw(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let rows = rows(app, snap);
    let sel = selected(app, &rows);
    // The detail pane gives way on a short terminal, and `d` hides it
    // (issue #13).
    let detail = if app.proc_show_detail && area.height >= 24 {
        9
    } else {
        0
    };
    let [table, below] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(detail)]).areas(area);
    draw_table(f, table, app, snap, &rows, sel);
    if detail > 0 {
        draw_detail(f, below, app, snap, rows.get(sel));
    }
}

const NAME_W: u16 = 24;

/// Columns in the order they are given up when the terminal is narrow:
/// program, CPU and memory always stay (issue #11 was a header that drifted
/// from its cells, so both come from this one list).
struct Columns {
    before: Vec<Col>,
    after: Vec<Col>,
    user: bool,
    disk: bool,
    net: bool,
    gpu: bool,
    spark: u16,
    command: bool,
}

impl Columns {
    fn new(width: u16, snap: &Snapshot) -> Self {
        let has_net = snap.procs.iter().any(|p| p.net_rx_rate.is_some());
        let has_gpu = snap
            .procs
            .iter()
            .any(|p| p.gpu_pct.is_some() || p.gpu_mem_bytes.is_some());
        // The marker column, name, pid, cpu, memory and a history worth having.
        let mut room = width as i32 - 2 - (NAME_W as i32 + 2) - 9 - 8 - 11 - 16;
        let mut take = |w: i32, want: bool| {
            let ok = want && room >= w;
            if ok {
                room -= w;
            }
            ok
        };
        let disk = take(11, true);
        let user = take(12, true);
        let gpu = take(7, has_gpu);
        let net = take(11, has_net);
        let command = take(24, true);
        let mut before = vec![left("PROGRAM", NAME_W), right("PID", 7)];
        if user {
            before.push(left("USER", 10));
        }
        before.push(right("CPU%", 6));
        let mut after = vec![right("MEMORY", 9)];
        if disk {
            after.push(right("DISK/s", 9));
        }
        if net {
            // `~` marks the connection-count estimate; measured rates
            // (nettop on macOS) render unmarked.
            after.push(right(
                if snap.net_rates_estimated {
                    "~NET/s"
                } else {
                    "NET/s"
                },
                9,
            ));
        }
        if gpu {
            after.push(right("GPU%", 5));
        }
        let rest = (width as i32 - 2 - kit::width(&before) as i32 - kit::width(&after) as i32)
            .max(0) as u16;
        let spark = if command {
            (rest * 3 / 5).min(120)
        } else {
            rest
        };
        Self {
            before,
            after,
            user,
            disk,
            net,
            gpu,
            spark: spark.saturating_sub(2),
            command,
        }
    }
}

fn draw_table(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot, rows: &[Row], sel: usize) {
    let shown = rows
        .iter()
        .filter(|r| !matches!(r, Row::Unlisted(_)))
        .count();
    let mut note = match app.filter_active.as_deref() {
        Some(text) => format!(
            "{} of {}   filter \"{text}\"",
            filtered_sorted(&snap.procs, app.proc_sort, Some(text)).len(),
            snap.procs.len()
        ),
        None => format!("{}", snap.procs.len()),
    };
    if app.proc_grouped {
        note += &format!(" in {shown} rows");
    }
    note += &format!("   sort {} \u{25bc}", app.proc_sort.label());
    let inner = kit::boxed(f, area, "processes", &note);
    let mut y = inner.y;
    let end = inner.right();
    if app.filter_input {
        f.render_widget(
            Paragraph::new(crate::ui::widgets::filter_input_line(&app.filter_buf)),
            Rect {
                y,
                height: 1,
                ..inner
            },
        );
        y += 1;
    }
    if y >= inner.bottom() {
        return;
    }

    let cols = Columns::new(inner.width, snap);
    let x0 = inner.x + 2;
    let sx = kit::head(f, x0, y, end, &cols.before);
    kit::put(f, sx, y, end, "CPU HISTORY", kit::muted());
    let ax = sx + cols.spark + 2;
    let cx = kit::head(f, ax, y, end, &cols.after);
    if cols.command {
        kit::put(f, cx, y, end, "COMMAND", kit::muted());
    }
    y += 1;

    let win = app.session_window(cols.spark);
    let visible = inner.bottom().saturating_sub(y) as usize;
    let first = sel.saturating_sub(visible.saturating_sub(1));
    let on_screen = || rows.iter().enumerate().skip(first).take(visible);
    let mut names: QuickSet<&str> = QuickSet::default();
    let mut pids: QuickSet<u32> = QuickSet::default();
    for (_, r) in on_screen() {
        match r {
            Row::Program { program, .. } => {
                names.insert(&program.name);
            }
            Row::Process { tick, .. } => {
                pids.insert(tick.pid);
            }
            Row::Unlisted(_) => {}
        }
    }
    let cpu = |p: &ProcTick| p.cpu_pct;
    let by_name = app
        .history
        .proc_series(&win, |p| names.get(p.name.as_str()).copied(), cpu);
    let by_pid = app
        .history
        .proc_series(&win, |p| pids.get(&p.pid).copied(), cpu);
    let series = |r: &Row| match r {
        Row::Program { program, .. } => by_name.get(program.name.as_str()),
        Row::Process { tick, .. } => by_pid.get(&tick.pid),
        Row::Unlisted(_) => None,
    };
    let top = kit::top_of(on_screen().filter_map(|(_, r)| series(r)), 100.0);

    for (i, r) in on_screen() {
        app.hits.add(
            Rect {
                y,
                height: 1,
                ..inner
            },
            Hit::Proc(i),
        );
        if i == sel {
            kit::select(
                f,
                Rect {
                    height: 1,
                    y,
                    ..inner
                },
                y,
            );
        }
        if let Row::Unlisted(u) = r {
            let x = kit::put(f, x0, y, end, u.label, kit::muted());
            let cpu_end = sx - 2;
            kit::put_right(
                f,
                x + 1,
                y,
                cpu_end,
                &format!("{:.0}", u.cpu_pct),
                kit::plain().fg(p::status_warn()),
            );
            kit::put(f, sx, y, end, &u.detail, kit::muted());
            y += 1;
            continue;
        }
        draw_row(f, inner, x0, y, app, r, &cols);
        kit::spark(
            f,
            app,
            Rect::new(sx, y, cols.spark, 1),
            series(r),
            &win,
            top,
            p::brand(),
        );
        y += 1;
    }
}

fn draw_row(f: &mut Frame, inner: Rect, x0: u16, y: u16, app: &App, r: &Row, cols: &Columns) {
    let end = inner.right();
    // One set of figures for a program and a process.
    let (name, id, g, last_seen, command) = match r {
        Row::Unlisted(_) => return,
        Row::Program {
            program,
            ended,
            open,
        } => {
            let mark = if *open { "\u{25be}" } else { "\u{25b8}" };
            kit::put(f, inner.x, y, end, mark, Style::default().fg(p::key_hint()));
            let count = program.pids.len();
            let command = match (count, *ended) {
                (0, e) => format!("ended, {e} seen"),
                (n, 0) => format!("{n} processes"),
                (n, e) => format!("{n} running, {e} ended"),
            };
            let id = if count == 0 {
                String::new()
            } else {
                format!("\u{d7}{count}")
            };
            (program.name.clone(), id, program.clone(), None, command)
        }
        Row::Process {
            tick,
            nested,
            last_seen,
        } => {
            let g = programs::group([&**tick]).remove(0);
            let name = if *nested {
                format!("  {}", tick.name)
            } else {
                tick.name.clone()
            };
            let command = match last_seen {
                Some(at) => format!("last seen {}", kit::clock(*at)),
                None if tick.cmd.is_empty() => tick.name.clone(),
                None => tick.cmd.clone(),
            };
            (name, tick.pid.to_string(), g, *last_seen, command)
        }
    };
    let gone = last_seen.is_some() || g.pids.is_empty();
    let dim = |s: Style| if gone { s.fg(p::text_muted()) } else { s };
    let cpu_style = match r {
        Row::Process { tick, .. } if tick.state == 'Z' => kit::plain().fg(p::status_error()),
        _ if g.cpu_pct >= 90.0 => kit::plain().fg(p::status_warn()),
        _ => kit::plain(),
    };
    let cpu = match r {
        _ if gone => "ended".to_string(),
        Row::Process { tick, .. } if tick.state == 'Z' => "zombie".into(),
        _ => kit::cpu_or_blank(g.cpu_pct),
    };
    let mut v = vec![(name, dim(kit::plain())), (id, kit::muted())];
    if cols.user {
        v.push((
            g.user.clone().unwrap_or_else(|| "several".into()),
            kit::muted(),
        ));
    }
    v.push((cpu, dim(cpu_style)));
    let sx = kit::row(f, x0, y, end, &cols.before, &v);

    let mem = if g.mem == 0 {
        String::new()
    } else {
        human_bytes(g.mem)
    };
    let mut v = vec![(mem, dim(kit::plain()))];
    let live = |v: f64| {
        if gone {
            String::new()
        } else {
            kit::rate_or_blank(v)
        }
    };
    if cols.disk {
        v.push((live(g.io_read + g.io_write).replace("/s", ""), kit::plain()));
    }
    if cols.net {
        let net = g.net_rx.unwrap_or(0.0) + g.net_tx.unwrap_or(0.0);
        v.push((live(net).replace("/s", ""), kit::plain()));
    }
    if cols.gpu {
        let pct = g.gpu_pct.filter(|v| !gone && *v >= 0.5);
        v.push((
            pct.map(|v| format!("{v:.0}")).unwrap_or_default(),
            kit::plain(),
        ));
    }
    let cx = kit::row(f, sx + cols.spark + 2, y, end, &cols.after, &v);
    if cols.command {
        kit::put(f, cx, y, end, &command, kit::muted());
    }
    let _ = app;
}

/// What the cursor is on, in full, beside its history.
fn draw_detail(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot, row: Option<&Row>) {
    let total_mem = snap.mem.total_bytes.max(1);
    let (title, note, lines) = match row {
        None => {
            kit::boxed(f, area, "details", "");
            return;
        }
        Some(Row::Unlisted(u)) => (
            u.label.to_string(),
            "",
            vec![
                kv(
                    "cpu",
                    format!("{:.1} cores, {}", u.cpu_pct / 100.0, u.detail),
                    p::text_primary(),
                ),
                kv(
                    "why",
                    "The process list is read every few seconds.".into(),
                    p::text_muted(),
                ),
                kv(
                    "",
                    "These came and went in between.".into(),
                    p::text_muted(),
                ),
            ],
        ),
        Some(Row::Program { program, ended, .. }) => (
            program.name.clone(),
            "all its processes together",
            program_lines(program, *ended),
        ),
        Some(Row::Process {
            tick, last_seen, ..
        }) => (
            format!("{} {}", tick.name, tick.pid),
            "stays on this process",
            process_lines(snap, tick, *last_seen, total_mem),
        ),
    };
    let inner = kit::boxed(f, area, &title, note);
    let graph_w = if inner.width >= 110 {
        inner.width / 2
    } else {
        0
    };
    let [text, _, right] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(if graph_w > 0 { 2 } else { 0 }),
        Constraint::Length(graph_w),
    ])
    .areas(inner);
    f.render_widget(Paragraph::new(lines), text);
    if graph_w == 0 {
        return;
    }
    let win = app.session_window(graph_w);
    let shown = match row {
        Some(Row::Program { program, .. }) => {
            let name = program.name.as_str();
            app.history
                .proc_series(&win, |t| (t.name == name).then_some(()), |t| t.cpu_pct)
                .remove(&())
        }
        Some(Row::Process { tick, .. }) => app
            .history
            .proc_series(&win, |t| (t.pid == tick.pid).then_some(()), |t| t.cpu_pct)
            .remove(&()),
        _ => None,
    };
    let Some(shown) = shown else {
        return;
    };
    let top = kit::top_of(std::iter::once(&shown), 100.0);
    kit::put(f, right.x, right.y, right.right(), "cpu", kit::muted());
    kit::put_right(
        f,
        right.x + 4,
        right.y,
        right.right(),
        &format!("{top:.0}%"),
        kit::muted(),
    );
    let plot = Rect {
        y: right.y + 1,
        height: right.height.saturating_sub(2),
        ..right
    };
    let scaled: Vec<f32> = shown.iter().map(|v| v / top).collect();
    app.hits.add(plot, Hit::Graph(app.history.session.len()));
    graph::render_shown(
        f,
        plot,
        &scaled,
        &win,
        app.graph_style,
        p::brand(),
        app.graph_opts(),
    );
    kit::clock_axis(
        f,
        app,
        Rect {
            y: plot.bottom(),
            height: 1,
            ..right
        },
        &win,
        app.history.session.len(),
    );
}

fn started_text(t: Option<SystemTime>) -> String {
    match t {
        Some(t) => {
            let t: chrono::DateTime<chrono::Local> = t.into();
            t.format("%Y-%m-%d %H:%M:%S").to_string()
        }
        None => "?".into(),
    }
}

fn program_lines(g: &Program, ended: usize) -> Vec<Line<'static>> {
    let mut count = format!("{} running", g.pids.len());
    if ended > 0 {
        count += &format!(", {ended} ended in this session");
    }
    let mut mem = human_bytes(g.mem);
    if let Some(b) = g.private {
        mem += &format!(", {} freed on exit", human_bytes(b));
    }
    let net = match (g.net_rx, g.net_tx) {
        (None, None) => "\u{2014}".to_string(),
        (rx, tx) => format!(
            "\u{2193} {} / \u{2191} {}",
            human_rate(rx.unwrap_or(0.0)),
            human_rate(tx.unwrap_or(0.0))
        ),
    };
    vec![
        kv("processes", count, p::text_primary()),
        kv("mem", mem, p::text_primary()),
        kv(
            "cpu",
            format!("{:.1}% of one core", g.cpu_pct),
            p::text_primary(),
        ),
        kv(
            "io r/w",
            format!(
                "read {} / write {}",
                human_rate(g.io_read),
                human_rate(g.io_write)
            ),
            p::text_primary(),
        ),
        kv("net", net, p::text_primary()),
        kv(
            "newest",
            format!("started {}", started_text(g.started)),
            p::text_muted(),
        ),
        kv("", "Enter lists them".into(), p::text_muted()),
    ]
}

/// `shell \u{203a} make \u{203a} cc`, oldest first, from the processes still there.
fn parents(snap: &Snapshot, tick: &ProcTick) -> String {
    let mut chain: Vec<&str> = Vec::new();
    let mut at = tick.ppid;
    while chain.len() < 6 {
        let Some(p) = snap.procs.iter().find(|p| p.pid == at && at != tick.pid) else {
            break;
        };
        chain.push(&p.name);
        if p.ppid == at {
            break;
        }
        at = p.ppid;
    }
    chain.reverse();
    chain.join(" \u{203a} ")
}

/// Filter then sort the proc list. `filter` is a case-insensitive
/// substring match against name / cmd / user. Public so the App key
/// handler can use the same view to clamp `proc_sel`.
pub(crate) fn filtered_sorted<'a>(
    procs: impl IntoIterator<Item = &'a ProcTick>,
    key: ProcSort,
    filter: Option<&str>,
) -> Vec<&'a ProcTick> {
    let needle = filter.map(|s| s.to_lowercase());
    let mut out: Vec<&ProcTick> = procs
        .into_iter()
        .filter(|p| match needle.as_deref() {
            None => true,
            Some(n) => proc_matches(p, n),
        })
        .collect();
    sort_in_place(&mut out, key);
    out
}

/// The filter predicate itself, split out so the Memory tab can narrow
/// its own process table by the same rule without inheriting the Procs
/// tab's sort order (issue #20). `needle` must already be lowercased.
pub(crate) fn proc_matches(p: &ProcTick, needle: &str) -> bool {
    p.name.to_lowercase().contains(needle)
        || p.cmd.to_lowercase().contains(needle)
        || p.user.to_lowercase().contains(needle)
}

fn sort_in_place(out: &mut [&ProcTick], key: ProcSort) {
    match key {
        ProcSort::Cpu => out.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct)),
        ProcSort::Rss => out.sort_by(|a, b| b.mem_rss.cmp(&a.mem_rss)),
        ProcSort::Io => out.sort_by(|a, b| {
            let total = |p: &ProcTick| p.io_read_rate + p.io_write_rate;
            total(b).total_cmp(&total(a))
        }),
        ProcSort::Start => out.sort_by(|a, b| b.start_time.cmp(&a.start_time)),
        ProcSort::Name => out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        ProcSort::Gpu => out.sort_by(|a, b| {
            // None → 0.0 so procs without GPU attribution sink to the
            // bottom rather than appearing as a top match.
            let av = a.gpu_pct.unwrap_or(0.0);
            let bv = b.gpu_pct.unwrap_or(0.0);
            bv.total_cmp(&av)
        }),
        ProcSort::Net => out.sort_by(|a, b| {
            let total = |p: &ProcTick| p.net_rx_rate.unwrap_or(0.0) + p.net_tx_rate.unwrap_or(0.0);
            total(b).total_cmp(&total(a))
        }),
    }
}

fn process_lines(
    snap: &Snapshot,
    p_: &ProcTick,
    last_seen: Option<SystemTime>,
    total_mem: u64,
) -> Vec<Line<'static>> {
    let cmd = if p_.cmd.is_empty() {
        p_.name.clone()
    } else {
        p_.cmd.clone()
    };
    let mut started = started_text(p_.start_time);
    if let Some(at) = last_seen {
        started += &format!("   ended, last seen {}", kit::clock(at));
    }
    let from = parents(snap, p_);
    if !from.is_empty() {
        started += &format!("   by {from}");
    }

    let user_line = format!(
        "{}   ppid {}{}",
        p_.user,
        p_.ppid,
        p_.threads
            .map(|t| format!("   threads {}", t))
            .unwrap_or_default()
    );
    let mem_line = format!(
        "{:.1}%  ({} rss / {} virt){}",
        mem_pct(p_.mem_rss, total_mem),
        human_bytes(p_.mem_rss),
        human_bytes(p_.mem_virt),
        p_.mem_peak
            .map(|b| format!("   peak {}", human_bytes(b)))
            .unwrap_or_default()
    );
    let cpu_line = format!(
        "{:.1}%{}",
        p_.cpu_pct,
        p_.power_w
            .map(|w| format!("   ~{:.2} W", w))
            .unwrap_or_default()
    );
    let io_total = p_.io_read_rate + p_.io_write_rate;
    let net_line = match (p_.net_rx_rate, p_.net_tx_rate) {
        (None, None) => "—".to_string(),
        (rx, tx) => format!(
            "↓ {} / ↑ {}",
            human_rate(rx.unwrap_or(0.0)),
            human_rate(tx.unwrap_or(0.0))
        ),
    };
    vec![
        kv("cmd", cmd, p::text_primary()),
        kv("user", user_line, p::text_primary()),
        kv("mem", mem_line, p::text_primary()),
        kv("cpu", cpu_line, p::text_primary()),
        kv(
            "io r/w",
            format!(
                "read {} / write {}",
                human_rate(p_.io_read_rate),
                human_rate(p_.io_write_rate)
            ),
            if io_total > 0.0 {
                p::brand()
            } else {
                p::text_muted()
            },
        ),
        kv("net", net_line, p::text_primary()),
        kv("started", started, p::text_muted()),
    ]
}

fn kv(k: &str, v: String, val_color: ratatui::style::Color) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{:<11} ", k), Style::default().fg(p::text_muted())),
        Span::styled(v, Style::default().fg(val_color)),
    ])
}

/// Test-only convenience: same as `filtered_sorted(procs, key, None)`.
#[cfg(test)]
fn sort_procs(procs: &[ProcTick], key: ProcSort) -> Vec<ProcTick> {
    filtered_sorted(procs, key, None)
        .into_iter()
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn p(pid: u32, name: &str, cpu: f32, rss: u64, io: f64, secs: u64) -> ProcTick {
        ProcTick {
            pid,
            ppid: 1,
            user: "u".into(),
            name: name.into(),
            cmd: name.into(),
            cpu_pct: cpu,
            mem_rss: rss,
            mem_virt: 0,
            threads: None,
            state: 'S',
            start_time: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)),
            io_read_rate: io,
            ..ProcTick::default()
        }
    }

    fn names<T: std::borrow::Borrow<ProcTick>>(v: &[T]) -> Vec<&str> {
        v.iter().map(|p| p.borrow().name.as_str()).collect()
    }

    fn fixture() -> Vec<ProcTick> {
        vec![
            p(1, "alpha", 5.0, 100, 10.0, 1000),
            p(2, "Bravo", 90.0, 50, 5000.0, 2000),
            p(3, "charlie", 30.0, 9999, 0.0, 500),
            p(4, "delta", 0.5, 200, 20.0, 3000), // newest start
        ]
    }

    #[test]
    fn sort_by_cpu_descending() {
        let s = sort_procs(&fixture(), ProcSort::Cpu);
        assert_eq!(names(&s), vec!["Bravo", "charlie", "alpha", "delta"]);
    }

    #[test]
    fn sort_by_rss_descending() {
        let s = sort_procs(&fixture(), ProcSort::Rss);
        assert_eq!(names(&s), vec!["charlie", "delta", "alpha", "Bravo"]);
    }

    #[test]
    fn sort_by_io_descending() {
        let s = sort_procs(&fixture(), ProcSort::Io);
        assert_eq!(names(&s), vec!["Bravo", "delta", "alpha", "charlie"]);
    }

    #[test]
    fn sort_by_start_newest_first() {
        let s = sort_procs(&fixture(), ProcSort::Start);
        // delta=3000, bravo=2000, alpha=1000, charlie=500
        assert_eq!(names(&s), vec!["delta", "Bravo", "alpha", "charlie"]);
    }

    #[test]
    fn sort_by_name_case_insensitive_ascending() {
        let s = sort_procs(&fixture(), ProcSort::Name);
        // Bravo < alpha lexically (uppercase B < lowercase a) but our sort
        // lowercases first, so the right order is alpha, Bravo, charlie, delta.
        assert_eq!(names(&s), vec!["alpha", "Bravo", "charlie", "delta"]);
    }

    fn app_with(ticks: Vec<Vec<ProcTick>>) -> App {
        let mut app = App::new(
            crate::app::TabId::Procs,
            crate::config::SyswatchConfig::default(),
        );
        for (i, procs) in ticks.into_iter().enumerate() {
            app.ingest(Snapshot {
                t: SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64),
                procs: procs.into(),
                ..Default::default()
            });
        }
        app
    }

    fn named(pid: u32, name: &str, cpu: f32) -> ProcTick {
        ProcTick {
            pid,
            name: name.into(),
            cpu_pct: cpu,
            ..Default::default()
        }
    }

    fn keys(app: &App) -> Vec<RowKey> {
        rows(app, app.displayed_snap().unwrap())
            .iter()
            .map(Row::key)
            .collect()
    }

    #[test]
    fn a_program_is_one_row_until_it_is_opened() {
        let mut app = app_with(vec![vec![
            named(1, "sh", 1.0),
            named(2, "rustc", 50.0),
            named(3, "rustc", 60.0),
        ]]);
        let rustc = RowKey::Program("rustc".into());
        assert_eq!(keys(&app), vec![rustc.clone(), RowKey::Pid(1)]);
        app.proc_open.insert("rustc".into());
        assert_eq!(
            keys(&app),
            vec![rustc, RowKey::Pid(3), RowKey::Pid(2), RowKey::Pid(1)]
        );
        app.proc_grouped = false;
        assert_eq!(
            keys(&app),
            vec![RowKey::Pid(3), RowKey::Pid(2), RowKey::Pid(1)]
        );
    }

    #[test]
    fn a_process_that_ended_keeps_its_row() {
        let mut app = app_with(vec![
            vec![named(1, "sh", 1.0), named(2, "rustc", 90.0)],
            vec![named(1, "sh", 1.0)],
        ]);
        app.proc_open.insert("rustc".into());
        let rows = rows(&app, app.displayed_snap().unwrap());
        let Row::Process { last_seen, .. } = &rows[2] else {
            panic!("expected the ended rustc, got {:?}", rows[2]);
        };
        assert!(last_seen.is_some());
        // Looking back at the moment it ran, it is an ordinary row again.
        app.look_at(1);
        assert_eq!(keys(&app), vec![RowKey::Pid(2), RowKey::Pid(1)]);
    }

    #[test]
    fn the_cursor_follows_its_process() {
        let mut app = app_with(vec![vec![named(1, "a", 9.0), named(2, "b", 5.0)]]);
        app.proc_key = Some(RowKey::Pid(2));
        let at = |app: &App| selected(app, &rows(app, app.displayed_snap().unwrap()));
        assert_eq!(at(&app), 1);
        app.ingest(Snapshot {
            procs: vec![named(1, "a", 1.0), named(2, "b", 5.0)].into(),
            ..Default::default()
        });
        assert_eq!(at(&app), 0);
        // A second process of the same name folds it into its program's row.
        app.ingest(Snapshot {
            procs: vec![named(1, "a", 9.0), named(2, "b", 5.0), named(3, "b", 1.0)].into(),
            ..Default::default()
        });
        assert_eq!(at(&app), 1);
    }

    #[test]
    fn no_name_is_lost_at_80_columns() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut busy = named(4321, "rustc", 99.5);
        busy.mem_rss = 5 << 30;
        busy.net_rx_rate = Some(1.0);
        busy.gpu_pct = Some(3.0);
        let app = app_with(vec![vec![busy.clone()], vec![busy]]);
        for w in [60, 80, 100, 150] {
            let mut t = Terminal::new(TestBackend::new(w, 24)).unwrap();
            t.draw(|f| draw(f, f.area(), &app, app.displayed_snap().unwrap()))
                .unwrap();
            let text: String = t
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            for want in ["rustc", "4321", "99.5", "5.0 GB"] {
                assert!(text.contains(want), "{want} missing at {w} columns");
            }
        }
    }

    #[test]
    fn sort_empty_is_empty() {
        assert!(sort_procs(&[], ProcSort::Cpu).is_empty());
        assert!(sort_procs(&[], ProcSort::Name).is_empty());
    }

    #[test]
    fn sort_does_not_mutate_input() {
        let input = fixture();
        let original_first = input[0].name.clone();
        let _ = sort_procs(&input, ProcSort::Cpu);
        assert_eq!(input[0].name, original_first);
    }

    // ── Gpu / Net sort ──────────────────────────────────────────────────

    fn fixture_with_gpu_net() -> Vec<ProcTick> {
        let mut v = fixture();
        // alpha: 0% GPU, no net
        // Bravo: 95% GPU, 1MB/s net
        v[1].gpu_pct = Some(95.0);
        v[1].net_rx_rate = Some(800_000.0);
        v[1].net_tx_rate = Some(200_000.0);
        // charlie: 5% GPU, 200KB/s net
        v[2].gpu_pct = Some(5.0);
        v[2].net_rx_rate = Some(50_000.0);
        v[2].net_tx_rate = Some(150_000.0);
        // delta: no GPU/net data
        v
    }

    #[test]
    fn sort_by_gpu_descending_with_none_at_bottom() {
        let s = sort_procs(&fixture_with_gpu_net(), ProcSort::Gpu);
        // Bravo (95) > charlie (5) > {alpha, delta} (None → 0; their
        // relative order is whatever the sort happens to produce, but
        // they must come after the procs with values).
        assert_eq!(s[0].name, "Bravo");
        assert_eq!(s[1].name, "charlie");
        let tail: Vec<&str> = s[2..].iter().map(|p| p.name.as_str()).collect();
        assert!(tail.contains(&"alpha"));
        assert!(tail.contains(&"delta"));
    }

    #[test]
    fn sort_by_net_uses_combined_rx_plus_tx() {
        let s = sort_procs(&fixture_with_gpu_net(), ProcSort::Net);
        // Bravo total = 1_000_000; charlie = 200_000; alpha/delta = 0.
        assert_eq!(s[0].name, "Bravo");
        assert_eq!(s[1].name, "charlie");
    }

    #[test]
    fn proc_sort_cycle_visits_gpu_and_net() {
        // ProcSort::ALL must include the new variants.
        let labels: Vec<&str> = ProcSort::ALL.iter().map(|s| s.label()).collect();
        assert!(labels.contains(&"gpu"));
        assert!(labels.contains(&"net"));
    }

    // ── filter behavior ─────────────────────────────────────────────────

    #[test]
    fn filter_none_returns_full_sorted_list() {
        let all = fixture();
        let s = filtered_sorted(&all, ProcSort::Cpu, None);
        assert_eq!(s.len(), 4);
    }

    #[test]
    fn filter_substring_is_case_insensitive() {
        // "BRAV" should still match "Bravo"; "Char" matches "charlie".
        let all = fixture();
        let a = filtered_sorted(&all, ProcSort::Cpu, Some("BRAV"));
        assert_eq!(names(&a), vec!["Bravo"]);
        let all = fixture();
        let b = filtered_sorted(&all, ProcSort::Cpu, Some("Char"));
        assert_eq!(names(&b), vec!["charlie"]);
    }

    #[test]
    fn filter_no_match_returns_empty() {
        let all = fixture();
        let s = filtered_sorted(&all, ProcSort::Cpu, Some("zzz_no_proc"));
        assert!(s.is_empty());
    }

    #[test]
    fn filter_then_sort_preserves_sort_order() {
        // Two procs match "a" — alpha and charlie — and Cpu sort should
        // put charlie (30) before alpha (5).
        let all = fixture();
        let s = filtered_sorted(&all, ProcSort::Cpu, Some("a"));
        // Hmm — "Bravo" and "delta" also contain 'a', so all 4 match.
        // Sort by CPU desc: Bravo 90, charlie 30, alpha 5, delta 0.5.
        assert_eq!(names(&s), vec!["Bravo", "charlie", "alpha", "delta"]);
    }

    #[test]
    fn filter_matches_user_field() {
        let mut procs = fixture();
        procs[0].user = "deploy".into();
        let s = filtered_sorted(&procs, ProcSort::Cpu, Some("deploy"));
        assert_eq!(names(&s), vec!["alpha"]);
    }

    #[test]
    fn filter_matches_cmd_field() {
        let mut procs = fixture();
        procs[1].cmd = "/usr/bin/some-binary --flag".into();
        let s = filtered_sorted(&procs, ProcSort::Cpu, Some("--flag"));
        assert_eq!(names(&s), vec!["Bravo"]);
    }
}
