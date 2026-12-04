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
#[serde(tag = "command", rename_all = "snake_case")]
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
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionPayload {
    Core(CoreCommand),
}

impl ActionPayload {
    /// Canonical `ActionId` corresponding to this payload (`request.id == payload.action_id()`).
    #[must_use]
    pub fn action_id(&self) -> ActionId {
        let s = match self {
            Self::Core(cmd) => match cmd {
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
                CoreCommand::SetSensorDataCollectionStatus { .. } => {
                    "core.telemetry.set_collection"
                }
                CoreCommand::AcquireLease { .. } => "core.lease.acquire",
                CoreCommand::ReleaseLease { .. } => "core.lease.release",
                CoreCommand::RegisterPowerRequest { .. } => "core.power.register_request",
                CoreCommand::UnregisterPowerRequest { .. } => "core.power.unregister_request",
                CoreCommand::ManagePluginReserved { .. } => "plugin.manage",
            },
        };
        ActionId::new(s)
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
                CoreCommand::SetNvidiaPowerOffset { .. }
                | CoreCommand::SetMuxBootMode { .. }
                | CoreCommand::SetChargeThresholds { .. }
                | CoreCommand::SetChargeProfile { .. }
                | CoreCommand::SetWaterCoolerPumpVoltage { .. }
                | CoreCommand::SetWaterCoolerAutoControl { enabled: false } => {
                    PrivilegeLevel::ManageHardware
                }
                CoreCommand::SetWaterCoolerFanSpeed { percent: 0 } => {
                    PrivilegeLevel::ManageHardware
                }
                CoreCommand::ManagePluginReserved { .. } => PrivilegeLevel::ManagePlugins,
                CoreCommand::SetActiveProfile { .. }
                | CoreCommand::SetTempProfile { .. }
                | CoreCommand::ClearTempProfile
                | CoreCommand::DeleteCustomProfile { .. }
                | CoreCommand::SetManualPowerMode { .. }
                | CoreCommand::SetStateMap { .. }
                | CoreCommand::SetBatchStateMap { .. }
                | CoreCommand::SetModeButtonAction { .. }
                | CoreCommand::RevertFanProfiles
                | CoreCommand::SetDisplayBrightness { .. }
                | CoreCommand::SetWebcam { .. }
                | CoreCommand::SetFnLockStatus { .. }
                | CoreCommand::SetPowerDeviceSettings { .. }
                | CoreCommand::SetKeyboardBacklightStates { .. }
                | CoreCommand::SetLightbarSettings { .. }
                | CoreCommand::SetWaterCoolerFanSpeed { .. }
                | CoreCommand::SetWaterCoolerAutoControl { enabled: true }
                | CoreCommand::EnableWaterCooler { .. }
                | CoreCommand::SetSensorDataCollectionStatus { .. }
                | CoreCommand::AcquireLease { .. }
                | CoreCommand::ReleaseLease { .. }
                | CoreCommand::RegisterPowerRequest { .. }
                | CoreCommand::UnregisterPowerRequest { .. } => PrivilegeLevel::Control,
            },
        }
    }

    /// Returns `true` if this command is allowed in `ReadOnlyPreview` mode (`M16 §2.1`).
    #[must_use]
    pub const fn is_read_only_preview_exempt(&self) -> bool {
        matches!(
            self,
            Self::Core(CoreCommand::SetSensorDataCollectionStatus { .. })
        )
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

impl ActionRequest {
    /// Step 1 pre-auth structural validation (`M16 §2.1`).
    pub fn validate_pre_auth(&self) -> Result<(), ActionError> {
        if !self
            .schema_version
            .is_compatible_for_mutation(CONTRACT_VERSION)
        {
            return Err(ActionError::non_retryable(
                ActionErrorCode::UnsupportedSchemaVersion,
                format!(
                    "unsupported contract schema version {} (server supports {}.0..={})",
                    self.schema_version, CONTRACT_VERSION.major, CONTRACT_VERSION
                ),
            ));
        }

        let expected_id = self.payload.action_id();
        if self.id != expected_id {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                format!(
                    "action id mismatch: request id '{}' != payload action_id '{}'",
                    self.id.as_str(),
                    expected_id.as_str()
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
                    "idempotency_key must be 1..=128 printable ASCII bytes",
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

        if self.payload.required_privilege() == PrivilegeLevel::ManagePlugins {
            return Err(ActionError::non_retryable(
                ActionErrorCode::UnsupportedInVersion,
                "ManagePlugins actions are reserved and rejected in v1.1/v1.2",
            ));
        }

        Ok(())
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
                .and_then(Value::as_i64)
                .is_none_or(|speed| speed <= 0)
        }),
        _ => true,
    }
}

fn fan_table_is_absent_or_empty(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => true,
        Some(Value::Array(arr)) => arr.is_empty(),
        Some(_) => false,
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

    let fan = root.get("fan").and_then(Value::as_object);
    let disables_fan_control = fan
        .and_then(|f| f.get("useControl"))
        .is_some_and(|v| match v {
            Value::Null => false,
            Value::Bool(b) => !b,
            _ => true,
        });
    let invalid_wc_enable_flag = fan
        .and_then(|f| f.get("enableWaterCooler"))
        .is_some_and(|v| !v.is_null() && !v.is_boolean());
    let has_zero_manual_fan_speed =
        fan.and_then(|f| f.get("manualFanSpeed"))
            .is_some_and(|v| match v {
                Value::Null => false,
                Value::Number(n) => n.as_i64().is_none_or(|s| s == 0),
                _ => true,
            });
    let has_wc_pump_table = fan
        .and_then(|f| f.get("tablePump"))
        .is_some_and(wc_pump_table_non_empty);
    let has_zero_wc_fan_table = fan.is_some_and(|f| {
        f.get("tableWaterCoolerFan")
            .is_some_and(wc_fan_table_has_zero_speed)
            || (fan_table_is_absent_or_empty(f.get("tableWaterCoolerFan"))
                && (f.get("tableCPU").is_some_and(wc_fan_table_has_zero_speed)
                    || f.get("tableGPU").is_some_and(wc_fan_table_has_zero_speed)))
    });

    let has_top_charging = [
        "chargingProfile",
        "chargingPriority",
        "chargeStartThreshold",
        "chargeEndThreshold",
        "chargeType",
    ]
    .iter()
    .any(|k| root.get(*k).is_some_and(has_active_charging_value));

    let has_nested_charging = root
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
        });

    let has_custom_ctgp = root
        .get("nvidiaPowerCTRLProfile")
        .and_then(|n| n.get("cTGPOffset"))
        .is_some_and(|v| !v.is_null())
        || root.get("ctgpOffset").is_some_and(|v| !v.is_null())
        || root.get("nvidiaCTGPOffset").is_some_and(|v| !v.is_null());

    let has_manual_pump_voltage = fan
        .and_then(|f| f.get("manualPumpVoltage"))
        .is_some_and(|v| match v {
            Value::Null => false,
            Value::Number(n) => n.as_i64().is_none_or(|code| code != -1),
            _ => true,
        });

    let has_dynamic_boost = root
        .get("nvidiaDynamicBoostW")
        .is_some_and(|v| !v.is_null());
    let has_tcc_limit = root
        .get("cpu")
        .and_then(|c| c.get("maxTempC"))
        .is_some_and(|v| !v.is_null());

    has_custom_tdp
        || disables_fan_control
        || invalid_wc_enable_flag
        || has_zero_manual_fan_speed
        || has_wc_pump_table
        || has_zero_wc_fan_table
        || has_top_charging
        || has_nested_charging
        || has_custom_ctgp
        || has_manual_pump_voltage
        || has_dynamic_boost
        || has_tcc_limit
}

/// Fail-closed check whether a raw JSON profile string requires `ManageHardware`.
#[must_use]
pub fn profile_requires_manage_hardware(profile_json: &str) -> bool {
    if profile_json.len() > MAX_ACTION_REQUEST_BYTES {
        return true;
    }
    let Ok(val) = serde_json::from_str::<Value>(profile_json) else {
        return true;
    };
    profile_value_requires_manage_hardware(&val)
}

/// Fail-closed check whether a raw JSON fan profile payload requires `ManageHardware`.
#[must_use]
pub fn fan_profile_requires_manage_hardware(fan_json: &str) -> bool {
    if fan_json.len() > MAX_ACTION_REQUEST_BYTES {
        return true;
    }
    let Ok(val) = serde_json::from_str::<Value>(fan_json) else {
        return true;
    };
    let check_obj = |obj: &serde_json::Map<String, Value>| -> bool {
        obj.get("tablePump").is_some_and(wc_pump_table_non_empty)
            || obj
                .get("tableWaterCoolerFan")
                .is_some_and(wc_fan_table_has_zero_speed)
            || obj.get("tableCPU").is_some_and(wc_fan_table_has_zero_speed)
            || obj.get("tableGPU").is_some_and(wc_fan_table_has_zero_speed)
            || obj.get("manualPumpVoltage").is_some_and(|v| match v {
                Value::Null => false,
                Value::Number(n) => n.as_i64().is_none_or(|c| c != -1),
                _ => true,
            })
    };
    match &val {
        Value::Object(obj) => check_obj(obj),
        Value::Array(arr) => arr
            .iter()
            .any(|item| item.as_object().is_none_or(check_obj)),
        _ => true,
    }
}
