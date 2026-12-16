// SPDX-License-Identifier: GPL-3.0-or-later

//! Offline configuration import preflight check (`ISSUE-04`).
//! Never opens hardware, D-Bus, or installed settings.

#![cfg_attr(not(windows), forbid(unsafe_code))]

use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::Read as _;
use std::path::Path;
use ucc_config::UccSettings;
use ucc_hardware::PowerDeviceController;
use ucc_lighting::LightbarSettings;

const MAX_IMPORT_BYTES: u64 = ucc_config::MAX_CONFIG_FILE_BYTES as u64;

fn read_json(path: &str) -> Result<Value, String> {
    let target = Path::new(path);
    #[cfg(windows)]
    {
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            ucc_config::verify_ancestors_no_reparse(parent)
                .map_err(|_| format!("Input is not a regular file: {path}"))?;
            let pmeta = std::fs::symlink_metadata(parent)
                .map_err(|_| format!("Cannot open input: {path}"))?;
            if ucc_config::is_reparse_point_or_symlink(&pmeta) || !pmeta.is_dir() {
                return Err(format!("Input is not a regular file: {path}"));
            }
        }
        let lmeta =
            std::fs::symlink_metadata(target).map_err(|_| format!("Cannot open input: {path}"))?;
        if ucc_config::is_reparse_point_or_symlink(&lmeta) || !lmeta.file_type().is_file() {
            return Err(format!("Input is not a regular file: {path}"));
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(
            (nix::fcntl::OFlag::O_NOFOLLOW
                | nix::fcntl::OFlag::O_CLOEXEC
                | nix::fcntl::OFlag::O_NONBLOCK)
                .bits(),
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        opts.custom_flags(ucc_config::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts
        .open(target)
        .map_err(|_| format!("Cannot open input: {path}"))?;
    let meta = file
        .metadata()
        .map_err(|_| format!("Cannot open input: {path}"))?;
    #[cfg(windows)]
    {
        if ucc_config::is_reparse_point_or_symlink(&meta) {
            return Err(format!("Input is not a regular file: {path}"));
        }
    }
    if !meta.is_file() {
        return Err(format!("Input is not a regular file: {path}"));
    }
    if meta.len() > MAX_IMPORT_BYTES {
        return Err(format!("Input exceeds size limit: {path}"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_IMPORT_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| format!("Cannot open input: {path}"))?;
    if bytes.len() as u64 > MAX_IMPORT_BYTES {
        return Err(format!("Input exceeds size limit: {path}"));
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("Invalid JSON in {path}: {e}"))
}

fn run_check(settings_path: &str, caps_path: &str) -> Result<Value, String> {
    let root = read_json(settings_path)?;
    let caps = read_json(caps_path)?;

    let root_str =
        serde_json::to_string(&root).map_err(|e| format!("Failed encoding settings: {e}"))?;
    let parsed_settings = UccSettings::from_json(&root_str)
        .map_err(|e| format!("UCC settings parser rejected import: {e}"))?;
    ucc_config::ConfigManager::validate_settings(&parsed_settings)
        .map_err(|e| format!("UCC settings validation rejected import: {e}"))?;

    let power_devices = root
        .get("powerDevices")
        .ok_or_else(|| "Missing powerDevices section".to_string())?;
    PowerDeviceController::validate(power_devices)?;

    let lightbar = root
        .get("lightbar")
        .ok_or_else(|| "Missing lightbar section".to_string())?;
    LightbarSettings::normalize_json(lightbar).map_err(|e| e.to_string())?;

    let max_brightness = caps
        .get("maxBrightness")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "Missing maxBrightness capability".to_string())?;
    let zones = caps
        .get("zones")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "Missing zones capability".to_string())?;
    if max_brightness <= 0 || zones == 0 || zones > 1024 {
        return Err("Invalid keyboard capabilities".to_string());
    }
    let effective_max_brightness = max_brightness.min(i64::from(u8::MAX));

    if let Some(led_ids_val) = caps.get("ledIds") {
        let led_ids = led_ids_val
            .as_array()
            .ok_or_else(|| "Invalid ledIds capability array".to_string())?;
        if led_ids.len() != zones as usize {
            return Err(format!(
                "ledIds length {} does not match keyboard zones {}",
                led_ids.len(),
                zones
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for item in led_ids {
            let id = item
                .as_i64()
                .ok_or_else(|| "Non-integer entry in ledIds".to_string())?;
            if id < 0 || !seen.insert(id) {
                return Err(format!("Invalid or duplicate LED ID: {id}"));
            }
        }
    }

    let validate_state_entry = |obj: &serde_json::Map<String, Value>,
                                default_brightness: Option<i64>|
     -> Result<(), String> {
        for ch in ["red", "green", "blue", "brightness"] {
            let v = match obj.get(ch) {
                Some(n) => n
                    .as_i64()
                    .ok_or_else(|| format!("Invalid keyboard channel: {ch}"))?,
                None if ch == "brightness" => {
                    default_brightness.ok_or_else(|| format!("Invalid keyboard channel: {ch}"))?
                }
                None => return Err(format!("Invalid keyboard channel: {ch}")),
            };
            let max = if ch == "brightness" {
                effective_max_brightness
            } else {
                255
            };
            if !(0..=max).contains(&v) {
                return Err(format!("Keyboard value out of range for {ch}: {v}"));
            }
        }
        Ok(())
    };

    let states = root
        .get("keyboardBacklightStates")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Missing keyboardBacklightStates array".to_string())?;
    if states.len() != zones as usize {
        return Err("Keyboard zone count differs from hardware".to_string());
    }
    for st in states {
        let obj = st
            .as_object()
            .ok_or_else(|| "Invalid keyboard state entry".to_string())?;
        validate_state_entry(obj, None)?;
    }

    if let Some(custom_kbd) = parsed_settings.custom_keyboard_profiles.as_ref() {
        for (id, entry) in custom_kbd {
            let (arr, default_brightness) = if let Some(flat) = entry.json.as_array() {
                (flat, None)
            } else if let Some(obj) = entry.json.as_object() {
                let default_brightness = if let Some(b_val) = obj.get("brightness") {
                    let b = b_val.as_i64().ok_or_else(|| {
                        format!("Invalid 'brightness' in customKeyboardProfiles.{id}")
                    })?;
                    if b < 0 || b > effective_max_brightness {
                        return Err(format!(
                            "Brightness {b} out of range 0..={effective_max_brightness} in customKeyboardProfiles.{id}"
                        ));
                    }
                    Some(b)
                } else {
                    None
                };
                let Some(states_val) = obj.get("states") else {
                    return Err(format!(
                        "Missing 'states' array in customKeyboardProfiles.{id}"
                    ));
                };
                let states_arr = states_val.as_array().ok_or_else(|| {
                    format!("Invalid 'states' (expected array) in customKeyboardProfiles.{id}")
                })?;
                (states_arr, default_brightness)
            } else {
                return Err(format!(
                    "Invalid customKeyboardProfiles.{id} (expected array or object with 'states')"
                ));
            };
            if arr.len() as u64 != zones {
                return Err(format!(
                    "Keyboard zone count mismatch in customKeyboardProfiles.{id}: got {}, expected {zones}",
                    arr.len()
                ));
            }
            for st in arr {
                let obj = st
                    .as_object()
                    .ok_or_else(|| format!("Invalid state entry in customKeyboardProfiles.{id}"))?;
                validate_state_entry(obj, default_brightness)?;
            }
        }
    }

    fn parse_rounded_curve_coord(v: &Value) -> Option<i64> {
        v.as_i64().or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.round() as i64)
        })
    }

    if let Some(custom_fans) = parsed_settings.custom_fan_profiles.as_ref() {
        const ALLOWED_FAN_KEYS: &[&str] = &[
            "id",
            "name",
            "tableCPU",
            "cpu",
            "tableGPU",
            "gpu",
            "tableWaterCoolerFan",
            "waterCoolerFan",
            "tablePump",
            "pump",
            "manualPumpVoltage",
            "manualFanSpeed",
        ];
        for (id, fan_entry) in custom_fans {
            if id.trim().is_empty() {
                return Err("Invalid customFanProfiles entry: id must not be empty".to_string());
            }
            let owned_parsed;
            let obj = match &fan_entry.json {
                Value::Object(map) => map,
                Value::String(raw_str) => {
                    owned_parsed = serde_json::from_str::<Value>(raw_str)
                        .map_err(|e| format!("Invalid customFanProfiles.{id}.json string: {e}"))?;
                    owned_parsed.as_object().ok_or_else(|| {
                        format!("Invalid customFanProfiles.{id}.json (expected JSON object)")
                    })?
                }
                _ => {
                    return Err(format!(
                        "Invalid customFanProfiles.{id}.json (expected JSON object)"
                    ));
                }
            };
            for key in obj.keys() {
                if !ALLOWED_FAN_KEYS.contains(&key.as_str()) {
                    return Err(format!(
                        "Unknown key '{key}' in customFanProfiles.{id}.json"
                    ));
                }
            }
            if let Some(raw_voltage) = obj.get("manualPumpVoltage") {
                if !raw_voltage.is_null() {
                    let Some(voltage) = raw_voltage.as_i64() else {
                        return Err(format!(
                            "Invalid manualPumpVoltage (expected integer) in customFanProfiles.{id}.json"
                        ));
                    };
                    if !matches!(voltage, -1 | 0 | 2 | 3 | 4) {
                        return Err(format!(
                            "Invalid manualPumpVoltage {voltage} in customFanProfiles.{id}.json (allowed: -1, 0, 2, 3, 4; V12/1 is forbidden)"
                        ));
                    }
                }
            }
            if let Some(raw_speed) = obj.get("manualFanSpeed") {
                if !raw_speed.is_null() {
                    let Some(speed) = raw_speed.as_i64() else {
                        return Err(format!(
                            "Invalid manualFanSpeed (expected integer) in customFanProfiles.{id}.json"
                        ));
                    };
                    if speed != -1 && !(0..=100).contains(&speed) {
                        return Err(format!(
                            "Invalid manualFanSpeed {speed} in customFanProfiles.{id}.json (allowed: -1 or 0..=100)"
                        ));
                    }
                }
            }
            for (curve_key, max_speed) in [
                ("tableCPU", 100i64),
                ("cpu", 100i64),
                ("tableGPU", 100i64),
                ("gpu", 100i64),
                ("tablePump", 3i64),
                ("pump", 3i64),
                ("tableWaterCoolerFan", 100i64),
                ("waterCoolerFan", 100i64),
            ] {
                if let Some(raw_curve) = obj.get(curve_key) {
                    if raw_curve.is_null() {
                        continue;
                    }
                    let points = raw_curve.as_array().ok_or_else(|| {
                        format!("Invalid {curve_key} (expected array) in customFanProfiles.{id}")
                    })?;
                    let mut prev: Option<(i64, i64)> = None;
                    for pt in points {
                        let pt_obj = pt.as_object().ok_or_else(|| {
                            format!("Invalid point (expected object) in customFanProfiles.{id}.{curve_key}")
                        })?;
                        for pt_key in pt_obj.keys() {
                            if pt_key != "temp" && pt_key != "speed" {
                                return Err(format!(
                                    "Unknown key '{pt_key}' in customFanProfiles.{id}.{curve_key} point"
                                ));
                            }
                        }
                        let temp = pt
                            .get("temp")
                            .and_then(parse_rounded_curve_coord)
                            .ok_or_else(|| {
                                format!("Invalid temp in customFanProfiles.{id}.{curve_key}")
                            })?;
                        let speed = pt
                            .get("speed")
                            .and_then(parse_rounded_curve_coord)
                            .ok_or_else(|| {
                                format!("Invalid speed in customFanProfiles.{id}.{curve_key}")
                            })?;
                        if !(-20..=150).contains(&temp) || !(0..=max_speed).contains(&speed) {
                            return Err(format!(
                                "Out-of-range fan point ({temp}, {speed}) in customFanProfiles.{id}.{curve_key}"
                            ));
                        }
                        if let Some((prev_temp, prev_speed)) = prev {
                            if temp <= prev_temp || speed < prev_speed {
                                return Err(format!(
                                    "Non-monotonic curve point ({temp}, {speed}) after ({prev_temp}, {prev_speed}) in customFanProfiles.{id}.{curve_key}"
                                ));
                            }
                        }
                        prev = Some((temp, speed));
                    }
                }
            }
        }
    }

    for (id, prof) in &parsed_settings.profiles {
        if prof.id != *id {
            return Err("Profile identity mismatch in profiles map".to_string());
        }
        prof.validate().map_err(|e| e.to_string())?;
        if let Some(ref kb_id) = prof.selected_keyboard_profile {
            let kb_trimmed = kb_id.trim();
            if !kb_trimmed.is_empty() && !kb_trimmed.starts_with("__") {
                let exists = parsed_settings
                    .custom_keyboard_profiles
                    .as_ref()
                    .is_some_and(|custom_kbd| custom_kbd.contains_key(kb_trimmed));
                if !exists {
                    return Err(format!(
                        "Profile {id} references unknown selectedKeyboardProfile: {kb_trimmed}"
                    ));
                }
            }
        }
    }

    let mut validated_modes = 0usize;
    for mode in ["ac", "type_c", "bat"] {
        let key = format!("power_{mode}");
        let id = parsed_settings
            .state_map
            .get(&key)
            .ok_or_else(|| format!("Missing stateMap entry: {key}"))?;
        let prof = parsed_settings
            .profiles
            .get(id)
            .ok_or_else(|| format!("stateMap points to missing profile: {id}"))?;
        if prof.id != *id {
            return Err("Profile identity changed during UCC parsing".to_string());
        }
        prof.validate().map_err(|e| e.to_string())?;
        validated_modes += 1;
    }
    if let Some(wc_id) = parsed_settings.state_map.get("power_wc") {
        let prof = parsed_settings
            .profiles
            .get(wc_id)
            .ok_or_else(|| format!("stateMap points to missing profile: {wc_id}"))?;
        if prof.id != *wc_id {
            return Err("Profile identity changed during UCC parsing".to_string());
        }
        prof.validate().map_err(|e| e.to_string())?;
    }

    let devices_len = power_devices
        .get("devices")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);

    Ok(json!({
        "ok": true,
        "profiles": validated_modes,
        "keyboardZones": zones,
        "devices": devices_len,
    }))
}

fn write_stderr_line(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        write_stderr_line("Usage: ucc-import-check SETTINGS CAPABILITIES");
        std::process::exit(2);
    }
    match run_check(&args[1], &args[2]) {
        Ok(summary) => {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            if let Err(err) = writeln!(stdout, "{summary}") {
                if err.kind() != std::io::ErrorKind::BrokenPipe {
                    write_stderr_line(&format!(
                        "ucc-import-check: failed writing to stdout: {err}"
                    ));
                    std::process::exit(1);
                }
            }
        }
        Err(err) => {
            write_stderr_line(&format!("Import rejected: {err}"));
            std::process::exit(1);
        }
    }
}
