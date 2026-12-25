use anyhow::Result;
use clap::{Parser, Subcommand};

mod app;
mod atomic_file;
mod collect;
mod config;
mod display_path;
mod insights;
mod owner_only;
mod programs;
mod recording;
mod report;
mod snapshot;
mod tabs;
mod ui;

use config::SyswatchConfig;

/// Non-interactive reports: no TUI, no raw mode, one result to stdout
/// and exit. `insights` and `why` sample the live host briefly first
/// (see `report::sample_window`) since the heuristics need a short
/// window of history, not just one instant.
#[derive(Subcommand, Debug)]
enum Command {
    /// Print one live sample and exit.
    Snapshot {
        /// Print machine-readable JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Sample the live host, then print whatever insight cards fired
    /// -- the same heuristics and thresholds the TUI's Insights tab
    /// uses. Blocks for the sampling window before printing anything.
    Insights {
        /// Print machine-readable JSON instead of text.
        #[arg(long)]
        json: bool,
        /// How long to sample before reporting. A number plus a unit
        /// (s/m/h/d), e.g. "30s", "2m". The leak detector needs at
        /// least ~2 minutes of window to ever fire; shorter windows
        /// still catch the rest.
        #[arg(long, value_parser = recording::parse_retention, default_value = "30s")]
        since: std::time::Duration,
    },
    /// Compare two points in time: two recordings (last snapshot of
    /// each), or the first and last snapshot of one.
    Diff {
        /// A .swr recording.
        a: std::path::PathBuf,
        /// A second recording, to compare its last snapshot against
        /// `a`'s. Omit to compare `a`'s own first and last snapshot
        /// instead.
        b: Option<std::path::PathBuf>,
        /// Print machine-readable JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Sample the live host, then print a plain-English diagnosis --
    /// the same cards as `insights`, as prose meant to be read or
    /// pasted into a ticket, not parsed.
    Why {
        #[arg(long, value_parser = recording::parse_retention, default_value = "30s")]
        since: std::time::Duration,
    },
}

#[derive(Parser, Debug)]
#[command(
    name = "syswatch",
    version,
    about = "Single-host system diagnostics TUI"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Fast-loop tick in milliseconds. Overrides the saved config when supplied.
    #[arg(long)]
    tick: Option<u64>,

    /// Start on a specific tab (overview, cpu, memory, disks, fs, procs, gpu, power, services, net, timeline, insights).
    /// Overrides the saved config.default_tab when supplied.
    #[arg(long)]
    tab: Option<String>,

    /// Start in the Lite view: one 80×24 screen answering "why is this
    /// machine hot, slow, or loud?" with six keys. Toggle with `L` at any
    /// time — it is never selected automatically by terminal size.
    #[arg(long)]
    lite: bool,

    /// Start in the Dense view: every subsystem on one 130×44 screen, six
    /// boxes and zero chrome rows. Cycle views with `V` at any time — like
    /// Lite it is never selected automatically by terminal size.
    #[arg(long)]
    dense: bool,

    /// Replay a previously-recorded session (.swr file, written by
    /// pressing `R` during a live run). No live collection happens —
    /// arrow keys / Home / End scrub through the recorded ticks.
    #[arg(long, value_name = "PATH", conflicts_with = "record")]
    replay: Option<std::path::PathBuf>,

    /// Record continuously in the background, no TUI: sample on --tick
    /// (or the saved config's tick), write into rotating chunk files
    /// under the data directory, and prune chunks older than --keep as
    /// new ones start. --max-size also limits the space they take. Runs until interrupted (Ctrl-C, SIGTERM or
    /// SIGHUP), which flushes the current chunk before exiting. Requires
    /// --keep. Chunks hold every visible process's full command line,
    /// including any password passed as an argument, and only your user can
    /// read them.
    #[arg(long, requires = "keep")]
    record: bool,

    /// How much history an unattended --record run retains on disk.
    /// A number plus a unit: seconds/minutes/hours/days, e.g. "24h",
    /// "7d", "90m". Meaningless without --record.
    #[arg(long, value_name = "DURATION", value_parser = recording::parse_retention, requires = "record")]
    keep: Option<std::time::Duration>,

    /// Most disk space an unattended --record run uses for its chunks.
    /// A number plus an optional unit in powers of 1024: K, M, G or T,
    /// e.g. "500M", "2G"; no unit means bytes. Over the limit, the
    /// oldest chunks go first, even ones --keep would still retain. The
    /// chunk being written is never removed; it is closed early at half
    /// the limit so the total stays within it. Default: no size limit.
    #[arg(long, value_name = "SIZE", value_parser = recording::parse_size, requires = "record")]
    max_size: Option<u64>,
}

/// Restore Unix's traditional "die silently" SIGPIPE behavior. Rust's
/// runtime sets it to `SIG_IGN` by default, turning a write to a
/// closed pipe into a recoverable `Err` -- fine for code that checks
/// every write, wrong for the plain `println!` calls throughout
/// `report.rs`. Piping `syswatch snapshot --json` into `head` or an
/// early-exiting `jq` would otherwise print a broken-pipe panic and
/// backtrace instead of exiting quietly, which is what every other
/// Unix command line tool does in that situation.
#[cfg(unix)]
fn reset_sigpipe() {
    // SAFETY: SIG_DFL is a valid static disposition constant; this
    // only changes how the process reacts to SIGPIPE, nothing else.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

/// Which of `sigs` this process inherited as ignored.
///
/// `nohup` starts a command with SIGHUP ignored so it outlives the
/// terminal, and the docs suggest running `--record` that way. ctrlc's
/// handler replaces whatever disposition was there, so `--record` reads
/// these first and puts the ignores back with [`ignore_signals`] after
/// installing it. Otherwise closing the terminal would stop a `nohup`
/// recording.
#[cfg(unix)]
fn ignored_signals(sigs: &[libc::c_int]) -> Vec<libc::c_int> {
    sigs.iter()
        .copied()
        .filter(|&sig| {
            // SAFETY: with a null new action, sigaction only writes the
            // current disposition into `old`, which is a valid,
            // zero-initialised `sigaction`.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(sig, std::ptr::null(), &mut old) == 0
                    && old.sa_sigaction == libc::SIG_IGN
            }
        })
        .collect()
}

#[cfg(unix)]
fn ignore_signals(sigs: &[libc::c_int]) {
    for &sig in sigs {
        // SAFETY: SIG_IGN is a valid static disposition constant; this
        // only changes how the process reacts to `sig`.
        unsafe {
            libc::signal(sig, libc::SIG_IGN);
        }
    }
}

fn main() -> Result<()> {
    reset_sigpipe();
    let cli = Cli::parse();
    let mut cfg = SyswatchConfig::load();
    let on_disk = cfg.clone();

    // CLI --tick overrides config for this run only — it's mutated on the
    // in-memory copy so the running app reads it consistently. Saved
    // config on disk stays untouched until the user presses S in settings.
    if let Some(t) = cli.tick {
        cfg.tick_ms = t;
        cfg.validate();
    }

    // Non-interactive subcommands short-circuit before any TUI, theme
    // or tab setup -- none of that applies to a one-shot report.
    if let Some(command) = cli.command {
        return match command {
            Command::Snapshot { json } => report::run_snapshot(json),
            Command::Insights { json, since } => report::run_insights(json, since, cfg.tick_ms),
            Command::Diff { a, b, json } => report::run_diff(&a, b.as_deref(), json),
            Command::Why { since } => report::run_why(since, cfg.tick_ms),
        };
    }

    // --record is a headless mode: no TUI, no theme, no tab -- dispatch
    // to it before any of that setup runs. `requires = "keep"` on the
    // clap arg means `cli.keep` is always Some here.
    if cli.record {
        let keep = cli.keep.expect("clap requires --keep with --record");
        let ring_dir = recording::ring_dir()
            .ok_or_else(|| anyhow::anyhow!("could not determine the data directory"))?;
        let tick = std::time::Duration::from_millis(
            cfg.tick_ms.clamp(config::MIN_TICK_MS, config::MAX_TICK_MS),
        );

        // One handler for SIGINT, SIGTERM and SIGHUP (ctrlc's `termination`
        // feature) asks the loop to stop, so the current block is flushed.
        // An ignore inherited for SIGTERM or SIGHUP stays in place. SIGINT
        // keeps the behaviour it always had, where the handler wins.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            #[cfg(unix)]
            let inherited = ignored_signals(&[libc::SIGTERM, libc::SIGHUP]);
            let stop = std::sync::Arc::clone(&stop);
            ctrlc::set_handler(move || {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            })
            .map_err(|e| anyhow::anyhow!("could not install the stop-signal handler: {e}"))?;
            #[cfg(unix)]
            ignore_signals(&inherited);
        }

        let size_note = cli
            .max_size
            .map(|max| format!(", at most {max} bytes"))
            .unwrap_or_default();
        eprintln!(
            "syswatch: recording to {} (keeping {:?}{size_note}, Ctrl-C to stop)",
            display_path::display_path(&ring_dir),
            keep
        );
        return recording::run_ring(
            &ring_dir,
            keep,
            cli.max_size,
            recording::RING_CHUNK_DURATION,
            tick,
            &stop,
        );
    }

    // Apply theme before any rendering so the first frame uses it.
    ui::theme::set_by_name(&cfg.theme);

    // CLI --tab wins; otherwise fall back to the persisted default.
    // A replay
    // opens on Timeline instead, which is what a recording is looked at for.
    let start_tab = match (cli.tab, &cli.replay) {
        (Some(tab), _) => Some(tab),
        (None, Some(_)) => None,
        (None, None) => Some(cfg.default_tab.clone()),
    };

    // Replay mode: a cheap pre-count sizes History's rings, then the
    // run loop streams the recording in tick by tick via
    // `RecordingReader` -- never a `Vec<Snapshot>` materializing the
    // whole file here just to hand it off. Default-tab override goes
    // to Timeline since that's where scrubbing lives.
    let replay = if let Some(path) = cli.replay {
        let shown = display_path::display_path(&path);
        let total = recording::count(&path)
            .map_err(|e| anyhow::anyhow!("could not read recording {}: {}", shown, e))?;
        if total == 0 {
            return Err(anyhow::anyhow!("recording {} contains no snapshots", shown));
        }
        eprintln!("syswatch: replaying {} snapshots from {}", total, shown);
        Some(app::ReplaySource { path, total })
    } else {
        None
    };

    app::run(app::Options {
        start_tab,
        config: cfg,
        saved_config: on_disk,
        replay,
        lite: cli.lite,
        dense: cli.dense,
    })
}
