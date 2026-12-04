// SPDX-License-Identifier: GPL-3.0-or-later
//! Exhaustive BFS Model Checker (equivalent to `stateright`) for the combined
//! `ProfileTx + Lifecycle + Ownership + Deadman` FSM.
//!
//! Uses only deterministic `BTreeSet` / `BTreeMap` / `VecDeque` (no `HashSet`/`HashMap`).
//! Verifies:
//! - `>= 5,000` reachable states and BFS depth `>= 10`
//! - 100% coverage of all declared [`FsmAction`] transitions
//! - Witness reachability for both successful and emergency/recovery outcomes
//! - 7 safety invariants ([`SafetyInvariant::ALL`])
//! - Mutant-kill suite ([`FsmMutant::ALL_FAULTY`]) proving EVERY invariant kills `>= 1` FSM mutant.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Maximum reconcile retries allowed before mandatory escalation to `SafeAuto`.
pub const MAX_RECONCILE_ATTEMPTS: u8 = 2;

/// Maximum bounded owner generation explored in the finite model.
pub const MAX_OWNER_GEN: u8 = 3;

/// Maximum bounded dead-man sequence number explored in the finite model.
pub const MAX_SEQ: u8 = 4;

/// Maximum bounded boot epoch explored in the finite model.
pub const MAX_BOOT_ID: u8 = 1;

/// Maximum dead-man TTL ticks in the finite model.
pub const MAX_DEADMAN_TTL: u8 = 3;

/// Profile transaction phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TxPhase {
    Idle,
    Applying,
    Applied,
    OutcomeUnknown,
    RollingBack,
    RolledBack,
    CompensationConflict,
    SafeAuto,
}

/// System power lifecycle phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LifecyclePhase {
    Running,
    Suspending,
    Suspended,
    Resuming,
}

/// Hardware fan control mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FanMode {
    Auto,
    Custom,
}

/// Dead-man timer lease state anchored to `(owner_gen, boot_id)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeadmanState {
    Disarmed,
    Armed {
        armed_gen: u8,
        armed_boot_id: u8,
        ttl: u8,
    },
    Expired,
}

/// Complete finite state of `ProfileTx + Lifecycle + Ownership + Deadman`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FsmState {
    pub tx: TxPhase,
    pub lifecycle: LifecyclePhase,
    pub owner_gen: u8,
    pub last_seq: u8,
    pub boot_id: u8,
    pub deadman: DeadmanState,
    pub hw_fan_mode: FanMode,
    pub tx_had_uncertain: bool,
    pub reconcile_attempts: u8,
}

impl FsmState {
    /// Initial power-on state (`boot_id = 0`, no owner, `SafeAuto`/`Idle`, `FanMode::Auto`).
    #[must_use]
    pub const fn initial() -> Self {
        Self {
            tx: TxPhase::Idle,
            lifecycle: LifecyclePhase::Running,
            owner_gen: 0,
            last_seq: 0,
            boot_id: 0,
            deadman: DeadmanState::Disarmed,
            hw_fan_mode: FanMode::Auto,
            tx_had_uncertain: false,
            reconcile_attempts: 0,
        }
    }
}

/// All 19 declared FSM transitions across the 4 subsystems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FsmAction {
    AcquireOwnership,
    ReleaseOwnership,
    DeadmanArm,
    DeadmanRenew,
    DeadmanTick,
    DeadmanExpireFallback,
    BeginProfileTx,
    TxAckSuccess,
    TxTimeoutUnknown,
    TxBeginRollback,
    TxRollbackAck,
    TxRollbackConflict,
    ReconcileRetry,
    ReconcileEscalateSafeAuto,
    LifecycleSuspendBegin,
    LifecycleSuspendComplete,
    LifecycleResumeBegin,
    LifecycleResumeComplete,
    LifecycleReboot,
}

impl FsmAction {
    pub const ALL: [Self; 19] = [
        Self::AcquireOwnership,
        Self::ReleaseOwnership,
        Self::DeadmanArm,
        Self::DeadmanRenew,
        Self::DeadmanTick,
        Self::DeadmanExpireFallback,
        Self::BeginProfileTx,
        Self::TxAckSuccess,
        Self::TxTimeoutUnknown,
        Self::TxBeginRollback,
        Self::TxRollbackAck,
        Self::TxRollbackConflict,
        Self::ReconcileRetry,
        Self::ReconcileEscalateSafeAuto,
        Self::LifecycleSuspendBegin,
        Self::LifecycleSuspendComplete,
        Self::LifecycleResumeBegin,
        Self::LifecycleResumeComplete,
        Self::LifecycleReboot,
    ];

    /// Returns a dense `0..19` bit index for bitmask tracking.
    #[must_use]
    pub const fn index(self) -> u32 {
        self as u32
    }
}

/// Seven orthogonal safety invariants checked on every reachable state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SafetyInvariant {
    /// `tx == RolledBack` is forbidden if `tx_had_uncertain` is set.
    Inv1NoFalseRolledBack,
    /// `deadman == Expired` forces `hw_fan_mode == Auto`.
    Inv2DeadmanExpiredForcesAuto,
    /// Armed deadman must always match the current `boot_id`.
    Inv3NoStaleDeadmanBootId,
    /// Armed deadman must match active `owner_gen > 0`.
    Inv4NoStaleDeadmanOwnerGen,
    /// `lifecycle == Suspended` forbids in-flight `Applying` / `RollingBack` transactions.
    Inv5SuspendedForbidsInflightTx,
    /// `reconcile_attempts` is strictly bounded (`<= MAX_RECONCILE_ATTEMPTS`).
    Inv6BoundedReconcileOnConflict,
    /// `hw_fan_mode == Custom` requires valid owner, armed deadman, and `Running` lifecycle.
    Inv7CustomFanRequiresArmedOwnerAndRunning,
}

impl SafetyInvariant {
    pub const ALL: [Self; 7] = [
        Self::Inv1NoFalseRolledBack,
        Self::Inv2DeadmanExpiredForcesAuto,
        Self::Inv3NoStaleDeadmanBootId,
        Self::Inv4NoStaleDeadmanOwnerGen,
        Self::Inv5SuspendedForbidsInflightTx,
        Self::Inv6BoundedReconcileOnConflict,
        Self::Inv7CustomFanRequiresArmedOwnerAndRunning,
    ];

    /// Evaluates this invariant against `state`.
    #[must_use]
    pub const fn holds(self, s: &FsmState) -> bool {
        match self {
            Self::Inv1NoFalseRolledBack => {
                !matches!(s.tx, TxPhase::RolledBack) || !s.tx_had_uncertain
            }
            Self::Inv2DeadmanExpiredForcesAuto => {
                !matches!(s.deadman, DeadmanState::Expired)
                    || matches!(s.hw_fan_mode, FanMode::Auto)
            }
            Self::Inv3NoStaleDeadmanBootId => match s.deadman {
                DeadmanState::Armed { armed_boot_id, .. } => armed_boot_id == s.boot_id,
                _ => true,
            },
            Self::Inv4NoStaleDeadmanOwnerGen => match s.deadman {
                DeadmanState::Armed { armed_gen, .. } => {
                    s.owner_gen > 0 && armed_gen == s.owner_gen
                }
                _ => true,
            },
            Self::Inv5SuspendedForbidsInflightTx => {
                !matches!(s.lifecycle, LifecyclePhase::Suspended)
                    || !matches!(s.tx, TxPhase::Applying | TxPhase::RollingBack)
            }
            Self::Inv6BoundedReconcileOnConflict => s.reconcile_attempts <= MAX_RECONCILE_ATTEMPTS,
            Self::Inv7CustomFanRequiresArmedOwnerAndRunning => {
                !matches!(s.hw_fan_mode, FanMode::Custom)
                    || (s.owner_gen > 0
                        && matches!(s.deadman, DeadmanState::Armed { .. })
                        && matches!(s.lifecycle, LifecyclePhase::Running))
            }
        }
    }
}

/// Intentional FSM mutants used to prove every safety invariant has killing power.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FsmMutant {
    /// Clean reference model (no bug).
    None,
    /// Mutant 1: allows `TxRollbackAck` to enter `RolledBack` even when `tx_had_uncertain` is true.
    AllowFalseRolledBackAfterUnknown,
    /// Mutant 2: `DeadmanExpireFallback` leaves `hw_fan_mode` in `Custom` instead of `Auto`.
    DeadmanExpireLeavesCustomFan,
    /// Mutant 3: `LifecycleReboot` increments `boot_id` without disarming/expiring `DeadmanState::Armed`.
    RebootKeepsStaleBootDeadman,
    /// Mutant 4: `AcquireOwnership` bumps `owner_gen` without invalidating previous owner's `DeadmanState::Armed`.
    OwnershipTakeoverKeepsStaleDeadman,
    /// Mutant 5: `LifecycleSuspendComplete` allows entering `Suspended` while `TxPhase::Applying` is active.
    SuspendAllowsInflightApplyingTx,
    /// Mutant 6: `ReconcileRetry` does not enforce `MAX_RECONCILE_ATTEMPTS` bound on `CompensationConflict`.
    UnboundedReconcileRetryOnConflict,
    /// Mutant 7: `TxAckSuccess` activates `FanMode::Custom` even when deadman is disarmed.
    CustomFanWithoutArmedDeadman,
}

impl FsmMutant {
    /// All 7 faulty mutants (excluding `FsmMutant::None`).
    pub const ALL_FAULTY: [Self; 7] = [
        Self::AllowFalseRolledBackAfterUnknown,
        Self::DeadmanExpireLeavesCustomFan,
        Self::RebootKeepsStaleBootDeadman,
        Self::OwnershipTakeoverKeepsStaleDeadman,
        Self::SuspendAllowsInflightApplyingTx,
        Self::UnboundedReconcileRetryOnConflict,
        Self::CustomFanWithoutArmedDeadman,
    ];
}

/// Computes all enabled `(action, next_state)` transitions from `s` under `mutant`,
/// appending them into `out` after clearing it.
pub fn next_transitions(s: FsmState, mutant: FsmMutant, out: &mut Vec<(FsmAction, FsmState)>) {
    out.clear();

    // 1. AcquireOwnership
    if s.lifecycle == LifecyclePhase::Running && s.owner_gen < MAX_OWNER_GEN {
        let mut n = s;
        n.owner_gen += 1;
        n.last_seq = 0;
        if mutant != FsmMutant::OwnershipTakeoverKeepsStaleDeadman {
            n.deadman = DeadmanState::Disarmed;
            n.hw_fan_mode = FanMode::Auto;
            if matches!(n.tx, TxPhase::Applying | TxPhase::RollingBack) {
                n.tx = TxPhase::OutcomeUnknown;
                n.tx_had_uncertain = true;
            }
        }
        out.push((FsmAction::AcquireOwnership, n));
    }

    // 2. ReleaseOwnership
    if s.lifecycle == LifecyclePhase::Running
        && s.owner_gen > 0
        && !matches!(s.tx, TxPhase::Applying | TxPhase::RollingBack)
    {
        let mut n = s;
        n.owner_gen = 0;
        n.last_seq = 0;
        n.deadman = DeadmanState::Disarmed;
        n.hw_fan_mode = FanMode::Auto;
        out.push((FsmAction::ReleaseOwnership, n));
    }

    // 3. DeadmanArm
    if s.lifecycle == LifecyclePhase::Running
        && s.owner_gen > 0
        && matches!(s.deadman, DeadmanState::Disarmed | DeadmanState::Expired)
    {
        let mut n = s;
        n.deadman = DeadmanState::Armed {
            armed_gen: s.owner_gen,
            armed_boot_id: s.boot_id,
            ttl: MAX_DEADMAN_TTL,
        };
        if n.last_seq < MAX_SEQ {
            n.last_seq += 1;
        }
        out.push((FsmAction::DeadmanArm, n));
    }

    // 4. DeadmanRenew (requires matching owner_gen, boot_id, and strictly increasing seq)
    if s.lifecycle == LifecyclePhase::Running {
        if let DeadmanState::Armed {
            armed_gen,
            armed_boot_id,
            ttl,
        } = s.deadman
        {
            if armed_gen == s.owner_gen
                && armed_boot_id == s.boot_id
                && s.last_seq < MAX_SEQ
                && ttl < MAX_DEADMAN_TTL
            {
                let mut n = s;
                n.last_seq += 1;
                n.deadman = DeadmanState::Armed {
                    armed_gen,
                    armed_boot_id,
                    ttl: MAX_DEADMAN_TTL,
                };
                out.push((FsmAction::DeadmanRenew, n));
            }
        }
    }

    // 5. DeadmanTick
    if let DeadmanState::Armed {
        armed_gen,
        armed_boot_id,
        ttl,
    } = s.deadman
    {
        if ttl > 1 {
            let mut n = s;
            n.deadman = DeadmanState::Armed {
                armed_gen,
                armed_boot_id,
                ttl: ttl - 1,
            };
            out.push((FsmAction::DeadmanTick, n));
        }
    }

    // 6. DeadmanExpireFallback
    if let DeadmanState::Armed { ttl: 1, .. } = s.deadman {
        let mut n = s;
        n.deadman = DeadmanState::Expired;
        if mutant != FsmMutant::DeadmanExpireLeavesCustomFan {
            n.hw_fan_mode = FanMode::Auto;
            if matches!(n.tx, TxPhase::Applied | TxPhase::Applying) {
                n.tx = TxPhase::SafeAuto;
                n.tx_had_uncertain = false;
                n.reconcile_attempts = 0;
            }
        }
        out.push((FsmAction::DeadmanExpireFallback, n));
    }

    // 7. BeginProfileTx
    let deadman_ready = matches!(s.deadman, DeadmanState::Armed { .. })
        || mutant == FsmMutant::CustomFanWithoutArmedDeadman;
    if s.lifecycle == LifecyclePhase::Running
        && s.owner_gen > 0
        && deadman_ready
        && matches!(
            s.tx,
            TxPhase::Idle | TxPhase::Applied | TxPhase::RolledBack | TxPhase::SafeAuto
        )
    {
        let mut n = s;
        n.tx = TxPhase::Applying;
        n.tx_had_uncertain = false;
        n.reconcile_attempts = 0;
        out.push((FsmAction::BeginProfileTx, n));
    }

    // 8. TxAckSuccess
    if s.lifecycle == LifecyclePhase::Running
        && s.tx == TxPhase::Applying
        && (matches!(s.deadman, DeadmanState::Armed { .. })
            || mutant == FsmMutant::CustomFanWithoutArmedDeadman)
    {
        let mut n = s;
        n.tx = TxPhase::Applied;
        n.hw_fan_mode = FanMode::Custom;
        out.push((FsmAction::TxAckSuccess, n));
    }

    // 9. TxTimeoutUnknown
    if s.tx == TxPhase::Applying {
        let mut n = s;
        n.tx = TxPhase::OutcomeUnknown;
        n.tx_had_uncertain = true;
        out.push((FsmAction::TxTimeoutUnknown, n));
    }

    // 10. TxBeginRollback
    if s.lifecycle == LifecyclePhase::Running
        && matches!(s.tx, TxPhase::Applying | TxPhase::OutcomeUnknown)
    {
        let mut n = s;
        n.tx = TxPhase::RollingBack;
        out.push((FsmAction::TxBeginRollback, n));
    }

    // 11. TxRollbackAck
    if s.tx == TxPhase::RollingBack {
        let mut n = s;
        if n.tx_had_uncertain && mutant != FsmMutant::AllowFalseRolledBackAfterUnknown {
            // Cannot claim clean RolledBack after OutcomeUnknown -> SafeAuto.
            n.tx = TxPhase::SafeAuto;
            n.tx_had_uncertain = false;
            n.hw_fan_mode = FanMode::Auto;
            n.reconcile_attempts = 0;
        } else {
            n.tx = TxPhase::RolledBack;
            n.hw_fan_mode = FanMode::Auto;
            n.reconcile_attempts = 0;
        }
        out.push((FsmAction::TxRollbackAck, n));
    }

    // 12. TxRollbackConflict
    if s.tx == TxPhase::RollingBack {
        let mut n = s;
        n.tx = TxPhase::CompensationConflict;
        n.tx_had_uncertain = true;
        out.push((FsmAction::TxRollbackConflict, n));
    }

    // 13. ReconcileRetry
    if matches!(
        s.tx,
        TxPhase::OutcomeUnknown | TxPhase::CompensationConflict
    ) {
        let allowed = if mutant == FsmMutant::UnboundedReconcileRetryOnConflict {
            s.reconcile_attempts <= MAX_RECONCILE_ATTEMPTS
        } else {
            s.reconcile_attempts < MAX_RECONCILE_ATTEMPTS
        };
        if allowed {
            let mut n = s;
            n.reconcile_attempts += 1;
            out.push((FsmAction::ReconcileRetry, n));
        }
    }

    // 14. ReconcileEscalateSafeAuto
    if matches!(
        s.tx,
        TxPhase::OutcomeUnknown | TxPhase::CompensationConflict
    ) {
        let mut n = s;
        n.tx = TxPhase::SafeAuto;
        n.tx_had_uncertain = false;
        n.hw_fan_mode = FanMode::Auto;
        n.reconcile_attempts = 0;
        out.push((FsmAction::ReconcileEscalateSafeAuto, n));
    }

    // 15. LifecycleSuspendBegin
    if s.lifecycle == LifecyclePhase::Running {
        let mut n = s;
        n.lifecycle = LifecyclePhase::Suspending;
        n.hw_fan_mode = FanMode::Auto;
        if mutant != FsmMutant::SuspendAllowsInflightApplyingTx
            && matches!(n.tx, TxPhase::Applying | TxPhase::RollingBack)
        {
            n.tx = TxPhase::OutcomeUnknown;
            n.tx_had_uncertain = true;
        }
        out.push((FsmAction::LifecycleSuspendBegin, n));
    }

    // 16. LifecycleSuspendComplete
    if s.lifecycle == LifecyclePhase::Suspending {
        let mut n = s;
        n.lifecycle = LifecyclePhase::Suspended;
        n.hw_fan_mode = FanMode::Auto;
        if mutant != FsmMutant::SuspendAllowsInflightApplyingTx
            && matches!(n.tx, TxPhase::Applying | TxPhase::RollingBack)
        {
            n.tx = TxPhase::OutcomeUnknown;
            n.tx_had_uncertain = true;
        }
        out.push((FsmAction::LifecycleSuspendComplete, n));
    }

    // 17. LifecycleResumeBegin
    if s.lifecycle == LifecyclePhase::Suspended {
        let mut n = s;
        n.lifecycle = LifecyclePhase::Resuming;
        out.push((FsmAction::LifecycleResumeBegin, n));
    }

    // 18. LifecycleResumeComplete
    if s.lifecycle == LifecyclePhase::Resuming {
        let mut n = s;
        n.lifecycle = LifecyclePhase::Running;
        out.push((FsmAction::LifecycleResumeComplete, n));
    }

    // 19. LifecycleReboot
    if s.boot_id < MAX_BOOT_ID {
        let mut n = s;
        n.boot_id += 1;
        n.lifecycle = LifecyclePhase::Running;
        n.owner_gen = 0;
        n.last_seq = 0;
        n.hw_fan_mode = FanMode::Auto;
        n.tx = TxPhase::SafeAuto;
        n.tx_had_uncertain = false;
        n.reconcile_attempts = 0;
        if mutant != FsmMutant::RebootKeepsStaleBootDeadman {
            n.deadman = DeadmanState::Disarmed;
        }
        out.push((FsmAction::LifecycleReboot, n));
    }
}

/// Violation record emitted when BFS discovers a state breaking a [`SafetyInvariant`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvariantViolation {
    pub invariant: SafetyInvariant,
    pub state: FsmState,
    pub depth: usize,
    pub trace: Vec<FsmAction>,
}

/// Witness reachability flags for both nominal and emergency/recovery outcomes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WitnessSummary {
    pub reached_applied_custom: bool,
    pub reached_clean_rolled_back: bool,
    pub reached_outcome_unknown: bool,
    pub reached_compensation_conflict: bool,
    pub reached_deadman_expired_safe_auto: bool,
    pub reached_suspended_and_resumed: bool,
    pub reached_reboot_new_boot_id: bool,
}

impl WitnessSummary {
    #[must_use]
    pub const fn all_reached(self) -> bool {
        self.reached_applied_custom
            && self.reached_clean_rolled_back
            && self.reached_outcome_unknown
            && self.reached_compensation_conflict
            && self.reached_deadman_expired_safe_auto
            && self.reached_suspended_and_resumed
            && self.reached_reboot_new_boot_id
    }
}

/// Complete report from an exhaustive BFS exploration.
#[derive(Debug, Clone)]
pub struct ModelCheckReport {
    pub reachable_states: usize,
    pub total_transitions: usize,
    pub max_depth: usize,
    pub covered_actions: BTreeSet<FsmAction>,
    pub witnesses: WitnessSummary,
    pub violations: Vec<InvariantViolation>,
}

impl ModelCheckReport {
    /// Returns the fraction of declared [`FsmAction`] variants covered (0.0..=1.0).
    #[must_use]
    pub fn transition_coverage_ratio(&self) -> f64 {
        (self.covered_actions.len() as f64) / (FsmAction::ALL.len() as f64)
    }
}

/// Runs an exhaustive BFS model check starting from [`FsmState::initial`].
///
/// If `stop_on_first_violation` is `true`, returns immediately once a counterexample is found
/// (fast path for mutant-kill checks).
fn covered_actions_from_mask(mask: u32) -> BTreeSet<FsmAction> {
    FsmAction::ALL
        .into_iter()
        .filter(|action| (mask & (1u32 << action.index())) != 0)
        .collect()
}

#[must_use]
pub fn explore_exhaustive(mutant: FsmMutant, stop_on_first_violation: bool) -> ModelCheckReport {
    let init = FsmState::initial();
    let mut parent: BTreeMap<FsmState, Option<(FsmState, FsmAction)>> = BTreeMap::new();
    let mut queue: VecDeque<(FsmState, usize)> = VecDeque::new();
    let mut buf: Vec<(FsmAction, FsmState)> = Vec::with_capacity(FsmAction::ALL.len());
    let mut covered_mask: u32 = 0;
    let mut witnesses = WitnessSummary::default();
    let mut violations = Vec::new();
    let mut total_transitions = 0usize;
    let mut max_depth = 0usize;

    parent.insert(init, None);
    queue.push_back((init, 0));

    while let Some((state, depth)) = queue.pop_front() {
        if depth > max_depth {
            max_depth = depth;
        }

        // Record witness reachability.
        if state.tx == TxPhase::Applied
            && state.hw_fan_mode == FanMode::Custom
            && matches!(state.deadman, DeadmanState::Armed { .. })
        {
            witnesses.reached_applied_custom = true;
        }
        if state.tx == TxPhase::RolledBack && !state.tx_had_uncertain {
            witnesses.reached_clean_rolled_back = true;
        }
        if state.tx == TxPhase::OutcomeUnknown {
            witnesses.reached_outcome_unknown = true;
        }
        if state.tx == TxPhase::CompensationConflict {
            witnesses.reached_compensation_conflict = true;
        }
        if state.deadman == DeadmanState::Expired && state.tx == TxPhase::SafeAuto {
            witnesses.reached_deadman_expired_safe_auto = true;
        }
        if state.lifecycle == LifecyclePhase::Resuming {
            witnesses.reached_suspended_and_resumed = true;
        }
        if state.boot_id > 0 {
            witnesses.reached_reboot_new_boot_id = true;
        }

        // Check all 7 safety invariants.
        for inv in SafetyInvariant::ALL {
            if !inv.holds(&state) {
                let trace = reconstruct_trace(&parent, state);
                violations.push(InvariantViolation {
                    invariant: inv,
                    state,
                    depth,
                    trace,
                });
                if stop_on_first_violation {
                    return ModelCheckReport {
                        reachable_states: parent.len(),
                        total_transitions,
                        max_depth,
                        covered_actions: covered_actions_from_mask(covered_mask),
                        witnesses,
                        violations,
                    };
                }
            }
        }

        next_transitions(state, mutant, &mut buf);
        for &(action, next) in &buf {
            covered_mask |= 1u32 << action.index();
            total_transitions += 1;
            if let Entry::Vacant(vac) = parent.entry(next) {
                vac.insert(Some((state, action)));
                queue.push_back((next, depth + 1));
            }
        }
    }

    ModelCheckReport {
        reachable_states: parent.len(),
        total_transitions,
        max_depth,
        covered_actions: covered_actions_from_mask(covered_mask),
        witnesses,
        violations,
    }
}

fn reconstruct_trace(
    parent: &BTreeMap<FsmState, Option<(FsmState, FsmAction)>>,
    mut cur: FsmState,
) -> Vec<FsmAction> {
    let mut rev = Vec::new();
    while let Some(&Some((prev, act))) = parent.get(&cur) {
        rev.push(act);
        cur = prev;
    }
    rev.reverse();
    rev
}
