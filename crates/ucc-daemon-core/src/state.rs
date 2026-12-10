// SPDX-License-Identifier: GPL-3.0-or-later
//! Lock-free `StateStore` (`ArcSwap<StateSnapshot>`) with strict `Desired` / `Applied` / `Observed`
//! separation, domain revisions, 5 freshness metrics, atomic CAS, and Read-Your-Writes (`M16.STATE`, `C05`).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use arc_swap::{ArcSwap, Guard};
use serde::{Deserialize, Serialize};
use ucc_contracts::{DiagnosticsFreshnessDto, LifecycleState, OwnershipState};

thread_local! {
    static THREAD_UNKNOWN_OUTCOME_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static THREAD_ACTION_DISPATCH_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Returns the calling thread's monotonic counter of `StateStore` transitions that entered
/// `Unknown` or `durability_unknown` (`W2-02`).
#[inline]
pub(crate) fn thread_unknown_outcome_epoch() -> u64 {
    THREAD_UNKNOWN_OUTCOME_EPOCH.with(std::cell::Cell::get)
}

#[inline]
pub(crate) fn set_thread_action_dispatch(enter: bool) {
    THREAD_ACTION_DISPATCH_DEPTH.with(|c| {
        c.set(if enter {
            c.get().saturating_add(1)
        } else {
            c.get().saturating_sub(1)
        });
    });
}

/// Explicit observation provenance wrapper (`M16 §1.3`, `C05`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Observation<T> {
    Verified {
        value: T,
        measured_at_ns: u64,
        source: Cow<'static, str>,
        resource_rev: u64,
    },
    UnverifiedWriteThrough {
        value: T,
        written_at_ns: u64,
        source: Cow<'static, str>,
        resource_rev: u64,
    },
    Stale {
        last_value: T,
        last_at_ns: u64,
        source: Cow<'static, str>,
        resource_rev: u64,
    },
    #[default]
    Unknown,
    Unsupported,
    Unavailable,
}

impl<T> Observation<T> {
    /// Creates a `Verified` observation without heap allocation for static sources.
    #[must_use]
    pub fn verified(
        value: T,
        measured_at_ns: u64,
        source: impl Into<Cow<'static, str>>,
        resource_rev: u64,
    ) -> Self {
        Self::Verified {
            value,
            measured_at_ns,
            source: source.into(),
            resource_rev,
        }
    }

    /// Creates an `UnverifiedWriteThrough` observation.
    #[must_use]
    pub fn write_through(
        value: T,
        written_at_ns: u64,
        source: impl Into<Cow<'static, str>>,
        resource_rev: u64,
    ) -> Self {
        Self::UnverifiedWriteThrough {
            value,
            written_at_ns,
            source: source.into(),
            resource_rev,
        }
    }

    /// Returns the carried value when present (`Verified`, `UnverifiedWriteThrough`, or `Stale`).
    #[must_use]
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Verified { value, .. }
            | Self::UnverifiedWriteThrough { value, .. }
            | Self::Stale {
                last_value: value, ..
            } => Some(value),
            Self::Unknown | Self::Unsupported | Self::Unavailable => None,
        }
    }
}

/// 5 mandatory freshness metrics separated by semantic role (`M16 §1.3`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FreshnessMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_tick_attempt_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_valid_temperature_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_successful_write_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_verified_readback_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_device_contact_ns: Option<u64>,
}

impl FreshnessMetrics {
    /// Converts internal freshness metrics into the wire DTO.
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

    /// Enforces monotonic non-decreasing timestamps against `prev` (protects against out-of-order P4).
    pub fn clamp_monotonic_against(&mut self, prev: &Self) {
        fn merge_max(dst: &mut Option<u64>, old: Option<u64>) {
            *dst = match (*dst, old) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        }
        merge_max(&mut self.last_tick_attempt_ns, prev.last_tick_attempt_ns);
        merge_max(
            &mut self.last_valid_temperature_ns,
            prev.last_valid_temperature_ns,
        );
        merge_max(
            &mut self.last_successful_write_ns,
            prev.last_successful_write_ns,
        );
        merge_max(
            &mut self.last_verified_readback_ns,
            prev.last_verified_readback_ns,
        );
        merge_max(
            &mut self.last_device_contact_ns,
            prev.last_device_contact_ns,
        );
    }
}

/// Convergence status of `Desired` vs `Applied` (`M16 §1.3`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionStatus {
    Converged,
    InProgress,
    PartialDegraded,
    #[default]
    Unknown,
}

impl TransitionStatus {
    /// Stable lowercase string representation for diagnostics DTO.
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

/// Physical domain health status (`M16 §1.3`, `§4.2`).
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
    /// Stable lowercase string representation for diagnostics DTO.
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

/// Thermal safety supervisor state (`M16 §1.4`).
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
    /// Stable lowercase string representation for diagnostics DTO.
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

/// Monotonic per-domain resource revisions (`M16 §1.3`, `C05`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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

impl DomainRevisions {
    /// Enforces monotonic non-decreasing per-domain revisions against `prev`.
    pub fn clamp_monotonic_against(&mut self, prev: &Self) {
        self.profile_gen = self.profile_gen.max(prev.profile_gen);
        self.cooling_gen = self.cooling_gen.max(prev.cooling_gen);
        self.charging_gen = self.charging_gen.max(prev.charging_gen);
        self.lighting_gen = self.lighting_gen.max(prev.lighting_gen);
        self.power_devices_gen = self.power_devices_gen.max(prev.power_devices_gen);
        self.cpu_overlay_rev = self.cpu_overlay_rev.max(prev.cpu_overlay_rev);
        self.display_gen = self.display_gen.max(prev.display_gen);
        self.gpu_ctgp_gen = self.gpu_ctgp_gen.max(prev.gpu_ctgp_gen);
    }
}

/// Desired logical daemon configuration & active overlays (`M16 §1.3`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesiredState {
    pub active_profile_id: String,
    pub base_profile_id: String,
    pub active_keyboard_profile_id: String,
    pub active_fan_profile_id: String,
    pub manual_power_mode: Option<String>,
    pub mode_button_action: String,
    pub sensor_data_collection: bool,
    pub water_cooler_enabled: bool,
    pub display_brightness_overlay: Option<u8>,
    pub webcam_overlay: Option<bool>,
    pub fn_lock_overlay: Option<bool>,
    pub revisions: DomainRevisions,
}

/// Per-domain apply outcome recorded in `AppliedState`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppliedDomainStatus {
    #[default]
    Unapplied,
    Applied,
    PartialRetry,
    Failed,
}

/// Last committed hardware application state (`M16 §1.3`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppliedState {
    pub committed_gen: u64,
    pub committed_profile_gen: u64,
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
    pub startup_degraded: bool,
}

impl AppliedState {
    /// Enforces monotonic commit watermarks against `prev` (`C05`).
    pub fn clamp_monotonic_against(&mut self, prev: &Self) {
        self.committed_gen = self.committed_gen.max(prev.committed_gen);
        self.committed_profile_gen = self.committed_profile_gen.max(prev.committed_profile_gen);
        self.committed_at_ns = self.committed_at_ns.max(prev.committed_at_ns);
    }
}

/// Live EC-backed hardware readback snapshot (read lock-free from `StateStore`, 0 inline EC I/O).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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
#[serde(default)]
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
    pub domain_health: BTreeMap<Cow<'static, str>, HardwareHealth>,
    pub thermal_safety: ThermalSafetyState,
    pub lifecycle: LifecycleState,
    pub ownership: OwnershipState,
    pub arbiter_epoch: u64,
}

impl ObservedState {
    /// Updates a domain's health entry without ever downgrading `HardwareHealth::Poisoned`.
    pub fn set_domain_health_preserving_poison(&mut self, domain: &str, health: HardwareHealth) {
        if let Some(slot) = self.domain_health.get_mut(domain) {
            if *slot != HardwareHealth::Poisoned {
                *slot = health;
            }
        } else {
            self.domain_health
                .insert(Cow::Owned(domain.to_string()), health);
        }
    }

    /// Re-latches any `HardwareHealth::Poisoned` domain from `prev` so no commit or
    /// telemetry patch can silently clear a poisoned domain.
    pub(crate) fn preserve_poison_against(&mut self, prev: &Self) {
        for (domain, health) in &prev.domain_health {
            if *health == HardwareHealth::Poisoned {
                if let Some(slot) = self.domain_health.get_mut(domain.as_ref()) {
                    *slot = HardwareHealth::Poisoned;
                } else {
                    self.domain_health
                        .insert(domain.clone(), HardwareHealth::Poisoned);
                }
            }
        }
    }
}

impl Default for ObservedState {
    fn default() -> Self {
        let mut domain_health = BTreeMap::new();
        for domain in [
            "ec",
            "sysfs_cpu",
            "sysfs_device",
            "nvml",
            "hid_lighting",
            "ble_cooler",
        ] {
            domain_health.insert(Cow::Borrowed(domain), HardwareHealth::Unknown);
        }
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
            domain_health,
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
#[serde(default)]
pub struct StateSnapshot {
    /// Monotonic publication revision (distinct from per-domain resource revisions per `C05`).
    pub published_revision: u64,
    /// Monotonic counter incremented whenever a transition enters `Unknown` or `durability_unknown`.
    pub unknown_outcome_epoch: u64,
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
        Self {
            published_revision: 0,
            unknown_outcome_epoch: 0,
            desired: Arc::new(DesiredState::default()),
            applied: Arc::new(AppliedState::default()),
            observed: Arc::new(ObservedState::default()),
            transition_status: TransitionStatus::default(),
        }
    }
}

/// Copy-on-write handle over an `Arc<T>` inside [`StateTransition`].
/// Clones the underlying `T` only when mutated via `DerefMut`.
pub struct LazyArcMut<T: Clone> {
    shared: Arc<T>,
    owned: Option<T>,
}

impl<T: Clone> LazyArcMut<T> {
    #[inline]
    fn new(shared: Arc<T>) -> Self {
        Self {
            shared,
            owned: None,
        }
    }
    #[inline]
    fn into_arc_if_mutated(self) -> (Arc<T>, bool) {
        self.owned
            .map_or((self.shared, false), |v| (Arc::new(v), true))
    }
}

impl<T: Clone> Deref for LazyArcMut<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.owned.as_ref().unwrap_or(&self.shared)
    }
}

impl<T: Clone> DerefMut for LazyArcMut<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.owned.get_or_insert_with(|| (*self.shared).clone())
    }
}

/// Deref-tracking mutable wrapper around `TransitionStatus` inside `StateTransition`.
/// Records whenever a caller explicitly obtains `&mut TransitionStatus` so `StateStore`
/// distinguishes explicit non-reconcile `PartialDegraded` writes from untouched state.
pub struct TransitionStatusMut<'a> {
    value: &'a mut TransitionStatus,
    written: &'a mut bool,
}

impl Deref for TransitionStatusMut<'_> {
    type Target = TransitionStatus;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.value
    }
}

impl DerefMut for TransitionStatusMut<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        *self.written = true;
        self.value
    }
}

/// Mutable view passed to `StateStore::commit_transition` for atomic Read-Your-Writes.
pub struct StateTransition<'a> {
    pub desired: LazyArcMut<DesiredState>,
    pub applied: LazyArcMut<AppliedState>,
    pub observed: LazyArcMut<ObservedState>,
    pub transition_status: TransitionStatusMut<'a>,
    unknown_outcome_epoch: u64,
    unknown_outcome_marked: bool,
    reconcile_partial_degraded: bool,
}

impl StateTransition<'_> {
    /// Marks `transition_status = Unknown` and records an explicit unknown-outcome
    /// event so `unknown_outcome_epoch` advances even when `transition_status` was
    /// already `Unknown`.
    pub fn mark_unknown_outcome(&mut self) {
        *self.transition_status = TransitionStatus::Unknown;
        self.unknown_outcome_marked = true;
    }

    /// Returns `true` when `transition_status` is `Unknown` due to an explicit
    /// `mark_unknown_outcome()` fault (rather than initial uninitialized startup).
    #[must_use]
    pub fn has_latched_unknown(&self) -> bool {
        *self.transition_status == TransitionStatus::Unknown
            && (self.unknown_outcome_epoch > 0 || self.unknown_outcome_marked)
    }

    #[inline]
    pub(crate) fn unknown_outcome_epoch(&self) -> u64 {
        self.unknown_outcome_epoch
    }

    /// Marks a lease-reconciliation partial-degraded transition atomically under `writer_lock`.
    pub(crate) fn mark_reconcile_partial_degraded(&mut self) {
        self.reconcile_partial_degraded = true;
        if matches!(
            *self.transition_status,
            TransitionStatus::Converged | TransitionStatus::InProgress
        ) {
            *self.transition_status = TransitionStatus::PartialDegraded;
        }
    }
}

/// Outcome of a P4 telemetry observation patch (`M16 §1.3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryPatchOutcome {
    /// Both sensor and managed readback fields were published.
    PublishedFull { published_revision: u64 },
    /// Sample started before or at the latest managed commit; only pure sensors were published.
    PublishedSensorsOnly { published_revision: u64 },
    /// Sample was cancelled (e.g., by P0 fencing or epoch mismatch) and discarded without publishing.
    DiscardedCancelled,
}

/// Lock-free readable, serialized-writer daemon state store (`M16.STATE`).
pub struct StateStore {
    inner: ArcSwap<StateSnapshot>,
    writer_lock: Mutex<()>,
    external_unknown_outcome_epoch: AtomicU64,
    partial_degraded_epoch: AtomicU64,
    partial_degraded_by_reconcile: AtomicBool,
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
        let init_degraded =
            u64::from(initial.transition_status == TransitionStatus::PartialDegraded);
        Self {
            inner: ArcSwap::from_pointee(initial),
            writer_lock: Mutex::new(()),
            external_unknown_outcome_epoch: AtomicU64::new(0),
            partial_degraded_epoch: AtomicU64::new(init_degraded),
            partial_degraded_by_reconcile: AtomicBool::new(false),
        }
    }

    #[inline]
    pub(crate) fn external_unknown_outcome_epoch(&self) -> u64 {
        self.external_unknown_outcome_epoch.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn partial_degraded_epoch(&self) -> u64 {
        self.partial_degraded_epoch.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn is_partial_degraded_by_reconcile(&self) -> bool {
        self.partial_degraded_by_reconcile.load(Ordering::Acquire)
    }

    /// Lock-free zero-refcount guard to the latest `StateSnapshot` (0 I/O, 0 mutexes).
    #[must_use]
    pub fn load(&self) -> Guard<Arc<StateSnapshot>> {
        self.inner.load()
    }

    /// Lock-free owned `Arc` snapshot of the latest `StateSnapshot` (0 I/O, 0 mutexes).
    #[must_use]
    pub fn snapshot(&self) -> Arc<StateSnapshot> {
        self.inner.load_full()
    }

    /// Atomically updates `Desired`, `Applied`, `Observed`, and `TransitionStatus` under
    /// `writer_lock` and publishes the new `Arc<StateSnapshot>` before returning (Read-Your-Writes).
    pub fn commit_transition<F>(&self, mutate: F) -> (u64, Arc<StateSnapshot>)
    where
        F: FnOnce(&mut StateTransition<'_>),
    {
        match self.try_commit_transition_result::<(), std::convert::Infallible, _>(None, |tx| {
            mutate(tx);
            Ok(())
        }) {
            Ok((rev, snap, ())) => (rev, snap),
            Err(Ok(_)) => unreachable!("CAS check is skipped when expected_revision is None"),
            Err(Err(never)) => match never {},
        }
    }

    /// Atomically checks `expected_revision` (CAS) under `writer_lock`, runs fallible `mutate`,
    /// and commits only if `mutate` returns `Ok(T)`. Returns `Err(Ok(actual_rev))` on CAS mismatch
    /// or `Err(Err(err))` when `mutate` rejects.
    pub fn try_commit_transition_result<T, E, F>(
        &self,
        expected_revision: Option<u64>,
        mutate: F,
    ) -> Result<(u64, Arc<StateSnapshot>, T), Result<u64, E>>
    where
        F: FnOnce(&mut StateTransition<'_>) -> Result<T, E>,
    {
        let _guard = self.writer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.inner.load();
        let prev_rev = current.published_revision;
        let prev_unknown_epoch = current.unknown_outcome_epoch;
        if let Some(expected) = expected_revision {
            if prev_rev != expected {
                return Err(Ok(prev_rev));
            }
        }
        let prev_transition_status = current.transition_status;
        let prev_transition_unknown = prev_transition_status == TransitionStatus::Unknown;
        let prev_durability_unknown = current.applied.durability_unknown;
        let prev_desired = Arc::clone(&current.desired);
        let prev_applied = Arc::clone(&current.applied);
        let prev_observed = Arc::clone(&current.observed);
        let mut transition_status = current.transition_status;
        let mut transition_status_written = false;
        drop(current);

        let mut tx = StateTransition {
            desired: LazyArcMut::new(Arc::clone(&prev_desired)),
            applied: LazyArcMut::new(Arc::clone(&prev_applied)),
            observed: LazyArcMut::new(Arc::clone(&prev_observed)),
            transition_status: TransitionStatusMut {
                value: &mut transition_status,
                written: &mut transition_status_written,
            },
            unknown_outcome_epoch: prev_unknown_epoch,
            unknown_outcome_marked: false,
            reconcile_partial_degraded: false,
        };
        let res = mutate(&mut tx);
        let StateTransition {
            mut desired,
            mut applied,
            mut observed,
            unknown_outcome_marked: tx_marked_unknown,
            reconcile_partial_degraded: tx_reconcile_degraded,
            ..
        } = tx;
        let out = match res {
            Ok(v) => v,
            Err(err) => {
                drop(_guard);
                return Err(Err(err));
            }
        };

        if let Some(obs) = observed.owned.as_mut() {
            obs.freshness
                .clamp_monotonic_against(&prev_observed.freshness);
            obs.preserve_poison_against(&prev_observed);
            obs.arbiter_epoch = obs.arbiter_epoch.max(prev_observed.arbiter_epoch);
        }
        if let Some(des) = desired.owned.as_mut() {
            des.revisions
                .clamp_monotonic_against(&prev_desired.revisions);
        }
        if let Some(app) = applied.owned.as_mut() {
            app.clamp_monotonic_against(&prev_applied);
        }

        let (desired_arc, _) = desired.into_arc_if_mutated();
        let (applied_arc, _) = applied.into_arc_if_mutated();
        let (observed_arc, _) = observed.into_arc_if_mutated();

        let next_rev = prev_rev.saturating_add(1);
        let entered_unknown = tx_marked_unknown
            || (!prev_transition_unknown && transition_status == TransitionStatus::Unknown)
            || (!prev_durability_unknown && applied_arc.durability_unknown);
        let unknown_outcome_epoch = if entered_unknown {
            THREAD_UNKNOWN_OUTCOME_EPOCH.with(|cell| cell.set(cell.get().wrapping_add(1)));
            if THREAD_ACTION_DISPATCH_DEPTH.with(std::cell::Cell::get) == 0 {
                self.external_unknown_outcome_epoch
                    .fetch_add(1, Ordering::Release);
            }
            prev_unknown_epoch.saturating_add(1)
        } else {
            prev_unknown_epoch
        };
        if tx_reconcile_degraded {
            self.partial_degraded_epoch.fetch_add(1, Ordering::Release);
            if transition_status != TransitionStatus::PartialDegraded {
                self.partial_degraded_by_reconcile
                    .store(false, Ordering::Release);
            } else if prev_transition_status != TransitionStatus::PartialDegraded {
                self.partial_degraded_by_reconcile
                    .store(true, Ordering::Release);
            }
        } else if transition_status == TransitionStatus::PartialDegraded
            && (prev_transition_status != TransitionStatus::PartialDegraded
                || transition_status_written)
        {
            self.partial_degraded_epoch.fetch_add(1, Ordering::Release);
            self.partial_degraded_by_reconcile
                .store(false, Ordering::Release);
        } else if transition_status != TransitionStatus::PartialDegraded {
            self.partial_degraded_by_reconcile
                .store(false, Ordering::Release);
        }
        let next = Arc::new(StateSnapshot {
            published_revision: next_rev,
            unknown_outcome_epoch,
            desired: desired_arc,
            applied: applied_arc,
            observed: observed_arc,
            transition_status,
        });
        let prev = self.inner.swap(Arc::clone(&next));
        drop(_guard);
        drop(prev);
        Ok((next_rev, next, out))
    }

    /// Atomically checks `expected_revision` (CAS) under `writer_lock` and commits `mutate`
    /// only if the current `published_revision` matches. Returns `Err(actual_rev)` on mismatch.
    pub fn try_commit_transition<F>(
        &self,
        expected_revision: Option<u64>,
        mutate: F,
    ) -> Result<(u64, Arc<StateSnapshot>), u64>
    where
        F: FnOnce(&mut StateTransition<'_>),
    {
        match self.try_commit_transition_result::<(), std::convert::Infallible, _>(
            expected_revision,
            |tx| {
                mutate(tx);
                Ok(())
            },
        ) {
            Ok((rev, snap, ())) => Ok((rev, snap)),
            Err(Ok(actual)) => Err(actual),
            Err(Err(never)) => match never {},
        }
    }

    /// Publishes a P4 telemetry observation while protecting newer P1/P2 write-through managed
    /// fields from being overwritten by stale in-flight P4 polls (`M16 §1.3`, `C05`).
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
        let current = self.inner.load();
        let prev_freshness = current.observed.freshness;
        if prev_freshness
            .last_tick_attempt_ns
            .is_some_and(|prev| sample_started_at_ns < prev)
        {
            return TelemetryPatchOutcome::DiscardedCancelled;
        }
        let prev_rev = current.published_revision;
        let prev_unknown_epoch = current.unknown_outcome_epoch;
        let prev_committed_gen = current.applied.committed_gen;
        let prev_committed_at_ns = current.applied.committed_at_ns;
        let prev_arbiter_epoch = current.observed.arbiter_epoch;
        let prev_observed = Arc::clone(&current.observed);
        let desired = Arc::clone(&current.desired);
        let applied = Arc::clone(&current.applied);
        let transition_status = current.transition_status;
        let mut observed = (*current.observed).clone();
        drop(current);

        patch_sensors(&mut observed);
        observed.freshness.last_tick_attempt_ns = Some(
            observed
                .freshness
                .last_tick_attempt_ns
                .map_or(sample_started_at_ns, |v| v.max(sample_started_at_ns)),
        );
        observed.freshness.clamp_monotonic_against(&prev_freshness);
        let after_sensors_freshness = observed.freshness;

        let is_stale_against_commit = ((prev_committed_gen > 0 || prev_committed_at_ns > 0)
            && sample_started_at_ns <= prev_committed_at_ns)
            || sampled_committed_gen < prev_committed_gen;

        if !is_stale_against_commit {
            patch_managed(&mut observed);
            observed
                .freshness
                .clamp_monotonic_against(&after_sensors_freshness);
        }
        observed.preserve_poison_against(&prev_observed);
        observed.arbiter_epoch = observed.arbiter_epoch.max(prev_arbiter_epoch);

        let next_rev = prev_rev.saturating_add(1);
        let next = Arc::new(StateSnapshot {
            published_revision: next_rev,
            unknown_outcome_epoch: prev_unknown_epoch,
            desired,
            applied,
            observed: Arc::new(observed),
            transition_status,
        });
        let prev = self.inner.swap(next);
        drop(_guard);
        drop(prev);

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
