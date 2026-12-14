// SPDX-License-Identifier: GPL-3.0-or-later
//! Client-side validation for power/device policy JSON matching `uccd`'s whitelist.
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeSet;

pub const VALID_MODES: &[&str] = &["ac", "type_c", "bat"];
pub const VALID_GOVERNORS: &[&str] = &[
    "",
    "performance",
    "powersave",
    "ondemand",
    "conservative",
    "schedutil",
    "userspace",
];
pub const VALID_EPP: &[&str] = &[
    "",
    "default",
    "performance",
    "balance_performance",
    "balance_power",
    "power",
];
pub const VALID_ASPM: &[&str] = &["", "default", "performance", "powersave", "powersupersave"];
pub const WHITELISTED_SYS_PATHS: &[&str] = &[
    "/sys/module/snd_hda_intel/parameters/power_save",
    "/proc/sys/kernel/nmi_watchdog",
    "/proc/sys/vm/dirty_writeback_centisecs",
    "/sys/devices/system/cpu/intel_pstate/no_turbo",
];

pub fn is_valid_mode(mode: &str) -> bool {
    VALID_MODES.contains(&mode)
}

fn normalize_device_path<'a>(device_type: &str, path: &'a str) -> Cow<'a, str> {
    if device_type == "pci" {
        const PREFIX: &str = "/sys/bus/pci/devices/";
        const SUFFIX: &str = "/power/control";
        if let Some(bdf) = path
            .strip_prefix(PREFIX)
            .and_then(|rest| rest.strip_suffix(SUFFIX))
        {
            if bdf.bytes().any(|b| b.is_ascii_uppercase()) {
                return Cow::Owned(format!("{PREFIX}{}{SUFFIX}", bdf.to_ascii_lowercase()));
            }
        }
    }
    Cow::Borrowed(path)
}

pub fn is_valid_path(device_type: &str, path: &str) -> bool {
    if path.contains("..") {
        return false;
    }
    match device_type {
        "pci" => {
            let Some(rest) = path.strip_prefix("/sys/bus/pci/devices/") else {
                return false;
            };
            let Some(bdf) = rest.strip_suffix("/power/control") else {
                return false;
            };
            let Some((domain, bus_dev_fn)) = bdf.split_once(':') else {
                return false;
            };
            if !(4..=8).contains(&domain.len()) || !domain.bytes().all(|b| b.is_ascii_hexdigit()) {
                return false;
            }
            let b = bus_dev_fn.as_bytes();
            b.len() == 7
                && b[0..2].iter().all(|c| c.is_ascii_hexdigit())
                && b[2] == b':'
                && b[3..5].iter().all(|c| c.is_ascii_hexdigit())
                && b[5] == b'.'
                && (b'0'..=b'7').contains(&b[6])
        }
        "usb" => {
            let Some(id) = path
                .strip_prefix("/sys/bus/usb/devices/")
                .and_then(|rest| rest.strip_suffix("/power/control"))
            else {
                return false;
            };
            !id.is_empty()
                && id != "."
                && !id.contains("..")
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
        }
        "wifi" => {
            !path.is_empty()
                && path.len() <= 32
                && path
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
                && path
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
        }
        "service" => path == "nvidia-powerd" || path == "nvidia-powerd.service",
        "sys" => WHITELISTED_SYS_PATHS.contains(&path),
        _ => false,
    }
}

pub fn is_valid_value(device_type: &str, path: &str, value: &str) -> bool {
    match device_type {
        "pci" | "usb" => value == "on" || value == "auto",
        "wifi" => value == "on" || value == "off",
        "service" => value == "active" || value == "inactive",
        "sys" => {
            if value.is_empty() || value.len() > 6 || !value.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
            let Ok(number) = value.parse::<u32>() else {
                return false;
            };
            match path {
                "/sys/module/snd_hda_intel/parameters/power_save" => number <= 3600,
                "/proc/sys/vm/dirty_writeback_centisecs" => number <= 60000,
                "/proc/sys/kernel/nmi_watchdog"
                | "/sys/devices/system/cpu/intel_pstate/no_turbo" => number <= 1,
                _ => false,
            }
        }
        _ => false,
    }
}

pub fn validate_settings_json(settings: &Value) -> Result<(), String> {
    let obj = settings.as_object().ok_or("Settings must be an object")?;
    if let Some(enabled) = obj.get("enabled") {
        if !enabled.is_boolean() {
            return Err("Invalid enabled flag".to_string());
        }
    }
    if let Some(keep) = obj.get("keepNvidiaAwake") {
        if !keep.is_boolean() {
            return Err("Invalid NVIDIA policy".to_string());
        }
    }
    if let Some(cpu_val) = obj.get("cpu") {
        let cpu_obj = cpu_val.as_object().ok_or("Invalid CPU policy")?;
        for (mode, policy_val) in cpu_obj {
            if !is_valid_mode(mode) {
                return Err("Invalid CPU mode".to_string());
            }
            let policy = policy_val.as_object().ok_or("Invalid CPU mode")?;
            for (field, val) in policy {
                match field.as_str() {
                    "governor" => {
                        let s = val.as_str().ok_or("Invalid CPU field: governor")?;
                        if !VALID_GOVERNORS.contains(&s) {
                            return Err(format!("Invalid governor: {s}"));
                        }
                    }
                    "epp" => {
                        let s = val.as_str().ok_or("Invalid CPU field: epp")?;
                        if !VALID_EPP.contains(&s) {
                            return Err(format!("Invalid epp: {s}"));
                        }
                    }
                    "aspm" => {
                        let s = val.as_str().ok_or("Invalid CPU field: aspm")?;
                        if !VALID_ASPM.contains(&s) {
                            return Err(format!("Invalid aspm: {s}"));
                        }
                    }
                    "noTurbo" => {
                        if !val.is_boolean() {
                            return Err("Invalid CPU field: noTurbo".to_string());
                        }
                    }
                    other => return Err(format!("Invalid CPU field: {other}")),
                }
            }
        }
    }
    if let Some(lid_val) = obj.get("lid") {
        let lid_obj = lid_val.as_object().ok_or("Invalid lid policy")?;
        const VALID_LID_ACTIONS: &[&str] = &[
            "screen_off",
            "ignore",
            "suspend",
            "hibernate",
            "poweroff",
            "lock",
        ];
        for (k, v) in lid_obj {
            match k.as_str() {
                "ac" | "type_c" | "bat" => {
                    let act = v
                        .as_str()
                        .ok_or_else(|| format!("Invalid lid action type for {k}"))?;
                    if !VALID_LID_ACTIONS.contains(&act) {
                        return Err(format!("Invalid lid action for {k}: {act}"));
                    }
                }
                "wakeOnlyLidAndKeyboard"
                | "turnOffKeyboardBacklightOnLidClose"
                | "turnOffWaterCoolerLedOnLidClose" => {
                    if !v.is_boolean() {
                        return Err(format!("Invalid {k} flag"));
                    }
                }
                other => return Err(format!("Invalid lid policy field: {other}")),
            }
        }
    }
    if let Some(devices_val) = obj.get("devices") {
        let devices = devices_val.as_array().ok_or("Invalid device list")?;
        if devices.len() > 2048 {
            return Err("Invalid device list".to_string());
        }
        const MODE_VAL_KEYS: [&str; 3] = ["ac_val", "type_c_val", "bat_val"];
        let mut paths: BTreeSet<Cow<'_, str>> = BTreeSet::new();
        for dev in devices {
            let dev_obj = dev.as_object().ok_or("Invalid device entry")?;
            let dev_type = dev_obj
                .get("type")
                .and_then(|v| v.as_str())
                .ok_or("Missing device type")?;
            let path = dev_obj
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or("Missing device path")?;
            let dedup_key = if dev_type == "service"
                && (path == "nvidia-powerd" || path == "nvidia-powerd.service")
            {
                Cow::Borrowed("nvidia-powerd.service")
            } else {
                normalize_device_path(dev_type, path)
            };
            if !is_valid_path(dev_type, path) || !paths.insert(dedup_key) {
                return Err(format!("Invalid or duplicate device: {path}"));
            }
            let name = dev_obj
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("Invalid device name")?;
            if name.len() > 512 {
                return Err("Invalid device name".to_string());
            }
            for key in MODE_VAL_KEYS {
                let val = dev_obj
                    .get(key)
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("Missing {key}"))?;
                if !is_valid_value(dev_type, path, val) {
                    return Err(format!("Invalid value for {path}"));
                }
            }
        }
    }
    Ok(())
}
