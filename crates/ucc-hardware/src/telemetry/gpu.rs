// SPDX-License-Identifier: GPL-3.0-or-later
//! GPU sysfs readers (Intel `i915`/`xe`, AMD `hwmon`, NVIDIA D3cold cadence) (`M7.2`, `M7.5`).

use crate::cpu::parse_cpu_range_list;
use crate::nvml::NVIDIA_PCI_VENDOR_ID;
use crate::traits::Sysfs;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Hardware vendor for integrated/discrete GPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum GpuVendor {
    Intel,
    Amd,
    Nvidia,
    #[default]
    Unknown,
}

impl GpuVendor {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Intel => "intel",
            Self::Amd => "amd",
            Self::Nvidia => "nvidia",
            Self::Unknown => "unknown",
        }
    }
}

/// Option-typed integrated GPU telemetry snapshot (`None` when a sensor is absent).
#[derive(Debug, Clone)]
pub struct IGpuSnapshot {
    pub vendor: GpuVendor,
    pub bdf: Option<String>,
    pub temp_c: Option<f64>,
    pub core_freq_mhz: Option<f64>,
    pub max_core_freq_mhz: Option<f64>,
    pub power_w: Option<f64>,
    pub collected_at: Instant,
}

/// Option-typed discrete GPU telemetry snapshot (`None` when sleeping or sensor unavailable).
#[derive(Debug, Clone)]
pub struct DGpuSnapshot {
    pub vendor: GpuVendor,
    pub bdf: Option<String>,
    pub is_sleeping: bool,
    pub from_cache: bool,
    pub d0_metrics_usage: bool,
    pub temp_c: Option<f64>,
    pub core_freq_mhz: Option<f64>,
    pub max_core_freq_mhz: Option<f64>,
    pub vram_freq_mhz: Option<f64>,
    pub power_w: Option<f64>,
    pub default_power_limit_w: Option<f64>,
    pub max_power_limit_w: Option<f64>,
    pub enforced_power_limit_w: Option<f64>,
    pub compute_util_pct: Option<u32>,
    pub memory_util_pct: Option<u32>,
    pub vram_used_mib: Option<u64>,
    pub vram_total_mib: Option<u64>,
    pub perf_limit_reason: Option<String>,
    pub encoder_util_pct: Option<u32>,
    pub decoder_util_pct: Option<u32>,
    pub current_pstate: Option<u32>,
    pub gr_clock_offset_mhz: Option<i32>,
    pub mem_clock_offset_mhz: Option<i32>,
    pub core_voltage_mv: Option<u32>,
    pub collected_at: Instant,
}

impl DGpuSnapshot {
    pub fn empty(
        vendor: GpuVendor,
        bdf: Option<String>,
        is_sleeping: bool,
        d0_metrics_usage: bool,
        now: Instant,
    ) -> Self {
        Self {
            vendor,
            bdf,
            is_sleeping,
            from_cache: false,
            d0_metrics_usage,
            temp_c: None,
            core_freq_mhz: None,
            max_core_freq_mhz: None,
            vram_freq_mhz: None,
            power_w: None,
            default_power_limit_w: None,
            max_power_limit_w: None,
            enforced_power_limit_w: None,
            compute_util_pct: None,
            memory_util_pct: None,
            vram_used_mib: None,
            vram_total_mib: None,
            perf_limit_reason: None,
            encoder_util_pct: None,
            decoder_util_pct: None,
            current_pstate: None,
            gr_clock_offset_mhz: None,
            mem_clock_offset_mhz: None,
            core_voltage_mv: None,
            collected_at: now,
        }
    }

    pub fn sleeping_nvidia(bdf: Option<String>, now: Instant) -> Self {
        Self::empty(GpuVendor::Nvidia, bdf, true, false, now)
    }
}

fn read_i64(sysfs: &dyn Sysfs, path: &Path) -> Option<i64> {
    let mut parsed = None;
    sysfs
        .read_with_str(path, &mut |s| parsed = s.trim().parse::<i64>().ok())
        .ok()?;
    parsed
}

/// Parses `PCI_SLOT_NAME=<bdf>` from a sysfs `uevent` file.
pub fn read_pci_slot_name(sysfs: &dyn Sysfs, uevent_path: &Path) -> Option<String> {
    let content = sysfs.read(uevent_path).ok()?;
    for line in content.lines() {
        if let Some(bdf) = line.trim().strip_prefix("PCI_SLOT_NAME=") {
            let trimmed = bdf.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_max_amd_freq_mhz(content: &str) -> Option<f64> {
    let mut best: Option<f64> = None;
    for token in content.split(|c: char| !c.is_ascii_alphanumeric()) {
        let bytes = token.as_bytes();
        if bytes.len() <= 3 {
            continue;
        }
        let split_at = bytes.len() - 3;
        if bytes[split_at..].eq_ignore_ascii_case(b"mhz") {
            if let Ok(mhz) = token[..split_at].parse::<f64>() {
                if mhz.is_finite() && mhz > 0.0 {
                    best = Some(best.map_or(mhz, |prev| prev.max(mhz)));
                }
            }
        }
    }
    best
}

fn read_intel_freq_pair(sysfs: &dyn Sysfs, act_path: &Path, cur_path: &Path) -> Option<f64> {
    // Intel xe/i915 drops `act_freq` to 0 during brief RC6 C-state idle windows while
    // `cur_freq` still reflects the requested active clock; fall back to `cur_freq` when > 0.
    let raw_act = read_i64(sysfs, act_path).filter(|&v| v >= 0);
    if let Some(v) = raw_act {
        if v > 0 {
            return Some(v as f64);
        }
    }
    if let Some(cur) = read_i64(sysfs, cur_path).filter(|&v| v > 0) {
        return Some(cur as f64);
    }
    raw_act.map(|v| v as f64)
}

fn read_intel_freq_from_dirs(
    sysfs: &dyn Sysfs,
    dirs: &[PathBuf],
    act_name: &str,
    cur_name: &str,
    max_name: &str,
) -> (Option<f64>, Option<f64>) {
    let mut best_cur: Option<f64> = None;
    let mut best_max: Option<f64> = None;
    for dir in dirs {
        if let Some(f) = read_intel_freq_pair(sysfs, &dir.join(act_name), &dir.join(cur_name)) {
            best_cur = Some(best_cur.map_or(f, |prev| prev.max(f)));
        }
        if let Some(m) = read_i64(sysfs, &dir.join(max_name))
            .filter(|&v| v >= 0)
            .map(|v| v as f64)
        {
            best_max = Some(best_max.map_or(m, |prev| prev.max(m)));
        }
    }
    (best_cur, best_max)
}

fn is_numbered_subdir(path: &Path, prefix: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            name.len() > prefix.len()
                && name.starts_with(prefix)
                && name[prefix.len()..].bytes().all(|b| b.is_ascii_digit())
        })
}

/// Reads Intel iGPU frequency, max frequency, and strictly per-GPU hwmon sensors (`i915` or `xe`).
/// Never substitutes CPU package temperature for GPU temperature (`M7.2`).
pub fn read_intel_igpu_sysfs(sysfs: &dyn Sysfs, card_dir: &Path, now: Instant) -> IGpuSnapshot {
    // 1. Multi-GT i915 (`cardN/gt/gt*/rps_*_freq_mhz`)
    let mut i915_gt_dirs: Vec<PathBuf> = sysfs
        .read_dir(&card_dir.join("gt"))
        .unwrap_or_default()
        .into_iter()
        .filter(|p| is_numbered_subdir(p, "gt"))
        .collect();
    i915_gt_dirs.sort();
    if i915_gt_dirs.is_empty() {
        let gt0 = card_dir.join("gt/gt0");
        if sysfs.exists(&gt0.join("rps_act_freq_mhz"))
            || sysfs.exists(&gt0.join("rps_cur_freq_mhz"))
            || sysfs.exists(&gt0.join("rps_RP0_freq_mhz"))
        {
            i915_gt_dirs.push(gt0);
        }
    }

    let (mut core_freq_mhz, mut max_core_freq_mhz) = if !i915_gt_dirs.is_empty() {
        read_intel_freq_from_dirs(
            sysfs,
            &i915_gt_dirs,
            "rps_act_freq_mhz",
            "rps_cur_freq_mhz",
            "rps_RP0_freq_mhz",
        )
    } else {
        (None, None)
    };

    // 2. Legacy single-GT i915 (`cardN/gt_*_freq_mhz`)
    if core_freq_mhz.is_none() && max_core_freq_mhz.is_none() {
        let legacy_act = card_dir.join("gt_act_freq_mhz");
        let legacy_cur = card_dir.join("gt_cur_freq_mhz");
        let legacy_max = card_dir.join("gt_RP0_freq_mhz");
        core_freq_mhz = read_intel_freq_pair(sysfs, &legacy_act, &legacy_cur);
        max_core_freq_mhz = read_i64(sysfs, &legacy_max)
            .filter(|&v| v >= 0)
            .map(|v| v as f64);
    }

    // 3. Multi-tile/multi-GT xe (`cardN/device/tile*/gt*/freq0/*_freq`)
    if core_freq_mhz.is_none() && max_core_freq_mhz.is_none() {
        let mut xe_freq_dirs = Vec::new();
        let mut tile_dirs: Vec<PathBuf> = sysfs
            .read_dir(&card_dir.join("device"))
            .unwrap_or_default()
            .into_iter()
            .filter(|p| is_numbered_subdir(p, "tile"))
            .collect();
        tile_dirs.sort();
        for tile in tile_dirs {
            let mut gts: Vec<PathBuf> = sysfs
                .read_dir(&tile)
                .unwrap_or_default()
                .into_iter()
                .filter(|p| is_numbered_subdir(p, "gt"))
                .collect();
            gts.sort();
            for gt in gts {
                xe_freq_dirs.push(gt.join("freq0"));
            }
        }
        if xe_freq_dirs.is_empty() {
            xe_freq_dirs.push(card_dir.join("device/tile0/gt0/freq0"));
        }
        let (xe_cur, xe_max) =
            read_intel_freq_from_dirs(sysfs, &xe_freq_dirs, "act_freq", "cur_freq", "rp0_freq");
        core_freq_mhz = xe_cur;
        max_core_freq_mhz = xe_max;
    }

    let mut temp_c = None;
    let mut power_w = None;

    if let Ok(mut hwmons) = sysfs.read_dir(&card_dir.join("device/hwmon")) {
        hwmons.sort();
        for h in hwmons {
            if temp_c.is_none() {
                if let Some(t) =
                    read_i64(sysfs, &h.join("temp1_input")).filter(|&v| (0..=150_000).contains(&v))
                {
                    temp_c = Some(t as f64 / 1000.0);
                }
            }
            if power_w.is_none() {
                let raw_uw = read_i64(sysfs, &h.join("power1_average"))
                    .filter(|&v| (0..=1_000_000_000).contains(&v))
                    .or_else(|| {
                        read_i64(sysfs, &h.join("power1_input"))
                            .filter(|&v| (0..=1_000_000_000).contains(&v))
                    });
                if let Some(uw) = raw_uw {
                    power_w = Some(uw as f64 / 1_000_000.0);
                }
            }
        }
    }

    let bdf = read_pci_slot_name(sysfs, &card_dir.join("device/uevent"));

    IGpuSnapshot {
        vendor: GpuVendor::Intel,
        bdf,
        temp_c,
        core_freq_mhz,
        max_core_freq_mhz,
        power_w,
        collected_at: now,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IntelGtFreqPaths {
    pub act: PathBuf,
    pub cur: PathBuf,
    pub max: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) enum IntelFreqLayout {
    I915MultiGt(Vec<IntelGtFreqPaths>),
    I915Legacy(IntelGtFreqPaths),
    Xe(Vec<IntelGtFreqPaths>),
}

fn build_intel_gt_freq_paths(
    dirs: &[PathBuf],
    act_name: &str,
    cur_name: &str,
    max_name: &str,
) -> Vec<IntelGtFreqPaths> {
    dirs.iter()
        .map(|dir| IntelGtFreqPaths {
            act: dir.join(act_name),
            cur: dir.join(cur_name),
            max: dir.join(max_name),
        })
        .collect()
}

fn read_intel_freq_from_paths(
    sysfs: &dyn Sysfs,
    gt_paths: &[IntelGtFreqPaths],
) -> (Option<f64>, Option<f64>) {
    let mut best_cur: Option<f64> = None;
    let mut best_max: Option<f64> = None;
    for gt in gt_paths {
        if let Some(f) = read_intel_freq_pair(sysfs, &gt.act, &gt.cur) {
            best_cur = Some(best_cur.map_or(f, |prev| prev.max(f)));
        }
        if let Some(m) = read_i64(sysfs, &gt.max)
            .filter(|&v| v >= 0)
            .map(|v| v as f64)
        {
            best_max = Some(best_max.map_or(m, |prev| prev.max(m)));
        }
    }
    (best_cur, best_max)
}

#[derive(Debug, Clone)]
pub(crate) struct IntelIGpuResolvedPaths {
    pub card_dir: PathBuf,
    pub local_cpulist_path: PathBuf,
    pub hwmon_dir_path: PathBuf,
    pub freq_layout: Option<IntelFreqLayout>,
    pub hwmon_temp_path: Option<PathBuf>,
    pub hwmon_power_path: Option<PathBuf>,
    pub hwmon_energy_path: Option<PathBuf>,
    pub(crate) hwmon_dir_existed: bool,
    pub bdf: Option<String>,
    pub vendor_ok: bool,
}

/// Resolves and caches per-card Intel iGPU sysfs paths while performing the first sample in a
/// single pass (including `energy1_input` in the same `device/hwmon` scan when power is absent).
pub(crate) fn resolve_and_read_intel_igpu(
    sysfs: &dyn Sysfs,
    card_dir: &Path,
    now: Instant,
) -> (IGpuSnapshot, Option<u64>, IntelIGpuResolvedPaths) {
    let mut freq_layout: Option<IntelFreqLayout> = None;

    // 1. Multi-GT i915 (`cardN/gt/gt*/rps_*_freq_mhz`)
    let mut i915_gt_dirs: Vec<PathBuf> = sysfs
        .read_dir(&card_dir.join("gt"))
        .unwrap_or_default()
        .into_iter()
        .filter(|p| is_numbered_subdir(p, "gt"))
        .collect();
    i915_gt_dirs.sort();
    if i915_gt_dirs.is_empty() {
        let gt0 = card_dir.join("gt/gt0");
        if sysfs.exists(&gt0.join("rps_act_freq_mhz"))
            || sysfs.exists(&gt0.join("rps_cur_freq_mhz"))
            || sysfs.exists(&gt0.join("rps_RP0_freq_mhz"))
        {
            i915_gt_dirs.push(gt0);
        }
    }

    let (mut core_freq_mhz, mut max_core_freq_mhz) = if !i915_gt_dirs.is_empty() {
        let gt_paths = build_intel_gt_freq_paths(
            &i915_gt_dirs,
            "rps_act_freq_mhz",
            "rps_cur_freq_mhz",
            "rps_RP0_freq_mhz",
        );
        let pair = read_intel_freq_from_paths(sysfs, &gt_paths);
        if pair.0.is_some() || pair.1.is_some() {
            freq_layout = Some(IntelFreqLayout::I915MultiGt(gt_paths));
        }
        pair
    } else {
        (None, None)
    };

    // 2. Legacy single-GT i915 (`cardN/gt_*_freq_mhz`)
    if core_freq_mhz.is_none() && max_core_freq_mhz.is_none() {
        let legacy = IntelGtFreqPaths {
            act: card_dir.join("gt_act_freq_mhz"),
            cur: card_dir.join("gt_cur_freq_mhz"),
            max: card_dir.join("gt_RP0_freq_mhz"),
        };
        core_freq_mhz = read_intel_freq_pair(sysfs, &legacy.act, &legacy.cur);
        max_core_freq_mhz = read_i64(sysfs, &legacy.max)
            .filter(|&v| v >= 0)
            .map(|v| v as f64);
        if core_freq_mhz.is_some() || max_core_freq_mhz.is_some() {
            freq_layout = Some(IntelFreqLayout::I915Legacy(legacy));
        }
    }

    // 3. Multi-tile/multi-GT xe (`cardN/device/tile*/gt*/freq0/*_freq`)
    if core_freq_mhz.is_none() && max_core_freq_mhz.is_none() {
        let mut xe_freq_dirs = Vec::new();
        let mut tile_dirs: Vec<PathBuf> = sysfs
            .read_dir(&card_dir.join("device"))
            .unwrap_or_default()
            .into_iter()
            .filter(|p| is_numbered_subdir(p, "tile"))
            .collect();
        tile_dirs.sort();
        for tile in tile_dirs {
            let mut gts: Vec<PathBuf> = sysfs
                .read_dir(&tile)
                .unwrap_or_default()
                .into_iter()
                .filter(|p| is_numbered_subdir(p, "gt"))
                .collect();
            gts.sort();
            for gt in gts {
                xe_freq_dirs.push(gt.join("freq0"));
            }
        }
        if xe_freq_dirs.is_empty() {
            xe_freq_dirs.push(card_dir.join("device/tile0/gt0/freq0"));
        }
        let xe_paths = build_intel_gt_freq_paths(&xe_freq_dirs, "act_freq", "cur_freq", "rp0_freq");
        let (xe_cur, xe_max) = read_intel_freq_from_paths(sysfs, &xe_paths);
        core_freq_mhz = xe_cur;
        max_core_freq_mhz = xe_max;
        if core_freq_mhz.is_some() || max_core_freq_mhz.is_some() {
            freq_layout = Some(IntelFreqLayout::Xe(xe_paths));
        }
    }

    let mut temp_c = None;
    let mut power_w = None;
    let mut energy_uj = None;
    let mut hwmon_temp_path = None;
    let mut hwmon_power_path = None;
    let mut hwmon_energy_path = None;
    let mut hwmon_dir_existed = false;

    if let Ok(mut hwmons) = sysfs.read_dir(&card_dir.join("device/hwmon")) {
        hwmon_dir_existed = true;
        hwmons.sort();
        for h in hwmons {
            if temp_c.is_none() {
                let t_path = h.join("temp1_input");
                if let Some(t) = read_i64(sysfs, &t_path).filter(|&v| (0..=150_000).contains(&v)) {
                    temp_c = Some(t as f64 / 1000.0);
                    hwmon_temp_path = Some(t_path);
                }
            }
            if power_w.is_none() {
                let avg_path = h.join("power1_average");
                if let Some(uw) =
                    read_i64(sysfs, &avg_path).filter(|&v| (0..=1_000_000_000).contains(&v))
                {
                    power_w = Some(uw as f64 / 1_000_000.0);
                    hwmon_power_path = Some(avg_path);
                } else {
                    let inp_path = h.join("power1_input");
                    if let Some(uw) =
                        read_i64(sysfs, &inp_path).filter(|&v| (0..=1_000_000_000).contains(&v))
                    {
                        power_w = Some(uw as f64 / 1_000_000.0);
                        hwmon_power_path = Some(inp_path);
                    }
                }
            }
            if power_w.is_none() && hwmon_energy_path.is_none() {
                let e_path = h.join("energy1_input");
                if let Some(val) = read_i64(sysfs, &e_path).filter(|&v| v >= 0) {
                    energy_uj = Some(val as u64);
                    hwmon_energy_path = Some(e_path);
                }
            }
        }
    }

    let bdf = read_pci_slot_name(sysfs, &card_dir.join("device/uevent"));
    let vendor_ok = match sysfs.read(&card_dir.join("device/vendor")) {
        Ok(v) => v.trim().eq_ignore_ascii_case("0x8086"),
        Err(_) => true,
    };

    let snap = IGpuSnapshot {
        vendor: GpuVendor::Intel,
        bdf: bdf.clone(),
        temp_c,
        core_freq_mhz,
        max_core_freq_mhz,
        power_w,
        collected_at: now,
    };

    let resolved = IntelIGpuResolvedPaths {
        card_dir: card_dir.to_path_buf(),
        local_cpulist_path: card_dir.join("device/local_cpulist"),
        hwmon_dir_path: card_dir.join("device/hwmon"),
        freq_layout,
        hwmon_temp_path,
        hwmon_power_path,
        hwmon_energy_path,
        hwmon_dir_existed,
        bdf,
        vendor_ok,
    };

    (snap, energy_uj, resolved)
}

/// Reads Intel iGPU telemetry directly from previously resolved paths.
/// Returns `(snapshot, had_error)` where `had_error` signals that a cached sensor path failed.
pub(crate) fn read_intel_igpu_cached(
    sysfs: &dyn Sysfs,
    cached: &IntelIGpuResolvedPaths,
    now: Instant,
) -> (IGpuSnapshot, bool) {
    let mut had_error = false;

    let (core_freq_mhz, max_core_freq_mhz) = match &cached.freq_layout {
        Some(IntelFreqLayout::I915MultiGt(gt_paths) | IntelFreqLayout::Xe(gt_paths)) => {
            let pair = read_intel_freq_from_paths(sysfs, gt_paths);
            if pair.0.is_none() && pair.1.is_none() {
                had_error = true;
            }
            pair
        }
        Some(IntelFreqLayout::I915Legacy(gt)) => {
            let c = read_intel_freq_pair(sysfs, &gt.act, &gt.cur);
            let m = read_i64(sysfs, &gt.max)
                .filter(|&v| v >= 0)
                .map(|v| v as f64);
            if c.is_none() && m.is_none() {
                had_error = true;
            }
            (c, m)
        }
        None => (None, None),
    };

    let temp_c = if let Some(ref t_path) = cached.hwmon_temp_path {
        let val = read_i64(sysfs, t_path)
            .filter(|&v| (0..=150_000).contains(&v))
            .map(|t| t as f64 / 1000.0);
        if val.is_none() {
            had_error = true;
        }
        val
    } else {
        None
    };

    let power_w = if let Some(ref p_path) = cached.hwmon_power_path {
        let val = read_i64(sysfs, p_path)
            .filter(|&v| (0..=1_000_000_000).contains(&v))
            .map(|uw| uw as f64 / 1_000_000.0);
        if val.is_none() {
            had_error = true;
        }
        val
    } else {
        if !cached.hwmon_dir_existed && sysfs.exists(&cached.hwmon_dir_path) {
            had_error = true;
        }
        None
    };

    let snap = IGpuSnapshot {
        vendor: GpuVendor::Intel,
        bdf: cached.bdf.clone(),
        temp_c,
        core_freq_mhz,
        max_core_freq_mhz,
        power_w,
        collected_at: now,
    };

    (snap, had_error)
}

/// Reads cached Intel iGPU `energy1_input` path; returns `Err(())` if a cached path failed to read.
pub(crate) fn read_intel_igpu_energy_cached(
    sysfs: &dyn Sysfs,
    cached: &IntelIGpuResolvedPaths,
) -> Result<Option<u64>, ()> {
    let Some(ref e_path) = cached.hwmon_energy_path else {
        return Ok(None);
    };
    match read_i64(sysfs, e_path).filter(|&v| v >= 0) {
        Some(val) => Ok(Some(val as u64)),
        None => Err(()),
    }
}

/// Reads cumulative microjoule counter from Intel iGPU `hwmon*/energy1_input` (`ISSUE-22`).
pub fn read_intel_igpu_energy_uj(sysfs: &dyn Sysfs, card_dir: &Path) -> Option<u64> {
    let mut hwmons = sysfs.read_dir(&card_dir.join("device/hwmon")).ok()?;
    hwmons.sort();
    for h in hwmons {
        if let Some(val) = read_i64(sysfs, &h.join("energy1_input")).filter(|&v| v >= 0) {
            return Some(val as u64);
        }
    }
    None
}

/// Pre-joined AMD GPU hwmon sensor paths to avoid per-cycle `PathBuf::join` allocations.
#[derive(Debug, Clone)]
pub(crate) struct AmdHwmonPaths {
    pub hwmon_dir: PathBuf,
    pub temp_path: PathBuf,
    pub power_avg_path: PathBuf,
    pub power_input_path: PathBuf,
    pub freq_path: PathBuf,
}

impl AmdHwmonPaths {
    pub(crate) fn new(hwmon_dir: PathBuf) -> Self {
        let temp_path = hwmon_dir.join("temp1_input");
        let power_avg_path = hwmon_dir.join("power1_average");
        let power_input_path = hwmon_dir.join("power1_input");
        let freq_path = hwmon_dir.join("freq1_input");
        Self {
            hwmon_dir,
            temp_path,
            power_avg_path,
            power_input_path,
            freq_path,
        }
    }

    pub(crate) fn read(&self, sysfs: &dyn Sysfs) -> (Option<f64>, Option<f64>, Option<f64>) {
        let temp_c = read_i64(sysfs, &self.temp_path)
            .filter(|&v| (0..=150_000).contains(&v))
            .map(|v| v as f64 / 1000.0);

        let power_w = read_i64(sysfs, &self.power_avg_path)
            .filter(|&v| (0..=1_000_000_000).contains(&v))
            .or_else(|| {
                read_i64(sysfs, &self.power_input_path)
                    .filter(|&v| (0..=1_000_000_000).contains(&v))
            })
            .map(|v| v as f64 / 1_000_000.0);

        let freq_mhz = read_i64(sysfs, &self.freq_path)
            .filter(|&v| v >= 0)
            .map(|hz| hz as f64 / 1_000_000.0);

        (temp_c, power_w, freq_mhz)
    }
}

/// Cached AMD iGPU resolved sysfs paths and static PCI BDF.
#[derive(Debug, Clone)]
pub(crate) struct AmdIGpuResolvedPaths {
    pub hwmon: AmdHwmonPaths,
    pub pp_dpm_sclk_path: PathBuf,
    pub bdf: Option<String>,
}

pub(crate) fn resolve_and_read_amd_igpu(
    sysfs: &dyn Sysfs,
    hwmon_dir: &Path,
    now: Instant,
) -> (IGpuSnapshot, AmdIGpuResolvedPaths) {
    let hwmon = AmdHwmonPaths::new(hwmon_dir.to_path_buf());
    let pp_dpm_sclk_path = hwmon_dir.join("device/pp_dpm_sclk");
    let bdf = read_pci_slot_name(sysfs, &hwmon_dir.join("device/uevent"));
    let resolved = AmdIGpuResolvedPaths {
        hwmon,
        pp_dpm_sclk_path,
        bdf,
    };
    let snap = read_amd_igpu_cached(sysfs, &resolved, now);
    (snap, resolved)
}

pub(crate) fn read_amd_igpu_cached(
    sysfs: &dyn Sysfs,
    cached: &AmdIGpuResolvedPaths,
    now: Instant,
) -> IGpuSnapshot {
    let (temp_c, power_w, core_freq_mhz) = cached.hwmon.read(sysfs);
    let mut max_core_freq_mhz = None;
    let _ = sysfs.read_with_str(&cached.pp_dpm_sclk_path, &mut |raw| {
        max_core_freq_mhz = parse_max_amd_freq_mhz(raw);
    });
    IGpuSnapshot {
        vendor: GpuVendor::Amd,
        bdf: cached.bdf.clone(),
        temp_c,
        core_freq_mhz,
        max_core_freq_mhz,
        power_w,
        collected_at: now,
    }
}

/// Reads AMD iGPU telemetry from `hwmon` (`temp1_input`, `freq1_input`, `power1_average`/`power1_input`),
/// `device/pp_dpm_sclk` max frequency, and PCI BDF from `device/uevent`.
pub fn read_amd_igpu_sysfs(sysfs: &dyn Sysfs, hwmon_dir: &Path, now: Instant) -> IGpuSnapshot {
    let (temp_c, power_w, core_freq_mhz) = read_amd_gpu_hwmon(sysfs, hwmon_dir);
    let max_core_freq_mhz = sysfs
        .read(&hwmon_dir.join("device/pp_dpm_sclk"))
        .ok()
        .as_deref()
        .and_then(parse_max_amd_freq_mhz);
    let bdf = read_pci_slot_name(sysfs, &hwmon_dir.join("device/uevent"));

    IGpuSnapshot {
        vendor: GpuVendor::Amd,
        bdf,
        temp_c,
        core_freq_mhz,
        max_core_freq_mhz,
        power_w,
        collected_at: now,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardPackageLookup {
    Unique(u32),
    Ambiguous,
    Unknown,
}

fn parse_rapl_package_id(sysfs: &dyn Sysfs, powercap_root: &Path, entry: &Path) -> Option<u32> {
    let fname = entry.file_name()?.to_str()?;
    let rest = fname.strip_prefix("intel-rapl:")?;
    let pkg_part = rest.split(':').next()?;
    let parent_name_path = powercap_root.join(format!("intel-rapl:{pkg_part}/name"));
    if let Ok(parent_name) = sysfs.read(&parent_name_path) {
        if let Some(idx_str) = parent_name.trim().strip_prefix("package-") {
            if let Ok(pkg) = idx_str.trim().parse::<u32>() {
                return Some(pkg);
            }
        }
    }
    pkg_part.parse::<u32>().ok()
}

fn resolve_card_cpu_package_id(
    sysfs: &dyn Sysfs,
    sys_root: &Path,
    card_dir: &Path,
) -> CardPackageLookup {
    let Ok(cpulist) = sysfs.read(&card_dir.join("device/local_cpulist")) else {
        return CardPackageLookup::Unknown;
    };
    let cpus = parse_cpu_range_list(cpulist.trim());
    if cpus.is_empty() {
        return CardPackageLookup::Unknown;
    }
    let mut packages = BTreeSet::new();
    for cpu_id in cpus {
        let online_path = sys_root.join(format!("sys/devices/system/cpu/cpu{cpu_id}/online"));
        if let Ok(online) = sysfs.read(&online_path) {
            if online.trim() == "0" {
                continue;
            }
        }
        let pkg_path = sys_root.join(format!(
            "sys/devices/system/cpu/cpu{cpu_id}/topology/physical_package_id"
        ));
        let Ok(raw) = sysfs.read(&pkg_path) else {
            return CardPackageLookup::Ambiguous;
        };
        let Ok(pkg) = raw.trim().parse::<u32>() else {
            return CardPackageLookup::Ambiguous;
        };
        packages.insert(pkg);
    }
    match packages.len() {
        0 => CardPackageLookup::Unknown,
        1 => {
            if let Some(&pkg) = packages.iter().next() {
                CardPackageLookup::Unique(pkg)
            } else {
                CardPackageLookup::Unknown
            }
        }
        _ => CardPackageLookup::Ambiguous,
    }
}

fn list_intel_gpu_rapl_candidates(sysfs: &dyn Sysfs, powercap_root: &Path) -> Vec<PathBuf> {
    let Ok(mut entries) = sysfs.read_dir(powercap_root) else {
        return Vec::new();
    };
    entries.sort();
    let mut out = Vec::new();
    for entry in entries {
        let Some(fname) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !fname.starts_with("intel-rapl:") {
            continue;
        }
        if let Ok(name) = sysfs.read(&entry.join("name")) {
            let trimmed = name.trim();
            if matches!(trimmed, "uncore" | "gpu" | "graphics") {
                out.push(entry);
            }
        }
    }
    out
}

/// Finds an unambiguous Intel GPU RAPL domain (`uncore`, `gpu`, `graphics`) under powercap root.
/// Returns `None` when 0 or >1 candidate domains exist so multi-package hosts fail closed.
pub fn find_intel_gpu_rapl_path(sysfs: &dyn Sysfs, powercap_root: &Path) -> Option<PathBuf> {
    let mut candidates = list_intel_gpu_rapl_candidates(sysfs, powercap_root);
    if candidates.len() == 1 {
        candidates.pop()
    } else {
        None
    }
}

/// Finds the Intel GPU RAPL domain matching `card_dir`'s CPU package (`local_cpulist` ->
/// `physical_package_id`), failing closed to `None` when multi-package domains are ambiguous.
pub fn find_intel_gpu_rapl_path_for_card(
    sysfs: &dyn Sysfs,
    sys_root: &Path,
    card_dir: &Path,
) -> Option<PathBuf> {
    let powercap_root = sys_root.join("sys/class/powercap");
    let candidates = list_intel_gpu_rapl_candidates(sysfs, &powercap_root);
    if candidates.is_empty() {
        return None;
    }

    match resolve_card_cpu_package_id(sysfs, sys_root, card_dir) {
        CardPackageLookup::Unique(target_pkg) => {
            let mut matched: Vec<PathBuf> = candidates
                .into_iter()
                .filter(|entry| {
                    parse_rapl_package_id(sysfs, &powercap_root, entry) == Some(target_pkg)
                })
                .collect();
            if matched.len() == 1 {
                matched.pop()
            } else {
                None
            }
        }
        CardPackageLookup::Ambiguous => None,
        CardPackageLookup::Unknown => {
            if candidates.len() == 1 {
                candidates.into_iter().next()
            } else {
                None
            }
        }
    }
}

/// Reads AMD GPU `(temp_c, power_w, freq_mhz)` from a specific `hwmon` directory.
pub fn read_amd_gpu_hwmon(
    sysfs: &dyn Sysfs,
    hwmon_dir: &Path,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let temp_c = read_i64(sysfs, &hwmon_dir.join("temp1_input"))
        .filter(|&v| (0..=150_000).contains(&v))
        .map(|v| v as f64 / 1000.0);

    let power_w = read_i64(sysfs, &hwmon_dir.join("power1_average"))
        .filter(|&v| (0..=1_000_000_000).contains(&v))
        .or_else(|| {
            read_i64(sysfs, &hwmon_dir.join("power1_input"))
                .filter(|&v| (0..=1_000_000_000).contains(&v))
        })
        .map(|v| v as f64 / 1_000_000.0);

    let freq_mhz = read_i64(sysfs, &hwmon_dir.join("freq1_input"))
        .filter(|&v| v >= 0)
        .map(|hz| hz as f64 / 1_000_000.0);

    (temp_c, power_w, freq_mhz)
}

/// Checks whether a specific NVIDIA PCI display device is awake and due for polling on `cycle`,
/// using a pre-joined `power/control` path and an already-read `power/runtime_status` value.
pub(crate) fn nvidia_device_telemetry_due_with_paths(
    sysfs: &dyn Sysfs,
    cycle: u32,
    power_control_path: &Path,
    runtime_status: &str,
) -> bool {
    let status_trimmed = runtime_status.trim();
    if status_trimmed == "unsupported" {
        return true;
    }
    if status_trimmed != "active" {
        return false;
    }
    if cycle.is_multiple_of(20) {
        return true;
    }
    let mut is_on = false;
    sysfs
        .read_with_str(power_control_path, &mut |c| is_on = c.trim() == "on")
        .is_ok()
        && is_on
}

/// Checks whether a specific NVIDIA PCI display device is awake and due for polling on `cycle`,
/// using an already-read `power/runtime_status` value to avoid redundant sysfs reads.
pub fn nvidia_device_telemetry_due_with_status(
    sysfs: &dyn Sysfs,
    cycle: u32,
    dev_path: &Path,
    runtime_status: &str,
) -> bool {
    nvidia_device_telemetry_due_with_paths(
        sysfs,
        cycle,
        &dev_path.join("power/control"),
        runtime_status,
    )
}

/// Checks whether a specific NVIDIA PCI display device is awake and due for polling on `cycle`.
pub fn nvidia_device_telemetry_due(sysfs: &dyn Sysfs, cycle: u32, dev_path: &Path) -> bool {
    let Ok(status) = sysfs.read(&dev_path.join("power/runtime_status")) else {
        return false;
    };
    nvidia_device_telemetry_due_with_status(sysfs, cycle, dev_path, &status)
}

/// Determines whether an NVIDIA NVML poll is permitted on `cycle` without breaking D3cold sleep (`M7.5`).
///
/// Mirrors `GpuSysfs::nvidiaTelemetryDue`:
/// - Suspended or unknown `runtime_status` -> `false`.
/// - `active` with `power/control == "on"` -> `true` every cycle.
/// - `active` with `power/control == "auto"` -> `true` only when `cycle % 20 == 0`
///   (~16s idle window at 800 ms cycle cadence so D3cold autosuspend can trigger).
pub fn nvidia_telemetry_due(sysfs: &dyn Sysfs, cycle: u32, pci_root: &Path) -> bool {
    let Ok(mut entries) = sysfs.read_dir(pci_root) else {
        return false;
    };
    entries.sort();
    for base in entries {
        let Ok(vendor) = sysfs.read(&base.join("vendor")) else {
            continue;
        };
        if !vendor.trim().eq_ignore_ascii_case(NVIDIA_PCI_VENDOR_ID) {
            continue;
        }
        let Ok(class) = sysfs.read(&base.join("class")) else {
            continue;
        };
        let cls = class.trim().to_ascii_lowercase();
        if !cls.starts_with("0x03") && !cls.starts_with("03") {
            continue;
        }
        if nvidia_device_telemetry_due(sysfs, cycle, &base) {
            return true;
        }
    }
    false
}
