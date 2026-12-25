// SPDX-License-Identifier: GPL-3.0-or-later
use super::controller::{CoreFreqSnapshot, CpuController, LogicalCpu};
use super::topology::CpuTopology;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::{debug, info, warn};
use ucc_core::{ProfileCpu, UccProfile};

pub const MAX_REAPPLY_ATTEMPTS: u32 = 3;

const CORE_FREQ_CACHE_REFRESH_TICKS: u32 = 20;

#[inline]
fn effective_freq_targets(cpu: &ProfileCpu) -> (Option<i64>, Option<i64>) {
    (
        cpu.min_freq_khz
            .map(i64::from)
            .or_else(|| cpu.min_freq_sentinel.map(i64::from)),
        cpu.max_freq_khz
            .map(i64::from)
            .or_else(|| cpu.max_freq_sentinel.map(i64::from)),
    )
}

#[derive(Debug, Default, Clone)]
struct CoreFreqCacheState {
    ticks: u32,
    entries: HashMap<(u32, bool), CoreFreqSnapshot>,
}

#[derive(Debug, Default)]
struct CoreFreqCache(Mutex<CoreFreqCacheState>);

impl Clone for CoreFreqCache {
    fn clone(&self) -> Self {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        Self(Mutex::new(guard.clone()))
    }
}

/// Manages CPU profile application, periodic validation, and graceful restoration.
#[derive(Debug, Clone)]
pub struct CpuWorker {
    pub cpu_ctrl: CpuController,
    pub topology: CpuTopology,
    pub system_default_governor: Option<String>,
    pub system_default_epp: Option<String>,
    pub no_epp_write_quirk: bool,
    pub validation_failure_count: u32,
    pub reapply_gave_up: bool,
    warned_governors: HashSet<String>,
    warned_epps: HashSet<String>,
    core_freq_cache: CoreFreqCache,
}

impl CpuWorker {
    pub fn new(cpu_root: impl Into<PathBuf>) -> Self {
        let root = cpu_root.into();
        let cpu_ctrl = CpuController::new(&root);
        let topology = CpuTopology::new(&root);

        let system_default_governor = cpu_ctrl
            .first_online_core()
            .and_then(|c| c.read_scaling_governor());

        let system_default_epp = cpu_ctrl
            .first_online_core()
            .and_then(|c| c.read_energy_performance_preference());

        Self {
            cpu_ctrl,
            topology,
            system_default_governor,
            system_default_epp,
            no_epp_write_quirk: false,
            validation_failure_count: 0,
            reapply_gave_up: false,
            warned_governors: HashSet::new(),
            warned_epps: HashSet::new(),
            core_freq_cache: CoreFreqCache::default(),
        }
    }

    pub fn root_path(&self) -> &Path {
        &self.cpu_ctrl.root_path
    }

    fn clear_core_freq_cache(&self) {
        let mut guard = self
            .core_freq_cache
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.ticks = 0;
        guard.entries.clear();
    }

    /// Apply CPU settings from profile.
    pub fn apply_cpu_profile(&mut self, profile: &UccProfile) -> Result<(), String> {
        self.clear_core_freq_cache();
        let cpu = &profile.cpu;

        let prev_online_cores: Vec<u32> = self
            .cpu_ctrl
            .cores
            .iter()
            .filter(|c| c.read_online().unwrap_or(false))
            .map(|c| c.core_index)
            .collect();
        let rollback_online_cores = |ctrl: &CpuController| {
            if !prev_online_cores.is_empty() {
                let _ = ctrl.set_enabled_cores(&prev_online_cores, |core, val| {
                    core.write_online(val).is_ok()
                });
            }
        };

        let prev_no_turbo = self.cpu_ctrl.read_intel_pstate_no_turbo();
        let prev_hwp_boost = self.cpu_ctrl.read_intel_hwp_dynamic_boost();
        let prev_boost = self.cpu_ctrl.read_boost();
        // Snapshot governor/EPP and frequency bounds in a single pass over all currently online
        // cores BEFORE offlining cores or toggling intel_pstate/no_turbo (which can immediately
        // clamp scaling_max_freq down to base_frequency).
        let mut prev_gov: Option<String> = None;
        let mut prev_epp: Option<String> = None;
        let mut found_first_online = false;
        let mut prev_min_freqs: Vec<(usize, u32)> = Vec::with_capacity(self.cpu_ctrl.cores.len());
        let mut prev_max_freqs: Vec<(usize, u32)> = Vec::with_capacity(self.cpu_ctrl.cores.len());
        for (i, c) in self.cpu_ctrl.cores.iter().enumerate() {
            if !c.read_online().unwrap_or(false) {
                continue;
            }
            if !found_first_online {
                found_first_online = true;
                prev_gov = c.read_scaling_governor();
                prev_epp = c.read_energy_performance_preference();
            }
            if let Some(v) = c.read_scaling_min_freq() {
                prev_min_freqs.push((i, v));
            }
            if let Some(v) = c.read_scaling_max_freq() {
                prev_max_freqs.push((i, v));
            }
        }
        let rollback_freqs = |ctrl: &CpuController| {
            // Widen scaling_min_freq to hardware minimum first so restoring a lower prev_max_freq
            // cannot fail with EINVAL when scaling_min_freq was raised above prev_max_freq.
            for &(idx, _) in &prev_max_freqs {
                if let Some(hw_min) = ctrl.cores[idx].read_cpuinfo_min_freq() {
                    let _ = ctrl.cores[idx].write_scaling_min_freq(hw_min);
                }
            }
            for &(idx, freq) in &prev_max_freqs {
                let _ = ctrl.cores[idx].write_scaling_max_freq(freq);
            }
            for &(idx, freq) in &prev_min_freqs {
                let _ = ctrl.cores[idx].write_scaling_min_freq(freq);
            }
        };

        // 1. Validate and configure online cores
        if let Some(ref enabled) = cpu.enabled_cores {
            self.cpu_ctrl
                .set_enabled_cores(enabled, |core, val| core.write_online(val).is_ok())?;
        } else {
            self.cpu_ctrl.use_cores(cpu.online_cores)?;
        }

        // 2. Set intel_pstate flags before frequency bounds
        if let Err(e) = self.cpu_ctrl.write_intel_pstate_no_turbo(cpu.no_turbo) {
            if e.kind() != std::io::ErrorKind::NotFound {
                rollback_online_cores(&self.cpu_ctrl);
                return Err(format!("Failed to write intel_pstate/no_turbo: {e}"));
            }
        }
        if let Err(e) = self
            .cpu_ctrl
            .write_intel_hwp_dynamic_boost(cpu.hwp_dynamic_boost)
        {
            if e.kind() != std::io::ErrorKind::NotFound {
                rollback_online_cores(&self.cpu_ctrl);
                if let Some(prev) = prev_no_turbo {
                    let _ = self.cpu_ctrl.write_intel_pstate_no_turbo(prev);
                }
                rollback_freqs(&self.cpu_ctrl);
                return Err(format!(
                    "Failed to write intel_pstate/hwp_dynamic_boost: {e}"
                ));
            }
        }

        let rollback_pstate = |ctrl: &CpuController| {
            if let Some(prev) = prev_hwp_boost {
                let _ = ctrl.write_intel_hwp_dynamic_boost(prev);
            }
            if let Some(prev) = prev_no_turbo {
                let _ = ctrl.write_intel_pstate_no_turbo(prev);
            }
            if let Some(prev) = prev_boost {
                let _ = ctrl.write_boost(prev);
            }
        };

        let (req_min_freq, req_max_freq) = effective_freq_targets(cpu);

        // 3. Reset frequency bounds on selected cores to avoid clamp conflicts
        let mut freq_snapshots =
            std::collections::HashMap::with_capacity(self.cpu_ctrl.cores.len());
        if req_min_freq.is_some() || req_max_freq.is_some() {
            let _ = self.cpu_ctrl.set_governor_scaling_min_frequency_cached(
                None,
                cpu.no_turbo,
                &mut freq_snapshots,
            );
            let _ = self.cpu_ctrl.set_governor_scaling_max_frequency_cached(
                None,
                cpu.no_turbo,
                &mut freq_snapshots,
            );
        }

        // 4. Resolve and apply governor
        let desired_governor = if !cpu.governor.is_empty() {
            Some(cpu.governor.as_str())
        } else {
            self.system_default_governor.as_deref()
        };

        if let Some(gov) = desired_governor {
            if self.is_governor_available(gov) {
                if let Err(e) = self.cpu_ctrl.set_governor(Some(gov)) {
                    rollback_online_cores(&self.cpu_ctrl);
                    rollback_pstate(&self.cpu_ctrl);
                    rollback_freqs(&self.cpu_ctrl);
                    return Err(format!("Failed to apply CPU governor '{gov}': {e}"));
                }
            } else if self.warned_governors.len() < 64
                && self.warned_governors.insert(gov.to_string())
            {
                warn!(
                    "CpuWorker: Governor '{}' is not available on this system",
                    gov
                );
            }
        }

        // 5. Apply Energy Performance Preference (EPP) after governor switch
        let is_explicit_epp = !cpu.energy_performance_preference.is_empty();
        let target_epp = if is_explicit_epp {
            Some(cpu.energy_performance_preference.as_str())
        } else {
            self.system_default_epp.as_deref()
        };

        if !self.no_epp_write_quirk {
            if let Some(epp) = target_epp {
                if self.is_epp_available(epp) {
                    let mut epp_write_ok = true;
                    if let Err(e) = self.cpu_ctrl.set_energy_performance_preference(Some(epp)) {
                        let is_ebusy = {
                            #[cfg(unix)]
                            {
                                e.raw_os_error() == Some(libc::EBUSY)
                            }
                            #[cfg(not(unix))]
                            {
                                false
                            }
                        };
                        if is_ebusy {
                            epp_write_ok = false;
                            debug!("CpuWorker: EPP write returned transient EBUSY; keeping EPP management enabled");
                        } else if e.kind() != std::io::ErrorKind::NotFound && is_explicit_epp {
                            rollback_online_cores(&self.cpu_ctrl);
                            rollback_pstate(&self.cpu_ctrl);
                            rollback_freqs(&self.cpu_ctrl);
                            if let Some(ref g) = prev_gov {
                                let _ = self.cpu_ctrl.set_governor(Some(g));
                            }
                            if let Some(ref prev) = prev_epp {
                                let _ = self.cpu_ctrl.set_energy_performance_preference(Some(prev));
                            }
                            return Err(format!("Failed to apply CPU EPP '{epp}': {e}"));
                        } else {
                            epp_write_ok = false;
                        }
                    }

                    // Verification check: detect EPP write rejection quirks
                    if is_explicit_epp && epp_write_ok {
                        if let Some(first_core) = self.cpu_ctrl.first_online_core() {
                            if let Some(ref current_epp) =
                                first_core.read_energy_performance_preference()
                            {
                                if current_epp != epp {
                                    if self.intel_pstate_performance_owns_epp(
                                        first_core,
                                        epp,
                                        current_epp,
                                        None,
                                        None,
                                    ) {
                                        info!(
                                            "CpuWorker: intel_pstate performance governor owns EPP; sysfs reports '{}'",
                                            current_epp
                                        );
                                    } else {
                                        self.no_epp_write_quirk = true;
                                        warn!(
                                            "CpuWorker: EPP write to sysfs rejected (requested '{}', got '{}'). Disabling EPP management",
                                            epp, current_epp
                                        );
                                    }
                                }
                            }
                        }
                    }
                } else if is_explicit_epp
                    && self.warned_epps.len() < 64
                    && self.warned_epps.insert(epp.to_string())
                {
                    warn!("CpuWorker: EPP '{}' is not available on this system", epp);
                }
            }
        }

        // 6. Write requested scaling frequencies
        let rollback_on_freq_err = |ctrl: &CpuController| {
            rollback_online_cores(ctrl);
            rollback_pstate(ctrl);
            rollback_freqs(ctrl);
            if let Some(ref g) = prev_gov {
                let _ = ctrl.set_governor(Some(g));
            }
            if let Some(ref epp) = prev_epp {
                let _ = ctrl.set_energy_performance_preference(Some(epp));
            }
        };
        if req_min_freq == Some(-2) && req_max_freq.is_some() {
            if let Err(e) = self.cpu_ctrl.set_governor_scaling_max_frequency_cached(
                req_max_freq,
                cpu.no_turbo,
                &mut freq_snapshots,
            ) {
                rollback_on_freq_err(&self.cpu_ctrl);
                return Err(format!("Failed to set scaling max frequency: {e}"));
            }
            if let Err(e) = self.cpu_ctrl.set_governor_scaling_min_frequency_cached(
                req_min_freq,
                cpu.no_turbo,
                &mut freq_snapshots,
            ) {
                rollback_on_freq_err(&self.cpu_ctrl);
                return Err(format!("Failed to set scaling min frequency: {e}"));
            }
        } else {
            if let Err(e) = self.cpu_ctrl.set_governor_scaling_min_frequency_cached(
                req_min_freq,
                cpu.no_turbo,
                &mut freq_snapshots,
            ) {
                rollback_on_freq_err(&self.cpu_ctrl);
                return Err(format!("Failed to set scaling min frequency: {e}"));
            }
            if let Err(e) = self.cpu_ctrl.set_governor_scaling_max_frequency_cached(
                req_max_freq,
                cpu.no_turbo,
                &mut freq_snapshots,
            ) {
                rollback_on_freq_err(&self.cpu_ctrl);
                return Err(format!("Failed to set scaling max frequency: {e}"));
            }
        }

        // 7. Ensure turbo settings remain applied after frequency bounds writes
        if self
            .cpu_ctrl
            .read_intel_pstate_no_turbo()
            .is_some_and(|cur| cur != cpu.no_turbo)
        {
            if let Err(e) = self.cpu_ctrl.write_intel_pstate_no_turbo(cpu.no_turbo) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!(
                        "CpuWorker: failed to reapply intel_pstate no_turbo={}: {e}",
                        cpu.no_turbo
                    );
                }
            }
        }
        if self
            .cpu_ctrl
            .read_intel_hwp_dynamic_boost()
            .is_some_and(|cur| cur != cpu.hwp_dynamic_boost)
        {
            if let Err(e) = self
                .cpu_ctrl
                .write_intel_hwp_dynamic_boost(cpu.hwp_dynamic_boost)
            {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!(
                        "CpuWorker: failed to reapply intel_hwp_dynamic_boost={}: {e}",
                        cpu.hwp_dynamic_boost
                    );
                }
            }
        }

        Ok(())
    }

    /// Reset all CPU settings back to unconstrained system defaults.
    pub fn set_cpu_default_config(&mut self) {
        self.clear_core_freq_cache();
        let _ = self.cpu_ctrl.write_intel_pstate_no_turbo(false);
        let _ = self.cpu_ctrl.write_intel_hwp_dynamic_boost(false);

        // Bring all cores online
        let _ = self.cpu_ctrl.use_cores(None);

        // Reset frequency limits to full hardware boundaries
        let mut freq_snapshots =
            std::collections::HashMap::with_capacity(self.cpu_ctrl.cores.len());
        let _ = self.cpu_ctrl.set_governor_scaling_min_frequency_cached(
            None,
            false,
            &mut freq_snapshots,
        );
        let _ = self.cpu_ctrl.set_governor_scaling_max_frequency_cached(
            None,
            false,
            &mut freq_snapshots,
        );

        // Restore default governor before EPP so intel_pstate does not reject EPP with EBUSY
        if let Some(ref default_gov) = self.system_default_governor {
            if self.is_governor_available(default_gov) {
                let _ = self.cpu_ctrl.set_governor(Some(default_gov));
            }
        }

        if !self.no_epp_write_quirk {
            if let Some(ref default_epp) = self.system_default_epp {
                let _ = self
                    .cpu_ctrl
                    .set_energy_performance_preference(Some(default_epp));
            }
        }

        let _ = self.cpu_ctrl.write_intel_pstate_no_turbo(false);
        let _ = self.cpu_ctrl.write_intel_hwp_dynamic_boost(false);
    }

    /// Check if current hardware state matches active profile.
    pub fn validate_cpu_freq(&self, profile: &UccProfile) -> bool {
        {
            let mut guard = self
                .core_freq_cache
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.ticks = guard.ticks.wrapping_add(1);
            if guard.ticks >= CORE_FREQ_CACHE_REFRESH_TICKS {
                guard.ticks = 0;
                guard.entries.clear();
            }
        }
        let ok = self.validate_cpu_freq_inner(profile);
        if !ok {
            self.clear_core_freq_cache();
        }
        ok
    }

    fn validate_cpu_freq_inner(&self, profile: &UccProfile) -> bool {
        let cpu = &profile.cpu;
        let (req_min_freq, req_max_freq) = effective_freq_targets(cpu);

        if self.cpu_ctrl.cores.is_empty() && (req_min_freq.is_some() || req_max_freq.is_some()) {
            return false;
        }

        // Validate intel_pstate no_turbo drift once globally per C++ CpuWorker.hpp:515-527
        let cur_no_turbo = self.cpu_ctrl.read_intel_pstate_no_turbo();
        if let Some(nt) = cur_no_turbo {
            if nt != cpu.no_turbo {
                return false;
            }
        }
        if let Some(hwp) = self.cpu_ctrl.read_intel_hwp_dynamic_boost() {
            if hwp != cpu.hwp_dynamic_boost {
                return false;
            }
        }
        let no_turbo = cur_no_turbo.unwrap_or(cpu.no_turbo);

        let enabled_set: Option<HashSet<u32>> = cpu
            .enabled_cores
            .as_ref()
            .map(|e| e.iter().copied().collect());
        let target_online_count = if enabled_set.is_none() && !self.cpu_ctrl.cores.is_empty() {
            let total = self.cpu_ctrl.cores.len() as u32;
            Some(cpu.online_cores.unwrap_or(total).clamp(1, total))
        } else {
            None
        };

        let desired_governor = if !cpu.governor.is_empty() {
            Some(cpu.governor.as_str())
        } else {
            self.system_default_governor.as_deref()
        };
        let desired_epp =
            if !self.no_epp_write_quirk && !cpu.energy_performance_preference.is_empty() {
                Some(cpu.energy_performance_preference.as_str())
            } else {
                None
            };

        let mut gov_to_check: Option<Option<&str>> = None;
        let mut epp_to_check: Option<Option<&str>> = None;
        let mut cached_driver: Option<String> = None;
        let mut acpi_fallback: Option<bool> = None;
        let check_no_turbo_base_cap = cur_no_turbo.is_none() && cpu.no_turbo;
        let check_freqs =
            req_min_freq.is_some() || req_max_freq.is_some() || check_no_turbo_base_cap;
        let mut freq_cache = check_freqs.then(|| {
            self.core_freq_cache
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        });

        let mut first_online_core = None;
        for (i, core) in self.cpu_ctrl.cores.iter().enumerate() {
            let (controllable, online_opt) = core.read_online_state();
            let Some(is_online) = online_opt else {
                return false;
            };

            if let Some(ref set) = enabled_set {
                let should_be_online = set.contains(&core.core_index);
                if is_online != should_be_online {
                    return false;
                }
            } else if let Some(count) = target_online_count {
                let should_be_online = (i as u32) < count || !controllable;
                if is_online != should_be_online {
                    return false;
                }
            }

            if !is_online {
                continue;
            }
            if first_online_core.is_none() {
                first_online_core = Some(core);
            }

            // Validate governor drift per C++ CpuWorker.hpp:482-494
            let resolved_gov = *gov_to_check.get_or_insert_with(|| {
                desired_governor.filter(|&gov| core.has_available_governor(gov))
            });
            let mut cur_gov: Option<&str> = None;
            if let Some(gov) = resolved_gov {
                match core.check_scaling_governor(gov) {
                    Some(Ok(())) => cur_gov = Some(gov),
                    Some(Err(actual_gov)) => {
                        debug!(
                            "CpuWorker: Core {} scaling governor '{}' != expected '{}'",
                            core.core_index, actual_gov, gov
                        );
                        return false;
                    }
                    None => {}
                }
            }

            // Validate EPP drift per C++ CpuWorker.hpp:496-512
            let resolved_epp = *epp_to_check
                .get_or_insert_with(|| desired_epp.filter(|&epp| core.has_available_epp(epp)));
            if let Some(epp) = resolved_epp {
                if let Some(Err(ref current_epp)) = core.check_epp(epp) {
                    if cached_driver.is_none() {
                        if let Some(driver) = core.read_scaling_driver() {
                            cached_driver = Some(driver);
                        }
                    }
                    if !self.intel_pstate_performance_owns_epp(
                        core,
                        epp,
                        current_epp,
                        cur_gov,
                        Some(cached_driver.as_deref()),
                    ) {
                        debug!(
                            "CpuWorker: Core {} EPP '{}' != expected '{}'",
                            core.core_index, current_epp, epp
                        );
                        return false;
                    }
                }
            }

            if let Some(ref mut cache) = freq_cache {
                let scaling_min = core.read_scaling_min_freq();
                let scaling_max = core.read_scaling_max_freq();
                let snapshot = cache
                    .entries
                    .entry((core.core_index, no_turbo))
                    .or_insert_with(|| CoreFreqSnapshot::read(core, no_turbo));

                let check_max = req_max_freq.is_some()
                    || (check_no_turbo_base_cap
                        && snapshot.effective_hw_max.is_some()
                        && snapshot.cpuinfo_max.is_some()
                        && snapshot.effective_hw_max < snapshot.cpuinfo_max);

                if req_min_freq.is_some() || check_max {
                    // Derive expected bounds from hardware limits `(cpuinfo_min, effective_hw_max)`
                    // using the same write order as `apply_cpu_profile` rather than clamping
                    // against live (potentially drifted) `scaling_min`/`scaling_max` values.
                    let hw_min = snapshot.cpuinfo_min;
                    let hw_max = snapshot.effective_hw_max;
                    let acpi_fb = if check_max {
                        match acpi_fallback {
                            Some(fb) => fb,
                            None => {
                                if cached_driver.is_none() {
                                    if let Some(driver) = core.read_scaling_driver() {
                                        cached_driver = Some(driver);
                                    }
                                }
                                if let Some(driver) = cached_driver.as_deref() {
                                    let fb = driver == "acpi-cpufreq" && self.cpu_ctrl.has_boost();
                                    acpi_fallback = Some(fb);
                                    fb
                                } else {
                                    false
                                }
                            }
                        }
                    } else {
                        false
                    };

                    let (expected_min, expected_max) =
                        if req_min_freq == Some(-2) && req_max_freq.is_some() {
                            let exp_max = self.cpu_ctrl.compute_effective_max_freq_cached(
                                snapshot,
                                req_max_freq,
                                acpi_fb,
                                hw_min,
                                hw_max,
                            );
                            let exp_min = self.cpu_ctrl.compute_effective_min_freq_cached(
                                snapshot,
                                req_min_freq,
                                hw_min,
                                exp_max,
                            );
                            (exp_min, exp_max)
                        } else {
                            let exp_min = self.cpu_ctrl.compute_effective_min_freq_cached(
                                snapshot,
                                req_min_freq,
                                hw_min,
                                hw_max,
                            );
                            let exp_max = if check_max {
                                self.cpu_ctrl.compute_effective_max_freq_cached(
                                    snapshot,
                                    req_max_freq,
                                    acpi_fb,
                                    exp_min,
                                    hw_max,
                                )
                            } else {
                                None
                            };
                            (exp_min, exp_max)
                        };

                    if req_min_freq.is_some() {
                        match (scaling_min, expected_min) {
                            (Some(cur), Some(exp)) if cur == exp && scaling_max.is_some() => {}
                            _ => {
                                debug!(
                                    "CpuWorker: Core {} min freq mismatch or missing nodes",
                                    core.core_index
                                );
                                return false;
                            }
                        }
                    }

                    if check_max {
                        match (scaling_max, expected_max) {
                            (Some(cur), Some(exp)) if cur == exp && scaling_min.is_some() => {}
                            _ => {
                                debug!(
                                    "CpuWorker: Core {} max freq mismatch or missing nodes",
                                    core.core_index
                                );
                                return false;
                            }
                        }
                    }
                }
            }
        }

        if cur_no_turbo.is_none() {
            if let (Some(first_core), Some(cur_boost)) =
                (first_online_core, self.cpu_ctrl.read_boost())
            {
                let expected_boost = if cpu.no_turbo {
                    false
                } else if let Some(req) = req_max_freq {
                    let driver = cached_driver.or_else(|| first_core.read_scaling_driver());
                    if driver.as_deref() == Some("acpi-cpufreq") {
                        let max_avail = if let Some(ref mut cache) = freq_cache {
                            let snap = cache
                                .entries
                                .entry((first_core.core_index, false))
                                .or_insert_with(|| CoreFreqSnapshot::read(first_core, false));
                            let max_freq = snap.cpuinfo_max.unwrap_or(0);
                            snap.available_freqs
                                .as_ref()
                                .and_then(|v| v.iter().copied().max())
                                .unwrap_or(max_freq)
                        } else {
                            let snap = CoreFreqSnapshot::read(first_core, false);
                            let max_freq = snap.cpuinfo_max.unwrap_or(0);
                            snap.available_freqs
                                .as_ref()
                                .and_then(|v| v.iter().copied().max())
                                .unwrap_or(max_freq)
                        };
                        if req < 0 {
                            // Sentinel (e.g. -2 = max non-turbo frequency): boost must be off.
                            false
                        } else {
                            req > max_avail as i64
                        }
                    } else {
                        true
                    }
                } else {
                    true
                };
                if cur_boost != expected_boost {
                    return false;
                }
            }
        }

        true
    }

    /// Periodic worker iteration.
    pub fn on_work(&mut self, profile: &UccProfile) -> bool {
        if self.validate_cpu_freq(profile) {
            if self.validation_failure_count > 0 {
                self.validation_failure_count = 0;
            }
            if self.reapply_gave_up {
                self.reapply_gave_up = false;
            }
            true
        } else {
            if self.reapply_gave_up {
                return false;
            }

            self.validation_failure_count += 1;
            if self.validation_failure_count > MAX_REAPPLY_ATTEMPTS {
                warn!(
                    "CpuWorker: CPU settings keep being reverted by another service. Giving up after {} attempts.",
                    MAX_REAPPLY_ATTEMPTS
                );
                self.reapply_gave_up = true;
                return false;
            }

            info!(
                "CpuWorker: Incorrect settings, reapplying profile (attempt {}/{})",
                self.validation_failure_count, MAX_REAPPLY_ATTEMPTS
            );
            if let Err(err) = self.apply_cpu_profile(profile) {
                warn!(
                    attempt = self.validation_failure_count,
                    max_attempts = MAX_REAPPLY_ATTEMPTS,
                    error = %err,
                    "CpuWorker: failed to reapply CPU profile"
                );
            }
            false
        }
    }

    /// Reapply profile and reset retry tracking.
    pub fn reapply_profile(&mut self, profile: &UccProfile) -> Result<(), String> {
        self.validation_failure_count = 0;
        self.reapply_gave_up = false;
        self.clear_core_freq_cache();
        self.apply_cpu_profile(profile)
    }

    fn is_governor_available(&self, governor: &str) -> bool {
        self.cpu_ctrl
            .first_online_core()
            .is_some_and(|c| c.has_available_governor(governor))
    }

    fn is_epp_available(&self, epp: &str) -> bool {
        self.cpu_ctrl
            .first_online_core()
            .is_some_and(|c| c.has_available_epp(epp))
    }

    fn intel_pstate_performance_owns_epp(
        &self,
        core: &LogicalCpu,
        _requested_epp: &str,
        current_epp: &str,
        cur_gov: Option<&str>,
        scaling_driver: Option<Option<&str>>,
    ) -> bool {
        if !matches!(current_epp, "performance" | "default") {
            return false;
        }
        let driver_matches = match scaling_driver {
            Some(d) => matches!(d, Some("intel_pstate" | "amd-pstate-epp")),
            None => matches!(
                core.read_scaling_driver().as_deref(),
                Some("intel_pstate" | "amd-pstate-epp")
            ),
        };
        if !driver_matches {
            return false;
        }
        match cur_gov {
            Some(g) => g == "performance",
            None => core.read_scaling_governor().as_deref() == Some("performance"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn apply_cpu_profile_no_turbo_does_not_toggle_cpufreq_boost() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();

        fs::write(root.join("present"), "0").unwrap();
        fs::write(root.join("possible"), "0").unwrap();
        fs::write(root.join("online"), "0").unwrap();

        // Non-intel_pstate system using global cpufreq/boost.
        // Keep a trailing newline sentinel ("0\n") so any transient write ("1" then "0")
        // during Step 3 widening is immediately detectable.
        let global_cpufreq = root.join("cpufreq");
        fs::create_dir_all(&global_cpufreq).unwrap();
        let boost_path = global_cpufreq.join("boost");
        fs::write(&boost_path, "0\n").unwrap();

        let cpu0 = root.join("cpu0");
        let topo0 = cpu0.join("topology");
        let cpufreq0 = cpu0.join("cpufreq");
        fs::create_dir_all(&topo0).unwrap();
        fs::create_dir_all(&cpufreq0).unwrap();
        fs::write(topo0.join("core_id"), "0").unwrap();
        fs::write(topo0.join("thread_siblings_list"), "0").unwrap();
        fs::write(cpufreq0.join("scaling_driver"), "amd-pstate-epp").unwrap();
        fs::write(cpufreq0.join("cpuinfo_min_freq"), "800000").unwrap();
        fs::write(cpufreq0.join("cpuinfo_max_freq"), "4500000").unwrap();
        fs::write(cpufreq0.join("base_frequency"), "3200000").unwrap();
        fs::write(cpufreq0.join("scaling_min_freq"), "1200000").unwrap();
        fs::write(cpufreq0.join("scaling_max_freq"), "2800000").unwrap();
        fs::write(cpufreq0.join("scaling_governor"), "powersave").unwrap();
        fs::write(
            cpufreq0.join("scaling_available_governors"),
            "powersave performance",
        )
        .unwrap();

        let mut worker = CpuWorker::new(root);
        let mut profile = UccProfile::new("no-turbo-boost", "No Turbo Boost");
        profile.cpu.no_turbo = true;
        profile.cpu.governor = "powersave".to_string();
        profile.cpu.min_freq_khz = Some(1000000);
        profile.cpu.max_freq_khz = Some(2500000);

        worker
            .apply_cpu_profile(&profile)
            .expect("apply_cpu_profile should succeed");

        // Sentinel must remain untouched ("0\n"), proving cpufreq/boost was never toggled 0 -> 1 -> 0.
        assert_eq!(
            fs::read_to_string(&boost_path).unwrap(),
            "0\n",
            "cpufreq/boost must stay 0 without transient toggle during Step 3 frequency widening"
        );
        assert_eq!(worker.cpu_ctrl.read_boost(), Some(false));
        assert_eq!(
            fs::read_to_string(cpufreq0.join("scaling_min_freq"))
                .unwrap()
                .trim(),
            "1000000"
        );
        assert_eq!(
            fs::read_to_string(cpufreq0.join("scaling_max_freq"))
                .unwrap()
                .trim(),
            "2500000"
        );
        assert!(worker.validate_cpu_freq(&profile));
    }

    fn setup_single_core_sysfs(
        driver: &str,
        with_boost: bool,
        avail_freqs: Option<&str>,
    ) -> TempDir {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();

        fs::write(root.join("present"), "0").unwrap();
        fs::write(root.join("possible"), "0").unwrap();
        fs::write(root.join("online"), "0").unwrap();

        if with_boost {
            let global_cpufreq = root.join("cpufreq");
            fs::create_dir_all(&global_cpufreq).unwrap();
            fs::write(global_cpufreq.join("boost"), "1").unwrap();
        }

        let cpu0 = root.join("cpu0");
        let topo0 = cpu0.join("topology");
        let cpufreq0 = cpu0.join("cpufreq");
        fs::create_dir_all(&topo0).unwrap();
        fs::create_dir_all(&cpufreq0).unwrap();
        fs::write(topo0.join("core_id"), "0").unwrap();
        fs::write(topo0.join("thread_siblings_list"), "0").unwrap();
        fs::write(cpufreq0.join("scaling_driver"), driver).unwrap();
        fs::write(cpufreq0.join("cpuinfo_min_freq"), "800000").unwrap();
        fs::write(cpufreq0.join("cpuinfo_max_freq"), "4500000").unwrap();
        fs::write(cpufreq0.join("scaling_min_freq"), "800000").unwrap();
        fs::write(cpufreq0.join("scaling_max_freq"), "4500000").unwrap();
        fs::write(cpufreq0.join("scaling_governor"), "powersave").unwrap();
        fs::write(
            cpufreq0.join("scaling_available_governors"),
            "powersave performance",
        )
        .unwrap();
        if let Some(freqs) = avail_freqs {
            fs::write(cpufreq0.join("scaling_available_frequencies"), freqs).unwrap();
        }
        temp
    }

    #[test]
    fn rc049_max_freq_sentinel_reduced_applied_and_validated() {
        let temp = setup_single_core_sysfs(
            "amd-pstate-epp",
            false,
            Some("800000 1800000 2800000 3800000 4500000"),
        );
        let cpufreq0 = temp.path().join("cpu0/cpufreq");
        let mut worker = CpuWorker::new(temp.path());

        let mut profile = UccProfile::new("sentinel-max", "Sentinel Max");
        profile.cpu.governor = "powersave".to_string();
        profile.cpu.max_freq_sentinel = Some(-1);

        worker
            .apply_cpu_profile(&profile)
            .expect("apply_cpu_profile with max_freq_sentinel=-1 should succeed");
        assert_eq!(
            fs::read_to_string(cpufreq0.join("scaling_max_freq"))
                .unwrap()
                .trim(),
            "2800000"
        );
        assert!(worker.validate_cpu_freq(&profile));

        // Simulate external drift back to full hardware max
        fs::write(cpufreq0.join("scaling_max_freq"), "4500000").unwrap();
        assert!(
            !worker.validate_cpu_freq(&profile),
            "drift away from max_freq_sentinel=-1 target must be detected"
        );
    }

    #[test]
    fn rc049_max_freq_sentinel_acpi_disables_boost_and_detects_drift() {
        let temp = setup_single_core_sysfs("acpi-cpufreq", true, Some("800000 2000000 3200000"));
        let boost_path = temp.path().join("cpufreq/boost");
        let mut worker = CpuWorker::new(temp.path());

        let mut profile = UccProfile::new("sentinel-acpi", "Sentinel ACPI");
        profile.cpu.governor = "powersave".to_string();
        profile.cpu.max_freq_sentinel = Some(-1);

        worker
            .apply_cpu_profile(&profile)
            .expect("apply_cpu_profile with acpi-cpufreq max_freq_sentinel=-1 should succeed");
        assert_eq!(worker.cpu_ctrl.read_boost(), Some(false));
        assert!(worker.validate_cpu_freq(&profile));

        // Simulate external drift re-enabling cpufreq/boost
        fs::write(&boost_path, "1").unwrap();
        assert!(
            !worker.validate_cpu_freq(&profile),
            "boost drift under acpi-cpufreq max_freq_sentinel=-1 must be detected"
        );
    }

    #[test]
    fn rc049_min_freq_sentinel_max_as_min_applied_and_validated() {
        let temp = setup_single_core_sysfs("amd-pstate-epp", false, None);
        let cpufreq0 = temp.path().join("cpu0/cpufreq");
        let mut worker = CpuWorker::new(temp.path());

        // Case 1: min_freq_sentinel = -2 alone pins scaling_min_freq to hardware max
        let mut profile_full = UccProfile::new("sentinel-min-full", "Sentinel Min Full");
        profile_full.cpu.governor = "powersave".to_string();
        profile_full.cpu.min_freq_sentinel = Some(-2);

        worker
            .apply_cpu_profile(&profile_full)
            .expect("apply_cpu_profile with min_freq_sentinel=-2 should succeed");
        assert_eq!(
            fs::read_to_string(cpufreq0.join("scaling_min_freq"))
                .unwrap()
                .trim(),
            "4500000"
        );
        assert!(worker.validate_cpu_freq(&profile_full));

        // External drift back to hardware min must be detected
        fs::write(cpufreq0.join("scaling_min_freq"), "800000").unwrap();
        assert!(!worker.validate_cpu_freq(&profile_full));

        // Case 2: min_freq_sentinel = -2 paired with max_freq_khz pins both to max_freq_khz
        let mut profile_paired = UccProfile::new("sentinel-min-paired", "Sentinel Min Paired");
        profile_paired.cpu.governor = "powersave".to_string();
        profile_paired.cpu.min_freq_sentinel = Some(-2);
        profile_paired.cpu.max_freq_khz = Some(3_000_000);

        worker
            .apply_cpu_profile(&profile_paired)
            .expect("apply_cpu_profile with min_freq_sentinel=-2 + max_freq_khz should succeed");
        assert_eq!(
            fs::read_to_string(cpufreq0.join("scaling_min_freq"))
                .unwrap()
                .trim(),
            "3000000"
        );
        assert_eq!(
            fs::read_to_string(cpufreq0.join("scaling_max_freq"))
                .unwrap()
                .trim(),
            "3000000"
        );
        assert!(worker.validate_cpu_freq(&profile_paired));
    }

    #[test]
    fn rc051_coupled_drift_detected_for_paired_min_sentinel_and_max() {
        let temp = setup_single_core_sysfs("amd-pstate-epp", false, None);
        let cpufreq0 = temp.path().join("cpu0/cpufreq");
        let mut worker = CpuWorker::new(temp.path());

        let mut profile = UccProfile::new("rc051-paired", "RC-051 Paired");
        profile.cpu.governor = "powersave".to_string();
        profile.cpu.min_freq_sentinel = Some(-2);
        profile.cpu.max_freq_khz = Some(3_000_000);

        worker.apply_cpu_profile(&profile).unwrap();
        assert!(worker.validate_cpu_freq(&profile));

        // Coupled external drift raising both scaling_min and scaling_max to 4.5 GHz
        fs::write(cpufreq0.join("scaling_max_freq"), "4500000").unwrap();
        fs::write(cpufreq0.join("scaling_min_freq"), "4500000").unwrap();
        assert!(
            !worker.validate_cpu_freq(&profile),
            "coupled upward drift on paired min_freq_sentinel=-2 + max_freq_khz must be detected"
        );
    }

    #[test]
    fn rc051_coupled_drift_detected_for_standalone_min_sentinel() {
        let temp = setup_single_core_sysfs("amd-pstate-epp", false, None);
        let cpufreq0 = temp.path().join("cpu0/cpufreq");
        let mut worker = CpuWorker::new(temp.path());

        let mut profile = UccProfile::new("rc051-min-only", "RC-051 Min Only");
        profile.cpu.governor = "powersave".to_string();
        profile.cpu.min_freq_sentinel = Some(-2);

        worker.apply_cpu_profile(&profile).unwrap();
        assert!(worker.validate_cpu_freq(&profile));

        // Coupled external drift lowering both scaling_min and scaling_max to 800 MHz
        fs::write(cpufreq0.join("scaling_min_freq"), "800000").unwrap();
        fs::write(cpufreq0.join("scaling_max_freq"), "800000").unwrap();
        assert!(
            !worker.validate_cpu_freq(&profile),
            "coupled downward drift on standalone min_freq_sentinel=-2 must be detected"
        );
    }

    #[test]
    fn rc051_coupled_drift_detected_for_standalone_max_freq() {
        let temp = setup_single_core_sysfs("amd-pstate-epp", false, None);
        let cpufreq0 = temp.path().join("cpu0/cpufreq");
        let mut worker = CpuWorker::new(temp.path());

        let mut profile = UccProfile::new("rc051-max-only", "RC-051 Max Only");
        profile.cpu.governor = "powersave".to_string();
        profile.cpu.max_freq_khz = Some(2_500_000);

        worker.apply_cpu_profile(&profile).unwrap();
        assert!(worker.validate_cpu_freq(&profile));

        // Coupled external drift raising both scaling_min and scaling_max to 3.5 GHz
        fs::write(cpufreq0.join("scaling_max_freq"), "3500000").unwrap();
        fs::write(cpufreq0.join("scaling_min_freq"), "3500000").unwrap();
        assert!(
            !worker.validate_cpu_freq(&profile),
            "coupled upward drift on standalone max_freq_khz must be detected"
        );
    }
}
