// SPDX-License-Identifier: GPL-3.0-or-later
//! Modular daemon backend orchestrating hardware controllers, telemetry, lighting, config,
//! power policy, and cooling into [`ucc_dbus::UccdBackend`].
mod adaptive_telemetry;
mod ble_shutdown;
mod charging;
mod cooling;
mod cpu;
pub(crate) mod cpu_load_l2;
mod dbus_impl;
mod dgpu_tuning;
mod display_mux;
mod ec_ext_backend;
mod keyboard_brightness;
mod lighting_power;
mod nvml_cache;
mod nvml_ctgp_hybrid;
mod profile_readback;
mod profile_rollback;
mod profile_tx;
mod system_info;
pub(super) const MAX_CUSTOM_PROFILES: usize = 64;
pub use crate::facade::DbusWatcherState;
use crate::lid::{LidController, LidPolicyConfig};
use crate::sleep_state::SleepStateStore;
pub use cooling::{build_default_custom_fan_catalog, run_water_cooler_ble_loop};
use cooling::{default_custom_fan_profiles, normalize_and_parse_custom_fan_profile};
pub use lighting_power::{
    has_ite_sysfs_leds, lighting_transport_kind_for, select_lighting_transport,
    select_lighting_transport_with_platform, LightingTransportKind,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use ucc_config::{
    create_default_settings, default_high_performance_profile, ConfigManager, UccSettings,
};
use ucc_core::{FanProfile, PowerPolicy, ProfileState, TemporaryFanCurves, UccProfile};
use ucc_hardware::traits::{Clock, RealClock};
use ucc_hardware::{
    build_laptop_model, classify_manufacturer, parse_backend_selection, CoolerController,
    CpuTopology, DeviceVendor, DmiInfo, FanController, FanTickSnapshot, LaptopManufacturer,
    MetricsHistoryStore, MockHardwareIo, MockPlatformBackend, NvidiaPowerGuard, NvmlWrapper,
    PlatformBackend, PlatformBackendKind, PlatformBackendSelection, PlatformCapabilities,
    PowerDeviceController, RealSysfs, Sysfs, TelemetryCollector, TelemetryConfig,
    TelemetrySnapshot, UwccInfo,
};
#[cfg(not(windows))]
use ucc_hardware::{TuxedoIoBackend, TuxedoIoDevice, UwccBackend, UwccDevice, UWCC_DEVICE_PATH};
use ucc_lighting::{KeyboardBacklightController, LightbarController, LightingTransport};
use zbus::zvariant::{OwnedValue, Value as ZValue};
/// Environment variable overriding `settings.platformBackend` (`"auto"`, `"uwcc"`, `"tuxedo_io"`).
pub const ENV_PLATFORM_BACKEND: &str = "UCC_PLATFORM_BACKEND";
/// Linux `<linux/input-event-codes.h>` keycode for `KEY_F14`.
pub const LINUX_KEY_F14: u16 = 184;
/// Drains a bounded stdout reader thread up to `timeout`, logging panics or timeouts.
pub(crate) const READER_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);
pub(crate) fn drain_reader_thread(
    label: &str,
    reader: Option<(
        std::thread::JoinHandle<()>,
        std::sync::mpsc::Receiver<Vec<u8>>,
    )>,
    timeout: std::time::Duration,
) -> Option<Vec<u8>> {
    let (handle, rx) = reader?;
    match rx.recv_timeout(timeout) {
        Ok(bytes) => {
            if let Err(err) = handle.join() {
                tracing::warn!(
                    panic = %ucc_dbus::format_panic_payload(err),
                    "{label} stdout reader thread panicked"
                );
            }
            Some(bytes)
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            tracing::warn!("Timed out draining {label} stdout reader thread; detaching");
            None
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(err) = handle.join() {
                tracing::warn!(
                    panic = %ucc_dbus::format_panic_payload(err),
                    "{label} stdout reader thread panicked"
                );
            } else {
                tracing::warn!("{label} stdout reader thread disconnected unexpectedly");
            }
            None
        }
    }
}

/// Joins an OS worker thread up to `deadline` without spawning auxiliary threads.
pub(crate) fn join_thread_with_deadline(
    name: &str,
    handle: std::thread::JoinHandle<()>,
    deadline: Instant,
    clock: &dyn Clock,
) {
    let mut backoff_ms = 1u64;
    while !handle.is_finished() {
        let now = clock.now();
        if now >= deadline {
            tracing::warn!("Timed out waiting for OS worker thread '{name}' to exit");
            return;
        }
        let sleep_dur = std::time::Duration::from_millis(backoff_ms).min(deadline - now);
        std::thread::sleep(sleep_dur);
        backoff_ms = (backoff_ms * 2).min(10);
    }
    if let Err(payload) = handle.join() {
        let msg = ucc_dbus::panic_payload_str(payload.as_ref());
        tracing::error!(worker = name, panic = %msg, "OS worker thread panicked before join");
    }
}

/// Parses a platform backend selection string (`"auto"`, `"uwcc"`, `"tuxedo_io"`).
pub fn parse_platform_backend_choice(raw: &str) -> Option<PlatformBackendSelection> {
    parse_backend_selection(raw).ok()
}

/// Resolves the effective platform backend selection with priority:
/// `UCC_PLATFORM_BACKEND` env var > `settings.platform_backend` > `"auto"`.
pub fn resolve_platform_backend_choice(
    env_override: Option<&str>,
    settings_choice: Option<&str>,
) -> PlatformBackendSelection {
    if let Some(choice) = env_override.and_then(parse_platform_backend_choice) {
        return choice;
    }
    if let Some(choice) = settings_choice.and_then(parse_platform_backend_choice) {
        return choice;
    }
    PlatformBackendSelection::Auto
}

/// Strict fail-closed variant of [`resolve_platform_backend_choice`] (`A2-RC-007`).
///
/// Rejects unknown non-empty values in `UCC_PLATFORM_BACKEND` (`env_override`) or
/// `settings.platform_backend` (`settings_choice`) with a descriptive error instead of
/// silently falling back to [`PlatformBackendSelection::Auto`].
pub fn resolve_platform_backend_choice_checked(
    env_override: Option<&str>,
    settings_choice: Option<&str>,
) -> Result<PlatformBackendSelection, String> {
    if let Some(raw_env) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        return parse_platform_backend_choice(raw_env).ok_or_else(|| {
            format!(
                "Invalid {ENV_PLATFORM_BACKEND} value '{raw_env}' (expected 'auto', 'uwcc', 'tuxedo_io', or 'windows_wmi')"
            )
        });
    }
    if let Some(raw_settings) = settings_choice.map(str::trim).filter(|s| !s.is_empty()) {
        return parse_platform_backend_choice(raw_settings).ok_or_else(|| {
            format!(
                "Invalid settings.platform_backend value '{raw_settings}' (expected 'auto', 'uwcc', 'tuxedo_io', or 'windows_wmi')"
            )
        });
    }
    Ok(PlatformBackendSelection::Auto)
}

fn unavailable_platform_backend(dmi: &DmiInfo, sysfs: &Arc<dyn Sysfs>) -> Arc<dyn PlatformBackend> {
    let hw = MockHardwareIo::new();
    hw.set_available(false);
    let mock = MockPlatformBackend::new(PlatformCapabilities {
        backend: PlatformBackendKind::Unsupported,
        device: ucc_hardware::detect_device_capabilities(&hw, Some(dmi), Some(sysfs.as_ref())),
        tdp_channels: 0,
        perf_profiles_available: 0,
    });
    mock.set_available(false);
    Arc::new(mock)
}

/// Testable core of [`select_platform_backend`] accepting injectable openers for `/dev/uwcc`
/// and `/dev/tuxedo_io`.
pub fn select_platform_backend_with_openers<FU, FT>(
    env_override: Option<&str>,
    settings_choice: Option<&str>,
    dmi: &DmiInfo,
    sysfs: &Arc<dyn Sysfs>,
    open_uwcc: FU,
    open_tuxedo: FT,
) -> Arc<dyn PlatformBackend>
where
    FU: FnOnce() -> Option<Arc<dyn PlatformBackend>>,
    FT: FnOnce() -> Option<Arc<dyn PlatformBackend>>,
{
    select_platform_backend_with_all_openers(
        env_override,
        settings_choice,
        dmi,
        sysfs,
        open_uwcc,
        open_tuxedo,
        || None,
    )
}

/// Extended backend selection helper supporting injectable openers for `/dev/uwcc`,
/// `/dev/tuxedo_io`, and Windows driverless `wmiacpi.sys` (`WindowsWmiEcBackend`).
pub fn select_platform_backend_with_all_openers<FU, FT, FW>(
    env_override: Option<&str>,
    settings_choice: Option<&str>,
    dmi: &DmiInfo,
    sysfs: &Arc<dyn Sysfs>,
    open_uwcc: FU,
    open_tuxedo: FT,
    open_windows_wmi: FW,
) -> Arc<dyn PlatformBackend>
where
    FU: FnOnce() -> Option<Arc<dyn PlatformBackend>>,
    FT: FnOnce() -> Option<Arc<dyn PlatformBackend>>,
    FW: FnOnce() -> Option<Arc<dyn PlatformBackend>>,
{
    match resolve_platform_backend_choice_checked(env_override, settings_choice) {
        Ok(PlatformBackendSelection::Auto) => {
            if let Some(uwcc) = open_uwcc() {
                return uwcc;
            }
            if let Some(tuxedo) = open_tuxedo() {
                return tuxedo;
            }
            if let Some(wmi) = open_windows_wmi() {
                return wmi;
            }
            unavailable_platform_backend(dmi, sysfs)
        }
        Ok(PlatformBackendSelection::Uwcc) => {
            // Explicit "uwcc": never silently fall back to tuxedo_io or windows_wmi.
            open_uwcc().unwrap_or_else(|| unavailable_platform_backend(dmi, sysfs))
        }
        Ok(PlatformBackendSelection::TuxedoIo) => {
            // Explicit "tuxedo_io": guarantees clean rollback to /dev/tuxedo_io only.
            open_tuxedo().unwrap_or_else(|| unavailable_platform_backend(dmi, sysfs))
        }
        Ok(PlatformBackendSelection::WindowsWmi) => {
            // Explicit "windows_wmi": opens driverless wmiacpi.sys backend only.
            open_windows_wmi().unwrap_or_else(|| unavailable_platform_backend(dmi, sysfs))
        }
        Err(err) => {
            // A2-RC-007: Fail closed on unrecognized platform backend selection instead of
            // silently falling back to `Auto`.
            tracing::error!("{err}; failing closed to unavailable platform backend");
            unavailable_platform_backend(dmi, sysfs)
        }
    }
}

/// Native Windows platform transports retained for the lifetime of [`LiveUccdBackend`].
#[cfg(windows)]
pub(super) struct WindowsPlatformTransports {
    #[allow(dead_code)]
    pub(super) power: ucc_hardware::WindowsPowerController,
    #[allow(dead_code)]
    pub(super) display: ucc_hardware::WindowsDisplayController,
    #[allow(dead_code)]
    pub(super) lid: ucc_hardware::WindowsLidMonitor,
    #[allow(dead_code)]
    pub(super) winrt_ble: Option<ucc_hardware::WinRtCoolerTransport>,
}

/// Initializes native Windows platform transports (`Win32PowerTransport`, `Win32DisplayTransport`,
/// `Win32LidTransport`, and `LiveWinRtGattBridge`) for [`LiveUccdBackend::new_production`].
#[cfg(windows)]
fn init_windows_platform_transports() -> WindowsPlatformTransports {
    use ucc_hardware::{
        LiveWinRtGattBridge, Win32DisplayTransport, Win32LidTransport, Win32PowerTransport,
        WinRtCoolerTransport, WindowsDisplayController, WindowsLidMonitor, WindowsPowerController,
    };

    let power = WindowsPowerController::new(Arc::new(Win32PowerTransport::new()));
    let display = WindowsDisplayController::new(Arc::new(Win32DisplayTransport::new()));
    let lid = WindowsLidMonitor::new(Arc::new(Win32LidTransport::new()));
    let winrt_ble = match LiveWinRtGattBridge::new() {
        Ok(bridge) => Some(WinRtCoolerTransport::new(Arc::new(bridge))),
        Err(err) => {
            tracing::debug!(error = %err, "WinRT BLE GATT bridge unavailable during startup");
            None
        }
    };
    let power_available = power.is_available();
    let display_available = display.is_available();
    let lid_registered = lid.is_registered();
    let winrt_ble_available = winrt_ble.is_some();
    tracing::info!(
        power_available,
        display_available,
        lid_registered,
        winrt_ble_available,
        "Initialized Windows platform transports"
    );
    WindowsPlatformTransports {
        power,
        display,
        lid,
        winrt_ble,
    }
}

/// Selects and opens the active [`PlatformBackend`] (`M14` / `ADR-05`):
///
/// - Priority: `env_override` (`UCC_PLATFORM_BACKEND`) > `settings_choice` (`settings.platformBackend`) > `"auto"`.
/// - `"auto"`: tries `UwccDevice::open("/dev/uwcc")` -> `UwccBackend`, then falls back to
///   `TuxedoIoDevice::open("/dev/tuxedo_io")` -> `TuxedoIoBackend`, then `WindowsWmiEcBackend`
///   on Windows, then unavailable `MockPlatformBackend`.
/// - `"uwcc"`: opens `/dev/uwcc` only (no silent fallback to `tuxedo_io`).
/// - `"tuxedo_io"`: opens `/dev/tuxedo_io` only.
/// - `"windows_wmi"` / `"wmi"`: opens driverless `wmiacpi.sys` backend on Windows only.
fn select_platform_backend_with_info(
    env_override: Option<&str>,
    settings_choice: Option<&str>,
    dmi: &DmiInfo,
    sysfs: &Arc<dyn Sysfs>,
) -> (Arc<dyn PlatformBackend>, Option<UwccInfo>) {
    let mut uwcc_info = None;
    let platform = select_platform_backend_with_all_openers(
        env_override,
        settings_choice,
        dmi,
        sysfs,
        || {
            #[cfg(windows)]
            {
                let _ = &mut uwcc_info;
                None
            }
            #[cfg(not(windows))]
            UwccDevice::open(UWCC_DEVICE_PATH).ok().map(|dev| {
                let uwcc = UwccBackend::new(Arc::new(dev), Some(dmi), Some(Arc::clone(sysfs)));
                uwcc_info = Some(uwcc.info());
                let backend: Arc<dyn PlatformBackend> = Arc::new(uwcc);
                backend
            })
        },
        || {
            #[cfg(windows)]
            {
                None
            }
            #[cfg(not(windows))]
            TuxedoIoDevice::open(TuxedoIoDevice::DEFAULT_PATH)
                .ok()
                .map(|dev| {
                    let backend: Arc<dyn PlatformBackend> =
                        Arc::new(TuxedoIoBackend::new(dev, Some(dmi), Some(sysfs.as_ref())));
                    backend
                })
        },
        || {
            #[cfg(windows)]
            {
                use ucc_hardware::{
                    Win32WmiEcTransport, WindowsWmiEcBackend, WmiEcTransport, WmiPlatformLimits,
                };
                let transport = Arc::new(Win32WmiEcTransport::new());
                if transport.is_available() {
                    let backend: Arc<dyn PlatformBackend> = Arc::new(
                        WindowsWmiEcBackend::new(transport, WmiPlatformLimits::default())
                            .with_dmi(dmi),
                    );
                    Some(backend)
                } else {
                    tracing::warn!(
                        "Windows WMI EC transport unavailable; falling back to unavailable backend"
                    );
                    None
                }
            }
            #[cfg(not(windows))]
            {
                None
            }
        },
    );
    (platform, uwcc_info)
}

pub fn select_platform_backend(
    env_override: Option<&str>,
    settings_choice: Option<&str>,
    dmi: &DmiInfo,
    sysfs: &Arc<dyn Sysfs>,
) -> Arc<dyn PlatformBackend> {
    select_platform_backend_with_info(env_override, settings_choice, dmi, sysfs).0
}

/// Asynchronous D-Bus signals emitted by [`LiveUccdBackend`] and dispatched by `DaemonRuntime`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbusSignalEvent {
    ProfileChanged {
        profile_id: String,
        keyboard_profile_id: String,
        fan_profile_id: String,
    },
    ModeReapplyPendingChanged {
        pending: bool,
    },
    PowerStateChanged {
        state: String,
    },
    PowerPolicyChanged {
        json: String,
    },
    PowerDeviceStatusChanged {
        json: String,
    },
    LightbarSettingsChanged {
        json: String,
    },
    WaterCoolerStatusChanged {
        status: String,
    },
    LockSessionsRequested,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PerCpuSnapshot {
    online: Option<String>,
    governor: Option<String>,
    epp: Option<String>,
    min_freq_khz: Option<String>,
    max_freq_khz: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CpuDefaultsSnapshot {
    per_cpu: BTreeMap<PathBuf, PerCpuSnapshot>,
    no_turbo: Option<String>,
    amd_boost: Option<String>,
    hwp_dynamic_boost: Option<String>,
}

#[allow(clippy::disallowed_methods)] // centralized unix_ms wall-clock helper
pub(crate) fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub(crate) struct HardwareOpGuard {
    pair: Arc<(Mutex<usize>, Condvar)>,
    waiters: Arc<AtomicUsize>,
}

impl Drop for HardwareOpGuard {
    fn drop(&mut self) {
        let mut count = self.pair.0.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        let should_notify = *count == 0 && self.waiters.load(Ordering::SeqCst) > 0;
        drop(count);
        if should_notify {
            self.pair.1.notify_all();
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct ChargingCommittedState {
    pub(super) start_threshold: Option<u8>,
    pub(super) start_seq: u64,
    pub(super) end_threshold: Option<u8>,
    pub(super) end_seq: u64,
    pub(super) charge_type: Option<String>,
    pub(super) charge_type_seq: u64,
    pub(super) charging_profile: Option<String>,
    pub(super) charging_profile_seq: u64,
    pub(super) charging_priority: Option<String>,
    pub(super) charging_priority_seq: u64,
}

#[derive(Debug, Default)]
pub(super) struct ChargingFieldSeq {
    pub(super) seq: AtomicU64,
    pub(super) in_flight: AtomicUsize,
}

pub(super) struct ChargingFieldInFlightGuard<'a> {
    field: &'a ChargingFieldSeq,
    had_prior: bool,
}

impl<'a> ChargingFieldInFlightGuard<'a> {
    pub(super) fn enter(field: &'a ChargingFieldSeq) -> Self {
        let prev = field.in_flight.fetch_add(1, Ordering::SeqCst);
        Self {
            field,
            had_prior: prev > 0,
        }
    }

    pub(super) fn had_prior_in_flight(&self) -> bool {
        self.had_prior
    }
}

impl Drop for ChargingFieldInFlightGuard<'_> {
    fn drop(&mut self) {
        self.field.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Default)]
pub(super) struct ChargingOpSeqs {
    pub(super) start_threshold: ChargingFieldSeq,
    pub(super) end_threshold: ChargingFieldSeq,
    pub(super) charge_type: ChargingFieldSeq,
    pub(super) charging_profile: ChargingFieldSeq,
    pub(super) charging_priority: ChargingFieldSeq,
}

#[derive(Debug, Default)]
pub(super) struct InFlightChargingBaselines {
    pub(super) start_threshold: Vec<(u64, u8)>,
    pub(super) end_threshold: Vec<(u64, u8)>,
    pub(super) charge_type: Vec<(u64, String)>,
    pub(super) charging_profile: Vec<(u64, String)>,
    pub(super) charging_priority: Vec<(u64, String)>,
}

#[derive(Debug, Clone)]
pub(super) struct CommittedProfileRecord {
    pub(super) profile: UccProfile,
    pub(super) hw_tdps: Vec<Option<i32>>,
    pub(super) hw_odm: Option<i32>,
    pub(super) hw_ctgp: Option<i32>,
    pub(super) hw_kb: Option<lighting_power::KeyboardRollbackSnapshot>,
    pub(super) hw_tcc: Option<u8>,
    pub(super) hw_brightness: Option<i32>,
    pub(super) hw_webcam: Option<bool>,
    pub(super) hw_dynamic_boost: Option<u8>,
    pub(super) charging_op_seqs: CommittedChargingOpSeqs,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CommittedChargingOpSeqs {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) charge_type: u64,
    pub(super) profile: u64,
    pub(super) priority: u64,
}

pub(super) struct InFlightTxGuard<'a> {
    pub(super) backend: &'a LiveUccdBackend,
    pub(super) tx_id: u64,
}

impl<'a> InFlightTxGuard<'a> {
    pub(super) fn enter(backend: &'a LiveUccdBackend, tx_id: u64) -> Self {
        backend.in_flight_profile_txs.fetch_add(1, Ordering::SeqCst);
        Self { backend, tx_id }
    }
}

impl Drop for InFlightTxGuard<'_> {
    fn drop(&mut self) {
        let mut cpus = self
            .backend
            .lock_mutex(&self.backend.in_flight_cpu_baselines);
        cpus.retain(|(id, _, _)| *id != self.tx_id);
        drop(cpus);
        let mut tdps = self
            .backend
            .lock_mutex(&self.backend.in_flight_tdp_baselines);
        tdps.retain(|(id, _, _)| *id != self.tx_id);
        drop(tdps);
        let mut odms = self
            .backend
            .lock_mutex(&self.backend.in_flight_odm_baselines);
        odms.retain(|(id, _)| *id != self.tx_id);
        drop(odms);
        let mut ctgps = self
            .backend
            .lock_mutex(&self.backend.in_flight_ctgp_baselines);
        ctgps.retain(|(id, _)| *id != self.tx_id);
        drop(ctgps);
        let mut kbs = self
            .backend
            .lock_mutex(&self.backend.in_flight_kb_baselines);
        kbs.retain(|(id, _)| *id != self.tx_id);
        drop(kbs);
        let mut tccs = self
            .backend
            .lock_mutex(&self.backend.in_flight_tcc_baselines);
        tccs.retain(|(id, _)| *id != self.tx_id);
        drop(tccs);
        let mut brs = self
            .backend
            .lock_mutex(&self.backend.in_flight_brightness_baselines);
        brs.retain(|(id, _)| *id != self.tx_id);
        drop(brs);
        let mut wcs = self
            .backend
            .lock_mutex(&self.backend.in_flight_webcam_baselines);
        wcs.retain(|(id, _)| *id != self.tx_id);
        drop(wcs);
        let mut dbs = self
            .backend
            .lock_mutex(&self.backend.in_flight_dynamic_boost_baselines);
        dbs.retain(|(id, _)| *id != self.tx_id);
        drop(dbs);
        let charging_key = self.tx_id | (1u64 << 63);
        let removed_charging = {
            let mut ch = self
                .backend
                .lock_mutex(&self.backend.in_flight_charging_baselines);
            let before = ch.start_threshold.len()
                + ch.end_threshold.len()
                + ch.charge_type.len()
                + ch.charging_profile.len()
                + ch.charging_priority.len();
            ch.start_threshold.retain(|(k, _)| *k != charging_key);
            ch.end_threshold.retain(|(k, _)| *k != charging_key);
            ch.charge_type.retain(|(k, _)| *k != charging_key);
            ch.charging_profile.retain(|(k, _)| *k != charging_key);
            ch.charging_priority.retain(|(k, _)| *k != charging_key);
            let after = ch.start_threshold.len()
                + ch.end_threshold.len()
                + ch.charge_type.len()
                + ch.charging_profile.len()
                + ch.charging_priority.len();
            after < before
        };
        if removed_charging {
            self.backend
                .charging_write_seq
                .fetch_add(1, Ordering::SeqCst);
        }
        self.backend.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
        self.backend.odm_write_seq.fetch_add(1, Ordering::SeqCst);
        self.backend.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
        self.backend.kb_write_seq.fetch_add(1, Ordering::SeqCst);
        self.backend.tcc_write_seq.fetch_add(1, Ordering::SeqCst);
        self.backend
            .brightness_write_seq
            .fetch_add(1, Ordering::SeqCst);
        self.backend.webcam_write_seq.fetch_add(1, Ordering::SeqCst);
        self.backend
            .dynamic_boost_write_seq
            .fetch_add(1, Ordering::SeqCst);
        self.backend
            .in_flight_profile_txs
            .fetch_sub(1, Ordering::SeqCst);
    }
}

/// Single source of truth for mutation-gate checks across direct D-Bus mutators (`RC-1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationGatePolicy {
    /// Pre-lock gate checking read-only preview, daemon lifecycle, and shutdown abort.
    PreLock,
    /// Pre-lock gate additionally rejecting mutations while the profile journal is blocked.
    PreLockWithJournal,
    /// Under-hardware-lock gate checking shutdown, suspend, EC poison, lifecycle, and journal block.
    UnderHwLock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ApplyOutcome {
    Committed,
    SupersededReconciled,
    StaleRevision,
    Failed,
    OutcomeUnknown,
}

pub(super) struct CpuApplyResult {
    pub(super) rollback: Vec<(PathBuf, String)>,
    pub(super) managed_paths: std::collections::HashSet<PathBuf>,
    pub(super) fully_applied: bool,
    pub(super) own_write_seq_bumps: u64,
}

pub(super) type SystemInfoStaticCache = (
    String,
    String,
    String,
    String,
    LaptopManufacturer,
    String,
    String,
    String,
);

/// Explicit dependency bundle allowing `LiveUccdBackend` to run against either real Linux
/// interfaces (`new_production`) or injected isolated mocks (`new`) in integration tests.
pub struct UccdDependencies {
    pub device_name: String,
    pub platform: Arc<dyn PlatformBackend>,
    pub sysfs: Arc<dyn Sysfs>,
    pub lighting_transport: Arc<dyn LightingTransport>,
    pub config_manager: ConfigManager,
    pub sys_root: PathBuf,
    pub telemetry_config: TelemetryConfig,
    pub power_devices: PowerDeviceController,
    pub lid_policy: LidPolicyConfig,
}

/// Live backend orchestrating UCC hardware controllers, telemetry history, settings persistence,
/// cooling fail-safe control, lighting, and lid/wakeup policy (`M8.1`, `M8.3`, `M8.9`).
pub(super) type PowerSupplyDirCache = (u64, Option<(Instant, Arc<[PathBuf]>)>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PendingMuxChange {
    pub mode: ucc_hardware::MuxBootMode,
    pub cold_reboot_required: bool,
}

/// Tracks recently disconnected D-Bus unique names and in-flight `SessionBound` calls under one
/// lock so concurrent disconnects revoke only matching callers without false positives across FIFO
/// eviction (`R25 P2`).
#[derive(Default)]
pub(super) struct DisconnectedSendersState {
    pub(super) seen: HashMap<String, u64>,
    pub(super) order: VecDeque<String>,
    pub(super) seq: u64,
    pub(super) next_in_flight_id: u64,
    pub(super) in_flight_session_calls: Vec<(u64, String, Arc<AtomicBool>)>,
    pub(super) revoked_session_idempotency_keys: VecDeque<(String, String)>,
}

/// Maximum bounded retry attempts for transient lightbar resume / lid-open recovery (`UCC-13`).
pub(super) const LIGHTBAR_RECOVERY_MAX_ATTEMPTS: u8 = 5;

/// Tracks pending lightbar resume and lid-open recovery across transient hardware errors
/// scoped by `(sleep_epoch, commit_seq)` so stale retries never overwrite newer settings (`UCC-13`).
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct LightbarRecoveryState {
    pub(super) sleep_epoch: u64,
    pub(super) commit_seq: u64,
    pub(super) needs_resume: bool,
    pub(super) needs_lid_open: bool,
    pub(super) attempts: u8,
    pub(super) next_retry_at: Option<Instant>,
}

impl LightbarRecoveryState {
    pub(super) fn is_pending(&self) -> bool {
        (self.needs_resume || self.needs_lid_open) && self.attempts < LIGHTBAR_RECOVERY_MAX_ATTEMPTS
    }

    pub(super) fn clear(&mut self) {
        self.needs_resume = false;
        self.needs_lid_open = false;
        self.attempts = 0;
        self.next_retry_at = None;
    }
}

pub struct LiveUccdBackend {
    pub(super) device_name: String,
    pub(super) platform: Arc<dyn PlatformBackend>,
    pub(super) uwcc_info: Option<UwccInfo>,
    #[cfg(windows)]
    pub(super) windows_transports: OnceLock<WindowsPlatformTransports>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(super) facade: Arc<crate::facade::UccdFacade>,
    pub(super) tx_journal: Arc<ucc_daemon_core::TxJournal>,
    pub(super) next_journal_tx_id: AtomicU64,
    /// Leaf lock serializing `TxJournal` directory setup, intent/outcome writes, and clean runtime
    /// compaction so compaction can never race with a concurrent `NotStarted` intent write (`#57`).
    /// Tuple state: `(in_flight_or_unresolved_txs, journal_dir_ready)`.
    pub(super) tx_journal_io_lock: Mutex<(usize, bool)>,
    pub(super) startup_tx_journal_recovered: Arc<AtomicBool>,
    pub(super) p0_shutdown_done: AtomicBool,
    pub(super) p0_shutdown_in_progress: AtomicBool,
    pub(super) p0_suspend_handed_off: Arc<AtomicBool>,
    pub(super) last_fan_lease_degraded_probe_rev: AtomicU64,
    pub(super) sysfs: Arc<dyn Sysfs>,
    pub(super) sys_root: PathBuf,
    pub(super) capabilities: PlatformCapabilities,
    pub(super) mux_supports_dds: bool,
    pub(super) pending_mux_boot_mode: Mutex<Option<PendingMuxChange>>,
    pub(super) config_manager: Mutex<ConfigManager>,
    pub(super) settings: Arc<RwLock<UccSettings>>,
    pub(super) config_recovered: AtomicBool,
    pub(super) has_persisted_config: AtomicBool,
    pub(super) active_profile: RwLock<UccProfile>,
    /// Active temporary profile override `(profile_id, from_m16_lease)`. Storing the lease origin
    /// alongside the profile ID under the same `RwLock` guarantees atomic transitions between
    /// M16-leased overrides and lease-less legacy `SetTempProfile` overrides.
    pub(super) temp_profile_name: RwLock<Option<(String, bool)>>,
    pub(super) custom_fan_profiles: RwLock<BTreeMap<String, FanProfile>>,
    pub(super) custom_fan_profile_cache:
        Mutex<HashMap<String, (String, serde_json::Value, FanProfile)>>,
    pub(super) history: Arc<MetricsHistoryStore>,
    pub(super) telemetry: Arc<Mutex<TelemetryCollector>>,
    pub(super) latest_telemetry: RwLock<Option<Arc<TelemetrySnapshot>>>,

    pub(super) fan_controller: Arc<Mutex<FanController>>,
    pub(super) temporary_fan_curves: Mutex<Option<TemporaryFanCurves>>,
    pub(super) temporary_saved_fan_profile_id: Mutex<Option<String>>,
    pub(super) latest_fans: RwLock<Option<Arc<FanTickSnapshot>>>,
    pub(super) latest_fan_rpms: RwLock<Vec<Option<u32>>>,
    pub(super) fan_control_enabled: AtomicBool,
    pub(super) deadman_cycle_seq: AtomicU64,
    /// Serializes passive deadman `next_seq` allocation and `heartbeat_deadman_with_proof` calls (`R5-R3-04`).
    pub(super) deadman_heartbeat_lock: Mutex<()>,

    pub(super) cooler_controller: Arc<Mutex<CoolerController>>,
    pub(super) water_cooler_enabled: AtomicBool,
    pub(super) water_cooler_user_disabled: AtomicBool,
    pub(super) water_cooler_available: AtomicBool,
    pub(super) water_cooler_connected: AtomicBool,
    pub(super) pwup_disable_pending: AtomicBool,
    pub(super) cooler_suspending: Arc<AtomicBool>,
    pub(super) thermal_watchdog_fenced: Arc<AtomicBool>,
    pub(super) suspend_fans_auto_verified: AtomicBool,
    pub(super) watchdog_auto_verified: AtomicBool,
    /// Leaf lock serializing P0 arbiter fence transitions (`mark_suspending_immediate`,
    /// thermal watchdog escalation/recovery, and post-resume fence reconciliation).
    /// Never held across blocking I/O (`R2-2`).
    pub(super) fence_transition_lock: Mutex<()>,
    pub(super) sleep_op_lock: Mutex<()>,
    pub(super) sleep_epoch: AtomicU64,

    pub(super) keyboard_ctrl: Arc<Mutex<KeyboardBacklightController>>,
    pub(super) lightbar_ctrl: Arc<Mutex<LightbarController>>,
    pub(super) boot_lighting_saved: Mutex<serde_json::Map<String, serde_json::Value>>,
    pub(super) lightbar_animating: AtomicBool,
    pub(super) lightbar_mode_reapply_pending: AtomicBool,
    pub(super) pending_facade_partial_degraded_epoch: AtomicU64,
    pub(super) facade_partial_degraded_flush_lock: Mutex<()>,
    pub(super) lightbar_wake: Arc<(Mutex<u64>, Condvar)>,
    pub(super) telemetry_wake: Arc<(Mutex<u64>, Condvar)>,
    pub(crate) adaptive_cadence: adaptive_telemetry::AdaptiveTelemetryCadence,
    pub(super) power_wake: Arc<(Mutex<u64>, Condvar)>,
    pub(super) disconnect_reconcile: Arc<(AtomicBool, tokio::sync::Notify)>,
    pub(super) power_supply_dir_cache: Mutex<PowerSupplyDirCache>,
    pub(super) lid_closed: AtomicBool,
    pub(super) lid_publish_lock: Mutex<()>,
    pub(super) lid_saved_keyboard_states: Mutex<Option<Vec<ucc_core::KeyboardBacklightState>>>,
    pub(super) lid_saved_wc_rgb: Mutex<Option<ucc_hardware::RgbTarget>>,
    pub(super) power_devices: PowerDeviceController,
    pub(super) power_policy: RwLock<PowerPolicy>,
    pub(super) power_request_expiries: Mutex<HashMap<(String, String), u64>>,
    /// Earliest monotonic awake expiry timestamp (`u64::MAX` when empty) so idle ticks avoid
    /// acquiring an exclusive `power_policy` write-lock.
    pub(super) next_power_request_expiry_ns: AtomicU64,
    pub(super) lid_controller: Mutex<LidController>,

    pub(super) sensor_data_collection: AtomicBool,
    pub(super) dgpu_d0_metrics: AtomicBool,
    pub(super) shutting_down: Arc<AtomicBool>,
    pub(super) shutdown_wait_expired: Arc<AtomicBool>,
    pub(super) prime_degraded: AtomicBool,
    pub(super) startup_degraded: AtomicBool,
    pub(super) telemetry_poll_in_flight: AtomicBool,
    pub(super) hardware_activation_pending: AtomicBool,
    pub(super) hardware_activated: Arc<AtomicBool>,
    pub(super) activation_wait: Arc<(Mutex<bool>, Condvar)>,
    pub(super) activation_waiters: AtomicUsize,
    pub(super) in_flight_ops_wait: Arc<(Mutex<usize>, Condvar)>,
    pub(super) in_flight_ops_waiters: Arc<AtomicUsize>,
    pub(super) nvml: Arc<OnceLock<Arc<NvmlWrapper>>>,
    pub(super) nvml_permanently_unavailable: Arc<AtomicBool>,
    pub(super) nvml_initial_probe_done: Arc<AtomicBool>,
    pub(super) nvml_lazy_init_in_flight: AtomicBool,
    pub(super) nvml_init_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(super) nvml_ctgp_reapply_pending: Arc<AtomicBool>,
    pub(super) nvml_ctgp_reapply_failures: AtomicU8,
    pub(super) dgpu_tuning_active: AtomicBool,
    pub(super) last_daemon_win_lock_ms: AtomicU64,
    pub(super) mode_button_custom_max_prev: Mutex<Option<String>>,
    /// Tracks hardware Fan Boost state toggled via `toggle_custom_max` hotkey (`#27`).
    pub(super) fan_boost_hotkey_active: AtomicBool,
    pub(super) primed_read_only: AtomicBool,
    nvml_power_cache: Mutex<nvml_cache::NvmlPowerCache>,
    pub(super) mode_reapply_pending: AtomicBool,
    pub(super) mode_reapply_notice_pending: Mutex<bool>,
    pub(super) initial_cpu_defaults: Mutex<Option<CpuDefaultsSnapshot>>,
    pub(super) initial_tdp_defaults: Mutex<Option<Vec<Option<i32>>>>,
    pub(super) pending_delete_tdp_restore: Mutex<Option<Vec<Option<u32>>>>,
    pub(super) cached_real_topology: Mutex<Option<CpuTopology>>,
    pub(super) cached_mock_core_types: Mutex<HashMap<u32, String>>,
    pub(super) cached_system_info: OnceLock<SystemInfoStaticCache>,
    pub(super) prime_state_cache: Mutex<Option<(Instant, String)>>,
    pub(super) prime_state_cache_gen: AtomicU64,
    pub(super) profile_commit_epoch: AtomicU64,
    pub(super) active_profile_replace_seq: AtomicU64,
    pub(super) base_profile_sync_seq: AtomicU64,
    pub(super) next_profile_tx_id: AtomicU64,
    pub(super) last_committed_profile_gen: AtomicU64,
    pub(super) next_custom_profile_seq: AtomicU64,
    pub(super) cpu_write_seq: AtomicU64,
    pub(super) tcc_write_seq: AtomicU64,
    pub(super) brightness_write_seq: AtomicU64,
    pub(super) webcam_write_seq: AtomicU64,
    pub(super) dynamic_boost_write_seq: AtomicU64,
    pub(super) tdp_write_seq: AtomicU64,
    pub(super) odm_write_seq: AtomicU64,
    pub(super) charging_write_seq: AtomicU64,
    pub(super) charging_op_seq: ChargingOpSeqs,
    pub(super) in_flight_charging_baselines: Mutex<InFlightChargingBaselines>,
    pub(super) ctgp_write_seq: AtomicU64,
    pub(super) ctgp_commit_seq: AtomicU64,
    pub(super) last_direct_ctgp_offset: Mutex<Option<i32>>,
    pub(super) kb_write_seq: AtomicU64,
    pub(super) kb_hw_writer_seq: AtomicU64,
    pub(super) kb_settings_commit_seq: AtomicU64,
    pub(super) kb_direct_commit_seq: AtomicU64,
    pub(super) last_direct_kb_snapshot: Mutex<Option<lighting_power::KeyboardRollbackSnapshot>>,
    pub(super) webcam_direct_commit_seq: AtomicU64,
    pub(super) last_direct_webcam: Mutex<Option<bool>>,
    pub(super) brightness_direct_commit_seq: AtomicU64,
    pub(super) last_direct_brightness: Mutex<Option<i32>>,
    pub(super) lightbar_commit_seq: AtomicU64,
    pub(super) in_flight_profile_txs: AtomicUsize,
    pub(super) sleep_state_pending_clear: AtomicBool,
    pub(super) lightbar_recovery: Mutex<LightbarRecoveryState>,
    pub(super) keyboard_resume_pending: AtomicBool,
    pub(super) resume_deferred_usb_sleep_charging: AtomicBool,
    pub(super) resume_deferred_fn_lock: AtomicBool,
    pub(super) resume_deferred_mode_button_ec: AtomicBool,
    pub(super) resume_deferred_cooler_replay: AtomicBool,
    pub(super) resume_deferred_lid_restore: AtomicBool,
    pub(super) client_mutated_keyboard_backlight: AtomicBool,
    pub(super) client_mutated_lightbar: AtomicBool,
    pub(super) client_mutated_power_devices: AtomicBool,
    pub(super) client_mutated_fn_lock: AtomicBool,
    pub(super) client_mutated_usb_sleep_charging: AtomicBool,
    pub(super) cpu_reapply_attempts: AtomicU32,
    pub(super) in_flight_cpu_baselines: Mutex<Vec<(u64, PathBuf, String)>>,
    pub(super) in_flight_tdp_baselines: Mutex<Vec<(u64, usize, i32)>>,
    pub(super) in_flight_odm_baselines: Mutex<Vec<(u64, i32)>>,
    pub(super) in_flight_ctgp_baselines: Mutex<Vec<(u64, i32)>>,
    pub(super) in_flight_kb_baselines: Mutex<Vec<(u64, lighting_power::KeyboardRollbackSnapshot)>>,
    pub(super) in_flight_tcc_baselines: Mutex<Vec<(u64, u8)>>,
    pub(super) in_flight_brightness_baselines: Mutex<Vec<(u64, i32)>>,
    pub(super) in_flight_webcam_baselines: Mutex<Vec<(u64, bool)>>,
    pub(super) in_flight_dynamic_boost_baselines: Mutex<Vec<(u64, u8)>>,
    pub(super) latest_committed_profile: Mutex<Option<CommittedProfileRecord>>,
    pub(super) hw_reconcile_lock: Mutex<()>,
    pub(super) fan_curves_io_lock: Mutex<()>,
    reconcile_backoff: Mutex<Option<profile_tx::ReconcileFailureBackoff>>,
    pub(super) charging_commit_state: Mutex<ChargingCommittedState>,
    pub(super) disconnected_senders: Mutex<DisconnectedSendersState>,
    pub(super) cpu_policy_applied_rev: Mutex<Option<ProfileState>>,
    pub(super) cpu_load_sampler: Mutex<cpu_load_l2::CpuLoadSampler>,
    pub(super) desired_type_c_priority: Arc<Mutex<Option<ucc_hardware::TypeCPowerPriority>>>,
    pub(super) last_physical_power_source: Mutex<ProfileState>,
    pub(super) last_power_state: Mutex<Option<String>>,
    pub(super) last_applied_profile_state: Mutex<Option<String>>,
    pub(super) last_effective_mode: Mutex<Option<ProfileState>>,
    pub(super) last_policy_json: Mutex<Option<String>>,
    pub(super) last_power_device_revision: Mutex<Option<u64>>,
    pub(super) signal_tx: broadcast::Sender<DbusSignalEvent>,
}

impl Drop for LiveUccdBackend {
    fn drop(&mut self) {
        let skip_platform_drop = self.platform.kind() == PlatformBackendKind::Uwcc
            && (!self.was_hardware_activated()
                || ucc_config::is_read_only_preview()
                || self.is_vendor_unsupported()
                || self.is_ec_poisoned());
        if skip_platform_drop {
            // Keep an Arc clone alive so `UwccBackend::drop` never executes live EC teardown
            // writes on pre-ownership failure, read-only preview, unsupported vendor, or poisoned
            // EC shutdown (zero `unsafe` required under `forbid(unsafe_code)`).
            std::mem::forget(Arc::clone(&self.platform));
        }
    }
}

impl LiveUccdBackend {
    /// Builds a backend from explicit dependencies (`MockPlatformBackend`, `MockSysfs`, temp config, etc.).
    pub fn new(deps: UccdDependencies) -> Self {
        Self::new_with_preloaded_config(deps, None, None, None, false)
    }

    /// Overrides the monotonic clock used by this backend (useful for deterministic tests).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        // Reuse the `TxJournal` already replayed and compacted by `new_with_preloaded_config`
        // instead of allocating a second handle and re-replaying the journal file on startup.
        // In read-only preview, pass a non-existent noop path so `ProfileTxEngine::new` never
        // truncates torn tails in-place on the live journal file.
        let facade_journal = if ucc_config::is_read_only_preview() {
            Arc::new(ucc_daemon_core::TxJournal::new_with_boot_id(
                self.tx_journal.path().with_extension("preview_noop"),
                clock.boot_id(),
            ))
        } else {
            Arc::clone(&self.tx_journal)
        };
        self.facade = Arc::new(crate::facade::UccdFacade::from_hardware_clock_with_journal(
            Arc::clone(&clock),
            facade_journal,
            crate::facade::capability_snapshot_from_platform(&self.capabilities),
            ucc_config::is_read_only_preview(),
        ));
        self.clock = clock;
        self
    }

    /// Returns the thin M16 `UccdFacade` delegating to `ucc-daemon-core`.
    pub fn facade(&self) -> &Arc<crate::facade::UccdFacade> {
        &self.facade
    }

    /// Returns the durable `TxJournal` backing profile transactions (for recovery & fault tests).
    pub fn tx_journal(&self) -> &Arc<ucc_daemon_core::TxJournal> {
        &self.tx_journal
    }

    /// Attaches a `uwcc-rs` capability descriptor (`struct uwcc_info`) for driver-health diagnostics.
    pub fn with_uwcc_info(mut self, info: UwccInfo) -> Self {
        self.uwcc_info = Some(info);
        self
    }

    fn new_with_preloaded_config(
        deps: UccdDependencies,
        preloaded: Option<(UccSettings, bool, bool)>,
        uwcc_info: Option<UwccInfo>,
        preloaded_dmi: Option<DmiInfo>,
        defer_startup_journal_compact: bool,
    ) -> Self {
        let capabilities = deps.platform.capabilities();
        let chassis_dmi = if let Some(dmi) = preloaded_dmi {
            dmi
        } else if deps.sys_root == Path::new("/") {
            DmiInfo::read_from_sysfs(deps.sysfs.as_ref())
        } else {
            let mut dmi = DmiInfo::read_from_sysfs(deps.sysfs.as_ref());
            let scoped_board = deps.sys_root.join("sys/class/dmi/id/board_name");
            if let Ok(board) = deps.sysfs.read(&scoped_board) {
                let trimmed = board.trim();
                if !trimmed.is_empty() {
                    dmi.board_name = trimmed.to_string();
                }
            }
            let scoped_product = deps.sys_root.join("sys/class/dmi/id/product_name");
            if let Ok(product) = deps.sysfs.read(&scoped_product) {
                let trimmed = product.trim();
                if !trimmed.is_empty() {
                    dmi.product_name = trimmed.to_string();
                }
            }
            dmi
        };
        let chassis_cpu_vendor = if deps.sys_root == Path::new("/") {
            ucc_hardware::CpuVendor::read_from_sysfs(deps.sysfs.as_ref())
        } else {
            deps.sysfs
                .read(&deps.sys_root.join("proc/cpuinfo"))
                .ok()
                .and_then(|raw| {
                    raw.lines().find_map(|line| {
                        line.strip_prefix("vendor_id")
                            .and_then(|r| r.split_once(':'))
                            .map(|(_, v)| ucc_hardware::CpuVendor::from_str_hint(v))
                            .filter(|v| *v != ucc_hardware::CpuVendor::Unknown)
                    })
                })
                .unwrap_or_else(|| ucc_hardware::CpuVendor::read_from_sysfs(deps.sysfs.as_ref()))
        };
        let mux_supports_dds =
            ucc_hardware::disambiguate_chassis_profile(&chassis_dmi, chassis_cpu_vendor, None)
                .supports_dds;
        let (mut settings, recovered, has_persisted_config) = match preloaded {
            Some(cfg) => cfg,
            None => {
                let read_path = deps.config_manager.resolve_read_path();
                match read_path {
                    Some(path) => {
                        if let Some(dir) = path.parent() {
                            let _ = ucc_config::cleanup_temp_files(dir);
                        }
                        match ConfigManager::load_with_recovery(&path) {
                            Ok((s, was_rec)) => (s, was_rec, true),
                            Err(err) => {
                                tracing::warn!(
                                    path = %path.display(),
                                    error = %err,
                                    "Failed to load persisted config; falling back to default settings"
                                );
                                (create_default_settings(), true, false)
                            }
                        }
                    }
                    None => (create_default_settings(), false, false),
                }
            }
        };

        let mut custom_fan_map = default_custom_fan_profiles();
        if let Some(ref saved_fans) = settings.custom_fan_profiles {
            for (id, entry) in saved_fans {
                if let Some((fp, _)) =
                    normalize_and_parse_custom_fan_profile(id, &entry.name, &entry.json)
                {
                    custom_fan_map.insert(id.clone(), fp);
                }
            }
        }

        let wc_supported = capabilities.device.water_cooler_supported;
        let power_policy = PowerPolicy::new();
        let initial_phys = Self::detect_physical_power_source_for(&deps.sysfs, &deps.sys_root);
        let initial_decision = power_policy.evaluate(initial_phys, false);
        let configured_initial_profile = settings
            .get_active_profile_for_mode(initial_decision.profile_state.as_str())
            .cloned()
            .unwrap_or_else(default_high_performance_profile);
        let active_profile = Self::build_unapplied_hardware_profile(
            deps.platform.as_ref(),
            deps.sysfs.as_ref(),
            &deps.sys_root,
            &capabilities,
        );

        let fan_enabled = settings
            .fan_control_enabled
            .unwrap_or(configured_initial_profile.fan.use_control);
        let mut base_fan_profile = FanProfile::new(
            &configured_initial_profile.fan.fan_profile,
            &configured_initial_profile.fan.fan_profile,
        );
        base_fan_profile.table_cpu = configured_initial_profile.fan.table_cpu.clone();
        base_fan_profile.table_gpu = configured_initial_profile.fan.table_gpu.clone();
        base_fan_profile.table_pump = configured_initial_profile.fan.table_pump.clone();
        base_fan_profile.table_water_cooler_fan = configured_initial_profile
            .fan
            .table_water_cooler_fan
            .clone();

        let fan_controller = Arc::new(Mutex::new(FanController::new(
            deps.platform.as_ref(),
            base_fan_profile,
            configured_initial_profile.fan.same_speed,
        )));

        let history = Arc::new(MetricsHistoryStore::new());
        if let Some(horizon_s) = settings.monitor_history_horizon_seconds {
            history.set_horizon_seconds(horizon_s);
        }
        let initial_sensor_collection = settings.sensor_data_collection.unwrap_or(true);
        let initial_dgpu_d0_metrics = settings.dgpu_d0_metrics.unwrap_or(true);
        let nvml = Arc::new(OnceLock::new());
        if let Some(ref existing_nvml) = deps.telemetry_config.nvml {
            let _ = nvml.set(Arc::clone(existing_nvml));
        }
        let mut telemetry_collector = TelemetryCollector::new(
            Arc::clone(&deps.sysfs),
            deps.telemetry_config,
            Arc::clone(&history),
        );
        telemetry_collector.set_dgpu_d0_metrics(initial_dgpu_d0_metrics);
        let telemetry = Arc::new(Mutex::new(telemetry_collector));

        deps.lighting_transport
            .set_lightbar_power_limit_percent(settings.experimental.lightbar_power_limit_percent);
        let keyboard_ctrl = KeyboardBacklightController::new(Arc::clone(&deps.lighting_transport));
        let mut lightbar_ctrl = LightbarController::new(Arc::clone(&deps.lighting_transport));
        if let Some(ref lb_val) = settings.lightbar {
            lightbar_ctrl.seed_settings(lb_val);
        }

        if let Some(ref pd_val) = settings.power_devices {
            if PowerDeviceController::validate(pd_val).is_ok() {
                let _ = deps.power_devices.set_settings(pd_val.clone());
            } else {
                settings.power_devices = None;
            }
        }

        let power_wc_enables_wc = settings
            .state_map
            .get("power_wc")
            .and_then(|id| settings.get_profile_or_builtin(id))
            .is_some_and(|p| p.fan.enable_water_cooler);
        let initial_wc_enabled = wc_supported
            && settings.water_cooler_enabled.unwrap_or(
                configured_initial_profile.fan.enable_water_cooler || power_wc_enables_wc,
            );
        let initial_wc_user_disabled = settings.water_cooler_enabled == Some(false);

        let mut cooler_ctrl = CoolerController::new();
        if let Some(ref led_val) = settings.water_cooler_led {
            cooling::apply_saved_wc_led_preference(&mut cooler_ctrl, led_val);
        }
        let (signal_tx, _) = broadcast::channel(256);
        let clock: Arc<dyn Clock> = Arc::new(RealClock);
        let tx_journal_path = if cfg!(windows)
            && (deps.sys_root == Path::new("/")
                || deps.sys_root.as_os_str().is_empty()
                || deps.sys_root == Path::new(r"\\?\UCC_NO_SYSFS_ROOT"))
        {
            ucc_config::default_runtime_dir().join("tx_journal.json")
        } else {
            deps.sys_root.join("var/lib/ucc/tx_journal.json")
        };
        let tx_journal = Arc::new(ucc_daemon_core::TxJournal::new_with_boot_id(
            tx_journal_path,
            clock.boot_id(),
        ));

        let defer_journal_io = ucc_config::is_read_only_preview() || defer_startup_journal_compact;
        let mut initial_replay_failed = false;
        let seed_tx_id = if defer_journal_io {
            1
        } else {
            match tx_journal.replay_and_recover() {
                Ok(r) => {
                    // UCC-04: Preserve all unresolved journal records (including prior-boot records)
                    // on disk so `ProfileTxEngine::new` latches fail-closed durability/reapply state.
                    // Startup replay/compaction is deferred to `activate_hardware()` in production
                    // until exclusive D-Bus ownership is established so a rival process cannot mutate
                    // or truncate the primary's journal.
                    let next_tx_id = r.max_tx_id.checked_add(1);
                    if !r.unresolved_tx_ids.is_empty() {
                        tracing::warn!(
                            unresolved_tx_ids = ?r.unresolved_tx_ids,
                            current_boot_tx_ids = ?r.unresolved_current_boot_tx_ids,
                            prior_boot_tx_ids = ?r.unresolved_prior_boot_tx_ids,
                            "TxJournal replay found unresolved transactions; preserving journal fail-closed"
                        );
                    } else if next_tx_id.is_none() {
                        tracing::warn!(
                            "TxJournal tx_id space exhausted; preserving journal fail-closed"
                        );
                    } else if std::fs::symlink_metadata(tx_journal.path())
                        .map(|m| {
                            m.is_file()
                                && m.len() >= (ucc_daemon_core::MAX_JOURNAL_BYTES / 2) as u64
                        })
                        .unwrap_or(false)
                    {
                        if let Err(err) = tx_journal.compact(&[]) {
                            tracing::warn!(%err, "TxJournal compact failed at half-capacity threshold");
                        }
                    }
                    next_tx_id.unwrap_or(u64::MAX).max(1)
                }
                Err(err) => {
                    tracing::warn!(%err, "TxJournal replay_and_recover failed; resetting seed tx id");
                    initial_replay_failed = true;
                    1
                }
            }
        };
        let facade_journal = if defer_journal_io {
            // Pass a non-existent noop path so `ProfileTxEngine::new` never truncates torn tails
            // in-place during read-only preview or before exclusive D-Bus ownership is acquired.
            Arc::new(ucc_daemon_core::TxJournal::new_with_boot_id(
                tx_journal.path().with_extension("deferred_noop"),
                clock.boot_id(),
            ))
        } else {
            Arc::clone(&tx_journal)
        };
        let facade = Arc::new(crate::facade::UccdFacade::from_hardware_clock_with_journal(
            Arc::clone(&clock),
            facade_journal,
            crate::facade::capability_snapshot_from_platform(&capabilities),
            ucc_config::is_read_only_preview(),
        ));
        if initial_replay_failed {
            facade.mark_journal_durability_unknown();
        }
        let initial_boot_lighting_saved = settings
            .extra
            .get("hardwareBootLighting")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        Self {
            device_name: deps.device_name,
            platform: deps.platform,
            uwcc_info,
            #[cfg(windows)]
            windows_transports: OnceLock::new(),
            clock: Arc::clone(&clock),
            facade,
            tx_journal,
            next_journal_tx_id: AtomicU64::new(seed_tx_id),
            tx_journal_io_lock: Mutex::new((0, false)),
            startup_tx_journal_recovered: Arc::new(AtomicBool::new(
                !defer_startup_journal_compact || ucc_config::is_read_only_preview(),
            )),
            p0_shutdown_done: AtomicBool::new(false),
            p0_shutdown_in_progress: AtomicBool::new(false),
            p0_suspend_handed_off: Arc::new(AtomicBool::new(false)),
            last_fan_lease_degraded_probe_rev: AtomicU64::new(0),
            sysfs: deps.sysfs,
            sys_root: deps.sys_root,
            capabilities,
            mux_supports_dds,
            pending_mux_boot_mode: Mutex::new(None),
            config_manager: Mutex::new(deps.config_manager),
            settings: Arc::new(RwLock::new(settings)),
            config_recovered: AtomicBool::new(recovered),
            has_persisted_config: AtomicBool::new(has_persisted_config),
            active_profile: RwLock::new(active_profile),
            temp_profile_name: RwLock::new(None),
            custom_fan_profiles: RwLock::new(custom_fan_map),
            custom_fan_profile_cache: Mutex::new(HashMap::new()),
            history,
            telemetry,
            latest_telemetry: RwLock::new(None),
            fan_controller,
            temporary_fan_curves: Mutex::new(None),
            temporary_saved_fan_profile_id: Mutex::new(None),
            latest_fans: RwLock::new(None),
            latest_fan_rpms: RwLock::new(Vec::new()),
            fan_control_enabled: AtomicBool::new(fan_enabled),
            deadman_cycle_seq: AtomicU64::new(0),
            deadman_heartbeat_lock: Mutex::new(()),
            cooler_controller: Arc::new(Mutex::new(cooler_ctrl)),
            water_cooler_enabled: AtomicBool::new(initial_wc_enabled),
            water_cooler_user_disabled: AtomicBool::new(initial_wc_user_disabled),
            water_cooler_available: AtomicBool::new(wc_supported),
            water_cooler_connected: AtomicBool::new(false),
            pwup_disable_pending: AtomicBool::new(false),
            cooler_suspending: Arc::new(AtomicBool::new(false)),
            thermal_watchdog_fenced: Arc::new(AtomicBool::new(false)),
            suspend_fans_auto_verified: AtomicBool::new(true),
            watchdog_auto_verified: AtomicBool::new(true),
            fence_transition_lock: Mutex::new(()),
            sleep_op_lock: Mutex::new(()),
            sleep_epoch: AtomicU64::new(0),
            keyboard_ctrl: Arc::new(Mutex::new(keyboard_ctrl)),
            lightbar_ctrl: Arc::new(Mutex::new(lightbar_ctrl)),
            boot_lighting_saved: Mutex::new(initial_boot_lighting_saved),
            lightbar_animating: AtomicBool::new(false),
            lightbar_mode_reapply_pending: AtomicBool::new(false),
            pending_facade_partial_degraded_epoch: AtomicU64::new(u64::MAX),
            facade_partial_degraded_flush_lock: Mutex::new(()),
            lightbar_wake: Arc::new((Mutex::new(0), Condvar::new())),
            telemetry_wake: Arc::new((Mutex::new(0), Condvar::new())),
            adaptive_cadence: adaptive_telemetry::AdaptiveTelemetryCadence::new(),
            power_wake: Arc::new((Mutex::new(0), Condvar::new())),
            disconnect_reconcile: Arc::new((AtomicBool::new(false), tokio::sync::Notify::new())),
            power_supply_dir_cache: Mutex::new((0, None)),
            lid_closed: AtomicBool::new(false),
            lid_publish_lock: Mutex::new(()),
            lid_saved_keyboard_states: Mutex::new(None),
            lid_saved_wc_rgb: Mutex::new(None),
            power_devices: deps.power_devices,
            power_policy: RwLock::new(power_policy),
            power_request_expiries: Mutex::new(HashMap::new()),
            next_power_request_expiry_ns: AtomicU64::new(u64::MAX),
            lid_controller: Mutex::new(LidController::new(deps.lid_policy)),
            sensor_data_collection: AtomicBool::new(initial_sensor_collection),
            dgpu_d0_metrics: AtomicBool::new(initial_dgpu_d0_metrics),
            shutting_down: Arc::new(AtomicBool::new(false)),
            shutdown_wait_expired: Arc::new(AtomicBool::new(false)),
            prime_degraded: AtomicBool::new(false),
            startup_degraded: AtomicBool::new(false),
            telemetry_poll_in_flight: AtomicBool::new(false),
            hardware_activation_pending: AtomicBool::new(false),
            hardware_activated: Arc::new(AtomicBool::new(false)),
            activation_wait: Arc::new((Mutex::new(false), Condvar::new())),
            activation_waiters: AtomicUsize::new(0),
            in_flight_ops_wait: Arc::new((Mutex::new(0), Condvar::new())),
            in_flight_ops_waiters: Arc::new(AtomicUsize::new(0)),
            nvml,
            nvml_permanently_unavailable: Arc::new(AtomicBool::new(false)),
            nvml_initial_probe_done: Arc::new(AtomicBool::new(false)),
            nvml_lazy_init_in_flight: AtomicBool::new(false),
            nvml_init_handle: Mutex::new(None),
            nvml_ctgp_reapply_pending: Arc::new(AtomicBool::new(false)),
            nvml_ctgp_reapply_failures: AtomicU8::new(0),
            dgpu_tuning_active: AtomicBool::new(false),
            last_daemon_win_lock_ms: AtomicU64::new(0),
            mode_button_custom_max_prev: Mutex::new(None),
            fan_boost_hotkey_active: AtomicBool::new(false),
            primed_read_only: AtomicBool::new(false),
            nvml_power_cache: Mutex::new(nvml_cache::NvmlPowerCache::default()),
            mode_reapply_pending: AtomicBool::new(false),
            mode_reapply_notice_pending: Mutex::new(false),
            initial_cpu_defaults: Mutex::new(None),
            initial_tdp_defaults: Mutex::new(None),
            pending_delete_tdp_restore: Mutex::new(None),
            cached_real_topology: Mutex::new(None),
            cached_mock_core_types: Mutex::new(HashMap::new()),
            cached_system_info: OnceLock::new(),
            prime_state_cache: Mutex::new(None),
            prime_state_cache_gen: AtomicU64::new(0),
            profile_commit_epoch: AtomicU64::new(0),
            active_profile_replace_seq: AtomicU64::new(0),
            base_profile_sync_seq: AtomicU64::new(0),
            next_profile_tx_id: AtomicU64::new(0),
            last_committed_profile_gen: AtomicU64::new(0),
            next_custom_profile_seq: AtomicU64::new(0),
            cpu_write_seq: AtomicU64::new(0),
            tcc_write_seq: AtomicU64::new(0),
            brightness_write_seq: AtomicU64::new(0),
            webcam_write_seq: AtomicU64::new(0),
            dynamic_boost_write_seq: AtomicU64::new(0),
            tdp_write_seq: AtomicU64::new(0),
            odm_write_seq: AtomicU64::new(0),
            charging_write_seq: AtomicU64::new(0),
            charging_op_seq: ChargingOpSeqs::default(),
            in_flight_charging_baselines: Mutex::new(InFlightChargingBaselines::default()),
            ctgp_write_seq: AtomicU64::new(0),
            ctgp_commit_seq: AtomicU64::new(0),
            last_direct_ctgp_offset: Mutex::new(None),
            kb_write_seq: AtomicU64::new(0),
            kb_hw_writer_seq: AtomicU64::new(0),
            kb_settings_commit_seq: AtomicU64::new(0),
            kb_direct_commit_seq: AtomicU64::new(0),
            last_direct_kb_snapshot: Mutex::new(None),
            webcam_direct_commit_seq: AtomicU64::new(0),
            last_direct_webcam: Mutex::new(None),
            brightness_direct_commit_seq: AtomicU64::new(0),
            last_direct_brightness: Mutex::new(None),
            lightbar_commit_seq: AtomicU64::new(0),
            in_flight_profile_txs: AtomicUsize::new(0),
            sleep_state_pending_clear: AtomicBool::new(false),
            lightbar_recovery: Mutex::new(LightbarRecoveryState::default()),
            keyboard_resume_pending: AtomicBool::new(false),
            resume_deferred_usb_sleep_charging: AtomicBool::new(false),
            resume_deferred_fn_lock: AtomicBool::new(false),
            resume_deferred_mode_button_ec: AtomicBool::new(false),
            resume_deferred_cooler_replay: AtomicBool::new(false),
            resume_deferred_lid_restore: AtomicBool::new(false),
            client_mutated_keyboard_backlight: AtomicBool::new(false),
            client_mutated_lightbar: AtomicBool::new(false),
            client_mutated_power_devices: AtomicBool::new(false),
            client_mutated_fn_lock: AtomicBool::new(false),
            client_mutated_usb_sleep_charging: AtomicBool::new(false),
            cpu_reapply_attempts: AtomicU32::new(0),
            in_flight_cpu_baselines: Mutex::new(Vec::new()),
            in_flight_tdp_baselines: Mutex::new(Vec::new()),
            in_flight_odm_baselines: Mutex::new(Vec::new()),
            in_flight_ctgp_baselines: Mutex::new(Vec::new()),
            in_flight_kb_baselines: Mutex::new(Vec::new()),
            in_flight_tcc_baselines: Mutex::new(Vec::new()),
            in_flight_brightness_baselines: Mutex::new(Vec::new()),
            in_flight_webcam_baselines: Mutex::new(Vec::new()),
            in_flight_dynamic_boost_baselines: Mutex::new(Vec::new()),
            latest_committed_profile: Mutex::new(None),
            hw_reconcile_lock: Mutex::new(()),
            fan_curves_io_lock: Mutex::new(()),
            reconcile_backoff: Mutex::new(None),
            charging_commit_state: Mutex::new(ChargingCommittedState::default()),
            disconnected_senders: Mutex::new(DisconnectedSendersState::default()),
            cpu_policy_applied_rev: Mutex::new(None),
            cpu_load_sampler: Mutex::new(cpu_load_l2::CpuLoadSampler::new()),
            desired_type_c_priority: Arc::new(Mutex::new(None)),
            last_physical_power_source: Mutex::new(initial_phys),
            last_power_state: Mutex::new(None),
            last_applied_profile_state: Mutex::new(None),
            last_effective_mode: Mutex::new(None),
            last_policy_json: Mutex::new(None),
            last_power_device_revision: Mutex::new(None),
            signal_tx,
        }
    }

    /// Probes real platform hardware and system paths, degrading gracefully when optional drivers are absent.
    pub fn new_production() -> Self {
        let sysfs: Arc<dyn Sysfs> = Arc::new(RealSysfs);
        #[cfg(windows)]
        let dmi = DmiInfo::read_from_windows();
        #[cfg(not(windows))]
        let dmi = DmiInfo::read_from_sysfs(sysfs.as_ref());
        #[cfg(windows)]
        let windows_transports = init_windows_platform_transports();
        let config_manager = ConfigManager::new();
        let read_path = config_manager.resolve_read_path();
        let (settings, recovered, has_persisted_config) = match read_path {
            Some(path) => {
                if let Some(dir) = path.parent() {
                    let _ = ucc_config::cleanup_temp_files(dir);
                }
                match ConfigManager::load_with_recovery(&path) {
                    Ok((s, was_rec)) => (s, was_rec, true),
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "Failed to load persisted config; falling back to default settings"
                        );
                        (create_default_settings(), true, false)
                    }
                }
            }
            None => (create_default_settings(), false, false),
        };
        let settings_choice = settings.platform_backend.clone();
        let env_override = std::env::var(ENV_PLATFORM_BACKEND).ok();
        let (platform, uwcc_info) = select_platform_backend_with_info(
            env_override.as_deref(),
            settings_choice.as_deref(),
            &dmi,
            &sysfs,
        );
        #[cfg(windows)]
        let sys_root = PathBuf::from(r"\\?\UCC_NO_SYSFS_ROOT");
        #[cfg(not(windows))]
        let sys_root = PathBuf::from("/");
        let lighting_transport =
            select_lighting_transport_with_platform(&platform, sysfs.as_ref(), &sys_root);

        let manufacturer = classify_manufacturer(&dmi.sys_vendor, &dmi.board_vendor);
        let model =
            build_laptop_model(platform.capabilities().device.device_id, manufacturer, &dmi);

        // Defer NVML initialization off the critical Type=dbus startup path so D3cold dGPU
        // wake never stalls daemon startup.
        let telemetry_config = TelemetryConfig {
            sys_root: sys_root.clone(),
            nvml: None,
            ..Default::default()
        };

        let backend = Self::new_with_preloaded_config(
            UccdDependencies {
                device_name: model,
                platform,
                sysfs: Arc::clone(&sysfs),
                lighting_transport,
                config_manager,
                sys_root,
                telemetry_config,
                power_devices: PowerDeviceController::default(),
                lid_policy: LidPolicyConfig::default(),
            },
            Some((settings, recovered, has_persisted_config)),
            uwcc_info,
            Some(dmi),
            true,
        );
        #[cfg(windows)]
        let _ = backend.windows_transports.set(windows_transports);
        backend.load_aquaris_saved_state_from(&cooling::default_aquaris_config_path());

        // Initialize NVML on a tracked background thread and attach it once ready, aborting
        // cleanly if daemon shutdown begins before initialization completes.
        let nvml_slot = Arc::clone(&backend.nvml);
        let nvml_perm_unavail_bg = Arc::clone(&backend.nvml_permanently_unavailable);
        let nvml_initial_done_bg = Arc::clone(&backend.nvml_initial_probe_done);
        let telemetry_arc = Arc::clone(&backend.telemetry);
        let sysfs_bg = Arc::clone(&backend.sysfs);
        let history_bg = Arc::clone(&backend.history);
        let sys_root_bg = backend.sys_root.clone();
        let shutting_down_bg = Arc::clone(&backend.shutting_down);
        let nvml_ctgp_reapply_bg = Arc::clone(&backend.nvml_ctgp_reapply_pending);
        match std::thread::Builder::new()
            .name("uccd-nvml-init".to_string())
            .spawn(move || {
                struct ProbeDoneGuard(Arc<AtomicBool>);
                impl Drop for ProbeDoneGuard {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::Release);
                    }
                }
                let _probe_done_guard = ProbeDoneGuard(Arc::clone(&nvml_initial_done_bg));
                if shutting_down_bg.load(Ordering::SeqCst) {
                    return;
                }
                match NvmlWrapper::new(NvidiaPowerGuard::default()) {
                    Ok(wrapper) => {
                        if shutting_down_bg.load(Ordering::SeqCst) {
                            return;
                        }
                        let nvml = Arc::new(wrapper);
                        let _ = nvml_slot.set(Arc::clone(&nvml));
                        let mut tel = telemetry_arc.lock().unwrap_or_else(|e| e.into_inner());
                        let d0 = tel.dgpu_d0_metrics();
                        *tel = TelemetryCollector::new(
                            sysfs_bg,
                            TelemetryConfig {
                                sys_root: sys_root_bg,
                                nvml: Some(nvml),
                                ..Default::default()
                            },
                            history_bg,
                        );
                        tel.set_dgpu_d0_metrics(d0);
                        drop(tel);
                        nvml_ctgp_reapply_bg.store(true, Ordering::SeqCst);
                    }
                    Err(ucc_hardware::NvmlError::GpuSuspended) => {
                        // UCC-14: Keep `nvml_slot` unset without marking permanently unavailable so
                        // `poll_telemetry_once` can lazily retry once the dGPU transitions to `active`.
                        tracing::debug!(
                            "Deferring NVML initialization while NVIDIA dGPU is suspended (D3cold)"
                        );
                    }
                    Err(ucc_hardware::NvmlError::NoGpuFound) => {
                        nvml_perm_unavail_bg.store(true, Ordering::Release);
                        tracing::debug!(
                            "No NVIDIA GPU found at startup; disabling lazy NVML retry"
                        );
                    }
                    Err(err) => {
                        nvml_perm_unavail_bg.store(true, Ordering::Release);
                        tracing::warn!(%err, "NVML unavailable at startup; disabling lazy retry");
                    }
                }
            }) {
            Ok(handle) => {
                *backend.lock_mutex(&backend.nvml_init_handle) = Some(handle);
            }
            Err(err) => {
                backend
                    .nvml_initial_probe_done
                    .store(true, Ordering::Release);
                tracing::warn!("Failed to spawn uccd-nvml-init worker thread: {err}");
            }
        }

        backend
    }

    /// Returns the initialized NVML wrapper if available (non-blocking).
    pub(super) fn nvml_wrapper(&self) -> Option<Arc<NvmlWrapper>> {
        self.nvml.get().cloned()
    }

    /// Wakes the lightbar worker thread immediately (animation or bounded recovery retry).
    pub(super) fn wake_lightbar_worker(&self) {
        let (lock, cvar) = &*self.lightbar_wake;
        {
            let mut seq = self.lock_mutex(lock);
            *seq = seq.wrapping_add(1);
        }
        cvar.notify_all();
    }

    /// Updates the lightbar animation state and wakes the lightbar worker thread immediately.
    pub(super) fn set_lightbar_animating(&self, animating: bool) {
        self.lightbar_animating.store(animating, Ordering::SeqCst);
        if animating {
            self.wake_lightbar_worker();
        }
    }

    /// Records a pending lightbar resume and/or lid-open recovery for `(epoch, lightbar_commit_seq)`
    /// and wakes the lightbar worker thread (`UCC-13`).
    pub(super) fn schedule_lightbar_recovery(
        &self,
        epoch: u64,
        needs_resume: bool,
        needs_lid_open: bool,
    ) {
        if !needs_resume && !needs_lid_open {
            return;
        }
        if self.sleep_epoch.load(Ordering::SeqCst) != epoch {
            return;
        }
        {
            let mut st = self.lock_mutex(&self.lightbar_recovery);
            if self.sleep_epoch.load(Ordering::SeqCst) != epoch {
                return;
            }
            let commit_seq = self.lightbar_commit_seq.load(Ordering::SeqCst);
            if st.sleep_epoch == epoch
                && st.commit_seq == commit_seq
                && st.attempts < LIGHTBAR_RECOVERY_MAX_ATTEMPTS
            {
                st.needs_resume |= needs_resume;
                st.needs_lid_open |= needs_lid_open;
                st.attempts = 0;
                st.next_retry_at = None;
            } else {
                *st = LightbarRecoveryState {
                    sleep_epoch: epoch,
                    commit_seq,
                    needs_resume,
                    needs_lid_open,
                    attempts: 0,
                    next_retry_at: None,
                };
            }
        }
        self.wake_lightbar_worker();
    }

    /// Replaces pending lightbar recovery flags for `(epoch, expected_commit_seq)` after a
    /// partial-success recovery attempt so already-succeeded steps are not replayed (`R8-P2`).
    pub(super) fn replace_lightbar_recovery(
        &self,
        epoch: u64,
        expected_commit_seq: u64,
        needs_resume: bool,
        needs_lid_open: bool,
    ) {
        if !needs_resume && !needs_lid_open {
            self.clear_lightbar_recovery_if_matches(epoch, expected_commit_seq);
            return;
        }
        if self.sleep_epoch.load(Ordering::SeqCst) != epoch
            || self.lightbar_commit_seq.load(Ordering::SeqCst) != expected_commit_seq
        {
            return;
        }
        {
            let mut st = self.lock_mutex(&self.lightbar_recovery);
            if self.sleep_epoch.load(Ordering::SeqCst) != epoch
                || self.lightbar_commit_seq.load(Ordering::SeqCst) != expected_commit_seq
            {
                return;
            }
            *st = LightbarRecoveryState {
                sleep_epoch: epoch,
                commit_seq: expected_commit_seq,
                needs_resume,
                needs_lid_open,
                attempts: 0,
                next_retry_at: None,
            };
        }
        self.wake_lightbar_worker();
    }

    pub(super) fn clear_lightbar_recovery(&self) {
        self.lock_mutex(&self.lightbar_recovery).clear();
    }

    pub(super) fn clear_lightbar_recovery_if_matches(&self, epoch: u64, commit_seq: u64) {
        let mut st = self.lock_mutex(&self.lightbar_recovery);
        if st.sleep_epoch == epoch && st.commit_seq == commit_seq {
            st.clear();
        }
    }

    pub(super) fn clear_lightbar_lid_open_recovery(&self) {
        let mut st = self.lock_mutex(&self.lightbar_recovery);
        st.needs_lid_open = false;
        if !st.needs_resume {
            st.attempts = 0;
            st.next_retry_at = None;
        }
    }

    /// Computes the verified C02 `ResumeSafetyCheck` from actual `set_fans_auto()` confirmations
    /// for the current sleep epoch and thermal watchdog state (`UCC-03`).
    pub(super) fn current_resume_safety_check(
        &self,
    ) -> ucc_daemon_core::lifecycle::ResumeSafetyCheck {
        if self.is_vendor_unsupported() || ucc_config::is_read_only_preview() {
            ucc_daemon_core::lifecycle::ResumeSafetyCheck::NotApplicable
        } else if self.suspend_fans_auto_verified.load(Ordering::SeqCst)
            && self.watchdog_auto_verified.load(Ordering::SeqCst)
        {
            ucc_daemon_core::lifecycle::ResumeSafetyCheck::AutoVerified
        } else {
            ucc_daemon_core::lifecycle::ResumeSafetyCheck::SafetyPending
        }
    }

    pub(super) fn is_vendor_unsupported(&self) -> bool {
        self.capabilities.device.vendor == DeviceVendor::Unsupported
    }

    pub(super) fn get_device_name_impl(&self) -> String {
        let name = self.device_name.trim();
        if name.is_empty() {
            "ucc-rusted Laptop".to_string()
        } else {
            name.to_string()
        }
    }

    pub(super) fn webcam_sw_available_impl(&self) -> bool {
        !self.is_vendor_unsupported()
            && self.capabilities.device.webcam_switch
            && self.platform.is_available()
    }

    /// Synchronizes `latest_committed_profile` in-place when a direct setter commits a
    /// field mutation onto the currently active profile, preventing stale rollback targets.
    pub(super) fn sync_latest_committed_profile(&self, updated: &UccProfile) {
        let saved_fan_profile_id = self
            .lock_mutex(&self.temporary_saved_fan_profile_id)
            .clone();
        let mut latest = self.lock_mutex(&self.latest_committed_profile);
        if let Some(ref mut rec) = *latest {
            if rec.profile.id == updated.id {
                rec.profile = updated.clone();
                if let Some(orig_id) = saved_fan_profile_id {
                    rec.profile.fan.fan_profile = orig_id;
                }
            }
        }
    }

    pub(super) fn set_webcam_internal(&self, enabled: bool) -> bool {
        self.set_webcam_internal_checked(enabled, false)
    }

    pub(super) fn set_webcam_internal_checked(
        &self,
        enabled: bool,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        let shutdown_aborted = if allow_during_shutdown_rollback {
            self.shutdown_wait_expired.load(Ordering::SeqCst)
        } else {
            self.write_aborted_by_shutdown()
        };
        if shutdown_aborted
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || !self.webcam_sw_available_impl()
        {
            return false;
        }
        self.webcam_write_seq.fetch_add(1, Ordering::SeqCst);
        let ok = self.platform.set_webcam(enabled).is_ok();
        self.webcam_write_seq.fetch_add(1, Ordering::SeqCst);
        ok
    }

    pub(super) fn nested_sample_value(ts_ms: i64, data: i32) -> OwnedValue {
        let mut inner = HashMap::<String, OwnedValue>::new();
        inner.insert("timestamp".to_string(), OwnedValue::from(ts_ms));
        inner.insert("data".to_string(), OwnedValue::from(data));
        OwnedValue::try_from(ZValue::from(inner)).unwrap_or_else(|_| OwnedValue::from(data))
    }

    /// Returns the canonical wire label for the active [`PlatformBackendKind`].
    pub fn platform_backend_name(&self) -> &'static str {
        match self.platform.kind() {
            PlatformBackendKind::Uwcc => "uwcc",
            PlatformBackendKind::TuxedoIo => "tuxedo_io",
            PlatformBackendKind::WindowsWmi => "windows_wmi",
            PlatformBackendKind::Mock => "mock",
            PlatformBackendKind::Unsupported => "unsupported",
        }
    }

    /// Takes the tracked `uccd-nvml-init` worker `JoinHandle`, if still present.
    pub(crate) fn take_nvml_init_handle(&self) -> Option<std::thread::JoinHandle<()>> {
        self.lock_mutex(&self.nvml_init_handle).take()
    }

    /// Polls one pending kernel WMI hotkey event when running on `UwccBackend` (or `Mock`).
    pub fn poll_uwcc_wmi_event(
        &self,
    ) -> Result<Option<ucc_hardware::UwccWmiEvent>, ucc_hardware::PlatformError> {
        if !matches!(
            self.platform.kind(),
            PlatformBackendKind::Uwcc | PlatformBackendKind::Mock
        ) {
            return Err(ucc_hardware::PlatformError::Unsupported(
                "WMI event polling requires UwccBackend",
            ));
        }
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.write_aborted_by_shutdown()
        {
            return Ok(None);
        }
        self.platform.poll_wmi_event()
    }

    /// Returns the configured experimental `0x00B0` mode-button action (`"firmware"` by default).
    pub fn mode_button_action(&self) -> String {
        let action = self.get_mode_button_action_impl();
        if action == "default" {
            "firmware".to_string()
        } else if ucc_core::VALID_MODE_BUTTON_ACTIONS.contains(&action.as_str())
            || ucc_core::VALID_HOTKEY_ACTIONS.contains(&action.as_str())
        {
            action
        } else {
            "firmware".to_string()
        }
    }

    /// Returns the effective remapped action for `key_id` (`"default"` or `"firmware"` if unset).
    pub fn hotkey_action_for(&self, key_id: &str) -> String {
        let settings = self.read_rw(&self.settings);
        if let Some(configured) = settings.experimental.hotkey_actions.get(key_id) {
            if ucc_core::VALID_HOTKEY_ACTIONS.contains(&configured.as_str()) {
                return configured.clone();
            }
        }
        if key_id == "mode_button" {
            let legacy = &settings.experimental.mode_button_0x00b0_action;
            if ucc_dbus::is_valid_mode_button_action(legacy) {
                return legacy.clone();
            }
            return "firmware".to_string();
        }
        "default".to_string()
    }

    /// Returns `true` when the `HardwareArbiter` has latched `domain` as `Poisoned`.
    pub(super) fn is_domain_poisoned(&self, domain: ucc_daemon_core::HardwareDomain) -> bool {
        self.facade.arbiter().domain_health(domain) == ucc_daemon_core::HardwareHealth::Poisoned
    }

    /// Returns `true` when the `HardwareArbiter` has latched the EC domain as `Poisoned`.
    pub(super) fn is_ec_poisoned(&self) -> bool {
        self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Ec)
    }

    /// Returns `true` when the `HardwareArbiter` has latched the HID lighting domain as `Poisoned`.
    pub(super) fn is_hid_lighting_poisoned(&self) -> bool {
        self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::HidLighting)
    }

    /// Returns `true` when the `HardwareArbiter` has latched the BLE cooler domain as `Poisoned`.
    pub(super) fn is_ble_cooler_poisoned(&self) -> bool {
        self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::BleCooler)
    }

    /// Synchronizes EC `0x0741 BIT(0)` (`AP_EXIST`) with `experimental.modeButton0x00b0Action`
    /// and `experimental.hotkeyActions["mode_button"]`.
    pub fn sync_mode_button_ec_enable(&self, force_write_disable: bool) {
        self.sync_mode_button_ec_enable_inner(force_write_disable, false);
    }

    fn sync_mode_button_ec_enable_arbited(&self, force_write_disable: bool) -> bool {
        self.sync_mode_button_ec_enable_arbited_impl(force_write_disable, false)
    }

    fn sync_mode_button_ec_enable_try_arbited(&self, force_write_disable: bool) -> bool {
        self.sync_mode_button_ec_enable_arbited_impl(force_write_disable, true)
    }

    fn sync_mode_button_ec_enable_arbited_impl(
        &self,
        force_write_disable: bool,
        non_blocking: bool,
    ) -> bool {
        self.run_arbited_write(
            ucc_daemon_core::HardwareDomain::Ec,
            ucc_daemon_core::ArbiterPriority::P2Interactive,
            || {
                let op_guard = if non_blocking {
                    self.try_enter_hardware_op()
                } else {
                    self.enter_hardware_op()
                };
                let Some(_op_guard) = op_guard else {
                    return false;
                };
                self.sync_mode_button_ec_enable_inner(force_write_disable, true)
            },
        )
        .unwrap_or(false)
    }

    fn sync_mode_button_ec_enable_inner(
        &self,
        force_write_disable: bool,
        require_runtime_mutation: bool,
    ) -> bool {
        if ucc_config::is_read_only_preview() || self.is_vendor_unsupported() {
            return true;
        }
        if self.write_aborted_by_shutdown() {
            return false;
        }
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        let lifecycle_ok = if require_runtime_mutation {
            self.allows_runtime_mutation()
        } else {
            self.allows_runtime_resume_reconcile()
        };
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || !lifecycle_ok
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        let mode_act = self.hotkey_action_for("mode_button");
        let enable = mode_act != "firmware" && mode_act != "default";
        if enable || force_write_disable {
            if let Err(err) = self.platform.set_mode_enable(enable) {
                if !matches!(err, ucc_hardware::PlatformError::Unsupported(_)) {
                    tracing::warn!(
                        "Failed to set EC mode-enable (0x0741 BIT(0)) to {enable}: {err}"
                    );
                    return false;
                }
            }
        }
        true
    }

    /// Returns `true` when the active profile uses Custom ODM mode (`0x0741.0` held by EC),
    /// so a `0x00B0` mode-button event arriving while `mode_button == "firmware"` should cycle
    /// profiles in userspace instead of being silently dropped.
    pub fn should_cycle_profiles_on_firmware_mode_button(&self) -> bool {
        self.read_rw(&self.active_profile)
            .odm_profile_name
            .as_deref()
            .is_some_and(|name| name.trim().eq_ignore_ascii_case("custom"))
    }

    /// Re-synchronizes `FanController` with the live EC after hardware Fan Boost (`0x00A7`/
    /// `0x00AA`/`0x00AC`) or EC safety override (`0x00BB`) notifications.
    pub fn sync_fan_state_from_ec(&self) {
        if ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || self.write_aborted_by_shutdown()
            || !self.allows_runtime_mutation()
        {
            return;
        }
        let fan_enabled = self.fan_control_enabled.load(Ordering::SeqCst);
        if fan_enabled {
            self.tick_fans_once_in_place();
        } else {
            let need_tick = self
                .run_arbited_write(
                    ucc_daemon_core::HardwareDomain::Ec,
                    ucc_daemon_core::ArbiterPriority::P2Interactive,
                    || {
                        let Some(_op_guard) = self.enter_hardware_op() else {
                            return false;
                        };
                        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                        if self.write_aborted_by_shutdown()
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || self.is_ec_poisoned()
                            || !self.allows_runtime_mutation()
                        {
                            return false;
                        }
                        if self.fan_control_enabled.load(Ordering::SeqCst) {
                            return true;
                        }
                        let mut fc = self.lock_mutex(&self.fan_controller);
                        if let Err(err) = fc.restore_auto(self.platform.as_ref()) {
                            tracing::debug!("sync_fan_state_from_ec: restore_auto skipped: {err}");
                        }
                        false
                    },
                )
                .unwrap_or(false);
            if need_tick {
                self.tick_fans_once_in_place();
            }
        }
    }

    /// Handles system-level WMI EC events off the 50ms polling thread (`0x00AB`/`0x00C7`,
    /// `0x00AA`/`0x00AC`, `0x00AF`, `0x00B8`, `0x00BB`, `0x00C2`).
    pub fn handle_wmi_system_event(
        &self,
        kind: &str,
        raw_evt: ucc_hardware::UwccWmiEvent,
        emitter: Option<&dyn ucc_hardware::UinputEmitter>,
    ) {
        if self.write_aborted_by_shutdown() {
            return;
        }
        match kind {
            "dc_adapter_changed" => {
                tracing::info!(
                    code = format_args!("0x{:04x}", raw_evt.code),
                    "EC DC adapter change event received; restoring charging state and reconciling power profile"
                );
                if self.allows_runtime_mutation() && !self.is_tx_journal_blocked() {
                    self.restore_usb_sleep_charging_from_settings_arbited();
                    self.reapply_volatile_ec_state_best_effort();
                }
                self.invalidate_power_supply_cache();
                let applied_profile = self.reconcile_power_state_checked(true, false);
                if !applied_profile
                    && self.allows_runtime_mutation()
                    && !self.is_tx_journal_blocked()
                {
                    let active = self.read_rw(&self.active_profile).clone();
                    self.apply_charging_settings_for_profile_arbited(&active);
                }
            }
            "sync_fan_boost_from_ec" => {
                tracing::info!(
                    code = format_args!("0x{:04x}", raw_evt.code),
                    "EC Fan Boost auto-off/state event received; syncing FanController"
                );
                self.fan_boost_hotkey_active.store(false, Ordering::SeqCst);
                self.sync_fan_state_from_ec();
            }
            "sync_ec_safety" => {
                tracing::warn!(
                    code = format_args!("0x{:04x}", raw_evt.code),
                    "EC fan safety / emergency override (EV_SAFETY) event received; syncing FanController"
                );
                self.sync_fan_state_from_ec();
            }
            "sync_fn_lock_from_ec" => {
                if !self.is_vendor_unsupported()
                    && self.allows_runtime_mutation()
                    && !self.is_tx_journal_blocked()
                {
                    let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                    if self.write_aborted_by_shutdown()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                        || self.is_ec_poisoned()
                        || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                        || !self.allows_runtime_mutation()
                        || self.is_tx_journal_blocked()
                    {
                        return;
                    }
                    let live_fn_lock = self
                        .discover_fn_lock_path()
                        .and_then(|p| self.sysfs.read(&p).ok())
                        .and_then(|s| match s.trim() {
                            "1" => Some(true),
                            "0" => Some(false),
                            _ => None,
                        })
                        .or_else(|| self.platform.read_fn_lock().ok());
                    if let Some(live) = live_fn_lock {
                        let prev = self.read_rw(&self.settings).fn_lock_enabled;
                        if prev != Some(live) {
                            let mut deferred_durability_unknown = false;
                            let persisted = if ucc_config::is_read_only_preview() {
                                self.write_rw(&self.settings).fn_lock_enabled = Some(live);
                                true
                            } else {
                                let (persisted_opt, dur_unknown) = self
                                    .update_settings_with_commit_deferred(
                                        |s| {
                                            s.fn_lock_enabled = Some(live);
                                            Some(())
                                        },
                                        || {},
                                    );
                                deferred_durability_unknown = dur_unknown;
                                persisted_opt.is_some()
                            };
                            if persisted {
                                self.client_mutated_fn_lock.store(true, Ordering::SeqCst);
                                tracing::info!(
                                    fn_lock = live,
                                    "Synchronized fn_lock state from EC WMI 0x00B8"
                                );
                            }
                            drop(_reconcile_guard);
                            if deferred_durability_unknown {
                                self.facade.mark_journal_durability_unknown();
                            }
                        }
                    }
                }
                if let Some(em) = emitter {
                    let hotkey = ucc_hardware::translate_wmi_event(raw_evt);
                    if let Err(err) = em.emit_hotkey(hotkey) {
                        tracing::debug!(
                            "Failed emitting Fn-Lock WMI uinput event 0x{:04x}: {}",
                            raw_evt.code,
                            err
                        );
                    }
                }
            }
            "toggle_lightbar" => {
                if self
                    .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
                    .is_err()
                {
                    return;
                }
                let toggled = self
                    .run_arbited_write(
                        ucc_daemon_core::HardwareDomain::HidLighting,
                        ucc_daemon_core::ArbiterPriority::P2Interactive,
                        || self.toggle_lightbar_for_current_mode_impl(),
                    )
                    .flatten();
                if let Some((mode_key, new_enabled)) = toggled {
                    self.client_mutated_lightbar.store(true, Ordering::SeqCst);
                    tracing::info!(
                        code = format_args!("0x{:04x}", raw_evt.code),
                        power_mode = mode_key,
                        enabled = new_enabled,
                        "Toggled chassis lightbar via EC WMI 0x00AF"
                    );
                } else {
                    tracing::debug!(
                        code = format_args!("0x{:04x}", raw_evt.code),
                        "Chassis lightbar toggle via EC WMI 0x00AF skipped or failed"
                    );
                }
            }
            "sync_wc_pwup" => {
                tracing::info!(
                    code = format_args!("0x{:04x}", raw_evt.code),
                    "EC liquid cooler power level change (EV_HWOC 0x00C2) received; refreshing NVML baseline & PWUP"
                );
                self.invalidate_nvml_power_caches();
                if self.water_cooler_connected.load(Ordering::SeqCst)
                    && self.allows_runtime_mutation()
                {
                    self.sync_water_cooler_pwup(true);
                }
            }
            other => {
                tracing::debug!(kind = other, "Ignoring unknown WMI system event");
            }
        }
    }

    fn restore_usb_sleep_charging_from_settings_arbited(&self) -> bool {
        self.restore_usb_sleep_charging_from_settings_arbited_impl(false)
    }

    fn restore_usb_sleep_charging_from_settings_try_arbited(&self) -> bool {
        self.restore_usb_sleep_charging_from_settings_arbited_impl(true)
    }

    fn restore_usb_sleep_charging_from_settings_arbited_impl(&self, non_blocking: bool) -> bool {
        self.run_arbited_write(
            ucc_daemon_core::HardwareDomain::Ec,
            ucc_daemon_core::ArbiterPriority::P2Interactive,
            || {
                let op_guard = if non_blocking {
                    self.try_enter_hardware_op()
                } else {
                    self.enter_hardware_op()
                };
                let Some(_op_guard) = op_guard else {
                    return false;
                };
                self.restore_usb_sleep_charging_from_settings_inner(false, true)
            },
        )
        .unwrap_or(false)
    }

    fn restore_usb_sleep_charging_from_settings_inner(
        &self,
        skip_if_client_mutated: bool,
        require_runtime_mutation: bool,
    ) -> bool {
        if ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || !self.platform.is_available()
            || (skip_if_client_mutated
                && self
                    .client_mutated_usb_sleep_charging
                    .load(Ordering::SeqCst))
        {
            return true;
        }
        if self.write_aborted_by_shutdown() {
            return false;
        }
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        let lifecycle_ok = if require_runtime_mutation {
            self.allows_runtime_mutation()
        } else {
            self.allows_runtime_resume_reconcile()
        };
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || !lifecycle_ok
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        if skip_if_client_mutated
            && self
                .client_mutated_usb_sleep_charging
                .load(Ordering::SeqCst)
        {
            return true;
        }
        let Some(enabled) = self
            .read_rw(&self.settings)
            .extra
            .get("usbSleepCharging")
            .and_then(serde_json::Value::as_bool)
        else {
            return true;
        };
        if let Err(err) = self.platform.set_usb_sleep_charging(enabled) {
            if !matches!(err, ucc_hardware::PlatformError::Unsupported(_)) {
                tracing::warn!(
                    enabled,
                    "Failed restoring USB Sleep Charging (0x0767.4): {err}"
                );
                return false;
            }
        }
        true
    }

    /// Executes the configured `0x00B0` mode-button action off the 50ms WMI polling thread.
    pub fn handle_mode_button_action(
        &self,
        action: &str,
        emitter: Option<&dyn ucc_hardware::UinputEmitter>,
    ) {
        use ucc_dbus::UccdBackend as _;
        match action {
            "firmware" => {}
            "emit_key_f14" => {
                if let Some(em) = emitter {
                    if let Err(err) = em.emit_key_click(LINUX_KEY_F14) {
                        tracing::warn!("Failed emitting KEY_F14 for 0x00B0 mode button: {err}");
                    }
                } else {
                    tracing::warn!(
                        "Cannot emit KEY_F14 for 0x00B0 mode button: /dev/uinput unavailable"
                    );
                }
            }
            "cycle_profiles" => {
                let next_id = {
                    let settings = self.read_rw(&self.settings);
                    let active_id = self.read_rw(&self.active_profile).id.clone();
                    let mut ids: Vec<String> = settings.profiles.keys().cloned().collect();
                    ids.sort();
                    if ids.is_empty() {
                        None
                    } else {
                        let cur_idx = ids.iter().position(|id| id == &active_id);
                        let next_idx = cur_idx.map_or(0, |i| (i + 1) % ids.len());
                        Some(ids[next_idx].clone())
                    }
                };
                if let Some(id) = next_id {
                    if !self.set_active_profile(&id) {
                        tracing::warn!("0x00B0 cycle_profiles failed to activate profile '{id}'");
                    }
                }
            }
            "toggle_custom_max" => {
                if ucc_config::is_read_only_preview()
                    || self.write_aborted_by_shutdown()
                    || !self.allows_runtime_mutation()
                    || self.is_tx_journal_blocked()
                {
                    return;
                }
                if !self.is_vendor_unsupported() && self.platform.is_available() {
                    let Some(Some(boost_res)) = self.run_arbited_write(
                        ucc_daemon_core::HardwareDomain::Ec,
                        ucc_daemon_core::ArbiterPriority::P2Interactive,
                        || {
                            let _op_guard = self.enter_hardware_op()?;
                            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                            if self.write_aborted_by_shutdown()
                                || self.cooler_suspending.load(Ordering::SeqCst)
                                || self.is_ec_poisoned()
                                || !self.allows_runtime_mutation()
                                || self.is_tx_journal_blocked()
                            {
                                return None;
                            }
                            let next = !self.fan_boost_hotkey_active.load(Ordering::SeqCst);
                            let res = self.platform.set_fan_boost(next);
                            if res.is_ok() {
                                self.fan_boost_hotkey_active.store(next, Ordering::SeqCst);
                            }
                            Some((next, res))
                        },
                    ) else {
                        return;
                    };
                    match boost_res {
                        (next, Ok(())) => {
                            tracing::info!(
                                enabled = next,
                                "WMI hotkey toggle_custom_max toggled hardware Fan Boost"
                            );
                            if !next {
                                self.sync_fan_state_from_ec();
                            }
                            return;
                        }
                        (_, Err(ucc_hardware::PlatformError::Unsupported(_))) => {
                            // Fall through to legacy High Performance profile toggle on chassis
                            // without hardware Fan Boost support.
                        }
                        (next, Err(err)) => {
                            tracing::warn!(
                                enabled = next,
                                "WMI hotkey toggle_custom_max: set_fan_boost failed: {err}"
                            );
                            return;
                        }
                    }
                }
                let prev_id = self.lock_mutex(&self.mode_button_custom_max_prev).take();
                if let Some(prev) = prev_id {
                    let _ = self.set_temp_profile_internal("", false);
                    if !prev.is_empty()
                        && self.read_rw(&self.active_profile).id != prev
                        && !self.set_active_profile(&prev)
                    {
                        tracing::warn!(
                            "0x00B0 toggle_custom_max failed to restore previous profile '{prev}'"
                        );
                        *self.lock_mutex(&self.mode_button_custom_max_prev) = Some(prev);
                    }
                } else {
                    let current_id = self.read_rw(&self.active_profile).id.clone();
                    let target_profile = {
                        let settings = self.read_rw(&self.settings);
                        settings
                            .get_profile("__high_performance__")
                            .or_else(|| settings.get_profile("high_performance"))
                            .cloned()
                            .unwrap_or_else(default_high_performance_profile)
                    };
                    let ok = self.set_temp_profile_internal(&target_profile.id, false)
                        || serde_json::to_string(&target_profile)
                            .ok()
                            .is_some_and(|json| self.apply_profile(&json));
                    if ok {
                        *self.lock_mutex(&self.mode_button_custom_max_prev) = Some(current_id);
                    } else {
                        tracing::warn!(
                            "0x00B0 toggle_custom_max failed to apply high-performance profile"
                        );
                    }
                }
            }
            other => {
                tracing::warn!("Ignoring unknown 0x00B0 mode-button action '{other}'");
            }
        }
    }

    /// Records the current monotonic awake timestamp (ms) of a daemon-initiated EC `set_win_lock` write
    /// so `uccd-worker-wmi` can suppress EC echo events for 1200ms (`DAEMON_WIN_LOCK_SUPPRESS_MS`).
    pub(super) fn record_daemon_win_lock_write(&self) {
        let now_ms = (self.clock.awake_now() / 1_000_000).max(1);
        self.last_daemon_win_lock_ms.store(now_ms, Ordering::SeqCst);
    }

    /// Returns true if a daemon-initiated EC `set_win_lock` write occurred within `window_ms` ms
    /// on the monotonic awake clock (`W-R1 P2-13`, `W-R4 P2-14`).
    pub fn is_recent_daemon_win_lock(&self, window_ms: u64) -> bool {
        let last = self.last_daemon_win_lock_ms.load(Ordering::SeqCst);
        if last == 0 {
            return false;
        }
        let now_ms = (self.clock.awake_now() / 1_000_000).max(1);
        now_ms.saturating_sub(last) < window_ms
    }
    /// Executes a remapped WMI hotkey action off the 50ms WMI polling thread.
    pub fn handle_wmi_hotkey_action(
        &self,
        key_id: &str,
        action: &str,
        raw_evt: ucc_hardware::UwccWmiEvent,
        emitter: Option<&dyn ucc_hardware::UinputEmitter>,
    ) {
        use ucc_dbus::UccdBackend as _;
        use ucc_hardware::uwcc::wmi_events::{linux_key, wmi_code};

        let revert_fn_f2_win_lock = || {
            if key_id == "fn_f2"
                && !ucc_config::is_read_only_preview()
                && !self.write_aborted_by_shutdown()
                && !self.is_vendor_unsupported()
                && self.allows_runtime_mutation()
                && !self.is_tx_journal_blocked()
                && self.platform.is_available()
            {
                let _ = self.run_arbited_write(
                    ucc_daemon_core::HardwareDomain::Ec,
                    ucc_daemon_core::ArbiterPriority::P2Interactive,
                    || {
                        let Some(_op_guard) = self.enter_hardware_op() else {
                            return;
                        };
                        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                        if self.write_aborted_by_shutdown()
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || self.is_ec_poisoned()
                            || !self.allows_runtime_mutation()
                            || self.is_tx_journal_blocked()
                        {
                            return;
                        }
                        self.record_daemon_win_lock_write();
                        match self.platform.set_win_lock(false) {
                            Ok(()) => self.record_daemon_win_lock_write(),
                            Err(err) => {
                                if !matches!(err, ucc_hardware::PlatformError::Unsupported(_)) {
                                    tracing::warn!(
                                        "fn_f2 remap: failed reverting EC win_lock to false: {err}"
                                    );
                                }
                            }
                        }
                    },
                );
            }
        };

        if key_id == "fan_boost" {
            self.sync_fan_state_from_ec();
        }

        match action {
            "firmware" | "default" => {
                if key_id == "mode_button" {
                    return;
                }
                if let Some(em) = emitter {
                    let hotkey = if key_id == "fn_f2"
                        && matches!(
                            raw_evt.code,
                            wmi_code::WIN_LOCK_DISABLE | wmi_code::WIN_LOCK_ENABLE
                        ) {
                        ucc_hardware::UwccHotkeyEvent::WinLockToggle
                    } else {
                        ucc_hardware::translate_wmi_event(raw_evt)
                    };
                    if let Err(err) = em.emit_hotkey(hotkey) {
                        tracing::debug!(
                            "Failed emitting default WMI uinput event 0x{:04x}: {}",
                            raw_evt.code,
                            err
                        );
                    }
                }
            }
            "disabled" => {
                revert_fn_f2_win_lock();
            }
            "lock_screen" => {
                revert_fn_f2_win_lock();
                let emitted = match emitter {
                    Some(em) => match em.emit_key_click(linux_key::KEY_SCREENLOCK) {
                        Ok(()) => true,
                        Err(err) => {
                            tracing::warn!(
                                key_id,
                                "Failed emitting KEY_SCREENLOCK (152) for remapped WMI hotkey: {err}; falling back to logind LockSessions"
                            );
                            false
                        }
                    },
                    None => {
                        tracing::warn!(
                            key_id,
                            "Cannot emit KEY_SCREENLOCK: /dev/uinput unavailable; falling back to logind LockSessions"
                        );
                        false
                    }
                };
                if !emitted {
                    self.emit_signal(DbusSignalEvent::LockSessionsRequested);
                }
            }
            "cycle_profiles" | "toggle_custom_max" => {
                revert_fn_f2_win_lock();
                self.handle_mode_button_action(action, emitter);
            }
            "toggle_webcam" => {
                revert_fn_f2_win_lock();
                if key_id == "camera" {
                    let enabled = match raw_evt.code {
                        wmi_code::WEBCAM_OFF => false,
                        wmi_code::WEBCAM_TOGGLE => true,
                        _ => self.get_webcam_sw_status(),
                    };
                    if !ucc_config::is_read_only_preview()
                        && !self.write_aborted_by_shutdown()
                        && !self.is_vendor_unsupported()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                        && self.allows_runtime_mutation()
                        && !self.is_tx_journal_blocked()
                    {
                        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                        if self.write_aborted_by_shutdown()
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || !self.allows_runtime_mutation()
                            || self.is_tx_journal_blocked()
                        {
                            return;
                        }
                        // Hardware camera hotkey physically toggled the EC webcam state;
                        // advance `webcam_write_seq` so any concurrent Phase 3 profile tx
                        // observes the state change instead of skipping reconciliation.
                        self.webcam_write_seq.fetch_add(1, Ordering::SeqCst);
                        let (persisted, durability_unknown) = self
                            .persist_active_profile_and_settings_deferred(
                                |_| {},
                                |prof| {
                                    prof.webcam.use_status = true;
                                    prof.webcam.status = enabled;
                                },
                            );
                        if persisted {
                            let updated = {
                                let mut active = self.write_rw(&self.active_profile);
                                active.webcam.use_status = true;
                                active.webcam.status = enabled;
                                active.clone()
                            };
                            self.sync_latest_committed_profile(&updated);
                            {
                                let mut latest = self.lock_mutex(&self.latest_committed_profile);
                                if let Some(ref mut rec) = *latest {
                                    rec.hw_webcam = Some(enabled);
                                }
                            }
                            {
                                let mut baselines =
                                    self.lock_mutex(&self.in_flight_webcam_baselines);
                                *self.lock_mutex(&self.last_direct_webcam) = Some(enabled);
                                self.webcam_direct_commit_seq.fetch_add(1, Ordering::SeqCst);
                                for (_, base) in baselines.iter_mut() {
                                    *base = enabled;
                                }
                            }
                            let commit_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                            drop(_reconcile_guard);
                            if durability_unknown {
                                self.facade.mark_journal_durability_unknown();
                            }
                            if !durability_unknown
                                && !self.is_tx_journal_blocked()
                                && self.profile_commit_epoch.load(Ordering::SeqCst) == commit_epoch
                            {
                                self.emit_profile_changed(&updated);
                            }
                        } else {
                            drop(_reconcile_guard);
                            if durability_unknown {
                                self.facade.mark_journal_durability_unknown();
                            }
                        }
                    }
                } else {
                    let next = !self.get_webcam_sw_status();
                    if !self.set_webcam(next) {
                        tracing::warn!(key_id, next, "WMI hotkey toggle_webcam failed");
                    }
                }
            }
            "toggle_win_lock" => {
                if key_id != "fn_f2"
                    && !ucc_config::is_read_only_preview()
                    && !self.write_aborted_by_shutdown()
                    && !self.is_vendor_unsupported()
                    && self.allows_runtime_mutation()
                    && !self.is_tx_journal_blocked()
                    && self.platform.is_available()
                {
                    let _ = self.run_arbited_write(
                        ucc_daemon_core::HardwareDomain::Ec,
                        ucc_daemon_core::ArbiterPriority::P2Interactive,
                        || {
                            let Some(_op_guard) = self.try_enter_hardware_op() else {
                                return;
                            };
                            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                            if self.write_aborted_by_shutdown()
                                || self.cooler_suspending.load(Ordering::SeqCst)
                                || self.is_ec_poisoned()
                                || !self.allows_runtime_mutation()
                                || self.is_tx_journal_blocked()
                            {
                                return;
                            }
                            let cur = match self.platform.read_win_lock() {
                                Ok(v) => v,
                                Err(err) => {
                                    tracing::warn!(
                                        key_id,
                                        "WMI hotkey toggle_win_lock aborted: read_win_lock failed: {err}"
                                    );
                                    return;
                                }
                            };
                            if self.write_aborted_by_shutdown()
                                || self.cooler_suspending.load(Ordering::SeqCst)
                                || self.is_ec_poisoned()
                                || !self.allows_runtime_mutation()
                                || self.is_tx_journal_blocked()
                            {
                                return;
                            }
                            self.record_daemon_win_lock_write();
                            match self.platform.set_win_lock(!cur) {
                                Ok(()) => self.record_daemon_win_lock_write(),
                                Err(err) => {
                                    tracing::warn!(
                                        key_id,
                                        "WMI hotkey toggle_win_lock failed: {err}"
                                    );
                                }
                            }
                        },
                    );
                }
            }
            "emit_key_f13" | "emit_key_f14" | "emit_key_f15" | "emit_key_f16" | "emit_key_f17"
            | "emit_key_f18" | "emit_key_f19" | "emit_key_f20" => {
                revert_fn_f2_win_lock();
                let offset = action
                    .strip_prefix("emit_key_f")
                    .and_then(|s| s.parse::<u16>().ok())
                    .unwrap_or(14)
                    .saturating_sub(13);
                let keycode = linux_key::KEY_F13.saturating_add(offset);
                if let Some(em) = emitter {
                    if let Err(err) = em.emit_key_click(keycode) {
                        tracing::warn!(
                            key_id,
                            action,
                            keycode,
                            "Failed emitting remapped F-key via uinput: {err}"
                        );
                    }
                } else {
                    tracing::warn!(key_id, action, "Cannot emit F-key: /dev/uinput unavailable");
                }
            }
            other => {
                tracing::warn!(key_id, action = other, "Ignoring unknown WMI hotkey action");
            }
        }
    }

    /// Returns the most recently sampled real tachometer RPM for `fan_idx`, if supported.
    pub fn latest_fan_rpm(&self, fan_idx: usize) -> Option<u32> {
        self.read_rw(&self.latest_fan_rpms)
            .get(fan_idx)
            .copied()
            .flatten()
    }

    /// Reads real tachometer RPMs for all configured fans (entries are `None` when unsupported).
    pub(super) fn sample_fan_rpms(&self, num_fans: usize) -> Vec<Option<u32>> {
        let ec_blocked = || {
            self.write_aborted_by_shutdown()
                || self.is_ec_poisoned()
                || self.cooler_suspending.load(Ordering::SeqCst)
        };
        if ec_blocked() {
            return vec![None; num_fans];
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return vec![None; num_fans];
        };
        if ec_blocked() {
            return vec![None; num_fans];
        }
        let mut rpms = Vec::with_capacity(num_fans);
        for i in 0..num_fans {
            if ec_blocked() {
                return vec![None; num_fans];
            }
            rpms.push(self.platform.read_fan_rpm(i).ok());
        }
        rpms
    }

    pub(super) fn fan_map(ts_ms: i64, temp: i32, speed: i32) -> HashMap<String, OwnedValue> {
        let mut m = HashMap::new();
        m.insert("temp".to_string(), Self::nested_sample_value(ts_ms, temp));
        m.insert("speed".to_string(), Self::nested_sample_value(ts_ms, speed));
        m
    }

    pub(super) fn fan_map_with_rpm(
        ts_ms: i64,
        temp: i32,
        speed: i32,
        real_rpm: Option<u32>,
    ) -> HashMap<String, OwnedValue> {
        let mut m = Self::fan_map(ts_ms, temp, speed);
        if let Some(rpm) = real_rpm {
            let rpm_i32 = i32::try_from(rpm).unwrap_or(i32::MAX);
            m.insert(
                "realRpm".to_string(),
                Self::nested_sample_value(ts_ms, rpm_i32),
            );
        }
        m
    }

    /// Subscribes to asynchronous D-Bus signal events emitted by this backend.
    pub fn subscribe_signals(&self) -> broadcast::Receiver<DbusSignalEvent> {
        self.signal_tx.subscribe()
    }

    /// Marks the backend as shutting down so periodic/late RPC hardware writes abort cleanly.
    pub fn begin_shutdown(&self) {
        self.mark_nvml_skip_shutdown_on_drop();
        {
            let (lock, cvar) = &*self.activation_wait;
            let _guard = self.lock_mutex(lock);
            let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
            self.shutting_down.store(true, Ordering::SeqCst);
            cvar.notify_all();
        }
        {
            let (lock, cvar) = &*self.lightbar_wake;
            let mut seq = self.lock_mutex(lock);
            *seq = seq.wrapping_add(1);
            cvar.notify_all();
        }
        self.notify_telemetry_wake();
        self.notify_power_event();
    }
    /// Returns true when the backend targets the live host sysfs root (`/`).
    pub(crate) fn uses_real_sysfs_root(&self) -> bool {
        self.sys_root == Path::new("/")
    }

    /// Wakes `uccd-worker-tel` when `sensor_data_collection` changes or on shutdown (`M15.9`).
    pub fn notify_telemetry_wake(&self) {
        let (lock, cvar) = &*self.telemetry_wake;
        {
            let mut seq = self.lock_mutex(lock);
            *seq = seq.wrapping_add(1);
        }
        cvar.notify_all();
    }

    /// Invalidates the 5-second `/sys/class/power_supply` directory cache (`M15.9`).
    pub fn invalidate_power_supply_cache(&self) {
        let mut guard = self.lock_mutex(&self.power_supply_dir_cache);
        guard.0 = guard.0.wrapping_add(1);
        guard.1 = None;
    }

    /// Invalidates the power_supply directory cache and wakes `uccd-worker-pow` (`M15.9`).
    pub fn notify_power_event(&self) {
        self.invalidate_power_supply_cache();
        let (lock, cvar) = &*self.power_wake;
        {
            let mut seq = self.lock_mutex(lock);
            *seq = seq.wrapping_add(1);
        }
        cvar.notify_all();
    }

    /// Schedules an asynchronous disconnect power reconciliation on `uccd-disc-rec`
    /// even when periodic background workers (`spawn_workers == false`) are disabled.
    pub fn notify_disconnect_reconcile(&self) {
        self.disconnect_reconcile.0.store(true, Ordering::SeqCst);
        self.disconnect_reconcile.1.notify_one();
    }

    /// Returns the shared `(dirty_flag, notify)` pair watched by `uccd-disc-rec`.
    pub fn disconnect_reconcile_handle(&self) -> Arc<(AtomicBool, tokio::sync::Notify)> {
        Arc::clone(&self.disconnect_reconcile)
    }

    /// Updates the D-Bus `NameOwnerChanged` watcher state (`UCC-27`).
    pub fn set_dbus_watcher_state(&self, state: DbusWatcherState) {
        self.facade.set_dbus_watcher_state(state);
    }

    /// Returns `true` when D-Bus `SessionBound` leases may be admitted (`Healthy` or `Unattached`),
    /// and `false` (fail-closed) while the D-Bus watcher is `Degraded` (`UCC-27`).
    #[must_use]
    pub fn is_dbus_session_lease_admitted(&self) -> bool {
        self.facade.is_dbus_session_lease_admitted()
    }

    /// Returns `Some(epoch)` when D-Bus `SessionBound` leases may be admitted, or `None` while
    /// the D-Bus watcher is `Degraded` (`R7`).
    #[must_use]
    pub fn is_dbus_session_lease_admitted_with_epoch(&self) -> Option<u64> {
        self.facade.is_dbus_session_lease_admitted_with_epoch()
    }

    /// Returns deduplicated D-Bus unique names (`:1.x`) holding active `SessionBound` leases,
    /// active D-Bus `power_policy` requests, or in-flight `SessionBound` D-Bus calls (`UCC-27`, `R7`).
    #[must_use]
    pub fn active_dbus_session_owners(&self) -> Vec<String> {
        let mut owners: std::collections::BTreeSet<String> = self
            .facade
            .active_dbus_session_owners()
            .into_iter()
            .collect();
        {
            let policy = self.read_rw(&self.power_policy);
            for (owner, _) in policy.requests().keys() {
                if owner.starts_with(':') {
                    owners.insert(owner.clone());
                }
            }
        }
        {
            let disconnected = self.lock_mutex(&self.disconnected_senders);
            for (_, sender, _) in &disconnected.in_flight_session_calls {
                if sender.starts_with(':') {
                    owners.insert(sender.clone());
                }
            }
        }
        owners.into_iter().collect()
    }

    /// Fail-closed revokes all active D-Bus `SessionBound` leases and D-Bus `power_policy`
    /// requests (preserving Named Pipe, local, and non-`SessionBound` leases) and triggers
    /// `notify_disconnect_reconcile()` when any state was revoked (`UCC-27`).
    pub fn revoke_all_dbus_session_leases_fail_closed(&self) -> bool {
        let revoked_leases = self.facade.revoke_all_dbus_session_leases() > 0;
        let revoked_power = {
            let mut policy = self.write_rw(&self.power_policy);
            let dbus_owners: Vec<String> = policy
                .requests()
                .keys()
                .filter(|(owner, _)| owner.starts_with(':'))
                .map(|(owner, _)| owner.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            {
                let mut expiries = self.lock_mutex(&self.power_request_expiries);
                expiries.retain(|(req_owner, _), _| !req_owner.starts_with(':'));
                let next = expiries.values().copied().min().unwrap_or(u64::MAX);
                self.next_power_request_expiry_ns
                    .store(next, Ordering::Release);
            }
            for owner in &dbus_owners {
                policy.remove_owner(owner);
            }
            !dbus_owners.is_empty()
        };
        let changed = revoked_leases || revoked_power;
        if changed {
            self.notify_disconnect_reconcile();
        }
        changed
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub fn is_cooler_suspending(&self) -> bool {
        self.cooler_suspending.load(Ordering::SeqCst)
    }

    pub fn is_telemetry_poll_blocked(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::Nvml)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
    }

    /// Records whether startup hardware activation timed out (`TA-04`, `R6-P1`).
    pub fn mark_startup_degraded(&self, degraded: bool) {
        self.startup_degraded.store(degraded, Ordering::SeqCst);
        if degraded {
            let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
            let lifecycle = self.facade.state_store().load().observed.lifecycle;
            if !self.write_aborted_by_shutdown()
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && !self.thermal_watchdog_fenced.load(Ordering::SeqCst)
                && lifecycle == ucc_contracts::LifecycleState::Starting
            {
                let marked = if !self.facade.is_manual_thermal_override_blocked()
                    && self.current_resume_safety_check()
                        != ucc_daemon_core::lifecycle::ResumeSafetyCheck::SafetyPending
                {
                    self.facade.try_mark_running(true)
                } else {
                    false
                };
                if !marked
                    && !self.is_ec_poisoned()
                    && !self.write_aborted_by_shutdown()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.facade.state_store().load().observed.lifecycle
                        == ucc_contracts::LifecycleState::Starting
                {
                    if !self.is_vendor_unsupported() {
                        let _ = self
                            .facade
                            .engage_p0_fence_and_sync(ucc_contracts::OwnershipState::Fenced(0));
                    }
                    self.thermal_watchdog_fenced.store(true, Ordering::SeqCst);
                }
            }
        }
    }

    /// Atomically transitions a still-pending startup activation to degraded mode on timeout,
    /// returning `true` if degraded mode was entered or `false` if activation had already
    /// completed (`R2-UCCD-02`, `R6-P1`).
    pub fn mark_startup_degraded_if_pending(&self) -> bool {
        let (lock, cvar) = &*self.activation_wait;
        let mut pending = self.lock_mutex(lock);
        if !*pending && !self.hardware_activation_pending.load(Ordering::SeqCst) {
            return false;
        }
        self.startup_degraded.store(true, Ordering::SeqCst);
        {
            let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
            let lifecycle = self.facade.state_store().load().observed.lifecycle;
            if !self.write_aborted_by_shutdown()
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && !self.thermal_watchdog_fenced.load(Ordering::SeqCst)
                && lifecycle == ucc_contracts::LifecycleState::Starting
            {
                let marked = if !self.facade.is_manual_thermal_override_blocked()
                    && self.current_resume_safety_check()
                        != ucc_daemon_core::lifecycle::ResumeSafetyCheck::SafetyPending
                {
                    self.facade.try_mark_running(true)
                } else {
                    false
                };
                if !marked
                    && !self.is_ec_poisoned()
                    && !self.write_aborted_by_shutdown()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.facade.state_store().load().observed.lifecycle
                        == ucc_contracts::LifecycleState::Starting
                {
                    if !self.is_vendor_unsupported() {
                        let _ = self
                            .facade
                            .engage_p0_fence_and_sync(ucc_contracts::OwnershipState::Fenced(0));
                    }
                    self.thermal_watchdog_fenced.store(true, Ordering::SeqCst);
                }
            }
        }
        if !self.write_aborted_by_shutdown() && !self.cooler_suspending.load(Ordering::SeqCst) {
            self.hardware_activation_pending
                .store(false, Ordering::SeqCst);
            *pending = false;
            cvar.notify_all();
        } else if self.write_aborted_by_shutdown() {
            cvar.notify_all();
        }
        true
    }

    /// Returns the daemon's current startup readiness state (`starting`, `degraded`, or `ready`).
    pub fn startup_state_label(&self) -> &'static str {
        if self.startup_degraded.load(Ordering::SeqCst)
            || self.prime_degraded.load(Ordering::SeqCst)
        {
            "degraded"
        } else if self.hardware_activation_pending.load(Ordering::SeqCst) {
            "starting"
        } else {
            "ready"
        }
    }

    /// Marks that `DaemonRuntime::shutdown` timed out waiting for in-flight hardware work.
    pub fn mark_shutdown_wait_expired(&self) {
        self.shutdown_wait_expired.store(true, Ordering::SeqCst);
    }

    /// Returns true once shutdown has started or its wait deadline has expired (`DEEP-01`).
    pub(super) fn write_aborted_by_shutdown(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
            || self.shutdown_wait_expired.load(Ordering::SeqCst)
    }

    /// Returns `true` when runtime mutation is permitted for the current activation state (`R5`).
    #[must_use]
    pub(crate) fn allows_runtime_mutation(&self) -> bool {
        !self.thermal_watchdog_fenced.load(Ordering::SeqCst)
            && self
                .facade
                .allows_runtime_mutation(self.was_hardware_activated())
    }

    /// Returns `true` when resume reconciliation is permitted for the current activation state (`R5`).
    #[must_use]
    pub(crate) fn allows_runtime_resume_reconcile(&self) -> bool {
        self.facade
            .allows_runtime_resume_reconcile(self.was_hardware_activated())
    }

    /// Returns `true` when journal durability is blocked or deferred startup journal recovery
    /// has not yet completed.
    #[must_use]
    pub(crate) fn is_tx_journal_blocked(&self) -> bool {
        (!ucc_config::is_read_only_preview()
            && !self.startup_tx_journal_recovered.load(Ordering::Acquire))
            || self.facade.is_profile_journal_blocked()
    }

    /// Evaluates the centralized SSOT mutation gate for `policy` (`RC-1`, `R5`).
    pub fn check_mutation_gate(&self, policy: MutationGatePolicy) -> Result<(), &'static str> {
        match policy {
            MutationGatePolicy::PreLock => {
                if ucc_config::is_read_only_preview() {
                    return Err("Daemon is running in read-only preview mode");
                }
                if !self.allows_runtime_mutation() || self.cooler_suspending.load(Ordering::SeqCst)
                {
                    return Err("daemon lifecycle does not permit mutations");
                }
                if self.write_aborted_by_shutdown() {
                    return Err("Daemon shutting down");
                }
                Ok(())
            }
            MutationGatePolicy::PreLockWithJournal => {
                self.check_mutation_gate(MutationGatePolicy::PreLock)?;
                if self.is_tx_journal_blocked() {
                    return Err("daemon lifecycle or journal state does not permit mutations");
                }
                Ok(())
            }
            MutationGatePolicy::UnderHwLock => {
                if self.write_aborted_by_shutdown() {
                    return Err("Daemon shutting down");
                }
                if self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || !self.allows_runtime_mutation()
                    || self.is_tx_journal_blocked()
                {
                    return Err("daemon lifecycle or journal state does not permit mutations");
                }
                Ok(())
            }
        }
    }

    /// Records whether startup priming timed out (`DEEP-03`).
    pub fn mark_prime_degraded(&self, degraded: bool) {
        self.prime_degraded.store(degraded, Ordering::SeqCst);
    }

    /// Returns whether startup priming timed out (`DEEP-03`).
    pub fn is_prime_degraded(&self) -> bool {
        self.prime_degraded.load(Ordering::SeqCst)
    }

    /// Returns whether a telemetry poll is currently in flight (`DEEP-03`).
    pub fn is_telemetry_poll_in_flight(&self) -> bool {
        self.telemetry_poll_in_flight.load(Ordering::SeqCst)
    }

    pub(super) fn emit_signal(&self, event: DbusSignalEvent) {
        let _ = self.signal_tx.send(event);
    }

    pub(super) fn emit_profile_changed(&self, profile: &UccProfile) {
        self.emit_signal(DbusSignalEvent::ProfileChanged {
            profile_id: profile.id.clone(),
            keyboard_profile_id: profile
                .selected_keyboard_profile
                .clone()
                .unwrap_or_else(|| profile.keyboard.keyboard_profile_id.clone()),
            fan_profile_id: profile.fan.fan_profile.clone(),
        });
    }

    pub fn collect_resync_signal_events(&self) -> Vec<DbusSignalEvent> {
        let profile = self.read_rw(&self.active_profile).clone();
        let pending = self.mode_reapply_pending.load(Ordering::SeqCst);
        let phys_src = self.detect_physical_power_source();
        let power_state = self
            .current_decision_state_for(phys_src)
            .profile_state
            .as_str()
            .to_string();
        let wc_connected = self.water_cooler_connected.load(Ordering::SeqCst);
        let power_policy_json = self
            .read_rw(&self.power_policy)
            .evaluate_redacted(phys_src, wc_connected)
            .status
            .to_string();
        let power_device_json = self.power_devices.status().to_string();
        let lightbar_val = self.lock_mutex(&self.lightbar_ctrl).settings_json();
        let lightbar_json = lightbar_val.to_string();
        let wc_status = if self.water_cooler_enabled.load(Ordering::SeqCst) {
            "enabled"
        } else {
            "disabled"
        }
        .to_string();
        vec![
            DbusSignalEvent::ProfileChanged {
                profile_id: profile.id,
                keyboard_profile_id: profile
                    .selected_keyboard_profile
                    .unwrap_or(profile.keyboard.keyboard_profile_id),
                fan_profile_id: profile.fan.fan_profile,
            },
            DbusSignalEvent::ModeReapplyPendingChanged { pending },
            DbusSignalEvent::PowerStateChanged { state: power_state },
            DbusSignalEvent::PowerPolicyChanged {
                json: power_policy_json,
            },
            DbusSignalEvent::PowerDeviceStatusChanged {
                json: power_device_json,
            },
            DbusSignalEvent::LightbarSettingsChanged {
                json: lightbar_json,
            },
            DbusSignalEvent::WaterCoolerStatusChanged { status: wc_status },
        ]
    }

    pub fn was_hardware_activated(&self) -> bool {
        self.hardware_activated.load(Ordering::SeqCst)
    }

    pub fn activation_waiter_count(&self) -> usize {
        self.activation_waiters.load(Ordering::SeqCst)
    }

    pub fn set_activation_pending(&self, pending: bool) {
        self.hardware_activation_pending
            .store(pending, Ordering::SeqCst);
        let (lock, cvar) = &*self.activation_wait;
        *self.lock_mutex(lock) = pending;
        cvar.notify_all();
    }

    pub(super) fn enter_hardware_op(&self) -> Option<HardwareOpGuard> {
        if ucc_config::is_read_only_preview() {
            return None;
        }
        // When daemon startup activation is pending (including the window between acquiring the
        // D-Bus name and entering `activate_hardware()`), briefly wait (without holding
        // `in_flight_ops_wait`) for startup activation to finish or degrade rather than failing
        // incoming client mutations with a silent `false` (`TA-04`, `R2-UCCD-03`).
        if self.hardware_activation_pending.load(Ordering::SeqCst) {
            struct ActivationWaiterGuard<'a>(&'a AtomicUsize);
            impl Drop for ActivationWaiterGuard<'_> {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            self.activation_waiters.fetch_add(1, Ordering::SeqCst);
            let _waiter_guard = ActivationWaiterGuard(&self.activation_waiters);
            let (lock, cvar) = &*self.activation_wait;
            let deadline = self.clock.now() + std::time::Duration::from_secs(5);
            let mut pending = self.lock_mutex(lock);
            while *pending && !self.shutting_down.load(Ordering::SeqCst) {
                let remaining = deadline.saturating_duration_since(self.clock.now());
                if remaining.is_zero() {
                    break;
                }
                let (guard, wait_res) = cvar
                    .wait_timeout(pending, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                pending = guard;
                if wait_res.timed_out() {
                    break;
                }
            }
        }
        let mut count = self.lock_mutex(&self.in_flight_ops_wait.0);
        if self.shutting_down.load(Ordering::SeqCst)
            || self.hardware_activation_pending.load(Ordering::SeqCst)
        {
            return None;
        }
        *count += 1;
        Some(HardwareOpGuard {
            pair: Arc::clone(&self.in_flight_ops_wait),
            waiters: Arc::clone(&self.in_flight_ops_waiters),
        })
    }

    /// Non-blocking variant of [`Self::enter_hardware_op`] for time-bounded resume paths so
    /// early lightbar/keyboard restores never block up to 5s while holding `sleep_op_lock` and a
    /// `HidLighting` arbiter permit (`R8-P2-1`).
    pub(super) fn try_enter_hardware_op(&self) -> Option<HardwareOpGuard> {
        if ucc_config::is_read_only_preview() {
            return None;
        }
        let mut count = self.lock_mutex(&self.in_flight_ops_wait.0);
        if self.shutting_down.load(Ordering::SeqCst)
            || self.hardware_activation_pending.load(Ordering::SeqCst)
        {
            return None;
        }
        *count += 1;
        Some(HardwareOpGuard {
            pair: Arc::clone(&self.in_flight_ops_wait),
            waiters: Arc::clone(&self.in_flight_ops_waiters),
        })
    }

    pub(crate) fn enter_worker_hw_op(&self) -> Option<HardwareOpGuard> {
        let mut count = self.lock_mutex(&self.in_flight_ops_wait.0);
        if self.shutting_down.load(Ordering::SeqCst) {
            return None;
        }
        *count += 1;
        Some(HardwareOpGuard {
            pair: Arc::clone(&self.in_flight_ops_wait),
            waiters: Arc::clone(&self.in_flight_ops_waiters),
        })
    }

    /// Waits for in-flight hardware operations until `deadline`, returning `true` if all
    /// operations drained cleanly before the deadline.
    pub fn wait_in_flight_hw_ops_until(&self, deadline: Instant) -> bool {
        struct WaiterGuard<'a>(&'a AtomicUsize);
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let (lock, cvar) = &*self.in_flight_ops_wait;
        let mut count = self.lock_mutex(lock);
        if *count == 0 {
            return true;
        }
        self.in_flight_ops_waiters.fetch_add(1, Ordering::SeqCst);
        let _waiter_guard = WaiterGuard(&self.in_flight_ops_waiters);
        while *count > 0 {
            let now = self.clock.now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, timeout_res) = cvar
                .wait_timeout(count, remaining)
                .unwrap_or_else(|e| e.into_inner());
            count = guard;
            if timeout_res.timed_out() && *count > 0 {
                return false;
            }
        }
        true
    }

    pub(super) fn capture_initial_tdp_defaults(&self) {
        let ec_blocked = || {
            self.write_aborted_by_shutdown()
                || self.is_ec_poisoned()
                || self.cooler_suspending.load(Ordering::SeqCst)
        };
        if !self.platform.is_available() || self.capabilities.tdp_channels == 0 || ec_blocked() {
            return;
        }
        let mut slot = self.lock_mutex(&self.initial_tdp_defaults);
        if slot.is_none() {
            if ec_blocked() {
                return;
            }
            let mut defaults = Vec::with_capacity(self.capabilities.tdp_channels);
            for i in 0..self.capabilities.tdp_channels {
                if ec_blocked() {
                    return;
                }
                defaults.push(self.platform.read_tdp(i).ok());
            }
            if ec_blocked() {
                return;
            }
            *slot = Some(defaults);
        }
    }

    fn effective_sleep_state_store(&self) -> Option<SleepStateStore> {
        if self.sys_root == Path::new("/")
            || (cfg!(windows)
                && (self.sys_root.as_os_str().is_empty()
                    || self.sys_root == Path::new(r"\\?\UCC_NO_SYSFS_ROOT")))
        {
            return Some(SleepStateStore::default());
        }
        let test_path = self.sys_root.join("run/ucc/sleep-state.json");
        if std::fs::symlink_metadata(&test_path).is_ok() {
            #[cfg(unix)]
            let owner_uid = nix::unistd::geteuid().as_raw();
            #[cfg(not(unix))]
            let owner_uid = 0;
            return Some(SleepStateStore::new(test_path, owner_uid));
        }
        None
    }

    /// Applies an already-validated [`SleepStateStore`] snapshot into RAM without deleting it (`FULL-27-01`).
    pub fn load_sleep_state_from(&self, store: &SleepStateStore) -> bool {
        if let Ok(Some(state)) = store.load() {
            self.sleep_state_pending_clear.store(true, Ordering::SeqCst);
            if !state.was_active {
                return false;
            }
            let _ = self
                .write_rw(&self.power_policy)
                .set_manual_mode(&state.manual_mode);
            if self.water_cooler_available.load(Ordering::SeqCst) {
                self.water_cooler_enabled
                    .store(state.cooler_enabled, Ordering::SeqCst);
                self.water_cooler_user_disabled
                    .store(!state.cooler_enabled, Ordering::SeqCst);
            }
            self.lock_mutex(&self.lightbar_ctrl).skip_welcome();
            return true;
        }
        false
    }

    /// Loads volatile `/run/ucc/sleep-state.json` BEFORE `request_name` on production hosts (`ISSUE-04`, `FULL-27-01`).
    pub fn load_sleep_state_read_only(&self) -> bool {
        let Some(store) = self.effective_sleep_state_store() else {
            return false;
        };
        self.load_sleep_state_from(&store)
    }

    /// Deletes a previously loaded sleep snapshot once daemon hardware activation completes (`FULL-27-01`).
    pub fn clear_consumed_sleep_state(&self) {
        if ucc_config::is_read_only_preview() || self.is_shutting_down() {
            return;
        }
        if !self.sleep_state_pending_clear.swap(false, Ordering::SeqCst) {
            return;
        }
        if let Some(store) = self.effective_sleep_state_store() {
            if let Err(err) = store.clear() {
                tracing::warn!(error = %err, "failed to clear consumed sleep state");
                self.sleep_state_pending_clear.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Primes telemetry, CPU topology cache, and fan snapshots strictly read-only (`M8-PROD-02`).
    pub fn prime_read_only(&self) {
        if self.write_aborted_by_shutdown() || self.cooler_suspending.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.read_cpu_topology_cached_json();
        if self.write_aborted_by_shutdown() || self.cooler_suspending.load(Ordering::SeqCst) {
            return;
        }
        if self.sensor_data_collection.load(Ordering::SeqCst)
            && self.read_rw(&self.latest_telemetry).is_none()
        {
            let _ = self.poll_telemetry_once();
        }

        if self.read_rw(&self.latest_fans).is_none()
            && !self.is_ec_poisoned()
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && !self.write_aborted_by_shutdown()
        {
            let num_fans = self.capabilities.device.number_of_fans;
            let mut temps = Vec::with_capacity(num_fans);
            let mut speeds = Vec::with_capacity(num_fans);
            let mut rpms = Vec::with_capacity(num_fans);
            let ec_blocked = || {
                self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
            };
            for i in 0..num_fans {
                if ec_blocked() {
                    return;
                }
                temps.push(self.platform.read_fan_temp(i).ok());
                if ec_blocked() {
                    return;
                }
                speeds.push(self.platform.read_fan_speed_percent(i).ok());
                if ec_blocked() {
                    return;
                }
                rpms.push(self.platform.read_fan_rpm(i).ok());
            }
            if ec_blocked() {
                return;
            }
            *self.write_rw(&self.latest_fan_rpms) = rpms;
            *self.write_rw(&self.latest_fans) = Some(Arc::new(FanTickSnapshot {
                timestamp_ms: unix_ms(),
                temps_c: temps,
                calculated_speeds: speeds.clone(),
                speeds_percent: speeds,
                fallback_auto: !self.fan_control_enabled.load(Ordering::SeqCst),
            }));
        }
        if !self.write_aborted_by_shutdown()
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && !self.is_ec_poisoned()
        {
            self.primed_read_only.store(true, Ordering::SeqCst);
        }
    }

    /// Applies saved lighting, initial profile, charging settings, wakeup policy, and fan control
    /// AFTER exclusive D-Bus name ownership. Runs strictly passive when `DeviceVendor::Unsupported`.
    pub fn activate_hardware(&self) {
        let total_started = self.clock.now();
        let start_sleep_epoch = self.sleep_epoch.load(Ordering::SeqCst);
        let should_abort = || {
            self.shutting_down.load(Ordering::SeqCst)
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.sleep_epoch.load(Ordering::SeqCst) != start_sleep_epoch
        };
        if ucc_config::is_read_only_preview() || self.is_vendor_unsupported() {
            if should_abort() {
                return;
            }
            if !ucc_config::is_read_only_preview() {
                self.ensure_startup_tx_journal_recovered();
            }
            self.hardware_activated.store(true, Ordering::SeqCst);
            if !should_abort() && !self.is_prime_degraded() && !self.is_telemetry_poll_in_flight() {
                self.prime_read_only();
            }
            if !should_abort() {
                let _ = self
                    .facade
                    .arbiter()
                    .wait_quiescent_until(std::time::Duration::from_millis(250), should_abort);
                let (lock, cvar) = &*self.activation_wait;
                let mut pending = self.lock_mutex(lock);
                if !should_abort() {
                    let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
                    let lifecycle = self.facade.state_store().load().observed.lifecycle;
                    if !should_abort()
                        && !self.thermal_watchdog_fenced.load(Ordering::SeqCst)
                        && lifecycle == ucc_contracts::LifecycleState::Starting
                    {
                        let marked = self.facade.try_mark_running(
                            self.is_vendor_unsupported()
                                || self.startup_degraded.load(Ordering::SeqCst),
                        );
                        if !marked
                            && !self.is_ec_poisoned()
                            && !should_abort()
                            && self.facade.state_store().load().observed.lifecycle
                                == ucc_contracts::LifecycleState::Starting
                        {
                            if !self.is_vendor_unsupported() {
                                let _ = self.facade.engage_p0_fence_and_sync(
                                    ucc_contracts::OwnershipState::Fenced(0),
                                );
                            }
                            self.thermal_watchdog_fenced.store(true, Ordering::SeqCst);
                        }
                    }
                }
                if !should_abort() {
                    self.hardware_activation_pending
                        .store(false, Ordering::SeqCst);
                    *pending = false;
                    cvar.notify_all();
                } else if self.write_aborted_by_shutdown() {
                    cvar.notify_all();
                }
            }
            return;
        }
        if should_abort() {
            return;
        }
        let Some(_worker_guard) = self.enter_worker_hw_op() else {
            return;
        };
        if should_abort() {
            return;
        }
        self.ensure_startup_tx_journal_recovered();
        self.activate_ec_handshake_best_effort(); // Before `hardware_activated` so `ExecuteFree` admits it while `Free`.
        if should_abort() {
            return;
        }
        self.hardware_activated.store(true, Ordering::SeqCst);
        self.capture_initial_cpu_defaults();
        self.capture_initial_tdp_defaults();

        let prime_started = self.clock.now();
        if !self.is_prime_degraded()
            && !self.is_telemetry_poll_in_flight()
            && !self.primed_read_only.load(Ordering::SeqCst)
        {
            self.prime_read_only();
        }
        let prime_ms = self.clock.elapsed_since(prime_started).as_millis();
        if should_abort() {
            return;
        }

        self.restore_fn_lock_from_settings_inner(true, false, None);
        self.restore_usb_sleep_charging_from_settings_inner(true, false);
        if should_abort() {
            return;
        }

        let kbd_started = self.clock.now();
        {
            let (kb_states, kb_hw_effect) = {
                let s = self.read_rw(&self.settings);
                let fx = s
                    .extra
                    .get("keyboardHwEffect")
                    .and_then(|v| ucc_lighting::HwEffectSpec::from_json(v).ok());
                (s.keyboard_backlight_states.clone(), fx)
            };
            let (blank_kbd_on_lid_close, _) = self.effective_lid_lighting_policy();
            let mut kb = self.lock_mutex(&self.keyboard_ctrl);
            let _ = kb.init();
            if !self
                .client_mutated_keyboard_backlight
                .load(Ordering::SeqCst)
                && self.kb_direct_commit_seq.load(Ordering::SeqCst) == 0
                && kb.is_available()
                && !should_abort()
                && !self.is_ec_poisoned()
                && !self.is_hid_lighting_poisoned()
                && !self.is_tx_journal_blocked()
            {
                if let Some(ref spec) = kb_hw_effect {
                    let mut effective_spec = *spec;
                    if self.is_lid_closed() && blank_kbd_on_lid_close {
                        effective_spec.brightness = 0;
                    }
                    let _ = kb.apply_effect(&effective_spec);
                } else if let Some(ref states) = kb_states {
                    if !states.is_empty() {
                        let _ = kb.apply_states(states);
                    }
                }
            }
            if !should_abort() && kb.current_states().is_empty() {
                kb.hydrate_from_hardware();
            }
        }
        let kbd_ms = self.clock.elapsed_since(kbd_started).as_millis();
        if should_abort() {
            return;
        }

        let lightbar_started = self.clock.now();
        if !self.client_mutated_lightbar.load(Ordering::SeqCst)
            && self.lightbar_commit_seq.load(Ordering::SeqCst) == 0
        {
            let lb_val = self.read_rw(&self.settings).lightbar.clone();
            if let Some(ref lb_cfg) = lb_val {
                let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                if should_abort() {
                    self.lightbar_animating.store(false, Ordering::SeqCst);
                    return;
                }
                if self.client_mutated_lightbar.load(Ordering::SeqCst)
                    || self.lightbar_commit_seq.load(Ordering::SeqCst) > 0
                {
                    // Client already mutated lightbar after activation_pending cleared.
                } else if self.is_ec_poisoned()
                    || self.is_hid_lighting_poisoned()
                    || self.is_tx_journal_blocked()
                {
                    self.lightbar_animating.store(false, Ordering::SeqCst);
                } else {
                    let _ = lb.configure(lb_cfg);
                    self.set_lightbar_animating(lb.is_animating());
                }
            }
        }
        let lightbar_ms = self.clock.elapsed_since(lightbar_started).as_millis();
        if should_abort() {
            return;
        }

        let wakeup_started = self.clock.now();
        if !self.is_tx_journal_blocked()
            && !self.client_mutated_power_devices.load(Ordering::SeqCst)
        {
            let pd_val = self.read_rw(&self.settings).power_devices.clone();
            if let Some(ref pd) = pd_val {
                if !self.client_mutated_power_devices.load(Ordering::SeqCst) {
                    self.apply_wakeup_policy_from_settings(pd);
                }
            }
        }
        let wakeup_ms = self.clock.elapsed_since(wakeup_started).as_millis();
        if should_abort() {
            return;
        }

        let reconcile_started = self.clock.now();
        let applied_profile = self.reconcile_power_state_checked(true, false);
        let reconcile_ms = self.clock.elapsed_since(reconcile_started).as_millis();
        if should_abort() {
            return;
        }

        // Only run fallback charging + fan tick when the startup profile transaction itself did
        // not already apply them (`TA-22`).
        if !applied_profile && !should_abort() {
            let active_now = self.read_rw(&self.active_profile).clone();
            self.apply_charging_settings_for_profile(&active_now);
            if should_abort() {
                return;
            }
            self.tick_fans_once_in_place();
        }
        if !should_abort() {
            self.refresh_nvml_power_telemetry_if_cleared();
            if should_abort() {
                return;
            }
            self.sync_mode_button_ec_enable(true);
            if should_abort() {
                return;
            }
            let (lock, cvar) = &*self.activation_wait;
            let mut pending = self.lock_mutex(lock);
            if !should_abort() {
                let start_degraded =
                    self.startup_degraded.load(Ordering::SeqCst) || !applied_profile;
                if start_degraded {
                    self.mark_startup_degraded(true);
                } else {
                    let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
                    let lifecycle = self.facade.state_store().load().observed.lifecycle;
                    if !should_abort()
                        && !self.thermal_watchdog_fenced.load(Ordering::SeqCst)
                        && lifecycle == ucc_contracts::LifecycleState::Starting
                    {
                        let marked = if !self.facade.is_manual_thermal_override_blocked()
                            && self.current_resume_safety_check()
                                != ucc_daemon_core::lifecycle::ResumeSafetyCheck::SafetyPending
                        {
                            self.facade.try_mark_running(false)
                        } else {
                            false
                        };
                        if !marked
                            && !self.is_ec_poisoned()
                            && !self.is_vendor_unsupported()
                            && !should_abort()
                            && self.facade.state_store().load().observed.lifecycle
                                == ucc_contracts::LifecycleState::Starting
                        {
                            let _ = self
                                .facade
                                .engage_p0_fence_and_sync(ucc_contracts::OwnershipState::Fenced(0));
                            self.thermal_watchdog_fenced.store(true, Ordering::SeqCst);
                        }
                    }
                }
                if !should_abort() {
                    self.hardware_activation_pending
                        .store(false, Ordering::SeqCst);
                    *pending = false;
                    cvar.notify_all();
                } else if self.write_aborted_by_shutdown() {
                    cvar.notify_all();
                }
            } else if self.write_aborted_by_shutdown() {
                cvar.notify_all();
            }
        }
        if !should_abort() && applied_profile && !self.is_vendor_unsupported() {
            self.reconcile_temp_fan_curves_leases();
            if !should_abort()
                && !self.facade.needs_temp_fan_curves_reconcile()
                && self.facade.mark_reconciled().is_ok()
            {
                self.mark_startup_degraded(false);
            }
        }
        tracing::info!(
            prime_ms,
            kbd_ms,
            lightbar_ms,
            wakeup_ms,
            reconcile_ms,
            applied_profile,
            total_ms = self.clock.elapsed_since(total_started).as_millis(),
            "Hardware activation completed"
        );
    }

    pub fn activate_hardware_and_prime(&self) {
        self.prime_read_only();
        self.activate_hardware();
    }

    pub(super) fn base_profile_id_for_decision(
        &self,
        dec: &ucc_core::PolicyStateDecision,
    ) -> String {
        let state_key = dec.profile_state.as_str();
        let phys_fallback = dec.effective.as_str();
        let settings = self.read_rw(&self.settings);
        if let Some(prof) =
            settings.get_active_profile_for_mode_with_fallback(state_key, Some(phys_fallback))
        {
            return prof.id.clone();
        }
        if self.read_rw(&self.temp_profile_name).is_none() {
            return self.read_rw(&self.active_profile).id.clone();
        }
        ucc_config::PROFILE_ID_OFFICE.to_string()
    }

    pub(super) fn base_profile_id_for_current_power_state(&self) -> String {
        // Read decision state directly (without calling `get_power_state`, which can trigger
        // re-entrant `reconcile_power_state(false)`) and honor WC/Type-C fallbacks (`#55`).
        let dec = self.current_decision_state_for(self.detect_physical_power_source());
        self.base_profile_id_for_decision(&dec)
    }

    /// Expires any `RegisterPowerRequest` entries whose monotonic awake `ttl_ms` has elapsed
    /// atomically under `power_policy` -> `power_request_expiries` lock order (`W2-R2 P2-6`, `W3-R1 P2-1`).
    pub(super) fn expire_due_power_requests(&self) -> bool {
        let next_exp = self.next_power_request_expiry_ns.load(Ordering::Acquire);
        if next_exp == u64::MAX {
            return false;
        }
        let now_ns = self.clock.awake_now();
        if now_ns < next_exp {
            return false;
        }
        let mut policy = self.write_rw(&self.power_policy);
        let mut map = self.lock_mutex(&self.power_request_expiries);
        let mut removed_any = false;
        let mut next_min = u64::MAX;
        map.retain(|(owner, app_id), &mut deadline_ns| {
            if now_ns >= deadline_ns {
                if policy.unregister_request(owner, app_id) {
                    removed_any = true;
                }
                false
            } else {
                next_min = next_min.min(deadline_ns);
                true
            }
        });
        self.next_power_request_expiry_ns
            .store(next_min, Ordering::Release);
        removed_any
    }

    /// Expires due temporary-profile leases and restores the next eligible lease or the base
    /// profile through the shared transaction path (`#55`).
    ///
    /// Uses two-phase reconciliation: hardware rollback runs BEFORE committing `StateStore` and
    /// emitting `SystemEvent::ProfileApplied`. If hardware rollback fails, the temp profile
    /// stays active, no false `ProfileApplied` is emitted, `mode_reapply_pending` is raised, and
    /// subsequent ticks retry automatically once the hardware fault clears.
    pub fn reconcile_expired_temp_profile_leases(&self) {
        if self.expire_due_power_requests() && self.allows_runtime_mutation() {
            self.reconcile_power_state(false);
        }
        let (has_legacy_temp, lease_expired_cleanup) =
            match self.read_rw(&self.temp_profile_name).as_ref() {
                Some((_, true)) => (false, true),
                Some((_, false)) => (true, false),
                None => (false, false),
            };
        let active_lease_target = self.facade.active_temp_profile_lease_target();
        if has_legacy_temp && active_lease_target.is_none() {
            self.reconcile_temp_fan_curves_leases();
            return;
        }
        let active_lease_hw_mismatch = if let Some(ref lease_target) = active_lease_target {
            let resolved_lease_id = self.resolve_temp_profile_alias(lease_target);
            let active_matches = self.read_rw(&self.active_profile).id == resolved_lease_id;
            let temp_matches = matches!(
                self.read_rw(&self.temp_profile_name).as_ref(),
                Some((id, true)) if id == &resolved_lease_id
            );
            !active_matches || !temp_matches
        } else {
            false
        };
        if let Some((target_id, base_id)) = self
            .facade
            .pending_expired_temp_profile_target_lazy_with_mismatch(
                lease_expired_cleanup,
                active_lease_hw_mismatch,
                || self.base_profile_id_for_current_power_state(),
            )
        {
            let _ = self.apply_reconciled_lease_profile(&target_id, &base_id, false);
        }
        self.reconcile_temp_fan_curves_leases();
    }

    /// Revokes power-state-bound leases (`revoke_on_power_state_change == true`) and restores the
    /// next eligible lease or base profile (`#55`).
    pub fn reconcile_temp_profile_leases_on_power_change(&self) {
        if self.detect_physical_power_source() == ProfileState::Bat {
            self.reset_dgpu_tuning_lifecycle("battery", false);
        }
        let base_id = self.base_profile_id_for_current_power_state();
        if let Some(target_id) = self
            .facade
            .pending_power_change_temp_profile_target(&base_id)
        {
            let _ = self.apply_reconciled_lease_profile(&target_id, &base_id, false);
        }
        self.reconcile_temp_fan_curves_leases();
    }

    /// Returns `true` when any `TempFanCurves` lease is currently active.
    pub(super) fn has_active_temp_fan_curves_lease(&self) -> bool {
        let now_ns = self.facade.clock().awake_now().as_nanos();
        let now_boot = self.facade.clock().boot_now();
        self.facade
            .lease_manager()
            .effective_lease_dual(
                &ucc_contracts::LeaseResource::TempFanCurves,
                now_ns,
                now_boot,
            )
            .is_some()
    }

    /// Creates the parent directory of `tx_journal` atomically with mode `0o700` on Unix (`R3-P3-01`).
    /// Runs deferred startup `TxJournal` parent verification, replay, `next_journal_tx_id`
    /// seeding, fail-closed latching, and half-capacity compaction exactly once after exclusive
    /// ownership is established (invoked from `activate_hardware()` and early-resume fallback).
    pub(super) fn ensure_startup_tx_journal_recovered(&self) {
        if ucc_config::is_read_only_preview()
            || self.startup_tx_journal_recovered.load(Ordering::Acquire)
        {
            return;
        }
        let mut mark_journal_blocked = false;
        {
            let mut io_guard = self.lock_mutex(&self.tx_journal_io_lock);
            if self.startup_tx_journal_recovered.load(Ordering::Acquire) {
                return;
            }
            if io_guard.0 == 0 {
                let parent_ok = if !io_guard.1 {
                    match self.ensure_tx_journal_parent_dir() {
                        Ok(()) => {
                            io_guard.1 = true;
                            true
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                "Startup TxJournal parent directory verification failed; latching fail-closed"
                            );
                            mark_journal_blocked = true;
                            false
                        }
                    }
                } else {
                    true
                };
                if parent_ok {
                    match self.tx_journal.replay_and_recover() {
                        Ok(r) => {
                            match r.max_tx_id.checked_add(1) {
                                Some(next) => {
                                    self.next_journal_tx_id
                                        .fetch_max(next.max(1), Ordering::SeqCst);
                                }
                                None => {
                                    tracing::warn!(
                                        "TxJournal tx_id space exhausted on activation; latching fail-closed"
                                    );
                                    mark_journal_blocked = true;
                                }
                            }
                            if !r.unresolved_tx_ids.is_empty() {
                                tracing::warn!(
                                    unresolved_tx_ids = ?r.unresolved_tx_ids,
                                    current_boot_tx_ids = ?r.unresolved_current_boot_tx_ids,
                                    prior_boot_tx_ids = ?r.unresolved_prior_boot_tx_ids,
                                    "TxJournal replay on activation found unresolved transactions; latching fail-closed"
                                );
                                mark_journal_blocked = true;
                            } else if !mark_journal_blocked
                                && std::fs::symlink_metadata(self.tx_journal.path())
                                    .map(|m| {
                                        m.is_file()
                                            && m.len()
                                                >= (ucc_daemon_core::MAX_JOURNAL_BYTES / 2) as u64
                                    })
                                    .unwrap_or(false)
                            {
                                if let Err(err) = self.tx_journal.compact(&[]) {
                                    tracing::warn!(
                                        %err,
                                        "TxJournal compact failed at half-capacity threshold"
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                "TxJournal replay_and_recover failed on activation; latching fail-closed"
                            );
                            mark_journal_blocked = true;
                        }
                    }
                }
                if mark_journal_blocked {
                    self.facade.latch_journal_recovery_blocked();
                }
                self.startup_tx_journal_recovered
                    .store(true, Ordering::Release);
            }
        }
        if mark_journal_blocked {
            self.facade.mark_journal_durability_unknown();
        }
    }

    pub(super) fn ensure_tx_journal_parent_dir(&self) -> std::io::Result<()> {
        let Some(parent) = self.tx_journal.path().parent() else {
            return Ok(());
        };
        if parent.as_os_str().is_empty() {
            return Ok(());
        }
        #[cfg(windows)]
        {
            crate::sleep_state::create_windows_dir_all_no_reparse(parent)
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "transaction journal directory verification unsupported on this target",
            ))
        }
        #[cfg(unix)]
        {
            use nix::errno::Errno;
            use nix::fcntl::{openat, OFlag};
            use nix::libc;
            use nix::sys::stat::{fchmod, fstat, mkdirat, Mode};
            use nix::unistd::geteuid;
            use std::os::unix::fs::OpenOptionsExt;
            use std::path::Component;

            let (anchor, rel_path) = match parent.strip_prefix(&self.sys_root) {
                Ok(rel) => (self.sys_root.clone(), rel),
                Err(_) if parent.is_absolute() => (PathBuf::from("/"), parent),
                Err(_) => (PathBuf::from("."), parent),
            };
            let components: Vec<Component<'_>> = rel_path.components().collect();
            if components.iter().any(|c| matches!(c, Component::ParentDir)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "Refusing to traverse parent-directory component in {}",
                        parent.display()
                    ),
                ));
            }
            let owner_uid = geteuid().as_raw();
            #[allow(clippy::disallowed_methods)] // O_DIRECTORY|O_CLOEXEC dirfd traversal anchor
            let anchor_file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(&anchor)?;
            let mut cur_fd: std::os::fd::OwnedFd = anchor_file.into();
            let last_normal_idx = components
                .iter()
                .rposition(|c| matches!(c, Component::Normal(_)));
            let open_flags =
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;

            for (idx, comp) in components.into_iter().enumerate() {
                let Component::Normal(name) = comp else {
                    continue;
                };
                let is_leaf = Some(idx) == last_normal_idx;
                let next_fd = match openat(&cur_fd, name, open_flags, Mode::empty()) {
                    Ok(fd) => fd,
                    Err(Errno::ENOENT) => {
                        let mode = Mode::from_bits_truncate(if is_leaf { 0o700 } else { 0o755 });
                        match mkdirat(&cur_fd, name, mode) {
                            Ok(()) | Err(Errno::EEXIST) => {}
                            Err(err) => return Err(std::io::Error::from(err)),
                        }
                        openat(&cur_fd, name, open_flags, Mode::empty()).map_err(|err| {
                            if matches!(err, Errno::ELOOP | Errno::ENOTDIR) {
                                std::io::Error::new(
                                    std::io::ErrorKind::InvalidInput,
                                    format!(
                                        "Transaction journal parent component {} is a symlink or non-directory",
                                        Path::new(name).display()
                                    ),
                                )
                            } else {
                                std::io::Error::from(err)
                            }
                        })?
                    }
                    Err(Errno::ELOOP | Errno::ENOTDIR) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!(
                                "Transaction journal parent component {} is a symlink or non-directory",
                                Path::new(name).display()
                            ),
                        ));
                    }
                    Err(err) => return Err(std::io::Error::from(err)),
                };
                let st = fstat(&next_fd).map_err(std::io::Error::from)?;
                if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                    || st.st_uid != owner_uid
                    || (st.st_mode & 0o022) != 0
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "Unsafe transaction journal parent directory component {}",
                            Path::new(name).display()
                        ),
                    ));
                }
                cur_fd = next_fd;
            }

            let mut st = fstat(&cur_fd).map_err(std::io::Error::from)?;
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                || st.st_uid != owner_uid
                || (st.st_mode & 0o022) != 0
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "Unsafe transaction journal parent directory {}",
                        parent.display()
                    ),
                ));
            }
            if (st.st_mode & 0o077) != 0 {
                fchmod(&cur_fd, Mode::from_bits_truncate(0o700)).map_err(std::io::Error::from)?;
                st = fstat(&cur_fd).map_err(std::io::Error::from)?;
                if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                    || st.st_uid != owner_uid
                    || (st.st_mode & 0o077) != 0
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "Unsafe transaction journal parent directory {}",
                            parent.display()
                        ),
                    ));
                }
            }
            Ok(())
        }
    }

    /// Reconciles `TempFanCurves` leases (applying the next winning lease or reverting hardware
    /// fan curves when leases expire or are revoked on disconnect/power-state change).
    pub fn reconcile_temp_fan_curves_leases(&self) {
        let start_sleep_epoch = self.sleep_epoch.load(Ordering::SeqCst);
        if ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return;
        }
        let needs_fan = self.facade.needs_temp_fan_curves_reconcile();
        let probe_degraded_rev = if !needs_fan {
            let snap = self.facade.state_store().load();
            if snap.transition_status != ucc_daemon_core::TransitionStatus::PartialDegraded {
                return;
            }
            if snap.published_revision > 0
                && self
                    .last_fan_lease_degraded_probe_rev
                    .load(Ordering::SeqCst)
                    == snap.published_revision
            {
                return;
            }
            Some(snap.published_revision)
        } else {
            None
        };
        use crate::facade::{M16HardwareDispatchReq, M16HardwareEnvelope, ScopedM16DispatchGuard};
        std::thread::scope(|scope| {
            let (req_tx, req_rx) = std::sync::mpsc::sync_channel::<M16HardwareEnvelope>(1);
            let facade = &self.facade;
            let handle = match std::thread::Builder::new()
                .name("uccd-fan-lease-rec".to_string())
                .spawn_scoped(scope, move || {
                    let deadline_ns = facade
                        .clock()
                        .awake_now()
                        .as_nanos()
                        .saturating_add(10_000_000_000);
                    let _guard = ScopedM16DispatchGuard::enter_with_deadline(
                        req_tx,
                        Some(deadline_ns),
                        facade.clock().clone(),
                    );
                    facade.reconcile_temp_fan_curves_only()
                }) {
                Ok(h) => h,
                Err(err) => {
                    tracing::error!(error = %err, "failed spawning fan lease reconciler worker");
                    return;
                }
            };
            while let Ok(envelope) = req_rx.recv() {
                let res = match envelope.req {
                    M16HardwareDispatchReq::DomainCommand(cmd) => match cmd.as_ref() {
                        ucc_contracts::CoreCommand::ApplyFanProfiles { fan_profiles_json } => {
                            let applied = self
                                .run_arbited_write(
                                    ucc_daemon_core::HardwareDomain::Ec,
                                    ucc_daemon_core::ArbiterPriority::P2Interactive,
                                    || {
                                        let _fan_io = self.lock_mutex(&self.fan_curves_io_lock);
                                        self.apply_fan_profiles_impl(fan_profiles_json)
                                    },
                                )
                                .unwrap_or(false);
                            if applied {
                                Ok(serde_json::json!({ "ok": true }))
                            } else {
                                Err(ucc_contracts::ActionError::retryable(
                                    ucc_contracts::ActionErrorCode::HardwareUnavailable,
                                    "apply_fan_profiles hardware write failed",
                                ))
                            }
                        }
                        ucc_contracts::CoreCommand::RevertFanProfiles => {
                            let reverted = self
                                .run_arbited_write(
                                    ucc_daemon_core::HardwareDomain::Ec,
                                    ucc_daemon_core::ArbiterPriority::P2Interactive,
                                    || {
                                        let _fan_io = self.lock_mutex(&self.fan_curves_io_lock);
                                        self.revert_fan_profiles_impl()
                                    },
                                )
                                .unwrap_or(false);
                            if reverted && self.water_cooler_enabled.load(Ordering::SeqCst) {
                                self.replay_active_cooler_profile();
                            }
                            if reverted {
                                Ok(serde_json::json!({ "ok": true }))
                            } else {
                                Err(ucc_contracts::ActionError::retryable(
                                    ucc_contracts::ActionErrorCode::HardwareUnavailable,
                                    "revert_fan_profiles hardware write failed",
                                ))
                            }
                        }
                        _ => Err(ucc_contracts::ActionError::non_retryable(
                            ucc_contracts::ActionErrorCode::CapabilityUnavailable,
                            "unsupported domain command in fan lease reconciler",
                        )),
                    },
                    _ => Err(ucc_contracts::ActionError::non_retryable(
                        ucc_contracts::ActionErrorCode::CapabilityUnavailable,
                        "unsupported hardware request in fan lease reconciler",
                    )),
                };
                let _ = envelope.reply.send(res);
            }
            let join_ok = match handle.join() {
                Ok(Ok(())) => true,
                Ok(Err(err)) => {
                    tracing::warn!(error = ?err, "fan lease reconciliation failed");
                    false
                }
                Err(payload) => {
                    let msg = ucc_dbus::panic_payload_str(payload.as_ref());
                    tracing::error!(panic = %msg, "fan lease reconciler worker panicked");
                    false
                }
            };
            if join_ok {
                if needs_fan
                    && !self.is_vendor_unsupported()
                    && !self.write_aborted_by_shutdown()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.sleep_epoch.load(Ordering::SeqCst) == start_sleep_epoch
                    && !self.facade.needs_temp_fan_curves_reconcile()
                    && !self.mode_reapply_pending.load(Ordering::SeqCst)
                    && self.lock_mutex(&self.last_applied_profile_state).is_some()
                    && (self.startup_degraded.load(Ordering::SeqCst)
                        || self.facade.is_started_degraded())
                    && {
                        let snap = self.facade.state_store().load();
                        snap.transition_status != ucc_daemon_core::TransitionStatus::Unknown
                            && snap.unknown_outcome_epoch == 0
                    }
                    && self.facade.mark_reconciled().is_ok()
                {
                    self.mark_startup_degraded(false);
                }
                if let Some(rev) = probe_degraded_rev {
                    let after = self.facade.state_store().load();
                    if after.published_revision == rev
                        && after.transition_status
                            == ucc_daemon_core::TransitionStatus::PartialDegraded
                    {
                        self.last_fan_lease_degraded_probe_rev
                            .store(rev, Ordering::SeqCst);
                    }
                }
            }
        });
    }

    pub(super) fn apply_reconciled_lease_profile(
        &self,
        target_id: &str,
        base_id: &str,
        allow_during_resume: bool,
    ) -> bool {
        let lifecycle_ok = if allow_during_resume {
            self.allows_runtime_resume_reconcile()
        } else {
            self.allows_runtime_mutation()
        };
        if ucc_config::is_read_only_preview() || !lifecycle_ok {
            return false;
        }
        let mut cur_target = target_id.to_string();
        let mut cur_base_id = base_id.to_string();
        for _attempt in 0..2 {
            let start_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
            // Check live effective TempProfile lease to avoid TOCTOU clobbering a concurrent
            // SetTempProfile/AcquireLease AND to avoid calling `set_temp_profile("")` when a
            // surviving lease happens to match `cur_base_id` (which would recurse into
            // `reconcile_power_state_checked(true)`).
            let active_lease = self.facade.active_temp_profile_lease_target();
            let active_target_now = active_lease.clone().unwrap_or_else(|| cur_base_id.clone());
            if active_target_now != cur_target {
                return false;
            }
            let (expected_active_id, ok) =
                if active_lease.is_none() && (cur_target.is_empty() || cur_target == cur_base_id) {
                    (
                        cur_base_id.clone(),
                        self.set_temp_profile_with_resume("", allow_during_resume),
                    )
                } else {
                    let resolved = self.resolve_temp_profile_alias(&cur_target);
                    if resolved.trim().is_empty() {
                        return false;
                    }
                    let applied = self.set_temp_profile_with_resume_and_lease(
                        &resolved,
                        allow_during_resume,
                        active_lease.is_some(),
                    );
                    (resolved, applied)
                };
            if ok {
                let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                let current_active_id = self.read_rw(&self.active_profile).id.clone();
                if !expected_active_id.is_empty() && current_active_id != expected_active_id {
                    // A newer profile transaction committed after our hardware write finished;
                    // do not overwrite M16 StateStore with a stale target (#70).
                    return false;
                }
                let commit_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                let base_sync_seq = self.base_profile_sync_seq.load(Ordering::SeqCst);
                let live_base_id = self.base_profile_id_for_current_power_state();
                let effective_base_id = if live_base_id.is_empty() {
                    cur_base_id.clone()
                } else {
                    live_base_id
                };
                if self.is_vendor_unsupported()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_ec_poisoned()
                    && !self.is_tx_journal_blocked()
                {
                    self.set_mode_reapply_pending(false);
                }
                let reapply_pending = self.mode_reapply_pending.load(Ordering::SeqCst)
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || self.is_tx_journal_blocked();
                drop(_reconcile_guard);
                let committed = self.facade.commit_reconciled_temp_profile_with_guards(
                    &cur_target,
                    &effective_base_id,
                    reapply_pending,
                    Some(&self.mode_reapply_pending),
                    Some((&self.profile_commit_epoch, commit_epoch)),
                    Some((&self.base_profile_sync_seq, base_sync_seq)),
                );
                if committed {
                    return true;
                }
                // If a concurrent M16 action changed the effective lease or base profile while
                // we were writing hardware, converge hardware to the newer target on retry.
                let refreshed_base = self.base_profile_id_for_current_power_state();
                cur_base_id = if refreshed_base.is_empty() {
                    effective_base_id
                } else {
                    refreshed_base
                };
                let latest = self
                    .facade
                    .active_temp_profile_lease_target()
                    .unwrap_or_else(|| cur_base_id.clone());
                if latest == cur_target {
                    return self.profile_commit_epoch.load(Ordering::SeqCst) == commit_epoch;
                }
                cur_target = latest;
                continue;
            }
            if self.profile_commit_epoch.load(Ordering::SeqCst) == start_epoch {
                let mut epoch_matched = false;
                let _ = self
                    .facade
                    .state_store()
                    .try_commit_transition_result(None, |st| {
                        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                            return Err(());
                        }
                        epoch_matched = true;
                        let mut changed = false;
                        if !st.applied.mode_reapply_pending {
                            st.applied.mode_reapply_pending = true;
                            changed = true;
                        }
                        if !matches!(
                            *st.transition_status,
                            ucc_daemon_core::TransitionStatus::Unknown
                                | ucc_daemon_core::TransitionStatus::PartialDegraded
                        ) {
                            *st.transition_status =
                                ucc_daemon_core::TransitionStatus::PartialDegraded;
                            changed = true;
                        }
                        if changed {
                            Ok(())
                        } else {
                            Err(())
                        }
                    });
                if epoch_matched && self.profile_commit_epoch.load(Ordering::SeqCst) == start_epoch
                {
                    self.set_mode_reapply_pending(true);
                }
            }
            return false;
        }
        false
    }

    /// Runs one synchronous hardware telemetry poll and stores latest snapshot + history,
    /// returning a shared `Arc<TelemetrySnapshot>` without deep-cloning GPU/BDF strings.
    pub fn poll_telemetry_once_arc(&self) -> Arc<TelemetrySnapshot> {
        self.reconcile_expired_temp_profile_leases();
        let fallback_snap = || {
            if let Some(prev) = self.read_rw(&self.latest_telemetry).clone() {
                return prev;
            }
            let now = self.clock.now();
            Arc::new(TelemetrySnapshot {
                timestamp_ms: unix_ms(),
                collected_at: now,
                cpu: ucc_hardware::CpuTelemetrySnapshot {
                    temp_c: None,
                    freq_mhz: None,
                    power_w: None,
                    max_power_limit_w: None,
                    collected_at: now,
                },
                igpu: None,
                dgpu: None,
            })
        };
        if self.is_telemetry_poll_blocked() || !self.sensor_data_collection.load(Ordering::SeqCst) {
            return fallback_snap();
        }
        if self
            .telemetry_poll_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return fallback_snap();
        }
        struct TelemetryInFlightGuard<'a>(&'a AtomicBool);
        impl Drop for TelemetryInFlightGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _in_flight_guard = TelemetryInFlightGuard(&self.telemetry_poll_in_flight);

        if self.nvml.get().is_none()
            && self.nvml_initial_probe_done.load(Ordering::Acquire)
            && !self.nvml_permanently_unavailable.load(Ordering::Acquire)
        {
            self.try_lazy_init_nvml_if_gpu_active();
        }
        let now = self.clock.now();
        let ts = unix_ms();
        let cache_epoch = self.lock_mutex(&self.nvml_power_cache).cache_epoch;
        let mut collector = self.lock_mutex(&self.telemetry);
        if self.is_telemetry_poll_blocked() || !self.sensor_data_collection.load(Ordering::SeqCst) {
            drop(collector);
            return fallback_snap();
        }
        let mut snap = collector.poll(now, ts);
        drop(collector);
        if self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !self.sensor_data_collection.load(Ordering::SeqCst)
        {
            return Arc::new(snap);
        }
        #[cfg(windows)]
        {
            let (fan_cpu_temp, fan_gpu_temp) = if let Some(_op_guard) = self.enter_worker_hw_op() {
                if self.capabilities.device.number_of_fans > 0
                    && !self.is_ec_poisoned()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.write_aborted_by_shutdown()
                {
                    let cpu_temp = self.platform.read_fan_temp(0).ok().map(f64::from);
                    let gpu_temp = if self.capabilities.device.number_of_fans > 1
                        && !self.is_ec_poisoned()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                        && !self.write_aborted_by_shutdown()
                    {
                        self.platform.read_fan_temp(1).ok().map(f64::from)
                    } else {
                        None
                    };
                    (cpu_temp, gpu_temp)
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };
            if snap.cpu.temp_c.is_none_or(|t| !t.is_finite()) {
                snap.cpu.temp_c = fan_cpu_temp;
            }
            let cpu_temp = snap.cpu.temp_c.filter(|t| t.is_finite());
            let igpu_temp = snap
                .igpu
                .as_ref()
                .and_then(|g| g.temp_c)
                .filter(|t| t.is_finite());
            let dgpu_temp = snap
                .dgpu
                .as_ref()
                .and_then(|g| g.temp_c)
                .filter(|t| t.is_finite());
            let gpu_temp = match (igpu_temp, dgpu_temp) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => fan_gpu_temp.filter(|t| t.is_finite()),
            };
            if (cpu_temp.is_some() || gpu_temp.is_some())
                && self.sensor_data_collection.load(Ordering::SeqCst)
                && !self.shutting_down.load(Ordering::SeqCst)
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && !self.is_telemetry_poll_blocked()
            {
                self.facade.record_thermal_sample(cpu_temp, gpu_temp);
            }
        }
        self.record_nvidia_baseline_if_needed(&snap, cache_epoch);
        let (snap_arc, cache_valid) = {
            let mut latest = self.write_rw(&self.latest_telemetry);
            let valid = self.lock_mutex(&self.nvml_power_cache).cache_epoch == cache_epoch;
            if !valid {
                if let Some(dgpu) = snap.dgpu.as_mut() {
                    dgpu.default_power_limit_w = None;
                    dgpu.max_power_limit_w = None;
                    dgpu.enforced_power_limit_w = None;
                }
            }
            let arc = Arc::new(snap);
            if self.sensor_data_collection.load(Ordering::SeqCst)
                && !self.shutting_down.load(Ordering::SeqCst)
                && !self.cooler_suspending.load(Ordering::SeqCst)
            {
                *latest = Some(Arc::clone(&arc));
            }
            (arc, valid)
        };
        if cache_valid {
            self.reapply_nvml_ctgp_if_pending(Some(&snap_arc));
        }
        snap_arc
    }

    /// Runs one synchronous hardware telemetry poll and stores latest snapshot + history.
    pub fn poll_telemetry_once(&self) -> TelemetrySnapshot {
        (*self.poll_telemetry_once_arc()).clone()
    }

    /// Advances and returns the monotonic sleep/resume epoch so stale detached
    /// `uccd-suspend-hw` / `uccd-resume-hw` threads cannot overwrite a newer transition.
    pub fn begin_sleep_epoch(&self) -> u64 {
        self.sleep_epoch
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
    }

    /// Immediately marks the backend as suspending and engages the P0 arbiter fence BEFORE
    /// offloading `on_system_suspend_epoch` (`F-28`), so in-flight P1-P4 hardware mutations abort
    /// or reject immediately and P0 fencing is active before releasing `sleep_inhibitor_fd`.
    pub fn mark_suspending_immediate(&self) {
        let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
        if self.write_aborted_by_shutdown() {
            return;
        }
        self.cooler_suspending.store(true, Ordering::SeqCst);
        self.thermal_watchdog_fenced.store(false, Ordering::SeqCst);
        let _ = self
            .facade
            .engage_p0_fence_and_sync(ucc_contracts::OwnershipState::Revoking(0));
    }

    /// Tears down transient BLE cooler state and hands EC control cleanly back to firmware
    /// (`set_mode_enable(false)` + `set_fans_auto()`) before system suspend (`PrepareForSleep(true)`).
    pub fn on_system_suspend(&self) {
        let epoch = self.begin_sleep_epoch();
        self.on_system_suspend_epoch(epoch);
    }

    fn wait_in_flight_hw_ops_at_most(&self, max_allowed: usize, deadline: Instant) -> bool {
        struct WaiterGuard<'a>(&'a AtomicUsize);
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let (lock, cvar) = &*self.in_flight_ops_wait;
        let mut count = self.lock_mutex(lock);
        if *count <= max_allowed {
            return true;
        }
        self.in_flight_ops_waiters.fetch_add(1, Ordering::SeqCst);
        let _waiter_guard = WaiterGuard(&self.in_flight_ops_waiters);
        while *count > max_allowed {
            let now = self.clock.now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, timeout_res) = cvar
                .wait_timeout(count, remaining)
                .unwrap_or_else(|e| e.into_inner());
            count = guard;
            if timeout_res.timed_out() && *count > max_allowed && self.clock.now() >= deadline {
                return false;
            }
        }
        true
    }

    /// Epoch-guarded serialized suspend handler (`R6`).
    pub fn on_system_suspend_epoch(&self, epoch: u64) {
        self.on_system_suspend_epoch_inner(epoch, 0);
    }

    /// Suspend handler called from `SleepWorker` holding its `enter_worker_hw_op()` guard.
    pub(crate) fn on_system_suspend_epoch_from_worker(&self, epoch: u64) {
        self.on_system_suspend_epoch_inner(epoch, 1);
    }

    fn on_system_suspend_epoch_inner(&self, epoch: u64, self_hw_op_guards: usize) {
        let _sleep_guard = self.lock_mutex(&self.sleep_op_lock);
        if self.sleep_epoch.load(Ordering::SeqCst) != epoch || self.write_aborted_by_shutdown() {
            return;
        }
        let base_id = self.base_profile_id_for_current_power_state();
        self.reset_dgpu_tuning_lifecycle("suspend", true);
        // #55: Revoke power-state-bound leases before post-resume reconciliation.
        let f = &self.facade;
        let _ = f.pending_power_change_temp_profile_target(&base_id);
        {
            let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
            if self.sleep_epoch.load(Ordering::SeqCst) != epoch || self.write_aborted_by_shutdown()
            {
                return;
            }
            self.cooler_suspending.store(true, Ordering::SeqCst);
            self.thermal_watchdog_fenced.store(false, Ordering::SeqCst);
            let _ = f.engage_p0_fence_and_sync(ucc_contracts::OwnershipState::Revoking(0));
        }
        self.platform.reset_deadman_lease();
        let deadline = self.clock.now() + std::time::Duration::from_millis(200);
        if !self.wait_in_flight_hw_ops_at_most(self_hw_op_guards, deadline) {
            tracing::warn!(epoch, "Suspend drain >200 ms; proceeding to P0 EC handoff");
        }
        self.lock_mutex(&self.cooler_controller)
            .on_prepare_for_sleep(true);
        if self.water_cooler_connected.swap(false, Ordering::SeqCst) {
            self.emit_signal(DbusSignalEvent::WaterCoolerStatusChanged {
                status: "disconnected".to_string(),
            });
        }
        let skip_hw = ucc_config::is_read_only_preview() || self.is_vendor_unsupported();
        {
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.sleep_epoch.load(Ordering::SeqCst) != epoch || self.write_aborted_by_shutdown()
            {
                return;
            }
            if !skip_hw {
                *self.lock_mutex(&self.temporary_fan_curves) = None;
                let orig_fp_id = self.lock_mutex(&self.temporary_saved_fan_profile_id).take();
                self.fan_boost_hotkey_active.store(false, Ordering::SeqCst);
                self.lock_mutex(&self.fan_controller)
                    .clear_temporary_curves();
                self.facade.clear_applied_temp_fan_lease();
                if let Some(orig_fp_id) = orig_fp_id {
                    let updated = {
                        let mut active = self.write_rw(&self.active_profile);
                        active.fan.fan_profile = orig_fp_id;
                        active.clone()
                    };
                    self.sync_latest_committed_profile(&updated);
                    let resolved = self.fan_profile_from_ucc_profile(&updated);
                    self.lock_mutex(&self.fan_controller).set_profile(resolved);
                    self.emit_profile_changed(&updated);
                }
            }
        }
        // R3-W3-1: Drop `hw_reconcile_lock` before `suspend_with_platform` so a mutator holding
        // `PhysicalBus::EcAcpi` and waiting on `hw_reconcile_lock` cannot AB-BA deadlock with
        // `suspend_with_platform -> execute_lifecycle_handoff(Ec)`.
        // W3-P1-6: Drain any in-flight deadman heartbeat before running the P0 triad.
        drop(self.lock_mutex(&self.deadman_heartbeat_lock));
        self.clear_lightbar_recovery();
        let lc_before = self.facade.state_store().snapshot().observed.lifecycle;
        let (suspend_res, ran_p0_triad) = self.facade.suspend_with_platform_and_handoff(
            Arc::clone(&self.platform),
            skip_hw,
            Some(Arc::clone(&self.p0_suspend_handed_off)),
        );
        let suspend_ec_poisoned = matches!(&suspend_res, Ok(report) if report.ec_poisoned);
        let already_suspended_or_stopping = matches!(
            lc_before,
            ucc_contracts::LifecycleState::Suspended
                | ucc_contracts::LifecycleState::ShuttingDown
                | ucc_contracts::LifecycleState::Stopped
        );
        if skip_hw {
            self.suspend_fans_auto_verified
                .store(true, Ordering::SeqCst);
            self.watchdog_auto_verified.store(true, Ordering::SeqCst);
        } else if let Ok(ref report) = suspend_res {
            if ran_p0_triad
                && report.pwup_ok
                && report.mode_enable_ok
                && (report.fans_auto_ok || !self.capabilities.device.fan_control)
            {
                self.p0_suspend_handed_off.store(true, Ordering::SeqCst);
            }
            self.suspend_fans_auto_verified
                .store(report.fans_auto_ok, Ordering::SeqCst);
            if report.fans_auto_ok {
                self.watchdog_auto_verified.store(true, Ordering::SeqCst);
            }
        }
        // #64: If suspend arrives during startup before `LifecycleCoordinator` reaches `Running`,
        // `suspend_with_platform` declines the transition without running the P0 triad. Execute a
        // single panic-isolated direct P0 handoff (PWUP off -> mode_enable off -> fans auto).
        if !skip_hw
            && suspend_res.is_err()
            && !ran_p0_triad
            && !suspend_ec_poisoned
            && !already_suspended_or_stopping
            && !self.write_aborted_by_shutdown()
            && !self.is_ec_poisoned()
        {
            let (degraded, panicked, fans_auto_ok) = self.run_direct_p0_triad_guarded(false);
            if !degraded && !panicked && (fans_auto_ok || !self.capabilities.device.fan_control) {
                self.p0_suspend_handed_off.store(true, Ordering::SeqCst);
            }
            self.suspend_fans_auto_verified
                .store(fans_auto_ok, Ordering::SeqCst);
            if fans_auto_ok {
                self.watchdog_auto_verified.store(true, Ordering::SeqCst);
            }
            if degraded || panicked || suspend_res.is_err() {
                tracing::warn!(
                    degraded,
                    panicked,
                    fans_auto_ok,
                    lifecycle_rejected = suspend_res.is_err(),
                    "Executed startup-phase fallback P0 suspend handoff"
                );
            }
        }
        self.platform.reset_deadman_lease();
    }

    /// Restores lightbar idle state and experimental mode-button intercept on resume from sleep
    /// without repeating welcome animation (`ISSUE-04`).
    pub fn on_system_resume(&self) {
        let epoch = self.begin_sleep_epoch();
        self.on_system_resume_epoch_inner(epoch, false);
    }

    /// Epoch-guarded serialized resume handler (`R6`) including NVML refresh and power reconcile.
    pub fn on_system_resume_epoch(&self, epoch: u64) {
        self.on_system_resume_epoch_inner(epoch, true);
    }

    /// Recovers daemon lifecycle into a watchdog-recoverable `Resuming` state when
    /// `PrepareForSleep(false)` times out, panics, or fails to spawn `SleepWorker` (`W2-P0-1`, `W3-P1-5`).
    pub fn recover_from_failed_resume(&self, epoch: u64) {
        let (act_lock, act_cvar) = &*self.activation_wait;
        let mut act_pending = self.lock_mutex(act_lock);
        let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
        if self.write_aborted_by_shutdown() || self.sleep_epoch.load(Ordering::SeqCst) != epoch {
            return;
        }
        let lc = self.facade.state_store().load().observed.lifecycle;
        let needs_recovery = self.cooler_suspending.load(Ordering::SeqCst)
            || matches!(
                lc,
                ucc_contracts::LifecycleState::Suspended
                    | ucc_contracts::LifecycleState::Suspending
                    | ucc_contracts::LifecycleState::Resuming
            )
            || matches!(
                self.facade.arbiter().ownership(),
                ucc_contracts::OwnershipState::Revoking(_)
                    | ucc_contracts::OwnershipState::Fenced(_)
            );
        if !needs_recovery {
            return;
        }
        if matches!(
            lc,
            ucc_contracts::LifecycleState::Suspended | ucc_contracts::LifecycleState::Suspending
        ) {
            self.facade.mark_resuming();
        }
        self.cooler_suspending.store(false, Ordering::SeqCst);
        self.p0_suspend_handed_off.store(false, Ordering::SeqCst);
        self.thermal_watchdog_fenced.store(true, Ordering::SeqCst);
        self.keyboard_resume_pending.store(true, Ordering::SeqCst);
        self.resume_deferred_usb_sleep_charging
            .store(true, Ordering::SeqCst);
        self.resume_deferred_fn_lock.store(true, Ordering::SeqCst);
        self.resume_deferred_mode_button_ec
            .store(true, Ordering::SeqCst);
        if self.water_cooler_enabled.load(Ordering::SeqCst)
            && !self.facade.is_profile_journal_blocked()
        {
            self.resume_deferred_cooler_replay
                .store(true, Ordering::SeqCst);
        }
        let lid_open = !self.is_lid_closed();
        if lid_open {
            self.resume_deferred_lid_restore
                .store(true, Ordering::SeqCst);
        }
        self.hardware_activation_pending
            .store(false, Ordering::SeqCst);
        *act_pending = false;
        act_cvar.notify_all();
        drop(_fence_guard);
        drop(act_pending);
        self.platform.reset_deadman_lease();
        self.lock_mutex(&self.cooler_controller)
            .on_prepare_for_sleep(false);
        self.set_mode_reapply_pending(true);
        self.schedule_lightbar_recovery(epoch, true, lid_open);
        self.notify_power_event();
    }

    /// Replays deferred resume hardware restorations once lifecycle is back in `Running` (`W2-P1-10`, `W3-P1-5`).
    pub(super) fn flush_deferred_resume_ops(&self) {
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
        {
            return;
        }
        if self
            .resume_deferred_usb_sleep_charging
            .swap(false, Ordering::SeqCst)
            && !self.restore_usb_sleep_charging_from_settings_arbited()
        {
            self.resume_deferred_usb_sleep_charging
                .store(true, Ordering::SeqCst);
        }
        if self.resume_deferred_fn_lock.swap(false, Ordering::SeqCst)
            && !self.restore_fn_lock_from_settings_arbited()
        {
            self.resume_deferred_fn_lock.store(true, Ordering::SeqCst);
        }
        if self
            .resume_deferred_mode_button_ec
            .swap(false, Ordering::SeqCst)
            && !self.sync_mode_button_ec_enable_arbited(false)
        {
            self.resume_deferred_mode_button_ec
                .store(true, Ordering::SeqCst);
        }
        if !self.is_tx_journal_blocked()
            && self
                .resume_deferred_cooler_replay
                .swap(false, Ordering::SeqCst)
        {
            self.replay_active_cooler_profile();
        }
        if !self.is_lid_closed()
            && !self.is_ec_poisoned()
            && self
                .resume_deferred_lid_restore
                .swap(false, Ordering::SeqCst)
        {
            self.restore_lid_lighting();
        }
        if self.keyboard_resume_pending.load(Ordering::SeqCst)
            && !ucc_config::is_read_only_preview()
            && !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::HidLighting)
        {
            let _ = self.run_arbited_write(
                ucc_daemon_core::HardwareDomain::HidLighting,
                ucc_daemon_core::ArbiterPriority::P2Interactive,
                || {
                    let Some(_op_guard) = self.try_enter_hardware_op() else {
                        return;
                    };
                    if self.write_aborted_by_shutdown()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                        || !self.allows_runtime_mutation()
                        || self.is_lid_closed()
                        || !self.keyboard_resume_pending.load(Ordering::SeqCst)
                    {
                        return;
                    }
                    let mut kb = self.lock_mutex(&self.keyboard_ctrl);
                    self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                    let kb_res = kb.on_resume();
                    self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                    match kb_res {
                        Ok(()) => {
                            self.keyboard_resume_pending.store(false, Ordering::SeqCst);
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                "deferred kb.on_resume failed; keeping keyboard_resume_pending armed"
                            );
                        }
                    }
                },
            );
        }
    }

    fn on_system_resume_epoch_inner(&self, epoch: u64, reconcile_power: bool) {
        let _sleep_guard = self.lock_mutex(&self.sleep_op_lock);
        if self.sleep_epoch.load(Ordering::SeqCst) != epoch || self.write_aborted_by_shutdown() {
            return;
        }
        self.facade.mark_resuming();
        self.platform.reset_deadman_lease();
        self.invalidate_nvml_power_caches();
        self.lock_mutex(&self.telemetry).reset_energy_baselines();
        {
            let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
            if self.sleep_epoch.load(Ordering::SeqCst) != epoch || self.write_aborted_by_shutdown()
            {
                // UCC-30: `LifecycleCoordinator::suspend` accepts `Resuming -> Suspending` directly
                // (and a newer resume epoch will complete `Resuming -> Running`), so a superseded
                // resume exits cleanly without forging an intermediate `Resuming -> Running` jump.
                return;
            }
            self.cooler_suspending.store(false, Ordering::SeqCst);
            self.p0_suspend_handed_off.store(false, Ordering::SeqCst);
            self.thermal_watchdog_fenced.store(false, Ordering::SeqCst);
        }
        if !reconcile_power {
            self.notify_power_event();
        }
        self.lock_mutex(&self.cooler_controller)
            .on_prepare_for_sleep(false);
        if (!self.was_hardware_activated()
            || !self.startup_tx_journal_recovered.load(Ordering::Acquire))
            && !ucc_config::is_read_only_preview()
            && !self.write_aborted_by_shutdown()
            && self.sleep_epoch.load(Ordering::SeqCst) == epoch
        {
            self.ensure_startup_tx_journal_recovered();
        }
        let deferred_cooler_replay = self.water_cooler_enabled.load(Ordering::SeqCst)
            && !self.facade.is_profile_journal_blocked();
        self.clear_lightbar_recovery();
        let mut deferred_lightbar_resume = false;
        self.keyboard_resume_pending.store(false, Ordering::SeqCst);
        if self.is_hid_lighting_poisoned() {
            self.set_lightbar_animating(false);
        }
        if !ucc_config::is_read_only_preview()
            && !self.is_vendor_unsupported()
            && !self.write_aborted_by_shutdown()
            && !self.is_ec_poisoned()
            && !self.is_hid_lighting_poisoned()
            && !self.is_tx_journal_blocked()
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && self.sleep_epoch.load(Ordering::SeqCst) == epoch
        {
            let run_early_lb_resume = || {
                let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                if self.write_aborted_by_shutdown()
                    || self.is_ec_poisoned()
                    || self.is_hid_lighting_poisoned()
                    || !self.allows_runtime_resume_reconcile()
                    || self.is_tx_journal_blocked()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.sleep_epoch.load(Ordering::SeqCst) != epoch
                {
                    self.lightbar_animating.store(false, Ordering::SeqCst);
                    if !self.allows_runtime_resume_reconcile()
                        && !self.write_aborted_by_shutdown()
                        && !self.is_ec_poisoned()
                        && !self.is_hid_lighting_poisoned()
                        && !self.is_tx_journal_blocked()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                        && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                    {
                        self.schedule_lightbar_recovery(epoch, true, !self.is_lid_closed());
                        return true;
                    }
                    false
                } else {
                    let lid_closed = self.publish_current_lid_state_to_display();
                    let lid_res = lb.set_lid_closed(lid_closed);
                    let mut deferred = false;
                    if !lid_closed {
                        let resume_res = lb.on_resume();
                        let needs_lid_open = lid_res.is_err();
                        let needs_resume = resume_res.is_err();
                        if needs_lid_open || needs_resume {
                            tracing::warn!(
                                lid_err = ?lid_res.err(),
                                resume_err = ?resume_res.err(),
                                "Lightbar resume restore failed; scheduling bounded retry"
                            );
                            self.schedule_lightbar_recovery(epoch, needs_resume, needs_lid_open);
                        }
                    } else {
                        deferred = true;
                        self.schedule_lightbar_recovery(epoch, true, false);
                    }
                    self.set_lightbar_animating(lb.is_animating());
                    deferred
                }
            };
            if let Some(Some(deferred)) = self.run_arbited_write(
                ucc_daemon_core::HardwareDomain::HidLighting,
                ucc_daemon_core::ArbiterPriority::P2Interactive,
                || {
                    let _op_guard = self.try_enter_hardware_op()?;
                    Some(run_early_lb_resume())
                },
            ) {
                if deferred {
                    deferred_lightbar_resume = true;
                }
            } else {
                self.lightbar_animating.store(false, Ordering::SeqCst);
                if !self.write_aborted_by_shutdown()
                    && !self.is_ec_poisoned()
                    && !self.is_hid_lighting_poisoned()
                    && !self.is_tx_journal_blocked()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                {
                    deferred_lightbar_resume = true;
                    self.schedule_lightbar_recovery(epoch, true, !self.is_lid_closed());
                }
            }
        }
        if self.sleep_epoch.load(Ordering::SeqCst) == epoch {
            if !self.is_lid_closed() {
                if !ucc_config::is_read_only_preview()
                    && !self.is_vendor_unsupported()
                    && !self.write_aborted_by_shutdown()
                    && !self.is_ec_poisoned()
                    && !self.is_hid_lighting_poisoned()
                    && !self.is_tx_journal_blocked()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                {
                    let run_early_kb_resume = || {
                        let mut kb = self.lock_mutex(&self.keyboard_ctrl);
                        if !self.write_aborted_by_shutdown()
                            && !self.is_ec_poisoned()
                            && !self.is_hid_lighting_poisoned()
                            && self.allows_runtime_resume_reconcile()
                            && !self.is_tx_journal_blocked()
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                            && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                        {
                            if !self.is_lid_closed() {
                                self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                                let kb_res = kb.on_resume();
                                self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                                if let Err(err) = kb_res {
                                    tracing::warn!(%err, "early kb.on_resume failed; keeping keyboard_resume_pending armed");
                                    self.keyboard_resume_pending.store(true, Ordering::SeqCst);
                                }
                            } else {
                                self.keyboard_resume_pending.store(true, Ordering::SeqCst);
                            }
                        } else if !self.allows_runtime_resume_reconcile()
                            && !self.write_aborted_by_shutdown()
                            && !self.is_ec_poisoned()
                            && !self.is_hid_lighting_poisoned()
                            && !self.is_tx_journal_blocked()
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                            && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                        {
                            self.keyboard_resume_pending.store(true, Ordering::SeqCst);
                        }
                    };
                    if self.run_arbited_write(
                        ucc_daemon_core::HardwareDomain::HidLighting,
                        ucc_daemon_core::ArbiterPriority::P2Interactive,
                        || {
                            let Some(_op_guard) = self.try_enter_hardware_op() else {
                                return false;
                            };
                            run_early_kb_resume();
                            true
                        },
                    ) != Some(true)
                        && !self.write_aborted_by_shutdown()
                        && !self.is_ec_poisoned()
                        && !self.is_hid_lighting_poisoned()
                        && !self.is_tx_journal_blocked()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                        && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                    {
                        self.keyboard_resume_pending.store(true, Ordering::SeqCst);
                    }
                }
                if !self.is_lid_closed() && self.sleep_epoch.load(Ordering::SeqCst) == epoch {
                    self.restore_lid_lighting();
                }
            } else if !ucc_config::is_read_only_preview() && !self.is_vendor_unsupported() {
                self.keyboard_resume_pending.store(true, Ordering::SeqCst);
            }
        }
        if deferred_cooler_replay {
            self.resume_deferred_cooler_replay
                .store(true, Ordering::SeqCst);
        }
        if !self.write_aborted_by_shutdown() && self.sleep_epoch.load(Ordering::SeqCst) == epoch {
            self.reapply_volatile_ec_state_best_effort();
            if !self.restore_usb_sleep_charging_from_settings_try_arbited() {
                self.resume_deferred_usb_sleep_charging
                    .store(true, Ordering::SeqCst);
            }
        }
        if !self.write_aborted_by_shutdown()
            && self.sleep_epoch.load(Ordering::SeqCst) == epoch
            && !self.restore_fn_lock_from_settings_try_arbited()
        {
            self.resume_deferred_fn_lock.store(true, Ordering::SeqCst);
        }
        if !self.write_aborted_by_shutdown()
            && self.sleep_epoch.load(Ordering::SeqCst) == epoch
            && !self.sync_mode_button_ec_enable_try_arbited(false)
        {
            self.resume_deferred_mode_button_ec
                .store(true, Ordering::SeqCst);
        }
        // #55: Prune expired power requests and TempProfile leases BEFORE power reconciliation
        // and BEFORE opening external mutations via mark_running().
        if !self.write_aborted_by_shutdown() && self.sleep_epoch.load(Ordering::SeqCst) == epoch {
            if !self.hardware_activated.load(Ordering::SeqCst) {
                if !ucc_config::is_read_only_preview() && !self.is_vendor_unsupported() {
                    self.capture_initial_cpu_defaults();
                    self.capture_initial_tdp_defaults();
                }
                self.hardware_activated.store(true, Ordering::SeqCst);
            }
            let _ = self.expire_due_power_requests();
            let base_id = self.base_profile_id_for_current_power_state();
            let expired_target = self.facade.pending_expired_temp_profile_target(&base_id);
            if !reconcile_power {
                if let Some(target_id) = expired_target {
                    let _ = self.apply_reconciled_lease_profile(&target_id, &base_id, true);
                }
            }
        }
        let mut applied_profile = if reconcile_power {
            if self.write_aborted_by_shutdown() || self.sleep_epoch.load(Ordering::SeqCst) != epoch
            {
                return;
            }
            self.refresh_nvml_power_telemetry_if_cleared();
            if self.write_aborted_by_shutdown() || self.sleep_epoch.load(Ordering::SeqCst) != epoch
            {
                return;
            }
            self.invalidate_power_supply_cache();
            self.reconcile_power_state_checked(true, true)
        } else {
            false
        };
        if !self.write_aborted_by_shutdown() && self.sleep_epoch.load(Ordering::SeqCst) == epoch {
            // W9-R3: Drain any pre-fence in-flight non-EC domain work before acquiring
            // `fence_transition_lock` so `claim_ownership()` does not fail spuriously with
            // `ArbiterError::Fenced` and strand lifecycle in `Resuming`.
            let _ = self.facade.arbiter().wait_quiescent_until(
                std::time::Duration::from_millis(250),
                || {
                    self.write_aborted_by_shutdown()
                        || self.sleep_epoch.load(Ordering::SeqCst) != epoch
                        || self.cooler_suspending.load(Ordering::SeqCst)
                },
            );
            let entered_running = {
                let (act_lock, act_cvar) = &*self.activation_wait;
                let mut act_pending = self.lock_mutex(act_lock);
                let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
                if self.write_aborted_by_shutdown()
                    || self.sleep_epoch.load(Ordering::SeqCst) != epoch
                    || self.cooler_suspending.load(Ordering::SeqCst)
                {
                    false
                } else {
                    let safety_check = self.current_resume_safety_check();
                    let marked_running = self.facade.try_mark_running_from_resume(
                        self.is_vendor_unsupported()
                            || self.startup_degraded.load(Ordering::SeqCst),
                        safety_check,
                        true,
                    );
                    // F-28 / R2-1 / R2-2 / R2-4 / UCC-03:
                    // 1. If `try_mark_running` left lifecycle in `Resuming` (e.g. blocked by
                    //    `ResumePreconditionFailed` while thermal watchdog is active or
                    //    `set_fans_auto()` is unverified), arm `thermal_watchdog_fenced` so
                    //    `tick_fans_once` continues polling sensors and completes
                    //    `Resuming -> Running` recovery once `Normal` and `set_fans_auto()` succeeds.
                    // 2. If lifecycle remained `Running` while arbiter is still `Revoking`/`Fenced`,
                    //    reclaim ownership when thermal safety permits, or arm
                    //    `thermal_watchdog_fenced` on claim failure or thermal override block so
                    //    the next `tick_fans_once` retries instead of leaving a permanent fence.
                    let lc_after = self.facade.state_store().load().observed.lifecycle;
                    if !self.is_ec_poisoned() && lc_after == ucc_contracts::LifecycleState::Resuming
                    {
                        self.thermal_watchdog_fenced.store(true, Ordering::SeqCst);
                    } else if !self.is_ec_poisoned()
                        && lc_after == ucc_contracts::LifecycleState::Running
                        && matches!(
                            self.facade.arbiter().ownership(),
                            ucc_contracts::OwnershipState::Revoking(_)
                                | ucc_contracts::OwnershipState::Fenced(_)
                        )
                    {
                        if !self.facade.is_manual_thermal_override_blocked()
                            && safety_check
                                != ucc_daemon_core::lifecycle::ResumeSafetyCheck::SafetyPending
                        {
                            if self.facade.claim_ownership_and_sync().is_ok() {
                                self.thermal_watchdog_fenced.store(false, Ordering::SeqCst);
                            } else {
                                self.thermal_watchdog_fenced.store(true, Ordering::SeqCst);
                            }
                        } else {
                            self.thermal_watchdog_fenced.store(true, Ordering::SeqCst);
                        }
                    } else if !self.is_ec_poisoned()
                        && lc_after == ucc_contracts::LifecycleState::Starting
                        && matches!(
                            self.facade.arbiter().ownership(),
                            ucc_contracts::OwnershipState::Revoking(_)
                                | ucc_contracts::OwnershipState::Fenced(_)
                        )
                    {
                        if !self.facade.is_manual_thermal_override_blocked()
                            && safety_check
                                != ucc_daemon_core::lifecycle::ResumeSafetyCheck::SafetyPending
                            && self.facade.try_mark_running(
                                self.is_vendor_unsupported()
                                    || self.startup_degraded.load(Ordering::SeqCst),
                            )
                        {
                            self.thermal_watchdog_fenced.store(false, Ordering::SeqCst);
                        } else {
                            self.thermal_watchdog_fenced.store(true, Ordering::SeqCst);
                        }
                    } else if marked_running
                        && !self.is_ec_poisoned()
                        && lc_after == ucc_contracts::LifecycleState::Running
                    {
                        self.thermal_watchdog_fenced.store(false, Ordering::SeqCst);
                    }
                    if self.facade.state_store().load().observed.lifecycle
                        != ucc_contracts::LifecycleState::Starting
                        || self.thermal_watchdog_fenced.load(Ordering::SeqCst)
                        || self.is_ec_poisoned()
                    {
                        self.hardware_activation_pending
                            .store(false, Ordering::SeqCst);
                        *act_pending = false;
                        act_cvar.notify_all();
                    }
                    let running_now = self.facade.state_store().load().observed.lifecycle
                        == ucc_contracts::LifecycleState::Running
                        && !self.thermal_watchdog_fenced.load(Ordering::SeqCst);
                    if !running_now {
                        self.mode_reapply_pending.store(true, Ordering::SeqCst);
                        if !self.is_lid_closed() {
                            self.resume_deferred_lid_restore
                                .store(true, Ordering::SeqCst);
                        }
                    }
                    running_now
                }
            };
            if !entered_running {
                return;
            }
            if self.facade.state_store().load().observed.lifecycle
                == ucc_contracts::LifecycleState::Running
                && (self.has_pending_lightbar_recovery() || self.is_lightbar_animating())
            {
                self.wake_lightbar_worker();
            }
            if applied_profile {
                self.reconcile_temp_fan_curves_leases();
                if !self.is_vendor_unsupported()
                    && !self.write_aborted_by_shutdown()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                    && !self.facade.needs_temp_fan_curves_reconcile()
                    && self.facade.mark_reconciled().is_ok()
                {
                    self.mark_startup_degraded(false);
                }
            }
            if !self.write_aborted_by_shutdown()
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && self.sleep_epoch.load(Ordering::SeqCst) == epoch
            {
                let _ = self.publish_current_lid_state_to_display();
            }
            if !self.is_lid_closed() {
                if deferred_lightbar_resume
                    && self.has_pending_lightbar_recovery()
                    && !ucc_config::is_read_only_preview()
                    && !self.is_vendor_unsupported()
                    && !self.write_aborted_by_shutdown()
                    && !self.is_ec_poisoned()
                    && !self.is_hid_lighting_poisoned()
                    && !self.is_tx_journal_blocked()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.allows_runtime_mutation()
                    && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                {
                    let _ = self.run_arbited_write(
                        ucc_daemon_core::HardwareDomain::HidLighting,
                        ucc_daemon_core::ArbiterPriority::P2Interactive,
                        || {
                            let Some(_op_guard) = self.enter_hardware_op() else {
                                return;
                            };
                            let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                            if !self.write_aborted_by_shutdown()
                                && !self.is_ec_poisoned()
                                && !self.is_hid_lighting_poisoned()
                                && self.allows_runtime_mutation()
                                && !self.is_tx_journal_blocked()
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                                && !self.is_lid_closed()
                            {
                                let commit_seq = self.lightbar_commit_seq.load(Ordering::SeqCst);
                                let (do_resume, do_lid_open) = {
                                    let st = self.lock_mutex(&self.lightbar_recovery);
                                    if st.is_pending()
                                        && st.sleep_epoch == epoch
                                        && st.commit_seq == commit_seq
                                    {
                                        (st.needs_resume, st.needs_lid_open)
                                    } else {
                                        (false, false)
                                    }
                                };
                                if do_resume || do_lid_open {
                                    let lid_res = lb.set_lid_closed(false);
                                    let resume_res = if do_resume { lb.on_resume() } else { Ok(()) };
                                    let needs_lid_open = lid_res.is_err();
                                    let needs_resume = resume_res.is_err();
                                    if needs_lid_open || needs_resume {
                                        tracing::warn!(
                                            lid_err = ?lid_res.err(),
                                            resume_err = ?resume_res.err(),
                                            "Deferred lightbar resume restore failed; keeping bounded retry pending"
                                        );
                                        self.replace_lightbar_recovery(
                                            epoch,
                                            commit_seq,
                                            needs_resume,
                                            needs_lid_open,
                                        );
                                    } else {
                                        self.clear_lightbar_recovery_if_matches(epoch, commit_seq);
                                    }
                                    self.set_lightbar_animating(lb.is_animating());
                                }
                            }
                        },
                    );
                }
                if self.keyboard_resume_pending.load(Ordering::SeqCst)
                    && !ucc_config::is_read_only_preview()
                    && !self.is_vendor_unsupported()
                    && !self.write_aborted_by_shutdown()
                    && !self.is_ec_poisoned()
                    && !self.is_hid_lighting_poisoned()
                    && !self.is_tx_journal_blocked()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.allows_runtime_mutation()
                    && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                {
                    let _ = self.run_arbited_write(
                        ucc_daemon_core::HardwareDomain::HidLighting,
                        ucc_daemon_core::ArbiterPriority::P2Interactive,
                        || {
                            let Some(_op_guard) = self.enter_hardware_op() else {
                                return;
                            };
                            let mut kb = self.lock_mutex(&self.keyboard_ctrl);
                            if !self.write_aborted_by_shutdown()
                                && !self.is_ec_poisoned()
                                && !self.is_hid_lighting_poisoned()
                                && self.allows_runtime_mutation()
                                && !self.is_tx_journal_blocked()
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                                && !self.is_lid_closed()
                                && self.keyboard_resume_pending.load(Ordering::SeqCst)
                            {
                                self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                                let kb_res = kb.on_resume();
                                self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                                match kb_res {
                                    Ok(()) => {
                                        self.keyboard_resume_pending.store(false, Ordering::SeqCst);
                                    }
                                    Err(err) => {
                                        tracing::warn!(%err, "post-resume kb.on_resume failed; keeping keyboard_resume_pending armed");
                                    }
                                }
                            }
                        },
                    );
                }
                if !self.is_lid_closed()
                    && !self.write_aborted_by_shutdown()
                    && !self.is_ec_poisoned()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                {
                    self.restore_lid_lighting();
                }
            } else if !self.write_aborted_by_shutdown()
                && !self.is_ec_poisoned()
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && self.sleep_epoch.load(Ordering::SeqCst) == epoch
            {
                self.blank_lid_lighting();
            }
            if !self.write_aborted_by_shutdown() && self.sleep_epoch.load(Ordering::SeqCst) == epoch
            {
                self.flush_deferred_resume_ops();
            }
            // After mark_running() re-claims Fenced ownership under sleep_op_lock, complete
            // full power-state hardware reconciliation (or expired temp-profile rollback).
            if !self.write_aborted_by_shutdown()
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && self.sleep_epoch.load(Ordering::SeqCst) == epoch
            {
                if reconcile_power && !applied_profile {
                    applied_profile = self.reconcile_power_state_checked(true, true);
                    if applied_profile {
                        self.reconcile_temp_fan_curves_leases();
                        if !self.is_vendor_unsupported()
                            && !self.write_aborted_by_shutdown()
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                            && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                            && !self.facade.needs_temp_fan_curves_reconcile()
                            && self.facade.mark_reconciled().is_ok()
                        {
                            self.mark_startup_degraded(false);
                        }
                    }
                }
                if !applied_profile
                    && !self.write_aborted_by_shutdown()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.sleep_epoch.load(Ordering::SeqCst) == epoch
                {
                    if self.allows_runtime_mutation() && !self.is_tx_journal_blocked() {
                        let active = self.read_rw(&self.active_profile).clone();
                        self.apply_charging_settings_for_profile_arbited(&active);
                    }
                    self.reconcile_expired_temp_profile_leases();
                }
            }
        }
    }

    fn restore_fn_lock_from_settings_arbited(&self) -> bool {
        self.restore_fn_lock_from_settings_arbited_impl()
    }

    fn restore_fn_lock_from_settings_try_arbited(&self) -> bool {
        self.restore_fn_lock_from_settings_arbited_impl()
    }

    fn restore_fn_lock_from_settings_arbited_impl(&self) -> bool {
        if self.cooler_suspending.load(Ordering::SeqCst) {
            return false;
        }
        let bound_path = self.discover_fn_lock_path();
        let domain = if bound_path.is_some() {
            ucc_daemon_core::HardwareDomain::SysfsDevice
        } else {
            ucc_daemon_core::HardwareDomain::Ec
        };
        if self.is_domain_poisoned(domain) {
            return false;
        }
        self.run_arbited_write(
            domain,
            ucc_daemon_core::ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.try_enter_hardware_op() else {
                    return false;
                };
                self.restore_fn_lock_from_settings_inner(false, true, Some(bound_path))
            },
        )
        .unwrap_or(false)
    }

    fn restore_fn_lock_from_settings_inner(
        &self,
        skip_if_client_mutated: bool,
        require_runtime_mutation: bool,
        bound_sysfs_path: Option<Option<PathBuf>>,
    ) -> bool {
        if ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || (skip_if_client_mutated && self.client_mutated_fn_lock.load(Ordering::SeqCst))
        {
            return true;
        }
        if self.write_aborted_by_shutdown() {
            return false;
        }
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        let lifecycle_ok = if require_runtime_mutation {
            self.allows_runtime_mutation()
        } else {
            self.allows_runtime_resume_reconcile()
        };
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !lifecycle_ok
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        if skip_if_client_mutated && self.client_mutated_fn_lock.load(Ordering::SeqCst) {
            return true;
        }
        let Some(fn_lock) = self.read_rw(&self.settings).fn_lock_enabled else {
            return true;
        };
        let target_path = match bound_sysfs_path {
            Some(path) => path,
            None => self.discover_fn_lock_path(),
        };
        if let Some(path) = target_path {
            if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice) {
                return false;
            }
            if let Err(err) = self.sysfs.write(&path, if fn_lock { "1" } else { "0" }) {
                tracing::warn!(
                    "Failed restoring fn_lock via sysfs ({}): {err}",
                    path.display()
                );
                return false;
            }
        } else if self.platform.is_available() {
            if self.is_ec_poisoned() {
                return false;
            }
            if let Err(err) = self.platform.set_fn_lock(fn_lock) {
                if !matches!(err, ucc_hardware::PlatformError::Unsupported(_)) {
                    tracing::warn!("Failed restoring fn_lock via platform backend: {err}");
                    return false;
                }
            }
        }
        true
    }

    pub fn config_recovered_at_startup(&self) -> bool {
        self.config_recovered.load(Ordering::SeqCst)
    }

    pub fn lid_controller(&self) -> &Mutex<LidController> {
        &self.lid_controller
    }

    fn run_direct_p0_triad_guarded(&self, via_fan_controller: bool) -> (bool, bool, bool) {
        if self.is_ec_poisoned() {
            return (true, false, false);
        }
        let _bus_guard = self.facade.arbiter().try_lock_physical_bus_for(
            ucc_daemon_core::HardwareDomain::Ec,
            std::time::Duration::from_millis(200),
        );
        if _bus_guard.is_none() {
            tracing::warn!(
                "P0 direct triad timed out acquiring PhysicalBus::EcAcpi after 200ms; proceeding to avoid deadlocking emergency handoff"
            );
        }
        let mut degraded = false;
        let log_panic = |op: &str, payload: &(dyn std::any::Any + Send)| {
            let msg = ucc_dbus::panic_payload_str(payload);
            tracing::error!(operation = op, panic = %msg, "P0 shutdown hardware handoff callback panicked");
        };
        let mut run_step = |op: &str, f: &dyn Fn() -> Result<(), ucc_hardware::PlatformError>| {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            if let Err(ref payload) = res {
                log_panic(op, payload.as_ref());
            }
            if !matches!(
                res,
                Ok(Ok(())) | Ok(Err(ucc_hardware::PlatformError::Unsupported(_)))
            ) {
                degraded = true;
            }
            res.is_err()
        };
        let pwup_err = run_step("set_pwup", &|| self.platform.set_pwup(false, 0));
        let mode_err = run_step("set_mode_enable", &|| self.platform.set_mode_enable(false));
        let fans_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let res = self.platform.set_fans_auto();
            if res.is_ok() && via_fan_controller {
                if let Ok(mut fc) = self.fan_controller.try_lock() {
                    fc.clear_temporary_curves();
                }
            }
            res
        }));
        if let Err(ref payload) = fans_res {
            log_panic("set_fans_auto", payload.as_ref());
        }
        let fans_auto_ok = match &fans_res {
            Ok(Ok(())) => true,
            Ok(Err(ucc_hardware::PlatformError::Unsupported(_)))
                if !self.capabilities.device.fan_control =>
            {
                true
            }
            _ => false,
        };
        if !fans_auto_ok {
            degraded = true;
        }
        let panicked = pwup_err || mode_err || fans_res.is_err();
        (degraded, panicked, fans_auto_ok)
    }

    /// Minimal non-blocking EC handoff fallback when the shutdown worker thread cannot be spawned
    /// or during startup abort (`W-R1 P0-1`).
    pub fn emergency_ec_handoff(&self) {
        let _ = self.emergency_ec_handoff_checked();
    }

    /// Minimal non-blocking EC handoff fallback returning `Err` if the P0 hardware
    /// handoff callback panicked.
    pub fn emergency_ec_handoff_checked(&self) -> Result<(), String> {
        {
            let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
            self.shutting_down.store(true, Ordering::SeqCst);
        }
        self.fan_control_enabled.store(false, Ordering::SeqCst);
        let skip_hw = ucc_config::is_read_only_preview() || self.is_vendor_unsupported();
        if skip_hw {
            let (_, _, _, _) = self
                .facade
                .shutdown_with_platform(Arc::clone(&self.platform), true);
            return Ok(());
        }
        struct P0InProgressGuard<'a> {
            flag: &'a AtomicBool,
            active: bool,
        }
        impl Drop for P0InProgressGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    self.flag.store(false, Ordering::SeqCst);
                }
            }
        }
        let lc = self.facade.state_store().snapshot().observed.lifecycle;
        if lc == ucc_contracts::LifecycleState::ShuttingDown {
            let mut direct_panicked = false;
            if !self.is_ec_poisoned()
                && !self.p0_shutdown_in_progress.load(Ordering::SeqCst)
                && !self.p0_shutdown_done.swap(true, Ordering::SeqCst)
            {
                let (_, panicked, _) = self.run_direct_p0_triad_guarded(false);
                direct_panicked = panicked;
            }
            self.platform.reset_deadman_lease();
            return if direct_panicked {
                Err("P0 shutdown hardware handoff callback panicked".to_string())
            } else {
                Ok(())
            };
        }
        let _p0_in_progress = P0InProgressGuard {
            flag: &self.p0_shutdown_in_progress,
            active: !self.p0_shutdown_in_progress.swap(true, Ordering::SeqCst),
        };
        let (report, ran_fans_auto, ran_p0_port, port_panicked) = self
            .facade
            .shutdown_with_platform(Arc::clone(&self.platform), false);
        let mut p0_panicked = port_panicked;
        let reused_suspend_p0 = !ran_p0_port
            && self.p0_suspend_handed_off.load(Ordering::SeqCst)
            && report.pwup_ok
            && report.mode_enable_ok
            && (report.fans_auto_ok || !self.capabilities.device.fan_control);
        let p0_triad_completed = ran_fans_auto
            || reused_suspend_p0
            || (!self.capabilities.device.fan_control
                && ran_p0_port
                && report.pwup_ok
                && report.mode_enable_ok);
        if p0_triad_completed || p0_panicked {
            self.p0_shutdown_done.store(true, Ordering::SeqCst);
        } else if _p0_in_progress.active
            && !report.ec_poisoned
            && !self.is_ec_poisoned()
            && !self.p0_shutdown_done.swap(true, Ordering::SeqCst)
        {
            let (_, direct_panicked, _) = self.run_direct_p0_triad_guarded(false);
            p0_panicked |= direct_panicked;
        }
        drop(_p0_in_progress);
        self.platform.reset_deadman_lease();
        if p0_panicked {
            Err("P0 shutdown hardware handoff callback panicked".to_string())
        } else {
            Ok(())
        }
    }

    /// Bounded hardware cleanup on shutdown (`M8.3`, `#37`).
    pub fn shutdown(&self) {
        let _ = self.shutdown_checked();
    }

    /// Bounded hardware cleanup on shutdown returning `Err` if the P0 hardware
    /// handoff callback panicked instead of panicking directly (`R3-1`).
    pub fn shutdown_checked(&self) -> Result<(), String> {
        if !ucc_config::is_read_only_preview() && !self.is_vendor_unsupported() {
            self.reset_dgpu_tuning_lifecycle("shutdown", true);
        }
        {
            let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
            self.shutting_down.store(true, Ordering::SeqCst);
        }
        self.platform.reset_deadman_lease();
        self.fan_control_enabled.store(false, Ordering::SeqCst);
        let skip_hw = ucc_config::is_read_only_preview() || self.is_vendor_unsupported();
        if !skip_hw {
            *self.lock_mutex(&self.temporary_fan_curves) = None;
            *self.lock_mutex(&self.temporary_saved_fan_profile_id) = None;
            self.lock_mutex(&self.fan_controller)
                .clear_temporary_curves();
            self.lock_mutex(&self.cooler_controller).on_disconnected();
            self.water_cooler_connected.store(false, Ordering::SeqCst);
        }
        struct P0InProgressGuard<'a> {
            flag: &'a AtomicBool,
            active: bool,
        }
        impl Drop for P0InProgressGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    self.flag.store(false, Ordering::SeqCst);
                }
            }
        }
        let _p0_in_progress = P0InProgressGuard {
            flag: &self.p0_shutdown_in_progress,
            active: !skip_hw && !self.p0_shutdown_in_progress.swap(true, Ordering::SeqCst),
        };
        let (report, ran_fans_auto, ran_p0_port, port_panicked) = self
            .facade
            .shutdown_with_platform(Arc::clone(&self.platform), skip_hw);
        let mut p0_panicked = !skip_hw && port_panicked;
        if !skip_hw {
            let reused_suspend_p0 = !ran_p0_port
                && self.p0_suspend_handed_off.load(Ordering::SeqCst)
                && report.pwup_ok
                && report.mode_enable_ok
                && (report.fans_auto_ok || !self.capabilities.device.fan_control);
            let p0_triad_completed = ran_fans_auto
                || reused_suspend_p0
                || (!self.capabilities.device.fan_control
                    && ran_p0_port
                    && report.pwup_ok
                    && report.mode_enable_ok);
            if p0_triad_completed || p0_panicked {
                self.p0_shutdown_done.store(true, Ordering::SeqCst);
            } else if _p0_in_progress.active
                && !report.ec_poisoned
                && !self.is_ec_poisoned()
                && !self.p0_shutdown_done.swap(true, Ordering::SeqCst)
            {
                let (_, direct_panicked, _) = self.run_direct_p0_triad_guarded(true);
                p0_panicked |= direct_panicked;
            }
            self.platform.reset_deadman_lease();
        }
        drop(_p0_in_progress);
        if !skip_hw && !self.shutdown_wait_expired.load(Ordering::SeqCst) {
            let _ = self.restore_cpu_defaults();
            if !self.is_ec_poisoned() && !self.is_hid_lighting_poisoned() {
                let _ = self.lock_mutex(&self.lightbar_ctrl).shutdown();
            }
            self.lightbar_animating.store(false, Ordering::SeqCst);
            self.clear_lightbar_recovery();
        }
        if let Some(handle) = self.take_nvml_init_handle() {
            join_thread_with_deadline(
                "uccd-nvml-init",
                handle,
                self.clock.now() + std::time::Duration::from_millis(500),
                self.clock.as_ref(),
            );
        }
        if p0_panicked {
            Err("P0 shutdown hardware handoff callback panicked".to_string())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod r4_w3_2_tests {
    use super::*;
    use ucc_hardware::{
        DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs, PlatformBackendKind,
        PlatformCapabilities, PlatformWrite,
    };
    use ucc_lighting::MockLightingTransport;

    #[test]
    fn r4_w3_2_webcam_rollback_allowed_during_graceful_shutdown_window() {
        let tmp = tempfile::tempdir().unwrap();
        let caps = PlatformCapabilities {
            backend: PlatformBackendKind::Mock,
            device: DeviceCapabilities {
                vendor: DeviceVendor::Uniwill,
                number_of_fans: 2,
                webcam_switch: true,
                ..Default::default()
            },
            tdp_channels: 3,
            perf_profiles_available: 3,
        };
        let platform = Arc::new(MockPlatformBackend::new(caps));
        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestWebcamRollback".into(),
            platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        backend.activate_hardware();
        assert!(backend.set_webcam_internal(false));
        platform.clear_journal();

        backend.begin_shutdown();
        // Normal writes abort once graceful shutdown starts, while rollback writes remain
        // permitted until `shutdown_wait_expired` is set.
        assert!(
            !backend.set_webcam_internal(true),
            "normal webcam write must abort during graceful shutdown"
        );
        assert!(
            backend.set_webcam_internal_checked(true, true),
            "rollback webcam restore must succeed while graceful shutdown rollback window is open"
        );
        assert!(
            platform.journal().contains(&PlatformWrite::SetWebcam(true)),
            "rollback must write SetWebcam(true) to platform"
        );

        backend.mark_shutdown_wait_expired();
        assert!(
            !backend.set_webcam_internal_checked(false, true),
            "rollback webcam restore must abort once shutdown_wait_expired is set"
        );
    }

    fn make_r4_test_backend(
        tmp: &tempfile::TempDir,
    ) -> (LiveUccdBackend, Arc<MockPlatformBackend>) {
        let platform = Arc::new(MockPlatformBackend::new(PlatformCapabilities {
            backend: PlatformBackendKind::Mock,
            device: DeviceCapabilities {
                vendor: DeviceVendor::Uniwill,
                ..Default::default()
            },
            ..Default::default()
        }));
        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestR4".into(),
            platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        backend.activate_hardware();
        (backend, platform)
    }

    #[test]
    fn r4_r3_01_consume_mode_reapply_pending_preserves_internal_recovery_flag() {
        use ucc_dbus::UccdBackend;
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _platform) = make_r4_test_backend(&tmp);

        backend.set_mode_reapply_pending(true);
        assert!(backend.mode_reapply_pending.load(Ordering::SeqCst));
        assert!(
            backend.consume_mode_reapply_pending(),
            "first ConsumeModeReapplyPending must return true"
        );
        assert!(
            !backend.consume_mode_reapply_pending(),
            "second ConsumeModeReapplyPending must return false"
        );
        assert!(
            backend.mode_reapply_pending.load(Ordering::SeqCst),
            "consuming D-Bus notice must not clear internal mode_reapply_pending recovery latch"
        );

        backend.reconcile_power_state(false);
        assert!(
            !backend.mode_reapply_pending.load(Ordering::SeqCst),
            "reconcile_power_state must automatically recover and clear internal mode_reapply_pending"
        );
    }

    #[test]
    fn r4_r4_01_and_02_custom_fan_profile_mutations_blocked_during_suspend() {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _platform) = make_r4_test_backend(&tmp);
        let fan_json = r#"{"name":"QuietTest","tableCPU":[{"temp":40,"speed":20},{"temp":80,"speed":80}],"tableGPU":[{"temp":40,"speed":20},{"temp":80,"speed":80}]}"#;

        assert!(backend.save_custom_fan_profile_impl("fp-r4-test", "QuietTest", fan_json));

        backend.cooler_suspending.store(true, Ordering::SeqCst);
        assert!(
            !backend.save_custom_fan_profile_impl("fp-r4-blocked", "Blocked", fan_json),
            "save_custom_fan_profile_impl must reject writes while suspending"
        );
        assert!(
            !backend.delete_custom_fan_profile_impl("fp-r4-test"),
            "delete_custom_fan_profile_impl must reject deletes while suspending"
        );
        let s = backend.read_rw(&backend.settings);
        let map = s.custom_fan_profiles.as_ref().unwrap();
        assert!(map.contains_key("fp-r4-test"));
        assert!(!map.contains_key("fp-r4-blocked"));
        drop(s);

        backend.cooler_suspending.store(false, Ordering::SeqCst);
        assert!(backend.delete_custom_fan_profile_impl("fp-r4-test"));
    }

    #[test]
    fn r4_r3_02_set_state_map_syncs_desired_base_profile_while_temp_lease_active() {
        use ucc_dbus::UccdBackend;
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _platform) = make_r4_test_backend(&tmp);

        let cur_state = backend.get_power_state();
        let lease_req = ucc_contracts::ActionRequest {
            id: ucc_contracts::ActionId::new("core.profile.set_temp"),
            schema_version: ucc_contracts::CONTRACT_VERSION,
            idempotency_key: Some("r4-r3-02-lease".to_string()),
            expected_revision: None,
            deadline_ms: None,
            payload: ucc_contracts::ActionPayload::Core(
                ucc_contracts::CoreCommand::SetTempProfile {
                    profile_id: "performance".to_string(),
                },
            ),
            lease: Some(ucc_contracts::LeaseSpec {
                scope: ucc_contracts::LeaseScope::SessionBound,
                ttl_ms: None,
            }),
        };
        let lease_resp = backend.execute_action_json(
            &serde_json::to_string(&lease_req).unwrap(),
            ":1.42",
            Some(1000),
            ucc_contracts::PrivilegeLevel::Control,
            false,
        );
        let parsed: ucc_contracts::ExecuteActionResponseDto =
            serde_json::from_str(&lease_resp).unwrap();
        assert!(
            matches!(parsed.outcome, ucc_contracts::ActionOutcome::Applied { .. }),
            "lease acquire failed: {lease_resp}"
        );

        assert!(backend.set_state_map(&cur_state, "quiet"));
        let snap = backend.facade.state_store().load();
        assert_eq!(
            snap.desired.base_profile_id, "Quiet [Built-in]",
            "set_state_map must update StateStore desired.base_profile_id even while TempProfile lease is active"
        );
        assert_eq!(snap.desired.active_profile_id, "performance");

        // R5-R3-01: clearing state_map via empty profile_id must also sync desired.base_profile_id
        assert!(backend.set_state_map(&cur_state, ""));
        let expected_fallback = backend.base_profile_id_for_current_power_state();
        assert_ne!(expected_fallback, "Quiet [Built-in]");
        let snap_after_clear = backend.facade.state_store().load();
        assert_eq!(
            snap_after_clear.desired.base_profile_id, expected_fallback,
            "clearing state_map must update StateStore desired.base_profile_id while TempProfile lease is active"
        );
        assert_eq!(snap_after_clear.desired.active_profile_id, "performance");
    }

    #[test]
    fn r6_r3_01_in_flight_brightness_and_webcam_baseline_rejects_stale_direct_commit_seq() {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _platform) = make_r4_test_backend(&tmp);

        let br_seq = backend.brightness_direct_commit_seq.load(Ordering::SeqCst);
        let wc_seq = backend.webcam_direct_commit_seq.load(Ordering::SeqCst);

        // Simulate concurrent direct commit bumping sequence before baseline recording.
        backend
            .brightness_direct_commit_seq
            .fetch_add(1, Ordering::SeqCst);
        backend
            .webcam_direct_commit_seq
            .fetch_add(1, Ordering::SeqCst);

        assert!(
            !backend.record_in_flight_brightness_baseline(101, 50, br_seq),
            "stale brightness direct_commit_seq must be rejected"
        );
        assert!(
            backend.lookup_other_in_flight_brightness(999).is_none(),
            "rejected brightness baseline must not be inserted"
        );
        assert!(
            !backend.record_in_flight_webcam_baseline(101, true, wc_seq),
            "stale webcam direct_commit_seq must be rejected"
        );
        assert!(
            backend.lookup_other_in_flight_webcam(999).is_none(),
            "rejected webcam baseline must not be inserted"
        );

        // Matching sequence succeeds and records the fresh baseline.
        let fresh_br_seq = backend.brightness_direct_commit_seq.load(Ordering::SeqCst);
        let fresh_wc_seq = backend.webcam_direct_commit_seq.load(Ordering::SeqCst);
        assert!(backend.record_in_flight_brightness_baseline(101, 25, fresh_br_seq));
        assert_eq!(backend.lookup_other_in_flight_brightness(999), Some(25));
        assert!(backend.record_in_flight_webcam_baseline(101, false, fresh_wc_seq));
        assert_eq!(backend.lookup_other_in_flight_webcam(999), Some(false));
    }

    #[test]
    fn opt_arc_snapshots_preserve_cow_isolation_and_ptr_eq() {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _platform) = make_r4_test_backend(&tmp);

        // Seed latest_telemetry with a dGPU power limit and disable live polling so
        // `poll_telemetry_once_arc()` hits the fallback `Arc::clone` path.
        backend
            .sensor_data_collection
            .store(false, Ordering::SeqCst);
        let now = backend.clock.now();
        let seeded = Arc::new(TelemetrySnapshot {
            timestamp_ms: 1234,
            collected_at: now,
            cpu: ucc_hardware::CpuTelemetrySnapshot {
                temp_c: Some(50.0),
                freq_mhz: Some(3200),
                power_w: Some(15.0),
                max_power_limit_w: Some(45.0),
                collected_at: now,
            },
            igpu: None,
            dgpu: Some(ucc_hardware::DGpuSnapshot {
                temp_c: Some(45.0),
                power_w: Some(25.0),
                default_power_limit_w: Some(140.0),
                max_power_limit_w: Some(175.0),
                enforced_power_limit_w: Some(140.0),
                compute_util_pct: Some(10),
                ..ucc_hardware::DGpuSnapshot::empty(
                    ucc_hardware::GpuVendor::Nvidia,
                    Some("0000:01:00.0".to_string()),
                    false,
                    true,
                    now,
                )
            }),
        });
        *backend.write_rw(&backend.latest_telemetry) = Some(Arc::clone(&seeded));

        let held_1 = backend.poll_telemetry_once_arc();
        let held_2 = backend.poll_telemetry_once_arc();
        assert!(Arc::ptr_eq(&held_1, &seeded));
        assert!(Arc::ptr_eq(&held_1, &held_2));

        // `invalidate_nvml_power_caches` uses `Arc::make_mut`, so `held_1` must remain untouched.
        backend.invalidate_nvml_power_caches();
        assert_eq!(
            held_1.dgpu.as_ref().unwrap().default_power_limit_w,
            Some(140.0)
        );
        let after = backend.poll_telemetry_once_arc();
        assert!(!Arc::ptr_eq(&held_1, &after));
        assert_eq!(after.dgpu.as_ref().unwrap().default_power_limit_w, None);

        // `tick_fans_once_arc` also reuses cached `Arc<FanTickSnapshot>` via `Arc::ptr_eq` when suspended/blocked.
        let fan_1 = backend.tick_fans_once_arc();
        backend.cooler_suspending.store(true, Ordering::SeqCst);
        let fan_2 = backend.tick_fans_once_arc();
        let fan_3 = backend.tick_fans_once_arc();
        assert!(Arc::ptr_eq(&fan_1, &fan_2));
        assert!(Arc::ptr_eq(&fan_2, &fan_3));
    }

    #[test]
    fn opt_wait_in_flight_hw_ops_until_tracks_waiters_and_wakes_on_drop() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _platform) = make_r4_test_backend(&tmp);
        let backend = Arc::new(backend);

        assert!(
            backend.wait_in_flight_hw_ops_until(backend.clock.now() + Duration::from_millis(50))
        );
        assert_eq!(backend.in_flight_ops_waiters.load(Ordering::SeqCst), 0);

        let guard = backend.enter_worker_hw_op().expect("hw op guard");
        // Timeout path must clean up `in_flight_ops_waiters` via `WaiterGuard`.
        let timed_out =
            backend.wait_in_flight_hw_ops_until(backend.clock.now() + Duration::from_millis(15));
        assert!(!timed_out);
        assert_eq!(backend.in_flight_ops_waiters.load(Ordering::SeqCst), 0);

        // Waiter in background thread must wake promptly when the last `HardwareOpGuard` drops.
        let b2 = Arc::clone(&backend);
        let handle = std::thread::spawn(move || {
            b2.wait_in_flight_hw_ops_until(b2.clock.now() + Duration::from_secs(2))
        });
        while backend.in_flight_ops_waiters.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        drop(guard);
        assert!(handle.join().unwrap());
        assert_eq!(backend.in_flight_ops_waiters.load(Ordering::SeqCst), 0);
    }
}
