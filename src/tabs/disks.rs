//! The disk's traffic, how full its volumes are, and who is using it.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::Color,
    Frame,
};

use crate::app::{App, Snapshot};
use crate::collect::DiskUsageTick;
use crate::ui::{
    kit::{self, left, right, Track},
    palette as p,
    widgets::{human_bytes, human_rate},
};

pub fn draw(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let volumes = volumes(&snap.disks);
    let vol_h = (volumes.len() as u16 + 3).min(area.height / 2);
    let prog_h = if area.height >= 24 {
        area.height / 3
    } else {
        0
    };
    let [io, vol, prog] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(vol_h),
        Constraint::Length(prog_h),
    ])
    .areas(area);
    draw_io(f, io, app, snap);
    draw_volumes(f, vol, &volumes);
    if prog_h > 0 {
        draw_programs(f, prog, app);
    }
}

/// Read and write on one scale: a copy and a restore are the same total and
/// opposite shapes.
fn draw_io(f: &mut Frame, area: Rect, app: &App, snap: &Snapshot) {
    let io = &snap.disk_io;
    let mut note = Vec::new();
    if let Some(b) = io.busy_pct {
        note.push(format!("busy {b:.0}%"));
    }
    if let Some(psi) = &snap.pressure {
        note.push(format!("programs wait for io {:.0}%", psi.io_some));
    }
    note.push(format!(
        "{} read, {} written since boot",
        human_bytes(io.read_bytes_total),
        human_bytes(io.write_bytes_total)
    ));
    let inner = kit::boxed(f, area, "disk traffic", &note.join("   "));
    let graph = kit::track_graph(inner);
    let len = app.history.io_read.len();
    let win = app.window(len, graph.width);
    let peak = |v: Vec<f64>| win.slice(&v).iter().copied().fold(0.0, f64::max);
    let top = crate::ui::dense::nice_ceil(
        peak(app.history.io_read.to_vec())
            .max(peak(app.history.io_write.to_vec()))
            .max(10_240.0) as u64,
    ) as f64;
    let scaled = |r: &crate::collect::Ring<f64>| r.iter().map(|v| (v / top) as f32).collect();
    let h = inner.height.saturating_sub(1);
    let tracks = [
        Track {
            name: "read",
            value: human_rate(io.read_rate),
            sub: String::new(),
            top: kit::short_bytes(top as u64),
            series: scaled(&app.history.io_read),
            color: p::status_good(),
        },
        Track {
            name: "write",
            value: human_rate(io.write_rate),
            sub: String::new(),
            top: kit::short_bytes(top as u64),
            series: scaled(&app.history.io_write),
            color: p::brand(),
        },
    ];
    let mut y = inner.y;
    for (t, height) in tracks.iter().zip([h.div_ceil(2), h / 2]) {
        kit::track(f, app, Rect { y, height, ..inner }, t);
        y += height;
    }
    if y < inner.bottom() {
        kit::clock_axis(
            f,
            app,
            Rect {
                y,
                height: 1,
                ..graph
            },
            &win,
            len,
        );
    }
}

/// One filesystem and everywhere it is mounted.
struct Volume<'a> {
    mounts: Vec<&'a str>,
    d: &'a DiskUsageTick,
}

/// Filesystems on real devices, fullest first. A device mounted in several
/// places (btrfs subvolumes, APFS) is one volume with one amount of free
/// space, not several.
fn volumes(disks: &[DiskUsageTick]) -> Vec<Volume<'_>> {
    const REAL: [&str; 7] = ["apfs", "ext4", "xfs", "btrfs", "zfs", "ntfs", "hfs"];
    let mut out: Vec<Volume> = Vec::new();
    for d in disks {
        let real =
            d.device.starts_with("/dev/") || REAL.iter().any(|t| d.fs_type.eq_ignore_ascii_case(t));
        if d.device.is_empty() || d.total_bytes == 0 || !real {
            continue;
        }
        match out
            .iter_mut()
            .find(|v| v.d.device == d.device && v.d.total_bytes == d.total_bytes)
        {
            Some(v) if v.mounts.contains(&d.mount_point.as_str()) => {}
            Some(v) => v.mounts.push(&d.mount_point),
            None => out.push(Volume {
                mounts: vec![&d.mount_point],
                d,
            }),
        }
    }
    out.sort_by(|a, b| b.d.usage_pct.total_cmp(&a.d.usage_pct));
    out
}

fn draw_volumes(f: &mut Frame, area: Rect, volumes: &[Volume]) {
    let inner = kit::boxed(f, area, "volumes", &format!("{}", volumes.len()));
    let end = inner.right();
    if volumes.is_empty() {
        kit::put(f, inner.x, inner.y, end, "no volumes found", kit::muted());
        return;
    }
    if inner.height == 0 {
        return;
    }
    let wide = inner.width >= 110;
    let mut cols = vec![left("MOUNTED AT", if wide { 32 } else { 22 })];
    if wide {
        cols.extend([left("DEVICE", 20), left("TYPE", 6)]);
    }
    cols.extend([right("FULL", 5), right("FREE", 9), right("SIZE", 9)]);
    let bar_x = kit::head(f, inner.x, inner.y, end, &cols);
    let fit = inner.height as usize - 1;
    for (i, v) in volumes.iter().take(fit).enumerate() {
        let y = inner.y + 1 + i as u16;
        // What doesn't fit is counted, never dropped silently.
        if i + 1 == fit && volumes.len() > fit {
            let more = format!("and {} more", volumes.len() - i);
            kit::put(f, inner.x, y, end, &more, kit::muted());
            break;
        }
        // Full by design, so not in a warning colour (issue #9).
        let color = if v.d.read_only {
            p::text_muted()
        } else {
            bar_color(v.d.usage_pct)
        };
        let mut cells = vec![(v.mounts.join("  "), kit::plain())];
        if wide {
            cells.extend([
                (v.d.device.clone(), kit::muted()),
                (v.d.fs_type.clone(), kit::muted()),
            ]);
        }
        cells.extend([
            (format!("{:.0}%", v.d.usage_pct), kit::plain().fg(color)),
            (human_bytes(v.d.available_bytes), kit::plain()),
            (human_bytes(v.d.total_bytes), kit::muted()),
        ]);
        kit::row(f, inner.x, y, end, &cols, &cells);
        let bar = Rect::new(bar_x, y, end.saturating_sub(bar_x), 1);
        kit::meter(f, bar, v.d.usage_pct / 100.0, color);
    }
}

/// Programs that moved data over the shown part of the session, most first.
fn draw_programs(f: &mut Frame, area: Rect, app: &App) {
    let inner = kit::boxed(
        f,
        area,
        "programs using the disk",
        "most over the session first",
    );
    let end = inner.right();
    let cols = [left("PROGRAM", 24), right("NOW", 11), right("MOVED", 9)];
    let sx = kit::head(f, inner.x, inner.y, end, &cols);
    kit::put(f, sx, inner.y, end, "HISTORY", kit::muted());
    let spark_w = end.saturating_sub(sx);
    let win = app.session_window(spark_w);
    let series = app.history.proc_series(
        &win,
        |t| Some(t.name.as_str()),
        |t| (t.io_read_rate + t.io_write_rate) as f32,
    );
    // Seconds each sample stands for, to turn rates into an amount.
    let len = app.history.session.len();
    let time = |i: usize| app.history.times.nth_back(len - 1 - i).copied();
    let step = match (
        win.end - win.start,
        time(win.start),
        time(win.end.max(1) - 1),
    ) {
        (n, Some(a), Some(b)) if n > 1 => {
            b.duration_since(a).unwrap_or_default().as_secs_f32() / (n - 1) as f32
        }
        _ => 1.0,
    };
    let moved = |v: &[f32]| v.iter().filter(|v| !v.is_nan()).sum::<f32>() * step;
    let mut rows: Vec<(&str, f32)> = series
        .iter()
        .map(|(name, v)| (*name, moved(v)))
        .filter(|(_, m)| *m >= 1024.0)
        .collect();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(b.0)));
    if rows.is_empty() {
        kit::put(f, inner.x, inner.y + 1, end, "none so far", kit::muted());
        return;
    }
    rows.truncate(inner.height.saturating_sub(1) as usize);
    let top = kit::top_of(rows.iter().filter_map(|(n, _)| series.get(n)), 1.0);
    let at = win
        .cursor
        .map_or((win.end - win.start).saturating_sub(1), |c| {
            c.sample - win.start
        });
    for (i, (name, total)) in rows.iter().enumerate() {
        let y = inner.y + 1 + i as u16;
        let now = series[name].get(at).copied().filter(|v| !v.is_nan());
        let v = [
            (name.to_string(), kit::plain()),
            (kit::rate_or_blank(now.unwrap_or(0.0) as f64), kit::plain()),
            (human_bytes(*total as u64), kit::plain()),
        ];
        kit::row(f, inner.x, y, end, &cols, &v);
        let area = Rect::new(sx, y, spark_w, 1);
        kit::spark(f, app, area, series.get(name), &win, top, p::brand());
    }
}

fn bar_color(used_pct: f32) -> Color {
    if used_pct >= 90.0 {
        p::status_error()
    } else if used_pct >= 70.0 {
        p::status_warn()
    } else {
        p::status_good()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(mount: &str, device: &str, pct: f32) -> DiskUsageTick {
        DiskUsageTick {
            mount_point: mount.into(),
            device: device.into(),
            fs_type: "btrfs".into(),
            total_bytes: 1000,
            usage_pct: pct,
            ..Default::default()
        }
    }

    #[test]
    fn a_filesystem_mounted_twice_is_one_volume() {
        let disks = [
            disk("/", "/dev/nvme0n1p3", 30.0),
            disk("/home", "/dev/nvme0n1p3", 30.0),
            disk("/boot", "/dev/nvme0n1p2", 32.0),
        ];
        let v = volumes(&disks);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].mounts, vec!["/boot"], "fullest first");
        assert_eq!(v[1].mounts, vec!["/", "/home"]);
    }

    #[test]
    fn mounts_without_a_device_are_left_out() {
        let mut tmp = disk("/tmp", "tmpfs", 50.0);
        tmp.fs_type = "tmpfs".into();
        assert!(volumes(&[tmp]).is_empty());
    }

    #[test]
    fn bar_color_thresholds() {
        assert_eq!(bar_color(0.0), p::status_good());
        assert_eq!(bar_color(69.9), p::status_good());
        assert_eq!(bar_color(70.0), p::status_warn());
        assert_eq!(bar_color(89.9), p::status_warn());
        assert_eq!(bar_color(90.0), p::status_error());
        assert_eq!(bar_color(100.0), p::status_error());
    }
}
