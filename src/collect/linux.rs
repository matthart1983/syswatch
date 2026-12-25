//! Small `/proc` and `/sys` readers sysinfo has no equivalent for.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

use super::model::ProcTick;

/// Shared memory and tmpfs, from `/proc/meminfo`.
pub fn shmem_bytes() -> Option<u64> {
    parse_shmem(&fs::read_to_string("/proc/meminfo").ok()?)
}

fn parse_shmem(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find_map(|l| l.strip_prefix("Shmem:"))?;
    let kb: u64 = line.split_whitespace().next()?.parse().ok()?;
    kb.checked_mul(1024)
}

// ── disk busy time ──────────────────────────────────────────────────────

/// How busy the disks themselves are.
///
/// PSI counts tasks that wait on io, and io includes things no disk is
/// involved in. The kernel also counts, per disk, the milliseconds it had a
/// request in flight, which settles whether the disk is the one holding
/// things up.
#[derive(Default)]
pub struct DiskBusy {
    last: Option<(Instant, HashMap<String, u64>)>,
}

impl DiskBusy {
    pub fn sample(&mut self) -> Option<f32> {
        let now = Instant::now();
        let cur = read_io_ticks(Path::new("/sys/block"));
        let prev = self.last.replace((now, cur));
        let (then, before) = prev?;
        let (_, cur) = self.last.as_ref()?;
        busiest_pct(
            &before,
            cur,
            now.duration_since(then).as_secs_f64() * 1000.0,
        )
    }
}

/// Milliseconds busy per physical disk. Virtual block devices (loop, zram,
/// device-mapper, md) have no `device` link and sit on top of physical ones.
fn read_io_ticks(root: &Path) -> HashMap<String, u64> {
    let Ok(entries) = fs::read_dir(root) else {
        return HashMap::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().join("device").exists())
        .filter_map(|e| {
            let stat = fs::read_to_string(e.path().join("stat")).ok()?;
            let ticks = stat.split_whitespace().nth(9)?.parse().ok()?;
            Some((e.file_name().to_string_lossy().into_owned(), ticks))
        })
        .collect()
}

fn busiest_pct(
    before: &HashMap<String, u64>,
    now: &HashMap<String, u64>,
    elapsed_ms: f64,
) -> Option<f32> {
    if elapsed_ms <= 0.0 {
        return None;
    }
    now.iter()
        .filter_map(|(disk, ticks)| Some(ticks.saturating_sub(*before.get(disk)?)))
        .max()
        .map(|ms| (ms as f64 / elapsed_ms * 100.0).min(100.0) as f32)
}

// ── ended children and services ─────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Times {
    ppid: u32,
    /// Clock ticks used by the process itself, and by children it has waited
    /// for (theirs included).
    own: u64,
    children: u64,
}

/// Per-process facts that need the previous scan or are worth caching.
#[derive(Default)]
pub struct ProcLinks {
    times: HashMap<u32, Times>,
    /// The service of each pid, once read twice: a process joins its cgroup
    /// just after it is forked, and stays.
    services: HashMap<u32, (Option<String>, u8)>,
}

impl ProcLinks {
    /// Fill `ended_children_cpu_pct` and `service` for one process scan, `dt`
    /// seconds after the previous one.
    pub fn fill(&mut self, procs: &mut [ProcTick], dt: f64) {
        // SAFETY: sysconf only reads a system constant.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let hz = if hz > 0 { hz as f64 } else { 100.0 };

        let mut now = HashMap::with_capacity(procs.len());
        for p in procs.iter() {
            if let Some(t) = fs::read_to_string(format!("/proc/{}/stat", p.pid))
                .ok()
                .as_deref()
                .and_then(parse_times)
            {
                now.insert(p.pid, t);
            }
        }
        let unseen = unseen_child_ticks(&self.times, &now);
        for p in procs.iter_mut() {
            p.ended_children_cpu_pct = unseen
                .get(&p.pid)
                .map(|ticks| (*ticks as f64 / hz / dt.max(0.001) * 100.0) as f32);
        }
        self.times = now;

        let mut services = HashMap::with_capacity(procs.len());
        for p in procs.iter_mut() {
            let known = self.services.remove(&p.pid);
            let entry = match known {
                Some(e) if e.1 >= 2 => e,
                other => {
                    let cgroup = fs::read_to_string(format!("/proc/{}/cgroup", p.pid)).ok();
                    let reads = other.map_or(1, |e| e.1 + 1);
                    (cgroup.as_deref().and_then(parse_service), reads)
                }
            };
            p.service.clone_from(&entry.0);
            services.insert(p.pid, entry);
        }
        self.services = services;
    }
}

/// The command name is in parentheses and may contain spaces and
/// parentheses of its own, so fields are counted from the last one.
fn parse_times(stat: &str) -> Option<Times> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().take(15).collect();
    let n = |i: usize| f.get(i)?.parse::<u64>().ok();
    Some(Times {
        ppid: f.get(1)?.parse().ok()?,
        own: n(11)? + n(12)?,
        // Signed in the kernel's format, though never negative in practice.
        children: n(13)? + n(14)?,
    })
}

/// CPU each process inherited from children that ended since the last scan,
/// less what those children had already been seen using.
///
/// A process hands its total, its own children's included, to its parent
/// when the parent waits for it. What had been seen of it was shown on its
/// own row at the time, so only the rest is unaccounted for.
fn unseen_child_ticks(
    before: &HashMap<u32, Times>,
    now: &HashMap<u32, Times>,
) -> HashMap<u32, u64> {
    let mut gone_children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, t) in before {
        if !now.contains_key(pid) {
            gone_children.entry(t.ppid).or_default().push(*pid);
        }
    }
    let seen_of_gone = |parent: u32| {
        let mut total = 0u64;
        let mut todo = vec![parent];
        let mut steps = 0usize;
        while let Some(p) = todo.pop() {
            // Parent links can't loop, but this reads other processes' data.
            steps += 1;
            if steps > before.len() + 1 {
                break;
            }
            for child in gone_children.get(&p).into_iter().flatten() {
                if let Some(t) = before.get(child) {
                    total = total.saturating_add(t.own).saturating_add(t.children);
                    todo.push(*child);
                }
            }
        }
        total
    };
    now.iter()
        .filter_map(|(pid, t)| {
            let was = before.get(pid)?;
            let gained = t.children.saturating_sub(was.children);
            if gained == 0 {
                return None;
            }
            let unseen = gained.saturating_sub(seen_of_gone(*pid));
            (unseen > 0).then_some((*pid, unseen))
        })
        .collect()
}

/// The system service in a `/proc/PID/cgroup`, as `systemctl` names it.
fn parse_service(cgroup: &str) -> Option<String> {
    cgroup.lines().find_map(|line| {
        let path = line.splitn(3, ':').nth(2)?;
        path.strip_prefix("/system.slice/")?
            .split('/')
            .find(|part| part.ends_with(".service"))
            .map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_shmem_from_meminfo() {
        let text =
            "MemTotal:       65126680 kB\nShmem:            123456 kB\nShmemHugePages: 0 kB\n";
        assert_eq!(parse_shmem(text), Some(123456 * 1024));
        assert_eq!(parse_shmem("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn the_busiest_disk_counts_and_new_disks_do_not() {
        let m = |v: &[(&str, u64)]| v.iter().map(|(k, n)| (k.to_string(), *n)).collect();
        let before = m(&[("nvme0n1", 100), ("sda", 100)]);
        let now = m(&[("nvme0n1", 150), ("sda", 900), ("sdb", 99_999)]);
        assert_eq!(busiest_pct(&before, &now, 1000.0), Some(80.0));
        assert_eq!(busiest_pct(&m(&[]), &now, 1000.0), None);
    }

    #[test]
    fn virtual_block_devices_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let stat = "1 2 3 4 5 6 7 8 0 1234 11 0 0 0 0";
        for (name, physical) in [("sda", true), ("zram0", false)] {
            let d = dir.path().join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("stat"), stat).unwrap();
            if physical {
                fs::create_dir(d.join("device")).unwrap();
            }
        }
        let got = read_io_ticks(dir.path());
        assert_eq!(got, HashMap::from([("sda".to_string(), 1234)]));
    }

    #[test]
    fn times_survive_a_name_with_parentheses() {
        let stat = "42 (a) b (c)) S 7 42 42 0 -1 4194560 1 2 3 4 10 20 300 400 20 0 1 0 5";
        assert_eq!(
            parse_times(stat),
            Some(Times {
                ppid: 7,
                own: 30,
                children: 700
            })
        );
        assert_eq!(parse_times("garbage"), None);
    }

    fn t(ppid: u32, own: u64, children: u64) -> Times {
        Times {
            ppid,
            own,
            children,
        }
    }

    #[test]
    fn a_child_nobody_saw_is_charged_in_full() {
        let before = HashMap::from([(1, t(0, 5, 100))]);
        let now = HashMap::from([(1, t(0, 6, 400))]);
        assert_eq!(unseen_child_ticks(&before, &now), HashMap::from([(1, 300)]));
    }

    #[test]
    fn what_was_seen_of_an_ended_child_is_not_charged_again() {
        // cargo (1) had rustc (2) with cc (3) below it; both were seen, then
        // ended, and cargo inherited their whole 90 + 30 + 20 unseen.
        let before = HashMap::from([(1, t(0, 5, 0)), (2, t(1, 90, 0)), (3, t(2, 30, 0))]);
        let now = HashMap::from([(1, t(0, 5, 140))]);
        assert_eq!(unseen_child_ticks(&before, &now), HashMap::from([(1, 20)]));
    }

    #[test]
    fn a_new_process_is_not_charged_for_its_past() {
        let now = HashMap::from([(9, t(1, 5, 5000))]);
        assert!(unseen_child_ticks(&HashMap::new(), &now).is_empty());
    }

    #[test]
    fn finds_the_system_service() {
        assert_eq!(
            parse_service("0::/system.slice/rsyslog.service\n").as_deref(),
            Some("rsyslog.service")
        );
        assert_eq!(
            parse_service("0::/system.slice/system-getty.slice/getty@tty1.service\n").as_deref(),
            Some("getty@tty1.service")
        );
        assert_eq!(
            parse_service("0::/user.slice/user-1000.slice/user@1000.service/app.slice/x.scope\n"),
            None
        );
    }
}
