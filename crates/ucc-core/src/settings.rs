// SPDX-License-Identifier: GPL-3.0-or-later

use crate::error::ValidationError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Allowed actions for the physical `0x00B0` performance mode button.
pub const VALID_MODE_BUTTON_ACTIONS: &[&str] = &[
    "firmware",
    "cycle_profiles",
    "toggle_custom_max",
    "emit_key_f14",
];

/// Supported WMI hotkey identifiers for full hardware hotkey remapping (`experimental.hotkeyActions`).
pub const VALID_HOTKEY_IDS: &[&str] = &[
    "fn_f2",
    "fn_f4",
    "fn_f6",
    "fn_f7",
    "camera",
    "fan_boost",
    "mode_button",
];

/// Supported actions for remappable WMI hotkeys (`experimental.hotkeyActions`).
pub const VALID_HOTKEY_ACTIONS: &[&str] = &[
    "default",
    "firmware",
    "disabled",
    "lock_screen",
    "cycle_profiles",
    "toggle_custom_max",
    "toggle_webcam",
    "toggle_win_lock",
    "emit_key_f13",
    "emit_key_f14",
    "emit_key_f15",
    "emit_key_f16",
    "emit_key_f17",
    "emit_key_f18",
    "emit_key_f19",
    "emit_key_f20",
];

/// Default action for `ExperimentalSettings::mode_button_0x00b0_action`.
pub fn default_mode_btn() -> String {
    "firmware".to_string()
}

fn deserialize_null_mode_btn<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_else(default_mode_btn))
}

/// Experimental feature toggles stored under `experimental` in `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExperimentalSettings {
    #[serde(rename = "modeButton0x00b0Action")]
    pub mode_button_0x00b0_action: String,

    /// Per-hotkey remapping table (`VALID_HOTKEY_IDS` -> `VALID_HOTKEY_ACTIONS`).
    #[serde(rename = "hotkeyActions", skip_serializing_if = "BTreeMap::is_empty")]
    pub hotkey_actions: BTreeMap<String, String>,

    /// Forward-compatible preservation of unknown v1.1+ experimental settings across downgrades.
    #[serde(flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct RawExperimentalSettings {
    #[serde(
        rename = "modeButton0x00b0Action",
        default = "default_mode_btn",
        deserialize_with = "deserialize_null_mode_btn"
    )]
    mode_button_0x00b0_action: String,
    #[serde(
        rename = "hotkeyActions",
        default,
        deserialize_with = "crate::profile::deserialize_null_default"
    )]
    hotkey_actions: BTreeMap<String, String>,
    #[serde(flatten, default)]
    extra: BTreeMap<String, serde_json::Value>,
}

impl<'de> Deserialize<'de> for ExperimentalSettings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawExperimentalSettings::deserialize(deserializer)?;
        let settings = Self {
            mode_button_0x00b0_action: raw.mode_button_0x00b0_action,
            hotkey_actions: raw.hotkey_actions,
            extra: raw.extra,
        };
        settings.validate().map_err(serde::de::Error::custom)?;
        Ok(settings)
    }
}

impl Default for ExperimentalSettings {
    fn default() -> Self {
        Self {
            mode_button_0x00b0_action: default_mode_btn(),
            hotkey_actions: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl ExperimentalSettings {
    /// Validates experimental settings against the contract.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !VALID_MODE_BUTTON_ACTIONS.contains(&self.mode_button_0x00b0_action.as_str()) {
            return Err(ValidationError::Custom(format!(
                "invalid modeButton0x00b0Action '{}': must be one of {:?}",
                self.mode_button_0x00b0_action, VALID_MODE_BUTTON_ACTIONS
            )));
        }
        for (key, action) in &self.hotkey_actions {
            if !VALID_HOTKEY_IDS.contains(&key.as_str()) {
                return Err(ValidationError::Custom(format!(
                    "invalid hotkeyActions key '{key}': must be one of {:?}",
                    VALID_HOTKEY_IDS
                )));
            }
            if !VALID_HOTKEY_ACTIONS.contains(&action.as_str()) {
                return Err(ValidationError::Custom(format!(
                    "invalid hotkeyActions action '{action}' for '{key}': must be one of {:?}",
                    VALID_HOTKEY_ACTIONS
                )));
            }
            if action == "firmware" && key != "mode_button" {
                return Err(ValidationError::Custom(format!(
                    "invalid hotkeyActions action 'firmware' for '{key}': only valid for 'mode_button'"
                )));
            }
        }
        for reserved in ["modeButton0x00b0Action", "hotkeyActions"] {
            if self.extra.contains_key(reserved) {
                return Err(ValidationError::Custom(format!(
                    "experimental.extra must not shadow known key '{reserved}'"
                )));
            }
        }
        Ok(())
    }
}
