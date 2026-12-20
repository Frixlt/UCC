// SPDX-License-Identifier: GPL-3.0-or-later
//! Platform-agnostic trait for extended Uniwill EC register features.
//!
//! Non-UWCC backends can implement this trait with zero boilerplate since every
//! method provides a default `Err(PlatformError::Unsupported(...))` (or `false`
//! for capability queries).

#![forbid(unsafe_code)]

use crate::platform::PlatformError;
use serde::{Deserialize, Serialize};

/// USB Type-C power delivery priority (`0x07CC BIT(7)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeCPowerPriority {
    Charging,
    Performance,
}

/// Battery-mode RGB lightbar state (`0x07E2..=0x07E5`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LightbarBatteryState {
    pub enabled: bool,
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

/// Hardware battery storage drain / calibration timer (`0x07F4..=0x07F6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageDrainState {
    pub remaining_minutes: u16,
    pub target_percent: u8,
}

/// Factory EC power preset triplet (`PL1`/`PL2`/`PL4`, W) + optional D-state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactoryPowerPreset {
    pub pl1_w: u16,
    pub pl2_w: u16,
    pub pl4_w: u16,
    pub dstate: u8,
}

/// Extended read-only EC diagnostic telemetry (`0x06E6`, `0x0730..0x0738`, `0x0753..0x0754`,
/// `0x078B`, `0x07A7..0x07AA`, `0x07D1`, `0x07D8..0x07DA`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EcDiagnosticsTelemetry {
    pub ec_run_state: Option<u8>,
    pub cpu_vrm_current_limit_a: Option<u8>,
    pub cpu_vrm_current_max_a: Option<u8>,
    pub ssd_temp_c: Option<u8>,
    pub gpu_dstate: Option<u8>,
    pub factory_tau_sec: Option<u8>,
    pub factory_gaming: Option<FactoryPowerPreset>,
    pub factory_office: Option<FactoryPowerPreset>,
    pub factory_turbo: Option<FactoryPowerPreset>,
    pub factory_tcc_gaming_raw: Option<u8>,
    pub factory_tcc_office_raw: Option<u8>,
    pub factory_tcc_turbo_raw: Option<u8>,
}

const UNSUPPORTED_MSG: &str = "extended EC features are not supported by this backend";

/// Extended EC register controls and read-only diagnostics exposed by compatible backends.
pub trait EcExtendedFeatures: Send + Sync {
    /// Checks EC discrete GPU presence.
    fn has_discrete_gpu_ec(&self) -> Result<bool, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Reads AC Auto Boot enable state.
    fn read_ac_auto_boot(&self) -> Result<bool, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Sets AC Auto Boot enable state.
    fn set_ac_auto_boot(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Checks whether the EC advertises USB Type-C power priority.
    fn supports_type_c_power_priority(&self) -> bool {
        false
    }

    /// Reads USB Type-C power delivery priority.
    fn read_type_c_power_priority(&self) -> Result<TypeCPowerPriority, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Sets USB Type-C power delivery priority.
    fn set_type_c_power_priority(
        &self,
        _priority: TypeCPowerPriority,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Reads Fan Switch Speed: `(enabled, level 0..=127)`.
    fn read_fan_switch_speed(&self) -> Result<(bool, u8), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Sets Fan Switch Speed. `(false, 0)` restores EC default.
    fn set_fan_switch_speed(&self, _enabled: bool, _level: u8) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Reads battery-mode RGB lightbar state.
    fn read_lightbar_battery_state(&self) -> Result<LightbarBatteryState, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Enables or disables battery-mode RGB lightbar.
    fn set_lightbar_battery_power(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Sets battery-mode RGB lightbar color (`0..=200` PWM per channel).
    fn set_lightbar_battery_rgb(
        &self,
        _red: u8,
        _green: u8,
        _blue: u8,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Reads hardware touchpad enabled status.
    fn read_touchpad_enabled(&self) -> Result<bool, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Toggles hardware touchpad state to match `enabled`.
    fn set_touchpad_enabled(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Reads active battery storage drain timer and target percentage.
    fn read_storage_drain(&self) -> Result<StorageDrainState, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Starts hardware battery storage drain.
    fn start_storage_drain(&self, _minutes: u16, _target_percent: u8) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Stops hardware battery storage drain.
    fn stop_storage_drain(&self) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Activates factory Turbo mode on supported chassis.
    fn set_turbo_mode_0x1a(&self) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Reads AMD direct CPU temperature target (`80..=120 °C`).
    fn read_tcc_target_temp_amd(&self) -> Result<u8, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Sets AMD direct CPU temperature target (`80..=120 °C`).
    fn set_tcc_target_temp_amd(&self, _temp_c: u8) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Runs EC activation handshake and returns whether activation succeeded.
    fn activate_ec_handshake(&self, _activation_ack: bool) -> Result<bool, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Re-applies volatile EC battery/Type-C state after resume or adapter change.
    fn reapply_volatile_ec_state(
        &self,
        _charging_profile: Option<&str>,
        _charge_end_threshold: Option<u8>,
        _type_c_priority: Option<TypeCPowerPriority>,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }

    /// Reads extended read-only EC diagnostic telemetry.
    fn read_extended_ec_telemetry(&self) -> Result<EcDiagnosticsTelemetry, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_MSG))
    }
}
