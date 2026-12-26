// SPDX-License-Identifier: GPL-3.0-or-later
//! System settings document representation and serialization.
//!
//! Models `settings.json`, mapping system power modes (AC, Type-C, Battery, Water Cooler)
//! to active profiles, user backlight preferences, and custom profile catalogs.

use crate::defaults::{
    default_high_performance_profile, default_max_energy_save_profile, default_office_profile,
    default_quiet_profile, ALIAS_BALANCED, ALIAS_MAX_ENERGY_SAVE, ALIAS_PERFORMANCE, ALIAS_QUIET,
    PROFILE_ID_HIGH_PERFORMANCE, PROFILE_ID_MAX_ENERGY_SAVE, PROFILE_ID_OFFICE, PROFILE_ID_QUIET,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use ucc_core::{ExperimentalSettings, KeyboardBacklightState, UccProfile};

/// Supported format variants for display YCbCr 4:2:0 workaround entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum YCbCrWorkaroundEntry {
    /// Baseline format: map from port name to boolean e.g. `{"eDP-1": true}`
    Map(BTreeMap<String, bool>),
    /// Port struct: `{"port": "eDP-1", "enabled": true}`
    Port { port: String, enabled: bool },
    /// Card struct: `{"card": 0, "ports": [...]}`
    Card {
        card: i32,
        ports: Vec<serde_json::Value>,
    },
    /// Simple string display ID
    String(String),
}

/// Custom saved keyboard profile entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomKeyboardProfile {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub json: serde_json::Value,
}

/// Custom saved fan curve profile entry (`customFanProfiles` in `settings.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomFanProfile {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub json: serde_json::Value,
}

fn deserialize_custom_fan_profiles<'de, D>(
    deserializer: D,
) -> Result<Option<HashMap<String, CustomFanProfile>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(val) = opt else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }

    fn parse_entry(
        fallback_id: Option<&str>,
        raw: serde_json::Value,
    ) -> Result<CustomFanProfile, String> {
        let obj_val = match raw {
            serde_json::Value::String(s) => {
                serde_json::from_str::<serde_json::Value>(&s).map_err(|e| e.to_string())?
            }
            other => other,
        };
        let mut entry: CustomFanProfile =
            serde_json::from_value(obj_val).map_err(|e| e.to_string())?;
        if entry.id.is_empty() {
            if let Some(id) = fallback_id {
                entry.id = id.to_string();
            }
        }
        Ok(entry)
    }

    let mut out = HashMap::new();
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if k.trim().is_empty() || k.trim() != k {
                    return Err(serde::de::Error::custom(
                        "customFanProfiles object key cannot be empty or whitespace-padded",
                    ));
                }
                let entry = parse_entry(Some(&k), v).map_err(serde::de::Error::custom)?;
                if !entry.id.is_empty() && entry.id != k {
                    return Err(serde::de::Error::custom(format!(
                        "customFanProfiles entry id '{}' does not match object key '{}'",
                        entry.id, k
                    )));
                }
                out.insert(k, entry);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                let entry = parse_entry(None, v).map_err(serde::de::Error::custom)?;
                let raw_id = entry.id.as_str();
                if raw_id.trim().is_empty() || raw_id.trim() != raw_id {
                    return Err(serde::de::Error::custom(
                        "customFanProfiles array entry id must not be empty or whitespace-padded",
                    ));
                }
                if out.contains_key(raw_id) {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate customFanProfiles entry id '{}'",
                        raw_id
                    )));
                }
                out.insert(raw_id.to_string(), entry);
            }
        }
        other => {
            return Err(serde::de::Error::custom(format!(
                "expected object or array for customFanProfiles, got {other}"
            )));
        }
    }
    Ok(Some(out))
}

#[derive(Deserialize)]
#[serde(transparent)]
struct CustomFanProfilesField(
    #[serde(deserialize_with = "deserialize_custom_fan_profiles")]
    Option<HashMap<String, CustomFanProfile>>,
);

#[derive(Deserialize)]
#[serde(transparent)]
struct OptThresholdField(
    #[serde(deserialize_with = "ucc_core::charging::deserialize_opt_threshold")] Option<u8>,
);

/// Complete Frixit Control Center settings structure (stored in `settings.json`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UccSettings {
    /// Active keyboard layout identifier (e.g. "frixit-mechrevo", "iso", "ansi").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_layout: Option<String>,

    /// Backlight RGB states for physical keyboard zones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_backlight_states: Option<Vec<KeyboardBacklightState>>,

    /// User custom saved keyboard backlight presets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_keyboard_profiles: Option<HashMap<String, CustomKeyboardProfile>>,

    /// User custom saved fan curve presets (`customFanProfiles`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_fan_profiles: Option<HashMap<String, CustomFanProfile>>,

    /// Power devices management section (ASPM, Wi-Fi powersave, CPU mode overlay).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_devices: Option<serde_json::Value>,

    /// Front lightbar management settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightbar: Option<serde_json::Value>,

    /// Mapping of system power supply state to active profile ID.
    /// Standard keys: "power_ac", "power_type_c", "power_bat", "power_wc".
    #[serde(default)]
    pub state_map: HashMap<String, String>,

    /// Configured system profiles mapped by profile ID.
    #[serde(default)]
    pub profiles: HashMap<String, UccProfile>,

    /// Global battery charging policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charging_profile: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charging_priority: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_type: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_start_threshold: Option<u8>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_end_threshold: Option<u8>,

    /// Scheduled daily shutdown time (e.g. "23:00").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown_time: Option<String>,

    /// Temperature unit display toggle: true for Fahrenheit, false for Celsius.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fahrenheit: Option<bool>,

    /// Flag enabling or disabling direct CPU policy management.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_settings_enabled: Option<bool>,

    /// Flag enabling or disabling fan curve daemon management.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_control_enabled: Option<bool>,

    /// Hardware capability indicator for keyboard backlight control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_backlight_control_supported: Option<bool>,

    /// List of display identifiers requiring YCbCr / YUV420 color format workarounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ycbcr420_workaround: Option<Vec<YCbCrWorkaroundEntry>>,

    /// Platform hardware backend selection (`"auto"`, `"uwcc"`, or `"tuxedo_io"`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "platformBackend"
    )]
    pub platform_backend: Option<String>,

    /// Persisted water cooler toggle state from Overview/D-Bus (`EnableWaterCooler`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub water_cooler_enabled: Option<bool>,

    /// Persisted water cooler RGB LED preference (`{"red", "green", "blue", "ledMode"}` or `{"off": true}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub water_cooler_led: Option<serde_json::Value>,

    /// Persisted Fn-Lock toggle state (`SetFnLockStatus`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fn_lock_enabled: Option<bool>,

    /// Persisted sensor data collection toggle (`SetSensorDataCollectionStatus`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensor_data_collection: Option<bool>,

    /// Persisted dGPU D0 telemetry polling toggle (`SetDGpuD0Metrics`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dgpu_d0_metrics: Option<bool>,

    /// Persisted monitor history horizon in seconds (`SetMonitorHistoryHorizon`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_history_horizon_seconds: Option<i32>,

    /// Experimental hardware and feature settings (`CONTRACT.md` §2.2).
    #[serde(default)]
    pub experimental: ExperimentalSettings,

    /// Preserves unknown/vendor-specific legacy attributes without loss.
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl<'de> serde::Deserialize<'de> for UccSettings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct UccSettingsVisitor;

        impl<'de> serde::de::Visitor<'de> for UccSettingsVisitor {
            type Value = UccSettings;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a UCC settings JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut keyboard_layout: Option<String> = None;
                let mut keyboard_backlight_states: Option<Vec<KeyboardBacklightState>> = None;
                let mut custom_keyboard_profiles: Option<HashMap<String, CustomKeyboardProfile>> =
                    None;
                let mut custom_fan_profiles: Option<HashMap<String, CustomFanProfile>> = None;
                let mut power_devices: Option<serde_json::Value> = None;
                let mut lightbar: Option<serde_json::Value> = None;
                let mut state_map: HashMap<String, String> = HashMap::new();
                let mut profiles: HashMap<String, UccProfile> = HashMap::new();
                let mut charging_profile: Option<String> = None;
                let mut charging_priority: Option<String> = None;
                let mut charge_type: Option<String> = None;
                let mut charge_start_threshold: Option<u8> = None;
                let mut charge_end_threshold: Option<u8> = None;
                let mut shutdown_time: Option<String> = None;
                let mut fahrenheit: Option<bool> = None;
                let mut cpu_settings_enabled: Option<bool> = None;
                let mut fan_control_enabled: Option<bool> = None;
                let mut keyboard_backlight_control_supported: Option<bool> = None;
                let mut ycbcr420_workaround: Option<Vec<YCbCrWorkaroundEntry>> = None;
                let mut platform_backend: Option<String> = None;
                let mut water_cooler_enabled: Option<bool> = None;
                let mut water_cooler_led: Option<serde_json::Value> = None;
                let mut fn_lock_enabled: Option<bool> = None;
                let mut sensor_data_collection: Option<bool> = None;
                let mut dgpu_d0_metrics: Option<bool> = None;
                let mut monitor_history_horizon_seconds: Option<i32> = None;
                let mut experimental: ExperimentalSettings = ExperimentalSettings::default();
                let mut extra: HashMap<String, serde_json::Value> = HashMap::new();

                // Single-pass map scan: overwrites on duplicate keys (preserving last-value
                // semantics for legacy C++ writer duplicate `keyboardBacklightStates` quirk)
                // without building an intermediate `serde_json::Value` DOM.
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "keyboardLayout" => keyboard_layout = map.next_value()?,
                        "keyboardBacklightStates" => {
                            keyboard_backlight_states = map.next_value()?;
                        }
                        "customKeyboardProfiles" => {
                            custom_keyboard_profiles = map.next_value()?;
                        }
                        "customFanProfiles" => {
                            custom_fan_profiles = map.next_value::<CustomFanProfilesField>()?.0;
                        }
                        "powerDevices" => power_devices = map.next_value()?,
                        "lightbar" => lightbar = map.next_value()?,
                        "stateMap" => {
                            state_map = map
                                .next_value::<Option<HashMap<String, String>>>()?
                                .unwrap_or_default();
                        }
                        "profiles" => {
                            profiles = map
                                .next_value::<Option<HashMap<String, UccProfile>>>()?
                                .unwrap_or_default();
                        }
                        "chargingProfile" => charging_profile = map.next_value()?,
                        "chargingPriority" => charging_priority = map.next_value()?,
                        "chargeType" => charge_type = map.next_value()?,
                        "chargeStartThreshold" => {
                            charge_start_threshold = map.next_value::<OptThresholdField>()?.0;
                        }
                        "chargeEndThreshold" => {
                            charge_end_threshold = map.next_value::<OptThresholdField>()?.0;
                        }
                        "shutdownTime" => shutdown_time = map.next_value()?,
                        "fahrenheit" => fahrenheit = map.next_value()?,
                        "cpuSettingsEnabled" => cpu_settings_enabled = map.next_value()?,
                        "fanControlEnabled" => fan_control_enabled = map.next_value()?,
                        "keyboardBacklightControlSupported" => {
                            keyboard_backlight_control_supported = map.next_value()?;
                        }
                        "ycbcr420Workaround" => ycbcr420_workaround = map.next_value()?,
                        "platformBackend" => platform_backend = map.next_value()?,
                        "waterCoolerEnabled" => water_cooler_enabled = map.next_value()?,
                        "waterCoolerLed" => water_cooler_led = map.next_value()?,
                        "fnLockEnabled" => fn_lock_enabled = map.next_value()?,
                        "sensorDataCollection" => sensor_data_collection = map.next_value()?,
                        "dgpuD0Metrics" => dgpu_d0_metrics = map.next_value()?,
                        "monitorHistoryHorizonSeconds" => {
                            monitor_history_horizon_seconds = map.next_value()?;
                        }
                        "experimental" => {
                            experimental = map
                                .next_value::<Option<ExperimentalSettings>>()?
                                .unwrap_or_default()
                        }
                        _ => {
                            let v: serde_json::Value = map.next_value()?;
                            extra.insert(key.into_owned(), v);
                        }
                    }
                }

                Ok(UccSettings {
                    keyboard_layout,
                    keyboard_backlight_states,
                    custom_keyboard_profiles,
                    custom_fan_profiles,
                    power_devices,
                    lightbar,
                    state_map,
                    profiles,
                    charging_profile,
                    charging_priority,
                    charge_type,
                    charge_start_threshold,
                    charge_end_threshold,
                    shutdown_time,
                    fahrenheit,
                    cpu_settings_enabled,
                    fan_control_enabled,
                    keyboard_backlight_control_supported,
                    ycbcr420_workaround,
                    platform_backend,
                    water_cooler_enabled,
                    water_cooler_led,
                    fn_lock_enabled,
                    sensor_data_collection,
                    dgpu_d0_metrics,
                    monitor_history_horizon_seconds,
                    experimental,
                    extra,
                })
            }
        }

        deserializer.deserialize_map(UccSettingsVisitor)
    }
}

impl Default for UccSettings {
    fn default() -> Self {
        create_default_settings()
    }
}

impl UccSettings {
    /// Deserializes settings directly from a JSON string in a single pass.
    pub fn from_json(json_str: &str) -> Result<Self, serde_json::Error> {
        crate::legacy_kb::deserialize_settings_with_legacy_kb_brightness(json_str)
    }

    /// Serializes settings into a pretty-printed JSON string.
    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Serializes settings into a compact JSON string.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Zero-allocation case-insensitive string equality with an ASCII fast path.
    #[inline]
    fn eq_ignore_case(a: &str, b: &str) -> bool {
        if a.is_ascii() && b.is_ascii() {
            return a.eq_ignore_ascii_case(b);
        }
        a.chars()
            .flat_map(char::to_lowercase)
            .eq(b.chars().flat_map(char::to_lowercase))
    }

    /// Resolves a profile by ID or human-readable name, supporting canonical
    /// IDs and common aliases.
    pub fn get_profile(&self, id_or_name: &str) -> Option<&UccProfile> {
        // Direct key lookup
        if let Some(p) = self.profiles.get(id_or_name) {
            return Some(p);
        }

        let trimmed = id_or_name.trim();

        // First pass: exact ID match (case-insensitive, deterministic tie-breaking by map key)
        if let Some((_, p)) = self
            .profiles
            .iter()
            .filter(|(_, p)| Self::eq_ignore_case(&p.id, trimmed))
            .min_by_key(|(k, _)| k.as_str())
        {
            return Some(p);
        }

        // Second pass: exact Name match (case-insensitive, deterministic tie-breaking by map key)
        if let Some((_, p)) = self
            .profiles
            .iter()
            .filter(|(_, p)| Self::eq_ignore_case(&p.name, trimmed))
            .min_by_key(|(k, _)| k.as_str())
        {
            return Some(p);
        }

        // Exact canonical alias matching (no broad substring matching that shadows custom names)
        if Self::eq_ignore_case(trimmed, ALIAS_QUIET) {
            self.profiles.get(PROFILE_ID_QUIET)
        } else if Self::eq_ignore_case(trimmed, ALIAS_BALANCED)
            || Self::eq_ignore_case(trimmed, "office")
        {
            self.profiles.get(PROFILE_ID_OFFICE)
        } else if Self::eq_ignore_case(trimmed, ALIAS_PERFORMANCE)
            || Self::eq_ignore_case(trimmed, "enthusiast")
            || Self::eq_ignore_case(trimmed, "high performance")
            || Self::eq_ignore_case(trimmed, "high_performance")
        {
            self.profiles.get(PROFILE_ID_HIGH_PERFORMANCE)
        } else if Self::eq_ignore_case(trimmed, ALIAS_MAX_ENERGY_SAVE)
            || Self::eq_ignore_case(trimmed, "max energy save")
        {
            self.profiles.get(PROFILE_ID_MAX_ENERGY_SAVE)
        } else {
            None
        }
    }

    /// Resolves a profile by ID, name, or canonical alias, falling back to the
    /// 4 immutable built-in profiles (`Quiet`, `Office`, `High Performance`,
    /// `Max Energy Save`) when `self.profiles` only contains custom user profiles.
    pub fn get_profile_or_builtin(&self, id_or_name: &str) -> Option<&UccProfile> {
        if let Some(p) = self.get_profile(id_or_name) {
            return Some(p);
        }
        static BUILTINS: std::sync::OnceLock<[UccProfile; 4]> = std::sync::OnceLock::new();
        let builtins = BUILTINS.get_or_init(|| {
            [
                default_quiet_profile(),
                default_office_profile(),
                default_high_performance_profile(),
                default_max_energy_save_profile(),
            ]
        });
        let trimmed = id_or_name.trim();
        if let Some(p) = builtins.iter().find(|p| {
            Self::eq_ignore_case(&p.id, trimmed) || Self::eq_ignore_case(&p.name, trimmed)
        }) {
            return Some(p);
        }
        let alias_id = if Self::eq_ignore_case(trimmed, ALIAS_QUIET) {
            Some(PROFILE_ID_QUIET)
        } else if Self::eq_ignore_case(trimmed, ALIAS_BALANCED)
            || Self::eq_ignore_case(trimmed, "office")
        {
            Some(PROFILE_ID_OFFICE)
        } else if Self::eq_ignore_case(trimmed, ALIAS_PERFORMANCE)
            || Self::eq_ignore_case(trimmed, "enthusiast")
            || Self::eq_ignore_case(trimmed, "high performance")
            || Self::eq_ignore_case(trimmed, "high_performance")
        {
            Some(PROFILE_ID_HIGH_PERFORMANCE)
        } else if Self::eq_ignore_case(trimmed, ALIAS_MAX_ENERGY_SAVE)
            || Self::eq_ignore_case(trimmed, "max energy save")
            || Self::eq_ignore_case(trimmed, "powersave")
        {
            Some(PROFILE_ID_MAX_ENERGY_SAVE)
        } else {
            None
        }?;
        builtins.iter().find(|p| p.id == alias_id)
    }

    /// Returns the active profile assigned to a given system power state ("power_ac", "power_bat", "power_type_c", "power_wc"),
    /// falling back to `physical_fallback` (e.g. underlying `"power_ac"`/`"power_type_c"`/`"power_bat"`) when `"power_wc"` is unmapped (`TA-07`),
    /// and from `"power_type_c"` to `"power_ac"` per F06.
    pub fn get_active_profile_for_mode_with_fallback(
        &self,
        mode: &str,
        physical_fallback: Option<&str>,
    ) -> Option<&UccProfile> {
        if let Some(profile_id) = self.state_map.get(mode) {
            if let Some(profile) = self.get_profile_or_builtin(profile_id) {
                return Some(profile);
            }
        }

        if mode == "power_wc" {
            if let Some(phys_mode) = physical_fallback {
                if let Some(phys_id) = self.state_map.get(phys_mode) {
                    if let Some(profile) = self.get_profile_or_builtin(phys_id) {
                        return Some(profile);
                    }
                }
                if phys_mode == "power_type_c" {
                    if let Some(ac_id) = self.state_map.get("power_ac") {
                        if let Some(profile) = self.get_profile_or_builtin(ac_id) {
                            return Some(profile);
                        }
                    }
                }
            } else if let Some(ac_id) = self.state_map.get("power_ac") {
                if let Some(profile) = self.get_profile_or_builtin(ac_id) {
                    return Some(profile);
                }
            }
        }

        // F06 fallback: Type-C falls back to AC
        if mode == "power_type_c" {
            if let Some(ac_id) = self.state_map.get("power_ac") {
                if let Some(profile) = self.get_profile_or_builtin(ac_id) {
                    return Some(profile);
                }
            }
        }

        if self.state_map.is_empty() && self.profiles.is_empty() {
            return None;
        }

        // Fallback to Office / Balanced profile (including built-ins for custom-only settings.json)
        self.get_profile_or_builtin(PROFILE_ID_OFFICE)
    }

    /// Returns the active profile assigned to a given system power state ("power_ac", "power_bat", "power_type_c", "power_wc").
    /// In accordance with F06, if Type-C has no explicit profile assigned, it falls back to AC.
    pub fn get_active_profile_for_mode(&self, mode: &str) -> Option<&UccProfile> {
        self.get_active_profile_for_mode_with_fallback(mode, None)
    }

    /// Sets the assigned profile ID for a power supply state.
    pub fn set_active_profile_for_mode(&mut self, mode: &str, profile_id: impl Into<String>) {
        self.state_map.insert(mode.to_string(), profile_id.into());
    }
}

/// Helper structure for standalone profile catalogs (e.g. `profiles.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfilesCatalog {
    pub profiles: Vec<UccProfile>,
}

impl ProfilesCatalog {
    pub fn from_json(json_str: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json_str)
    }
}

/// Generates pristine default settings populated with the 4 canonical C++ profiles.
pub fn create_default_settings() -> UccSettings {
    let mut profiles = HashMap::new();
    profiles.insert(
        PROFILE_ID_MAX_ENERGY_SAVE.to_string(),
        default_max_energy_save_profile(),
    );
    profiles.insert(PROFILE_ID_QUIET.to_string(), default_quiet_profile());
    profiles.insert(PROFILE_ID_OFFICE.to_string(), default_office_profile());
    profiles.insert(
        PROFILE_ID_HIGH_PERFORMANCE.to_string(),
        default_high_performance_profile(),
    );

    // Baseline policy (UccDBusService.cpp:4078-4106, contract-locked by
    // `config_backup_and_defaults::fresh_install_assignments_match_baseline_policy`):
    // On fresh install, selects highest-TDP detected default profile and assigns it to AC, Battery, and WC.
    // v1->v2 migration separately corrects `power_bat` to `__quiet__` via `apply_battery_default_fix`.
    let default_assigned = PROFILE_ID_HIGH_PERFORMANCE.to_string();
    let mut state_map = HashMap::new();
    state_map.insert("power_ac".to_string(), default_assigned.clone());
    state_map.insert("power_type_c".to_string(), PROFILE_ID_OFFICE.to_string());
    state_map.insert("power_bat".to_string(), default_assigned.clone());
    state_map.insert("power_wc".to_string(), default_assigned);

    UccSettings {
        keyboard_layout: Some("ansi".to_string()),
        keyboard_backlight_states: Some(vec![
            KeyboardBacklightState {
                red: 0,
                green: 120,
                blue: 215,
                brightness: 50,
            },
            KeyboardBacklightState {
                red: 0,
                green: 120,
                blue: 215,
                brightness: 50,
            },
            KeyboardBacklightState {
                red: 0,
                green: 120,
                blue: 215,
                brightness: 50,
            },
        ]),
        custom_keyboard_profiles: Some(HashMap::new()),
        custom_fan_profiles: None,
        power_devices: None,
        lightbar: None,
        state_map,
        profiles,
        charging_profile: Some("balanced".to_string()),
        charging_priority: Some("performance".to_string()),
        charge_type: Some("Standard".to_string()),
        charge_start_threshold: Some(40),
        charge_end_threshold: Some(80),
        shutdown_time: None,
        fahrenheit: Some(false),
        cpu_settings_enabled: Some(true),
        fan_control_enabled: Some(true),
        keyboard_backlight_control_supported: Some(true),
        ycbcr420_workaround: Some(Vec::new()),
        platform_backend: None,
        water_cooler_enabled: None,
        water_cooler_led: None,
        fn_lock_enabled: None,
        sensor_data_collection: None,
        dgpu_d0_metrics: None,
        monitor_history_horizon_seconds: None,
        experimental: ExperimentalSettings::default(),
        extra: HashMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_settings_round_trip() {
        let original = create_default_settings();
        let json = original.to_json_pretty().expect("serialization failed");
        let restored = UccSettings::from_json(&json).expect("deserialization failed");
        assert_eq!(original, restored);
    }

    #[test]
    fn test_wire_casing_acronyms_exact_match() {
        let settings = create_default_settings();
        let json = settings.to_json().expect("serialize");

        // FINDING-V2-03: tableCPU, tableGPU, autoControlWC must serialize exactly
        assert!(
            json.contains("\"tableCPU\""),
            "Serialization must preserve tableCPU casing"
        );
        assert!(
            json.contains("\"tableGPU\""),
            "Serialization must preserve tableGPU casing"
        );
        assert!(
            json.contains("\"autoControlWC\""),
            "Serialization must preserve autoControlWC casing"
        );
        assert!(
            !json.contains("\"table_cpu\""),
            "Must not serialize snake_case table_cpu"
        );
        assert!(
            !json.contains("\"auto_control_wc\""),
            "Must not serialize snake_case auto_control_wc"
        );
    }

    #[test]
    fn test_profile_lookup_canonical_and_aliases() {
        let settings = create_default_settings();

        assert_eq!(
            settings.get_profile("quiet").map(|p| p.id.as_str()),
            Some(PROFILE_ID_QUIET)
        );
        assert_eq!(
            settings
                .get_profile("Quiet [Built-in]")
                .map(|p| p.id.as_str()),
            Some(PROFILE_ID_QUIET)
        );

        assert_eq!(
            settings.get_profile("balanced").map(|p| p.id.as_str()),
            Some(PROFILE_ID_OFFICE)
        );
        assert_eq!(
            settings
                .get_profile("Office [Built-in]")
                .map(|p| p.id.as_str()),
            Some(PROFILE_ID_OFFICE)
        );

        assert_eq!(
            settings.get_profile("performance").map(|p| p.id.as_str()),
            Some(PROFILE_ID_HIGH_PERFORMANCE)
        );
        assert_eq!(
            settings
                .get_profile("High Performance [Built-in]")
                .map(|p| p.id.as_str()),
            Some(PROFILE_ID_HIGH_PERFORMANCE)
        );
    }

    #[test]
    fn test_type_c_falls_back_to_ac_if_unassigned() {
        let mut settings = create_default_settings();
        settings.state_map.remove("power_type_c");
        settings.state_map.insert(
            "power_ac".to_string(),
            PROFILE_ID_HIGH_PERFORMANCE.to_string(),
        );

        let active = settings.get_active_profile_for_mode("power_type_c");
        assert!(active.is_some());
        assert_eq!(active.unwrap().id, PROFILE_ID_HIGH_PERFORMANCE);
    }

    #[test]
    fn test_serialization_diff_01_no_duplicate_keys() {
        let settings = create_default_settings();
        let json = settings.to_json().expect("serialize");

        let count = json.matches("\"keyboardBacklightStates\"").count();
        assert_eq!(count, 1, "Must never emit duplicate keys (DIFF-01)");
    }

    #[test]
    fn ta_07_power_wc_missing_or_deleted_falls_back_to_physical_mode() {
        let mut settings = create_default_settings();
        let mut custom_ac = default_office_profile();
        custom_ac.id = "frixit-ac".to_string();
        custom_ac.name = "max perfomance".to_string();
        settings.profiles.insert("frixit-ac".to_string(), custom_ac);

        let mut custom_bat = default_quiet_profile();
        custom_bat.id = "frixit-bat".to_string();
        custom_bat.name = "powersave".to_string();
        settings
            .profiles
            .insert("frixit-bat".to_string(), custom_bat);

        settings
            .state_map
            .insert("power_ac".to_string(), "frixit-ac".to_string());
        settings
            .state_map
            .insert("power_bat".to_string(), "frixit-bat".to_string());
        settings.state_map.remove("power_wc");

        assert_eq!(
            settings
                .get_active_profile_for_mode_with_fallback("power_wc", Some("power_ac"))
                .map(|p| p.id.as_str()),
            Some("frixit-ac")
        );
        assert_eq!(
            settings
                .get_active_profile_for_mode_with_fallback("power_wc", Some("power_bat"))
                .map(|p| p.id.as_str()),
            Some("frixit-bat")
        );

        // Deleted target under power_wc also falls back to physical mode
        settings
            .state_map
            .insert("power_wc".to_string(), "deleted-wc-id".to_string());
        assert_eq!(
            settings
                .get_active_profile_for_mode_with_fallback("power_wc", Some("power_ac"))
                .map(|p| p.id.as_str()),
            Some("frixit-ac")
        );
    }

    #[test]
    fn test_custom_profiles_omitted_id_and_name_use_defaults_and_fallback_id() {
        let json = r#"{
            "customFanProfiles": {
                "fan-key-1": { "json": { "curve": [30, 60] } }
            },
            "customKeyboardProfiles": {
                "kb-key-1": { "json": { "color": "blue" } }
            }
        }"#;
        let settings = UccSettings::from_json(json).expect("deserialize");
        let fan = settings
            .custom_fan_profiles
            .as_ref()
            .and_then(|m| m.get("fan-key-1"))
            .expect("fan-key-1 present");
        assert_eq!(fan.id, "fan-key-1");
        assert_eq!(fan.name, "");

        let kb = settings
            .custom_keyboard_profiles
            .as_ref()
            .and_then(|m| m.get("kb-key-1"))
            .expect("kb-key-1 present");
        assert_eq!(kb.id, "");
        assert_eq!(kb.name, "");
    }

    #[test]
    fn w22_09_duplicate_custom_fan_profile_array_ids_rejected() {
        let json = r#"{
            "customFanProfiles": [
                { "id": "dup-fan", "name": "First", "tableCPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}], "tableGPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}] },
                { "id": "dup-fan", "name": "Second", "tableCPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}], "tableGPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}] }
            ]
        }"#;
        let err = UccSettings::from_json(json)
            .expect_err("duplicate customFanProfiles array ids must be rejected");
        assert!(
            err.to_string()
                .contains("duplicate customFanProfiles entry id"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_null_state_map_and_profiles_deserialize_to_empty() {
        let json = r#"{ "stateMap": null, "profiles": null }"#;
        let settings = UccSettings::from_json(json).expect("deserialize with null maps");
        assert!(settings.state_map.is_empty());
        assert!(settings.profiles.is_empty());
    }

    #[test]
    fn test_get_profile_or_builtin_resolves_builtins_when_settings_has_only_custom_profiles() {
        let mut settings = UccSettings {
            profiles: std::collections::HashMap::new(),
            state_map: std::collections::HashMap::new(),
            ..Default::default()
        };
        let custom = UccProfile::new("custom-ac", "Custom AC");
        settings.profiles.insert(custom.id.clone(), custom);

        // Raw get_profile() still only inspects persisted custom profiles.
        assert!(settings.get_profile(PROFILE_ID_OFFICE).is_none());
        assert!(settings.get_profile("Office [Built-in]").is_none());

        // get_profile_or_builtin() resolves built-in IDs, display names, and legacy aliases.
        assert_eq!(
            settings
                .get_profile_or_builtin("Office [Built-in]")
                .map(|p| p.id.as_str()),
            Some(PROFILE_ID_OFFICE)
        );
        assert_eq!(
            settings
                .get_profile_or_builtin("Quiet [Built-in]")
                .map(|p| p.id.as_str()),
            Some(PROFILE_ID_QUIET)
        );
        assert_eq!(
            settings
                .get_profile_or_builtin("balanced")
                .map(|p| p.id.as_str()),
            Some(PROFILE_ID_OFFICE)
        );
        assert_eq!(
            settings
                .get_profile_or_builtin("powersave")
                .map(|p| p.id.as_str()),
            Some(PROFILE_ID_MAX_ENERGY_SAVE)
        );
        assert_eq!(
            settings
                .get_profile_or_builtin("custom-ac")
                .map(|p| p.id.as_str()),
            Some("custom-ac")
        );

        // Explicit state_map entries pointing to a built-in profile resolve via built-ins.
        settings
            .state_map
            .insert("power_ac".to_string(), PROFILE_ID_OFFICE.to_string());
        assert_eq!(
            settings
                .get_active_profile_for_mode("power_ac")
                .map(|p| p.id.as_str()),
            Some(PROFILE_ID_OFFICE)
        );
    }
}
