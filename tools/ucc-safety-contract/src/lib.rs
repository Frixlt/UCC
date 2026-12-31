// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! `ucc-safety-contract`: Epistemically Isolated Independent Safety Contract & 4-Way Oracle
//! (Master Plan §2.6 B6 / Contract C11 / Gate G-ORACLE / Feasibility F09).
//!
//! # Epistemic Isolation (`B6`)
//! This crate has **ZERO** dependencies on `ucc-hardware`, `uwcc-rs`, `ucc-spec-gen`,
//! or `HardwareSpec`. Every [`SafetyInvariant`] carries a mandatory [`SafetySource`]
//! (`PhysicalLimit`, `HilMeasurement`, `BoardviewPinout`, or `PublicSpec` — never
//! `FirmwareDisassembly`) and a non-empty `citation` verified by [`validate_catalog`].
//!
//! # Determinism
//! - `#![forbid(unsafe_code)]`
//! - 0 `HashMap` / `HashSet` (strictly `BTreeMap` / `BTreeSet` via `clippy::disallowed_types`)
//! - Offline-first pure Rust.

pub mod catalog;
pub mod oracle;
mod os_boundary;
pub mod source;
pub mod trace;
pub mod verdict;

pub use catalog::{
    default_ec_write_allowlist, validate_catalog, CatalogValidationError, EcRegisterSafetyRule,
    IndependentSafetyContract, SafetyInvariant, SafetyLimits, DEFAULT_SAFETY_CATALOG,
    INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY, INV_CTRL_COMPENSATION_SAFE_ORDER,
    INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY, INV_CTRL_NO_FALSE_ROLLED_BACK,
    INV_CTRL_OWNERSHIP_FENCING, INV_DBUS_NO_AUTO_ACTIVATION, INV_DBUS_RELEASE_AFTER_TEARDOWN,
    INV_GPU_D3COLD_ACTIVE_ONLY, INV_GPU_D3COLD_DROP_SAFE, INV_GPU_D3COLD_EPOCH_FENCE,
    INV_HW_BATTERY_CHARGE_THRESHOLDS, INV_HW_CPU_TEMP_CEILING, INV_HW_EC_REGISTER_WRITE_SAFETY,
    INV_HW_GPU_TEMP_CEILING, INV_HW_NO_PUMP_V12, INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
    INV_HW_POWER_LIMIT_ENVELOPE, INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
    INV_HW_THERMAL_PHYSICAL_CAUSALITY, INV_SLEEP_NONBLOCKING_HOOK, INV_SLEEP_NO_REQUIRED_BY,
    INV_SLEEP_ORDERED_TEARDOWN, INV_TIME_BOOT_ID_REBOOT_FENCING, INV_TIME_DEADMAN_FAIL_CLOSED,
    INV_TIME_DEADMAN_THERMAL_MARGIN, INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
    INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE, INV_TRACE_COMPLETENESS_NO_GAP,
    INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL, SAFE_HW_003_SW_POLICY_CRITICAL_DUTY_PCT,
    SAFE_HW_003_SW_POLICY_CRITICAL_TEMP_C, SAFE_HW_003_SW_POLICY_EMERGENCY_DUTY_PCT,
    SAFE_HW_003_SW_POLICY_EMERGENCY_TEMP_C,
};
pub use oracle::{bind_origin_proof, trace_observation_digest_sha256, FourWayOracle};
pub use source::{InvariantId, SafetyDomain, SafetySource};
pub use trace::{
    BatteryThresholdObservation, BootLeaseObservation, CompensationOrderObservation,
    ContractTxOutcome, ContractWriteState, DbusActivationObservation, DeadmanBudget,
    DeadmanObservation, DeadmanState, EcWriteObservation, ExtendedOracleObservations,
    GpuD3ColdObservation, HeartbeatSeqObservation, ObservedPumpVoltage, OracleTrace,
    OwnershipEvent, PlantSample, PowerLimitObservation, SleepHookObservation,
    StateConsistencyObservation, SuspendLifecycleObservation, ThermalCausalityConfig, TraceGap,
    TraceGapKind, TraceMetadata, TxAuditRecord,
};
pub use verdict::{
    aggregate_verdicts, InvariantOutcome, OracleOriginProof, OracleReport,
    PartialThermalTraceResult, RunCompletenessSpec, RunVerdictAssessment, Verdict, VerdictScope,
};
