// SPDX-License-Identifier: GPL-3.0-or-later
//! NVIDIA dGPU tuning, clock offsets, locked clocks, and V/F curve undervolting
//! built on top of `NvmlWrapper` with strict D3cold guards.

use std::ffi::c_uint;

use serde::{Deserialize, Serialize};

use crate::nvml::{
    NvmlError, NvmlWrapper, NVML_CLOCK_GRAPHICS, NVML_CLOCK_MEM, NVML_ERROR_INVALID_ARGUMENT,
};

/// Default fallback offset bounds when NVML does not report driver min/max limits.
pub const DEFAULT_CORE_OFFSET_MIN_MHZ: i32 = -500;
pub const DEFAULT_CORE_OFFSET_MAX_MHZ: i32 = 500;
pub const DEFAULT_MEM_OFFSET_MIN_MHZ: i32 = -1000;
pub const DEFAULT_MEM_OFFSET_MAX_MHZ: i32 = 3000;

/// Default graphics clock range bounds when NVML does not report a range.
pub const DEFAULT_CLOCK_RANGE_MIN_MHZ: u32 = 210;
pub const DEFAULT_CLOCK_RANGE_MAX_MHZ: u32 = 3100;

/// Conservative safety clamp for V/F point offsets (MHz).
pub const MIN_VF_OFFSET_MHZ: i32 = -1000;
pub const MAX_VF_OFFSET_MHZ: i32 = 500;

/// NVML performance state index used for full-boost clock offset reads/writes.
const NVML_PSTATE_0: c_uint = 0;

/// Single point on the GPU voltage-frequency (V/F) boost curve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VfCurvePoint {
    pub index: u8,
    pub freq_mhz: u32,
    pub voltage_mv: u32,
    pub offset_mhz: i32,
}

/// Requested per-point offset update on the V/F curve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VfOffsetUpdate {
    pub index: u8,
    pub offset_mhz: i32,
}

/// Parameters for flattening the V/F curve into an undervolt plateau.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UndervoltFlattenRequest {
    pub boost_offset_mhz: i32,
    pub max_voltage_mv: u32,
}

/// Partial update payload accepted by `SetDGpuTuningJSON`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GpuTuningRequest {
    pub core_offset_mhz: Option<i32>,
    pub mem_offset_mhz: Option<i32>,
    pub locked_min_mhz: Option<u32>,
    pub locked_max_mhz: Option<u32>,
    pub reset_locked_clocks: Option<bool>,
    pub power_limit_mw: Option<u32>,
    pub undervolt_flatten: Option<UndervoltFlattenRequest>,
    pub vf_offsets: Option<Vec<VfOffsetUpdate>>,
}

/// Snapshot of GPU tuning capabilities and current state returned by `GetDGpuTuningJSON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuTuningState {
    pub supported: bool,
    pub vf_curve_supported: bool,
    pub core_offset_mhz: i32,
    pub core_offset_min_mhz: i32,
    pub core_offset_max_mhz: i32,
    pub mem_offset_mhz: i32,
    pub mem_offset_min_mhz: i32,
    pub mem_offset_max_mhz: i32,
    pub locked_clocks_enabled: bool,
    pub locked_min_mhz: u32,
    pub locked_max_mhz: u32,
    pub clock_range_min_mhz: u32,
    pub clock_range_max_mhz: u32,
    pub core_voltage_mv: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hotspot_temp_c: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_temp_c: Option<u32>,
    pub core_clock_mhz: Option<u32>,
    pub power_limit_mw: Option<u32>,
    pub power_limit_min_mw: Option<u32>,
    pub power_limit_max_mw: Option<u32>,
    pub vf_curve: Vec<VfCurvePoint>,
}

impl GpuTuningState {
    /// Returns a placeholder state used when tuning is unsupported or the GPU is in D3cold.
    pub fn unsupported() -> Self {
        Self {
            supported: false,
            vf_curve_supported: false,
            core_offset_mhz: 0,
            core_offset_min_mhz: DEFAULT_CORE_OFFSET_MIN_MHZ,
            core_offset_max_mhz: DEFAULT_CORE_OFFSET_MAX_MHZ,
            mem_offset_mhz: 0,
            mem_offset_min_mhz: DEFAULT_MEM_OFFSET_MIN_MHZ,
            mem_offset_max_mhz: DEFAULT_MEM_OFFSET_MAX_MHZ,
            locked_clocks_enabled: false,
            locked_min_mhz: DEFAULT_CLOCK_RANGE_MIN_MHZ,
            locked_max_mhz: DEFAULT_CLOCK_RANGE_MAX_MHZ,
            clock_range_min_mhz: DEFAULT_CLOCK_RANGE_MIN_MHZ,
            clock_range_max_mhz: DEFAULT_CLOCK_RANGE_MAX_MHZ,
            core_voltage_mv: None,
            hotspot_temp_c: None,
            vram_temp_c: None,
            core_clock_mhz: None,
            power_limit_mw: None,
            power_limit_min_mw: None,
            power_limit_max_mw: None,
            vf_curve: Vec::new(),
        }
    }
}

/// Computes per-point V/F curve offsets that boost frequencies up to `max_voltage_mv`
/// and flatten all higher-voltage points to the frequency achieved at `max_voltage_mv`.
///
/// Returns an empty vector if `curve` is empty or if `max_voltage_mv` is below every
/// point on the curve. Preserves the input order of `curve`.
pub fn compute_undervolt_flatten_offsets(
    curve: &[VfCurvePoint],
    req: UndervoltFlattenRequest,
) -> Vec<VfOffsetUpdate> {
    if curve.is_empty() {
        return Vec::new();
    }
    let boost = req
        .boost_offset_mhz
        .clamp(MIN_VF_OFFSET_MHZ, MAX_VF_OFFSET_MHZ);

    // Pick the highest-voltage point that does not exceed `max_voltage_mv`; if none
    // exists, refuse to flatten the entire curve down to idle clocks.
    let Some(anchor) = curve
        .iter()
        .filter(|p| p.voltage_mv <= req.max_voltage_mv)
        .max_by_key(|p| (p.voltage_mv, p.index))
    else {
        return Vec::new();
    };
    let target_freq_mhz = (anchor.freq_mhz as i64 + boost as i64).max(1);

    curve
        .iter()
        .map(|p| {
            let offset_mhz = if p.voltage_mv <= req.max_voltage_mv {
                boost
            } else {
                let stock_freq = p.freq_mhz as i64;
                (target_freq_mhz - stock_freq)
                    .clamp(MIN_VF_OFFSET_MHZ as i64, MAX_VF_OFFSET_MHZ as i64)
                    as i32
            };
            VfOffsetUpdate {
                index: p.index,
                offset_mhz,
            }
        })
        .collect()
}

pub(super) fn validate_clock_offset(
    offset_mhz: i32,
    min_mhz: i32,
    max_mhz: i32,
) -> Result<(), NvmlError> {
    if min_mhz > max_mhz || offset_mhz < min_mhz || offset_mhz > max_mhz {
        return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT));
    }
    Ok(())
}

pub(super) fn validate_locked_clock_range_with_max(
    min_mhz: u32,
    max_mhz: u32,
    max_allowed_mhz: u32,
) -> Result<(), NvmlError> {
    let upper = max_allowed_mhz.max(DEFAULT_CLOCK_RANGE_MIN_MHZ);
    if min_mhz == 0
        || max_mhz == 0
        || max_mhz == u32::MAX
        || min_mhz < DEFAULT_CLOCK_RANGE_MIN_MHZ
        || min_mhz > max_mhz
        || max_mhz > upper
    {
        return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT));
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn validate_locked_clock_range(min_mhz: u32, max_mhz: u32) -> Result<(), NvmlError> {
    validate_locked_clock_range_with_max(min_mhz, max_mhz, DEFAULT_CLOCK_RANGE_MAX_MHZ)
}

impl NvmlWrapper {
    /// Reads current tuning state and capabilities for GPU `index` (D3cold-guarded).
    pub fn get_gpu_tuning(&self, index: u32) -> Result<GpuTuningState, NvmlError> {
        let (session_guard, handle, bdf) = self.resolve_pinned_handle_and_bdf_by_index(index)?;
        self.get_gpu_tuning_for_handle(session_guard, handle, &bdf)
    }

    /// Reads current tuning state and capabilities for PCI `bdf` (D3cold-guarded).
    pub fn get_gpu_tuning_by_bdf(&self, bdf: &str) -> Result<GpuTuningState, NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_bdf(bdf)?;
        self.get_gpu_tuning_for_handle(session_guard, handle, bdf)
    }

    /// Applies one or more tuning changes for GPU `index` (D3cold-guarded).
    pub fn apply_gpu_tuning(&self, index: u32, req: &GpuTuningRequest) -> Result<(), NvmlError> {
        let (session_guard, handle, bdf) = self.resolve_pinned_handle_and_bdf_by_index(index)?;
        self.apply_gpu_tuning_with_nvapi(session_guard, handle, &bdf, req)
    }

    /// Applies one or more tuning changes for PCI `bdf` (D3cold-guarded).
    pub fn apply_gpu_tuning_by_bdf(
        &self,
        bdf: &str,
        req: &GpuTuningRequest,
    ) -> Result<(), NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_bdf(bdf)?;
        self.apply_gpu_tuning_with_nvapi(session_guard, handle, bdf, req)
    }

    /// Resets clock offsets, locked clocks, power limit, and V/F curve for GPU `index`.
    pub fn reset_gpu_tuning(&self, index: u32) -> Result<(), NvmlError> {
        let (session_guard, handle, bdf) = self.resolve_pinned_handle_and_bdf_by_index(index)?;
        self.reset_gpu_tuning_with_nvapi(session_guard, handle, &bdf)
    }

    /// Resets clock offsets, locked clocks, power limit, and V/F curve for PCI `bdf`.
    pub fn reset_gpu_tuning_by_bdf(&self, bdf: &str) -> Result<(), NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_bdf(bdf)?;
        self.reset_gpu_tuning_with_nvapi(session_guard, handle, bdf)
    }

    /// Sets the graphics core clock offset in MHz for GPU `index`.
    pub fn set_core_clock_offset(&self, index: u32, offset_mhz: i32) -> Result<(), NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_index(index)?;
        self.set_clock_offset_for_handle(session_guard, handle, NVML_CLOCK_GRAPHICS, offset_mhz)
    }

    /// Sets the memory clock offset in MHz for GPU `index`.
    pub fn set_mem_clock_offset(&self, index: u32, offset_mhz: i32) -> Result<(), NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_index(index)?;
        self.set_clock_offset_for_handle(session_guard, handle, NVML_CLOCK_MEM, offset_mhz)
    }

    /// Locks graphics clock range `[min_mhz, max_mhz]` for GPU `index`.
    pub fn set_gpu_locked_clocks(
        &self,
        index: u32,
        min_mhz: u32,
        max_mhz: u32,
    ) -> Result<(), NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_index(index)?;
        self.set_locked_clocks_for_handle(session_guard, handle, min_mhz, max_mhz)
    }

    /// Unlocks graphics clocks back to automatic driver control for GPU `index`.
    pub fn reset_gpu_locked_clocks(&self, index: u32) -> Result<(), NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_index(index)?;
        self.reset_locked_clocks_for_handle(session_guard, handle)
    }

    /// Reads the GPU V/F curve points for GPU `index` when driver/NvAPI support is available.
    pub fn read_vf_curve(&self, index: u32) -> Result<Vec<VfCurvePoint>, NvmlError> {
        let (_session_guard, _handle, bdf) = self.resolve_pinned_handle_and_bdf_by_index(index)?;
        drop(_session_guard);
        self.with_awake_nvapi_for_bdf(&bdf, |nvapi, b, bdfs| nvapi.read_vf_curve_for_bdf(b, bdfs))
            .flatten()
            .ok_or(NvmlError::Unsupported(
                "V/F curve read is not supported by the current NVML/NvAPI backend",
            ))
    }

    /// Writes explicit per-point V/F curve offsets for GPU `index`.
    pub fn write_vf_curve_offsets(
        &self,
        index: u32,
        updates: &[VfOffsetUpdate],
    ) -> Result<(), NvmlError> {
        let req = GpuTuningRequest {
            vf_offsets: Some(updates.to_vec()),
            ..Default::default()
        };
        self.apply_gpu_tuning(index, &req)
    }

    /// Reads the V/F curve, computes a flattened undervolt plateau, writes it, and returns
    /// the resulting curve points.
    pub fn flatten_vf_curve_undervolt(
        &self,
        index: u32,
        req: UndervoltFlattenRequest,
    ) -> Result<Vec<VfCurvePoint>, NvmlError> {
        let curve = self.read_vf_curve(index)?;
        let updates = compute_undervolt_flatten_offsets(&curve, req);
        self.write_vf_curve_offsets(index, &updates)?;
        let mut updated = curve;
        for u in updates {
            if let Some(pt) = updated.iter_mut().find(|p| p.index == u.index) {
                pt.offset_mhz = u.offset_mhz;
            }
        }
        Ok(updated)
    }

    /// Resets all V/F curve offsets back to 0 MHz for GPU `index`.
    pub fn reset_vf_curve(&self, index: u32) -> Result<(), NvmlError> {
        let (_session_guard, _handle, bdf) = self.resolve_pinned_handle_and_bdf_by_index(index)?;
        drop(_session_guard);
        if self.reset_vf_curve_by_bdf(&bdf)? {
            Ok(())
        } else {
            Err(NvmlError::Unsupported(
                "V/F curve reset is not supported by the current NVML/NvAPI backend",
            ))
        }
    }

    /// Reads power management limit constraints `(min_mw, max_mw)` by PCI BDF.
    pub fn get_power_limit_constraints_by_bdf(&self, bdf: &str) -> Result<(u32, u32), NvmlError> {
        use crate::nvml::{is_fatal_nvml_error, NVML_ERROR_NOT_SUPPORTED, NVML_SUCCESS};
        let (session_guard, handle) = self.resolve_pinned_handle_by_bdf(bdf)?;
        let (mut min_mw, mut max_mw): (std::ffi::c_uint, std::ffi::c_uint) = (0, 0);
        let ret = unsafe {
            (self.fn_device_get_power_management_limit_constraints)(
                handle,
                &mut min_mw,
                &mut max_mw,
            )
        };
        if ret != NVML_SUCCESS {
            return Err(if is_fatal_nvml_error(ret) {
                self.handle_fatal_nvml_error(session_guard, ret)
            } else {
                NvmlError::NvmlCall(ret)
            });
        }
        if min_mw == 0 || max_mw < min_mw {
            return Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED));
        }
        Ok((min_mw, max_mw))
    }
}

mod nvapi_ops;
mod nvapi_vf;
mod nvapi_vf_types;
mod ops;

#[cfg(test)]
mod tests;
