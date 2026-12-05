// SPDX-License-Identifier: GPL-3.0-or-later
//! 4-class `EventBus` (`State`, `Edge`, `Stream`, `Safety`) and typed `ActionExecutor` implementing
//! the 7-step ingress pipeline, bounded per-principal FIFO idempotency cache, atomic CAS, and the
//! 4 additive M16 D-Bus DTO builders (`M16.CORE`, `M16 §2.1`, `§2.2`, `§4.3`).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    CallerPrincipal, CoreCommand, ExecuteActionResponseDto, GetActiveLeasesResponseDto,
    GetCapabilitiesResponseDto, GetDiagnosticsResponseDto, LeaseRequest, LeaseResource, LeaseScope,
    LifecycleState, OwnershipState, SystemEvent, TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::DeterministicClock;

use crate::arbiter::{HardwareArbiter, HardwareDomain};
use crate::controllers::CapabilityRegistry;
use crate::lease::{LeaseError, LeaseManager};
pub use crate::ports::{ActionHardwarePort, UnboundHardwarePort};
use crate::state::{HardwareHealth, Observation, StateStore, TransitionStatus};

/// Bounded per-principal idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_PER_PRINCIPAL: usize = 64;
/// Bounded global idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_GLOBAL: usize = 512;

pub use crate::event_bus::{EdgeEmitError, EventBus, SafetyLatchSnapshot};

#[derive(Clone)]
enum IdempotencyEntry {
    InFlight {
        canonical_request: Vec<u8>,
    },
    Completed {
        canonical_request: Vec<u8>,
        outcome: ActionOutcome,
    },
}

#[derive(Default)]
struct IdempotencyCache {
    next_seq: u64,
    entries: HashMap<Arc<str>, HashMap<Arc<str>, IdempotencyEntry>>,
    global_order: BTreeMap<u64, (Arc<str>, Arc<str>)>,
    per_principal_order: HashMap<Arc<str>, BTreeMap<u64, Arc<str>>>,
}

impl IdempotencyCache {
    fn get(&self, principal: &str, key: &str) -> Option<&IdempotencyEntry> {
        self.entries.get(principal)?.get(key)
    }

    fn reserve_in_flight(
        &mut self,
        principal: Arc<str>,
        key: Arc<str>,
        canonical_request: Vec<u8>,
    ) {
        self.entries
            .entry(principal)
            .or_default()
            .insert(key, IdempotencyEntry::InFlight { canonical_request });
    }

    fn abort_in_flight(&mut self, principal: &str, key: &str) {
        let should_prune = if let Some(map) = self.entries.get_mut(principal) {
            if matches!(map.get(key), Some(IdempotencyEntry::InFlight { .. })) {
                map.remove(key);
            }
            map.is_empty()
        } else {
            false
        };
        if should_prune {
            self.entries.remove(principal);
        }
    }

    /// Commits a completed outcome with strict O(log N) per-principal & global FIFO eviction.
    fn commit_completed(&mut self, principal: Arc<str>, key: Arc<str>, outcome: ActionOutcome) {
        let canonical_request = {
            let Some(map) = self.entries.get_mut(principal.as_ref()) else {
                return;
            };
            match map.get(key.as_ref()) {
                Some(IdempotencyEntry::Completed { .. }) | None => return,
                Some(IdempotencyEntry::InFlight { .. }) => {}
            }
            match map.remove(key.as_ref()) {
                Some(IdempotencyEntry::InFlight { canonical_request }) => canonical_request,
                _ => return,
            }
        };

        if let Some(p_order) = self.per_principal_order.get_mut(principal.as_ref()) {
            while p_order.len() >= MAX_IDEMPOTENCY_PER_PRINCIPAL {
                if let Some((old_seq, old_key)) = p_order.pop_first() {
                    self.global_order.remove(&old_seq);
                    if let Some(map) = self.entries.get_mut(principal.as_ref()) {
                        map.remove(old_key.as_ref());
                    }
                }
            }
        }

        while self.global_order.len() >= MAX_IDEMPOTENCY_GLOBAL {
            let Some((old_seq, (old_principal, old_key))) = self.global_order.pop_first() else {
                break;
            };
            let prune_entries = if let Some(map) = self.entries.get_mut(old_principal.as_ref()) {
                map.remove(old_key.as_ref());
                map.is_empty()
            } else {
                false
            };
            if prune_entries {
                self.entries.remove(old_principal.as_ref());
            }
            let prune_order =
                if let Some(p_order) = self.per_principal_order.get_mut(old_principal.as_ref()) {
                    p_order.remove(&old_seq);
                    p_order.is_empty()
                } else {
                    false
                };
            if prune_order {
                self.per_principal_order.remove(old_principal.as_ref());
            }
        }

        let seq = self.next_seq;
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .expect("IdempotencyCache seq overflow");

        self.entries
            .entry(Arc::clone(&principal))
            .or_default()
            .insert(
                Arc::clone(&key),
                IdempotencyEntry::Completed {
                    canonical_request,
                    outcome,
                },
            );
        self.global_order
            .insert(seq, (Arc::clone(&principal), Arc::clone(&key)));
        self.per_principal_order
            .entry(principal)
            .or_default()
            .insert(seq, key);
    }
}

fn canonical_request_bytes(
    payload: &ActionPayload,
    lease: &Option<ucc_contracts::LeaseSpec>,
) -> Result<Vec<u8>, ActionError> {
    let mut bytes = serde_json::to_vec(payload).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("failed to serialize action payload: {e}"),
        )
    })?;
    bytes.push(0x1f);
    serde_json::to_writer(&mut bytes, lease).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("failed to serialize lease spec: {e}"),
        )
    })?;
    Ok(bytes)
}

/// Typed `ActionExecutor` implementing the 7-step ingress pipeline (`M16 §2.1`).
pub struct ActionExecutor {
    state_store: Arc<StateStore>,
    lease_manager: Arc<LeaseManager>,
    arbiter: Arc<HardwareArbiter>,
    capabilities: Arc<CapabilityRegistry>,
    event_bus: Arc<EventBus>,
    clock: Arc<dyn DeterministicClock>,
    read_only_preview: AtomicBool,
    hardware_port: Option<Arc<dyn ActionHardwarePort>>,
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
            hardware_port: None,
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
            hardware_port: Some(hardware_port),
            idempotency: Mutex::new(IdempotencyCache::default()),
            idempotency_cv: Condvar::new(),
        }
    }

    /// Toggles `ReadOnlyPreview` mode at runtime (used in tests and safe preview mode).
    pub fn set_read_only_preview(&self, enabled: bool) {
        self.read_only_preview.store(enabled, Ordering::Release);
    }

    /// Lock-free builder for `GetCapabilitiesJSON() -> s`.
    #[must_use]
    pub fn get_capabilities_dto(&self) -> GetCapabilitiesResponseDto {
        GetCapabilitiesResponseDto::from_snapshot((*self.capabilities.snapshot()).clone())
    }

    /// Builder for `GetActiveLeasesJSON() -> s` (unredacted internal/admin view).
    #[must_use]
    pub fn get_active_leases_dto(&self) -> GetActiveLeasesResponseDto {
        let now_ns = self.clock.awake_now().as_nanos();
        let (generation, leases) = self.lease_manager.active_leases(now_ns);
        GetActiveLeasesResponseDto {
            contract_version: CONTRACT_VERSION,
            generation,
            leases,
        }
    }

    /// Builder for `GetActiveLeasesJSON() -> s` with cross-user redaction (`M16 §4.4`):
    /// non-admin callers only see full details for their own leases.
    #[must_use]
    pub fn get_active_leases_dto_for(
        &self,
        viewer: &CallerPrincipal,
        trust_zone: TrustZone,
    ) -> GetActiveLeasesResponseDto {
        let is_admin = trust_zone == TrustZone::Zone1Core || viewer.uid == Some(0);
        let now_ns = self.clock.awake_now().as_nanos();
        let (generation, mut leases) = self.lease_manager.active_leases(now_ns);
        if !is_admin {
            for lease in &mut leases {
                if lease.principal != viewer.quota_key {
                    lease.principal = "<redacted>".to_string();
                    lease.session = None;
                    lease.payload = serde_json::Value::Null;
                }
            }
        }
        GetActiveLeasesResponseDto {
            contract_version: CONTRACT_VERSION,
            generation,
            leases,
        }
    }

    /// Builder for `GetDiagnosticsJSON() -> s` (0 dGPU D3cold wakeups, consistent active lease count).
    #[must_use]
    pub fn get_diagnostics_dto(&self) -> GetDiagnosticsResponseDto {
        let snap = self.state_store.load();
        let now_ns = self.clock.awake_now().as_nanos();
        let mut domain_health = BTreeMap::new();
        for domain in HardwareDomain::ALL {
            domain_health.insert(
                domain.as_str().to_string(),
                self.arbiter.domain_health(domain).as_str().to_string(),
            );
        }
        let active_lease_count = self.lease_manager.active_count(now_ns);
        let (ownership, arbiter_epoch) = self.arbiter.ownership_and_epoch();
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

    /// Executes an authenticated `ActionEnvelope` through the 7-step ingress pipeline (`M16 §2.1`).
    pub fn execute(&self, env: ActionEnvelope) -> ExecuteActionResponseDto {
        let correlation_id = env.correlation_id;
        let outcome = self.execute_inner(env);
        ExecuteActionResponseDto {
            contract_version: CONTRACT_VERSION,
            correlation_id,
            outcome,
        }
    }

    fn execute_inner(&self, mut env: ActionEnvelope) -> ActionOutcome {
        // Step 1–3: Single-pass pre-auth structural/safety validation + privilege resolution.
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

        // Step 4: ReadOnlyPreview check BEFORE idempotency replay so cached keys cannot bypass preview.
        if self.read_only_preview.load(Ordering::Acquire)
            && !env.request.payload.is_read_only_preview_exempt()
        {
            return ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::ReadOnlyPreview,
                "mutations are blocked in ReadOnlyPreview mode",
            ));
        }

        // Step 4a: Atomic idempotency check + InFlight reservation (zero TOCTOU, zero alloc when unused).
        struct IdemGuard<'a> {
            exec: &'a ActionExecutor,
            principal: Arc<str>,
            key: Arc<str>,
            armed: bool,
        }
        impl Drop for IdemGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let mut cache = self
                        .exec
                        .idempotency
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    cache.abort_in_flight(&self.principal, &self.key);
                    self.exec.idempotency_cv.notify_all();
                }
            }
        }

        let idem_guard: Option<IdemGuard<'_>> = if let Some(idem_key) =
            env.request.idempotency_key.take()
        {
            let canonical = match canonical_request_bytes(&env.request.payload, &env.request.lease)
            {
                Ok(b) => b,
                Err(err) => return ActionOutcome::Rejected(err),
            };
            let mut cache = self.idempotency.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match cache.get(env.auth.principal.quota_key.as_str(), idem_key.as_str()) {
                    Some(IdempotencyEntry::Completed {
                        canonical_request,
                        outcome,
                    }) => {
                        if canonical_request == &canonical {
                            return outcome.clone();
                        }
                        return ActionOutcome::Rejected(ActionError::non_retryable(
                            ActionErrorCode::IdempotencyConflict,
                            format!("idempotency_key '{idem_key}' reused with different payload"),
                        ));
                    }
                    Some(IdempotencyEntry::InFlight { canonical_request }) => {
                        if canonical_request != &canonical {
                            return ActionOutcome::Rejected(ActionError::non_retryable(
                                ActionErrorCode::IdempotencyConflict,
                                format!(
                                    "idempotency_key '{idem_key}' reused with different payload"
                                ),
                            ));
                        }
                        cache = self
                            .idempotency_cv
                            .wait(cache)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    None => {
                        let principal_arc: Arc<str> =
                            Arc::from(env.auth.principal.quota_key.as_str());
                        let key_arc: Arc<str> = Arc::from(idem_key);
                        cache.reserve_in_flight(
                            Arc::clone(&principal_arc),
                            Arc::clone(&key_arc),
                            canonical,
                        );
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

        // Step 5: Hardware/lifecycle/ownership gate (reject mutations when fenced, suspending, or EC poisoned).
        let cur_snap = self.state_store.load();
        let ownership = self.arbiter.ownership();
        if matches!(
            cur_snap.observed.lifecycle,
            LifecycleState::Suspending
                | LifecycleState::Suspended
                | LifecycleState::Resuming
                | LifecycleState::ShuttingDown
                | LifecycleState::Stopped
        ) || matches!(
            ownership,
            OwnershipState::Fenced(_) | OwnershipState::Revoking(_)
        ) || self.arbiter.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned
        {
            return ActionOutcome::Rejected(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "daemon is fenced, suspending/stopping, or EC domain is poisoned",
            ));
        }
        drop(cur_snap);

        // Step 6 & 7: Explicit dispatch for all 34 CoreCommand variants (zero wildcard no-ops!).
        let now_ns = self.clock.awake_now().as_nanos();
        let expected_rev = env.request.expected_revision;
        let outcome = match env.request.payload {
            ActionPayload::Core(CoreCommand::SetSensorDataCollectionStatus { enabled }) => {
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        st.desired.sensor_data_collection = enabled;
                        Ok(())
                    }) {
                    Ok((rev, _, ())) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "sensor_data_collection": enabled }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::SetModeButtonAction { action }) => {
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        st.desired.mode_button_action = action.clone();
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        Ok(())
                    }) {
                    Ok((rev, _, ())) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "mode_button_action": action }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        port.set_display_brightness(percent)?;
                        st.desired.display_brightness_overlay = Some(percent);
                        st.desired.revisions.display_gen =
                            st.desired.revisions.display_gen.saturating_add(1);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        st.observed.ec_live.display_brightness = Observation::write_through(
                            percent,
                            now_ns,
                            "write_through",
                            st.desired.revisions.display_gen,
                        );
                        Ok(())
                    }) {
                    Ok((rev, _, ())) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "percent": percent }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::SetWebcam { enabled }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        port.set_webcam(enabled)?;
                        st.desired.webcam_overlay = Some(enabled);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        st.observed.ec_live.webcam_enabled =
                            Observation::write_through(enabled, now_ns, "write_through", 0);
                        Ok(())
                    }) {
                    Ok((rev, _, ())) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "webcam_enabled": enabled }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::SetFnLockStatus { enabled }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        port.set_fn_lock_status(enabled)?;
                        st.desired.fn_lock_overlay = Some(enabled);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        st.observed.ec_live.fn_lock_enabled =
                            Observation::write_through(enabled, now_ns, "write_through", 0);
                        Ok(())
                    }) {
                    Ok((rev, _, ())) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "fn_lock_enabled": enabled }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::SetTempProfile { profile_id }) => {
                let scope = env
                    .request
                    .lease
                    .as_ref()
                    .map_or(LeaseScope::ExplicitOrProfileBound, |l| l.scope);
                let ttl_ms = env.request.lease.as_ref().and_then(|l| l.ttl_ms);
                let is_hw_key = matches!(env.origin, ActionOrigin::HardwareKey { .. });
                let priority =
                    LeaseManager::resolve_server_priority(env.auth.trust_zone, is_hw_key);
                let lease_req = LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope,
                    priority,
                    principal: env.auth.principal,
                    session: env.session,
                    ttl_ms,
                    revoke_on_power_state_change: true,
                    is_active_console: false,
                    payload: json!({ "profile_id": profile_id }),
                };
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        if let Some(port) = self.hardware_port.as_ref() {
                            port.apply_temp_profile(&profile_id)?;
                        }
                        let handle = self
                            .lease_manager
                            .acquire(lease_req, now_ns)
                            .map_err(map_lease_error)?;
                        st.desired.active_profile_id = profile_id.clone();
                        st.desired.revisions.profile_gen =
                            st.desired.revisions.profile_gen.saturating_add(1);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        *st.transition_status = TransitionStatus::Converged;
                        Ok(handle.lease_id)
                    }) {
                    Ok((rev, _, lease_id)) => {
                        self.event_bus.emit_state(SystemEvent::ProfileApplied {
                            profile_id,
                            keyboard_profile_id: String::new(),
                            fan_profile_id: String::new(),
                            generation: rev,
                        });
                        ActionOutcome::Applied {
                            generation: rev,
                            data: json!({ "lease_id": lease_id }),
                        }
                    }
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::ClearTempProfile) => {
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        if let Some(port) = self.hardware_port.as_ref() {
                            port.clear_temp_profile()?;
                        }
                        let revoked = self
                            .lease_manager
                            .revoke_profile_bound(&LeaseResource::TempProfile);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        Ok(revoked.len())
                    }) {
                    Ok((rev, _, revoked_count)) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "revoked_count": revoked_count }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource,
                scope,
                ttl_ms,
                payload,
            }) => {
                let pub_rev = self.state_store.load().published_revision;
                if let Some(exp) = expected_rev {
                    if pub_rev != exp {
                        return stale_rev_outcome(exp, pub_rev);
                    }
                }
                let is_hw_key = matches!(env.origin, ActionOrigin::HardwareKey { .. });
                let priority =
                    LeaseManager::resolve_server_priority(env.auth.trust_zone, is_hw_key);
                let lease_req = LeaseRequest {
                    resource,
                    scope,
                    priority,
                    principal: env.auth.principal,
                    session: env.session,
                    ttl_ms,
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload,
                };
                match self.lease_manager.acquire(lease_req, now_ns) {
                    Ok(handle) => ActionOutcome::Applied {
                        generation: pub_rev,
                        data: json!({ "lease_id": handle.lease_id }),
                    },
                    Err(e) => ActionOutcome::Rejected(map_lease_error(e)),
                }
            }
            ActionPayload::Core(CoreCommand::ReleaseLease { lease_id }) => {
                let pub_rev = self.state_store.load().published_revision;
                if let Some(exp) = expected_rev {
                    if pub_rev != exp {
                        return stale_rev_outcome(exp, pub_rev);
                    }
                }
                match self
                    .lease_manager
                    .release_authorized(lease_id, &env.auth, now_ns)
                {
                    Ok(handle) => ActionOutcome::Applied {
                        generation: pub_rev,
                        data: json!({ "released_lease_id": handle.lease_id }),
                    },
                    Err(e) => ActionOutcome::Rejected(map_lease_error(e)),
                }
            }
            ActionPayload::Core(CoreCommand::ManagePluginReserved { .. }) => {
                ActionOutcome::Rejected(ActionError::non_retryable(
                    ActionErrorCode::UnsupportedInVersion,
                    "ManagePlugins is reserved in v1.1/v1.2",
                ))
            }
            // Hardware/HAL/config domain commands route through ActionHardwarePort (issues #34/#35).
            ActionPayload::Core(
                cmd @ (CoreCommand::SetActiveProfile { .. }
                | CoreCommand::ApplyProfile { .. }
                | CoreCommand::AddCustomProfile { .. }
                | CoreCommand::SaveCustomProfile { .. }
                | CoreCommand::UpdateCustomProfile { .. }
                | CoreCommand::DeleteCustomProfile { .. }
                | CoreCommand::SetManualPowerMode { .. }
                | CoreCommand::SetStateMap { .. }
                | CoreCommand::SetBatchStateMap { .. }
                | CoreCommand::ApplyFanProfiles { .. }
                | CoreCommand::RevertFanProfiles
                | CoreCommand::SetNvidiaPowerOffset { .. }
                | CoreCommand::SetMuxBootMode { .. }
                | CoreCommand::SetChargeThresholds { .. }
                | CoreCommand::SetChargeProfile { .. }
                | CoreCommand::SetPowerDeviceSettings { .. }
                | CoreCommand::SetKeyboardBacklightStates { .. }
                | CoreCommand::SetLightbarSettings { .. }
                | CoreCommand::SetWaterCoolerFanSpeed { .. }
                | CoreCommand::SetWaterCoolerPumpVoltage { .. }
                | CoreCommand::SetWaterCoolerAutoControl { .. }
                | CoreCommand::EnableWaterCooler { .. }
                | CoreCommand::RegisterPowerRequest { .. }
                | CoreCommand::UnregisterPowerRequest { .. }),
            ) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                let snap = self.state_store.load();
                let pub_rev = snap.published_revision;
                if let Some(exp) = expected_rev {
                    if pub_rev != exp {
                        return stale_rev_outcome(exp, pub_rev);
                    }
                }
                if is_state_blocked(snap.observed.lifecycle, snap.observed.ownership) {
                    return ActionOutcome::Rejected(hardware_unavailable_error());
                }
                drop(snap);
                match port.execute_domain_command(
                    &cmd,
                    &env.auth,
                    env.session.as_ref(),
                    env.request.lease.as_ref(),
                    now_ns,
                ) {
                    Ok(data) => ActionOutcome::Applied {
                        generation: self.state_store.load().published_revision,
                        data,
                    },
                    Err(err) => ActionOutcome::Rejected(err),
                }
            }
        };

        // Commit terminal Applied outcomes (otherwise IdemGuard aborts InFlight on drop).
        if let Some(mut guard) = idem_guard {
            if matches!(outcome, ActionOutcome::Applied { .. }) {
                let mut cache = self.idempotency.lock().unwrap_or_else(|e| e.into_inner());
                cache.commit_completed(
                    Arc::clone(&guard.principal),
                    Arc::clone(&guard.key),
                    outcome.clone(),
                );
                guard.armed = false;
                self.idempotency_cv.notify_all();
            }
        }

        if let ActionOutcome::Applied { generation, .. } = &outcome {
            self.event_bus.notify_stream(*generation);
        }

        outcome
    }
}

fn is_state_blocked(lifecycle: LifecycleState, ownership: OwnershipState) -> bool {
    matches!(
        lifecycle,
        LifecycleState::Suspending
            | LifecycleState::Suspended
            | LifecycleState::Resuming
            | LifecycleState::ShuttingDown
            | LifecycleState::Stopped
    ) || matches!(
        ownership,
        OwnershipState::Fenced(_) | OwnershipState::Revoking(_)
    )
}

fn unbound_hw_error(action_id: &str) -> ActionError {
    ActionError::non_retryable(
        ActionErrorCode::CapabilityUnavailable,
        format!("action '{action_id}' requires hardware controller binding in facade"),
    )
}

fn hardware_unavailable_error() -> ActionError {
    ActionError::retryable(
        ActionErrorCode::HardwareUnavailable,
        "daemon is fenced, suspending/stopping, or EC domain is poisoned",
    )
}

fn stale_rev_outcome(expected: u64, actual: u64) -> ActionOutcome {
    ActionOutcome::Rejected(ActionError::retryable(
        ActionErrorCode::StaleRevision,
        format!("stale revision: expected {expected}, actual {actual}"),
    ))
}

fn map_lease_error(err: LeaseError) -> ActionError {
    match err {
        LeaseError::GlobalQuotaExceeded { .. } | LeaseError::PrincipalQuotaExceeded { .. } => {
            ActionError::retryable(ActionErrorCode::LeaseLimitExceeded, err.to_string())
        }
        LeaseError::NotOwner { .. } | LeaseError::SessionPrincipalMismatch { .. } => {
            ActionError::non_retryable(ActionErrorCode::AuthDenied, err.to_string())
        }
        other => ActionError::non_retryable(ActionErrorCode::ValidationError, other.to_string()),
    }
}
