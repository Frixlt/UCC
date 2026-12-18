// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware vendor detection, DMI identification, descriptors, and exact DMI quirks.
//!
//! Handles identification of Clevo, Uniwill, and Unsupported devices based on
//! hardware capabilities and driver checks, rather than marketing strings.

use crate::ioctl::requests;
use crate::traits::{HardwareIo, Sysfs};
use std::path::Path;

/// Hardware platform / EC controller vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DeviceVendor {
    Clevo,
    Uniwill,
    #[default]
    Unsupported,
}

impl DeviceVendor {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Clevo => "clevo",
            Self::Uniwill => "uniwill",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Laptop brand/manufacturer identified from DMI tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LaptopManufacturer {
    Tuxedo,
    Xmg,
    PcSpecialist,
    Uniwill,
    Mechrevo,
    #[default]
    Unknown,
}

impl LaptopManufacturer {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Tuxedo => "TUXEDO",
            Self::Xmg => "XMG",
            Self::PcSpecialist => "PCSpecialist",
            Self::Uniwill => "Uniwill",
            Self::Mechrevo => "MECHREVO",
            Self::Unknown => "Unknown",
        }
    }
}

/// Supported hardware device models matching baseline `UniwillDeviceID`.
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UniwillDeviceID {
    IBP17G6,
    PULSE1403,
    PULSE1404,
    IBP14G6_TUX,
    IBP14G6_TRX,
    IBP14G6_TQF,
    IBP14G7_AQF_ARX,
    IBPG8,
    IBPG10AMD,
    PULSE1502,
    AURA14G3,
    AURA15G3,
    POLARIS1XA02,
    POLARIS1XI02,
    POLARIS1XA03,
    POLARIS1XI03,
    POLARIS1XA05,
    STELLARIS1XA03,
    STELLARIS1XI03,
    STELLARIS1XI04,
    STEPOL1XA04,
    STELLARIS1XI05,
    STELLARIS1XA05,
    STELLARIS16I06,
    STELLARIS17I06,
    STELLSL15A06,
    STELLSL15I06,
    STELLARIS16A07,
    STELLARIS16I07,
    GEMINI17I04,
    IBM15A10,
    SIRIUS1601,
    SIRIUS1602,
    XNE16E25,
    XNE16A25,
    PCS_X6FR559Y,
}

impl UniwillDeviceID {
    pub fn model_name(&self) -> &'static str {
        match self {
            Self::IBP17G6 => "InfinityBook Pro 17 Gen6",
            Self::IBP14G6_TUX | Self::IBP14G6_TRX | Self::IBP14G6_TQF => "InfinityBook Pro 14 Gen6",
            Self::IBP14G7_AQF_ARX => "InfinityBook Pro 14 Gen7",
            Self::IBPG8 => "InfinityBook Pro Gen8",
            Self::IBPG10AMD => "InfinityBook Pro Gen10 AMD",
            Self::IBM15A10 => "InfinityBook Metal 15 Gen10 AMD",
            Self::PULSE1403 => "Pulse 14 Gen3",
            Self::PULSE1404 => "Pulse 14 Gen4",
            Self::PULSE1502 => "Pulse 15 Gen2",
            Self::AURA14G3 => "Aura 14 Gen3",
            Self::AURA15G3 => "Aura 15 Gen3",
            Self::POLARIS1XA02 => "Polaris 15/17 AMD Gen2",
            Self::POLARIS1XI02 => "Polaris 15/17 Intel Gen2",
            Self::POLARIS1XA03 => "Polaris 15/17 AMD Gen3",
            Self::POLARIS1XI03 => "Polaris 15/17 Intel Gen3",
            Self::POLARIS1XA05 => "Polaris 15/17 AMD Gen5",
            Self::STELLARIS1XA03 => "Stellaris 15/17 AMD Gen3",
            Self::STELLARIS1XI03 => "Stellaris 15/17 Intel Gen3",
            Self::STELLARIS1XI04 => "Stellaris 15/17 Intel Gen4",
            Self::STEPOL1XA04 => "Stellaris/Polaris AMD Gen4",
            Self::STELLARIS1XI05 => "Stellaris 15/17 Intel Gen5",
            Self::STELLARIS1XA05 => "Stellaris 15/17 AMD Gen5",
            Self::STELLARIS16I06 => "Stellaris 16 Intel Gen6",
            Self::STELLARIS17I06 => "Stellaris 17 Intel Gen6",
            Self::STELLSL15A06 => "Stellaris Slim 15 AMD Gen6",
            Self::STELLSL15I06 => "Stellaris Slim 15 Intel Gen6",
            Self::STELLARIS16A07 => "Stellaris 16 AMD Gen7",
            Self::STELLARIS16I07 => "Stellaris 16 Intel Gen7",
            Self::GEMINI17I04 => "Gemini 17 Intel Gen4",
            Self::SIRIUS1601 => "Sirius 16 Gen1",
            Self::SIRIUS1602 => "Sirius 16 Gen2",
            Self::XNE16E25 => "NEO 16 Intel E25",
            Self::XNE16A25 => "NEO 16 AMD A25",
            Self::PCS_X6FR559Y => "X6FR559Y",
        }
    }

    pub fn year(&self) -> &'static str {
        match self {
            Self::IBP17G6 | Self::IBP14G6_TUX | Self::IBP14G6_TRX | Self::IBP14G6_TQF => "2021",
            Self::IBP14G7_AQF_ARX | Self::PULSE1502 | Self::POLARIS1XA02 | Self::POLARIS1XI02 => {
                "2022"
            }
            Self::IBPG8
            | Self::PULSE1403
            | Self::AURA14G3
            | Self::AURA15G3
            | Self::POLARIS1XA03
            | Self::POLARIS1XI03
            | Self::STELLARIS1XA03
            | Self::STELLARIS1XI03
            | Self::STELLARIS1XI04 => "2023",
            Self::PULSE1404
            | Self::STEPOL1XA04
            | Self::STELLARIS1XI05
            | Self::STELLARIS1XA05
            | Self::STELLARIS16I06
            | Self::STELLARIS17I06
            | Self::STELLSL15A06
            | Self::STELLSL15I06
            | Self::GEMINI17I04
            | Self::SIRIUS1601 => "2024",
            Self::IBPG10AMD
            | Self::IBM15A10
            | Self::POLARIS1XA05
            | Self::STELLARIS16A07
            | Self::STELLARIS16I07
            | Self::SIRIUS1602
            | Self::XNE16E25
            | Self::XNE16A25
            | Self::PCS_X6FR559Y => "2025",
        }
    }

    pub fn default_brand(&self) -> LaptopManufacturer {
        match self {
            Self::XNE16E25 | Self::XNE16A25 => LaptopManufacturer::Xmg,
            Self::PCS_X6FR559Y => LaptopManufacturer::PcSpecialist,
            _ => LaptopManufacturer::Tuxedo,
        }
    }
}

/// Supported device SKUs whitelist matching baseline `Utils.hpp`
pub const SUPPORTED_DEVICE_SKUS: &[&str] = &[
    "STELLARIS16A07",
    "STELLARIS16I07",
    "XNE16E25",
    "XNE16A25",
    "X6FR559Y",
    "IBP14A10MK1 / IBP15A10MK1",
    "IIBP14A10MK1 / IBP15A10MK1",
];

/// Devices supporting Aquaris liquid water cooler matching baseline `UccDBusService.cpp`
pub const WATER_COOLER_DEVICES: &[UniwillDeviceID] = &[
    UniwillDeviceID::STELLARIS1XI04,
    UniwillDeviceID::STEPOL1XA04,
    UniwillDeviceID::STELLARIS1XI05,
    UniwillDeviceID::STELLARIS16I06,
    UniwillDeviceID::STELLARIS17I06,
    UniwillDeviceID::STELLARIS16A07,
    UniwillDeviceID::PCS_X6FR559Y,
    UniwillDeviceID::XNE16A25,
    UniwillDeviceID::XNE16E25,
    UniwillDeviceID::STELLARIS16I07,
];

/// Devices where cTGP adjustment is hidden matching baseline `UccDBusService.cpp`
pub const CTGP_HIDDEN_DEVICES: &[UniwillDeviceID] = &[
    UniwillDeviceID::IBP14G6_TUX,
    UniwillDeviceID::IBP14G6_TRX,
    UniwillDeviceID::IBP14G6_TQF,
    UniwillDeviceID::IBP14G7_AQF_ARX,
    UniwillDeviceID::IBPG8,
    UniwillDeviceID::IBPG10AMD,
];

/// DMI system information read from `/sys/class/dmi/id`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DmiInfo {
    pub sys_vendor: String,
    pub board_vendor: String,
    pub product_name: String,
    pub product_sku: String,
    pub board_name: String,
    pub board_version: String,
    pub bios_version: String,
}

impl DmiInfo {
    /// Project 0x1A is shared by Intel and AMD boards. Only skip the legacy
    /// switch when DMI identifies a chassis without that register.
    pub(crate) fn has_ec_lightbar_power_reg(&self) -> bool {
        disambiguate_chassis_profile(self, CpuVendor::Unknown, None).has_ec_lightbar_power_reg
    }

    /// Read DMI tables from sysfs using the provided `Sysfs` abstraction.
    pub fn read_from_sysfs(sysfs: &dyn Sysfs) -> Self {
        let base = Path::new("/sys/class/dmi/id");
        let read_field = |name: &str| -> String {
            sysfs
                .read(&base.join(name))
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };

        Self {
            sys_vendor: read_field("sys_vendor"),
            board_vendor: read_field("board_vendor"),
            product_name: read_field("product_name"),
            product_sku: read_field("product_sku"),
            board_name: read_field("board_name"),
            board_version: read_field("board_version"),
            bios_version: read_field("bios_version"),
        }
    }

    /// Reads SMBIOS/DMI identification strings from the Windows registry
    /// (`HKLM\HARDWARE\DESCRIPTION\System\BIOS`).
    #[cfg(windows)]
    pub fn read_from_windows() -> Self {
        Self::read_from_windows_registry()
    }

    #[cfg(windows)]
    fn read_from_windows_registry() -> Self {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;

        const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
        const KEY_READ: u32 = 0x0002_0019;
        const REG_SZ: u32 = 1;
        const REG_EXPAND_SZ: u32 = 2;
        const REG_MULTI_SZ: u32 = 7;
        const ERROR_SUCCESS: u32 = 0;

        #[link(name = "advapi32")]
        extern "system" {
            fn RegOpenKeyExW(
                hkey: isize,
                sub_key: *const u16,
                options: u32,
                sam_desired: u32,
                phk_result: *mut isize,
            ) -> u32;
            fn RegQueryValueExW(
                hkey: isize,
                value_name: *const u16,
                reserved: *const u32,
                lp_type: *mut u32,
                lp_data: *mut u8,
                lpcb_data: *mut u32,
            ) -> u32;
            fn RegCloseKey(hkey: isize) -> u32;
        }

        fn to_wide(s: &str) -> Vec<u16> {
            OsStr::new(s).encode_wide().chain(Some(0)).collect()
        }

        fn query_reg_string(hkey: isize, name: &str) -> String {
            let wide_name = to_wide(name);
            let mut val_type: u32 = 0;
            let mut byte_len: u32 = 0;
            // SAFETY: Probing required buffer size with null output pointer.
            let rc = unsafe {
                RegQueryValueExW(
                    hkey,
                    wide_name.as_ptr(),
                    ptr::null(),
                    &mut val_type,
                    ptr::null_mut(),
                    &mut byte_len,
                )
            };
            if rc != ERROR_SUCCESS
                || byte_len == 0
                || byte_len > 65_536
                || (val_type != REG_SZ && val_type != REG_EXPAND_SZ && val_type != REG_MULTI_SZ)
            {
                return String::new();
            }
            let word_len = (byte_len as usize).div_ceil(2);
            let mut buf = vec![0u16; word_len];
            // SAFETY: `buf` holds at least `byte_len` bytes for `RegQueryValueExW`.
            let rc = unsafe {
                RegQueryValueExW(
                    hkey,
                    wide_name.as_ptr(),
                    ptr::null(),
                    &mut val_type,
                    buf.as_mut_ptr().cast::<u8>(),
                    &mut byte_len,
                )
            };
            if rc != ERROR_SUCCESS
                || (val_type != REG_SZ && val_type != REG_EXPAND_SZ && val_type != REG_MULTI_SZ)
            {
                return String::new();
            }
            let valid_words = (byte_len as usize / 2).min(buf.len());
            let slice = &buf[..valid_words];
            if val_type == REG_MULTI_SZ {
                return slice
                    .split(|&c| c == 0)
                    .filter(|part| !part.is_empty())
                    .map(|part| String::from_utf16_lossy(part).trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
            }
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            String::from_utf16_lossy(&slice[..end]).trim().to_string()
        }

        let subkey = to_wide(r"HARDWARE\DESCRIPTION\System\BIOS");
        let mut hkey: isize = 0;
        // SAFETY: `subkey` is NUL-terminated UTF-16 and `hkey` is a valid out pointer.
        let rc =
            unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc != ERROR_SUCCESS || hkey == 0 {
            return Self::default();
        }

        let info = Self {
            sys_vendor: query_reg_string(hkey, "SystemManufacturer"),
            board_vendor: query_reg_string(hkey, "BaseBoardManufacturer"),
            product_name: query_reg_string(hkey, "SystemProductName"),
            product_sku: query_reg_string(hkey, "SystemSKU"),
            board_name: query_reg_string(hkey, "BaseBoardProduct"),
            board_version: query_reg_string(hkey, "BaseBoardVersion"),
            bios_version: query_reg_string(hkey, "BIOSVersion"),
        };
        // SAFETY: `hkey` was successfully opened by `RegOpenKeyExW`.
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        info
    }
}

/// Exact tuple for DMI quirk gating.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DmiTuple {
    pub sys_vendor: Option<&'static str>,
    pub board_vendor: Option<&'static str>,
    pub product_name: Option<&'static str>,
    pub product_sku: Option<&'static str>,
    pub board_name: Option<&'static str>,
    pub board_version: Option<&'static str>,
}

/// Hardware capabilities descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeviceCapabilities {
    pub vendor: DeviceVendor,
    pub device_id: Option<UniwillDeviceID>,
    pub number_of_fans: usize,
    pub fans_min_speed: i32,
    pub fans_off_available: bool,
    pub fan_control: bool,
    pub tdp_control: bool,
    pub webcam_switch: bool,
    pub flightmode_switch: bool,
    pub touchpad_switch: bool,
    pub water_cooler_supported: bool,
    pub charging_thresholds: bool,
    pub ctgp_supported: bool,
    pub hwp_dynamic_boost_supported: bool,
}

/// Probes the active Uniwill TDP channel count (`0..=3`) by querying `R_UW_TDP2..0` (`ISSUE-20`).
pub fn probe_uniwill_tdp_channels(hardware: &dyn HardwareIo) -> usize {
    if hardware.read_i32(requests::R_UW_TDP2).is_ok() {
        3
    } else if hardware.read_i32(requests::R_UW_TDP1).is_ok() {
        2
    } else if hardware.read_i32(requests::R_UW_TDP0).is_ok() {
        1
    } else {
        0
    }
}

/// Detects the hardware vendor from device capabilities and ioctl checks.
///
/// Complies with `FT-F01-02`: Clevo, Uniwill and Dummy are selected from
/// hardware capabilities, never from laptop marketing name.
pub fn detect_vendor(hardware: &dyn HardwareIo) -> DeviceVendor {
    if !hardware.is_available() {
        return DeviceVendor::Unsupported;
    }

    // 1. Check Uniwill driver capabilities BEFORE Clevo: some Uniwill chassis
    //    (e.g. MECHREVO YAOSHI X6AR55xY / 0x1A) also expose Clevo WMI GUID ABBC0F6D
    //    and must never be misdetected as Clevo.
    if let Ok(1) = hardware.read_i32(requests::R_HWCHECK_UW) {
        return DeviceVendor::Uniwill;
    }

    // 2. Check Clevo driver capabilities
    if let Ok(1) = hardware.read_i32(requests::R_HWCHECK_CL) {
        return DeviceVendor::Clevo;
    }

    // 3. Neither hardware interface responded
    DeviceVendor::Unsupported
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let needle_bytes = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .any(|w| w.eq_ignore_ascii_case(needle_bytes))
}

fn starts_with_ascii_case_insensitive(haystack: &str, prefix: &str) -> bool {
    haystack
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Classify the laptop brand from DMI vendor strings.
pub fn classify_manufacturer(sys_vendor: &str, board_vendor: &str) -> LaptopManufacturer {
    if contains_ascii_case_insensitive(sys_vendor, "MECHREVO")
        || contains_ascii_case_insensitive(board_vendor, "MECHREVO")
    {
        return LaptopManufacturer::Mechrevo;
    }

    if contains_ascii_case_insensitive(sys_vendor, "TUXEDO")
        || contains_ascii_case_insensitive(board_vendor, "TUXEDO")
    {
        return LaptopManufacturer::Tuxedo;
    }

    if contains_ascii_case_insensitive(sys_vendor, "Schenker")
        || contains_ascii_case_insensitive(board_vendor, "Schenker")
        || contains_ascii_case_insensitive(sys_vendor, "XMG")
        || contains_ascii_case_insensitive(board_vendor, "XMG")
    {
        return LaptopManufacturer::Xmg;
    }

    if contains_ascii_case_insensitive(sys_vendor, "PCSpecialist")
        || contains_ascii_case_insensitive(board_vendor, "PCSpecialist")
    {
        return LaptopManufacturer::PcSpecialist;
    }

    if contains_ascii_case_insensitive(sys_vendor, "Uniwill")
        || contains_ascii_case_insensitive(board_vendor, "Uniwill")
    {
        return LaptopManufacturer::Uniwill;
    }

    LaptopManufacturer::Unknown
}

/// Construct human-readable laptop model string from DMI and device identification.
pub fn build_laptop_model(
    device_id: Option<UniwillDeviceID>,
    manufacturer: LaptopManufacturer,
    dmi: &DmiInfo,
) -> String {
    // Exact Mechrevo quirk: A capabilities alias describes the controller, not the laptop branding
    if manufacturer == LaptopManufacturer::Mechrevo && !dmi.board_name.is_empty() {
        return format!("MECHREVO {}", dmi.board_name);
    }

    if let Some(id) = device_id {
        let brand = if manufacturer != LaptopManufacturer::Unknown {
            manufacturer.as_str()
        } else {
            id.default_brand().as_str()
        };
        return format!("{} {} ({})", brand, id.model_name(), id.year());
    }

    if !dmi.product_name.is_empty() {
        if manufacturer != LaptopManufacturer::Unknown {
            return format!("{} {}", manufacturer.as_str(), dmi.product_name);
        }
        if !dmi.sys_vendor.is_empty() {
            return format!("{} {}", dmi.sys_vendor, dmi.product_name);
        }
        return dmi.product_name.clone();
    }

    "Unknown Laptop".to_string()
}

/// DMI Quirks and hardware-specific policy gates.
pub struct DmiQuirks;

impl DmiQuirks {
    /// Exact DMI tuple matching gate (FT-F01-01).
    ///
    /// Every near miss (typo, prefix mismatch, different revision) strictly fails the gate.
    pub fn exact_dmi_match(dmi: &DmiInfo, required: &DmiTuple) -> bool {
        if required.sys_vendor.is_none()
            && required.board_vendor.is_none()
            && required.product_name.is_none()
            && required.product_sku.is_none()
            && required.board_name.is_none()
            && required.board_version.is_none()
        {
            return false;
        }
        if let Some(v) = required.sys_vendor {
            if dmi.sys_vendor != v {
                return false;
            }
        }
        if let Some(v) = required.board_vendor {
            if dmi.board_vendor != v {
                return false;
            }
        }
        if let Some(v) = required.product_name {
            if dmi.product_name != v {
                return false;
            }
        }
        if let Some(v) = required.product_sku {
            if dmi.product_sku != v {
                return false;
            }
        }
        if let Some(v) = required.board_name {
            if dmi.board_name != v {
                return false;
            }
        }
        if let Some(v) = required.board_version {
            if dmi.board_version != v {
                return false;
            }
        }
        true
    }

    /// Quirk: Devices with non-functional ACPI platform_profile (e.g. IBPG10AMD).
    pub fn has_acpi_platform_profile_quirk(device_id: Option<UniwillDeviceID>) -> bool {
        matches!(device_id, Some(UniwillDeviceID::IBPG10AMD))
    }

    /// Quirk: Devices with display MUX restricting prime-select (e.g. IBM15A10).
    pub fn has_display_mux_quirk(device_id: Option<UniwillDeviceID>) -> bool {
        matches!(device_id, Some(UniwillDeviceID::IBM15A10))
    }

    /// Quirk: Detection of CPU models or DMI combinations where EPP write fails.
    pub fn has_no_epp_write_quirk(dmi: &DmiInfo, cpu_model: &str) -> bool {
        // Known quirk on specific AMD mobile architectures without CPPC v2 EPP
        let is_amd = contains_ascii_case_insensitive(cpu_model, "amd");
        let is_known_epp_bug = dmi.board_name.contains("NO_EPP_SUPPORT");
        is_amd && is_known_epp_bug
    }
}

/// CPU silicon vendor used to disambiguate colliding EC ProjectIDs (e.g. `0x1A` Intel vs AMD).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CpuVendor {
    Intel,
    Amd,
    #[default]
    Unknown,
}

impl CpuVendor {
    /// Parses a CPU vendor identifier from `/proc/cpuinfo` `vendor_id` (`GenuineIntel`,
    /// `AuthenticAMD`) or a human-readable CPU model string.
    pub fn from_str_hint(raw: &str) -> Self {
        if contains_ascii_case_insensitive(raw, "intel") {
            Self::Intel
        } else if contains_ascii_case_insensitive(raw, "amd") {
            Self::Amd
        } else {
            Self::Unknown
        }
    }

    /// Reads CPU vendor from `/proc/cpuinfo` via [`Sysfs`].
    ///
    /// Uses [`Sysfs::read_prefix`] so systems with 32+ logical CPUs (where `/proc/cpuinfo`
    /// exceeds the 64 KiB `SysfsRoot` full-read limit) still resolve `vendor_id` reliably.
    pub fn read_from_sysfs(sysfs: &dyn Sysfs) -> Self {
        const CPUINFO_VENDOR_PREFIX_BYTES: usize = 8 * 1024;
        let Ok(raw) = sysfs.read_prefix(Path::new("/proc/cpuinfo"), CPUINFO_VENDOR_PREFIX_BYTES)
        else {
            return Self::Unknown;
        };
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("vendor_id") {
                if let Some((_, val)) = rest.split_once(':') {
                    let parsed = Self::from_str_hint(val);
                    if parsed != Self::Unknown {
                        return parsed;
                    }
                }
            }
        }
        Self::Unknown
    }
}

/// Disambiguated Uniwill chassis family for `0x1A` (`ProjectID = 13 << 1`) and related boards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChassisFamily {
    /// Intel `X6AR55xY` / `X6AR5xxY` / `X6AR5xxY_mLED` (`IDY_7Y`, MECHREVO YAOSHI,
    /// XMG NEO 16 E25, TUXEDO Stellaris 16 Gen7 Intel).
    IntelX6AR55xY,
    /// AMD `X6FR5xxY` / `X6FR57TY` / `X6FR559Y` (MECHREVO AMD, XMG NEO 16 A25,
    /// TUXEDO Stellaris 16 Gen7 AMD, PCSpecialist Recoil 16 AMD).
    AmdX6FR5xxY,
    /// Generic or legacy chassis without `0x1A` Intel/AMD collision.
    Generic,
}

/// Hardware chassis profile capturing platform-specific EC quirks for disambiguated models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChassisProfile {
    pub family: ChassisFamily,
    pub cpu_vendor: CpuVendor,
    /// Whether `0x07C6` contains shared firmware bits (e.g. EC 77.0 `BIT(6)` power button,
    /// ERM battery flags `BIT(3..4)`) and must only be modified via RMW on `BIT(2)` (`0x04`).
    pub requires_0x07c6_rmw: bool,
    /// Whether the chassis uses `CUME` (`0x0727 BIT(6)`) + `UFME` (`0x0751 BIT(7)`) custom mode.
    pub cume_capable: bool,
    /// Whether battery protection uses `0x07A6` charge modes rather than `0x07B9` percentage limits.
    pub uses_charge_modes: bool,
    /// Whether the board/VBIOS supports NVIDIA Advanced Optimus / DDS (`MXDM(4)`).
    /// Confirmed `false` on `X6AR55xY` (`U27 pin A3 = STRAP5_DDS#`, VBIOS `98.03.5E.00.5C`).
    pub supports_dds: bool,
    /// Whether the EC exposes a physical webcam kill-switch GPIO (`0x0761`).
    /// Confirmed `false` on `X6AR55xY` (no CAM/CCD GPIO on `U27`).
    pub has_ec_webcam_switch: bool,
    /// Whether the EC uses legacy `0x0748` (`LIGHTBAR_AC_CTRL`) instead of `0x0769..=0x076B`/`0x078C`.
    pub has_ec_lightbar_power_reg: bool,
    /// Whether the EC implements lower charge threshold register `0x07D0` (`CHARGE_LIMIT_DOWN`).
    pub has_charge_start_reg: bool,
    /// Number of physical PWM/tachometer fan channels wired to the EC.
    pub fan_channel_count: u8,
    /// Factory notebook base TGP (W) for the reference dGPU VBIOS (`0` if unspecified).
    pub gpu_base_tgp_w: u16,
    /// Factory maximum dGPU power limit including Dynamic Boost (W, `0` if unspecified).
    pub gpu_max_tgp_w: u16,
    /// Factory maximum dGPU operating temperature (°C, `0` if unspecified).
    pub gpu_max_temp_c: u8,
}

impl ChassisProfile {
    pub const fn intel_x6ar55xy() -> Self {
        Self {
            family: ChassisFamily::IntelX6AR55xY,
            cpu_vendor: CpuVendor::Intel,
            requires_0x07c6_rmw: true,
            cume_capable: true,
            uses_charge_modes: true,
            supports_dds: false,
            has_ec_webcam_switch: false,
            has_ec_lightbar_power_reg: false,
            has_charge_start_reg: false,
            fan_channel_count: 2,
            gpu_base_tgp_w: 150,
            gpu_max_tgp_w: 175,
            gpu_max_temp_c: 89,
        }
    }

    pub const fn amd_x6fr5xxy() -> Self {
        Self {
            family: ChassisFamily::AmdX6FR5xxY,
            cpu_vendor: CpuVendor::Amd,
            requires_0x07c6_rmw: true,
            cume_capable: true,
            uses_charge_modes: true,
            supports_dds: true,
            has_ec_webcam_switch: true,
            has_ec_lightbar_power_reg: true,
            has_charge_start_reg: true,
            fan_channel_count: 2,
            gpu_base_tgp_w: 0,
            gpu_max_tgp_w: 0,
            gpu_max_temp_c: 0,
        }
    }

    pub const fn generic(cpu_vendor: CpuVendor) -> Self {
        Self {
            family: ChassisFamily::Generic,
            cpu_vendor,
            requires_0x07c6_rmw: true,
            cume_capable: false,
            uses_charge_modes: false,
            supports_dds: true,
            has_ec_webcam_switch: true,
            has_ec_lightbar_power_reg: true,
            has_charge_start_reg: true,
            fan_channel_count: 2,
            gpu_base_tgp_w: 0,
            gpu_max_tgp_w: 0,
            gpu_max_temp_c: 0,
        }
    }
}

/// Exact 4-field DMI tuple for the MECHREVO `YAOSHI Series-X6AR55xY` alias.
const MECHREVO_EXACT_TUPLE: DmiTuple = DmiTuple {
    sys_vendor: Some("MECHREVO"),
    board_vendor: None,
    product_name: None,
    product_sku: Some("0001"),
    board_name: Some("YAOSHI Series-X6AR55xY"),
    board_version: Some("Standard"),
};

/// Known MECHREVO Intel `X6AR5*` DMI `board_name` values (excluding the exact 4-field
/// `YAOSHI Series-X6AR55xY` tuple which is gated strictly on all 4 DMI fields).
const MECHREVO_INTEL_BOARD_NAMES: &[&str] = &[
    "X6AR55xY",
    "X6AR55xY_mLED",
    "YAOSHI Series-X6AR55xY_mLED",
    "X6AR5xxY",
    "X6AR5xxY_mLED",
    "YAOSHI Series-X6AR5xxY",
    "YAOSHI Series-X6AR5xxY_mLED",
];

/// Known MECHREVO AMD `X6FR5*` DMI `board_name` values.
const MECHREVO_AMD_BOARD_NAMES: &[&str] = &[
    "X6FR5xxY",
    "X6FR57TY",
    "X6FR559Y",
    "YAOSHI Series-X6FR5xxY",
    "YAOSHI Series-X6FR57TY",
    "YAOSHI Series-X6FR559Y",
];

fn match_mechrevo_expanded_board(dmi: &DmiInfo) -> Option<UniwillDeviceID> {
    if classify_manufacturer(&dmi.sys_vendor, &dmi.board_vendor) != LaptopManufacturer::Mechrevo {
        return None;
    }
    let board = dmi.board_name.trim();
    if MECHREVO_INTEL_BOARD_NAMES
        .iter()
        .any(|name| board.eq_ignore_ascii_case(name))
    {
        return Some(UniwillDeviceID::STELLARIS16I07);
    }
    if MECHREVO_AMD_BOARD_NAMES
        .iter()
        .any(|name| board.eq_ignore_ascii_case(name))
    {
        return Some(UniwillDeviceID::STELLARIS16A07);
    }
    None
}

/// Disambiguates Intel `X6AR55xY` (`IDY_7Y`) vs AMD `X6FR5xxY` chassis that share EC
/// `ProjectID = 0x1A` (`13 << 1`), using DMI `board_name` (highest priority) and [`CpuVendor`].
pub fn disambiguate_chassis_profile(
    dmi: &DmiInfo,
    cpu_vendor: CpuVendor,
    project_id: Option<u32>,
) -> ChassisProfile {
    let board = dmi.board_name.trim();
    let is_intel_board = starts_with_ascii_case_insensitive(board, "X6AR5")
        || contains_ascii_case_insensitive(board, "-X6AR5");
    if is_intel_board {
        return if cpu_vendor == CpuVendor::Amd {
            ChassisProfile::generic(cpu_vendor)
        } else {
            ChassisProfile::intel_x6ar55xy()
        };
    }

    let is_amd_board = starts_with_ascii_case_insensitive(board, "X6FR5")
        || contains_ascii_case_insensitive(board, "-X6FR5");
    if is_amd_board {
        return if cpu_vendor == CpuVendor::Intel {
            ChassisProfile::generic(cpu_vendor)
        } else {
            ChassisProfile::amd_x6fr5xxy()
        };
    }

    match identify_device(dmi, None) {
        Some(UniwillDeviceID::STELLARIS16I07 | UniwillDeviceID::XNE16E25) => {
            return if cpu_vendor == CpuVendor::Amd {
                ChassisProfile::generic(cpu_vendor)
            } else {
                ChassisProfile::intel_x6ar55xy()
            };
        }
        Some(
            UniwillDeviceID::STELLARIS16A07
            | UniwillDeviceID::XNE16A25
            | UniwillDeviceID::PCS_X6FR559Y,
        ) => {
            return if cpu_vendor == CpuVendor::Intel {
                ChassisProfile::generic(cpu_vendor)
            } else {
                ChassisProfile::amd_x6fr5xxy()
            };
        }
        _ => {}
    }

    if project_id == Some(crate::uwcc::CHASSIS_PROJECT_0X1A) {
        return match cpu_vendor {
            CpuVendor::Intel => ChassisProfile::intel_x6ar55xy(),
            CpuVendor::Amd => ChassisProfile::amd_x6fr5xxy(),
            CpuVendor::Unknown => ChassisProfile::generic(CpuVendor::Unknown),
        };
    }

    ChassisProfile::generic(cpu_vendor)
}

/// Check whether the laptop is a whitelisted supported device matching baseline `Utils.hpp`.
pub fn is_device_supported(dmi: &DmiInfo) -> bool {
    if DmiQuirks::exact_dmi_match(dmi, &MECHREVO_EXACT_TUPLE) {
        return true;
    }

    if match_mechrevo_expanded_board(dmi).is_some() {
        return true;
    }

    SUPPORTED_DEVICE_SKUS.contains(&dmi.product_sku.as_str())
        || SUPPORTED_DEVICE_SKUS.contains(&dmi.product_name.as_str())
}

fn match_sku(sku: &str) -> Option<UniwillDeviceID> {
    match sku {
        "IBS1706" => Some(UniwillDeviceID::IBP17G6),
        "IBP1XI08MK1" | "IBP1XI08MK2" | "IBP14I08MK2" | "IBP16I08MK2" | "OMNIA08IMK2" => {
            Some(UniwillDeviceID::IBPG8)
        }
        "IBP14A10MK1 / IBP15A10MK1" | "IIBP14A10MK1 / IBP15A10MK1" => {
            Some(UniwillDeviceID::IBPG10AMD)
        }
        "POLARIS1XA02" => Some(UniwillDeviceID::POLARIS1XA02),
        "POLARIS1XI02" => Some(UniwillDeviceID::POLARIS1XI02),
        "POLARIS1XA03" => Some(UniwillDeviceID::POLARIS1XA03),
        "POLARIS1XI03" => Some(UniwillDeviceID::POLARIS1XI03),
        "STELLARIS1XA03" => Some(UniwillDeviceID::STELLARIS1XA03),
        "STEPOL1XA04" => Some(UniwillDeviceID::STEPOL1XA04),
        "STELLARIS1XI03" => Some(UniwillDeviceID::STELLARIS1XI03),
        "STELLARIS1XI04" => Some(UniwillDeviceID::STELLARIS1XI04),
        "PULSE1502" => Some(UniwillDeviceID::PULSE1502),
        "PULSE1403" => Some(UniwillDeviceID::PULSE1403),
        "PULSE1404" => Some(UniwillDeviceID::PULSE1404),
        "STELLARIS1XI05" => Some(UniwillDeviceID::STELLARIS1XI05),
        "POLARIS1XA05" => Some(UniwillDeviceID::POLARIS1XA05),
        "STELLARIS1XA05" => Some(UniwillDeviceID::STELLARIS1XA05),
        "STELLARIS16I06" => Some(UniwillDeviceID::STELLARIS16I06),
        "STELLARIS17I06" => Some(UniwillDeviceID::STELLARIS17I06),
        "STELLSL15A06" => Some(UniwillDeviceID::STELLSL15A06),
        "STELLSL15I06" => Some(UniwillDeviceID::STELLSL15I06),
        "AURA14GEN3" => Some(UniwillDeviceID::AURA14G3),
        "AURA15GEN3" => Some(UniwillDeviceID::AURA15G3),
        "STELLARIS16A07" => Some(UniwillDeviceID::STELLARIS16A07),
        "STELLARIS16I07" => Some(UniwillDeviceID::STELLARIS16I07),
        "XNE16A25" => Some(UniwillDeviceID::XNE16A25),
        "XNE16E25" => Some(UniwillDeviceID::XNE16E25),
        "GEMINI17I04" | "GEMINIGEN4I" => Some(UniwillDeviceID::GEMINI17I04),
        "IBM15A10" => Some(UniwillDeviceID::IBM15A10),
        "SIRIUS1601" => Some(UniwillDeviceID::SIRIUS1601),
        "SIRIUS1602" => Some(UniwillDeviceID::SIRIUS1602),
        "X6FR559Y" => Some(UniwillDeviceID::PCS_X6FR559Y),
        _ => None,
    }
}

/// Identifies the specific Uniwill device ID from DMI and hardware descriptors.
pub fn identify_device(
    dmi: &DmiInfo,
    hardware: Option<&dyn HardwareIo>,
) -> Option<UniwillDeviceID> {
    // 1. Exact Mechrevo four-field alias
    if DmiQuirks::exact_dmi_match(dmi, &MECHREVO_EXACT_TUPLE) {
        return Some(UniwillDeviceID::STELLARIS16I07);
    }

    // 1b. Expanded MECHREVO DMI board_name matching (X6AR5xxY / X6AR5xxY_mLED / X6FR5*)
    if let Some(id) = match_mechrevo_expanded_board(dmi) {
        return Some(id);
    }

    // 2. SKU matching table
    if let Some(id) = match_sku(&dmi.product_sku) {
        return Some(id);
    }

    // 3. Product name matching table
    if let Some(id) = match_sku(&dmi.product_name) {
        return Some(id);
    }

    // 4. UWID (Uniwill WMI interface) model ID check via ioctl
    if let Some(hw) = hardware {
        if let Ok(model_id) = hw.read_i32(requests::R_UW_MODEL_ID) {
            match model_id {
                0x13 => return Some(UniwillDeviceID::IBP14G6_TUX),
                0x12 => return Some(UniwillDeviceID::IBP14G6_TRX),
                0x14 => return Some(UniwillDeviceID::IBP14G6_TQF),
                0x17 => return Some(UniwillDeviceID::IBP14G7_AQF_ARX),
                _ => {}
            }
        }
    }

    None
}

/// Checks if Aquaris liquid water cooler is supported for the device.
pub fn is_water_cooler_supported(device_id: Option<UniwillDeviceID>) -> bool {
    match device_id {
        Some(id) => WATER_COOLER_DEVICES.contains(&id),
        None => false,
    }
}

/// Checks if cTGP adjustment is supported.
pub fn is_ctgp_supported(device_id: Option<UniwillDeviceID>, sysfs: Option<&dyn Sysfs>) -> bool {
    if let Some(id) = device_id {
        if CTGP_HIDDEN_DEVICES.contains(&id) {
            return false;
        }
    }
    if let Some(s) = sysfs {
        return s.exists(Path::new(
            "/sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset",
        )) || s.exists(Path::new(
            "/sys/devices/platform/tuxedo_nvidia_ctgp/ctgp_offset",
        ));
    }
    device_id.is_some()
}

/// Checks if Intel HWP dynamic boost is supported.
pub fn is_hwp_dynamic_boost_supported(sysfs: &dyn Sysfs) -> bool {
    sysfs.exists(Path::new(
        "/sys/devices/system/cpu/intel_pstate/hwp_dynamic_boost",
    ))
}

pub(crate) fn detect_device_capabilities_with_tdp(
    hardware: &dyn HardwareIo,
    dmi: Option<&DmiInfo>,
    sysfs: Option<&dyn Sysfs>,
) -> (DeviceCapabilities, usize) {
    let vendor = detect_vendor(hardware);

    match vendor {
        DeviceVendor::Clevo => {
            let ctgp = is_ctgp_supported(None, sysfs);
            let hwp = sysfs.map(is_hwp_dynamic_boost_supported).unwrap_or(false);
            (
                DeviceCapabilities {
                    vendor,
                    device_id: None,
                    number_of_fans: 3,
                    fans_min_speed: 20,
                    fans_off_available: true,
                    fan_control: true,
                    tdp_control: false,
                    webcam_switch: true,
                    flightmode_switch: true,
                    touchpad_switch: true,
                    water_cooler_supported: false,
                    charging_thresholds: false,
                    ctgp_supported: ctgp,
                    hwp_dynamic_boost_supported: hwp,
                },
                0,
            )
        }
        DeviceVendor::Uniwill => {
            let empty_dmi = DmiInfo::default();
            let device_id = identify_device(dmi.unwrap_or(&empty_dmi), Some(hardware));
            let min_speed = hardware
                .read_i32(requests::R_UW_FANS_MIN_SPEED)
                .unwrap_or(0)
                .clamp(0, 100);
            let off_available = hardware
                .read_i32(requests::R_UW_FANS_OFF_AVAILABLE)
                .map(|v| v == 1)
                .unwrap_or(false);

            let water_cooler = is_water_cooler_supported(device_id);
            let ctgp = is_ctgp_supported(device_id, sysfs);
            let hwp = sysfs.map(is_hwp_dynamic_boost_supported).unwrap_or(false);
            let tdp_channels = probe_uniwill_tdp_channels(hardware);

            (
                DeviceCapabilities {
                    vendor,
                    device_id,
                    number_of_fans: 2,
                    fans_min_speed: min_speed,
                    fans_off_available: off_available,
                    fan_control: true,
                    tdp_control: tdp_channels > 0,
                    webcam_switch: false,
                    flightmode_switch: false,
                    touchpad_switch: false,
                    water_cooler_supported: water_cooler,
                    charging_thresholds: true,
                    ctgp_supported: ctgp,
                    hwp_dynamic_boost_supported: hwp,
                },
                tdp_channels,
            )
        }
        DeviceVendor::Unsupported => (
            DeviceCapabilities {
                vendor: DeviceVendor::Unsupported,
                device_id: None,
                number_of_fans: 0,
                fans_min_speed: 0,
                fans_off_available: false,
                fan_control: false,
                tdp_control: false,
                webcam_switch: false,
                flightmode_switch: false,
                touchpad_switch: false,
                water_cooler_supported: false,
                charging_thresholds: false,
                ctgp_supported: false,
                hwp_dynamic_boost_supported: false,
            },
            0,
        ),
    }
}

/// Detect device capabilities from hardware interface, DMI data, and sysfs.
///
/// When the hardware interface is unavailable or unsupported, produces an honest
/// fail-closed unsupported state with zero active features (FT-F01-03).
pub fn detect_device_capabilities(
    hardware: &dyn HardwareIo,
    dmi: Option<&DmiInfo>,
    sysfs: Option<&dyn Sysfs>,
) -> DeviceCapabilities {
    detect_device_capabilities_with_tdp(hardware, dmi, sysfs).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::{MockHardwareIo, MockSysfs};

    #[test]
    fn detect_vendor_prefers_uniwill_when_both_uw_and_cl_present() {
        let hw = MockHardwareIo::new();
        hw.set_i32_read(requests::R_HWCHECK_CL, 1);
        hw.set_i32_read(requests::R_HWCHECK_UW, 1);
        assert_eq!(detect_vendor(&hw), DeviceVendor::Uniwill);
    }

    #[test]
    fn expanded_mechrevo_board_names_supported_and_identified() {
        for intel_board in ["X6AR5xxY", "X6AR5xxY_mLED", "YAOSHI Series-X6AR5xxY_mLED"] {
            let dmi = DmiInfo {
                sys_vendor: "MECHREVO".into(),
                board_name: intel_board.into(),
                ..Default::default()
            };
            assert!(
                is_device_supported(&dmi),
                "{intel_board} should be supported"
            );
            assert_eq!(
                identify_device(&dmi, None),
                Some(UniwillDeviceID::STELLARIS16I07),
                "{intel_board} should map to STELLARIS16I07"
            );
        }

        for amd_board in ["X6FR5xxY", "X6FR57TY", "X6FR559Y"] {
            let dmi = DmiInfo {
                sys_vendor: "MECHREVO".into(),
                board_name: amd_board.into(),
                ..Default::default()
            };
            assert!(is_device_supported(&dmi), "{amd_board} should be supported");
            assert_eq!(
                identify_device(&dmi, None),
                Some(UniwillDeviceID::STELLARIS16A07),
                "{amd_board} should map to STELLARIS16A07"
            );
        }

        // Non-MECHREVO vendor with MECHREVO board name does not match MECHREVO alias
        let non_mechrevo = DmiInfo {
            sys_vendor: "OtherVendor".into(),
            board_name: "X6FR5xxY".into(),
            ..Default::default()
        };
        assert!(!is_device_supported(&non_mechrevo));
        assert_eq!(identify_device(&non_mechrevo, None), None);
    }

    #[test]
    fn disambiguate_chassis_profile_intel_vs_amd_and_cpu_vendor() {
        let intel_dmi = DmiInfo {
            sys_vendor: "MECHREVO".into(),
            board_name: "YAOSHI Series-X6AR55xY".into(),
            ..Default::default()
        };
        assert_eq!(
            disambiguate_chassis_profile(&intel_dmi, CpuVendor::Intel, Some(0x1A)).family,
            ChassisFamily::IntelX6AR55xY
        );
        // Contradictory board_name (Intel) + CPU vendor (AMD) fails safe to Generic
        assert_eq!(
            disambiguate_chassis_profile(&intel_dmi, CpuVendor::Amd, Some(0x1A)).family,
            ChassisFamily::Generic
        );

        let amd_dmi = DmiInfo {
            sys_vendor: "MECHREVO".into(),
            board_name: "X6FR57TY".into(),
            ..Default::default()
        };
        assert_eq!(
            disambiguate_chassis_profile(&amd_dmi, CpuVendor::Amd, Some(0x1A)).family,
            ChassisFamily::AmdX6FR5xxY
        );
        // Contradictory board_name (AMD) + CPU vendor (Intel) fails safe to Generic
        assert_eq!(
            disambiguate_chassis_profile(&amd_dmi, CpuVendor::Intel, Some(0x1A)).family,
            ChassisFamily::Generic
        );

        // Fallback to project_id 0x1A + CPU vendor when board_name is unknown
        let empty_dmi = DmiInfo::default();
        assert_eq!(
            disambiguate_chassis_profile(&empty_dmi, CpuVendor::Intel, Some(0x1A)).family,
            ChassisFamily::IntelX6AR55xY
        );
        assert_eq!(
            disambiguate_chassis_profile(&empty_dmi, CpuVendor::Amd, Some(0x1A)).family,
            ChassisFamily::AmdX6FR5xxY
        );

        // CpuVendor::read_from_sysfs parses /proc/cpuinfo
        let sysfs = MockSysfs::new();
        sysfs.set_file(
            "/proc/cpuinfo",
            "processor	: 0
vendor_id	: GenuineIntel
",
        );
        assert_eq!(CpuVendor::read_from_sysfs(&sysfs), CpuVendor::Intel);
        sysfs.set_file(
            "/proc/cpuinfo",
            "processor	: 0
vendor_id	: AuthenticAMD
",
        );
        assert_eq!(CpuVendor::read_from_sysfs(&sysfs), CpuVendor::Amd);

        // Phase-2 regression: conflicting Intel device ID + AMD CPU on 0x1A must fail-safe to Generic
        let conflicting_dmi = DmiInfo {
            product_sku: "STELLARIS16I07".into(),
            ..DmiInfo::default()
        };
        assert_eq!(
            disambiguate_chassis_profile(&conflicting_dmi, CpuVendor::Amd, Some(0x1A)).family,
            ChassisFamily::Generic
        );
        // Case-insensitive X6AR5 / X6FR5 board matching
        let lower_x6fr = DmiInfo {
            board_name: "yaoshi series-x6fr559y".into(),
            ..DmiInfo::default()
        };
        assert_eq!(
            disambiguate_chassis_profile(&lower_x6fr, CpuVendor::Amd, Some(0x1A)).family,
            ChassisFamily::AmdX6FR5xxY
        );
    }
}
