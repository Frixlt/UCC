// SPDX-License-Identifier: GPL-3.0-or-later
//! NvAPI QueryInterface IDs, `#[repr(C)]` layouts, and pure V/F curve / sensor helpers
//! for Linux NVIDIA GPUs via `libnvidia-api.so.1`.
//!
//! NvAPI QueryInterface IDs, struct layouts, and register offsets are derived from
//! LACT (`https://github.com/ilya-zlobintsev/LACT`), Copyright (c) Ilya Zlobintsev,
//! licensed under the MIT License.

use super::{VfCurvePoint, VfOffsetUpdate};
use crate::nvml::{NvmlError, NVML_ERROR_INVALID_ARGUMENT};

pub(super) const NVAPI_GPU_THERM_CHANNEL_GET_INFO: u32 = 0x0bc8_163d;
pub(super) const NVAPI_GPU_THERM_CHANNEL_GET_STATUS: u32 = 0x65fe_3aad;
pub(super) const NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_STATUS: u32 = 0x2153_7ad4;
pub(super) const NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_INFO: u32 = 0x507b_4b59;
pub(super) const NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_SET_CONTROL: u32 = 0x0733_e009;
pub(super) const NVAPI_GPU_CLOCK_CLIENT_CLK_VF_POINTS_GET_CONTROL: u32 = 0x23f1_b133;
pub(super) const NVAPI_GPU_REGISTER_OP: u32 = 0x2eb3_c140;

pub(super) const REG_OFFSET_BLACKWELL_HOTSPOT_AGGREGATED: u32 = 0x00ad_0aa0;
pub(super) const REG_OFFSET_GDDR_TEMP_DATA_BASE: u32 = 0x0090_24c0;
pub(super) const REG_OFFSET_GDDR_TEMP_STATUS_BASE: u32 = 0x0090_24d0;
pub(super) const REG_OFFSET_GDDR_CLAMSHELL: u32 = 0x0090_0200;

pub(super) const CLOCK_CLIENT_CLK_VF_POINT_TYPE_PROG: u32 = 0;
pub(super) const NVML_DEVICE_ARCH_AMPERE: u32 = 7;
pub(super) const NVML_DEVICE_ARCH_BLACKWELL: u32 = 10;

pub(super) const REG_OP_FLAG_READ: u16 = 1;
pub(super) const REG_OP_FLAG_32BIT: u16 = 4;
pub(super) const REG_OP_FLAG_TYPE_GLOBAL: u16 = 16;

const THERM_CHANNEL_TYPE_HOTSPOT: usize = 1;
const THERM_CHANNEL_TYPE_MEMORY: usize = 3;
const MAX_VF_POINTS: usize = 255;

/// Optional sensors retrieved from `libnvidia-api.so.1` while all NVIDIA GPUs are awake (D0).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NvApiExtraSensors {
    pub core_voltage_mv: Option<u32>,
    pub hotspot_temp_c: Option<u32>,
    pub vram_temp_c: Option<u32>,
}

#[allow(clippy::cast_possible_truncation)]
pub(super) const fn make_nvapi_version<T>(version: usize) -> u32 {
    (std::mem::size_of::<T>() | (version << 16)) as u32
}

/// Allocates a zeroed `T` directly on the heap and initializes its `version` header,
/// avoiding multi-kilobyte stack frames for NvAPI array structs.
fn boxed_zeroed<T>() -> Box<T> {
    let layout = std::alloc::Layout::new::<T>();
    if layout.size() == 0 {
        // SAFETY: `T` is zero-sized and all callers only use non-ZST `#[repr(C)]` structs.
        return unsafe { Box::from_raw(std::ptr::NonNull::<T>::dangling().as_ptr()) };
    }
    // SAFETY: `layout.size() > 0`, and all NvAPI `#[repr(C)]` structs in this module
    // consist exclusively of integer fields, byte padding arrays, and C unions of integers
    // for which all-zero bytes are a valid bit pattern.
    let ptr = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<T>();
    if ptr.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    // SAFETY: `ptr` was allocated with `layout` via the global allocator and initialized to 0.
    unsafe { Box::from_raw(ptr) }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub(super) struct ClockClientClkVfPointTupleV1 {
    pub freq_khz: u32,
    pub voltage_uv: u32,
    pub rsvd: [u8; 32],
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(super) struct ClockClientClkVfPointStatusV3 {
    pub type_: u32,
    pub freq_khz: u32,
    pub voltage_uv: u32,
    pub vf_tuple_base: ClockClientClkVfPointTupleV1,
    pub vf_tuple_offset: ClockClientClkVfPointTupleV1,
    pub rsvd: [u8; 256],
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(super) struct ClockClientClkVfPointsStatusV3 {
    pub version: u32,
    pub vf_points_mask: [u32; 8],
    pub b_vf_tuple_base_supported: u8,
    pub rsvd: [u8; 64],
    pub vf_points: [ClockClientClkVfPointStatusV3; MAX_VF_POINTS],
}

impl ClockClientClkVfPointsStatusV3 {
    pub(super) fn boxed_with_mask(vf_points_mask: [u32; 8]) -> Box<Self> {
        let mut s: Box<Self> = boxed_zeroed();
        s.version = make_nvapi_version::<Self>(3);
        s.vf_points_mask = vf_points_mask;
        s
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub(super) struct ClockClientClkVfPointInfoV1 {
    pub type_: u32,
    pub b_voltage_based: u8,
    pub rsvd: [u8; 16],
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(super) struct ClockClientClkVfPointsInfoV1 {
    pub version: u32,
    pub vf_points_mask: [u32; 8],
    pub rsvd: [u8; 32],
    pub vf_points: [ClockClientClkVfPointInfoV1; MAX_VF_POINTS],
}

impl ClockClientClkVfPointsInfoV1 {
    pub(super) fn boxed_default() -> Box<Self> {
        let mut s: Box<Self> = boxed_zeroed();
        s.version = make_nvapi_version::<Self>(1);
        s
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(super) struct ClockClientClkVfPointControlProgV1 {
    pub freq_offset_khz: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(super) union ClockClientClkVfPointControlDataV1 {
    pub prog: ClockClientClkVfPointControlProgV1,
    pub rsvd: [u8; 16],
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(super) struct ClockClientClkVfPointControlV1 {
    pub type_: u32,
    pub rsvd: [u8; 16],
    pub data: ClockClientClkVfPointControlDataV1,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(super) struct ClockClientClkVfPointsControlV1 {
    pub version: u32,
    pub vf_points_mask: [u32; 8],
    pub rsvd: [u8; 32],
    pub vf_points: [ClockClientClkVfPointControlV1; MAX_VF_POINTS],
}

impl ClockClientClkVfPointsControlV1 {
    pub(super) fn boxed_with_mask(vf_points_mask: [u32; 8]) -> Box<Self> {
        let mut s: Box<Self> = boxed_zeroed();
        s.version = make_nvapi_version::<Self>(1);
        s.vf_points_mask = vf_points_mask;
        s
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(super) struct NvApiThermChannel {
    pub class: u32,
    pub channel_type: u32,
    pub rel_loc: u32,
    pub target_gpu: u32,
    pub scaling: i32,
    pub offset_sw: i32,
    pub min_temp: i32,
    pub max_temp: i32,
    pub is_temp_sim_supported: u8,
    pub flags: u8,
    pub offset_hw: i32,
    pub rsvd: [u8; 28],
    pub data: [u8; 16],
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(super) struct NvApiThermChannelInfo {
    pub version: u32,
    pub mask: i32,
    pub rsvd: [u8; 32],
    pub channels: [NvApiThermChannel; 32],
    pub primary_channel_idx: [u8; 5],
}

impl NvApiThermChannelInfo {
    pub(super) fn boxed_default() -> Box<Self> {
        let mut s: Box<Self> = boxed_zeroed();
        s.version = make_nvapi_version::<Self>(2);
        s.primary_channel_idx = [u8::MAX; 5];
        s
    }

    pub(super) fn hotspot_channel(&self) -> Option<usize> {
        self.primary_channel(THERM_CHANNEL_TYPE_HOTSPOT)
    }

    pub(super) fn vram_channel(&self) -> Option<usize> {
        self.primary_channel(THERM_CHANNEL_TYPE_MEMORY)
    }

    fn primary_channel(&self, channel_type: usize) -> Option<usize> {
        let channel = usize::from(*self.primary_channel_idx.get(channel_type)?);
        (channel < 32 && (self.mask & (1i32 << channel)) != 0).then_some(channel)
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(super) struct NvApiThermals {
    pub version: u32,
    pub mask: i32,
    pub rsvd: [u8; 32],
    pub temps: [i32; 32],
}

impl NvApiThermals {
    pub(super) fn boxed_with_mask(mask: i32) -> Box<Self> {
        let mut s: Box<Self> = boxed_zeroed();
        s.version = make_nvapi_version::<Self>(2);
        s.mask = mask;
        s
    }

    pub(super) fn get_temp_c(&self, channel: usize) -> Option<u32> {
        let raw = *self.temps.get(channel)?;
        let c = raw / 256;
        (1..=125)
            .contains(&c)
            .then(|| u32::try_from(c).ok())
            .flatten()
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(super) struct NvGpuRegisterOp {
    pub flags: u16,
    pub status: u16,
    pub offset: u32,
    pub write_mask: u64,
    pub value: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub(super) struct NvGpuRegisterOpDataV1 {
    pub version: u32,
    pub op_count: u32,
    pub op: [NvGpuRegisterOp; 256],
}

impl NvGpuRegisterOpDataV1 {
    pub(super) fn boxed_read(offset: u32) -> Box<Self> {
        let mut s: Box<Self> = boxed_zeroed();
        s.version = make_nvapi_version::<Self>(1);
        s.op_count = 1;
        s.op[0].offset = offset;
        s.op[0].flags = REG_OP_FLAG_READ | REG_OP_FLAG_32BIT | REG_OP_FLAG_TYPE_GLOBAL;
        s
    }
}

pub(super) fn point_count_from_mask(mask: [u32; 8]) -> usize {
    mask.iter()
        .map(|w| w.count_ones() as usize)
        .sum::<usize>()
        .min(MAX_VF_POINTS)
}

pub(super) fn vf_curve_point_is_editable(point: ClockClientClkVfPointInfoV1) -> bool {
    point.b_voltage_based == 1 && point.type_ == CLOCK_CLIENT_CLK_VF_POINT_TYPE_PROG
}

pub(super) fn vf_curve_point_base_freq_khz(
    status: &ClockClientClkVfPointsStatusV3,
    control: &ClockClientClkVfPointsControlV1,
    i: usize,
) -> i32 {
    if status.b_vf_tuple_base_supported == 0 {
        // SAFETY: `prog` is the active union arm for programmable V/F points verified
        // by `vf_curve_point_is_editable`, and both arms are plain integer bytes.
        let offset_khz = unsafe { control.vf_points[i].data.prog.freq_offset_khz };
        let freq_i32 = i32::try_from(status.vf_points[i].freq_khz).unwrap_or(i32::MAX);
        freq_i32.saturating_sub(offset_khz)
    } else {
        i32::try_from(status.vf_points[i].vf_tuple_base.freq_khz).unwrap_or(i32::MAX)
    }
}

pub(super) fn build_vf_curve(
    info: &ClockClientClkVfPointsInfoV1,
    status: &ClockClientClkVfPointsStatusV3,
    control: &ClockClientClkVfPointsControlV1,
) -> Vec<VfCurvePoint> {
    let point_count = point_count_from_mask(info.vf_points_mask);
    let mut curve = Vec::with_capacity(point_count);

    for i in 0..point_count {
        if !vf_curve_point_is_editable(info.vf_points[i]) {
            continue;
        }
        let Ok(index) = u8::try_from(i) else {
            break;
        };
        let point = status.vf_points[i];
        // SAFETY: `prog` is valid for editable programmable V/F points.
        let offset_khz = unsafe { control.vf_points[i].data.prog.freq_offset_khz };
        let base_freq_khz = vf_curve_point_base_freq_khz(status, control, i);
        let base_voltage_uv = if status.b_vf_tuple_base_supported == 0 {
            point.voltage_uv
        } else {
            point.vf_tuple_base.voltage_uv
        };
        let freq_mhz = u32::try_from(base_freq_khz.max(0)).unwrap_or(0) / 1000;
        let voltage_mv = base_voltage_uv / 1000;
        if freq_mhz == 0 || voltage_mv == 0 {
            continue;
        }
        curve.push(VfCurvePoint {
            index,
            freq_mhz,
            voltage_mv,
            offset_mhz: offset_khz / 1000,
        });
    }
    curve
}

pub(super) fn build_curve_control(
    updates: &[VfOffsetUpdate],
    info: &ClockClientClkVfPointsInfoV1,
    status: &ClockClientClkVfPointsStatusV3,
    mut control: Box<ClockClientClkVfPointsControlV1>,
    (min_offset_mhz, max_offset_mhz): (i32, i32),
) -> Result<Box<ClockClientClkVfPointsControlV1>, NvmlError> {
    if updates.is_empty() || min_offset_mhz > max_offset_mhz {
        return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT));
    }
    let point_count = point_count_from_mask(info.vf_points_mask);

    for update in updates {
        let i = usize::from(update.index);
        if i >= point_count || !vf_curve_point_is_editable(info.vf_points[i]) {
            return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT));
        }
        let base_freq_mhz = vf_curve_point_base_freq_khz(status, &control, i) / 1000;
        let point_min_offset_mhz = min_offset_mhz.min(base_freq_mhz.saturating_neg());
        if !(point_min_offset_mhz..=max_offset_mhz).contains(&update.offset_mhz) {
            return Err(NvmlError::NvmlCall(NVML_ERROR_INVALID_ARGUMENT));
        }
        let clamped_mhz = update.offset_mhz.max(1i32.saturating_sub(base_freq_mhz));
        control.vf_points[i].data.prog.freq_offset_khz = clamped_mhz.saturating_mul(1000);
    }
    Ok(control)
}

pub(super) fn zero_curve_control(
    info: &ClockClientClkVfPointsInfoV1,
    mut control: Box<ClockClientClkVfPointsControlV1>,
) -> Box<ClockClientClkVfPointsControlV1> {
    let point_count = point_count_from_mask(info.vf_points_mask);
    for i in 0..point_count {
        if vf_curve_point_is_editable(info.vf_points[i]) {
            control.vf_points[i].data.prog.freq_offset_khz = 0;
        }
    }
    control
}

pub(super) fn parse_gddr_temp(raw: u64) -> Option<u32> {
    let clamped = raw.min(0x50);
    let temp = (2 * clamped).checked_sub(40)?;
    let c = u32::try_from(temp).ok()?;
    (1..=125).contains(&c).then_some(c)
}
