// SPDX-License-Identifier: GPL-3.0-or-later
//! M16 `ProfileTxController` and `FanSafetyController` pure FSMs over `WriteState`
//! (Contracts C01, C02, C04, §2.1, §2.2).
//!
//! Features:
//! - Closed 11-state `WriteState` FSM.
//! - LIFO compensation with domain safety ordering (fan auto before PWUP off) and CAS check
//!   producing `CompensationConflict` on external EC override (0 compensating writes).
//! - 3 explicit exit paths from `Degraded { mode_reapply_pending: true }` without fighting EC.
//! - `PrepareForSleep` + `Resume Reconciliation` lifecycle transitions.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::clock::{OpDeadline, SimClock};
use crate::fault::FaultEngine;
use crate::ports::{
    AuthToken, CancelOutcome, CasOutcome, CommandPort, ExecutionOutcome, LifecycleState,
    OwnershipState, PersistOutcome, ResourceKey, ResourceValue, SimExecutionPorts, WriteOrigin,
};

/// Closed 11-state `WriteState` FSM (Master Plan §2.1 / Contract C04).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WriteState {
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

/// A single journaled write entry in a profile transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalEntry {
    pub op_id: u64,
    pub resource: ResourceKey,
    pub expected_resource_rev: u64,
    pub baseline_value: ResourceValue,
    pub target_value: ResourceValue,
    pub state: WriteState,
}

/// Overall outcome of a `ProfileTxController` transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxOutcome {
    Committed,
    RolledBack,
    PartiallyApplied,
    Unknown,
    Rejected,
}

/// Diagnostics emitted by a transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum TxDiagnostic {
    CompensationConflict {
        resource: ResourceKey,
        observed: ResourceValue,
    },
    CompensationFailed {
        resource: ResourceKey,
        reason: String,
    },
    CompensationUnknown {
        resource: ResourceKey,
        reason: String,
    },
    Superseded {
        resource: ResourceKey,
        actual_rev: u64,
    },
    OutcomeUnknown {
        resource: ResourceKey,
        reason: String,
    },
    DispatchRejected {
        resource: ResourceKey,
        reason: String,
    },
}

/// Controller health state (Master Plan §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ControllerHealth {
    Healthy,
    Degraded {
        mode_reapply_pending: bool,
        has_compensation_conflict: bool,
    },
    Poisoned,
}

/// The 3 explicit exit paths from `Degraded` (§2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DegradedExitPath {
    Reconcile,
    ResumeVerify,
    AbortResetToSafeAuto,
}

/// Thermal safety state for `FanSafetyController` (Contract C02).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThermalSafetyState {
    AutoVerified,
    ManualArmed,
    SafetyPending,
    FailsafeVerified,
    Unknown,
}

/// Input step for a profile transaction plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileTxStep {
    pub resource: ResourceKey,
    pub target_value: ResourceValue,
}

/// Complete report returned by `ProfileTxController::execute_tx`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileTxReport {
    pub tx_id: u64,
    pub outcome: TxOutcome,
    pub entries: Vec<JournalEntry>,
    pub diagnostics: Vec<TxDiagnostic>,
}

/// Summary of `PrepareForSleep` execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SleepPrepareReport {
    pub cancelled_not_started: usize,
    pub unresolved_in_flight: usize,
    pub lifecycle: LifecycleState,
    pub ownership: OwnershipState,
}

/// Summary of `ResumeReconciliation` execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeReconcileReport {
    pub expired_boot_leases: usize,
    pub readback_resources: usize,
    pub new_generation: u64,
    pub lifecycle: LifecycleState,
    pub ownership: OwnershipState,
    pub thermal_state: ThermalSafetyState,
}

/// Serializable state of M16 controllers stored in `WorldSnapshot::controller_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerState {
    pub next_tx_id: u64,
    pub health: ControllerHealth,
    pub thermal_state: ThermalSafetyState,
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub desired_state: BTreeMap<ResourceKey, ResourceValue>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub drifted_resources: std::collections::BTreeSet<ResourceKey>,
    pub last_tx_entries: Vec<JournalEntry>,
    pub last_tx_outcome: Option<TxOutcome>,
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub active_boot_leases: BTreeMap<String, OpDeadline>,
    pub sleep_count: u64,
    pub resume_count: u64,
}

impl Default for ControllerState {
    fn default() -> Self {
        Self {
            next_tx_id: 1,
            health: ControllerHealth::Healthy,
            thermal_state: ThermalSafetyState::AutoVerified,
            desired_state: BTreeMap::new(),
            drifted_resources: std::collections::BTreeSet::new(),
            last_tx_entries: Vec::new(),
            last_tx_outcome: None,
            active_boot_leases: BTreeMap::new(),
            sleep_count: 0,
            resume_count: 0,
        }
    }
}

/// Pure M16 `ProfileTxController` FSM over `WriteState`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProfileTxController {
    pub state: ControllerState,
}

impl ProfileTxController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_state(state: ControllerState) -> Self {
        Self { state }
    }

    /// Executes a multi-step profile transaction with strict `WriteState` tracking
    /// and LIFO + safety-ordered CAS compensation on failure/unknown.
    pub fn execute_tx(
        &mut self,
        steps: &[ProfileTxStep],
        auth: &AuthToken,
        deadline: OpDeadline,
        ports: &mut SimExecutionPorts,
        clock: &SimClock,
        faults: &mut FaultEngine,
    ) -> ProfileTxReport {
        let tx_id = self.state.next_tx_id;
        let Some(next_tx_id) = tx_id.checked_add(1) else {
            self.state.last_tx_entries.clear();
            self.state.last_tx_outcome = Some(TxOutcome::Rejected);
            return ProfileTxReport {
                tx_id,
                outcome: TxOutcome::Rejected,
                entries: Vec::new(),
                diagnostics: vec![TxDiagnostic::DispatchRejected {
                    resource: ResourceKey::FanMode,
                    reason: "transaction id sequence exhausted at u64::MAX".to_owned(),
                }],
            };
        };
        self.state.next_tx_id = next_tx_id;

        if self.state.health == ControllerHealth::Poisoned {
            self.state.last_tx_entries.clear();
            self.state.last_tx_outcome = Some(TxOutcome::Rejected);
            return ProfileTxReport {
                tx_id,
                outcome: TxOutcome::Rejected,
                entries: Vec::new(),
                diagnostics: vec![TxDiagnostic::DispatchRejected {
                    resource: ResourceKey::FanMode,
                    reason: "controller is poisoned; rejecting transaction".to_owned(),
                }],
            };
        }

        if steps.is_empty() {
            let mut diagnostics = Vec::new();
            if !auth.authorized {
                diagnostics.push(TxDiagnostic::DispatchRejected {
                    resource: ResourceKey::FanMode,
                    reason: "unauthorized empty transaction".to_owned(),
                });
            } else if !matches!(
                ports.execution.lifecycle,
                LifecycleState::Starting | LifecycleState::Running
            ) {
                diagnostics.push(TxDiagnostic::DispatchRejected {
                    resource: ResourceKey::FanMode,
                    reason: format!(
                        "lifecycle {:?} rejects empty transaction",
                        ports.execution.lifecycle
                    ),
                });
            } else if !matches!(
                ports.execution.ownership,
                OwnershipState::Claimed(g) if g > 0 && g == auth.owner_generation
            ) {
                diagnostics.push(TxDiagnostic::DispatchRejected {
                    resource: ResourceKey::FanMode,
                    reason: format!(
                        "stale or fenced owner generation (auth={}, current={:?})",
                        auth.owner_generation, ports.execution.ownership
                    ),
                });
            } else if clock.is_expired(&deadline) {
                diagnostics.push(TxDiagnostic::DispatchRejected {
                    resource: ResourceKey::FanMode,
                    reason: "deadline expired before empty transaction".to_owned(),
                });
            } else {
                diagnostics.push(TxDiagnostic::DispatchRejected {
                    resource: ResourceKey::FanMode,
                    reason: "empty transaction plan rejected (SAFE-CTRL-001)".to_owned(),
                });
            }
            self.state.last_tx_entries.clear();
            self.state.last_tx_outcome = Some(TxOutcome::Rejected);
            return ProfileTxReport {
                tx_id,
                outcome: TxOutcome::Rejected,
                entries: Vec::new(),
                diagnostics,
            };
        }

        // Enforce bounded transaction size matching WorldSnapshot::validate_complete() (R6-R2-P3-1).
        if steps.len() > 1_024 {
            self.state.last_tx_entries.clear();
            self.state.last_tx_outcome = Some(TxOutcome::Rejected);
            return ProfileTxReport {
                tx_id,
                outcome: TxOutcome::Rejected,
                entries: Vec::new(),
                diagnostics: vec![TxDiagnostic::DispatchRejected {
                    resource: steps[0].resource.clone(),
                    reason: format!("transaction step count {} exceeds 1024 cap", steps.len()),
                }],
            };
        }

        // Reject duplicate ResourceKey within the same transaction up front (R6-P2-3 / R6-R2-P2-3).
        if steps.len() >= 2 {
            let dup_resource = if steps.len() <= 8 {
                let mut found = None;
                'dup_scan: for i in 1..steps.len() {
                    for j in 0..i {
                        if steps[i].resource == steps[j].resource {
                            found = Some(&steps[i].resource);
                            break 'dup_scan;
                        }
                    }
                }
                found
            } else {
                let mut seen_keys = std::collections::BTreeSet::new();
                steps.iter().find_map(|step| {
                    if !seen_keys.insert(&step.resource) {
                        Some(&step.resource)
                    } else {
                        None
                    }
                })
            };
            if let Some(dup) = dup_resource {
                self.state.last_tx_entries.clear();
                self.state.last_tx_outcome = Some(TxOutcome::Rejected);
                return ProfileTxReport {
                    tx_id,
                    outcome: TxOutcome::Rejected,
                    entries: Vec::new(),
                    diagnostics: vec![TxDiagnostic::DispatchRejected {
                        resource: dup.clone(),
                        reason: "duplicate resource key in profile transaction".to_owned(),
                    }],
                };
            }
        }

        let mut was_absent = [0u64; 16];
        let mut entries: Vec<JournalEntry> = steps
            .iter()
            .enumerate()
            .map(|(idx, step)| {
                let (baseline_value, expected_resource_rev) =
                    match ports.read_resource(&step.resource) {
                        Some(s) => (s.value.clone(), s.rev),
                        None => {
                            was_absent[idx >> 6] |= 1u64 << (idx & 63);
                            (ResourceValue::Int(0), 0)
                        }
                    };
                JournalEntry {
                    op_id: 0,
                    resource: step.resource.clone(),
                    expected_resource_rev,
                    baseline_value,
                    target_value: step.target_value.clone(),
                    state: WriteState::NotStarted,
                }
            })
            .collect();

        let mut diagnostics = Vec::new();
        let mut need_compensation = false;

        for entry in &mut entries {
            let (exec_outcome, persist_outcome) = match ports.dispatch_and_execute(
                tx_id,
                &entry.resource,
                &entry.target_value,
                deadline,
                WriteOrigin::Normal(tx_id),
                "profile",
                auth,
                clock,
                faults,
            ) {
                Ok((receipt, exec_outcome, persist_outcome)) => {
                    entry.op_id = receipt.op_id;
                    entry.state = WriteState::Dispatched;
                    (exec_outcome, persist_outcome)
                }
                Err(reject) => {
                    entry.state = WriteState::ConfirmedNotApplied;
                    diagnostics.push(TxDiagnostic::DispatchRejected {
                        resource: entry.resource.clone(),
                        reason: format!("dispatch rejected: {reject}"),
                    });
                    need_compensation = true;
                    break;
                }
            };
            match exec_outcome {
                ExecutionOutcome::ConfirmedApplied { new_rev } => {
                    entry.state = WriteState::ConfirmedApplied;
                    entry.expected_resource_rev = new_rev;
                    if persist_outcome == PersistOutcome::AppliedDurabilityUnknown {
                        diagnostics.push(TxDiagnostic::OutcomeUnknown {
                            resource: entry.resource.clone(),
                            reason: "hardware applied but journal durability unknown".to_owned(),
                        });
                    }
                }
                ExecutionOutcome::ConfirmedNotApplied { .. } => {
                    entry.state = WriteState::ConfirmedNotApplied;
                    need_compensation = true;
                    break;
                }
                ExecutionOutcome::OutcomeUnknown { reason } => {
                    entry.state = WriteState::OutcomeUnknown;
                    // On OutcomeUnknown, hardware may have incremented rev by 1; capture live rev
                    // only if it was our own write, otherwise keep expected + 1 for CAS check.
                    if let Some(slot) = ports.read_resource(&entry.resource) {
                        if slot.last_origin == WriteOrigin::Normal(tx_id) {
                            entry.expected_resource_rev = slot.rev;
                        }
                    }
                    diagnostics.push(TxDiagnostic::OutcomeUnknown {
                        resource: entry.resource.clone(),
                        reason,
                    });
                    need_compensation = true;
                    break;
                }
            }
        }

        if !need_compensation {
            let has_durability_unknown = diagnostics
                .iter()
                .any(|d| matches!(d, TxDiagnostic::OutcomeUnknown { .. }));
            let fan_mode_durability_unknown = diagnostics.iter().any(|d| {
                matches!(
                    d,
                    TxDiagnostic::OutcomeUnknown {
                        resource: ResourceKey::FanMode,
                        ..
                    }
                )
            });
            for entry in &entries {
                if let Some(slot) = self.state.desired_state.get_mut(&entry.resource) {
                    if *slot != entry.target_value {
                        slot.clone_from(&entry.target_value);
                    }
                } else {
                    self.state
                        .desired_state
                        .insert(entry.resource.clone(), entry.target_value.clone());
                }
                if entry.resource == ResourceKey::FanMode {
                    self.state.thermal_state = if self.state.health == ControllerHealth::Poisoned {
                        ThermalSafetyState::Unknown
                    } else if ports.hardware.deadman_tripped {
                        ThermalSafetyState::FailsafeVerified
                    } else if fan_mode_durability_unknown {
                        ThermalSafetyState::Unknown
                    } else {
                        match ports.read_resource(&ResourceKey::FanMode) {
                            Some(live) if live.thermal_override_active => {
                                ThermalSafetyState::Unknown
                            }
                            Some(live) if live.value == entry.target_value => match &live.value {
                                ResourceValue::Text(mode) if mode == "auto" => {
                                    ThermalSafetyState::AutoVerified
                                }
                                ResourceValue::Text(mode) if mode == "manual" => {
                                    ThermalSafetyState::ManualArmed
                                }
                                _ => ThermalSafetyState::Unknown,
                            },
                            _ => ThermalSafetyState::Unknown,
                        }
                    };
                }
                self.state.drifted_resources.remove(&entry.resource);
            }
            if has_durability_unknown {
                for d in &diagnostics {
                    if let TxDiagnostic::OutcomeUnknown { resource, .. } = d {
                        if self.state.drifted_resources.len() < 1_024 {
                            self.state.drifted_resources.insert(resource.clone());
                        }
                    }
                }
            }
            // Never clear Poisoned, an unresolved Degraded compensation conflict, or
            // mode_reapply_pending unless all drifted_resources and tracked desired_state keys
            // are covered by this transaction (R6-P2-2 / R6-R2-P2-2).
            match &self.state.health {
                ControllerHealth::Poisoned => {}
                ControllerHealth::Degraded {
                    has_compensation_conflict: true,
                    ..
                } => {}
                _ if has_durability_unknown => {
                    let any_thermal_override = steps.iter().any(|st| {
                        ports
                            .read_resource(&st.resource)
                            .is_some_and(|slot| slot.thermal_override_active)
                    });
                    self.state.health = ControllerHealth::Degraded {
                        has_compensation_conflict: any_thermal_override,
                        mode_reapply_pending: true,
                    };
                }
                ControllerHealth::Degraded {
                    mode_reapply_pending: true,
                    ..
                } => {
                    let covers_all_desired = self.state.drifted_resources.is_empty()
                        && self
                            .state
                            .desired_state
                            .keys()
                            .all(|k| entries.iter().any(|e| &e.resource == k));
                    if covers_all_desired && !entries.is_empty() {
                        self.state.health = ControllerHealth::Healthy;
                    }
                }
                _ => {
                    if !entries.is_empty() {
                        self.state.health = ControllerHealth::Healthy;
                    }
                }
            }
            self.state.last_tx_entries.clone_from(&entries);
            self.state.last_tx_outcome = Some(TxOutcome::Committed);
            return ProfileTxReport {
                tx_id,
                outcome: TxOutcome::Committed,
                entries,
                diagnostics,
            };
        }

        // Build LIFO compensation order with domain safety priority:
        // FanMode/FanDuty must be restored to auto BEFORE Pwup is disabled (§2.1 / C04).
        let mut comp_indices: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                matches!(
                    e.state,
                    WriteState::ConfirmedApplied | WriteState::OutcomeUnknown
                )
            })
            .map(|(i, _)| i)
            .collect();
        // Reverse for LIFO, then stable-sort so FanMode/FanDuty precede Pwup.
        comp_indices.reverse();
        comp_indices.sort_by_key(|&idx| match entries[idx].resource {
            ResourceKey::FanMode => 0u8,
            ResourceKey::FanDuty(_) => 1u8,
            ResourceKey::Pwup => 2u8,
            _ => 1u8,
        });

        let mut all_compensated = true;
        let mut any_unknown = false;
        let mut has_conflict = false;

        for idx in comp_indices {
            let entry = &mut entries[idx];
            if let Some(actual_rev) =
                ports.superseded_rev(tx_id, &entry.resource, entry.expected_resource_rev)
            {
                entry.state = WriteState::Superseded;
                all_compensated = false;
                diagnostics.push(TxDiagnostic::Superseded {
                    resource: entry.resource.clone(),
                    actual_rev,
                });
                continue;
            }
            entry.state = WriteState::CompensationPending;

            let cas = ports.compare_and_compensate_with_absence(
                tx_id,
                &entry.resource,
                entry.expected_resource_rev,
                &entry.target_value,
                &entry.baseline_value,
                (was_absent[idx >> 6] & (1u64 << (idx & 63))) != 0,
                clock,
                faults,
            );

            match cas {
                CasOutcome::Swapped { new_rev } => {
                    entry.expected_resource_rev = new_rev;
                    entry.state = WriteState::Compensated;
                }
                CasOutcome::AlreadyBaseline => {
                    entry.state = WriteState::Compensated;
                }
                CasOutcome::StaleRev { actual_rev } => {
                    entry.state = WriteState::CompensationConflict;
                    all_compensated = false;
                    has_conflict = true;
                    diagnostics.push(TxDiagnostic::CompensationConflict {
                        resource: entry.resource.clone(),
                        observed: ResourceValue::Int(actual_rev.min(i64::MAX as u64) as i64),
                    });
                }
                CasOutcome::Conflict { observed } => {
                    entry.state = WriteState::CompensationConflict;
                    all_compensated = false;
                    has_conflict = true;
                    diagnostics.push(TxDiagnostic::CompensationConflict {
                        resource: entry.resource.clone(),
                        observed,
                    });
                }
                CasOutcome::Failed { reason, unknown } => {
                    all_compensated = false;
                    if unknown {
                        any_unknown = true;
                        entry.state = WriteState::CompensationUnknown;
                        diagnostics.push(TxDiagnostic::CompensationUnknown {
                            resource: entry.resource.clone(),
                            reason,
                        });
                    } else {
                        entry.state = WriteState::CompensationFailed;
                        diagnostics.push(TxDiagnostic::CompensationFailed {
                            resource: entry.resource.clone(),
                            reason,
                        });
                    }
                }
            }
        }

        let any_written_or_unknown = entries.iter().any(|e| {
            !matches!(
                e.state,
                WriteState::NotStarted | WriteState::ConfirmedNotApplied
            )
        });
        // RolledBack is ONLY valid when every ConfirmedApplied/OutcomeUnknown entry reached Compensated.
        // If zero steps were applied or left OutcomeUnknown (e.g. step 0 dispatch rejected), report Rejected.
        let outcome = if !any_written_or_unknown {
            TxOutcome::Rejected
        } else if all_compensated {
            // Preserve existing health; never silently clear Degraded/Poisoned on rollback.
            TxOutcome::RolledBack
        } else {
            let mut fan_mode_uncertain = false;
            for entry in &entries {
                if !matches!(
                    entry.state,
                    WriteState::NotStarted
                        | WriteState::ConfirmedNotApplied
                        | WriteState::Compensated
                ) {
                    if entry.resource == ResourceKey::FanMode {
                        fan_mode_uncertain = true;
                    }
                    if self.state.drifted_resources.len() < 1_024 {
                        self.state.drifted_resources.insert(entry.resource.clone());
                    }
                }
            }
            if fan_mode_uncertain {
                self.state.thermal_state = if ports.hardware.deadman_tripped {
                    ThermalSafetyState::FailsafeVerified
                } else {
                    ThermalSafetyState::Unknown
                };
            }
            // Never downgrade Poisoned to Degraded, and preserve sticky compensation conflict.
            match &self.state.health {
                ControllerHealth::Poisoned => {}
                ControllerHealth::Degraded {
                    has_compensation_conflict: prev_conflict,
                    ..
                } => {
                    self.state.health = ControllerHealth::Degraded {
                        mode_reapply_pending: true,
                        has_compensation_conflict: *prev_conflict || has_conflict,
                    };
                }
                ControllerHealth::Healthy => {
                    self.state.health = ControllerHealth::Degraded {
                        mode_reapply_pending: true,
                        has_compensation_conflict: has_conflict,
                    };
                }
            }
            if any_unknown {
                TxOutcome::Unknown
            } else {
                TxOutcome::PartiallyApplied
            }
        };

        self.state.last_tx_entries.clone_from(&entries);
        self.state.last_tx_outcome = Some(outcome);
        ProfileTxReport {
            tx_id,
            outcome,
            entries,
            diagnostics,
        }
    }

    /// Exit path 1 from `Degraded`: automatic `Reconcile`.
    ///
    /// Blocked when `has_compensation_conflict == true` so the reconciler never fights
    /// EC thermal protection (§2.1).
    pub fn exit_degraded_reconcile(
        &mut self,
        auth: &AuthToken,
        deadline: OpDeadline,
        ports: &mut SimExecutionPorts,
        clock: &SimClock,
        faults: &mut FaultEngine,
    ) -> Result<ControllerHealth, String> {
        match self.state.health {
            ControllerHealth::Healthy => return Ok(ControllerHealth::Healthy),
            ControllerHealth::Poisoned => {
                return Err("controller is poisoned; cannot auto-reconcile".to_owned());
            }
            ControllerHealth::Degraded {
                has_compensation_conflict: true,
                ..
            } => {
                return Err(
                    "auto-reconcile blocked by active CompensationConflict (EC thermal override)"
                        .to_owned(),
                );
            }
            ControllerHealth::Degraded {
                has_compensation_conflict: false,
                ..
            } => {}
        }

        let steps: Vec<ProfileTxStep> = self
            .state
            .desired_state
            .iter()
            .map(|(k, v)| ProfileTxStep {
                resource: k.clone(),
                target_value: v.clone(),
            })
            .collect();

        if steps.is_empty() {
            return Err(
                "cannot auto-reconcile with empty desired_state; use resume-verify or abort-safe-auto"
                    .to_owned(),
            );
        }

        let report = self.execute_tx(&steps, auth, deadline, ports, clock, faults);
        if report.outcome == TxOutcome::Committed && self.state.health == ControllerHealth::Healthy
        {
            Ok(self.state.health)
        } else {
            Err(format!(
                "reconcile did not restore Healthy state (outcome={:?}, health={:?})",
                report.outcome, self.state.health
            ))
        }
    }

    /// Exit path 2 from `Degraded`: `Resume` / `VerifyHardwareState` (`probe_ec_live_snapshot(force=true)`).
    /// Clears thermal override flags once live EC state is verified and reconciles to desired state.
    pub fn exit_degraded_resume_verify(
        &mut self,
        ports: &mut SimExecutionPorts,
    ) -> Result<ControllerHealth, String> {
        if self.state.health == ControllerHealth::Poisoned {
            return Err("controller is poisoned".to_owned());
        }
        let cpu_t = ports.hardware.cpu_temp_c;
        if !cpu_t.is_finite() || cpu_t < 1.0 || cpu_t >= 95.0 {
            return Err(format!(
                "cannot exit Degraded via resume-verify: unsafe CPU temperature {cpu_t}"
            ));
        }
        if ports.hardware.deadman_tripped {
            return Err(
                "cannot exit Degraded via resume-verify: dead-man watchdog is tripped".to_owned(),
            );
        }
        let fan_auto = ports
            .read_resource(&ResourceKey::FanMode)
            .is_some_and(|slot| slot.value == ResourceValue::Text("auto".to_owned()));
        if !fan_auto {
            return Err(
                "cannot exit Degraded via resume-verify: FanMode is not verified auto".to_owned(),
            );
        }
        // Probe live EC snapshot and clear stale thermal override latches if live state is safe.
        for (key, slot) in &mut ports.hardware.resources {
            slot.thermal_override_active = false;
            self.state
                .desired_state
                .insert(key.clone(), slot.value.clone());
        }
        self.state.drifted_resources.clear();
        self.state.thermal_state = ThermalSafetyState::AutoVerified;
        self.state.health = ControllerHealth::Healthy;
        Ok(ControllerHealth::Healthy)
    }

    /// Exit path 3 from `Degraded`: `Abort / ResetToSafeAuto` safe triad:
    /// `restore_auto()` → `set_pwup(false)` → `set_mode_enable(false)`.
    pub fn exit_degraded_abort_safe_auto(
        &mut self,
        ports: &mut SimExecutionPorts,
        ec_stuck_in_d_state: bool,
    ) -> ControllerHealth {
        if self.state.health == ControllerHealth::Poisoned || ec_stuck_in_d_state {
            self.state.health = ControllerHealth::Poisoned;
            self.state.thermal_state = ThermalSafetyState::Unknown;
            return self.state.health;
        }

        let triad = [
            (ResourceKey::FanMode, ResourceValue::Text("auto".to_owned())),
            (ResourceKey::Pwup, ResourceValue::Bool(false)),
            (ResourceKey::ModeEnable, ResourceValue::Bool(false)),
        ];
        for (key, val) in triad {
            let slot = ports
                .hardware
                .resources
                .entry(key.clone())
                .or_insert_with(|| crate::ports::ResourceSlot {
                    value: val.clone(),
                    rev: 0,
                    last_origin: WriteOrigin::SafeReset,
                    cas_supported: true,
                    thermal_override_active: false,
                });
            slot.value = val.clone();
            slot.rev = slot.rev.saturating_add(1);
            slot.last_origin = WriteOrigin::SafeReset;
            slot.thermal_override_active = false;
            self.state.desired_state.insert(key, val);
        }
        for (key, slot) in &mut ports.hardware.resources {
            slot.thermal_override_active = false;
            self.state
                .desired_state
                .insert(key.clone(), slot.value.clone());
        }

        self.state.drifted_resources.clear();
        self.state.thermal_state = if ports.hardware.deadman_tripped {
            ThermalSafetyState::FailsafeVerified
        } else {
            ThermalSafetyState::AutoVerified
        };
        self.state.health = ControllerHealth::Healthy;
        self.state.health
    }
}

/// M16 `FanSafetyController` managing `PrepareForSleep`, `Resume Reconciliation`,
/// and thermal safety state transitions (Contract C02 & C03).
#[derive(Debug, Clone, Default)]
pub struct FanSafetyController;

impl FanSafetyController {
    /// Executes `PrepareForSleep(true)` (§2.2 / C02):
    /// - Transitions `Lifecycle::Suspending`, cancels all `NotStarted` ops (`ConfirmedNotApplied`),
    /// - Marks remaining in-flight ops unresolved (`OutcomeUnknown`) if not drained,
    /// - Restores fan auto safely, fences ownership, transitions `Lifecycle::Suspended`.
    pub fn prepare_for_sleep(
        controller: &mut ProfileTxController,
        ports: &mut SimExecutionPorts,
    ) -> SleepPrepareReport {
        if matches!(
            ports.execution.lifecycle,
            LifecycleState::ShuttingDown | LifecycleState::Stopped
        ) {
            return SleepPrepareReport {
                cancelled_not_started: 0,
                unresolved_in_flight: 0,
                lifecycle: ports.execution.lifecycle,
                ownership: ports.execution.ownership,
            };
        }
        ports.execution.lifecycle = LifecycleState::Suspending;
        let gen = ports.current_generation();
        ports.execution.ownership = OwnershipState::Revoking(gen);

        let op_ids: Vec<u64> = ports.execution.pending_ops.keys().copied().collect();
        let mut cancelled_not_started = 0usize;
        let mut unresolved_in_flight = 0usize;

        for op_id in op_ids {
            match ports.cancel(op_id) {
                CancelOutcome::CancelledBeforeStart => {
                    cancelled_not_started += 1;
                }
                CancelOutcome::AlreadyInFlight => {
                    unresolved_in_flight += 1;
                    if let Some(op) = ports.execution.pending_ops.get(&op_id) {
                        let resource = op.command.resource.clone();
                        let target_value = op.command.target_value.clone();
                        if controller.state.drifted_resources.len() < 1_024 {
                            controller.state.drifted_resources.insert(resource.clone());
                        }
                        if let Some(entry) = controller
                            .state
                            .last_tx_entries
                            .iter_mut()
                            .find(|e| e.op_id == op_id && e.resource == resource)
                        {
                            entry.state = WriteState::OutcomeUnknown;
                        } else {
                            let (baseline_value, expected_resource_rev) = ports
                                .read_resource(&resource)
                                .map(|slot| (slot.value.clone(), slot.rev))
                                .unwrap_or((ResourceValue::Int(0), 0));
                            if controller.state.last_tx_entries.len() >= 1_024 {
                                controller.state.last_tx_entries.remove(0);
                            }
                            controller.state.last_tx_entries.push(JournalEntry {
                                op_id,
                                resource,
                                expected_resource_rev,
                                baseline_value,
                                target_value,
                                state: WriteState::OutcomeUnknown,
                            });
                        }
                    }
                    match controller.state.health {
                        ControllerHealth::Poisoned => {}
                        ControllerHealth::Degraded {
                            has_compensation_conflict,
                            ..
                        } => {
                            controller.state.health = ControllerHealth::Degraded {
                                mode_reapply_pending: true,
                                has_compensation_conflict,
                            };
                        }
                        ControllerHealth::Healthy => {
                            controller.state.health = ControllerHealth::Degraded {
                                mode_reapply_pending: true,
                                has_compensation_conflict: false,
                            };
                        }
                    }
                }
                CancelOutcome::AlreadyCompleted | CancelOutcome::NotFound => {}
            }
        }

        // Disarm manual fan control (safe triad: FanMode=auto, Pwup=false, ModeEnable=false),
        // clear latched fan thermal overrides, and synchronize desired_state before sleep.
        for (key, safe_val) in [
            (ResourceKey::FanMode, ResourceValue::Text("auto".to_owned())),
            (ResourceKey::Pwup, ResourceValue::Bool(false)),
            (ResourceKey::ModeEnable, ResourceValue::Bool(false)),
        ] {
            let slot = ports
                .hardware
                .resources
                .entry(key.clone())
                .or_insert_with(|| crate::ports::ResourceSlot {
                    value: safe_val.clone(),
                    rev: 0,
                    last_origin: WriteOrigin::SafeReset,
                    cas_supported: true,
                    thermal_override_active: false,
                });
            slot.value = safe_val.clone();
            slot.rev = slot.rev.saturating_add(1);
            slot.last_origin = WriteOrigin::SafeReset;
            slot.thermal_override_active = false;
            controller.state.desired_state.insert(key, safe_val);
        }
        for (key, slot) in &mut ports.hardware.resources {
            if matches!(key, ResourceKey::FanDuty(_)) {
                slot.thermal_override_active = false;
            }
        }
        controller.state.thermal_state = if controller.state.health == ControllerHealth::Poisoned {
            ThermalSafetyState::Unknown
        } else if ports.hardware.deadman_tripped {
            ThermalSafetyState::FailsafeVerified
        } else {
            ThermalSafetyState::AutoVerified
        };

        ports.execution.ownership = OwnershipState::Fenced(gen);
        ports.execution.lifecycle = LifecycleState::Suspended;
        controller.state.sleep_count = controller.state.sleep_count.saturating_add(1);

        SleepPrepareReport {
            cancelled_not_started,
            unresolved_in_flight,
            lifecycle: ports.execution.lifecycle,
            ownership: ports.execution.ownership,
        }
    }

    /// Executes `Resume Reconciliation` (`Suspended → Resuming → Running`, §2.2 / C02):
    /// - Keeps `Ownership == Fenced` while clearing pre-sleep `Awake` deadlines and expiring stale
    ///   `Boot` leases against `SimClock`,
    /// - Performs P0 readback on every `OutcomeUnknown`/`CompensationUnknown` resource,
    /// - Ensures prior `ManualArmed` is never carried over across suspend,
    /// - Claims a fresh `owner_generation` and transitions `Resuming → Running`.
    pub fn resume_reconciliation(
        controller: &mut ProfileTxController,
        ports: &mut SimExecutionPorts,
        clock: &SimClock,
    ) -> ResumeReconcileReport {
        let old_gen = ports.current_generation();
        if !matches!(
            ports.execution.lifecycle,
            LifecycleState::Suspended | LifecycleState::Resuming
        ) || old_gen == 0
        {
            return ResumeReconcileReport {
                expired_boot_leases: 0,
                readback_resources: 0,
                new_generation: old_gen,
                lifecycle: ports.execution.lifecycle,
                ownership: ports.execution.ownership,
                thermal_state: controller.state.thermal_state,
            };
        }
        ports.execution.lifecycle = LifecycleState::Resuming;
        ports.execution.ownership = OwnershipState::Fenced(old_gen);

        // Expire stale Boot/Awake leases against current SimClock in-place without temporary Vec.
        let leases_before = controller.state.active_boot_leases.len();
        controller
            .state
            .active_boot_leases
            .retain(|_, dl| !clock.is_expired(dl));
        let expired_boot_leases = leases_before - controller.state.active_boot_leases.len();

        // Clear any leftover pre-sleep pending ops (stale generation <= old_gen or Awake deadline)
        // so retired pre-sleep ops never leak `max_in_flight` slots.
        ports.execution.pending_ops.retain(|_, op| {
            op.owner_generation > old_gen && !matches!(op.command.deadline, OpDeadline::Awake(_))
        });

        // P0 readback of every resource in OutcomeUnknown / CompensationUnknown.
        // Preserves C04 closed WriteState FSM: OutcomeUnknown -> Superseded on reconciliation,
        // and terminal CompensationUnknown is never mutated.
        let mut readback_resources = 0usize;
        let mut readback_conflict = false;
        for entry in &mut controller.state.last_tx_entries {
            if matches!(
                entry.state,
                WriteState::OutcomeUnknown | WriteState::CompensationUnknown
            ) {
                if let Some(slot) = ports.read_resource(&entry.resource) {
                    readback_resources += 1;
                    controller
                        .state
                        .desired_state
                        .insert(entry.resource.clone(), slot.value.clone());
                    if entry.state == WriteState::OutcomeUnknown {
                        entry.state = WriteState::Superseded;
                    } else if entry.state == WriteState::CompensationUnknown
                        && slot.value != entry.baseline_value
                    {
                        readback_conflict = true;
                        if controller.state.health != ControllerHealth::Poisoned {
                            controller.state.health = ControllerHealth::Degraded {
                                mode_reapply_pending: true,
                                has_compensation_conflict: true,
                            };
                        }
                    }
                }
            }
        }

        // Previous ManualArmed never carries over across suspend (C02).
        // Verify FanMode == "auto" and finite safe CPU temperature before reporting AutoVerified.
        let fan_auto_verified = ports
            .read_resource(&ResourceKey::FanMode)
            .is_some_and(|slot| slot.value == ResourceValue::Text("auto".to_owned()));
        let temp_safe = ports.hardware.cpu_temp_c.is_finite()
            && ports.hardware.cpu_temp_c >= 1.0
            && ports.hardware.cpu_temp_c < 95.0;

        controller.state.thermal_state = if controller.state.health == ControllerHealth::Poisoned {
            ThermalSafetyState::Unknown
        } else if ports.hardware.deadman_tripped {
            ThermalSafetyState::FailsafeVerified
        } else if fan_auto_verified && temp_safe {
            ThermalSafetyState::AutoVerified
        } else {
            ThermalSafetyState::Unknown
        };

        let degraded_exit_ok = if readback_conflict {
            false
        } else if let ControllerHealth::Degraded { .. } = controller.state.health {
            controller.exit_degraded_resume_verify(ports).is_ok()
        } else {
            true
        };

        let safe_to_run = controller.state.health != ControllerHealth::Poisoned
            && degraded_exit_ok
            && controller.state.thermal_state == ThermalSafetyState::AutoVerified;
        let new_generation = if let Some(fresh_gen) = old_gen.checked_add(1).filter(|_| safe_to_run)
        {
            ports.execution.ownership = OwnershipState::Claimed(fresh_gen);
            ports.execution.lifecycle = LifecycleState::Running;
            fresh_gen
        } else {
            ports.execution.ownership = OwnershipState::Fenced(old_gen);
            old_gen
        };
        controller.state.resume_count = controller.state.resume_count.saturating_add(1);

        ResumeReconcileReport {
            expired_boot_leases,
            readback_resources,
            new_generation,
            lifecycle: ports.execution.lifecycle,
            ownership: ports.execution.ownership,
            thermal_state: controller.state.thermal_state,
        }
    }
}

#[cfg(test)]
mod w21_regression_tests {
    use super::*;
    use crate::clock::{AwakeInstant, OpDeadline, SimClock};
    use crate::fault::{FaultEngine, FaultKind, FaultPoint};
    use crate::ports::AuthToken;

    fn test_auth() -> AuthToken {
        AuthToken {
            principal: "test".to_owned(),
            owner_generation: 1,
            authorized: true,
        }
    }

    fn test_clock() -> SimClock {
        SimClock::new([1u8; 16], 1_000_000, 1_000_000, 1_700_000_000_000_000_000)
    }

    fn test_deadline() -> OpDeadline {
        OpDeadline::Awake(AwakeInstant(10_000_000_000))
    }

    #[test]
    fn ec_override_to_baseline_still_triggers_compensation_conflict() {
        let mut ports = SimExecutionPorts::default();
        let mut ctrl = ProfileTxController::new();
        let clock = test_clock();
        let auth = test_auth();
        let mut faults = FaultEngine::default();

        ports.hardware.resources.insert(
            ResourceKey::CpuTdp(0),
            crate::ports::ResourceSlot {
                value: ResourceValue::Int(45),
                rev: 1,
                last_origin: WriteOrigin::SafeReset,
                cas_supported: true,
                thermal_override_active: false,
            },
        );
        faults.add_rule(
            Some(ResourceKey::CpuTdp(0).canonical_label().into_owned()),
            FaultPoint::AfterAckBeforeDurability,
            FaultKind::EcThermalOverride { override_value: 45 },
            Some(1),
        );
        faults.add_rule(
            Some(ResourceKey::FanMode.canonical_label().into_owned()),
            FaultPoint::BeforeStart,
            FaultKind::Enospc,
            Some(1),
        );

        let steps = vec![
            ProfileTxStep {
                resource: ResourceKey::CpuTdp(0),
                target_value: ResourceValue::Int(65),
            },
            ProfileTxStep {
                resource: ResourceKey::FanMode,
                target_value: ResourceValue::Text("manual".to_owned()),
            },
        ];
        let report = ctrl.execute_tx(
            &steps,
            &auth,
            test_deadline(),
            &mut ports,
            &clock,
            &mut faults,
        );
        assert_ne!(report.outcome, TxOutcome::RolledBack);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| matches!(d, TxDiagnostic::CompensationConflict { .. })),
            "expected CompensationConflict diagnostic, got {:?}",
            report.diagnostics
        );
        assert!(matches!(
            ctrl.state.health,
            ControllerHealth::Degraded {
                has_compensation_conflict: true,
                ..
            }
        ));
        assert!(
            ports
                .read_resource(&ResourceKey::CpuTdp(0))
                .is_some_and(|s| s.thermal_override_active),
            "thermal_override_active must remain set until explicit degraded exit"
        );
    }

    #[test]
    fn commit_after_ack_ec_override_on_fan_mode_marks_thermal_state_unknown() {
        let mut ports = SimExecutionPorts::default();
        let mut ctrl = ProfileTxController::new();
        let clock = test_clock();
        let auth = test_auth();
        let mut faults = FaultEngine::default();

        faults.add_rule(
            Some(ResourceKey::FanMode.canonical_label().into_owned()),
            FaultPoint::AfterAckBeforeDurability,
            FaultKind::EcThermalOverride { override_value: 1 },
            Some(1),
        );
        let steps = vec![ProfileTxStep {
            resource: ResourceKey::FanMode,
            target_value: ResourceValue::Text("manual".to_owned()),
        }];
        let _report = ctrl.execute_tx(
            &steps,
            &auth,
            test_deadline(),
            &mut ports,
            &clock,
            &mut faults,
        );
        assert_eq!(ctrl.state.thermal_state, ThermalSafetyState::Unknown);
    }

    #[test]
    fn exit_degraded_abort_safe_auto_clears_non_fan_overrides_and_resyncs_desired() {
        let mut ports = SimExecutionPorts::default();
        let mut ctrl = ProfileTxController::new();
        ctrl.state
            .desired_state
            .insert(ResourceKey::CpuTdp(0), ResourceValue::Int(65));
        ports.inject_ec_autonomous_write(&ResourceKey::CpuTdp(0), ResourceValue::Int(30));
        ctrl.state.health = ControllerHealth::Degraded {
            has_compensation_conflict: true,
            mode_reapply_pending: false,
        };

        let health = ctrl.exit_degraded_abort_safe_auto(&mut ports, false);
        assert_eq!(health, ControllerHealth::Healthy);
        let slot = ports.read_resource(&ResourceKey::CpuTdp(0)).unwrap();
        assert!(!slot.thermal_override_active);
        assert_eq!(
            ctrl.state.desired_state.get(&ResourceKey::CpuTdp(0)),
            Some(&ResourceValue::Int(30))
        );
    }
}
