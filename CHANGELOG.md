# Changelog

Notable changes to syswatch, in the form of
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html), so before 1.0 a
minor release can break things.

Add a note under `[Unreleased]` with each change. `scripts/release.sh` turns
that section into the release's, and the release workflow refuses a tag
without one and publishes it as the GitHub release notes.

The sections for 0.1.0 to 0.14.4 were written in November 2026 from the
release commits and GitHub's release notes, so they are short. Numbers in
brackets are issues and pull requests.

## [Unreleased]

## [0.15.0] - 2026-12-25

### Added

- A vertical marker on every history graph shows the sample you are looking
  at, in the live history and in `--replay`, in every tab and in Lite and
  Dense (#67).
- Looking back works everywhere: `←` `→` `Home` `End` move every number, table,
  graph and finding to the same moment. The moment stays put while new samples
  arrive, for up to 480 samples, and the header shows its time and age.
- Incidents. A finding that lasts is one incident with a start and a duration.
  `[` and `]` jump between them, and the Timeline lists them and compares the
  programs at that moment with those before it started.
- Mouse support. Click a tab or an Overview box to open it, a row to select it
  and again to open it, an incident to go to it, and a history graph to look
  at that moment. The wheel moves the selection. Terminals then need Shift
  held to select text; `mouse = false` in the config or the settings popup
  turns it off.
- A line under the tabs, and in Lite and Dense, says what is going on.
- Rules for a busy CPU, a hot machine and a sudden rise in used memory. When no
  process holds the new memory, as with files written to a tmpfs, it says so.
- Procs folds processes into programs and has a CPU history per row. `Enter`
  opens a program, `G` goes back to one row per process. CPU used by processes
  too short-lived to be listed gets its own row instead of going missing.
- Processes, CPU% and memory per service on Linux.
- Memory, Disks and GPU list the programs using them, with their history.
- Recordings also store shared memory, disk busy time, shared GPU memory and
  each process's service. Older versions can still read them.

### Changed

- Graphs give each sample a single column of dots, in every view, so they show
  twice the history in the same width. This `dots` style is now the default;
  `g` or `graph_style = "bars"` gives one character per sample.
- The help scrolls when it does not fit the terminal.
- The settings popup explains the selected setting, says whether the settings
  are saved, and works with the mouse. `Enter` changes a choice, and errors no
  longer look like confirmations.
- The live session keeps 240 samples to look back through, up from 120.
- The session uses much less memory with many processes: samples share the
  record of a process that has not changed.
- The Filesystems tab is now part of Disks, and `--tab fs` opens Disks. The
  tabs after it move up one key, so there is no gap: Procs `5`, GPU `6`, Power
  `7`, Services `8`, Net `9`, Timeline `0`, Insights `-`. Mounts of one volume share a row.
- `--replay` opens on the Timeline unless `--tab` says otherwise.
- Services sorts by memory by default and hides units that are not needed now;
  `a` shows all.
- Lite shows one row per program.
- Rule titles and severities changed, which affects scripts that match the
  text of `syswatch insights` and `why`. One process filling one core of many
  is no longer critical, and an io stall is not blamed on a disk that is idle.

### Fixed

- Looking back during a live session drifted forward by one sample per tick,
  and graphs, the Overview tiles and Insights kept showing the newest data.
- Per-process GPU use and memory on Linux were counted once per open file
  descriptor instead of once per client.
- Integrated GPUs that borrow system memory were reported as nearly out of
  graphics memory.
- The Timeline cut off the newest samples.
- Graph fade under the `terminal` theme drew guide lines and no fade. It now
  dims the older half of each graph and draws no guide lines.

## [0.14.8] - 2026-12-23

### Fixed

- Process CPU% on Linux was several times too high: about 3 times at the
  default 1 s tick, more at faster ticks, up to the cap of 100% per CPU.
  Processes refresh every 3 s, but their CPU time was divided by the length of
  one tick. macOS was not affected.

### Changed

- `serde_json` 1.0.154 → 1.0.157, which fixes RUSTSEC-2026-0649, 0650 and 0659
  (#70). `serde`, `chrono` and `ctrlc` are updated too.
- `pin-project-lite` 0.2.17 → 0.2.19. The older version was withdrawn from
  crates.io.

## [0.14.7] - 2026-12-06

### Security

- Reading a recording is now bounded. `--replay` and `diff` refuse a file
  whose block, tick or list sizes exceed fixed limits, with an error naming
  the limit, where earlier versions could use gigabytes of memory, stop
  responding or crash on a small malformed file. A recording that decodes
  to more than 2 GiB (512 MiB on 32-bit) is refused. That is about 4.5
  hours at a 1 s tick on a 200-process desktop, and less at a faster tick
  or on a busier host.
- A recording with an out-of-range timestamp, a non-finite number or a
  control character in a process's state column no longer crashes the
  viewer or reaches the terminal.
- `diff` and `--replay` replace control characters in the file names they
  print.
- The config and recordings are read only from regular files. A FIFO or a
  device at either path is refused at once and no longer hangs startup. An
  unreadable config now prints a one-line warning and syswatch starts with
  the defaults.
- Output from `ss`, `systemctl` and the macOS helpers is kept when it
  contains bytes that are not UTF-8. One such byte in a process name used
  to empty the Procs tab's connection columns. Process names with spaces,
  quotes or `pid=` in them are attributed to the right process. Helpers run
  with `LC_ALL=C`, and under root they are looked up on a fixed `PATH`.
- Recordings store at most 4 KiB of each command line. The live view and
  `S` snapshots still show all of it.
- `--record` prunes only its own `chunk-*.swr` files. Other entries in the
  ring are left alone, and one that cannot be removed is logged and no
  longer stops the recorder.

### Added

- `--record --max-size <SIZE>` limits the ring's disk use, for example
  `--max-size 500M`. The oldest chunks go first. Without it only `--keep`
  applies, as before.
- Linux Apple Silicon GPU support (linux-aurora): utilization is derived from the
  cumulative `busy_ns` counter in `agx_stats`, power from `power_mw`,
  qualified renderer/tiler percentages are used directly where the firmware
  reports them, and `gpu_memory` supplies resident user and kernel GPU
  memory. Kernels without those files show a hint instead of an invented
  reading. Apple's display controller, a DRM card that is not a GPU, is no
  longer listed as "Unknown Unknown".

### Fixed

- The terminal is restored after a panic, an error, SIGTERM, SIGINT,
  SIGHUP or a closed terminal. Earlier versions could leave it in raw mode
  on the alternate screen.
- When the collector thread stops, the header shows `STALLED` in place of
  `LIVE`, and syswatch exits with status 1 and the reason. Earlier versions
  kept showing the last sample as live.
- A second `syswatch --record` on the same ring exits with a message. Two
  recorders used to prune each other's chunks.
- Linux battery time remaining is read from `time_to_empty_now` /
  `time_to_full_now` (with `_avg` and energy ÷ power fallbacks) instead of
  staying on "calculating…" forever. When no trustworthy estimate exists,
  the line shows `—`.
- Battery power draw shows the magnitude of `power_now`, so discharging
  MacBooks no longer display a negative wattage.
- The Linux Power tab lists labelled fans that report 0 RPM instead of
  saying no fans were found. Apple Silicon's `macsmc_hwmon` keeps both
  channels visible while the fans are stopped at idle. Unlabelled 0 RPM
  channels, the empty headers on desktop boards, stay hidden, and a
  `fan*_target` of 0 no longer renders as a 0 RPM target.
- Linux power draw comes from hwmon's "Total System Power" reading when a
  chip exposes it (Apple SMC), falling back to the battery estimate. Only
  the hwmon reading is labelled whole-system power. A Linux host with
  neither no longer shows the macOS `powermetrics` hint.

## [0.14.6] - 2026-11-29

### Fixed

- `syswatch snapshot` takes two samples a second apart, so CPU usage and
  disk and network rates are no longer reported as 0. It now takes about a
  second longer. (#49)
- Linux disk read and write totals and rates count each disk once.
  Partitions were added on top of their disk, which about doubled them, and
  `md`, `bcache`, `drbd` and ZFS volumes were added on top of the devices
  under them. `zram` no longer counts as disk I/O. Comes with netwatch-sdk
  0.4.2. (#52)
- `--record` no longer starts with a tick whose disk and network rates are
  0. It samples once without recording, and records from a second later.

### Dependencies

- ratatui 0.30 and crossterm 0.29. This replaces an `lru` version with a
  low-severity soundness advisory.

### Release process

- The release workflow's crates.io step writes its log under `$RUNNER_TEMP`.
  A log file in the checkout made `cargo publish` refuse a dirty tree, which
  stopped 0.14.5's first publish.

## [0.14.5] - 2026-11-03

### Security

- Recordings from `R` and `--record`, `S` snapshots and the config are now
  created readable only by your user, with files at 0600 and directories at
  0700. Recordings and snapshots contain every visible process's full
  command line, and earlier versions created them under your umask, which
  usually let other users read them. syswatch narrows its `sessions`, `ring`
  and `snapshots` directories to 0700 the next time it writes to each one.
  To protect files an earlier version wrote right away, run
  `chmod -R go= ~/.local/share/syswatch` on Linux or
  `chmod -R go= ~/Library/Application\ Support/syswatch` on macOS,
  and check any copies you keep elsewhere.
- `S` always creates a new snapshot file and never opens an existing entry
  at the same name. The config is saved through a temporary file and a
  rename.
- Startup no longer reads other processes' environment variables. A full
  sysinfo refresh at startup read `/proc/<pid>/environ` for every readable
  process and kept the values in memory, though syswatch never showed them.
- zstd's decoders for pre-1.0 formats are no longer built into syswatch. No
  version of syswatch wrote those formats.

### Changed

- The minimum supported Rust is now 1.89. `Cargo.toml` declares it, and CI
  builds on it.
- Updated dependencies, which clears the published advisories against
  anyhow, tokio, zstd, zstd-safe and zstd-sys. Removed tokio, which nothing
  used.
- The published crate leaves out the demo GIFs. It is 259 KB, down from
  6.1 MB.

### Fixed

- The Homebrew tap formula's test expected `syswatch --help` to exit 1. It
  exits 0.
- Dense no longer crashes in a terminal 3 to 8 rows tall, or on a key press
  in one, which used to leave the terminal in raw mode (#39).
- `--record` now flushes its current chunk and exits cleanly on SIGTERM
  (`systemctl stop`) and SIGHUP, not only on Ctrl-C, and still ignores
  SIGHUP under `nohup` (#41).

### Release process

- A release now stops before it builds anything unless its tag matches
  `Cargo.toml`, this file has a section for it, the commit is on `main`, and
  CI's Linux, macOS, release-guard, cargo-deny and MSRV jobs passed on that
  commit. Windows CI still runs, but doesn't hold a release.
- `scripts/release.sh X.Y.Z "summary"` makes the release commit and its tag.
- A failed release can run again against the same tag:
  `gh workflow run release.yml --ref main -f tag=vX.Y.Z`. A version that is
  already on crates.io counts as published.
- A tag with a hyphen, such as `v0.15.0-rc.1`, makes a GitHub pre-release.
  It never goes to crates.io and never becomes the latest release. Only the
  newest release updates the Homebrew tap.
- Releases carry `SHA256SUMS`, and take their notes from this file.
- Workflows are read-only by default, with every action pinned to a commit.
  CI adds cargo-deny, an MSRV build and nextest, and Dependabot opens grouped
  updates weekly. The Nix build has its own workflow and a `flake.lock`.

## [0.14.4] - 2026-10-17

### Fixed

- Power: the battery shows on Macs whose `ioreg` output has tree-drawing
  prefixes (#37, by fucx).

## [0.14.3] - 2026-10-10

### Fixed

- Procs: the CPU HIST column no longer pushes the columns after it out of
  line as a process's history fills (#36).

## [0.14.2] - 2026-09-14

### Added

- A static `syswatch-linux-armv5te-static` asset for ARMv5TE boxes such as the
  Iomega ix2-dl, built with `cross` (#34, by baracudaz).

## [0.14.1] - 2026-09-12

### Fixed

- Insights in the live TUI report the real elapsed window (#33).

## [0.14.0] - 2026-09-12

### Added

- Reports without the TUI: `syswatch snapshot`, `insights`, `why` and `diff`
  (#30).
- Insights: a CPU baseline per machine, and a correlation card when two or
  more cards name the same process (#31).

## [0.13.0] - 2026-09-12

### Added

- Unattended recording with `--record --keep` (#29).

### Changed

- Replay streams from disk rather than loading the whole recording (#29).

## [0.12.0] - 2026-09-11

### Changed

- Recording format v3, about 110 times smaller. Version 1 and 2 recordings
  are refused with an error (#28).

### Fixed

- Insights report real elapsed time (#27).

## [0.11.0] - 2026-09-10

### Changed

- Idle CPU at 1 Hz fell from 12.9% of a core to about 4%. Collection runs on
  its own thread, the screen redraws only when something changed, and
  subprocesses have time limits, so a hung one can't freeze the UI (#26).

## [0.10.0] - 2026-08-22

### Fixed

- Linux: ZFS ARC counts as available memory, not used (#24, by ldmosquera).

## [0.9.0] - 2026-08-15

### Added

- The Dense view, six boxes on one screen, cycled with `V` (#25).

## [0.8.0] - 2026-08-11

### Added

- The Lite view, `--lite` or `L`: one 80x24 screen for one machine. Older
  recordings still replay.

## [0.7.7] - 2026-07-26

### Added

- A `terminal` theme that uses the terminal's own palette (#23). The
  btop-style fade is off under it.

### Fixed

- Nix: the version comes from `Cargo.toml`, and `target/` stays out of the
  source (#22).

## [0.7.6] - 2026-07-26

### Security

- Process names, mount paths, and device and service names are scrubbed of
  terminal escape sequences before they reach the screen, snapshots or
  recordings (#21).

### Fixed

- The filter works on Memory and Services, not just Procs (#20).

## [0.7.5] - 2026-07-19

### Fixed

- The footer shows `f` beside `/` as the filter key.

## [0.7.4] - 2026-07-19

### Fixed

- Procs: `f` also opens the filter, for keyboard layouts where `/` needs AltGr
  (#19).

## [0.7.3] - 2026-06-14

### Fixed

- GPU: live AMD telemetry on hosts with more than one GPU (#15).
- Insights: no disk-full card for read-only mounts (#9).
- Procs and Memory: column alignment, swap, the detail toggle, update rate
  and CPU history (#10, #11, #12, #13, #14).

## [0.7.2] - 2026-06-10

### Changed

- Per-process readouts mark estimates with `~`. `%MEM` replaces raw RSS, and
  the Memory tab breaks memory down into PSS, private, shared and swap on
  Linux and phys_footprint on macOS. macOS per-process network rates are
  measured.
- Recording format v2. Older recordings are refused with an error.

### Added

- Linux PSI stall readouts, real thread counts, per-process read and write
  rates, and insights for PSI stalls, private-memory leaks and energy use.

## [0.7.1] - 2026-06-03

### Fixed

- Linux: CPU temperature on AMD Ryzen, from the `k10temp` hwmon driver.
- Apple Silicon: the GPU VRAM graph is no longer blank (#7).

## [0.7.0] - 2026-05-31

### Added

- GPU utilization and VRAM graphs over time (#6).

### Fixed

- macOS: the network collector no longer forks a process storm, which cuts
  CPU use by about 35% (#5).

## [0.6.1] - 2026-05-24

### Fixed

- Platform sampling no longer blocks the TUI (#2, by chenqianhe).

## [0.6.0] - 2026-05-24

### Added

- An optional btop-style fade for charts and tables, in Settings.

## [0.5.0] - 2026-05-10

### Added

- Session recording to `.swr` files with `R`, and replay.

## [0.4.3] - 2026-05-10

### Added

- Procs sorts by GPU and by network rate.

## [0.4.2] - 2026-05-09

### Added

- Per-process GPU use on Linux, and a last-submitter hint on macOS.

## [0.4.1] - 2026-05-09

### Added

- Per-process network bandwidth on the Procs tab.

## [0.4.0] - 2026-05-09

### Added

- A help dialog on `?`, a filter on Procs, and a snapshot of the screen's
  data saved as JSON.

## [0.3.1] - 2026-05-06

### Added

- macOS: more Power tab detail from IOReport and SMC.

## [0.3.0] - 2026-05-06

### Added

- A settings popup. Theme, graph style, default tab and tick interval are
  saved to `~/.config/syswatch/config.toml`.

## [0.2.2] - 2026-05-05

### Added

- macOS: GPU temperature and power per rail, from IOReport and SMC.

## [0.2.1] - 2026-05-05

### Added

- More AMD GPU detail from sysfs, and NVIDIA support through NVML behind the
  `gpu-nvidia` feature.

## [0.2.0] - 2026-05-05

### Added

- btop-style charts and themes.

### Fixed

- Contrast in the light theme.

## [0.1.1] - 2026-05-02

### Added

- Live GPU utilization on Apple Silicon from `ioreg`, without sudo.

## [0.1.0] - 2026-05-02

### Added

- First release: twelve tabs (Overview, CPU, Memory, Disks, Filesystems,
  Procs, GPU, Power, Services, Network, Timeline and Insights).
