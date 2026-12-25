<p align="center">
  <h1 align="center">SysWatch</h1>
  <p align="center">
    <strong>System diagnostics in your terminal.</strong>
  </p>
  <p align="center">
    <a href="https://crates.io/crates/syswatch"><img src="https://img.shields.io/crates/v/syswatch.svg" alt="crates.io"></a>
    <a href="https://github.com/matthart1983/syswatch/releases"><img src="https://img.shields.io/github/v/release/matthart1983/syswatch" alt="Release"></a>
    <a href="https://repology.org/project/syswatch/versions"><img src="https://repology.org/badge/tiny-repos/syswatch.svg" alt="Packaging status"></a>
    <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux-blue" alt="Platform">
    <img src="https://img.shields.io/badge/license-MIT-green" alt="License">
  </p>
  <p align="center">
    <a href="https://trendshift.io/repositories/41275?utm_source=trendshift-badge&amp;utm_medium=badge&amp;utm_campaign=badge-trendshift-41275" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/trendshift/repositories/41275/daily?language=Rust" alt="matthart1983%2Fsyswatch | Trendshift" width="250" height="55"/></a>
  </p>
</p>

<p align="center">
  <img src="demo-dense.gif" alt="SysWatch Dense: CPU, memory, network, per-core activity, disk throughput and processes on one screen" width="900">
</p>

<p align="center">
  <em>Live system activity in <code>syswatch --dense</code>.</em>
</p>

Monitor CPU, memory, disks, processes, GPU, power and network activity on macOS and Linux. Scrub recent history, record sessions, and investigate spikes with heuristic anomaly cards. SysWatch is read-only and runs without sudo; available measurements depend on your platform and permissions.

## Install

```bash
brew install syswatch                 # macOS / Linux
nix-shell -p syswatch                 # NixOS / Nix
paru -S syswatch                      # Arch (AUR)
cargo install syswatch                # build from source with Rust
```

[Prebuilt binaries](https://github.com/matthart1983/syswatch/releases/latest)
are available for macOS and Linux (x86_64 and aarch64), with static Linux builds
and an armv5te build for older NAS hardware.
[Build from source](docs/REFERENCE.md#build-from-source).

## Run

```bash
syswatch                       # eleven tabs, default 1 Hz refresh
syswatch --lite                # one 80×24 screen
syswatch --dense               # all main subsystems, designed for 130×44
syswatch --tab procs           # start on Processes
```

`1`–`9`, `0` and `-` switch tabs, and so does a click. `V` cycles views, `?` shows help, `q` quits.
`←` / `→` step back through recent history in every view, `[` / `]` jump between
incidents, and `End` returns to live. While you look back, every number shows
that moment and a marker shows it on every history graph.

[Every keybinding](docs/REFERENCE.md#keys) · [Full-view demo](demo.gif)

## The tabs

| Key | Tab | Shows |
|---|---|---|
| 1 | Overview | Every subsystem, the busiest programs and current findings |
| 2 | CPU | CPU usage, load and per-core activity |
| 3 | Memory | Memory use, what holds it, and history per program |
| 4 | Disks | Read and write activity, volumes, and the programs using the disk |
| 5 | Procs | Programs and their processes, sorting and filtering |
| 6 | GPU | Utilisation, memory and programs using it, where available |
| 7 | Power | Temperature, power, fans and battery, where available |
| 8 | Services | systemd or launchd services, with CPU and memory on Linux |
| 9 | Net | Network traffic |
| 0 | Timeline | All history on one time axis, incidents, and what changed |
| - | Insights | What was found at this moment, and what was checked and not raised |

## Views

| View | Size | For |
|---|---|---|
| Full | Tabbed | Exploring individual subsystems |
| Lite (`--lite`) | 80×24 | SSH sessions and small terminals |
| Dense (`--dense`) | Designed for 130×44 | CPU, memory, network, cores, disk and processes together |

In Dense, `1`–`6` zoom a panel and `Esc` restores the grid.
[View details](docs/REFERENCE.md#dense-view) · [Lite demo](demo-lite.gif)

## Record and report

Press `R` to record an interactive session or `S` to save a snapshot.

```bash
syswatch --record --keep 24h          # foreground recording without a TUI
syswatch --replay session.swr         # replay a recording
syswatch snapshot --json             # one live sample
syswatch why                         # sample for 30s, explain detected anomalies
syswatch diff before.swr after.swr   # compare recordings
```

Live scrubbing holds 240 samples (four minutes at the default refresh rate).
Record longer sessions to disk. Headless recording rotates files and prunes old
chunks according to `--keep`; it runs until stopped.
[Recording and report details](docs/REFERENCE.md#whats-distinctive).

## Docs

| | |
|---|---|
| [Reference](docs/REFERENCE.md) | Controls, views, recording and reports |
| [Platform support](docs/REFERENCE.md#scope) | Sensors, permissions, NVIDIA support and ZFS |
| [Architecture](docs/REFERENCE.md#architecture) | Collectors, history, rendering and refresh model |
| [Security](SECURITY.md) | Security policy |

## Related

[NetWatch](https://github.com/matthart1983/netwatch) covers network diagnostics;
[DiskWatch](https://github.com/matthart1983/diskwatch) covers disk activity.
They share the terminal layout and palette.

## Thanks

Community packagers maintain the Nix and Arch packages.
[Repology](https://repology.org/project/syswatch/versions) tracks package versions.
File packaging issues with the packagers and
[SysWatch bugs here](https://github.com/matthart1983/syswatch/issues).

## License

MIT
