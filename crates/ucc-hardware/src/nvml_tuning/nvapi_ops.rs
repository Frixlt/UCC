// SPDX-License-Identifier: GPL-3.0-or-later
//! High-level NVML + NvAPI orchestration for `get/apply/reset_gpu_tuning` so
//! `ops.rs` stays within the repository LOC baseline while keeping two-phase
//! V/F pre-flight validation, rollback, and ADR-04 D3cold guards intact.

use std::ffi::c_void;
use std::sync::RwLockReadGuard;

use super::{GpuTuningRequest, GpuTuningState, NVML_PSTATE_0};
use crate::nvml::{
    is_fatal_nvml_error, NvmlError, NvmlWrapper, NVML_CLOCK_GRAPHICS, NVML_ERROR_NOT_SUPPORTED,
};

impl NvmlWrapper {
    pub(super) fn get_gpu_tuning_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        target_bdf: &str,
    ) -> Result<GpuTuningState, NvmlError> {
        let arch = self.read_device_arch_raw(&session_guard, handle);
        let res = self.get_gpu_tuning_inner(&session_guard, handle);
        let mut state = match res {
            Err(NvmlError::NvmlCall(code)) if is_fatal_nvml_error(code) => {
                return Err(self.handle_fatal_nvml_error(session_guard, code));
            }
            other => {
                drop(session_guard);
                other?
            }
        };
        self.enrich_tuning_state_with_nvapi(target_bdf, arch, &mut state);
        Ok(state)
    }

    pub(super) fn apply_gpu_tuning_with_nvapi<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        target_bdf: &str,
        req: &GpuTuningRequest,
    ) -> Result<(), NvmlError> {
        let wants_vf = req.undervolt_flatten.is_some() || req.vf_offsets.is_some();
        if !wants_vf {
            let res = self
                .apply_nvml_fields_inner(&session_guard, handle, req)
                .map(|_| ());
            return self.finish_nvml_op(session_guard, res);
        }
        let core_bounds = self
            .read_clock_offset_info_raw(&session_guard, handle, NVML_CLOCK_GRAPHICS, NVML_PSTATE_0)
            .ok()
            .flatten()
            .map(|(_, mn, mx)| (mn, mx));
        drop(session_guard);
        let Some(prepared) = self.prepare_vf_if_requested(target_bdf, req, core_bounds)? else {
            return Ok(());
        };
        let has_nvml = req.core_offset_mhz.is_some()
            || req.mem_offset_mhz.is_some()
            || req.locked_min_mhz.is_some()
            || req.locked_max_mhz.is_some()
            || req.reset_locked_clocks == Some(true)
            || req.power_limit_mw.is_some();
        let rollback = if has_nvml {
            let (sg, h) = self.resolve_pinned_handle_by_bdf(target_bdf)?;
            let res = self.apply_nvml_fields_inner(&sg, h, req);
            self.finish_nvml_op(sg, res)?
        } else {
            None
        };
        if let Err(err) = self.commit_prepared_vf(target_bdf, prepared) {
            if let Some(rb) = rollback {
                if let Ok((sg, h)) = self.resolve_pinned_handle_by_bdf(target_bdf) {
                    if let Some(fatal) = self.rollback_tuning_steps(&sg, h, rb) {
                        return Err(self.handle_fatal_nvml_error(sg, fatal));
                    }
                }
            }
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn reset_gpu_tuning_with_nvapi<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        target_bdf: &str,
    ) -> Result<(), NvmlError> {
        let nvml_res = match self.reset_gpu_tuning_inner(&session_guard, handle) {
            Err(NvmlError::NvmlCall(code)) if is_fatal_nvml_error(code) => {
                return Err(self.handle_fatal_nvml_error(session_guard, code));
            }
            other => {
                drop(session_guard);
                other
            }
        };
        let vf_reset = self.reset_vf_curve_by_bdf(target_bdf);
        match (nvml_res, vf_reset) {
            (Ok(()), Ok(_)) | (Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)), Ok(true)) => {
                Ok(())
            }
            (Err(err), _) | (Ok(()), Err(err)) => Err(err),
        }
    }
}
