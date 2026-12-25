// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean `Schema v2` domain model — single source of truth for UCC v1.3+.
//!
//! Principles:
//! - CPU policy lives exclusively in [`ProfileV2::cpu`].
//! - PCI/USB peripheral policies live in [`ConfigV2::device_policies`].
//! - Fan curves use strict bounded types: [`EcFanCurve16`] (`1..=16` pts for
//!   EC `RamFan 1.5`) and [`SoftwareFanCurve`] / [`SoftwarePumpCurve`]
//!   (`1..=64` pts for BLE water cooler `LCT22002`).
//! - Zero `use_*` flags, zero `-1`/`-2` sentinels, zero `serde_json::Value`.

pub mod dto;
pub mod fan;
pub mod profile;
mod raw_de;

#[cfg(test)]
mod tests;

pub use dto::*;
pub use fan::*;
pub use profile::*;

use crate::charging::{validate_charging_thresholds, ChargeType};
use crate::settings::{
    DEFAULT_LIGHTBAR_POWER_LIMIT_PERCENT, MAX_LIGHTBAR_POWER_LIMIT_PERCENT,
    MIN_LIGHTBAR_POWER_LIMIT_PERCENT,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Current canonical schema version for `ConfigV2`.
pub const SCHEMA_VERSION_V2: u32 = 2;

pub(crate) use dto::validate_display_text;

macro_rules! id_newtype {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(
            Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Default,
        )]
        #[serde(transparent)]
        pub struct $name(pub String);
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                validate_display_text(stringify!($name), &raw, 128, false)
                    .map_err(serde::de::Error::custom)?;
                Ok(Self(raw))
            }
        }
        impl $name {
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
            pub fn is_empty(&self) -> bool {
                self.0.trim().is_empty()
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_string())
            }
        }
        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }
    };
}

id_newtype!(ProfileId, "Canonical identifier for a [`ProfileV2`].");
id_newtype!(FanPresetId, "Canonical identifier for a [`FanPresetV2`].");
id_newtype!(
    DevicePolicyId,
    "Canonical identifier for a [`DevicePolicyV2`]."
);
id_newtype!(
    KeyboardPresetId,
    "Canonical identifier for a keyboard lighting preset."
);

/// Canonical power source / cooling attachment slot for automatic routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerSlot {
    Ac,
    TypeC,
    Battery,
    WaterCooler,
}

impl PowerSlot {
    pub const ALL: [Self; 4] = [Self::Ac, Self::TypeC, Self::Battery, Self::WaterCooler];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ac => "ac",
            Self::TypeC => "type_c",
            Self::Battery => "battery",
            Self::WaterCooler => "water_cooler",
        }
    }
}

/// Maps each [`PowerSlot`] to its active profile and default device policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PowerRoutingV2 {
    #[serde(default)]
    pub state_map: BTreeMap<PowerSlot, ProfileId>,
    #[serde(default)]
    pub device_policy_map: BTreeMap<PowerSlot, DevicePolicyId>,
    #[serde(default)]
    pub manual_slot_override: Option<PowerSlot>,
}

/// USB Type-C power delivery priority (`0x07CC BIT(7)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeCPowerPriority {
    Charging,
    Performance,
}

/// Battery charging and power-delivery configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(try_from = "raw_de::RawChargingConfigV2")]
pub struct ChargingConfigV2 {
    #[serde(default)]
    pub start_threshold_pct: Option<u8>,
    #[serde(default)]
    pub end_threshold_pct: Option<u8>,
    #[serde(default)]
    pub charge_type: Option<ChargeType>,
    #[serde(default)]
    pub type_c_power_priority: Option<TypeCPowerPriority>,
    #[serde(default)]
    pub storage_drain_default_target_pct: Option<u8>,
}

impl ChargingConfigV2 {
    pub fn validate(&self) -> Result<(), String> {
        validate_charging_thresholds(self.start_threshold_pct, self.end_threshold_pct)
            .map_err(|e| e.to_string())?;
        if let Some(target) = self.storage_drain_default_target_pct {
            if !(20..=100).contains(&target) {
                return Err(format!(
                    "storage_drain_default_target_pct must be in 20..=100, got {target}"
                ));
            }
        }
        Ok(())
    }
}

/// Battery-mode RGB lightbar state (`0x07E2..=0x07E5`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Default)]
pub struct LightbarBatteryStateV2 {
    pub enabled: bool,
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

impl LightbarBatteryStateV2 {
    pub fn validate(self) -> Result<(), String> {
        if self.red > 200 || self.green > 200 || self.blue > 200 {
            return Err(format!(
                "lightbar_battery RGB channels must be in 0..=200, got ({}, {}, {})",
                self.red, self.green, self.blue
            ));
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for LightbarBatteryStateV2 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            enabled: bool,
            red: u8,
            green: u8,
            blue: u8,
        }
        let r = Raw::deserialize(deserializer)?;
        let s = Self {
            enabled: r.enabled,
            red: r.red,
            green: r.green,
            blue: r.blue,
        };
        s.validate().map_err(serde::de::Error::custom)?;
        Ok(s)
    }
}

/// Chassis hardware toggles and EC behavioral settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "raw_de::RawHardwareConfigV2")]
pub struct HardwareConfigV2 {
    #[serde(default)]
    pub ac_auto_boot: Option<bool>,
    #[serde(default)]
    pub touchpad_enabled: Option<bool>,
    #[serde(default)]
    pub fn_lock: Option<bool>,
    #[serde(default)]
    pub win_lock: Option<bool>,
    #[serde(default)]
    pub usb_sleep_charging: Option<bool>,
    #[serde(default = "default_lightbar_power_limit")]
    pub lightbar_power_limit_pct: u8,
    #[serde(default)]
    pub lightbar_battery: Option<LightbarBatteryStateV2>,
    #[serde(default = "default_true")]
    pub ec_handshake_enabled: bool,
    #[serde(default = "default_true")]
    pub reapply_volatile_ec_on_resume: bool,
}

pub(super) const fn default_lightbar_power_limit() -> u8 {
    DEFAULT_LIGHTBAR_POWER_LIMIT_PERCENT
}

pub(super) const fn default_true() -> bool {
    true
}

impl Default for HardwareConfigV2 {
    fn default() -> Self {
        Self {
            ac_auto_boot: None,
            touchpad_enabled: None,
            fn_lock: None,
            win_lock: None,
            usb_sleep_charging: None,
            lightbar_power_limit_pct: DEFAULT_LIGHTBAR_POWER_LIMIT_PERCENT,
            lightbar_battery: None,
            ec_handshake_enabled: true,
            reapply_volatile_ec_on_resume: true,
        }
    }
}

impl HardwareConfigV2 {
    pub fn validate(&self) -> Result<(), String> {
        if !(MIN_LIGHTBAR_POWER_LIMIT_PERCENT..=MAX_LIGHTBAR_POWER_LIMIT_PERCENT)
            .contains(&self.lightbar_power_limit_pct)
        {
            return Err(format!(
                "lightbar_power_limit_pct must be in {}..={}, got {}",
                MIN_LIGHTBAR_POWER_LIMIT_PERCENT,
                MAX_LIGHTBAR_POWER_LIMIT_PERCENT,
                self.lightbar_power_limit_pct
            ));
        }
        if let Some(lb) = self.lightbar_battery {
            lb.validate()?;
        }
        Ok(())
    }
}

/// Supported WMI hardware hotkey identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyId {
    FnF2,
    FnF4,
    FnF6,
    FnF7,
    Camera,
    FanBoost,
    ModeButton,
}

/// Supported actions for remappable WMI hotkeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyAction {
    #[default]
    Default,
    Firmware,
    Disabled,
    LockScreen,
    CycleProfiles,
    ToggleCustomMax,
    ToggleWebcam,
    ToggleWinLock,
    EmitKeyF13,
    EmitKeyF14,
    EmitKeyF15,
    EmitKeyF16,
    EmitKeyF17,
    EmitKeyF18,
    EmitKeyF19,
    EmitKeyF20,
}

/// Per-hotkey remapping table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HotkeyConfigV2 {
    #[serde(default)]
    pub bindings: BTreeMap<HotkeyId, HotkeyAction>,
}

/// Lightweight UI preference flags persisted with `ConfigV2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UiPreferencesV2 {
    #[serde(default)]
    pub start_minimized: bool,
    #[serde(default)]
    pub refresh_rate_notifications: bool,
}

/// Root `Schema v2` configuration structure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "raw_de::RawConfigV2")]
pub struct ConfigV2 {
    pub schema_version: u32,
    #[serde(default)]
    pub profiles: BTreeMap<ProfileId, ProfileV2>,
    #[serde(default)]
    pub fan_presets: BTreeMap<FanPresetId, FanPresetV2>,
    #[serde(default)]
    pub power_routing: PowerRoutingV2,
    #[serde(default)]
    pub device_policies: BTreeMap<DevicePolicyId, DevicePolicyV2>,
    #[serde(default)]
    pub charging: ChargingConfigV2,
    #[serde(default)]
    pub hardware: HardwareConfigV2,
    #[serde(default)]
    pub hotkeys: HotkeyConfigV2,
    #[serde(default)]
    pub ui: UiPreferencesV2,
}

impl ConfigV2 {
    /// Builds the clean default `Schema v2` configuration.
    ///
    /// Note: `PowerSlot::Battery` is explicitly routed to `quiet` (not High Performance).
    pub fn default_v2() -> Self {
        let quiet_fan_id = FanPresetId::new("quiet");
        let balanced_fan_id = FanPresetId::new("balanced");
        let perf_fan_id = FanPresetId::new("performance");

        let mut fan_presets = BTreeMap::new();
        fan_presets.insert(quiet_fan_id.clone(), FanPresetV2::default_quiet());
        fan_presets.insert(balanced_fan_id.clone(), FanPresetV2::default_balanced());
        fan_presets.insert(perf_fan_id.clone(), FanPresetV2::default_performance());

        let quiet_id = ProfileId::new("quiet");
        let balanced_id = ProfileId::new("balanced");
        let perf_id = ProfileId::new("performance");

        let mut profiles = BTreeMap::new();
        profiles.insert(
            quiet_id.clone(),
            ProfileV2::default_builtin(quiet_id.clone(), "Quiet", quiet_fan_id),
        );
        profiles.insert(
            balanced_id.clone(),
            ProfileV2::default_builtin(balanced_id.clone(), "Balanced", balanced_fan_id),
        );
        profiles.insert(
            perf_id.clone(),
            ProfileV2::default_builtin(perf_id.clone(), "Performance", perf_fan_id),
        );

        let default_policy_id = DevicePolicyId::new("default");
        let mut device_policies = BTreeMap::new();
        device_policies.insert(
            default_policy_id.clone(),
            DevicePolicyV2 {
                id: default_policy_id.clone(),
                name: "Default".to_string(),
                rules: Vec::new(),
            },
        );

        let mut state_map = BTreeMap::new();
        state_map.insert(PowerSlot::Ac, balanced_id.clone());
        state_map.insert(PowerSlot::TypeC, balanced_id);
        state_map.insert(PowerSlot::Battery, quiet_id);
        state_map.insert(PowerSlot::WaterCooler, perf_id);

        let mut device_policy_map = BTreeMap::new();
        for slot in PowerSlot::ALL {
            device_policy_map.insert(slot, default_policy_id.clone());
        }

        Self {
            schema_version: SCHEMA_VERSION_V2,
            profiles,
            fan_presets,
            power_routing: PowerRoutingV2 {
                state_map,
                device_policy_map,
                manual_slot_override: None,
            },
            device_policies,
            charging: ChargingConfigV2::default(),
            hardware: HardwareConfigV2::default(),
            hotkeys: HotkeyConfigV2::default(),
            ui: UiPreferencesV2::default(),
        }
    }

    /// Validates all schema invariants and cross-references.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != SCHEMA_VERSION_V2 {
            return Err(format!(
                "unsupported schema_version: expected {SCHEMA_VERSION_V2}, got {}",
                self.schema_version
            ));
        }
        if self.profiles.is_empty() {
            return Err("profiles must not be empty".to_string());
        }

        for (key, preset) in &self.fan_presets {
            if key.is_empty() || key != &preset.id {
                return Err(format!(
                    "fan preset key '{key}' does not match preset id '{}'",
                    preset.id
                ));
            }
            preset.validate()?;
        }

        for (key, policy) in &self.device_policies {
            if key.is_empty() || key != &policy.id {
                return Err(format!(
                    "device policy key '{key}' does not match policy id '{}'",
                    policy.id
                ));
            }
            policy.validate()?;
        }

        for (key, profile) in &self.profiles {
            if key.is_empty() || key != &profile.id {
                return Err(format!(
                    "profile key '{key}' does not match profile id '{}'",
                    profile.id
                ));
            }
            profile.validate()?;
            if let FanBinding::Preset(ref preset_id) = profile.fan {
                if !self.fan_presets.contains_key(preset_id) {
                    return Err(format!(
                        "profile '{key}' references missing fan preset '{preset_id}'"
                    ));
                }
            }
            if let Some(ref policy_id) = profile.device_policy_override {
                if !self.device_policies.contains_key(policy_id) {
                    return Err(format!(
                        "profile '{key}' references missing device policy '{policy_id}'"
                    ));
                }
            }
        }

        for (slot, profile_id) in &self.power_routing.state_map {
            if !self.profiles.contains_key(profile_id) {
                return Err(format!(
                    "power_routing.state_map[{}] references missing profile '{profile_id}'",
                    slot.as_str()
                ));
            }
        }
        for (slot, policy_id) in &self.power_routing.device_policy_map {
            if !self.device_policies.contains_key(policy_id) {
                return Err(format!(
                    "power_routing.device_policy_map[{}] references missing device policy '{policy_id}'",
                    slot.as_str()
                ));
            }
        }

        self.charging.validate()?;
        self.hardware.validate()?;
        Ok(())
    }
}
