//! Session recording (.swr files).
//!
//! When the user presses `R`, syswatch starts appending each tick's
//! `Snapshot` to a binary file under the local data dir. Pressing `R`
//! again (or quitting) flushes and closes. The file is then replayable
//! via `syswatch --replay path/to/session.swr`.
//!
//! ## Format (v3)
//!
//! A 6-byte header (`b"SWR\0" + u16 version`) followed by a sequence of
//! zstd-compressed blocks, each `u32 length` (LE) + `length` bytes of
//! compressed data. Decompressed, a block is itself a sequence of
//! length-prefixed postcard-encoded [`EncodedTick`] records — the same
//! `u32 len + bytes` framing v1/v2 used directly on the file, just one
//! level deeper now. [`Recorder`] buffers [`BLOCK_TICKS`] ticks before
//! compressing and flushing a block; [`Drop`] flushes whatever's
//! buffered so quitting mid-block doesn't lose it.
//!
//! `EncodedTick` is `Snapshot` with two changes that were most of a
//! v2 recording's size on a typical box:
//!
//! - **Process identity is recorded once per pid, not once per tick.**
//!   A process's name, command line, user, parent pid and start time
//!   don't change after it starts, so v2 spent most of its bytes
//!   resending three strings (name/cmd/user) for every one of a few
//!   hundred processes, every tick, for the life of the recording.
//!   [`ProcIdentity`] carries those fields and is only emitted the
//!   first time a pid is seen, or again if its identity changes — pid
//!   reuse means "have we seen this pid" isn't the right test, so the
//!   comparison is on the identity itself (`start_time` in particular
//!   is effectively unique per process instance). Everything that
//!   actually changes tick to tick ([`ProcVolatile`]) is still sent
//!   every tick, in the snapshot's original order, so decode rebuilds
//!   `Snapshot::procs` exactly as captured.
//! - **An unchanged services list isn't resent.** `ServicesCollector`
//!   already caches its subprocess output for several seconds, so
//!   consecutive ticks routinely carry byte-identical `services`
//!   vectors. `EncodedTick::services` is `None` when it matches the
//!   previous tick's, `Some(_)` otherwise (including the first tick).
//!
//! No periodic keyframe is needed for either scheme: replay is a
//! sequential decode from byte 0, never a random seek into the middle
//! of the file, so there's nothing to reset a keyframe *for*. The
//! existing truncated/corrupt-tail tolerance carries over unchanged —
//! [`RecordingReader`] is a plain iterator that stops (rather than
//! erroring) at the first bad record or block, so a recording cut off
//! by a crash mid-tick still replays everything before that point.
//!
//! v1 and v2 files are rejected with a clear error, same as v2
//! rejected v1 — postcard isn't self-describing and the encoding
//! changed shape, so there's no way to read the old bytes as the new
//! format.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::collect::model::{
    CpuTick, DiskIoTick, DiskUsageTick, GpuTick, HostInfo, InterfaceTick, MemTick, PowerTick,
    PressureTick, ProcTick, ServiceTick,
};
use crate::collect::Snapshot;

/// Magic bytes at the start of every .swr file. ASCII so `file(1)`
/// can identify them later if we add a magic database entry.
pub const MAGIC: &[u8; 4] = b"SWR\0";
/// Bumped on incompatible format changes. postcard isn't
/// self-describing, so any change to the on-disk shape is incompatible
/// both ways — replay refuses any version other than its own with a
/// clear error rather than silently returning zero (or garbage)
/// snapshots. v3: process-table identity/volatile split + services
/// dedup + zstd block compression (see module docs).
pub const FORMAT_VERSION: u16 = 3;

/// Ticks buffered per compressed block. Small enough that `R` then a
/// quick `R` to stop doesn't lose much to an unflushed partial block;
/// large enough that zstd has a useful amount of cross-tick redundancy
/// to work with (mostly repeated zeros and small numbers in
/// `ProcVolatile` for the long tail of near-idle processes).
const BLOCK_TICKS: usize = 60;
const ZSTD_LEVEL: i32 = 3;

/// Longest command line a recording stores, in bytes, marker included.
/// A recorder keeps every identity it has written in memory for the
/// life of the file, and a command line can run to megabytes, so
/// without a cap both the file and the recorder grow with whatever
/// argv the busiest process happens to carry. Applies to every
/// recording, `R` sessions as well as `--record` chunks: they share
/// this writer, and no view shows more than a screen's width of it.
/// The live display reads the collector's snapshot, not this copy.
const MAX_STORED_CMD_BYTES: usize = 4096;
/// Ends a stored command line that was cut at the cap.
const CMD_TRUNCATION_MARKER: &str = "…";

/// `cmd` as a recording stores it: whole when it fits in
/// [`MAX_STORED_CMD_BYTES`], otherwise cut on a char boundary with
/// [`CMD_TRUNCATION_MARKER`] appended, the result still within the cap.
fn stored_cmd(cmd: &str) -> String {
    if cmd.len() <= MAX_STORED_CMD_BYTES {
        return cmd.to_owned();
    }
    let mut end = MAX_STORED_CMD_BYTES - CMD_TRUNCATION_MARKER.len();
    while !cmd.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + CMD_TRUNCATION_MARKER.len());
    out.push_str(&cmd[..end]);
    out.push_str(CMD_TRUNCATION_MARKER);
    out
}

/// Local data dir for session files.
pub fn dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("syswatch").join("sessions"))
}

/// Build a fresh, filesystem-safe session path with a wall-clock stamp.
pub fn fresh_path() -> Option<PathBuf> {
    let dir = dir()?;
    let ts: DateTime<Local> = std::time::SystemTime::now().into();
    Some(dir.join(format!("session-{}.swr", ts.format("%Y-%m-%dT%H-%M-%S"))))
}

// ── On-disk shapes ──────────────────────────────────────────────────────

/// Fields that are genuinely constant for a process's lifetime — it
/// doesn't rename itself, change its command line, or get re-parented
/// after exec. Recorded once per pid (or again if the identity itself
/// changes, which is how pid reuse is detected: see `IdentityTracker`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ProcIdentity {
    pid: u32,
    ppid: u32,
    user: String,
    name: String,
    cmd: String,
    start_time: Option<SystemTime>,
}

impl ProcIdentity {
    fn from_proc(p: &ProcTick) -> Self {
        Self {
            pid: p.pid,
            ppid: p.ppid,
            user: p.user.clone(),
            name: p.name.clone(),
            cmd: stored_cmd(&p.cmd),
            start_time: p.start_time,
        }
    }
}

/// Everything about a process that can change tick to tick.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProcVolatile {
    pid: u32,
    cpu_pct: f32,
    mem_rss: u64,
    mem_virt: u64,
    threads: Option<u32>,
    state: char,
    io_read_rate: f64,
    io_write_rate: f64,
    net_rx_rate: Option<f64>,
    net_tx_rate: Option<f64>,
    gpu_pct: Option<f32>,
    gpu_mem_bytes: Option<u64>,
    mem_footprint: Option<u64>,
    mem_pss: Option<u64>,
    mem_private: Option<u64>,
    mem_shared: Option<u64>,
    mem_swap: Option<u64>,
    mem_peak: Option<u64>,
    power_w: Option<f32>,
}

impl ProcVolatile {
    fn from_proc(p: &ProcTick) -> Self {
        Self {
            pid: p.pid,
            cpu_pct: p.cpu_pct,
            mem_rss: p.mem_rss,
            mem_virt: p.mem_virt,
            threads: p.threads,
            state: p.state,
            io_read_rate: p.io_read_rate,
            io_write_rate: p.io_write_rate,
            net_rx_rate: p.net_rx_rate,
            net_tx_rate: p.net_tx_rate,
            gpu_pct: p.gpu_pct,
            gpu_mem_bytes: p.gpu_mem_bytes,
            mem_footprint: p.mem_footprint,
            mem_pss: p.mem_pss,
            mem_private: p.mem_private,
            mem_shared: p.mem_shared,
            mem_swap: p.mem_swap,
            mem_peak: p.mem_peak,
            power_w: p.power_w,
        }
    }

    /// Rebuild a full `ProcTick` by pairing this tick's volatile data
    /// with the identity carried (or previously recorded) for its pid.
    fn into_proc(self, identity: &ProcIdentity) -> ProcTick {
        ProcTick {
            pid: self.pid,
            ppid: identity.ppid,
            user: identity.user.clone(),
            name: identity.name.clone(),
            cmd: identity.cmd.clone(),
            cpu_pct: self.cpu_pct,
            mem_rss: self.mem_rss,
            mem_virt: self.mem_virt,
            threads: self.threads,
            state: self.state,
            start_time: identity.start_time,
            io_read_rate: self.io_read_rate,
            io_write_rate: self.io_write_rate,
            net_rx_rate: self.net_rx_rate,
            net_tx_rate: self.net_tx_rate,
            gpu_pct: self.gpu_pct,
            gpu_mem_bytes: self.gpu_mem_bytes,
            mem_footprint: self.mem_footprint,
            mem_pss: self.mem_pss,
            mem_private: self.mem_private,
            mem_shared: self.mem_shared,
            mem_swap: self.mem_swap,
            mem_peak: self.mem_peak,
            power_w: self.power_w,
        }
    }
}

/// One tick, as written to disk. Everything outside the process table
/// and services list is small and genuinely changes most ticks, so
/// it's kept as a direct copy of the matching `Snapshot` fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncodedTick {
    t: SystemTime,
    host: HostInfo,
    cpu: CpuTick,
    mem: MemTick,
    disks: Vec<DiskUsageTick>,
    disk_io: DiskIoTick,
    net: Vec<InterfaceTick>,
    gpus: Vec<GpuTick>,
    power: PowerTick,
    net_rates_estimated: bool,
    pressure: Option<PressureTick>,
    /// `None` when identical to the previous tick's services list.
    services: Option<Vec<ServiceTick>>,
    /// Identities not yet recorded (or whose identity changed — pid
    /// reuse) as of this tick.
    new_procs: Vec<ProcIdentity>,
    /// Every live pid's changing data this tick, in `Snapshot::procs`'
    /// original order.
    proc_volatile: Vec<ProcVolatile>,
}

/// Shared identity/services bookkeeping, mirrored on the encode and
/// decode side so each stays in sync with what the other actually
/// wrote/read rather than assuming a periodic reset.
#[derive(Default)]
struct IdentityTracker {
    known: HashMap<u32, ProcIdentity>,
    last_services: Option<Vec<ServiceTick>>,
}

impl IdentityTracker {
    fn encode(&mut self, snap: &Snapshot) -> EncodedTick {
        let mut new_procs = Vec::new();
        let mut proc_volatile = Vec::with_capacity(snap.procs.len());
        for p in &snap.procs {
            let identity = ProcIdentity::from_proc(p);
            let changed = self.known.get(&p.pid) != Some(&identity);
            if changed {
                self.known.insert(p.pid, identity.clone());
                new_procs.push(identity);
            }
            proc_volatile.push(ProcVolatile::from_proc(p));
        }

        let services = if self.last_services.as_ref() == Some(&snap.services) {
            None
        } else {
            self.last_services = Some(snap.services.clone());
            Some(snap.services.clone())
        };

        EncodedTick {
            t: snap.t,
            host: snap.host.clone(),
            cpu: snap.cpu.clone(),
            mem: snap.mem.clone(),
            disks: snap.disks.clone(),
            disk_io: snap.disk_io.clone(),
            net: snap.net.clone(),
            gpus: snap.gpus.clone(),
            power: snap.power.clone(),
            net_rates_estimated: snap.net_rates_estimated,
            pressure: snap.pressure,
            services,
            new_procs,
            proc_volatile,
        }
    }

    /// Rebuild a `Snapshot` from a decoded tick, or `None` if it
    /// references a pid whose identity was never recorded (or a
    /// services delta with no prior list to fall back on) — a
    /// malformed record this tracker didn't itself produce, treated
    /// like any other corruption: stop here, keep what decoded so far.
    fn decode(&mut self, tick: EncodedTick) -> Option<Snapshot> {
        for identity in tick.new_procs {
            self.known.insert(identity.pid, identity);
        }
        let services = match tick.services {
            Some(v) => {
                self.last_services = Some(v.clone());
                v
            }
            None => self.last_services.clone()?,
        };
        let mut procs = Vec::with_capacity(tick.proc_volatile.len());
        for volatile in tick.proc_volatile {
            let identity = self.known.get(&volatile.pid)?;
            procs.push(volatile.into_proc(identity));
        }
        Some(Snapshot {
            t: tick.t,
            host: tick.host,
            cpu: tick.cpu,
            mem: tick.mem,
            disks: tick.disks,
            disk_io: tick.disk_io,
            net: tick.net,
            procs,
            gpus: tick.gpus,
            power: tick.power,
            services,
            net_rates_estimated: tick.net_rates_estimated,
            pressure: tick.pressure,
        })
    }
}

fn write_header(w: &mut impl Write) -> Result<()> {
    w.write_all(MAGIC)?;
    w.write_all(&FORMAT_VERSION.to_le_bytes())?;
    Ok(())
}

fn read_header(r: &mut impl Read) -> Result<()> {
    let mut header = [0u8; 6];
    r.read_exact(&mut header)?;
    if &header[0..4] != MAGIC {
        return Err(anyhow!(
            "not a syswatch recording (magic mismatch: {:?})",
            &header[0..4]
        ));
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version > FORMAT_VERSION {
        return Err(anyhow!(
            "recording format v{} is newer than this binary (max v{})",
            version,
            FORMAT_VERSION
        ));
    }
    if version < FORMAT_VERSION {
        return Err(anyhow!(
            "recording format v{} predates this binary (needs v{}); \
             re-record with the current syswatch",
            version,
            FORMAT_VERSION
        ));
    }
    Ok(())
}

// ── Writer ───────────────────────────────────────────────────────────────

/// Open file recorder. Buffers up to [`BLOCK_TICKS`] ticks, then
/// zstd-compresses and flushes them as one block; [`Drop`] flushes
/// whatever's left so a partial block isn't lost when the user quits.
pub struct Recorder {
    path: PathBuf,
    writer: BufWriter<File>,
    tracker: IdentityTracker,
    /// Length-prefixed postcard records for the block being built.
    pending: Vec<u8>,
    pending_ticks: usize,
    /// Bytes handed to the file so far: the header plus every block.
    written: u64,
    /// Number of snapshots successfully appended (for the footer flash
    /// and "stop" status line).
    pub count: u64,
}

impl Recorder {
    /// Create a new recording at `path`, 0600, in a 0700 directory. A
    /// recording holds every process's full command line, so nobody else
    /// on the machine gets to read it.
    pub fn create(path: PathBuf) -> Result<Self> {
        if let Some(parent) = path.parent() {
            crate::owner_only::create_dir_all(parent)?;
        }
        let file = crate::owner_only::file_options()
            .create_new(true)
            .open(&path)?;
        let mut writer = BufWriter::new(file);
        write_header(&mut writer)?;
        let written = (MAGIC.len() + size_of::<u16>()) as u64;
        Ok(Self {
            path,
            writer,
            tracker: IdentityTracker::default(),
            pending: Vec::new(),
            pending_ticks: 0,
            written,
            count: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Size of the file so far, counting what is still in the write
    /// buffer. It grows a block at a time, not with every tick.
    fn bytes_written(&self) -> u64 {
        self.written
    }

    /// Encode + buffer one snapshot, flushing a compressed block once
    /// [`BLOCK_TICKS`] have accumulated. Errors here are non-fatal —
    /// caller decides whether to surface them or just stop recording.
    pub fn push(&mut self, snap: &Snapshot) -> Result<()> {
        let tick = self.tracker.encode(snap);
        let bytes =
            postcard::to_allocvec(&tick).map_err(|e| anyhow!("postcard encode failed: {}", e))?;
        let len = u32::try_from(bytes.len())
            .map_err(|_| anyhow!("encoded tick too large for u32 length prefix"))?;
        self.pending.extend_from_slice(&len.to_le_bytes());
        self.pending.extend_from_slice(&bytes);
        self.pending_ticks += 1;
        self.count += 1;

        if self.pending_ticks >= BLOCK_TICKS {
            self.flush_block()?;
        }
        Ok(())
    }

    fn flush_block(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let compressed = zstd::stream::encode_all(self.pending.as_slice(), ZSTD_LEVEL)
            .context("zstd block compression failed")?;
        let len = u32::try_from(compressed.len())
            .map_err(|_| anyhow!("compressed block too large for u32 length prefix"))?;
        self.writer.write_all(&len.to_le_bytes())?;
        self.writer.write_all(&compressed)?;
        self.written += 4 + u64::from(len);
        self.pending.clear();
        self.pending_ticks = 0;
        Ok(())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Best-effort — there's no good place to surface an error from
        // Drop, but losing the buffered tail (up to BLOCK_TICKS ticks)
        // at quit time is worse than logging via stderr (which would
        // corrupt the TUI).
        let _ = self.flush_block();
        let _ = self.writer.flush();
    }
}

// ── Reader ───────────────────────────────────────────────────────────────

/// Streaming reader over a .swr file. Decompresses and decodes one
/// block at a time rather than materializing the whole recording up
/// front — a caller that wants to process ticks as they arrive can use
/// this directly. [`read`] below collects it into a `Vec` for the one
/// caller (`--replay`) that needs random access for scrubbing today;
/// switching that to consume ticks incrementally is a natural
/// follow-up, not required by this format change.
///
/// Tolerant of a truncated or corrupt tail, same as v1/v2: iteration
/// just stops (`next()` returns `None`) at the first bad block or
/// record rather than erroring, so a recording cut off by a crash
/// still replays everything captured before that point.
pub struct RecordingReader {
    reader: BufReader<File>,
    tracker: IdentityTracker,
    pending: VecDeque<Snapshot>,
    done: bool,
}

impl RecordingReader {
    pub fn open(path: &Path) -> Result<Self> {
        let file = crate::owner_only::open_regular(path)?;
        let mut reader = BufReader::new(file);
        read_header(&mut reader)?;
        Ok(Self {
            reader,
            tracker: IdentityTracker::default(),
            pending: VecDeque::new(),
            done: false,
        })
    }

    /// Decompress and decode the next block, filling `pending`. Leaves
    /// `pending` empty and sets `done` on EOF, a truncated block, or a
    /// record that fails to decode — the tolerant-tail contract.
    fn fill(&mut self) {
        let mut block_len_buf = [0u8; 4];
        match self.reader.read_exact(&mut block_len_buf) {
            Ok(()) => {}
            Err(_) => {
                self.done = true;
                return;
            }
        }
        let block_len = u32::from_le_bytes(block_len_buf) as usize;
        let mut compressed = vec![0u8; block_len];
        if self.reader.read_exact(&mut compressed).is_err() {
            self.done = true;
            return;
        }
        let decompressed = match zstd::stream::decode_all(compressed.as_slice()) {
            Ok(d) => d,
            Err(_) => {
                self.done = true;
                return;
            }
        };

        let mut pos = 0usize;
        while pos + 4 <= decompressed.len() {
            let len = u32::from_le_bytes(decompressed[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            if pos + len > decompressed.len() {
                self.done = true;
                return;
            }
            let record = &decompressed[pos..pos + len];
            pos += len;
            match postcard::from_bytes::<EncodedTick>(record) {
                Ok(tick) => match self.tracker.decode(tick) {
                    Some(mut s) => {
                        // Scrub on read, not just on capture: a recording
                        // can be handed over by someone else, and may
                        // predate the scrubbing in `Collector::sample`
                        // (issue #21).
                        crate::collect::sanitize::scrub_snapshot(&mut s);
                        self.pending.push_back(s);
                    }
                    None => {
                        self.done = true;
                        return;
                    }
                },
                Err(_) => {
                    self.done = true;
                    return;
                }
            }
        }
    }
}

impl Iterator for RecordingReader {
    type Item = Snapshot;

    fn next(&mut self) -> Option<Snapshot> {
        if self.pending.is_empty() && !self.done {
            self.fill();
        }
        self.pending.pop_front()
    }
}

/// Read every snapshot in a .swr file. Tolerant of truncated tails
/// (returns what it could parse) so a recording cut off by a crash
/// is still useful.
///
/// Nothing in the binary calls this today -- `--replay` streams via
/// [`RecordingReader`] directly (see `app::run`) to avoid holding two
/// full copies of a recording in memory. Kept as the obvious "just
/// give me the Vec" convenience for a caller that doesn't care about
/// that, and for the tests in this module, which use it throughout as
/// the simplest way to assert on what got written.
#[allow(dead_code)]
pub fn read(path: &Path) -> Result<Vec<Snapshot>> {
    Ok(RecordingReader::open(path)?.collect())
}

/// Count the ticks in a .swr file without holding them all in memory
/// at once -- each decoded `Snapshot` is dropped as soon as it's
/// counted. Used to size `History`'s rings before streaming a replay
/// in via [`RecordingReader`] directly, so a caller never needs to
/// choose between "materialize the whole recording to know its length"
/// and "guess a size and risk evicting the head." Decodes the file
/// twice in total across both calls (this one, then the real replay
/// pass) -- real CPU cost, but decoding is fast and the file is small
/// (v3's whole point), so it's cheap next to holding two full copies
/// of a long recording in memory.
pub fn count(path: &Path) -> Result<usize> {
    Ok(RecordingReader::open(path)?.count())
}

// ── Unattended recording (`syswatch --record --keep`) ──────────────────

/// Directory for `--record`'s rotating chunk files. Separate from
/// [`dir`] (the interactive `R`-key recordings) so the two never
/// collide or get pruned into each other -- an unattended recording
/// and a manual one you're keeping on purpose are different things.
pub fn ring_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("syswatch").join("ring"))
}

/// How long each rotated chunk file covers before a new one starts.
/// Small enough that `--keep` prunes in reasonably fine steps (up to
/// one chunk's worth of slack past the requested window, not a whole
/// day of it); large enough that a week of retention is a few dozen
/// files, not thousands.
pub const RING_CHUNK_DURATION: Duration = Duration::from_secs(3600);

fn fresh_chunk_path(ring_dir: &Path, seq: u64) -> PathBuf {
    // The timestamp is for a human `ls`-ing the directory; `seq` is
    // what actually guarantees uniqueness. Two rotations landing in
    // the same wall-clock second can't happen at the real 1-hour
    // chunk_duration, but a short chunk_duration (tests; a future
    // `--chunk` override) or a clock that jumps backward would
    // otherwise collide on `Recorder::create`'s `create_new(true)`.
    let ts: DateTime<Local> = SystemTime::now().into();
    ring_dir.join(format!(
        "chunk-{}-{:06}.swr",
        ts.format("%Y-%m-%dT%H-%M-%S"),
        seq
    ))
}

/// Parse a retention duration like `"24h"`, `"7d"`, `"90m"`, `"3600s"`
/// -- a number followed by a single unit letter.
pub fn parse_retention(s: &str) -> Result<Duration> {
    let s = s.trim();
    if s.len() < 2 {
        return Err(anyhow!(
            "invalid duration '{s}' -- expected a number followed by s/m/h/d, e.g. '24h'"
        ));
    }
    let (num_str, unit) = s.split_at(s.len() - 1);
    let n: u64 = num_str.parse().map_err(|_| {
        anyhow!("invalid duration '{s}' -- expected a number followed by s/m/h/d, e.g. '24h'")
    })?;
    let secs = match unit {
        "s" => n,
        "m" => n.saturating_mul(60),
        "h" => n.saturating_mul(3600),
        "d" => n.saturating_mul(86400),
        other => {
            return Err(anyhow!(
                "invalid duration unit '{other}' in '{s}' -- expected s/m/h/d, e.g. '24h'"
            ))
        }
    };
    if secs == 0 {
        return Err(anyhow!("retention duration must be greater than zero"));
    }
    Ok(Duration::from_secs(secs))
}

/// Parse a size like `"500M"`, `"2G"`, `"64K"` or a plain byte count.
/// Units are powers of 1024 and case doesn't matter; `K`, `KB` and
/// `KiB` all mean the same.
pub fn parse_size(s: &str) -> Result<u64> {
    const EXPECTED: &str = "expected a number, optionally followed by K/M/G/T, e.g. '500M'";
    let t = s.trim();
    let digits = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(digits);
    let n: u64 = num
        .parse()
        .map_err(|_| anyhow!("invalid size '{s}' -- {EXPECTED}"))?;
    let unit = unit.trim_start().to_ascii_lowercase();
    let shift = match unit.as_str() {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 10,
        "m" | "mb" | "mib" => 20,
        "g" | "gb" | "gib" => 30,
        "t" | "tb" | "tib" => 40,
        _ => return Err(anyhow!("invalid size unit '{unit}' in '{s}' -- {EXPECTED}")),
    };
    let bytes = n
        .checked_mul(1 << shift)
        .ok_or_else(|| anyhow!("size '{s}' is too large"))?;
    if bytes == 0 {
        return Err(anyhow!("size must be greater than zero"));
    }
    Ok(bytes)
}

/// Whether `name` is one this recorder gives its chunks
/// ([`fresh_chunk_path`]): `chunk-*.swr`.
fn is_chunk_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|n| n.starts_with("chunk-") && n.ends_with(".swr"))
}

/// One of the recorder's chunk files, as [`list_chunks`] found it.
struct Chunk {
    path: PathBuf,
    mtime: SystemTime,
    len: u64,
}

/// The recorder's own chunk files in `ring_dir`, oldest first by
/// mtime. Only regular files named like a chunk count. The type comes
/// from `symlink_metadata`, so a link or a directory with a chunk's
/// name is left out, as is any other file someone keeps there.
fn list_chunks(ring_dir: &Path) -> std::io::Result<Vec<Chunk>> {
    let mut chunks = Vec::new();
    for entry in fs::read_dir(ring_dir)?.filter_map(|e| e.ok()) {
        if !is_chunk_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if let Ok(mtime) = meta.modified() {
            let len = meta.len();
            chunks.push(Chunk { path, mtime, len });
        }
    }
    chunks.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.path.cmp(&b.path)));
    Ok(chunks)
}

/// Remove chunk files in `ring_dir` that the limits no longer allow:
/// first those whose mtime is older than `keep`, then, if what is left
/// adds up to more than `max_size` bytes, the oldest of the rest until
/// it fits. A chunk's mtime is its last-written time -- roughly when
/// its newest data was captured, since nothing appends to a chunk
/// again once it's rotated out.
///
/// `current`, the chunk being written, is never removed, whatever its
/// age or size: a recorder that's been paused, a `--keep` shorter than
/// one chunk or a `--max-size` smaller than one can't prune away the
/// file in use. Its size still counts toward the total. Only what
/// [`list_chunks`] returns is considered.
///
/// A chunk that can't be removed, or a directory that can't be listed,
/// is reported on stderr and left for the next pass: a recorder meant
/// to run for days doesn't end over a file it couldn't delete. Returns
/// the number of files removed.
fn prune_chunks(ring_dir: &Path, keep: Duration, max_size: Option<u64>, current: &Path) -> usize {
    let chunks = match list_chunks(ring_dir) {
        Ok(chunks) => chunks,
        Err(e) => {
            eprintln!(
                "syswatch: could not list {} to prune it: {e}",
                ring_dir.display()
            );
            return 0;
        }
    };

    let cutoff = SystemTime::now()
        .checked_sub(keep)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut total: u64 = chunks.iter().map(|c| c.len).sum();
    let mut removed = 0;
    // Oldest first, so one pass serves both limits: by the time a chunk
    // is judged on size, everything older is already gone or stuck.
    for chunk in chunks.iter().filter(|c| c.path != current) {
        let expired = chunk.mtime < cutoff;
        let over = max_size.is_some_and(|max| total > max);
        if !expired && !over {
            continue;
        }
        match fs::remove_file(&chunk.path) {
            Ok(()) => {
                total -= chunk.len;
                removed += 1;
            }
            Err(e) => eprintln!(
                "syswatch: could not remove {} chunk {}: {e}",
                if expired { "expired" } else { "oldest" },
                chunk.path.display()
            ),
        }
    }
    removed
}

/// File in the ring that a running recorder holds a lock on.
const RING_LOCK_NAME: &str = ".lock";

/// Take the ring for this recorder, or fail if another one has it.
/// Two recorders on one ring would each prune the other's chunks,
/// the one being written included. The lock is an advisory one on
/// [`RING_LOCK_NAME`], released when the returned file is dropped or
/// the process ends, however it ends, so nothing stale is left to
/// clear. Where the lock file can't be opened or the filesystem has
/// no locks, recording goes ahead without one, as it always did.
fn lock_ring(ring_dir: &Path) -> Result<Option<File>> {
    let Ok(file) = crate::owner_only::file_options()
        .create(true)
        .open(ring_dir.join(RING_LOCK_NAME))
    else {
        return Ok(None);
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Err(anyhow!(
            "another syswatch --record is already recording to {}",
            ring_dir.display()
        )),
        Err(fs::TryLockError::Error(_)) => Ok(None),
    }
}

/// Run the unattended recorder: sample on `tick`, write into
/// rotating chunk files under `ring_dir` (a new one every
/// `chunk_duration`), and prune chunks older than `keep` each time a
/// new one starts. With a `max_size`, the ring is also pruned to that
/// many bytes each time the current chunk grows by a block, and a
/// chunk is closed early once it reaches half of it, so the limit
/// still holds when an hour of data alone would pass it. Runs until `stop` is set to `true` -- the real
/// entry point (`main.rs`) sets that from a SIGINT/SIGTERM/SIGHUP handler;
/// tests set it directly, no signal handling involved.
///
/// Flushes the current chunk on every exit path (the loop ending, or
/// an error partway through), since losing an unattended recording's
/// last few minutes to an ungraceful stop would defeat the point of
/// the feature.
pub fn run_ring(
    ring_dir: &Path,
    keep: Duration,
    max_size: Option<u64>,
    chunk_duration: Duration,
    tick: Duration,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    use std::sync::atomic::Ordering;

    crate::owner_only::create_dir_all(ring_dir).context("creating ring directory")?;
    let _lock = lock_ring(ring_dir)?;

    let mut collector = crate::collect::Collector::new(tick.as_millis() as u64);
    let mut current: Option<Recorder> = None;
    let mut chunk_started = Instant::now();
    let mut chunk_seq: u64 = 0;
    let mut recorded = false;
    // Size of the current chunk when the ring was last pruned, and
    // whether that size calls for starting a new one.
    let mut pruned_at: u64 = 0;
    let mut chunk_full = false;
    // Poll `stop` at a finer grain than `tick` so a request to stop is
    // noticed promptly even at a slow (e.g. 5s) sample rate, without
    // busy-waiting between samples.
    const STOP_POLL: Duration = Duration::from_millis(200);
    // Disk and network rates are deltas between two samples, so a fresh
    // collector's first sample reads 0 for them, and its CPU usage covers
    // only the moment since startup. Take one that isn't
    // recorded, and record from a second later.
    const WARM_UP: Duration = Duration::from_secs(1);
    collector.sample();
    let mut next_sample = Instant::now() + WARM_UP;

    let result = (|| -> Result<()> {
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            if now < next_sample {
                std::thread::sleep(STOP_POLL.min(next_sample - now));
                continue;
            }

            if current.is_none()
                || chunk_full
                || now.duration_since(chunk_started) >= chunk_duration
            {
                // Dropping the old recorder (if any) flushes its final
                // block before the new one is created.
                current = None;
                let rec = Recorder::create(fresh_chunk_path(ring_dir, chunk_seq))?;
                chunk_seq += 1;
                chunk_started = now;
                chunk_full = false;
                pruned_at = rec.bytes_written();
                prune_chunks(ring_dir, keep, max_size, rec.path());
                current = Some(rec);
            }

            if chunk_seq == 1 && !recorded {
                // The process list has its own refresh interval, which
                // the warm-up can fall inside.
                collector.refresh_processes_next_sample();
                recorded = true;
            }
            let snap = collector.sample();
            if let Some(rec) = current.as_mut() {
                // A single failed push (e.g. a transient disk error)
                // doesn't tear down an unattended recorder meant to
                // run for hours -- log it and keep sampling; the next
                // chunk rotation gets a fresh file and fresh chance.
                if let Err(e) = rec.push(&snap) {
                    eprintln!("syswatch: recording write failed: {e}");
                }
                // The file only grows when a block is written out, so
                // that is when the ring's total can pass the limit.
                if let Some(max) = max_size {
                    let written = rec.bytes_written();
                    if written != pruned_at {
                        pruned_at = written;
                        prune_chunks(ring_dir, keep, max_size, rec.path());
                        chunk_full = written >= max / 2;
                    }
                }
            }
            next_sample = now + tick;
        }
        Ok(())
    })();

    // Explicit drop (rather than relying on scope end) so the final
    // flush happens before `run_ring` returns, whether it's returning
    // Ok (stop was requested) or Err (a chunk-rotation failure).
    let last = current.take().map(|rec| rec.path().to_path_buf());
    // That flush wrote a last, partial block. Leave the ring within
    // its size limit at rest too.
    if let (Some(_), Some(last)) = (max_size, last) {
        prune_chunks(ring_dir, keep, max_size, &last);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::time::Duration;

    fn snap_at(secs: u64) -> Snapshot {
        Snapshot {
            t: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            ..Default::default()
        }
    }

    fn proc(pid: u32, name: &str, cpu: f32) -> ProcTick {
        ProcTick {
            pid,
            ppid: 1,
            user: "matt".into(),
            name: name.into(),
            cmd: format!("/usr/bin/{name}"),
            cpu_pct: cpu,
            start_time: Some(SystemTime::UNIX_EPOCH),
            ..Default::default()
        }
    }

    fn service(name: &str) -> ServiceTick {
        ServiceTick {
            name: name.into(),
            ..Default::default()
        }
    }

    // Linux and macOS, where the interface counters include loopback.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn run_ring_first_tick_reports_network_rates() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let ring = dir.path().to_path_buf();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let recorder = {
            let (ring, stop) = (ring.clone(), stop.clone());
            std::thread::spawn(move || {
                let hour = Duration::from_secs(3600);
                run_ring(&ring, hour, None, hour, Duration::from_millis(100), &stop)
            })
        };
        // Send loopback traffic until the first chunk appears, then a
        // little longer so its first tick is taken while traffic flows.
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = socket.local_addr().unwrap();
        let give_up = Instant::now() + Duration::from_secs(120);
        let mut seen: Option<Instant> = None;
        while seen.is_none_or(|at| at.elapsed() < Duration::from_secs(2)) {
            assert!(Instant::now() < give_up, "no chunk appeared");
            if seen.is_none() && !list_chunks(&ring).unwrap().is_empty() {
                seen = Some(Instant::now());
            }
            socket.send_to(&[0; 1024], to).unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::Relaxed);
        recorder.join().unwrap().unwrap();

        let chunk = list_chunks(&ring).unwrap().remove(0).path;
        let first = &read(&chunk).unwrap()[0];
        // A build sandbox, such as Nix's, can expose no interface
        // counters at all, which leaves no rate to check.
        if first.net.is_empty() {
            eprintln!("no network interfaces visible; skipping");
            return;
        }
        let rate: f64 = first.net.iter().map(|n| n.rx_rate + n.tx_rate).sum();
        assert!(rate > 0.0, "first tick's network rate was {rate}");
    }

    #[test]
    fn round_trip_three_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.swr");
        {
            let mut rec = Recorder::create(path.clone()).unwrap();
            rec.push(&snap_at(1)).unwrap();
            rec.push(&snap_at(2)).unwrap();
            rec.push(&snap_at(3)).unwrap();
            assert_eq!(rec.count, 3);
        }
        let read_back = read(&path).unwrap();
        assert_eq!(read_back.len(), 3);
        assert_eq!(
            read_back[0].t,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1)
        );
        assert_eq!(
            read_back[2].t,
            SystemTime::UNIX_EPOCH + Duration::from_secs(3)
        );
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn recording_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("syswatch").join("sessions");
        let path = sessions.join("session.swr");
        Recorder::create(path.clone()).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&sessions), 0o700);

        // Sessions an older syswatch left in a 0755 directory are hidden
        // once the next recording starts there.
        fs::set_permissions(&sessions, fs::Permissions::from_mode(0o755)).unwrap();
        Recorder::create(sessions.join("next.swr")).unwrap();
        assert_eq!(mode(&sessions), 0o700);
    }

    #[test]
    fn round_trip_preserves_process_identity_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("procs.swr");
        let mut s1 = snap_at(1);
        s1.procs = vec![proc(100, "chrome", 40.0), proc(200, "sshd", 0.1)];
        let mut s2 = snap_at(2);
        // Same pids, changed volatile data, identity unchanged.
        s2.procs = vec![proc(100, "chrome", 55.0), proc(200, "sshd", 0.2)];
        {
            let mut rec = Recorder::create(path.clone()).unwrap();
            rec.push(&s1).unwrap();
            rec.push(&s2).unwrap();
        }
        let back = read(&path).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].procs[0].name, "chrome");
        assert_eq!(back[0].procs[0].cpu_pct, 40.0);
        assert_eq!(back[1].procs[0].name, "chrome");
        assert_eq!(back[1].procs[0].cpu_pct, 55.0);
        assert_eq!(back[1].procs[1].name, "sshd");
        // Order preserved even though identity for both pids was only
        // sent once (on the first tick).
        assert_eq!(back[1].procs[0].pid, 100);
        assert_eq!(back[1].procs[1].pid, 200);
    }

    #[test]
    fn pid_reuse_gets_a_fresh_identity_not_the_stale_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reuse.swr");
        let mut s1 = snap_at(1);
        s1.procs = vec![ProcTick {
            pid: 500,
            name: "old-proc".into(),
            start_time: Some(SystemTime::UNIX_EPOCH),
            ..Default::default()
        }];
        let mut s2 = snap_at(2);
        // Same pid, different process: different name and start_time.
        s2.procs = vec![ProcTick {
            pid: 500,
            name: "new-proc".into(),
            start_time: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(2)),
            ..Default::default()
        }];
        {
            let mut rec = Recorder::create(path.clone()).unwrap();
            rec.push(&s1).unwrap();
            rec.push(&s2).unwrap();
        }
        let back = read(&path).unwrap();
        assert_eq!(back[0].procs[0].name, "old-proc");
        assert_eq!(back[1].procs[0].name, "new-proc");
        assert_eq!(
            back[1].procs[0].start_time,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(2))
        );
    }

    #[test]
    fn unchanged_services_are_not_resent_but_still_decode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("services.swr");
        let mut s1 = snap_at(1);
        s1.services = vec![service("sshd"), service("cron")];
        let mut s2 = snap_at(2);
        s2.services = s1.services.clone(); // identical
        let mut s3 = snap_at(3);
        s3.services = vec![service("sshd")]; // changed
        {
            let mut rec = Recorder::create(path.clone()).unwrap();
            rec.push(&s1).unwrap();
            rec.push(&s2).unwrap();
            rec.push(&s3).unwrap();
        }
        let back = read(&path).unwrap();
        assert_eq!(back[0].services.len(), 2);
        assert_eq!(back[1].services.len(), 2);
        assert_eq!(back[1].services, back[0].services);
        assert_eq!(back[2].services.len(), 1);
    }

    #[test]
    fn spans_multiple_blocks() {
        // BLOCK_TICKS is 60 -- push enough ticks to force at least two
        // compressed blocks and confirm the stream reassembles cleanly
        // across the boundary.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multiblock.swr");
        let n = BLOCK_TICKS * 2 + 5;
        {
            let mut rec = Recorder::create(path.clone()).unwrap();
            for i in 0..n {
                let mut s = snap_at(i as u64);
                s.procs = vec![proc(1000 + (i % 3) as u32, "worker", i as f32 % 100.0)];
                rec.push(&s).unwrap();
            }
        }
        let back = read(&path).unwrap();
        assert_eq!(back.len(), n);
        assert_eq!(back[0].t, SystemTime::UNIX_EPOCH);
        assert_eq!(
            back[n - 1].t,
            SystemTime::UNIX_EPOCH + Duration::from_secs((n - 1) as u64)
        );
    }

    #[test]
    fn streaming_reader_yields_the_same_snapshots_as_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stream.swr");
        {
            let mut rec = Recorder::create(path.clone()).unwrap();
            for i in 0..10u64 {
                rec.push(&snap_at(i)).unwrap();
            }
        }
        let via_vec = read(&path).unwrap();
        let via_iter: Vec<Snapshot> = RecordingReader::open(&path).unwrap().collect();
        assert_eq!(via_vec.len(), via_iter.len());
        for (a, b) in via_vec.iter().zip(via_iter.iter()) {
            assert_eq!(a.t, b.t);
        }
    }

    #[test]
    fn rejects_wrong_magic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not_swr.bin");
        fs::write(&path, b"NOPE\x01\x00").unwrap();
        let err = read(&path).unwrap_err();
        assert!(err.to_string().contains("not a syswatch recording"));
    }

    #[test]
    fn rejects_future_format_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("future.swr");
        let mut bytes = Vec::from(*MAGIC);
        bytes.extend_from_slice(&999u16.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        let err = read(&path).unwrap_err();
        assert!(err.to_string().contains("newer than this binary"));
    }

    #[test]
    fn rejects_older_format_version() {
        // v2 (and v1) recordings predate this format's shape and can't
        // be decoded by this binary — better a clear error than an
        // empty or garbled replay.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.swr");
        let mut bytes = Vec::from(*MAGIC);
        bytes.extend_from_slice(&2u16.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        let err = read(&path).unwrap_err();
        assert!(err.to_string().contains("predates this binary"));
    }

    #[test]
    fn truncated_block_length_returns_partial() {
        // One full block, then a truncated 4-byte block-length prefix
        // that claims more bytes than the file contains. read() should
        // return the complete block's snapshots and stop cleanly.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("truncated.swr");
        {
            let mut rec = Recorder::create(path.clone()).unwrap();
            rec.push(&snap_at(10)).unwrap();
            rec.push(&snap_at(20)).unwrap();
            // Force the block to flush now rather than staying buffered
            // (Drop would flush it too, but be explicit).
            rec.flush_block().unwrap();
        }
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&999_999u32.to_le_bytes()).unwrap();
        drop(f);
        let snaps = read(&path).unwrap();
        assert_eq!(snaps.len(), 2);
    }

    #[test]
    fn corrupt_compressed_block_returns_partial() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.swr");
        {
            let mut rec = Recorder::create(path.clone()).unwrap();
            rec.push(&snap_at(1)).unwrap();
            rec.flush_block().unwrap();
        }
        // Append a block-length prefix + garbage that isn't valid zstd.
        let garbage = vec![0xFFu8; 16];
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&(garbage.len() as u32).to_le_bytes()).unwrap();
        f.write_all(&garbage).unwrap();
        drop(f);
        let snaps = read(&path).unwrap();
        assert_eq!(snaps.len(), 1);
    }

    // ── count() ──────────────────────────────────────────────────────

    #[test]
    fn count_matches_read_len_without_materializing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("count.swr");
        {
            let mut rec = Recorder::create(path.clone()).unwrap();
            for i in 0..7u64 {
                rec.push(&snap_at(i)).unwrap();
            }
        }
        assert_eq!(count(&path).unwrap(), 7);
        assert_eq!(count(&path).unwrap(), read(&path).unwrap().len());
    }

    // ── parse_retention ──────────────────────────────────────────────

    #[test]
    fn parse_retention_accepts_each_unit() {
        assert_eq!(parse_retention("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(
            parse_retention("45m").unwrap(),
            Duration::from_secs(45 * 60)
        );
        assert_eq!(
            parse_retention("24h").unwrap(),
            Duration::from_secs(24 * 3600)
        );
        assert_eq!(
            parse_retention("7d").unwrap(),
            Duration::from_secs(7 * 86400)
        );
    }

    #[test]
    fn parse_retention_rejects_garbage() {
        assert!(parse_retention("").is_err());
        assert!(parse_retention("24").is_err()); // no unit
        assert!(parse_retention("h").is_err()); // no number
        assert!(parse_retention("24x").is_err()); // unknown unit
        assert!(parse_retention("-5h").is_err()); // negative
        assert!(parse_retention("0h").is_err()); // zero
    }

    // ── stored_cmd ───────────────────────────────────────────────────

    #[test]
    fn stored_cmd_keeps_a_command_line_within_the_cap_as_is() {
        assert_eq!(stored_cmd(""), "");
        assert_eq!(stored_cmd("/usr/bin/top -d 1"), "/usr/bin/top -d 1");
        let at_cap = "a".repeat(MAX_STORED_CMD_BYTES);
        assert_eq!(stored_cmd(&at_cap), at_cap);
    }

    #[test]
    fn stored_cmd_cuts_a_long_command_line_and_marks_it() {
        let long = "a".repeat(MAX_STORED_CMD_BYTES + 1);
        let stored = stored_cmd(&long);
        assert_eq!(stored.len(), MAX_STORED_CMD_BYTES);
        assert!(stored.ends_with(CMD_TRUNCATION_MARKER));
        let kept = stored.strip_suffix(CMD_TRUNCATION_MARKER).unwrap();
        assert!(long.starts_with(kept));
    }

    #[test]
    fn stored_cmd_cuts_on_a_char_boundary() {
        // Three-byte chars, shifted by 0, 1 and 2 bytes so the cut point
        // lands on, one past and two past a boundary.
        for pad in 0..3 {
            let long = format!("{}{}", "a".repeat(pad), "語".repeat(MAX_STORED_CMD_BYTES));
            let stored = stored_cmd(&long);
            assert!(stored.len() <= MAX_STORED_CMD_BYTES);
            assert!(stored.len() > MAX_STORED_CMD_BYTES - 3);
            let kept = stored.strip_suffix(CMD_TRUNCATION_MARKER).unwrap();
            assert!(long.starts_with(kept));
            assert!(kept.ends_with('語'));
        }
    }

    #[test]
    fn a_long_command_line_is_recorded_cut_and_replays_that_way() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("longcmd.swr");
        let mut long = proc(7, "long", 1.0);
        long.cmd = format!("/usr/bin/long {}", "é".repeat(1 << 20));
        let mut snap = snap_at(1);
        snap.procs = vec![long.clone(), proc(8, "short", 2.0)];
        {
            let mut rec = Recorder::create(path.clone()).unwrap();
            rec.push(&snap).unwrap();
            // Same pid, same command line: still one identity, not a
            // new one each tick because the stored copy differs.
            snap.t += Duration::from_secs(1);
            rec.push(&snap).unwrap();
            assert_eq!(rec.tracker.known[&7].cmd.len(), MAX_STORED_CMD_BYTES - 1);
        }
        assert!(fs::metadata(&path).unwrap().len() < 64 * 1024);
        let back = read(&path).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].procs[0].cmd, stored_cmd(&long.cmd));
        assert!(back[1].procs[0].cmd.ends_with(CMD_TRUNCATION_MARKER));
        assert_eq!(back[0].procs[1].cmd, "/usr/bin/short");
    }

    // ── prune_chunks ─────────────────────────────────────────────────

    fn touch_chunk(dir: &Path, name: &str, age: Duration) {
        let path = dir.join(name);
        fs::write(&path, b"x").unwrap();
        let mtime = SystemTime::now().checked_sub(age).unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(mtime).unwrap();
    }

    #[test]
    fn prune_chunks_removes_only_expired_ones() {
        let dir = tempfile::tempdir().unwrap();
        touch_chunk(dir.path(), "chunk-old.swr", Duration::from_secs(3600 * 30));
        touch_chunk(dir.path(), "chunk-mid.swr", Duration::from_secs(3600 * 20));
        touch_chunk(dir.path(), "chunk-new.swr", Duration::from_secs(60));
        // Not a .swr file -- must survive regardless of age.
        touch_chunk(dir.path(), "notes.txt", Duration::from_secs(3600 * 100));

        let current = dir.path().join("chunk-new.swr");
        let removed = prune_chunks(dir.path(), Duration::from_secs(3600 * 24), None, &current);
        assert_eq!(removed, 1);
        let remaining: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!remaining.contains(&"chunk-old.swr".to_string()));
        assert!(remaining.contains(&"chunk-mid.swr".to_string()));
        assert!(remaining.contains(&"chunk-new.swr".to_string()));
        assert!(remaining.contains(&"notes.txt".to_string()));
    }

    #[test]
    fn prune_chunks_never_removes_the_current_chunk() {
        // The chunk being written, however old -- e.g. a recorder
        // that's been paused, or a --keep shorter than one
        // chunk_duration -- must not be pruned away.
        let dir = tempfile::tempdir().unwrap();
        touch_chunk(
            dir.path(),
            "chunk-only.swr",
            Duration::from_secs(3600 * 1000),
        );
        let current = dir.path().join("chunk-only.swr");
        let removed = prune_chunks(dir.path(), Duration::from_secs(1), Some(1), &current);
        assert_eq!(removed, 0);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    fn sized_chunk(dir: &Path, name: &str, age: Duration, len: usize) {
        touch_chunk(dir, name, age);
        let path = dir.join(name);
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, vec![0u8; len]).unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(mtime).unwrap();
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn prune_chunks_removes_the_oldest_until_the_ring_fits_max_size() {
        let dir = tempfile::tempdir().unwrap();
        let hour = Duration::from_secs(3600);
        // Names sort the other way from ages: order comes from mtime.
        sized_chunk(dir.path(), "chunk-d.swr", hour * 4, 100);
        sized_chunk(dir.path(), "chunk-c.swr", hour * 3, 100);
        sized_chunk(dir.path(), "chunk-b.swr", hour * 2, 100);
        sized_chunk(dir.path(), "chunk-a.swr", hour, 100);
        sized_chunk(dir.path(), "chunk-now.swr", Duration::ZERO, 50);
        // A file that isn't a chunk doesn't count toward the total.
        sized_chunk(dir.path(), "notes.swr", hour * 5, 10_000);
        let current = dir.path().join("chunk-now.swr");
        let keep = hour * 100;

        // 450 bytes of chunks: within 450, nothing goes.
        assert_eq!(prune_chunks(dir.path(), keep, Some(450), &current), 0);
        // 449: the oldest alone brings it to 350.
        assert_eq!(prune_chunks(dir.path(), keep, Some(449), &current), 1);
        assert!(!dir.path().join("chunk-d.swr").exists());
        // 200: two more go, leaving 100 + 50.
        assert_eq!(prune_chunks(dir.path(), keep, Some(200), &current), 2);
        assert_eq!(
            names_in(dir.path()),
            ["chunk-a.swr", "chunk-now.swr", "notes.swr"]
        );
        // No limit: size is ignored.
        assert_eq!(prune_chunks(dir.path(), keep, None, &current), 0);
    }

    #[test]
    fn prune_chunks_keeps_the_current_chunk_even_when_it_alone_exceeds_max_size() {
        let dir = tempfile::tempdir().unwrap();
        let hour = Duration::from_secs(3600);
        sized_chunk(dir.path(), "chunk-old.swr", hour, 100);
        // The current chunk needn't be the newest by mtime.
        sized_chunk(dir.path(), "chunk-current.swr", hour / 2, 1000);
        sized_chunk(dir.path(), "chunk-other.swr", Duration::ZERO, 100);
        let current = dir.path().join("chunk-current.swr");

        assert_eq!(prune_chunks(dir.path(), hour * 100, Some(500), &current), 2);
        assert_eq!(names_in(dir.path()), ["chunk-current.swr"]);
    }

    #[test]
    fn prune_chunks_applies_age_and_size_together() {
        let dir = tempfile::tempdir().unwrap();
        let hour = Duration::from_secs(3600);
        sized_chunk(dir.path(), "chunk-1.swr", hour * 30, 100);
        sized_chunk(dir.path(), "chunk-2.swr", hour * 3, 100);
        sized_chunk(dir.path(), "chunk-3.swr", hour * 2, 100);
        sized_chunk(dir.path(), "chunk-4.swr", Duration::ZERO, 100);
        let current = dir.path().join("chunk-4.swr");

        // chunk-1 is past --keep; chunk-2 goes to fit 250 bytes.
        assert_eq!(prune_chunks(dir.path(), hour * 24, Some(250), &current), 2);
        assert_eq!(names_in(dir.path()), ["chunk-3.swr", "chunk-4.swr"]);
    }

    #[test]
    fn parse_size_accepts_byte_counts_and_binary_suffixes() {
        assert_eq!(parse_size("1").unwrap(), 1);
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert_eq!(parse_size("64K").unwrap(), 64 << 10);
        assert_eq!(parse_size("500M").unwrap(), 500 << 20);
        assert_eq!(parse_size("2G").unwrap(), 2 << 30);
        assert_eq!(parse_size("1T").unwrap(), 1 << 40);
        assert_eq!(parse_size("2g").unwrap(), 2 << 30);
        assert_eq!(parse_size("2GB").unwrap(), 2 << 30);
        assert_eq!(parse_size("2GiB").unwrap(), 2 << 30);
        assert_eq!(parse_size(" 10 MB ").unwrap(), 10 << 20);
        assert_eq!(parse_size("512b").unwrap(), 512);
        assert_eq!(parse_size("16777215T").unwrap(), 16_777_215 << 40);
    }

    #[test]
    fn parse_size_rejects_what_is_not_a_size() {
        for bad in [
            "", " ", "M", "abc", "-1", "-5M", "+5M", "1.5G", "5X", "5MM", "5 M B", "0x10", "1e3",
            "5M5", "٥M",
        ] {
            assert!(parse_size(bad).is_err(), "{bad:?} parsed");
        }
        assert!(parse_size("0").unwrap_err().to_string().contains("zero"));
        assert!(parse_size("0G").unwrap_err().to_string().contains("zero"));
        let huge = parse_size("16777216T").unwrap_err().to_string();
        assert!(huge.contains("too large"), "{huge}");
        let huge = parse_size("99999999999999999999").unwrap_err().to_string();
        assert!(huge.contains("invalid size"), "{huge}");
        let unit = parse_size("5X").unwrap_err().to_string();
        assert!(unit.contains("unit 'x'") && unit.contains("500M"), "{unit}");
    }

    /// Fills each tick with processes whose command lines don't compress,
    /// so a block is tens of KiB whatever machine the test runs on.
    fn bulky_snap(secs: u64) -> Snapshot {
        let mut snap = snap_at(secs);
        let mut seed = secs.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        snap.procs = (0..8)
            .map(|i| {
                let mut p = proc(1000 + i, "bulky", 1.0);
                p.start_time = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
                p.cmd = (0..2000)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        char::from(b'!' + (seed % 90) as u8)
                    })
                    .collect();
                p
            })
            .collect();
        snap
    }

    #[test]
    fn recorder_counts_the_bytes_it_has_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("counted.swr");
        let mut rec = Recorder::create(path.clone()).unwrap();
        assert_eq!(rec.bytes_written(), 6);
        for i in 0..BLOCK_TICKS as u64 - 1 {
            rec.push(&bulky_snap(i)).unwrap();
        }
        assert_eq!(rec.bytes_written(), 6, "nothing is written mid-block");
        rec.push(&bulky_snap(99)).unwrap();
        let one_block = rec.bytes_written();
        assert!(one_block > 6);
        rec.push(&bulky_snap(100)).unwrap();
        drop(rec);
        assert!(fs::metadata(&path).unwrap().len() > one_block);

        let path = dir.path().join("whole-blocks.swr");
        let mut rec = Recorder::create(path.clone()).unwrap();
        for i in 0..2 * BLOCK_TICKS as u64 {
            rec.push(&bulky_snap(i)).unwrap();
        }
        let counted = rec.bytes_written();
        drop(rec);
        assert_eq!(fs::metadata(&path).unwrap().len(), counted);
    }

    #[test]
    fn prune_chunks_leaves_entries_that_are_not_its_own_chunk_files() {
        let old = Duration::from_secs(3600 * 100);
        let dir = tempfile::tempdir().unwrap();
        touch_chunk(dir.path(), "chunk-old.swr", old);
        touch_chunk(dir.path(), "chunk-new.swr", Duration::from_secs(60));
        // Old enough to expire, but not files the recorder wrote.
        touch_chunk(dir.path(), "notes.swr", old);
        touch_chunk(dir.path(), "session-2026-01-01T00-00-00.swr", old);
        touch_chunk(dir.path(), "chunk-notes.txt", old);
        // A directory with a chunk's name, holding a file of its own.
        for name in ["x.swr", "chunk-dir.swr"] {
            fs::create_dir(dir.path().join(name)).unwrap();
            touch_chunk(&dir.path().join(name), "inner.txt", old);
        }
        // Links with a chunk's name, to a file outside the ring.
        let outside = tempfile::tempdir().unwrap();
        touch_chunk(outside.path(), "target.txt", old);
        #[cfg(unix)]
        for name in ["link.swr", "chunk-link.swr"] {
            std::os::unix::fs::symlink(outside.path().join("target.txt"), dir.path().join(name))
                .unwrap();
        }

        let current = dir.path().join("chunk-new.swr");
        assert_eq!(
            prune_chunks(dir.path(), Duration::from_secs(3600), Some(1), &current),
            1
        );

        let mut remaining: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        remaining.sort();
        let mut expected = vec![
            "chunk-dir.swr",
            "chunk-new.swr",
            "chunk-notes.txt",
            "notes.swr",
            "session-2026-01-01T00-00-00.swr",
            "x.swr",
        ];
        if cfg!(unix) {
            expected.extend(["chunk-link.swr", "link.swr"]);
        }
        expected.sort();
        assert_eq!(remaining, expected);
        assert!(dir.path().join("x.swr/inner.txt").exists());
        assert!(dir.path().join("chunk-dir.swr/inner.txt").exists());
        assert!(outside.path().join("target.txt").exists());
    }

    #[test]
    fn prune_chunks_reports_nothing_removed_for_a_ring_it_cannot_list() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        assert_eq!(
            prune_chunks(
                &gone,
                Duration::from_secs(1),
                Some(1),
                &gone.join("chunk-a.swr")
            ),
            0
        );
    }

    /// Removing a file needs write access to its directory, so a
    /// read-only ring makes every removal fail. Each is skipped, and
    /// the same chunks go once the directory is writable again.
    #[cfg(unix)]
    #[test]
    fn prune_chunks_skips_a_chunk_it_cannot_remove() {
        use std::os::unix::fs::PermissionsExt;

        if crate::owner_only::effective_uid() == 0 {
            return; // root removes from a read-only directory anyway
        }
        let dir = tempfile::tempdir().unwrap();
        touch_chunk(dir.path(), "chunk-a.swr", Duration::from_secs(3600 * 30));
        touch_chunk(dir.path(), "chunk-b.swr", Duration::from_secs(3600 * 20));
        touch_chunk(dir.path(), "chunk-c.swr", Duration::from_secs(60));
        let keep = Duration::from_secs(3600);
        let current = dir.path().join("chunk-c.swr");

        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        assert_eq!(prune_chunks(dir.path(), keep, None, &current), 0);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);

        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(prune_chunks(dir.path(), keep, None, &current), 2);
        assert!(dir.path().join("chunk-c.swr").exists());
    }

    #[cfg(unix)]
    #[test]
    fn ring_recorder_keeps_recording_past_a_directory_named_like_a_chunk() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let ring_dir = dir.path().to_path_buf();
        for name in ["dir.swr", "chunk-dir.swr"] {
            fs::create_dir(ring_dir.join(name)).unwrap();
            let handle = File::open(ring_dir.join(name)).unwrap();
            handle
                .set_modified(SystemTime::now() - Duration::from_secs(3600))
                .unwrap();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let handle = std::thread::spawn({
            let (ring_dir, stop) = (ring_dir.clone(), Arc::clone(&stop));
            move || {
                run_ring(
                    &ring_dir,
                    Duration::from_millis(100),
                    None,
                    Duration::from_millis(60),
                    Duration::from_millis(20),
                    &stop,
                )
            }
        });
        // Several rotations, each of which prunes.
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut seen = std::collections::HashSet::new();
        while seen.len() < 4 {
            assert!(Instant::now() < deadline, "the recorder stopped rotating");
            assert!(!handle.is_finished(), "the recorder ended early");
            seen.extend(list_chunks(&ring_dir).unwrap().into_iter().map(|c| c.path));
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();
        assert!(!list_chunks(&ring_dir).unwrap().is_empty());
        assert!(ring_dir.join("dir.swr").is_dir());
        assert!(ring_dir.join("chunk-dir.swr").is_dir());
    }

    /// A block holding a valid tick stream, but compressed in zstd's pre-1.0
    /// v0.7 format (raw blocks, so it can be built by hand). Recordings have
    /// only ever used the current format, and the decoders for the old ones
    /// are compiled out, so the reader stops at this block as it would at
    /// any other it can't decompress.
    #[test]
    fn a_block_in_a_pre_1_0_zstd_format_is_not_decoded() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("current.swr");
        {
            let mut rec = Recorder::create(current.clone()).unwrap();
            rec.push(&snap_at(1)).unwrap();
            rec.push(&snap_at(2)).unwrap();
        }
        assert_eq!(read(&current).unwrap().len(), 2);
        let bytes = fs::read(&current).unwrap();
        let (header, rest) = bytes.split_at(6);
        let block_len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        let ticks = zstd::stream::decode_all(&rest[4..4 + block_len]).unwrap();
        assert!(ticks.len() < 128 * 1024, "one raw block holds it");

        // Magic 0xFD2FB527, no dictionary, checksum or size field, 1 MiB window.
        let mut frame = vec![0x27, 0xb5, 0x2f, 0xfd, 0x00, (20 - 10) << 3];
        let n = ticks.len();
        frame.extend_from_slice(&[(1 << 6) | (n >> 16) as u8, (n >> 8) as u8, n as u8]);
        frame.extend_from_slice(&ticks);
        frame.extend_from_slice(&[3 << 6, 0, 0]);
        assert!(zstd::stream::decode_all(frame.as_slice()).is_err());

        let legacy = dir.path().join("legacy.swr");
        let mut file = header.to_vec();
        file.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        file.extend_from_slice(&frame);
        fs::write(&legacy, file).unwrap();
        assert!(read(&legacy).unwrap().is_empty());
    }

    // ── run_ring ─────────────────────────────────────────────────────

    /// Blocks until at least one `.swr` file exists in `dir`, or panics
    /// after `timeout`. Every `run_ring` test needs this instead of a
    /// bare fixed sleep-then-stop: a thread spawn's actual scheduling
    /// delay is not bounded, especially on a loaded machine, so
    /// "sleep N ms, assume the thread has done useful work by now" is
    /// inherently racy. Waiting for observable filesystem evidence
    /// that the thread has actually started isn't.
    fn wait_for_first_chunk(dir: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let has_chunk = fs::read_dir(dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.path().extension().is_some_and(|x| x == "swr"));
            if has_chunk {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no chunk file appeared within the timeout"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn ring_recorder_rotates_and_prunes_on_a_short_fast_schedule() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let ring_dir = dir.path().to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);

        // Tiny tick and chunk duration so several rotations happen in
        // well under a second of real test time, and a keep window
        // short enough that early chunks get pruned during the run.
        let tick = Duration::from_millis(20);
        let chunk_duration = Duration::from_millis(60);
        let keep = Duration::from_millis(150);

        let handle = std::thread::spawn({
            let ring_dir = ring_dir.clone();
            move || run_ring(&ring_dir, keep, None, chunk_duration, tick, &stop)
        });

        wait_for_first_chunk(&ring_dir);
        // The thread is confirmed running; this long past chunk_duration
        // (60ms) gives room for several more rotations regardless of
        // how slow the first one was to start.
        std::thread::sleep(Duration::from_millis(500));
        stop_writer.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();

        let chunks: Vec<_> = fs::read_dir(&ring_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "swr"))
            .collect();
        assert!(
            !chunks.is_empty(),
            "expected at least one chunk file after running"
        );
        // With a 400ms run and a 60ms chunk_duration, several rotations
        // should have happened; a 150ms keep window should have pruned
        // at least the earliest ones rather than keeping all of them.
        assert!(
            chunks.len() < 6,
            "expected pruning to have removed some chunks, found {}",
            chunks.len()
        );

        // Every surviving chunk must be a valid, readable recording --
        // pruning or an interrupted rotation must never leave behind a
        // file that looks like a chunk but isn't one.
        for entry in &chunks {
            let snaps = read(&entry.path()).unwrap();
            assert!(
                !snaps.is_empty(),
                "{:?} decoded to zero snapshots",
                entry.path()
            );
        }
    }

    #[test]
    fn ring_recorder_flushes_the_final_partial_chunk_on_stop() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let ring_dir = dir.path().to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);

        // Chunk duration longer than the whole run, so everything ends
        // up buffered in one Recorder's pending block -- stopping must
        // still flush it rather than leaving an empty or truncated file.
        let handle = std::thread::spawn({
            let ring_dir = ring_dir.clone();
            move || {
                run_ring(
                    &ring_dir,
                    Duration::from_secs(3600),
                    None,
                    Duration::from_secs(3600),
                    Duration::from_millis(15),
                    &stop,
                )
            }
        });

        wait_for_first_chunk(&ring_dir);
        // A few more ticks (15ms each) so the chunk holds more than
        // just whatever the very first sample produced.
        std::thread::sleep(Duration::from_millis(100));
        stop_writer.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();

        let chunks: Vec<_> = fs::read_dir(&ring_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "swr"))
            .collect();
        assert_eq!(chunks.len(), 1);
        let snaps = read(&chunks[0].path()).unwrap();
        assert!(!snaps.is_empty(), "final chunk was not flushed on stop");
    }

    #[test]
    fn ring_recorder_closes_a_chunk_early_and_prunes_to_max_size() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let ring_dir = dir.path().to_path_buf();
        fs::write(ring_dir.join("notes.swr"), vec![0u8; 4096]).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        // An hour per chunk and an hour of retention, so only the size
        // limit can rotate or prune. Any block is over half of 64
        // bytes, so each one closes its chunk.
        let handle = std::thread::spawn({
            let (ring_dir, stop) = (ring_dir.clone(), Arc::clone(&stop));
            move || {
                run_ring(
                    &ring_dir,
                    Duration::from_secs(3600),
                    Some(64),
                    Duration::from_secs(3600),
                    Duration::from_millis(10),
                    &stop,
                )
            }
        });
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut seen = std::collections::HashSet::new();
        while seen.len() < 3 {
            assert!(Instant::now() < deadline, "no chunk was closed for size");
            assert!(!handle.is_finished(), "the recorder ended early");
            let now: Vec<_> = list_chunks(&ring_dir)
                .unwrap()
                .into_iter()
                .map(|c| c.path)
                .collect();
            // The chunk being written, and for a moment the one just
            // closed, before the prune that follows its replacement.
            assert!(now.len() <= 2, "ring holds {now:?}");
            seen.extend(now);
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();

        // Pruned once more after the final flush, so nothing closed
        // just before the stop is left over.
        let left = list_chunks(&ring_dir).unwrap();
        assert_eq!(left.len(), 1, "only the chunk in use is kept");
        assert!(!read(&left[0].path).unwrap().is_empty());
        assert!(ring_dir.join("notes.swr").exists());
    }

    #[test]
    fn a_second_recorder_on_the_same_ring_is_refused() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let ring_dir = dir.path().to_path_buf();
        let hour = Duration::from_secs(3600);
        let tick = Duration::from_millis(15);
        let stop = Arc::new(AtomicBool::new(false));
        let first = std::thread::spawn({
            let (ring_dir, stop) = (ring_dir.clone(), Arc::clone(&stop));
            move || run_ring(&ring_dir, hour, None, hour, tick, &stop)
        });
        wait_for_first_chunk(&ring_dir);

        // Never asked to stop: it has to return on its own.
        let err = run_ring(&ring_dir, hour, None, hour, tick, &AtomicBool::new(false))
            .unwrap_err()
            .to_string();
        assert!(err.contains("already recording"), "{err}");
        assert_eq!(list_chunks(&ring_dir).unwrap().len(), 1);

        stop.store(true, Ordering::Relaxed);
        first.join().unwrap().unwrap();

        // The lock goes with the recorder that held it.
        let stop = AtomicBool::new(true);
        run_ring(&ring_dir, hour, None, hour, tick, &stop).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ring_directory_and_chunks_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        // A ring directory an older syswatch created at 0755.
        let dir = tempfile::tempdir().unwrap();
        let ring_dir = dir.path().join("ring");
        fs::create_dir(&ring_dir).unwrap();
        fs::set_permissions(&ring_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);
        let handle = std::thread::spawn({
            let ring_dir = ring_dir.clone();
            move || {
                run_ring(
                    &ring_dir,
                    Duration::from_secs(3600),
                    None,
                    Duration::from_secs(3600),
                    Duration::from_millis(15),
                    &stop,
                )
            }
        });
        wait_for_first_chunk(&ring_dir);
        stop_writer.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();

        assert_eq!(mode(&ring_dir), 0o700);
        for entry in fs::read_dir(&ring_dir).unwrap() {
            assert_eq!(mode(&entry.unwrap().path()), 0o600);
        }
    }
}
