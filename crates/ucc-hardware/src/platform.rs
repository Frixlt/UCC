// SPDX-License-Identifier: GPL-3.0-or-later
//! Domain-level platform backend seam decoupling control logic from `/dev/tuxedo_io`.
//!
//! Defines [`PlatformBackend`] covering core EC fan, TDP, and performance profile operations
//! (`M4.9`), currently backed by [`TuxedoIoBackend`] (`/dev/tuxedo_io`),
//! [`crate::uwcc::UwccBackend`] (`/dev/uwcc`, `M14` / `ADR-05`),
//! [`crate::windows_wmi::WindowsWmiEcBackend`], and [`MockPlatformBackend`].

use crate::detection::{
    detect_device_capabilities_with_tdp, DeviceCapabilities, DeviceVendor, DmiInfo,
};
use crate::ioctl::{
    read_clevo_fan_speed_percent, read_uniwill_fan_speed_percent, read_uniwill_fan_temp,
    read_uniwill_tdp_limits, requests, set_clevo_fan_speed, set_clevo_fans_auto, set_perf_profile,
    set_uniwill_fan_speed, set_uniwill_fans_auto, set_uniwill_mode, set_uniwill_mode_enable,
    set_uniwill_tdp, IoctlError,
};
use crate::traits::{HardwareIo, Sysfs};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// Identifies which platform kernel/EC backend is driving hardware controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PlatformBackendKind {
    TuxedoIo,
    Uwcc,
    WindowsWmi,
    Mock,
    #[default]
    Unsupported,
}

/// Consolidated platform hardware capabilities reported by a [`PlatformBackend`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlatformCapabilities {
    pub backend: PlatformBackendKind,
    pub device: DeviceCapabilities,
    pub tdp_channels: usize,
    pub perf_profiles_available: usize,
}

/// Domain errors returned by [`PlatformBackend`] operations.
#[derive(Debug, Error)]
pub enum PlatformError {
    #[error(transparent)]
    Ioctl(#[from] IoctlError),
    #[error("Unsupported platform operation: {0}")]
    Unsupported(&'static str),
    #[error("Invalid platform argument: {0}")]
    InvalidArgument(&'static str),
    #[error("Temperature sensor unavailable for fan {0}")]
    SensorUnavailable(usize),
    #[error("Platform backend is unavailable")]
    Unavailable,
    #[error("Platform I/O error ({context}): {source}")]
    Io {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },
}

/// Recorded mutation operations on a mock [`PlatformBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformWrite {
    SetFanSpeed { fan_idx: usize, percent: u8 },
    SetFansAuto,
    SetTdp { index: usize, watts: i32 },
    SetPerfProfile(i32),
    SetModeEnable(bool),
    SetMode(i32),
    SetWebcam(bool),
    SetTccOffset(u8),
    SetPwup { enable: bool, level: u32 },
    SetLightbarPower(bool),
    SetFnLock(bool),
    SetWinLock(bool),
    SetUsbSleepCharging(bool),
    SetChargeThresholds { start: u8, end: u8 },
    SetFanBoost(bool),
    ApplyRamFanCurve(Box<crate::uwcc::RamFanCurve>),
}

/// Per-cell battery voltages and pack metadata read from EC SMBus caches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatteryEcInfo {
    pub cell_voltages_mv: Vec<u16>,
    pub pack_voltage_mv: Option<u16>,
    pub cycle_count: Option<u16>,
    pub temp_deci_k: Option<u16>,
}

/// High-level domain abstraction over laptop EC/TDP/fan hardware.
pub trait PlatformBackend: Send + Sync {
    /// Returns the backend flavor (`TuxedoIo`, `Uwcc`, `Mock`, `Unsupported`).
    fn kind(&self) -> PlatformBackendKind;

    /// Checks whether the underlying hardware device is currently accessible.
    fn is_available(&self) -> bool;

    /// Returns cached hardware capabilities probed at initialization.
    fn capabilities(&self) -> PlatformCapabilities;

    /// Reads the temperature in degrees Celsius for the given fan index.
    fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError>;

    /// Reads current fan duty percentage (`0..=100`) for the given fan index.
    fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError>;

    /// Reads real tachometer fan speed in RPM when supported by the backend.
    fn read_fan_rpm(&self, _fan_idx: usize) -> Result<u32, PlatformError> {
        Err(PlatformError::Unsupported("Reading fan RPM unsupported"))
    }

    /// Sets manual fan duty percentage (`0..=100`) for the given fan index.
    fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError>;

    /// Restores all fans to automatic firmware/EC control.
    fn set_fans_auto(&self) -> Result<(), PlatformError>;

    /// Reads current TDP wattage for the given channel (`0..=2`: PL1/PL2/PL4).
    fn read_tdp(&self, index: usize) -> Result<i32, PlatformError>;

    /// Reads hardware-enforced `(min, max)` TDP limits in watts for `index`.
    fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError>;

    /// Sets TDP wattage for `index` after enforcing hardware bounds.
    fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError>;

    /// Reads the active ODM/vendor performance profile code when supported by the backend.
    fn read_perf_profile(&self) -> Result<i32, PlatformError> {
        Err(PlatformError::Unsupported(
            "Reading perf profile unsupported",
        ))
    }

    /// Writes the active ODM/vendor performance profile code.
    fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError>;

    /// Enables or disables Uniwill software performance mode override.
    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError>;

    /// Sets Uniwill mode register value.
    fn set_mode(&self, mode: i32) -> Result<(), PlatformError>;

    /// Reads the firmware webcam hardware switch state (`true` = enabled).
    fn read_webcam(&self) -> Result<bool, PlatformError> {
        Err(PlatformError::Unsupported("Webcam switch unsupported"))
    }

    /// Sets the firmware webcam hardware switch state (`true` = enabled).
    fn set_webcam(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("Webcam switch unsupported"))
    }

    /// Reads CPU TCC temperature offset (`0..=40` °C) when supported.
    fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
        Err(PlatformError::Unsupported("CPU TCC offset unsupported"))
    }

    /// Sets CPU TCC temperature offset (`0..=40` °C) when supported.
    fn set_tcc_offset(&self, _offset_c: u8) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("CPU TCC offset unsupported"))
    }

    /// Reads the EC-published water-cooler `PWUP` boost level (`0x07C7 BIT(4..2)`, `0..=7`).
    fn read_pwup_level(&self) -> Result<u32, PlatformError> {
        Err(PlatformError::Unsupported(
            "PWUP level readback unsupported",
        ))
    }

    /// Configures water-cooler power-up boost (`PWUP`) when supported.
    fn set_pwup(&self, _enable: bool, _level: u32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("PWUP unsupported"))
    }

    /// Optional read-only DC/PD ratings for the system information snapshot.
    fn read_power_adapter_info(&self) -> Result<crate::PowerAdapterInfo, PlatformError> {
        Err(PlatformError::Unsupported(
            "Power adapter telemetry unsupported",
        ))
    }

    /// Optional read-only EC battery telemetry (per-cell voltages, cycle count, temperature).
    fn read_battery_ec_info(&self) -> Result<BatteryEcInfo, PlatformError> {
        Err(PlatformError::Unsupported(
            "Battery EC telemetry unsupported",
        ))
    }

    /// Returns `(min_w, max_w)` GPU cTGP wattage limits when supported directly by the platform backend.
    fn read_ctgp_limits(&self) -> Option<(i32, i32)> {
        None
    }

    /// Reads the current GPU cTGP wattage from EC/platform registers when supported.
    fn read_ctgp_watts(&self) -> Result<i32, PlatformError> {
        Err(PlatformError::Unsupported("cTGP wattage read unsupported"))
    }

    /// Sets the GPU cTGP wattage via EC/platform registers when supported.
    fn set_ctgp_watts(&self, _watts: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("cTGP wattage write unsupported"))
    }

    /// Inclusive Dynamic Boost budget advertised for profile editing.
    fn dynamic_boost_range_w(&self) -> Option<(i32, i32)> {
        None
    }

    /// Reads the live or configured NVIDIA Dynamic Boost wattage (`0x07D5` / `0x0746`) when supported.
    fn read_dynamic_boost_watts(&self) -> Result<i32, PlatformError> {
        Err(PlatformError::Unsupported(
            "Dynamic Boost wattage read unsupported",
        ))
    }

    /// Sets NVIDIA Dynamic Boost wattage (`0x0743 BIT(1)`, `0x0745`, `0x0746`, `PWDB`) when supported.
    fn set_dynamic_boost_watts(&self, _watts: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "Dynamic Boost wattage write unsupported",
        ))
    }

    /// Reads the active EC PMSC mode (`"office"`, `"gaming"`, `"turbo"`, or `"custom"`) when supported.
    fn read_pmsc_mode(&self) -> Result<&'static str, PlatformError> {
        Err(PlatformError::Unsupported("PMSC mode read unsupported"))
    }

    /// Returns firmware charging profile descriptors when supported directly by the platform backend.
    fn charging_profiles_available(&self) -> Vec<String> {
        Vec::new()
    }

    /// Reads the active firmware charging profile descriptor when supported directly by the platform.
    fn read_charging_profile(&self) -> Result<String, PlatformError> {
        Err(PlatformError::Unsupported(
            "Charging profile read unsupported",
        ))
    }

    /// Sets the active firmware charging profile descriptor when supported directly by the platform.
    fn set_charging_profile(&self, _profile: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "Charging profile write unsupported",
        ))
    }

    /// Returns `true` when the platform EC reports a backlit lid logo LED.
    fn has_lid_logo_ec(&self) -> bool {
        false
    }

    /// Persists lid logo LED state (`enabled`, RGB `0..=255`, brightness `0..=255`) to EC registers.
    fn set_lid_logo_ec(
        &self,
        _enabled: bool,
        _r: u8,
        _g: u8,
        _b: u8,
        _brightness: u8,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "Lid logo EC control unsupported",
        ))
    }

    /// Controls EC lightbar / chassis LED power rail (`0x0748`, `LIGHTBAR_AC_CTRL`) when supported.
    fn set_lightbar_power(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "Lightbar EC power switch unsupported",
        ))
    }

    /// Reads EC Fn-Lock state when supported.
    fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        Err(PlatformError::Unsupported("Fn Lock switch unsupported"))
    }

    /// Sets EC Fn-Lock state when supported.
    fn set_fn_lock(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("Fn Lock switch unsupported"))
    }

    /// Reads EC Win-Lock state when supported.
    fn read_win_lock(&self) -> Result<bool, PlatformError> {
        Err(PlatformError::Unsupported("Win Lock switch unsupported"))
    }

    /// Sets EC Win-Lock state when supported.
    fn set_win_lock(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("Win Lock switch unsupported"))
    }

    /// Reads EC USB sleep-charging switch state when supported.
    fn read_usb_sleep_charging(&self) -> Result<bool, PlatformError> {
        Err(PlatformError::Unsupported(
            "USB sleep charging switch unsupported",
        ))
    }

    /// Sets EC USB sleep-charging switch state when supported.
    fn set_usb_sleep_charging(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "USB sleep charging switch unsupported",
        ))
    }

    /// Reads battery `(start, end)` charging thresholds (`20..=100%`) when supported.
    fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
        Err(PlatformError::Unsupported(
            "Battery charge thresholds unsupported",
        ))
    }

    /// Sets battery `(start, end)` charging thresholds (`20 <= start <= 95` and `start < end <= 100`) when supported.
    fn set_charge_thresholds(&self, _start: u8, _end: u8) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "Battery charge thresholds unsupported",
        ))
    }

    /// Enables or disables `Fan Boost` maximum fan override when supported.
    fn set_fan_boost(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("Fan Boost unsupported"))
    }

    /// Uploads a native 16-point `RamFan 1.5` CPU/GPU curve to EC RAM when supported.
    fn apply_ramfan_curve(&self, _curve: &crate::uwcc::RamFanCurve) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("RamFan 1.5 unsupported"))
    }

    /// Non-blocking poll for the next hardware WMI event when supported.
    fn poll_wmi_event(&self) -> Result<Option<crate::uwcc::UwccWmiEvent>, PlatformError> {
        Err(PlatformError::Unsupported("WMI event polling unsupported"))
    }

    /// Reads hardware display MUX active GPU and persistent BIOS boot mode when supported.
    fn read_mux_state(&self) -> Result<crate::uwcc::MuxState, PlatformError> {
        Err(PlatformError::Unsupported("Display MUX unsupported"))
    }

    /// Sets persistent BIOS display MUX boot mode (`MXDM(1..=4)`, applies after reboot).
    fn set_mux_boot_mode(&self, _mode: crate::uwcc::MuxBootMode) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("Display MUX unsupported"))
    }

    /// Returns `true` when this backend currently holds an active dead-man watchdog ownership
    /// lease (strictly read-only: performs no hardware I/O and never claims ownership).
    ///
    /// Note that [`Self::heartbeat_deadman`] returns `Ok(())` as a no-op when ownership has not
    /// been claimed (e.g., auto-fan mode), so diagnostics must consult this method rather than
    /// inferring ownership from a successful `heartbeat_deadman()` call.
    fn is_deadman_lease_claimed(&self) -> bool {
        false
    }

    /// Returns the active kernel-issued dead-man owner generation when fan ownership is claimed.
    fn deadman_owner_generation(&self) -> Option<u64> {
        None
    }

    /// Returns the highest `ThermalCycleProof` `cycle_seq` already consumed for the currently
    /// claimed dead-man `owner_generation` (`0` if none consumed or unclaimed) (`R2-W3-1`).
    fn deadman_last_proof_cycle_seq(&self) -> u64 {
        0
    }

    /// Sends a periodic kernel dead-man watchdog heartbeat when fan ownership is claimed.
    fn heartbeat_deadman(&self) -> Result<(), PlatformError> {
        Ok(())
    }

    /// Consumes a single-use [`ThermalCycleProof`] from a verified fresh thermal cycle
    /// (valid sensor readings + successful fan write I/O) and sends exactly one dead-man
    /// watchdog heartbeat for the matching `owner_generation` (`A1-RC-004`).
    fn heartbeat_deadman_with_proof(&self, _proof: ThermalCycleProof) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "Proof-gated dead-man heartbeat unsupported",
        ))
    }

    /// Invalidates cached dead-man watchdog ownership (e.g. after system resume).
    fn reset_deadman_lease(&self) {}
}

/// Linear, single-use proof of a verified fresh thermal control cycle (`A1-RC-004`).
///
/// Intentionally neither `Clone` nor `Copy`: each proof is bound to a specific dead-man
/// `owner_generation` and monotonic `cycle_seq`, and is consumed by value by
/// [`PlatformBackend::heartbeat_deadman_with_proof`]. Missing/stale/invalid samples,
/// failed/unknown fan writes, and cancelled/late cycles never mint a proof.
/// Default maximum thermal sample age (milliseconds) accepted for dead-man renewal (`UCC-02`, `C03`).
pub const DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS: u64 = 3_000;

/// Thermal safety policy verdict observed during a cooling control cycle (`UCC-02`, `C03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThermalPolicyVerdict {
    /// Temperatures and thermal watchdog state are within normal operating bounds.
    Normal,
    /// Elevated thermal warning; dead-man manual lease renewal is blocked.
    Warning,
    /// Critical/emergency thermal state; dead-man manual lease renewal is blocked.
    Emergency,
    /// Thermal policy state could not be verified; dead-man renewal is blocked.
    Unknown,
}

/// Verified evidence required before minting a [`ThermalCycleProof`] (`UCC-02`, `C03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThermalCycleEvidence {
    pub owner_generation: u64,
    pub cycle_seq: u64,
    pub sample_age_ms: u64,
    pub max_sample_age_ms: u64,
    pub policy: ThermalPolicyVerdict,
    pub actuator_readback_verified: bool,
    pub sensor_fresh: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ThermalCycleProof {
    owner_generation: u64,
    cycle_seq: u64,
}

impl ThermalCycleProof {
    /// Issues a single-use proof only when all `UCC-02` / `C03` invariants hold:
    /// non-zero `(owner_generation, cycle_seq)`, fresh sensor sample within `max_sample_age_ms`,
    /// [`ThermalPolicyVerdict::Normal`], and confirmed actuator readback on every active channel.
    #[must_use]
    pub const fn issue_verified(ev: ThermalCycleEvidence) -> Option<Self> {
        if ev.owner_generation == 0
            || ev.owner_generation == u64::MAX
            || ev.cycle_seq == 0
            || ev.cycle_seq == u64::MAX
            || !ev.sensor_fresh
            || !ev.actuator_readback_verified
            || ev.max_sample_age_ms == 0
            || ev.sample_age_ms > ev.max_sample_age_ms
            || !matches!(ev.policy, ThermalPolicyVerdict::Normal)
        {
            return None;
        }
        Some(Self {
            owner_generation: ev.owner_generation,
            cycle_seq: ev.cycle_seq,
        })
    }

    #[must_use]
    pub const fn owner_generation(&self) -> u64 {
        self.owner_generation
    }

    #[must_use]
    pub const fn cycle_seq(&self) -> u64 {
        self.cycle_seq
    }
}

/// Validates vendor-specific ODM performance profile wire codes (`W1-12`):
/// - Clevo: `0..=3` (`quiet=0`, `power_saving=1`, `performance=2`, `entertainment=3`)
/// - Uniwill: 1-based `1..=max` (`power_save=1`, `enthusiast=2`, `overboost=3`) when `avail >= 2`
fn validate_perf_profile_code(
    vendor: DeviceVendor,
    perf_profiles_available: usize,
    profile_code: i32,
) -> Result<(), PlatformError> {
    match vendor {
        DeviceVendor::Clevo => {
            if (0..=3).contains(&profile_code) {
                Ok(())
            } else {
                Err(PlatformError::InvalidArgument(
                    "Clevo performance profile code must be 0..=3",
                ))
            }
        }
        DeviceVendor::Uniwill => {
            if perf_profiles_available < 2 {
                return Err(PlatformError::Unsupported(
                    "Uniwill device reports fewer than 2 performance profiles",
                ));
            }
            let max_wire = perf_profiles_available.min(3) as i32;
            if (1..=max_wire).contains(&profile_code) {
                Ok(())
            } else {
                Err(PlatformError::InvalidArgument(
                    "Uniwill performance profile code outside available 1-based wire codes",
                ))
            }
        }
        DeviceVendor::Unsupported => Err(PlatformError::Unsupported(
            "Performance profiles unsupported on this hardware",
        )),
    }
}

fn map_ioctl_err(err: IoctlError) -> PlatformError {
    match err {
        IoctlError::PreconditionFailed(msg) => PlatformError::InvalidArgument(msg),
        IoctlError::DeviceUnavailable => PlatformError::Unavailable,
        other => PlatformError::Ioctl(other),
    }
}

/// [`PlatformBackend`] implementation backed by `/dev/tuxedo_io` (`HardwareIo`).
pub struct TuxedoIoBackend<H: HardwareIo> {
    hw: H,
    capabilities: PlatformCapabilities,
    ioctl_perf_profiles_available: usize,
    platform_profile_path: Option<std::path::PathBuf>,
    sysfs_perf_profile_codes: Option<Vec<i32>>,
    perf_profile_code_to_str: HashMap<i32, &'static str>,
    sysfs: Option<std::sync::Arc<dyn Sysfs>>,
    production_sysfs: Option<crate::sysfs::SysfsRoot>,
    cached_perf_profile: std::sync::Mutex<Option<i32>>,
    clevo_fan_lock: std::sync::Mutex<()>,
}

fn detect_readable_platform_profile(
    device_id: Option<crate::detection::UniwillDeviceID>,
    sysfs: Option<&dyn Sysfs>,
) -> Option<(std::path::PathBuf, String)> {
    let sys = sysfs?;
    let mut candidates = vec![std::path::PathBuf::from(
        "/sys/bus/platform/devices/tuxedo_platform_profile/platform_profile",
    )];
    if !crate::detection::DmiQuirks::has_acpi_platform_profile_quirk(device_id) {
        candidates.push(std::path::PathBuf::from(
            "/sys/firmware/acpi/platform_profile",
        ));
    }
    candidates.into_iter().find_map(|p| {
        if sys.exists(&p) {
            sys.read(&p).ok().map(|raw| (p, raw))
        } else {
            None
        }
    })
}

fn map_platform_profile_str_to_code(vendor: DeviceVendor, raw: &str) -> Option<i32> {
    let lower = raw.trim().to_ascii_lowercase();
    match vendor {
        DeviceVendor::Clevo => match lower.as_str() {
            "quiet" | "silent" | "low-power" => Some(0),
            "power_saving" | "powersave" | "power_save" => Some(1),
            "performance" | "balanced" | "enthusiast" => Some(2),
            "entertainment" | "overboost" | "high_performance" => Some(3),
            _ => None,
        },
        DeviceVendor::Uniwill => match lower.as_str() {
            "low-power" | "quiet" | "power_save" | "powersave" => Some(1),
            "balanced" | "enthusiast" | "office" => Some(2),
            "performance" | "overboost" | "high_performance" => Some(3),
            _ => None,
        },
        DeviceVendor::Unsupported => None,
    }
}

fn perf_profile_candidates(
    vendor: DeviceVendor,
    profile_code: i32,
) -> Option<&'static [&'static str]> {
    match vendor {
        DeviceVendor::Uniwill => match profile_code {
            1 => Some(&["low-power", "quiet", "power_save", "powersave"]),
            2 => Some(&["balanced", "enthusiast", "office"]),
            3 => Some(&["performance", "overboost", "high_performance"]),
            _ => None,
        },
        DeviceVendor::Clevo => match profile_code {
            0 => Some(&["quiet", "low-power", "silent"]),
            1 => Some(&["power_saving", "powersave", "power_save"]),
            2 => Some(&["performance", "balanced", "enthusiast"]),
            3 => Some(&["entertainment", "overboost", "high_performance"]),
            _ => None,
        },
        DeviceVendor::Unsupported => None,
    }
}

fn resolve_platform_profile_choices(
    vendor: DeviceVendor,
    path: &std::path::Path,
    sysfs: Option<&dyn Sysfs>,
    production_sysfs: Option<&crate::sysfs::SysfsRoot>,
) -> (Option<Vec<i32>>, HashMap<i32, &'static str>) {
    let valid_codes: &[i32] = match vendor {
        DeviceVendor::Uniwill => &[1, 2, 3],
        DeviceVendor::Clevo => &[0, 1, 2, 3],
        DeviceVendor::Unsupported => &[],
    };

    let raw_choices = path
        .parent()
        .map(|p| p.join("platform_profile_choices"))
        .and_then(|choices_path| match sysfs {
            Some(s) => s.read(&choices_path).ok(),
            None => production_sysfs.and_then(|root| root.read_string(&choices_path).ok()),
        });

    let mut code_to_str = HashMap::with_capacity(valid_codes.len());
    if let Some(raw) = raw_choices {
        let tokens: Vec<&str> = raw.split_whitespace().collect();
        let mut codes: Vec<i32> = tokens
            .iter()
            .filter_map(|token| map_platform_profile_str_to_code(vendor, token))
            .collect();
        codes.sort_unstable();
        codes.dedup();

        for &code in valid_codes {
            if let Some(candidates) = perf_profile_candidates(vendor, code) {
                let resolved = if !tokens.is_empty() {
                    candidates
                        .iter()
                        .copied()
                        .find(|c| tokens.iter().any(|t| t.eq_ignore_ascii_case(c)))
                } else {
                    candidates.first().copied()
                };
                if let Some(s) = resolved {
                    code_to_str.insert(code, s);
                }
            }
        }
        (Some(codes), code_to_str)
    } else {
        for &code in valid_codes {
            if let Some(candidates) = perf_profile_candidates(vendor, code) {
                if let Some(&first) = candidates.first() {
                    code_to_str.insert(code, first);
                }
            }
        }
        (None, code_to_str)
    }
}

impl<H: HardwareIo> TuxedoIoBackend<H> {
    /// Probes capabilities through `hw` (optionally enriched with `dmi` and `sysfs`).
    pub fn new(hw: H, dmi: Option<&DmiInfo>, sysfs: Option<&dyn Sysfs>) -> Self {
        Self::build(hw, dmi, sysfs, None)
    }

    /// Probes capabilities using a shared owned [`Sysfs`] handle for runtime sysfs reads.
    pub fn with_sysfs(hw: H, dmi: Option<&DmiInfo>, sysfs: std::sync::Arc<dyn Sysfs>) -> Self {
        let sys_ref: &dyn Sysfs = sysfs.as_ref();
        Self::build(hw, dmi, Some(sys_ref), Some(sysfs.clone()))
    }

    fn build(
        hw: H,
        dmi: Option<&DmiInfo>,
        sysfs: Option<&dyn Sysfs>,
        owned_sysfs: Option<std::sync::Arc<dyn Sysfs>>,
    ) -> Self {
        let (device, tdp_channels) = detect_device_capabilities_with_tdp(&hw, dmi, sysfs);
        let allow_host_fallback = owned_sysfs.is_none() && sysfs.is_some_and(|s| s.is_host_sysfs());
        let production_sysfs = if allow_host_fallback {
            Some(crate::sysfs::SysfsRoot::production())
        } else {
            None
        };
        let (platform_profile_path, initial_perf_profile) =
            if owned_sysfs.is_some() || allow_host_fallback {
                match detect_readable_platform_profile(device.device_id, sysfs) {
                    Some((path, raw)) => (
                        Some(path),
                        map_platform_profile_str_to_code(device.vendor, &raw),
                    ),
                    None => (None, None),
                }
            } else {
                (None, None)
            };
        let backend = if device.vendor == DeviceVendor::Unsupported {
            PlatformBackendKind::Unsupported
        } else {
            PlatformBackendKind::TuxedoIo
        };
        let ioctl_perf_profiles_available = match device.vendor {
            DeviceVendor::Clevo => 4,
            DeviceVendor::Uniwill => hw
                .read_i32(requests::R_UW_PROFS_AVAILABLE)
                .map(|v| v.max(0) as usize)
                .unwrap_or(0),
            DeviceVendor::Unsupported => 0,
        };
        let (sysfs_perf_profile_codes, perf_profile_code_to_str) =
            match platform_profile_path.as_ref() {
                Some(path) => resolve_platform_profile_choices(
                    device.vendor,
                    path,
                    sysfs,
                    production_sysfs.as_ref(),
                ),
                None => (None, HashMap::new()),
            };
        let perf_profiles_available = match device.vendor {
            DeviceVendor::Uniwill if ioctl_perf_profiles_available < 2 => {
                if platform_profile_path.is_some() {
                    sysfs_perf_profile_codes
                        .as_ref()
                        .map(|codes| codes.len().min(3))
                        .unwrap_or(3)
                } else {
                    ioctl_perf_profiles_available
                }
            }
            _ => ioctl_perf_profiles_available,
        };

        Self {
            hw,
            capabilities: PlatformCapabilities {
                backend,
                device,
                tdp_channels,
                perf_profiles_available,
            },
            ioctl_perf_profiles_available,
            platform_profile_path,
            sysfs_perf_profile_codes,
            perf_profile_code_to_str,
            sysfs: owned_sysfs,
            production_sysfs,
            cached_perf_profile: std::sync::Mutex::new(initial_perf_profile),
            clevo_fan_lock: std::sync::Mutex::new(()),
        }
    }

    fn read_sysfs_string(&self, path: &std::path::Path) -> Result<String, std::io::Error> {
        if let Some(ref sys) = self.sysfs {
            sys.read(path)
        } else if let Some(ref root) = self.production_sysfs {
            root.read_string(path).map_err(std::io::Error::from)
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "No sysfs backend configured",
            ))
        }
    }

    fn write_sysfs_string(
        &self,
        path: &std::path::Path,
        value: &str,
    ) -> Result<(), std::io::Error> {
        if let Some(ref sys) = self.sysfs {
            sys.write(path, value)
        } else if let Some(ref root) = self.production_sysfs {
            root.write_string(path, value).map_err(std::io::Error::from)
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "No sysfs backend configured",
            ))
        }
    }

    /// Borrows the underlying low-level [`HardwareIo`] implementation.
    pub fn hardware_io(&self) -> &H {
        &self.hw
    }

    fn require_available(&self) -> Result<DeviceVendor, PlatformError> {
        if !self.hw.is_available() {
            return Err(PlatformError::Unavailable);
        }
        let vendor = self.capabilities.device.vendor;
        if vendor == DeviceVendor::Unsupported {
            return Err(PlatformError::Unsupported(
                "Hardware interface is unsupported",
            ));
        }
        Ok(vendor)
    }
}

impl<H: HardwareIo> PlatformBackend for TuxedoIoBackend<H> {
    fn kind(&self) -> PlatformBackendKind {
        self.capabilities.backend
    }

    fn is_available(&self) -> bool {
        self.hw.is_available()
    }

    fn capabilities(&self) -> PlatformCapabilities {
        self.capabilities.clone()
    }

    fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
        match self.require_available()? {
            DeviceVendor::Uniwill => {
                let temp = read_uniwill_fan_temp(&self.hw, fan_idx).map_err(map_ioctl_err)?;
                if temp <= 0 || temp > 150 {
                    return Err(PlatformError::SensorUnavailable(fan_idx));
                }
                Ok(temp)
            }
            DeviceVendor::Clevo => {
                let req = match fan_idx {
                    0 => requests::R_CL_FANINFO1,
                    1 => requests::R_CL_FANINFO2,
                    2 => requests::R_CL_FANINFO3,
                    _ => {
                        return Err(PlatformError::InvalidArgument(
                            "Clevo fan index must be 0..=2",
                        ))
                    }
                };
                let info = self.hw.read_i32(req).map_err(map_ioctl_err)?;
                if info < 0 {
                    return Err(PlatformError::SensorUnavailable(fan_idx));
                }
                let temp = ((info >> 16) & 0xff) as i8 as i32;
                if temp <= 1 {
                    return Err(PlatformError::SensorUnavailable(fan_idx));
                }
                Ok(temp)
            }
            DeviceVendor::Unsupported => Err(PlatformError::Unsupported("No supported vendor")),
        }
    }

    fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
        match self.require_available()? {
            DeviceVendor::Uniwill => {
                read_uniwill_fan_speed_percent(&self.hw, fan_idx).map_err(map_ioctl_err)
            }
            DeviceVendor::Clevo => {
                read_clevo_fan_speed_percent(&self.hw, fan_idx).map_err(map_ioctl_err)
            }
            DeviceVendor::Unsupported => Err(PlatformError::Unsupported("No supported vendor")),
        }
    }

    fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
        match self.require_available()? {
            DeviceVendor::Uniwill => {
                set_uniwill_fan_speed(&self.hw, fan_idx, percent).map_err(map_ioctl_err)
            }
            DeviceVendor::Clevo => {
                let _guard = self
                    .clevo_fan_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                set_clevo_fan_speed(&self.hw, fan_idx, percent).map_err(map_ioctl_err)
            }
            DeviceVendor::Unsupported => Err(PlatformError::Unsupported("No supported vendor")),
        }
    }

    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        match self.require_available()? {
            DeviceVendor::Uniwill => set_uniwill_fans_auto(&self.hw).map_err(map_ioctl_err),
            DeviceVendor::Clevo => {
                let _guard = self
                    .clevo_fan_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                set_clevo_fans_auto(&self.hw).map_err(map_ioctl_err)
            }
            DeviceVendor::Unsupported => Err(PlatformError::Unsupported("No supported vendor")),
        }
    }

    fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
        if self.require_available()? != DeviceVendor::Uniwill {
            return Err(PlatformError::Unsupported(
                "TDP read requires Uniwill backend",
            ));
        }
        let req = match index {
            0 => requests::R_UW_TDP0,
            1 => requests::R_UW_TDP1,
            2 => requests::R_UW_TDP2,
            _ => {
                return Err(PlatformError::InvalidArgument(
                    "Uniwill TDP index must be 0..=2",
                ))
            }
        };
        self.hw.read_i32(req).map_err(map_ioctl_err)
    }

    fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
        if self.require_available()? != DeviceVendor::Uniwill {
            return Err(PlatformError::Unsupported(
                "TDP limits require Uniwill backend",
            ));
        }
        read_uniwill_tdp_limits(&self.hw, index).map_err(map_ioctl_err)
    }

    fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
        if self.require_available()? != DeviceVendor::Uniwill {
            return Err(PlatformError::Unsupported(
                "TDP write requires Uniwill backend",
            ));
        }
        set_uniwill_tdp(&self.hw, index, watts, None).map_err(map_ioctl_err)
    }

    fn read_perf_profile(&self) -> Result<i32, PlatformError> {
        let vendor = self.require_available()?;
        let Some(path) = self.platform_profile_path.as_ref() else {
            return self
                .cached_perf_profile
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ok_or(PlatformError::Unsupported(
                    "Reading perf profile unsupported",
                ));
        };
        let raw_result = self.read_sysfs_string(path);
        match raw_result {
            Ok(raw) => {
                if let Some(code) = map_platform_profile_str_to_code(vendor, &raw) {
                    *self
                        .cached_perf_profile
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(code);
                    return Ok(code);
                }
                tracing::warn!(
                    path = %path.display(),
                    value = raw.trim(),
                    "Unrecognized platform_profile sysfs value"
                );
                Err(PlatformError::Unsupported(
                    "Unrecognized platform_profile sysfs value",
                ))
            }
            Err(source) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %source,
                    "Failed to read platform_profile from sysfs, checking cached value"
                );
                self.cached_perf_profile
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .ok_or(PlatformError::Io {
                        context: "Reading perf profile from sysfs failed",
                        source,
                    })
            }
        }
    }

    fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
        let vendor = self.require_available()?;
        if vendor == DeviceVendor::Uniwill && self.ioctl_perf_profiles_available < 2 {
            if let Some(ref codes) = self.sysfs_perf_profile_codes {
                if codes.len() < 2 {
                    return Err(PlatformError::Unsupported(
                        "Uniwill device reports fewer than 2 performance profiles",
                    ));
                }
                if !codes.contains(&profile_code) {
                    return Err(PlatformError::InvalidArgument(
                        "Uniwill performance profile code outside available 1-based wire codes",
                    ));
                }
            } else {
                validate_perf_profile_code(
                    vendor,
                    self.capabilities.perf_profiles_available,
                    profile_code,
                )?;
            }
        } else {
            validate_perf_profile_code(
                vendor,
                self.capabilities.perf_profiles_available,
                profile_code,
            )?;
        }

        enum SysfsFallbackOutcome {
            Written,
            NotConfigured,
            WriteFailed(std::io::Error),
        }

        let try_sysfs_fallback = || -> SysfsFallbackOutcome {
            let Some(path) = self.platform_profile_path.as_ref() else {
                return SysfsFallbackOutcome::NotConfigured;
            };
            let Some(profile_str) = self.perf_profile_code_to_str.get(&profile_code).copied()
            else {
                return SysfsFallbackOutcome::NotConfigured;
            };
            let live_str = self.read_sysfs_string(path).ok();
            if live_str.as_deref().map(str::trim) == Some(profile_str) {
                *self
                    .cached_perf_profile
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(profile_code);
                return SysfsFallbackOutcome::Written;
            }
            let write_res = self.write_sysfs_string(path, profile_str);
            match write_res {
                Ok(()) => {
                    *self
                        .cached_perf_profile
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(profile_code);
                    SysfsFallbackOutcome::Written
                }
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        profile = profile_str,
                        error = %err,
                        "Failed to write platform_profile sysfs fallback"
                    );
                    SysfsFallbackOutcome::WriteFailed(err)
                }
            }
        };

        if vendor == DeviceVendor::Uniwill && self.ioctl_perf_profiles_available < 2 {
            return match try_sysfs_fallback() {
                SysfsFallbackOutcome::Written => Ok(()),
                SysfsFallbackOutcome::WriteFailed(source) => Err(PlatformError::Io {
                    context: "Writing perf profile to sysfs failed",
                    source,
                }),
                SysfsFallbackOutcome::NotConfigured => Err(PlatformError::Unsupported(
                    "Uniwill device reports fewer than 2 performance profiles",
                )),
            };
        }

        match set_perf_profile(&self.hw, vendor, profile_code) {
            Ok(()) => {
                *self
                    .cached_perf_profile
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(profile_code);
                Ok(())
            }
            Err(ioctl_err) => match try_sysfs_fallback() {
                SysfsFallbackOutcome::Written => Ok(()),
                SysfsFallbackOutcome::WriteFailed(source) => {
                    tracing::warn!(
                        ioctl_error = %ioctl_err,
                        sysfs_error = %source,
                        "Both ioctl and sysfs fallback failed for set_perf_profile"
                    );
                    Err(PlatformError::Io {
                        context: "Writing perf profile to sysfs fallback failed",
                        source,
                    })
                }
                SysfsFallbackOutcome::NotConfigured => Err(map_ioctl_err(ioctl_err)),
            },
        }
    }

    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
        if self.require_available()? != DeviceVendor::Uniwill {
            return Err(PlatformError::Unsupported(
                "Mode enable requires Uniwill backend",
            ));
        }
        set_uniwill_mode_enable(&self.hw, enable).map_err(map_ioctl_err)
    }

    fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
        if self.require_available()? != DeviceVendor::Uniwill {
            return Err(PlatformError::Unsupported(
                "Mode index requires Uniwill backend",
            ));
        }
        set_uniwill_mode(&self.hw, mode).map_err(map_ioctl_err)
    }

    fn read_webcam(&self) -> Result<bool, PlatformError> {
        self.require_available()?;
        if !self.capabilities.device.webcam_switch {
            return Err(PlatformError::Unsupported("Webcam switch unsupported"));
        }
        Ok(self
            .hw
            .read_i32(requests::R_CL_WEBCAM_SW)
            .map_err(map_ioctl_err)?
            != 0)
    }

    fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
        self.require_available()?;
        if !self.capabilities.device.webcam_switch {
            return Err(PlatformError::Unsupported("Webcam switch unsupported"));
        }
        self.hw
            .write_i32(requests::W_CL_WEBCAM_SW, if enabled { 1 } else { 0 })
            .map_err(map_ioctl_err)
    }
}

/// Deterministic in-memory mock [`PlatformBackend`] with write journal.
pub struct MockPlatformBackend {
    available: AtomicBool,
    fail_writes: AtomicBool,
    webcam_enabled: AtomicBool,
    tcc_offset: AtomicU8,
    pwup_level: std::sync::atomic::AtomicU32,
    lightbar_power: AtomicBool,
    fn_lock: AtomicBool,
    win_lock: AtomicBool,
    usb_sleep_charging: AtomicBool,
    fan_boost: AtomicBool,
    deadman_lease_claimed: AtomicBool,
    deadman_owner_gen: std::sync::atomic::AtomicU64,
    last_proof_cycle_seq: std::sync::atomic::AtomicU64,
    heartbeat_count: std::sync::atomic::AtomicU64,
    capabilities: Mutex<PlatformCapabilities>,
    fan_temps: Mutex<HashMap<usize, Result<i32, ()>>>,
    fan_speeds: Mutex<HashMap<usize, u8>>,
    fan_rpms: Mutex<HashMap<usize, u32>>,
    tdp_values: Mutex<HashMap<usize, i32>>,
    tdp_limits: Mutex<HashMap<usize, (i32, i32)>>,
    perf_profile: Mutex<Option<i32>>,
    charge_thresholds: Mutex<(u8, u8)>,
    ramfan_curve: Mutex<Option<crate::uwcc::RamFanCurve>>,
    wmi_events: Mutex<VecDeque<crate::uwcc::UwccWmiEvent>>,
    journal: Arc<Mutex<Vec<PlatformWrite>>>,
}

impl MockPlatformBackend {
    /// Creates a mock backend configured with custom [`PlatformCapabilities`].
    pub fn new(capabilities: PlatformCapabilities) -> Self {
        Self {
            available: AtomicBool::new(true),
            fail_writes: AtomicBool::new(false),
            webcam_enabled: AtomicBool::new(true),
            tcc_offset: AtomicU8::new(0),
            pwup_level: std::sync::atomic::AtomicU32::new(1),
            lightbar_power: AtomicBool::new(true),
            fn_lock: AtomicBool::new(false),
            win_lock: AtomicBool::new(false),
            usb_sleep_charging: AtomicBool::new(false),
            fan_boost: AtomicBool::new(false),
            deadman_lease_claimed: AtomicBool::new(false),
            deadman_owner_gen: std::sync::atomic::AtomicU64::new(0),
            last_proof_cycle_seq: std::sync::atomic::AtomicU64::new(0),
            heartbeat_count: std::sync::atomic::AtomicU64::new(0),
            capabilities: Mutex::new(capabilities),
            fan_temps: Mutex::new(HashMap::new()),
            fan_speeds: Mutex::new(HashMap::new()),
            fan_rpms: Mutex::new(HashMap::new()),
            tdp_values: Mutex::new(HashMap::new()),
            tdp_limits: Mutex::new(HashMap::new()),
            perf_profile: Mutex::new(None),
            charge_thresholds: Mutex::new((60, 80)),
            ramfan_curve: Mutex::new(None),
            wmi_events: Mutex::new(VecDeque::new()),
            journal: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Creates a standard 2-fan Uniwill mock with 3 TDP channels `(15..=115 W)`.
    pub fn uniwill_default() -> Self {
        let caps = PlatformCapabilities {
            backend: PlatformBackendKind::Mock,
            device: DeviceCapabilities {
                vendor: DeviceVendor::Uniwill,
                number_of_fans: 2,
                fans_min_speed: 20,
                fans_off_available: true,
                fan_control: true,
                tdp_control: true,
                charging_thresholds: true,
                ctgp_supported: true,
                ..DeviceCapabilities::default()
            },
            tdp_channels: 3,
            perf_profiles_available: 3,
        };
        let backend = Self::new(caps);
        backend.set_fan_temp(0, 45);
        backend.set_fan_temp(1, 40);
        backend.set_fan_speed(0, 30);
        backend.set_fan_speed(1, 30);
        backend.set_fan_rpm(0, 2400);
        backend.set_fan_rpm(1, 2100);
        for idx in 0..3 {
            backend.set_tdp_limits(idx, (15, 115));
            backend.set_tdp_value(idx, 55);
        }
        backend
    }

    /// Creates a standard 3-fan Clevo mock without TDP channels.
    pub fn clevo_default() -> Self {
        let caps = PlatformCapabilities {
            backend: PlatformBackendKind::Mock,
            device: DeviceCapabilities {
                vendor: DeviceVendor::Clevo,
                number_of_fans: 3,
                fans_min_speed: 20,
                fans_off_available: true,
                fan_control: true,
                tdp_control: false,
                webcam_switch: true,
                flightmode_switch: true,
                touchpad_switch: true,
                ..DeviceCapabilities::default()
            },
            tdp_channels: 0,
            perf_profiles_available: 4,
        };
        let backend = Self::new(caps);
        for fan_idx in 0..3 {
            backend.set_fan_temp(fan_idx, 45);
            backend.set_fan_speed(fan_idx, 25);
        }
        backend
    }

    pub fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::SeqCst);
    }

    pub fn set_fail_writes(&self, fail: bool) {
        self.fail_writes.store(fail, Ordering::SeqCst);
    }

    pub fn set_capabilities(&self, capabilities: PlatformCapabilities) {
        *self.capabilities.lock().unwrap_or_else(|e| e.into_inner()) = capabilities;
    }

    pub fn set_fan_temp(&self, fan_idx: usize, temp_c: i32) {
        self.fan_temps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fan_idx, Ok(temp_c));
    }

    pub fn set_fan_temp_error(&self, fan_idx: usize) {
        self.fan_temps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fan_idx, Err(()));
    }

    pub fn set_fan_speed(&self, fan_idx: usize, percent: u8) {
        self.fan_speeds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fan_idx, percent);
    }

    pub fn set_fan_rpm(&self, fan_idx: usize, rpm: u32) {
        self.fan_rpms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fan_idx, rpm);
    }

    pub fn set_tdp_value(&self, index: usize, watts: i32) {
        self.tdp_values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(index, watts);
    }

    pub fn set_tdp_limits(&self, index: usize, limits: (i32, i32)) {
        self.tdp_limits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(index, limits);
        self.tdp_values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(index)
            .or_insert(limits.1);
    }

    pub fn set_mock_tcc_offset(&self, offset_c: u8) {
        self.tcc_offset.store(offset_c, Ordering::SeqCst);
    }

    pub fn set_mock_lightbar_power(&self, enabled: bool) {
        self.lightbar_power.store(enabled, Ordering::SeqCst);
    }

    pub fn mock_lightbar_power(&self) -> bool {
        self.lightbar_power.load(Ordering::SeqCst)
    }

    pub fn set_mock_fn_lock(&self, enabled: bool) {
        self.fn_lock.store(enabled, Ordering::SeqCst);
    }

    pub fn set_mock_win_lock(&self, enabled: bool) {
        self.win_lock.store(enabled, Ordering::SeqCst);
    }

    pub fn set_mock_usb_sleep_charging(&self, enabled: bool) {
        self.usb_sleep_charging.store(enabled, Ordering::SeqCst);
    }

    pub fn set_mock_charge_thresholds(&self, start: u8, end: u8) {
        *self
            .charge_thresholds
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (start, end);
    }

    pub fn mock_fan_boost(&self) -> bool {
        self.fan_boost.load(Ordering::SeqCst)
    }

    pub fn set_mock_deadman_lease_claimed(&self, claimed: bool) {
        if claimed {
            self.deadman_owner_gen.fetch_add(1, Ordering::SeqCst);
            self.last_proof_cycle_seq.store(0, Ordering::SeqCst);
        }
        self.deadman_lease_claimed.store(claimed, Ordering::SeqCst);
    }

    /// Returns the number of accepted dead-man heartbeats observed by this mock backend.
    pub fn mock_heartbeat_count(&self) -> u64 {
        self.heartbeat_count.load(Ordering::SeqCst)
    }

    pub fn mock_ramfan_curve(&self) -> Option<crate::uwcc::RamFanCurve> {
        self.ramfan_curve
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn push_wmi_event(&self, event: crate::uwcc::UwccWmiEvent) {
        self.wmi_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(event);
    }

    pub fn journal(&self) -> Vec<PlatformWrite> {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear_journal(&self) {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn ensure_write_ready(&self) -> Result<(), PlatformError> {
        if !self.is_available() || self.fail_writes.load(Ordering::SeqCst) {
            return Err(PlatformError::Unavailable);
        }
        Ok(())
    }
}

impl PlatformBackend for MockPlatformBackend {
    fn kind(&self) -> PlatformBackendKind {
        self.capabilities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .backend
    }

    fn is_available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }

    fn capabilities(&self) -> PlatformCapabilities {
        self.capabilities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        match self
            .fan_temps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&fan_idx)
            .copied()
        {
            Some(Ok(temp)) => Ok(temp),
            _ => Err(PlatformError::SensorUnavailable(fan_idx)),
        }
    }

    fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        self.fan_speeds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&fan_idx)
            .copied()
            .ok_or(PlatformError::SensorUnavailable(fan_idx))
    }

    fn read_fan_rpm(&self, fan_idx: usize) -> Result<u32, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        self.fan_rpms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&fan_idx)
            .copied()
            .ok_or(PlatformError::SensorUnavailable(fan_idx))
    }

    fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        let max_fans = self.capabilities().device.number_of_fans;
        if fan_idx >= max_fans {
            return Err(PlatformError::InvalidArgument("Fan index out of range"));
        }
        if percent > 100 {
            return Err(PlatformError::InvalidArgument(
                "Fan speed percentage must be 0..=100",
            ));
        }
        self.fan_speeds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fan_idx, percent);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetFanSpeed { fan_idx, percent });
        Ok(())
    }

    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        self.fan_boost.store(false, Ordering::SeqCst);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetFansAuto);
        Ok(())
    }

    fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        let caps = self.capabilities();
        if caps.tdp_channels == 0 {
            return Err(PlatformError::Unsupported("TDP unsupported"));
        }
        if index >= caps.tdp_channels {
            return Err(PlatformError::InvalidArgument("TDP index out of range"));
        }
        self.tdp_values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&index)
            .copied()
            .ok_or(PlatformError::Unavailable)
    }

    fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        let caps = self.capabilities();
        if caps.tdp_channels == 0 {
            return Err(PlatformError::Unsupported("TDP unsupported"));
        }
        if index >= caps.tdp_channels {
            return Err(PlatformError::InvalidArgument("TDP index out of range"));
        }
        self.tdp_limits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&index)
            .copied()
            .ok_or(PlatformError::Unavailable)
    }

    fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        let (min_w, max_w) = self.read_tdp_limits(index)?;
        if !(min_w..=max_w).contains(&watts) {
            return Err(PlatformError::InvalidArgument(
                "TDP wattage outside hardware limits",
            ));
        }
        self.tdp_values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(index, watts);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetTdp { index, watts });
        Ok(())
    }

    fn read_perf_profile(&self) -> Result<i32, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        self.perf_profile
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ok_or(PlatformError::Unavailable)
    }

    fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        let caps = self.capabilities();
        validate_perf_profile_code(
            caps.device.vendor,
            caps.perf_profiles_available,
            profile_code,
        )?;
        *self.perf_profile.lock().unwrap_or_else(|e| e.into_inner()) = Some(profile_code);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetPerfProfile(profile_code));
        Ok(())
    }

    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        if self.capabilities().device.vendor != DeviceVendor::Uniwill {
            return Err(PlatformError::Unsupported(
                "Mode enable requires Uniwill vendor",
            ));
        }
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetModeEnable(enable));
        Ok(())
    }

    fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        if self.capabilities().device.vendor != DeviceVendor::Uniwill {
            return Err(PlatformError::Unsupported(
                "Mode index requires Uniwill vendor",
            ));
        }
        if mode < 0 {
            return Err(PlatformError::InvalidArgument(
                "Uniwill mode cannot be negative",
            ));
        }
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetMode(mode));
        Ok(())
    }

    fn read_webcam(&self) -> Result<bool, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        if !self.capabilities().device.webcam_switch {
            return Err(PlatformError::Unsupported("Webcam switch unsupported"));
        }
        Ok(self.webcam_enabled.load(Ordering::SeqCst))
    }

    fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        if !self.capabilities().device.webcam_switch {
            return Err(PlatformError::Unsupported("Webcam switch unsupported"));
        }
        self.webcam_enabled.store(enabled, Ordering::SeqCst);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetWebcam(enabled));
        Ok(())
    }

    fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        Ok(self.tcc_offset.load(Ordering::SeqCst))
    }

    fn set_tcc_offset(&self, offset_c: u8) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        if offset_c > crate::uwcc::MAX_TCC_OFFSET_C {
            return Err(PlatformError::InvalidArgument(
                "CPU TCC offset must be 0..=40 C",
            ));
        }
        self.tcc_offset.store(offset_c, Ordering::SeqCst);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetTccOffset(offset_c));
        Ok(())
    }

    fn read_pwup_level(&self) -> Result<u32, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        Ok(self.pwup_level.load(Ordering::SeqCst))
    }

    fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        if level > crate::uwcc::uapi::UWCC_PWUP_MAX_LEVEL
            || (!enable && level != 0)
            || (enable && level == 0)
        {
            return Err(PlatformError::InvalidArgument(
                "PWUP level must be 1..=7 when enabled (and 0 when disabled)",
            ));
        }
        self.pwup_level.store(level, Ordering::SeqCst);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetPwup { enable, level });
        Ok(())
    }

    fn set_lightbar_power(&self, enabled: bool) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        self.lightbar_power.store(enabled, Ordering::SeqCst);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetLightbarPower(enabled));
        Ok(())
    }

    fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        Ok(self.fn_lock.load(Ordering::SeqCst))
    }

    fn set_fn_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        self.fn_lock.store(enabled, Ordering::SeqCst);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetFnLock(enabled));
        Ok(())
    }

    fn read_win_lock(&self) -> Result<bool, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        Ok(self.win_lock.load(Ordering::SeqCst))
    }

    fn set_win_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        self.win_lock.store(enabled, Ordering::SeqCst);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetWinLock(enabled));
        Ok(())
    }

    fn read_usb_sleep_charging(&self) -> Result<bool, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        Ok(self.usb_sleep_charging.load(Ordering::SeqCst))
    }

    fn set_usb_sleep_charging(&self, enabled: bool) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        self.usb_sleep_charging.store(enabled, Ordering::SeqCst);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetUsbSleepCharging(enabled));
        Ok(())
    }

    fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        Ok(*self
            .charge_thresholds
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
    }

    fn set_charge_thresholds(&self, start: u8, end: u8) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        const MAX_CHARGE_START_PCT: u8 = 95;
        if !(crate::uwcc::MIN_CHARGE_THRESHOLD_PCT..=MAX_CHARGE_START_PCT).contains(&start)
            || !(crate::uwcc::MIN_CHARGE_THRESHOLD_PCT..=crate::uwcc::MAX_CHARGE_THRESHOLD_PCT)
                .contains(&end)
            || start >= end
        {
            return Err(PlatformError::InvalidArgument(
                "Charge thresholds must satisfy 20 <= start <= 95 and start < end <= 100",
            ));
        }
        *self
            .charge_thresholds
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (start, end);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetChargeThresholds { start, end });
        Ok(())
    }

    fn set_fan_boost(&self, enabled: bool) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        self.fan_boost.store(enabled, Ordering::SeqCst);
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::SetFanBoost(enabled));
        Ok(())
    }

    fn apply_ramfan_curve(&self, curve: &crate::uwcc::RamFanCurve) -> Result<(), PlatformError> {
        self.ensure_write_ready()?;
        curve.validate()?;
        *self.ramfan_curve.lock().unwrap_or_else(|e| e.into_inner()) = Some(curve.clone());
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PlatformWrite::ApplyRamFanCurve(Box::new(curve.clone())));
        Ok(())
    }

    fn poll_wmi_event(&self) -> Result<Option<crate::uwcc::UwccWmiEvent>, PlatformError> {
        if !self.is_available() {
            return Err(PlatformError::Unavailable);
        }
        Ok(self
            .wmi_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front())
    }

    fn is_deadman_lease_claimed(&self) -> bool {
        self.deadman_lease_claimed.load(Ordering::SeqCst)
    }

    fn deadman_owner_generation(&self) -> Option<u64> {
        if self.deadman_lease_claimed.load(Ordering::SeqCst) {
            let gen = self.deadman_owner_gen.load(Ordering::SeqCst);
            (gen != 0).then_some(gen)
        } else {
            None
        }
    }

    fn heartbeat_deadman(&self) -> Result<(), PlatformError> {
        if !self.deadman_lease_claimed.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Err(err) = self.ensure_write_ready() {
            self.deadman_lease_claimed.store(false, Ordering::SeqCst);
            return Err(err);
        }
        self.heartbeat_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn deadman_last_proof_cycle_seq(&self) -> u64 {
        if self.deadman_lease_claimed.load(Ordering::SeqCst) {
            self.last_proof_cycle_seq.load(Ordering::SeqCst)
        } else {
            0
        }
    }

    fn heartbeat_deadman_with_proof(&self, proof: ThermalCycleProof) -> Result<(), PlatformError> {
        if !self.deadman_lease_claimed.load(Ordering::SeqCst) {
            return Err(PlatformError::InvalidArgument(
                "dead-man lease is not claimed",
            ));
        }
        let active_gen = self.deadman_owner_gen.load(Ordering::SeqCst);
        if proof.owner_generation() != active_gen {
            return Err(PlatformError::InvalidArgument(
                "ThermalCycleProof owner_generation mismatch (transferred/revoked)",
            ));
        }
        let seq = proof.cycle_seq();
        if seq <= self.last_proof_cycle_seq.load(Ordering::SeqCst) {
            return Err(PlatformError::InvalidArgument(
                "ThermalCycleProof cycle_seq replay or out-of-order",
            ));
        }
        if let Err(err) = self.ensure_write_ready() {
            self.deadman_lease_claimed.store(false, Ordering::SeqCst);
            return Err(err);
        }
        let mut prev = self.last_proof_cycle_seq.load(Ordering::SeqCst);
        loop {
            if prev >= u64::MAX - 1 {
                self.deadman_lease_claimed.store(false, Ordering::SeqCst);
                return Err(PlatformError::Unavailable);
            }
            if seq <= prev {
                return Err(PlatformError::InvalidArgument(
                    "ThermalCycleProof cycle_seq replay or out-of-order",
                ));
            }
            match self.last_proof_cycle_seq.compare_exchange(
                prev,
                seq,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
        self.heartbeat_count.fetch_add(1, Ordering::SeqCst);
        if seq >= u64::MAX - 1 {
            self.deadman_lease_claimed.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    fn reset_deadman_lease(&self) {
        self.deadman_lease_claimed.store(false, Ordering::SeqCst);
        self.last_proof_cycle_seq.store(0, Ordering::SeqCst);
    }
}
