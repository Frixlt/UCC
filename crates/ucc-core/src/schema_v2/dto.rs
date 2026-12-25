// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly typed IPC / D-Bus v2 DTOs and event envelopes.

use super::fan::{FanPresetV2, FanSwitchSpeedV2};
use super::profile::{LeaseV2, ProfileV2};
use super::{
    ChargingConfigV2, FanPresetId, HardwareConfigV2, HotkeyConfigV2, LightbarBatteryStateV2,
    PowerRoutingV2, PowerSlot, ProfileId, TypeCPowerPriority, UiPreferencesV2, SCHEMA_VERSION_V2,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Factory EC power preset triplet (`PL1`/`PL2`/`PL4`, W) + optional D-state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactoryPowerPresetDto {
    pub pl1_w: u16,
    pub pl2_w: u16,
    pub pl4_w: u16,
    pub dstate: u8,
}

/// Extended read-only EC diagnostic telemetry snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EcExtendedTelemetryDto {
    pub ec_run_state: Option<u8>,
    pub cpu_vrm_current_limit_a: Option<u8>,
    pub cpu_vrm_current_max_a: Option<u8>,
    pub ssd_temp_c: Option<u8>,
    pub gpu_dstate: Option<u8>,
    pub factory_tau_sec: Option<u8>,
    pub factory_gaming: Option<FactoryPowerPresetDto>,
    pub factory_office: Option<FactoryPowerPresetDto>,
    pub factory_turbo: Option<FactoryPowerPresetDto>,
    pub factory_tcc_gaming_raw: Option<u8>,
    pub factory_tcc_office_raw: Option<u8>,
    pub factory_tcc_turbo_raw: Option<u8>,
}

/// Current state of EC extended feature flags and toggles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EcFeaturesStatusDto {
    pub has_discrete_gpu_ec: Option<bool>,
    pub ac_auto_boot: Option<bool>,
    pub type_c_power_priority: Option<TypeCPowerPriority>,
    pub fan_switch_speed: Option<FanSwitchSpeedV2>,
    pub lightbar_battery: Option<LightbarBatteryStateV2>,
    pub touchpad_enabled: Option<bool>,
    pub storage_drain_remaining_minutes: Option<u16>,
    pub storage_drain_target_pct: Option<u8>,
    pub turbo_0x1a_enabled: Option<bool>,
    pub amd_tcc_target_c: Option<u8>,
}

/// Unified state snapshot returned by `GetStateSnapshot()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "super::raw_de::RawStateSnapshotV2Dto")]
pub struct StateSnapshotV2Dto {
    pub schema_version: u32,
    pub revision: u64,
    pub active_profile_id: ProfileId,
    pub effective_power_slot: PowerSlot,
    pub profiles: BTreeMap<ProfileId, ProfileV2>,
    pub state_map: BTreeMap<PowerSlot, ProfileId>,
    pub fan_presets: BTreeMap<FanPresetId, FanPresetV2>,
    #[serde(default)]
    pub leases: Vec<LeaseV2>,
    #[serde(default)]
    pub ec_features: EcFeaturesStatusDto,
    #[serde(default)]
    pub ec_telemetry: EcExtendedTelemetryDto,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl StateSnapshotV2Dto {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != SCHEMA_VERSION_V2 {
            return Err(format!(
                "unsupported schema_version: expected {SCHEMA_VERSION_V2}, got {}",
                self.schema_version
            ));
        }
        validate_display_text(
            "active_profile_id",
            self.active_profile_id.as_str(),
            128,
            false,
        )?;
        if self.profiles.is_empty() {
            return Err("snapshot profiles must not be empty".to_string());
        }
        if !self.profiles.contains_key(&self.active_profile_id) {
            return Err(format!(
                "active_profile_id '{}' is missing from snapshot profiles",
                self.active_profile_id
            ));
        }
        for (key, preset) in &self.fan_presets {
            if key.is_empty() || key != &preset.id {
                return Err(format!(
                    "snapshot fan preset key '{key}' does not match preset id '{}'",
                    preset.id
                ));
            }
            preset.validate()?;
        }
        for (key, profile) in &self.profiles {
            if key.is_empty() || key != &profile.id {
                return Err(format!(
                    "snapshot profile key '{key}' does not match profile id '{}'",
                    profile.id
                ));
            }
            profile.validate()?;
        }
        for (slot, profile_id) in &self.state_map {
            if !self.profiles.contains_key(profile_id) {
                return Err(format!(
                    "snapshot state_map[{}] references missing profile '{profile_id}'",
                    slot.as_str()
                ));
            }
        }
        for lease in &self.leases {
            lease.validate()?;
        }
        for cap in &self.capabilities {
            validate_display_text("capability", cap, 128, false)?;
        }
        Ok(())
    }
}

/// Transactional configuration patch passed to `ApplyConfigV2(patch)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(try_from = "super::raw_de::RawConfigPatchV2Dto")]
pub struct ConfigPatchV2Dto {
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub power_routing: Option<PowerRoutingV2>,
    #[serde(default)]
    pub charging: Option<ChargingConfigV2>,
    #[serde(default)]
    pub hardware: Option<HardwareConfigV2>,
    #[serde(default)]
    pub hotkeys: Option<HotkeyConfigV2>,
    #[serde(default)]
    pub ui: Option<UiPreferencesV2>,
    #[serde(default)]
    pub upsert_profiles: Vec<ProfileV2>,
    #[serde(default)]
    pub delete_profiles: Vec<ProfileId>,
    #[serde(default)]
    pub upsert_fan_presets: Vec<FanPresetV2>,
    #[serde(default)]
    pub delete_fan_presets: Vec<FanPresetId>,
}

impl ConfigPatchV2Dto {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref charging) = self.charging {
            charging.validate()?;
        }
        if let Some(ref hardware) = self.hardware {
            hardware.validate()?;
        }
        for profile in &self.upsert_profiles {
            profile.validate()?;
        }
        for id in &self.delete_profiles {
            validate_display_text("delete_profiles id", id.as_str(), 128, false)?;
        }
        for preset in &self.upsert_fan_presets {
            preset.validate()?;
        }
        for id in &self.delete_fan_presets {
            validate_display_text("delete_fan_presets id", id.as_str(), 128, false)?;
        }
        Ok(())
    }
}

/// Ordered event envelope delivered over IPC/D-Bus `EventStream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "super::raw_de::RawEventEnvelopeV2")]
pub struct EventEnvelopeV2 {
    pub event_seq: u64,
    pub timestamp_unix_ms: u64,
    pub event: SystemEventV2,
}

impl EventEnvelopeV2 {
    pub fn validate(&self) -> Result<(), String> {
        self.event.validate()
    }
}

/// Domain events emitted by `uccd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "payload",
    rename_all = "snake_case",
    try_from = "super::raw_de::RawSystemEventV2"
)]
pub enum SystemEventV2 {
    SnapshotInvalidated {
        revision: u64,
    },
    ActiveProfileChanged {
        profile_id: ProfileId,
        slot: PowerSlot,
    },
    PowerSlotChanged {
        slot: PowerSlot,
    },
    LeaseUpdated {
        lease_id: String,
    },
    LeaseReleased {
        lease_id: String,
    },
    EcFeaturesChanged,
    SystemResumed,
}

impl SystemEventV2 {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::ActiveProfileChanged { profile_id, .. } => {
                validate_display_text("event profile_id", profile_id.as_str(), 128, false)
            }
            Self::LeaseUpdated { lease_id } | Self::LeaseReleased { lease_id } => {
                validate_display_text("event lease_id", lease_id, 128, false)
            }
            Self::SnapshotInvalidated { .. }
            | Self::PowerSlotChanged { .. }
            | Self::EcFeaturesChanged
            | Self::SystemResumed => Ok(()),
        }
    }
}

/// Validates free-form display/label text for byte length and control characters.
pub(crate) fn validate_display_text(
    label: &str,
    value: &str,
    max_bytes: usize,
    allow_empty: bool,
) -> Result<(), String> {
    if !allow_empty && value.trim().is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.len() > max_bytes {
        return Err(format!("{label} exceeds max length of {max_bytes} bytes"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{label} must not contain control characters"));
    }
    Ok(())
}
