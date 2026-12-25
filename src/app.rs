use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::Terminal;

use std::collections::HashMap;

pub use crate::collect::Snapshot;
use crate::collect::{CollectorHandle, ProcTick, QuickMap, Ring};
use crate::ui::mouse::Hit;
// Only the tests drive a `Collector` directly; live sampling goes through
// the worker thread.
#[cfg(test)]
use crate::collect::Collector;
use crate::config::{SyswatchConfig, MAX_TICK_MS, MIN_TICK_MS};
use crate::insights::{self, Incidents, Insight};
use crate::tabs;
use crate::ui::chrome;
use crate::ui::graph::{GraphStyle, Window};
use crate::ui::tty;

pub struct Options {
    pub start_tab: Option<String>,
    /// Source of truth for tick_ms / theme / graph_style / default_tab.
    /// CLI overrides are applied to this struct in main() before handoff.
    pub config: SyswatchConfig,
    /// The config without those overrides, so the settings popup can tell
    /// whether what is in use is also what is saved.
    pub saved_config: SyswatchConfig,
    /// A `--replay` invocation. When Some, the run loop skips live
    /// collection entirely and the user scrubs through the recorded
    /// ticks instead. `total` is a cheap pre-count (`recording::count`)
    /// so `History`'s rings can be sized correctly up front without
    /// ever materializing the whole recording into a `Vec<Snapshot>` --
    /// `run()` streams it tick by tick from `recording::RecordingReader`
    /// straight into `History::push`.
    pub replay: Option<ReplaySource>,
    /// Start in the Lite view (`--lite`). Opt-in only.
    pub lite: bool,
    /// Start in the Dense view. Overrides `view` in config.toml for this run.
    pub dense: bool,
}

/// A `--replay` target: the recording's path plus a cheap pre-count of
/// how many ticks it holds, so the caller can size `History`'s rings
/// before streaming the file in.
pub struct ReplaySource {
    pub path: PathBuf,
    pub total: usize,
}

/// Snapshots the live session keeps to look back through.
pub const SESSION_CAP: usize = 240;

/// How far the session may grow while the user is looking back. New samples
/// keep arriving, and the moment on screen must not be pushed out from under
/// them the second it becomes the oldest. A snapshot can exceed 100 KB, so
/// this is bounded too.
const PINNED_SESSION_CAP: usize = 480;

pub struct History {
    /// Aggregate CPU usage % (0..100), one sample per tick.
    pub cpu: Ring<f32>,
    /// Memory used / total ratio (0..1).
    pub mem: Ring<f32>,
    /// Swap used in bytes — used by the swap-thrash heuristic.
    pub swap: Ring<u64>,
    /// Net rx+tx bytes/sec aggregated.
    pub net_rate: Ring<f64>,
    /// Disk rd+wr bytes/sec aggregated.
    pub io_rate: Ring<f64>,
    /// Net rx and tx kept apart, bytes/sec. The Dense view mirrors them around
    /// a shared axis, which the summed `net_rate` cannot express: a backup and
    /// a restore are the same total and opposite shapes.
    pub net_rx: Ring<f64>,
    pub net_tx: Ring<f64>,
    /// Disk read and write kept apart, bytes/sec, for the same reason.
    pub io_read: Ring<f64>,
    pub io_write: Ring<f64>,
    /// Per-logical-core usage % (0..100), one ring per core, grown to match
    /// the core count the first time a snapshot reports it. Snapshots only
    /// carry the current tick, so the Dense view's per-core sparklines need
    /// their own history — a flat band at the current value would render every
    /// core identically at exactly the moment you need to tell them apart.
    pub per_core: Vec<Ring<f32>>,
    /// Aggregate GPU usage % (0..100), max across all detected devices per
    /// tick — captures the "any GPU is busy" signal regardless of which one.
    /// 0 when no GPU exposes live util (Linux NVIDIA without nvml, etc.).
    pub gpu_util: Ring<f32>,
    /// Per-device GPU util % (0..100) keyed by device name, one sample per
    /// tick. Parallel to `gpu_util` (the cross-device max) but preserves each
    /// device's own line so the GPU tab can draw a sparkline per card. Series
    /// are created lazily as devices appear and only get a sample on ticks
    /// where the device reports `util_pct` — a device that never exposes live
    /// util keeps no series, so the tab shows its honest "no live util" state
    /// instead of a fake flat-zero graph.
    pub gpu_util_by_name: HashMap<String, Ring<f32>>,
    /// Per-device VRAM used fraction (0..1) keyed by device name. Same lazy,
    /// only-when-reported discipline as `gpu_util_by_name`: a sample lands
    /// only on ticks where the device reports both a total and a used figure,
    /// so devices that don't expose VRAM usage keep no series.
    pub gpu_vram_by_name: HashMap<String, Ring<f32>>,
    /// Per-pid CPU EWMA, decayed each tick. Pids absent in the latest tick
    /// are pruned. Values are 0..100. The runaway-proc heuristic reads this
    /// to find processes whose load is sustained, not transient.
    pub proc_cpu_ewma: HashMap<u32, f32>,
    /// Per-pid billed-power EWMA (macOS) — smooths the 2s sampler so
    /// the energy-hog insight doesn't fire on one busy window.
    pub proc_power_ewma: HashMap<u32, f32>,
    /// Per-pid leak tracking over detailed memory (footprint on macOS,
    /// private on Linux): pid → (baseline, first observed, latest). The
    /// timestamp is `Snapshot::t` at first sighting, not a tick count --
    /// `insight_mem_leak`'s "sustained growth" window is a real time
    /// duration, honest across a live tick-rate change or a replay
    /// recorded at a different rate than it was captured at.
    /// Only procs the memory sampler covers (top-N by RSS) are tracked.
    pub proc_mem_track: HashMap<u32, (u64, SystemTime, u64)>,
    /// When each sample was taken, as deep as the metric series, so a graph
    /// can put clock times under a window the session ring no longer covers.
    pub times: Ring<SystemTime>,
    /// Hottest sensor in °C, whole-machine watts and fastest fan in rpm. NaN
    /// on ticks that didn't report one.
    pub hottest: Ring<f32>,
    pub power_w: Ring<f32>,
    pub fan_rpm: Ring<f32>,
    /// Findings of every tick, in step with `session`, so looking back shows
    /// what was raised then and not what is raised now.
    pub findings: Ring<Vec<Insight>>,
    /// Findings joined into runs with a start and an end.
    pub incidents: Incidents,
    /// Samples taken since the start. The newest one is tick `ticks - 1`.
    pub ticks: u64,
    /// Full session: every snapshot pushed in order. Bounded — sized to
    /// match the metric rings so scrubbing stays in sync. The Timeline tab
    /// drives scrubbing; other tabs read App::displayed_snap().
    pub session: Ring<Snapshot>,
    /// Ring capacity, retained so per-device GPU series can be created lazily
    /// at the same depth as the fixed rings above.
    cap: usize,
}

/// Depth of the scalar metric rings, in samples.
///
/// **Deliberately decoupled from the session ring.** A `Snapshot` carries every
/// process on the machine — on a busy box that is well over 100 KB apiece — so
/// the session ring has to stay short. The scalar series are eight bytes a
/// sample, so keeping thousands of them costs a couple of hundred KB in total.
///
/// Sizing these rings to the session ring's depth left the Dense view's cpu graph
/// permanently half-blank — it wanted more samples than the ring had ever kept,
/// so no amount of waiting could fill it. This has to comfortably exceed the
/// widest graph anyone will ever draw (see `GraphStyle::per_cell`).
const SERIES_CAP: usize = 2048;

impl History {
    pub(crate) fn new(cap: usize) -> Self {
        // Replay sizes `cap` to the recording; never shrink the series below
        // what the live view needs.
        let scap = cap.max(SERIES_CAP);
        Self {
            cpu: Ring::new(scap),
            mem: Ring::new(scap),
            swap: Ring::new(scap),
            net_rate: Ring::new(scap),
            io_rate: Ring::new(scap),
            net_rx: Ring::new(scap),
            net_tx: Ring::new(scap),
            io_read: Ring::new(scap),
            io_write: Ring::new(scap),
            per_core: Vec::new(),
            gpu_util: Ring::new(scap),
            gpu_util_by_name: HashMap::new(),
            gpu_vram_by_name: HashMap::new(),
            proc_cpu_ewma: HashMap::new(),
            proc_power_ewma: HashMap::new(),
            proc_mem_track: HashMap::new(),
            times: Ring::new(scap),
            hottest: Ring::new(scap),
            power_w: Ring::new(scap),
            fan_rpm: Ring::new(scap),
            findings: Ring::new(cap),
            incidents: Incidents::default(),
            ticks: 0,
            session: Ring::new(cap),
            // `cap` backs the lazily-created series (per-core, per-GPU), so it
            // is the SERIES depth, not the session depth.
            cap: scap,
        }
    }

    /// Take in one sample and judge it: [`push`](Self::push), then run the
    /// rules and file their findings under this tick.
    pub(crate) fn ingest(&mut self, snap: &Snapshot) {
        self.push(snap);
        let found = insights::compute(self, snap);
        self.incidents.record(self.ticks - 1, snap.t, &found);
        self.findings.push(found);
    }

    /// The tick number of the sample `back` before the newest.
    pub fn tick_at(&self, back: usize) -> u64 {
        self.ticks.saturating_sub(1 + back as u64)
    }

    /// How far back tick `tick` is, or `None` once its snapshot is gone.
    pub fn back_to(&self, tick: u64) -> Option<usize> {
        let back = self.ticks.checked_sub(1)?.checked_sub(tick)? as usize;
        (back < self.session.len()).then_some(back)
    }

    fn set_session_cap(&mut self, cap: usize) {
        self.session.set_cap(cap);
        self.findings.set_cap(cap);
    }

    /// One value per process or program over a graph's window of the session,
    /// summed over the processes that share a key; those without one are left
    /// out, which is much faster than adding up rows nobody sees. NaN where a key has no
    /// process, so something that started late or ended early shows as such.
    ///
    /// Read from the snapshots rather than kept in rings per process: a ring
    /// that is pruned when its process exits can't show what that process did
    /// before it ended.
    pub fn proc_series<'a, K: std::hash::Hash + Eq>(
        &'a self,
        win: &Window,
        key: impl Fn(&'a ProcTick) -> Option<K>,
        value: impl Fn(&ProcTick) -> f32,
    ) -> QuickMap<K, Vec<f32>> {
        let width = win.end - win.start;
        let mut out: QuickMap<K, Vec<f32>> = QuickMap::default();
        for (i, snap) in self.session.iter().skip(win.start).take(width).enumerate() {
            for p in &snap.procs {
                let Some(k) = key(p) else {
                    continue;
                };
                let v = value(p);
                let slot = &mut out.entry(k).or_insert_with(|| vec![f32::NAN; width])[i];
                *slot = if slot.is_nan() { v } else { *slot + v };
            }
        }
        out
    }

    pub(crate) fn push(&mut self, snap: &Snapshot) {
        self.ticks += 1;
        self.times.push(snap.t);
        self.hottest
            .push(snap.hottest_sensor().map_or(f32::NAN, |z| z.temp_c));
        self.power_w
            .push(snap.power.system_power_w.unwrap_or(f32::NAN));
        self.fan_rpm.push(
            snap.power
                .fans
                .iter()
                .map(|f| f.rpm as f32)
                .fold(f32::NAN, f32::max),
        );
        // Mirror the snapshot into the session ring so scrubbing has full data.
        self.session.push(snap.clone());
        self.cpu.push(snap.cpu.usage_pct);
        let m = if snap.mem.total_bytes > 0 {
            (snap.mem.used_bytes as f32) / (snap.mem.total_bytes as f32)
        } else {
            0.0
        };
        self.mem.push(m);
        self.swap.push(snap.mem.swap_used_bytes);
        let rx = snap.net.iter().map(|i| i.rx_rate).sum::<f64>();
        let tx = snap.net.iter().map(|i| i.tx_rate).sum::<f64>();
        self.net_rate.push(rx + tx);
        self.net_rx.push(rx);
        self.net_tx.push(tx);
        self.io_rate
            .push(snap.disk_io.read_rate + snap.disk_io.write_rate);
        self.io_read.push(snap.disk_io.read_rate);
        self.io_write.push(snap.disk_io.write_rate);
        // Grow to the reported core count on first sight; a machine does not
        // gain cores mid-run, but a first snapshot may arrive before the host
        // probe has filled `cpu_cores`.
        if self.per_core.len() < snap.cpu.per_core.len() {
            self.per_core
                .resize_with(snap.cpu.per_core.len(), || Ring::new(self.cap));
        }
        for (ring, &pct) in self.per_core.iter_mut().zip(snap.cpu.per_core.iter()) {
            ring.push(pct);
        }
        // Max util across all GPUs — handles laptops with iGPU+dGPU and the
        // common case of a single device alike. Defaults to 0 when no device
        // exposes util_pct.
        let gpu = snap
            .gpus
            .iter()
            .filter_map(|g| g.util_pct)
            .fold(0.0_f32, f32::max);
        self.gpu_util.push(gpu);

        // Per-device series for the GPU tab's per-card sparkline. Only record
        // a sample when the device actually reports util, so a device that
        // never exposes it stays absent from the map (honest "no data" rather
        // than a flat-zero line that looks like a genuinely idle GPU).
        // A known device that skips a tick gets a NaN, which keeps its series in
        // step with the others: the cursor counts samples back from the newest.
        let cap = self.cap;
        for (name, ring) in &mut self.gpu_util_by_name {
            if !snap
                .gpus
                .iter()
                .any(|g| g.name == *name && g.util_pct.is_some())
            {
                ring.push(f32::NAN);
            }
        }
        for (name, ring) in &mut self.gpu_vram_by_name {
            if !snap
                .gpus
                .iter()
                .any(|g| g.name == *name && g.vram_used_bytes.is_some())
            {
                ring.push(f32::NAN);
            }
        }
        for g in &snap.gpus {
            if let Some(u) = g.util_pct {
                self.gpu_util_by_name
                    .entry(g.name.clone())
                    .or_insert_with(|| Ring::new(cap))
                    .push(u);
            }
            // VRAM used fraction, same only-when-reported rule as util.
            // Discrete GPUs report a dedicated VRAM total; Apple Silicon
            // (unified memory) does not, so fall back to total system RAM —
            // the real ceiling the GPU allocates against. Without this the
            // VRAM history stays empty on every Apple Silicon Mac even though
            // `vram_used_bytes` is reported every tick.
            if let Some(used) = g.vram_used_bytes {
                let (used, total) = insights::gpu_memory(g).unwrap_or((
                    used,
                    g.vram_total_bytes
                        .filter(|t| *t > 0)
                        .unwrap_or(snap.mem.total_bytes),
                ));
                if total > 0 {
                    self.gpu_vram_by_name
                        .entry(g.name.clone())
                        .or_insert_with(|| Ring::new(cap))
                        .push((used as f32 / total as f32).clamp(0.0, 1.0));
                }
            }
        }

        // Update per-pid EWMA. Alpha=0.3 → ~5 ticks to stabilize.
        // Prune pids that aren't in the current snapshot.
        let mut next: HashMap<u32, f32> = HashMap::with_capacity(snap.procs.len());
        for proc_ in &snap.procs {
            let prev = self
                .proc_cpu_ewma
                .get(&proc_.pid)
                .copied()
                .unwrap_or(proc_.cpu_pct);
            let ewma = 0.7 * prev + 0.3 * proc_.cpu_pct;
            next.insert(proc_.pid, ewma);
        }
        self.proc_cpu_ewma = next;

        // Billed-power EWMA, same alpha and same prune-to-live rule.
        let mut next_power: HashMap<u32, f32> = HashMap::new();
        for proc_ in &snap.procs {
            if let Some(w) = proc_.power_w {
                let prev = self.proc_power_ewma.get(&proc_.pid).copied().unwrap_or(w);
                next_power.insert(proc_.pid, 0.7 * prev + 0.3 * w);
            }
        }
        self.proc_power_ewma = next_power;

        // Leak tracking over the honest per-proc metric (footprint /
        // private). Baseline is the first detailed sighting; a proc
        // that drops out of the sampler's top-N keeps its entry until
        // it exits, so a slow leaker can't hide by being briefly idle.
        let live: std::collections::HashSet<u32> = snap.procs.iter().map(|p| p.pid).collect();
        self.proc_mem_track.retain(|pid, _| live.contains(pid));
        for proc_ in &snap.procs {
            let Some(metric) = proc_.mem_footprint.or(proc_.mem_private) else {
                continue;
            };
            self.proc_mem_track
                .entry(proc_.pid)
                .and_modify(|(_base, _first_seen, latest)| {
                    *latest = metric;
                })
                .or_insert((metric, snap.t, metric));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TabId {
    Overview,
    Cpu,
    Memory,
    Disks,
    Procs,
    Gpu,
    Power,
    Services,
    Net,
    Timeline,
    Insights,
}

pub const ALL_TABS: &[TabId] = &[
    TabId::Overview,
    TabId::Cpu,
    TabId::Memory,
    TabId::Disks,
    TabId::Procs,
    TabId::Gpu,
    TabId::Power,
    TabId::Services,
    TabId::Net,
    TabId::Timeline,
    TabId::Insights,
];

fn tab_for_key(c: char) -> Option<TabId> {
    ALL_TABS.iter().copied().find(|t| t.glyph().chars().eq([c]))
}

impl TabId {
    pub fn glyph(&self) -> &'static str {
        match self {
            TabId::Overview => "1",
            TabId::Cpu => "2",
            TabId::Memory => "3",
            TabId::Disks => "4",
            TabId::Procs => "5",
            TabId::Gpu => "6",
            TabId::Power => "7",
            TabId::Services => "8",
            TabId::Net => "9",
            TabId::Timeline => "0",
            TabId::Insights => "-",
        }
    }
    /// Tabs whose main table can be narrowed with the `/` (or `f`) filter.
    /// Everything else is a fixed-shape dashboard with nothing to search.
    /// The footer and help popup key off this, so a tab that gains a
    /// filterable list only has to be added here (issue #20).
    pub fn supports_filter(&self) -> bool {
        matches!(self, TabId::Procs | TabId::Memory | TabId::Services)
    }
    pub fn title(&self) -> &'static str {
        match self {
            TabId::Overview => "Overview",
            TabId::Cpu => "CPU",
            TabId::Memory => "Memory",
            TabId::Disks => "Disks",
            TabId::Procs => "Procs",
            TabId::Gpu => "GPU",
            TabId::Power => "Power",
            TabId::Services => "Services",
            TabId::Net => "Net",
            TabId::Timeline => "Timeline",
            TabId::Insights => "Insights",
        }
    }
    fn from_str_loose(s: &str) -> Option<TabId> {
        match s.to_ascii_lowercase().as_str() {
            "overview" | "1" => Some(TabId::Overview),
            "cpu" | "2" => Some(TabId::Cpu),
            "memory" | "mem" | "3" => Some(TabId::Memory),
            // FS was a tab of its own until 0.15; its name still works.
            "disks" | "disk" | "4" | "fs" | "filesystems" => Some(TabId::Disks),
            "procs" | "processes" | "5" => Some(TabId::Procs),
            "gpu" | "6" => Some(TabId::Gpu),
            "power" | "7" => Some(TabId::Power),
            "services" | "8" => Some(TabId::Services),
            "net" | "network" | "9" => Some(TabId::Net),
            "timeline" | "0" => Some(TabId::Timeline),
            "insights" | "-" => Some(TabId::Insights),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcSort {
    Cpu,
    /// Labelled "mem" — orders by mem_rss, which is the same order as
    /// the %MEM column (total RAM is constant across rows).
    Rss,
    Io,
    Start,
    Name,
    /// %GPU desc — None values sort to the bottom so platforms
    /// without per-PID GPU data don't put empty rows at the top.
    Gpu,
    /// Combined net rx+tx desc — same None-to-bottom rule.
    Net,
}

impl ProcSort {
    pub fn label(&self) -> &'static str {
        match self {
            ProcSort::Cpu => "cpu",
            ProcSort::Rss => "mem",
            ProcSort::Io => "io",
            ProcSort::Start => "start",
            ProcSort::Name => "name",
            ProcSort::Gpu => "gpu",
            ProcSort::Net => "net",
        }
    }
    pub const ALL: [ProcSort; 7] = [
        ProcSort::Cpu,
        ProcSort::Rss,
        ProcSort::Io,
        ProcSort::Start,
        ProcSort::Name,
        ProcSort::Gpu,
        ProcSort::Net,
    ];
    fn next(self) -> ProcSort {
        let i = ProcSort::ALL.iter().position(|s| *s == self).unwrap_or(0);
        ProcSort::ALL[(i + 1) % ProcSort::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceSort {
    Memory,
    Name,
    Status,
    Pid,
}

impl ServiceSort {
    pub const ALL: [ServiceSort; 4] = [
        ServiceSort::Memory,
        ServiceSort::Name,
        ServiceSort::Status,
        ServiceSort::Pid,
    ];
    pub fn label(&self) -> &'static str {
        match self {
            ServiceSort::Memory => "memory",
            ServiceSort::Name => "name",
            ServiceSort::Status => "status",
            ServiceSort::Pid => "pid",
        }
    }
    fn next(self) -> ServiceSort {
        let i = ServiceSort::ALL
            .iter()
            .position(|s| *s == self)
            .unwrap_or(0);
        ServiceSort::ALL[(i + 1) % ServiceSort::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveState {
    Live,
    Paused,
    Scrub,
    /// Replay mode — `--replay path.swr` was passed. No live data,
    /// the scrubber walks recorded snapshots.
    Replay,
    /// The collector thread has ended, so what is on screen is the last
    /// sample it took and no newer one is coming.
    Stalled,
}

/// Which of the top-level views is rendering.
///
/// Lite is a deliberate counterpart to the full tabbed TUI: one screen at
/// 80×24 answering "why is this machine hot, slow, or loud?" Dense is the
/// other direction — one screen at 130×44 showing *every* subsystem at once.
/// All three are **opt-in only**, never auto-selected by terminal size, and
/// all three share the same collector and tick loop, so cycling with `V` is
/// instant and loses no history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    #[default]
    Full,
    Lite,
    /// The high-density six-box screen. See [`crate::ui::dense`].
    Dense,
}

/// Config / CLI spellings, in cycle order. `V` walks this list.
pub const VIEW_MODE_NAMES: &[&str] = &["full", "lite", "dense"];

impl ViewMode {
    pub fn name(self) -> &'static str {
        match self {
            ViewMode::Full => "full",
            ViewMode::Lite => "lite",
            ViewMode::Dense => "dense",
        }
    }

    pub fn next(self) -> ViewMode {
        match self {
            ViewMode::Full => ViewMode::Lite,
            ViewMode::Lite => ViewMode::Dense,
            ViewMode::Dense => ViewMode::Full,
        }
    }
}

/// Lite's own view state. Deliberately separate from the full TUI's
/// `proc_sel` / `filter_*`: the two views have different row sets and
/// different filter semantics (Lite matches name *or* user), and sharing
/// them would make toggling views move the other view's cursor.
#[derive(Debug, Clone, Default)]
pub struct LiteState {
    pub selected: usize,
    pub offset: usize,
    pub detail_open: bool,
    pub filter_input: bool,
    pub filter_text: String,
}

pub struct App {
    pub active: TabId,
    pub paused: bool,
    /// Full tabbed TUI or the single-screen Lite view.
    pub view_mode: ViewMode,
    /// Lite's selection, filter and alert state.
    pub lite: LiteState,
    /// Dense's own selection. Separate from `lite` and from the full TUI's
    /// `proc_sel` so cycling views never moves another view's cursor.
    pub dense: crate::ui::dense::DenseState,
    /// Terminal area from the last frame. Lite's key handler needs to know
    /// how many rows are visible in order to clamp scrolling, and only the
    /// renderer sees the real `Rect`.
    pub last_area: Rect,
    pub history: History,
    pub snap: Option<Snapshot>,
    pub proc_sort: ProcSort,
    pub proc_sel: usize,
    /// What the cursor on Procs is on. The table re-sorts every tick, so an
    /// index alone would slide onto another process.
    pub proc_key: Option<crate::tabs::procs::RowKey>,
    /// Procs shows one row per program, which open into their processes.
    pub proc_grouped: bool,
    /// Programs opened on Procs.
    pub proc_open: std::collections::HashSet<String>,
    /// Whether the Procs tab shows its drill-in detail pane (which carries the
    /// selected process's started date and other per-proc detail). Toggled
    /// with `d`; off reclaims those rows for the process list (issue #13).
    pub proc_show_detail: bool,
    pub service_sort: ServiceSort,
    pub service_sel: usize,
    /// Services lists every unit, not only the failed and running ones.
    pub services_all: bool,
    /// Cursor on Insights: current findings first, then past incidents.
    pub insight_sel: usize,
    /// Which moment every view shows, in ticks back from the newest (0 =
    /// live). It names one snapshot: [`App::ingest`] moves it along as new
    /// samples arrive, so what is on screen holds still until a key moves it.
    pub scrub_offset: usize,
    /// The moment the user was looking at has left the kept session, and the
    /// oldest one still kept is shown instead.
    pub pin_lost: bool,
    /// Chart rendering style. Toggled with `g`. Affects every multi-row
    /// sparkline tile (CPU/Net/Disks aggregates, Overview KPIs).
    pub graph_style: GraphStyle,

    // ── Settings popup state ─────────────────────────────────────────────
    /// In-memory user config. Mutated by the settings popup; written to
    /// disk only when the user presses S. `t`/`g` mutate runtime state
    /// AND mirror into this struct so that opening settings reflects
    /// current values.
    pub user_config: SyswatchConfig,
    /// Whether the settings popup is open. Routes key input through
    /// `crate::ui::settings` while true.
    pub settings_active: bool,
    /// Cursor row inside the settings popup.
    pub settings_cursor: usize,
    /// Whether the popup is in text-edit mode for the cursor row
    /// (numerics — currently just `tick_ms`).
    pub settings_editing: bool,
    /// Buffer for in-progress text edits.
    pub settings_edit_buf: String,
    /// What the last save or edit came to, shown instead of the description.
    pub settings_status: Option<Result<String, String>>,
    /// The settings as they are on disk.
    pub saved_config: SyswatchConfig,

    /// Transient status flash shown in the footer — used by the `S`
    /// snapshot command to confirm the dump path. `(message, expires_at)`.
    pub footer_flash: Option<(String, Instant)>,

    /// Whether the `?` help popup is open. Absorbs all input while true
    /// (Esc / `?` to close).
    pub help_active: bool,
    /// First line of the help on screen. Drawing it puts a value past the
    /// end back in range.
    pub help_scroll: std::cell::Cell<usize>,

    // ── Table filter (`/` or `f` key) ───────────────────────────────────
    /// True while the user is typing into the filter input box. Esc
    /// cancels (drops both the buffer and any active filter); Enter
    /// commits the buffer to `filter_active`.
    pub filter_input: bool,
    /// In-progress filter text. Applied live to the visible table while
    /// typing so the user sees match results immediately.
    pub filter_buf: String,
    /// Currently-applied filter (case-insensitive substring match).
    /// None means no filter.
    ///
    /// One filter shared by every `TabId::supports_filter` tab rather
    /// than one per tab: the question a user is asking ("where is
    /// chrome?") doesn't change when they move from Procs to Memory,
    /// so carrying it across is the useful behaviour (issue #20).
    pub filter_active: Option<String>,

    /// Active session recorder, when the user has pressed `R`. None
    /// means not recording. Drop on quit flushes the buffered tail.
    pub recorder: Option<crate::recording::Recorder>,

    /// True when the app was launched with --replay; suppresses live
    /// collection and changes the LiveState badge.
    pub replay_mode: bool,

    /// True once the collector thread has ended while the session is still
    /// up. The data on screen stops being live from then on.
    pub collector_stalled: bool,

    /// Where the last frame put the things that can be clicked.
    pub hits: crate::ui::mouse::Hits,
}

impl App {
    /// Render-time graph options bundle. Built once per render path from
    /// `user_config.graph_fade`; passed to every `graph::render` call site
    /// so a single config toggle drives the entire UI.
    pub fn graph_opts(&self) -> crate::ui::graph::GraphOpts {
        crate::ui::graph::GraphOpts {
            fade: self.user_config.graph_fade,
            back: self.scrub_offset,
        }
    }

    pub fn displayed_snap(&self) -> Option<&Snapshot> {
        if self.scrub_offset > 0 {
            self.history.session.nth_back(self.scrub_offset)
        } else {
            self.snap.as_ref()
        }
    }
    /// Take in a live sample without moving the moment on screen.
    pub(crate) fn ingest(&mut self, s: Snapshot) {
        if self.scrub_offset > 0 {
            let kept = self.history.session.len();
            if self.scrub_offset + 1 >= kept && kept < PINNED_SESSION_CAP {
                self.history
                    .set_session_cap((kept + 1).max(self.history.session.cap()));
            }
        }
        self.history.ingest(&s);
        if self.scrub_offset > 0 {
            let oldest = self.history.session.len() - 1;
            self.pin_lost = self.scrub_offset + 1 > oldest;
            self.scrub_offset = (self.scrub_offset + 1).min(oldest);
        }
        self.snap = Some(s);
    }

    /// Show the snapshot `back` ticks before the newest, on every view.
    pub(crate) fn look_at(&mut self, back: usize) {
        self.scrub_offset = back.min(self.history.session.len().saturating_sub(1));
        self.pin_lost = false;
        if self.scrub_offset == 0 && !self.replay_mode {
            self.history.set_session_cap(SESSION_CAP);
        }
    }

    /// Keys that choose the moment on screen. Shared by Full, Lite and Dense.
    fn handle_moment_key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Left => self.look_at(self.scrub_offset + 1),
            KeyCode::Right => self.look_at(self.scrub_offset.saturating_sub(1)),
            KeyCode::Home => self.look_at(usize::MAX),
            KeyCode::End => self.look_at(0),
            KeyCode::Char('[') => {
                let here = self.history.tick_at(self.scrub_offset);
                let start = self.history.incidents.before(here).map(|i| i.start);
                match start {
                    None => self.flash("no earlier incident in this session"),
                    Some(tick) => match self.history.back_to(tick) {
                        Some(back) => self.look_at(back),
                        None => self.flash("the previous incident is older than the kept history"),
                    },
                }
            }
            KeyCode::Char(']') => {
                let here = self.history.tick_at(self.scrub_offset);
                let next = self.history.incidents.after(here).map(|i| i.start);
                let back = next.and_then(|tick| self.history.back_to(tick));
                self.look_at(back.unwrap_or(0));
            }
            _ => return false,
        }
        true
    }

    /// The status flash, until it expires.
    pub fn flash_text(&self) -> Option<&str> {
        self.footer_flash
            .as_ref()
            .filter(|(_, expires)| Instant::now() < *expires)
            .map(|(msg, _)| msg.as_str())
    }

    pub(crate) fn flash(&mut self, msg: impl Into<String>) {
        self.footer_flash = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    /// What the rules found at the moment on screen.
    pub fn displayed_findings(&self) -> &[Insight] {
        self.history
            .findings
            .nth_back(self.scrub_offset)
            .map_or(&[], Vec::as_slice)
    }

    /// The window a graph `width` columns wide shows of a per-process series,
    /// which reaches as far back as the kept snapshots do.
    pub fn session_window(&self, width: u16) -> Window {
        self.window(self.history.session.len(), width)
    }

    /// The part of a series `len` samples long that a graph `width` cells wide
    /// shows.
    pub fn window(&self, len: usize, width: u16) -> Window {
        let per = self.graph_style.per_cell();
        Window::new(len, width as usize, self.scrub_offset, per)
    }

    pub fn live_state(&self) -> LiveState {
        if self.replay_mode {
            return LiveState::Replay;
        }
        if self.collector_stalled {
            return LiveState::Stalled;
        }
        if self.scrub_offset > 0 {
            LiveState::Scrub
        } else if self.paused {
            LiveState::Paused
        } else {
            LiveState::Live
        }
    }
}

impl App {
    pub(crate) fn new(start: TabId, config: SyswatchConfig) -> Self {
        // Theme is already applied globally in main(). Resolve graph_style
        // from the same config.
        let graph_style = match config.graph_style.to_lowercase().as_str() {
            "bars" => GraphStyle::Bars,
            _ => GraphStyle::Dots,
        };
        Self {
            active: start,
            paused: false,
            view_mode: ViewMode::Full,
            lite: LiteState::default(),
            dense: crate::ui::dense::DenseState::default(),
            last_area: Rect::new(0, 0, 0, 0),
            history: History::new(SESSION_CAP),
            snap: None,
            proc_sort: ProcSort::Cpu,
            proc_sel: 0,
            proc_key: None,
            proc_grouped: true,
            proc_open: Default::default(),
            proc_show_detail: true,
            service_sort: ServiceSort::Memory,
            service_sel: 0,
            services_all: false,
            insight_sel: 0,
            scrub_offset: 0,
            pin_lost: false,
            graph_style,
            saved_config: config.clone(),
            user_config: config,
            settings_active: false,
            settings_cursor: 0,
            settings_editing: false,
            settings_edit_buf: String::new(),
            settings_status: None,
            footer_flash: None,
            help_active: false,
            help_scroll: Default::default(),
            filter_input: false,
            filter_buf: String::new(),
            filter_active: None,
            recorder: None,
            replay_mode: false,
            collector_stalled: false,
            hits: Default::default(),
        }
    }

    /// Lite's key handler. Six advertised keys plus the two conventions the
    /// footer doesn't have room to advertise (`↑↓`/`jk` and `Esc`).
    fn handle_lite_key(&mut self, k: KeyEvent) -> bool {
        use crate::ui::lite;

        // Filter input swallows printable keys, so it has to be checked
        // before anything that reads a bare char.
        if self.lite.filter_input {
            match (k.code, k.modifiers) {
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => return true,
                (KeyCode::Esc, _) => {
                    self.lite.filter_input = false;
                    self.lite.filter_text.clear();
                    self.lite.selected = 0;
                    self.lite.offset = 0;
                }
                // Commit but keep it applied — the list stays narrowed so
                // ↵ can then open detail on a match.
                (KeyCode::Enter, _) => self.lite.filter_input = false,
                (KeyCode::Backspace, _) => {
                    self.lite.filter_text.pop();
                    self.lite.selected = 0;
                    self.lite.offset = 0;
                }
                (KeyCode::Char(c), _) => {
                    self.lite.filter_text.push(c);
                    self.lite.selected = 0;
                    self.lite.offset = 0;
                }
                _ => {}
            }
            return false;
        }

        let count = match self.displayed_snap() {
            Some(snap) => {
                lite::filter_procs(lite::collect_procs(snap), &self.lite.filter_text).len()
            }
            None => 0,
        };
        let visible = lite::Layout::new(self.last_area).visible_procs(self.lite.detail_open);

        match (k.code, k.modifiers) {
            (KeyCode::Char('q'), _) => return true,
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => return true,
            (KeyCode::Char('L'), _) => {
                // The other half of the toggle; the full TUI owns Full→Lite.
                self.view_mode = ViewMode::Full;
                self.lite.detail_open = false;
                self.lite.filter_input = false;
            }
            (KeyCode::Char('V'), _) | (KeyCode::Char('v'), _) => self.cycle_view(),
            (KeyCode::Char(','), _) => self.open_settings(),
            (KeyCode::Char('?'), _) => self.help_active = true,
            (KeyCode::Char('p'), _) => self.paused = !self.paused,
            (KeyCode::Char('/'), _) => {
                self.lite.filter_input = true;
                self.lite.filter_text.clear();
            }
            // Expands whatever is selected. The selection never moves.
            (KeyCode::Enter, _) => self.lite.detail_open = !self.lite.detail_open,
            (KeyCode::Esc, _) => {
                // Esc unwinds one layer at a time: detail, then the filter.
                if self.lite.detail_open {
                    self.lite.detail_open = false;
                } else if !self.lite.filter_text.is_empty() {
                    self.lite.filter_text.clear();
                    self.lite.selected = 0;
                    self.lite.offset = 0;
                }
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), _) => {
                if count > 0 {
                    self.lite.selected = (self.lite.selected + 1).min(count - 1);
                }
            }
            (KeyCode::Up, _) | (KeyCode::Char('k'), _) => {
                self.lite.selected = self.lite.selected.saturating_sub(1);
            }
            (code, _) if self.handle_moment_key(code) => {}
            _ => {}
        }

        clamp_lite_scroll(&mut self.lite, count, visible);
        false
    }

    /// Open the settings popup from a clean state. Reachable from every view
    /// with `,`, the way netwatch does it — a menu that only exists in one of
    /// three views is a menu users conclude is broken.
    pub(crate) fn open_settings(&mut self) {
        self.settings_active = true;
        self.settings_cursor = 0;
        self.settings_status = None;
        self.settings_editing = false;
    }

    /// Dense's key surface. Like Lite it advertises every key it answers to in
    /// its own box borders, so this list and those borders must stay in step.
    fn handle_dense_key(&mut self, k: KeyEvent) -> bool {
        // Resolve the cursor against the same order the table draws, so moving
        // the selection and rendering it can never disagree.
        let procs: Vec<u32> = self
            .displayed_snap()
            .map(|s| {
                crate::ui::dense::sorted_procs(s, &self.history, &self.dense, self.scrub_offset)
                    .iter()
                    .map(|p| p.pid)
                    .collect()
            })
            .unwrap_or_default();
        let count = procs.len();
        let cur = crate::ui::dense::selected_index_by_pid(
            self.dense.selected_pid,
            self.dense.selected,
            &procs,
        );
        let visible =
            crate::ui::dense::Layout::with_zoom(self.last_area, self.dense.zoom).visible_procs();
        let goto = |app: &mut Self, i: usize| {
            app.dense.selected = i;
            app.dense.selected_pid = procs.get(i).copied();
        };
        match (k.code, k.modifiers) {
            (KeyCode::Char('q'), _) => return true,
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => return true,
            (KeyCode::Char('V'), _) | (KeyCode::Char('v'), _) => self.cycle_view(),
            (KeyCode::Char(','), _) => self.open_settings(),
            (KeyCode::Char('?'), _) => self.help_active = true,
            (KeyCode::Char('p'), _) => self.paused = !self.paused,
            // The bracketed `┤1├` every box carries in its border is an
            // affordance; zoom is what it promises. Same key toggles back.
            (KeyCode::Char(c @ '1'..='6'), _) => {
                let id = c as u8 - b'0';
                let l = crate::ui::dense::Layout::new(self.last_area);
                if l.boxes().contains(&id) {
                    self.dense.zoom = if self.dense.zoom == Some(id) {
                        None
                    } else {
                        Some(id)
                    };
                }
            }
            (KeyCode::Esc, _) => self.dense.zoom = None,
            (KeyCode::Char('t'), _) => {
                let next = crate::ui::theme::cycle();
                self.user_config.theme = next.into();
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), _) => {
                if count > 0 {
                    goto(self, (cur + 1).min(count - 1));
                }
            }
            (KeyCode::Up, _) | (KeyCode::Char('k'), _) => goto(self, cur.saturating_sub(1)),
            (KeyCode::PageDown, _) => {
                if count > 0 {
                    goto(self, (cur + visible).min(count - 1));
                }
            }
            (KeyCode::PageUp, _) => goto(self, cur.saturating_sub(visible)),
            (code, _) if self.handle_moment_key(code) => {}
            _ => {}
        }
        false
    }

    /// Walk Full → Lite → Dense → Full. Every view shares the collector and
    /// the tick loop, so this is a pure presentation change: no history is
    /// dropped and no sampling restarts.
    pub(crate) fn cycle_view(&mut self) {
        self.view_mode = self.view_mode.next();
        // Leaving Lite must not strand its transient UI states, or returning
        // to it later reopens a detail block for a row that has since moved.
        self.lite.detail_open = false;
        self.lite.filter_input = false;
        self.user_config.view = self.view_mode.name().into();
    }

    /// Move the Procs cursor by `by` rows and remember what it lands on.
    fn move_proc(&mut self, by: isize) {
        let Some(snap) = self.displayed_snap() else {
            return;
        };
        let rows = crate::tabs::procs::rows(self, snap);
        let at = crate::tabs::procs::selected(self, &rows);
        let to = at
            .saturating_add_signed(by)
            .min(rows.len().saturating_sub(1));
        let key = rows.get(to).map(|r| r.key());
        self.proc_sel = to;
        self.proc_key = key;
    }

    /// Send every filterable tab's cursor back to the top. The filter is
    /// shared across tabs, so changing it invalidates each of their
    /// selections — not just the one currently on screen.
    fn reset_filtered_selection(&mut self) {
        self.proc_sel = 0;
        self.proc_key = None;
        self.service_sel = 0;
    }

    fn close_help(&mut self) {
        self.help_active = false;
        self.help_scroll.set(0);
    }

    fn handle_help_key(&mut self, code: KeyCode) {
        let at = self.help_scroll.get();
        self.help_scroll.set(match code {
            KeyCode::Up | KeyCode::Char('k') => at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => at.saturating_add(1),
            KeyCode::PageUp => at.saturating_sub(10),
            KeyCode::PageDown | KeyCode::Char(' ') => at.saturating_add(10),
            KeyCode::Home => 0,
            KeyCode::End => usize::MAX,
            _ => at,
        });
    }

    /// Clicks and the wheel. Returns whether anything may have changed.
    fn handle_mouse(&mut self, m: MouseEvent) -> bool {
        let wheel = match m.kind {
            MouseEventKind::ScrollUp => Some(KeyCode::Up),
            MouseEventKind::ScrollDown => Some(KeyCode::Down),
            MouseEventKind::Down(MouseButton::Left) => None,
            _ => return false,
        };
        if self.help_active {
            // A click anywhere puts the help away, and does nothing else.
            match wheel {
                Some(code) => (0..3).for_each(|_| self.handle_help_key(code)),
                None => self.close_help(),
            }
            return true;
        }
        if let Some(code) = wheel {
            let lines = if self.settings_active { 1 } else { 3 };
            for _ in 0..lines {
                self.handle_key(KeyEvent::from(code));
            }
            return true;
        }
        if self.settings_active {
            // Nothing behind the popup can be clicked, and a click doesn't
            // drop a number that is being typed.
            let Some((_, Hit::Setting(i))) = self.hits.at(m.column, m.row) else {
                return false;
            };
            if self.settings_editing {
                return false;
            }
            if i == self.settings_cursor {
                self.handle_settings_key(KeyEvent::from(KeyCode::Enter));
            }
            self.settings_cursor = i;
            self.settings_status = None;
            return true;
        }
        let Some((area, hit)) = self.hits.at(m.column, m.row) else {
            return false;
        };
        // A click ends typing, and keeps the filter.
        self.filter_input = false;
        match hit {
            Hit::Tab(tab) => self.active = tab,
            Hit::Newest => self.look_at(0),
            Hit::Graph(len) => {
                let col = (m.column - area.x) as usize;
                if let Some(sample) = self.window(len, area.width).sample_at(col) {
                    let back = len - 1 - sample;
                    // A graph can reach further back than whole snapshots do.
                    if back >= self.history.session.len() {
                        self.flash("the kept history starts here");
                    }
                    self.look_at(back);
                }
            }
            Hit::Incident(tick) => match self.history.back_to(tick) {
                Some(back) => self.look_at(back),
                None => self.flash("that moment is older than the kept history"),
            },
            // The first click selects, a second one opens, like Enter.
            Hit::Proc(i) => {
                let Some(snap) = self.displayed_snap() else {
                    return true;
                };
                let rows = crate::tabs::procs::rows(self, snap);
                let key = rows.get(i).map(|r| r.key());
                if key.is_some() && key == self.proc_key {
                    self.handle_key(KeyEvent::from(KeyCode::Enter));
                    return true;
                }
                self.proc_sel = i;
                self.proc_key = key;
            }
            Hit::Service(i) => self.service_sel = i,
            // Only while the popup is open, which is dealt with above.
            Hit::Setting(_) => {}
            Hit::Finding(i) => {
                if self.insight_sel == i {
                    self.handle_key(KeyEvent::from(KeyCode::Enter));
                }
                self.insight_sel = i;
            }
        }
        true
    }

    fn handle_key(&mut self, k: KeyEvent) -> bool {
        if k.kind != KeyEventKind::Press {
            return false;
        }
        // A modal owns input regardless of which view is behind it. This has
        // to sit ABOVE the view routing: with it below, `handle_lite_key` /
        // `handle_dense_key` swallowed the settings popup's own keys, so the
        // popup opened and then could not be driven or dismissed.
        if self.settings_active {
            return self.handle_settings_key(k);
        }
        // Lite owns the rest of its key surface — it has six advertised keys,
        // not twelve tabs — so it routes before any of the full TUI's
        // handling. The `?` overlay is the one thing the views share.
        if self.view_mode == ViewMode::Lite && !self.help_active {
            return self.handle_lite_key(k);
        }
        if self.view_mode == ViewMode::Dense && !self.help_active {
            return self.handle_dense_key(k);
        }
        // Filter input mode — narrow keyboard scope so chars typed into
        // the search box don't also fire dashboard hotkeys.
        if self.filter_input {
            match (k.code, k.modifiers) {
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => return true,
                (KeyCode::Esc, _) => {
                    // Cancel: drop both the in-progress text and any
                    // currently-applied filter.
                    self.filter_input = false;
                    self.filter_buf.clear();
                    self.filter_active = None;
                    self.reset_filtered_selection();
                }
                (KeyCode::Enter, _) => {
                    self.filter_input = false;
                    self.filter_active = if self.filter_buf.is_empty() {
                        None
                    } else {
                        Some(self.filter_buf.clone())
                    };
                    self.reset_filtered_selection();
                }
                (KeyCode::Backspace, _) => {
                    self.filter_buf.pop();
                    // Live-apply so the table updates as the user types.
                    self.filter_active = if self.filter_buf.is_empty() {
                        None
                    } else {
                        Some(self.filter_buf.clone())
                    };
                    self.reset_filtered_selection();
                }
                (KeyCode::Char(c), _) => {
                    self.filter_buf.push(c);
                    self.filter_active = Some(self.filter_buf.clone());
                    self.reset_filtered_selection();
                }
                _ => {}
            }
            return false;
        }
        // Help popup is the simplest modal — Esc, `?`, or Ctrl-C close
        // it; every other key is swallowed so the user can't accidentally
        // act on the dashboard behind the popup.
        if self.help_active {
            match (k.code, k.modifiers) {
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => return true,
                (KeyCode::Esc, _) | (KeyCode::Char('?'), _) => self.close_help(),
                (code, _) => self.handle_help_key(code),
            }
            return false;
        }
        match (k.code, k.modifiers) {
            (KeyCode::Char('q'), _) => return true,
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => return true,
            (KeyCode::Char('p'), _) => self.paused = !self.paused,
            (KeyCode::Char(','), _) => {
                self.open_settings();
                return false;
            }
            (KeyCode::Char('?'), _) => {
                self.help_active = true;
                return false;
            }
            (KeyCode::Char('S'), _) => {
                // Dump the currently-displayed snapshot (live or scrubbed).
                // Status flash shows the resulting path for ~3s.
                let msg = match self.displayed_snap() {
                    Some(snap) => match crate::snapshot::write(snap) {
                        Ok(path) => format!("snapshot → {}", path.display()),
                        Err(e) => format!("snapshot failed: {}", e),
                    },
                    None => "no snapshot yet — wait for first sample".into(),
                };
                self.footer_flash = Some((msg, Instant::now() + Duration::from_secs(3)));
            }
            (KeyCode::Char('R'), _) => {
                // Toggle session recording. Each tick after start gets
                // appended; pressing R again (or quitting) flushes and
                // closes the file.
                let msg = if let Some(rec) = self.recorder.take() {
                    let path = rec.path().display().to_string();
                    let count = rec.count;
                    drop(rec); // explicit flush via Drop
                    format!("recording stopped → {} ({} ticks)", path, count)
                } else {
                    match crate::recording::fresh_path() {
                        Some(p) => match crate::recording::Recorder::create(p) {
                            Ok(rec) => {
                                let path = rec.path().display().to_string();
                                self.recorder = Some(rec);
                                format!("recording → {}", path)
                            }
                            Err(e) => format!("recording failed: {}", e),
                        },
                        None => "cannot determine local data dir".into(),
                    }
                };
                self.footer_flash = Some((msg, Instant::now() + Duration::from_secs(3)));
            }
            (KeyCode::Char('g'), _) => {
                self.graph_style = self.graph_style.next();
                // Mirror into user_config so the settings popup sees the
                // current value. Disk write happens only on S in settings.
                self.user_config.graph_style = self.graph_style.label().into();
            }
            (KeyCode::Char('t'), _) => {
                let next = crate::ui::theme::cycle();
                self.user_config.theme = next.into();
            }
            // `L` is the direct jump to Lite, kept from before `V` existed.
            // `V` walks Full → Lite → Dense.
            (KeyCode::Char('L'), _) => self.view_mode = ViewMode::Lite,
            (KeyCode::Char('V'), _) | (KeyCode::Char('v'), _) => self.cycle_view(),
            // The key each tab shows in the bar.
            (KeyCode::Char(c), _) if tab_for_key(c).is_some() => {
                self.active = tab_for_key(c).unwrap_or(self.active);
            }
            (KeyCode::Tab, _) => self.active = next_tab(self.active),
            (KeyCode::BackTab, _) => self.active = prev_tab(self.active),
            (KeyCode::Up, _) if self.active == TabId::Procs => self.move_proc(-1),
            (KeyCode::Down, _) if self.active == TabId::Procs => self.move_proc(1),
            (KeyCode::PageUp, _) if self.active == TabId::Procs => self.move_proc(-10),
            (KeyCode::PageDown, _) if self.active == TabId::Procs => self.move_proc(10),
            (KeyCode::Enter, _) if self.active == TabId::Procs => {
                // Opens a program into its processes; on a process, its details.
                match self.proc_key.clone() {
                    Some(crate::tabs::procs::RowKey::Program(name)) => {
                        if !self.proc_open.remove(&name) {
                            self.proc_open.insert(name);
                        }
                    }
                    Some(_) => self.proc_show_detail = !self.proc_show_detail,
                    // Nothing chosen yet: the first row is.
                    None => {
                        self.move_proc(0);
                        return self.proc_key.is_some() && self.handle_key(k);
                    }
                }
            }
            (KeyCode::Char('G'), _) if self.active == TabId::Procs => {
                self.proc_grouped = !self.proc_grouped;
                self.proc_sel = 0;
                self.proc_key = None;
            }
            (KeyCode::Enter, _) if self.active == TabId::Timeline => {
                self.active = TabId::Procs;
                self.proc_sel = 0;
                self.proc_key = None;
            }
            (KeyCode::Up, _) if self.active == TabId::Insights => {
                self.insight_sel = self.insight_sel.saturating_sub(1);
            }
            (KeyCode::Down, _) if self.active == TabId::Insights => {
                let last = tabs::insights::targets(self).len().saturating_sub(1);
                self.insight_sel = (self.insight_sel + 1).min(last);
            }
            (KeyCode::Enter, _) if self.active == TabId::Insights => {
                let targets = tabs::insights::targets(self);
                let last = targets.len().saturating_sub(1);
                if let Some(t) = targets.get(self.insight_sel.min(last)).copied() {
                    match t.tick.map(|tick| self.history.back_to(tick)) {
                        Some(None) => self.flash("that moment is older than the kept history"),
                        Some(Some(back)) => {
                            self.look_at(back);
                            self.active = t.tab;
                        }
                        None => self.active = t.tab,
                    }
                }
            }
            (KeyCode::Char('a'), _) if self.active == TabId::Services => {
                self.services_all = !self.services_all;
                self.service_sel = 0;
            }
            (KeyCode::Char('s'), _) if self.active == TabId::Procs => {
                self.proc_sort = self.proc_sort.next();
                self.proc_sel = 0;
                self.proc_key = None;
            }
            (KeyCode::Char('/') | KeyCode::Char('f'), _) if self.active.supports_filter() => {
                // Enter filter input mode. Pre-fill with the current
                // applied filter (if any) so the user can refine it.
                //
                // `f` is an alternate trigger for `/`: on some keyboard
                // layouts (e.g. ergol, issue #18) `/` lives on the AltGr
                // layer and doesn't reliably reach us as a plain Char('/'),
                // leaving search unreachable. `f` is a base-layer letter on
                // every layout and matches btop/glances' filter key.
                self.filter_input = true;
                self.filter_buf = self.filter_active.clone().unwrap_or_default();
            }
            (KeyCode::Char('d'), _) if self.active == TabId::Procs => {
                // Collapse/expand the drill-in detail pane to trade detail
                // (incl. the started date) for more process rows (issue #13).
                self.proc_show_detail = !self.proc_show_detail;
            }
            (KeyCode::Up, _) if self.active == TabId::Services => {
                self.service_sel = self.service_sel.saturating_sub(1);
            }
            (KeyCode::Down, _) if self.active == TabId::Services => {
                // Clamp against the *filtered* list, same as Procs — a
                // selection past the last visible row is invisible and
                // scrolls the detail pane onto a service the user can't see.
                let max = self
                    .displayed_snap()
                    .map(|s| {
                        crate::tabs::services::shown(self, s)
                            .len()
                            .saturating_sub(1)
                    })
                    .unwrap_or(0);
                self.service_sel = (self.service_sel + 1).min(max);
            }
            (KeyCode::Char('s'), _) if self.active == TabId::Services => {
                self.service_sort = self.service_sort.next();
                self.service_sel = 0;
            }
            (code, _) if self.handle_moment_key(code) => {}
            _ => {}
        }
        false
    }
}

impl App {
    /// Settings-popup key router. Returns true to quit the app (only on
    /// Ctrl-C); false otherwise.
    fn handle_settings_key(&mut self, k: KeyEvent) -> bool {
        use crate::ui::settings;
        if self.settings_editing {
            match k.code {
                KeyCode::Esc => {
                    self.settings_editing = false;
                    self.settings_edit_buf.clear();
                    self.settings_status = None;
                }
                KeyCode::Enter => {
                    let buf = std::mem::take(&mut self.settings_edit_buf);
                    match settings::apply_edit(&mut self.user_config, self.settings_cursor, &buf) {
                        Ok(()) => {
                            self.settings_editing = false;
                            self.settings_status = None;
                        }
                        Err(msg) => {
                            self.settings_status = Some(Err(msg));
                            // Keep editing so user can retry.
                            self.settings_edit_buf = buf;
                        }
                    }
                }
                KeyCode::Backspace => {
                    self.settings_edit_buf.pop();
                }
                KeyCode::Char('c') if k.modifiers == KeyModifiers::CONTROL => return true,
                // Every value that is typed is a number, of four digits at most.
                KeyCode::Char(c) if c.is_ascii_digit() && self.settings_edit_buf.len() < 4 => {
                    self.settings_edit_buf.push(c);
                    self.settings_status = None;
                }
                _ => {}
            }
            return false;
        }
        match (k.code, k.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => return true,
            (KeyCode::Esc, _) => {
                self.settings_active = false;
                self.settings_status = None;
            }
            (KeyCode::Up, _) => {
                self.settings_cursor = self.settings_cursor.saturating_sub(1);
                self.settings_status = None;
            }
            (KeyCode::Down, _) => {
                self.settings_cursor = (self.settings_cursor + 1).min(settings::ROWS - 1);
                self.settings_status = None;
            }
            (KeyCode::Left, _) => {
                settings::cycle_prev(&mut self.user_config, self.settings_cursor);
                self.settings_status = None;
                self.apply_runtime_from_config();
            }
            (KeyCode::Enter, _) if !settings::is_enum_row(self.settings_cursor) => {
                self.settings_edit_buf =
                    settings::edit_value(&self.user_config, self.settings_cursor);
                self.settings_editing = true;
                self.settings_status = None;
            }
            (KeyCode::Right | KeyCode::Enter, _) => {
                settings::cycle_next(&mut self.user_config, self.settings_cursor);
                self.settings_status = None;
                self.apply_runtime_from_config();
            }
            (KeyCode::Char('s' | 'S'), _) => {
                self.settings_status = Some(match self.user_config.save() {
                    Ok(()) => {
                        self.saved_config = self.user_config.clone();
                        Ok("Saved.".into())
                    }
                    Err(e) => Err(format!("Not saved: {e}")),
                });
            }
            _ => {}
        }
        false
    }

    /// Sync runtime state (theme + graph_style) from `user_config`. Called
    /// after each ←/→ cycle in the settings popup so the user sees the
    /// effect immediately on the dashboard behind the popup.
    fn apply_runtime_from_config(&mut self) {
        crate::ui::theme::set_by_name(&self.user_config.theme);
        self.graph_style = match self.user_config.graph_style.to_lowercase().as_str() {
            "bars" => GraphStyle::Bars,
            _ => GraphStyle::Dots,
        };
        // `graph_fade` deliberately has no cached runtime copy on `App` —
        // `App::graph_opts()` reads it from `user_config` live each render
        // tick, so the toggle takes effect on the very next frame without
        // a sync step here. Don't add a redundant mirror; it'll drift.
    }
}

fn next_tab(t: TabId) -> TabId {
    let i = ALL_TABS.iter().position(|x| *x == t).unwrap_or(0);
    ALL_TABS[(i + 1) % ALL_TABS.len()]
}

fn prev_tab(t: TabId) -> TabId {
    let i = ALL_TABS.iter().position(|x| *x == t).unwrap_or(0);
    ALL_TABS[(i + ALL_TABS.len() - 1) % ALL_TABS.len()]
}

/// Keep the selection inside the visible window, and — when detail is open —
/// far enough from the bottom that its three rows fit before the prompt row.
///
/// This is what lets `↵` expand in place without moving the selection: if the
/// selected row would fall outside the shortened list, the list scrolls to it
/// rather than the cursor jumping to the list.
fn clamp_lite_scroll(lite: &mut LiteState, count: usize, visible: u16) {
    if count == 0 {
        lite.selected = 0;
        lite.offset = 0;
        return;
    }
    lite.selected = lite.selected.min(count - 1);
    let visible = visible.max(1) as usize;

    if lite.selected < lite.offset {
        lite.offset = lite.selected;
    }
    // The detail block consumes rows *below* the selected row, so when it's
    // open the selection must sit at least DETAIL_ROWS above the window
    // bottom. `visible` already excludes those rows, so the same arithmetic
    // covers both cases.
    if lite.selected >= lite.offset + visible {
        lite.offset = lite.selected + 1 - visible;
    }
    let max_offset = count.saturating_sub(visible);
    lite.offset = lite.offset.min(max_offset);
}

pub fn run(opts: Options) -> Result<()> {
    // Replay mode forces Timeline as the starting tab — that's where
    // the scrubber lives — unless the user explicitly passed --tab.
    let user_picked_tab = opts.start_tab.is_some();
    let start = opts
        .start_tab
        .as_deref()
        .and_then(TabId::from_str_loose)
        .unwrap_or(TabId::Overview);
    let start = if opts.replay.is_some() && !user_picked_tab {
        TabId::Timeline
    } else {
        start
    };

    // Config first, flags second: `view = "dense"` in config.toml is the
    // standing preference, and `--lite` / `--dense` override it for one run.
    let configured = opts.config.view.clone();
    let mut app = App::new(start, opts.config);
    app.saved_config = opts.saved_config;
    app.view_mode = match configured.as_str() {
        "lite" => ViewMode::Lite,
        "dense" => ViewMode::Dense,
        _ => ViewMode::Full,
    };
    if opts.lite {
        app.view_mode = ViewMode::Lite;
    }
    if opts.dense {
        app.view_mode = ViewMode::Dense;
    }

    // Stream the recording straight into History, one tick at a time,
    // rather than collecting it into a `Vec<Snapshot>` first and then
    // cloning every entry again on the way into the rings -- with a
    // known `total` (a cheap pre-count from the caller) the rings are
    // sized correctly up front, so there's still no eviction of the
    // recording's head, just without ever holding two full copies of
    // it in memory at once. Live collection is skipped entirely in
    // replay mode.
    if let Some(source) = opts.replay {
        app.replay_mode = true;
        // Resize the History rings if needed so the entire recording
        // fits: sessions longer than the live history
        // would otherwise lose the head on push.
        let needed = source.total.max(SESSION_CAP);
        app.history = History::new(needed);
        match crate::recording::RecordingReader::open(&source.path) {
            Ok(reader) => {
                for s in reader {
                    app.history.ingest(&s);
                }
            }
            Err(e) => {
                // Header-level errors (bad magic, wrong version) surface
                // here rather than at the earlier count() call if the
                // file changed between the two -- vanishingly unlikely,
                // but fail loudly rather than silently replaying nothing.
                return Err(e).context("re-opening recording for replay");
            }
        }
        // Park scrubber at the oldest tick so the user explores
        // forward through the recording.
        app.scrub_offset = app.history.session.len().saturating_sub(1);
        app.snap = app.history.session.nth_back(0).cloned();
    }

    // Skip collector setup in replay mode — IOReport / system_profiler
    // / ioreg probes do real work we don't need when there's no live
    // sampling to do.
    let collector: Option<CollectorHandle> = if app.replay_mode {
        None
    } else {
        Some(CollectorHandle::spawn(app.user_config.tick_ms))
    };

    // The hook and the guard hand the terminal back on a panic and on every
    // return below; the signal watch turns SIGTERM, SIGINT and SIGHUP into a
    // stop request the loop answers the same way `q` is answered.
    tty::install_panic_hook();
    tty::watch_stop_signals();
    let _tty = tty::enter()?;
    // Never dropped: `Terminal`'s drop shows the cursor again, as
    // `tty::restore` already has, and panics in `eprintln!` if that write
    // fails, as every write does once the terminal has hung up.
    let mut term = std::mem::ManuallyDrop::new(Terminal::new(CrosstermBackend::new(io::stdout()))?);

    // Keys and resizes are read on a thread of their own. Once the terminal
    // has hung up, crossterm's reader retries its read without end, and a
    // loop calling it could never answer the SIGHUP that came with it.
    let (event_tx, events) = mpsc::channel::<io::Result<Event>>();
    std::thread::Builder::new()
        .name("syswatch-input".into())
        .spawn(move || loop {
            let event = event::read();
            let failed = event.is_err();
            if event_tx.send(event).is_err() || failed {
                return;
            }
        })
        .context("starting the input thread")?;

    // The collector thread owns sampling. This loop drains its channel,
    // handles input, and redraws only when something changed: a new
    // snapshot, a key, a resize, or a footer flash expiring. It wakes
    // every POLL_SLICE because the wait for input is not woken by the
    // collector's channel or a stop signal; the wake itself costs a
    // `try_recv` and a few atomic loads and stores, not a frame.
    const POLL_SLICE: Duration = Duration::from_millis(50);
    let mut needs_draw = true;
    let mut mouse_on = false;

    let res = loop {
        if tty::stop_requested() {
            break Ok::<(), anyhow::Error>(());
        }
        #[cfg(debug_assertions)]
        tty::debug_panic_point("ui");

        if let Some(c) = collector.as_ref() {
            // The settings popup edits tick_ms live and `p` toggles pause;
            // both are cheap to forward every iteration. The clamp
            // matches `config::validate` and `settings::apply_edit`.
            c.set_tick_ms(app.user_config.tick_ms.clamp(MIN_TICK_MS, MAX_TICK_MS));
            c.set_paused(app.paused);

            for s in c.drain() {
                // Append to active recording (best-effort — we
                // don't want one bad write to brick the live UI).
                if let Some(rec) = app.recorder.as_mut() {
                    if let Err(e) = rec.push(&s) {
                        app.footer_flash = Some((
                            format!("recording: {}", e),
                            Instant::now() + Duration::from_secs(3),
                        ));
                        app.recorder = None;
                    }
                }

                app.ingest(s);
                needs_draw = true;
            }

            // Checked after the drain, so the thread's last sample is on
            // screen before the badge says there will be no more.
            if !app.collector_stalled && c.stopped() {
                app.collector_stalled = true;
                needs_draw = true;
            }
            // Replay mode: nothing to sample, the History ring is
            // pre-populated and the scrubber drives displayed_snap.
        }

        // A flash that just expired needs one more frame to disappear.
        if let Some((_, expires)) = app.footer_flash {
            if Instant::now() >= expires {
                app.footer_flash = None;
                needs_draw = true;
            }
        }

        // Follows the settings popup while it is open.
        if app.user_config.mouse != mouse_on {
            mouse_on = app.user_config.mouse;
            if let Err(e) = tty::set_mouse(mouse_on) {
                break Err(e.into());
            }
        }

        if needs_draw {
            // Lite's key handler needs the frame geometry to clamp
            // scrolling, and only the renderer normally sees it.
            if let Ok(size) = term.size() {
                app.last_area = Rect::new(0, 0, size.width, size.height);
            }
            if let Some(snap) = app.displayed_snap() {
                if let Err(e) = term.draw(|f| draw(f, &app, snap)) {
                    break Err(e.into());
                }
            }
            needs_draw = false;
        }

        match events.recv_timeout(POLL_SLICE) {
            Ok(Ok(Event::Key(k))) => {
                if app.handle_key(k) {
                    break Ok(());
                }
                needs_draw = true;
            }
            Ok(Ok(Event::Mouse(m))) => needs_draw |= app.handle_mouse(m),
            Ok(Ok(Event::Resize(_, _))) => needs_draw = true,
            Ok(Ok(_)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Err(e)) => break Err(e.into()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(anyhow::anyhow!("the input thread ended"));
            }
        }
    };

    tty::restore();
    // A hangup fails the frame's write or the key read, and its SIGHUP is
    // seen a moment before or after. That signal is why the call failed, so
    // the session ends the way any stop signal ends it.
    let res = match res {
        Err(_) if tty::stop_requested_within(Duration::from_millis(500)) => Ok(()),
        res => res,
    };
    // A background thread that dies can end the session with no more than
    // "the input thread ended"; its panic is what the user needs to see.
    let res = match (res, tty::background_panic()) {
        (Err(e), Some(panic)) => Err(e.context(panic)),
        (res, _) => res,
    };
    res?;
    if app.collector_stalled {
        anyhow::bail!(
            "live data stopped during the session: {}",
            tty::background_panic().unwrap_or("the collector thread ended")
        );
    }
    Ok(())
}

fn draw(f: &mut ratatui::Frame, app: &App, snap: &Snapshot) {
    app.hits.clear();
    let area = f.area();
    if area.width < 20 || area.height < 6 {
        return;
    }
    // Lite and Dense each own the whole frame — no header, no tab bar, no
    // footer chrome. That is the point: one screen, and every row of it is
    // content. Both carry their keybinds in their own borders instead.
    if app.view_mode == ViewMode::Lite || app.view_mode == ViewMode::Dense {
        if app.view_mode == ViewMode::Lite {
            crate::ui::lite::render(f, app, snap);
        } else {
            crate::ui::dense::render(f, app, snap);
        }
        // Modals draw over these views too. Returning before this is what made
        // `,` look dead in Lite and Dense: the popup's state flipped, and then
        // nothing on screen changed.
        if app.settings_active {
            crate::ui::settings::render(f, app, area);
        }
        if app.help_active {
            crate::ui::help::render(f, area, &app.help_scroll);
        }
        return;
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Length(1), // tab bar
            Constraint::Length(1), // status
            Constraint::Min(0),    // body
            Constraint::Length(1), // keys
        ])
        .split(area);

    chrome::draw_header(f, chunks[0], app, snap);
    if app.scrub_offset > 0 {
        app.hits.add(chunks[0], Hit::Newest);
    }
    chrome::draw_tab_bar(f, chunks[1], app);
    chrome::draw_status(f, chunks[2], app, snap);
    tabs::draw(f, chunks[3], app, snap);
    chrome::draw_footer(f, chunks[4], app, app.flash_text());

    // Modal popups paint over the dashboard. Help wins ties since it's
    // a hard requirement to read the docs even with settings open
    // (in practice both modals can't be open at once, but this is the
    // safe ordering).
    if app.settings_active {
        crate::ui::settings::render(f, app, area);
    }
    if app.help_active {
        crate::ui::help::render(f, area, &app.help_scroll);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::ProcTick;

    fn proc(pid: u32, cpu: f32) -> ProcTick {
        ProcTick {
            pid,
            cpu_pct: cpu,
            ..Default::default()
        }
    }

    fn snap_with(procs: Vec<ProcTick>) -> Snapshot {
        Snapshot {
            procs: procs.into(),
            ..Default::default()
        }
    }

    #[test]
    fn ewma_first_observation_is_value_itself() {
        let mut h = History::new(10);
        h.push(&snap_with(vec![proc(42, 80.0)]));
        // No prior reading → ewma = 0.7 * value + 0.3 * value = value.
        assert_eq!(h.proc_cpu_ewma.get(&42).copied(), Some(80.0));
    }

    #[test]
    fn ewma_converges_to_steady_state() {
        let mut h = History::new(20);
        // Stable signal at 100% over many ticks should pull EWMA toward 100.
        for _ in 0..15 {
            h.push(&snap_with(vec![proc(1, 100.0)]));
        }
        let v = h.proc_cpu_ewma.get(&1).copied().unwrap();
        assert!((v - 100.0).abs() < 0.01, "expected ≈100, got {}", v);
    }

    #[test]
    fn ewma_smooths_a_spike() {
        let mut h = History::new(20);
        for _ in 0..5 {
            h.push(&snap_with(vec![proc(1, 0.0)]));
        }
        // One transient spike to 100%.
        h.push(&snap_with(vec![proc(1, 100.0)]));
        let v = h.proc_cpu_ewma.get(&1).copied().unwrap();
        // Should be much less than 100 — the spike doesn't dominate.
        assert!(v > 20.0 && v < 50.0, "expected ~30, got {}", v);
    }

    #[test]
    fn ewma_prunes_pids_absent_from_latest_snapshot() {
        let mut h = History::new(10);
        h.push(&snap_with(vec![proc(1, 50.0), proc(2, 50.0)]));
        assert!(h.proc_cpu_ewma.contains_key(&1));
        assert!(h.proc_cpu_ewma.contains_key(&2));

        // pid 2 disappears.
        h.push(&snap_with(vec![proc(1, 50.0)]));
        assert!(h.proc_cpu_ewma.contains_key(&1));
        assert!(!h.proc_cpu_ewma.contains_key(&2));
    }

    // ── per-process series over the session ──────────────────────────────

    fn cpu_series(h: &History, width: usize, back: usize) -> QuickMap<u32, Vec<f32>> {
        let win = Window::new(h.session.len(), width, back, 1);
        h.proc_series(&win, |p| Some(p.pid), |p| p.cpu_pct)
    }

    #[test]
    fn an_ended_process_keeps_its_history() {
        let mut h = History::new(10);
        h.push(&snap_with(vec![proc(1, 10.0), proc(2, 40.0)]));
        h.push(&snap_with(vec![proc(1, 20.0)]));
        let series = cpu_series(&h, 8, 0);
        assert_eq!(series[&1], vec![10.0, 20.0]);
        assert_eq!(series[&2][0], 40.0);
        assert!(series[&2][1].is_nan());
    }

    #[test]
    fn processes_sharing_a_key_are_added_up() {
        let mut h = History::new(10);
        h.push(&snap_with(vec![proc(1, 10.0), proc(2, 40.0)]));
        let win = Window::new(1, 4, 0, 1);
        let all = h.proc_series(&win, |_| Some("all"), |p| p.cpu_pct);
        assert_eq!(all["all"], vec![50.0]);
    }

    // ── the moment on screen ─────────────────────────────────────────────

    fn at(secs: u64) -> Snapshot {
        Snapshot {
            t: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            ..Default::default()
        }
    }

    fn app_with(ticks: u64) -> App {
        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        for i in 0..ticks {
            app.ingest(at(i));
        }
        app
    }

    fn shown(app: &App) -> u64 {
        let t = app.displayed_snap().expect("a snapshot").t;
        t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs()
    }

    #[test]
    fn looking_back_holds_one_moment_while_samples_arrive() {
        let mut app = app_with(50);
        app.look_at(20);
        assert_eq!(shown(&app), 29);
        for i in 50..80 {
            app.ingest(at(i));
            assert_eq!(shown(&app), 29);
        }
        assert_eq!(app.scrub_offset, 50);
    }

    #[test]
    fn a_held_moment_outlives_the_normal_session_depth_and_is_then_given_up() {
        let mut app = app_with(SESSION_CAP as u64);
        app.look_at(usize::MAX);
        let mut t = SESSION_CAP as u64;
        while !app.pin_lost {
            assert_eq!(shown(&app), 0);
            app.ingest(at(t));
            t += 1;
            assert!(t < 10_000, "the session must stay bounded");
        }
        assert_eq!(app.history.session.len(), PINNED_SESSION_CAP);
        assert_eq!(app.history.findings.len(), PINNED_SESSION_CAP);
        assert_eq!(app.scrub_offset, PINNED_SESSION_CAP - 1);
        // Back to live hands the memory back.
        app.look_at(0);
        assert_eq!(app.history.session.len(), SESSION_CAP);
        assert_eq!(app.history.findings.len(), SESSION_CAP);
    }

    #[test]
    fn a_short_session_is_not_shortened_by_looking_back() {
        let mut app = app_with(5);
        app.look_at(4);
        app.ingest(at(5));
        assert_eq!(app.history.session.cap(), SESSION_CAP);
    }

    #[test]
    fn every_series_is_in_step_with_the_displayed_snapshot() {
        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        for i in 0..200u64 {
            let mut s = at(i);
            s.cpu.usage_pct = (i % 100) as f32;
            app.ingest(s);
        }
        app.look_at(37);
        let snap = app.displayed_snap().unwrap();
        assert_eq!(app.history.cpu.nth_back(37), Some(&snap.cpu.usage_pct));
        assert_eq!(app.history.times.nth_back(37), Some(&snap.t));
        let win = app.window(app.history.cpu.len(), 60);
        let cpu = app.history.cpu.to_vec();
        assert_eq!(cpu[win.cursor.unwrap().sample], snap.cpu.usage_pct);
    }

    #[test]
    fn brackets_jump_between_incidents_in_every_view() {
        for view in [ViewMode::Full, ViewMode::Lite, ViewMode::Dense] {
            let mut app = App::new(TabId::Overview, SyswatchConfig::default());
            app.view_mode = view;
            for i in 0..60u64 {
                let mut s = at(i);
                if (10..15).contains(&i) || (30..35).contains(&i) {
                    // Load far above the core count is raised at once.
                    s.cpu.per_core = vec![0.0; 2];
                    s.cpu.load_1 = 20.0;
                }
                app.ingest(s);
            }
            assert_eq!(app.history.incidents.len(), 2);
            press(&mut app, '[');
            assert_eq!(shown(&app), 30);
            press(&mut app, '[');
            assert_eq!(shown(&app), 10);
            press(&mut app, '[');
            assert_eq!(shown(&app), 10, "nothing earlier");
            press(&mut app, ']');
            assert_eq!(shown(&app), 30);
            press(&mut app, ']');
            assert_eq!(app.scrub_offset, 0, "past the last one is live");
        }
    }

    #[test]
    fn findings_belong_to_the_displayed_moment() {
        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        for i in 0..20u64 {
            let mut s = at(i);
            if i == 10 {
                s.cpu.per_core = vec![0.0; 2];
                s.cpu.load_1 = 20.0;
            }
            app.ingest(s);
        }
        assert!(app.displayed_findings().is_empty());
        app.look_at(9);
        assert_eq!(app.displayed_findings().len(), 1);
    }

    #[test]
    fn gpu_util_by_name_records_only_devices_reporting_util() {
        use crate::collect::GpuTick;
        let mut h = History::new(10);
        let snap = Snapshot {
            gpus: vec![
                GpuTick {
                    name: "Apple M3 Max".into(),
                    util_pct: Some(42.0),
                    ..Default::default()
                },
                GpuTick {
                    name: "headless dGPU".into(),
                    util_pct: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        h.push(&snap);

        // The reporting device gets its own series; the silent one stays
        // absent so the tab can show "no live util" rather than a fake line.
        assert_eq!(
            h.gpu_util_by_name.get("Apple M3 Max").map(|r| r.to_vec()),
            Some(vec![42.0])
        );
        assert!(!h.gpu_util_by_name.contains_key("headless dGPU"));
        // Aggregate ring still carries the cross-device max.
        assert_eq!(h.gpu_util.last().copied(), Some(42.0));
    }

    #[test]
    fn gpu_util_by_name_appends_across_ticks() {
        use crate::collect::GpuTick;
        let mut h = History::new(10);
        for u in [10.0_f32, 30.0, 55.0] {
            h.push(&Snapshot {
                gpus: vec![GpuTick {
                    name: "gpu0".into(),
                    util_pct: Some(u),
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
        assert_eq!(
            h.gpu_util_by_name.get("gpu0").map(|r| r.to_vec()),
            Some(vec![10.0, 30.0, 55.0])
        );
    }

    #[test]
    fn gpu_vram_by_name_records_used_fraction_only_when_reported() {
        use crate::collect::GpuTick;
        let mut h = History::new(10);
        // Tick 1: full VRAM figures → fraction recorded.
        h.push(&Snapshot {
            gpus: vec![GpuTick {
                name: "gpu0".into(),
                vram_total_bytes: Some(1000),
                vram_used_bytes: Some(250),
                ..Default::default()
            }],
            ..Default::default()
        });
        // Tick 2: total but no used → a gap, not a made-up sample.
        h.push(&Snapshot {
            gpus: vec![GpuTick {
                name: "gpu0".into(),
                vram_total_bytes: Some(1000),
                vram_used_bytes: None,
                ..Default::default()
            }],
            ..Default::default()
        });
        let kept = h.gpu_vram_by_name["gpu0"].to_vec();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0], 0.25);
        assert!(kept[1].is_nan());
    }

    #[test]
    fn gpu_vram_falls_back_to_system_memory_total() {
        use crate::collect::{GpuTick, MemTick};
        let mut h = History::new(10);
        // Apple Silicon shape: no dedicated VRAM total, but used is reported,
        // and the snapshot carries total system RAM. The fraction is
        // recorded against system RAM so the history isn't perpetually empty.
        h.push(&Snapshot {
            mem: MemTick {
                total_bytes: 32 * 1024 * 1024 * 1024,
                ..Default::default()
            },
            gpus: vec![GpuTick {
                name: "Apple M3 Pro".into(),
                vram_total_bytes: None,
                vram_used_bytes: Some(8 * 1024 * 1024 * 1024),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert_eq!(
            h.gpu_vram_by_name.get("Apple M3 Pro").map(|r| r.to_vec()),
            Some(vec![0.25])
        );
    }

    #[test]
    fn draw_does_not_panic_on_overview_and_gpu_with_live_gpu() {
        use crate::collect::{CpuTick, GpuTick};
        use crate::config::SyswatchConfig;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mk = |util: f32| Snapshot {
            cpu: CpuTick {
                usage_pct: 40.0,
                per_core: vec![20.0, 60.0, 90.0, 10.0],
                ..Default::default()
            },
            gpus: vec![GpuTick {
                name: "Apple M3 Max".into(),
                vendor: "Apple".into(),
                util_pct: Some(util),
                ..Default::default()
            }],
            procs: vec![proc(1, 50.0)].into(),
            ..Default::default()
        };

        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        for u in [10.0_f32, 55.0, 80.0] {
            app.history.push(&mk(u));
        }
        let last = mk(80.0);
        app.snap = Some(last.clone());

        // Tall backend so the GPU card is big enough to carve the chart strip.
        for tab in [TabId::Overview, TabId::Gpu] {
            app.active = tab;
            let backend = TestBackend::new(120, 40);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| draw(f, &app, &last))
                .unwrap_or_else(|e| panic!("draw panicked on {:?}: {e}", tab));
        }
    }

    #[test]
    fn draw_does_not_panic_across_tabs_sizes_and_gpu_shapes() {
        use crate::collect::{CpuTick, GpuTick};
        use crate::config::SyswatchConfig;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let gpu = |name: &str, util: Option<f32>| GpuTick {
            name: name.into(),
            vendor: "Test".into(),
            util_pct: util,
            ..Default::default()
        };

        let gpu_sets: Vec<Vec<GpuTick>> = vec![
            vec![],
            vec![gpu("gpu0", Some(50.0))],
            vec![gpu("gpu0", None)],
            vec![gpu("iGPU", Some(20.0)), gpu("dGPU", Some(95.0))],
            vec![gpu("iGPU", Some(20.0)), gpu("dGPU", None)],
        ];

        let sizes = [(10u16, 5u16), (20, 8), (40, 12), (80, 24), (200, 60)];

        for gpus in &gpu_sets {
            let mk = || Snapshot {
                cpu: CpuTick {
                    usage_pct: 40.0,
                    per_core: vec![20.0, 60.0, 90.0, 10.0],
                    ..Default::default()
                },
                gpus: gpus.clone(),
                procs: vec![proc(1, 50.0)].into(),
                ..Default::default()
            };
            let mut app = App::new(TabId::Overview, SyswatchConfig::default());
            for _ in 0..3 {
                app.history.push(&mk());
            }
            let last = mk();
            app.snap = Some(last.clone());

            for &tab in ALL_TABS {
                app.active = tab;
                for &(w, h) in &sizes {
                    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
                    terminal.draw(|f| draw(f, &app, &last)).unwrap_or_else(|e| {
                        panic!(
                            "draw panicked: tab={:?} size={}x{} gpus={}: {e}",
                            tab,
                            w,
                            h,
                            gpus.len()
                        )
                    });
                }
            }
        }
    }

    /// Lite writes to absolute cell coordinates rather than laying out with
    /// ratatui widgets, so an off-by-one in a column constant is a panic, not
    /// a cosmetic bug. Sweep every state at every plausible size.
    #[test]
    fn lite_draw_does_not_panic_across_sizes_and_states() {
        use crate::collect::{CpuTick, FanTick, MemTick, PowerTick, ThermalZone};
        use crate::config::SyswatchConfig;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mk = || Snapshot {
            host: crate::collect::HostInfo {
                hostname: "jules-mbp".into(),
                cpu_cores: 10,
                uptime_secs: 348_000,
                ..Default::default()
            },
            cpu: CpuTick {
                usage_pct: 40.0,
                load_1: 1.42,
                per_core: vec![20.0, 60.0, 90.0, 10.0],
                ..Default::default()
            },
            mem: MemTick {
                total_bytes: 34_359_738_368,
                used_bytes: 21_260_179_865,
                available_bytes: 13_099_558_503,
                ..Default::default()
            },
            power: PowerTick {
                thermal_zones: vec![ThermalZone {
                    name: "CPU package".into(),
                    temp_c: 52.0,
                }],
                fans: vec![FanTick {
                    name: "fan0".into(),
                    rpm: 1800,
                    target_rpm: None,
                }],
                system_power_w: Some(11.0),
                ..Default::default()
            },
            // A long CJK name and an empty one — the two shapes most likely
            // to overflow a fixed-width column.
            procs: vec![
                ProcTick {
                    pid: 1,
                    name: "firefox".into(),
                    user: "jules".into(),
                    cpu_pct: 18.4,
                    threads: Some(89),
                    ..Default::default()
                },
                ProcTick {
                    pid: 2,
                    name: "网络监视器进程网络监视器".into(),
                    user: "_windowserver".into(),
                    cpu_pct: 6.4,
                    threads: None,
                    ..Default::default()
                },
                ProcTick {
                    pid: 3,
                    name: String::new(),
                    user: String::new(),
                    cpu_pct: 0.0,
                    ..Default::default()
                },
            ]
            .into(),
            ..Default::default()
        };

        // Below the reference grid, at it, and well beyond it.
        let sizes = [
            (10u16, 5u16),
            (40, 12),
            (79, 23),
            (80, 24),
            (81, 25),
            (200, 60),
        ];

        for &(w, h) in &sizes {
            for &(detail, filtering, filter) in &[
                (false, false, ""),
                (true, false, ""),
                (false, true, "fire"),
                (false, false, "zzz-matches-nothing"),
                (true, true, "j"),
            ] {
                let mut app = App::new(TabId::Overview, SyswatchConfig::default());
                app.view_mode = ViewMode::Lite;
                for _ in 0..3 {
                    app.history.push(&mk());
                }
                let last = mk();
                app.snap = Some(last.clone());
                app.lite.detail_open = detail;
                app.lite.filter_input = filtering;
                app.lite.filter_text = filter.into();
                // Selection past the end of a filtered list is exactly the
                // state a user reaches by filtering after scrolling down.
                app.lite.selected = 2;

                for paused in [false, true] {
                    app.paused = paused;
                    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
                    terminal.draw(|f| draw(f, &app, &last)).unwrap_or_else(|e| {
                        panic!(
                            "lite draw panicked: size={}x{} detail={} filter={:?} paused={}: {e}",
                            w, h, detail, filter, paused
                        )
                    });
                }
            }
        }
    }

    /// Every view and every tab has to survive terminals from 1x1 to 30x10.
    /// A size reaches the code three ways, and this checks each. `draw` is
    /// the normal path. The Lite and Dense renderers are called directly too,
    /// since both say they handle any size. The key handlers lay out against
    /// `last_area` without `draw`'s floor. Dense's compact layout used to
    /// panic at heights 3 to 8, through `draw` at 6 to 8 and through the key
    /// handler at 3 to 5.
    #[test]
    fn every_view_and_tab_survives_tiny_terminals() {
        use crate::collect::{
            CpuTick, DiskUsageTick, GpuTick, InterfaceTick, MemTick, PressureTick, ServiceStatus,
            ServiceTick,
        };
        use crate::config::SyswatchConfig;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let snap = Snapshot {
            cpu: CpuTick {
                usage_pct: 40.0,
                load_1: 1.42,
                per_core: vec![20.0, 60.0, 90.0, 10.0],
                ..Default::default()
            },
            mem: MemTick {
                total_bytes: 34_359_738_368,
                used_bytes: 21_260_179_865,
                available_bytes: 13_099_558_503,
                swap_total_bytes: 4_294_967_296,
                swap_used_bytes: 1_073_741_824,
                ..Default::default()
            },
            disks: vec![DiskUsageTick {
                mount_point: "/".into(),
                device: "/dev/nvme0n1p3".into(),
                fs_type: "btrfs".into(),
                total_bytes: 1_000_000_000_000,
                used_bytes: 400_000_000_000,
                available_bytes: 600_000_000_000,
                usage_pct: 40.0,
                ..Default::default()
            }],
            net: vec![InterfaceTick {
                name: "eth0".into(),
                is_up: true,
                rx_rate: 1_000_000.0,
                tx_rate: 50_000.0,
                ..Default::default()
            }],
            gpus: vec![GpuTick {
                name: "gpu0".into(),
                vendor: "Test".into(),
                util_pct: Some(50.0),
                ..Default::default()
            }],
            services: vec![ServiceTick {
                name: "sshd.service".into(),
                status: ServiceStatus::Running,
                pid: Some(900),
                ..Default::default()
            }],
            pressure: Some(PressureTick {
                cpu_some: 12.0,
                ..Default::default()
            }),
            procs: vec![
                ProcTick {
                    pid: 1,
                    name: "firefox".into(),
                    user: "jules".into(),
                    cpu_pct: 18.4,
                    ..Default::default()
                },
                ProcTick {
                    pid: 2,
                    name: "网络监视器进程网络监视器".into(),
                    cpu_pct: 6.4,
                    ..Default::default()
                },
                proc(3, 0.0),
            ]
            .into(),
            ..Default::default()
        };

        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        for _ in 0..3 {
            app.history.push(&snap);
        }
        app.snap = Some(snap.clone());

        // Full once per tab. Lite and Dense own the whole frame, so the tab
        // behind them doesn't change what they draw; Dense goes once per
        // zoom state instead, since zoom changes its layout.
        let mut screens: Vec<(ViewMode, TabId, Option<u8>)> = ALL_TABS
            .iter()
            .map(|&t| (ViewMode::Full, t, None))
            .collect();
        screens.push((ViewMode::Lite, TabId::Overview, None));
        screens.push((ViewMode::Dense, TabId::Overview, None));
        for z in 1..=6 {
            screens.push((ViewMode::Dense, TabId::Overview, Some(z)));
        }
        // The keys whose handlers read the frame geometry.
        let keys = [
            KeyCode::Down,
            KeyCode::Up,
            KeyCode::PageDown,
            KeyCode::PageUp,
            KeyCode::End,
            KeyCode::Home,
            KeyCode::Char('1'),
            KeyCode::Char('2'),
            KeyCode::Char('3'),
            KeyCode::Char('4'),
            KeyCode::Char('5'),
            KeyCode::Char('6'),
            KeyCode::Esc,
        ];

        // Each panic prints through the default hook, so stop after a few
        // rather than flooding the log with thousands of the same one.
        const MAX_FAILURES: usize = 20;
        let mut failures: Vec<String> = Vec::new();
        let mut check = |what: String, f: &mut dyn FnMut()| {
            if failures.len() < MAX_FAILURES && catch_unwind(AssertUnwindSafe(f)).is_err() {
                failures.push(what);
            }
        };

        for w in 1..=30u16 {
            for h in 1..=10u16 {
                for &(view, tab, zoom) in &screens {
                    for overlay in ["", "help", "settings"] {
                        app.view_mode = view;
                        app.active = tab;
                        app.dense.zoom = zoom;
                        app.help_active = overlay == "help";
                        app.settings_active = overlay == "settings";
                        check(
                            format!("draw {view:?} {tab:?} zoom={zoom:?} {overlay} {w}x{h}"),
                            &mut || {
                                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                                term.draw(|f| draw(f, &app, &snap)).unwrap();
                            },
                        );
                    }
                    app.help_active = false;
                    app.settings_active = false;
                    match view {
                        ViewMode::Lite => check(format!("lite::render {w}x{h}"), &mut || {
                            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                            term.draw(|f| crate::ui::lite::render(f, &app, &snap))
                                .unwrap();
                        }),
                        ViewMode::Dense => {
                            check(format!("dense::render zoom={zoom:?} {w}x{h}"), &mut || {
                                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                                term.draw(|f| crate::ui::dense::render(f, &app, &snap))
                                    .unwrap();
                            })
                        }
                        ViewMode::Full => {}
                    }
                    if view != ViewMode::Full {
                        app.last_area = Rect::new(0, 0, w, h);
                        for &code in &keys {
                            app.view_mode = view;
                            app.dense.zoom = zoom;
                            check(
                                format!("key {code:?} in {view:?} zoom={zoom:?} {w}x{h}"),
                                &mut || {
                                    app.handle_key(KeyEvent::from(code));
                                },
                            );
                        }
                    }
                }
            }
        }

        assert!(
            failures.is_empty(),
            "panicked in {} cases (the count stops at {MAX_FAILURES}): {failures:#?}",
            failures.len()
        );
    }

    /// Toggling views must not disturb the other view's cursor, and leaving
    /// Lite must close its transient state so returning is a clean screen.
    #[test]
    fn lite_toggle_round_trips_without_leaking_state() {
        use crate::config::SyswatchConfig;
        use crossterm::event::{KeyCode, KeyEvent};

        let mut app = App::new(TabId::Procs, SyswatchConfig::default());
        app.proc_sel = 4;
        app.snap = Some(snap_with(vec![proc(1, 10.0), proc(2, 5.0)]));

        app.handle_key(KeyEvent::from(KeyCode::Char('L')));
        assert_eq!(app.view_mode, ViewMode::Lite);

        app.lite.detail_open = true;
        app.handle_key(KeyEvent::from(KeyCode::Char('L')));

        assert_eq!(app.view_mode, ViewMode::Full);
        assert!(!app.lite.detail_open, "detail should close on leaving Lite");
        assert!(!app.lite.filter_input, "filter input should close too");
        assert_eq!(app.proc_sel, 4, "the full TUI's cursor must not move");
        assert_eq!(app.active, TabId::Procs, "nor its tab");
    }

    /// While the filter box is open it owns every printable key — including
    /// the ones that are hotkeys everywhere else. Typing "L" searches for L.
    #[test]
    fn lite_filter_input_swallows_hotkeys() {
        use crate::config::SyswatchConfig;
        use crossterm::event::{KeyCode, KeyEvent};

        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        app.view_mode = ViewMode::Lite;
        app.snap = Some(snap_with(vec![proc(1, 10.0)]));
        app.handle_key(KeyEvent::from(KeyCode::Char('/')));
        assert!(app.lite.filter_input);

        for c in ['L', 'p', 'q', '?'] {
            app.handle_key(KeyEvent::from(KeyCode::Char(c)));
        }
        assert_eq!(app.lite.filter_text, "Lpq?");
        assert_eq!(app.view_mode, ViewMode::Lite, "L must not have toggled");
        assert!(!app.paused, "p must not have paused");
        assert!(!app.help_active, "? must not have opened help");
    }

    /// `p` pauses from either view — the two share one collector, so the
    /// pause has to be the same pause.
    #[test]
    fn lite_pause_is_the_app_pause() {
        use crate::config::SyswatchConfig;
        use crossterm::event::{KeyCode, KeyEvent};

        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        app.view_mode = ViewMode::Lite;
        app.handle_key(KeyEvent::from(KeyCode::Char('p')));
        assert!(app.paused);
        app.handle_key(KeyEvent::from(KeyCode::Char('p')));
        assert!(!app.paused);
    }

    /// Opening detail expands the selected row; it must never reassign the
    /// selection to make room (the design draft's "moves to index 1").
    #[test]
    fn lite_detail_does_not_move_the_selection() {
        use crate::config::SyswatchConfig;
        use crossterm::event::{KeyCode, KeyEvent};

        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        app.view_mode = ViewMode::Lite;
        app.last_area = Rect::new(0, 0, 80, 24);
        app.snap = Some(snap_with(
            (0..8)
                .map(|i| ProcTick {
                    name: format!("p{i}"),
                    ..proc(i, 10.0 - i as f32)
                })
                .collect(),
        ));

        for _ in 0..3 {
            app.handle_key(KeyEvent::from(KeyCode::Down));
        }
        assert_eq!(app.lite.selected, 3);

        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(app.lite.detail_open);
        assert_eq!(app.lite.selected, 3, "detail must not move the selection");

        // Selecting deep into the list with detail open scrolls instead.
        for _ in 0..4 {
            app.handle_key(KeyEvent::from(KeyCode::Down));
        }
        assert_eq!(app.lite.selected, 7);
        let visible = crate::ui::lite::Layout::new(app.last_area).visible_procs(true) as usize;
        assert!(
            app.lite.selected < app.lite.offset + visible,
            "selection {} scrolled out of the {}-row window at offset {}",
            app.lite.selected,
            visible,
            app.lite.offset
        );
    }

    /// Esc unwinds one layer at a time rather than dumping every bit of
    /// state at once — the same behaviour NetWatch Lite has.
    #[test]
    fn lite_esc_unwinds_one_layer_at_a_time() {
        use crate::config::SyswatchConfig;
        use crossterm::event::{KeyCode, KeyEvent};

        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        app.view_mode = ViewMode::Lite;
        app.snap = Some(snap_with(vec![proc(1, 10.0)]));
        app.lite.filter_text = "fire".into();
        app.lite.detail_open = true;

        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert!(!app.lite.detail_open);
        assert_eq!(
            app.lite.filter_text, "fire",
            "filter survives the first Esc"
        );

        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert!(app.lite.filter_text.is_empty());
    }

    #[test]
    #[ignore = "samples the live machine; run explicitly"]
    fn lite_renders_live_sample() {
        use crate::config::SyswatchConfig;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut c = Collector::new(1000);
        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        app.view_mode = ViewMode::Lite;
        let mut last = c.sample();
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(400));
            last = c.sample();
            app.ingest(last.clone());
        }

        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| draw(f, &app, &last)).unwrap();
        let buf = term.backend().buffer();
        let rows: Vec<String> = (0..24)
            .map(|y| {
                (0..80)
                    .map(|x| buf[(x, y)].symbol().chars().next().unwrap_or(' '))
                    .collect::<String>()
            })
            .collect();
        for r in &rows {
            println!("|{}", r.trim_end());
        }

        // Real data must actually reach the screen — a Lite that renders its
        // chrome perfectly around empty fields is the failure mode a
        // fixture-driven test can't see.
        assert!(rows[0].starts_with(" syswatch  "), "header: {:?}", rows[0]);
        assert!(
            rows[0].contains(&last.host.hostname),
            "hostname missing: {:?}",
            rows[0]
        );
        assert!(rows[2].contains("% cpu"), "cpu label: {:?}", rows[2]);
        assert!(rows[6].contains("GB /"), "mem label: {:?}", rows[6]);
        assert!(rows[9].contains("ago") && rows[9].contains("now"));
        assert!(rows[10].starts_with(" temp "), "vitals: {:?}", rows[10]);
        for (k, label) in crate::ui::lite::FOOTER_KEYS {
            assert!(rows[23].contains(label), "footer missing {} {}", k, label);
        }
        // The live machine has processes; at least the first row must be one.
        assert!(
            !rows[14].trim().is_empty(),
            "no process rows rendered from a live sample"
        );
    }

    /// `V` walks all three views and comes back round. The config follows it,
    /// so the choice survives a restart.
    /// `,` reaches the settings menu from every view. netwatch offers it
    /// everywhere; a menu that only opens in one of three views is a menu
    /// users reasonably conclude is broken.
    #[test]
    fn comma_opens_the_menu_from_every_view() {
        for view in [ViewMode::Full, ViewMode::Lite, ViewMode::Dense] {
            let mut app = App::new(TabId::Overview, SyswatchConfig::default());
            app.view_mode = view;
            press(&mut app, ',');
            assert!(app.settings_active, "{view:?}: , did not open the menu");
        }
    }

    /// The popup must own input while it is up. With the modal check below the
    /// view routing, `handle_lite_key` / `handle_dense_key` swallowed the
    /// popup's own keys — it opened, then could not be driven or dismissed.
    #[test]
    fn the_menu_owns_input_in_every_view() {
        for view in [ViewMode::Full, ViewMode::Lite, ViewMode::Dense] {
            let mut app = App::new(TabId::Overview, SyswatchConfig::default());
            app.view_mode = view;
            press(&mut app, ',');
            app.handle_key(KeyEvent::from(KeyCode::Down));
            assert!(
                app.settings_cursor > 0,
                "{view:?}: the popup did not receive Down"
            );
            app.handle_key(KeyEvent::from(KeyCode::Esc));
            assert!(!app.settings_active, "{view:?}: Esc did not close the menu");
            // And the view behind it is untouched.
            assert_eq!(app.view_mode, view);
        }
    }

    /// `1`–`6` are drawn in every box border, so they have to do something.
    #[test]
    fn box_hotkeys_zoom_and_toggle_back() {
        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        app.view_mode = ViewMode::Dense;
        app.last_area = ratatui::layout::Rect::new(0, 0, 130, 44);
        press(&mut app, '3');
        assert_eq!(app.dense.zoom, Some(3));
        press(&mut app, '3'); // same key toggles back out
        assert_eq!(app.dense.zoom, None);
        press(&mut app, '6');
        assert_eq!(app.dense.zoom, Some(6));
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.dense.zoom, None, "Esc must restore the grid");
    }

    /// Compact has three boxes. `4`–`6` there must not blank the screen.
    #[test]
    fn compact_ignores_box_hotkeys_it_does_not_have() {
        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        app.view_mode = ViewMode::Dense;
        app.last_area = ratatui::layout::Rect::new(0, 0, 80, 24);
        for c in ['4', '5', '6'] {
            press(&mut app, c);
            assert_eq!(app.dense.zoom, None, "{c} should be inert in compact");
        }
        press(&mut app, '3');
        assert_eq!(app.dense.zoom, Some(3));
    }

    #[test]
    fn v_cycles_full_lite_dense_and_wraps() {
        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        assert_eq!(app.view_mode, ViewMode::Full);
        app.cycle_view();
        assert_eq!(app.view_mode, ViewMode::Lite);
        assert_eq!(app.user_config.view, "lite");
        app.cycle_view();
        assert_eq!(app.view_mode, ViewMode::Dense);
        assert_eq!(app.user_config.view, "dense");
        app.cycle_view();
        assert_eq!(app.view_mode, ViewMode::Full);
        assert_eq!(app.user_config.view, "full");
    }

    /// Each view keeps its own cursor: cycling away and back must not drag
    /// another view's selection with it.
    #[test]
    fn views_do_not_share_a_selection() {
        let mut app = App::new(TabId::Overview, SyswatchConfig::default());
        app.lite.selected = 4;
        app.dense.selected = 9;
        app.cycle_view();
        app.cycle_view();
        app.cycle_view();
        assert_eq!(app.lite.selected, 4);
        assert_eq!(app.dense.selected, 9);
    }

    #[test]
    fn session_mirrors_snapshots_into_ring() {
        let mut h = History::new(3);
        for cpu in [10.0, 20.0, 30.0, 40.0_f32] {
            h.push(&snap_with(vec![proc(1, cpu)]));
        }
        // Cap=3 → drops the oldest (10.0).
        let session = h.session.to_vec();
        assert_eq!(session.len(), 3);
        assert_eq!(session[0].procs[0].cpu_pct, 20.0);
        assert_eq!(session[2].procs[0].cpu_pct, 40.0);
    }

    // ── proc filter keybinding (issue #18) ──────────────────────────────

    fn press(app: &mut App, c: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }

    #[test]
    fn slash_and_f_both_open_the_filter_on_every_filterable_tab() {
        // On layouts like ergol, `/` sits on the AltGr layer and can be
        // unreachable, so `f` is an equivalent trigger (issue #18). Both
        // must work on every tab that has a table to search — the reporter
        // of issue #20 hit Memory, where only Procs was wired up.
        for tab in [TabId::Procs, TabId::Memory, TabId::Services] {
            for key in ['/', 'f'] {
                let mut app = App::new(tab, SyswatchConfig::default());
                press(&mut app, key);
                assert!(
                    app.filter_input,
                    "'{key}' should open the filter on {}",
                    tab.title()
                );
            }
        }
    }

    #[test]
    fn filter_trigger_is_inert_on_unfilterable_tabs() {
        // Tabs with no table to narrow must stay inert — and must not
        // advertise the key either, which is checked by pairing the
        // handler against the same `supports_filter` the footer reads.
        for tab in [TabId::Overview, TabId::Cpu, TabId::Disks, TabId::Timeline] {
            assert!(!tab.supports_filter(), "{} should not filter", tab.title());
            let mut app = App::new(tab, SyswatchConfig::default());
            press(&mut app, '/');
            press(&mut app, 'f');
            assert!(!app.filter_input, "{} opened a filter", tab.title());
        }
    }

    #[test]
    fn filter_carries_across_filterable_tabs() {
        // One shared filter: typing it on Procs and switching to Memory
        // keeps the narrowing, rather than silently resetting.
        let mut app = App::new(TabId::Procs, SyswatchConfig::default());
        press(&mut app, '/');
        press(&mut app, 's');
        press(&mut app, 'h');
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.filter_active.as_deref(), Some("sh"));
        press(&mut app, '3'); // Memory
        assert_eq!(app.active, TabId::Memory);
        assert_eq!(app.filter_active.as_deref(), Some("sh"));
    }

    #[test]
    fn changing_the_filter_resets_both_table_selections() {
        // The filter is shared, so a stale cursor on the *other* tab is
        // just as out of bounds as one on the tab in view.
        let mut app = App::new(TabId::Services, SyswatchConfig::default());
        app.proc_sel = 12;
        app.service_sel = 9;
        press(&mut app, '/');
        press(&mut app, 'x');
        assert_eq!(app.proc_sel, 0);
        assert_eq!(app.service_sel, 0);
    }

    #[test]
    fn f_types_into_the_filter_buffer_once_editing() {
        // The `f` alias must not swallow a literal 'f' the user types as
        // part of a filter term — input mode routes chars to the buffer.
        let mut app = App::new(TabId::Procs, SyswatchConfig::default());
        press(&mut app, '/');
        assert!(app.filter_input);
        press(&mut app, 'f');
        assert_eq!(app.filter_buf, "f");
    }

    // ── mouse ───────────────────────────────────────────────────────────

    /// Thirty ticks of five processes, drawn once so there is something to
    /// click.
    fn clickable(tab: TabId) -> App {
        let mut app = App::new(tab, SyswatchConfig::default());
        for i in 0..30u64 {
            let mut s = snap_with(
                (1..=5)
                    .map(|n| ProcTick {
                        name: format!("p{n}"),
                        ..proc(n, 60.0 - n as f32)
                    })
                    .collect(),
            );
            s.t = std::time::UNIX_EPOCH + Duration::from_secs(1000 + i);
            s.cpu.per_core = vec![50.0; 4];
            app.ingest(s);
        }
        show(&app);
        app
    }

    fn show(app: &App) -> String {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(150, 40)).unwrap();
        let snap = app.displayed_snap().unwrap();
        term.draw(|f| draw(f, app, snap)).unwrap();
        let buf = term.backend().buffer();
        (0..40)
            .map(|y| (0..150).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect()
    }

    fn mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) -> bool {
        app.handle_mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// Click the cell where `text` is drawn.
    fn click(app: &mut App, text: &str) {
        let screen = show(app);
        let (row, line) = screen
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(text))
            .unwrap_or_else(|| panic!("no {text:?} in\n{screen}"));
        let col = line[..line.find(text).unwrap()].chars().count();
        let left = MouseEventKind::Down(MouseButton::Left);
        mouse(app, left, col as u16, row as u16);
    }

    #[test]
    fn tab_keys_run_in_order_without_a_gap() {
        let keys: String = ALL_TABS.iter().map(|t| t.glyph()).collect();
        assert_eq!(keys, "1234567890-");
        let mut app = clickable(TabId::Overview);
        for &tab in ALL_TABS {
            let key = tab.glyph().chars().next().unwrap();
            app.handle_key(KeyEvent::from(KeyCode::Char(key)));
            assert_eq!(app.active, tab);
            assert_eq!(TabId::from_str_loose(tab.glyph()), Some(tab));
        }
    }

    #[test]
    fn overview_titles_carry_the_keys_of_the_tabs_they_open() {
        for (title, tab) in [
            ("2 cpu", TabId::Cpu),
            ("3 memory", TabId::Memory),
            ("4 disk", TabId::Disks),
            ("5 programs", TabId::Procs),
            ("9 net", TabId::Net),
            ("- findings", TabId::Insights),
        ] {
            assert!(title.starts_with(tab.glyph()), "{title}");
            let mut app = clickable(TabId::Overview);
            click(&mut app, title);
            assert_eq!(app.active, tab, "{title}");
        }
    }

    #[test]
    fn every_tab_label_opens_its_tab() {
        let mut app = clickable(TabId::Overview);
        for &tab in ALL_TABS.iter().rev() {
            click(&mut app, &format!("{} {}", tab.glyph(), tab.title()));
            assert_eq!(app.active, tab);
        }
    }

    #[test]
    fn a_click_selects_a_process_and_a_second_one_opens_it() {
        let mut app = clickable(TabId::Procs);
        click(&mut app, "p3 ");
        assert_eq!(app.proc_sel, 2);
        assert!(app.proc_show_detail);
        assert!(app.proc_open.is_empty());
        click(&mut app, "p3 ");
        assert_eq!(app.proc_sel, 2);
        assert!(!app.proc_show_detail || !app.proc_open.is_empty());
        mouse(&mut app, MouseEventKind::ScrollUp, 5, 20);
        assert_eq!(app.proc_sel, 0);
    }

    #[test]
    fn a_click_on_a_graph_shows_that_moment() {
        for tab in [TabId::Cpu, TabId::Memory, TabId::Net, TabId::Timeline] {
            let mut app = clickable(tab);
            let (area, _) = *app
                .hits
                .all()
                .iter()
                .find(|(_, h)| matches!(h, Hit::Graph(_)))
                .unwrap_or_else(|| panic!("no graph on {tab:?}"));
            let left = MouseEventKind::Down(MouseButton::Left);
            // The newest sample is in the last column.
            mouse(&mut app, left, area.right() - 8, area.y);
            assert_eq!(app.scrub_offset, 14, "{tab:?}");
            // Where nothing has been recorded there is nothing to show.
            mouse(&mut app, left, area.x, area.y);
            assert_eq!(app.scrub_offset, 14, "{tab:?}");
            click(&mut app, "End back to newest");
            assert_eq!(app.scrub_offset, 0, "{tab:?}");
        }
    }

    /// The scalar series outlast the snapshots, so the graph a click lands on
    /// can be longer than the session.
    #[test]
    fn a_click_is_read_against_the_graph_it_landed_on() {
        let mut app = App::new(TabId::Cpu, SyswatchConfig::default());
        for i in 0..(SESSION_CAP as u64 + 100) {
            app.ingest(at(i));
        }
        show(&app);
        let hits = app.hits.all();
        let (area, _) = hits
            .iter()
            .find(|(_, h)| matches!(h, Hit::Graph(_)))
            .unwrap();
        let left = MouseEventKind::Down(MouseButton::Left);
        mouse(&mut app, left, area.right() - 11, area.y);
        assert_eq!(app.scrub_offset, 20);
    }

    #[test]
    fn a_click_selects_a_setting_and_a_second_one_changes_it() {
        let mut app = clickable(TabId::Overview);
        app.open_settings();
        click(&mut app, "Graph fade");
        assert_eq!(app.settings_cursor, crate::ui::settings::cursor::GRAPH_FADE);
        assert!(!app.user_config.graph_fade);
        click(&mut app, "Graph fade");
        assert!(app.user_config.graph_fade);
        // The tab bar is still on screen, and out of reach.
        click(&mut app, "2 CPU");
        assert_eq!(app.active, TabId::Overview);
    }

    #[test]
    fn enter_changes_a_choice_and_edits_a_number() {
        let mut app = clickable(TabId::Overview);
        let press = |app: &mut App, code| {
            app.handle_key(KeyEvent::from(code));
        };
        app.open_settings();
        app.settings_cursor = crate::ui::settings::cursor::MOUSE;
        press(&mut app, KeyCode::Enter);
        assert!(!app.user_config.mouse && !app.settings_editing);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(app.settings_editing);
        for _ in 0..4 {
            press(&mut app, KeyCode::Backspace);
        }
        for c in "x9".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.settings_status, Some(Err(_))));
        for c in "00".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.user_config.tick_ms, 900);
        assert!(!app.settings_editing);
    }

    #[test]
    fn a_click_puts_the_help_away_and_does_not_reach_behind_it() {
        let mut app = clickable(TabId::Overview);
        app.help_active = true;
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 20, 1);
        assert!(!app.help_active);
        assert_eq!(app.active, TabId::Overview);
    }

    #[test]
    fn the_help_scrolls_to_its_last_line_and_back() {
        let mut app = clickable(TabId::Overview);
        let snap = app.snap.clone().unwrap();
        let shown = |app: &App| {
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            term.draw(|f| draw(f, app, &snap)).unwrap();
            let buf = term.backend().buffer().clone();
            buf.content().iter().map(|c| c.symbol()).collect::<String>()
        };
        app.help_active = true;
        assert!(shown(&app).contains("Switch tab"));
        assert!(!shown(&app).contains("Settings popup"));
        app.handle_key(KeyEvent::from(KeyCode::End));
        assert!(shown(&app).contains("Settings popup"));
        // One step up from the end is felt at once.
        let end = app.help_scroll.get();
        app.handle_key(KeyEvent::from(KeyCode::Up));
        shown(&app);
        assert_eq!(app.help_scroll.get(), end - 1);
        // It opens at the top the next time.
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        app.help_active = true;
        assert!(shown(&app).contains("Switch tab"));
    }

    #[test]
    fn a_click_ends_typing_a_filter_and_keeps_it() {
        let mut app = clickable(TabId::Procs);
        app.handle_key(KeyEvent::from(KeyCode::Char('/')));
        app.handle_key(KeyEvent::from(KeyCode::Char('p')));
        click(&mut app, "2 CPU");
        assert_eq!(app.active, TabId::Cpu);
        assert!(!app.filter_input);
        assert_eq!(app.filter_active.as_deref(), Some("p"));
    }
}
