// SPDX-License-Identifier: GPL-3.0-or-later
//! Lock-free `StateStore` (`ArcSwap<StateSnapshot>`) with separated `Desired` / `Applied` /
//! `Observed` slices, domain revisions, 5 freshness metrics, and Read-Your-Writes (`M16.STATE`, `ADR-08`, `C05`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use ucc_contracts::{DiagnosticsFreshnessDto, LifecycleState, OwnershipState};

/// Wrapper around an observed hardware value with provenance and local monotonic timestamp (`M16 §1.3`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Observation<T> {
    Verified {
        value: T,
        measured_at_ns: u64,
        source: String,
        resource_rev: u64,
    },
    Estimated {
        value: T,
        measured_at_ns: u64,
        source: String,
        resource_rev: u64,
    },
    Stale {
        value: T,
        measured_at_ns: u64,
        source: String,
        resource_rev: u64,
    },
    #[default]
    Unknown,
    Unsupported,
    Unavailable,
}

impl<T> Observation<T> {
    /// Constructs a `Verified` observation.
    #[must_use]
    pub fn verified(
        value: T,
        measured_at_ns: u64,
        source: impl Into<String>,
        resource_rev: u64,
    ) -> Self {
        Self::Verified {
            value,
            measured_at_ns,
            source: source.into(),
            resource_rev,
        }
    }

    /// Returns `true` iff this observation is `Verified`.
    #[must_use]
    pub const fn is_verified(&self) -> bool {
        matches!(self, Self::Verified { .. })
    }

    /// Returns the observed value if `Verified`, `Estimated`, or `Stale`.
    #[must_use]
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Verified { value, .. }
            | Self::Estimated { value, .. }
            | Self::Stale { value, .. } => Some(value),
            Self::Unknown | Self::Unsupported | Self::Unavailable => None,
        }
    }

    /// Returns the `resource_rev` if present.
    #[must_use]
    pub const fn resource_rev(&self) -> Option<u64> {
        match self {
            Self::Verified { resource_rev, .. }
            | Self::Estimated { resource_rev, .. }
            | Self::Stale { resource_rev, .. } => Some(*resource_rev),
            Self::Unknown | Self::Unsupported | Self::Unavailable => None,
        }
    }
}

/// Five separated freshness/validity timestamps (`M16 §1.3`).
///
/// Only `last_valid_temperature_ns` (valid `1..=150 °C` reading) resets the sensor watchdog.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshnessMetrics {
    pub last_tick_attempt_ns: Option<u64>,
    pub last_valid_temperature_ns: Option<u64>,
    pub last_successful_write_ns: Option<u64>,
    pub last_verified_readback_ns: Option<u64>,
    pub last_device_contact_ns: Option<u64>,
}

impl FreshnessMetrics {
    /// Converts to wire DTO for `GetDiagnosticsJSON`.
    #[must_use]
    pub const fn to_dto(self) -> DiagnosticsFreshnessDto {
        DiagnosticsFreshnessDto {
            last_tick_attempt_ns: self.last_tick_attempt_ns,
            last_valid_temperature_ns: self.last_valid_temperature_ns,
            last_successful_write_ns: self.last_successful_write_ns,
            last_verified_readback_ns: self.last_verified_readback_ns,
            last_device_contact_ns: self.last_device_contact_ns,
        }
    }
}

/// Overall convergence state between `Desired` and `Applied`/`Observed`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionStatus {
    #[default]
    Converged,
    InProgress,
    PartialDegraded,
    Unknown,
}

impl TransitionStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Converged => "converged",
            Self::InProgress => "in_progress",
            Self::PartialDegraded => "partial_degraded",
            Self::Unknown => "unknown",
        }
    }
}

/// Per-domain hardware health status (`M16 §1.4`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HardwareHealth {
    Healthy,
    Degraded,
    #[default]
    Unknown,
    Unavailable,
    Recovering,
    Poisoned,
}

impl HardwareHealth {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Unknown => "unknown",
            Self::Unavailable => "unavailable",
            Self::Recovering => "recovering",
            Self::Poisoned => "poisoned",
        }
    }
}

/// Orthogonal thermal safety state (`M16 §1.4`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThermalSafetyState {
    #[default]
    Normal,
    Warning,
    Emergency,
    SensorInvalid,
}

impl ThermalSafetyState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warning => "warning",
            Self::Emergency => "emergency",
            Self::SensorInvalid => "sensor_invalid",
        }
    }
}

/// Per-domain revisions tracked inside `DesiredState` (`M16 §1.3`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainRevisions {
    pub profile_gen: u64,
    pub cooling_gen: u64,
    pub charging_gen: u64,
    pub lighting_gen: u64,
    pub power_devices_gen: u64,
    pub cpu_overlay_rev: u64,
    pub display_gen: u64,
    pub gpu_ctgp_gen: u64,
}

/// User preferences, active profile, and interactive P2 overlays (`M16 §1.3`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DesiredState {
    pub active_profile_id: String,
    pub active_keyboard_profile_id: String,
    pub active_fan_profile_id: String,
    pub manual_power_mode: Option<String>,
    pub mode_button_action: String,
    pub sensor_data_collection: bool,
    pub water_cooler_enabled: bool,
    pub display_brightness_overlay: Option<u8>,
    pub webcam_overlay: Option<bool>,
    pub fn_lock_overlay: Option<bool>,
    pub nvidia_power_offset_overlay: Option<i32>,
    pub charge_thresholds_overlay: Option<(u8, u8)>,
    pub state_map: BTreeMap<String, String>,
    pub revisions: DomainRevisions,
}

/// Per-domain applied commit status (`M16 §1.3`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppliedDomainStatus {
    #[default]
    Applied,
    PartialRetry,
    Failed,
}

/// Committed hardware state published by `ProfileTxEngine` and `HardwareArbiter`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AppliedState {
    pub committed_gen: u64,
    pub committed_at_ns: u64,
    pub committed_profile_id: Option<String>,
    pub odm_tdp_status: AppliedDomainStatus,
    pub tcc_status: AppliedDomainStatus,
    pub gpu_ctgp_status: AppliedDomainStatus,
    pub cpu_status: AppliedDomainStatus,
    pub charging_status: AppliedDomainStatus,
    pub display_status: AppliedDomainStatus,
    pub lighting_status: AppliedDomainStatus,
    pub mode_reapply_pending: bool,
    pub durability_unknown: bool,
}

/// Live EC snapshot fields cached in `ObservedState` via Startup Priming, Write-Through, and P4.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EcLiveSnapshot {
    pub pl1_w: Observation<u32>,
    pub pl2_w: Observation<u32>,
    pub pl4_w: Observation<u32>,
    pub tcc_offset_c: Observation<u8>,
    pub pmsc_mode: Observation<u8>,
    pub ctgp_w: Observation<u32>,
    pub dynamic_boost_w: Observation<u32>,
    pub mux_boot_mode: Observation<u8>,
    pub webcam_enabled: Observation<bool>,
    pub display_brightness: Observation<u8>,
    pub fn_lock_enabled: Observation<bool>,
    pub charge_thresholds: Observation<(u8, u8)>,
}

/// Observed physical hardware & sensor readings (`M16 §1.3`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservedState {
    pub cpu_temp_c: Observation<f64>,
    pub gpu_temp_c: Observation<f64>,
    pub cpu_power_draw_w: Observation<f64>,
    pub gpu_power_draw_w: Observation<f64>,
    pub fan_rpms: Vec<u32>,
    pub ec_live: EcLiveSnapshot,
    pub lid_closed: bool,
    pub on_battery: bool,
    pub water_cooler_connected: bool,
    pub fan_control_enabled: bool,
    pub freshness: FreshnessMetrics,
    pub domain_health: BTreeMap<String, HardwareHealth>,
    pub thermal_safety: ThermalSafetyState,
    pub lifecycle: LifecycleState,
    pub ownership: OwnershipState,
    pub arbiter_epoch: u64,
}

impl Default for ObservedState {
    fn default() -> Self {
        Self {
            cpu_temp_c: Observation::default(),
            gpu_temp_c: Observation::default(),
            cpu_power_draw_w: Observation::default(),
            gpu_power_draw_w: Observation::default(),
            fan_rpms: Vec::new(),
            ec_live: EcLiveSnapshot::default(),
            lid_closed: false,
            on_battery: false,
            water_cooler_connected: false,
            fan_control_enabled: false,
            freshness: FreshnessMetrics::default(),
            domain_health: BTreeMap::new(),
            thermal_safety: ThermalSafetyState::default(),
            lifecycle: LifecycleState::Starting,
            ownership: OwnershipState::Free,
            arbiter_epoch: 0,
        }
    }
}

mod arc_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::sync::Arc;

    pub fn serialize<S, T>(val: &Arc<T>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        val.as_ref().serialize(serializer)
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Arc<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        T::deserialize(deserializer).map(Arc::new)
    }
}

/// Immutable, atomically published daemon state snapshot (`ArcSwap<StateSnapshot>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateSnapshot {
    /// Monotonic publication revision (distinct from per-domain resource revisions per `C05`).
    pub published_revision: u64,
    #[serde(with = "arc_serde")]
    pub desired: Arc<DesiredState>,
    #[serde(with = "arc_serde")]
    pub applied: Arc<AppliedState>,
    #[serde(with = "arc_serde")]
    pub observed: Arc<ObservedState>,
    pub transition_status: TransitionStatus,
}

impl Default for StateSnapshot {
    fn default() -> Self {
        let mut observed = ObservedState {
            lifecycle: LifecycleState::Starting,
            ownership: OwnershipState::Free,
            ..ObservedState::default()
        };
        for domain in [
            "ec",
            "sysfs_cpu",
            "sysfs_device",
            "nvml",
            "hid_lighting",
            "ble_cooler",
        ] {
            observed
                .domain_health
                .insert(domain.to_string(), HardwareHealth::Unknown);
        }
        Self {
            published_revision: 0,
            desired: Arc::new(DesiredState::default()),
            applied: Arc::new(AppliedState::default()),
            observed: Arc::new(observed),
            transition_status: TransitionStatus::Converged,
        }
    }
}

/// Mutable working view inside `StateStore::commit_transition`.
pub struct StateTransition<'a> {
    pub desired: &'a mut DesiredState,
    pub applied: &'a mut AppliedState,
    pub observed: &'a mut ObservedState,
    pub transition_status: &'a mut TransitionStatus,
}

/// Result of a P4 telemetry `patch_observed` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryPatchOutcome {
    /// Both sensor and managed readback fields were published.
    PublishedFull { published_revision: u64 },
    /// Sample started before a newer `AppliedState` commit; only orthogonal sensors were updated.
    PublishedSensorsOnly { published_revision: u64 },
    /// Sample was cancelled mid-poll and discarded completely.
    DiscardedCancelled,
}

/// Lock-free snapshot publisher backed by `ArcSwap<StateSnapshot>` (`M16.STATE`, `ADR-08`).
pub struct StateStore {
    inner: ArcSwap<StateSnapshot>,
    writer_lock: Mutex<()>,
}

impl Default for StateStore {
    fn default() -> Self {
        Self::new(StateSnapshot::default())
    }
}

impl StateStore {
    /// Creates a new `StateStore` initialized with `initial`.
    #[must_use]
    pub fn new(initial: StateSnapshot) -> Self {
        Self {
            inner: ArcSwap::from_pointee(initial),
            writer_lock: Mutex::new(()),
        }
    }

    /// O(1) lock-free read of the latest immutable `StateSnapshot`.
    #[must_use]
    pub fn snapshot(&self) -> Arc<StateSnapshot> {
        self.inner.load_full()
    }

    /// Atomically mutates `Desired`, `Applied`, `Observed`, and `TransitionStatus` in a single
    /// snapshot publication, returning `(published_revision, snapshot)` for Read-Your-Writes (`C05`).
    pub fn commit_transition<F>(&self, mutate: F) -> (u64, Arc<StateSnapshot>)
    where
        F: FnOnce(&mut StateTransition<'_>),
    {
        let _guard = self.writer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.inner.load_full();
        let mut desired = (*current.desired).clone();
        let mut applied = (*current.applied).clone();
        let mut observed = (*current.observed).clone();
        let mut transition_status = current.transition_status;

        let mut tx = StateTransition {
            desired: &mut desired,
            applied: &mut applied,
            observed: &mut observed,
            transition_status: &mut transition_status,
        };
        mutate(&mut tx);

        let next_rev = current.published_revision.saturating_add(1);
        let next = Arc::new(StateSnapshot {
            published_revision: next_rev,
            desired: Arc::new(desired),
            applied: Arc::new(applied),
            observed: Arc::new(observed),
            transition_status,
        });
        self.inner.store(Arc::clone(&next));
        (next_rev, next)
    }

    /// Publishes a P4 background telemetry sample while protecting write-through managed fields
    /// from stale-read overwrites (`M16 §1.3`, `C05`).
    ///
    /// If `cancelled` is `true`, the partial sample is discarded without updating `ObservedState`.
    /// If `sample_started_at_ns < current.applied.committed_at_ns` or
    /// `sampled_committed_gen < current.applied.committed_gen`, only `patch_sensors` runs and
    /// `patch_managed` is skipped so a stale P4 poll cannot clobber a newer P1/P2 write-through.
    pub fn patch_observed<FS, FM>(
        &self,
        sample_started_at_ns: u64,
        sampled_committed_gen: u64,
        cancelled: bool,
        patch_sensors: FS,
        patch_managed: FM,
    ) -> TelemetryPatchOutcome
    where
        FS: FnOnce(&mut ObservedState),
        FM: FnOnce(&mut ObservedState),
    {
        if cancelled {
            return TelemetryPatchOutcome::DiscardedCancelled;
        }
        let _guard = self.writer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.inner.load_full();
        let mut observed = (*current.observed).clone();

        patch_sensors(&mut observed);

        let is_stale_against_commit = sample_started_at_ns < current.applied.committed_at_ns
            || sampled_committed_gen < current.applied.committed_gen;
        if !is_stale_against_commit {
            patch_managed(&mut observed);
        }

        let next_rev = current.published_revision.saturating_add(1);
        let next = Arc::new(StateSnapshot {
            published_revision: next_rev,
            desired: Arc::clone(&current.desired),
            applied: Arc::clone(&current.applied),
            observed: Arc::new(observed),
            transition_status: current.transition_status,
        });
        self.inner.store(next);

        if is_stale_against_commit {
            TelemetryPatchOutcome::PublishedSensorsOnly {
                published_revision: next_rev,
            }
        } else {
            TelemetryPatchOutcome::PublishedFull {
                published_revision: next_rev,
            }
        }
    }
}
