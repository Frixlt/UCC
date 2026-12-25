// SPDX-License-Identifier: GPL-3.0-or-later
//! NVIDIA NVML safe dynamic wrapper and runtime power management guard.
//!
//! Avoids static build-time dependencies on the proprietary CUDA/NVML SDK.
//! Enforces a runtime PM check (`runtime_status` == "active") to ensure the discrete GPU
//! is never inadvertently woken from D3cold sleep by background telemetry queries.

use libloading::Library;
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_uint, c_ulonglong, c_void, CStr, CString};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};
use std::time::Instant;
use thiserror::Error;

pub const NVML_SUCCESS: c_uint = 0;
pub const NVML_ERROR_UNINITIALIZED: c_uint = 1;
pub const NVML_ERROR_INVALID_ARGUMENT: c_uint = 2;
pub const NVML_ERROR_NOT_SUPPORTED: c_uint = 3;
pub const NVML_ERROR_GPU_IS_LOST: c_uint = 15;
pub const NVML_ERROR_RESET_REQUIRED: c_uint = 16;
pub const NVML_ERROR_UNKNOWN: c_uint = 999;
/// Detaches all GPUs on real NVIDIA drivers (`count = 0`, `byPciBusId = NVML_ERROR_NOT_FOUND`);
/// retained for constant parity and never used for GPU telemetry/control.
pub const NVML_INIT_FLAG_NO_ATTACH: c_uint = 2;
pub const NVML_TEMPERATURE_GPU: c_uint = 0;

pub(crate) fn is_fatal_nvml_error(code: c_uint) -> bool {
    matches!(
        code,
        NVML_ERROR_UNINITIALIZED | NVML_ERROR_GPU_IS_LOST | NVML_ERROR_RESET_REQUIRED
    )
}
pub const NVML_CLOCK_GRAPHICS: c_uint = 0;
pub const NVML_CLOCK_MEM: c_uint = 2;
pub const NVML_PSTATE_UNKNOWN: c_uint = 32;

const NVML_CLOCKS_THROTTLE_REASON_GPU_IDLE: u64 = 0x0000_0000_0000_0001;
const NVML_CLOCKS_THROTTLE_REASON_APPLICATIONS_CLOCKS_SETTING: u64 = 0x0000_0000_0000_0002;
const NVML_CLOCKS_THROTTLE_REASON_SW_POWER_CAP: u64 = 0x0000_0000_0000_0004;
const NVML_CLOCKS_THROTTLE_REASON_HW_SLOWDOWN: u64 = 0x0000_0000_0000_0008;
const NVML_CLOCKS_THROTTLE_REASON_SYNC_BOOST: u64 = 0x0000_0000_0000_0010;
const NVML_CLOCKS_THROTTLE_REASON_SW_THERMAL_SLOWDOWN: u64 = 0x0000_0000_0000_0020;
const NVML_CLOCKS_THROTTLE_REASON_HW_THERMAL_SLOWDOWN: u64 = 0x0000_0000_0000_0040;
const NVML_CLOCKS_THROTTLE_REASON_HW_POWER_BRAKE_SLOWDOWN: u64 = 0x0000_0000_0000_0080;
const NVML_CLOCKS_THROTTLE_REASON_DISPLAY_CLOCK_SETTING: u64 = 0x0000_0000_0000_0100;

const NVAPI_INITIALIZE_ID: u32 = 0x0150_E828;
const NVAPI_UNLOAD_ID: u32 = 0xD22B_DD7E;
const NVAPI_ENUM_PHYSICAL_GPUS_ID: u32 = 0xE5AC_921F;
const NVAPI_VOLTAGE_ID: u32 = 0x465F_9BCF;
const NVAPI_GPU_GET_BUS_ID: u32 = 0x1BE0_B8E5;
const NVAPI_GPU_GET_BUS_SLOT_ID: u32 = 0x2A0A_350F;
pub(crate) const NVAPI_GPU_GET_VF_POINTS_STATUS: u32 = 0x2153_7AD4;
pub(crate) const NVAPI_GPU_GET_CLOCK_BOOST_TABLE: u32 = 0x23F1_B133;
pub(crate) const NVAPI_GPU_SET_CLOCK_BOOST_TABLE: u32 = 0x0733_E009;

pub const NVIDIA_PCI_VENDOR_ID: &str = "0x10de";

#[derive(Debug, Error)]
pub enum NvmlError {
    #[error("Failed to load libnvidia-ml.so: {0}")]
    LibraryLoad(#[from] libloading::Error),
    #[error("NVML returned error code {0}")]
    NvmlCall(c_uint),
    #[error("GPU is suspended in D3cold; queries are guarded to save power")]
    GpuSuspended,
    #[error("No NVIDIA GPU found")]
    NoGpuFound,
    #[error("IO error reading sysfs: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid UTF-8 in GPU string: {0}")]
    Utf8(#[from] std::str::Utf8Error),
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NvmlUtilization {
    pub gpu: c_uint,
    pub memory: c_uint,
}

const _: () = assert!(std::mem::size_of::<NvmlUtilization>() == 8);
const _: () = assert!(std::mem::align_of::<NvmlUtilization>() == 4);

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NvmlMemory {
    pub total: c_ulonglong,
    pub free: c_ulonglong,
    pub used: c_ulonglong,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct NvmlMemoryV2 {
    version: c_uint,
    total: c_ulonglong,
    reserved: c_ulonglong,
    free: c_ulonglong,
    used: c_ulonglong,
}

const NVML_MEMORY_V2: c_uint = (std::mem::size_of::<NvmlMemoryV2>() as c_uint) | (2u32 << 24);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuRuntimeStatus {
    Active,
    Suspended,
    Unsupported,
    Unknown,
}

impl GpuRuntimeStatus {
    /// Returns true when the device is awake in D0 (active, or runtime PM unsupported so always on).
    pub const fn is_awake(self) -> bool {
        matches!(self, Self::Active | Self::Unsupported)
    }
}

fn is_valid_bdf_component(bdf: &str) -> bool {
    if bdf.is_empty() || bdf.contains('/') || bdf.contains('\\') || bdf.contains('\0') {
        return false;
    }
    let mut components = Path::new(bdf).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

/// Windows `DEVICE_POWER_STATE` values from `CM_POWER_DATA.PD_MostRecentPowerState`
/// (`DEVPKEY_Device_PowerData`, `CfgMgr32`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsDevicePowerState {
    Unspecified,
    D0,
    D1,
    D2,
    D3,
    Maximum,
}

impl WindowsDevicePowerState {
    /// Decodes a raw `DEVICE_POWER_STATE` `u32` value (fail-closed to `Unspecified` on unknown).
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            1 => Self::D0,
            2 => Self::D1,
            3 => Self::D2,
            4 => Self::D3,
            5 => Self::Maximum,
            _ => Self::Unspecified,
        }
    }

    /// Maps Windows `DEVICE_POWER_STATE` to [`GpuRuntimeStatus`] strictly fail-closed:
    /// ONLY `D0` maps to [`GpuRuntimeStatus::Active`]; `D1`/`D2`/`D3` map to
    /// [`GpuRuntimeStatus::Suspended`]; `Unspecified`/`Maximum` map to
    /// [`GpuRuntimeStatus::Unknown`] (not awake).
    pub const fn to_gpu_runtime_status(self) -> GpuRuntimeStatus {
        match self {
            Self::D0 => GpuRuntimeStatus::Active,
            Self::D1 | Self::D2 | Self::D3 => GpuRuntimeStatus::Suspended,
            Self::Unspecified | Self::Maximum => GpuRuntimeStatus::Unknown,
        }
    }
}

/// Parses a raw Windows `CM_POWER_DATA` binary blob returned by `DEVPKEY_Device_PowerData`
/// (`DEVPROP_TYPE_BINARY`).
///
/// Layout (first two `ULONG` fields of `CM_POWER_DATA`):
/// - offset `0..4`: `PD_Size` (`u32`, little-endian; must be `>= 8` and `<= buf.len()`)
/// - offset `4..8`: `PD_MostRecentPowerState` (`u32`, little-endian `DEVICE_POWER_STATE`)
///
/// Fails closed to [`GpuRuntimeStatus::Unknown`] on truncated or malformed buffers so a
/// sleeping dGPU in D3cold is never woken.
pub fn parse_cm_power_data(buf: &[u8]) -> GpuRuntimeStatus {
    if buf.len() < 8 {
        return GpuRuntimeStatus::Unknown;
    }
    let pd_size = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if pd_size < 8 || pd_size > buf.len() {
        return GpuRuntimeStatus::Unknown;
    }
    let most_recent = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    WindowsDevicePowerState::from_raw(most_recent).to_gpu_runtime_status()
}

/// Probed Windows NVIDIA PCI display device and its D-state runtime status (`ADR-04`, F-15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsGpuPowerEntry {
    /// PCI Bus:Device.Function identifier (e.g. `"0000:01:00.0"`).
    pub bdf: String,
    /// Power state derived from `CfgMgr32` `DEVPKEY_Device_PowerData`.
    pub status: GpuRuntimeStatus,
}

/// Platform-independent seam for probing Windows NVIDIA GPU D-states without waking D3cold
/// devices (`ADR-04`, F-15).
///
/// On Windows, [`CfgMgr32PowerProbe`] queries `CfgMgr32` (`DEVPKEY_Device_PowerData`).
/// On all platforms (including Linux), unit and regression tests can inject a mock probe via
/// [`NvidiaPowerGuard::with_windows_probe`] to verify fail-closed D3cold gating.
pub trait WindowsD3ColdProbe: Send + Sync {
    /// Enumerates present NVIDIA display adapters and their current power state.
    ///
    /// Returning `Err(_)` is treated fail-closed as suspended/unknown (never wakes dGPU).
    fn probe_nvidia_gpus(&self) -> Result<Vec<WindowsGpuPowerEntry>, NvmlError>;
}

/// Parses the PCI segment/domain number from a Windows `DEVPKEY_Device_LocationInfo` string
/// (e.g. `"PCI segment 1 bus 2, device 3, function 4"` → `1`; single-segment `"PCI bus 1, ..."` → `0`)
/// (`W10-10`).
#[cfg(any(windows, test))]
pub(crate) fn parse_pci_segment_from_location_info(location_info: &str) -> u16 {
    let lower = location_info.to_ascii_lowercase();
    let Some(pos) = lower.find("segment") else {
        return 0;
    };
    let rest = lower[pos + "segment".len()..].trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u16>().unwrap_or(0)
}

#[cfg(windows)]
mod windows_cfgmgr32 {
    use super::{
        parse_cm_power_data, parse_pci_segment_from_location_info, GpuRuntimeStatus, NvmlError,
        WindowsD3ColdProbe, WindowsGpuPowerEntry,
    };
    use crate::WinGuid;
    use std::ffi::{c_char, c_void};
    use std::ptr;
    use std::sync::OnceLock;

    type ConfigRet = u32;
    type DevInst = u32;
    type DevPropType = u32;

    const CR_SUCCESS: ConfigRet = 0x0000_0000;
    const CR_BUFFER_SMALL: ConfigRet = 0x0000_001A;
    const CM_GETIDLIST_FILTER_PRESENT: u32 = 0x0000_0100;
    const CM_LOCATE_DEVNODE_NORMAL: u32 = 0x0000_0000;
    const DEVPROP_TYPE_UINT32: DevPropType = 0x0000_0007;
    const DEVPROP_TYPE_GUID: DevPropType = 0x0000_000D;
    const DEVPROP_TYPE_STRING: DevPropType = 0x0000_0012;
    const DEVPROP_TYPE_BINARY: DevPropType = 0x0000_1003;

    /// Display adapter setup class GUID `{4D36E968-E325-11CE-BFC1-08002BE10318}`.
    const GUID_DEVCLASS_DISPLAY: WinGuid = WinGuid {
        data1: 0x4D36_E968,
        data2: 0xE325,
        data3: 0x11CE,
        data4: [0xBF, 0xC1, 0x08, 0x00, 0x2B, 0xE1, 0x03, 0x18],
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DevPropKey {
        fmtid: WinGuid,
        pid: u32,
    }

    const DEVPKEY_BASE_GUID: WinGuid = WinGuid {
        data1: 0xA45C_254E,
        data2: 0xDF1C,
        data3: 0x4EFD,
        data4: [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0],
    };

    /// `DEVPKEY_Device_ClassGuid` (`{A45C254E-DF1C-4EFD-8020-67D146A850E0}`, pid 10).
    const DEVPKEY_DEVICE_CLASS_GUID: DevPropKey = DevPropKey {
        fmtid: DEVPKEY_BASE_GUID,
        pid: 10,
    };
    /// `DEVPKEY_Device_LocationInfo` (`{A45C254E-DF1C-4EFD-8020-67D146A850E0}`, pid 15).
    const DEVPKEY_DEVICE_LOCATION_INFO: DevPropKey = DevPropKey {
        fmtid: DEVPKEY_BASE_GUID,
        pid: 15,
    };
    /// `DEVPKEY_Device_BusNumber` (`{A45C254E-DF1C-4EFD-8020-67D146A850E0}`, pid 23).
    const DEVPKEY_DEVICE_BUS_NUMBER: DevPropKey = DevPropKey {
        fmtid: DEVPKEY_BASE_GUID,
        pid: 23,
    };
    /// `DEVPKEY_Device_Address` (`{A45C254E-DF1C-4EFD-8020-67D146A850E0}`, pid 30).
    const DEVPKEY_DEVICE_ADDRESS: DevPropKey = DevPropKey {
        fmtid: DEVPKEY_BASE_GUID,
        pid: 30,
    };
    /// `DEVPKEY_Device_PowerData` (`{A45C254E-DF1C-4EFD-8020-67D146A850E0}`, pid 32).
    const DEVPKEY_DEVICE_POWER_DATA: DevPropKey = DevPropKey {
        fmtid: DEVPKEY_BASE_GUID,
        pid: 32,
    };

    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(
            lp_lib_file_name: *const u16,
            h_file: *mut c_void,
            dw_flags: u32,
        ) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    struct LibraryGuard(*mut c_void);

    impl LibraryGuard {
        fn disarm(mut self) {
            self.0 = ptr::null_mut();
        }
    }

    impl Drop for LibraryGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a valid HMODULE returned by `LoadLibraryExW`.
                unsafe {
                    let _ = FreeLibrary(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }

    type FnCmGetDeviceIdListSizeW =
        unsafe extern "system" fn(*mut u32, *const u16, u32) -> ConfigRet;
    type FnCmGetDeviceIdListW =
        unsafe extern "system" fn(*const u16, *mut u16, u32, u32) -> ConfigRet;
    type FnCmLocateDevNodeW = unsafe extern "system" fn(*mut DevInst, *const u16, u32) -> ConfigRet;
    type FnCmGetDevNodePropertyW = unsafe extern "system" fn(
        DevInst,
        *const DevPropKey,
        *mut DevPropType,
        *mut u8,
        *mut u32,
        u32,
    ) -> ConfigRet;

    /// Lazily loaded `cfgmgr32.dll` Configuration Manager function table.
    ///
    /// Loaded on demand from `System32` (`LOAD_LIBRARY_SEARCH_SYSTEM32`) instead of
    /// `raw-dylib` so binaries referencing `NvidiaPowerGuard` start cleanly across all
    /// Windows targets without malformed PE import entries.
    #[derive(Clone, Copy)]
    struct CfgMgr32Api {
        cm_get_device_id_list_size_w: FnCmGetDeviceIdListSizeW,
        cm_get_device_id_list_w: FnCmGetDeviceIdListW,
        cm_locate_dev_node_w: FnCmLocateDevNodeW,
        cm_get_dev_node_property_w: FnCmGetDevNodePropertyW,
    }

    impl CfgMgr32Api {
        fn load() -> Option<&'static Self> {
            static API: OnceLock<Option<CfgMgr32Api>> = OnceLock::new();
            API.get_or_init(|| {
                // UTF-16 "cfgmgr32.dll\0"
                const CFGMGR32_W: [u16; 13] = [
                    b'c' as u16,
                    b'f' as u16,
                    b'g' as u16,
                    b'm' as u16,
                    b'g' as u16,
                    b'r' as u16,
                    b'3' as u16,
                    b'2' as u16,
                    b'.' as u16,
                    b'd' as u16,
                    b'l' as u16,
                    b'l' as u16,
                    0,
                ];
                // SAFETY: `CFGMGR32_W` is NUL-terminated UTF-16; `LibraryGuard` frees on symbol
                // lookup failure and disarms on success so the module stays loaded for `'static`.
                let hmod = unsafe {
                    LoadLibraryExW(
                        CFGMGR32_W.as_ptr(),
                        ptr::null_mut(),
                        LOAD_LIBRARY_SEARCH_SYSTEM32,
                    )
                };
                if hmod.is_null() {
                    return None;
                }
                let guard = LibraryGuard(hmod);
                let p_list_size =
                    unsafe { GetProcAddress(hmod, c"CM_Get_Device_ID_List_SizeW".as_ptr()) };
                let p_list = unsafe { GetProcAddress(hmod, c"CM_Get_Device_ID_ListW".as_ptr()) };
                let p_locate = unsafe { GetProcAddress(hmod, c"CM_Locate_DevNodeW".as_ptr()) };
                let p_prop = unsafe { GetProcAddress(hmod, c"CM_Get_DevNode_PropertyW".as_ptr()) };
                if p_list_size.is_null()
                    || p_list.is_null()
                    || p_locate.is_null()
                    || p_prop.is_null()
                {
                    return None;
                }
                // SAFETY: Non-null exports from `System32\cfgmgr32.dll` matching exact signatures.
                let api = unsafe {
                    Self {
                        cm_get_device_id_list_size_w: std::mem::transmute::<
                            *const c_void,
                            FnCmGetDeviceIdListSizeW,
                        >(p_list_size),
                        cm_get_device_id_list_w: std::mem::transmute::<
                            *const c_void,
                            FnCmGetDeviceIdListW,
                        >(p_list),
                        cm_locate_dev_node_w: std::mem::transmute::<
                            *const c_void,
                            FnCmLocateDevNodeW,
                        >(p_locate),
                        cm_get_dev_node_property_w: std::mem::transmute::<
                            *const c_void,
                            FnCmGetDevNodePropertyW,
                        >(p_prop),
                    }
                };
                guard.disarm();
                Some(api)
            })
            .as_ref()
        }
    }

    fn get_devnode_property(
        api: &CfgMgr32Api,
        dev_inst: DevInst,
        key: &DevPropKey,
        expected_type: DevPropType,
    ) -> Option<Vec<u8>> {
        let mut prop_type: DevPropType = 0;
        let mut size: u32 = 0;
        let cr = unsafe {
            (api.cm_get_dev_node_property_w)(
                dev_inst,
                key,
                &mut prop_type,
                ptr::null_mut(),
                &mut size,
                0,
            )
        };
        if cr != CR_BUFFER_SMALL || size == 0 || size > 4096 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let cr = unsafe {
            (api.cm_get_dev_node_property_w)(
                dev_inst,
                key,
                &mut prop_type,
                buf.as_mut_ptr(),
                &mut size,
                0,
            )
        };
        if cr != CR_SUCCESS || prop_type != expected_type {
            return None;
        }
        buf.truncate(size as usize);
        Some(buf)
    }

    fn read_u32_prop(api: &CfgMgr32Api, dev_inst: DevInst, key: &DevPropKey) -> Option<u32> {
        let buf = get_devnode_property(api, dev_inst, key, DEVPROP_TYPE_UINT32)?;
        if buf.len() < 4 {
            return None;
        }
        Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]))
    }

    fn read_string_prop(api: &CfgMgr32Api, dev_inst: DevInst, key: &DevPropKey) -> Option<String> {
        let buf = get_devnode_property(api, dev_inst, key, DEVPROP_TYPE_STRING)?;
        let u16s: Vec<u16> = buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .take_while(|&w| w != 0)
            .collect();
        Some(String::from_utf16_lossy(&u16s))
    }

    fn is_display_adapter(api: &CfgMgr32Api, dev_inst: DevInst) -> bool {
        let Some(buf) =
            get_devnode_property(api, dev_inst, &DEVPKEY_DEVICE_CLASS_GUID, DEVPROP_TYPE_GUID)
        else {
            return false;
        };
        if buf.len() < std::mem::size_of::<WinGuid>() {
            return false;
        }
        let data1 = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let data2 = u16::from_le_bytes([buf[4], buf[5]]);
        let data3 = u16::from_le_bytes([buf[6], buf[7]]);
        let mut data4 = [0u8; 8];
        data4.copy_from_slice(&buf[8..16]);
        WinGuid {
            data1,
            data2,
            data3,
            data4,
        } == GUID_DEVCLASS_DISPLAY
    }

    /// Native Windows `CfgMgr32` D3cold probe using `DEVPKEY_Device_PowerData` (F-15).
    #[derive(Debug, Default)]
    pub struct CfgMgr32PowerProbe;

    impl WindowsD3ColdProbe for CfgMgr32PowerProbe {
        fn probe_nvidia_gpus(&self) -> Result<Vec<WindowsGpuPowerEntry>, NvmlError> {
            let api = CfgMgr32Api::load().ok_or(NvmlError::GpuSuspended)?;
            let mut list_len: u32 = 0;
            let cr = unsafe {
                (api.cm_get_device_id_list_size_w)(
                    &mut list_len,
                    ptr::null(),
                    CM_GETIDLIST_FILTER_PRESENT,
                )
            };
            if cr != CR_SUCCESS || list_len == 0 {
                return Err(NvmlError::GpuSuspended);
            }
            let mut buf = vec![0u16; list_len as usize];
            let cr = unsafe {
                (api.cm_get_device_id_list_w)(
                    ptr::null(),
                    buf.as_mut_ptr(),
                    list_len,
                    CM_GETIDLIST_FILTER_PRESENT,
                )
            };
            if cr != CR_SUCCESS {
                return Err(NvmlError::GpuSuspended);
            }

            let mut entries = Vec::new();
            let mut offset = 0usize;
            while offset < buf.len() {
                let rel_end = buf[offset..].iter().position(|&c| c == 0).unwrap_or(0);
                if rel_end == 0 {
                    break;
                }
                let id_slice = &buf[offset..offset + rel_end];
                let id_str = String::from_utf16_lossy(id_slice);
                let upper = id_str.to_ascii_uppercase();
                if upper.starts_with(r"PCI\VEN_10DE") {
                    let mut wide_z = Vec::with_capacity(rel_end + 1);
                    wide_z.extend_from_slice(id_slice);
                    wide_z.push(0);
                    let mut dev_inst: DevInst = 0;
                    let locate_cr = unsafe {
                        (api.cm_locate_dev_node_w)(
                            &mut dev_inst,
                            wide_z.as_ptr(),
                            CM_LOCATE_DEVNODE_NORMAL,
                        )
                    };
                    if locate_cr != CR_SUCCESS {
                        // Fail-closed: cannot verify a present NVIDIA PCI node's D-state.
                        return Err(NvmlError::GpuSuspended);
                    }
                    if is_display_adapter(api, dev_inst) {
                        let status = get_devnode_property(
                            api,
                            dev_inst,
                            &DEVPKEY_DEVICE_POWER_DATA,
                            DEVPROP_TYPE_BINARY,
                        )
                        .map(|raw| parse_cm_power_data(&raw))
                        .unwrap_or(GpuRuntimeStatus::Unknown);
                        let (bdf, status) = match (
                            read_u32_prop(api, dev_inst, &DEVPKEY_DEVICE_BUS_NUMBER),
                            read_u32_prop(api, dev_inst, &DEVPKEY_DEVICE_ADDRESS),
                        ) {
                            (Some(bus), Some(addr)) => {
                                let segment =
                                    read_string_prop(api, dev_inst, &DEVPKEY_DEVICE_LOCATION_INFO)
                                        .as_deref()
                                        .map(parse_pci_segment_from_location_info)
                                        .unwrap_or(0);
                                let bus_byte = bus & 0xFF;
                                let device = (addr >> 16) & 0x1F;
                                let function = addr & 0x07;
                                (
                                    format!("{segment:04x}:{bus_byte:02x}:{device:02x}.{function}"),
                                    status,
                                )
                            }
                            _ => (
                                format!("win-unknown-bdf:{}", entries.len()),
                                GpuRuntimeStatus::Unknown,
                            ),
                        };
                        entries.push(WindowsGpuPowerEntry { bdf, status });
                    }
                }
                offset += rel_end + 1;
            }
            entries.sort_by(|a, b| a.bdf.cmp(&b.bdf));
            Ok(entries)
        }
    }
}

#[cfg(windows)]
pub use windows_cfgmgr32::CfgMgr32PowerProbe;

/// Guard to inspect runtime PM state before calling NVML (`ADR-04`).
///
/// - On Linux, inspects sysfs `power/runtime_status == "active"`.
/// - On Windows (or when constructed via [`Self::with_windows_probe`]), inspects
///   `CfgMgr32` `DEVPKEY_Device_PowerData` (`PowerDeviceD0`) and fails closed on
///   `D1`/`D2`/`D3`, `Unknown`, or probe errors.
pub struct NvidiaPowerGuard {
    sysfs_pci_root: PathBuf,
    windows_probe: Option<Arc<dyn WindowsD3ColdProbe>>,
}

impl Default for NvidiaPowerGuard {
    fn default() -> Self {
        #[cfg(windows)]
        {
            Self::with_windows_probe(Arc::new(CfgMgr32PowerProbe))
        }
        #[cfg(not(windows))]
        {
            Self::new("/sys/bus/pci/devices")
        }
    }
}

impl NvidiaPowerGuard {
    pub fn new(sysfs_pci_root: impl AsRef<Path>) -> Self {
        let root = sysfs_pci_root.as_ref().to_path_buf();
        #[cfg(windows)]
        let windows_probe: Option<Arc<dyn WindowsD3ColdProbe>> =
            if root == Path::new("/sys/bus/pci/devices") {
                Some(Arc::new(CfgMgr32PowerProbe))
            } else {
                None
            };
        #[cfg(not(windows))]
        let windows_probe: Option<Arc<dyn WindowsD3ColdProbe>> = None;

        Self {
            sysfs_pci_root: root,
            windows_probe,
        }
    }

    /// Creates a power guard backed by an explicit [`WindowsD3ColdProbe`] (for native Windows
    /// `CfgMgr32` probing and cross-platform fail-closed D3cold regression tests).
    pub fn with_windows_probe(probe: Arc<dyn WindowsD3ColdProbe>) -> Self {
        Self {
            sysfs_pci_root: PathBuf::from("/sys/bus/pci/devices"),
            windows_probe: Some(probe),
        }
    }

    /// Returns `true` when this guard uses a [`WindowsD3ColdProbe`] instead of Linux sysfs.
    pub fn has_windows_probe(&self) -> bool {
        self.windows_probe.is_some()
    }

    fn probe_windows_gpus(&self) -> Option<Result<Vec<WindowsGpuPowerEntry>, NvmlError>> {
        self.windows_probe.as_ref().map(|p| p.probe_nvidia_gpus())
    }

    fn get_windows_status_by_bdf(&self, bdf: &str) -> Option<GpuRuntimeStatus> {
        let res = self.probe_windows_gpus()?;
        match res {
            Ok(entries) => Some(
                entries
                    .iter()
                    .find(|e| e.bdf.eq_ignore_ascii_case(bdf))
                    .map(|e| e.status)
                    .unwrap_or(GpuRuntimeStatus::Unknown),
            ),
            Err(_) => Some(GpuRuntimeStatus::Unknown),
        }
    }

    fn is_path_awake(&self, dev_path: &Path) -> bool {
        if self.has_windows_probe() {
            let Some(bdf) = dev_path.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            return self
                .get_windows_status_by_bdf(bdf)
                .is_some_and(GpuRuntimeStatus::is_awake);
        }
        self.get_runtime_status(dev_path).is_awake()
    }

    fn read_sysfs_token<'a>(path: &Path, buf: &'a mut [u8; 64]) -> Option<&'a str> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
        }
        #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_CLOEXEC|O_NONBLOCK sysfs token reader
        let mut file = opts.open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut raw = [0u8; 256];
        let mut n = 0;
        let mut eintr_retries = 0usize;
        while n < raw.len() {
            match file.read(&mut raw[n..]) {
                Ok(0) => break,
                Ok(read) => {
                    n += read;
                    if let Some(tok_start) = raw[..n].iter().position(|b| !b.is_ascii_whitespace())
                    {
                        if raw[tok_start..n].contains(&b'\n') {
                            break;
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
                    eintr_retries += 1;
                    if eintr_retries > crate::traits::DEFAULT_MAX_EINTR_RETRIES {
                        return None;
                    }
                    continue;
                }
                Err(_) => return None,
            }
        }
        let trimmed = std::str::from_utf8(&raw[..n]).ok()?.trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() > buf.len() {
            return None;
        }
        buf[..bytes.len()].copy_from_slice(bytes);
        std::str::from_utf8(&buf[..bytes.len()]).ok()
    }

    fn is_nvidia_display_device(path: &mut PathBuf) -> bool {
        let mut buf = [0u8; 64];
        path.push("vendor");
        let is_nvidia_vendor = Self::read_sysfs_token(path, &mut buf)
            .is_some_and(|v| v.eq_ignore_ascii_case(NVIDIA_PCI_VENDOR_ID));
        path.pop();
        if !is_nvidia_vendor {
            return false;
        }

        // Check PCI class to ensure this is a display/3D graphics device, not audio (0x0403xx)
        path.push("class");
        let is_display_class = Self::read_sysfs_token(path, &mut buf)
            .is_some_and(|c| c.starts_with("0x03") || c.starts_with("0X03") || c.starts_with("03"));
        path.pop();
        is_display_class
    }

    /// Resolves a known PCI BDF in O(1) directly under `sysfs_pci_root` after validating path safety,
    /// vendor ID, and display controller PCI class.
    fn resolve_nvidia_device_by_bdf(&self, bdf: &str) -> Option<PathBuf> {
        if !is_valid_bdf_component(bdf) {
            return None;
        }
        let normalized_bdf = bdf.to_ascii_lowercase();
        let mut dev_path = self.sysfs_pci_root.join(normalized_bdf);
        if Self::is_nvidia_display_device(&mut dev_path) {
            Some(dev_path)
        } else {
            None
        }
    }

    /// Finds all NVIDIA PCI devices (vendor 0x10de) in the specified sysfs path
    pub fn find_nvidia_devices(&self) -> Result<Vec<PathBuf>, NvmlError> {
        let mut devices = Vec::new();
        let entries = match fs::read_dir(&self.sysfs_pci_root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(devices),
            Err(e) => return Err(e.into()),
        };

        for entry in entries {
            let entry = entry?;
            let mut path = entry.path();
            if Self::is_nvidia_display_device(&mut path) {
                devices.push(path);
            }
        }
        devices.sort();
        Ok(devices)
    }

    /// Checks whether the NVIDIA device at given index (sorted by BDF) is awake (active)
    pub fn is_device_awake(&self, index: u32) -> bool {
        if let Some(probe_res) = self.probe_windows_gpus() {
            return match probe_res {
                Ok(entries) => entries
                    .get(index as usize)
                    .is_some_and(|e| e.status.is_awake()),
                Err(_) => false,
            };
        }
        match self.find_nvidia_devices() {
            Ok(devices) => {
                if let Some(dev_path) = devices.get(index as usize) {
                    self.get_runtime_status(dev_path).is_awake()
                } else {
                    false
                }
            }
            Err(_) => false,
        }
    }

    fn parse_runtime_status_token(token: Option<&str>) -> GpuRuntimeStatus {
        match token {
            Some("active") => GpuRuntimeStatus::Active,
            Some("suspended") => GpuRuntimeStatus::Suspended,
            Some("unsupported") => GpuRuntimeStatus::Unsupported,
            _ => GpuRuntimeStatus::Unknown,
        }
    }

    fn get_runtime_status_in_place(device_path: &mut PathBuf) -> GpuRuntimeStatus {
        let mut buf = [0u8; 64];
        device_path.push("power");
        device_path.push("runtime_status");
        let status =
            Self::parse_runtime_status_token(Self::read_sysfs_token(device_path, &mut buf));
        device_path.pop();
        device_path.pop();
        status
    }

    /// Checks the runtime PM status of an NVIDIA device
    pub fn get_runtime_status(&self, device_path: &Path) -> GpuRuntimeStatus {
        if self.has_windows_probe() {
            let Some(bdf) = device_path.file_name().and_then(|n| n.to_str()) else {
                return GpuRuntimeStatus::Unknown;
            };
            return self
                .get_windows_status_by_bdf(bdf)
                .unwrap_or(GpuRuntimeStatus::Unknown);
        }
        if device_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
            || !device_path.starts_with(&self.sysfs_pci_root)
        {
            return GpuRuntimeStatus::Unknown;
        }
        let mut status_path = device_path.to_path_buf();
        Self::get_runtime_status_in_place(&mut status_path)
    }

    /// Returns true only if at least one NVIDIA display/graphics device is active (awake).
    /// If all NVIDIA graphics devices are suspended or none exist, returns false.
    pub fn is_dgpu_awake(&self) -> bool {
        if let Some(probe_res) = self.probe_windows_gpus() {
            return match probe_res {
                Ok(entries) => entries.iter().any(|e| e.status.is_awake()),
                Err(_) => false,
            };
        }
        let Ok(entries) = fs::read_dir(&self.sysfs_pci_root) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let mut path = entry.path();
            if Self::is_nvidia_display_device(&mut path)
                && Self::get_runtime_status_in_place(&mut path).is_awake()
            {
                return true;
            }
        }
        false
    }

    /// Returns true only if at least one NVIDIA display/graphics device exists and ALL are awake.
    fn are_all_dgpus_awake(&self) -> bool {
        if let Some(probe_res) = self.probe_windows_gpus() {
            return match probe_res {
                Ok(entries) => !entries.is_empty() && entries.iter().all(|e| e.status.is_awake()),
                Err(_) => false,
            };
        }
        let Ok(entries) = fs::read_dir(&self.sysfs_pci_root) else {
            return false;
        };
        let mut found_any = false;
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let mut path = entry.path();
            if Self::is_nvidia_display_device(&mut path) {
                found_any = true;
                if !Self::get_runtime_status_in_place(&mut path).is_awake() {
                    return false;
                }
            }
        }
        found_any
    }
}

pub struct NvmlTelemetry {
    pub name: String,
    pub temperature_c: u32,
    pub power_usage_mw: u32,
    pub enforced_limit_mw: u32,
    pub utilization: NvmlUtilization,
    pub memory: NvmlMemory,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NvmlClockOffset {
    pub(crate) version: c_uint,
    pub(crate) clock_type: c_uint,
    pub(crate) pstate: c_uint,
    pub(crate) clock_offset_mhz: i32,
    pub(crate) min_clock_offset_mhz: i32,
    pub(crate) max_clock_offset_mhz: i32,
}

pub(crate) const NVML_CLOCK_OFFSET_VER1: c_uint =
    (std::mem::size_of::<NvmlClockOffset>() as c_uint) | (1u32 << 24);

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvApiVoltage {
    version: u32,
    flags: u32,
    padding: [u32; 8],
    value_uv: u32,
    padding2: [u32; 8],
}

impl Default for NvApiVoltage {
    fn default() -> Self {
        Self {
            version: (std::mem::size_of::<Self>() as u32 & 0xFFFF) | (1u32 << 16),
            flags: 0,
            padding: [0; 8],
            value_uv: 0,
            padding2: [0; 8],
        }
    }
}

#[derive(Debug, Clone, Default)]
struct StaticDeviceMetadata {
    name: Option<Option<String>>,
    max_power_limit_mw: Option<Option<u32>>,
    default_power_limit_mw: Option<Option<u32>>,
    max_core_clock_mhz: Option<Option<u32>>,
}

pub(crate) struct NvApiState {
    library_path: Option<PathBuf>,
    attempted: bool,
    _lib: Option<Library>,
    fn_unload: Option<unsafe extern "C" fn() -> i32>,
    pub(crate) fn_get_voltage: Option<unsafe extern "C" fn(*mut c_void, *mut NvApiVoltage) -> i32>,
    fn_get_bus_id: Option<unsafe extern "C" fn(*mut c_void, *mut u32) -> i32>,
    fn_get_bus_slot_id: Option<unsafe extern "C" fn(*mut c_void, *mut u32) -> i32>,
    pub(crate) fn_get_vf_points_status: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32>,
    pub(crate) fn_get_clock_boost_table: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32>,
    pub(crate) fn_set_clock_boost_table: Option<unsafe extern "C" fn(*mut c_void, *const c_void) -> i32>,
    gpu_handles: Vec<usize>,
    bus_slot_handles: HashMap<(u32, u32), Option<usize>>,
    unverified_bound_bdf: Option<String>,
    unverified_fallback_disabled: bool,
    verified_bus_slot_owner: HashMap<(u32, u32), String>,
    conflicted_bus_slots: HashSet<(u32, u32)>,
}

fn parse_bdf_bus_slot(bdf: &str) -> Option<(u32, u32)> {
    let mut parts = bdf.trim().split(':');
    let _domain = parts.next()?;
    let bus_str = parts.next()?;
    let dev_fn = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (slot_str, _func) = dev_fn.split_once('.')?;
    let bus = u32::from_str_radix(bus_str, 16).ok()?;
    let slot = u32::from_str_radix(slot_str, 16).ok()?;
    Some((bus, slot))
}

impl NvApiState {
    fn new(library_path: Option<PathBuf>, initial_bdfs: &[String]) -> Self {
        let mut verified_bus_slot_owner = HashMap::new();
        let mut conflicted_bus_slots = HashSet::new();
        for bdf in initial_bdfs {
            let normalized = bdf.to_ascii_lowercase();
            if let Some(key) = parse_bdf_bus_slot(&normalized) {
                if conflicted_bus_slots.contains(&key) {
                    continue;
                }
                if let Some(prev) = verified_bus_slot_owner.get(&key) {
                    if *prev != normalized {
                        verified_bus_slot_owner.remove(&key);
                        conflicted_bus_slots.insert(key);
                    }
                } else {
                    verified_bus_slot_owner.insert(key, normalized);
                }
            }
        }
        let unverified_bound_bdf = if initial_bdfs.len() == 1 {
            Some(initial_bdfs[0].to_ascii_lowercase())
        } else {
            None
        };
        Self {
            library_path,
            attempted: false,
            _lib: None,
            fn_unload: None,
            fn_get_voltage: None,
            fn_get_bus_id: None,
            fn_get_bus_slot_id: None,
            fn_get_vf_points_status: None,
            fn_get_clock_boost_table: None,
            fn_set_clock_boost_table: None,
            gpu_handles: Vec::new(),
            bus_slot_handles: HashMap::new(),
            unverified_bound_bdf,
            unverified_fallback_disabled: initial_bdfs.len() > 1,
            verified_bus_slot_owner,
            conflicted_bus_slots,
        }
    }

    fn is_permanently_unavailable(&self) -> bool {
        self.attempted
            && (self._lib.is_none()
                || ((self.fn_get_bus_id.is_none() || self.fn_get_bus_slot_id.is_none())
                    && self.unverified_fallback_disabled))
    }

    fn reset_session(&mut self) {
        if self._lib.is_some() {
            if let Some(unload) = self.fn_unload.take() {
                unsafe {
                    let _ = unload();
                }
            }
        }
        self.fn_unload = None;
        self.fn_get_voltage = None;
        self.fn_get_bus_id = None;
        self.fn_get_bus_slot_id = None;
        self.fn_get_vf_points_status = None;
        self.fn_get_clock_boost_table = None;
        self.fn_set_clock_boost_table = None;
        self.gpu_handles.clear();
        self.bus_slot_handles.clear();
        self._lib = None;
        self.attempted = false;
    }

    pub(crate) fn ensure_initialized(&mut self) {
        if self._lib.is_some() && !self.gpu_handles.is_empty() {
            return;
        }
        if self.attempted && self.gpu_handles.is_empty() && self._lib.is_none() {
            return;
        }
        let Some(ref path) = self.library_path else {
            self.attempted = true;
            return;
        };
        #[cfg(windows)]
        let load_res = unsafe {
            const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
            const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
            libloading::os::windows::Library::load_with_flags(
                path,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
            .map(Library::from)
        };
        #[cfg(not(windows))]
        let load_res = unsafe {
            match Library::new(path) {
                Ok(lib) => Ok(lib),
                Err(err) if path == Path::new("libnvidia-api.so.1") => {
                    Library::new("libnvidia-api.so").or(Err(err))
                }
                Err(err) => Err(err),
            }
        };
        let Ok(lib) = load_res else {
            self.attempted = true;
            return;
        };
        let Ok(query_sym) = (unsafe {
            lib.get::<unsafe extern "C" fn(u32) -> *mut c_void>(b"nvapi_QueryInterface")
        }) else {
            self.attempted = true;
            return;
        };
        let query = *query_sym;
        unsafe {
            let init_ptr = query(NVAPI_INITIALIZE_ID);
            let unload_ptr = query(NVAPI_UNLOAD_ID);
            let enum_ptr = query(NVAPI_ENUM_PHYSICAL_GPUS_ID);
            let volt_ptr = query(NVAPI_VOLTAGE_ID);
            let bus_ptr = query(NVAPI_GPU_GET_BUS_ID);
            let slot_ptr = query(NVAPI_GPU_GET_BUS_SLOT_ID);
            let vf_status_ptr = query(NVAPI_GPU_GET_VF_POINTS_STATUS);
            let boost_get_ptr = query(NVAPI_GPU_GET_CLOCK_BOOST_TABLE);
            let boost_set_ptr = query(NVAPI_GPU_SET_CLOCK_BOOST_TABLE);
            if init_ptr.is_null() || enum_ptr.is_null() || volt_ptr.is_null() {
                self.attempted = true;
                return;
            }
            let fn_init: unsafe extern "C" fn() -> i32 = std::mem::transmute(init_ptr);
            let fn_enum: unsafe extern "C" fn(*mut *mut c_void, *mut u32) -> i32 =
                std::mem::transmute(enum_ptr);
            let fn_voltage: unsafe extern "C" fn(*mut c_void, *mut NvApiVoltage) -> i32 =
                std::mem::transmute(volt_ptr);
            let fn_unload = (!unload_ptr.is_null()).then(|| {
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(unload_ptr)
            });
            let fn_get_bus_id =
                (!bus_ptr.is_null()).then(|| {
                    std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void, *mut u32) -> i32,
                    >(bus_ptr)
                });
            let fn_get_bus_slot_id =
                (!slot_ptr.is_null()).then(|| {
                    std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void, *mut u32) -> i32,
                    >(slot_ptr)
                });
            let fn_get_vf_points_status = (!vf_status_ptr.is_null()).then(|| {
                std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32,
                >(vf_status_ptr)
            });
            let fn_get_clock_boost_table = (!boost_get_ptr.is_null()).then(|| {
                std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32,
                >(boost_get_ptr)
            });
            let fn_set_clock_boost_table = (!boost_set_ptr.is_null()).then(|| {
                std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut c_void, *const c_void) -> i32,
                >(boost_set_ptr)
            });
            self.attempted = true;
            if fn_init() != 0 {
                return;
            }
            let mut raw_handles = [std::ptr::null_mut::<c_void>(); 64];
            let mut count: u32 = 0;
            if fn_enum(raw_handles.as_mut_ptr(), &mut count) != 0 || count == 0 {
                if let Some(unload) = fn_unload {
                    let _ = unload();
                }
                return;
            }
            self.gpu_handles = raw_handles[..usize::min(count as usize, raw_handles.len())]
                .iter()
                .filter(|p| !p.is_null())
                .map(|p| *p as usize)
                .collect();
            if self.gpu_handles.is_empty() {
                if let Some(unload) = fn_unload {
                    let _ = unload();
                }
                return;
            }
            self.bus_slot_handles.clear();
            if let (Some(fn_bus), Some(fn_slot)) = (fn_get_bus_id, fn_get_bus_slot_id) {
                for &raw in &self.gpu_handles {
                    let h = raw as *mut c_void;
                    if h.is_null() {
                        continue;
                    }
                    let mut bus: u32 = u32::MAX;
                    let mut slot: u32 = u32::MAX;
                    if fn_bus(h, &mut bus) == 0 && fn_slot(h, &mut slot) == 0 {
                        self.bus_slot_handles
                            .entry((bus, slot))
                            .and_modify(|slot_entry| {
                                tracing::warn!(
                                    bus,
                                    slot,
                                    "NvAPI reported colliding (bus, slot) handles; clearing ambiguous mapping"
                                );
                                *slot_entry = None;
                            })
                            .or_insert(Some(raw));
                    }
                }
            }
            self.fn_unload = fn_unload;
            self.fn_get_voltage = Some(fn_voltage);
            self.fn_get_bus_id = fn_get_bus_id;
            self.fn_get_bus_slot_id = fn_get_bus_slot_id;
            self.fn_get_vf_points_status = fn_get_vf_points_status;
            self.fn_get_clock_boost_table = fn_get_clock_boost_table;
            self.fn_set_clock_boost_table = fn_set_clock_boost_table;
            self._lib = Some(lib);
        }
    }

    pub(crate) fn find_handle_by_bdf(
        &mut self,
        target_bdf: &str,
        current_bdfs: &[&str],
    ) -> Option<*mut c_void> {
        if self.fn_get_bus_id.is_none() || self.fn_get_bus_slot_id.is_none() {
            return None;
        }
        let want_key = parse_bdf_bus_slot(target_bdf)?;

        let mut matching_sysfs_count = 0usize;
        for bdf in current_bdfs {
            let key = parse_bdf_bus_slot(bdf)?;
            if key == want_key {
                matching_sysfs_count += 1;
            }
        }
        if matching_sysfs_count != 1 {
            self.verified_bus_slot_owner.remove(&want_key);
            self.conflicted_bus_slots.insert(want_key);
            return None;
        }
        if self.conflicted_bus_slots.contains(&want_key) {
            return None;
        }
        if let Some(existing) = self.verified_bus_slot_owner.get(&want_key) {
            if !existing.eq_ignore_ascii_case(target_bdf) {
                self.verified_bus_slot_owner.remove(&want_key);
                self.conflicted_bus_slots.insert(want_key);
                return None;
            }
        } else {
            self.verified_bus_slot_owner
                .insert(want_key, target_bdf.to_ascii_lowercase());
        }

        self.bus_slot_handles
            .get(&want_key)
            .and_then(|opt| *opt)
            .map(|raw| raw as *mut c_void)
    }

    fn read_voltage_mv_for_bdf(&mut self, target_bdf: &str, current_bdfs: &[&str]) -> Option<u32> {
        if current_bdfs.len() != 1 || !current_bdfs[0].eq_ignore_ascii_case(target_bdf) {
            self.unverified_fallback_disabled = true;
            self.unverified_bound_bdf = None;
        } else if let Some(ref bound) = self.unverified_bound_bdf {
            if !bound.eq_ignore_ascii_case(target_bdf) {
                self.unverified_fallback_disabled = true;
                self.unverified_bound_bdf = None;
            }
        }

        self.ensure_initialized();
        let fn_voltage = self.fn_get_voltage?;

        let handle = if self.fn_get_bus_id.is_some() && self.fn_get_bus_slot_id.is_some() {
            self.find_handle_by_bdf(target_bdf, current_bdfs)?
        } else {
            if self.unverified_fallback_disabled
                || current_bdfs.len() != 1
                || !current_bdfs[0].eq_ignore_ascii_case(target_bdf)
                || self.gpu_handles.len() != 1
            {
                self.unverified_fallback_disabled = true;
                self.unverified_bound_bdf = None;
                return None;
            }
            if self.unverified_bound_bdf.is_none() {
                self.unverified_bound_bdf = Some(target_bdf.to_ascii_lowercase());
            }
            self.gpu_handles[0] as *mut c_void
        };

        let mut voltage = NvApiVoltage::default();
        let ret = unsafe { fn_voltage(handle, &mut voltage) };
        if ret == 0 && voltage.value_uv > 0 {
            Some(voltage.value_uv / 1000)
        } else {
            None
        }
    }
}

fn format_perf_limit_reason(reasons: u64) -> String {
    if reasons & NVML_CLOCKS_THROTTLE_REASON_HW_POWER_BRAKE_SLOWDOWN != 0 {
        "HW Power Brake".to_string()
    } else if reasons & NVML_CLOCKS_THROTTLE_REASON_SW_POWER_CAP != 0 {
        "Power Limit".to_string()
    } else if reasons & NVML_CLOCKS_THROTTLE_REASON_HW_THERMAL_SLOWDOWN != 0 {
        "HW Thermal".to_string()
    } else if reasons & NVML_CLOCKS_THROTTLE_REASON_SW_THERMAL_SLOWDOWN != 0 {
        "SW Thermal".to_string()
    } else if reasons & NVML_CLOCKS_THROTTLE_REASON_HW_SLOWDOWN != 0 {
        "HW Slowdown".to_string()
    } else if reasons & NVML_CLOCKS_THROTTLE_REASON_APPLICATIONS_CLOCKS_SETTING != 0 {
        "App Clocks".to_string()
    } else if reasons & NVML_CLOCKS_THROTTLE_REASON_DISPLAY_CLOCK_SETTING != 0 {
        "Display Limit".to_string()
    } else if reasons & NVML_CLOCKS_THROTTLE_REASON_SYNC_BOOST != 0 {
        "Sync Boost".to_string()
    } else if reasons & NVML_CLOCKS_THROTTLE_REASON_GPU_IDLE != 0 {
        "Idle".to_string()
    } else {
        "None".to_string()
    }
}

/// Option-typed NVML telemetry snapshot preserving partial-sensor availability without
/// substituting `0` on failing getters (`HW-08` / `M7.3`–`M7.4`).
#[derive(Debug, Clone)]
pub struct NvmlTelemetrySnapshot {
    pub name: Option<String>,
    pub temperature_c: Option<u32>,
    pub power_usage_mw: Option<u32>,
    pub enforced_limit_mw: Option<u32>,
    pub default_power_limit_mw: Option<u32>,
    pub max_power_limit_mw: Option<u32>,
    pub utilization: Option<NvmlUtilization>,
    pub memory: Option<NvmlMemory>,
    pub core_clock_mhz: Option<u32>,
    pub max_core_clock_mhz: Option<u32>,
    pub vram_clock_mhz: Option<u32>,
    pub perf_limit_reason: Option<String>,
    pub encoder_util_pct: Option<u32>,
    pub decoder_util_pct: Option<u32>,
    pub current_pstate: Option<u32>,
    pub gr_clock_offset_mhz: Option<i32>,
    pub mem_clock_offset_mhz: Option<i32>,
    pub core_voltage_mv: Option<u32>,
    pub collected_at: Instant,
}

/// Dynamically loaded NVML client
#[allow(clippy::type_complexity)]
pub struct NvmlWrapper {
    pub(crate) _lib: Library,
    init_ok: AtomicBool,
    pub(crate) session_lock: RwLock<()>,
    device_count: AtomicU32,
    pub(crate) power_guard: NvidiaPowerGuard,
    pub(crate) nvapi_available: AtomicBool,
    memory_v2_unsupported: AtomicBool,
    pub(crate) nvapi: Mutex<NvApiState>,
    static_metadata: Mutex<HashMap<String, StaticDeviceMetadata>>,
    static_metadata_epoch: AtomicU64,

    // Required function pointers
    fn_init: unsafe extern "C" fn() -> c_uint,
    fn_shutdown: unsafe extern "C" fn() -> c_uint,
    fn_device_get_count: unsafe extern "C" fn(*mut c_uint) -> c_uint,
    fn_device_get_handle_by_index: unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_uint,
    fn_device_get_handle_by_pci_bus_id:
        Option<unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_uint>,
    fn_device_get_name: unsafe extern "C" fn(*mut c_void, *mut c_char, c_uint) -> c_uint,
    fn_device_get_temperature: unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_uint,
    fn_device_get_power_usage: unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint,
    fn_device_get_enforced_power_limit: unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint,
    pub(crate) fn_device_get_power_management_limit_constraints:
        unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut c_uint) -> c_uint,
    fn_device_get_power_management_default_limit:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint>,
    pub(crate) fn_device_get_power_management_limit:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint>,
    pub(crate) fn_device_set_power_management_limit:
        unsafe extern "C" fn(*mut c_void, c_uint) -> c_uint,
    fn_device_get_utilization_rates:
        unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> c_uint,
    fn_device_get_memory_info_v1:
        Option<unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> c_uint>,
    fn_device_get_memory_info_v2:
        Option<unsafe extern "C" fn(*mut c_void, *mut NvmlMemoryV2) -> c_uint>,

    // Optional telemetry / OC function pointers
    pub(crate) fn_device_get_clock_info:
        Option<unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_uint>,
    pub(crate) fn_device_get_max_clock_info:
        Option<unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_uint>,
    pub(crate) fn_device_get_performance_state:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint>,
    fn_device_get_current_clocks_throttle_reasons:
        Option<unsafe extern "C" fn(*mut c_void, *mut u64) -> c_uint>,
    fn_device_get_encoder_utilization:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut c_uint) -> c_uint>,
    fn_device_get_decoder_utilization:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut c_uint) -> c_uint>,
    pub(crate) fn_device_get_clock_offsets:
        Option<unsafe extern "C" fn(*mut c_void, *mut NvmlClockOffset) -> c_uint>,
    pub(crate) fn_device_set_clock_offsets:
        Option<unsafe extern "C" fn(*mut c_void, *const NvmlClockOffset) -> c_uint>,
    pub(crate) fn_device_get_gpc_clk_vf_offset:
        Option<unsafe extern "C" fn(*mut c_void, *mut i32) -> c_uint>,
    pub(crate) fn_device_set_gpc_clk_vf_offset:
        Option<unsafe extern "C" fn(*mut c_void, i32) -> c_uint>,
    pub(crate) fn_device_get_mem_clk_vf_offset:
        Option<unsafe extern "C" fn(*mut c_void, *mut i32) -> c_uint>,
    pub(crate) fn_device_set_mem_clk_vf_offset:
        Option<unsafe extern "C" fn(*mut c_void, i32) -> c_uint>,
    pub(crate) fn_device_set_gpu_locked_clocks:
        Option<unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_uint>,
    pub(crate) fn_device_reset_gpu_locked_clocks:
        Option<unsafe extern "C" fn(*mut c_void) -> c_uint>,
}

/// Returns ordered candidate DLL paths for locating `nvml.dll` on Windows.
///
/// Restricts loading to absolute trusted paths (`<SystemRoot>\System32\nvml.dll` and
/// `<ProgramFiles>\NVIDIA Corporation\NVSMI\nvml.dll`) without falling back to bare
/// `"nvml.dll"` to prevent DLL search-order hijacking when `uccd` runs as `LocalSystem`,
/// deduplicating entries case-insensitively while preserving order.
fn sanitize_windows_trusted_root<'a>(raw: Option<&'a str>, default: &'a str) -> String {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return default.to_string();
    };
    if trimmed.contains('\0') || trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return default.to_string();
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return default.to_string();
    }
    let rest = trimmed[3..].trim_end_matches(['\\', '/']);
    let mut segments = Vec::new();
    for seg in rest.split(['\\', '/']) {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." || seg.contains(':') {
            return default.to_string();
        }
        segments.push(seg);
    }
    let drive = (bytes[0] as char).to_ascii_uppercase();
    if segments.is_empty() {
        format!("{drive}:")
    } else {
        format!("{drive}:\\{}", segments.join("\\"))
    }
}

pub fn windows_nvml_candidate_paths(
    system_root: Option<&str>,
    program_files: Option<&str>,
) -> Vec<String> {
    let sys_root = sanitize_windows_trusted_root(system_root, r"C:\Windows");
    let prog_files = sanitize_windows_trusted_root(program_files, r"C:\Program Files");

    let raw = [
        format!(r"{sys_root}\System32\nvml.dll"),
        format!(r"{prog_files}\NVIDIA Corporation\NVSMI\nvml.dll"),
    ];

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for path in raw {
        if seen.insert(path.to_ascii_lowercase()) {
            out.push(path);
        }
    }
    out
}

/// Builds the trusted absolute Windows path to `nvapi64.dll` under `<SystemRoot>\System32`
/// to avoid bare relative DLL search-order hijacking when running as `LocalSystem`.
pub fn windows_nvapi_candidate_path(system_root: Option<&str>) -> String {
    let sys_root = sanitize_windows_trusted_root(system_root, r"C:\Windows");
    format!(r"{sys_root}\System32\nvapi64.dll")
}

#[cfg(windows)]
fn resolve_windows_system32_dir() -> String {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    }
    let mut buf = vec![0u16; 260];
    // SAFETY: `buf` is a writable UTF-16 buffer of `buf.len()` elements.
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let resolved = if len == 0 {
        None
    } else if len < buf.len() {
        String::from_utf16(&buf[..len]).ok()
    } else {
        buf.resize(len + 1, 0);
        // SAFETY: `buf` is resized to hold the full path plus NUL terminator.
        let len2 = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if len2 > 0 && len2 < buf.len() {
            String::from_utf16(&buf[..len2]).ok()
        } else {
            None
        }
    };
    sanitize_windows_trusted_root(resolved.as_deref(), r"C:\Windows\System32")
}

#[cfg(windows)]
fn resolve_windows_program_files_dir() -> String {
    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }
    // FOLDERID_ProgramFiles = {905E63B6-C1BF-494E-B29C-65B732D3D21A}
    const FOLDERID_PROGRAM_FILES: Guid = Guid {
        data1: 0x905E_63B6,
        data2: 0xC1BF,
        data3: 0x494E,
        data4: [0xB2, 0x9C, 0x65, 0xB7, 0x32, 0xD3, 0xD2, 0x1A],
    };
    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dw_flags: u32,
            h_token: *mut core::ffi::c_void,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(pv: *mut core::ffi::c_void);
    }
    let mut wide_ptr: *mut u16 = core::ptr::null_mut();
    // SAFETY: `FOLDERID_PROGRAM_FILES` is a valid KNOWNFOLDERID and `wide_ptr` receives
    // a COM-allocated NUL-terminated UTF-16 string freed via `CoTaskMemFree`.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_PROGRAM_FILES,
            0,
            core::ptr::null_mut(),
            &mut wide_ptr,
        )
    };
    let resolved = if hr >= 0 && !wide_ptr.is_null() {
        let mut len = 0usize;
        // SAFETY: `wide_ptr` is NUL-terminated by Win32; cap scan at 32768 UTF-16 units.
        while len < 32_768 && unsafe { *wide_ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { core::slice::from_raw_parts(wide_ptr, len) };
        let s = String::from_utf16(slice).ok();
        // SAFETY: `wide_ptr` was allocated by `SHGetKnownFolderPath`.
        unsafe { CoTaskMemFree(wide_ptr.cast()) };
        s
    } else {
        if !wide_ptr.is_null() {
            unsafe { CoTaskMemFree(wide_ptr.cast()) };
        }
        None
    };
    sanitize_windows_trusted_root(resolved.as_deref(), r"C:\Program Files")
}

impl NvmlWrapper {
    /// Checks PCI runtime power status BEFORE invoking the native shared-library loader
    /// (`C13` / `ADR-04`, `UCC-14`). Fails closed with `NoGpuFound` when no NVIDIA PCI
    /// devices are enumerated and `GpuSuspended` when none are proven awake (`active`).
    pub fn check_pre_load_power_guard(power_guard: &NvidiaPowerGuard) -> Result<(), NvmlError> {
        if let Some(probe_res) = power_guard.probe_windows_gpus() {
            return match probe_res {
                Ok(entries) if entries.is_empty() => Err(NvmlError::NoGpuFound),
                Ok(entries) if entries.iter().any(|e| e.status.is_awake()) => Ok(()),
                Ok(_) | Err(_) => Err(NvmlError::GpuSuspended),
            };
        }
        let devices = power_guard.find_nvidia_devices()?;
        if devices.is_empty() {
            return Err(NvmlError::NoGpuFound);
        }
        if devices
            .into_iter()
            .any(|mut dev| NvidiaPowerGuard::get_runtime_status_in_place(&mut dev).is_awake())
        {
            Ok(())
        } else {
            Err(NvmlError::GpuSuspended)
        }
    }

    #[cfg(unix)]
    fn new_with_loader<F>(power_guard: NvidiaPowerGuard, load_lib: F) -> Result<Self, NvmlError>
    where
        F: FnOnce() -> Result<Library, libloading::Error>,
    {
        Self::check_pre_load_power_guard(&power_guard)?;
        let lib = load_lib()?;
        Self::from_library(power_guard, lib, None)
    }

    /// Attempts to load `libnvidia-ml.so.1`/`libnvidia-ml.so` (Unix) or `nvml.dll` (Windows)
    pub fn new(power_guard: NvidiaPowerGuard) -> Result<Self, NvmlError> {
        #[cfg(unix)]
        {
            Self::check_pre_load_power_guard(&power_guard)?;
            let lib = unsafe {
                Library::new("libnvidia-ml.so.1").or_else(|_| Library::new("libnvidia-ml.so"))
            }?;
            Self::from_library(
                power_guard,
                lib,
                Some(PathBuf::from("libnvidia-api.so.1")),
            )
        }
        #[cfg(windows)]
        {
            Self::check_pre_load_power_guard(&power_guard)?;

            const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
            const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

            let sys32_dir = resolve_windows_system32_dir();
            let prog_files_dir = resolve_windows_program_files_dir();
            let candidates = [
                (
                    format!(r"{sys32_dir}\nvml.dll"),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                ),
                (
                    format!(r"{prog_files_dir}\NVIDIA Corporation\NVSMI\nvml.dll"),
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                ),
            ];
            let mut last_err: Option<libloading::Error> = None;
            let mut loaded: Option<Library> = None;
            for (candidate, flags) in &candidates {
                match unsafe {
                    libloading::os::windows::Library::load_with_flags(candidate, *flags)
                        .map(Library::from)
                } {
                    Ok(lib) => {
                        loaded = Some(lib);
                        break;
                    }
                    Err(err) => {
                        last_err = Some(err);
                    }
                }
            }
            let lib = match loaded {
                Some(lib) => lib,
                None => match last_err {
                    Some(err) => return Err(NvmlError::LibraryLoad(err)),
                    None => return Err(NvmlError::NoGpuFound),
                },
            };
            let nvapi_path = PathBuf::from(format!(r"{sys32_dir}\nvapi64.dll"));
            Self::from_library(power_guard, lib, Some(nvapi_path))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = power_guard;
            Err(NvmlError::NoGpuFound)
        }
    }

    /// Loads NVML symbols from an explicit shared-library path without touching host `libnvidia-ml.so.1` or `nvapi64.dll`.
    ///
    /// # Safety
    /// `library_path` must point to a trusted shared library whose exported NVML symbols match the
    /// C ABI signatures resolved by this crate and whose native constructors (`DT_INIT`/`DllMain`)
    /// are safe to execute.
    #[doc(hidden)]
    pub unsafe fn with_library_path(
        power_guard: NvidiaPowerGuard,
        library_path: impl AsRef<Path>,
    ) -> Result<Self, NvmlError> {
        unsafe { Self::with_library_paths(power_guard, library_path, None) }
    }

    /// Loads NVML and an optional NvAPI shared library from explicit paths (for isolated tests).
    ///
    /// # Safety
    /// `nvml_library_path` (and `nvapi_library_path`, if `Some`) must point to trusted shared
    /// libraries whose exported NVML/NvAPI symbols match the C ABI signatures resolved by this crate
    /// and whose native constructors (`DT_INIT`/`DllMain`) are safe to execute.
    pub unsafe fn with_library_paths(
        power_guard: NvidiaPowerGuard,
        nvml_library_path: impl AsRef<Path>,
        nvapi_library_path: Option<&Path>,
    ) -> Result<Self, NvmlError> {
        let lib = unsafe { Library::new(nvml_library_path.as_ref())? };
        Self::from_library(power_guard, lib, nvapi_library_path.map(Path::to_path_buf))
    }

    fn from_library(
        power_guard: NvidiaPowerGuard,
        lib: Library,
        nvapi_path: Option<PathBuf>,
    ) -> Result<Self, NvmlError> {
        unsafe {
            let fn_init: unsafe extern "C" fn() -> c_uint = *lib.get(b"nvmlInit_v2")?;
            let fn_shutdown: unsafe extern "C" fn() -> c_uint = *lib.get(b"nvmlShutdown")?;
            let fn_device_get_count: unsafe extern "C" fn(*mut c_uint) -> c_uint =
                *lib.get(b"nvmlDeviceGetCount_v2")?;
            let fn_device_get_handle_by_index: unsafe extern "C" fn(
                c_uint,
                *mut *mut c_void,
            ) -> c_uint = *lib.get(b"nvmlDeviceGetHandleByIndex_v2")?;
            let fn_device_get_handle_by_pci_bus_id: Option<
                unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_uint,
            > = lib
                .get(b"nvmlDeviceGetHandleByPciBusId_v2")
                .or_else(|_| lib.get(b"nvmlDeviceGetHandleByPciBusId"))
                .ok()
                .map(|s| *s);
            let fn_device_get_name: unsafe extern "C" fn(
                *mut c_void,
                *mut c_char,
                c_uint,
            ) -> c_uint = *lib.get(b"nvmlDeviceGetName")?;
            let fn_device_get_temperature: unsafe extern "C" fn(
                *mut c_void,
                c_uint,
                *mut c_uint,
            ) -> c_uint = *lib.get(b"nvmlDeviceGetTemperature")?;
            let fn_device_get_power_usage: unsafe extern "C" fn(
                *mut c_void,
                *mut c_uint,
            ) -> c_uint = *lib.get(b"nvmlDeviceGetPowerUsage")?;
            let fn_device_get_enforced_power_limit: unsafe extern "C" fn(
                *mut c_void,
                *mut c_uint,
            ) -> c_uint = *lib.get(b"nvmlDeviceGetEnforcedPowerLimit")?;
            let fn_device_get_power_management_limit_constraints: unsafe extern "C" fn(
                *mut c_void,
                *mut c_uint,
                *mut c_uint,
            )
                -> c_uint = *lib.get(b"nvmlDeviceGetPowerManagementLimitConstraints")?;
            let fn_device_get_power_management_default_limit = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint>(
                    b"nvmlDeviceGetPowerManagementDefaultLimit",
                )
                .ok()
                .map(|s| *s);
            let fn_device_get_power_management_limit = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint>(
                    b"nvmlDeviceGetPowerManagementLimit",
                )
                .ok()
                .map(|s| *s);
            let fn_device_set_power_management_limit: unsafe extern "C" fn(
                *mut c_void,
                c_uint,
            ) -> c_uint = *lib.get(b"nvmlDeviceSetPowerManagementLimit")?;
            let fn_device_get_utilization_rates: unsafe extern "C" fn(
                *mut c_void,
                *mut NvmlUtilization,
            ) -> c_uint = *lib.get(b"nvmlDeviceGetUtilizationRates")?;
            let fn_device_get_memory_info_v1 = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> c_uint>(
                    b"nvmlDeviceGetMemoryInfo",
                )
                .ok()
                .map(|s| *s);
            let fn_device_get_memory_info_v2 = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut NvmlMemoryV2) -> c_uint>(
                    b"nvmlDeviceGetMemoryInfo_v2",
                )
                .ok()
                .map(|s| *s);
            if fn_device_get_memory_info_v1.is_none() && fn_device_get_memory_info_v2.is_none() {
                let _: unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> c_uint =
                    *lib.get(b"nvmlDeviceGetMemoryInfo")?;
            }

            let fn_device_get_clock_info = lib
                .get::<unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_uint>(
                    b"nvmlDeviceGetClockInfo",
                )
                .ok()
                .map(|s| *s);
            let fn_device_get_max_clock_info = lib
                .get::<unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_uint>(
                    b"nvmlDeviceGetMaxClockInfo",
                )
                .ok()
                .map(|s| *s);
            let fn_device_get_performance_state = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint>(
                    b"nvmlDeviceGetPerformanceState",
                )
                .ok()
                .map(|s| *s);
            let fn_device_get_current_clocks_throttle_reasons = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut u64) -> c_uint>(
                    b"nvmlDeviceGetCurrentClocksThrottleReasons",
                )
                .ok()
                .map(|s| *s);
            let fn_device_get_encoder_utilization = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut c_uint) -> c_uint>(
                    b"nvmlDeviceGetEncoderUtilization",
                )
                .ok()
                .map(|s| *s);
            let fn_device_get_decoder_utilization = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut c_uint) -> c_uint>(
                    b"nvmlDeviceGetDecoderUtilization",
                )
                .ok()
                .map(|s| *s);
            let fn_device_get_clock_offsets = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut NvmlClockOffset) -> c_uint>(
                    b"nvmlDeviceGetClockOffsets",
                )
                .ok()
                .map(|s| *s);
            let fn_device_set_clock_offsets = lib
                .get::<unsafe extern "C" fn(*mut c_void, *const NvmlClockOffset) -> c_uint>(
                    b"nvmlDeviceSetClockOffsets",
                )
                .ok()
                .map(|s| *s);
            let fn_device_get_gpc_clk_vf_offset = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut i32) -> c_uint>(
                    b"nvmlDeviceGetGpcClkVfOffset",
                )
                .ok()
                .map(|s| *s);
            let fn_device_set_gpc_clk_vf_offset = lib
                .get::<unsafe extern "C" fn(*mut c_void, i32) -> c_uint>(
                    b"nvmlDeviceSetGpcClkVfOffset",
                )
                .ok()
                .map(|s| *s);
            let fn_device_get_mem_clk_vf_offset = lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut i32) -> c_uint>(
                    b"nvmlDeviceGetMemClkVfOffset",
                )
                .ok()
                .map(|s| *s);
            let fn_device_set_mem_clk_vf_offset = lib
                .get::<unsafe extern "C" fn(*mut c_void, i32) -> c_uint>(
                    b"nvmlDeviceSetMemClkVfOffset",
                )
                .ok()
                .map(|s| *s);
            let fn_device_set_gpu_locked_clocks = lib
                .get::<unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_uint>(
                    b"nvmlDeviceSetGpuLockedClocks",
                )
                .ok()
                .map(|s| *s);
            let fn_device_reset_gpu_locked_clocks = lib
                .get::<unsafe extern "C" fn(*mut c_void) -> c_uint>(
                    b"nvmlDeviceResetGpuLockedClocks",
                )
                .ok()
                .map(|s| *s);

            let init_ok = AtomicBool::new(false);
            let device_count = AtomicU32::new(0);
            let nvapi_available = AtomicBool::new(nvapi_path.is_some());

            // Strict D3cold guard: nvmlInit_v2() is lazy (it does not enumerate devices),
            // so on BDF-capable drivers we can initialize whenever at least one NVIDIA GPU
            // is awake, while only calling nvmlDeviceGetCount_v2() when ALL siblings are
            // awake (ADR-04). Do NOT use NVML_INIT_FLAG_NO_ATTACH because real NVIDIA drivers
            // report count=0 and NVML_ERROR_NOT_FOUND for all BDFs under that flag.
            let is_bdf_capable = fn_device_get_handle_by_pci_bus_id.is_some();
            let (initial_bdfs, all_awake, any_awake) =
                if let Some(probe_res) = power_guard.probe_windows_gpus() {
                    // F-15 / ADR-04: strictly fail-closed on Windows D3cold probe errors, empty
                    // lists, or any non-D0 state — NEVER bypass D3cold with all_awake = true.
                    match probe_res {
                        Ok(entries) if !entries.is_empty() => {
                            let bdfs: Vec<String> =
                                entries.iter().map(|e| e.bdf.to_ascii_lowercase()).collect();
                            let any = entries.iter().any(|e| e.status.is_awake());
                            let all = entries.iter().all(|e| e.status.is_awake());
                            (bdfs, all, any)
                        }
                        Ok(_) | Err(_) => (Vec::new(), false, false),
                    }
                } else {
                    let devices = power_guard.find_nvidia_devices().unwrap_or_default();
                    let bdfs: Vec<String> = devices
                        .iter()
                        .filter_map(|p| {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .map(str::to_ascii_lowercase)
                        })
                        .collect();
                    let mut all = !devices.is_empty();
                    let mut any = false;
                    for mut dev in devices {
                        if NvidiaPowerGuard::get_runtime_status_in_place(&mut dev).is_awake() {
                            any = true;
                        } else {
                            all = false;
                            if !is_bdf_capable {
                                break;
                            }
                        }
                    }
                    (bdfs, all, any)
                };
            if (all_awake || (is_bdf_capable && any_awake)) && fn_init() == NVML_SUCCESS {
                init_ok.store(true, Ordering::SeqCst);
                if all_awake {
                    let mut count: c_uint = 0;
                    if fn_device_get_count(&mut count) == NVML_SUCCESS && count > 0 {
                        device_count.store(count, Ordering::SeqCst);
                    }
                }
            }

            Ok(Self {
                _lib: lib,
                init_ok,
                session_lock: RwLock::new(()),
                device_count,
                power_guard,
                nvapi_available,
                memory_v2_unsupported: AtomicBool::new(false),
                nvapi: Mutex::new(NvApiState::new(nvapi_path, &initial_bdfs)),
                static_metadata: Mutex::new(HashMap::new()),
                static_metadata_epoch: AtomicU64::new(0),
                fn_init,
                fn_shutdown,
                fn_device_get_count,
                fn_device_get_handle_by_index,
                fn_device_get_handle_by_pci_bus_id,
                fn_device_get_name,
                fn_device_get_temperature,
                fn_device_get_power_usage,
                fn_device_get_enforced_power_limit,
                fn_device_get_power_management_limit_constraints,
                fn_device_get_power_management_default_limit,
                fn_device_get_power_management_limit,
                fn_device_set_power_management_limit,
                fn_device_get_utilization_rates,
                fn_device_get_memory_info_v1,
                fn_device_get_memory_info_v2,
                fn_device_get_clock_info,
                fn_device_get_max_clock_info,
                fn_device_get_performance_state,
                fn_device_get_current_clocks_throttle_reasons,
                fn_device_get_encoder_utilization,
                fn_device_get_decoder_utilization,
                fn_device_get_clock_offsets,
                fn_device_set_clock_offsets,
                fn_device_get_gpc_clk_vf_offset,
                fn_device_set_gpc_clk_vf_offset,
                fn_device_get_mem_clk_vf_offset,
                fn_device_set_mem_clk_vf_offset,
                fn_device_set_gpu_locked_clocks,
                fn_device_reset_gpu_locked_clocks,
            })
        }
    }

    pub fn device_count(&self) -> u32 {
        self.device_count.load(Ordering::SeqCst)
    }

    fn resolve_active_device_path(&self, sysfs_idx: u32) -> Result<PathBuf, NvmlError> {
        if let Some(probe_res) = self.power_guard.probe_windows_gpus() {
            let entries = probe_res.map_err(|_| NvmlError::GpuSuspended)?;
            let idx = sysfs_idx as usize;
            let entry = entries.get(idx).ok_or(NvmlError::NoGpuFound)?;
            if !entry.status.is_awake() {
                return Err(NvmlError::GpuSuspended);
            }
            if !is_valid_bdf_component(&entry.bdf) {
                return Err(NvmlError::GpuSuspended);
            }
            if self.fn_device_get_handle_by_pci_bus_id.is_none() && entries.len() > 1 {
                let any_suspended = entries.iter().any(|e| !e.status.is_awake());
                return Err(if any_suspended {
                    NvmlError::GpuSuspended
                } else {
                    NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)
                });
            }
            return Ok(PathBuf::from(&entry.bdf));
        }
        let mut devices = self.power_guard.find_nvidia_devices()?;
        let idx = sysfs_idx as usize;
        let dev_path = devices.get(idx).ok_or(NvmlError::NoGpuFound)?;
        if !self.power_guard.get_runtime_status(dev_path).is_awake() {
            return Err(NvmlError::GpuSuspended);
        }
        if self.fn_device_get_handle_by_pci_bus_id.is_none() {
            self.check_index_only_single_device_from_list(&devices, dev_path)?;
        }
        Ok(devices.swap_remove(idx))
    }

    fn resolve_active_device_by_bdf(&self, bdf: &str) -> Result<PathBuf, NvmlError> {
        if let Some(probe_res) = self.power_guard.probe_windows_gpus() {
            if !is_valid_bdf_component(bdf) {
                return Err(NvmlError::NoGpuFound);
            }
            let entries = probe_res.map_err(|_| NvmlError::GpuSuspended)?;
            let entry = entries
                .iter()
                .find(|e| e.bdf.eq_ignore_ascii_case(bdf))
                .ok_or(NvmlError::NoGpuFound)?;
            if !entry.status.is_awake() {
                return Err(NvmlError::GpuSuspended);
            }
            return Ok(PathBuf::from(&entry.bdf));
        }
        let mut dev_path = self
            .power_guard
            .resolve_nvidia_device_by_bdf(bdf)
            .ok_or(NvmlError::NoGpuFound)?;
        if !NvidiaPowerGuard::get_runtime_status_in_place(&mut dev_path).is_awake() {
            return Err(NvmlError::GpuSuspended);
        }
        Ok(dev_path)
    }

    fn check_index_only_single_device_from_list(
        &self,
        devices: &[PathBuf],
        dev_path: &Path,
    ) -> Result<(), NvmlError> {
        if devices.len() > 1 {
            let any_suspended = devices
                .iter()
                .any(|d| !self.power_guard.get_runtime_status(d).is_awake());
            return Err(if any_suspended {
                NvmlError::GpuSuspended
            } else {
                NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)
            });
        }
        if devices.len() != 1 || devices[0] != dev_path {
            return Err(NvmlError::NoGpuFound);
        }
        Ok(())
    }

    fn check_index_only_single_device(&self, dev_path: &Path) -> Result<(), NvmlError> {
        if let Some(probe_res) = self.power_guard.probe_windows_gpus() {
            let entries = probe_res.map_err(|_| NvmlError::GpuSuspended)?;
            if entries.len() > 1 {
                let any_suspended = entries.iter().any(|e| !e.status.is_awake());
                return Err(if any_suspended {
                    NvmlError::GpuSuspended
                } else {
                    NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED)
                });
            }
            let target_bdf = dev_path.file_name().and_then(|n| n.to_str());
            if entries.len() != 1
                || target_bdf.is_none_or(|b| !entries[0].bdf.eq_ignore_ascii_case(b))
            {
                return Err(NvmlError::NoGpuFound);
            }
            if !entries[0].status.is_awake() {
                return Err(NvmlError::GpuSuspended);
            }
            return Ok(());
        }
        let devices = self.power_guard.find_nvidia_devices()?;
        self.check_index_only_single_device_from_list(&devices, dev_path)
    }

    fn reset_nvml_session_locked(&self, _guard: &std::sync::RwLockWriteGuard<'_, ()>) {
        self.static_metadata
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.memory_v2_unsupported.store(false, Ordering::Release);
        self.device_count.store(0, Ordering::SeqCst);
        if self.init_ok.swap(false, Ordering::SeqCst) {
            unsafe {
                let _ = (self.fn_shutdown)();
            }
        }
        let mut nvapi = self.nvapi.lock().unwrap_or_else(|e| e.into_inner());
        nvapi.reset_session();
        self.nvapi_available
            .store(nvapi.library_path.is_some(), Ordering::Release);
    }

    fn reset_nvml_session(&self) {
        let guard = self.session_lock.write().unwrap_or_else(|e| e.into_inner());
        self.reset_nvml_session_locked(&guard);
    }

    pub(crate) fn handle_fatal_nvml_error(
        &self,
        session_guard: RwLockReadGuard<'_, ()>,
        code: c_uint,
    ) -> NvmlError {
        drop(session_guard);
        self.reset_nvml_session();
        NvmlError::NvmlCall(code)
    }

    fn ensure_active_and_initialized_for_path(
        &self,
        dev_path: &Path,
        mut index_only_verified: bool,
    ) -> Result<RwLockReadGuard<'_, ()>, NvmlError> {
        let is_bdf_capable = self.fn_device_get_handle_by_pci_bus_id.is_some();

        const MAX_INIT_ATTEMPTS: usize = 4;
        for _ in 0..MAX_INIT_ATTEMPTS {
            {
                let read_guard = self.session_lock.read().unwrap_or_else(|e| e.into_inner());
                if self.init_ok.load(Ordering::SeqCst)
                    && (is_bdf_capable || self.device_count.load(Ordering::SeqCst) > 0)
                {
                    if !is_bdf_capable && !index_only_verified {
                        self.check_index_only_single_device(dev_path)?;
                    }
                    return Ok(read_guard);
                }
            }

            let write_guard = self.session_lock.write().unwrap_or_else(|e| e.into_inner());

            if !self.power_guard.is_path_awake(dev_path) {
                return Err(NvmlError::GpuSuspended);
            }
            if !is_bdf_capable && !index_only_verified {
                self.check_index_only_single_device(dev_path)?;
                index_only_verified = true;
            }

            if !self.init_ok.load(Ordering::SeqCst) {
                if !is_bdf_capable && !self.power_guard.are_all_dgpus_awake() {
                    return Err(NvmlError::GpuSuspended);
                }
                let ret = unsafe { (self.fn_init)() };
                if ret != NVML_SUCCESS {
                    return Err(NvmlError::NvmlCall(ret));
                }
                self.init_ok.store(true, Ordering::SeqCst);
            }

            if self.device_count.load(Ordering::SeqCst) == 0 {
                if self.power_guard.are_all_dgpus_awake() {
                    unsafe {
                        let mut count: c_uint = 0;
                        let count_ret = (self.fn_device_get_count)(&mut count);
                        if count_ret == NVML_SUCCESS && count > 0 {
                            self.device_count.store(count, Ordering::SeqCst);
                        } else if count_ret != NVML_SUCCESS {
                            if is_fatal_nvml_error(count_ret) {
                                self.reset_nvml_session_locked(&write_guard);
                            }
                            return Err(NvmlError::NvmlCall(count_ret));
                        } else {
                            return Err(NvmlError::NoGpuFound);
                        }
                    }
                } else if !is_bdf_capable {
                    return Err(NvmlError::GpuSuspended);
                }
            }
            drop(write_guard);
        }
        Err(NvmlError::NvmlCall(NVML_ERROR_UNKNOWN))
    }

    /// Resolves an NVML handle for the already-pinned and awake sysfs PCI device path (`W1-08`).
    ///
    /// - BDF-capable drivers bind directly to `dev_path`'s BDF without re-indexing sysfs,
    ///   preventing concurrent hotplug of a lower-BDF GPU from hijacking the selected card.
    /// - Index-only drivers rely on the caller having already verified single-device ownership
    ///   via `ensure_active_and_initialized_for_path`.
    fn get_device_handle_for_path<'a>(
        &'a self,
        dev_path: &Path,
        session_guard: RwLockReadGuard<'a, ()>,
    ) -> Result<(RwLockReadGuard<'a, ()>, *mut c_void), NvmlError> {
        if let Some(fn_by_pci) = self.fn_device_get_handle_by_pci_bus_id {
            let bdf_os = dev_path.file_name().ok_or(NvmlError::NoGpuFound)?;
            let bdf_str = bdf_os.to_str().ok_or(NvmlError::NoGpuFound)?;
            let bdf_bytes = bdf_str.as_bytes();
            if bdf_bytes.contains(&0) {
                return Err(NvmlError::NoGpuFound);
            }
            let mut handle: *mut c_void = std::ptr::null_mut();
            let ret = if bdf_bytes.len() < 64 {
                let mut stack_buf = [0u8; 64];
                stack_buf[..bdf_bytes.len()].copy_from_slice(bdf_bytes);
                unsafe { fn_by_pci(stack_buf.as_ptr().cast::<c_char>(), &mut handle) }
            } else {
                let c_bdf = CString::new(bdf_str).map_err(|_| NvmlError::NoGpuFound)?;
                unsafe { fn_by_pci(c_bdf.as_ptr(), &mut handle) }
            };
            if ret != NVML_SUCCESS {
                if is_fatal_nvml_error(ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, ret));
                }
                return Err(NvmlError::NvmlCall(ret));
            }
            if handle.is_null() {
                return Err(NvmlError::NoGpuFound);
            }
            return Ok((session_guard, handle));
        }

        let mut live_count: c_uint = 0;
        let count_ret = unsafe { (self.fn_device_get_count)(&mut live_count) };
        if count_ret != NVML_SUCCESS {
            if is_fatal_nvml_error(count_ret) {
                return Err(self.handle_fatal_nvml_error(session_guard, count_ret));
            }
            return Err(NvmlError::NvmlCall(count_ret));
        }
        self.device_count.store(live_count, Ordering::SeqCst);
        if live_count != 1 {
            return Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED));
        }

        unsafe {
            let mut handle: *mut c_void = std::ptr::null_mut();
            let ret = (self.fn_device_get_handle_by_index)(0, &mut handle);
            if ret != NVML_SUCCESS {
                if is_fatal_nvml_error(ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, ret));
                }
                return Err(NvmlError::NvmlCall(ret));
            }
            if handle.is_null() {
                return Err(NvmlError::NoGpuFound);
            }
            Ok((session_guard, handle))
        }
    }

    fn resolve_pinned_handle_and_bdf_by_index(
        &self,
        index: u32,
    ) -> Result<(RwLockReadGuard<'_, ()>, *mut c_void, String), NvmlError> {
        let dev_path = self.resolve_active_device_path(index)?;
        let bdf = dev_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(NvmlError::NoGpuFound)?
            .to_string();
        let session_guard = self.ensure_active_and_initialized_for_path(&dev_path, true)?;
        let (session_guard, handle) = self.get_device_handle_for_path(&dev_path, session_guard)?;
        Ok((session_guard, handle, bdf))
    }

    pub(crate) fn resolve_pinned_handle_by_index(
        &self,
        index: u32,
    ) -> Result<(RwLockReadGuard<'_, ()>, *mut c_void), NvmlError> {
        self.resolve_pinned_handle_and_bdf_by_index(index)
            .map(|(session_guard, handle, _)| (session_guard, handle))
    }

    pub(crate) fn resolve_pinned_handle_and_bdf_by_index_pub(
        &self,
        index: u32,
    ) -> Result<(RwLockReadGuard<'_, ()>, *mut c_void, String), NvmlError> {
        self.resolve_pinned_handle_and_bdf_by_index(index)
    }

    pub(crate) fn resolve_pinned_handle_by_bdf(
        &self,
        bdf: &str,
    ) -> Result<(RwLockReadGuard<'_, ()>, *mut c_void), NvmlError> {
        let dev_path = self.resolve_active_device_by_bdf(bdf)?;
        let session_guard = self.ensure_active_and_initialized_for_path(&dev_path, false)?;
        self.get_device_handle_for_path(&dev_path, session_guard)
    }

    /// Query minimum and maximum power limits in milliwatts
    pub fn get_power_limit_constraints(&self, index: u32) -> Result<(u32, u32), NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_index(index)?;

        unsafe {
            let mut min_mw: c_uint = 0;
            let mut max_mw: c_uint = 0;
            let ret = (self.fn_device_get_power_management_limit_constraints)(
                handle,
                &mut min_mw,
                &mut max_mw,
            );
            if ret != NVML_SUCCESS {
                if is_fatal_nvml_error(ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, ret));
                }
                return Err(NvmlError::NvmlCall(ret));
            }
            Ok((min_mw, max_mw))
        }
    }

    /// Read telemetry for a GPU index, strictly respecting D3cold guard and pinned BDF identity.
    pub fn get_telemetry(&self, index: u32) -> Result<NvmlTelemetry, NvmlError> {
        let (session_guard, handle, bdf) = self.resolve_pinned_handle_and_bdf_by_index(index)?;
        self.read_telemetry_for_handle(session_guard, handle, &bdf)
    }

    /// Read telemetry for a specific PCI BDF (e.g. `"0000:02:00.0"`), strictly guarded.
    pub fn get_telemetry_by_bdf(&self, bdf: &str) -> Result<NvmlTelemetry, NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_bdf(bdf)?;
        self.read_telemetry_for_handle(session_guard, handle, bdf)
    }

    /// Read Option-typed telemetry for GPU `index` without turning getter errors into zero (`HW-08`).
    pub fn get_telemetry_snapshot(&self, index: u32) -> Result<NvmlTelemetrySnapshot, NvmlError> {
        let (session_guard, handle, bdf) = self.resolve_pinned_handle_and_bdf_by_index(index)?;
        self.read_telemetry_snapshot_for_handle(session_guard, handle, &bdf)
    }

    /// Read Option-typed telemetry for an explicit PCI BDF without turning getter errors into zero.
    pub fn get_telemetry_snapshot_by_bdf(
        &self,
        bdf: &str,
    ) -> Result<NvmlTelemetrySnapshot, NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_bdf(bdf)?;
        self.read_telemetry_snapshot_for_handle(session_guard, handle, bdf)
    }

    unsafe fn read_memory_info(&self, handle: *mut c_void) -> Result<NvmlMemory, c_uint> {
        if let Some(f2) = self
            .fn_device_get_memory_info_v2
            .filter(|_| !self.memory_v2_unsupported.load(Ordering::Acquire))
        {
            let mut mem_v2 = NvmlMemoryV2 {
                version: NVML_MEMORY_V2,
                ..Default::default()
            };
            let ret2 = unsafe { f2(handle, &mut mem_v2) };
            if ret2 == NVML_SUCCESS {
                return Ok(NvmlMemory {
                    total: mem_v2.total,
                    free: mem_v2.free,
                    used: mem_v2.used,
                });
            }
            if is_fatal_nvml_error(ret2) {
                return Err(ret2);
            }
            if ret2 == NVML_ERROR_NOT_SUPPORTED && self.fn_device_get_memory_info_v1.is_some() {
                self.memory_v2_unsupported.store(true, Ordering::Release);
            }
            if let Some(f1) = self.fn_device_get_memory_info_v1 {
                let mut mem_v1 = NvmlMemory::default();
                let ret1 = unsafe { f1(handle, &mut mem_v1) };
                if ret1 == NVML_SUCCESS {
                    return Ok(mem_v1);
                }
                return Err(ret1);
            }
            return Err(ret2);
        }

        if let Some(f1) = self.fn_device_get_memory_info_v1 {
            let mut mem_v1 = NvmlMemory::default();
            let ret1 = unsafe { f1(handle, &mut mem_v1) };
            if ret1 == NVML_SUCCESS {
                return Ok(mem_v1);
            }
            return Err(ret1);
        }

        Err(NVML_ERROR_NOT_SUPPORTED)
    }

    /// Clears all cached per-BDF static NVML metadata (power limits, default TGP, max clocks).
    ///
    /// Call after EC profile transitions, `PWUP` changes, system resume, or VBIOS/power-table reloads
    /// so subsequent telemetry reads re-query live NVML limits.
    pub fn invalidate_static_metadata_cache(&self) {
        let mut cache = self
            .static_metadata
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.static_metadata_epoch.fetch_add(1, Ordering::AcqRel);
        cache.clear();
    }

    /// Clears cached static NVML metadata for a single PCI BDF (e.g. `"0000:01:00.0"`).
    pub fn invalidate_static_metadata_for_bdf(&self, bdf: &str) {
        let bdf_key: std::borrow::Cow<'_, str> = if bdf.bytes().any(|b| b.is_ascii_uppercase()) {
            std::borrow::Cow::Owned(bdf.to_ascii_lowercase())
        } else {
            std::borrow::Cow::Borrowed(bdf)
        };
        let mut cache = self
            .static_metadata
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.static_metadata_epoch.fetch_add(1, Ordering::AcqRel);
        cache.remove(bdf_key.as_ref());
    }

    unsafe fn resolve_static_metadata(
        &self,
        handle: *mut c_void,
        target_bdf: &str,
        last_err: &mut Option<c_uint>,
    ) -> Result<StaticDeviceMetadata, c_uint> {
        let bdf_key: std::borrow::Cow<'_, str> =
            if target_bdf.bytes().any(|b| b.is_ascii_uppercase()) {
                std::borrow::Cow::Owned(target_bdf.to_ascii_lowercase())
            } else {
                std::borrow::Cow::Borrowed(target_bdf)
            };
        let (existing, epoch) = {
            let cache = self
                .static_metadata
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (
                cache.get(bdf_key.as_ref()).cloned(),
                self.static_metadata_epoch.load(Ordering::Acquire),
            )
        };

        let (
            existing_name,
            existing_max_power_limit_mw,
            existing_default_power_limit_mw,
            existing_max_core_clock_mhz,
        ) = match existing {
            Some(meta)
                if meta.name.is_some()
                    && meta.max_power_limit_mw.is_some()
                    && meta.default_power_limit_mw.is_some()
                    && meta.max_core_clock_mhz.is_some() =>
            {
                return Ok(meta);
            }
            Some(meta) => (
                meta.name,
                meta.max_power_limit_mw,
                meta.default_power_limit_mw,
                meta.max_core_clock_mhz,
            ),
            None => (None, None, None, None),
        };

        let name = if let Some(cached) = existing_name {
            Some(cached)
        } else {
            let mut name_buf = [0 as c_char; 256];
            let name_ret = unsafe { (self.fn_device_get_name)(handle, name_buf.as_mut_ptr(), 256) };
            name_buf[255] = 0;
            if name_ret == NVML_SUCCESS {
                let val = unsafe { CStr::from_ptr(name_buf.as_ptr()) }
                    .to_str()
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
                Some(val)
            } else {
                if is_fatal_nvml_error(name_ret) {
                    return Err(name_ret);
                }
                *last_err = Some(name_ret);
                (name_ret == NVML_ERROR_NOT_SUPPORTED).then_some(None)
            }
        };

        let max_power_limit_mw = if let Some(cached) = existing_max_power_limit_mw {
            Some(cached)
        } else {
            let mut min_mw: c_uint = 0;
            let mut max_mw: c_uint = 0;
            let constr_ret = unsafe {
                (self.fn_device_get_power_management_limit_constraints)(
                    handle,
                    &mut min_mw,
                    &mut max_mw,
                )
            };
            if constr_ret == NVML_SUCCESS {
                Some((max_mw > 0).then_some(max_mw))
            } else {
                if is_fatal_nvml_error(constr_ret) {
                    return Err(constr_ret);
                }
                *last_err = Some(constr_ret);
                (constr_ret == NVML_ERROR_NOT_SUPPORTED).then_some(None)
            }
        };

        let default_power_limit_mw = if let Some(cached) = existing_default_power_limit_mw {
            Some(cached)
        } else if let Some(get_def) = self.fn_device_get_power_management_default_limit {
            let mut def_mw: c_uint = 0;
            let def_ret = unsafe { (get_def)(handle, &mut def_mw) };
            if def_ret == NVML_SUCCESS {
                Some((def_mw > 0).then_some(def_mw))
            } else {
                if is_fatal_nvml_error(def_ret) {
                    return Err(def_ret);
                }
                (def_ret == NVML_ERROR_NOT_SUPPORTED).then_some(None)
            }
        } else {
            Some(None)
        };

        let max_core_clock_mhz = if let Some(cached) = existing_max_core_clock_mhz {
            Some(cached)
        } else if let Some(f) = self.fn_device_get_max_clock_info {
            let mut mhz: c_uint = 0;
            let clk_ret = unsafe { f(handle, NVML_CLOCK_GRAPHICS, &mut mhz) };
            if clk_ret == NVML_SUCCESS {
                Some(Some(mhz))
            } else {
                if is_fatal_nvml_error(clk_ret) {
                    return Err(clk_ret);
                }
                (clk_ret == NVML_ERROR_NOT_SUPPORTED).then_some(None)
            }
        } else {
            Some(None)
        };

        let meta = StaticDeviceMetadata {
            name,
            max_power_limit_mw,
            default_power_limit_mw,
            max_core_clock_mhz,
        };

        let mut cache = self
            .static_metadata
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.static_metadata_epoch.load(Ordering::Acquire) == epoch {
            if meta.name.is_some()
                || meta.max_power_limit_mw.is_some()
                || meta.default_power_limit_mw.is_some()
                || meta.max_core_clock_mhz.is_some()
            {
                cache.insert(bdf_key.into_owned(), meta.clone());
            } else {
                cache.remove(bdf_key.as_ref());
            }
        }
        Ok(meta)
    }

    fn read_telemetry_snapshot_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        target_bdf: &str,
    ) -> Result<NvmlTelemetrySnapshot, NvmlError> {
        unsafe {
            let mut last_err: Option<c_uint> = None;

            let static_meta = match self.resolve_static_metadata(handle, target_bdf, &mut last_err)
            {
                Ok(meta) => meta,
                Err(fatal_ret) => {
                    return Err(self.handle_fatal_nvml_error(session_guard, fatal_ret));
                }
            };
            let name = static_meta.name.flatten();
            let max_power_limit_mw = static_meta.max_power_limit_mw.flatten();
            let default_power_limit_mw = static_meta.default_power_limit_mw.flatten();
            let max_core_clock_mhz = static_meta.max_core_clock_mhz.flatten();

            let mut temp: c_uint = 0;
            let temp_ret =
                (self.fn_device_get_temperature)(handle, NVML_TEMPERATURE_GPU, &mut temp);
            let temperature_c = if temp_ret == NVML_SUCCESS {
                Some(temp)
            } else {
                if is_fatal_nvml_error(temp_ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, temp_ret));
                }
                last_err = Some(temp_ret);
                None
            };

            let mut power_mw: c_uint = 0;
            let power_ret = (self.fn_device_get_power_usage)(handle, &mut power_mw);
            let power_usage_mw = if power_ret == NVML_SUCCESS {
                Some(power_mw)
            } else {
                if is_fatal_nvml_error(power_ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, power_ret));
                }
                last_err = Some(power_ret);
                None
            };

            let mut limit_mw: c_uint = 0;
            let limit_ret = (self.fn_device_get_enforced_power_limit)(handle, &mut limit_mw);
            let enforced_limit_mw = if limit_ret == NVML_SUCCESS {
                Some(limit_mw)
            } else {
                if is_fatal_nvml_error(limit_ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, limit_ret));
                }
                last_err = Some(limit_ret);
                None
            };

            let mut util = NvmlUtilization::default();
            let util_ret = (self.fn_device_get_utilization_rates)(handle, &mut util);
            let utilization = if util_ret == NVML_SUCCESS {
                Some(util)
            } else {
                if is_fatal_nvml_error(util_ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, util_ret));
                }
                last_err = Some(util_ret);
                None
            };

            let memory = match self.read_memory_info(handle) {
                Ok(mem) => Some(mem),
                Err(err) => {
                    if is_fatal_nvml_error(err) {
                        return Err(self.handle_fatal_nvml_error(session_guard, err));
                    }
                    last_err = Some(err);
                    None
                }
            };

            let core_clock_mhz = if let Some(f) = self.fn_device_get_clock_info {
                let mut mhz: c_uint = 0;
                let ret = f(handle, NVML_CLOCK_GRAPHICS, &mut mhz);
                if ret == NVML_SUCCESS {
                    Some(mhz)
                } else {
                    if is_fatal_nvml_error(ret) {
                        return Err(self.handle_fatal_nvml_error(session_guard, ret));
                    }
                    None
                }
            } else {
                None
            };

            let vram_clock_mhz = if let Some(f) = self.fn_device_get_clock_info {
                let mut mhz: c_uint = 0;
                let ret = f(handle, NVML_CLOCK_MEM, &mut mhz);
                if ret == NVML_SUCCESS {
                    Some(mhz)
                } else {
                    if is_fatal_nvml_error(ret) {
                        return Err(self.handle_fatal_nvml_error(session_guard, ret));
                    }
                    None
                }
            } else {
                None
            };

            let perf_limit_reason =
                if let Some(f) = self.fn_device_get_current_clocks_throttle_reasons {
                    let mut reasons: u64 = 0;
                    let ret = f(handle, &mut reasons);
                    if ret == NVML_SUCCESS {
                        Some(format_perf_limit_reason(reasons))
                    } else {
                        if is_fatal_nvml_error(ret) {
                            return Err(self.handle_fatal_nvml_error(session_guard, ret));
                        }
                        None
                    }
                } else {
                    None
                };

            let encoder_util_pct = if let Some(f) = self.fn_device_get_encoder_utilization {
                let mut util: c_uint = 0;
                let mut sample_us: c_uint = 0;
                let ret = f(handle, &mut util, &mut sample_us);
                if ret == NVML_SUCCESS {
                    Some(util)
                } else {
                    if is_fatal_nvml_error(ret) {
                        return Err(self.handle_fatal_nvml_error(session_guard, ret));
                    }
                    None
                }
            } else {
                None
            };

            let decoder_util_pct = if let Some(f) = self.fn_device_get_decoder_utilization {
                let mut util: c_uint = 0;
                let mut sample_us: c_uint = 0;
                let ret = f(handle, &mut util, &mut sample_us);
                if ret == NVML_SUCCESS {
                    Some(util)
                } else {
                    if is_fatal_nvml_error(ret) {
                        return Err(self.handle_fatal_nvml_error(session_guard, ret));
                    }
                    None
                }
            } else {
                None
            };

            let current_pstate = if let Some(f) = self.fn_device_get_performance_state {
                let mut pstate: c_uint = NVML_PSTATE_UNKNOWN;
                let ret = f(handle, &mut pstate);
                if ret == NVML_SUCCESS {
                    (pstate != NVML_PSTATE_UNKNOWN).then_some(pstate)
                } else {
                    if is_fatal_nvml_error(ret) {
                        return Err(self.handle_fatal_nvml_error(session_guard, ret));
                    }
                    None
                }
            } else {
                None
            };

            let (gr_clock_offset_mhz, mem_clock_offset_mhz) =
                if let (Some(ps), Some(f)) = (current_pstate, self.fn_device_get_clock_offsets) {
                    let mut gr_info = NvmlClockOffset {
                        version: NVML_CLOCK_OFFSET_VER1,
                        clock_type: NVML_CLOCK_GRAPHICS,
                        pstate: ps,
                        ..Default::default()
                    };
                    let gr_ret = f(handle, &mut gr_info);
                    let gr = if gr_ret == NVML_SUCCESS {
                        Some(gr_info.clock_offset_mhz)
                    } else {
                        if is_fatal_nvml_error(gr_ret) {
                            return Err(self.handle_fatal_nvml_error(session_guard, gr_ret));
                        }
                        None
                    };

                    let mut mem_info = NvmlClockOffset {
                        version: NVML_CLOCK_OFFSET_VER1,
                        clock_type: NVML_CLOCK_MEM,
                        pstate: ps,
                        ..Default::default()
                    };
                    let mem_ret = f(handle, &mut mem_info);
                    let mem = if mem_ret == NVML_SUCCESS {
                        Some(mem_info.clock_offset_mhz)
                    } else {
                        if is_fatal_nvml_error(mem_ret) {
                            return Err(self.handle_fatal_nvml_error(session_guard, mem_ret));
                        }
                        None
                    };
                    (gr, mem)
                } else {
                    (None, None)
                };

            drop(session_guard);

            let core_voltage_mv = if self.nvapi_available.load(Ordering::Acquire) {
                if let Some(probe_res) = self.power_guard.probe_windows_gpus() {
                    // F-15 / ADR-04: NVAPI enumerates all physical GPUs; ONLY call NVAPI when
                    // the Windows D3cold probe succeeds, includes target_bdf, and confirms ALL
                    // NVIDIA GPUs are awake in D0.
                    match probe_res {
                        Ok(entries)
                            if !entries.is_empty()
                                && entries
                                    .iter()
                                    .any(|e| e.bdf.eq_ignore_ascii_case(target_bdf))
                                && entries.iter().all(|e| e.status.is_awake()) =>
                        {
                            let current_bdfs: Vec<&str> =
                                entries.iter().map(|e| e.bdf.as_str()).collect();
                            let mut nvapi = self.nvapi.lock().unwrap_or_else(|e| e.into_inner());
                            let voltage = nvapi.read_voltage_mv_for_bdf(target_bdf, &current_bdfs);
                            if nvapi.is_permanently_unavailable() {
                                self.nvapi_available.store(false, Ordering::Release);
                            }
                            voltage
                        }
                        _ => None,
                    }
                } else {
                    let current_devices =
                        self.power_guard.find_nvidia_devices().unwrap_or_default();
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
                        let voltage = nvapi.read_voltage_mv_for_bdf(target_bdf, &current_bdfs);
                        if nvapi.is_permanently_unavailable() {
                            self.nvapi_available.store(false, Ordering::Release);
                        }
                        voltage
                    } else {
                        None
                    }
                }
            } else {
                None
            };

            // Evaluate only live dynamic getters so cached static metadata never masks total NVML failure.
            if temperature_c.is_none()
                && power_usage_mw.is_none()
                && enforced_limit_mw.is_none()
                && utilization.is_none()
                && memory.is_none()
                && core_clock_mhz.is_none()
                && vram_clock_mhz.is_none()
                && perf_limit_reason.is_none()
                && encoder_util_pct.is_none()
                && decoder_util_pct.is_none()
                && current_pstate.is_none()
                && core_voltage_mv.is_none()
            {
                let bdf_key = target_bdf.to_ascii_lowercase();
                let mut cache = self
                    .static_metadata
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                self.static_metadata_epoch.fetch_add(1, Ordering::AcqRel);
                cache.remove(&bdf_key);
                return Err(NvmlError::NvmlCall(
                    last_err.unwrap_or(NVML_ERROR_NOT_SUPPORTED),
                ));
            }

            Ok(NvmlTelemetrySnapshot {
                name,
                temperature_c,
                power_usage_mw,
                enforced_limit_mw,
                default_power_limit_mw,
                max_power_limit_mw,
                utilization,
                memory,
                core_clock_mhz,
                max_core_clock_mhz,
                vram_clock_mhz,
                perf_limit_reason,
                encoder_util_pct,
                decoder_util_pct,
                current_pstate,
                gr_clock_offset_mhz,
                mem_clock_offset_mhz,
                core_voltage_mv,
                collected_at: crate::traits::RealClock::monotonic_now(),
            })
        }
    }

    fn read_telemetry_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        target_bdf: &str,
    ) -> Result<NvmlTelemetry, NvmlError> {
        unsafe {
            let bdf_key = target_bdf.to_ascii_lowercase();
            let (cached_name, epoch) = {
                let cache = self
                    .static_metadata
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                (
                    cache.get(&bdf_key).and_then(|meta| meta.name.clone()),
                    self.static_metadata_epoch.load(Ordering::Acquire),
                )
            };
            let name = if let Some(opt_name) = cached_name {
                opt_name.unwrap_or_else(|| "NVIDIA GPU".to_string())
            } else {
                let mut name_buf = [0 as c_char; 256];
                let name_ret = (self.fn_device_get_name)(handle, name_buf.as_mut_ptr(), 256);
                name_buf[255] = 0;
                if name_ret == NVML_SUCCESS {
                    let parsed = CStr::from_ptr(name_buf.as_ptr())
                        .to_str()
                        .ok()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    {
                        let mut cache = self
                            .static_metadata
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if self.static_metadata_epoch.load(Ordering::Acquire) == epoch {
                            cache.entry(bdf_key).or_default().name = Some(parsed.clone());
                        }
                    }
                    parsed.unwrap_or_else(|| "NVIDIA GPU".to_string())
                } else {
                    if is_fatal_nvml_error(name_ret) {
                        return Err(self.handle_fatal_nvml_error(session_guard, name_ret));
                    }
                    if name_ret == NVML_ERROR_NOT_SUPPORTED {
                        let mut cache = self
                            .static_metadata
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if self.static_metadata_epoch.load(Ordering::Acquire) == epoch {
                            cache.entry(bdf_key).or_default().name = Some(None);
                        }
                    }
                    "NVIDIA GPU".to_string()
                }
            };

            let mut temp: c_uint = 0;
            let temp_ret =
                (self.fn_device_get_temperature)(handle, NVML_TEMPERATURE_GPU, &mut temp);
            if temp_ret != NVML_SUCCESS {
                if is_fatal_nvml_error(temp_ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, temp_ret));
                }
                return Err(NvmlError::NvmlCall(temp_ret));
            }

            let mut power_mw: c_uint = 0;
            let power_ret = (self.fn_device_get_power_usage)(handle, &mut power_mw);
            if power_ret != NVML_SUCCESS {
                if is_fatal_nvml_error(power_ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, power_ret));
                }
                return Err(NvmlError::NvmlCall(power_ret));
            }

            let mut limit_mw: c_uint = 0;
            let limit_ret = (self.fn_device_get_enforced_power_limit)(handle, &mut limit_mw);
            if limit_ret != NVML_SUCCESS {
                if is_fatal_nvml_error(limit_ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, limit_ret));
                }
                return Err(NvmlError::NvmlCall(limit_ret));
            }

            let mut util = NvmlUtilization::default();
            let util_ret = (self.fn_device_get_utilization_rates)(handle, &mut util);
            if util_ret != NVML_SUCCESS {
                if is_fatal_nvml_error(util_ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, util_ret));
                }
                return Err(NvmlError::NvmlCall(util_ret));
            }

            let mem = match self.read_memory_info(handle) {
                Ok(mem) => mem,
                Err(err) => {
                    if is_fatal_nvml_error(err) {
                        return Err(self.handle_fatal_nvml_error(session_guard, err));
                    }
                    return Err(NvmlError::NvmlCall(err));
                }
            };

            Ok(NvmlTelemetry {
                name,
                temperature_c: temp,
                power_usage_mw: power_mw,
                enforced_limit_mw: limit_mw,
                utilization: util,
                memory: mem,
            })
        }
    }

    /// Set power limit in milliwatts for GPU `index`.
    pub fn set_power_limit(&self, index: u32, power_mw: u32) -> Result<(), NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_index(index)?;
        self.apply_power_limit_for_handle(session_guard, handle, power_mw)
    }

    /// Reads the enforced/configured power management limit in milliwatts by PCI BDF, if supported.
    pub fn get_power_limit_by_bdf(&self, bdf: &str) -> Result<Option<u32>, NvmlError> {
        let Some(get_limit) = self.fn_device_get_power_management_limit else {
            return Ok(None);
        };
        let (session_guard, handle) = self.resolve_pinned_handle_by_bdf(bdf)?;
        let mut limit_mw: c_uint = 0;
        let ret = unsafe { get_limit(handle, &mut limit_mw) };
        if ret != NVML_SUCCESS {
            if is_fatal_nvml_error(ret) {
                return Err(self.handle_fatal_nvml_error(session_guard, ret));
            }
            return Err(NvmlError::NvmlCall(ret));
        }
        Ok(Some(limit_mw))
    }

    /// Set power limit in milliwatts for an explicit PCI BDF (`"0000:02:00.0"`).
    pub fn set_power_limit_by_bdf(&self, bdf: &str, power_mw: u32) -> Result<(), NvmlError> {
        let (session_guard, handle) = self.resolve_pinned_handle_by_bdf(bdf)?;
        self.apply_power_limit_for_handle(session_guard, handle, power_mw)
    }

    pub(super) fn apply_power_limit_for_handle<'a>(
        &'a self,
        session_guard: RwLockReadGuard<'a, ()>,
        handle: *mut c_void,
        power_mw: u32,
    ) -> Result<(), NvmlError> {
        unsafe {
            let mut min_mw: c_uint = 0;
            let mut max_mw: c_uint = 0;
            let constr_ret = (self.fn_device_get_power_management_limit_constraints)(
                handle,
                &mut min_mw,
                &mut max_mw,
            );
            if constr_ret != NVML_SUCCESS {
                if is_fatal_nvml_error(constr_ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, constr_ret));
                }
                return Err(NvmlError::NvmlCall(constr_ret));
            }
            if min_mw == 0 || max_mw < min_mw || power_mw < min_mw || power_mw > max_mw {
                return Err(NvmlError::NvmlCall(NVML_ERROR_NOT_SUPPORTED));
            }

            let ret = (self.fn_device_set_power_management_limit)(handle, power_mw);
            if ret != NVML_SUCCESS {
                if is_fatal_nvml_error(ret) {
                    return Err(self.handle_fatal_nvml_error(session_guard, ret));
                }
                return Err(NvmlError::NvmlCall(ret));
            }
            Ok(())
        }
    }
}

impl Drop for NvmlWrapper {
    fn drop(&mut self) {
        {
            let mut nvapi = self.nvapi.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(unload) = nvapi.fn_unload.take() {
                unsafe {
                    let _ = unload();
                }
            }
            nvapi.fn_get_voltage = None;
            nvapi.gpu_handles.clear();
            nvapi.bus_slot_handles.clear();
            nvapi._lib = None;
        }
        if self.init_ok.swap(false, Ordering::SeqCst) {
            unsafe {
                (self.fn_shutdown)();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_fatal_nvml_error_classifies_fatal_codes() {
        assert!(is_fatal_nvml_error(NVML_ERROR_UNINITIALIZED));
        assert!(is_fatal_nvml_error(NVML_ERROR_GPU_IS_LOST));
        assert!(is_fatal_nvml_error(NVML_ERROR_RESET_REQUIRED));
        assert!(!is_fatal_nvml_error(NVML_SUCCESS));
        assert!(!is_fatal_nvml_error(NVML_ERROR_NOT_SUPPORTED));
        assert!(!is_fatal_nvml_error(99));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_nvidia_device_by_bdf_normalizes_uppercase_hex_bdf() {
        let tmp = tempfile::tempdir().unwrap();
        let dev = tmp.path().join("0000:0a:00.0");
        fs::create_dir_all(dev.join("power")).unwrap();
        fs::write(dev.join("vendor"), "0x10de\n").unwrap();
        fs::write(dev.join("class"), "0x030000\n").unwrap();
        fs::write(dev.join("power/runtime_status"), "active\n").unwrap();

        let guard = NvidiaPowerGuard::new(tmp.path());
        let resolved_upper = guard.resolve_nvidia_device_by_bdf("0000:0A:00.0");
        assert_eq!(resolved_upper.as_deref(), Some(dev.as_path()));
        let resolved_lower = guard.resolve_nvidia_device_by_bdf("0000:0a:00.0");
        assert_eq!(resolved_lower.as_deref(), Some(dev.as_path()));
        assert_eq!(
            guard.get_runtime_status(resolved_upper.as_deref().unwrap()),
            GpuRuntimeStatus::Active
        );
    }

    #[cfg(unix)]
    mod unix_mock_tests {
        use super::*;
        use std::process::Command;

        fn write_mock_gpu(root: &Path, bdf: &str, runtime_status: &str) -> PathBuf {
            let dev = root.join(bdf);
            fs::create_dir_all(dev.join("power")).unwrap();
            fs::write(dev.join("vendor"), "0x10de").unwrap();
            fs::write(dev.join("class"), "0x030000").unwrap();
            let status_path = dev.join("power/runtime_status");
            fs::write(&status_path, runtime_status).unwrap();
            status_path
        }

        fn compile_mock_so(dir: &Path, name: &str, c_source: &str) -> PathBuf {
            let src_path = dir.join(format!("{name}.c"));
            let so_path = dir.join(format!("lib{name}.so"));
            fs::write(&src_path, c_source).unwrap();
            let status = Command::new("cc")
                .args(["-shared", "-fPIC"])
                .arg(&src_path)
                .arg("-o")
                .arg(&so_path)
                .status()
                .expect("failed to invoke C compiler for mock NVML");
            assert!(status.success(), "C compiler failed building {name}");
            so_path
        }

        fn read_log_lines(log_path: &Path) -> Vec<String> {
            match fs::read_to_string(log_path) {
                Ok(s) => s.lines().map(str::to_string).collect(),
                Err(_) => Vec::new(),
            }
        }

        #[test]
        fn lazy_init_v2_avoids_no_attach_and_skips_enumeration_with_suspended_sibling() {
            let tmp = tempfile::tempdir().unwrap();
            let log_path = tmp.path().join("events.log");
            let log_str = log_path.to_str().unwrap();

            // Realistic NVIDIA libnvidia-ml.so.1 mock:
            // under NVML_INIT_FLAG_NO_ATTACH (flags == 2), count=0 and byPciBusId returns NOT_FOUND (6).
            let c_src = format!(
                r#"
#include <stdio.h>
#include <string.h>

static int no_attach_active = 0;

static void log_event(const char *ev) {{
    FILE *f = fopen("{log_str}", "a");
    if (f) {{
        fprintf(f, "%s\n", ev);
        fclose(f);
    }}
}}

typedef struct {{ unsigned int gpu; unsigned int memory; }} nvmlUtilization_t;
typedef struct {{ unsigned long long total; unsigned long long free; unsigned long long used; }} nvmlMemory_t;

unsigned int nvmlInitWithFlags(unsigned int flags) {{
    char buf[64];
    snprintf(buf, sizeof(buf), "init_flags:%u", flags);
    log_event(buf);
    no_attach_active = (flags == 2);
    return 0;
}}
unsigned int nvmlInit_v2(void) {{
    log_event("init_v2");
    no_attach_active = 0;
    return 0;
}}
unsigned int nvmlShutdown(void) {{
    log_event("shutdown");
    no_attach_active = 0;
    return 0;
}}
unsigned int nvmlDeviceGetCount_v2(unsigned int *count) {{
    log_event("get_count");
    *count = no_attach_active ? 0 : 2;
    return 0;
}}
unsigned int nvmlDeviceGetHandleByIndex_v2(unsigned int idx, void **dev) {{
    if (no_attach_active) return 6;
    *dev = (void *)(unsigned long)(idx + 1);
    return 0;
}}
unsigned int nvmlDeviceGetHandleByPciBusId_v2(const char *bdf, void **dev) {{
    (void)bdf;
    if (no_attach_active) return 6; // NVML_ERROR_NOT_FOUND
    *dev = (void *)0x1;
    return 0;
}}
unsigned int nvmlDeviceGetName(void *dev, char *name, unsigned int len) {{
    (void)dev;
    snprintf(name, len, "Mock RTX");
    return 0;
}}
unsigned int nvmlDeviceGetTemperature(void *dev, unsigned int sensor, unsigned int *temp) {{
    (void)dev; (void)sensor;
    *temp = 55;
    return 0;
}}
unsigned int nvmlDeviceGetPowerUsage(void *dev, unsigned int *power) {{
    (void)dev;
    *power = 25000;
    return 0;
}}
unsigned int nvmlDeviceGetEnforcedPowerLimit(void *dev, unsigned int *limit) {{
    (void)dev;
    *limit = 115000;
    return 0;
}}
unsigned int nvmlDeviceGetPowerManagementLimitConstraints(void *dev, unsigned int *min, unsigned int *max) {{
    (void)dev;
    *min = 15000;
    *max = 150000;
    return 0;
}}
unsigned int nvmlDeviceSetPowerManagementLimit(void *dev, unsigned int limit) {{
    (void)dev; (void)limit;
    return 0;
}}
unsigned int nvmlDeviceGetUtilizationRates(void *dev, nvmlUtilization_t *util) {{
    (void)dev;
    util->gpu = 20;
    util->memory = 10;
    return 0;
}}
unsigned int nvmlDeviceGetMemoryInfo(void *dev, nvmlMemory_t *mem) {{
    (void)dev;
    mem->total = 8ULL * 1024 * 1024 * 1024;
    mem->used = 1ULL * 1024 * 1024 * 1024;
    mem->free = mem->total - mem->used;
    return 0;
}}
"#
            );

            let so_path = compile_mock_so(tmp.path(), "nvml_no_attach", &c_src);
            let sysfs = tmp.path().join("pci");
            write_mock_gpu(&sysfs, "0000:01:00.0", "active");
            let sibling_status = write_mock_gpu(&sysfs, "0000:02:00.0", "suspended");

            let wrapper =
                unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(&sysfs), &so_path) }
                    .unwrap();

            // BDF-capable drivers initialize lazily via nvmlInit_v2 without NVML_INIT_FLAG_NO_ATTACH
            // and never call nvmlDeviceGetCount_v2 while a sibling GPU is suspended.
            let events_after_new = read_log_lines(&log_path);
            assert!(
                events_after_new.iter().any(|e| e == "init_v2"),
                "expected lazy nvmlInit_v2 when at least one BDF GPU is active: {events_after_new:?}"
            );
            assert!(
                !events_after_new
                    .iter()
                    .any(|e| e == &format!("init_flags:{NVML_INIT_FLAG_NO_ATTACH}")),
                "must never call nvmlInitWithFlags(NVML_INIT_FLAG_NO_ATTACH): {events_after_new:?}"
            );
            assert!(
                !events_after_new.iter().any(|e| e == "get_count"),
                "nvmlDeviceGetCount_v2 must not be called when a sibling GPU is suspended"
            );

            let tel = wrapper.get_telemetry_by_bdf("0000:01:00.0").unwrap();
            assert_eq!(tel.temperature_c, 55);
            assert!(matches!(
                wrapper.get_telemetry_by_bdf("0000:02:00.0"),
                Err(NvmlError::GpuSuspended)
            ));

            // When all GPUs are suspended at construction, neither init_v2 nor init_flags is called.
            fs::write(&log_path, "").unwrap();
            let sysfs_susp = tmp.path().join("pci_susp");
            write_mock_gpu(&sysfs_susp, "0000:01:00.0", "suspended");
            write_mock_gpu(&sysfs_susp, "0000:02:00.0", "suspended");
            let wrapper_susp = unsafe {
                NvmlWrapper::with_library_path(NvidiaPowerGuard::new(&sysfs_susp), &so_path)
            }
            .unwrap();
            assert!(matches!(
                wrapper_susp.get_telemetry_by_bdf("0000:01:00.0"),
                Err(NvmlError::GpuSuspended)
            ));
            let susp_events = read_log_lines(&log_path);
            assert!(
                susp_events.is_empty(),
                "must not call NVML init when all GPUs are suspended: {susp_events:?}"
            );

            // Once all siblings on `wrapper` wake up, telemetry still succeeds cleanly without NO_ATTACH.
            fs::write(&sibling_status, "active").unwrap();
            let tel2 = wrapper.get_telemetry_by_bdf("0000:02:00.0").unwrap();
            assert_eq!(tel2.temperature_c, 55);
        }

        #[test]
        fn index_only_driver_fails_closed_when_sibling_suspended() {
            let tmp = tempfile::tempdir().unwrap();
            let log_path = tmp.path().join("events.log");
            let log_str = log_path.to_str().unwrap();

            // Index-only mock NVML without nvmlDeviceGetHandleByPciBusId_v2
            let c_src = format!(
                r#"
#include <stdio.h>

static void log_event(const char *ev) {{
    FILE *f = fopen("{log_str}", "a");
    if (f) {{
        fprintf(f, "%s\n", ev);
        fclose(f);
    }}
}}

typedef struct {{ unsigned int gpu; unsigned int memory; }} nvmlUtilization_t;
typedef struct {{ unsigned long long total; unsigned long long free; unsigned long long used; }} nvmlMemory_t;

unsigned int nvmlInit_v2(void) {{
    log_event("init_v2");
    return 0;
}}
unsigned int nvmlShutdown(void) {{
    log_event("shutdown");
    return 0;
}}
unsigned int nvmlDeviceGetCount_v2(unsigned int *count) {{
    log_event("get_count");
    *count = 1;
    return 0;
}}
unsigned int nvmlDeviceGetHandleByIndex_v2(unsigned int idx, void **dev) {{
    *dev = (void *)(unsigned long)(idx + 1);
    return 0;
}}
unsigned int nvmlDeviceGetName(void *dev, char *name, unsigned int len) {{
    (void)dev;
    snprintf(name, len, "Mock Legacy");
    return 0;
}}
unsigned int nvmlDeviceGetTemperature(void *dev, unsigned int sensor, unsigned int *temp) {{
    (void)dev; (void)sensor;
    *temp = 61;
    return 0;
}}
unsigned int nvmlDeviceGetPowerUsage(void *dev, unsigned int *power) {{
    (void)dev;
    *power = 30000;
    return 0;
}}
unsigned int nvmlDeviceGetEnforcedPowerLimit(void *dev, unsigned int *limit) {{
    (void)dev;
    *limit = 100000;
    return 0;
}}
unsigned int nvmlDeviceGetPowerManagementLimitConstraints(void *dev, unsigned int *min, unsigned int *max) {{
    (void)dev;
    *min = 15000;
    *max = 150000;
    return 0;
}}
unsigned int nvmlDeviceSetPowerManagementLimit(void *dev, unsigned int limit) {{
    (void)dev; (void)limit;
    return 0;
}}
unsigned int nvmlDeviceGetUtilizationRates(void *dev, nvmlUtilization_t *util) {{
    (void)dev;
    util->gpu = 15;
    util->memory = 5;
    return 0;
}}
unsigned int nvmlDeviceGetMemoryInfo(void *dev, nvmlMemory_t *mem) {{
    (void)dev;
    mem->total = 4ULL * 1024 * 1024 * 1024;
    mem->used = 512ULL * 1024 * 1024;
    mem->free = mem->total - mem->used;
    return 0;
}}
"#
            );

            let so_path = compile_mock_so(tmp.path(), "nvml_no_flags", &c_src);
            let sysfs = tmp.path().join("pci");
            write_mock_gpu(&sysfs, "0000:01:00.0", "active");
            let sibling_status = write_mock_gpu(&sysfs, "0000:02:00.0", "suspended");

            let wrapper =
                unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(&sysfs), &so_path) }
                    .unwrap();

            assert!(
                read_log_lines(&log_path).is_empty(),
                "must not eagerly call nvmlInit_v2 on index-only driver while sibling is suspended"
            );

            // Must fail closed with GpuSuspended rather than waking the sleeping sibling
            assert!(matches!(
                wrapper.get_telemetry(0),
                Err(NvmlError::GpuSuspended)
            ));
            assert!(
                read_log_lines(&log_path).is_empty(),
                "must not call nvmlInit_v2 on query while sibling is suspended"
            );

            // Once all GPUs are awake (and singleton), nvmlInit_v2 is allowed and succeeds
            fs::remove_dir_all(sibling_status.parent().unwrap().parent().unwrap()).unwrap();
            let tel = wrapper.get_telemetry(0).unwrap();
            assert_eq!(tel.temperature_c, 61);
            let events = read_log_lines(&log_path);
            assert!(
                events.iter().any(|e| e == "init_v2"),
                "expected nvmlInit_v2 once index-only singleton is awake: {events:?}"
            );
        }

        #[test]
        fn gpu_is_lost_early_exits_resets_session_and_cleanly_reinits() {
            let tmp = tempfile::tempdir().unwrap();
            let log_path = tmp.path().join("events.log");
            let mode_path = tmp.path().join("mode.txt");
            let log_str = log_path.to_str().unwrap();
            let mode_str = mode_path.to_str().unwrap();

            fs::write(&mode_path, "ok").unwrap();

            let c_src = format!(
                r#"
#include <stdio.h>
#include <string.h>

static void log_event(const char *ev) {{
    FILE *f = fopen("{log_str}", "a");
    if (f) {{
        fprintf(f, "%s\n", ev);
        fclose(f);
    }}
}}

static int read_mode(char *buf, size_t len) {{
    FILE *f = fopen("{mode_str}", "r");
    if (!f) {{
        snprintf(buf, len, "ok");
        return 0;
    }}
    if (!fgets(buf, (int)len, f)) {{
        buf[0] = '\0';
    }}
    fclose(f);
    buf[strcspn(buf, "\r\n")] = '\0';
    return 0;
}}

typedef struct {{ unsigned int gpu; unsigned int memory; }} nvmlUtilization_t;
typedef struct {{ unsigned long long total; unsigned long long free; unsigned long long used; }} nvmlMemory_t;
typedef struct {{
    unsigned int version;
    unsigned long long total;
    unsigned long long reserved;
    unsigned long long free;
    unsigned long long used;
}} nvmlMemory_v2_t;

unsigned int nvmlInitWithFlags(unsigned int flags) {{
    char buf[64];
    snprintf(buf, sizeof(buf), "init_flags:%u", flags);
    log_event(buf);
    return 0;
}}
unsigned int nvmlInit_v2(void) {{
    log_event("init_v2");
    return 0;
}}
unsigned int nvmlShutdown(void) {{
    log_event("shutdown");
    return 0;
}}
unsigned int nvmlDeviceGetCount_v2(unsigned int *count) {{
    log_event("get_count");
    char mode[32];
    read_mode(mode, sizeof(mode));
    if (strcmp(mode, "lost_count") == 0) {{
        return 15; // NVML_ERROR_GPU_IS_LOST
    }}
    *count = 1;
    return 0;
}}
unsigned int nvmlDeviceGetHandleByIndex_v2(unsigned int idx, void **dev) {{
    *dev = (void *)(unsigned long)(idx + 1);
    return 0;
}}
unsigned int nvmlDeviceGetHandleByPciBusId_v2(const char *bdf, void **dev) {{
    (void)bdf;
    *dev = (void *)0x1;
    return 0;
}}
unsigned int nvmlDeviceGetName(void *dev, char *name, unsigned int len) {{
    (void)dev;
    log_event("get_name");
    snprintf(name, len, "Mock TDR GPU");
    return 0;
}}
unsigned int nvmlDeviceGetTemperature(void *dev, unsigned int sensor, unsigned int *temp) {{
    (void)dev; (void)sensor;
    log_event("get_temp");
    char mode[32];
    read_mode(mode, sizeof(mode));
    if (strcmp(mode, "lost_temp") == 0) {{
        return 15; // NVML_ERROR_GPU_IS_LOST
    }}
    *temp = 48;
    return 0;
}}
unsigned int nvmlDeviceGetPowerUsage(void *dev, unsigned int *power) {{
    (void)dev;
    log_event("get_power");
    *power = 22000;
    return 0;
}}
unsigned int nvmlDeviceGetEnforcedPowerLimit(void *dev, unsigned int *limit) {{
    (void)dev;
    *limit = 115000;
    return 0;
}}
unsigned int nvmlDeviceGetPowerManagementLimitConstraints(void *dev, unsigned int *min, unsigned int *max) {{
    (void)dev;
    *min = 15000;
    *max = 150000;
    return 0;
}}
unsigned int nvmlDeviceSetPowerManagementLimit(void *dev, unsigned int limit) {{
    (void)dev; (void)limit;
    return 0;
}}
unsigned int nvmlDeviceGetUtilizationRates(void *dev, nvmlUtilization_t *util) {{
    (void)dev;
    util->gpu = 33;
    util->memory = 12;
    return 0;
}}
unsigned int nvmlDeviceGetMemoryInfo_v2(void *dev, nvmlMemory_v2_t *mem) {{
    (void)dev;
    log_event("get_mem_v2");
    char mode[32];
    read_mode(mode, sizeof(mode));
    if (strcmp(mode, "lost_mem_v2") == 0) {{
        return 15; // NVML_ERROR_GPU_IS_LOST
    }}
    mem->total = 8ULL * 1024 * 1024 * 1024;
    mem->reserved = 0;
    mem->used = 2ULL * 1024 * 1024 * 1024;
    mem->free = mem->total - mem->used;
    return 0;
}}
unsigned int nvmlDeviceGetMemoryInfo(void *dev, nvmlMemory_t *mem) {{
    (void)dev;
    log_event("get_mem_v1");
    mem->total = 8ULL * 1024 * 1024 * 1024;
    mem->used = 2ULL * 1024 * 1024 * 1024;
    mem->free = mem->total - mem->used;
    return 0;
}}
"#
            );

            let so_path = compile_mock_so(tmp.path(), "nvml_tdr", &c_src);
            let sysfs = tmp.path().join("pci");
            let gpu_status = write_mock_gpu(&sysfs, "0000:01:00.0", "active");

            let wrapper =
                unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(&sysfs), &so_path) }
                    .unwrap();
            assert_eq!(wrapper.device_count(), 1);

            // 1. Initial healthy snapshot populates static_metadata cache
            let snap1 = wrapper
                .get_telemetry_snapshot_by_bdf("0000:01:00.0")
                .unwrap();
            assert_eq!(snap1.temperature_c, Some(48));
            assert_eq!(snap1.name.as_deref(), Some("Mock TDR GPU"));

            // Clear log to observe the GPU_IS_LOST path cleanly
            fs::write(&log_path, "").unwrap();
            fs::write(&mode_path, "lost_temp").unwrap();

            // 2. Trigger NVML_ERROR_GPU_IS_LOST on temperature getter
            let err = wrapper
                .get_telemetry_snapshot_by_bdf("0000:01:00.0")
                .unwrap_err();
            assert!(
                matches!(err, NvmlError::NvmlCall(code) if code == NVML_ERROR_GPU_IS_LOST),
                "expected NvmlCall(NVML_ERROR_GPU_IS_LOST), got {err:?}"
            );

            let lost_events = read_log_lines(&log_path);
            assert!(
                lost_events.iter().any(|e| e == "get_temp"),
                "expected get_temp call: {lost_events:?}"
            );
            assert!(
                !lost_events.iter().any(|e| e == "get_power"),
                "must early-exit before calling subsequent getters on GPU_IS_LOST: {lost_events:?}"
            );
            assert!(
                lost_events.iter().any(|e| e == "shutdown"),
                "expected nvmlShutdown during reset_nvml_session: {lost_events:?}"
            );
            assert!(
                !lost_events
                    .iter()
                    .any(|e| e.starts_with("init_flags:") || e == "init_v2"),
                "must NOT eagerly re-init inside reset_nvml_session: {lost_events:?}"
            );
            assert_eq!(wrapper.device_count(), 0);
            assert!(
                wrapper
                    .static_metadata
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty(),
                "static_metadata cache must be cleared on session reset"
            );

            // 3. Verify D3cold guard runs before re-init if GPU is now suspended
            fs::write(&log_path, "").unwrap();
            fs::write(&gpu_status, "suspended").unwrap();
            assert!(matches!(
                wrapper.get_telemetry_snapshot_by_bdf("0000:01:00.0"),
                Err(NvmlError::GpuSuspended)
            ));
            assert!(
                read_log_lines(&log_path).is_empty(),
                "must not call NVML init while GPU is suspended after reset"
            );

            // 4. Wake GPU and recover cleanly via re-init
            fs::write(&gpu_status, "active").unwrap();
            fs::write(&mode_path, "ok").unwrap();
            let snap2 = wrapper
                .get_telemetry_snapshot_by_bdf("0000:01:00.0")
                .unwrap();
            assert_eq!(snap2.temperature_c, Some(48));
            assert_eq!(wrapper.device_count(), 1);
            let reinit_events = read_log_lines(&log_path);
            assert!(
                reinit_events.iter().any(|e| e == "init_v2"),
                "expected clean re-init via nvmlInit_v2: {reinit_events:?}"
            );
            assert!(
                reinit_events.iter().any(|e| e == "get_name"),
                "expected static metadata to be re-queried after cache clear: {reinit_events:?}"
            );

            // 5. Verify read_memory_info early-exits before v1 fallback on GPU_IS_LOST
            fs::write(&log_path, "").unwrap();
            fs::write(&mode_path, "lost_mem_v2").unwrap();
            let err_mem = wrapper
                .get_telemetry_snapshot_by_bdf("0000:01:00.0")
                .unwrap_err();
            assert!(matches!(
                err_mem,
                NvmlError::NvmlCall(code) if code == NVML_ERROR_GPU_IS_LOST
            ));
            let mem_events = read_log_lines(&log_path);
            assert!(
                mem_events.iter().any(|e| e == "get_mem_v2"),
                "expected get_mem_v2 call: {mem_events:?}"
            );
            assert!(
                !mem_events.iter().any(|e| e == "get_mem_v1"),
                "must NOT fall back to v1 memory info after fatal v2 error: {mem_events:?}"
            );
            assert!(
                mem_events.iter().any(|e| e == "shutdown"),
                "expected session reset on fatal v2 memory error: {mem_events:?}"
            );

            // 6. Verify fatal nvmlDeviceGetCount_v2 during ensure_session_initialized resets
            //    session under write_guard and recovers cleanly once mode returns to ok.
            fs::write(&log_path, "").unwrap();
            fs::write(&mode_path, "lost_count").unwrap();
            let err_cnt = wrapper
                .get_telemetry_snapshot_by_bdf("0000:01:00.0")
                .unwrap_err();
            assert!(matches!(
                err_cnt,
                NvmlError::NvmlCall(code) if code == NVML_ERROR_GPU_IS_LOST
            ));
            let cnt_events = read_log_lines(&log_path);
            assert!(
                cnt_events.iter().any(|e| e == "get_count"),
                "expected get_count call: {cnt_events:?}"
            );
            assert!(
                cnt_events.iter().any(|e| e == "shutdown"),
                "expected nvmlShutdown on fatal get_count error: {cnt_events:?}"
            );
            assert_eq!(wrapper.device_count(), 0);

            fs::write(&log_path, "").unwrap();
            fs::write(&mode_path, "ok").unwrap();
            let snap3 = wrapper
                .get_telemetry_snapshot_by_bdf("0000:01:00.0")
                .unwrap();
            assert_eq!(snap3.temperature_c, Some(48));
            assert_eq!(wrapper.device_count(), 1);
        }

        #[test]
        fn static_metadata_cache_normalizes_bdf_case_for_lookup_and_invalidation() {
            let tmp = tempfile::tempdir().unwrap();
            let log_path = tmp.path().join("events.log");
            let log_str = log_path.to_str().unwrap();

            let c_src = format!(
                r#"
#include <stdio.h>

static void log_event(const char *ev) {{
    FILE *f = fopen("{log_str}", "a");
    if (f) {{
        fprintf(f, "%s\n", ev);
        fclose(f);
    }}
}}

typedef struct {{ unsigned int gpu; unsigned int memory; }} nvmlUtilization_t;
typedef struct {{ unsigned long long total; unsigned long long free; unsigned long long used; }} nvmlMemory_t;

unsigned int nvmlInit_v2(void) {{ return 0; }}
unsigned int nvmlShutdown(void) {{ return 0; }}
unsigned int nvmlDeviceGetCount_v2(unsigned int *count) {{ *count = 1; return 0; }}
unsigned int nvmlDeviceGetHandleByIndex_v2(unsigned int idx, void **dev) {{
    *dev = (void *)(unsigned long)(idx + 1);
    return 0;
}}
unsigned int nvmlDeviceGetHandleByPciBusId_v2(const char *bdf, void **dev) {{
    (void)bdf;
    *dev = (void *)0x1;
    return 0;
}}
unsigned int nvmlDeviceGetName(void *dev, char *name, unsigned int len) {{
    (void)dev;
    log_event("get_name");
    snprintf(name, len, "Mock Hex BDF GPU");
    return 0;
}}
unsigned int nvmlDeviceGetTemperature(void *dev, unsigned int sensor, unsigned int *temp) {{
    (void)dev; (void)sensor;
    *temp = 50;
    return 0;
}}
unsigned int nvmlDeviceGetPowerUsage(void *dev, unsigned int *power) {{
    (void)dev;
    *power = 20000;
    return 0;
}}
unsigned int nvmlDeviceGetEnforcedPowerLimit(void *dev, unsigned int *limit) {{
    (void)dev;
    *limit = 115000;
    return 0;
}}
unsigned int nvmlDeviceGetPowerManagementLimitConstraints(void *dev, unsigned int *min, unsigned int *max) {{
    (void)dev;
    *min = 15000;
    *max = 150000;
    return 0;
}}
unsigned int nvmlDeviceSetPowerManagementLimit(void *dev, unsigned int limit) {{
    (void)dev; (void)limit;
    return 0;
}}
unsigned int nvmlDeviceGetUtilizationRates(void *dev, nvmlUtilization_t *util) {{
    (void)dev;
    util->gpu = 10;
    util->memory = 5;
    return 0;
}}
unsigned int nvmlDeviceGetMemoryInfo(void *dev, nvmlMemory_t *mem) {{
    (void)dev;
    mem->total = 8ULL * 1024 * 1024 * 1024;
    mem->used = 1ULL * 1024 * 1024 * 1024;
    mem->free = mem->total - mem->used;
    return 0;
}}
"#
            );

            struct StaticBdfProbe;
            impl WindowsD3ColdProbe for StaticBdfProbe {
                fn probe_nvidia_gpus(&self) -> Result<Vec<WindowsGpuPowerEntry>, NvmlError> {
                    Ok(vec![WindowsGpuPowerEntry {
                        bdf: "0000:0a:00.0".to_string(),
                        status: GpuRuntimeStatus::Active,
                    }])
                }
            }

            let so_path = compile_mock_so(tmp.path(), "nvml_bdf_case", &c_src);
            let guard = NvidiaPowerGuard::with_windows_probe(Arc::new(StaticBdfProbe));

            let wrapper = unsafe { NvmlWrapper::with_library_path(guard, &so_path) }.unwrap();

            // Populate cache using uppercase hex BDF; stored under normalized lowercase key.
            let snap1 = wrapper
                .get_telemetry_snapshot_by_bdf("0000:0A:00.0")
                .unwrap();
            assert_eq!(snap1.name.as_deref(), Some("Mock Hex BDF GPU"));
            assert_eq!(
                read_log_lines(&log_path)
                    .iter()
                    .filter(|e| *e == "get_name")
                    .count(),
                1
            );
            assert!(wrapper
                .static_metadata
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key("0000:0a:00.0"));

            // Lowercase lookup hits the same cache entry without re-querying NVML.
            let snap2 = wrapper
                .get_telemetry_snapshot_by_bdf("0000:0a:00.0")
                .unwrap();
            assert_eq!(snap2.name.as_deref(), Some("Mock Hex BDF GPU"));
            assert_eq!(
                read_log_lines(&log_path)
                    .iter()
                    .filter(|e| *e == "get_name")
                    .count(),
                1
            );

            // Invalidate using lowercase BDF clears the entry cached under uppercase BDF.
            wrapper.invalidate_static_metadata_for_bdf("0000:0a:00.0");
            assert!(wrapper
                .static_metadata
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty());

            // Repopulate under lowercase BDF, then invalidate with uppercase BDF.
            let _ = wrapper
                .get_telemetry_snapshot_by_bdf("0000:0a:00.0")
                .unwrap();
            assert_eq!(
                read_log_lines(&log_path)
                    .iter()
                    .filter(|e| *e == "get_name")
                    .count(),
                2
            );
            wrapper.invalidate_static_metadata_for_bdf("0000:0A:00.0");
            assert!(wrapper
                .static_metadata
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty());

            let _ = wrapper
                .get_telemetry_snapshot_by_bdf("0000:0A:00.0")
                .unwrap();
            assert_eq!(
                read_log_lines(&log_path)
                    .iter()
                    .filter(|e| *e == "get_name")
                    .count(),
                3
            );
        }
    }

    #[test]
    fn w7_05_windows_dll_candidate_paths_reject_untrusted_roots() {
        for bad in [
            "",
            "   ",
            ".",
            "Windows",
            r"\\attacker\share",
            "//attacker/share",
            r"C:\Windows\..\Temp",
            r"C:\Windows\.\System32",
            "C:\\Windows\0evil",
            "1:\\Windows",
            "C:Windows",
        ] {
            assert_eq!(
                windows_nvapi_candidate_path(Some(bad)),
                r"C:\Windows\System32\nvapi64.dll",
                "nvapi must fall back on untrusted root {bad:?}"
            );
            assert_eq!(
                windows_nvml_candidate_paths(Some(bad), Some(bad)),
                vec![
                    r"C:\Windows\System32\nvml.dll".to_string(),
                    r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll".to_string(),
                ],
                "nvml must fall back on untrusted roots {bad:?}"
            );
        }
        assert_eq!(
            windows_nvapi_candidate_path(Some(r"D:\WinSys\")),
            r"D:\WinSys\System32\nvapi64.dll"
        );
    }

    #[test]
    fn w10_10_parse_pci_segment_from_location_info() {
        assert_eq!(
            parse_pci_segment_from_location_info("PCI segment 1 bus 2, device 3, function 4"),
            1
        );
        assert_eq!(
            parse_pci_segment_from_location_info("PCI segment 16 bus 1, device 0, function 0"),
            16
        );
        assert_eq!(
            parse_pci_segment_from_location_info("PCI bus 1, device 2, function 3"),
            0
        );
        assert_eq!(parse_pci_segment_from_location_info(""), 0);
    }

    #[cfg(unix)]
    #[test]
    fn ucc_14_nvml_pre_load_power_guard_blocks_loader_when_suspended_unknown_or_absent() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let loader_calls = Arc::new(AtomicUsize::new(0));
        let make_spy = |counter: Arc<AtomicUsize>| {
            move || -> Result<Library, libloading::Error> {
                counter.fetch_add(1, Ordering::SeqCst);
                unsafe { Library::new("/nonexistent/libnvidia-ml.so.ucc14-sentinel") }
            }
        };

        // 1. No NVIDIA PCI device present -> NoGpuFound, loader_calls == 0.
        let empty_dir = tempfile::tempdir().expect("tempdir");
        let guard_empty = NvidiaPowerGuard::new(empty_dir.path());
        let err_none =
            NvmlWrapper::new_with_loader(guard_empty, make_spy(Arc::clone(&loader_calls)))
                .err()
                .expect("empty PCI bus must fail");
        assert!(matches!(err_none, NvmlError::NoGpuFound));
        assert_eq!(
            loader_calls.load(Ordering::SeqCst),
            0,
            "UCC-14: loader must NOT be invoked when no NVIDIA PCI device exists"
        );

        // Helper to create a mock PCI NVIDIA VGA device with a given runtime_status.
        let make_pci_dir = |status: &str| {
            let dir = tempfile::tempdir().expect("tempdir");
            let dev = dir.path().join("0000:01:00.0");
            std::fs::create_dir_all(dev.join("power")).expect("mkdir power");
            std::fs::write(dev.join("vendor"), "0x10de\n").expect("write vendor");
            std::fs::write(dev.join("class"), "0x030000\n").expect("write class");
            std::fs::write(dev.join("power/runtime_status"), format!("{status}\n"))
                .expect("write runtime_status");
            dir
        };

        // 2. NVIDIA GPU in D3cold (`suspended`) -> GpuSuspended, loader_calls == 0.
        let susp_dir = make_pci_dir("suspended");
        let err_susp = NvmlWrapper::new_with_loader(
            NvidiaPowerGuard::new(susp_dir.path()),
            make_spy(Arc::clone(&loader_calls)),
        )
        .err()
        .expect("suspended GPU must fail");
        assert!(matches!(err_susp, NvmlError::GpuSuspended));
        assert_eq!(
            loader_calls.load(Ordering::SeqCst),
            0,
            "UCC-14: loader must NOT be invoked when GPU is suspended (D3cold)"
        );

        // 3. NVIDIA GPU with `unknown`/`unsupported` runtime_status -> GpuSuspended, loader_calls == 0.
        let unk_dir = make_pci_dir("unknown");
        let err_unk = NvmlWrapper::new_with_loader(
            NvidiaPowerGuard::new(unk_dir.path()),
            make_spy(Arc::clone(&loader_calls)),
        )
        .err()
        .expect("unknown runtime_status must fail closed");
        assert!(matches!(err_unk, NvmlError::GpuSuspended));
        assert_eq!(
            loader_calls.load(Ordering::SeqCst),
            0,
            "UCC-14: loader must NOT be invoked when runtime_status is unknown"
        );

        // 4. NVIDIA GPU transitions to `active` -> loader IS invoked (loader_calls == 1).
        let active_dir = make_pci_dir("active");
        let err_active = NvmlWrapper::new_with_loader(
            NvidiaPowerGuard::new(active_dir.path()),
            make_spy(Arc::clone(&loader_calls)),
        )
        .err()
        .expect("mock nonexistent sentinel library returns LibraryLoad");
        assert!(matches!(err_active, NvmlError::LibraryLoad(_)));
        assert_eq!(
            loader_calls.load(Ordering::SeqCst),
            1,
            "UCC-14: loader must be invoked once PCI runtime_status is proven active"
        );
    }

    #[test]
    fn f5_nvml_pre_load_power_guard_enforced_for_windows_probe_before_load() {
        struct ScriptedWinProbe(Option<Vec<WindowsGpuPowerEntry>>);
        impl WindowsD3ColdProbe for ScriptedWinProbe {
            fn probe_nvidia_gpus(&self) -> Result<Vec<WindowsGpuPowerEntry>, NvmlError> {
                match &self.0 {
                    Some(entries) => Ok(entries.clone()),
                    None => Err(NvmlError::GpuSuspended),
                }
            }
        }

        // Empty GPU list -> NoGpuFound before any DLL/SO load attempt.
        let guard_empty =
            NvidiaPowerGuard::with_windows_probe(Arc::new(ScriptedWinProbe(Some(Vec::new()))));
        assert!(matches!(
            NvmlWrapper::check_pre_load_power_guard(&guard_empty),
            Err(NvmlError::NoGpuFound)
        ));
        assert!(matches!(
            NvmlWrapper::new(guard_empty),
            Err(NvmlError::NoGpuFound)
        ));

        // Suspended (D3cold) GPU -> GpuSuspended before any DLL/SO load attempt.
        let guard_susp =
            NvidiaPowerGuard::with_windows_probe(Arc::new(ScriptedWinProbe(Some(vec![
                WindowsGpuPowerEntry {
                    bdf: "0000:01:00.0".to_string(),
                    status: GpuRuntimeStatus::Suspended,
                },
            ]))));
        assert!(matches!(
            NvmlWrapper::check_pre_load_power_guard(&guard_susp),
            Err(NvmlError::GpuSuspended)
        ));
        assert!(matches!(
            NvmlWrapper::new(guard_susp),
            Err(NvmlError::GpuSuspended)
        ));

        // Unknown / probe error -> fails closed with GpuSuspended.
        let guard_unk =
            NvidiaPowerGuard::with_windows_probe(Arc::new(ScriptedWinProbe(Some(vec![
                WindowsGpuPowerEntry {
                    bdf: "0000:01:00.0".to_string(),
                    status: GpuRuntimeStatus::Unknown,
                },
            ]))));
        assert!(matches!(
            NvmlWrapper::new(guard_unk),
            Err(NvmlError::GpuSuspended)
        ));

        let guard_err = NvidiaPowerGuard::with_windows_probe(Arc::new(ScriptedWinProbe(None)));
        assert!(matches!(
            NvmlWrapper::new(guard_err),
            Err(NvmlError::GpuSuspended)
        ));

        // Active GPU -> pre-load power guard permits loading.
        let guard_active =
            NvidiaPowerGuard::with_windows_probe(Arc::new(ScriptedWinProbe(Some(vec![
                WindowsGpuPowerEntry {
                    bdf: "0000:01:00.0".to_string(),
                    status: GpuRuntimeStatus::Active,
                },
            ]))));
        assert!(NvmlWrapper::check_pre_load_power_guard(&guard_active).is_ok());
    }
}
