// SPDX-License-Identifier: GPL-3.0-or-later
//! 4-class `EventBus` (`State`, `Edge`, `Stream`, `Safety`) and typed `ActionExecutor` implementing
//! the 7-step ingress pipeline, bounded per-principal FIFO idempotency cache, atomic CAS, and the
//! 4 additive M16 D-Bus DTO builders (`M16.CORE`, `M16 §2.1`, `§2.2`, `§4.3`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, watch};
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOutcome, ActionPayload, CoreCommand,
    ExecuteActionResponseDto, GetActiveLeasesResponseDto, GetCapabilitiesResponseDto,
    GetDiagnosticsResponseDto, LeaseRequest, LeaseResource, LeaseScope, LifecycleState,
    SystemEvent, CONTRACT_VERSION,
};
use ucc_core::clock::DeterministicClock;

use crate::arbiter::{HardwareArbiter, HardwareDomain};
use crate::controllers::CapabilityRegistry;
use crate::lease::{LeaseError, LeaseManager};
use crate::state::{HardwareHealth, Observation, StateStore, ThermalSafetyState, TransitionStatus};

/// Bounded per-principal idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_PER_PRINCIPAL: usize = 64;
/// Bounded global idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_GLOBAL: usize = 512;

/// Typed error returned by `EventBus::try_emit_edge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum EdgeEmitError {
    #[error("edge event channel full (capacity 64)")]
    Full,
    #[error("edge event receiver closed")]
    Closed,
}

/// Snapshot published on the `Safety` watch channel (`M16 §2.2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyLatchSnapshot {
    pub thermal_safety: ThermalSafetyState,
    pub lifecycle: LifecycleState,
    pub arbiter_epoch: u64,
}

impl Default for SafetyLatchSnapshot {
    fn default() -> Self {
        Self {
            thermal_safety: ThermalSafetyState::Normal,
            lifecycle: LifecycleState::Starting,
            arbiter_epoch: 0,
        }
    }
}

/// 4-class event bus isolating `State`, `Edge`, `Stream`, and `Safety` channels (`M16 §2.2`).
pub struct EventBus {
    state_tx: broadcast::Sender<SystemEvent>,
    edge_tx: mpsc::Sender<SystemEvent>,
    edge_rx: Mutex<Option<mpsc::Receiver<SystemEvent>>>,
    stream_tx: watch::Sender<u64>,
    safety_tx: watch::Sender<SafetyLatchSnapshot>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    /// Creates a new `EventBus` with `broadcast(256)` for `State`, `mpsc(64)` for `Edge`,
    /// `watch` for `Stream` revision ticks, and `watch` for `Safety` latches.
    #[must_use]
    pub fn new() -> Self {
        let (state_tx, _) = broadcast::channel(256);
        let (edge_tx, edge_rx) = mpsc::channel(64);
        let (stream_tx, _) = watch::channel(0u64);
        let (safety_tx, _) = watch::channel(SafetyLatchSnapshot::default());
        Self {
            state_tx,
            edge_tx,
            edge_rx: Mutex::new(Some(edge_rx)),
            stream_tx,
            safety_tx,
        }
    }

    /// Emits a `State` class event (subscribers that lag recover from `StateStore::snapshot()`).
    pub fn emit_state(&self, event: SystemEvent) {
        let _ = self.state_tx.send(event);
    }

    /// Subscribes to `State` class events.
    #[must_use]
    pub fn subscribe_state(&self) -> broadcast::Receiver<SystemEvent> {
        self.state_tx.subscribe()
    }

    /// Emits an `Edge` class event on the isolated `mpsc(64)` channel (never subject to broadcast lag).
    pub fn try_emit_edge(&self, event: SystemEvent) -> Result<(), EdgeEmitError> {
        self.edge_tx.try_send(event).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => EdgeEmitError::Full,
            mpsc::error::TrySendError::Closed(_) => EdgeEmitError::Closed,
        })
    }

    /// Takes the single consumer receiver for `Edge` events (e.g. `ActionExecutor` input loop).
    pub fn take_edge_receiver(&self) -> Option<mpsc::Receiver<SystemEvent>> {
        self.edge_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Notifies `Stream` subscribers of a monotonic `StateSnapshot::published_revision`.
    pub fn notify_stream(&self, published_revision: u64) {
        self.stream_tx.send_if_modified(|cur| {
            if published_revision > *cur {
                *cur = published_revision;
                true
            } else {
                false
            }
        });
    }

    /// Subscribes to `Stream` revision updates.
    #[must_use]
    pub fn subscribe_stream(&self) -> watch::Receiver<u64> {
        self.stream_tx.subscribe()
    }

    /// Publishes a `Safety` latch snapshot (always delivers the latest state without lag loss).
    pub fn publish_safety(&self, latch: SafetyLatchSnapshot) {
        let _ = self.safety_tx.send(latch);
    }

    /// Subscribes to `Safety` latch updates.
    #[must_use]
    pub fn subscribe_safety(&self) -> watch::Receiver<SafetyLatchSnapshot> {
        self.safety_tx.subscribe()
    }
}

#[derive(Clone)]
struct CachedIdempotency {
    canonical_request: Vec<u8>,
    outcome: ActionOutcome,
}

#[derive(Default)]
struct IdempotencyCache {
    entries: BTreeMap<(String, String), CachedIdempotency>,
    global_order: VecDeque<(String, String)>,
    per_principal_order: BTreeMap<String, VecDeque<String>>,
}

impl IdempotencyCache {
    fn get(&self, principal: &str, key: &str) -> Option<&CachedIdempotency> {
        self.entries.get(&(principal.to_string(), key.to_string()))
    }

    /// Inserts with strict per-principal FIFO eviction (never freezes after 64 keys and never
    /// evicts another principal's key before enforcing own quota).
    fn insert(
        &mut self,
        principal: String,
        key: String,
        canonical_request: Vec<u8>,
        outcome: ActionOutcome,
    ) {
        let k = (principal.clone(), key.clone());
        if self.entries.contains_key(&k) {
            return;
        }

        // 1. Enforce per-principal FIFO bound by evicting the oldest key of THIS principal only.
        let p_queue = self
            .per_principal_order
            .entry(principal.clone())
            .or_default();
        while p_queue.len() >= MAX_IDEMPOTENCY_PER_PRINCIPAL {
            if let Some(old_key) = p_queue.pop_front() {
                self.entries.remove(&(principal.clone(), old_key));
            }
        }

        // 2. Enforce global bound by evicting the oldest still-present key globally.
        while self.entries.len() >= MAX_IDEMPOTENCY_GLOBAL {
            let Some(oldest) = self.global_order.pop_front() else {
                break;
            };
            if self.entries.remove(&oldest).is_some() {
                if let Some(q) = self.per_principal_order.get_mut(&oldest.0) {
                    if let Some(pos) = q.iter().position(|x| x == &oldest.1) {
                        q.remove(pos);
                    }
                    if q.is_empty() {
                        self.per_principal_order.remove(&oldest.0);
                    }
                }
            }
        }

        self.entries.insert(
            k.clone(),
            CachedIdempotency {
                canonical_request,
                outcome,
            },
        );
        self.global_order.push_back(k);
        self.per_principal_order
            .entry(principal)
            .or_default()
            .push_back(key);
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
    let lease_bytes = serde_json::to_vec(lease).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("failed to serialize lease spec: {e}"),
        )
    })?;
    bytes.extend_from_slice(&lease_bytes);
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
    idempotency: Mutex<IdempotencyCache>,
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
            idempotency: Mutex::new(IdempotencyCache::default()),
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

    /// Builder for `GetActiveLeasesJSON() -> s`.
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

    /// Builder for `GetDiagnosticsJSON() -> s` (0 dGPU D3cold wakeups, consistent active lease count).
    #[must_use]
    pub fn get_diagnostics_dto(&self) -> GetDiagnosticsResponseDto {
        let snap = self.state_store.load();
        let now_ns = self.clock.awake_now().as_nanos();
        let domain_health = self
            .arbiter
            .all_domain_health()
            .into_iter()
            .map(|(k, v)| (k, v.as_str().to_string()))
            .collect();
        let active_lease_count = self.lease_manager.active_count(now_ns);
        GetDiagnosticsResponseDto {
            contract_version: CONTRACT_VERSION,
            lifecycle: snap.observed.lifecycle,
            ownership: self.arbiter.ownership(),
            thermal_safety: snap.observed.thermal_safety.as_str().to_string(),
            transition_status: snap.transition_status.as_str().to_string(),
            arbiter_epoch: self.arbiter.current_epoch(),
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

    fn execute_inner(&self, env: ActionEnvelope) -> ActionOutcome {
        // Step 1: Pre-auth structural & safety validation.
        if let Err(err) = env.request.validate_pre_auth() {
            return ActionOutcome::Rejected(err);
        }

        // Step 2 & 3: Privilege check (`granted >= required`).
        let required = env.request.payload.required_privilege();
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

        // Step 4a: Idempotency check (exact canonical payload comparison, zero hash collisions).
        let principal_key = env.auth.principal.quota_key.clone();
        let canonical = match canonical_request_bytes(&env.request.payload, &env.request.lease) {
            Ok(b) => b,
            Err(err) => return ActionOutcome::Rejected(err),
        };
        if let Some(ref idem_key) = env.request.idempotency_key {
            let cache = self.idempotency.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.get(&principal_key, idem_key) {
                if cached.canonical_request == canonical {
                    return cached.outcome.clone();
                }
                return ActionOutcome::Rejected(ActionError::non_retryable(
                    ActionErrorCode::IdempotencyConflict,
                    format!("idempotency_key '{idem_key}' reused with different payload"),
                ));
            }
        }

        // Step 5: Hardware/lifecycle gate (reject mutations when EC is Poisoned or daemon is stopping).
        let cur_snap = self.state_store.load();
        if matches!(
            cur_snap.observed.lifecycle,
            LifecycleState::ShuttingDown | LifecycleState::Stopped
        ) || self.arbiter.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned
        {
            return ActionOutcome::Rejected(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "daemon is shutting down or EC domain is poisoned",
            ));
        }
        drop(cur_snap);

        // Step 6 & 7: Explicit dispatch for all 34 CoreCommand variants (zero wildcard no-ops!).
        let now_ns = self.clock.awake_now().as_nanos();
        let expected_rev = env.request.expected_revision;
        let outcome = match env.request.payload {
            ActionPayload::Core(CoreCommand::SetSensorDataCollectionStatus { enabled }) => {
                match self.state_store.try_commit_transition(expected_rev, |st| {
                    st.desired.sensor_data_collection = enabled;
                }) {
                    Ok((rev, _)) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "sensor_data_collection": enabled }),
                    },
                    Err(actual) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                }
            }
            ActionPayload::Core(CoreCommand::SetModeButtonAction { action }) => {
                match self.state_store.try_commit_transition(expected_rev, |st| {
                    st.desired.mode_button_action = action.clone();
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                }) {
                    Ok((rev, _)) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "mode_button_action": action }),
                    },
                    Err(actual) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                }
            }
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent }) => {
                match self.state_store.try_commit_transition(expected_rev, |st| {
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
                }) {
                    Ok((rev, _)) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "percent": percent }),
                    },
                    Err(actual) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                }
            }
            ActionPayload::Core(CoreCommand::SetWebcam { enabled }) => {
                match self.state_store.try_commit_transition(expected_rev, |st| {
                    st.desired.webcam_overlay = Some(enabled);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                    st.observed.ec_live.webcam_enabled =
                        Observation::write_through(enabled, now_ns, "write_through", 0);
                }) {
                    Ok((rev, _)) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "webcam_enabled": enabled }),
                    },
                    Err(actual) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                }
            }
            ActionPayload::Core(CoreCommand::SetFnLockStatus { enabled }) => {
                match self.state_store.try_commit_transition(expected_rev, |st| {
                    st.desired.fn_lock_overlay = Some(enabled);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                    st.observed.ec_live.fn_lock_enabled =
                        Observation::write_through(enabled, now_ns, "write_through", 0);
                }) {
                    Ok((rev, _)) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "fn_lock_enabled": enabled }),
                    },
                    Err(actual) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                }
            }
            ActionPayload::Core(CoreCommand::SetTempProfile { profile_id }) => {
                let scope = env
                    .request
                    .lease
                    .as_ref()
                    .map_or(LeaseScope::ExplicitOrProfileBound, |l| l.scope);
                let ttl_ms = env.request.lease.as_ref().and_then(|l| l.ttl_ms);
                let priority = LeaseManager::resolve_server_priority(env.auth.trust_zone, false);
                let lease_req = LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope,
                    priority,
                    principal: env.auth.principal.clone(),
                    session: env.session.clone(),
                    ttl_ms,
                    revoke_on_power_state_change: true,
                    is_active_console: false,
                    payload: json!({ "profile_id": profile_id }),
                };
                match self.lease_manager.acquire(lease_req, now_ns) {
                    Ok(handle) => {
                        match self.state_store.try_commit_transition(expected_rev, |st| {
                            st.desired.active_profile_id = profile_id.clone();
                            st.desired.revisions.profile_gen =
                                st.desired.revisions.profile_gen.saturating_add(1);
                            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                            st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                            *st.transition_status = TransitionStatus::Converged;
                        }) {
                            Ok((rev, _)) => {
                                self.event_bus.emit_state(SystemEvent::ProfileApplied {
                                    profile_id,
                                    keyboard_profile_id: String::new(),
                                    fan_profile_id: String::new(),
                                    generation: rev,
                                });
                                ActionOutcome::Applied {
                                    generation: rev,
                                    data: json!({ "lease_id": handle.lease_id }),
                                }
                            }
                            Err(actual) => {
                                // Roll back just-acquired lease on CAS failure.
                                let _ = self.lease_manager.release_authorized(
                                    handle.lease_id,
                                    &env.auth,
                                    now_ns,
                                );
                                stale_rev_outcome(expected_rev.unwrap_or(0), actual)
                            }
                        }
                    }
                    Err(e) => ActionOutcome::Rejected(map_lease_error(e)),
                }
            }
            ActionPayload::Core(CoreCommand::ClearTempProfile) => {
                let revoked = self
                    .lease_manager
                    .revoke_profile_bound(&LeaseResource::TempProfile);
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                });
                ActionOutcome::Applied {
                    generation: rev,
                    data: json!({ "revoked_count": revoked.len() }),
                }
            }
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource,
                scope,
                ttl_ms,
                payload,
            }) => {
                let priority = LeaseManager::resolve_server_priority(env.auth.trust_zone, false);
                let lease_req = LeaseRequest {
                    resource,
                    scope,
                    priority,
                    principal: env.auth.principal.clone(),
                    session: env.session.clone(),
                    ttl_ms,
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload,
                };
                match self.lease_manager.acquire(lease_req, now_ns) {
                    Ok(handle) => {
                        let pub_rev = self.state_store.load().published_revision;
                        ActionOutcome::Applied {
                            generation: pub_rev,
                            data: json!({ "lease_id": handle.lease_id }),
                        }
                    }
                    Err(e) => ActionOutcome::Rejected(map_lease_error(e)),
                }
            }
            ActionPayload::Core(CoreCommand::ReleaseLease { lease_id }) => {
                match self
                    .lease_manager
                    .release_authorized(lease_id, &env.auth, now_ns)
                {
                    Ok(handle) => {
                        let pub_rev = self.state_store.load().published_revision;
                        ActionOutcome::Applied {
                            generation: pub_rev,
                            data: json!({ "released_lease_id": handle.lease_id }),
                        }
                    }
                    Err(e) => ActionOutcome::Rejected(map_lease_error(e)),
                }
            }
            ActionPayload::Core(CoreCommand::ManagePluginReserved { .. }) => {
                ActionOutcome::Rejected(ActionError::non_retryable(
                    ActionErrorCode::UnsupportedInVersion,
                    "ManagePlugins is reserved in v1.1/v1.2",
                ))
            }
            // Hardware/HAL-backed commands require facade/controller wiring (never silently return Applied!).
            ActionPayload::Core(
                CoreCommand::SetActiveProfile { .. }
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
                | CoreCommand::UnregisterPowerRequest { .. },
            ) => ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::CapabilityUnavailable,
                format!(
                    "action '{}' requires hardware controller binding in facade",
                    env.request.id.as_str()
                ),
            )),
        };

        // Cache terminal Applied outcomes only (never cache transient/quota rejections).
        if let Some(idem_key) = env.request.idempotency_key {
            if matches!(outcome, ActionOutcome::Applied { .. }) {
                let mut cache = self.idempotency.lock().unwrap_or_else(|e| e.into_inner());
                cache.insert(principal_key, idem_key, canonical, outcome.clone());
            }
        }

        if let ActionOutcome::Applied { generation, .. } = &outcome {
            self.event_bus.notify_stream(*generation);
        }

        outcome
    }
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
