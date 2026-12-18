// SPDX-License-Identifier: GPL-3.0-or-later
//! Transport-agnostic JSON-RPC IPC framing and dispatch (`M15.1`, `ADR-06`).
//!
//! Decouples `UccdBackend` method invocation from Linux D-Bus so Windows builds can expose
//! identical daemon semantics over Windows Named Pipes (`\\.\pipe\ucc-rusted`) while Linux
//! continues serving `com.uniwill.uccd` over D-Bus without any changes.

use crate::auth::AuthAction;
use crate::backend::UccdBackend;
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Standard Windows Named Pipe endpoint mirroring `com.uniwill.uccd`.
pub const WINDOWS_NAMED_PIPE_PATH: &str = r"\\.\pipe\ucc-rusted";

/// Maximum permitted incoming IPC request frame size in bytes (256 KiB, aliased to [`crate::MAX_JSON_PAYLOAD_BYTES`]).
pub const MAX_IPC_FRAME_BYTES: usize = crate::MAX_JSON_PAYLOAD_BYTES;

/// Maximum permitted IPC response frame size in bytes (16 MiB).
///
/// Incoming client requests remain strictly bounded by [`MAX_IPC_FRAME_BYTES`] (256 KiB)
/// on the server for DoS protection, while daemon responses (such as `GetMonitorDataSince`
/// binary history serialized as a JSON byte array, `GetProfilesJSON`, or `GetDiagnosticsJSON`)
/// legitimately exceed 256 KiB and use this separate client-side ceiling.
pub const MAX_IPC_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Forbidden manual water-cooler pump voltage code (`V12` is banned across all interfaces)
/// and validator for allowed manual pump voltage codes (`0, 2, 3, 4`).
pub use ucc_contracts::{is_valid_pump_voltage_code, FORBIDDEN_PUMP_VOLTAGE_CODE};

/// Allowed actions for the experimental hardware mode button (`0x00B0`).
pub use ucc_core::VALID_MODE_BUTTON_ACTIONS;

/// Returns `true` when `action` is a valid hardware mode button action.
pub fn is_valid_mode_button_action(action: &str) -> bool {
    VALID_MODE_BUTTON_ACTIONS.contains(&action)
}

/// Allowed WMI hotkey identifiers for `SetHotkeyAction`.
pub const VALID_HOTKEY_IDS: &[&str] = ucc_core::VALID_HOTKEY_IDS;

/// Allowed WMI hotkey actions for `SetHotkeyAction`.
pub const VALID_HOTKEY_ACTIONS: &[&str] = ucc_core::VALID_HOTKEY_ACTIONS;

/// Returns `true` when `key` is a supported WMI hotkey identifier.
pub fn is_valid_hotkey_id(key: &str) -> bool {
    VALID_HOTKEY_IDS.contains(&key)
}

/// Returns `true` when `action` is a supported WMI hotkey action.
pub fn is_valid_hotkey_action(action: &str) -> bool {
    VALID_HOTKEY_ACTIONS.contains(&action)
}

/// IPC transport selected for the current platform/daemon runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IpcTransportKind {
    Dbus,
    NamedPipe,
}

impl IpcTransportKind {
    #[cfg(not(windows))]
    pub const fn host_default() -> Self {
        Self::Dbus
    }

    #[cfg(windows)]
    pub const fn host_default() -> Self {
        Self::NamedPipe
    }
}

/// Authorization tier required to invoke a given IPC method, mirroring Polkit [`AuthAction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IpcAccessLevel {
    /// Read-only hardware telemetry, profile inspection, and capability queries.
    Read,
    /// Standard local control operations (profile switching, fan curves, lighting, brightness).
    Control,
    /// Privileged hardware mutations (TDP, `fan.useControl == false`, charging thresholds/type,
    /// cTGP / NVIDIA power offset, manual pump voltage).
    ManageHardware,
}

impl From<IpcAccessLevel> for AuthAction {
    fn from(level: IpcAccessLevel) -> Self {
        match level {
            IpcAccessLevel::Read => Self::Read,
            IpcAccessLevel::Control => Self::Control,
            IpcAccessLevel::ManageHardware => Self::ManageHardware,
        }
    }
}

pub use ucc_contracts::PrivilegeLevel;

impl From<AuthAction> for IpcAccessLevel {
    fn from(action: AuthAction) -> Self {
        match action {
            AuthAction::Read => Self::Read,
            AuthAction::Control => Self::Control,
            AuthAction::ManageHardware => Self::ManageHardware,
        }
    }
}

impl From<PrivilegeLevel> for IpcAccessLevel {
    fn from(level: PrivilegeLevel) -> Self {
        match level {
            PrivilegeLevel::Read => Self::Read,
            PrivilegeLevel::Control => Self::Control,
            PrivilegeLevel::ManageHardware | PrivilegeLevel::ManagePlugins => Self::ManageHardware,
        }
    }
}

/// Windows Named Pipe transport-bound security authority attributes captured from the
/// impersonated client token (`UCC-08`, `C06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WindowsTransportAuthority {
    pub session_id: u32,
    pub integrity_rid: u32,
    pub logon_id: u64,
}

/// Identity and privilege context of an IPC caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerIdentity {
    /// Principal identifier (e.g. Windows SID string, username, or test label).
    pub principal: String,
    /// Whether the caller holds administrator / LocalSystem / root privileges.
    pub is_privileged: bool,
    /// Whether the caller connected from a local interactive/service session (never remote).
    pub is_local: bool,
    /// Optional Windows Named Pipe transport security authority bound to the client token (`UCC-08`).
    pub windows_authority: Option<WindowsTransportAuthority>,
}

impl CallerIdentity {
    /// Constructs a local privileged caller (LocalSystem / built-in Administrator / root).
    pub fn privileged(principal: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            is_privileged: true,
            is_local: true,
            windows_authority: None,
        }
    }

    /// Constructs a local interactive non-privileged user caller.
    pub fn interactive(principal: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            is_privileged: false,
            is_local: true,
            windows_authority: None,
        }
    }

    /// Constructs a remote/network caller (always denied by local IPC policy).
    pub fn remote(principal: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            is_privileged: false,
            is_local: false,
            windows_authority: None,
        }
    }

    /// Attaches Windows Named Pipe transport security authority metadata to this caller identity.
    #[must_use]
    pub fn with_windows_authority(mut self, authority: WindowsTransportAuthority) -> Self {
        self.windows_authority = Some(authority);
        self
    }

    /// Returns `true` if this caller is permitted to perform an operation at `level`.
    pub const fn allows(&self, level: IpcAccessLevel) -> bool {
        if !self.is_local {
            return false;
        }
        match level {
            IpcAccessLevel::Read | IpcAccessLevel::Control => true,
            IpcAccessLevel::ManageHardware => self.is_privileged,
        }
    }
}

/// Errors produced when decoding a bounded IPC JSON frame.
#[derive(Debug, Error)]
pub enum IpcFrameError {
    #[error("IPC frame exceeds maximum size of {max} bytes (got {actual} bytes)")]
    Oversized { actual: usize, max: usize },
    #[error("IPC frame is empty")]
    Empty,
    #[error("IPC frame JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Framed JSON-RPC request matching D-Bus [`UccdBackend`] method names and arguments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcRequest {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// Framed JSON-RPC response returned to CLI / GUI / tray clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcResponse {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl IpcResponse {
    pub fn success(id: u64, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn failure(id: u64, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(message.into()),
        }
    }
}

/// Encodes any serializable IPC message as a newline-delimited UTF-8 JSON frame.
pub fn encode_frame<T: Serialize>(msg: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    Ok(line)
}

fn strip_frame_delimiter(frame: &str) -> &str {
    frame
        .strip_suffix("\r\n")
        .or_else(|| frame.strip_suffix('\n'))
        .unwrap_or(frame)
}

/// Decodes a single newline-delimited UTF-8 JSON frame, enforcing [`MAX_IPC_FRAME_BYTES`].
pub fn decode_frame<T: for<'de> Deserialize<'de>>(frame: &str) -> Result<T, serde_json::Error> {
    let payload = strip_frame_delimiter(frame);
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(serde_json::Error::custom(format!(
            "IPC frame exceeds maximum size of {MAX_IPC_FRAME_BYTES} bytes (got {} bytes)",
            payload.len()
        )));
    }
    let trimmed = payload.trim();
    if let Err(err) = ucc_contracts::check_json_depth(trimmed, ucc_contracts::MAX_ACTION_JSON_DEPTH)
    {
        return Err(serde_json::Error::custom(format!(
            "IPC frame exceeds maximum JSON nesting depth {}: {err:?}",
            ucc_contracts::MAX_ACTION_JSON_DEPTH
        )));
    }
    serde_json::from_str(trimmed)
}

/// Decodes a single newline-delimited UTF-8 JSON frame with an explicit byte bound.
pub fn decode_frame_bounded<T: for<'de> Deserialize<'de>>(
    frame: &str,
    max_bytes: usize,
) -> Result<T, IpcFrameError> {
    let payload = strip_frame_delimiter(frame);
    if payload.len() > max_bytes {
        return Err(IpcFrameError::Oversized {
            actual: payload.len(),
            max: max_bytes,
        });
    }
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return Err(IpcFrameError::Empty);
    }
    if let Err(err) = ucc_contracts::check_json_depth(trimmed, ucc_contracts::MAX_ACTION_JSON_DEPTH)
    {
        return Err(IpcFrameError::Json(serde_json::Error::custom(format!(
            "IPC frame exceeds maximum JSON nesting depth {}: {err:?}",
            ucc_contracts::MAX_ACTION_JSON_DEPTH
        ))));
    }
    serde_json::from_str(trimmed).map_err(IpcFrameError::Json)
}

/// Decodes a single newline-delimited UTF-8 JSON [`IpcResponse`] frame, enforcing
/// [`MAX_IPC_RESPONSE_BYTES`].
pub fn decode_response_frame(frame: &str) -> Result<IpcResponse, IpcFrameError> {
    decode_frame_bounded(frame, MAX_IPC_RESPONSE_BYTES)
}

fn str_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(|v| v.as_str())
}

fn i32_param(params: &Value, key: &str) -> Option<i32> {
    params
        .get(key)
        .and_then(|v| v.as_i64())
        .and_then(|n| i32::try_from(n).ok())
}

fn i64_param(params: &Value, key: &str) -> Option<i64> {
    params.get(key).and_then(|v| v.as_i64())
}

fn bool_param(params: &Value, key: &str) -> Option<bool> {
    params.get(key).and_then(|v| v.as_bool())
}

fn zvariant_to_json(val: &zbus::zvariant::Value<'_>) -> Value {
    match val {
        zbus::zvariant::Value::U8(v) => Value::from(*v),
        zbus::zvariant::Value::Bool(v) => Value::from(*v),
        zbus::zvariant::Value::I16(v) => Value::from(*v),
        zbus::zvariant::Value::U16(v) => Value::from(*v),
        zbus::zvariant::Value::I32(v) => Value::from(*v),
        zbus::zvariant::Value::U32(v) => Value::from(*v),
        zbus::zvariant::Value::I64(v) => Value::from(*v),
        zbus::zvariant::Value::U64(v) => Value::from(*v),
        zbus::zvariant::Value::F64(v) => serde_json::Number::from_f64(*v)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        zbus::zvariant::Value::Str(s) => Value::String(s.as_str().to_string()),
        zbus::zvariant::Value::Array(arr) => {
            Value::Array(arr.iter().map(zvariant_to_json).collect())
        }
        zbus::zvariant::Value::Dict(dict) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in dict.iter() {
                let key = match k {
                    zbus::zvariant::Value::Str(s) => s.as_str().to_string(),
                    other => format!("{other:?}"),
                };
                obj.insert(key, zvariant_to_json(v));
            }
            Value::Object(obj)
        }
        zbus::zvariant::Value::Value(inner) => zvariant_to_json(inner),
        _ => Value::Null,
    }
}

fn fan_data_to_json(map: std::collections::HashMap<String, zbus::zvariant::OwnedValue>) -> Value {
    let mut obj = serde_json::Map::with_capacity(map.len());
    for (k, v) in map {
        obj.insert(k, zvariant_to_json(&v));
    }
    Value::Object(obj)
}

/// Maximum byte length for short IPC identifiers such as display names (aliased to [`crate::MAX_IDENTIFIER_BYTES`]).
pub const MAX_IPC_IDENTIFIER_BYTES: usize = crate::MAX_IDENTIFIER_BYTES;

/// Returns `true` if a water-cooler fan table value is malformed or contains any point
/// whose speed is `< 1.0` (matching `ucc_contracts` float threshold semantics, `F-04`).
fn wc_fan_table_has_zero_speed(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Array(arr) => arr.iter().any(|pt| {
            let Some(speed) = pt.get("speed") else {
                return true;
            };
            match speed {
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
            }
        }),
        _ => true,
    }
}

/// Validates a `SetFanProfileCPU` / `SetFanProfileDGPU` JSON array payload and classifies
/// whether it requires `ManageHardware` privilege in a single JSON parse pass.
pub fn validate_and_classify_fan_points_json(points_json: &str) -> Result<bool, String> {
    if points_json.len() > MAX_IPC_FRAME_BYTES {
        return Err(format!(
            "pointsJson exceeds maximum length ({MAX_IPC_FRAME_BYTES} bytes)"
        ));
    }
    ucc_contracts::check_json_depth(points_json, ucc_contracts::MAX_ACTION_JSON_DEPTH)
        .map_err(|e| e.message)?;
    let val: Value =
        serde_json::from_str(points_json).map_err(|e| format!("invalid pointsJson: {e}"))?;
    let arr = val
        .as_array()
        .ok_or_else(|| "pointsJson must be a JSON array".to_string())?;
    if arr.is_empty() {
        return Err("pointsJson must not be empty".to_string());
    }
    for (idx, pt) in arr.iter().enumerate() {
        let obj = pt
            .as_object()
            .ok_or_else(|| format!("pointsJson[{idx}] must be an object"))?;
        let temp = obj
            .get("temp")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| format!("pointsJson[{idx}].temp must be a finite number"))?;
        if !temp.is_finite() || !(0.0..=120.0).contains(&temp) {
            return Err(format!(
                "pointsJson[{idx}].temp ({temp}) out of range 0..=120"
            ));
        }
        let speed = obj
            .get("speed")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| format!("pointsJson[{idx}].speed must be a finite number"))?;
        if !speed.is_finite() || !(0.0..=100.0).contains(&speed) {
            return Err(format!(
                "pointsJson[{idx}].speed ({speed}) out of range 0..=100"
            ));
        }
    }
    Ok(wc_fan_table_has_zero_speed(&val))
}

/// Validates a `SetFanProfileCPU` / `SetFanProfileDGPU` JSON array payload at the D-Bus/IPC boundary.
pub fn validate_fan_points_json(points_json: &str) -> Result<(), String> {
    validate_and_classify_fan_points_json(points_json).map(|_| ())
}

/// Classifies whether a `SetFanProfileCPU` / `SetFanProfileDGPU` points JSON array
/// requires `ManageHardware` privilege (any zero-speed `<= 0` point in `tableCPU` /
/// `tableGPU` unconditionally requires `ManageHardware`, `F-07`).
/// Fail-closed on oversized, overly nested, malformed, empty, or non-array payloads.
pub fn fan_points_require_manage_hardware(points_json: &str) -> bool {
    if points_json.len() > MAX_IPC_FRAME_BYTES
        || ucc_contracts::check_json_depth(points_json, ucc_contracts::MAX_ACTION_JSON_DEPTH)
            .is_err()
    {
        return true;
    }
    let Ok(val) = serde_json::from_str::<Value>(points_json) else {
        return true;
    };
    match val {
        Value::Array(ref arr) if !arr.is_empty() => wc_fan_table_has_zero_speed(&val),
        _ => true,
    }
}

fn fan_profile_value_requires_manage_hardware(val: &Value) -> bool {
    ucc_contracts::fan_profile_value_requires_manage_hardware(val, 0)
}

fn validate_fan_profile_pump_value(val: &Value) -> Result<(), String> {
    ucc_contracts::validate_fan_profile_pump_safety(val, 0).map_err(|e| e.message)
}

/// Rejects forbidden `PumpVoltage::V12` (`speed > 3`) or malformed pump tables at the IPC/D-Bus
/// boundary for `ApplyFanProfiles`, `SetFanProfile`, and `SaveCustomFanProfile`.
pub fn validate_fan_profile_pump_table(fan_json: &str) -> Result<(), String> {
    if fan_json.len() > MAX_IPC_FRAME_BYTES {
        return Err("fan profile payload exceeds maximum size".to_string());
    }
    if let Err(err) =
        ucc_contracts::check_json_depth(fan_json, ucc_contracts::MAX_ACTION_JSON_DEPTH)
    {
        return Err(err.message);
    }
    let Ok(val) = serde_json::from_str::<Value>(fan_json) else {
        return Err("invalid fan profile JSON".to_string());
    };
    validate_fan_profile_pump_value(&val)
}

/// Classifies whether a fan profile JSON payload (for `ApplyFanProfiles`, `SetFanProfile`,
/// or `SaveCustomFanProfile`) requires `ManageHardware` privilege. Fail-closed on invalid JSON.
pub fn fan_profile_requires_manage_hardware(fan_json: &str) -> bool {
    if fan_json.len() > MAX_IPC_FRAME_BYTES {
        return true;
    }
    ucc_contracts::fan_profile_requires_manage_hardware(fan_json)
}

/// Single-pass parse returning `(pump_validation_result, requires_manage_hardware)`.
/// Malformed or overly nested JSON fails closed on both validation and privilege classification.
pub fn validate_and_classify_fan_profile_json(fan_json: &str) -> (Result<(), String>, bool) {
    if fan_json.len() > MAX_IPC_FRAME_BYTES {
        return (
            Err("fan profile payload exceeds maximum size".to_string()),
            true,
        );
    }
    if let Err(err) =
        ucc_contracts::check_json_depth(fan_json, ucc_contracts::MAX_ACTION_JSON_DEPTH)
    {
        return (Err(err.message), true);
    }
    let Ok(val) = serde_json::from_str::<Value>(fan_json) else {
        return (Err("invalid fan profile JSON".to_string()), true);
    };
    (
        validate_fan_profile_pump_value(&val),
        fan_profile_value_requires_manage_hardware(&val),
    )
}

/// Delegates profile privilege classification directly to `ucc_contracts` SSOT (`F-04`).
pub fn profile_requires_manage_hardware(profile_json: &str) -> bool {
    if profile_json.len() > MAX_IPC_FRAME_BYTES {
        return true;
    }
    ucc_contracts::profile_requires_manage_hardware(profile_json)
}

/// Validates `fan.manualPumpVoltage` and pump curves on a parsed JSON profile object
/// via the `ucc_contracts` single source of truth.
fn validate_raw_profile_pump_voltage(val: &Value) -> Result<(), String> {
    ucc_contracts::validate_profile_pump_safety(val).map_err(|err| err.message)
}

/// Validates a profile JSON payload and classifies whether it requires `ManageHardware`
/// privilege in a single JSON parse pass.
pub fn validate_and_classify_profile_json(
    profile_json: &str,
) -> Result<(ucc_core::UccProfile, bool), String> {
    if profile_json.len() > MAX_IPC_FRAME_BYTES {
        return Err(format!(
            "param 'profileJson' exceeds max size of {MAX_IPC_FRAME_BYTES} bytes ({})",
            profile_json.len()
        ));
    }
    if let Err(err) =
        ucc_contracts::check_json_depth(profile_json, ucc_contracts::MAX_ACTION_JSON_DEPTH)
    {
        return Err(err.message);
    }
    let raw: Value = serde_json::from_str(profile_json).map_err(|e| {
        format!(
            "invalid profile JSON: {}",
            truncate_error_value(&e.to_string())
        )
    })?;
    if !raw.is_object() {
        return Err("invalid profile JSON: expected JSON object".to_string());
    }
    validate_raw_profile_pump_voltage(&raw)?;
    let requires_manage_hw = ucc_contracts::profile_value_requires_manage_hardware(&raw);
    let profile: ucc_core::UccProfile = serde_json::from_value(raw).map_err(|e| {
        format!(
            "invalid UccProfile schema: {}",
            truncate_error_value(&e.to_string())
        )
    })?;
    profile.validate().map_err(|e| {
        format!(
            "invalid UccProfile: {}",
            truncate_error_value(&e.to_string())
        )
    })?;
    Ok((profile, requires_manage_hw))
}

/// Validates a profile JSON payload at the IPC/D-Bus boundary by enforcing size limits,
/// pump voltage invariants, deserialization into [`ucc_core::UccProfile`], and
/// [`ucc_core::UccProfile::validate`].
pub fn validate_profile_json(profile_json: &str) -> Result<ucc_core::UccProfile, String> {
    validate_and_classify_profile_json(profile_json).map(|(p, _)| p)
}

/// Validates size, depth, and JSON object syntax of a `SetPowerDeviceSettingsJSON` payload and
/// classifies whether it requests privileged kernel/service/wakeup/poweroff mutations (`sys`,
/// `service`, `*wakeup*`, non-empty `aspm`, `noTurbo`, or `lid` wakeup/system-power actions).
///
/// Returns `Err` for oversized, overly nested, syntactically invalid, or non-object JSON so
/// callers reject malformed payloads before Polkit / backend dispatch.
pub fn validate_and_classify_power_device_settings_json(json: &str) -> Result<bool, String> {
    if json.len() > MAX_IPC_FRAME_BYTES {
        return Err(format!(
            "power device settings JSON exceeds maximum size ({MAX_IPC_FRAME_BYTES} bytes)"
        ));
    }
    ucc_contracts::check_json_depth(json, ucc_contracts::MAX_ACTION_JSON_DEPTH)
        .map_err(|e| format!("JSON nesting depth exceeded: {}", e.message))?;
    let val: Value = serde_json::from_str(json).map_err(|e| format!("invalid JSON: {e}"))?;
    let Some(obj) = val.as_object() else {
        return Err("Settings must be a JSON object".to_string());
    };
    if let Some(devices) = obj.get("devices").and_then(|v| v.as_array()) {
        for entry in devices {
            if let Some(dtype) = entry.get("type").and_then(|v| v.as_str()) {
                if matches!(dtype, "sys" | "service") || dtype.contains("wakeup") {
                    return Ok(true);
                }
            }
        }
    }
    if let Some(cpu_map) = obj.get("cpu").and_then(|v| v.as_object()) {
        for mode_cfg in cpu_map.values() {
            if let Some(mode_obj) = mode_cfg.as_object() {
                if mode_obj
                    .get("aspm")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    return Ok(true);
                }
                if mode_obj.get("noTurbo").is_some_and(|v| !v.is_null()) {
                    return Ok(true);
                }
            }
        }
    }
    if let Some(lid) = obj.get("lid").and_then(|v| v.as_object()) {
        if lid
            .get("wakeOnlyLidAndKeyboard")
            .is_some_and(|v| !v.is_null())
        {
            return Ok(true);
        }
        for mode_key in ["ac", "type_c", "bat"] {
            if lid
                .get(mode_key)
                .and_then(|v| v.as_str())
                .is_some_and(|s| matches!(s.trim(), "poweroff" | "hibernate" | "suspend"))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Fail-closed classifier for `SetPowerDeviceSettingsJSON`: returns `true` (`ManageHardware`)
/// for privileged tunables or malformed JSON.
pub fn power_device_settings_requires_manage_hardware(json: &str) -> bool {
    validate_and_classify_power_device_settings_json(json).unwrap_or(true)
}

/// Single source of truth mapping every known D-Bus / IPC method name to its static
/// (fail-closed) [`PrivilegeLevel`].
///
/// Methods whose effective privilege depends on request parameters (such as
/// `ApplyProfile`, `ApplyFanProfiles`, `SetWaterCoolerFanSpeed`, `SetPowerDeviceSettingsJSON`,
/// or `ExecuteActionJSON`) fail closed to [`PrivilegeLevel::ManageHardware`] here;
/// [`required_access_level`] narrows them to [`PrivilegeLevel::Control`] (or
/// [`PrivilegeLevel::Read`] for `ExecuteActionJSON`) only when the validated payload proves no
/// privileged mutation is requested.
///
/// Strictly fail-closed: unknown method names return `None`.
pub fn method_privilege(method: &str) -> Option<PrivilegeLevel> {
    match method {
        // Static ManageHardware methods (13)
        "SetChargeStartThreshold"
        | "SetChargeEndThreshold"
        | "SetChargeType"
        | "SetChargingProfile"
        | "SetChargingPriority"
        | "SetNVIDIAPowerOffset"
        | "SetWaterCoolerPumpVoltage"
        | "TurnOffWaterCoolerFan"
        | "TurnOffWaterCoolerPump"
        | "SetMuxBootMode"
        | "SetModeButtonAction"
        | "SetHotkeyAction"
        | "SetLightbarPowerLimitPercent" => Some(PrivilegeLevel::ManageHardware),

        // Payload-classified methods (fail closed to ManageHardware without payload) (14)
        "ApplyProfile"
        | "AddCustomProfile"
        | "SaveCustomProfile"
        | "UpdateCustomProfile"
        | "SetFanProfileCPU"
        | "SetFanProfileDGPU"
        | "SetWaterCoolerAutoControl"
        | "ApplyFanProfiles"
        | "SetFanProfile"
        | "SaveCustomFanProfile"
        | "EnableWaterCooler"
        | "SetWaterCoolerFanSpeed"
        | "SetPowerDeviceSettingsJSON"
        | "ExecuteActionJSON" => Some(PrivilegeLevel::ManageHardware),

        // Static Control methods (27)
        "SetManualPowerMode"
        | "SetActiveProfile"
        | "SetTempProfile"
        | "DeleteCustomProfile"
        | "SetDisplayBrightness"
        | "SetDisplayRefreshRate"
        | "ConsumeModeReapplyPending"
        | "SetWebcam"
        | "SetFnLockStatus"
        | "SetStateMap"
        | "SetBatchStateMap"
        | "RevertFanProfiles"
        | "DeleteCustomFanProfile"
        | "SetKeyboardBacklightStatesJSON"
        | "SaveCustomKeyboardProfile"
        | "DeleteCustomKeyboardProfile"
        | "SetLightbarSettingsJSON"
        | "TriggerLightbarAnimation"
        | "TriggerLightbarNotification"
        | "ScanPowerDevices"
        | "RegisterPowerRequest"
        | "UnregisterPowerRequest"
        | "SetWaterCoolerLEDColor"
        | "TurnOffWaterCoolerLED"
        | "SetSensorDataCollectionStatus"
        | "SetDGpuD0Metrics"
        | "SetMonitorHistoryHorizon" => Some(PrivilegeLevel::Control),

        // Static Read methods (82)
        "GetDeviceName"
        | "UccdVersion"
        | "IsDeviceSupported"
        | "GetSystemInfoJSON"
        | "GetDisplayModesJSON"
        | "GetDisplayBrightness"
        | "GetPrimeState"
        | "GetDGpuInfoValuesJSON"
        | "GetIGpuInfoValuesJSON"
        | "GetCpuPowerValuesJSON"
        | "GetCpuFrequencyLimitsJSON"
        | "GetCpuCoreCount"
        | "GetCpuTopologyJSON"
        | "GetCpuFrequencyMHz"
        | "GetAvailableGovernors"
        | "GetAvailableEPPs"
        | "GetActiveProfileJSON"
        | "GetProfilesJSON"
        | "GetCustomProfilesJSON"
        | "GetDefaultProfilesJSON"
        | "GetDefaultValuesProfileJSON"
        | "GetSettingsJSON"
        | "GetPowerState"
        | "GetPowerPolicyJSON"
        | "GetPowerDeviceSettingsJSON"
        | "GetPowerDeviceStatusJSON"
        | "GetLightbarSettingsJSON"
        | "GetLightbarStatusJSON"
        | "GetDriverHealthJSON"
        | "GetMuxStateJSON"
        | "GetFanProfileNames"
        | "GetFanProfile"
        | "GetFansMinSpeed"
        | "GetFansOffAvailable"
        | "HasTemporaryFanCurves"
        | "GetChargingProfilesAvailable"
        | "GetCurrentChargingProfile"
        | "GetChargingPrioritiesAvailable"
        | "GetCurrentChargingPriority"
        | "GetChargeStartAvailableThresholds"
        | "GetChargeEndAvailableThresholds"
        | "GetChargeStartThreshold"
        | "GetChargeEndThreshold"
        | "GetChargeType"
        | "GetFnLockSupported"
        | "GetFnLockStatus"
        | "GetNVIDIAPowerCTRLAvailable"
        | "GetNVIDIAPowerCTRLDefaultPowerLimit"
        | "GetNVIDIAPowerCTRLMaxPowerLimit"
        | "GetCTGPAdjustmentSupported"
        | "GetHwpDynamicBoostSupported"
        | "GetWaterCoolerAvailable"
        | "GetWaterCoolerSupported"
        | "GetWaterCoolerConnected"
        | "GetWaterCoolerFanSpeed"
        | "GetWaterCoolerPumpLevel"
        | "IsWaterCoolerEnabled"
        | "IsWaterCoolerAutoControlEnabled"
        | "GetKeyboardBacklightCapabilitiesJSON"
        | "GetKeyboardBacklightStatesJSON"
        | "ODMProfilesAvailable"
        | "ODMPowerLimitsJSON"
        | "GetMonitorHistoryHorizon"
        | "GetSensorDataCollectionStatus"
        | "GetFanDataCPU"
        | "GetFanDataGPU1"
        | "GetFanDataGPU2"
        | "GetCustomFanProfilesJSON"
        | "GetCustomKeyboardProfilesJSON"
        | "GetMonitorDataSince"
        | "GetWebcamSWStatus"
        | "WebcamSWAvailable"
        | "GetKeyboardBacklightControlSupported"
        | "GetForceYUV420OutputSwitchAvailable"
        | "GetIsX11"
        | "TuxedoWmiAvailable"
        | "FanHwmonAvailable"
        | "GetModeButtonAction"
        | "GetHotkeyActionsJSON"
        | "GetLightbarPowerLimitPercent"
        | "GetCapabilitiesJSON"
        | "GetActiveLeasesJSON"
        | "GetDiagnosticsJSON" => Some(PrivilegeLevel::Read),

        _ => None,
    }
}

/// Determines the [`IpcAccessLevel`] required to invoke `req`.
///
/// Delegates static method classification to the SSOT [`method_privilege`] table and narrows
/// payload-classified methods only when the validated request parameters prove no privileged
/// hardware mutation is requested. Strictly fail-closed: unknown method names return `None`.
pub fn required_access_level(req: &IpcRequest) -> Option<IpcAccessLevel> {
    match req.method.as_str() {
        "ApplyProfile" | "AddCustomProfile" | "SaveCustomProfile" | "UpdateCustomProfile" => {
            match str_param(&req.params, "profileJson")
                .or_else(|| str_param(&req.params, "profile_json"))
            {
                Some(profile_json) if !profile_requires_manage_hardware(profile_json) => {
                    Some(IpcAccessLevel::Control)
                }
                _ => Some(IpcAccessLevel::ManageHardware),
            }
        }

        "SetFanProfileCPU" | "SetFanProfileDGPU" => {
            match str_param(&req.params, "pointsJson")
                .or_else(|| str_param(&req.params, "points_json"))
            {
                Some(points_json) if !fan_points_require_manage_hardware(points_json) => {
                    Some(IpcAccessLevel::Control)
                }
                _ => Some(IpcAccessLevel::ManageHardware),
            }
        }

        "SetWaterCoolerAutoControl" => match bool_param(&req.params, "enabled") {
            Some(true) => Some(IpcAccessLevel::Control),
            _ => Some(IpcAccessLevel::ManageHardware),
        },

        "ApplyFanProfiles" => {
            let fan_json = str_param(&req.params, "fanProfilesJson")
                .or_else(|| str_param(&req.params, "fan_profiles_json"));
            match fan_json {
                Some(s) if !fan_profile_requires_manage_hardware(s) => {
                    Some(IpcAccessLevel::Control)
                }
                _ => Some(IpcAccessLevel::ManageHardware),
            }
        }

        "SetFanProfile" | "SaveCustomFanProfile" => match str_param(&req.params, "json") {
            Some(s) if !fan_profile_requires_manage_hardware(s) => Some(IpcAccessLevel::Control),
            _ => Some(IpcAccessLevel::ManageHardware),
        },

        "EnableWaterCooler" => match bool_param(&req.params, "enable") {
            Some(true) => Some(IpcAccessLevel::Control),
            _ => Some(IpcAccessLevel::ManageHardware),
        },

        "SetWaterCoolerFanSpeed" => {
            match i32_param(&req.params, "speed")
                .or_else(|| i32_param(&req.params, "duty_cycle_percent"))
            {
                Some(1..=100) => Some(IpcAccessLevel::Control),
                _ => Some(IpcAccessLevel::ManageHardware),
            }
        }

        "SetPowerDeviceSettingsJSON" => match str_param(&req.params, "json") {
            Some(s) if !power_device_settings_requires_manage_hardware(s) => {
                Some(IpcAccessLevel::Control)
            }
            _ => Some(IpcAccessLevel::ManageHardware),
        },

        "ExecuteActionJSON" => {
            let raw = str_param(&req.params, "requestJson")
                .or_else(|| str_param(&req.params, "request_json"));
            match raw.and_then(|s| {
                if s.len() > MAX_IPC_FRAME_BYTES {
                    return None;
                }
                ucc_contracts::ActionRequest::parse_pre_auth_and_privilege(s).ok()
            }) {
                Some((_parsed, base_required)) => Some(IpcAccessLevel::from(base_required)),
                None => Some(IpcAccessLevel::ManageHardware),
            }
        }

        method => method_privilege(method).map(IpcAccessLevel::from),
    }
}

const MAX_ERROR_REFLECT_CHARS: usize = 64;

fn truncate_error_value(s: &str) -> String {
    let mut chars = s.chars();
    let truncated: String = chars.by_ref().take(MAX_ERROR_REFLECT_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn check_payload_size(req_id: u64, param_name: &str, payload: &str) -> Result<(), IpcResponse> {
    if payload.len() > MAX_IPC_FRAME_BYTES {
        let actual = payload.len();
        return Err(IpcResponse::failure(
            req_id,
            format!(
                "param '{param_name}' exceeds max size of {MAX_IPC_FRAME_BYTES} bytes ({actual})"
            ),
        ));
    }
    Ok(())
}

fn check_identifier_size(req_id: u64, param_name: &str, value: &str) -> Result<(), IpcResponse> {
    if value.len() > MAX_IPC_IDENTIFIER_BYTES {
        let actual = value.len();
        return Err(IpcResponse::failure(
            req_id,
            format!(
                "param '{param_name}' ('{}') exceeds max length of {MAX_IPC_IDENTIFIER_BYTES} bytes ({actual})",
                truncate_error_value(value)
            ),
        ));
    }
    Ok(())
}

fn check_profile_label_size(req_id: u64, param_name: &str, value: &str) -> Result<(), IpcResponse> {
    if value.len() > crate::MAX_PROFILE_LABEL_BYTES {
        let actual = value.len();
        return Err(IpcResponse::failure(
            req_id,
            format!(
                "param '{param_name}' ('{}') exceeds max length of {} bytes ({actual})",
                truncate_error_value(value),
                crate::MAX_PROFILE_LABEL_BYTES
            ),
        ));
    }
    Ok(())
}

fn check_json_depth_param(req_id: u64, param_name: &str, payload: &str) -> Result<(), IpcResponse> {
    if let Err(err) = ucc_contracts::check_json_depth(payload, ucc_contracts::MAX_ACTION_JSON_DEPTH)
    {
        return Err(IpcResponse::failure(
            req_id,
            format!("param '{param_name}': {}", err.message),
        ));
    }
    Ok(())
}

/// Formats a clear authorization-denied message stating the exact required [`IpcAccessLevel`] (`F-27`).
#[must_use]
pub fn access_denied_message(method: &str, required: IpcAccessLevel) -> String {
    match required {
        IpcAccessLevel::Read => {
            format!("authorization denied: method '{method}' requires Read access")
        }
        IpcAccessLevel::Control => {
            format!("authorization denied: method '{method}' requires Control access")
        }
        IpcAccessLevel::ManageHardware => {
            format!(
                "authorization denied: method '{method}' requires privileged ManageHardware access"
            )
        }
    }
}

/// Dispatches a transport-agnostic [`IpcRequest`] onto [`UccdBackend`] with caller authorization.
///
/// Privileged hardware mutations (`ManageHardware`: TDP, `fan.useControl == false`, charging
/// thresholds/type, cTGP / NVIDIA power offset, manual pump voltage, turning off cooler fan/pump,
/// mode button remapping) require `caller_is_privileged == true`.
pub fn dispatch_json_rpc_authorized(
    backend: &dyn UccdBackend,
    req: &IpcRequest,
    caller_is_privileged: bool,
) -> IpcResponse {
    let caller = if caller_is_privileged {
        CallerIdentity::privileged("privileged")
    } else {
        CallerIdentity::interactive("interactive")
    };
    dispatch_json_rpc_with_identity(backend, req, &caller)
}

/// Dispatches a transport-agnostic [`IpcRequest`] onto [`UccdBackend`] using a full
/// [`CallerIdentity`].
pub fn dispatch_json_rpc_with_identity(
    backend: &dyn UccdBackend,
    req: &IpcRequest,
    caller: &CallerIdentity,
) -> IpcResponse {
    let clock = crate::clock::default_clock();
    let ingress_now = clock.now();
    dispatch_json_rpc_with_identity_and_clock(backend, req, caller, clock.as_ref(), ingress_now)
}

/// Dispatches an authorized JSON-RPC request using an explicit monotonic clock and ingress
/// timestamp captured before worker-pool queuing (`#56`, W-R5 P1-1).
pub fn dispatch_json_rpc_with_identity_and_clock(
    backend: &dyn UccdBackend,
    req: &IpcRequest,
    caller: &CallerIdentity,
    clock: &dyn crate::clock::MonotonicClock,
    ingress_now: std::time::Instant,
) -> IpcResponse {
    if !caller.is_local {
        return IpcResponse::failure(
            req.id,
            "authorization denied: remote callers are not permitted",
        );
    }
    fn value_within_depth(v: &serde_json::Value, max_depth: usize) -> bool {
        match v {
            serde_json::Value::Array(arr) => {
                max_depth > 0
                    && arr
                        .iter()
                        .all(|item| value_within_depth(item, max_depth - 1))
            }
            serde_json::Value::Object(map) => {
                max_depth > 0
                    && map
                        .values()
                        .all(|val| value_within_depth(val, max_depth - 1))
            }
            _ => true,
        }
    }
    if !value_within_depth(&req.params, ucc_contracts::MAX_ACTION_JSON_DEPTH) {
        return IpcResponse::failure(
            req.id,
            format!(
                "invalid params JSON depth: exceeds maximum nesting depth {}",
                ucc_contracts::MAX_ACTION_JSON_DEPTH
            ),
        );
    }

    // Single-pass parse/classify/validate for profile mutation RPCs to avoid double JSON parsing.
    let prevalidated_profile = matches!(
        req.method.as_str(),
        "ApplyProfile" | "AddCustomProfile" | "SaveCustomProfile" | "UpdateCustomProfile"
    );
    if prevalidated_profile {
        if let Some(profile_json) =
            str_param(&req.params, "profileJson").or_else(|| str_param(&req.params, "profile_json"))
        {
            if !caller.allows(IpcAccessLevel::Control) {
                return IpcResponse::failure(
                    req.id,
                    access_denied_message(&req.method, IpcAccessLevel::Control),
                );
            }
            match validate_and_classify_profile_json(profile_json) {
                Ok((_, requires_manage_hw)) => {
                    let required = if requires_manage_hw {
                        IpcAccessLevel::ManageHardware
                    } else {
                        IpcAccessLevel::Control
                    };
                    if !caller.allows(required) {
                        return IpcResponse::failure(
                            req.id,
                            access_denied_message(&req.method, required),
                        );
                    }
                    return dispatch_inner(
                        backend,
                        req,
                        caller,
                        true,
                        None,
                        None,
                        clock,
                        ingress_now,
                    );
                }
                Err(err) => {
                    let required = if profile_requires_manage_hardware(profile_json) {
                        IpcAccessLevel::ManageHardware
                    } else {
                        IpcAccessLevel::Control
                    };
                    if !caller.allows(required) {
                        return IpcResponse::failure(
                            req.id,
                            access_denied_message(&req.method, required),
                        );
                    }
                    return IpcResponse::failure(req.id, err);
                }
            }
        }
    }

    // Single-pass parse/classify for fan-profile mutations to avoid double JSON DOM parsing.
    let fan_json_param = match req.method.as_str() {
        "ApplyFanProfiles" => str_param(&req.params, "fanProfilesJson")
            .or_else(|| str_param(&req.params, "fan_profiles_json")),
        "SetFanProfile" | "SaveCustomFanProfile" => str_param(&req.params, "json"),
        _ => None,
    };
    if let Some(fan_json) = fan_json_param {
        if !caller.allows(IpcAccessLevel::Control) {
            return IpcResponse::failure(
                req.id,
                access_denied_message(&req.method, IpcAccessLevel::Control),
            );
        }
        let (pump_res, requires_manage_hw) = validate_and_classify_fan_profile_json(fan_json);
        let required = if requires_manage_hw {
            IpcAccessLevel::ManageHardware
        } else {
            IpcAccessLevel::Control
        };
        if !caller.allows(required) {
            return IpcResponse::failure(req.id, access_denied_message(&req.method, required));
        }
        return dispatch_inner(
            backend,
            req,
            caller,
            false,
            Some(pump_res),
            None,
            clock,
            ingress_now,
        );
    }

    // Single-pass parse/classify for ExecuteActionJSON to avoid double ActionRequest parsing.
    if req.method == "ExecuteActionJSON" {
        let reject_json = |err: ucc_contracts::ActionError| {
            let dto = ucc_contracts::ExecuteActionResponseDto {
                contract_version: ucc_contracts::CONTRACT_VERSION,
                correlation_id: 0,
                outcome: ucc_contracts::ActionOutcome::Rejected(err),
            };
            IpcResponse::success(
                req.id,
                Value::String(serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())),
            )
        };
        if !caller.allows(IpcAccessLevel::Read) {
            return reject_json(ucc_contracts::ActionError::non_retryable(
                ucc_contracts::ActionErrorCode::AuthDenied,
                access_denied_message(&req.method, IpcAccessLevel::Read),
            ));
        }
        let Some(request_json) = str_param(&req.params, "requestJson")
            .or_else(|| str_param(&req.params, "request_json"))
        else {
            return reject_json(ucc_contracts::ActionError::non_retryable(
                ucc_contracts::ActionErrorCode::ValidationError,
                "missing string param 'requestJson'",
            ));
        };
        if check_payload_size(req.id, "requestJson", request_json).is_err() {
            return reject_json(ucc_contracts::ActionError::non_retryable(
                ucc_contracts::ActionErrorCode::ValidationError,
                "requestJson exceeds payload limit",
            ));
        }
        let parsed = match ucc_contracts::ActionRequest::parse_raw_pre_auth(request_json) {
            Ok(parsed) => parsed,
            Err(mut err) => {
                if err.message.len() > 256 {
                    let mut cut = 256;
                    while cut > 0 && !err.message.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    err.message.truncate(cut);
                }
                return reject_json(err);
            }
        };
        match parsed.validate_pre_auth_and_privilege() {
            Ok(base_required) => {
                let required_level = match base_required {
                    ucc_contracts::PrivilegeLevel::Read => IpcAccessLevel::Read,
                    ucc_contracts::PrivilegeLevel::Control => IpcAccessLevel::Control,
                    ucc_contracts::PrivilegeLevel::ManageHardware => IpcAccessLevel::ManageHardware,
                    ucc_contracts::PrivilegeLevel::ManagePlugins => {
                        let dto = ucc_contracts::ExecuteActionResponseDto {
                            contract_version: ucc_contracts::CONTRACT_VERSION,
                            correlation_id: 0,
                            outcome: ucc_contracts::ActionOutcome::Rejected(
                                ucc_contracts::ActionError::non_retryable(
                                    ucc_contracts::ActionErrorCode::UnsupportedInVersion,
                                    "ManagePlugins actions are reserved and rejected in v1.1/v1.2",
                                ),
                            ),
                        };
                        return IpcResponse::success(
                            req.id,
                            Value::String(
                                serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string()),
                            ),
                        );
                    }
                };
                if !caller.allows(required_level) {
                    return reject_json(ucc_contracts::ActionError::non_retryable(
                        ucc_contracts::ActionErrorCode::AuthDenied,
                        access_denied_message(&req.method, required_level),
                    ));
                }
                return dispatch_inner(
                    backend,
                    req,
                    caller,
                    false,
                    None,
                    Some((parsed, base_required)),
                    clock,
                    ingress_now,
                );
            }
            Err(mut err) => {
                if !caller.allows(IpcAccessLevel::ManageHardware) {
                    let req_priv = parsed.best_effort_required_privilege();
                    if req_priv != ucc_contracts::PrivilegeLevel::ManagePlugins {
                        let required_level = match req_priv {
                            ucc_contracts::PrivilegeLevel::Read => IpcAccessLevel::Read,
                            ucc_contracts::PrivilegeLevel::Control => IpcAccessLevel::Control,
                            ucc_contracts::PrivilegeLevel::ManageHardware => {
                                IpcAccessLevel::ManageHardware
                            }
                            ucc_contracts::PrivilegeLevel::ManagePlugins => unreachable!(),
                        };
                        if !caller.allows(required_level) {
                            return reject_json(ucc_contracts::ActionError::non_retryable(
                                ucc_contracts::ActionErrorCode::AuthDenied,
                                access_denied_message(&req.method, required_level),
                            ));
                        }
                    }
                }
                if err.message.len() > 256 {
                    let mut cut = 256;
                    while cut > 0 && !err.message.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    err.message.truncate(cut);
                }
                return reject_json(err);
            }
        }
    }

    let Some(required) = required_access_level(req) else {
        return IpcResponse::failure(
            req.id,
            format!(
                "authorization denied: unknown IPC method '{}'",
                truncate_error_value(&req.method)
            ),
        );
    };

    if !caller.allows(required) {
        return IpcResponse::failure(req.id, access_denied_message(&req.method, required));
    }

    dispatch_inner(backend, req, caller, false, None, None, clock, ingress_now)
}

#[allow(clippy::too_many_arguments)]
fn dispatch_inner(
    backend: &dyn UccdBackend,
    req: &IpcRequest,
    caller: &CallerIdentity,
    profile_prevalidated: bool,
    prevalidated_fan_pump: Option<Result<(), String>>,
    preparsed_action: Option<(ucc_contracts::ActionRequest, ucc_contracts::PrivilegeLevel)>,
    clock: &dyn crate::clock::MonotonicClock,
    ingress_now: std::time::Instant,
) -> IpcResponse {
    let p = &req.params;
    match req.method.as_str() {
        // --- Read / Telemetry / Capabilities ---
        "GetDeviceName" => IpcResponse::success(req.id, Value::String(backend.get_device_name())),
        "UccdVersion" => IpcResponse::success(req.id, Value::String(backend.uccd_version())),
        "IsDeviceSupported" => {
            IpcResponse::success(req.id, Value::Bool(backend.is_device_supported()))
        }
        "GetSystemInfoJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_system_info_json()))
        }
        "GetDisplayModesJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_display_modes_json()))
        }
        "GetDisplayBrightness" => {
            IpcResponse::success(req.id, Value::from(backend.get_display_brightness()))
        }
        "GetPrimeState" => IpcResponse::success(req.id, Value::String(backend.get_prime_state())),
        "GetDGpuInfoValuesJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_dgpu_info_values_json()))
        }
        "GetIGpuInfoValuesJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_igpu_info_values_json()))
        }
        "GetCpuPowerValuesJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_cpu_power_values_json()))
        }
        "GetCpuFrequencyLimitsJSON" => IpcResponse::success(
            req.id,
            Value::String(backend.get_cpu_frequency_limits_json()),
        ),
        "GetCpuCoreCount" => {
            IpcResponse::success(req.id, Value::from(backend.get_cpu_core_count()))
        }
        "GetCpuTopologyJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_cpu_topology_json()))
        }
        "GetCpuFrequencyMHz" => {
            IpcResponse::success(req.id, Value::from(backend.get_cpu_frequency_mhz()))
        }
        "GetAvailableGovernors" => {
            IpcResponse::success(req.id, Value::String(backend.get_available_governors()))
        }
        "GetAvailableEPPs" => {
            IpcResponse::success(req.id, Value::String(backend.get_available_epps()))
        }
        "GetActiveProfileJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_active_profile_json()))
        }
        "GetProfilesJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_profiles_json()))
        }
        "GetCustomProfilesJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_custom_profiles_json()))
        }
        "GetDefaultProfilesJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_default_profiles_json()))
        }
        "GetDefaultValuesProfileJSON" => IpcResponse::success(
            req.id,
            Value::String(backend.get_default_values_profile_json()),
        ),
        "GetSettingsJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_settings_json()))
        }
        "GetPowerState" => IpcResponse::success(req.id, Value::String(backend.get_power_state())),
        "GetPowerPolicyJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_power_policy_json()))
        }
        "GetPowerDeviceSettingsJSON" => IpcResponse::success(
            req.id,
            Value::String(backend.get_power_device_settings_json()),
        ),
        "GetPowerDeviceStatusJSON" => IpcResponse::success(
            req.id,
            Value::String(backend.get_power_device_status_json()),
        ),
        "GetLightbarSettingsJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_lightbar_settings_json()))
        }
        "GetLightbarStatusJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_lightbar_status_json()))
        }
        "GetDriverHealthJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_driver_health_json()))
        }
        "GetMuxStateJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_mux_state_json()))
        }
        "SetMuxBootMode" => {
            let Some(mode) = str_param(p, "mode") else {
                return IpcResponse::failure(req.id, "missing string param 'mode'");
            };
            if let Err(resp) = check_identifier_size(req.id, "mode", mode) {
                return resp;
            }
            if !crate::is_valid_mux_boot_mode(mode) {
                return IpcResponse::failure(
                    req.id,
                    "invalid param 'mode' (expected dynamic, dgpu_only, igpu_only, or mshybrid)",
                );
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_mux_boot_mode(mode)))
        }
        "GetFanProfileNames" => {
            IpcResponse::success(req.id, Value::String(backend.get_fan_profile_names()))
        }
        "GetFanProfile" => {
            let Some(name) = str_param(p, "name") else {
                return IpcResponse::failure(req.id, "missing string param 'name'");
            };
            if let Err(resp) = check_profile_label_size(req.id, "name", name) {
                return resp;
            }
            IpcResponse::success(req.id, Value::String(backend.get_fan_profile(name)))
        }
        "GetFansMinSpeed" => {
            IpcResponse::success(req.id, Value::from(backend.get_fans_min_speed()))
        }
        "GetFansOffAvailable" => {
            IpcResponse::success(req.id, Value::Bool(backend.get_fans_off_available()))
        }
        "GetChargingProfilesAvailable" => IpcResponse::success(
            req.id,
            Value::String(backend.get_charging_profiles_available()),
        ),
        "GetCurrentChargingProfile" => IpcResponse::success(
            req.id,
            Value::String(backend.get_current_charging_profile()),
        ),
        "GetChargingPrioritiesAvailable" => IpcResponse::success(
            req.id,
            Value::String(backend.get_charging_priorities_available()),
        ),
        "GetCurrentChargingPriority" => IpcResponse::success(
            req.id,
            Value::String(backend.get_current_charging_priority()),
        ),
        "GetChargeStartAvailableThresholds" => IpcResponse::success(
            req.id,
            Value::String(backend.get_charge_start_available_thresholds()),
        ),
        "GetChargeEndAvailableThresholds" => IpcResponse::success(
            req.id,
            Value::String(backend.get_charge_end_available_thresholds()),
        ),
        "GetChargeStartThreshold" => {
            IpcResponse::success(req.id, Value::from(backend.get_charge_start_threshold()))
        }
        "GetChargeEndThreshold" => {
            IpcResponse::success(req.id, Value::from(backend.get_charge_end_threshold()))
        }
        "GetChargeType" => IpcResponse::success(req.id, Value::String(backend.get_charge_type())),
        "GetFnLockSupported" => {
            IpcResponse::success(req.id, Value::Bool(backend.get_fn_lock_supported()))
        }
        "GetFnLockStatus" => {
            IpcResponse::success(req.id, Value::Bool(backend.get_fn_lock_status()))
        }
        "GetNVIDIAPowerCTRLAvailable" => IpcResponse::success(
            req.id,
            Value::Bool(backend.get_nvidia_power_ctrl_available()),
        ),
        "GetNVIDIAPowerCTRLDefaultPowerLimit" => IpcResponse::success(
            req.id,
            Value::from(backend.get_nvidia_power_ctrl_default_power_limit()),
        ),
        "GetNVIDIAPowerCTRLMaxPowerLimit" => IpcResponse::success(
            req.id,
            Value::from(backend.get_nvidia_power_ctrl_max_power_limit()),
        ),
        "GetCTGPAdjustmentSupported" => {
            IpcResponse::success(req.id, Value::Bool(backend.get_ctgp_adjustment_supported()))
        }
        "GetHwpDynamicBoostSupported" => IpcResponse::success(
            req.id,
            Value::Bool(backend.get_hwp_dynamic_boost_supported()),
        ),
        "GetWaterCoolerAvailable" => {
            IpcResponse::success(req.id, Value::Bool(backend.get_water_cooler_available()))
        }
        "GetWaterCoolerSupported" => {
            IpcResponse::success(req.id, Value::Bool(backend.get_water_cooler_supported()))
        }
        "GetWaterCoolerConnected" => {
            IpcResponse::success(req.id, Value::Bool(backend.get_water_cooler_connected()))
        }
        "GetWaterCoolerFanSpeed" => {
            IpcResponse::success(req.id, Value::from(backend.get_water_cooler_fan_speed()))
        }
        "GetWaterCoolerPumpLevel" => {
            IpcResponse::success(req.id, Value::from(backend.get_water_cooler_pump_level()))
        }
        "IsWaterCoolerEnabled" => {
            IpcResponse::success(req.id, Value::Bool(backend.is_water_cooler_enabled()))
        }
        "IsWaterCoolerAutoControlEnabled" => IpcResponse::success(
            req.id,
            Value::Bool(backend.is_water_cooler_auto_control_enabled()),
        ),
        "GetKeyboardBacklightCapabilitiesJSON" => IpcResponse::success(
            req.id,
            Value::String(backend.get_keyboard_backlight_capabilities_json()),
        ),
        "GetKeyboardBacklightStatesJSON" => IpcResponse::success(
            req.id,
            Value::String(backend.get_keyboard_backlight_states_json()),
        ),
        "ODMProfilesAvailable" => {
            IpcResponse::success(req.id, Value::from(backend.odm_profiles_available()))
        }
        "ODMPowerLimitsJSON" => {
            IpcResponse::success(req.id, Value::String(backend.odm_power_limits_json()))
        }
        "GetMonitorHistoryHorizon" => {
            IpcResponse::success(req.id, Value::from(backend.get_monitor_history_horizon()))
        }
        "GetSensorDataCollectionStatus" => IpcResponse::success(
            req.id,
            Value::Bool(backend.get_sensor_data_collection_status()),
        ),
        "GetFanDataCPU" => {
            IpcResponse::success(req.id, fan_data_to_json(backend.get_fan_data_cpu()))
        }
        "GetFanDataGPU1" => {
            IpcResponse::success(req.id, fan_data_to_json(backend.get_fan_data_gpu1()))
        }
        "GetFanDataGPU2" => {
            IpcResponse::success(req.id, fan_data_to_json(backend.get_fan_data_gpu2()))
        }
        "GetCustomFanProfilesJSON" => IpcResponse::success(
            req.id,
            Value::String(backend.get_custom_fan_profiles_json()),
        ),
        "GetCustomKeyboardProfilesJSON" => IpcResponse::success(
            req.id,
            Value::String(backend.get_custom_keyboard_profiles_json()),
        ),
        "GetMonitorDataSince" => {
            let Some(since_timestamp_ms) =
                i64_param(p, "sinceTimestampMs").or_else(|| i64_param(p, "since_timestamp_ms"))
            else {
                return IpcResponse::failure(req.id, "missing int param 'sinceTimestampMs'");
            };
            if since_timestamp_ms < 0 {
                return IpcResponse::failure(
                    req.id,
                    "param 'sinceTimestampMs' must be non-negative",
                );
            }
            IpcResponse::success(
                req.id,
                Value::from(backend.get_monitor_data_since(since_timestamp_ms)),
            )
        }
        "GetWebcamSWStatus" => {
            IpcResponse::success(req.id, Value::Bool(backend.get_webcam_sw_status()))
        }
        "WebcamSWAvailable" => {
            IpcResponse::success(req.id, Value::Bool(backend.webcam_sw_available()))
        }
        "GetKeyboardBacklightControlSupported" => IpcResponse::success(
            req.id,
            Value::Bool(backend.get_keyboard_backlight_control_supported()),
        ),
        "GetForceYUV420OutputSwitchAvailable" => IpcResponse::success(
            req.id,
            Value::Bool(backend.get_force_yuv420_output_switch_available()),
        ),
        "GetIsX11" => IpcResponse::success(req.id, Value::Bool(backend.get_is_x11())),
        "TuxedoWmiAvailable" => {
            IpcResponse::success(req.id, Value::Bool(backend.tuxedo_wmi_available()))
        }
        "FanHwmonAvailable" => {
            IpcResponse::success(req.id, Value::Bool(backend.fan_hwmon_available()))
        }
        "GetModeButtonAction" => {
            IpcResponse::success(req.id, Value::String(backend.get_mode_button_action()))
        }
        "GetHotkeyActionsJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_hotkey_actions_json()))
        }
        "GetLightbarPowerLimitPercent" => IpcResponse::success(
            req.id,
            Value::Number(backend.get_lightbar_power_limit_percent().into()),
        ),
        "GetCapabilitiesJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_capabilities_json()))
        }
        "GetActiveLeasesJSON" => IpcResponse::success(
            req.id,
            Value::String(backend.get_active_leases_json(&caller.principal, None)),
        ),
        "GetDiagnosticsJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_diagnostics_json()))
        }
        "ExecuteActionJSON" => {
            let Some(request_json) =
                str_param(p, "requestJson").or_else(|| str_param(p, "request_json"))
            else {
                let dto = ucc_contracts::ExecuteActionResponseDto {
                    contract_version: ucc_contracts::CONTRACT_VERSION,
                    correlation_id: 0,
                    outcome: ucc_contracts::ActionOutcome::Rejected(
                        ucc_contracts::ActionError::non_retryable(
                            ucc_contracts::ActionErrorCode::ValidationError,
                            "missing string param 'requestJson'",
                        ),
                    ),
                };
                return IpcResponse::success(
                    req.id,
                    Value::String(serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())),
                );
            };
            let (parsed, required) = match preparsed_action {
                Some(pair) => pair,
                None => {
                    if let Err(resp) = check_payload_size(req.id, "requestJson", request_json) {
                        return resp;
                    }
                    if let Err(resp) = check_json_depth_param(req.id, "requestJson", request_json) {
                        return resp;
                    }
                    let (parsed, base_required) =
                        match ucc_contracts::ActionRequest::parse_pre_auth_and_privilege(
                            request_json,
                        ) {
                            Ok(pair) => pair,
                            Err(mut err) => {
                                if err.message.len() > 256 {
                                    let mut cut = 256;
                                    while cut > 0 && !err.message.is_char_boundary(cut) {
                                        cut -= 1;
                                    }
                                    err.message.truncate(cut);
                                }
                                let dto = ucc_contracts::ExecuteActionResponseDto {
                                    contract_version: ucc_contracts::CONTRACT_VERSION,
                                    correlation_id: 0,
                                    outcome: ucc_contracts::ActionOutcome::Rejected(err),
                                };
                                return IpcResponse::success(
                                    req.id,
                                    Value::String(
                                        serde_json::to_string(&dto)
                                            .unwrap_or_else(|_| "{}".to_string()),
                                    ),
                                );
                            }
                        };
                    let required = base_required;
                    (parsed, required)
                }
            };
            if required == ucc_contracts::PrivilegeLevel::ManagePlugins {
                let dto = ucc_contracts::ExecuteActionResponseDto {
                    contract_version: ucc_contracts::CONTRACT_VERSION,
                    correlation_id: 0,
                    outcome: ucc_contracts::ActionOutcome::Rejected(
                        ucc_contracts::ActionError::non_retryable(
                            ucc_contracts::ActionErrorCode::UnsupportedInVersion,
                            "ManagePlugins actions are reserved and rejected in v1.1/v1.2",
                        ),
                    ),
                };
                return IpcResponse::success(
                    req.id,
                    Value::String(serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())),
                );
            }
            let granted = if caller.is_privileged {
                ucc_contracts::PrivilegeLevel::ManageHardware
            } else {
                match required {
                    ucc_contracts::PrivilegeLevel::Read => ucc_contracts::PrivilegeLevel::Read,
                    _ => ucc_contracts::PrivilegeLevel::Control,
                }
            };
            let deadline = parsed
                .deadline_ms
                .and_then(|ms| ingress_now.checked_add(std::time::Duration::from_millis(ms)));
            let remaining_budget = deadline.map(|dl| dl.saturating_duration_since(clock.now()));
            if remaining_budget.is_some_and(|rem| rem.is_zero()) {
                let dto = ucc_contracts::ExecuteActionResponseDto {
                    contract_version: ucc_contracts::CONTRACT_VERSION,
                    correlation_id: 0,
                    outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                };
                return IpcResponse::success(
                    req.id,
                    Value::String(serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())),
                );
            }
            IpcResponse::success(
                req.id,
                Value::String(backend.execute_action_json_with_deadline(
                    request_json,
                    &caller.principal,
                    None,
                    granted,
                    true,
                    deadline,
                    remaining_budget,
                )),
            )
        }

        // --- Control ---
        "SetManualPowerMode" => {
            let Some(mode) = str_param(p, "mode").or_else(|| str_param(p, "mode_val")) else {
                return IpcResponse::failure(req.id, "missing string param 'mode'");
            };
            if let Err(resp) = check_identifier_size(req.id, "mode", mode) {
                return resp;
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_manual_power_mode(mode)))
        }
        "SetActiveProfile" => {
            let Some(id) = str_param(p, "id").or_else(|| str_param(p, "profile_id")) else {
                return IpcResponse::failure(req.id, "missing string param 'id'");
            };
            if let Err(resp) = check_profile_label_size(req.id, "id", id) {
                return resp;
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_active_profile(id)))
        }
        "SetTempProfile" => {
            let Some(profile_name) =
                str_param(p, "profileName").or_else(|| str_param(p, "profile_name"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'profileName'");
            };
            if let Err(resp) = check_profile_label_size(req.id, "profileName", profile_name) {
                return resp;
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_temp_profile(profile_name)))
        }
        "ApplyProfile" => {
            let Some(profile_json) =
                str_param(p, "profileJson").or_else(|| str_param(p, "profile_json"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'profileJson'");
            };
            if !profile_prevalidated {
                if let Err(err) = validate_profile_json(profile_json) {
                    return IpcResponse::failure(req.id, err);
                }
            }
            IpcResponse::success(req.id, Value::Bool(backend.apply_profile(profile_json)))
        }
        "AddCustomProfile" => {
            let Some(profile_json) =
                str_param(p, "profileJson").or_else(|| str_param(p, "profile_json"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'profileJson'");
            };
            if !profile_prevalidated {
                if let Err(err) = validate_profile_json(profile_json) {
                    return IpcResponse::failure(req.id, err);
                }
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.add_custom_profile(profile_json)),
            )
        }
        "SaveCustomProfile" => {
            let Some(profile_json) =
                str_param(p, "profileJson").or_else(|| str_param(p, "profile_json"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'profileJson'");
            };
            if !profile_prevalidated {
                if let Err(err) = validate_profile_json(profile_json) {
                    return IpcResponse::failure(req.id, err);
                }
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.save_custom_profile(profile_json)),
            )
        }
        "UpdateCustomProfile" => {
            let Some(profile_json) =
                str_param(p, "profileJson").or_else(|| str_param(p, "profile_json"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'profileJson'");
            };
            if !profile_prevalidated {
                if let Err(err) = validate_profile_json(profile_json) {
                    return IpcResponse::failure(req.id, err);
                }
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.update_custom_profile(profile_json)),
            )
        }
        "DeleteCustomProfile" => {
            let Some(profile_id) = str_param(p, "profileId").or_else(|| str_param(p, "profile_id"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'profileId'");
            };
            if let Err(resp) = check_profile_label_size(req.id, "profileId", profile_id) {
                return resp;
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.delete_custom_profile(profile_id)),
            )
        }
        "SetDisplayBrightness" => {
            let Some(brightness) = i32_param(p, "brightness") else {
                return IpcResponse::failure(req.id, "missing int param 'brightness'");
            };
            if !(0..=100).contains(&brightness) {
                return IpcResponse::failure(
                    req.id,
                    format!("brightness {brightness} out of range 0..=100"),
                );
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_display_brightness(brightness)),
            )
        }
        "SetDisplayRefreshRate" => {
            let Some(display) = str_param(p, "display") else {
                return IpcResponse::failure(req.id, "missing string param 'display'");
            };
            if let Err(resp) = check_identifier_size(req.id, "display", display) {
                return resp;
            }
            if display.trim().is_empty() {
                return IpcResponse::failure(req.id, "param 'display' must not be empty");
            }
            let Some(refresh_rate) =
                i32_param(p, "refreshRate").or_else(|| i32_param(p, "refresh_rate"))
            else {
                return IpcResponse::failure(req.id, "missing int param 'refreshRate'");
            };
            if !(1..=1000).contains(&refresh_rate) {
                return IpcResponse::failure(
                    req.id,
                    format!("refreshRate {refresh_rate} out of range 1..=1000"),
                );
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_display_refresh_rate(display, refresh_rate)),
            )
        }
        "ConsumeModeReapplyPending" => {
            IpcResponse::success(req.id, Value::Bool(backend.consume_mode_reapply_pending()))
        }
        "SaveCustomFanProfile" => {
            let Some(id) = str_param(p, "id") else {
                return IpcResponse::failure(req.id, "missing string param 'id'");
            };
            if !crate::is_valid_profile_label(id) {
                return IpcResponse::failure(req.id, "invalid or oversized 'id'");
            }
            let Some(name) = str_param(p, "name") else {
                return IpcResponse::failure(req.id, "missing string param 'name'");
            };
            if !crate::is_valid_profile_label(name) {
                return IpcResponse::failure(req.id, "invalid or oversized 'name'");
            }
            let Some(json_str) = str_param(p, "json") else {
                return IpcResponse::failure(req.id, "missing string param 'json'");
            };
            if let Err(resp) = check_payload_size(req.id, "json", json_str) {
                return resp;
            }
            let pump_res =
                prevalidated_fan_pump.unwrap_or_else(|| validate_fan_profile_pump_table(json_str));
            if let Err(err) = pump_res {
                return IpcResponse::failure(req.id, err);
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.save_custom_fan_profile(id, name, json_str)),
            )
        }
        "DeleteCustomFanProfile" => {
            let Some(id) = str_param(p, "id") else {
                return IpcResponse::failure(req.id, "missing string param 'id'");
            };
            if !crate::is_valid_profile_label(id) {
                return IpcResponse::failure(req.id, "invalid or oversized 'id'");
            }
            IpcResponse::success(req.id, Value::Bool(backend.delete_custom_fan_profile(id)))
        }
        "SaveCustomKeyboardProfile" => {
            let Some(id) = str_param(p, "id") else {
                return IpcResponse::failure(req.id, "missing string param 'id'");
            };
            if !crate::is_valid_profile_label(id) {
                return IpcResponse::failure(req.id, "invalid or oversized 'id'");
            }
            let Some(name) = str_param(p, "name") else {
                return IpcResponse::failure(req.id, "missing string param 'name'");
            };
            if !crate::is_valid_profile_label(name) {
                return IpcResponse::failure(req.id, "invalid or oversized 'name'");
            }
            let Some(json_str) = str_param(p, "json") else {
                return IpcResponse::failure(req.id, "missing string param 'json'");
            };
            if let Err(resp) = check_payload_size(req.id, "json", json_str) {
                return resp;
            }
            if let Err(resp) = check_json_depth_param(req.id, "json", json_str) {
                return resp;
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.save_custom_keyboard_profile(id, name, json_str)),
            )
        }
        "DeleteCustomKeyboardProfile" => {
            let Some(id) = str_param(p, "id") else {
                return IpcResponse::failure(req.id, "missing string param 'id'");
            };
            if !crate::is_valid_profile_label(id) {
                return IpcResponse::failure(req.id, "invalid or oversized 'id'");
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.delete_custom_keyboard_profile(id)),
            )
        }
        "SetWebcam" => {
            let Some(enabled) = bool_param(p, "enabled") else {
                return IpcResponse::failure(req.id, "missing bool param 'enabled'");
            };
            IpcResponse::success(req.id, Value::Bool(backend.set_webcam(enabled)))
        }
        "SetFnLockStatus" => {
            let Some(status) = bool_param(p, "status") else {
                return IpcResponse::failure(req.id, "missing bool param 'status'");
            };
            match backend.set_fn_lock_status(status) {
                Ok(()) => IpcResponse::success(req.id, Value::Bool(true)),
                Err(err) => IpcResponse::failure(req.id, truncate_error_value(&err)),
            }
        }
        "SetStateMap" => {
            let Some(state) = str_param(p, "state") else {
                return IpcResponse::failure(req.id, "missing string param 'state'");
            };
            if let Err(resp) = check_identifier_size(req.id, "state", state) {
                return resp;
            }
            let Some(profile_id) = str_param(p, "profileId").or_else(|| str_param(p, "profile_id"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'profileId'");
            };
            if let Err(resp) = check_profile_label_size(req.id, "profileId", profile_id) {
                return resp;
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_state_map(state, profile_id)),
            )
        }
        "SetBatchStateMap" => {
            let Some(state_map_json) =
                str_param(p, "stateMapJson").or_else(|| str_param(p, "state_map_json"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'stateMapJson'");
            };
            if let Err(resp) = check_payload_size(req.id, "stateMapJson", state_map_json) {
                return resp;
            }
            if let Err(resp) = check_json_depth_param(req.id, "stateMapJson", state_map_json) {
                return resp;
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_batch_state_map(state_map_json)),
            )
        }
        "SetFanProfileCPU" => {
            let Some(points_json) =
                str_param(p, "pointsJson").or_else(|| str_param(p, "points_json"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'pointsJson'");
            };
            if let Err(resp) = check_payload_size(req.id, "pointsJson", points_json) {
                return resp;
            }
            if let Err(msg) = validate_fan_points_json(points_json) {
                return IpcResponse::failure(req.id, msg);
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_fan_profile_cpu(points_json)),
            )
        }
        "SetFanProfileDGPU" => {
            let Some(points_json) =
                str_param(p, "pointsJson").or_else(|| str_param(p, "points_json"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'pointsJson'");
            };
            if let Err(resp) = check_payload_size(req.id, "pointsJson", points_json) {
                return resp;
            }
            if let Err(msg) = validate_fan_points_json(points_json) {
                return IpcResponse::failure(req.id, msg);
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_fan_profile_dgpu(points_json)),
            )
        }
        "ApplyFanProfiles" => {
            let Some(fan_profiles_json) =
                str_param(p, "fanProfilesJson").or_else(|| str_param(p, "fan_profiles_json"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'fanProfilesJson'");
            };
            if let Err(resp) = check_payload_size(req.id, "fanProfilesJson", fan_profiles_json) {
                return resp;
            }
            let pump_res = prevalidated_fan_pump
                .unwrap_or_else(|| validate_fan_profile_pump_table(fan_profiles_json));
            if let Err(err) = pump_res {
                return IpcResponse::failure(req.id, err);
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.apply_fan_profiles(fan_profiles_json)),
            )
        }
        "RevertFanProfiles" => {
            IpcResponse::success(req.id, Value::Bool(backend.revert_fan_profiles()))
        }
        "HasTemporaryFanCurves" => {
            IpcResponse::success(req.id, Value::Bool(backend.has_temporary_fan_curves()))
        }
        "SetFanProfile" => {
            let Some(name) = str_param(p, "name") else {
                return IpcResponse::failure(req.id, "missing string param 'name'");
            };
            if let Err(resp) = check_profile_label_size(req.id, "name", name) {
                return resp;
            }
            let Some(json_str) = str_param(p, "json") else {
                return IpcResponse::failure(req.id, "missing string param 'json'");
            };
            if let Err(resp) = check_payload_size(req.id, "json", json_str) {
                return resp;
            }
            let pump_res =
                prevalidated_fan_pump.unwrap_or_else(|| validate_fan_profile_pump_table(json_str));
            if let Err(err) = pump_res {
                return IpcResponse::failure(req.id, err);
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_fan_profile(name, json_str)))
        }
        "SetKeyboardBacklightStatesJSON" => {
            let Some(json_str) =
                str_param(p, "json").or_else(|| str_param(p, "keyboard_backlight_states_json"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'json'");
            };
            if let Err(resp) = check_payload_size(req.id, "json", json_str) {
                return resp;
            }
            if let Err(resp) = check_json_depth_param(req.id, "json", json_str) {
                return resp;
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_keyboard_backlight_states_json(json_str)),
            )
        }
        "SetLightbarSettingsJSON" => {
            let Some(json_str) = str_param(p, "json") else {
                return IpcResponse::failure(req.id, "missing string param 'json'");
            };
            if let Err(resp) = check_payload_size(req.id, "json", json_str) {
                return resp;
            }
            if let Err(resp) = check_json_depth_param(req.id, "json", json_str) {
                return resp;
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_lightbar_settings_json(json_str)),
            )
        }
        "TriggerLightbarAnimation" => {
            let Some(force) = bool_param(p, "force") else {
                return IpcResponse::failure(req.id, "missing bool param 'force'");
            };
            IpcResponse::success(
                req.id,
                Value::Bool(backend.trigger_lightbar_animation(force)),
            )
        }
        "TriggerLightbarNotification" => {
            let Some(dnd_active) =
                bool_param(p, "dndActive").or_else(|| bool_param(p, "dnd_active"))
            else {
                return IpcResponse::failure(req.id, "missing bool param 'dnd_active'");
            };
            IpcResponse::success(
                req.id,
                Value::Bool(backend.trigger_lightbar_notification(dnd_active)),
            )
        }
        "SetPowerDeviceSettingsJSON" => {
            let Some(json_str) = str_param(p, "json") else {
                return IpcResponse::failure(req.id, "missing string param 'json'");
            };
            if let Err(resp) = check_payload_size(req.id, "json", json_str) {
                return resp;
            }
            if let Err(resp) = check_json_depth_param(req.id, "json", json_str) {
                return resp;
            }
            if validate_and_classify_power_device_settings_json(json_str).is_err() {
                return IpcResponse::success(req.id, Value::Bool(false));
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_power_device_settings_json(json_str)),
            )
        }
        "ScanPowerDevices" => {
            IpcResponse::success(req.id, Value::Bool(backend.scan_power_devices()))
        }
        "RegisterPowerRequest" => {
            let Some(name) = str_param(p, "name") else {
                return IpcResponse::failure(req.id, "missing string param 'name'");
            };
            if let Err(resp) = check_identifier_size(req.id, "name", name) {
                return resp;
            }
            let Some(reason) = str_param(p, "reason") else {
                return IpcResponse::failure(req.id, "missing string param 'reason'");
            };
            if reason.len() > crate::MAX_POWER_REQUEST_REASON_BYTES {
                return IpcResponse::failure(
                    req.id,
                    format!(
                        "param 'reason' exceeds {} bytes",
                        crate::MAX_POWER_REQUEST_REASON_BYTES
                    ),
                );
            }
            let mode = match p.get("mode") {
                Some(v) => match v.as_str() {
                    Some(s) => s,
                    None => {
                        return IpcResponse::failure(req.id, "param 'mode' must be a string");
                    }
                },
                None => match str_param(p, "mode_val") {
                    Some(s) => s,
                    None => {
                        return IpcResponse::failure(req.id, "missing string param 'mode'");
                    }
                },
            };
            if let Err(resp) = check_identifier_size(req.id, "mode", mode) {
                return resp;
            }
            if !crate::is_valid_power_request_mode(mode) {
                return IpcResponse::failure(
                    req.id,
                    "invalid param 'mode' (expected '', 'ac', 'type_c', or 'bat')",
                );
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.register_power_request_with_sender(
                    &caller.principal,
                    name,
                    reason,
                    mode,
                )),
            )
        }
        "UnregisterPowerRequest" => {
            let Some(name) = str_param(p, "name") else {
                return IpcResponse::failure(req.id, "missing string param 'name'");
            };
            if let Err(resp) = check_identifier_size(req.id, "name", name) {
                return resp;
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.unregister_power_request_with_sender(&caller.principal, name)),
            )
        }
        "EnableWaterCooler" => {
            let Some(enable) = bool_param(p, "enable") else {
                return IpcResponse::failure(req.id, "missing bool param 'enable'");
            };
            IpcResponse::success(req.id, Value::Bool(backend.enable_water_cooler(enable)))
        }
        "SetWaterCoolerFanSpeed" => {
            let Some(speed) = i32_param(p, "speed").or_else(|| i32_param(p, "duty_cycle_percent"))
            else {
                return IpcResponse::failure(req.id, "missing int param 'speed'");
            };
            if !(0..=100).contains(&speed) {
                return IpcResponse::failure(
                    req.id,
                    format!("water cooler fan speed {speed} out of range 0..=100"),
                );
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_water_cooler_fan_speed(speed)),
            )
        }
        "SetWaterCoolerLEDColor" => {
            let Some(red) = i32_param(p, "red") else {
                return IpcResponse::failure(req.id, "missing int param 'red'");
            };
            let Some(green) = i32_param(p, "green") else {
                return IpcResponse::failure(req.id, "missing int param 'green'");
            };
            let Some(blue) = i32_param(p, "blue") else {
                return IpcResponse::failure(req.id, "missing int param 'blue'");
            };
            let Some(mode) = i32_param(p, "mode").or_else(|| i32_param(p, "mode_val")) else {
                return IpcResponse::failure(req.id, "missing int param 'mode'");
            };
            if !(0..=255).contains(&red)
                || !(0..=255).contains(&green)
                || !(0..=255).contains(&blue)
                || !(0..=3).contains(&mode)
            {
                return IpcResponse::failure(
                    req.id,
                    format!(
                        "water cooler LED color/mode out of range (rgb 0..=255, mode 0..=3): ({red},{green},{blue},{mode})"
                    ),
                );
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_water_cooler_led_color(red, green, blue, mode)),
            )
        }
        "TurnOffWaterCoolerLED" => {
            IpcResponse::success(req.id, Value::Bool(backend.turn_off_water_cooler_led()))
        }
        "TurnOffWaterCoolerFan" => {
            IpcResponse::success(req.id, Value::Bool(backend.turn_off_water_cooler_fan()))
        }
        "TurnOffWaterCoolerPump" => {
            IpcResponse::success(req.id, Value::Bool(backend.turn_off_water_cooler_pump()))
        }
        "SetWaterCoolerAutoControl" => {
            let Some(enabled) = bool_param(p, "enabled") else {
                return IpcResponse::failure(req.id, "missing bool param 'enabled'");
            };
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_water_cooler_auto_control(enabled)),
            )
        }
        "SetSensorDataCollectionStatus" => {
            let Some(status) = bool_param(p, "status") else {
                return IpcResponse::failure(req.id, "missing bool param 'status'");
            };
            match backend.set_sensor_data_collection_status(status) {
                Ok(()) => IpcResponse::success(req.id, Value::Bool(true)),
                Err(err) => IpcResponse::failure(req.id, truncate_error_value(&err)),
            }
        }
        "SetDGpuD0Metrics" => {
            let Some(status) = bool_param(p, "status") else {
                return IpcResponse::failure(req.id, "missing bool param 'status'");
            };
            match backend.set_dgpu_d0_metrics(status) {
                Ok(()) => IpcResponse::success(req.id, Value::Bool(true)),
                Err(err) => IpcResponse::failure(req.id, truncate_error_value(&err)),
            }
        }
        "SetMonitorHistoryHorizon" => {
            let Some(seconds) = i32_param(p, "seconds") else {
                return IpcResponse::failure(req.id, "missing int param 'seconds'");
            };
            if !(1..=86_400).contains(&seconds) {
                return IpcResponse::failure(
                    req.id,
                    format!("monitor history horizon {seconds} out of range 1..=86400"),
                );
            }
            match backend.set_monitor_history_horizon(seconds) {
                Ok(()) => IpcResponse::success(req.id, Value::Bool(true)),
                Err(err) => IpcResponse::failure(req.id, truncate_error_value(&err)),
            }
        }

        // --- Privileged (ManageHardware) ---
        "SetChargingProfile" => {
            let Some(profile) =
                str_param(p, "profile").or_else(|| str_param(p, "profile_descriptor"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'profile'");
            };
            if let Err(resp) = check_identifier_size(req.id, "profile", profile) {
                return resp;
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_charging_profile(profile)))
        }
        "SetChargingPriority" => {
            let Some(priority) =
                str_param(p, "priority").or_else(|| str_param(p, "priority_descriptor"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'priority'");
            };
            if let Err(resp) = check_identifier_size(req.id, "priority", priority) {
                return resp;
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_charging_priority(priority)))
        }
        "SetChargeStartThreshold" => {
            let Some(value) = i32_param(p, "value") else {
                return IpcResponse::failure(req.id, "missing int param 'value'");
            };
            if !crate::CHARGE_START_THRESHOLD_RANGE.contains(&value) {
                return IpcResponse::failure(
                    req.id,
                    format!("charge start threshold {value} out of range 20..=95"),
                );
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_charge_start_threshold(value)),
            )
        }
        "SetChargeEndThreshold" => {
            let Some(value) = i32_param(p, "value") else {
                return IpcResponse::failure(req.id, "missing int param 'value'");
            };
            if !crate::CHARGE_END_THRESHOLD_RANGE.contains(&value) {
                return IpcResponse::failure(
                    req.id,
                    format!("charge end threshold {value} out of range 20..=100"),
                );
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_charge_end_threshold(value)))
        }
        "SetChargeType" => {
            let Some(charge_type) = str_param(p, "chargeType").or_else(|| str_param(p, "type_val"))
            else {
                return IpcResponse::failure(req.id, "missing string param 'chargeType'");
            };
            if let Err(resp) = check_identifier_size(req.id, "chargeType", charge_type) {
                return resp;
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_charge_type(charge_type)))
        }
        "SetNVIDIAPowerOffset" => {
            let Some(offset) = i32_param(p, "offset") else {
                return IpcResponse::failure(req.id, "missing int param 'offset'");
            };
            if !crate::NVIDIA_POWER_OFFSET_RANGE.contains(&offset) {
                return IpcResponse::failure(
                    req.id,
                    format!(
                        "NVIDIA power offset {offset} out of range {}..={}",
                        crate::NVIDIA_POWER_OFFSET_MIN_W,
                        crate::NVIDIA_POWER_OFFSET_MAX_W
                    ),
                );
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_nvidia_power_offset(offset)))
        }
        "SetModeButtonAction" => {
            let Some(action) = str_param(p, "action") else {
                return IpcResponse::failure(req.id, "missing string param 'action'");
            };
            if let Err(resp) = check_identifier_size(req.id, "action", action) {
                return resp;
            }
            if !is_valid_mode_button_action(action) {
                return IpcResponse::failure(
                    req.id,
                    format!(
                        "invalid mode button action '{}'; valid actions are: {}",
                        truncate_error_value(action),
                        VALID_MODE_BUTTON_ACTIONS.join(", ")
                    ),
                );
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_mode_button_action(action.to_string())),
            )
        }
        "SetLightbarPowerLimitPercent" => {
            let Some(percent) = i32_param(p, "percent") else {
                return IpcResponse::failure(req.id, "missing integer param 'percent'");
            };
            let min_pct = i32::from(ucc_core::MIN_LIGHTBAR_POWER_LIMIT_PERCENT);
            let max_pct = i32::from(ucc_core::MAX_LIGHTBAR_POWER_LIMIT_PERCENT);
            if !(min_pct..=max_pct).contains(&percent) {
                return IpcResponse::failure(
                    req.id,
                    format!(
                        "invalid lightbar power limit percent {percent}; expected {min_pct}..={max_pct}"
                    ),
                );
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_lightbar_power_limit_percent(percent)),
            )
        }
        "SetHotkeyAction" => {
            let Some(key) = str_param(p, "key") else {
                return IpcResponse::failure(req.id, "missing string param 'key'");
            };
            if let Err(resp) = check_identifier_size(req.id, "key", key) {
                return resp;
            }
            let Some(action) = str_param(p, "action") else {
                return IpcResponse::failure(req.id, "missing string param 'action'");
            };
            if let Err(resp) = check_identifier_size(req.id, "action", action) {
                return resp;
            }
            if !is_valid_hotkey_id(key) {
                return IpcResponse::failure(
                    req.id,
                    format!(
                        "invalid hotkey id '{}'; valid ids are: {}",
                        truncate_error_value(key),
                        VALID_HOTKEY_IDS.join(", ")
                    ),
                );
            }
            if !is_valid_hotkey_action(action) {
                return IpcResponse::failure(
                    req.id,
                    format!(
                        "invalid hotkey action '{}'; valid actions are: {}",
                        truncate_error_value(action),
                        VALID_HOTKEY_ACTIONS.join(", ")
                    ),
                );
            }
            if action == "firmware" && key != "mode_button" {
                return IpcResponse::failure(
                    req.id,
                    format!(
                        "hotkey action 'firmware' is only valid for 'mode_button', not '{}'",
                        truncate_error_value(key)
                    ),
                );
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_hotkey_action(key.to_string(), action.to_string())),
            )
        }
        "SetWaterCoolerPumpVoltage" => {
            let Some(voltage) = i32_param(p, "voltage").or_else(|| i32_param(p, "voltage_code"))
            else {
                return IpcResponse::failure(req.id, "missing int param 'voltage'");
            };
            if voltage == FORBIDDEN_PUMP_VOLTAGE_CODE {
                return IpcResponse::failure(
                    req.id,
                    "pump voltage code 1 (V12) is forbidden; valid manual codes are 0, 2, 3, 4",
                );
            }
            if !is_valid_pump_voltage_code(voltage) {
                return IpcResponse::failure(
                    req.id,
                    format!(
                        "invalid pump voltage code {voltage}; valid manual codes are 0, 2, 3, 4"
                    ),
                );
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_water_cooler_pump_voltage(voltage)),
            )
        }

        other => IpcResponse::failure(
            req.id,
            format!("unknown IPC method '{}'", truncate_error_value(other)),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::DefaultUccdBackend;
    use serde_json::json;

    #[test]
    fn wc_fan_table_empty_array_matches_contracts_while_fan_points_fail_closed() {
        assert!(!wc_fan_table_has_zero_speed(&json!([])));
        assert!(fan_points_require_manage_hardware("[]"));
        assert!(validate_and_classify_fan_points_json("[]").is_err());
    }

    #[test]
    fn fan_profile_authz_precedence_runs_even_on_pump_error() {
        let backend = DefaultUccdBackend::new();
        // Forbidden pump voltage (speed 4 > 3) triggers pump_res.is_err(), AND requires ManageHardware.
        // Control-only caller must receive access denied rather than the pump validation error.
        let req = IpcRequest {
            id: 77,
            method: "ApplyFanProfiles".to_string(),
            params: json!({
                "fanProfilesJson": r#"{"name":"Bad","tablePump":[{"temp":40,"speed":4}]}"#
            }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, false);
        assert!(!resp.ok);
        let err = resp.error.unwrap_or_default();
        assert_eq!(
            err,
            access_denied_message("ApplyFanProfiles", IpcAccessLevel::ManageHardware),
            "expected ManageHardware access denied before pump error, got: {err}"
        );
    }

    #[test]
    fn custom_profile_id_save_and_delete_share_label_limit() {
        let backend = DefaultUccdBackend::new();
        let valid_96 = "p".repeat(96);
        let valid_128 = "q".repeat(crate::MAX_PROFILE_LABEL_BYTES);
        let invalid_129 = "x".repeat(crate::MAX_PROFILE_LABEL_BYTES + 1);

        // Save/Delete accept 65..=128 byte IDs symmetrically (not rejected at validation layer).
        for id in [&valid_96, &valid_128] {
            for method in ["SaveCustomFanProfile", "SaveCustomKeyboardProfile"] {
                let req = IpcRequest {
                    id: 1,
                    method: method.to_string(),
                    params: json!({ "id": id, "name": "Test", "json": "{}" }),
                };
                let resp = dispatch_json_rpc_authorized(&backend, &req, true);
                assert_ne!(
                    resp.error.as_deref(),
                    Some("invalid or oversized 'id'"),
                    "{method} rejected valid {}-byte id",
                    id.len()
                );
            }
            for method in ["DeleteCustomFanProfile", "DeleteCustomKeyboardProfile"] {
                let req = IpcRequest {
                    id: 2,
                    method: method.to_string(),
                    params: json!({ "id": id }),
                };
                let resp = dispatch_json_rpc_authorized(&backend, &req, true);
                assert!(
                    resp.error.is_none(),
                    "{method} unexpectedly rejected valid {}-byte id: {:?}",
                    id.len(),
                    resp.error
                );
            }
        }

        // Empty, control-char, and >128-byte IDs are rejected consistently.
        for bad_id in ["", "   ", "bad\nid", invalid_129.as_str()] {
            for method in [
                "SaveCustomFanProfile",
                "DeleteCustomFanProfile",
                "SaveCustomKeyboardProfile",
                "DeleteCustomKeyboardProfile",
            ] {
                let req = IpcRequest {
                    id: 3,
                    method: method.to_string(),
                    params: json!({ "id": bad_id, "name": "Test", "json": "{}" }),
                };
                let resp = dispatch_json_rpc_authorized(&backend, &req, true);
                assert!(!resp.ok, "{method} should reject invalid id {bad_id:?}");
                assert_eq!(
                    resp.error.as_deref(),
                    Some("invalid or oversized 'id'"),
                    "{method} returned unexpected error for {bad_id:?}"
                );
            }
        }
    }

    #[test]
    fn zone5_profile_label_limit_is_symmetric_at_128_bytes_across_profile_methods() {
        let backend = DefaultUccdBackend::new();
        let valid_128 = "p".repeat(crate::MAX_PROFILE_LABEL_BYTES);
        let invalid_129 = "p".repeat(crate::MAX_PROFILE_LABEL_BYTES + 1);

        let valid_cases = [
            ("SetActiveProfile", json!({ "id": valid_128 })),
            ("SetTempProfile", json!({ "profileName": valid_128 })),
            ("DeleteCustomProfile", json!({ "profileId": valid_128 })),
            (
                "SetStateMap",
                json!({ "state": "power_ac", "profileId": valid_128 }),
            ),
            ("GetFanProfile", json!({ "name": valid_128 })),
            ("SetFanProfile", json!({ "name": valid_128, "json": "{}" })),
        ];
        for (method, params) in valid_cases {
            let req = IpcRequest {
                id: 10,
                method: method.to_string(),
                params,
            };
            let resp = dispatch_json_rpc_authorized(&backend, &req, true);
            assert!(
                resp.error.is_none(),
                "{method} must accept 128-byte profile label symmetrically: {:?}",
                resp.error
            );
        }

        let invalid_cases = [
            ("SetActiveProfile", json!({ "id": invalid_129 })),
            ("SetTempProfile", json!({ "profileName": invalid_129 })),
            ("DeleteCustomProfile", json!({ "profileId": invalid_129 })),
            (
                "SetStateMap",
                json!({ "state": "power_ac", "profileId": invalid_129 }),
            ),
            ("GetFanProfile", json!({ "name": invalid_129 })),
            (
                "SetFanProfile",
                json!({ "name": invalid_129, "json": "{}" }),
            ),
        ];
        for (method, params) in invalid_cases {
            let req = IpcRequest {
                id: 11,
                method: method.to_string(),
                params,
            };
            let resp = dispatch_json_rpc_authorized(&backend, &req, true);
            assert!(!resp.ok, "{method} must reject 129-byte profile label");
            assert!(
                resp.error
                    .as_deref()
                    .unwrap_or("")
                    .contains("exceeds max length of 128 bytes"),
                "{method} unexpected error: {:?}",
                resp.error
            );
        }
    }
}
