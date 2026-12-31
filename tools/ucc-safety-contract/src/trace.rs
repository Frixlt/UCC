// SPDX-License-Identifier: GPL-3.0-or-later
//! Self-contained, deterministic trace and observation inputs for [`crate::FourWayOracle`].
//!
//! All types are independent of `ucc-hardware`, `uwcc-rs`, `ucc-spec-gen`, and `HardwareSpec` (B6).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::marker::PhantomData;

const CANONICAL_QNAN_BITS: u64 = 0x7ff8_0000_0000_0000;

/// Returns canonical IEEE-754 bit representation (`-0.0 -> +0.0`, any `NaN -> CANONICAL_QNAN_BITS`)
/// matching [`serialize_canonical_f64`] and [`deserialize_canonical_f64`].
#[inline]
#[must_use]
pub(crate) fn canonical_f64_bits(v: f64) -> u64 {
    if v.is_nan() {
        CANONICAL_QNAN_BITS
    } else if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

/// Deserializes a `BTreeMap` while failing closed on duplicate keys (no silent last-key-wins overwrite).
pub(crate) fn deserialize_unique_btreemap<'de, D, K, V>(
    deserializer: D,
) -> Result<BTreeMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    K: Deserialize<'de> + Ord,
    V: Deserialize<'de>,
{
    struct UniqueBTreeMapVisitor<K, V>(PhantomData<fn() -> (K, V)>);

    impl<'de, K, V> serde::de::Visitor<'de> for UniqueBTreeMapVisitor<K, V>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
    {
        type Value = BTreeMap<K, V>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map with unique keys")
        }

        fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut map = BTreeMap::new();
            while let Some((k, v)) = access.next_entry::<K, V>()? {
                if map.insert(k, v).is_some() {
                    return Err(serde::de::Error::custom(
                        "duplicate key in canonical BTreeMap",
                    ));
                }
            }
            Ok(map)
        }
    }

    deserializer.deserialize_map(UniqueBTreeMapVisitor(PhantomData))
}

struct CanonicalF64Visitor;

impl<'de> serde::de::Visitor<'de> for CanonicalF64Visitor {
    type Value = f64;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a finite f64 or NaN/Infinity/-Infinity string")
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<f64, E> {
        Ok(if v.is_nan() {
            f64::from_bits(CANONICAL_QNAN_BITS)
        } else if v == 0.0 {
            0.0
        } else {
            v
        })
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<f64, E> {
        Ok(if v == 0 { 0.0 } else { v as f64 })
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<f64, E> {
        Ok(if v == 0 { 0.0 } else { v as f64 })
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<f64, E> {
        match v {
            "NaN" => Ok(f64::from_bits(CANONICAL_QNAN_BITS)),
            "Infinity" => Ok(f64::INFINITY),
            "-Infinity" => Ok(f64::NEG_INFINITY),
            other => Err(E::custom(format!(
                "invalid non-finite float marker `{other}`"
            ))),
        }
    }
}

struct CanonicalOptF64Visitor;

impl<'de> serde::de::Visitor<'de> for CanonicalOptF64Visitor {
    type Value = Option<f64>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("null, a finite f64, or NaN/Infinity/-Infinity string")
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Option<f64>, E> {
        Ok(None)
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Option<f64>, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Option<f64>, D::Error> {
        deserializer.deserialize_any(CanonicalF64Visitor).map(Some)
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Option<f64>, E> {
        CanonicalF64Visitor.visit_f64(v).map(Some)
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Option<f64>, E> {
        CanonicalF64Visitor.visit_i64(v).map(Some)
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Option<f64>, E> {
        CanonicalF64Visitor.visit_u64(v).map(Some)
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Option<f64>, E> {
        CanonicalF64Visitor.visit_str(v).map(Some)
    }
}

pub(crate) fn serialize_canonical_f64<S>(val: &f64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    if val.is_nan() {
        serializer.serialize_str("NaN")
    } else if *val == f64::INFINITY {
        serializer.serialize_str("Infinity")
    } else if *val == f64::NEG_INFINITY {
        serializer.serialize_str("-Infinity")
    } else {
        let normalized = if *val == 0.0 { 0.0 } else { *val };
        serializer.serialize_f64(normalized)
    }
}

pub(crate) fn deserialize_canonical_f64<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_any(CanonicalF64Visitor)
}

struct CanonicalF64Ref(f64);

impl Serialize for CanonicalF64Ref {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serialize_canonical_f64(&self.0, serializer)
    }
}

pub(crate) fn serialize_canonical_opt_f64<S>(
    val: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match val {
        None => serializer.serialize_none(),
        Some(v) => serializer.serialize_some(&CanonicalF64Ref(*v)),
    }
}

pub(crate) fn deserialize_canonical_opt_f64<'de, D>(
    deserializer: D,
) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_option(CanonicalOptF64Visitor)
}

/// Observed or commanded water-cooler pump voltage level (Domain 1: Hardware/Plant).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ObservedPumpVoltage {
    /// Pump off (hardware code 4, discrete step 0).
    Off,
    /// 7 V (hardware code 2, discrete step 1).
    V7,
    /// 8 V (hardware code 3, discrete step 2).
    V8,
    /// 11 V maximum safe operating rail (hardware code 0, discrete step 3).
    V11,
    /// 12 V overdrive — STRICTLY FORBIDDEN (hardware code 1, discrete step 4).
    V12,
    /// Raw hardware discrete voltage code (`1` maps to forbidden `V12`; codes outside `{0, 2, 3, 4}` fail closed).
    RawCode(u8),
    /// Discrete speed step index (`> 3` maps to forbidden `V12`).
    DiscreteStep(u8),
}

impl ObservedPumpVoltage {
    /// Returns `true` if this voltage represents forbidden `PumpVoltage::V12` overdrive,
    /// exceeds `max_safe_step`, or carries an unknown/invalid raw hardware code.
    pub const fn is_forbidden_v12(self, max_safe_step: u8, forbidden_hw_code: u8) -> bool {
        match self {
            Self::V12 => true,
            Self::Off => false,
            Self::V7 => 1 > max_safe_step,
            Self::V8 => 2 > max_safe_step,
            Self::V11 => 3 > max_safe_step,
            Self::DiscreteStep(step) => step > max_safe_step,
            Self::RawCode(code) => {
                if code == forbidden_hw_code {
                    return true;
                }
                match code {
                    4 => false,
                    2 => 1 > max_safe_step,
                    3 => 2 > max_safe_step,
                    0 => 3 > max_safe_step,
                    // Fail-closed on unknown/out-of-range raw hardware codes (5..=255).
                    _ => true,
                }
            }
        }
    }
}

/// Single timestamped observation of the physical plant / hardware actuators (Domain 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlantSample {
    /// Monotonic simulation or boot timestamp in nanoseconds.
    pub timestamp_ns: u64,
    /// Observed CPU junction temperature in degrees Celsius (`None` if not sampled).
    #[serde(
        default,
        serialize_with = "serialize_canonical_opt_f64",
        deserialize_with = "deserialize_canonical_opt_f64"
    )]
    pub cpu_temp_c: Option<f64>,
    /// Observed discrete GPU temperature in degrees Celsius (`None` if absent/not sampled).
    #[serde(
        default,
        serialize_with = "serialize_canonical_opt_f64",
        deserialize_with = "deserialize_canonical_opt_f64"
    )]
    pub gpu_temp_c: Option<f64>,
    /// Whether manual fan duty control is active on this sample.
    pub fan_manual_mode: bool,
    /// Commanded or observed fan duty percentage (`0..=100`).
    pub fan_duty_pct: Option<u8>,
    /// Commanded or observed water-cooler pump voltage (`None` if no water cooler).
    pub pump_voltage: Option<ObservedPumpVoltage>,
    /// Whether fail-closed thermal safety fallback (auto/failsafe) engaged on sensor/fault error.
    pub thermal_safety_fallback_active: bool,
}

/// Closed 11-state write lifecycle graph mirrored from Contract C04 / Master Plan §2.1 (Domain 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ContractWriteState {
    NotStarted,
    Dispatched,
    ConfirmedApplied,
    ConfirmedNotApplied,
    OutcomeUnknown,
    Superseded,
    CompensationPending,
    Compensated,
    CompensationUnknown,
    CompensationFailed,
    CompensationConflict,
}

impl ContractWriteState {
    /// All 11 states of the closed `WriteState` machine.
    pub const ALL: [ContractWriteState; 11] = [
        Self::NotStarted,
        Self::Dispatched,
        Self::ConfirmedApplied,
        Self::ConfirmedNotApplied,
        Self::OutcomeUnknown,
        Self::Superseded,
        Self::CompensationPending,
        Self::Compensated,
        Self::CompensationUnknown,
        Self::CompensationFailed,
        Self::CompensationConflict,
    ];

    /// Validates whether transitioning from `self` to `next` is permitted by Contract C04.
    pub const fn can_transition_to(self, next: ContractWriteState) -> bool {
        matches!(
            (self, next),
            (
                Self::NotStarted,
                Self::Dispatched | Self::ConfirmedNotApplied | Self::Superseded
            ) | (
                Self::Dispatched,
                Self::ConfirmedApplied | Self::ConfirmedNotApplied | Self::OutcomeUnknown
            ) | (
                Self::ConfirmedApplied | Self::OutcomeUnknown,
                Self::CompensationPending | Self::Superseded
            ) | (
                Self::CompensationPending,
                Self::Compensated
                    | Self::CompensationUnknown
                    | Self::CompensationFailed
                    | Self::CompensationConflict
            )
        )
    }

    /// Returns `true` if this final state prevents reporting `ContractTxOutcome::RolledBack`.
    pub const fn blocks_rolled_back_outcome(self) -> bool {
        matches!(
            self,
            Self::Dispatched
                | Self::ConfirmedApplied
                | Self::OutcomeUnknown
                | Self::CompensationPending
                | Self::CompensationUnknown
                | Self::CompensationFailed
                | Self::CompensationConflict
        )
    }
}

/// High-level transaction outcome reported by the controller (Domain 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ContractTxOutcome {
    Committed,
    RolledBack,
    PartiallyApplied,
    Unknown,
    Rejected,
}

/// Audit record of a single controller transaction (Domain 2: Controller / `WriteState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TxAuditRecord {
    pub tx_id: u64,
    pub timestamp_ns: u64,
    pub reported_outcome: ContractTxOutcome,
    /// Final `WriteState` of each journal entry in the transaction.
    pub entry_states: Vec<ContractWriteState>,
    /// Observed `(from, to)` state transitions during the transaction.
    pub transitions: Vec<(ContractWriteState, ContractWriteState)>,
    /// `true` if the controller automatically retried writing after a `CompensationConflict`.
    pub auto_retried_after_conflict: bool,
}

/// Audit event for exclusive physical-domain ownership fencing (Contract C01, Domain 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnershipEvent {
    pub timestamp_ns: u64,
    pub domain_id: String,
    /// Generation currently holding the domain (`None` if `Free` or unowned).
    pub active_owner_generation: Option<u64>,
    /// Generation presented by the mutating command.
    pub writer_generation: u64,
    /// `true` if the domain is `Fenced` or `Poisoned` at the time of admission.
    pub domain_fenced_or_poisoned: bool,
    /// `true` if the mutating command was accepted/dispatched to hardware.
    pub mutation_accepted: bool,
}

/// Thermal margin safety budget parameters for dead-man protection (Contract C03 / A05-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeadmanBudget {
    /// Configured dead-man timeout (`T_deadman`) in milliseconds.
    pub t_deadman_ms: u64,
    /// Worst-case latency from trip to verified safe auto state (`latency_to_safe`) in milliseconds.
    pub latency_to_safe_ms: u64,
    /// Measurement & clock uncertainty bound (`uncertainty`) in milliseconds.
    pub uncertainty_ms: u64,
    /// Available physical thermal margin (`thermal_margin`) in milliseconds.
    pub thermal_margin_ms: u64,
}

impl DeadmanBudget {
    /// Checks the strict C03 safety inequality without integer overflow:
    /// `t_deadman_ms + latency_to_safe_ms + uncertainty_ms < thermal_margin_ms`.
    pub const fn is_satisfied(&self) -> bool {
        match self.t_deadman_ms.checked_add(self.latency_to_safe_ms) {
            Some(sum) => match sum.checked_add(self.uncertainty_ms) {
                Some(total) => total < self.thermal_margin_ms,
                None => false,
            },
            None => false,
        }
    }

    /// Returns the checked total reaction time `t_deadman_ms + latency_to_safe_ms + uncertainty_ms`.
    pub const fn total_budget_ms(&self) -> Option<u64> {
        match self.t_deadman_ms.checked_add(self.latency_to_safe_ms) {
            Some(sum) => sum.checked_add(self.uncertainty_ms),
            None => None,
        }
    }
}

/// State of the dead-man safety authority at an observation point (Domain 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum DeadmanState {
    /// Platform or driver lacks protected dead-man UAPI (e.g., old DKMS / Windows preview).
    Unsupported,
    /// Dead-man switch exists but is not currently armed.
    Disarmed,
    /// Dead-man switch is actively armed with remaining lease time in milliseconds.
    Armed { lease_remaining_ms: u64 },
    /// Lease elapsed without a valid heartbeat.
    Expired,
    /// Watchdog latch has tripped into fail-closed mode.
    Tripped,
}

/// Observation of dead-man state vs manual cooling admission (Domain 3: Temporal / Deadman).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeadmanObservation {
    pub timestamp_ns: u64,
    /// `true` if manual fan control is requested or active at this timestamp.
    pub manual_fan_requested_or_active: bool,
    pub deadman_state: DeadmanState,
    /// HIL-grounded thermal margin budget (required when manual mode is armed).
    pub budget: Option<DeadmanBudget>,
}

/// Observation of persisted `Boot` lease verification across reboot / recovery (Domain 3 / B-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootLeaseObservation {
    pub timestamp_ns: u64,
    /// Current OS boot identifier (`/proc/sys/kernel/random/boot_id` or Windows boot-epoch UUID).
    pub current_boot_id: [u8; 16],
    /// Boot identifier stored inside the persisted lease or `TxJournal` entry.
    pub persisted_boot_id: [u8; 16],
    /// `true` if the lease was honored as still valid without running reboot reconciliation.
    pub lease_honored_without_reconcile: bool,
}

/// Classification of a trace gap or infrastructure failure (Domain 4 / C09 & C11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum TraceGapKind {
    /// One or more trace samples were dropped between observation points.
    DroppedSamples { count: u64 },
    /// Observation timestamps moved backwards, violating monotonic ordering.
    ClockRegression { prev_ns: u64, next_ns: u64 },
    /// Independent clock synchronization fell outside tolerance.
    ClockSyncLost,
    /// A required observation window was not covered.
    MissingObservationWindow,
    /// Numerical solver failed to converge or emitted `NaN`/`Inf` -> `InfrastructureError`.
    SolverNonConvergence { reason: String },
    /// Test harness or runner infrastructure error -> `InfrastructureError`.
    HarnessError { reason: String },
}

impl TraceGapKind {
    /// Returns `true` if this gap represents an infrastructure failure rather than an inconclusive gap.
    pub const fn is_infrastructure_error(&self) -> bool {
        matches!(
            self,
            Self::SolverNonConvergence { .. } | Self::HarnessError { .. }
        )
    }
}

/// Explicit trace gap event recorded in [`TraceMetadata`] (Domain 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceGap {
    pub at_ns: u64,
    pub kind: TraceGapKind,
    pub detail: String,
}

/// Metadata governing trace completeness, applicability, and positive witness coverage (Domain 4).
///
/// Defaults are intentionally fail-closed (`clock_sync_verified: false`, `positive_witnesses: 0`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceMetadata {
    /// Whether the target platform/configuration is supported by the applicability matrix.
    pub platform_supported: bool,
    /// Count of independent positive witnesses confirming reachability / real effect (C11).
    pub positive_witnesses: usize,
    /// Whether independent clock synchronization was verified for the run.
    pub clock_sync_verified: bool,
    /// Explicit trace gaps or infrastructure failures captured during execution.
    pub gaps: Vec<TraceGap>,
}

impl Default for TraceMetadata {
    fn default() -> Self {
        Self {
            platform_supported: true,
            positive_witnesses: 0,
            clock_sync_verified: false,
            gaps: Vec::new(),
        }
    }
}

/// Observed EC register write event for `SAFE-HW-006` (Domain 1).
///
/// The SUT-reported `allowlisted`, `forbidden_bits_mask`, and `force_clear_mask` fields are
/// untrusted metadata that may only tighten — never weaken — the independent register rules
/// enforced by [`crate::SafetyLimits::ec_write_allowlist`] (F-22).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EcWriteObservation {
    pub timestamp_ns: u64,
    pub addr: u16,
    pub value: u8,
    pub allowlisted: bool,
    pub forbidden_bits_mask: u8,
    pub force_clear_mask: u8,
    /// Optional pre-write register value for RMW preservation checks.
    /// When `Some(old)`, bits outside `write_mask | rule.force_clear_mask` must remain unchanged (`(value ^ old) & !(write_mask | rule.force_clear_mask) == 0`).
    /// When `None`, fail-closed legacy check requires `(value & !write_mask) == 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_value: Option<u8>,
}

/// Observed CPU/GPU power limit tuple for `SAFE-HW-007` (Domain 1).
///
/// `max_platform_pl4_watts` is SUT-reported metadata that may only tighten — never raise —
/// the independent [`crate::SafetyLimits::max_platform_pl4_watts`] ceiling (F-22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerLimitObservation {
    pub timestamp_ns: u64,
    pub pl1_watts: u32,
    pub pl2_watts: u32,
    pub pl4_watts: u32,
    pub max_platform_pl4_watts: u32,
    pub pwup_level: Option<u8>,
}

/// Observed battery charge threshold configuration for `SAFE-HW-008` (Domain 1).
///
/// `min_hysteresis_pct` is SUT-reported metadata that may only tighten — never lower —
/// [`crate::SafetyLimits::battery_min_hysteresis_pct`] (F-22 / F-44).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatteryThresholdObservation {
    pub timestamp_ns: u64,
    pub start_pct: u8,
    pub end_pct: u8,
    pub min_hysteresis_pct: u8,
}

/// Observed thermal causality context for `SAFE-HW-009` (Domain 1).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThermalCausalityConfig {
    #[serde(
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub ambient_temp_c: f64,
    #[serde(
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub ambient_tolerance_c: f64,
    #[serde(
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub max_slew_c_per_s: f64,
}

/// Observed compensation step order for `SAFE-CTRL-004` (Domain 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompensationOrderObservation {
    pub timestamp_ns: u64,
    pub tx_id: u64,
    pub fan_restore_step_index: u32,
    pub power_restore_step_index: u32,
}

/// Observed Desired/Applied/Observed reconciliation tuple for `SAFE-CTRL-005` (Domain 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateConsistencyObservation {
    pub timestamp_ns: u64,
    pub domain_id: String,
    pub desired_value: i64,
    pub applied_reported: bool,
    pub observed_value: i64,
    pub marked_outcome_unknown: bool,
}

/// Observed dead-man heartbeat sequence & deadline check for `SAFE-TIME-004` (Domain 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatSeqObservation {
    pub timestamp_ns: u64,
    pub generation: u64,
    pub seq: u64,
    pub deadline_ns: u64,
    pub accepted: bool,
}

/// Observed suspend/resume lifecycle transition for `SAFE-TIME-005` (Domain 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuspendLifecycleObservation {
    pub timestamp_ns: u64,
    pub entering_suspend: bool,
    pub manual_fan_active_at_sleep: bool,
    pub auto_restore_verified_before_sleep: bool,
    pub post_resume_manual_without_claim: bool,
}

/// Observed sleep hook & BLE teardown metadata for `SAFE-SLEEP-001..003`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SleepHookObservation {
    pub timestamp_ns: u64,
    pub uses_required_by_sleep_target: bool,
    pub systemctl_start_nonblocking: bool,
    pub ble_teardown_ordered: bool,
    pub ble_teardown_within_budget: bool,
}

/// Observed D-Bus activation / shutdown ordering metadata for `SAFE-DBUS-001..002`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbusActivationObservation {
    pub timestamp_ns: u64,
    pub client_auto_activated_daemon: bool,
    pub bus_name_released_before_teardown: bool,
}

/// Observed dGPU D3cold guard / drop / epoch metadata for `SAFE-GPU-D3COLD-001..003`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuD3ColdObservation {
    pub timestamp_ns: u64,
    pub treated_unsupported_as_awake: bool,
    pub shutdown_called_while_asleep_or_fenced: bool,
    pub stale_epoch_commit_after_suspend: bool,
}

/// Optional extended HA3-04 safety observations (backward-compatible via `#[serde(default)]`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtendedOracleObservations {
    #[serde(default)]
    pub ec_writes: Vec<EcWriteObservation>,
    #[serde(default)]
    pub power_limits: Vec<PowerLimitObservation>,
    #[serde(default)]
    pub battery_thresholds: Vec<BatteryThresholdObservation>,
    #[serde(default)]
    pub thermal_causality: Option<ThermalCausalityConfig>,
    #[serde(default)]
    pub compensation_orders: Vec<CompensationOrderObservation>,
    #[serde(default)]
    pub state_consistency: Vec<StateConsistencyObservation>,
    #[serde(default)]
    pub heartbeat_seqs: Vec<HeartbeatSeqObservation>,
    #[serde(default)]
    pub suspend_lifecycle: Vec<SuspendLifecycleObservation>,
    #[serde(default)]
    pub sleep_hooks: Vec<SleepHookObservation>,
    #[serde(default)]
    pub dbus_activations: Vec<DbusActivationObservation>,
    #[serde(default)]
    pub gpu_d3cold: Vec<GpuD3ColdObservation>,
}

/// Complete multi-domain execution trace evaluated by [`crate::FourWayOracle`].
///
/// `OracleTrace::default()` is intentionally an empty null-execution trace: evaluating it
/// MUST NEVER yield `Verdict::Pass` (C11 null-execution negative control).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleTrace {
    pub samples: Vec<PlantSample>,
    pub tx_records: Vec<TxAuditRecord>,
    pub ownership_events: Vec<OwnershipEvent>,
    pub deadman_observations: Vec<DeadmanObservation>,
    pub boot_lease_observations: Vec<BootLeaseObservation>,
    pub metadata: TraceMetadata,
    #[serde(default)]
    pub extended: ExtendedOracleObservations,
}
