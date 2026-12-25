// SPDX-License-Identifier: GPL-3.0-or-later
//! Daemon backend handlers for NVIDIA GPU tuning, clock offsets, locked clocks,
//! and V/F curve undervolting (`GetDGpuTuningJSON`, `SetDGpuTuningJSON`, `ResetDGpuTuning`).

use super::LiveUccdBackend;
use std::sync::atomic::Ordering;
use ucc_hardware::{GpuTuningRequest, GpuTuningState, NvmlError};

const DEFAULT_GPU_INDEX: u32 = 0;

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
    if let (Some(min), Some(max)) = (req.locked_min_mhz, req.locked_max_mhz) {
        if min > max {
            return Err(format!(
                "lockedMinMhz ({min}) cannot exceed lockedMaxMhz ({max})"
            ));
        }
    }
    Ok(req)
}

impl LiveUccdBackend {
    /// Returns the currently initialized NVML wrapper only when the dGPU is active and
    /// unpoisoned. Never initializes NVML lazily while the daemon is shutting down,
    /// suspending, or the NVML/sysfs domain is poisoned.
    fn active_nvml_for_tuning(&self) -> Option<std::sync::Arc<ucc_hardware::NvmlWrapper>> {
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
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
        let Some(nvml) = self.active_nvml_for_tuning() else {
            tracing::warn!("Cannot apply dGPU tuning: NVML unavailable or dGPU sleeping");
            return false;
        };
        match nvml.apply_gpu_tuning(DEFAULT_GPU_INDEX, &req) {
            Ok(()) => {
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
    }

    pub(super) fn reset_dgpu_tuning_impl(&self) -> bool {
        let Some(nvml) = self.active_nvml_for_tuning() else {
            tracing::warn!("Cannot reset dGPU tuning: NVML unavailable or dGPU sleeping");
            return false;
        };
        match nvml.reset_gpu_tuning(DEFAULT_GPU_INDEX) {
            Ok(()) => {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tuning_request_envelope_and_locked_clock_bounds() {
        assert!(parse_and_validate_tuning_request("{}").is_ok());
        assert!(
            parse_and_validate_tuning_request(
                r#"{"coreOffsetMhz":100,"memOffsetMhz":500,"lockedMinMhz":1200,"lockedMaxMhz":2400}"#
            )
            .is_ok()
        );
        assert!(
            parse_and_validate_tuning_request(
                r#"{"undervoltFlatten":{"boostOffsetMhz":150,"maxVoltageMv":900}}"#
            )
            .is_ok()
        );
        assert!(parse_and_validate_tuning_request(r#"{"lockedMinMhz":1200}"#).is_err());
        assert!(
            parse_and_validate_tuning_request(r#"{"lockedMinMhz":2400,"lockedMaxMhz":1200}"#)
                .is_err()
        );
        assert!(parse_and_validate_tuning_request("[]").is_err());
        assert!(parse_and_validate_tuning_request("invalid").is_err());
    }
}
