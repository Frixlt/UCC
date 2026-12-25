// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware & domain command dispatch port (`ActionHardwarePort`) for `ActionExecutor` (`M16.PORTS`,
//! issues #34 and #35) and alignment with [`ucc_core::execution::CommandPort`] (`F-06`, `ADR-15a`).
//!
//! Ensures hardware-backed `CoreCommand` variants never report `ActionOutcome::Applied` or publish
//! synthetic `Observation::write_through` values until a bound production or test hardware port
//! confirms the underlying operation.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use ucc_contracts::{
    ActionError, ActionErrorCode, AuthContext, CoreCommand, LeaseSpec, OwnershipState,
    SessionIdentity,
};
pub use ucc_core::execution::{
    AuthToken, CancelOutcome, CommandPort, DispatchReject, EffectCommand, OffloadLane, OpId,
    OpReceipt,
};

use crate::arbiter::{ArbiterError, ArbiterPriority, HardwareArbiter, HardwareDomain};

/// Hardware & domain execution port injected into [`crate::ActionExecutor`] (`M16.PORTS`).
///
/// Implementations (e.g., `uccd` facade wiring or deterministic recording mocks in tests) perform
/// real hardware I/O or config/domain mutations and return `Ok(...)` only when the operation has
/// been confirmed according to its contract.
pub trait ActionHardwarePort: Send + Sync {
    /// Applies display backlight brightness (`0..=100` %).
    fn set_display_brightness(&self, percent: u8) -> Result<(), ActionError> {
        let _ = percent;
        Err(unbound_error("core.display.set_brightness"))
    }

    /// Enables or disables the hardware webcam switch.
    fn set_webcam(&self, enabled: bool) -> Result<(), ActionError> {
        let _ = enabled;
        Err(unbound_error("core.display.set_webcam"))
    }

    /// Enables or disables the hardware Fn-Lock switch.
    fn set_fn_lock_status(&self, enabled: bool) -> Result<(), ActionError> {
        let _ = enabled;
        Err(unbound_error("core.display.set_fn_lock"))
    }

    /// Applies a temporary profile (`SetTempProfile`) to hardware before `StateStore` converges.
    fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        let _ = profile_id;
        Err(unbound_error("core.profile.set_temp"))
    }

    /// Restores the base profile after temporary profile leases are revoked (`ClearTempProfile`).
    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        Err(unbound_error("core.profile.clear_temp"))
    }

    /// Validates and persists a base profile selection (`SetActiveProfile`) that is deferred
    /// without hardware writes while an overriding `TempProfile` lease is active (`W12-06`).
    fn persist_deferred_base_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        let _ = profile_id;
        Err(unbound_error("core.profile.set_active"))
    }

    /// Executes any of the 26 hardware/config domain `CoreCommand` variants (profiles, fan curves,
    /// charging, keyboard/lightbar, water cooler, NVIDIA power offset, MUX boot mode, power
    /// requests/settings) after `ActionExecutor` has enforced pre-auth, safety, privilege,
    /// `ReadOnlyPreview`, idempotency, and lifecycle/ownership gates.
    fn execute_domain_command(
        &self,
        cmd: &CoreCommand,
        auth: &AuthContext,
        session: Option<&SessionIdentity>,
        lease: Option<&LeaseSpec>,
        now_awake_ns: u64,
    ) -> Result<Value, ActionError> {
        let _ = (auth, session, lease, now_awake_ns);
        Err(unbound_error(cmd.action_id_str()))
    }

    /// Classifies whether an error returned by this port represents an ambiguous/partial hardware
    /// mutation (`ActionOutcome::OutcomeUnknown`).
    ///
    /// Returning `Some(true)` forces `OutcomeUnknown` without relying on the thread-local or
    /// global `unknown_outcome_epoch` side channel. Returning `Some(false)` marks the error as a
    /// known clean rejection even if another thread bumped `external_unknown_outcome_epoch`.
    /// Returning `None` (default) preserves the legacy epoch-cursor classification for
    /// implementations that have not yet opted into explicit ambiguity reporting.
    fn classify_outcome_unknown(&self, _err: &ActionError) -> Option<bool> {
        None
    }
}

/// Fail-closed default [`ActionHardwarePort`] that rejects every hardware-backed command with
/// [`ActionErrorCode::CapabilityUnavailable`].
#[derive(Debug, Default, Clone, Copy)]
pub struct UnboundHardwarePort;

impl ActionHardwarePort for UnboundHardwarePort {}

impl CommandPort for UnboundHardwarePort {
    fn dispatch(&self, _cmd: EffectCommand, _auth: AuthToken) -> Result<OpReceipt, DispatchReject> {
        Err(DispatchReject::Unauthorized)
    }

    fn cancel(&self, _op_id: OpId) -> CancelOutcome {
        CancelOutcome::NotFound
    }
}

/// Maps an [`OffloadLane`] to its canonical [`HardwareDomain`] (`F-06`, `ADR-15a`).
#[must_use]
pub const fn lane_to_domain(lane: OffloadLane) -> HardwareDomain {
    match lane {
        OffloadLane::Read | OffloadLane::Misc | OffloadLane::Display | OffloadLane::Charging => {
            HardwareDomain::SysfsDevice
        }
        OffloadLane::Lighting => HardwareDomain::HidLighting,
        OffloadLane::Profile => HardwareDomain::Ec,
        OffloadLane::PowerGpu => HardwareDomain::Nvml,
        OffloadLane::Cooler => HardwareDomain::BleCooler,
    }
}

/// Maps an [`OffloadLane`] to its canonical [`ArbiterPriority`] (`F-06`, `ADR-15a`).
#[must_use]
pub const fn lane_to_priority(lane: OffloadLane) -> ArbiterPriority {
    match lane {
        OffloadLane::Profile => ArbiterPriority::P1ProfileTx,
        OffloadLane::Lighting
        | OffloadLane::Display
        | OffloadLane::Charging
        | OffloadLane::PowerGpu
        | OffloadLane::Cooler
        | OffloadLane::Misc => ArbiterPriority::P2Interactive,
        OffloadLane::Read => ArbiterPriority::P4Telemetry,
    }
}

type EffectHandler = Arc<dyn Fn(&EffectCommand) -> Result<(), DispatchReject> + Send + Sync>;

struct CompletedOpsRing {
    order: VecDeque<OpId>,
    set: HashSet<OpId>,
    cap: usize,
}

impl CompletedOpsRing {
    fn new(cap: usize) -> Self {
        Self {
            order: VecDeque::with_capacity(cap),
            set: HashSet::with_capacity(cap),
            cap,
        }
    }

    fn insert(&mut self, op_id: OpId) {
        if self.cap == 0 || !self.set.insert(op_id) {
            return;
        }
        if self.order.len() == self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        self.order.push_back(op_id);
    }

    fn contains(&self, op_id: &OpId) -> bool {
        self.set.contains(op_id)
    }
}

/// Adapter bridging [`ucc_core::execution::CommandPort`] to [`HardwareArbiter`] (`F-06`, `ADR-15a`).
///
/// Enforces generation fencing (`auth.generation`), domain single-writer + `PhysicalConflictSet`
/// serialization through [`HardwareArbiter`], and tracks completed operation IDs in a bounded ring
/// buffer for `cancel()`.
pub struct ArbiterCommandPort {
    arbiter: Arc<HardwareArbiter>,
    timeout: Duration,
    handler: EffectHandler,
    completed_ops: Arc<Mutex<CompletedOpsRing>>,
}

impl ArbiterCommandPort {
    /// Maximum number of completed [`OpId`] entries retained for `cancel()` lookups (`R3-3`).
    pub const MAX_COMPLETED_OPS: usize = 4096;

    /// Creates a new `ArbiterCommandPort` executing validated commands through `arbiter`.
    #[must_use]
    pub fn new<F>(arbiter: Arc<HardwareArbiter>, timeout: Duration, handler: F) -> Self
    where
        F: Fn(&EffectCommand) -> Result<(), DispatchReject> + Send + Sync + 'static,
    {
        Self {
            arbiter,
            timeout,
            handler: Arc::new(handler),
            completed_ops: Arc::new(Mutex::new(CompletedOpsRing::new(Self::MAX_COMPLETED_OPS))),
        }
    }
}

impl CommandPort for ArbiterCommandPort {
    fn dispatch(&self, cmd: EffectCommand, auth: AuthToken) -> Result<OpReceipt, DispatchReject> {
        if auth.principal.trim().is_empty() {
            return Err(DispatchReject::Unauthorized);
        }
        let (ownership, actual_epoch) = self.arbiter.ownership_and_epoch();
        match ownership {
            OwnershipState::Claimed(gen) if gen == auth.generation => {}
            OwnershipState::Claimed(gen) => {
                return Err(DispatchReject::StaleGeneration {
                    expected: auth.generation,
                    actual: gen,
                });
            }
            OwnershipState::Revoking(_) => return Err(DispatchReject::Suspending),
            OwnershipState::Fenced(_) => {
                return Err(DispatchReject::StaleGeneration {
                    expected: auth.generation,
                    actual: actual_epoch,
                });
            }
            OwnershipState::Free => return Err(DispatchReject::RuntimeShuttingDown),
        }

        let expected_gen = auth.generation;
        let domain = lane_to_domain(cmd.lane);
        let priority = lane_to_priority(cmd.lane);
        let op_id = cmd.op_id;
        let deadline = cmd.deadline;
        let lane = cmd.lane;
        let handler = Arc::clone(&self.handler);
        let completed_ops = Arc::clone(&self.completed_ops);

        let res = self.arbiter.execute_sync(
            domain,
            priority,
            None,
            self.timeout,
            move |tok| -> Result<u64, DispatchReject> {
                if tok.is_cancelled() {
                    return Err(DispatchReject::Suspending);
                }
                if tok.issued_epoch() != expected_gen {
                    return Err(DispatchReject::StaleGeneration {
                        expected: expected_gen,
                        actual: tok.issued_epoch(),
                    });
                }
                handler(&cmd)?;
                completed_ops
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(op_id);
                Ok(tok.issued_epoch())
            },
        );

        match res {
            Ok(Ok(owner_generation)) => Ok(OpReceipt {
                op_id,
                owner_generation,
                deadline,
            }),
            Ok(Err(reject)) => Err(reject),
            Err(ArbiterError::QueueFull { priority, .. }) => Err(DispatchReject::Backpressure {
                lane,
                limit: self.arbiter.limits().limit_for(priority),
            }),
            Err(ArbiterError::StaleEpoch {
                issued_epoch: _,
                current_epoch,
            }) => Err(DispatchReject::StaleGeneration {
                expected: expected_gen,
                actual: current_epoch,
            }),
            Err(ArbiterError::WorkerStopped { .. } | ArbiterError::DomainPoisoned { .. }) => {
                Err(DispatchReject::RuntimeShuttingDown)
            }
            Err(ArbiterError::Fenced {
                ownership: OwnershipState::Free,
                ..
            }) => Err(DispatchReject::RuntimeShuttingDown),
            Err(ArbiterError::Fenced {
                ownership: OwnershipState::Fenced(actual),
                ..
            }) => Err(DispatchReject::StaleGeneration {
                expected: expected_gen,
                actual,
            }),
            Err(ArbiterError::TimedOut { .. }) => {
                if self.arbiter.domain_health(domain) == crate::HardwareHealth::Poisoned {
                    Err(DispatchReject::RuntimeShuttingDown)
                } else {
                    Err(DispatchReject::Backpressure {
                        lane,
                        limit: self.arbiter.limits().limit_for(priority),
                    })
                }
            }
            Err(ArbiterError::TaskPanicked { .. }) => Err(DispatchReject::RuntimeShuttingDown),
            Err(
                ArbiterError::Fenced { .. }
                | ArbiterError::CancelledBeforeStart
                | ArbiterError::Coalesced { .. }
                | ArbiterError::ReentrantCall { .. },
            ) => Err(DispatchReject::Suspending),
        }
    }

    fn cancel(&self, op_id: OpId) -> CancelOutcome {
        if self
            .completed_ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&op_id)
        {
            CancelOutcome::AlreadyCompleted
        } else {
            CancelOutcome::NotFound
        }
    }
}

fn unbound_error(action_id: &str) -> ActionError {
    ActionError::non_retryable(
        ActionErrorCode::CapabilityUnavailable,
        format!("action '{action_id}' requires hardware controller binding in facade"),
    )
}
