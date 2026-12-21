// SPDX-License-Identifier: GPL-3.0-or-later
//! Live PCI/USB identity resolution, USB port-change migration, and idempotent service policy
//! application for [`PowerDeviceController`].

use super::controller::PowerDeviceController;
use super::pci_guard::{collect_explicit_pci_paths, collect_live_pci_by_id, read_pci_id};
use super::whitelist::{is_valid_path, is_valid_usb_id};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// Reads live `idVendor:idProduct` (plus optional `:serial`) for a USB device directory.
pub(super) fn read_usb_id(ctrl: &PowerDeviceController, dev_prefix: &str) -> Option<String> {
    let vid = ctrl
        .read_file(&format!("{dev_prefix}/idVendor"))
        .trim()
        .to_ascii_lowercase();
    let pid = ctrl
        .read_file(&format!("{dev_prefix}/idProduct"))
        .trim()
        .to_ascii_lowercase();
    if vid.len() != 4 || pid.len() != 4 {
        return None;
    }
    let serial = ctrl.read_file(&format!("{dev_prefix}/serial"));
    let serial = serial.trim();
    let combined = if !serial.is_empty()
        && serial.len() <= 128
        && serial
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'/' | b'\\' | b':'))
    {
        format!("{vid}:{pid}:{serial}")
    } else {
        format!("{vid}:{pid}")
    };
    is_valid_usb_id(&combined).then_some(combined)
}

fn usb_id_matches(saved: &str, live: &str) -> bool {
    if saved.eq_ignore_ascii_case(live) {
        return true;
    }
    // If saved entry has no serial (`vid:pid`, 9 chars), accept matching `vid:pid:<serial>`.
    saved.len() == 9
        && live.len() > 10
        && live.as_bytes()[9] == b':'
        && live[..9].eq_ignore_ascii_case(saved)
}

/// Maps live USB identities (`vid:pid:serial` and `vid:pid`) to their `/power/control` paths.
pub(super) fn collect_live_usb_by_id(ctrl: &PowerDeviceController) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for id in ctrl.list_bus_device_names("usb") {
        let dev_prefix = format!("/sys/bus/usb/devices/{id}");
        let ctrl_path = format!("{dev_prefix}/power/control");
        if !is_valid_path("usb", &ctrl_path) || !ctrl.path_exists(&ctrl_path) {
            continue;
        }
        if let Some(usb_id) = read_usb_id(ctrl, &dev_prefix) {
            let key = usb_id.to_ascii_lowercase();
            map.entry(key.clone()).or_default().push(ctrl_path.clone());
            if key.len() > 9 {
                map.entry(key[..9].to_string()).or_default().push(ctrl_path);
            }
        }
    }
    map
}

/// Collects all explicit `"usb"` paths in `config["devices"]`.
pub(super) fn collect_explicit_usb_paths(config: &Value) -> HashSet<String> {
    config
        .get("devices")
        .and_then(|d| d.as_array())
        .into_iter()
        .flatten()
        .filter(|d| d.get("type").and_then(|t| t.as_str()) == Some("usb"))
        .filter_map(|d| d.get("path").and_then(|p| p.as_str()))
        .map(str::to_string)
        .collect()
}

/// Stamps `usb_id` onto existing saved `"usb"` entries and auto-migrates stale USB port paths
/// when a unique live device matches `usb_id`.
pub(super) fn migrate_and_stamp_saved_usb_devices(
    ctrl: &PowerDeviceController,
    devices: &mut [Value],
    existing: &mut HashSet<String>,
) {
    let live_by_usb_id = collect_live_usb_by_id(ctrl);

    for dev in devices.iter_mut() {
        if dev.get("type").and_then(|t| t.as_str()) != Some("usb") {
            continue;
        }
        let Some(raw_path) = dev.get("path").and_then(|p| p.as_str()).map(str::to_string) else {
            continue;
        };
        let Some(dev_prefix) = raw_path.strip_suffix("/power/control") else {
            continue;
        };

        if let Some(saved_id) = dev
            .get("usb_id")
            .and_then(|v| v.as_str())
            .map(str::to_ascii_lowercase)
        {
            let live_here = read_usb_id(ctrl, dev_prefix);
            if ctrl.path_exists(&raw_path)
                && live_here
                    .as_deref()
                    .is_some_and(|live| usb_id_matches(&saved_id, live))
            {
                continue;
            }
            if let Some(candidates) = live_by_usb_id.get(&saved_id) {
                if candidates.len() == 1 {
                    let new_path = &candidates[0];
                    if !existing.contains(new_path) {
                        existing.remove(&raw_path);
                        existing.insert(new_path.clone());
                        dev["path"] = json!(new_path);
                    }
                }
            }
        } else if ctrl.path_exists(&raw_path) {
            if let Some(live_id) = read_usb_id(ctrl, dev_prefix) {
                dev["usb_id"] = json!(live_id);
            }
        }
    }
}

/// Resolves the live PCI `power/control` path during `apply()`.
///
/// If `dev` carries `pci_id` and the saved BDF is missing or occupied by another device,
/// live-migrates to the unique live BDF matching `pci_id` (unless already owned by another
/// explicit PCI entry), returning `Ok((effective_path, Some(old_path)))`. Otherwise fails closed
/// with `Err("pci_id_mismatch")`.
pub(super) fn resolve_live_pci_path(
    ctrl: &PowerDeviceController,
    dev: &Value,
    normalized_path: &str,
    live_pci_by_id: &HashMap<String, Vec<(String, String)>>,
    explicit_pci_paths: &HashSet<String>,
) -> Result<(String, Option<String>), &'static str> {
    let Some(expected) = dev.get("pci_id").and_then(|v| v.as_str()) else {
        return Ok((normalized_path.to_string(), None));
    };
    let Some(dev_prefix) = normalized_path.strip_suffix("/power/control") else {
        return Err("pci_id_mismatch");
    };
    if ctrl.path_exists(normalized_path)
        && read_pci_id(ctrl, dev_prefix).is_some_and(|live| live.eq_ignore_ascii_case(expected))
    {
        return Ok((normalized_path.to_string(), None));
    }
    let key = expected.to_ascii_lowercase();
    if let Some(candidates) = live_pci_by_id.get(&key) {
        if candidates.len() == 1 {
            let new_path = &candidates[0].0;
            if !explicit_pci_paths.contains(new_path) {
                return Ok((new_path.clone(), Some(normalized_path.to_string())));
            }
        }
    }
    Err("pci_id_mismatch")
}

/// Resolves the live USB `power/control` path during `apply()`, live-migrating on unique `usb_id`
/// port changes and failing closed with `Err("usb_id_mismatch")` if another device took the port.
pub(super) fn resolve_live_usb_path(
    ctrl: &PowerDeviceController,
    dev: &Value,
    path: &str,
    live_usb_by_id: &HashMap<String, Vec<String>>,
    explicit_usb_paths: &HashSet<String>,
) -> Result<(String, Option<String>), &'static str> {
    let Some(expected) = dev.get("usb_id").and_then(|v| v.as_str()) else {
        return Ok((path.to_string(), None));
    };
    let Some(dev_prefix) = path.strip_suffix("/power/control") else {
        return Err("usb_id_mismatch");
    };
    if ctrl.path_exists(path)
        && read_usb_id(ctrl, dev_prefix).is_some_and(|live| usb_id_matches(expected, &live))
    {
        return Ok((path.to_string(), None));
    }
    let key = expected.to_ascii_lowercase();
    if let Some(candidates) = live_usb_by_id.get(&key) {
        if candidates.len() == 1 {
            let new_path = &candidates[0];
            if !explicit_usb_paths.contains(new_path) {
                return Ok((new_path.clone(), Some(path.to_string())));
            }
        }
    }
    Err("usb_id_mismatch")
}

/// Applies `nvidia-powerd.service` policy idempotently: checks `systemctl is-active --quiet`
/// first and skips `start`/`stop` when the unit is already in the desired state.
pub(super) fn apply_service_policy(
    ctrl: &PowerDeviceController,
    value: &str,
    subprocess_calls: &mut usize,
    max_calls: usize,
) -> bool {
    if *subprocess_calls >= max_calls {
        return false;
    }
    *subprocess_calls += 1;
    let is_active = ctrl.run_command(
        "systemctl",
        &["is-active", "--quiet", "nvidia-powerd.service"],
    );
    let want_active = value == "active";
    if is_active == want_active {
        return true;
    }
    if *subprocess_calls >= max_calls {
        return false;
    }
    *subprocess_calls += 1;
    let action = if want_active { "start" } else { "stop" };
    ctrl.run_command("systemctl", &[action, "nvidia-powerd.service"])
}

/// Snapshot of live PCI/USB identities and explicit config paths for `apply()`.
pub(super) struct LiveDeviceIndex {
    live_pci: HashMap<String, Vec<(String, String)>>,
    live_usb: HashMap<String, Vec<String>>,
    explicit_pci: HashSet<String>,
    explicit_usb: HashSet<String>,
}

impl LiveDeviceIndex {
    pub(super) fn new(ctrl: &PowerDeviceController, config: &Value) -> Self {
        Self {
            live_pci: collect_live_pci_by_id(ctrl),
            live_usb: collect_live_usb_by_id(ctrl),
            explicit_pci: collect_explicit_pci_paths(config),
            explicit_usb: collect_explicit_usb_paths(config),
        }
    }

    pub(super) fn explicit_pci_paths(&self) -> &HashSet<String> {
        &self.explicit_pci
    }

    pub(super) fn resolve_target(
        &mut self,
        ctrl: &PowerDeviceController,
        dev_type: &str,
        dev: &Value,
        path_str: &str,
    ) -> Result<(String, Option<String>), &'static str> {
        match dev_type {
            "pci" => {
                let (p, from) =
                    resolve_live_pci_path(ctrl, dev, path_str, &self.live_pci, &self.explicit_pci)?;
                if from.is_some() {
                    self.explicit_pci.insert(p.clone());
                }
                Ok((p, from))
            }
            "usb" => {
                let (p, from) =
                    resolve_live_usb_path(ctrl, dev, path_str, &self.live_usb, &self.explicit_usb)?;
                if from.is_some() {
                    self.explicit_usb.insert(p.clone());
                }
                Ok((p, from))
            }
            _ => Ok((path_str.to_string(), None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::controller::ProcessRunner;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    fn make_env(tmp: &Path, runner: ProcessRunner) -> (PathBuf, PowerDeviceController) {
        let (sys, proc, bins) = (tmp.join("sys"), tmp.join("proc"), tmp.join("bin"));
        fs::create_dir_all(&proc).unwrap();
        fs::create_dir_all(&bins).unwrap();
        (
            sys.clone(),
            PowerDeviceController::new(&sys, &proc, runner, &bins),
        )
    }

    #[cfg(unix)]
    fn make_usb(sys: &Path, port: &str, vid: &str, pid: &str, serial: Option<&str>, ctrl: &str) {
        let dir = sys.join(format!("bus/usb/devices/{port}"));
        fs::create_dir_all(dir.join("power")).unwrap();
        fs::write(dir.join("idVendor"), format!("{vid}\n")).unwrap();
        fs::write(dir.join("idProduct"), format!("{pid}\n")).unwrap();
        if let Some(s) = serial {
            fs::write(dir.join("serial"), format!("{s}\n")).unwrap();
        }
        fs::write(dir.join("power/control"), format!("{ctrl}\n")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn live_pci_migration_in_apply_without_rescan() {
        let tmp = tempfile::tempdir().unwrap();
        let (sys, ctrl) = make_env(tmp.path(), Arc::new(|_, _| true));
        let dir = sys.join("bus/pci/devices/0000:05:00.0");
        fs::create_dir_all(dir.join("power")).unwrap();
        fs::write(dir.join("vendor"), "0x8086\n").unwrap();
        fs::write(dir.join("device"), "0x272b\n").unwrap();
        fs::write(dir.join("power/control"), "auto\n").unwrap();

        ctrl.set_settings(json!({"enabled": true, "devices": [{
            "type": "pci",
            "path": "/sys/bus/pci/devices/0000:04:00.0/power/control",
            "name": "Intel Wi-Fi 7 BE200",
            "pci_id": "0x8086:0x272b",
            "ac_val": "on", "type_c_val": "auto", "bat_val": "auto"
        }]}))
        .unwrap();

        ctrl.apply("ac");
        let st = ctrl.status();
        assert_eq!(st["devices"][0]["ok"], true);
        assert_eq!(
            st["devices"][0]["path"],
            "/sys/bus/pci/devices/0000:05:00.0/power/control"
        );
        assert_eq!(
            st["devices"][0]["migratedFrom"],
            "/sys/bus/pci/devices/0000:04:00.0/power/control"
        );
        assert_eq!(
            fs::read_to_string(dir.join("power/control"))
                .unwrap()
                .trim(),
            "on"
        );
    }

    #[cfg(unix)]
    #[test]
    fn usb_live_migration_and_mismatch_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let (sys, ctrl) = make_env(tmp.path(), Arc::new(|_, _| true));
        // Compx receiver moved from port 1-2 to port 3-4, while another USB device sits at 1-2
        make_usb(&sys, "1-2", "1234", "5678", Some("OTHER"), "auto");
        make_usb(&sys, "3-4", "25a7", "fa61", Some("COMPX1"), "auto");

        ctrl.set_settings(json!({"enabled": true, "devices": [{
            "type": "usb",
            "path": "/sys/bus/usb/devices/1-2/power/control",
            "name": "Compx 2.4G Wireless Receiver",
            "usb_id": "25a7:fa61:COMPX1",
            "ac_val": "on", "type_c_val": "on", "bat_val": "on"
        }]}))
        .unwrap();

        ctrl.apply("ac");
        let st = ctrl.status();
        assert_eq!(st["devices"][0]["ok"], true);
        assert_eq!(
            st["devices"][0]["path"],
            "/sys/bus/usb/devices/3-4/power/control"
        );
        assert_eq!(
            fs::read_to_string(sys.join("bus/usb/devices/3-4/power/control"))
                .unwrap()
                .trim(),
            "on"
        );
        assert_eq!(
            fs::read_to_string(sys.join("bus/usb/devices/1-2/power/control"))
                .unwrap()
                .trim(),
            "auto",
            "different USB device at old port must remain untouched"
        );
    }

    #[test]
    fn service_policy_skips_redundant_start_stop() {
        let tmp = tempfile::tempdir().unwrap();
        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let c = Arc::clone(&calls);
        let runner: ProcessRunner = Arc::new(move |prog, args| {
            c.lock().unwrap().push(format!("{prog} {}", args.join(" ")));
            // Report nvidia-powerd.service as already active
            args.first().copied() == Some("is-active")
        });
        let (_sys, ctrl) = make_env(tmp.path(), runner);
        ctrl.set_settings(json!({"enabled": true, "devices": [{
            "type": "service", "path": "nvidia-powerd", "name": "NVIDIA Dynamic Boost",
            "ac_val": "active", "type_c_val": "inactive", "bat_val": "inactive"
        }]}))
        .unwrap();

        ctrl.apply("ac");
        assert_eq!(ctrl.status()["devices"][0]["ok"], true);
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["systemctl is-active --quiet nvidia-powerd.service"]
        );
    }
}
