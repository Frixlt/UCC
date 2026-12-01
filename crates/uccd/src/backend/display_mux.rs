// SPDX-License-Identifier: GPL-3.0-or-later

//! Display backlight, brightness control, Fn-Lock discovery, DRM/PRIME, and Display MUX (`ISSUE-19`, `ISSUE-21`).

use super::LiveUccdBackend;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const BACKLIGHT_RAMP_MAX_WAIT_MS: usize = 250;
const BACKLIGHT_RAMP_POLL_STEP: Duration = Duration::from_millis(5);
const BACKLIGHT_RAMP_MAX_STEP: Duration = Duration::from_millis(40);
const PRIME_SELECT_TIMEOUT: Duration = Duration::from_secs(2);
const EMPTY_DISPLAY_MODES_JSON: &str = r#"{"activeMode":{"refreshRates":[],"xResolution":0,"yResolution":0},"displayModes":[],"displayName":""}"#;

impl LiveUccdBackend {
    pub(super) fn is_backlight_internal_connector(name: &str) -> bool {
        name.contains("-eDP-") || name.contains("-LVDS-") || name.contains("-DSI-")
    }

    pub(super) fn backlight_connector_score(&self, dir: &Path) -> i32 {
        let status = self.sysfs.read(&dir.join("status")).unwrap_or_default();
        let enabled = self.sysfs.read(&dir.join("enabled")).unwrap_or_default();
        if status.trim() == "disconnected" || enabled.trim() == "disabled" {
            return -1;
        }
        if enabled.trim() == "enabled" {
            return 300;
        }
        if status.trim() == "connected" {
            200
        } else {
            100
        }
    }

    pub(super) fn backlight_topology_score(&self, entry: &Path) -> i32 {
        let canonical = std::fs::canonicalize(entry).unwrap_or_else(|_| entry.to_path_buf());
        let mut cursor = canonical.as_path();
        loop {
            if let Some(name) = cursor.file_name().and_then(|n| n.to_str()) {
                if Self::is_backlight_internal_connector(name) {
                    return self.backlight_connector_score(cursor);
                }
            }
            let drm_sub = cursor.join("drm");
            if drm_sub.is_dir() {
                let mut best = -1;
                let mut found = false;
                if let Ok(cards) = std::fs::read_dir(&drm_sub) {
                    for card in cards.flatten() {
                        if !card.path().is_dir() {
                            continue;
                        }
                        if let Ok(conns) = std::fs::read_dir(card.path()) {
                            for conn in conns.flatten() {
                                if let Some(cname) = conn.file_name().to_str() {
                                    if Self::is_backlight_internal_connector(cname) {
                                        found = true;
                                        best =
                                            best.max(self.backlight_connector_score(&conn.path()));
                                    }
                                }
                            }
                        }
                    }
                }
                if found {
                    return best;
                }
                break;
            }
            let Some(parent) = cursor.parent() else {
                break;
            };
            cursor = parent;
        }
        100
    }

    /// Selects best backlight device using `DisplayBacklight.hpp` priority (DRM topology + `raw`>`platform`>`firmware`).
    /// Standard Linux `amdgpu_bl` is non-inverted, so `is_amdgpu` inversion is disabled.
    pub(super) fn discover_backlight_device(&self) -> Option<(PathBuf, i32, bool)> {
        let bl_dir = self.sys_root.join("sys/class/backlight");
        let Ok(mut entries) = self.sysfs.read_dir(&bl_dir) else {
            return None;
        };
        entries.sort();
        let mut best: Option<(i32, PathBuf, i32, bool)> = None;
        for entry in entries {
            let Ok(max_raw) = self.sysfs.read(&entry.join("max_brightness")) else {
                continue;
            };
            let Ok(max_val) = max_raw.trim().parse::<i32>() else {
                continue;
            };
            if max_val <= 0 || self.sysfs.read(&entry.join("brightness")).is_err() {
                continue;
            }
            let topo = self.backlight_topology_score(&entry);
            if topo < 0 {
                continue;
            }
            let kind = self.sysfs.read(&entry.join("type")).unwrap_or_default();
            let type_bonus = match kind.trim() {
                "raw" => 2,
                "platform" => 1,
                _ => 0,
            };
            let score = topo * 10 + type_bonus;
            let is_amdgpu = false;

            match best {
                Some((best_score, _, _, _)) if score <= best_score => {}
                _ => {
                    best = Some((score, entry, max_val, is_amdgpu));
                }
            }
        }
        best.map(|(_, path, max_val, is_amdgpu)| (path, max_val, is_amdgpu))
    }

    fn read_backlight_percent(&self, dev: &Path, max_val: i32, is_amdgpu: bool) -> i32 {
        let raw = self
            .sysfs
            .read(&dev.join("actual_brightness"))
            .or_else(|_| self.sysfs.read(&dev.join("brightness")))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        match raw {
            Some(v) if v >= 0 => {
                let adjusted = if is_amdgpu {
                    (max_val - v).clamp(0, max_val)
                } else {
                    v.clamp(0, max_val)
                };
                ((f64::from(adjusted) / f64::from(max_val)) * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as i32
            }
            _ => -1,
        }
    }

    pub(super) fn get_display_brightness_impl(&self) -> i32 {
        let Some((dev, max_val, is_amdgpu)) = self.discover_backlight_device() else {
            return -1;
        };
        self.read_backlight_percent(&dev, max_val, is_amdgpu)
    }

    pub(super) fn set_display_brightness_internal(&self, brightness: i32) -> bool {
        self.set_display_brightness_internal_checked(brightness, false)
    }

    pub(super) fn set_display_brightness_internal_checked(
        &self,
        brightness: i32,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        let aborted = || {
            if allow_during_shutdown_rollback {
                self.shutdown_wait_expired.load(Ordering::SeqCst)
            } else {
                self.write_aborted_by_shutdown()
            }
        };
        if !(0..=100).contains(&brightness) || aborted() {
            return false;
        }
        let Some((dev, max_val, is_amdgpu)) = self.discover_backlight_device() else {
            return false;
        };
        let brightness_path = dev.join("brightness");
        let prev_raw = self.sysfs.read(&brightness_path).ok();
        if aborted() {
            return false;
        }
        let mut raw = ((f64::from(brightness) / 100.0) * f64::from(max_val))
            .round()
            .clamp(0.0, f64::from(max_val)) as i32;
        if is_amdgpu {
            raw = (max_val - raw).clamp(0, max_val);
        }
        let actual_path = dev.join("actual_brightness");
        let mut has_actual = true;
        if prev_raw
            .as_deref()
            .and_then(|s| s.trim().parse::<i32>().ok())
            == Some(raw)
        {
            match self.sysfs.read(&actual_path) {
                Ok(s) => {
                    if s.trim().parse::<i32>().ok() == Some(raw) {
                        return true;
                    }
                }
                Err(_) => return true,
            }
        }
        self.brightness_write_seq.fetch_add(1, Ordering::SeqCst);
        let write_ok = self.sysfs.write(&brightness_path, &raw.to_string()).is_ok();
        self.brightness_write_seq.fetch_add(1, Ordering::SeqCst);
        if !write_ok {
            return false;
        }
        let raw_to_percent = |v: i32| -> i32 {
            let adjusted = if is_amdgpu {
                (max_val - v).clamp(0, max_val)
            } else {
                v.clamp(0, max_val)
            };
            ((f64::from(adjusted) / f64::from(max_val)) * 100.0)
                .round()
                .clamp(0.0, 100.0) as i32
        };
        let tol = ((100.0 / f64::from(max_val)).ceil() as i32).max(1);
        let deadline = Instant::now() + Duration::from_millis(BACKLIGHT_RAMP_MAX_WAIT_MS as u64);
        let mut step = BACKLIGHT_RAMP_POLL_STEP;
        loop {
            if aborted() {
                break;
            }
            let read_raw = if has_actual {
                match self.sysfs.read(&actual_path) {
                    Ok(s) => Some(s),
                    Err(_) => {
                        has_actual = false;
                        self.sysfs.read(&brightness_path).ok()
                    }
                }
            } else {
                self.sysfs.read(&brightness_path).ok()
            };
            let actual = match read_raw.and_then(|s| s.trim().parse::<i32>().ok()) {
                Some(v) if v >= 0 => raw_to_percent(v),
                _ => -1,
            };
            if aborted() {
                break;
            }
            if actual < 0 && !dev.exists() {
                break;
            }
            if actual >= 0 && (actual - brightness).abs() <= tol {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(step.min(remaining));
            step = (step * 2).min(BACKLIGHT_RAMP_MAX_STEP);
        }
        if !allow_during_shutdown_rollback && !self.shutdown_wait_expired.load(Ordering::SeqCst) {
            if let Some(prev) = prev_raw {
                self.brightness_write_seq.fetch_add(1, Ordering::SeqCst);
                let _ = self.sysfs.write(&brightness_path, prev.trim());
                self.brightness_write_seq.fetch_add(1, Ordering::SeqCst);
            }
        }
        false
    }

    pub(super) fn discover_fn_lock_path(&self) -> Option<PathBuf> {
        let base = self.sys_root.join("sys/devices/platform");
        for rel in [
            "tuxedo_keyboard/fn_lock",
            "uniwill/fn_lock",
            "clevo_acpi/fn_lock",
            "clevo_xsm_wmi/fn_lock",
        ] {
            let p = base.join(rel);
            if self.sysfs.exists(&p) {
                return Some(p);
            }
        }
        None
    }

    pub(super) fn parse_drm_mode_line(line: &str) -> Option<(i32, i32, Option<i32>)> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (res_part, hz) = if let Some((left, right)) = trimmed.split_once('@') {
            let hz_num = right
                .trim_end_matches(|c: char| !c.is_ascii_digit() && c != '.')
                .parse::<f64>()
                .ok()
                .map(|v| v.round() as i32)
                .filter(|&v| v > 0);
            (left, hz_num)
        } else {
            (trimmed, None)
        };
        let cleaned = res_part.trim_end_matches(['p', 'i', 'r']);
        let (w_str, h_str) = cleaned.split_once('x')?;
        let w = w_str.parse::<i32>().ok().filter(|&v| v > 0)?;
        let h = h_str.parse::<i32>().ok().filter(|&v| v > 0)?;
        Some((w, h, hz))
    }

    pub(super) fn get_display_modes_json_impl(&self) -> String {
        let drm_dir = self.sys_root.join("sys/class/drm");
        let Ok(mut entries) = self.sysfs.read_dir(&drm_dir) else {
            return EMPTY_DISPLAY_MODES_JSON.to_string();
        };
        entries.sort();

        let mut candidates: Vec<(bool, String, PathBuf)> = Vec::new();
        for entry in entries {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("card") {
                continue;
            }
            let Some((_, conn_name)) = name.split_once('-') else {
                continue;
            };
            let is_internal = conn_name.starts_with("eDP")
                || conn_name.starts_with("LVDS")
                || conn_name.starts_with("DSI");
            candidates.push((!is_internal, conn_name.to_string(), entry));
        }
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        for (_, display_name, entry) in candidates {
            let Ok(status) = self.sysfs.read(&entry.join("status")) else {
                continue;
            };
            if status.trim() != "connected" {
                continue;
            }
            let Ok(modes_raw) = self.sysfs.read(&entry.join("modes")) else {
                continue;
            };
            let mut order: Vec<(i32, i32)> = Vec::new();
            let mut grouped: BTreeMap<(i32, i32), Vec<i32>> = BTreeMap::new();
            for line in modes_raw.lines() {
                if let Some((w, h, hz_opt)) = Self::parse_drm_mode_line(line) {
                    let rates = grouped.entry((w, h)).or_insert_with(|| {
                        order.push((w, h));
                        Vec::new()
                    });
                    if let Some(hz) = hz_opt {
                        if !rates.contains(&hz) {
                            rates.push(hz);
                        }
                    }
                }
            }
            if order.is_empty() {
                continue;
            }
            let active = self
                .sysfs
                .read(&entry.join("mode"))
                .ok()
                .and_then(|m| Self::parse_drm_mode_line(&m));
            let active_json = match active {
                Some((aw, ah, Some(ahz))) => json!({
                    "xResolution": aw,
                    "yResolution": ah,
                    "refreshRates": [ahz],
                }),
                Some((aw, ah, None)) => json!({
                    "xResolution": aw,
                    "yResolution": ah,
                    "refreshRates": [],
                }),
                None => json!({
                    "xResolution": 0,
                    "yResolution": 0,
                    "refreshRates": [],
                }),
            };
            let display_modes: Vec<Value> = order
                .into_iter()
                .map(|(w, h)| {
                    let rates = grouped.remove(&(w, h)).unwrap_or_default();
                    json!({
                        "xResolution": w,
                        "yResolution": h,
                        "refreshRates": rates,
                    })
                })
                .collect();
            return json!({
                "displayName": display_name,
                "activeMode": active_json,
                "displayModes": display_modes,
            })
            .to_string();
        }
        EMPTY_DISPLAY_MODES_JSON.to_string()
    }

    pub(super) fn get_is_x11_impl(&self) -> bool {
        let sessions_dir = self.sys_root.join("run/systemd/sessions");
        if let Ok(mut entries) = self.sysfs.read_dir(&sessions_dir) {
            entries.sort();
            for entry in entries {
                if entry
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".ref"))
                {
                    continue;
                }
                let Ok(content) = self.sysfs.read(&entry) else {
                    continue;
                };
                let mut active = false;
                let mut session_type = None::<String>;
                for line in content.lines() {
                    let line = line.trim();
                    if let Some(val) = line.strip_prefix("ACTIVE=") {
                        active |= val.trim() == "1";
                    } else if let Some(val) = line.strip_prefix("STATE=") {
                        active |= val.trim() == "active";
                    } else if let Some(val) = line.strip_prefix("TYPE=") {
                        session_type = Some(val.trim().to_ascii_lowercase());
                    }
                }
                if active {
                    match session_type.as_deref() {
                        Some("x11") => return true,
                        Some("wayland") => return false,
                        _ => {}
                    }
                }
            }
        }

        let session = std::env::var("XDG_SESSION_TYPE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if session == "wayland" {
            return false;
        }
        if session == "x11" {
            return true;
        }
        std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some()
    }

    pub(super) fn is_safe_drm_port(port: &str) -> bool {
        !port.is_empty() && !port.contains("..") && !port.contains('/') && !port.contains('\\')
    }

    pub(super) fn configured_ycbcr_targets(&self) -> Vec<(i32, String)> {
        let ycbcr = self.read_rw(&self.settings).ycbcr420_workaround.clone();
        let Some(entries) = ycbcr else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (idx, entry) in entries.into_iter().enumerate() {
            let default_card = idx as i32;
            match entry {
                ucc_config::YCbCrWorkaroundEntry::Map(map) => {
                    for port in map.into_keys() {
                        out.push((default_card, port));
                    }
                }
                ucc_config::YCbCrWorkaroundEntry::Port { port, .. } => {
                    out.push((0, port));
                }
                ucc_config::YCbCrWorkaroundEntry::Card { card, ports } => {
                    for item in ports {
                        if let Some(p) = item.as_str() {
                            out.push((card, p.to_string()));
                        } else if let Some(obj) = item.as_object() {
                            if let Some(p) = obj.get("port").and_then(|v| v.as_str()) {
                                out.push((card, p.to_string()));
                            } else {
                                for k in obj.keys() {
                                    out.push((card, k.clone()));
                                }
                            }
                        }
                    }
                }
                ucc_config::YCbCrWorkaroundEntry::String(port) => {
                    out.push((0, port));
                }
            }
        }
        out
    }

    pub(super) fn get_force_yuv420_output_switch_available_impl(&self) -> bool {
        let targets = self.configured_ycbcr_targets();
        if !targets.is_empty() {
            return targets.into_iter().any(|(card, port)| {
                Self::is_safe_drm_port(&port)
                    && (self.sysfs.exists(&self.sys_root.join(format!(
                        "sys/kernel/debug/dri/{card}/{port}/force_yuv420_output"
                    ))) || self.sysfs.exists(&self.sys_root.join(format!(
                        "sys/class/drm/card{card}-{port}/force_yuv420_output"
                    ))))
            });
        }

        let dri_dir = self.sys_root.join("sys/kernel/debug/dri");
        if let Ok(cards) = self.sysfs.read_dir(&dri_dir) {
            for card_dir in cards {
                if let Ok(ports) = self.sysfs.read_dir(&card_dir) {
                    if ports
                        .into_iter()
                        .any(|port_dir| self.sysfs.exists(&port_dir.join("force_yuv420_output")))
                    {
                        return true;
                    }
                }
            }
        }

        let drm_dir = self.sys_root.join("sys/class/drm");
        let Ok(entries) = self.sysfs.read_dir(&drm_dir) else {
            return false;
        };
        entries
            .into_iter()
            .any(|entry| self.sysfs.exists(&entry.join("force_yuv420_output")))
    }

    pub(super) fn map_prime_token(token: &str) -> Option<String> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(match trimmed.to_ascii_lowercase().as_str() {
            "nvidia" | "on" => "dGPU".to_string(),
            "intel" | "off" => "iGPU".to_string(),
            "on-demand" => "on-demand".to_string(),
            _ => "off".to_string(),
        })
    }

    pub(super) fn get_mux_state_json_impl(&self) -> String {
        let supports_dds = self.mux_supports_dds;
        let supported_modes: &[&str] = if supports_dds {
            &["dynamic", "dgpu_only", "igpu_only", "mshybrid"]
        } else {
            &["dgpu_only", "igpu_only", "mshybrid"]
        };
        let writable = !ucc_config::is_read_only_preview()
            && !self.is_vendor_unsupported()
            && self.platform.is_available();
        match self.platform.read_mux_state() {
            Ok(mux) => serde_json::json!({
                "available": true,
                "activeGpu": mux.active_gpu.as_str(),
                "bootMode": mux.boot_mode.as_str(),
                "supportsDds": supports_dds,
                "writable": writable,
                "firmwareManaged": false,
                "supportedModes": supported_modes,
            })
            .to_string(),
            Err(_) => serde_json::json!({
                "available": false,
                "supportsDds": supports_dds,
                "writable": false,
                "firmwareManaged": false,
                "supportedModes": [],
            })
            .to_string(),
        }
    }

    pub(super) fn set_mux_boot_mode_impl(&self, mode: &str) -> bool {
        if ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || self.write_aborted_by_shutdown()
        {
            return false;
        }
        let parsed = match mode.trim().to_ascii_lowercase().as_str() {
            "dynamic" => {
                if !self.mux_supports_dds {
                    tracing::warn!("Rejecting MUX boot mode 'dynamic' on non-DDS chassis");
                    return false;
                }
                ucc_hardware::MuxBootMode::Dynamic
            }
            "dgpu_only" => ucc_hardware::MuxBootMode::DgpuOnly,
            "igpu_only" => ucc_hardware::MuxBootMode::IgpuOnly,
            "mshybrid" => ucc_hardware::MuxBootMode::MsHybrid,
            _ => return false,
        };
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if self.write_aborted_by_shutdown() {
            return false;
        }
        match self.platform.set_mux_boot_mode(parsed) {
            Ok(()) => {
                *self.lock_mutex(&self.prime_state_cache) = None;
                true
            }
            Err(err) => {
                tracing::warn!(mode = %mode.trim(), error = %err, "Failed to set MUX boot mode");
                false
            }
        }
    }

    pub(super) fn get_prime_state_impl(&self) -> String {
        const PRIME_STATE_CACHE_TTL: Duration = Duration::from_secs(10);
        {
            let cache = self.lock_mutex(&self.prime_state_cache);
            if let Some((cached_at, ref val)) = *cache {
                if cached_at.elapsed() < PRIME_STATE_CACHE_TTL {
                    return val.clone();
                }
            }
        }
        let prime_cmd = if self.sys_root == Path::new("/") {
            [
                PathBuf::from("/usr/bin/prime-select"),
                PathBuf::from("/sbin/prime-select"),
            ]
            .into_iter()
            .find(|p| p.is_file())
        } else {
            [
                self.sys_root.join("usr/bin/prime-select"),
                self.sys_root.join("sbin/prime-select"),
                self.sys_root.join("bin/prime-select"),
            ]
            .into_iter()
            .find(|p| p.is_file())
        };
        if let Some(cmd) = prime_cmd {
            if let Ok(mut child) = std::process::Command::new(cmd)
                .arg("query")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                let deadline = Instant::now() + PRIME_SELECT_TIMEOUT;
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => {
                            if let Ok(output) = child.wait_with_output() {
                                if output.status.success() {
                                    let stdout = String::from_utf8_lossy(&output.stdout);
                                    if let Some(mapped) = Self::map_prime_token(&stdout) {
                                        *self.lock_mutex(&self.prime_state_cache) =
                                            Some((Instant::now(), mapped.clone()));
                                        return mapped;
                                    }
                                }
                            }
                            break;
                        }
                        Ok(None) => {
                            if Instant::now() >= deadline {
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        let prime_file = self.sys_root.join("etc/prime-discrete");
        let (result, should_cache) = if let Ok(raw) = self.sysfs.read(&prime_file) {
            (
                Self::map_prime_token(&raw).unwrap_or_else(|| "-1".to_string()),
                // Keep non-root mock sysfs `/etc/prime-discrete` uncached so tests that mutate
                // `etc/prime-discrete` between consecutive calls observe live changes.
                self.sys_root == Path::new("/"),
            )
        } else {
            ("-1".to_string(), true)
        };
        if should_cache {
            *self.lock_mutex(&self.prime_state_cache) = Some((Instant::now(), result.clone()));
        }
        result
    }
}
