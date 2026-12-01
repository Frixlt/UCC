// SPDX-License-Identifier: GPL-3.0-or-later

//! Cached system info, DMI/CPU/PCI GPU discovery, driver health, and GPU telemetry JSON (`ISSUE-19`, `ISSUE-21`).

use super::LiveUccdBackend;
use serde_json::json;
use std::path::Path;
use std::sync::atomic::Ordering;
use ucc_hardware::{classify_manufacturer, dgpu_to_legacy_json, igpu_to_legacy_json};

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
}
