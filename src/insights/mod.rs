//! Heuristic anomaly detection over the rolling session.
//!
//! Pure functions: each `insight_*` reads `(History, &Snapshot)` and returns
//! `Option<Insight>`. `compute()` runs them all and sorts by severity.
//!
//! Read-only by design — Insights surface what to look at, never mutate.

pub mod incident;

pub use incident::{Incident, Incidents};

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use crate::app::{History, TabId};
use crate::collect::{GpuTick, PressureTick, Snapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Severity {
    Info,
    Warn,
    Crit,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::Info => "INFO",
            Severity::Warn => "WARN",
            Severity::Crit => "CRIT",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Insight {
    /// Which rule raised this. Stable across ticks while the title's figures
    /// change, so consecutive cards from one rule join into one incident.
    pub rule: &'static str,
    pub severity: Severity,
    pub title: String,
    pub body: Vec<String>,
    pub suggested_tab: TabId,
    /// The process name most responsible for this card, when one is
    /// identifiable -- used by `correlate_shared_culprits` to notice
    /// when the same process is implicated by two or more
    /// independently-fired cards in the same `compute()` call.
    pub culprit: Option<String>,
    /// How bad, comparable only between cards of one rule. An incident keeps
    /// the words of its worst tick.
    #[serde(skip)]
    pub value: f32,
}

/// Rule name of the card that joins other cards sharing a process.
pub const SHARED_CAUSE: &str = "shared_cause";

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

/// Real elapsed time between `snap` (the current tick) and the sample
/// `n_back` ticks before it, counting back from the newest (0 = `snap`'s
/// own tick).
///
/// Callers pick their baseline out of a metric series (`h.swap.to_vec()`,
/// `h.mem.to_vec()`, ...) and so hold an index into *that* ring; they must
/// convert it to a distance from the newest sample before calling. The
/// session ring and the metric series are pushed in lockstep but are
/// deliberately different lengths -- `History::new` caps `session` at `cap`
/// while every metric series gets `cap.max(SERIES_CAP)`, because a
/// `Snapshot` costs upwards of 100 KB apiece. A raw series index passed in
/// here would address the wrong end of the session ring.
///
/// Read by reference via `nth_back` rather than cloning the ring, for that
/// same size reason. Reads the actual recorded timestamps rather than
/// assuming every tick took the configured interval, so the reported
/// window stays honest across a live tick-rate change or a replay recorded
/// at a different rate than it was captured at.
///
/// When the window reaches further back than the session ring still
/// retains, the oldest retained sample answers instead: a window shorter
/// than the truth, but a real measured one rather than a nonsensical 0.
fn elapsed_secs_since(h: &History, snap: &Snapshot, n_back: usize) -> u64 {
    let len = h.session.len();
    if len == 0 {
        return 0;
    }
    h.session
        .nth_back(n_back.min(len - 1))
        .map(|old| snap.t.duration_since(old.t).unwrap_or_default().as_secs())
        .unwrap_or(0)
}

pub fn compute(h: &History, snap: &Snapshot) -> Vec<Insight> {
    let cpu = insight_cpu_busy(h, snap);
    // "Unusual" only adds something while the machine is short of busy.
    let unusual = match cpu {
        Some(_) => None,
        None => insight_cpu_baseline_deviation(h),
    };
    let mut out: Vec<Insight> = [
        cpu,
        insight_heat(h, snap),
        insight_memory_jump(h, snap),
        insight_swap_thrash(h, snap),
        insight_runaway_proc(h, snap),
        insight_disk_full(snap),
        insight_memory_pressure(h, snap),
        insight_high_load(snap),
        insight_zombie_party(snap),
        insight_gpu_pegged(h, snap),
        insight_vram_high(snap),
        insight_psi_memory(snap),
        insight_psi_io(h, snap),
        insight_energy_hog(h, snap),
        insight_mem_leak(h, snap),
        unusual,
    ]
    .into_iter()
    .flatten()
    .collect();

    // Correlation runs over whatever fired above, so it sees exactly
    // what a user reading the cards would -- computed before the
    // sort/truncate below so a correlated card competes for one of
    // the ~6 slots on equal footing with the individual symptoms it's
    // built from, rather than being tacked on regardless of severity.
    let correlated = correlate_shared_culprits(&out);
    out.extend(correlated);

    // Most severe first; cap to the spec's ~6 cards budget.
    out.sort_by(|a, b| b.severity.cmp(&a.severity));
    out.truncate(6);
    out
}

/// Something that looks alarming on its own and that the rules looked at and
/// passed over, with the reason. Shown on Insights so a figure like "95% of
/// graphics memory" doesn't have to be explained away by the reader.
#[derive(Debug, Clone)]
pub struct NotRaised {
    pub title: String,
    pub reason: Vec<String>,
}

pub fn not_raised(snap: &Snapshot) -> Vec<NotRaised> {
    let mut out = Vec::new();
    if let Some(psi) = snap.pressure.as_ref().filter(|p| io_stalled(p).is_some()) {
        if !disk_at_work(snap) {
            let mut reason = vec![format!(
                "Tasks waited on io {:.0}% of the time, but the disk moved only {}{}.",
                psi.io_some,
                crate::ui::widgets::human_rate(snap.disk_io.read_rate + snap.disk_io.write_rate),
                match snap.disk_io.busy_pct {
                    Some(b) => format!(" and was busy {b:.0}% of it"),
                    None => String::new(),
                }
            )];
            reason.push("Something waits on io that is not the disk.".into());
            out.push(NotRaised {
                title: format!("io stall {:.0}%", psi.io_some),
                reason,
            });
        }
    }
    for g in &snap.gpus {
        let (Some(used), Some(total)) = (g.vram_used_bytes, g.vram_total_bytes) else {
            continue;
        };
        if total == 0
            || (used as f32) < 0.85 * total as f32
            || gpu_memory(g).is_some_and(|m| m.0 as f32 >= 0.85 * m.1 as f32)
        {
            continue;
        }
        let mut reason = vec![format!(
            "{} of {}, but that is only its fixed share.",
            fmt_bytes(used),
            fmt_bytes(total)
        )];
        reason.push(match (g.shared_used_bytes, g.shared_total_bytes) {
            (Some(u), Some(t)) => format!(
                "It borrows system memory for the rest: {} of {} so far.",
                fmt_bytes(u),
                fmt_bytes(t)
            ),
            _ => "A GPU this small in memory borrows the rest from the system.".into(),
        });
        out.push(NotRaised {
            title: format!("graphics memory {:.0}%", used as f32 / total as f32 * 100.0),
            reason,
        });
    }
    out
}

/// Every rule by its plain name, for the list of what is quiet.
pub const RULES: &[(&str, &str)] = &[
    ("cpu", "cpu"),
    ("cpu_unusual", "unusual cpu"),
    ("runaway", "runaway program"),
    ("load", "load"),
    ("heat", "heat"),
    ("memory", "memory"),
    ("memory_jump", "sudden memory growth"),
    ("memory_stall", "memory stall"),
    ("swap", "swap"),
    ("leak", "memory leak"),
    ("disk_full", "disk space"),
    ("disk_stall", "disk stall"),
    ("gpu_busy", "gpu"),
    ("gpu_memory", "graphics memory"),
    ("energy", "energy"),
    ("zombies", "zombies"),
];

/// Who is behind the CPU use of this tick, in words.
fn cpu_users(snap: &Snapshot) -> (Option<String>, String) {
    let programs = crate::programs::group(&snap.procs);
    let top = programs.first().filter(|p| p.cpu_pct >= 1.0);
    let listed = top.map_or(0.0, |p| p.cpu_pct);
    let all: f32 = programs.iter().map(|p| p.cpu_pct).sum();
    let busy = snap.busy_cores() * 100.0;
    match (crate::programs::unlisted(snap), top) {
        (Some(u), _) if u.cpu_pct > listed => {
            (None, format!("mostly processes {}, {}", u.label, u.detail))
        }
        // The list is rescanned every few seconds and so trails the total:
        // right after a load starts, its top program is the previous one.
        (None, _) if busy >= 100.0 && all < busy / 2.0 => {
            (None, "not yet traced to a program".into())
        }
        (_, Some(p)) => {
            let count = match p.pids.len() {
                1 => String::new(),
                n => format!(" \u{d7}{n}"),
            };
            (Some(p.name.clone()), format!("mostly {}{count}", p.name))
        }
        _ => (None, "not down to any one program".into()),
    }
}

/// The machine as a whole is busy. Being busy is what a computer is for, so
/// this only informs until there is next to nothing left.
fn insight_cpu_busy(h: &History, snap: &Snapshot) -> Option<Insight> {
    let recent = h.cpu.tail(3);
    if recent.len() < 3 || recent.iter().any(|v| *v < 50.0) {
        return None;
    }
    let now = recent[recent.len() - 1];
    let full = seconds_since_below(h, 90.0) >= 10;
    let (_, who) = cpu_users(snap);
    Some(Insight {
        rule: "cpu",
        severity: if full { Severity::Warn } else { Severity::Info },
        title: format!("cpu {now:.0}% of the machine"),
        body: vec![format!(
            "{:.1} of {} cores, {who}",
            snap.busy_cores(),
            snap.cpu.per_core.len()
        )],
        suggested_tab: TabId::Procs,
        // Left out of the correlation: a busy program makes the machine
        // busy, and saying both are its doing says nothing new.
        culprit: None,
        value: now,
    })
}

/// Seconds the CPU has been at or above `pct` without a break, up to a minute.
fn seconds_since_below(h: &History, pct: f32) -> u64 {
    let Some(newest) = h.times.nth_back(0) else {
        return 0;
    };
    let mut since = *newest;
    for back in 0..h.cpu.len() {
        if h.cpu.nth_back(back).is_none_or(|v| *v < pct) {
            break;
        }
        since = h.times.nth_back(back).copied().unwrap_or(since);
        if elapsed(since, *newest) >= 60 {
            break;
        }
    }
    elapsed(since, *newest)
}

fn elapsed(from: SystemTime, to: SystemTime) -> u64 {
    to.duration_since(from).unwrap_or_default().as_secs()
}

fn insight_heat(h: &History, snap: &Snapshot) -> Option<Insight> {
    if let Some(pct) = snap.power.thermal_throttle_pct.filter(|p| *p < 100) {
        return Some(Insight {
            rule: "heat",
            severity: Severity::Warn,
            title: format!("too hot: cpu held to {pct}% speed"),
            body: vec![match snap.hottest_sensor() {
                Some(z) => format!("{} is at {:.0}\u{b0}", sensor_name(&z.name), z.temp_c),
                None => "the system is slowing the cpu to cool it".into(),
            }],
            suggested_tab: TabId::Power,
            culprit: None,
            value: 200.0 - pct as f32,
        });
    }
    let recent = h.hottest.tail(2);
    if recent.len() < 2 || recent.iter().any(|t| t.is_nan() || *t < 85.0) {
        return None;
    }
    let zone = snap.hottest_sensor()?;
    let t = zone.temp_c;
    let mut detail = format!("{} at {t:.0}\u{b0}", sensor_name(&zone.name));
    if let Some(rpm) = snap
        .power
        .fans
        .iter()
        .map(|f| f.rpm)
        .max()
        .filter(|r| *r > 0)
    {
        detail += &format!(", fans at {rpm} rpm");
    }
    let (_, who) = cpu_users(snap);
    Some(Insight {
        rule: "heat",
        severity: if recent.iter().all(|t| *t >= 95.0) {
            Severity::Warn
        } else {
            Severity::Info
        },
        title: format!("{t:.0}\u{b0} at the hottest sensor"),
        body: vec![detail, format!("cpu use is {who}")],
        suggested_tab: TabId::Power,
        culprit: None,
        value: t,
    })
}

/// A sensor's place in plain words, from the driver names Linux reports.
pub fn sensor_name(raw: &str) -> String {
    let low = raw.to_lowercase();
    for (key, name) in [
        ("k10temp", "cpu"),
        ("coretemp", "cpu"),
        ("zenpower", "cpu"),
        ("x86_pkg", "cpu"),
        ("amdgpu", "gpu"),
        ("nouveau", "gpu"),
        ("nvme", "disk"),
        ("drivetemp", "disk"),
        ("iwlwifi", "wifi"),
        ("mt79", "wifi"),
        ("ath1", "wifi"),
        ("spd5118", "memory"),
        ("jc42", "memory"),
        ("acpitz", "case"),
    ] {
        if low.contains(key) {
            return name.into();
        }
    }
    raw.to_string()
}

/// How far back a jump in memory is looked for.
const JUMP_WINDOW: Duration = Duration::from_secs(15);
/// The process list is rescanned every few seconds, so right after a jump it
/// still shows the time before. Only later is "no process holds it" a finding.
const JUMP_SETTLE: Duration = Duration::from_secs(5);

/// Memory use rose by a tenth of the machine within seconds. Says which
/// program took it, or that none did.
fn insight_memory_jump(h: &History, snap: &Snapshot) -> Option<Insight> {
    let total = snap.mem.total_bytes;
    let since = snap.t.checked_sub(JUMP_WINDOW)?;
    let window: Vec<&Snapshot> = (0..h.session.len())
        .map_while(|back| h.session.nth_back(back))
        .take_while(|s| s.t >= since)
        .collect();
    let used = |s: &Snapshot| s.mem.used_bytes;
    // Newest first. `low` is the last sample before the rise.
    let (low, base) = window
        .iter()
        .enumerate()
        .min_by_key(|(i, s)| (used(s), *i))?;
    let grown = used(snap).saturating_sub(used(base));
    if total == 0 || grown < total / 10 {
        return None;
    }
    let top = window[..low]
        .iter()
        .rev()
        .find(|s| used(s) >= used(base) + grown / 10 * 9)
        .copied()
        .unwrap_or(snap);

    let before = crate::programs::group(&base.procs);
    let now = crate::programs::group(&snap.procs);
    let was = |name: &str| before.iter().find(|p| p.name == name).map_or(0, |p| p.mem);
    let grower = now
        .iter()
        .map(|p| (p, p.mem.saturating_sub(was(&p.name))))
        .max_by_key(|(_, g)| *g)
        .filter(|(_, g)| *g >= grown / 2);

    let title = format!(
        "memory up {} in {}s",
        fmt_bytes(grown),
        elapsed(base.t, top.t).max(1)
    );
    let held: u64 = now.iter().map(|p| p.mem).sum();
    // Net, because what one program gives back another may take.
    let taken = held.saturating_sub(before.iter().map(|p| p.mem).sum());
    let settled = snap.t.duration_since(top.t).unwrap_or_default() >= JUMP_SETTLE;
    let (severity, body, culprit) = match grower {
        Some((p, g)) => (
            Severity::Info,
            vec![format!("{} took {} of it", p.name, fmt_bytes(g))],
            Some(p.name.clone()),
        ),
        None if taken >= grown / 2 => {
            let mut by: Vec<(&str, u64)> = now
                .iter()
                .map(|p| (p.name.as_str(), p.mem.saturating_sub(was(&p.name))))
                .collect();
            by.sort_by_key(|(_, g)| std::cmp::Reverse(*g));
            let most: Vec<String> = by
                .iter()
                .take(3)
                .filter(|(_, g)| *g > 0)
                .map(|(name, g)| format!("{name} {}", fmt_bytes(*g)))
                .collect();
            let body = format!("several programs took it, most of all {}", most.join(", "));
            (Severity::Info, vec![body], None)
        }
        None if !settled => (
            Severity::Info,
            vec!["not yet clear which program has it".into()],
            None,
        ),
        None => {
            let files = snap
                .mem
                .shmem_bytes
                .zip(base.mem.shmem_bytes)
                .map(|(now, was)| now.saturating_sub(was));
            let mut body = vec![format!(
                "no program holds it: all of them together have {}",
                fmt_bytes(held)
            )];
            body.push(match files {
                Some(f) if f >= grown / 2 => format!(
                    "{} went into shared memory or files on a tmpfs such as /tmp or /dev/shm. They use memory until deleted.",
                    fmt_bytes(f)
                ),
                Some(_) => "It did not go into tmpfs files either, so the kernel has it.".into(),
                None => "Likely files written to a tmpfs such as /tmp, which use memory until deleted.".into(),
            });
            (Severity::Warn, body, None)
        }
    };
    Some(Insight {
        rule: "memory_jump",
        severity,
        title,
        body,
        suggested_tab: TabId::Memory,
        culprit,
        value: grown as f32,
    })
}

/// When the same process is named as the culprit behind two or more
/// independently-fired cards, that's a stronger and more actionable
/// signal than either alone -- a process driving both a swap thrash
/// and a CPU runaway warning is very likely the actual root cause,
/// not two unrelated coincidences the user has to notice share a name
/// themselves. Synthesizes one additional card per process
/// implicated in 2+ of the cards already fired this `compute()` call,
/// naming which symptoms. Order is deterministic (`BTreeMap`, sorted
/// by process name) so which correlated card appears first is stable
/// across runs when severities tie.
fn correlate_shared_culprits(cards: &[Insight]) -> Vec<Insight> {
    let mut by_culprit: BTreeMap<&str, Vec<&Insight>> = BTreeMap::new();
    for c in cards {
        if let Some(name) = c.culprit.as_deref() {
            by_culprit.entry(name).or_default().push(c);
        }
    }
    by_culprit
        .into_iter()
        .filter(|(_, group)| group.len() >= 2)
        .map(|(name, group)| {
            let symptoms: Vec<String> = group.iter().map(|c| c.title.clone()).collect();
            Insight {
                rule: SHARED_CAUSE,
                // As bad as the worst of them: two notes don't make an alarm.
                severity: group
                    .iter()
                    .map(|c| c.severity)
                    .max()
                    .unwrap_or(Severity::Info),
                title: format!(
                    "{name} looks like the common thread behind {} findings",
                    group.len()
                ),
                body: symptoms,
                suggested_tab: group[0].suggested_tab,
                culprit: Some(name.to_string()),
                value: group.len() as f32,
            }
        })
        .collect()
}

/// Minimum session samples before a baseline is trusted enough to
/// judge deviation from -- otherwise the first minute of any session
/// would look like a huge deviation from a near-empty "baseline" of
/// just itself.
const BASELINE_MIN_SAMPLES: usize = 60;
/// Samples the baseline is taken over. The rules run once per tick, for a
/// replay as well, so reading the whole of a day-long recording each time
/// would make opening it quadratic in its length.
const BASELINE_WINDOW: usize = 2048;

/// CPU usage far outside what's normal for *this* machine, rather
/// than an absolute threshold like `insight_high_load`'s. A server
/// that idles at 40% and a desktop that idles at 2% have different
/// definitions of "busy" -- this looks at how many standard
/// deviations the current value sits from the session's own rolling
/// mean (a z-score), so a genuine anomaly is caught on both without a
/// fixed number ever being right for either.
fn insight_cpu_baseline_deviation(h: &History) -> Option<Insight> {
    let history = h.cpu.tail(BASELINE_WINDOW);
    if history.len() < BASELINE_MIN_SAMPLES {
        return None;
    }
    // Judge the last few samples against everything before them, not
    // against a baseline that includes them -- a sustained spike would
    // otherwise slowly pull the mean toward itself and eventually stop
    // looking anomalous.
    let recent_n = 5.min(history.len() - BASELINE_MIN_SAMPLES + 1).max(1);
    let (baseline, recent) = history.split_at(history.len() - recent_n);
    let mean = baseline.iter().map(|&v| v as f64).sum::<f64>() / baseline.len() as f64;
    let variance = baseline
        .iter()
        .map(|&v| {
            let d = v as f64 - mean;
            d * d
        })
        .sum::<f64>()
        / baseline.len() as f64;
    let stddev = variance.sqrt();
    let current = recent.iter().map(|&v| v as f64).sum::<f64>() / recent.len() as f64;

    // A near-flat baseline (stddev under one percentage point) would
    // make any small absolute wobble register as an enormous z-score
    // -- floor it so a machine that's genuinely always idle doesn't
    // fire on trivial noise.
    let effective_stddev = stddev.max(1.0);
    let z = (current - mean) / effective_stddev;

    // Only the high side is interesting -- CPU dropping far below
    // baseline isn't a problem worth a card.
    if z < 4.0 {
        return None;
    }
    // An absolute floor too: 4 standard deviations above a baseline of
    // "2% usage, stddev 1pp" is still only ~6% CPU -- technically a
    // big multiple of nothing, not actually worth a card.
    if current < 15.0 {
        return None;
    }

    Some(Insight {
        rule: "cpu_unusual",
        // Unusual is not the same as bad: under half the machine is in use.
        severity: Severity::Info,
        title: format!("cpu {current:.0}% is unusual for this machine"),
        body: vec![format!(
            "this session it is normally {mean:.0}%, give or take {:.0}",
            stddev.max(1.0)
        )],
        suggested_tab: TabId::Cpu,
        culprit: None,
        value: current as f32,
    })
}

/// Swap usage growing meaningfully over the rolling window.
fn insight_swap_thrash(h: &History, snap: &Snapshot) -> Option<Insight> {
    let history = h.swap.tail(30);
    if history.len() < 8 {
        return None;
    }
    let now = *history.last().unwrap();
    if now < 64 * MIB {
        return None;
    }
    // Compare current to value ~30 ticks ago (or the oldest we have).
    let baseline_idx = history.len().saturating_sub(30);
    let baseline = history[baseline_idx];
    let growth = now.saturating_sub(baseline);
    let elapsed_secs = elapsed_secs_since(h, snap, history.len() - 1 - baseline_idx);

    let (severity, title) = if growth >= 512 * MIB {
        (
            Severity::Crit,
            format!("swap up {} in {elapsed_secs}s", fmt_bytes(growth)),
        )
    } else if growth >= 100 * MIB {
        (
            Severity::Warn,
            format!("swap up {} in {elapsed_secs}s", fmt_bytes(growth)),
        )
    } else {
        return None;
    };

    // Name the most useful culprit the data can support: the biggest
    // per-process swap holder when the sampler has it (the actual
    // thrash driver), else the largest honest memory holder
    // (footprint / PSS), else RSS as the last resort. Carries the bare
    // process name alongside the prose sentence so `compute()` can
    // correlate this card against others naming the same process,
    // without parsing it back out of the sentence.
    let (culprit_name, culprit_prose) = snap
        .procs
        .iter()
        .filter_map(|p| p.mem_swap.map(|s| (p, s)))
        .filter(|(_, s)| *s > 0)
        .max_by_key(|(_, s)| *s)
        .map(|(p, s)| {
            (
                p.name.clone(),
                format!("{} holds the most swap ({}).", p.name, fmt_bytes(s)),
            )
        })
        .or_else(|| {
            snap.procs
                .iter()
                .filter_map(|p| p.mem_footprint.or(p.mem_pss).map(|m| (p, m)))
                .max_by_key(|(_, m)| *m)
                .map(|(p, m)| {
                    (
                        p.name.clone(),
                        format!("{} holds the largest footprint ({}).", p.name, fmt_bytes(m)),
                    )
                })
        })
        .or_else(|| {
            snap.procs.iter().max_by_key(|p| p.mem_rss).map(|p| {
                (
                    p.name.clone(),
                    format!(
                        "{} holds the largest resident set ({}).",
                        p.name,
                        fmt_bytes(p.mem_rss)
                    ),
                )
            })
        })
        .map(|(name, prose)| (Some(name), prose))
        .unwrap_or((None, String::new()));

    Some(Insight {
        rule: "swap",
        severity,
        title,
        body: vec![
            format!(
                "{} of {} swap in use",
                fmt_bytes(snap.mem.swap_used_bytes),
                fmt_bytes(snap.mem.swap_total_bytes.max(1))
            ),
            culprit_prose,
        ],
        suggested_tab: TabId::Memory,
        culprit: culprit_name,
        value: growth as f32,
    })
}

/// A single process that has held a large part of the machine, or one whole
/// core for a minute.
///
/// Judged against the machine: 100% of one core is a runaway loop on a small
/// VM and a twenty-fourth of a workstation.
fn insight_runaway_proc(h: &History, snap: &Snapshot) -> Option<Insight> {
    let cores = snap.cpu.per_core.len().max(1) as f32;
    let (pid, ewma) = h
        .proc_cpu_ewma
        .iter()
        .map(|(pid, v)| (*pid, *v))
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    let share = ewma / cores;
    let severity = if share >= 90.0 {
        Severity::Crit
    } else if (share >= 25.0 && ewma >= 50.0) || (ewma >= 90.0 && held_a_core(h, snap, pid)) {
        Severity::Warn
    } else {
        return None;
    };
    let proc_ = snap.procs.iter().find(|p| p.pid == pid)?;
    Some(Insight {
        rule: "runaway",
        severity,
        title: format!(
            "{} keeps {:.1} of {cores:.0} core{} busy",
            proc_.name,
            ewma / 100.0,
            if cores == 1.0 { "" } else { "s" }
        ),
        body: vec![
            format!(
                "pid {pid}, user {}, {} of memory",
                proc_.user,
                fmt_bytes(crate::programs::mem_of(proc_))
            ),
            format!("cpu now {:.0}%, parent pid {}", proc_.cpu_pct, proc_.ppid),
        ],
        suggested_tab: TabId::Procs,
        culprit: Some(proc_.name.clone()),
        value: ewma,
    })
}

/// Whether process `pid` has used about a core in every sample of the last
/// minute.
fn held_a_core(h: &History, snap: &Snapshot, pid: u32) -> bool {
    let mut held = 0;
    for back in 0..h.session.len() {
        let Some(s) = h.session.nth_back(back) else {
            break;
        };
        let busy = s.procs.iter().any(|p| p.pid == pid && p.cpu_pct >= 85.0);
        if !busy {
            return false;
        }
        held = elapsed(s.t, snap.t);
        if held >= 60 {
            return true;
        }
    }
    // A fast tick fills the kept session before a minute is up.
    held >= 20 && h.session.len() >= h.session.cap()
}

/// Most-full mount above the warn/crit threshold.
fn insight_disk_full(snap: &Snapshot) -> Option<Insight> {
    // Skip read-only mounts: composefs/overlay roots on immutable distros
    // (Fedora Atomic, ostree), squashfs, iso9660, etc. report 100% full by
    // design and can never be cleared, so warning about them is noise (#9).
    let worst = snap
        .disks
        .iter()
        .filter(|d| d.total_bytes > 0 && !d.read_only)
        .max_by(|a, b| a.usage_pct.total_cmp(&b.usage_pct))?;
    let severity = if worst.usage_pct >= 95.0 {
        Severity::Crit
    } else if worst.usage_pct >= 85.0 {
        Severity::Warn
    } else {
        return None;
    };
    let warn_count = snap
        .disks
        .iter()
        .filter(|d| d.usage_pct >= 85.0 && !d.read_only)
        .count();
    Some(Insight {
        rule: "disk_full",
        severity,
        title: format!("{} is {:.0}% full", worst.mount_point, worst.usage_pct),
        body: vec![
            format!(
                "{} free of {}",
                fmt_bytes(worst.available_bytes),
                fmt_bytes(worst.total_bytes)
            ),
            if warn_count > 1 {
                format!("{warn_count} volumes are above 85%.")
            } else {
                "No other volume is above 85%.".into()
            },
        ],
        suggested_tab: TabId::Disks,
        culprit: None,
        value: worst.usage_pct,
    })
}

/// RAM utilization sustained high over the window.
fn insight_memory_pressure(h: &History, snap: &Snapshot) -> Option<Insight> {
    if snap.mem.total_bytes == 0 {
        return None;
    }
    let recent: Vec<f32> = h.mem.tail(6);
    let last_n = 6usize.min(recent.len());
    if last_n < 3 {
        return None;
    }
    let baseline_idx = recent.len() - last_n;
    let avg = recent[baseline_idx..].iter().sum::<f32>() / last_n as f32;
    let severity = if avg >= 0.95 {
        Severity::Crit
    } else if avg >= 0.85 {
        Severity::Warn
    } else {
        return None;
    };
    let elapsed_secs = elapsed_secs_since(h, snap, last_n - 1);
    Some(Insight {
        rule: "memory",
        severity,
        title: format!("memory {:.0}% used for {}s", avg * 100.0, elapsed_secs),
        body: vec![
            format!(
                "{} left of {}",
                fmt_bytes(snap.mem.available_bytes),
                fmt_bytes(snap.mem.total_bytes)
            ),
            "When it runs out the system swaps, or ends a program to make room.".into(),
        ],
        suggested_tab: TabId::Memory,
        culprit: None,
        value: avg,
    })
}

/// Load average meaningfully above core count.
fn insight_high_load(snap: &Snapshot) -> Option<Insight> {
    let cores = snap.cpu.per_core.len().max(1) as f32;
    let load = snap.cpu.load_1;
    if load < cores * 1.5 {
        return None;
    }
    let severity = if load >= cores * 4.0 {
        Severity::Crit
    } else if load >= cores * 2.0 {
        Severity::Warn
    } else {
        Severity::Info
    };
    if severity == Severity::Info {
        return None;
    }
    Some(Insight {
        rule: "load",
        severity,
        title: format!("load {load:.0} on {cores:.0} cores"),
        body: vec![
            format!(
                "{:.1} tasks per core are running or waiting, averaged over a minute",
                load / cores
            ),
            format!(
                "load over 1, 5 and 15 minutes: {:.1}, {:.1}, {:.1}",
                snap.cpu.load_1, snap.cpu.load_5, snap.cpu.load_15
            ),
        ],
        suggested_tab: TabId::Cpu,
        culprit: None,
        value: load,
    })
}

/// More than a handful of zombie processes — a parent isn't reaping.
fn insight_zombie_party(snap: &Snapshot) -> Option<Insight> {
    let zombies: Vec<&crate::collect::ProcTick> =
        snap.procs.iter().filter(|p| p.state == 'Z').collect();
    if zombies.len() < 5 {
        return None;
    }
    let severity = if zombies.len() >= 25 {
        Severity::Crit
    } else {
        Severity::Warn
    };
    let parents: Vec<u32> = {
        let mut v: Vec<u32> = zombies.iter().map(|z| z.ppid).collect();
        v.sort_unstable();
        v.dedup();
        v.truncate(5);
        v
    };
    Some(Insight {
        rule: "zombies",
        severity,
        title: format!("{} zombie processes", zombies.len()),
        body: vec![
            format!(
                "their parent has not collected them: pid {}",
                parents
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            "They hold no memory or cpu, but the parent has a bug. Restarting it clears them."
                .into(),
        ],
        suggested_tab: TabId::Procs,
        culprit: None,
        value: zombies.len() as f32,
    })
}

/// Aggregate GPU util sustained near the ceiling. Reads the rolling
/// `gpu_util` ring (max-across-devices per tick) and looks for an average
/// ≥ 90% over the recent window, mirroring the memory-pressure pattern.
/// Skipped silently when no device has ever reported util in the window
/// (avoids firing on Linux NVIDIA without nvml installed).
fn insight_gpu_pegged(h: &History, snap: &Snapshot) -> Option<Insight> {
    let recent: Vec<f32> = h.gpu_util.tail(6);
    let last_n = 6usize.min(recent.len());
    if last_n < 3 {
        return None;
    }
    let window = &recent[recent.len() - last_n..];
    // If every sample in the window is exactly 0, no GPU is reporting util
    // at all — don't fire on missing data.
    if window.iter().all(|v| *v == 0.0) {
        return None;
    }
    let avg = window.iter().sum::<f32>() / last_n as f32;
    let severity = if avg >= 98.0 {
        Severity::Crit
    } else if avg >= 90.0 {
        Severity::Warn
    } else {
        return None;
    };
    let elapsed_secs = elapsed_secs_since(h, snap, last_n - 1);
    let top = crate::programs::group(&snap.procs)
        .into_iter()
        .filter(|p| p.gpu_pct.is_some_and(|g| g >= 1.0))
        .max_by(|a, b| {
            a.gpu_pct
                .unwrap_or(0.0)
                .total_cmp(&b.gpu_pct.unwrap_or(0.0))
        });
    let busiest = snap
        .gpus
        .iter()
        .filter_map(|g| g.util_pct.map(|u| (g, u)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(g, u)| format!("{} at {u:.0}%", g.name))
        .unwrap_or_else(|| "no per-device util reported".into());
    Some(Insight {
        rule: "gpu_busy",
        severity,
        title: format!("gpu {avg:.0}% busy for {elapsed_secs}s"),
        body: match top {
            Some(p) => vec![format!("mostly {}", p.name), busiest],
            None => vec![busiest],
        },
        suggested_tab: TabId::Gpu,
        culprit: None,
        value: avg,
    })
}

/// Memory a GPU has in use and can use. A GPU built into the CPU gets a small
/// fixed share that its driver fills first, and borrows system memory beyond
/// it, so both count. `None` when it is such a GPU and the borrowed part isn't
/// known (recordings made before 0.15).
pub fn gpu_memory(g: &GpuTick) -> Option<(u64, u64)> {
    let total = g.vram_total_bytes.filter(|t| *t > 0)?;
    let used = g.vram_used_bytes?;
    match (g.shared_used_bytes, g.shared_total_bytes) {
        (Some(su), Some(st)) => Some((used + su, total + st)),
        _ if total <= GIB => None,
        _ => Some((used, total)),
    }
}

/// Any GPU about to run out of memory. Doesn't need history — the moment
/// used/total crosses the threshold the user wants to know.
fn insight_vram_high(snap: &Snapshot) -> Option<Insight> {
    let (g, used, total) = snap
        .gpus
        .iter()
        .filter_map(|g| gpu_memory(g).map(|(u, t)| (g, u, t)))
        .max_by(|a, b| (a.1 as f32 / a.2 as f32).total_cmp(&(b.1 as f32 / b.2 as f32)))?;
    let pct = used as f32 / total as f32 * 100.0;
    let severity = if pct >= 95.0 {
        Severity::Crit
    } else if pct >= 85.0 {
        Severity::Warn
    } else {
        return None;
    };
    Some(Insight {
        rule: "gpu_memory",
        severity,
        title: format!("graphics memory {pct:.0}% full"),
        body: vec![
            format!("{} of {} on {}", fmt_bytes(used), fmt_bytes(total), g.name),
            "When it is full, programs slow down or fail. Closing one frees it.".into(),
        ],
        suggested_tab: TabId::Gpu,
        culprit: None,
        value: pct,
    })
}

/// Kernel-reported memory stall time (PSI, Linux). `full` means every
/// non-idle task was stalled at once — reclaim/thrash is actively
/// costing throughput, regardless of what %used says.
fn insight_psi_memory(snap: &Snapshot) -> Option<Insight> {
    let psi = snap.pressure.as_ref()?;
    let severity = if psi.mem_full >= 5.0 {
        Severity::Crit
    } else if psi.mem_some >= 10.0 {
        Severity::Warn
    } else {
        return None;
    };
    Some(Insight {
        rule: "memory_stall",
        severity,
        title: format!("programs wait for memory {:.0}% of the time", psi.mem_some),
        body: vec![
            format!("everything stands still for {:.0}% of it", psi.mem_full),
            format!(
                "memory {} of {} used, swap {} used",
                fmt_bytes(snap.mem.used_bytes),
                fmt_bytes(snap.mem.total_bytes),
                fmt_bytes(snap.mem.swap_used_bytes)
            ),
        ],
        suggested_tab: TabId::Memory,
        culprit: None,
        value: psi.mem_some,
    })
}

fn io_stalled(psi: &PressureTick) -> Option<Severity> {
    if psi.io_full >= 15.0 {
        Some(Severity::Crit)
    } else if psi.io_some >= 25.0 {
        Some(Severity::Warn)
    } else {
        None
    }
}

/// Whether the disk itself is doing anything. The kernel also counts a task
/// as waiting on io when it sleeps on something else, such as an idle
/// io_uring queue, and then reports a stall on a machine whose disk is idle.
fn disk_at_work(snap: &Snapshot) -> bool {
    match snap.disk_io.busy_pct {
        Some(b) => b >= 20.0,
        None => {
            snap.disk_io.read_rate + snap.disk_io.write_rate >= 5.0 * MIB as f64
                || snap.procs.iter().any(|p| p.state == 'D')
        }
    }
}

/// Kernel-reported IO stall time (PSI, Linux) — catches a saturated
/// disk even when raw throughput looks modest (small random IO).
fn insight_psi_io(h: &History, snap: &Snapshot) -> Option<Insight> {
    let psi = snap.pressure.as_ref()?;
    // The kernel's figure is an average over ten seconds, so one burst to the
    // disk must not be enough to blame the disk for it.
    let steady = (0..3)
        .filter_map(|back| h.session.nth_back(back))
        .all(disk_at_work);
    if !steady {
        return None;
    }
    let severity = io_stalled(psi).filter(|_| disk_at_work(snap))?;
    // Name the heaviest IO process to make the card actionable. Carries
    // the bare name alongside the prose so `compute()` can correlate
    // this card against others naming the same process.
    let (top_io_name, top_io) = snap
        .procs
        .iter()
        .max_by(|a, b| {
            (a.io_read_rate + a.io_write_rate).total_cmp(&(b.io_read_rate + b.io_write_rate))
        })
        .filter(|p| p.io_read_rate + p.io_write_rate > 0.0)
        .map(|p| {
            (
                Some(p.name.clone()),
                format!(
                    "{} uses it most, reading {} and writing {}",
                    p.name,
                    crate::ui::widgets::human_rate(p.io_read_rate),
                    crate::ui::widgets::human_rate(p.io_write_rate)
                ),
            )
        })
        .unwrap_or_else(|| (None, "no program stands out".into()));
    Some(Insight {
        rule: "disk_stall",
        severity,
        title: format!("programs wait for the disk {:.0}% of the time", psi.io_some),
        body: vec![top_io],
        suggested_tab: TabId::Disks,
        culprit: top_io_name,
        value: psi.io_some,
    })
}

/// A single process sustaining a heavy billed-power draw (macOS).
fn insight_energy_hog(h: &History, snap: &Snapshot) -> Option<Insight> {
    let (pid, ewma) = h
        .proc_power_ewma
        .iter()
        .map(|(pid, w)| (*pid, *w))
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    if ewma < 8.0 {
        return None;
    }
    let proc_ = snap.procs.iter().find(|p| p.pid == pid)?;
    let severity = if ewma >= 15.0 {
        Severity::Warn
    } else {
        Severity::Info
    };
    Some(Insight {
        rule: "energy",
        severity,
        title: format!("{} draws about {ewma:.0} W", proc_.name),
        body: vec![
            format!("pid {pid}, cpu {:.0}%", proc_.cpu_pct),
            "Estimated from the cpu's measured power and this process's share of it.".into(),
        ],
        suggested_tab: TabId::Power,
        culprit: Some(proc_.name.clone()),
        value: ewma,
    })
}

/// Leak heuristic: a process whose *honest* memory metric (footprint /
/// private — pages that are really its own) has grown substantially
/// and proportionally since we first saw it. RSS is deliberately not
/// used: shared-page noise makes it cry wolf.
fn insight_mem_leak(h: &History, snap: &Snapshot) -> Option<Insight> {
    // ~2 minutes of real elapsed time before judging -- not a tick
    // count, so this doesn't fire after 120 ticks of a fast tick rate
    // (well under 2 real minutes) or fail to fire after 2 real minutes
    // of a slow one. Both absolute and relative growth required so
    // neither big-but-stable nor tiny-but-doubling procs trip it.
    const MIN_DURATION: Duration = Duration::from_secs(120);
    const MIN_GROWTH: u64 = 256 * MIB;
    let (pid, (base, _first_seen, latest)) = h
        .proc_mem_track
        .iter()
        .filter(|(_, (base, first_seen, latest))| {
            snap.t.duration_since(*first_seen).unwrap_or_default() >= MIN_DURATION
                && latest.saturating_sub(*base) >= MIN_GROWTH
                && (*latest as f64) >= (*base as f64) * 1.3
        })
        .max_by_key(|(_, (base, _, latest))| latest.saturating_sub(*base))?;
    let proc_ = snap.procs.iter().find(|p| p.pid == *pid)?;
    let grown = latest.saturating_sub(*base);
    Some(Insight {
        rule: "leak",
        severity: Severity::Warn,
        title: format!(
            "{} grew by {}, a possible leak",
            proc_.name,
            fmt_bytes(grown)
        ),
        body: vec![format!(
            "pid {pid} went from {} to {}, shared pages not counted",
            fmt_bytes(*base),
            fmt_bytes(*latest)
        )],
        suggested_tab: TabId::Memory,
        culprit: Some(proc_.name.clone()),
        value: grown as f32,
    })
}

fn fmt_bytes(b: u64) -> String {
    crate::ui::widgets::human_bytes(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::{DiskUsageTick, MemTick, ProcTick};

    // ── Fixture builders ──────────────────────────────────────────────────

    fn proc(pid: u32, name: &str, cpu: f32, rss: u64, state: char) -> ProcTick {
        ProcTick {
            pid,
            name: name.into(),
            cpu_pct: cpu,
            mem_rss: rss,
            state,
            ..Default::default()
        }
    }

    fn snap(mem: MemTick, procs: Vec<ProcTick>, disks: Vec<DiskUsageTick>) -> Snapshot {
        Snapshot {
            mem,
            procs: procs.into(),
            disks,
            ..Default::default()
        }
    }

    fn mem(used: u64, total: u64, swap_used: u64, swap_total: u64) -> MemTick {
        MemTick {
            total_bytes: total,
            used_bytes: used,
            available_bytes: total.saturating_sub(used),
            swap_total_bytes: swap_total,
            swap_used_bytes: swap_used,
            ..Default::default()
        }
    }

    fn cpu(load_1: f32, cores: usize) -> crate::collect::CpuTick {
        crate::collect::CpuTick {
            load_1,
            load_5: load_1,
            load_15: load_1,
            usage_pct: 0.0,
            per_core: vec![0.0; cores],
        }
    }

    fn disk(mount: &str, used_pct: f32) -> DiskUsageTick {
        DiskUsageTick {
            mount_point: mount.into(),
            device: format!("/dev/{}", mount),
            fs_type: "ext4".into(),
            total_bytes: 100 * GIB,
            used_bytes: ((used_pct / 100.0) * 100.0 * GIB as f32) as u64,
            available_bytes: ((1.0 - used_pct / 100.0) * 100.0 * GIB as f32) as u64,
            usage_pct: used_pct,
            read_only: false,
        }
    }

    /// A read-only mount (composefs/overlay root, squashfs, …) at `used_pct`.
    fn disk_ro(mount: &str, fs_type: &str, used_pct: f32) -> DiskUsageTick {
        DiskUsageTick {
            fs_type: fs_type.into(),
            read_only: true,
            ..disk(mount, used_pct)
        }
    }

    fn empty_history() -> History {
        // Minimum cap that satisfies all heuristics' window checks.
        let mut h = History::new(60);
        let _ = &mut h;
        h
    }

    fn first_with(insights: &[Insight], rule: &str) -> Option<Insight> {
        insights.iter().find(|i| i.rule == rule).cloned()
    }

    // ── swap_thrash ───────────────────────────────────────────────────────

    #[test]
    fn swap_thrash_does_not_fire_below_threshold() {
        let mut h = empty_history();
        // Push 30 ticks of stable swap usage at 200 MIB.
        for _ in 0..30 {
            h.push(&snap(mem(0, 16 * GIB, 200 * MIB, 4 * GIB), vec![], vec![]));
        }
        let s = snap(mem(0, 16 * GIB, 200 * MIB, 4 * GIB), vec![], vec![]);
        let result = compute(&h, &s);
        assert!(first_with(&result, "swap").is_none());
    }

    #[test]
    fn swap_thrash_fires_warn_on_growth() {
        let mut h = empty_history();
        // 30 ticks at 100 MiB, then jump to 350 MiB (+250 MiB, > warn).
        for _ in 0..30 {
            h.push(&snap(mem(0, 16 * GIB, 100 * MIB, 4 * GIB), vec![], vec![]));
        }
        let final_swap = 350 * MIB;
        h.push(&snap(mem(0, 16 * GIB, final_swap, 4 * GIB), vec![], vec![]));
        let s = snap(mem(0, 16 * GIB, final_swap, 4 * GIB), vec![], vec![]);
        let result = compute(&h, &s);
        let ins = first_with(&result, "swap").expect("swap insight expected");
        assert_eq!(ins.severity, Severity::Warn);
    }

    #[test]
    fn swap_thrash_fires_crit_on_huge_growth() {
        let mut h = empty_history();
        for _ in 0..30 {
            h.push(&snap(mem(0, 16 * GIB, 100 * MIB, 4 * GIB), vec![], vec![]));
        }
        let final_swap = 700 * MIB; // +600 MiB > crit threshold (512)
        h.push(&snap(mem(0, 16 * GIB, final_swap, 4 * GIB), vec![], vec![]));
        let s = snap(mem(0, 16 * GIB, final_swap, 4 * GIB), vec![], vec![]);
        let result = compute(&h, &s);
        let ins = first_with(&result, "swap").expect("swap insight expected");
        assert_eq!(ins.severity, Severity::Crit);
    }

    #[test]
    fn swap_thrash_window_stays_real_after_session_eviction() {
        // Regression: the card used to read "in last 0s" once the swap series
        // outgrew the session ring -- minutes into any live run.
        let mut h = History::new(10);
        let t0 = std::time::SystemTime::UNIX_EPOCH;
        for i in 0..60u64 {
            h.push(&Snapshot {
                t: t0 + Duration::from_secs(i),
                mem: mem(0, 16 * GIB, 100 * MIB, 4 * GIB),
                ..Default::default()
            });
        }
        let s = Snapshot {
            t: t0 + Duration::from_secs(60),
            mem: mem(0, 16 * GIB, 700 * MIB, 4 * GIB),
            ..Default::default()
        };
        h.push(&s);
        let ins = first_with(&compute(&h, &s), "swap").expect("swap insight expected");
        // The session ring holds t=51..60, so the 30-tick window clamps to 9s.
        assert!(
            ins.title.contains("in 9s"),
            "expected a real window, got: {}",
            ins.title
        );
    }

    // ── runaway_proc (uses History::proc_cpu_ewma) ────────────────────────

    #[test]
    fn runaway_proc_does_not_fire_for_transient_spike() {
        let mut h = empty_history();
        // Quiet history then one spiking sample → EWMA still low.
        for _ in 0..10 {
            h.push(&snap(
                MemTick::default(),
                vec![proc(42, "calm", 5.0, 0, 'S')],
                vec![],
            ));
        }
        h.push(&snap(
            MemTick::default(),
            vec![proc(42, "calm", 95.0, 0, 'S')],
            vec![],
        ));
        let s = snap(
            MemTick::default(),
            vec![proc(42, "calm", 95.0, 0, 'S')],
            vec![],
        );
        let result = compute(&h, &s);
        assert!(first_with(&result, "runaway").is_none());
    }

    #[test]
    fn runaway_proc_fires_warn_when_sustained() {
        let mut h = empty_history();
        // Sustained 70% CPU pulls EWMA above the 50% warn line.
        for _ in 0..15 {
            h.push(&snap(
                MemTick::default(),
                vec![proc(42, "rustc", 70.0, 0, 'R')],
                vec![],
            ));
        }
        let s = snap(
            MemTick::default(),
            vec![proc(42, "rustc", 70.0, 0, 'R')],
            vec![],
        );
        let result = compute(&h, &s);
        let ins = first_with(&result, "runaway").expect("runaway insight expected");
        assert_eq!(ins.severity, Severity::Warn);
        assert!(ins.title.contains("rustc"));
    }

    #[test]
    fn runaway_proc_fires_crit_at_sustained_95pct() {
        let mut h = empty_history();
        for _ in 0..15 {
            h.push(&snap(
                MemTick::default(),
                vec![proc(42, "rustc", 99.0, 0, 'R')],
                vec![],
            ));
        }
        let s = snap(
            MemTick::default(),
            vec![proc(42, "rustc", 99.0, 0, 'R')],
            vec![],
        );
        let result = compute(&h, &s);
        let ins = first_with(&result, "runaway").expect("runaway insight expected");
        assert_eq!(ins.severity, Severity::Crit);
    }

    // ── disk_full ─────────────────────────────────────────────────────────

    #[test]
    fn disk_full_does_not_fire_below_85pct() {
        let h = empty_history();
        let s = snap(MemTick::default(), vec![], vec![disk("/", 80.0)]);
        let result = compute(&h, &s);
        assert!(first_with(&result, "disk_full").is_none());
    }

    #[test]
    fn disk_full_fires_warn_at_85pct() {
        let h = empty_history();
        let s = snap(MemTick::default(), vec![], vec![disk("/", 88.0)]);
        let result = compute(&h, &s);
        let ins = first_with(&result, "disk_full").expect("disk full insight expected");
        assert_eq!(ins.severity, Severity::Warn);
        assert_eq!(ins.suggested_tab, TabId::Disks);
    }

    #[test]
    fn disk_full_fires_crit_at_95pct() {
        let h = empty_history();
        let s = snap(MemTick::default(), vec![], vec![disk("/", 96.5)]);
        let result = compute(&h, &s);
        let ins = first_with(&result, "disk_full").expect("disk full insight expected");
        assert_eq!(ins.severity, Severity::Crit);
    }

    #[test]
    fn disk_full_ignores_readonly_composefs_root() {
        // Fedora Atomic / ostree roots are read-only composefs (fstype
        // `overlay`) reported at 100% full — must not warn (issue #9).
        let h = empty_history();
        let s = snap(
            MemTick::default(),
            vec![],
            vec![disk_ro("/", "overlay", 100.0)],
        );
        let result = compute(&h, &s);
        assert!(
            first_with(&result, "disk_full").is_none(),
            "read-only composefs root should not raise a disk-full insight"
        );
    }

    #[test]
    fn disk_full_picks_writable_mount_over_full_readonly_root() {
        // A full read-only root must be skipped in favor of the genuinely
        // actionable writable mount, not merely suppressed.
        let h = empty_history();
        let s = snap(
            MemTick::default(),
            vec![],
            vec![disk_ro("/", "overlay", 100.0), disk("/var", 91.0)],
        );
        let result = compute(&h, &s);
        let ins = first_with(&result, "disk_full").expect("writable mount should warn");
        assert_eq!(ins.severity, Severity::Warn);
        assert!(
            ins.title.contains("/var"),
            "insight should target the writable mount, got: {}",
            ins.title
        );
    }

    // ── memory_pressure ──────────────────────────────────────────────────

    #[test]
    fn memory_pressure_does_not_fire_at_normal_load() {
        let mut h = empty_history();
        for _ in 0..10 {
            h.push(&snap(mem(8 * GIB, 16 * GIB, 0, 0), vec![], vec![]));
        }
        let s = snap(mem(8 * GIB, 16 * GIB, 0, 0), vec![], vec![]);
        let result = compute(&h, &s);
        assert!(first_with(&result, "memory").is_none());
    }

    #[test]
    fn memory_pressure_fires_warn_at_85pct_sustained() {
        let mut h = empty_history();
        for _ in 0..10 {
            h.push(&snap(
                mem(15 * GIB - 200 * MIB, 16 * GIB, 0, 0),
                vec![],
                vec![],
            ));
        }
        let s = snap(mem(15 * GIB - 200 * MIB, 16 * GIB, 0, 0), vec![], vec![]);
        let result = compute(&h, &s);
        let ins = first_with(&result, "memory").expect("memory pressure expected");
        assert_eq!(ins.severity, Severity::Warn);
    }

    #[test]
    fn memory_pressure_fires_crit_at_95pct() {
        let mut h = empty_history();
        for _ in 0..10 {
            h.push(&snap(mem(155 * GIB / 10, 16 * GIB, 0, 0), vec![], vec![]));
        }
        let s = snap(mem(155 * GIB / 10, 16 * GIB, 0, 0), vec![], vec![]);
        let result = compute(&h, &s);
        let ins = first_with(&result, "memory").expect("memory pressure expected");
        assert_eq!(ins.severity, Severity::Crit);
    }

    // ── high_load ────────────────────────────────────────────────────────

    #[test]
    fn high_load_does_not_fire_under_warn_threshold() {
        let h = empty_history();
        let mut s = Snapshot::default();
        s.cpu = cpu(7.0, 8); // 7 < 8 * 1.5 = 12 → quiet
        let result = compute(&h, &s);
        assert!(first_with(&result, "load").is_none());
    }

    #[test]
    fn high_load_fires_warn_at_2x_cores() {
        let h = empty_history();
        let mut s = Snapshot::default();
        s.cpu = cpu(20.0, 8); // 20 > 8 * 2 = 16
        let result = compute(&h, &s);
        let ins = first_with(&result, "load").expect("high-load insight expected");
        assert_eq!(ins.severity, Severity::Warn);
    }

    #[test]
    fn high_load_fires_crit_at_4x_cores() {
        let h = empty_history();
        let mut s = Snapshot::default();
        s.cpu = cpu(40.0, 8); // 40 > 8 * 4 = 32
        let result = compute(&h, &s);
        let ins = first_with(&result, "load").expect("high-load insight expected");
        assert_eq!(ins.severity, Severity::Crit);
    }

    // ── zombie_party ──────────────────────────────────────────────────────

    #[test]
    fn zombie_party_does_not_fire_below_5() {
        let h = empty_history();
        let procs = (0..4).map(|i| proc(i, "z", 0.0, 0, 'Z')).collect();
        let s = snap(MemTick::default(), procs, vec![]);
        let result = compute(&h, &s);
        assert!(first_with(&result, "zombies").is_none());
    }

    #[test]
    fn zombie_party_fires_warn_at_5_zombies() {
        let h = empty_history();
        let procs = (0..7).map(|i| proc(i, "z", 0.0, 0, 'Z')).collect();
        let s = snap(MemTick::default(), procs, vec![]);
        let result = compute(&h, &s);
        let ins = first_with(&result, "zombies").expect("zombie insight expected");
        assert_eq!(ins.severity, Severity::Warn);
    }

    #[test]
    fn zombie_party_fires_crit_at_25_plus() {
        let h = empty_history();
        let procs = (0..30).map(|i| proc(i, "z", 0.0, 0, 'Z')).collect();
        let s = snap(MemTick::default(), procs, vec![]);
        let result = compute(&h, &s);
        let ins = first_with(&result, "zombies").expect("zombie insight expected");
        assert_eq!(ins.severity, Severity::Crit);
    }

    // ── gpu_pegged ───────────────────────────────────────────────────────

    fn snap_with_gpu(
        util: Option<f32>,
        vram_used: Option<u64>,
        vram_total: Option<u64>,
    ) -> Snapshot {
        Snapshot {
            gpus: vec![GpuTick {
                name: "TestGPU".into(),
                vendor: "TestCorp".into(),
                util_pct: util,
                vram_used_bytes: vram_used,
                vram_total_bytes: vram_total,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn gpu_pegged_does_not_fire_for_idle_gpu() {
        let mut h = empty_history();
        for _ in 0..10 {
            h.push(&snap_with_gpu(Some(15.0), None, None));
        }
        let s = snap_with_gpu(Some(15.0), None, None);
        let result = compute(&h, &s);
        assert!(first_with(&result, "gpu_busy").is_none());
    }

    #[test]
    fn gpu_pegged_does_not_fire_when_no_util_reported() {
        // Linux NVIDIA-without-nvml shape: util_pct = None on every tick →
        // gpu_util ring is all-zero → don't fire.
        let mut h = empty_history();
        for _ in 0..10 {
            h.push(&snap_with_gpu(None, None, None));
        }
        let s = snap_with_gpu(None, None, None);
        let result = compute(&h, &s);
        assert!(first_with(&result, "gpu_busy").is_none());
    }

    #[test]
    fn gpu_pegged_fires_warn_at_sustained_90pct() {
        let mut h = empty_history();
        for _ in 0..10 {
            h.push(&snap_with_gpu(Some(92.0), None, None));
        }
        let s = snap_with_gpu(Some(92.0), None, None);
        let result = compute(&h, &s);
        let ins = first_with(&result, "gpu_busy").expect("gpu pegged expected");
        assert_eq!(ins.severity, Severity::Warn);
        assert_eq!(ins.suggested_tab, TabId::Gpu);
    }

    #[test]
    fn gpu_pegged_fires_crit_at_sustained_98pct() {
        let mut h = empty_history();
        for _ in 0..10 {
            h.push(&snap_with_gpu(Some(99.0), None, None));
        }
        let s = snap_with_gpu(Some(99.0), None, None);
        let result = compute(&h, &s);
        let ins = first_with(&result, "gpu_busy").expect("gpu pegged expected");
        assert_eq!(ins.severity, Severity::Crit);
    }

    #[test]
    fn gpu_pegged_does_not_fire_for_single_spike() {
        let mut h = empty_history();
        for _ in 0..10 {
            h.push(&snap_with_gpu(Some(20.0), None, None));
        }
        // One tick at 100% — average over last 6 stays well below 90%.
        h.push(&snap_with_gpu(Some(100.0), None, None));
        let s = snap_with_gpu(Some(100.0), None, None);
        let result = compute(&h, &s);
        assert!(first_with(&result, "gpu_busy").is_none());
    }

    // ── vram_high ────────────────────────────────────────────────────────

    #[test]
    fn vram_high_does_not_fire_below_85pct() {
        let h = empty_history();
        let s = snap_with_gpu(Some(50.0), Some(8 * GIB), Some(16 * GIB)); // 50%
        assert!(first_with(&compute(&h, &s), "gpu_memory").is_none());
    }

    #[test]
    fn vram_high_fires_warn_at_85pct() {
        let h = empty_history();
        let s = snap_with_gpu(Some(50.0), Some(14 * GIB), Some(16 * GIB)); // 87.5%
        let ins = first_with(&compute(&h, &s), "gpu_memory").expect("vram insight expected");
        assert_eq!(ins.severity, Severity::Warn);
    }

    #[test]
    fn vram_high_fires_crit_at_95pct() {
        let h = empty_history();
        let s = snap_with_gpu(Some(50.0), Some(16 * GIB - 200 * MIB), Some(16 * GIB)); // ~98.8%
        let ins = first_with(&compute(&h, &s), "gpu_memory").expect("vram insight expected");
        assert_eq!(ins.severity, Severity::Crit);
    }

    #[test]
    fn vram_high_skips_devices_without_total() {
        let h = empty_history();
        // VRAM total unknown — can't compute fraction, must not fire.
        let s = snap_with_gpu(Some(50.0), Some(8 * GIB), None);
        assert!(first_with(&compute(&h, &s), "gpu_memory").is_none());
    }

    // ── elapsed_secs_since ───────────────────────────────────────────────

    #[test]
    fn elapsed_secs_since_reads_real_time_not_tick_count() {
        // Five ticks spaced 4s apart -- a deliberately unusual rate so a
        // tick-count-based answer (5, or 4) and the real-time answer (16)
        // are obviously different numbers, not off-by-one variants of the
        // same one.
        let mut h = empty_history();
        let t0 = std::time::SystemTime::UNIX_EPOCH;
        for i in 0..5u64 {
            h.push(&Snapshot {
                t: t0 + Duration::from_secs(i * 4),
                ..Default::default()
            });
        }
        let now = Snapshot {
            t: t0 + Duration::from_secs(4 * 4),
            ..Default::default()
        };
        // 4 back = the oldest of the 5 pushed ticks (t=0s).
        assert_eq!(elapsed_secs_since(&h, &now, 4), 16);
        // 1 back = the 4th pushed tick (t=12s) -- 4s before now.
        assert_eq!(elapsed_secs_since(&h, &now, 1), 4);
    }

    #[test]
    fn elapsed_secs_since_survives_session_ring_eviction() {
        // The live TUI runs `History::new(120)`: 120 snapshots in the session
        // ring, but 2048 samples in every metric series. After a couple of
        // minutes a metric window reaches back past what the session ring
        // still holds, and the answer has to stay a real measured number.
        let mut h = History::new(10);
        let t0 = std::time::SystemTime::UNIX_EPOCH;
        for i in 0..40u64 {
            h.push(&Snapshot {
                t: t0 + Duration::from_secs(i),
                ..Default::default()
            });
        }
        // Series kept all 40 samples; the session ring kept only t=30..39.
        assert_eq!(h.mem.len(), 40);
        assert_eq!(h.session.len(), 10);
        let now = Snapshot {
            t: t0 + Duration::from_secs(39),
            ..Default::default()
        };
        // Inside the session ring: exact.
        assert_eq!(elapsed_secs_since(&h, &now, 5), 5);
        // Past its oldest sample (t=30s): clamped to 9s, not 0.
        assert_eq!(elapsed_secs_since(&h, &now, 30), 9);
    }

    #[test]
    fn elapsed_secs_since_on_empty_history_is_zero() {
        let h = empty_history();
        let now = Snapshot::default();
        assert_eq!(elapsed_secs_since(&h, &now, 0), 0);
    }

    // ── mem_leak ─────────────────────────────────────────────────────────

    fn leak_proc(pid: u32, footprint: u64) -> ProcTick {
        ProcTick {
            pid,
            name: "leaky".into(),
            mem_footprint: Some(footprint),
            ..Default::default()
        }
    }

    #[test]
    fn mem_leak_does_not_fire_on_tick_count_alone_at_a_fast_tick_rate() {
        // 120 ticks (the old MIN_TICKS) at 100ms each is only 12 real
        // seconds -- must not fire despite hitting the old tick-count
        // threshold, since growth and ratio both clear their gates too.
        let mut h = empty_history();
        let t0 = std::time::SystemTime::UNIX_EPOCH;
        for i in 0..120u64 {
            h.push(&Snapshot {
                t: t0 + Duration::from_millis(i * 100),
                procs: vec![leak_proc(42, 100 * MIB + i * 3 * MIB)].into(),
                ..Default::default()
            });
        }
        let last = Snapshot {
            t: t0 + Duration::from_millis(119 * 100),
            procs: vec![leak_proc(42, 100 * MIB + 119 * 3 * MIB)].into(),
            ..Default::default()
        };
        assert!(first_with(&compute(&h, &last), "leak").is_none());
    }

    #[test]
    fn mem_leak_fires_on_real_elapsed_time_with_few_ticks() {
        // Only 5 ticks, but 30s apart -- 120s of real elapsed growth
        // despite being far short of the old MIN_TICKS=120 tick count.
        let mut h = empty_history();
        let t0 = std::time::SystemTime::UNIX_EPOCH;
        for i in 0..5u64 {
            h.push(&Snapshot {
                t: t0 + Duration::from_secs(i * 30),
                procs: vec![leak_proc(7, 100 * MIB + i * 100 * MIB)].into(),
                ..Default::default()
            });
        }
        let last = Snapshot {
            t: t0 + Duration::from_secs(4 * 30),
            procs: vec![leak_proc(7, 100 * MIB + 4 * 100 * MIB)].into(),
            ..Default::default()
        };
        let result = compute(&h, &last);
        assert!(first_with(&result, "leak").is_some());
    }

    #[test]
    fn mem_leak_does_not_fire_below_min_growth_even_over_time() {
        let mut h = empty_history();
        let t0 = std::time::SystemTime::UNIX_EPOCH;
        for i in 0..5u64 {
            // Only ~50 MiB of growth total -- under MIN_GROWTH (256 MiB).
            h.push(&Snapshot {
                t: t0 + Duration::from_secs(i * 30),
                procs: vec![leak_proc(7, 100 * MIB + i * 10 * MIB)].into(),
                ..Default::default()
            });
        }
        let last = Snapshot {
            t: t0 + Duration::from_secs(4 * 30),
            procs: vec![leak_proc(7, 100 * MIB + 4 * 10 * MIB)].into(),
            ..Default::default()
        };
        assert!(first_with(&compute(&h, &last), "leak").is_none());
    }

    // ── cpu_baseline_deviation ───────────────────────────────────────────

    fn cpu_snap(usage_pct: f32) -> Snapshot {
        Snapshot {
            cpu: crate::collect::CpuTick {
                usage_pct,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn push_stable_cpu(h: &mut History, n: usize, usage_pct: f32) {
        for _ in 0..n {
            h.push(&cpu_snap(usage_pct));
        }
    }

    /// Alternates `mean - spread` / `mean + spread` rather than one
    /// constant value -- a real machine's CPU usage always jitters at
    /// least a little, and a perfectly flat synthetic baseline gives a
    /// stddev of exactly zero, which the insight's noise floor then
    /// treats identically to genuine idle noise regardless of the
    /// baseline's absolute level. A test built on a zero-variance
    /// baseline can't actually distinguish "busy but stable" from
    /// "idle but stable" -- both look like z=huge for the same
    /// absolute step, which isn't the behavior being tested for.
    fn push_jittery_cpu(h: &mut History, n: usize, mean: f32, spread: f32) {
        for i in 0..n {
            let v = if i % 2 == 0 {
                mean - spread
            } else {
                mean + spread
            };
            h.push(&cpu_snap(v));
        }
    }

    #[test]
    fn cpu_baseline_does_not_fire_with_too_little_history() {
        let mut h = empty_history();
        // One short of BASELINE_MIN_SAMPLES -- even an extreme spike
        // shouldn't fire without enough of a baseline to judge it against.
        push_stable_cpu(&mut h, 58, 2.0);
        h.push(&cpu_snap(99.0));
        let last = cpu_snap(99.0);
        assert!(first_with(&compute(&h, &last), "cpu_unusual").is_none());
    }

    #[test]
    fn cpu_baseline_fires_on_a_large_spike_after_a_stable_low_baseline() {
        let mut h = empty_history();
        // A desktop-like baseline: consistently near-idle.
        push_stable_cpu(&mut h, 90, 2.0);
        push_stable_cpu(&mut h, 5, 40.0);
        let last = cpu_snap(40.0);
        let result = compute(&h, &last);
        let ins = first_with(&result, "cpu_unusual")
            .expect("a large spike off a stable low baseline should fire");
        assert_eq!(ins.suggested_tab, TabId::Cpu);
    }

    #[test]
    fn cpu_baseline_does_not_fire_for_a_machine_that_is_normally_busy() {
        // A server-like baseline: consistently busy. The same 60%
        // absolute value that fires against a 2%-idle baseline must
        // NOT fire here -- the whole point of a baseline over a fixed
        // threshold.
        let mut h = empty_history();
        push_jittery_cpu(&mut h, 90, 55.0, 5.0);
        push_stable_cpu(&mut h, 5, 60.0);
        let last = cpu_snap(60.0);
        assert!(first_with(&compute(&h, &last), "cpu_unusual").is_none());
    }

    #[test]
    fn cpu_baseline_ignores_trivial_noise_around_a_near_zero_baseline() {
        // A near-flat baseline floors its effective stddev so a tiny
        // absolute wobble (here, 2% -> 8%) doesn't register as a huge
        // z-score purely because the raw stddev is near zero.
        let mut h = empty_history();
        push_stable_cpu(&mut h, 90, 2.0);
        push_stable_cpu(&mut h, 5, 8.0);
        let last = cpu_snap(8.0);
        assert!(first_with(&compute(&h, &last), "cpu_unusual").is_none());
    }

    // ── correlate_shared_culprits ────────────────────────────────────────

    #[test]
    fn correlation_fires_when_one_process_drives_two_symptoms() {
        // A single process both hogging CPU (runaway_proc) and holding
        // the most swap (swap_thrash's culprit) should surface one
        // additional card naming it as the common thread.
        let mut h = empty_history();
        for _ in 0..30 {
            h.push(&snap(mem(0, 16 * GIB, 100 * MIB, 4 * GIB), vec![], vec![]));
        }
        let hog = proc(42, "leaky-hog", 95.0, 0, 'R');
        let mut hog_with_swap = hog.clone();
        hog_with_swap.mem_swap = Some(700 * MIB);
        h.push(&snap(
            mem(15 * GIB, 16 * GIB, 700 * MIB, 4 * GIB),
            vec![hog_with_swap.clone()],
            vec![],
        ));
        let mut ewma = std::collections::HashMap::new();
        ewma.insert(42u32, 95.0);
        h.proc_cpu_ewma = ewma;
        let s = snap(
            mem(15 * GIB, 16 * GIB, 700 * MIB, 4 * GIB),
            vec![hog_with_swap],
            vec![],
        );
        let result = compute(&h, &s);
        assert!(first_with(&result, "runaway").is_some());
        assert!(first_with(&result, "swap").is_some());
        let correlated = first_with(&result, SHARED_CAUSE)
            .expect("shared culprit across two cards should produce a correlation card");
        assert_eq!(correlated.culprit.as_deref(), Some("leaky-hog"));
        assert_eq!(correlated.severity, Severity::Crit);
    }

    #[test]
    fn correlate_shared_culprits_ignores_a_culprit_named_only_once() {
        let cards = vec![Insight {
            rule: "test",
            severity: Severity::Warn,
            title: "solo".into(),
            body: vec![],
            value: 0.0,
            suggested_tab: TabId::Procs,
            culprit: Some("lonely-proc".into()),
        }];
        assert!(correlate_shared_culprits(&cards).is_empty());
    }

    #[test]
    fn correlate_shared_culprits_groups_by_exact_name() {
        let cards = vec![
            Insight {
                rule: "test",
                severity: Severity::Warn,
                title: "a".into(),
                body: vec![],
                value: 0.0,
                suggested_tab: TabId::Procs,
                culprit: Some("shared".into()),
            },
            Insight {
                rule: "test",
                severity: Severity::Crit,
                title: "b".into(),
                body: vec![],
                value: 0.0,
                suggested_tab: TabId::Memory,
                culprit: Some("shared".into()),
            },
            Insight {
                rule: "test",
                severity: Severity::Info,
                title: "c".into(),
                body: vec![],
                value: 0.0,
                suggested_tab: TabId::Gpu,
                culprit: Some("other".into()),
            },
        ];
        let correlated = correlate_shared_culprits(&cards);
        assert_eq!(correlated.len(), 1);
        assert_eq!(correlated[0].culprit.as_deref(), Some("shared"));
        assert_eq!(correlated[0].body, vec!["a".to_string(), "b".to_string()]);
    }

    // ── compute() ordering / capping ──────────────────────────────────────

    #[test]
    fn compute_sorts_crit_before_warn() {
        let mut h = empty_history();
        // Build a state that triggers WARN swap_thrash AND CRIT disk_full.
        for _ in 0..30 {
            h.push(&snap(mem(0, 16 * GIB, 100 * MIB, 4 * GIB), vec![], vec![]));
        }
        let final_swap = 350 * MIB;
        h.push(&snap(mem(0, 16 * GIB, final_swap, 4 * GIB), vec![], vec![]));
        let s = snap(
            mem(0, 16 * GIB, final_swap, 4 * GIB),
            vec![],
            vec![disk("/", 96.0)],
        );
        let result = compute(&h, &s);
        assert!(result.len() >= 2);
        assert_eq!(result[0].severity, Severity::Crit);
        // Subsequent items are <= the first.
        for w in result.windows(2) {
            assert!(w[0].severity >= w[1].severity);
        }
    }

    #[test]
    fn compute_caps_at_six_cards() {
        // Construct a Snapshot that lights up every heuristic.
        let mut h = empty_history();
        for _ in 0..30 {
            h.push(&snap(
                mem(15 * GIB, 16 * GIB, 100 * MIB, 4 * GIB),
                vec![proc(42, "rustc", 95.0, 0, 'R')],
                vec![],
            ));
        }
        let final_swap = 700 * MIB;
        let zombies: Vec<ProcTick> = (0..30).map(|i| proc(100 + i, "z", 0.0, 0, 'Z')).collect();
        let mut all_procs = vec![proc(42, "rustc", 95.0, 0, 'R')];
        all_procs.extend(zombies);
        h.push(&snap(
            mem(15 * GIB, 16 * GIB, final_swap, 4 * GIB),
            all_procs.clone(),
            vec![],
        ));
        let mut s = snap(
            mem(15 * GIB, 16 * GIB, final_swap, 4 * GIB),
            all_procs,
            vec![disk("/", 96.0), disk("/data", 99.0)],
        );
        s.cpu = cpu(40.0, 8);
        let result = compute(&h, &s);
        assert!(
            result.len() <= 6,
            "should cap at 6 cards, got {}",
            result.len()
        );
    }

    // ── cpu, heat, memory jumps ──────────────────────────────────────────

    /// One sample a second.
    fn at(secs: u64, s: Snapshot) -> Snapshot {
        Snapshot {
            t: SystemTime::UNIX_EPOCH + Duration::from_secs(1000 + secs),
            ..s
        }
    }

    fn run(samples: Vec<Snapshot>) -> Vec<Insight> {
        let mut h = empty_history();
        let mut last = Snapshot::default();
        for (i, s) in samples.into_iter().enumerate() {
            last = at(i as u64, s);
            h.push(&last);
        }
        compute(&h, &last)
    }

    #[test]
    fn a_busy_machine_informs_and_a_full_one_warns() {
        assert!(first_with(&run(vec![cpu_snap(80.0); 2]), "cpu").is_none());
        let busy = first_with(&run(vec![cpu_snap(80.0); 30]), "cpu").unwrap();
        assert_eq!(busy.severity, Severity::Info);
        let brief = first_with(&run(vec![cpu_snap(97.0); 5]), "cpu").unwrap();
        assert_eq!(brief.severity, Severity::Info);
        let full = first_with(&run(vec![cpu_snap(97.0); 15]), "cpu").unwrap();
        assert_eq!(full.severity, Severity::Warn);
    }

    #[test]
    fn a_core_is_judged_against_the_machine() {
        let sample = |cores: usize| Snapshot {
            cpu: cpu(1.0, cores),
            procs: vec![proc(42, "loop", 99.0, 0, 'R')].into(),
            ..Default::default()
        };
        let small = first_with(&run(vec![sample(1); 20]), "runaway").unwrap();
        assert_eq!(small.severity, Severity::Crit);
        // One of 24 cores for twenty seconds is a program doing its work.
        assert!(first_with(&run(vec![sample(24); 20]), "runaway").is_none());
        let long = first_with(&run(vec![sample(24); 70]), "runaway").unwrap();
        assert_eq!(long.severity, Severity::Warn);
    }

    #[test]
    fn heat_needs_two_samples_and_warns_near_the_limit() {
        let hot = |temp_c| {
            let mut s = Snapshot::default();
            s.power.thermal_zones = vec![crate::collect::ThermalZone {
                name: "k10temp Tctl".into(),
                temp_c,
            }];
            s
        };
        assert!(first_with(&run(vec![hot(60.0), hot(99.0)]), "heat").is_none());
        let warm = first_with(&run(vec![hot(88.0); 3]), "heat").unwrap();
        assert_eq!(warm.severity, Severity::Info);
        assert!(warm.body[0].starts_with("cpu at 88"), "{:?}", warm.body);
        let limit = first_with(&run(vec![hot(97.0); 3]), "heat").unwrap();
        assert_eq!(limit.severity, Severity::Warn);
    }

    #[test]
    fn a_process_list_behind_the_load_names_nobody() {
        let sample = |cpu| {
            let mut s = snap(
                MemTick::default(),
                vec![proc(1, "previous", cpu, 0, 'S')],
                vec![],
            );
            s.cpu.usage_pct = 50.0;
            s.cpu.per_core = vec![50.0; 8];
            // Measured, so what is missing is not short-lived processes.
            for p in &mut s.procs {
                p.ended_children_cpu_pct = Some(0.0);
            }
            s
        };
        assert_eq!(cpu_users(&sample(0.0)).1, "not yet traced to a program");
        assert_eq!(cpu_users(&sample(20.0)).1, "not yet traced to a program");
        assert_eq!(cpu_users(&sample(390.0)).1, "mostly previous");
    }

    #[test]
    fn a_memory_jump_names_its_program_or_says_nobody_has_it() {
        let sample = |used: u64, held: u64, files: u64| {
            let mut m = mem(used, 64 * GIB, 0, 0);
            m.shmem_bytes = Some(files);
            snap(m, vec![proc(7, "hog", 0.0, held, 'S')], vec![])
        };
        let before = vec![sample(8 * GIB, GIB, 0); 5];

        let mut taken = before.clone();
        taken.extend(vec![sample(30 * GIB, 23 * GIB, 0); 7]);
        let i = first_with(&run(taken), "memory_jump").unwrap();
        assert_eq!(i.severity, Severity::Info);
        assert_eq!(i.culprit.as_deref(), Some("hog"));

        // Written to /tmp: used memory rose, and no process grew.
        let mut files = before.clone();
        files.extend(vec![sample(30 * GIB, GIB, 22 * GIB); 7]);
        let i = first_with(&run(files), "memory_jump").unwrap();
        assert_eq!(i.severity, Severity::Warn);
        assert!(i.body[1].contains("tmpfs"), "{:?}", i.body);

        // Three programs with a third each: held, though by no single one.
        let three = |used: u64, each: u64| {
            let procs = ["a", "b", "c"].iter().enumerate();
            let procs = procs.map(|(i, n)| proc(i as u32 + 1, n, 0.0, each, 'S'));
            snap(mem(used, 64 * GIB, 0, 0), procs.collect(), vec![])
        };
        let mut shared = vec![three(8 * GIB, GIB); 5];
        shared.extend(vec![three(20 * GIB, 5 * GIB); 7]);
        let i = first_with(&run(shared), "memory_jump").unwrap();
        assert_eq!((i.severity, i.culprit), (Severity::Info, None));
        assert!(i.body[0].contains("a 4.0 GB, b 4.0 GB"), "{:?}", i.body);

        // Too early to tell: the process list may still be the old one.
        let mut early = before.clone();
        early.extend(vec![sample(30 * GIB, GIB, 22 * GIB); 2]);
        let i = first_with(&run(early), "memory_jump").unwrap();
        assert_eq!(i.severity, Severity::Info);

        assert!(first_with(&run(before), "memory_jump").is_none());
    }

    #[test]
    fn an_io_stall_on_an_idle_disk_is_explained_not_raised() {
        let mut s = Snapshot {
            pressure: Some(PressureTick {
                io_some: 66.0,
                io_full: 60.0,
                ..Default::default()
            }),
            ..Default::default()
        };
        s.disk_io.busy_pct = Some(0.5);
        assert!(first_with(&compute(&empty_history(), &s), "disk_stall").is_none());
        assert_eq!(not_raised(&s).len(), 1);
        s.disk_io.busy_pct = Some(95.0);
        assert!(first_with(&compute(&empty_history(), &s), "disk_stall").is_some());
        assert!(not_raised(&s).is_empty());
    }

    #[test]
    fn a_full_fixed_share_is_not_full_graphics_memory() {
        let mut s = snap_with_gpu(None, Some(490 * MIB), Some(512 * MIB));
        assert!(first_with(&compute(&empty_history(), &s), "gpu_memory").is_none());
        assert_eq!(not_raised(&s).len(), 1);
        s.gpus[0].shared_used_bytes = Some(47 * GIB);
        s.gpus[0].shared_total_bytes = Some(48 * GIB);
        assert!(first_with(&compute(&empty_history(), &s), "gpu_memory").is_some());
        assert!(not_raised(&s).is_empty());
    }

    #[test]
    fn every_rule_that_can_fire_has_a_plain_name() {
        let src = include_str!("mod.rs");
        let code = &src[..src.find("mod tests {").unwrap()];
        for part in code.split("rule: \"").skip(1) {
            let rule = part.split('"').next().unwrap();
            assert!(RULES.iter().any(|(r, _)| *r == rule), "{rule}");
        }
    }
}
