// SPDX-License-Identifier: GPL-3.0-or-later
//! PCI vendor:device identity guard, bus-renumbering migration, and Wi-Fi backing PCI PM
//! coordination for [`PowerDeviceController`].

use super::controller::PowerDeviceController;
use super::whitelist::{is_valid_path, is_valid_pci_id, normalize_device_path};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Reads live `vendor:device` (`0xHHHH:0xHHHH`, lowercased) from a PCI device directory.
pub(super) fn read_pci_id(ctrl: &PowerDeviceController, dev_prefix: &str) -> Option<String> {
    let vendor = ctrl
        .read_file(&format!("{dev_prefix}/vendor"))
        .trim()
        .to_ascii_lowercase();
    let device = ctrl
        .read_file(&format!("{dev_prefix}/device"))
        .trim()
        .to_ascii_lowercase();
    let combined = format!("{vendor}:{device}");
    is_valid_pci_id(&combined).then_some(combined)
}

/// Returns `true` if `dev` carries a `pci_id` that matches the live PCI device currently at
/// `normalized_path`. Missing or non-string `pci_id` fails closed.
pub(super) fn pci_id_matches_live(
    ctrl: &PowerDeviceController,
    dev: &Value,
    normalized_path: &str,
) -> bool {
    let Some(expected) = dev.get("pci_id").and_then(|v| v.as_str()) else {
        return false;
    };
    let Some(dev_prefix) = normalized_path.strip_suffix("/power/control") else {
        return false;
    };
    read_pci_id(ctrl, dev_prefix).is_some_and(|live| live.eq_ignore_ascii_case(expected))
}

/// Collects normalized paths of all explicit `"pci"` device entries in `config`.
pub(super) fn collect_explicit_pci_paths(config: &Value) -> HashSet<String> {
    config
        .get("devices")
        .and_then(|d| d.as_array())
        .into_iter()
        .flatten()
        .filter(|d| d.get("type").and_then(|t| t.as_str()) == Some("pci"))
        .filter_map(|d| d.get("path").and_then(|p| p.as_str()))
        .map(|p| normalize_device_path("pci", p).into_owned())
        .collect()
}

/// Safely resolves the backing PCI `power/control` virtual sysfs path for a Wi-Fi interface,
/// strictly contained within `ctrl.sys_path()`. Never touches `d3cold_allowed`.
pub(super) fn resolve_wifi_pci_control_path(
    ctrl: &PowerDeviceController,
    iface: &str,
) -> Option<String> {
    if !is_valid_path("wifi", iface) {
        return None;
    }
    let sys_canon = std::fs::canonicalize(ctrl.sys_path()).ok()?;
    let dev_link = ctrl.mapped_path(&format!("/sys/class/net/{iface}/device"));
    let dev_canon = std::fs::canonicalize(&dev_link).ok()?;
    if !dev_canon.starts_with(&sys_canon) {
        return None;
    }

    if let Some(bdf) = dev_canon.file_name().and_then(|n| n.to_str()) {
        let candidate = format!("/sys/bus/pci/devices/{bdf}/power/control");
        if is_valid_path("pci", &candidate) {
            let normalized = normalize_device_path("pci", &candidate).into_owned();
            if ctrl.path_exists(&normalized) {
                return Some(normalized);
            }
        }
    }

    let direct = format!("/sys/class/net/{iface}/device/power/control");
    #[allow(clippy::disallowed_methods)] // sysfs vendor node presence check via canonical path
    if ctrl.path_exists(&direct) && dev_canon.join("vendor").is_file() {
        return Some(direct);
    }
    None
}

/// Coordinates runtime PM on the Wi-Fi interface's backing PCI device (`"on"` when `power_save=off`,
/// `"auto"` when `power_save=on`) unless overridden by an explicit `"pci"` entry.
pub(super) fn coordinate_wifi_pci_pm(
    ctrl: &PowerDeviceController,
    iface: &str,
    wifi_value: &str,
    explicit_pci_paths: &HashSet<String>,
) -> Option<(String, &'static str, bool)> {
    let pci_ctrl = resolve_wifi_pci_control_path(ctrl, iface)?;
    if explicit_pci_paths.contains(&pci_ctrl) {
        return None;
    }
    let pci_val = if wifi_value == "off" { "on" } else { "auto" };
    let ok = ctrl.write_file(&pci_ctrl, pci_val);
    Some((pci_ctrl, pci_val, ok))
}

/// Stamps `pci_id` onto existing saved `"pci"` entries and auto-migrates any stale BDF whose
/// `pci_id` maps uniquely to a single live PCI device on the bus.
pub(super) fn migrate_and_stamp_saved_pci_devices(
    ctrl: &PowerDeviceController,
    devices: &mut [Value],
    existing: &mut HashSet<String>,
) {
    let live_by_pci_id = collect_live_pci_by_id(ctrl);

    for dev in devices.iter_mut() {
        if dev.get("type").and_then(|t| t.as_str()) != Some("pci") {
            continue;
        }
        let Some(raw_path) = dev.get("path").and_then(|p| p.as_str()).map(str::to_string) else {
            continue;
        };
        let norm_path = normalize_device_path("pci", &raw_path).into_owned();
        let Some(dev_prefix) = norm_path.strip_suffix("/power/control") else {
            continue;
        };

        if let Some(saved_id) = dev
            .get("pci_id")
            .and_then(|v| v.as_str())
            .map(str::to_ascii_lowercase)
        {
            let live_here = read_pci_id(ctrl, dev_prefix);
            if live_here.as_deref() == Some(saved_id.as_str()) && ctrl.path_exists(&norm_path) {
                continue;
            }
            if let Some(candidates) = live_by_pci_id.get(&saved_id) {
                if candidates.len() == 1 {
                    let (new_path, new_bdf) = &candidates[0];
                    if !existing.contains(new_path) {
                        existing.remove(&norm_path);
                        existing.insert(new_path.clone());
                        dev["path"] = json!(new_path);
                        if let Some(old_bdf) =
                            Path::new(dev_prefix).file_name().and_then(|n| n.to_str())
                        {
                            if let Some(name) = dev.get("name").and_then(|n| n.as_str()) {
                                let old_prefix = format!("pci {old_bdf} ");
                                if let Some(rest) = name.strip_prefix(&old_prefix) {
                                    dev["name"] = json!(format!("pci {new_bdf} {rest}"));
                                }
                            }
                        }
                    }
                }
            }
        } else if ctrl.path_exists(&norm_path) {
            if let Some(live_id) = read_pci_id(ctrl, dev_prefix) {
                dev["pci_id"] = json!(live_id);
            }
        }
    }
}

pub(super) fn collect_live_pci_by_id(
    ctrl: &PowerDeviceController,
) -> HashMap<String, Vec<(String, String)>> {
    let mut map: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for bdf in ctrl.list_bus_device_names("pci") {
        let dev_prefix = format!("/sys/bus/pci/devices/{bdf}");
        let ctrl_path = format!("{dev_prefix}/power/control");
        if !is_valid_path("pci", &ctrl_path) || !ctrl.path_exists(&ctrl_path) {
            continue;
        }
        if let Some(pci_id) = read_pci_id(ctrl, &dev_prefix) {
            let norm_path = normalize_device_path("pci", &ctrl_path).into_owned();
            map.entry(pci_id).or_default().push((norm_path, bdf));
        }
    }
    map
}

pub(super) struct NvidiaPciTargets {
    pub gpus: HashMap<String, Option<bool>>,
    pub pm_targets: Vec<(String, bool, bool)>,
}

/// Scans configured PCI entries for NVIDIA dGPUs (skipping any entry whose `pci_id` mismatches
/// live sysfs) and wakes only GPUs explicitly requested to stay `"on"`.
pub(super) fn collect_nvidia_pci_targets(
    ctrl: &PowerDeviceController,
    config: &Value,
    m_key: &str,
    keep_awake: bool,
) -> NvidiaPciTargets {
    let mut gpus: HashMap<String, Option<bool>> = HashMap::new();
    let mut pm_targets: Vec<(String, bool, bool)> = Vec::new();
    let Some(devices) = config.get("devices").and_then(|d| d.as_array()) else {
        return NvidiaPciTargets { gpus, pm_targets };
    };
    for dev in devices {
        if dev.get("type").and_then(|t| t.as_str()) != Some("pci") {
            continue;
        }
        let Some(raw_path) = dev.get("path").and_then(|p| p.as_str()) else {
            continue;
        };
        let path = normalize_device_path("pci", raw_path);
        if !pci_id_matches_live(ctrl, dev, path.as_ref()) {
            continue;
        }
        let Some(parent) = Path::new(path.as_ref()).parent().and_then(|p| p.parent()) else {
            continue;
        };
        let vendor = ctrl.read_file(&parent.join("vendor").to_string_lossy());
        let class = ctrl.read_file(&parent.join("class").to_string_lossy());
        if vendor.trim().eq_ignore_ascii_case("0x10de")
            && class.trim().to_ascii_lowercase().starts_with("0x03")
        {
            let rt_status = ctrl.read_file(&parent.join("power/runtime_status").to_string_lossy());
            let is_active = matches!(rt_status.trim(), "active" | "unsupported");
            let mode_val = dev.get(m_key).and_then(|v| v.as_str()).unwrap_or("auto");
            let should_wake = keep_awake || mode_val == "on";
            let wake_res = should_wake.then(|| ctrl.write_file(path.as_ref(), "on"));
            let is_awake = is_active || wake_res == Some(true);
            if let Some(bdf) = parent.file_name().and_then(|n| n.to_str()) {
                pm_targets.push((bdf.to_string(), should_wake, is_awake));
            }
            gpus.insert(path.into_owned(), wake_res);
        }
    }
    NvidiaPciTargets { gpus, pm_targets }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::devices::controller::ProcessRunner;
    use crate::devices::whitelist::validate_settings_json;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::sync::Arc;
    #[cfg(unix)]
    use std::sync::Mutex;

    #[cfg(unix)]
    fn make_pci_device(sys: &Path, bdf: &str, vendor: &str, device: &str, control: &str) {
        let dir = sys.join(format!("bus/pci/devices/{bdf}"));
        fs::create_dir_all(dir.join("power")).unwrap();
        fs::write(dir.join("vendor"), format!("{vendor}\n")).unwrap();
        fs::write(dir.join("device"), format!("{device}\n")).unwrap();
        fs::write(dir.join("power/control"), format!("{control}\n")).unwrap();
        fs::write(dir.join("d3cold_allowed"), "1\n").unwrap();
    }

    #[cfg(unix)]
    fn make_env(tmp: &Path) -> (std::path::PathBuf, PowerDeviceController) {
        let (sys, proc, bins) = (tmp.join("sys"), tmp.join("proc"), tmp.join("bin"));
        fs::create_dir_all(&proc).unwrap();
        fs::create_dir_all(&bins).unwrap();
        let runner: ProcessRunner = Arc::new(|_, _| true);
        (
            sys.clone(),
            PowerDeviceController::new(&sys, &proc, runner, &bins),
        )
    }

    #[test]
    fn issue100_pci_id_validation_rules() {
        assert!(is_valid_pci_id("0x8086:0x2725") && is_valid_pci_id("0x10DE:0x28A0"));
        assert!(!is_valid_pci_id("8086:2725") && !is_valid_pci_id("0x8086:0x272"));

        let ok = json!({"enabled": true, "devices": [{"type": "pci",
            "path": "/sys/bus/pci/devices/0000:02:00.0/power/control", "name": "Wi-Fi",
            "pci_id": "0x8086:0x2725", "ac_val": "on", "type_c_val": "auto", "bat_val": "auto"}]});
        assert!(validate_settings_json(&ok).is_ok());

        let non_pci = json!({"enabled": true, "devices": [{"type": "wifi", "path": "wlan0",
            "name": "Wi-Fi", "pci_id": "0x8086:0x2725", "ac_val": "off", "type_c_val": "on", "bat_val": "on"}]});
        assert!(validate_settings_json(&non_pci).is_err());

        let malformed = json!({"enabled": true, "devices": [{"type": "pci",
            "path": "/sys/bus/pci/devices/0000:02:00.0/power/control", "name": "Wi-Fi",
            "pci_id": "not-a-pci-id", "ac_val": "on", "type_c_val": "auto", "bat_val": "auto"}]});
        assert!(validate_settings_json(&malformed).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn issue100_scan_stamps_pci_id_and_migrates_unique_renumbered_bdf() {
        let tmp = tempfile::tempdir().unwrap();
        let (sys, ctrl) = make_env(tmp.path());
        make_pci_device(&sys, "0000:05:00.0", "0x8086", "0x2725", "auto");

        ctrl.set_settings(json!({"enabled": true, "devices": [{
            "type": "pci", "path": "/sys/bus/pci/devices/0000:04:00.0/power/control",
            "name": "pci 0000:04:00.0 (0x8086:0x2725)", "pci_id": "0x8086:0x2725",
            "ac_val": "on", "type_c_val": "on", "bat_val": "on"
        }]}))
        .unwrap();

        let scanned = ctrl.scan();
        let devs = scanned["devices"].as_array().unwrap();
        assert_eq!(devs.len(), 1);
        assert_eq!(
            devs[0]["path"],
            "/sys/bus/pci/devices/0000:05:00.0/power/control"
        );
        assert_eq!(devs[0]["pci_id"], "0x8086:0x2725");
        assert_eq!(devs[0]["bat_val"], "on");
    }

    #[cfg(unix)]
    #[test]
    fn issue100_scan_does_not_migrate_ambiguous_duplicate_pci_id() {
        let tmp = tempfile::tempdir().unwrap();
        let (sys, ctrl) = make_env(tmp.path());
        make_pci_device(&sys, "0000:05:00.0", "0x144d", "0xa80a", "auto");
        make_pci_device(&sys, "0000:06:00.0", "0x144d", "0xa80a", "auto");

        ctrl.set_settings(json!({"enabled": true, "devices": [{
            "type": "pci", "path": "/sys/bus/pci/devices/0000:03:00.0/power/control",
            "name": "NVMe", "pci_id": "0x144d:0xa80a",
            "ac_val": "on", "type_c_val": "auto", "bat_val": "auto"
        }]}))
        .unwrap();

        let scanned = ctrl.scan();
        let devs = scanned["devices"].as_array().unwrap();
        assert_eq!(
            devs[0]["path"], "/sys/bus/pci/devices/0000:03:00.0/power/control",
            "ambiguous pci_id with 2 live matches must not be auto-migrated"
        );
    }

    #[cfg(unix)]
    #[test]
    fn issue100_apply_guards_against_pci_id_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path().join("sys");
        let proc = tmp.path().join("proc");
        let bins = tmp.path().join("bin");
        fs::create_dir_all(&proc).unwrap();
        fs::create_dir_all(&bins).unwrap();
        // Different device now occupies 0000:04:00.0
        make_pci_device(&sys, "0000:04:00.0", "0x144d", "0xa80a", "on");

        let runner: ProcessRunner = Arc::new(|_, _| true);
        let ctrl = PowerDeviceController::new(&sys, &proc, runner, &bins);
        ctrl.set_settings(json!({
            "enabled": true,
            "devices": [{
                "type": "pci",
                "path": "/sys/bus/pci/devices/0000:04:00.0/power/control",
                "name": "Old Wi-Fi",
                "pci_id": "0x8086:0x2725",
                "ac_val": "auto",
                "type_c_val": "auto",
                "bat_val": "auto"
            }]
        }))
        .unwrap();

        ctrl.apply("bat");
        let st = ctrl.status();
        let dev = &st["devices"][0];
        assert_eq!(dev["ok"], false);
        assert_eq!(dev["guarded"], true);
        assert_eq!(dev["reason"], "pci_id_mismatch");
        assert_eq!(
            fs::read_to_string(sys.join("bus/pci/devices/0000:04:00.0/power/control"))
                .unwrap()
                .trim(),
            "on",
            "mismatched PCI device must remain untouched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn issue100_wifi_coordinates_backing_pci_pm_and_respects_explicit_override() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path().join("sys");
        let proc = tmp.path().join("proc");
        let bins = tmp.path().join("bin");
        fs::create_dir_all(&proc).unwrap();
        fs::create_dir_all(&bins).unwrap();
        make_pci_device(&sys, "0000:02:00.0", "0x8086", "0x2725", "auto");

        let net_dir = sys.join("class/net/wlan0");
        fs::create_dir_all(net_dir.join("wireless")).unwrap();
        symlink(
            sys.join("bus/pci/devices/0000:02:00.0"),
            net_dir.join("device"),
        )
        .unwrap();

        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_c = Arc::clone(&calls);
        let runner: ProcessRunner = Arc::new(move |prog, args| {
            calls_c
                .lock()
                .unwrap()
                .push(format!("{prog} {}", args.join(" ")));
            true
        });

        let ctrl = PowerDeviceController::new(&sys, &proc, runner, &bins);
        ctrl.set_settings(json!({
            "enabled": true,
            "devices": [{
                "type": "wifi",
                "path": "wlan0",
                "name": "Wi-Fi power save (wlan0)",
                "ac_val": "off",
                "type_c_val": "on",
                "bat_val": "on"
            }]
        }))
        .unwrap();

        // AC -> wifi power_save=off -> backing PCI power/control = "on"
        ctrl.apply("ac");
        assert_eq!(
            fs::read_to_string(sys.join("bus/pci/devices/0000:02:00.0/power/control"))
                .unwrap()
                .trim(),
            "on"
        );
        assert_eq!(
            fs::read_to_string(sys.join("bus/pci/devices/0000:02:00.0/d3cold_allowed"))
                .unwrap()
                .trim(),
            "1",
            "d3cold_allowed must never be modified"
        );

        // BAT -> wifi power_save=on -> backing PCI power/control = "auto"
        ctrl.apply("bat");
        assert_eq!(
            fs::read_to_string(sys.join("bus/pci/devices/0000:02:00.0/power/control"))
                .unwrap()
                .trim(),
            "auto"
        );

        // Explicit PCI entry overrides Wi-Fi coordination (keeps "on" on bat)
        ctrl.set_settings(json!({
            "enabled": true,
            "devices": [
                {
                    "type": "wifi",
                    "path": "wlan0",
                    "name": "Wi-Fi power save (wlan0)",
                    "ac_val": "off",
                    "type_c_val": "on",
                    "bat_val": "on"
                },
                {
                    "type": "pci",
                    "path": "/sys/bus/pci/devices/0000:02:00.0/power/control",
                    "name": "Explicit Wi-Fi PCI",
                    "pci_id": "0x8086:0x2725",
                    "ac_val": "on",
                    "type_c_val": "on",
                    "bat_val": "on"
                }
            ]
        }))
        .unwrap();

        ctrl.apply("bat");
        assert_eq!(
            fs::read_to_string(sys.join("bus/pci/devices/0000:02:00.0/power/control"))
                .unwrap()
                .trim(),
            "on",
            "explicit PCI entry must take precedence over Wi-Fi coordination"
        );
    }
}
