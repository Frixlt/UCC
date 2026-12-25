// SPDX-License-Identifier: GPL-3.0-or-later
use super::topology::parse_cpu_range_list;
use crate::sysfs::{SysfsError, SysfsRoot};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn make_sysfs_root(base: &Path) -> Arc<SysfsRoot> {
    if base.starts_with("/sys") || base.starts_with("/proc") {
        Arc::new(SysfsRoot::production())
    } else {
        Arc::new(SysfsRoot::custom(base))
    }
}

/// Supported CPU scaling drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScalingDriver {
    AcpiCpufreq,
    IntelPstate,
    AmdPstate,
    AmdPstateEpp,
    Unknown,
}

impl ScalingDriver {
    pub fn from_driver_str(s: &str) -> Self {
        match s.trim() {
            "acpi-cpufreq" => Self::AcpiCpufreq,
            "intel_pstate" => Self::IntelPstate,
            "amd-pstate" => Self::AmdPstate,
            "amd-pstate-epp" => Self::AmdPstateEpp,
            _ => Self::Unknown,
        }
    }
}

/// Controller for a single logical CPU core via sysfs (`SysfsRoot` + `O_NOFOLLOW`).
#[derive(Debug, Clone)]
pub struct LogicalCpu {
    pub base_path: PathBuf,
    pub core_index: u32,
    pub cpu_path: PathBuf,
    pub cpufreq_path: PathBuf,
    online_path: PathBuf,
    scaling_cur_freq_path: PathBuf,
    scaling_min_freq_path: PathBuf,
    scaling_max_freq_path: PathBuf,
    scaling_available_frequencies_path: PathBuf,
    scaling_driver_path: PathBuf,
    epp_available_path: PathBuf,
    epp_path: PathBuf,
    available_governors_path: PathBuf,
    scaling_governor_path: PathBuf,
    cpuinfo_min_freq_path: PathBuf,
    cpuinfo_max_freq_path: PathBuf,
    base_frequency_path: PathBuf,
    sysfs: Arc<SysfsRoot>,
}

impl LogicalCpu {
    pub fn new(base: impl Into<PathBuf>, index: u32) -> Self {
        let base_path = base.into();
        let sysfs = make_sysfs_root(&base_path);
        Self::with_sysfs(base_path, index, sysfs)
    }

    fn with_sysfs(base_path: PathBuf, index: u32, sysfs: Arc<SysfsRoot>) -> Self {
        let cpu_path = base_path.join(format!("cpu{}", index));
        let cpufreq_path = cpu_path.join("cpufreq");
        let is_prod = sysfs.root_path() == Path::new("/");
        let resolve = |p: PathBuf| -> PathBuf {
            if is_prod {
                p
            } else {
                p.strip_prefix(&base_path)
                    .map(Path::to_path_buf)
                    .unwrap_or(p)
            }
        };
        let online_path = resolve(cpu_path.join("online"));
        let scaling_cur_freq_path = resolve(cpufreq_path.join("scaling_cur_freq"));
        let scaling_min_freq_path = resolve(cpufreq_path.join("scaling_min_freq"));
        let scaling_max_freq_path = resolve(cpufreq_path.join("scaling_max_freq"));
        let scaling_available_frequencies_path =
            resolve(cpufreq_path.join("scaling_available_frequencies"));
        let scaling_driver_path = resolve(cpufreq_path.join("scaling_driver"));
        let epp_available_path =
            resolve(cpufreq_path.join("energy_performance_available_preferences"));
        let epp_path = resolve(cpufreq_path.join("energy_performance_preference"));
        let available_governors_path = resolve(cpufreq_path.join("scaling_available_governors"));
        let scaling_governor_path = resolve(cpufreq_path.join("scaling_governor"));
        let cpuinfo_min_freq_path = resolve(cpufreq_path.join("cpuinfo_min_freq"));
        let cpuinfo_max_freq_path = resolve(cpufreq_path.join("cpuinfo_max_freq"));
        let base_frequency_path = resolve(cpufreq_path.join("base_frequency"));
        Self {
            base_path,
            core_index: index,
            cpu_path,
            cpufreq_path,
            online_path,
            scaling_cur_freq_path,
            scaling_min_freq_path,
            scaling_max_freq_path,
            scaling_available_frequencies_path,
            scaling_driver_path,
            epp_available_path,
            epp_path,
            available_governors_path,
            scaling_governor_path,
            cpuinfo_min_freq_path,
            cpuinfo_max_freq_path,
            base_frequency_path,
            sysfs,
        }
    }

    fn read_path(&self, path: &Path) -> Result<String, SysfsError> {
        self.sysfs.read_string(path)
    }

    fn write_path(&self, path: &Path, data: &str) -> Result<(), std::io::Error> {
        self.sysfs
            .write_string(path, data)
            .map_err(std::io::Error::from)
    }

    fn read_path_u32(&self, path: &Path) -> Option<u32> {
        self.sysfs
            .read_with(path, |s| s.trim().parse::<u32>().ok())
            .ok()
            .flatten()
    }

    pub(crate) fn read_online_state(&self) -> (bool, Option<bool>) {
        match self
            .sysfs
            .read_with(&self.online_path, |content| match content.trim() {
                "1" | "true" => Some(true),
                "0" | "false" => Some(false),
                _ => None,
            }) {
            Ok(online) => (true, online),
            Err(SysfsError::NotFound(_)) => (false, Some(true)),
            Err(_) => (true, None),
        }
    }

    /// Whether this core has an /online node (mandatory core 0 does not).
    pub fn is_online_controllable(&self) -> bool {
        !matches!(
            self.read_path(&self.online_path),
            Err(SysfsError::NotFound(_))
        )
    }

    pub fn read_online(&self) -> Option<bool> {
        self.read_online_state().1
    }

    pub fn write_online(&self, online: bool) -> Result<(), std::io::Error> {
        match self
            .sysfs
            .write_string(&self.online_path, if online { "1" } else { "0" })
        {
            Ok(()) => Ok(()),
            Err(SysfsError::NotFound(_)) if online => Ok(()), // Non-hotpluggable core 0
            Err(err) => Err(err.into()),
        }
    }

    pub fn read_scaling_cur_freq(&self) -> Option<u32> {
        self.read_path_u32(&self.scaling_cur_freq_path)
    }

    pub fn read_scaling_min_freq(&self) -> Option<u32> {
        self.read_path_u32(&self.scaling_min_freq_path)
    }

    pub fn write_scaling_min_freq(&self, freq: u32) -> Result<(), std::io::Error> {
        self.write_path(&self.scaling_min_freq_path, &freq.to_string())
    }

    pub fn read_scaling_max_freq(&self) -> Option<u32> {
        self.read_path_u32(&self.scaling_max_freq_path)
    }

    pub fn write_scaling_max_freq(&self, freq: u32) -> Result<(), std::io::Error> {
        self.write_path(&self.scaling_max_freq_path, &freq.to_string())
    }

    pub fn read_scaling_available_frequencies(&self) -> Option<Vec<u32>> {
        let content = self
            .read_path(&self.scaling_available_frequencies_path)
            .ok()?;
        let freqs: Vec<u32> = content
            .split_whitespace()
            .filter_map(|w| w.parse::<u32>().ok())
            .collect();
        if freqs.is_empty() {
            None
        } else {
            Some(freqs)
        }
    }

    pub fn read_scaling_driver(&self) -> Option<String> {
        self.read_path(&self.scaling_driver_path)
            .map(|s| s.trim().to_string())
            .ok()
    }

    pub fn read_energy_performance_available_preferences(&self) -> Option<Vec<String>> {
        let content = self.read_path(&self.epp_available_path).ok()?;
        let prefs: Vec<String> = content.split_whitespace().map(|s| s.to_string()).collect();
        if prefs.is_empty() {
            None
        } else {
            Some(prefs)
        }
    }

    pub(crate) fn has_available_epp(&self, target: &str) -> bool {
        self.sysfs
            .read_with(&self.epp_available_path, |content| {
                content.split_whitespace().any(|p| p == target)
            })
            .unwrap_or(false)
    }

    pub(crate) fn check_epp(&self, expected: &str) -> Option<Result<(), String>> {
        self.sysfs
            .read_with(&self.epp_path, |s| {
                let trimmed = s.trim();
                if trimmed == expected {
                    Ok(())
                } else {
                    Err(trimmed.to_string())
                }
            })
            .ok()
    }

    pub fn read_energy_performance_preference(&self) -> Option<String> {
        self.read_path(&self.epp_path)
            .map(|s| s.trim().to_string())
            .ok()
    }

    pub fn write_energy_performance_preference(&self, epp: &str) -> Result<(), std::io::Error> {
        self.write_path(&self.epp_path, epp)
    }

    pub fn read_scaling_available_governors(&self) -> Option<Vec<String>> {
        let content = self.read_path(&self.available_governors_path).ok()?;
        let govs: Vec<String> = content.split_whitespace().map(|s| s.to_string()).collect();
        if govs.is_empty() {
            None
        } else {
            Some(govs)
        }
    }

    pub(crate) fn has_available_governor(&self, target: &str) -> bool {
        self.sysfs
            .read_with(&self.available_governors_path, |content| {
                content.split_whitespace().any(|g| g == target)
            })
            .unwrap_or(false)
    }

    pub(crate) fn check_scaling_governor(&self, expected: &str) -> Option<Result<(), String>> {
        self.sysfs
            .read_with(&self.scaling_governor_path, |s| {
                let trimmed = s.trim();
                if trimmed == expected {
                    Ok(())
                } else {
                    Err(trimmed.to_string())
                }
            })
            .ok()
    }

    pub fn read_scaling_governor(&self) -> Option<String> {
        self.read_path(&self.scaling_governor_path)
            .map(|s| s.trim().to_string())
            .ok()
    }

    pub fn write_scaling_governor(&self, gov: &str) -> Result<(), std::io::Error> {
        self.write_path(&self.scaling_governor_path, gov)
    }

    pub fn read_cpuinfo_min_freq(&self) -> Option<u32> {
        self.read_path_u32(&self.cpuinfo_min_freq_path)
    }

    pub fn read_cpuinfo_max_freq(&self) -> Option<u32> {
        self.read_path_u32(&self.cpuinfo_max_freq_path)
    }

    pub fn read_base_frequency(&self) -> Option<u32> {
        self.read_path_u32(&self.base_frequency_path)
    }

    /// Get reduced available frequency (middle of available frequency list, or average of min and max).
    pub fn get_reduced_available_freq(&self) -> Option<u32> {
        if let Some(avail) = self.read_scaling_available_frequencies() {
            if !avail.is_empty() {
                return Some(avail[avail.len() / 2]);
            }
        }
        let min = self.read_cpuinfo_min_freq()?;
        let max = self.read_cpuinfo_max_freq()?;
        Some(min.midpoint(max))
    }
}

/// Per-core frequency limits and available frequencies snapshotted once per tick/apply.
#[derive(Debug, Clone)]
pub(crate) struct CoreFreqSnapshot {
    pub cpuinfo_min: Option<u32>,
    pub cpuinfo_max: Option<u32>,
    pub effective_hw_max: Option<u32>,
    pub available_freqs: Option<Vec<u32>>,
}

impl CoreFreqSnapshot {
    pub(crate) fn read(core: &LogicalCpu, no_turbo: bool) -> Self {
        let cpuinfo_min = core.read_cpuinfo_min_freq();
        let cpuinfo_max = core.read_cpuinfo_max_freq();
        let effective_hw_max = cpuinfo_max.map(|mut maximum| {
            if no_turbo {
                if let Some(base) = core.read_base_frequency() {
                    if base > 0 {
                        maximum = maximum.min(base);
                    }
                }
            }
            maximum
        });
        let available_freqs = if cpuinfo_min.is_some() && cpuinfo_max.is_some() {
            core.read_scaling_available_frequencies()
        } else {
            None
        };
        Self {
            cpuinfo_min,
            cpuinfo_max,
            effective_hw_max,
            available_freqs,
        }
    }
}

/// High-level CPU Controller managing all logical cores, frequency clamping, and core scheduling.
#[derive(Debug, Clone)]
pub struct CpuController {
    pub root_path: PathBuf,
    pub cores: Vec<LogicalCpu>,
    sysfs: Arc<SysfsRoot>,
    no_turbo_path: PathBuf,
    hwp_dynamic_boost_path: PathBuf,
    boost_path: PathBuf,
}

impl Default for CpuController {
    fn default() -> Self {
        Self::new("/sys/devices/system/cpu")
    }
}

impl CpuController {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root_path = root.into();
        let sysfs = make_sysfs_root(&root_path);
        let rel_or_abs = |rel: &str| {
            if sysfs.root_path() == Path::new("/") {
                root_path.join(rel)
            } else {
                PathBuf::from(rel)
            }
        };
        let no_turbo_path = rel_or_abs("intel_pstate/no_turbo");
        let hwp_dynamic_boost_path = rel_or_abs("intel_pstate/hwp_dynamic_boost");
        let boost_path = rel_or_abs("cpufreq/boost");
        let mut controller = Self {
            root_path,
            cores: Vec::new(),
            sysfs,
            no_turbo_path,
            hwp_dynamic_boost_path,
            boost_path,
        };
        controller.refresh_available_cores();
        controller
    }

    fn read_rel(&self, rel: &str) -> Result<String, SysfsError> {
        if self.sysfs.root_path() == Path::new("/") {
            self.sysfs.read_string(self.root_path.join(rel))
        } else {
            self.sysfs.read_string(rel)
        }
    }

    /// Return the first currently online logical core (if any).
    pub fn first_online_core(&self) -> Option<&LogicalCpu> {
        self.cores.iter().find(|c| c.read_online().unwrap_or(false))
    }

    /// Discover and populate logical CPU cores from present and possible sysfs files.
    pub fn refresh_available_cores(&mut self) {
        self.cores.clear();

        let possible = self
            .read_rel("possible")
            .map(|s| parse_cpu_range_list(&s))
            .unwrap_or_default();
        let present = self
            .read_rel("present")
            .map(|s| parse_cpu_range_list(&s))
            .unwrap_or_default();

        let mut to_add: Vec<u32> = possible
            .into_iter()
            .filter(|id| present.contains(id))
            .collect();
        to_add.sort_unstable();

        for id in to_add {
            self.cores.push(LogicalCpu::with_sysfs(
                self.root_path.clone(),
                id,
                Arc::clone(&self.sysfs),
            ));
        }
    }

    /// Validate the requested core selection:
    /// - Non-empty
    /// - No duplicate IDs
    /// - All core IDs exist in available cores
    /// - Mandatory cores (without /online file, e.g. core 0) cannot be omitted
    pub fn validate_enabled_cores(&self, selection: &[u32]) -> Result<(), String> {
        if selection.is_empty() {
            return Err("CPU selection is empty or contains duplicates".to_string());
        }

        let mut seen = HashSet::new();
        for &id in selection {
            if !seen.insert(id) {
                return Err("CPU selection is empty or contains duplicates".to_string());
            }
        }

        for &id in selection {
            if !self.cores.iter().any(|c| c.core_index == id) {
                return Err(format!("Unknown CPU {}", id));
            }
        }

        for core in &self.cores {
            if !core.is_online_controllable() && !seen.contains(&core.core_index) {
                return Err(format!("CPU {} cannot be disabled", core.core_index));
            }
        }

        Ok(())
    }

    /// Set enabled cores using strict enable-before-disable scheduling with per-core rollback.
    ///
    /// If enabling or disabling any core fails, all previously mutated cores are restored
    /// in reverse order.
    pub fn set_enabled_cores<W>(&self, selection: &[u32], mut writer: W) -> Result<(), String>
    where
        W: FnMut(&LogicalCpu, bool) -> bool,
    {
        if selection.is_empty() {
            return Err("CPU selection is empty or contains duplicates".to_string());
        }

        let mut target_set = HashSet::with_capacity(selection.len());
        for &id in selection {
            if !target_set.insert(id) {
                return Err("CPU selection is empty or contains duplicates".to_string());
            }
        }

        for &id in selection {
            if !self.cores.iter().any(|c| c.core_index == id) {
                return Err(format!("Unknown CPU {}", id));
            }
        }

        // Read each core's (controllable, online) state once across validation and both passes.
        let mut core_states: Vec<(&LogicalCpu, bool, Option<bool>)> =
            Vec::with_capacity(self.cores.len());
        for core in &self.cores {
            let (controllable, online) = core.read_online_state();
            if !controllable && !target_set.contains(&core.core_index) {
                return Err(format!("CPU {} cannot be disabled", core.core_index));
            }
            core_states.push((core, controllable, online));
        }

        let mut applied: Vec<(&LogicalCpu, bool)> = Vec::new();

        // Pass 1: Bring all requested CPUs online first
        for &(core, controllable, online) in &core_states {
            if !controllable {
                continue;
            }
            if target_set.contains(&core.core_index) {
                let currently_online = online.unwrap_or(false);
                if !currently_online {
                    if !writer(core, true) {
                        for (prev_core, prev_online) in applied.into_iter().rev() {
                            let _ = writer(prev_core, prev_online);
                        }
                        return Err(format!("Cannot change CPU {}", core.core_index));
                    }
                    applied.push((core, false));
                }
            }
        }

        // Pass 2: Disable unselected CPUs only after all requested CPUs are confirmed online
        for &(core, controllable, online) in &core_states {
            if !controllable {
                continue;
            }
            if !target_set.contains(&core.core_index) {
                let currently_online = online.unwrap_or(true);
                if currently_online {
                    if !writer(core, false) {
                        for (prev_core, prev_online) in applied.into_iter().rev() {
                            let _ = writer(prev_core, prev_online);
                        }
                        return Err(format!("Cannot change CPU {}", core.core_index));
                    }
                    applied.push((core, true));
                }
            }
        }

        Ok(())
    }

    /// Use the specified number of online cores (defaulting to all cores).
    pub fn use_cores(&self, number_of_cores: Option<u32>) -> Result<(), String> {
        if self.cores.is_empty() {
            return Ok(());
        }
        let total = self.cores.len() as u32;
        let count = number_of_cores.unwrap_or(total).clamp(1, total);

        let mut selection = Vec::new();
        for (i, core) in self.cores.iter().enumerate() {
            if (i as u32) < count || !core.is_online_controllable() {
                selection.push(core.core_index);
            }
        }

        self.set_enabled_cores(&selection, |core, enable| core.write_online(enable).is_ok())
    }

    pub(crate) fn effective_hardware_max_freq_with_no_turbo(
        &self,
        core: &LogicalCpu,
        no_turbo: bool,
    ) -> Option<u32> {
        let mut maximum = core.read_cpuinfo_max_freq()?;
        if no_turbo {
            if let Some(base) = core.read_base_frequency() {
                if base > 0 {
                    maximum = maximum.min(base);
                }
            }
        }
        Some(maximum)
    }

    /// Effective hardware maximum frequency for a core.
    ///
    /// If intel_pstate/no_turbo is enabled, maximum frequency is clamped to base_frequency.
    pub fn effective_hardware_max_freq(&self, core: &LogicalCpu) -> Option<u32> {
        let no_turbo = self.read_intel_pstate_no_turbo().unwrap_or(false);
        self.effective_hardware_max_freq_with_no_turbo(core, no_turbo)
    }

    pub(crate) fn compute_effective_max_freq_cached(
        &self,
        snapshot: &CoreFreqSnapshot,
        target_max: Option<i64>,
        acpi_fallback: bool,
        scaling_min: Option<u32>,
        scaling_max: Option<u32>,
    ) -> Option<u32> {
        let core_min = snapshot.cpuinfo_min?;
        let _ = scaling_max?;
        let core_max = snapshot.effective_hw_max?;
        let mut scaling_min = scaling_min?;
        scaling_min = scaling_min.min(core_max);

        let mut freq = match target_max {
            None | Some(-2) => core_max,
            Some(-1) => {
                if acpi_fallback {
                    core_max
                } else if let Some(avail) = snapshot
                    .available_freqs
                    .as_deref()
                    .filter(|a| !a.is_empty())
                {
                    avail[avail.len() / 2]
                } else {
                    snapshot
                        .cpuinfo_max
                        .map(|raw_max| core_min.midpoint(raw_max))
                        .unwrap_or(core_max)
                }
            }
            Some(val) => val.clamp(0, u32::MAX as i64) as u32,
        };

        // Clamp to per-core limits
        freq = freq.clamp(scaling_min, core_max);

        // Snap to closest available frequency >= scaling_min and <= core_max
        if let Some(avail) = snapshot.available_freqs.as_deref() {
            if let Some(snapped) = find_closest_in_range(freq, avail, scaling_min, core_max) {
                freq = snapped;
            }
        }

        freq = freq.clamp(scaling_min, core_max);

        Some(freq)
    }

    /// Compute the effective max scaling frequency that will be written to a core.
    ///
    /// Handles per-core clamping, no_turbo base frequency limits, and snaps to nearest available frequency.
    pub fn compute_effective_max_freq(
        &self,
        core: &LogicalCpu,
        target_max: Option<i64>,
        acpi_fallback: bool,
    ) -> Option<u32> {
        let no_turbo = self.read_intel_pstate_no_turbo().unwrap_or(false);
        let scaling_max = core.read_scaling_max_freq();
        let scaling_min = core.read_scaling_min_freq();
        let snapshot = CoreFreqSnapshot::read(core, no_turbo);
        self.compute_effective_max_freq_cached(
            &snapshot,
            target_max,
            acpi_fallback,
            scaling_min,
            scaling_max,
        )
    }

    pub(crate) fn compute_effective_min_freq_cached(
        &self,
        snapshot: &CoreFreqSnapshot,
        target_min: Option<i64>,
        scaling_min: Option<u32>,
        scaling_max: Option<u32>,
    ) -> Option<u32> {
        let _ = scaling_min?;
        let core_min = snapshot.cpuinfo_min?;
        let core_max = snapshot.effective_hw_max?;
        let mut scaling_max = scaling_max?;
        scaling_max = scaling_max.min(core_max);

        if core_min > scaling_max {
            return None;
        }

        let mut freq = match target_min {
            None => core_min,
            Some(-2) => core_max.min(scaling_max),
            Some(val) => (val.clamp(0, u32::MAX as i64) as u32).clamp(core_min, scaling_max),
        };

        // Snap to closest available frequency between core_min and scaling_max
        if let Some(avail) = snapshot.available_freqs.as_deref() {
            if let Some(snapped) = find_closest_in_range(freq, avail, core_min, scaling_max) {
                freq = snapped;
            }
        }

        freq = freq.clamp(core_min, scaling_max);

        Some(freq)
    }

    /// Compute the effective min scaling frequency that will be written to a core.
    pub fn compute_effective_min_freq(
        &self,
        core: &LogicalCpu,
        target_min: Option<i64>,
    ) -> Option<u32> {
        let no_turbo = self.read_intel_pstate_no_turbo().unwrap_or(false);
        let scaling_min = core.read_scaling_min_freq();
        let scaling_max = core.read_scaling_max_freq();
        let snapshot = CoreFreqSnapshot::read(core, no_turbo);
        self.compute_effective_min_freq_cached(&snapshot, target_min, scaling_min, scaling_max)
    }

    /// Set maximum scaling frequency for all online cores, rolling back prior cores on partial failure.
    pub fn set_governor_scaling_max_frequency(
        &self,
        set_max_frequency: Option<i64>,
    ) -> Result<(), std::io::Error> {
        let mut snapshots = HashMap::with_capacity(self.cores.len());
        self.set_governor_scaling_max_frequency_cached(set_max_frequency, false, &mut snapshots)
    }

    pub(crate) fn set_governor_scaling_max_frequency_cached(
        &self,
        set_max_frequency: Option<i64>,
        force_no_turbo: bool,
        snapshots: &mut HashMap<(u32, bool), CoreFreqSnapshot>,
    ) -> Result<(), std::io::Error> {
        let no_turbo_node = self.read_intel_pstate_no_turbo();
        let no_turbo = force_no_turbo || no_turbo_node.unwrap_or(false);
        let mut driver_probed = false;
        let mut acpi_fallback = false;
        let mut first_online_index: Option<u32> = None;
        let mut eligible_cores = 0usize;
        let mut applied: Vec<(&LogicalCpu, Option<u32>)> = Vec::new();

        for core in &self.cores {
            if !core.read_online().unwrap_or(false) {
                continue;
            }

            if first_online_index.is_none() {
                first_online_index = Some(core.core_index);
            }

            if !driver_probed {
                if let Some(driver) = core.read_scaling_driver() {
                    driver_probed = true;
                    acpi_fallback = driver == "acpi-cpufreq" && self.has_boost();
                }
            }

            let prev = core.read_scaling_max_freq();
            let scaling_min = core.read_scaling_min_freq();
            let snapshot = snapshots
                .entry((core.core_index, no_turbo))
                .or_insert_with(|| CoreFreqSnapshot::read(core, no_turbo));
            if let Some(effective) = self.compute_effective_max_freq_cached(
                snapshot,
                set_max_frequency,
                acpi_fallback,
                scaling_min,
                prev,
            ) {
                eligible_cores += 1;
                if prev == Some(effective) {
                    continue;
                }
                if let Err(err) = core.write_scaling_max_freq(effective) {
                    for (prev_core, prev_val) in applied.into_iter().rev() {
                        if let Some(val) = prev_val {
                            let _ = prev_core.write_scaling_max_freq(val);
                        }
                    }
                    return Err(err);
                }
                applied.push((core, prev));
            }
        }

        if set_max_frequency.is_some() && eligible_cores == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No CPU cores have cpufreq frequency control nodes available",
            ));
        }

        // Handle global cpufreq/boost when intel_pstate/no_turbo is absent
        // (covers acpi-cpufreq, amd-pstate, amd-pstate-epp, cppc_cpufreq, etc.).
        if no_turbo_node.is_none() && self.has_boost() {
            let enable_boost = if no_turbo {
                false
            } else if acpi_fallback {
                if let Some(snap) =
                    first_online_index.and_then(|idx| snapshots.get(&(idx, no_turbo)))
                {
                    let max_frequency = snap.cpuinfo_max.unwrap_or(0);
                    let maximum_available = snap
                        .available_freqs
                        .as_ref()
                        .and_then(|v| v.iter().copied().max())
                        .unwrap_or(max_frequency);
                    match set_max_frequency {
                        None => true,
                        Some(req) if req < 0 => false,
                        Some(req) => req > maximum_available as i64,
                    }
                } else {
                    true
                }
            } else {
                true
            };
            if self.read_boost() != Some(enable_boost) {
                if let Err(err) = self.write_boost(enable_boost) {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        for (prev_core, prev_val) in applied.into_iter().rev() {
                            if let Some(val) = prev_val {
                                if let Err(rb_err) = prev_core.write_scaling_max_freq(val) {
                                    tracing::warn!(
                                        core = prev_core.core_index,
                                        val,
                                        %rb_err,
                                        "cpufreq: failed to roll back scaling_max_freq"
                                    );
                                }
                            }
                        }
                        return Err(err);
                    }
                }
            }
        }
        Ok(())
    }

    /// Set minimum scaling frequency for all online cores, rolling back prior cores on partial failure.
    pub fn set_governor_scaling_min_frequency(
        &self,
        set_min_frequency: Option<i64>,
    ) -> Result<(), std::io::Error> {
        let mut snapshots = HashMap::with_capacity(self.cores.len());
        self.set_governor_scaling_min_frequency_cached(set_min_frequency, false, &mut snapshots)
    }

    pub(crate) fn set_governor_scaling_min_frequency_cached(
        &self,
        set_min_frequency: Option<i64>,
        force_no_turbo: bool,
        snapshots: &mut HashMap<(u32, bool), CoreFreqSnapshot>,
    ) -> Result<(), std::io::Error> {
        let no_turbo = force_no_turbo || self.read_intel_pstate_no_turbo().unwrap_or(false);
        let mut eligible_cores = 0usize;
        let mut applied: Vec<(&LogicalCpu, Option<u32>)> = Vec::new();
        for core in &self.cores {
            if !core.read_online().unwrap_or(false) {
                continue;
            }

            let prev = core.read_scaling_min_freq();
            let scaling_max = core.read_scaling_max_freq();
            let snapshot = snapshots
                .entry((core.core_index, no_turbo))
                .or_insert_with(|| CoreFreqSnapshot::read(core, no_turbo));
            if let Some(effective) = self.compute_effective_min_freq_cached(
                snapshot,
                set_min_frequency,
                prev,
                scaling_max,
            ) {
                eligible_cores += 1;
                if prev == Some(effective) {
                    continue;
                }
                if let Err(err) = core.write_scaling_min_freq(effective) {
                    for (prev_core, prev_val) in applied.into_iter().rev() {
                        if let Some(val) = prev_val {
                            if let Err(rb_err) = prev_core.write_scaling_min_freq(val) {
                                tracing::warn!(
                                    core = prev_core.core_index,
                                    val,
                                    %rb_err,
                                    "cpufreq: failed to roll back scaling_min_freq"
                                );
                            }
                        }
                    }
                    return Err(err);
                }
                applied.push((core, prev));
            }
        }

        if set_min_frequency.is_some() && eligible_cores == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No CPU cores have cpufreq frequency control nodes available",
            ));
        }

        Ok(())
    }

    /// Set scaling governor on all online cores, rolling back prior cores on partial failure.
    pub fn set_governor(&self, governor: Option<&str>) -> Result<(), std::io::Error> {
        let Some(gov) = governor else { return Ok(()) };
        let mut applied: Vec<(&LogicalCpu, Option<String>)> = Vec::new();
        let mut any_online = false;
        let mut any_supported = false;
        for core in &self.cores {
            if !core.read_online().unwrap_or(false) {
                continue;
            }
            any_online = true;
            if core.has_available_governor(gov) {
                any_supported = true;
                let prev = core.read_scaling_governor();
                if prev.as_deref() == Some(gov) {
                    continue;
                }
                if let Err(err) = core.write_scaling_governor(gov) {
                    for (prev_core, prev_gov) in applied.into_iter().rev() {
                        if let Some(ref g) = prev_gov {
                            if let Err(rb_err) = prev_core.write_scaling_governor(g) {
                                tracing::warn!(
                                    core = prev_core.core_index,
                                    governor = %g,
                                    %rb_err,
                                    "cpufreq: failed to roll back scaling_governor"
                                );
                            }
                        }
                    }
                    return Err(err);
                }
                applied.push((core, prev));
            }
        }
        if any_online && !any_supported {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("CPU governor '{gov}' is not supported by any online core"),
            ));
        }
        Ok(())
    }

    /// Set energy performance preference on all online cores, rolling back prior cores on partial failure.
    pub fn set_energy_performance_preference(
        &self,
        preference: Option<&str>,
    ) -> Result<(), std::io::Error> {
        let Some(pref) = preference else {
            return Ok(());
        };
        let mut applied: Vec<(&LogicalCpu, Option<String>)> = Vec::new();
        let mut any_online = false;
        let mut any_supported = false;
        for core in &self.cores {
            if !core.read_online().unwrap_or(false) {
                continue;
            }
            any_online = true;
            if core.has_available_epp(pref) {
                any_supported = true;
                let prev = core.read_energy_performance_preference();
                if prev.as_deref() == Some(pref) {
                    continue;
                }
                if let Err(err) = core.write_energy_performance_preference(pref) {
                    for (prev_core, prev_epp) in applied.into_iter().rev() {
                        if let Some(ref epp) = prev_epp {
                            if let Err(rb_err) = prev_core.write_energy_performance_preference(epp)
                            {
                                tracing::warn!(
                                    core = prev_core.core_index,
                                    epp = %epp,
                                    %rb_err,
                                    "cpufreq: failed to roll back energy_performance_preference"
                                );
                            }
                        }
                    }
                    return Err(err);
                }
                applied.push((core, prev));
            }
        }
        if any_online && !any_supported {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "Energy performance preference '{pref}' is not supported by any online core"
                ),
            ));
        }
        Ok(())
    }

    pub fn read_intel_pstate_no_turbo(&self) -> Option<bool> {
        self.sysfs
            .read_with(&self.no_turbo_path, |content| match content.trim() {
                "1" | "true" => Some(true),
                "0" | "false" => Some(false),
                _ => None,
            })
            .ok()
            .flatten()
    }

    pub fn write_intel_pstate_no_turbo(&self, val: bool) -> Result<(), std::io::Error> {
        self.sysfs
            .write_string(&self.no_turbo_path, if val { "1" } else { "0" })
            .map_err(std::io::Error::from)
    }

    pub fn read_intel_hwp_dynamic_boost(&self) -> Option<bool> {
        self.sysfs
            .read_with(&self.hwp_dynamic_boost_path, |content| {
                match content.trim() {
                    "1" | "true" => Some(true),
                    "0" | "false" => Some(false),
                    _ => None,
                }
            })
            .ok()
            .flatten()
    }

    pub fn write_intel_hwp_dynamic_boost(&self, val: bool) -> Result<(), std::io::Error> {
        self.sysfs
            .write_string(&self.hwp_dynamic_boost_path, if val { "1" } else { "0" })
            .map_err(std::io::Error::from)
    }

    pub fn has_boost(&self) -> bool {
        !matches!(
            self.sysfs.read_with(&self.boost_path, |_| ()),
            Err(SysfsError::NotFound(_))
        )
    }

    pub fn read_boost(&self) -> Option<bool> {
        self.sysfs
            .read_with(&self.boost_path, |content| match content.trim() {
                "1" | "true" => Some(true),
                "0" | "false" => Some(false),
                _ => None,
            })
            .ok()
            .flatten()
    }

    pub fn write_boost(&self, val: bool) -> Result<(), std::io::Error> {
        self.sysfs
            .write_string(&self.boost_path, if val { "1" } else { "0" })
            .map_err(std::io::Error::from)
    }
}

fn find_closest_in_range(target: u32, values: &[u32], min: u32, max: u32) -> Option<u32> {
    let mut closest: Option<(u32, i64)> = None;
    for &val in values {
        if val < min || val > max {
            continue;
        }
        let diff = (target as i64 - val as i64).abs();
        match closest {
            None => closest = Some((val, diff)),
            Some((_, min_diff)) if diff < min_diff => closest = Some((val, diff)),
            _ => {}
        }
    }
    closest.map(|(val, _)| val)
}

/// Find closest value in a slice of frequencies.
pub fn find_closest_value(target: u32, values: &[u32]) -> u32 {
    if values.is_empty() {
        return target;
    }
    let mut closest = values[0];
    let mut min_diff = (target as i64 - values[0] as i64).abs();
    for &val in values.iter().skip(1) {
        let diff = (target as i64 - val as i64).abs();
        if diff < min_diff {
            min_diff = diff;
            closest = val;
        }
    }
    closest
}
