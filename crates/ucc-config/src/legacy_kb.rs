// SPDX-License-Identifier: GPL-3.0-or-later
//! Backward compatibility for legacy v1 profile `keyboard.brightness` values (`0..=255`).

use crate::settings::UccSettings;
use serde_json::Value;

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
            let pct = ((raw * 100 + 127) / 255).min(100);
            *b = Value::from(pct);
            warnings.push(format!(
                "profile '{key}' normalized legacy keyboard.brightness {raw} (0..=255) -> {pct}%"
            ));
        }
    }
}

pub(crate) fn deserialize_settings_with_legacy_kb_brightness(
    json_str: &str,
) -> Result<UccSettings, serde_json::Error> {
    let err = match serde_json::from_str::<UccSettings>(json_str) {
        Ok(s) => return Ok(s),
        Err(e) => e,
    };
    if !err.to_string().contains("keyboard brightness") {
        return Err(err);
    }
    let (mut val, mut warnings) = (serde_json::from_str::<Value>(json_str)?, Vec::new());
    normalize_legacy_keyboard_brightness(&mut val, &mut warnings);
    if warnings.is_empty() {
        return Err(err);
    }
    for w in &warnings {
        tracing::warn!("{w}");
    }
    serde_json::from_value(val)
}
