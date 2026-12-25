//! System services: what failed, what runs and what it costs.

use std::collections::HashMap;

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use crate::app::{App, ServiceSort, Snapshot};
use crate::collect::{ServiceStatus, ServiceTick};
use crate::programs::mem_of;
use crate::ui::mouse::Hit;
use crate::ui::{
    kit::{self, left, right},
    palette as p,
    widgets::human_bytes,
};

/// What the processes of one service add up to.
#[derive(Debug, Default, Clone, Copy)]
struct Usage {
    /// Its oldest process, for units systemd was not asked about.
    pid: Option<u32>,
    procs: usize,
    cpu_pct: f32,
    mem: u64,
}

/// Per unit, by its name without the `.service`.
fn usage(snap: &Snapshot) -> HashMap<&str, Usage> {
    let mut out: HashMap<&str, Usage> = HashMap::new();
    for t in &snap.procs {
        if let Some(unit) = &t.service {
            let u = out.entry(bare(unit)).or_default();
            u.procs += 1;
            u.pid = Some(u.pid.map_or(t.pid, |p| p.min(t.pid)));
            u.cpu_pct += t.cpu_pct;
            u.mem += mem_of(t);
        }
    }
    out
}

fn bare(unit: &str) -> &str {
    unit.strip_suffix(".service").unwrap_or(unit)
}

/// The rows in the order they are drawn: failed units, then running ones.
/// The rest only when asked for, or when a filter could match them.
pub(crate) fn shown(app: &App, snap: &Snapshot) -> Vec<ServiceTick> {
    let filter = app.filter_active.as_deref();
    let mut rows = filtered_sorted(&snap.services, app.service_sort, filter);
    if app.service_sort == ServiceSort::Memory {
        let usage = usage(snap);
        let mem = |s: &ServiceTick| usage.get(bare(&s.name)).map_or(0, |u| u.mem);
        rows.sort_by_key(|s| (s.status != ServiceStatus::Failed, std::cmp::Reverse(mem(s))));
    }
    let matters =
        |s: &ServiceTick| matches!(s.status, ServiceStatus::Failed | ServiceStatus::Running);
    if !app.services_all && filter.is_none() && rows.iter().any(matters) {
        rows.retain(matters);
    }
    rows
}

pub fn draw(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let rows = shown(app, snap);
    let detail = if area.height >= 20 { 7 } else { 0 };
    let [table, below] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(detail)]).areas(area);
    draw_table(f, table, app, snap, &rows);
    if detail > 0 {
        draw_detail(f, below, snap, &rows, app.service_sel);
    }
}

fn draw_table(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot, rows: &[ServiceTick]) {
    let (running, idle, failed, unknown) = counts(&snap.services);
    let mut note = format!("{failed} failed, {running} running");
    if let Some(text) = &app.filter_active {
        note = format!(
            "{} of {}   filter \"{text}\"",
            rows.len(),
            snap.services.len()
        );
    } else if rows.len() < snap.services.len() {
        note += &format!(", {} not needed now", idle + unknown);
    }
    note += &format!("   sort {} \u{25bc}", app.service_sort.label());
    let inner = kit::boxed(f, area, "services", &note);
    let end = inner.right();
    let mut y = inner.y;
    if app.filter_input {
        f.render_widget(
            Paragraph::new(crate::ui::widgets::filter_input_line(&app.filter_buf)),
            Rect { height: 1, ..inner },
        );
        y += 1;
    }
    if rows.is_empty() {
        let text = if snap.services.is_empty() {
            "No services reported (not sampled yet, or not supported here)."
        } else {
            "no match"
        };
        kit::put(f, inner.x, y, end, text, kit::muted());
        return;
    }
    if y >= inner.bottom() {
        return;
    }

    // Which columns there is anything to put in.
    let usage = usage(snap);
    let measured = !usage.is_empty();
    let exits = rows.iter().any(|s| s.exit_code.is_some_and(|c| c != 0));
    let mut cols = vec![
        left("STATUS", 7),
        left("SERVICE", (inner.width / 3).clamp(20, 36)),
    ];
    let pid = |s: &ServiceTick| s.pid.or_else(|| usage.get(bare(&s.name))?.pid);
    let pids = rows.iter().any(|s| pid(s).is_some());
    if pids {
        cols.push(right("PID", 7));
    }
    if exits {
        cols.push(right("EXIT", 5));
    }
    if measured {
        cols.extend([right("PROCS", 5), right("CPU%", 6), right("MEMORY", 9)]);
    }
    let dx = kit::head(f, inner.x, y, end, &cols);
    kit::put(f, dx, y, end, "WHAT IT IS", kit::muted());
    y += 1;

    let fit = inner.bottom().saturating_sub(y) as usize;
    let sel = app.service_sel.min(rows.len() - 1);
    let first = sel.saturating_sub(fit.saturating_sub(1));
    for (i, s) in rows.iter().enumerate().skip(first).take(fit) {
        app.hits.add(
            Rect {
                y,
                height: 1,
                ..inner
            },
            Hit::Service(i),
        );
        if i == sel {
            kit::select(f, inner, y);
        }
        let (color, status) = status_style(s.status);
        let mut v = vec![
            (status.to_string(), Style::default().fg(color)),
            (bare(&s.name).to_string(), kit::plain()),
        ];
        if pids {
            let pid = pid(s).map(|p| p.to_string()).unwrap_or_default();
            v.push((pid, kit::muted()));
        }
        if exits {
            let color = match s.exit_code {
                // Ended by a signal, which is common on macOS.
                Some(c) if c < 0 => p::status_warn(),
                Some(c) if c > 0 => p::status_error(),
                _ => p::text_muted(),
            };
            let code = s.exit_code.filter(|c| *c != 0);
            v.push((
                code.map(|c| c.to_string()).unwrap_or_default(),
                Style::default().fg(color),
            ));
        }
        if let Some(u) = usage.get(bare(&s.name)) {
            v.extend([
                (u.procs.to_string(), kit::muted()),
                (kit::cpu_or_blank(u.cpu_pct), kit::plain()),
                (human_bytes(u.mem), kit::plain()),
            ]);
        }
        kit::row(f, inner.x, y, end, &cols, &v);
        // systemd's own state words lead the description; the first column
        // already says them.
        let what = match s.detail.split_once(" \u{2014} ") {
            Some((_, what)) if s.status == ServiceStatus::Running => what,
            _ => &s.detail,
        };
        kit::put(f, dx, y, end, what, kit::muted());
        y += 1;
    }
}

fn draw_detail(f: &mut Frame, area: Rect, snap: &Snapshot, services: &[ServiceTick], sel: usize) {
    let Some(svc) = services.get(sel.min(services.len().saturating_sub(1))) else {
        kit::boxed(f, area, "details", "");
        return;
    };
    let inner = kit::boxed(f, area, &svc.name, "");

    let (status_color, status_label) = status_style(svc.status);
    let lines = vec![
        Line::from(vec![
            Span::styled(
                format!("{:<10} ", "status"),
                Style::default().fg(p::text_muted()),
            ),
            Span::styled(status_label, Style::default().fg(status_color)),
        ]),
        kv(
            "pid",
            svc.pid
                .or_else(|| usage(snap).get(bare(&svc.name))?.pid)
                .map(|p| p.to_string())
                .unwrap_or_else(|| "—".into()),
            p::text_primary(),
        ),
        kv(
            "exit code",
            svc.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "—".into()),
            p::text_primary(),
        ),
        kv("notes", svc.detail.clone(), p::text_muted()),
    ];
    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(p::bg())),
        inner,
    );
}

fn status_style(s: ServiceStatus) -> (Color, &'static str) {
    match s {
        ServiceStatus::Running => (p::status_good(), "running"),
        ServiceStatus::Idle => (p::text_muted(), "idle"),
        ServiceStatus::Failed => (p::status_error(), "failed"),
        ServiceStatus::Unknown => (p::border(), "?"),
    }
}

fn counts(services: &[ServiceTick]) -> (usize, usize, usize, usize) {
    let mut r = 0;
    let mut i = 0;
    let mut f = 0;
    let mut u = 0;
    for s in services {
        match s.status {
            ServiceStatus::Running => r += 1,
            ServiceStatus::Idle => i += 1,
            ServiceStatus::Failed => f += 1,
            ServiceStatus::Unknown => u += 1,
        }
    }
    (r, i, f, u)
}

/// Filter then sort the service list. `filter` is a case-insensitive
/// substring match against name / detail — detail carries systemd's
/// DESCRIPTION, which is often what a user remembers a unit by. Public
/// so the App key handler can clamp `service_sel` to the same view
/// (issue #20).
pub(crate) fn filtered_sorted(
    services: &[ServiceTick],
    key: ServiceSort,
    filter: Option<&str>,
) -> Vec<ServiceTick> {
    let needle = filter.map(|s| s.to_lowercase());
    let matched: Vec<ServiceTick> = services
        .iter()
        .filter(|s| match needle.as_deref() {
            None => true,
            Some(n) => s.name.to_lowercase().contains(n) || s.detail.to_lowercase().contains(n),
        })
        .cloned()
        .collect();
    sort_services(&matched, key)
}

fn sort_services(services: &[ServiceTick], key: ServiceSort) -> Vec<ServiceTick> {
    let mut out = services.to_vec();
    match key {
        ServiceSort::Name => out.sort_by(|a, b| a.name.cmp(&b.name)),
        ServiceSort::Status | ServiceSort::Memory => out.sort_by(|a, b| {
            // Failed first, then Running, then Idle, then Unknown.
            let rank = |s: &ServiceTick| match s.status {
                ServiceStatus::Failed => 0,
                ServiceStatus::Running => 1,
                ServiceStatus::Idle => 2,
                ServiceStatus::Unknown => 3,
            };
            rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name))
        }),
        ServiceSort::Pid => out.sort_by(|a, b| match (a.pid, b.pid) {
            (Some(pa), Some(pb)) => pa.cmp(&pb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.name.cmp(&b.name),
        }),
    }
    out
}

fn kv(k: &str, v: String, val_color: Color) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{:<10} ", k), Style::default().fg(p::text_muted())),
        Span::styled(v, Style::default().fg(val_color)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(name: &str, status: ServiceStatus, pid: Option<u32>) -> ServiceTick {
        ServiceTick {
            name: name.into(),
            status,
            pid,
            exit_code: None,
            detail: String::new(),
        }
    }

    fn names(v: &[ServiceTick]) -> Vec<&str> {
        v.iter().map(|s| s.name.as_str()).collect()
    }

    fn fixture() -> Vec<ServiceTick> {
        vec![
            s("zeta.service", ServiceStatus::Idle, None),
            s("alpha.service", ServiceStatus::Failed, None),
            s("beta.service", ServiceStatus::Running, Some(42)),
            s("gamma.service", ServiceStatus::Running, Some(7)),
            s("delta.service", ServiceStatus::Unknown, None),
        ]
    }

    #[test]
    fn sort_by_name_ascending() {
        let out = sort_services(&fixture(), ServiceSort::Name);
        assert_eq!(
            names(&out),
            vec![
                "alpha.service",
                "beta.service",
                "delta.service",
                "gamma.service",
                "zeta.service",
            ]
        );
    }

    #[test]
    fn sort_by_status_failed_first_then_running() {
        let out = sort_services(&fixture(), ServiceSort::Status);
        // Order: Failed, Running (name-tiebreak), Idle, Unknown.
        assert_eq!(
            names(&out),
            vec![
                "alpha.service", // Failed
                "beta.service",  // Running
                "gamma.service", // Running
                "zeta.service",  // Idle
                "delta.service", // Unknown
            ]
        );
    }

    #[test]
    fn sort_by_pid_ascending_with_unset_last() {
        let out = sort_services(&fixture(), ServiceSort::Pid);
        // Some(7), Some(42), then None entries fall back to name order.
        assert_eq!(
            names(&out),
            vec![
                "gamma.service", // pid 7
                "beta.service",  // pid 42
                "alpha.service", // None — alphabetic
                "delta.service",
                "zeta.service",
            ]
        );
    }

    #[test]
    fn sort_empty_is_empty() {
        assert!(sort_services(&[], ServiceSort::Name).is_empty());
        assert!(sort_services(&[], ServiceSort::Status).is_empty());
    }

    #[test]
    fn counts_partition_correctly() {
        let (r, i, f, u) = counts(&fixture());
        assert_eq!(r, 2);
        assert_eq!(i, 1);
        assert_eq!(f, 1);
        assert_eq!(u, 1);
    }

    // ── filter (issue #20) ──────────────────────────────────────────────

    #[test]
    fn filter_none_returns_the_full_sorted_list() {
        let out = filtered_sorted(&fixture(), ServiceSort::Name, None);
        assert_eq!(out.len(), 5);
        assert_eq!(names(&out)[0], "alpha.service");
    }

    #[test]
    fn filter_matches_name_case_insensitively() {
        let out = filtered_sorted(&fixture(), ServiceSort::Name, Some("ETA"));
        assert_eq!(names(&out), vec!["beta.service", "zeta.service"]);
    }

    #[test]
    fn filter_matches_detail_text() {
        // systemd's DESCRIPTION lands in `detail`, and it's often what a
        // user remembers a unit by rather than its unit name.
        let mut fx = fixture();
        fx[0].detail = "OpenSSH server daemon".into();
        let out = filtered_sorted(&fx, ServiceSort::Name, Some("openssh"));
        assert_eq!(names(&out), vec!["zeta.service"]);
    }

    #[test]
    fn filter_applies_before_sorting() {
        // Sort must order the matches, not the whole list — otherwise the
        // selection index and the visible rows disagree.
        let out = filtered_sorted(&fixture(), ServiceSort::Status, Some("a."));
        assert_eq!(
            names(&out),
            vec![
                "alpha.service", // Failed
                "beta.service",  // Running
                "gamma.service", // Running
                "zeta.service",  // Idle
                "delta.service", // Unknown
            ]
        );
    }

    #[test]
    fn filter_with_no_matches_is_empty() {
        assert!(filtered_sorted(&fixture(), ServiceSort::Name, Some("nope")).is_empty());
    }
}
