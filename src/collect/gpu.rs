//! Cross-platform GPU discovery + (where free) live util/temp/power.
//!
//! macOS: `system_profiler SPDisplaysDataType -json` (no sudo) for static
//! identity; `ioreg -r -d 1 -w 0 -c IOAccelerator` (also no sudo) for live
//! `Device Utilization %` and `In use system memory` from each accelerator's
//! `PerformanceStatistics` dict. Temperature + per-rail power still need
//! `powermetrics --samplers gpu_power` (sudo) or IOReport private FFI —
//! deferred to v0.2.
//!
//! Linux: scan `/sys/class/drm/card*/device/` for vendor/device PCI IDs and
//! read `gpu_busy_percent` per tick when the driver exposes it (AMDGPU,
//! recent i915). NVIDIA needs nvml-wrapper — feature-gated, future work.
//!
//! Apple Silicon on Linux has no `gpu_busy_percent` and no hwmon. Omarchy's
//! linux-aurora kernel exports `agx_stats` from the `drm/asahi` driver — an
//! interface upstream Asahi does not carry yet: a `key value` dump with a
//! cumulative utilisation counter (`busy_ns`), average power (`power_mw`),
//! and — on newer firmwares — qualified `util_*_percent` keys. It also
//! exports `gpu_memory`, the driver's GPU memory ledger. Utilisation is
//! derived from successive `busy_ns` samples there; no privileged sampler
//! is involved.

use crate::collect::model::GpuTick;

// ── NVIDIA via nvml-wrapper (opt-in via `gpu-nvidia` feature) ────────────
//
// Lazy-initializes a single `Nvml` handle on first use. If init fails (no
// driver, library missing, container without device passthrough), every
// nvml call here returns None and the rest of the GPU pipeline falls back
// to the PCI-ID-only stub for NVIDIA cards.
#[cfg(all(target_os = "linux", feature = "gpu-nvidia"))]
mod nvidia {
    use super::GpuTick;
    use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
    use nvml_wrapper::Nvml;
    use std::sync::OnceLock;

    // Option<Nvml>: None if init failed. We attempt init exactly once per
    // process; reattempts on transient failures aren't worth the complexity.
    static NVML: OnceLock<Option<Nvml>> = OnceLock::new();

    fn nvml() -> Option<&'static Nvml> {
        NVML.get_or_init(|| Nvml::init().ok()).as_ref()
    }

    pub fn discover() -> Vec<GpuTick> {
        let Some(nvml) = nvml() else {
            return Vec::new();
        };
        let count = nvml.device_count().unwrap_or(0);
        (0..count)
            .filter_map(|i| nvml.device_by_index(i).ok())
            .map(|d| {
                let mem = d.memory_info().ok();
                GpuTick {
                    name: d.name().unwrap_or_else(|_| "NVIDIA".into()),
                    vendor: "NVIDIA".into(),
                    driver: nvml.sys_driver_version().ok(),
                    vram_total_bytes: mem.as_ref().map(|m| m.total),
                    vram_used_bytes: mem.as_ref().map(|m| m.used),
                    util_pct: None,
                    renderer_util_pct: None,
                    tiler_util_pct: None,
                    temp_c: None,
                    power_w: None,
                    live_data_hint: None,
                    last_submitter_pid: None,
                    shared_used_bytes: None,
                    shared_total_bytes: None,
                }
            })
            .collect()
    }

    /// Refresh per-tick mutable fields for every NVIDIA device in `devs`.
    /// Maps NVIDIA-vendor entries to nvml indices in encounter order — same
    /// shape as the AMDGPU sysfs path.
    pub fn refresh(devs: &mut [GpuTick]) {
        let Some(nvml) = nvml() else {
            return;
        };
        let mut nv_idx: u32 = 0;
        for dev in devs.iter_mut() {
            if dev.vendor != "NVIDIA" {
                continue;
            }
            let Ok(d) = nvml.device_by_index(nv_idx) else {
                nv_idx += 1;
                continue;
            };
            if let Ok(util) = d.utilization_rates() {
                dev.util_pct = Some(util.gpu as f32);
            }
            if let Ok(mem) = d.memory_info() {
                dev.vram_total_bytes = Some(mem.total);
                dev.vram_used_bytes = Some(mem.used);
            }
            if let Ok(t) = d.temperature(TemperatureSensor::Gpu) {
                dev.temp_c = Some(t as f32);
            }
            if let Ok(mw) = d.power_usage() {
                dev.power_w = Some(mw as f32 / 1000.0);
            }
            dev.live_data_hint = None;
            nv_idx += 1;
        }
    }
}

#[cfg(target_os = "macos")]
const HINT_MACOS_NO_IOREPORT: &str =
    "IOReport unavailable — temperature + per-rail power can't be sampled";
#[cfg(target_os = "linux")]
const HINT_LINUX_NO_AMDGPU: &str =
    "amdgpu driver not loaded — load it for util/VRAM/temp/power, or use the proprietary driver";
#[cfg(target_os = "linux")]
const HINT_LINUX_NVIDIA_NO_NVML: &str =
    "build with --features nvidia (linked against libnvidia-ml) for util/VRAM/temp/power";
#[cfg(target_os = "linux")]
const HINT_LINUX_INTEL: &str =
    "i915/xe live util needs `gpu_busy_percent` (recent kernels); per-rail power not exposed";
#[cfg(target_os = "linux")]
const HINT_LINUX_APPLE_NO_AGX: &str =
    "Apple GPU telemetry needs `agx_stats` (linux-aurora; upstream Asahi does not export it); no util is invented without it";
#[cfg(target_os = "linux")]
const HINT_LINUX_APPLE_NO_BUSY: &str =
    "`agx_stats` exposes no `busy_ns` on this firmware — utilisation unavailable";

/// Previous `busy_ns` sample plus the smoothed utilisation for one Apple
/// GPU. `busy_ns` is cumulative, so a rate needs two reads; the smoothed
/// value keeps a 1 Hz firmware counter from looking like an on/off square
/// wave at faster refresh rates.
#[derive(Debug, Clone)]
#[allow(dead_code)] // fields are only read by the Linux refresh path
struct AgxState {
    last_busy_ns: u64,
    last_at: std::time::Instant,
    smoothed_pct: Option<f32>,
}

pub struct GpuDiscovery {
    /// Cached at startup (subprocess on macOS is too slow to poll).
    pub devices: Vec<GpuTick>,
    /// Parallel to `devices`: the real DRM `cardN` index per device on Linux
    /// (`None` where there's no stable sysfs mapping, e.g. nvml NVIDIA
    /// entries). Empty on other platforms. `refresh()` reads
    /// `/sys/class/drm/cardN` live metrics by this true card number rather
    /// than the device's position in the list, which mismatches on
    /// hybrid/multi-GPU hosts where the discrete GPU isn't `card0` (issue #15).
    #[allow(dead_code)]
    card_indices: Vec<Option<u32>>,
    /// Parallel to `devices`: `busy_ns` baseline + smoothed utilisation for
    /// Apple GPUs. Empty/unused on platforms with no `agx_stats`.
    #[allow(dead_code)]
    agx_state: Vec<Option<AgxState>>,
}

impl GpuDiscovery {
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        let (devices, card_indices) = discover_linux();
        #[cfg(not(target_os = "linux"))]
        let (devices, card_indices) = (discover(), Vec::new());
        let agx_state = vec![None; devices.len()];
        Self {
            devices,
            card_indices,
            agx_state,
        }
    }

    /// Refresh per-tick mutable fields. On macOS the caller passes a
    /// pre-sampled `MacosTick` (constructed by the shared sampler in the
    /// Collector); on Linux we re-read sysfs directly. The macOS arg is
    /// ignored on other platforms.
    #[allow(unused_mut, unused_variables)]
    pub fn refresh(
        &mut self,
        #[cfg(target_os = "macos")] macos_tick: Option<&crate::collect::macos_sampler::MacosTick>,
    ) -> Vec<GpuTick> {
        let mut out = self.devices.clone();

        #[cfg(target_os = "macos")]
        {
            let stats = collect_macos_gpu_stats();
            // Zip in declaration order. system_profiler and ioreg both
            // enumerate accelerators in the same order on every Apple Silicon
            // box we've seen, so positional matching is reliable.
            for (dev, s) in out.iter_mut().zip(stats.iter()) {
                dev.util_pct = Some(s.device_util_pct);
                dev.renderer_util_pct = Some(s.renderer_util_pct);
                dev.tiler_util_pct = Some(s.tiler_util_pct);
                if s.in_use_system_memory > 0 {
                    dev.vram_used_bytes = Some(s.in_use_system_memory);
                }
                dev.last_submitter_pid = s.last_submission_pid;
            }

            // IOReport+SMC values from the shared sampler. None until the
            // sampler initializes successfully (or, for power, until the
            // second tick when a delta becomes available).
            let gpu_power_w = macos_tick.and_then(|t| t.gpu_power_w);
            let gpu_temp_c = macos_tick.and_then(|t| t.gpu_temp_c);
            for dev in out.iter_mut() {
                dev.power_w = gpu_power_w;
                dev.temp_c = gpu_temp_c;
                dev.live_data_hint = match (gpu_power_w, gpu_temp_c) {
                    (Some(_), Some(_)) => None,
                    _ if macos_tick.is_some() => None, // sampler ran, data primes next tick
                    _ => Some(HINT_MACOS_NO_IOREPORT.into()),
                };
            }
        }

        #[cfg(all(target_os = "linux", feature = "gpu-nvidia"))]
        nvidia::refresh(&mut out);

        // Read live metrics by each device's *real* DRM card number, not its
        // position in the list. On hybrid/multi-GPU hosts the discrete GPU is
        // often card1 while card0 is the iGPU (or absent from the list), so a
        // positional index reads the wrong (or a nonexistent) card and live
        // telemetry comes back blank (issue #15).
        #[cfg(target_os = "linux")]
        let now = std::time::Instant::now();

        #[cfg(target_os = "linux")]
        for ((dev, card_index), agx) in out
            .iter_mut()
            .zip(self.card_indices.iter())
            .zip(self.agx_state.iter_mut())
        {
            let Some(card_idx) = card_index.map(|n| n as usize) else {
                continue; // no stable sysfs card (e.g. nvml NVIDIA) — skip
            };
            // gpu_busy_percent: AMDGPU + recent i915/xe both expose it.
            if let Some(util) = read_linux_busy_percent(card_idx) {
                dev.util_pct = Some(util);
                dev.live_data_hint = None;
            }
            if dev.vendor == "Apple" {
                refresh_apple(dev, card_idx, agx, now);
                continue;
            }
            if dev.vendor == "AMD" {
                let device_path = drm_device_path(card_idx);
                if let Some(used) = read_amdgpu_vram_bytes(&device_path.join("mem_info_vram_used"))
                {
                    dev.vram_used_bytes = Some(used);
                }
                if dev.shared_total_bytes.is_some() {
                    dev.shared_used_bytes =
                        read_amdgpu_vram_bytes(&device_path.join("mem_info_gtt_used"));
                }
                // hwmon dir name varies (hwmon0, hwmon1, ...) — find the
                // first one nested under device/hwmon/.
                if let Some(hwmon) = find_amdgpu_hwmon_dir(&device_path) {
                    if let Some(t) = read_hwmon_temp_c(&hwmon.join("temp1_input")) {
                        dev.temp_c = Some(t);
                    }
                    if let Some(w) = read_hwmon_power_w(&hwmon.join("power1_average")) {
                        dev.power_w = Some(w);
                    }
                }
                // We've covered util/vram/temp/power — clear the hint so
                // the UI doesn't show a "needs nvml" message on AMD.
                if dev.util_pct.is_some()
                    && dev.vram_used_bytes.is_some()
                    && (dev.temp_c.is_some() || dev.power_w.is_some())
                {
                    dev.live_data_hint = None;
                }
            }
        }

        out
    }
}

#[cfg(target_os = "macos")]
fn discover() -> Vec<GpuTick> {
    use crate::collect::command::{run_with_timeout, DISCOVERY_TIMEOUT};
    let Some(text) = run_with_timeout(
        "system_profiler",
        &["SPDisplaysDataType", "-json"],
        DISCOVERY_TIMEOUT,
    ) else {
        return Vec::new();
    };
    let Ok(parsed): Result<serde_json::Value, _> = serde_json::from_str(&text) else {
        return Vec::new();
    };
    let Some(arr) = parsed.get("SPDisplaysDataType").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .map(|d| {
            let name = d
                .get("sppci_model")
                .or_else(|| d.get("_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown GPU")
                .to_string();
            // SPDisplays returns localization keys like "sppci_vendor_Apple";
            // strip the prefix so the UI shows a real vendor name.
            let vendor = d
                .get("spdisplays_vendor")
                .and_then(|v| v.as_str())
                .map(strip_macos_vendor_key)
                .unwrap_or_else(|| "Apple".into());
            let vram = d
                .get("spdisplays_vram_shared")
                .or_else(|| d.get("spdisplays_vram"))
                .and_then(|v| v.as_str())
                .and_then(parse_vram_string);
            let driver = d
                .get("spdisplays_metalfamily")
                .or_else(|| d.get("spdisplays_mtlgpufamilysupport"))
                .and_then(|v| v.as_str())
                .map(String::from);
            GpuTick {
                name,
                vendor,
                driver,
                vram_total_bytes: vram,
                vram_used_bytes: None,
                util_pct: None,
                renderer_util_pct: None,
                tiler_util_pct: None,
                temp_c: None,
                power_w: None,
                // refresh() recomputes this on the first tick based on
                // whether the IOReport+SMC handles initialized.
                live_data_hint: None,
                last_submitter_pid: None,
                shared_used_bytes: None,
                shared_total_bytes: None,
            }
        })
        .collect()
}

/// One row per IOAccelerator entry from `ioreg`.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Default, PartialEq)]
struct MacGpuStats {
    device_util_pct: f32,
    renderer_util_pct: f32,
    tiler_util_pct: f32,
    in_use_system_memory: u64,
    alloc_system_memory: u64,
    /// From ioreg's `AGCInfo.fLastSubmissionPID` — the most recent
    /// process to submit GPU work. Rotating hint, not a usage metric.
    last_submission_pid: Option<u32>,
}

#[cfg(target_os = "macos")]
fn collect_macos_gpu_stats() -> Vec<MacGpuStats> {
    use crate::collect::command::{run_with_timeout, PERIODIC_TIMEOUT};
    let Some(text) = run_with_timeout(
        "ioreg",
        &["-r", "-d", "1", "-w", "0", "-c", "IOAccelerator"],
        PERIODIC_TIMEOUT,
    ) else {
        return Vec::new();
    };
    parse_ioreg_perf_stats(&text)
}

/// Parse one `MacGpuStats` per IOAccelerator block from ioreg output.
///
/// Walks the text linearly, tracking accelerator-block boundaries
/// (`+-o ` lines from `ioreg -r -c IOAccelerator`). Within a block,
/// pulls `PerformanceStatistics` (util / VRAM) and `AGCInfo`
/// (`fLastSubmissionPID`) into the same struct so the per-device
/// indices stay aligned even when a block is missing one of the keys.
#[cfg(target_os = "macos")]
fn parse_ioreg_perf_stats(text: &str) -> Vec<MacGpuStats> {
    const PERF_PREFIX: &str = "\"PerformanceStatistics\" = {";
    const AGC_PREFIX: &str = "\"AGCInfo\" = {";
    let mut out: Vec<MacGpuStats> = Vec::new();
    let mut current: Option<MacGpuStats> = None;

    for line in text.lines() {
        // Block boundary: `+-o IOAccelerator...` starts a new device.
        if line.trim_start().starts_with("+-o ") {
            if let Some(prev) = current.take() {
                out.push(prev);
            }
            current = Some(MacGpuStats::default());
            continue;
        }

        // Auto-open a block on the first content line — defensive
        // against ioreg variants that omit the `+-o` boundary, plus
        // simpler test inputs.
        if current.is_none()
            && (extract_dict_body(line, PERF_PREFIX).is_some()
                || extract_dict_body(line, AGC_PREFIX).is_some())
        {
            current = Some(MacGpuStats::default());
        }

        let Some(stats) = current.as_mut() else {
            continue;
        };

        if let Some(body) = extract_dict_body(line, PERF_PREFIX) {
            apply_perf_stats(stats, body);
        } else if let Some(body) = extract_dict_body(line, AGC_PREFIX) {
            apply_agc_info(stats, body);
        }
    }
    if let Some(last) = current.take() {
        out.push(last);
    }
    out
}

/// Returns the inside-the-braces body of `"<key>" = {...}` if `prefix`
/// matches, otherwise None.
#[cfg(target_os = "macos")]
fn extract_dict_body<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let idx = line.find(prefix)?;
    let body_start = idx + prefix.len();
    let rel_end = line[body_start..].find('}')?;
    Some(&line[body_start..body_start + rel_end])
}

#[cfg(target_os = "macos")]
fn apply_agc_info(stats: &mut MacGpuStats, body: &str) {
    for pair in body.split(',') {
        let Some(eq) = pair.find('=') else { continue };
        let key = pair[..eq].trim().trim_matches('"');
        let val = pair[eq + 1..].trim();
        if key == "fLastSubmissionPID" {
            if let Ok(p) = val.parse::<u32>() {
                stats.last_submission_pid = Some(p);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn apply_perf_stats(stats: &mut MacGpuStats, body: &str) {
    for pair in body.split(',') {
        // Each pair is `"Key"=value`. Numbers only as values in the
        // PerformanceStatistics dict, no nested commas to worry about.
        let Some(eq) = pair.find('=') else { continue };
        let key = pair[..eq].trim().trim_matches('"');
        let val = pair[eq + 1..].trim();
        match key {
            "Device Utilization %" => {
                stats.device_util_pct = val.parse::<f32>().unwrap_or(0.0);
            }
            "Renderer Utilization %" => {
                stats.renderer_util_pct = val.parse::<f32>().unwrap_or(0.0);
            }
            "Tiler Utilization %" => {
                stats.tiler_util_pct = val.parse::<f32>().unwrap_or(0.0);
            }
            "In use system memory" => {
                stats.in_use_system_memory = val.parse::<u64>().unwrap_or(0);
            }
            "Alloc system memory" => {
                stats.alloc_system_memory = val.parse::<u64>().unwrap_or(0);
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "linux")]
fn discover_linux() -> (Vec<GpuTick>, Vec<Option<u32>>) {
    use std::fs;
    let mut out = Vec::new();
    // Parallel to `out`: the real DRM `cardN` number for each device, so
    // refresh() reads live metrics from the correct card (issue #15).
    let mut card_idx: Vec<Option<u32>> = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return (out, card_idx);
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        // Match cardN (no suffix — skip cardN-HDMI-A-1 connector entries).
        if !name_str.starts_with("card") || name_str.contains('-') {
            continue;
        }
        // Capture the true card number (card1 != position 0 on hybrid GPUs).
        let Some(card_number) = parse_card_index(&name_str) else {
            continue;
        };
        let card_path = entry.path();
        let device_path = card_path.join("device");
        let vendor_id = fs::read_to_string(device_path.join("vendor"))
            .ok()
            .map(|s| s.trim().to_string());
        let device_id = fs::read_to_string(device_path.join("device"))
            .ok()
            .map(|s| s.trim().to_string());

        // Apple GPUs are platform devices, not PCI ones: they usually have
        // no `vendor`/`device` attributes at all. Detect them through the
        // device-tree compatible string or the driver's own telemetry files
        // before falling back to the PCI-ID match.
        let apple_name = apple_gpu_name(&device_path);
        let is_apple = vendor_id.as_deref() == Some("0x106b")
            || apple_name.is_some()
            || device_path.join("agx_stats").is_file()
            || device_path.join("gpu_memory").is_file();

        // Apple's display controller (`apple-drm`) is a DRM card with no PCI
        // IDs and no AGX telemetry. It is not a GPU, and showing it as
        // "Unknown Unknown" is worse than hiding it. Only Apple nodes are
        // skipped: vc4/v3d on a Raspberry Pi, panfrost and msm are real
        // GPUs without PCI IDs and stay listed.
        if !is_apple
            && vendor_id.is_none()
            && device_id.is_none()
            && is_apple_platform_device(&device_path)
        {
            continue;
        }

        let (vendor, name) = if is_apple {
            (
                "Apple".to_string(),
                apple_name.unwrap_or_else(|| "Apple AGX GPU".into()),
            )
        } else {
            let vendor = match vendor_id.as_deref() {
                Some("0x10de") => "NVIDIA",
                Some("0x1002") => "AMD",
                Some("0x8086") => "Intel",
                _ => "Unknown",
            }
            .to_string();
            let name = format!(
                "{} {}",
                vendor,
                device_id.unwrap_or_else(|| "Unknown".into())
            );
            (vendor, name)
        };

        // Per-vendor sysfs probes. AMD: amdgpu exposes mem_info_vram_total
        // even before any client allocates. NVIDIA: PCI ID only without nvml.
        // Intel: name from device ID; util via gpu_busy_percent in refresh.
        // Apple: no total (unified memory; the UI falls back to system RAM),
        // util/power/memory filled from agx_stats + gpu_memory in refresh().
        let vram_total_bytes = if vendor == "AMD" {
            read_amdgpu_vram_bytes(&device_path.join("mem_info_vram_total"))
        } else {
            None
        };
        let shared_total_bytes = read_amdgpu_vram_bytes(&device_path.join("mem_info_gtt_total"))
            .filter(|shared| {
                is_integrated_amdgpu(
                    device_path.join("uma").is_dir(),
                    vram_total_bytes.unwrap_or(0),
                    *shared,
                )
            });
        let live_data_hint = match vendor.as_str() {
            "AMD" => None, // refresh() will fill util/vram_used/temp/power
            "NVIDIA" => Some(HINT_LINUX_NVIDIA_NO_NVML.into()),
            "Intel" => Some(HINT_LINUX_INTEL.into()),
            "Apple" => Some(HINT_LINUX_APPLE_NO_AGX.into()),
            _ => Some(HINT_LINUX_NO_AMDGPU.into()),
        };
        let driver = if vendor == "Apple" {
            linux_driver_name(&device_path)
        } else {
            None
        };

        out.push(GpuTick {
            name,
            vendor,
            driver,
            vram_total_bytes,
            vram_used_bytes: None,
            util_pct: None,
            renderer_util_pct: None,
            tiler_util_pct: None,
            temp_c: None,
            power_w: None,
            live_data_hint,
            last_submitter_pid: None,
            shared_used_bytes: None,
            shared_total_bytes,
        });
        card_idx.push(Some(card_number));
    }
    // Replace the PCI-ID-only NVIDIA stubs with rich nvml-derived entries
    // when the feature is on and nvml init succeeds. nvml output supersedes
    // sysfs entirely for NVIDIA — no stable mapping between sysfs cardN and
    // nvml index is exposed. Drop the stubs and their card indices together so
    // `out` and `card_idx` stay aligned, then append nvml entries with no
    // sysfs card (`None`) — refresh() skips those and lets nvml drive them.
    #[cfg(feature = "gpu-nvidia")]
    {
        let nv = nvidia::discover();
        if !nv.is_empty() {
            let mut kept_dev = Vec::with_capacity(out.len());
            let mut kept_idx = Vec::with_capacity(card_idx.len());
            for (dev, idx) in out.into_iter().zip(card_idx) {
                if dev.vendor != "NVIDIA" {
                    kept_dev.push(dev);
                    kept_idx.push(idx);
                }
            }
            for dev in nv {
                kept_dev.push(dev);
                kept_idx.push(None);
            }
            out = kept_dev;
            card_idx = kept_idx;
        }
    }
    (out, card_idx)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn discover() -> Vec<GpuTick> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn read_linux_busy_percent(card_idx: usize) -> Option<f32> {
    let path = format!("/sys/class/drm/card{}/device/gpu_busy_percent", card_idx);
    let s = std::fs::read_to_string(path).ok()?;
    s.trim().parse::<f32>().ok()
}

// ── Apple AGX sysfs helpers (linux-aurora) ──────────────────────────────
//
// `agx_stats` and `gpu_memory` are a `key value` dump documented in
// linux-aurora's `Documentation/ABI/testing/sysfs-driver-asahi-*`. A metric line
// can carry `stale`, `unavailable` or `unsupported` instead of a number;
// parsing those as absent keeps the UI on "—" rather than inventing a
// reading. Per-chip coverage varies, so every field is optional.

/// Parsed `agx_stats` fields this UI consumes. `util_*` are only printed by
/// newer firmwares with a qualified snapshot; `busy_ns` + `power_mw` are
/// the legacy keys.
///
/// `temperature_raw`/`temperature_scale` are deliberately not parsed: the
/// ABI documents neither the unit nor how `scale` applies, and the common
/// `/ scale / 64` conversion is inferred from values, not a driver
/// guarantee. The tab shows "—" rather than a possibly wrong °C.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Default, PartialEq)]
struct AgxStats {
    busy_ns: Option<u64>,
    power_mw: Option<u32>,
    util_device_pct: Option<f32>,
    util_renderer_pct: Option<f32>,
    util_tiler_pct: Option<f32>,
}

#[cfg(any(target_os = "linux", test))]
fn parse_agx_stats(text: &str) -> AgxStats {
    let mut stats = AgxStats::default();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        match key {
            "busy_ns" => stats.busy_ns = value.parse().ok(),
            "power_mw" => stats.power_mw = value.parse().ok(),
            "util_device_percent" => stats.util_device_pct = value.parse().ok(),
            "util_renderer_percent" => stats.util_renderer_pct = value.parse().ok(),
            "util_tiler_percent" => stats.util_tiler_pct = value.parse().ok(),
            _ => {}
        }
    }
    stats
}

/// GPU memory ledger from `gpu_memory`, in bytes. The UI has one "used"
/// figure, so the two resident pools are summed; the limits are per-client
/// admission caps, not a VRAM size, and unified memory falls back to system
/// RAM for the denominator.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Default, PartialEq)]
struct AppleGpuMemory {
    user_resident: Option<u64>,
    kernel_resident: Option<u64>,
}

#[cfg(any(target_os = "linux", test))]
impl AppleGpuMemory {
    fn used_bytes(&self) -> Option<u64> {
        match (self.user_resident, self.kernel_resident) {
            (None, None) => None,
            (user, kernel) => Some(user.unwrap_or(0).saturating_add(kernel.unwrap_or(0))),
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_apple_gpu_memory(text: &str) -> AppleGpuMemory {
    let mut memory = AppleGpuMemory::default();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        match key {
            "user_resident" => memory.user_resident = value.parse().ok(),
            "kernel_resident" => memory.kernel_resident = value.parse().ok(),
            _ => {}
        }
    }
    memory
}

/// Utilisation rate from two cumulative `busy_ns` samples. `busy_ns` is
/// already utilisation-weighted, so the fraction of wall time it covered is
/// the percentage. A backwards counter means a driver rebind; a zero window
/// would divide by zero. Both return None.
#[cfg(any(target_os = "linux", test))]
fn agx_util_from_counter(
    previous_ns: u64,
    current_ns: u64,
    elapsed: std::time::Duration,
) -> Option<f32> {
    let elapsed_ns = elapsed.as_nanos();
    if current_ns < previous_ns || elapsed_ns == 0 {
        return None;
    }
    let delta_ns = (current_ns - previous_ns) as u128;
    Some(((delta_ns as f64 * 100.0) / elapsed_ns as f64).clamp(0.0, 100.0) as f32)
}

/// Time-based EMA (tau = 2 s): the firmware publishes `busy_ns` about once
/// a second, so a raw rate would alternate between zero and a spike at
/// faster refresh rates.
#[cfg(any(target_os = "linux", test))]
fn smooth_agx_util(previous: Option<f32>, instant: f32, elapsed: std::time::Duration) -> f32 {
    const TAU_SECS: f64 = 2.0;
    match previous {
        None => instant,
        Some(prev) => {
            let alpha = 1.0 - (-elapsed.as_secs_f64() / TAU_SECS).exp();
            (prev as f64 + alpha * (instant as f64 - prev as f64)) as f32
        }
    }
}

/// Apple GPU model from the device-tree compatible string, e.g.
/// `"apple,agx-t8103"` → `"Apple AGX T8103"`. Returns None when the node
/// isn't an AGX GPU, so the caller can fall back to PCI-ID matching.
#[cfg(any(target_os = "linux", test))]
fn apple_gpu_name(device_path: &std::path::Path) -> Option<String> {
    let compatible = std::fs::read(device_path.join("of_node/compatible")).ok()?;
    parse_apple_compatible(&compatible)
}

/// True for any Apple device-tree node (an `apple,` entry in its compatible
/// list) or a device bound to an Apple driver. Used to hide Apple's
/// non-GPU DRM devices without touching other PCI-less GPUs.
#[cfg(any(target_os = "linux", test))]
fn is_apple_platform_device(device_path: &std::path::Path) -> bool {
    let compatible = std::fs::read(device_path.join("of_node/compatible")).unwrap_or_default();
    compatible_is_apple(&compatible)
        || linux_driver_name(device_path).is_some_and(|d| d.starts_with("apple"))
}

#[cfg(any(target_os = "linux", test))]
fn compatible_is_apple(compatible: &[u8]) -> bool {
    compatible
        .split(|&b| b == 0)
        .any(|entry| entry.starts_with(b"apple,"))
}

#[cfg(any(target_os = "linux", test))]
fn parse_apple_compatible(compatible: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(compatible).ok()?;
    let first = text.split('\0').find(|s| !s.is_empty())?;
    let soc = first.strip_prefix("apple,agx-").or_else(|| {
        first
            .strip_prefix("apple,")
            .and_then(|s| s.strip_suffix("-gpu"))
    })?;
    Some(format!("Apple AGX {}", soc.to_ascii_uppercase()))
}

/// Basename of the driver symlink for a DRM device (`asahi`, `amdgpu`, …).
#[cfg(any(target_os = "linux", test))]
fn linux_driver_name(device_path: &std::path::Path) -> Option<String> {
    std::fs::read_link(device_path.join("driver"))
        .ok()?
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Advance one Apple GPU's `busy_ns` baseline and return the utilisation
/// to show this tick. `refresh()` rebuilds every device from the discovery
/// copy, so a tick that computes no new rate must still return the last
/// smoothed value, or the reading blanks between samples.
#[cfg(any(target_os = "linux", test))]
fn agx_step(state: &mut Option<AgxState>, busy_ns: u64, now: std::time::Instant) -> Option<f32> {
    let st = state.get_or_insert(AgxState {
        last_busy_ns: busy_ns,
        last_at: now,
        smoothed_pct: None,
    });

    // Counter reset (driver rebind, firmware restart): rebase without
    // inventing a rate. `busy_ns` is monotonic otherwise.
    if busy_ns < st.last_busy_ns {
        st.last_busy_ns = busy_ns;
        st.last_at = now;
        return st.smoothed_pct;
    }

    let elapsed = now.saturating_duration_since(st.last_at);
    // Legacy counters publish about once a second. A shorter window would
    // divide a one-second delta by almost nothing and pin the reading at
    // 100%; keep the old baseline so the next full window covers it all.
    if elapsed < std::time::Duration::from_millis(900) {
        return st.smoothed_pct;
    }

    if let Some(instant) = agx_util_from_counter(st.last_busy_ns, busy_ns, elapsed) {
        st.smoothed_pct = Some(smooth_agx_util(st.smoothed_pct, instant, elapsed));
        st.last_busy_ns = busy_ns;
        st.last_at = now;
    }
    st.smoothed_pct
}

#[cfg(target_os = "linux")]
fn refresh_apple(
    dev: &mut GpuTick,
    card_idx: usize,
    state: &mut Option<AgxState>,
    now: std::time::Instant,
) {
    let device_path = drm_device_path(card_idx);
    let Some(stats) = std::fs::read_to_string(device_path.join("agx_stats"))
        .ok()
        .map(|text| parse_agx_stats(&text))
    else {
        // Kernels without the linux-aurora export (including upstream
        // Asahi), or `asahi.stats_export=0`: keep the device visible but
        // say why there is no live figure.
        dev.live_data_hint = Some(HINT_LINUX_APPLE_NO_AGX.into());
        return;
    };
    // `agx_stats` exists, so discovery's "needs agx_stats" hint is wrong
    // from here on, even on ticks with no new utilisation sample.
    dev.live_data_hint = None;

    if let Some(power_mw) = stats.power_mw {
        dev.power_w = Some(power_mw as f32 / 1000.0);
    }
    if let Ok(text) = std::fs::read_to_string(device_path.join("gpu_memory")) {
        if let Some(used) = parse_apple_gpu_memory(&text).used_bytes() {
            dev.vram_used_bytes = Some(used);
        }
    }

    // Qualified firmwares expose the percentages directly, including the
    // renderer/tiler split the GPU tab already knows how to draw.
    if let Some(device_pct) = stats.util_device_pct {
        dev.util_pct = Some(device_pct.clamp(0.0, 100.0));
        dev.renderer_util_pct = stats.util_renderer_pct.map(|v| v.clamp(0.0, 100.0));
        dev.tiler_util_pct = stats.util_tiler_pct.map(|v| v.clamp(0.0, 100.0));
        return;
    }

    match stats.busy_ns {
        Some(busy_ns) => dev.util_pct = agx_step(state, busy_ns, now),
        // A `stale` counter for one tick keeps the last reading; a firmware
        // with no counter at all gets the hint.
        None => match state.as_ref().and_then(|st| st.smoothed_pct) {
            Some(pct) => dev.util_pct = Some(pct),
            None => dev.live_data_hint = Some(HINT_LINUX_APPLE_NO_BUSY.into()),
        },
    }
}

/// Parse the DRM card number out of a `/sys/class/drm` entry name.
/// `"card0" -> 0`, `"card12" -> 12`. Connector nodes (`"card0-HDMI-A-1"`)
/// and render nodes (`"renderD128"`) return `None`.
#[cfg(any(target_os = "linux", test))]
fn parse_card_index(name: &str) -> Option<u32> {
    name.strip_prefix("card")?.parse::<u32>().ok()
}

/// sysfs device directory for a given DRM card number. Centralized so the
/// card-number → path mapping is exercised by tests (issue #15: this must
/// follow the device's real card, not its position in the discovery list).
#[cfg(any(target_os = "linux", test))]
fn drm_device_path(card_idx: usize) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("/sys/class/drm/card{}/device", card_idx))
}

// ── AMDGPU sysfs helpers (linux | test for fixture-driven tests) ────────

/// Whether an amdgpu device borrows system memory as its main memory.
///
/// Every amdgpu device has a system-memory pool (GTT), so its size alone
/// can't tell: a desktop card with 8 GB in a 64 GB machine has a pool larger
/// than its own memory. Newer kernels give built-in GPUs a `uma` directory;
/// for older ones a carve-out this small next to a pool this large is not a
/// card anyone sells.
#[cfg(any(target_os = "linux", test))]
fn is_integrated_amdgpu(has_uma_dir: bool, vram: u64, shared: u64) -> bool {
    const SMALL_CARVE_OUT: u64 = 2 * 1024 * 1024 * 1024;
    has_uma_dir || (vram > 0 && vram <= SMALL_CARVE_OUT && shared >= vram.saturating_mul(4))
}

/// Read a single u64 from `path` (whitespace-trimmed). Pure file IO so
/// tests can drive it from a tempdir.
#[cfg(any(target_os = "linux", test))]
fn read_amdgpu_vram_bytes(path: &std::path::Path) -> Option<u64> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

/// AMDGPU exposes hwmon as `device/hwmon/hwmonN/`. Picks the first
/// `hwmon*` subdir; that's the AMDGPU-managed one (other hwmon
/// instances live under different parents).
#[cfg(any(target_os = "linux", test))]
fn find_amdgpu_hwmon_dir(device_path: &std::path::Path) -> Option<std::path::PathBuf> {
    let hwmon_root = device_path.join("hwmon");
    let entries = std::fs::read_dir(&hwmon_root).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("hwmon") {
            return Some(entry.path());
        }
    }
    None
}

/// Read `temp1_input` (millicelsius) and convert to °C. amdgpu units are
/// stable across all kernels we care about.
#[cfg(any(target_os = "linux", test))]
fn read_hwmon_temp_c(path: &std::path::Path) -> Option<f32> {
    let raw: i64 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    Some(raw as f32 / 1000.0)
}

/// Read `power1_average` (microwatts) and convert to W. May read 0 when
/// the GPU is asleep — propagate as Some(0.0), the UI handles it.
#[cfg(any(target_os = "linux", test))]
fn read_hwmon_power_w(path: &std::path::Path) -> Option<f32> {
    let raw: u64 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    Some(raw as f32 / 1_000_000.0)
}

#[cfg(target_os = "macos")]
fn parse_vram_string(s: &str) -> Option<u64> {
    // "16 GB" / "8192 MB" / "1024"
    let parts: Vec<&str> = s.split_whitespace().collect();
    let n: f64 = parts.first()?.parse().ok()?;
    let mult: u64 = match parts.get(1).map(|s| s.to_ascii_uppercase()).as_deref() {
        Some("GB") => 1024 * 1024 * 1024,
        Some("MB") => 1024 * 1024,
        Some("KB") => 1024,
        _ => 1,
    };
    Some((n * mult as f64) as u64)
}

/// Strip macOS SPDisplays localization-key prefixes ("sppci_vendor_Apple" →
/// "Apple", "0x10de" → "10de"). Pulled out so it's testable without spawning
/// `system_profiler`.
#[cfg(target_os = "macos")]
fn strip_macos_vendor_key(s: &str) -> String {
    s.strip_prefix("sppci_vendor_")
        .unwrap_or(s)
        .trim_start_matches("0x")
        .to_string()
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn vram_string_handles_units() {
        assert_eq!(parse_vram_string("16 GB"), Some(16 * 1024 * 1024 * 1024));
        assert_eq!(parse_vram_string("8192 MB"), Some(8192 * 1024 * 1024));
        assert_eq!(parse_vram_string("512 KB"), Some(512 * 1024));
        // Lowercase units are folded.
        assert_eq!(parse_vram_string("4 gb"), Some(4 * 1024 * 1024 * 1024));
        // Decimals.
        assert_eq!(
            parse_vram_string("1.5 GB"),
            Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vram_string_no_unit_treated_as_bytes() {
        assert_eq!(parse_vram_string("1024"), Some(1024));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vram_string_garbage_returns_none() {
        assert_eq!(parse_vram_string(""), None);
        assert_eq!(parse_vram_string("not a number"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn strips_sppci_vendor_prefix() {
        assert_eq!(strip_macos_vendor_key("sppci_vendor_Apple"), "Apple");
        assert_eq!(strip_macos_vendor_key("sppci_vendor_AMD"), "AMD");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn strips_hex_vendor_id() {
        assert_eq!(strip_macos_vendor_key("0x10de"), "10de");
        assert_eq!(strip_macos_vendor_key("0x1002"), "1002");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn passes_through_unknown_format() {
        assert_eq!(strip_macos_vendor_key("Apple"), "Apple");
        assert_eq!(strip_macos_vendor_key("NVIDIA Corp"), "NVIDIA Corp");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn parses_real_perf_stats_line() {
        // Captured verbatim from `ioreg -r -d 1 -w 0 -c IOAccelerator` on M3 Pro.
        let sample = r#"
+-o AGXAcceleratorG15X  <class AGXAcceleratorG15X, id 0x100000481, ...>
    {
      "model" = "Apple M3 Pro"
      "PerformanceStatistics" = {"In use system memory (driver)"=0,"Alloc system memory"=16749051904,"Tiler Utilization %"=7,"recoveryCount"=0,"lastRecoveryTime"=0,"Renderer Utilization %"=11,"TiledSceneBytes"=1441792,"Device Utilization %"=16,"SplitSceneCount"=0,"Allocated PB Size"=89915392,"In use system memory"=568164352}
    }
        "#;
        let stats = parse_ioreg_perf_stats(sample);
        assert_eq!(stats.len(), 1);
        let s = &stats[0];
        assert_eq!(s.device_util_pct as i32, 16);
        assert_eq!(s.renderer_util_pct as i32, 11);
        assert_eq!(s.tiler_util_pct as i32, 7);
        assert_eq!(s.in_use_system_memory, 568_164_352);
        assert_eq!(s.alloc_system_memory, 16_749_051_904);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn handles_multiple_accelerators() {
        let sample = r#"
+-o A
    "PerformanceStatistics" = {"Device Utilization %"=10,"In use system memory"=100}
+-o B
    "PerformanceStatistics" = {"Device Utilization %"=90,"In use system memory"=200}
        "#;
        let stats = parse_ioreg_perf_stats(sample);
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].device_util_pct as i32, 10);
        assert_eq!(stats[1].device_util_pct as i32, 90);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pulls_last_submission_pid_from_agc_info() {
        let sample = r#"
+-o AGXAcceleratorG15X
    "AGCInfo" = {"fLastSubmissionPID"=373,"fSubmissionsSinceLastCheck"=0,"fBusyCount"=0}
    "PerformanceStatistics" = {"Device Utilization %"=42,"In use system memory"=100}
        "#;
        let stats = parse_ioreg_perf_stats(sample);
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].last_submission_pid, Some(373));
        assert_eq!(stats[0].device_util_pct as i32, 42);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn missing_agc_info_leaves_pid_none() {
        // Block has PerfStats but no AGCInfo line.
        let sample = r#"
+-o AGX
    "PerformanceStatistics" = {"Device Utilization %"=10}
        "#;
        let stats = parse_ioreg_perf_stats(sample);
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].last_submission_pid, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn agc_info_attribution_aligns_per_block() {
        // Only the second block has AGCInfo; ensure it lands on the
        // right device, not the first.
        let sample = r#"
+-o A
    "PerformanceStatistics" = {"Device Utilization %"=10}
+-o B
    "AGCInfo" = {"fLastSubmissionPID"=999}
    "PerformanceStatistics" = {"Device Utilization %"=90}
        "#;
        let stats = parse_ioreg_perf_stats(sample);
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].last_submission_pid, None);
        assert_eq!(stats[1].last_submission_pid, Some(999));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn no_perf_stats_yields_empty_vec() {
        assert!(parse_ioreg_perf_stats("nothing useful here").is_empty());
        assert!(parse_ioreg_perf_stats("").is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn missing_fields_default_to_zero() {
        let sample = r#""PerformanceStatistics" = {"Device Utilization %"=42}"#;
        let stats = parse_ioreg_perf_stats(sample);
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].device_util_pct as i32, 42);
        assert_eq!(stats[0].renderer_util_pct, 0.0);
        assert_eq!(stats[0].in_use_system_memory, 0);
    }

    // ── DRM card-number mapping (issue #15) ── host-agnostic ──────────────

    use super::{drm_device_path, parse_card_index};

    #[test]
    fn parses_card_number_from_drm_entry() {
        assert_eq!(parse_card_index("card0"), Some(0));
        assert_eq!(parse_card_index("card1"), Some(1));
        assert_eq!(parse_card_index("card12"), Some(12));
    }

    #[test]
    fn rejects_connector_and_render_nodes() {
        // Connector nodes and render nodes must not be read as cards.
        assert_eq!(parse_card_index("card0-HDMI-A-1"), None);
        assert_eq!(parse_card_index("card1-DP-2"), None);
        assert_eq!(parse_card_index("renderD128"), None);
        assert_eq!(parse_card_index("card"), None);
        assert_eq!(parse_card_index("controlD64"), None);
    }

    #[test]
    fn device_path_follows_the_real_card_number() {
        // The discrete GPU on a hybrid host is card1, not the position-0
        // card0 — the live-metrics path must address card1 (issue #15).
        assert_eq!(
            drm_device_path(1),
            std::path::PathBuf::from("/sys/class/drm/card1/device")
        );
        assert_eq!(
            drm_device_path(0),
            std::path::PathBuf::from("/sys/class/drm/card0/device")
        );
    }

    // ── AMDGPU sysfs helpers ── exercised on any host via tempfile ────────

    use super::{
        find_amdgpu_hwmon_dir, read_amdgpu_vram_bytes, read_hwmon_power_w, read_hwmon_temp_c,
    };
    use std::fs;

    #[test]
    fn amdgpu_vram_parses_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mem_info_vram_total");
        fs::write(&path, "17163091968\n").unwrap();
        assert_eq!(read_amdgpu_vram_bytes(&path), Some(17_163_091_968));
    }

    #[test]
    fn amdgpu_vram_missing_file_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_amdgpu_vram_bytes(&dir.path().join("missing")), None);
    }

    #[test]
    fn amdgpu_vram_garbage_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mem_info_vram_total");
        fs::write(&path, "not a number").unwrap();
        assert_eq!(read_amdgpu_vram_bytes(&path), None);
    }

    #[test]
    fn finds_first_hwmon_subdir() {
        let dir = tempfile::tempdir().unwrap();
        let hwmon0 = dir.path().join("hwmon").join("hwmon3");
        fs::create_dir_all(&hwmon0).unwrap();
        let found = find_amdgpu_hwmon_dir(dir.path()).unwrap();
        assert_eq!(found, hwmon0);
    }

    #[test]
    fn skips_non_hwmon_entries_in_hwmon_dir() {
        let dir = tempfile::tempdir().unwrap();
        // Some kernels stash a `subsystem` symlink in here too.
        fs::create_dir_all(dir.path().join("hwmon").join("hwmon2")).unwrap();
        let found = find_amdgpu_hwmon_dir(dir.path()).unwrap();
        assert!(found
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("hwmon"));
    }

    #[test]
    fn no_hwmon_dir_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(find_amdgpu_hwmon_dir(dir.path()), None);
    }

    #[test]
    fn hwmon_temp_converts_millicelsius() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("temp1_input");
        fs::write(&path, "65500\n").unwrap();
        assert_eq!(read_hwmon_temp_c(&path), Some(65.5));
    }

    #[test]
    fn hwmon_power_converts_microwatts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("power1_average");
        fs::write(&path, "85000000\n").unwrap();
        assert_eq!(read_hwmon_power_w(&path), Some(85.0));
    }

    #[test]
    fn hwmon_power_zero_passes_through() {
        // GPU asleep — driver returns 0 µW, not "missing".
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("power1_average");
        fs::write(&path, "0\n").unwrap();
        assert_eq!(read_hwmon_power_w(&path), Some(0.0));
    }

    // ── Apple AGX (linux-aurora) ──────────────────────────────────────

    use super::{
        agx_step, agx_util_from_counter, apple_gpu_name, compatible_is_apple,
        is_apple_platform_device, parse_agx_stats, parse_apple_compatible, parse_apple_gpu_memory,
        smooth_agx_util, AppleGpuMemory,
    };
    use std::time::Duration;

    #[test]
    fn parses_legacy_agx_stats() {
        // Captured shape from a linux-aurora kernel on Apple Silicon.
        let sample = "\
busy_ns 1049660736865
jobs 1083618
pstate 1
power_mw 87
util1 27
util2 27
util3 23
util4 36
temperature_raw 2591
temperature_scale 1
";
        let stats = parse_agx_stats(sample);
        assert_eq!(stats.busy_ns, Some(1_049_660_736_865));
        assert_eq!(stats.power_mw, Some(87));
        // Legacy util1..util4 are raw and chip-specific; only busy_ns drives
        // the derived percentage on this firmware.
        assert_eq!(stats.util_device_pct, None);
    }

    #[test]
    fn parses_qualified_agx_stats() {
        let sample = "\
utilisation_status valid
util_tiler_percent 23
util_renderer_percent 27
util_device_percent 36
pstate_status valid
pstate 6
busy_ns 11254437730
power_mw unsupported
temperature_raw unsupported
";
        let stats = parse_agx_stats(sample);
        assert_eq!(stats.util_device_pct, Some(36.0));
        assert_eq!(stats.util_renderer_pct, Some(27.0));
        assert_eq!(stats.util_tiler_pct, Some(23.0));
        assert_eq!(stats.busy_ns, Some(11_254_437_730));
        // Status words are not numbers and must not become zero readings.
        assert_eq!(stats.power_mw, None);
    }

    #[test]
    fn stale_agx_utilisation_is_absent() {
        let sample = "\
utilisation_status stale
util_device_percent unsupported
busy_ns stale
";
        let stats = parse_agx_stats(sample);
        assert_eq!(stats.util_device_pct, None);
        assert_eq!(stats.busy_ns, None);
    }

    #[test]
    fn sums_apple_resident_memory() {
        let sample = "\
user_committed 1000
user_resident 400
kernel_resident 600
limit 0
client_limit 0
refused 0
user_kept 0
";
        assert_eq!(parse_apple_gpu_memory(sample).used_bytes(), Some(1000));
        assert_eq!(
            parse_apple_gpu_memory(sample),
            AppleGpuMemory {
                user_resident: Some(400),
                kernel_resident: Some(600),
            }
        );
    }

    #[test]
    fn apple_memory_missing_pool_still_sums_the_other() {
        assert_eq!(
            parse_apple_gpu_memory("user_resident 512\n").used_bytes(),
            Some(512)
        );
        assert_eq!(parse_apple_gpu_memory("").used_bytes(), None);
    }

    #[test]
    fn derives_agx_utilisation_from_busy_counter() {
        // 500 ms of weighted busy time over a 1 s window.
        assert_eq!(
            agx_util_from_counter(0, 500_000_000, Duration::from_secs(1)),
            Some(50.0)
        );
        // A counter glitch cannot push the bar past 100 %.
        assert_eq!(
            agx_util_from_counter(0, 2_000_000_000, Duration::from_secs(1)),
            Some(100.0)
        );
        // Backwards counter = driver rebind; zero window = divide by zero.
        assert_eq!(agx_util_from_counter(10, 5, Duration::from_secs(1)), None);
        assert_eq!(agx_util_from_counter(0, 0, Duration::ZERO), None);
    }

    #[test]
    fn agx_ema_starts_at_first_sample_and_decays() {
        assert_eq!(smooth_agx_util(None, 40.0, Duration::from_secs(1)), 40.0);
        // alpha = 1 - e^(-2/2) at tau = 2 s: about 63 % of the way to zero.
        let after_idle = smooth_agx_util(Some(100.0), 0.0, Duration::from_secs(2));
        assert!((after_idle - 36.8).abs() < 0.1);
    }

    #[test]
    fn names_apple_gpu_from_compatible() {
        assert_eq!(
            parse_apple_compatible(b"apple,agx-t8103\0apple,agx-g13g\0"),
            Some("Apple AGX T8103".into())
        );
        assert_eq!(
            parse_apple_compatible(b"apple,t6020-gpu\0"),
            Some("Apple AGX T6020".into())
        );
        assert_eq!(parse_apple_compatible(b"brcm,bcm2711\0"), None);
        assert_eq!(parse_apple_compatible(b""), None);
    }

    #[test]
    fn agx_step_keeps_the_reading_between_samples() {
        let t0 = std::time::Instant::now();
        let mut state = None;
        // First sample only sets the baseline.
        assert_eq!(agx_step(&mut state, 0, t0), None);
        // Inside the 900 ms window there is nothing to show yet.
        assert_eq!(
            agx_step(&mut state, 100_000_000, t0 + Duration::from_millis(500)),
            None
        );
        // A full window: 500 ms busy over 1 s.
        let first = agx_step(&mut state, 500_000_000, t0 + Duration::from_secs(1)).unwrap();
        assert!((first - 50.0).abs() < 0.01, "got {first}");
        // A faster tick inside the next window keeps the reading instead of
        // blanking it (refresh rebuilds the device every tick).
        assert_eq!(
            agx_step(&mut state, 600_000_000, t0 + Duration::from_millis(1500)),
            Some(first)
        );
        // A counter reset rebases and still shows the last value.
        assert_eq!(
            agx_step(&mut state, 10, t0 + Duration::from_secs(2)),
            Some(first)
        );
    }

    #[test]
    fn only_apple_platform_nodes_count_as_apple() {
        assert!(compatible_is_apple(b"apple,display-subsystem\0"));
        assert!(compatible_is_apple(b"vendor,thing\0apple,t6020-dcp\0"));
        assert!(!compatible_is_apple(b"brcm,bcm2711-vc5\0"));
        assert!(!compatible_is_apple(
            b"rockchip,rk3588-mali\0arm,mali-valhall-csf\0"
        ));
        assert!(!compatible_is_apple(b""));

        let dir = tempfile::tempdir().unwrap();
        let of_node = dir.path().join("of_node");
        std::fs::create_dir_all(&of_node).unwrap();
        std::fs::write(of_node.join("compatible"), b"brcm,bcm2711-v3d\0").unwrap();
        assert!(!is_apple_platform_device(dir.path()));
        std::fs::write(of_node.join("compatible"), b"apple,display-subsystem\0").unwrap();
        assert!(is_apple_platform_device(dir.path()));
    }

    #[test]
    fn reads_apple_name_from_fixture_device_tree() {
        let dir = tempfile::tempdir().unwrap();
        let of_node = dir.path().join("of_node");
        std::fs::create_dir_all(&of_node).unwrap();
        std::fs::write(of_node.join("compatible"), b"apple,agx-t6020\0").unwrap();
        assert_eq!(apple_gpu_name(dir.path()), Some("Apple AGX T6020".into()));
        assert_eq!(apple_gpu_name(&dir.path().join("missing")), None);
    }
}
