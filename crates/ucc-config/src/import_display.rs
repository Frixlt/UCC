// SPDX-License-Identifier: GPL-3.0-or-later
//! Display refresh-rate and mode validation/normalization helpers for imported configs.

use crate::error::ConfigError;
use serde_json::{json, Map, Value};

pub(crate) fn validate_and_normalize_display_refresh_rate(
    display: &mut Map<String, Value>,
) -> Result<(), ConfigError> {
    match display.get("refreshRate") {
        None | Some(Value::Null) => {
            display.insert("refreshRate".to_string(), json!(-1));
        }
        Some(Value::Number(num)) => {
            if let Some(i) = num.as_i64() {
                if i != -1 && !(1..=1000).contains(&i) {
                    return Err(ConfigError::Validation(
                        "Invalid display refreshRate".to_string(),
                    ));
                }
            } else {
                let rate = num
                    .as_f64()
                    .filter(|r| r.is_finite() && (*r == -1.0 || (1.0..=1000.0).contains(r)))
                    .ok_or_else(|| {
                        ConfigError::Validation("Invalid display refreshRate".to_string())
                    })?;
                let rounded = if rate == -1.0 {
                    -1_i64
                } else {
                    (rate + 0.5).floor() as i64
                };
                display.insert("refreshRate".to_string(), json!(rounded));
            }
        }
        _ => {
            return Err(ConfigError::Validation(
                "Invalid display refreshRate".to_string(),
            ));
        }
    }
    if let Some(mode_val) = display.get("refreshRateMode").filter(|v| !v.is_null()) {
        let ok = mode_val
            .as_str()
            .and_then(ucc_core::DisplayRefreshRateMode::parse_str)
            .is_some();
        if !ok {
            return Err(ConfigError::Validation(
                "Invalid display refreshRateMode (expected off, notify, or force)".to_string(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn migrate_refresh_rate_hz(
    id: &ucc_core::schema_v2::ProfileId,
    use_ref_rate: bool,
    refresh_rate: i32,
    warnings: &mut Vec<String>,
) -> Option<u16> {
    use_ref_rate.then_some(refresh_rate).and_then(|r| {
        u16::try_from(r).ok().or_else(|| {
            warnings.push(format!(
                "profile '{id}' dropped out-of-range display.refresh_rate={r}"
            ));
            None
        })
    })
}
