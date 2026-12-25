// SPDX-License-Identifier: GPL-3.0-or-later
//! Low-level NVML tuning operations for `nvml_tuning`.

use std::ffi::{c_uint, c_void};
use std::sync::RwLockReadGuard;

use super::{
    validate_locked_clock_range, GpuTuningRequest, GpuTuningState, DEFAULT_CLOCK_RANGE_MAX_MHZ,
    DEFAULT_CLOCK_RANGE_MIN_MHZ, DEFAULT_CORE_OFFSET_MAX_MHZ, DEFAULT_CORE_OFFSET_MIN_MHZ,
    DEFAULT_MEM_OFFSET_MAX_MHZ, DEFAULT_MEM_OFFSET_MIN_MHZ, NVML_PSTATE_0,
};
use crate::nvml::{
    is_fatal_nvml_error, NvmlClockOffset, NvmlError, NvmlWrapper, NVML_CLOCK_GRAPHICS,
    NVML_CLOCK_MEM, NVML_CLOCK_OFFSET_VER1, NVML_ERROR_INVALID_ARGUMENT,
    NVML_ERROR_NOT_SUPPORTED, NVML_PSTATE_UNKNOWN, NVML_SUCCESS,
};

impl NvmlWrapper {
    fn current_pstate_or_p0(&self, handle: *mut c_void) -> c_uint {
        let Some(f) = self.fn_device_get_performance_state else {
            return NVML_PSTATE_0;
        };
        let mut pstate: c_uint = NVML_PSTATE_UNKNOWN;
        let ret = unsafe { f(handle, &mut pstate) };
        if ret == NVML_SUCCESS && pstate != NVML_PSTATE_UNKNOWN {
            pstate
        } else {
            NVML_PSTATE_0
        }
    }

    fn read_clock_offset_info(
        &self,
        handle: *mut c_void,
        clock_type: c_uint,
        pstate: c_uint,
    ) -> Option<(i32, i32, i32)> {
        if let Some(f) = self.fn_device_get_clock_offsets {
            let mut info = NvmlClockOffset {
                version: NVML_CLOCK_OFFSET_VER1,
                clock_type,
                pstate,
                ..Default::default()
            };
            if unsafe { f(handle, &mut info) } == NVML_SUCCESS {
                return Some((
                    info.clock_offset_mhz,
                    info.min_clock_offset_mhz,
                    info.max_clock_offset_mhz,
                ));
            }
        }

        // Legacy NVML offset getter fallback (graphics/memory).
        let sym: &[u8] = match clock_type {
            NVML_CLOCK_GRAPHICS => b"nvmlDeviceGetGpcClkVfOffset",
            NVML_CLOCK_MEM => b"nvmlDeviceGetMemClkVfOffset",
            _ => return None,
        };
        let getter = unsafe {
            self._lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut i32) -> c_uint>(sym)
                .ok()?
        };
        let mut offset: i32 = 0;
        if unsafe { getter(handle, &mut offset) } == NVML_SUCCESS {
            let (min_o, max_o) = if clock_type == NVML_CLOCK_GRAPHICS {
                (DEFAULT_CORE_OFFSET_MIN_MHZ, DEFAULT_CORE_OFFSET_MAX_MHZ)
            } else {
                (DEFAULT_MEM_OFFSET_MIN_MHZ, DEFAULT_MEM_OFFSET_MAX_MHZ)
            };
            Some((offset, min_o, max_o))
        } else {
            None
        }
    }

    pub(super) fn get_gpu_tuning_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
    ) -> Result<GpuTuningState, NvmlError> {
        let pstate = self.current_pstate_or_p0(handle);
        let core_info = self.read_clock_offset_info(handle, NVML_CLOCK_GRAPHICS, pstate);
        let mem_info = self.read_clock_offset_info(handle, NVML_CLOCK_MEM, pstate);

        let core_clock_mhz = self.fn_device_get_clock_info.and_then(|f| {
            let mut mhz: c_uint = 0;
            (unsafe { f(handle, NVML_CLOCK_GRAPHICS, &mut mhz) } == NVML_SUCCESS).then_some(mhz)
        });
        let max_clock_mhz = self
            .fn_device_get_max_clock_info
            .and_then(|f| {
                let mut mhz: c_uint = 0;
                (unsafe { f(handle, NVML_CLOCK_GRAPHICS, &mut mhz) } == NVML_SUCCESS).then_some(mhz)
            })
            .unwrap_or(DEFAULT_CLOCK_RANGE_MAX_MHZ);

        let (power_limit_min_mw, power_limit_max_mw) = {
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
                (Some(min_mw), Some(max_mw))
            } else if is_fatal_nvml_error(ret) {
                return Err(self.handle_fatal_nvml_error(session_guard, ret));
            } else {
                (None, None)
            }
        };

        let power_limit_mw = self.fn_device_get_power_management_limit.and_then(|f| {
            let mut mw: c_uint = 0;
            (unsafe { f(handle, &mut mw) } == NVML_SUCCESS).then_some(mw)
        });

        drop(session_guard);

        let (core_offset_mhz, core_offset_min_mhz, core_offset_max_mhz) = core_info.unwrap_or((
            0,
            DEFAULT_CORE_OFFSET_MIN_MHZ,
            DEFAULT_CORE_OFFSET_MAX_MHZ,
        ));
        let (mem_offset_mhz, mem_offset_min_mhz, mem_offset_max_mhz) = mem_info.unwrap_or((
            0,
            DEFAULT_MEM_OFFSET_MIN_MHZ,
            DEFAULT_MEM_OFFSET_MAX_MHZ,
        ));

        let supported = core_info.is_some()
            || mem_info.is_some()
            || power_limit_max_mw.is_some()
            || core_clock_mhz.is_some();

        Ok(GpuTuningState {
            supported,
            vf_curve_supported: false,
            core_offset_mhz,
            core_offset_min_mhz,
            core_offset_max_mhz,
            mem_offset_mhz,
            mem_offset_min_mhz,
            mem_offset_max_mhz,
            locked_clocks_enabled: false,
            locked_min_mhz: DEFAULT_CLOCK_RANGE_MIN_MHZ,
            locked_max_mhz: max_clock_mhz.max(DEFAULT_CLOCK_RANGE_MIN_MHZ),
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

    pub(super) fn set_clock_offset_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        clock_type: c_uint,
        offset_mhz: i32,
    ) -> Result<(), NvmlError> {
        let pstate = self.current_pstate_or_p0(handle);
        let mut last_ret = NVML_ERROR_NOT_SUPPORTED;

        if let Ok(setter) = unsafe {
            self._lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut NvmlClockOffset) -> c_uint>(
                    b"nvmlDeviceSetClockOffsets",
                )
        } {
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
                return Err(self.handle_fatal_nvml_error(session_guard, ret));
            }
            last_ret = ret;
        }

        let sym: &[u8] = match clock_type {
            NVML_CLOCK_GRAPHICS => b"nvmlDeviceSetGpcClkVfOffset",
            NVML_CLOCK_MEM => b"nvmlDeviceSetMemClkVfOffset",
            _ => return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT)),
        };
        if let Ok(setter) = unsafe {
            self._lib
                .get::<unsafe extern "C" fn(*mut c_void, i32) -> c_uint>(sym)
        } {
            let ret = unsafe { setter(handle, offset_mhz) };
            if ret == NVML_SUCCESS {
                return Ok(());
            }
            if is_fatal_nvml_error(ret) {
                return Err(self.handle_fatal_nvml_error(session_guard, ret));
            }
            last_ret = ret;
        }

        Err(NvmlError::NvmlCall(last_ret))
    }

    pub(super) fn set_locked_clocks_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        min_mhz: u32,
        max_mhz: u32,
    ) -> Result<(), NvmlError> {
        let setter = unsafe {
            self._lib
                .get::<unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_uint>(
                    b"nvmlDeviceSetGpuLockedClocks",
                )
                .map_err(|_| NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED))?
        };
        let ret = unsafe { setter(handle, min_mhz, max_mhz) };
        if ret == NVML_SUCCESS {
            Ok(())
        } else if is_fatal_nvml_error(ret) {
            Err(self.handle_fatal_nvml_error(session_guard, ret))
        } else {
            Err(NvmlError::NvmlCall(ret))
        }
    }

    pub(super) fn reset_locked_clocks_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
    ) -> Result<(), NvmlError> {
        let setter = unsafe {
            self._lib
                .get::<unsafe extern "C" fn(*mut c_void) -> c_uint>(
                    b"nvmlDeviceResetGpuLockedClocks",
                )
                .map_err(|_| NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED))?
        };
        let ret = unsafe { setter(handle) };
        if ret == NVML_SUCCESS {
            Ok(())
        } else if is_fatal_nvml_error(ret) {
            Err(self.handle_fatal_nvml_error(session_guard, ret))
        } else {
            Err(NvmlError::NvmlCall(ret))
        }
    }

    pub(super) fn apply_gpu_tuning_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        req: &GpuTuningRequest,
    ) -> Result<(), NvmlError> {
        if let (Some(min_mhz), Some(max_mhz)) = (req.locked_min_mhz, req.locked_max_mhz) {
            validate_locked_clock_range(min_mhz, max_mhz)?;
        } else if req.locked_min_mhz.is_some() != req.locked_max_mhz.is_some() {
            return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT));
        }

        if let Some(offset) = req.core_offset_mhz {
            self.set_clock_offset_for_handle(
                session_guard,
                handle,
                NVML_CLOCK_GRAPHICS,
                offset,
            )?;
            // Re-acquire is avoided by returning early on multi-step calls; callers invoke
            // individual fields or sequential guarded calls. For full atomicity across
            // multiple fields, re-run via handle lookups below.
            let mut rest = req.clone();
            rest.core_offset_mhz = None;
            return self.apply_remaining_tuning_unlocked(handle, &rest);
        }

        drop(session_guard);
        self.apply_remaining_tuning_unlocked(handle, req)
    }

    fn apply_remaining_tuning_unlocked(
        &self,
        handle: *mut c_void,
        req: &GpuTuningRequest,
    ) -> Result<(), NvmlError> {
        if let Some(offset) = req.mem_offset_mhz {
            let guard = self.session_lock.read().map_err(|_| NvmlError::NoGpuFound)?;
            self.set_clock_offset_for_handle(guard, handle, NVML_CLOCK_MEM, offset)?;
        }
        if req.reset_locked_clocks == Some(true) {
            let guard = self.session_lock.read().map_err(|_| NvmlError::NoGpuFound)?;
            self.reset_locked_clocks_for_handle(guard, handle)?;
        } else if let (Some(min_mhz), Some(max_mhz)) = (req.locked_min_mhz, req.locked_max_mhz) {
            let guard = self.session_lock.read().map_err(|_| NvmlError::NoGpuFound)?;
            self.set_locked_clocks_for_handle(guard, handle, min_mhz, max_mhz)?;
        }
        if let Some(power_mw) = req.power_limit_mw {
            let guard = self.session_lock.read().map_err(|_| NvmlError::NoGpuFound)?;
            self.apply_power_limit_for_handle(guard, handle, power_mw)?;
        }
        if req.undervolt_flatten.is_some() || req.vf_offsets.is_some() {
            return Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED));
        }
        Ok(())
    }

    pub(super) fn reset_gpu_tuning_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
    ) -> Result<(), NvmlError> {
        drop(session_guard);
        let mut any_ok = false;
        let mut last_err: Option<NvmlError> = None;

        for clock_type in [NVML_CLOCK_GRAPHICS, NVML_CLOCK_MEM] {
            let guard = self.session_lock.read().map_err(|_| NvmlError::NoGpuFound)?;
            match self.set_clock_offset_for_handle(guard, handle, clock_type, 0) {
                Ok(()) => any_ok = true,
                Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)) => {}
                Err(err) => last_err = Some(err),
            }
        }

        {
            let guard = self.session_lock.read().map_err(|_| NvmlError::NoGpuFound)?;
            match self.reset_locked_clocks_for_handle(guard, handle) {
                Ok(()) => any_ok = true,
                Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)) => {}
                Err(err) => last_err = Some(err),
            }
        }

        if let Some(err) = last_err {
            return Err(err);
        }
        if any_ok {
            Ok(())
        } else {
            Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED))
        }
    }
}

