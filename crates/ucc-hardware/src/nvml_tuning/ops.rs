// SPDX-License-Identifier: GPL-3.0-or-later
//! Low-level NVML tuning operations for `nvml_tuning`.
//!
//! All helpers borrow `&RwLockReadGuard<'_, ()>` so the session read lock and
//! verified D0 handle remain continuously pinned across multi-step calls, and
//! any fatal NVML error (`UNINITIALIZED`, `GPU_IS_LOST`, `RESET_REQUIRED`)
//! aborts the operation immediately before resetting the session once.

use std::ffi::{c_uint, c_void};
use std::sync::RwLockReadGuard;

use super::{
    validate_clock_offset, validate_locked_clock_range_with_max, GpuTuningRequest, GpuTuningState,
    DEFAULT_CLOCK_RANGE_MAX_MHZ, DEFAULT_CLOCK_RANGE_MIN_MHZ, DEFAULT_CORE_OFFSET_MAX_MHZ,
    DEFAULT_CORE_OFFSET_MIN_MHZ, DEFAULT_MEM_OFFSET_MAX_MHZ, DEFAULT_MEM_OFFSET_MIN_MHZ,
    NVML_PSTATE_0,
};
use crate::nvml::{
    is_fatal_nvml_error, NvmlClockOffset, NvmlError, NvmlWrapper, NVML_CLOCK_GRAPHICS,
    NVML_CLOCK_MEM, NVML_CLOCK_OFFSET_VER1, NVML_ERROR_INVALID_ARGUMENT, NVML_ERROR_NOT_SUPPORTED,
    NVML_SUCCESS,
};

fn default_offset_bounds(clock_type: c_uint) -> (i32, i32) {
    if clock_type == NVML_CLOCK_GRAPHICS {
        (DEFAULT_CORE_OFFSET_MIN_MHZ, DEFAULT_CORE_OFFSET_MAX_MHZ)
    } else {
        (DEFAULT_MEM_OFFSET_MIN_MHZ, DEFAULT_MEM_OFFSET_MAX_MHZ)
    }
}

#[derive(Clone, Copy)]
enum LockedClocksRollback {
    None,
    Reset,
    Restore(u32, u32),
}

struct RollbackState {
    pstate: c_uint,
    power_limit: Option<u32>,
    locked_clocks: LockedClocksRollback,
    mem_offset: Option<i32>,
    core_offset: Option<i32>,
}

impl NvmlWrapper {
    fn finish_nvml_op<'a, T>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        res: Result<T, NvmlError>,
    ) -> Result<T, NvmlError> {
        match res {
            Err(NvmlError::NvmlCall(code)) if is_fatal_nvml_error(code) => {
                Err(self.handle_fatal_nvml_error(session_guard, code))
            }
            other => other,
        }
    }

    fn current_pstate_or_p0_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        _handle: *mut c_void,
    ) -> Result<c_uint, NvmlError> {
        // Clock offsets are always read/written against full-boost P0 (NVML_PSTATE_0)
        // so idle P8 states do not misdirect tuning writes.
        Ok(NVML_PSTATE_0)
    }

    fn read_clock_offset_info_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
        clock_type: c_uint,
        pstate: c_uint,
    ) -> Result<Option<(i32, i32, i32)>, NvmlError> {
        if let Some(f) = self.fn_device_get_clock_offsets {
            let mut info = NvmlClockOffset {
                version: NVML_CLOCK_OFFSET_VER1,
                clock_type,
                pstate,
                ..Default::default()
            };
            let ret = unsafe { f(handle, &mut info) };
            if ret == NVML_SUCCESS {
                return Ok(Some((
                    info.clock_offset_mhz,
                    info.min_clock_offset_mhz,
                    info.max_clock_offset_mhz,
                )));
            }
            if is_fatal_nvml_error(ret) {
                return Err(NvmlError::NvmlCall(ret));
            }
        }

        // Legacy NVML offset getter fallback using cached function pointers.
        let getter = match clock_type {
            NVML_CLOCK_GRAPHICS => self.fn_device_get_gpc_clk_vf_offset,
            NVML_CLOCK_MEM => self.fn_device_get_mem_clk_vf_offset,
            _ => return Ok(None),
        };
        let Some(getter) = getter else {
            return Ok(None);
        };
        let mut offset: i32 = 0;
        let ret = unsafe { getter(handle, &mut offset) };
        if ret == NVML_SUCCESS {
            let (min_o, max_o) = default_offset_bounds(clock_type);
            Ok(Some((offset, min_o, max_o)))
        } else if is_fatal_nvml_error(ret) {
            Err(NvmlError::NvmlCall(ret))
        } else {
            Ok(None)
        }
    }

    fn read_core_clock_mhz_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
    ) -> Result<Option<u32>, NvmlError> {
        let Some(f) = self.fn_device_get_clock_info else {
            return Ok(None);
        };
        let mut mhz: c_uint = 0;
        let ret = unsafe { f(handle, NVML_CLOCK_GRAPHICS, &mut mhz) };
        if ret == NVML_SUCCESS {
            Ok(Some(mhz))
        } else if is_fatal_nvml_error(ret) {
            Err(NvmlError::NvmlCall(ret))
        } else {
            Ok(None)
        }
    }

    fn read_max_clock_mhz_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
    ) -> Result<u32, NvmlError> {
        let Some(f) = self.fn_device_get_max_clock_info else {
            return Ok(DEFAULT_CLOCK_RANGE_MAX_MHZ);
        };
        let mut mhz: c_uint = 0;
        let ret = unsafe { f(handle, NVML_CLOCK_GRAPHICS, &mut mhz) };
        if ret == NVML_SUCCESS && mhz >= DEFAULT_CLOCK_RANGE_MIN_MHZ {
            Ok(mhz)
        } else if is_fatal_nvml_error(ret) {
            Err(NvmlError::NvmlCall(ret))
        } else {
            Ok(DEFAULT_CLOCK_RANGE_MAX_MHZ)
        }
    }

    fn read_power_limit_constraints_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
    ) -> Result<(Option<u32>, Option<u32>), NvmlError> {
        let mut min_mw: c_uint = 0;
        let mut max_mw: c_uint = 0;
        let ret = unsafe {
            (self.fn_device_get_power_management_limit_constraints)(
                handle,
                &mut min_mw,
                &mut max_mw,
            )
        };
        if ret == NVML_SUCCESS {
            Ok((Some(min_mw), Some(max_mw)))
        } else if is_fatal_nvml_error(ret) {
            Err(NvmlError::NvmlCall(ret))
        } else {
            Ok((None, None))
        }
    }

    fn read_power_limit_mw_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
    ) -> Result<Option<u32>, NvmlError> {
        let Some(f) = self.fn_device_get_power_management_limit else {
            return Ok(None);
        };
        let mut mw: c_uint = 0;
        let ret = unsafe { f(handle, &mut mw) };
        if ret == NVML_SUCCESS {
            Ok(Some(mw))
        } else if is_fatal_nvml_error(ret) {
            Err(NvmlError::NvmlCall(ret))
        } else {
            Ok(None)
        }
    }

    fn read_default_power_limit_mw_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
    ) -> Result<Option<u32>, NvmlError> {
        let Some(f) = self.fn_device_get_power_management_default_limit else {
            return Ok(None);
        };
        let mut mw: c_uint = 0;
        let ret = unsafe { f(handle, &mut mw) };
        if ret == NVML_SUCCESS {
            Ok(Some(mw))
        } else if is_fatal_nvml_error(ret) {
            Err(NvmlError::NvmlCall(ret))
        } else {
            Ok(None)
        }
    }

    fn set_clock_offset_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
        pstate: c_uint,
        clock_type: c_uint,
        offset_mhz: i32,
    ) -> Result<(), NvmlError> {
        let mut last_ret = NVML_ERROR_NOT_SUPPORTED;

        if let Some(setter) = self.fn_device_set_clock_offsets {
            let mut info = NvmlClockOffset {
                version: NVML_CLOCK_OFFSET_VER1,
                clock_type,
                pstate,
                clock_offset_mhz: offset_mhz,
                ..Default::default()
            };
            let ret = unsafe { setter(handle, &mut info) };
            if ret == NVML_SUCCESS {
                return Ok(());
            }
            if is_fatal_nvml_error(ret) {
                return Err(NvmlError::NvmlCall(ret));
            }
            last_ret = ret;
        }

        let setter = match clock_type {
            NVML_CLOCK_GRAPHICS => self.fn_device_set_gpc_clk_vf_offset,
            NVML_CLOCK_MEM => self.fn_device_set_mem_clk_vf_offset,
            _ => return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT)),
        };
        if let Some(setter) = setter {
            let ret = unsafe { setter(handle, offset_mhz) };
            if ret == NVML_SUCCESS {
                return Ok(());
            }
            if is_fatal_nvml_error(ret) {
                return Err(NvmlError::NvmlCall(ret));
            }
            last_ret = ret;
        }

        Err(NvmlError::NvmlCall(last_ret))
    }

    fn set_locked_clocks_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
        min_mhz: u32,
        max_mhz: u32,
    ) -> Result<(), NvmlError> {
        let Some(setter) = self.fn_device_set_gpu_locked_clocks else {
            return Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED));
        };
        let ret = unsafe { setter(handle, min_mhz, max_mhz) };
        if ret == NVML_SUCCESS {
            self.locked_clocks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(handle as usize, (min_mhz, max_mhz));
            Ok(())
        } else {
            Err(NvmlError::NvmlCall(ret))
        }
    }

    fn reset_locked_clocks_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
    ) -> Result<(), NvmlError> {
        let Some(setter) = self.fn_device_reset_gpu_locked_clocks else {
            return Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED));
        };
        let ret = unsafe { setter(handle) };
        if ret == NVML_SUCCESS {
            self.locked_clocks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(handle as usize));
            Ok(())
        } else {
            Err(NvmlError::NvmlCall(ret))
        }
    }

    fn set_power_limit_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
        power_mw: u32,
    ) -> Result<(), NvmlError> {
        let ret = unsafe { (self.fn_device_set_power_management_limit)(handle, power_mw) };
        if ret == NVML_SUCCESS {
            Ok(())
        } else {
            Err(NvmlError::NvmlCall(ret))
        }
    }

    fn get_gpu_tuning_inner(
        &self,
        session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
    ) -> Result<GpuTuningState, NvmlError> {
        let pstate = self.current_pstate_or_p0_raw(session_guard, handle)?;
        let core_info =
            self.read_clock_offset_info_raw(session_guard, handle, NVML_CLOCK_GRAPHICS, pstate)?;
        let mem_info =
            self.read_clock_offset_info_raw(session_guard, handle, NVML_CLOCK_MEM, pstate)?;
        let core_clock_mhz = self.read_core_clock_mhz_raw(session_guard, handle)?;
        let max_clock_mhz = self.read_max_clock_mhz_raw(session_guard, handle)?;
        let (power_limit_min_mw, power_limit_max_mw) =
            self.read_power_limit_constraints_raw(session_guard, handle)?;
        let power_limit_mw = self.read_power_limit_mw_raw(session_guard, handle)?;

        let (core_offset_mhz, core_offset_min_mhz, core_offset_max_mhz) =
            core_info.unwrap_or((0, DEFAULT_CORE_OFFSET_MIN_MHZ, DEFAULT_CORE_OFFSET_MAX_MHZ));
        let (mem_offset_mhz, mem_offset_min_mhz, mem_offset_max_mhz) =
            mem_info.unwrap_or((0, DEFAULT_MEM_OFFSET_MIN_MHZ, DEFAULT_MEM_OFFSET_MAX_MHZ));

        let supported = core_info.is_some()
            || mem_info.is_some()
            || power_limit_max_mw.is_some()
            || core_clock_mhz.is_some();

        let locked = self
            .locked_clocks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(handle as usize))
            .copied();
        let (locked_clocks_enabled, locked_min_mhz, locked_max_mhz) = match locked {
            Some((mn, mx)) => (true, mn, mx),
            None => (
                false,
                DEFAULT_CLOCK_RANGE_MIN_MHZ,
                max_clock_mhz.max(DEFAULT_CLOCK_RANGE_MIN_MHZ),
            ),
        };

        Ok(GpuTuningState {
            supported,
            vf_curve_supported: false,
            core_offset_mhz,
            core_offset_min_mhz,
            core_offset_max_mhz,
            mem_offset_mhz,
            mem_offset_min_mhz,
            mem_offset_max_mhz,
            locked_clocks_enabled,
            locked_min_mhz,
            locked_max_mhz,
            clock_range_min_mhz: DEFAULT_CLOCK_RANGE_MIN_MHZ,
            clock_range_max_mhz: max_clock_mhz.max(DEFAULT_CLOCK_RANGE_MIN_MHZ),
            core_voltage_mv: None,
            core_clock_mhz,
            power_limit_mw,
            power_limit_min_mw,
            power_limit_max_mw,
            vf_curve: Vec::new(),
        })
    }

    pub(super) fn get_gpu_tuning_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
    ) -> Result<GpuTuningState, NvmlError> {
        let res = self.get_gpu_tuning_inner(&session_guard, handle);
        self.finish_nvml_op(session_guard, res)
    }

    pub(super) fn set_clock_offset_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        clock_type: c_uint,
        offset_mhz: i32,
    ) -> Result<(), NvmlError> {
        let res = (|| {
            let pstate = self.current_pstate_or_p0_raw(&session_guard, handle)?;
            let info =
                self.read_clock_offset_info_raw(&session_guard, handle, clock_type, pstate)?;
            let (min_o, max_o) = info
                .map(|(_, mn, mx)| (mn, mx))
                .unwrap_or_else(|| default_offset_bounds(clock_type));
            validate_clock_offset(offset_mhz, min_o, max_o)?;
            self.set_clock_offset_raw(&session_guard, handle, pstate, clock_type, offset_mhz)
        })();
        self.finish_nvml_op(session_guard, res)
    }

    pub(super) fn set_locked_clocks_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        min_mhz: u32,
        max_mhz: u32,
    ) -> Result<(), NvmlError> {
        let res = (|| {
            let max_clock_mhz = self.read_max_clock_mhz_raw(&session_guard, handle)?;
            validate_locked_clock_range_with_max(min_mhz, max_mhz, max_clock_mhz)?;
            self.set_locked_clocks_raw(&session_guard, handle, min_mhz, max_mhz)
        })();
        self.finish_nvml_op(session_guard, res)
    }

    pub(super) fn reset_locked_clocks_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
    ) -> Result<(), NvmlError> {
        let res = self.reset_locked_clocks_raw(&session_guard, handle);
        self.finish_nvml_op(session_guard, res)
    }

    fn rollback_tuning_steps(
        &self,
        session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
        rollback: RollbackState,
    ) -> Option<c_uint> {
        if let Some(mw) = rollback.power_limit {
            if let Err(NvmlError::NvmlCall(code)) =
                self.set_power_limit_raw(session_guard, handle, mw)
            {
                if is_fatal_nvml_error(code) {
                    return Some(code);
                }
            }
        }
        match rollback.locked_clocks {
            LockedClocksRollback::None => {}
            LockedClocksRollback::Reset => {
                if let Err(NvmlError::NvmlCall(code)) =
                    self.reset_locked_clocks_raw(session_guard, handle)
                {
                    if is_fatal_nvml_error(code) {
                        return Some(code);
                    }
                }
            }
            LockedClocksRollback::Restore(min_mhz, max_mhz) => {
                if let Err(NvmlError::NvmlCall(code)) =
                    self.set_locked_clocks_raw(session_guard, handle, min_mhz, max_mhz)
                {
                    if is_fatal_nvml_error(code) {
                        return Some(code);
                    }
                }
            }
        }
        if let Some(offset) = rollback.mem_offset {
            if let Err(NvmlError::NvmlCall(code)) = self.set_clock_offset_raw(
                session_guard,
                handle,
                rollback.pstate,
                NVML_CLOCK_MEM,
                offset,
            ) {
                if is_fatal_nvml_error(code) {
                    return Some(code);
                }
            }
        }
        if let Some(offset) = rollback.core_offset {
            if let Err(NvmlError::NvmlCall(code)) = self.set_clock_offset_raw(
                session_guard,
                handle,
                rollback.pstate,
                NVML_CLOCK_GRAPHICS,
                offset,
            ) {
                if is_fatal_nvml_error(code) {
                    return Some(code);
                }
            }
        }
        None
    }

    fn apply_gpu_tuning_inner(
        &self,
        session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
        req: &GpuTuningRequest,
    ) -> Result<(), NvmlError> {
        // 1. Pre-flight validation BEFORE any NVML mutation.
        if req.undervolt_flatten.is_some() || req.vf_offsets.is_some() {
            return Err(NvmlError::Unsupported(
                "V/F curve tuning is not supported by the current NVML backend",
            ));
        }

        let has_locked_pair = match (req.locked_min_mhz, req.locked_max_mhz) {
            (Some(_), Some(_)) => true,
            (None, None) => false,
            _ => return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT)),
        };
        if req.reset_locked_clocks == Some(true) && has_locked_pair {
            return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT));
        }

        let pstate = self.current_pstate_or_p0_raw(session_guard, handle)?;

        let mut prev_core_to_restore = None;
        if let Some(offset) = req.core_offset_mhz {
            let info = self.read_clock_offset_info_raw(
                session_guard,
                handle,
                NVML_CLOCK_GRAPHICS,
                pstate,
            )?;
            let (min_o, max_o) = info
                .map(|(_, mn, mx)| (mn, mx))
                .unwrap_or((DEFAULT_CORE_OFFSET_MIN_MHZ, DEFAULT_CORE_OFFSET_MAX_MHZ));
            validate_clock_offset(offset, min_o, max_o)?;
            prev_core_to_restore = info.map(|(cur, _, _)| cur);
        }

        let mut prev_mem_to_restore = None;
        if let Some(offset) = req.mem_offset_mhz {
            let info =
                self.read_clock_offset_info_raw(session_guard, handle, NVML_CLOCK_MEM, pstate)?;
            let (min_o, max_o) = info
                .map(|(_, mn, mx)| (mn, mx))
                .unwrap_or((DEFAULT_MEM_OFFSET_MIN_MHZ, DEFAULT_MEM_OFFSET_MAX_MHZ));
            validate_clock_offset(offset, min_o, max_o)?;
            prev_mem_to_restore = info.map(|(cur, _, _)| cur);
        }

        if let (Some(min_mhz), Some(max_mhz)) = (req.locked_min_mhz, req.locked_max_mhz) {
            let max_clock_mhz = self.read_max_clock_mhz_raw(session_guard, handle)?;
            validate_locked_clock_range_with_max(min_mhz, max_mhz, max_clock_mhz)?;
        }

        if let Some(power_mw) = req.power_limit_mw {
            let (min_mw, max_mw) = self.read_power_limit_constraints_raw(session_guard, handle)?;
            match (min_mw, max_mw) {
                (Some(mn), Some(mx)) if mn > 0 && mx >= mn && (mn..=mx).contains(&power_mw) => {}
                _ => return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT)),
            }
        }

        let prev_locked_clocks = self
            .locked_clocks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(handle as usize))
            .copied();

        // 2. Apply changes under the continuously held session_guard with rollback.
        let mut applied_core = None;
        let mut applied_mem = None;
        let mut locked_clocks_rollback = LockedClocksRollback::None;

        macro_rules! try_step {
            ($expr:expr) => {
                if let Err(err) = $expr {
                    if matches!(err, NvmlError::NvmlCall(code) if is_fatal_nvml_error(code)) {
                        return Err(err);
                    }
                    if let Some(fatal_code) = self.rollback_tuning_steps(
                        session_guard,
                        handle,
                        RollbackState {
                            pstate,
                            power_limit: None,
                            locked_clocks: locked_clocks_rollback,
                            mem_offset: applied_mem,
                            core_offset: applied_core,
                        },
                    ) {
                        return Err(NvmlError::NvmlCall(fatal_code));
                    }
                    return Err(err);
                }
            };
        }

        if let Some(offset) = req.core_offset_mhz {
            try_step!(self.set_clock_offset_raw(
                session_guard,
                handle,
                pstate,
                NVML_CLOCK_GRAPHICS,
                offset,
            ));
            applied_core = prev_core_to_restore;
        }
        if let Some(offset) = req.mem_offset_mhz {
            try_step!(self.set_clock_offset_raw(
                session_guard,
                handle,
                pstate,
                NVML_CLOCK_MEM,
                offset,
            ));
            applied_mem = prev_mem_to_restore;
        }
        if req.reset_locked_clocks == Some(true) {
            try_step!(self.reset_locked_clocks_raw(session_guard, handle));
            if let Some((min_mhz, max_mhz)) = prev_locked_clocks {
                locked_clocks_rollback = LockedClocksRollback::Restore(min_mhz, max_mhz);
            }
        } else if let (Some(min_mhz), Some(max_mhz)) = (req.locked_min_mhz, req.locked_max_mhz) {
            try_step!(self.set_locked_clocks_raw(session_guard, handle, min_mhz, max_mhz));
            locked_clocks_rollback = match prev_locked_clocks {
                Some((prev_min, prev_max)) => LockedClocksRollback::Restore(prev_min, prev_max),
                None => LockedClocksRollback::Reset,
            };
        }
        if let Some(power_mw) = req.power_limit_mw {
            try_step!(self.set_power_limit_raw(session_guard, handle, power_mw));
        }

        Ok(())
    }

    pub(super) fn apply_gpu_tuning_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        req: &GpuTuningRequest,
    ) -> Result<(), NvmlError> {
        let res = self.apply_gpu_tuning_inner(&session_guard, handle, req);
        self.finish_nvml_op(session_guard, res)
    }

    fn reset_gpu_tuning_inner(
        &self,
        session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
    ) -> Result<(), NvmlError> {
        let pstate = self.current_pstate_or_p0_raw(session_guard, handle)?;
        let mut any_ok = false;
        let mut first_err: Option<NvmlError> = None;

        for clock_type in [NVML_CLOCK_GRAPHICS, NVML_CLOCK_MEM] {
            match self.set_clock_offset_raw(session_guard, handle, pstate, clock_type, 0) {
                Ok(()) => any_ok = true,
                Err(NvmlError::NvmlCall(code)) if is_fatal_nvml_error(code) => {
                    return Err(NvmlError::NvmlCall(code));
                }
                Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)) => {}
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        match self.reset_locked_clocks_raw(session_guard, handle) {
            Ok(()) => any_ok = true,
            Err(NvmlError::NvmlCall(code)) if is_fatal_nvml_error(code) => {
                return Err(NvmlError::NvmlCall(code));
            }
            Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)) => {}
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        if let Some(default_mw) = self.read_default_power_limit_mw_raw(session_guard, handle)? {
            let (min_mw, max_mw) = self.read_power_limit_constraints_raw(session_guard, handle)?;
            let valid_default = matches!(
                (min_mw, max_mw),
                (Some(mn), Some(mx)) if mn > 0 && mx >= mn && (mn..=mx).contains(&default_mw)
            );
            if valid_default {
                match self.set_power_limit_raw(session_guard, handle, default_mw) {
                    Ok(()) => any_ok = true,
                    Err(NvmlError::NvmlCall(code)) if is_fatal_nvml_error(code) => {
                        return Err(NvmlError::NvmlCall(code));
                    }
                    Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)) => {}
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        if any_ok {
            Ok(())
        } else {
            Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED))
        }
    }

    pub(super) fn reset_gpu_tuning_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
    ) -> Result<(), NvmlError> {
        let res = self.reset_gpu_tuning_inner(&session_guard, handle);
        self.finish_nvml_op(session_guard, res)
    }
}
