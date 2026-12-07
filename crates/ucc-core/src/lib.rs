// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure domain model for UCC (Universal Control Center / Frixit Control Center).
//!
//! Provides core domain entities, validation invariants, fan curve calculations,
//! power policy state machines, and CPU/charging/lighting configuration types.

#![forbid(unsafe_code)]

pub mod charging;
pub mod clock;
pub mod cooling;
pub use cooling::ThermalSafetyPolicy;
pub mod cpu;
pub mod dto;
pub mod error;
pub mod execution;
pub mod fan;
pub mod led;
pub mod power;
pub mod profile;
pub mod settings;

// Re-exports for convenient access
pub use charging::{ChargeType, ChargingPolicy};
pub use cooling::{FanControlLogic, FanLogicType, TemperatureFilter, TemporaryFanCurves};
pub use cpu::{CpuLimits, ProfileCpu};
pub use dto::{
    LegacyAppPowerRequestDto, LegacyCpuDto, LegacyDisplayDto, LegacyFanDataDto, LegacyFanDto,
    LegacyFanPointDto, LegacyKeyboardDto, LegacyMetricDataDto, LegacyOdmPowerLimitsDto,
    LegacyOdmProfileDto, LegacyPowerPolicyStatusDto, LegacyProfileDto, LegacySettingsDto,
    LegacyWebcamDto,
};
pub use error::{CoreError, ValidationError};
pub use fan::{
    get_pump_speed_for_temp, pump_speed_to_voltage, voltage_to_pump_speed, FanCurve, FanPoint,
    FanProfile, PumpPoint, PumpVoltage,
};
pub use led::{KeyboardBacklightState, LedSettings};
pub use power::{
    AppPowerRequest, ManualPowerMode, PolicyDecision, PolicyStateDecision, PowerMode, PowerPolicy,
    ProfileState,
};
pub use profile::{
    ProfileDisplay, ProfileFanControl, ProfileKeyboard, ProfileLidLighting, ProfileWebcam,
    UccProfile,
};
pub use settings::{
    default_mode_btn, ExperimentalSettings, VALID_HOTKEY_ACTIONS, VALID_HOTKEY_IDS,
    VALID_MODE_BUTTON_ACTIONS,
};
