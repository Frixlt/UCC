// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration management, persistence, and legacy DTO mapping for UCC.
//!
//! Handles `/etc/ucc/settings` (with `/etc/ucc/settings.json` alternate), atomic writing with backup/recovery,
//! startup profile resolution, and round-trip parsing compatible with legacy C++ UCC.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use ucc_core::{ProfileState, UccProfile};

pub const DEFAULT_SETTINGS_FILE: &str = "/etc/ucc/settings";

use crate::error::ConfigError;
use crate::persistence::append_suffix;

fn read_bounded_to_string(path: &Path) -> std::io::Result<String> {
    let (buf, _) = crate::persistence::read_bounded_nofollow(path).map_err(|err| match err {
        ConfigError::Io(io_err) => io_err,
        ConfigError::PermissionDenied(msg) => {
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, msg)
        }
        other => std::io::Error::new(std::io::ErrorKind::InvalidData, other.to_string()),
    })?;
    String::from_utf8(buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// YCbCr 4:2:0 workaround port configuration
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub struct YCbCr420Port {
    pub port: String,
    pub enabled: bool,
}

/// YCbCr 4:2:0 workaround card configuration
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub struct YCbCr420Card {
    pub card: i32,
    pub ports: Vec<YCbCr420Port>,
}

/// In-memory representation of global UCC settings matching `TccSettings`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TccSettings {
    pub fahrenheit: bool,
    pub state_map: BTreeMap<String, String>,
    pub profiles: BTreeMap<String, String>,
    pub custom_keyboard_profiles: BTreeMap<String, String>,
    pub custom_fan_profiles: BTreeMap<String, String>,
    pub shutdown_time: Option<String>,
    pub cpu_settings_enabled: bool,
    pub fan_control_enabled: bool,
    pub keyboard_backlight_control_supported: bool,
    pub keyboard_layout: String,
    pub keyboard_backlight_states: String,
    pub power_device_settings: String,
    pub lightbar_settings: String,
    pub ycbcr420_workaround: Vec<YCbCr420Card>,
    pub charging_profile: Option<String>,
    pub charging_priority: Option<String>,
    pub charge_type: Option<String>,
    pub charge_start_threshold: Option<i32>,
    pub charge_end_threshold: Option<i32>,
}

impl Default for TccSettings {
    fn default() -> Self {
        Self {
            fahrenheit: false,
            state_map: BTreeMap::new(),
            profiles: BTreeMap::new(),
            custom_keyboard_profiles: BTreeMap::new(),
            custom_fan_profiles: BTreeMap::new(),
            shutdown_time: None,
            cpu_settings_enabled: true,
            fan_control_enabled: true,
            keyboard_backlight_control_supported: true,
            keyboard_layout: "auto".to_string(),
            keyboard_backlight_states: "[]".to_string(),
            power_device_settings: "{}".to_string(),
            lightbar_settings: "{}".to_string(),
            ycbcr420_workaround: Vec::new(),
            charging_profile: None,
            charging_priority: None,
            charge_type: None,
            charge_start_threshold: None,
            charge_end_threshold: None,
        }
    }
}

/// Manager responsible for reading, writing, and parsing UCC settings files.
#[derive(Debug, Clone)]
pub struct SettingsManager {
    settings_file: PathBuf,
}

impl Default for SettingsManager {
    fn default() -> Self {
        Self::new(DEFAULT_SETTINGS_FILE)
    }
}

impl SettingsManager {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            settings_file: path.into(),
        }
    }

    pub fn settings_path(&self) -> &Path {
        &self.settings_file
    }

    /// Parses settings from a JSON string with resilience to missing fields and legacy formats.
    pub fn parse_settings_json(&self, json_str: &str) -> Option<TccSettings> {
        if json_str.trim().is_empty() {
            return None;
        }

        let parsed: serde_json::Value = serde_json::from_str(json_str).ok()?;
        if !parsed.is_object() {
            return None;
        }

        let mut settings = TccSettings::default();

        // stateMap
        if let Some(state_map) = parsed.get("stateMap").and_then(|v| v.as_object()) {
            for (k, v) in state_map {
                if let Some(val_str) = v.as_str() {
                    settings.state_map.insert(k.clone(), val_str.to_string());
                }
            }
        }

        // profiles
        if let Some(profiles) = parsed.get("profiles").and_then(|v| v.as_object()) {
            for (k, v) in profiles {
                validate_legacy_profile_pump_safety(k, v).ok()?;
                settings.profiles.insert(k.clone(), v.to_string());
            }
        }

        // customKeyboardProfiles
        if let Some(kbps) = parsed
            .get("customKeyboardProfiles")
            .and_then(|v| v.as_object())
        {
            for (k, v) in kbps {
                settings
                    .custom_keyboard_profiles
                    .insert(k.clone(), v.to_string());
            }
        }

        // customFanProfiles
        match parsed.get("customFanProfiles") {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::Object(fps)) => {
                for (k, v) in fps {
                    if k.trim().is_empty() {
                        return None;
                    }
                    validate_legacy_custom_fan_entry_id(k, v).ok()?;
                    validate_legacy_fan_profile_pump_safety(k, v, 0).ok()?;
                    settings
                        .custom_fan_profiles
                        .insert(k.clone(), v.to_string());
                }
            }
            Some(serde_json::Value::Array(arr)) => {
                for v in arr {
                    let obj = v.as_object()?;
                    let raw_id = obj.get("id").and_then(|id| id.as_str())?;
                    let id = raw_id.trim();
                    if id.is_empty() || settings.custom_fan_profiles.contains_key(id) {
                        return None;
                    }
                    validate_legacy_fan_profile_pump_safety(id, v, 0).ok()?;
                    let serialized = if raw_id != id {
                        let mut normalized = obj.clone();
                        normalized
                            .insert("id".to_string(), serde_json::Value::String(id.to_string()));
                        serde_json::Value::Object(normalized).to_string()
                    } else {
                        v.to_string()
                    };
                    settings
                        .custom_fan_profiles
                        .insert(id.to_string(), serialized);
                }
            }
            Some(_) => return None,
        }

        // booleans
        if let Some(b) = parsed.get("fahrenheit").and_then(|v| v.as_bool()) {
            settings.fahrenheit = b;
        }
        if let Some(b) = parsed.get("cpuSettingsEnabled").and_then(|v| v.as_bool()) {
            settings.cpu_settings_enabled = b;
        }
        if let Some(b) = parsed.get("fanControlEnabled").and_then(|v| v.as_bool()) {
            settings.fan_control_enabled = b;
        }
        if let Some(b) = parsed
            .get("keyboardBacklightControlSupported")
            .and_then(|v| v.as_bool())
        {
            settings.keyboard_backlight_control_supported = b;
        }

        // strings and objects
        if let Some(s) = parsed.get("keyboardLayout").and_then(|v| v.as_str()) {
            settings.keyboard_layout = s.to_string();
        }
        if let Some(v) = parsed.get("keyboardBacklightStates") {
            settings.keyboard_backlight_states = v.to_string();
        }
        if let Some(v) = parsed.get("powerDevices") {
            settings.power_device_settings = v.to_string();
        }
        if let Some(v) = parsed.get("lightbar") {
            settings.lightbar_settings = v.to_string();
        }

        // optional string fields
        if let Some(s) = parsed.get("shutdownTime").and_then(|v| v.as_str()) {
            settings.shutdown_time = Some(s.to_string());
        }
        if let Some(s) = parsed.get("chargingProfile").and_then(|v| v.as_str()) {
            settings.charging_profile = Some(s.to_string());
        }
        if let Some(s) = parsed.get("chargingPriority").and_then(|v| v.as_str()) {
            settings.charging_priority = Some(s.to_string());
        }
        match parsed.get("chargeType") {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::String(s)) => {
                validate_legacy_charge_type(Some(s.as_str())).ok()?;
                settings.charge_type = Some(s.to_string());
            }
            Some(_) => return None,
        }
        settings.charge_start_threshold =
            match parse_optional_i32_field(&parsed, "chargeStartThreshold").ok()? {
                Some(-1) => None,
                other => other,
            };
        settings.charge_end_threshold =
            match parse_optional_i32_field(&parsed, "chargeEndThreshold").ok()? {
                Some(-1) => None,
                other => other,
            };
        if validate_legacy_charging_thresholds(
            settings.charge_start_threshold,
            settings.charge_end_threshold,
        )
        .is_err()
        {
            return None;
        }

        // Parse ycbcr420Workaround array matching C++ structure
        if let Some(ycbcr) = parsed.get("ycbcr420Workaround").and_then(|v| v.as_array()) {
            let mut cards = Vec::new();
            for (i, card_val) in ycbcr.iter().enumerate() {
                let Ok(card_idx) = i32::try_from(i) else {
                    break;
                };
                let mut card = YCbCr420Card {
                    card: card_idx,
                    ports: Vec::new(),
                };
                if let Some(obj) = card_val.as_object() {
                    for (port, enabled) in obj {
                        card.ports.push(YCbCr420Port {
                            port: port.clone(),
                            enabled: enabled.as_bool().unwrap_or(false),
                        });
                    }
                }
                cards.push(card);
            }
            settings.ycbcr420_workaround = cards;
        }

        Some(settings)
    }

    /// Serializes settings to canonical JSON string matching C++ format.
    /// Eliminates the legacy duplicate `keyboardBacklightStates` key.
    pub fn settings_to_json(&self, settings: &TccSettings) -> Result<String, ConfigError> {
        let mut map = serde_json::Map::new();

        map.insert(
            "keyboardLayout".to_string(),
            serde_json::json!(settings.keyboard_layout),
        );

        let lightbar: serde_json::Value = if settings.lightbar_settings.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&settings.lightbar_settings)?
        };
        map.insert("lightbar".to_string(), lightbar);

        let power_devices: serde_json::Value = if settings.power_device_settings.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&settings.power_device_settings)?
        };
        map.insert("powerDevices".to_string(), power_devices);

        let kb_states: serde_json::Value = if settings.keyboard_backlight_states.trim().is_empty() {
            serde_json::json!([])
        } else {
            serde_json::from_str(&settings.keyboard_backlight_states)?
        };
        map.insert("keyboardBacklightStates".to_string(), kb_states);

        map.insert(
            "fahrenheit".to_string(),
            serde_json::json!(settings.fahrenheit),
        );

        let mut state_map_json = serde_json::Map::new();
        for (k, v) in &settings.state_map {
            state_map_json.insert(k.clone(), serde_json::json!(v));
        }
        map.insert(
            "stateMap".to_string(),
            serde_json::Value::Object(state_map_json),
        );

        let mut profiles_json = serde_json::Map::new();
        for (k, v) in &settings.profiles {
            let val: serde_json::Value = serde_json::from_str(v)?;
            validate_legacy_profile_pump_safety(k, &val)?;
            profiles_json.insert(k.clone(), val);
        }
        map.insert(
            "profiles".to_string(),
            serde_json::Value::Object(profiles_json),
        );

        let mut kbp_json = serde_json::Map::new();
        for (k, v) in &settings.custom_keyboard_profiles {
            let val: serde_json::Value = serde_json::from_str(v)?;
            kbp_json.insert(k.clone(), val);
        }
        map.insert(
            "customKeyboardProfiles".to_string(),
            serde_json::Value::Object(kbp_json),
        );

        let mut fanp_json = serde_json::Map::new();
        for (k, v) in &settings.custom_fan_profiles {
            if k.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "customFanProfiles key must not be empty".to_string(),
                ));
            }
            let val: serde_json::Value = serde_json::from_str(v)?;
            validate_legacy_custom_fan_entry_id(k, &val)?;
            validate_legacy_fan_profile_pump_safety(k, &val, 0)?;
            fanp_json.insert(k.clone(), val);
        }
        map.insert(
            "customFanProfiles".to_string(),
            serde_json::Value::Object(fanp_json),
        );

        map.insert(
            "shutdownTime".to_string(),
            serde_json::json!(settings.shutdown_time),
        );
        map.insert(
            "cpuSettingsEnabled".to_string(),
            serde_json::json!(settings.cpu_settings_enabled),
        );
        map.insert(
            "fanControlEnabled".to_string(),
            serde_json::json!(settings.fan_control_enabled),
        );
        map.insert(
            "keyboardBacklightControlSupported".to_string(),
            serde_json::json!(settings.keyboard_backlight_control_supported),
        );

        // Serialize ycbcr420Workaround array matching C++ format
        let mut ycbcr_arr = Vec::new();
        for card in &settings.ycbcr420_workaround {
            let mut card_obj = serde_json::Map::new();
            for port in &card.ports {
                card_obj.insert(port.port.clone(), serde_json::Value::Bool(port.enabled));
            }
            ycbcr_arr.push(serde_json::Value::Object(card_obj));
        }
        map.insert(
            "ycbcr420Workaround".to_string(),
            serde_json::Value::Array(ycbcr_arr),
        );
        map.insert(
            "chargingProfile".to_string(),
            serde_json::json!(settings.charging_profile),
        );
        map.insert(
            "chargingPriority".to_string(),
            serde_json::json!(settings.charging_priority),
        );

        validate_legacy_charge_type(settings.charge_type.as_deref())?;
        if let Some(ref ct) = settings.charge_type {
            map.insert("chargeType".to_string(), serde_json::json!(ct));
        }
        validate_legacy_charging_thresholds(
            settings.charge_start_threshold,
            settings.charge_end_threshold,
        )?;
        if let Some(st) = settings.charge_start_threshold {
            map.insert("chargeStartThreshold".to_string(), serde_json::json!(st));
        }
        if let Some(et) = settings.charge_end_threshold {
            map.insert("chargeEndThreshold".to_string(), serde_json::json!(et));
        }

        let json = serde_json::to_string_pretty(&serde_json::Value::Object(map))?;
        Ok(json)
    }

    /// Atomically writes settings to disk with automatic backup retention and preview protection.
    pub fn write_settings(&self, settings: &TccSettings) -> Result<(), ConfigError> {
        let json = self.settings_to_json(settings)?;
        crate::persistence::write_atomic_with_gate_nofollow(
            &self.settings_file,
            json.as_bytes(),
            || true,
        )
        .map(|_| ())
    }

    /// Reads settings from disk (bounded to 8 MiB), falling back to `.bak`/`.backup`
    /// if the primary file is missing, corrupted, or oversized.
    pub fn read_settings(&self) -> Result<TccSettings, ConfigError> {
        let mut primary_io_err: Option<std::io::Error> = None;
        match crate::persistence::read_bounded_nofollow(&self.settings_file) {
            Ok((buf, _)) => {
                if let Ok(content) = String::from_utf8(buf) {
                    if let Some(settings) = self.parse_settings_json(&content) {
                        return Ok(settings);
                    }
                }
            }
            Err(err @ ConfigError::PermissionDenied(_)) => return Err(err),
            Err(ConfigError::Io(io_err)) if io_err.kind() != std::io::ErrorKind::InvalidData => {
                primary_io_err = Some(io_err);
            }
            Err(_) => {}
        }

        // Fallback to .bak or .backup (deduplicated while preserving priority order)
        let mut candidate_backups = Vec::with_capacity(4);
        for candidate in [
            append_suffix(&self.settings_file, ".bak"),
            append_suffix(&self.settings_file, ".backup"),
            self.settings_file.with_extension("json.backup"),
            self.settings_file.with_extension("bak"),
        ] {
            if !candidate_backups.contains(&candidate) {
                candidate_backups.push(candidate);
            }
        }

        let mut backup_perm_err: Option<String> = None;
        for backup_file in &candidate_backups {
            match read_bounded_to_string(backup_file) {
                Ok(content) => {
                    if let Some(settings) = self.parse_settings_json(&content) {
                        return Ok(settings);
                    }
                }
                Err(err)
                    if err.kind() == std::io::ErrorKind::PermissionDenied
                        && backup_perm_err.is_none() =>
                {
                    backup_perm_err = Some(err.to_string());
                }
                Err(_) => {}
            }
        }

        if let Some(io_err) = primary_io_err {
            if io_err.kind() == std::io::ErrorKind::NotFound {
                if let Some(msg) = backup_perm_err {
                    return Err(ConfigError::PermissionDenied(msg));
                }
            }
            return Err(ConfigError::Io(io_err));
        }
        if let Some(msg) = backup_perm_err {
            return Err(ConfigError::PermissionDenied(msg));
        }

        Err(ConfigError::ParseError)
    }

    /// Resolves the startup profile given current power state, stateMap, and profiles map.
    ///
    /// Parity with `ProfileManager::resolveStartupProfile`:
    /// - Checks `stateMap` for matching state key (e.g. "power_bat").
    /// - For `TypeC`, if "power_type_c" is missing, falls back to "power_ac".
    /// - Returns parsed `UccProfile` if profile ID is found in profiles; empty profile otherwise.
    pub fn resolve_startup_profile(
        &self,
        state_map: &BTreeMap<String, String>,
        profiles: &BTreeMap<String, String>,
        state: ProfileState,
    ) -> UccProfile {
        let key = state.as_str();
        let mut profile_id = state_map.get(key);

        // Fallback: TypeC falls back to AC if not explicitly mapped
        if profile_id.is_none() && state == ProfileState::TypeC {
            profile_id = state_map.get(ProfileState::Ac.as_str());
        }

        if let Some(id) = profile_id {
            if let Some(json_content) = profiles.get(id) {
                if let Ok(profile) = ucc_core::dto::LegacyProfileDto::parse_json(json_content) {
                    return profile;
                }
            }
        }

        UccProfile::new("", "")
    }
}

fn validate_legacy_charging_thresholds(
    start: Option<i32>,
    end: Option<i32>,
) -> Result<(), ConfigError> {
    if let Some(st) = start {
        if !(i32::from(ucc_core::CHARGE_START_THRESHOLD_MIN)
            ..=i32::from(ucc_core::CHARGE_START_THRESHOLD_MAX))
            .contains(&st)
        {
            return Err(ConfigError::Validation(format!(
                "Invalid legacy charge start threshold: {st} not in {}..={}",
                ucc_core::CHARGE_START_THRESHOLD_MIN,
                ucc_core::CHARGE_START_THRESHOLD_MAX
            )));
        }
    }
    if let Some(et) = end {
        if !(i32::from(ucc_core::CHARGE_END_THRESHOLD_MIN)
            ..=i32::from(ucc_core::CHARGE_END_THRESHOLD_MAX))
            .contains(&et)
        {
            return Err(ConfigError::Validation(format!(
                "Invalid legacy charge end threshold: {et} not in {}..={}",
                ucc_core::CHARGE_END_THRESHOLD_MIN,
                ucc_core::CHARGE_END_THRESHOLD_MAX
            )));
        }
    }
    if let (Some(st), Some(et)) = (start, end) {
        if st >= et {
            return Err(ConfigError::Validation(format!(
                "Invalid legacy charge thresholds: start ({st}) >= end ({et})"
            )));
        }
    }
    Ok(())
}

const MAX_LEGACY_PUMP_VALIDATION_DEPTH: usize = 32;
const MAX_SAFE_LEGACY_PUMP_TABLE_SPEED: i64 = 3;

fn parse_optional_i32_field(obj: &serde_json::Value, key: &str) -> Result<Option<i32>, ()> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or(()),
    }
}

fn validate_legacy_manual_pump_voltage(
    context: &str,
    v: &serde_json::Value,
) -> Result<(), ConfigError> {
    match v {
        serde_json::Value::Null => Ok(()),
        serde_json::Value::Number(n) => {
            let Some(code) = n.as_i64() else {
                return Err(ConfigError::Validation(format!(
                    "Invalid {context}.manualPumpVoltage: expected integer code"
                )));
            };
            if matches!(code, -1 | 0 | 2 | 3 | 4) {
                Ok(())
            } else {
                Err(ConfigError::Validation(format!(
                    "Invalid or forbidden {context}.manualPumpVoltage={code} (V12=1 is forbidden; valid codes are -1, 0, 2, 3, 4)"
                )))
            }
        }
        _ => Err(ConfigError::Validation(format!(
            "Invalid {context}.manualPumpVoltage: expected integer or null"
        ))),
    }
}

fn validate_legacy_charge_type(charge_type: Option<&str>) -> Result<(), ConfigError> {
    if let Some(ct) = charge_type {
        if !ct.trim().is_empty() && ucc_core::ChargeType::parse(ct).is_none() {
            return Err(ConfigError::Validation(format!(
                "Invalid legacy chargeType: {ct:?}"
            )));
        }
    }
    Ok(())
}

fn validate_legacy_manual_fan_speed(
    context: &str,
    v: &serde_json::Value,
) -> Result<(), ConfigError> {
    match v {
        serde_json::Value::Null => Ok(()),
        serde_json::Value::Number(n) => {
            let Some(speed) = n.as_i64() else {
                return Err(ConfigError::Validation(format!(
                    "Invalid {context}.manualFanSpeed: expected integer"
                )));
            };
            if speed == -1 || (0..=100).contains(&speed) {
                Ok(())
            } else {
                Err(ConfigError::Validation(format!(
                    "Invalid {context}.manualFanSpeed={speed} (expected -1 or 0..=100)"
                )))
            }
        }
        _ => Err(ConfigError::Validation(format!(
            "Invalid {context}.manualFanSpeed: expected integer or null"
        ))),
    }
}

fn parse_legacy_curve_coord(v: &serde_json::Value) -> Option<i64> {
    v.as_i64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && (0.0..=120.0).contains(f))
            .map(|f| f.round() as i64)
    })
}

fn validate_legacy_pump_table(context: &str, v: &serde_json::Value) -> Result<(), ConfigError> {
    match v {
        serde_json::Value::Null => Ok(()),
        serde_json::Value::Array(arr) => {
            let mut prev_temp: Option<i64> = None;
            let mut prev_speed: Option<i64> = None;
            for entry in arr {
                let Some(obj) = entry.as_object() else {
                    return Err(ConfigError::Validation(format!(
                        "Invalid {context} pump curve entry: expected JSON object"
                    )));
                };
                let temp = obj
                    .get("temp")
                    .and_then(parse_legacy_curve_coord)
                    .ok_or_else(|| {
                        ConfigError::Validation(format!("Invalid {context} pump curve temp"))
                    })?;
                if !(0..=120).contains(&temp) {
                    return Err(ConfigError::Validation(format!(
                        "{context} pump curve temp {temp} out of range 0..=120"
                    )));
                }
                if let Some(ptemp) = prev_temp {
                    if temp <= ptemp {
                        return Err(ConfigError::Validation(format!(
                            "{context} pump curve temps must be strictly increasing"
                        )));
                    }
                }
                prev_temp = Some(temp);

                let Some(speed) = obj.get("speed").and_then(serde_json::Value::as_i64) else {
                    return Err(ConfigError::Validation(format!(
                        "Invalid {context} pump curve entry: missing integer speed in 0..={MAX_SAFE_LEGACY_PUMP_TABLE_SPEED}"
                    )));
                };
                if !(0..=MAX_SAFE_LEGACY_PUMP_TABLE_SPEED).contains(&speed) {
                    return Err(ConfigError::Validation(format!(
                        "Invalid or forbidden {context} pump curve speed={speed} (must be integer in 0..={MAX_SAFE_LEGACY_PUMP_TABLE_SPEED}; V12 speed > 3 is forbidden)"
                    )));
                }
                if let Some(pspd) = prev_speed {
                    if speed < pspd {
                        return Err(ConfigError::Validation(format!(
                            "{context} pump curve speeds must be non-decreasing"
                        )));
                    }
                }
                prev_speed = Some(speed);
            }
            Ok(())
        }
        _ => Err(ConfigError::Validation(format!(
            "Invalid {context} pump curve: expected JSON array or null"
        ))),
    }
}

fn validate_legacy_fan_table(context: &str, v: &serde_json::Value) -> Result<(), ConfigError> {
    match v {
        serde_json::Value::Null => Ok(()),
        serde_json::Value::Array(arr) => {
            let mut prev_temp: Option<i64> = None;
            let mut prev_speed: Option<i64> = None;
            for entry in arr {
                let Some(obj) = entry.as_object() else {
                    return Err(ConfigError::Validation(format!(
                        "Invalid {context} fan curve entry: expected JSON object"
                    )));
                };
                let temp = obj
                    .get("temp")
                    .and_then(parse_legacy_curve_coord)
                    .ok_or_else(|| {
                        ConfigError::Validation(format!("Invalid {context} fan curve temp"))
                    })?;
                if !(0..=120).contains(&temp) {
                    return Err(ConfigError::Validation(format!(
                        "{context} fan curve temp {temp} out of range 0..=120"
                    )));
                }
                if let Some(ptemp) = prev_temp {
                    if temp <= ptemp {
                        return Err(ConfigError::Validation(format!(
                            "{context} fan curve temps must be strictly increasing"
                        )));
                    }
                }
                prev_temp = Some(temp);

                let Some(speed) = obj.get("speed").and_then(serde_json::Value::as_i64) else {
                    return Err(ConfigError::Validation(format!(
                        "Invalid {context} fan curve speed"
                    )));
                };
                if !(0..=100).contains(&speed) {
                    return Err(ConfigError::Validation(format!(
                        "{context} fan curve speed {speed} out of range 0..=100"
                    )));
                }
                if let Some(pspd) = prev_speed {
                    if speed < pspd {
                        return Err(ConfigError::Validation(format!(
                            "{context} fan curve speeds must be non-decreasing"
                        )));
                    }
                }
                prev_speed = Some(speed);
            }
            Ok(())
        }
        _ => Err(ConfigError::Validation(format!(
            "Invalid {context} fan curve: expected JSON array or null"
        ))),
    }
}

fn validate_legacy_profile_pump_safety(
    profile_id: &str,
    val: &serde_json::Value,
) -> Result<(), ConfigError> {
    let parsed_string;
    let effective = match val {
        serde_json::Value::String(raw) => {
            parsed_string = serde_json::from_str::<serde_json::Value>(raw).map_err(|e| {
                ConfigError::Validation(format!("Invalid profiles.{profile_id} JSON string: {e}"))
            })?;
            &parsed_string
        }
        other => other,
    };
    let Some(obj) = effective.as_object() else {
        return Err(ConfigError::Validation(format!(
            "Invalid profiles.{profile_id}: expected JSON object or JSON string encoding a JSON object"
        )));
    };
    let Some(fan) = obj.get("fan") else {
        return Ok(());
    };
    if fan.is_null() {
        return Ok(());
    }
    if !fan.is_object() {
        return Err(ConfigError::Validation(format!(
            "Invalid profiles.{profile_id}.fan: expected JSON object or null"
        )));
    }
    validate_legacy_fan_profile_pump_safety(&format!("profiles.{profile_id}.fan"), fan, 0)
}

fn validate_legacy_custom_fan_entry_id(
    k: &str,
    val: &serde_json::Value,
) -> Result<(), ConfigError> {
    let parsed_string;
    let effective = match val {
        serde_json::Value::String(raw) => {
            parsed_string = serde_json::from_str::<serde_json::Value>(raw)?;
            &parsed_string
        }
        other => other,
    };
    if let Some(id_val) = effective.as_object().and_then(|obj| obj.get("id")) {
        if !id_val.is_null() {
            let Some(id_str) = id_val.as_str() else {
                return Err(ConfigError::Validation(format!(
                    "customFanProfiles[{k:?}] has non-string id"
                )));
            };
            if !id_str.is_empty() && id_str != k {
                return Err(ConfigError::Validation(format!(
                    "customFanProfiles[{k:?}] embedded id {id_str:?} does not match key"
                )));
            }
        }
    }
    Ok(())
}

fn validate_legacy_fan_profile_pump_safety(
    context: &str,
    val: &serde_json::Value,
    depth: usize,
) -> Result<(), ConfigError> {
    if depth > MAX_LEGACY_PUMP_VALIDATION_DEPTH {
        return Err(ConfigError::Validation(format!(
            "Fan profile JSON nesting exceeds {MAX_LEGACY_PUMP_VALIDATION_DEPTH} in {context}"
        )));
    }
    match val {
        serde_json::Value::Object(obj) => {
            if let Some(mv) = obj.get("manualPumpVoltage") {
                validate_legacy_manual_pump_voltage(context, mv)?;
            }
            if let Some(ms) = obj.get("manualFanSpeed") {
                validate_legacy_manual_fan_speed(context, ms)?;
            }
            for key in ["tablePump", "pump"] {
                if let Some(tbl) = obj.get(key) {
                    validate_legacy_pump_table(&format!("{context}.{key}"), tbl)?;
                }
            }
            for key in [
                "tableCPU",
                "cpu",
                "tableGPU",
                "gpu",
                "tableWaterCoolerFan",
                "waterCoolerFan",
            ] {
                if let Some(tbl) = obj.get(key) {
                    validate_legacy_fan_table(&format!("{context}.{key}"), tbl)?;
                }
            }
            if let Some(serde_json::Value::String(nested_json)) = obj.get("json") {
                let parsed_nested: serde_json::Value =
                    serde_json::from_str(nested_json).map_err(|e| {
                        ConfigError::Validation(format!("Invalid {context}.json string: {e}"))
                    })?;
                validate_legacy_fan_profile_pump_safety(
                    &format!("{context}.json"),
                    &parsed_nested,
                    depth + 1,
                )?;
            }
            for (k, v) in obj {
                if !matches!(
                    k.as_str(),
                    "tablePump"
                        | "pump"
                        | "manualPumpVoltage"
                        | "manualFanSpeed"
                        | "tableCPU"
                        | "cpu"
                        | "tableGPU"
                        | "gpu"
                        | "tableWaterCoolerFan"
                        | "waterCoolerFan"
                ) && (v.is_object() || v.is_array())
                {
                    validate_legacy_fan_profile_pump_safety(context, v, depth + 1)?;
                }
            }
            Ok(())
        }
        serde_json::Value::String(raw_json) => {
            let parsed_nested: serde_json::Value = serde_json::from_str(raw_json).map_err(|e| {
                ConfigError::Validation(format!("Invalid {context} JSON string: {e}"))
            })?;
            if depth == 0 && !parsed_nested.is_object() {
                return Err(ConfigError::Validation(format!(
                    "Invalid fan profile entry in {context}: expected JSON object or JSON string encoding a JSON object"
                )));
            }
            validate_legacy_fan_profile_pump_safety(context, &parsed_nested, depth + 1)
        }
        serde_json::Value::Array(arr) => {
            if depth == 0 {
                return Err(ConfigError::Validation(format!(
                    "Invalid fan profile entry in {context}: expected JSON object or JSON string"
                )));
            }
            for item in arr {
                if item.is_object() || item.is_array() {
                    validate_legacy_fan_profile_pump_safety(context, item, depth + 1)?;
                }
            }
            Ok(())
        }
        _ => {
            if depth == 0 {
                Err(ConfigError::Validation(format!(
                    "Invalid fan profile entry in {context}: expected JSON object or JSON string"
                )))
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conf01_parse_settings_json_handles_custom_fan_profiles_array_and_rejects_invalid() {
        let mgr = SettingsManager::new("/nonexistent/settings");

        // None and null are skipped cleanly.
        let parsed_null = mgr
            .parse_settings_json(r#"{"customFanProfiles": null}"#)
            .expect("null customFanProfiles should be skipped");
        assert!(parsed_null.custom_fan_profiles.is_empty());

        // Array with valid entries extracts non-empty id and validates pump safety.
        let parsed_arr = mgr
            .parse_settings_json(
                r#"{
                    "customFanProfiles": [
                        {
                            "id": "fan-arr-1",
                            "name": "Quiet Array",
                            "json": {
                                "manualPumpVoltage": 2,
                                "tablePump": [{"temp": 40, "speed": 1}, {"temp": 70, "speed": 3}]
                            }
                        }
                    ]
                }"#,
            )
            .expect("valid customFanProfiles array should parse");
        assert!(parsed_arr.custom_fan_profiles.contains_key("fan-arr-1"));

        // Array with unsafe V12 pump voltage (1) or speed (>3) must be rejected.
        assert!(mgr
            .parse_settings_json(
                r#"{
                    "customFanProfiles": [
                        {"id": "unsafe-v12", "json": {"manualPumpVoltage": 1}}
                    ]
                }"#,
            )
            .is_none());
        assert!(mgr
            .parse_settings_json(
                r#"{
                    "customFanProfiles": [
                        {"id": "unsafe-pump", "json": {"tablePump": [{"temp": 50, "speed": 4}]}}
                    ]
                }"#,
            )
            .is_none());

        // Array with missing/empty id or non-object element must be rejected.
        assert!(mgr
            .parse_settings_json(r#"{"customFanProfiles": [{"id": "   ", "json": {}}]}"#)
            .is_none());
        assert!(mgr
            .parse_settings_json(r#"{"customFanProfiles": [{"json": {}}]}"#)
            .is_none());
        assert!(mgr
            .parse_settings_json(r#"{"customFanProfiles": ["not-an-object"]}"#)
            .is_none());

        // Non-object / non-array / non-null types must be rejected.
        for bad in [
            r#"{"customFanProfiles": 42}"#,
            r#"{"customFanProfiles": "legacy"}"#,
            r#"{"customFanProfiles": true}"#,
        ] {
            assert!(
                mgr.parse_settings_json(bad).is_none(),
                "expected None for {bad}"
            );
        }
    }

    #[test]
    fn r4_p2_02_settings_manager_parity_validation_for_curves_manual_speed_and_charge_type() {
        let mgr = SettingsManager::new("/nonexistent/settings");

        // Invalid chargeType rejected on parse and serialize
        assert!(mgr
            .parse_settings_json(r#"{"chargeType": "BogusChargeMode"}"#)
            .is_none());
        assert!(mgr.parse_settings_json(r#"{"chargeType": 123}"#).is_none());
        let s = TccSettings {
            charge_type: Some("BogusChargeMode".to_string()),
            ..TccSettings::default()
        };
        assert!(mgr.settings_to_json(&s).is_err());

        // Valid chargeType accepted
        let parsed_ct = mgr
            .parse_settings_json(r#"{"chargeType": "Custom"}"#)
            .expect("valid chargeType must parse");
        assert_eq!(parsed_ct.charge_type.as_deref(), Some("Custom"));
        assert!(mgr.settings_to_json(&parsed_ct).is_ok());

        // Invalid tablePump temp bounds and non-monotonicity rejected
        for bad in [
            r#"{"customFanProfiles": {"p": {"json": {"tablePump": [{"temp": 150, "speed": 1}]}}}}"#,
            r#"{"customFanProfiles": {"p": {"json": {"tablePump": [{"temp": 60, "speed": 1}, {"temp": 60, "speed": 2}]}}}}"#,
            r#"{"customFanProfiles": {"p": {"json": {"tablePump": [{"temp": 40, "speed": 2}, {"temp": 60, "speed": 1}]}}}}"#,
            r#"{"customFanProfiles": {"p": {"json": {"manualFanSpeed": 101}}}}"#,
            r#"{"customFanProfiles": {"p": {"json": {"manualFanSpeed": -2}}}}"#,
            r#"{"customFanProfiles": {"p": {"json": {"tableCPU": [{"temp": 40, "speed": 120}]}}}}"#,
            r#"{"customFanProfiles": {"p": {"json": {"tableCPU": [{"temp": 70, "speed": 50}, {"temp": 60, "speed": 60}]}}}}"#,
            r#"{"customFanProfiles": {"p": {"json": {"tableGPU": [{"temp": 40, "speed": 80}, {"temp": 60, "speed": 50}]}}}}"#,
            r#"{"profiles": {"p1": {"id": "p1", "name": "P1", "fan": {"manualFanSpeed": 150}}}}"#,
            r#"{"profiles": {"p1": {"id": "p1", "name": "P1", "fan": {"tableWaterCoolerFan": [{"temp": -5, "speed": 40}]}}}}"#,
        ] {
            assert!(
                mgr.parse_settings_json(bad).is_none(),
                "SettingsManager::parse_settings_json must reject: {bad}"
            );
        }

        // Valid fan curves & manualFanSpeed accepted
        let valid = r#"{
            "customFanProfiles": {
                "p": {
                    "id": "p",
                    "name": "Valid",
                    "json": {
                        "manualFanSpeed": -1,
                        "tableCPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}],
                        "tableGPU": [{"temp": 45, "speed": 35}, {"temp": 85, "speed": 100}],
                        "tablePump": [{"temp": 40, "speed": 1}, {"temp": 70, "speed": 3}]
                    }
                }
            }
        }"#;
        let parsed = mgr
            .parse_settings_json(valid)
            .expect("valid curves must parse");
        assert!(mgr.settings_to_json(&parsed).is_ok());

        // W22-09: duplicate array-form customFanProfiles IDs must be rejected
        let dup_arr = r#"{
            "customFanProfiles": [
                {"id": "dup", "name": "A", "json": {"manualFanSpeed": -1, "tableCPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}], "tableGPU": [{"temp": 45, "speed": 35}, {"temp": 85, "speed": 100}]}},
                {"id": "dup", "name": "B", "json": {"manualFanSpeed": -1, "tableCPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}], "tableGPU": [{"temp": 45, "speed": 35}, {"temp": 85, "speed": 100}]}}
            ]
        }"#;
        assert!(
            mgr.parse_settings_json(dup_arr).is_none(),
            "W22-09: duplicate customFanProfiles array ids must be rejected"
        );
    }
}
