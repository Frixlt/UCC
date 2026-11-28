// SPDX-License-Identifier: GPL-3.0-or-later

use crate::error::ValidationError;
use serde::{Deserialize, Serialize};

/// Allowed actions for the physical `0x00B0` performance mode button.
pub const VALID_MODE_BUTTON_ACTIONS: &[&str] = &[
    "firmware",
    "cycle_profiles",
    "toggle_custom_max",
    "emit_key_f14",
];

/// Default action for `ExperimentalSettings::mode_button_0x00b0_action`.
pub fn default_mode_btn() -> String {
    "firmware".to_string()
}

/// Experimental feature toggles stored under `experimental` in `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentalSettings {
    #[serde(rename = "modeButton0x00b0Action", default = "default_mode_btn")]
    pub mode_button_0x00b0_action: String,
}

impl Default for ExperimentalSettings {
    fn default() -> Self {
        Self {
            mode_button_0x00b0_action: default_mode_btn(),
        }
    }
}

impl ExperimentalSettings {
    /// Validates experimental settings against the frozen v1.0.0 contract.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !VALID_MODE_BUTTON_ACTIONS.contains(&self.mode_button_0x00b0_action.as_str()) {
            return Err(ValidationError::Custom(format!(
                "invalid modeButton0x00b0Action '{}': must be one of {:?}",
                self.mode_button_0x00b0_action, VALID_MODE_BUTTON_ACTIONS
            )));
        }
        Ok(())
    }
}
