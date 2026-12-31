// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux NVIDIA NvAPI V/F curve editor, core voltage, and Blackwell/GDDR7 sensor
//! integration built on `libnvidia-api.so.1` with strict ADR-04 D3cold guards.
//!
//! NvAPI protocol sequences and register layouts are derived from LACT
//! (`https://github.com/ilya-zlobintsev/LACT`), Copyright (c) Ilya Zlobintsev,
//! licensed under the MIT License.

use std::ffi::{c_uint, c_void};
use std::sync::atomic::Ordering;
use std::sync::RwLockReadGuard;

use super::nvapi_vf_types::{
    build_curve_control, build_vf_curve, parse_gddr_temp, zero_curve_control,
    ClockClientClkVfPointsControlV1, ClockClientClkVfPointsInfoV1, ClockClientClkVfPointsStatusV3,
    NvApiExtraSensors, NvApiThermChannelInfo, NvApiThermals, NvGpuRegisterOpDataV1,
    NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_CONTROL,
    NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_INFO, NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_STATUS,
    NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_SET_CONTROL, NVAPI_GPU_REGISTER_OP,
    NVAPI_GPU_THERM_CHANNEL_GET_INFO, NVAPI_GPU_THERM_CHANNEL_GET_STATUS, NVML_DEVICE_ARCH_AMPERE,
    NVML_DEVICE_ARCH_BLACKWELL, REG_OFFSET_BLACKWELL_HOTSPOT_AGGREGATED, REG_OFFSET_GDDR_CLAMSHELL,
    REG_OFFSET_GDDR_TEMP_DATA_BASE, REG_OFFSET_GDDR_TEMP_STATUS_BASE,
};
use super::{
    compute_undervolt_flatten_offsets, GpuTuningRequest, GpuTuningState, VfCurvePoint,
    DEFAULT_CORE_OFFSET_MAX_MHZ, DEFAULT_CORE_OFFSET_MIN_MHZ,
};
use crate::nvml::{
    NvApiState, NvmlError, NvmlWrapper, NVML_ERROR_INVALID_ARGUMENT, NVML_ERROR_NOT_SUPPORTED,
    NVML_SUCCESS,
};

pub(super) struct PreparedVfWrite {
    pub handle: *mut c_void,
    pub session_epoch: u64,
    pub target_control: Box<ClockClientClkVfPointsControlV1>,
}

// SAFETY: `PreparedVfWrite` is only held briefly inside a single `apply_tuning_with_nvapi_vf`
// call on the same thread while `NvApiState` owns the live library handle.
unsafe impl Send for PreparedVfWrite {}

type VfBundle = (
    Box<ClockClientClkVfPointsInfoV1>,
    Box<ClockClientClkVfPointsStatusV3>,
    Box<ClockClientClkVfPointsControlV1>,
);

impl NvApiState {
    fn physical_gpu_query<T>(
        &self,
        handle: *mut c_void,
        data: &mut T,
        query_id: u32,
    ) -> Result<(), i32> {
        let ptr = self.query_interface_ptr(query_id).ok_or(-1)?;
        // SAFETY: `query_interface_ptr` returned a non-null NvAPI function pointer matching
        // `(NvPhysicalGpuHandle, *mut T) -> NvAPI_Status` for the requested `query_id`.
        let func: unsafe extern "C" fn(*mut c_void, *mut T) -> i32 =
            unsafe { std::mem::transmute(ptr) };
        // SAFETY: `handle` was resolved by `resolve_handle_for_bdf` while all NVIDIA GPUs
        // were verified awake, and `data` is a heap-allocated `#[repr(C)]` struct with valid version.
        let status = unsafe { func(handle, data) };
        if status == 0 {
            Ok(())
        } else {
            Err(status)
        }
    }

    fn read_vf_bundle(&self, handle: *mut c_void) -> Result<VfBundle, i32> {
        let mut info = ClockClientClkVfPointsInfoV1::boxed_default();
        self.physical_gpu_query(
            handle,
            &mut *info,
            NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_INFO,
        )?;
        let mut status = ClockClientClkVfPointsStatusV3::boxed_with_mask(info.vf_points_mask);
        self.physical_gpu_query(
            handle,
            &mut *status,
            NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_STATUS,
        )?;
        let mut control = ClockClientClkVfPointsControlV1::boxed_with_mask(info.vf_points_mask);
        self.physical_gpu_query(
            handle,
            &mut *control,
            NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_CONTROL,
        )?;
        Ok((info, status, control))
    }

    pub(super) fn read_vf_curve_for_bdf(
        &mut self,
        target_bdf: &str,
        current_bdfs: &[&str],
    ) -> Option<Vec<VfCurvePoint>> {
        self.ensure_initialized();
        let handle = self.resolve_handle_for_bdf(target_bdf, current_bdfs)?;
        let (info, status, control) = self.read_vf_bundle(handle).ok()?;
        let curve = build_vf_curve(&info, &status, &control);
        (!curve.is_empty()).then_some(curve)
    }

    pub(super) fn prepare_vf_control_for_bdf(
        &mut self,
        target_bdf: &str,
        current_bdfs: &[&str],
        req: &GpuTuningRequest,
        core_bounds: (i32, i32),
    ) -> Result<PreparedVfWrite, NvmlError> {
        self.ensure_initialized();
        let handle = self
            .resolve_handle_for_bdf(target_bdf, current_bdfs)
            .ok_or(NvmlError::Unsupported(
                "NvAPI GPU handle unavailable for V/F curve tuning",
            ))?;
        let (info, status, control) = self.read_vf_bundle(handle).map_err(|code| {
            tracing::debug!(
                nvapi_status = format_args!("{code:#x}"),
                "NvAPI V/F read failed"
            );
            NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)
        })?;
        let live_curve = build_vf_curve(&info, &status, &control);
        if live_curve.is_empty() {
            return Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED));
        }
        let updates = if let Some(uv) = req.undervolt_flatten {
            let computed = compute_undervolt_flatten_offsets(&live_curve, uv);
            if computed.is_empty() {
                return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT));
            }
            computed
        } else if let Some(ref explicit) = req.vf_offsets {
            explicit.clone()
        } else {
            return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT));
        };
        let target_control = build_curve_control(&updates, &info, &status, control, core_bounds)?;
        Ok(PreparedVfWrite {
            handle,
            session_epoch: self.session_epoch,
            target_control,
        })
    }

    pub(super) fn commit_prepared_vf_if_current(
        &self,
        target_bdf: &str,
        prepared: &mut PreparedVfWrite,
    ) -> Result<(), NvmlError> {
        if self.session_epoch != prepared.session_epoch {
            tracing::warn!(
                expected_epoch = prepared.session_epoch,
                current_epoch = self.session_epoch,
                bdf = target_bdf,
                "Aborting NvAPI V/F commit: session epoch changed since prepare"
            );
            return Err(NvmlError::GpuSuspended);
        }
        self.commit_vf_control(prepared.handle, &mut prepared.target_control)
    }

    pub(super) fn commit_vf_control(
        &self,
        handle: *mut c_void,
        control: &mut ClockClientClkVfPointsControlV1,
    ) -> Result<(), NvmlError> {
        self.physical_gpu_query(
            handle,
            control,
            NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_SET_CONTROL,
        )
        .map_err(|code| {
            tracing::warn!(
                nvapi_status = format_args!("{code:#x}"),
                "NvAPI ClkVfPointsSetControl failed"
            );
            NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)
        })
    }

    pub(super) fn reset_vf_curve_for_bdf(
        &mut self,
        target_bdf: &str,
        current_bdfs: &[&str],
    ) -> Result<bool, NvmlError> {
        self.ensure_initialized();
        let Some(handle) = self.resolve_handle_for_bdf(target_bdf, current_bdfs) else {
            return Ok(false);
        };
        let mut info = ClockClientClkVfPointsInfoV1::boxed_default();
        if self
            .physical_gpu_query(
                handle,
                &mut *info,
                NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_INFO,
            )
            .is_err()
        {
            return Ok(false);
        }
        let mut control = ClockClientClkVfPointsControlV1::boxed_with_mask(info.vf_points_mask);
        if self
            .physical_gpu_query(
                handle,
                &mut *control,
                NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_CONTROL,
            )
            .is_err()
        {
            return Ok(false);
        }
        let mut zeroed = zero_curve_control(&info, control);
        self.commit_vf_control(handle, &mut zeroed)?;
        Ok(true)
    }

    fn read_u32_register(&self, handle: *mut c_void, offset: u32) -> Option<u64> {
        let mut params = NvGpuRegisterOpDataV1::boxed_read(offset);
        self.physical_gpu_query(handle, &mut *params, NVAPI_GPU_REGISTER_OP)
            .ok()?;
        Some(params.op[0].value)
    }

    fn read_gddr_vram_max_temp_c(&self, handle: *mut c_void) -> Option<u32> {
        let is_clamshell = self
            .read_u32_register(handle, REG_OFFSET_GDDR_CLAMSHELL)
            .is_some_and(|v| (v >> 22) & 1 == 1);
        let mut max_temp: Option<u32> = None;

        for partition in 0..=8u32 {
            let data_offset = REG_OFFSET_GDDR_TEMP_DATA_BASE + partition * 0x4000;
            let status_offset = REG_OFFSET_GDDR_TEMP_STATUS_BASE + partition * 0x4000;
            let Some(status) = self.read_u32_register(handle, status_offset) else {
                continue;
            };
            if status & 0xFFFF_0000 == 0xBADF_0000 {
                continue;
            }
            for slot_pair in [[(0x0u32, 24u32), (0x8, 26)], [(0x4, 25), (0xC, 27)]] {
                for (slot, status_bit) in slot_pair {
                    if (status >> status_bit) & 1 != 1 {
                        continue;
                    }
                    let Some(data) = self.read_u32_register(handle, data_offset + slot) else {
                        continue;
                    };
                    if data == 0 || data == u64::from(u32::MAX) || data & 0xFFFF_0000 == 0xBADF_0000
                    {
                        continue;
                    }
                    let pc0 = (data >> 16) & 0xFF;
                    if pc0 != 0 && pc0 != u64::from(u8::MAX) {
                        if let Some(t) = parse_gddr_temp(pc0) {
                            max_temp = Some(max_temp.map_or(t, |cur| cur.max(t)));
                        }
                    }
                    if is_clamshell {
                        let pc1 = (data >> 24) & 0xFF;
                        if pc1 != 0 && pc1 != u64::from(u8::MAX) {
                            if let Some(t) = parse_gddr_temp(pc1) {
                                max_temp = Some(max_temp.map_or(t, |cur| cur.max(t)));
                            }
                        }
                    }
                    break;
                }
            }
        }
        max_temp
    }

    pub(super) fn read_extra_sensors_for_bdf(
        &mut self,
        target_bdf: &str,
        current_bdfs: &[&str],
        arch: Option<u32>,
    ) -> NvApiExtraSensors {
        self.ensure_initialized();
        let Some(handle) = self.resolve_handle_for_bdf(target_bdf, current_bdfs) else {
            return NvApiExtraSensors::default();
        };
        let core_voltage_mv = self.read_voltage_mv_with_handle(handle);

        let mut hotspot_temp_c = None;
        let mut vram_temp_c = None;

        if arch.is_some_and(|a| a >= NVML_DEVICE_ARCH_BLACKWELL) {
            if let Some(raw) =
                self.read_u32_register(handle, REG_OFFSET_BLACKWELL_HOTSPOT_AGGREGATED)
            {
                let c = (raw & 0xFFFF) / 256;
                if (1..=125).contains(&c) {
                    hotspot_temp_c = u32::try_from(c).ok();
                }
            }
        }

        let mut therm_info = NvApiThermChannelInfo::boxed_default();
        if self
            .physical_gpu_query(handle, &mut *therm_info, NVAPI_GPU_THERM_CHANNEL_GET_INFO)
            .is_ok()
        {
            let mut thermals = NvApiThermals::boxed_with_mask(therm_info.mask);
            if self
                .physical_gpu_query(handle, &mut *thermals, NVAPI_GPU_THERM_CHANNEL_GET_STATUS)
                .is_ok()
            {
                if hotspot_temp_c.is_none() {
                    hotspot_temp_c = therm_info
                        .hotspot_channel()
                        .and_then(|ch| thermals.get_temp_c(ch));
                }
                vram_temp_c = therm_info
                    .vram_channel()
                    .and_then(|ch| thermals.get_temp_c(ch));
            }
        }

        if vram_temp_c.is_none() && arch.is_some_and(|a| a >= NVML_DEVICE_ARCH_AMPERE) {
            vram_temp_c = self.read_gddr_vram_max_temp_c(handle);
        }

        NvApiExtraSensors {
            core_voltage_mv,
            hotspot_temp_c,
            vram_temp_c,
        }
    }
}

impl NvmlWrapper {
    /// Executes `f` against `NvApiState` ONLY when `target_bdf` is present and ALL
    /// NVIDIA GPUs are confirmed awake in D0 (strict ADR-04 D3cold guard).
    pub(crate) fn with_awake_nvapi_for_bdf<T>(
        &self,
        target_bdf: &str,
        f: impl FnOnce(&mut NvApiState, &str, &[&str]) -> T,
    ) -> Option<T> {
        if !self.nvapi_available.load(Ordering::Acquire) {
            return None;
        }
        let result = if let Some(probe_res) = self.power_guard.probe_windows_gpus() {
            match probe_res {
                Ok(entries)
                    if !entries.is_empty()
                        && entries
                            .iter()
                            .any(|e| e.bdf.eq_ignore_ascii_case(target_bdf))
                        && entries.iter().all(|e| e.status.is_awake()) =>
                {
                    let current_bdfs: Vec<&str> = entries.iter().map(|e| e.bdf.as_str()).collect();
                    let mut nvapi = self.nvapi.lock().unwrap_or_else(|e| e.into_inner());
                    let out = f(&mut nvapi, target_bdf, &current_bdfs);
                    if nvapi.is_permanently_unavailable() {
                        self.nvapi_available.store(false, Ordering::Release);
                    }
                    Some(out)
                }
                _ => None,
            }
        } else {
            let current_devices = self.power_guard.find_nvidia_devices().unwrap_or_default();
            let all_nvidia_active = !current_devices.is_empty()
                && current_devices.iter().any(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|b| b.eq_ignore_ascii_case(target_bdf))
                })
                && current_devices
                    .iter()
                    .all(|p| self.power_guard.get_runtime_status(p).is_awake());
            if all_nvidia_active {
                let current_bdfs: Vec<&str> = current_devices
                    .iter()
                    .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
                    .collect();
                let mut nvapi = self.nvapi.lock().unwrap_or_else(|e| e.into_inner());
                let out = f(&mut nvapi, target_bdf, &current_bdfs);
                if nvapi.is_permanently_unavailable() {
                    self.nvapi_available.store(false, Ordering::Release);
                }
                Some(out)
            } else {
                None
            }
        };
        result
    }

    pub(crate) fn read_device_arch_raw(
        &self,
        _session_guard: &RwLockReadGuard<'_, ()>,
        handle: *mut c_void,
    ) -> Option<u32> {
        // SAFETY: `nvmlDeviceGetArchitecture` is resolved from the live NVML library
        // held by `self._lib` while `session_guard` pins the initialized NVML session.
        let func = unsafe {
            self._lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint>(
                    b"nvmlDeviceGetArchitecture",
                )
                .ok()?
        };
        let mut arch: c_uint = 0;
        // SAFETY: `handle` is pinned by `session_guard` for a D0 device.
        let ret = unsafe { func(handle, &mut arch) };
        (ret == NVML_SUCCESS).then_some(arch)
    }

    pub(crate) fn read_nvapi_sensors_for_bdf(
        &self,
        target_bdf: &str,
        arch: Option<u32>,
    ) -> NvApiExtraSensors {
        self.with_awake_nvapi_for_bdf(target_bdf, |nvapi, bdf, bdfs| {
            nvapi.read_extra_sensors_for_bdf(bdf, bdfs, arch)
        })
        .unwrap_or_default()
    }

    pub(super) fn enrich_tuning_state_with_nvapi(
        &self,
        target_bdf: &str,
        arch: Option<u32>,
        state: &mut GpuTuningState,
    ) {
        if let Some((sensors, vf_curve)) =
            self.with_awake_nvapi_for_bdf(target_bdf, |nvapi, bdf, bdfs| {
                let sensors = nvapi.read_extra_sensors_for_bdf(bdf, bdfs, arch);
                let curve = nvapi.read_vf_curve_for_bdf(bdf, bdfs).unwrap_or_default();
                (sensors, curve)
            })
        {
            state.core_voltage_mv = sensors.core_voltage_mv;
            state.hotspot_temp_c = sensors.hotspot_temp_c;
            state.vram_temp_c = sensors.vram_temp_c;
            state.vf_curve_supported = !vf_curve.is_empty();
            state.vf_curve = vf_curve;
            if state.vf_curve_supported {
                state.supported = true;
            }
        }
    }

    pub(super) fn prepare_vf_if_requested(
        &self,
        target_bdf: &str,
        req: &GpuTuningRequest,
        core_bounds: Option<(i32, i32)>,
    ) -> Result<Option<PreparedVfWrite>, NvmlError> {
        if req.undervolt_flatten.is_none() && req.vf_offsets.is_none() {
            return Ok(None);
        }
        let bounds =
            core_bounds.unwrap_or((DEFAULT_CORE_OFFSET_MIN_MHZ, DEFAULT_CORE_OFFSET_MAX_MHZ));
        match self.with_awake_nvapi_for_bdf(target_bdf, |nvapi, bdf, bdfs| {
            nvapi.prepare_vf_control_for_bdf(bdf, bdfs, req, bounds)
        }) {
            Some(Ok(prepared)) => Ok(Some(prepared)),
            Some(Err(err)) => Err(err),
            None => Err(NvmlError::Unsupported(
                "NvAPI unavailable or GPU suspended for V/F curve tuning",
            )),
        }
    }

    pub(super) fn commit_prepared_vf(
        &self,
        target_bdf: &str,
        mut prepared: PreparedVfWrite,
    ) -> Result<(), NvmlError> {
        match self.with_awake_nvapi_for_bdf(target_bdf, |nvapi, bdf, _bdfs| {
            nvapi.commit_prepared_vf_if_current(bdf, &mut prepared)
        }) {
            Some(res) => res,
            None => Err(NvmlError::GpuSuspended),
        }
    }

    pub(super) fn reset_vf_curve_by_bdf(&self, target_bdf: &str) -> Result<bool, NvmlError> {
        match self.with_awake_nvapi_for_bdf(target_bdf, |nvapi, bdf, bdfs| {
            nvapi.reset_vf_curve_for_bdf(bdf, bdfs)
        }) {
            Some(res) => res,
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_prepared_vf_aborts_on_stale_session_epoch_without_ffi() {
        let mut nvapi = NvApiState::new_for_test();
        let initial_epoch = nvapi.session_epoch;
        let mut prepared = PreparedVfWrite {
            handle: std::ptr::null_mut(),
            session_epoch: initial_epoch,
            target_control: ClockClientClkVfPointsControlV1::boxed_with_mask([0; 8]),
        };

        nvapi.reset_session_for_test();
        assert_ne!(nvapi.session_epoch, initial_epoch);

        let res = nvapi.commit_prepared_vf_if_current("0000:01:00.0", &mut prepared);
        assert!(matches!(res, Err(NvmlError::GpuSuspended)));
    }
}
