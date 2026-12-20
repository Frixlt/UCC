// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Rust `/dev/uwcc` platform backend (`M14` / `ADR-05`).
//!
//! Provides clean-room userspace EC/ACPI control for Uniwill chassis (specifically
//! `0x1A` / MECHREVO YAOSHI X6AR55xY): `SMRW` limits parsing, tear-free tachometer RPM,
//! `PL1`/`PL2`/`PL4` (including `0x0727 BIT(7)` `pl4_doubled` scaling) & `TCC` offset
//! (`0x0786`/`0x0463`), `cTGP`/`Dynamic Boost` (`0x0743..=0x0746`, live `0x0788`/`0x07D5`),
//! `PWUP`, `RamFan 1.5` 96-byte curves (`0x0F00..=0x0F5F`), charging thresholds (`0x07D0`/`0x07B9`)
//! & battery profiles (`0x07A6`), EC switches (`Fn Lock` `0x074E BIT(4)`, `Win Lock`,
//! lightbar AC control `0x0748`, USB sleep charging `0x0767 BIT(4)`), USB RGB+IR UVC webcam
//! toggle over [`Sysfs`], and WMI-to-uinput hotkey event translation.

pub mod ramfan;
pub mod uapi;
pub mod webcam;
pub mod wmi_events;

pub use ramfan::{
    ec_duty_to_percent, encode_fan_table, percent_to_ec_duty, EncodedRamFanTable, RamFanController,
    RamFanCurve, RamFanPoint, RamFanTableMode, RAMFAN_BASE, RAMFAN_END, RAMFAN_HYSTERESIS_C,
    RAMFAN_MAX_TEMP_C, RAMFAN_PADDING_TEMP, RAMFAN_POINTS,
};
#[cfg(unix)]
pub use uapi::UWCC_DEVICE_OPEN_FLAGS;
pub use uapi::{
    MockUwccTransport, UwccDevice, UwccEcReg, UwccGpuPower, UwccHeartbeat, UwccInfo, UwccMuxState,
    UwccPwup, UwccSmrw, UwccTransport, UwccTransportWrite, UwccWmiEvent, UWCC_API_VERSION,
    UWCC_DEADMAN_DEFAULT_MS, UWCC_DEADMAN_MAX_MS, UWCC_DEADMAN_MIN_MS, UWCC_DEVICE_PATH,
    UWCC_FLAG_GPU_POWER_EIGHTH_WATTS, UWCC_FLAG_HAS_DEADMAN, UWCC_FLAG_HAS_DEADMAN_TOKEN,
    UWCC_FLAG_HAS_EC, UWCC_FLAG_HAS_HWMON, UWCC_FLAG_HAS_MUX, UWCC_FLAG_HAS_PWBT,
    UWCC_FLAG_HAS_PWDB, UWCC_FLAG_HAS_PWUP, UWCC_FLAG_HAS_SMRW, UWCC_FLAG_HAS_WMI_EVENTS,
    UWCC_GPU_POWER_OP_BASE_TGP, UWCC_GPU_POWER_OP_DYNAMIC_BOOST, UWCC_HB_CLAIM, UWCC_IOC_EC_READ,
    UWCC_IOC_EC_WRITE, UWCC_IOC_GET_INFO, UWCC_IOC_GPU_POWER, UWCC_IOC_HEARTBEAT, UWCC_IOC_MUX_GET,
    UWCC_IOC_MUX_SET, UWCC_IOC_PWUP, UWCC_IOC_SMRW, UWCC_MAGIC, UWCC_MUX_ACTIVE_DGPU,
    UWCC_MUX_ACTIVE_IGPU, UWCC_MUX_ACTIVE_UNKNOWN, UWCC_MUX_MODE_DGPU_ONLY, UWCC_MUX_MODE_DYNAMIC,
    UWCC_MUX_MODE_IGPU_ONLY, UWCC_MUX_MODE_MSHYBRID, UWCC_MUX_MODE_UNKNOWN, UWCC_NR_EC_READ,
    UWCC_NR_EC_WRITE, UWCC_NR_GET_INFO, UWCC_NR_GPU_POWER, UWCC_NR_HEARTBEAT, UWCC_NR_MUX_GET,
    UWCC_NR_MUX_SET, UWCC_NR_PWUP, UWCC_NR_SMRW, UWCC_SMRW_MAX_LEN, UWCC_WMI_RING_CAPACITY,
};

/// Active display panel owner reported by ACPI `MXDS(0)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MuxActiveGpu {
    Unknown,
    Igpu,
    Dgpu,
}

impl MuxActiveGpu {
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            UWCC_MUX_ACTIVE_IGPU => Self::Igpu,
            UWCC_MUX_ACTIVE_DGPU => Self::Dgpu,
            _ => Self::Unknown,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Igpu => "igpu",
            Self::Dgpu => "dgpu",
            Self::Unknown => "unknown",
        }
    }
}

/// Persistent BIOS display MUX boot mode reported/written by ACPI `MXDM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MuxBootMode {
    Unknown,
    Dynamic,
    DgpuOnly,
    IgpuOnly,
    MsHybrid,
}

impl MuxBootMode {
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            UWCC_MUX_MODE_DYNAMIC => Self::Dynamic,
            UWCC_MUX_MODE_DGPU_ONLY => Self::DgpuOnly,
            UWCC_MUX_MODE_IGPU_ONLY => Self::IgpuOnly,
            UWCC_MUX_MODE_MSHYBRID => Self::MsHybrid,
            _ => Self::Unknown,
        }
    }

    pub const fn to_raw(self) -> Option<u32> {
        match self {
            Self::Dynamic => Some(UWCC_MUX_MODE_DYNAMIC),
            Self::DgpuOnly => Some(UWCC_MUX_MODE_DGPU_ONLY),
            Self::IgpuOnly => Some(UWCC_MUX_MODE_IGPU_ONLY),
            Self::MsHybrid => Some(UWCC_MUX_MODE_MSHYBRID),
            Self::Unknown => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dynamic => "dynamic",
            Self::DgpuOnly => "dgpu_only",
            Self::IgpuOnly => "igpu_only",
            Self::MsHybrid => "mshybrid",
            Self::Unknown => "unknown",
        }
    }
}

/// Combined hardware display MUX telemetry (`MXDS(0)` + `MXDM(0)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxState {
    pub active_gpu: MuxActiveGpu,
    pub boot_mode: MuxBootMode,
}
pub use webcam::{UsbWebcamController, UsbWebcamDevice, USB_CLASS_VIDEO, USB_DEVICES_ROOT};
#[cfg(unix)]
pub use wmi_events::LinuxUinputEmitter;
pub use wmi_events::{
    hotkey_to_linux_keycode, linux_key, translate_wmi_event, wmi_code, MockUinputEmitter,
    UinputEmitter, UwccHotkeyEvent, UINPUT_DEVICE_PATH,
};

use crate::detection::{
    identify_device, is_water_cooler_supported, DeviceCapabilities, DeviceVendor, DmiInfo,
};
use crate::platform::{PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError};
use crate::traits::Sysfs;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Chassis project ID for MECHREVO YAOSHI X6AR55xY (`0x1A`).
pub const CHASSIS_PROJECT_0X1A: u32 = 0x1A;

/// Byte offset into the ACPI `SMRW` table where factory power limits reside.
pub const SMRW_POWER_LIMITS_OFFSET: u16 = 0;

/// Byte length of the native `INOU0000` `SMRW` power table (`AX20`/`AX90`/`BX90` = 12 bytes).
pub const SMRW_INOU0000_LEN: u16 = 12;

/// Byte length of the legacy extended `SMRW` power limits block (5 pairs of `u16` = 20 bytes).
pub const SMRW_POWER_LIMITS_LEN: u16 = 20;

/// Maximum physically plausible fan tachometer reading (RPM).
pub const MAX_SANE_FAN_RPM: u32 = 15_000;

/// Maximum allowed CPU TCC temperature offset in degrees Celsius (`0..=40`).
pub const MAX_TCC_OFFSET_C: u8 = 40;

/// Minimum allowed battery charge threshold percentage (`20..=100`).
pub const MIN_CHARGE_THRESHOLD_PCT: u8 = 20;

/// Maximum allowed battery charge threshold percentage (`20..=100`).
pub const MAX_CHARGE_THRESHOLD_PCT: u8 = 100;

/// Uniwill `0x1A` EC register addresses accessed via `/dev/uwcc` (`ECRR`/`ECRW`).
pub mod uwcc_ec_reg {
    pub use crate::uniwill_ec::reg::{
        AP_OEM, AP_OEM_ENABLE_MANUAL_CTRL_BIT, CHARGE_END_MASK as CHARGE_CTRL_MASK,
        CHARGE_END_THRESHOLD as CHARGE_CTRL, CHARGE_START_THRESHOLD as CHARGE_LIMIT_DOWN,
        CPU_FAN_DUTY as CPU_FAN_DUTY_WRITE, CPU_TEMP_C, CTGP_DB_CTGP_ENABLE_BIT, CTGP_DB_CTRL,
        CTGP_DB_DB_ENABLE_BIT, CTGP_DB_GENERAL_ENABLE_BIT, CTGP_OFFSET_WATTS as CTGP_WATTS,
        CUSTOM_MODE_CUME_BIT, CUSTOM_MODE_ENABLE, CUSTOM_MODE_PL4D_BIT, DB_TPP_TARGET,
        DYNAMIC_BOOST_WATTS, FAN_BOOST_BIT as FAN_MODE_BOOST_BIT, FAN_MANUAL_MODE,
        FAN_MANUAL_MODE_BIT as FAN_MODE_USER_BIT, FN_LOCK, FN_LOCK_BIT,
        GPU_FAN_DUTY as GPU_FAN_DUTY_WRITE, GPU_TEMP_C, LIGHTBAR_APP_EXISTS_BIT,
        LIGHTBAR_POWER as LIGHTBAR_AC_CTRL, LIGHTBAR_S0_OFF_BIT, PERF_MODE, PL1_WATTS, PL2_WATTS,
        PL4_WATTS,
    };

    /// Read-only CPU TCC offset readback (`0x0463`, bits `6..=0` = offset °C from TjMax).
    pub const TCC_OFFSET_READ: u16 = 0x0463;
    pub const TCC_OFFSET_MASK: u8 = 0x7F;

    /// CPU tachometer RPM high byte (`0x464`) and low byte (`0x465`).
    pub const CPU_FAN_RPM_HI: u16 = 0x0464;
    pub const CPU_FAN_RPM_LO: u16 = 0x0465;

    /// GPU tachometer RPM low byte (`0x46D`) and high byte (`0x46C`, upstream `EC_ADDR_SECOND_FAN_RPM_1/2`).
    pub const GPU_FAN_RPM_LO: u16 = 0x046D;
    pub const GPU_FAN_RPM_HI: u16 = 0x046C;

    /// Live fan duty readback registers (`0..=200` raw).
    pub const CPU_FAN_DUTY_READ: u16 = 0x075B;
    pub const GPU_FAN_DUTY_READ: u16 = 0x075C;

    /// Uniwill `0x1A` EC Custom mode activation register (`0x0706`, `0x41` = active, `0x40` = inactive).
    pub const CUSTOM_MODE_0706: u16 = 0x0706;
    pub const CUSTOM_MODE_0706_ACTIVE: u8 = 0x41;

    /// Uniwill `0x1A` Custom power mode control register (`0x0726`, `BIT(7)` = Custom power loop).
    /// Always modify via RMW to preserve protection bits (`BIT(3..6)`).
    pub const CUSTOM_MODE_CTRL: u16 = 0x0726;
    pub const CUSTOM_MODE_CTRL_BIT: u8 = 1 << 7;
    /// Liquid-cooler status & EC-published OC/PWUP boost level (`0x07C7`):
    /// `BIT(1)` = `LC_CONNECTED` (RW), `BIT(4..2)` = OC boost level `0..=7` (RO).
    pub const LC_STATUS: u16 = 0x07C7;
    pub const LC_CONNECTED_BIT: u8 = 1 << 1;
    pub const LC_OC_LEVEL_SHIFT: u8 = 2;
    pub const LC_OC_LEVEL_MASK: u8 = 0x07;
    /// Uniwill `0x1A` AC-replug shadow of `CUME` (`0x07E8 BIT(5) = 0x20`).
    /// Setting this alongside `0x0727 BIT(6)` prevents AC reconnect from dropping Custom mode.
    pub const CUSTOM_MODE_AC_SHADOW: u16 = 0x07E8;
    pub const CUSTOM_MODE_AC_SHADOW_BIT: u8 = 1 << 5;

    /// `0x0751` (`EC_ADDR_MANUAL_FAN_CTRL`) `0x1A`-specific mode bits (`BIT(4)` = `TBME`, `BIT(5)` = `HIGH`).
    pub const FAN_MODE_TURBO_BIT: u8 = 1 << 4;
    pub const FAN_MODE_HIGH_BIT: u8 = 1 << 5;

    /// Legacy software override register (non-`0x1A` Uniwill chassis; CPU VRM current limit on `0x1A`).
    pub const MODE_ENABLE: u16 = 0x0753;

    /// Read-only chassis project identifier (`0x1A` on MECHREVO X6AR55xY).
    pub const PROJECT_ID: u16 = 0x0740;
    /// `BIT(2)` of `0x0741`: EC activation handshake request (EC clears BIT(2) upon ACK).
    pub const AP_OEM_ACTIVATION_ACK_BIT: u8 = 1 << 2;
    /// `BIT(3)` of `0x0741`: `ITE_KBD_EFFECT_REACTIVE` EC keystroke forwarding enable.
    pub const KBD_REACTIVE_BIT: u8 = 1 << 3;
    /// `0x07C6` (`EC_ADDR_AP_OEM_6`): `BIT(2)` (`ENABLE_UNIVERSAL_FAN_CTRL`) latches RamFan 1.5 tables.
    pub const AP_OEM_6: u16 = 0x07C6;
    pub const AP_OEM_6_UNIVERSAL_FAN_BIT: u8 = 1 << 2;

    /// Smart Battery EC RAM telemetry registers (`u16` LE on IT5571).
    pub const BAT_PACK_VOLTAGE_LO: u16 = 0x0438;
    pub const BAT_CELL_TOPOLOGY: u16 = 0x0491;
    pub const BAT_CYCLE_COUNT_LO: u16 = 0x04A6;
    pub const BAT_TEMP_DECI_K_LO: u16 = 0x0502;
    pub const BAT_CELL4_MV_LO: u16 = 0x053A;
    pub const BAT_CELL3_MV_LO: u16 = 0x053C;
    pub const BAT_CELL2_MV_LO: u16 = 0x053E;
    pub const BAT_CELL1_MV_LO: u16 = 0x0540;

    /// AC adapter detected voltage in `0.1 V` units (`0x0448`, RO, e.g. `200` = `20.0 V`).
    pub const ADAPTER_VOLTAGE_DECI_V: u16 = 0x0448;
    /// EC AC/DC power source status (`BIT(0)` = AC/DC adapter present).
    pub const POWER_SOURCE_STATUS: u16 = 0x0490;
    /// AC adapter current/power rating register (`0x0449`, RO).
    pub const ADAPTER_CURRENT_RATING: u16 = 0x0449;
    /// AC adapter type & turbo capability flags (`0x049F`, RO).
    pub const ADAPTER_STATUS_TYPE: u16 = 0x049F;
    pub const ADAPTER_TURBO_SUPPORT_BIT: u8 = 0x02;
    pub const ADAPTER_TYPE_MASK: u8 = 0x78;

    /// USB-C PD high-power / EPR state register (`0x07AC`, RO, `ECVER >= 0x86`).
    pub const PD_HIGH_POWER_EPR: u16 = 0x07AC;
    pub const PD_EPR_ACTIVE_BIT: u8 = 0x01;
    /// DC barrel + Type-C PD connection status register (`0x07CC`).
    pub const PD_PORT_STATUS: u16 = 0x07CC;
    pub const PD_DC_CONNECTED_BIT: u8 = 0x01;
    pub const PD_TYPEC_ACTIVE_MASK: u8 = 0x36;
    /// Negotiated USB-C PD port 1/2 power limits in Watts (`0x07CD` / `0x07CE`, RO).
    pub const PD_PORT1_WATTS: u16 = 0x07CD;
    pub const PD_PORT2_WATTS: u16 = 0x07CE;

    /// LED diode vendor identification registers (`0x073D` / `0x0742`, RO).
    pub const LED_VENDOR_73D: u16 = 0x073D;
    pub const LED_VENDOR_742: u16 = 0x0742;

    /// EC capability register (`0x078E` `EC_ADDR_FAN_CTRL`): `BIT(6)` = `RamFan 1.5` capable
    /// (gates whether `0x07A7..=0x07A9` are Turbo ceilings or Battery Saver limits).
    pub const FAN_CTRL_CAPS: u16 = 0x078E;
    pub const FAN_CTRL_CAPS_RAMFAN15_BIT: u8 = 1 << 6;

    /// CPU TCC offset write register (`0x0786`, `BIT(7)` enable | `BIT(6..=0)` offset `0..=40`).
    pub const TCC_OFFSET_C: u16 = 0x0786;
    pub const TCC_OFFSET_ENABLE_BIT: u8 = 1 << 7;
    /// Read-only EC factory Turbo TDP ceiling registers (valid ONLY when `0x078E BIT(6) == 1`).
    pub const TDP_FACTORY_PL1_MAX: u16 = 0x07A7;
    pub const TDP_FACTORY_PL2_MAX: u16 = 0x07A8;
    pub const TDP_FACTORY_PL4_MAX: u16 = 0x07A9;

    /// Live cTGP offset readback (`0x0788`, RO; live cTGP = `base_tgp_w + EC[0x0788]`).
    pub const CTGP_LIVE_OFFSET: u16 = 0x0788;
    /// Live Dynamic Boost watts readback (`0x07D5`, RO).
    pub const DB_LIVE_WATTS: u16 = 0x07D5;

    /// `0x0767` (`EC_ADDR_TRIGGER`) `BIT(0)` toggles Super/Win key lock; `0x0768` (`EC_ADDR_SWITCH_STATUS`) `BIT(0)` reads it.
    pub const WIN_LOCK_TRIGGER: u16 = 0x0767;
    pub const WIN_LOCK: u16 = 0x0768;
    pub const WIN_LOCK_BIT: u8 = 1 << 0;
    /// `USB_SLEEP_CHARGING` is `BIT(4)` of `0x0767` (`EC_ADDR_TRIGGER`), strictly RMW.
    pub const USB_SLEEP_CHARGING: u16 = 0x0767;
    pub const USB_SLEEP_CHARGING_BIT: u8 = 1 << 4;

    /// Battery charging profile mode register (`0x07A6`, mask `0x30`: `0x00`/`0x10`/`0x20`).
    /// Strictly preserves `BIT(3)` (touchpad LED) and `BIT(6)` (touchpad toggle).
    pub const BATTERY_CHARGE_MODE: u16 = 0x07A6;
    pub const BATTERY_CHARGE_MODE_MASK: u8 = 0x30;
    pub const BATTERY_MODE_HIGH_CAPACITY: u8 = 0x00;
    pub const BATTERY_MODE_BALANCED: u8 = 0x10;
    pub const BATTERY_MODE_STATIONARY: u8 = 0x20;

    /// Lid logo EC persistence registers (`0x0769..=0x076B` RGB 0..=50, `0x078C` commit `0x10`,
    /// `0x07AB` brightness/exists `0x01/0x21/0x41/0x61/0x81`, `0x07C5` bit 5 logo flag).
    pub const LOGO_R: u16 = 0x0769;
    pub const LOGO_G: u16 = 0x076A;
    pub const LOGO_B: u16 = 0x076B;
    pub const LOGO_COMMIT: u16 = 0x078C;
    pub const LOGO_COMMIT_VAL: u8 = 0x10;
    pub const LOGO_BRIGHTNESS: u16 = 0x07AB;
    pub const LOGO_EXISTS_BIT: u8 = 0x01;
    pub const LOGO_BRIGHTNESS_MASK: u8 = 0xE0;
    pub const OEM_BYTE5: u16 = 0x07C5;
    pub const OEM_BYTE5_LOGO_BIT: u8 = 1 << 5;
    pub const OEM_BYTE5_WHISPER_REQ_BIT: u8 = 1 << 6;
}

/// Configured backend selection policy (`Auto`, `Uwcc`, `TuxedoIo`, or `WindowsWmi`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PlatformBackendSelection {
    /// Prefer `/dev/uwcc` when available, otherwise fall back to `/dev/tuxedo_io` (or Windows WMI on Windows).
    #[default]
    Auto,
    /// Force native `/dev/uwcc` backend.
    Uwcc,
    /// Force legacy `/dev/tuxedo_io` backend.
    TuxedoIo,
    /// Force Windows driverless `wmiacpi.sys` backend.
    WindowsWmi,
}

impl PlatformBackendSelection {
    /// Returns the canonical lowercase config representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Uwcc => "uwcc",
            Self::TuxedoIo => "tuxedo_io",
            Self::WindowsWmi => "windows_wmi",
        }
    }
}

impl fmt::Display for PlatformBackendSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parses a user/config string (`"auto"`, `"uwcc"`, `"tuxedo_io"`, `"tuxedo-io"`,
/// `"windows_wmi"`, `"wmi"`) into [`PlatformBackendSelection`].
pub fn parse_backend_selection(raw: &str) -> Result<PlatformBackendSelection, PlatformError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(PlatformBackendSelection::Auto),
        "uwcc" => Ok(PlatformBackendSelection::Uwcc),
        "tuxedo_io" | "tuxedo-io" | "tuxedoio" => Ok(PlatformBackendSelection::TuxedoIo),
        "windows_wmi" | "windows-wmi" | "windowswmi" | "wmi" => {
            Ok(PlatformBackendSelection::WindowsWmi)
        }
        _ => Err(PlatformError::InvalidArgument(
            "Backend selection must be 'auto', 'uwcc', 'tuxedo_io', or 'windows_wmi'",
        )),
    }
}

/// Factory power limits parsed from the chassis `SMRW` byte table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmrwPowerLimits {
    pub pl1_min_w: i32,
    pub pl1_max_w: i32,
    pub pl2_min_w: i32,
    pub pl2_max_w: i32,
    pub pl4_min_w: i32,
    pub pl4_max_w: i32,
    pub base_tgp_w: i32,
    pub ctgp_min_w: i32,
    pub ctgp_max_w: i32,
    pub dynamic_boost_min_w: i32,
    pub dynamic_boost_max_w: i32,
    pub tcc_max_offset_c: u8,
}

impl SmrwPowerLimits {
    /// Default validated bounds for chassis `0x1A` (MECHREVO YAOSHI X6AR55xY, Arrow Lake-HX + RTX 5080 Mobile).
    pub const fn chassis_0x1a_default() -> Self {
        Self {
            pl1_min_w: 15,
            pl1_max_w: 215,
            pl2_min_w: 20,
            pl2_max_w: 225,
            pl4_min_w: 25,
            pl4_max_w: 255,
            base_tgp_w: 150,
            ctgp_min_w: 150,
            ctgp_max_w: 175,
            dynamic_boost_min_w: 0,
            dynamic_boost_max_w: 25,
            tcc_max_offset_c: 0,
        }
    }

    /// Conservative fallback bounds for non-`0x1A` Uniwill chassis when `SMRW` is unavailable.
    pub const fn conservative_generic_default() -> Self {
        Self {
            pl1_min_w: 15,
            pl1_max_w: 100,
            pl2_min_w: 20,
            pl2_max_w: 120,
            pl4_min_w: 25,
            pl4_max_w: 150,
            base_tgp_w: 0,
            ctgp_min_w: 0,
            ctgp_max_w: 0,
            dynamic_boost_min_w: 0,
            dynamic_boost_max_w: 0,
            tcc_max_offset_c: 0,
        }
    }

    /// Encodes the limits table into a 64-byte `UwccSmrw::data` buffer (little-endian `u16` pairs).
    pub fn encode(&self) -> [u8; UWCC_SMRW_MAX_LEN] {
        let mut buf = [0u8; UWCC_SMRW_MAX_LEN];
        let pairs = [
            (self.pl1_min_w, self.pl1_max_w),
            (self.pl2_min_w, self.pl2_max_w),
            (self.pl4_min_w, self.pl4_max_w),
            (self.ctgp_min_w, self.ctgp_max_w),
            (self.dynamic_boost_min_w, self.dynamic_boost_max_w),
        ];
        for (idx, &(min_w, max_w)) in pairs.iter().enumerate() {
            let base = idx * 4;
            let lo = min_w.clamp(0, i32::from(u16::MAX)) as u16;
            let hi = max_w.clamp(0, i32::from(u16::MAX)) as u16;
            buf[base..base + 2].copy_from_slice(&lo.to_le_bytes());
            buf[base + 2..base + 4].copy_from_slice(&hi.to_le_bytes());
        }
        buf
    }

    /// Parses a native 12-byte `INOU0000` `SMRW` buffer (`AX20`/`AX40`/`AX60`/`AX90`/`BX90`/`G2X9`).
    ///
    /// Layout verified against `DSDT.dsl` and `EC_01_POWER_AND_MODES.md`:
    /// - `data[0]`: PL1 max (W)
    /// - `data[1]`: PL2 max (W)
    /// - `data[2]`: PL4 max (raw W; caller scales by `2 W/LSB` when `0x0727 BIT(7)` `pl4_doubled` is set)
    /// - `data[3]`: `TccOffset` (`tcc_max_offset_c`)
    /// - `data[4]`: `ConfigurableTGP` — max cTGP offset above `base_tgp_w` (W)
    /// - `data[5]`: `DynamicBoost` — max Dynamic Boost (W, separate from `ctgp_max_w`)
    /// - `data[6]`: `TargetTemperature` (°C)
    /// - `data[7]`: `DefaultTGP` — `base_tgp_w` (W), baseline for `0x0744`/`0x0788` offsets
    /// - `data[8..12]`: `0xFF` sentinel tail
    pub fn decode_inou0000_12byte(data: &[u8]) -> Option<Self> {
        if data.len() < usize::from(SMRW_INOU0000_LEN) || data[8..12] != [0xFF, 0xFF, 0xFF, 0xFF] {
            return None;
        }
        let pl1_max_w = i32::from(data[0]);
        let pl2_max_w = i32::from(data[1]);
        let pl4_max_w = i32::from(data[2]);
        let tcc_max_offset_c = data[3];
        let ctgp_offset_max_w = i32::from(data[4]);
        let dynamic_boost_max_w = i32::from(data[5]);
        let base_tgp_w = i32::from(data[7]);
        let ctgp_min_w = base_tgp_w;
        let ctgp_max_w = base_tgp_w + ctgp_offset_max_w;

        if !(15..=253).contains(&pl1_max_w)
            || !(15..=253).contains(&pl2_max_w)
            || !(15..=250).contains(&pl4_max_w)
            || dynamic_boost_max_w > 100
            || !(35..=250).contains(&base_tgp_w)
            || ctgp_max_w > i32::from(u8::MAX)
        {
            return None;
        }

        Some(Self {
            pl1_min_w: 15,
            pl1_max_w,
            pl2_min_w: 20.min(pl2_max_w),
            pl2_max_w,
            pl4_min_w: 25.min(pl4_max_w),
            pl4_max_w,
            base_tgp_w,
            ctgp_min_w,
            ctgp_max_w,
            dynamic_boost_min_w: 0,
            dynamic_boost_max_w,
            tcc_max_offset_c,
        })
    }

    /// Parses and validates a 64-byte `UwccSmrw::data` buffer into [`SmrwPowerLimits`].
    pub fn decode(data: &[u8; UWCC_SMRW_MAX_LEN]) -> Option<Self> {
        let read_pair = |idx: usize| -> (i32, i32) {
            let base = idx * 4;
            let lo = u16::from_le_bytes([data[base], data[base + 1]]);
            let hi = u16::from_le_bytes([data[base + 2], data[base + 3]]);
            (i32::from(lo), i32::from(hi))
        };

        let (pl1_min_w, pl1_max_w) = read_pair(0);
        let (pl2_min_w, pl2_max_w) = read_pair(1);
        let (pl4_min_w, pl4_max_w) = read_pair(2);
        let (ctgp_min_w, ctgp_max_w) = read_pair(3);
        let (dynamic_boost_min_w, dynamic_boost_max_w) = read_pair(4);

        let sentinel = i32::from(u16::MAX);
        if pl1_min_w <= 0
            || pl1_min_w > pl1_max_w
            || pl1_max_w > 254
            || pl1_max_w == sentinel
            || pl2_min_w <= 0
            || pl2_min_w > pl2_max_w
            || pl2_max_w > 254
            || pl2_max_w == sentinel
            || pl4_min_w <= 0
            || pl4_min_w > pl4_max_w
            || pl4_max_w > 500
            || pl4_max_w == sentinel
            || ctgp_min_w <= 0
            || ctgp_min_w > ctgp_max_w
            || ctgp_max_w > 300
            || ctgp_max_w == sentinel
            || (ctgp_max_w - ctgp_min_w) > 254
            || dynamic_boost_min_w < 0
            || dynamic_boost_min_w > dynamic_boost_max_w
            || dynamic_boost_max_w > 100
            || dynamic_boost_max_w == sentinel
        {
            return None;
        }

        Some(Self {
            pl1_min_w,
            pl1_max_w,
            pl2_min_w,
            pl2_max_w,
            pl4_min_w,
            pl4_max_w,
            base_tgp_w: ctgp_min_w,
            ctgp_min_w,
            ctgp_max_w,
            dynamic_boost_min_w,
            dynamic_boost_max_w,
            tcc_max_offset_c: 0,
        })
    }

    /// Returns `(min, max)` TDP wattage bounds for channel `0` (PL1), `1` (PL2), or `2` (PL4).
    pub fn tdp_bounds(&self, index: usize) -> Option<(i32, i32)> {
        match index {
            0 => Some((self.pl1_min_w, self.pl1_max_w)),
            1 => Some((self.pl2_min_w, self.pl2_max_w)),
            2 => Some((self.pl4_min_w, self.pl4_max_w)),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct DeadmanLeaseState {
    claimed: bool,
    owner_generation: u64,
    next_seq: u64,
    last_proof_cycle_seq: u64,
}

/// Native `/dev/uwcc` [`PlatformBackend`] implementation for Uniwill chassis (`0x1A`).
pub struct UwccBackend {
    transport: Arc<dyn UwccTransport>,
    ramfan: RamFanController,
    webcam: Option<UsbWebcamController>,
    has_ec_lightbar_power_reg: bool,
    has_charge_start_reg: bool,
    info: UwccInfo,
    pl4_doubled: bool,
    ramfan_supported: bool,
    manual_fan_targets: Mutex<[Option<u8>; 2]>,
    /// Innermost lock serializing EC read-modify-write & rollback sequences on shared registers
    /// (`0x0743`, `0x0726`/`0x0727`/`0x0751`, `0x0767`, `0x07C5`/`0x07C6`).
    /// Lock ordering: `manual_fan_targets` -> `ramfan.state` -> `ec_rmw_lock`.
    ec_rmw_lock: Arc<Mutex<()>>,
    /// Serializes `UWCC_HB_CLAIM` (`claim_fan_owner_with_retry`) outside `deadman_lease`
    /// so concurrent `heartbeat_deadman*` calls never stall behind retry sleeps/ioctls.
    deadman_claim_lock: Mutex<()>,
    /// Leaf lock tracking active kernel dead-man lease (`UWCC_IOC_HEARTBEAT`).
    deadman_lease: Mutex<DeadmanLeaseState>,
    /// Lock-free mirror of `deadman_lease.claimed` so read-only `is_deadman_lease_claimed()`
    /// never blocks behind a stalled kernel `ioctl`.
    deadman_claimed: AtomicBool,
    explicit_fan_boost: AtomicBool,
    dynamic_boost_zero_latched: AtomicBool,
    custom_mode_0706_unsupported: AtomicBool,
    smrw_limits: SmrwPowerLimits,
    capabilities: PlatformCapabilities,
}

type EcRmwRollbackLog = ([(u16, u8, u8); 6], usize);

impl UwccBackend {
    /// Creates a new [`UwccBackend`] over `transport`, optional [`DmiInfo`], and optional
    /// [`Sysfs`] handle used for combined USB RGB+IR UVC webcam toggling.
    pub fn new(
        transport: Arc<dyn UwccTransport>,
        dmi: Option<&DmiInfo>,
        sysfs: Option<Arc<dyn Sysfs>>,
    ) -> Self {
        let info = transport.get_info().unwrap_or_default();
        let api_version_valid = info.api_version == UWCC_API_VERSION;
        if transport.is_available() && !api_version_valid {
            tracing::warn!(
                found = info.api_version,
                expected = UWCC_API_VERSION,
                "UWCC driver API version mismatch; disabling backend operations"
            );
        }
        let has_ec = api_version_valid && (info.flags & UWCC_FLAG_HAS_EC) != 0;
        // Read-only hardware PL4 scaling bit (0x0727 BIT(7)): NEVER write BIT(7).
        // Reject 0xFF (unmapped EC register / bus-fault sentinel) fail-closed.
        let pl4_doubled = has_ec
            && transport
                .ec_read(uwcc_ec_reg::CUSTOM_MODE_ENABLE)
                .is_ok_and(|v| v != u8::MAX && (v & uwcc_ec_reg::CUSTOM_MODE_PL4D_BIT) != 0);
        // EC 0x078E BIT(6) advertises native RamFan 1.5 table support (0x0F00..=0x0F5F).
        // Reject 0xFF (unmapped EC register / bus-fault sentinel) fail-closed.
        let ramfan_supported = has_ec
            && transport
                .ec_read(uwcc_ec_reg::FAN_CTRL_CAPS)
                .is_ok_and(|v| v != u8::MAX && (v & uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT) != 0);

        let smrw_limits = if api_version_valid {
            probe_smrw_limits(
                transport.as_ref(),
                info.flags,
                info.project_id,
                pl4_doubled,
                ramfan_supported,
            )
        } else {
            SmrwPowerLimits::chassis_0x1a_default()
        };
        let cpu_vendor = sysfs
            .as_deref()
            .map(crate::detection::CpuVendor::read_from_sysfs)
            .unwrap_or(crate::detection::CpuVendor::Unknown);
        let chassis_profile = dmi.map(|d| {
            crate::detection::disambiguate_chassis_profile(d, cpu_vendor, Some(info.project_id))
        });
        let webcam = sysfs.map(UsbWebcamController::new);
        let has_webcam_sysfs = webcam.is_some();

        let device_id = dmi.and_then(|d| identify_device(d, None));
        let has_pwup = api_version_valid && (info.flags & UWCC_FLAG_HAS_PWUP) != 0;
        let water_cooler_supported = has_pwup
            || (api_version_valid
                && (info.project_id == CHASSIS_PROJECT_0X1A
                    || is_water_cooler_supported(device_id)));
        let ramfan_0x1a = has_ec && ramfan_supported && info.project_id == CHASSIS_PROJECT_0X1A;

        let capabilities = PlatformCapabilities {
            backend: PlatformBackendKind::Uwcc,
            device: DeviceCapabilities {
                vendor: DeviceVendor::Uniwill,
                device_id,
                number_of_fans: if has_ec { 2 } else { 0 },
                // Uniwill 0x1A with RamFan 1.5 natively drives 0..=200 PWM with built-in EC kickstart
                // (0x32 / 25% for 20 ticks from 0) and anti-chatter off-hold; no 20% software clamp needed.
                fans_min_speed: if has_ec && !ramfan_0x1a { 20 } else { 0 },
                fans_off_available: has_ec && (info.flags & UWCC_FLAG_HAS_DEADMAN_TOKEN) != 0,
                fan_control: has_ec && (info.flags & UWCC_FLAG_HAS_DEADMAN_TOKEN) != 0,
                tdp_control: has_ec,
                charging_thresholds: has_ec,
                ctgp_supported: has_ec && smrw_limits.ctgp_max_w > 0,
                water_cooler_supported,
                webcam_switch: api_version_valid && has_webcam_sysfs,
                ..DeviceCapabilities::default()
            },
            tdp_channels: if has_ec { 3 } else { 0 },
            perf_profiles_available: if has_ec { 3 } else { 0 },
        };

        let ec_rmw_lock = Arc::new(Mutex::new(()));
        let ramfan =
            RamFanController::with_ec_rmw_lock(Arc::clone(&transport), Arc::clone(&ec_rmw_lock));

        Self {
            transport,
            ramfan,
            webcam,
            has_ec_lightbar_power_reg: chassis_profile.is_none_or(|p| p.has_ec_lightbar_power_reg),
            has_charge_start_reg: chassis_profile.is_none_or(|p| p.has_charge_start_reg),
            info,
            pl4_doubled,
            ramfan_supported,
            manual_fan_targets: Mutex::new([None, None]),
            ec_rmw_lock,
            deadman_claim_lock: Mutex::new(()),
            deadman_lease: Mutex::new(DeadmanLeaseState::default()),
            deadman_claimed: AtomicBool::new(false),
            explicit_fan_boost: AtomicBool::new(false),
            dynamic_boost_zero_latched: AtomicBool::new(false),
            custom_mode_0706_unsupported: AtomicBool::new(false),
            smrw_limits,
            capabilities,
        }
    }

    /// Returns cached driver and chassis info from `UWCC_IOC_GET_INFO`.
    pub fn info(&self) -> UwccInfo {
        self.info
    }

    /// Returns `true` when EC `0x0727 BIT(7)` indicates `2 W/LSB` PL4 encoding.
    pub fn is_pl4_doubled(&self) -> bool {
        self.pl4_doubled
    }

    #[cfg(unix)]
    fn raw_os_error(err: &PlatformError) -> Option<i32> {
        match err {
            PlatformError::Ioctl(crate::ioctl::IoctlError::IoctlFailed { source, .. })
            | PlatformError::Io { source, .. } => source.raw_os_error(),
            _ => None,
        }
    }

    fn is_deadman_lease_lost(err: &PlatformError) -> bool {
        #[cfg(unix)]
        {
            if matches!(
                Self::raw_os_error(err),
                Some(libc::ESTALE) | Some(libc::EPIPE)
            ) {
                return true;
            }
        }
        matches!(
            err,
            PlatformError::Io { source, .. }
                | PlatformError::Ioctl(crate::ioctl::IoctlError::IoctlFailed { source, .. })
                if source.kind() == std::io::ErrorKind::BrokenPipe
        )
    }

    /// Returns `true` when the kernel rejected an EC write due to missing, expired, or
    /// revoked dead-man ownership (`ESTALE`, `EPIPE`, or `EACCES`).
    fn is_deadman_lease_rejected(err: &PlatformError) -> bool {
        if Self::is_deadman_lease_lost(err) {
            return true;
        }
        #[cfg(unix)]
        {
            if matches!(Self::raw_os_error(err), Some(libc::EACCES)) {
                return true;
            }
        }
        matches!(
            err,
            PlatformError::Ioctl(crate::ioctl::IoctlError::IoctlFailed { source, .. })
            | PlatformError::Io { source, .. }
                if source.raw_os_error().is_none()
                    && source.kind() == std::io::ErrorKind::PermissionDenied
        )
    }

    /// Returns `true` when `claim_fan_owner(0)` returned `-EBUSY`, confirming that a dead-man
    /// lease is still active in the kernel.
    fn is_deadman_claim_busy(err: &PlatformError) -> bool {
        #[cfg(unix)]
        {
            if matches!(Self::raw_os_error(err), Some(libc::EBUSY)) {
                return true;
            }
        }
        matches!(
            err,
            PlatformError::Ioctl(crate::ioctl::IoctlError::IoctlFailed { source, .. })
            | PlatformError::Io { source, .. }
                if source.kind() == std::io::ErrorKind::ResourceBusy
        )
    }

    fn current_deadman_gen(&self) -> Option<u64> {
        let lease = self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
        if lease.claimed {
            Some(lease.owner_generation)
        } else {
            None
        }
    }

    fn invalidate_deadman_lease(&self) {
        let mut lease = self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
        lease.claimed = false;
        self.deadman_claimed.store(false, Ordering::Release);
    }

    fn invalidate_deadman_lease_if_gen(&self, expected_gen: u64) {
        let mut lease = self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
        if lease.claimed && lease.owner_generation == expected_gen {
            lease.claimed = false;
            self.deadman_claimed.store(false, Ordering::Release);
        }
    }

    fn is_deadman_claim_retryable(err: &PlatformError) -> bool {
        #[cfg(unix)]
        if matches!(
            Self::raw_os_error(err),
            Some(libc::EAGAIN) | Some(libc::EINTR)
        ) {
            return true;
        }
        matches!(
            err,
            PlatformError::Ioctl(crate::ioctl::IoctlError::IoctlFailed { source, .. })
            | PlatformError::Io { source, .. }
                if matches!(
                    source.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                )
        )
    }

    fn claim_fan_owner_with_retry(&self) -> Result<u64, PlatformError> {
        const RETRY_BACKOFF_MS: [u64; 10] = [10, 20, 30, 50, 50, 50, 50, 50, 100, 100];
        let mut attempt = 0usize;
        loop {
            match self.transport.claim_fan_owner(0) {
                Ok(gen) => return Ok(gen),
                Err(err)
                    if attempt < RETRY_BACKOFF_MS.len()
                        && Self::is_deadman_claim_retryable(&err) =>
                {
                    let delay_ms = RETRY_BACKOFF_MS[attempt];
                    attempt += 1;
                    tracing::debug!(
                        attempt,
                        delay_ms,
                        error = %err,
                        "Transient /dev/uwcc dead-man CLAIM retry (kernel restore pending)"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn ensure_deadman_claimed(&self) -> Result<u64, PlatformError> {
        if (self.info.flags & UWCC_FLAG_HAS_DEADMAN_TOKEN) == 0 {
            if (self.info.flags & UWCC_FLAG_HAS_DEADMAN) != 0 {
                return Err(PlatformError::Unsupported(
                    "Loaded uwcc_rs kernel module uses legacy dead-man UAPI; upgrade/reload uwcc-rs DKMS for C03 token support (fail-closed)",
                ));
            }
            return Ok(0);
        }
        {
            let lease = self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
            if lease.claimed {
                return Ok(lease.owner_generation);
            }
        }
        let _claim_guard = self
            .deadman_claim_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        {
            let lease = self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
            if lease.claimed {
                return Ok(lease.owner_generation);
            }
        }
        let issued_gen = self.claim_fan_owner_with_retry()?;
        if issued_gen == 0 || issued_gen == u64::MAX {
            return Err(PlatformError::InvalidArgument(
                "kernel returned invalid dead-man owner_generation",
            ));
        }
        let mut lease = self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
        if lease.claimed {
            return Ok(lease.owner_generation);
        }
        lease.claimed = true;
        lease.owner_generation = issued_gen;
        lease.next_seq = 1;
        lease.last_proof_cycle_seq = 0;
        self.deadman_claimed.store(true, Ordering::Release);
        Ok(issued_gen)
    }

    /// Returns parsed `SMRW` factory power limits for this chassis.
    pub fn smrw_limits(&self) -> SmrwPowerLimits {
        self.smrw_limits
    }

    /// Borrows the underlying [`RamFanController`] (crate-internal to prevent bypassing `UwccBackend` locks).
    #[cfg(test)]
    pub(crate) fn ramfan(&self) -> &RamFanController {
        &self.ramfan
    }

    /// Returns `(min, max)` GPU cTGP wattage limits from `SMRW`.
    pub fn read_ctgp_limits(&self) -> (i32, i32) {
        (self.smrw_limits.ctgp_min_w, self.smrw_limits.ctgp_max_w)
    }

    /// Sets GPU cTGP wattage after enforcing `SMRW` bounds:
    /// writes offset `(watts - base_tgp_w)` to `0x0744`, latches `0x0743` (`BIT(2)` only),
    /// and notifies `PWBT` when advertised.
    pub fn set_ctgp(&self, watts: i32) -> Result<(), PlatformError> {
        self.require_ec()?;
        if self.smrw_limits.ctgp_max_w <= 0 {
            return Err(PlatformError::Unsupported(
                "cTGP not supported by SMRW hardware limits",
            ));
        }
        if !(self.smrw_limits.ctgp_min_w..=self.smrw_limits.ctgp_max_w).contains(&watts) {
            return Err(PlatformError::InvalidArgument(
                "cTGP wattage outside SMRW hardware limits",
            ));
        }
        let offset = watts - self.smrw_limits.base_tgp_w;
        if !(0..=254).contains(&offset) {
            return Err(PlatformError::InvalidArgument(
                "cTGP offset above base TGP out of byte range (0..=254)",
            ));
        }
        let offset_raw = offset as u8;
        let ec_guard = self.lock_ec_rmw();
        let prev_offset = self.read_ec_ctrl(uwcc_ec_reg::CTGP_WATTS)?;
        let prev_ctrl = self.read_ec_ctrl(uwcc_ec_reg::CTGP_DB_CTRL)?;
        let next_ctrl = prev_ctrl | uwcc_ec_reg::CTGP_DB_CTGP_ENABLE_BIT;

        let mut mutated_offset = false;
        let mut mutated_ctrl = false;
        let rollback = |mutated_offset: bool, mutated_ctrl: bool| {
            if mutated_ctrl {
                let mask = uwcc_ec_reg::CTGP_DB_CTGP_ENABLE_BIT;
                let set_bits = prev_ctrl & mask;
                let _ = self.rmw_ec_bits_locked(
                    &ec_guard,
                    uwcc_ec_reg::CTGP_DB_CTRL,
                    set_bits,
                    mask & !set_bits,
                );
            }
            if mutated_offset {
                let _ = self
                    .transport
                    .ec_write(uwcc_ec_reg::CTGP_WATTS, prev_offset);
            }
        };

        if prev_offset != offset_raw {
            self.transport
                .ec_write(uwcc_ec_reg::CTGP_WATTS, offset_raw)?;
            mutated_offset = true;
        }
        if next_ctrl != prev_ctrl {
            if let Err(err) = self
                .transport
                .ec_write(uwcc_ec_reg::CTGP_DB_CTRL, next_ctrl)
            {
                rollback(mutated_offset, mutated_ctrl);
                return Err(err);
            }
            mutated_ctrl = true;
        }

        if (self.info.flags & UWCC_FLAG_HAS_PWBT) != 0 {
            // New uwcc-rs kernels advertise UWCC_FLAG_GPU_POWER_EIGHTH_WATTS (1/8 W units for
            // NPCF.ACBT); older v1 modules without the flag expect whole watts.
            let pwbt_val = if (self.info.flags & UWCC_FLAG_GPU_POWER_EIGHTH_WATTS) != 0 {
                u32::from(offset_raw) * 8
            } else {
                u32::from(offset_raw)
            };
            if let Err(err) = self
                .transport
                .set_gpu_power(UWCC_GPU_POWER_OP_BASE_TGP, pwbt_val)
            {
                rollback(mutated_offset, mutated_ctrl);
                return Err(err);
            }
        }
        Ok(())
    }

    /// Returns `(min, max)` GPU Dynamic Boost wattage limits from `SMRW`.
    pub fn read_dynamic_boost_limits(&self) -> (i32, i32) {
        (
            self.smrw_limits.dynamic_boost_min_w,
            self.smrw_limits.dynamic_boost_max_w,
        )
    }

    /// Sets GPU Dynamic Boost wattage after enforcing `SMRW` bounds:
    /// writes `0xFF`/`0x00` to `0x0745` (`DB_TPP_TARGET`), `watts` to `0x0746` (`DB_MAX_TGP`),
    /// RMW `0x0743` (`BIT(0)` apply trigger with `BIT(1)` set when enabling or cleared when 0), and notifies `PWDB` when advertised.
    pub fn set_dynamic_boost(&self, watts: i32) -> Result<(), PlatformError> {
        self.require_ec()?;
        if self.smrw_limits.dynamic_boost_max_w <= 0 {
            return Err(PlatformError::Unsupported(
                "Dynamic Boost not supported by SMRW hardware limits",
            ));
        }
        if !(self.smrw_limits.dynamic_boost_min_w..=self.smrw_limits.dynamic_boost_max_w)
            .contains(&watts)
        {
            return Err(PlatformError::InvalidArgument(
                "Dynamic Boost wattage outside SMRW hardware limits",
            ));
        }
        let raw = u8::try_from(watts)
            .map_err(|_| PlatformError::InvalidArgument("Power limit out of byte range"))?;
        let tpp_target: u8 = if raw > 0 { 0xFF } else { 0x00 };

        let ec_guard = self.lock_ec_rmw();
        let prev_tpp = self.transport.ec_read(uwcc_ec_reg::DB_TPP_TARGET)?;
        let prev_db = self.read_ec_ctrl(uwcc_ec_reg::DYNAMIC_BOOST_WATTS)?;
        let prev_ctrl = self.read_ec_ctrl(uwcc_ec_reg::CTGP_DB_CTRL)?;
        let next_ctrl = if raw > 0 {
            prev_ctrl | uwcc_ec_reg::CTGP_DB_GENERAL_ENABLE_BIT | uwcc_ec_reg::CTGP_DB_DB_ENABLE_BIT
        } else {
            (prev_ctrl & !uwcc_ec_reg::CTGP_DB_DB_ENABLE_BIT)
                | uwcc_ec_reg::CTGP_DB_GENERAL_ENABLE_BIT
        };

        let mut mutated_tpp = false;
        let mut mutated_db = false;
        let mut mutated_ctrl = false;
        let rollback = |mutated_tpp: bool, mutated_db: bool, mutated_ctrl: bool| {
            if mutated_ctrl {
                let mask =
                    uwcc_ec_reg::CTGP_DB_GENERAL_ENABLE_BIT | uwcc_ec_reg::CTGP_DB_DB_ENABLE_BIT;
                let set_bits = prev_ctrl & mask;
                let _ = self.rmw_ec_bits_locked(
                    &ec_guard,
                    uwcc_ec_reg::CTGP_DB_CTRL,
                    set_bits,
                    mask & !set_bits,
                );
            }
            if mutated_db {
                let _ = self
                    .transport
                    .ec_write(uwcc_ec_reg::DYNAMIC_BOOST_WATTS, prev_db);
            }
            if mutated_tpp {
                let _ = self
                    .transport
                    .ec_write(uwcc_ec_reg::DB_TPP_TARGET, prev_tpp);
            }
        };

        if prev_tpp != tpp_target {
            self.transport
                .ec_write(uwcc_ec_reg::DB_TPP_TARGET, tpp_target)?;
            mutated_tpp = true;
        }
        if prev_db != raw {
            if let Err(err) = self
                .transport
                .ec_write(uwcc_ec_reg::DYNAMIC_BOOST_WATTS, raw)
            {
                rollback(mutated_tpp, mutated_db, mutated_ctrl);
                return Err(err);
            }
            mutated_db = true;
        }
        if next_ctrl != prev_ctrl {
            if let Err(err) = self
                .transport
                .ec_write(uwcc_ec_reg::CTGP_DB_CTRL, next_ctrl)
            {
                rollback(mutated_tpp, mutated_db, mutated_ctrl);
                return Err(err);
            }
            mutated_ctrl = true;
        }

        if (self.info.flags & UWCC_FLAG_HAS_PWDB) != 0 {
            // New uwcc-rs kernels advertise UWCC_FLAG_GPU_POWER_EIGHTH_WATTS (1/8 W units for
            // NPCF.AMAT); older v1 modules without the flag expect whole watts.
            let pwdb_val = if (self.info.flags & UWCC_FLAG_GPU_POWER_EIGHTH_WATTS) != 0 {
                u32::from(raw) * 8
            } else {
                u32::from(raw)
            };
            if let Err(err) = self
                .transport
                .set_gpu_power(UWCC_GPU_POWER_OP_DYNAMIC_BOOST, pwdb_val)
            {
                rollback(mutated_tpp, mutated_db, mutated_ctrl);
                return Err(err);
            }
        }
        self.dynamic_boost_zero_latched
            .store(raw == 0, Ordering::Release);
        Ok(())
    }

    /// Reads lid logo EC persistence state `(enabled, r, g, b, brightness)` from
    /// `0x07AB` and `0x0769..=0x076B`.
    pub fn read_lid_logo_ec(&self) -> Result<(bool, u8, u8, u8, u8), PlatformError> {
        self.require_ec()?;
        let ab = self.transport.ec_read(uwcc_ec_reg::LOGO_BRIGHTNESS)?;
        if ab == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        if (ab & uwcc_ec_reg::LOGO_EXISTS_BIT) == 0 {
            return Err(PlatformError::Unsupported(
                "Lid logo EC hardware not present",
            ));
        }
        let brightness = match ab & uwcc_ec_reg::LOGO_BRIGHTNESS_MASK {
            0x80 => 255,
            0x60 => 191,
            0x40 => 127,
            0x20 => 63,
            _ => 0,
        };
        let unscale = |v: u8| -> Result<u8, PlatformError> {
            if v == u8::MAX {
                return Err(PlatformError::Unavailable);
            }
            Ok(((u16::from(v.min(50)) * 255 + 25) / 50) as u8)
        };
        let r = unscale(self.transport.ec_read(uwcc_ec_reg::LOGO_R)?)?;
        let g = unscale(self.transport.ec_read(uwcc_ec_reg::LOGO_G)?)?;
        let b = unscale(self.transport.ec_read(uwcc_ec_reg::LOGO_B)?)?;
        Ok((brightness > 0, r, g, b, brightness))
    }

    /// Reads DC barrel and USB-C PD power adapter capabilities from EC telemetry registers.
    pub fn read_power_adapter_info(&self) -> Result<PowerAdapterInfo, PlatformError> {
        self.require_ec()?;
        let raw_049f = self.transport.ec_read(uwcc_ec_reg::ADAPTER_STATUS_TYPE)?;
        let raw_0448 = self
            .transport
            .ec_read(uwcc_ec_reg::ADAPTER_VOLTAGE_DECI_V)?;
        let raw_07cc = self.transport.ec_read(uwcc_ec_reg::PD_PORT_STATUS)?;
        let eff_07cc = if raw_07cc == u8::MAX { 0 } else { raw_07cc };
        let port_known_mask = uwcc_ec_reg::PD_DC_CONNECTED_BIT | uwcc_ec_reg::PD_TYPEC_ACTIVE_MASK;
        let dc_connected = if (eff_07cc & port_known_mask) != 0 {
            (eff_07cc & uwcc_ec_reg::PD_DC_CONNECTED_BIT) != 0
        } else {
            let raw_0490 = self.transport.ec_read(uwcc_ec_reg::POWER_SOURCE_STATUS)?;
            raw_0490 != u8::MAX && (raw_0490 & 0x01) != 0
        };
        let usb_pd_connected = (eff_07cc & uwcc_ec_reg::PD_TYPEC_ACTIVE_MASK) != 0;
        let (pd_max, epr_active) = if usb_pd_connected {
            let sanitize_pd_watts = |v: u8| if v == u8::MAX || v > 240 { 0 } else { v };
            let pd1 = sanitize_pd_watts(self.transport.ec_read(uwcc_ec_reg::PD_PORT1_WATTS)?);
            let pd2 = sanitize_pd_watts(self.transport.ec_read(uwcc_ec_reg::PD_PORT2_WATTS)?);
            let raw_07ac = self
                .transport
                .ec_read(uwcc_ec_reg::PD_HIGH_POWER_EPR)
                .unwrap_or(0);
            let epr = raw_07ac != u8::MAX && (raw_07ac & uwcc_ec_reg::PD_EPR_ACTIVE_BIT) != 0;
            (pd1.max(pd2), epr)
        } else {
            (0, false)
        };
        Ok(PowerAdapterInfo {
            dc_connected,
            usb_pd_connected,
            dc_watts: dc_connected
                .then(|| decode_dc_adapter_watts(raw_049f))
                .flatten(),
            usb_pd_watts: (usb_pd_connected && pd_max > 0).then(|| u16::from(pd_max)),
            voltage_mv: decode_adapter_voltage_mv(raw_0448),
            epr_active,
            turbo_supported: raw_049f != u8::MAX
                && (raw_049f & uwcc_ec_reg::ADAPTER_TURBO_SUPPORT_BIT) != 0,
        })
    }

    fn read_ec_u16_le(&self, lo_addr: u16) -> Result<u16, PlatformError> {
        let lo = self.transport.ec_read(lo_addr)?;
        let hi = self.transport.ec_read(lo_addr + 1)?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// Reads Smart Battery per-cell voltages (`0x053A..=0x0541`), cycle count, and temperature from EC RAM.
    pub fn read_battery_ec_info(&self) -> Result<crate::BatteryEcInfo, PlatformError> {
        self.require_ec()?;
        let pack_voltage_mv = self
            .read_ec_u16_le(uwcc_ec_reg::BAT_PACK_VOLTAGE_LO)
            .ok()
            .filter(|v| (5000..=22000).contains(v));

        let topo = self
            .transport
            .ec_read(uwcc_ec_reg::BAT_CELL_TOPOLOGY)
            .unwrap_or(0);
        let n_cells = match topo >> 6 {
            3 => 4,
            2 => 3,
            1 => 2,
            _ => 4,
        };
        let cell_addrs = [
            uwcc_ec_reg::BAT_CELL1_MV_LO,
            uwcc_ec_reg::BAT_CELL2_MV_LO,
            uwcc_ec_reg::BAT_CELL3_MV_LO,
            uwcc_ec_reg::BAT_CELL4_MV_LO,
        ];
        let mut cells = Vec::with_capacity(n_cells);
        for &addr in cell_addrs.iter().take(n_cells) {
            if let Ok(mv) = self.read_ec_u16_le(addr) {
                cells.push(mv);
            }
        }
        let valid_cells = cells.len() == n_cells
            && cells.iter().all(|v| (2500..=4550).contains(v))
            && pack_voltage_mv.is_none_or(|p| {
                let sum: i32 = cells.iter().map(|&c| i32::from(c)).sum();
                (sum - i32::from(p)).abs() <= 450
            });
        let cell_voltages_mv = if valid_cells { cells } else { Vec::new() };

        let cycle_count = self
            .read_ec_u16_le(uwcc_ec_reg::BAT_CYCLE_COUNT_LO)
            .ok()
            .filter(|c| (1..=10_000).contains(c));
        let temp_deci_k = self
            .read_ec_u16_le(uwcc_ec_reg::BAT_TEMP_DECI_K_LO)
            .ok()
            .filter(|t| (2531..=3631).contains(t));

        Ok(crate::BatteryEcInfo {
            cell_voltages_mv,
            pack_voltage_mv,
            cycle_count,
            temp_deci_k,
        })
    }

    /// Resets RamFan 1.5 EC RAM (`0x0F00..=0x0F5F`) to a factory ROM profile (`1..=7`) under
    /// fail-closed `fan_control` + `ramfan_supported` capability gates, dead-man lease gating,
    /// and the canonical `manual_fan_targets -> ramfan.state -> ec_rmw_lock` lock hierarchy.
    pub fn reset_ramfan_to_rom_table(&self, profile_id: u8) -> Result<(), PlatformError> {
        self.require_ec()?;
        if !self.capabilities.device.fan_control {
            return Err(PlatformError::Unsupported(
                "Kernel dead-man switch unavailable: upgrade uwcc-rs DKMS (manual fan control disabled fail-closed)",
            ));
        }
        if !self.ramfan_supported {
            return Err(PlatformError::Unsupported(
                "RamFan 1.5 curves unsupported on this EC",
            ));
        }
        if !(1..=7).contains(&profile_id) {
            return Err(PlatformError::InvalidArgument(
                "RamFan 1.5 ROM profile ID must be 1..=7",
            ));
        }
        let mut targets = self
            .manual_fan_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let deadman_gen = self.ensure_deadman_claimed()?;
        let res = self.ramfan.reset_to_rom_table_controller(profile_id);
        if let Err(ref err) = res {
            if Self::is_deadman_lease_lost(err) {
                self.invalidate_deadman_lease_if_gen(deadman_gen);
            }
        }
        if !self.ramfan.is_custom_active() {
            *targets = [None, None];
        }
        res
    }

    /// Enables or disables EC keystroke forwarding (`0x0741 BIT(3)`, `ITE_KBD_EFFECT_REACTIVE`)
    /// for ITE 8291 reactive lighting presets, preserving `AP_EXIST` (`BIT(0)`) via masked RMW.
    pub fn set_keyboard_reactive_forwarding(&self, enabled: bool) -> Result<(), PlatformError> {
        self.require_ec()?;
        if enabled {
            self.rmw_ec_bits(uwcc_ec_reg::AP_OEM, uwcc_ec_reg::KBD_REACTIVE_BIT, 0)
        } else {
            self.rmw_ec_bits(uwcc_ec_reg::AP_OEM, 0, uwcc_ec_reg::KBD_REACTIVE_BIT)
        }
    }

    fn require_available(&self) -> Result<(), PlatformError> {
        if !self.transport.is_available() {
            return Err(PlatformError::Unavailable);
        }
        if self.info.api_version != UWCC_API_VERSION {
            return Err(PlatformError::Unsupported(
                "UWCC driver API version mismatch",
            ));
        }
        Ok(())
    }

    fn require_ec(&self) -> Result<(), PlatformError> {
        self.require_available()?;
        if (self.info.flags & UWCC_FLAG_HAS_EC) == 0 {
            return Err(PlatformError::Unsupported(
                "EC interface unavailable in UWCC flags",
            ));
        }
        Ok(())
    }

    fn require_pwup(&self) -> Result<(), PlatformError> {
        self.require_available()?;
        if (self.info.flags & UWCC_FLAG_HAS_PWUP) == 0 {
            return Err(PlatformError::Unsupported(
                "PWUP interface unavailable in UWCC flags",
            ));
        }
        Ok(())
    }

    fn require_wmi_events(&self) -> Result<(), PlatformError> {
        self.require_available()?;
        if (self.info.flags & UWCC_FLAG_HAS_WMI_EVENTS) == 0 {
            return Err(PlatformError::Unsupported(
                "WMI events unavailable in UWCC flags",
            ));
        }
        Ok(())
    }

    fn tdp_reg(index: usize) -> Result<u16, PlatformError> {
        crate::uniwill_ec::tdp_reg(index)
    }

    fn is_chassis_0x1a(&self) -> bool {
        self.info.project_id == CHASSIS_PROJECT_0X1A
    }

    fn lock_ec_rmw(&self) -> MutexGuard<'_, ()> {
        self.ec_rmw_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads an EC control/data register and rejects the `0xFF` (`u8::MAX`)
    /// unmapped-register / bus-fault sentinel fail-closed with [`PlatformError::Unavailable`].
    /// Do NOT use for `DB_TPP_TARGET` (`0x0745`), which legitimately stores `0xFF` when enabled.
    fn read_ec_ctrl(&self, reg: u16) -> Result<u8, PlatformError> {
        let val = self.transport.ec_read(reg)?;
        if val == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        Ok(val)
    }

    fn rmw_ec_bits_locked(
        &self,
        _ec_guard: &MutexGuard<'_, ()>,
        reg: u16,
        set_mask: u8,
        clear_mask: u8,
    ) -> Result<(), PlatformError> {
        crate::uniwill_ec::rmw_ec_byte(
            |a| self.transport.ec_read(a),
            |a, v| self.transport.ec_write(a, v),
            reg,
            set_mask,
            clear_mask,
        )?;
        Ok(())
    }

    /// Sets or clears `mask` in EC register `reg` via read-modify-write, skipping the write
    /// if the register already has the desired bit state.
    fn rmw_ec_bits(&self, reg: u16, set_mask: u8, clear_mask: u8) -> Result<(), PlatformError> {
        let ec_guard = self.lock_ec_rmw();
        self.rmw_ec_bits_locked(&ec_guard, reg, set_mask, clear_mask)
    }

    fn rollback_ec_rmw_entries(
        &self,
        ec_guard: &MutexGuard<'_, ()>,
        entries: &[(u16, u8, u8)],
    ) -> bool {
        let mut all_ok = true;
        for &(reg, mask, prev_masked) in entries.iter().rev() {
            let set_bits = prev_masked & mask;
            let clear_bits = mask & !set_bits;
            if self
                .rmw_ec_bits_locked(ec_guard, reg, set_bits, clear_bits)
                .is_err()
            {
                all_ok = false;
            }
        }
        all_ok
    }

    fn enable_custom_mode_0x1a_locked_with_rollback(
        &self,
        ec_guard: &MutexGuard<'_, ()>,
    ) -> Result<EcRmwRollbackLog, PlatformError> {
        let prev_ap_oem = self.read_ec_ctrl(uwcc_ec_reg::AP_OEM)?;
        let prev_ctrl = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_CTRL)?;
        let prev_cume = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_ENABLE)?;
        let prev_fan_mode = self.read_ec_ctrl(uwcc_ec_reg::FAN_MANUAL_MODE)?;

        let fan_mode_mask = uwcc_ec_reg::FAN_MODE_USER_BIT
            | uwcc_ec_reg::FAN_MODE_TURBO_BIT
            | uwcc_ec_reg::FAN_MODE_HIGH_BIT;
        let next_fan_mode = (prev_fan_mode | uwcc_ec_reg::FAN_MODE_USER_BIT)
            & !(uwcc_ec_reg::FAN_MODE_TURBO_BIT | uwcc_ec_reg::FAN_MODE_HIGH_BIT);

        let deadman_gen = if next_fan_mode != prev_fan_mode {
            if !self.capabilities.device.fan_control {
                return Err(PlatformError::Unsupported(
                    "EC fan control capability unavailable for 0x1A custom mode UFME latch",
                ));
            }
            Some(self.ensure_deadman_claimed()?)
        } else {
            None
        };

        let mut mutated = [(0u16, 0u8, 0u8); 6];
        let mut mutated_len = 0usize;
        let push_mutated = |buf: &mut [(u16, u8, u8); 6], len: &mut usize, entry: (u16, u8, u8)| {
            if let Some(slot) = buf.get_mut(*len) {
                *slot = entry;
                *len += 1;
                Ok(())
            } else {
                Err(PlatformError::InvalidArgument(
                    "internal error: 0x1A EC rollback buffer capacity exceeded",
                ))
            }
        };
        let res = (|| -> Result<(), PlatformError> {
            let next_ap_oem = prev_ap_oem | uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT;
            if next_ap_oem != prev_ap_oem {
                self.transport.ec_write(uwcc_ec_reg::AP_OEM, next_ap_oem)?;
                push_mutated(
                    &mut mutated,
                    &mut mutated_len,
                    (
                        uwcc_ec_reg::AP_OEM,
                        uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT,
                        prev_ap_oem & uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT,
                    ),
                )?;
            }
            let next_ctrl = prev_ctrl | uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT;
            if next_ctrl != prev_ctrl {
                self.transport
                    .ec_write(uwcc_ec_reg::CUSTOM_MODE_CTRL, next_ctrl)?;
                push_mutated(
                    &mut mutated,
                    &mut mutated_len,
                    (
                        uwcc_ec_reg::CUSTOM_MODE_CTRL,
                        uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
                        prev_ctrl & uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
                    ),
                )?;
            }
            let next_cume = prev_cume | uwcc_ec_reg::CUSTOM_MODE_CUME_BIT;
            if next_cume != prev_cume {
                self.transport
                    .ec_write(uwcc_ec_reg::CUSTOM_MODE_ENABLE, next_cume)?;
                push_mutated(
                    &mut mutated,
                    &mut mutated_len,
                    (
                        uwcc_ec_reg::CUSTOM_MODE_ENABLE,
                        uwcc_ec_reg::CUSTOM_MODE_CUME_BIT,
                        prev_cume & uwcc_ec_reg::CUSTOM_MODE_CUME_BIT,
                    ),
                )?;
            }
            if let Ok(prev_shadow) = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW) {
                let next_shadow = prev_shadow | uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT;
                if next_shadow != prev_shadow {
                    if let Err(err) = self
                        .transport
                        .ec_write(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW, next_shadow)
                    {
                        tracing::debug!(%err, "Optional EC 0x07E8 AC-shadow latch skipped");
                    } else {
                        push_mutated(
                            &mut mutated,
                            &mut mutated_len,
                            (
                                uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
                                uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
                                prev_shadow & uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
                            ),
                        )?;
                    }
                }
            }
            if next_fan_mode != prev_fan_mode {
                if let Err(err) = self
                    .transport
                    .ec_write(uwcc_ec_reg::FAN_MANUAL_MODE, next_fan_mode)
                {
                    if Self::is_deadman_lease_lost(&err) {
                        if let Some(gen) = deadman_gen {
                            self.invalidate_deadman_lease_if_gen(gen);
                        }
                    }
                    return Err(err);
                }
                push_mutated(
                    &mut mutated,
                    &mut mutated_len,
                    (
                        uwcc_ec_reg::FAN_MANUAL_MODE,
                        fan_mode_mask,
                        prev_fan_mode & fan_mode_mask,
                    ),
                )?;
            }
            if !self.custom_mode_0706_unsupported.load(Ordering::Relaxed) {
                let prev_0706 = match self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_0706) {
                    Ok(v) => Some(v),
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            "Failed to read EC 0x0706 prior value before optional custom-mode latch"
                        );
                        None
                    }
                };
                if prev_0706 != Some(uwcc_ec_reg::CUSTOM_MODE_0706_ACTIVE) {
                    if let Err(err) = self.transport.ec_write(
                        uwcc_ec_reg::CUSTOM_MODE_0706,
                        uwcc_ec_reg::CUSTOM_MODE_0706_ACTIVE,
                    ) {
                        let is_unsupported = matches!(
                            &err,
                            PlatformError::Unsupported(_) | PlatformError::InvalidArgument(_)
                        ) || matches!(
                            &err,
                            PlatformError::Ioctl(crate::ioctl::IoctlError::IoctlFailed { source, .. })
                                if matches!(
                                    source.kind(),
                                    std::io::ErrorKind::PermissionDenied
                                        | std::io::ErrorKind::InvalidInput
                                        | std::io::ErrorKind::Unsupported
                                )
                        );
                        if is_unsupported {
                            self.custom_mode_0706_unsupported
                                .store(true, Ordering::Relaxed);
                        }
                        tracing::debug!(%err, "Optional EC 0x0706 custom-mode latch skipped");
                    } else if let Some(prev) = prev_0706 {
                        push_mutated(
                            &mut mutated,
                            &mut mutated_len,
                            (uwcc_ec_reg::CUSTOM_MODE_0706, 0xFF, prev),
                        )?;
                    }
                }
            }
            Ok(())
        })();

        if let Err(err) = res {
            if !self.rollback_ec_rmw_entries(ec_guard, &mutated[..mutated_len]) {
                tracing::error!(
                    mutated_len,
                    "EC 0x1A rollback failed after enable error; EC may remain partially configured"
                );
            }
            return Err(err);
        }
        Ok((mutated, mutated_len))
    }

    fn enable_custom_mode_0x1a_locked(
        &self,
        ec_guard: &MutexGuard<'_, ()>,
    ) -> Result<(), PlatformError> {
        self.enable_custom_mode_0x1a_locked_with_rollback(ec_guard)
            .map(|_| ())
    }

    fn disable_custom_mode_0x1a_locked(
        &self,
        ec_guard: &MutexGuard<'_, ()>,
    ) -> Result<(), PlatformError> {
        self.rmw_ec_bits_locked(
            ec_guard,
            uwcc_ec_reg::CUSTOM_MODE_ENABLE,
            0,
            uwcc_ec_reg::CUSTOM_MODE_CUME_BIT,
        )?;
        let _ = self.rmw_ec_bits_locked(
            ec_guard,
            uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
            0,
            uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
        );
        self.rmw_ec_bits_locked(
            ec_guard,
            uwcc_ec_reg::CUSTOM_MODE_CTRL,
            0,
            uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
        )?;
        Ok(())
    }

    /// Disables Uniwill `0x1A` Custom mode flags (`0x0727 BIT(6)` `CUME` and `0x0726 BIT(7)`),
    /// strictly preserving `0x0727 BIT(7)` (`PL4D`) and all unrelated bits.
    fn disable_custom_mode_0x1a(&self) -> Result<(), PlatformError> {
        let ec_guard = self.lock_ec_rmw();
        self.disable_custom_mode_0x1a_locked(&ec_guard)
    }

    /// Writes `raw` to `TCC_OFFSET_C` (`0x0786`) with pre-/post-F-14 kernel compatibility.
    ///
    /// - First attempts a direct `ec_write(0x0786, raw)` without claiming the dead-man lease so
    ///   post-F-14 kernels (where `0x0786` is decoupled from manual fan control) never arm a
    ///   spurious 15 s dead-man timer.
    /// - Only if the kernel rejects the write with a dead-man lease error (`-EACCES` / `-ESTALE`
    ///   / `-EPIPE`) and `UWCC_FLAG_HAS_DEADMAN_TOKEN` is advertised, serializes via
    ///   `self.deadman_claim_lock`, updates/releases `self.deadman_lease` before invoking
    ///   `claim_fan_owner_with_retry()` (so concurrent heartbeats never stall across retry sleeps),
    ///   re-acquires `self.deadman_lease` to record the new generation, and retries
    ///   `ec_write(0x0786, raw)`.
    fn write_tcc_reg_compat(&self, raw: u8) -> Result<(), PlatformError> {
        self.write_tcc_reg_compat_inner(raw, true)
    }

    fn write_tcc_reg_compat_inner(&self, raw: u8, retry_claim: bool) -> Result<(), PlatformError> {
        let prev_gen = self.current_deadman_gen();
        match self.transport.ec_write(uwcc_ec_reg::TCC_OFFSET_C, raw) {
            Ok(()) => Ok(()),
            Err(err)
                if Self::is_deadman_lease_rejected(&err)
                    && (self.info.flags & UWCC_FLAG_HAS_DEADMAN_TOKEN) != 0 =>
            {
                let initial_lease_lost = Self::is_deadman_lease_lost(&err);
                let issued_gen = {
                    let _claim_guard = self
                        .deadman_claim_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let (reused_gen, cleared_prev) = {
                        let mut lease =
                            self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
                        let mut cleared_prev = false;
                        if let Some(expected_gen) = prev_gen {
                            if lease.claimed && lease.owner_generation == expected_gen {
                                lease.claimed = false;
                                self.deadman_claimed.store(false, Ordering::Release);
                                cleared_prev = true;
                            }
                        }
                        if lease.claimed {
                            // A concurrent thread already re-claimed a fresh generation while our
                            // first ec_write was in-flight; reuse it instead of issuing a duplicate
                            // claim_fan_owner(0) that the kernel would reject with -EBUSY.
                            (Some(lease.owner_generation), cleared_prev)
                        } else {
                            (None, cleared_prev)
                        }
                    };
                    if let Some(gen) = reused_gen {
                        gen
                    } else {
                        let claim_res = if retry_claim {
                            self.claim_fan_owner_with_retry()
                        } else {
                            self.transport.claim_fan_owner(0)
                        };
                        match claim_res {
                            Ok(issued_gen) => {
                                if issued_gen == 0 || issued_gen == u64::MAX {
                                    return Err(PlatformError::InvalidArgument(
                                        "kernel returned invalid dead-man owner_generation",
                                    ));
                                }
                                let mut lease =
                                    self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
                                if lease.claimed {
                                    lease.owner_generation
                                } else {
                                    lease.claimed = true;
                                    lease.owner_generation = issued_gen;
                                    lease.next_seq = 1;
                                    lease.last_proof_cycle_seq = 0;
                                    self.deadman_claimed.store(true, Ordering::Release);
                                    issued_gen
                                }
                            }
                            Err(claim_err) => {
                                if cleared_prev
                                    && !initial_lease_lost
                                    && Self::is_deadman_claim_busy(&claim_err)
                                {
                                    let mut lease = self
                                        .deadman_lease
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    if !lease.claimed && Some(lease.owner_generation) == prev_gen {
                                        lease.claimed = true;
                                        self.deadman_claimed.store(true, Ordering::Release);
                                    }
                                }
                                return Err(claim_err);
                            }
                        }
                    }
                };
                let retry_res = self.transport.ec_write(uwcc_ec_reg::TCC_OFFSET_C, raw);
                if let Err(ref retry_err) = retry_res {
                    if Self::is_deadman_lease_lost(retry_err) {
                        self.invalidate_deadman_lease_if_gen(issued_gen);
                    }
                }
                retry_res
            }
            Err(err) => Err(err),
        }
    }

    /// Clears the software CPU TCC override (`0x0786 = 0x00`) so TjMax returns to stock.
    ///
    /// F-14 userspace/kernel compatibility contract:
    /// - If `0x0786` is already `0x00`, returns `Ok(())` with zero EC writes (avoiding spurious
    ///   `-EACCES` errors in `ucc-hardware --fan-auto`, `--audit`, and `ucc-sleep`).
    /// - First attempts a direct `ec_write(0x0786, 0x00)`, which succeeds immediately on kernels
    ///   where Agent 3 has added `(0x0786, 0x00)` to `is_safe_fan_auto_write_gen` and removed
    ///   `0x0786` from `is_manual_fan_ec_addr_gen`.
    /// - On pre-F-14 kernels that still gate `(0x0786, 0x00)` behind the dead-man lease
    ///   (`-EACCES` / `-ESTALE`), acquires a transient dead-man claim when
    ///   `UWCC_FLAG_HAS_DEADMAN_TOKEN` is advertised and retries `ec_write(0x0786, 0x00)`.
    ///   When invoked from [`Drop`], closing `/dev/uwcc` immediately afterward releases the
    ///   transient lease and triggers kernel auto-fan restoration.
    pub fn clear_tcc_override(&self) -> Result<(), PlatformError> {
        self.require_ec()?;
        if let Ok(0x00) = self.transport.ec_read(uwcc_ec_reg::TCC_OFFSET_C) {
            return Ok(());
        }
        self.write_tcc_reg_compat(0x00)
    }

    fn clear_tcc_override_on_drop(&self) -> Result<(), PlatformError> {
        self.require_ec()?;
        if let Ok(0x00) = self.transport.ec_read(uwcc_ec_reg::TCC_OFFSET_C) {
            return Ok(());
        }
        self.write_tcc_reg_compat_inner(0x00, false)
    }
}

impl Drop for UwccBackend {
    fn drop(&mut self) {
        if self.is_available() && (self.info.flags & UWCC_FLAG_HAS_EC) != 0 {
            // 1. Disarm RamFan 1.5 table latch (0x07C6 BIT(2)), UFME (0x0751 BIT(7)), and Fan Boost
            //    (0x0751 BIT(6)). Clearing UFME before CUME avoids dropping 0x1A into 45 W Office mode.
            let latch_res = self.rmw_ec_bits(
                uwcc_ec_reg::AP_OEM_6,
                0,
                uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT | 0x03,
            );
            if let Err(ref err) = latch_res {
                tracing::warn!(
                    %err,
                    "uwcc: failed to disarm RamFan 1.5 latch (0x07C6) during UwccBackend::drop"
                );
            }
            let fan_clear_mask = uwcc_ec_reg::FAN_MODE_USER_BIT
                | uwcc_ec_reg::FAN_MODE_BOOST_BIT
                | uwcc_ec_reg::FAN_MODE_HIGH_BIT
                | uwcc_ec_reg::FAN_MODE_TURBO_BIT;
            let fan_clear_res = self.rmw_ec_bits(uwcc_ec_reg::FAN_MANUAL_MODE, 0, fan_clear_mask);
            if let Err(ref err) = fan_clear_res {
                tracing::warn!(
                    %err,
                    "uwcc: failed to clear FAN_MANUAL_MODE (0x0751) during UwccBackend::drop"
                );
            }
            self.ramfan
                .clear_cached_state(latch_res.is_ok(), fan_clear_res.is_ok());
            // 2. On 0x1A, clear CUME (0x0727 BIT(6), preserving PL4D BIT(7)) and 0x0726 BIT(7)
            //    only if UFME was cleared above, avoiding a drop into 45 W Office mode.
            let custom_clear_ok = if fan_clear_res.is_ok() && self.is_chassis_0x1a() {
                match self.disable_custom_mode_0x1a() {
                    Ok(()) => true,
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            "uwcc: failed to disable 0x1A custom mode during UwccBackend::drop"
                        );
                        false
                    }
                }
            } else {
                fan_clear_res.is_ok()
            };
            // 3. Clear TCC override (0x0786 = 0x00) on exit so CPU TjMax returns to stock (F-14).
            if let Err(err) = self.clear_tcc_override_on_drop() {
                tracing::warn!(
                    %err,
                    "uwcc: failed to clear TCC override (0x0786=0x00) during UwccBackend::drop"
                );
            }
            // 4. Release AP_EXIST (0x0741 BIT(0)) only when fan/CUME teardown succeeded so we
            //    never leave EC stuck in CUME=1/UFME=1 with AP_EXIST=0.
            if custom_clear_ok {
                if let Err(err) = self.rmw_ec_bits(
                    uwcc_ec_reg::AP_OEM,
                    0,
                    uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT,
                ) {
                    tracing::warn!(
                        %err,
                        "uwcc: failed to release AP_EXIST (0x0741) during UwccBackend::drop"
                    );
                }
            }
        }
    }
}

fn merge_ec_factory_tdp_ceilings(
    transport: &dyn UwccTransport,
    flags: u32,
    pl4_doubled: bool,
    ramfan_supported: bool,
    limits: &mut SmrwPowerLimits,
) {
    // Merge optional EC factory Turbo ceiling registers (0x07A7..=0x07A9) ONLY when
    // 0x078E BIT(6) (RamFan 1.5 capable) is set; otherwise 0x07A7..=0x07A9 is Battery Saver.
    if !ramfan_supported || (flags & UWCC_FLAG_HAS_EC) == 0 || !transport.is_available() {
        return;
    }
    if let Ok(ec_pl1) = transport.ec_read(uwcc_ec_reg::TDP_FACTORY_PL1_MAX) {
        if (15..u8::MAX).contains(&ec_pl1) {
            limits.pl1_max_w = limits.pl1_max_w.max(i32::from(ec_pl1));
        }
    }
    if let Ok(ec_pl2) = transport.ec_read(uwcc_ec_reg::TDP_FACTORY_PL2_MAX) {
        if (15..u8::MAX).contains(&ec_pl2) {
            limits.pl2_max_w = limits.pl2_max_w.max(i32::from(ec_pl2));
        }
    }
    if let Ok(ec_pl4) = transport.ec_read(uwcc_ec_reg::TDP_FACTORY_PL4_MAX) {
        if (15..u8::MAX).contains(&ec_pl4) {
            let ec_pl4_w = if pl4_doubled {
                i32::from(ec_pl4) * 2
            } else {
                i32::from(ec_pl4)
            };
            limits.pl4_max_w = limits.pl4_max_w.max(ec_pl4_w);
        }
    }
}

fn probe_smrw_limits(
    transport: &dyn UwccTransport,
    flags: u32,
    project_id: u32,
    pl4_doubled: bool,
    ramfan_supported: bool,
) -> SmrwPowerLimits {
    let normalize_pl4 = |limits: &mut SmrwPowerLimits| {
        if pl4_doubled {
            // 2 W/LSB encoding: cap pl4_max_w at 508 W (0xFE * 2) so encoded raw never hits 0xFF.
            limits.pl4_max_w = (limits.pl4_max_w.min(508) & !1).max(limits.pl4_min_w);
        }
    };
    let fallback_default = || {
        let mut limits = if project_id == CHASSIS_PROJECT_0X1A {
            SmrwPowerLimits::chassis_0x1a_default()
        } else {
            SmrwPowerLimits::conservative_generic_default()
        };
        if pl4_doubled {
            limits.pl4_max_w = if project_id == CHASSIS_PROJECT_0X1A {
                500
            } else {
                300
            };
        }
        merge_ec_factory_tdp_ceilings(transport, flags, pl4_doubled, ramfan_supported, &mut limits);
        normalize_pl4(&mut limits);
        limits
    };

    if !transport.is_available() || (flags & UWCC_FLAG_HAS_SMRW) == 0 {
        return fallback_default();
    }
    // 1. Prefer native 12-byte INOU0000 SMRW read (zero AE_AML_BUFFER_LIMIT in kernel dmesg).
    let req12 = UwccSmrw {
        offset: SMRW_POWER_LIMITS_OFFSET,
        len: SMRW_INOU0000_LEN,
        data: [0u8; UWCC_SMRW_MAX_LEN],
    };
    if let Ok(resp) = transport.smrw(req12) {
        if let Some(mut limits) = SmrwPowerLimits::decode_inou0000_12byte(&resp.data[..12]) {
            if pl4_doubled {
                limits.pl4_max_w = limits.pl4_max_w.saturating_mul(2);
            }
            merge_ec_factory_tdp_ceilings(
                transport,
                flags,
                pl4_doubled,
                ramfan_supported,
                &mut limits,
            );
            normalize_pl4(&mut limits);
            return limits;
        }
    }

    // 2. Fall back to legacy 20-byte u16-pair SMRW layout, then chassis defaults.
    let req20 = UwccSmrw {
        offset: SMRW_POWER_LIMITS_OFFSET,
        len: SMRW_POWER_LIMITS_LEN,
        data: [0u8; UWCC_SMRW_MAX_LEN],
    };
    if let Some(mut limits) = transport
        .smrw(req20)
        .ok()
        .and_then(|resp| SmrwPowerLimits::decode(&resp.data))
    {
        if !pl4_doubled {
            // Cap raw single-byte PL4 at 254 W so it never collides with 0xFF EC bus-fault sentinel.
            limits.pl4_max_w = limits.pl4_max_w.min(254).max(limits.pl4_min_w);
        }
        merge_ec_factory_tdp_ceilings(transport, flags, pl4_doubled, ramfan_supported, &mut limits);
        normalize_pl4(&mut limits);
        return limits;
    }

    fallback_default()
}

/// Decoded AC barrel and USB-C PD power adapter capabilities reported by EC RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerAdapterInfo {
    pub dc_connected: bool,
    pub usb_pd_connected: bool,
    pub dc_watts: Option<u16>,
    pub usb_pd_watts: Option<u16>,
    pub voltage_mv: Option<u32>,
    pub epr_active: bool,
    pub turbo_supported: bool,
}

/// Decodes DC barrel adapter wattage (`40..=420 W`) from `EC[0x049F] & 0x78`.
pub fn decode_dc_adapter_watts(raw_049f: u8) -> Option<u16> {
    match raw_049f & uwcc_ec_reg::ADAPTER_TYPE_MASK {
        0x00 => Some(330),
        0x08 => Some(230),
        0x10 => Some(180),
        0x18 => Some(150),
        0x20 => Some(120),
        0x28 => Some(90),
        0x30 => Some(65),
        0x38 => Some(40),
        0x40 => Some(280),
        0x48 => Some(210),
        0x50 => Some(250),
        0x58 => Some(420),
        0x60 => Some(240),
        _ => None,
    }
}

/// Decodes EC adapter voltage register `0x0448` (`0.1 V` units) into millivolts.
/// Rejects `0xFF` (`u8::MAX`) unmapped/bus-fault sentinel values.
pub fn decode_adapter_voltage_mv(raw_0448: u8) -> Option<u32> {
    if (50..u8::MAX).contains(&raw_0448) {
        Some(u32::from(raw_0448) * 100)
    } else {
        None
    }
}

/// Maps raw EC BIOS project registers (`0x074D`, `0x074C`, `0x07CA`) to the canonical
/// 74-case `BIOS_PROJECT_ID` enum value (including permutations `28..=30`, gap `41..=63`,
/// and `-22` shift for `64..=73`). Treats `0x00` and `0xFF` on `0x074D` as unmapped so
/// older EC firmware falls back to `0x074C`/`0x07CA`.
pub fn decode_bios_project_id(raw_074d: u8, raw_074c: u8, raw_07ca: u8) -> u8 {
    let raw = if raw_074d > 0 && raw_074d != u8::MAX {
        raw_074d
    } else if raw_074c == u8::MAX {
        return 0;
    } else if raw_07ca != u8::MAX && (raw_07ca & 1) != 0 {
        raw_074c & 0x3F
    } else {
        raw_074c & 0x0F
    };
    match raw {
        0..=27 => raw + 1,
        28 => 0x1E,
        29 => 0x1F,
        30 => 0x1D,
        31..=40 => raw + 1,
        41..=63 => 0,
        64..=73 => raw - 22,
        _ => 0,
    }
}

/// Combines tachometer high/low bytes into RPM with sane upper bound validation.
pub fn decode_tachometer_rpm(hi: u8, lo: u8) -> Result<u32, PlatformError> {
    let raw = u32::from(u16::from_be_bytes([hi, lo]));
    if raw > MAX_SANE_FAN_RPM {
        return Err(PlatformError::InvalidArgument(
            "EC fan tachometer reading outside sane RPM bounds",
        ));
    }
    Ok(raw)
}

impl PlatformBackend for UwccBackend {
    fn kind(&self) -> PlatformBackendKind {
        PlatformBackendKind::Uwcc
    }

    fn is_available(&self) -> bool {
        self.transport.is_available() && self.info.api_version == UWCC_API_VERSION
    }

    fn capabilities(&self) -> PlatformCapabilities {
        self.capabilities.clone()
    }

    fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
        self.require_ec()?;
        let reg = match fan_idx {
            0 => uwcc_ec_reg::CPU_TEMP_C,
            1 => uwcc_ec_reg::GPU_TEMP_C,
            _ => {
                return Err(PlatformError::InvalidArgument(
                    "Uniwill fan index must be 0 (CPU) or 1 (GPU)",
                ))
            }
        };
        let temp = i32::from(self.transport.ec_read(reg)?);
        if temp == 0 || temp > 150 {
            return Err(PlatformError::SensorUnavailable(fan_idx));
        }
        Ok(temp)
    }

    fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
        self.require_ec()?;
        let reg = match fan_idx {
            0 => uwcc_ec_reg::CPU_FAN_DUTY_READ,
            1 => uwcc_ec_reg::GPU_FAN_DUTY_READ,
            _ => {
                return Err(PlatformError::InvalidArgument(
                    "Uniwill fan index must be 0 (CPU) or 1 (GPU)",
                ))
            }
        };
        let raw = self.transport.ec_read(reg)?;
        // Valid EC duty is 0..=200; reject out-of-range raw values (201..=255) instead of
        // clamping them to Ok(100), which would falsify UCC-02 dead-man readback verification.
        if raw > 200 {
            return Err(PlatformError::Unavailable);
        }
        Ok(ec_duty_to_percent(raw))
    }

    fn read_fan_rpm(&self, fan_idx: usize) -> Result<u32, PlatformError> {
        self.require_ec()?;
        let (hi_reg, lo_reg) = match fan_idx {
            0 => (uwcc_ec_reg::CPU_FAN_RPM_HI, uwcc_ec_reg::CPU_FAN_RPM_LO),
            1 => (uwcc_ec_reg::GPU_FAN_RPM_HI, uwcc_ec_reg::GPU_FAN_RPM_LO),
            _ => {
                return Err(PlatformError::InvalidArgument(
                    "Uniwill fan index must be 0 (CPU) or 1 (GPU)",
                ))
            }
        };
        // Tear-free 16-bit read: hi1 -> lo -> hi2 (up to 3 attempts).
        for _ in 0..3 {
            let hi1 = self.transport.ec_read(hi_reg)?;
            let lo = self.transport.ec_read(lo_reg)?;
            let hi2 = self.transport.ec_read(hi_reg)?;
            if hi1 == hi2 {
                return decode_tachometer_rpm(hi1, lo);
            }
        }
        Err(PlatformError::Unavailable)
    }

    fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
        self.require_ec()?;
        if !self.capabilities.device.fan_control {
            return Err(PlatformError::Unsupported(
                "Kernel dead-man switch unavailable: upgrade uwcc-rs DKMS (manual fan control disabled fail-closed)",
            ));
        }
        if percent > 100 {
            return Err(PlatformError::InvalidArgument(
                "Fan speed percentage must be 0..=100",
            ));
        }
        let reg = match fan_idx {
            0 => uwcc_ec_reg::CPU_FAN_DUTY_WRITE,
            1 => uwcc_ec_reg::GPU_FAN_DUTY_WRITE,
            _ => {
                return Err(PlatformError::InvalidArgument(
                    "Uniwill fan index must be 0 (CPU) or 1 (GPU)",
                ))
            }
        };

        // Serialize both RamFan tables and the shared boost bit with the same target snapshot.
        let mut targets_guard = self
            .manual_fan_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let deadman_gen = self.ensure_deadman_claimed()?;
        let mut next_targets = *targets_guard;
        next_targets[fan_idx] = Some(percent);
        // An unset peer gets a fail-safe table, not a vote for global boost.
        let cpu_target = next_targets[0].unwrap_or(100);
        let gpu_target = next_targets[1].unwrap_or(100);
        let explicit_boost = self.explicit_fan_boost.load(Ordering::Acquire);

        // On Uniwill 0x1A with RamFan 1.5 (0x078E BIT(6) == 1), legacy 0x1804/0x1809 are unmapped
        // (read back 0xFF) and firmware caps non-RamFan/non-boost duty at ~57-58% (~3400 RPM).
        // Drive independent CPU/GPU targets across the full 0..=100% range via RamFan 1.5 while
        // preserving Custom mode (CUME + 0x0726 BIT(7) + UFME). BOOST forces
        // both fans to maximum, so only engage it when both targets request it.
        if self.is_chassis_0x1a() && self.ramfan_supported {
            let shared_target = match next_targets {
                [Some(cpu), Some(gpu)] => cpu.min(gpu),
                _ => 0,
            };
            // With F-31 fixed (`duty[0]` encodes `points[0].duty_percent` rather than forcing 0x00),
            // 0% target uses `(79°C, 0%) -> (80°C, 30%) -> (RAMFAN_MAX_TEMP_C, 100%)` so slot 0
            // holds 0% below 80°C while the upper points step to 30% and 100% as a thermal ramp.
            let build_points = |target: u8| -> ([RamFanPoint; 4], usize) {
                if target == 0 {
                    (
                        [
                            RamFanPoint::new(79, 0),
                            RamFanPoint::new(80, 30),
                            RamFanPoint::new(RAMFAN_MAX_TEMP_C, 100),
                            RamFanPoint::default(),
                        ],
                        3,
                    )
                } else if target < 30 {
                    (
                        [
                            RamFanPoint::new(0, 0),
                            RamFanPoint::new(1, target),
                            RamFanPoint::new(90, 30),
                            RamFanPoint::new(RAMFAN_MAX_TEMP_C, 100),
                        ],
                        4,
                    )
                } else {
                    (
                        [
                            RamFanPoint::new(0, 0),
                            RamFanPoint::new(1, target),
                            RamFanPoint::default(),
                            RamFanPoint::default(),
                        ],
                        2,
                    )
                }
            };
            let (cpu_points, cpu_len) = build_points(cpu_target);
            let (gpu_points, gpu_len) = build_points(gpu_target);
            let curve = RamFanCurve::from_points(&cpu_points[..cpu_len], &gpu_points[..gpu_len])?;

            // Hold locks continuously in strict order `manual_fan_targets -> ramfan.state -> ec_rmw_lock`
            // across mode setup, RamFan curve upload, and masked RMW rollback.
            self.ramfan.with_state_and_ec_lock(
                |ramfan_state, ec_guard| -> Result<(), PlatformError> {
                    let prev_ap_oem = self.read_ec_ctrl(uwcc_ec_reg::AP_OEM)?;
                    let prev_ctrl = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_CTRL)?;
                    let prev_cume = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_ENABLE)?;
                    let prev_fan_mode = self.read_ec_ctrl(uwcc_ec_reg::FAN_MANUAL_MODE)?;

                    let mut mutated_ap_oem = false;
                    let mut mutated_ctrl = false;
                    let mut mutated_cume = false;
                    let mut mutated_shadow: Option<u8> = None;
                    let mut mutated_fan_mode = false;

                    let rollback = |mutated_ap_oem: bool,
                                    mutated_ctrl: bool,
                                    mutated_cume: bool,
                                    mutated_shadow: Option<u8>,
                                    mutated_fan_mode: bool,
                                    apply_curve_failed: bool,
                                    boost_still_enabled: bool| {
                        // Clear UFME before CUME if 0x07C6 BIT(2) was disarmed so 0x1A never
                        // drops into 45 W Office mode or stays in unlatched manual fan mode.
                        let oem6_disarmed = apply_curve_failed
                            && self
                                .read_ec_ctrl(uwcc_ec_reg::AP_OEM_6)
                                .map(|v| (v & uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT) == 0)
                                .unwrap_or(true);
                        if mutated_fan_mode || oem6_disarmed {
                            let mode_mask = uwcc_ec_reg::FAN_MODE_USER_BIT
                                | uwcc_ec_reg::FAN_MODE_TURBO_BIT
                                | uwcc_ec_reg::FAN_MODE_HIGH_BIT
                                | uwcc_ec_reg::FAN_MODE_BOOST_BIT;
                            let mut desired = prev_fan_mode & mode_mask;
                            if apply_curve_failed && !boost_still_enabled {
                                desired &= !uwcc_ec_reg::FAN_MODE_BOOST_BIT;
                            }
                            if oem6_disarmed
                                && ((prev_cume & uwcc_ec_reg::CUSTOM_MODE_CUME_BIT) != 0
                                    || (prev_fan_mode & uwcc_ec_reg::FAN_MODE_HIGH_BIT) == 0)
                            {
                                desired &= !uwcc_ec_reg::FAN_MODE_USER_BIT;
                            }
                            let clear_mask = mode_mask & !desired;
                            let _ = self.rmw_ec_bits_locked(
                                ec_guard,
                                uwcc_ec_reg::FAN_MANUAL_MODE,
                                desired,
                                clear_mask,
                            );
                        }
                        if let Some(prev_s) = mutated_shadow {
                            let desired = prev_s & uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT;
                            let clear_mask = uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT & !desired;
                            let _ = self.rmw_ec_bits_locked(
                                ec_guard,
                                uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
                                desired,
                                clear_mask,
                            );
                        }
                        if mutated_cume {
                            let desired = prev_cume & uwcc_ec_reg::CUSTOM_MODE_CUME_BIT;
                            let clear_mask = uwcc_ec_reg::CUSTOM_MODE_CUME_BIT & !desired;
                            let _ = self.rmw_ec_bits_locked(
                                ec_guard,
                                uwcc_ec_reg::CUSTOM_MODE_ENABLE,
                                desired,
                                clear_mask,
                            );
                        }
                        if mutated_ctrl {
                            let desired = prev_ctrl & uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT;
                            let clear_mask = uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT & !desired;
                            let _ = self.rmw_ec_bits_locked(
                                ec_guard,
                                uwcc_ec_reg::CUSTOM_MODE_CTRL,
                                desired,
                                clear_mask,
                            );
                        }
                        if mutated_ap_oem {
                            let desired = prev_ap_oem & uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT;
                            let clear_mask = uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT & !desired;
                            let _ = self.rmw_ec_bits_locked(
                                ec_guard,
                                uwcc_ec_reg::AP_OEM,
                                desired,
                                clear_mask,
                            );
                        }
                    };

                    let mode_res = (|| -> Result<(), PlatformError> {
                        let next_ap_oem = prev_ap_oem | uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT;
                        if next_ap_oem != prev_ap_oem {
                            self.transport.ec_write(uwcc_ec_reg::AP_OEM, next_ap_oem)?;
                            mutated_ap_oem = true;
                        }
                        let next_ctrl = prev_ctrl | uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT;
                        if next_ctrl != prev_ctrl {
                            self.transport
                                .ec_write(uwcc_ec_reg::CUSTOM_MODE_CTRL, next_ctrl)?;
                            mutated_ctrl = true;
                        }
                        let next_cume = prev_cume | uwcc_ec_reg::CUSTOM_MODE_CUME_BIT;
                        if next_cume != prev_cume {
                            self.transport
                                .ec_write(uwcc_ec_reg::CUSTOM_MODE_ENABLE, next_cume)?;
                            mutated_cume = true;
                        }
                        if let Ok(prev_s) = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW) {
                            let next_s = prev_s | uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT;
                            if next_s != prev_s
                                && self
                                    .transport
                                    .ec_write(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW, next_s)
                                    .is_ok()
                            {
                                mutated_shadow = Some(prev_s);
                            }
                        }
                        let mut next_fan_mode = (prev_fan_mode | uwcc_ec_reg::FAN_MODE_USER_BIT)
                            & !(uwcc_ec_reg::FAN_MODE_TURBO_BIT | uwcc_ec_reg::FAN_MODE_HIGH_BIT);
                        let effective_explicit_boost = if explicit_boost
                            && (prev_fan_mode & uwcc_ec_reg::FAN_MODE_BOOST_BIT) == 0
                        {
                            self.explicit_fan_boost.store(false, Ordering::Release);
                            ramfan_state.clear_cached_state(false, true);
                            false
                        } else {
                            explicit_boost
                        };
                        if effective_explicit_boost || shared_target >= 98 {
                            next_fan_mode |= uwcc_ec_reg::FAN_MODE_BOOST_BIT;
                        } else if shared_target < 95 {
                            next_fan_mode &= !uwcc_ec_reg::FAN_MODE_BOOST_BIT;
                        }
                        if next_fan_mode != prev_fan_mode {
                            self.transport
                                .ec_write(uwcc_ec_reg::FAN_MANUAL_MODE, next_fan_mode)?;
                            mutated_fan_mode = true;
                        }
                        Ok(())
                    })();

                    if let Err(err) = mode_res {
                        if Self::is_deadman_lease_lost(&err) {
                            self.invalidate_deadman_lease_if_gen(deadman_gen);
                        }
                        rollback(
                            mutated_ap_oem,
                            mutated_ctrl,
                            mutated_cume,
                            mutated_shadow,
                            mutated_fan_mode,
                            false,
                            ramfan_state.is_fan_boost_enabled(),
                        );
                        return Err(err);
                    }

                    if let Err(err) =
                        self.ramfan
                            .apply_curve_with_ec_lock(ramfan_state, ec_guard, &curve)
                    {
                        if Self::is_deadman_lease_lost(&err) {
                            self.invalidate_deadman_lease_if_gen(deadman_gen);
                        }
                        let boost_still_enabled = ramfan_state.is_fan_boost_enabled();
                        self.explicit_fan_boost
                            .store(boost_still_enabled, Ordering::Release);
                        *targets_guard = [None, None];
                        rollback(
                            mutated_ap_oem,
                            mutated_ctrl,
                            mutated_cume,
                            mutated_shadow,
                            mutated_fan_mode,
                            true,
                            boost_still_enabled,
                        );
                        return Err(err);
                    }

                    Ok(())
                },
            )?;

            *targets_guard = next_targets;
            return Ok(());
        }

        // Legacy PWM has no independent full-range tables.
        let max_target = next_targets.into_iter().flatten().max().unwrap_or(percent);
        let duty = percent_to_ec_duty(percent);
        let peer_idx = 1 - fan_idx;
        let peer_reg = match peer_idx {
            0 => uwcc_ec_reg::CPU_FAN_DUTY_WRITE,
            _ => uwcc_ec_reg::GPU_FAN_DUTY_WRITE,
        };
        let unset_peer = next_targets[peer_idx].is_none();
        // Legacy path (non-0x1A or 0x1A without 0x078E BIT(6) RamFan 1.5):
        // On Uniwill 0x1A, setting UFME (0x0751 BIT(7)) without CUME (0x0727 BIT(6)) forces
        // Office mode (45 W CPU cap). Latch Custom mode bits and disarm RamFan table latch.
        let mut should_invalidate_ramfan = false;
        let mut should_clear_ramfan_boost = false;
        let legacy_res = {
            let ec_guard = self.lock_ec_rmw();
            let mut mutated_ap_oem: Option<u8> = None;
            let mut mutated_ctrl: Option<u8> = None;
            let mut mutated_cume: Option<u8> = None;
            let mut mutated_shadow: Option<u8> = None;
            let mut mutated_oem6: Option<u8> = None;
            let rollback_0x1a = |ap_oem: Option<u8>,
                                 ctrl: Option<u8>,
                                 cume: Option<u8>,
                                 shadow: Option<u8>,
                                 oem6: Option<u8>| {
                if let Some(v) = oem6 {
                    let mask = uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT;
                    let set_bits = v & mask;
                    let _ = self.rmw_ec_bits_locked(
                        &ec_guard,
                        uwcc_ec_reg::AP_OEM_6,
                        set_bits,
                        mask & !set_bits,
                    );
                }
                if let Some(v) = shadow {
                    let mask = uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT;
                    let set_bits = v & mask;
                    let _ = self.rmw_ec_bits_locked(
                        &ec_guard,
                        uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
                        set_bits,
                        mask & !set_bits,
                    );
                }
                if let Some(v) = cume {
                    let mask = uwcc_ec_reg::CUSTOM_MODE_CUME_BIT;
                    let set_bits = v & mask;
                    let _ = self.rmw_ec_bits_locked(
                        &ec_guard,
                        uwcc_ec_reg::CUSTOM_MODE_ENABLE,
                        set_bits,
                        mask & !set_bits,
                    );
                }
                if let Some(v) = ctrl {
                    let mask = uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT;
                    let set_bits = v & mask;
                    let _ = self.rmw_ec_bits_locked(
                        &ec_guard,
                        uwcc_ec_reg::CUSTOM_MODE_CTRL,
                        set_bits,
                        mask & !set_bits,
                    );
                }
                if let Some(v) = ap_oem {
                    let mask = uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT;
                    let set_bits = v & mask;
                    let _ = self.rmw_ec_bits_locked(
                        &ec_guard,
                        uwcc_ec_reg::AP_OEM,
                        set_bits,
                        mask & !set_bits,
                    );
                }
            };
            (|| -> Result<(), PlatformError> {
                if self.is_chassis_0x1a() {
                    let prev_ap_oem = self.read_ec_ctrl(uwcc_ec_reg::AP_OEM)?;
                    let prev_ctrl = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_CTRL)?;
                    let prev_cume = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_ENABLE)?;
                    let prev_oem6 = self.read_ec_ctrl(uwcc_ec_reg::AP_OEM_6)?;

                    let setup_res = (|| -> Result<(), PlatformError> {
                        let next_ap_oem = prev_ap_oem | uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT;
                        if next_ap_oem != prev_ap_oem {
                            self.transport.ec_write(uwcc_ec_reg::AP_OEM, next_ap_oem)?;
                            mutated_ap_oem = Some(prev_ap_oem);
                        }
                        let next_ctrl = prev_ctrl | uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT;
                        if next_ctrl != prev_ctrl {
                            self.transport
                                .ec_write(uwcc_ec_reg::CUSTOM_MODE_CTRL, next_ctrl)?;
                            mutated_ctrl = Some(prev_ctrl);
                        }
                        let next_cume = prev_cume | uwcc_ec_reg::CUSTOM_MODE_CUME_BIT;
                        if next_cume != prev_cume {
                            self.transport
                                .ec_write(uwcc_ec_reg::CUSTOM_MODE_ENABLE, next_cume)?;
                            mutated_cume = Some(prev_cume);
                        }
                        if let Ok(prev_s) = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW) {
                            let next_s = prev_s | uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT;
                            if next_s != prev_s
                                && self
                                    .transport
                                    .ec_write(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW, next_s)
                                    .is_ok()
                            {
                                mutated_shadow = Some(prev_s);
                            }
                        }
                        let next_oem6 = prev_oem6 & !uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT;
                        if next_oem6 != prev_oem6 {
                            self.transport.ec_write(uwcc_ec_reg::AP_OEM_6, next_oem6)?;
                            mutated_oem6 = Some(prev_oem6);
                        }
                        Ok(())
                    })();
                    if let Err(err) = setup_res {
                        rollback_0x1a(
                            mutated_ap_oem,
                            mutated_ctrl,
                            mutated_cume,
                            mutated_shadow,
                            mutated_oem6,
                        );
                        return Err(err);
                    }
                    should_invalidate_ramfan = true;
                }
                let prev = match self.read_ec_ctrl(uwcc_ec_reg::FAN_MANUAL_MODE) {
                    Ok(v) => v,
                    Err(err) => {
                        rollback_0x1a(
                            mutated_ap_oem,
                            mutated_ctrl,
                            mutated_cume,
                            mutated_shadow,
                            mutated_oem6,
                        );
                        return Err(err);
                    }
                };
                let prev_peer = if unset_peer {
                    self.read_ec_ctrl(peer_reg).ok()
                } else {
                    None
                };
                let mut next = prev | uwcc_ec_reg::FAN_MODE_USER_BIT;
                // On Uniwill 0x1A, legacy manual duty caps around ~60% (~3500 RPM) unless FAN_MODE_BOOST
                // (0x0751 BIT(6)) is set (hysteresis over max(cpu, gpu): >= 98% on, < 95% off), and
                // Office/Turbo bits must be cleared.
                if self.is_chassis_0x1a() {
                    next &= !(uwcc_ec_reg::FAN_MODE_TURBO_BIT | uwcc_ec_reg::FAN_MODE_HIGH_BIT);
                    let effective_explicit_boost =
                        if explicit_boost && (prev & uwcc_ec_reg::FAN_MODE_BOOST_BIT) == 0 {
                            self.explicit_fan_boost.store(false, Ordering::Release);
                            should_clear_ramfan_boost = true;
                            false
                        } else {
                            explicit_boost
                        };
                    if effective_explicit_boost || max_target >= 98 {
                        next |= uwcc_ec_reg::FAN_MODE_BOOST_BIT;
                    } else if max_target < 95 {
                        next &= !uwcc_ec_reg::FAN_MODE_BOOST_BIT;
                    }
                }
                let changed_mode = next != prev;
                if changed_mode {
                    if let Err(err) = self.transport.ec_write(uwcc_ec_reg::FAN_MANUAL_MODE, next) {
                        rollback_0x1a(
                            mutated_ap_oem,
                            mutated_ctrl,
                            mutated_cume,
                            mutated_shadow,
                            mutated_oem6,
                        );
                        return Err(err);
                    }
                }
                let mut mutated_peer = false;
                if unset_peer {
                    if let Err(err) = self.transport.ec_write(peer_reg, percent_to_ec_duty(100)) {
                        if changed_mode {
                            let fan_mask = uwcc_ec_reg::FAN_MODE_USER_BIT
                                | uwcc_ec_reg::FAN_MODE_TURBO_BIT
                                | uwcc_ec_reg::FAN_MODE_HIGH_BIT
                                | uwcc_ec_reg::FAN_MODE_BOOST_BIT;
                            let set_bits = prev & fan_mask;
                            let _ = self.rmw_ec_bits_locked(
                                &ec_guard,
                                uwcc_ec_reg::FAN_MANUAL_MODE,
                                set_bits,
                                fan_mask & !set_bits,
                            );
                        }
                        rollback_0x1a(
                            mutated_ap_oem,
                            mutated_ctrl,
                            mutated_cume,
                            mutated_shadow,
                            mutated_oem6,
                        );
                        return Err(err);
                    }
                    mutated_peer = true;
                }
                if let Err(err) = self.transport.ec_write(reg, duty) {
                    if mutated_peer {
                        if let Some(prev_p) = prev_peer {
                            let _ = self.transport.ec_write(peer_reg, prev_p);
                        }
                    }
                    if changed_mode {
                        let fan_mask = uwcc_ec_reg::FAN_MODE_USER_BIT
                            | uwcc_ec_reg::FAN_MODE_TURBO_BIT
                            | uwcc_ec_reg::FAN_MODE_HIGH_BIT
                            | uwcc_ec_reg::FAN_MODE_BOOST_BIT;
                        let set_bits = prev & fan_mask;
                        let _ = self.rmw_ec_bits_locked(
                            &ec_guard,
                            uwcc_ec_reg::FAN_MANUAL_MODE,
                            set_bits,
                            fan_mask & !set_bits,
                        );
                    }
                    rollback_0x1a(
                        mutated_ap_oem,
                        mutated_ctrl,
                        mutated_cume,
                        mutated_shadow,
                        mutated_oem6,
                    );
                    return Err(err);
                }
                Ok(())
            })()
        };
        if should_invalidate_ramfan {
            self.ramfan.invalidate_cache();
        }
        if should_clear_ramfan_boost {
            self.ramfan.clear_cached_state(false, true);
        }
        if let Err(ref err) = legacy_res {
            if Self::is_deadman_lease_lost(err) {
                self.invalidate_deadman_lease_if_gen(deadman_gen);
            }
        }
        legacy_res?;
        *targets_guard = next_targets;
        Ok(())
    }

    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        self.require_ec()?;
        let mut targets_guard = self
            .manual_fan_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let deadman_gen = self.current_deadman_gen();
        let clear_mask = uwcc_ec_reg::FAN_MODE_USER_BIT
            | uwcc_ec_reg::FAN_MODE_HIGH_BIT
            | uwcc_ec_reg::FAN_MODE_TURBO_BIT;
        let res = self.ramfan.restore_firmware_auto_clearing(clear_mask);
        self.explicit_fan_boost
            .store(self.ramfan.is_fan_boost_enabled(), Ordering::Release);
        if res.is_ok() {
            *targets_guard = [None, None];
        } else if let Err(err) = &res {
            if Self::is_deadman_lease_lost(err) {
                if let Some(gen) = deadman_gen {
                    self.invalidate_deadman_lease_if_gen(gen);
                }
            }
        }
        res
    }

    fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
        self.require_ec()?;
        let reg = Self::tdp_reg(index)?;
        let raw_byte = self.transport.ec_read(reg)?;
        if raw_byte == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        let raw = i32::from(raw_byte);
        if index == 2 && self.pl4_doubled {
            Ok(raw * 2)
        } else {
            Ok(raw)
        }
    }

    fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
        self.require_ec()?;
        self.smrw_limits
            .tdp_bounds(index)
            .ok_or(PlatformError::InvalidArgument(
                "Uniwill TDP channel index must be 0..=2",
            ))
    }

    fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
        self.require_ec()?;
        let (min_w, max_w) = self.read_tdp_limits(index)?;
        if !(min_w..=max_w).contains(&watts) {
            return Err(PlatformError::InvalidArgument(
                "TDP wattage outside SMRW hardware limits",
            ));
        }
        let reg = Self::tdp_reg(index)?;
        let encoded = if index == 2 && self.pl4_doubled {
            let half = watts / 2;
            if watts % 2 != 0 {
                tracing::warn!(
                    requested_watts = watts,
                    applied_watts = half * 2,
                    "PL4 register uses 2W units; truncating odd watt value"
                );
            }
            half
        } else {
            watts
        };
        let raw = u8::try_from(encoded)
            .map_err(|_| PlatformError::InvalidArgument("Power limit out of byte range"))?;
        if raw == u8::MAX {
            return Err(PlatformError::InvalidArgument(
                "Encoded TDP 0xFF (255) collides with EC bus-fault sentinel",
            ));
        }
        let ec_guard = self.lock_ec_rmw();
        if self.is_chassis_0x1a() {
            // On Uniwill 0x1A, custom PL1/PL2/PL4 only take effect in Custom mode (CUME + 0x0726
            // BIT(7) + AP_OEM BIT(0) + UFME); otherwise EC caps CPU at 45 W or zeroes 0x0783..=0x0785.
            let (entries, len) = self.enable_custom_mode_0x1a_locked_with_rollback(&ec_guard)?;
            let deadman_gen = self.current_deadman_gen();
            if let Err(err) = self.transport.ec_write(reg, raw) {
                if Self::is_deadman_lease_lost(&err) {
                    if let Some(gen) = deadman_gen {
                        self.invalidate_deadman_lease_if_gen(gen);
                    }
                }
                let _ = self.rollback_ec_rmw_entries(&ec_guard, &entries[..len]);
                return Err(err);
            }
            Ok(())
        } else {
            let deadman_gen = self.current_deadman_gen();
            let prev = self.read_ec_ctrl(uwcc_ec_reg::AP_OEM)?;
            let next = prev | uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT;
            let mutated = next != prev;
            if mutated {
                if let Err(err) = self.transport.ec_write(uwcc_ec_reg::AP_OEM, next) {
                    if Self::is_deadman_lease_lost(&err) {
                        if let Some(gen) = deadman_gen {
                            self.invalidate_deadman_lease_if_gen(gen);
                        }
                    }
                    return Err(err);
                }
            }
            if let Err(err) = self.transport.ec_write(reg, raw) {
                if Self::is_deadman_lease_lost(&err) {
                    if let Some(gen) = deadman_gen {
                        self.invalidate_deadman_lease_if_gen(gen);
                    }
                }
                if mutated {
                    let _ = self.rollback_ec_rmw_entries(
                        &ec_guard,
                        &[(
                            uwcc_ec_reg::AP_OEM,
                            uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT,
                            0,
                        )],
                    );
                }
                return Err(err);
            }
            Ok(())
        }
    }

    fn read_perf_profile(&self) -> Result<i32, PlatformError> {
        self.require_ec()?;
        if self.is_chassis_0x1a() {
            return match self.read_pmsc_mode()? {
                "custom" | "turbo" => Ok(3),
                "office" => Ok(1),
                _ => Ok(2),
            };
        }
        let code = i32::from(self.transport.ec_read(uwcc_ec_reg::PERF_MODE)?);
        if !(1..=3).contains(&code) {
            return Err(PlatformError::Unavailable);
        }
        Ok(code)
    }

    fn read_pmsc_mode(&self) -> Result<&'static str, PlatformError> {
        self.require_ec()?;
        // Follow DSDT PMSC priority:
        // 1. CUME (0x0727 BIT(6)) -> "custom"
        // 2. TBME (0x0751 BIT(4)) -> "turbo"
        // 3. UFME (0x0751 BIT(7)) -> "office"
        // 4. else                 -> "gaming"
        let cume_raw = self.transport.ec_read(uwcc_ec_reg::CUSTOM_MODE_ENABLE)?;
        if cume_raw == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        if (cume_raw & uwcc_ec_reg::CUSTOM_MODE_CUME_BIT) != 0 {
            return Ok("custom");
        }
        let fan_ctrl = self.transport.ec_read(uwcc_ec_reg::FAN_MANUAL_MODE)?;
        if fan_ctrl == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        if (fan_ctrl & uwcc_ec_reg::FAN_MODE_TURBO_BIT) != 0 {
            return Ok("turbo");
        }
        if (fan_ctrl & uwcc_ec_reg::FAN_MODE_USER_BIT) != 0 {
            return Ok("office");
        }
        Ok("gaming")
    }

    fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
        self.require_ec()?;
        if !(1..=3).contains(&profile_code) {
            return Err(PlatformError::InvalidArgument(
                "Uniwill performance profile code must be 1..=3",
            ));
        }
        if self.is_chassis_0x1a() {
            return match profile_code {
                // 1 = Silent / Office (green LED, 0x0751 = UFME | HIGH, CUME/BOOST/RamFan cleared)
                // 2 = Balanced / Gaming (clear UFME/TBME/HIGH/BOOST before CUME to avoid 45 W Office mode)
                1 | 2 => {
                    let mut targets_guard = self
                        .manual_fan_targets
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    self.ramfan
                        .with_state_and_ec_lock(|ramfan_state, ec_guard| {
                            let prev_oem6 = self.read_ec_ctrl(uwcc_ec_reg::AP_OEM_6)?;
                            let prev_ctrl = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_CTRL)?;
                            let prev_cume = self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_ENABLE)?;
                            let prev_fan_mode = self.read_ec_ctrl(uwcc_ec_reg::FAN_MANUAL_MODE)?;

                            let fan_mode_mask = uwcc_ec_reg::FAN_MODE_USER_BIT
                                | uwcc_ec_reg::FAN_MODE_TURBO_BIT
                                | uwcc_ec_reg::FAN_MODE_HIGH_BIT
                                | uwcc_ec_reg::FAN_MODE_BOOST_BIT;
                            let mut mutated = [(0u16, 0u8, 0u8); 5];
                            let mut mutated_len = 0usize;
                            let mut deadman_gen = self.current_deadman_gen();
                            let res = (|| -> Result<(), PlatformError> {
                                let next_oem6 =
                                    prev_oem6 & !uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT;
                                if next_oem6 != prev_oem6 {
                                    if (next_oem6 & 0x07) != 0 {
                                        deadman_gen = Some(self.ensure_deadman_claimed()?);
                                    }
                                    self.transport.ec_write(uwcc_ec_reg::AP_OEM_6, next_oem6)?;
                                    mutated[mutated_len] = (
                                        uwcc_ec_reg::AP_OEM_6,
                                        uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
                                        prev_oem6 & uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
                                    );
                                    mutated_len += 1;
                                }
                                if profile_code == 1 {
                                    let next_cume = prev_cume & !uwcc_ec_reg::CUSTOM_MODE_CUME_BIT;
                                    if next_cume != prev_cume {
                                        self.transport
                                            .ec_write(uwcc_ec_reg::CUSTOM_MODE_ENABLE, next_cume)?;
                                        mutated[mutated_len] = (
                                            uwcc_ec_reg::CUSTOM_MODE_ENABLE,
                                            uwcc_ec_reg::CUSTOM_MODE_CUME_BIT,
                                            prev_cume & uwcc_ec_reg::CUSTOM_MODE_CUME_BIT,
                                        );
                                        mutated_len += 1;
                                    }
                                    let next_ctrl = prev_ctrl & !uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT;
                                    if next_ctrl != prev_ctrl {
                                        self.transport
                                            .ec_write(uwcc_ec_reg::CUSTOM_MODE_CTRL, next_ctrl)?;
                                        mutated[mutated_len] = (
                                            uwcc_ec_reg::CUSTOM_MODE_CTRL,
                                            uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
                                            prev_ctrl & uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
                                        );
                                        mutated_len += 1;
                                    }
                                    let next_fan_mode = (prev_fan_mode
                                        | uwcc_ec_reg::FAN_MODE_USER_BIT
                                        | uwcc_ec_reg::FAN_MODE_HIGH_BIT)
                                        & !(uwcc_ec_reg::FAN_MODE_TURBO_BIT
                                            | uwcc_ec_reg::FAN_MODE_BOOST_BIT);
                                    if next_fan_mode != prev_fan_mode {
                                        if deadman_gen.is_none() {
                                            deadman_gen = Some(self.ensure_deadman_claimed()?);
                                        }
                                        if let Err(err) = self
                                            .transport
                                            .ec_write(uwcc_ec_reg::FAN_MANUAL_MODE, next_fan_mode)
                                        {
                                            if Self::is_deadman_lease_lost(&err) {
                                                if let Some(gen) = deadman_gen {
                                                    self.invalidate_deadman_lease_if_gen(gen);
                                                }
                                            }
                                            return Err(err);
                                        }
                                        mutated[mutated_len] = (
                                            uwcc_ec_reg::FAN_MANUAL_MODE,
                                            fan_mode_mask,
                                            prev_fan_mode & fan_mode_mask,
                                        );
                                        mutated_len += 1;
                                    }
                                } else {
                                    let next_fan_mode = prev_fan_mode & !fan_mode_mask;
                                    if next_fan_mode != prev_fan_mode {
                                        self.transport.ec_write(
                                            uwcc_ec_reg::FAN_MANUAL_MODE,
                                            next_fan_mode,
                                        )?;
                                        mutated[mutated_len] = (
                                            uwcc_ec_reg::FAN_MANUAL_MODE,
                                            fan_mode_mask,
                                            prev_fan_mode & fan_mode_mask,
                                        );
                                        mutated_len += 1;
                                    }
                                    let next_cume = prev_cume & !uwcc_ec_reg::CUSTOM_MODE_CUME_BIT;
                                    if next_cume != prev_cume {
                                        self.transport
                                            .ec_write(uwcc_ec_reg::CUSTOM_MODE_ENABLE, next_cume)?;
                                        mutated[mutated_len] = (
                                            uwcc_ec_reg::CUSTOM_MODE_ENABLE,
                                            uwcc_ec_reg::CUSTOM_MODE_CUME_BIT,
                                            prev_cume & uwcc_ec_reg::CUSTOM_MODE_CUME_BIT,
                                        );
                                        mutated_len += 1;
                                    }
                                    let next_ctrl = prev_ctrl & !uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT;
                                    if next_ctrl != prev_ctrl {
                                        self.transport
                                            .ec_write(uwcc_ec_reg::CUSTOM_MODE_CTRL, next_ctrl)?;
                                        mutated[mutated_len] = (
                                            uwcc_ec_reg::CUSTOM_MODE_CTRL,
                                            uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
                                            prev_ctrl & uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
                                        );
                                        mutated_len += 1;
                                    }
                                }
                                if let Ok(prev_shadow) =
                                    self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW)
                                {
                                    let next_shadow =
                                        prev_shadow & !uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT;
                                    if next_shadow != prev_shadow {
                                        match self.transport.ec_write(
                                            uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
                                            next_shadow,
                                        ) {
                                            Ok(()) => {
                                                mutated[mutated_len] = (
                                                    uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
                                                    uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
                                                    prev_shadow
                                                        & uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
                                                );
                                                mutated_len += 1;
                                            }
                                            Err(err) => {
                                                tracing::debug!(
                                                    %err,
                                                    "uwcc: optional EC 0x07E8 shadow clear skipped"
                                                );
                                            }
                                        }
                                    }
                                }
                                Ok(())
                            })();

                            if let Err(err) = res {
                                if Self::is_deadman_lease_lost(&err) {
                                    if let Some(gen) = deadman_gen {
                                        self.invalidate_deadman_lease_if_gen(gen);
                                    }
                                }
                                if !self.rollback_ec_rmw_entries(ec_guard, &mutated[..mutated_len])
                                {
                                    *targets_guard = [None, None];
                                    self.explicit_fan_boost.store(false, Ordering::Release);
                                    ramfan_state.clear_cached_state(true, true);
                                }
                                return Err(err);
                            }

                            *targets_guard = [None, None];
                            self.explicit_fan_boost.store(false, Ordering::Release);
                            ramfan_state.clear_cached_state(true, true);
                            Ok(())
                        })
                }
                // 3 = Enthusiast / Custom (white LED, full user TDP & fan control)
                3 => {
                    let ec_guard = self.lock_ec_rmw();
                    self.enable_custom_mode_0x1a_locked(&ec_guard)
                }
                _ => unreachable!(),
            };
        }
        self.transport
            .ec_write(uwcc_ec_reg::PERF_MODE, profile_code as u8)
    }

    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
        self.require_ec()?;
        // EC 0x0753 is CPU VRM current limit (forbidden in kernel EC write allowlist).
        // Software manual control enable is EC_ADDR_AP_OEM BIT(0) (0x0741) across Uniwill chassis.
        if enable {
            self.rmw_ec_bits(
                uwcc_ec_reg::AP_OEM,
                uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT,
                0,
            )
        } else {
            self.rmw_ec_bits(
                uwcc_ec_reg::AP_OEM,
                0,
                uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT,
            )
        }
    }

    fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
        self.require_ec()?;
        if self.is_chassis_0x1a() {
            return Err(PlatformError::Unsupported(
                "Raw EC 0x0752 mode writes are unsupported on chassis 0x1A; use set_perf_profile",
            ));
        }
        if !(0..=255).contains(&mode) {
            return Err(PlatformError::InvalidArgument(
                "Uniwill mode must be in 0..=255",
            ));
        }
        self.transport.ec_write(uwcc_ec_reg::PERF_MODE, mode as u8)
    }

    fn read_webcam(&self) -> Result<bool, PlatformError> {
        self.require_available()?;
        let controller = self.webcam.as_ref().ok_or(PlatformError::Unsupported(
            "Webcam sysfs controller not configured",
        ))?;
        controller.is_enabled()
    }

    fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
        self.require_available()?;
        let controller = self.webcam.as_ref().ok_or(PlatformError::Unsupported(
            "Webcam sysfs controller not configured",
        ))?;
        controller.set_enabled(enabled)
    }

    fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
        self.require_ec()?;
        let raw = self.transport.ec_read(uwcc_ec_reg::TCC_OFFSET_READ)?;
        if raw == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        let offset = raw & uwcc_ec_reg::TCC_OFFSET_MASK;
        if offset > MAX_TCC_OFFSET_C {
            return Err(PlatformError::Unavailable);
        }
        Ok(offset)
    }

    fn set_tcc_offset(&self, offset_c: u8) -> Result<(), PlatformError> {
        self.require_ec()?;
        if offset_c > MAX_TCC_OFFSET_C {
            return Err(PlatformError::InvalidArgument(
                "CPU TCC offset must be 0..=40 C",
            ));
        }
        // Always set BIT(7) (`TCC_OFFSET_ENABLE_BIT`) for all 0..=40 °C offsets (including 0 °C =
        // 105 °C TjMax -> 0x80). Writing 0x00 disables software override and falls back to the EC
        // factory baseline (e.g. 0x07D9 = 25 -> 80 °C on Uniwill 0x1A); 0x00 is reserved strictly
        // for teardown on exit (`UwccBackend::drop`).
        let raw = uwcc_ec_reg::TCC_OFFSET_ENABLE_BIT | offset_c;
        self.write_tcc_reg_compat(raw)
    }

    fn read_pwup_level(&self) -> Result<u32, PlatformError> {
        self.require_ec()?;
        let raw = self.transport.ec_read(uwcc_ec_reg::LC_STATUS)?;
        if raw == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        Ok(u32::from(
            (raw >> uwcc_ec_reg::LC_OC_LEVEL_SHIFT) & uwcc_ec_reg::LC_OC_LEVEL_MASK,
        ))
    }

    fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        self.require_pwup()?;
        self.transport.pwup(enable, level)
    }

    fn read_power_adapter_info(&self) -> Result<PowerAdapterInfo, PlatformError> {
        if !self.is_chassis_0x1a() {
            return Err(PlatformError::Unsupported(
                "Unknown adapter register layout",
            ));
        }
        UwccBackend::read_power_adapter_info(self)
    }

    fn read_battery_ec_info(&self) -> Result<crate::BatteryEcInfo, PlatformError> {
        if !self.is_chassis_0x1a() {
            return Err(PlatformError::Unsupported(
                "Unknown battery EC register layout",
            ));
        }
        UwccBackend::read_battery_ec_info(self)
    }

    fn read_ctgp_limits(&self) -> Option<(i32, i32)> {
        if self.is_available()
            && (self.info.flags & UWCC_FLAG_HAS_EC) != 0
            && self.capabilities.device.ctgp_supported
        {
            Some((self.smrw_limits.ctgp_min_w, self.smrw_limits.ctgp_max_w))
        } else {
            None
        }
    }

    fn read_ctgp_watts(&self) -> Result<i32, PlatformError> {
        self.require_ec()?;
        // When software cTGP override is latched (0x0743 BIT(2)), read back the programmed
        // register 0x0744 first: EC live telemetry 0x0788 updates asynchronously (or stays at
        // idle/P8 value), which would otherwise fail immediate post-write verification.
        let ctgp_override_active =
            self.transport
                .ec_read(uwcc_ec_reg::CTGP_DB_CTRL)
                .is_ok_and(|ctrl| {
                    ctrl != u8::MAX && (ctrl & uwcc_ec_reg::CTGP_DB_CTGP_ENABLE_BIT) != 0
                });
        let mut initial_offset: Option<Result<u8, PlatformError>> = None;
        if ctgp_override_active {
            let res = self.transport.ec_read(uwcc_ec_reg::CTGP_WATTS);
            if let Ok(offset) = res {
                if offset != u8::MAX {
                    return Ok(self.smrw_limits.base_tgp_w + i32::from(offset));
                }
            }
            initial_offset = Some(res);
        }
        if let Ok(live) = self.transport.ec_read(uwcc_ec_reg::CTGP_LIVE_OFFSET) {
            if live != u8::MAX {
                return Ok(self.smrw_limits.base_tgp_w + i32::from(live));
            }
        }
        let offset = match initial_offset {
            Some(res) => res?,
            None => self.transport.ec_read(uwcc_ec_reg::CTGP_WATTS)?,
        };
        if offset == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        Ok(self.smrw_limits.base_tgp_w + i32::from(offset))
    }

    fn set_ctgp_watts(&self, watts: i32) -> Result<(), PlatformError> {
        self.set_ctgp(watts)
    }

    fn dynamic_boost_range_w(&self) -> Option<(i32, i32)> {
        PlatformBackend::read_ctgp_limits(self)?;
        Some(self.read_dynamic_boost_limits())
    }

    fn read_dynamic_boost_watts(&self) -> Result<i32, PlatformError> {
        self.require_ec()?;
        let mut initial_raw: Option<Result<u8, PlatformError>> = None;
        if let Ok(ctrl) = self.transport.ec_read(uwcc_ec_reg::CTGP_DB_CTRL) {
            if ctrl != u8::MAX && (ctrl & uwcc_ec_reg::CTGP_DB_DB_ENABLE_BIT) != 0 {
                let res = self.transport.ec_read(uwcc_ec_reg::DYNAMIC_BOOST_WATTS);
                if let Ok(raw) = res {
                    if raw != u8::MAX {
                        return Ok(i32::from(raw));
                    }
                }
                initial_raw = Some(res);
            } else if self.dynamic_boost_zero_latched.load(Ordering::Acquire) {
                let res = self.transport.ec_read(uwcc_ec_reg::DYNAMIC_BOOST_WATTS);
                let is_zero = matches!(res, Ok(0));
                initial_raw = Some(res);
                if is_zero
                    && self
                        .transport
                        .ec_read(uwcc_ec_reg::DB_TPP_TARGET)
                        .is_ok_and(|tpp| tpp == 0)
                {
                    return Ok(0);
                }
            }
        }
        if let Ok(live) = self.transport.ec_read(uwcc_ec_reg::DB_LIVE_WATTS) {
            if live != u8::MAX {
                return Ok(i32::from(live));
            }
        }
        let raw = match initial_raw {
            Some(res) => res?,
            None => self.transport.ec_read(uwcc_ec_reg::DYNAMIC_BOOST_WATTS)?,
        };
        if raw == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        Ok(i32::from(raw))
    }

    fn set_dynamic_boost_watts(&self, watts: i32) -> Result<(), PlatformError> {
        self.set_dynamic_boost(watts)
    }

    fn charging_profiles_available(&self) -> Vec<String> {
        if self.is_available() && (self.info.flags & UWCC_FLAG_HAS_EC) != 0 {
            vec![
                "high_capacity".to_string(),
                "balanced".to_string(),
                "stationary".to_string(),
            ]
        } else {
            Vec::new()
        }
    }

    fn read_charging_profile(&self) -> Result<String, PlatformError> {
        self.require_available()?;
        if (self.info.flags & UWCC_FLAG_HAS_EC) == 0 {
            return Err(PlatformError::Unsupported(
                "EC unavailable for charging profile read",
            ));
        }
        let raw = self.transport.ec_read(uwcc_ec_reg::BATTERY_CHARGE_MODE)?;
        let mode = match raw & uwcc_ec_reg::BATTERY_CHARGE_MODE_MASK {
            uwcc_ec_reg::BATTERY_MODE_HIGH_CAPACITY => "high_capacity",
            uwcc_ec_reg::BATTERY_MODE_BALANCED => "balanced",
            uwcc_ec_reg::BATTERY_MODE_STATIONARY => "stationary",
            _ => {
                return Err(PlatformError::Unavailable);
            }
        };
        Ok(mode.to_string())
    }

    fn set_charging_profile(&self, profile: &str) -> Result<(), PlatformError> {
        self.require_ec()?;
        let bits = match profile.trim() {
            "high_capacity" => uwcc_ec_reg::BATTERY_MODE_HIGH_CAPACITY,
            "balanced" => uwcc_ec_reg::BATTERY_MODE_BALANCED,
            "stationary" => uwcc_ec_reg::BATTERY_MODE_STATIONARY,
            _ => {
                return Err(PlatformError::InvalidArgument(
                    "Unknown charging profile descriptor",
                ));
            }
        };
        self.rmw_ec_bits(
            uwcc_ec_reg::BATTERY_CHARGE_MODE,
            bits,
            uwcc_ec_reg::BATTERY_CHARGE_MODE_MASK,
        )
    }

    fn has_lid_logo_ec(&self) -> bool {
        if !self.is_available() || (self.info.flags & UWCC_FLAG_HAS_EC) == 0 {
            return false;
        }
        self.transport
            .ec_read(uwcc_ec_reg::LOGO_BRIGHTNESS)
            .is_ok_and(|val| val != u8::MAX && (val & uwcc_ec_reg::LOGO_EXISTS_BIT) != 0)
    }

    fn set_lid_logo_ec(
        &self,
        enabled: bool,
        r: u8,
        g: u8,
        b: u8,
        brightness: u8,
    ) -> Result<(), PlatformError> {
        self.require_ec()?;
        let ec_guard = self.lock_ec_rmw();
        let prev_ab = self.transport.ec_read(uwcc_ec_reg::LOGO_BRIGHTNESS)?;
        if prev_ab == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        if (prev_ab & uwcc_ec_reg::LOGO_EXISTS_BIT) == 0 {
            return Err(PlatformError::Unsupported(
                "Lid logo EC hardware not present",
            ));
        }
        let preserved_low = (prev_ab & 0x1F) | uwcc_ec_reg::LOGO_EXISTS_BIT;
        let enable_logo = enabled && brightness > 0 && (r != 0 || g != 0 || b != 0);
        // Guard 0x07C5 BIT(5) so we never clobber Whisper Mode BIT(6) or other flags.
        let oem5 = self.read_ec_ctrl(uwcc_ec_reg::OEM_BYTE5)?;
        let mut mutated_oem5 = false;
        if (oem5 & uwcc_ec_reg::OEM_BYTE5_WHISPER_REQ_BIT) == 0 {
            let next_oem5 = if enable_logo {
                oem5 | uwcc_ec_reg::OEM_BYTE5_LOGO_BIT
            } else {
                oem5 & !uwcc_ec_reg::OEM_BYTE5_LOGO_BIT
            };
            if next_oem5 != oem5 {
                self.transport.ec_write(uwcc_ec_reg::OEM_BYTE5, next_oem5)?;
                mutated_oem5 = true;
            }
        }
        let mut prev_rgb: Option<(u8, u8, u8)> = None;
        let mut wrote_r = false;
        let mut wrote_g = false;
        let mut wrote_b = false;
        let mut wrote_brightness = false;
        let write_res = if enable_logo {
            let scale = |v: u8| -> u8 { ((u16::from(v) * 50 + 127) / 255) as u8 };
            let (mut sr, mut sg, mut sb) = (scale(r), scale(g), scale(b));
            // EC treats (0, 0, 0) in 0x0769..=0x076B as "reload default from 0x076C..=0x076E";
            // bump the strongest non-zero channel to 1 so very dim colors never trigger fallback.
            if sr == 0 && sg == 0 && sb == 0 {
                if r >= g && r >= b {
                    sr = 1;
                } else if g >= b {
                    sg = 1;
                } else {
                    sb = 1;
                }
            }
            // 5 hardware brightness levels: 0x01 (off), 0x21 (25%), 0x41 (50%), 0x61 (75%), 0x81 (100%).
            let br_bits = match brightness {
                1..=63 => 0x20,
                64..=127 => 0x40,
                128..=191 => 0x60,
                _ => 0x80,
            };
            (|| -> Result<(), PlatformError> {
                let pr = self.read_ec_ctrl(uwcc_ec_reg::LOGO_R)?;
                let pg = self.read_ec_ctrl(uwcc_ec_reg::LOGO_G)?;
                let pb = self.read_ec_ctrl(uwcc_ec_reg::LOGO_B)?;
                prev_rgb = Some((pr, pg, pb));
                self.transport.ec_write(uwcc_ec_reg::LOGO_R, sr)?;
                wrote_r = true;
                self.transport.ec_write(uwcc_ec_reg::LOGO_G, sg)?;
                wrote_g = true;
                self.transport.ec_write(uwcc_ec_reg::LOGO_B, sb)?;
                wrote_b = true;
                self.transport
                    .ec_write(uwcc_ec_reg::LOGO_BRIGHTNESS, preserved_low | br_bits)?;
                wrote_brightness = true;
                let prev_commit = self.read_ec_ctrl(uwcc_ec_reg::LOGO_COMMIT)?;
                self.transport.ec_write(
                    uwcc_ec_reg::LOGO_COMMIT,
                    prev_commit | uwcc_ec_reg::LOGO_COMMIT_VAL,
                )
            })()
        } else {
            (|| -> Result<(), PlatformError> {
                self.transport
                    .ec_write(uwcc_ec_reg::LOGO_BRIGHTNESS, preserved_low)?;
                wrote_brightness = true;
                let prev_commit = self.read_ec_ctrl(uwcc_ec_reg::LOGO_COMMIT)?;
                self.transport.ec_write(
                    uwcc_ec_reg::LOGO_COMMIT,
                    prev_commit | uwcc_ec_reg::LOGO_COMMIT_VAL,
                )
            })()
        };
        if let Err(err) = write_res {
            if wrote_brightness {
                let _ = self
                    .transport
                    .ec_write(uwcc_ec_reg::LOGO_BRIGHTNESS, prev_ab);
            }
            if let Some((pr, pg, pb)) = prev_rgb {
                if wrote_b {
                    let _ = self.transport.ec_write(uwcc_ec_reg::LOGO_B, pb);
                }
                if wrote_g {
                    let _ = self.transport.ec_write(uwcc_ec_reg::LOGO_G, pg);
                }
                if wrote_r {
                    let _ = self.transport.ec_write(uwcc_ec_reg::LOGO_R, pr);
                }
            }
            if mutated_oem5 {
                let desired = oem5 & uwcc_ec_reg::OEM_BYTE5_LOGO_BIT;
                let _ = self.rmw_ec_bits_locked(
                    &ec_guard,
                    uwcc_ec_reg::OEM_BYTE5,
                    desired,
                    uwcc_ec_reg::OEM_BYTE5_LOGO_BIT & !desired,
                );
            }
            return Err(err);
        }
        Ok(())
    }

    fn set_lightbar_power(&self, enabled: bool) -> Result<(), PlatformError> {
        if !self.has_ec_lightbar_power_reg {
            return Err(PlatformError::Unsupported("No legacy lightbar EC switch"));
        }
        self.require_ec()?;
        // Always keep BIT(0) (LIGHTBAR_APP_EXISTS) set; toggle BIT(2) (S0_OFF: 0 = on, 1 = off).
        if enabled {
            self.rmw_ec_bits(
                uwcc_ec_reg::LIGHTBAR_AC_CTRL,
                uwcc_ec_reg::LIGHTBAR_APP_EXISTS_BIT,
                uwcc_ec_reg::LIGHTBAR_S0_OFF_BIT,
            )
        } else {
            self.rmw_ec_bits(
                uwcc_ec_reg::LIGHTBAR_AC_CTRL,
                uwcc_ec_reg::LIGHTBAR_APP_EXISTS_BIT | uwcc_ec_reg::LIGHTBAR_S0_OFF_BIT,
                0,
            )
        }
    }

    fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        self.require_ec()?;
        let raw = self.transport.ec_read(uwcc_ec_reg::FN_LOCK)?;
        if raw == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        Ok((raw & uwcc_ec_reg::FN_LOCK_BIT) != 0)
    }

    fn set_fn_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        self.require_ec()?;
        if enabled {
            self.rmw_ec_bits(uwcc_ec_reg::FN_LOCK, uwcc_ec_reg::FN_LOCK_BIT, 0)
        } else {
            self.rmw_ec_bits(uwcc_ec_reg::FN_LOCK, 0, uwcc_ec_reg::FN_LOCK_BIT)
        }
    }

    fn read_win_lock(&self) -> Result<bool, PlatformError> {
        self.require_ec()?;
        let raw = self.transport.ec_read(uwcc_ec_reg::WIN_LOCK)?;
        if raw == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        Ok((raw & uwcc_ec_reg::WIN_LOCK_BIT) != 0)
    }

    fn set_win_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        self.require_ec()?;
        let _ec_guard = self.lock_ec_rmw();
        let currently_locked = self.read_win_lock()?;
        if currently_locked == enabled {
            return Ok(());
        }
        let prev_trigger = self.transport.ec_read(uwcc_ec_reg::WIN_LOCK_TRIGGER)?;
        if prev_trigger == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        self.transport.ec_write(
            uwcc_ec_reg::WIN_LOCK_TRIGGER,
            prev_trigger | uwcc_ec_reg::WIN_LOCK_BIT,
        )
    }

    fn read_usb_sleep_charging(&self) -> Result<bool, PlatformError> {
        self.require_ec()?;
        let raw = self.transport.ec_read(uwcc_ec_reg::USB_SLEEP_CHARGING)?;
        if raw == u8::MAX {
            return Err(PlatformError::Unavailable);
        }
        Ok((raw & uwcc_ec_reg::USB_SLEEP_CHARGING_BIT) != 0)
    }

    fn set_usb_sleep_charging(&self, enabled: bool) -> Result<(), PlatformError> {
        self.require_ec()?;
        if enabled {
            self.rmw_ec_bits(
                uwcc_ec_reg::USB_SLEEP_CHARGING,
                uwcc_ec_reg::USB_SLEEP_CHARGING_BIT,
                uwcc_ec_reg::WIN_LOCK_BIT,
            )
        } else {
            self.rmw_ec_bits(
                uwcc_ec_reg::USB_SLEEP_CHARGING,
                0,
                uwcc_ec_reg::USB_SLEEP_CHARGING_BIT | uwcc_ec_reg::WIN_LOCK_BIT,
            )
        }
    }

    fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
        self.require_ec()?;
        let raw_end = self.read_ec_ctrl(uwcc_ec_reg::CHARGE_CTRL)? & uwcc_ec_reg::CHARGE_CTRL_MASK;
        let end = if raw_end == 0 {
            MAX_CHARGE_THRESHOLD_PCT
        } else {
            raw_end
        };
        if !((MIN_CHARGE_THRESHOLD_PCT + 1)..=MAX_CHARGE_THRESHOLD_PCT).contains(&end) {
            return Err(PlatformError::InvalidArgument(
                "EC reported invalid charge threshold",
            ));
        }
        let fallback_start = || {
            let fallback = end.saturating_sub(5).max(MIN_CHARGE_THRESHOLD_PCT);
            if fallback >= end {
                end.saturating_sub(1)
            } else {
                fallback
            }
        };
        let start = if self.has_charge_start_reg {
            let raw_start = self.read_ec_ctrl(uwcc_ec_reg::CHARGE_LIMIT_DOWN)?;
            if (MIN_CHARGE_THRESHOLD_PCT..end).contains(&raw_start) {
                raw_start
            } else {
                fallback_start()
            }
        } else {
            fallback_start()
        };
        Ok((start, end))
    }

    fn set_charge_thresholds(&self, start: u8, end: u8) -> Result<(), PlatformError> {
        self.require_ec()?;
        const MAX_CHARGE_START_PCT: u8 = 95;
        if !(MIN_CHARGE_THRESHOLD_PCT..=MAX_CHARGE_START_PCT).contains(&start)
            || !(MIN_CHARGE_THRESHOLD_PCT..=MAX_CHARGE_THRESHOLD_PCT).contains(&end)
            || start >= end
        {
            return Err(PlatformError::InvalidArgument(
                "Charge thresholds must satisfy 20 <= start <= 95 and start < end <= 100",
            ));
        }
        let _ec_guard = self.lock_ec_rmw();
        let prev_end = self.read_ec_ctrl(uwcc_ec_reg::CHARGE_CTRL)?;
        // NEVER write back BIT(7) (CHARGE_CTRL_REACHED); write literal 100 (0x64) for 100%.
        // Skip unchanged writes to avoid wearing the external I2C EEPROM (0xA0:0xF3).
        let prev_end_masked = prev_end & uwcc_ec_reg::CHARGE_CTRL_MASK;
        let end_raw = end & uwcc_ec_reg::CHARGE_CTRL_MASK;
        let end_needs_write = prev_end_masked != end_raw;
        if !self.has_charge_start_reg {
            if end_needs_write {
                self.transport.ec_write(uwcc_ec_reg::CHARGE_CTRL, end_raw)?;
            }
            return Ok(());
        }
        let prev_start = self.read_ec_ctrl(uwcc_ec_reg::CHARGE_LIMIT_DOWN)?;
        let current_end = match prev_end_masked {
            0 => MAX_CHARGE_THRESHOLD_PCT,
            other => other,
        };
        let raise_end_first = start >= current_end;

        if raise_end_first && end_needs_write {
            self.transport.ec_write(uwcc_ec_reg::CHARGE_CTRL, end_raw)?;
        }
        let mut mutated_start = false;
        if prev_start != start {
            if let Err(err) = self
                .transport
                .ec_write(uwcc_ec_reg::CHARGE_LIMIT_DOWN, start)
            {
                if raise_end_first && end_needs_write {
                    let _ = self
                        .transport
                        .ec_write(uwcc_ec_reg::CHARGE_CTRL, prev_end_masked);
                }
                return Err(err);
            }
            mutated_start = true;
        }
        if !raise_end_first && end_needs_write {
            if let Err(err) = self.transport.ec_write(uwcc_ec_reg::CHARGE_CTRL, end_raw) {
                if mutated_start {
                    let _ = self
                        .transport
                        .ec_write(uwcc_ec_reg::CHARGE_LIMIT_DOWN, prev_start);
                }
                return Err(err);
            }
        }
        Ok(())
    }

    fn set_fan_boost(&self, enabled: bool) -> Result<(), PlatformError> {
        self.require_ec()?;
        if enabled && !self.capabilities.device.fan_control {
            return Err(PlatformError::Unsupported(
                "Kernel dead-man switch unavailable: upgrade uwcc-rs DKMS (manual fan control disabled fail-closed)",
            ));
        }
        let _targets_guard = self
            .manual_fan_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.ramfan
            .with_state_and_ec_lock(|ramfan_state, _ec_guard| {
                let prev = self.read_ec_ctrl(uwcc_ec_reg::FAN_MANUAL_MODE)?;
                let next = if enabled {
                    prev | uwcc_ec_reg::FAN_MODE_BOOST_BIT
                } else {
                    prev & !uwcc_ec_reg::FAN_MODE_BOOST_BIT
                };
                if next != prev {
                    let deadman_gen = if enabled || (next & uwcc_ec_reg::FAN_MODE_BOOST_BIT) != 0 {
                        Some(self.ensure_deadman_claimed()?)
                    } else {
                        self.current_deadman_gen()
                    };
                    if let Err(err) = self.transport.ec_write(uwcc_ec_reg::FAN_MANUAL_MODE, next) {
                        if Self::is_deadman_lease_lost(&err) {
                            if let Some(gen) = deadman_gen {
                                self.invalidate_deadman_lease_if_gen(gen);
                            }
                        }
                        return Err(err);
                    }
                } else if enabled {
                    let _ = self.ensure_deadman_claimed()?;
                }
                ramfan_state.set_fan_boost_cached(enabled);
                self.explicit_fan_boost.store(enabled, Ordering::Release);
                Ok(())
            })
    }

    fn apply_ramfan_curve(&self, curve: &RamFanCurve) -> Result<(), PlatformError> {
        self.require_ec()?;
        if !self.capabilities.device.fan_control {
            return Err(PlatformError::Unsupported(
                "Kernel dead-man switch unavailable: upgrade uwcc-rs DKMS (manual fan control disabled fail-closed)",
            ));
        }
        if !self.ramfan_supported {
            return Err(PlatformError::Unsupported(
                "RamFan 1.5 curves unsupported on this EC",
            ));
        }
        curve.validate()?;
        let mut targets_guard = self
            .manual_fan_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let deadman_gen = self.ensure_deadman_claimed()?;
        let had_manual_targets = targets_guard.iter().any(Option::is_some);
        let explicit_boost = self.explicit_fan_boost.load(Ordering::Acquire);
        self.ramfan
            .with_state_and_ec_lock(|ramfan_state, ec_guard| {
                let custom_mode_rb = if self.is_chassis_0x1a() {
                    Some(self.enable_custom_mode_0x1a_locked_with_rollback(ec_guard)?)
                } else {
                    None
                };
                if had_manual_targets && !explicit_boost {
                    if let Err(err) = self.rmw_ec_bits_locked(
                        ec_guard,
                        uwcc_ec_reg::FAN_MANUAL_MODE,
                        0,
                        uwcc_ec_reg::FAN_MODE_BOOST_BIT,
                    ) {
                        if Self::is_deadman_lease_lost(&err) {
                            self.invalidate_deadman_lease_if_gen(deadman_gen);
                        }
                        if let Some((entries, len)) = custom_mode_rb {
                            let _ = self.rollback_ec_rmw_entries(ec_guard, &entries[..len]);
                        }
                        return Err(err);
                    }
                }
                if let Err(err) =
                    self.ramfan
                        .apply_curve_with_ec_lock(ramfan_state, ec_guard, curve)
                {
                    if Self::is_deadman_lease_lost(&err) {
                        self.invalidate_deadman_lease_if_gen(deadman_gen);
                    }
                    let mut fan_manual_restored = false;
                    if let Some((entries, len)) = custom_mode_rb {
                        fan_manual_restored = entries[..len]
                            .iter()
                            .any(|(r, _, _)| *r == uwcc_ec_reg::FAN_MANUAL_MODE);
                        let _ = self.rollback_ec_rmw_entries(ec_guard, &entries[..len]);
                    }
                    if self.is_chassis_0x1a() && !fan_manual_restored {
                        let oem6_disarmed = self
                            .read_ec_ctrl(uwcc_ec_reg::AP_OEM_6)
                            .map(|v| (v & uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT) == 0)
                            .unwrap_or(true);
                        if oem6_disarmed {
                            let _ = self.rmw_ec_bits_locked(
                                ec_guard,
                                uwcc_ec_reg::FAN_MANUAL_MODE,
                                0,
                                uwcc_ec_reg::FAN_MODE_USER_BIT,
                            );
                        }
                    }
                    *targets_guard = [None, None];
                    self.explicit_fan_boost
                        .store(ramfan_state.is_fan_boost_enabled(), Ordering::Release);
                    return Err(err);
                }
                *targets_guard = [None, None];
                Ok(())
            })
    }

    fn poll_wmi_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
        self.require_wmi_events()?;
        self.transport.poll_event()
    }

    fn read_mux_state(&self) -> Result<MuxState, PlatformError> {
        self.require_available()?;
        if (self.info.flags & UWCC_FLAG_HAS_MUX) == 0 {
            return Err(PlatformError::Unsupported("Display MUX unsupported"));
        }
        let raw = self.transport.mux_get()?;
        Ok(MuxState {
            active_gpu: MuxActiveGpu::from_raw(raw.active_gpu),
            boot_mode: MuxBootMode::from_raw(raw.boot_mode),
        })
    }

    fn set_mux_boot_mode(&self, mode: MuxBootMode) -> Result<(), PlatformError> {
        self.require_available()?;
        if (self.info.flags & UWCC_FLAG_HAS_MUX) == 0 {
            return Err(PlatformError::Unsupported("Display MUX unsupported"));
        }
        let raw = mode.to_raw().ok_or(PlatformError::InvalidArgument(
            "MUX boot mode cannot be Unknown",
        ))?;
        self.transport.mux_set(raw)
    }

    fn is_deadman_lease_claimed(&self) -> bool {
        (self.info.flags & UWCC_FLAG_HAS_DEADMAN_TOKEN) != 0
            && self.deadman_claimed.load(Ordering::Acquire)
    }

    fn deadman_owner_generation(&self) -> Option<u64> {
        if (self.info.flags & UWCC_FLAG_HAS_DEADMAN_TOKEN) == 0 {
            return None;
        }
        let lease = self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
        (lease.claimed && lease.owner_generation != 0).then_some(lease.owner_generation)
    }

    fn deadman_last_proof_cycle_seq(&self) -> u64 {
        if (self.info.flags & UWCC_FLAG_HAS_DEADMAN_TOKEN) == 0 {
            return 0;
        }
        let lease = self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
        if lease.claimed && lease.owner_generation != 0 {
            lease.last_proof_cycle_seq
        } else {
            0
        }
    }

    fn heartbeat_deadman_with_proof(
        &self,
        proof: crate::platform::ThermalCycleProof,
    ) -> Result<(), PlatformError> {
        if (self.info.flags & UWCC_FLAG_HAS_DEADMAN_TOKEN) == 0 {
            return Ok(());
        }
        let mut lease = self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
        if !lease.claimed || lease.owner_generation == 0 {
            return Err(PlatformError::InvalidArgument(
                "dead-man lease is not claimed",
            ));
        }
        if proof.owner_generation() != lease.owner_generation {
            return Err(PlatformError::InvalidArgument(
                "ThermalCycleProof owner_generation mismatch (transferred/revoked)",
            ));
        }
        if proof.cycle_seq() == u64::MAX {
            return Err(PlatformError::InvalidArgument(
                "ThermalCycleProof cycle_seq saturated at u64::MAX",
            ));
        }
        if lease.last_proof_cycle_seq >= u64::MAX - 1 {
            lease.claimed = false;
            self.deadman_claimed.store(false, Ordering::Release);
            return Err(PlatformError::Unavailable);
        }
        if proof.cycle_seq() <= lease.last_proof_cycle_seq {
            return Err(PlatformError::InvalidArgument(
                "ThermalCycleProof cycle_seq already consumed or stale",
            ));
        }
        if lease.next_seq == u64::MAX {
            lease.claimed = false;
            self.deadman_claimed.store(false, Ordering::Release);
            return Err(PlatformError::Unavailable);
        }
        match self
            .transport
            .send_fan_heartbeat(lease.next_seq, lease.owner_generation, 0)
        {
            Ok(()) => {
                lease.last_proof_cycle_seq = proof.cycle_seq();
                if proof.cycle_seq() >= u64::MAX - 1 || lease.next_seq >= u64::MAX - 1 {
                    lease.claimed = false;
                    self.deadman_claimed.store(false, Ordering::Release);
                } else {
                    lease.next_seq += 1;
                }
                Ok(())
            }
            Err(err) => {
                lease.claimed = false;
                self.deadman_claimed.store(false, Ordering::Release);
                Err(err)
            }
        }
    }

    fn heartbeat_deadman(&self) -> Result<(), PlatformError> {
        if (self.info.flags & UWCC_FLAG_HAS_DEADMAN_TOKEN) == 0 {
            return Ok(());
        }
        let mut lease = self.deadman_lease.lock().unwrap_or_else(|e| e.into_inner());
        if !lease.claimed || lease.owner_generation == 0 {
            return Ok(());
        }
        if lease.next_seq == u64::MAX {
            lease.claimed = false;
            self.deadman_claimed.store(false, Ordering::Release);
            return Err(PlatformError::Unavailable);
        }
        match self
            .transport
            .send_fan_heartbeat(lease.next_seq, lease.owner_generation, 0)
        {
            Ok(()) => {
                if lease.next_seq < u64::MAX - 1 {
                    lease.next_seq += 1;
                } else {
                    lease.claimed = false;
                    self.deadman_claimed.store(false, Ordering::Release);
                }
                Ok(())
            }
            Err(err) => {
                lease.claimed = false;
                self.deadman_claimed.store(false, Ordering::Release);
                Err(err)
            }
        }
    }

    fn reset_deadman_lease(&self) {
        self.invalidate_deadman_lease();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    struct FailOnRegTransport {
        inner: MockUwccTransport,
        fail_write_reg: u16,
        fail_once: AtomicBool,
    }

    impl FailOnRegTransport {
        fn new(inner: MockUwccTransport, fail_write_reg: u16) -> Self {
            Self {
                inner,
                fail_write_reg,
                fail_once: AtomicBool::new(true),
            }
        }
    }

    impl UwccTransport for FailOnRegTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }

        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.inner.get_info()
        }

        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.inner.ec_read(addr)
        }

        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            if addr == self.fail_write_reg && self.fail_once.swap(false, AtomicOrdering::SeqCst) {
                return Err(PlatformError::Unavailable);
            }
            self.inner.ec_write(addr, val)
        }

        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }

        fn set_gpu_power(&self, op: u32, watts: u32) -> Result<(), PlatformError> {
            self.inner.set_gpu_power(op, watts)
        }

        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }

        fn heartbeat(&self, req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
            self.inner.heartbeat(req)
        }

        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }

        fn mux_get(&self) -> Result<UwccMuxState, PlatformError> {
            self.inner.mux_get()
        }

        fn mux_set(&self, mode: u32) -> Result<(), PlatformError> {
            self.inner.mux_set(mode)
        }
    }

    #[test]
    fn cold_start_gpu_fan_write_defaults_cpu_to_100_and_uses_zero_c_curve_on_ramfan() {
        let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        transport.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x80);
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x00);
        transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
        transport.set_reg(uwcc_ec_reg::AP_OEM_6, 0x00);

        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
        backend.set_fan_speed_percent(1, 20).unwrap();

        // Unset CPU peer defaults to fail-safe 100% (raw duty 200), GPU gets 20% (raw duty 40).
        assert_eq!(transport.get_reg(ramfan::reg::CPU_DUTY_BASE + 1), Some(200));
        assert_eq!(transport.get_reg(ramfan::reg::GPU_DUTY_BASE + 1), Some(40));

        // 0 C curve points: UpT[0] = 0, UpT[1] = 1 so a 0 C EC sensor failure still engages duty[1].
        assert_eq!(transport.get_reg(ramfan::reg::CPU_UP_BASE), Some(0));
        assert_eq!(transport.get_reg(ramfan::reg::CPU_UP_BASE + 1), Some(1));
        assert_eq!(transport.get_reg(ramfan::reg::GPU_UP_BASE), Some(0));
        assert_eq!(transport.get_reg(ramfan::reg::GPU_UP_BASE + 1), Some(1));

        // max_target is computed ONLY from explicitly commanded targets (20%), so BOOST must NOT latch.
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
                & uwcc_ec_reg::FAN_MODE_BOOST_BIT,
            0,
            "cold-start single-fan 20% must not spuriously latch FAN_MODE_BOOST"
        );
    }

    #[test]
    fn cold_start_gpu_fan_write_defaults_cpu_to_100_on_legacy_path_and_rolls_back_on_error() {
        // 1. Success path: legacy (non-RamFan) writes 200 (100%) to unset CPU peer and 40 (20%) to GPU.
        let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        transport.set_reg(uwcc_ec_reg::FAN_CTRL_CAPS, 0x00);
        transport.set_reg(uwcc_ec_reg::CPU_FAN_DUTY_WRITE, 0x10);
        transport.set_reg(uwcc_ec_reg::GPU_FAN_DUTY_WRITE, 0x10);
        transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);

        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
        backend.set_fan_speed_percent(1, 20).unwrap();

        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CPU_FAN_DUTY_WRITE),
            Some(200),
            "unset CPU peer must be driven to fail-safe 100% (200)"
        );
        assert_eq!(transport.get_reg(uwcc_ec_reg::GPU_FAN_DUTY_WRITE), Some(40));
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
                & uwcc_ec_reg::FAN_MODE_BOOST_BIT,
            0
        );

        // 2. Rollback path: if GPU write fails after CPU peer was written to 200, CPU peer + mode roll back.
        let inner = MockUwccTransport::chassis_0x1a_default();
        inner.set_reg(uwcc_ec_reg::FAN_CTRL_CAPS, 0x00);
        inner.set_reg(uwcc_ec_reg::CPU_FAN_DUTY_WRITE, 0x33);
        inner.set_reg(uwcc_ec_reg::GPU_FAN_DUTY_WRITE, 0x44);
        inner.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x00);
        inner.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x80);
        inner.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
        let fail_transport = Arc::new(FailOnRegTransport::new(
            inner,
            uwcc_ec_reg::GPU_FAN_DUTY_WRITE,
        ));
        let fail_backend = UwccBackend::new(Arc::clone(&fail_transport) as _, None, None);
        assert!(fail_backend.set_fan_speed_percent(1, 20).is_err());

        assert_eq!(
            fail_transport
                .inner
                .get_reg(uwcc_ec_reg::CPU_FAN_DUTY_WRITE),
            Some(0x33)
        );
        assert_eq!(
            fail_transport.inner.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
            Some(0x00)
        );
        assert_eq!(
            fail_transport
                .inner
                .get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
            Some(0x80)
        );
        assert_eq!(
            fail_transport.inner.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL),
            Some(0x00)
        );
    }

    #[test]
    fn set_perf_profile_0x1a_clears_ramfan_boost_targets_and_rolls_back_on_error() {
        // Profile 1 (Silent / Office) and Profile 2 (Balanced / Gaming) clear 0x07C6 BIT(2) + 0x0751 BIT(6),
        // reset manual_fan_targets, explicit_fan_boost, and RamFan cached state.
        for profile in [1, 2] {
            let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
            transport.set_reg(
                uwcc_ec_reg::FAN_CTRL_CAPS,
                uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
            );
            transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0xC0);
            transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x80);
            transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x80);
            transport.set_reg(uwcc_ec_reg::AP_OEM_6, 0x00);

            let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
            backend.set_fan_speed_percent(0, 60).unwrap();
            backend.set_fan_boost(true).unwrap();
            assert!(backend.ramfan().is_custom_active());
            assert!(backend.ramfan().is_fan_boost_enabled());

            transport.clear_journal();
            backend.set_perf_profile(profile).unwrap();

            assert_eq!(
                transport.get_reg(uwcc_ec_reg::AP_OEM_6).unwrap()
                    & uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
                0,
                "profile {profile} must clear 0x07C6 BIT(2)"
            );
            assert_eq!(
                transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
                    & uwcc_ec_reg::FAN_MODE_BOOST_BIT,
                0,
                "profile {profile} must clear 0x0751 BIT(6)"
            );
            assert_eq!(
                transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
                Some(0x80),
                "profile {profile} must clear CUME while preserving PL4D"
            );
            assert_eq!(transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL), Some(0x00));
            assert!(!backend.ramfan().is_custom_active());
            assert!(!backend.ramfan().is_fan_boost_enabled());
            assert!(!backend.explicit_fan_boost.load(Ordering::Acquire));
            assert_eq!(*backend.manual_fan_targets.lock().unwrap(), [None, None]);

            if profile == 2 {
                // Verify UFME (0x0751) was cleared before CUME (0x0727).
                let journal = transport.journal();
                let pos_fan = journal
                    .iter()
                    .position(|w| matches!(w, UwccTransportWrite::EcWrite { addr, .. } if *addr == uwcc_ec_reg::FAN_MANUAL_MODE))
                    .unwrap();
                let pos_cume = journal
                    .iter()
                    .position(|w| matches!(w, UwccTransportWrite::EcWrite { addr, .. } if *addr == uwcc_ec_reg::CUSTOM_MODE_ENABLE))
                    .unwrap();
                assert!(pos_fan < pos_cume, "profile 2 must clear UFME before CUME");
            }
        }

        // Rollback on error for profile 2 (fail when writing CUSTOM_MODE_CTRL after AP_OEM_6, FAN_MANUAL_MODE, CUSTOM_MODE_ENABLE).
        let inner = MockUwccTransport::chassis_0x1a_default();
        inner.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        inner.set_reg(uwcc_ec_reg::AP_OEM_6, 0x44); // BIT(6) + BIT(2)
        inner.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x88);
        inner.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0xC0);
        inner.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0xC0); // UFME | BOOST
        let fail_transport = Arc::new(FailOnRegTransport::new(
            inner,
            uwcc_ec_reg::CUSTOM_MODE_CTRL,
        ));
        let backend = UwccBackend::new(Arc::clone(&fail_transport) as _, None, None);
        assert!(backend.set_perf_profile(2).is_err());

        // All previously mutated registers must be restored in reverse order.
        assert_eq!(
            fail_transport.inner.get_reg(uwcc_ec_reg::AP_OEM_6),
            Some(0x44)
        );
        assert_eq!(
            fail_transport
                .inner
                .get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
            Some(0xC0)
        );
        assert_eq!(
            fail_transport.inner.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
            Some(0xC0)
        );
        assert_eq!(
            fail_transport.inner.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL),
            Some(0x88)
        );

        // Rollback on error for profile 3 (fail on FAN_MANUAL_MODE after AP_OEM, CUSTOM_MODE_CTRL, CUSTOM_MODE_ENABLE).
        let inner3 = MockUwccTransport::chassis_0x1a_default();
        inner3.set_reg(uwcc_ec_reg::AP_OEM, 0x00);
        inner3.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x08);
        inner3.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x80);
        inner3.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x10);
        let fail_transport3 = Arc::new(FailOnRegTransport::new(
            inner3,
            uwcc_ec_reg::FAN_MANUAL_MODE,
        ));
        let backend3 = UwccBackend::new(Arc::clone(&fail_transport3) as _, None, None);
        assert!(backend3.set_perf_profile(3).is_err());

        assert_eq!(
            fail_transport3.inner.get_reg(uwcc_ec_reg::AP_OEM),
            Some(0x00)
        );
        assert_eq!(
            fail_transport3.inner.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL),
            Some(0x08)
        );
        assert_eq!(
            fail_transport3
                .inner
                .get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
            Some(0x80)
        );
        assert_eq!(
            fail_transport3.inner.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
            Some(0x10)
        );
    }

    #[test]
    fn apply_ramfan_curve_clears_manual_fan_targets() {
        let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        transport.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0xC0);
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x80);
        transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x80);
        transport.set_reg(uwcc_ec_reg::AP_OEM_6, 0x00);

        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
        backend.set_fan_speed_percent(0, 50).unwrap();
        assert_eq!(
            *backend.manual_fan_targets.lock().unwrap(),
            [Some(50), None]
        );

        let curve = RamFanCurve::balanced_default();
        backend.apply_ramfan_curve(&curve).unwrap();
        assert_eq!(*backend.manual_fan_targets.lock().unwrap(), [None, None]);
    }

    #[test]
    fn apply_ramfan_curve_boost_bit_and_error_sync() {
        let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        transport.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0xC0);
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x80);
        transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x80);
        transport.set_reg(uwcc_ec_reg::AP_OEM_6, 0x00);

        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

        // (a) Both targets must request full speed for implicit boost.
        // Applying a RamFan curve clears this implicit boost.
        backend.set_fan_speed_percent(0, 100).unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
                & uwcc_ec_reg::FAN_MODE_BOOST_BIT,
            0
        );
        backend.set_fan_speed_percent(1, 100).unwrap();
        assert_ne!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
                & uwcc_ec_reg::FAN_MODE_BOOST_BIT,
            0
        );
        let curve = RamFanCurve::balanced_default();
        backend.apply_ramfan_curve(&curve).unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
                & uwcc_ec_reg::FAN_MODE_BOOST_BIT,
            0
        );

        // (b) Explicit fan boost is preserved across apply_ramfan_curve and across pre-write
        //     validation errors (which never touch hardware boost).
        backend.set_fan_boost(true).unwrap();
        assert!(backend.explicit_fan_boost.load(Ordering::Acquire));
        backend.apply_ramfan_curve(&curve).unwrap();
        assert_ne!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
                & uwcc_ec_reg::FAN_MODE_BOOST_BIT,
            0
        );
        let mut invalid_curve = curve.clone();
        invalid_curve.cpu[0].temp_c = 100;
        invalid_curve.cpu[1].temp_c = 50;
        assert!(backend.apply_ramfan_curve(&invalid_curve).is_err());
        assert!(backend.explicit_fan_boost.load(Ordering::Acquire));
        assert!(backend.ramfan.is_fan_boost_enabled());

        // (c) Mid-write EC failure triggers restore_firmware_auto and clears explicit_fan_boost.
        let fail_transport = Arc::new(FailOnRegTransport::new(
            MockUwccTransport::chassis_0x1a_default(),
            ramfan::reg::CPU_DUTY_BASE + 1,
        ));
        fail_transport.inner.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        fail_transport
            .inner
            .set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x80);
        fail_transport.inner.set_reg(uwcc_ec_reg::AP_OEM_6, 0x00);
        let fail_backend = UwccBackend::new(Arc::clone(&fail_transport) as _, None, None);
        fail_backend.set_fan_boost(true).unwrap();
        assert!(fail_backend.explicit_fan_boost.load(Ordering::Acquire));
        assert!(fail_backend.apply_ramfan_curve(&curve).is_err());
        assert!(!fail_backend.explicit_fan_boost.load(Ordering::Acquire));
        assert!(!fail_backend.ramfan.is_fan_boost_enabled());
    }

    struct ConcurrentLeaseRefreshTransport {
        inner: MockUwccTransport,
        backend: std::sync::Mutex<Option<std::sync::Weak<UwccBackend>>>,
        inject_refresh_gen: std::sync::atomic::AtomicU64,
        claim_calls: std::sync::atomic::AtomicUsize,
    }

    impl ConcurrentLeaseRefreshTransport {
        fn new(inner: MockUwccTransport) -> Self {
            Self {
                inner,
                backend: std::sync::Mutex::new(None),
                inject_refresh_gen: std::sync::atomic::AtomicU64::new(0),
                claim_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl UwccTransport for ConcurrentLeaseRefreshTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }

        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.inner.get_info()
        }

        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.inner.ec_read(addr)
        }

        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            if addr == uwcc_ec_reg::TCC_OFFSET_C {
                let next_gen = self.inject_refresh_gen.swap(0, AtomicOrdering::SeqCst);
                if next_gen != 0 {
                    // Simulate another thread concurrently acquiring a fresh dead-man lease
                    // generation between our first ec_write and acquiring self.deadman_lease.
                    if let Some(backend) = self
                        .backend
                        .lock()
                        .unwrap()
                        .as_ref()
                        .and_then(std::sync::Weak::upgrade)
                    {
                        let mut lease = backend.deadman_lease.lock().unwrap();
                        lease.claimed = true;
                        lease.owner_generation = next_gen;
                        lease.next_seq = 1;
                        lease.last_proof_cycle_seq = 0;
                        backend.deadman_claimed.store(true, Ordering::Release);
                    }
                    return Err(PlatformError::Io {
                        context: "ec_write",
                        source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
                    });
                }
            }
            self.inner.ec_write(addr, val)
        }

        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }

        fn set_gpu_power(&self, op: u32, watts: u32) -> Result<(), PlatformError> {
            self.inner.set_gpu_power(op, watts)
        }

        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }

        fn heartbeat(&self, req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
            if (req.flags & UWCC_HB_CLAIM) != 0 {
                self.claim_calls.fetch_add(1, AtomicOrdering::SeqCst);
                return Err(PlatformError::Io {
                    context: "heartbeat_claim",
                    source: std::io::Error::other("EBUSY"),
                });
            }
            self.inner.heartbeat(req)
        }

        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }

        fn mux_get(&self) -> Result<UwccMuxState, PlatformError> {
            self.inner.mux_get()
        }

        fn mux_set(&self, mode: u32) -> Result<(), PlatformError> {
            self.inner.mux_set(mode)
        }
    }

    #[test]
    fn write_tcc_reg_compat_reuses_concurrently_refreshed_deadman_lease() {
        let transport = Arc::new(ConcurrentLeaseRefreshTransport::new(
            MockUwccTransport::chassis_0x1a_default(),
        ));
        let backend = Arc::new(UwccBackend::new(Arc::clone(&transport) as _, None, None));
        *transport.backend.lock().unwrap() = Some(Arc::downgrade(&backend));

        // Case 1: Caller observes gen=1 before first ec_write; a concurrent thread refreshes the
        // lease to gen=2 before caller acquires deadman_lease.
        {
            let mut lease = backend.deadman_lease.lock().unwrap();
            lease.claimed = true;
            lease.owner_generation = 1;
            backend.deadman_claimed.store(true, Ordering::Release);
        }
        transport
            .inject_refresh_gen
            .store(2, AtomicOrdering::SeqCst);

        backend.write_tcc_reg_compat(10).unwrap();
        assert_eq!(
            transport.claim_calls.load(AtomicOrdering::SeqCst),
            0,
            "write_tcc_reg_compat must not re-call claim_fan_owner(0) when another thread already refreshed the lease"
        );
        assert!(
            backend.deadman_claimed.load(Ordering::Acquire),
            "deadman_claimed must remain true after reusing refreshed generation"
        );
        assert_eq!(backend.current_deadman_gen(), Some(2));
        assert_eq!(transport.inner.get_reg(uwcc_ec_reg::TCC_OFFSET_C), Some(10));

        // Case 2: Caller observes unclaimed lease (prev_gen = None); a concurrent thread claims
        // gen=3 before caller acquires deadman_lease.
        backend.invalidate_deadman_lease();
        transport
            .inject_refresh_gen
            .store(3, AtomicOrdering::SeqCst);

        backend.write_tcc_reg_compat(12).unwrap();
        assert_eq!(transport.claim_calls.load(AtomicOrdering::SeqCst), 0);
        assert!(backend.deadman_claimed.load(Ordering::Acquire));
        assert_eq!(backend.current_deadman_gen(), Some(3));
        assert_eq!(transport.inner.get_reg(uwcc_ec_reg::TCC_OFFSET_C), Some(12));
    }

    #[test]
    fn heartbeat_deadman_seq_overflow_returns_unavailable_and_zero_gen_is_noop() {
        let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

        // Case 1: claimed lease with owner_generation == 0 is treated as unclaimed (consistent
        // with heartbeat_deadman_with_proof) and returns Ok(()) without sending a heartbeat.
        {
            let mut lease = backend.deadman_lease.lock().unwrap();
            lease.claimed = true;
            lease.owner_generation = 0;
            lease.next_seq = 1;
            backend.deadman_claimed.store(true, Ordering::Release);
        }
        assert!(backend.heartbeat_deadman().is_ok());
        assert_eq!(backend.deadman_lease.lock().unwrap().next_seq, 1);

        // Case 2: claimed lease at u64::MAX drops the lease and returns Err(PlatformError::Unavailable).
        {
            let mut lease = backend.deadman_lease.lock().unwrap();
            lease.claimed = true;
            lease.owner_generation = 7;
            lease.next_seq = u64::MAX;
            backend.deadman_claimed.store(true, Ordering::Release);
        }
        let err = backend
            .heartbeat_deadman()
            .expect_err("u64::MAX sequence must return Unavailable");
        assert!(
            matches!(err, PlatformError::Unavailable),
            "expected PlatformError::Unavailable, got {err:?}"
        );
        assert!(
            !backend.deadman_claimed.load(Ordering::Acquire),
            "deadman_claimed must be cleared on sequence exhaustion"
        );
        assert!(
            !backend.deadman_lease.lock().unwrap().claimed,
            "lease.claimed must be cleared on sequence exhaustion"
        );
        assert_eq!(backend.current_deadman_gen(), None);
    }

    #[test]
    fn set_lid_logo_ec_commit_failure_rolls_back_rgb_brightness_and_oem5() {
        struct FailOnWriteRegTransport {
            inner: MockUwccTransport,
            fail_write_reg: u16,
        }
        impl UwccTransport for FailOnWriteRegTransport {
            fn is_available(&self) -> bool {
                self.inner.is_available()
            }
            fn get_info(&self) -> Result<UwccInfo, PlatformError> {
                self.inner.get_info()
            }
            fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
                self.inner.smrw(req)
            }
            fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
                self.inner.pwup(enable, level)
            }
            fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
                self.inner.ec_read(addr)
            }
            fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
                if addr == self.fail_write_reg {
                    return Err(PlatformError::Io {
                        context: "injected LOGO_COMMIT write failure",
                        source: std::io::Error::other("injected ec write failure"),
                    });
                }
                self.inner.ec_write(addr, val)
            }
            fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
                self.inner.poll_event()
            }
        }

        let inner = MockUwccTransport::chassis_0x1a_default();
        // Seed initial lid logo EC state: present + 50% (0x41), color (10, 20, 30), OEM5 bit cleared.
        inner.set_reg(uwcc_ec_reg::LOGO_BRIGHTNESS, 0x41);
        inner.set_reg(uwcc_ec_reg::LOGO_R, 10);
        inner.set_reg(uwcc_ec_reg::LOGO_G, 20);
        inner.set_reg(uwcc_ec_reg::LOGO_B, 30);
        inner.set_reg(uwcc_ec_reg::LOGO_COMMIT, 0x00);
        inner.set_reg(uwcc_ec_reg::OEM_BYTE5, 0x00);

        let transport = Arc::new(FailOnWriteRegTransport {
            inner,
            fail_write_reg: uwcc_ec_reg::LOGO_COMMIT,
        });
        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
        let before = backend.read_lid_logo_ec().expect("read initial lid logo");

        // 1. Enable path fails on LOGO_COMMIT: RGB, brightness, and OEM5 must all roll back.
        let err = backend
            .set_lid_logo_ec(true, 255, 0, 128, 255)
            .expect_err("LOGO_COMMIT failure must return Err");
        assert!(matches!(err, PlatformError::Io { .. }));
        assert_eq!(backend.read_lid_logo_ec().unwrap(), before);
        assert_eq!(
            transport.inner.get_reg(uwcc_ec_reg::LOGO_BRIGHTNESS),
            Some(0x41)
        );
        assert_eq!(transport.inner.get_reg(uwcc_ec_reg::LOGO_R), Some(10));
        assert_eq!(transport.inner.get_reg(uwcc_ec_reg::LOGO_G), Some(20));
        assert_eq!(transport.inner.get_reg(uwcc_ec_reg::LOGO_B), Some(30));
        assert_eq!(
            transport.inner.get_reg(uwcc_ec_reg::OEM_BYTE5).unwrap()
                & uwcc_ec_reg::OEM_BYTE5_LOGO_BIT,
            0
        );

        // 2. Disable path fails on LOGO_COMMIT: brightness and OEM5 must roll back.
        transport
            .inner
            .set_reg(uwcc_ec_reg::OEM_BYTE5, uwcc_ec_reg::OEM_BYTE5_LOGO_BIT);
        let err2 = backend
            .set_lid_logo_ec(false, 0, 0, 0, 0)
            .expect_err("disable LOGO_COMMIT failure must return Err");
        assert!(matches!(err2, PlatformError::Io { .. }));
        assert_eq!(backend.read_lid_logo_ec().unwrap(), before);
        assert_eq!(
            transport.inner.get_reg(uwcc_ec_reg::LOGO_BRIGHTNESS),
            Some(0x41)
        );
        assert_eq!(
            transport.inner.get_reg(uwcc_ec_reg::OEM_BYTE5).unwrap()
                & uwcc_ec_reg::OEM_BYTE5_LOGO_BIT,
            uwcc_ec_reg::OEM_BYTE5_LOGO_BIT
        );
    }

    #[test]
    fn ramfan_0x1a_unlocks_zero_min_fan_speed_while_legacy_keeps_20() {
        let ramfan_transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        ramfan_transport.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        let ramfan_backend = UwccBackend::new(Arc::clone(&ramfan_transport) as _, None, None);
        assert_eq!(ramfan_backend.capabilities().device.fans_min_speed, 0);
        assert!(ramfan_backend.capabilities().device.fans_off_available);

        // 0% and 10% fan speed writes on 0x1A + RamFan 1.5 encode SAFE-HW-003 compliant curves.
        ramfan_backend.set_fan_speed_percent(0, 0).unwrap();
        assert_eq!(
            ramfan_transport.get_reg(crate::uwcc::ramfan::reg::CPU_UP_BASE),
            Some(79)
        );
        assert_eq!(
            ramfan_transport.get_reg(crate::uwcc::ramfan::reg::CPU_UP_BASE + 1),
            Some(80)
        );
        assert_eq!(
            ramfan_transport.get_reg(crate::uwcc::ramfan::reg::CPU_DUTY_BASE),
            Some(0)
        );
        assert_eq!(
            ramfan_transport.get_reg(crate::uwcc::ramfan::reg::CPU_DUTY_BASE + 1),
            Some(60)
        );
        ramfan_backend.set_fan_speed_percent(0, 10).unwrap();
        assert_eq!(
            ramfan_transport.get_reg(crate::uwcc::ramfan::reg::CPU_DUTY_BASE),
            Some(0)
        );
        assert_eq!(
            ramfan_transport.get_reg(crate::uwcc::ramfan::reg::CPU_DUTY_BASE + 1),
            Some(20)
        );

        let legacy_transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        legacy_transport.set_reg(uwcc_ec_reg::FAN_CTRL_CAPS, 0x00);
        let legacy_backend = UwccBackend::new(legacy_transport as _, None, None);
        assert_eq!(legacy_backend.capabilities().device.fans_min_speed, 20);
        assert!(legacy_backend.capabilities().device.fans_off_available);

        // Non-0x1A chassis with 0x078E BIT(6) set must still keep legacy 20% floor.
        let non_0x1a_info = UwccInfo {
            api_version: UWCC_API_VERSION,
            project_id: 0x12,
            flags: UWCC_FLAG_HAS_EC | UWCC_FLAG_HAS_DEADMAN_TOKEN,
            ..UwccInfo::default()
        };
        let non_0x1a_transport = Arc::new(MockUwccTransport::new());
        non_0x1a_transport.set_info(non_0x1a_info);
        non_0x1a_transport.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        let non_0x1a_backend = UwccBackend::new(non_0x1a_transport as _, None, None);
        assert_eq!(non_0x1a_backend.capabilities().device.fans_min_speed, 20);

        // ThermalCycleProof must reject cycle_seq == u64::MAX and owner_generation == u64::MAX.
        assert!(crate::platform::ThermalCycleProof::issue_verified(
            crate::platform::ThermalCycleEvidence {
                owner_generation: 1,
                cycle_seq: u64::MAX,
                sample_age_ms: 0,
                max_sample_age_ms: 3000,
                policy: crate::platform::ThermalPolicyVerdict::Normal,
                actuator_readback_verified: true,
                sensor_fresh: true,
            }
        )
        .is_none());
        assert!(crate::platform::ThermalCycleProof::issue_verified(
            crate::platform::ThermalCycleEvidence {
                owner_generation: u64::MAX,
                cycle_seq: 1,
                sample_age_ms: 0,
                max_sample_age_ms: 3000,
                policy: crate::platform::ThermalPolicyVerdict::Normal,
                actuator_readback_verified: true,
                sensor_fresh: true,
            }
        )
        .is_none());
    }

    #[test]
    fn decodes_power_adapter_watts_voltage_bios_project_id_and_reactive_kbd_bit() {
        let cases = [
            (0x00, Some(330)),
            (0x08, Some(230)),
            (0x10, Some(180)),
            (0x18, Some(150)),
            (0x20, Some(120)),
            (0x28, Some(90)),
            (0x30, Some(65)),
            (0x38, Some(40)),
            (0x40, Some(280)),
            (0x48, Some(210)),
            (0x50, Some(250)),
            (0x58, Some(420)),
            (0x60, Some(240)),
            (0x68, None),
        ];
        for (raw, expected) in cases {
            assert_eq!(decode_dc_adapter_watts(raw), expected);
            assert_eq!(decode_dc_adapter_watts(raw | 0x87), expected);
        }

        assert_eq!(decode_adapter_voltage_mv(0xC8), Some(20_000));
        assert_eq!(decode_adapter_voltage_mv(0xBE), Some(19_000));
        assert_eq!(decode_adapter_voltage_mv(0), None);

        assert_eq!(decode_bios_project_id(0x06, 0, 0), 0x07); // IDY
        assert_eq!(decode_bios_project_id(0x0B, 0, 0), 0x0C); // IDZ
        assert_eq!(decode_bios_project_id(0x19, 0, 0), 0x1A); // IDF
        assert_eq!(decode_bios_project_id(28, 0, 0), 0x1E);
        assert_eq!(decode_bios_project_id(29, 0, 0), 0x1F);
        assert_eq!(decode_bios_project_id(30, 0, 0), 0x1D);
        assert_eq!(decode_bios_project_id(40, 0, 0), 0x29);
        assert_eq!(decode_bios_project_id(50, 0, 0), 0);
        assert_eq!(decode_bios_project_id(64, 0, 0), 0x2A);
        assert_eq!(decode_bios_project_id(73, 0, 0), 0x33);
        assert_eq!(decode_bios_project_id(0, 0x5A, 0x01), 0x1B);
        assert_eq!(decode_bios_project_id(0, 0x5A, 0x00), 0x0B);

        let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        transport.set_reg(uwcc_ec_reg::ADAPTER_STATUS_TYPE, 0x5A); // 420W (0x58) + Turbo BIT(1)
        transport.set_reg(uwcc_ec_reg::ADAPTER_VOLTAGE_DECI_V, 200);
        transport.set_reg(uwcc_ec_reg::PD_PORT_STATUS, 0x05); // DC BIT(0) + Type-C BIT(2)
        transport.set_reg(uwcc_ec_reg::PD_PORT1_WATTS, 100);
        transport.set_reg(uwcc_ec_reg::PD_PORT2_WATTS, 140);
        transport.set_reg(uwcc_ec_reg::PD_HIGH_POWER_EPR, 0x01);
        transport.set_reg(uwcc_ec_reg::AP_OEM, 0x01);

        let backend = UwccBackend::new(transport.clone() as _, None, None);
        let info = PlatformBackend::read_power_adapter_info(&backend).expect("adapter telemetry");
        assert_eq!(
            backend.dynamic_boost_range_w(),
            Some(backend.read_dynamic_boost_limits())
        );
        assert_eq!(
            info,
            PowerAdapterInfo {
                dc_connected: true,
                usb_pd_connected: true,
                dc_watts: Some(420),
                usb_pd_watts: Some(140),
                voltage_mv: Some(20_000),
                epr_active: true,
                turbo_supported: true,
            }
        );

        backend
            .set_keyboard_reactive_forwarding(true)
            .expect("enable reactive bit");
        assert_eq!(transport.get_reg(uwcc_ec_reg::AP_OEM), Some(0x09));
        backend
            .set_keyboard_reactive_forwarding(false)
            .expect("disable reactive bit");
        assert_eq!(transport.get_reg(uwcc_ec_reg::AP_OEM), Some(0x01));
    }

    #[test]
    fn decodes_4s_battery_cell_voltages_and_rejects_sum_mismatch() {
        let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        let set_le = |addr: u16, val: u16| {
            let [lo, hi] = val.to_le_bytes();
            transport.set_reg(addr, lo);
            transport.set_reg(addr + 1, hi);
        };
        transport.set_reg(uwcc_ec_reg::BAT_CELL_TOPOLOGY, 0xC0); // 4S
        set_le(uwcc_ec_reg::BAT_PACK_VOLTAGE_LO, 16_631);
        set_le(uwcc_ec_reg::BAT_CELL1_MV_LO, 4_156);
        set_le(uwcc_ec_reg::BAT_CELL2_MV_LO, 4_160);
        set_le(uwcc_ec_reg::BAT_CELL3_MV_LO, 4_158);
        set_le(uwcc_ec_reg::BAT_CELL4_MV_LO, 4_157);
        set_le(uwcc_ec_reg::BAT_CYCLE_COUNT_LO, 42);
        set_le(uwcc_ec_reg::BAT_TEMP_DECI_K_LO, 3_025); // 29.4 C

        let backend = UwccBackend::new(transport.clone() as _, None, None);
        let info = PlatformBackend::read_battery_ec_info(&backend).expect("battery ec telemetry");
        assert_eq!(info.cell_voltages_mv, vec![4_156, 4_160, 4_158, 4_157]);
        assert_eq!(info.pack_voltage_mv, Some(16_631));
        assert_eq!(info.cycle_count, Some(42));
        assert_eq!(info.temp_deci_k, Some(3_025));

        // Corrupt pack voltage -> sum mismatch rejects per-cell readings, and out-of-range cycles/temp are dropped.
        set_le(uwcc_ec_reg::BAT_PACK_VOLTAGE_LO, 12_000);
        set_le(uwcc_ec_reg::BAT_CYCLE_COUNT_LO, 0);
        set_le(uwcc_ec_reg::BAT_TEMP_DECI_K_LO, 1_500);
        let mismatched = PlatformBackend::read_battery_ec_info(&backend).expect("mismatch read");
        assert!(mismatched.cell_voltages_mv.is_empty());
        assert_eq!(mismatched.pack_voltage_mv, Some(12_000));
        assert_eq!(mismatched.cycle_count, None);
        assert_eq!(mismatched.temp_deci_k, None);
    }

    #[test]
    fn rc033_power_adapter_and_bios_project_id_reject_0xff_sentinels() {
        assert_eq!(decode_adapter_voltage_mv(u8::MAX), None);
        assert_eq!(decode_bios_project_id(u8::MAX, 0x02, 0x00), 3);

        let transport = Arc::new(MockUwccTransport::new());
        transport.set_reg(uwcc_ec_reg::ADAPTER_STATUS_TYPE, u8::MAX);
        transport.set_reg(uwcc_ec_reg::ADAPTER_VOLTAGE_DECI_V, u8::MAX);
        transport.set_reg(uwcc_ec_reg::PD_PORT_STATUS, u8::MAX);
        transport.set_reg(uwcc_ec_reg::POWER_SOURCE_STATUS, u8::MAX);
        transport.set_reg(uwcc_ec_reg::PD_PORT1_WATTS, 100);
        transport.set_reg(uwcc_ec_reg::PD_PORT2_WATTS, u8::MAX);
        transport.set_reg(uwcc_ec_reg::PD_HIGH_POWER_EPR, u8::MAX);

        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
        let info = backend
            .read_power_adapter_info()
            .expect("read adapter info");
        assert!(!info.dc_connected);
        assert!(!info.usb_pd_connected);
        assert_eq!(info.dc_watts, None);
        assert_eq!(info.usb_pd_watts, None);
        assert_eq!(info.voltage_mv, None);
        assert!(!info.epr_active);
        assert!(!info.turbo_supported);

        // Valid USB-C PD on port 1 with unmapped 0xFF on port 2 must report 100 W, not 255 W.
        transport.set_reg(uwcc_ec_reg::PD_PORT_STATUS, 0x02);
        let info_pd = backend.read_power_adapter_info().expect("read pd info");
        assert!(info_pd.usb_pd_connected);
        assert_eq!(info_pd.usb_pd_watts, Some(100));
        assert!(!info_pd.epr_active);

        // RC-037: Upper-nibble USB-C PD bits (0x10/0x20/0x30) must NOT fall back to 0x0490
        // and falsely report DC barrel connected; 0xFF fallback on 0x074C must return 0.
        assert_eq!(decode_bios_project_id(0x00, u8::MAX, 0x00), 0);
        assert_eq!(decode_bios_project_id(u8::MAX, u8::MAX, 0x01), 0);
        assert_eq!(decode_bios_project_id(0x00, 0x12, u8::MAX), 3);
        transport.set_reg(uwcc_ec_reg::POWER_SOURCE_STATUS, 0x01);
        transport.set_reg(uwcc_ec_reg::ADAPTER_STATUS_TYPE, 0x20);
        transport.set_reg(uwcc_ec_reg::PD_PORT_STATUS, 0x10);
        let info_upper_pd = backend
            .read_power_adapter_info()
            .expect("read upper-nibble pd info");
        assert!(info_upper_pd.usb_pd_connected);
        assert!(!info_upper_pd.dc_connected);
        assert_eq!(info_upper_pd.dc_watts, None);
    }

    #[test]
    fn rc036_reset_ramfan_to_rom_table_enforces_gates_and_clears_manual_targets() {
        // 1. Fail-closed when dead-man switch (fan_control) is unavailable.
        let t_no_dm = Arc::new(MockUwccTransport::new());
        let mut no_dm_info = t_no_dm.get_info().expect("mock info");
        no_dm_info.flags = uapi::UWCC_FLAG_HAS_EC | uapi::UWCC_FLAG_HAS_WMI_EVENTS;
        t_no_dm.set_info(no_dm_info);
        t_no_dm.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        let b_no_dm = UwccBackend::new(Arc::clone(&t_no_dm) as _, None, None);
        assert!(matches!(
            b_no_dm.reset_ramfan_to_rom_table(2),
            Err(PlatformError::Unsupported(_))
        ));

        // 2. Fail-closed when EC does not advertise RamFan 1.5 (0x078E BIT(6) == 0).
        let t_no_rf = Arc::new(MockUwccTransport::new());
        t_no_rf.set_reg(uwcc_ec_reg::FAN_CTRL_CAPS, 0x00);
        let b_no_rf = UwccBackend::new(Arc::clone(&t_no_rf) as _, None, None);
        assert!(matches!(
            b_no_rf.reset_ramfan_to_rom_table(2),
            Err(PlatformError::Unsupported(_))
        ));

        // 3. Invalid profile_id must reject BEFORE claiming dead-man lease; valid reset clears
        //    cached manual_fan_targets.
        let t_ok = Arc::new(MockUwccTransport::new());
        t_ok.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        let b_ok = UwccBackend::new(Arc::clone(&t_ok) as _, None, None);
        assert!(matches!(
            b_ok.reset_ramfan_to_rom_table(0),
            Err(PlatformError::InvalidArgument(_))
        ));
        assert!(
            !b_ok
                .deadman_lease
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .claimed,
            "invalid profile_id must not spuriously claim dead-man lease"
        );
        *b_ok
            .manual_fan_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = [Some(60), Some(70)];
        // MockUwccTransport keeps written bytes unless overwritten, so inject a quick ack hook
        // by verifying disarm + target clearing even on timeout (Unavailable).
        let _ = b_ok.reset_ramfan_to_rom_table(2);
        assert_eq!(
            *b_ok
                .manual_fan_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            [None, None],
            "reset_ramfan_to_rom_table must clear stale manual_fan_targets after disarming 0x07C6"
        );
    }

    #[test]
    fn rc040_rc041_uwcc_rejects_0xff_bus_fault_sentinels_on_caps_logo_and_fan_readback() {
        let t = Arc::new(MockUwccTransport::new());
        t.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, u8::MAX);
        t.set_reg(uwcc_ec_reg::FAN_CTRL_CAPS, u8::MAX);
        t.set_reg(uwcc_ec_reg::LOGO_BRIGHTNESS, u8::MAX);
        t.set_reg(uwcc_ec_reg::CPU_FAN_DUTY_READ, u8::MAX);
        t.set_reg(uwcc_ec_reg::GPU_FAN_DUTY_READ, 100);
        let b = UwccBackend::new(Arc::clone(&t) as _, None, None);

        assert!(
            !b.pl4_doubled,
            "0xFF on 0x0727 must not latch pl4_doubled = true"
        );
        assert!(
            !b.ramfan_supported,
            "0xFF on 0x078E must not latch ramfan_supported = true"
        );
        assert!(
            !b.has_lid_logo_ec(),
            "0xFF on 0x07AB must not report lid logo hardware present"
        );
        assert!(matches!(
            b.read_lid_logo_ec(),
            Err(PlatformError::Unavailable)
        ));
        assert!(matches!(
            b.set_lid_logo_ec(true, 255, 255, 255, 255),
            Err(PlatformError::Unavailable)
        ));
        assert!(matches!(
            b.read_fan_speed_percent(0),
            Err(PlatformError::Unavailable)
        ));
        assert_eq!(b.read_fan_speed_percent(1).unwrap(), 50);

        // RC-044: remaining EC readers must fail closed on 0xFF sentinels.
        t.set_reg(uwcc_ec_reg::PL1_WATTS, u8::MAX);
        t.set_reg(uwcc_ec_reg::LC_STATUS, u8::MAX);
        t.set_reg(uwcc_ec_reg::FN_LOCK, u8::MAX);
        t.set_reg(uwcc_ec_reg::WIN_LOCK, u8::MAX);
        t.set_reg(uwcc_ec_reg::USB_SLEEP_CHARGING, u8::MAX);
        assert!(matches!(b.read_tdp(0), Err(PlatformError::Unavailable)));
        assert!(matches!(
            b.read_pmsc_mode(),
            Err(PlatformError::Unavailable)
        ));
        assert!(matches!(
            b.read_pwup_level(),
            Err(PlatformError::Unavailable)
        ));
        assert!(matches!(b.read_fn_lock(), Err(PlatformError::Unavailable)));
        assert!(matches!(b.read_win_lock(), Err(PlatformError::Unavailable)));
        assert!(matches!(
            b.set_win_lock(true),
            Err(PlatformError::Unavailable)
        ));
        assert!(matches!(
            b.read_usb_sleep_charging(),
            Err(PlatformError::Unavailable)
        ));
        // Lid logo RGB channel 0xFF must fail closed even when 0x07AB presence bit is valid.
        t.set_reg(uwcc_ec_reg::LOGO_BRIGHTNESS, 0x81);
        t.set_reg(uwcc_ec_reg::LOGO_R, u8::MAX);
        t.set_reg(uwcc_ec_reg::LOGO_G, 25);
        t.set_reg(uwcc_ec_reg::LOGO_B, 25);
        assert!(matches!(
            b.read_lid_logo_ec(),
            Err(PlatformError::Unavailable)
        ));
        // CTGP/DB 0x0743 == 0xFF must NOT treat override as active; fall through to live telemetry.
        t.set_reg(uwcc_ec_reg::CTGP_DB_CTRL, u8::MAX);
        t.set_reg(uwcc_ec_reg::CTGP_WATTS, 0);
        t.set_reg(uwcc_ec_reg::CTGP_LIVE_OFFSET, 15);
        assert_eq!(b.read_ctgp_watts().unwrap(), b.smrw_limits.base_tgp_w + 15);
        t.set_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS, 0);
        t.set_reg(uwcc_ec_reg::DB_LIVE_WATTS, 20);
        assert_eq!(b.read_dynamic_boost_watts().unwrap(), 20);

        // RC-047: non-vacuous WIN_LOCK_TRIGGER == 0xFF (WIN_LOCK valid 0x00) and
        // FAN_MANUAL_MODE == 0xFF (CUSTOM_MODE_ENABLE valid 0x00).
        t.set_reg(uwcc_ec_reg::WIN_LOCK, 0x00);
        t.set_reg(uwcc_ec_reg::WIN_LOCK_TRIGGER, u8::MAX);
        t.clear_journal();
        assert!(matches!(
            b.set_win_lock(true),
            Err(PlatformError::Unavailable)
        ));
        assert!(
            t.journal().is_empty(),
            "0xFF on WIN_LOCK_TRIGGER must abort without writing"
        );
        t.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x00);
        t.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, u8::MAX);
        assert!(matches!(
            b.read_pmsc_mode(),
            Err(PlatformError::Unavailable)
        ));

        // RC-046: inline EC RMWs must fail closed on 0xFF without writing corrupted bytes.
        t.clear_journal();
        assert!(matches!(
            b.set_fan_boost(false),
            Err(PlatformError::Unavailable)
        ));
        assert!(
            t.journal().is_empty(),
            "set_fan_boost(false) on 0xFF must NOT write 0xBF"
        );
        t.set_reg(uwcc_ec_reg::CHARGE_CTRL, 80);
        t.set_reg(uwcc_ec_reg::CHARGE_LIMIT_DOWN, u8::MAX);
        assert!(matches!(
            b.read_charge_thresholds(),
            Err(PlatformError::Unavailable)
        ));
        t.clear_journal();
        assert!(matches!(
            b.set_charge_thresholds(70, 80),
            Err(PlatformError::Unavailable)
        ));
        assert!(t.journal().is_empty());
        t.set_reg(uwcc_ec_reg::CTGP_WATTS, 10);
        t.set_reg(uwcc_ec_reg::CTGP_DB_CTRL, u8::MAX);
        t.clear_journal();
        assert!(matches!(
            b.set_ctgp(b.smrw_limits.base_tgp_w + 15),
            Err(PlatformError::Unavailable)
        ));
        assert!(t.journal().is_empty());

        // DB_TPP_TARGET (0x0745) legitimately holds 0xFF when Dynamic Boost is active;
        // disabling Dynamic Boost (watts = 0) must still succeed when other regs are valid.
        t.set_reg(uwcc_ec_reg::DB_TPP_TARGET, u8::MAX);
        t.set_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS, 15);
        t.set_reg(uwcc_ec_reg::CTGP_DB_CTRL, 0x03);
        b.set_dynamic_boost(0)
            .expect("DB_TPP_TARGET == 0xFF is valid active state and must not fail");
        assert_eq!(t.get_reg(uwcc_ec_reg::DB_TPP_TARGET), Some(0x00));
        assert_eq!(t.get_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS), Some(0));

        // 0x1A set_perf_profile must fail closed on 0xFF AP_OEM_6 without writing.
        let t1a = Arc::new(MockUwccTransport::chassis_0x1a_default());
        t1a.set_reg(uwcc_ec_reg::AP_OEM_6, u8::MAX);
        let b1a = UwccBackend::new(Arc::clone(&t1a) as _, None, None);
        t1a.clear_journal();
        assert!(matches!(
            b1a.set_perf_profile(2),
            Err(PlatformError::Unavailable)
        ));
        assert!(t1a.journal().is_empty());
    }
}
