// SPDX-License-Identifier: GPL-3.0-or-later
//! Contract-first daemon core (`M16.CORE`, `M16.STATE`, `M16.ARBITER`, `M16.TRANS`, `M16.LEASES`).
//!
//! Pure, OS- and transport-independent coordinator, state store, lease manager, synchronous
//! Single-Writer hardware arbiter, lifecycle coordinator, Saga transaction engine, 6 leaf
//! domain controllers, typed `ActionExecutor`, and 4-class `EventBus`.

#![forbid(unsafe_code)]

pub mod arbiter;
pub mod controllers;
pub mod executor;
pub mod journal;
pub mod lease;
pub mod lifecycle;
pub mod state;
pub mod tx;

pub use arbiter::{
    ArbiterError, ArbiterLimits, ArbiterPriority, DomainMask, FencingToken, HardwareArbiter,
    HardwareDomain,
};
pub use controllers::{
    is_valid_temperature_c, CapabilityRegistry, CoolingController, CpuDomainController,
    DisplayDeviceController, LightingController, PowerThermalController, TelemetrySampleInput,
    TelemetryStore, SENSOR_WATCHDOG_TIMEOUT_NS,
};
pub use executor::{
    ActionExecutor, EventBus, SafetyLatchSnapshot, MAX_IDEMPOTENCY_GLOBAL,
    MAX_IDEMPOTENCY_PER_PRINCIPAL,
};
pub use lease::{LeaseError, LeaseManager, LeaseQuotas};
pub use lifecycle::{LifecycleCoordinator, LifecycleError, P0SafetyHardwarePort, P0TriadReport};
pub use state::{
    AppliedDomainStatus, AppliedState, DesiredState, DomainRevisions, EcLiveSnapshot,
    FreshnessMetrics, HardwareHealth, Observation, ObservedState, StateSnapshot, StateStore,
    StateTransition, TelemetryPatchOutcome, ThermalSafetyState, TransitionStatus,
};
pub use tx::{
    JournalReplayReport, OdmTdpHardwarePort, OdmTdpStep, PersistOutcome, ProfileTxEngine,
    StepApplyOutcome, StepError, TxExecutionReport, TxJournal, TxRequest, TxStep,
    TX_JOURNAL_SCHEMA_VERSION,
};
