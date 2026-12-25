// SPDX-License-Identifier: GPL-3.0-or-later
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// Allowed operational power modes for device policies.
pub const VALID_MODES: &[&str] = &["ac", "type_c", "bat"];

/// Maximum number of entries allowed in `PowerDeviceSettings.devices` across `scan()`,
/// `validate_settings_json()`, and `apply()`.
pub const MAX_POWER_DEVICES: usize = 64;

/// Allowed CPU governors.
pub const VALID_GOVERNORS: &[&str] = &[
    "",
    "performance",
    "powersave",
    "ondemand",
    "conservative",
    "schedutil",
    "userspace",
];

/// Allowed Energy Performance Preferences.
pub const VALID_EPP: &[&str] = &[
    "",
    "default",
    "performance",
    "balance_performance",
    "balance_power",
    "power",
];

/// Allowed PCIe ASPM policies.
pub const VALID_ASPM: &[&str] = &["", "default", "performance", "powersave", "powersupersave"];

/// Whitelisted system tunables.
pub const WHITELISTED_SYS_PATHS: &[&str] = &[
    "/sys/module/snd_hda_intel/parameters/power_save",
    "/proc/sys/kernel/nmi_watchdog",
    "/proc/sys/vm/dirty_writeback_centisecs",
    "/sys/devices/system/cpu/intel_pstate/no_turbo",
];

/// A single controllable device entry across AC, Type-C, and Battery modes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceEntry {
    #[serde(rename = "type")]
    pub device_type: String,
    pub path: String,
    pub name: String,
    pub ac_val: String,
    pub type_c_val: String,
    pub bat_val: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pci_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_id: Option<String>,
}

/// Mode-specific CPU and ASPM tunables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CpuModeSettings {
    #[serde(default)]
    pub governor: String,
    #[serde(default)]
    pub epp: String,
    #[serde(default)]
    pub aspm: String,
    #[serde(rename = "noTurbo", default, skip_serializing_if = "Option::is_none")]
    pub no_turbo: Option<bool>,
}

/// Full configuration for power devices and tunables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PowerDeviceSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(rename = "keepNvidiaAwake", default)]
    pub keep_nvidia_awake: bool,
    #[serde(default)]
    pub cpu: HashMap<String, CpuModeSettings>,
    #[serde(default)]
    pub devices: Vec<DeviceEntry>,
}

/// Validates whether the given mode is a recognized power mode.
pub fn is_valid_mode(mode: &str) -> bool {
    VALID_MODES.contains(&mode)
}

pub fn is_valid_governor(gov: &str) -> bool {
    VALID_GOVERNORS.contains(&gov)
}

pub fn is_valid_epp(epp: &str) -> bool {
    VALID_EPP.contains(&epp)
}

pub fn is_valid_aspm(aspm: &str) -> bool {
    VALID_ASPM.contains(&aspm)
}

/// Validates a PCI `vendor:device` identifier (`0xHHHH:0xHHHH`).
pub fn is_valid_pci_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 13
        && b[0] == b'0'
        && (b[1] == b'x' || b[1] == b'X')
        && b[2..6].iter().all(|c| c.is_ascii_hexdigit())
        && b[6] == b':'
        && b[7] == b'0'
        && (b[8] == b'x' || b[8] == b'X')
        && b[9..13].iter().all(|c| c.is_ascii_hexdigit())
}

/// Validates a USB `idVendor:idProduct` or `idVendor:idProduct:serial` identifier.
pub fn is_valid_usb_id(id: &str) -> bool {
    let b = id.as_bytes();
    if b.len() < 9
        || !b[0..4].iter().all(|c| c.is_ascii_hexdigit())
        || b[4] != b':'
        || !b[5..9].iter().all(|c| c.is_ascii_hexdigit())
    {
        return false;
    }
    if b.len() == 9 {
        return true;
    }
    b[9] == b':'
        && b.len() > 10
        && b.len() <= 138
        && b[10..]
            .iter()
            .all(|c| c.is_ascii_graphic() && !matches!(c, b'/' | b'\\' | b':'))
}

/// Normalizes a device path to its canonical form.
///
/// For `"pci"` paths matching `/sys/bus/pci/devices/<bdf>/power/control`, lowercases the
/// hexadecimal BDF segment so deduplication and sysfs lookups are case-insensitive. All other
/// device types are returned unchanged.
pub fn normalize_device_path<'a>(device_type: &str, path: &'a str) -> Cow<'a, str> {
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

/// Validates whether a device path is sanctioned.
pub fn is_valid_path(device_type: &str, path: &str) -> bool {
    if path.contains("..") {
        return false;
    }

    match device_type {
        "pci" => {
            // Must match /sys/bus/pci/devices/[0-9a-fA-F]{4,8}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-7]/power/control
            // (4 hex digits for standard PCI domains, 5..=8 hex digits for Intel VMD domains like 10000:e0:06.0)
            let prefix = "/sys/bus/pci/devices/";
            let suffix = "/power/control";
            let Some(rest) = path.strip_prefix(prefix) else {
                return false;
            };
            let Some(bdf) = rest.strip_suffix(suffix) else {
                return false;
            };
            let Some((domain, bus_dev_fn)) = bdf.split_once(':') else {
                return false;
            };
            if !(4..=8).contains(&domain.len()) || !domain.bytes().all(|b| b.is_ascii_hexdigit()) {
                return false;
            }
            let bytes = bus_dev_fn.as_bytes();
            bytes.len() == 7
                && bytes[0..2].iter().all(|b| b.is_ascii_hexdigit())
                && bytes[2] == b':'
                && bytes[3..5].iter().all(|b| b.is_ascii_hexdigit())
                && bytes[5] == b'.'
                && (b'0'..=b'7').contains(&bytes[6])
        }
        "usb" => {
            // Must match /sys/bus/usb/devices/[A-Za-z0-9_.:-]+/power/control
            let prefix = "/sys/bus/usb/devices/";
            let suffix = "/power/control";
            let Some(rest) = path.strip_prefix(prefix) else {
                return false;
            };
            let Some(id) = rest.strip_suffix(suffix) else {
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
            // Interface name: 1..=32 chars in [A-Za-z0-9_.:-], must start with ASCII alphanumeric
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

/// Validates whether a target value for a device path is within admissible limits.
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
                | "/sys/devices/system/cpu/intel_pstate/no_turbo" => matches!(value, "0" | "1"),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Validates a raw JSON settings object.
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
                            return Err(format!("Invalid governor: {}", s));
                        }
                    }
                    "epp" => {
                        let s = val.as_str().ok_or("Invalid CPU field: epp")?;
                        if !VALID_EPP.contains(&s) {
                            return Err(format!("Invalid epp: {}", s));
                        }
                    }
                    "aspm" => {
                        let s = val.as_str().ok_or("Invalid CPU field: aspm")?;
                        if !VALID_ASPM.contains(&s) {
                            return Err(format!("Invalid aspm: {}", s));
                        }
                    }
                    "noTurbo" => {
                        if !val.is_boolean() {
                            return Err("Invalid CPU field: noTurbo".to_string());
                        }
                    }
                    other => return Err(format!("Invalid CPU field: {}", other)),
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
                "wakeOnlyLidAndKeyboard" => {
                    if !v.is_boolean() {
                        return Err("Invalid wakeOnlyLidAndKeyboard flag".to_string());
                    }
                }
                "turnOffKeyboardBacklightOnLidClose" => {
                    if !v.is_boolean() {
                        return Err("Invalid turnOffKeyboardBacklightOnLidClose flag".to_string());
                    }
                }
                "turnOffWaterCoolerLedOnLidClose" => {
                    if !v.is_boolean() {
                        return Err("Invalid turnOffWaterCoolerLedOnLidClose flag".to_string());
                    }
                }
                other => return Err(format!("Invalid lid policy field: {other}")),
            }
        }
    }

    if let Some(devices_val) = obj.get("devices") {
        let devices = devices_val.as_array().ok_or("Invalid device list")?;
        if devices.len() > MAX_POWER_DEVICES {
            return Err("Invalid device list".to_string());
        }

        const MODE_VAL_KEYS: [&str; 3] = ["ac_val", "type_c_val", "bat_val"];
        let mut paths: HashSet<Cow<'_, str>> = HashSet::with_capacity(devices.len());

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
                return Err(format!("Invalid or duplicate device: {}", path));
            }

            let name = dev_obj
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("Invalid device name")?;
            if name.len() > 512 {
                return Err("Invalid device name".to_string());
            }

            if dev_type == "pci" {
                let pci_id = dev_obj
                    .get("pci_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("Missing or null pci_id for {}", path))?;
                if !is_valid_pci_id(pci_id) {
                    return Err(format!("Invalid pci_id for {}", path));
                }
            } else if let Some(pci_id_val) = dev_obj.get("pci_id") {
                if !pci_id_val.is_null() {
                    return Err(format!("pci_id is only allowed for pci devices: {}", path));
                }
            }

            if dev_type == "usb" {
                let usb_id = dev_obj
                    .get("usb_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("Missing or null usb_id for {}", path))?;
                if !is_valid_usb_id(usb_id) {
                    return Err(format!("Invalid usb_id for {}", path));
                }
            } else if let Some(usb_id_val) = dev_obj.get("usb_id") {
                if !usb_id_val.is_null() {
                    return Err(format!("usb_id is only allowed for usb devices: {}", path));
                }
            }

            for key in MODE_VAL_KEYS {
                let val = dev_obj
                    .get(key)
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("Missing {}", key))?;
                if !is_valid_value(dev_type, path, val) {
                    return Err(format!("Invalid value for {}", path));
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_device_path_lowercases_pci_bdf_only() {
        assert_eq!(
            normalize_device_path("pci", "/sys/bus/pci/devices/0000:0A:1F.0/power/control"),
            "/sys/bus/pci/devices/0000:0a:1f.0/power/control"
        );
        assert_eq!(
            normalize_device_path("pci", "/sys/bus/pci/devices/10000:E0:06.0/power/control"),
            "/sys/bus/pci/devices/10000:e0:06.0/power/control"
        );
        assert_eq!(
            normalize_device_path("usb", "/sys/bus/usb/devices/1-2.A/power/control"),
            "/sys/bus/usb/devices/1-2.A/power/control"
        );
        assert_eq!(normalize_device_path("wifi", "Wlan0"), "Wlan0");
    }

    #[test]
    fn validate_settings_json_rejects_case_variant_pci_duplicates() {
        let settings = json!({
            "enabled": true,
            "devices": [
                {
                    "type": "pci",
                    "pci_id": "0x10de:0x2860",
                    "path": "/sys/bus/pci/devices/0000:0A:00.0/power/control",
                    "name": "GPU upper",
                    "ac_val": "on",
                    "type_c_val": "auto",
                    "bat_val": "auto"
                },
                {
                    "type": "pci",
                    "pci_id": "0x10de:0x2860",
                    "path": "/sys/bus/pci/devices/0000:0a:00.0/power/control",
                    "name": "GPU lower",
                    "ac_val": "on",
                    "type_c_val": "auto",
                    "bat_val": "auto"
                }
            ]
        });
        let err = validate_settings_json(&settings)
            .expect_err("case-variant PCI BDF duplicates must be rejected");
        assert!(err.contains("duplicate"), "unexpected error: {err}");
    }

    #[test]
    fn is_valid_value_rejects_leading_zero_binary_sys_tunables() {
        for path in [
            "/proc/sys/kernel/nmi_watchdog",
            "/sys/devices/system/cpu/intel_pstate/no_turbo",
        ] {
            assert!(is_valid_value("sys", path, "0"));
            assert!(is_valid_value("sys", path, "1"));
            assert!(!is_valid_value("sys", path, "00"));
            assert!(!is_valid_value("sys", path, "01"));
            assert!(!is_valid_value("sys", path, "001"));
            assert!(!is_valid_value("sys", path, "2"));
        }
    }
}
