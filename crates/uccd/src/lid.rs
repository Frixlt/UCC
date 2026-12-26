// SPDX-License-Identifier: GPL-3.0-or-later

//! Lid-switch policy (`M8.9`) and wakeup sysfs/procfs enforcement (`LidController` / `WakeupPolicy`).

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use ucc_hardware::Sysfs;

/// Summary of wakeup sysfs/procfs policy updates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WakeupApplyResult {
    pub enabled: usize,
    pub disabled: usize,
    pub failed: usize,
}

/// Default grace period after AC unplug before closing the lid triggers suspend.
pub const DEFAULT_AC_UNPLUG_DEBOUNCE: Duration = Duration::from_secs(3);

/// Decision produced by [`LidController`] on a lid/AC transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LidAction {
    Ignore,
    Suspend,
}

/// Configuration for [`LidController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LidPolicyConfig {
    pub ignore_lid_on_ac: bool,
    pub ac_unplug_debounce: Duration,
}

impl Default for LidPolicyConfig {
    fn default() -> Self {
        Self {
            ignore_lid_on_ac: false,
            ac_unplug_debounce: DEFAULT_AC_UNPLUG_DEBOUNCE,
        }
    }
}

/// Per-source lid action matching C++ `LidController` (`screen_off`, `ignore`, `suspend`,
/// `hibernate`, `poweroff`, `lock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LidSourceAction {
    ScreenOff,
    Ignore,
    #[default]
    Suspend,
    Hibernate,
    PowerOff,
    Lock,
}

impl LidSourceAction {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "screen_off" => Some(Self::ScreenOff),
            "ignore" => Some(Self::Ignore),
            "suspend" => Some(Self::Suspend),
            "hibernate" => Some(Self::Hibernate),
            "poweroff" => Some(Self::PowerOff),
            "lock" => Some(Self::Lock),
            _ => None,
        }
    }
}

/// Multi-source lid switch policy parsed from `powerDevices["lid"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LidSourcePolicy {
    pub ac: LidSourceAction,
    pub type_c: LidSourceAction,
    pub bat: LidSourceAction,
    pub wake_only_lid_and_keyboard: bool,
    pub turn_off_keyboard_backlight_on_lid_close: bool,
    pub turn_off_water_cooler_led_on_lid_close: bool,
}

impl Default for LidSourcePolicy {
    fn default() -> Self {
        Self {
            ac: LidSourceAction::Ignore,
            type_c: LidSourceAction::Ignore,
            bat: LidSourceAction::Suspend,
            wake_only_lid_and_keyboard: true,
            turn_off_keyboard_backlight_on_lid_close: true,
            turn_off_water_cooler_led_on_lid_close: false,
        }
    }
}

/// Parses `powerDevices["lid"]` into [`LidSourcePolicy`].
pub fn parse_lid_policy_from_json(power_devices: &serde_json::Value) -> LidSourcePolicy {
    let mut policy = LidSourcePolicy::default();
    let Some(lid) = power_devices.get("lid").and_then(|v| v.as_object()) else {
        return policy;
    };
    if let Some(act) = lid
        .get("ac")
        .and_then(|v| v.as_str())
        .and_then(LidSourceAction::parse)
    {
        policy.ac = act;
    }
    if let Some(act) = lid
        .get("type_c")
        .and_then(|v| v.as_str())
        .and_then(LidSourceAction::parse)
    {
        policy.type_c = act;
    }
    if let Some(act) = lid
        .get("bat")
        .and_then(|v| v.as_str())
        .and_then(LidSourceAction::parse)
    {
        policy.bat = act;
    }
    if let Some(w) = lid.get("wakeOnlyLidAndKeyboard").and_then(|v| v.as_bool()) {
        policy.wake_only_lid_and_keyboard = w;
    }
    if let Some(v) = lid
        .get("turnOffKeyboardBacklightOnLidClose")
        .and_then(|v| v.as_bool())
    {
        policy.turn_off_keyboard_backlight_on_lid_close = v;
    }
    if let Some(v) = lid
        .get("turnOffWaterCoolerLedOnLidClose")
        .and_then(|v| v.as_bool())
    {
        policy.turn_off_water_cooler_led_on_lid_close = v;
    }
    policy
}

/// Coordinates systemd-logind `handle-lid-switch` inhibitor state and AC-unplug debounce (`M8.9`).
#[derive(Debug, Clone)]
pub struct LidController {
    config: LidPolicyConfig,
    ac_online: bool,
    lid_closed: bool,
    last_ac_unplug: Option<Instant>,
}

impl LidController {
    pub fn new(config: LidPolicyConfig) -> Self {
        Self {
            config,
            ac_online: false,
            lid_closed: false,
            last_ac_unplug: None,
        }
    }

    pub fn config(&self) -> LidPolicyConfig {
        self.config
    }

    /// Updates tracked physical AC online state whenever the power source changes so
    /// AC-unplug debounce timestamps reflect actual unplug time rather than a later lid close (`V2-P1-02`).
    pub fn update_power_source(&mut self, now: Instant, ac_online: bool) {
        if self.ac_online && !ac_online {
            self.last_ac_unplug = Some(now);
        } else if ac_online {
            self.last_ac_unplug = None;
        }
        self.ac_online = ac_online;
    }

    /// Evaluates per-source action honoring the 3s AC-unplug debounce window.
    /// Callers must call [`Self::update_power_source`] first when power source changes, or use
    /// [`Self::evaluate_action_for_source`].
    pub fn action_for_source(
        &self,
        policy: &LidSourcePolicy,
        mode: &str,
        now: Instant,
        ac_online: bool,
        lid_closed: bool,
    ) -> LidSourceAction {
        if !lid_closed {
            return LidSourceAction::Ignore;
        }
        let configured = match mode {
            "ac" => policy.ac,
            "type_c" => policy.type_c,
            _ => policy.bat,
        };
        if !ac_online
            && configured == LidSourceAction::Suspend
            && self.last_ac_unplug.is_some_and(|at| {
                now.saturating_duration_since(at) < self.config.ac_unplug_debounce
            })
        {
            LidSourceAction::Ignore
        } else {
            configured
        }
    }

    /// Updates AC-online tracking and evaluates the per-source lid action atomically so callers
    /// cannot accidentally bypass the AC-unplug debounce window.
    pub fn evaluate_action_for_source(
        &mut self,
        policy: &LidSourcePolicy,
        mode: &str,
        now: Instant,
        ac_online: bool,
        lid_closed: bool,
    ) -> LidSourceAction {
        self.update_power_source(now, ac_online);
        self.action_for_source(policy, mode, now, ac_online, lid_closed)
    }

    /// Evaluates an updated `(ac_online, lid_closed)` state and returns whether suspend should occur.
    pub fn evaluate_lid_event(
        &mut self,
        now: Instant,
        ac_online: bool,
        lid_closed: bool,
    ) -> LidAction {
        if self.ac_online && !ac_online {
            self.last_ac_unplug = Some(now);
        } else if ac_online {
            self.last_ac_unplug = None;
        }
        self.ac_online = ac_online;
        self.lid_closed = lid_closed;

        if !lid_closed {
            return LidAction::Ignore;
        }
        if self.should_hold_inhibitor(now) {
            LidAction::Ignore
        } else {
            LidAction::Suspend
        }
    }

    /// Returns `true` when `handle-lid-switch` inhibitor should be held by `uccd`.
    pub fn should_hold_inhibitor(&self, now: Instant) -> bool {
        if !self.config.ignore_lid_on_ac {
            return false;
        }
        if self.ac_online {
            return true;
        }
        self.last_ac_unplug.is_some_and(|unplugged_at| {
            now.saturating_duration_since(unplugged_at) < self.config.ac_unplug_debounce
        })
    }
}

/// Strict allowlisted ACPI/PCI/USB wakeup sysfs/procfs policy ported from `uccd/inc/WakeupPolicy.hpp` (`M8.9`).
#[derive(Debug, Clone)]
pub struct WakeupPolicy {
    sys_dir: PathBuf,
    proc_dir: PathBuf,
}

impl Default for WakeupPolicy {
    fn default() -> Self {
        Self::new("/")
    }
}

impl WakeupPolicy {
    /// Creates a policy rooted at filesystem root (e.g. `"/"` or a test tempdir root containing `sys/` and `proc/`).
    pub fn new(root: impl AsRef<Path>) -> Self {
        let r = root.as_ref();
        Self {
            sys_dir: r.join("sys"),
            proc_dir: r.join("proc"),
        }
    }

    /// Creates a policy with explicit `/sys` and `/proc` directories.
    pub fn with_sys_proc(sys_dir: impl AsRef<Path>, proc_dir: impl AsRef<Path>) -> Self {
        Self {
            sys_dir: sys_dir.as_ref().to_path_buf(),
            proc_dir: proc_dir.as_ref().to_path_buf(),
        }
    }

    /// Validates and resolves a wakeup sysfs node strictly inside `<sys_dir>/devices/.../power/wakeup`
    /// or `<proc_dir>/acpi/wakeup`, rejecting any `.`/`..` traversal, symlinks, or unexpected node names.
    pub fn resolve_wakeup_path(&self, raw_path: &str) -> Result<PathBuf, &'static str> {
        if !raw_path.starts_with('/') || raw_path.contains("//") {
            return Err("Invalid wakeup path");
        }
        let p = Path::new(raw_path);
        if p.components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
            || raw_path.split('/').any(|seg| seg == "." || seg == "..")
        {
            return Err("Path traversal rejected in wakeup path");
        }
        let rel = p.strip_prefix("/").map_err(|_| "Invalid wakeup path")?;
        let rel_str = rel.to_str().ok_or("Invalid UTF-8 in wakeup path")?;
        if let Some(after_devices) = rel_str.strip_prefix("sys/devices/") {
            if after_devices.starts_with('/') || after_devices.split('/').any(|seg| seg.is_empty())
            {
                return Err("Invalid wakeup path");
            }
            if let Some(device_subpath) = after_devices.strip_suffix("/power/wakeup") {
                if !device_subpath.is_empty()
                    && !device_subpath.split('/').any(|seg| seg.is_empty())
                {
                    reject_if_symlink(&self.sys_dir)?;
                    let devices_root = self.sys_dir.join("devices");
                    let mut cur = devices_root.clone();
                    reject_if_symlink(&cur)?;
                    for comp in Path::new(after_devices).components() {
                        match comp {
                            Component::Normal(seg) => cur.push(seg),
                            _ => return Err("Invalid wakeup path"),
                        }
                        reject_if_symlink(&cur)?;
                    }
                    if !cur.starts_with(&devices_root) || cur == devices_root {
                        return Err("Invalid wakeup path");
                    }
                    return Ok(cur);
                }
            }
        }
        if rel_str == "proc/acpi/wakeup" {
            let acpi_dir = self.proc_dir.join("acpi");
            let acpi_wakeup = self.proc_dir.join("acpi/wakeup");
            reject_if_symlink(&self.proc_dir)?;
            reject_if_symlink(&acpi_dir)?;
            reject_if_symlink(&acpi_wakeup)?;
            return Ok(acpi_wakeup);
        }
        Err("Wakeup path outside allowlisted sysfs/procfs nodes")
    }

    /// Applies `"enabled"` or `"disabled"` to an allowlisted sysfs wakeup control node via [`Sysfs`].
    pub fn set_device_wakeup(
        &self,
        sysfs: &dyn Sysfs,
        raw_path: &str,
        enabled: bool,
    ) -> Result<(), String> {
        let target = self
            .resolve_wakeup_path(raw_path)
            .map_err(|e| e.to_string())?;
        if target == self.proc_dir.join("acpi/wakeup") {
            return Err(
                "proc/acpi/wakeup does not accept enabled/disabled; use apply_wakeup_policy"
                    .to_string(),
            );
        }
        let val = if enabled { "enabled" } else { "disabled" };
        sysfs
            .write(&target, val)
            .map_err(|e| format!("Failed writing wakeup node {}: {e}", target.display()))
    }

    /// Applies the lid+keyboard-only wakeup policy across `<sys_dir>/devices` and `<proc_dir>/acpi/wakeup`.
    pub fn apply(&self, wake_only_lid_and_keyboard: bool, sysfs: &dyn Sysfs) -> WakeupApplyResult {
        apply_wakeup_policy(
            wake_only_lid_and_keyboard,
            &self.sys_dir,
            &self.proc_dir,
            sysfs,
        )
    }
}

/// Checks whether `device_dir` (relative to `devices_root`, e.g. `/sys/devices`) is allowed to wake
/// the system under the lid+keyboard policy (matches `WakeupPolicy::isAllowedWakeupDevice`).
pub fn is_allowed_wakeup_device(device_dir: &Path, devices_root: &Path, sysfs: &dyn Sysfs) -> bool {
    if device_dir
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return false;
    }
    let Ok(rel) = device_dir.strip_prefix(devices_root) else {
        return false;
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let Some(s) = seg.to_str() else {
                    return false;
                };
                parts.push(s);
            }
            Component::CurDir => {}
            _ => return false,
        }
    }

    match parts.as_slice() {
        // 1. ACPI Lid Switch: platform/PNP0C0D:<id>
        ["platform", dev] => dev
            .strip_prefix("PNP0C0D:")
            .is_some_and(|lid_suffix| !lid_suffix.is_empty()),
        // 2. Internal PS/2 keyboard on i8042: platform/i8042/serio<N> with "KBD" in description
        ["platform", "i8042", serio] => {
            serio
                .strip_prefix("serio")
                .is_some_and(|serio_suffix| !serio_suffix.is_empty())
                && sysfs
                    .read(&device_dir.join("description"))
                    .is_ok_and(|desc| desc.contains("KBD"))
        }
        _ => false,
    }
}

fn reject_if_symlink(path: &Path) -> Result<(), &'static str> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err("Symlink rejected in wakeup path"),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("Failed to inspect wakeup path metadata"),
    }
}

/// Applies the wakeup policy across `sys_dir/devices` (`.../power/wakeup`) and `proc_dir/acpi/wakeup`.
pub fn apply_wakeup_policy(
    wake_only_lid_and_keyboard: bool,
    sys_dir: &Path,
    proc_dir: &Path,
    sysfs: &dyn Sysfs,
) -> WakeupApplyResult {
    let mut result = WakeupApplyResult::default();
    if !wake_only_lid_and_keyboard {
        return result;
    }

    let devices_root = sys_dir.join("devices");
    if reject_if_symlink(sys_dir).is_ok() && reject_if_symlink(&devices_root).is_ok() {
        let mut stack: Vec<(PathBuf, usize)> = vec![(devices_root.clone(), 0)];

        while let Some((dir, depth)) = stack.pop() {
            let mut has_power_child = depth >= 16;
            if depth < 16 {
                if let Ok(children) = sysfs.read_dir(&dir) {
                    for child in children {
                        let Some(fname) = child.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        if fname == "power" {
                            has_power_child = true;
                            continue;
                        }
                        if matches!(fname, "subsystem" | "driver" | "firmware_node") {
                            continue;
                        }
                        match std::fs::symlink_metadata(&child) {
                            Ok(meta) => {
                                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                                    continue;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => continue,
                        }
                        stack.push((child, depth + 1));
                    }
                }
            }

            if has_power_child {
                let power_dir = dir.join("power");
                let pw_path = power_dir.join("wakeup");
                if reject_if_symlink(&power_dir).is_ok() && reject_if_symlink(&pw_path).is_ok() {
                    if let Ok(cur_raw) = sysfs.read(&pw_path) {
                        let cur = cur_raw.trim();
                        if is_allowed_wakeup_device(&dir, &devices_root, sysfs) {
                            if cur == "disabled" {
                                if sysfs.write(&pw_path, "enabled\n").is_ok() {
                                    result.enabled += 1;
                                } else {
                                    result.failed += 1;
                                }
                            }
                        } else if cur == "enabled" {
                            if sysfs.write(&pw_path, "disabled\n").is_ok() {
                                result.disabled += 1;
                            } else {
                                result.failed += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    const ALLOWED_ACPI_WAKEUP_DEVICES: &[&str] =
        &["LID", "LID0", "LID1", "PS2K", "KBC", "KBC0", "KBD", "KBD0"];

    let acpi_dir = proc_dir.join("acpi");
    let acpi_wakeup = proc_dir.join("acpi/wakeup");
    if reject_if_symlink(proc_dir).is_ok()
        && reject_if_symlink(&acpi_dir).is_ok()
        && reject_if_symlink(&acpi_wakeup).is_ok()
    {
        if let Ok(content) = sysfs.read(&acpi_wakeup) {
            let mut toggled: HashSet<&str> = HashSet::new();
            for (idx, line) in content.lines().enumerate() {
                if idx == 0 && line.trim_start().starts_with("Device") {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let Some(dev) = parts.next() else {
                    continue;
                };
                let Some(_sstate) = parts.next() else {
                    continue;
                };
                let Some(status) = parts.next() else {
                    continue;
                };
                if dev == "Device"
                    || ALLOWED_ACPI_WAKEUP_DEVICES.contains(&dev)
                    || !status.starts_with("*enabled")
                {
                    continue;
                }
                if !toggled.insert(dev) {
                    continue;
                }
                if sysfs.write(&acpi_wakeup, &format!("{dev}\n")).is_ok() {
                    result.disabled += 1;
                } else {
                    result.failed += 1;
                }
            }
        }
    }

    result
}
