// SPDX-License-Identifier: GPL-3.0-or-later

//! Built-in profile classification, ODM profile code mapping, and hardware readback synthesis (`ISSUE-01`, `ISSUE-08`).

use super::LiveUccdBackend;
use std::path::Path;
use std::sync::{atomic::Ordering, Arc};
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

#[derive(Default)]
struct HwReadbackFields {
    odm_power_limits: Option<Vec<u32>>,
    odm_profile_name: Option<String>,
    no_turbo: Option<bool>,
    hwp_dynamic_boost: Option<bool>,
    governor: Option<String>,
    energy_performance_preference: Option<String>,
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
    fn read_hw_readback_fields(
        platform: &dyn PlatformBackend,
        sysfs: &dyn Sysfs,
        sys_root: &Path,
        capabilities: &PlatformCapabilities,
        preserve_empty_tdps: bool,
        existing_tdp_len: usize,
        ec_poisoned: bool,
        sysfs_cpu_poisoned: bool,
    ) -> HwReadbackFields {
        let mut fields = HwReadbackFields::default();
        if !ec_poisoned
            && platform.is_available()
            && capabilities.tdp_channels > 0
            && (!preserve_empty_tdps || existing_tdp_len > 0)
        {
            let target_len = if preserve_empty_tdps {
                existing_tdp_len.min(capabilities.tdp_channels)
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
                fields.odm_power_limits = Some(read_tdps);
            }
        }
        if !ec_poisoned && platform.is_available() && capabilities.perf_profiles_available > 0 {
            if let Ok(code) = platform.read_perf_profile() {
                if let Some(name) = Self::odm_profile_name_for_code(capabilities, code) {
                    fields.odm_profile_name = Some(name);
                }
            }
        }
        if !sysfs_cpu_poisoned {
            let cpu_root = sys_root.join("sys/devices/system/cpu");
            if let Ok(nt) = sysfs.read(&cpu_root.join("intel_pstate/no_turbo")) {
                fields.no_turbo = Some(nt.trim() == "1");
            } else if let Ok(boost) = sysfs.read(&cpu_root.join("cpufreq/boost")) {
                fields.no_turbo = Some(boost.trim() == "0");
            }
            if let Ok(hwp) = sysfs.read(&cpu_root.join("intel_pstate/hwp_dynamic_boost")) {
                fields.hwp_dynamic_boost = Some(hwp.trim() == "1");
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
                        fields.governor = Some(g.to_string());
                    }
                }
                if let Ok(epp) = sysfs.read(&cpufreq.join("energy_performance_preference")) {
                    let e = epp.trim();
                    if !e.is_empty() {
                        fields.energy_performance_preference = Some(e.to_string());
                    }
                }
            }
        }
        fields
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
        let readback = Self::read_hw_readback_fields(
            platform,
            sysfs,
            sys_root,
            capabilities,
            false,
            0,
            false,
            false,
        );
        if let Some(limits) = readback.odm_power_limits {
            profile.odm_power_limits = limits;
        }
        if let Some(name) = readback.odm_profile_name {
            profile.odm_profile_name = Some(name);
        }
        if let Some(no_turbo) = readback.no_turbo {
            profile.cpu.no_turbo = no_turbo;
        }
        if let Some(hwp) = readback.hwp_dynamic_boost {
            profile.cpu.hwp_dynamic_boost = hwp;
        }
        if let Some(governor) = readback.governor {
            profile.cpu.governor = governor;
        }
        if let Some(epp) = readback.energy_performance_preference {
            profile.cpu.energy_performance_preference = epp;
        }
        profile
    }

    pub(super) fn sync_active_profile_from_hw_readback(&self) {
        use std::sync::atomic::Ordering;
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return;
        };
        if self.write_aborted_by_shutdown() {
            return;
        }
        let start_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
        let start_replace_seq = self.active_profile_replace_seq.load(Ordering::SeqCst);
        let start_tdp_seq = self.tdp_write_seq.load(Ordering::SeqCst);
        let start_odm_seq = self.odm_write_seq.load(Ordering::SeqCst);
        let start_cpu_seq = self.cpu_write_seq.load(Ordering::SeqCst);
        let existing_tdp_len = self.read_rw(&self.active_profile).odm_power_limits.len();
        let suspending = self.cooler_suspending.load(Ordering::SeqCst);
        let readback = Self::read_hw_readback_fields(
            self.platform.as_ref(),
            self.sysfs.as_ref(),
            &self.sys_root,
            &self.capabilities,
            true,
            existing_tdp_len,
            self.is_ec_poisoned() || suspending,
            self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu) || suspending,
        );
        // Apply only confirmed readback-owned fields in place when neither the profile commit
        // epoch, active_profile replacement sequence, nor the corresponding domain write sequence
        // advanced during readback.
        let mut active = self.write_rw(&self.active_profile);
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch
            || self.active_profile_replace_seq.load(Ordering::SeqCst) != start_replace_seq
        {
            return;
        }
        let suspending_now = self.cooler_suspending.load(Ordering::SeqCst);
        let ec_ok = !suspending_now && !self.is_ec_poisoned();
        let cpu_ok =
            !suspending_now && !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu);
        if ec_ok {
            if let Some(limits) = readback.odm_power_limits {
                if self.tdp_write_seq.load(Ordering::SeqCst) == start_tdp_seq {
                    active.odm_power_limits = limits;
                }
            }
            if let Some(name) = readback.odm_profile_name {
                if self.odm_write_seq.load(Ordering::SeqCst) == start_odm_seq {
                    active.odm_profile_name = Some(name);
                }
            }
        }
        if cpu_ok && self.cpu_write_seq.load(Ordering::SeqCst) == start_cpu_seq {
            if let Some(no_turbo) = readback.no_turbo {
                active.cpu.no_turbo = no_turbo;
            }
            if let Some(hwp) = readback.hwp_dynamic_boost {
                active.cpu.hwp_dynamic_boost = hwp;
            }
            if let Some(governor) = readback.governor {
                active.cpu.governor = governor;
            }
            if let Some(epp) = readback.energy_performance_preference {
                active.cpu.energy_performance_preference = epp;
            }
        }
    }

    pub(super) fn sync_lightbar_power_mode_arbited(
        &self,
        lb_mode: ucc_lighting::LightbarPowerMode,
        allow_during_resume: bool,
    ) -> Option<(bool, Option<bool>)> {
        let (lb_ctrl, facade, suspending, shutdown, shutdown_expired) = (
            Arc::clone(&self.lightbar_ctrl),
            Arc::clone(&self.facade),
            Arc::clone(&self.cooler_suspending),
            Arc::clone(&self.shutting_down),
            Arc::clone(&self.shutdown_wait_expired),
        );
        let (watchdog_fenced, journal_recovered, hw_activated) = (
            Arc::clone(&self.thermal_watchdog_fenced),
            Arc::clone(&self.startup_tx_journal_recovered),
            Arc::clone(&self.hardware_activated),
        );
        let already_holds_bus = super::dbus_impl::IN_ARBITED_WRITE
            .with(std::cell::Cell::get)
            .is_some_and(|(outer_dom, _)| {
                ucc_daemon_core::arbiter::PhysicalConflictSet::conflicts_with(
                    outer_dom,
                    ucc_daemon_core::HardwareDomain::HidLighting,
                )
            });
        let run_inner = move || {
            let arb = facade.arbiter();
            let ec_poisoned = arb.domain_health(ucc_daemon_core::HardwareDomain::Ec)
                == ucc_daemon_core::HardwareHealth::Poisoned;
            let hid_poisoned = arb.domain_health(ucc_daemon_core::HardwareDomain::HidLighting)
                == ucc_daemon_core::HardwareHealth::Poisoned;
            let was_hw = hw_activated.load(Ordering::SeqCst);
            let lc_ok = if allow_during_resume {
                facade.allows_runtime_resume_reconcile(was_hw)
            } else {
                !watchdog_fenced.load(Ordering::SeqCst) && facade.allows_runtime_mutation(was_hw)
            };
            let journal_blocked = (!ucc_config::is_read_only_preview()
                && !journal_recovered.load(Ordering::Acquire))
                || facade.is_profile_journal_blocked();
            let ownership_blocked = matches!(
                arb.ownership(),
                ucc_contracts::OwnershipState::Fenced(_)
                    | ucc_contracts::OwnershipState::Revoking(_)
            );
            if shutdown.load(Ordering::SeqCst)
                || shutdown_expired.load(Ordering::SeqCst)
                || suspending.load(Ordering::SeqCst)
                || ec_poisoned
                || hid_poisoned
                || arb.p0_latch_active()
                || ownership_blocked
                || journal_blocked
                || !lc_ok
            {
                return None;
            }
            let mut lb = lb_ctrl.lock().unwrap_or_else(|e| {
                tracing::error!(error = %e, "recovering poisoned lightbar_ctrl mutex");
                e.into_inner()
            });
            lb.set_power_mode(lb_mode);
            Some((false, Some(lb.is_animating())))
        };
        if already_holds_bus {
            return run_inner();
        }
        self.facade
            .arbiter()
            .execute_sync(
                ucc_daemon_core::HardwareDomain::HidLighting,
                ucc_daemon_core::ArbiterPriority::P2Interactive,
                None,
                super::dbus_impl::ARBITER_WRITE_TIMEOUT,
                move |token| {
                    if token.is_cancelled() {
                        return None;
                    }
                    run_inner()
                },
            )
            .ok()
            .flatten()
    }

    pub(super) fn ec_get_tcc_target_temp_amd_impl(&self) -> i32 {
        let Some(_g) = self.enter_ec_ext_read() else {
            return -1;
        };
        self.platform
            .ec_extended()
            .and_then(|e| e.read_tcc_target_temp_amd().ok())
            .map(i32::from)
            .unwrap_or(-1)
    }

    pub(super) fn ec_set_tcc_target_temp_amd_impl(&self, temp_c: i32) -> bool {
        let Ok(t) = u8::try_from(temp_c) else {
            return false;
        };
        ucc_dbus::ec_ext_dbus::is_valid_amd_tcc_temp(temp_c)
            && self.run_ec_ext_op(ucc_daemon_core::ArbiterPriority::P1ProfileTx, move |e| {
                e.set_tcc_target_temp_amd(t).is_ok()
            })
    }

    pub(super) fn ec_set_turbo_mode_0x1a_impl(&self) -> bool {
        self.run_ec_ext_op(ucc_daemon_core::ArbiterPriority::P2Interactive, |e| {
            e.set_turbo_mode_0x1a().is_ok()
        })
    }
}
