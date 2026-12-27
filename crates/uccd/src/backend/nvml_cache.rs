// SPDX-License-Identifier: GPL-3.0-or-later

//! NVML/cTGP sysfs/platform control and unified NVIDIA power-limit cache (`ISSUE-08`, `ISSUE-23`, `ADR-04`).

use super::LiveUccdBackend;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use ucc_hardware::TelemetrySnapshot;

/// Allowed NVIDIA GPU power offset bounds in watts (SSOT: `ucc_dbus`).
pub use ucc_dbus::{NVIDIA_POWER_OFFSET_MAX_W, NVIDIA_POWER_OFFSET_MIN_W};

/// Unified NVIDIA power-limit baseline, applied offset, and invalidation epoch under one lock.
#[derive(Debug, Default)]
pub(super) struct NvmlPowerCache {
    pub(super) default_power_limit_w: Option<(String, f64)>,
    pub(super) power_offset: Option<i32>,
    pub(super) cache_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NvmlApplyOutcome {
    Applied(i32),
    AppliedStaleEpoch(i32),
    DeferredGpuSuspended,
    Failed,
}

fn valid_positive_watts(v: Option<f64>) -> Option<f64> {
    v.filter(|w| w.is_finite() && *w > 0.0)
}

impl LiveUccdBackend {
    /// Lazily retries `NvmlWrapper::new` (`UCC-14`) after startup deferred initialization due
    /// to `NvmlError::GpuSuspended` (D3cold). Because `NvmlWrapper::new` runs
    /// `check_pre_load_power_guard` before loading `libnvidia-ml.so`, retrying while the GPU is
    /// still suspended never loads NVML or wakes the dGPU.
    pub(super) fn try_lazy_init_nvml_if_gpu_active(&self) -> bool {
        self.try_lazy_init_nvml_with(|| {
            ucc_hardware::NvmlWrapper::new(ucc_hardware::NvidiaPowerGuard::default())
        })
    }

    /// Resets the permanent-unavailability latch so integration tests can exercise
    /// `GpuSuspended -> retry -> NoGpuFound` deterministically on hosts without an NVIDIA GPU.
    #[doc(hidden)]
    pub fn reset_nvml_unavailable_for_test(&self) {
        if let Some(handle) = self.take_nvml_init_handle() {
            let _ = handle.join();
        }
        self.nvml_permanently_unavailable
            .store(false, Ordering::Release);
    }

    /// Testable inner helper for lazy NVML initialization (`UCC-14`).
    pub fn try_lazy_init_nvml_with<F>(&self, init: F) -> bool
    where
        F: FnOnce() -> Result<ucc_hardware::NvmlWrapper, ucc_hardware::NvmlError>,
    {
        if self.nvml.get().is_some()
            || self.nvml_permanently_unavailable.load(Ordering::Acquire)
            || self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return false;
        }
        if self
            .nvml_lazy_init_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        struct LazyInitGuard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for LazyInitGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = LazyInitGuard(&self.nvml_lazy_init_in_flight);

        if self.nvml.get().is_some()
            || self.nvml_permanently_unavailable.load(Ordering::Acquire)
            || self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return false;
        }

        match init() {
            Ok(wrapper) => {
                if self.write_aborted_by_shutdown() {
                    return false;
                }
                let nvml = std::sync::Arc::new(wrapper);
                if self.nvml.set(std::sync::Arc::clone(&nvml)).is_ok() {
                    let mut tel = self.lock_mutex(&self.telemetry);
                    let d0 = tel.dgpu_d0_metrics();
                    *tel = ucc_hardware::TelemetryCollector::new(
                        std::sync::Arc::clone(&self.sysfs),
                        ucc_hardware::TelemetryConfig {
                            sys_root: self.sys_root.clone(),
                            nvml: Some(nvml),
                            ..Default::default()
                        },
                        std::sync::Arc::clone(&self.history),
                    );
                    tel.set_dgpu_d0_metrics(d0);
                    drop(tel);
                    self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
                    self.nvml_ctgp_reapply_pending.store(true, Ordering::SeqCst);
                    true
                } else {
                    false
                }
            }
            Err(ucc_hardware::NvmlError::GpuSuspended) => false,
            Err(ucc_hardware::NvmlError::NoGpuFound) => {
                self.nvml_permanently_unavailable
                    .store(true, Ordering::Release);
                tracing::debug!("No NVIDIA GPU found during lazy NVML init; disabling retries");
                false
            }
            Err(err) => {
                self.nvml_permanently_unavailable
                    .store(true, Ordering::Release);
                tracing::warn!(%err, "Lazy NVML init permanently unavailable; disabling retries");
                false
            }
        }
    }

    /// Clears cached NVML power baseline metadata so subsequent telemetry reads re-query live
    /// GPU power limits after profile switches, `PWUP` transitions, or system resume.
    pub(super) fn invalidate_nvml_power_caches(&self) {
        if let Some(nvml) = self.nvml.get() {
            nvml.invalidate_static_metadata_cache();
        }
        // Acquire `latest_telemetry` before `nvml_power_cache` (matching `poll_telemetry_once`
        // lock DAG) so snapshot clearing and epoch/baseline invalidation are atomic.
        let mut latest = self.write_rw(&self.latest_telemetry);
        if let Some(ref mut snap_arc) = *latest {
            let snap = std::sync::Arc::make_mut(snap_arc);
            if let Some(ref mut dgpu) = snap.dgpu {
                dgpu.default_power_limit_w = None;
                dgpu.max_power_limit_w = None;
                dgpu.enforced_power_limit_w = None;
            }
        }
        let mut cache = self.lock_mutex(&self.nvml_power_cache);
        cache.cache_epoch = cache.cache_epoch.wrapping_add(1);
        cache.default_power_limit_w = None;
        cache.power_offset = None;
    }

    /// Returns the cached NVIDIA default power limit (watts) if populated.
    pub(super) fn cached_nvidia_default_power_limit_w(&self) -> Option<f64> {
        self.lock_mutex(&self.nvml_power_cache)
            .default_power_limit_w
            .as_ref()
            .map(|(_, base_w)| *base_w)
    }

    /// Re-polls telemetry once (D3cold-safe) when a preceding `invalidate_nvml_power_caches()`
    /// cleared cached dGPU power limits on an awake GPU, so callers immediately see fresh limits.
    pub fn refresh_nvml_power_telemetry_if_cleared(&self) {
        if !self.sensor_data_collection.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
            || self.nvml.get().is_none()
        {
            return;
        }
        let needs_refresh = self
            .read_rw(&self.latest_telemetry)
            .as_ref()
            .and_then(|s| s.dgpu.as_ref())
            .is_some_and(|d| d.bdf.is_some() && d.default_power_limit_w.is_none());
        if needs_refresh {
            let _ = self.poll_telemetry_once();
        }
    }

    pub(super) fn reapply_nvml_ctgp_if_pending(&self, snap: Option<&TelemetrySnapshot>) {
        if !self.nvml_ctgp_reapply_pending.load(Ordering::SeqCst) {
            return;
        }
        if !self.capabilities.device.ctgp_supported {
            self.nvml_ctgp_reapply_pending
                .store(false, Ordering::SeqCst);
            self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
            return;
        }
        if !self.hardware_activated.load(Ordering::SeqCst)
            || self.hardware_activation_pending.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || ucc_config::is_read_only_preview()
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return;
        }
        let has_nvml = self.nvml_wrapper().is_some();
        if !has_nvml {
            return;
        }
        // Fast-path: if the active profile needs no cTGP offset or it is already applied,
        // clear the pending flag immediately without probing sysfs/EC every 200ms (`U6-OPT1`).
        if self.in_flight_profile_txs.load(Ordering::SeqCst) > 0 {
            return;
        }
        let desired_fast = self.read_rw(&self.active_profile).nvidia_ctgp_offset;
        let no_work_needed = match desired_fast {
            None => true,
            Some(offset) => self.lock_mutex(&self.nvml_power_cache).power_offset == Some(offset),
        };
        if no_work_needed {
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.in_flight_profile_txs.load(Ordering::SeqCst) > 0 {
                return;
            }
            let desired_locked = self.read_rw(&self.active_profile).nvidia_ctgp_offset;
            let done_locked = match desired_locked {
                None => true,
                Some(offset) => {
                    self.lock_mutex(&self.nvml_power_cache).power_offset == Some(offset)
                }
            };
            if done_locked {
                self.nvml_ctgp_reapply_pending
                    .store(false, Ordering::SeqCst);
                self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
                return;
            }
        }
        let dgpu_bdf = snap
            .and_then(|s| s.dgpu.as_ref())
            .and_then(|d| d.bdf.clone())
            .or_else(|| {
                self.read_rw(&self.latest_telemetry)
                    .as_ref()
                    .and_then(|s| s.dgpu.as_ref())
                    .and_then(|d| d.bdf.clone())
            });
        let has_baseline = self
            .lock_mutex(&self.nvml_power_cache)
            .default_power_limit_w
            .as_ref()
            .is_some_and(|(_, w)| w.is_finite() && *w > 0.0)
            || snap.and_then(|s| s.dgpu.as_ref()).is_some_and(|d| {
                valid_positive_watts(d.default_power_limit_w)
                    .or_else(|| valid_positive_watts(d.max_power_limit_w))
                    .or_else(|| valid_positive_watts(d.enforced_power_limit_w))
                    .is_some()
            });
        let domain = self.nvidia_power_offset_domain();
        if self.is_domain_poisoned(domain) {
            return;
        }
        let has_non_nvml_ctrl = !matches!(domain, ucc_daemon_core::HardwareDomain::Nvml);
        if !has_non_nvml_ctrl {
            if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice) {
                return;
            }
            if !(dgpu_bdf.is_some() && has_baseline) {
                return;
            }
            // If using the NVML path while the dGPU is suspended (D3cold), defer before
            // contending on `hw_reconcile_lock` so we reapply cleanly once the dGPU wakes.
            if let Some(ref bdf) = dgpu_bdf {
                let status_path = self
                    .sys_root
                    .join("sys/bus/pci/devices")
                    .join(bdf)
                    .join("power/runtime_status");
                let mut is_active = true;
                if self
                    .sysfs
                    .read_with_str(&status_path, &mut |status| {
                        is_active = status.trim() == "active";
                    })
                    .is_ok()
                    && !is_active
                {
                    return;
                }
            }
        }
        let _ = self.run_arbited_write(
            domain,
            ucc_daemon_core::ArbiterPriority::P4Telemetry,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return;
                };
                let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_domain_poisoned(domain)
                    || (!has_non_nvml_ctrl
                        && self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice))
                    || !self.allows_runtime_mutation()
                    || self.is_tx_journal_blocked()
                    || !self.nvml_ctgp_reapply_pending.load(Ordering::SeqCst)
                    || self.in_flight_profile_txs.load(Ordering::SeqCst) > 0
                {
                    return;
                }
                let desired_offset = self.read_rw(&self.active_profile).nvidia_ctgp_offset;
                match desired_offset {
                    None => {
                        self.nvml_ctgp_reapply_pending
                            .store(false, Ordering::SeqCst);
                        self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
                    }
                    Some(offset)
                        if self.lock_mutex(&self.nvml_power_cache).power_offset == Some(offset) =>
                    {
                        self.nvml_ctgp_reapply_pending
                            .store(false, Ordering::SeqCst);
                        self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
                    }
                    Some(offset) => {
                        match self.set_nvidia_power_offset_internal_outcome(
                            offset,
                            false,
                            Some(domain),
                        ) {
                            NvmlApplyOutcome::Applied(_) => {
                                self.nvml_ctgp_reapply_pending
                                    .store(false, Ordering::SeqCst);
                                self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
                            }
                            NvmlApplyOutcome::AppliedStaleEpoch(_) => {
                                self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
                                tracing::debug!(
                                    offset,
                                    "Deferred NVML cTGP offset reapply verified against stale cache epoch; keeping reapply pending"
                                );
                            }
                            NvmlApplyOutcome::DeferredGpuSuspended => {
                                tracing::debug!(
                                    offset,
                                    "Deferred NVML cTGP offset reapply skipped while dGPU is suspended; will retry"
                                );
                            }
                            NvmlApplyOutcome::Failed => {
                                let failures = self
                                    .nvml_ctgp_reapply_failures
                                    .fetch_add(1, Ordering::SeqCst)
                                    .saturating_add(1);
                                if failures >= 5 {
                                    self.nvml_ctgp_reapply_pending
                                        .store(false, Ordering::SeqCst);
                                    self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
                                    tracing::warn!(
                                        offset,
                                        attempts = failures,
                                        "Deferred NVML cTGP offset reapply failed after {} attempts; giving up",
                                        failures
                                    );
                                } else {
                                    tracing::debug!(
                                        offset,
                                        attempt = failures,
                                        "Deferred NVML cTGP offset reapply failed; will retry"
                                    );
                                }
                            }
                        }
                    }
                }
            },
        );
    }

    pub(super) fn record_nvidia_baseline_if_needed(
        &self,
        snap: &TelemetrySnapshot,
        cache_epoch: u64,
    ) {
        if let Some(ref dgpu) = snap.dgpu {
            let immutable_base = valid_positive_watts(dgpu.default_power_limit_w)
                .or_else(|| valid_positive_watts(dgpu.max_power_limit_w))
                .or_else(|| valid_positive_watts(dgpu.enforced_power_limit_w));
            if let (Some(ref bdf), Some(base_w)) = (&dgpu.bdf, immutable_base) {
                let mut cache = self.lock_mutex(&self.nvml_power_cache);
                if cache.cache_epoch != cache_epoch {
                    return;
                }
                if cache
                    .default_power_limit_w
                    .as_ref()
                    .is_none_or(|(stored_bdf, w)| stored_bdf != bdf || !w.is_finite() || *w <= 0.0)
                {
                    cache.default_power_limit_w = Some((bdf.clone(), base_w));
                }
            }
        }
    }

    pub(super) fn nvidia_ctgp_sysfs_path(&self) -> Option<PathBuf> {
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return None;
        }
        for rel in [
            "sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset",
            "sys/devices/platform/tuxedo_nvidia_ctgp/ctgp_offset",
        ] {
            let p = self.sys_root.join(rel);
            if self.sysfs.exists(&p) {
                return Some(p);
            }
        }
        None
    }

    pub fn nvidia_power_offset(&self) -> Option<i32> {
        self.lock_mutex(&self.nvml_power_cache).power_offset
    }

    pub(super) fn has_ctgp_controller(&self) -> bool {
        if !self.capabilities.device.ctgp_supported {
            return false;
        }
        if self.nvidia_ctgp_sysfs_path().is_some() {
            return true;
        }
        if self.is_ec_poisoned()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
        {
            return false;
        }
        if self.platform.read_ctgp_limits().is_some() {
            return !self.is_ec_poisoned();
        }
        if self.nvml_wrapper().is_some() {
            return self
                .read_rw(&self.latest_telemetry)
                .as_ref()
                .and_then(|s| s.dgpu.as_ref().and_then(|d| d.bdf.as_ref()))
                .is_some();
        }
        false
    }

    pub(super) fn set_nvidia_power_offset_impl_for_domain(
        &self,
        offset: i32,
        arbitrated_domain: Option<ucc_daemon_core::HardwareDomain>,
    ) -> bool {
        if self.is_tx_journal_blocked() {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if self.is_tx_journal_blocked() {
            return false;
        }
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        let bound_domain = arbitrated_domain.unwrap_or_else(|| self.nvidia_power_offset_domain());
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(bound_domain)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        let prev_hw_offset = self.snapshot_unmanaged_ctgp_baseline(0);
        let Some(applied_offset) = self.set_nvidia_power_offset_internal_checked_for_domain(
            offset,
            false,
            arbitrated_domain,
        ) else {
            return false;
        };
        let target_profile_offset =
            if (NVIDIA_POWER_OFFSET_MIN_W..=NVIDIA_POWER_OFFSET_MAX_W).contains(&applied_offset) {
                Some(applied_offset)
            } else {
                None
            };
        let (persisted, durability_unknown) = self.persist_active_profile_and_settings_deferred(
            |_| {},
            |prof| {
                prof.nvidia_ctgp_offset = target_profile_offset;
            },
        );
        if !persisted {
            let restored =
                self.restore_ctgp_baseline_for_domain(prev_hw_offset, None, arbitrated_domain);
            {
                let mut baselines = self.lock_mutex(&self.in_flight_ctgp_baselines);
                *self.lock_mutex(&self.last_direct_ctgp_offset) =
                    if restored { prev_hw_offset } else { None };
                self.ctgp_commit_seq.fetch_add(1, Ordering::SeqCst);
                if restored {
                    if let Some(prev) = prev_hw_offset {
                        for (_, base) in baselines.iter_mut() {
                            *base = prev;
                        }
                    } else {
                        baselines.clear();
                    }
                } else {
                    baselines.clear();
                }
            }
            drop(_reconcile_guard);
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            if !restored
                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                && !self.cooler_suspending.load(Ordering::SeqCst)
            {
                self.set_mode_reapply_pending(true);
                self.facade.state_store().commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                    }
                });
            }
            return false;
        }
        let updated = {
            let mut active = self.write_rw(&self.active_profile);
            active.nvidia_ctgp_offset = target_profile_offset;
            active.clone()
        };
        self.sync_latest_committed_profile(&updated);
        {
            let mut latest = self.lock_mutex(&self.latest_committed_profile);
            if let Some(ref mut rec) = *latest {
                rec.hw_ctgp = Some(applied_offset);
            }
        }
        {
            let mut baselines = self.lock_mutex(&self.in_flight_ctgp_baselines);
            *self.lock_mutex(&self.last_direct_ctgp_offset) = Some(applied_offset);
            self.ctgp_commit_seq.fetch_add(1, Ordering::SeqCst);
            for (_, base) in baselines.iter_mut() {
                *base = applied_offset;
            }
        }
        if !durability_unknown && !self.is_tx_journal_blocked() {
            self.emit_profile_changed(&updated);
        }
        drop(_reconcile_guard);
        if durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        !self.is_tx_journal_blocked()
    }

    pub(super) fn set_nvidia_power_offset_internal_checked(
        &self,
        offset: i32,
        allow_during_shutdown_rollback: bool,
    ) -> Option<i32> {
        self.set_nvidia_power_offset_internal_checked_for_domain(
            offset,
            allow_during_shutdown_rollback,
            None,
        )
    }

    fn set_nvidia_power_offset_internal_checked_for_domain(
        &self,
        offset: i32,
        allow_during_shutdown_rollback: bool,
        arbitrated_domain: Option<ucc_daemon_core::HardwareDomain>,
    ) -> Option<i32> {
        match self.set_nvidia_power_offset_internal_outcome(
            offset,
            allow_during_shutdown_rollback,
            arbitrated_domain,
        ) {
            NvmlApplyOutcome::Applied(applied) | NvmlApplyOutcome::AppliedStaleEpoch(applied) => {
                Some(applied)
            }
            NvmlApplyOutcome::DeferredGpuSuspended | NvmlApplyOutcome::Failed => None,
        }
    }

    fn set_nvidia_power_offset_internal_outcome(
        &self,
        offset: i32,
        allow_during_shutdown_rollback: bool,
        arbitrated_domain: Option<ucc_daemon_core::HardwareDomain>,
    ) -> NvmlApplyOutcome {
        let aborted = || {
            let shutdown_aborted = if allow_during_shutdown_rollback {
                self.shutdown_wait_expired.load(Ordering::SeqCst)
            } else {
                self.write_aborted_by_shutdown()
            };
            shutdown_aborted || self.cooler_suspending.load(Ordering::SeqCst)
        };
        if ucc_config::is_read_only_preview()
            || aborted()
            || !self.capabilities.device.ctgp_supported
            || (!allow_during_shutdown_rollback
                && !(NVIDIA_POWER_OFFSET_MIN_W..=NVIDIA_POWER_OFFSET_MAX_W).contains(&offset))
        {
            return NvmlApplyOutcome::Failed;
        }

        // Priority aligned with `read_ctgp_baseline`: sysfs -> platform -> NVML.
        // W19-05: When invoked under a specific arbiter domain, pin execution strictly to that
        // domain so sysfs hotplug/removal cannot cause unarbitrated cross-domain fallback.
        let allow_sysfs = matches!(
            arbitrated_domain,
            None | Some(ucc_daemon_core::HardwareDomain::SysfsDevice)
        );
        let allow_ec = matches!(
            arbitrated_domain,
            None | Some(ucc_daemon_core::HardwareDomain::Ec)
        );
        let allow_nvml = matches!(
            arbitrated_domain,
            None | Some(ucc_daemon_core::HardwareDomain::Nvml)
        );
        if allow_sysfs && self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice) {
            return NvmlApplyOutcome::Failed;
        }
        if allow_sysfs && !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice) {
            if let Some(ctgp_path) = self.nvidia_ctgp_sysfs_path() {
                if (!allow_during_shutdown_rollback
                    && !(NVIDIA_POWER_OFFSET_MIN_W..=NVIDIA_POWER_OFFSET_MAX_W).contains(&offset))
                    || aborted()
                {
                    return NvmlApplyOutcome::Failed;
                }
                let prev_sysfs = self
                    .sysfs
                    .read(&ctgp_path)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok());
                self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                let w_res = self.sysfs.write(&ctgp_path, &offset.to_string());
                self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                match w_res {
                    Ok(()) => {
                        let readback_res = if !aborted()
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                            && !self
                                .is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                        {
                            Some(self.sysfs.read(&ctgp_path))
                        } else {
                            None
                        };
                        let readback_val = readback_res
                            .as_ref()
                            .and_then(|r| r.as_ref().ok())
                            .and_then(|s| s.trim().parse::<i32>().ok());
                        if readback_val == Some(offset) {
                            self.lock_mutex(&self.nvml_power_cache).power_offset = Some(offset);
                            return NvmlApplyOutcome::Applied(offset);
                        }
                        tracing::debug!(
                            path = %ctgp_path.display(),
                            expected = offset,
                            readback = ?readback_res,
                            "Sysfs cTGP readback verification failed"
                        );
                        if let Some(prev) = prev_sysfs {
                            if prev != offset
                                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                && !self.is_domain_poisoned(
                                    ucc_daemon_core::HardwareDomain::SysfsDevice,
                                )
                            {
                                self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                                if let Err(rb_err) = self.sysfs.write(&ctgp_path, &prev.to_string())
                                {
                                    tracing::debug!(
                                        path = %ctgp_path.display(),
                                        prev,
                                        error = ?rb_err,
                                        "Sysfs cTGP rollback write failed"
                                    );
                                }
                                self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            path = %ctgp_path.display(),
                            offset,
                            error = ?err,
                            "Sysfs cTGP write failed"
                        );
                    }
                }
                return NvmlApplyOutcome::Failed;
            }
        }
        if arbitrated_domain == Some(ucc_daemon_core::HardwareDomain::SysfsDevice) {
            return NvmlApplyOutcome::Failed;
        }

        if allow_ec {
            if self.is_ec_poisoned() {
                return NvmlApplyOutcome::Failed;
            }
            if let Some((min_w, max_w)) = self.platform.read_ctgp_limits() {
                if self.is_ec_poisoned() {
                    return NvmlApplyOutcome::Failed;
                }
                if min_w > max_w {
                    tracing::warn!(min_w, max_w, "Invalid platform cTGP limits (min_w > max_w)");
                    return NvmlApplyOutcome::Failed;
                }
                if (!allow_during_shutdown_rollback
                    && !(0..=NVIDIA_POWER_OFFSET_MAX_W).contains(&offset))
                    || (allow_during_shutdown_rollback && offset < 0)
                    || aborted()
                {
                    return NvmlApplyOutcome::Failed;
                }
                let target_w = min_w.saturating_add(offset).clamp(min_w, max_w);
                let clamped_offset = target_w - min_w;
                let prev_w = self.platform.read_ctgp_watts().ok();
                self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                let res = self.platform.set_ctgp_watts(target_w);
                self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                match res {
                    Ok(()) => {
                        let readback = if !aborted()
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                            && !self.is_ec_poisoned()
                        {
                            Some(self.platform.read_ctgp_watts())
                        } else {
                            None
                        };
                        let verified = match &readback {
                            Some(Ok(actual_w)) => *actual_w == target_w,
                            Some(Err(ucc_hardware::PlatformError::Unsupported(_))) => true,
                            Some(Err(_)) | None => false,
                        };
                        if verified {
                            self.lock_mutex(&self.nvml_power_cache).power_offset =
                                Some(clamped_offset);
                            return NvmlApplyOutcome::Applied(clamped_offset);
                        }
                        if let Some(pw) = prev_w {
                            if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                && !self.is_ec_poisoned()
                            {
                                self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                                if let Err(rb_err) = self.platform.set_ctgp_watts(pw) {
                                    tracing::warn!(
                                        prev_w = pw,
                                        error = ?rb_err,
                                        "Platform cTGP rollback write failed"
                                    );
                                }
                                self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        tracing::warn!(
                            offset,
                            target_w,
                            min_w,
                            max_w,
                            readback = ?readback,
                            "Platform cTGP readback verification failed"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            offset,
                            target_w,
                            min_w,
                            max_w,
                            error = ?err,
                            "Platform cTGP write failed"
                        );
                    }
                }
                return NvmlApplyOutcome::Failed;
            }
        }
        if !allow_nvml {
            return NvmlApplyOutcome::Failed;
        }

        if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return NvmlApplyOutcome::Failed;
        }
        if let Some(nvml) = self.nvml_wrapper() {
            let (dgpu_bdf, immutable_base, epoch_before) = {
                let latest = self.read_rw(&self.latest_telemetry);
                let epoch = self.lock_mutex(&self.nvml_power_cache).cache_epoch;
                let (bdf, base) = latest
                    .as_ref()
                    .and_then(|s| s.dgpu.as_ref())
                    .map(|d| {
                        (
                            d.bdf.clone(),
                            valid_positive_watts(d.default_power_limit_w)
                                .or_else(|| valid_positive_watts(d.max_power_limit_w))
                                .or_else(|| valid_positive_watts(d.enforced_power_limit_w)),
                        )
                    })
                    .unwrap_or((None, None));
                (bdf, base, epoch)
            };
            if let Some(ref bdf) = dgpu_bdf {
                {
                    let baseline_w = {
                        let mut cache = self.lock_mutex(&self.nvml_power_cache);
                        if cache.cache_epoch != epoch_before {
                            return NvmlApplyOutcome::Failed;
                        }
                        if let Some((ref stored_bdf, val)) = cache.default_power_limit_w {
                            if stored_bdf == bdf && val.is_finite() && val > 0.0 {
                                Some(val)
                            } else {
                                if let Some(v) = immutable_base {
                                    cache.default_power_limit_w = Some((bdf.clone(), v));
                                }
                                immutable_base
                            }
                        } else {
                            if let Some(v) = immutable_base {
                                cache.default_power_limit_w = Some((bdf.clone(), v));
                            }
                            immutable_base
                        }
                    };
                    if let Some(base_w) = baseline_w {
                        if !base_w.is_finite() || base_w <= 0.0 {
                            return NvmlApplyOutcome::Failed;
                        }
                        let base_i64 = base_w.round() as i64;
                        let Some(target_w) = base_i64.checked_add(i64::from(offset)) else {
                            return NvmlApplyOutcome::Failed;
                        };
                        if target_w <= 0 {
                            return NvmlApplyOutcome::Failed;
                        }
                        let Some(target_mw_i64) = target_w.checked_mul(1000) else {
                            return NvmlApplyOutcome::Failed;
                        };
                        let Ok(target_mw) = u32::try_from(target_mw_i64) else {
                            return NvmlApplyOutcome::Failed;
                        };
                        if aborted() {
                            return NvmlApplyOutcome::Failed;
                        }
                        let prev_mw = match nvml.get_power_limit_by_bdf(bdf) {
                            Ok(val) => val,
                            Err(ucc_hardware::NvmlError::GpuSuspended) => {
                                return NvmlApplyOutcome::DeferredGpuSuspended;
                            }
                            Err(_) => None,
                        };
                        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                        let nv_res = nvml.set_power_limit_by_bdf(bdf, target_mw);
                        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                        match nv_res {
                            Ok(()) => {
                                let verified = if aborted()
                                    || self.cooler_suspending.load(Ordering::SeqCst)
                                    || self
                                        .is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
                                    || self.is_domain_poisoned(
                                        ucc_daemon_core::HardwareDomain::SysfsDevice,
                                    ) {
                                    false
                                } else {
                                    match nvml.get_power_limit_by_bdf(bdf) {
                                        Ok(Some(actual_mw)) => {
                                            (i64::from(actual_mw) - i64::from(target_mw)).abs()
                                                <= 500
                                        }
                                        Ok(None) => true,
                                        Err(ucc_hardware::NvmlError::GpuSuspended) => {
                                            return NvmlApplyOutcome::DeferredGpuSuspended;
                                        }
                                        Err(err) => {
                                            tracing::debug!(bdf, error = %err, "NVML power-limit readback failed after apply");
                                            false
                                        }
                                    }
                                };
                                if verified {
                                    let mut cache = self.lock_mutex(&self.nvml_power_cache);
                                    if cache.cache_epoch == epoch_before {
                                        cache.power_offset = Some(offset);
                                        return NvmlApplyOutcome::Applied(offset);
                                    }
                                    self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
                                    self.nvml_ctgp_reapply_pending.store(true, Ordering::SeqCst);
                                    return NvmlApplyOutcome::AppliedStaleEpoch(offset);
                                }
                                if let Some(pmw) = prev_mw {
                                    if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                        && !self.cooler_suspending.load(Ordering::SeqCst)
                                        && !self.is_domain_poisoned(
                                            ucc_daemon_core::HardwareDomain::Nvml,
                                        )
                                        && !self.is_domain_poisoned(
                                            ucc_daemon_core::HardwareDomain::SysfsDevice,
                                        )
                                    {
                                        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                                        if let Err(rb_err) = nvml.set_power_limit_by_bdf(bdf, pmw) {
                                            tracing::debug!(bdf, prev_mw = pmw, error = %rb_err, "NVML power-limit rollback failed");
                                        }
                                        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                                    }
                                }
                            }
                            Err(ucc_hardware::NvmlError::GpuSuspended) => {
                                return NvmlApplyOutcome::DeferredGpuSuspended;
                            }
                            Err(err) => {
                                tracing::debug!(bdf, target_mw, error = %err, "NVML set_power_limit_by_bdf failed");
                            }
                        }
                    }
                }
            }
        }

        NvmlApplyOutcome::Failed
    }

    pub(super) fn read_ctgp_baseline(&self) -> Option<i32> {
        if !self.capabilities.device.ctgp_supported {
            return None;
        }
        // Priority aligned with `set_nvidia_power_offset_internal`: sysfs -> platform -> NVML.
        if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
        {
            return self.lock_mutex(&self.nvml_power_cache).power_offset;
        }
        if let Some(ctgp_path) = self.nvidia_ctgp_sysfs_path() {
            return self
                .sysfs
                .read(&ctgp_path)
                .ok()
                .and_then(|raw| raw.trim().parse::<i32>().ok());
        }
        if !self.is_ec_poisoned()
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && !self.write_aborted_by_shutdown()
        {
            if let Some((min_w, max_w)) = self.platform.read_ctgp_limits() {
                if !self.is_ec_poisoned()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.write_aborted_by_shutdown()
                    && min_w <= max_w
                {
                    if let Ok(cur_w) = self.platform.read_ctgp_watts() {
                        return Some(
                            cur_w
                                .saturating_sub(min_w)
                                .clamp(0, max_w.saturating_sub(min_w)),
                        );
                    }
                }
                return self.lock_mutex(&self.nvml_power_cache).power_offset;
            }
        }
        if !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
            && !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            if let Some(nvml) = self.nvml_wrapper() {
                let dgpu_bdf = self
                    .read_rw(&self.latest_telemetry)
                    .as_ref()
                    .and_then(|s| s.dgpu.as_ref().and_then(|d| d.bdf.clone()));
                if let Some(ref bdf) = dgpu_bdf {
                    let status_path = self
                        .sys_root
                        .join("sys/bus/pci/devices")
                        .join(bdf)
                        .join("power/runtime_status");
                    let dgpu_active = self
                        .sysfs
                        .read(&status_path)
                        .map(|status| status.trim() == "active")
                        .unwrap_or(true);
                    if dgpu_active {
                        if let Ok(Some(cur_mw)) = nvml.get_power_limit_by_bdf(bdf) {
                            let stored_base = self
                                .lock_mutex(&self.nvml_power_cache)
                                .default_power_limit_w
                                .as_ref()
                                .and_then(|(sb, w)| {
                                    if sb == bdf && w.is_finite() && *w > 0.0 {
                                        Some(*w)
                                    } else {
                                        None
                                    }
                                });
                            if let Some(base_w) = stored_base {
                                return Some(((cur_mw as f64 / 1000.0) - base_w).round() as i32);
                            }
                        }
                    }
                }
            }
        }
        if let Some(val) = self.lock_mutex(&self.nvml_power_cache).power_offset {
            return Some(val);
        }
        let (base_w, cur_w) = {
            let latest = self.read_rw(&self.latest_telemetry);
            let dgpu = latest.as_ref().and_then(|s| s.dgpu.as_ref())?;
            (
                valid_positive_watts(dgpu.default_power_limit_w)
                    .or_else(|| valid_positive_watts(dgpu.max_power_limit_w))?,
                valid_positive_watts(dgpu.enforced_power_limit_w)?,
            )
        };
        Some((cur_w - base_w).round() as i32)
    }

    pub(super) fn restore_ctgp_baseline(
        &self,
        prev: Option<i32>,
        start_epoch: Option<u64>,
    ) -> bool {
        self.restore_ctgp_baseline_for_domain(prev, start_epoch, None)
    }

    pub(super) fn restore_ctgp_baseline_for_domain(
        &self,
        prev: Option<i32>,
        start_epoch: Option<u64>,
        arbitrated_domain: Option<ucc_daemon_core::HardwareDomain>,
    ) -> bool {
        let superseded =
            start_epoch.is_some_and(|e| self.profile_commit_epoch.load(Ordering::SeqCst) != e);
        if self.shutdown_wait_expired.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || superseded
        {
            return false;
        }
        let Some(prev_offset) = prev else {
            return false;
        };
        self.set_nvidia_power_offset_internal_checked_for_domain(
            prev_offset,
            true,
            arbitrated_domain,
        )
        .is_some()
    }
}
