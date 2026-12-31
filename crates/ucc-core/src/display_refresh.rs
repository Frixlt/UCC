// SPDX-License-Identifier: GPL-3.0-or-later
//! Display refresh-rate policy modes (`off` / `notify` / `force`) and shared range/validation helpers.

use crate::error::ValidationError;
use serde::{Deserialize, Serialize};

/// Minimum allowed display refresh rate in Hz (shared SSOT across v1 and v2 schemas).
pub const DISPLAY_REFRESH_RATE_MIN_HZ: u16 = 1;
/// Maximum allowed display refresh rate in Hz (shared SSOT across v1 and v2 schemas).
pub const DISPLAY_REFRESH_RATE_MAX_HZ: u16 = 1000;
const MAX_DISPLAY_REFRESH_RATE_HZ: i32 = DISPLAY_REFRESH_RATE_MAX_HZ as i32;
const MAX_DISPLAY_RESOLUTION_PX: i32 = 16384;

/// Display refresh rate policy mode when activating a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayRefreshRateMode {
    #[default]
    Off,
    Notify,
    Force,
}

impl DisplayRefreshRateMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Notify => "notify",
            Self::Force => "force",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "notify" => Some(Self::Notify),
            "force" => Some(Self::Force),
            _ => None,
        }
    }
}

/// Derives the effective 3-state refresh rate policy from an optional explicit mode and legacy
/// `useRefRate` / `refreshRate` fields.
pub fn effective_refresh_rate_mode(
    explicit: Option<DisplayRefreshRateMode>,
    use_ref_rate: bool,
    refresh_rate: i32,
) -> DisplayRefreshRateMode {
    match explicit {
        Some(mode) => mode,
        None if use_ref_rate && refresh_rate > 0 => DisplayRefreshRateMode::Notify,
        None => DisplayRefreshRateMode::Off,
    }
}

/// Validates v1 `ProfileDisplay` fields against SSOT brightness, refresh-rate, resolution, and lid bounds.
pub fn validate_profile_display(d: &crate::profile::ProfileDisplay) -> Result<(), ValidationError> {
    if d.use_brightness && !(0..=100).contains(&d.brightness) {
        return Err(ValidationError::InvalidDisplayBrightness(d.brightness));
    }
    let mode_needs_hz = d.effective_refresh_rate_mode() != DisplayRefreshRateMode::Off;
    if (d.use_ref_rate || mode_needs_hz)
        && !(1..=MAX_DISPLAY_REFRESH_RATE_HZ).contains(&d.refresh_rate)
    {
        return Err(ValidationError::Custom(format!(
            "invalid display refreshRate {} (must be 1..={MAX_DISPLAY_REFRESH_RATE_HZ} when refresh rate switching is enabled)",
            d.refresh_rate
        )));
    }
    if d.use_resolution
        && (!(1..=MAX_DISPLAY_RESOLUTION_PX).contains(&d.x_resolution)
            || !(1..=MAX_DISPLAY_RESOLUTION_PX).contains(&d.y_resolution))
    {
        return Err(ValidationError::Custom(format!(
            "invalid display resolution {}x{} (must be 1..={MAX_DISPLAY_RESOLUTION_PX} when useResolution is true)",
            d.x_resolution, d.y_resolution
        )));
    }
    if let Some(ref action) = d.lid_close_action {
        let trimmed = action.trim();
        if !trimmed.is_empty()
            && !matches!(
                trimmed,
                "screen_off" | "ignore" | "suspend" | "hibernate" | "poweroff" | "lock"
            )
        {
            return Err(ValidationError::Custom(format!(
                "invalid display lidCloseAction '{action}'"
            )));
        }
    }
    Ok(())
}

/// Validates v2 `DisplayPolicyV2` brightness and refresh-rate bounds.
pub fn validate_display_policy_v2(
    brightness_pct: Option<u8>,
    refresh_rate_hz: Option<u16>,
) -> Result<(), String> {
    if brightness_pct.is_some_and(|b| b > 100) {
        return Err("display.brightness_pct must be in 0..=100".to_string());
    }
    if refresh_rate_hz.is_some_and(|hz| {
        !(DISPLAY_REFRESH_RATE_MIN_HZ..=DISPLAY_REFRESH_RATE_MAX_HZ).contains(&hz)
    }) {
        return Err(format!(
            "display.refresh_rate_hz must be in {DISPLAY_REFRESH_RATE_MIN_HZ}..={DISPLAY_REFRESH_RATE_MAX_HZ}"
        ));
    }
    Ok(())
}

/// Raw deserialization DTO for `DisplayPolicyV2`.
#[derive(Deserialize)]
pub struct RawDisplayPolicyV2 {
    #[serde(default)]
    pub brightness_pct: Option<u8>,
    #[serde(default)]
    pub refresh_rate_hz: Option<u16>,
    #[serde(default)]
    pub refresh_rate_mode: Option<DisplayRefreshRateMode>,
}

/// Legacy wire DTO for `ProfileDisplay` (re-exported from `ucc_core::dto`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyDisplayDto {
    #[serde(
        default = "default_hundred",
        deserialize_with = "crate::profile::deserialize_null_brightness"
    )]
    pub brightness: i32,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub use_brightness: bool,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "crate::profile::deserialize_null_neg_one"
    )]
    pub refresh_rate: i32,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub use_ref_rate: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "refreshRateMode"
    )]
    pub refresh_rate_mode: Option<DisplayRefreshRateMode>,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "crate::profile::deserialize_null_neg_one"
    )]
    pub x_resolution: i32,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "crate::profile::deserialize_null_neg_one"
    )]
    pub y_resolution: i32,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub use_resolution: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "lidCloseAction"
    )]
    pub lid_close_action: Option<String>,
}

const fn default_hundred() -> i32 {
    100
}

const fn default_neg_one() -> i32 {
    -1
}
