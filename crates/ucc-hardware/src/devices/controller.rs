// SPDX-License-Identifier: GPL-3.0-or-later
use super::whitelist::{is_valid_path, validate_settings_json};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use ucc_core::UccProfile;

pub type ProcessRunner = Arc<dyn Fn(&str, &[&str]) -> bool + Send + Sync>;

fn mode_key(mode: &str) -> Option<&'static str> {
    match mode {
        "ac" => Some("ac_val"),
        "type_c" => Some("type_c_val"),
        "bat" => Some("bat_val"),
        _ => None,
    }
}

fn resolve_trusted_program(program: &str) -> Option<&'static str> {
    static NVIDIA_SMI: OnceLock<Option<&'static str>> = OnceLock::new();
    static SYSTEMCTL: OnceLock<Option<&'static str>> = OnceLock::new();
    static IW: OnceLock<Option<&'static str>> = OnceLock::new();

    match program {
        "nvidia-smi" | "/usr/bin/nvidia-smi" => *NVIDIA_SMI.get_or_init(|| {
            Path::new("/usr/bin/nvidia-smi")
                .exists()
                .then_some("/usr/bin/nvidia-smi")
        }),
        "systemctl" | "/usr/bin/systemctl" | "/bin/systemctl" => *SYSTEMCTL.get_or_init(|| {
            ["/usr/bin/systemctl", "/bin/systemctl"]
                .into_iter()
                .find(|p| Path::new(p).exists())
        }),
        "iw" | "/usr/bin/iw" | "/usr/sbin/iw" | "/sbin/iw" => *IW.get_or_init(|| {
            ["/usr/bin/iw", "/usr/sbin/iw", "/sbin/iw"]
                .into_iter()
                .find(|p| Path::new(p).exists())
        }),
        _ => None,
    }
}

pub fn default_process_runner() -> ProcessRunner {
    Arc::new(|program: &str, args: &[&str]| {
        let Some(resolved) = resolve_trusted_program(program) else {
            return false;
        };
        let mut child = match std::process::Command::new(resolved)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return false,
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut poll_ms = 1u64;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return false;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(poll_ms));
                    poll_ms = match poll_ms {
                        1 => 2,
                        2 => 5,
                        _ => 20,
                    };
                }
                Err(_) => return false,
            }
        }
    })
}

/// Controller managing PCIe ASPM, runtime PM for PCI/USB devices, Wi-Fi power save,
/// system tunables, and NVIDIA dynamic boost without shell interpolation.
pub struct PowerDeviceController {
    sys_path: PathBuf,
    proc_path: PathBuf,
    sys_root: crate::SysfsRoot,
    proc_root: crate::SysfsRoot,
    programs_path: PathBuf,
    runner: RwLock<ProcessRunner>,
    settings: RwLock<Arc<Value>>,
    status: RwLock<Value>,
    revision: AtomicU64,
}

impl Default for PowerDeviceController {
    fn default() -> Self {
        Self::new("/sys", "/proc", default_process_runner(), "/usr/bin")
    }
}

impl PowerDeviceController {
    pub fn new(
        sys: impl Into<PathBuf>,
        proc: impl Into<PathBuf>,
        runner: ProcessRunner,
        programs: impl Into<PathBuf>,
    ) -> Self {
        let sys_path = sys.into();
        let proc_path = proc.into();
        let sys_root = if sys_path == Path::new("/sys") {
            crate::SysfsRoot::production()
        } else {
            crate::SysfsRoot::custom(&sys_path)
        };
        let proc_root = if proc_path == Path::new("/proc") {
            crate::SysfsRoot::production()
        } else {
            crate::SysfsRoot::custom(&proc_path)
        };

        Self {
            sys_path,
            proc_path,
            sys_root,
            proc_root,
            programs_path: programs.into(),
            runner: RwLock::new(runner),
            settings: RwLock::new(Arc::new(json!({
                "enabled": false,
                "keepNvidiaAwake": false,
                "cpu": {},
                "devices": []
            }))),
            status: RwLock::new(json!({
                "mode": "ac",
                "enabled": false,
                "devices": []
            })),
            revision: AtomicU64::new(0),
        }
    }

    pub fn set_runner(&self, runner: ProcessRunner) {
        let mut r = self.runner.write().unwrap_or_else(|e| e.into_inner());
        *r = runner;
    }

    pub fn validate(settings: &Value) -> Result<(), String> {
        validate_settings_json(settings)
    }

    pub fn set_settings(&self, settings: Value) -> Result<(), String> {
        Self::validate(&settings)?;
        {
            let mut s = self.settings.write().unwrap_or_else(|e| e.into_inner());
            *s = Arc::new(settings);
        }
        self.revision.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn settings_snapshot(&self) -> Arc<Value> {
        Arc::clone(&self.settings.read().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn settings(&self) -> Value {
        (*self.settings_snapshot()).clone()
    }

    pub fn status(&self) -> Value {
        self.status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// Map a virtual sysfs or procfs path to the actual directory configured for this controller.
    pub fn mapped_path(&self, path: &str) -> PathBuf {
        if let Some(rest) = path.strip_prefix("/sys/") {
            self.sys_path.join(rest)
        } else if let Some(rest) = path.strip_prefix("/proc/") {
            self.proc_path.join(rest)
        } else {
            PathBuf::from(path)
        }
    }

    fn resolve_root_and_rel(&self, path: &str) -> Option<(&crate::SysfsRoot, PathBuf)> {
        let p = Path::new(path);
        if let Ok(rest) = p.strip_prefix(&self.sys_path) {
            if self.sys_path == Path::new("/sys") {
                return Some((&self.sys_root, self.sys_path.join(rest)));
            }
            return Some((&self.sys_root, rest.to_path_buf()));
        }
        if let Ok(rest) = p.strip_prefix(&self.proc_path) {
            if self.proc_path == Path::new("/proc") {
                return Some((&self.proc_root, self.proc_path.join(rest)));
            }
            return Some((&self.proc_root, rest.to_path_buf()));
        }
        if let Some(rest) = path.strip_prefix("/sys/") {
            if self.sys_path == Path::new("/sys") {
                return Some((&self.sys_root, PathBuf::from(path)));
            }
            return Some((&self.sys_root, PathBuf::from(rest)));
        }
        if let Some(rest) = path.strip_prefix("/proc/") {
            if self.proc_path == Path::new("/proc") {
                return Some((&self.proc_root, PathBuf::from(path)));
            }
            return Some((&self.proc_root, PathBuf::from(rest)));
        }
        None
    }

    pub fn read_file(&self, path: &str) -> String {
        if let Some((root, rel)) = self.resolve_root_and_rel(path) {
            root.read_string(&rel).unwrap_or_default()
        } else {
            String::new()
        }
    }

    pub fn write_file(&self, path: &str, value: &str) -> bool {
        if let Some((root, rel)) = self.resolve_root_and_rel(path) {
            if let Ok(current) = root.read_string(&rel) {
                if current.trim() == value.trim() {
                    return true;
                }
            }
            root.write_string(&rel, value).is_ok()
        } else {
            false
        }
    }

    fn run_command(&self, program: &str, args: &[&str]) -> bool {
        let runner = self
            .runner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        runner(program, args)
    }

    /// Overlay mode-specific CPU governor, EPP, and noTurbo parameters onto a UccProfile.
    pub fn overlay_cpu(&self, profile: &mut UccProfile, mode: &str) {
        let config = self.settings_snapshot();
        if !config
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return;
        }

        if let Some(cpu_mode) = config.get("cpu").and_then(|c| c.get(mode)) {
            if let Some(gov) = cpu_mode.get("governor").and_then(|g| g.as_str()) {
                if !gov.is_empty() {
                    profile.cpu.governor = gov.to_string();
                }
            }
            if let Some(epp) = cpu_mode.get("epp").and_then(|e| e.as_str()) {
                if !epp.is_empty() {
                    profile.cpu.energy_performance_preference = epp.to_string();
                }
            }
            if let Some(no_turbo) = cpu_mode.get("noTurbo").and_then(|n| n.as_bool()) {
                profile.cpu.no_turbo = no_turbo;
            }
        }

        if let Some(key) = mode_key(mode) {
            if let Some(devices) = config.get("devices").and_then(|d| d.as_array()) {
                for dev in devices {
                    if dev.get("path").and_then(|p| p.as_str())
                        == Some("/sys/devices/system/cpu/intel_pstate/no_turbo")
                    {
                        if let Some(val) = dev.get(key).and_then(|v| v.as_str()) {
                            profile.cpu.no_turbo = val == "1";
                        }
                        break;
                    }
                }
            }
        }
    }

    /// Apply device, ASPM, Wi-Fi, and service policies for the given operational mode.
    pub fn apply(&self, mode: &str) {
        let Some(m_key) = mode_key(mode) else {
            return;
        };

        let config = self.settings_snapshot();
        let enabled = config
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut result = json!({
            "mode": mode,
            "enabled": enabled,
            "devices": []
        });

        if enabled {
            // 1. PCIe ASPM policy
            if let Some(cpu_mode) = config.get("cpu").and_then(|c| c.get(mode)) {
                if let Some(aspm) = cpu_mode.get("aspm").and_then(|a| a.as_str()) {
                    if !aspm.is_empty() {
                        let applied =
                            self.write_file("/sys/module/pcie_aspm/parameters/policy", aspm);
                        result["aspmApplied"] = json!(applied);
                    }
                }
            }

            // 2. NVIDIA GPU power guard and persistence
            let keep_awake = config
                .get("keepNvidiaAwake")
                .and_then(|k| k.as_bool())
                .unwrap_or(false);
            let mut want_wake = false;
            let mut wake_nvidia = false;
            let mut manage_nvidia = false;
            let mut any_nvidia_active = false;
            let mut nvidia_gpus: HashMap<&str, Option<bool>> = HashMap::new();

            if let Some(devices) = config.get("devices").and_then(|d| d.as_array()) {
                for dev in devices {
                    if dev.get("type").and_then(|t| t.as_str()) == Some("pci") {
                        if let Some(path) = dev.get("path").and_then(|p| p.as_str()) {
                            let p = Path::new(path);
                            if let Some(parent) = p.parent().and_then(|p| p.parent()) {
                                let vendor =
                                    self.read_file(&parent.join("vendor").to_string_lossy());
                                let class = self.read_file(&parent.join("class").to_string_lossy());
                                if vendor == "0x10de" && class.starts_with("0x03") {
                                    manage_nvidia = true;
                                    let rt_status = self.read_file(
                                        &parent.join("power/runtime_status").to_string_lossy(),
                                    );
                                    if rt_status == "active" {
                                        any_nvidia_active = true;
                                    }
                                    let mode_val =
                                        dev.get(m_key).and_then(|v| v.as_str()).unwrap_or("auto");
                                    let should_wake = keep_awake || mode_val == "on";
                                    want_wake |= should_wake;
                                    let wake_res = if should_wake {
                                        let ok = self.write_file(path, "on");
                                        wake_nvidia |= ok;
                                        Some(ok)
                                    } else {
                                        None
                                    };
                                    nvidia_gpus.insert(path, wake_res);
                                }
                            }
                        }
                    }
                }
            }

            // Never invoke nvidia-smi -pm 0 while NVIDIA dGPU is already suspended in D3cold (`ISSUE-21`).
            if manage_nvidia
                && (wake_nvidia || any_nvidia_active)
                && self.proc_path.join("driver/nvidia/version").exists()
            {
                result["nvidiaPersistenceEnabled"] = json!(want_wake);
                let pm_val = if want_wake { "1" } else { "0" };
                let applied = self.run_command("nvidia-smi", &["-pm", pm_val]);
                result["nvidiaPersistenceApplied"] = json!(applied);
            }

            // 3. Apply individual device policies
            let mut device_results = Vec::new();

            if let Some(devices) = config.get("devices").and_then(|d| d.as_array()) {
                for dev in devices {
                    let dev_type = dev.get("type").and_then(|t| t.as_str()).unwrap_or_default();
                    let path = dev.get("path").and_then(|p| p.as_str()).unwrap_or_default();
                    let mut value = dev.get(m_key).and_then(|v| v.as_str()).unwrap_or("auto");

                    let mut guarded = false;

                    let ok = if dev_type == "wifi" {
                        self.run_command("iw", &["dev", path, "set", "power_save", value])
                    } else if dev_type == "service" {
                        let action = if value == "active" { "start" } else { "stop" };
                        self.run_command("systemctl", &[action, "nvidia-powerd.service"])
                    } else if let Some(&wake_res) =
                        (dev_type == "pci").then(|| nvidia_gpus.get(path)).flatten()
                    {
                        if keep_awake {
                            value = "on";
                            guarded = true;
                        }
                        if let Some(ok) = wake_res {
                            ok
                        } else {
                            self.write_file(path, value)
                        }
                    } else {
                        self.write_file(path, value)
                    };

                    device_results.push(json!({
                        "path": path,
                        "value": value,
                        "ok": ok,
                        "guarded": guarded
                    }));
                }
            }

            result["devices"] = json!(device_results);

            // Record current CPU status
            result["cpu"] = json!({
                "governor": self.read_file("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
                "epp": self.read_file("/sys/devices/system/cpu/cpu0/cpufreq/energy_performance_preference"),
                "noTurbo": self.read_file("/sys/devices/system/cpu/intel_pstate/no_turbo")
            });
        }

        let mut st = self.status.write().unwrap_or_else(|e| e.into_inner());
        *st = result;
    }

    /// Scan hardware buses and merge with existing saved devices, preserving user edits and disconnected items.
    pub fn scan(&self) -> Value {
        let mut config = self.settings();
        if !config.get("cpu").map(|c| c.is_object()).unwrap_or(false) {
            config["cpu"] = json!({});
        }

        let mut devices = config
            .get("devices")
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();

        let mut existing = HashSet::new();
        for dev in &devices {
            if let Some(p) = dev.get("path").and_then(|p| p.as_str()) {
                existing.insert(p.to_string());
            }
        }

        fn append_device(
            existing: &mut HashSet<String>,
            devices: &mut Vec<Value>,
            dev_type: &str,
            path: &str,
            name: &str,
            ac: &str,
            bat: &str,
        ) {
            if existing.insert(path.to_string()) {
                devices.push(json!({
                    "type": dev_type,
                    "path": path,
                    "name": name,
                    "ac_val": ac,
                    "type_c_val": bat,
                    "bat_val": bat
                }));
            }
        }

        // 1. Enumerate PCI and USB devices
        for bus in &["pci", "usb"] {
            let bus_dir = self.sys_path.join(format!("bus/{}/devices", bus));
            if let Ok(entries) = fs::read_dir(bus_dir) {
                for entry in entries.flatten() {
                    let control_path = entry.path().join("power/control");
                    if !control_path.exists() {
                        continue;
                    }

                    let id = entry.file_name().to_string_lossy().to_string();
                    let sysfs_path = format!("/sys/bus/{}/devices/{}/power/control", bus, id);

                    if existing.contains(&sysfs_path) || !is_valid_path(bus, &sysfs_path) {
                        continue;
                    }

                    let name = if *bus == "usb" {
                        let mfg = fs::read_to_string(entry.path().join("manufacturer"))
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default();
                        let prod = fs::read_to_string(entry.path().join("product"))
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default();
                        let combined = format!("{} {}", mfg, prod).trim().to_string();
                        if !combined.is_empty() {
                            combined
                        } else {
                            format!("usb {}", id)
                        }
                    } else {
                        let vendor = fs::read_to_string(entry.path().join("vendor"))
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default();
                        let device = fs::read_to_string(entry.path().join("device"))
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default();
                        format!("pci {} ({}:{})", id, vendor, device)
                    };

                    let lower = name.to_lowercase();
                    let critical = *bus == "usb"
                        && (lower.contains("keyboard")
                            || lower.contains("mouse")
                            || lower.contains("bluetooth")
                            || lower.contains("receiver")
                            || lower.contains("controller"));

                    append_device(
                        &mut existing,
                        &mut devices,
                        bus,
                        &sysfs_path,
                        &name,
                        "on",
                        if critical { "on" } else { "auto" },
                    );
                }
            }
        }

        // 2. Enumerate Wi-Fi devices (validate against allowlist before inserting)
        let net_dir = self.sys_path.join("class/net");
        if let Ok(entries) = fs::read_dir(net_dir) {
            for entry in entries.flatten() {
                if entry.path().join("wireless").exists() {
                    let iface = entry.file_name().to_string_lossy().to_string();
                    if is_valid_path("wifi", &iface) {
                        let name = format!("Wi-Fi power save ({})", iface);
                        append_device(
                            &mut existing,
                            &mut devices,
                            "wifi",
                            &iface,
                            &name,
                            "off",
                            "on",
                        );
                    }
                }
            }
        }

        // 3. Enumerate nvidia-powerd service (skip if nvidia-powerd.service alias already registered)
        if self.programs_path.join("nvidia-powerd").exists()
            && !existing.contains("nvidia-powerd.service")
        {
            append_device(
                &mut existing,
                &mut devices,
                "service",
                "nvidia-powerd",
                "NVIDIA Dynamic Boost",
                "active",
                "inactive",
            );
        }

        // 4. Enumerate system tunables
        let system_tunables = [
            (
                "Audio Powersave",
                "/sys/module/snd_hda_intel/parameters/power_save",
                "0",
                "1",
            ),
            ("NMI Watchdog", "/proc/sys/kernel/nmi_watchdog", "0", "0"),
            (
                "VM Writeback",
                "/proc/sys/vm/dirty_writeback_centisecs",
                "500",
                "1500",
            ),
            (
                "CPU Turbo Boost (1 = disabled)",
                "/sys/devices/system/cpu/intel_pstate/no_turbo",
                "0",
                "1",
            ),
        ];

        for (name, path, ac, bat) in system_tunables {
            if self.mapped_path(path).exists() {
                append_device(&mut existing, &mut devices, "sys", path, name, ac, bat);
            }
        }

        config["devices"] = json!(devices);
        config
    }
}
