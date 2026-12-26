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

/// Returns `true` if any keyboard brightness field in `profiles`, `keyboardBacklightStates`,
/// or `customKeyboardProfiles` uses a value in `101..=255`, indicating raw `0..=255` scale.
fn detect_raw_255_kb_scale(val: &Value) -> bool {
    let is_raw = |v: &Value| v.as_i64().is_some_and(|n| (101..=255).contains(&n));

    if let Some(profiles) = val.get("profiles").and_then(Value::as_object) {
        for prof in profiles.values() {
            if prof
                .get("keyboard")
                .and_then(|k| k.get("brightness"))
                .is_some_and(is_raw)
            {
                return true;
            }
        }
    }
    if let Some(states) = val.get("keyboardBacklightStates").and_then(Value::as_array) {
        for state in states {
            if state.get("brightness").is_some_and(is_raw) {
                return true;
            }
        }
    }
    if let Some(custom) = val.get("customKeyboardProfiles").and_then(Value::as_object) {
        for entry in custom.values() {
            if let Some(raw_json) = entry.get("json") {
                match raw_json {
                    Value::Object(obj) => {
                        if obj.get("brightness").is_some_and(is_raw) {
                            return true;
                        }
                        if obj
                            .get("states")
                            .and_then(Value::as_array)
                            .is_some_and(|arr| {
                                arr.iter().any(|s| s.get("brightness").is_some_and(is_raw))
                            })
                        {
                            return true;
                        }
                    }
                    Value::String(s) => {
                        if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                            if parsed.get("brightness").is_some_and(is_raw) {
                                return true;
                            }
                            if parsed
                                .get("states")
                                .and_then(Value::as_array)
                                .is_some_and(|arr| {
                                    arr.iter()
                                        .any(|st| st.get("brightness").is_some_and(is_raw))
                                })
                            {
                                return true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    false
}

fn scale_kb_brightness_field(
    field: &mut Value,
    max_brightness: i64,
    context: &str,
    warnings: &mut Vec<String>,
) {
    if let Some(raw) = field.as_i64().filter(|v| (0..=max_brightness).contains(v)) {
        let pct = i64::from(scale_kb_brightness_raw_to_pct(raw, max_brightness));
        if pct != raw {
            warnings.push(format!(
                "{context} scaled legacy brightness {raw}/{max_brightness} -> {pct}%"
            ));
        }
        *field = Value::from(pct);
    }
}

/// Normalizes keyboard brightness values across `profiles[*].keyboard.brightness`,
/// `keyboardBacklightStates[*].brightness`, and `customKeyboardProfiles[*].json` when the
/// source JSON uses raw `0..=max_brightness` hardware units (no `101..=255` discontinuity).
pub(crate) fn normalize_profile_kb_brightness_from_max(
    val: &mut Value,
    max_brightness: i64,
    warnings: &mut Vec<String>,
) {
    if max_brightness <= 0 {
        return;
    }
    if let Some(profiles) = val.get_mut("profiles").and_then(Value::as_object_mut) {
        for (key, prof) in profiles {
            if let Some(b) = prof
                .get_mut("keyboard")
                .and_then(|k| k.get_mut("brightness"))
            {
                scale_kb_brightness_field(
                    b,
                    max_brightness,
                    &format!("profile '{key}' keyboard.brightness"),
                    warnings,
                );
            }
        }
    }
    if let Some(states) = val
        .get_mut("keyboardBacklightStates")
        .and_then(Value::as_array_mut)
    {
        for (idx, state) in states.iter_mut().enumerate() {
            if let Some(b) = state.get_mut("brightness") {
                scale_kb_brightness_field(
                    b,
                    max_brightness,
                    &format!("keyboardBacklightStates[{idx}].brightness"),
                    warnings,
                );
            }
        }
    }
    if let Some(custom) = val
        .get_mut("customKeyboardProfiles")
        .and_then(Value::as_object_mut)
    {
        for (key, entry) in custom {
            let Some(raw_json) = entry.get_mut("json") else {
                continue;
            };
            match raw_json {
                Value::Object(obj) => {
                    if let Some(b) = obj.get_mut("brightness") {
                        scale_kb_brightness_field(
                            b,
                            max_brightness,
                            &format!("customKeyboardProfiles.{key}.json.brightness"),
                            warnings,
                        );
                    }
                    if let Some(states) = obj.get_mut("states").and_then(Value::as_array_mut) {
                        for (idx, state) in states.iter_mut().enumerate() {
                            if let Some(b) = state.get_mut("brightness") {
                                scale_kb_brightness_field(
                                    b,
                                    max_brightness,
                                    &format!(
                                        "customKeyboardProfiles.{key}.json.states[{idx}].brightness"
                                    ),
                                    warnings,
                                );
                            }
                        }
                    }
                }
                Value::String(s) => {
                    if let Ok(mut parsed) = serde_json::from_str::<Value>(s) {
                        let before = warnings.len();
                        if let Some(b) = parsed.get_mut("brightness") {
                            scale_kb_brightness_field(
                                b,
                                max_brightness,
                                &format!("customKeyboardProfiles.{key}.json.brightness"),
                                warnings,
                            );
                        }
                        if let Some(states) = parsed.get_mut("states").and_then(Value::as_array_mut)
                        {
                            for (idx, state) in states.iter_mut().enumerate() {
                                if let Some(b) = state.get_mut("brightness") {
                                    scale_kb_brightness_field(
                                        b,
                                        max_brightness,
                                        &format!(
                                            "customKeyboardProfiles.{key}.json.states[{idx}].brightness"
                                        ),
                                        warnings,
                                    );
                                }
                            }
                        }
                        if warnings.len() > before {
                            if let Ok(encoded) = serde_json::to_string(&parsed) {
                                *s = encoded;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// Normalizes keyboard brightness values when any brightness entry in the document exceeds `100`
/// (up to `255`), scaling **all** `0..=255` entries consistently across `profiles`,
/// `keyboardBacklightStates`, and `customKeyboardProfiles` so there is no `1..=100` vs `101..=255`
/// discontinuity. Configs already in `0..=100%` are left unchanged.
pub(crate) fn normalize_legacy_keyboard_brightness(val: &mut Value, warnings: &mut Vec<String>) {
    if !detect_raw_255_kb_scale(val) {
        return;
    }
    normalize_profile_kb_brightness_from_max(val, 255, warnings);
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
