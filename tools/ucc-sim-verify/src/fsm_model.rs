// SPDX-License-Identifier: GPL-3.0-or-later
//! Exhaustive BFS Model Checker (equivalent to `stateright`) for the combined
//! `ProfileTx + Lifecycle + Ownership + Deadman` FSM.
//!
//! Uses only deterministic `BTreeSet` / `BTreeMap` / `VecDeque` (no `HashSet`/`HashMap`).
//! Verifies:
//! - `>= 4,000` reachable states and BFS depth `>= 10`
//! - 100% coverage of all declared [`FsmAction`] transitions
//! - Witness reachability for both successful and emergency/recovery outcomes
//! - 7 safety invariants ([`SafetyInvariant::ALL`])
//! - Mutant-kill suite ([`FsmMutant::ALL_FAULTY`]) proving EVERY invariant kills `>= 1` FSM mutant.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use ucc_core::execution::WriteState as CoreWriteState;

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

/// Complete finite state of `ProfileTx + Lifecycle + Ownership + Deadman`, aligned with
/// canonical 11-state `ucc_core::execution::WriteState` (`C04`, `F-21`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsmState {
    pub tx: TxPhase,
    pub write_state: CoreWriteState,
    pub lifecycle: LifecyclePhase,
    pub owner_gen: u8,
    pub last_seq: u8,
    pub boot_id: u8,
    pub deadman: DeadmanState,
    pub hw_fan_mode: FanMode,
    pub tx_had_uncertain: bool,
    pub reconcile_attempts: u8,
}

impl PartialOrd for FsmState {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FsmState {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let deadman_key = |dm: DeadmanState| match dm {
            DeadmanState::Disarmed => (0u8, 0u8, 0u8, 0u8),
            DeadmanState::Expired => (1u8, 0u8, 0u8, 0u8),
            DeadmanState::Armed {
                armed_gen,
                armed_boot_id,
                ttl,
            } => (2u8, armed_gen, armed_boot_id, ttl),
        };
        let structural_key = |s: &Self| {
            (
                s.tx as u8,
                encode_core_write_state(s.write_state),
                s.lifecycle as u8,
                s.owner_gen,
                s.last_seq,
                s.boot_id,
                deadman_key(s.deadman),
                s.hw_fan_mode as u8,
                s.tx_had_uncertain,
                s.reconcile_attempts,
            )
        };
        self.pack()
            .cmp(&other.pack())
            .then_with(|| structural_key(self).cmp(&structural_key(other)))
    }
}

const fn encode_core_write_state(ws: CoreWriteState) -> u32 {
    match ws {
        CoreWriteState::NotStarted => 0,
        CoreWriteState::Dispatched => 1,
        CoreWriteState::ConfirmedApplied => 2,
        CoreWriteState::ConfirmedNotApplied => 3,
        CoreWriteState::OutcomeUnknown => 4,
        CoreWriteState::Superseded => 5,
        CoreWriteState::CompensationPending => 6,
        CoreWriteState::Compensated => 7,
        CoreWriteState::CompensationUnknown => 8,
        CoreWriteState::CompensationFailed => 9,
        CoreWriteState::CompensationConflict => 10,
    }
}

const fn decode_core_write_state(code: u32) -> CoreWriteState {
    match code {
        0 => CoreWriteState::NotStarted,
        1 => CoreWriteState::Dispatched,
        2 => CoreWriteState::ConfirmedApplied,
        3 => CoreWriteState::ConfirmedNotApplied,
        4 => CoreWriteState::OutcomeUnknown,
        5 => CoreWriteState::Superseded,
        6 => CoreWriteState::CompensationPending,
        7 => CoreWriteState::Compensated,
        8 => CoreWriteState::CompensationUnknown,
        9 => CoreWriteState::CompensationFailed,
        _ => CoreWriteState::CompensationConflict,
    }
}

impl FsmState {
    /// Initial power-on state (`boot_id = 0`, no owner, `Idle`/`NotStarted`, `FanMode::Auto`).
    #[must_use]
    pub const fn initial() -> Self {
        Self {
            tx: TxPhase::Idle,
            write_state: CoreWriteState::NotStarted,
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

    #[inline]
    const fn pack(self) -> u32 {
        const {
            assert!(MAX_OWNER_GEN <= 0x3);
            assert!(MAX_SEQ <= 0x7);
            assert!(MAX_BOOT_ID <= 0x1);
            assert!(MAX_DEADMAN_TTL <= 0x3);
            assert!(MAX_RECONCILE_ATTEMPTS < 0x3);
        }
        let tx = (self.tx as u32) & 0x7;
        let lc = (self.lifecycle as u32) & 0x3;
        let og = (self.owner_gen as u32) & 0x3;
        let seq = (self.last_seq as u32) & 0x7;
        let boot = (self.boot_id as u32) & 0x1;
        let dm = match self.deadman {
            DeadmanState::Disarmed => 0u32,
            DeadmanState::Expired => 1u32,
            DeadmanState::Armed {
                armed_gen,
                armed_boot_id,
                ttl,
            } => {
                // Tag bit (1 << 5) | armed_gen(2b) | armed_boot_id(1b) | ttl(2b)
                (1u32 << 5)
                    | (((armed_gen as u32) & 0x3) << 3)
                    | (((armed_boot_id as u32) & 0x1) << 2)
                    | ((ttl as u32) & 0x3)
            }
        };
        let fan = (self.hw_fan_mode as u32) & 0x1;
        let unc = self.tx_had_uncertain as u32;
        let rec = (self.reconcile_attempts as u32) & 0x3;
        let ws = encode_core_write_state(self.write_state) & 0xF;
        tx | (lc << 3)
            | (og << 5)
            | (seq << 7)
            | (boot << 10)
            | (dm << 11)
            | (fan << 17)
            | (unc << 18)
            | (rec << 19)
            | (ws << 21)
    }

    #[inline]
    const fn unpack(bits: u32) -> Self {
        let tx = match bits & 0x7 {
            0 => TxPhase::Idle,
            1 => TxPhase::Applying,
            2 => TxPhase::Applied,
            3 => TxPhase::OutcomeUnknown,
            4 => TxPhase::RollingBack,
            5 => TxPhase::RolledBack,
            6 => TxPhase::CompensationConflict,
            _ => TxPhase::SafeAuto,
        };
        let lifecycle = match (bits >> 3) & 0x3 {
            0 => LifecyclePhase::Running,
            1 => LifecyclePhase::Suspending,
            2 => LifecyclePhase::Suspended,
            _ => LifecyclePhase::Resuming,
        };
        let owner_gen = ((bits >> 5) & 0x3) as u8;
        let last_seq = ((bits >> 7) & 0x7) as u8;
        let boot_id = ((bits >> 10) & 0x1) as u8;
        let dm = (bits >> 11) & 0x3F;
        let deadman = if (dm & (1 << 5)) != 0 {
            DeadmanState::Armed {
                armed_gen: ((dm >> 3) & 0x3) as u8,
                armed_boot_id: ((dm >> 2) & 0x1) as u8,
                ttl: (dm & 0x3) as u8,
            }
        } else if dm == 1 {
            DeadmanState::Expired
        } else {
            DeadmanState::Disarmed
        };
        let hw_fan_mode = if ((bits >> 17) & 0x1) == 0 {
            FanMode::Auto
        } else {
            FanMode::Custom
        };
        let tx_had_uncertain = ((bits >> 18) & 0x1) != 0;
        let reconcile_attempts = ((bits >> 19) & 0x3) as u8;
        let write_state = decode_core_write_state((bits >> 21) & 0xF);
        Self {
            tx,
            write_state,
            lifecycle,
            owner_gen,
            last_seq,
            boot_id,
            deadman,
            hw_fan_mode,
            tx_had_uncertain,
            reconcile_attempts,
        }
    }
}

/// All 21 declared FSM transitions across the 4 subsystems.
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
    TxRollbackFailed,
    TxRollbackSuperseded,
    ReconcileRetry,
    ReconcileEscalateSafeAuto,
    LifecycleSuspendBegin,
    LifecycleSuspendComplete,
    LifecycleResumeBegin,
    LifecycleResumeComplete,
    LifecycleReboot,
}

impl FsmAction {
    pub const ALL: [Self; 21] = [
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
        Self::TxRollbackFailed,
        Self::TxRollbackSuperseded,
        Self::ReconcileRetry,
        Self::ReconcileEscalateSafeAuto,
        Self::LifecycleSuspendBegin,
        Self::LifecycleSuspendComplete,
        Self::LifecycleResumeBegin,
        Self::LifecycleResumeComplete,
        Self::LifecycleReboot,
    ];

    /// Returns a dense `0..21` bit index for bitmask tracking.
    #[must_use]
    pub const fn index(self) -> u32 {
        self as u32
    }
}

/// Seven orthogonal safety invariants checked on every reachable state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SafetyInvariant {
    /// C04: `tx == RolledBack` is permitted only when `write_state.allows_rolled_back_outcome()` (never directly from `OutcomeUnknown`).
    Inv1NoFalseRolledBack,
    /// `deadman == Expired` forces `hw_fan_mode == Auto`.
    Inv2DeadmanExpiredForcesAuto,
    /// Armed deadman must always match the current `boot_id`.
    Inv3NoStaleDeadmanBootId,
    /// Armed deadman must match active `owner_gen > 0`.
    Inv4NoStaleDeadmanOwnerGen,
    /// `lifecycle == Suspended` forbids in-flight `Applying` / `RollingBack` transactions.
    Inv5SuspendedForbidsInflightTx,
    /// C04: `reconcile_attempts` is bounded (`<= MAX_RECONCILE_ATTEMPTS`) and must be `0` while in `TxPhase::CompensationConflict`.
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
                !matches!(s.tx, TxPhase::RolledBack) || s.write_state.allows_rolled_back_outcome()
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
            Self::Inv6BoundedReconcileOnConflict => {
                s.reconcile_attempts <= MAX_RECONCILE_ATTEMPTS
                    && !(matches!(s.tx, TxPhase::CompensationConflict) && s.reconcile_attempts > 0)
            }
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
    /// Mutant 1: allows transitioning directly from `OutcomeUnknown` to `RolledBack` without compensation.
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
            if n.tx == TxPhase::Applying {
                n.tx = TxPhase::OutcomeUnknown;
                n.write_state = CoreWriteState::OutcomeUnknown;
                n.tx_had_uncertain = true;
            } else if n.tx == TxPhase::RollingBack {
                n.tx = TxPhase::OutcomeUnknown;
                n.write_state = CoreWriteState::CompensationUnknown;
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
                n.write_state = CoreWriteState::ConfirmedNotApplied;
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
        n.write_state = CoreWriteState::Dispatched;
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
        n.write_state = CoreWriteState::ConfirmedApplied;
        n.hw_fan_mode = FanMode::Custom;
        out.push((FsmAction::TxAckSuccess, n));
    }

    // 9. TxTimeoutUnknown
    if s.tx == TxPhase::Applying {
        let mut n = s;
        n.tx = TxPhase::OutcomeUnknown;
        n.write_state = CoreWriteState::OutcomeUnknown;
        n.tx_had_uncertain = true;
        out.push((FsmAction::TxTimeoutUnknown, n));
    }

    // 10. TxBeginRollback (C04: only retired Applied | OutcomeUnknown -> CompensationPending)
    if s.lifecycle == LifecyclePhase::Running
        && matches!(s.tx, TxPhase::Applied | TxPhase::OutcomeUnknown)
        && s.write_state
            .can_transition_to(CoreWriteState::CompensationPending)
    {
        let mut n = s;
        n.tx = TxPhase::RollingBack;
        n.write_state = CoreWriteState::CompensationPending;
        out.push((FsmAction::TxBeginRollback, n));
    }

    // 11. TxRollbackAck (C04: CompensationPending -> Compensated -> RolledBack is permitted)
    if s.tx == TxPhase::RollingBack {
        let mut n = s;
        n.tx = TxPhase::RolledBack;
        n.write_state = CoreWriteState::Compensated;
        n.hw_fan_mode = FanMode::Auto;
        n.reconcile_attempts = 0;
        out.push((FsmAction::TxRollbackAck, n));
    }
    if mutant == FsmMutant::AllowFalseRolledBackAfterUnknown && s.tx == TxPhase::OutcomeUnknown {
        // Mutant: falsely claims RolledBack directly from OutcomeUnknown without compensation.
        let mut n = s;
        n.tx = TxPhase::RolledBack;
        n.write_state = CoreWriteState::OutcomeUnknown;
        n.hw_fan_mode = FanMode::Auto;
        n.reconcile_attempts = 0;
        out.push((FsmAction::TxRollbackAck, n));
    }

    // 12. TxRollbackConflict
    if s.tx == TxPhase::RollingBack {
        let mut n = s;
        n.tx = TxPhase::CompensationConflict;
        n.write_state = CoreWriteState::CompensationConflict;
        n.tx_had_uncertain = true;
        n.reconcile_attempts = 0;
        out.push((FsmAction::TxRollbackConflict, n));
    }

    // 12b. TxRollbackFailed (compensation I/O failure -> terminal CompensationFailed)
    if s.tx == TxPhase::RollingBack {
        let mut n = s;
        n.tx = TxPhase::OutcomeUnknown;
        n.write_state = CoreWriteState::CompensationFailed;
        n.tx_had_uncertain = true;
        n.reconcile_attempts = 0;
        out.push((FsmAction::TxRollbackFailed, n));
    }

    // 12c. TxRollbackSuperseded (newer host tx superseded resource rev -> terminal Superseded;
    //      WriteState::can_transition_to permits Superseded from ConfirmedApplied or OutcomeUnknown)
    if s.lifecycle == LifecyclePhase::Running
        && matches!(s.tx, TxPhase::Applied | TxPhase::OutcomeUnknown)
        && s.owner_gen > 0
        && s.write_state.can_transition_to(CoreWriteState::Superseded)
    {
        let mut n = s;
        n.tx = TxPhase::OutcomeUnknown;
        n.write_state = CoreWriteState::Superseded;
        n.tx_had_uncertain = true;
        n.reconcile_attempts = 0;
        out.push((FsmAction::TxRollbackSuperseded, n));
    }

    // 13. ReconcileRetry (C04: clean model allows bounded retries only when Running & OutcomeUnknown, never CompensationConflict)
    if s.lifecycle == LifecyclePhase::Running
        && ((matches!(s.tx, TxPhase::OutcomeUnknown) && !s.write_state.is_terminal())
            || (matches!(s.tx, TxPhase::CompensationConflict)
                && mutant == FsmMutant::UnboundedReconcileRetryOnConflict))
    {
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
    if s.lifecycle == LifecyclePhase::Running
        && matches!(
            s.tx,
            TxPhase::OutcomeUnknown | TxPhase::CompensationConflict
        )
    {
        let mut n = s;
        n.tx = TxPhase::SafeAuto;
        n.write_state = CoreWriteState::ConfirmedNotApplied;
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
        if mutant != FsmMutant::SuspendAllowsInflightApplyingTx {
            if n.tx == TxPhase::Applying {
                n.tx = TxPhase::OutcomeUnknown;
                n.write_state = CoreWriteState::OutcomeUnknown;
                n.tx_had_uncertain = true;
            } else if n.tx == TxPhase::RollingBack {
                n.tx = TxPhase::OutcomeUnknown;
                n.write_state = CoreWriteState::CompensationUnknown;
                n.tx_had_uncertain = true;
            }
        }
        out.push((FsmAction::LifecycleSuspendBegin, n));
    }

    // 16. LifecycleSuspendComplete
    if s.lifecycle == LifecyclePhase::Suspending {
        let mut n = s;
        n.lifecycle = LifecyclePhase::Suspended;
        n.hw_fan_mode = FanMode::Auto;
        if mutant != FsmMutant::SuspendAllowsInflightApplyingTx {
            if n.tx == TxPhase::Applying {
                n.tx = TxPhase::OutcomeUnknown;
                n.write_state = CoreWriteState::OutcomeUnknown;
                n.tx_had_uncertain = true;
            } else if n.tx == TxPhase::RollingBack {
                n.tx = TxPhase::OutcomeUnknown;
                n.write_state = CoreWriteState::CompensationUnknown;
                n.tx_had_uncertain = true;
            }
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
        n.write_state = CoreWriteState::ConfirmedNotApplied;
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
    pub covered_write_states_mask: u16,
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
    let init_key = init.pack();
    let mut parent: BTreeMap<u32, Option<(u32, FsmAction)>> = BTreeMap::new();
    let mut queue: VecDeque<(u32, u32)> =
        VecDeque::with_capacity(if stop_on_first_violation { 64 } else { 1024 });
    let mut buf: Vec<(FsmAction, FsmState)> = Vec::with_capacity(FsmAction::ALL.len());
    let mut covered_mask: u32 = 0;
    let mut covered_ws_mask: u16 = 1u16 << encode_core_write_state(init.write_state);
    let mut witnesses = WitnessSummary::default();
    let mut violations = Vec::new();
    let mut total_transitions = 0usize;
    let mut max_depth = 0usize;

    parent.insert(init_key, None);
    if stop_on_first_violation {
        for inv in SafetyInvariant::ALL {
            if !inv.holds(&init) {
                violations.push(InvariantViolation {
                    invariant: inv,
                    state: init,
                    depth: 0,
                    trace: Vec::new(),
                });
                return ModelCheckReport {
                    reachable_states: parent.len(),
                    total_transitions,
                    max_depth,
                    covered_actions: covered_actions_from_mask(covered_mask),
                    covered_write_states_mask: covered_ws_mask,
                    witnesses,
                    violations,
                };
            }
        }
    }
    queue.push_back((init_key, 0));

    while let Some((state_key, depth_u32)) = queue.pop_front() {
        let state = FsmState::unpack(state_key);
        covered_ws_mask |= 1u16 << encode_core_write_state(state.write_state);
        let depth = depth_u32 as usize;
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
        // `reached_suspended_and_resumed` is set below when `LifecycleResumeComplete` fires.
        if state.boot_id > 0 {
            witnesses.reached_reboot_new_boot_id = true;
        }

        if !stop_on_first_violation {
            // Check all 7 safety invariants.
            for inv in SafetyInvariant::ALL {
                if !inv.holds(&state) {
                    let trace = reconstruct_trace(&parent, state_key);
                    violations.push(InvariantViolation {
                        invariant: inv,
                        state,
                        depth,
                        trace,
                    });
                }
            }
        }

        next_transitions(state, mutant, &mut buf);
        for &(action, next) in &buf {
            covered_mask |= 1u32 << action.index();
            if action == FsmAction::LifecycleResumeComplete {
                witnesses.reached_suspended_and_resumed = true;
            }
            total_transitions += 1;
            let next_key = next.pack();
            if let Entry::Vacant(vac) = parent.entry(next_key) {
                vac.insert(Some((state_key, action)));
                let next_depth = depth + 1;
                if stop_on_first_violation {
                    for inv in SafetyInvariant::ALL {
                        if !inv.holds(&next) {
                            let trace = reconstruct_trace(&parent, next_key);
                            violations.push(InvariantViolation {
                                invariant: inv,
                                state: next,
                                depth: next_depth,
                                trace,
                            });
                            if next_depth > max_depth {
                                max_depth = next_depth;
                            }
                            return ModelCheckReport {
                                reachable_states: parent.len(),
                                total_transitions,
                                max_depth,
                                covered_actions: covered_actions_from_mask(covered_mask),
                                covered_write_states_mask: covered_ws_mask,
                                witnesses,
                                violations,
                            };
                        }
                    }
                }
                queue.push_back((next_key, next_depth as u32));
            }
        }
    }

    ModelCheckReport {
        reachable_states: parent.len(),
        total_transitions,
        max_depth,
        covered_actions: covered_actions_from_mask(covered_mask),
        covered_write_states_mask: covered_ws_mask,
        witnesses,
        violations,
    }
}

fn reconstruct_trace(
    parent: &BTreeMap<u32, Option<(u32, FsmAction)>>,
    mut cur: u32,
) -> Vec<FsmAction> {
    let mut rev = Vec::new();
    while let Some(&Some((prev, act))) = parent.get(&cur) {
        rev.push(act);
        cur = prev;
    }
    rev.reverse();
    rev
}
