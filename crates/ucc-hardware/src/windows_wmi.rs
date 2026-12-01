// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows driverless ACPI WMI (`root\WMI` `AcpiTest_MULong` over `wmiacpi.sys`) EC backend (`M15.2`, `ADR-06`).
//!
//! Provides a portable trait boundary ([`WmiEcTransport`]), machine-readable EV/WHQL driver
//! boundary metadata ([`WINDOWS_WMI_CAPABILITY_MATRIX`]), portable `AcpiTest_MULong` wire
//! encoding ([`AcpiWmiCommand`]), and [`WindowsWmiEcBackend`] implementing [`PlatformBackend`]
//! so Windows builds can manage performance modes, fans, temperatures, TDP, cTGP/Dynamic Boost,
//! charge thresholds, and hardware switches without requiring a custom signed KMDF driver.

use crate::detection::{DeviceCapabilities, DeviceVendor};
use crate::platform::{PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError};
use crate::uwcc::ramfan::{
    encode_fan_table, flags as ramfan_flags, reg as ramfan_reg, EncodedRamFanTable, RamFanCurve,
    RamFanPoint, RAMFAN_MAX_TEMP_C, RAMFAN_POINTS,
};
use crate::uwcc::uwcc_ec_reg;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// WMI namespace hosting Windows built-in `wmiacpi.sys` ACPI WMI classes.
pub const WMI_NAMESPACE: &str = r"root\WMI";

/// Uniwill ACPI WMI class exposed over `wmiacpi.sys`.
pub const WMI_CLASS_ACPI_TEST: &str = "AcpiTest_MULong";

/// Uniwill ACPI WMI method name for 64-bit packed EC register reads/writes.
pub const WMI_METHOD_GET_SET_ULONG: &str = "GetSetULong";

/// WMI method ID for `AcpiTest_MULong::GetSetULong` EC register read/write transactions.
pub const WMI_METHOD_ID_EC_RW: u32 = 0x04;

/// Bit 24 in the 64-bit `GetSetULong` argument selects an EC read (`1`) vs. EC write (`0`).
pub const WMI_EC_READ_FLAG: u64 = 1u64 << 24;

/// Minimum allowed battery charge threshold percentage (`20..=100`).
pub const MIN_CHARGE_THRESHOLD_PERCENT: u8 = 20;

/// Maximum allowed battery charge threshold percentage (`20..=100`).
pub const MAX_CHARGE_THRESHOLD_PERCENT: u8 = 100;

/// Uniwill EC register addresses accessible over `AcpiTest_MULong::GetSetULong` (canonical shared map).
pub use crate::uniwill_ec::reg as ec_reg;

/// Windows driver signing / deployment requirement for each Uniwill WMI feature (`ADR-06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriverRequirement {
    /// Works driverless via Windows built-in `wmiacpi.sys` (`root\WMI` `AcpiTest_MULong`).
    DriverlessWmiAcpi,
    /// Requires a custom EV/WHQL-signed KMDF kernel driver (e.g. `UWACPIDriver.sys`).
    SignedOemKmdfEvWhql,
}

/// Uniwill hardware features classified across the driverless `wmiacpi.sys` vs. EV/WHQL boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WmiFeature {
    FanControl,
    FanBoost,
    TempSensors,
    PerfProfile,
    TdpPl1Pl2Pl4,
    CtgpDynamicBoost,
    ChargeThresholds,
    FnLock,
    WebcamSwitch,
    LightbarPower,
    OemMethodPwup,
    OemMethodSmrw,
    RawEcArbitraryIo,
}

/// Machine-readable capability matrix entry pairing a [`WmiFeature`] with its driver boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WmiFeatureSupport {
    pub feature: WmiFeature,
    pub requirement: DriverRequirement,
    pub transport_path: &'static str,
    pub notes: &'static str,
}

/// Exhaustive Windows capability matrix documenting the driverless `wmiacpi.sys` vs. EV/WHQL
/// `UWACPIDriver.sys` boundary (`ADR-06`, `M15.2`).
pub const WINDOWS_WMI_CAPABILITY_MATRIX: &[WmiFeatureSupport] = &[
    WmiFeatureSupport {
        feature: WmiFeature::FanControl,
        requirement: DriverRequirement::DriverlessWmiAcpi,
        transport_path: r"root\WMI:AcpiTest_MULong::GetSetULong (wmiacpi.sys)",
        notes: "EC registers 0x0751, 0x1804, 0x1809",
    },
    WmiFeatureSupport {
        feature: WmiFeature::FanBoost,
        requirement: DriverRequirement::DriverlessWmiAcpi,
        transport_path: r"root\WMI:AcpiTest_MULong::GetSetULong (wmiacpi.sys)",
        notes: "EC register 0x0751 BIT(6)",
    },
    WmiFeatureSupport {
        feature: WmiFeature::TempSensors,
        requirement: DriverRequirement::DriverlessWmiAcpi,
        transport_path: r"root\WMI:AcpiTest_MULong::GetSetULong (wmiacpi.sys)",
        notes: "EC registers 0x043E (CPU), 0x044F (GPU)",
    },
    WmiFeatureSupport {
        feature: WmiFeature::PerfProfile,
        requirement: DriverRequirement::DriverlessWmiAcpi,
        transport_path: r"root\WMI:AcpiTest_MULong::GetSetULong (wmiacpi.sys)",
        notes: "EC register 0x0752",
    },
    WmiFeatureSupport {
        feature: WmiFeature::TdpPl1Pl2Pl4,
        requirement: DriverRequirement::DriverlessWmiAcpi,
        transport_path: r"root\WMI:AcpiTest_MULong::GetSetULong (wmiacpi.sys)",
        notes: "EC registers 0x0783..=0x0785",
    },
    WmiFeatureSupport {
        feature: WmiFeature::CtgpDynamicBoost,
        requirement: DriverRequirement::DriverlessWmiAcpi,
        transport_path: r"root\WMI:AcpiTest_MULong::GetSetULong (wmiacpi.sys)",
        notes: "EC registers 0x0744 (cTGP), 0x0746 (Dynamic Boost)",
    },
    WmiFeatureSupport {
        feature: WmiFeature::ChargeThresholds,
        requirement: DriverRequirement::DriverlessWmiAcpi,
        transport_path: r"root\WMI:AcpiTest_MULong::GetSetULong (wmiacpi.sys)",
        notes: "EC registers 0x07D0 (start), 0x07B9 (end)",
    },
    WmiFeatureSupport {
        feature: WmiFeature::FnLock,
        requirement: DriverRequirement::DriverlessWmiAcpi,
        transport_path: r"root\WMI:AcpiTest_MULong::GetSetULong (wmiacpi.sys)",
        notes: "EC register 0x074E",
    },
    WmiFeatureSupport {
        feature: WmiFeature::WebcamSwitch,
        requirement: DriverRequirement::DriverlessWmiAcpi,
        transport_path: r"root\WMI:AcpiTest_MULong::GetSetULong (wmiacpi.sys)",
        notes: "EC register 0x0761",
    },
    WmiFeatureSupport {
        feature: WmiFeature::LightbarPower,
        requirement: DriverRequirement::DriverlessWmiAcpi,
        transport_path: r"root\WMI:AcpiTest_MULong::GetSetULong (wmiacpi.sys)",
        notes: "EC register 0x0748",
    },
    WmiFeatureSupport {
        feature: WmiFeature::OemMethodPwup,
        requirement: DriverRequirement::SignedOemKmdfEvWhql,
        transport_path: "UWACPIDriver.sys (EV/WHQL KMDF)",
        notes: "OEM ACPI PWUP liquid-cooler power boost requires signed KMDF driver",
    },
    WmiFeatureSupport {
        feature: WmiFeature::OemMethodSmrw,
        requirement: DriverRequirement::SignedOemKmdfEvWhql,
        transport_path: "UWACPIDriver.sys (EV/WHQL KMDF)",
        notes: "OEM ACPI SMRW factory limits table requires signed KMDF driver",
    },
    WmiFeatureSupport {
        feature: WmiFeature::RawEcArbitraryIo,
        requirement: DriverRequirement::SignedOemKmdfEvWhql,
        transport_path: "UWACPIDriver.sys (EV/WHQL KMDF)",
        notes: "Direct arbitrary EC port I/O requires signed KMDF kernel driver",
    },
];

/// Returns the Windows driver signing requirement for a [`WmiFeature`].
pub const fn feature_requirement(feature: WmiFeature) -> DriverRequirement {
    match feature {
        WmiFeature::FanControl
        | WmiFeature::FanBoost
        | WmiFeature::TempSensors
        | WmiFeature::PerfProfile
        | WmiFeature::TdpPl1Pl2Pl4
        | WmiFeature::CtgpDynamicBoost
        | WmiFeature::ChargeThresholds
        | WmiFeature::FnLock
        | WmiFeature::WebcamSwitch
        | WmiFeature::LightbarPower => DriverRequirement::DriverlessWmiAcpi,
        WmiFeature::OemMethodPwup | WmiFeature::OemMethodSmrw | WmiFeature::RawEcArbitraryIo => {
            DriverRequirement::SignedOemKmdfEvWhql
        }
    }
}

/// Looks up the full [`WmiFeatureSupport`] metadata record for `feature`.
pub fn feature_support(feature: WmiFeature) -> Option<&'static WmiFeatureSupport> {
    WINDOWS_WMI_CAPABILITY_MATRIX
        .iter()
        .find(|entry| entry.feature == feature)
}

/// Encodes a 16-bit Uniwill EC register address into the 64-bit `AcpiTest_MULong::GetSetULong`
/// read argument (`bits 0..15 = addr`, `bit 24 = 1`).
pub const fn encode_ec_read_arg(addr: u16) -> u64 {
    (addr as u64) | WMI_EC_READ_FLAG
}

/// Encodes a 16-bit Uniwill EC register address and byte value into the 64-bit
/// `AcpiTest_MULong::GetSetULong` write argument (`bits 0..15 = addr`, `bits 16..23 = val`,
/// `bit 24 = 0`).
pub const fn encode_ec_write_arg(addr: u16, val: u8) -> u64 {
    (addr as u64) | ((val as u64) << 16)
}

/// Extracts the EC register byte from the raw 64-bit `AcpiTest_MULong::GetSetULong` return value.
pub const fn decode_ec_read_byte(raw: u64) -> u8 {
    (raw & 0xFF) as u8
}

/// Portable command representation for `root\WMI` `AcpiTest_MULong::GetSetULong` transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiWmiCommand {
    ReadEcByte { addr: u16 },
    WriteEcByte { addr: u16, val: u8 },
}

impl AcpiWmiCommand {
    /// Returns the WMI method ID associated with this command (`GetSetULong`).
    pub const fn method_id(self) -> u32 {
        WMI_METHOD_ID_EC_RW
    }

    /// Encodes the command into the 64-bit packed `GetSetULong` `Data` argument.
    pub const fn encode_arg(self) -> u64 {
        match self {
            Self::ReadEcByte { addr } => encode_ec_read_arg(addr),
            Self::WriteEcByte { addr, val } => encode_ec_write_arg(addr, val),
        }
    }

    /// Decodes a 64-bit packed `GetSetULong` `Data` argument back into an [`AcpiWmiCommand`].
    pub const fn decode_arg(arg: u64) -> Self {
        let addr = (arg & 0xFFFF) as u16;
        if (arg & WMI_EC_READ_FLAG) != 0 {
            Self::ReadEcByte { addr }
        } else {
            let val = ((arg >> 16) & 0xFF) as u8;
            Self::WriteEcByte { addr, val }
        }
    }
}

/// Recorded ACPI WMI EC operation for deterministic testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WmiEcOp {
    ReadByte(u16),
    WriteByte { addr: u16, val: u8 },
    CallMethod { method_id: u32, arg: u64 },
}

/// Abstract ACPI WMI transport targeting Windows `root\WMI` `AcpiTest_MULong` (`M15.2`).
pub trait WmiEcTransport: Send + Sync {
    fn is_available(&self) -> bool;
    fn read_ec_byte(&self, addr: u16) -> Result<u8, PlatformError>;
    fn write_ec_byte(&self, addr: u16, val: u8) -> Result<(), PlatformError>;
    fn call_wmi_method(&self, method_id: u32, arg: u64) -> Result<u64, PlatformError>;
}

/// Thread-safe in-memory mock ACPI WMI EC register bank for cross-platform testing.
#[derive(Debug, Default)]
pub struct MockWmiEcTransport {
    available: Mutex<bool>,
    regs: Mutex<BTreeMap<u16, u8>>,
    ops: Mutex<Vec<WmiEcOp>>,
    fail_write_reg: Mutex<Option<u16>>,
}

impl MockWmiEcTransport {
    pub fn new(available: bool) -> Self {
        Self {
            available: Mutex::new(available),
            regs: Mutex::new(BTreeMap::new()),
            ops: Mutex::new(Vec::new()),
            fail_write_reg: Mutex::new(None),
        }
    }

    pub fn set_reg(&self, addr: u16, val: u8) {
        self.regs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr, val);
    }

    pub fn get_reg(&self, addr: u16) -> Option<u8> {
        self.regs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&addr)
            .copied()
    }

    pub fn set_available(&self, avail: bool) {
        *self.available.lock().unwrap_or_else(|e| e.into_inner()) = avail;
    }

    /// Injects a write failure whenever `write_ec_byte` targets `addr`.
    pub fn set_fail_write_reg(&self, addr: Option<u16>) {
        *self
            .fail_write_reg
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = addr;
    }

    /// Executes a mutating callback with the register map locked (useful for poison recovery tests).
    pub fn update_regs<F: FnOnce(&mut BTreeMap<u16, u8>)>(&self, f: F) {
        let mut guard = self.regs.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard);
    }

    pub fn ops(&self) -> Vec<WmiEcOp> {
        self.ops.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn clear_ops(&self) {
        self.ops.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

impl WmiEcTransport for MockWmiEcTransport {
    fn is_available(&self) -> bool {
        *self.available.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read_ec_byte(&self, addr: u16) -> Result<u8, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(WmiEcOp::ReadByte(addr));
        Ok(self
            .regs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&addr)
            .copied()
            .unwrap_or(0))
    }

    fn write_ec_byte(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        if *self
            .fail_write_reg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            == Some(addr)
        {
            return Err(PlatformError::Unavailable);
        }
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(WmiEcOp::WriteByte { addr, val });
        self.regs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr, val);
        Ok(())
    }

    fn call_wmi_method(&self, method_id: u32, arg: u64) -> Result<u64, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(WmiEcOp::CallMethod { method_id, arg });
        Ok(0)
    }
}

/// Static platform TDP and fan capability descriptor loaded from JSON platform profiles (`ADR-06`).
#[derive(Debug, Clone)]
pub struct WmiPlatformLimits {
    pub tdp_limits: [(i32, i32); 3],
    pub perf_profiles_available: usize,
    pub fans_min_speed: i32,
    pub fans_off_available: bool,
}

impl Default for WmiPlatformLimits {
    fn default() -> Self {
        Self {
            tdp_limits: [(15, 90), (20, 120), (25, 140)],
            perf_profiles_available: 3,
            fans_min_speed: 20,
            fans_off_available: true,
        }
    }
}

const PROJECT_ID_UNSET: u16 = u16::MAX;
const CHASSIS_PROJECT_0X1A_BYTE: u8 = 0x1A;

/// Snapshot of Uniwill `0x1A` Custom mode registers mutated during a critical section, used for
/// deterministic reverse-order rollback on error.
#[derive(Debug, Default, Clone, Copy)]
struct CustomMode0x1aSnapshot {
    prev_ap_oem: Option<u8>,
    prev_ctrl: Option<u8>,
    prev_cume: Option<u8>,
    prev_0706: Option<u8>,
    prev_fan_mode: Option<u8>,
}

/// [`PlatformBackend`] driven over [`WmiEcTransport`] (Windows driverless `wmiacpi.sys` path).
pub struct WindowsWmiEcBackend {
    transport: Arc<dyn WmiEcTransport>,
    limits: WmiPlatformLimits,
    caps: PlatformCapabilities,
    /// Serializes EC read-modify-write and multi-register read/write/rollback critical sections.
    ec_lock: Mutex<()>,
    /// Cached tri-state for EC `0x0727` `BIT(7)` (PL4D): `0` = unset, `1` = false, `2` = true.
    pl4_doubled: AtomicU8,
    /// Lazily cached EC `0x0740` project ID (`u16::MAX` = unset), populated under `ec_lock`.
    project_id_cache: AtomicU16,
    /// Lazily cached EC `0x078E BIT(6)` RamFan 1.5 capability (`0` = unset, `1` = false, `2` = true).
    ramfan_supported_cache: AtomicU8,
    /// Tracked manual fan targets `[cpu, gpu]` for Uniwill `0x1A` combined RamFan/boost control.
    manual_fan_targets: Mutex<[Option<u8>; 2]>,
    /// Tracks explicit `set_fan_boost(true)` state on Uniwill `0x1A`.
    explicit_fan_boost: AtomicBool,
}

impl WindowsWmiEcBackend {
    pub fn new(transport: Arc<dyn WmiEcTransport>, limits: WmiPlatformLimits) -> Self {
        let caps = PlatformCapabilities {
            backend: PlatformBackendKind::WindowsWmi,
            device: DeviceCapabilities {
                vendor: DeviceVendor::Uniwill,
                number_of_fans: 2,
                fans_min_speed: limits.fans_min_speed,
                fans_off_available: limits.fans_off_available,
                fan_control: true,
                tdp_control: true,
                webcam_switch: true,
                charging_thresholds: true,
                ctgp_supported: true,
                ..Default::default()
            },
            tdp_channels: 3,
            perf_profiles_available: limits.perf_profiles_available,
        };
        Self {
            transport,
            limits,
            caps,
            ec_lock: Mutex::new(()),
            pl4_doubled: AtomicU8::new(0),
            project_id_cache: AtomicU16::new(PROJECT_ID_UNSET),
            ramfan_supported_cache: AtomicU8::new(0),
            manual_fan_targets: Mutex::new([None, None]),
            explicit_fan_boost: AtomicBool::new(false),
        }
    }

    fn lock_ec(&self) -> MutexGuard<'_, ()> {
        self.ec_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fan_duty_reg(fan_idx: usize) -> Result<u16, PlatformError> {
        match fan_idx {
            0 => Ok(ec_reg::CPU_FAN_DUTY),
            1 => Ok(ec_reg::GPU_FAN_DUTY),
            _ => Err(PlatformError::InvalidArgument("Invalid fan index")),
        }
    }

    fn fan_duty_read_reg_0x1a(fan_idx: usize) -> Result<u16, PlatformError> {
        match fan_idx {
            0 => Ok(uwcc_ec_reg::CPU_FAN_DUTY_READ),
            1 => Ok(uwcc_ec_reg::GPU_FAN_DUTY_READ),
            _ => Err(PlatformError::InvalidArgument("Invalid fan index")),
        }
    }

    fn tdp_reg(idx: usize) -> Result<u16, PlatformError> {
        crate::uniwill_ec::tdp_reg(idx)
    }

    fn rmw_ec_bits_locked(
        &self,
        _guard: &MutexGuard<'_, ()>,
        addr: u16,
        set_mask: u8,
        clear_mask: u8,
    ) -> Result<u8, PlatformError> {
        crate::uniwill_ec::rmw_ec_byte(
            |a| self.transport.read_ec_byte(a),
            |a, v| self.transport.write_ec_byte(a, v),
            addr,
            set_mask,
            clear_mask,
        )
    }

    #[allow(dead_code)]
    fn rmw_ec_bits(&self, addr: u16, set_mask: u8, clear_mask: u8) -> Result<u8, PlatformError> {
        let guard = self.lock_ec();
        self.rmw_ec_bits_locked(&guard, addr, set_mask, clear_mask)
    }

    fn project_id_locked(&self, _guard: &MutexGuard<'_, ()>) -> Result<u8, PlatformError> {
        let cached = self.project_id_cache.load(Ordering::Acquire);
        if cached != PROJECT_ID_UNSET {
            return Ok(cached as u8);
        }
        let val = self.transport.read_ec_byte(uwcc_ec_reg::PROJECT_ID)?;
        self.project_id_cache
            .store(u16::from(val), Ordering::Release);
        Ok(val)
    }

    fn is_chassis_0x1a_locked(&self, guard: &MutexGuard<'_, ()>) -> Result<bool, PlatformError> {
        Ok(self.project_id_locked(guard)? == CHASSIS_PROJECT_0X1A_BYTE)
    }

    fn is_chassis_0x1a(&self) -> Result<bool, PlatformError> {
        let cached = self.project_id_cache.load(Ordering::Acquire);
        if cached != PROJECT_ID_UNSET {
            return Ok((cached as u8) == CHASSIS_PROJECT_0X1A_BYTE);
        }
        let guard = self.lock_ec();
        self.is_chassis_0x1a_locked(&guard)
    }

    fn is_ramfan_supported_locked(
        &self,
        _guard: &MutexGuard<'_, ()>,
    ) -> Result<bool, PlatformError> {
        match self.ramfan_supported_cache.load(Ordering::Acquire) {
            1 => Ok(false),
            2 => Ok(true),
            _ => {
                let raw = self.transport.read_ec_byte(uwcc_ec_reg::FAN_CTRL_CAPS)?;
                let supported = (raw & uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT) != 0;
                self.ramfan_supported_cache
                    .store(if supported { 2 } else { 1 }, Ordering::Release);
                Ok(supported)
            }
        }
    }

    fn is_pl4_doubled(&self) -> Result<bool, PlatformError> {
        match self.pl4_doubled.load(Ordering::Acquire) {
            1 => Ok(false),
            2 => Ok(true),
            _ => {
                let raw = self.transport.read_ec_byte(ec_reg::CUSTOM_MODE_ENABLE)?;
                let doubled = (raw & ec_reg::CUSTOM_MODE_PL4D_BIT) != 0;
                self.pl4_doubled
                    .store(if doubled { 2 } else { 1 }, Ordering::Release);
                Ok(doubled)
            }
        }
    }

    fn rollback_custom_mode_0x1a_locked(
        &self,
        _guard: &MutexGuard<'_, ()>,
        snapshot: &CustomMode0x1aSnapshot,
        clear_boost_on_restore: bool,
    ) {
        if let Some(prev) = snapshot.prev_fan_mode {
            let restored = if clear_boost_on_restore {
                prev & !ec_reg::FAN_BOOST_BIT
            } else {
                prev
            };
            let _ = self
                .transport
                .write_ec_byte(ec_reg::FAN_MANUAL_MODE, restored);
        }
        if let Some(prev) = snapshot.prev_0706 {
            let _ = self
                .transport
                .write_ec_byte(uwcc_ec_reg::CUSTOM_MODE_0706, prev);
        }
        if let Some(prev) = snapshot.prev_cume {
            let _ = self
                .transport
                .write_ec_byte(ec_reg::CUSTOM_MODE_ENABLE, prev);
        }
        if let Some(prev) = snapshot.prev_ctrl {
            let _ = self
                .transport
                .write_ec_byte(uwcc_ec_reg::CUSTOM_MODE_CTRL, prev);
        }
        if let Some(prev) = snapshot.prev_ap_oem {
            let _ = self.transport.write_ec_byte(ec_reg::AP_OEM, prev);
        }
    }

    /// Enables Uniwill `0x1A` Custom mode (`0x0741 BIT(0)`, `0x0726 BIT(7)`, `0x0727 BIT(6)`
    /// preserving `BIT(7)` PL4D, `0x0706 = 0x41`, and optionally `0x0751` UFME with TBME/HIGH
    /// cleared) under `ec_lock`, rolling back any partial mutations on error.
    fn enable_custom_mode_0x1a_locked(
        &self,
        guard: &MutexGuard<'_, ()>,
        latch_ufme: bool,
    ) -> Result<CustomMode0x1aSnapshot, PlatformError> {
        let mut snap = CustomMode0x1aSnapshot::default();
        let res = (|| -> Result<(), PlatformError> {
            let prev_ap_oem = self.transport.read_ec_byte(ec_reg::AP_OEM)?;
            let next_ap_oem = prev_ap_oem | ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT;
            if next_ap_oem != prev_ap_oem {
                self.transport.write_ec_byte(ec_reg::AP_OEM, next_ap_oem)?;
                snap.prev_ap_oem = Some(prev_ap_oem);
            }

            let prev_ctrl = self.transport.read_ec_byte(uwcc_ec_reg::CUSTOM_MODE_CTRL)?;
            let next_ctrl = prev_ctrl | uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT;
            if next_ctrl != prev_ctrl {
                self.transport
                    .write_ec_byte(uwcc_ec_reg::CUSTOM_MODE_CTRL, next_ctrl)?;
                snap.prev_ctrl = Some(prev_ctrl);
            }

            let prev_cume = self.transport.read_ec_byte(ec_reg::CUSTOM_MODE_ENABLE)?;
            let next_cume = prev_cume | ec_reg::CUSTOM_MODE_CUME_BIT;
            if next_cume != prev_cume {
                self.transport
                    .write_ec_byte(ec_reg::CUSTOM_MODE_ENABLE, next_cume)?;
                snap.prev_cume = Some(prev_cume);
            }

            let prev_0706 = self.transport.read_ec_byte(uwcc_ec_reg::CUSTOM_MODE_0706)?;
            if prev_0706 != uwcc_ec_reg::CUSTOM_MODE_0706_ACTIVE {
                self.transport.write_ec_byte(
                    uwcc_ec_reg::CUSTOM_MODE_0706,
                    uwcc_ec_reg::CUSTOM_MODE_0706_ACTIVE,
                )?;
                snap.prev_0706 = Some(prev_0706);
            }

            if latch_ufme {
                let prev_fan_mode = self.transport.read_ec_byte(ec_reg::FAN_MANUAL_MODE)?;
                let next_fan_mode = (prev_fan_mode | ec_reg::FAN_MANUAL_MODE_BIT)
                    & !(uwcc_ec_reg::FAN_MODE_TURBO_BIT | uwcc_ec_reg::FAN_MODE_HIGH_BIT);
                if next_fan_mode != prev_fan_mode {
                    self.transport
                        .write_ec_byte(ec_reg::FAN_MANUAL_MODE, next_fan_mode)?;
                    snap.prev_fan_mode = Some(prev_fan_mode);
                }
            }
            Ok(())
        })();

        if let Err(err) = res {
            self.rollback_custom_mode_0x1a_locked(guard, &snap, false);
            return Err(err);
        }
        Ok(snap)
    }

    fn disable_custom_mode_0x1a_locked(
        &self,
        guard: &MutexGuard<'_, ()>,
    ) -> Result<(), PlatformError> {
        self.rmw_ec_bits_locked(
            guard,
            ec_reg::CUSTOM_MODE_ENABLE,
            0,
            ec_reg::CUSTOM_MODE_CUME_BIT,
        )?;
        self.rmw_ec_bits_locked(
            guard,
            uwcc_ec_reg::CUSTOM_MODE_CTRL,
            0,
            uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
        )?;
        Ok(())
    }

    fn write_ramfan_table_locked(
        &self,
        _guard: &MutexGuard<'_, ()>,
        up_base: u16,
        down_base: u16,
        duty_base: u16,
        table: &EncodedRamFanTable,
    ) -> Result<(), PlatformError> {
        for i in 0..RAMFAN_POINTS {
            let offset = i as u16;
            self.transport
                .write_ec_byte(up_base + offset, table.up[i])?;
            // Slot [0] of DownT (0x0F10 / 0x0F40) is reserved and must never be overwritten.
            if i > 0 {
                self.transport
                    .write_ec_byte(down_base + offset, table.down[i])?;
            }
            self.transport
                .write_ec_byte(duty_base + offset, table.duty[i])?;
        }
        Ok(())
    }

    fn apply_ramfan_curve_locked(
        &self,
        guard: &MutexGuard<'_, ()>,
        curve: &RamFanCurve,
    ) -> Result<(), PlatformError> {
        curve.validate()?;
        let cpu_table = encode_fan_table(&curve.cpu);
        let gpu_table = encode_fan_table(&curve.gpu);

        let write_result = (|| -> Result<(), PlatformError> {
            // 1. Disarm RamFan 1.5 table latch (0x07C6 BIT(2)) while updating EC RAM.
            self.rmw_ec_bits_locked(
                guard,
                ramfan_reg::AP_OEM_6,
                0,
                ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL,
            )?;
            // 2. Enable independent CPU/GPU split tables (0x07C5 BIT(7)).
            self.rmw_ec_bits_locked(
                guard,
                ramfan_reg::UNIVERSAL_FAN_CTRL,
                ramfan_flags::SPLIT_TABLES,
                0,
            )?;
            // 3. Write CPU & GPU RamFan 1.5 tables (0x0F00..=0x0F5F, skipping DownT[0]).
            self.write_ramfan_table_locked(
                guard,
                ramfan_reg::CPU_UP_BASE,
                ramfan_reg::CPU_DOWN_BASE,
                ramfan_reg::CPU_DUTY_BASE,
                &cpu_table,
            )?;
            self.write_ramfan_table_locked(
                guard,
                ramfan_reg::GPU_UP_BASE,
                ramfan_reg::GPU_DOWN_BASE,
                ramfan_reg::GPU_DUTY_BASE,
                &gpu_table,
            )?;
            // 4. Verify both CPU and GPU tables are populated before latching.
            if self.transport.read_ec_byte(ramfan_reg::CPU_UP_BASE)? == 0
                && self.transport.read_ec_byte(ramfan_reg::CPU_UP_BASE + 1)? == 0
            {
                return Err(PlatformError::InvalidArgument(
                    "RamFan 1.5 verification failed: EC[0x0F00..=0x0F01] are zero",
                ));
            }
            if self.transport.read_ec_byte(ramfan_reg::GPU_UP_BASE)? == 0
                && self.transport.read_ec_byte(ramfan_reg::GPU_UP_BASE + 1)? == 0
            {
                return Err(PlatformError::InvalidArgument(
                    "RamFan 1.5 verification failed: EC[0x0F30..=0x0F31] are zero",
                ));
            }
            // 5. Latch custom table (0x07C6 BIT(2)) via masked RMW preserving BIT(6).
            self.rmw_ec_bits_locked(
                guard,
                ramfan_reg::AP_OEM_6,
                ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL,
                0,
            )?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = self.rmw_ec_bits_locked(
                guard,
                ramfan_reg::AP_OEM_6,
                0,
                ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL,
            );
            return Err(err);
        }
        Ok(())
    }

    fn decode_charge_end(raw: u8) -> u8 {
        let masked = raw & ec_reg::CHARGE_END_MASK;
        if masked == 0 {
            MAX_CHARGE_THRESHOLD_PERCENT
        } else {
            masked
        }
    }

    /// Checks whether `feature` is supported on the driverless `wmiacpi.sys` path.
    ///
    /// Returns [`PlatformError::Unsupported`] for features requiring a signed EV/WHQL KMDF driver.
    pub fn check_feature_support(&self, feature: WmiFeature) -> Result<(), PlatformError> {
        match feature_requirement(feature) {
            DriverRequirement::DriverlessWmiAcpi => Ok(()),
            DriverRequirement::SignedOemKmdfEvWhql => Err(PlatformError::Unsupported(
                "Feature requires a signed EV/WHQL KMDF OEM driver (UWACPIDriver.sys)",
            )),
        }
    }

    /// Reads battery charge `(start_percent, end_percent)` thresholds (`0x07D0`/`0x07B9`).
    pub fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
        let start = self
            .transport
            .read_ec_byte(ec_reg::CHARGE_START_THRESHOLD)?;
        let raw_end = self.transport.read_ec_byte(ec_reg::CHARGE_END_THRESHOLD)?;
        Ok((start, Self::decode_charge_end(raw_end)))
    }

    /// Writes battery charge `(start_percent, end_percent)` thresholds (`0x07D0`/`0x07B9`).
    ///
    /// Enforces `20..=100` bounds for both values and `start_percent < end_percent`, ordering
    /// writes so `start < end` holds transiently, masking `BIT(7)` on `0x07B9`, and rolling back
    /// the first write on failure.
    pub fn set_charge_thresholds(
        &self,
        start_percent: u8,
        end_percent: u8,
    ) -> Result<(), PlatformError> {
        if !(MIN_CHARGE_THRESHOLD_PERCENT..=MAX_CHARGE_THRESHOLD_PERCENT).contains(&start_percent) {
            return Err(PlatformError::InvalidArgument(
                "Charge start threshold must be 20..=100",
            ));
        }
        if !(MIN_CHARGE_THRESHOLD_PERCENT..=MAX_CHARGE_THRESHOLD_PERCENT).contains(&end_percent) {
            return Err(PlatformError::InvalidArgument(
                "Charge end threshold must be 20..=100",
            ));
        }
        if start_percent >= end_percent {
            return Err(PlatformError::InvalidArgument(
                "Charge start threshold must be less than end threshold",
            ));
        }
        let _ec_guard = self.lock_ec();
        let prev_end_raw = self
            .transport
            .read_ec_byte(ec_reg::CHARGE_END_THRESHOLD)
            .ok();
        let prev_end_masked = prev_end_raw.map(|raw| raw & ec_reg::CHARGE_END_MASK);
        let current_end =
            prev_end_raw.map_or(MAX_CHARGE_THRESHOLD_PERCENT, Self::decode_charge_end);
        let end_masked = end_percent & ec_reg::CHARGE_END_MASK;
        let need_write_end = prev_end_masked != Some(end_masked);
        if start_percent >= current_end {
            let wrote_end = if need_write_end {
                self.transport
                    .write_ec_byte(ec_reg::CHARGE_END_THRESHOLD, end_masked)?;
                true
            } else {
                false
            };
            if let Err(err) = self
                .transport
                .write_ec_byte(ec_reg::CHARGE_START_THRESHOLD, start_percent)
            {
                if wrote_end {
                    if let Some(prev) = prev_end_masked {
                        let _ = self
                            .transport
                            .write_ec_byte(ec_reg::CHARGE_END_THRESHOLD, prev);
                    }
                }
                return Err(err);
            }
        } else {
            let prev_start = self
                .transport
                .read_ec_byte(ec_reg::CHARGE_START_THRESHOLD)
                .ok();
            let wrote_start = if prev_start != Some(start_percent) {
                self.transport
                    .write_ec_byte(ec_reg::CHARGE_START_THRESHOLD, start_percent)?;
                true
            } else {
                false
            };
            if need_write_end {
                if let Err(err) = self
                    .transport
                    .write_ec_byte(ec_reg::CHARGE_END_THRESHOLD, end_masked)
                {
                    if wrote_start {
                        if let Some(prev) = prev_start {
                            let _ = self
                                .transport
                                .write_ec_byte(ec_reg::CHARGE_START_THRESHOLD, prev);
                        }
                    }
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    /// Reads the Fn-Lock hardware switch state (`0x074E BIT(4)`).
    pub fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        Ok((self.transport.read_ec_byte(ec_reg::FN_LOCK)? & ec_reg::FN_LOCK_BIT) != 0)
    }

    /// Sets the Fn-Lock hardware switch state (`0x074E BIT(4)`), preserving other bits.
    pub fn set_fn_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        let guard = self.lock_ec();
        if enabled {
            self.rmw_ec_bits_locked(&guard, ec_reg::FN_LOCK, ec_reg::FN_LOCK_BIT, 0)?;
        } else {
            self.rmw_ec_bits_locked(&guard, ec_reg::FN_LOCK, 0, ec_reg::FN_LOCK_BIT)?;
        }
        Ok(())
    }

    /// Reads the firmware webcam hardware switch state (`0x0761`).
    pub fn read_webcam_switch(&self) -> Result<bool, PlatformError> {
        Ok(self.transport.read_ec_byte(ec_reg::WEBCAM_SWITCH)? != 0)
    }

    /// Sets the firmware webcam hardware switch state (`0x0761`).
    pub fn set_webcam_switch(&self, enabled: bool) -> Result<(), PlatformError> {
        self.transport
            .write_ec_byte(ec_reg::WEBCAM_SWITCH, u8::from(enabled))
    }

    /// Reads the chassis lightbar power rail switch (`0x0748`, active-low `BIT(2)` `LIGHTBAR_S0_OFF`).
    pub fn read_lightbar_power(&self) -> Result<bool, PlatformError> {
        Ok(
            (self.transport.read_ec_byte(ec_reg::LIGHTBAR_POWER)? & ec_reg::LIGHTBAR_S0_OFF_BIT)
                == 0,
        )
    }

    /// Enables or disables the chassis lightbar power rail (`0x0748`), keeping `BIT(0)` set and
    /// toggling `BIT(2)` (`LIGHTBAR_S0_OFF`: `0` = on, `1` = off) while preserving other bits.
    pub fn set_lightbar_power(&self, enabled: bool) -> Result<(), PlatformError> {
        let guard = self.lock_ec();
        if enabled {
            self.rmw_ec_bits_locked(
                &guard,
                ec_reg::LIGHTBAR_POWER,
                ec_reg::LIGHTBAR_APP_EXISTS_BIT,
                ec_reg::LIGHTBAR_S0_OFF_BIT,
            )?;
        } else {
            self.rmw_ec_bits_locked(
                &guard,
                ec_reg::LIGHTBAR_POWER,
                ec_reg::LIGHTBAR_APP_EXISTS_BIT | ec_reg::LIGHTBAR_S0_OFF_BIT,
                0,
            )?;
        }
        Ok(())
    }

    /// Reads the EC Fan Boost mode state (`0x0751 BIT(6)`).
    pub fn read_fan_boost(&self) -> Result<bool, PlatformError> {
        Ok((self.transport.read_ec_byte(ec_reg::FAN_BOOST)? & ec_reg::FAN_BOOST_BIT) != 0)
    }

    /// Enables or disables EC Fan Boost mode (`0x0751 BIT(6)`), preserving other bits.
    pub fn set_fan_boost(&self, enabled: bool) -> Result<(), PlatformError> {
        let guard = self.lock_ec();
        if enabled {
            self.rmw_ec_bits_locked(&guard, ec_reg::FAN_BOOST, ec_reg::FAN_BOOST_BIT, 0)?;
        } else {
            self.rmw_ec_bits_locked(&guard, ec_reg::FAN_BOOST, 0, ec_reg::FAN_BOOST_BIT)?;
        }
        self.explicit_fan_boost.store(enabled, Ordering::Release);
        Ok(())
    }

    /// Reads the dGPU cTGP offset in watts (`0x0744`).
    pub fn read_ctgp_offset_watts(&self) -> Result<u8, PlatformError> {
        self.transport.read_ec_byte(ec_reg::CTGP_OFFSET_WATTS)
    }

    /// Writes the dGPU cTGP offset in watts (`0x0744`) and latches `0x0743` (`BIT(2)` only),
    /// rolling back `0x0744` on failure.
    pub fn set_ctgp_offset_watts(&self, watts: u8) -> Result<(), PlatformError> {
        let guard = self.lock_ec();
        let prev_offset = self.transport.read_ec_byte(ec_reg::CTGP_OFFSET_WATTS).ok();
        let wrote_offset = if prev_offset != Some(watts) {
            self.transport
                .write_ec_byte(ec_reg::CTGP_OFFSET_WATTS, watts)?;
            true
        } else {
            false
        };
        if let Err(err) = self.rmw_ec_bits_locked(
            &guard,
            ec_reg::CTGP_DB_CTRL,
            ec_reg::CTGP_DB_CTGP_ENABLE_BIT,
            0,
        ) {
            if wrote_offset {
                if let Some(prev) = prev_offset {
                    let _ = self
                        .transport
                        .write_ec_byte(ec_reg::CTGP_OFFSET_WATTS, prev);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    /// Reads the dGPU Dynamic Boost budget in watts (`0x0746`).
    pub fn read_dynamic_boost_watts(&self) -> Result<u8, PlatformError> {
        self.transport.read_ec_byte(ec_reg::DYNAMIC_BOOST_WATTS)
    }

    /// Writes the dGPU Dynamic Boost budget in watts (`0x0746`), updates `0x0745` (`DB_TPP_TARGET`),
    /// and latches `0x0743` (`BIT(0) | BIT(1)` when enabling, clearing `BIT(1)` when `0`),
    /// rolling back on error.
    pub fn set_dynamic_boost_watts(&self, watts: u8) -> Result<(), PlatformError> {
        let guard = self.lock_ec();
        let tpp_target: u8 = if watts > 0 { 0xFF } else { 0x00 };
        let prev_tpp = self.transport.read_ec_byte(ec_reg::DB_TPP_TARGET).ok();
        let prev_db = self
            .transport
            .read_ec_byte(ec_reg::DYNAMIC_BOOST_WATTS)
            .ok();

        let wrote_tpp = if prev_tpp != Some(tpp_target) {
            self.transport
                .write_ec_byte(ec_reg::DB_TPP_TARGET, tpp_target)?;
            true
        } else {
            false
        };
        let wrote_db = if prev_db != Some(watts) {
            if let Err(err) = self
                .transport
                .write_ec_byte(ec_reg::DYNAMIC_BOOST_WATTS, watts)
            {
                if wrote_tpp {
                    if let Some(prev) = prev_tpp {
                        let _ = self.transport.write_ec_byte(ec_reg::DB_TPP_TARGET, prev);
                    }
                }
                return Err(err);
            }
            true
        } else {
            false
        };
        let ctrl_res = if watts > 0 {
            self.rmw_ec_bits_locked(
                &guard,
                ec_reg::CTGP_DB_CTRL,
                ec_reg::CTGP_DB_GENERAL_ENABLE_BIT | ec_reg::CTGP_DB_DB_ENABLE_BIT,
                0,
            )
        } else {
            self.rmw_ec_bits_locked(
                &guard,
                ec_reg::CTGP_DB_CTRL,
                ec_reg::CTGP_DB_GENERAL_ENABLE_BIT,
                ec_reg::CTGP_DB_DB_ENABLE_BIT,
            )
        };
        if let Err(err) = ctrl_res {
            if wrote_db {
                if let Some(prev) = prev_db {
                    let _ = self
                        .transport
                        .write_ec_byte(ec_reg::DYNAMIC_BOOST_WATTS, prev);
                }
            }
            if wrote_tpp {
                if let Some(prev) = prev_tpp {
                    let _ = self.transport.write_ec_byte(ec_reg::DB_TPP_TARGET, prev);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    /// Explicit EV/WHQL boundary guard for the OEM ACPI `PWUP` method.
    ///
    /// Always returns [`PlatformError::Unsupported`] on the driverless `wmiacpi.sys` backend.
    pub fn invoke_oem_pwup(&self, _level: u8) -> Result<(), PlatformError> {
        self.check_feature_support(WmiFeature::OemMethodPwup)?;
        Err(PlatformError::Unsupported(
            "OEM ACPI method PWUP requires a signed EV/WHQL KMDF driver (UWACPIDriver.sys)",
        ))
    }

    /// Explicit EV/WHQL boundary guard for the OEM ACPI `SMRW` factory limits table method.
    ///
    /// Always returns [`PlatformError::Unsupported`] on the driverless `wmiacpi.sys` backend.
    pub fn read_oem_smrw_table(&self) -> Result<Vec<u8>, PlatformError> {
        self.check_feature_support(WmiFeature::OemMethodSmrw)?;
        Err(PlatformError::Unsupported(
            "OEM ACPI method SMRW requires a signed EV/WHQL KMDF driver (UWACPIDriver.sys)",
        ))
    }
}

impl PlatformBackend for WindowsWmiEcBackend {
    fn kind(&self) -> PlatformBackendKind {
        PlatformBackendKind::WindowsWmi
    }

    fn is_available(&self) -> bool {
        self.transport.is_available()
    }

    fn capabilities(&self) -> PlatformCapabilities {
        self.caps.clone()
    }

    fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
        let reg = match fan_idx {
            0 => ec_reg::CPU_TEMP_C,
            1 => ec_reg::GPU_TEMP_C,
            _ => return Err(PlatformError::InvalidArgument("Invalid fan index")),
        };
        let c = i32::from(self.transport.read_ec_byte(reg)?);
        if c == 0 || c > 150 {
            return Err(PlatformError::SensorUnavailable(fan_idx));
        }
        Ok(c)
    }

    fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
        let legacy_reg = Self::fan_duty_reg(fan_idx)?;
        let reg = if self.is_chassis_0x1a()? {
            Self::fan_duty_read_reg_0x1a(fan_idx)?
        } else {
            legacy_reg
        };
        let raw = self.transport.read_ec_byte(reg)?;
        Ok(((u16::from(raw) * 100) / 200).min(100) as u8)
    }

    fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
        if percent > 100 {
            return Err(PlatformError::InvalidArgument(
                "Fan percentage must be 0..=100",
            ));
        }
        let reg = Self::fan_duty_reg(fan_idx)?;
        let guard = self.lock_ec();
        if self.is_chassis_0x1a_locked(&guard)? {
            let mut targets_guard = self
                .manual_fan_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut next_targets = *targets_guard;
            next_targets[fan_idx] = Some(percent);
            // Fail-safe: default an unset peer fan to 100% so setting one fan never under-cools the other.
            let cpu_target = next_targets[0].unwrap_or(100);
            let gpu_target = next_targets[1].unwrap_or(100);
            let max_explicit_target = next_targets.into_iter().flatten().max().unwrap_or(percent);
            let explicit_boost = self.explicit_fan_boost.load(Ordering::Acquire);
            let ramfan_supported = self.is_ramfan_supported_locked(&guard)?;

            if ramfan_supported {
                let cpu_off = [RamFanPoint::new(RAMFAN_MAX_TEMP_C, 100)];
                let cpu_on = [RamFanPoint::new(1, 0), RamFanPoint::new(2, cpu_target)];
                let gpu_off = [RamFanPoint::new(RAMFAN_MAX_TEMP_C, 100)];
                let gpu_on = [RamFanPoint::new(1, 0), RamFanPoint::new(2, gpu_target)];
                let cpu_points: &[RamFanPoint] = if cpu_target == 0 { &cpu_off } else { &cpu_on };
                let gpu_points: &[RamFanPoint] = if gpu_target == 0 { &gpu_off } else { &gpu_on };
                let curve = RamFanCurve::from_points(cpu_points, gpu_points)?;

                let mut snap = self.enable_custom_mode_0x1a_locked(&guard, false)?;
                let fan_mode_res = (|| -> Result<(), PlatformError> {
                    let prev_fan_mode = self.transport.read_ec_byte(ec_reg::FAN_MANUAL_MODE)?;
                    let mut next_fan_mode = (prev_fan_mode | ec_reg::FAN_MANUAL_MODE_BIT)
                        & !(uwcc_ec_reg::FAN_MODE_TURBO_BIT | uwcc_ec_reg::FAN_MODE_HIGH_BIT);
                    if explicit_boost || max_explicit_target >= 98 {
                        next_fan_mode |= ec_reg::FAN_BOOST_BIT;
                    } else if max_explicit_target < 95 {
                        next_fan_mode &= !ec_reg::FAN_BOOST_BIT;
                    }
                    if next_fan_mode != prev_fan_mode {
                        self.transport
                            .write_ec_byte(ec_reg::FAN_MANUAL_MODE, next_fan_mode)?;
                        snap.prev_fan_mode = Some(prev_fan_mode);
                    }
                    Ok(())
                })();
                if let Err(err) = fan_mode_res {
                    self.rollback_custom_mode_0x1a_locked(&guard, &snap, false);
                    return Err(err);
                }

                if let Err(err) = self.apply_ramfan_curve_locked(&guard, &curve) {
                    self.rollback_custom_mode_0x1a_locked(&guard, &snap, false);
                    return Err(err);
                }

                *targets_guard = next_targets;
                return Ok(());
            }

            // 0x1A without RamFan 1.5: enable Custom mode, disarm 0x07C6 BIT(2), latch UFME + boost
            // hysteresis, and write duty to legacy 0x1804/0x1809 with full rollback on error.
            let mut snap = self.enable_custom_mode_0x1a_locked(&guard, false)?;
            let mut prev_oem6: Option<u8> = None;
            let legacy_0x1a_res = (|| -> Result<(), PlatformError> {
                let cur_oem6 = self.transport.read_ec_byte(uwcc_ec_reg::AP_OEM_6)?;
                let next_oem6 = cur_oem6 & !uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT;
                if next_oem6 != cur_oem6 {
                    self.transport
                        .write_ec_byte(uwcc_ec_reg::AP_OEM_6, next_oem6)?;
                    prev_oem6 = Some(cur_oem6);
                }

                let prev_fan_mode = self.transport.read_ec_byte(ec_reg::FAN_MANUAL_MODE)?;
                let mut next_fan_mode = (prev_fan_mode | ec_reg::FAN_MANUAL_MODE_BIT)
                    & !(uwcc_ec_reg::FAN_MODE_TURBO_BIT | uwcc_ec_reg::FAN_MODE_HIGH_BIT);
                if explicit_boost || max_explicit_target >= 98 {
                    next_fan_mode |= ec_reg::FAN_BOOST_BIT;
                } else if max_explicit_target < 95 {
                    next_fan_mode &= !ec_reg::FAN_BOOST_BIT;
                }
                if next_fan_mode != prev_fan_mode {
                    self.transport
                        .write_ec_byte(ec_reg::FAN_MANUAL_MODE, next_fan_mode)?;
                    snap.prev_fan_mode = Some(prev_fan_mode);
                }

                let cpu_duty = ((u16::from(cpu_target) * 200) / 100) as u8;
                let gpu_duty = ((u16::from(gpu_target) * 200) / 100) as u8;
                let prev_cpu_duty = self.transport.read_ec_byte(ec_reg::CPU_FAN_DUTY)?;
                self.transport
                    .write_ec_byte(ec_reg::CPU_FAN_DUTY, cpu_duty)?;
                if let Err(err) = self.transport.write_ec_byte(ec_reg::GPU_FAN_DUTY, gpu_duty) {
                    let _ = self
                        .transport
                        .write_ec_byte(ec_reg::CPU_FAN_DUTY, prev_cpu_duty);
                    return Err(err);
                }
                Ok(())
            })();

            if let Err(err) = legacy_0x1a_res {
                if let Some(v) = prev_oem6 {
                    let _ = self.transport.write_ec_byte(uwcc_ec_reg::AP_OEM_6, v);
                }
                self.rollback_custom_mode_0x1a_locked(&guard, &snap, false);
                return Err(err);
            }

            *targets_guard = next_targets;
            return Ok(());
        }

        let ec_duty = ((u16::from(percent) * 200) / 100) as u8;
        let prev_mode = self.rmw_ec_bits_locked(
            &guard,
            ec_reg::FAN_MANUAL_MODE,
            ec_reg::FAN_MANUAL_MODE_BIT,
            0,
        )?;
        let changed_mode = (prev_mode & ec_reg::FAN_MANUAL_MODE_BIT) == 0;
        if let Err(err) = self.transport.write_ec_byte(reg, ec_duty) {
            if changed_mode {
                let _ = self
                    .transport
                    .write_ec_byte(ec_reg::FAN_MANUAL_MODE, prev_mode);
            }
            return Err(err);
        }
        Ok(())
    }

    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        let guard = self.lock_ec();
        let is_0x1a = self.is_chassis_0x1a_locked(&guard)?;
        if is_0x1a {
            self.rmw_ec_bits_locked(
                &guard,
                uwcc_ec_reg::AP_OEM_6,
                0,
                uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
            )?;
            self.rmw_ec_bits_locked(
                &guard,
                ec_reg::FAN_MANUAL_MODE,
                0,
                ec_reg::FAN_MANUAL_MODE_BIT
                    | ec_reg::FAN_BOOST_BIT
                    | uwcc_ec_reg::FAN_MODE_HIGH_BIT
                    | uwcc_ec_reg::FAN_MODE_TURBO_BIT,
            )?;
            self.disable_custom_mode_0x1a_locked(&guard)?;
        } else {
            self.rmw_ec_bits_locked(
                &guard,
                ec_reg::FAN_MANUAL_MODE,
                0,
                ec_reg::FAN_MANUAL_MODE_BIT | ec_reg::FAN_BOOST_BIT,
            )?;
        }
        *self
            .manual_fan_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = [None, None];
        self.explicit_fan_boost.store(false, Ordering::Release);
        Ok(())
    }

    fn read_tdp(&self, idx: usize) -> Result<i32, PlatformError> {
        let reg = Self::tdp_reg(idx)?;
        let raw = i32::from(self.transport.read_ec_byte(reg)?);
        let pl4_doubled = if idx == 2 {
            self.is_pl4_doubled()?
        } else {
            false
        };
        Ok(if pl4_doubled { raw * 2 } else { raw })
    }

    fn read_tdp_limits(&self, idx: usize) -> Result<(i32, i32), PlatformError> {
        self.limits
            .tdp_limits
            .get(idx)
            .copied()
            .ok_or(PlatformError::InvalidArgument("Invalid TDP channel index"))
    }

    fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), PlatformError> {
        let reg = Self::tdp_reg(idx)?;
        let (min_w, max_w) = self.read_tdp_limits(idx)?;
        if !(min_w..=max_w).contains(&watts) {
            return Err(PlatformError::InvalidArgument(
                "TDP watts out of platform bounds",
            ));
        }
        let guard = self.lock_ec();
        let pl4_doubled = if idx == 2 {
            self.is_pl4_doubled()?
        } else {
            false
        };
        let encoded = if pl4_doubled { watts / 2 } else { watts };
        let watts_u8 = u8::try_from(encoded).map_err(|_| {
            PlatformError::InvalidArgument("TDP watts exceeds 8-bit EC register range")
        })?;
        if self.is_chassis_0x1a_locked(&guard)? {
            let snap = self.enable_custom_mode_0x1a_locked(&guard, true)?;
            if let Err(err) = self.transport.write_ec_byte(reg, watts_u8) {
                self.rollback_custom_mode_0x1a_locked(&guard, &snap, false);
                return Err(err);
            }
            return Ok(());
        }
        self.transport.write_ec_byte(reg, watts_u8)
    }

    fn read_perf_profile(&self) -> Result<i32, PlatformError> {
        if self.is_chassis_0x1a()? {
            let _guard = self.lock_ec();
            let cume = (self.transport.read_ec_byte(ec_reg::CUSTOM_MODE_ENABLE)?
                & ec_reg::CUSTOM_MODE_CUME_BIT)
                != 0;
            if cume {
                return Ok(3);
            }
            let fan_ctrl = self.transport.read_ec_byte(ec_reg::FAN_MANUAL_MODE)?;
            if (fan_ctrl & uwcc_ec_reg::FAN_MODE_TURBO_BIT) != 0 {
                return Ok(3);
            }
            if (fan_ctrl & ec_reg::FAN_MANUAL_MODE_BIT) != 0 {
                return Ok(1);
            }
            return Ok(2);
        }
        Ok(i32::from(self.transport.read_ec_byte(ec_reg::PERF_MODE)?))
    }

    fn set_perf_profile(&self, value: i32) -> Result<(), PlatformError> {
        if !(1..=self.limits.perf_profiles_available as i32).contains(&value) {
            return Err(PlatformError::InvalidArgument(
                "Performance profile code out of range",
            ));
        }
        let guard = self.lock_ec();
        let mut targets_guard = self
            .manual_fan_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.is_chassis_0x1a_locked(&guard)? {
            match value {
                1 | 2 => {
                    let mut mutated: Vec<(u16, u8)> = Vec::with_capacity(4);
                    let mut rmw_tracked =
                        |addr: u16, set_bits: u8, clear_bits: u8| -> Result<(), PlatformError> {
                            let prev = self.transport.read_ec_byte(addr)?;
                            let next = (prev & !clear_bits) | set_bits;
                            if next != prev {
                                self.transport.write_ec_byte(addr, next)?;
                                mutated.push((addr, prev));
                            }
                            Ok(())
                        };

                    let res = (|| -> Result<(), PlatformError> {
                        rmw_tracked(
                            uwcc_ec_reg::AP_OEM_6,
                            0,
                            uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
                        )?;
                        if value == 1 {
                            rmw_tracked(
                                uwcc_ec_reg::CUSTOM_MODE_ENABLE,
                                0,
                                ec_reg::CUSTOM_MODE_CUME_BIT,
                            )?;
                            rmw_tracked(
                                uwcc_ec_reg::CUSTOM_MODE_CTRL,
                                0,
                                uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
                            )?;
                            rmw_tracked(
                                ec_reg::FAN_MANUAL_MODE,
                                ec_reg::FAN_MANUAL_MODE_BIT | uwcc_ec_reg::FAN_MODE_HIGH_BIT,
                                uwcc_ec_reg::FAN_MODE_TURBO_BIT | ec_reg::FAN_BOOST_BIT,
                            )?;
                        } else {
                            rmw_tracked(
                                ec_reg::FAN_MANUAL_MODE,
                                0,
                                ec_reg::FAN_MANUAL_MODE_BIT
                                    | ec_reg::FAN_BOOST_BIT
                                    | uwcc_ec_reg::FAN_MODE_TURBO_BIT
                                    | uwcc_ec_reg::FAN_MODE_HIGH_BIT,
                            )?;
                            rmw_tracked(
                                uwcc_ec_reg::CUSTOM_MODE_ENABLE,
                                0,
                                ec_reg::CUSTOM_MODE_CUME_BIT,
                            )?;
                            rmw_tracked(
                                uwcc_ec_reg::CUSTOM_MODE_CTRL,
                                0,
                                uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
                            )?;
                        }
                        Ok(())
                    })();

                    if let Err(err) = res {
                        for (addr, prev) in mutated.into_iter().rev() {
                            let _ = self.transport.write_ec_byte(addr, prev);
                        }
                        return Err(err);
                    }
                    *targets_guard = [None, None];
                    self.explicit_fan_boost.store(false, Ordering::Release);
                    return Ok(());
                }
                3 => {
                    self.enable_custom_mode_0x1a_locked(&guard, true)?;
                    return Ok(());
                }
                _ => {
                    return Err(PlatformError::InvalidArgument(
                        "Performance profile code out of range",
                    ));
                }
            }
        }
        self.transport.write_ec_byte(ec_reg::PERF_MODE, value as u8)
    }

    fn set_mode_enable(&self, value: bool) -> Result<(), PlatformError> {
        let guard = self.lock_ec();
        if value {
            self.rmw_ec_bits_locked(
                &guard,
                ec_reg::AP_OEM,
                ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT,
                0,
            )?;
        } else {
            self.rmw_ec_bits_locked(
                &guard,
                ec_reg::AP_OEM,
                0,
                ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT,
            )?;
        }
        Ok(())
    }

    fn set_mode(&self, value: i32) -> Result<(), PlatformError> {
        if !(0..=255).contains(&value) {
            return Err(PlatformError::InvalidArgument(
                "Mode value out of byte range",
            ));
        }
        if self.is_chassis_0x1a()? {
            return Err(PlatformError::Unsupported(
                "Raw EC 0x0752 mode writes are unsupported on chassis 0x1A; use set_perf_profile",
            ));
        }
        self.transport.write_ec_byte(ec_reg::PERF_MODE, value as u8)
    }

    fn read_webcam(&self) -> Result<bool, PlatformError> {
        self.read_webcam_switch()
    }

    fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
        self.set_webcam_switch(enabled)
    }

    fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
        WindowsWmiEcBackend::read_charge_thresholds(self)
    }

    fn set_charge_thresholds(&self, start: u8, end: u8) -> Result<(), PlatformError> {
        WindowsWmiEcBackend::set_charge_thresholds(self, start, end)
    }

    fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        WindowsWmiEcBackend::read_fn_lock(self)
    }

    fn set_fn_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        WindowsWmiEcBackend::set_fn_lock(self, enabled)
    }

    fn set_lightbar_power(&self, enabled: bool) -> Result<(), PlatformError> {
        WindowsWmiEcBackend::set_lightbar_power(self, enabled)
    }

    fn set_fan_boost(&self, enabled: bool) -> Result<(), PlatformError> {
        WindowsWmiEcBackend::set_fan_boost(self, enabled)
    }

    fn read_pwup_level(&self) -> Result<u32, PlatformError> {
        let raw = self.transport.read_ec_byte(0x07C7)?;
        Ok(u32::from((raw >> 2) & 0x07))
    }

    fn read_ctgp_watts(&self) -> Result<i32, PlatformError> {
        Err(PlatformError::Unsupported(
            "Absolute cTGP requires SMRW base_tgp_w; use read_ctgp_offset_watts",
        ))
    }

    fn set_ctgp_watts(&self, _watts: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "Absolute cTGP requires SMRW base_tgp_w; use set_ctgp_offset_watts",
        ))
    }

    fn read_dynamic_boost_watts(&self) -> Result<i32, PlatformError> {
        WindowsWmiEcBackend::read_dynamic_boost_watts(self).map(i32::from)
    }

    fn set_dynamic_boost_watts(&self, watts: i32) -> Result<(), PlatformError> {
        let watts_u8 = u8::try_from(watts)
            .map_err(|_| PlatformError::InvalidArgument("Dynamic Boost wattage out of u8 range"))?;
        WindowsWmiEcBackend::set_dynamic_boost_watts(self, watts_u8)
    }
}

#[cfg(windows)]
mod win32_wmi {
    use super::{
        decode_ec_read_byte, encode_ec_read_arg, encode_ec_write_arg, PlatformError,
        WmiEcTransport, WMI_CLASS_ACPI_TEST, WMI_METHOD_GET_SET_ULONG, WMI_METHOD_ID_EC_RW,
        WMI_NAMESPACE,
    };
    use std::ffi::c_void;
    use std::ptr::{self, NonNull};
    use std::sync::{mpsc, Mutex};
    use std::thread;

    type HResult = i32;
    type Bstr = *mut u16;

    const S_OK: HResult = 0;
    const S_FALSE: HResult = 1;
    const RPC_E_CHANGED_MODE: HResult = 0x8001_0106u32 as i32;
    const COINIT_MULTITHREADED: u32 = 0x0;
    const CLSCTX_INPROC_SERVER: u32 = 0x1;
    const RPC_C_AUTHN_WINNT: u32 = 10;
    const RPC_C_AUTHZ_NONE: u32 = 0;
    const RPC_C_AUTHN_LEVEL_CALL: u32 = 3;
    const RPC_C_IMP_LEVEL_IMPERSONATE: u32 = 3;
    const EOAC_NONE: u32 = 0;
    const WBEM_FLAG_FORWARD_ONLY: i32 = 0x20;
    const WBEM_FLAG_RETURN_IMMEDIATELY: i32 = 0x10;
    const WBEM_NEXT_TIMEOUT_MS: i32 = 5_000;

    const VT_I4: u16 = 3;
    const VT_BSTR: u16 = 8;
    const VT_UI4: u16 = 19;
    const VT_I8: u16 = 20;
    const VT_UI8: u16 = 21;

    const PROP_DATA_UTF16: &[u16] = &[b'D' as u16, b'a' as u16, b't' as u16, b'a' as u16, 0];
    const PROP_RETURN_UTF16: &[u16] = &[
        b'R' as u16,
        b'e' as u16,
        b't' as u16,
        b'u' as u16,
        b'r' as u16,
        b'n' as u16,
        0,
    ];
    const PROP_RELPATH_UTF16: &[u16] = &[
        b'_' as u16,
        b'_' as u16,
        b'R' as u16,
        b'E' as u16,
        b'L' as u16,
        b'P' as u16,
        b'A' as u16,
        b'T' as u16,
        b'H' as u16,
        0,
    ];

    type Guid = crate::WinGuid;

    // CLSID_WbemLocator = {4590f811-1d3a-11d0-891f-00aa004b2e24}
    const CLSID_WBEM_LOCATOR: Guid = Guid {
        data1: 0x4590_f811,
        data2: 0x1d3a,
        data3: 0x11d0,
        data4: [0x89, 0x1f, 0x00, 0xaa, 0x00, 0x4b, 0x2e, 0x24],
    };

    // IID_IWbemLocator = {dc12a687-737f-11cf-884d-00aa004b2e24}
    const IID_IWBEM_LOCATOR: Guid = Guid {
        data1: 0xdc12_a687,
        data2: 0x737f,
        data3: 0x11cf,
        data4: [0x88, 0x4d, 0x00, 0xaa, 0x00, 0x4b, 0x2e, 0x24],
    };

    #[repr(C)]
    struct Variant {
        vt: u16,
        w_reserved1: u16,
        w_reserved2: u16,
        w_reserved3: u16,
        #[cfg(target_pointer_width = "64")]
        data: [u64; 2],
        #[cfg(target_pointer_width = "32")]
        data: [u64; 1],
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> HResult;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> HResult;
        fn CoSetProxyBlanket(
            p_proxy: *mut c_void,
            dw_authn_svc: u32,
            dw_authz_svc: u32,
            p_server_princ_name: *const u16,
            dw_authn_level: u32,
            dw_imp_level: u32,
            p_auth_info: *mut c_void,
            dw_capabilities: u32,
        ) -> HResult;
    }

    #[link(name = "oleaut32")]
    extern "system" {
        fn SysAllocString(psz: *const u16) -> Bstr;
        fn SysFreeString(bstr: Bstr);
        fn VariantInit(pvarg: *mut Variant);
        fn VariantClear(pvarg: *mut Variant) -> HResult;
    }

    #[repr(C)]
    struct IUnknownVtbl {
        _query_interface: *const c_void,
        _add_ref: *const c_void,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct IWbemLocatorVtbl {
        base: IUnknownVtbl,
        connect_server: unsafe extern "system" fn(
            *mut IWbemLocator,
            Bstr,
            Bstr,
            Bstr,
            Bstr,
            i32,
            Bstr,
            *mut c_void,
            *mut *mut IWbemServices,
        ) -> HResult,
    }

    #[repr(C)]
    struct IWbemLocator {
        vtbl: *const IWbemLocatorVtbl,
    }

    #[repr(C)]
    struct IWbemServicesVtbl {
        base: IUnknownVtbl,
        _open_namespace: *const c_void,
        _cancel_async_call: *const c_void,
        _query_object_sink: *const c_void,
        get_object: unsafe extern "system" fn(
            *mut IWbemServices,
            Bstr,
            i32,
            *mut c_void,
            *mut *mut IWbemClassObject,
            *mut *mut c_void,
        ) -> HResult,
        _get_object_async: *const c_void,
        _put_class: *const c_void,
        _put_class_async: *const c_void,
        _delete_class: *const c_void,
        _delete_class_async: *const c_void,
        _create_class_enum: *const c_void,
        _create_class_enum_async: *const c_void,
        _put_instance: *const c_void,
        _put_instance_async: *const c_void,
        _delete_instance: *const c_void,
        _delete_instance_async: *const c_void,
        create_instance_enum: unsafe extern "system" fn(
            *mut IWbemServices,
            Bstr,
            i32,
            *mut c_void,
            *mut *mut IEnumWbemClassObject,
        ) -> HResult,
        _create_instance_enum_async: *const c_void,
        _exec_query: *const c_void,
        _exec_query_async: *const c_void,
        _exec_notification_query: *const c_void,
        _exec_notification_query_async: *const c_void,
        exec_method: unsafe extern "system" fn(
            *mut IWbemServices,
            Bstr,
            Bstr,
            i32,
            *mut c_void,
            *mut IWbemClassObject,
            *mut *mut IWbemClassObject,
            *mut *mut c_void,
        ) -> HResult,
    }

    #[repr(C)]
    struct IWbemServices {
        vtbl: *const IWbemServicesVtbl,
    }

    #[repr(C)]
    struct IEnumWbemClassObjectVtbl {
        base: IUnknownVtbl,
        _reset: *const c_void,
        next: unsafe extern "system" fn(
            *mut IEnumWbemClassObject,
            i32,
            u32,
            *mut *mut IWbemClassObject,
            *mut u32,
        ) -> HResult,
    }

    #[repr(C)]
    struct IEnumWbemClassObject {
        vtbl: *const IEnumWbemClassObjectVtbl,
    }

    #[repr(C)]
    struct IWbemClassObjectVtbl {
        base: IUnknownVtbl,
        _get_qualifier_set: *const c_void,
        get: unsafe extern "system" fn(
            *mut IWbemClassObject,
            *const u16,
            i32,
            *mut Variant,
            *mut i32,
            *mut i32,
        ) -> HResult,
        put: unsafe extern "system" fn(
            *mut IWbemClassObject,
            *const u16,
            i32,
            *const Variant,
            i32,
        ) -> HResult,
        _delete: *const c_void,
        _get_names: *const c_void,
        _begin_enumeration: *const c_void,
        _next: *const c_void,
        _end_enumeration: *const c_void,
        _get_property_qualifier_set: *const c_void,
        _clone: *const c_void,
        _get_object_text: *const c_void,
        _spawn_derived_class: *const c_void,
        spawn_instance: unsafe extern "system" fn(
            *mut IWbemClassObject,
            i32,
            *mut *mut IWbemClassObject,
        ) -> HResult,
        _compare_to: *const c_void,
        _get_property_origin: *const c_void,
        _inherits_from: *const c_void,
        get_method: unsafe extern "system" fn(
            *mut IWbemClassObject,
            *const u16,
            i32,
            *mut *mut IWbemClassObject,
            *mut *mut IWbemClassObject,
        ) -> HResult,
    }

    #[repr(C)]
    struct IWbemClassObject {
        vtbl: *const IWbemClassObjectVtbl,
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// RAII guard for per-thread COM initialization (`CoInitializeEx` / `CoUninitialize`).
    struct ComInitGuard {
        should_uninit: bool,
    }

    impl ComInitGuard {
        fn init() -> Result<Self, PlatformError> {
            // SAFETY: `CoInitializeEx` with `null_mut()` and `COINIT_MULTITHREADED` is valid
            // on any Windows thread; we balance every `S_OK`/`S_FALSE` call with `CoUninitialize`.
            let hr = unsafe { CoInitializeEx(ptr::null_mut(), COINIT_MULTITHREADED) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(PlatformError::Unavailable)
            }
        }
    }

    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: `self.should_uninit` is true only when `CoInitializeEx` returned
                // `S_OK` or `S_FALSE` on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// RAII guard for Win32 `BSTR` allocations (`SysAllocString` / `SysFreeString`).
    struct BstrGuard(Bstr);

    impl BstrGuard {
        fn new(s: &str) -> Result<Self, PlatformError> {
            let wide = to_wide_null(s);
            // SAFETY: `wide` is a valid NUL-terminated UTF-16 slice.
            let bstr = unsafe { SysAllocString(wide.as_ptr()) };
            if bstr.is_null() {
                Err(PlatformError::Unavailable)
            } else {
                Ok(Self(bstr))
            }
        }

        fn as_raw(&self) -> Bstr {
            self.0
        }
    }

    impl Drop for BstrGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `SysAllocString` and is freed exactly once.
                unsafe { SysFreeString(self.0) };
                self.0 = ptr::null_mut();
            }
        }
    }

    /// RAII guard for Win32 `VARIANT` values (`VariantInit` / `VariantClear`).
    struct VariantGuard(Variant);

    impl VariantGuard {
        fn empty() -> Self {
            let mut v = Variant {
                vt: 0,
                w_reserved1: 0,
                w_reserved2: 0,
                w_reserved3: 0,
                #[cfg(target_pointer_width = "64")]
                data: [0; 2],
                #[cfg(target_pointer_width = "32")]
                data: [0; 1],
            };
            // SAFETY: `v` is a properly aligned mutable `Variant` struct.
            unsafe { VariantInit(&mut v) };
            Self(v)
        }

        /// Encodes a `u64` into a WMI `CIM_UINT64`-compatible `VT_BSTR` variant.
        fn from_wmi_u64(val: u64) -> Result<Self, PlatformError> {
            // `u64::MAX` is 20 decimal digits plus NUL terminator.
            let mut wide = [0u16; 21];
            let mut idx = wide.len() - 1;
            let mut n = val;
            loop {
                idx -= 1;
                wide[idx] = u16::from(b'0' + (n % 10) as u8);
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            // SAFETY: `&wide[idx..]` is a valid NUL-terminated UTF-16 buffer (`wide[20] == 0`);
            // ownership of the resulting `BSTR` is transferred to `Variant` and released by `VariantClear`.
            let bstr = unsafe { SysAllocString(wide[idx..].as_ptr()) };
            if bstr.is_null() {
                return Err(PlatformError::Unavailable);
            }
            let mut guard = Self::empty();
            guard.0.vt = VT_BSTR;
            guard.0.data[0] = bstr as usize as u64;
            Ok(guard)
        }

        fn as_ptr(&self) -> *const Variant {
            &self.0
        }

        fn as_mut_ptr(&mut self) -> *mut Variant {
            &mut self.0
        }

        fn bstr_u16_slice(&self) -> Option<&[u16]> {
            if self.0.vt != VT_BSTR {
                return None;
            }
            let ptr = self.0.data[0] as usize as *const u16;
            if ptr.is_null() {
                return None;
            }
            const MAX_BSTR_BYTES: u32 = 1024 * 1024;
            // SAFETY: For a `VT_BSTR` populated by WMI, `ptr` points to a NUL-terminated
            // UTF-16 string whose byte length is stored in the 4 bytes immediately preceding it.
            let len_bytes = unsafe { ptr::read_unaligned(ptr.cast::<u8>().sub(4).cast::<u32>()) };
            if len_bytes % 2 != 0 || len_bytes > MAX_BSTR_BYTES {
                return None;
            }
            let len_u16 = (len_bytes / 2) as usize;
            // SAFETY: `ptr` is valid for `len_u16` UTF-16 code units per the BSTR ABI.
            Some(unsafe { std::slice::from_raw_parts(ptr, len_u16) })
        }

        fn to_string_opt(&self) -> Option<String> {
            self.bstr_u16_slice().map(String::from_utf16_lossy)
        }

        fn to_u64(&self) -> Result<u64, PlatformError> {
            match self.0.vt {
                VT_UI8 | VT_I8 => Ok(self.0.data[0]),
                VT_UI4 | VT_I4 => Ok(u64::from(self.0.data[0] as u32)),
                VT_BSTR => (|| {
                    let units = self.bstr_u16_slice()?;
                    let is_ws = |&u: &u16| u <= 0x7F && (u as u8).is_ascii_whitespace();
                    let start = units.iter().position(|u| !is_ws(u))?;
                    let end = units.iter().rposition(|u| !is_ws(u))? + 1;
                    let mut acc: u64 = 0;
                    for &u in &units[start..end] {
                        if !(u16::from(b'0')..=u16::from(b'9')).contains(&u) {
                            return None;
                        }
                        let digit = u64::from(u - u16::from(b'0'));
                        acc = acc.checked_mul(10)?.checked_add(digit)?;
                    }
                    Some(acc)
                })()
                .ok_or(PlatformError::Unavailable),
                _ => Err(PlatformError::Unavailable),
            }
        }
    }

    impl Drop for VariantGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was initialized via `VariantInit` and is cleared exactly once.
            let _ = unsafe { VariantClear(&mut self.0) };
        }
    }

    /// RAII smart pointer for COM interfaces whose first field is a vtable starting with `IUnknown`.
    struct ComPtr<T>(NonNull<T>);

    impl<T> ComPtr<T> {
        /// Wraps a non-null COM interface pointer, taking ownership of one reference count.
        unsafe fn from_raw(ptr: *mut T) -> Result<Self, PlatformError> {
            NonNull::new(ptr)
                .map(Self)
                .ok_or(PlatformError::Unavailable)
        }

        fn as_ptr(&self) -> *mut T {
            self.0.as_ptr()
        }
    }

    impl<T> Drop for ComPtr<T> {
        fn drop(&mut self) {
            // SAFETY: Every COM interface pointer `T` starts with a pointer to a vtable whose
            // prefix is `IUnknownVtbl`; `ComPtr` owns one reference count to release.
            unsafe {
                let vtbl_ptr = *(self.0.as_ptr().cast::<*const IUnknownVtbl>());
                ((*vtbl_ptr).release)(self.0.as_ptr().cast::<c_void>());
            }
        }
    }

    /// Persistent WMI session owned by the dedicated MTA worker thread, caching
    /// `IWbemServices`, target instance `__RELPATH`, method name BSTR, and a reusable
    /// `GetSetULong` input parameter object.
    struct CachedWmiSession {
        in_params: ComPtr<IWbemClassObject>,
        method_bstr: BstrGuard,
        obj_path_bstr: BstrGuard,
        services: ComPtr<IWbemServices>,
    }

    impl CachedWmiSession {
        fn connect() -> Result<Self, PlatformError> {
            let mut locator_raw: *mut c_void = ptr::null_mut();
            // SAFETY: `CLSID_WBEM_LOCATOR` and `IID_IWBEM_LOCATOR` are valid COM GUIDs and
            // `locator_raw` is a valid out-pointer.
            let hr = unsafe {
                CoCreateInstance(
                    &CLSID_WBEM_LOCATOR,
                    ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &IID_IWBEM_LOCATOR,
                    &mut locator_raw,
                )
            };
            if hr < 0 {
                return Err(PlatformError::Unavailable);
            }
            // SAFETY: `CoCreateInstance` succeeded with `IID_IWBEM_LOCATOR`, returning an
            // owned `IWbemLocator` COM interface pointer.
            let locator = unsafe { ComPtr::from_raw(locator_raw.cast::<IWbemLocator>()) }?;

            let namespace = BstrGuard::new(WMI_NAMESPACE)?;
            let mut services_raw: *mut IWbemServices = ptr::null_mut();
            // SAFETY: `locator` is a valid `IWbemLocator` COM object and `namespace` is a valid BSTR.
            let hr = unsafe {
                let vtbl = (*locator.as_ptr()).vtbl;
                ((*vtbl).connect_server)(
                    locator.as_ptr(),
                    namespace.as_raw(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut services_raw,
                )
            };
            if hr < 0 {
                return Err(PlatformError::Unavailable);
            }
            // SAFETY: `ConnectServer` succeeded and returned an owned `IWbemServices` pointer.
            let services = unsafe { ComPtr::from_raw(services_raw) }?;

            // SAFETY: `services` is a valid COM proxy returned by `ConnectServer`.
            let hr = unsafe {
                CoSetProxyBlanket(
                    services.as_ptr().cast::<c_void>(),
                    RPC_C_AUTHN_WINNT,
                    RPC_C_AUTHZ_NONE,
                    ptr::null(),
                    RPC_C_AUTHN_LEVEL_CALL,
                    RPC_C_IMP_LEVEL_IMPERSONATE,
                    ptr::null_mut(),
                    EOAC_NONE,
                )
            };
            if hr < 0 {
                return Err(PlatformError::Unavailable);
            }

            let relpath = find_first_instance_relpath(&services)?;

            let class_bstr = BstrGuard::new(WMI_CLASS_ACPI_TEST)?;
            let mut class_obj_raw: *mut IWbemClassObject = ptr::null_mut();
            // SAFETY: `services` is a valid `IWbemServices` proxy and `class_bstr` is a valid BSTR.
            let hr = unsafe {
                let vtbl = (*services.as_ptr()).vtbl;
                ((*vtbl).get_object)(
                    services.as_ptr(),
                    class_bstr.as_raw(),
                    0,
                    ptr::null_mut(),
                    &mut class_obj_raw,
                    ptr::null_mut(),
                )
            };
            if hr < 0 {
                return Err(PlatformError::Unavailable);
            }
            // SAFETY: `GetObject` succeeded and returned an owned class definition object.
            let class_obj = unsafe { ComPtr::from_raw(class_obj_raw) }?;

            let method_wide = to_wide_null(WMI_METHOD_GET_SET_ULONG);
            let mut in_sig_raw: *mut IWbemClassObject = ptr::null_mut();
            // SAFETY: `class_obj` is valid and `method_wide` is NUL-terminated UTF-16.
            let hr = unsafe {
                let vtbl = (*class_obj.as_ptr()).vtbl;
                ((*vtbl).get_method)(
                    class_obj.as_ptr(),
                    method_wide.as_ptr(),
                    0,
                    &mut in_sig_raw,
                    ptr::null_mut(),
                )
            };
            if hr < 0 {
                return Err(PlatformError::Unavailable);
            }
            // SAFETY: `GetMethod` succeeded and returned an owned input signature object.
            let in_sig = unsafe { ComPtr::from_raw(in_sig_raw) }?;

            let mut in_params_raw: *mut IWbemClassObject = ptr::null_mut();
            // SAFETY: `in_sig` is a valid `IWbemClassObject`.
            let hr = unsafe {
                let vtbl = (*in_sig.as_ptr()).vtbl;
                ((*vtbl).spawn_instance)(in_sig.as_ptr(), 0, &mut in_params_raw)
            };
            if hr < 0 {
                return Err(PlatformError::Unavailable);
            }
            // SAFETY: `SpawnInstance` succeeded and returned an owned parameter instance.
            let in_params = unsafe { ComPtr::from_raw(in_params_raw) }?;

            let obj_path_bstr = BstrGuard::new(&relpath)?;
            let method_bstr = BstrGuard::new(WMI_METHOD_GET_SET_ULONG)?;

            Ok(Self {
                in_params,
                method_bstr,
                obj_path_bstr,
                services,
            })
        }

        fn exec_get_set_ulong(&mut self, arg: u64) -> Result<u64, PlatformError> {
            let data_val = VariantGuard::from_wmi_u64(arg)?;
            // SAFETY: `in_params` is valid, `PROP_DATA_UTF16` is NUL-terminated UTF-16, and `data_val` is valid.
            let hr = unsafe {
                let vtbl = (*self.in_params.as_ptr()).vtbl;
                ((*vtbl).put)(
                    self.in_params.as_ptr(),
                    PROP_DATA_UTF16.as_ptr(),
                    0,
                    data_val.as_ptr(),
                    0,
                )
            };
            if hr < 0 {
                return Err(PlatformError::Unavailable);
            }

            let mut out_params_raw: *mut IWbemClassObject = ptr::null_mut();
            // SAFETY: `services`, `obj_path_bstr`, `method_bstr`, and `in_params` are all valid.
            let hr = unsafe {
                let vtbl = (*self.services.as_ptr()).vtbl;
                ((*vtbl).exec_method)(
                    self.services.as_ptr(),
                    self.obj_path_bstr.as_raw(),
                    self.method_bstr.as_raw(),
                    0,
                    ptr::null_mut(),
                    self.in_params.as_ptr(),
                    &mut out_params_raw,
                    ptr::null_mut(),
                )
            };
            if hr < 0 {
                return Err(PlatformError::Unavailable);
            }
            // SAFETY: `ExecMethod` succeeded and returned an owned output parameters object.
            let out_params = unsafe { ComPtr::from_raw(out_params_raw) }?;

            let mut ret_val = VariantGuard::empty();
            // SAFETY: `out_params` is valid, `PROP_RETURN_UTF16` is NUL-terminated UTF-16, and `ret_val` is initialized.
            let hr = unsafe {
                let vtbl = (*out_params.as_ptr()).vtbl;
                ((*vtbl).get)(
                    out_params.as_ptr(),
                    PROP_RETURN_UTF16.as_ptr(),
                    0,
                    ret_val.as_mut_ptr(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            if hr < 0 {
                return Err(PlatformError::Unavailable);
            }
            ret_val.to_u64()
        }
    }

    fn find_first_instance_relpath(
        services: &ComPtr<IWbemServices>,
    ) -> Result<String, PlatformError> {
        let class_bstr = BstrGuard::new(WMI_CLASS_ACPI_TEST)?;
        let mut enum_raw: *mut IEnumWbemClassObject = ptr::null_mut();
        // SAFETY: `services` is a valid `IWbemServices` proxy and `class_bstr` is a valid BSTR.
        let hr = unsafe {
            let vtbl = (*services.as_ptr()).vtbl;
            ((*vtbl).create_instance_enum)(
                services.as_ptr(),
                class_bstr.as_raw(),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                ptr::null_mut(),
                &mut enum_raw,
            )
        };
        if hr < 0 {
            return Err(PlatformError::Unavailable);
        }
        // SAFETY: `CreateInstanceEnum` succeeded and returned an owned enumerator.
        let enumerator = unsafe { ComPtr::from_raw(enum_raw) }?;
        let hr = unsafe {
            CoSetProxyBlanket(
                enumerator.as_ptr().cast::<c_void>(),
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                ptr::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                ptr::null_mut(),
                EOAC_NONE,
            )
        };
        if hr < 0 {
            tracing::warn!(
                hresult = format_args!("0x{:08x}", hr as u32),
                "CoSetProxyBlanket on IEnumWbemClassObject failed"
            );
            return Err(PlatformError::Unavailable);
        }

        let mut obj_raw: *mut IWbemClassObject = ptr::null_mut();
        let mut returned: u32 = 0;
        // SAFETY: `enumerator` is valid and `obj_raw`/`returned` are valid out-pointers.
        let hr = unsafe {
            let vtbl = (*enumerator.as_ptr()).vtbl;
            ((*vtbl).next)(
                enumerator.as_ptr(),
                WBEM_NEXT_TIMEOUT_MS,
                1,
                &mut obj_raw,
                &mut returned,
            )
        };
        if hr < 0 || returned == 0 {
            return Err(PlatformError::Unavailable);
        }
        // SAFETY: `Next` returned 1 owned `IWbemClassObject` instance.
        let instance = unsafe { ComPtr::from_raw(obj_raw) }?;

        let mut val = VariantGuard::empty();
        // SAFETY: `instance` is valid, `PROP_RELPATH_UTF16` is NUL-terminated UTF-16, and `val` is initialized.
        let hr = unsafe {
            let vtbl = (*instance.as_ptr()).vtbl;
            ((*vtbl).get)(
                instance.as_ptr(),
                PROP_RELPATH_UTF16.as_ptr(),
                0,
                val.as_mut_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if hr < 0 {
            return Err(PlatformError::Unavailable);
        }
        val.to_string_opt().ok_or(PlatformError::Unavailable)
    }

    enum WmiWorkerRequest {
        CheckAvailable,
        ExecGetSetUlong(u64),
    }

    enum WmiWorkerReply {
        Available(bool),
        Ulong(Result<u64, PlatformError>),
    }

    fn run_wmi_worker(
        rx: mpsc::Receiver<WmiWorkerRequest>,
        reply_tx: mpsc::Sender<WmiWorkerReply>,
    ) {
        let _com = match ComInitGuard::init() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        let mut session: Option<CachedWmiSession> = None;

        while let Ok(req) = rx.recv() {
            let reply = match req {
                WmiWorkerRequest::CheckAvailable => {
                    let available = if session.is_some() {
                        true
                    } else {
                        match CachedWmiSession::connect() {
                            Ok(fresh) => {
                                session = Some(fresh);
                                true
                            }
                            Err(_) => false,
                        }
                    };
                    WmiWorkerReply::Available(available)
                }
                WmiWorkerRequest::ExecGetSetUlong(arg) => {
                    let result = if let Some(active) = session.as_mut() {
                        match active.exec_get_set_ulong(arg) {
                            Ok(val) => Ok(val),
                            Err(_) => {
                                // Drop stale session and perform a one-shot reconnect.
                                session = None;
                                CachedWmiSession::connect().and_then(|mut fresh| {
                                    let res = fresh.exec_get_set_ulong(arg);
                                    if res.is_ok() {
                                        session = Some(fresh);
                                    }
                                    res
                                })
                            }
                        }
                    } else {
                        CachedWmiSession::connect().and_then(|mut fresh| {
                            let res = fresh.exec_get_set_ulong(arg);
                            if res.is_ok() {
                                session = Some(fresh);
                            }
                            res
                        })
                    };
                    WmiWorkerReply::Ulong(result)
                }
            };
            if reply_tx.send(reply).is_err() {
                break;
            }
        }

        // Explicitly release all COM pointers and BSTRs before `_com` calls `CoUninitialize`.
        drop(session);
    }

    #[derive(Debug)]
    struct WmiWorkerHandle {
        tx: Option<mpsc::Sender<WmiWorkerRequest>>,
        reply_rx: mpsc::Receiver<WmiWorkerReply>,
        join_handle: Option<thread::JoinHandle<()>>,
    }

    impl WmiWorkerHandle {
        fn spawn() -> Result<Self, PlatformError> {
            let (tx, rx) = mpsc::channel();
            let (reply_tx, reply_rx) = mpsc::channel();
            let join_handle = thread::Builder::new()
                .name("ucc-wmi-ec".to_string())
                .spawn(move || run_wmi_worker(rx, reply_tx))
                .map_err(|_| PlatformError::Unavailable)?;
            Ok(Self {
                tx: Some(tx),
                reply_rx,
                join_handle: Some(join_handle),
            })
        }

        fn sender(&self) -> Result<&mpsc::Sender<WmiWorkerRequest>, PlatformError> {
            self.tx.as_ref().ok_or(PlatformError::Unavailable)
        }
    }

    impl Drop for WmiWorkerHandle {
        fn drop(&mut self) {
            // Closing the sole sender unblocks `rx.recv()` on the worker thread.
            drop(self.tx.take());
            if let Some(handle) = self.join_handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Native Windows COM/WMI transport targeting `root\WMI` `AcpiTest_MULong::GetSetULong`
    /// over Windows built-in `wmiacpi.sys` (zero external Cargo dependencies).
    ///
    /// Lazily hosts a persistent MTA COM/WMI session on a dedicated worker thread to avoid
    /// per-byte COM/WMI teardown and rebuild overhead, with clean thread shutdown on `Drop`.
    #[derive(Debug, Default)]
    pub struct Win32WmiEcTransport {
        worker: Mutex<Option<WmiWorkerHandle>>,
    }

    impl Win32WmiEcTransport {
        pub fn new() -> Self {
            Self {
                worker: Mutex::new(None),
            }
        }

        fn send_request(&self, req: WmiWorkerRequest) -> Result<WmiWorkerReply, PlatformError> {
            let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(WmiWorkerHandle::spawn()?);
            }
            let send_res = guard
                .as_ref()
                .ok_or(PlatformError::Unavailable)?
                .sender()?
                .send(req);
            if send_res.is_err() {
                // Worker exited (e.g., COM initialization failed); drop dead handle.
                *guard = None;
                return Err(PlatformError::Unavailable);
            }
            let recv_res = guard
                .as_ref()
                .ok_or(PlatformError::Unavailable)?
                .reply_rx
                .recv();
            match recv_res {
                Ok(val) => Ok(val),
                Err(_) => {
                    *guard = None;
                    Err(PlatformError::Unavailable)
                }
            }
        }
    }

    impl WmiEcTransport for Win32WmiEcTransport {
        fn is_available(&self) -> bool {
            matches!(
                self.send_request(WmiWorkerRequest::CheckAvailable),
                Ok(WmiWorkerReply::Available(true))
            )
        }

        fn read_ec_byte(&self, addr: u16) -> Result<u8, PlatformError> {
            let raw = self.call_wmi_method(WMI_METHOD_ID_EC_RW, encode_ec_read_arg(addr))?;
            Ok(decode_ec_read_byte(raw))
        }

        fn write_ec_byte(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            let _ = self.call_wmi_method(WMI_METHOD_ID_EC_RW, encode_ec_write_arg(addr, val))?;
            Ok(())
        }

        fn call_wmi_method(&self, method_id: u32, arg: u64) -> Result<u64, PlatformError> {
            if method_id != WMI_METHOD_ID_EC_RW {
                return Err(PlatformError::Unsupported(
                    "Only AcpiTest_MULong::GetSetULong (method_id 0x04) is supported driverless",
                ));
            }
            match self.send_request(WmiWorkerRequest::ExecGetSetUlong(arg))? {
                WmiWorkerReply::Ulong(res) => res,
                WmiWorkerReply::Available(_) => Err(PlatformError::Unavailable),
            }
        }
    }
}

#[cfg(windows)]
pub use win32_wmi::Win32WmiEcTransport;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_wmi_0x1a_custom_mode_tdp_fan_ramfan_and_rollback() {
        let transport = Arc::new(MockWmiEcTransport::new(true));
        transport.set_reg(uwcc_ec_reg::PROJECT_ID, 0x1A);
        transport.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        transport.set_reg(ec_reg::CUSTOM_MODE_ENABLE, ec_reg::CUSTOM_MODE_PL4D_BIT);
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x18);
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_0706, 0x40);
        transport.set_reg(uwcc_ec_reg::AP_OEM_6, 0x40);
        transport.set_reg(uwcc_ec_reg::CPU_FAN_DUTY_READ, 120);
        transport.set_reg(uwcc_ec_reg::GPU_FAN_DUTY_READ, 80);

        let backend =
            WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

        // Live duty readback uses 0x075B / 0x075C on 0x1A.
        assert_eq!(backend.read_fan_speed_percent(0).unwrap(), 60);
        assert_eq!(backend.read_fan_speed_percent(1).unwrap(), 40);

        // Raw 0x0752 set_mode is rejected on 0x1A.
        assert!(matches!(
            backend.set_mode(2),
            Err(PlatformError::Unsupported(_))
        ));

        // set_tdp enables 0x1A Custom mode and preserves PL4D (BIT(7)) and 0x0726 bits.
        backend.set_tdp(0, 55).unwrap();
        assert_eq!(transport.get_reg(ec_reg::PL1_WATTS), Some(55));
        assert_eq!(
            transport.get_reg(ec_reg::CUSTOM_MODE_ENABLE),
            Some(ec_reg::CUSTOM_MODE_PL4D_BIT | ec_reg::CUSTOM_MODE_CUME_BIT)
        );
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL),
            Some(0x18 | uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT)
        );
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_0706),
            Some(uwcc_ec_reg::CUSTOM_MODE_0706_ACTIVE)
        );

        // set_fan_speed_percent on 0x1A with RamFan 1.5 writes flat curve with unset peer fan = 100%
        // and latches 0x07C6 BIT(2) while preserving BIT(6)=0x40.
        backend.set_fan_speed_percent(0, 60).unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::AP_OEM_6),
            Some(0x40 | uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT)
        );
        assert_eq!(transport.get_reg(ramfan_reg::CPU_DUTY_BASE + 1), Some(120));
        assert_eq!(transport.get_reg(ramfan_reg::GPU_DUTY_BASE + 1), Some(200));

        // set_fans_auto clears 0x07C6 BIT(2), 0x0751 BIT(7)|BIT(6), and 0x1A Custom mode flags.
        backend.set_fans_auto().unwrap();
        assert_eq!(transport.get_reg(uwcc_ec_reg::AP_OEM_6), Some(0x40));
        assert_eq!(transport.get_reg(ec_reg::FAN_MANUAL_MODE), Some(0x00));
        assert_eq!(
            transport.get_reg(ec_reg::CUSTOM_MODE_ENABLE),
            Some(ec_reg::CUSTOM_MODE_PL4D_BIT)
        );
        assert_eq!(transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL), Some(0x18));

        // set_tdp failure rolls back 0x1A Custom mode flags cleanly.
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_0706, 0x40);
        transport.set_fail_write_reg(Some(ec_reg::PL1_WATTS));
        assert!(matches!(
            backend.set_tdp(0, 65),
            Err(PlatformError::Unavailable)
        ));
        assert_eq!(
            transport.get_reg(ec_reg::CUSTOM_MODE_ENABLE),
            Some(ec_reg::CUSTOM_MODE_PL4D_BIT)
        );
        assert_eq!(transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL), Some(0x18));
        assert_eq!(transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_0706), Some(0x40));
        transport.set_fail_write_reg(None);

        // set_perf_profile(3) enables Custom; set_perf_profile(2) and (1) clear Custom + 0x07C6 BIT(2).
        backend.set_perf_profile(3).unwrap();
        assert_eq!(backend.read_perf_profile().unwrap(), 3);
        backend.set_perf_profile(2).unwrap();
        assert_eq!(backend.read_perf_profile().unwrap(), 2);
        assert_eq!(transport.get_reg(uwcc_ec_reg::AP_OEM_6), Some(0x40));
        assert_eq!(
            transport.get_reg(ec_reg::CUSTOM_MODE_ENABLE),
            Some(ec_reg::CUSTOM_MODE_PL4D_BIT)
        );
        backend.set_perf_profile(1).unwrap();
        assert_eq!(backend.read_perf_profile().unwrap(), 1);
    }

    #[test]
    fn windows_wmi_0x1a_legacy_dual_fan_rollback_perf_rollback_and_boost_preserve() {
        // (a) Non-RamFan 0x1A: cold-start GPU write drives CPU_FAN_DUTY to 200 and rolls it back
        //     on GPU_FAN_DUTY write failure.
        let transport = Arc::new(MockWmiEcTransport::new(true));
        transport.set_reg(uwcc_ec_reg::PROJECT_ID, 0x1A);
        transport.set_reg(uwcc_ec_reg::FAN_CTRL_CAPS, 0x00);
        transport.set_reg(ec_reg::CUSTOM_MODE_ENABLE, ec_reg::CUSTOM_MODE_PL4D_BIT);
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x18);
        transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_0706, 0x40);
        transport.set_reg(ec_reg::CPU_FAN_DUTY, 80);
        transport.set_reg(ec_reg::GPU_FAN_DUTY, 60);

        let backend =
            WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());
        transport.set_fail_write_reg(Some(ec_reg::GPU_FAN_DUTY));
        assert!(matches!(
            backend.set_fan_speed_percent(1, 50),
            Err(PlatformError::Unavailable)
        ));
        assert_eq!(transport.get_reg(ec_reg::CPU_FAN_DUTY), Some(80));
        assert_eq!(transport.get_reg(ec_reg::GPU_FAN_DUTY), Some(60));
        transport.set_fail_write_reg(None);

        backend.set_fan_speed_percent(1, 50).unwrap();
        assert_eq!(transport.get_reg(ec_reg::CPU_FAN_DUTY), Some(200));
        assert_eq!(transport.get_reg(ec_reg::GPU_FAN_DUTY), Some(100));

        // (b) set_perf_profile(1) and (2) mid-sequence failures restore all mutated EC bytes.
        transport.set_reg(
            uwcc_ec_reg::AP_OEM_6,
            0x40 | uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
        );
        transport.set_reg(
            ec_reg::CUSTOM_MODE_ENABLE,
            ec_reg::CUSTOM_MODE_PL4D_BIT | ec_reg::CUSTOM_MODE_CUME_BIT,
        );
        transport.set_reg(
            uwcc_ec_reg::CUSTOM_MODE_CTRL,
            0x18 | uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
        );
        transport.set_reg(ec_reg::FAN_MANUAL_MODE, ec_reg::FAN_MANUAL_MODE_BIT);

        transport.set_fail_write_reg(Some(ec_reg::FAN_MANUAL_MODE));
        assert!(backend.set_perf_profile(1).is_err());
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::AP_OEM_6),
            Some(0x40 | uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT)
        );
        assert_eq!(
            transport.get_reg(ec_reg::CUSTOM_MODE_ENABLE),
            Some(ec_reg::CUSTOM_MODE_PL4D_BIT | ec_reg::CUSTOM_MODE_CUME_BIT)
        );
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL),
            Some(0x18 | uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT)
        );

        transport.set_fail_write_reg(Some(uwcc_ec_reg::CUSTOM_MODE_CTRL));
        assert!(backend.set_perf_profile(2).is_err());
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::AP_OEM_6),
            Some(0x40 | uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT)
        );
        assert_eq!(
            transport.get_reg(ec_reg::FAN_MANUAL_MODE),
            Some(ec_reg::FAN_MANUAL_MODE_BIT)
        );
        assert_eq!(
            transport.get_reg(ec_reg::CUSTOM_MODE_ENABLE),
            Some(ec_reg::CUSTOM_MODE_PL4D_BIT | ec_reg::CUSTOM_MODE_CUME_BIT)
        );
        transport.set_fail_write_reg(None);

        // (c) RamFan 1.5 apply_ramfan_curve_locked failure preserves explicit_fan_boost.
        let ramfan_transport = Arc::new(MockWmiEcTransport::new(true));
        ramfan_transport.set_reg(uwcc_ec_reg::PROJECT_ID, 0x1A);
        ramfan_transport.set_reg(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
        );
        ramfan_transport.set_reg(ec_reg::CUSTOM_MODE_ENABLE, ec_reg::CUSTOM_MODE_PL4D_BIT);
        ramfan_transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x18);
        ramfan_transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_0706, 0x40);
        let ramfan_backend = WindowsWmiEcBackend::new(
            Arc::clone(&ramfan_transport) as _,
            WmiPlatformLimits::default(),
        );
        ramfan_backend.set_fan_boost(true).unwrap();
        assert!(ramfan_backend.explicit_fan_boost.load(Ordering::Acquire));
        ramfan_transport.set_fail_write_reg(Some(ramfan_reg::CPU_DUTY_BASE + 1));
        assert!(ramfan_backend.set_fan_speed_percent(0, 60).is_err());
        assert!(ramfan_backend.explicit_fan_boost.load(Ordering::Acquire));
        assert_ne!(
            ramfan_transport.get_reg(ec_reg::FAN_MANUAL_MODE).unwrap() & ec_reg::FAN_BOOST_BIT,
            0
        );
        ramfan_transport.set_fail_write_reg(None);
    }
}
