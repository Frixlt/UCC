// SPDX-License-Identifier: GPL-3.0-or-later
//! `SimExecutionPorts`: deterministic execution ports, hardware register model,
//! CAS compare-write, and durable journal persistence for Mode A (Contracts C01, C02, C04, C05).

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::clock::{OpDeadline, SimClock};
use crate::fault::{FaultEngine, FaultKind, FaultPoint};
use crate::math::canonicalize_f64;

/// Canonical hardware resource key (strictly `Ord` for `BTreeMap`, serialized as canonical string
/// so JSON map keys are deterministic and valid in `serde_json`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceKey {
    FanMode,
    FanDuty(u8),
    Pwup,
    ModeEnable,
    OdmProfile,
    CpuTdp(u8),
    ChargingStart,
    ChargingEnd,
    Custom(String),
}

impl ResourceKey {
    pub fn canonical_label(&self) -> Cow<'static, str> {
        match self {
            Self::FanMode => Cow::Borrowed("fan_mode"),
            Self::FanDuty(0) => Cow::Borrowed("fan_duty_0"),
            Self::FanDuty(1) => Cow::Borrowed("fan_duty_1"),
            Self::FanDuty(2) => Cow::Borrowed("fan_duty_2"),
            Self::FanDuty(3) => Cow::Borrowed("fan_duty_3"),
            Self::FanDuty(4) => Cow::Borrowed("fan_duty_4"),
            Self::FanDuty(5) => Cow::Borrowed("fan_duty_5"),
            Self::FanDuty(6) => Cow::Borrowed("fan_duty_6"),
            Self::FanDuty(7) => Cow::Borrowed("fan_duty_7"),
            Self::FanDuty(idx) => Cow::Owned(format!("fan_duty_{idx}")),
            Self::Pwup => Cow::Borrowed("pwup"),
            Self::ModeEnable => Cow::Borrowed("mode_enable"),
            Self::OdmProfile => Cow::Borrowed("odm_profile"),
            Self::CpuTdp(0) => Cow::Borrowed("cpu_tdp_0"),
            Self::CpuTdp(1) => Cow::Borrowed("cpu_tdp_1"),
            Self::CpuTdp(2) => Cow::Borrowed("cpu_tdp_2"),
            Self::CpuTdp(3) => Cow::Borrowed("cpu_tdp_3"),
            Self::CpuTdp(ch) => Cow::Owned(format!("cpu_tdp_{ch}")),
            Self::ChargingStart => Cow::Borrowed("charging_start"),
            Self::ChargingEnd => Cow::Borrowed("charging_end"),
            Self::Custom(name) => Cow::Owned(format!("custom:{name}")),
        }
    }

    pub fn from_canonical_label(label: &str) -> Result<Self, String> {
        match label {
            "fan_mode" => Ok(Self::FanMode),
            "pwup" => Ok(Self::Pwup),
            "mode_enable" => Ok(Self::ModeEnable),
            "odm_profile" => Ok(Self::OdmProfile),
            "charging_start" => Ok(Self::ChargingStart),
            "charging_end" => Ok(Self::ChargingEnd),
            _ => {
                if let Some(rest) = label.strip_prefix("fan_duty_") {
                    let idx = parse_canonical_u8(rest, "fan_duty index")?;
                    Ok(Self::FanDuty(idx))
                } else if let Some(rest) = label.strip_prefix("cpu_tdp_") {
                    let ch = parse_canonical_u8(rest, "cpu_tdp channel")?;
                    Ok(Self::CpuTdp(ch))
                } else if let Some(rest) = label.strip_prefix("custom:") {
                    Ok(Self::Custom(rest.to_owned()))
                } else {
                    Err(format!("unknown ResourceKey label '{label}'"))
                }
            }
        }
    }
}

fn parse_canonical_u8(rest: &str, kind: &str) -> Result<u8, String> {
    if rest.is_empty()
        || !rest.bytes().all(|b| b.is_ascii_digit())
        || (rest.len() > 1 && rest.starts_with('0'))
    {
        return Err(format!("non-canonical {kind} '{rest}'"));
    }
    rest.parse::<u8>()
        .map_err(|e| format!("invalid {kind} '{rest}': {e}"))
}

impl Serialize for ResourceKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.canonical_label())
    }
}

impl<'de> Deserialize<'de> for ResourceKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ResourceKeyVisitor;
        impl serde::de::Visitor<'_> for ResourceKeyVisitor {
            type Value = ResourceKey;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a canonical ResourceKey string")
            }

            fn visit_str<E>(self, label: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                ResourceKey::from_canonical_label(label).map_err(E::custom)
            }
        }
        deserializer.deserialize_str(ResourceKeyVisitor)
    }
}

/// Typed hardware resource value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ResourceValue {
    Bool(bool),
    Int(i64),
    Text(String),
}

/// Provenance of a hardware write (Contract C04).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum WriteOrigin {
    Initial,
    Normal(u64),
    Compensation(u64),
    EcAutonomous,
    SafeReset,
}

/// Physical domain ownership state (Contract C01/C02).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnershipState {
    Free,
    Claimed(u64),
    Revoking(u64),
    Fenced(u64),
}

/// Daemon lifecycle state (Contract C02).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleState {
    Starting,
    Running,
    Suspending,
    Suspended,
    Resuming,
    ShuttingDown,
    Stopped,
}

/// Authorization token presented on `CommandPort::dispatch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthToken {
    pub principal: String,
    pub owner_generation: u64,
    pub authorized: bool,
}

/// Typed hardware mutation command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectCommand {
    pub tx_id: u64,
    pub resource: ResourceKey,
    pub target_value: ResourceValue,
    pub deadline: OpDeadline,
    pub origin: WriteOrigin,
    pub lane: String,
}

/// Rejection reasons returned by `CommandPort::dispatch` (never `()`).
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum DispatchReject {
    #[error("backpressure on lane '{lane}' (limit={limit})")]
    Backpressure { lane: String, limit: usize },
    #[error("stale owner generation (expected={expected}, actual={actual})")]
    StaleGeneration { expected: u64, actual: u64 },
    #[error("unauthorized command dispatch")]
    Unauthorized,
    #[error("runtime is suspending")]
    Suspending,
    #[error("runtime is resuming")]
    Resuming,
    #[error("runtime is shutting down")]
    RuntimeShuttingDown,
    #[error("dead-man failsafe tripped; unsafe fan/power mutation blocked")]
    DeadmanFailsafe,
}

/// Receipt returned on successful `CommandPort::dispatch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpReceipt {
    pub op_id: u64,
    pub owner_generation: u64,
    pub deadline: OpDeadline,
}

/// Result of cancelling an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CancelOutcome {
    CancelledBeforeStart,
    AlreadyInFlight,
    AlreadyCompleted,
    NotFound,
}

/// Durable persistence outcome (Contract C05).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PersistOutcome {
    NotApplied,
    AppliedDurable,
    AppliedDurabilityUnknown,
}

/// Result of a single hardware execution step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ExecutionOutcome {
    ConfirmedApplied { new_rev: u64 },
    ConfirmedNotApplied { reason: String },
    OutcomeUnknown { reason: String },
}

/// Compare-and-swap compensation outcome (Contract C04 / §2.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CasOutcome {
    /// `live == target_value` → atomically swapped to `baseline_value`.
    Swapped { new_rev: u64 },
    /// `live == baseline_value` → no write needed.
    AlreadyBaseline,
    /// `live != target_value && live != baseline_value` (e.g., EC thermal override).
    Conflict { observed: ResourceValue },
    /// Superseded by a newer transaction (`current_rev != expected_resource_rev`).
    StaleRev { actual_rev: u64 },
    /// Technical read/write failure or timeout during compensation.
    Failed { reason: String, unknown: bool },
}

/// A single simulated hardware resource slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceSlot {
    pub value: ResourceValue,
    pub rev: u64,
    pub last_origin: WriteOrigin,
    /// Whether the resource has a verified atomic CAS primitive or is strictly UCC-owned (C04).
    pub cas_supported: bool,
    pub thermal_override_active: bool,
}

/// Serializable hardware state stored in `WorldSnapshot::hardware_state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardwareState {
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub resources: BTreeMap<ResourceKey, ResourceSlot>,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub cpu_temp_c: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub ambient_temp_c: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub r_th_base: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub c_th: f64,
    pub deadman_tripped: bool,
}

impl HardwareState {
    /// Returns a copy with all floating-point fields canonicalized (`-0.0 -> +0.0`).
    pub fn canonicalized(&self) -> Self {
        Self {
            resources: self.resources.clone(),
            cpu_temp_c: canonicalize_f64(self.cpu_temp_c),
            ambient_temp_c: canonicalize_f64(self.ambient_temp_c),
            r_th_base: canonicalize_f64(self.r_th_base),
            c_th: canonicalize_f64(self.c_th),
            deadman_tripped: self.deadman_tripped,
        }
    }
}

impl Default for HardwareState {
    fn default() -> Self {
        let mut resources = BTreeMap::new();
        let insert_default =
            |map: &mut BTreeMap<ResourceKey, ResourceSlot>, k: ResourceKey, v: ResourceValue| {
                map.insert(
                    k,
                    ResourceSlot {
                        value: v,
                        rev: 0,
                        last_origin: WriteOrigin::Initial,
                        cas_supported: true,
                        thermal_override_active: false,
                    },
                );
            };
        insert_default(
            &mut resources,
            ResourceKey::FanMode,
            ResourceValue::Text("auto".to_owned()),
        );
        insert_default(
            &mut resources,
            ResourceKey::FanDuty(0),
            ResourceValue::Int(30),
        );
        insert_default(
            &mut resources,
            ResourceKey::Pwup,
            ResourceValue::Bool(false),
        );
        insert_default(
            &mut resources,
            ResourceKey::ModeEnable,
            ResourceValue::Bool(false),
        );
        insert_default(
            &mut resources,
            ResourceKey::OdmProfile,
            ResourceValue::Int(0),
        );
        insert_default(
            &mut resources,
            ResourceKey::CpuTdp(0),
            ResourceValue::Int(35),
        );
        insert_default(
            &mut resources,
            ResourceKey::ChargingStart,
            ResourceValue::Int(60),
        );
        insert_default(
            &mut resources,
            ResourceKey::ChargingEnd,
            ResourceValue::Int(80),
        );

        Self {
            resources,
            cpu_temp_c: 45.0,
            ambient_temp_c: 25.0,
            r_th_base: 1.2,
            c_th: 15.0,
            deadman_tripped: false,
        }
    }
}

/// In-flight operation record tracked in `ExecutionState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingOp {
    pub op_id: u64,
    pub command: EffectCommand,
    pub owner_generation: u64,
    pub started: bool,
    pub retired: bool,
}

/// Serializable execution port state stored in `WorldSnapshot::execution_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionState {
    pub lifecycle: LifecycleState,
    pub ownership: OwnershipState,
    pub next_op_id: u64,
    pub max_in_flight: usize,
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub pending_ops: BTreeMap<u64, PendingOp>,
}

/// A durable journal record stored in `PersistenceState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableJournalRecord {
    pub seq: u64,
    pub tx_id: u64,
    pub op_id: u64,
    pub resource: ResourceKey,
    pub boot_id: [u8; 16],
    pub boot_ns: u64,
    pub outcome: PersistOutcome,
    pub torn_tail: bool,
}

/// Serializable persistence state stored in `WorldSnapshot::persistence_state`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistenceState {
    pub records: Vec<DurableJournalRecord>,
    pub journal_corrupted: bool,
    pub enospc_hits: u64,
    pub torn_tail_hits: u64,
}

/// Formal `CommandPort` trait (P0-05 / §2.2).
pub trait CommandPort {
    fn dispatch(
        &mut self,
        cmd: EffectCommand,
        auth: &AuthToken,
    ) -> Result<OpReceipt, DispatchReject>;

    fn cancel(&mut self, op_id: u64) -> CancelOutcome;
}

/// Deterministic simulated execution ports combining hardware state, in-flight ops,
/// and durable journal persistence.
#[derive(Debug, Clone, PartialEq)]
pub struct SimExecutionPorts {
    pub hardware: HardwareState,
    pub execution: ExecutionState,
    pub persistence: PersistenceState,
}

impl Default for SimExecutionPorts {
    fn default() -> Self {
        Self::new(64)
    }
}

impl SimExecutionPorts {
    pub fn new(max_in_flight: usize) -> Self {
        Self {
            hardware: HardwareState::default(),
            execution: ExecutionState {
                lifecycle: LifecycleState::Running,
                ownership: OwnershipState::Claimed(1),
                next_op_id: 1,
                max_in_flight,
                pending_ops: BTreeMap::new(),
            },
            persistence: PersistenceState::default(),
        }
    }

    pub fn current_generation(&self) -> u64 {
        match self.execution.ownership {
            OwnershipState::Claimed(g)
            | OwnershipState::Revoking(g)
            | OwnershipState::Fenced(g) => g,
            OwnershipState::Free => 0,
        }
    }

    pub fn read_resource(&self, key: &ResourceKey) -> Option<&ResourceSlot> {
        self.hardware.resources.get(key)
    }

    /// Applies an autonomous EC override (e.g., thermal protection) directly to hardware.
    pub fn inject_ec_autonomous_write(&mut self, key: &ResourceKey, value: ResourceValue) {
        if let Some(slot) = self.hardware.resources.get_mut(key) {
            slot.value = value;
            slot.rev = slot.rev.saturating_add(1);
            slot.last_origin = WriteOrigin::EcAutonomous;
            slot.thermal_override_active = true;
        } else {
            self.hardware.resources.insert(
                key.clone(),
                ResourceSlot {
                    value,
                    rev: 1,
                    last_origin: WriteOrigin::EcAutonomous,
                    cas_supported: true,
                    thermal_override_active: true,
                },
            );
        }
    }

    /// Synchronously admits and executes an operation without transient `pending_ops` BTree churn
    /// or redundant queued-op re-checks / command cloning.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn dispatch_and_execute(
        &mut self,
        tx_id: u64,
        resource: &ResourceKey,
        target_value: &ResourceValue,
        deadline: OpDeadline,
        origin: WriteOrigin,
        lane: &str,
        auth: &AuthToken,
        clock: &SimClock,
        faults: &mut FaultEngine,
    ) -> Result<(OpReceipt, ExecutionOutcome, PersistOutcome), DispatchReject> {
        let op_id = self.admit_op_id(resource, target_value, lane, auth)?;
        let receipt = OpReceipt {
            op_id,
            owner_generation: auth.owner_generation,
            deadline,
        };
        let (exec_outcome, persist_outcome) = self.execute_admitted_op(
            op_id,
            tx_id,
            resource,
            target_value,
            &deadline,
            origin,
            clock,
            faults,
        );
        Ok((receipt, exec_outcome, persist_outcome))
    }

    fn admit_op_id(
        &mut self,
        resource: &ResourceKey,
        target_value: &ResourceValue,
        lane: &str,
        auth: &AuthToken,
    ) -> Result<u64, DispatchReject> {
        if !auth.authorized {
            return Err(DispatchReject::Unauthorized);
        }
        match self.execution.lifecycle {
            LifecycleState::Suspending | LifecycleState::Suspended => {
                return Err(DispatchReject::Suspending);
            }
            LifecycleState::Resuming => {
                return Err(DispatchReject::Resuming);
            }
            LifecycleState::ShuttingDown | LifecycleState::Stopped => {
                return Err(DispatchReject::RuntimeShuttingDown);
            }
            LifecycleState::Starting | LifecycleState::Running => {}
        }

        let actual_gen = self.current_generation();
        match self.execution.ownership {
            OwnershipState::Claimed(g) if g > 0 && g == auth.owner_generation => {}
            _ => {
                return Err(DispatchReject::StaleGeneration {
                    expected: auth.owner_generation,
                    actual: actual_gen,
                });
            }
        }

        if self.is_blocked_by_deadman(resource, target_value) {
            return Err(DispatchReject::DeadmanFailsafe);
        }

        if self.execution.pending_ops.len() >= self.execution.max_in_flight {
            return Err(DispatchReject::Backpressure {
                lane: lane.to_owned(),
                limit: self.execution.max_in_flight,
            });
        }

        let op_id = self.execution.next_op_id;
        let Some(next_id) = op_id.checked_add(1) else {
            return Err(DispatchReject::Backpressure {
                lane: lane.to_owned(),
                limit: self.execution.max_in_flight,
            });
        };
        if self.execution.pending_ops.contains_key(&op_id) {
            return Err(DispatchReject::Backpressure {
                lane: lane.to_owned(),
                limit: self.execution.max_in_flight,
            });
        }
        self.execution.next_op_id = next_id;
        Ok(op_id)
    }

    fn admit_pending_op(
        &mut self,
        cmd: EffectCommand,
        auth: &AuthToken,
    ) -> Result<PendingOp, DispatchReject> {
        if !auth.authorized {
            return Err(DispatchReject::Unauthorized);
        }
        match self.execution.lifecycle {
            LifecycleState::Suspending | LifecycleState::Suspended => {
                return Err(DispatchReject::Suspending);
            }
            LifecycleState::Resuming => {
                return Err(DispatchReject::Resuming);
            }
            LifecycleState::ShuttingDown | LifecycleState::Stopped => {
                return Err(DispatchReject::RuntimeShuttingDown);
            }
            LifecycleState::Starting | LifecycleState::Running => {}
        }

        let actual_gen = self.current_generation();
        match self.execution.ownership {
            OwnershipState::Claimed(g) if g > 0 && g == auth.owner_generation => {}
            _ => {
                return Err(DispatchReject::StaleGeneration {
                    expected: auth.owner_generation,
                    actual: actual_gen,
                });
            }
        }

        if self.is_blocked_by_deadman(&cmd.resource, &cmd.target_value) {
            return Err(DispatchReject::DeadmanFailsafe);
        }

        if self.execution.pending_ops.len() >= self.execution.max_in_flight {
            return Err(DispatchReject::Backpressure {
                lane: cmd.lane,
                limit: self.execution.max_in_flight,
            });
        }

        let op_id = self.execution.next_op_id;
        let Some(next_id) = op_id.checked_add(1) else {
            return Err(DispatchReject::Backpressure {
                lane: cmd.lane,
                limit: self.execution.max_in_flight,
            });
        };
        if self.execution.pending_ops.contains_key(&op_id) {
            return Err(DispatchReject::Backpressure {
                lane: cmd.lane,
                limit: self.execution.max_in_flight,
            });
        }
        self.execution.next_op_id = next_id;
        Ok(PendingOp {
            op_id,
            command: cmd,
            owner_generation: auth.owner_generation,
            started: false,
            retired: false,
        })
    }

    /// Executes a dispatched operation through all 4 `FaultPoint` boundaries.
    pub fn execute_op(
        &mut self,
        op_id: u64,
        clock: &SimClock,
        faults: &mut FaultEngine,
    ) -> (ExecutionOutcome, PersistOutcome) {
        let Some(op) = self.execution.pending_ops.remove(&op_id) else {
            return (
                ExecutionOutcome::ConfirmedNotApplied {
                    reason: "operation not found or already cancelled".to_owned(),
                },
                PersistOutcome::NotApplied,
            );
        };
        self.execute_pending_op(op, clock, faults)
    }

    fn execute_pending_op(
        &mut self,
        op: PendingOp,
        clock: &SimClock,
        faults: &mut FaultEngine,
    ) -> (ExecutionOutcome, PersistOutcome) {
        if op.retired {
            return (
                ExecutionOutcome::ConfirmedNotApplied {
                    reason: "operation already retired".to_owned(),
                },
                PersistOutcome::NotApplied,
            );
        }
        if op.started {
            return (
                ExecutionOutcome::OutcomeUnknown {
                    reason: "operation already started / in-flight".to_owned(),
                },
                PersistOutcome::NotApplied,
            );
        }
        // Re-verify lifecycle and ownership fencing before executing a queued op (C01/C02).
        if !matches!(
            self.execution.lifecycle,
            LifecycleState::Starting | LifecycleState::Running
        ) {
            return (
                ExecutionOutcome::ConfirmedNotApplied {
                    reason: format!(
                        "lifecycle {:?} no longer permits execution",
                        self.execution.lifecycle
                    ),
                },
                PersistOutcome::NotApplied,
            );
        }
        if !matches!(
            self.execution.ownership,
            OwnershipState::Claimed(g) if g > 0 && g == op.owner_generation
        ) {
            return (
                ExecutionOutcome::ConfirmedNotApplied {
                    reason: format!(
                        "stale or fenced owner generation (op={}, current={:?})",
                        op.owner_generation, self.execution.ownership
                    ),
                },
                PersistOutcome::NotApplied,
            );
        }
        if self.is_blocked_by_deadman(&op.command.resource, &op.command.target_value) {
            return (
                ExecutionOutcome::ConfirmedNotApplied {
                    reason: "dead-man failsafe tripped; unsafe fan/power mutation blocked"
                        .to_owned(),
                },
                PersistOutcome::NotApplied,
            );
        }
        self.execute_admitted_op(
            op.op_id,
            op.command.tx_id,
            &op.command.resource,
            &op.command.target_value,
            &op.command.deadline,
            op.command.origin,
            clock,
            faults,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_admitted_op(
        &mut self,
        op_id: u64,
        tx_id: u64,
        resource: &ResourceKey,
        target_value: &ResourceValue,
        deadline: &OpDeadline,
        origin: WriteOrigin,
        clock: &SimClock,
        faults: &mut FaultEngine,
    ) -> (ExecutionOutcome, PersistOutcome) {
        if matches!(origin, WriteOrigin::Normal(_))
            && self
                .hardware
                .resources
                .get(resource)
                .is_some_and(|slot| slot.thermal_override_active)
        {
            return (
                ExecutionOutcome::ConfirmedNotApplied {
                    reason: "resource locked by active EC thermal override".to_owned(),
                },
                PersistOutcome::NotApplied,
            );
        }
        // Check deadline before start.
        if clock.is_expired(deadline) {
            return (
                ExecutionOutcome::ConfirmedNotApplied {
                    reason: "deadline expired before start".to_owned(),
                },
                PersistOutcome::NotApplied,
            );
        }

        let t_ns = clock.awake_now().as_nanos();
        let res_label = if faults.has_active_rules() {
            Some(resource.canonical_label())
        } else {
            None
        };

        // FaultPoint::BeforeStart
        if let Some(kind) = res_label
            .as_deref()
            .and_then(|lbl| faults.check_fault(lbl, FaultPoint::BeforeStart, t_ns))
        {
            return match kind {
                FaultKind::Timeout => (
                    ExecutionOutcome::ConfirmedNotApplied {
                        reason: "timeout before start (0 hardware writes)".to_owned(),
                    },
                    PersistOutcome::NotApplied,
                ),
                FaultKind::AlreadyInFlight => (
                    ExecutionOutcome::OutcomeUnknown {
                        reason: "already in flight before start".to_owned(),
                    },
                    PersistOutcome::NotApplied,
                ),
                FaultKind::Enospc => {
                    self.persistence.enospc_hits = self.persistence.enospc_hits.saturating_add(1);
                    (
                        ExecutionOutcome::ConfirmedNotApplied {
                            reason: "journal ENOSPC before dispatch start".to_owned(),
                        },
                        PersistOutcome::NotApplied,
                    )
                }
                FaultKind::TornTail => {
                    self.persistence.torn_tail_hits =
                        self.persistence.torn_tail_hits.saturating_add(1);
                    self.persistence.journal_corrupted = true;
                    (
                        ExecutionOutcome::ConfirmedNotApplied {
                            reason: "journal torn tail before start".to_owned(),
                        },
                        PersistOutcome::NotApplied,
                    )
                }
                FaultKind::OutcomeUnknown => (
                    ExecutionOutcome::OutcomeUnknown {
                        reason: "injected OutcomeUnknown before start".to_owned(),
                    },
                    PersistOutcome::NotApplied,
                ),
                FaultKind::EcThermalOverride { override_value } => {
                    self.inject_ec_autonomous_write(resource, ResourceValue::Int(override_value));
                    (
                        ExecutionOutcome::ConfirmedNotApplied {
                            reason: "EC thermal override preempted start".to_owned(),
                        },
                        PersistOutcome::NotApplied,
                    )
                }
            };
        }

        // FaultPoint::AfterStartBeforeEffect
        if let Some(kind) = res_label
            .as_deref()
            .and_then(|lbl| faults.check_fault(lbl, FaultPoint::AfterStartBeforeEffect, t_ns))
        {
            return match kind {
                FaultKind::Timeout => (
                    ExecutionOutcome::OutcomeUnknown {
                        reason: "timeout after start before effect".to_owned(),
                    },
                    PersistOutcome::NotApplied,
                ),
                FaultKind::AlreadyInFlight => (
                    ExecutionOutcome::OutcomeUnknown {
                        reason: "AlreadyInFlight after start".to_owned(),
                    },
                    PersistOutcome::NotApplied,
                ),
                FaultKind::OutcomeUnknown => (
                    ExecutionOutcome::OutcomeUnknown {
                        reason: "injected OutcomeUnknown after start".to_owned(),
                    },
                    PersistOutcome::NotApplied,
                ),
                FaultKind::EcThermalOverride { override_value } => {
                    self.inject_ec_autonomous_write(resource, ResourceValue::Int(override_value));
                    (
                        ExecutionOutcome::OutcomeUnknown {
                            reason: "EC thermal override during in-flight start".to_owned(),
                        },
                        PersistOutcome::NotApplied,
                    )
                }
                FaultKind::Enospc => {
                    self.persistence.enospc_hits = self.persistence.enospc_hits.saturating_add(1);
                    (
                        ExecutionOutcome::OutcomeUnknown {
                            reason: "ENOSPC after start".to_owned(),
                        },
                        PersistOutcome::AppliedDurabilityUnknown,
                    )
                }
                FaultKind::TornTail => {
                    self.persistence.torn_tail_hits =
                        self.persistence.torn_tail_hits.saturating_add(1);
                    self.persistence.journal_corrupted = true;
                    (
                        ExecutionOutcome::OutcomeUnknown {
                            reason: "TornTail after start".to_owned(),
                        },
                        PersistOutcome::AppliedDurabilityUnknown,
                    )
                }
            };
        }

        // Apply hardware effect reusing existing slot buffer where possible.
        let new_rev = if let Some(slot) = self.hardware.resources.get_mut(resource) {
            slot.value.clone_from(target_value);
            slot.rev = slot.rev.saturating_add(1);
            slot.last_origin = origin;
            slot.thermal_override_active = false;
            slot.rev
        } else {
            self.hardware.resources.insert(
                resource.clone(),
                ResourceSlot {
                    value: target_value.clone(),
                    rev: 1,
                    last_origin: origin,
                    cas_supported: true,
                    thermal_override_active: false,
                },
            );
            1
        };

        // FaultPoint::AfterEffectBeforeAck (hardware WAS mutated, ack lost / EC overrode!)
        if let Some(kind) = res_label
            .as_deref()
            .and_then(|lbl| faults.check_fault(lbl, FaultPoint::AfterEffectBeforeAck, t_ns))
        {
            return match kind {
                FaultKind::EcThermalOverride { override_value } => {
                    self.inject_ec_autonomous_write(resource, ResourceValue::Int(override_value));
                    (
                        ExecutionOutcome::OutcomeUnknown {
                            reason: "EC thermal override after hardware effect before ack"
                                .to_owned(),
                        },
                        PersistOutcome::AppliedDurabilityUnknown,
                    )
                }
                FaultKind::Timeout => (
                    ExecutionOutcome::OutcomeUnknown {
                        reason: "timeout after hardware effect before ack".to_owned(),
                    },
                    PersistOutcome::AppliedDurabilityUnknown,
                ),
                FaultKind::AlreadyInFlight => (
                    ExecutionOutcome::OutcomeUnknown {
                        reason: "AlreadyInFlight after effect before ack".to_owned(),
                    },
                    PersistOutcome::AppliedDurabilityUnknown,
                ),
                FaultKind::OutcomeUnknown => (
                    ExecutionOutcome::OutcomeUnknown {
                        reason: "injected OutcomeUnknown after effect before ack".to_owned(),
                    },
                    PersistOutcome::AppliedDurabilityUnknown,
                ),
                FaultKind::Enospc => {
                    self.persistence.enospc_hits = self.persistence.enospc_hits.saturating_add(1);
                    (
                        ExecutionOutcome::OutcomeUnknown {
                            reason: "ENOSPC after effect before ack".to_owned(),
                        },
                        PersistOutcome::AppliedDurabilityUnknown,
                    )
                }
                FaultKind::TornTail => {
                    self.persistence.torn_tail_hits =
                        self.persistence.torn_tail_hits.saturating_add(1);
                    self.persistence.journal_corrupted = true;
                    (
                        ExecutionOutcome::OutcomeUnknown {
                            reason: "TornTail after effect before ack".to_owned(),
                        },
                        PersistOutcome::AppliedDurabilityUnknown,
                    )
                }
            };
        }

        // FaultPoint::AfterAckBeforeDurability (hardware acked, journal fsync/durability fault)
        let boot = clock.boot_now();
        let persist_outcome = if let Some(kind) = res_label
            .as_deref()
            .and_then(|lbl| faults.check_fault(lbl, FaultPoint::AfterAckBeforeDurability, t_ns))
        {
            match kind {
                FaultKind::Enospc => {
                    self.persistence.enospc_hits = self.persistence.enospc_hits.saturating_add(1);
                    PersistOutcome::AppliedDurabilityUnknown
                }
                FaultKind::TornTail => {
                    self.persistence.torn_tail_hits =
                        self.persistence.torn_tail_hits.saturating_add(1);
                    self.persistence.journal_corrupted = true;
                    let next_seq = match self.persistence.records.last() {
                        None => Some(0),
                        Some(r) => r.seq.checked_add(1),
                    };
                    if let Some(seq) = next_seq {
                        if self.persistence.records.len() >= 4_096 {
                            self.persistence.records.remove(0);
                        }
                        self.persistence.records.push(DurableJournalRecord {
                            seq,
                            tx_id,
                            op_id,
                            resource: resource.clone(),
                            boot_id: boot.boot_id,
                            boot_ns: boot.boot_ns,
                            outcome: PersistOutcome::AppliedDurabilityUnknown,
                            torn_tail: true,
                        });
                    }
                    PersistOutcome::AppliedDurabilityUnknown
                }
                FaultKind::EcThermalOverride { override_value } => {
                    self.inject_ec_autonomous_write(resource, ResourceValue::Int(override_value));
                    PersistOutcome::AppliedDurabilityUnknown
                }
                FaultKind::Timeout | FaultKind::AlreadyInFlight | FaultKind::OutcomeUnknown => {
                    PersistOutcome::AppliedDurabilityUnknown
                }
            }
        } else {
            let next_seq = match self.persistence.records.last() {
                None => Some(0),
                Some(r) => r.seq.checked_add(1),
            };
            if let Some(seq) = next_seq {
                if self.persistence.records.len() >= 4_096 {
                    self.persistence.records.remove(0);
                }
                self.persistence.records.push(DurableJournalRecord {
                    seq,
                    tx_id,
                    op_id,
                    resource: resource.clone(),
                    boot_id: boot.boot_id,
                    boot_ns: boot.boot_ns,
                    outcome: PersistOutcome::AppliedDurable,
                    torn_tail: false,
                });
                PersistOutcome::AppliedDurable
            } else {
                self.persistence.journal_corrupted = true;
                PersistOutcome::AppliedDurabilityUnknown
            }
        };

        (
            ExecutionOutcome::ConfirmedApplied { new_rev },
            persist_outcome,
        )
    }

    /// Returns `Some(actual_rev)` if another host transaction (or safe reset) has
    /// superseded `resource` since `expected_resource_rev`, so callers can transition
    /// directly from `ConfirmedApplied | OutcomeUnknown -> Superseded` without
    /// entering `CompensationPending`.
    pub fn superseded_rev(
        &self,
        tx_id: u64,
        resource: &ResourceKey,
        expected_resource_rev: u64,
    ) -> Option<u64> {
        let slot = self.hardware.resources.get(resource)?;
        if slot.rev != expected_resource_rev
            && slot.last_origin != WriteOrigin::EcAutonomous
            && (matches!(
                slot.last_origin,
                WriteOrigin::Normal(other_tx) | WriteOrigin::Compensation(other_tx)
                    if other_tx != tx_id
            ) || slot.last_origin == WriteOrigin::SafeReset)
        {
            return Some(slot.rev);
        }
        None
    }

    /// Performs a CAS compensation write for `resource` (Contract C04 / §2.1):
    /// - Checks `expected_resource_rev` first (unless `last_origin == EcAutonomous`, which is
    ///   an external firmware override and must yield `Conflict`, not `StaleRev`).
    /// - If `live == baseline_value` → `AlreadyBaseline`.
    /// - If `live == target_value` → swaps to `baseline_value` with `WriteOrigin::Compensation(tx_id)`.
    /// - Otherwise (`live != target && live != baseline`) → `Conflict { observed }` with 0 writes!
    pub(crate) fn is_blocked_by_deadman(
        &self,
        resource: &ResourceKey,
        target_value: &ResourceValue,
    ) -> bool {
        if !self.hardware.deadman_tripped {
            return false;
        }
        match resource {
            ResourceKey::FanDuty(_) => true,
            ResourceKey::FanMode => {
                !matches!(target_value, ResourceValue::Text(mode) if mode == "auto")
            }
            ResourceKey::Pwup | ResourceKey::ModeEnable => {
                !matches!(target_value, ResourceValue::Bool(false))
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compare_and_compensate(
        &mut self,
        tx_id: u64,
        resource: &ResourceKey,
        expected_resource_rev: u64,
        target_value: &ResourceValue,
        baseline_value: &ResourceValue,
        clock: &SimClock,
        faults: &mut FaultEngine,
    ) -> CasOutcome {
        self.compare_and_compensate_inner(
            tx_id,
            resource,
            expected_resource_rev,
            target_value,
            baseline_value,
            false,
            clock,
            faults,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compare_and_compensate_with_absence(
        &mut self,
        tx_id: u64,
        resource: &ResourceKey,
        expected_resource_rev: u64,
        target_value: &ResourceValue,
        baseline_value: &ResourceValue,
        was_absent: bool,
        clock: &SimClock,
        faults: &mut FaultEngine,
    ) -> CasOutcome {
        self.compare_and_compensate_inner(
            tx_id,
            resource,
            expected_resource_rev,
            target_value,
            baseline_value,
            was_absent,
            clock,
            faults,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn compare_and_compensate_inner(
        &mut self,
        tx_id: u64,
        resource: &ResourceKey,
        expected_resource_rev: u64,
        target_value: &ResourceValue,
        baseline_value: &ResourceValue,
        was_absent: bool,
        clock: &SimClock,
        faults: &mut FaultEngine,
    ) -> CasOutcome {
        if !was_absent && self.is_blocked_by_deadman(resource, baseline_value) {
            return CasOutcome::Failed {
                reason: "dead-man failsafe tripped; unsafe compensation write blocked".to_owned(),
                unknown: false,
            };
        }
        let t_ns = clock.awake_now().as_nanos();
        let res_label = if faults.has_active_rules() {
            Some(resource.canonical_label())
        } else {
            None
        };

        if let Some(kind) = res_label
            .as_deref()
            .and_then(|lbl| faults.check_fault(lbl, FaultPoint::BeforeStart, t_ns))
        {
            return match kind {
                FaultKind::EcThermalOverride { override_value } => {
                    let obs = ResourceValue::Int(override_value);
                    self.inject_ec_autonomous_write(resource, obs.clone());
                    CasOutcome::Conflict { observed: obs }
                }
                FaultKind::Timeout | FaultKind::OutcomeUnknown | FaultKind::AlreadyInFlight => {
                    CasOutcome::Failed {
                        reason: format!("compensation fault before start: {kind:?}"),
                        unknown: true,
                    }
                }
                FaultKind::Enospc => {
                    self.persistence.enospc_hits = self.persistence.enospc_hits.saturating_add(1);
                    CasOutcome::Failed {
                        reason: format!("compensation persistence fault: {kind:?}"),
                        unknown: false,
                    }
                }
                FaultKind::TornTail => {
                    self.persistence.torn_tail_hits =
                        self.persistence.torn_tail_hits.saturating_add(1);
                    self.persistence.journal_corrupted = true;
                    CasOutcome::Failed {
                        reason: format!("compensation persistence fault: {kind:?}"),
                        unknown: false,
                    }
                }
            };
        }

        let Some(slot) = self.hardware.resources.get(resource) else {
            if was_absent {
                return CasOutcome::AlreadyBaseline;
            }
            return CasOutcome::Failed {
                reason: "resource not found".to_owned(),
                unknown: false,
            };
        };

        // External EC autonomous override yields CompensationConflict (0 compensating writes),
        // including ABA cases where EC wrote either `target_value` or `baseline_value`.
        if slot.thermal_override_active {
            return CasOutcome::Conflict {
                observed: slot.value.clone(),
            };
        }

        // Check if another host transaction superseded this resource.
        if slot.rev != expected_resource_rev && slot.last_origin != WriteOrigin::EcAutonomous {
            // If current value is already baseline and rev matches expected, it's AlreadyBaseline;
            // if a newer Normal tx updated rev, it's StaleRev.
            if matches!(
                slot.last_origin,
                WriteOrigin::Normal(other_tx) | WriteOrigin::Compensation(other_tx)
                    if other_tx != tx_id
            ) || slot.last_origin == WriteOrigin::SafeReset
            {
                return CasOutcome::StaleRev {
                    actual_rev: slot.rev,
                };
            }
        }

        if !slot.cas_supported {
            return CasOutcome::Conflict {
                observed: slot.value.clone(),
            };
        }

        if !was_absent && slot.value == *baseline_value {
            return CasOutcome::AlreadyBaseline;
        }

        if slot.value != *target_value {
            return CasOutcome::Conflict {
                observed: slot.value.clone(),
            };
        }

        // Live == target_value: perform atomic swap to baseline_value.
        if let Some(kind) = res_label
            .as_deref()
            .and_then(|lbl| faults.check_fault(lbl, FaultPoint::AfterStartBeforeEffect, t_ns))
        {
            return match kind {
                FaultKind::EcThermalOverride { override_value } => {
                    let obs = ResourceValue::Int(override_value);
                    self.inject_ec_autonomous_write(resource, obs.clone());
                    CasOutcome::Conflict { observed: obs }
                }
                FaultKind::Enospc => {
                    self.persistence.enospc_hits = self.persistence.enospc_hits.saturating_add(1);
                    CasOutcome::Failed {
                        reason: format!("compensation persistence fault during CAS: {kind:?}"),
                        unknown: false,
                    }
                }
                FaultKind::TornTail => {
                    self.persistence.torn_tail_hits =
                        self.persistence.torn_tail_hits.saturating_add(1);
                    self.persistence.journal_corrupted = true;
                    CasOutcome::Failed {
                        reason: format!("compensation persistence fault during CAS: {kind:?}"),
                        unknown: false,
                    }
                }
                _ => CasOutcome::Failed {
                    reason: format!("compensation fault during CAS: {kind:?}"),
                    unknown: true,
                },
            };
        }

        let new_rev = if was_absent {
            self.hardware.resources.remove(resource);
            0
        } else {
            let Some(entry) = self.hardware.resources.get_mut(resource) else {
                return CasOutcome::Failed {
                    reason: "resource not found".to_owned(),
                    unknown: false,
                };
            };
            entry.value = baseline_value.clone();
            entry.rev = entry.rev.saturating_add(1);
            entry.last_origin = WriteOrigin::Compensation(tx_id);
            entry.thermal_override_active = false;
            entry.rev
        };

        if let Some(kind) = res_label
            .as_deref()
            .and_then(|lbl| faults.check_fault(lbl, FaultPoint::AfterEffectBeforeAck, t_ns))
        {
            match kind {
                FaultKind::EcThermalOverride { override_value } => {
                    let obs = ResourceValue::Int(override_value);
                    self.inject_ec_autonomous_write(resource, obs.clone());
                    return CasOutcome::Conflict { observed: obs };
                }
                FaultKind::Enospc => {
                    self.persistence.enospc_hits = self.persistence.enospc_hits.saturating_add(1);
                }
                FaultKind::TornTail => {
                    self.persistence.torn_tail_hits =
                        self.persistence.torn_tail_hits.saturating_add(1);
                    self.persistence.journal_corrupted = true;
                }
                _ => {}
            }
            return CasOutcome::Failed {
                reason: format!("compensation ack lost: {kind:?}"),
                unknown: true,
            };
        }

        CasOutcome::Swapped { new_rev }
    }

    /// Updates the thermal plant temperature (canonicalized f64).
    pub fn set_cpu_temp(&mut self, temp_c: f64) {
        self.hardware.cpu_temp_c = canonicalize_f64(temp_c);
    }

    /// Returns current effective fan duty percentage (clamped `0..=100`).
    ///
    /// When `ResourceKey::FanMode` is explicitly `"auto"` (e.g. after safe-triad reset),
    /// returns a deterministic safe auto-cooling curve driven by `cpu_temp_c` so restoring
    /// auto mode causally restores cooling even if `FanDuty(0)` was previously `0`.
    pub fn current_fan_duty_pct(&self) -> u8 {
        if self.hardware.deadman_tripped {
            return 100;
        }
        if let Some(mode_slot) = self.hardware.resources.get(&ResourceKey::FanMode) {
            if matches!(&mode_slot.value, ResourceValue::Text(mode) if mode == "auto") {
                let t = self.hardware.cpu_temp_c;
                let auto_duty = if !t.is_finite() || t >= 85.0 {
                    100
                } else if t <= 50.0 {
                    30
                } else {
                    let duty = 30.0 + ((t - 50.0) / 35.0) * 70.0;
                    duty.round().clamp(30.0, 100.0) as u8
                };
                if let Some(fan_slot) = self.hardware.resources.get(&ResourceKey::FanDuty(0)) {
                    if fan_slot.thermal_override_active {
                        if let ResourceValue::Int(v) = fan_slot.value {
                            return auto_duty.max(v.clamp(0, 100) as u8);
                        }
                    }
                }
                return auto_duty;
            }
        }
        match self.hardware.resources.get(&ResourceKey::FanDuty(0)) {
            Some(slot) => match slot.value {
                ResourceValue::Int(v) => v.clamp(0, 100) as u8,
                _ => 30,
            },
            None => 30,
        }
    }
}

impl CommandPort for SimExecutionPorts {
    fn dispatch(
        &mut self,
        cmd: EffectCommand,
        auth: &AuthToken,
    ) -> Result<OpReceipt, DispatchReject> {
        let op = self.admit_pending_op(cmd, auth)?;
        let receipt = OpReceipt {
            op_id: op.op_id,
            owner_generation: op.owner_generation,
            deadline: op.command.deadline,
        };
        self.execution.pending_ops.insert(op.op_id, op);
        Ok(receipt)
    }

    fn cancel(&mut self, op_id: u64) -> CancelOutcome {
        let Some(op) = self.execution.pending_ops.get(&op_id) else {
            return CancelOutcome::NotFound;
        };
        if op.retired {
            return CancelOutcome::AlreadyCompleted;
        }
        if op.started {
            return CancelOutcome::AlreadyInFlight;
        }
        self.execution.pending_ops.remove(&op_id);
        CancelOutcome::CancelledBeforeStart
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_key_from_canonical_label_rejects_non_canonical_u8() {
        for (label, expected) in [
            ("fan_duty_0", ResourceKey::FanDuty(0)),
            ("fan_duty_1", ResourceKey::FanDuty(1)),
            ("fan_duty_255", ResourceKey::FanDuty(255)),
            ("cpu_tdp_0", ResourceKey::CpuTdp(0)),
            ("cpu_tdp_12", ResourceKey::CpuTdp(12)),
            ("cpu_tdp_255", ResourceKey::CpuTdp(255)),
        ] {
            assert_eq!(
                ResourceKey::from_canonical_label(label),
                Ok(expected.clone())
            );
            let quoted = format!("\"{label}\"");
            let parsed: ResourceKey = serde_json::from_str(&quoted).expect("valid canonical key");
            assert_eq!(parsed, expected);
        }

        for bad in [
            "fan_duty_",
            "fan_duty_+0",
            "fan_duty_+1",
            "fan_duty_-1",
            "fan_duty_00",
            "fan_duty_01",
            "fan_duty_000",
            "fan_duty_256",
            "cpu_tdp_",
            "cpu_tdp_+0",
            "cpu_tdp_00",
            "cpu_tdp_01",
            "cpu_tdp_256",
        ] {
            assert!(
                ResourceKey::from_canonical_label(bad).is_err(),
                "must reject non-canonical label '{bad}'"
            );
            let quoted = format!("\"{bad}\"");
            assert!(
                serde_json::from_str::<ResourceKey>(&quoted).is_err(),
                "serde must reject non-canonical label '{bad}'"
            );
        }
    }
}
