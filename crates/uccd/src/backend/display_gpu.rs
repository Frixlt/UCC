// SPDX-License-Identifier: GPL-3.0-or-later

//! Display backlight/DRM/PRIME/charging, GPU PCI discovery, cached SystemInfo, and NVIDIA cTGP (`ISSUE-08`, `ISSUE-19`, `ISSUE-21`, `ISSUE-23`, `ISSUE-24`).

use super::LiveUccdBackend;
use super::{ChargingFieldInFlightGuard, ChargingFieldSeq};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use ucc_core::UccProfile;
use ucc_hardware::{classify_manufacturer, dgpu_to_legacy_json, igpu_to_legacy_json};

const BACKLIGHT_RAMP_MAX_WAIT_MS: usize = 250;
const BACKLIGHT_RAMP_POLL_STEP: Duration = Duration::from_millis(5);
const BACKLIGHT_RAMP_MAX_STEP: Duration = Duration::from_millis(40);
const PRIME_SELECT_TIMEOUT: Duration = Duration::from_secs(2);
const EMPTY_DISPLAY_MODES_JSON: &str = r#"{"activeMode":{"refreshRates":[],"xResolution":0,"yResolution":0},"displayModes":[],"displayName":""}"#;

#[derive(Debug, Clone, Copy)]
enum InFlightChargingBaselineKind {
    StartThreshold,
    EndThreshold,
    ChargeType,
    ChargingProfile,
    ChargingPriority,
}

struct InFlightChargingBaselineGuard<'a> {
    backend: &'a LiveUccdBackend,
    kind: InFlightChargingBaselineKind,
    seq: u64,
}

impl Drop for InFlightChargingBaselineGuard<'_> {
    fn drop(&mut self) {
        let mut baselines = self
            .backend
            .lock_mutex(&self.backend.in_flight_charging_baselines);
        match self.kind {
            InFlightChargingBaselineKind::StartThreshold => {
                baselines.start_threshold.retain(|(s, _)| *s != self.seq);
            }
            InFlightChargingBaselineKind::EndThreshold => {
                baselines.end_threshold.retain(|(s, _)| *s != self.seq);
            }
            InFlightChargingBaselineKind::ChargeType => {
                baselines.charge_type.retain(|(s, _)| *s != self.seq);
            }
            InFlightChargingBaselineKind::ChargingProfile => {
                baselines.charging_profile.retain(|(s, _)| *s != self.seq);
            }
            InFlightChargingBaselineKind::ChargingPriority => {
                baselines.charging_priority.retain(|(s, _)| *s != self.seq);
            }
        }
        drop(baselines);
        self.backend
            .charging_write_seq
            .fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ChargingTokenKind {
    ChargeType,
    ChargingProfile,
    ChargingPriority,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ChargingRollback {
    bat_dir: Option<PathBuf>,
    prev_start: Option<String>,
    wrote_start: bool,
    prev_end: Option<String>,
    wrote_end: bool,
    prev_type: Option<String>,
    wrote_type: bool,
    profile_path: Option<PathBuf>,
    prev_profile: Option<String>,
    wrote_profile: bool,
    priority_path: Option<PathBuf>,
    prev_priority: Option<String>,
    wrote_priority: bool,
    start_op_seq: Option<u64>,
    end_op_seq: Option<u64>,
    type_op_seq: Option<u64>,
    profile_op_seq: Option<u64>,
    priority_op_seq: Option<u64>,
}

impl ChargingRollback {
    /// Merges a later Phase 3 rollback into an earlier Phase 2d rollback, preserving
    /// original baseline values and `wrote_*` flags for fields already written earlier.
    pub(crate) fn merge_from(&mut self, later: ChargingRollback) {
        if self.bat_dir.is_none() {
            self.bat_dir = later.bat_dir;
        }
        if !self.wrote_start && later.wrote_start {
            self.wrote_start = true;
            self.prev_start = later.prev_start;
        }
        if !self.wrote_end && later.wrote_end {
            self.wrote_end = true;
            self.prev_end = later.prev_end;
        }
        if !self.wrote_type && later.wrote_type {
            self.wrote_type = true;
            self.prev_type = later.prev_type;
        }
        if !self.wrote_profile && later.wrote_profile {
            self.wrote_profile = true;
            self.profile_path = later.profile_path;
            self.prev_profile = later.prev_profile;
        }
        if !self.wrote_priority && later.wrote_priority {
            self.wrote_priority = true;
            self.priority_path = later.priority_path;
            self.prev_priority = later.prev_priority;
        }
        self.start_op_seq = later.start_op_seq.or(self.start_op_seq);
        self.end_op_seq = later.end_op_seq.or(self.end_op_seq);
        self.type_op_seq = later.type_op_seq.or(self.type_op_seq);
        self.profile_op_seq = later.profile_op_seq.or(self.profile_op_seq);
        self.priority_op_seq = later.priority_op_seq.or(self.priority_op_seq);
    }

    pub(super) fn committed_op_seqs(&self) -> super::CommittedChargingOpSeqs {
        super::CommittedChargingOpSeqs {
            start: self.start_op_seq.unwrap_or(0),
            end: self.end_op_seq.unwrap_or(0),
            charge_type: self.type_op_seq.unwrap_or(0),
            profile: self.profile_op_seq.unwrap_or(0),
            priority: self.priority_op_seq.unwrap_or(0),
        }
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct ChargingSkipMask {
    pub(super) start: bool,
    pub(super) end: bool,
    pub(super) charge_type: bool,
    pub(super) profile: bool,
    pub(super) priority: bool,
}

impl LiveUccdBackend {
    pub(super) fn read_dmi_field(&self, field: &str) -> String {
        self.sysfs
            .read(&self.sys_root.join("sys/class/dmi/id").join(field))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    pub(super) fn read_cpu_model(&self) -> String {
        let raw = self
            .sysfs
            .read(&self.sys_root.join("proc/cpuinfo"))
            .or_else(|_| std::fs::read_to_string("/proc/cpuinfo"));
        let Ok(raw) = raw else {
            return String::new();
        };
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("model name") {
                if let Some((_, val)) = rest.split_once(':') {
                    return val.trim().to_string();
                }
            }
        }
        String::new()
    }

    pub(super) fn parse_pci_hex(raw: &str) -> Option<u32> {
        let trimmed = raw.trim();
        let hex = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        u32::from_str_radix(hex, 16).ok()
    }

    pub(super) fn decode_pci_name(raw: &str, vendor: u32) -> String {
        let base = if let Some(start) = raw.find('[') {
            if let Some(end_rel) = raw[start + 1..].find(']') {
                let bracketed = raw[start + 1..start + 1 + end_rel].trim();
                if !bracketed.is_empty() {
                    bracketed
                } else {
                    raw.trim()
                }
            } else {
                raw.trim()
            }
        } else {
            raw.trim()
        };
        let lower = base.to_ascii_lowercase();
        match vendor {
            0x10de if !lower.contains("nvidia") => format!("NVIDIA {base}"),
            0x1002 if !lower.contains("amd") => format!("AMD {base}"),
            0x8086 if !lower.contains("intel") => format!("Intel {base}"),
            _ => base.to_string(),
        }
        .trim()
        .to_string()
    }

    pub(super) fn lookup_pci_ids_in_text(text: &str, vendor: u32, device: u32) -> Option<String> {
        let target_vendor = format!("{vendor:04x}");
        let target_device = format!("{device:04x}");
        let mut in_vendor = false;
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if !line.starts_with('\t') {
                if in_vendor {
                    break;
                }
                let mut parts = line.splitn(2, char::is_whitespace);
                let vid = parts.next().unwrap_or_default().trim();
                if vid.eq_ignore_ascii_case(&target_vendor) {
                    in_vendor = true;
                }
            } else if in_vendor && !line.starts_with("\t\t") {
                let stripped = line.trim_start_matches('\t');
                let mut parts = stripped.splitn(2, char::is_whitespace);
                let did = parts.next().unwrap_or_default().trim();
                if did.eq_ignore_ascii_case(&target_device) {
                    if let Some(name) = parts.next() {
                        let trimmed = name.trim();
                        if !trimmed.is_empty() {
                            return Some(trimmed.to_string());
                        }
                    }
                }
            }
        }
        None
    }

    fn lookup_pci_ids_in_file(path: &str, vendor: u32, device: u32) -> Option<String> {
        use std::io::BufRead as _;
        let file = std::fs::File::open(path).ok()?;
        let mut reader = std::io::BufReader::new(file);
        let target_vendor = format!("{vendor:04x}");
        let target_device = format!("{device:04x}");
        let mut in_vendor = false;
        let mut buf = Vec::new();
        while reader.read_until(b'\n', &mut buf).ok()? > 0 {
            let line = String::from_utf8_lossy(&buf);
            let trimmed_line = line.trim_end_matches(['\r', '\n']);
            if !trimmed_line.is_empty() && !trimmed_line.starts_with('#') {
                if trimmed_line.starts_with("C ") {
                    break;
                }
                if !trimmed_line.starts_with('\t') {
                    if in_vendor {
                        break;
                    }
                    let vid = trimmed_line.split_whitespace().next().unwrap_or_default();
                    if vid.eq_ignore_ascii_case(&target_vendor) {
                        in_vendor = true;
                    }
                } else if in_vendor && !trimmed_line.starts_with("\t\t") {
                    let stripped = trimmed_line.trim_start_matches('\t');
                    let mut parts = stripped.splitn(2, char::is_whitespace);
                    let did = parts.next().unwrap_or_default().trim();
                    if did.eq_ignore_ascii_case(&target_device) {
                        if let Some(name) = parts.next() {
                            let trimmed = name.trim();
                            if !trimmed.is_empty() {
                                return Some(trimmed.to_string());
                            }
                        }
                    }
                }
            }
            buf.clear();
        }
        None
    }

    pub(super) fn lookup_pci_ids(&self, vendor: u32, device: u32) -> Option<String> {
        if self.sys_root != Path::new("/") {
            for rel in [
                "usr/share/hwdata/pci.ids",
                "usr/share/misc/pci.ids",
                "usr/share/pci.ids",
            ] {
                let candidate = self.sys_root.join(rel);
                if let Ok(content) = self.sysfs.read(&candidate) {
                    if let Some(found) = Self::lookup_pci_ids_in_text(&content, vendor, device) {
                        return Some(found);
                    }
                }
            }
        }
        for host in [
            "/usr/share/hwdata/pci.ids",
            "/usr/share/misc/pci.ids",
            "/usr/share/pci.ids",
        ] {
            if let Some(found) = Self::lookup_pci_ids_in_file(host, vendor, device) {
                return Some(found);
            }
        }
        None
    }

    pub(super) fn read_pci_gpu_product_name(&self, dev_dir: &Path) -> Option<String> {
        if let Ok(raw) = self.sysfs.read(&dev_dir.join("product_name")) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Ok(mut cards) = self.sysfs.read_dir(&dev_dir.join("drm")) {
            cards.sort();
            for card in cards {
                if card
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("card"))
                {
                    if let Ok(raw) = self.sysfs.read(&card.join("device/product_name")) {
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() {
                            return Some(trimmed.to_string());
                        }
                    }
                }
            }
        }
        None
    }

    pub(super) fn read_nvidia_gpu_information_model(&self, bdf: &str) -> Option<String> {
        let info_path = self
            .sys_root
            .join("proc/driver/nvidia/gpus")
            .join(bdf)
            .join("information");
        let raw = self.sysfs.read(&info_path).ok()?;
        for line in raw.lines() {
            if let Some(rest) = line.trim_start().strip_prefix("Model:") {
                let model = rest.trim();
                if !model.is_empty() {
                    return Some(model.to_string());
                }
            }
        }
        None
    }

    pub(super) fn detect_pci_gpus(&self) -> (String, String) {
        let pci_dir = self.sys_root.join("sys/bus/pci/devices");
        let Ok(mut entries) = self.sysfs.read_dir(&pci_dir) else {
            return (String::new(), String::new());
        };
        entries.sort();
        let mut igpu_model = String::new();
        let mut dgpu_model = String::new();

        for entry in entries {
            let Some(class) = self
                .sysfs
                .read(&entry.join("class"))
                .ok()
                .and_then(|s| Self::parse_pci_hex(&s))
            else {
                continue;
            };
            let base_class = class & 0xFFFF00;
            if base_class != 0x030000 && base_class != 0x030200 {
                continue;
            }
            let Some(vendor) = self
                .sysfs
                .read(&entry.join("vendor"))
                .ok()
                .and_then(|s| Self::parse_pci_hex(&s))
            else {
                continue;
            };
            let device = self
                .sysfs
                .read(&entry.join("device"))
                .ok()
                .and_then(|s| Self::parse_pci_hex(&s))
                .unwrap_or(0);
            let bdf = entry
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let bus = bdf
                .split(':')
                .nth(1)
                .and_then(|b| u32::from_str_radix(b, 16).ok())
                .unwrap_or(0);

            let is_active = self
                .sysfs
                .read(&entry.join("power/runtime_status"))
                .is_ok_and(|s| s.trim() == "active");

            let model = self
                .sysfs
                .read(&entry.join("label"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| self.read_pci_gpu_product_name(&entry))
                .or_else(|| {
                    if vendor == 0x10de && is_active {
                        self.read_nvidia_gpu_information_model(&bdf)
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    self.lookup_pci_ids(vendor, device)
                        .map(|raw| Self::decode_pci_name(&raw, vendor))
                })
                .unwrap_or_else(|| match vendor {
                    0x10de => "NVIDIA GPU".to_string(),
                    0x1002 => "AMD GPU".to_string(),
                    0x8086 => "Intel GPU".to_string(),
                    _ => "Unknown GPU".to_string(),
                });

            let is_boot_vga = self
                .sysfs
                .read(&entry.join("boot_vga"))
                .is_ok_and(|s| s.trim() == "1");
            let is_igpu = match vendor {
                0x8086 => bus == 0,
                0x1002 => bus == 0 || (is_boot_vga && base_class == 0x030000),
                _ => false,
            };
            if is_igpu {
                if igpu_model.is_empty() {
                    igpu_model = model;
                }
            } else if dgpu_model.is_empty() {
                dgpu_model = model;
            }
        }
        (igpu_model, dgpu_model)
    }

    pub(super) fn get_system_info_json_impl(&self) -> String {
        let (
            sys_vendor,
            board_vendor,
            board_name,
            product_sku,
            manufacturer,
            cpu_model,
            pci_igpu,
            pci_dgpu,
        ) = {
            let mut cache = self.lock_mutex(&self.cached_system_info);
            if let Some(ref c) = *cache {
                c.clone()
            } else {
                let sv = self.read_dmi_field("sys_vendor");
                let bv = self.read_dmi_field("board_vendor");
                let bn = self.read_dmi_field("board_name");
                let sku = self.read_dmi_field("product_sku");
                let mfg = classify_manufacturer(&sv, &bv);
                let cpu = self.read_cpu_model();
                let (igpu, dgpu) = self.detect_pci_gpus();
                let tuple = (sv, bv, bn, sku, mfg, cpu, igpu, dgpu);
                *cache = Some(tuple.clone());
                tuple
            }
        };

        let latest = if pci_dgpu.is_empty() || pci_igpu.is_empty() {
            self.read_rw(&self.latest_telemetry).clone()
        } else {
            None
        };
        let dgpu_model = if !pci_dgpu.is_empty() {
            pci_dgpu
        } else {
            latest
                .as_ref()
                .and_then(|s| s.dgpu.as_ref())
                .map(|d| d.vendor.as_str().to_string())
                .filter(|v| v != "unknown")
                .unwrap_or_default()
        };
        let igpu_model = if !pci_igpu.is_empty() {
            pci_igpu
        } else {
            latest
                .as_ref()
                .and_then(|s| s.igpu.as_ref())
                .map(|g| g.vendor.as_str().to_string())
                .filter(|v| v != "unknown")
                .unwrap_or_default()
        };
        let laptop_model = self.get_device_name_impl();
        let mut payload = json!({
            "cpuModel": cpu_model,
            "iGpuModel": igpu_model,
            "dGpuModel": dgpu_model,
            "manufacturer": format!("{manufacturer:?}").to_lowercase(),
            "laptopModel": laptop_model,
            "productSKU": product_sku,
            "boardName": board_name,
            "boardVendor": board_vendor,
            "sysVendor": sys_vendor,
            "deviceName": laptop_model,
            "vendor": self.capabilities.device.vendor.as_str(),
            "platformBackend": self.platform_backend_name(),
            "waterCoolerSupported": self.capabilities.device.water_cooler_supported,
            "ctgpSupported": self.capabilities.device.ctgp_supported,
            "hwpDynamicBoostSupported": self.capabilities.device.hwp_dynamic_boost_supported,
            "fansMinSpeed": self.capabilities.device.fans_min_speed,
            "fansOffAvailable": self.capabilities.device.fans_off_available,
            "tdpChannels": self.capabilities.tdp_channels,
            "perfProfilesAvailable": self.capabilities.perf_profiles_available,
        });
        if let Some(obj) = payload.as_object_mut() {
            let tcc_offset_res = self.platform.read_tcc_offset();
            let tcc_supported = !matches!(
                tcc_offset_res,
                Err(ucc_hardware::PlatformError::Unsupported(_)
                    | ucc_hardware::PlatformError::Unavailable)
            );
            obj.insert("tccSupported".to_string(), json!(tcc_supported));
            if tcc_supported {
                obj.insert("tccMinC".to_string(), json!(80));
                obj.insert("tccMaxC".to_string(), json!(105));
            }
            if let Ok(off) = tcc_offset_res {
                obj.insert("tccOffset".to_string(), json!(i32::from(off)));
                obj.insert(
                    "tccLimitC".to_string(),
                    json!(i32::from(105u8.saturating_sub(off))),
                );
            }
            let cached_rpms = self.read_rw(&self.latest_fan_rpms).clone();
            let rpms = if cached_rpms.is_empty() {
                self.sample_fan_rpms(self.capabilities.device.number_of_fans)
            } else {
                cached_rpms
            };
            if rpms.iter().any(Option::is_some) {
                obj.insert("realRpm".to_string(), json!(rpms));
            }
            if let Ok(mux) = self.platform.read_mux_state() {
                obj.insert(
                    "mux".to_string(),
                    json!({
                        "supported": true,
                        "activeGpu": mux.active_gpu.as_str(),
                        "bootMode": mux.boot_mode.as_str(),
                    }),
                );
            }
        }
        payload.to_string()
    }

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

    pub(super) fn charging_profile_paths(&self) -> Option<(PathBuf, PathBuf)> {
        let base = self
            .sys_root
            .join("sys/devices/platform/tuxedo_keyboard/charging_profile");
        let avail = base.join("charging_profiles_available");
        let current = base.join("charging_profile");
        if self.sysfs.exists(&avail) && self.sysfs.exists(&current) {
            Some((avail, current))
        } else {
            None
        }
    }

    pub(super) fn charging_priority_paths(&self) -> Option<(PathBuf, PathBuf)> {
        let base = self
            .sys_root
            .join("sys/devices/platform/tuxedo_keyboard/charging_priority");
        for (avail_name, cur_name) in [
            ("charging_prios_available", "charging_prio"),
            ("charging_priorities_available", "charging_priority"),
        ] {
            let avail = base.join(avail_name);
            let current = base.join(cur_name);
            if self.sysfs.exists(&avail) && self.sysfs.exists(&current) {
                return Some((avail, current));
            }
        }
        None
    }

    pub(super) fn nvidia_ctgp_sysfs_path(&self) -> Option<PathBuf> {
        for rel in [
            "sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset",
            "sys/devices/platform/tuxedo_nvidia_ctgp/ctgp_offset",
        ] {
            let p = self.sys_root.join(rel);
            if self.sysfs.exists(&p) {
                return Some(p);
            }
        }
        None
    }

    pub(super) fn discover_battery_dir(&self) -> Option<PathBuf> {
        let ps_dir = self.sys_root.join("sys/class/power_supply");
        let Ok(mut entries) = self.sysfs.read_dir(&ps_dir) else {
            return None;
        };
        entries.sort();
        let mut fallback: Option<PathBuf> = None;
        for entry in entries {
            let is_device_scope = self
                .sysfs
                .read(&entry.join("scope"))
                .is_ok_and(|s| s.trim().eq_ignore_ascii_case("device"));
            if is_device_scope {
                continue;
            }
            if entry
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("BAT"))
            {
                return Some(entry);
            }
            if fallback.is_none()
                && self
                    .sysfs
                    .read(&entry.join("type"))
                    .is_ok_and(|t| t.trim() == "Battery")
            {
                fallback = Some(entry);
            }
        }
        fallback
    }

    pub(super) fn write_charging_u8_checked(
        &self,
        path: &Path,
        val: u8,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        let aborted = if allow_during_shutdown_rollback {
            self.shutdown_wait_expired.load(Ordering::SeqCst)
        } else {
            self.write_aborted_by_shutdown()
        };
        if aborted {
            return false;
        }
        self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
        let res = self.sysfs.write(path, &val.to_string());
        self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
        if res.is_err() {
            return false;
        }
        matches!(
            self.sysfs.read(path).ok().and_then(|s| s.trim().parse::<u8>().ok()),
            Some(actual) if actual == val
        )
    }

    pub(super) fn parse_active_charging_token(raw: &str) -> Option<&str> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(tok) = trimmed
            .split_whitespace()
            .find(|t| t.starts_with('[') && t.ends_with(']') && t.len() >= 2)
        {
            return Some(&tok[1..tok.len() - 1]);
        }
        if !trimmed.contains(char::is_whitespace) {
            return Some(trimmed);
        }
        None
    }

    pub(super) fn active_bracket_token(&self, path: &Path) -> Option<String> {
        let raw = self.sysfs.read(path).ok()?;
        Self::parse_active_charging_token(&raw).map(str::to_string)
    }

    pub(super) fn write_charging_token_checked(
        &self,
        path: &Path,
        token: &str,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        let aborted = if allow_during_shutdown_rollback {
            self.shutdown_wait_expired.load(Ordering::SeqCst)
        } else {
            self.write_aborted_by_shutdown()
        };
        if aborted {
            return false;
        }
        let target = token.trim();
        self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
        let res = self.sysfs.write(path, target);
        self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
        if res.is_err() {
            return false;
        }
        let Ok(raw) = self.sysfs.read(path) else {
            return false;
        };
        Self::parse_active_charging_token(&raw) == Some(target)
    }

    pub(super) fn restore_charging_rollback(
        &self,
        rb: &ChargingRollback,
        start_epoch: Option<u64>,
    ) -> bool {
        let superseded =
            || start_epoch.is_some_and(|e| self.profile_commit_epoch.load(Ordering::SeqCst) != e);
        if self.shutdown_wait_expired.load(Ordering::SeqCst) || superseded() {
            return false;
        }
        let committed = self.lock_mutex(&self.charging_commit_state).clone();
        let mut ok = true;
        if let Some(ref bat) = rb.bat_dir {
            let start_path = bat.join("charge_control_start_threshold");
            let end_path = bat.join("charge_control_end_threshold");
            let prev_start_u8 = committed.start_threshold.or_else(|| {
                rb.prev_start
                    .as_deref()
                    .and_then(|s| s.trim().parse::<u8>().ok())
            });
            let prev_end_u8 = committed.end_threshold.or_else(|| {
                rb.prev_end
                    .as_deref()
                    .and_then(|s| s.trim().parse::<u8>().ok())
            });
            let cur_end = self
                .sysfs
                .read(&end_path)
                .ok()
                .and_then(|s| s.trim().parse::<u8>().ok());
            let restore_end_first =
                matches!((prev_start_u8, cur_end), (Some(ps), Some(ce)) if ps >= ce);

            if restore_end_first {
                if rb.wrote_end {
                    if let Some(val) = prev_end_u8 {
                        if !self.write_charging_u8_checked(&end_path, val, true) {
                            ok = false;
                        }
                    }
                }
                if rb.wrote_start && !superseded() {
                    if let Some(val) = prev_start_u8 {
                        if !self.write_charging_u8_checked(&start_path, val, true) {
                            ok = false;
                        }
                    }
                }
            } else {
                if rb.wrote_start {
                    if let Some(val) = prev_start_u8 {
                        if !self.write_charging_u8_checked(&start_path, val, true) {
                            ok = false;
                        }
                    }
                }
                if rb.wrote_end && !superseded() {
                    if let Some(val) = prev_end_u8 {
                        if !self.write_charging_u8_checked(&end_path, val, true) {
                            ok = false;
                        }
                    }
                }
            }

            if rb.wrote_type && !superseded() {
                if let Some(prev_ct) = committed.charge_type.as_deref().or(rb.prev_type.as_deref())
                {
                    if !self.write_charging_token_checked(&bat.join("charge_type"), prev_ct, true) {
                        ok = false;
                    }
                }
            }
        }
        if rb.wrote_profile && !superseded() {
            let prev_prof = committed
                .charging_profile
                .as_deref()
                .or(rb.prev_profile.as_deref());
            if let (Some(ref p), Some(prev)) = (&rb.profile_path, prev_prof) {
                if !self.write_charging_token_checked(p, prev, true) {
                    ok = false;
                }
            } else if rb.profile_path.is_none() {
                if let Some(prev) = prev_prof {
                    if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                        ok = false;
                    } else {
                        self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                        let rb_ok = self.platform.set_charging_profile(prev).is_ok()
                            && self.platform.read_charging_profile().ok().as_deref() == Some(prev);
                        self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                        if !rb_ok {
                            ok = false;
                        }
                    }
                }
            }
        }
        if rb.wrote_priority && !superseded() {
            let prev_prio = committed
                .charging_priority
                .as_deref()
                .or(rb.prev_priority.as_deref());
            if let (Some(ref p), Some(prev)) = (&rb.priority_path, prev_prio) {
                if !self.write_charging_token_checked(p, prev, true) {
                    ok = false;
                }
            }
        }
        ok
    }

    /// Applies charging thresholds/type/profile/priority with readback verification and rollback on failure (`FULL-27-03`).
    pub(super) fn apply_charging_settings_checked(
        &self,
        profile: &UccProfile,
        _start_epoch: Option<u64>,
        tx_id: Option<u64>,
        skip: ChargingSkipMask,
    ) -> Result<ChargingRollback, Box<ChargingRollback>> {
        let tx_baseline_key = tx_id.map(|id| id | (1u64 << 63));
        let mut rb = ChargingRollback::default();
        if self.is_vendor_unsupported() || ucc_config::is_read_only_preview() {
            return Ok(rb);
        }
        let (cfg_start, cfg_end, cfg_type, cfg_prof, cfg_prio) = {
            let s = self.read_rw(&self.settings);
            if self.has_persisted_config.load(Ordering::Acquire) {
                (
                    s.charge_start_threshold,
                    s.charge_end_threshold,
                    s.charge_type.clone(),
                    s.charging_profile.clone(),
                    s.charging_priority.clone(),
                )
            } else {
                (None, None, None, None, None)
            }
        };
        let explicit_start = !skip.start && profile.charging.start_threshold.is_some();
        let explicit_end = !skip.end && profile.charging.end_threshold.is_some();
        let explicit_prof = !skip.profile && profile.charging.charging_profile.is_some();
        let explicit_prio = !skip.priority && profile.charging.charging_priority.is_some();

        let start = if skip.start {
            None
        } else {
            profile.charging.start_threshold.or(cfg_start)
        };
        let end = if skip.end {
            None
        } else {
            profile.charging.end_threshold.or(cfg_end)
        };
        let target_ct = if skip.charge_type {
            None
        } else {
            profile
                .charging
                .charge_type
                .as_ref()
                .map(|c| c.as_str().to_string())
                .or(cfg_type)
        };
        let target_prof = if skip.profile {
            None
        } else {
            profile
                .charging
                .charging_profile
                .as_deref()
                .or(cfg_prof.as_deref())
        };
        let target_prio = if skip.priority {
            None
        } else {
            profile
                .charging
                .charging_priority
                .as_deref()
                .or(cfg_prio.as_deref())
        };

        if let (Some(s), Some(e)) = (start, end) {
            if s >= e && (explicit_start || explicit_end) {
                return Err(Box::new(rb));
            }
        }

        let _start_in_flight = start.is_some().then(|| {
            let guard = ChargingFieldInFlightGuard::enter(&self.charging_op_seq.start_threshold);
            rb.start_op_seq = Some(
                self.charging_op_seq
                    .start_threshold
                    .seq
                    .fetch_add(1, Ordering::SeqCst)
                    + 1,
            );
            guard
        });
        let _end_in_flight = end.is_some().then(|| {
            let guard = ChargingFieldInFlightGuard::enter(&self.charging_op_seq.end_threshold);
            rb.end_op_seq = Some(
                self.charging_op_seq
                    .end_threshold
                    .seq
                    .fetch_add(1, Ordering::SeqCst)
                    + 1,
            );
            guard
        });
        let _type_in_flight = target_ct.is_some().then(|| {
            let guard = ChargingFieldInFlightGuard::enter(&self.charging_op_seq.charge_type);
            rb.type_op_seq = Some(
                self.charging_op_seq
                    .charge_type
                    .seq
                    .fetch_add(1, Ordering::SeqCst)
                    + 1,
            );
            guard
        });
        let _prof_in_flight = target_prof.is_some().then(|| {
            let guard = ChargingFieldInFlightGuard::enter(&self.charging_op_seq.charging_profile);
            rb.profile_op_seq = Some(
                self.charging_op_seq
                    .charging_profile
                    .seq
                    .fetch_add(1, Ordering::SeqCst)
                    + 1,
            );
            guard
        });
        let _prio_in_flight = target_prio.is_some().then(|| {
            let guard = ChargingFieldInFlightGuard::enter(&self.charging_op_seq.charging_priority);
            rb.priority_op_seq = Some(
                self.charging_op_seq
                    .charging_priority
                    .seq
                    .fetch_add(1, Ordering::SeqCst)
                    + 1,
            );
            guard
        });

        if start.is_some() || end.is_some() || target_ct.is_some() {
            if let Some(bat) = self.discover_battery_dir() {
                let start_path = bat.join("charge_control_start_threshold");
                let end_path = bat.join("charge_control_end_threshold");
                let ct_path = bat.join("charge_type");
                let has_start = self.sysfs.exists(&start_path);
                let has_end = self.sysfs.exists(&end_path);
                let has_ct = self.sysfs.exists(&ct_path);

                if (explicit_end && !has_end) || (explicit_start && !has_start) {
                    return Err(Box::new(rb));
                }

                rb.bat_dir = Some(bat.clone());
                let (inflight_start, live_start_raw) = if has_start {
                    self.snapshot_charging_u8_baseline(&start_path, true, tx_baseline_key)
                } else {
                    (None, None)
                };
                let (inflight_end, live_end_raw) = if has_end {
                    self.snapshot_charging_u8_baseline(&end_path, false, tx_baseline_key)
                } else {
                    (None, None)
                };
                let (inflight_type, live_type) = if has_ct {
                    self.snapshot_charging_token_baseline(
                        &ct_path,
                        ChargingTokenKind::ChargeType,
                        tx_baseline_key,
                    )
                } else {
                    (None, None)
                };
                let has_inflight_start = inflight_start.is_some();
                let has_inflight_end = inflight_end.is_some();
                let has_inflight_type = inflight_type.is_some();
                rb.prev_start = inflight_start.or_else(|| live_start_raw.clone());
                rb.prev_end = inflight_end.or_else(|| live_end_raw.clone());
                rb.prev_type = inflight_type.or_else(|| live_type.clone());

                let prev_start_u8 = live_start_raw
                    .as_deref()
                    .and_then(|s| s.trim().parse::<u8>().ok());
                let prev_end_u8 = live_end_raw
                    .as_deref()
                    .and_then(|s| s.trim().parse::<u8>().ok());

                // Refuse to write any node whose rollback baseline cannot be read (`DEEP-08`).
                if (start.is_some() && has_start && prev_start_u8.is_none())
                    || (end.is_some() && has_end && prev_end_u8.is_none())
                    || (start.is_some() && has_end && prev_end_u8.is_none())
                    || (target_ct.is_some() && has_ct && rb.prev_type.is_none())
                {
                    return Err(Box::new(rb));
                }

                let write_end_first =
                    matches!((start, prev_end_u8), (Some(s), Some(ce)) if s >= ce);

                let write_end_step = |rb: &mut ChargingRollback| -> Result<(), ()> {
                    if let Some(e) = end {
                        if has_end && (has_inflight_end || prev_end_u8 != Some(e)) {
                            if let (Some(key), Some(base)) = (
                                tx_baseline_key,
                                rb.prev_end
                                    .as_deref()
                                    .and_then(|s| s.trim().parse::<u8>().ok()),
                            ) {
                                let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                                if !b.end_threshold.iter().any(|(k, _)| *k == key) {
                                    let eff =
                                        b.end_threshold.first().map(|(_, v)| *v).unwrap_or(base);
                                    b.end_threshold.push((key, eff));
                                }
                                self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                            }
                            rb.wrote_end = true;
                            if !self.write_charging_u8_checked(&end_path, e, false) {
                                return Err(());
                            }
                        }
                    }
                    Ok(())
                };
                let write_start_step = |rb: &mut ChargingRollback| -> Result<(), ()> {
                    if let Some(s) = start {
                        if has_start
                            && end.is_none_or(|e| s < e)
                            && (has_inflight_start || prev_start_u8 != Some(s))
                        {
                            if let (Some(key), Some(base)) = (
                                tx_baseline_key,
                                rb.prev_start
                                    .as_deref()
                                    .and_then(|s| s.trim().parse::<u8>().ok()),
                            ) {
                                let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                                if !b.start_threshold.iter().any(|(k, _)| *k == key) {
                                    let eff =
                                        b.start_threshold.first().map(|(_, v)| *v).unwrap_or(base);
                                    b.start_threshold.push((key, eff));
                                }
                                self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                            }
                            rb.wrote_start = true;
                            if !self.write_charging_u8_checked(&start_path, s, false) {
                                return Err(());
                            }
                        }
                    }
                    Ok(())
                };

                let threshold_res = if write_end_first {
                    write_end_step(&mut rb).and_then(|()| write_start_step(&mut rb))
                } else {
                    write_start_step(&mut rb).and_then(|()| write_end_step(&mut rb))
                };
                if threshold_res.is_err() {
                    return Err(Box::new(rb));
                }

                if let Some(ct) = target_ct {
                    if has_ct && (has_inflight_type || live_type.as_deref() != Some(ct.trim())) {
                        if let (Some(key), Some(base)) = (tx_baseline_key, rb.prev_type.as_deref())
                        {
                            let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                            if !b.charge_type.iter().any(|(k, _)| *k == key) {
                                let eff = b
                                    .charge_type
                                    .first()
                                    .map(|(_, v)| v.clone())
                                    .unwrap_or_else(|| base.to_string());
                                b.charge_type.push((key, eff));
                            }
                            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                        }
                        rb.wrote_type = true;
                        if !self.write_charging_token_checked(&ct_path, &ct, false) {
                            return Err(Box::new(rb));
                        }
                    }
                }
            }
        }

        if let Some(prof_desc) = target_prof {
            let desc = prof_desc.trim();
            if let Some((avail_path, cur_path)) = self.charging_profile_paths() {
                let avail = self.read_whitespace_tokens(&avail_path);
                if avail.iter().any(|p| p == desc) {
                    rb.profile_path = Some(cur_path.clone());
                    let (inflight_prof, live_prof) = self.snapshot_charging_token_baseline(
                        &cur_path,
                        ChargingTokenKind::ChargingProfile,
                        tx_baseline_key,
                    );
                    let has_inflight_prof = inflight_prof.is_some();
                    rb.prev_profile = inflight_prof.or_else(|| live_prof.clone());
                    if live_prof.is_none() || rb.prev_profile.is_none() {
                        return Err(Box::new(rb));
                    }
                    if has_inflight_prof || live_prof.as_deref() != Some(desc) {
                        if let (Some(key), Some(base)) =
                            (tx_baseline_key, rb.prev_profile.as_deref())
                        {
                            let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                            if !b.charging_profile.iter().any(|(k, _)| *k == key) {
                                let eff = b
                                    .charging_profile
                                    .first()
                                    .map(|(_, v)| v.clone())
                                    .unwrap_or_else(|| base.to_string());
                                b.charging_profile.push((key, eff));
                            }
                            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                        }
                        rb.wrote_profile = true;
                        if !self.write_charging_token_checked(&cur_path, desc, false) {
                            return Err(Box::new(rb));
                        }
                    }
                } else if explicit_prof {
                    return Err(Box::new(rb));
                }
            } else {
                let avail = self.platform.charging_profiles_available();
                if !avail.is_empty() {
                    if avail.iter().any(|p| p == desc) {
                        let (inflight_prof, live_prof) =
                            self.snapshot_platform_charging_profile_baseline(tx_baseline_key);
                        let has_inflight_prof = inflight_prof.is_some();
                        rb.prev_profile = inflight_prof.or_else(|| live_prof.clone());
                        if live_prof.is_none() || rb.prev_profile.is_none() {
                            return Err(Box::new(rb));
                        }
                        if has_inflight_prof || live_prof.as_deref() != Some(desc) {
                            if self.write_aborted_by_shutdown() {
                                return Err(Box::new(rb));
                            }
                            if let (Some(key), Some(base)) =
                                (tx_baseline_key, rb.prev_profile.as_deref())
                            {
                                let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                                if !b.charging_profile.iter().any(|(k, _)| *k == key) {
                                    let eff = b
                                        .charging_profile
                                        .first()
                                        .map(|(_, v)| v.clone())
                                        .unwrap_or_else(|| base.to_string());
                                    b.charging_profile.push((key, eff));
                                }
                                self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                            }
                            rb.wrote_profile = true;
                            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                            let ok = self.platform.set_charging_profile(desc).is_ok()
                                && self.platform.read_charging_profile().ok().as_deref()
                                    == Some(desc);
                            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                            if !ok {
                                return Err(Box::new(rb));
                            }
                        }
                    } else if explicit_prof {
                        return Err(Box::new(rb));
                    }
                } else if explicit_prof {
                    return Err(Box::new(rb));
                }
            }
        }
        if let Some(prio_desc) = target_prio {
            let desc = prio_desc.trim();
            if let Some((avail_path, cur_path)) = self.charging_priority_paths() {
                let avail = self.read_whitespace_tokens(&avail_path);
                if avail.iter().any(|p| p == desc) {
                    rb.priority_path = Some(cur_path.clone());
                    let (inflight_prio, live_prio) = self.snapshot_charging_token_baseline(
                        &cur_path,
                        ChargingTokenKind::ChargingPriority,
                        tx_baseline_key,
                    );
                    let has_inflight_prio = inflight_prio.is_some();
                    rb.prev_priority = inflight_prio.or_else(|| live_prio.clone());
                    if live_prio.is_none() || rb.prev_priority.is_none() {
                        return Err(Box::new(rb));
                    }
                    if has_inflight_prio || live_prio.as_deref() != Some(desc) {
                        if let (Some(key), Some(base)) =
                            (tx_baseline_key, rb.prev_priority.as_deref())
                        {
                            let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
                            if !b.charging_priority.iter().any(|(k, _)| *k == key) {
                                let eff = b
                                    .charging_priority
                                    .first()
                                    .map(|(_, v)| v.clone())
                                    .unwrap_or_else(|| base.to_string());
                                b.charging_priority.push((key, eff));
                            }
                            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                        }
                        rb.wrote_priority = true;
                        if !self.write_charging_token_checked(&cur_path, desc, false) {
                            return Err(Box::new(rb));
                        }
                    }
                } else if explicit_prio {
                    return Err(Box::new(rb));
                }
            } else if explicit_prio {
                return Err(Box::new(rb));
            }
        }

        Ok(rb)
    }

    pub(super) fn snapshot_charging_u8_baseline(
        &self,
        path: &Path,
        is_start: bool,
        self_key: Option<u64>,
    ) -> (Option<String>, Option<String>) {
        let lookup_inflight = || {
            let b = self.lock_mutex(&self.in_flight_charging_baselines);
            let vec = if is_start {
                &b.start_threshold
            } else {
                &b.end_threshold
            };
            vec.iter()
                .find(|(k, _)| Some(*k) != self_key)
                .map(|(_, v)| v.to_string())
        };
        for _ in 0..4 {
            let seq_before = self.charging_write_seq.load(Ordering::SeqCst);
            let inflight_before = lookup_inflight();
            let live = self.sysfs.read(path).ok();
            let inflight_after = lookup_inflight();
            if inflight_before.is_some() || inflight_after.is_some() {
                return (inflight_before.or(inflight_after), live);
            }
            if self.charging_write_seq.load(Ordering::SeqCst) == seq_before {
                return (None, live);
            }
        }
        (lookup_inflight(), self.sysfs.read(path).ok())
    }

    pub(super) fn snapshot_charging_token_baseline(
        &self,
        path: &Path,
        kind: ChargingTokenKind,
        self_key: Option<u64>,
    ) -> (Option<String>, Option<String>) {
        let lookup_inflight = || {
            let b = self.lock_mutex(&self.in_flight_charging_baselines);
            let vec = match kind {
                ChargingTokenKind::ChargeType => &b.charge_type,
                ChargingTokenKind::ChargingProfile => &b.charging_profile,
                ChargingTokenKind::ChargingPriority => &b.charging_priority,
            };
            vec.iter()
                .find(|(k, _)| Some(*k) != self_key)
                .map(|(_, v)| v.clone())
        };
        for _ in 0..4 {
            let seq_before = self.charging_write_seq.load(Ordering::SeqCst);
            let inflight_before = lookup_inflight();
            let live = self.active_bracket_token(path);
            let inflight_after = lookup_inflight();
            if inflight_before.is_some() || inflight_after.is_some() {
                return (inflight_before.or(inflight_after), live);
            }
            if self.charging_write_seq.load(Ordering::SeqCst) == seq_before {
                return (None, live);
            }
        }
        (lookup_inflight(), self.active_bracket_token(path))
    }

    pub(super) fn snapshot_platform_charging_profile_baseline(
        &self,
        self_key: Option<u64>,
    ) -> (Option<String>, Option<String>) {
        let lookup_inflight = || {
            self.lock_mutex(&self.in_flight_charging_baselines)
                .charging_profile
                .iter()
                .find(|(k, _)| Some(*k) != self_key)
                .map(|(_, v)| v.clone())
        };
        for _ in 0..4 {
            let seq_before = self.charging_write_seq.load(Ordering::SeqCst);
            let inflight_before = lookup_inflight();
            let live = self.platform.read_charging_profile().ok();
            let inflight_after = lookup_inflight();
            if inflight_before.is_some() || inflight_after.is_some() {
                return (inflight_before.or(inflight_after), live);
            }
            if self.charging_write_seq.load(Ordering::SeqCst) == seq_before {
                return (None, live);
            }
        }
        (
            lookup_inflight(),
            self.platform.read_charging_profile().ok(),
        )
    }

    /// Restores charging hardware fields not managed by `profile` (or persisted settings)
    /// when a concurrent transaction registered an in-flight baseline for them.
    pub(super) fn restore_unmanaged_charging_baselines(
        &self,
        profile: &UccProfile,
        tx_id: u64,
    ) -> bool {
        if self.is_vendor_unsupported() || ucc_config::is_read_only_preview() {
            return true;
        }
        let tx_key = tx_id | (1u64 << 63);
        let (cfg_start, cfg_end, cfg_type, cfg_prof, cfg_prio) = {
            let s = self.read_rw(&self.settings);
            if self.has_persisted_config.load(Ordering::Acquire) {
                (
                    s.charge_start_threshold,
                    s.charge_end_threshold,
                    s.charge_type.clone(),
                    s.charging_profile.clone(),
                    s.charging_priority.clone(),
                )
            } else {
                (None, None, None, None, None)
            }
        };
        let (unmanaged_start, unmanaged_end, unmanaged_type, unmanaged_prof, unmanaged_prio) = {
            let b = self.lock_mutex(&self.in_flight_charging_baselines);
            (
                profile
                    .charging
                    .start_threshold
                    .or(cfg_start)
                    .is_none()
                    .then(|| {
                        b.start_threshold
                            .iter()
                            .find(|(k, _)| (*k & (1u64 << 63)) != 0 && *k != tx_key)
                            .map(|(_, v)| *v)
                    })
                    .flatten(),
                profile
                    .charging
                    .end_threshold
                    .or(cfg_end)
                    .is_none()
                    .then(|| {
                        b.end_threshold
                            .iter()
                            .find(|(k, _)| (*k & (1u64 << 63)) != 0 && *k != tx_key)
                            .map(|(_, v)| *v)
                    })
                    .flatten(),
                (profile.charging.charge_type.is_none() && cfg_type.is_none())
                    .then(|| {
                        b.charge_type
                            .iter()
                            .find(|(k, _)| (*k & (1u64 << 63)) != 0 && *k != tx_key)
                            .map(|(_, v)| v.clone())
                    })
                    .flatten(),
                (profile.charging.charging_profile.is_none() && cfg_prof.is_none())
                    .then(|| {
                        b.charging_profile
                            .iter()
                            .find(|(k, _)| (*k & (1u64 << 63)) != 0 && *k != tx_key)
                            .map(|(_, v)| v.clone())
                    })
                    .flatten(),
                (profile.charging.charging_priority.is_none() && cfg_prio.is_none())
                    .then(|| {
                        b.charging_priority
                            .iter()
                            .find(|(k, _)| (*k & (1u64 << 63)) != 0 && *k != tx_key)
                            .map(|(_, v)| v.clone())
                    })
                    .flatten(),
            )
        };
        let mut ok = true;
        if let Some(bat) = self.discover_battery_dir() {
            let start_path = bat.join("charge_control_start_threshold");
            let end_path = bat.join("charge_control_end_threshold");
            let cur_end = self
                .sysfs
                .read(&end_path)
                .ok()
                .and_then(|s| s.trim().parse::<u8>().ok());
            let restore_end_first =
                matches!((unmanaged_start, cur_end), (Some(ps), Some(ce)) if ps >= ce);
            let restore_end = |ok: &mut bool| {
                if let Some(e) = unmanaged_end {
                    if self.sysfs.exists(&end_path)
                        && !self.write_charging_u8_checked(&end_path, e, false)
                    {
                        *ok = false;
                    }
                }
            };
            let restore_start = |ok: &mut bool| {
                if let Some(s) = unmanaged_start {
                    if self.sysfs.exists(&start_path)
                        && !self.write_charging_u8_checked(&start_path, s, false)
                    {
                        *ok = false;
                    }
                }
            };
            if restore_end_first {
                restore_end(&mut ok);
                restore_start(&mut ok);
            } else {
                restore_start(&mut ok);
                restore_end(&mut ok);
            }
            if let Some(ct) = unmanaged_type {
                let p = bat.join("charge_type");
                if self.sysfs.exists(&p) && !self.write_charging_token_checked(&p, &ct, false) {
                    ok = false;
                }
            }
        }
        if let Some(prof) = unmanaged_prof {
            if let Some((_, cur_path)) = self.charging_profile_paths() {
                if !self.write_charging_token_checked(&cur_path, &prof, false) {
                    ok = false;
                }
            } else if !self.platform.charging_profiles_available().is_empty() {
                if self.write_aborted_by_shutdown() {
                    ok = false;
                } else {
                    self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                    let res = self.platform.set_charging_profile(&prof).is_ok()
                        && self.platform.read_charging_profile().ok().as_deref()
                            == Some(prof.as_str());
                    self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                    if !res {
                        ok = false;
                    }
                }
            }
        }
        if let Some(prio) = unmanaged_prio {
            if let Some((_, cur_path)) = self.charging_priority_paths() {
                if !self.write_charging_token_checked(&cur_path, &prio, false) {
                    ok = false;
                }
            }
        }
        ok
    }

    /// Prunes superseded transactions' entries from `in_flight_charging_baselines` for fields
    /// managed by the newly committed profile.
    pub(super) fn prune_managed_in_flight_charging_baselines(
        &self,
        profile: &UccProfile,
        tx_id: u64,
    ) {
        let tx_key = tx_id | (1u64 << 63);
        let (cfg_start, cfg_end, cfg_type, cfg_prof, cfg_prio) = {
            let s = self.read_rw(&self.settings);
            if self.has_persisted_config.load(Ordering::Acquire) {
                (
                    s.charge_start_threshold,
                    s.charge_end_threshold,
                    s.charge_type.clone(),
                    s.charging_profile.clone(),
                    s.charging_priority.clone(),
                )
            } else {
                (None, None, None, None, None)
            }
        };
        let mut b = self.lock_mutex(&self.in_flight_charging_baselines);
        if profile.charging.start_threshold.or(cfg_start).is_some() {
            b.start_threshold
                .retain(|(k, _)| *k == tx_key || (*k & (1u64 << 63)) == 0);
        }
        if profile.charging.end_threshold.or(cfg_end).is_some() {
            b.end_threshold
                .retain(|(k, _)| *k == tx_key || (*k & (1u64 << 63)) == 0);
        }
        if profile.charging.charge_type.is_some() || cfg_type.is_some() {
            b.charge_type
                .retain(|(k, _)| *k == tx_key || (*k & (1u64 << 63)) == 0);
        }
        if profile.charging.charging_profile.is_some() || cfg_prof.is_some() {
            b.charging_profile
                .retain(|(k, _)| *k == tx_key || (*k & (1u64 << 63)) == 0);
        }
        if profile.charging.charging_priority.is_some() || cfg_prio.is_some() {
            b.charging_priority
                .retain(|(k, _)| *k == tx_key || (*k & (1u64 << 63)) == 0);
        }
    }

    pub(super) fn record_committed_charging_for_profile(
        &self,
        profile: &UccProfile,
        rb: Option<&ChargingRollback>,
    ) {
        let (cfg_start, cfg_end, cfg_type, cfg_prof, cfg_prio) = {
            let s = self.read_rw(&self.settings);
            if self.has_persisted_config.load(Ordering::Acquire) {
                (
                    s.charge_start_threshold,
                    s.charge_end_threshold,
                    s.charge_type.clone(),
                    s.charging_profile.clone(),
                    s.charging_priority.clone(),
                )
            } else {
                (None, None, None, None, None)
            }
        };
        let mut committed = self.lock_mutex(&self.charging_commit_state);
        if let (Some(v), Some(tx_seq)) = (
            profile.charging.start_threshold.or(cfg_start),
            rb.and_then(|r| r.start_op_seq),
        ) {
            if tx_seq > committed.start_seq {
                committed.start_threshold = Some(v);
                committed.start_seq = tx_seq;
            }
        }
        if let (Some(v), Some(tx_seq)) = (
            profile.charging.end_threshold.or(cfg_end),
            rb.and_then(|r| r.end_op_seq),
        ) {
            if tx_seq > committed.end_seq {
                committed.end_threshold = Some(v);
                committed.end_seq = tx_seq;
            }
        }
        if let (Some(v), Some(tx_seq)) = (
            profile
                .charging
                .charge_type
                .as_ref()
                .map(|c| c.as_str().to_string())
                .or(cfg_type),
            rb.and_then(|r| r.type_op_seq),
        ) {
            if tx_seq > committed.charge_type_seq {
                committed.charge_type = Some(v);
                committed.charge_type_seq = tx_seq;
            }
        }
        if let (Some(v), Some(tx_seq)) = (
            profile.charging.charging_profile.clone().or(cfg_prof),
            rb.and_then(|r| r.profile_op_seq),
        ) {
            if tx_seq > committed.charging_profile_seq {
                committed.charging_profile = Some(v);
                committed.charging_profile_seq = tx_seq;
            }
        }
        if let (Some(v), Some(tx_seq)) = (
            profile.charging.charging_priority.clone().or(cfg_prio),
            rb.and_then(|r| r.priority_op_seq),
        ) {
            if tx_seq > committed.charging_priority_seq {
                committed.charging_priority = Some(v);
                committed.charging_priority_seq = tx_seq;
            }
        }
    }

    fn charging_u8_seq(&self, is_start: bool) -> &ChargingFieldSeq {
        if is_start {
            &self.charging_op_seq.start_threshold
        } else {
            &self.charging_op_seq.end_threshold
        }
    }

    fn charging_token_seq(&self, kind: ChargingTokenKind) -> &ChargingFieldSeq {
        match kind {
            ChargingTokenKind::ChargeType => &self.charging_op_seq.charge_type,
            ChargingTokenKind::ChargingProfile => &self.charging_op_seq.charging_profile,
            ChargingTokenKind::ChargingPriority => &self.charging_op_seq.charging_priority,
        }
    }

    pub(super) fn reconcile_charging_u8_to_committed(
        &self,
        path: &Path,
        is_start: bool,
        fallback_prev: u8,
    ) {
        let field_seq = self.charging_u8_seq(is_start);
        for _ in 0..3 {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                return;
            }
            let observed_seq = field_seq.seq.load(Ordering::SeqCst);
            let committed = self.lock_mutex(&self.charging_commit_state).clone();
            let (target, committed_seq) = if is_start {
                (committed.start_threshold, committed.start_seq)
            } else {
                (committed.end_threshold, committed.end_seq)
            };
            if committed_seq < observed_seq && (field_seq.in_flight.load(Ordering::SeqCst) > 1) {
                // Winner `observed_seq` is still in flight and has not committed yet;
                // do not overwrite its hardware write with a stale committed value.
                return;
            }
            let desired = target.unwrap_or_else(|| {
                let s = self.read_rw(&self.settings);
                if is_start {
                    s.charge_start_threshold
                } else {
                    s.charge_end_threshold
                }
                .unwrap_or(fallback_prev)
            });
            let _ = self.write_charging_u8_checked(path, desired, true);
            if field_seq.seq.load(Ordering::SeqCst) == observed_seq {
                return;
            }
        }
    }

    pub(super) fn reconcile_charging_token_to_committed(
        &self,
        path: &Path,
        kind: ChargingTokenKind,
        fallback_prev: &str,
    ) {
        let field_seq = self.charging_token_seq(kind);
        for _ in 0..3 {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                return;
            }
            let observed_seq = field_seq.seq.load(Ordering::SeqCst);
            let committed = self.lock_mutex(&self.charging_commit_state).clone();
            let (target, committed_seq) = match kind {
                ChargingTokenKind::ChargeType => (committed.charge_type, committed.charge_type_seq),
                ChargingTokenKind::ChargingProfile => {
                    (committed.charging_profile, committed.charging_profile_seq)
                }
                ChargingTokenKind::ChargingPriority => {
                    (committed.charging_priority, committed.charging_priority_seq)
                }
            };
            if committed_seq < observed_seq && (field_seq.in_flight.load(Ordering::SeqCst) > 1) {
                // Winner `observed_seq` is still in flight; do not clobber it with stale state.
                return;
            }
            let desired = target.unwrap_or_else(|| {
                let s = self.read_rw(&self.settings);
                match kind {
                    ChargingTokenKind::ChargeType => s.charge_type.clone(),
                    ChargingTokenKind::ChargingProfile => s.charging_profile.clone(),
                    ChargingTokenKind::ChargingPriority => s.charging_priority.clone(),
                }
                .unwrap_or_else(|| fallback_prev.to_string())
            });
            let _ = self.write_charging_token_checked(path, &desired, true);
            if field_seq.seq.load(Ordering::SeqCst) == observed_seq {
                return;
            }
        }
    }

    fn register_in_flight_charging_u8_baseline(
        &self,
        is_start: bool,
        seq: u64,
        prev_hw: u8,
    ) -> (InFlightChargingBaselineGuard<'_>, u8) {
        let mut baselines = self.lock_mutex(&self.in_flight_charging_baselines);
        let vec = if is_start {
            &mut baselines.start_threshold
        } else {
            &mut baselines.end_threshold
        };
        let effective = vec.first().map(|(_, v)| *v).unwrap_or(prev_hw);
        vec.push((seq, effective));
        drop(baselines);
        let kind = if is_start {
            InFlightChargingBaselineKind::StartThreshold
        } else {
            InFlightChargingBaselineKind::EndThreshold
        };
        (
            InFlightChargingBaselineGuard {
                backend: self,
                kind,
                seq,
            },
            effective,
        )
    }

    fn register_in_flight_charging_token_baseline(
        &self,
        kind: ChargingTokenKind,
        seq: u64,
        prev_hw: &str,
    ) -> (InFlightChargingBaselineGuard<'_>, String) {
        let mut baselines = self.lock_mutex(&self.in_flight_charging_baselines);
        let vec = match kind {
            ChargingTokenKind::ChargeType => &mut baselines.charge_type,
            ChargingTokenKind::ChargingProfile => &mut baselines.charging_profile,
            ChargingTokenKind::ChargingPriority => &mut baselines.charging_priority,
        };
        let effective = vec
            .first()
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| prev_hw.to_string());
        vec.push((seq, effective.clone()));
        drop(baselines);
        let guard_kind = match kind {
            ChargingTokenKind::ChargeType => InFlightChargingBaselineKind::ChargeType,
            ChargingTokenKind::ChargingProfile => InFlightChargingBaselineKind::ChargingProfile,
            ChargingTokenKind::ChargingPriority => InFlightChargingBaselineKind::ChargingPriority,
        };
        (
            InFlightChargingBaselineGuard {
                backend: self,
                kind: guard_kind,
                seq,
            },
            effective,
        )
    }

    pub(super) fn commit_direct_charging_u8(
        &self,
        path: &Path,
        is_start: bool,
        target: u8,
        prev_hw: u8,
    ) -> bool {
        if self.write_aborted_by_shutdown() {
            return false;
        }
        let field_seq = self.charging_u8_seq(is_start);
        let _in_flight = ChargingFieldInFlightGuard::enter(field_seq);
        let my_seq = field_seq.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (_baseline_guard, prev_hw) =
            self.register_in_flight_charging_u8_baseline(is_start, my_seq, prev_hw);
        let pre_write_seq = self.charging_write_seq.load(Ordering::SeqCst);
        let restore_target = || -> u8 {
            let st = self.lock_mutex(&self.charging_commit_state);
            if is_start {
                st.start_threshold
            } else {
                st.end_threshold
            }
            .unwrap_or(prev_hw)
        };
        let write_ok = self.write_charging_u8_checked(path, target, false);
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if !write_ok {
            if field_seq.seq.load(Ordering::SeqCst) == my_seq {
                let _ = self.write_charging_u8_checked(path, restore_target(), true);
                if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                    self.reconcile_charging_u8_to_committed(path, is_start, prev_hw);
                }
            } else {
                self.reconcile_charging_u8_to_committed(path, is_start, prev_hw);
            }
            return false;
        }
        let expected_post_write_seq = pre_write_seq.wrapping_add(2);
        if field_seq.seq.load(Ordering::SeqCst) != my_seq {
            self.reconcile_charging_u8_to_committed(path, is_start, prev_hw);
            return false;
        }
        if self
            .update_settings_with_commit(
                |s| {
                    if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                        return None;
                    }
                    let committed = self.lock_mutex(&self.charging_commit_state);
                    if is_start {
                        if s.charge_end_threshold.is_some_and(|end| target >= end)
                            || committed.end_threshold.is_some_and(|end| target >= end)
                        {
                            return None;
                        }
                        s.charge_start_threshold = Some(target);
                    } else {
                        if s.charge_start_threshold
                            .is_some_and(|start| start >= target)
                            || committed
                                .start_threshold
                                .is_some_and(|start| start >= target)
                        {
                            return None;
                        }
                        s.charge_end_threshold = Some(target);
                    }
                    Some(())
                },
                || {
                    let mut committed = self.lock_mutex(&self.charging_commit_state);
                    if is_start {
                        if my_seq > committed.start_seq {
                            committed.start_threshold = Some(target);
                            committed.start_seq = my_seq;
                        }
                    } else if my_seq > committed.end_seq {
                        committed.end_threshold = Some(target);
                        committed.end_seq = my_seq;
                    }
                },
            )
            .is_none()
        {
            if field_seq.seq.load(Ordering::SeqCst) == my_seq {
                let _ = self.write_charging_u8_checked(path, restore_target(), true);
                if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                    self.reconcile_charging_u8_to_committed(path, is_start, prev_hw);
                }
            } else {
                self.reconcile_charging_u8_to_committed(path, is_start, prev_hw);
            }
            return false;
        }
        if self.charging_write_seq.load(Ordering::SeqCst) != expected_post_write_seq
            && field_seq.seq.load(Ordering::SeqCst) == my_seq
        {
            let _ = self.write_charging_u8_checked(path, target, true);
            if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                self.reconcile_charging_u8_to_committed(path, is_start, prev_hw);
            }
        }
        true
    }

    pub(super) fn commit_direct_charging_token(
        &self,
        path: &Path,
        kind: ChargingTokenKind,
        target: &str,
        prev_hw: &str,
    ) -> bool {
        if self.write_aborted_by_shutdown() {
            return false;
        }
        let field_seq = self.charging_token_seq(kind);
        let _in_flight = ChargingFieldInFlightGuard::enter(field_seq);
        let my_seq = field_seq.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (_baseline_guard, prev_hw_owned) =
            self.register_in_flight_charging_token_baseline(kind, my_seq, prev_hw);
        let prev_hw = prev_hw_owned.as_str();
        let pre_write_seq = self.charging_write_seq.load(Ordering::SeqCst);
        let restore_target = || -> String {
            let st = self.lock_mutex(&self.charging_commit_state);
            match kind {
                ChargingTokenKind::ChargeType => st.charge_type.clone(),
                ChargingTokenKind::ChargingProfile => st.charging_profile.clone(),
                ChargingTokenKind::ChargingPriority => st.charging_priority.clone(),
            }
            .unwrap_or_else(|| prev_hw.to_string())
        };
        let write_ok = self.write_charging_token_checked(path, target, false);
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if !write_ok {
            if field_seq.seq.load(Ordering::SeqCst) == my_seq {
                let _ = self.write_charging_token_checked(path, &restore_target(), true);
                if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                    self.reconcile_charging_token_to_committed(path, kind, prev_hw);
                }
            } else {
                self.reconcile_charging_token_to_committed(path, kind, prev_hw);
            }
            return false;
        }
        let expected_post_write_seq = pre_write_seq.wrapping_add(2);
        if field_seq.seq.load(Ordering::SeqCst) != my_seq {
            self.reconcile_charging_token_to_committed(path, kind, prev_hw);
            return false;
        }
        if self
            .update_settings_with_commit(
                |s| {
                    if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                        return None;
                    }
                    match kind {
                        ChargingTokenKind::ChargeType => s.charge_type = Some(target.to_string()),
                        ChargingTokenKind::ChargingProfile => {
                            s.charging_profile = Some(target.to_string())
                        }
                        ChargingTokenKind::ChargingPriority => {
                            s.charging_priority = Some(target.to_string())
                        }
                    }
                    Some(())
                },
                || {
                    let mut committed = self.lock_mutex(&self.charging_commit_state);
                    match kind {
                        ChargingTokenKind::ChargeType => {
                            if my_seq > committed.charge_type_seq {
                                committed.charge_type = Some(target.to_string());
                                committed.charge_type_seq = my_seq;
                            }
                        }
                        ChargingTokenKind::ChargingProfile => {
                            if my_seq > committed.charging_profile_seq {
                                committed.charging_profile = Some(target.to_string());
                                committed.charging_profile_seq = my_seq;
                            }
                        }
                        ChargingTokenKind::ChargingPriority => {
                            if my_seq > committed.charging_priority_seq {
                                committed.charging_priority = Some(target.to_string());
                                committed.charging_priority_seq = my_seq;
                            }
                        }
                    }
                },
            )
            .is_none()
        {
            if field_seq.seq.load(Ordering::SeqCst) == my_seq {
                let _ = self.write_charging_token_checked(path, &restore_target(), true);
                if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                    self.reconcile_charging_token_to_committed(path, kind, prev_hw);
                }
            } else {
                self.reconcile_charging_token_to_committed(path, kind, prev_hw);
            }
            return false;
        }
        if self.charging_write_seq.load(Ordering::SeqCst) != expected_post_write_seq
            && field_seq.seq.load(Ordering::SeqCst) == my_seq
        {
            let _ = self.write_charging_token_checked(path, target, true);
            if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                self.reconcile_charging_token_to_committed(path, kind, prev_hw);
            }
        }
        true
    }

    /// Best-effort charging wrapper used by shutdown restore (`ISSUE-08`, `ISSUE-24`).
    pub(super) fn apply_charging_settings_for_profile(&self, profile: &UccProfile) {
        let _ =
            self.apply_charging_settings_checked(profile, None, None, ChargingSkipMask::default());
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

    pub(super) fn get_driver_health_json_impl(&self) -> String {
        let mut issues = Vec::<String>::new();
        let uwcc_rs_dir = self.sys_root.join("sys/module/uwcc_rs");
        let uwcc_dir = self.sys_root.join("sys/module/uwcc");
        let uwcc_module_exists = self.sysfs.exists(&uwcc_rs_dir)
            || self.sysfs.read_dir(&uwcc_rs_dir).is_ok()
            || self.sysfs.exists(&uwcc_dir)
            || self.sysfs.read_dir(&uwcc_dir).is_ok();
        let uwcc_dev_exists = self.sys_root.join("dev/uwcc").exists()
            || self.sysfs.exists(&self.sys_root.join("dev/uwcc"));
        let configured_uwcc = {
            let settings_choice = self.read_rw(&self.settings).platform_backend.clone();
            let env_override = std::env::var(super::ENV_PLATFORM_BACKEND).ok();
            super::resolve_platform_backend_choice(
                env_override.as_deref(),
                settings_choice.as_deref(),
            ) == ucc_hardware::PlatformBackendSelection::Uwcc
        };
        let is_windows_wmi = self.platform.kind() == ucc_hardware::PlatformBackendKind::WindowsWmi
            || (cfg!(windows)
                && self.platform.kind() == ucc_hardware::PlatformBackendKind::Unsupported);
        let is_uwcc = self.platform.kind() == ucc_hardware::PlatformBackendKind::Uwcc
            || (self.platform.kind() == ucc_hardware::PlatformBackendKind::Unsupported
                && (uwcc_module_exists || uwcc_dev_exists || configured_uwcc));
        if is_windows_wmi {
            if !self.platform.is_available() {
                issues.push(
                    "Аппаратный интерфейс Windows WMI/EC (AcpiTest_MULong) недоступен.".to_string(),
                );
            }
        } else if is_uwcc {
            if self.sys_root == Path::new("/") && !uwcc_module_exists && !uwcc_dev_exists {
                issues.push(
                    "Не загружен аппаратный драйвер UWCC (/dev/uwcc): датчики и управление вентиляторами недоступны."
                        .to_string(),
                );
            } else if uwcc_module_exists && !uwcc_dev_exists {
                issues.push(
                    "Драйвер UWCC загружен, но аппаратный интерфейс /dev/uwcc отсутствует."
                        .to_string(),
                );
            } else if !self.platform.is_available() {
                issues.push(
                    "Служба запущена без рабочего аппаратного интерфейса /dev/uwcc. Перезапустите uccd.service."
                        .to_string(),
                );
            }
        } else {
            let module_exists = self
                .sysfs
                .exists(&self.sys_root.join("sys/module/tuxedo_io"));
            let dev_exists = self.sys_root.join("dev/tuxedo_io").exists()
                || self.sysfs.exists(&self.sys_root.join("dev/tuxedo_io"));
            if self.sys_root == Path::new("/") {
                if !module_exists {
                    issues.push(
                        "Не загружен аппаратный драйвер TUXEDO: датчики, вентиляторы и часть управления недоступны. Проверьте сборку DKMS для текущего ядра."
                            .to_string(),
                    );
                } else if !dev_exists {
                    issues.push(
                        "Драйвер TUXEDO загружен, но аппаратный интерфейс /dev/tuxedo_io отсутствует."
                            .to_string(),
                    );
                } else if !self.platform.is_available() {
                    issues.push(
                        "Служба запущена без рабочего аппаратного интерфейса. После загрузки драйвера перезапустите uccd.service."
                            .to_string(),
                    );
                }
            } else if module_exists && !dev_exists {
                issues.push(
                    "Драйвер TUXEDO загружен, но аппаратный интерфейс /dev/tuxedo_io отсутствует."
                        .to_string(),
                );
            } else if !self.platform.is_available() {
                issues.push(
                    "Не загружен аппаратный драйвер TUXEDO: датчики, вентиляторы и часть управления недоступны. Проверьте сборку DKMS для текущего ядра."
                        .to_string(),
                );
            }

            let board_name = self.read_dmi_field("board_name");
            if matches!(
                board_name.as_str(),
                "YAOSHI Series-X6AR55xY" | "X6AR55xY" | "X6AR5xxY"
            ) {
                let leds_dir = self.sys_root.join("sys/class/leds");
                let has_kbd = self.sysfs.read_dir(&leds_dir).is_ok_and(|entries| {
                    entries.iter().any(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("rgb:kbd_backlight"))
                    })
                });
                if !has_kbd {
                    issues.push("Не обнаружен драйвер RGB-клавиатуры ITE 8291.".to_string());
                }
                if !self
                    .sysfs
                    .exists(&leds_dir.join("rgb:lightbar/multi_intensity"))
                    && !self
                        .sysfs
                        .exists(&leds_dir.join("lightbar/multi_intensity"))
                {
                    issues.push("Не обнаружен аппаратный интерфейс Lightbar.".to_string());
                }
            }
        }

        static KERNEL_RELEASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let kernel = KERNEL_RELEASE
            .get_or_init(|| {
                std::fs::read_to_string("/proc/sys/kernel/osrelease")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            })
            .as_str();
        let healthy = issues.is_empty();
        let message = if healthy {
            String::new()
        } else if kernel.is_empty() {
            format!("Проблема с драйверами\n{}", issues.join("\n"))
        } else {
            format!(
                "Проблема с драйверами · ядро {kernel}\n{}",
                issues.join("\n")
            )
        };
        json!({
            "healthy": healthy,
            "kernel": kernel,
            "issues": issues,
            "message": message,
            "startupState": self.startup_state_label(),
            "platformBackend": self.platform_backend_name(),
        })
        .to_string()
    }

    pub(super) fn get_dgpu_info_values_json_impl(&self) -> String {
        let mut val = if self.sensor_data_collection.load(Ordering::SeqCst) {
            if let Some(ref snap) = *self.read_rw(&self.latest_telemetry) {
                if let Some(ref dgpu) = snap.dgpu {
                    dgpu_to_legacy_json(dgpu)
                } else {
                    json!({
                        "vendor": "unknown",
                        "temp": -1.0,
                        "coreFrequency": -1.0,
                        "maxCoreFrequency": -1.0,
                        "powerDraw": -1.0,
                        "perfLimitReason": "",
                        "grClockOffsetMHz": -999,
                    })
                }
            } else {
                // Return neutral unknown values rather than fabricating vendor = "nvidia" (`t_hw_07`, `ISSUE-21`).
                json!({
                    "vendor": "unknown",
                    "temp": -1.0,
                    "coreFrequency": -1.0,
                    "maxCoreFrequency": -1.0,
                    "powerDraw": -1.0,
                    "perfLimitReason": "",
                    "grClockOffsetMHz": -999,
                })
            }
        } else {
            json!({
                "vendor": "unknown",
                "temp": -1.0,
                "coreFrequency": -1.0,
                "maxCoreFrequency": -1.0,
                "powerDraw": -1.0,
                "perfLimitReason": "",
                "grClockOffsetMHz": -999,
            })
        };
        if let Some(obj) = val.as_object_mut() {
            if self.platform.is_available() {
                if let Ok(ctgp_w) = self.platform.read_ctgp_watts() {
                    obj.insert("ctgpW".to_string(), json!(ctgp_w));
                }
                if let Ok(db_w) = self.read_platform_dynamic_boost() {
                    obj.insert("dynamicBoostW".to_string(), json!(i32::from(db_w)));
                }
            }
        }
        val.to_string()
    }

    pub(super) fn get_igpu_info_values_json_impl(&self) -> String {
        if self.sensor_data_collection.load(Ordering::SeqCst) {
            if let Some(ref snap) = *self.read_rw(&self.latest_telemetry) {
                if let Some(ref igpu) = snap.igpu {
                    return igpu_to_legacy_json(igpu).to_string();
                }
            }
        }
        json!({
            "vendor": "unknown",
            "temp": -1.0,
            "coreFrequency": -1.0,
            "maxCoreFrequency": -1.0,
            "powerDraw": -1.0,
        })
        .to_string()
    }

    pub fn nvidia_power_offset(&self) -> Option<i32> {
        *self.lock_mutex(&self.nvidia_power_offset)
    }

    fn reconcile_platform_charging_profile(&self, fallback: &str) {
        let field_seq = &self.charging_op_seq.charging_profile;
        for _ in 0..4 {
            if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                return;
            }
            let seq = field_seq.seq.load(Ordering::SeqCst);
            let (committed, committed_seq) = {
                let st = self.lock_mutex(&self.charging_commit_state);
                (st.charging_profile.clone(), st.charging_profile_seq)
            };
            if committed_seq < seq && (field_seq.in_flight.load(Ordering::SeqCst) > 1) {
                return;
            }
            let target = committed
                .or_else(|| self.read_rw(&self.settings).charging_profile.clone())
                .unwrap_or_else(|| fallback.to_string());
            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
            let _ = self.platform.set_charging_profile(&target);
            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
            if field_seq.seq.load(Ordering::SeqCst) == seq {
                return;
            }
        }
    }

    fn restore_platform_charging_or_reconcile(&self, my_seq: u64, prev_hw: &str) {
        let field_seq = &self.charging_op_seq.charging_profile;
        if field_seq.seq.load(Ordering::SeqCst) == my_seq {
            if !self.shutdown_wait_expired.load(Ordering::SeqCst) {
                let restore = self
                    .lock_mutex(&self.charging_commit_state)
                    .charging_profile
                    .clone()
                    .unwrap_or_else(|| prev_hw.to_string());
                self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
                let _ = self.platform.set_charging_profile(&restore);
                self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
            }
            if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                self.reconcile_platform_charging_profile(prev_hw);
            }
        } else {
            self.reconcile_platform_charging_profile(prev_hw);
        }
    }

    pub(super) fn commit_platform_charging_profile(&self, desc: &str, prev_hw: &str) -> bool {
        if self.write_aborted_by_shutdown() {
            return false;
        }
        let field_seq = &self.charging_op_seq.charging_profile;
        let _in_flight = ChargingFieldInFlightGuard::enter(field_seq);
        let my_seq = field_seq.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (_baseline_guard, prev_hw_owned) = self.register_in_flight_charging_token_baseline(
            ChargingTokenKind::ChargingProfile,
            my_seq,
            prev_hw,
        );
        let prev_hw = prev_hw_owned.as_str();
        let pre_write_seq = self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
        let write_ok = self.platform.set_charging_profile(desc).is_ok()
            && self.platform.read_charging_profile().ok().as_deref() == Some(desc);
        self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        let expected_post_write_seq = pre_write_seq.wrapping_add(2);
        if !write_ok || field_seq.seq.load(Ordering::SeqCst) != my_seq {
            self.restore_platform_charging_or_reconcile(my_seq, prev_hw);
            return false;
        }
        let persisted = self
            .update_settings_with_commit(
                |s| {
                    if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                        return None;
                    }
                    s.charging_profile = Some(desc.to_string());
                    Some(())
                },
                || {
                    let mut st = self.lock_mutex(&self.charging_commit_state);
                    if my_seq > st.charging_profile_seq {
                        st.charging_profile = Some(desc.to_string());
                        st.charging_profile_seq = my_seq;
                    }
                },
            )
            .is_some();
        if !persisted {
            self.restore_platform_charging_or_reconcile(my_seq, prev_hw);
            return false;
        }
        if self.charging_write_seq.load(Ordering::SeqCst) != expected_post_write_seq
            && field_seq.seq.load(Ordering::SeqCst) == my_seq
            && !self.shutdown_wait_expired.load(Ordering::SeqCst)
        {
            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
            let _ = self.platform.set_charging_profile(desc);
            self.charging_write_seq.fetch_add(1, Ordering::SeqCst);
            if field_seq.seq.load(Ordering::SeqCst) != my_seq {
                self.reconcile_platform_charging_profile(prev_hw);
            }
        }
        true
    }

    pub(super) fn has_ctgp_controller(&self) -> bool {
        if !self.capabilities.device.ctgp_supported {
            return false;
        }
        if self.nvidia_ctgp_sysfs_path().is_some() || self.platform.read_ctgp_limits().is_some() {
            return true;
        }
        if self.nvml_wrapper().is_some() {
            return self
                .read_rw(&self.latest_telemetry)
                .as_ref()
                .and_then(|s| s.dgpu.as_ref().and_then(|d| d.bdf.as_ref()))
                .is_some();
        }
        false
    }

    pub(super) fn set_nvidia_power_offset_impl(&self, offset: i32) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        let prev_hw_offset = self.snapshot_unmanaged_ctgp_baseline(0);
        let Some(applied_offset) = self.set_nvidia_power_offset_internal_value(offset) else {
            return false;
        };
        let target_profile_offset = if (0..=1000).contains(&applied_offset) {
            Some(applied_offset)
        } else {
            None
        };
        let persisted = self.persist_active_profile_and_settings(
            |_| {},
            |prof| {
                prof.nvidia_ctgp_offset = target_profile_offset;
            },
        );
        if !persisted {
            let restored = self.restore_ctgp_baseline(prev_hw_offset, None);
            {
                let mut baselines = self.lock_mutex(&self.in_flight_ctgp_baselines);
                *self.lock_mutex(&self.last_direct_ctgp_offset) =
                    if restored { prev_hw_offset } else { None };
                self.ctgp_commit_seq.fetch_add(1, Ordering::SeqCst);
                if restored {
                    if let Some(prev) = prev_hw_offset {
                        for (_, base) in baselines.iter_mut() {
                            *base = prev;
                        }
                    } else {
                        baselines.clear();
                    }
                } else {
                    baselines.clear();
                }
            }
            return false;
        }
        let updated = {
            let mut active = self.write_rw(&self.active_profile);
            active.nvidia_ctgp_offset = target_profile_offset;
            active.clone()
        };
        self.sync_latest_committed_profile(&updated);
        {
            let mut latest = self.lock_mutex(&self.latest_committed_profile);
            if let Some(ref mut rec) = *latest {
                rec.hw_ctgp = Some(applied_offset);
            }
        }
        {
            let mut baselines = self.lock_mutex(&self.in_flight_ctgp_baselines);
            *self.lock_mutex(&self.last_direct_ctgp_offset) = Some(applied_offset);
            self.ctgp_commit_seq.fetch_add(1, Ordering::SeqCst);
            for (_, base) in baselines.iter_mut() {
                *base = applied_offset;
            }
        }
        drop(_reconcile_guard);
        self.emit_profile_changed(&updated);
        true
    }

    pub(super) fn set_nvidia_power_offset_internal(&self, offset: i32) -> bool {
        self.set_nvidia_power_offset_internal_checked(offset, false)
            .is_some()
    }

    fn set_nvidia_power_offset_internal_value(&self, offset: i32) -> Option<i32> {
        self.set_nvidia_power_offset_internal_checked(offset, false)
    }

    fn set_nvidia_power_offset_internal_checked(
        &self,
        offset: i32,
        allow_during_shutdown_rollback: bool,
    ) -> Option<i32> {
        let aborted = || {
            if allow_during_shutdown_rollback {
                self.shutdown_wait_expired.load(Ordering::SeqCst)
            } else {
                self.write_aborted_by_shutdown()
            }
        };
        if ucc_config::is_read_only_preview()
            || aborted()
            || !self.capabilities.device.ctgp_supported
        {
            return None;
        }

        // Priority aligned with `read_ctgp_baseline`: sysfs -> platform -> NVML.
        if let Some(ctgp_path) = self.nvidia_ctgp_sysfs_path() {
            if !(-1000..=1000).contains(&offset) || aborted() {
                return None;
            }
            let prev_sysfs = self
                .sysfs
                .read(&ctgp_path)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok());
            self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
            let w_res = self.sysfs.write(&ctgp_path, &offset.to_string());
            self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
            if w_res.is_ok() {
                let readback_ok = self
                    .sysfs
                    .read(&ctgp_path)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    == Some(offset);
                if readback_ok {
                    *self.lock_mutex(&self.nvidia_power_offset) = Some(offset);
                    return Some(offset);
                }
                if let Some(prev) = prev_sysfs {
                    if prev != offset && !self.shutdown_wait_expired.load(Ordering::SeqCst) {
                        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                        let _ = self.sysfs.write(&ctgp_path, &prev.to_string());
                        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            return None;
        }

        if let Some((min_w, max_w)) = self.platform.read_ctgp_limits() {
            if min_w > max_w {
                tracing::warn!(min_w, max_w, "Invalid platform cTGP limits (min_w > max_w)");
                return None;
            }
            if !(0..=1000).contains(&offset) || aborted() {
                return None;
            }
            let target_w = min_w.saturating_add(offset).clamp(min_w, max_w);
            let clamped_offset = target_w - min_w;
            let prev_w = self.platform.read_ctgp_watts().ok();
            self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
            let res = self.platform.set_ctgp_watts(target_w);
            self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
            if res.is_ok() {
                let verified = match self.platform.read_ctgp_watts() {
                    Ok(actual_w) => actual_w == target_w,
                    Err(ucc_hardware::PlatformError::Unsupported(_)) => true,
                    Err(_) => false,
                };
                if verified {
                    *self.lock_mutex(&self.nvidia_power_offset) = Some(clamped_offset);
                    return Some(clamped_offset);
                }
                if let Some(pw) = prev_w {
                    if !self.shutdown_wait_expired.load(Ordering::SeqCst) {
                        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                        let _ = self.platform.set_ctgp_watts(pw);
                        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            tracing::warn!(
                offset,
                target_w,
                min_w,
                max_w,
                error = ?res.err(),
                "Platform cTGP write failed"
            );
            return None;
        }

        if let Some(nvml) = self.nvml_wrapper() {
            let dgpu = self
                .read_rw(&self.latest_telemetry)
                .as_ref()
                .and_then(|s| s.dgpu.clone());
            if let Some(dgpu) = dgpu {
                if let Some(ref bdf) = dgpu.bdf {
                    let immutable_base = dgpu
                        .default_power_limit_w
                        .or(dgpu.max_power_limit_w)
                        .or(dgpu.enforced_power_limit_w);
                    let baseline_w = {
                        let mut stored = self.lock_mutex(&self.nvidia_default_power_limit_w);
                        if let Some((ref stored_bdf, val)) = *stored {
                            if stored_bdf == bdf {
                                Some(val)
                            } else {
                                if let Some(v) = immutable_base {
                                    *stored = Some((bdf.clone(), v));
                                }
                                immutable_base
                            }
                        } else {
                            if let Some(v) = immutable_base {
                                *stored = Some((bdf.clone(), v));
                            }
                            immutable_base
                        }
                    };
                    if let Some(base_w) = baseline_w {
                        if !base_w.is_finite() || base_w <= 0.0 {
                            return None;
                        }
                        let base_i64 = base_w.round() as i64;
                        let target_w = base_i64.checked_add(i64::from(offset))?;
                        if target_w <= 0 {
                            return None;
                        }
                        let target_mw_i64 = target_w.checked_mul(1000)?;
                        let Ok(target_mw) = u32::try_from(target_mw_i64) else {
                            return None;
                        };
                        if aborted() {
                            return None;
                        }
                        let prev_mw = nvml.get_power_limit_by_bdf(bdf).ok().flatten();
                        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                        let nv_res = nvml.set_power_limit_by_bdf(bdf, target_mw);
                        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                        if nv_res.is_ok() {
                            let verified = match nvml.get_power_limit_by_bdf(bdf) {
                                Ok(Some(actual_mw)) => {
                                    (i64::from(actual_mw) - i64::from(target_mw)).abs() <= 500
                                }
                                Ok(None) => true,
                                Err(_) => false,
                            };
                            if verified {
                                *self.lock_mutex(&self.nvidia_power_offset) = Some(offset);
                                return Some(offset);
                            }
                            if let Some(pmw) = prev_mw {
                                if !self.shutdown_wait_expired.load(Ordering::SeqCst) {
                                    self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                                    let _ = nvml.set_power_limit_by_bdf(bdf, pmw);
                                    self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                        }
                    }
                }
            }
        }

        None
    }

    pub(super) fn read_ctgp_baseline(&self) -> Option<i32> {
        if !self.capabilities.device.ctgp_supported {
            return None;
        }
        // Priority aligned with `set_nvidia_power_offset_internal`: sysfs -> platform -> NVML.
        if let Some(ctgp_path) = self.nvidia_ctgp_sysfs_path() {
            return self
                .sysfs
                .read(&ctgp_path)
                .ok()
                .and_then(|raw| raw.trim().parse::<i32>().ok());
        }
        if let Some((min_w, max_w)) = self.platform.read_ctgp_limits() {
            if min_w <= max_w {
                if let Ok(cur_w) = self.platform.read_ctgp_watts() {
                    return Some(
                        cur_w
                            .saturating_sub(min_w)
                            .clamp(0, max_w.saturating_sub(min_w)),
                    );
                }
            }
            return *self.lock_mutex(&self.nvidia_power_offset);
        }
        if let Some(nvml) = self.nvml_wrapper() {
            let dgpu_bdf = self
                .read_rw(&self.latest_telemetry)
                .as_ref()
                .and_then(|s| s.dgpu.as_ref().and_then(|d| d.bdf.clone()));
            if let Some(ref bdf) = dgpu_bdf {
                if let Ok(Some(cur_mw)) = nvml.get_power_limit_by_bdf(bdf) {
                    let stored_base = self
                        .lock_mutex(&self.nvidia_default_power_limit_w)
                        .as_ref()
                        .and_then(|(sb, w)| if sb == bdf { Some(*w) } else { None });
                    if let Some(base_w) = stored_base {
                        return Some(((cur_mw as f64 / 1000.0) - base_w).round() as i32);
                    }
                }
            }
        }
        if let Some(val) = *self.lock_mutex(&self.nvidia_power_offset) {
            return Some(val);
        }
        let dgpu = self
            .read_rw(&self.latest_telemetry)
            .as_ref()
            .and_then(|s| s.dgpu.clone())?;
        let base_w = dgpu.default_power_limit_w.or(dgpu.max_power_limit_w)?;
        let cur_w = dgpu.enforced_power_limit_w?;
        Some((cur_w - base_w).round() as i32)
    }

    pub(super) fn restore_ctgp_baseline(
        &self,
        prev: Option<i32>,
        start_epoch: Option<u64>,
    ) -> bool {
        let superseded =
            start_epoch.is_some_and(|e| self.profile_commit_epoch.load(Ordering::SeqCst) != e);
        if self.shutdown_wait_expired.load(Ordering::SeqCst) || superseded {
            return false;
        }
        let Some(prev_offset) = prev else {
            return false;
        };
        self.set_nvidia_power_offset_internal_checked(prev_offset, true)
            .is_some()
    }

    pub(super) fn get_charge_start_available_thresholds_impl(&self) -> String {
        let Some(bat) = self.discover_battery_dir() else {
            return "[]".to_string();
        };
        if !self
            .sysfs
            .exists(&bat.join("charge_control_start_threshold"))
        {
            return "[]".to_string();
        }
        let avail_path = bat.join("charge_control_start_available_thresholds");
        if self.sysfs.exists(&avail_path) {
            let parsed: Vec<i32> = self
                .read_whitespace_tokens(&avail_path)
                .into_iter()
                .filter_map(|t| t.parse::<i32>().ok())
                .collect();
            if !parsed.is_empty() {
                return serde_json::to_string(&parsed).unwrap_or_else(|_| "[]".to_string());
            }
        }
        let vals: Vec<i32> = (0..=99).collect();
        serde_json::to_string(&vals).unwrap_or_else(|_| "[]".to_string())
    }

    pub(super) fn get_charge_end_available_thresholds_impl(&self) -> String {
        let Some(bat) = self.discover_battery_dir() else {
            return "[]".to_string();
        };
        if !self.sysfs.exists(&bat.join("charge_control_end_threshold")) {
            return "[]".to_string();
        }
        let avail_path = bat.join("charge_control_end_available_thresholds");
        if self.sysfs.exists(&avail_path) {
            let parsed: Vec<i32> = self
                .read_whitespace_tokens(&avail_path)
                .into_iter()
                .filter_map(|t| t.parse::<i32>().ok())
                .collect();
            if !parsed.is_empty() {
                return serde_json::to_string(&parsed).unwrap_or_else(|_| "[]".to_string());
            }
        }
        let vals: Vec<i32> = (1..=100).collect();
        serde_json::to_string(&vals).unwrap_or_else(|_| "[]".to_string())
    }
}
