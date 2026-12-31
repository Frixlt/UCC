// SPDX-License-Identifier: GPL-3.0-or-later

//! Battery charging thresholds, charge type/profile/priority, rollback, and concurrent commit reconciliation (`ISSUE-08`, `ISSUE-24`).

use super::LiveUccdBackend;
use super::{ChargingFieldInFlightGuard, ChargingFieldSeq};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use ucc_core::{
    UccProfile, CHARGE_END_THRESHOLD_MAX, CHARGE_END_THRESHOLD_MIN, CHARGE_START_THRESHOLD_MAX,
    CHARGE_START_THRESHOLD_MIN,
};

struct ChargingWriteSeqGuard<'a>(&'a std::sync::atomic::AtomicU64);

impl Drop for ChargingWriteSeqGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Copy)]
enum InFlightChargingBaselineKind {
    StartThreshold,
    EndThreshold,
    ChargeType,
    ChargingProfile,
    ChargingPriority,
}

struct InFlightChargingBaselineGuard<'a> {
    backend: &'a LiveUccdBackend,
    kind: InFlightChargingBaselineKind,
    seq: u64,
}

impl Drop for InFlightChargingBaselineGuard<'_> {
    fn drop(&mut self) {
        let mut baselines = self
            .backend
            .lock_mutex(&self.backend.in_flight_charging_baselines);
        match self.kind {
            InFlightChargingBaselineKind::StartThreshold => {
                baselines.start_threshold.retain(|(s, _)| *s != self.seq);
            }
            InFlightChargingBaselineKind::EndThreshold => {
                baselines.end_threshold.retain(|(s, _)| *s != self.seq);
            }
            InFlightChargingBaselineKind::ChargeType => {
                baselines.charge_type.retain(|(s, _)| *s != self.seq);
            }
            InFlightChargingBaselineKind::ChargingProfile => {
                baselines.charging_profile.retain(|(s, _)| *s != self.seq);
            }
            InFlightChargingBaselineKind::ChargingPriority => {
                baselines.charging_priority.retain(|(s, _)| *s != self.seq);
            }
        }
        drop(baselines);
        self.backend
            .charging_write_seq
            .fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ChargingTokenKind {
    ChargeType,
    ChargingProfile,
    ChargingPriority,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ChargingRollback {
    bat_dir: Option<PathBuf>,
    prev_start: Option<String>,
    wrote_start: bool,
    prev_end: Option<String>,
    wrote_end: bool,
    prev_type: Option<String>,
    wrote_type: bool,
    profile_path: Option<PathBuf>,
    prev_profile: Option<String>,
    wrote_profile: bool,
    priority_path: Option<PathBuf>,
    prev_priority: Option<String>,
    wrote_priority: bool,
    start_op_seq: Option<u64>,
    end_op_seq: Option<u64>,
    type_op_seq: Option<u64>,
    profile_op_seq: Option<u64>,
    priority_op_seq: Option<u64>,
    pub(crate) own_write_seq_bumps: u64,
}

impl ChargingRollback {
    /// Merges a later Phase 3 rollback into an earlier Phase 2d rollback, preserving
    /// original baseline values and `wrote_*` flags for fields already written earlier.
    pub(crate) fn merge_from(&mut self, later: ChargingRollback) {
        if self.bat_dir.is_none() {
            self.bat_dir = later.bat_dir;
        }
        if !self.wrote_start && later.wrote_start {
            self.wrote_start = true;
            self.prev_start = later.prev_start;
        }
        if !self.wrote_end && later.wrote_end {
            self.wrote_end = true;
            self.prev_end = later.prev_end;
        }
        if !self.wrote_type && later.wrote_type {
            self.wrote_type = true;
            self.prev_type = later.prev_type;
        }
        if !self.wrote_profile && later.wrote_profile {
            self.wrote_profile = true;
            self.profile_path = later.profile_path;
            self.prev_profile = later.prev_profile;
        }
        if !self.wrote_priority && later.wrote_priority {
            self.wrote_priority = true;
            self.priority_path = later.priority_path;
            self.prev_priority = later.prev_priority;
        }
        self.start_op_seq = later.start_op_seq.or(self.start_op_seq);
        self.end_op_seq = later.end_op_seq.or(self.end_op_seq);
        self.type_op_seq = later.type_op_seq.or(self.type_op_seq);
        self.profile_op_seq = later.profile_op_seq.or(self.profile_op_seq);
        self.priority_op_seq = later.priority_op_seq.or(self.priority_op_seq);
        self.own_write_seq_bumps = self
            .own_write_seq_bumps
            .wrapping_add(later.own_write_seq_bumps);
    }
    pub(super) fn committed_op_seqs(&self) -> super::CommittedChargingOpSeqs {
        super::CommittedChargingOpSeqs {
            start: self.start_op_seq.unwrap_or(0),
            end: self.end_op_seq.unwrap_or(0),
            charge_type: self.type_op_seq.unwrap_or(0),
            profile: self.profile_op_seq.unwrap_or(0),
            priority: self.priority_op_seq.unwrap_or(0),
        }
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct ChargingSkipMask {
    pub(super) start: bool,
    pub(super) end: bool,
    pub(super) charge_type: bool,
    pub(super) profile: bool,
    pub(super) priority: bool,
}

impl LiveUccdBackend {
    pub(super) fn charging_profile_paths(&self) -> Option<(PathBuf, PathBuf)> {
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return None;
        }
        let base = self
            .sys_root
            .join("sys/devices/platform/tuxedo_keyboard/charging_profile");
        let avail = base.join("charging_profiles_available");
        let current = base.join("charging_profile");
        if self.sysfs.exists(&avail) && self.sysfs.exists(&current) {
            Some((avail, current))
        } else {
            None
        }
    }
    pub(super) fn charging_priority_paths(&self) -> Option<(PathBuf, PathBuf)> {
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return None;
        }
        let base = self
            .sys_root
            .join("sys/devices/platform/tuxedo_keyboard/charging_priority");
        for (avail_name, cur_name) in [
            ("charging_prios_available", "charging_prio"),
            ("charging_priorities_available", "charging_priority"),
        ] {
            let avail = base.join(avail_name);
            let current = base.join(cur_name);
            if self.sysfs.exists(&avail) && self.sysfs.exists(&current) {
                return Some((avail, current));
            }
        }
        None
    }
    pub(super) fn discover_battery_dir(&self) -> Option<PathBuf> {
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return None;
        }
        let ps_dir = self.sys_root.join("sys/class/power_supply");
        let Ok(mut entries) = self.sysfs.read_dir(&ps_dir) else {
            return None;
        };
        entries.sort();
        let mut fallback: Option<PathBuf> = None;
        let mut fallback_present_other: Option<PathBuf> = None;
        let mut fallback_bat: Option<PathBuf> = None;
        let mut fallback_present_bat: Option<PathBuf> = None;
        for entry in entries {
            let is_device_scope = self
                .sysfs
                .read(&entry.join("scope"))
                .is_ok_and(|s| s.trim().eq_ignore_ascii_case("device"));
            if is_device_scope {
                continue;
            }
            let is_bat_name = entry
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("BAT"));
            let is_battery_type = is_bat_name
                || self
                    .sysfs
                    .read(&entry.join("type"))
                    .is_ok_and(|t| t.trim() == "Battery");
            if !is_battery_type {
                continue;
            }
            let is_present = self
                .sysfs
                .read(&entry.join("present"))
                .map(|p| p.trim() != "0")
                .unwrap_or(true);
            let has_charge_ctrl = self
                .sysfs
                .exists(&entry.join("charge_control_end_threshold"))
                || self
                    .sysfs
                    .exists(&entry.join("charge_control_start_threshold"))
                || self.sysfs.exists(&entry.join("charge_behaviour"));
            if is_present && has_charge_ctrl {
                return Some(entry);
            }
            if is_bat_name {
                if is_present && fallback_present_bat.is_none() {
                    fallback_present_bat = Some(entry);
                } else if fallback_bat.is_none() {
                    fallback_bat = Some(entry);
                }
            } else if is_present {
                if fallback_present_other.is_none() {
                    fallback_present_other = Some(entry);
                }
            } else if fallback.is_none() {
                fallback = Some(entry);
            }
        }
        fallback_present_bat
            .or(fallback_present_other)
            .or(fallback_bat)
            .or(fallback)
    }
    pub(super) fn write_charging_u8_checked_with_seq(
        &self,
        path: &Path,
        val: u8,
        allow_during_shutdown_rollback: bool,
    ) -> (bool, Option<u64>) {
        let aborted = || {
            (if allow_during_shutdown_rollback {
                self.shutdown_wait_expired.load(Ordering::SeqCst)
            } else {
                self.write_aborted_by_shutdown()
            }) || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if aborted() {
            return (false, None);
        }
        let pre_write_seq = self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
        let _write_seq_guard = ChargingWriteSeqGuard(&self.charging_write_seq);
        let res = self.sysfs.write(path, &val.to_string());
        drop(_write_seq_guard);
        if res.is_err() || aborted() {
            return (false, Some(pre_write_seq));
        }
        let ok = matches!(
            self.sysfs.read(path).ok().and_then(|s| s.trim().parse::<u8>().ok()),
            Some(actual) if actual == val
        );
        (ok, Some(pre_write_seq))
    }
    pub(super) fn write_charging_u8_checked(
        &self,
        path: &Path,
        val: u8,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        self.write_charging_u8_checked_with_seq(path, val, allow_during_shutdown_rollback)
            .0
    }
    pub(super) fn parse_active_charging_token(raw: &str) -> Option<&str> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(tok) = trimmed
            .split_whitespace()
            .find(|t| t.starts_with('[') && t.ends_with(']') && t.len() >= 2)
        {
            return Some(&tok[1..tok.len() - 1]);
        }
        if !trimmed.contains(char::is_whitespace) {
            return Some(trimmed);
        }
        None
    }
    pub(super) fn active_bracket_token(&self, path: &Path) -> Option<String> {
        let raw = self.sysfs.read(path).ok()?;
        Self::parse_active_charging_token(&raw).map(str::to_string)
    }
    pub(super) fn write_charging_token_checked_with_seq(
        &self,
        path: &Path,
        token: &str,
        allow_during_shutdown_rollback: bool,
    ) -> (bool, Option<u64>) {
        let aborted = || {
            (if allow_during_shutdown_rollback {
                self.shutdown_wait_expired.load(Ordering::SeqCst)
            } else {
                self.write_aborted_by_shutdown()
            }) || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if aborted() {
            return (false, None);
        }
        let target = token.trim();
        let pre_write_seq = self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
        let _write_seq_guard = ChargingWriteSeqGuard(&self.charging_write_seq);
        let res = self.sysfs.write(path, target);
        drop(_write_seq_guard);
        if res.is_err() || aborted() {
            return (false, Some(pre_write_seq));
        }
        let Ok(raw) = self.sysfs.read(path) else {
            return (false, Some(pre_write_seq));
        };
        (
            Self::parse_active_charging_token(&raw) == Some(target),
            Some(pre_write_seq),
        )
    }
    pub(super) fn write_charging_token_checked(
        &self,
        path: &Path,
        token: &str,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        self.write_charging_token_checked_with_seq(path, token, allow_during_shutdown_rollback)
            .0
    }
    pub(super) fn restore_charging_rollback(
        &self,
        rb: &ChargingRollback,
        start_epoch: Option<u64>,
    ) -> bool {
        let superseded =
            || start_epoch.is_some_and(|e| self.profile_commit_epoch.load(Ordering::SeqCst) != e);
        if self.shutdown_wait_expired.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || superseded()
        {
            return false;
        }
        let committed = self.lock_mutex(&self.charging_commit_state).clone();
        let mut ok = true;
        if let Some(ref bat) = rb.bat_dir {
            let start_path = bat.join("charge_control_start_threshold");
            let end_path = bat.join("charge_control_end_threshold");
            let prev_start_raw = rb
                .prev_start
                .as_deref()
                .and_then(|s| s.trim().parse::<u8>().ok());
            let prev_end_raw = rb
                .prev_end
                .as_deref()
                .and_then(|s| s.trim().parse::<u8>().ok());
            let (prev_start_u8, prev_end_u8) = match (
                committed.start_threshold,
                committed.end_threshold,
                prev_start_raw,
                prev_end_raw,
            ) {
                (Some(cs), Some(ce), _, _) if cs < ce => (Some(cs), Some(ce)),
                (Some(cs), None, _, Some(re)) if cs < re => (Some(cs), Some(re)),
                (None, Some(ce), Some(rs), _) if rs < ce => (Some(rs), Some(ce)),
                (Some(_), _, Some(rs), Some(re)) if rs < re => (Some(rs), Some(re)),
                (_, Some(_), Some(rs), Some(re)) if rs < re => (Some(rs), Some(re)),
                _ => (
                    committed.start_threshold.or(prev_start_raw),
                    committed.end_threshold.or(prev_end_raw),
                ),
            };
            if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice) {
                if rb.wrote_start || rb.wrote_end || rb.wrote_type {
                    ok = false;
                }
            } else {
                let cur_end = self
                    .sysfs
                    .read(&end_path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u8>().ok());
                let restore_end_first =
                    matches!((prev_start_u8, cur_end), (Some(ps), Some(ce)) if ps >= ce);

                if restore_end_first {
                    if rb.wrote_end {
                        if superseded() {
                            ok = false;
                        } else if let Some(val) = prev_end_u8 {
                            if !self.write_charging_u8_checked(&end_path, val, true) {
                                ok = false;
                            }
                        }
                    }
                    if rb.wrote_start {
                        if superseded() {
                            ok = false;
                        } else if let Some(val) = prev_start_u8 {
                            if !self.write_charging_u8_checked(&start_path, val, true) {
                                ok = false;
                            }
                        }
                    }
                } else {
                    if rb.wrote_start {
                        if superseded() {
                            ok = false;
                        } else if let Some(val) = prev_start_u8 {
                            if !self.write_charging_u8_checked(&start_path, val, true) {
                                ok = false;
                            }
                        }
                    }
                    if rb.wrote_end {
                        if superseded() {
                            ok = false;
                        } else if let Some(val) = prev_end_u8 {
                            if !self.write_charging_u8_checked(&end_path, val, true) {
                                ok = false;
                            }
                        }
                    }
                }

                if rb.wrote_type {
                    if superseded() {
                        ok = false;
                    } else if let Some(prev_ct) =
                        committed.charge_type.as_deref().or(rb.prev_type.as_deref())
                    {
                        if !self.write_charging_token_checked(
                            &bat.join("charge_type"),
                            prev_ct,
                            true,
                        ) {
                            ok = false;
                        }
                    }
                }
            }
        }
        if rb.wrote_profile {
            if superseded() {
                ok = false;
            } else {
                let prev_prof = committed
                    .charging_profile
                    .as_deref()
                    .or(rb.prev_profile.as_deref());
                if let (Some(ref p), Some(prev)) = (&rb.profile_path, prev_prof) {
                    if !self.write_charging_token_checked(p, prev, true) {
                        ok = false;
                    }
                } else if rb.profile_path.is_none() {
                    if let Some(prev) = prev_prof {
                        if self.shutdown_wait_expired.load(Ordering::SeqCst)
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || self.is_ec_poisoned()
                        {
                            ok = false;
                        } else {
                            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                            let _rb_write_seq_guard =
                                ChargingWriteSeqGuard(&self.charging_write_seq);
                            let rb_ok = self.platform.set_charging_profile(prev).is_ok()
                                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                && !self.is_ec_poisoned()
                                && self.platform.read_charging_profile().ok().as_deref()
                                    == Some(prev);
                            drop(_rb_write_seq_guard);
                            if !rb_ok {
                                ok = false;
                            }
                        }
                    }
                }
            }
        }
        if rb.wrote_priority {
            if superseded() {
                ok = false;
            } else {
                let prev_prio = committed
                    .charging_priority
                    .as_deref()
                    .or(rb.prev_priority.as_deref());
                if let (Some(ref p), Some(prev)) = (&rb.priority_path, prev_prio) {
                    if !self.write_charging_token_checked(p, prev, true) {
                        ok = false;
                    }
                }
            }
        }
        ok
    }

    /// Applies charging thresholds/type/profile/priority with readback verification and rollback on failure (`FULL-27-03`).
    pub(super) fn apply_charging_settings_checked(
        &self,
        profile: &UccProfile,
        tx_id: Option<u64>,
        skip: ChargingSkipMask,
    ) -> Result<ChargingRollback, Box<ChargingRollback>> {
        self.apply_charging_settings_for_reconcile_inner(profile, tx_id, skip, false, true, true)
    }

    pub(super) fn apply_charging_settings_for_reconcile(
        &self,
        profile: &UccProfile,
        tx_id: Option<u64>,
        skip: ChargingSkipMask,
        allow_during_shutdown_rollback: bool,
    ) -> Result<ChargingRollback, Box<ChargingRollback>> {
        self.apply_charging_settings_for_reconcile_inner(
            profile,
            tx_id,
            skip,
            allow_during_shutdown_rollback,
            true,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_charging_settings_for_reconcile_inner(
        &self,
        profile: &UccProfile,
        tx_id: Option<u64>,
        skip: ChargingSkipMask,
        allow_during_shutdown_rollback: bool,
        allow_sysfs: bool,
        allow_ec_fallback: bool,
    ) -> Result<ChargingRollback, Box<ChargingRollback>> {
        let tx_baseline_key = tx_id.map(|id| id | (1u64 << 63));
        let mut rb = ChargingRollback::default();
        if self.is_vendor_unsupported() || ucc_config::is_read_only_preview() {
            return Ok(rb);
        }
        if self.cooler_suspending.load(Ordering::SeqCst) {
            return Err(Box::new(rb));
        }
        let (cfg_start, cfg_end, cfg_type, cfg_prof, cfg_prio) = {
            let s = self.read_rw(&self.settings);
            if self.has_persisted_config.load(Ordering::Acquire) {
                (
                    s.charge_start_threshold,
                    s.charge_end_threshold,
                    s.charge_type.clone(),
                    s.charging_profile.clone(),
                    s.charging_priority.clone(),
                )
            } else {
                (None, None, None, None, None)
            }
        };
        let explicit_start = !skip.start && profile.charging.start_threshold.is_some();
        let explicit_end = !skip.end && profile.charging.end_threshold.is_some();
        let explicit_prof = !skip.profile && profile.charging.charging_profile.is_some();
        let explicit_prio = !skip.priority && profile.charging.charging_priority.is_some();

        let mut start = if skip.start {
            None
        } else {
            profile.charging.start_threshold.or(cfg_start)
        };
        let mut end = if skip.end {
            None
        } else {
            profile.charging.end_threshold.or(cfg_end)
        };
        let target_ct = if skip.charge_type {
            None
        } else {
            profile
                .charging
                .charge_type
                .as_ref()
                .map(|c| c.as_str().to_string())
                .or(cfg_type)
        };
        let target_prof = if skip.profile {
            None
        } else {
            profile
                .charging
                .charging_profile
                .as_deref()
                .or(cfg_prof.as_deref())
        };
        let target_prio = if skip.priority {
            None
        } else {
            profile
                .charging
                .charging_priority
                .as_deref()
                .or(cfg_prio.as_deref())
        };

        if let Some(s) = start {
            if !(CHARGE_START_THRESHOLD_MIN..=CHARGE_START_THRESHOLD_MAX).contains(&s) {
                if explicit_start {
                    tracing::warn!(
                        start = s,
                        min = CHARGE_START_THRESHOLD_MIN,
                        max = CHARGE_START_THRESHOLD_MAX,
                        "Rejecting out-of-range explicit charge start threshold"
                    );
                    return Err(Box::new(rb));
                }
                tracing::warn!(
                    start = s,
                    min = CHARGE_START_THRESHOLD_MIN,
                    max = CHARGE_START_THRESHOLD_MAX,
                    "Skipping out-of-range persisted charge start threshold"
                );
                start = None;
            }
        }
        if let Some(e) = end {
            if !(CHARGE_END_THRESHOLD_MIN..=CHARGE_END_THRESHOLD_MAX).contains(&e) {
                if explicit_end {
                    tracing::warn!(
                        end = e,
                        min = CHARGE_END_THRESHOLD_MIN,
                        max = CHARGE_END_THRESHOLD_MAX,
                        "Rejecting out-of-range explicit charge end threshold"
                    );
                    return Err(Box::new(rb));
                }
                tracing::warn!(
                    end = e,
                    min = CHARGE_END_THRESHOLD_MIN,
                    max = CHARGE_END_THRESHOLD_MAX,
                    "Skipping out-of-range persisted charge end threshold"
                );
                end = None;
            }
        }

        if let (Some(s), Some(e)) = (start, end) {
            if s >= e {
                if explicit_start || explicit_end {
                    return Err(Box::new(rb));
                }
                tracing::warn!(
                    start = s,
                    end = e,
                    "Skipping invalid persisted charge threshold pair (start >= end)"
                );
                start = None;
                end = None;
            }
        }

        // R3-R4-01: Acquire per-field in-flight guards and bump `charging_op_seq.*.seq` ONLY
        // after confirming the target sysfs/platform node exists, passes validation, and has a
        // readable rollback baseline so no-op/EC-fallback profile reconciles never falsely
        // supersede concurrent direct charging writers.
        let mut _start_in_flight = None;
        let mut _end_in_flight = None;
        let mut _type_in_flight = None;
        let mut _prof_in_flight = None;
        let mut _prio_in_flight = None;

        if start.is_some() || end.is_some() || target_ct.is_some() {
            if !allow_sysfs || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            {
                if explicit_end || explicit_start {
                    return Err(Box::new(rb));
                }
                rb.start_op_seq = None;
                rb.end_op_seq = None;
                rb.type_op_seq = None;
            } else if let Some(bat) = self.discover_battery_dir() {
                let start_path = bat.join("charge_control_start_threshold");
                let end_path = bat.join("charge_control_end_threshold");
                let ct_path = bat.join("charge_type");
                let has_start = start.is_some() && self.sysfs.exists(&start_path);
                let has_end = (start.is_some() || end.is_some()) && self.sysfs.exists(&end_path);
                let has_ct = target_ct.is_some() && self.sysfs.exists(&ct_path);

                if (explicit_end && !has_end) || (explicit_start && !has_start) {
                    return Err(Box::new(rb));
                }
                if !has_start {
                    rb.start_op_seq = None;
                }
                if !has_end {
                    rb.end_op_seq = None;
                }
                if !has_ct {
                    rb.type_op_seq = None;
                }

                rb.bat_dir = Some(bat.clone());
                let (inflight_start, live_start_raw) = if has_start {
                    self.snapshot_charging_u8_baseline(&start_path, true, tx_baseline_key)
                } else {
                    (None, None)
                };
                let (inflight_end, live_end_raw) = if has_end {
                    self.snapshot_charging_u8_baseline(&end_path, false, tx_baseline_key)
                } else {
                    (None, None)
                };
                let (inflight_type, live_type) = if has_ct {
                    self.snapshot_charging_token_baseline(
                        &ct_path,
                        ChargingTokenKind::ChargeType,
                        tx_baseline_key,
                    )
                } else {
                    (None, None)
                };
                let has_inflight_start = inflight_start.is_some();
                let has_inflight_end = inflight_end.is_some();
                let has_inflight_type = inflight_type.is_some();
                rb.prev_start = inflight_start.or_else(|| live_start_raw.clone());
                rb.prev_end = inflight_end.or_else(|| live_end_raw.clone());
                rb.prev_type = inflight_type.or_else(|| live_type.clone());

                let prev_start_u8 = live_start_raw
                    .as_deref()
                    .and_then(|s| s.trim().parse::<u8>().ok());
                let prev_end_u8 = live_end_raw
                    .as_deref()
                    .and_then(|s| s.trim().parse::<u8>().ok());

                // Refuse to write any node whose rollback baseline cannot be read (`DEEP-08`).
                if (start.is_some() && has_start && prev_start_u8.is_none())
                    || (end.is_some() && has_end && prev_end_u8.is_none())
                    || (start.is_some() && has_end && prev_end_u8.is_none())
                    || (target_ct.is_some() && has_ct && rb.prev_type.is_none())
                {
                    return Err(Box::new(rb));
                }

                // Enforce `start < live_end` when `end` is `None` so single-sided profile configs
                // never write an invalid `start >= cur_end` threshold to sysfs (`bee16 P1-1`).
                if let (Some(s), Some(live_e)) = (start, prev_end_u8) {
                    if end.is_none() && has_start && s >= live_e {
                        if explicit_start {
                            return Err(Box::new(rb));
                        }
                        tracing::warn!(
                            start = s,
                            live_end = live_e,
                            "Skipping persisted start >= live end"
                        );
                        start = None;
                    }
                }

                if start.is_some_and(|s| has_start && end.is_none_or(|e| s < e)) {
                    _start_in_flight = Some(ChargingFieldInFlightGuard::enter(
                        &self.charging_op_seq.start_threshold,
                    ));
                    rb.start_op_seq = Some(
                        self.charging_op_seq
                            .start_threshold
                            .seq
                            .fetch_add(1, Ordering::SeqCst)
                            .wrapping_add(1),
                    );
                }
                if end.is_some() && has_end {
                    _end_in_flight = Some(ChargingFieldInFlightGuard::enter(
                        &self.charging_op_seq.end_threshold,
                    ));
                    rb.end_op_seq = Some(
                        self.charging_op_seq
                            .end_threshold
                            .seq
                            .fetch_add(1, Ordering::SeqCst)
                            .wrapping_add(1),
                    );
                }
                if target_ct.is_some() && has_ct {
                    _type_in_flight = Some(ChargingFieldInFlightGuard::enter(
                        &self.charging_op_seq.charge_type,
                    ));
                    rb.type_op_seq = Some(
                        self.charging_op_seq
                            .charge_type
                            .seq
                            .fetch_add(1, Ordering::SeqCst)
                            .wrapping_add(1),
                    );
                }

                let write_end_first =
                    matches!((start, prev_end_u8), (Some(s), Some(ce)) if s >= ce);

                let write_end_step = |rb: &mut ChargingRollback| -> Result<(), ()> {
                    if let Some(e) = end {
                        if has_end && (has_inflight_end || prev_end_u8 != Some(e)) {
                            if let (Some(key), Some(base)) = (
                                tx_baseline_key,
                                rb.prev_end
                                    .as_deref()
                                    .and_then(|s| s.trim().parse::<u8>().ok()),
                            ) {
                                let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                                if !b.end_threshold.iter().any(|(k, _)| *k == key) {
                                    let eff =
                                        b.end_threshold.first().map(|(_, v)| *v).unwrap_or(base);
                                    b.end_threshold.push((key, eff));
                                }
                                self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                                rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(1);
                            }
                            rb.wrote_end = true;
                            if !self.write_charging_u8_checked(
                                &end_path,
                                e,
                                allow_during_shutdown_rollback,
                            ) {
                                return Err(());
                            }
                            rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(2);
                        }
                    }
                    Ok(())
                };
                let write_start_step = |rb: &mut ChargingRollback| -> Result<(), ()> {
                    if let Some(s) = start {
                        if has_start && end.is_some_and(|e| s >= e) {
                            rb.start_op_seq = None;
                        } else if has_start
                            && end.is_none_or(|e| s < e)
                            && (has_inflight_start || prev_start_u8 != Some(s))
                        {
                            if let (Some(key), Some(base)) = (
                                tx_baseline_key,
                                rb.prev_start
                                    .as_deref()
                                    .and_then(|s| s.trim().parse::<u8>().ok()),
                            ) {
                                let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                                if !b.start_threshold.iter().any(|(k, _)| *k == key) {
                                    let eff =
                                        b.start_threshold.first().map(|(_, v)| *v).unwrap_or(base);
                                    b.start_threshold.push((key, eff));
                                }
                                self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                                rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(1);
                            }
                            rb.wrote_start = true;
                            if !self.write_charging_u8_checked(
                                &start_path,
                                s,
                                allow_during_shutdown_rollback,
                            ) {
                                return Err(());
                            }
                            rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(2);
                        }
                    }
                    Ok(())
                };

                let threshold_res = if write_end_first {
                    write_end_step(&mut rb).and_then(|()| write_start_step(&mut rb))
                } else {
                    write_start_step(&mut rb).and_then(|()| write_end_step(&mut rb))
                };
                if threshold_res.is_err() {
                    return Err(Box::new(rb));
                }

                if let Some(ct) = target_ct {
                    if has_ct && (has_inflight_type || live_type.as_deref() != Some(ct.trim())) {
                        if let (Some(key), Some(base)) = (tx_baseline_key, rb.prev_type.as_deref())
                        {
                            let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                            if !b.charge_type.iter().any(|(k, _)| *k == key) {
                                let eff = b
                                    .charge_type
                                    .first()
                                    .map(|(_, v)| v.clone())
                                    .unwrap_or_else(|| base.to_string());
                                b.charge_type.push((key, eff));
                            }
                            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                            rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(1);
                        }
                        rb.wrote_type = true;
                        if !self.write_charging_token_checked(
                            &ct_path,
                            &ct,
                            allow_during_shutdown_rollback,
                        ) {
                            return Err(Box::new(rb));
                        }
                        rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(2);
                    }
                }
            } else if explicit_start || explicit_end {
                return Err(Box::new(rb));
            } else {
                rb.start_op_seq = None;
                rb.end_op_seq = None;
                rb.type_op_seq = None;
            }
        }

        if let Some(prof_desc) = target_prof {
            let desc = prof_desc.trim();
            if let Some((avail_path, cur_path)) = (allow_sysfs
                && !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice))
            .then(|| self.charging_profile_paths())
            .flatten()
            {
                let avail = self.read_whitespace_tokens(&avail_path);
                if avail.iter().any(|p| p == desc) {
                    rb.profile_path = Some(cur_path.clone());
                    let (inflight_prof, live_prof) = self.snapshot_charging_token_baseline(
                        &cur_path,
                        ChargingTokenKind::ChargingProfile,
                        tx_baseline_key,
                    );
                    let has_inflight_prof = inflight_prof.is_some();
                    rb.prev_profile = inflight_prof.or_else(|| live_prof.clone());
                    if live_prof.is_none() || rb.prev_profile.is_none() {
                        return Err(Box::new(rb));
                    }
                    _prof_in_flight = Some(ChargingFieldInFlightGuard::enter(
                        &self.charging_op_seq.charging_profile,
                    ));
                    rb.profile_op_seq = Some(
                        self.charging_op_seq
                            .charging_profile
                            .seq
                            .fetch_add(1, Ordering::SeqCst)
                            .wrapping_add(1),
                    );
                    if has_inflight_prof || live_prof.as_deref() != Some(desc) {
                        if let (Some(key), Some(base)) =
                            (tx_baseline_key, rb.prev_profile.as_deref())
                        {
                            let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                            if !b.charging_profile.iter().any(|(k, _)| *k == key) {
                                let eff = b
                                    .charging_profile
                                    .first()
                                    .map(|(_, v)| v.clone())
                                    .unwrap_or_else(|| base.to_string());
                                b.charging_profile.push((key, eff));
                            }
                            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                            rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(1);
                        }
                        rb.wrote_profile = true;
                        if !self.write_charging_token_checked(
                            &cur_path,
                            desc,
                            allow_during_shutdown_rollback,
                        ) {
                            return Err(Box::new(rb));
                        }
                        rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(2);
                    }
                } else if explicit_prof {
                    return Err(Box::new(rb));
                } else {
                    rb.profile_op_seq = None;
                }
            } else if self.cooler_suspending.load(Ordering::SeqCst) {
                return Err(Box::new(rb));
            } else if !allow_ec_fallback
                || self.is_ec_poisoned()
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            {
                if explicit_prof {
                    return Err(Box::new(rb));
                }
                rb.profile_op_seq = None;
            } else {
                let avail = self.platform.charging_profiles_available();
                if !avail.is_empty() {
                    if avail.iter().any(|p| p == desc) {
                        let (inflight_prof, live_prof) =
                            self.snapshot_platform_charging_profile_baseline(tx_baseline_key);
                        let has_inflight_prof = inflight_prof.is_some();
                        rb.prev_profile = inflight_prof.or_else(|| live_prof.clone());
                        if live_prof.is_none() || rb.prev_profile.is_none() {
                            return Err(Box::new(rb));
                        }
                        _prof_in_flight = Some(ChargingFieldInFlightGuard::enter(
                            &self.charging_op_seq.charging_profile,
                        ));
                        rb.profile_op_seq = Some(
                            self.charging_op_seq
                                .charging_profile
                                .seq
                                .fetch_add(1, Ordering::SeqCst)
                                .wrapping_add(1),
                        );
                        if has_inflight_prof || live_prof.as_deref() != Some(desc) {
                            let shutdown_aborted = || {
                                if allow_during_shutdown_rollback {
                                    self.shutdown_wait_expired.load(Ordering::SeqCst)
                                } else {
                                    self.write_aborted_by_shutdown()
                                }
                            };
                            if shutdown_aborted()
                                || self.cooler_suspending.load(Ordering::SeqCst)
                                || self.is_ec_poisoned()
                            {
                                return Err(Box::new(rb));
                            }
                            if let (Some(key), Some(base)) =
                                (tx_baseline_key, rb.prev_profile.as_deref())
                            {
                                let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                                if !b.charging_profile.iter().any(|(k, _)| *k == key) {
                                    let eff = b
                                        .charging_profile
                                        .first()
                                        .map(|(_, v)| v.clone())
                                        .unwrap_or_else(|| base.to_string());
                                    b.charging_profile.push((key, eff));
                                }
                                self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                                rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(1);
                            }
                            rb.wrote_profile = true;
                            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                            let _write_seq_guard = ChargingWriteSeqGuard(&self.charging_write_seq);
                            let ok = self.platform.set_charging_profile(desc).is_ok()
                                && !shutdown_aborted()
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                && !self.is_ec_poisoned()
                                && self.platform.read_charging_profile().ok().as_deref()
                                    == Some(desc);
                            drop(_write_seq_guard);
                            rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(2);
                            if !ok {
                                return Err(Box::new(rb));
                            }
                        }
                    } else if explicit_prof {
                        return Err(Box::new(rb));
                    } else {
                        rb.profile_op_seq = None;
                    }
                } else if explicit_prof {
                    return Err(Box::new(rb));
                } else {
                    rb.profile_op_seq = None;
                }
            }
        }
        if let Some(prio_desc) = target_prio {
            let desc = prio_desc.trim();
            if let Some((avail_path, cur_path)) = (allow_sysfs
                && !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice))
            .then(|| self.charging_priority_paths())
            .flatten()
            {
                let avail = self.read_whitespace_tokens(&avail_path);
                if avail.iter().any(|p| p == desc) {
                    rb.priority_path = Some(cur_path.clone());
                    let (inflight_prio, live_prio) = self.snapshot_charging_token_baseline(
                        &cur_path,
                        ChargingTokenKind::ChargingPriority,
                        tx_baseline_key,
                    );
                    let has_inflight_prio = inflight_prio.is_some();
                    rb.prev_priority = inflight_prio.or_else(|| live_prio.clone());
                    if live_prio.is_none() || rb.prev_priority.is_none() {
                        return Err(Box::new(rb));
                    }
                    _prio_in_flight = Some(ChargingFieldInFlightGuard::enter(
                        &self.charging_op_seq.charging_priority,
                    ));
                    rb.priority_op_seq = Some(
                        self.charging_op_seq
                            .charging_priority
                            .seq
                            .fetch_add(1, Ordering::SeqCst)
                            .wrapping_add(1),
                    );
                    if has_inflight_prio || live_prio.as_deref() != Some(desc) {
                        if let (Some(key), Some(base)) =
                            (tx_baseline_key, rb.prev_priority.as_deref())
                        {
                            let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                            if !b.charging_priority.iter().any(|(k, _)| *k == key) {
                                let eff = b
                                    .charging_priority
                                    .first()
                                    .map(|(_, v)| v.clone())
                                    .unwrap_or_else(|| base.to_string());
                                b.charging_priority.push((key, eff));
                            }
                            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                            rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(1);
                        }
                        rb.wrote_priority = true;
                        if !self.write_charging_token_checked(
                            &cur_path,
                            desc,
                            allow_during_shutdown_rollback,
                        ) {
                            return Err(Box::new(rb));
                        }
                        rb.own_write_seq_bumps = rb.own_write_seq_bumps.wrapping_add(2);
                    }
                } else if explicit_prio {
                    return Err(Box::new(rb));
                } else {
                    rb.priority_op_seq = None;
                }
            } else if explicit_prio {
                return Err(Box::new(rb));
            } else {
                rb.priority_op_seq = None;
            }
        }

        Ok(rb)
    }

    pub(super) fn snapshot_charging_u8_baseline(
        &self,
        path: &Path,
        is_start: bool,
        self_key: Option<u64>,
    ) -> (Option<String>, Option<String>) {
        let lookup_inflight = || {
            let b = self.lock_mutex(&self.in_flight_charging_baselines);
            let vec = if is_start {
                &b.start_threshold
            } else {
                &b.end_threshold
            };
            vec.iter()
                .find(|(k, _)| Some(*k) != self_key)
                .map(|(_, v)| v.to_string())
        };
        for _ in 0..4 {
            if self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            {
                return (lookup_inflight(), None);
            }
            let seq_before = self.charging_write_seq.load(Ordering::SeqCst);
            let inflight_before = lookup_inflight();
            let live = self.sysfs.read(path).ok();
            let inflight_after = lookup_inflight();
            if inflight_before.is_some() || inflight_after.is_some() {
                return (inflight_before.or(inflight_after), live);
            }
            if self.charging_write_seq.load(Ordering::SeqCst) == seq_before {
                return (None, live);
            }
        }
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return (lookup_inflight(), None);
        }
        (lookup_inflight(), self.sysfs.read(path).ok())
    }

    pub(super) fn snapshot_charging_token_baseline(
        &self,
        path: &Path,
        kind: ChargingTokenKind,
        self_key: Option<u64>,
    ) -> (Option<String>, Option<String>) {
        let lookup_inflight = || {
            let b = self.lock_mutex(&self.in_flight_charging_baselines);
            let vec = match kind {
                ChargingTokenKind::ChargeType => &b.charge_type,
                ChargingTokenKind::ChargingProfile => &b.charging_profile,
                ChargingTokenKind::ChargingPriority => &b.charging_priority,
            };
            vec.iter()
                .find(|(k, _)| Some(*k) != self_key)
                .map(|(_, v)| v.clone())
        };
        for _ in 0..4 {
            if self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            {
                return (lookup_inflight(), None);
            }
            let seq_before = self.charging_write_seq.load(Ordering::SeqCst);
            let inflight_before = lookup_inflight();
            let live = self.active_bracket_token(path);
            let inflight_after = lookup_inflight();
            if inflight_before.is_some() || inflight_after.is_some() {
                return (inflight_before.or(inflight_after), live);
            }
            if self.charging_write_seq.load(Ordering::SeqCst) == seq_before {
                return (None, live);
            }
        }
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return (lookup_inflight(), None);
        }
        (lookup_inflight(), self.active_bracket_token(path))
    }

    pub(super) fn snapshot_platform_charging_profile_baseline(
        &self,
        self_key: Option<u64>,
    ) -> (Option<String>, Option<String>) {
        let lookup_inflight = || {
            self.lock_mutex(&self.in_flight_charging_baselines)
                .charging_profile
                .iter()
                .find(|(k, _)| Some(*k) != self_key)
                .map(|(_, v)| v.clone())
        };
        for _ in 0..4 {
            if self.cooler_suspending.load(Ordering::SeqCst) || self.is_ec_poisoned() {
                return (lookup_inflight(), None);
            }
            let seq_before = self.charging_write_seq.load(Ordering::SeqCst);
            let inflight_before = lookup_inflight();
            let live = self.platform.read_charging_profile().ok();
            let inflight_after = lookup_inflight();
            if inflight_before.is_some() || inflight_after.is_some() {
                return (inflight_before.or(inflight_after), live);
            }
            if self.charging_write_seq.load(Ordering::SeqCst) == seq_before {
                return (None, live);
            }
        }
        if self.cooler_suspending.load(Ordering::SeqCst) || self.is_ec_poisoned() {
            return (lookup_inflight(), None);
        }
        (
            lookup_inflight(),
            self.platform.read_charging_profile().ok(),
        )
    }

    /// Restores charging hardware fields not managed by `profile` (or persisted settings)
    /// when a concurrent transaction registered an in-flight baseline for them.
    pub(super) fn restore_unmanaged_charging_baselines(
        &self,
        profile: &UccProfile,
        tx_id: u64,
    ) -> bool {
        if self.is_vendor_unsupported() || ucc_config::is_read_only_preview() {
            return true;
        }
        if self.cooler_suspending.load(Ordering::SeqCst) {
            return false;
        }
        let tx_key = tx_id | (1u64 << 63);
        let (cfg_start, cfg_end, cfg_type, cfg_prof, cfg_prio) = {
            let s = self.read_rw(&self.settings);
            if self.has_persisted_config.load(Ordering::Acquire) {
                (
                    s.charge_start_threshold,
                    s.charge_end_threshold,
                    s.charge_type.clone(),
                    s.charging_profile.clone(),
                    s.charging_priority.clone(),
                )
            } else {
                (None, None, None, None, None)
            }
        };
        let (unmanaged_start, unmanaged_end, unmanaged_type, unmanaged_prof, unmanaged_prio) = {
            let b = self.lock_mutex(&self.in_flight_charging_baselines);
            (
                profile
                    .charging
                    .start_threshold
                    .or(cfg_start)
                    .is_none()
                    .then(|| {
                        b.start_threshold
                            .iter()
                            .find(|(k, _)| (*k & (1u64 << 63)) != 0 && *k != tx_key)
                            .map(|(_, v)| *v)
                    })
                    .flatten(),
                profile
                    .charging
                    .end_threshold
                    .or(cfg_end)
                    .is_none()
                    .then(|| {
                        b.end_threshold
                            .iter()
                            .find(|(k, _)| (*k & (1u64 << 63)) != 0 && *k != tx_key)
                            .map(|(_, v)| *v)
                    })
                    .flatten(),
                (profile.charging.charge_type.is_none() && cfg_type.is_none())
                    .then(|| {
                        b.charge_type
                            .iter()
                            .find(|(k, _)| (*k & (1u64 << 63)) != 0 && *k != tx_key)
                            .map(|(_, v)| v.clone())
                    })
                    .flatten(),
                (profile.charging.charging_profile.is_none() && cfg_prof.is_none())
                    .then(|| {
                        b.charging_profile
                            .iter()
                            .find(|(k, _)| (*k & (1u64 << 63)) != 0 && *k != tx_key)
                            .map(|(_, v)| v.clone())
                    })
                    .flatten(),
                (profile.charging.charging_priority.is_none() && cfg_prio.is_none())
                    .then(|| {
                        b.charging_priority
                            .iter()
                            .find(|(k, _)| (*k & (1u64 << 63)) != 0 && *k != tx_key)
                            .map(|(_, v)| v.clone())
                    })
                    .flatten(),
            )
        };
        let mut ok = true;
        let sysfs_poisoned = self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);
        if sysfs_poisoned
            && (unmanaged_start.is_some() || unmanaged_end.is_some() || unmanaged_type.is_some())
        {
            ok = false;
        }
        if let Some(bat) = (!sysfs_poisoned
            && (unmanaged_start.is_some() || unmanaged_end.is_some() || unmanaged_type.is_some()))
        .then(|| self.discover_battery_dir())
        .flatten()
        {
            let start_path = bat.join("charge_control_start_threshold");
            let end_path = bat.join("charge_control_end_threshold");
            let cur_end = unmanaged_start.and_then(|_| {
                self.sysfs
                    .read(&end_path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u8>().ok())
            });
            let restore_end_first =
                matches!((unmanaged_start, cur_end), (Some(ps), Some(ce)) if ps >= ce);
            let restore_end = |ok: &mut bool| {
                if let Some(e) = unmanaged_end {
                    if self.sysfs.exists(&end_path)
                        && !self.write_charging_u8_checked(&end_path, e, false)
                    {
                        *ok = false;
                    }
                }
            };
            let restore_start = |ok: &mut bool| {
                if let Some(s) = unmanaged_start {
                    if self.sysfs.exists(&start_path)
                        && !self.write_charging_u8_checked(&start_path, s, false)
                    {
                        *ok = false;
                    }
                }
            };
            if restore_end_first {
                restore_end(&mut ok);
                restore_start(&mut ok);
            } else {
                restore_start(&mut ok);
                restore_end(&mut ok);
            }
            if let Some(ct) = unmanaged_type {
                let p = bat.join("charge_type");
                if self.sysfs.exists(&p) && !self.write_charging_token_checked(&p, &ct, false) {
                    ok = false;
                }
            }
        }
        if let Some(prof) = unmanaged_prof {
            if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice) {
                ok = false;
            } else if let Some((_, cur_path)) = self.charging_profile_paths() {
                if !self.write_charging_token_checked(&cur_path, &prof, false) {
                    ok = false;
                }
            } else if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                || self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_ec_poisoned()
            {
                ok = false;
            } else if !self.platform.charging_profiles_available().is_empty() {
                {
                    self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                    let _write_seq_guard = ChargingWriteSeqGuard(&self.charging_write_seq);
                    let res = self.platform.set_charging_profile(&prof).is_ok()
                        && !self.write_aborted_by_shutdown()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                        && !self.is_ec_poisoned()
                        && self.platform.read_charging_profile().ok().as_deref()
                            == Some(prof.as_str());
                    drop(_write_seq_guard);
                    if !res {
                        ok = false;
                    }
                }
            }
        }
        if let Some(prio) = unmanaged_prio {
            if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice) {
                ok = false;
            } else if let Some((_, cur_path)) = self.charging_priority_paths() {
                if !self.write_charging_token_checked(&cur_path, &prio, false) {
                    ok = false;
                }
            }
        }
        ok
    }

    /// Prunes superseded transactions' entries from `in_flight_charging_baselines` for fields
    /// managed by the newly committed profile.
    pub(super) fn prune_managed_in_flight_charging_baselines(
        &self,
        profile: &UccProfile,
        tx_id: u64,
    ) {
        let tx_key = tx_id | (1u64 << 63);
        let (cfg_start, cfg_end, cfg_type, cfg_prof, cfg_prio) = {
            let s = self.read_rw(&self.settings);
            if self.has_persisted_config.load(Ordering::Acquire) {
                (
                    s.charge_start_threshold,
                    s.charge_end_threshold,
                    s.charge_type.clone(),
                    s.charging_profile.clone(),
                    s.charging_priority.clone(),
                )
            } else {
                (None, None, None, None, None)
            }
        };
        let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
        if profile.charging.start_threshold.or(cfg_start).is_some() {
            b.start_threshold
                .retain(|(k, _)| *k == tx_key || (*k & (1u64 << 63)) == 0);
        }
        if profile.charging.end_threshold.or(cfg_end).is_some() {
            b.end_threshold
                .retain(|(k, _)| *k == tx_key || (*k & (1u64 << 63)) == 0);
        }
        if profile.charging.charge_type.is_some() || cfg_type.is_some() {
            b.charge_type
                .retain(|(k, _)| *k == tx_key || (*k & (1u64 << 63)) == 0);
        }
        if profile.charging.charging_profile.is_some() || cfg_prof.is_some() {
            b.charging_profile
                .retain(|(k, _)| *k == tx_key || (*k & (1u64 << 63)) == 0);
        }
        if profile.charging.charging_priority.is_some() || cfg_prio.is_some() {
            b.charging_priority
                .retain(|(k, _)| *k == tx_key || (*k & (1u64 << 63)) == 0);
        }
    }

    pub(super) fn record_committed_charging_for_profile(
        &self,
        profile: &UccProfile,
        rb: Option<&ChargingRollback>,
    ) {
        let (cfg_start, cfg_end, cfg_type, cfg_prof, cfg_prio) = {
            let s = self.read_rw(&self.settings);
            if self.has_persisted_config.load(Ordering::Acquire) {
                (
                    s.charge_start_threshold,
                    s.charge_end_threshold,
                    s.charge_type.clone(),
                    s.charging_profile.clone(),
                    s.charging_priority.clone(),
                )
            } else {
                (None, None, None, None, None)
            }
        };
        let mut committed = self.lock_mutex(&self.charging_commit_state);
        if let (Some(v), Some(tx_seq)) = (
            profile.charging.start_threshold.or(cfg_start),
            rb.and_then(|r| r.start_op_seq),
        ) {
            if tx_seq > committed.start_seq {
                committed.start_threshold = Some(v);
                committed.start_seq = tx_seq;
            }
        }
        if let (Some(v), Some(tx_seq)) = (
            profile.charging.end_threshold.or(cfg_end),
            rb.and_then(|r| r.end_op_seq),
        ) {
            if tx_seq > committed.end_seq {
                committed.end_threshold = Some(v);
                committed.end_seq = tx_seq;
            }
        }
        if let (Some(v), Some(tx_seq)) = (
            profile
                .charging
                .charge_type
                .as_ref()
                .map(|c| c.as_str().to_string())
                .or(cfg_type),
            rb.and_then(|r| r.type_op_seq),
        ) {
            if tx_seq > committed.charge_type_seq {
                committed.charge_type = Some(v);
                committed.charge_type_seq = tx_seq;
            }
        }
        if let (Some(v), Some(tx_seq)) = (
            profile.charging.charging_profile.clone().or(cfg_prof),
            rb.and_then(|r| r.profile_op_seq),
        ) {
            if tx_seq > committed.charging_profile_seq {
                committed.charging_profile = Some(v);
                committed.charging_profile_seq = tx_seq;
            }
        }
        if let (Some(v), Some(tx_seq)) = (
            profile.charging.charging_priority.clone().or(cfg_prio),
            rb.and_then(|r| r.priority_op_seq),
        ) {
            if tx_seq > committed.charging_priority_seq {
                committed.charging_priority = Some(v);
                committed.charging_priority_seq = tx_seq;
            }
        }
    }

    fn charging_u8_seq(&self, is_start: bool) -> &ChargingFieldSeq {
        if is_start {
            &self.charging_op_seq.start_threshold
        } else {
            &self.charging_op_seq.end_threshold
        }
    }

    fn charging_token_seq(&self, kind: ChargingTokenKind) -> &ChargingFieldSeq {
        match kind {
            ChargingTokenKind::ChargeType => &self.charging_op_seq.charge_type,
            ChargingTokenKind::ChargingProfile => &self.charging_op_seq.charging_profile,
            ChargingTokenKind::ChargingPriority => &self.charging_op_seq.charging_priority,
        }
    }

    pub(super) fn reconcile_charging_u8_to_committed(
        &self,
        path: &Path,
        is_start: bool,
        fallback_prev: u8,
        caller_seq: Option<u64>,
    ) -> bool {
        let field_seq = self.charging_u8_seq(is_start);
        let mut last_ok = true;
        for _ in 0..3 {
            if self.shutdown_wait_expired.load(Ordering::SeqCst)
                || self.cooler_suspending.load(Ordering::SeqCst)
            {
                return true;
            }
            let observed_seq = field_seq.seq.load(Ordering::SeqCst);
            let committed = self.lock_mutex(&self.charging_commit_state).clone();
            let (target, committed_seq) = if is_start {
                (committed.start_threshold, committed.start_seq)
            } else {
                (committed.end_threshold, committed.end_seq)
            };
            if committed_seq < observed_seq
                && caller_seq != Some(observed_seq)
                && (field_seq.in_flight.load(Ordering::SeqCst) > 1)
            {
                // Winner `observed_seq` is still in flight and has not committed yet;
                // do not overwrite its hardware write with a stale committed value.
                return true;
            }
            let desired = target.unwrap_or_else(|| {
                let s = self.read_rw(&self.settings);
                if is_start {
                    s.charge_start_threshold
                } else {
                    s.charge_end_threshold
                }
                .unwrap_or(fallback_prev)
            });
            let ok = self.write_charging_u8_checked(path, desired, true);
            last_ok = ok;
            if field_seq.seq.load(Ordering::SeqCst) == observed_seq {
                if !ok
                    && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                {
                    tracing::warn!(
                        path = %path.display(),
                        desired,
                        "reconcile_charging_u8_to_committed failed; marking mode_reapply_pending and PartialDegraded"
                    );
                    return false;
                }
                return true;
            }
        }
        if !last_ok
            && !self.shutdown_wait_expired.load(Ordering::SeqCst)
            && !self.cooler_suspending.load(Ordering::SeqCst)
        {
            tracing::warn!(
                path = %path.display(),
                "reconcile_charging_u8_to_committed failed after retries; marking mode_reapply_pending and PartialDegraded"
            );
            return false;
        }
        true
    }

    pub(super) fn reconcile_charging_token_to_committed(
        &self,
        path: &Path,
        kind: ChargingTokenKind,
        fallback_prev: &str,
        caller_seq: Option<u64>,
    ) -> bool {
        let field_seq = self.charging_token_seq(kind);
        let mut last_ok = true;
        for _ in 0..3 {
            if self.shutdown_wait_expired.load(Ordering::SeqCst)
                || self.cooler_suspending.load(Ordering::SeqCst)
            {
                return true;
            }
            let observed_seq = field_seq.seq.load(Ordering::SeqCst);
            let committed = self.lock_mutex(&self.charging_commit_state).clone();
            let (target, committed_seq) = match kind {
                ChargingTokenKind::ChargeType => (committed.charge_type, committed.charge_type_seq),
                ChargingTokenKind::ChargingProfile => {
                    (committed.charging_profile, committed.charging_profile_seq)
                }
                ChargingTokenKind::ChargingPriority => {
                    (committed.charging_priority, committed.charging_priority_seq)
                }
            };
            if committed_seq < observed_seq
                && caller_seq != Some(observed_seq)
                && (field_seq.in_flight.load(Ordering::SeqCst) > 1)
            {
                // Winner `observed_seq` is still in flight; do not clobber it with stale state.
                return true;
            }
            let desired = target.unwrap_or_else(|| {
                let s = self.read_rw(&self.settings);
                match kind {
                    ChargingTokenKind::ChargeType => s.charge_type.clone(),
                    ChargingTokenKind::ChargingProfile => s.charging_profile.clone(),
                    ChargingTokenKind::ChargingPriority => s.charging_priority.clone(),
                }
                .unwrap_or_else(|| fallback_prev.to_string())
            });
            let ok = self.write_charging_token_checked(path, &desired, true);
            last_ok = ok;
            if field_seq.seq.load(Ordering::SeqCst) == observed_seq {
                if !ok
                    && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                {
                    tracing::warn!(
                        path = %path.display(),
                        desired = %desired,
                        "reconcile_charging_token_to_committed failed; marking mode_reapply_pending and PartialDegraded"
                    );
                    return false;
                }
                return true;
            }
        }
        if !last_ok
            && !self.shutdown_wait_expired.load(Ordering::SeqCst)
            && !self.cooler_suspending.load(Ordering::SeqCst)
        {
            tracing::warn!(
                path = %path.display(),
                "reconcile_charging_token_to_committed failed after retries; marking mode_reapply_pending and PartialDegraded"
            );
            return false;
        }
        true
    }

    fn register_in_flight_charging_u8_baseline(
        &self,
        is_start: bool,
        seq: u64,
        prev_hw: u8,
    ) -> (InFlightChargingBaselineGuard<'_>, u8) {
        let mut baselines = self.lock_mutex(&self.in_flight_charging_baselines);
        let vec = if is_start {
            &mut baselines.start_threshold
        } else {
            &mut baselines.end_threshold
        };
        let effective = vec.first().map(|(_, v)| *v).unwrap_or(prev_hw);
        vec.push((seq, effective));
        drop(baselines);
        let kind = if is_start {
            InFlightChargingBaselineKind::StartThreshold
        } else {
            InFlightChargingBaselineKind::EndThreshold
        };
        (
            InFlightChargingBaselineGuard {
                backend: self,
                kind,
                seq,
            },
            effective,
        )
    }

    fn register_in_flight_charging_token_baseline(
        &self,
        kind: ChargingTokenKind,
        seq: u64,
        prev_hw: &str,
    ) -> (InFlightChargingBaselineGuard<'_>, String) {
        let mut baselines = self.lock_mutex(&self.in_flight_charging_baselines);
        let vec = match kind {
            ChargingTokenKind::ChargeType => &mut baselines.charge_type,
            ChargingTokenKind::ChargingProfile => &mut baselines.charging_profile,
            ChargingTokenKind::ChargingPriority => &mut baselines.charging_priority,
        };
        let effective = vec
            .first()
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| prev_hw.to_string());
        vec.push((seq, effective.clone()));
        drop(baselines);
        let guard_kind = match kind {
            ChargingTokenKind::ChargeType => InFlightChargingBaselineKind::ChargeType,
            ChargingTokenKind::ChargingProfile => InFlightChargingBaselineKind::ChargingProfile,
            ChargingTokenKind::ChargingPriority => InFlightChargingBaselineKind::ChargingPriority,
        };
        (
            InFlightChargingBaselineGuard {
                backend: self,
                kind: guard_kind,
                seq,
            },
            effective,
        )
    }

    pub(super) fn commit_direct_charging_u8(
        &self,
        path: &Path,
        is_start: bool,
        target: u8,
        prev_hw: u8,
    ) -> bool {
        if self.is_vendor_unsupported()
            || self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        let field_seq = self.charging_u8_seq(is_start);
        let in_flight = ChargingFieldInFlightGuard::enter(field_seq);
        let my_seq = field_seq.seq.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        let (_baseline_guard, prev_hw) =
            self.register_in_flight_charging_u8_baseline(is_start, my_seq, prev_hw);
        let mut needs_degraded = false;
        let mut needs_durability_unknown = false;
        let committed = {
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            'reconcile: {
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                    || !self.allows_runtime_mutation()
                    || self.is_tx_journal_blocked()
                {
                    // R17-R7-P1: If we superseded an earlier in-flight writer and cannot reconcile
                    // hardware due to lifecycle/journal gating, latch PartialDegraded so hardware
                    // is reconciled once mutations resume.
                    if in_flight.had_prior_in_flight()
                        && !self.write_aborted_by_shutdown()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                    {
                        needs_degraded = true;
                    }
                    break 'reconcile false;
                }
                // R10-A2-003: Re-read the paired threshold under `hw_reconcile_lock` before writing sysfs
                // so concurrent `SetChargeStartThreshold` / `SetChargeEndThreshold` cannot violate `start < end`.
                if let Some(bat) = path.parent() {
                    let peer_path = if is_start {
                        bat.join("charge_control_end_threshold")
                    } else {
                        bat.join("charge_control_start_threshold")
                    };
                    let peer_val = self
                        .sysfs
                        .read(&peer_path)
                        .ok()
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .unwrap_or(-1);
                    let invariant_violated = if is_start {
                        peer_val >= 0 && i32::from(target) >= peer_val
                    } else {
                        peer_val >= 0 && i32::from(target) <= peer_val
                    };
                    if invariant_violated {
                        // R17-R7-P1: If we superseded an in-flight writer that delegated rollback
                        // ownership to `my_seq`, reconcile hardware back to the committed value.
                        if in_flight.had_prior_in_flight()
                            && field_seq.seq.load(Ordering::SeqCst) == my_seq
                            && !self.reconcile_charging_u8_to_committed(
                                path,
                                is_start,
                                prev_hw,
                                Some(my_seq),
                            )
                        {
                            needs_degraded = true;
                        }
                        break 'reconcile false;
                    }
                }
                let restore_target = || -> u8 {
                    let st = self.lock_mutex(&self.charging_commit_state);
                    if is_start {
                        st.start_threshold
                    } else {
                        st.end_threshold
                    }
                    .unwrap_or(prev_hw)
                };
                let (write_ok, pre_write_seq) =
                    self.write_charging_u8_checked_with_seq(path, target, false);
                if !write_ok {
                    if !self.cooler_suspending.load(Ordering::SeqCst) {
                        if field_seq.seq.load(Ordering::SeqCst) == my_seq {
                            let restore_val = restore_target();
                            if !self.write_charging_u8_checked(path, restore_val, true)
                                && field_seq.seq.load(Ordering::SeqCst) == my_seq
                                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                            {
                                tracing::warn!(
                                    path = %path.display(),
                                    restore_val,
                                    "commit_direct_charging_u8 write-failure rollback failed; marking mode_reapply_pending and PartialDegraded"
                                );
                                needs_degraded = true;
                            }
                            if field_seq.seq.load(Ordering::SeqCst) != my_seq
                                && !self.reconcile_charging_u8_to_committed(
                                    path,
                                    is_start,
                                    prev_hw,
                                    Some(my_seq),
                                )
                            {
                                needs_degraded = true;
                            }
                        } else {
                            if !self.reconcile_charging_u8_to_committed(
                                path,
                                is_start,
                                prev_hw,
                                Some(my_seq),
                            ) {
                                needs_degraded = true;
                            }
                        }
                    }
                    break 'reconcile false;
                }
                let expected_post_write_seq = pre_write_seq.map(|s| s.wrapping_add(2));
                if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                    if !self.reconcile_charging_u8_to_committed(
                        path,
                        is_start,
                        prev_hw,
                        Some(my_seq),
                    ) {
                        needs_degraded = true;
                    }
                    break 'reconcile false;
                }
                let (persisted_opt, durability_unknown) = self
                    .update_settings_with_commit_deferred(
                        |s| {
                            if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                                return None;
                            }
                            let committed = self.lock_mutex(&self.charging_commit_state);
                            if is_start {
                                if s.charge_end_threshold.is_some_and(|end| target >= end)
                                    || committed.end_threshold.is_some_and(|end| target >= end)
                                {
                                    return None;
                                }
                                s.charge_start_threshold = Some(target);
                            } else {
                                if s.charge_start_threshold
                                    .is_some_and(|start| start >= target)
                                    || committed
                                        .start_threshold
                                        .is_some_and(|start| start >= target)
                                {
                                    return None;
                                }
                                s.charge_end_threshold = Some(target);
                            }
                            Some(())
                        },
                        || {
                            let mut committed = self.lock_mutex(&self.charging_commit_state);
                            if is_start {
                                if my_seq > committed.start_seq {
                                    committed.start_threshold = Some(target);
                                    committed.start_seq = my_seq;
                                }
                            } else if my_seq > committed.end_seq {
                                committed.end_threshold = Some(target);
                                committed.end_seq = my_seq;
                            }
                        },
                    );
                needs_durability_unknown |= durability_unknown;
                if persisted_opt.is_none() {
                    if !self.cooler_suspending.load(Ordering::SeqCst) {
                        if field_seq.seq.load(Ordering::SeqCst) == my_seq {
                            let restore_val = restore_target();
                            if !self.write_charging_u8_checked(path, restore_val, true)
                                && field_seq.seq.load(Ordering::SeqCst) == my_seq
                                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                            {
                                tracing::warn!(
                                    path = %path.display(),
                                    restore_val,
                                    "commit_direct_charging_u8 rollback failed after settings rejection; marking mode_reapply_pending and PartialDegraded"
                                );
                                needs_degraded = true;
                            }
                            if field_seq.seq.load(Ordering::SeqCst) != my_seq
                                && !self.reconcile_charging_u8_to_committed(
                                    path,
                                    is_start,
                                    prev_hw,
                                    Some(my_seq),
                                )
                            {
                                needs_degraded = true;
                            }
                        } else {
                            if !self.reconcile_charging_u8_to_committed(
                                path,
                                is_start,
                                prev_hw,
                                Some(my_seq),
                            ) {
                                needs_degraded = true;
                            }
                        }
                    }
                    break 'reconcile false;
                }
                if !self.write_aborted_by_shutdown()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_tx_journal_blocked()
                    && Some(self.charging_write_seq.load(Ordering::SeqCst))
                        != expected_post_write_seq
                    && field_seq.seq.load(Ordering::SeqCst) == my_seq
                {
                    if !self.allows_runtime_mutation() {
                        tracing::warn!(
                            path = %path.display(),
                            target,
                            "commit_direct_charging_u8 drift re-apply skipped because runtime mutation is disallowed; marking mode_reapply_pending and PartialDegraded"
                        );
                        needs_degraded = true;
                        break 'reconcile false;
                    }
                    if !self.write_charging_u8_checked(path, target, false) {
                        if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                            if !self.reconcile_charging_u8_to_committed(
                                path,
                                is_start,
                                prev_hw,
                                Some(my_seq),
                            ) {
                                needs_degraded = true;
                            }
                        } else if !self.write_aborted_by_shutdown()
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                        {
                            tracing::warn!(
                                path = %path.display(),
                                target,
                                "commit_direct_charging_u8 drift re-apply failed; marking mode_reapply_pending and PartialDegraded"
                            );
                            needs_degraded = true;
                        }
                        break 'reconcile false;
                    }
                    if field_seq.seq.load(Ordering::SeqCst) != my_seq
                        && !self.reconcile_charging_u8_to_committed(
                            path,
                            is_start,
                            prev_hw,
                            Some(my_seq),
                        )
                    {
                        needs_degraded = true;
                    }
                }
                !self.is_tx_journal_blocked()
            }
        }; // _reconcile_guard dropped BEFORE touching StateStore (prevents W-R2 P0-1 AB-BA deadlock!)
        if needs_durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        if needs_degraded {
            self.mark_charging_degraded();
        }
        committed
    }

    pub(super) fn commit_direct_charging_token(
        &self,
        path: &Path,
        kind: ChargingTokenKind,
        target: &str,
        prev_hw: &str,
    ) -> bool {
        if self.is_vendor_unsupported()
            || self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        let field_seq = self.charging_token_seq(kind);
        let in_flight = ChargingFieldInFlightGuard::enter(field_seq);
        let my_seq = field_seq.seq.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        let (_baseline_guard, prev_hw_owned) =
            self.register_in_flight_charging_token_baseline(kind, my_seq, prev_hw);
        let prev_hw = prev_hw_owned.as_str();
        let mut needs_degraded = false;
        let mut needs_durability_unknown = false;
        let committed = {
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            'reconcile: {
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                    || !self.allows_runtime_mutation()
                    || self.is_tx_journal_blocked()
                {
                    if in_flight.had_prior_in_flight()
                        && !self.write_aborted_by_shutdown()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                    {
                        needs_degraded = true;
                    }
                    break 'reconcile false;
                }
                let restore_target = || -> String {
                    let st = self.lock_mutex(&self.charging_commit_state);
                    match kind {
                        ChargingTokenKind::ChargeType => st.charge_type.clone(),
                        ChargingTokenKind::ChargingProfile => st.charging_profile.clone(),
                        ChargingTokenKind::ChargingPriority => st.charging_priority.clone(),
                    }
                    .unwrap_or_else(|| prev_hw.to_string())
                };
                let (write_ok, pre_write_seq) =
                    self.write_charging_token_checked_with_seq(path, target, false);
                if !write_ok {
                    if !self.cooler_suspending.load(Ordering::SeqCst) {
                        if field_seq.seq.load(Ordering::SeqCst) == my_seq {
                            let restore_val = restore_target();
                            if !self.write_charging_token_checked(path, &restore_val, true)
                                && field_seq.seq.load(Ordering::SeqCst) == my_seq
                                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                            {
                                tracing::warn!(
                                    path = %path.display(),
                                    restore_val = %restore_val,
                                    "commit_direct_charging_token write-failure rollback failed; marking mode_reapply_pending and PartialDegraded"
                                );
                                needs_degraded = true;
                            }
                            if field_seq.seq.load(Ordering::SeqCst) != my_seq
                                && !self.reconcile_charging_token_to_committed(
                                    path,
                                    kind,
                                    prev_hw,
                                    Some(my_seq),
                                )
                            {
                                needs_degraded = true;
                            }
                        } else {
                            if !self.reconcile_charging_token_to_committed(
                                path,
                                kind,
                                prev_hw,
                                Some(my_seq),
                            ) {
                                needs_degraded = true;
                            }
                        }
                    }
                    break 'reconcile false;
                }
                let expected_post_write_seq = pre_write_seq.map(|s| s.wrapping_add(2));
                if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                    if !self.reconcile_charging_token_to_committed(
                        path,
                        kind,
                        prev_hw,
                        Some(my_seq),
                    ) {
                        needs_degraded = true;
                    }
                    break 'reconcile false;
                }
                let (persisted_opt, durability_unknown) = self
                    .update_settings_with_commit_deferred(
                        |s| {
                            if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                                return None;
                            }
                            match kind {
                                ChargingTokenKind::ChargeType => {
                                    s.charge_type = Some(target.to_string())
                                }
                                ChargingTokenKind::ChargingProfile => {
                                    s.charging_profile = Some(target.to_string())
                                }
                                ChargingTokenKind::ChargingPriority => {
                                    s.charging_priority = Some(target.to_string())
                                }
                            }
                            Some(())
                        },
                        || {
                            let mut committed = self.lock_mutex(&self.charging_commit_state);
                            match kind {
                                ChargingTokenKind::ChargeType => {
                                    if my_seq > committed.charge_type_seq {
                                        committed.charge_type = Some(target.to_string());
                                        committed.charge_type_seq = my_seq;
                                    }
                                }
                                ChargingTokenKind::ChargingProfile => {
                                    if my_seq > committed.charging_profile_seq {
                                        committed.charging_profile = Some(target.to_string());
                                        committed.charging_profile_seq = my_seq;
                                    }
                                }
                                ChargingTokenKind::ChargingPriority => {
                                    if my_seq > committed.charging_priority_seq {
                                        committed.charging_priority = Some(target.to_string());
                                        committed.charging_priority_seq = my_seq;
                                    }
                                }
                            }
                        },
                    );
                needs_durability_unknown |= durability_unknown;
                if persisted_opt.is_none() {
                    if !self.cooler_suspending.load(Ordering::SeqCst) {
                        if field_seq.seq.load(Ordering::SeqCst) == my_seq {
                            let restore_val = restore_target();
                            if !self.write_charging_token_checked(path, &restore_val, true)
                                && field_seq.seq.load(Ordering::SeqCst) == my_seq
                                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                            {
                                tracing::warn!(
                                    path = %path.display(),
                                    restore_val = %restore_val,
                                    "commit_direct_charging_token rollback failed after settings rejection; marking mode_reapply_pending and PartialDegraded"
                                );
                                needs_degraded = true;
                            }
                            if field_seq.seq.load(Ordering::SeqCst) != my_seq
                                && !self.reconcile_charging_token_to_committed(
                                    path,
                                    kind,
                                    prev_hw,
                                    Some(my_seq),
                                )
                            {
                                needs_degraded = true;
                            }
                        } else {
                            if !self.reconcile_charging_token_to_committed(
                                path,
                                kind,
                                prev_hw,
                                Some(my_seq),
                            ) {
                                needs_degraded = true;
                            }
                        }
                    }
                    break 'reconcile false;
                }
                if !self.write_aborted_by_shutdown()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_tx_journal_blocked()
                    && Some(self.charging_write_seq.load(Ordering::SeqCst))
                        != expected_post_write_seq
                    && field_seq.seq.load(Ordering::SeqCst) == my_seq
                {
                    if !self.allows_runtime_mutation() {
                        tracing::warn!(
                            path = %path.display(),
                            target = %target,
                            "commit_direct_charging_token drift re-apply skipped because runtime mutation is disallowed; marking mode_reapply_pending and PartialDegraded"
                        );
                        needs_degraded = true;
                        break 'reconcile false;
                    }
                    if !self.write_charging_token_checked(path, target, false) {
                        if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                            if !self.reconcile_charging_token_to_committed(
                                path,
                                kind,
                                prev_hw,
                                Some(my_seq),
                            ) {
                                needs_degraded = true;
                            }
                        } else if !self.write_aborted_by_shutdown()
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                        {
                            tracing::warn!(
                                path = %path.display(),
                                target = %target,
                                "commit_direct_charging_token drift re-apply failed; marking mode_reapply_pending and PartialDegraded"
                            );
                            needs_degraded = true;
                        }
                        break 'reconcile false;
                    }
                    if field_seq.seq.load(Ordering::SeqCst) != my_seq
                        && !self.reconcile_charging_token_to_committed(
                            path,
                            kind,
                            prev_hw,
                            Some(my_seq),
                        )
                    {
                        needs_degraded = true;
                    }
                }
                !self.is_tx_journal_blocked()
            }
        }; // _reconcile_guard dropped BEFORE touching StateStore (prevents W-R2 P0-1 AB-BA deadlock!)
        if needs_durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        if needs_degraded {
            self.mark_charging_degraded();
        }
        committed
    }

    fn mark_charging_degraded(&self) {
        self.set_mode_reapply_pending(true);
        self.facade.state_store().commit_transition(|st| {
            st.applied.mode_reapply_pending = true;
            if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
            }
        });
    }

    /// Best-effort charging wrapper used by shutdown/AC/resume restore (`ISSUE-08`, `ISSUE-24`).
    pub(super) fn apply_charging_settings_for_profile(&self, profile: &UccProfile) {
        self.apply_charging_settings_for_profile_inner(profile, false, true, true);
    }

    pub(super) fn apply_charging_settings_for_profile_arbited(&self, profile: &UccProfile) {
        let has_target_prof = profile.charging.charging_profile.is_some()
            || (self.has_persisted_config.load(Ordering::Acquire)
                && self.read_rw(&self.settings).charging_profile.is_some());
        let sysfs_poisoned = self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);
        let needs_ec =
            !sysfs_poisoned && self.charging_profile_paths().is_none() && has_target_prof;
        let run_inner = |allow_sysfs: bool, allow_ec_fallback: bool| {
            let Some(_op_guard) = self.enter_hardware_op() else {
                return;
            };
            self.apply_charging_settings_for_profile_inner(
                profile,
                true,
                allow_sysfs,
                allow_ec_fallback,
            );
        };
        let sysfs_admitted = self
            .run_arbited_write(
                ucc_daemon_core::HardwareDomain::SysfsDevice,
                ucc_daemon_core::ArbiterPriority::P2Interactive,
                || {
                    if needs_ec && !self.is_ec_poisoned() {
                        let ec_admitted = self
                            .run_arbited_write(
                                ucc_daemon_core::HardwareDomain::Ec,
                                ucc_daemon_core::ArbiterPriority::P2Interactive,
                                || run_inner(true, true),
                            )
                            .is_some();
                        if !ec_admitted {
                            run_inner(true, false);
                        }
                    } else {
                        run_inner(true, false);
                    }
                },
            )
            .is_some();
        if !sysfs_admitted && needs_ec {
            let _ = self.run_arbited_write(
                ucc_daemon_core::HardwareDomain::Ec,
                ucc_daemon_core::ArbiterPriority::P2Interactive,
                || run_inner(false, true),
            );
        }
    }

    fn apply_charging_settings_for_profile_inner(
        &self,
        profile: &UccProfile,
        require_runtime_mutation: bool,
        allow_sysfs: bool,
        allow_ec_fallback: bool,
    ) {
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        let lifecycle_ok = if require_runtime_mutation {
            self.allows_runtime_mutation()
        } else {
            self.allows_runtime_resume_reconcile()
        };
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_tx_journal_blocked()
            || !lifecycle_ok
        {
            return;
        }
        let rollback_ok = match self.apply_charging_settings_for_reconcile_inner(
            profile,
            None,
            ChargingSkipMask::default(),
            false,
            allow_sysfs,
            allow_ec_fallback,
        ) {
            Ok(rb) => {
                self.record_committed_charging_for_profile(profile, Some(&rb));
                true
            }
            Err(rb) => self.restore_charging_rollback(&rb, None),
        };
        drop(_reconcile_guard);
        if !rollback_ok {
            tracing::warn!(
                profile_id = %profile.id,
                "Charging apply and rollback both failed; marking charging state degraded"
            );
            self.mark_charging_degraded();
        }
    }

    fn write_platform_charging_profile_checked(
        &self,
        target: &str,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        let aborted = || {
            (if allow_during_shutdown_rollback {
                self.shutdown_wait_expired.load(Ordering::SeqCst)
            } else {
                self.write_aborted_by_shutdown()
            }) || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_ec_poisoned()
        };
        if aborted() {
            return false;
        }
        self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
        let _write_seq_guard = ChargingWriteSeqGuard(&self.charging_write_seq);
        let ok = self.platform.set_charging_profile(target).is_ok()
            && !aborted()
            && self.platform.read_charging_profile().ok().as_deref() == Some(target);
        drop(_write_seq_guard);
        ok
    }

    /// Returns `true` if the caller must invoke `mark_charging_degraded()` after releasing
    /// `hw_reconcile_lock`.
    fn reconcile_platform_charging_profile(&self, fallback: &str, caller_seq: Option<u64>) -> bool {
        let field_seq = &self.charging_op_seq.charging_profile;
        let mut last_ok = true;
        for _ in 0..4 {
            if self.shutdown_wait_expired.load(Ordering::SeqCst)
                || self.cooler_suspending.load(Ordering::SeqCst)
            {
                return false;
            }
            if self.is_ec_poisoned() {
                tracing::warn!(
                    "reconcile_platform_charging_profile skipped due to EC poison; marking mode_reapply_pending and PartialDegraded"
                );
                return true;
            }
            let seq = field_seq.seq.load(Ordering::SeqCst);
            let (committed, committed_seq) = {
                let st = self.lock_mutex(&self.charging_commit_state);
                (st.charging_profile.clone(), st.charging_profile_seq)
            };
            if committed_seq < seq
                && caller_seq != Some(seq)
                && (field_seq.in_flight.load(Ordering::SeqCst) > 1)
            {
                return false;
            }
            let target = committed
                .or_else(|| self.read_rw(&self.settings).charging_profile.clone())
                .unwrap_or_else(|| fallback.to_string());
            let ok = self.write_platform_charging_profile_checked(&target, true);
            last_ok = ok;
            if field_seq.seq.load(Ordering::SeqCst) == seq {
                if !ok
                    && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                {
                    tracing::warn!(
                        target = %target,
                        "reconcile_platform_charging_profile failed; marking mode_reapply_pending and PartialDegraded"
                    );
                    return true;
                }
                return false;
            }
        }
        if !last_ok
            && !self.shutdown_wait_expired.load(Ordering::SeqCst)
            && !self.cooler_suspending.load(Ordering::SeqCst)
        {
            tracing::warn!(
                "reconcile_platform_charging_profile failed after retries; marking mode_reapply_pending and PartialDegraded"
            );
            return true;
        }
        false
    }

    /// Returns `true` if the caller must invoke `mark_charging_degraded()` after releasing
    /// `hw_reconcile_lock`.
    fn restore_platform_charging_or_reconcile(&self, my_seq: u64, prev_hw: &str) -> bool {
        let field_seq = &self.charging_op_seq.charging_profile;
        let mut needs_degraded = false;
        if field_seq.seq.load(Ordering::SeqCst) == my_seq {
            if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                && !self.cooler_suspending.load(Ordering::SeqCst)
            {
                if self.is_ec_poisoned() {
                    tracing::warn!(
                        "restore_platform_charging_or_reconcile skipped due to EC poison; marking mode_reapply_pending and PartialDegraded"
                    );
                    return true;
                }
                let restore = self
                    .lock_mutex(&self.charging_commit_state)
                    .charging_profile
                    .clone()
                    .unwrap_or_else(|| prev_hw.to_string());
                let ok = self.write_platform_charging_profile_checked(&restore, true);
                if !ok
                    && field_seq.seq.load(Ordering::SeqCst) == my_seq
                    && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                {
                    tracing::warn!(
                        restore = %restore,
                        "restore_platform_charging_or_reconcile rollback failed; marking mode_reapply_pending and PartialDegraded"
                    );
                    needs_degraded = true;
                }
            }
            if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                needs_degraded |= self.reconcile_platform_charging_profile(prev_hw, Some(my_seq));
            }
        } else {
            needs_degraded |= self.reconcile_platform_charging_profile(prev_hw, Some(my_seq));
        }
        needs_degraded
    }

    pub(super) fn commit_platform_charging_profile(&self, desc: &str, prev_hw: &str) -> bool {
        if self.is_vendor_unsupported()
            || self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        let field_seq = &self.charging_op_seq.charging_profile;
        let in_flight = ChargingFieldInFlightGuard::enter(field_seq);
        let my_seq = field_seq.seq.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        let (_baseline_guard, prev_hw_owned) = self.register_in_flight_charging_token_baseline(
            ChargingTokenKind::ChargingProfile,
            my_seq,
            prev_hw,
        );
        let prev_hw = prev_hw_owned.as_str();
        let mut needs_degraded = false;
        let mut needs_durability_unknown = false;
        let committed = {
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            'reconcile: {
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || !self.allows_runtime_mutation()
                    || self.is_tx_journal_blocked()
                {
                    if in_flight.had_prior_in_flight()
                        && !self.write_aborted_by_shutdown()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                    {
                        needs_degraded = true;
                    }
                    break 'reconcile false;
                }
                let pre_write_seq = self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                let _write_seq_guard = ChargingWriteSeqGuard(&self.charging_write_seq);
                let write_ok = self.platform.set_charging_profile(desc).is_ok()
                    && !self.write_aborted_by_shutdown()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_ec_poisoned()
                    && self.platform.read_charging_profile().ok().as_deref() == Some(desc);
                drop(_write_seq_guard);
                let expected_post_write_seq = pre_write_seq.wrapping_add(2);
                if !write_ok || field_seq.seq.load(Ordering::SeqCst) != my_seq {
                    needs_degraded |= self.restore_platform_charging_or_reconcile(my_seq, prev_hw);
                    break 'reconcile false;
                }
                let (persisted_opt, durability_unknown) = self
                    .update_settings_with_commit_deferred(
                        |s| {
                            if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                                return None;
                            }
                            s.charging_profile = Some(desc.to_string());
                            Some(())
                        },
                        || {
                            let mut st = self.lock_mutex(&self.charging_commit_state);
                            if my_seq > st.charging_profile_seq {
                                st.charging_profile = Some(desc.to_string());
                                st.charging_profile_seq = my_seq;
                            }
                        },
                    );
                needs_durability_unknown |= durability_unknown;
                let persisted = persisted_opt.is_some();
                if !persisted {
                    needs_degraded |= self.restore_platform_charging_or_reconcile(my_seq, prev_hw);
                    break 'reconcile false;
                }
                if self.charging_write_seq.load(Ordering::SeqCst) != expected_post_write_seq
                    && field_seq.seq.load(Ordering::SeqCst) == my_seq
                    && !self.write_aborted_by_shutdown()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_tx_journal_blocked()
                {
                    if !self.allows_runtime_mutation() {
                        tracing::warn!(
                            target = %desc,
                            "commit_platform_charging_profile drift re-apply skipped because runtime mutation is disallowed; marking mode_reapply_pending and PartialDegraded"
                        );
                        needs_degraded = true;
                        break 'reconcile false;
                    }
                    if self.is_ec_poisoned() {
                        tracing::warn!(
                            target = %desc,
                            "commit_platform_charging_profile drift re-apply skipped due to EC poison; marking mode_reapply_pending and PartialDegraded"
                        );
                        needs_degraded = true;
                        break 'reconcile false;
                    }
                    if !self.write_platform_charging_profile_checked(desc, false) {
                        if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                            needs_degraded |=
                                self.reconcile_platform_charging_profile(prev_hw, Some(my_seq));
                        } else if !self.write_aborted_by_shutdown()
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                        {
                            tracing::warn!(
                                target = %desc,
                                "commit_platform_charging_profile drift re-apply failed; marking mode_reapply_pending and PartialDegraded"
                            );
                            needs_degraded = true;
                        }
                        break 'reconcile false;
                    }
                    if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                        needs_degraded |=
                            self.reconcile_platform_charging_profile(prev_hw, Some(my_seq));
                    }
                }
                !self.is_tx_journal_blocked()
            }
        }; // _reconcile_guard dropped BEFORE touching StateStore (prevents W-R2 P0-1 AB-BA deadlock!)
        if needs_durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        if needs_degraded {
            self.mark_charging_degraded();
        }
        committed
    }

    pub(super) fn get_charge_start_available_thresholds_impl(&self) -> String {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return "[]".to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return "[]".to_string();
        };
        if sysfs_blocked() {
            return "[]".to_string();
        }
        let Some(bat) = self.discover_battery_dir() else {
            return "[]".to_string();
        };
        if !self
            .sysfs
            .exists(&bat.join("charge_control_start_threshold"))
        {
            return "[]".to_string();
        }
        let avail_path = bat.join("charge_control_start_available_thresholds");
        if self.sysfs.exists(&avail_path) {
            let parsed: Vec<i32> = self
                .read_whitespace_tokens(&avail_path)
                .into_iter()
                .filter_map(|t| t.parse::<i32>().ok())
                .collect();
            if !parsed.is_empty() {
                return serde_json::to_string(&parsed).unwrap_or_else(|_| "[]".to_string());
            }
        }
        let vals: Vec<u8> =
            (ucc_core::CHARGE_START_THRESHOLD_MIN..=ucc_core::CHARGE_START_THRESHOLD_MAX).collect();
        serde_json::to_string(&vals).unwrap_or_else(|_| "[]".to_string())
    }

    pub(super) fn get_charge_end_available_thresholds_impl(&self) -> String {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return "[]".to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return "[]".to_string();
        };
        if sysfs_blocked() {
            return "[]".to_string();
        }
        let Some(bat) = self.discover_battery_dir() else {
            return "[]".to_string();
        };
        if !self.sysfs.exists(&bat.join("charge_control_end_threshold")) {
            return "[]".to_string();
        }
        let avail_path = bat.join("charge_control_end_available_thresholds");
        if self.sysfs.exists(&avail_path) {
            let parsed: Vec<i32> = self
                .read_whitespace_tokens(&avail_path)
                .into_iter()
                .filter_map(|t| t.parse::<i32>().ok())
                .collect();
            if !parsed.is_empty() {
                return serde_json::to_string(&parsed).unwrap_or_else(|_| "[]".to_string());
            }
        }
        let vals: Vec<u8> =
            (ucc_core::CHARGE_END_THRESHOLD_MIN..=ucc_core::CHARGE_END_THRESHOLD_MAX).collect();
        serde_json::to_string(&vals).unwrap_or_else(|_| "[]".to_string())
    }
}

impl LiveUccdBackend {
    /// Returns `true` when both battery charge-threshold sysfs nodes exist and
    /// `set_charge_thresholds_pair` will target sysfs rather than the platform EC backend.
    pub(super) fn has_charge_threshold_sysfs_pair(&self) -> bool {
        if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice) {
            return false;
        }
        self.discover_battery_dir().is_some_and(|bat| {
            self.sysfs
                .exists(&bat.join("charge_control_start_threshold"))
                && self.sysfs.exists(&bat.join("charge_control_end_threshold"))
        })
    }

    /// Applies and persists a `(start_percent, end_percent)` charge threshold pair under one
    /// coordinated transaction (`#63`).
    ///
    /// Uses a hardware-safe write order (`end` first when raising `end`, `start` first otherwise),
    /// verifies readback of both sysfs nodes, persists both fields in one atomic settings commit,
    /// and rolls back BOTH hardware values if either write, readback, or persistence fails.
    #[cfg(test)]
    pub(super) fn set_charge_thresholds_pair(
        &self,
        start: u8,
        end: u8,
    ) -> Result<serde_json::Value, ucc_contracts::ActionError> {
        self.set_charge_thresholds_pair_for_domain(start, end, None)
    }

    pub(super) fn set_charge_thresholds_pair_for_domain(
        &self,
        start: u8,
        end: u8,
        arbitrated_domain: Option<ucc_daemon_core::HardwareDomain>,
    ) -> Result<serde_json::Value, ucc_contracts::ActionError> {
        use ucc_contracts::{ActionError, ActionErrorCode};

        if ucc_config::is_read_only_preview() {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ReadOnlyPreview,
                "daemon is running in read-only preview mode",
            ));
        }
        if self.is_vendor_unsupported() {
            return Err(ActionError::non_retryable(
                ActionErrorCode::CapabilityUnavailable,
                "charge threshold control is unavailable on unsupported hardware",
            ));
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "daemon is shutting down or hardware operations are fenced",
            ));
        };
        if !(CHARGE_START_THRESHOLD_MIN..=CHARGE_START_THRESHOLD_MAX).contains(&start)
            || !(CHARGE_END_THRESHOLD_MIN..=CHARGE_END_THRESHOLD_MAX).contains(&end)
            || start >= end
        {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                format!(
                    "invalid charge threshold pair start={start} ({CHARGE_START_THRESHOLD_MIN}..={CHARGE_START_THRESHOLD_MAX}), end={end} ({CHARGE_END_THRESHOLD_MIN}..={CHARGE_END_THRESHOLD_MAX}), start < end required"
                ),
            ));
        }
        if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            || self.cooler_suspending.load(Ordering::SeqCst)
        {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "charge threshold update aborted by SysfsDevice domain poison or suspend",
            ));
        }
        let sysfs_paths = if arbitrated_domain == Some(ucc_daemon_core::HardwareDomain::Ec) {
            None
        } else {
            self.discover_battery_dir().and_then(|bat| {
                let start_path = bat.join("charge_control_start_threshold");
                let end_path = bat.join("charge_control_end_threshold");
                (self.sysfs.exists(&start_path) && self.sysfs.exists(&end_path))
                    .then_some((start_path, end_path))
            })
        };
        if arbitrated_domain == Some(ucc_daemon_core::HardwareDomain::SysfsDevice)
            && sysfs_paths.is_none()
        {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "charge threshold sysfs controls disappeared after SysfsDevice arbitration",
            ));
        }
        if sysfs_paths.is_none() && !self.platform.is_available() {
            return Err(ActionError::non_retryable(
                ActionErrorCode::CapabilityUnavailable,
                "charge threshold sysfs controls and platform EC backend are unavailable",
            ));
        }

        // #63 / W-R3 P1-1: Enter both charging field in-flight guards and advance monotonic
        // per-field sequence counters so concurrent single-field setters and profile rollbacks
        // cannot interleave or overwrite the committed pair.
        let start_seq_ctl = self.charging_u8_seq(true);
        let end_seq_ctl = self.charging_u8_seq(false);

        let mut degraded_rollback: Option<&'static str> = None;
        let mut force_degraded = false;
        let mut clean_rollback: Option<&'static str> = None;
        let mut needs_durability_unknown = false;
        let (result, my_start_seq, my_end_seq) = {
            let _start_in_flight = ChargingFieldInFlightGuard::enter(start_seq_ctl);
            let _end_in_flight = ChargingFieldInFlightGuard::enter(end_seq_ctl);
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                || (sysfs_paths.is_none() && self.is_ec_poisoned())
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
            {
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "charge threshold update aborted by shutdown, EC poison, lifecycle, or journal block",
                ));
            }
            if let Some((start_path, end_path)) = sysfs_paths {
                let (inflight_start, live_start) =
                    self.snapshot_charging_u8_baseline(&start_path, true, None);
                let (inflight_end, live_end) =
                    self.snapshot_charging_u8_baseline(&end_path, false, None);
                let live_end_u8 = live_end
                    .as_deref()
                    .and_then(|s| s.trim().parse::<u8>().ok());
                let prev_start = inflight_start
                    .or(live_start)
                    .and_then(|s| s.trim().parse::<u8>().ok());
                let prev_end = inflight_end
                    .or(live_end)
                    .and_then(|s| s.trim().parse::<u8>().ok());
                let (prev_start, prev_end) = match (prev_start, prev_end) {
                    (Some(prev_start), Some(prev_end)) => (prev_start, prev_end),
                    _ => {
                        return Err(ActionError::retryable(
                            ActionErrorCode::HardwareUnavailable,
                            "cannot read current charge threshold baselines",
                        ));
                    }
                };
                let my_start_seq = start_seq_ctl
                    .seq
                    .fetch_add(1, Ordering::SeqCst)
                    .wrapping_add(1);
                let my_end_seq = end_seq_ctl
                    .seq
                    .fetch_add(1, Ordering::SeqCst)
                    .wrapping_add(1);
                let res = {
                    let (_start_baseline_guard, prev_start) = self
                        .register_in_flight_charging_u8_baseline(true, my_start_seq, prev_start);
                    let (_end_baseline_guard, prev_end) =
                        self.register_in_flight_charging_u8_baseline(false, my_end_seq, prev_end);
                    let raise_end_first = end > live_end_u8.unwrap_or(prev_end);
                    let (first_ok, pre_write_seq) = if raise_end_first {
                        self.write_charging_u8_checked_with_seq(&end_path, end, false)
                    } else {
                        self.write_charging_u8_checked_with_seq(&start_path, start, false)
                    };
                    let rollback_pair_respecting_seq = |check_unchanged_first: bool,
                                                        reason: &'static str|
                     -> (
                        Option<&'static str>,
                        Option<&'static str>,
                    ) {
                        let start_sup = start_seq_ctl.seq.load(Ordering::SeqCst) != my_start_seq;
                        let end_sup = end_seq_ctl.seq.load(Ordering::SeqCst) != my_end_seq;
                        if start_sup && end_sup {
                            return (None, None);
                        }
                        if self.cooler_suspending.load(Ordering::SeqCst)
                            || self.shutdown_wait_expired.load(Ordering::SeqCst)
                        {
                            return (None, None);
                        }
                        if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice) {
                            return (None, Some(reason));
                        }
                        if start_sup != end_sup {
                            let (rb_path, rb_val, peer_ok) = if !start_sup {
                                let cur_end = self
                                    .sysfs
                                    .read(&end_path)
                                    .ok()
                                    .and_then(|v| v.trim().parse::<u8>().ok());
                                (
                                    &start_path,
                                    prev_start,
                                    cur_end.is_some_and(|ce| prev_start < ce),
                                )
                            } else {
                                let cur_start = self
                                    .sysfs
                                    .read(&start_path)
                                    .ok()
                                    .and_then(|v| v.trim().parse::<u8>().ok());
                                (
                                    &end_path,
                                    prev_end,
                                    cur_start.is_some_and(|cs| cs < prev_end),
                                )
                            };
                            if self.cooler_suspending.load(Ordering::SeqCst)
                                || self.shutdown_wait_expired.load(Ordering::SeqCst)
                            {
                                return (None, None);
                            }
                            if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                            {
                                return (None, Some(reason));
                            }
                            let already_at_prev = self
                                .sysfs
                                .read(rb_path)
                                .ok()
                                .and_then(|v| v.trim().parse::<u8>().ok())
                                == Some(rb_val);
                            let restored = already_at_prev
                                || (peer_ok
                                    && !self.cooler_suspending.load(Ordering::SeqCst)
                                    && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                    && self.write_charging_u8_checked(rb_path, rb_val, true));
                            return if restored
                                || self.shutdown_wait_expired.load(Ordering::SeqCst)
                                || self.cooler_suspending.load(Ordering::SeqCst)
                            {
                                (None, None)
                            } else {
                                (None, Some(reason))
                            };
                        }
                        let unchanged = check_unchanged_first
                            && self
                                .sysfs
                                .read(&start_path)
                                .ok()
                                .and_then(|s| s.trim().parse::<u8>().ok())
                                == Some(prev_start)
                            && self
                                .sysfs
                                .read(&end_path)
                                .ok()
                                .and_then(|s| s.trim().parse::<u8>().ok())
                                == Some(prev_end);
                        let restored = unchanged
                            || self.restore_charge_pair_hardware(
                                &start_path,
                                &end_path,
                                prev_start,
                                prev_end,
                                !raise_end_first,
                                true,
                            );
                        if restored {
                            (Some(reason), None)
                        } else if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                        {
                            (None, Some(reason))
                        } else {
                            (None, None)
                        }
                    };
                    if !first_ok {
                        // W-R3 P2-2 / W3-R3 P2-1 / R17-R4-01: Respect superseding charging_op_seq
                        // updates before rolling back hardware, and only mark degraded if restore fails.
                        let (clean, degraded) = rollback_pair_respecting_seq(
                            true,
                            "first charge threshold write failed",
                        );
                        clean_rollback = clean;
                        degraded_rollback = degraded;
                        Err(ActionError::retryable(
                            ActionErrorCode::HardwareUnavailable,
                            "first charge threshold write failed",
                        ))
                    } else {
                        let second_ok = if raise_end_first {
                            self.write_charging_u8_checked(&start_path, start, false)
                        } else {
                            self.write_charging_u8_checked(&end_path, end, false)
                        };
                        if !second_ok {
                            let (clean, degraded) = rollback_pair_respecting_seq(
                                false,
                                "second charge threshold write failed",
                            );
                            clean_rollback = clean;
                            degraded_rollback = degraded;
                            Err(ActionError::retryable(
                                ActionErrorCode::HardwareUnavailable,
                                "second charge threshold write failed",
                            ))
                        } else if start_seq_ctl.seq.load(Ordering::SeqCst) != my_start_seq
                            || end_seq_ctl.seq.load(Ordering::SeqCst) != my_end_seq
                        {
                            let start_sup =
                                start_seq_ctl.seq.load(Ordering::SeqCst) != my_start_seq;
                            let end_sup = end_seq_ctl.seq.load(Ordering::SeqCst) != my_end_seq;
                            if self.cooler_suspending.load(Ordering::SeqCst)
                                || self.shutdown_wait_expired.load(Ordering::SeqCst)
                            {
                                // Suspend or shutdown wait expired: skip sysfs rollback I/O.
                            } else if start_sup != end_sup {
                                if self.is_domain_poisoned(
                                    ucc_daemon_core::HardwareDomain::SysfsDevice,
                                ) {
                                    degraded_rollback = Some(
                                        "superseded charge threshold rollback aborted by SysfsDevice poison",
                                    );
                                } else {
                                    let (rb_path, rb_val, peer_ok) = if !start_sup {
                                        let cur_end = self
                                            .sysfs
                                            .read(&end_path)
                                            .ok()
                                            .and_then(|v| v.trim().parse::<u8>().ok());
                                        (
                                            &start_path,
                                            prev_start,
                                            cur_end.is_some_and(|ce| prev_start < ce),
                                        )
                                    } else {
                                        let cur_start = self
                                            .sysfs
                                            .read(&start_path)
                                            .ok()
                                            .and_then(|v| v.trim().parse::<u8>().ok());
                                        (
                                            &end_path,
                                            prev_end,
                                            cur_start.is_some_and(|cs| cs < prev_end),
                                        )
                                    };
                                    let restored = if !peer_ok
                                        && pre_write_seq.is_some_and(|s| {
                                            self.charging_write_seq.load(Ordering::SeqCst)
                                                == s.wrapping_add(4)
                                        }) {
                                        self.restore_charge_pair_hardware(
                                            &start_path,
                                            &end_path,
                                            prev_start,
                                            prev_end,
                                            !raise_end_first,
                                            true,
                                        )
                                    } else {
                                        peer_ok
                                            && !self.cooler_suspending.load(Ordering::SeqCst)
                                            && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                            && self.write_charging_u8_checked(rb_path, rb_val, true)
                                    };
                                    if !restored
                                        && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                        && !self.cooler_suspending.load(Ordering::SeqCst)
                                    {
                                        degraded_rollback = Some(
                                            "charge threshold pair partially superseded; failed rolling back non-superseded field",
                                        );
                                    }
                                }
                            }
                            Err(ActionError::retryable(
                                ActionErrorCode::HardwareUnavailable,
                                "charge threshold pair superseded by newer update",
                            ))
                        } else {
                            let mut superseded_during_commit = false;
                            let (persisted_opt, durability_unknown) = self
                                .update_settings_with_commit_deferred(
                                    |s| {
                                        if start_seq_ctl.seq.load(Ordering::SeqCst) != my_start_seq
                                            || end_seq_ctl.seq.load(Ordering::SeqCst) != my_end_seq
                                        {
                                            superseded_during_commit = true;
                                            return None;
                                        }
                                        s.charge_start_threshold = Some(start);
                                        s.charge_end_threshold = Some(end);
                                        Some(())
                                    },
                                    || {
                                        let mut committed =
                                            self.lock_mutex(&self.charging_commit_state);
                                        committed.start_threshold = Some(start);
                                        committed.end_threshold = Some(end);
                                        committed.start_seq = committed.start_seq.max(my_start_seq);
                                        committed.end_seq = committed.end_seq.max(my_end_seq);
                                    },
                                );
                            needs_durability_unknown |= durability_unknown;
                            let persisted = persisted_opt.is_some();
                            if superseded_during_commit {
                                let start_sup =
                                    start_seq_ctl.seq.load(Ordering::SeqCst) != my_start_seq;
                                let end_sup = end_seq_ctl.seq.load(Ordering::SeqCst) != my_end_seq;
                                if start_sup != end_sup {
                                    let restored = if self.is_domain_poisoned(
                                        ucc_daemon_core::HardwareDomain::SysfsDevice,
                                    ) || self
                                        .cooler_suspending
                                        .load(Ordering::SeqCst)
                                        || self.shutdown_wait_expired.load(Ordering::SeqCst)
                                    {
                                        false
                                    } else {
                                        let (rb_path, rb_val, peer_ok) = if !start_sup {
                                            let cur_end = self
                                                .sysfs
                                                .read(&end_path)
                                                .ok()
                                                .and_then(|v| v.trim().parse::<u8>().ok());
                                            (
                                                &start_path,
                                                prev_start,
                                                cur_end.is_some_and(|ce| prev_start < ce),
                                            )
                                        } else {
                                            let cur_start = self
                                                .sysfs
                                                .read(&start_path)
                                                .ok()
                                                .and_then(|v| v.trim().parse::<u8>().ok());
                                            (
                                                &end_path,
                                                prev_end,
                                                cur_start.is_some_and(|cs| cs < prev_end),
                                            )
                                        };
                                        if !peer_ok
                                            && pre_write_seq.is_some_and(|s| {
                                                self.charging_write_seq.load(Ordering::SeqCst)
                                                    == s.wrapping_add(4)
                                            })
                                        {
                                            self.restore_charge_pair_hardware(
                                                &start_path,
                                                &end_path,
                                                prev_start,
                                                prev_end,
                                                !raise_end_first,
                                                true,
                                            )
                                        } else {
                                            peer_ok
                                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                                && !self
                                                    .shutdown_wait_expired
                                                    .load(Ordering::SeqCst)
                                                && self.write_charging_u8_checked(
                                                    rb_path, rb_val, true,
                                                )
                                        }
                                    };
                                    if !restored
                                        && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                        && !self.cooler_suspending.load(Ordering::SeqCst)
                                    {
                                        degraded_rollback = Some(
                                                "charge threshold pair partially superseded; failed rolling back non-superseded field",
                                            );
                                    }
                                }
                                Err(ActionError::retryable(
                                    ActionErrorCode::HardwareUnavailable,
                                    "charge threshold pair superseded by newer update",
                                ))
                            } else if !persisted {
                                let (clean, degraded) = rollback_pair_respecting_seq(
                                    false,
                                    "failed to persist charge threshold pair",
                                );
                                clean_rollback = clean;
                                degraded_rollback = degraded;
                                Err(ActionError::retryable(
                                    ActionErrorCode::HardwareUnavailable,
                                    "failed to persist charge threshold pair",
                                ))
                            } else if self.is_tx_journal_blocked() {
                                Err(ActionError::retryable(
                                    ActionErrorCode::HardwareUnavailable,
                                    "charge threshold settings durability uncertain",
                                ))
                            } else {
                                let expected_post_write_seq =
                                    pre_write_seq.map(|s| s.wrapping_add(4));
                                if Some(self.charging_write_seq.load(Ordering::SeqCst))
                                    != expected_post_write_seq
                                {
                                    let start_sup =
                                        start_seq_ctl.seq.load(Ordering::SeqCst) != my_start_seq;
                                    let end_sup =
                                        end_seq_ctl.seq.load(Ordering::SeqCst) != my_end_seq;
                                    if start_sup && end_sup {
                                        Ok(serde_json::json!({
                                            "start_percent": start,
                                            "end_percent": end,
                                        }))
                                    } else if !self.write_aborted_by_shutdown()
                                        && !self.cooler_suspending.load(Ordering::SeqCst)
                                        && !self.is_domain_poisoned(
                                            ucc_daemon_core::HardwareDomain::SysfsDevice,
                                        )
                                        && !self.is_tx_journal_blocked()
                                    {
                                        if !self.allows_runtime_mutation() {
                                            tracing::warn!(
                                                    start,
                                                    end,
                                                    "set_charge_thresholds_pair drift re-apply skipped because runtime mutation is disallowed; marking mode_reapply_pending and PartialDegraded"
                                                );
                                            degraded_rollback = Some(
                                                    "charge threshold pair drift re-apply blocked by lifecycle",
                                                );
                                            Err(ActionError::retryable(
                                                    ActionErrorCode::HardwareUnavailable,
                                                    "charge threshold pair drift re-apply blocked by lifecycle",
                                                ))
                                        } else {
                                            let reapplied = if !start_sup && !end_sup {
                                                let pair_ok = self.restore_charge_pair_hardware(
                                                    &start_path,
                                                    &end_path,
                                                    start,
                                                    end,
                                                    raise_end_first,
                                                    false,
                                                );
                                                let start_sup_after =
                                                    start_seq_ctl.seq.load(Ordering::SeqCst)
                                                        != my_start_seq;
                                                let end_sup_after =
                                                    end_seq_ctl.seq.load(Ordering::SeqCst)
                                                        != my_end_seq;
                                                if !start_sup_after && !end_sup_after {
                                                    pair_ok
                                                } else if start_sup_after && end_sup_after {
                                                    let desired_start = self
                                                        .lock_mutex(&self.charging_commit_state)
                                                        .start_threshold
                                                        .unwrap_or(start);
                                                    let cur_end = (!self
                                                        .cooler_suspending
                                                        .load(Ordering::SeqCst)
                                                        && !self.is_domain_poisoned(
                                                            ucc_daemon_core::HardwareDomain::SysfsDevice,
                                                        ))
                                                    .then(|| {
                                                        self.sysfs.read(&end_path).ok().and_then(
                                                            |v| v.trim().parse::<u8>().ok(),
                                                        )
                                                    })
                                                    .flatten();
                                                    if cur_end.is_some_and(|ce| desired_start >= ce)
                                                    {
                                                        let end_ok = self
                                                            .reconcile_charging_u8_to_committed(
                                                                &end_path,
                                                                false,
                                                                end,
                                                                Some(my_end_seq),
                                                            );
                                                        let start_ok = self
                                                            .reconcile_charging_u8_to_committed(
                                                                &start_path,
                                                                true,
                                                                start,
                                                                Some(my_start_seq),
                                                            );
                                                        end_ok && start_ok
                                                    } else {
                                                        let start_ok = self
                                                            .reconcile_charging_u8_to_committed(
                                                                &start_path,
                                                                true,
                                                                start,
                                                                Some(my_start_seq),
                                                            );
                                                        let end_ok = self
                                                            .reconcile_charging_u8_to_committed(
                                                                &end_path,
                                                                false,
                                                                end,
                                                                Some(my_end_seq),
                                                            );
                                                        start_ok && end_ok
                                                    }
                                                } else {
                                                    let start_ok = if start_sup_after {
                                                        self.reconcile_charging_u8_to_committed(
                                                            &start_path,
                                                            true,
                                                            start,
                                                            Some(my_start_seq),
                                                        )
                                                    } else {
                                                        !self.cooler_suspending.load(Ordering::SeqCst)
                                                            && !self.is_domain_poisoned(
                                                                ucc_daemon_core::HardwareDomain::SysfsDevice,
                                                            )
                                                            && self
                                                                .sysfs
                                                                .read(&start_path)
                                                                .ok()
                                                                .and_then(|v| {
                                                                    v.trim().parse::<u8>().ok()
                                                                })
                                                                == Some(start)
                                                    };
                                                    let end_ok = if end_sup_after {
                                                        self.reconcile_charging_u8_to_committed(
                                                            &end_path,
                                                            false,
                                                            end,
                                                            Some(my_end_seq),
                                                        )
                                                    } else {
                                                        !self.cooler_suspending.load(Ordering::SeqCst)
                                                            && !self.is_domain_poisoned(
                                                                ucc_daemon_core::HardwareDomain::SysfsDevice,
                                                            )
                                                            && self
                                                                .sysfs
                                                                .read(&end_path)
                                                                .ok()
                                                                .and_then(|v| {
                                                                    v.trim().parse::<u8>().ok()
                                                                })
                                                                == Some(end)
                                                    };
                                                    start_ok && end_ok
                                                }
                                            } else if !start_sup {
                                                let peer_ok = !self
                                                    .cooler_suspending
                                                    .load(Ordering::SeqCst)
                                                    && !self.is_domain_poisoned(
                                                        ucc_daemon_core::HardwareDomain::SysfsDevice,
                                                    )
                                                    && self
                                                        .sysfs
                                                        .read(&end_path)
                                                        .ok()
                                                        .and_then(|v| v.trim().parse::<u8>().ok())
                                                        .is_some_and(|ce| start < ce);
                                                let ok = peer_ok
                                                    && self.write_charging_u8_checked(
                                                        &start_path,
                                                        start,
                                                        false,
                                                    );
                                                if start_seq_ctl.seq.load(Ordering::SeqCst)
                                                    != my_start_seq
                                                {
                                                    self.reconcile_charging_u8_to_committed(
                                                        &start_path,
                                                        true,
                                                        start,
                                                        Some(my_start_seq),
                                                    )
                                                } else {
                                                    ok
                                                }
                                            } else {
                                                let peer_ok = !self
                                                    .cooler_suspending
                                                    .load(Ordering::SeqCst)
                                                    && !self.is_domain_poisoned(
                                                        ucc_daemon_core::HardwareDomain::SysfsDevice,
                                                    )
                                                    && self
                                                        .sysfs
                                                        .read(&start_path)
                                                        .ok()
                                                        .and_then(|v| v.trim().parse::<u8>().ok())
                                                        .is_some_and(|cs| cs < end);
                                                let ok = peer_ok
                                                    && self.write_charging_u8_checked(
                                                        &end_path, end, false,
                                                    );
                                                if end_seq_ctl.seq.load(Ordering::SeqCst)
                                                    != my_end_seq
                                                {
                                                    self.reconcile_charging_u8_to_committed(
                                                        &end_path,
                                                        false,
                                                        end,
                                                        Some(my_end_seq),
                                                    )
                                                } else {
                                                    ok
                                                }
                                            };
                                            if !reapplied
                                                && !self.write_aborted_by_shutdown()
                                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                            {
                                                tracing::warn!(
                                                        start,
                                                        end,
                                                        "set_charge_thresholds_pair drift re-apply failed; marking mode_reapply_pending and PartialDegraded"
                                                    );
                                                degraded_rollback = Some(
                                                    "charge threshold pair drift re-apply failed",
                                                );
                                                force_degraded = true;
                                                Err(ActionError::retryable(
                                                    ActionErrorCode::HardwareUnavailable,
                                                    "charge threshold pair drift re-apply failed",
                                                ))
                                            } else {
                                                Ok(serde_json::json!({
                                                    "start_percent": start,
                                                    "end_percent": end,
                                                }))
                                            }
                                        }
                                    } else {
                                        Ok(serde_json::json!({
                                            "start_percent": start,
                                            "end_percent": end,
                                        }))
                                    }
                                } else {
                                    Ok(serde_json::json!({
                                        "start_percent": start,
                                        "end_percent": end,
                                    }))
                                }
                            }
                        }
                    }
                };
                (res, my_start_seq, my_end_seq)
            } else {
                // HA09-4: EC fallback when battery sysfs threshold nodes are absent
                // but the platform EC backend is available.
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                {
                    return Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "EC charge threshold write aborted by shutdown, suspend, or EC poison",
                    ));
                }
                let prev_ec = match self.platform.read_charge_thresholds() {
                    Ok(pair) => Some(pair),
                    Err(ucc_hardware::PlatformError::Unsupported(_)) => None,
                    Err(_) => {
                        return Err(ActionError::retryable(
                            ActionErrorCode::HardwareUnavailable,
                            "cannot read current EC charge threshold baselines",
                        ));
                    }
                };
                let pre_start_seq = start_seq_ctl.seq.load(Ordering::SeqCst);
                let pre_end_seq = end_seq_ctl.seq.load(Ordering::SeqCst);
                // Keep bit 63 clear so EC fallback baselines never collide with the
                // `tx_id | (1u64 << 63)` profile-transaction key namespace.
                const EC_FALLBACK_BASELINE_KEY: u64 = (1u64 << 63) - 1;
                let _ec_baseline_guards = prev_ec.map(|(ps, pe)| {
                    (
                        self.register_in_flight_charging_u8_baseline(
                            true,
                            EC_FALLBACK_BASELINE_KEY,
                            ps,
                        ),
                        self.register_in_flight_charging_u8_baseline(
                            false,
                            EC_FALLBACK_BASELINE_KEY,
                            pe,
                        ),
                    )
                });
                let eff_prev_ec = _ec_baseline_guards
                    .as_ref()
                    .map(|((_, ps), (_, pe))| (*ps, *pe));
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                {
                    return Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "EC charge threshold write aborted by shutdown, suspend, or EC poison",
                    ));
                }
                let pre_ec_write_seq = self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                let _ec_write_seq_guard = ChargingWriteSeqGuard(&self.charging_write_seq);
                let ec_set_res = self.platform.set_charge_thresholds(start, end);
                if let Err(ucc_hardware::PlatformError::Unsupported(msg)) = ec_set_res {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::CapabilityUnavailable,
                        msg,
                    ));
                }
                if let Err(ucc_hardware::PlatformError::InvalidArgument(msg)) = ec_set_res {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        msg,
                    ));
                }
                drop(_ec_write_seq_guard);
                let bump = |ctl: &std::sync::atomic::AtomicU64, pre: u64| {
                    ctl.compare_exchange(
                        pre,
                        pre.wrapping_add(1),
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .map_or(pre, |_| pre.wrapping_add(1))
                };
                let my_start_seq = bump(&start_seq_ctl.seq, pre_start_seq);
                let my_end_seq = bump(&end_seq_ctl.seq, pre_end_seq);
                let res = {
                    match ec_set_res {
                        Err(ucc_hardware::PlatformError::Unsupported(msg))
                        | Err(ucc_hardware::PlatformError::InvalidArgument(msg)) => {
                            degraded_rollback =
                                Some("unexpected EC charge threshold error variant");
                            Err(ActionError::non_retryable(
                                ActionErrorCode::HardwareUnavailable,
                                format!("EC charge threshold write rejected: {msg}"),
                            ))
                        }
                        Err(err) => {
                            if let Some((prev_start, prev_end)) = eff_prev_ec {
                                let unchanged = !(self.is_ec_poisoned()
                                    || self.cooler_suspending.load(Ordering::SeqCst)
                                    || self.shutdown_wait_expired.load(Ordering::SeqCst))
                                    && self.platform.read_charge_thresholds().ok()
                                        == Some((prev_start, prev_end));
                                let restored = unchanged
                                    || self.restore_ec_charge_pair_hardware(
                                        prev_start, prev_end, true,
                                    );
                                if restored {
                                    clean_rollback = Some("EC charge threshold write failed");
                                } else if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                    && !self.cooler_suspending.load(Ordering::SeqCst)
                                {
                                    degraded_rollback = Some("EC charge threshold write failed");
                                }
                            } else if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                            {
                                degraded_rollback = Some("EC charge threshold write failed");
                            }
                            Err(ActionError::retryable(
                                ActionErrorCode::HardwareUnavailable,
                                format!("EC charge threshold write failed: {err}"),
                            ))
                        }
                        Ok(()) => {
                            let readback_ok = if self.is_ec_poisoned()
                                || self.cooler_suspending.load(Ordering::SeqCst)
                                || self.write_aborted_by_shutdown()
                            {
                                false
                            } else {
                                match self.platform.read_charge_thresholds() {
                                    Ok((obs_start, obs_end)) => {
                                        obs_start == start && obs_end == end
                                    }
                                    Err(ucc_hardware::PlatformError::Unsupported(_)) => true,
                                    Err(_) => false,
                                }
                            };
                            if !readback_ok {
                                if let Some((prev_start, prev_end)) = eff_prev_ec {
                                    let restored = self.restore_ec_charge_pair_hardware(
                                        prev_start, prev_end, true,
                                    );
                                    if restored {
                                        clean_rollback =
                                            Some("EC charge threshold readback mismatch");
                                    } else if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                        && !self.cooler_suspending.load(Ordering::SeqCst)
                                    {
                                        degraded_rollback =
                                            Some("EC charge threshold readback mismatch");
                                    }
                                } else if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                    && !self.cooler_suspending.load(Ordering::SeqCst)
                                {
                                    degraded_rollback =
                                        Some("EC charge threshold readback mismatch");
                                }
                                Err(ActionError::retryable(
                                    ActionErrorCode::HardwareUnavailable,
                                    "EC charge threshold readback verification failed",
                                ))
                            } else if start_seq_ctl.seq.load(Ordering::SeqCst) != my_start_seq
                                || end_seq_ctl.seq.load(Ordering::SeqCst) != my_end_seq
                            {
                                let start_sup =
                                    start_seq_ctl.seq.load(Ordering::SeqCst) != my_start_seq;
                                let end_sup = end_seq_ctl.seq.load(Ordering::SeqCst) != my_end_seq;
                                if start_sup != end_sup {
                                    let restored = if let Some((prev_start, prev_end)) = eff_prev_ec
                                    {
                                        if self.is_ec_poisoned()
                                            || self.cooler_suspending.load(Ordering::SeqCst)
                                            || self.shutdown_wait_expired.load(Ordering::SeqCst)
                                        {
                                            false
                                        } else if let Ok((cur_s, cur_e)) =
                                            self.platform.read_charge_thresholds()
                                        {
                                            let (rb_s, rb_e) = if !start_sup {
                                                (prev_start, cur_e)
                                            } else {
                                                (cur_s, prev_end)
                                            };
                                            if rb_s < rb_e {
                                                self.restore_ec_charge_pair_hardware(
                                                    rb_s, rb_e, true,
                                                )
                                            } else if cur_s == start && cur_e == end {
                                                self.restore_ec_charge_pair_hardware(
                                                    prev_start, prev_end, true,
                                                )
                                            } else {
                                                false
                                            }
                                        } else {
                                            false
                                        }
                                    } else {
                                        false
                                    };
                                    if !restored
                                        && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                        && !self.cooler_suspending.load(Ordering::SeqCst)
                                    {
                                        degraded_rollback = Some(
                                        "EC charge threshold pair partially superseded; failed rolling back non-superseded field",
                                    );
                                    }
                                }
                                Err(ActionError::retryable(
                                    ActionErrorCode::HardwareUnavailable,
                                    "charge threshold pair superseded by newer update",
                                ))
                            } else {
                                let mut superseded_during_commit = false;
                                let (persisted_opt, durability_unknown) = self
                                    .update_settings_with_commit_deferred(
                                        |s| {
                                            if start_seq_ctl.seq.load(Ordering::SeqCst)
                                                != my_start_seq
                                                || end_seq_ctl.seq.load(Ordering::SeqCst)
                                                    != my_end_seq
                                            {
                                                superseded_during_commit = true;
                                                return None;
                                            }
                                            s.charge_start_threshold = Some(start);
                                            s.charge_end_threshold = Some(end);
                                            Some(())
                                        },
                                        || {
                                            let mut committed =
                                                self.lock_mutex(&self.charging_commit_state);
                                            committed.start_threshold = Some(start);
                                            committed.end_threshold = Some(end);
                                            committed.start_seq =
                                                committed.start_seq.max(my_start_seq);
                                            committed.end_seq = committed.end_seq.max(my_end_seq);
                                        },
                                    );
                                needs_durability_unknown |= durability_unknown;
                                let persisted = persisted_opt.is_some();
                                if superseded_during_commit {
                                    let start_sup =
                                        start_seq_ctl.seq.load(Ordering::SeqCst) != my_start_seq;
                                    let end_sup =
                                        end_seq_ctl.seq.load(Ordering::SeqCst) != my_end_seq;
                                    if start_sup != end_sup {
                                        let restored = if let Some((prev_start, prev_end)) =
                                            eff_prev_ec
                                        {
                                            if self.is_ec_poisoned()
                                                || self.cooler_suspending.load(Ordering::SeqCst)
                                                || self.shutdown_wait_expired.load(Ordering::SeqCst)
                                            {
                                                false
                                            } else if let Ok((cur_s, cur_e)) =
                                                self.platform.read_charge_thresholds()
                                            {
                                                let (rb_s, rb_e) = if !start_sup {
                                                    (prev_start, cur_e)
                                                } else {
                                                    (cur_s, prev_end)
                                                };
                                                if rb_s < rb_e {
                                                    self.restore_ec_charge_pair_hardware(
                                                        rb_s, rb_e, true,
                                                    )
                                                } else if cur_s == start && cur_e == end {
                                                    self.restore_ec_charge_pair_hardware(
                                                        prev_start, prev_end, true,
                                                    )
                                                } else {
                                                    false
                                                }
                                            } else {
                                                false
                                            }
                                        } else {
                                            false
                                        };
                                        if !restored
                                            && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                            && !self.cooler_suspending.load(Ordering::SeqCst)
                                        {
                                            degraded_rollback = Some(
                                            "EC charge threshold pair partially superseded; failed rolling back non-superseded field",
                                        );
                                        }
                                    }
                                    Err(ActionError::retryable(
                                        ActionErrorCode::HardwareUnavailable,
                                        "charge threshold pair superseded by newer update",
                                    ))
                                } else if !persisted {
                                    if let Some((prev_start, prev_end)) = eff_prev_ec {
                                        let restored = self.restore_ec_charge_pair_hardware(
                                            prev_start, prev_end, true,
                                        );
                                        if restored {
                                            clean_rollback =
                                                Some("failed to persist charge threshold pair");
                                        } else if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                            && !self.cooler_suspending.load(Ordering::SeqCst)
                                        {
                                            degraded_rollback =
                                                Some("failed to persist charge threshold pair");
                                        }
                                    } else if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                        && !self.cooler_suspending.load(Ordering::SeqCst)
                                    {
                                        degraded_rollback =
                                            Some("failed to persist charge threshold pair");
                                    }
                                    Err(ActionError::retryable(
                                        ActionErrorCode::HardwareUnavailable,
                                        "failed to persist charge threshold pair",
                                    ))
                                } else if self.is_tx_journal_blocked() {
                                    Err(ActionError::retryable(
                                        ActionErrorCode::HardwareUnavailable,
                                        "charge threshold settings durability uncertain",
                                    ))
                                } else {
                                    let expected_post_ec_seq = pre_ec_write_seq.wrapping_add(2);
                                    if self.charging_write_seq.load(Ordering::SeqCst)
                                        != expected_post_ec_seq
                                    {
                                        let start_sup = start_seq_ctl.seq.load(Ordering::SeqCst)
                                            != my_start_seq;
                                        let end_sup =
                                            end_seq_ctl.seq.load(Ordering::SeqCst) != my_end_seq;
                                        if !start_sup
                                            && !end_sup
                                            && !self.write_aborted_by_shutdown()
                                            && !self.cooler_suspending.load(Ordering::SeqCst)
                                            && !self.is_tx_journal_blocked()
                                        {
                                            if !self.allows_runtime_mutation() {
                                                degraded_rollback = Some(
                                                "EC charge threshold pair drift re-apply blocked by lifecycle",
                                            );
                                                Err(ActionError::retryable(
                                                ActionErrorCode::HardwareUnavailable,
                                                "EC charge threshold pair drift re-apply blocked by lifecycle",
                                            ))
                                            } else if !self
                                                .restore_ec_charge_pair_hardware(start, end, false)
                                                && !self.write_aborted_by_shutdown()
                                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                            {
                                                degraded_rollback = Some(
                                                "EC charge threshold pair drift re-apply failed",
                                            );
                                                Err(ActionError::retryable(
                                                ActionErrorCode::HardwareUnavailable,
                                                "EC charge threshold pair drift re-apply failed",
                                            ))
                                            } else {
                                                Ok(serde_json::json!({
                                                    "start_percent": start,
                                                    "end_percent": end,
                                                }))
                                            }
                                        } else {
                                            Ok(serde_json::json!({
                                                "start_percent": start,
                                                "end_percent": end,
                                            }))
                                        }
                                    } else {
                                        Ok(serde_json::json!({
                                            "start_percent": start,
                                            "end_percent": end,
                                        }))
                                    }
                                }
                            }
                        }
                    }
                };
                (res, my_start_seq, my_end_seq)
            }
        }; // _reconcile_guard dropped BEFORE touching StateStore (prevents W-R2 P0-1 AB-BA deadlock!)

        if needs_durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        let start_seq = start_seq_ctl.seq.load(Ordering::SeqCst);
        let end_seq = end_seq_ctl.seq.load(Ordering::SeqCst);
        let is_latest_pair = start_seq == my_start_seq && end_seq == my_end_seq;
        let both_superseded = start_seq != my_start_seq && end_seq != my_end_seq;
        if let Some(reason) = degraded_rollback {
            if !both_superseded || force_degraded {
                return Err(self.paired_charge_rollback_error(reason, false));
            }
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                format!("{reason} (superseded by newer charge threshold update)"),
            ));
        }
        if let Some(reason) = clean_rollback {
            return Err(self.paired_charge_rollback_error(reason, true));
        }
        if result.is_ok() && is_latest_pair {
            // W-R3 P2-3 / W2-R3 P2-7 / R13-CC-01: Clear PartialDegraded back to Converged only if
            // no newer pair superseded us and all Converged preconditions hold.
            self.facade.state_store().commit_transition(|st| {
                let active_lease = self.facade.active_temp_profile_lease_target();
                let effective_target = active_lease
                    .as_deref()
                    .unwrap_or(st.desired.base_profile_id.as_str());
                let temp_profile_diverges = !effective_target.is_empty()
                    && st.desired.active_profile_id != effective_target;
                if !st.applied.mode_reapply_pending
                    && !temp_profile_diverges
                    && *st.transition_status == ucc_daemon_core::TransitionStatus::PartialDegraded
                    && self.facade.can_converge_status_preconditions(
                        st.observed.lifecycle,
                        st.observed.thermal_safety,
                        st.applied.durability_unknown,
                        &st.observed.domain_health,
                    )
                {
                    *st.transition_status = ucc_daemon_core::TransitionStatus::Converged;
                }
            });
        }
        result
    }

    fn restore_charge_pair_hardware(
        &self,
        start_path: &Path,
        end_path: &Path,
        prev_start: u8,
        prev_end: u8,
        restore_end_first: bool,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        let shutdown_blocked = || {
            if allow_during_shutdown_rollback {
                self.shutdown_wait_expired.load(Ordering::SeqCst)
            } else {
                self.write_aborted_by_shutdown()
            }
        };
        if shutdown_blocked()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return false;
        }
        let cur_end = self
            .sysfs
            .read(end_path)
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok());
        let effective_end_first = cur_end.map_or(restore_end_first, |ce| prev_start >= ce);
        let (a_ok, b_ok) = if effective_end_first {
            (
                self.write_charging_u8_checked(end_path, prev_end, allow_during_shutdown_rollback),
                self.write_charging_u8_checked(
                    start_path,
                    prev_start,
                    allow_during_shutdown_rollback,
                ),
            )
        } else {
            (
                self.write_charging_u8_checked(
                    start_path,
                    prev_start,
                    allow_during_shutdown_rollback,
                ),
                self.write_charging_u8_checked(end_path, prev_end, allow_during_shutdown_rollback),
            )
        };
        if !a_ok
            || !b_ok
            || shutdown_blocked()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return false;
        }
        let obs_start = self
            .sysfs
            .read(start_path)
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok());
        let obs_end = self
            .sysfs
            .read(end_path)
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok());
        obs_start == Some(prev_start) && obs_end == Some(prev_end)
    }

    fn restore_ec_charge_pair_hardware(
        &self,
        prev_start: u8,
        prev_end: u8,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        let shutdown_blocked = || {
            if allow_during_shutdown_rollback {
                self.shutdown_wait_expired.load(Ordering::SeqCst)
            } else {
                self.write_aborted_by_shutdown()
            }
        };
        if shutdown_blocked()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
        {
            return false;
        }
        self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
        let _write_seq_guard = ChargingWriteSeqGuard(&self.charging_write_seq);
        let res = self.platform.set_charge_thresholds(prev_start, prev_end);
        drop(_write_seq_guard);
        if res.is_err()
            || shutdown_blocked()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
        {
            return false;
        }
        match self.platform.read_charge_thresholds() {
            Ok((obs_start, obs_end)) => obs_start == prev_start && obs_end == prev_end,
            Err(ucc_hardware::PlatformError::Unsupported(_)) => true,
            Err(_) => false,
        }
    }

    fn paired_charge_rollback_error(
        &self,
        reason: &str,
        rollback_confirmed: bool,
    ) -> ucc_contracts::ActionError {
        if !rollback_confirmed {
            self.mark_charging_degraded();
            ucc_contracts::ActionError::retryable(
                ucc_contracts::ActionErrorCode::HardwareUnavailable,
                format!(
                    "{reason}; degraded: unable to confirm restoration of prior charge thresholds"
                ),
            )
        } else {
            ucc_contracts::ActionError::retryable(
                ucc_contracts::ActionErrorCode::HardwareUnavailable,
                format!("{reason}; prior charge thresholds restored"),
            )
        }
    }
}

#[cfg(test)]
mod r3_r4_01_charging_seq_tests {
    use super::*;
    use crate::backend::{LidPolicyConfig, UccdDependencies};
    use std::sync::Arc;
    use std::time::Duration;
    use ucc_config::ConfigManager;
    use ucc_hardware::{
        default_process_runner, MockPlatformBackend, MockSysfs, PlatformCapabilities,
        PowerDeviceController, Sysfs, TelemetryConfig,
    };
    use ucc_lighting::MockLightingTransport;

    #[test]
    fn r3_r4_01_apply_charging_reconcile_without_sysfs_nodes_does_not_bump_op_seq() {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        let mut caps = PlatformCapabilities::default();
        caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
        caps.device.charging_thresholds = true;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        let lighting = Arc::new(MockLightingTransport::new());
        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "Test Laptop".into(),
            platform,
            sysfs: sysfs as Arc<dyn Sysfs>,
            lighting_transport: lighting,
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: LidPolicyConfig {
                ignore_lid_on_ac: true,
                ac_unplug_debounce: Duration::from_secs(3),
            },
        });
        backend.activate_hardware();

        // Persist fallback charge thresholds in settings.json (simulating EC-fallback hardware
        // with no /sys/class/power_supply/BAT*/charge_control_*_threshold sysfs nodes).
        {
            let mut s = backend.write_rw(&backend.settings);
            s.charge_start_threshold = Some(40);
            s.charge_end_threshold = Some(100);
        }

        let start_seq_before = backend
            .charging_op_seq
            .start_threshold
            .seq
            .load(Ordering::SeqCst);
        let end_seq_before = backend
            .charging_op_seq
            .end_threshold
            .seq
            .load(Ordering::SeqCst);

        let prof = backend.read_rw(&backend.active_profile).clone();
        let res = backend.apply_charging_settings_for_reconcile(
            &prof,
            None,
            ChargingSkipMask::default(),
            false,
        );
        assert!(res.is_ok(), "no-op EC-fallback reconcile should succeed");

        assert_eq!(
            backend
                .charging_op_seq
                .start_threshold
                .seq
                .load(Ordering::SeqCst),
            start_seq_before,
            "start_threshold.seq must not be bumped when sysfs node is absent"
        );
        assert_eq!(
            backend
                .charging_op_seq
                .end_threshold
                .seq
                .load(Ordering::SeqCst),
            end_seq_before,
            "end_threshold.seq must not be bumped when sysfs node is absent"
        );

        backend.shutdown();
    }

    #[test]
    fn r7_r4_01_set_charge_thresholds_pair_does_not_bump_seq_on_baseline_readback_error() {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        let bat = tmp.path().join("sys/class/power_supply/BAT0");
        // Both sysfs nodes exist, but contain unparseable content so baseline readback fails.
        sysfs.set_file(bat.join("type"), "Battery");
        sysfs.set_file(bat.join("charge_control_start_threshold"), "invalid");
        sysfs.set_file(bat.join("charge_control_end_threshold"), "invalid");

        let mut caps = PlatformCapabilities::default();
        caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
        caps.device.charging_thresholds = true;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        let lighting = Arc::new(MockLightingTransport::new());
        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "Test Laptop".into(),
            platform,
            sysfs: sysfs as Arc<dyn Sysfs>,
            lighting_transport: lighting,
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: LidPolicyConfig {
                ignore_lid_on_ac: true,
                ac_unplug_debounce: Duration::from_secs(3),
            },
        });
        backend.activate_hardware();

        let start_seq_before = backend
            .charging_op_seq
            .start_threshold
            .seq
            .load(Ordering::SeqCst);
        let end_seq_before = backend
            .charging_op_seq
            .end_threshold
            .seq
            .load(Ordering::SeqCst);

        let res = backend.set_charge_thresholds_pair(60, 80);
        assert!(
            res.is_err(),
            "set_charge_thresholds_pair must fail when baseline readback is invalid"
        );
        assert_eq!(
            backend
                .charging_op_seq
                .start_threshold
                .seq
                .load(Ordering::SeqCst),
            start_seq_before,
            "start_threshold.seq must not be bumped when baseline readback fails"
        );
        assert_eq!(
            backend
                .charging_op_seq
                .end_threshold
                .seq
                .load(Ordering::SeqCst),
            end_seq_before,
            "end_threshold.seq must not be bumped when baseline readback fails"
        );

        backend.shutdown();
    }
}
