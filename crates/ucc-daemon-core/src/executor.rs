// SPDX-License-Identifier: GPL-3.0-or-later
//! 4-class `EventBus` (`State`, `Edge`, `Stream`, `Safety`) and typed `ActionExecutor` implementing
//! the 7-step ingress pipeline, bounded per-principal FIFO idempotency cache with durable
//! unresolved pinning (`F-08`), atomic CAS, non-blocking I/O dispatch (`F-11`), dual-clock lease
//! reconciliation (`F-05`, `F-12`), and the 4 additive M16 D-Bus DTO builders (`M16.CORE`, `M16 §2.1`).

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::executor_dispatch::DispatchContext;
use crate::executor_helpers::unbound_hw_error;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOutcome, CallerPrincipal, CoreCommand,
    ExecuteActionResponseDto, GetActiveLeasesResponseDto, GetCapabilitiesResponseDto,
    GetDiagnosticsResponseDto, LeaseResource, OwnershipState, SessionIdentity, SystemEvent,
    TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::DeterministicClock;

use crate::arbiter::{HardwareArbiter, HardwareDomain};
use crate::controllers::CapabilityRegistry;
pub use crate::event_bus::{EdgeEmitError, EventBus, SafetyLatchSnapshot};
use crate::executor_helpers::{
    effective_domain_health, effective_ownership, hardware_unavailable_error, is_profile_mutation,
    is_state_blocked, journal_recovery_blocked_error, lease_temp_profile_id,
    DEGRADED_TEMP_FAN_CURVES, DEGRADED_TEMP_PROFILE,
};
use crate::idempotency::{canonical_request_digest, IdempotencyCache, IdempotencyEntry};
pub use crate::idempotency::{MAX_IDEMPOTENCY_GLOBAL, MAX_IDEMPOTENCY_PER_PRINCIPAL};
use crate::lease::LeaseManager;
pub use crate::ports::{ActionHardwarePort, UnboundHardwarePort};
use crate::state::{HardwareHealth, StateSnapshot, StateStore, TransitionStatus};

/// In-flight dispatch barrier coordinating optimistic CAS (`expected_revision: Some(r)`)
/// and concurrent non-CAS (`None`) mutations without holding `dispatch_lock` across blocking I/O
/// (`W1-08`, `R3-02`, `F-11`).
#[derive(Default)]
pub(crate) struct DispatchInFlight {
    pub(crate) active_cas_rev: Option<u64>,
    pub(crate) pending_cas: usize,
    pub(crate) active_non_cas: usize,
    pub(crate) waiters: usize,
}

/// Typed `ActionExecutor` implementing the 7-step ingress pipeline (`M16 §2.1`).
///
/// Global lock ordering invariant (`F-11`, `C02`):
/// `ActionExecutor::dispatch_lock` is held ONLY for short in-memory admission/lease transitions
/// and is ALWAYS released before blocking `ActionHardwarePort` I/O. Domain serialization is
/// provided by `HardwareArbiter`, never by `dispatch_lock` or `StateStore::writer_lock`.
pub struct ActionExecutor {
    pub(crate) state_store: Arc<StateStore>,
    pub(crate) lease_manager: Arc<LeaseManager>,
    pub(crate) arbiter: Arc<HardwareArbiter>,
    capabilities: Arc<CapabilityRegistry>,
    pub(crate) event_bus: Arc<EventBus>,
    pub(crate) clock: Arc<dyn DeterministicClock>,
    pub(crate) read_only_preview: AtomicBool,
    /// Per-resource reconciliation degradation bitmask (`UCC-12`, `C04`/`C05`):
    /// bit 0 = `TempProfile`, bit 1 = `TempFanCurves`.
    /// Aggregate `Converged` cannot clear `PartialDegraded` until ALL degraded resources reconcile.
    pub(crate) degraded_resources: std::sync::atomic::AtomicU8,
    pub(crate) hardware_port: Option<Arc<dyn ActionHardwarePort>>,
    pub(crate) dispatch_lock: Mutex<DispatchInFlight>,
    pub(crate) dispatch_cv: Condvar,
    pub(crate) profile_io_lock: Mutex<()>,
    pub(crate) fan_curves_io_lock: Mutex<()>,
    pub(crate) applied_temp_fan_lease: Mutex<(Option<(u64, u64)>, u64)>,
    pub(crate) display_io_lock: Mutex<()>,
    pub(crate) misc_io_lock: Mutex<()>,
    idempotency: Mutex<IdempotencyCache>,
    idempotency_cv: Condvar,
}

impl ActionExecutor {
    /// Creates a new `ActionExecutor`.
    #[must_use]
    pub fn new(
        state_store: Arc<StateStore>,
        lease_manager: Arc<LeaseManager>,
        arbiter: Arc<HardwareArbiter>,
        capabilities: Arc<CapabilityRegistry>,
        event_bus: Arc<EventBus>,
        clock: Arc<dyn DeterministicClock>,
        read_only_preview: bool,
    ) -> Self {
        Self {
            state_store,
            lease_manager,
            arbiter,
            capabilities,
            event_bus,
            clock,
            read_only_preview: AtomicBool::new(read_only_preview),
            degraded_resources: std::sync::atomic::AtomicU8::new(0),
            hardware_port: None,
            dispatch_lock: Mutex::new(DispatchInFlight::default()),
            dispatch_cv: Condvar::new(),
            profile_io_lock: Mutex::new(()),
            fan_curves_io_lock: Mutex::new(()),
            applied_temp_fan_lease: Mutex::new((None, 0)),
            display_io_lock: Mutex::new(()),
            misc_io_lock: Mutex::new(()),
            idempotency: Mutex::new(IdempotencyCache::default()),
            idempotency_cv: Condvar::new(),
        }
    }

    /// Creates an `ActionExecutor` bound to a production or recording [`ActionHardwarePort`]
    /// (`M16.PORTS`, issues #34 and #35).
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn with_hardware_port(
        state_store: Arc<StateStore>,
        lease_manager: Arc<LeaseManager>,
        arbiter: Arc<HardwareArbiter>,
        capabilities: Arc<CapabilityRegistry>,
        event_bus: Arc<EventBus>,
        clock: Arc<dyn DeterministicClock>,
        read_only_preview: bool,
        hardware_port: Arc<dyn ActionHardwarePort>,
    ) -> Self {
        Self {
            state_store,
            lease_manager,
            arbiter,
            capabilities,
            event_bus,
            clock,
            read_only_preview: AtomicBool::new(read_only_preview),
            degraded_resources: std::sync::atomic::AtomicU8::new(0),
            hardware_port: Some(hardware_port),
            dispatch_lock: Mutex::new(DispatchInFlight::default()),
            dispatch_cv: Condvar::new(),
            profile_io_lock: Mutex::new(()),
            fan_curves_io_lock: Mutex::new(()),
            applied_temp_fan_lease: Mutex::new((None, 0)),
            display_io_lock: Mutex::new(()),
            misc_io_lock: Mutex::new(()),
            idempotency: Mutex::new(IdempotencyCache::default()),
            idempotency_cv: Condvar::new(),
        }
    }

    /// Attaches a crash-durable sidecar file for persisting unresolved (`OutcomeUnknown` /
    /// `PartiallyApplied`) idempotency entries across daemon restarts (`F-08`).
    pub fn with_idempotency_store(self, path: impl Into<PathBuf>) -> io::Result<Self> {
        {
            let mut cache = self.idempotency.lock().unwrap_or_else(|e| e.into_inner());
            let _ = cache.attach_sidecar(path.into())?;
        }
        Ok(self)
    }

    /// Returns the number of currently pinned unresolved (`OutcomeUnknown` / `PartiallyApplied`)
    /// idempotency entries (`F-08`).
    #[must_use]
    pub fn unresolved_idempotency_count(&self) -> usize {
        self.idempotency
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unresolved_count()
    }

    /// Returns the number of callers currently blocked on `dispatch_cv` waiting for an
    /// in-flight CAS or non-CAS mutation to finish.
    pub fn dispatch_waiter_count(&self) -> usize {
        self.dispatch_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiters
    }

    /// Returns the number of non-CAS mutations currently admitted past `dispatch_lock`.
    pub fn active_non_cas_count(&self) -> usize {
        self.dispatch_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_non_cas
    }

    /// Returns the number of callers currently waiting on an in-flight idempotency key.
    pub fn idempotency_waiter_count(&self) -> usize {
        self.idempotency
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiter_count()
    }

    /// Explicitly reconciles and unpins a previously unresolved idempotency entry (`F-08`, `R5-6`).
    pub fn reconcile_unresolved_idempotency(&self, principal: &str, key: &str) -> bool {
        let mut cache = self.idempotency.lock().unwrap_or_else(|e| e.into_inner());
        matches!(cache.reconcile_unresolved(principal, key), Ok(true))
    }

    /// Computes an absolute monotonic awake-clock deadline (`ns`) from an ingress timestamp and
    /// optional `deadline_ms` budget (`C06`, issue #56).
    #[must_use]
    pub const fn compute_deadline_ns(admitted_at_ns: u64, deadline_ms: Option<u64>) -> Option<u64> {
        match deadline_ms {
            Some(ms) => Some(admitted_at_ns.saturating_add(ms.saturating_mul(1_000_000))),
            None => None,
        }
    }

    /// Toggles `ReadOnlyPreview` mode at runtime (used in tests and safe preview mode).
    pub fn set_read_only_preview(&self, enabled: bool) {
        self.read_only_preview.store(enabled, Ordering::Release);
    }

    /// Updates the persisted base profile identifier used when temporary profile leases end
    /// (`M16.LEASES`, issue #55). Checks active `TempProfile` leases atomically inside
    /// `commit_transition` to prevent TOCTOU races.
    pub fn set_base_profile_id(&self, profile_id: impl Into<String>) {
        let _in_flight = self.enter_non_cas_in_flight();
        let _profile_io = self
            .profile_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.set_base_profile_id_locked(profile_id.into(), false);
    }

    /// Internal base-profile update for callers that already hold a `DispatchInFlightGuard`
    /// and have just applied `base_id` to hardware (such as `dispatch_set_active_profile`),
    /// avoiding self-deadlock on CAS (`W2-03`).
    pub(crate) fn set_base_profile_id_inner(&self, base_id: String) {
        let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.set_base_profile_id_locked(base_id, true);
    }

    pub(crate) fn set_base_profile_id_locked(&self, base_id: String, hw_applied: bool) {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let mut active_changed = false;
        let (rev, _) = self.state_store.commit_transition(|st| {
            let effective_temp = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempProfile,
                now_ns,
                now_boot,
            );
            let has_temp_lease = lease_temp_profile_id(effective_temp.as_ref()).is_some();
            let was_following_base = st.desired.active_profile_id == st.desired.base_profile_id;
            st.desired.base_profile_id = base_id.clone();
            if !has_temp_lease
                && (hw_applied || was_following_base)
                && st.desired.active_profile_id != base_id
            {
                st.desired.active_profile_id = base_id.clone();
                st.desired.revisions.profile_gen =
                    st.desired.revisions.profile_gen.saturating_add(1);
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                active_changed = true;
            } else if hw_applied && !has_temp_lease {
                st.desired.revisions.profile_gen =
                    st.desired.revisions.profile_gen.saturating_add(1);
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
            }
            if hw_applied && !has_temp_lease {
                self.degraded_resources
                    .fetch_and(!DEGRADED_TEMP_PROFILE, Ordering::AcqRel);
            }
        });
        if active_changed {
            self.publish_profile_applied(base_id, rev);
        } else {
            self.event_bus.notify_stream(rev);
        }
    }

    /// Publishes verified physical hardware ownership and per-domain availability into
    /// `StateStore.observed` so `GetDiagnosticsJSON` reflects real hardware state separately from
    /// arbiter worker readiness (issue #52).
    pub fn set_hardware_diagnostics(
        &self,
        ownership: OwnershipState,
        domain_health: impl IntoIterator<Item = (HardwareDomain, HardwareHealth)>,
    ) {
        let updates: Vec<(HardwareDomain, HardwareHealth)> = domain_health.into_iter().collect();
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.observed.ownership = ownership;
            for (domain, health) in updates {
                st.observed
                    .domain_health
                    .insert(std::borrow::Cow::Borrowed(domain.as_str()), health);
            }
        });
        self.event_bus.notify_stream(rev);
    }

    /// Lock-free builder for `GetCapabilitiesJSON() -> s`.
    #[must_use]
    pub fn get_capabilities_dto(&self) -> GetCapabilitiesResponseDto {
        GetCapabilitiesResponseDto::from_snapshot((*self.capabilities.snapshot()).clone())
    }

    /// Strictly read-only builder for `GetActiveLeasesJSON() -> s` (unredacted internal/admin view).
    #[must_use]
    pub fn get_active_leases_dto(&self) -> GetActiveLeasesResponseDto {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let (generation, leases) = self.lease_manager.active_leases_dual(now_ns, now_boot);
        GetActiveLeasesResponseDto {
            contract_version: CONTRACT_VERSION,
            generation,
            leases,
        }
    }

    /// Strictly read-only builder for `GetActiveLeasesJSON() -> s` with cross-user redaction (`M16 §4.4`):
    /// non-admin callers only see full details for their own leases.
    #[must_use]
    pub fn get_active_leases_dto_for(
        &self,
        viewer: &CallerPrincipal,
        trust_zone: TrustZone,
    ) -> GetActiveLeasesResponseDto {
        let is_admin = trust_zone == TrustZone::Zone1Core || viewer.is_privileged_admin();
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let (generation, mut leases) = self.lease_manager.active_leases_dual(now_ns, now_boot);
        if !is_admin {
            for lease in &mut leases {
                lease.redact_in_place(viewer);
            }
        }
        GetActiveLeasesResponseDto {
            contract_version: CONTRACT_VERSION,
            generation,
            leases,
        }
    }

    /// Builder for `GetDiagnosticsJSON() -> s` (0 dGPU D3cold wakeups, consistent active lease
    /// count, and strict separation between worker readiness and physical hardware availability /
    /// ownership; issue #52).
    #[must_use]
    pub fn get_diagnostics_dto(&self) -> GetDiagnosticsResponseDto {
        let snap = self.state_store.load();
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let mut domain_health = BTreeMap::new();
        for domain in HardwareDomain::ALL {
            let observed = snap
                .observed
                .domain_health
                .get(domain.as_str())
                .copied()
                .unwrap_or(HardwareHealth::Unknown);
            let worker = self.arbiter.domain_health(domain);
            domain_health.insert(
                domain.as_str().to_string(),
                effective_domain_health(observed, worker)
                    .as_str()
                    .to_string(),
            );
        }
        let active_lease_count = self.lease_manager.active_count_dual(now_ns, now_boot) as u64;
        let (arbiter_ownership, arbiter_epoch) = self.arbiter.ownership_and_epoch();
        let ownership = effective_ownership(snap.observed.ownership, arbiter_ownership);
        GetDiagnosticsResponseDto {
            contract_version: CONTRACT_VERSION,
            lifecycle: snap.observed.lifecycle,
            ownership,
            thermal_safety: snap.observed.thermal_safety.as_str().to_string(),
            transition_status: snap.transition_status.as_str().to_string(),
            arbiter_epoch,
            published_revision: snap.published_revision,
            domain_health,
            active_lease_count,
            freshness: snap.observed.freshness.to_dto(),
            mode_reapply_pending: snap.applied.mode_reapply_pending,
            durability_unknown: snap.applied.durability_unknown,
        }
    }

    /// Expires due leases at the current deterministic dual clock (`Awake` + `Boot`) and
    /// reconciles `TempProfile` and `TempFanCurves` hardware state (`F-05`, `F-11`, `R5-5`).
    pub fn reconcile_expired_leases(&self) -> Result<Option<String>, ActionError> {
        let _in_flight = self.enter_non_cas_in_flight();
        let (needs_temp, needs_fan) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let expired = self.lease_manager.expire_due_dual(now_ns, now_boot);
            let temp_expired = expired
                .iter()
                .any(|h| h.resource == LeaseResource::TempProfile);
            let fan_expired = expired
                .iter()
                .any(|h| h.resource == LeaseResource::TempFanCurves);
            let needs_temp = self.needs_temp_profile_reconcile(temp_expired, now_ns, now_boot);
            let needs_fan = self.needs_temp_fan_reconcile(fan_expired, now_ns, now_boot);
            (needs_temp, needs_fan)
        };
        let (temp_res, fan_res) = self.reconcile_temp_profile_and_fan_io(needs_temp, needs_fan);
        fan_res?;
        temp_res
    }

    /// Revokes all `SessionBound` leases owned by `session` and reconciles `TempProfile` and
    /// `TempFanCurves` state (`F-11`, `R5-5`, issue #55).
    pub fn on_session_disconnected(&self, session: &SessionIdentity) -> Result<usize, ActionError> {
        let _in_flight = self.enter_non_cas_in_flight();
        let (count, needs_temp, needs_fan) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let revoked = self.lease_manager.revoke_session(session);
            let temp = revoked
                .iter()
                .any(|h| h.resource == LeaseResource::TempProfile);
            let fan = revoked
                .iter()
                .any(|h| h.resource == LeaseResource::TempFanCurves);
            let needs_temp = self.needs_temp_profile_reconcile(temp, now_ns, now_boot);
            let needs_fan = self.needs_temp_fan_reconcile(fan, now_ns, now_boot);
            (revoked.len(), needs_temp, needs_fan)
        };
        let (temp_res, fan_res) = self.reconcile_temp_profile_and_fan_io(needs_temp, needs_fan);
        temp_res?;
        fan_res?;
        Ok(count)
    }

    /// Revokes non-`Safety` leases marked `revoke_on_power_state_change` and reconciles
    /// `TempProfile` and `TempFanCurves` state (`F-05`, `F-11`, `R5-5`, issue #55).
    pub fn on_power_state_changed(&self) -> Result<usize, ActionError> {
        let _in_flight = self.enter_non_cas_in_flight();
        let (count, needs_temp, needs_fan) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let revoked = self
                .lease_manager
                .revoke_power_state_bound_dual(now_ns, now_boot);
            let temp = revoked
                .iter()
                .any(|h| h.resource == LeaseResource::TempProfile);
            let fan = revoked
                .iter()
                .any(|h| h.resource == LeaseResource::TempFanCurves);
            let needs_temp = self.needs_temp_profile_reconcile(temp, now_ns, now_boot);
            let needs_fan = self.needs_temp_fan_reconcile(fan, now_ns, now_boot);
            (revoked.len(), needs_temp, needs_fan)
        };
        let (temp_res, fan_res) = self.reconcile_temp_profile_and_fan_io(needs_temp, needs_fan);
        temp_res?;
        fan_res?;
        Ok(count)
    }

    pub(super) fn dispatch_apply_profile(
        &self,
        ctx: DispatchContext,
        cmd: CoreCommand,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
        let Some(port) = self.hardware_port.as_ref() else {
            return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
        };
        let _profile_io = self
            .profile_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (cmd_now_ns, cur_active, needs_active_reset, revoked_temp_profiles) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rej) = self.check_post_lock_gates(deadline_awake_ns, true, false) {
                return rej;
            }
            let snap = self.state_store.load();
            let cur_active = snap.desired.active_profile_id.clone();
            let cur_base = snap.desired.base_profile_id.clone();
            drop(snap);
            let cur_ns = self.clock.awake_now().as_nanos();
            let cur_boot = self.clock.boot_now();
            let revoked = self.lease_manager.revoke_profile_bound_with_snapshots_dual(
                &LeaseResource::TempProfile,
                cur_ns,
                cur_boot,
            );
            if let Some(active) = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempProfile,
                cur_ns,
                cur_boot,
            ) {
                self.lease_manager.restore_removed_snapshots_at_dual(
                    revoked,
                    Some(cur_ns),
                    Some(cur_boot),
                );
                return ActionOutcome::Rejected(ActionError::retryable(
                    ActionErrorCode::SafetyRejected,
                    format!(
                        "direct '{}' rejected while TempProfile lease {} is active; release or wait for lease expiry",
                        ctx.action_id, active.lease_id
                    ),
                ));
            }
            let needs_reset = !revoked.is_empty() || cur_active != cur_base;
            (cur_ns, cur_active, needs_reset, revoked)
        };
        let (pre_key, pre_epoch) = self.applied_temp_fan_snapshot();
        let prev_unknown = self.snapshot_unknown_cursor();
        match port.execute_domain_command(
            &cmd,
            &ctx.auth,
            ctx.session.as_ref(),
            ctx.lease.as_ref(),
            cmd_now_ns,
        ) {
            Ok(data) => {
                let (post_ns, post_boot) =
                    (self.clock.awake_now().as_nanos(), self.clock.boot_now());
                let no_temp_lease = self
                    .lease_manager
                    .effective_lease_dual(&LeaseResource::TempProfile, post_ns, post_boot)
                    .is_none();
                let mut new_active = String::new();
                let (rev, _) = self.state_store.commit_transition(|st| {
                    if needs_active_reset
                        && no_temp_lease
                        && st.desired.active_profile_id == cur_active
                    {
                        st.desired.active_profile_id = st.desired.base_profile_id.clone();
                    }
                    if no_temp_lease && st.desired.active_profile_id == st.desired.base_profile_id {
                        self.degraded_resources
                            .fetch_and(!DEGRADED_TEMP_PROFILE, Ordering::AcqRel);
                    }
                    new_active = st.desired.active_profile_id.clone();
                    st.desired.revisions.profile_gen =
                        st.desired.revisions.profile_gen.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_ns);
                });
                if needs_active_reset && no_temp_lease {
                    self.publish_profile_applied(new_active, rev);
                }
                drop(_profile_io);
                let fan_degraded = self
                    .reconcile_temp_fan_after_profile_switch(pre_key, pre_epoch, Some(false))
                    .degraded;
                let rev = self.state_store.load().published_revision;
                self.profile_switch_outcome(rev, data, fan_degraded)
            }
            Err(err) => {
                if self.is_outcome_unknown(&err, prev_unknown) {
                    ActionOutcome::OutcomeUnknown {
                        correlation_id: ctx.correlation_id,
                    }
                } else {
                    if !revoked_temp_profiles.is_empty() {
                        let (post_ns, post_boot) =
                            (self.clock.awake_now().as_nanos(), self.clock.boot_now());
                        self.lease_manager.restore_removed_snapshots_at_dual(
                            revoked_temp_profiles,
                            Some(post_ns),
                            Some(post_boot),
                        );
                    }
                    ActionOutcome::Rejected(err)
                }
            }
        }
    }

    /// Clears the cached applied `TempFanCurves` lease key when external hardware paths
    /// (suspend, profile switch, or legacy `RevertFanProfiles`) clear temporary fan curves directly.
    pub fn clear_applied_temp_fan_lease(&self) {
        let mut guard = self
            .applied_temp_fan_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.0 = None;
        guard.1 = guard.1.wrapping_add(1);
    }

    pub(crate) fn applied_temp_fan_snapshot(&self) -> (Option<(u64, u64)>, u64) {
        *self
            .applied_temp_fan_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Returns `true` when `TempFanCurves` hardware state differs from the currently effective
    /// `TempFanCurves` lease (after pruning expired leases at the current dual clock).
    #[must_use]
    pub fn needs_temp_fan_curves_reconcile(&self) -> bool {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        self.needs_temp_fan_reconcile(false, now_ns, now_boot)
    }

    /// Reconciles `TempFanCurves` hardware state against the currently effective lease without
    /// touching `TempProfile` state (for callers like `uccd` that reconcile `TempProfile` through
    /// a dedicated two-phase transaction path).
    pub fn reconcile_temp_fan_curves_only(&self) -> Result<(), ActionError> {
        let _in_flight = self.enter_non_cas_in_flight();
        let start_degrade_epoch = self.state_store.partial_degraded_epoch();
        let was_partial_degraded =
            self.state_store.load().transition_status == TransitionStatus::PartialDegraded;
        let (needs_fan, fan_was_degraded) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let fan_was_degraded =
                (self.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_FAN_CURVES) != 0;
            let needs_fan = self.needs_temp_fan_reconcile(false, now_ns, now_boot);
            (needs_fan, fan_was_degraded)
        };
        if !needs_fan && !fan_was_degraded {
            self.try_clear_reconcile_partial_degraded(start_degrade_epoch, was_partial_degraded);
            return Ok(());
        }
        let _did_io = self.reconcile_temp_fan_curves_io_with_flag(true, fan_was_degraded)?;
        self.try_clear_reconcile_partial_degraded(start_degrade_epoch, was_partial_degraded);
        Ok(())
    }

    /// Checks whether the daemon is currently fenced, suspending/stopped, or EC-poisoned.
    pub(crate) fn is_exec_blocked(&self, snap: &StateSnapshot) -> bool {
        self.is_observed_blocked(&snap.observed)
    }

    pub(crate) fn is_observed_blocked(&self, obs: &crate::state::ObservedState) -> bool {
        let arbiter_own = self.arbiter.ownership();
        let eff_own = effective_ownership(obs.ownership, arbiter_own);
        let observed_ec = obs
            .domain_health
            .get(HardwareDomain::Ec.as_str())
            .copied()
            .unwrap_or(HardwareHealth::Unknown);
        let arbiter_ec = self.arbiter.domain_health(HardwareDomain::Ec);
        is_state_blocked(obs.lifecycle, eff_own)
            || effective_domain_health(observed_ec, arbiter_ec) == HardwareHealth::Poisoned
    }

    /// Reconciles `TempProfile` hardware + `StateStore` state under per-domain `profile_io_lock`
    /// WITHOUT holding `dispatch_lock` across blocking hardware I/O (`F-11`, `R5-3`).
    pub(crate) fn mark_reconcile_partial_degraded(&self) {
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.mark_reconcile_partial_degraded();
        });
        self.event_bus.notify_stream(rev);
    }

    pub(crate) fn publish_profile_applied(&self, profile_id: String, generation: u64) {
        self.event_bus.emit_state(SystemEvent::ProfileApplied {
            profile_id,
            keyboard_profile_id: String::new(),
            fan_profile_id: String::new(),
            generation,
        });
        self.event_bus.notify_stream(generation);
    }

    /// Executes an authenticated `ActionEnvelope` through the 7-step ingress pipeline (`M16 §2.1`),
    /// deriving the monotonic server-side deadline from the current clock and `request.deadline_ms`.
    pub fn execute(&self, env: ActionEnvelope) -> ExecuteActionResponseDto {
        let admitted_at_ns = self.clock.awake_now().as_nanos();
        self.execute_with_deadline(env, admitted_at_ns)
    }

    /// Executes an authenticated `ActionEnvelope` using an ingress admission timestamp
    /// (`admitted_at_ns`) to enforce `request.deadline_ms` at admission and pre-start (`C06`, #56).
    pub fn execute_with_deadline(
        &self,
        env: ActionEnvelope,
        admitted_at_ns: u64,
    ) -> ExecuteActionResponseDto {
        let deadline_ns = Self::compute_deadline_ns(admitted_at_ns, env.request.deadline_ms);
        self.execute_before(env, deadline_ns)
    }

    /// Executes an authenticated `ActionEnvelope` with an explicit monotonic server-side deadline
    /// (`deadline_awake_ns`) propagated from the transport layer (`C06`, issue #56).
    pub fn execute_before(
        &self,
        env: ActionEnvelope,
        deadline_awake_ns: Option<u64>,
    ) -> ExecuteActionResponseDto {
        let correlation_id = env.correlation_id;
        let outcome = self.execute_inner(env, deadline_awake_ns);
        ExecuteActionResponseDto {
            contract_version: CONTRACT_VERSION,
            correlation_id,
            outcome,
        }
    }

    pub(crate) fn check_deadline(
        &self,
        deadline_awake_ns: Option<u64>,
        stage: &str,
    ) -> Result<(), ActionError> {
        if let Some(deadline_ns) = deadline_awake_ns {
            let now_ns = self.clock.awake_now().as_nanos();
            if now_ns >= deadline_ns {
                return Err(ActionError::retryable(
                    ActionErrorCode::DeadlineExceeded,
                    format!("action deadline expired before {stage}"),
                ));
            }
        }
        Ok(())
    }

    fn execute_inner(
        &self,
        mut env: ActionEnvelope,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
        let required = match env.request.validate_pre_auth_and_privilege() {
            Ok(p) => p,
            Err(err) => return ActionOutcome::Rejected(err),
        };
        if env.auth.granted < required {
            return ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::AuthDenied,
                format!(
                    "action '{}' requires {:?}, caller granted {:?}",
                    env.request.id.as_str(),
                    required,
                    env.auth.granted
                ),
            ));
        }

        if let Err(err) = self.check_deadline(deadline_awake_ns, "admission") {
            return ActionOutcome::Rejected(err);
        }

        if self.read_only_preview.load(Ordering::Acquire)
            && !env.request.payload.is_read_only_preview_exempt()
        {
            return ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::ReadOnlyPreview,
                "mutations are blocked in ReadOnlyPreview mode",
            ));
        }

        struct IdemGuard<'a> {
            exec: &'a ActionExecutor,
            principal: Arc<str>,
            key: Arc<str>,
            armed: bool,
        }
        impl Drop for IdemGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let (persist_err, notify) = {
                        let mut cache = self
                            .exec
                            .idempotency
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let res = cache.abort_in_flight(&self.principal, &self.key);
                        (res.is_err(), cache.has_waiters())
                    };
                    if notify {
                        self.exec.idempotency_cv.notify_all();
                    }
                    if persist_err {
                        let _dispatch_scope = crate::executor_helpers::ActionDispatchScope::enter();
                        let (rev, _) = self.exec.state_store.commit_transition(|st| {
                            st.applied.durability_unknown = true;
                            st.mark_unknown_outcome();
                        });
                        self.exec.event_bus.notify_stream(rev);
                    }
                }
            }
        }

        let idem_guard: Option<IdemGuard<'_>> = if let Some(idem_key) =
            env.request.idempotency_key.take()
        {
            let digest = match canonical_request_digest(&env.request.payload, &env.request.lease) {
                Ok(d) => d,
                Err(err) => return ActionOutcome::Rejected(err),
            };
            let wait_deadline_ns = deadline_awake_ns.unwrap_or_else(|| {
                self.clock
                    .awake_now()
                    .as_nanos()
                    .saturating_add(ucc_contracts::MAX_ACTION_DEADLINE_MS.saturating_mul(1_000_000))
            });
            let mut cache = self.idempotency.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match cache.get(env.auth.principal.quota_key.as_str(), idem_key.as_str()) {
                    Some(IdempotencyEntry::Completed {
                        request_digest,
                        outcome,
                    }) => {
                        if *request_digest == digest {
                            if let Err(err) = self.check_deadline(deadline_awake_ns, "start") {
                                return ActionOutcome::Rejected(err);
                            }
                            return outcome.clone();
                        }
                        return ActionOutcome::Rejected(ActionError::non_retryable(
                            ActionErrorCode::IdempotencyConflict,
                            format!("idempotency_key '{idem_key}' reused with different payload"),
                        ));
                    }
                    Some(IdempotencyEntry::InFlight { request_digest }) => {
                        if *request_digest != digest {
                            return ActionOutcome::Rejected(ActionError::non_retryable(
                                ActionErrorCode::IdempotencyConflict,
                                format!(
                                    "idempotency_key '{idem_key}' reused with different payload"
                                ),
                            ));
                        }
                        let now_ns = self.clock.awake_now().as_nanos();
                        if now_ns >= wait_deadline_ns {
                            return ActionOutcome::Rejected(ActionError::retryable(
                                ActionErrorCode::DeadlineExceeded,
                                "action deadline expired while waiting on in-flight idempotency key",
                            ));
                        }
                        let remaining = Duration::from_nanos(wait_deadline_ns - now_ns);
                        cache.inc_waiters();
                        let (mut guard_next, wait_res) = self
                            .idempotency_cv
                            .wait_timeout(cache, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        guard_next.dec_waiters();
                        cache = guard_next;
                        if wait_res.timed_out()
                            && matches!(
                                cache.get(env.auth.principal.quota_key.as_str(), idem_key.as_str()),
                                Some(IdempotencyEntry::InFlight { .. })
                            )
                        {
                            return ActionOutcome::Rejected(ActionError::retryable(
                                ActionErrorCode::DeadlineExceeded,
                                "action deadline expired while waiting on in-flight idempotency key",
                            ));
                        }
                    }
                    None => {
                        let (principal_arc, key_arc) = match cache.reserve_in_flight(
                            env.auth.principal.quota_key.as_str(),
                            idem_key,
                            digest,
                        ) {
                            Ok(pair) => pair,
                            Err(err) => return ActionOutcome::Rejected(err),
                        };
                        break Some(IdemGuard {
                            exec: self,
                            principal: principal_arc,
                            key: key_arc,
                            armed: true,
                        });
                    }
                }
            }
        } else {
            None
        };

        if let Err(err) = self.check_deadline(deadline_awake_ns, "start") {
            return ActionOutcome::Rejected(err);
        }

        let cur_snap = self.state_store.load();
        if self.is_exec_blocked(&cur_snap) {
            return ActionOutcome::Rejected(hardware_unavailable_error());
        }
        if cur_snap.applied.durability_unknown && is_profile_mutation(&env.request.payload) {
            return ActionOutcome::Rejected(journal_recovery_blocked_error());
        }
        drop(cur_snap);

        let outcome = self.dispatch_command(env, deadline_awake_ns);
        let mut persist_err_rev: Option<u64> = None;

        if let Some(mut guard) = idem_guard {
            if matches!(
                outcome,
                ActionOutcome::Applied { .. }
                    | ActionOutcome::PartiallyApplied { .. }
                    | ActionOutcome::OutcomeUnknown { .. }
            ) {
                let (persist_err, notify) = {
                    let mut cache = self.idempotency.lock().unwrap_or_else(|e| e.into_inner());
                    let res = cache.commit_completed(
                        Arc::clone(&guard.principal),
                        Arc::clone(&guard.key),
                        outcome.clone(),
                    );
                    guard.armed = false;
                    (res.is_err(), cache.has_waiters())
                };
                if notify {
                    self.idempotency_cv.notify_all();
                }
                if persist_err {
                    // W20-02: Enter ActionDispatchScope so advancing unknown_outcome_epoch
                    // for ProfileTxEngine isolation does not bump external_unknown_outcome_epoch
                    // and falsely promote concurrent unrelated actions to OutcomeUnknown.
                    let _dispatch_scope = crate::executor_helpers::ActionDispatchScope::enter();
                    let (rev, _) = self.state_store.commit_transition(|st| {
                        st.applied.durability_unknown = true;
                        st.mark_unknown_outcome();
                    });
                    persist_err_rev = Some(rev);
                }
            }
        }

        match &outcome {
            ActionOutcome::Applied { generation, .. } => {
                self.event_bus
                    .notify_stream(persist_err_rev.unwrap_or(*generation));
            }
            ActionOutcome::PartiallyApplied { .. } | ActionOutcome::OutcomeUnknown { .. } => {
                self.event_bus
                    .notify_stream(self.state_store.load().published_revision);
            }
            _ => {}
        }

        outcome
    }
}

#[cfg(test)]
mod rev9_p1_tests {
    use super::*;
    use crate::arbiter::ArbiterLimits;
    use crate::state::StateSnapshot;
    use serde_json::{json, Value};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use ucc_contracts::{
        ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
        ActionRequest, AuthContext, CallerPrincipal, CoreCommand, LeaseResource, LeaseScope,
        LeaseSpec, LifecycleState, OwnershipState, PrivilegeLevel, SessionIdentity, TrustZone,
        CONTRACT_VERSION,
    };
    use ucc_core::clock::{DeterministicClock, MockDeterministicClock};

    struct DegradablePort {
        fail_clear_temp: AtomicBool,
    }

    impl ActionHardwarePort for DegradablePort {
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            if self.fail_clear_temp.load(Ordering::SeqCst) {
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "injected clear_temp_profile failure",
                ));
            }
            Ok(())
        }
        fn persist_deferred_base_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            Ok(())
        }
        fn execute_domain_command(
            &self,
            _cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<Value, ActionError> {
            Ok(json!({ "ok": true }))
        }
    }

    fn make_env(correlation_id: u64, payload: ActionPayload) -> ActionEnvelope {
        ActionEnvelope {
            correlation_id,
            request: ActionRequest {
                id: payload.action_id(),
                schema_version: CONTRACT_VERSION,
                idempotency_key: None,
                expected_revision: None,
                deadline_ms: None,
                payload,
                lease: None,
            },
            origin: ActionOrigin::Dbus {
                sender: ":1.42".to_string(),
                uid: 0,
            },
            auth: AuthContext {
                principal: CallerPrincipal::unix_uid(0, Some(":1.42".to_string())),
                granted: PrivilegeLevel::ManageHardware,
                trust_zone: TrustZone::Zone3UserSession,
            },
            session: Some(SessionIdentity {
                connection_id: ":1.42".to_string(),
                generation: 1,
                principal: "uid:0".to_string(),
            }),
        }
    }

    fn trigger_degraded_temp_profile(
        exec: &ActionExecutor,
        clock: &MockDeterministicClock,
        port: &DegradablePort,
        corr_id: u64,
    ) {
        port.fail_clear_temp.store(false, Ordering::SeqCst);
        let acq = exec.execute(make_env(
            corr_id,
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                ttl_ms: Some(100),
                payload: json!({ "profile_id": "gaming" }),
            }),
        ));
        assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));
        port.fail_clear_temp.store(true, Ordering::SeqCst);
        clock.advance_awake(Duration::from_millis(200));
        clock.advance_boot(Duration::from_millis(200));
        assert!(exec.reconcile_expired_leases().is_err());
        assert_ne!(
            exec.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_PROFILE,
            0,
            "DEGRADED_TEMP_PROFILE bit must be set after failed temp-profile expiry"
        );
    }

    #[test]
    fn rev9_p1_commands_clear_degraded_temp_profile_bit_directly_before_reconcile() {
        let clock = Arc::new(MockDeterministicClock::new(
            [0x44; 16],
            1_000_000_000,
            1_000_000_000,
            0,
        ));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        store.commit_transition(|st| {
            st.observed.lifecycle = LifecycleState::Running;
            st.observed.ownership = OwnershipState::Claimed(1);
            st.observed.thermal_safety = crate::state::ThermalSafetyState::Normal;
            *st.transition_status = TransitionStatus::Converged;
            st.desired.base_profile_id = "default".to_string();
            st.desired.active_profile_id = "default".to_string();
            for d in HardwareDomain::ALL {
                st.observed
                    .domain_health
                    .insert(d.as_str().into(), HardwareHealth::Healthy);
            }
        });
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        arbiter.claim_ownership().expect("claim");
        let port = Arc::new(DegradablePort {
            fail_clear_temp: AtomicBool::new(false),
        });
        let exec = ActionExecutor::with_hardware_port(
            Arc::clone(&store),
            Arc::new(LeaseManager::default()),
            Arc::clone(&arbiter),
            Arc::new(CapabilityRegistry::default()),
            Arc::new(EventBus::new()),
            Arc::clone(&clock) as Arc<dyn DeterministicClock>,
            false,
            Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
        );

        // 1. SetActiveProfile clears DEGRADED_TEMP_PROFILE bit directly (no reconcile call).
        trigger_degraded_temp_profile(&exec, &clock, &port, 1);
        port.fail_clear_temp.store(false, Ordering::SeqCst);
        let sw = exec.execute(make_env(
            2,
            ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: "performance".to_string(),
            }),
        ));
        assert!(matches!(sw.outcome, ActionOutcome::Applied { .. }));
        assert_eq!(
            exec.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_PROFILE,
            0,
            "SetActiveProfile must clear DEGRADED_TEMP_PROFILE directly before reconcile"
        );

        // 2. ApplyProfile clears DEGRADED_TEMP_PROFILE bit directly (no reconcile call).
        trigger_degraded_temp_profile(&exec, &clock, &port, 3);
        port.fail_clear_temp.store(false, Ordering::SeqCst);
        let apply = exec.execute(make_env(
            4,
            ActionPayload::Core(CoreCommand::ApplyProfile {
                profile_json: r#"{"id":"performance","name":"Performance"}"#.to_string(),
            }),
        ));
        assert!(matches!(apply.outcome, ActionOutcome::Applied { .. }));
        assert_eq!(
            exec.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_PROFILE,
            0,
            "ApplyProfile must clear DEGRADED_TEMP_PROFILE directly before reconcile"
        );

        // 3. AcquireLease(TempProfile) clears DEGRADED_TEMP_PROFILE bit directly (no reconcile call).
        trigger_degraded_temp_profile(&exec, &clock, &port, 5);
        port.fail_clear_temp.store(false, Ordering::SeqCst);
        let acq = exec.execute(make_env(
            6,
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                ttl_ms: Some(500),
                payload: json!({ "profile_id": "silent" }),
            }),
        ));
        assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));
        assert_eq!(
            exec.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_PROFILE,
            0,
            "AcquireLease(TempProfile) must clear DEGRADED_TEMP_PROFILE directly before reconcile"
        );

        arbiter.shutdown_workers();
    }
}
