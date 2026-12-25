// SPDX-License-Identifier: GPL-3.0-or-later
//! Backward compatibility and unified scaling for keyboard brightness values (`0..=255` -> `0..=100%`).

use crate::settings::UccSettings;
use serde_json::Value;

/// Scales a raw hardware keyboard brightness value in `0..=max_brightness` to `0..=100%`.
/// Returns `0` when `max_brightness <= 0`.
#[must_use]
pub fn scale_kb_brightness_raw_to_pct(raw: i64, max_brightness: i64) -> u8 {
    if max_brightness <= 0 {
        return 0;
    }
    let clamped = raw.clamp(0, max_brightness);
    let pct = (clamped * 100 + max_brightness / 2) / max_brightness;
    pct.clamp(0, 100) as u8
}

/// Normalizes profile `keyboard.brightness` values when the source JSON uses legacy `0..=255`
/// hardware units on values above `100` (avoiding breaking existing `0..=100%` configs).
pub(crate) fn normalize_legacy_keyboard_brightness(val: &mut Value, warnings: &mut Vec<String>) {
    let Some(profiles) = val.get_mut("profiles").and_then(Value::as_object_mut) else {
        return;
    };
    for (key, prof) in profiles {
        let Some(b) = prof
            .get_mut("keyboard")
            .and_then(|k| k.get_mut("brightness"))
        else {
            continue;
        };
        if let Some(raw) = b.as_i64().filter(|v| (101..=255).contains(v)) {
            let pct = i64::from(scale_kb_brightness_raw_to_pct(raw, 255));
            *b = Value::from(pct);
            warnings.push(format!(
                "profile '{key}' normalized legacy keyboard.brightness {raw} (0..=255) -> {pct}%"
            ));
        }
    }
}

/// Normalizes profile `keyboard.brightness` values when the caller knows the source uses
/// raw `0..=max_brightness` hardware units (no `101..=255` discontinuity).
#[allow(dead_code)]
pub(crate) fn normalize_profile_kb_brightness_from_max(
    val: &mut Value,
    max_brightness: i64,
    warnings: &mut Vec<String>,
) {
    if max_brightness <= 0 {
        return;
    }
    let Some(profiles) = val.get_mut("profiles").and_then(Value::as_object_mut) else {
        return;
    };
    for (key, prof) in profiles {
        let Some(b) = prof
            .get_mut("keyboard")
            .and_then(|k| k.get_mut("brightness"))
        else {
            continue;
        };
        if let Some(raw) = b.as_i64().filter(|v| (0..=max_brightness).contains(v)) {
            let pct = i64::from(scale_kb_brightness_raw_to_pct(raw, max_brightness));
            if pct != raw {
                warnings.push(format!(
                    "profile '{key}' scaled keyboard.brightness {raw}/{max_brightness} -> {pct}%"
                ));
            }
            *b = Value::from(pct);
        }
    }
}

/// Deserializes `UccSettings` from a `serde_json::Value`, applying legacy `0..=255`
/// keyboard brightness normalization consistently when needed.
pub(crate) fn deserialize_settings_value_with_legacy_kb_brightness(
    mut val: Value,
) -> Result<UccSettings, serde_json::Error> {
    let mut warnings = Vec::new();
    normalize_legacy_keyboard_brightness(&mut val, &mut warnings);
    for w in &warnings {
        tracing::warn!("{w}");
    }
    serde_json::from_value(val)
}

/// Deserializes `UccSettings` from JSON text, applying legacy `0..=255` keyboard brightness
/// normalization if initial deserialization fails on out-of-range keyboard brightness.
pub(crate) fn deserialize_settings_with_legacy_kb_brightness(
    json_str: &str,
) -> Result<UccSettings, serde_json::Error> {
    let err = match serde_json::from_str::<UccSettings>(json_str) {
        Ok(s) => return Ok(s),
        Err(e) => e,
    };
    let mut val = serde_json::from_str::<Value>(json_str)?;
    let mut warnings = Vec::new();
    normalize_legacy_keyboard_brightness(&mut val, &mut warnings);
    if warnings.is_empty() {
        return Err(err);
    }
    for w in &warnings {
        tracing::warn!("{w}");
    }
    serde_json::from_value(val)
}
