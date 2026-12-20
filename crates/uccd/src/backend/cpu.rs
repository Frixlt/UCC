// SPDX-License-Identifier: GPL-3.0-or-later

//! CPU discovery, frequency ordering, AMD boost, cached topology, and drift recovery (`ISSUE-07`, `ISSUE-19`, `ISSUE-28`).

use super::{CpuApplyResult, CpuDefaultsSnapshot, LiveUccdBackend, PerCpuSnapshot};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use tracing::{debug, warn};
use ucc_core::UccProfile;
use ucc_hardware::{parse_cpu_range_list, CpuTopology, Sysfs, MAX_REAPPLY_ATTEMPTS};

fn is_ebusy_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::ResourceBusy {
        return true;
    }
    #[cfg(unix)]
    {
        if err.raw_os_error() == Some(nix::libc::EBUSY) {
            return true;
        }
    }
    false
}

impl LiveUccdBackend {
    pub(super) fn read_whitespace_tokens(&self, path: &Path) -> Vec<String> {
        self.sysfs
            .read(path)
            .ok()
            .map(|raw| raw.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default()
    }

    pub(super) fn read_u32_sysfs(&self, path: &Path) -> Option<u32> {
        let mut parsed = None;
        self.sysfs
            .read_with_str(path, &mut |s| {
                parsed = s.trim().parse::<u32>().ok();
            })
            .ok()?;
        parsed
    }

    pub(super) fn discover_all_cpu_dirs_for(
        sysfs: &dyn Sysfs,
        sys_root: &Path,
    ) -> Vec<(u32, PathBuf)> {
        let cpu_dir = sys_root.join("sys/devices/system/cpu");
        let Ok(entries) = sysfs.read_dir(&cpu_dir) else {
            return Vec::new();
        };
        let mut cpus: Vec<(u32, PathBuf)> = entries
            .into_iter()
            .filter_map(|entry| {
                let name = entry.file_name()?.to_str()?;
                let idx_str = name.strip_prefix("cpu")?;
                if idx_str.is_empty() || !idx_str.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let idx = idx_str.parse::<u32>().ok()?;
                Some((idx, entry))
            })
            .collect();
        cpus.sort_by_key(|(idx, _)| *idx);
        cpus
    }

    pub(super) fn discover_all_cpu_dirs(&self) -> Vec<(u32, PathBuf)> {
        Self::discover_all_cpu_dirs_for(self.sysfs.as_ref(), &self.sys_root)
    }

    /// Returns the first online CPU directory without scanning all cores in the common `cpu0` case.
    pub(super) fn first_online_cpu_dir(&self) -> Option<PathBuf> {
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
        {
            return None;
        }
        let cpu0 = self.sys_root.join("sys/devices/system/cpu/cpu0");
        let cpu0_present = self.sysfs.exists(&cpu0)
            || self.sysfs.exists(&cpu0.join("cpufreq/scaling_governor"))
            || self.sysfs.exists(&cpu0.join("cpufreq/cpuinfo_min_freq"))
            || self.sysfs.exists(&cpu0.join("cpufreq/cpuinfo_max_freq"));
        if cpu0_present {
            let online = self
                .sysfs
                .read(&cpu0.join("online"))
                .map(|v| v.trim() == "1")
                .unwrap_or(true);
            if online {
                return Some(cpu0);
            }
        }
        self.discover_all_cpu_dirs()
            .into_iter()
            .find(|(_, dir)| {
                self.sysfs
                    .read(&dir.join("online"))
                    .map(|v| v.trim() == "1")
                    .unwrap_or(true)
            })
            .map(|(_, dir)| dir)
    }

    /// Returns present CPU core count (`ISSUE-07`: reads `/sys/devices/system/cpu/present`, not merely online count).
    pub(super) fn read_present_cpu_count(&self) -> i32 {
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
        {
            return 0;
        }
        let cpu_root = self.sys_root.join("sys/devices/system/cpu");
        for node in ["present", "possible"] {
            if let Ok(raw) = self.sysfs.read(&cpu_root.join(node)) {
                let parsed = parse_cpu_range_list(&raw);
                if !parsed.is_empty() {
                    return parsed.len() as i32;
                }
            }
        }
        self.discover_all_cpu_dirs().len().max(1) as i32
    }

    /// Refreshes and returns cached CPU topology so P/E core labels survive offlining (`ISSUE-28`).
    pub(super) fn read_cpu_topology_cached_json(&self) -> String {
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
        {
            return "[]".to_string();
        }
        if self.sys_root == Path::new("/") {
            let cores = {
                let mut topo = self.lock_mutex(&self.cached_real_topology);
                let t = topo.get_or_insert_with(CpuTopology::default);
                t.read()
            };
            if !cores.is_empty() {
                return serde_json::to_string(&cores).unwrap_or_else(|_| "[]".to_string());
            }
        }
        let all_cpus = self.discover_all_cpu_dirs();
        let mut type_cache = self.lock_mutex(&self.cached_mock_core_types);
        let rows: Vec<Value> = all_cpus
            .into_iter()
            .map(|(id, dir)| {
                let online_path = dir.join("online");
                let hotpluggable = self.sysfs.exists(&online_path);
                let online = if hotpluggable {
                    self.sysfs
                        .read(&online_path)
                        .ok()
                        .is_some_and(|v| v.trim() == "1")
                } else {
                    true
                };
                let physical_core = if online {
                    self.sysfs
                        .read(&dir.join("topology/core_id"))
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .unwrap_or(id)
                } else {
                    id
                };
                let siblings = if online {
                    self.sysfs
                        .read(&dir.join("topology/thread_siblings_list"))
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| id.to_string())
                } else {
                    id.to_string()
                };
                let core_type = if let Some(cached) = type_cache.get(&id) {
                    cached.clone()
                } else {
                    let probed = self
                        .sysfs
                        .read(&dir.join("topology/core_type"))
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "unknown".to_string());
                    if online && probed != "unknown" {
                        type_cache.insert(id, probed.clone());
                    }
                    probed
                };
                let l2_id = if online {
                    (0..=6).find_map(|index| {
                        let cache_dir = dir.join(format!("cache/index{index}"));
                        let level = self.sysfs.read(&cache_dir.join("level")).ok()?;
                        if level.trim() != "2" {
                            return None;
                        }
                        if let Some(parsed) = self
                            .sysfs
                            .read(&cache_dir.join("id"))
                            .ok()
                            .and_then(|s| s.trim().parse::<u32>().ok())
                        {
                            return Some(parsed);
                        }
                        self.sysfs
                            .read(&cache_dir.join("shared_cpu_list"))
                            .ok()
                            .and_then(|s| {
                                ucc_hardware::cpu::parse_cpu_range_list(&s)
                                    .into_iter()
                                    .next()
                            })
                    })
                } else {
                    None
                };
                let mut row = json!({
                    "id": id,
                    "online": online,
                    "hotpluggable": hotpluggable,
                    "type": core_type,
                    "physicalCore": physical_core,
                    "siblings": siblings,
                });
                if let Some(l2) = l2_id {
                    row["l2Id"] = json!(l2);
                }
                row
            })
            .collect();
        serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string())
    }

    pub(super) fn capture_initial_cpu_defaults(&self) {
        if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
            || self.cooler_suspending.load(Ordering::SeqCst)
        {
            return;
        }
        if self.lock_mutex(&self.initial_cpu_defaults).is_some() {
            return;
        }
        let all_cpus = self.discover_all_cpu_dirs();
        if all_cpus.is_empty() {
            return;
        }
        let cpu_root = self.sys_root.join("sys/devices/system/cpu");
        let mut defaults = self.lock_mutex(&self.initial_cpu_defaults);
        if defaults.is_none() {
            let mut per_cpu = BTreeMap::new();
            for (_, dir) in &all_cpus {
                let cpufreq = dir.join("cpufreq");
                per_cpu.insert(
                    dir.clone(),
                    PerCpuSnapshot {
                        online: self
                            .sysfs
                            .read(&dir.join("online"))
                            .ok()
                            .map(|s| s.trim().to_string()),
                        governor: self
                            .sysfs
                            .read(&cpufreq.join("scaling_governor"))
                            .ok()
                            .map(|s| s.trim().to_string()),
                        epp: self
                            .sysfs
                            .read(&cpufreq.join("energy_performance_preference"))
                            .ok()
                            .map(|s| s.trim().to_string()),
                        min_freq_khz: self
                            .sysfs
                            .read(&cpufreq.join("scaling_min_freq"))
                            .ok()
                            .map(|s| s.trim().to_string()),
                        max_freq_khz: self
                            .sysfs
                            .read(&cpufreq.join("scaling_max_freq"))
                            .ok()
                            .map(|s| s.trim().to_string()),
                    },
                );
            }
            *defaults = Some(CpuDefaultsSnapshot {
                per_cpu,
                no_turbo: self
                    .sysfs
                    .read(&cpu_root.join("intel_pstate/no_turbo"))
                    .ok()
                    .map(|s| s.trim().to_string()),
                amd_boost: self
                    .sysfs
                    .read(&cpu_root.join("cpufreq/boost"))
                    .ok()
                    .map(|s| s.trim().to_string()),
                hwp_dynamic_boost: self
                    .sysfs
                    .read(&cpu_root.join("intel_pstate/hwp_dynamic_boost"))
                    .ok()
                    .map(|s| s.trim().to_string()),
            });
        }
    }

    pub(super) fn check_cpu_support_for_dir(
        &self,
        cpu_dir: &Path,
        cpu: &ucc_core::ProfileCpu,
    ) -> (bool, bool, bool, bool) {
        let cpufreq = cpu_dir.join("cpufreq");
        let mut gov_ok =
            !cpu.governor.is_empty() && self.sysfs.exists(&cpufreq.join("scaling_governor"));
        let mut gov_skipped = false;
        if gov_ok {
            let avail_path = cpufreq.join("scaling_available_governors");
            if let Ok(raw) = self.sysfs.read(&avail_path) {
                if !raw.split_whitespace().any(|g| g == cpu.governor) {
                    warn!(
                        "Skipping unavailable CPU governor '{}' for {} (available: {:?})",
                        cpu.governor,
                        cpu_dir.display(),
                        raw.trim()
                    );
                    gov_ok = false;
                    gov_skipped = true;
                }
            }
        }
        let mut epp_ok = !cpu.energy_performance_preference.is_empty()
            && self
                .sysfs
                .exists(&cpufreq.join("energy_performance_preference"));
        let mut epp_skipped = false;
        if epp_ok {
            let avail_path = cpufreq.join("energy_performance_available_preferences");
            if let Ok(raw) = self.sysfs.read(&avail_path) {
                if !raw
                    .split_whitespace()
                    .any(|e| e == cpu.energy_performance_preference)
                {
                    warn!(
                        "Skipping unavailable CPU EPP '{}' for {} (available: {:?})",
                        cpu.energy_performance_preference,
                        cpu_dir.display(),
                        raw.trim()
                    );
                    epp_ok = false;
                    epp_skipped = true;
                }
            }
        }
        (gov_ok, gov_skipped, epp_ok, epp_skipped)
    }

    fn record_in_flight_cpu_baseline(
        &self,
        tx_id: Option<u64>,
        path: &Path,
        observed_prev: &str,
    ) -> String {
        let Some(tx_id) = tx_id else {
            return observed_prev.to_string();
        };
        let mut inflight = self.lock_mutex(&self.in_flight_cpu_baselines);
        let baseline = inflight
            .iter()
            .filter(|(_, p, _)| p == path)
            .min_by_key(|(id, _, _)| *id)
            .map(|(_, _, prev)| prev.clone())
            .unwrap_or_else(|| observed_prev.to_string());
        if !inflight.iter().any(|(id, p, _)| *id == tx_id && p == path) {
            inflight.push((tx_id, path.to_path_buf(), baseline.clone()));
        }
        baseline
    }

    fn write_cpu_with_rollback_checked(
        &self,
        path: &Path,
        val: &str,
        rollback: &mut Vec<(PathBuf, String)>,
        allow_during_shutdown_rollback: bool,
        tx_id: Option<u64>,
    ) -> Result<(), String> {
        let write_aborted = || {
            self.rollback_aborted()
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
                || (!allow_during_shutdown_rollback && self.write_aborted_by_shutdown())
        };
        if write_aborted() {
            return Err("Shutdown or suspend in progress".to_string());
        }
        let prev = self
            .sysfs
            .read(path)
            .map_err(|e| format!("Failed reading baseline {}: {e}", path.display()))?;
        if prev.trim() == val.trim() {
            return Ok(());
        }
        if write_aborted() {
            return Err("Shutdown or suspend in progress".to_string());
        }
        let baseline = self.record_in_flight_cpu_baseline(tx_id, path, prev.trim());
        self.sysfs
            .write(path, val)
            .map_err(|e| format!("Failed writing {}: {e}", path.display()))?;
        rollback.push((path.to_path_buf(), baseline));
        Ok(())
    }

    fn write_cpu_with_known_prev_checked(
        &self,
        path: &Path,
        prev_trimmed: &str,
        val: &str,
        rollback: &mut Vec<(PathBuf, String)>,
        allow_during_shutdown_rollback: bool,
        tx_id: Option<u64>,
    ) -> Result<(), String> {
        if prev_trimmed == val.trim() {
            return Ok(());
        }
        if self.rollback_aborted()
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
            || (!allow_during_shutdown_rollback && self.write_aborted_by_shutdown())
        {
            return Err("Shutdown, suspend, or CPU sysfs poison in progress".to_string());
        }
        let baseline = self.record_in_flight_cpu_baseline(tx_id, path, prev_trimmed);
        self.sysfs
            .write(path, val)
            .map_err(|e| format!("Failed writing {}: {e}", path.display()))?;
        rollback.push((path.to_path_buf(), baseline));
        Ok(())
    }

    #[must_use]
    pub(super) fn rollback_cpu_writes(&self, writes: Vec<(PathBuf, String)>) -> bool {
        if writes.is_empty() {
            return true;
        }
        if self.rollback_aborted()
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
        {
            return false;
        }
        let mut ok = true;
        let apply_one = |path: PathBuf, prev: String, ok: &mut bool| -> bool {
            if self.rollback_aborted()
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
            {
                return false;
            }
            let is_epp =
                path.file_name().and_then(|n| n.to_str()) == Some("energy_performance_preference");
            if is_epp
                && self
                    .sysfs
                    .read(&path)
                    .is_ok_and(|cur| cur.trim() == prev.trim())
            {
                return true;
            }
            if self.rollback_aborted()
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
            {
                return false;
            }
            self.cpu_write_seq.fetch_add(1, Ordering::SeqCst);
            let write_res = self.sysfs.write(&path, &prev);
            self.cpu_write_seq.fetch_add(1, Ordering::SeqCst);
            if let Err(e) = write_res {
                let is_ebusy = is_ebusy_error(&e);
                let gov_is_performance = is_epp
                    && !self.rollback_aborted()
                    && !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
                    && path
                        .parent()
                        .and_then(|cpufreq| self.sysfs.read(&cpufreq.join("scaling_governor")).ok())
                        .is_some_and(|g| g.trim() == "performance");
                if is_epp && is_ebusy && gov_is_performance {
                    debug!(
                        "Ignoring EBUSY while rolling back CPU EPP node {} under performance governor",
                        path.display()
                    );
                } else {
                    warn!("Failed rolling back CPU sysfs node {}: {e}", path.display());
                    *ok = false;
                }
            } else if self.rollback_aborted()
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
            {
                *ok = false;
                return false;
            } else if let Ok(actual) = self.sysfs.read(&path) {
                if actual.trim() != prev.trim() {
                    warn!(
                        "CPU sysfs readback mismatch on {}: expected '{}', got '{}'",
                        path.display(),
                        prev.trim(),
                        actual.trim()
                    );
                    *ok = false;
                }
            }
            true
        };

        // Restore offlined CPUs first so their `cpufreq/scaling_{min,max}_freq` sysfs nodes
        // exist before we read live bounds to order min/max frequency rollbacks.
        let (online_up, mut ordered): (Vec<_>, Vec<_>) =
            writes.into_iter().rev().partition(|(path, prev)| {
                path.file_name().and_then(|n| n.to_str()) == Some("online") && prev.trim() == "1"
            });
        for (path, prev) in online_up {
            if !apply_one(path, prev, &mut ok) {
                return false;
            }
        }

        // Determine safe per-CPU `(scaling_min_freq, scaling_max_freq)` rollback order using
        // live sysfs bounds so restoring a lower `max` or higher `min` never trips `EINVAL`/clamp.
        let mut freq_targets: std::collections::HashMap<PathBuf, (Option<u64>, Option<u64>)> =
            std::collections::HashMap::new();
        for (path, prev) in &ordered {
            let Some(parent) = path.parent() else {
                continue;
            };
            match path.file_name().and_then(|n| n.to_str()) {
                Some("scaling_min_freq") => {
                    if let Ok(v) = prev.trim().parse::<u64>() {
                        freq_targets.entry(parent.to_path_buf()).or_default().0 = Some(v);
                    }
                }
                Some("scaling_max_freq") => {
                    if let Ok(v) = prev.trim().parse::<u64>() {
                        freq_targets.entry(parent.to_path_buf()).or_default().1 = Some(v);
                    }
                }
                _ => {}
            }
        }
        let mut min_first_by_dir: std::collections::HashMap<PathBuf, bool> =
            std::collections::HashMap::new();
        for (dir, (target_min, target_max)) in freq_targets {
            if self.rollback_aborted()
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
            {
                return false;
            }
            let cur_min = self
                .sysfs
                .read(&dir.join("scaling_min_freq"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            let cur_max = self
                .sysfs
                .read(&dir.join("scaling_max_freq"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            let min_first = match (target_min, target_max, cur_min, cur_max) {
                (_, Some(t_max), Some(c_min), _) if t_max < c_min => true,
                (Some(t_min), _, _, Some(c_max)) if t_min > c_max => false,
                _ => false,
            };
            min_first_by_dir.insert(dir, min_first);
        }
        ordered.sort_by_key(|(path, _)| {
            let min_first = path
                .parent()
                .and_then(|p| min_first_by_dir.get(p).copied())
                .unwrap_or(false);
            match path.file_name().and_then(|n| n.to_str()) {
                Some("scaling_governor") => (1u8, 0u8),
                Some("scaling_min_freq") => (1u8, if min_first { 1u8 } else { 2u8 }),
                Some("scaling_max_freq") => (1u8, if min_first { 2u8 } else { 1u8 }),
                Some("energy_performance_preference") => (2u8, 0u8),
                Some("online") => (3u8, 0u8),
                _ => (1u8, 3u8),
            }
        });
        for (path, prev) in ordered {
            if !apply_one(path, prev, &mut ok) {
                return false;
            }
        }
        ok
    }

    pub(super) fn apply_cpu_settings(
        &self,
        profile: &UccProfile,
    ) -> Result<CpuApplyResult, String> {
        self.apply_cpu_settings_for_reconcile(profile, false)
    }

    pub(super) fn apply_cpu_settings_for_reconcile(
        &self,
        profile: &UccProfile,
        allow_during_shutdown_rollback: bool,
    ) -> Result<CpuApplyResult, String> {
        self.apply_cpu_settings_inner(profile, true, true, allow_during_shutdown_rollback, None)
            .map_err(|(err, _)| err)
    }

    /// Applies CPU settings without performing unlocked internal rollback on failure;
    /// returns `Err((msg, partial_rollback))` so `apply_profile_txn` can roll back under
    /// `hw_reconcile_lock`.
    pub(super) fn apply_cpu_settings_deferred_rollback(
        &self,
        profile: &UccProfile,
        tx_id: Option<u64>,
    ) -> Result<CpuApplyResult, (String, Vec<(PathBuf, String)>)> {
        self.apply_cpu_settings_inner(profile, true, false, false, tx_id)
    }

    fn apply_cpu_settings_inner(
        &self,
        profile: &UccProfile,
        reset_reapply_attempts: bool,
        rollback_internally_on_err: bool,
        allow_during_shutdown_rollback: bool,
        tx_id: Option<u64>,
    ) -> Result<CpuApplyResult, (String, Vec<(PathBuf, String)>)> {
        if self.is_vendor_unsupported() || ucc_config::is_read_only_preview() {
            return Ok(CpuApplyResult {
                rollback: Vec::new(),
                managed_paths: HashSet::new(),
                fully_applied: true,
                own_write_seq_bumps: 0,
            });
        }
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
        {
            return Err((
                "CPU sysfs write aborted by suspend or domain poison".to_string(),
                Vec::new(),
            ));
        }
        let enabled = self
            .read_rw(&self.settings)
            .cpu_settings_enabled
            .unwrap_or(true);
        if !enabled {
            return Ok(CpuApplyResult {
                rollback: Vec::new(),
                managed_paths: HashSet::new(),
                fully_applied: true,
                own_write_seq_bumps: 0,
            });
        }

        let mode_name = self.current_decision().effective.mode_name();
        let mut overlaid = profile.clone();
        self.power_devices.overlay_cpu(&mut overlaid, mode_name);
        let cpu = &overlaid.cpu;

        let all_cpus = self.discover_all_cpu_dirs();
        if all_cpus.is_empty() {
            return Ok(CpuApplyResult {
                rollback: Vec::new(),
                managed_paths: HashSet::new(),
                fully_applied: true,
                own_write_seq_bumps: 0,
            });
        }

        let all_ids: HashSet<u32> = all_cpus.iter().map(|(id, _)| *id).collect();
        let desired_online: HashSet<u32> = if let Some(ref sel) = cpu.enabled_cores {
            if sel.is_empty() || !sel.contains(&0) {
                return Err((
                    "enabled_cores must be non-empty and include core 0".to_string(),
                    Vec::new(),
                ));
            }
            for id in sel {
                if !all_ids.contains(id) {
                    return Err((
                        format!("Requested CPU core {id} does not exist"),
                        Vec::new(),
                    ));
                }
            }
            sel.iter().copied().collect()
        } else if let Some(count) = cpu.online_cores {
            if count == 0 || (count as usize) > all_cpus.len() {
                return Err((
                    format!(
                        "online_cores ({count}) outside detected core count ({})",
                        all_cpus.len()
                    ),
                    Vec::new(),
                ));
            }
            all_cpus
                .iter()
                .take(count as usize)
                .map(|(id, _)| *id)
                .collect()
        } else {
            all_ids
        };

        self.capture_initial_cpu_defaults();
        let cpu_root = self.sys_root.join("sys/devices/system/cpu");
        let mut rollback: Vec<(PathBuf, String)> =
            Vec::with_capacity(all_cpus.len().saturating_mul(4));
        let mut managed_paths: HashSet<PathBuf> =
            HashSet::with_capacity(all_cpus.len().saturating_mul(4));
        let mut fully_applied = true;
        self.cpu_write_seq.fetch_add(1, Ordering::SeqCst);
        let res = (|| -> Result<(), String> {
            // 1. Bring desired cores online first so cpufreq nodes are accessible.
            for (id, dir) in &all_cpus {
                if *id > 0 && desired_online.contains(id) {
                    let online_path = dir.join("online");
                    if self.sysfs.exists(&online_path) {
                        managed_paths.insert(online_path.clone());
                    }
                    if self.sysfs.read(&online_path).is_ok_and(|v| v.trim() != "1") {
                        self.write_cpu_with_rollback_checked(
                            &online_path,
                            "1",
                            &mut rollback,
                            allow_during_shutdown_rollback,
                            tx_id,
                        )?;
                    }
                }
            }

            // 2. Apply turbo / boost / HWP flags (Intel + AMD).
            let no_turbo_path = cpu_root.join("intel_pstate/no_turbo");
            if self.sysfs.exists(&no_turbo_path) {
                managed_paths.insert(no_turbo_path.clone());
                self.write_cpu_with_rollback_checked(
                    &no_turbo_path,
                    if cpu.no_turbo { "1" } else { "0" },
                    &mut rollback,
                    allow_during_shutdown_rollback,
                    tx_id,
                )?;
            }
            let amd_boost_path = cpu_root.join("cpufreq/boost");
            if self.sysfs.exists(&amd_boost_path) {
                managed_paths.insert(amd_boost_path.clone());
                self.write_cpu_with_rollback_checked(
                    &amd_boost_path,
                    if cpu.no_turbo { "0" } else { "1" },
                    &mut rollback,
                    allow_during_shutdown_rollback,
                    tx_id,
                )?;
            }
            let hwp_path = cpu_root.join("intel_pstate/hwp_dynamic_boost");
            if self.sysfs.exists(&hwp_path) {
                managed_paths.insert(hwp_path.clone());
                self.write_cpu_with_rollback_checked(
                    &hwp_path,
                    if cpu.hwp_dynamic_boost { "1" } else { "0" },
                    &mut rollback,
                    allow_during_shutdown_rollback,
                    tx_id,
                )?;
            }

            // 3. Apply per-CPU governor, EPP (tolerating EBUSY), and ordered/reset scaling frequencies.
            for (id, dir) in &all_cpus {
                if !desired_online.contains(id) {
                    continue;
                }
                let (apply_gov, skipped_gov, apply_epp, skipped_epp) =
                    self.check_cpu_support_for_dir(dir, cpu);
                if skipped_gov || skipped_epp {
                    fully_applied = false;
                }
                let cpufreq = dir.join("cpufreq");
                let epp_path = cpufreq.join("energy_performance_preference");
                let pre_gov_epp = if apply_gov || apply_epp {
                    self.sysfs
                        .read(&epp_path)
                        .ok()
                        .map(|s| s.trim().to_string())
                } else {
                    None
                };
                // Record the pre-transaction EPP baseline *before* writing `scaling_governor`,
                // because switching to `"performance"` implicitly mutates EPP in the kernel.
                let resolved_pre_gov_epp = if apply_gov {
                    pre_gov_epp
                        .as_deref()
                        .map(|orig| self.record_in_flight_cpu_baseline(tx_id, &epp_path, orig))
                } else {
                    None
                };
                let mut gov_changed = false;
                if apply_gov {
                    let gov_path = cpufreq.join("scaling_governor");
                    managed_paths.insert(gov_path.clone());
                    let prev_rb_len = rollback.len();
                    self.write_cpu_with_rollback_checked(
                        &gov_path,
                        &cpu.governor,
                        &mut rollback,
                        allow_during_shutdown_rollback,
                        tx_id,
                    )?;
                    gov_changed = rollback.len() > prev_rb_len;
                }
                if apply_epp {
                    managed_paths.insert(epp_path.clone());
                    if self.rollback_aborted()
                        || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
                        || (!allow_during_shutdown_rollback && self.write_aborted_by_shutdown())
                    {
                        if gov_changed {
                            if let Some(orig_epp) = resolved_pre_gov_epp.or(pre_gov_epp) {
                                rollback.push((epp_path, orig_epp));
                            }
                        }
                        return Err("Shutdown or suspend in progress".to_string());
                    }
                    match self.sysfs.read(&epp_path) {
                        Ok(prev_epp) => {
                            if self.rollback_aborted()
                                || self
                                    .is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
                                || (!allow_during_shutdown_rollback
                                    && self.write_aborted_by_shutdown())
                            {
                                if gov_changed {
                                    if let Some(orig_epp) = resolved_pre_gov_epp.or(pre_gov_epp) {
                                        if orig_epp != prev_epp.trim() {
                                            rollback.push((epp_path, orig_epp));
                                        }
                                    }
                                }
                                return Err("Shutdown or suspend in progress".to_string());
                            }
                            let baseline_epp = if let Some(resolved) = resolved_pre_gov_epp {
                                resolved
                            } else {
                                let baseline_epp_raw =
                                    pre_gov_epp.as_deref().unwrap_or_else(|| prev_epp.trim());
                                self.record_in_flight_cpu_baseline(
                                    tx_id,
                                    &epp_path,
                                    baseline_epp_raw,
                                )
                            };
                            // Intentionally still issue the sysfs write even when `prev_epp`
                            // matches the target so write faults (e.g. EIO) trigger full profile
                            // transaction rollback; no-op rollback entries are suppressed below.
                            if let Err(err) = self
                                .sysfs
                                .write(&epp_path, &cpu.energy_performance_preference)
                            {
                                if is_ebusy_error(&err) {
                                    let is_perf_gov = self
                                        .sysfs
                                        .read(&cpufreq.join("scaling_governor"))
                                        .ok()
                                        .is_some_and(|g| g.trim() == "performance");
                                    if is_perf_gov {
                                        debug!(
                                            "EPP '{}' locked by performance governor on {}; skipping",
                                            cpu.energy_performance_preference,
                                            dir.display()
                                        );
                                        if gov_changed && baseline_epp != prev_epp.trim() {
                                            rollback.push((epp_path, baseline_epp.to_string()));
                                        }
                                    } else {
                                        warn!(
                                            "Ignoring EBUSY while writing EPP '{}' on {}; governor likely owns EPP",
                                            cpu.energy_performance_preference,
                                            dir.display()
                                        );
                                        if gov_changed && baseline_epp != prev_epp.trim() {
                                            rollback.push((epp_path, baseline_epp.to_string()));
                                        }
                                        fully_applied = false;
                                    }
                                } else {
                                    if gov_changed && baseline_epp != prev_epp.trim() {
                                        rollback.push((epp_path.clone(), baseline_epp.to_string()));
                                    }
                                    return Err(format!(
                                        "Failed writing {}: {err}",
                                        epp_path.display()
                                    ));
                                }
                            } else if baseline_epp != cpu.energy_performance_preference.trim() {
                                rollback.push((epp_path, baseline_epp.to_string()));
                            }
                        }
                        Err(e) => {
                            if gov_changed {
                                if let Some(orig_epp) = resolved_pre_gov_epp.or(pre_gov_epp) {
                                    rollback.push((epp_path.clone(), orig_epp));
                                }
                            }
                            return Err(format!(
                                "Failed reading baseline {}: {e}",
                                epp_path.display()
                            ));
                        }
                    }
                } else if gov_changed {
                    if let Some(orig_epp) = resolved_pre_gov_epp.or(pre_gov_epp) {
                        if self
                            .sysfs
                            .read(&epp_path)
                            .ok()
                            .is_some_and(|cur| cur.trim() != orig_epp)
                        {
                            rollback.push((epp_path, orig_epp));
                        }
                    }
                }

                // Frequency ordering & full reset to cpuinfo bounds when None (`ISSUE-07`).
                let hw_min = self.read_u32_sysfs(&cpufreq.join("cpuinfo_min_freq"));
                let hw_max = self.read_u32_sysfs(&cpufreq.join("cpuinfo_max_freq"));
                let min_path = cpufreq.join("scaling_min_freq");
                let max_path = cpufreq.join("scaling_max_freq");
                let (prev_min_raw, cur_min) = match self.sysfs.read(&min_path) {
                    Ok(raw) => {
                        let parsed = raw.trim().parse::<u32>().ok();
                        (Some(raw), parsed)
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
                    Err(e) => {
                        return Err(format!(
                            "Failed reading baseline {}: {e}",
                            min_path.display()
                        ));
                    }
                };
                let (prev_max_raw, cur_max) = match self.sysfs.read(&max_path) {
                    Ok(raw) => {
                        let parsed = raw.trim().parse::<u32>().ok();
                        (Some(raw), parsed)
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
                    Err(e) => {
                        return Err(format!(
                            "Failed reading baseline {}: {e}",
                            max_path.display()
                        ));
                    }
                };

                let clamp_hw = |val: u32| -> u32 {
                    let lo = hw_min.unwrap_or(val);
                    let hi = hw_max.unwrap_or(val).max(lo);
                    val.clamp(lo, hi)
                };

                let resolved_max = match cpu.max_freq_sentinel {
                    Some(-1) => {
                        let avail_mid = self
                            .sysfs
                            .read(&cpufreq.join("scaling_available_frequencies"))
                            .ok()
                            .and_then(|raw| {
                                let mut freqs: Vec<u32> = raw
                                    .split_whitespace()
                                    .filter_map(|s| s.parse::<u32>().ok())
                                    .collect();
                                freqs.sort_unstable();
                                freqs.dedup();
                                freqs.get(freqs.len() / 2).copied()
                            });
                        avail_mid
                            .or_else(|| match (hw_min, hw_max) {
                                (Some(lo), Some(hi)) => Some(lo.midpoint(hi)),
                                _ => hw_max,
                            })
                            .map(clamp_hw)
                    }
                    _ => cpu.max_freq_khz.map(clamp_hw).or(hw_max),
                };
                let mut target_max = resolved_max;
                let mut target_min = match cpu.min_freq_sentinel {
                    Some(-2) => target_max.or(hw_max).or(cur_max).map(clamp_hw),
                    _ => cpu.min_freq_khz.map(clamp_hw).or(hw_min),
                };
                if let (Some(lo), Some(hi)) = (target_min, target_max) {
                    if lo > hi {
                        target_min = Some(hi);
                    }
                } else if target_min.is_none() {
                    if let (Some(t_max), Some(c_min)) = (target_max, cur_min) {
                        if t_max < c_min {
                            target_min = Some(t_max);
                        }
                    }
                } else if target_max.is_none() {
                    if let (Some(t_min), Some(c_max)) = (target_min, cur_max) {
                        if t_min > c_max {
                            target_max = Some(t_min);
                        }
                    }
                }

                let min_first = match (target_min, target_max, cur_min, cur_max) {
                    (_, Some(t_max), Some(c_min), _) if t_max < c_min => true,
                    (Some(t_min), _, _, Some(c_max)) if t_min > c_max => false,
                    _ => false,
                };

                if prev_min_raw.is_some() && target_min.is_some() {
                    managed_paths.insert(min_path.clone());
                }
                if prev_max_raw.is_some() && target_max.is_some() {
                    managed_paths.insert(max_path.clone());
                }

                if min_first {
                    if let (Some(prev_raw), Some(v)) = (prev_min_raw.as_deref(), target_min) {
                        if cur_min != Some(v) {
                            self.write_cpu_with_known_prev_checked(
                                &min_path,
                                prev_raw.trim(),
                                &v.to_string(),
                                &mut rollback,
                                allow_during_shutdown_rollback,
                                tx_id,
                            )?;
                        }
                    }
                    if let (Some(prev_raw), Some(v)) = (prev_max_raw.as_deref(), target_max) {
                        if cur_max != Some(v) {
                            self.write_cpu_with_known_prev_checked(
                                &max_path,
                                prev_raw.trim(),
                                &v.to_string(),
                                &mut rollback,
                                allow_during_shutdown_rollback,
                                tx_id,
                            )?;
                        }
                    }
                } else {
                    if let (Some(prev_raw), Some(v)) = (prev_max_raw.as_deref(), target_max) {
                        if cur_max != Some(v) {
                            self.write_cpu_with_known_prev_checked(
                                &max_path,
                                prev_raw.trim(),
                                &v.to_string(),
                                &mut rollback,
                                allow_during_shutdown_rollback,
                                tx_id,
                            )?;
                        }
                    }
                    if let (Some(prev_raw), Some(v)) = (prev_min_raw.as_deref(), target_min) {
                        if cur_min != Some(v) {
                            self.write_cpu_with_known_prev_checked(
                                &min_path,
                                prev_raw.trim(),
                                &v.to_string(),
                                &mut rollback,
                                allow_during_shutdown_rollback,
                                tx_id,
                            )?;
                        }
                    }
                }
            }

            // 4. Offline non-selected cores (`id > 0`).
            for (id, dir) in &all_cpus {
                if *id > 0 && !desired_online.contains(id) {
                    let online_path = dir.join("online");
                    if self.sysfs.exists(&online_path) {
                        managed_paths.insert(online_path.clone());
                        self.write_cpu_with_rollback_checked(
                            &online_path,
                            "0",
                            &mut rollback,
                            allow_during_shutdown_rollback,
                            tx_id,
                        )?;
                    }
                }
            }

            Ok(())
        })();
        self.cpu_write_seq.fetch_add(1, Ordering::SeqCst);

        match res {
            Ok(()) => {
                if reset_reapply_attempts {
                    self.cpu_reapply_attempts.store(0, Ordering::SeqCst);
                }
                Ok(CpuApplyResult {
                    rollback,
                    managed_paths,
                    fully_applied,
                    own_write_seq_bumps: 2,
                })
            }
            Err(err) => {
                if !rollback_internally_on_err {
                    return Err((err, rollback));
                }
                if self.rollback_aborted() {
                    self.mark_rollback_dirty_if_live_abort_locked();
                    return Err((err, Vec::new()));
                }
                if !self.rollback_cpu_writes(rollback) {
                    if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                        return Err((err, Vec::new()));
                    }
                    if !self.rollback_aborted()
                        && !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
                    {
                        self.sync_active_profile_from_hw_readback();
                    }
                    self.mark_rollback_dirty_if_live_abort_locked();
                }
                Err((err, Vec::new()))
            }
        }
    }

    #[must_use]
    pub(super) fn write_sysfs_if_changed(&self, path: &Path, target: &str) -> bool {
        let aborted = || {
            self.shutdown_wait_expired.load(Ordering::SeqCst)
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
        };
        if aborted() {
            return false;
        }
        if self
            .sysfs
            .read(path)
            .is_ok_and(|cur| cur.trim() == target.trim())
        {
            return true;
        }
        if aborted() {
            return false;
        }
        if let Err(err) = self.sysfs.write(path, target) {
            warn!("Failed restoring CPU sysfs node {}: {err}", path.display());
            return false;
        }
        if aborted() {
            return false;
        }
        match self.sysfs.read(path) {
            Ok(cur) if cur.trim() == target.trim() => true,
            result => {
                warn!(
                    "Could not verify restored CPU sysfs node {}: {result:?}",
                    path.display()
                );
                false
            }
        }
    }

    #[must_use]
    fn write_sysfs_if_changed_allow_ebusy(&self, path: &Path, target: &str) -> bool {
        let aborted = || {
            self.shutdown_wait_expired.load(Ordering::SeqCst)
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
        };
        if aborted() {
            return false;
        }
        if self
            .sysfs
            .read(path)
            .is_ok_and(|cur| cur.trim() == target.trim())
        {
            return true;
        }
        if aborted() {
            return false;
        }
        if let Err(err) = self.sysfs.write(path, target) {
            if is_ebusy_error(&err)
                && !aborted()
                && path
                    .parent()
                    .and_then(|dir| self.sysfs.read(&dir.join("scaling_governor")).ok())
                    .is_some_and(|gov| gov.trim() == "performance")
            {
                warn!(
                    "Ignoring EBUSY while restoring CPU EPP node {} under performance governor; continuing",
                    path.display()
                );
                return true;
            }
            warn!("Failed restoring CPU sysfs node {}: {err}", path.display());
            return false;
        }
        if aborted() {
            return false;
        }
        match self.sysfs.read(path) {
            Ok(cur) if cur.trim() == target.trim() => true,
            result => {
                warn!(
                    "Could not verify restored CPU sysfs node {}: {result:?}",
                    path.display()
                );
                false
            }
        }
    }

    #[must_use]
    pub(super) fn apply_cpu_defaults_snapshot(&self, defaults: &CpuDefaultsSnapshot) -> bool {
        let aborted = || {
            self.shutdown_wait_expired.load(Ordering::SeqCst)
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
        };
        if aborted() {
            return false;
        }
        let mut all_ok = true;
        let cpu_root = self.sys_root.join("sys/devices/system/cpu");
        if let Some(ref nt) = defaults.no_turbo {
            if aborted() {
                return false;
            }
            if !self.write_sysfs_if_changed(&cpu_root.join("intel_pstate/no_turbo"), nt) {
                if aborted() {
                    return false;
                }
                all_ok = false;
            }
        }
        if let Some(ref boost) = defaults.amd_boost {
            if aborted() {
                return false;
            }
            if !self.write_sysfs_if_changed(&cpu_root.join("cpufreq/boost"), boost) {
                if aborted() {
                    return false;
                }
                all_ok = false;
            }
        }
        if let Some(ref hwp) = defaults.hwp_dynamic_boost {
            if aborted() {
                return false;
            }
            if !self.write_sysfs_if_changed(&cpu_root.join("intel_pstate/hwp_dynamic_boost"), hwp) {
                if aborted() {
                    return false;
                }
                all_ok = false;
            }
        }
        for (dir, snap) in &defaults.per_cpu {
            if aborted() {
                return false;
            }
            if snap.online.as_deref() == Some("1")
                && !self.write_sysfs_if_changed(&dir.join("online"), "1")
            {
                if aborted() {
                    return false;
                }
                all_ok = false;
            }
            let cpufreq = dir.join("cpufreq");
            if let Some(ref gov) = snap.governor {
                if aborted() {
                    return false;
                }
                if !self.write_sysfs_if_changed(&cpufreq.join("scaling_governor"), gov) {
                    if aborted() {
                        return false;
                    }
                    all_ok = false;
                }
            }
            if let Some(ref epp) = snap.epp {
                if aborted() {
                    return false;
                }
                if !self.write_sysfs_if_changed_allow_ebusy(
                    &cpufreq.join("energy_performance_preference"),
                    epp,
                ) {
                    if aborted() {
                        return false;
                    }
                    all_ok = false;
                }
            }
            if aborted() {
                return false;
            }
            let min_path = cpufreq.join("scaling_min_freq");
            let max_path = cpufreq.join("scaling_max_freq");
            let target_min = snap
                .min_freq_khz
                .as_deref()
                .and_then(|s| s.trim().parse::<u32>().ok());
            let target_max = snap
                .max_freq_khz
                .as_deref()
                .and_then(|s| s.trim().parse::<u32>().ok());
            let cur_min = self.read_u32_sysfs(&min_path);
            let cur_max = self.read_u32_sysfs(&max_path);
            let min_first = match (target_min, target_max, cur_min, cur_max) {
                (_, Some(t_max), Some(c_min), _) if t_max < c_min => true,
                (Some(t_min), _, _, Some(c_max)) if t_min > c_max => false,
                _ => false,
            };
            let min_matches = matches!((cur_min, target_min), (Some(c), Some(t)) if c == t);
            let max_matches = matches!((cur_max, target_max), (Some(c), Some(t)) if c == t);
            if min_first {
                if !min_matches {
                    if let Some(ref min_khz) = snap.min_freq_khz {
                        if !self.write_sysfs_if_changed(&min_path, min_khz) {
                            if aborted() {
                                return false;
                            }
                            all_ok = false;
                        }
                    }
                }
                if !max_matches {
                    if let Some(ref max_khz) = snap.max_freq_khz {
                        if !self.write_sysfs_if_changed(&max_path, max_khz) {
                            if aborted() {
                                return false;
                            }
                            all_ok = false;
                        }
                    }
                }
            } else {
                if !max_matches {
                    if let Some(ref max_khz) = snap.max_freq_khz {
                        if !self.write_sysfs_if_changed(&max_path, max_khz) {
                            if aborted() {
                                return false;
                            }
                            all_ok = false;
                        }
                    }
                }
                if !min_matches {
                    if let Some(ref min_khz) = snap.min_freq_khz {
                        if !self.write_sysfs_if_changed(&min_path, min_khz) {
                            if aborted() {
                                return false;
                            }
                            all_ok = false;
                        }
                    }
                }
            }
            if snap.online.as_deref() == Some("0")
                && !self.write_sysfs_if_changed(&dir.join("online"), "0")
            {
                if aborted() {
                    return false;
                }
                all_ok = false;
            }
        }
        all_ok
    }

    #[must_use]
    pub(super) fn restore_cpu_defaults(&self) -> bool {
        if self.shutdown_wait_expired.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
        {
            return false;
        }
        let Some(defaults) = self.lock_mutex(&self.initial_cpu_defaults).clone() else {
            return true;
        };
        if !self.apply_cpu_defaults_snapshot(&defaults) {
            return false;
        }
        *self.lock_mutex(&self.initial_cpu_defaults) = None;
        true
    }

    pub(crate) fn take_unrestored_cpu_defaults(&self) -> Option<CpuDefaultsSnapshot> {
        self.lock_mutex(&self.initial_cpu_defaults).take()
    }

    pub(crate) fn store_inherited_cpu_defaults(&self, defaults: &Option<CpuDefaultsSnapshot>) {
        let Some(snapshot) = defaults.as_ref() else {
            return;
        };
        let mut slot = self.lock_mutex(&self.initial_cpu_defaults);
        if slot.is_none() {
            *slot = Some(snapshot.clone());
        }
    }

    pub(crate) fn seed_inherited_cpu_defaults(&self, defaults: Option<CpuDefaultsSnapshot>) {
        let Some(snapshot) = defaults else {
            return;
        };
        {
            let mut slot = self.lock_mutex(&self.initial_cpu_defaults);
            if slot.is_none() {
                *slot = Some(snapshot.clone());
            }
        }
        if !ucc_config::is_read_only_preview()
            && !self.shutting_down.load(Ordering::SeqCst)
            && !self.shutdown_wait_expired.load(Ordering::SeqCst)
            && !self.cooler_suspending.load(Ordering::SeqCst)
        {
            let _ = self.apply_cpu_defaults_snapshot(&snapshot);
        }
    }

    /// Periodic 10s CPU drift validator & re-applier bounded by `MAX_REAPPLY_ATTEMPTS` (`ISSUE-07`).
    pub fn validate_and_reapply_cpu_once(&self) {
        if self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
            || self.is_vendor_unsupported()
            || ucc_config::is_read_only_preview()
            || !self.hardware_activated.load(Ordering::SeqCst)
        {
            return;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return;
        };
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return;
        }
        let enabled = self
            .read_rw(&self.settings)
            .cpu_settings_enabled
            .unwrap_or(true);
        if !enabled {
            return;
        }
        if self.cpu_reapply_attempts.load(Ordering::SeqCst) >= MAX_REAPPLY_ATTEMPTS
            || self.in_flight_profile_txs.load(Ordering::SeqCst) > 0
        {
            return;
        }
        let start_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
        let mut overlaid = self.read_rw(&self.active_profile).clone();
        let mode_name = self
            .current_decision_state_for(self.detect_physical_power_source())
            .effective
            .mode_name();
        self.power_devices.overlay_cpu(&mut overlaid, mode_name);
        let cpu = &overlaid.cpu;
        if cpu.governor.is_empty()
            && cpu.min_freq_khz.is_none()
            && cpu.max_freq_khz.is_none()
            && cpu.min_freq_sentinel.is_none()
            && cpu.max_freq_sentinel.is_none()
        {
            return;
        }

        let cpu_root = self.sys_root.join("sys/devices/system/cpu");
        let mut online_ids: Vec<u32> = Vec::new();
        let _ = self
            .sysfs
            .read_with_str(&cpu_root.join("online"), &mut |raw| {
                online_ids = parse_cpu_range_list(raw);
            });
        let fallback_dirs: Vec<PathBuf> = if online_ids.is_empty() {
            self.discover_all_cpu_dirs()
                .into_iter()
                .filter(|(_, dir)| {
                    let mut is_online = true;
                    let _ = self.sysfs.read_with_str(&dir.join("online"), &mut |v| {
                        is_online = v.trim() == "1";
                    });
                    is_online
                })
                .map(|(_, dir)| dir)
                .collect()
        } else {
            Vec::new()
        };
        let mut drifted = false;
        let mut path_buf = PathBuf::new();
        let mut cpu_name = String::with_capacity(16);
        let core_count = if !online_ids.is_empty() {
            online_ids.len()
        } else {
            fallback_dirs.len()
        };
        for idx in 0..core_count {
            path_buf.clear();
            if !online_ids.is_empty() {
                use std::fmt::Write as _;
                cpu_name.clear();
                let _ = write!(&mut cpu_name, "cpu{}", online_ids[idx]);
                path_buf.push(&cpu_root);
                path_buf.push(&cpu_name);
            } else {
                path_buf.push(&fallback_dirs[idx]);
            }
            path_buf.push("cpufreq");
            if !cpu.governor.is_empty() {
                path_buf.push("scaling_governor");
                let mut gov_matches = true;
                let read_ok = self
                    .sysfs
                    .read_with_str(&path_buf, &mut |cur_gov| {
                        gov_matches = cur_gov.trim() == cpu.governor;
                    })
                    .is_ok();
                if read_ok && !gov_matches {
                    path_buf.pop();
                    path_buf.push("scaling_available_governors");
                    let mut gov_supported = true;
                    let _ = self.sysfs.read_with_str(&path_buf, &mut |raw| {
                        gov_supported = raw.split_whitespace().any(|g| g == cpu.governor);
                    });
                    if gov_supported {
                        drifted = true;
                        break;
                    }
                }
                path_buf.pop();
            }
            let has_min = cpu.min_freq_khz.is_some() || cpu.min_freq_sentinel.is_some();
            let has_max = cpu.max_freq_khz.is_some() || cpu.max_freq_sentinel.is_some();
            if has_min || has_max {
                let cur_min = if has_min {
                    path_buf.push("scaling_min_freq");
                    let v = self.read_u32_sysfs(&path_buf);
                    path_buf.pop();
                    v
                } else {
                    None
                };
                let cur_max = if has_max {
                    path_buf.push("scaling_max_freq");
                    let v = self.read_u32_sysfs(&path_buf);
                    path_buf.pop();
                    v
                } else {
                    None
                };
                let min_matches_raw = match (cpu.min_freq_khz, cpu.min_freq_sentinel, cur_min) {
                    (Some(req), None, Some(cur)) => cur == req,
                    (None, None, _) => true,
                    _ => false,
                };
                let max_matches_raw = match (cpu.max_freq_khz, cpu.max_freq_sentinel, cur_max) {
                    (Some(req), None, Some(cur)) => cur == req,
                    (None, None, _) => true,
                    _ => false,
                };
                if !min_matches_raw || !max_matches_raw {
                    path_buf.push("cpuinfo_min_freq");
                    let hw_min = self.read_u32_sysfs(&path_buf);
                    path_buf.pop();
                    path_buf.push("cpuinfo_max_freq");
                    let hw_max = self.read_u32_sysfs(&path_buf);
                    path_buf.pop();
                    let clamp_hw = |val: u32| -> u32 {
                        let lo = hw_min.unwrap_or(val);
                        let hi = hw_max.unwrap_or(val).max(lo);
                        val.clamp(lo, hi)
                    };
                    let expected_max = match cpu.max_freq_sentinel {
                        Some(-1) => {
                            path_buf.push("scaling_available_frequencies");
                            let avail_mid = self.sysfs.read(&path_buf).ok().and_then(|raw| {
                                let mut freqs: Vec<u32> = raw
                                    .split_whitespace()
                                    .filter_map(|s| s.parse::<u32>().ok())
                                    .collect();
                                freqs.sort_unstable();
                                freqs.dedup();
                                freqs.get(freqs.len() / 2).copied()
                            });
                            path_buf.pop();
                            avail_mid
                                .or_else(|| match (hw_min, hw_max) {
                                    (Some(lo), Some(hi)) => Some(lo.midpoint(hi)),
                                    _ => hw_max,
                                })
                                .map(clamp_hw)
                        }
                        _ => cpu.max_freq_khz.map(clamp_hw).or(hw_max),
                    };
                    let mut expected_min = match cpu.min_freq_sentinel {
                        Some(-2) => expected_max.or(hw_max).or(cur_max).map(clamp_hw),
                        _ => cpu.min_freq_khz.map(clamp_hw).or(hw_min),
                    };
                    if let (Some(lo), Some(hi)) = (expected_min, expected_max) {
                        if lo > hi {
                            expected_min = Some(hi);
                        }
                    }
                    if let (Some(min_khz), Some(cur)) = (expected_min, cur_min) {
                        if cur != min_khz {
                            drifted = true;
                            break;
                        }
                    }
                    if let (Some(max_khz), Some(cur)) = (expected_max, cur_max) {
                        if cur != max_khz {
                            drifted = true;
                            break;
                        }
                    }
                }
            }
        }

        if drifted {
            let _ = self.run_arbited_write(
                ucc_daemon_core::HardwareDomain::SysfsCpu,
                ucc_daemon_core::ArbiterPriority::P4Telemetry,
                || {
                    let _guard = self.lock_mutex(&self.hw_reconcile_lock);
                    if self.write_aborted_by_shutdown()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                        || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
                        || !self.allows_runtime_mutation()
                        || self.is_tx_journal_blocked()
                        || self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch
                        || self.in_flight_profile_txs.load(Ordering::SeqCst) > 0
                    {
                        return;
                    }
                    let attempt = self
                        .cpu_reapply_attempts
                        .fetch_add(1, Ordering::SeqCst)
                        .wrapping_add(1);
                    if attempt <= MAX_REAPPLY_ATTEMPTS {
                        let active = self.read_rw(&self.active_profile).clone();
                        let _ = self.apply_cpu_settings_inner(&active, false, true, false, None);
                    }
                    drop(_guard);
                    self.flush_pending_facade_partial_degraded();
                },
            );
        }
    }
}
