// SPDX-License-Identifier: GPL-3.0-or-later
//! Discrete-event `DeterministicScheduler` with total canonical ordering
//! `(t_ns, phase, microstep, source_id, seq)` strictly over `BTreeMap` (0 HashMap/HashSet).
//!
//! Enforces Contract C08:
//! - Closed phases at the current timestamp cannot be reopened.
//! - Retro-events are rejected or explicitly rescheduled to the next allowed tick.
//! - Exceeding the same-time microstep limit returns `Verdict::InfrastructureError`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::clock::{ClockState, SimClock};
use crate::math::canonicalize_f64;
use crate::solver::{BackwardEulerSolver, InfraErrorReason, Verdict};

/// Canonical execution phase within a simulation timestamp (Contract C08).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum SimPhase {
    ExternalInput = 0,
    Controller = 1,
    CommandDispatch = 2,
    HardwareEffect = 3,
    PlantStep = 4,
    SensorSample = 5,
    OracleAudit = 6,
}

/// Total canonical event ordering key `(t_ns, phase, microstep, source_id, seq)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventKey {
    pub t_ns: u64,
    pub phase: SimPhase,
    pub microstep: u32,
    pub source_id: u32,
    pub seq: u64,
}

/// Policy for handling retro-events whose key precedes or equals the causal frontier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum RetroPolicy {
    /// Reject any event at or before the causal frontier.
    Reject,
    /// Explicitly reschedule the retro-event to `(frontier.t_ns + tick_ns, phase, 0, source_id, seq)`.
    RescheduleNextTick { tick_ns: u64 },
}

/// Domain payload of a scheduled discrete event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum SimEventPayload {
    /// Advance thermal plant by `dt_ns` under `power_w`.
    ThermalPlantStep {
        dt_ns: u64,
        #[serde(
            serialize_with = "crate::math::serialize_canonical_f64",
            deserialize_with = "crate::math::deserialize_canonical_f64"
        )]
        power_w: f64,
    },
    /// Sample temperature sensor and update observed telemetry.
    SensorSample,
    /// Trigger an autonomous EC thermal override check.
    EcThermalCheck {
        #[serde(
            serialize_with = "crate::math::serialize_canonical_f64",
            deserialize_with = "crate::math::deserialize_canonical_f64"
        )]
        threshold_c: f64,
        override_duty: i64,
    },
    /// Trigger a controller reconciliation tick.
    ControllerTick { label: String },
    /// Trigger `PrepareForSleep`.
    PrepareForSleep,
    /// Trigger host suspend advancement for `sleep_duration_ns`.
    SuspendAdvance { sleep_duration_ns: u64 },
    /// Trigger `ResumeReconciliation`.
    ResumeReconciliation,
    /// Run an oracle audit checkpoint.
    OracleAudit,
    /// Generic deterministic test/custom event.
    Custom { tag: String, value: i64 },
}

impl SimEventPayload {
    fn canonicalize(self) -> Self {
        match self {
            Self::ThermalPlantStep { dt_ns, power_w } => Self::ThermalPlantStep {
                dt_ns,
                power_w: canonicalize_f64(power_w),
            },
            Self::EcThermalCheck {
                threshold_c,
                override_duty,
            } => Self::EcThermalCheck {
                threshold_c: canonicalize_f64(threshold_c),
                override_duty,
            },
            other => other,
        }
    }
}

/// A scheduled discrete event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimEvent {
    pub key: EventKey,
    pub payload: SimEventPayload,
}

/// Errors produced when scheduling events.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum SchedulerError {
    #[error("retro-event rejected: attempted t_ns={attempted_t_ns} phase={attempted_phase:?} at frontier t_ns={frontier_t_ns} phase={frontier_phase:?}")]
    RetroEvent {
        attempted_t_ns: u64,
        attempted_phase: SimPhase,
        frontier_t_ns: u64,
        frontier_phase: SimPhase,
    },
    #[error("same-time microstep limit ({limit}) exceeded at t_ns={t_ns}")]
    SameTimeLimitExceeded { t_ns: u64, limit: u32 },
    #[error("event sequence exhausted for source_id={source_id}")]
    SequenceExhausted { source_id: u32 },
}

/// Serializable scheduler snapshot stored in `WorldSnapshot::scheduler_state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulerState {
    pub clock: ClockState,
    #[serde(default)]
    pub solver: BackwardEulerSolver,
    pub causal_frontier: Option<EventKey>,
    pub queue: Vec<SimEvent>,
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub source_seqs: BTreeMap<u32, u64>,
    pub same_time_count: u32,
    pub max_same_time_microsteps: u32,
    pub retro_policy: RetroPolicy,
    pub total_dispatched: u64,
}

impl SchedulerState {
    /// Fail-closed invariant validation for deserialized/restored `SchedulerState`.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_same_time_microsteps == 0 {
            return Err("invalid SchedulerState: max_same_time_microsteps must be > 0".to_owned());
        }
        if !self.solver.abs_tol.is_finite()
            || self.solver.abs_tol <= 0.0
            || !self.solver.rel_tol.is_finite()
            || self.solver.rel_tol <= 0.0
            || self.solver.max_iters == 0
        {
            return Err(
                "invalid SchedulerState: solver tolerances must be finite > 0 and max_iters > 0"
                    .to_owned(),
            );
        }
        if self.same_time_count > self.max_same_time_microsteps {
            return Err(format!(
                "invalid SchedulerState: same_time_count {} exceeds max_same_time_microsteps {}",
                self.same_time_count, self.max_same_time_microsteps
            ));
        }
        if let Some(frontier) = self.causal_frontier {
            let next_seq = self
                .source_seqs
                .get(&frontier.source_id)
                .copied()
                .unwrap_or(0);
            if next_seq <= frontier.seq {
                return Err(format!(
                    "invalid SchedulerState: source_seqs[{}]={} <= causal_frontier.seq={}",
                    frontier.source_id, next_seq, frontier.seq
                ));
            }
        }
        let mut prev_key: Option<EventKey> = None;
        for ev in &self.queue {
            if let Some(prev) = prev_key {
                if ev.key <= prev {
                    return Err(
                        "invalid SchedulerState: queue is not strictly sorted or contains duplicate EventKey"
                            .to_owned(),
                    );
                }
            }
            if let Some(frontier) = self.causal_frontier {
                if ev.key <= frontier {
                    return Err(format!(
                        "invalid SchedulerState: queued event at {}ns is at or behind causal_frontier {}ns",
                        ev.key.t_ns, frontier.t_ns
                    ));
                }
            }
            let next_seq = self
                .source_seqs
                .get(&ev.key.source_id)
                .copied()
                .unwrap_or(0);
            if next_seq <= ev.key.seq {
                return Err(format!(
                    "invalid SchedulerState: source_seqs[{}]={} <= queued event seq={}",
                    ev.key.source_id, next_seq, ev.key.seq
                ));
            }
            prev_key = Some(ev.key);
        }
        Ok(())
    }
}

/// Deterministic discrete-event scheduler backed strictly by `BTreeMap`.
#[derive(Debug, Clone, PartialEq)]
pub struct DeterministicScheduler {
    queue: BTreeMap<EventKey, SimEventPayload>,
    causal_frontier: Option<EventKey>,
    source_seqs: BTreeMap<u32, u64>,
    same_time_count: u32,
    max_same_time_microsteps: u32,
    retro_policy: RetroPolicy,
    total_dispatched: u64,
}

impl Default for DeterministicScheduler {
    fn default() -> Self {
        Self::new(1024, RetroPolicy::Reject)
    }
}

impl DeterministicScheduler {
    pub fn new(max_same_time_microsteps: u32, retro_policy: RetroPolicy) -> Self {
        Self {
            queue: BTreeMap::new(),
            causal_frontier: None,
            source_seqs: BTreeMap::new(),
            same_time_count: 0,
            max_same_time_microsteps: max_same_time_microsteps.max(1),
            retro_policy,
            total_dispatched: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub const fn causal_frontier(&self) -> Option<EventKey> {
        self.causal_frontier
    }

    pub const fn total_dispatched(&self) -> u64 {
        self.total_dispatched
    }

    pub fn set_retro_policy(&mut self, policy: RetroPolicy) {
        self.retro_policy = policy;
    }

    fn next_seq(&mut self, source_id: u32) -> Result<u64, SchedulerError> {
        let entry = self.source_seqs.entry(source_id).or_insert(0);
        let seq = *entry;
        let next = seq
            .checked_add(1)
            .ok_or(SchedulerError::SequenceExhausted { source_id })?;
        *entry = next;
        Ok(seq)
    }

    /// Schedules an event at `(t_ns, phase, microstep, source_id, seq)`.
    ///
    /// Enforces causal frontier monotonicity: closed phases at `frontier.t_ns` cannot be
    /// reopened, and timestamps `< frontier.t_ns` are rejected or rescheduled per `RetroPolicy`.
    pub fn schedule(
        &mut self,
        t_ns: u64,
        phase: SimPhase,
        microstep: u32,
        source_id: u32,
        payload: SimEventPayload,
    ) -> Result<EventKey, SchedulerError> {
        let mut target_t_ns = t_ns;
        let mut target_microstep = microstep;

        if let Some(frontier) = self.causal_frontier {
            let is_retro = target_t_ns < frontier.t_ns
                || (target_t_ns == frontier.t_ns && phase < frontier.phase)
                || (target_t_ns == frontier.t_ns
                    && phase == frontier.phase
                    && target_microstep <= frontier.microstep);

            if is_retro {
                match self.retro_policy {
                    RetroPolicy::Reject => {
                        return Err(SchedulerError::RetroEvent {
                            attempted_t_ns: t_ns,
                            attempted_phase: phase,
                            frontier_t_ns: frontier.t_ns,
                            frontier_phase: frontier.phase,
                        });
                    }
                    RetroPolicy::RescheduleNextTick { tick_ns } => {
                        let step = tick_ns.max(1);
                        target_t_ns =
                            frontier
                                .t_ns
                                .checked_add(step)
                                .ok_or(SchedulerError::RetroEvent {
                                    attempted_t_ns: t_ns,
                                    attempted_phase: phase,
                                    frontier_t_ns: frontier.t_ns,
                                    frontier_phase: frontier.phase,
                                })?;
                        target_microstep = 0;
                    }
                }
            }
        }

        let seq = self.next_seq(source_id)?;
        let key = EventKey {
            t_ns: target_t_ns,
            phase,
            microstep: target_microstep,
            source_id,
            seq,
        };
        self.queue.insert(key, payload.canonicalize());
        Ok(key)
    }

    /// Pops the next event only if its timestamp satisfies `t_ns <= max_t_ns`.
    pub fn pop_next_if_le(
        &mut self,
        clock: &mut SimClock,
        max_t_ns: u64,
    ) -> Result<Option<SimEvent>, Verdict> {
        self.pop_next_inner(clock, Some(max_t_ns))
    }

    /// Pops the next event in canonical `(t_ns, phase, microstep, source_id, seq)` order,
    /// advancing `clock` deterministically and enforcing the same-time microstep limit.
    pub fn pop_next(&mut self, clock: &mut SimClock) -> Result<Option<SimEvent>, Verdict> {
        self.pop_next_inner(clock, None)
    }

    fn pop_next_inner(
        &mut self,
        clock: &mut SimClock,
        max_t_ns: Option<u64>,
    ) -> Result<Option<SimEvent>, Verdict> {
        let Some(entry) = self.queue.first_entry() else {
            return Ok(None);
        };
        let key = *entry.key();
        if max_t_ns.is_some_and(|limit| key.t_ns > limit) {
            return Ok(None);
        }

        let next_same_time_count = if let Some(frontier) = self.causal_frontier {
            if key <= frontier {
                return Err(Verdict::InfrastructureError {
                    reason: InfraErrorReason::RetroEventRejected {
                        t_ns: key.t_ns,
                        frontier_t_ns: frontier.t_ns,
                    },
                });
            }
            if key.t_ns == frontier.t_ns {
                match self.same_time_count.checked_add(1) {
                    Some(c) if c <= self.max_same_time_microsteps => c,
                    _ => {
                        return Err(Verdict::InfrastructureError {
                            reason: InfraErrorReason::SameTimeMicrostepLimitExceeded {
                                t_ns: key.t_ns,
                                limit: self.max_same_time_microsteps,
                            },
                        });
                    }
                }
            } else {
                0
            }
        } else {
            0
        };

        let (key, payload) = entry.remove_entry();
        self.same_time_count = next_same_time_count;

        let cur_awake = clock.awake_now().as_nanos();
        if key.t_ns > cur_awake {
            clock.advance_awake(key.t_ns - cur_awake);
        }

        self.causal_frontier = Some(key);
        self.total_dispatched = self.total_dispatched.saturating_add(1);
        Ok(Some(SimEvent { key, payload }))
    }

    /// Peeks at the timestamp of the next queued event without popping it.
    pub fn peek_next_time(&self) -> Option<u64> {
        self.queue.keys().next().map(|k| k.t_ns)
    }

    /// Captures full serializable scheduler + clock state for `WorldSnapshot`.
    pub fn snapshot_state(&self, clock: &SimClock) -> SchedulerState {
        self.snapshot_state_with_solver(clock, BackwardEulerSolver::default())
    }

    /// Captures full serializable scheduler + clock + solver state for `WorldSnapshot`.
    pub fn snapshot_state_with_solver(
        &self,
        clock: &SimClock,
        solver: BackwardEulerSolver,
    ) -> SchedulerState {
        let queue = self
            .queue
            .iter()
            .map(|(k, v)| SimEvent {
                key: *k,
                payload: v.clone().canonicalize(),
            })
            .collect();
        SchedulerState {
            clock: clock.snapshot_state(),
            solver: solver.canonicalized(),
            causal_frontier: self.causal_frontier,
            queue,
            source_seqs: self.source_seqs.clone(),
            same_time_count: self.same_time_count,
            max_same_time_microsteps: self.max_same_time_microsteps,
            retro_policy: self.retro_policy,
            total_dispatched: self.total_dispatched,
        }
    }

    /// Restores scheduler and clock state bit-for-bit from `SchedulerState`.
    pub fn from_state(state: &SchedulerState) -> (Self, SimClock) {
        let mut queue = BTreeMap::new();
        for ev in &state.queue {
            queue.insert(ev.key, ev.payload.clone().canonicalize());
        }
        let sched = Self {
            queue,
            causal_frontier: state.causal_frontier,
            source_seqs: state.source_seqs.clone(),
            same_time_count: state.same_time_count,
            max_same_time_microsteps: state.max_same_time_microsteps.max(1),
            retro_policy: state.retro_policy,
            total_dispatched: state.total_dispatched,
        };
        let clock = SimClock::from_state(state.clock);
        (sched, clock)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reschedule_next_tick_rejects_u64_max_overflow_without_mutating_queue() {
        let mut clock = SimClock::new([0x11; 16], 0, 0, 0);
        let mut sched =
            DeterministicScheduler::new(16, RetroPolicy::RescheduleNextTick { tick_ns: 10 });

        // Advance causal frontier to u64::MAX - 5 so frontier.t_ns + 10 overflows u64.
        let frontier_t = u64::MAX - 5;
        sched
            .schedule(
                frontier_t,
                SimPhase::PlantStep,
                0,
                1,
                SimEventPayload::SensorSample,
            )
            .expect("initial schedule at frontier_t");
        let popped = sched
            .pop_next(&mut clock)
            .expect("pop_next succeeds")
            .expect("event present");
        assert_eq!(popped.key.t_ns, frontier_t);

        let err = sched
            .schedule(
                frontier_t - 1,
                SimPhase::PlantStep,
                0,
                1,
                SimEventPayload::SensorSample,
            )
            .expect_err("rescheduling past u64::MAX must fail closed");
        assert_eq!(
            err,
            SchedulerError::RetroEvent {
                attempted_t_ns: frontier_t - 1,
                attempted_phase: SimPhase::PlantStep,
                frontier_t_ns: frontier_t,
                frontier_phase: SimPhase::PlantStep,
            }
        );
        assert!(sched.is_empty(), "failed reschedule must not mutate queue");
    }
}
