// SPDX-License-Identifier: GPL-3.0-or-later

//! Hybrid EC + NVML cTGP control for laptops whose EC `PWBT` range cannot go below base TDP
//! (e.g. 80..150 W on X6AR55xY while negative offsets target 30..79 W via NVML, `ADR-04`-safe).

use super::nvml_cache::{NvmlApplyOutcome, NVIDIA_POWER_OFFSET_MAX_W, NVIDIA_POWER_OFFSET_MIN_W};
use super::LiveUccdBackend;
use std::sync::atomic::Ordering;

impl LiveUccdBackend {
    /// Fail-closed check for whether a PCI dGPU is currently in D0 (`runtime_status == "active"`).
    /// Any read error or unexpected status is treated as NOT active so D3cold GPUs are never woken.
    pub(super) fn is_dgpu_bdf_pci_active(&self, bdf: &str) -> bool {
        let status_path = self
            .sys_root
            .join("sys/bus/pci/devices")
            .join(bdf)
            .join("power/runtime_status");
        self.sysfs
            .read(&status_path)
            .map(|status| status.trim() == "active")
            .unwrap_or(false)
    }

    /// Returns the known PCI BDF of the NVIDIA dGPU from telemetry or read-only sysfs enumeration
    /// (never reads PCI config space or wakes a D3cold GPU).
    pub(super) fn find_dgpu_bdf_for_hybrid_ctgp(&self) -> Option<String> {
        if let Some(bdf) = self
            .read_rw(&self.latest_telemetry)
            .as_ref()
            .and_then(|s| s.dgpu.as_ref().and_then(|d| d.bdf.clone()))
        {
            return Some(bdf);
        }
        let pci_dir = self.sys_root.join("sys/bus/pci/devices");
        let entries = self.sysfs.read_dir(&pci_dir).ok()?;
        let mut candidates = Vec::new();
        for entry in entries {
            let vendor_ok = self
                .sysfs
                .read(&entry.join("vendor"))
                .is_ok_and(|v| v.trim().eq_ignore_ascii_case("0x10de"));
            let class_ok = self
                .sysfs
                .read(&entry.join("class"))
                .is_ok_and(|c| c.trim().to_ascii_lowercase().starts_with("0x03"));
            if vendor_ok && class_ok {
                if let Some(name) = entry.file_name().and_then(|n| n.to_str()) {
                    candidates.push(name.to_string());
                }
            }
        }
        candidates.sort();
        candidates.into_iter().next()
    }

    pub(super) fn is_hybrid_ctgp_reapply_needed(&self) -> bool {
        self.read_rw(&self.active_profile)
            .nvidia_ctgp_offset
            .is_some_and(|o| o < 0)
            || self
                .lock_mutex(&self.nvml_power_cache)
                .hybrid_nvml_cap_active
    }

    /// Returns `true` if `reapply_nvml_ctgp_if_pending` may proceed after checking D3cold safety
    /// and attempting lazy NVML initialization only while the GPU is already active.
    pub(super) fn prepare_hybrid_reapply_nvml(&self, dgpu_bdf: Option<&str>) -> bool {
        if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return false;
        }
        let bdf_owned;
        let bdf = match dgpu_bdf {
            Some(b) => b,
            None => match self.find_dgpu_bdf_for_hybrid_ctgp() {
                Some(b) => {
                    bdf_owned = b;
                    &bdf_owned
                }
                None => return false,
            },
        };
        if !self.is_dgpu_bdf_pci_active(bdf) {
            return false;
        }
        if self.nvml_wrapper().is_none()
            && !self.nvml_permanently_unavailable.load(Ordering::Acquire)
        {
            let _ = self.try_lazy_init_nvml_if_gpu_active();
        }
        true
    }

    /// Entry point for `profile_tx` Phase 2e: treats `DeferredGpuSuspended` on hybrid EC+NVML
    /// negative offsets as success (EC floor is already verified and NVML cap is queued for wake).
    pub(super) fn set_nvidia_power_offset_for_profile_tx(&self, offset: i32) -> Option<i32> {
        match self.set_nvidia_power_offset_internal_outcome(offset, false, None) {
            NvmlApplyOutcome::Applied(applied) | NvmlApplyOutcome::AppliedStaleEpoch(applied) => {
                Some(applied)
            }
            NvmlApplyOutcome::DeferredGpuSuspended
                if offset < 0 && self.platform.read_ctgp_limits().is_some() =>
            {
                Some(offset)
            }
            NvmlApplyOutcome::DeferredGpuSuspended | NvmlApplyOutcome::Failed => None,
        }
    }

    /// Preserves a negative hybrid NVML offset when EC reports its floor wattage (`min_w`).
    pub(super) fn read_hybrid_ctgp_baseline_override(&self, cur_w: i32, min_w: i32) -> Option<i32> {
        if cur_w != min_w {
            return None;
        }
        let cache = self.lock_mutex(&self.nvml_power_cache);
        if cache.hybrid_nvml_cap_active {
            cache.power_offset.filter(|&o| o < 0)
        } else {
            None
        }
    }

    fn defer_hybrid_nvml(&self) -> NvmlApplyOutcome {
        self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
        self.nvml_ctgp_reapply_pending.store(true, Ordering::SeqCst);
        let mut cache = self.lock_mutex(&self.nvml_power_cache);
        cache.power_offset = Some(0);
        cache.hybrid_nvml_cap_active = true;
        NvmlApplyOutcome::DeferredGpuSuspended
    }

    fn rollback_ec_ctgp_if_safe(&self, prev_w: Option<i32>) {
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
    }

    fn write_ec_ctgp_verified(
        &self,
        target_w: i32,
        prev_w: Option<i32>,
        aborted: &dyn Fn() -> bool,
    ) -> bool {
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
                    return true;
                }
                self.rollback_ec_ctgp_if_safe(prev_w);
                tracing::warn!(
                    target_w,
                    readback = ?readback,
                    "Platform cTGP readback verification failed"
                );
                false
            }
            Err(err) => {
                tracing::warn!(target_w, error = ?err, "Platform cTGP write failed");
                false
            }
        }
    }

    fn restore_nvml_limit_after_hybrid(&self, ec_target_w: i32) {
        if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            self.nvml_ctgp_reapply_pending.store(true, Ordering::SeqCst);
            return;
        }
        let Some(bdf) = self.find_dgpu_bdf_for_hybrid_ctgp() else {
            if self.nvml_permanently_unavailable.load(Ordering::Acquire) {
                self.lock_mutex(&self.nvml_power_cache)
                    .hybrid_nvml_cap_active = false;
            } else {
                self.nvml_ctgp_reapply_pending.store(true, Ordering::SeqCst);
            }
            return;
        };
        if !self.is_dgpu_bdf_pci_active(&bdf) {
            self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
            self.nvml_ctgp_reapply_pending.store(true, Ordering::SeqCst);
            return;
        }
        let nvml = self.nvml_wrapper().or_else(|| {
            if !self.nvml_permanently_unavailable.load(Ordering::Acquire) {
                let _ = self.try_lazy_init_nvml_if_gpu_active();
            }
            self.nvml_wrapper()
        });
        let Some(nvml) = nvml else {
            if self.nvml_permanently_unavailable.load(Ordering::Acquire) {
                self.lock_mutex(&self.nvml_power_cache)
                    .hybrid_nvml_cap_active = false;
            } else {
                self.nvml_ctgp_reapply_pending.store(true, Ordering::SeqCst);
            }
            return;
        };
        let mut target_mw = (ec_target_w.max(1) as u32).saturating_mul(1000);
        match nvml.get_power_limit_constraints_by_bdf(&bdf) {
            Ok((min_mw, max_mw)) => target_mw = target_mw.clamp(min_mw, max_mw),
            Err(ucc_hardware::NvmlError::GpuSuspended) => {
                self.nvml_ctgp_reapply_pending.store(true, Ordering::SeqCst);
                return;
            }
            Err(_) => {}
        }
        match nvml.set_power_limit_by_bdf(&bdf, target_mw) {
            Ok(()) => {
                let mut cache = self.lock_mutex(&self.nvml_power_cache);
                cache.hybrid_nvml_cap_active = false;
                self.nvml_ctgp_reapply_pending
                    .store(false, Ordering::SeqCst);
                self.nvml_ctgp_reapply_failures.store(0, Ordering::SeqCst);
            }
            Err(ucc_hardware::NvmlError::GpuSuspended) => {
                self.nvml_ctgp_reapply_pending.store(true, Ordering::SeqCst);
            }
            Err(err) => {
                tracing::warn!(bdf, target_mw, error = %err, "Failed to restore NVML power limit after hybrid cTGP");
                self.nvml_ctgp_reapply_pending.store(true, Ordering::SeqCst);
            }
        }
    }

    pub(super) fn apply_ec_or_hybrid_ctgp(
        &self,
        offset: i32,
        min_w: i32,
        max_w: i32,
        allow_during_shutdown_rollback: bool,
        aborted: &dyn Fn() -> bool,
    ) -> NvmlApplyOutcome {
        if self.is_ec_poisoned() {
            return NvmlApplyOutcome::Failed;
        }
        if min_w > max_w {
            tracing::warn!(min_w, max_w, "Invalid platform cTGP limits (min_w > max_w)");
            return NvmlApplyOutcome::Failed;
        }
        if (!allow_during_shutdown_rollback
            && !(NVIDIA_POWER_OFFSET_MIN_W..=NVIDIA_POWER_OFFSET_MAX_W).contains(&offset))
            || (allow_during_shutdown_rollback && offset < 0)
            || aborted()
        {
            return NvmlApplyOutcome::Failed;
        }
        if offset >= 0 {
            let target_w = min_w.saturating_add(offset).clamp(min_w, max_w);
            let clamped_offset = target_w - min_w;
            let prev_w = self.platform.read_ctgp_watts().ok();
            if !self.write_ec_ctgp_verified(target_w, prev_w, aborted) {
                return NvmlApplyOutcome::Failed;
            }
            let was_hybrid = self
                .lock_mutex(&self.nvml_power_cache)
                .hybrid_nvml_cap_active;
            if was_hybrid {
                self.restore_nvml_limit_after_hybrid(target_w);
            }
            self.lock_mutex(&self.nvml_power_cache).power_offset = Some(clamped_offset);
            return NvmlApplyOutcome::Applied(clamped_offset);
        }

        // Hybrid negative offset (`min_w + offset` below EC floor via NVML, ADR-04 D3cold-safe).
        let target_w = min_w.saturating_add(offset);
        if target_w < 5 {
            tracing::warn!(
                offset,
                min_w,
                target_w,
                "Hybrid cTGP target below minimum 5 W"
            );
            return NvmlApplyOutcome::Failed;
        }
        if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            || self.nvml_permanently_unavailable.load(Ordering::Acquire)
        {
            return NvmlApplyOutcome::Failed;
        }
        let Some(bdf) = self.find_dgpu_bdf_for_hybrid_ctgp() else {
            return NvmlApplyOutcome::Failed;
        };
        let prev_w = self.platform.read_ctgp_watts().ok();
        if !self.write_ec_ctgp_verified(min_w, prev_w, aborted) {
            return NvmlApplyOutcome::Failed;
        }
        if !self.is_dgpu_bdf_pci_active(&bdf) {
            return self.defer_hybrid_nvml();
        }
        let nvml = self.nvml_wrapper().or_else(|| {
            if !self.nvml_permanently_unavailable.load(Ordering::Acquire) {
                let _ = self.try_lazy_init_nvml_if_gpu_active();
            }
            self.nvml_wrapper()
        });
        let Some(nvml) = nvml else {
            if self.nvml_permanently_unavailable.load(Ordering::Acquire) {
                self.rollback_ec_ctgp_if_safe(prev_w);
                return NvmlApplyOutcome::Failed;
            }
            return self.defer_hybrid_nvml();
        };
        let mut target_mw = (target_w as u32).saturating_mul(1000);
        match nvml.get_power_limit_constraints_by_bdf(&bdf) {
            Ok((nv_min_mw, nv_max_mw)) => {
                target_mw = target_mw.clamp(nv_min_mw, nv_max_mw);
            }
            Err(ucc_hardware::NvmlError::GpuSuspended) => {
                return self.defer_hybrid_nvml();
            }
            Err(_) => {}
        }
        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
        let nv_res = nvml.set_power_limit_by_bdf(&bdf, target_mw);
        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
        match nv_res {
            Ok(()) => {
                let verified = if aborted()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
                    || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                {
                    false
                } else {
                    match nvml.get_power_limit_by_bdf(&bdf) {
                        Ok(Some(actual_mw)) => {
                            (i64::from(actual_mw) - i64::from(target_mw)).abs() <= 500
                        }
                        Ok(None) => true,
                        Err(ucc_hardware::NvmlError::GpuSuspended) => {
                            return self.defer_hybrid_nvml();
                        }
                        Err(err) => {
                            tracing::debug!(bdf, error = %err, "Hybrid NVML power-limit readback failed");
                            false
                        }
                    }
                };
                if verified {
                    let effective_w = ((target_mw.saturating_add(500)) / 1000) as i32;
                    let effective_offset = effective_w - min_w;
                    let mut cache = self.lock_mutex(&self.nvml_power_cache);
                    cache.power_offset = Some(effective_offset);
                    cache.hybrid_nvml_cap_active = true;
                    return NvmlApplyOutcome::Applied(effective_offset);
                }
                self.rollback_ec_ctgp_if_safe(prev_w);
                NvmlApplyOutcome::Failed
            }
            Err(ucc_hardware::NvmlError::GpuSuspended) => self.defer_hybrid_nvml(),
            Err(err) => {
                tracing::warn!(bdf, target_mw, error = %err, "Hybrid NVML set_power_limit_by_bdf failed");
                self.rollback_ec_ctgp_if_safe(prev_w);
                NvmlApplyOutcome::Failed
            }
        }
    }
}
