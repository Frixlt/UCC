// SPDX-License-Identifier: GPL-3.0-or-later

//! Profile transaction engine, rollback, power reconciliation, and custom profile CRUD (`ISSUE-01`, `ISSUE-08`, `ISSUE-13`, `ISSUE-24`, `ISSUE-34`, `ISSUE-35`).

use super::{
    unix_ms, ApplyOutcome, CommittedProfileRecord, DbusSignalEvent, InFlightTxGuard,
    LiveUccdBackend,
};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::{debug, warn};
use ucc_config::{
    default_high_performance_profile, default_max_energy_save_profile, default_office_profile,
    default_quiet_profile,
};
use ucc_core::{ProfileState, UccProfile};
use ucc_hardware::{DeviceVendor, PlatformBackend, PlatformCapabilities, PlatformError, Sysfs};
use ucc_lighting::LightbarPowerMode;

const MAX_CUSTOM_PROFILES: usize = 64;
const MAX_PROFILE_JSON_BYTES: usize = 1024 * 1024;
const RECONCILE_FAIL_BASE_BACKOFF_MS: u64 = 1_000;
const RECONCILE_FAIL_MAX_BACKOFF_MS: u64 = 30_000;

pub(super) struct ReconcileFailureBackoff {
    consecutive_failures: u32,
    next_retry_at: Instant,
    state_key: String,
    effective_mode: ProfileState,
    commit_epoch: u64,
    failed_profile: UccProfile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TempProfileOp {
    Keep,
    Clear,
    Set(String),
}

/// Unified transactional undo log covering all hardware writes in `apply_profile_txn`.
#[derive(Default)]
pub(super) struct TxUndo {
    pub(super) cpu_rollback: Vec<(std::path::PathBuf, String)>,
    pub(super) hw_odm_prev: Option<i32>,
    pub(super) wrote_odm: bool,
    pub(super) prev_tdps: Vec<Option<i32>>,
    pub(super) tdps_written: usize,
    pub(super) prev_tcc_offset: Option<u8>,
    pub(super) wrote_tcc: bool,
    pub(super) prev_brightness: Option<i32>,
    pub(super) wrote_brightness: bool,
    pub(super) prev_webcam: Option<bool>,
    pub(super) wrote_webcam: bool,
    pub(super) charging_rb: Option<super::display_gpu::ChargingRollback>,
    pub(super) prev_ctgp: Option<i32>,
    pub(super) wrote_ctgp: bool,
    pub(super) pre_ctgp_commit_seq: u64,
    pub(super) prev_dynamic_boost_w: Option<u8>,
    pub(super) wrote_dynamic_boost: bool,
    pub(super) prev_kb: Option<super::lighting_power::KeyboardRollbackSnapshot>,
    pub(super) wrote_kb: bool,
    pub(super) pre_kb_direct_commit_seq: u64,
}

pub(super) fn is_builtin_profile_id(id: &str) -> bool {
    static BUILTIN_IDS: std::sync::OnceLock<[String; 4]> = std::sync::OnceLock::new();
    let ids = BUILTIN_IDS.get_or_init(|| {
        [
            default_quiet_profile().id,
            default_office_profile().id,
            default_high_performance_profile().id,
            default_max_energy_save_profile().id,
        ]
    });
    ids.iter().any(|builtin| builtin == id)
}

fn policy_json_matches_meta(
    prev_json: &str,
    real_power_source: &str,
    revision: u64,
    wc_connected: bool,
) -> bool {
    let wc_suffix = if wc_connected {
        ",\"water_cooler_connected\":true}"
    } else {
        ",\"water_cooler_connected\":false}"
    };
    let Some(before_wc) = prev_json.strip_suffix(wc_suffix) else {
        return false;
    };
    let Some((prefix, rev_str)) = before_wc.rsplit_once(",\"revision\":") else {
        return false;
    };
    if rev_str.parse::<u64>().ok() != Some(revision) {
        return false;
    }
    let Some(before_apps) = prefix.split(",\"registered_apps\":").next() else {
        return false;
    };
    before_apps
        .rsplit_once(",\"real_power_source\":\"")
        .and_then(|(_, rest)| rest.strip_suffix('"'))
        == Some(real_power_source)
}

pub(super) fn is_builtin_profile_name(name: &str) -> bool {
    let trimmed = name.trim();
    ["Max Energy Save", "Quiet", "Office", "High Performance"]
        .iter()
        .any(|builtin| builtin.eq_ignore_ascii_case(trimmed))
}

pub(super) fn fallback_odm_profile_code(vendor: DeviceVendor, name: &str) -> Option<i32> {
    let lower = name.trim().to_ascii_lowercase();
    match vendor {
        DeviceVendor::Clevo => match lower.as_str() {
            "quiet" | "silent" => Some(0),
            "power_saving" | "powersave" => Some(1),
            "performance" | "balanced" => Some(2),
            "entertainment" | "overboost" => Some(3),
            _ => lower.parse::<i32>().ok().filter(|v| (0..=3).contains(v)),
        },
        DeviceVendor::Uniwill => match lower.as_str() {
            "power_save" | "powersave" | "quiet" => Some(1),
            "balanced" | "enthusiast" | "office" => Some(2),
            "overboost" | "performance" | "high_performance" | "custom" | "turbo" => Some(3),
            _ => lower.parse::<i32>().ok().filter(|v| (1..=3).contains(v)),
        },
        DeviceVendor::Unsupported => None,
    }
}

impl LiveUccdBackend {
    /// Resolves ODM profile name -> integer EC code, clamping 2-profile Uniwill laptops (< 2) (`ISSUE-35`, `t_daemon_18`).
    pub(super) fn resolve_odm_profile_code(&self, name: &str) -> Option<i32> {
        let code = fallback_odm_profile_code(self.capabilities.device.vendor, name)?;
        if self.capabilities.device.vendor == DeviceVendor::Uniwill
            && self.capabilities.perf_profiles_available == 2
        {
            return Some(code.min(1));
        }
        Some(code)
    }

    pub(super) fn odm_profile_name_for_code(
        capabilities: &PlatformCapabilities,
        code: i32,
    ) -> Option<String> {
        let names = match capabilities.device.vendor {
            DeviceVendor::Clevo if capabilities.perf_profiles_available > 0 => vec![
                "quiet".to_string(),
                "power_saving".to_string(),
                "performance".to_string(),
                "entertainment".to_string(),
            ],
            DeviceVendor::Uniwill if capabilities.perf_profiles_available >= 2 => {
                let mut v = vec!["power_save".to_string(), "enthusiast".to_string()];
                if capabilities.perf_profiles_available >= 3 {
                    v.push("overboost".to_string());
                }
                v
            }
            _ => Vec::new(),
        };
        names
            .into_iter()
            .find(|n| fallback_odm_profile_code(capabilities.device.vendor, n) == Some(code))
    }

    pub(super) fn populate_profile_from_hw_readback(
        profile: &mut UccProfile,
        platform: &dyn PlatformBackend,
        sysfs: &dyn Sysfs,
        sys_root: &Path,
        capabilities: &PlatformCapabilities,
        preserve_empty_tdps: bool,
    ) {
        if platform.is_available() && capabilities.tdp_channels > 0 {
            if !preserve_empty_tdps || !profile.odm_power_limits.is_empty() {
                let target_len = if preserve_empty_tdps {
                    profile
                        .odm_power_limits
                        .len()
                        .min(capabilities.tdp_channels)
                } else {
                    capabilities.tdp_channels
                };
                let mut read_tdps = Vec::with_capacity(target_len);
                let mut all_ok = true;
                for idx in 0..target_len {
                    match platform.read_tdp(idx) {
                        Ok(w) => match u32::try_from(w) {
                            Ok(u) => read_tdps.push(u),
                            Err(_) => {
                                all_ok = false;
                                break;
                            }
                        },
                        Err(_) => {
                            all_ok = false;
                            break;
                        }
                    }
                }
                if all_ok || !read_tdps.is_empty() {
                    profile.odm_power_limits = read_tdps;
                } else if preserve_empty_tdps {
                    profile.odm_power_limits.clear();
                }
            }
            if let Ok(code) = platform.read_perf_profile() {
                if let Some(name) = Self::odm_profile_name_for_code(capabilities, code) {
                    profile.odm_profile_name = Some(name);
                }
            }
        }
        let cpu_root = sys_root.join("sys/devices/system/cpu");
        if let Ok(nt) = sysfs.read(&cpu_root.join("intel_pstate/no_turbo")) {
            profile.cpu.no_turbo = nt.trim() == "1";
        } else if let Ok(boost) = sysfs.read(&cpu_root.join("cpufreq/boost")) {
            profile.cpu.no_turbo = boost.trim() == "0";
        }
        if let Ok(hwp) = sysfs.read(&cpu_root.join("intel_pstate/hwp_dynamic_boost")) {
            profile.cpu.hwp_dynamic_boost = hwp.trim() == "1";
        }
        if let Some((_, first_cpu)) = Self::discover_all_cpu_dirs_for(sysfs, sys_root)
            .into_iter()
            .next()
        {
            let cpufreq = first_cpu.join("cpufreq");
            if let Ok(gov) = sysfs.read(&cpufreq.join("scaling_governor")) {
                let g = gov.trim();
                if !g.is_empty() {
                    profile.cpu.governor = g.to_string();
                }
            }
            if let Ok(epp) = sysfs.read(&cpufreq.join("energy_performance_preference")) {
                let e = epp.trim();
                if !e.is_empty() {
                    profile.cpu.energy_performance_preference = e.to_string();
                }
            }
        }
    }

    pub(super) fn build_unapplied_hardware_profile(
        platform: &dyn PlatformBackend,
        sysfs: &dyn Sysfs,
        sys_root: &Path,
        capabilities: &PlatformCapabilities,
    ) -> UccProfile {
        let mut profile = UccProfile::new("unapplied", "Hardware Baseline (Unapplied)");
        profile.description =
            "Confirmed hardware readback (configured profile not yet applied)".to_string();
        Self::populate_profile_from_hw_readback(
            &mut profile,
            platform,
            sysfs,
            sys_root,
            capabilities,
            false,
        );
        profile
    }

    pub(super) fn record_in_flight_tdp_baseline(&self, tx_id: u64, idx: usize, prev_w: i32) {
        let mut guard = self.lock_mutex(&self.in_flight_tdp_baselines);
        if !guard.iter().any(|(id, ch, _)| *id == tx_id && *ch == idx) {
            let effective = guard
                .iter()
                .filter(|(_, ch, _)| *ch == idx)
                .min_by_key(|(id, _, _)| *id)
                .map(|(_, _, w)| *w)
                .unwrap_or(prev_w);
            guard.push((tx_id, idx, effective));
        }
        self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_in_flight_odm_baseline(&self, tx_id: u64, prev_code: i32) {
        let mut guard = self.lock_mutex(&self.in_flight_odm_baselines);
        if !guard.iter().any(|(id, _)| *id == tx_id) {
            let effective = guard
                .iter()
                .min_by_key(|(id, _)| *id)
                .map(|(_, v)| *v)
                .unwrap_or(prev_code);
            guard.push((tx_id, effective));
        }
        self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    fn read_pre_tx_odm_baseline(&self, tx_id: u64) -> Result<Option<i32>, PlatformError> {
        for _ in 0..4 {
            let seq_before = self.odm_write_seq.load(Ordering::SeqCst);
            if let Some(code) = self.lookup_other_in_flight_odm(tx_id) {
                return Ok(Some(code));
            }
            let live = match self.platform.read_perf_profile() {
                Ok(cur) => Ok(Some(cur)),
                Err(PlatformError::Unavailable) => Ok(None),
                Err(err) => Err(err),
            };
            if let Some(code) = self.lookup_other_in_flight_odm(tx_id) {
                return Ok(Some(code));
            }
            if self.odm_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        if let Some(code) = self.lookup_other_in_flight_odm(tx_id) {
            return Ok(Some(code));
        }
        match self.platform.read_perf_profile() {
            Ok(cur) => Ok(Some(cur)),
            Err(PlatformError::Unavailable) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn read_pre_tx_tdp_baseline(&self, tx_id: u64, idx: usize) -> Result<i32, PlatformError> {
        for _ in 0..4 {
            let seq_before = self.tdp_write_seq.load(Ordering::SeqCst);
            if let Some(w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
                return Ok(w);
            }
            let live = self.platform.read_tdp(idx);
            if let Some(w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
                return Ok(w);
            }
            if self.tdp_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        if let Some(w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
            return Ok(w);
        }
        self.platform.read_tdp(idx)
    }

    pub(super) fn lookup_other_in_flight_tdp(&self, tx_id: u64, idx: usize) -> Option<i32> {
        let guard = self.lock_mutex(&self.in_flight_tdp_baselines);
        guard
            .iter()
            .filter(|(id, ch, _)| *id != tx_id && *ch == idx)
            .min_by_key(|(id, _, _)| *id)
            .map(|(_, _, w)| *w)
    }

    pub(super) fn snapshot_unmanaged_tdp_baseline(&self, tx_id: u64, idx: usize) -> Option<i32> {
        for _ in 0..4 {
            let seq_before = self.tdp_write_seq.load(Ordering::SeqCst);
            if let Some(w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
                return Some(w);
            }
            let live = self.platform.read_tdp(idx).ok();
            if let Some(w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
                return Some(w);
            }
            if self.tdp_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_tdp(tx_id, idx)
            .or_else(|| self.platform.read_tdp(idx).ok())
    }

    pub(super) fn lookup_other_in_flight_odm(&self, tx_id: u64) -> Option<i32> {
        let guard = self.lock_mutex(&self.in_flight_odm_baselines);
        guard
            .iter()
            .filter(|(id, _)| *id != tx_id)
            .min_by_key(|(id, _)| *id)
            .map(|(_, c)| *c)
    }

    pub(super) fn snapshot_unmanaged_odm_baseline(&self, tx_id: u64) -> Option<i32> {
        for _ in 0..4 {
            let seq_before = self.odm_write_seq.load(Ordering::SeqCst);
            if let Some(code) = self.lookup_other_in_flight_odm(tx_id) {
                return Some(code);
            }
            let live = self.platform.read_perf_profile().ok();
            if let Some(code) = self.lookup_other_in_flight_odm(tx_id) {
                return Some(code);
            }
            if self.odm_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_odm(tx_id)
            .or_else(|| self.platform.read_perf_profile().ok())
    }

    pub(super) fn record_in_flight_ctgp_baseline(
        &self,
        tx_id: u64,
        prev_offset: i32,
        expected_commit_seq: u64,
    ) -> bool {
        let mut guard = self.lock_mutex(&self.in_flight_ctgp_baselines);
        if self.ctgp_commit_seq.load(Ordering::SeqCst) != expected_commit_seq {
            return false;
        }
        if let Some((_, existing)) = guard.iter_mut().find(|(id, _)| *id == tx_id) {
            *existing = prev_offset;
        } else {
            guard.push((tx_id, prev_offset));
        }
        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
        true
    }

    pub(super) fn lookup_other_in_flight_ctgp(&self, tx_id: u64) -> Option<i32> {
        let guard = self.lock_mutex(&self.in_flight_ctgp_baselines);
        guard
            .iter()
            .filter(|(id, _)| *id != tx_id)
            .min_by_key(|(id, _)| *id)
            .map(|(_, offset)| *offset)
    }

    pub(super) fn snapshot_unmanaged_ctgp_baseline(&self, tx_id: u64) -> Option<i32> {
        for _ in 0..4 {
            let seq_before = self.ctgp_write_seq.load(Ordering::SeqCst);
            if let Some(offset) = self.lookup_other_in_flight_ctgp(tx_id) {
                return Some(offset);
            }
            let live = self.read_ctgp_baseline();
            if let Some(offset) = self.lookup_other_in_flight_ctgp(tx_id) {
                return Some(offset);
            }
            if self.ctgp_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_ctgp(tx_id)
            .or_else(|| self.read_ctgp_baseline())
    }

    pub(super) fn record_in_flight_kb_baseline(
        &self,
        tx_id: u64,
        prev_kb: &super::lighting_power::KeyboardRollbackSnapshot,
    ) {
        let mut guard = self.lock_mutex(&self.in_flight_kb_baselines);
        if let Some((_, existing)) = guard.iter_mut().find(|(id, _)| *id == tx_id) {
            *existing = prev_kb.clone();
        } else {
            guard.push((tx_id, prev_kb.clone()));
        }
        self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn lookup_other_in_flight_kb(
        &self,
        tx_id: u64,
    ) -> Option<super::lighting_power::KeyboardRollbackSnapshot> {
        let guard = self.lock_mutex(&self.in_flight_kb_baselines);
        guard
            .iter()
            .filter(|(id, _)| *id != tx_id)
            .min_by_key(|(id, _)| *id)
            .map(|(_, snap)| snap.clone())
    }

    pub(super) fn snapshot_unmanaged_kb_baseline(
        &self,
        tx_id: u64,
    ) -> Option<super::lighting_power::KeyboardRollbackSnapshot> {
        for _ in 0..4 {
            let seq_before = self.kb_write_seq.load(Ordering::SeqCst);
            if let Some(snap) = self.lookup_other_in_flight_kb(tx_id) {
                return Some(snap);
            }
            let live = self.snapshot_keyboard_rollback();
            if let Some(snap) = self.lookup_other_in_flight_kb(tx_id) {
                return Some(snap);
            }
            if self.kb_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_kb(tx_id)
            .or_else(|| self.snapshot_keyboard_rollback())
    }

    pub(super) fn sync_active_profile_from_hw_readback(&self) {
        let mut active = self.read_rw(&self.active_profile).clone();
        Self::populate_profile_from_hw_readback(
            &mut active,
            self.platform.as_ref(),
            self.sysfs.as_ref(),
            &self.sys_root,
            &self.capabilities,
            true,
        );
        *self.write_rw(&self.active_profile) = active;
    }

    pub(super) fn write_tdp_verified(&self, idx: usize, target_w: i32) -> bool {
        self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
        let res = self.platform.set_tdp(idx, target_w);
        self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
        res.is_ok() && matches!(self.platform.read_tdp(idx), Ok(actual) if actual == target_w)
    }

    pub(super) fn apply_fan_and_device_state_locked(
        &self,
        profile: &UccProfile,
        apply_display_webcam: bool,
    ) -> bool {
        let mut device_ok = true;
        if apply_display_webcam {
            if profile.display.use_brightness
                && self.discover_backlight_device().is_some()
                && !self.set_display_brightness_internal(profile.display.brightness)
            {
                device_ok = false;
            }
            if self.write_aborted_by_shutdown() {
                return false;
            }
            if profile.webcam.use_status
                && self.webcam_sw_available_impl()
                && !self.set_webcam_internal(profile.webcam.status)
            {
                device_ok = false;
            }
        }

        if self.write_aborted_by_shutdown() {
            return false;
        }

        let fan_enabled = self
            .read_rw(&self.settings)
            .fan_control_enabled
            .unwrap_or(profile.fan.use_control)
            && profile.fan.use_control;
        {
            let mut temp_curves = self.lock_mutex(&self.temporary_fan_curves);
            let mut temp_saved = self.lock_mutex(&self.temporary_saved_fan_profile_id);
            let mut fc = self.lock_mutex(&self.fan_controller);
            if self.write_aborted_by_shutdown() {
                return false;
            }
            self.fan_control_enabled
                .store(fan_enabled, Ordering::SeqCst);
            *temp_curves = None;
            *temp_saved = None;
            fc.clear_temporary_curves();
            fc.set_same_speed(profile.fan.same_speed);
            fc.set_profile(self.fan_profile_from_ucc_profile(profile));
            if !fan_enabled {
                if let Err(e) = fc.restore_auto(self.platform.as_ref()) {
                    warn!("Failed restoring auto fan control for non-controlled profile: {e}");
                }
            }
        }

        if self.write_aborted_by_shutdown() {
            return false;
        }

        // Preserve explicit user disablement and runtime enablement across profile reconciles.
        if profile.fan.enable_water_cooler
            && self.water_cooler_available.load(Ordering::SeqCst)
            && !self.water_cooler_user_disabled.load(Ordering::SeqCst)
        {
            self.water_cooler_enabled.store(true, Ordering::SeqCst);
        }
        {
            let mut cooler = self.lock_mutex(&self.cooler_controller);
            if self.write_aborted_by_shutdown() {
                return false;
            }
            cooler.apply_manual_profile_targets(
                profile.fan.manual_fan_speed,
                profile.fan.manual_pump_voltage,
            );
            cooler.set_mode(if profile.fan.auto_control_wc {
                ucc_hardware::CoolerMode::Auto
            } else {
                ucc_hardware::CoolerMode::Manual
            });
            self.apply_active_cooler_targets_locked(&mut cooler, profile);
        }
        device_ok
    }

    /// Reads current NVIDIA Dynamic Boost wattage via platform backend when supported.
    pub(super) fn read_platform_dynamic_boost(&self) -> Result<u8, PlatformError> {
        let watts = self.platform.read_dynamic_boost_watts()?;
        u8::try_from(watts).map_err(|_| {
            PlatformError::InvalidArgument("NVIDIA Dynamic Boost wattage out of range")
        })
    }

    fn record_in_flight_tcc_baseline(&self, tx_id: u64, baseline: u8) {
        let mut inflight = self.lock_mutex(&self.in_flight_tcc_baselines);
        if !inflight.iter().any(|(id, _)| *id == tx_id) {
            let effective = inflight.first().map(|(_, v)| *v).unwrap_or(baseline);
            inflight.push((tx_id, effective));
        }
        self.tcc_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    fn lookup_other_in_flight_tcc(&self, tx_id: u64) -> Option<u8> {
        self.lock_mutex(&self.in_flight_tcc_baselines)
            .iter()
            .find(|(id, _)| *id != tx_id)
            .map(|(_, v)| *v)
    }

    fn snapshot_unmanaged_tcc_baseline(&self, tx_id: u64) -> Option<u8> {
        for _ in 0..4 {
            let seq_before = self.tcc_write_seq.load(Ordering::SeqCst);
            if let Some(v) = self.lookup_other_in_flight_tcc(tx_id) {
                return Some(v);
            }
            let live = self.platform.read_tcc_offset().ok();
            if let Some(v) = self.lookup_other_in_flight_tcc(tx_id) {
                return Some(v);
            }
            if self.tcc_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_tcc(tx_id)
            .or_else(|| self.platform.read_tcc_offset().ok())
    }

    fn record_in_flight_brightness_baseline(&self, tx_id: u64, baseline: i32) {
        let mut inflight = self.lock_mutex(&self.in_flight_brightness_baselines);
        if !inflight.iter().any(|(id, _)| *id == tx_id) {
            let effective = inflight.first().map(|(_, v)| *v).unwrap_or(baseline);
            inflight.push((tx_id, effective));
        }
        self.brightness_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    fn lookup_other_in_flight_brightness(&self, tx_id: u64) -> Option<i32> {
        self.lock_mutex(&self.in_flight_brightness_baselines)
            .iter()
            .find(|(id, _)| *id != tx_id)
            .map(|(_, v)| *v)
    }

    fn snapshot_unmanaged_brightness_baseline(&self, tx_id: u64) -> Option<i32> {
        for _ in 0..4 {
            let seq_before = self.brightness_write_seq.load(Ordering::SeqCst);
            if let Some(v) = self.lookup_other_in_flight_brightness(tx_id) {
                return Some(v);
            }
            let live = self
                .discover_backlight_device()
                .map(|_| self.get_display_brightness_impl())
                .filter(|&b| b >= 0);
            if let Some(v) = self.lookup_other_in_flight_brightness(tx_id) {
                return Some(v);
            }
            if self.brightness_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_brightness(tx_id).or_else(|| {
            self.discover_backlight_device()
                .map(|_| self.get_display_brightness_impl())
                .filter(|&b| b >= 0)
        })
    }

    fn record_in_flight_webcam_baseline(&self, tx_id: u64, baseline: bool) {
        let mut inflight = self.lock_mutex(&self.in_flight_webcam_baselines);
        if !inflight.iter().any(|(id, _)| *id == tx_id) {
            let effective = inflight.first().map(|(_, v)| *v).unwrap_or(baseline);
            inflight.push((tx_id, effective));
        }
        self.webcam_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    fn lookup_other_in_flight_webcam(&self, tx_id: u64) -> Option<bool> {
        self.lock_mutex(&self.in_flight_webcam_baselines)
            .iter()
            .find(|(id, _)| *id != tx_id)
            .map(|(_, v)| *v)
    }

    fn snapshot_unmanaged_webcam_baseline(&self, tx_id: u64) -> Option<bool> {
        for _ in 0..4 {
            let seq_before = self.webcam_write_seq.load(Ordering::SeqCst);
            if let Some(v) = self.lookup_other_in_flight_webcam(tx_id) {
                return Some(v);
            }
            let live = self
                .webcam_sw_available_impl()
                .then(|| self.platform.read_webcam().ok())
                .flatten();
            if let Some(v) = self.lookup_other_in_flight_webcam(tx_id) {
                return Some(v);
            }
            if self.webcam_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_webcam(tx_id).or_else(|| {
            self.webcam_sw_available_impl()
                .then(|| self.platform.read_webcam().ok())
                .flatten()
        })
    }

    fn record_in_flight_dynamic_boost_baseline(&self, tx_id: u64, baseline: u8) {
        let mut inflight = self.lock_mutex(&self.in_flight_dynamic_boost_baselines);
        if !inflight.iter().any(|(id, _)| *id == tx_id) {
            let effective = inflight.first().map(|(_, v)| *v).unwrap_or(baseline);
            inflight.push((tx_id, effective));
        }
        self.dynamic_boost_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    fn lookup_other_in_flight_dynamic_boost(&self, tx_id: u64) -> Option<u8> {
        self.lock_mutex(&self.in_flight_dynamic_boost_baselines)
            .iter()
            .find(|(id, _)| *id != tx_id)
            .map(|(_, v)| *v)
    }

    fn snapshot_unmanaged_dynamic_boost_baseline(&self, tx_id: u64) -> Option<u8> {
        for _ in 0..4 {
            let seq_before = self.dynamic_boost_write_seq.load(Ordering::SeqCst);
            if let Some(v) = self.lookup_other_in_flight_dynamic_boost(tx_id) {
                return Some(v);
            }
            let live = self.read_platform_dynamic_boost().ok();
            if let Some(v) = self.lookup_other_in_flight_dynamic_boost(tx_id) {
                return Some(v);
            }
            if self.dynamic_boost_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_dynamic_boost(tx_id)
            .or_else(|| self.read_platform_dynamic_boost().ok())
    }

    /// Applies CPU TCC offset while advancing `tcc_write_seq` for Phase 3 dirty detection.
    fn set_tcc_offset_tracked(&self, offset: u8) -> Result<(), PlatformError> {
        self.tcc_write_seq.fetch_add(1, Ordering::SeqCst);
        let res = self.platform.set_tcc_offset(offset);
        self.tcc_write_seq.fetch_add(1, Ordering::SeqCst);
        res
    }

    /// Applies NVIDIA Dynamic Boost wattage (`0..=25` W) via platform backend when supported.
    pub(super) fn apply_platform_dynamic_boost(&self, watts: u8) -> Result<(), PlatformError> {
        if watts > 25 {
            return Err(PlatformError::InvalidArgument(
                "NVIDIA Dynamic Boost must be 0..=25 W",
            ));
        }
        self.dynamic_boost_write_seq.fetch_add(1, Ordering::SeqCst);
        let res = self.platform.set_dynamic_boost_watts(i32::from(watts));
        self.dynamic_boost_write_seq.fetch_add(1, Ordering::SeqCst);
        res
    }

    pub(super) fn restore_device_writes(
        &self,
        prev_brightness: Option<i32>,
        wrote_brightness: bool,
        prev_webcam: Option<bool>,
        wrote_webcam: bool,
        start_epoch: Option<u64>,
    ) -> bool {
        let superseded =
            || start_epoch.is_some_and(|e| self.profile_commit_epoch.load(Ordering::SeqCst) != e);
        let mut ok = true;
        if wrote_webcam {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) || superseded() {
                return false;
            }
            if let Some(prev) = prev_webcam {
                if !self.set_webcam_internal(prev) {
                    warn!(prev, "Failed restoring webcam state during rollback");
                    ok = false;
                }
            } else {
                ok = false;
            }
        }
        if wrote_brightness {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) || superseded() {
                return false;
            }
            if let Some(prev) = prev_brightness {
                if !self.set_display_brightness_internal_checked(prev, true) {
                    warn!(prev, "Failed restoring display brightness during rollback");
                    ok = false;
                }
            } else {
                ok = false;
            }
        }
        ok
    }

    /// Rolls back all hardware mutations recorded in `TxUndo` while holding `hw_reconcile_lock`.
    #[must_use]
    pub(super) fn rollback_tx(&self, mut undo: TxUndo, start_epoch: Option<u64>) -> bool {
        let guard = self.lock_mutex(&self.hw_reconcile_lock);
        self.rollback_tx_locked(&mut undo, start_epoch, &guard)
    }

    #[must_use]
    fn rollback_tx_locked(
        &self,
        undo: &mut TxUndo,
        start_epoch: Option<u64>,
        guard: &std::sync::MutexGuard<'_, ()>,
    ) -> bool {
        let superseded =
            || start_epoch.is_some_and(|e| self.profile_commit_epoch.load(Ordering::SeqCst) != e);
        if superseded() {
            if matches!(
                self.reconcile_to_latest_committed_locked(undo, guard),
                ApplyOutcome::Failed
            ) {
                warn!("Superseded rollback reconciliation to latest committed profile failed");
            }
            return false;
        }

        let mut ok = true;

        // 1. Keyboard
        if undo.wrote_kb {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                return false;
            }
            let direct_kb_committed =
                self.kb_direct_commit_seq.load(Ordering::SeqCst) != undo.pre_kb_direct_commit_seq;
            let target_kb = if direct_kb_committed {
                self.lock_mutex(&self.latest_committed_profile)
                    .as_ref()
                    .and_then(|r| r.hw_kb.clone())
                    .or_else(|| self.lock_mutex(&self.last_direct_kb_snapshot).clone())
            } else {
                undo.prev_kb.clone()
            };
            if let Some(ref snap) = target_kb {
                if !self.restore_keyboard_rollback(snap, start_epoch) {
                    warn!("Failed restoring keyboard state during rollback");
                    ok = false;
                }
            } else {
                ok = false;
            }
        }

        // 2. NVIDIA Dynamic Boost
        if undo.wrote_dynamic_boost {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                return false;
            }
            if let Some(prev_db) = undo.prev_dynamic_boost_w {
                match self.apply_platform_dynamic_boost(prev_db) {
                    Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                    Err(err) => {
                        warn!(
                            prev_db,
                            error = %err,
                            "Failed restoring NVIDIA Dynamic Boost during rollback"
                        );
                        ok = false;
                    }
                }
            } else {
                ok = false;
            }
        }

        // 3. cTGP
        if undo.wrote_ctgp {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                return false;
            }
            let target_ctgp =
                if self.ctgp_commit_seq.load(Ordering::SeqCst) != undo.pre_ctgp_commit_seq {
                    self.lock_mutex(&self.latest_committed_profile)
                        .as_ref()
                        .and_then(|r| r.hw_ctgp)
                        .or_else(|| *self.lock_mutex(&self.last_direct_ctgp_offset))
                        .or(undo.prev_ctgp)
                } else {
                    undo.prev_ctgp
                };
            if !self.restore_ctgp_baseline(target_ctgp, start_epoch) {
                warn!("Failed restoring cTGP baseline during rollback");
                ok = false;
            }
        }

        // 4. Charging
        if let Some(ref rb) = undo.charging_rb {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                return false;
            }
            if !self.restore_charging_rollback(rb, start_epoch) {
                warn!("Failed restoring charging settings during rollback");
                ok = false;
            }
        }

        // 5. Webcam & Display brightness
        if !self.restore_device_writes(
            undo.prev_brightness,
            undo.wrote_brightness,
            undo.prev_webcam,
            undo.wrote_webcam,
            start_epoch,
        ) {
            ok = false;
        }

        // 6. CPU TCC offset
        if undo.wrote_tcc {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                return false;
            }
            if let Some(prev_tcc) = undo.prev_tcc_offset {
                match self.set_tcc_offset_tracked(prev_tcc) {
                    Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                    Err(err) => {
                        warn!(
                            prev_tcc,
                            error = %err,
                            "Failed restoring CPU TCC offset during rollback"
                        );
                        ok = false;
                    }
                }
            } else {
                ok = false;
            }
        }

        // 7. ODM performance profile
        let tdp_count = if undo.wrote_odm {
            undo.prev_tdps.len()
        } else {
            undo.tdps_written.min(undo.prev_tdps.len())
        };
        if undo.wrote_odm {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                return false;
            }
            if let Some(code) = undo.hw_odm_prev {
                self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
                let res = self.platform.set_perf_profile(code);
                self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
                if res.is_err() {
                    ok = false;
                } else if let Ok(actual) = self.platform.read_perf_profile() {
                    if actual != code {
                        ok = false;
                    }
                }
            } else {
                ok = false;
            }
        }

        // 8. TDPs (reverse channel order)
        for rb_idx in (0..tdp_count).rev() {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                return false;
            }
            let Some(prev_w) = undo.prev_tdps.get(rb_idx).copied().flatten() else {
                ok = false;
                continue;
            };
            self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
            let set_res = self.platform.set_tdp(rb_idx, prev_w);
            self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
            if set_res.is_err() {
                ok = false;
            } else {
                match self.platform.read_tdp(rb_idx) {
                    Ok(actual) if actual == prev_w => {}
                    _ => ok = false,
                }
            }
        }

        // 9. CPU sysfs writes
        if self.shutdown_wait_expired.load(Ordering::SeqCst) {
            return false;
        }
        let cpu_rb = std::mem::take(&mut undo.cpu_rollback);
        if !self.rollback_cpu_writes(cpu_rb) {
            ok = false;
        }
        if self.shutdown_wait_expired.load(Ordering::SeqCst) {
            return false;
        }
        if !ok {
            warn!("Hardware rollback incomplete; syncing active profile from confirmed hardware readback");
            self.sync_active_profile_from_hw_readback();
            *self.lock_mutex(&self.last_applied_profile_state) = None;
            *self.lock_mutex(&self.cpu_policy_applied_rev) = None;
            self.set_mode_reapply_pending(true);
        }
        ok
    }

    pub(super) fn abort_apply_on_shutdown(&self, mut undo: TxUndo) -> ApplyOutcome {
        if self.shutdown_wait_expired.load(Ordering::SeqCst) {
            return ApplyOutcome::Failed;
        }
        let guard = self.lock_mutex(&self.hw_reconcile_lock);
        self.abort_apply_on_shutdown_locked(&mut undo, &guard)
    }

    fn abort_apply_on_shutdown_locked(
        &self,
        undo: &mut TxUndo,
        guard: &std::sync::MutexGuard<'_, ()>,
    ) -> ApplyOutcome {
        if self.shutdown_wait_expired.load(Ordering::SeqCst) {
            return ApplyOutcome::Failed;
        }
        if !self.rollback_tx_locked(undo, None, guard) {
            warn!("Shutdown rollback during profile apply was incomplete");
        }
        ApplyOutcome::Failed
    }

    pub(super) fn reconcile_to_latest_committed(&self, mut undo: TxUndo) -> ApplyOutcome {
        if self.shutting_down.load(Ordering::SeqCst)
            || self.shutdown_wait_expired.load(Ordering::SeqCst)
        {
            return ApplyOutcome::Failed;
        }
        let guard = self.lock_mutex(&self.hw_reconcile_lock);
        self.reconcile_to_latest_committed_locked(&mut undo, &guard)
    }

    fn reconcile_to_latest_committed_locked(
        &self,
        undo: &mut TxUndo,
        _guard: &std::sync::MutexGuard<'_, ()>,
    ) -> ApplyOutcome {
        if self.shutting_down.load(Ordering::SeqCst)
            || self.shutdown_wait_expired.load(Ordering::SeqCst)
        {
            return ApplyOutcome::Failed;
        }
        let latest = self.lock_mutex(&self.latest_committed_profile).clone();
        let Some(latest) = latest else {
            return ApplyOutcome::Failed;
        };

        let mut repair_ok = true;

        let cpu_rb = std::mem::take(&mut undo.cpu_rollback);
        if !self.rollback_cpu_writes(cpu_rb) {
            repair_ok = false;
        }
        if self.shutting_down.load(Ordering::SeqCst)
            || self.shutdown_wait_expired.load(Ordering::SeqCst)
        {
            return ApplyOutcome::Failed;
        }
        if self.apply_cpu_settings(&latest.profile).is_err() {
            repair_ok = false;
        }
        if self.shutting_down.load(Ordering::SeqCst)
            || self.shutdown_wait_expired.load(Ordering::SeqCst)
        {
            return ApplyOutcome::Failed;
        }

        // Reconcile ODM profile BEFORE restoring/applying TDP channels, because EC
        // `set_perf_profile()` resets TDP channels to ODM firmware defaults.
        let mut wrote_odm_here = false;
        if let Some(ref odm_name) = latest.profile.odm_profile_name {
            if self.platform.is_available() && self.capabilities.perf_profiles_available > 0 {
                if let Some(code) = self.resolve_odm_profile_code(odm_name) {
                    self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
                    let res = self.platform.set_perf_profile(code);
                    self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
                    if res.is_err() {
                        repair_ok = false;
                    } else {
                        wrote_odm_here = true;
                        if let Ok(actual) = self.platform.read_perf_profile() {
                            if actual != code {
                                repair_ok = false;
                            }
                        }
                    }
                } else {
                    repair_ok = false;
                }
            }
        } else if undo.wrote_odm {
            if let Some(code) = latest.hw_odm.or(undo.hw_odm_prev) {
                self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
                let res = self.platform.set_perf_profile(code);
                self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
                if res.is_err() {
                    repair_ok = false;
                } else {
                    wrote_odm_here = true;
                    if let Ok(actual) = self.platform.read_perf_profile() {
                        if actual != code {
                            repair_ok = false;
                        }
                    }
                }
            } else {
                repair_ok = false;
            }
        }
        if self.shutting_down.load(Ordering::SeqCst)
            || self.shutdown_wait_expired.load(Ordering::SeqCst)
        {
            return ApplyOutcome::Failed;
        }

        let undo_tdp_count = if undo.wrote_odm {
            undo.prev_tdps.len()
        } else {
            undo.tdps_written.min(undo.prev_tdps.len())
        };
        if self.platform.is_available() && self.capabilities.tdp_channels > 0 {
            for (idx, &watts) in latest.profile.odm_power_limits.iter().enumerate() {
                if self.shutting_down.load(Ordering::SeqCst)
                    || self.shutdown_wait_expired.load(Ordering::SeqCst)
                {
                    return ApplyOutcome::Failed;
                }
                let Ok(w_i32) = i32::try_from(watts) else {
                    repair_ok = false;
                    continue;
                };
                if !self.write_tdp_verified(idx, w_i32) {
                    repair_ok = false;
                }
            }

            let unmanaged_tdp_count = if wrote_odm_here {
                self.capabilities.tdp_channels.max(undo_tdp_count)
            } else {
                undo_tdp_count
            };
            for idx in latest.profile.odm_power_limits.len()..unmanaged_tdp_count {
                if self.shutting_down.load(Ordering::SeqCst)
                    || self.shutdown_wait_expired.load(Ordering::SeqCst)
                {
                    return ApplyOutcome::Failed;
                }
                let expected = latest
                    .hw_tdps
                    .get(idx)
                    .copied()
                    .flatten()
                    .or_else(|| undo.prev_tdps.get(idx).copied().flatten());
                match expected {
                    Some(w) => {
                        if !self.write_tdp_verified(idx, w) {
                            repair_ok = false;
                        }
                    }
                    None if idx < undo_tdp_count => repair_ok = false,
                    None => {}
                }
            }
        }

        if self.shutting_down.load(Ordering::SeqCst)
            || self.shutdown_wait_expired.load(Ordering::SeqCst)
        {
            return ApplyOutcome::Failed;
        }

        // Reconcile TCC offset
        if self.platform.is_available() {
            if let Some(max_temp_c) = latest.profile.cpu.max_temp_c {
                if (80..=105).contains(&max_temp_c) {
                    let offset = 105u8.saturating_sub(max_temp_c);
                    match self.set_tcc_offset_tracked(offset) {
                        Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            warn!(offset, error = %err, "reconcile: set_tcc_offset failed");
                            repair_ok = false;
                        }
                    }
                } else {
                    repair_ok = false;
                }
            } else if undo.wrote_tcc {
                if let Some(prev_tcc) = latest.hw_tcc.or(undo.prev_tcc_offset) {
                    match self.set_tcc_offset_tracked(prev_tcc) {
                        Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            warn!(prev_tcc, error = %err, "reconcile: restore tcc_offset failed");
                            repair_ok = false;
                        }
                    }
                } else {
                    repair_ok = false;
                }
            }
        }

        // Reconcile display brightness & webcam if overwritten and unmanaged by latest
        if undo.wrote_webcam && !latest.profile.webcam.use_status {
            if let Some(prev) = latest.hw_webcam.or(undo.prev_webcam) {
                if !self.set_webcam_internal(prev) {
                    repair_ok = false;
                }
            } else {
                repair_ok = false;
            }
        }
        if undo.wrote_brightness && !latest.profile.display.use_brightness {
            if let Some(prev) = latest.hw_brightness.or(undo.prev_brightness) {
                if !self.set_display_brightness_internal(prev) {
                    repair_ok = false;
                }
            } else {
                repair_ok = false;
            }
        }

        if self.write_aborted_by_shutdown() {
            return ApplyOutcome::Failed;
        }

        // Reconcile charging: always restore any charging fields dirtied by the aborted tx
        // before re-applying `latest.profile`, so unmanaged fields cannot leak on hardware
        // when `latest` manages a different subset of charging fields.
        if let Some(ref rb) = undo.charging_rb {
            if !self.restore_charging_rollback(rb, None) {
                repair_ok = false;
            }
        }
        let skip = {
            let committed = self.lock_mutex(&self.charging_commit_state);
            super::display_gpu::ChargingSkipMask {
                start: committed.start_seq > latest.charging_op_seqs.start,
                end: committed.end_seq > latest.charging_op_seqs.end,
                charge_type: committed.charge_type_seq > latest.charging_op_seqs.charge_type,
                profile: committed.charging_profile_seq > latest.charging_op_seqs.profile,
                priority: committed.charging_priority_seq > latest.charging_op_seqs.priority,
            }
        };
        if self
            .apply_charging_settings_checked(&latest.profile, None, None, skip)
            .is_err()
        {
            repair_ok = false;
        }

        // Reconcile cTGP (no swallowed errors)
        if let Some(offset) = latest.profile.nvidia_ctgp_offset {
            if self.has_ctgp_controller() && !self.set_nvidia_power_offset_internal(offset) {
                warn!(offset, "reconcile: set_nvidia_power_offset_internal failed");
                repair_ok = false;
            }
        } else if undo.wrote_ctgp {
            let target_ctgp =
                if self.ctgp_commit_seq.load(Ordering::SeqCst) != undo.pre_ctgp_commit_seq {
                    latest
                        .hw_ctgp
                        .or_else(|| *self.lock_mutex(&self.last_direct_ctgp_offset))
                        .or(undo.prev_ctgp)
                } else {
                    latest.hw_ctgp.or(undo.prev_ctgp)
                };
            if let Some(prev) = target_ctgp {
                if !self.restore_ctgp_baseline(Some(prev), None) {
                    warn!(prev, "reconcile: restore_ctgp_baseline failed");
                    repair_ok = false;
                }
            } else {
                repair_ok = false;
            }
        }

        if self.write_aborted_by_shutdown() {
            return ApplyOutcome::Failed;
        }

        // Reconcile NVIDIA Dynamic Boost
        if let Some(watts) = latest.profile.nvidia_dynamic_boost_w {
            match self.apply_platform_dynamic_boost(watts) {
                Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                Err(err) => {
                    warn!(watts, error = %err, "reconcile: apply_platform_dynamic_boost failed");
                    repair_ok = false;
                }
            }
        } else if undo.wrote_dynamic_boost {
            if let Some(prev_db) = latest.hw_dynamic_boost.or(undo.prev_dynamic_boost_w) {
                match self.apply_platform_dynamic_boost(prev_db) {
                    Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                    Err(err) => {
                        warn!(prev_db, error = %err, "reconcile: restore dynamic boost failed");
                        repair_ok = false;
                    }
                }
            } else {
                repair_ok = false;
            }
        }

        if self.write_aborted_by_shutdown() {
            return ApplyOutcome::Failed;
        }

        // Reconcile Keyboard (no swallowed errors)
        if Self::profile_has_keyboard(&latest.profile) {
            if self.apply_profile_keyboard(&latest.profile, None).is_err() {
                warn!("reconcile: apply_profile_keyboard failed");
                repair_ok = false;
            }
        } else if undo.wrote_kb {
            let direct_kb_committed =
                self.kb_direct_commit_seq.load(Ordering::SeqCst) != undo.pre_kb_direct_commit_seq;
            let kb_target = if direct_kb_committed {
                latest
                    .hw_kb
                    .clone()
                    .or_else(|| self.lock_mutex(&self.last_direct_kb_snapshot).clone())
            } else {
                latest.hw_kb.clone().or_else(|| undo.prev_kb.clone())
            };
            if let Some(ref prev) = kb_target {
                if !self.restore_keyboard_rollback(prev, None) {
                    warn!("reconcile: restore_keyboard_rollback failed");
                    repair_ok = false;
                }
            } else {
                repair_ok = false;
            }
        }

        if self.write_aborted_by_shutdown() {
            return ApplyOutcome::Failed;
        }

        if !self.apply_fan_and_device_state_locked(&latest.profile, true) {
            repair_ok = false;
        }

        if repair_ok {
            ApplyOutcome::SupersededReconciled
        } else {
            if !self.shutdown_wait_expired.load(Ordering::SeqCst) {
                self.sync_active_profile_from_hw_readback();
            }
            *self.lock_mutex(&self.last_applied_profile_state) = None;
            *self.lock_mutex(&self.cpu_policy_applied_rev) = None;
            self.set_mode_reapply_pending(true);
            ApplyOutcome::Failed
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_profile_internal(
        &self,
        profile: &UccProfile,
        emit_signal: bool,
        persist_state_updates: Option<&[(String, String)]>,
        target_state_key: Option<&str>,
        persist_profile_update: Option<(&UccProfile, bool)>,
        expected_stored_profile: Option<&UccProfile>,
        temp_profile_op: TempProfileOp,
    ) -> ApplyOutcome {
        self.apply_profile_txn(
            profile,
            emit_signal,
            persist_state_updates,
            target_state_key,
            persist_profile_update,
            expected_stored_profile,
            None,
            temp_profile_op,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_profile_txn(
        &self,
        profile: &UccProfile,
        emit_signal: bool,
        persist_state_updates: Option<&[(String, String)]>,
        target_state_key: Option<&str>,
        persist_profile_update: Option<(&UccProfile, bool)>,
        expected_stored_profile: Option<&UccProfile>,
        delete_profile_id: Option<&str>,
        temp_profile_op: TempProfileOp,
    ) -> ApplyOutcome {
        if self.shutting_down.load(Ordering::SeqCst)
            || self.shutdown_wait_expired.load(Ordering::SeqCst)
            || ucc_config::is_read_only_preview()
        {
            return ApplyOutcome::Failed;
        }
        if let Err(err) = profile.validate() {
            warn!(
                profile_id = %profile.id,
                error = ?err,
                "Profile apply failed: validation error"
            );
            return ApplyOutcome::Failed;
        }
        if let Some(max_temp_c) = profile.cpu.max_temp_c {
            if !(80..=105).contains(&max_temp_c) {
                warn!(
                    profile_id = %profile.id,
                    max_temp_c,
                    "Profile apply failed: cpu.max_temp_c outside 80..=105 C"
                );
                return ApplyOutcome::Failed;
            }
        }
        if let Some(db_w) = profile.nvidia_dynamic_boost_w {
            if db_w > 25 {
                warn!(
                    profile_id = %profile.id,
                    db_w,
                    "Profile apply failed: nvidia_dynamic_boost_w outside 0..=25 W"
                );
                return ApplyOutcome::Failed;
            }
        }
        let committed_profile = self.resolve_profile_with_fan_preset(profile);

        if self.is_vendor_unsupported() {
            {
                let _guard = self.lock_mutex(&self.hw_reconcile_lock);
                if persist_state_updates.is_some()
                    || persist_profile_update.is_some()
                    || delete_profile_id.is_some()
                {
                    let mut stale_err = false;
                    let updated = self.update_settings(|s| {
                        if let Some(expected) = expected_stored_profile {
                            match s.profiles.get(&expected.id) {
                                None => return None,
                                Some(current) if current != expected => {
                                    stale_err = true;
                                    return None;
                                }
                                Some(_) => {}
                            }
                        }
                        if let Some((updated_prof, require_existing)) = persist_profile_update {
                            if is_builtin_profile_id(&updated_prof.id)
                                || (require_existing && !s.profiles.contains_key(&updated_prof.id))
                            {
                                return None;
                            }
                            s.profiles
                                .insert(updated_prof.id.clone(), updated_prof.clone());
                        }
                        if let Some(del_id) = delete_profile_id {
                            if is_builtin_profile_id(del_id) || del_id == committed_profile.id {
                                return None;
                            }
                            s.profiles.remove(del_id)?;
                            let fallback_id = default_office_profile().id;
                            for target in s.state_map.values_mut() {
                                if target == del_id {
                                    *target = fallback_id.clone();
                                }
                            }
                        }
                        if let Some(updates) = persist_state_updates {
                            if updates
                                .iter()
                                .any(|(_, pid)| !pid.is_empty() && !s.profiles.contains_key(pid))
                            {
                                return None;
                            }
                            for (k, pid) in updates {
                                if pid.is_empty() {
                                    s.state_map.remove(k);
                                } else {
                                    s.state_map.insert(k.clone(), pid.clone());
                                }
                            }
                        }
                        Some(())
                    });
                    if updated.is_none() {
                        return if stale_err {
                            ApplyOutcome::StaleRevision
                        } else {
                            ApplyOutcome::Failed
                        };
                    }
                } else if let Some(expected) = expected_stored_profile {
                    let _cfg_guard = self.lock_mutex(&self.config_manager);
                    let s = self.read_rw(&self.settings);
                    match s.profiles.get(&expected.id) {
                        None => return ApplyOutcome::Failed,
                        Some(current) if current != expected => {
                            return ApplyOutcome::StaleRevision;
                        }
                        Some(_) => {}
                    }
                }
                *self.write_rw(&self.active_profile) = committed_profile.clone();
                match &temp_profile_op {
                    TempProfileOp::Keep => {}
                    TempProfileOp::Clear => {
                        *self.write_rw(&self.temp_profile_name) = None;
                    }
                    TempProfileOp::Set(id) => {
                        *self.write_rw(&self.temp_profile_name) = Some(id.clone());
                    }
                }
                self.profile_commit_epoch.fetch_add(1, Ordering::SeqCst);
            }
            if emit_signal {
                self.emit_profile_changed(&committed_profile);
            }
            return ApplyOutcome::Committed;
        }

        let tx_id = self
            .next_profile_tx_id
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        let _tx_guard = InFlightTxGuard::enter(self, tx_id);
        let (has_start, has_end, has_type, has_prof, has_prio) = {
            let s = self.read_rw(&self.settings);
            let cfg_start = if self.has_persisted_config.load(Ordering::Acquire) {
                s.charge_start_threshold
            } else {
                None
            };
            let cfg_end = if self.has_persisted_config.load(Ordering::Acquire) {
                s.charge_end_threshold
            } else {
                None
            };
            let cfg_type = if self.has_persisted_config.load(Ordering::Acquire) {
                s.charge_type.as_deref()
            } else {
                None
            };
            let cfg_prof = if self.has_persisted_config.load(Ordering::Acquire) {
                s.charging_profile.as_deref()
            } else {
                None
            };
            let cfg_prio = if self.has_persisted_config.load(Ordering::Acquire) {
                s.charging_priority.as_deref()
            } else {
                None
            };
            (
                committed_profile
                    .charging
                    .start_threshold
                    .or(cfg_start)
                    .is_some(),
                committed_profile
                    .charging
                    .end_threshold
                    .or(cfg_end)
                    .is_some(),
                committed_profile.charging.charge_type.is_some() || cfg_type.is_some(),
                committed_profile
                    .charging
                    .charging_profile
                    .as_deref()
                    .or(cfg_prof)
                    .is_some(),
                committed_profile
                    .charging
                    .charging_priority
                    .as_deref()
                    .or(cfg_prio)
                    .is_some(),
            )
        };
        let _chg_start_guard = has_start.then(|| {
            super::ChargingFieldInFlightGuard::enter(&self.charging_op_seq.start_threshold)
        });
        let _chg_end_guard = has_end
            .then(|| super::ChargingFieldInFlightGuard::enter(&self.charging_op_seq.end_threshold));
        let _chg_type_guard = has_type
            .then(|| super::ChargingFieldInFlightGuard::enter(&self.charging_op_seq.charge_type));
        let _chg_prof_guard = has_prof.then(|| {
            super::ChargingFieldInFlightGuard::enter(&self.charging_op_seq.charging_profile)
        });
        let _chg_prio_guard = has_prio.then(|| {
            super::ChargingFieldInFlightGuard::enter(&self.charging_op_seq.charging_priority)
        });
        let start_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);

        let mut undo = TxUndo::default();

        let target_odm_code = match profile.odm_profile_name {
            Some(ref odm_name)
                if self.platform.is_available()
                    && self.capabilities.perf_profiles_available > 0 =>
            {
                let Some(code) = self.resolve_odm_profile_code(odm_name) else {
                    warn!(
                        profile_id = %profile.id,
                        odm = %odm_name,
                        "Profile apply failed: unknown ODM profile name"
                    );
                    return ApplyOutcome::Failed;
                };
                undo.hw_odm_prev = match self.read_pre_tx_odm_baseline(tx_id) {
                    Ok(cur) => cur,
                    Err(err) => {
                        warn!(
                            profile_id = %profile.id,
                            error = ?err,
                            "Profile apply failed: could not read current ODM profile"
                        );
                        return ApplyOutcome::Failed;
                    }
                };
                Some(code)
            }
            _ => None,
        };

        let mut target_tdps: Vec<i32> = Vec::new();
        let has_tdps = !profile.odm_power_limits.is_empty()
            && self.platform.is_available()
            && self.capabilities.tdp_channels > 0;
        if has_tdps {
            if profile.odm_power_limits.len() > self.capabilities.tdp_channels {
                warn!(
                    profile_id = %profile.id,
                    requested = profile.odm_power_limits.len(),
                    available = self.capabilities.tdp_channels,
                    "Profile apply failed: too many TDP channels"
                );
                return ApplyOutcome::Failed;
            }
            for (idx, &watts) in profile.odm_power_limits.iter().enumerate() {
                let Ok(w_i32) = i32::try_from(watts) else {
                    warn!(
                        profile_id = %profile.id,
                        channel = idx,
                        watts,
                        "Profile apply failed: TDP overflow"
                    );
                    return ApplyOutcome::Failed;
                };
                let Ok((min_w, max_w)) = self.platform.read_tdp_limits(idx) else {
                    warn!(
                        profile_id = %profile.id,
                        channel = idx,
                        "Profile apply failed: read_tdp_limits error"
                    );
                    return ApplyOutcome::Failed;
                };
                if !(min_w..=max_w).contains(&w_i32) {
                    warn!(
                        profile_id = %profile.id,
                        channel = idx,
                        watts = w_i32,
                        min_w,
                        max_w,
                        "Profile apply failed: TDP outside hardware bounds"
                    );
                    return ApplyOutcome::Failed;
                }
                let Ok(cur_w) = self.read_pre_tx_tdp_baseline(tx_id, idx) else {
                    warn!(
                        profile_id = %profile.id,
                        channel = idx,
                        "Profile apply failed: read_tdp error"
                    );
                    return ApplyOutcome::Failed;
                };
                undo.prev_tdps.push(Some(cur_w));
                target_tdps.push(w_i32);
            }
            if target_odm_code.is_some() {
                for idx in profile.odm_power_limits.len()..self.capabilities.tdp_channels {
                    let Ok(cur_w) = self.read_pre_tx_tdp_baseline(tx_id, idx) else {
                        return ApplyOutcome::Failed;
                    };
                    undo.prev_tdps.push(Some(cur_w));
                }
            }
        } else if target_odm_code.is_some()
            && self.platform.is_available()
            && self.capabilities.tdp_channels > 0
        {
            for idx in 0..self.capabilities.tdp_channels {
                let Ok(cur_w) = self.read_pre_tx_tdp_baseline(tx_id, idx) else {
                    return ApplyOutcome::Failed;
                };
                undo.prev_tdps.push(Some(cur_w));
            }
        }

        if committed_profile.cpu.max_temp_c.is_some() && self.platform.is_available() {
            undo.prev_tcc_offset = self.snapshot_unmanaged_tcc_baseline(tx_id);
        }

        if committed_profile.nvidia_dynamic_boost_w.is_some() {
            undo.prev_dynamic_boost_w = self.snapshot_unmanaged_dynamic_boost_baseline(tx_id);
        }

        undo.prev_brightness = profile
            .display
            .use_brightness
            .then(|| self.snapshot_unmanaged_brightness_baseline(tx_id))
            .flatten();
        undo.prev_webcam = profile
            .webcam
            .use_status
            .then(|| self.snapshot_unmanaged_webcam_baseline(tx_id))
            .flatten();

        if self.shutting_down.load(Ordering::SeqCst) {
            return ApplyOutcome::Failed;
        }

        // Phase 1: Reversible CPU writes FIRST (`M8-PROD-04`).
        // Snapshot the power-device revision and effective mode before Phase 1 so any
        // concurrent update during Phases 1-3 remains pending for the reconciler.
        let phase1_effective = self.current_decision().effective;
        let phase1_pd_rev = self.power_devices.revision();
        let cpu_res = match self.apply_cpu_settings_deferred_rollback(profile) {
            Ok(res) => res,
            Err((err, partial_rb)) => {
                undo.cpu_rollback = partial_rb;
                warn!(
                    profile_id = %profile.id,
                    error = %err,
                    "Profile apply failed: apply_cpu_settings error"
                );
                if self.shutting_down.load(Ordering::SeqCst) {
                    return self.abort_apply_on_shutdown(undo);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if matches!(
                        self.reconcile_to_latest_committed(undo),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after CPU error");
                    }
                    return ApplyOutcome::Failed;
                }
                if !self.rollback_tx(undo, Some(start_epoch)) {
                    warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete CPU restoration");
                }
                return ApplyOutcome::Failed;
            }
        };
        undo.cpu_rollback = cpu_res.rollback;
        let mut cpu_fully_applied = cpu_res.fully_applied;
        let post_phase1_cpu_seq = self.cpu_write_seq.load(Ordering::SeqCst);

        if self.shutting_down.load(Ordering::SeqCst) {
            return self.abort_apply_on_shutdown(undo);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_to_latest_committed(undo);
        }

        // Phase 2: ODM + TDP with readback verification.
        let hw_odm_prev_present = undo.hw_odm_prev.is_some();
        let mut post_phase2_odm_seq = self.odm_write_seq.load(Ordering::SeqCst);
        let odm_write_verified = |code: i32, verify_readback: bool| -> bool {
            self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
            let res = self.platform.set_perf_profile(code);
            self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
            if res.is_err() {
                return false;
            }
            if verify_readback {
                return matches!(self.platform.read_perf_profile(), Ok(actual) if actual == code);
            }
            true
        };

        if target_odm_code.is_some() && has_tdps && !hw_odm_prev_present {
            for (idx, &w) in target_tdps.iter().enumerate() {
                if self.shutting_down.load(Ordering::SeqCst) {
                    return self.abort_apply_on_shutdown(undo);
                }
                if let Some(prev_w) = undo.prev_tdps[idx] {
                    self.record_in_flight_tdp_baseline(tx_id, idx, prev_w);
                }
                self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                let set_ok = self.platform.set_tdp(idx, w).is_ok();
                self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                undo.tdps_written = idx + 1;
                if self.shutting_down.load(Ordering::SeqCst) {
                    return self.abort_apply_on_shutdown(undo);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if set_ok {
                        return self.reconcile_to_latest_committed(undo);
                    }
                    if matches!(
                        self.reconcile_to_latest_committed(undo),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after superseded TDP error");
                    }
                    return ApplyOutcome::Failed;
                }
                let readback = set_ok.then(|| self.platform.read_tdp(idx));
                if !matches!(readback, Some(Ok(actual)) if actual == w) {
                    warn!(
                        profile_id = %profile.id,
                        channel = idx,
                        target_w = w,
                        set_ok,
                        readback = ?readback,
                        "Profile apply failed: pre-ODM TDP write or readback mismatch"
                    );
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
            }

            if let Some(code) = target_odm_code {
                if self.shutting_down.load(Ordering::SeqCst) {
                    return self.abort_apply_on_shutdown(undo);
                }
                for (i, slot) in undo.prev_tdps.iter().enumerate() {
                    if let Some(w) = *slot {
                        self.record_in_flight_tdp_baseline(tx_id, i, w);
                    }
                }
                let odm_ok = odm_write_verified(code, hw_odm_prev_present);
                post_phase2_odm_seq = self.odm_write_seq.load(Ordering::SeqCst);
                undo.wrote_odm = odm_ok;
                if undo.wrote_odm {
                    undo.tdps_written = undo.prev_tdps.len();
                }
                if self.shutting_down.load(Ordering::SeqCst) {
                    undo.wrote_odm = true;
                    return self.abort_apply_on_shutdown(undo);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if odm_ok {
                        return self.reconcile_to_latest_committed(undo);
                    }
                    if matches!(
                        self.reconcile_to_latest_committed(undo),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after superseded ODM error");
                    }
                    return ApplyOutcome::Failed;
                }
                if !odm_ok {
                    warn!(
                        profile_id = %profile.id,
                        code,
                        "Profile apply failed: ODM profile write mismatch (no prior ODM)"
                    );
                    undo.wrote_odm = true;
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }

                for (idx, &w) in target_tdps.iter().enumerate() {
                    if self.shutting_down.load(Ordering::SeqCst) {
                        return self.abort_apply_on_shutdown(undo);
                    }
                    if let Some(prev_w) = undo.prev_tdps[idx] {
                        self.record_in_flight_tdp_baseline(tx_id, idx, prev_w);
                    }
                    self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                    let set_ok = self.platform.set_tdp(idx, w).is_ok();
                    self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                    if self.shutting_down.load(Ordering::SeqCst) {
                        return self.abort_apply_on_shutdown(undo);
                    }
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                        if set_ok {
                            return self.reconcile_to_latest_committed(undo);
                        }
                        if matches!(
                            self.reconcile_to_latest_committed(undo),
                            ApplyOutcome::Failed
                        ) {
                            warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after superseded post-ODM TDP error");
                        }
                        return ApplyOutcome::Failed;
                    }
                    let readback = set_ok.then(|| self.platform.read_tdp(idx));
                    if !matches!(readback, Some(Ok(actual)) if actual == w) {
                        warn!(
                            profile_id = %profile.id,
                            channel = idx,
                            target_w = w,
                            set_ok,
                            readback = ?readback,
                            "Profile apply failed: post-ODM TDP write or readback mismatch"
                        );
                        if !self.rollback_tx(undo, Some(start_epoch)) {
                            warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                        }
                        return ApplyOutcome::Failed;
                    }
                }
            }
        } else {
            if let Some(code) = target_odm_code {
                if self.shutting_down.load(Ordering::SeqCst) {
                    return self.abort_apply_on_shutdown(undo);
                }
                if let Some(prev_code) = undo.hw_odm_prev {
                    self.record_in_flight_odm_baseline(tx_id, prev_code);
                }
                for (i, slot) in undo.prev_tdps.iter().enumerate() {
                    if let Some(w) = *slot {
                        self.record_in_flight_tdp_baseline(tx_id, i, w);
                    }
                }
                let odm_ok = odm_write_verified(code, hw_odm_prev_present);
                post_phase2_odm_seq = self.odm_write_seq.load(Ordering::SeqCst);
                undo.wrote_odm = true;
                undo.tdps_written = undo.prev_tdps.len();
                if self.shutting_down.load(Ordering::SeqCst) {
                    return self.abort_apply_on_shutdown(undo);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if odm_ok {
                        return self.reconcile_to_latest_committed(undo);
                    }
                    if matches!(
                        self.reconcile_to_latest_committed(undo),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after superseded ODM error");
                    }
                    return ApplyOutcome::Failed;
                }
                if !odm_ok {
                    warn!(
                        profile_id = %profile.id,
                        code,
                        "Profile apply failed: ODM profile write or readback mismatch"
                    );
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
            }

            if has_tdps {
                for (idx, &w) in target_tdps.iter().enumerate() {
                    if self.shutting_down.load(Ordering::SeqCst) {
                        return self.abort_apply_on_shutdown(undo);
                    }
                    if let Some(prev_w) = undo.prev_tdps[idx] {
                        self.record_in_flight_tdp_baseline(tx_id, idx, prev_w);
                    }
                    self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                    let set_ok = self.platform.set_tdp(idx, w).is_ok();
                    self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                    if !undo.wrote_odm {
                        undo.tdps_written = idx + 1;
                    }
                    if self.shutting_down.load(Ordering::SeqCst) {
                        return self.abort_apply_on_shutdown(undo);
                    }
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                        if set_ok {
                            return self.reconcile_to_latest_committed(undo);
                        }
                        if matches!(
                            self.reconcile_to_latest_committed(undo),
                            ApplyOutcome::Failed
                        ) {
                            warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after superseded TDP error");
                        }
                        return ApplyOutcome::Failed;
                    }
                    let readback = set_ok.then(|| self.platform.read_tdp(idx));
                    if !matches!(readback, Some(Ok(actual)) if actual == w) {
                        warn!(
                            profile_id = %profile.id,
                            channel = idx,
                            target_w = w,
                            set_ok,
                            readback = ?readback,
                            "Profile apply failed: TDP write or readback mismatch"
                        );
                        if !self.rollback_tx(undo, Some(start_epoch)) {
                            warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                        }
                        return ApplyOutcome::Failed;
                    }
                }
            }
        }

        let post_phase2_tdp_seq = self.tdp_write_seq.load(Ordering::SeqCst);
        if has_tdps || undo.wrote_odm {
            undo.tdps_written = if undo.wrote_odm {
                undo.prev_tdps.len()
            } else {
                target_tdps.len()
            };
        }

        if self.shutting_down.load(Ordering::SeqCst) {
            return self.abort_apply_on_shutdown(undo);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_to_latest_committed(undo);
        }

        // Phase 2b: CPU TCC offset (`profile.cpu.max_temp_c`, 80..=105 C -> offset 25..=0)
        if let Some(max_temp_c) = committed_profile.cpu.max_temp_c {
            if self.platform.is_available() {
                if let Some(prev_tcc) = undo.prev_tcc_offset {
                    self.record_in_flight_tcc_baseline(tx_id, prev_tcc);
                }
                let offset = 105u8.saturating_sub(max_temp_c);
                match self.set_tcc_offset_tracked(offset) {
                    Ok(()) => {
                        undo.wrote_tcc = true;
                        debug!(
                            profile_id = %profile.id,
                            max_temp_c,
                            offset,
                            "Applied CPU TCC offset"
                        );
                    }
                    Err(PlatformError::Unsupported(reason)) => {
                        debug!(
                            profile_id = %profile.id,
                            max_temp_c,
                            reason,
                            "Skipping CPU TCC offset (unsupported)"
                        );
                    }
                    Err(err) => {
                        if self.shutting_down.load(Ordering::SeqCst) {
                            return self.abort_apply_on_shutdown(undo);
                        }
                        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                            if matches!(
                                self.reconcile_to_latest_committed(undo),
                                ApplyOutcome::Failed
                            ) {
                                warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after TCC error");
                            }
                            return ApplyOutcome::Failed;
                        }
                        warn!(
                            profile_id = %profile.id,
                            max_temp_c,
                            offset,
                            error = %err,
                            "Profile apply failed: set_tcc_offset error"
                        );
                        if !self.rollback_tx(undo, Some(start_epoch)) {
                            warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                        }
                        return ApplyOutcome::Failed;
                    }
                }
            }
        }

        let post_phase2_tcc_seq = self.tcc_write_seq.load(Ordering::SeqCst);

        if self.shutting_down.load(Ordering::SeqCst) {
            return self.abort_apply_on_shutdown(undo);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_to_latest_committed(undo);
        }

        // Phase 2c: Display brightness & Webcam
        if profile.display.use_brightness && self.discover_backlight_device().is_some() {
            if let Some(prev_br) = undo.prev_brightness {
                self.record_in_flight_brightness_baseline(tx_id, prev_br);
            }
            let pre_brightness_seq = self.brightness_write_seq.load(Ordering::SeqCst);
            if !self.set_display_brightness_internal(profile.display.brightness) {
                undo.wrote_brightness =
                    self.brightness_write_seq.load(Ordering::SeqCst) != pre_brightness_seq;
                if self.shutting_down.load(Ordering::SeqCst) {
                    return self.abort_apply_on_shutdown(undo);
                }
                warn!(
                    profile_id = %profile.id,
                    brightness = profile.display.brightness,
                    "Profile apply failed: display brightness write failed"
                );
                if !self.rollback_tx(undo, Some(start_epoch)) {
                    warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                }
                return ApplyOutcome::Failed;
            }
            undo.wrote_brightness = true;
        }
        let post_phase2_brightness_seq = self.brightness_write_seq.load(Ordering::SeqCst);
        if self.shutting_down.load(Ordering::SeqCst) {
            return self.abort_apply_on_shutdown(undo);
        }
        if profile.webcam.use_status && self.webcam_sw_available_impl() {
            if let Some(prev_wc) = undo.prev_webcam {
                self.record_in_flight_webcam_baseline(tx_id, prev_wc);
            }
            if !self.set_webcam_internal(profile.webcam.status) {
                if self.shutting_down.load(Ordering::SeqCst) {
                    return self.abort_apply_on_shutdown(undo);
                }
                warn!(
                    profile_id = %profile.id,
                    status = profile.webcam.status,
                    "Profile apply failed: webcam switch write failed"
                );
                if !self.rollback_tx(undo, Some(start_epoch)) {
                    warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                }
                return ApplyOutcome::Failed;
            }
            undo.wrote_webcam = true;
        }
        let post_phase2_webcam_seq = self.webcam_write_seq.load(Ordering::SeqCst);

        // Phase 2d: Charging settings
        match self.apply_charging_settings_checked(
            &committed_profile,
            Some(start_epoch),
            Some(tx_id),
            super::display_gpu::ChargingSkipMask::default(),
        ) {
            Ok(rb) => {
                undo.charging_rb = Some(rb);
            }
            Err(partial_rb) => {
                undo.charging_rb = Some(*partial_rb);
                if self.shutting_down.load(Ordering::SeqCst) {
                    return self.abort_apply_on_shutdown(undo);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if matches!(
                        self.reconcile_to_latest_committed(undo),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after charging error");
                    }
                    return ApplyOutcome::Failed;
                }
                warn!(
                    profile_id = %profile.id,
                    "Profile apply failed: charging settings write failed"
                );
                if !self.rollback_tx(undo, Some(start_epoch)) {
                    warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                }
                return ApplyOutcome::Failed;
            }
        }
        let post_phase2_charging_seq = self.charging_write_seq.load(Ordering::SeqCst);

        let prev_active_had_ctgp = self
            .read_rw(&self.active_profile)
            .nvidia_ctgp_offset
            .is_some();
        let target_ctgp_offset = committed_profile
            .nvidia_ctgp_offset
            .or_else(|| prev_active_had_ctgp.then_some(0));

        undo.pre_ctgp_commit_seq = self.ctgp_commit_seq.load(Ordering::SeqCst);
        undo.prev_ctgp =
            target_ctgp_offset.and_then(|_| self.snapshot_unmanaged_ctgp_baseline(tx_id));

        if self.shutting_down.load(Ordering::SeqCst) {
            return self.abort_apply_on_shutdown(undo);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_to_latest_committed(undo);
        }

        // Phase 2e: NVIDIA cTGP (also reset to 0 when transitioning Some(X) -> None)
        if let Some(offset) = target_ctgp_offset {
            if !self.is_vendor_unsupported()
                && !ucc_config::is_read_only_preview()
                && self.has_ctgp_controller()
            {
                let mut recorded_baseline = false;
                for attempt in 0..4 {
                    if attempt > 0 {
                        undo.pre_ctgp_commit_seq = self.ctgp_commit_seq.load(Ordering::SeqCst);
                        undo.prev_ctgp = self.snapshot_unmanaged_ctgp_baseline(tx_id);
                    }
                    let Some(base) = undo.prev_ctgp else {
                        break;
                    };
                    if self.record_in_flight_ctgp_baseline(tx_id, base, undo.pre_ctgp_commit_seq) {
                        recorded_baseline = true;
                        break;
                    }
                }
                if !recorded_baseline {
                    if self.shutting_down.load(Ordering::SeqCst) {
                        return self.abort_apply_on_shutdown(undo);
                    }
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                        if matches!(
                            self.reconcile_to_latest_committed(undo),
                            ApplyOutcome::Failed
                        ) {
                            warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after cTGP baseline error");
                        }
                        return ApplyOutcome::Failed;
                    }
                    warn!(
                        profile_id = %profile.id,
                        offset,
                        "Profile apply failed: cTGP baseline unavailable or contended"
                    );
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
                if self.set_nvidia_power_offset_internal(offset) {
                    undo.wrote_ctgp = true;
                } else {
                    undo.wrote_ctgp = undo.prev_ctgp.is_some();
                    if self.shutting_down.load(Ordering::SeqCst) {
                        return self.abort_apply_on_shutdown(undo);
                    }
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                        if matches!(
                            self.reconcile_to_latest_committed(undo),
                            ApplyOutcome::Failed
                        ) {
                            warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after cTGP error");
                        }
                        return ApplyOutcome::Failed;
                    }
                    warn!(
                        profile_id = %profile.id,
                        offset,
                        "Profile apply failed: cTGP offset write failed"
                    );
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
            }
        }
        let post_phase2_ctgp_seq = self.ctgp_write_seq.load(Ordering::SeqCst);

        if self.shutting_down.load(Ordering::SeqCst) {
            return self.abort_apply_on_shutdown(undo);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_to_latest_committed(undo);
        }

        // Phase 2f: NVIDIA Dynamic Boost (0..=25 W, graceful skip on Unsupported)
        if let Some(watts) = committed_profile.nvidia_dynamic_boost_w {
            if !self.is_vendor_unsupported() && !ucc_config::is_read_only_preview() {
                if let Some(prev_db) = undo.prev_dynamic_boost_w {
                    self.record_in_flight_dynamic_boost_baseline(tx_id, prev_db);
                }
                match self.apply_platform_dynamic_boost(watts) {
                    Ok(()) => {
                        undo.wrote_dynamic_boost = true;
                        debug!(
                            profile_id = %profile.id,
                            watts,
                            "Applied NVIDIA Dynamic Boost"
                        );
                    }
                    Err(PlatformError::Unsupported(reason)) => {
                        debug!(
                            profile_id = %profile.id,
                            watts,
                            reason,
                            "Skipping NVIDIA Dynamic Boost (unsupported)"
                        );
                    }
                    Err(err) => {
                        if self.shutting_down.load(Ordering::SeqCst) {
                            return self.abort_apply_on_shutdown(undo);
                        }
                        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                            if matches!(
                                self.reconcile_to_latest_committed(undo),
                                ApplyOutcome::Failed
                            ) {
                                warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after Dynamic Boost error");
                            }
                            return ApplyOutcome::Failed;
                        }
                        warn!(
                            profile_id = %profile.id,
                            watts,
                            error = %err,
                            "Profile apply failed: NVIDIA Dynamic Boost write failed"
                        );
                        if !self.rollback_tx(undo, Some(start_epoch)) {
                            warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                        }
                        return ApplyOutcome::Failed;
                    }
                }
            }
        }

        let post_phase2_dynamic_boost_seq = self.dynamic_boost_write_seq.load(Ordering::SeqCst);

        if self.shutting_down.load(Ordering::SeqCst) {
            return self.abort_apply_on_shutdown(undo);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_to_latest_committed(undo);
        }

        // Phase 2g: Keyboard backlight
        if Self::profile_has_keyboard(&committed_profile) {
            undo.pre_kb_direct_commit_seq = self.kb_direct_commit_seq.load(Ordering::SeqCst);
            match self.apply_profile_keyboard(&committed_profile, Some(tx_id)) {
                Ok((applied, snap)) => {
                    if let Some(s) = snap {
                        undo.prev_kb = Some(s);
                    }
                    undo.wrote_kb = applied;
                }
                Err(snap) => {
                    if let Some(s) = snap {
                        undo.prev_kb = Some(s);
                    }
                    undo.wrote_kb = true;
                    if self.shutting_down.load(Ordering::SeqCst) {
                        return self.abort_apply_on_shutdown(undo);
                    }
                    warn!(
                        profile_id = %profile.id,
                        "Profile apply failed: keyboard backlight hardware write error"
                    );
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
            }
        }
        let post_phase2_kb_seq = self.kb_write_seq.load(Ordering::SeqCst);

        if self.shutting_down.load(Ordering::SeqCst) {
            return self.abort_apply_on_shutdown(undo);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_to_latest_committed(undo);
        }

        // Phase 3: Atomic commit under `hw_reconcile_lock`.
        // NEVER drop `guard` before completing rollback or reconciliation.
        {
            let guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.shutting_down.load(Ordering::SeqCst) {
                return self.abort_apply_on_shutdown_locked(&mut undo, &guard);
            }
            if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                return self.reconcile_to_latest_committed_locked(&mut undo, &guard);
            }

            let has_other_in_flight_tx = self.in_flight_profile_txs.load(Ordering::SeqCst) > 1;
            let mut rewrote_odm_in_phase3 = false;
            if let Some(code) = target_odm_code {
                if self.odm_write_seq.load(Ordering::SeqCst) != post_phase2_odm_seq {
                    let odm_ok = if hw_odm_prev_present
                        && matches!(self.platform.read_perf_profile(), Ok(actual) if actual == code)
                    {
                        true
                    } else {
                        rewrote_odm_in_phase3 = true;
                        odm_write_verified(code, hw_odm_prev_present)
                    };
                    if !odm_ok {
                        warn!(
                            profile_id = %profile.id,
                            code,
                            "Phase 3 ODM re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                        return ApplyOutcome::Failed;
                    }
                }
            } else if has_other_in_flight_tx
                || self.odm_write_seq.load(Ordering::SeqCst) != post_phase2_odm_seq
            {
                if let Some(base_odm) = self.lookup_other_in_flight_odm(tx_id) {
                    let odm_ok = if matches!(self.platform.read_perf_profile(), Ok(actual) if actual == base_odm)
                    {
                        true
                    } else {
                        rewrote_odm_in_phase3 = true;
                        odm_write_verified(base_odm, true)
                    };
                    if !odm_ok {
                        warn!(
                            profile_id = %profile.id,
                            base_odm,
                            "Phase 3 unmanaged ODM baseline restore failed; rolling back under hw_reconcile_lock"
                        );
                        let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                        return ApplyOutcome::Failed;
                    }
                }
            }
            let tdp_dirty = rewrote_odm_in_phase3
                || self.tdp_write_seq.load(Ordering::SeqCst) != post_phase2_tdp_seq;
            let managed_tdp_len = if has_tdps { target_tdps.len() } else { 0 };
            if tdp_dirty && has_tdps {
                for (idx, &target_w) in target_tdps.iter().enumerate() {
                    if !matches!(self.platform.read_tdp(idx), Ok(actual) if actual == target_w)
                        && !self.write_tdp_verified(idx, target_w)
                    {
                        warn!(
                            profile_id = %profile.id,
                            channel = idx,
                            target_w,
                            "Phase 3 TDP re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                        return ApplyOutcome::Failed;
                    }
                }
            }
            if (tdp_dirty || has_other_in_flight_tx)
                && managed_tdp_len < self.capabilities.tdp_channels
            {
                for idx in managed_tdp_len..self.capabilities.tdp_channels {
                    if let Some(base_w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
                        if !matches!(self.platform.read_tdp(idx), Ok(actual) if actual == base_w)
                            && !self.write_tdp_verified(idx, base_w)
                        {
                            warn!(
                                profile_id = %profile.id,
                                channel = idx,
                                base_w,
                                "Phase 3 unmanaged TDP baseline restore failed; rolling back under hw_reconcile_lock"
                            );
                            let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                            return ApplyOutcome::Failed;
                        }
                    }
                }
            }
            if self.charging_write_seq.load(Ordering::SeqCst) != post_phase2_charging_seq {
                // Restore unmanaged baselines first so a competing tx's uncommitted complementary
                // threshold cannot reject this profile's managed threshold; if that order fails
                // (e.g., unmanaged start needs managed end raised first), retry after apply.
                let restored_unmanaged_first =
                    self.restore_unmanaged_charging_baselines(&committed_profile, tx_id);
                match self.apply_charging_settings_checked(
                    &committed_profile,
                    None,
                    Some(tx_id),
                    super::display_gpu::ChargingSkipMask::default(),
                ) {
                    Ok(rb) => {
                        if let Some(ref mut existing) = undo.charging_rb {
                            existing.merge_from(rb);
                        } else {
                            undo.charging_rb = Some(rb);
                        }
                        if !restored_unmanaged_first
                            && !self.restore_unmanaged_charging_baselines(&committed_profile, tx_id)
                        {
                            warn!(
                                profile_id = %profile.id,
                                "Phase 3 unmanaged charging baseline restore failed; rolling back under hw_reconcile_lock"
                            );
                            let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                            return ApplyOutcome::Failed;
                        }
                    }
                    Err(partial_rb) => {
                        if let Some(ref mut existing) = undo.charging_rb {
                            existing.merge_from(*partial_rb);
                        } else {
                            undo.charging_rb = Some(*partial_rb);
                        }
                        warn!(
                            profile_id = %profile.id,
                            "Phase 3 charging re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                        return ApplyOutcome::Failed;
                    }
                }
            } else if has_other_in_flight_tx
                && !self.restore_unmanaged_charging_baselines(&committed_profile, tx_id)
            {
                warn!(
                    profile_id = %profile.id,
                    "Phase 3 unmanaged charging baseline restore failed; rolling back under hw_reconcile_lock"
                );
                let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                return ApplyOutcome::Failed;
            }
            if self.ctgp_write_seq.load(Ordering::SeqCst) != post_phase2_ctgp_seq
                || (has_other_in_flight_tx && target_ctgp_offset.is_none())
            {
                let ctgp_ok = if let Some(offset) = target_ctgp_offset {
                    if !self.is_vendor_unsupported()
                        && !ucc_config::is_read_only_preview()
                        && self.has_ctgp_controller()
                    {
                        self.set_nvidia_power_offset_internal(offset)
                    } else {
                        true
                    }
                } else if !self.is_vendor_unsupported()
                    && !ucc_config::is_read_only_preview()
                    && self.has_ctgp_controller()
                {
                    if let Some(base) = self.lookup_other_in_flight_ctgp(tx_id) {
                        self.restore_ctgp_baseline(Some(base), Some(start_epoch))
                    } else {
                        true
                    }
                } else {
                    true
                };
                if !ctgp_ok {
                    warn!(
                        profile_id = %profile.id,
                        "Phase 3 cTGP re-verification failed; rolling back under hw_reconcile_lock"
                    );
                    let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                    return ApplyOutcome::Failed;
                }
            }
            if self.kb_write_seq.load(Ordering::SeqCst) != post_phase2_kb_seq
                || (has_other_in_flight_tx && !Self::profile_has_keyboard(&committed_profile))
            {
                let kb_ok = if Self::profile_has_keyboard(&committed_profile) {
                    match self.apply_profile_keyboard(&committed_profile, None) {
                        Ok((applied, snap)) => {
                            if undo.prev_kb.is_none() {
                                undo.prev_kb = snap;
                            }
                            if applied {
                                undo.wrote_kb = true;
                            }
                            true
                        }
                        Err(snap) => {
                            if undo.prev_kb.is_none() {
                                undo.prev_kb = snap;
                            }
                            undo.wrote_kb = true;
                            false
                        }
                    }
                } else if let Some(ref kb) = self.lookup_other_in_flight_kb(tx_id) {
                    self.restore_keyboard_rollback(kb, Some(start_epoch))
                } else {
                    true
                };
                if !kb_ok {
                    warn!(
                        profile_id = %profile.id,
                        "Phase 3 keyboard re-verification failed; rolling back under hw_reconcile_lock"
                    );
                    let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                    return ApplyOutcome::Failed;
                }
            }
            if self.cpu_write_seq.load(Ordering::SeqCst) != post_phase1_cpu_seq {
                match self.apply_cpu_settings_deferred_rollback(profile) {
                    Ok(res) => {
                        cpu_fully_applied = res.fully_applied;
                        for (path, prev) in res.rollback {
                            if !undo.cpu_rollback.iter().any(|(p, _)| p == &path) {
                                undo.cpu_rollback.push((path, prev));
                            }
                        }
                    }
                    Err((err, partial_rb)) => {
                        for (path, prev) in partial_rb {
                            if !undo.cpu_rollback.iter().any(|(p, _)| p == &path) {
                                undo.cpu_rollback.push((path, prev));
                            }
                        }
                        warn!(
                            profile_id = %profile.id,
                            error = %err,
                            "Phase 3 CPU re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                        return ApplyOutcome::Failed;
                    }
                }
            }
            if (self.tcc_write_seq.load(Ordering::SeqCst) != post_phase2_tcc_seq
                || (has_other_in_flight_tx && committed_profile.cpu.max_temp_c.is_none()))
                && self.platform.is_available()
            {
                if let Some(max_temp_c) = committed_profile.cpu.max_temp_c {
                    let offset = 105u8.saturating_sub(max_temp_c);
                    match self.set_tcc_offset_tracked(offset) {
                        Ok(()) => {
                            undo.wrote_tcc = true;
                        }
                        Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            warn!(
                                profile_id = %profile.id,
                                offset,
                                error = %err,
                                "Phase 3 TCC offset re-verification failed; rolling back under hw_reconcile_lock"
                            );
                            let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                            return ApplyOutcome::Failed;
                        }
                    }
                } else if let Some(base_tcc) = self.lookup_other_in_flight_tcc(tx_id) {
                    match self.set_tcc_offset_tracked(base_tcc) {
                        Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            warn!(
                                profile_id = %profile.id,
                                base_tcc,
                                error = %err,
                                "Phase 3 unmanaged TCC baseline restore failed; rolling back under hw_reconcile_lock"
                            );
                            let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                            return ApplyOutcome::Failed;
                        }
                    }
                }
            }
            if (self.brightness_write_seq.load(Ordering::SeqCst) != post_phase2_brightness_seq
                || (has_other_in_flight_tx && !profile.display.use_brightness))
                && self.discover_backlight_device().is_some()
            {
                if profile.display.use_brightness {
                    let pre_br_seq = self.brightness_write_seq.load(Ordering::SeqCst);
                    if !self.set_display_brightness_internal(profile.display.brightness) {
                        if self.brightness_write_seq.load(Ordering::SeqCst) != pre_br_seq {
                            undo.wrote_brightness = true;
                        }
                        warn!(
                            profile_id = %profile.id,
                            brightness = profile.display.brightness,
                            "Phase 3 display brightness re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                        return ApplyOutcome::Failed;
                    }
                    undo.wrote_brightness = true;
                } else if let Some(base_br) = self.lookup_other_in_flight_brightness(tx_id) {
                    if !self.set_display_brightness_internal(base_br) {
                        warn!(
                            profile_id = %profile.id,
                            base_br,
                            "Phase 3 unmanaged display brightness baseline restore failed; rolling back under hw_reconcile_lock"
                        );
                        let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                        return ApplyOutcome::Failed;
                    }
                }
            }
            if (self.webcam_write_seq.load(Ordering::SeqCst) != post_phase2_webcam_seq
                || (has_other_in_flight_tx && !profile.webcam.use_status))
                && self.webcam_sw_available_impl()
            {
                if profile.webcam.use_status {
                    if !self.set_webcam_internal(profile.webcam.status) {
                        warn!(
                            profile_id = %profile.id,
                            status = profile.webcam.status,
                            "Phase 3 webcam re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                        return ApplyOutcome::Failed;
                    }
                    undo.wrote_webcam = true;
                } else if let Some(base_wc) = self.lookup_other_in_flight_webcam(tx_id) {
                    if !self.set_webcam_internal(base_wc) {
                        warn!(
                            profile_id = %profile.id,
                            base_wc,
                            "Phase 3 unmanaged webcam baseline restore failed; rolling back under hw_reconcile_lock"
                        );
                        let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                        return ApplyOutcome::Failed;
                    }
                }
            }
            if (self.dynamic_boost_write_seq.load(Ordering::SeqCst)
                != post_phase2_dynamic_boost_seq
                || (has_other_in_flight_tx && committed_profile.nvidia_dynamic_boost_w.is_none()))
                && !self.is_vendor_unsupported()
                && !ucc_config::is_read_only_preview()
            {
                if let Some(watts) = committed_profile.nvidia_dynamic_boost_w {
                    match self.apply_platform_dynamic_boost(watts) {
                        Ok(()) => {
                            undo.wrote_dynamic_boost = true;
                        }
                        Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            warn!(
                                profile_id = %profile.id,
                                watts,
                                error = %err,
                                "Phase 3 NVIDIA Dynamic Boost re-verification failed; rolling back under hw_reconcile_lock"
                            );
                            let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                            return ApplyOutcome::Failed;
                        }
                    }
                } else if let Some(base_db) = self.lookup_other_in_flight_dynamic_boost(tx_id) {
                    match self.apply_platform_dynamic_boost(base_db) {
                        Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            warn!(
                                profile_id = %profile.id,
                                base_db,
                                error = %err,
                                "Phase 3 unmanaged NVIDIA Dynamic Boost baseline restore failed; rolling back under hw_reconcile_lock"
                            );
                            let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                            return ApplyOutcome::Failed;
                        }
                    }
                }
            }

            if self.write_aborted_by_shutdown() {
                return self.abort_apply_on_shutdown_locked(&mut undo, &guard);
            }

            if persist_state_updates.is_some()
                || persist_profile_update.is_some()
                || expected_stored_profile.is_some()
                || delete_profile_id.is_some()
            {
                let mut stale_err = false;
                let txn_res = if persist_state_updates.is_some()
                    || persist_profile_update.is_some()
                    || delete_profile_id.is_some()
                {
                    self.update_settings(|s| {
                        if let Some(expected) = expected_stored_profile {
                            match s.profiles.get(&expected.id) {
                                None => return None,
                                Some(stored) if stored != expected => {
                                    stale_err = true;
                                    return None;
                                }
                                Some(_) => {}
                            }
                        }
                        if let Some((updated_prof, require_existing)) = persist_profile_update {
                            if is_builtin_profile_id(&updated_prof.id)
                                || (require_existing && !s.profiles.contains_key(&updated_prof.id))
                            {
                                return None;
                            }
                            s.profiles
                                .insert(updated_prof.id.clone(), updated_prof.clone());
                        }
                        if let Some(del_id) = delete_profile_id {
                            if is_builtin_profile_id(del_id) || del_id == committed_profile.id {
                                return None;
                            }
                            s.profiles.remove(del_id)?;
                            let fallback_id = default_office_profile().id;
                            for target in s.state_map.values_mut() {
                                if target == del_id {
                                    *target = fallback_id.clone();
                                }
                            }
                        }
                        if let Some(updates) = persist_state_updates {
                            if updates.iter().any(|(_, prof_id)| {
                                !prof_id.is_empty() && !s.profiles.contains_key(prof_id)
                            }) {
                                return None;
                            }
                            for (state_key, prof_id) in updates {
                                if prof_id.is_empty() {
                                    s.state_map.remove(state_key);
                                } else {
                                    s.state_map.insert(state_key.clone(), prof_id.clone());
                                }
                            }
                        }
                        Some(())
                    })
                } else if let Some(expected) = expected_stored_profile {
                    let _mgr = self.lock_mutex(&self.config_manager);
                    let s = self.read_rw(&self.settings);
                    match s.profiles.get(&expected.id) {
                        None => None,
                        Some(stored) if stored != expected => {
                            stale_err = true;
                            None
                        }
                        Some(_) => Some(()),
                    }
                } else {
                    Some(())
                };

                if txn_res.is_none() {
                    let _ = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                    return if stale_err {
                        ApplyOutcome::StaleRevision
                    } else {
                        ApplyOutcome::Failed
                    };
                }
            }

            *self.write_rw(&self.active_profile) = committed_profile.clone();
            self.apply_fan_and_device_state_locked(&committed_profile, false);

            // Atomically update `temp_profile_name` under `hw_reconcile_lock`.
            match &temp_profile_op {
                TempProfileOp::Keep => {}
                TempProfileOp::Clear => {
                    *self.write_rw(&self.temp_profile_name) = None;
                }
                TempProfileOp::Set(id) => {
                    *self.write_rw(&self.temp_profile_name) = Some(id.clone());
                }
            }

            let hw_tdps = (0..self.capabilities.tdp_channels)
                .map(|idx| {
                    if idx < committed_profile.odm_power_limits.len() {
                        let mut inflight = self.lock_mutex(&self.in_flight_tdp_baselines);
                        inflight.retain(|(id, ch, _)| *id == tx_id || *ch != idx);
                        drop(inflight);
                        self.platform.read_tdp(idx).ok()
                    } else {
                        self.snapshot_unmanaged_tdp_baseline(tx_id, idx)
                    }
                })
                .collect();
            let hw_odm = if committed_profile.odm_profile_name.is_some() {
                let mut inflight = self.lock_mutex(&self.in_flight_odm_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                self.platform.read_perf_profile().ok()
            } else {
                self.snapshot_unmanaged_odm_baseline(tx_id)
            };
            let hw_ctgp = if target_ctgp_offset.is_some() {
                let mut inflight = self.lock_mutex(&self.in_flight_ctgp_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                self.read_ctgp_baseline()
            } else {
                self.snapshot_unmanaged_ctgp_baseline(tx_id)
            };
            let hw_kb = if Self::profile_has_keyboard(&committed_profile) {
                let mut inflight = self.lock_mutex(&self.in_flight_kb_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                self.snapshot_keyboard_rollback()
            } else {
                self.snapshot_unmanaged_kb_baseline(tx_id)
            };
            let hw_tcc = if committed_profile.cpu.max_temp_c.is_some() {
                let mut inflight = self.lock_mutex(&self.in_flight_tcc_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                self.platform.read_tcc_offset().ok()
            } else {
                self.snapshot_unmanaged_tcc_baseline(tx_id)
            };
            let hw_brightness = if committed_profile.display.use_brightness {
                let mut inflight = self.lock_mutex(&self.in_flight_brightness_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                self.discover_backlight_device()
                    .map(|_| self.get_display_brightness_impl())
                    .filter(|&b| b >= 0)
            } else {
                self.snapshot_unmanaged_brightness_baseline(tx_id)
            };
            let hw_webcam = if committed_profile.webcam.use_status {
                let mut inflight = self.lock_mutex(&self.in_flight_webcam_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                self.webcam_sw_available_impl()
                    .then(|| self.platform.read_webcam().ok())
                    .flatten()
            } else {
                self.snapshot_unmanaged_webcam_baseline(tx_id)
            };
            let hw_dynamic_boost = if committed_profile.nvidia_dynamic_boost_w.is_some() {
                let mut inflight = self.lock_mutex(&self.in_flight_dynamic_boost_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                self.read_platform_dynamic_boost().ok()
            } else {
                self.snapshot_unmanaged_dynamic_boost_baseline(tx_id)
            };
            let _new_epoch = self
                .profile_commit_epoch
                .fetch_add(1, Ordering::SeqCst)
                .saturating_add(1);
            *self.lock_mutex(&self.latest_committed_profile) = Some(CommittedProfileRecord {
                profile: committed_profile.clone(),
                hw_tdps,
                hw_odm,
                hw_ctgp,
                hw_kb,
                hw_tcc,
                hw_brightness,
                hw_webcam,
                hw_dynamic_boost,
                charging_op_seqs: undo
                    .charging_rb
                    .as_ref()
                    .map(super::display_gpu::ChargingRollback::committed_op_seqs)
                    .unwrap_or_default(),
            });
            self.prune_managed_in_flight_charging_baselines(&committed_profile, tx_id);
            if undo.wrote_odm {
                self.invalidate_nvml_power_caches();
            }
            self.record_committed_charging_for_profile(
                &committed_profile,
                undo.charging_rb.as_ref(),
            );
            let decision = self.current_decision();
            *self.lock_mutex(&self.cpu_policy_applied_rev) = if cpu_fully_applied {
                Some((phase1_pd_rev, phase1_effective))
            } else {
                None
            };
            if persist_state_updates.is_some()
                || (target_state_key.is_some() && matches!(temp_profile_op, TempProfileOp::Clear))
            {
                if let Some(applied_state) = target_state_key {
                    if decision.profile_state.as_str() == applied_state {
                        *self.lock_mutex(&self.last_applied_profile_state) =
                            Some(applied_state.to_string());
                    } else {
                        *self.lock_mutex(&self.last_applied_profile_state) = None;
                    }
                } else {
                    *self.lock_mutex(&self.last_applied_profile_state) =
                        Some(decision.profile_state.as_str().to_string());
                }
            }
            self.set_mode_reapply_pending(false);
            drop(_tx_guard);
        }
        let _ = self.tick_fans_once();
        if emit_signal {
            self.emit_profile_changed(&committed_profile);
        }
        ApplyOutcome::Committed
    }

    /// Reconciles active profile, `PowerDeviceController`, `LightbarController`, and D-Bus signals
    /// with physical power supply and `PowerPolicy` state (`M8-RECHECK-04`, `09`, `M8-PROD-09`).
    pub fn reconcile_power_state(&self, force_apply: bool) {
        let _ = self.reconcile_power_state_checked(force_apply);
    }

    /// Runs power-state reconciliation and returns `true` if a full profile transaction was
    /// applied cleanly (meaning charging and initial fan tick already ran inside the transaction) (`TA-22`).
    pub(super) fn reconcile_power_state_checked(&self, force_apply: bool) -> bool {
        if self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
        {
            return false;
        }
        if self.nvml_ctgp_reapply_pending.load(Ordering::Relaxed) {
            self.reapply_nvml_ctgp_if_pending(None);
        }
        let phys_src = self.detect_physical_power_source();
        let ac_online = matches!(phys_src, ProfileState::Ac | ProfileState::TypeC);
        self.lock_mutex(&self.lid_controller)
            .update_power_source(std::time::Instant::now(), ac_online);

        let policy_state_dec = self.current_decision_state_for(phys_src);
        let state_str = policy_state_dec.profile_state.as_str();
        let effective_mode = policy_state_dec.effective;
        let pd_rev = self.power_devices.revision();

        let (prev_state_was_some, state_changed) = {
            let guard = self.lock_mutex(&self.last_power_state);
            (guard.is_some(), guard.as_deref() != Some(state_str))
        };
        let prev_effective = *self.lock_mutex(&self.last_effective_mode);
        let effective_changed = prev_effective != Some(effective_mode);
        let wc_uses_effective_fallback = policy_state_dec.profile_state == ProfileState::Wc
            && !self
                .read_rw(&self.settings)
                .state_map
                .get("power_wc")
                .is_some_and(|id| !id.is_empty());
        let effective_profile_changed = wc_uses_effective_fallback && effective_changed;
        let has_temp_profile = self.read_rw(&self.temp_profile_name).is_some();
        // Skip periodic 200ms state_map overwrite while a temporary profile override is active
        // and neither the power state changed nor a forced re-apply was requested.
        let profile_pending =
            if has_temp_profile && !state_changed && !effective_profile_changed && !force_apply {
                false
            } else {
                force_apply
                    || state_changed
                    || effective_profile_changed
                    || self.lock_mutex(&self.last_applied_profile_state).as_deref()
                        != Some(state_str)
            };
        let wc_connected = policy_state_dec.water_cooler_connected;
        let (prev_policy_was_some, policy_json_to_commit) = {
            let prev_guard = self.lock_mutex(&self.last_policy_json);
            let prev_was_some = prev_guard.is_some();
            let needs_serialize = state_changed
                || effective_changed
                || !prev_guard.as_deref().is_some_and(|prev| {
                    policy_json_matches_meta(
                        prev,
                        phys_src.mode_name(),
                        policy_state_dec.revision,
                        wc_connected,
                    )
                });
            if needs_serialize {
                let prev_clone = prev_guard.clone();
                drop(prev_guard);
                let next_json = self.current_decision_for(phys_src).status.to_string();
                if prev_clone.as_deref() != Some(next_json.as_str()) {
                    (prev_was_some, Some(next_json))
                } else {
                    (prev_was_some, None)
                }
            } else {
                (prev_was_some, None)
            }
        };
        let prev_pd_rev = *self.lock_mutex(&self.last_power_device_revision);
        let pd_changed = prev_pd_rev != Some(pd_rev);
        if force_apply {
            *self.lock_mutex(&self.reconcile_backoff) = None;
        } else {
            let mut slot = self.lock_mutex(&self.reconcile_backoff);
            if slot
                .as_ref()
                .is_some_and(|e| e.state_key != state_str || e.effective_mode != effective_mode)
            {
                *slot = None;
            }
        }

        let mut applied_profile_now = false;
        if profile_pending {
            let temp_op = if state_changed || effective_profile_changed || force_apply {
                TempProfileOp::Clear
            } else {
                TempProfileOp::Keep
            };
            for _ in 0..3 {
                if self.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                let dec = self.current_decision_state_for(self.detect_physical_power_source());
                let apply_state = dec.profile_state.as_str().to_string();
                let phys_fallback = dec.effective.as_str().to_string();
                let (target_profile, expected_stored) = {
                    let matched = {
                        let s = self.read_rw(&self.settings);
                        s.get_active_profile_for_mode_with_fallback(
                            &apply_state,
                            Some(&phys_fallback),
                        )
                        .cloned()
                    };
                    match matched {
                        Some(p) => (p.clone(), Some(p)),
                        None => {
                            let cur = self.read_rw(&self.active_profile).clone();
                            let known = self.read_rw(&self.settings).profiles.contains_key(&cur.id);
                            if known {
                                (cur, None)
                            } else {
                                (default_high_performance_profile(), None)
                            }
                        }
                    }
                };
                if !force_apply {
                    let now = Instant::now();
                    let cur_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                    let mut slot = self.lock_mutex(&self.reconcile_backoff);
                    if let Some(entry) = slot.as_ref() {
                        if entry.state_key == apply_state
                            && entry.effective_mode == dec.effective
                            && entry.commit_epoch == cur_epoch
                            && entry.failed_profile == target_profile
                        {
                            if now < entry.next_retry_at {
                                break;
                            }
                        } else {
                            *slot = None;
                        }
                    }
                }
                match self.apply_profile_internal(
                    &target_profile,
                    prev_state_was_some || state_changed || effective_profile_changed,
                    None,
                    None,
                    None,
                    expected_stored.as_ref(),
                    temp_op.clone(),
                ) {
                    ApplyOutcome::Committed => {
                        *self.lock_mutex(&self.reconcile_backoff) = None;
                        let dec_now =
                            self.current_decision_state_for(self.detect_physical_power_source());
                        let decision_matches = dec_now.profile_state.as_str() == apply_state;
                        let stored_matches = {
                            let phys_now = dec_now.effective.as_str();
                            let s = self.read_rw(&self.settings);
                            let cur_mapped = s.get_active_profile_for_mode_with_fallback(
                                &apply_state,
                                Some(phys_now),
                            );
                            match expected_stored.as_ref() {
                                Some(exp) => cur_mapped.is_some_and(|cur| cur == exp),
                                None => cur_mapped.is_none(),
                            }
                        };
                        if decision_matches && stored_matches {
                            *self.lock_mutex(&self.last_applied_profile_state) = Some(apply_state);
                            applied_profile_now = true;
                            break;
                        }
                        *self.lock_mutex(&self.last_applied_profile_state) = None;
                        self.set_mode_reapply_pending(true);
                    }
                    ApplyOutcome::SupersededReconciled => {
                        *self.lock_mutex(&self.reconcile_backoff) = None;
                        applied_profile_now = true;
                        break;
                    }
                    ApplyOutcome::StaleRevision => {
                        *self.lock_mutex(&self.last_applied_profile_state) = None;
                        self.set_mode_reapply_pending(true);
                    }
                    ApplyOutcome::Failed => {
                        *self.lock_mutex(&self.last_applied_profile_state) = None;
                        self.set_mode_reapply_pending(true);
                        let cur_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                        let mut slot = self.lock_mutex(&self.reconcile_backoff);
                        let prev_failures = slot
                            .as_ref()
                            .filter(|e| {
                                e.state_key == apply_state
                                    && e.effective_mode == dec.effective
                                    && e.commit_epoch == cur_epoch
                                    && e.failed_profile == target_profile
                            })
                            .map_or(0, |e| e.consecutive_failures);
                        let failures = prev_failures.saturating_add(1);
                        let backoff_ms = if failures <= 1 {
                            0
                        } else {
                            let shift = failures.saturating_sub(2).min(5);
                            (RECONCILE_FAIL_BASE_BACKOFF_MS << shift)
                                .min(RECONCILE_FAIL_MAX_BACKOFF_MS)
                        };
                        *slot = Some(ReconcileFailureBackoff {
                            consecutive_failures: failures,
                            next_retry_at: Instant::now() + Duration::from_millis(backoff_ms),
                            state_key: apply_state,
                            effective_mode: dec.effective,
                            commit_epoch: cur_epoch,
                            failed_profile: target_profile,
                        });
                        break;
                    }
                }
            }
        }

        if self.shutting_down.load(Ordering::SeqCst) {
            return applied_profile_now;
        }

        let defer_temp_transition_side_effects = profile_pending
            && !applied_profile_now
            && has_temp_profile
            && (state_changed || effective_profile_changed);
        let effective_changed_for_side_effects =
            effective_changed && !defer_temp_transition_side_effects;
        // Re-check whether physical power source, water cooler connection, or power policy
        // changed while the slow profile apply loop ran so a slower reconcile cannot overwrite
        // a newer state or emit stale signals (`V6-03`).
        let snapshot_still_current = !profile_pending
            || (self.detect_physical_power_source() == phys_src
                && self.water_cooler_connected.load(Ordering::SeqCst) == wc_connected
                && self.read_rw(&self.power_policy).revision() == policy_state_dec.revision);
        if !snapshot_still_current {
            return applied_profile_now;
        }

        let state_changed_for_side_effects = state_changed && !defer_temp_transition_side_effects;
        let side_effect_mode = if defer_temp_transition_side_effects {
            prev_effective.unwrap_or(effective_mode)
        } else {
            effective_mode
        };

        if force_apply || effective_changed_for_side_effects {
            let lb_mode = match side_effect_mode {
                ProfileState::Ac | ProfileState::Wc => LightbarPowerMode::Ac,
                ProfileState::TypeC => LightbarPowerMode::TypeC,
                ProfileState::Bat => LightbarPowerMode::Bat,
            };
            let mut lb = self.lock_mutex(&self.lightbar_ctrl);
            if self.write_aborted_by_shutdown() {
                self.lightbar_animating.store(false, Ordering::SeqCst);
            } else {
                lb.set_power_mode(lb_mode);
            }
        }
        if !defer_temp_transition_side_effects && (force_apply || effective_changed) {
            *self.lock_mutex(&self.last_effective_mode) = Some(effective_mode);
        }

        if state_changed_for_side_effects {
            *self.lock_mutex(&self.last_power_state) = Some(state_str.to_string());
            if prev_state_was_some {
                self.emit_signal(DbusSignalEvent::PowerStateChanged {
                    state: state_str.to_string(),
                });
            }
        }

        let cpu_overlay_pending =
            *self.lock_mutex(&self.cpu_policy_applied_rev) != Some((pd_rev, side_effect_mode));
        if force_apply || effective_changed_for_side_effects || pd_changed || cpu_overlay_pending {
            if (force_apply || effective_changed_for_side_effects || pd_changed)
                && !self.write_aborted_by_shutdown()
            {
                self.power_devices.apply(side_effect_mode.mode_name());
                *self.lock_mutex(&self.last_power_device_revision) = Some(pd_rev);
                if prev_pd_rev.is_some() && (pd_changed || effective_changed_for_side_effects) {
                    self.emit_signal(DbusSignalEvent::PowerDeviceStatusChanged {
                        json: self.power_devices.status().to_string(),
                    });
                }
            }
            if !applied_profile_now || cpu_overlay_pending {
                if self.shutting_down.load(Ordering::SeqCst)
                    || self.in_flight_profile_txs.load(Ordering::SeqCst) > 0
                {
                    return applied_profile_now;
                }
                let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                if self.shutting_down.load(Ordering::SeqCst)
                    || self.in_flight_profile_txs.load(Ordering::SeqCst) > 0
                {
                    return applied_profile_now;
                }
                let latest_pd_rev = self.power_devices.revision();
                if latest_pd_rev == pd_rev
                    && *self.lock_mutex(&self.cpu_policy_applied_rev)
                        != Some((pd_rev, side_effect_mode))
                {
                    let current_active = self.read_rw(&self.active_profile).clone();
                    match self.apply_cpu_settings(&current_active) {
                        Ok(res) if res.fully_applied => {
                            *self.lock_mutex(&self.cpu_policy_applied_rev) =
                                Some((pd_rev, side_effect_mode));
                        }
                        _ => {
                            *self.lock_mutex(&self.cpu_policy_applied_rev) = None;
                        }
                    }
                }
            }
        }

        if let Some(policy_json) = policy_json_to_commit {
            let policy_guard = self.read_rw(&self.power_policy);
            if policy_guard.revision() == policy_state_dec.revision
                && self.water_cooler_connected.load(Ordering::SeqCst) == wc_connected
                && self.detect_physical_power_source() == phys_src
            {
                *self.lock_mutex(&self.last_policy_json) = Some(policy_json.clone());
                drop(policy_guard);
                if prev_policy_was_some {
                    self.emit_signal(DbusSignalEvent::PowerPolicyChanged { json: policy_json });
                }
            }
        }
        applied_profile_now
    }

    fn sync_saved_profile_wc_flag(&self, wc_on: bool, prev_enabled: bool) {
        let mut new_enabled = prev_enabled;
        let committed = self.update_settings_with_commit(
            |s| {
                s.water_cooler_enabled = Some(wc_on);
                Some(())
            },
            || {
                self.water_cooler_user_disabled
                    .store(!wc_on, Ordering::SeqCst);
                new_enabled = if self.water_cooler_available.load(Ordering::SeqCst) {
                    self.water_cooler_enabled.store(wc_on, Ordering::SeqCst);
                    wc_on
                } else {
                    self.water_cooler_enabled.load(Ordering::SeqCst)
                };
            },
        );
        if committed.is_some() && new_enabled != prev_enabled {
            self.emit_signal(DbusSignalEvent::WaterCoolerStatusChanged {
                status: if new_enabled { "enabled" } else { "disabled" }.to_string(),
            });
        }
    }

    pub(super) fn persist_or_reapply_custom_profile(
        &self,
        profile_json: &str,
        require_existing: bool,
    ) -> bool {
        if ucc_config::is_read_only_preview()
            || self.shutting_down.load(Ordering::SeqCst)
            || profile_json.len() > MAX_PROFILE_JSON_BYTES
        {
            return false;
        }
        let Ok(mut prof) = serde_json::from_str::<UccProfile>(profile_json) else {
            return false;
        };
        if !require_existing && prof.id.trim().is_empty() {
            let seq = self.next_custom_profile_seq.fetch_add(1, Ordering::SeqCst) + 1;
            prof.id = format!("custom_{}_{}", unix_ms(), seq);
        }
        if prof.id.trim().is_empty()
            || is_builtin_profile_id(&prof.id)
            || is_builtin_profile_name(&prof.name)
            || prof.validate().is_err()
        {
            return false;
        }
        {
            let settings = self.read_rw(&self.settings);
            if require_existing && !settings.profiles.contains_key(&prof.id) {
                return false;
            }
            if !settings.profiles.contains_key(&prof.id) {
                let custom_count = settings
                    .profiles
                    .keys()
                    .filter(|id| !is_builtin_profile_id(id))
                    .count();
                if custom_count >= MAX_CUSTOM_PROFILES {
                    return false;
                }
            }
        }

        for _attempt in 0..4 {
            if self.shutting_down.load(Ordering::SeqCst) {
                return false;
            }
            if self.read_rw(&self.active_profile).id == prof.id {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return false;
                };
                if self.read_rw(&self.active_profile).id == prof.id {
                    let prev_stored_wc = self
                        .read_rw(&self.settings)
                        .profiles
                        .get(&prof.id)
                        .map(|p| p.fan.enable_water_cooler);
                    let prev_wc_enabled = self.water_cooler_enabled.load(Ordering::SeqCst);
                    match self.apply_profile_internal(
                        &prof,
                        true,
                        None,
                        None,
                        Some((&prof, require_existing)),
                        None,
                        TempProfileOp::Keep,
                    ) {
                        ApplyOutcome::Committed => {
                            // Only allow false -> true water-cooler enablement here; disabling
                            // an active water cooler must go through EnableWaterCooler(false)
                            // under ManageHardware privilege.
                            if prof.fan.enable_water_cooler && prev_stored_wc != Some(true) {
                                self.sync_saved_profile_wc_flag(true, prev_wc_enabled);
                            }
                            return true;
                        }
                        ApplyOutcome::SupersededReconciled => continue,
                        ApplyOutcome::StaleRevision | ApplyOutcome::Failed => return false,
                    }
                }
            }

            let _guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.shutting_down.load(Ordering::SeqCst) {
                return false;
            }
            if self.read_rw(&self.active_profile).id == prof.id {
                continue;
            }
            return self
                .update_settings(|s| {
                    if require_existing && !s.profiles.contains_key(&prof.id) {
                        return None;
                    }
                    if !s.profiles.contains_key(&prof.id) {
                        let custom_count = s
                            .profiles
                            .keys()
                            .filter(|id| !is_builtin_profile_id(id))
                            .count();
                        if custom_count >= MAX_CUSTOM_PROFILES {
                            return None;
                        }
                    }
                    s.profiles.insert(prof.id.clone(), prof.clone());
                    Some(())
                })
                .is_some();
        }
        false
    }

    pub(super) fn delete_custom_profile_impl(&self, profile_id: &str) -> bool {
        if ucc_config::is_read_only_preview() || self.shutting_down.load(Ordering::SeqCst) {
            return false;
        }
        if is_builtin_profile_id(profile_id) {
            return false;
        }
        let fallback_id = default_office_profile().id;

        for _attempt in 0..4 {
            if self.shutting_down.load(Ordering::SeqCst) {
                return false;
            }
            let prev_active = self.read_rw(&self.active_profile).clone();
            if prev_active.id == profile_id {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return false;
                };
                if !self
                    .read_rw(&self.settings)
                    .profiles
                    .contains_key(profile_id)
                {
                    return false;
                }
                let decision = self.current_decision();
                let apply_state = decision.profile_state.as_str().to_string();
                let fallback_profile = {
                    let mut sim = self.read_rw(&self.settings).clone();
                    sim.profiles.remove(profile_id);
                    for target in sim.state_map.values_mut() {
                        if target == profile_id {
                            *target = fallback_id.clone();
                        }
                    }
                    sim.get_active_profile_for_mode(&apply_state)
                        .cloned()
                        .unwrap_or_else(default_office_profile)
                };
                match self.apply_profile_txn(
                    &fallback_profile,
                    true,
                    None,
                    Some(&apply_state),
                    None,
                    None,
                    Some(profile_id),
                    TempProfileOp::Clear,
                ) {
                    ApplyOutcome::Committed => {
                        if !prev_active.odm_power_limits.is_empty()
                            && fallback_profile.odm_power_limits.is_empty()
                            && self.platform.is_available()
                        {
                            let _guard = self.lock_mutex(&self.hw_reconcile_lock);
                            if self.write_aborted_by_shutdown() {
                                return true;
                            }
                            if self.read_rw(&self.active_profile).id == fallback_profile.id {
                                let init_tdps = self.lock_mutex(&self.initial_tdp_defaults).clone();
                                let channels = prev_active
                                    .odm_power_limits
                                    .len()
                                    .min(self.capabilities.tdp_channels);
                                let mut updated_any = false;
                                for idx in 0..channels {
                                    if self.write_aborted_by_shutdown() {
                                        return true;
                                    }
                                    let fallback_w = init_tdps
                                        .as_ref()
                                        .and_then(|v| v.get(idx).copied().flatten())
                                        .or_else(|| {
                                            self.platform
                                                .read_tdp_limits(idx)
                                                .ok()
                                                .map(|(_, max)| max)
                                        });
                                    if let Some(default_w) = fallback_w {
                                        if self.write_tdp_verified(idx, default_w) {
                                            updated_any = true;
                                        } else {
                                            warn!(
                                                channel = idx,
                                                default_w,
                                                "delete_custom_profile_impl: failed restoring default TDP"
                                            );
                                        }
                                    }
                                }
                                if updated_any {
                                    let refreshed_tdps: Vec<Option<i32>> =
                                        (0..self.capabilities.tdp_channels)
                                            .map(|idx| self.platform.read_tdp(idx).ok())
                                            .collect();
                                    let mut latest =
                                        self.lock_mutex(&self.latest_committed_profile);
                                    if let Some(ref mut rec) = *latest {
                                        if rec.profile.id == fallback_profile.id {
                                            rec.hw_tdps = refreshed_tdps;
                                        }
                                    }
                                }
                            }
                        }
                        return true;
                    }
                    ApplyOutcome::StaleRevision | ApplyOutcome::SupersededReconciled => continue,
                    ApplyOutcome::Failed => return false,
                }
            }

            let _guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.shutting_down.load(Ordering::SeqCst) {
                return false;
            }
            if self.read_rw(&self.active_profile).id == profile_id {
                continue;
            }
            let deleted = self
                .update_settings(|s| {
                    s.profiles.remove(profile_id)?;
                    for target in s.state_map.values_mut() {
                        if target == profile_id {
                            *target = fallback_id.clone();
                        }
                    }
                    Some(())
                })
                .is_some();
            if deleted {
                let mut temp = self.write_rw(&self.temp_profile_name);
                if temp.as_deref() == Some(profile_id) {
                    *temp = None;
                }
            }
            return deleted;
        }
        false
    }
}
