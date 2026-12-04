// SPDX-License-Identifier: GPL-3.0-or-later
//! `ProfileTxEngine` Saga FSM, `TxStep`, composite `OdmTdpStep`, durable `TxJournal`
//! (with checksum, schema version, torn-tail recovery, and ENOSPC fail-closed), and
//! conditional compensation (`M16.TRANS`, `ADR-10`, `C04`, `C05`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use ucc_contracts::{
    compute_tx_outcome, CasOutcome, JournalEntry, OpId, ResourceKey, ResourceValue, TxOutcome,
    WriteState,
};

use crate::arbiter::HardwareDomain;
pub use crate::journal::{JournalReplayReport, TxJournal, TX_JOURNAL_SCHEMA_VERSION};
use crate::state::{HardwareHealth, StateStore, TransitionStatus};

/// Persistence durability outcome (`M16 §1.5`, `C05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PersistOutcome {
    /// Atomic rename + directory fsync succeeded.
    Durable,
    /// Atomic rename succeeded, but directory fsync failed (do NOT roll back hardware).
    AppliedButDurabilityUnknown { reason: String },
    /// Failed before publish (old config intact; safe to roll back hardware).
    NotApplied { reason: String },
    /// CAS mismatch on expected revision (safe to roll back hardware).
    StaleRevision { expected: u64, actual: u64 },
    /// Post-verification or recovery failure (do NOT blindly roll back).
    RecoveryRequired { reason: String },
}

/// Outcome of a single `TxStep::apply` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepApplyOutcome {
    Applied { target_value: ResourceValue },
    SkippedUnsupported,
}

/// Failure during `TxStep` execution.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StepError {
    #[error("mandatory baseline unreadable: {0}")]
    BaselineError(String),
    #[error("hardware apply failed: {0}")]
    ApplyError(String),
    #[error("hardware readback mismatch: expected {expected:?}, observed {observed:?}")]
    ReadbackMismatch {
        expected: ResourceValue,
        observed: ResourceValue,
    },
    #[error("step timed out (outcome unknown): {0}")]
    Timeout(String),
    #[error("rollback failed: {0}")]
    RollbackError(String),
}

/// Domain transaction step implemented by leaf controllers (`M16 §1.5`).
pub trait TxStep: Send + Sync {
    /// Unique resource key for journal correlation.
    fn resource_key(&self) -> ResourceKey;
    /// Physical domain this step targets.
    fn domain(&self) -> HardwareDomain;
    /// Captures the pre-transaction hardware baseline (must not mutate hardware).
    fn capture_baseline(&self) -> Result<ResourceValue, StepError>;
    /// Applies the target hardware state.
    fn apply(&self) -> Result<StepApplyOutcome, StepError>;
    /// Verifies applied hardware state via readback.
    fn verify_readback(&self, expected: &ResourceValue) -> Result<(), StepError>;
    /// Conditionally compensates back to `baseline`, refusing to overwrite an EC thermal override
    /// (`CasOutcome::Conflict`) or a newer winner (`CasOutcome::StaleRev`).
    fn compensate(
        &self,
        baseline: &ResourceValue,
        target: &ResourceValue,
        expected_resource_rev: u64,
    ) -> CasOutcome;
    /// Reconciles with a newer winning transaction without blindly rolling back winner fields.
    fn reconcile_with_winner(
        &self,
        winner_gen: u64,
        baseline: &ResourceValue,
    ) -> Result<(), StepError>;
}

/// Hardware port for the composite `OdmTdpStep` (`TDP -> ODM -> TDP`, `M16 §1.5`).
pub trait OdmTdpHardwarePort: Send + Sync {
    fn read_tdp(&self) -> Result<Vec<u32>, String>;
    fn write_tdp(&self, channels: &[u32]) -> Result<(), String>;
    fn read_odm_mode(&self) -> Result<Option<u8>, String>;
    fn write_odm_mode(&self, mode: u8) -> Result<(), String>;
    fn current_resource_rev(&self) -> u64;
    fn is_thermal_override_active(&self) -> bool;
}

/// Composite `OdmTdpStep` encapsulating `TDP -> ODM -> TDP` double-write when ODM readback is
/// unavailable and full multi-channel TDP rollback (`M16 §1.5`).
pub struct OdmTdpStep<P: OdmTdpHardwarePort> {
    port: Arc<P>,
    target_odm_mode: u8,
    target_tdp_channels: Vec<u32>,
}

impl<P: OdmTdpHardwarePort> OdmTdpStep<P> {
    /// Creates a new composite `OdmTdpStep`.
    #[must_use]
    pub fn new(port: Arc<P>, target_odm_mode: u8, target_tdp_channels: Vec<u32>) -> Self {
        Self {
            port,
            target_odm_mode,
            target_tdp_channels,
        }
    }

    fn encode_state(odm: Option<u8>, tdp: &[u32]) -> ResourceValue {
        let mut bytes = Vec::with_capacity(2 + tdp.len() * 4);
        match odm {
            Some(m) => {
                bytes.push(1);
                bytes.push(m);
            }
            None => {
                bytes.push(0);
                bytes.push(0);
            }
        }
        for &w in tdp {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        ResourceValue::Bytes(bytes)
    }

    fn decode_state(val: &ResourceValue) -> Option<(Option<u8>, Vec<u32>)> {
        let ResourceValue::Bytes(bytes) = val else {
            return None;
        };
        if bytes.len() < 2 || (bytes.len() - 2) % 4 != 0 {
            return None;
        }
        let odm = if bytes[0] == 1 { Some(bytes[1]) } else { None };
        let mut tdp = Vec::with_capacity((bytes.len() - 2) / 4);
        let (chunks, _) = bytes[2..].as_chunks::<4>();
        for chunk in chunks {
            tdp.push(u32::from_le_bytes(*chunk));
        }
        Some((odm, tdp))
    }
}

impl<P: OdmTdpHardwarePort> TxStep for OdmTdpStep<P> {
    fn resource_key(&self) -> ResourceKey {
        ResourceKey::new("ec.odm_tdp")
    }

    fn domain(&self) -> HardwareDomain {
        HardwareDomain::Ec
    }

    fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
        let tdp = self.port.read_tdp().map_err(StepError::BaselineError)?;
        let odm = self
            .port
            .read_odm_mode()
            .map_err(StepError::BaselineError)?;
        Ok(Self::encode_state(odm, &tdp))
    }

    fn apply(&self) -> Result<StepApplyOutcome, StepError> {
        // Composite sequence: write TDP -> write ODM -> re-write TDP (EC may reset TDP on ODM change).
        self.port
            .write_tdp(&self.target_tdp_channels)
            .map_err(StepError::ApplyError)?;
        self.port
            .write_odm_mode(self.target_odm_mode)
            .map_err(StepError::ApplyError)?;
        self.port
            .write_tdp(&self.target_tdp_channels)
            .map_err(StepError::ApplyError)?;
        Ok(StepApplyOutcome::Applied {
            target_value: Self::encode_state(Some(self.target_odm_mode), &self.target_tdp_channels),
        })
    }

    fn verify_readback(&self, expected: &ResourceValue) -> Result<(), StepError> {
        let observed_tdp = self.port.read_tdp().map_err(StepError::ApplyError)?;
        let observed_odm = self.port.read_odm_mode().map_err(StepError::ApplyError)?;
        let (_, expected_tdp) = Self::decode_state(expected)
            .ok_or_else(|| StepError::ApplyError("corrupt expected odm_tdp state".to_string()))?;
        if observed_tdp != expected_tdp {
            return Err(StepError::ReadbackMismatch {
                expected: expected.clone(),
                observed: Self::encode_state(observed_odm, &observed_tdp),
            });
        }
        if let Some(obs_mode) = observed_odm {
            if obs_mode != self.target_odm_mode {
                return Err(StepError::ReadbackMismatch {
                    expected: expected.clone(),
                    observed: Self::encode_state(Some(obs_mode), &observed_tdp),
                });
            }
        }
        Ok(())
    }

    fn compensate(
        &self,
        baseline: &ResourceValue,
        target: &ResourceValue,
        expected_resource_rev: u64,
    ) -> CasOutcome {
        let actual_rev = self.port.current_resource_rev();
        if actual_rev != expected_resource_rev {
            return CasOutcome::StaleRev { actual_rev };
        }
        if self.port.is_thermal_override_active() {
            let obs_tdp = self.port.read_tdp().unwrap_or_default();
            let obs_odm = self.port.read_odm_mode().ok().flatten();
            return CasOutcome::Conflict {
                observed: Self::encode_state(obs_odm, &obs_tdp),
            };
        }
        let Some((base_odm, base_tdp)) = Self::decode_state(baseline) else {
            return CasOutcome::Failed("invalid baseline encoding".to_string());
        };
        let Some((_, target_tdp)) = Self::decode_state(target) else {
            return CasOutcome::Failed("invalid target encoding".to_string());
        };
        let Ok(live_tdp) = self.port.read_tdp() else {
            return CasOutcome::Failed("failed reading live TDP before compensation".to_string());
        };
        if live_tdp == base_tdp {
            return CasOutcome::AlreadyBaseline;
        }
        if live_tdp != target_tdp {
            return CasOutcome::Conflict {
                observed: Self::encode_state(None, &live_tdp),
            };
        }
        if let Some(mode) = base_odm {
            if let Err(e) = self.port.write_odm_mode(mode) {
                return CasOutcome::Failed(e);
            }
        }
        if let Err(e) = self.port.write_tdp(&base_tdp) {
            return CasOutcome::Failed(e);
        }
        CasOutcome::Swapped
    }

    fn reconcile_with_winner(
        &self,
        _winner_gen: u64,
        _baseline: &ResourceValue,
    ) -> Result<(), StepError> {
        Ok(())
    }
}

/// Request submitted to `ProfileTxEngine::execute`.
pub struct TxRequest {
    pub target_profile_id: String,
    pub generation: u64,
    pub expected_resource_rev: u64,
    pub now_awake_ns: u64,
    pub read_only_preview: bool,
    pub software_only: bool,
    pub steps: Vec<Box<dyn TxStep>>,
}

/// Detailed result returned by `ProfileTxEngine::execute`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxExecutionReport {
    pub tx_id: u64,
    pub outcome: TxOutcome,
    pub superseded: bool,
    pub durability_unknown: bool,
    pub mode_reapply_pending: bool,
    pub entries: Vec<JournalEntry>,
    pub detail: String,
}

/// Serialized 1-at-a-time Saga transaction engine (`M16.TRANS`, `ADR-10`).
pub struct ProfileTxEngine {
    state_store: Arc<StateStore>,
    journal: Arc<TxJournal>,
    tx_lock: Mutex<()>,
    next_tx_id: AtomicU64,
    latest_profile_gen: AtomicU64,
}

impl ProfileTxEngine {
    /// Creates a new `ProfileTxEngine`.
    #[must_use]
    pub fn new(state_store: Arc<StateStore>, journal: Arc<TxJournal>) -> Self {
        Self {
            state_store,
            journal,
            tx_lock: Mutex::new(()),
            next_tx_id: AtomicU64::new(1),
            latest_profile_gen: AtomicU64::new(0),
        }
    }

    /// Publishes a newer `profile_gen` so an in-flight older transaction detects `Superseded`.
    pub fn advance_profile_gen(&self, new_gen: u64) {
        self.latest_profile_gen.fetch_max(new_gen, Ordering::AcqRel);
    }

    /// Executes a profile transaction with durable intent logging, readback verification,
    /// conditional compensation, and `StateStore` commit.
    pub fn execute<FP>(&self, req: TxRequest, persist_fn: FP) -> TxExecutionReport
    where
        FP: FnOnce() -> PersistOutcome,
    {
        let _tx_guard = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());
        let tx_id = self.next_tx_id.fetch_add(1, Ordering::AcqRel);
        self.latest_profile_gen
            .fetch_max(req.generation, Ordering::AcqRel);

        if req.read_only_preview {
            return TxExecutionReport {
                tx_id,
                outcome: TxOutcome::RolledBack,
                superseded: false,
                durability_unknown: false,
                mode_reapply_pending: false,
                entries: Vec::new(),
                detail: "rejected in ReadOnlyPreview mode (0 hardware writes)".to_string(),
            };
        }

        if req.software_only {
            let persist = persist_fn();
            return self.finalize_persist(tx_id, &req, Vec::new(), persist);
        }

        // Phase 1: Capture mandatory baselines (0 hardware writes).
        let mut baselines: Vec<ResourceValue> = Vec::with_capacity(req.steps.len());
        for step in &req.steps {
            match step.capture_baseline() {
                Ok(base) => baselines.push(base),
                Err(err) => {
                    return TxExecutionReport {
                        tx_id,
                        outcome: TxOutcome::RolledBack,
                        superseded: false,
                        durability_unknown: false,
                        mode_reapply_pending: false,
                        entries: Vec::new(),
                        detail: format!("baseline capture failed: {err}"),
                    };
                }
            }
        }

        // Phase 2: Durable intent planning before any dispatch (`C05` ENOSPC fail-closed).
        let mut entries: Vec<JournalEntry> = Vec::with_capacity(req.steps.len());
        for (idx, step) in req.steps.iter().enumerate() {
            let entry = JournalEntry {
                op_id: OpId((idx as u64) + 1),
                resource: step.resource_key(),
                expected_resource_rev: req.expected_resource_rev,
                baseline_value: baselines[idx].clone(),
                target_value: baselines[idx].clone(),
                state: WriteState::NotStarted,
            };
            if let Err(err) = self.journal.append_durable(tx_id, &entry) {
                return TxExecutionReport {
                    tx_id,
                    outcome: TxOutcome::RolledBack,
                    superseded: false,
                    durability_unknown: false,
                    mode_reapply_pending: false,
                    entries: Vec::new(),
                    detail: format!("durable intent write failed before dispatch: {err}"),
                };
            }
            entries.push(entry);
        }

        // Phase 3: Apply & Verify each step sequentially (1 executor at a time).
        let mut failed_reason: Option<String> = None;
        for (idx, step) in req.steps.iter().enumerate() {
            let winner_gen = self.latest_profile_gen.load(Ordering::Acquire);
            if winner_gen > req.generation {
                return self.reconcile_superseded(tx_id, &req, &mut entries, winner_gen);
            }

            entries[idx].state = WriteState::Dispatched;
            if let Err(err) = self.journal.append_durable(tx_id, &entries[idx]) {
                entries[idx].state = WriteState::ConfirmedNotApplied;
                failed_reason = Some(format!("journal dispatch persist failed: {err}"));
                break;
            }

            match step.apply() {
                Ok(StepApplyOutcome::SkippedUnsupported) => {
                    entries[idx].state = WriteState::ConfirmedNotApplied;
                    let _ = self.journal.append_durable(tx_id, &entries[idx]);
                }
                Ok(StepApplyOutcome::Applied { target_value }) => {
                    entries[idx].target_value = target_value.clone();
                    match step.verify_readback(&target_value) {
                        Ok(()) => {
                            entries[idx].state = WriteState::ConfirmedApplied;
                            let _ = self.journal.append_durable(tx_id, &entries[idx]);
                        }
                        Err(err) => {
                            entries[idx].state = WriteState::OutcomeUnknown;
                            let _ = self.journal.append_durable(tx_id, &entries[idx]);
                            failed_reason = Some(format!("readback verify failed: {err}"));
                            break;
                        }
                    }
                }
                Err(StepError::Timeout(msg)) => {
                    entries[idx].state = WriteState::OutcomeUnknown;
                    let _ = self.journal.append_durable(tx_id, &entries[idx]);
                    failed_reason = Some(format!("apply timed out: {msg}"));
                    break;
                }
                Err(err) => {
                    entries[idx].state = WriteState::ConfirmedNotApplied;
                    let _ = self.journal.append_durable(tx_id, &entries[idx]);
                    failed_reason = Some(format!("apply error: {err}"));
                    break;
                }
            }
        }

        if let Some(reason) = failed_reason {
            return self.run_compensation(tx_id, &req, &mut entries, &reason);
        }

        // Check superseding before persist.
        let winner_gen = self.latest_profile_gen.load(Ordering::Acquire);
        if winner_gen > req.generation {
            return self.reconcile_superseded(tx_id, &req, &mut entries, winner_gen);
        }

        // Phase 4: Persist config & publish.
        let persist = persist_fn();
        match persist {
            PersistOutcome::NotApplied { ref reason } => {
                self.run_compensation(tx_id, &req, &mut entries, reason)
            }
            PersistOutcome::StaleRevision { expected, actual } => self.run_compensation(
                tx_id,
                &req,
                &mut entries,
                &format!("CAS StaleRevision: expected {expected}, actual {actual}"),
            ),
            other => self.finalize_persist(tx_id, &req, entries, other),
        }
    }

    fn finalize_persist(
        &self,
        tx_id: u64,
        req: &TxRequest,
        entries: Vec<JournalEntry>,
        persist: PersistOutcome,
    ) -> TxExecutionReport {
        match persist {
            PersistOutcome::Durable => {
                self.state_store.commit_transition(|st| {
                    st.desired.active_profile_id = req.target_profile_id.clone();
                    st.desired.revisions.profile_gen = req.generation;
                    st.applied.committed_gen = req.generation;
                    st.applied.committed_at_ns = req.now_awake_ns;
                    st.applied.committed_profile_id = Some(req.target_profile_id.clone());
                    st.applied.mode_reapply_pending = false;
                    st.applied.durability_unknown = false;
                    st.observed.freshness.last_successful_write_ns = Some(req.now_awake_ns);
                    st.observed.freshness.last_verified_readback_ns = Some(req.now_awake_ns);
                    *st.transition_status = TransitionStatus::Converged;
                });
                TxExecutionReport {
                    tx_id,
                    outcome: TxOutcome::Committed,
                    superseded: false,
                    durability_unknown: false,
                    mode_reapply_pending: false,
                    entries,
                    detail: "committed durable".to_string(),
                }
            }
            PersistOutcome::AppliedButDurabilityUnknown { reason } => {
                self.state_store.commit_transition(|st| {
                    st.desired.active_profile_id = req.target_profile_id.clone();
                    st.applied.committed_gen = req.generation;
                    st.applied.committed_at_ns = req.now_awake_ns;
                    st.applied.committed_profile_id = Some(req.target_profile_id.clone());
                    st.applied.durability_unknown = true;
                    *st.transition_status = TransitionStatus::PartialDegraded;
                });
                TxExecutionReport {
                    tx_id,
                    outcome: TxOutcome::Committed,
                    superseded: false,
                    durability_unknown: true,
                    mode_reapply_pending: false,
                    entries,
                    detail: format!("applied but durability unknown: {reason}"),
                }
            }
            PersistOutcome::RecoveryRequired { reason } => {
                self.state_store.commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    *st.transition_status = TransitionStatus::Unknown;
                });
                TxExecutionReport {
                    tx_id,
                    outcome: TxOutcome::Unknown,
                    superseded: false,
                    durability_unknown: true,
                    mode_reapply_pending: true,
                    entries,
                    detail: format!("recovery required (no blind rollback): {reason}"),
                }
            }
            PersistOutcome::NotApplied { reason } => TxExecutionReport {
                tx_id,
                outcome: TxOutcome::RolledBack,
                superseded: false,
                durability_unknown: false,
                mode_reapply_pending: false,
                entries,
                detail: reason,
            },
            PersistOutcome::StaleRevision { expected, actual } => TxExecutionReport {
                tx_id,
                outcome: TxOutcome::RolledBack,
                superseded: false,
                durability_unknown: false,
                mode_reapply_pending: false,
                entries,
                detail: format!("CAS StaleRevision: expected {expected}, actual {actual}"),
            },
        }
    }

    fn run_compensation(
        &self,
        tx_id: u64,
        req: &TxRequest,
        entries: &mut [JournalEntry],
        trigger_reason: &str,
    ) -> TxExecutionReport {
        let mut degraded_domains = Vec::new();
        for idx in (0..entries.len()).rev() {
            if !matches!(
                entries[idx].state,
                WriteState::ConfirmedApplied | WriteState::OutcomeUnknown
            ) {
                continue;
            }
            entries[idx].state = WriteState::CompensationPending;
            let _ = self.journal.append_durable(tx_id, &entries[idx]);

            let cas = req.steps[idx].compensate(
                &entries[idx].baseline_value,
                &entries[idx].target_value,
                entries[idx].expected_resource_rev,
            );
            entries[idx].state = match cas {
                CasOutcome::Swapped | CasOutcome::AlreadyBaseline => WriteState::Compensated,
                CasOutcome::Conflict { .. } => {
                    degraded_domains.push(req.steps[idx].domain());
                    WriteState::CompensationConflict
                }
                CasOutcome::StaleRev { .. } => WriteState::Superseded,
                CasOutcome::Failed(_) => {
                    degraded_domains.push(req.steps[idx].domain());
                    WriteState::CompensationFailed
                }
            };
            let _ = self.journal.append_durable(tx_id, &entries[idx]);
        }

        let outcome = compute_tx_outcome(entries);
        let mode_reapply_pending = outcome != TxOutcome::RolledBack;
        if mode_reapply_pending {
            self.state_store.commit_transition(|st| {
                st.applied.mode_reapply_pending = true;
                for d in &degraded_domains {
                    st.observed
                        .domain_health
                        .insert(d.as_str().to_string(), HardwareHealth::Degraded);
                }
                *st.transition_status = if outcome == TxOutcome::Unknown {
                    TransitionStatus::Unknown
                } else {
                    TransitionStatus::PartialDegraded
                };
            });
        }

        TxExecutionReport {
            tx_id,
            outcome,
            superseded: false,
            durability_unknown: false,
            mode_reapply_pending,
            entries: entries.to_vec(),
            detail: format!("compensated after failure: {trigger_reason}"),
        }
    }

    fn reconcile_superseded(
        &self,
        tx_id: u64,
        req: &TxRequest,
        entries: &mut [JournalEntry],
        winner_gen: u64,
    ) -> TxExecutionReport {
        let mut repair_failed = false;
        for (idx, entry) in entries.iter_mut().enumerate() {
            if entry.state.can_transition_to(WriteState::Superseded) {
                entry.state = WriteState::Superseded;
                let _ = self.journal.append_durable(tx_id, entry);
            }
            if req.steps[idx]
                .reconcile_with_winner(winner_gen, &entry.baseline_value)
                .is_err()
            {
                repair_failed = true;
            }
        }
        if repair_failed {
            self.state_store.commit_transition(|st| {
                st.applied.mode_reapply_pending = true;
                *st.transition_status = TransitionStatus::Unknown;
            });
        }
        TxExecutionReport {
            tx_id,
            outcome: if repair_failed {
                TxOutcome::Unknown
            } else {
                compute_tx_outcome(entries)
            },
            superseded: true,
            durability_unknown: false,
            mode_reapply_pending: repair_failed,
            entries: entries.to_vec(),
            detail: format!("superseded by profile_gen {winner_gen}"),
        }
    }
}
