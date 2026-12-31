// SPDX-License-Identifier: GPL-3.0-or-later
//! Daemon backend handlers for NVIDIA GPU tuning, clock offsets, locked clocks,
//! and V/F curve undervolting (`GetDGpuTuningJSON`, `SetDGpuTuningJSON`, `ResetDGpuTuning`).
//!
//! Lifecycle contract (`P1-A6`):
//! - Active dGPU tuning is volatile (not persisted across daemon restarts or suspend).
//! - Active tuning is automatically reset to stock defaults on AC -> Battery transitions,
//!   before system suspend, and before daemon shutdown — **only when the dGPU is already awake**
//!   (`runtime_status == "active"`). A dGPU suspended in D3cold is never woken for a reset.
//! - All mutating operations are serialized through `HardwareArbiter` (`HardwareDomain::Nvml`),
//!   tracked by `enter_hardware_op()`, and re-gated under lock with `MutationGatePolicy::UnderHwLock`.

use super::{LiveUccdBackend, MutationGatePolicy};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use ucc_daemon_core::{ArbiterPriority, HardwareDomain};
use ucc_hardware::{
    GpuTuningRequest, GpuTuningState, NvmlError, DEFAULT_CORE_OFFSET_MAX_MHZ,
    DEFAULT_CORE_OFFSET_MIN_MHZ, DEFAULT_MEM_OFFSET_MAX_MHZ, DEFAULT_MEM_OFFSET_MIN_MHZ,
};

const DEFAULT_GPU_INDEX: u32 = 0;
const MAX_VF_OFFSET_POINTS: usize = 256;

fn unsupported_json() -> String {
    serde_json::to_string(&GpuTuningState::unsupported())
        .unwrap_or_else(|_| r#"{"supported":false}"#.to_string())
}

/// Validates a `SetDGpuTuningJSON` payload against envelope limits and `GpuTuningRequest` schema
/// before touching any hardware handle.
pub(super) fn parse_and_validate_tuning_request(payload: &str) -> Result<GpuTuningRequest, String> {
    if payload.len() > ucc_dbus::MAX_JSON_PAYLOAD_BYTES {
        return Err("dGPU tuning JSON payload exceeds max size".to_string());
    }
    ucc_contracts::check_json_depth(payload, ucc_contracts::MAX_ACTION_JSON_DEPTH)
        .map_err(|_| "dGPU tuning JSON exceeds maximum nesting depth".to_string())?;
    let val: serde_json::Value = serde_json::from_str(payload)
        .map_err(|err| format!("invalid dGPU tuning JSON payload: {err}"))?;
    if !val.is_object() {
        return Err("dGPU tuning JSON payload must be an object".to_string());
    }
    let req: GpuTuningRequest = serde_json::from_value(val)
        .map_err(|err| format!("invalid dGPU tuning JSON payload: {err}"))?;
    if req.locked_min_mhz.is_some() != req.locked_max_mhz.is_some() {
        return Err("both lockedMinMhz and lockedMaxMhz must be provided together".to_string());
    }
    if req.reset_locked_clocks == Some(true)
        && (req.locked_min_mhz.is_some() || req.locked_max_mhz.is_some())
    {
        return Err(
            "resetLockedClocks cannot be combined with lockedMinMhz/lockedMaxMhz".to_string(),
        );
    }
    if let (Some(min), Some(max)) = (req.locked_min_mhz, req.locked_max_mhz) {
        if min == 0 || max == 0 {
            return Err("lockedMinMhz and lockedMaxMhz must be greater than zero".to_string());
        }
        if min > max {
            return Err(format!(
                "lockedMinMhz ({min}) cannot exceed lockedMaxMhz ({max})"
            ));
        }
    }
    if req.power_limit_mw == Some(0) {
        return Err("powerLimitMw must be greater than zero".to_string());
    }
    if let Some(core_offset) = req.core_offset_mhz {
        if !(DEFAULT_CORE_OFFSET_MIN_MHZ..=DEFAULT_CORE_OFFSET_MAX_MHZ).contains(&core_offset) {
            return Err(format!(
                "coreOffsetMhz ({core_offset}) out of allowed range [{DEFAULT_CORE_OFFSET_MIN_MHZ}, {DEFAULT_CORE_OFFSET_MAX_MHZ}]"
            ));
        }
    }
    if let Some(mem_offset) = req.mem_offset_mhz {
        if !(DEFAULT_MEM_OFFSET_MIN_MHZ..=DEFAULT_MEM_OFFSET_MAX_MHZ).contains(&mem_offset) {
            return Err(format!(
                "memOffsetMhz ({mem_offset}) out of allowed range [{DEFAULT_MEM_OFFSET_MIN_MHZ}, {DEFAULT_MEM_OFFSET_MAX_MHZ}]"
            ));
        }
    }
    if let Some(ref points) = req.vf_offsets {
        if points.len() > MAX_VF_OFFSET_POINTS {
            return Err(format!(
                "vfOffsets exceeds maximum length ({MAX_VF_OFFSET_POINTS})"
            ));
        }
        let mut seen = HashSet::with_capacity(points.len());
        for pt in points {
            if !seen.insert(pt.index) {
                return Err(format!("duplicate vfOffsets point index ({})", pt.index));
            }
        }
    }
    Ok(req)
}

fn is_dgpu_pci_runtime_active(
    sysfs: &dyn ucc_hardware::Sysfs,
    sys_root: &std::path::Path,
    dgpu_bdf: Option<&str>,
) -> bool {
    let Some(bdf) = dgpu_bdf else {
        return false;
    };
    let status_path = sys_root
        .join("sys/bus/pci/devices")
        .join(bdf)
        .join("power/runtime_status");
    let mut is_active = false;
    if sysfs
        .read_with_str(&status_path, &mut |status| {
            is_active = status.trim() == "active";
        })
        .is_ok()
    {
        is_active
    } else {
        false
    }
}

impl LiveUccdBackend {
    /// Returns `true` only when the dGPU PCI BDF is known and its `power/runtime_status`
    /// is readable and equals `"active"` (fail-closed per ADR-04 so lifecycle resets and
    /// tuning never wake a dGPU suspended in D3cold).
    pub(super) fn is_dgpu_pci_active(&self) -> bool {
        let dgpu_bdf = self
            .read_rw(&self.latest_telemetry)
            .as_ref()
            .and_then(|s| s.dgpu.as_ref())
            .and_then(|d| d.bdf.clone());
        is_dgpu_pci_runtime_active(self.sysfs.as_ref(), &self.sys_root, dgpu_bdf.as_deref())
    }

    /// Returns the currently initialized NVML wrapper only when the dGPU is active and
    /// unpoisoned. Never initializes NVML lazily while the daemon is shutting down,
    /// suspending, or the NVML/sysfs domain is poisoned.
    fn active_nvml_for_tuning(&self) -> Option<std::sync::Arc<ucc_hardware::NvmlWrapper>> {
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(HardwareDomain::Nvml)
            || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        {
            return None;
        }
        if let Some(nvml) = self.nvml.get() {
            return Some(std::sync::Arc::clone(nvml));
        }
        let _ = self.try_lazy_init_nvml_if_gpu_active();
        self.nvml.get().map(std::sync::Arc::clone)
    }

    pub(super) fn get_dgpu_tuning_json_impl(&self) -> String {
        let Some(nvml) = self.active_nvml_for_tuning() else {
            return unsupported_json();
        };
        match nvml.get_gpu_tuning(DEFAULT_GPU_INDEX) {
            Ok(state) => serde_json::to_string(&state).unwrap_or_else(|_| unsupported_json()),
            Err(NvmlError::GpuSuspended) => {
                tracing::debug!("dGPU tuning query skipped: GPU is suspended (D3cold)");
                unsupported_json()
            }
            Err(err) => {
                tracing::debug!(error = %err, "dGPU tuning state unavailable");
                unsupported_json()
            }
        }
    }

    pub(super) fn set_dgpu_tuning_json_impl(&self, payload: &str) -> bool {
        let req = match parse_and_validate_tuning_request(payload) {
            Ok(r) => r,
            Err(msg) => {
                tracing::warn!(error = %msg, "Rejected invalid dGPU tuning request");
                return false;
            }
        };
        self.run_arbited_write(HardwareDomain::Nvml, ArbiterPriority::P2Interactive, || {
            let Some(_op_guard) = self.enter_hardware_op() else {
                tracing::warn!("Cannot apply dGPU tuning: daemon shutting down or fenced");
                return false;
            };
            if let Err(reason) = self.check_mutation_gate(MutationGatePolicy::UnderHwLock) {
                tracing::warn!(reason, "Cannot apply dGPU tuning under hardware lock");
                return false;
            }
            if self.is_domain_poisoned(HardwareDomain::Nvml)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
            {
                tracing::warn!("Cannot apply dGPU tuning: NVML/sysfs domain poisoned");
                return false;
            }
            let Some(nvml) = self.active_nvml_for_tuning() else {
                tracing::warn!("Cannot apply dGPU tuning: NVML unavailable or dGPU sleeping");
                return false;
            };
            match nvml.apply_gpu_tuning(DEFAULT_GPU_INDEX, &req) {
                Ok(()) => {
                    let applied_any = req.core_offset_mhz.is_some()
                        || req.mem_offset_mhz.is_some()
                        || req.power_limit_mw.is_some()
                        || (req.locked_min_mhz.is_some() && req.locked_max_mhz.is_some())
                        || req.undervolt_flatten.is_some()
                        || req.vf_offsets.is_some();
                    if applied_any {
                        self.dgpu_tuning_active.store(true, Ordering::Release);
                    }
                    if req.power_limit_mw.is_some() {
                        self.invalidate_nvml_power_caches();
                    }
                    tracing::info!(
                        core_offset_mhz = ?req.core_offset_mhz,
                        mem_offset_mhz = ?req.mem_offset_mhz,
                        locked_min_mhz = ?req.locked_min_mhz,
                        locked_max_mhz = ?req.locked_max_mhz,
                        reset_locked_clocks = ?req.reset_locked_clocks,
                        power_limit_mw = ?req.power_limit_mw,
                        undervolt_flatten = req.undervolt_flatten.is_some(),
                        vf_offsets = req.vf_offsets.as_ref().map_or(0, Vec::len),
                        "Applied NVIDIA dGPU tuning"
                    );
                    true
                }
                Err(NvmlError::GpuSuspended) => {
                    tracing::info!("Deferred dGPU tuning apply: GPU is suspended (D3cold)");
                    false
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to apply NVIDIA dGPU tuning");
                    false
                }
            }
        })
        .unwrap_or(false)
    }

    pub(super) fn reset_dgpu_tuning_impl(&self) -> bool {
        self.run_arbited_write(HardwareDomain::Nvml, ArbiterPriority::P2Interactive, || {
            let Some(_op_guard) = self.enter_hardware_op() else {
                tracing::warn!("Cannot reset dGPU tuning: daemon shutting down or fenced");
                return false;
            };
            if let Err(reason) = self.check_mutation_gate(MutationGatePolicy::UnderHwLock) {
                tracing::warn!(reason, "Cannot reset dGPU tuning under hardware lock");
                return false;
            }
            if self.is_domain_poisoned(HardwareDomain::Nvml)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
            {
                tracing::warn!("Cannot reset dGPU tuning: NVML/sysfs domain poisoned");
                return false;
            }
            if !self.is_dgpu_pci_active() {
                tracing::info!("Skipped dGPU tuning reset: GPU is suspended (D3cold)");
                return false;
            }
            let Some(nvml) = self.active_nvml_for_tuning() else {
                tracing::warn!("Cannot reset dGPU tuning: NVML unavailable or dGPU sleeping");
                return false;
            };
            match nvml.reset_gpu_tuning(DEFAULT_GPU_INDEX) {
                Ok(()) => {
                    self.dgpu_tuning_active.store(false, Ordering::Release);
                    self.invalidate_nvml_power_caches();
                    tracing::info!("Reset NVIDIA dGPU tuning to stock defaults");
                    true
                }
                Err(NvmlError::GpuSuspended) => {
                    tracing::info!("Skipped dGPU tuning reset: GPU is suspended (D3cold)");
                    false
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to reset NVIDIA dGPU tuning");
                    false
                }
            }
        })
        .unwrap_or(false)
    }

    pub(super) fn mark_nvml_skip_shutdown_on_drop(&self) {
        if let Some(nvml) = self.nvml.get() {
            nvml.mark_skip_shutdown_on_drop();
        }
    }

    /// Resets volatile dGPU tuning on lifecycle transitions (`battery`, `suspend`, `shutdown`).
    /// Never initializes NVML lazily and never wakes a dGPU suspended in D3cold.
    pub(super) fn reset_dgpu_tuning_lifecycle(
        &self,
        reason: &str,
        allow_during_sleep_or_shutdown: bool,
    ) {
        if let Some(nvml) = self.nvml.get() {
            if reason == "shutdown" {
                nvml.mark_skip_shutdown_on_drop();
            } else if reason == "suspend" {
                nvml.bump_nvapi_session_epoch();
            }
        }
        if !self.dgpu_tuning_active.load(Ordering::Acquire) {
            return;
        }
        if self.is_domain_poisoned(HardwareDomain::Nvml)
            || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        {
            return;
        }
        let Some(nvml) = self.nvml.get().map(std::sync::Arc::clone) else {
            return;
        };
        if !self.is_dgpu_pci_active() {
            tracing::debug!(
                reason,
                "Skipped lifecycle dGPU tuning reset: GPU is suspended (D3cold)"
            );
            return;
        }
        let _ = self.run_arbited_write(
            HardwareDomain::Nvml,
            ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return;
                };
                if !allow_during_sleep_or_shutdown
                    && self
                        .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                        .is_err()
                {
                    return;
                }
                if self.is_domain_poisoned(HardwareDomain::Nvml)
                    || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
                    || !self.is_dgpu_pci_active()
                {
                    return;
                }
                match nvml.reset_gpu_tuning(DEFAULT_GPU_INDEX) {
                    Ok(()) => {
                        self.dgpu_tuning_active.store(false, Ordering::Release);
                        self.invalidate_nvml_power_caches();
                        tracing::info!(
                            reason,
                            "Reset active NVIDIA dGPU tuning to stock defaults on lifecycle transition"
                        );
                    }
                    Err(NvmlError::GpuSuspended) => {
                        tracing::debug!(
                            reason,
                            "Skipped lifecycle dGPU tuning reset: GPU is suspended (D3cold)"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            reason,
                            error = %err,
                            "Failed lifecycle reset of NVIDIA dGPU tuning"
                        );
                    }
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tuning_request_envelope_and_locked_clock_bounds() {
        assert!(parse_and_validate_tuning_request("{}").is_ok());
        assert!(parse_and_validate_tuning_request(
            r#"{"coreOffsetMhz":100,"memOffsetMhz":500,"lockedMinMhz":1200,"lockedMaxMhz":2400}"#
        )
        .is_ok());
        assert!(parse_and_validate_tuning_request(
            r#"{"undervoltFlatten":{"boostOffsetMhz":150,"maxVoltageMv":900}}"#
        )
        .is_ok());
        assert!(parse_and_validate_tuning_request(r#"{"lockedMinMhz":1200}"#).is_err());
        assert!(
            parse_and_validate_tuning_request(r#"{"lockedMinMhz":2400,"lockedMaxMhz":1200}"#)
                .is_err()
        );
        assert!(parse_and_validate_tuning_request(
            r#"{"resetLockedClocks":true,"lockedMinMhz":1200,"lockedMaxMhz":2400}"#
        )
        .is_err());
        assert!(
            parse_and_validate_tuning_request(r#"{"lockedMinMhz":0,"lockedMaxMhz":1200}"#).is_err()
        );
        assert!(parse_and_validate_tuning_request(r#"{"powerLimitMw":0}"#).is_err());
        assert!(parse_and_validate_tuning_request(
            r#"{"vfOffsets":[{"index":1,"offsetMhz":50},{"index":1,"offsetMhz":75}]}"#
        )
        .is_err());
        assert!(parse_and_validate_tuning_request("[]").is_err());
        assert!(parse_and_validate_tuning_request("invalid").is_err());
        // Pre-lock offset range bounds (P2-03)
        assert!(parse_and_validate_tuning_request(&format!(
            r#"{{"coreOffsetMhz":{}}}"#,
            DEFAULT_CORE_OFFSET_MAX_MHZ + 1
        ))
        .is_err());
        assert!(parse_and_validate_tuning_request(&format!(
            r#"{{"coreOffsetMhz":{}}}"#,
            DEFAULT_CORE_OFFSET_MIN_MHZ - 1
        ))
        .is_err());
        assert!(parse_and_validate_tuning_request(&format!(
            r#"{{"memOffsetMhz":{}}}"#,
            DEFAULT_MEM_OFFSET_MAX_MHZ + 1
        ))
        .is_err());
        assert!(parse_and_validate_tuning_request(&format!(
            r#"{{"memOffsetMhz":{}}}"#,
            DEFAULT_MEM_OFFSET_MIN_MHZ - 1
        ))
        .is_err());
    }

    #[test]
    fn dgpu_pci_runtime_active_fails_closed() {
        let sys_root = std::path::Path::new("/mock-sys-root");
        let sysfs = ucc_hardware::MockSysfs::new();
        // Missing BDF -> false
        assert!(!is_dgpu_pci_runtime_active(&sysfs, sys_root, None));
        // Unreadable / missing runtime_status -> false
        assert!(!is_dgpu_pci_runtime_active(
            &sysfs,
            sys_root,
            Some("0000:01:00.0")
        ));
        let status_path = sys_root.join("sys/bus/pci/devices/0000:01:00.0/power/runtime_status");
        // suspended -> false
        sysfs.set_file(status_path.clone(), "suspended\n");
        assert!(!is_dgpu_pci_runtime_active(
            &sysfs,
            sys_root,
            Some("0000:01:00.0")
        ));
        // active -> true
        sysfs.set_file(status_path, "active\n");
        assert!(is_dgpu_pci_runtime_active(
            &sysfs,
            sys_root,
            Some("0000:01:00.0")
        ));
    }
}
