//! Processes added up by program.
//!
//! "Which program" is what a person asks; a build is seventeen `rustc` rows
//! and a browser forty. Every view that ranks programs reads this one list,
//! so they agree about who is on top.

use std::collections::HashMap;
use std::time::SystemTime;

use crate::collect::{ProcTick, Snapshot};

#[derive(Debug, Clone, Default)]
pub struct Program {
    pub name: String,
    pub pids: Vec<u32>,
    /// Owner of its processes, `None` when they differ.
    pub user: Option<String>,
    /// Percent of one core.
    pub cpu_pct: f32,
    /// See [`mem_of`].
    pub mem: u64,
    /// Memory freed when it exits, over the processes that could be read.
    pub private: Option<u64>,
    pub peak: Option<u64>,
    pub threads: Option<u32>,
    pub io_read: f64,
    pub io_write: f64,
    pub gpu_pct: Option<f32>,
    pub gpu_mem: Option<u64>,
    pub net_rx: Option<f64>,
    pub net_tx: Option<f64>,
    /// When its newest process started.
    pub started: Option<SystemTime>,
}

/// A process's own memory: what the kernel bills it (macOS), its share of
/// shared pages (Linux, for processes the user may inspect), or else the
/// resident set, which counts shared pages in full.
pub fn mem_of(p: &ProcTick) -> u64 {
    p.mem_footprint.or(p.mem_pss).unwrap_or(p.mem_rss)
}

fn add<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

/// Busiest first; idle programs by memory.
pub fn group<'a>(procs: impl IntoIterator<Item = &'a ProcTick>) -> Vec<Program> {
    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<Program> = Vec::new();
    for p in procs {
        let i = *index.entry(p.name.as_str()).or_insert_with(|| {
            out.push(Program {
                name: p.name.clone(),
                user: Some(p.user.clone()),
                ..Default::default()
            });
            out.len() - 1
        });
        let g = &mut out[i];
        if g.user.as_ref() != Some(&p.user) {
            g.user = None;
        }
        g.pids.push(p.pid);
        g.cpu_pct += p.cpu_pct;
        g.mem += mem_of(p);
        g.private = add(g.private, p.mem_footprint.or(p.mem_private));
        g.peak = g.peak.max(p.mem_peak);
        g.threads = add(g.threads, p.threads);
        g.io_read += p.io_read_rate;
        g.io_write += p.io_write_rate;
        g.gpu_pct = add(g.gpu_pct, p.gpu_pct);
        g.gpu_mem = add(g.gpu_mem, p.gpu_mem_bytes);
        g.net_rx = add(g.net_rx, p.net_rx_rate);
        g.net_tx = add(g.net_tx, p.net_tx_rate);
        g.started = g.started.max(p.start_time);
    }
    out.sort_by(|a, b| {
        b.cpu_pct
            .total_cmp(&a.cpu_pct)
            .then(b.mem.cmp(&a.mem))
            .then(a.name.cmp(&b.name))
    });
    out
}

/// CPU that no row of the process list accounts for.
#[derive(Debug, Clone, PartialEq)]
pub struct Unlisted {
    /// Percent of one core.
    pub cpu_pct: f32,
    /// What is known about it, in place of the columns it can't fill.
    pub label: &'static str,
    pub detail: String,
}

/// A process that starts and ends between two scans never gets a row, and in
/// a build those are most of the work. The kernel bills its time to the
/// parent; without that (macOS, older recordings) the difference between the
/// machine's total and the list still says how much is missing.
pub fn unlisted(snap: &Snapshot) -> Option<Unlisted> {
    if snap
        .procs
        .iter()
        .any(|p| p.ended_children_cpu_pct.is_some())
    {
        let ended = |p: &ProcTick| p.ended_children_cpu_pct.unwrap_or(0.0);
        let total: f32 = snap.procs.iter().map(ended).sum();
        if total < 50.0 {
            return None;
        }
        let parent = snap
            .procs
            .iter()
            .max_by(|a, b| ended(a).total_cmp(&ended(b)))?;
        return Some(Unlisted {
            cpu_pct: total,
            label: "ended too soon to list",
            detail: format!("children of {}", parent.name),
        });
    }
    let busy = snap.busy_cores() * 100.0;
    let listed: f32 = snap.procs.iter().map(|p| p.cpu_pct).sum();
    // Until its second scan the list says 0% for everything.
    if listed <= 0.0 {
        return None;
    }
    let gap = busy - listed;
    (!snap.procs.is_empty() && gap >= 100.0_f32.max(busy * 0.25)).then(|| Unlisted {
        cpu_pct: gap,
        label: "not in the list",
        detail: "short-lived or not readable".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::CpuTick;

    fn p(pid: u32, name: &str, cpu: f32, rss: u64) -> ProcTick {
        ProcTick {
            pid,
            name: name.into(),
            user: "matt".into(),
            cpu_pct: cpu,
            mem_rss: rss,
            ..Default::default()
        }
    }

    fn snap(usage_pct: f32, cores: usize, procs: Vec<ProcTick>) -> Snapshot {
        Snapshot {
            cpu: CpuTick {
                usage_pct,
                per_core: vec![usage_pct; cores],
                ..Default::default()
            },
            procs: procs.into(),
            ..Default::default()
        }
    }

    #[test]
    fn processes_of_one_name_are_added_together() {
        let procs = [
            p(1, "firefox", 5.0, 100),
            p(2, "rustc", 90.0, 10),
            p(3, "rustc", 80.0, 20),
        ];
        let g = group(&procs);
        assert_eq!(g.len(), 2);
        assert_eq!(
            (g[0].name.as_str(), g[0].cpu_pct, g[0].mem),
            ("rustc", 170.0, 30)
        );
        assert_eq!(g[0].pids, vec![2, 3]);
        assert_eq!(g[0].user.as_deref(), Some("matt"));
    }

    #[test]
    fn idle_programs_rank_by_memory() {
        let procs = [p(1, "small", 0.0, 1), p(2, "big", 0.0, 9)];
        assert_eq!(group(&procs)[0].name, "big");
    }

    #[test]
    fn mixed_owners_are_not_given_one() {
        let mut other = p(2, "sh", 0.0, 1);
        other.user = "root".into();
        assert_eq!(group(&[p(1, "sh", 0.0, 1), other])[0].user, None);
    }

    #[test]
    fn a_readable_share_beats_the_resident_set() {
        let mut a = p(1, "a", 0.0, 100);
        a.mem_pss = Some(40);
        assert_eq!(mem_of(&a), 40);
    }

    #[test]
    fn work_of_ended_children_is_named_by_parent() {
        let mut cargo = p(1, "cargo", 3.0, 1);
        cargo.ended_children_cpu_pct = Some(900.0);
        let u = unlisted(&snap(50.0, 24, vec![cargo])).expect("900% is worth a row");
        assert_eq!(u.cpu_pct, 900.0);
        assert_eq!(u.detail, "children of cargo");
    }

    #[test]
    fn a_measured_quiet_machine_ignores_the_gap() {
        // The field is there and says nothing ended, so a gap is sampling skew.
        let mut a = p(1, "a", 0.0, 1);
        a.ended_children_cpu_pct = Some(0.0);
        assert_eq!(unlisted(&snap(50.0, 24, vec![a])), None);
    }

    #[test]
    fn without_the_measurement_the_gap_itself_is_reported() {
        let u = unlisted(&snap(50.0, 24, vec![p(1, "a", 100.0, 1)])).unwrap();
        assert_eq!(u.cpu_pct, 1100.0);
        // Nothing is measured yet after a single scan.
        assert_eq!(unlisted(&snap(50.0, 24, vec![p(1, "a", 0.0, 1)])), None);
        // Small gaps are sampling skew.
        assert_eq!(unlisted(&snap(5.0, 24, vec![p(1, "a", 60.0, 1)])), None);
    }
}
