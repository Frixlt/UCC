// SPDX-License-Identifier: GPL-3.0-or-later
use super::whitelist::{is_valid_path, normalize_device_path, validate_settings_json};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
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

const NVIDIA_SMI_CANDIDATES: &[&str] = &[
    "/usr/bin/nvidia-smi",
    "/run/current-system/sw/bin/nvidia-smi",
];
const SYSTEMCTL_CANDIDATES: &[&str] = &[
    "/usr/bin/systemctl",
    "/bin/systemctl",
    "/run/current-system/sw/bin/systemctl",
];
const IW_CANDIDATES: &[&str] = &[
    "/usr/bin/iw",
    "/usr/sbin/iw",
    "/sbin/iw",
    "/run/current-system/sw/bin/iw",
    "/run/current-system/sw/sbin/iw",
];

fn trusted_program_candidates(program: &str) -> Option<&'static [&'static str]> {
    match program {
        "nvidia-smi" | "/usr/bin/nvidia-smi" | "/run/current-system/sw/bin/nvidia-smi" => {
            Some(NVIDIA_SMI_CANDIDATES)
        }
        "systemctl"
        | "/usr/bin/systemctl"
        | "/bin/systemctl"
        | "/run/current-system/sw/bin/systemctl" => Some(SYSTEMCTL_CANDIDATES),
        "iw"
        | "/usr/bin/iw"
        | "/usr/sbin/iw"
        | "/sbin/iw"
        | "/run/current-system/sw/bin/iw"
        | "/run/current-system/sw/sbin/iw" => Some(IW_CANDIDATES),
        _ => None,
    }
}

fn resolve_trusted_program(program: &str) -> Option<&'static str> {
    use std::sync::RwLock;
    static NVIDIA_SMI: RwLock<Option<&'static str>> = RwLock::new(None);
    static SYSTEMCTL: RwLock<Option<&'static str>> = RwLock::new(None);
    static IW: RwLock<Option<&'static str>> = RwLock::new(None);

    let candidates = trusted_program_candidates(program)?;
    let cache = match candidates[0] {
        "/usr/bin/nvidia-smi" => &NVIDIA_SMI,
        "/usr/bin/systemctl" => &SYSTEMCTL,
        "/usr/bin/iw" => &IW,
        _ => return None,
    };
    if let Ok(guard) = cache.read() {
        if let Some(cached) = *guard {
            if Path::new(cached).exists() {
                return Some(cached);
            }
        }
    }
    let found = candidates.iter().copied().find(|p| Path::new(p).exists())?;
    if let Ok(mut guard) = cache.write() {
        *guard = Some(found);
    }
    Some(found)
}

pub fn default_process_runner() -> ProcessRunner {
    Arc::new(|program: &str, args: &[&str]| {
        let Some(resolved) = resolve_trusted_program(program) else {
            return false;
        };
        let mut child = match std::process::Command::new(resolved)
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return false,
        };
        let deadline =
            crate::traits::RealClock::monotonic_now() + std::time::Duration::from_secs(3);
        let mut poll_ms = 1u64;
        let mut eintr_retries = 0usize;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => {
                    if crate::traits::RealClock::monotonic_now() >= deadline {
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
                Err(e)
                    if e.kind() == std::io::ErrorKind::Interrupted
                        && eintr_retries < crate::traits::DEFAULT_MAX_EINTR_RETRIES =>
                {
                    eintr_retries += 1;
                    continue;
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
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
    apply_lock: std::sync::Mutex<()>,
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
            apply_lock: std::sync::Mutex::new(()),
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

    fn resolve_root_and_rel<'a>(
        &'a self,
        path: &'a str,
    ) -> Option<(&'a crate::SysfsRoot, &'a Path)> {
        let p = Path::new(path);
        if let Ok(rest) = p.strip_prefix(&self.sys_path) {
            let target = if self.sys_path == Path::new("/sys") {
                p
            } else {
                rest
            };
            return Some((&self.sys_root, target));
        }
        if let Ok(rest) = p.strip_prefix(&self.proc_path) {
            let target = if self.proc_path == Path::new("/proc") {
                p
            } else {
                rest
            };
            return Some((&self.proc_root, target));
        }
        if let Some(rest) = path.strip_prefix("/sys/") {
            return Some((&self.sys_root, Path::new(rest)));
        }
        if let Some(rest) = path.strip_prefix("/proc/") {
            return Some((&self.proc_root, Path::new(rest)));
        }
        None
    }

    fn path_exists(&self, path: &str) -> bool {
        self.resolve_root_and_rel(path)
            .is_some_and(|(root, rel)| root.exists(rel))
    }

    pub fn read_file(&self, path: &str) -> String {
        if let Some((root, rel)) = self.resolve_root_and_rel(path) {
            root.read_string(rel).unwrap_or_default()
        } else {
            String::new()
        }
    }

    pub fn write_file(&self, path: &str, value: &str) -> bool {
        if let Some((root, rel)) = self.resolve_root_and_rel(path) {
            if let Ok(current) = root.read_string(rel) {
                if current.trim() == value.trim() {
                    return true;
                }
            }
            root.write_string(rel, value).is_ok()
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
                            profile.cpu.no_turbo = val.parse::<u32>() == Ok(1);
                        }
                        break;
                    }
                }
            }
        }
    }

    /// Apply device, ASPM, Wi-Fi, and service policies for the given operational mode.
    pub fn apply(&self, mode: &str) {
        let _guard = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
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
            let mut nvidia_gpus: HashMap<String, Option<bool>> = HashMap::new();
            let mut nvidia_pm_targets: Vec<(String, bool, bool)> = Vec::new();

            if let Some(devices) = config.get("devices").and_then(|d| d.as_array()) {
                for dev in devices {
                    if dev.get("type").and_then(|t| t.as_str()) == Some("pci") {
                        if let Some(raw_path) = dev.get("path").and_then(|p| p.as_str()) {
                            let path = normalize_device_path("pci", raw_path);
                            let p = Path::new(path.as_ref());
                            if let Some(parent) = p.parent().and_then(|p| p.parent()) {
                                let vendor =
                                    self.read_file(&parent.join("vendor").to_string_lossy());
                                let class = self.read_file(&parent.join("class").to_string_lossy());
                                if vendor.trim().eq_ignore_ascii_case("0x10de")
                                    && class.trim().to_ascii_lowercase().starts_with("0x03")
                                {
                                    let rt_status = self.read_file(
                                        &parent.join("power/runtime_status").to_string_lossy(),
                                    );
                                    let is_active =
                                        matches!(rt_status.trim(), "active" | "unsupported");
                                    let mode_val =
                                        dev.get(m_key).and_then(|v| v.as_str()).unwrap_or("auto");
                                    let should_wake = keep_awake || mode_val == "on";
                                    let wake_res = if should_wake {
                                        let ok = self.write_file(path.as_ref(), "on");
                                        Some(ok)
                                    } else {
                                        None
                                    };
                                    let is_awake = is_active || wake_res == Some(true);
                                    if let Some(bdf) = parent.file_name().and_then(|n| n.to_str()) {
                                        nvidia_pm_targets.push((
                                            bdf.to_string(),
                                            should_wake,
                                            is_awake,
                                        ));
                                    }
                                    nvidia_gpus.insert(path.into_owned(), wake_res);
                                }
                            }
                        }
                    }
                }
            }

            // Never invoke nvidia-smi -pm on an NVIDIA dGPU already suspended in D3cold (`ISSUE-21`).
            // Scope every invocation with `-i <bdf>` so sibling suspended GPUs stay in D3cold.
            if !nvidia_pm_targets.is_empty() && self.path_exists("/proc/driver/nvidia/version") {
                let mut any_invoked = false;
                let mut any_enabled = false;
                let mut all_applied = true;
                for (bdf, should_wake, is_awake) in &nvidia_pm_targets {
                    if *is_awake {
                        any_invoked = true;
                        any_enabled |= *should_wake;
                        let pm_val = if *should_wake { "1" } else { "0" };
                        let ok = self.run_command("nvidia-smi", &["-i", bdf, "-pm", pm_val]);
                        all_applied &= ok;
                    }
                }
                if any_invoked {
                    result["nvidiaPersistenceEnabled"] = json!(any_enabled);
                    result["nvidiaPersistenceApplied"] = json!(all_applied);
                }
            }

            // 3. Apply individual device policies (bounded count & subprocess budget)
            let mut device_results = Vec::new();
            const MAX_SUBPROCESS_CALLS: usize = 16;
            let mut subprocess_calls: usize = 0;

            if let Some(devices) = config.get("devices").and_then(|d| d.as_array()) {
                for dev in devices.iter().take(super::whitelist::MAX_POWER_DEVICES) {
                    let dev_type = dev.get("type").and_then(|t| t.as_str()).unwrap_or_default();
                    let raw_path = dev.get("path").and_then(|p| p.as_str()).unwrap_or_default();
                    let path = normalize_device_path(dev_type, raw_path);
                    let path_str = path.as_ref();
                    let mut value = dev.get(m_key).and_then(|v| v.as_str()).unwrap_or("auto");

                    let mut guarded = false;

                    let ok = if dev_type == "wifi" {
                        if subprocess_calls >= MAX_SUBPROCESS_CALLS {
                            false
                        } else {
                            subprocess_calls += 1;
                            self.run_command("iw", &["dev", path_str, "set", "power_save", value])
                        }
                    } else if dev_type == "service" {
                        if subprocess_calls >= MAX_SUBPROCESS_CALLS {
                            false
                        } else {
                            subprocess_calls += 1;
                            let action = if value == "active" { "start" } else { "stop" };
                            self.run_command("systemctl", &[action, "nvidia-powerd.service"])
                        }
                    } else if let Some(&wake_res) = (dev_type == "pci")
                        .then(|| nvidia_gpus.get(path_str))
                        .flatten()
                    {
                        if keep_awake {
                            value = "on";
                            guarded = true;
                        }
                        if let Some(ok) = wake_res {
                            ok
                        } else {
                            self.write_file(path_str, value)
                        }
                    } else {
                        self.write_file(path_str, value)
                    };

                    device_results.push(json!({
                        "path": path_str,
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
                let dev_type = dev.get("type").and_then(|t| t.as_str()).unwrap_or_default();
                existing.insert(normalize_device_path(dev_type, p).into_owned());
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
            let normalized = normalize_device_path(dev_type, path);
            if existing.insert(normalized.clone().into_owned()) {
                let mut end = name.len().min(512);
                while !name.is_char_boundary(end) {
                    end -= 1;
                }
                let truncated_name = &name[..end];
                devices.push(json!({
                    "type": dev_type,
                    "path": normalized.as_ref(),
                    "name": truncated_name,
                    "ac_val": ac,
                    "type_c_val": bat,
                    "bat_val": bat
                }));
            }
        }

        // 1. Enumerate PCI and USB devices
        for bus in &["pci", "usb"] {
            let bus_virtual = format!("/sys/bus/{}/devices", bus);
            let entries = self
                .resolve_root_and_rel(&bus_virtual)
                .and_then(|(root, rel)| root.read_dir(rel).ok());
            if let Some(entries) = entries {
                for entry in entries {
                    let Some(file_name) = entry.file_name() else {
                        continue;
                    };
                    let id = file_name.to_string_lossy().to_string();
                    let dev_prefix = format!("/sys/bus/{}/devices/{}", bus, id);
                    let sysfs_path = format!("{}/power/control", dev_prefix);
                    let normalized_path = normalize_device_path(bus, &sysfs_path);

                    if existing.contains(normalized_path.as_ref())
                        || !is_valid_path(bus, &sysfs_path)
                    {
                        continue;
                    }

                    if !self.path_exists(&sysfs_path) {
                        continue;
                    }

                    let name = if *bus == "usb" {
                        let mfg = self
                            .read_file(&format!("{}/manufacturer", dev_prefix))
                            .trim()
                            .to_string();
                        let prod = self
                            .read_file(&format!("{}/product", dev_prefix))
                            .trim()
                            .to_string();
                        let combined = format!("{} {}", mfg, prod).trim().to_string();
                        if !combined.is_empty() {
                            combined
                        } else {
                            format!("usb {}", id)
                        }
                    } else {
                        let vendor = self
                            .read_file(&format!("{}/vendor", dev_prefix))
                            .trim()
                            .to_string();
                        let device = self
                            .read_file(&format!("{}/device", dev_prefix))
                            .trim()
                            .to_string();
                        format!("pci {} ({}:{})", id, vendor, device)
                    };

                    let critical = if *bus == "usb" {
                        let lower = name.to_lowercase();
                        lower.contains("keyboard")
                            || lower.contains("mouse")
                            || lower.contains("bluetooth")
                            || lower.contains("receiver")
                            || lower.contains("controller")
                    } else {
                        false
                    };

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
        let net_entries = self
            .resolve_root_and_rel("/sys/class/net")
            .and_then(|(root, rel)| root.read_dir(rel).ok());
        if let Some(entries) = net_entries {
            for entry in entries {
                let Some(file_name) = entry.file_name() else {
                    continue;
                };
                let iface = file_name.to_string_lossy().to_string();
                if self.path_exists(&format!("/sys/class/net/{}/wireless", iface))
                    && is_valid_path("wifi", &iface)
                {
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

        // 3. Enumerate nvidia-powerd service (skip if nvidia-powerd.service alias already registered)
        let has_nvidia_powerd = self.programs_path.join("nvidia-powerd").exists()
            || (self.programs_path == Path::new("/usr/bin")
                && Path::new("/run/current-system/sw/bin/nvidia-powerd").exists());
        if has_nvidia_powerd && !existing.contains("nvidia-powerd.service") {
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
            if self.path_exists(path) {
                append_device(&mut existing, &mut devices, "sys", path, name, ac, bat);
            }
        }

        config["devices"] = json!(devices);
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicUsize;
    #[cfg(unix)]
    use std::sync::Mutex;
    use std::time::Duration;

    #[test]
    fn trusted_program_candidates_include_nixos_paths() {
        let nv = trusted_program_candidates("nvidia-smi").expect("nvidia-smi candidates");
        assert!(nv.contains(&"/run/current-system/sw/bin/nvidia-smi"));
        assert_eq!(
            trusted_program_candidates("/run/current-system/sw/bin/nvidia-smi"),
            Some(nv)
        );

        let sc = trusted_program_candidates("systemctl").expect("systemctl candidates");
        assert!(sc.contains(&"/run/current-system/sw/bin/systemctl"));
        assert_eq!(
            trusted_program_candidates("/run/current-system/sw/bin/systemctl"),
            Some(sc)
        );

        let iw = trusted_program_candidates("iw").expect("iw candidates");
        assert!(iw.contains(&"/run/current-system/sw/bin/iw"));
        assert!(iw.contains(&"/run/current-system/sw/sbin/iw"));
        assert_eq!(
            trusted_program_candidates("/run/current-system/sw/bin/iw"),
            Some(iw)
        );
        assert_eq!(
            trusted_program_candidates("/run/current-system/sw/sbin/iw"),
            Some(iw)
        );

        assert!(trusted_program_candidates("/tmp/evil-nvidia-smi").is_none());
        assert!(resolve_trusted_program("/tmp/evil-nvidia-smi").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn apply_calls_nvidia_smi_pm_0_when_runtime_status_is_unsupported() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sys = tmp.path().join("sys");
        let proc = tmp.path().join("proc");
        let bins = tmp.path().join("bin");

        let gpu_dir = sys.join("bus/pci/devices/0000:01:00.0");
        fs::create_dir_all(gpu_dir.join("power")).unwrap();
        fs::write(gpu_dir.join("vendor"), "0x10de\n").unwrap();
        fs::write(gpu_dir.join("class"), "0x030000\n").unwrap();
        fs::write(gpu_dir.join("power/runtime_status"), "unsupported\n").unwrap();
        fs::write(gpu_dir.join("power/control"), "on\n").unwrap();

        fs::create_dir_all(proc.join("driver/nvidia")).unwrap();
        fs::write(proc.join("driver/nvidia/version"), "550.54.14\n").unwrap();
        fs::create_dir_all(&bins).unwrap();

        type CmdLog = Vec<(String, Vec<String>)>;
        let calls: Arc<Mutex<CmdLog>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = Arc::clone(&calls);
        let runner: ProcessRunner = Arc::new(move |prog: &str, args: &[&str]| {
            calls_clone.lock().unwrap().push((
                prog.to_string(),
                args.iter().map(|s| s.to_string()).collect(),
            ));
            true
        });

        let controller = PowerDeviceController::new(&sys, &proc, runner, &bins);
        controller
            .set_settings(json!({
                "enabled": true,
                "keepNvidiaAwake": false,
                "cpu": {},
                "devices": [{
                    "type": "pci",
                    "path": "/sys/bus/pci/devices/0000:01:00.0/power/control",
                    "name": "NVIDIA dGPU",
                    "ac_val": "on",
                    "type_c_val": "auto",
                    "bat_val": "auto"
                }]
            }))
            .expect("valid settings");

        controller.apply("bat");

        let recorded = calls.lock().unwrap();
        assert_eq!(
            recorded.as_slice(),
            &[(
                "nvidia-smi".to_string(),
                vec![
                    "-i".to_string(),
                    "0000:01:00.0".to_string(),
                    "-pm".to_string(),
                    "0".to_string()
                ]
            )]
        );
        assert_eq!(controller.status()["nvidiaPersistenceApplied"], json!(true));
        assert_eq!(
            controller.status()["nvidiaPersistenceEnabled"],
            json!(false)
        );

        // Verify suspended dGPU still skips nvidia-smi -pm 0 (D3cold guard).
        fs::write(gpu_dir.join("power/runtime_status"), "suspended\n").unwrap();
        drop(recorded);
        calls.lock().unwrap().clear();
        controller.apply("bat");
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn apply_serializes_concurrent_invocations() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sys = tmp.path().join("sys");
        let proc = tmp.path().join("proc");
        let bins = tmp.path().join("bin");
        fs::create_dir_all(&sys).unwrap();
        fs::create_dir_all(&proc).unwrap();
        fs::create_dir_all(&bins).unwrap();

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let in_flight_c = Arc::clone(&in_flight);
        let max_in_flight_c = Arc::clone(&max_in_flight);

        let runner: ProcessRunner = Arc::new(move |_prog: &str, _args: &[&str]| {
            let cur = in_flight_c.fetch_add(1, Ordering::SeqCst) + 1;
            max_in_flight_c.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(40));
            in_flight_c.fetch_sub(1, Ordering::SeqCst);
            true
        });

        let controller = Arc::new(PowerDeviceController::new(&sys, &proc, runner, &bins));
        controller
            .set_settings(json!({
                "enabled": true,
                "keepNvidiaAwake": false,
                "cpu": {},
                "devices": [{
                    "type": "wifi",
                    "path": "wlan0",
                    "name": "Wi-Fi",
                    "ac_val": "off",
                    "type_c_val": "on",
                    "bat_val": "on"
                }]
            }))
            .expect("valid settings");

        let c1 = Arc::clone(&controller);
        let c2 = Arc::clone(&controller);
        let t1 = std::thread::spawn(move || c1.apply("ac"));
        let t2 = std::thread::spawn(move || c2.apply("bat"));
        t1.join().unwrap();
        t2.join().unwrap();

        assert_eq!(
            max_in_flight.load(Ordering::SeqCst),
            1,
            "PowerDeviceController::apply must serialize concurrent calls"
        );
    }

    #[cfg(unix)]
    #[test]
    fn apply_and_scan_normalize_uppercase_pci_bdf() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sys = tmp.path().join("sys");
        let proc = tmp.path().join("proc");
        let bins = tmp.path().join("bin");

        let gpu_dir = sys.join("bus/pci/devices/0000:0a:00.0");
        fs::create_dir_all(gpu_dir.join("power")).unwrap();
        fs::write(
            gpu_dir.join("vendor"),
            "0x10de
",
        )
        .unwrap();
        fs::write(
            gpu_dir.join("device"),
            "0x28e0
",
        )
        .unwrap();
        fs::write(
            gpu_dir.join("class"),
            "0x030000
",
        )
        .unwrap();
        fs::write(
            gpu_dir.join("power/runtime_status"),
            "active
",
        )
        .unwrap();
        fs::write(
            gpu_dir.join("power/control"),
            "auto
",
        )
        .unwrap();

        fs::create_dir_all(proc.join("driver/nvidia")).unwrap();
        fs::write(
            proc.join("driver/nvidia/version"),
            "550.54.14
",
        )
        .unwrap();
        fs::create_dir_all(&bins).unwrap();

        type CmdLog = Vec<(String, Vec<String>)>;
        let calls: Arc<Mutex<CmdLog>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = Arc::clone(&calls);
        let runner: ProcessRunner = Arc::new(move |prog: &str, args: &[&str]| {
            calls_clone.lock().unwrap().push((
                prog.to_string(),
                args.iter().map(|s| s.to_string()).collect(),
            ));
            true
        });

        let controller = PowerDeviceController::new(&sys, &proc, runner, &bins);
        controller
            .set_settings(json!({
                "enabled": true,
                "keepNvidiaAwake": false,
                "cpu": {},
                "devices": [{
                    "type": "pci",
                    "path": "/sys/bus/pci/devices/0000:0A:00.0/power/control",
                    "name": "NVIDIA dGPU",
                    "ac_val": "on",
                    "type_c_val": "auto",
                    "bat_val": "auto"
                }]
            }))
            .expect("uppercase PCI BDF must be accepted");

        controller.apply("ac");

        assert_eq!(
            fs::read_to_string(gpu_dir.join("power/control"))
                .unwrap()
                .trim(),
            "on",
            "apply must normalize uppercase PCI BDF to lowercase sysfs path"
        );
        assert_eq!(
            controller.status()["devices"][0]["path"],
            json!("/sys/bus/pci/devices/0000:0a:00.0/power/control")
        );
        assert_eq!(controller.status()["devices"][0]["ok"], json!(true));
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[(
                "nvidia-smi".to_string(),
                vec![
                    "-i".to_string(),
                    "0000:0a:00.0".to_string(),
                    "-pm".to_string(),
                    "1".to_string()
                ]
            )]
        );

        let scanned = controller.scan();
        let pci_devices: Vec<&Value> = scanned["devices"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d.get("type").and_then(|t| t.as_str()) == Some("pci"))
            .collect();
        assert_eq!(
            pci_devices.len(),
            1,
            "scan must not duplicate a PCI device already saved with uppercase BDF"
        );
    }

    #[test]
    fn overlay_cpu_parses_no_turbo_device_value_numerically() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sys = tmp.path().join("sys");
        let proc = tmp.path().join("proc");
        let bins = tmp.path().join("bin");
        fs::create_dir_all(&sys).unwrap();
        fs::create_dir_all(&proc).unwrap();
        fs::create_dir_all(&bins).unwrap();

        let runner: ProcessRunner = Arc::new(|_prog: &str, _args: &[&str]| true);
        let controller = PowerDeviceController::new(&sys, &proc, runner, &bins);

        // Inject a legacy config containing leading-zero "01" directly into settings.
        *controller.settings.write().unwrap() = Arc::new(json!({
            "enabled": true,
            "keepNvidiaAwake": false,
            "cpu": {},
            "devices": [{
                "type": "sys",
                "path": "/sys/devices/system/cpu/intel_pstate/no_turbo",
                "name": "CPU Turbo Boost (1 = disabled)",
                "ac_val": "0",
                "type_c_val": "01",
                "bat_val": "1"
            }]
        }));

        let mut profile = UccProfile::new("test", "Test");
        controller.overlay_cpu(&mut profile, "ac");
        assert!(!profile.cpu.no_turbo);

        controller.overlay_cpu(&mut profile, "type_c");
        assert!(
            profile.cpu.no_turbo,
            "numeric parse must treat legacy \"01\" as no_turbo = true"
        );

        profile.cpu.no_turbo = false;
        controller.overlay_cpu(&mut profile, "bat");
        assert!(profile.cpu.no_turbo);
    }
}
