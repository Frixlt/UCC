// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed `CoreCommand`, `ActionPayload`, `ActionRequest`/`ActionEnvelope`, `ActionOutcome`,
//! and centralized `required_privilege` / `profile_requires_manage_hardware` (`M16 §2.1`, `ADR-12`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::lease::{LeaseResource, LeaseScope, LeaseSpec, SessionIdentity};
use crate::privilege::{AuthContext, PrivilegeLevel};
use crate::version::{ContractVersion, CONTRACT_VERSION};

/// Maximum wire size of an `ActionRequest` JSON payload (256 KiB, `M16 §2.1`).
pub const MAX_ACTION_REQUEST_BYTES: usize = 256 * 1024;

/// Maximum JSON nesting depth accepted for `ActionRequest` (`M16 §2.1`).
pub const MAX_ACTION_JSON_DEPTH: usize = 16;

/// Maximum ASCII byte length of `idempotency_key` (`M16 §2.1`).
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// Maximum client-specified `deadline_ms` (`1..=30_000 ms`, `M16 §2.1`).
pub const MAX_ACTION_DEADLINE_MS: u64 = 30_000;

/// Maximum number of entries in `CoreCommand::SetBatchStateMap` (`C06`).
pub const MAX_BATCH_STATE_MAP_ENTRIES: usize = 256;

/// Maximum byte length of identifier strings in `CoreCommand` (`C06`).
pub const MAX_IDENTIFIER_LEN: usize = 256;

/// Maximum safe pump speed level in water-cooler pump tables (codes > 3 map to V12).
pub const MAX_SAFE_PUMP_TABLE_SPEED: i64 = 3;

/// Single-pass bounded JSON depth scanner executed BEFORE `serde_json::from_str` (`M16 §2.1`, `C06`).
pub fn check_json_depth(raw: &str, max_depth: usize) -> Result<(), ActionError> {
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    for b in raw.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                if depth >= max_depth {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!("JSON nesting depth exceeds maximum {max_depth}"),
                    ));
                }
                depth += 1;
            }
            b'}' | b']' => {
                if depth == 0 {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        "Unmatched closing bracket in JSON",
                    ));
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    if in_string || depth != 0 {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            "Unterminated string or bracket in JSON",
        ));
    }
    Ok(())
}

fn check_value_depth(val: &Value, max_depth: usize, current: usize) -> Result<(), ActionError> {
    if current > max_depth {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("JSON value nesting depth exceeds maximum {max_depth}"),
        ));
    }
    match val {
        Value::Array(arr) => {
            if current + 1 > max_depth {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    format!("JSON value nesting depth exceeds maximum {max_depth}"),
                ));
            }
            for item in arr {
                check_value_depth(item, max_depth, current + 1)?;
            }
        }
        Value::Object(map) => {
            if current + 1 > max_depth {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    format!("JSON value nesting depth exceeds maximum {max_depth}"),
                ));
            }
            for v in map.values() {
                check_value_depth(v, max_depth, current + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Forbidden manual water-cooler pump voltage code (`V12` is banned across all interfaces).
pub const FORBIDDEN_PUMP_VOLTAGE_CODE: i32 = 1;

/// Returns `true` iff `code` is an allowed manual water-cooler pump voltage code (`0, 2, 3, 4`).
#[must_use]
pub const fn is_valid_pump_voltage_code(code: i32) -> bool {
    matches!(code, 0 | 2 | 3 | 4)
}

/// Validates a manual water-cooler pump voltage code, rejecting `1` (`V12`) and unknown codes.
pub fn validate_pump_voltage_code(code: i32) -> Result<(), String> {
    if code == FORBIDDEN_PUMP_VOLTAGE_CODE {
        return Err(
            "pump voltage code 1 (V12) is forbidden; valid manual codes are 0, 2, 3, 4".to_string(),
        );
    }
    if !is_valid_pump_voltage_code(code) {
        return Err(format!(
            "invalid pump voltage code {code}; valid manual codes are 0, 2, 3, 4"
        ));
    }
    Ok(())
}

/// Stable action identifier (e.g. `"core.profile.set_active"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ActionId(pub String);

impl ActionId {
    /// Creates a new `ActionId`.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the underlying string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Strongly typed built-in core commands handled by `ucc-daemon-core` (`M16 §2.1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum CoreCommand {
    SetActiveProfile {
        profile_id: String,
    },
    ApplyProfile {
        profile_json: String,
    },
    SetTempProfile {
        profile_id: String,
    },
    ClearTempProfile,
    AddCustomProfile {
        profile_json: String,
    },
    SaveCustomProfile {
        profile_json: String,
    },
    UpdateCustomProfile {
        profile_json: String,
    },
    DeleteCustomProfile {
        profile_id: String,
    },
    SetManualPowerMode {
        mode: String,
    },
    SetStateMap {
        state_key: String,
        profile_id: String,
    },
    SetBatchStateMap {
        entries: Vec<(String, String)>,
    },
    SetModeButtonAction {
        action: String,
    },
    ApplyFanProfiles {
        fan_profiles_json: String,
    },
    RevertFanProfiles,
    SetNvidiaPowerOffset {
        offset_watts: i32,
    },
    SetDisplayBrightness {
        percent: u8,
    },
    SetWebcam {
        enabled: bool,
    },
    SetFnLockStatus {
        enabled: bool,
    },
    SetMuxBootMode {
        mode: u8,
    },
    SetChargeThresholds {
        start_percent: u8,
        end_percent: u8,
    },
    SetChargeProfile {
        profile: String,
    },
    SetPowerDeviceSettings {
        settings_json: String,
    },
    SetKeyboardBacklightStates {
        states_json: String,
    },
    SetLightbarSettings {
        settings_json: String,
    },
    SetWaterCoolerFanSpeed {
        percent: u8,
    },
    SetWaterCoolerPumpVoltage {
        voltage_code: i32,
    },
    SetWaterCoolerAutoControl {
        enabled: bool,
    },
    EnableWaterCooler {
        enabled: bool,
    },
    SetSensorDataCollectionStatus {
        enabled: bool,
    },
    AcquireLease {
        resource: LeaseResource,
        scope: LeaseScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
        payload: Value,
    },
    ReleaseLease {
        lease_id: u64,
    },
    RegisterPowerRequest {
        app_id: String,
        mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
    },
    UnregisterPowerRequest {
        app_id: String,
    },
    /// Reserved placeholder verifying `ManagePlugins` fail-closed policy in v1.1/v1.2.
    ManagePluginReserved {
        plugin_id: String,
    },
}

/// Wire wrapper around `CoreCommand` (`#[serde(tag = "kind")]`, `M16 §2.1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionPayload {
    Core(CoreCommand),
}

impl CoreCommand {
    /// Static canonical action identifier string for this command.
    #[must_use]
    pub const fn action_id_str(&self) -> &'static str {
        match self {
            CoreCommand::SetActiveProfile { .. } => "core.profile.set_active",
            CoreCommand::ApplyProfile { .. } => "core.profile.apply",
            CoreCommand::SetTempProfile { .. } => "core.profile.set_temp",
            CoreCommand::ClearTempProfile => "core.profile.clear_temp",
            CoreCommand::AddCustomProfile { .. } => "core.profile.add_custom",
            CoreCommand::SaveCustomProfile { .. } => "core.profile.save_custom",
            CoreCommand::UpdateCustomProfile { .. } => "core.profile.update_custom",
            CoreCommand::DeleteCustomProfile { .. } => "core.profile.delete_custom",
            CoreCommand::SetManualPowerMode { .. } => "core.power.set_manual_mode",
            CoreCommand::SetStateMap { .. } => "core.profile.set_state_map",
            CoreCommand::SetBatchStateMap { .. } => "core.profile.set_batch_state_map",
            CoreCommand::SetModeButtonAction { .. } => "core.settings.set_mode_button_action",
            CoreCommand::ApplyFanProfiles { .. } => "core.cooling.apply_fan_profiles",
            CoreCommand::RevertFanProfiles => "core.cooling.revert_fan_profiles",
            CoreCommand::SetNvidiaPowerOffset { .. } => "core.gpu.set_nvidia_power_offset",
            CoreCommand::SetDisplayBrightness { .. } => "core.display.set_brightness",
            CoreCommand::SetWebcam { .. } => "core.display.set_webcam",
            CoreCommand::SetFnLockStatus { .. } => "core.display.set_fn_lock",
            CoreCommand::SetMuxBootMode { .. } => "core.display.set_mux_boot_mode",
            CoreCommand::SetChargeThresholds { .. } => "core.power.set_charge_thresholds",
            CoreCommand::SetChargeProfile { .. } => "core.power.set_charge_profile",
            CoreCommand::SetPowerDeviceSettings { .. } => "core.power.set_device_settings",
            CoreCommand::SetKeyboardBacklightStates { .. } => "core.lighting.set_keyboard",
            CoreCommand::SetLightbarSettings { .. } => "core.lighting.set_lightbar",
            CoreCommand::SetWaterCoolerFanSpeed { .. } => "core.cooling.set_wc_fan_speed",
            CoreCommand::SetWaterCoolerPumpVoltage { .. } => "core.cooling.set_wc_pump_voltage",
            CoreCommand::SetWaterCoolerAutoControl { .. } => "core.cooling.set_wc_auto_control",
            CoreCommand::EnableWaterCooler { .. } => "core.cooling.enable_wc",
            CoreCommand::SetSensorDataCollectionStatus { .. } => "core.telemetry.set_collection",
            CoreCommand::AcquireLease { .. } => "core.lease.acquire",
            CoreCommand::ReleaseLease { .. } => "core.lease.release",
            CoreCommand::RegisterPowerRequest { .. } => "core.power.register_request",
            CoreCommand::UnregisterPowerRequest { .. } => "core.power.unregister_request",
            CoreCommand::ManagePluginReserved { .. } => "plugin.manage",
        }
    }
}

impl ActionPayload {
    /// Static canonical action identifier string (`request.id.as_str() == payload.action_id_str()`).
    #[must_use]
    pub const fn action_id_str(&self) -> &'static str {
        match self {
            Self::Core(cmd) => cmd.action_id_str(),
        }
    }

    /// Canonical `ActionId` corresponding to this payload (`request.id == payload.action_id()`).
    #[must_use]
    pub fn action_id(&self) -> ActionId {
        ActionId::new(self.action_id_str())
    }

    /// Single source of truth for required `PrivilegeLevel` (`M16 §2.1`).
    ///
    /// Dynamically elevates `ApplyProfile` / `Add|Save|UpdateCustomProfile` to
    /// `PrivilegeLevel::ManageHardware` whenever any of the 8 privileged hardware
    /// profile checks trigger.
    #[must_use]
    pub fn required_privilege(&self) -> PrivilegeLevel {
        match self {
            Self::Core(cmd) => match cmd {
                CoreCommand::ApplyProfile { profile_json }
                | CoreCommand::AddCustomProfile { profile_json }
                | CoreCommand::SaveCustomProfile { profile_json }
                | CoreCommand::UpdateCustomProfile { profile_json } => {
                    if profile_requires_manage_hardware(profile_json) {
                        PrivilegeLevel::ManageHardware
                    } else {
                        PrivilegeLevel::Control
                    }
                }
                CoreCommand::ApplyFanProfiles { fan_profiles_json } => {
                    if fan_profile_requires_manage_hardware(fan_profiles_json) {
                        PrivilegeLevel::ManageHardware
                    } else {
                        PrivilegeLevel::Control
                    }
                }
                CoreCommand::AcquireLease {
                    resource, payload, ..
                } => match resource {
                    LeaseResource::TempFanCurves => {
                        if temp_fan_curves_payload_requires_manage_hardware(payload) {
                            PrivilegeLevel::ManageHardware
                        } else {
                            PrivilegeLevel::Control
                        }
                    }
                    LeaseResource::TempProfile => {
                        if temp_profile_payload_requires_manage_hardware(payload) {
                            PrivilegeLevel::ManageHardware
                        } else {
                            PrivilegeLevel::Control
                        }
                    }
                    LeaseResource::PowerInhibit => PrivilegeLevel::Control,
                    LeaseResource::Custom(_) => PrivilegeLevel::ManageHardware,
                },
                CoreCommand::SetNvidiaPowerOffset { .. }
                | CoreCommand::SetMuxBootMode { .. }
                | CoreCommand::SetChargeThresholds { .. }
                | CoreCommand::SetChargeProfile { .. }
                | CoreCommand::SetModeButtonAction { .. }
                | CoreCommand::SetWaterCoolerPumpVoltage { .. }
                | CoreCommand::SetWaterCoolerAutoControl { enabled: false }
                | CoreCommand::EnableWaterCooler { enabled: false } => {
                    PrivilegeLevel::ManageHardware
                }
                CoreCommand::SetWaterCoolerFanSpeed { percent: 0 } => {
                    PrivilegeLevel::ManageHardware
                }
                CoreCommand::ManagePluginReserved { .. } => PrivilegeLevel::ManagePlugins,
                CoreCommand::SetPowerDeviceSettings { settings_json } => {
                    if validate_and_classify_power_device_settings_json(settings_json)
                        .unwrap_or(true)
                    {
                        PrivilegeLevel::ManageHardware
                    } else {
                        PrivilegeLevel::Control
                    }
                }
                CoreCommand::SetActiveProfile { .. }
                | CoreCommand::SetTempProfile { .. }
                | CoreCommand::ClearTempProfile
                | CoreCommand::DeleteCustomProfile { .. }
                | CoreCommand::SetManualPowerMode { .. }
                | CoreCommand::SetStateMap { .. }
                | CoreCommand::SetBatchStateMap { .. }
                | CoreCommand::RevertFanProfiles
                | CoreCommand::SetDisplayBrightness { .. }
                | CoreCommand::SetWebcam { .. }
                | CoreCommand::SetFnLockStatus { .. }
                | CoreCommand::SetKeyboardBacklightStates { .. }
                | CoreCommand::SetLightbarSettings { .. }
                | CoreCommand::SetWaterCoolerFanSpeed { .. }
                | CoreCommand::SetWaterCoolerAutoControl { enabled: true }
                | CoreCommand::EnableWaterCooler { enabled: true }
                | CoreCommand::SetSensorDataCollectionStatus { .. }
                | CoreCommand::ReleaseLease { .. }
                | CoreCommand::RegisterPowerRequest { .. }
                | CoreCommand::UnregisterPowerRequest { .. } => PrivilegeLevel::Control,
            },
        }
    }

    /// Returns `true` if this command is allowed in `ReadOnlyPreview` mode (`M16 §2.1`).
    #[must_use]
    pub const fn is_read_only_preview_exempt(&self) -> bool {
        false
    }

    /// Structural pre-auth validation of `CoreCommand` fields (`M16 §2.1`, `C06`).
    pub fn validate_pre_auth(&self) -> Result<(), ActionError> {
        let Self::Core(cmd) = self;
        match cmd {
            CoreCommand::SetDisplayBrightness { percent }
            | CoreCommand::SetWaterCoolerFanSpeed { percent } => {
                if *percent > 100 {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!("percent={percent} out of allowed range 0..=100"),
                    ));
                }
            }
            CoreCommand::SetChargeThresholds {
                start_percent,
                end_percent,
            } => {
                ucc_core::validate_charging_thresholds(Some(*start_percent), Some(*end_percent))
                    .map_err(|e| {
                        ActionError::non_retryable(ActionErrorCode::ValidationError, e.to_string())
                    })?;
            }
            CoreCommand::SetModeButtonAction { action } => {
                if !ucc_core::VALID_MODE_BUTTON_ACTIONS.contains(&action.as_str()) {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!(
                            "invalid mode button action `{}`",
                            truncate_for_error(action, 64)
                        ),
                    ));
                }
            }
            CoreCommand::SetBatchStateMap { entries } => {
                if entries.len() > MAX_BATCH_STATE_MAP_ENTRIES {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!(
                            "SetBatchStateMap entries {} exceeds max {MAX_BATCH_STATE_MAP_ENTRIES}",
                            entries.len()
                        ),
                    ));
                }
                for (k, v) in entries {
                    validate_identifier(k, "SetBatchStateMap key")?;
                    if !matches!(
                        k.as_str(),
                        "power_ac" | "power_type_c" | "power_bat" | "power_wc"
                    ) {
                        return Err(ActionError::non_retryable(
                            ActionErrorCode::ValidationError,
                            format!("SetBatchStateMap state_key '{k}' is not a valid power state"),
                        ));
                    }
                    // Empty string clears/unmaps the power-state binding (matches uccd set_batch_state_map).
                    if !v.is_empty() {
                        validate_identifier(v, "SetBatchStateMap value")?;
                    }
                }
            }
            CoreCommand::ApplyProfile { profile_json }
            | CoreCommand::AddCustomProfile { profile_json }
            | CoreCommand::SaveCustomProfile { profile_json }
            | CoreCommand::UpdateCustomProfile { profile_json } => {
                validate_nested_json_object_str(profile_json, "profile_json")?;
            }
            CoreCommand::ApplyFanProfiles { fan_profiles_json } => {
                validate_nested_json_object_str(fan_profiles_json, "fan_profiles_json")?;
            }
            CoreCommand::SetPowerDeviceSettings { settings_json }
            | CoreCommand::SetLightbarSettings { settings_json } => {
                validate_nested_json_str(settings_json, "settings_json")?;
            }
            CoreCommand::SetKeyboardBacklightStates { states_json } => {
                validate_nested_json_str(states_json, "states_json")?;
            }
            CoreCommand::AcquireLease {
                resource,
                ttl_ms,
                payload,
                ..
            } => {
                if let Some(ttl) = ttl_ms {
                    if *ttl == 0 || *ttl > crate::lease::MAX_LEASE_TTL_MS {
                        return Err(ActionError::non_retryable(
                            ActionErrorCode::ValidationError,
                            format!(
                                "AcquireLease ttl_ms={ttl} out of range 1..={}",
                                crate::lease::MAX_LEASE_TTL_MS
                            ),
                        ));
                    }
                }
                if let LeaseResource::Custom(name) = resource {
                    validate_identifier(name, "custom lease resource name")?;
                }
                if matches!(
                    resource,
                    LeaseResource::TempProfile | LeaseResource::TempFanCurves
                ) && !payload.is_object()
                {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!("AcquireLease({resource:?}) payload must be a JSON object"),
                    ));
                }
                if *resource == LeaseResource::TempProfile {
                    if let Some(pid_val) = payload.as_object().and_then(|m| m.get("profile_id")) {
                        let Some(s) = pid_val.as_str() else {
                            return Err(ActionError::non_retryable(
                                ActionErrorCode::ValidationError,
                                format!("AcquireLease(TempProfile) payload.profile_id must be a 1..={MAX_IDENTIFIER_LEN} byte string"),
                            ));
                        };
                        validate_identifier(s, "AcquireLease(TempProfile) payload.profile_id")?;
                    }
                    if let Some(pj_val) = payload.as_object().and_then(|m| m.get("profile_json")) {
                        let Some(raw) = pj_val.as_str() else {
                            return Err(ActionError::non_retryable(
                                ActionErrorCode::ValidationError,
                                "AcquireLease(TempProfile) payload.profile_json must be a JSON string",
                            ));
                        };
                        validate_nested_json_str(
                            raw,
                            "AcquireLease(TempProfile) payload.profile_json",
                        )?;
                        if !matches!(raw.trim_start().as_bytes().first(), Some(b'{')) {
                            return Err(ActionError::non_retryable(
                                ActionErrorCode::ValidationError,
                                "AcquireLease(TempProfile) payload.profile_json must be a JSON object",
                            ));
                        }
                    }
                }
                if *resource == LeaseResource::TempFanCurves {
                    if let Some(fp_val) =
                        payload.as_object().and_then(|m| m.get("fan_profiles_json"))
                    {
                        let Some(raw) = fp_val.as_str() else {
                            return Err(ActionError::non_retryable(
                                ActionErrorCode::ValidationError,
                                "AcquireLease(TempFanCurves) payload.fan_profiles_json must be a JSON string",
                            ));
                        };
                        validate_nested_json_str(
                            raw,
                            "AcquireLease(TempFanCurves) payload.fan_profiles_json",
                        )?;
                        if !matches!(raw.trim_start().as_bytes().first(), Some(b'{')) {
                            return Err(ActionError::non_retryable(
                                ActionErrorCode::ValidationError,
                                "AcquireLease(TempFanCurves) payload.fan_profiles_json must be a JSON object",
                            ));
                        }
                    }
                }
                check_value_depth(payload, MAX_ACTION_JSON_DEPTH, 0)?;
            }
            CoreCommand::RegisterPowerRequest {
                app_id,
                mode,
                ttl_ms,
            } => {
                validate_identifier_with_max_len(app_id, "app_id", 128)?;
                if !matches!(mode.as_str(), "" | "ac" | "type_c" | "bat") {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!(
                            "RegisterPowerRequest mode '{}' must be '', 'ac', 'type_c', or 'bat'",
                            truncate_for_error(mode, 64)
                        ),
                    ));
                }
                if let Some(ttl) = ttl_ms {
                    if *ttl == 0 || *ttl > crate::lease::MAX_LEASE_TTL_MS {
                        return Err(ActionError::non_retryable(
                            ActionErrorCode::ValidationError,
                            format!(
                                "RegisterPowerRequest ttl_ms={ttl} out of range 1..={}",
                                crate::lease::MAX_LEASE_TTL_MS
                            ),
                        ));
                    }
                }
            }
            CoreCommand::SetActiveProfile { profile_id }
            | CoreCommand::DeleteCustomProfile { profile_id }
            | CoreCommand::SetTempProfile { profile_id } => {
                validate_identifier(profile_id, "profile_id")?;
            }
            CoreCommand::SetManualPowerMode { mode } => {
                validate_identifier(mode, "mode")?;
                if mode.parse::<ucc_core::ManualPowerMode>().is_err() {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!("SetManualPowerMode mode '{mode}' must be 'auto', 'ac', 'type_c', or 'bat'"),
                    ));
                }
            }
            CoreCommand::SetChargeProfile { profile } => {
                validate_identifier(profile, "charge profile")?;
            }
            CoreCommand::UnregisterPowerRequest { app_id } => {
                validate_identifier_with_max_len(app_id, "app_id", 128)?;
            }
            CoreCommand::SetStateMap {
                state_key,
                profile_id,
            } => {
                validate_identifier(state_key, "state_key")?;
                if !matches!(
                    state_key.as_str(),
                    "power_ac" | "power_type_c" | "power_bat" | "power_wc"
                ) {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!("SetStateMap state_key '{state_key}' is not a valid power state"),
                    ));
                }
                // Empty string clears/unmaps the power-state binding (matches uccd set_state_map).
                if !profile_id.is_empty() {
                    validate_identifier(profile_id, "profile_id")?;
                }
            }
            CoreCommand::SetMuxBootMode { mode } => {
                if *mode > 2 {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!("invalid mux boot mode {mode} (allowed 0..=2)"),
                    ));
                }
            }
            CoreCommand::SetNvidiaPowerOffset { offset_watts } => {
                ucc_core::validate_nvidia_ctgp_offset(*offset_watts).map_err(|e| {
                    ActionError::non_retryable(ActionErrorCode::ValidationError, e.to_string())
                })?;
            }
            CoreCommand::ManagePluginReserved { .. } => {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::UnsupportedInVersion,
                    "ManagePlugins actions are reserved and rejected in v1.1/v1.2",
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// Hardware safety validation (enforces PumpVoltage::V12 ban across all profile/fan/lease payloads).
    pub fn validate_safety(&self) -> Result<(), ActionError> {
        let Self::Core(cmd) = self;
        match cmd {
            CoreCommand::SetWaterCoolerPumpVoltage { voltage_code } => {
                validate_pump_voltage_code(*voltage_code).map_err(|msg| {
                    ActionError::non_retryable(ActionErrorCode::SafetyRejected, msg)
                })?;
            }
            CoreCommand::ApplyProfile { profile_json }
            | CoreCommand::AddCustomProfile { profile_json }
            | CoreCommand::SaveCustomProfile { profile_json }
            | CoreCommand::UpdateCustomProfile { profile_json } => {
                let val = parse_nested_json_str(profile_json, "profile_json")?;
                validate_profile_pump_safety(&val)?;
            }
            CoreCommand::ApplyFanProfiles { fan_profiles_json } => {
                let val = parse_nested_json_str(fan_profiles_json, "fan_profiles_json")?;
                validate_fan_profile_pump_safety(&val, 0)?;
            }
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                payload,
                ..
            } => {
                validate_fan_profile_pump_safety(payload, 0)?;
                if let Some(raw) = payload
                    .as_object()
                    .and_then(|m| m.get("fan_profiles_json"))
                    .and_then(Value::as_str)
                {
                    let parsed = parse_nested_json_str(
                        raw,
                        "AcquireLease(TempFanCurves) payload.fan_profiles_json",
                    )?;
                    validate_fan_profile_pump_safety(&parsed, 0)?;
                }
            }
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                payload,
                ..
            } => {
                validate_profile_pump_safety(payload)?;
                if let Some(raw) = payload
                    .as_object()
                    .and_then(|m| m.get("profile_json"))
                    .and_then(Value::as_str)
                {
                    let parsed = parse_nested_json_str(
                        raw,
                        "AcquireLease(TempProfile) payload.profile_json",
                    )?;
                    validate_profile_pump_safety(&parsed)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn validate_temp_fan_curves_lease_and_parse(
    ttl_ms: Option<u64>,
    payload: &Value,
) -> Result<Option<Value>, ActionError> {
    if let Some(ttl) = ttl_ms {
        if ttl == 0 || ttl > crate::lease::MAX_LEASE_TTL_MS {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                format!(
                    "AcquireLease ttl_ms={ttl} out of range 1..={}",
                    crate::lease::MAX_LEASE_TTL_MS
                ),
            ));
        }
    }
    if !payload.is_object() {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!(
                "AcquireLease({:?}) payload must be a JSON object",
                LeaseResource::TempFanCurves
            ),
        ));
    }
    let parsed_fp = if let Some(fp_val) =
        payload.as_object().and_then(|m| m.get("fan_profiles_json"))
    {
        let Some(raw) = fp_val.as_str() else {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                "AcquireLease(TempFanCurves) payload.fan_profiles_json must be a JSON string",
            ));
        };
        let parsed =
            parse_nested_json_str(raw, "AcquireLease(TempFanCurves) payload.fan_profiles_json")?;
        if !parsed.is_object() {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                "AcquireLease(TempFanCurves) payload.fan_profiles_json must be a JSON object",
            ));
        }
        Some(parsed)
    } else {
        None
    };
    check_value_depth(payload, MAX_ACTION_JSON_DEPTH, 0)?;
    validate_fan_profile_pump_safety(payload, 0)?;
    if let Some(ref parsed) = parsed_fp {
        validate_fan_profile_pump_safety(parsed, 0)?;
    }
    Ok(parsed_fp)
}

fn validate_temp_profile_lease_and_parse(
    ttl_ms: Option<u64>,
    payload: &Value,
) -> Result<Option<Value>, ActionError> {
    if let Some(ttl) = ttl_ms {
        if ttl == 0 || ttl > crate::lease::MAX_LEASE_TTL_MS {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                format!(
                    "AcquireLease ttl_ms={ttl} out of range 1..={}",
                    crate::lease::MAX_LEASE_TTL_MS
                ),
            ));
        }
    }
    if !payload.is_object() {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!(
                "AcquireLease({:?}) payload must be a JSON object",
                LeaseResource::TempProfile
            ),
        ));
    }
    if let Some(pid_val) = payload.as_object().and_then(|m| m.get("profile_id")) {
        let Some(s) = pid_val.as_str() else {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                format!("AcquireLease(TempProfile) payload.profile_id must be a 1..={MAX_IDENTIFIER_LEN} byte string"),
            ));
        };
        validate_identifier(s, "AcquireLease(TempProfile) payload.profile_id")?;
    }
    let parsed_profile = if let Some(pj_val) =
        payload.as_object().and_then(|m| m.get("profile_json"))
    {
        let Some(raw) = pj_val.as_str() else {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                "AcquireLease(TempProfile) payload.profile_json must be a JSON string",
            ));
        };
        let parsed =
            parse_nested_json_str(raw, "AcquireLease(TempProfile) payload.profile_json")?;
        if !parsed.is_object() {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                "AcquireLease(TempProfile) payload.profile_json must be a JSON object",
            ));
        }
        Some(parsed)
    } else {
        None
    };
    check_value_depth(payload, MAX_ACTION_JSON_DEPTH, 0)?;
    validate_profile_pump_safety(payload)?;
    if let Some(ref parsed) = parsed_profile {
        validate_profile_pump_safety(parsed)?;
    }
    Ok(parsed_profile)
}

fn validate_identifier(s: &str, field_name: &str) -> Result<(), ActionError> {
    validate_identifier_with_max_len(s, field_name, MAX_IDENTIFIER_LEN)
}

fn validate_identifier_with_max_len(
    s: &str,
    field_name: &str,
    max_len: usize,
) -> Result<(), ActionError> {
    if s.trim().is_empty() || s.len() > max_len {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("{field_name} must be 1..={max_len} bytes"),
        ));
    }
    if s.chars().any(char::is_control) {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("{field_name} must not contain control characters"),
        ));
    }
    Ok(())
}

fn precheck_nested_json_str(raw: &str, field: &str) -> Result<(), ActionError> {
    if raw.len() > MAX_ACTION_REQUEST_BYTES {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("{field} exceeds maximum {MAX_ACTION_REQUEST_BYTES} bytes"),
        ));
    }
    check_json_depth(raw, MAX_ACTION_JSON_DEPTH)
}

fn validate_nested_json_str(raw: &str, field: &str) -> Result<(), ActionError> {
    precheck_nested_json_str(raw, field)?;
    serde_json::from_str::<serde::de::IgnoredAny>(raw).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("invalid JSON in {field}: {e}"),
        )
    })?;
    Ok(())
}

fn validate_nested_json_object_str(raw: &str, field: &str) -> Result<(), ActionError> {
    validate_nested_json_str(raw, field)?;
    if !raw.trim_start().starts_with('{') {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("{field} must be a JSON object"),
        ));
    }
    Ok(())
}

fn parse_nested_json_str(raw: &str, field: &str) -> Result<Value, ActionError> {
    precheck_nested_json_str(raw, field)?;
    serde_json::from_str::<Value>(raw).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("invalid JSON in {field}: {e}"),
        )
    })
}

fn validate_pump_table_safety(v: &Value) -> Result<(), ActionError> {
    match v {
        Value::Null => Ok(()),
        Value::Array(arr) => {
            for entry in arr {
                let Some(obj) = entry.as_object() else {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::SafetyRejected,
                        "pump curve entry must be a JSON object",
                    ));
                };
                let Some(speed_val) = obj.get("speed") else {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::SafetyRejected,
                        "pump curve entry must specify a valid speed in 0..=3",
                    ));
                };
                let speed_ok = match speed_val {
                    Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            (0..=MAX_SAFE_PUMP_TABLE_SPEED).contains(&i)
                        } else if let Some(f) = n.as_f64() {
                            f.is_finite() && (0.0..=(MAX_SAFE_PUMP_TABLE_SPEED as f64)).contains(&f)
                        } else {
                            false
                        }
                    }
                    _ => false,
                };
                if !speed_ok {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::SafetyRejected,
                        "pump curve speed > 3 (V12) or non-numeric speed is forbidden",
                    ));
                }
            }
            Ok(())
        }
        _ => Err(ActionError::non_retryable(
            ActionErrorCode::SafetyRejected,
            "pump curve must be a JSON array",
        )),
    }
}

fn validate_manual_pump_voltage_field(v: &Value) -> Result<(), ActionError> {
    match v {
        Value::Null => Ok(()),
        Value::Number(n) => {
            let Some(code) = n.as_i64() else {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::SafetyRejected,
                    "manualPumpVoltage must be an integer code",
                ));
            };
            if code == -1 {
                return Ok(());
            }
            let code_i32 = i32::try_from(code).map_err(|_| {
                ActionError::non_retryable(
                    ActionErrorCode::SafetyRejected,
                    "manualPumpVoltage out of range",
                )
            })?;
            validate_pump_voltage_code(code_i32)
                .map_err(|msg| ActionError::non_retryable(ActionErrorCode::SafetyRejected, msg))
        }
        _ => Err(ActionError::non_retryable(
            ActionErrorCode::SafetyRejected,
            "manualPumpVoltage must be an integer or null",
        )),
    }
}

/// Validates that a profile JSON object does not request forbidden PumpVoltage::V12.
pub fn validate_profile_pump_safety(val: &Value) -> Result<(), ActionError> {
    if let Some(fan) = val.get("fan") {
        if !fan.is_null() && !fan.is_object() {
            return Err(ActionError::non_retryable(
                ActionErrorCode::SafetyRejected,
                "profile fan section must be a JSON object or null",
            ));
        }
    }
    validate_fan_profile_pump_safety(val, 0)
}

/// Recursively validates fan profile JSON (including nested maps & aliases) against V12.
pub fn validate_fan_profile_pump_safety(val: &Value, depth: usize) -> Result<(), ActionError> {
    if depth >= MAX_ACTION_JSON_DEPTH {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("fan profile JSON nesting exceeds {MAX_ACTION_JSON_DEPTH}"),
        ));
    }
    match val {
        Value::Object(obj) => {
            for key in ["manualPumpVoltage", "manual_pump_voltage"] {
                if let Some(mv) = obj.get(key) {
                    validate_manual_pump_voltage_field(mv)?;
                }
            }
            for key in ["tablePump", "table_pump", "pump"] {
                if let Some(tbl) = obj.get(key) {
                    validate_pump_table_safety(tbl)?;
                }
            }
            for (k, v) in obj {
                if !matches!(k.as_str(), "manualPumpVoltage" | "manual_pump_voltage")
                    && (v.is_object() || v.is_array())
                {
                    validate_fan_profile_pump_safety(v, depth + 1)?;
                }
            }
            Ok(())
        }
        Value::Array(arr) => {
            for item in arr {
                if item.is_object() || item.is_array() {
                    validate_fan_profile_pump_safety(item, depth + 1)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Client wire DTO for `ExecuteActionJSON` (`M16 §2.1`).
///
/// Strictly omits `origin` and `AuthContext` to prevent confused-deputy attacks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRequest {
    pub id: ActionId,
    pub schema_version: ContractVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    pub payload: ActionPayload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseSpec>,
}

fn truncate_for_error(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

impl ActionRequest {
    fn validate_envelope_fields(&self) -> Result<(), ActionError> {
        if !self
            .schema_version
            .is_compatible_for_mutation(CONTRACT_VERSION)
        {
            return Err(ActionError::non_retryable(
                ActionErrorCode::UnsupportedSchemaVersion,
                format!(
                    "unsupported contract schema version {} (server supports {}.0.x..={}.{}.x)",
                    self.schema_version,
                    CONTRACT_VERSION.major,
                    CONTRACT_VERSION.major,
                    CONTRACT_VERSION.minor
                ),
            ));
        }

        let expected_id = self.payload.action_id_str();
        if self.id.as_str() != expected_id {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                format!(
                    "action id mismatch: request id '{}' != payload action_id '{expected_id}'",
                    truncate_for_error(self.id.as_str(), 64)
                ),
            ));
        }

        if let Some(ref key) = self.idempotency_key {
            if key.is_empty()
                || key.len() > MAX_IDEMPOTENCY_KEY_LEN
                || !key.bytes().all(|b| b.is_ascii_graphic())
            {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    format!("idempotency_key must be 1..={MAX_IDEMPOTENCY_KEY_LEN} printable non-whitespace ASCII bytes"),
                ));
            }
        }

        if let Some(deadline_ms) = self.deadline_ms {
            if deadline_ms == 0 || deadline_ms > MAX_ACTION_DEADLINE_MS {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    format!("deadline_ms must be in 1..={MAX_ACTION_DEADLINE_MS}"),
                ));
            }
        }

        if let Some(ref lease) = self.lease {
            lease
                .validate()
                .map_err(|msg| ActionError::non_retryable(ActionErrorCode::ValidationError, msg))?;
        }
        Ok(())
    }

    /// Step 1 pre-auth structural validation (`M16 §2.1`).
    pub fn validate_pre_auth(&self) -> Result<(), ActionError> {
        self.validate_envelope_fields()?;
        self.validate_payload_and_safety_only()
    }

    /// Runs Step 1 pre-auth structural & safety validation and returns the required
    /// `PrivilegeLevel` in a single nested JSON parse (avoiding redundant DOM parsing).
    pub fn validate_pre_auth_and_privilege(&self) -> Result<PrivilegeLevel, ActionError> {
        self.validate_envelope_fields()?;

        match &self.payload {
            ActionPayload::Core(
                CoreCommand::ApplyProfile { profile_json }
                | CoreCommand::AddCustomProfile { profile_json }
                | CoreCommand::SaveCustomProfile { profile_json }
                | CoreCommand::UpdateCustomProfile { profile_json },
            ) => {
                let val = parse_nested_json_str(profile_json, "profile_json")?;
                if !val.is_object() {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        "profile_json must be a JSON object",
                    ));
                }
                validate_profile_pump_safety(&val)?;
                Ok(if profile_value_requires_manage_hardware(&val) {
                    PrivilegeLevel::ManageHardware
                } else {
                    PrivilegeLevel::Control
                })
            }
            ActionPayload::Core(CoreCommand::ApplyFanProfiles { fan_profiles_json }) => {
                let val = parse_nested_json_str(fan_profiles_json, "fan_profiles_json")?;
                if !val.is_object() {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        "fan_profiles_json must be a JSON object",
                    ));
                }
                validate_fan_profile_pump_safety(&val, 0)?;
                Ok(if fan_profile_value_requires_manage_hardware(&val, 0) {
                    PrivilegeLevel::ManageHardware
                } else {
                    PrivilegeLevel::Control
                })
            }
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                ttl_ms,
                payload,
                ..
            }) => {
                let parsed_fp = validate_temp_fan_curves_lease_and_parse(*ttl_ms, payload)?;
                let privileged = fan_profile_value_requires_manage_hardware(payload, 0)
                    || parsed_fp
                        .as_ref()
                        .is_some_and(|v| fan_profile_value_requires_manage_hardware(v, 0));
                Ok(if privileged {
                    PrivilegeLevel::ManageHardware
                } else {
                    PrivilegeLevel::Control
                })
            }
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                ttl_ms,
                payload,
                ..
            }) => {
                let parsed_profile = validate_temp_profile_lease_and_parse(*ttl_ms, payload)?;
                let privileged = temp_profile_payload_requires_manage_hardware(payload)
                    || parsed_profile
                        .as_ref()
                        .is_some_and(profile_value_requires_manage_hardware);
                Ok(if privileged {
                    PrivilegeLevel::ManageHardware
                } else {
                    PrivilegeLevel::Control
                })
            }
            ActionPayload::Core(CoreCommand::SetPowerDeviceSettings { settings_json }) => {
                let privileged = validate_and_classify_power_device_settings_json(settings_json)?;
                Ok(if privileged {
                    PrivilegeLevel::ManageHardware
                } else {
                    PrivilegeLevel::Control
                })
            }
            _ => {
                self.payload.validate_pre_auth()?;
                self.payload.validate_safety()?;
                Ok(self.payload.required_privilege())
            }
        }
    }

    /// Best-effort privilege classification when `validate_pre_auth_and_privilege()` fails.
    ///
    /// Preserves fail-closed `ManageHardware` escalation for nested JSON payloads
    /// (`profile_json`, `fan_profiles_json`, `settings_json`, and `AcquireLease(TempFanCurves)` `payload`)
    /// without panicking or bypassing size/depth limits.
    #[must_use]
    pub fn best_effort_required_privilege(&self) -> PrivilegeLevel {
        let base = self.payload.required_privilege();
        if base == PrivilegeLevel::ManageHardware {
            return base;
        }
        let nested_privileged = match &self.payload {
            ActionPayload::Core(
                CoreCommand::ApplyProfile { profile_json }
                | CoreCommand::AddCustomProfile { profile_json }
                | CoreCommand::SaveCustomProfile { profile_json }
                | CoreCommand::UpdateCustomProfile { profile_json },
            ) => profile_requires_manage_hardware(profile_json),
            ActionPayload::Core(CoreCommand::ApplyFanProfiles { fan_profiles_json }) => {
                fan_profile_requires_manage_hardware(fan_profiles_json)
            }
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                payload,
                ..
            }) => temp_fan_curves_payload_requires_manage_hardware(payload),
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                payload,
                ..
            }) => temp_profile_payload_requires_manage_hardware(payload),
            ActionPayload::Core(CoreCommand::SetPowerDeviceSettings { settings_json }) => {
                validate_and_classify_power_device_settings_json(settings_json).unwrap_or(true)
            }
            _ => false,
        };
        if nested_privileged {
            PrivilegeLevel::ManageHardware
        } else {
            base
        }
    }

    fn validate_payload_and_safety_only(&self) -> Result<(), ActionError> {
        match &self.payload {
            ActionPayload::Core(
                CoreCommand::ApplyProfile { profile_json }
                | CoreCommand::AddCustomProfile { profile_json }
                | CoreCommand::SaveCustomProfile { profile_json }
                | CoreCommand::UpdateCustomProfile { profile_json },
            ) => {
                let val = parse_nested_json_str(profile_json, "profile_json")?;
                if !val.is_object() {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        "profile_json must be a JSON object",
                    ));
                }
                validate_profile_pump_safety(&val)
            }
            ActionPayload::Core(CoreCommand::ApplyFanProfiles { fan_profiles_json }) => {
                let val = parse_nested_json_str(fan_profiles_json, "fan_profiles_json")?;
                if !val.is_object() {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        "fan_profiles_json must be a JSON object",
                    ));
                }
                validate_fan_profile_pump_safety(&val, 0)
            }
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                ttl_ms,
                payload,
                ..
            }) => validate_temp_fan_curves_lease_and_parse(*ttl_ms, payload).map(|_| ()),
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                ttl_ms,
                payload,
                ..
            }) => validate_temp_profile_lease_and_parse(*ttl_ms, payload).map(|_| ()),
            ActionPayload::Core(CoreCommand::SetPowerDeviceSettings { settings_json }) => {
                validate_and_classify_power_device_settings_json(settings_json).map(|_| ())
            }
            _ => {
                self.payload.validate_pre_auth()?;
                self.payload.validate_safety()
            }
        }
    }

    /// Bounded pre-auth JSON deserializer without running payload validation or safety checks.
    pub fn parse_raw_pre_auth(raw: &str) -> Result<Self, ActionError> {
        if raw.len() > MAX_ACTION_REQUEST_BYTES {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                format!(
                    "ActionRequest payload size {} exceeds maximum {MAX_ACTION_REQUEST_BYTES}",
                    raw.len()
                ),
            ));
        }
        check_json_depth(raw, MAX_ACTION_JSON_DEPTH)?;
        serde_json::from_str(raw).map_err(|e| {
            ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                format!("malformed ActionRequest JSON: {e}"),
            )
        })
    }

    /// Bounded pre-auth JSON parser (`<= MAX_ACTION_REQUEST_BYTES`, `depth <= MAX_ACTION_JSON_DEPTH`).
    pub fn parse_pre_auth(raw: &str) -> Result<Self, ActionError> {
        let req = Self::parse_raw_pre_auth(raw)?;
        req.validate_pre_auth()?;
        Ok(req)
    }

    /// Bounded pre-auth JSON parser returning both the validated request and its required
    /// `PrivilegeLevel` in a single nested JSON parse.
    pub fn parse_pre_auth_and_privilege(raw: &str) -> Result<(Self, PrivilegeLevel), ActionError> {
        let req = Self::parse_raw_pre_auth(raw)?;
        let priv_level = req.validate_pre_auth_and_privilege()?;
        Ok((req, priv_level))
    }
}

/// Transport origin attached exclusively by `ucc-dbus` or the daemon core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum ActionOrigin {
    Dbus { sender: String, uid: u32 },
    NamedPipe { principal: String, sid: String },
    HardwareKey { code: u16 },
    Internal { component: String },
}

/// Internal authenticated action envelope (`M16 §2.1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionEnvelope {
    pub correlation_id: u64,
    pub request: ActionRequest,
    pub origin: ActionOrigin,
    pub auth: AuthContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionIdentity>,
}

/// Structured error code returned by `ActionOutcome::Rejected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionErrorCode {
    AuthDenied,
    ValidationError,
    QueueFull,
    LeaseLimitExceeded,
    UnsupportedSchemaVersion,
    ReadOnlyPreview,
    UnsupportedInVersion,
    StaleRevision,
    IdempotencyConflict,
    CapabilityUnavailable,
    SafetyRejected,
    HardwareUnavailable,
    DeadlineExceeded,
    #[serde(other)]
    Unknown,
}

/// Structured action error payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionError {
    pub code: ActionErrorCode,
    pub retryable: bool,
    pub message: String,
}

impl ActionError {
    /// Creates a non-retryable `ActionError`.
    #[must_use]
    pub fn non_retryable(code: ActionErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            retryable: false,
            message: message.into(),
        }
    }

    /// Creates a retryable `ActionError`.
    #[must_use]
    pub fn retryable(code: ActionErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            retryable: true,
            message: message.into(),
        }
    }
}

/// Transport-independent response outcome for `ExecuteActionJSON` (`M16 §2.1`).
///
/// Intentionally omits `deny_unknown_fields` for forward compatibility (`M16 §2.4`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ActionOutcome {
    Applied { generation: u64, data: Value },
    Coalesced { superseded_by: u64 },
    Superseded { superseded_by: u64 },
    CancelledBeforeExecution,
    PartiallyApplied { details: Value },
    OutcomeUnknown { correlation_id: u64 },
    Rejected(ActionError),
}

fn has_active_charging_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Number(n) => n.as_i64() != Some(-1),
        _ => true,
    }
}

fn wc_pump_table_non_empty(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Array(arr) => !arr.is_empty(),
        _ => true,
    }
}

fn wc_fan_table_has_zero_speed(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Array(arr) => arr.iter().any(|entry| {
            entry
                .as_object()
                .and_then(|obj| obj.get("speed"))
                .is_none_or(|speed| match speed {
                    Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            i <= 0
                        } else if let Some(u) = n.as_u64() {
                            u == 0
                        } else if let Some(f) = n.as_f64() {
                            !f.is_finite() || f < 1.0
                        } else {
                            true
                        }
                    }
                    _ => true,
                })
        }),
        _ => true,
    }
}

/// Evaluates the 8 privileged hardware checks on a parsed JSON profile object (`M16 §2.1`).
#[must_use]
pub fn profile_value_requires_manage_hardware(val: &Value) -> bool {
    let Some(root) = val.as_object() else {
        return true;
    };
    for section in ["fan", "charging", "cpu", "nvidiaPowerCTRLProfile"] {
        if let Some(v) = root.get(section) {
            if !v.is_null() && !v.is_object() {
                return true;
            }
        }
    }

    let has_custom_tdp = match root.get("odmPowerLimits") {
        None | Some(Value::Null) => false,
        Some(Value::Array(arr)) => !arr.is_empty(),
        Some(Value::Object(obj)) => match obj.get("tdpValues") {
            None | Some(Value::Null) => false,
            Some(Value::Array(arr)) => !arr.is_empty(),
            _ => true,
        },
        _ => true,
    };
    if has_custom_tdp {
        return true;
    }

    if root
        .get("nvidiaDynamicBoostW")
        .is_some_and(|v| !v.is_null())
        || root
            .get("cpu")
            .and_then(|c| c.get("maxTempC"))
            .is_some_and(|v| !v.is_null())
        || root
            .get("nvidiaPowerCTRLProfile")
            .and_then(|n| n.get("cTGPOffset"))
            .is_some_and(|v| !v.is_null())
        || root.get("ctgpOffset").is_some_and(|v| !v.is_null())
        || root.get("nvidiaCTGPOffset").is_some_and(|v| !v.is_null())
    {
        return true;
    }

    if [
        "chargingProfile",
        "chargingPriority",
        "chargeStartThreshold",
        "chargeEndThreshold",
        "chargeType",
    ]
    .iter()
    .any(|k| root.get(*k).is_some_and(has_active_charging_value))
    {
        return true;
    }

    if root
        .get("charging")
        .and_then(Value::as_object)
        .is_some_and(|obj| {
            [
                "chargingProfile",
                "chargingPriority",
                "startThreshold",
                "endThreshold",
                "chargeType",
            ]
            .iter()
            .any(|k| obj.get(*k).is_some_and(has_active_charging_value))
        })
    {
        return true;
    }

    fan_profile_value_requires_manage_hardware_inner(val, 0, true)
}

fn manual_fan_speed_requires_manage_hardware(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Number(n) => {
            if let Some(s) = n.as_i64() {
                s == 0 || s < -1
            } else if n.is_u64() {
                true
            } else if let Some(f) = n.as_f64() {
                !f.is_finite() || (f < 1.0 && f != -1.0)
            } else {
                true
            }
        }
        _ => true,
    }
}

/// Fail-closed check whether a raw JSON profile string requires `ManageHardware`.
#[must_use]
pub fn profile_requires_manage_hardware(profile_json: &str) -> bool {
    if profile_json.len() > MAX_ACTION_REQUEST_BYTES
        || check_json_depth(profile_json, MAX_ACTION_JSON_DEPTH).is_err()
    {
        return true;
    }
    let Ok(val) = serde_json::from_str::<Value>(profile_json) else {
        return true;
    };
    profile_value_requires_manage_hardware(&val)
}

fn bool_safety_switch_disabled(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => !b,
        _ => true,
    }
}

/// Recursive fail-closed check on a parsed fan profile JSON value (handles aliases & nested maps).
#[must_use]
pub fn fan_profile_value_requires_manage_hardware(val: &Value, depth: usize) -> bool {
    fan_profile_value_requires_manage_hardware_inner(val, depth, false)
}

fn fan_profile_value_requires_manage_hardware_inner(
    val: &Value,
    depth: usize,
    root_is_ucc_profile: bool,
) -> bool {
    if depth >= MAX_ACTION_JSON_DEPTH {
        return true;
    }
    match val {
        Value::Object(obj) => {
            if obj
                .get("useControl")
                .is_some_and(bool_safety_switch_disabled)
                || obj
                    .get("autoControlWC")
                    .is_some_and(bool_safety_switch_disabled)
                // ucc-core defaults enable_water_cooler to false and serializes
                // "enableWaterCooler": false on standard profiles; uccd ignores false during
                // profile apply/save so disabling an active water cooler only occurs via
                // CoreCommand::EnableWaterCooler { enabled: false } (ManageHardware).
                // Malformed non-boolean/non-null types still fail closed to ManageHardware.
                || obj
                    .get("enableWaterCooler")
                    .is_some_and(|v| !matches!(v, Value::Bool(_) | Value::Null))
                || obj
                    .get("manualFanSpeed")
                    .is_some_and(manual_fan_speed_requires_manage_hardware)
                || ["manualPumpVoltage", "manual_pump_voltage"]
                    .iter()
                    .any(|k| {
                        obj.get(*k).is_some_and(|v| match v {
                            Value::Null => false,
                            Value::Number(n) => n.as_i64().is_none_or(|c| c != -1),
                            _ => true,
                        })
                    })
            {
                return true;
            }
            if ["tablePump", "table_pump", "pump"]
                .iter()
                .any(|k| obj.get(*k).is_some_and(wc_pump_table_non_empty))
            {
                return true;
            }
            if ["tableWaterCoolerFan", "waterCoolerFan", "water_cooler_fan"]
                .iter()
                .any(|k| obj.get(*k).is_some_and(wc_fan_table_has_zero_speed))
            {
                return true;
            }
            // F-07 / A1-RC-007: 0% speed in CPU/GPU fan tables ALWAYS requires ManageHardware,
            // regardless of whether a water-cooler fan table is present or non-empty.
            for k in ["tableCPU", "table_cpu", "cpu", "tableGPU", "table_gpu", "gpu"] {
                if let Some(v) = obj.get(k) {
                    if root_is_ucc_profile && depth == 0 && k == "cpu" && v.is_object() {
                        continue;
                    }
                    if !v.is_null() && !v.is_array() {
                        return true;
                    }
                    if wc_fan_table_has_zero_speed(v) {
                        return true;
                    }
                }
            }
            obj.iter().any(|(k, v)| {
                !matches!(
                    k.as_str(),
                    "tablePump"
                        | "table_pump"
                        | "pump"
                        | "manualPumpVoltage"
                        | "manual_pump_voltage"
                        | "useControl"
                        | "autoControlWC"
                        | "enableWaterCooler"
                        | "manualFanSpeed"
                ) && matches!(v, Value::Object(_) | Value::Array(_))
                    && fan_profile_value_requires_manage_hardware_inner(v, depth + 1, false)
            })
        }
        Value::Array(arr) => {
            depth == 0
                || arr.iter().any(|item| match item {
                    Value::Object(_) | Value::Array(_) => {
                        fan_profile_value_requires_manage_hardware_inner(item, depth + 1, false)
                    }
                    _ => false,
                })
        }
        _ => true,
    }
}

fn temp_fan_curves_payload_requires_manage_hardware(payload: &Value) -> bool {
    if fan_profile_value_requires_manage_hardware(payload, 0) {
        return true;
    }
    if let Some(fp_val) = payload.as_object().and_then(|m| m.get("fan_profiles_json")) {
        return match fp_val.as_str() {
            Some(raw) => fan_profile_requires_manage_hardware(raw),
            None => true,
        };
    }
    false
}

fn temp_profile_payload_requires_manage_hardware(payload: &Value) -> bool {
    if let Some(obj) = payload.as_object() {
        if obj.len() == 1
            && obj
                .get("profile_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && s.len() <= MAX_IDENTIFIER_LEN)
        {
            return false;
        }
        if let Some(pj_val) = obj.get("profile_json") {
            let nested_priv = match pj_val.as_str() {
                Some(raw) => profile_requires_manage_hardware(raw),
                None => true,
            };
            if nested_priv {
                return true;
            }
        }
    }
    profile_value_requires_manage_hardware(payload)
}

/// Fail-closed check whether a raw JSON fan profile payload requires `ManageHardware`.
#[must_use]
pub fn fan_profile_requires_manage_hardware(fan_json: &str) -> bool {
    if fan_json.len() > MAX_ACTION_REQUEST_BYTES
        || check_json_depth(fan_json, MAX_ACTION_JSON_DEPTH).is_err()
    {
        return true;
    }
    let Ok(val) = serde_json::from_str::<Value>(fan_json) else {
        return true;
    };
    fan_profile_value_requires_manage_hardware(&val, 0)
}

/// Validates a `SetPowerDeviceSettings` JSON payload (size, depth, JSON object) and classifies
/// whether it requests privileged kernel/service/wakeup/power/root-helper mutations (`sys`,
/// `service`, `pci`, `wifi`, `*wakeup*`, non-empty `aspm`, `noTurbo`, non-null `keepNvidiaAwake`,
/// or `lid` wakeup/system-power actions) requiring `PrivilegeLevel::ManageHardware` (`W2-P1-1`, `W2-P2-1`, `W3-P1-3`).
pub fn validate_and_classify_power_device_settings_json(json: &str) -> Result<bool, ActionError> {
    if json.len() > MAX_ACTION_REQUEST_BYTES {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("settings_json exceeds maximum size ({MAX_ACTION_REQUEST_BYTES} bytes)"),
        ));
    }
    check_json_depth(json, MAX_ACTION_JSON_DEPTH)?;
    let val: Value = serde_json::from_str(json).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("invalid settings_json: {e}"),
        )
    })?;
    let Some(obj) = val.as_object() else {
        return Err(ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            "Settings must be a JSON object",
        ));
    };
    let mut requires_manage_hardware = false;
    if let Some(v) = obj.get("keepNvidiaAwake") {
        if !v.is_null() {
            if !v.is_boolean() {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    "keepNvidiaAwake must be a boolean",
                ));
            }
            requires_manage_hardware = true;
        }
    }
    if let Some(devices_val) = obj.get("devices") {
        if !devices_val.is_null() {
            let Some(devices) = devices_val.as_array() else {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    "devices must be a JSON array",
                ));
            };
            for entry in devices {
                let Some(entry_obj) = entry.as_object() else {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        "each devices entry must be a JSON object",
                    ));
                };
                if let Some(path_val) = entry_obj.get("path") {
                    if !path_val.is_null() {
                        let path = path_val.as_str().ok_or_else(|| {
                            ActionError::non_retryable(
                                ActionErrorCode::ValidationError,
                                "devices[].path must be a string",
                            )
                        })?;
                        validate_identifier_with_max_len(path, "devices[].path", 512)?;
                    }
                }
                if let Some(dtype_val) = entry_obj.get("type") {
                    let dtype = dtype_val.as_str().ok_or_else(|| {
                        ActionError::non_retryable(
                            ActionErrorCode::ValidationError,
                            "devices[].type must be a string",
                        )
                    })?;
                    let dtype_norm = dtype.trim().to_ascii_lowercase();
                    if matches!(dtype_norm.as_str(), "sys" | "service" | "pci" | "wifi")
                        || dtype_norm.contains("wakeup")
                    {
                        requires_manage_hardware = true;
                    }
                } else {
                    requires_manage_hardware = true;
                }
            }
        }
    }
    if let Some(cpu_val) = obj.get("cpu") {
        if !cpu_val.is_null() {
            let Some(cpu_map) = cpu_val.as_object() else {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    "cpu must be a JSON object",
                ));
            };
            for mode_cfg in cpu_map.values() {
                if mode_cfg.is_null() {
                    continue;
                }
                let Some(mode_obj) = mode_cfg.as_object() else {
                    return Err(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        "cpu mode entry must be a JSON object",
                    ));
                };
                if let Some(aspm_val) = mode_obj.get("aspm") {
                    if !aspm_val.is_null() {
                        let Some(s) = aspm_val.as_str() else {
                            return Err(ActionError::non_retryable(
                                ActionErrorCode::ValidationError,
                                "cpu.*.aspm must be a string",
                            ));
                        };
                        if !s.trim().is_empty() {
                            requires_manage_hardware = true;
                        }
                    }
                }
                if mode_obj.get("noTurbo").is_some_and(|v| !v.is_null()) {
                    requires_manage_hardware = true;
                }
            }
        }
    }
    if let Some(lid_val) = obj.get("lid") {
        if !lid_val.is_null() {
            let Some(lid) = lid_val.as_object() else {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    "lid must be a JSON object",
                ));
            };
            if lid
                .get("wakeOnlyLidAndKeyboard")
                .is_some_and(|v| !v.is_null())
            {
                requires_manage_hardware = true;
            }
            for mode_key in ["ac", "type_c", "bat"] {
                if let Some(v) = lid.get(mode_key) {
                    if !v.is_null() {
                        let Some(s) = v.as_str() else {
                            return Err(ActionError::non_retryable(
                                ActionErrorCode::ValidationError,
                                format!("lid.{mode_key} must be a string"),
                            ));
                        };
                        let mode_norm = s.trim().to_ascii_lowercase();
                        if matches!(mode_norm.as_str(), "poweroff" | "hibernate" | "suspend") {
                            requires_manage_hardware = true;
                        }
                    }
                }
            }
        }
    }
    Ok(requires_manage_hardware)
}
