// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified telemetry collector, freshness tracking, and IPC sentinel boundary (`M7.3`–`M7.5`, `M7.7`).

use crate::nvml::{NvmlError, NvmlWrapper, NVIDIA_PCI_VENDOR_ID};
use crate::telemetry::cpu::{
    read_boottime, suspend_gap_detected, CpuTelemetryReader, CpuTelemetrySnapshot,
    RaplEnergyCounter,
};
use crate::telemetry::gpu::{
    find_intel_gpu_rapl_path_for_card, nvidia_device_telemetry_due_with_paths,
    read_amd_igpu_cached, read_intel_igpu_cached, read_intel_igpu_energy_cached,
    read_intel_igpu_energy_uj, read_pci_slot_name, resolve_and_read_amd_igpu,
    resolve_and_read_intel_igpu, AmdHwmonPaths, AmdIGpuResolvedPaths, DGpuSnapshot, GpuVendor,
    IGpuSnapshot, IntelIGpuResolvedPaths,
};
use crate::telemetry::history::{MetricId, MetricsHistoryStore};
use crate::traits::Sysfs;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Complete telemetry snapshot across CPU, integrated GPU, and discrete GPU.
#[derive(Debug, Clone)]
pub struct TelemetrySnapshot {
    pub timestamp_ms: i64,
    pub collected_at: Instant,
    pub cpu: CpuTelemetrySnapshot,
    pub igpu: Option<IGpuSnapshot>,
    pub dgpu: Option<DGpuSnapshot>,
}

impl TelemetrySnapshot {
    /// Returns `true` when every included source (CPU, iGPU, active dGPU) and the bundle timestamp
    /// are no older than `max_age` relative to `now`.
    pub fn is_fresh(&self, now: Instant, max_age: Duration) -> bool {
        now.saturating_duration_since(self.collected_at) <= max_age
            && self.is_cpu_fresh(now, max_age)
            && self
                .igpu
                .as_ref()
                .is_none_or(|g| now.saturating_duration_since(g.collected_at) <= max_age)
            && self
                .dgpu
                .as_ref()
                .is_none_or(|d| now.saturating_duration_since(d.collected_at) <= max_age)
    }

    pub fn is_cpu_fresh(&self, now: Instant, max_age: Duration) -> bool {
        now.saturating_duration_since(self.cpu.collected_at) <= max_age
    }

    pub fn is_igpu_fresh(&self, now: Instant, max_age: Duration) -> bool {
        self.igpu
            .as_ref()
            .is_some_and(|g| now.saturating_duration_since(g.collected_at) <= max_age)
    }

    pub fn is_dgpu_fresh(&self, now: Instant, max_age: Duration) -> bool {
        self.dgpu
            .as_ref()
            .is_some_and(|d| now.saturating_duration_since(d.collected_at) <= max_age)
    }

    pub fn dgpu_from_cache(&self) -> bool {
        self.dgpu.as_ref().is_some_and(|d| d.from_cache)
    }
}

#[inline]
fn finite_or_sentinel(v: Option<f64>) -> f64 {
    v.filter(|x| x.is_finite()).unwrap_or(-1.0)
}

#[derive(serde::Serialize)]
struct DGpuLegacyDto<'a> {
    vendor: &'static str,
    #[serde(rename = "isSleeping")]
    is_sleeping: bool,
    #[serde(rename = "d0MetricsUsage")]
    d0_metrics_usage: bool,
    temp: f64,
    #[serde(rename = "coreFrequency")]
    core_frequency: f64,
    #[serde(rename = "maxCoreFrequency")]
    max_core_frequency: f64,
    #[serde(rename = "vramFrequency")]
    vram_frequency: f64,
    #[serde(rename = "powerDraw")]
    power_draw: f64,
    #[serde(rename = "maxPowerLimit")]
    max_power_limit: f64,
    #[serde(rename = "enforcedPowerLimit")]
    enforced_power_limit: f64,
    #[serde(rename = "computeUtilPct")]
    compute_util_pct: i64,
    #[serde(rename = "memoryUtilPct")]
    memory_util_pct: i64,
    #[serde(rename = "vramUsedMiB")]
    vram_used_mib: i64,
    #[serde(rename = "vramTotalMiB")]
    vram_total_mib: i64,
    #[serde(rename = "perfLimitReason")]
    perf_limit_reason: &'a str,
    #[serde(rename = "encoderUtilPct")]
    encoder_util_pct: i64,
    #[serde(rename = "decoderUtilPct")]
    decoder_util_pct: i64,
    #[serde(rename = "currentPstate")]
    current_pstate: i64,
    #[serde(rename = "grClockOffsetMHz")]
    gr_clock_offset_mhz: i64,
    #[serde(rename = "memClockOffsetMHz")]
    mem_clock_offset_mhz: i64,
    #[serde(rename = "coreVoltageMv")]
    core_voltage_mv: i64,
    #[serde(rename = "ctgpW", skip_serializing_if = "Option::is_none")]
    ctgp_w: Option<i32>,
    #[serde(rename = "dynamicBoostW", skip_serializing_if = "Option::is_none")]
    dynamic_boost_w: Option<i32>,
}

impl<'a> DGpuLegacyDto<'a> {
    fn from_snapshot(
        sample: &'a DGpuSnapshot,
        ctgp_w: Option<i32>,
        dynamic_boost_w: Option<i32>,
    ) -> Self {
        Self {
            vendor: sample.vendor.as_str(),
            is_sleeping: sample.is_sleeping,
            d0_metrics_usage: sample.d0_metrics_usage,
            temp: finite_or_sentinel(sample.temp_c),
            core_frequency: finite_or_sentinel(sample.core_freq_mhz),
            max_core_frequency: finite_or_sentinel(sample.max_core_freq_mhz),
            vram_frequency: finite_or_sentinel(sample.vram_freq_mhz),
            power_draw: finite_or_sentinel(sample.power_w),
            max_power_limit: finite_or_sentinel(sample.max_power_limit_w),
            enforced_power_limit: finite_or_sentinel(sample.enforced_power_limit_w),
            compute_util_pct: sample.compute_util_pct.map(i64::from).unwrap_or(-1),
            memory_util_pct: sample.memory_util_pct.map(i64::from).unwrap_or(-1),
            vram_used_mib: sample
                .vram_used_mib
                .and_then(|v| i64::try_from(v).ok())
                .unwrap_or(-1),
            vram_total_mib: sample
                .vram_total_mib
                .and_then(|v| i64::try_from(v).ok())
                .unwrap_or(-1),
            perf_limit_reason: sample.perf_limit_reason.as_deref().unwrap_or(""),
            encoder_util_pct: sample.encoder_util_pct.map(i64::from).unwrap_or(-1),
            decoder_util_pct: sample.decoder_util_pct.map(i64::from).unwrap_or(-1),
            current_pstate: sample.current_pstate.map(i64::from).unwrap_or(-1),
            gr_clock_offset_mhz: sample.gr_clock_offset_mhz.map(i64::from).unwrap_or(-999),
            mem_clock_offset_mhz: sample.mem_clock_offset_mhz.map(i64::from).unwrap_or(-999),
            core_voltage_mv: sample.core_voltage_mv.map(i64::from).unwrap_or(-1),
            ctgp_w,
            dynamic_boost_w,
        }
    }
}

#[derive(serde::Serialize)]
struct IGpuLegacyDto {
    vendor: &'static str,
    temp: f64,
    #[serde(rename = "coreFrequency")]
    core_frequency: f64,
    #[serde(rename = "maxCoreFrequency")]
    max_core_frequency: f64,
    #[serde(rename = "powerDraw")]
    power_draw: f64,
}

impl IGpuLegacyDto {
    fn from_snapshot(sample: &IGpuSnapshot) -> Self {
        Self {
            vendor: sample.vendor.as_str(),
            temp: finite_or_sentinel(sample.temp_c),
            core_frequency: finite_or_sentinel(sample.core_freq_mhz),
            max_core_frequency: finite_or_sentinel(sample.max_core_freq_mhz),
            power_draw: finite_or_sentinel(sample.power_w),
        }
    }
}

/// Converts [`DGpuSnapshot`] to legacy D-Bus JSON with exact C++ sentinel keys (`M7.4`, `M7-A07`).
pub fn dgpu_to_legacy_json(sample: &DGpuSnapshot) -> Value {
    serde_json::to_value(DGpuLegacyDto::from_snapshot(sample, None, None))
        .unwrap_or_else(|_| json!({}))
}

/// Serializes [`DGpuSnapshot`] directly to a legacy D-Bus JSON string without building an
/// intermediate `serde_json::Value` DOM, optionally attaching `ctgpW` and `dynamicBoostW`.
pub fn dgpu_to_legacy_json_string(
    sample: &DGpuSnapshot,
    ctgp_w: Option<i32>,
    dynamic_boost_w: Option<i32>,
) -> String {
    serde_json::to_string(&DGpuLegacyDto::from_snapshot(
        sample,
        ctgp_w,
        dynamic_boost_w,
    ))
    .unwrap_or_else(|_| "{}".to_string())
}

/// Converts [`IGpuSnapshot`] to legacy D-Bus JSON with `-1` sentinels strictly at the IPC boundary.
pub fn igpu_to_legacy_json(sample: &IGpuSnapshot) -> Value {
    serde_json::to_value(IGpuLegacyDto::from_snapshot(sample)).unwrap_or_else(|_| json!({}))
}

/// Serializes [`IGpuSnapshot`] directly to a legacy D-Bus JSON string without building an
/// intermediate `serde_json::Value` DOM.
pub fn igpu_to_legacy_json_string(sample: &IGpuSnapshot) -> String {
    serde_json::to_string(&IGpuLegacyDto::from_snapshot(sample))
        .unwrap_or_else(|_| "{}".to_string())
}

/// Configuration for [`TelemetryCollector`].
pub struct TelemetryConfig {
    pub sys_root: PathBuf,
    pub intel_card_path: Option<PathBuf>,
    pub amd_igpu_hwmon: Option<PathBuf>,
    pub amd_dgpu_hwmon: Option<PathBuf>,
    pub nvml: Option<Arc<NvmlWrapper>>,
    pub dgpu_cache_max_age: Duration,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            sys_root: PathBuf::from("/"),
            intel_card_path: None,
            amd_igpu_hwmon: None,
            amd_dgpu_hwmon: None,
            nvml: None,
            dgpu_cache_max_age: Duration::from_secs(20),
        }
    }
}

const DISCOVERY_REFRESH_CYCLES: u32 = 20;

#[derive(Debug, Clone)]
enum DiscoveredIGpu {
    Intel(PathBuf),
    Amd(PathBuf),
    None,
}

#[derive(Debug, Clone)]
struct CachedIGpuDiscovery {
    kind: DiscoveredIGpu,
    refreshed_at_cycle: u32,
}

#[derive(Debug, Clone)]
struct CachedNvidiaDevice {
    base: PathBuf,
    bdf: String,
    runtime_status_path: PathBuf,
    power_control_path: PathBuf,
}

impl CachedNvidiaDevice {
    fn new(base: PathBuf, bdf: String) -> Self {
        let runtime_status_path = base.join("power/runtime_status");
        let power_control_path = base.join("power/control");
        Self {
            base,
            bdf,
            runtime_status_path,
            power_control_path,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedAmdDgpu {
    pci_dir: PathBuf,
    runtime_status_path: PathBuf,
    power_control_path: PathBuf,
    hwmon: Option<AmdHwmonPaths>,
    bdf: Option<String>,
}

impl CachedAmdDgpu {
    fn new(sysfs: &dyn Sysfs, pci_dir: PathBuf, hwmon_dir: Option<PathBuf>) -> Self {
        let runtime_status_path = pci_dir.join("power/runtime_status");
        let power_control_path = pci_dir.join("power/control");
        let bdf = read_pci_slot_name(sysfs, &pci_dir.join("uevent")).or_else(|| {
            pci_dir
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|&name| name != "device")
                .map(str::to_string)
        });
        let hwmon = hwmon_dir.map(AmdHwmonPaths::new);
        Self {
            pci_dir,
            runtime_status_path,
            power_control_path,
            hwmon,
            bdf,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedDgpuDiscovery {
    nvidia_devices: Vec<CachedNvidiaDevice>,
    amd_dgpu: Option<CachedAmdDgpu>,
    refreshed_at_cycle: u32,
}

/// Coordinates CPU/RAPL, iGPU, guarded NVML dGPU polling, and 10-series history storage (`M7.3`–`M7.7`).
pub struct TelemetryCollector {
    sysfs: Arc<dyn Sysfs>,
    config: TelemetryConfig,
    cpu_reader: CpuTelemetryReader,
    intel_igpu_rapl: Option<RaplEnergyCounter>,
    intel_igpu_rapl_cache: HashMap<PathBuf, (Option<String>, Option<PathBuf>, u32)>,
    intel_card_cache: Option<(IntelIGpuResolvedPaths, u32)>,
    amd_igpu_cache: Option<(AmdIGpuResolvedPaths, u32)>,
    configured_amd_dgpu: Option<(CachedAmdDgpu, u32)>,
    intel_prev_hwmon_energy: Option<(PathBuf, u64, Instant, Option<Duration>)>,
    igpu_discovery_cache: Option<CachedIGpuDiscovery>,
    dgpu_discovery_cache: Option<CachedDgpuDiscovery>,
    history: Arc<MetricsHistoryStore>,
    cycle_counter: u32,
    nvidia_cache: HashMap<String, (DGpuSnapshot, Option<Duration>)>,
    amd_cache: Option<(DGpuSnapshot, Option<Duration>)>,
    dgpu_d0_metrics: bool,
}

impl TelemetryCollector {
    pub fn new(
        sysfs: Arc<dyn Sysfs>,
        config: TelemetryConfig,
        history: Arc<MetricsHistoryStore>,
    ) -> Self {
        let cpu_reader = CpuTelemetryReader::new(&config.sys_root);
        Self {
            sysfs,
            config,
            cpu_reader,
            intel_igpu_rapl: None,
            intel_igpu_rapl_cache: HashMap::new(),
            intel_card_cache: None,
            amd_igpu_cache: None,
            configured_amd_dgpu: None,
            intel_prev_hwmon_energy: None,
            igpu_discovery_cache: None,
            dgpu_discovery_cache: None,
            history,
            cycle_counter: 0,
            nvidia_cache: HashMap::new(),
            amd_cache: None,
            dgpu_d0_metrics: true,
        }
    }

    /// Enables or disables active D0 telemetry polling for discrete GPUs.
    pub fn set_dgpu_d0_metrics(&mut self, enabled: bool) {
        self.dgpu_d0_metrics = enabled;
        if !enabled {
            self.nvidia_cache.clear();
            self.amd_cache = None;
        }
    }

    pub fn dgpu_d0_metrics(&self) -> bool {
        self.dgpu_d0_metrics
    }

    /// Resets CPU RAPL, Intel iGPU RAPL, Intel iGPU hwmon energy baselines, and cached dGPU
    /// telemetry so the next poll re-establishes them cleanly (e.g. after suspend/resume).
    pub fn reset_energy_baselines(&mut self) {
        self.cpu_reader.reset_rapl_baseline();
        if let Some(ref mut rapl) = self.intel_igpu_rapl {
            rapl.reset();
        }
        self.intel_prev_hwmon_energy = None;
        self.nvidia_cache.clear();
        self.amd_cache = None;
    }

    fn dgpu_cache_is_fresh(
        &self,
        cached_at: Instant,
        cached_boottime: Option<Duration>,
        now: Instant,
        curr_boottime: Option<Duration>,
    ) -> bool {
        let monotonic_age = now.saturating_duration_since(cached_at);
        if monotonic_age > self.config.dgpu_cache_max_age {
            return false;
        }
        if suspend_gap_detected(cached_boottime, curr_boottime, monotonic_age) {
            return false;
        }
        if let (Some(prev_bt), Some(curr_bt)) = (cached_boottime, curr_boottime) {
            if curr_bt.saturating_sub(prev_bt) > self.config.dgpu_cache_max_age {
                return false;
            }
        }
        true
    }

    /// Intel iGPU PCI device IDs ported verbatim from `uccd/inc/workers/HardwareMonitorWorker.hpp`.
    const INTEL_IGPU_DEVICE_IDS: &[u16] = &[
        0x6420, 0x64B0, 0x7D51, 0x7D67, 0x7D41, 0x7DD5, 0x7D45, 0x7D40, 0xA780, 0xA781, 0xA788,
        0xA789, 0xA78A, 0xA782, 0xA78B, 0xA783, 0xA7A0, 0xA7A1, 0xA7A8, 0xA7AA, 0xA7AB, 0xA7AC,
        0xA7AD, 0xA7A9, 0xA721, 0xA720, 0x4680, 0x4690, 0x4688, 0x468A, 0x468B, 0x4682, 0x4692,
        0x4693, 0x46D3, 0x46D4, 0x46D0, 0x46D1, 0x46D2, 0x4626, 0x4628, 0x462A, 0x46A2, 0x46B3,
        0x46C2, 0x46A3, 0x46B2, 0x46C3, 0x46A0, 0x46B0, 0x46C0, 0x46A6, 0x46AA, 0x46A8, 0x46A1,
        0x46B1, 0x46C1, 0x4C8A, 0x4C8B, 0x4C90, 0x4C9A, 0x4C8C, 0x4C80, 0x4E71, 0x4E61, 0x4E57,
        0x4E55, 0x4E51, 0x4557, 0x4555, 0x4571, 0x4551, 0x4541, 0x9A59, 0x9A78, 0x9A60, 0x9A70,
        0x9A68, 0x9A40, 0x9A49, 0x9AC0, 0x9AC9, 0x9AD9, 0x9AF8, 0x8A70, 0x8A71, 0x8A56, 0x8A58,
        0x8A5B, 0x8A5D, 0x8A54, 0x8A5A, 0x8A5C, 0x8A57, 0x8A59, 0x8A50, 0x8A51, 0x8A52, 0x8A53,
        0x3EA5, 0x3EA8, 0x3EA6, 0x3EA7, 0x3EA2, 0x3E90, 0x3E93, 0x3E99, 0x3E9C, 0x3EA1, 0x9BA5,
        0x9BA8, 0x3EA4, 0x9B21, 0x9BA0, 0x9BA2, 0x9BA4, 0x9BAA, 0x9BAB, 0x9BAC, 0x87CA, 0x3EA3,
        0x9B41, 0x9BC0, 0x9BC2, 0x9BC4, 0x9BCA, 0x9BCB, 0x9BCC, 0x3E91, 0x3E92, 0x3E98, 0x3E9B,
        0x9BC5, 0x9BC8, 0x3E96, 0x3E9A, 0x3E94, 0x9BC6, 0x9BE6, 0x9BF6, 0x3EA9, 0x3EA0, 0x593B,
        0x5923, 0x5926, 0x5927, 0x5917, 0x5912, 0x591B, 0x5916, 0x5921, 0x591A, 0x591D, 0x591E,
        0x591C, 0x87C0, 0x5913, 0x5915, 0x5902, 0x5906, 0x590B, 0x590A, 0x5908, 0x590E, 0x3185,
        0x3184, 0x1A85, 0x5A85, 0x0A84, 0x1A84, 0x5A84, 0x192A, 0x1932, 0x193B, 0x193A, 0x193D,
        0x1923, 0x1926, 0x1927, 0x192B, 0x192D, 0x1912, 0x191B, 0x1913, 0x1915, 0x1917, 0x191A,
        0x1916, 0x1921, 0x191D, 0x191E, 0x1902, 0x1906, 0x190B, 0x190A, 0x190E, 0x163D, 0x163A,
        0x1632, 0x163E, 0x163B, 0x1636, 0x1622, 0x1626, 0x162A, 0x162B, 0x162D, 0x162E, 0x1612,
        0x1616, 0x161A, 0x161B, 0x161D, 0x161E, 0x1602, 0x1606, 0x160A, 0x160B, 0x160D, 0x160E,
        0x22B0, 0x22B2, 0x22B3, 0x22B1, 0x0F30, 0x0F31, 0x0F32, 0x0F33, 0x0157, 0x0155, 0x0422,
        0x0426, 0x042A, 0x042B, 0x042E, 0x0C22, 0x0C26, 0x0C2A, 0x0C2B, 0x0C2E, 0x0A22, 0x0A2A,
        0x0A2B, 0x0D2A, 0x0D2B, 0x0D2E, 0x0A26, 0x0A2E, 0x0D22, 0x0D26, 0x0412, 0x0416, 0x0D12,
        0x041A, 0x041B, 0x0C12, 0x0C16, 0x0C1A, 0x0C1B, 0x0C1E, 0x0A12, 0x0A1A, 0x0A1B, 0x0D16,
        0x0D1A, 0x0D1B, 0x0D1E, 0x041E, 0x0A16, 0x0A1E, 0x0402, 0x0406, 0x040A, 0x040B, 0x040E,
        0x0C02, 0x0C06, 0x0C0A, 0x0C0B, 0x0C0E, 0x0A02, 0x0A06, 0x0A0A, 0x0A0B, 0x0A0E, 0x0D02,
        0x0D06, 0x0D0A, 0x0D0B, 0x0D0E, 0x0162, 0x0166, 0x016A, 0x0152, 0x0156, 0x015A, 0x0112,
        0x0122, 0x0116, 0x0126, 0x0102, 0x0106, 0x010A, 0x0042, 0x0046,
    ];

    /// AMD iGPU PCI device IDs ported verbatim from `uccd/inc/workers/HardwareMonitorWorker.hpp`.
    const AMD_IGPU_DEVICE_IDS: &[u16] = &[
        0x164E, 0x1506, 0x15DD, 0x15D8, 0x15E7, 0x1636, 0x1638, 0x164C, 0x164D, 0x1681, 0x15BF,
        0x15C8, 0x1304, 0x1305, 0x1306, 0x1307, 0x1309, 0x130A, 0x130B, 0x130C, 0x130D, 0x130E,
        0x130F, 0x1310, 0x1311, 0x1312, 0x1313, 0x1315, 0x1316, 0x1317, 0x1318, 0x131B, 0x131C,
        0x131D, 0x13C0, 0x9830, 0x9831, 0x9832, 0x9833, 0x9834, 0x9835, 0x9836, 0x9837, 0x9838,
        0x9839, 0x983A, 0x983B, 0x983C, 0x983D, 0x983E, 0x983F, 0x9850, 0x9851, 0x9852, 0x9853,
        0x9854, 0x9855, 0x9856, 0x9857, 0x9858, 0x9859, 0x985A, 0x985B, 0x985C, 0x985D, 0x985E,
        0x985F, 0x9870, 0x9874, 0x9875, 0x9876, 0x9877, 0x98E4, 0x13FE, 0x143F, 0x74A0, 0x1435,
        0x163F, 0x1900, 0x1901, 0x1114, 0x150E,
    ];

    fn parse_pci_hex_u16(raw: &str) -> Option<u16> {
        let trimmed = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
        u16::from_str_radix(trimmed, 16).ok()
    }

    fn read_pci_vendor_device(sysfs: &dyn Sysfs, device_dir: &Path) -> (Option<u16>, Option<u16>) {
        let mut vendor = sysfs
            .read(&device_dir.join("vendor"))
            .ok()
            .and_then(|s| Self::parse_pci_hex_u16(&s));
        let mut device = sysfs
            .read(&device_dir.join("device"))
            .ok()
            .and_then(|s| Self::parse_pci_hex_u16(&s));

        if vendor.is_none() || device.is_none() {
            if let Ok(uevent) = sysfs.read(&device_dir.join("uevent")) {
                for line in uevent.lines() {
                    if let Some(id_pair) = line.trim().strip_prefix("PCI_ID=") {
                        if let Some((v_str, d_str)) = id_pair.split_once(':') {
                            if vendor.is_none() {
                                vendor = Self::parse_pci_hex_u16(v_str);
                            }
                            if device.is_none() {
                                device = Self::parse_pci_hex_u16(d_str);
                            }
                        }
                    }
                }
            }
        }

        (vendor, device)
    }

    /// Discovers Intel `i915`/`xe` (`cardN` matching [`Self::INTEL_IGPU_DEVICE_IDS`]) or AMD iGPU hwmon under `sys_root`
    /// when explicit paths were not injected in [`TelemetryConfig`].
    fn discover_igpu_paths(&self) -> (Option<PathBuf>, Option<PathBuf>) {
        let drm_dir = self.config.sys_root.join("sys/class/drm");
        let mut fallback_intel: Option<PathBuf> = None;
        if let Ok(mut entries) = self.sysfs.read_dir(&drm_dir) {
            entries.sort();
            for entry in entries {
                let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !name.starts_with("card")
                    || name.len() <= 4
                    || !name[4..].bytes().all(|b| b.is_ascii_digit())
                {
                    continue;
                }
                let dev_dir = entry.join("device");
                let (vendor, dev_id) = Self::read_pci_vendor_device(self.sysfs.as_ref(), &dev_dir);
                if vendor != Some(0x8086) {
                    continue;
                }
                if let Ok(class) = self.sysfs.read(&dev_dir.join("class")) {
                    let cls = class.trim().to_ascii_lowercase();
                    if !cls.is_empty() && !cls.starts_with("0x03") && !cls.starts_with("03") {
                        continue;
                    }
                }
                if let Some(did) = dev_id {
                    if Self::INTEL_IGPU_DEVICE_IDS.contains(&did) {
                        return (Some(entry), None);
                    }
                    // Reject known non-integrated Intel devices (e.g. Intel Arc dGPUs like 0x56A0).
                    continue;
                }
                if fallback_intel.is_none() {
                    fallback_intel = Some(entry);
                }
            }
        }
        if let Some(card) = fallback_intel {
            return (Some(card), None);
        }

        let hwmon_dir = self.config.sys_root.join("sys/class/hwmon");
        let mut fallback_amd: Option<PathBuf> = None;
        if let Ok(mut entries) = self.sysfs.read_dir(&hwmon_dir) {
            entries.sort();
            for entry in entries {
                if self
                    .config
                    .amd_dgpu_hwmon
                    .as_ref()
                    .is_some_and(|d| d == &entry)
                {
                    continue;
                }
                let Ok(hw_name) = self.sysfs.read(&entry.join("name")) else {
                    continue;
                };
                if hw_name.trim() == "amdgpu" {
                    let dev_dir = entry.join("device");
                    let (_, dev_id) = Self::read_pci_vendor_device(self.sysfs.as_ref(), &dev_dir);
                    if let Some(did) = dev_id {
                        if Self::AMD_IGPU_DEVICE_IDS.contains(&did) {
                            return (None, Some(entry));
                        }
                        continue;
                    }
                    let is_boot_vga = self
                        .sysfs
                        .read(&dev_dir.join("boot_vga"))
                        .map(|v| v.trim() == "1")
                        .unwrap_or(false);
                    if is_boot_vga && fallback_amd.is_none() {
                        fallback_amd = Some(entry);
                    }
                }
            }
        }
        if let Some(hwmon) = fallback_amd {
            return (None, Some(hwmon));
        }

        (None, None)
    }

    pub fn history(&self) -> &Arc<MetricsHistoryStore> {
        &self.history
    }

    /// Records external fan duty readings (`CpuFanDuty`, `GpuFanDuty`) into the history store.
    pub fn record_fan_duties(
        &self,
        timestamp_ms: i64,
        cpu_fan_pct: Option<u8>,
        gpu_fan_pct: Option<u8>,
    ) {
        let mut batch = [(MetricId::CpuFanDuty, 0i64, 0.0f64); 2];
        let mut len = 0usize;
        if let Some(cpu) = cpu_fan_pct {
            batch[len] = (MetricId::CpuFanDuty, timestamp_ms, f64::from(cpu));
            len += 1;
        }
        if let Some(gpu) = gpu_fan_pct {
            batch[len] = (MetricId::GpuFanDuty, timestamp_ms, f64::from(gpu));
            len += 1;
        }
        if len > 0 {
            self.history.push_batch(&batch[..len]);
        }
    }

    fn pci_root(&self) -> PathBuf {
        self.config.sys_root.join("sys/bus/pci/devices")
    }

    fn get_or_discover_igpu(&mut self) -> DiscoveredIGpu {
        if let Some(ref cached) = self.igpu_discovery_cache {
            let within_cadence = self.cycle_counter.wrapping_sub(cached.refreshed_at_cycle)
                < DISCOVERY_REFRESH_CYCLES;
            if within_cadence {
                let still_valid = match &cached.kind {
                    DiscoveredIGpu::Intel(p) | DiscoveredIGpu::Amd(p) => self.sysfs.exists(p),
                    DiscoveredIGpu::None => true,
                };
                if still_valid {
                    return cached.kind.clone();
                }
            }
        }

        let (intel_card, amd_hwmon) = self.discover_igpu_paths();
        let kind = if let Some(card) = intel_card {
            DiscoveredIGpu::Intel(card)
        } else if let Some(hwmon) = amd_hwmon {
            DiscoveredIGpu::Amd(hwmon)
        } else {
            DiscoveredIGpu::None
        };
        self.igpu_discovery_cache = Some(CachedIGpuDiscovery {
            kind: kind.clone(),
            refreshed_at_cycle: self.cycle_counter,
        });
        kind
    }

    fn poll_intel_igpu(&mut self, card_path: &Path, now: Instant) -> IGpuSnapshot {
        let mut initial_energy_uj: Option<u64> = None;
        let mut used_fresh_resolve = false;

        let cached_result = self
            .intel_card_cache
            .as_ref()
            .filter(|(c, refreshed_at_cycle)| {
                c.card_dir.as_path() == card_path
                    && self.cycle_counter.wrapping_sub(*refreshed_at_cycle)
                        < DISCOVERY_REFRESH_CYCLES
            })
            .map(|(cached, _)| read_intel_igpu_cached(self.sysfs.as_ref(), cached, now));

        let mut snap = match cached_result {
            Some((s, false)) => s,
            _ => {
                let (fresh_snap, energy_uj, resolved) =
                    resolve_and_read_intel_igpu(self.sysfs.as_ref(), card_path, now);
                self.intel_card_cache = Some((resolved, self.cycle_counter));
                initial_energy_uj = energy_uj;
                used_fresh_resolve = true;
                fresh_snap
            }
        };

        if snap.power_w.is_none() {
            let vendor_ok = self
                .intel_card_cache
                .as_ref()
                .map(|(c, _)| c.vendor_ok)
                .unwrap_or(true);
            if vendor_ok {
                let cached_entry = self.intel_igpu_rapl_cache.get(card_path);
                let within_cadence = cached_entry.is_some_and(|(_, _, refreshed_at)| {
                    self.cycle_counter.wrapping_sub(*refreshed_at) < DISCOVERY_REFRESH_CYCLES
                });
                let mut cache_matches = false;
                let mut fresh_cpulist: Option<String> = None;
                let mut read_ok = false;
                let cpulist_path_cow: std::borrow::Cow<'_, Path> = self
                    .intel_card_cache
                    .as_ref()
                    .map(|(c, _)| std::borrow::Cow::Borrowed(c.local_cpulist_path.as_path()))
                    .unwrap_or_else(|| {
                        std::borrow::Cow::Owned(card_path.join("device/local_cpulist"))
                    });
                let _ = self.sysfs.read_with_str(&cpulist_path_cow, &mut |raw| {
                    read_ok = true;
                    let trimmed = raw.trim();
                    if within_cadence
                        && cached_entry.is_some_and(|(cached_cpulist, _, _)| {
                            cached_cpulist.as_deref() == Some(trimmed)
                        })
                    {
                        cache_matches = true;
                    } else {
                        fresh_cpulist = Some(trimmed.to_string());
                    }
                });
                if !read_ok
                    && within_cadence
                    && cached_entry.is_some_and(|(cached_cpulist, _, _)| cached_cpulist.is_none())
                {
                    cache_matches = true;
                }
                if !cache_matches {
                    let domain = find_intel_gpu_rapl_path_for_card(
                        self.sysfs.as_ref(),
                        &self.config.sys_root,
                        card_path,
                    );
                    self.intel_igpu_rapl_cache.insert(
                        card_path.to_path_buf(),
                        (fresh_cpulist, domain, self.cycle_counter),
                    );
                }
                let resolved: Option<&PathBuf> = self
                    .intel_igpu_rapl_cache
                    .get(card_path)
                    .and_then(|(_, cached_domain, _)| cached_domain.as_ref());
                let mut clear_rapl = false;
                match resolved {
                    Some(domain) => {
                        let needs_rebind = self
                            .intel_igpu_rapl
                            .as_ref()
                            .is_none_or(|r| r.domain_path() != domain.as_path());
                        if needs_rebind {
                            self.intel_igpu_rapl = Some(RaplEnergyCounter::new(domain));
                        }
                        if let Some(ref mut rapl) = self.intel_igpu_rapl {
                            snap.power_w = rapl.sample_power_watts(self.sysfs.as_ref(), now);
                            if snap.power_w.is_none() && !self.sysfs.exists(rapl.energy_uj_path()) {
                                clear_rapl = true;
                            }
                        }
                    }
                    None => {
                        self.intel_igpu_rapl = None;
                    }
                }
                if clear_rapl {
                    self.intel_igpu_rapl = None;
                    self.intel_igpu_rapl_cache.remove(card_path);
                    self.intel_card_cache = None;
                }
            }
        }
        if snap.power_w.is_none() {
            let energy_opt = if used_fresh_resolve {
                initial_energy_uj
            } else {
                let cached_energy = self
                    .intel_card_cache
                    .as_ref()
                    .map(|(cached, _)| read_intel_igpu_energy_cached(self.sysfs.as_ref(), cached));
                match cached_energy {
                    Some(Ok(val)) => val,
                    Some(Err(())) => {
                        self.intel_card_cache = None;
                        read_intel_igpu_energy_uj(self.sysfs.as_ref(), card_path)
                    }
                    None => read_intel_igpu_energy_uj(self.sysfs.as_ref(), card_path),
                }
            };

            if let Some(curr_uj) = energy_opt {
                let curr_boottime = read_boottime();
                let mut update_baseline = true;
                if let Some((ref prev_card, prev_uj, prev_t, prev_bt)) =
                    self.intel_prev_hwmon_energy
                {
                    if prev_card.as_path() == card_path {
                        if now <= prev_t {
                            update_baseline = false;
                        } else {
                            let monotonic_dt = now.saturating_duration_since(prev_t);
                            if !suspend_gap_detected(prev_bt, curr_boottime, monotonic_dt) {
                                let dt = monotonic_dt.as_secs_f64();
                                if dt > 0.0 {
                                    let delta_uj = if curr_uj >= prev_uj {
                                        Some(curr_uj - prev_uj)
                                    } else if prev_uj <= u64::from(u32::MAX)
                                        && curr_uj <= u64::from(u32::MAX)
                                    {
                                        // Guard against non-wrap driver resets (e.g. energy1_input -> 0
                                        // after long dt): bound wrapped delta to both 500 J absolute
                                        // and a plausible iGPU power envelope for the elapsed dt.
                                        const MAX_IGPU_WRAP_DELTA_UJ: u64 = 500_000_000;
                                        const MAX_IGPU_WRAP_POWER_W: f64 = 150.0;
                                        let wrapped = u64::from(u32::MAX) - prev_uj + 1 + curr_uj;
                                        let max_for_dt_uj =
                                            (MAX_IGPU_WRAP_POWER_W * dt * 1_000_000.0) as u64;
                                        let max_allowed_uj =
                                            MAX_IGPU_WRAP_DELTA_UJ.min(max_for_dt_uj);
                                        (wrapped > 0 && wrapped <= max_allowed_uj)
                                            .then_some(wrapped)
                                    } else {
                                        None
                                    };
                                    if let Some(duj) = delta_uj {
                                        let watts = duj as f64 / 1_000_000.0 / dt;
                                        if watts.is_finite() && (0.0..=1000.0).contains(&watts) {
                                            snap.power_w = Some(watts);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if update_baseline {
                    self.intel_prev_hwmon_energy =
                        Some((card_path.to_path_buf(), curr_uj, now, curr_boottime));
                }
            } else {
                self.intel_prev_hwmon_energy = None;
            }
        } else {
            self.intel_prev_hwmon_energy = None;
        }
        snap
    }

    fn poll_amd_igpu(&mut self, hwmon_dir: &Path, now: Instant) -> IGpuSnapshot {
        if let Some((ref cached, refreshed_at_cycle)) = self.amd_igpu_cache {
            if cached.hwmon.hwmon_dir.as_path() == hwmon_dir
                && self.cycle_counter.wrapping_sub(refreshed_at_cycle) < DISCOVERY_REFRESH_CYCLES
            {
                return read_amd_igpu_cached(self.sysfs.as_ref(), cached, now);
            }
        }
        let (snap, resolved) = resolve_and_read_amd_igpu(self.sysfs.as_ref(), hwmon_dir, now);
        self.amd_igpu_cache = Some((resolved, self.cycle_counter));
        snap
    }

    /// Discovers both NVIDIA and AMD discrete GPUs under `/sys/bus/pci/devices` in a single pass.
    fn discover_dgpu_pci_devices(&self) -> (Vec<CachedNvidiaDevice>, Option<CachedAmdDgpu>) {
        let pci_root = self.pci_root();
        let Ok(mut entries) = self.sysfs.read_dir(&pci_root) else {
            return (Vec::new(), None);
        };
        entries.sort();

        let mut nvidia_devices = Vec::new();
        let mut amd_dgpu: Option<CachedAmdDgpu> = None;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PciVendorKind {
            Nvidia,
            Amd,
            Other,
            Missing,
        }
        let is_display_class = |raw: &str| {
            let t = raw.trim().as_bytes();
            (t.len() >= 4
                && t[0] == b'0'
                && (t[1] == b'x' || t[1] == b'X')
                && t[2] == b'0'
                && t[3] == b'3')
                || (t.len() >= 2 && t[0] == b'0' && t[1] == b'3')
        };

        for mut base in entries {
            base.push("vendor");
            let mut vendor_kind = PciVendorKind::Missing;
            let _ = self.sysfs.read_with_str(&base, &mut |v_str| {
                vendor_kind = if v_str.trim().eq_ignore_ascii_case(NVIDIA_PCI_VENDOR_ID) {
                    PciVendorKind::Nvidia
                } else if Self::parse_pci_hex_u16(v_str) == Some(0x1002) {
                    PciVendorKind::Amd
                } else {
                    PciVendorKind::Other
                };
            });
            base.pop();

            match vendor_kind {
                PciVendorKind::Nvidia => {
                    base.push("class");
                    let mut display_cls = false;
                    let ok = self
                        .sysfs
                        .read_with_str(&base, &mut |class| {
                            display_cls = is_display_class(class);
                        })
                        .is_ok();
                    base.pop();
                    if !ok || !display_cls {
                        continue;
                    }
                    let bdf_str = base
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default()
                        .to_string();
                    nvidia_devices.push(CachedNvidiaDevice::new(base, bdf_str));
                    continue;
                }
                PciVendorKind::Other => continue,
                PciVendorKind::Amd | PciVendorKind::Missing => {}
            }

            if amd_dgpu.is_some() {
                continue;
            }

            let (vendor, dev_id) = if vendor_kind == PciVendorKind::Amd {
                base.push("device");
                let mut did = None;
                let _ = self.sysfs.read_with_str(&base, &mut |s| {
                    did = Self::parse_pci_hex_u16(s);
                });
                base.pop();
                if did.is_none() {
                    let (_, uevent_did) = Self::read_pci_vendor_device(self.sysfs.as_ref(), &base);
                    did = uevent_did;
                }
                (Some(0x1002), did)
            } else {
                Self::read_pci_vendor_device(self.sysfs.as_ref(), &base)
            };

            if vendor != Some(0x1002) {
                continue;
            }
            base.push("class");
            let mut display_cls = false;
            let class_ok = self
                .sysfs
                .read_with_str(&base, &mut |class| {
                    display_cls = is_display_class(class);
                })
                .is_ok();
            base.pop();
            if !class_ok || !display_cls {
                continue;
            }
            if dev_id.is_some_and(|did| Self::AMD_IGPU_DEVICE_IDS.contains(&did)) {
                continue;
            }
            base.push("boot_vga");
            let mut is_boot_vga = false;
            let _ = self.sysfs.read_with_str(&base, &mut |v| {
                is_boot_vga = v.trim() == "1";
            });
            base.pop();
            if dev_id.is_none() && is_boot_vga {
                continue;
            }
            let mut hwmon_path = None;
            base.push("hwmon");
            if let Ok(mut hwmons) = self.sysfs.read_dir(&base) {
                hwmons.sort();
                hwmon_path = hwmons.into_iter().next();
            }
            base.pop();
            amd_dgpu = Some(CachedAmdDgpu::new(self.sysfs.as_ref(), base, hwmon_path));
        }

        (nvidia_devices, amd_dgpu)
    }

    fn ensure_dgpu_discovery_cache(&mut self, force_refresh: bool) {
        let needs_refresh = force_refresh
            || self.dgpu_discovery_cache.as_ref().is_none_or(|c| {
                self.cycle_counter.wrapping_sub(c.refreshed_at_cycle) >= DISCOVERY_REFRESH_CYCLES
            });
        if needs_refresh {
            let (nvidia_devices, amd_dgpu) = self.discover_dgpu_pci_devices();
            self.dgpu_discovery_cache = Some(CachedDgpuDiscovery {
                nvidia_devices,
                amd_dgpu,
                refreshed_at_cycle: self.cycle_counter,
            });
        }
    }

    /// Polls NVIDIA dGPU respecting D3cold guard, BDF-keyed caching, and hardware freshness.
    /// Returns `(nvidia_present, snapshot, is_new_hw_measurement)`.
    fn poll_nvidia_dgpu(&mut self, now: Instant) -> (bool, Option<DGpuSnapshot>, bool) {
        let mut retried = false;
        let (first_active, active_bdfs) = loop {
            let devices: &[CachedNvidiaDevice] = self
                .dgpu_discovery_cache
                .as_ref()
                .map(|c| c.nvidia_devices.as_slice())
                .unwrap_or(&[]);

            let mut active_bdfs = if !self.nvidia_cache.is_empty() && devices.len() > 1 {
                Some(HashSet::with_capacity(devices.len()))
            } else {
                None
            };
            let mut first_active: Option<(usize, &'static str)> = None;
            let mut disappeared = false;

            for (idx, dev) in devices.iter().enumerate() {
                let mut rt_kind: Option<&'static str> = None;
                match self
                    .sysfs
                    .read_with_str(&dev.runtime_status_path, &mut |status| {
                        rt_kind = match status.trim() {
                            "active" => Some("active"),
                            "unsupported" => Some("unsupported"),
                            _ => None,
                        };
                    }) {
                    Ok(()) => {
                        if let Some(status) = rt_kind {
                            if !dev.bdf.is_empty() {
                                if let Some(ref mut set) = active_bdfs {
                                    set.insert(dev.bdf.clone());
                                }
                                if first_active.is_none() {
                                    first_active = Some((idx, status));
                                }
                            }
                        }
                    }
                    Err(_) => {
                        if !self.sysfs.exists(&dev.base) {
                            disappeared = true;
                            break;
                        }
                    }
                }
            }

            if disappeared && !retried {
                retried = true;
                self.ensure_dgpu_discovery_cache(true);
                continue;
            }

            break (first_active, active_bdfs);
        };

        let devices: &[CachedNvidiaDevice] = self
            .dgpu_discovery_cache
            .as_ref()
            .map(|c| c.nvidia_devices.as_slice())
            .unwrap_or(&[]);

        if devices.is_empty() {
            self.nvidia_cache.clear();
            return (false, None, false);
        }

        let Some((active_idx, rt_status)) = first_active else {
            self.nvidia_cache.clear();
            let first_bdf = (!devices[0].bdf.is_empty()).then(|| devices[0].bdf.clone());
            return (
                true,
                Some(DGpuSnapshot::sleeping_nvidia(first_bdf, now)),
                false,
            );
        };

        let active_dev = &devices[active_idx];

        if let Some(ref bdfs) = active_bdfs {
            self.nvidia_cache.retain(|bdf, _| bdfs.contains(bdf));
        } else if !self.nvidia_cache.is_empty() {
            let active_bdf = active_dev.bdf.as_str();
            self.nvidia_cache.retain(|bdf, _| bdf == active_bdf);
        }

        if !self.dgpu_d0_metrics {
            self.nvidia_cache.remove(&active_dev.bdf);
            return (
                true,
                Some(DGpuSnapshot::empty(
                    GpuVendor::Nvidia,
                    Some(active_dev.bdf.clone()),
                    false,
                    false,
                    now,
                )),
                false,
            );
        }

        let Some(ref nvml) = self.config.nvml else {
            return (
                true,
                Some(DGpuSnapshot::empty(
                    GpuVendor::Nvidia,
                    Some(active_dev.bdf.clone()),
                    false,
                    true,
                    now,
                )),
                false,
            );
        };

        if !nvidia_device_telemetry_due_with_paths(
            self.sysfs.as_ref(),
            self.cycle_counter,
            &active_dev.power_control_path,
            rt_status,
        ) {
            let curr_boottime = read_boottime();
            if let Some((cached, cached_bt)) = self.nvidia_cache.get(&active_dev.bdf) {
                if self.dgpu_cache_is_fresh(cached.collected_at, *cached_bt, now, curr_boottime) {
                    let mut out = cached.clone();
                    out.from_cache = true;
                    return (true, Some(out), false);
                }
            }
            self.nvidia_cache.remove(&active_dev.bdf);
            return (true, None, false);
        }

        let snap = match nvml.get_telemetry_snapshot_by_bdf(&active_dev.bdf) {
            Ok(snap) => snap,
            Err(NvmlError::GpuSuspended) => {
                self.nvidia_cache.remove(&active_dev.bdf);
                return (
                    true,
                    Some(DGpuSnapshot::sleeping_nvidia(
                        Some(active_dev.bdf.clone()),
                        now,
                    )),
                    false,
                );
            }
            Err(_) => {
                self.nvidia_cache.remove(&active_dev.bdf);
                return (true, None, false);
            }
        };

        let sample = DGpuSnapshot {
            vendor: GpuVendor::Nvidia,
            bdf: Some(active_dev.bdf.clone()),
            is_sleeping: false,
            from_cache: false,
            d0_metrics_usage: true,
            temp_c: snap.temperature_c.map(f64::from),
            core_freq_mhz: snap.core_clock_mhz.map(f64::from),
            max_core_freq_mhz: snap.max_core_clock_mhz.map(f64::from),
            vram_freq_mhz: snap.vram_clock_mhz.map(f64::from),
            power_w: snap.power_usage_mw.map(|mw| f64::from(mw) / 1000.0),
            default_power_limit_w: snap.default_power_limit_mw.map(|mw| f64::from(mw) / 1000.0),
            max_power_limit_w: snap.max_power_limit_mw.map(|mw| f64::from(mw) / 1000.0),
            enforced_power_limit_w: snap.enforced_limit_mw.map(|mw| f64::from(mw) / 1000.0),
            compute_util_pct: snap.utilization.map(|u| u.gpu),
            memory_util_pct: snap.utilization.map(|u| u.memory),
            vram_used_mib: snap.memory.map(|m| m.used / (1024 * 1024)),
            vram_total_mib: snap.memory.map(|m| m.total / (1024 * 1024)),
            perf_limit_reason: snap.perf_limit_reason,
            encoder_util_pct: snap.encoder_util_pct,
            decoder_util_pct: snap.decoder_util_pct,
            current_pstate: snap.current_pstate,
            gr_clock_offset_mhz: snap.gr_clock_offset_mhz,
            mem_clock_offset_mhz: snap.mem_clock_offset_mhz,
            core_voltage_mv: snap.core_voltage_mv,
            collected_at: now,
        };
        self.nvidia_cache
            .insert(active_dev.bdf.clone(), (sample.clone(), read_boottime()));
        (true, Some(sample), true)
    }

    fn poll_dgpu(&mut self, now: Instant) -> (Option<DGpuSnapshot>, bool) {
        self.ensure_dgpu_discovery_cache(false);

        let (nv_present, nv, is_new) = self.poll_nvidia_dgpu(now);
        if nv_present {
            self.amd_cache = None;
            return (nv, is_new);
        }

        let amd: &CachedAmdDgpu = if let Some(ref amd_hwmon) = self.config.amd_dgpu_hwmon {
            let needs_init = self.configured_amd_dgpu.as_ref().is_none_or(|(_, cycle)| {
                self.cycle_counter.wrapping_sub(*cycle) >= DISCOVERY_REFRESH_CYCLES
            });
            if needs_init {
                let resolved = CachedAmdDgpu::new(
                    self.sysfs.as_ref(),
                    amd_hwmon.join("device"),
                    Some(amd_hwmon.clone()),
                );
                self.configured_amd_dgpu = Some((resolved, self.cycle_counter));
            }
            let Some((ref amd, _)) = self.configured_amd_dgpu else {
                return (None, false);
            };
            amd
        } else {
            let vanished = self
                .dgpu_discovery_cache
                .as_ref()
                .and_then(|c| c.amd_dgpu.as_ref())
                .is_some_and(|amd| {
                    !self.sysfs.exists(&amd.pci_dir)
                        || amd
                            .hwmon
                            .as_ref()
                            .is_some_and(|h| !self.sysfs.exists(&h.hwmon_dir))
                });
            if vanished {
                self.ensure_dgpu_discovery_cache(true);
            }
            let Some(amd) = self
                .dgpu_discovery_cache
                .as_ref()
                .and_then(|c| c.amd_dgpu.as_ref())
            else {
                self.amd_cache = None;
                return (None, false);
            };
            amd
        };

        let mut rt_awake = false;
        let mut rt_unsupported = false;
        let _ = self.sysfs.read_with_str(
            &amd.runtime_status_path,
            &mut |status| match status.trim() {
                "active" => rt_awake = true,
                "unsupported" => {
                    rt_awake = true;
                    rt_unsupported = true;
                }
                _ => {}
            },
        );
        // Fail-closed: only treat AMD dGPU as awake when runtime_status explicitly confirms active/unsupported.
        let is_sleeping = !rt_awake;
        let bdf = amd.bdf.clone();

        if is_sleeping {
            self.amd_cache = None;
            return (
                Some(DGpuSnapshot::empty(GpuVendor::Amd, bdf, true, false, now)),
                false,
            );
        }

        if !self.dgpu_d0_metrics {
            self.amd_cache = None;
            return (
                Some(DGpuSnapshot::empty(GpuVendor::Amd, bdf, false, false, now)),
                false,
            );
        }

        // Respect runtime PM autosuspend cadence unless power/control is explicitly "on" or
        // runtime PM is "unsupported" so hwmon reads fail closed and do not block D3cold entry.
        let amd_due = rt_unsupported || self.cycle_counter.is_multiple_of(20) || {
            let mut power_on = false;
            let _ = self.sysfs.read_with_str(&amd.power_control_path, &mut |c| {
                power_on = c.trim() == "on";
            });
            power_on
        };
        if !amd_due {
            let curr_boottime = read_boottime();
            if let Some((ref cached, cached_bt)) = self.amd_cache {
                if cached.bdf == bdf
                    && self.dgpu_cache_is_fresh(cached.collected_at, cached_bt, now, curr_boottime)
                {
                    let mut out = cached.clone();
                    out.from_cache = true;
                    return (Some(out), false);
                }
            }
            self.amd_cache = None;
            return (None, false);
        }

        // Secondary runtime PM guard immediately before hwmon read to narrow the D3cold TOCTOU window
        // under `power/control == "auto"`.
        let mut pre_read_awake = false;
        let _ = self
            .sysfs
            .read_with_str(&amd.runtime_status_path, &mut |status| {
                pre_read_awake = matches!(status.trim(), "active" | "unsupported");
            });
        if !pre_read_awake {
            self.amd_cache = None;
            return (
                Some(DGpuSnapshot::empty(GpuVendor::Amd, bdf, true, false, now)),
                false,
            );
        }

        let (temp_c, power_w, core_freq_mhz) = amd
            .hwmon
            .as_ref()
            .map(|hw| hw.read(self.sysfs.as_ref()))
            .unwrap_or((None, None, None));

        // Post-read guard: drop metrics if the GPU transitioned out of active during the hwmon read.
        let mut post_read_awake = false;
        let _ = self
            .sysfs
            .read_with_str(&amd.runtime_status_path, &mut |status| {
                post_read_awake = matches!(status.trim(), "active" | "unsupported");
            });
        if !post_read_awake {
            self.amd_cache = None;
            return (
                Some(DGpuSnapshot::empty(GpuVendor::Amd, bdf, true, false, now)),
                false,
            );
        }

        let mut sample = DGpuSnapshot::empty(GpuVendor::Amd, bdf, false, true, now);
        sample.temp_c = temp_c;
        sample.power_w = power_w;
        sample.core_freq_mhz = core_freq_mhz;
        self.amd_cache = Some((sample.clone(), read_boottime()));
        (Some(sample), true)
    }

    /// Runs one telemetry cycle, stores fresh finite values in [`MetricsHistoryStore`], and returns the snapshot.
    pub fn poll(&mut self, now: Instant, timestamp_ms: i64) -> TelemetrySnapshot {
        let mut batch = [(MetricId::CpuTemp, 0i64, 0.0f64); 8];
        let mut batch_len = 0usize;

        let cpu = self.cpu_reader.sample(self.sysfs.as_ref(), now);
        if let Some(t) = cpu.temp_c {
            batch[batch_len] = (MetricId::CpuTemp, timestamp_ms, t);
            batch_len += 1;
        }
        if let Some(p) = cpu.power_w {
            batch[batch_len] = (MetricId::CpuPower, timestamp_ms, p);
            batch_len += 1;
        }
        if let Some(f) = cpu.freq_mhz {
            batch[batch_len] = (MetricId::CpuFrequency, timestamp_ms, f64::from(f));
            batch_len += 1;
        }

        let igpu = if let Some(card_path) = self.config.intel_card_path.clone() {
            Some(self.poll_intel_igpu(&card_path, now))
        } else if let Some(hwmon) = self.config.amd_igpu_hwmon.clone() {
            Some(self.poll_amd_igpu(&hwmon, now))
        } else {
            match self.get_or_discover_igpu() {
                DiscoveredIGpu::Intel(card_path) => Some(self.poll_intel_igpu(&card_path, now)),
                DiscoveredIGpu::Amd(hwmon) => Some(self.poll_amd_igpu(&hwmon, now)),
                DiscoveredIGpu::None => None,
            }
        };

        let (dgpu, dgpu_is_new) = self.poll_dgpu(now);
        if dgpu_is_new {
            if let Some(ref d) = dgpu {
                if !d.is_sleeping {
                    if let Some(t) = d.temp_c {
                        batch[batch_len] = (MetricId::GpuTemp, timestamp_ms, t);
                        batch_len += 1;
                    }
                    if let Some(p) = d.power_w {
                        batch[batch_len] = (MetricId::GpuPower, timestamp_ms, p);
                        batch_len += 1;
                    }
                    if let Some(f) = d.core_freq_mhz {
                        batch[batch_len] = (MetricId::GpuFrequency, timestamp_ms, f);
                        batch_len += 1;
                    }
                    if let Some(vf) = d.vram_freq_mhz {
                        batch[batch_len] = (MetricId::GpuVramFrequency, timestamp_ms, vf);
                        batch_len += 1;
                    }
                    if let Some(mv) = d.core_voltage_mv {
                        batch[batch_len] = (MetricId::GpuCoreVoltage, timestamp_ms, f64::from(mv));
                        batch_len += 1;
                    }
                }
            }
        }

        if batch_len > 0 {
            self.history.push_batch(&batch[..batch_len]);
        }

        self.cycle_counter = self.cycle_counter.wrapping_add(1);

        TelemetrySnapshot {
            timestamp_ms,
            collected_at: now,
            cpu,
            igpu,
            dgpu,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MockSysfs;

    #[test]
    fn reset_energy_baselines_clears_cpu_rapl_and_intel_hwmon_baselines() {
        let sysfs = Arc::new(MockSysfs::new());
        let rapl_dir = PathBuf::from("/sys/class/powercap/intel-rapl:0");
        sysfs.set_file(rapl_dir.join("name"), "package-0\n");
        sysfs.set_file(rapl_dir.join("energy_uj"), "10000000\n");
        sysfs.set_file(rapl_dir.join("max_energy_range_uj"), "262143328850\n");

        let card_dir = PathBuf::from("/sys/class/drm/card0");
        sysfs.set_file(card_dir.join("device/vendor"), "0x8086\n");
        sysfs.set_file(card_dir.join("device/device"), "0x7d51\n");
        sysfs.set_file(card_dir.join("device/hwmon/hwmon0/name"), "i915\n");
        sysfs.set_file(
            card_dir.join("device/hwmon/hwmon0/energy1_input"),
            "5000000\n",
        );

        let config = TelemetryConfig {
            sys_root: PathBuf::from("/"),
            intel_card_path: Some(card_dir.clone()),
            ..TelemetryConfig::default()
        };
        let history = Arc::new(MetricsHistoryStore::new());
        let mut collector = TelemetryCollector::new(sysfs.clone(), config, history);

        let t0 = Instant::now();
        let s0 = collector.poll(t0, 1000);
        assert!(s0.cpu.power_w.is_none());
        assert!(s0.igpu.as_ref().and_then(|g| g.power_w).is_none());

        // Advance 1s: +20W CPU, +5W iGPU.
        sysfs.set_file(rapl_dir.join("energy_uj"), "30000000\n");
        sysfs.set_file(
            card_dir.join("device/hwmon/hwmon0/energy1_input"),
            "10000000\n",
        );
        let t1 = t0 + Duration::from_secs(1);
        let s1 = collector.poll(t1, 2000);
        assert!((s1.cpu.power_w.unwrap() - 20.0).abs() < 1e-6);
        assert!((s1.igpu.as_ref().unwrap().power_w.unwrap() - 5.0).abs() < 1e-6);

        // Reset energy baselines (simulating suspend/resume hook).
        collector.reset_energy_baselines();

        // Huge jump right after reset must yield None instead of a spike.
        sysfs.set_file(rapl_dir.join("energy_uj"), "530000000\n");
        sysfs.set_file(
            card_dir.join("device/hwmon/hwmon0/energy1_input"),
            "210000000\n",
        );
        let t2 = t1 + Duration::from_secs(1);
        let s2 = collector.poll(t2, 3000);
        assert!(s2.cpu.power_w.is_none());
        assert!(s2.igpu.as_ref().and_then(|g| g.power_w).is_none());

        // Subsequent normal sample computes accurate deltas from the new baseline.
        sysfs.set_file(rapl_dir.join("energy_uj"), "545000000\n");
        sysfs.set_file(
            card_dir.join("device/hwmon/hwmon0/energy1_input"),
            "214000000\n",
        );
        let t3 = t2 + Duration::from_secs(1);
        let s3 = collector.poll(t3, 4000);
        assert!((s3.cpu.power_w.unwrap() - 15.0).abs() < 1e-6);
        assert!((s3.igpu.as_ref().unwrap().power_w.unwrap() - 4.0).abs() < 1e-6);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn intel_hwmon_energy_resets_baseline_on_boottime_suspend_gap() {
        let sysfs = Arc::new(MockSysfs::new());
        let card_dir = PathBuf::from("/sys/class/drm/card0");
        sysfs.set_file(card_dir.join("device/vendor"), "0x8086\n");
        sysfs.set_file(card_dir.join("device/device"), "0x7d51\n");
        sysfs.set_file(card_dir.join("device/hwmon/hwmon0/name"), "i915\n");
        sysfs.set_file(
            card_dir.join("device/hwmon/hwmon0/energy1_input"),
            "5000000\n",
        );

        let config = TelemetryConfig {
            sys_root: PathBuf::from("/"),
            intel_card_path: Some(card_dir.clone()),
            ..TelemetryConfig::default()
        };
        let history = Arc::new(MetricsHistoryStore::new());
        let mut collector = TelemetryCollector::new(sysfs.clone(), config, history);

        let t0 = Instant::now();
        let curr_bt = read_boottime().expect("CLOCK_BOOTTIME available on Linux");
        // Seed baseline with CLOCK_BOOTTIME 60s earlier than now while monotonic_dt will be 1s.
        collector.intel_prev_hwmon_energy = Some((
            card_dir.clone(),
            5_000_000,
            t0,
            Some(curr_bt.saturating_sub(Duration::from_secs(60))),
        ));

        // Large energy delta across suspend gap must be suppressed and re-baselined.
        sysfs.set_file(
            card_dir.join("device/hwmon/hwmon0/energy1_input"),
            "305000000\n",
        );
        let t1 = t0 + Duration::from_secs(1);
        let s1 = collector.poll(t1, 2000);
        assert!(
            s1.igpu.as_ref().and_then(|g| g.power_w).is_none(),
            "suspend gap must suppress hwmon power spike"
        );

        // Following normal sample (+6J over 1s) reports 6W from the reset baseline.
        sysfs.set_file(
            card_dir.join("device/hwmon/hwmon0/energy1_input"),
            "311000000\n",
        );
        let t2 = t1 + Duration::from_secs(1);
        let s2 = collector.poll(t2, 3000);
        let watts = s2.igpu.as_ref().unwrap().power_w.unwrap();
        assert!((watts - 6.0).abs() < 1e-6, "expected 6.0 W, got {watts}");
    }

    #[test]
    fn amd_dgpu_runtime_status_is_fail_closed_and_respects_auto_cadence() {
        let sysfs = Arc::new(MockSysfs::default());
        let hwmon_dir = PathBuf::from("/sys/class/hwmon/hwmon4");
        let pci_dir = hwmon_dir.join("device");
        sysfs.set_file(
            pci_dir.join("vendor"),
            "0x1002
",
        );
        sysfs.set_file(
            pci_dir.join("class"),
            "0x030000
",
        );
        sysfs.set_file(
            pci_dir.join("boot_vga"),
            "0
",
        );
        sysfs.set_file(
            pci_dir.join("uevent"),
            "PCI_SLOT_NAME=0000:03:00.0
",
        );
        sysfs.set_file(
            hwmon_dir.join("temp1_input"),
            "54000
",
        );
        sysfs.set_file(
            hwmon_dir.join("power1_average"),
            "18000000
",
        );
        sysfs.set_file(
            hwmon_dir.join("freq1_input"),
            "1200000000
",
        );

        let config = TelemetryConfig {
            sys_root: PathBuf::from("/"),
            amd_dgpu_hwmon: Some(hwmon_dir.clone()),
            ..TelemetryConfig::default()
        };
        let history = Arc::new(MetricsHistoryStore::new());
        let mut collector = TelemetryCollector::new(sysfs.clone(), config, history);

        let t0 = Instant::now();
        // Missing power/runtime_status must fail closed as sleeping (never read hwmon).
        let s_missing = collector.poll(t0, 1000);
        let d0 = s_missing.dgpu.expect("amd snapshot");
        assert!(d0.is_sleeping, "missing runtime_status must fail closed");
        assert!(d0.temp_c.is_none());

        // Unknown/transitional state ("resuming") must also fail closed.
        sysfs.set_file(
            pci_dir.join("power/runtime_status"),
            "resuming
",
        );
        let s_resuming = collector.poll(t0 + Duration::from_secs(1), 2000);
        let d1 = s_resuming.dgpu.expect("amd snapshot");
        assert!(d1.is_sleeping, "resuming runtime_status must fail closed");
        assert!(d1.temp_c.is_none());

        // Active with power/control=auto: cycle 0 polls live, cycle 1 serves cache without re-reading hwmon.
        sysfs.set_file(
            pci_dir.join("power/runtime_status"),
            "active
",
        );
        sysfs.set_file(
            pci_dir.join("power/control"),
            "auto
",
        );
        collector.cycle_counter = 0;
        let s_live = collector.poll(t0 + Duration::from_secs(2), 3000);
        let d_live = s_live.dgpu.expect("live amd snapshot");
        assert!(!d_live.is_sleeping);
        assert!(!d_live.from_cache);
        assert_eq!(d_live.temp_c, Some(54.0));

        // Update hwmon temperature; on cycle 1 with control=auto it must NOT poll hwmon (serves cache).
        sysfs.set_file(
            hwmon_dir.join("temp1_input"),
            "77000
",
        );
        let s_cached = collector.poll(t0 + Duration::from_secs(3), 4000);
        let d_cached = s_cached.dgpu.expect("cached amd snapshot");
        assert!(d_cached.from_cache);
        assert_eq!(d_cached.temp_c, Some(54.0));

        // With power/control=on, every cycle polls live.
        sysfs.set_file(
            pci_dir.join("power/control"),
            "on
",
        );
        let s_on = collector.poll(t0 + Duration::from_secs(4), 5000);
        let d_on = s_on.dgpu.expect("live amd snapshot with control=on");
        assert!(!d_on.from_cache);
        assert_eq!(d_on.temp_c, Some(77.0));
    }

    #[test]
    fn amd_dgpu_cache_cleared_on_unplug_and_rejects_mismatched_bdf() {
        let sysfs = Arc::new(MockSysfs::default());
        let pci_dir = PathBuf::from("/sys/bus/pci/devices/0000:03:00.0");
        let hwmon_dir = pci_dir.join("hwmon/hwmon3");
        sysfs.set_file(pci_dir.join("vendor"), "0x1002\n");
        sysfs.set_file(pci_dir.join("device"), "0x7480\n");
        sysfs.set_file(pci_dir.join("class"), "0x030000\n");
        sysfs.set_file(pci_dir.join("power/runtime_status"), "active\n");
        sysfs.set_file(pci_dir.join("power/control"), "auto\n");
        sysfs.set_file(hwmon_dir.join("name"), "amdgpu\n");
        sysfs.set_file(hwmon_dir.join("temp1_input"), "61000\n");

        let history = Arc::new(MetricsHistoryStore::new());
        let mut collector = TelemetryCollector::new(
            sysfs.clone(),
            TelemetryConfig {
                sys_root: PathBuf::from("/"),
                ..TelemetryConfig::default()
            },
            history,
        );

        let t0 = Instant::now();
        let live = collector.poll(t0, 1000).dgpu.expect("initial amd sample");
        assert!(!live.from_cache);
        assert_eq!(live.bdf.as_deref(), Some("0000:03:00.0"));
        assert_eq!(live.temp_c, Some(61.0));
        assert!(collector.amd_cache.is_some());

        // Simulate hot-unplug of AMD dGPU: cache must be cleared on discovery miss.
        sysfs.remove_file(pci_dir.join("vendor"));
        sysfs.remove_file(pci_dir.join("device"));
        sysfs.remove_file(pci_dir.join("class"));
        sysfs.remove_file(pci_dir.join("power/runtime_status"));
        sysfs.remove_file(pci_dir.join("power/control"));
        sysfs.remove_file(hwmon_dir.join("name"));
        sysfs.remove_file(hwmon_dir.join("temp1_input"));
        let unplugged = collector.poll(t0 + Duration::from_secs(1), 2000);
        assert!(unplugged.dgpu.is_none());
        assert!(
            collector.amd_cache.is_none(),
            "amd_cache must be cleared when AMD dGPU disappears"
        );

        // Even if amd_cache holds a stale entry from a different BDF, cache hit must reject it.
        let pci_dir2 = PathBuf::from("/sys/bus/pci/devices/0000:04:00.0");
        let hwmon_dir2 = pci_dir2.join("hwmon/hwmon4");
        sysfs.set_file(pci_dir2.join("vendor"), "0x1002\n");
        sysfs.set_file(pci_dir2.join("device"), "0x7480\n");
        sysfs.set_file(pci_dir2.join("class"), "0x030000\n");
        sysfs.set_file(pci_dir2.join("power/runtime_status"), "active\n");
        sysfs.set_file(pci_dir2.join("power/control"), "auto\n");
        sysfs.set_file(hwmon_dir2.join("name"), "amdgpu\n");
        sysfs.set_file(hwmon_dir2.join("temp1_input"), "48000\n");
        collector.dgpu_discovery_cache = None;
        collector.amd_cache = Some((live, read_boottime()));
        collector.cycle_counter = 1; // non-due cycle
        let mismatched = collector.poll(t0 + Duration::from_secs(2), 3000);
        assert!(
            mismatched.dgpu.is_none(),
            "cached AMD sample with old BDF must not be served for new BDF"
        );
        assert!(collector.amd_cache.is_none());
    }

    #[test]
    fn dgpu_cache_invalidates_across_boottime_suspend_gap_and_reset_baselines() {
        let sysfs = Arc::new(MockSysfs::default());
        let pci_dir = PathBuf::from("/sys/bus/pci/devices/0000:03:00.0");
        let hwmon_dir = pci_dir.join("hwmon/hwmon3");
        sysfs.set_file(pci_dir.join("vendor"), "0x1002\n");
        sysfs.set_file(pci_dir.join("device"), "0x7480\n");
        sysfs.set_file(pci_dir.join("class"), "0x030000\n");
        sysfs.set_file(pci_dir.join("power/runtime_status"), "active\n");
        sysfs.set_file(pci_dir.join("power/control"), "auto\n");
        sysfs.set_file(hwmon_dir.join("name"), "amdgpu\n");
        sysfs.set_file(hwmon_dir.join("temp1_input"), "55000\n");

        let history = Arc::new(MetricsHistoryStore::new());
        let mut collector = TelemetryCollector::new(
            sysfs,
            TelemetryConfig {
                sys_root: PathBuf::from("/"),
                ..TelemetryConfig::default()
            },
            history,
        );

        let t0 = Instant::now();
        let live = collector.poll(t0, 1000).dgpu.expect("initial amd sample");
        assert!(!live.from_cache);

        // Simulate a 10-minute suspend gap via CLOCK_BOOTTIME divergence while monotonic delta is 1s.
        if let Some(curr_bt) = read_boottime() {
            let pre_suspend_bt = curr_bt.saturating_sub(Duration::from_secs(600));
            if let Some((_, ref mut bt)) = collector.amd_cache {
                *bt = Some(pre_suspend_bt);
            }
            let post_resume = collector.poll(t0 + Duration::from_secs(1), 2000);
            assert!(
                post_resume.dgpu.is_none(),
                "pre-suspend cached dGPU snapshot must be invalidated on boottime suspend gap"
            );
            assert!(collector.amd_cache.is_none());
        }

        // Direct resume hook (reset_energy_baselines) must also drop cached dGPU snapshots.
        collector.cycle_counter = 0;
        assert!(collector
            .poll(t0 + Duration::from_secs(2), 3000)
            .dgpu
            .is_some());
        assert!(collector.amd_cache.is_some());
        collector.reset_energy_baselines();
        assert!(collector.amd_cache.is_none());
        assert!(collector.nvidia_cache.is_empty());
    }
}
