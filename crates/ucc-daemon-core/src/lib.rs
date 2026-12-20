// SPDX-License-Identifier: GPL-3.0-or-later
//! Contract-first daemon core (`M16.CORE`, `M16.STATE`, `M16.ARBITER`, `M16.TRANS`, `M16.LEASES`).
//!
//! Pure, OS- and transport-independent coordinator, state store, lease manager, synchronous
//! Single-Writer hardware arbiter, lifecycle coordinator, Saga transaction engine, 6 leaf
//! domain controllers, typed `ActionExecutor`, and 4-class `EventBus`.

#![forbid(unsafe_code)]

pub mod arbiter;
mod arbiter_queue;
pub mod controllers;
mod controllers_helpers;
pub mod event_bus;
pub mod executor;
mod executor_dispatch;
mod executor_helpers;
mod executor_reconcile;
pub mod idempotency;
mod idempotency_hash;
mod idempotency_sidecar;
pub mod journal;
pub mod journal_guard;
#[cfg(kani)]
mod kani_proofs;
pub mod lease;
mod lease_types;
pub mod lifecycle;
pub mod odm_tdp;
pub mod ports;
pub mod state;
pub mod telemetry;
pub mod thermal_pid;
pub mod tx;

pub use arbiter::{
    ArbiterError, ArbiterLimits, ArbiterPriority, DomainMask, FencingToken, HardwareArbiter,
    HardwareDomain, WorkerRetirementReport,
};
pub use controllers::{
    is_valid_temperature_c, CapabilityRegistry, CoolingController, CpuDomainController,
    DisplayDeviceController, LightingController, PowerThermalController, TelemetrySampleInput,
    TelemetryStore, SENSOR_RECOVERY_MAX_TEMP_C, SENSOR_WATCHDOG_TIMEOUT_NS,
};
pub use executor::{
    ActionExecutor, EdgeEmitError, EventBus, SafetyLatchSnapshot, MAX_IDEMPOTENCY_GLOBAL,
    MAX_IDEMPOTENCY_PER_PRINCIPAL,
};
pub use journal_guard::{ensure_parent_dir_durable, JournalTransactionGuard};
pub use lease::{LeaseError, LeaseManager, LeaseQuotas, LeaseSnapshot};
pub use lifecycle::{
    LifecycleCoordinator, LifecycleError, P0SafetyHardwarePort, P0TriadReport, MAX_P0_TIMEOUT,
    MIN_P0_TIMEOUT,
};
pub use ports::{ActionHardwarePort, UnboundHardwarePort};
pub use state::{
    AppliedDomainStatus, AppliedState, DesiredState, DomainRevisions, EcLiveSnapshot,
    FreshnessMetrics, HardwareHealth, LazyArcMut, Observation, ObservedState, StateSnapshot,
    StateStore, StateTransition, TelemetryPatchOutcome, ThermalSafetyState, TransitionStatus,
};
pub use tx::{
    JournalReplayReport, OdmTdpHardwarePort, OdmTdpStep, PersistOutcome, ProfileTxEngine,
    StepApplyOutcome, StepError, TxExecutionReport, TxJournal, TxRequest, TxStep,
    MAX_JOURNAL_BYTES, TX_JOURNAL_SCHEMA_VERSION,
};
