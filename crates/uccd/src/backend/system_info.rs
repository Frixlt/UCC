// SPDX-License-Identifier: GPL-3.0-or-later

//! Cached system info, DMI/CPU/PCI GPU discovery, driver health, and GPU telemetry JSON (`ISSUE-19`, `ISSUE-21`).

use super::LiveUccdBackend;
use serde_json::json;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

static HOST_KERNEL_RELEASE: OnceLock<String> = OnceLock::new();

struct ModinfoCacheEntry {
    cached_at_ns: u64,
    kernel: String,
    module: &'static str,
    srcversion: Option<String>,
}
static MODINFO_CACHE: OnceLock<Mutex<Option<ModinfoCacheEntry>>> = OnceLock::new();
const MODINFO_CACHE_TTL_NS: u64 = 60 * 1_000_000_000;
const MODINFO_TIMEOUT: Duration = Duration::from_secs(2);
use ucc_hardware::{classify_manufacturer, dgpu_to_legacy_json_string, igpu_to_legacy_json_string};

fn read_small_regular_file_nofollow(path: &Path, max_bytes: u64) -> Option<String> {
    use std::io::Read as _;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_CLOEXEC|O_NONBLOCK sysfs read wrapper
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                nix::libc::O_NONBLOCK
                    | nix::libc::O_NOCTTY
                    | nix::libc::O_CLOEXEC
                    | nix::libc::O_NOFOLLOW,
            )
            .open(path)
            .ok()?
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        #[allow(clippy::disallowed_methods)] // FILE_FLAG_OPEN_REPARSE_POINT + attribute re-check
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let m = f.metadata().ok()?;
        if (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return None;
        }
        f
    };
    #[cfg(all(not(unix), not(windows)))]
    #[allow(clippy::disallowed_methods)] // non-Unix/non-Windows bounded read fallback
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut buf = String::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_string(&mut buf)
        .ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    Some(buf)
}

#[cfg(unix)]
fn read_nixos_store_symlink_file(
    path: &Path,
    allowed_store_prefix: &Path,
    require_root_uid: bool,
    max_bytes: u64,
) -> Option<String> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    // Only allow symlink resolution for NixOS `/run/current-system/sw/.../installed_version`
    // pointing to a root-owned regular file inside `/nix/store/`.
    let path_str = path.to_string_lossy();
    if !path_str.contains("/run/current-system/sw/")
        || path.file_name().and_then(|n| n.to_str()) != Some("installed_version")
    {
        return None;
    }
    let canon = std::fs::canonicalize(path).ok()?;
    if !canon.starts_with(allowed_store_prefix)
        || canon.file_name().and_then(|n| n.to_str()) != Some("installed_version")
    {
        return None;
    }
    #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_CLOEXEC|O_NONBLOCK canonical sysfs read
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            nix::libc::O_NONBLOCK
                | nix::libc::O_NOCTTY
                | nix::libc::O_CLOEXEC
                | nix::libc::O_NOFOLLOW,
        )
        .open(&canon)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes || (require_root_uid && meta.uid() != 0) {
        return None;
    }
    let mut buf = String::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_string(&mut buf)
        .ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    Some(buf)
}

fn read_installed_version_marker(path: &Path, max_bytes: u64) -> Option<String> {
    if let Some(val) = read_small_regular_file_nofollow(path, max_bytes) {
        return Some(val);
    }
    #[cfg(unix)]
    {
        read_nixos_store_symlink_file(path, Path::new("/nix/store"), true, max_bytes)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

impl LiveUccdBackend {
    fn read_dmi_field(&self, field: &str) -> String {
        self.sysfs
            .read(&self.sys_root.join("sys/class/dmi/id").join(field))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn read_cpu_model(&self) -> String {
        let raw = self.sysfs.read(&self.sys_root.join("proc/cpuinfo"));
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

    fn parse_pci_hex(raw: &str) -> Option<u32> {
        let trimmed = raw.trim();
        let hex = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        u32::from_str_radix(hex, 16).ok()
    }

    fn decode_pci_name(raw: &str, vendor: u32) -> String {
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

    fn lookup_pci_ids_in_text(text: &str, vendor: u32, device: u32) -> Option<String> {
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
        use std::io::{BufRead as _, Read as _};
        const MAX_PCI_IDS_BYTES: u64 = 4 * 1024 * 1024;
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt as _;
            // Do not pass O_NOFOLLOW: pci.ids is commonly a symlink on Debian/Ubuntu/NixOS.
            #[allow(clippy::disallowed_methods)] // O_NONBLOCK|O_NOCTTY|O_CLOEXEC procfs/sysfs read
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY | nix::libc::O_CLOEXEC)
                .open(path)
                .ok()?
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
            #[allow(clippy::disallowed_methods)]
            // FILE_FLAG_OPEN_REPARSE_POINT + attribute re-check
            let f = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
                .ok()?;
            let m = f.metadata().ok()?;
            if (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return None;
            }
            f
        };
        #[cfg(all(not(unix), not(windows)))]
        #[allow(clippy::disallowed_methods)] // non-Unix/non-Windows bounded read fallback
        let file = std::fs::File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut reader = std::io::BufReader::new(file.take(MAX_PCI_IDS_BYTES));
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

    fn lookup_pci_ids(&self, vendor: u32, device: u32) -> Option<String> {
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
            return None;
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

    fn read_pci_gpu_product_name(&self, dev_dir: &Path) -> Option<String> {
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

    fn read_nvidia_gpu_information_model(&self, bdf: &str) -> Option<String> {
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

    fn detect_pci_gpus(&self) -> (String, String) {
        let pci_dir = self.sys_root.join("sys/bus/pci/devices");
        let Ok(mut entries) = self.sysfs.read_dir(&pci_dir) else {
            return (String::new(), String::new());
        };
        entries.sort();
        let mut gpus: Vec<(u32, u32, u32, bool, String)> = Vec::new();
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
            gpus.push((vendor, base_class, bus, is_boot_vga, model));
        }

        let is_amd_dgpu_name = |name: &str| {
            let lower = name.to_ascii_lowercase();
            [
                "radeon rx",
                "radeon pro",
                "navi",
                "firepro",
                "instinct",
                "radeon vii",
            ]
            .iter()
            .any(|kw| lower.contains(kw))
        };
        let is_amd_apu_name = |name: &str| {
            if is_amd_dgpu_name(name) {
                return false;
            }
            let lower = name.to_ascii_lowercase();
            [
                "radeon graphics",
                "phoenix",
                "rembrandt",
                "raphael",
                "hawk point",
                "strix",
                "cezanne",
                "lucienne",
                "renoir",
                "vega",
                "610m",
                "660m",
                "680m",
                "740m",
                "760m",
                "780m",
                "880m",
                "890m",
                "apu",
            ]
            .iter()
            .any(|kw| lower.contains(kw))
        };
        let has_intel_igpu = gpus
            .iter()
            .any(|(vendor, _, bus, _, _)| *vendor == 0x8086 && *bus == 0);
        let has_non_amd_dgpu = gpus
            .iter()
            .any(|(vendor, _, bus, _, _)| *vendor == 0x10de || (*vendor == 0x8086 && *bus != 0));
        let has_named_amd_apu = gpus.iter().any(|(vendor, base_class, bus, _, model)| {
            *vendor == 0x1002 && (*bus == 0 || (*base_class == 0x030000 && is_amd_apu_name(model)))
        });

        let mut igpu_model = String::new();
        let mut dgpu_model = String::new();
        for (vendor, base_class, bus, is_boot_vga, model) in gpus {
            let is_igpu = match vendor {
                0x8086 => bus == 0,
                0x1002 => {
                    if bus == 0 {
                        true
                    } else if has_intel_igpu || is_amd_dgpu_name(&model) {
                        false
                    } else {
                        base_class == 0x030000
                            && (is_amd_apu_name(&model)
                                || (!has_named_amd_apu && (is_boot_vga || has_non_amd_dgpu)))
                    }
                }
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
        let fallback_info;
        let info = if let Some(cached) = self.cached_system_info.get() {
            cached
        } else {
            let sysfs_blocked = || {
                self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            };
            let probed = if sysfs_blocked() {
                None
            } else if let Some(_op_guard) = self.enter_worker_hw_op() {
                if sysfs_blocked() {
                    None
                } else {
                    let sv = self.read_dmi_field("sys_vendor");
                    let bv = if sysfs_blocked() {
                        String::new()
                    } else {
                        self.read_dmi_field("board_vendor")
                    };
                    let bn = if sysfs_blocked() {
                        String::new()
                    } else {
                        self.read_dmi_field("board_name")
                    };
                    let sku = if sysfs_blocked() {
                        String::new()
                    } else {
                        self.read_dmi_field("product_sku")
                    };
                    let mfg = classify_manufacturer(&sv, &bv);
                    let cpu = if sysfs_blocked() {
                        String::new()
                    } else {
                        self.read_cpu_model()
                    };
                    let (igpu, dgpu) = if sysfs_blocked() {
                        (String::new(), String::new())
                    } else {
                        self.detect_pci_gpus()
                    };
                    if sysfs_blocked() {
                        None
                    } else {
                        let _ = self
                            .cached_system_info
                            .set((sv, bv, bn, sku, mfg, cpu, igpu, dgpu));
                        self.cached_system_info.get()
                    }
                }
            } else {
                None
            };
            if let Some(cached) = probed {
                cached
            } else {
                fallback_info = (
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    classify_manufacturer("", ""),
                    String::new(),
                    String::new(),
                    String::new(),
                );
                &fallback_info
            }
        };
        let (
            sys_vendor,
            board_vendor,
            board_name,
            product_sku,
            manufacturer,
            cpu_model,
            pci_igpu,
            pci_dgpu,
        ) = info;

        let (fallback_dgpu, fallback_igpu) = if pci_dgpu.is_empty() || pci_igpu.is_empty() {
            let guard = self.read_rw(&self.latest_telemetry);
            let dgpu = guard
                .as_ref()
                .and_then(|s| s.dgpu.as_ref())
                .map(|d| d.vendor.as_str())
                .filter(|&v| v != "unknown")
                .unwrap_or("");
            let igpu = guard
                .as_ref()
                .and_then(|s| s.igpu.as_ref())
                .map(|g| g.vendor.as_str())
                .filter(|&v| v != "unknown")
                .unwrap_or("");
            (dgpu, igpu)
        } else {
            ("", "")
        };
        let dgpu_model: &str = if !pci_dgpu.is_empty() {
            pci_dgpu.as_str()
        } else {
            fallback_dgpu
        };
        let igpu_model: &str = if !pci_igpu.is_empty() {
            pci_igpu.as_str()
        } else {
            fallback_igpu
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
            let ec_blocked = || {
                self.write_aborted_by_shutdown()
                    || self.is_ec_poisoned()
                    || self.cooler_suspending.load(Ordering::SeqCst)
            };
            let _op_guard = if ec_blocked() {
                None
            } else {
                self.enter_worker_hw_op()
            };
            if _op_guard.is_some() && !ec_blocked() && self.platform.is_available() {
                if let Some((min, max)) = self.platform.dynamic_boost_range_w() {
                    obj.insert("dynamicBoostRangeW".into(), json!([min, max]));
                }
                if let Ok(info) = self.platform.read_power_adapter_info() {
                    obj.insert(
                        "powerAdapter".into(),
                        json!({
                            "dcConnected": info.dc_connected,
                            "usbPdConnected": info.usb_pd_connected,
                            "dcWatts": info.dc_watts,
                            "usbPdWatts": info.usb_pd_watts,
                            "voltageMv": info.voltage_mv,
                            "eprActive": info.epr_active,
                            "turboSupported": info.turbo_supported,
                        }),
                    );
                }
                if let Ok(bat_ec) = self.platform.read_battery_ec_info() {
                    let temp_c = bat_ec
                        .temp_deci_k
                        .map(|dk| ((f64::from(dk) * 0.1 - 273.15) * 10.0).round() / 10.0);
                    obj.insert(
                        "batteryEc".into(),
                        json!({
                            "cellVoltagesMv": bat_ec.cell_voltages_mv,
                            "packVoltageMv": bat_ec.pack_voltage_mv,
                            "cycleCount": bat_ec.cycle_count,
                            "tempC": temp_c,
                        }),
                    );
                }
            }
            let tcc_offset_res = if _op_guard.is_none() || ec_blocked() {
                Err(ucc_hardware::PlatformError::Unavailable)
            } else {
                self.platform.read_tcc_offset()
            };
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
            let cached_rpm_json = {
                let rpms = self.read_rw(&self.latest_fan_rpms);
                if rpms.is_empty() {
                    None
                } else if rpms.iter().any(Option::is_some) {
                    Some(Some(json!(&*rpms)))
                } else {
                    Some(None)
                }
            };
            match cached_rpm_json {
                Some(Some(val)) => {
                    obj.insert("realRpm".to_string(), val);
                }
                Some(None) => {}
                None if _op_guard.is_some() && !ec_blocked() => {
                    let rpms = self.sample_fan_rpms(self.capabilities.device.number_of_fans);
                    if rpms.iter().any(Option::is_some) {
                        obj.insert("realRpm".to_string(), json!(rpms));
                    }
                }
                None => {}
            }
            if _op_guard.is_some() && !ec_blocked() {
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
        }
        payload.to_string()
    }

    fn query_modinfo_srcversion_cached(
        &self,
        kernel: &str,
        module_name: &'static str,
    ) -> Option<String> {
        const MODINFO_BINS: [&str; 4] = [
            "/usr/sbin/modinfo",
            "/sbin/modinfo",
            "/usr/bin/modinfo",
            "/run/current-system/sw/bin/modinfo",
        ];

        let now_ns = self.facade.clock().awake_now().as_nanos();
        let cache = MODINFO_CACHE.get_or_init(|| Mutex::new(None));
        {
            let guard = self.lock_mutex(cache);
            if let Some(ref entry) = *guard {
                if entry.kernel == kernel
                    && entry.module == module_name
                    && now_ns >= entry.cached_at_ns
                    && now_ns.saturating_sub(entry.cached_at_ns) < MODINFO_CACHE_TTL_NS
                {
                    return entry.srcversion.clone();
                }
            }
        }

        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        let mut result = None;
        let mut aborted = false;
        #[allow(clippy::disallowed_methods)] // static MODINFO_BINS lookup
        if let Some(bin) = MODINFO_BINS.into_iter().find(|p| Path::new(p).is_file()) {
            match std::process::Command::new(bin)
                .args(["-k", kernel, "-F", "srcversion", module_name])
                .env_remove("LD_PRELOAD")
                .env_remove("LD_LIBRARY_PATH")
                .env_remove("LD_AUDIT")
                .env(
                    "PATH",
                    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                )
                .env("LANG", "C")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    const MAX_MODINFO_STDOUT_BYTES: u64 = 64 * 1024;
                    use crate::backend::READER_DRAIN_TIMEOUT;
                    let reader = child.stdout.take().and_then(|stdout| {
                        let (tx, rx) = std::sync::mpsc::sync_channel(1);
                        std::thread::Builder::new()
                            .name("modinfo-read".into())
                            .spawn(move || {
                                let mut buf = Vec::new();
                                let mut limited =
                                    std::io::Read::take(stdout, MAX_MODINFO_STDOUT_BYTES);
                                let _ = std::io::Read::read_to_end(&mut limited, &mut buf);
                                drop(limited);
                                let _ = tx.send(buf);
                            })
                            .map_err(|err| {
                                tracing::warn!(
                                    worker = "modinfo-read",
                                    error = %err,
                                    "Failed to spawn stdout reader thread"
                                );
                            })
                            .ok()
                            .map(|handle| (handle, rx))
                    });
                    let deadline = self.clock.now() + MODINFO_TIMEOUT;
                    let mut exit_status = None;
                    loop {
                        match child.try_wait() {
                            Ok(Some(status)) => {
                                exit_status = Some(status);
                                break;
                            }
                            Ok(None) => {
                                if sysfs_blocked() {
                                    aborted = true;
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break;
                                }
                                if self.clock.now() >= deadline {
                                    aborted = true;
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(15));
                            }
                            Err(_) => {
                                aborted = true;
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                        }
                    }
                    // Only collect stdout when the child exited normally, and bound the wait so a
                    // grandchild holding the pipe fd open cannot block forever on `handle.join()`.
                    let stdout_bytes = if exit_status.is_some() {
                        let drained =
                            super::drain_reader_thread("modinfo", reader, READER_DRAIN_TIMEOUT);
                        if drained.is_none() {
                            aborted = true;
                        }
                        drained
                    } else {
                        drop(reader);
                        None
                    };
                    if let (Some(status), Some(bytes)) = (exit_status, stdout_bytes) {
                        if status.success() {
                            result = String::from_utf8(bytes)
                                .ok()
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty());
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, module = %module_name, "Failed to spawn modinfo");
                    aborted = true;
                }
            }
        }

        if !aborted && !sysfs_blocked() {
            let cached_at_ns = self.facade.clock().awake_now().as_nanos();
            *self.lock_mutex(cache) = Some(ModinfoCacheEntry {
                cached_at_ns,
                kernel: kernel.to_string(),
                module: module_name,
                srcversion: result.clone(),
            });
        }
        result
    }

    pub(super) fn get_driver_health_json_impl(&self) -> String {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        let _op_guard = if sysfs_blocked() {
            None
        } else {
            self.enter_worker_hw_op()
        };
        let allow_sysfs = || _op_guard.is_some() && !sysfs_blocked();
        let mut issues = Vec::<String>::new();
        let kind = self.platform.kind();
        let is_host_root = self.sys_root == Path::new("/");
        let dev_node_exists = |rel: &str| -> Option<bool> {
            if !allow_sysfs() {
                return None;
            }
            let path = self.sys_root.join(rel);
            #[allow(clippy::disallowed_methods)] // sysfs node presence check
            let exists = if is_host_root {
                path.exists()
            } else {
                path.exists() || self.sysfs.exists(&path)
            };
            if allow_sysfs() {
                Some(exists)
            } else {
                None
            }
        };
        let is_windows_wmi = kind == ucc_hardware::PlatformBackendKind::WindowsWmi
            || (cfg!(windows) && kind == ucc_hardware::PlatformBackendKind::Unsupported);
        let (is_uwcc, uwcc_module_exists, uwcc_dev_exists, uwcc_module_name) = if !is_windows_wmi
            && matches!(
                kind,
                ucc_hardware::PlatformBackendKind::Uwcc
                    | ucc_hardware::PlatformBackendKind::Unsupported
            ) {
            let uwcc_rs_dir = self.sys_root.join("sys/module/uwcc_rs");
            let uwcc_dir = self.sys_root.join("sys/module/uwcc");
            let uwcc_rs_exists = if allow_sysfs() {
                let exists =
                    self.sysfs.exists(&uwcc_rs_dir) || self.sysfs.read_dir(&uwcc_rs_dir).is_ok();
                allow_sysfs().then_some(exists)
            } else {
                None
            };
            let module_exists = match uwcc_rs_exists {
                Some(true) => Some(true),
                Some(false) => {
                    if allow_sysfs() {
                        let exists =
                            self.sysfs.exists(&uwcc_dir) || self.sysfs.read_dir(&uwcc_dir).is_ok();
                        allow_sysfs().then_some(exists)
                    } else {
                        None
                    }
                }
                None => None,
            };
            let module_name = if uwcc_rs_exists == Some(true) {
                "uwcc_rs"
            } else {
                "uwcc"
            };
            let dev_exists = dev_node_exists("dev/uwcc");
            let uwcc_active = if kind == ucc_hardware::PlatformBackendKind::Uwcc {
                true
            } else {
                let settings_choice = self.read_rw(&self.settings).platform_backend.clone();
                let env_override = std::env::var(super::ENV_PLATFORM_BACKEND).ok();
                let selection = super::resolve_platform_backend_choice(
                    env_override.as_deref(),
                    settings_choice.as_deref(),
                );
                let configured_uwcc = selection == ucc_hardware::PlatformBackendSelection::Uwcc
                    || (selection == ucc_hardware::PlatformBackendSelection::Auto
                        && allow_sysfs()
                        && (self
                            .sysfs
                            .exists(&self.sys_root.join("usr/lib/modules-load.d/uwcc_rs.conf"))
                            || self
                                .sysfs
                                .exists(&self.sys_root.join("etc/modules-load.d/uwcc_rs.conf"))
                            || self.sysfs.exists(
                                &self
                                    .sys_root
                                    .join("usr/lib/modprobe.d/uwcc-blacklist-tuxedo.conf"),
                            )));
                module_exists == Some(true) || dev_exists == Some(true) || configured_uwcc
            };
            (uwcc_active, module_exists, dev_exists, module_name)
        } else {
            (false, None, None, "uwcc_rs")
        };
        if is_windows_wmi {
            if !self.platform.is_available() {
                issues.push(
                    "Аппаратный интерфейс Windows WMI/EC (AcpiTest_MULong) недоступен.".to_string(),
                );
            }
        } else if is_uwcc {
            if (is_host_root || !self.platform.is_available())
                && uwcc_module_exists == Some(false)
                && uwcc_dev_exists == Some(false)
            {
                issues.push(
                    "Не загружен аппаратный драйвер UWCC (/dev/uwcc): датчики и управление вентиляторами недоступны."
                        .to_string(),
                );
            } else if uwcc_module_exists == Some(true) && uwcc_dev_exists == Some(false) {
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
            let module_exists = if allow_sysfs() {
                let exists = self
                    .sysfs
                    .exists(&self.sys_root.join("sys/module/tuxedo_io"));
                allow_sysfs().then_some(exists)
            } else {
                None
            };
            let dev_exists = dev_node_exists("dev/tuxedo_io");
            if is_host_root && module_exists == Some(false) {
                issues.push(
                    "Не загружен аппаратный драйвер TUXEDO: датчики, вентиляторы и часть управления недоступны. Проверьте сборку DKMS для текущего ядра."
                        .to_string(),
                );
            } else if is_host_root && module_exists == Some(true) && dev_exists == Some(false) {
                issues.push(
                    "Драйвер TUXEDO загружен, но аппаратный интерфейс /dev/tuxedo_io отсутствует."
                        .to_string(),
                );
            } else if is_host_root
                && module_exists == Some(true)
                && dev_exists == Some(true)
                && !self.platform.is_available()
            {
                issues.push(
                    "Служба запущена без рабочего аппаратного интерфейса. После загрузки драйвера перезапустите uccd.service."
                        .to_string(),
                );
            } else if !is_host_root && module_exists == Some(true) && dev_exists == Some(false) {
                issues.push(
                    "Драйвер TUXEDO загружен, но аппаратный интерфейс /dev/tuxedo_io отсутствует."
                        .to_string(),
                );
            } else if !self.platform.is_available()
                && (!is_host_root || (module_exists.is_none() && dev_exists.is_none()))
            {
                issues.push(
                    "Не загружен аппаратный драйвер TUXEDO: датчики, вентиляторы и часть управления недоступны. Проверьте сборку DKMS для текущего ядра."
                        .to_string(),
                );
            }
        }

        if !is_windows_wmi {
            let board_name: std::borrow::Cow<'_, str> = match self.cached_system_info.get() {
                Some(c) => std::borrow::Cow::Borrowed(c.2.as_str()),
                None if allow_sysfs() => std::borrow::Cow::Owned(self.read_dmi_field("board_name")),
                None => std::borrow::Cow::Borrowed(""),
            };
            if allow_sysfs()
                && matches!(
                    board_name.as_ref(),
                    "YAOSHI Series-X6AR55xY" | "X6AR55xY" | "X6AR5xxY"
                )
            {
                let leds_dir = self.sys_root.join("sys/class/leds");
                let has_sysfs_kbd = self.sysfs.read_dir(&leds_dir).is_ok_and(|entries| {
                    entries.iter().any(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("rgb:kbd_backlight"))
                    })
                });
                let has_kbd = has_sysfs_kbd || self.lock_mutex(&self.keyboard_ctrl).is_available();
                if !has_kbd && allow_sysfs() {
                    issues.push("Не обнаружен драйвер RGB-клавиатуры ITE 8291.".to_string());
                }
                if allow_sysfs() {
                    let has_sysfs_lightbar = self
                        .sysfs
                        .exists(&leds_dir.join("rgb:lightbar/multi_intensity"))
                        || self
                            .sysfs
                            .exists(&leds_dir.join("lightbar/multi_intensity"));
                    let has_lightbar =
                        has_sysfs_lightbar || self.lock_mutex(&self.lightbar_ctrl).is_available();
                    if !has_lightbar && allow_sysfs() {
                        issues.push("Не обнаружен аппаратный интерфейс Lightbar.".to_string());
                    }
                }
            }
        }

        let kernel_owned: Option<String>;
        let kernel: &str = if is_host_root {
            if let Some(cached) = HOST_KERNEL_RELEASE.get() {
                cached.as_str()
            } else if allow_sysfs() {
                let probed = self
                    .sysfs
                    .read(&self.sys_root.join("proc/sys/kernel/osrelease"))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if let Some(val) = probed {
                    if allow_sysfs() {
                        let _ = HOST_KERNEL_RELEASE.set(val);
                        HOST_KERNEL_RELEASE.get().map(String::as_str).unwrap_or("")
                    } else {
                        ""
                    }
                } else {
                    ""
                }
            } else {
                ""
            }
        } else if allow_sysfs() {
            kernel_owned = Some(
                self.sysfs
                    .read(&self.sys_root.join("proc/sys/kernel/osrelease"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default(),
            );
            kernel_owned.as_deref().unwrap_or_default()
        } else {
            ""
        };
        // #50: Detect stale running `uccd` userspace or `uwcc_rs` kernel module after package upgrade.
        let running_uccd_version = env!("CARGO_PKG_VERSION").to_string();
        let installed_uccd_version = if allow_sysfs() {
            let marker = self.sys_root.join("usr/share/ucc/installed_version");
            let raw = if is_host_root {
                read_installed_version_marker(&marker, 64)
            } else {
                read_installed_version_marker(&marker, 64).or_else(|| self.sysfs.read(&marker).ok())
            };
            raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        } else {
            None
        };
        let exe_deleted = is_host_root
            && allow_sysfs()
            && std::fs::read_link("/proc/self/exe")
                .ok()
                .is_some_and(|p| p.to_string_lossy().ends_with(" (deleted)"));
        let version_mismatch = installed_uccd_version
            .as_deref()
            .is_some_and(|inst| inst != running_uccd_version);
        let pending_restart = exe_deleted || version_mismatch;
        if pending_restart {
            if let Some(inst_ver) = installed_uccd_version
                .as_deref()
                .filter(|_| version_mismatch)
            {
                issues.push(format!(
                    "Запущена устаревшая версия uccd ({running_uccd_version}, установлена {inst_ver}). Перезапустите uccd.service."
                ));
            } else {
                issues.push(format!(
                    "Исполняемый файл uccd ({running_uccd_version}) был обновлён на диске. Перезапустите uccd.service."
                ));
            }
        }

        let loaded_driver_srcversion = if is_uwcc && allow_sysfs() {
            self.sysfs
                .read(
                    &self
                        .sys_root
                        .join(format!("sys/module/{uwcc_module_name}/srcversion")),
                )
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let installed_driver_srcversion = if is_uwcc && allow_sysfs() {
            let marker = self.sys_root.join("run/ucc/installed_uwcc_srcversion");
            read_small_regular_file_nofollow(&marker, 128)
                .or_else(|| self.sysfs.read(&marker).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if is_host_root
                        && uwcc_module_exists == Some(true)
                        && !kernel.is_empty()
                        && allow_sysfs()
                    {
                        self.query_modinfo_srcversion_cached(kernel, uwcc_module_name)
                    } else {
                        None
                    }
                })
        } else {
            None
        };
        let pending_reboot = matches!(
            (&loaded_driver_srcversion, &installed_driver_srcversion),
            (Some(loaded), Some(installed)) if loaded != installed
        );
        if pending_reboot {
            issues.push(format!(
                "Загруженный модуль ядра {uwcc_module_name} отличается от установленной версии пакета. Перезагрузите систему или перезагрузите модуль."
            ));
        }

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
        let (deadman_supported, deadman_status, deadman_warning) = if is_uwcc {
            classify_uwcc_deadman_health(self.uwcc_info)
        } else if is_windows_wmi {
            (
                false,
                "unsupported_windows_preview_fail_closed",
                "Windows preview fail-closed: manual fan control disabled until signed KMDF driver / HIL G-WIN-FAN.",
            )
        } else if self.platform.capabilities().device.fan_control {
            (true, "supported", "")
        } else {
            (false, "not_applicable", "")
        };
        json!({
            "healthy": healthy,
            "kernel": kernel,
            "issues": issues,
            "message": message,
            "startupState": self.startup_state_label(),
            "platformBackend": self.platform_backend_name(),
            "deadman_supported": deadman_supported,
            "deadman_status": deadman_status,
            "deadman_warning": deadman_warning,
            "runningUccdVersion": running_uccd_version,
            "installedUccdVersion": installed_uccd_version.as_deref().unwrap_or("unknown"),
            "loadedDriverSrcversion": loaded_driver_srcversion.as_deref().unwrap_or("unknown"),
            "installedDriverSrcversion": installed_driver_srcversion.as_deref().unwrap_or("unknown"),
            "pendingRestart": pending_restart,
            "pendingReboot": pending_reboot,
        })
        .to_string()
    }

    pub(super) fn get_dgpu_info_values_json_impl(&self) -> String {
        const UNKNOWN_DGPU_JSON: &str = r#"{"vendor":"unknown","temp":-1.0,"coreFrequency":-1.0,"maxCoreFrequency":-1.0,"powerDraw":-1.0,"perfLimitReason":"","grClockOffsetMHz":-999}"#;

        #[derive(serde::Serialize)]
        struct UnknownDGpuDto {
            vendor: &'static str,
            temp: f64,
            #[serde(rename = "coreFrequency")]
            core_frequency: f64,
            #[serde(rename = "maxCoreFrequency")]
            max_core_frequency: f64,
            #[serde(rename = "powerDraw")]
            power_draw: f64,
            #[serde(rename = "perfLimitReason")]
            perf_limit_reason: &'static str,
            #[serde(rename = "grClockOffsetMHz")]
            gr_clock_offset_mhz: i64,
            #[serde(rename = "ctgpW", skip_serializing_if = "Option::is_none")]
            ctgp_w: Option<i32>,
            #[serde(rename = "dynamicBoostW", skip_serializing_if = "Option::is_none")]
            dynamic_boost_w: Option<i32>,
        }

        if !self.sensor_data_collection.load(Ordering::SeqCst) {
            return UNKNOWN_DGPU_JSON.to_string();
        }

        let telemetry_snapshot = self.read_rw(&self.latest_telemetry).clone();

        let ec_blocked = || {
            self.write_aborted_by_shutdown()
                || self.is_ec_poisoned()
                || self.cooler_suspending.load(Ordering::SeqCst)
        };
        let (ctgp_w, dynamic_boost_w) = if self.platform.is_available() && !ec_blocked() {
            if let Some(_op_guard) = self.enter_worker_hw_op() {
                if ec_blocked() {
                    (None, None)
                } else {
                    let ctgp = self.platform.read_ctgp_watts().ok();
                    let db = if ec_blocked() {
                        None
                    } else {
                        self.read_platform_dynamic_boost().ok().map(i32::from)
                    };
                    (ctgp, db)
                }
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        if let Some(sample) = telemetry_snapshot.as_ref().and_then(|s| s.dgpu.as_ref()) {
            return dgpu_to_legacy_json_string(sample, ctgp_w, dynamic_boost_w);
        }

        if ctgp_w.is_none() && dynamic_boost_w.is_none() {
            return UNKNOWN_DGPU_JSON.to_string();
        }
        // Return neutral unknown values rather than fabricating vendor = "nvidia" (`t_hw_07`, `ISSUE-21`).
        let unknown = UnknownDGpuDto {
            vendor: "unknown",
            temp: -1.0,
            core_frequency: -1.0,
            max_core_frequency: -1.0,
            power_draw: -1.0,
            perf_limit_reason: "",
            gr_clock_offset_mhz: -999,
            ctgp_w,
            dynamic_boost_w,
        };
        serde_json::to_string(&unknown).unwrap_or_else(|_| UNKNOWN_DGPU_JSON.to_string())
    }

    pub(super) fn get_igpu_info_values_json_impl(&self) -> String {
        const UNKNOWN_IGPU_JSON: &str = r#"{"vendor":"unknown","temp":-1.0,"coreFrequency":-1.0,"maxCoreFrequency":-1.0,"powerDraw":-1.0}"#;

        if self.sensor_data_collection.load(Ordering::SeqCst) {
            let telemetry_snapshot = self.read_rw(&self.latest_telemetry).clone();
            if let Some(sample) = telemetry_snapshot.as_ref().and_then(|s| s.igpu.as_ref()) {
                return igpu_to_legacy_json_string(sample);
            }
        }
        UNKNOWN_IGPU_JSON.to_string()
    }
}

pub(super) fn classify_uwcc_deadman_health(
    uwcc_info: Option<ucc_hardware::uwcc::UwccInfo>,
) -> (bool, &'static str, &'static str) {
    match uwcc_info {
        Some(info)
            if info.api_version == ucc_hardware::uwcc::UWCC_API_VERSION
                && (info.flags & ucc_hardware::uwcc::UWCC_FLAG_HAS_EC) != 0
                && (info.flags & ucc_hardware::uwcc::UWCC_FLAG_HAS_DEADMAN_TOKEN) != 0 =>
        {
            (true, "supported", "")
        }
        Some(info)
            if info.api_version == ucc_hardware::uwcc::UWCC_API_VERSION
                && (info.flags & ucc_hardware::uwcc::UWCC_FLAG_HAS_DEADMAN) != 0 =>
        {
            (
                false,
                "unsupported_legacy_deadman_upgrade_required",
                "Loaded uwcc_rs kernel module uses legacy dead-man UAPI; upgrade/reload uwcc-rs DKMS for C03 kernel-issued token support (manual fan control disabled fail-closed).",
            )
        }
        _ => (
            false,
            "unsupported_dkms_upgrade_required",
            "Kernel dead-man switch unavailable: upgrade uwcc-rs DKMS (manual fan control disabled fail-closed).",
        ),
    }
}

#[cfg(test)]
mod deadman_health_tests {
    use super::classify_uwcc_deadman_health;
    use ucc_hardware::uwcc::{
        UwccInfo, UWCC_API_VERSION, UWCC_FLAG_HAS_DEADMAN, UWCC_FLAG_HAS_DEADMAN_TOKEN,
        UWCC_FLAG_HAS_EC,
    };

    #[test]
    fn uwcc_deadman_health_distinguishes_c03_legacy_and_missing() {
        let matched = UwccInfo {
            api_version: UWCC_API_VERSION,
            project_id: 0x1A,
            ec_version: 0x0105,
            flags: UWCC_FLAG_HAS_EC | UWCC_FLAG_HAS_DEADMAN_TOKEN,
        };
        assert_eq!(
            classify_uwcc_deadman_health(Some(matched)),
            (true, "supported", "")
        );

        let legacy = UwccInfo {
            api_version: UWCC_API_VERSION,
            project_id: 0x1A,
            ec_version: 0x0105,
            flags: UWCC_FLAG_HAS_EC | UWCC_FLAG_HAS_DEADMAN,
        };
        let (supported, status, warning) = classify_uwcc_deadman_health(Some(legacy));
        assert!(!supported);
        assert_eq!(status, "unsupported_legacy_deadman_upgrade_required");
        assert!(warning.contains("C03"));

        let missing = UwccInfo {
            api_version: UWCC_API_VERSION,
            project_id: 0x1A,
            ec_version: 0x0105,
            flags: UWCC_FLAG_HAS_EC,
        };
        let (supported, status, warning) = classify_uwcc_deadman_health(Some(missing));
        assert!(!supported);
        assert_eq!(status, "unsupported_dkms_upgrade_required");
        assert!(!warning.is_empty());

        let version_mismatch = UwccInfo {
            api_version: UWCC_API_VERSION + 1,
            project_id: 0x1A,
            ec_version: 0x0105,
            flags: UWCC_FLAG_HAS_EC | UWCC_FLAG_HAS_DEADMAN_TOKEN,
        };
        let (vm_sup, vm_status, vm_warn) = classify_uwcc_deadman_health(Some(version_mismatch));
        assert!(!vm_sup);
        assert_eq!(vm_status, "unsupported_dkms_upgrade_required");
        assert!(!vm_warn.is_empty());

        let no_ec = UwccInfo {
            api_version: UWCC_API_VERSION,
            project_id: 0x1A,
            ec_version: 0x0105,
            flags: UWCC_FLAG_HAS_DEADMAN_TOKEN,
        };
        let (ne_sup, ne_status, ne_warn) = classify_uwcc_deadman_health(Some(no_ec));
        assert!(!ne_sup);
        assert_eq!(ne_status, "unsupported_dkms_upgrade_required");
        assert!(!ne_warn.is_empty());

        let (none_sup, none_status, none_warn) = classify_uwcc_deadman_health(None);
        assert!(!none_sup);
        assert_eq!(none_status, "unsupported_dkms_upgrade_required");
        assert!(!none_warn.is_empty());
    }

    #[test]
    fn read_small_regular_file_nofollow_reads_regular_and_rejects_symlink_and_oversize() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let regular = tmp.path().join("installed_version");
        std::fs::write(&regular, "1.2.0\n").expect("write regular");
        assert_eq!(
            super::read_small_regular_file_nofollow(&regular, 64).as_deref(),
            Some("1.2.0\n")
        );

        let oversized = tmp.path().join("oversized");
        std::fs::write(&oversized, "x".repeat(128)).expect("write oversized");
        assert_eq!(
            super::read_small_regular_file_nofollow(&oversized, 64),
            None
        );

        #[cfg(unix)]
        {
            let link = tmp.path().join("version_link");
            std::os::unix::fs::symlink(&regular, &link).expect("symlink");
            assert_eq!(super::read_small_regular_file_nofollow(&link, 64), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_nixos_store_symlink_file_allows_store_and_rejects_outside_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let fake_store = tmp
            .path()
            .join("nix/store/abc123-ucc-rusted-1.2.0/share/ucc");
        let fake_sw = tmp.path().join("run/current-system/sw/share/ucc");
        let outside_dir = tmp.path().join("var/tmp");
        std::fs::create_dir_all(&fake_store).expect("mkdir fake_store");
        std::fs::create_dir_all(&fake_sw).expect("mkdir fake_sw");
        std::fs::create_dir_all(&outside_dir).expect("mkdir outside_dir");

        let store_file = fake_store.join("installed_version");
        std::fs::write(&store_file, "1.2.1\n").expect("write store file");
        let sw_link = fake_sw.join("installed_version");
        std::os::unix::fs::symlink(&store_file, &sw_link).expect("symlink to store");

        let store_prefix = std::fs::canonicalize(tmp.path().join("nix/store")).expect("canon");
        assert_eq!(
            super::read_nixos_store_symlink_file(&sw_link, &store_prefix, false, 64).as_deref(),
            Some("1.2.1\n")
        );

        // Symlink pointing outside the allowed store prefix must be rejected.
        let outside_file = outside_dir.join("installed_version");
        std::fs::write(&outside_file, "9.9.9\n").expect("write outside");
        std::fs::remove_file(&sw_link).expect("rm link");
        std::os::unix::fs::symlink(&outside_file, &sw_link).expect("symlink outside");
        assert_eq!(
            super::read_nixos_store_symlink_file(&sw_link, &store_prefix, false, 64),
            None
        );

        // Non-NixOS path must be rejected even if it points inside the store.
        let regular_dir = tmp.path().join("usr/share/ucc");
        std::fs::create_dir_all(&regular_dir).expect("mkdir usr");
        let non_nixos_link = regular_dir.join("installed_version");
        std::os::unix::fs::symlink(&store_file, &non_nixos_link).expect("symlink usr");
        assert_eq!(
            super::read_nixos_store_symlink_file(&non_nixos_link, &store_prefix, false, 64),
            None
        );
    }
}
