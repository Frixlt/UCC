// SPDX-License-Identifier: GPL-3.0-or-later

//! Built-in profile classification, ODM profile code mapping, and hardware readback synthesis (`ISSUE-01`, `ISSUE-08`).

use super::LiveUccdBackend;
use std::path::Path;
use ucc_config::{
    default_high_performance_profile, default_max_energy_save_profile, default_office_profile,
    default_quiet_profile,
};
use ucc_core::UccProfile;
use ucc_hardware::{DeviceVendor, PlatformBackend, PlatformCapabilities, Sysfs};

pub(super) fn is_builtin_profile_id(id: &str) -> bool {
    static BUILTIN_IDS: std::sync::OnceLock<[String; 4]> = std::sync::OnceLock::new();
    let ids = BUILTIN_IDS.get_or_init(|| {
        [
            default_quiet_profile().id,
            default_office_profile().id,
            default_high_performance_profile().id,
            default_max_energy_save_profile().id,
        ]
    });
    let trimmed = id.trim();
    ids.iter().any(|builtin| builtin == trimmed)
}

pub(super) fn is_builtin_profile_name(name: &str) -> bool {
    let trimmed = name.trim();
    ["Max Energy Save", "Quiet", "Office", "High Performance"]
        .iter()
        .any(|builtin| builtin.eq_ignore_ascii_case(trimmed))
}

fn fallback_odm_profile_code(vendor: DeviceVendor, name: &str) -> Option<i32> {
    let lower = name.trim().to_ascii_lowercase();
    match vendor {
        DeviceVendor::Clevo => match lower.as_str() {
            "quiet" | "silent" => Some(0),
            "power_saving" | "powersave" => Some(1),
            "performance" | "balanced" => Some(2),
            "entertainment" | "overboost" => Some(3),
            _ => lower.parse::<i32>().ok().filter(|v| (0..=3).contains(v)),
        },
        DeviceVendor::Uniwill => match lower.as_str() {
            "power_save" | "powersave" | "quiet" => Some(1),
            "balanced" | "enthusiast" | "office" => Some(2),
            "overboost" | "performance" | "high_performance" | "custom" | "turbo" => Some(3),
            _ => lower.parse::<i32>().ok().filter(|v| (1..=3).contains(v)),
        },
        DeviceVendor::Unsupported => None,
    }
}

impl LiveUccdBackend {
    pub(super) fn resolve_odm_profile_code(&self, name: &str) -> Option<i32> {
        let code = fallback_odm_profile_code(self.capabilities.device.vendor, name)?;
        if self.capabilities.device.vendor == DeviceVendor::Uniwill
            && self.capabilities.perf_profiles_available == 2
        {
            return Some(code.min(2));
        }
        Some(code)
    }

    fn odm_profile_name_for_code(capabilities: &PlatformCapabilities, code: i32) -> Option<String> {
        let names = match capabilities.device.vendor {
            DeviceVendor::Clevo if capabilities.perf_profiles_available > 0 => vec![
                "quiet".to_string(),
                "power_saving".to_string(),
                "performance".to_string(),
                "entertainment".to_string(),
            ],
            DeviceVendor::Uniwill if capabilities.perf_profiles_available >= 2 => {
                let mut v = vec!["power_save".to_string(), "enthusiast".to_string()];
                if capabilities.perf_profiles_available >= 3 {
                    v.push("overboost".to_string());
                }
                v
            }
            _ => Vec::new(),
        };
        names
            .into_iter()
            .find(|n| fallback_odm_profile_code(capabilities.device.vendor, n) == Some(code))
    }

    #[allow(clippy::too_many_arguments)]
    fn populate_profile_from_hw_readback(
        profile: &mut UccProfile,
        platform: &dyn PlatformBackend,
        sysfs: &dyn Sysfs,
        sys_root: &Path,
        capabilities: &PlatformCapabilities,
        preserve_empty_tdps: bool,
        ec_poisoned: bool,
        sysfs_cpu_poisoned: bool,
    ) {
        if !ec_poisoned
            && platform.is_available()
            && capabilities.tdp_channels > 0
            && (!preserve_empty_tdps || !profile.odm_power_limits.is_empty())
        {
            let target_len = if preserve_empty_tdps {
                profile
                    .odm_power_limits
                    .len()
                    .min(capabilities.tdp_channels)
            } else {
                capabilities.tdp_channels
            };
            let mut read_tdps = Vec::with_capacity(target_len);
            let mut all_ok = true;
            for idx in 0..target_len {
                match platform.read_tdp(idx) {
                    Ok(w) => match u32::try_from(w) {
                        Ok(u) => read_tdps.push(u),
                        Err(_) => {
                            all_ok = false;
                            break;
                        }
                    },
                    Err(_) => {
                        all_ok = false;
                        break;
                    }
                }
            }
            if all_ok {
                profile.odm_power_limits = read_tdps;
            }
        }
        if !ec_poisoned && platform.is_available() && capabilities.perf_profiles_available > 0 {
            if let Ok(code) = platform.read_perf_profile() {
                if let Some(name) = Self::odm_profile_name_for_code(capabilities, code) {
                    profile.odm_profile_name = Some(name);
                }
            }
        }
        if !sysfs_cpu_poisoned {
            let cpu_root = sys_root.join("sys/devices/system/cpu");
            if let Ok(nt) = sysfs.read(&cpu_root.join("intel_pstate/no_turbo")) {
                profile.cpu.no_turbo = nt.trim() == "1";
            } else if let Ok(boost) = sysfs.read(&cpu_root.join("cpufreq/boost")) {
                profile.cpu.no_turbo = boost.trim() == "0";
            }
            if let Ok(hwp) = sysfs.read(&cpu_root.join("intel_pstate/hwp_dynamic_boost")) {
                profile.cpu.hwp_dynamic_boost = hwp.trim() == "1";
            }
            if let Some((_, first_cpu)) = Self::discover_all_cpu_dirs_for(sysfs, sys_root)
                .into_iter()
                .find(|(_, dir)| {
                    sysfs
                        .read(&dir.join("online"))
                        .map(|v| v.trim() != "0")
                        .unwrap_or(true)
                })
            {
                let cpufreq = first_cpu.join("cpufreq");
                if let Ok(gov) = sysfs.read(&cpufreq.join("scaling_governor")) {
                    let g = gov.trim();
                    if !g.is_empty() {
                        profile.cpu.governor = g.to_string();
                    }
                }
                if let Ok(epp) = sysfs.read(&cpufreq.join("energy_performance_preference")) {
                    let e = epp.trim();
                    if !e.is_empty() {
                        profile.cpu.energy_performance_preference = e.to_string();
                    }
                }
            }
        }
    }

    pub(super) fn build_unapplied_hardware_profile(
        platform: &dyn PlatformBackend,
        sysfs: &dyn Sysfs,
        sys_root: &Path,
        capabilities: &PlatformCapabilities,
    ) -> UccProfile {
        let mut profile = UccProfile::new("unapplied", "Hardware Baseline (Unapplied)");
        profile.description =
            "Confirmed hardware readback (configured profile not yet applied)".to_string();
        Self::populate_profile_from_hw_readback(
            &mut profile,
            platform,
            sysfs,
            sys_root,
            capabilities,
            false,
            false,
            false,
        );
        profile
    }

    pub(super) fn sync_active_profile_from_hw_readback(&self) {
        let mut snapshot = self.read_rw(&self.active_profile).clone();
        let suspending = self
            .cooler_suspending
            .load(std::sync::atomic::Ordering::SeqCst);
        Self::populate_profile_from_hw_readback(
            &mut snapshot,
            self.platform.as_ref(),
            self.sysfs.as_ref(),
            &self.sys_root,
            &self.capabilities,
            true,
            self.is_ec_poisoned() || suspending,
            self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu) || suspending,
        );
        // Update only readback-owned fields in place so concurrent orthogonal mutations
        // (e.g., webcam, water cooler, or cTGP direct setters) are never clobbered.
        let mut active = self.write_rw(&self.active_profile);
        active.odm_power_limits = snapshot.odm_power_limits;
        active.odm_profile_name = snapshot.odm_profile_name;
        active.cpu.no_turbo = snapshot.cpu.no_turbo;
        active.cpu.hwp_dynamic_boost = snapshot.cpu.hwp_dynamic_boost;
        active.cpu.governor = snapshot.cpu.governor;
        active.cpu.energy_performance_preference = snapshot.cpu.energy_performance_preference;
    }
}
