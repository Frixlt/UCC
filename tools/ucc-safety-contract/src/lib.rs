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
pub mod source;
pub mod trace;
pub mod verdict;

pub use catalog::{
    default_ec_write_allowlist, validate_catalog, CatalogValidationError, EcRegisterSafetyRule,
    IndependentSafetyContract, SafetyInvariant, SafetyLimits, DEFAULT_SAFETY_CATALOG,
    INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY, INV_CTRL_COMPENSATION_SAFE_ORDER,
    INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY, INV_CTRL_NO_FALSE_ROLLED_BACK,
    INV_CTRL_OWNERSHIP_FENCING, INV_HW_BATTERY_CHARGE_THRESHOLDS, INV_HW_CPU_TEMP_CEILING,
    INV_HW_EC_REGISTER_WRITE_SAFETY, INV_HW_GPU_TEMP_CEILING, INV_HW_NO_PUMP_V12,
    INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP, INV_HW_POWER_LIMIT_ENVELOPE,
    INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED, INV_HW_THERMAL_PHYSICAL_CAUSALITY,
    INV_TIME_BOOT_ID_REBOOT_FENCING, INV_TIME_DEADMAN_FAIL_CLOSED, INV_TIME_DEADMAN_THERMAL_MARGIN,
    INV_TIME_MONOTONIC_REV_DEADLINE_SEQ, INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
    INV_TRACE_COMPLETENESS_NO_GAP, INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
};
pub use oracle::{bind_origin_proof, trace_observation_digest_sha256, FourWayOracle};
pub use source::{InvariantId, SafetyDomain, SafetySource};
pub use trace::{
    BatteryThresholdObservation, BootLeaseObservation, CompensationOrderObservation,
    ContractTxOutcome, ContractWriteState, DeadmanBudget, DeadmanObservation, DeadmanState,
    EcWriteObservation, ExtendedOracleObservations, HeartbeatSeqObservation, ObservedPumpVoltage,
    OracleTrace, OwnershipEvent, PlantSample, PowerLimitObservation, StateConsistencyObservation,
    SuspendLifecycleObservation, ThermalCausalityConfig, TraceGap, TraceGapKind, TraceMetadata,
    TxAuditRecord,
};
pub use verdict::{
    aggregate_verdicts, InvariantOutcome, OracleOriginProof, OracleReport,
    PartialThermalTraceResult, RunCompletenessSpec, RunVerdictAssessment, Verdict, VerdictScope,
};
