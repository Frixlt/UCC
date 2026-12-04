// SPDX-License-Identifier: GPL-3.0-or-later
//! 4-class `EventBus` (`broadcast(256)` + `mpsc(64)` + `watch`) and 7-step `ActionExecutor`
//! (`M16 §2.1`, §2.2, `C06`, `ADR-12`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::sync::{broadcast, mpsc, watch};
use ucc_contracts::{
    validate_pump_voltage_code, ActionEnvelope, ActionError, ActionErrorCode, ActionOutcome,
    ActionPayload, CoreCommand, ExecuteActionResponseDto, GetActiveLeasesResponseDto,
    GetCapabilitiesResponseDto, GetDiagnosticsResponseDto, LeaseRequest, LeaseResource, LeaseScope,
    LifecycleState, PrivilegeLevel, SystemEvent, CONTRACT_VERSION,
};
use ucc_core::clock::DeterministicClock;

use crate::arbiter::HardwareArbiter;
use crate::controllers::CapabilityRegistry;
use crate::lease::{LeaseError, LeaseManager};
use crate::state::{StateStore, ThermalSafetyState};

/// Per-principal idempotency cache limit (`M16 §2.1`).
pub const MAX_IDEMPOTENCY_PER_PRINCIPAL: usize = 64;
/// Global idempotency cache limit (`M16 §2.1`).
pub const MAX_IDEMPOTENCY_GLOBAL: usize = 512;

/// Latest safety latch published over `watch` (never dropped by `broadcast` lag; `M16 §2.2`).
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
            arbiter_epoch: 1,
        }
    }
}

/// 4-class typed `EventBus` (`State`, `Edge`, `Stream`, `Safety`; `M16 §2.2`).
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
    /// Creates a new `EventBus` with `broadcast(256)` for State, `mpsc(64)` for Edge, and `watch`
    /// for Stream & Safety.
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

    /// Emits a `State` event on `broadcast(256)`.
    pub fn emit_state(&self, event: SystemEvent) {
        let _ = self.state_tx.send(event);
    }

    /// Subscribes to `State` events (`Lagged` triggers full `StateStore` re-sync).
    #[must_use]
    pub fn subscribe_state(&self) -> broadcast::Receiver<SystemEvent> {
        self.state_tx.subscribe()
    }

    /// Emits an `Edge` input event on the isolated bounded `mpsc(64)` channel.
    pub fn try_emit_edge(&self, event: SystemEvent) -> Result<(), String> {
        self.edge_tx
            .try_send(event)
            .map_err(|e| format!("edge channel overflow/closed: {e}"))
    }

    /// Takes the single consumer handle for the `Edge` `mpsc(64)` channel.
    pub fn take_edge_receiver(&self) -> Option<mpsc::Receiver<SystemEvent>> {
        self.edge_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Publishes a `Stream` revision bump (e.g. telemetry snapshot published).
    pub fn notify_stream(&self, published_revision: u64) {
        let _ = self.stream_tx.send(published_revision);
    }

    /// Subscribes to `Stream` telemetry updates.
    #[must_use]
    pub fn subscribe_stream(&self) -> watch::Receiver<u64> {
        self.stream_tx.subscribe()
    }

    /// Updates the `Safety` watch channel.
    pub fn publish_safety(&self, latch: SafetyLatchSnapshot) {
        let _ = self.safety_tx.send(latch);
    }

    /// Subscribes to `Safety` latch updates.
    #[must_use]
    pub fn subscribe_safety(&self) -> watch::Receiver<SafetyLatchSnapshot> {
        self.safety_tx.subscribe()
    }
}

#[derive(Debug, Clone)]
struct CachedIdempotency {
    digest: u64,
    outcome: ActionOutcome,
}

#[derive(Debug, Default)]
struct IdempotencyCache {
    order: VecDeque<(String, String)>,
    entries: BTreeMap<(String, String), CachedIdempotency>,
    per_principal: BTreeMap<String, usize>,
}

impl IdempotencyCache {
    fn get(&self, principal: &str, key: &str) -> Option<&CachedIdempotency> {
        self.entries.get(&(principal.to_string(), key.to_string()))
    }

    fn insert(&mut self, principal: String, key: String, digest: u64, outcome: ActionOutcome) {
        let k = (principal.clone(), key);
        if self.entries.contains_key(&k) {
            return;
        }
        if self.entries.len() >= MAX_IDEMPOTENCY_GLOBAL {
            if let Some(oldest) = self.order.pop_front() {
                if self.entries.remove(&oldest).is_some() {
                    if let Some(cnt) = self.per_principal.get_mut(&oldest.0) {
                        *cnt = cnt.saturating_sub(1);
                    }
                }
            }
        }
        let pcount = self.per_principal.entry(principal).or_insert(0);
        if *pcount >= MAX_IDEMPOTENCY_PER_PRINCIPAL {
            return;
        }
        *pcount += 1;
        self.order.push_back(k.clone());
        self.entries
            .insert(k, CachedIdempotency { digest, outcome });
    }
}

fn fnv1a_request_digest(payload: &ActionPayload, lease: &Option<ucc_contracts::LeaseSpec>) -> u64 {
    let mut bytes = serde_json::to_vec(payload).unwrap_or_default();
    bytes.push(0xFF);
    bytes.extend_from_slice(&serde_json::to_vec(lease).unwrap_or_default());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Unified typed `ActionExecutor` implementing the 7-step M16 ingress pipeline (`M16 §2.1`, `C06`).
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
    /// Constructs a new `ActionExecutor`.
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

    /// Toggles `ReadOnlyPreview` mode (for tests/runtime).
    pub fn set_read_only_preview(&self, enabled: bool) {
        self.read_only_preview.store(enabled, Ordering::Release);
    }

    /// Lock-free `GetCapabilitiesJSON` DTO projection.
    #[must_use]
    pub fn get_capabilities_dto(&self) -> GetCapabilitiesResponseDto {
        GetCapabilitiesResponseDto::from_snapshot((*self.capabilities.snapshot()).clone())
    }

    /// Lock-free `GetActiveLeasesJSON` DTO projection.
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

    /// Lock-free `GetDiagnosticsJSON` DTO projection (0 EC/dGPU I/O, 0 D3cold wakeups).
    #[must_use]
    pub fn get_diagnostics_dto(&self) -> GetDiagnosticsResponseDto {
        let snap = self.state_store.snapshot();
        let domain_health = snap
            .observed
            .domain_health
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().to_string()))
            .collect();
        GetDiagnosticsResponseDto {
            contract_version: CONTRACT_VERSION,
            lifecycle: snap.observed.lifecycle,
            ownership: snap.observed.ownership,
            thermal_safety: snap.observed.thermal_safety.as_str().to_string(),
            transition_status: snap.transition_status.as_str().to_string(),
            arbiter_epoch: self.arbiter.current_epoch(),
            published_revision: snap.published_revision,
            domain_health,
            active_lease_count: self.lease_manager.len(),
            freshness: snap.observed.freshness.to_dto(),
            mode_reapply_pending: snap.applied.mode_reapply_pending,
            durability_unknown: snap.applied.durability_unknown,
        }
    }

    /// Executes an authenticated `ActionEnvelope` through the 7-step M16 security pipeline.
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
        // Step 1: Pre-auth structural validation (schema, action_id, idempotency_key, ManagePlugins).
        if let Err(err) = env.request.validate_pre_auth() {
            return ActionOutcome::Rejected(err);
        }

        // Step 3 (defense-in-depth): verify granted privilege >= required_privilege().
        let required = env.request.payload.required_privilege();
        if required == PrivilegeLevel::ManagePlugins {
            return ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::UnsupportedInVersion,
                "ManagePlugins is unsupported in v1.1/v1.2",
            ));
        }
        if env.auth.granted < required {
            return ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::AuthDenied,
                format!(
                    "caller privilege {:?} is below required {:?}",
                    env.auth.granted, required
                ),
            ));
        }

        // Step 4a: Idempotency check.
        let digest = fnv1a_request_digest(&env.request.payload, &env.request.lease);
        if let Some(ref key) = env.request.idempotency_key {
            let cache = self.idempotency.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.get(&env.auth.principal.quota_key, key) {
                if cached.digest != digest {
                    return ActionOutcome::Rejected(ActionError::non_retryable(
                        ActionErrorCode::IdempotencyConflict,
                        "idempotency_key reused with different payload digest",
                    ));
                }
                return cached.outcome.clone();
            }
        }

        // Step 4b: Post-auth CAS expected_revision check.
        if let Some(expected_rev) = env.request.expected_revision {
            let actual_rev = self.state_store.snapshot().published_revision;
            if actual_rev != expected_rev {
                return ActionOutcome::Rejected(ActionError::retryable(
                    ActionErrorCode::StaleRevision,
                    format!("expected published_revision {expected_rev}, actual {actual_rev}"),
                ));
            }
        }

        // Step 5: Independent safety validation (ReadOnlyPreview + V12 ban).
        if self.read_only_preview.load(Ordering::Acquire)
            && !env.request.payload.is_read_only_preview_exempt()
        {
            return ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::ReadOnlyPreview,
                "mutations are blocked in ReadOnlyPreview mode",
            ));
        }
        if let ActionPayload::Core(CoreCommand::SetWaterCoolerPumpVoltage { voltage_code }) =
            &env.request.payload
        {
            if let Err(msg) = validate_pump_voltage_code(*voltage_code) {
                return ActionOutcome::Rejected(ActionError::non_retryable(
                    ActionErrorCode::SafetyRejected,
                    msg,
                ));
            }
        }

        // Step 6 & 7: Dispatch command, update StateStore & EventBus.
        let now_ns = self.clock.awake_now().as_nanos();
        let outcome = match env.request.payload {
            ActionPayload::Core(CoreCommand::SetSensorDataCollectionStatus { enabled }) => {
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.desired.sensor_data_collection = enabled;
                });
                ActionOutcome::Applied {
                    generation: rev,
                    data: json!({ "sensor_data_collection": enabled }),
                }
            }
            ActionPayload::Core(CoreCommand::SetModeButtonAction { action }) => {
                if !ucc_contracts::VALID_MODE_BUTTON_ACTIONS.contains(&action.as_str()) {
                    ActionOutcome::Rejected(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!("invalid mode button action `{action}`"),
                    ))
                } else {
                    let (rev, _) = self.state_store.commit_transition(|st| {
                        st.desired.mode_button_action = action.clone();
                        st.applied.committed_at_ns = now_ns;
                    });
                    ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "mode_button_action": action }),
                    }
                }
            }
            ActionPayload::Core(CoreCommand::SetTempProfile { profile_id }) => {
                let scope = env
                    .request
                    .lease
                    .as_ref()
                    .map_or(LeaseScope::ExplicitOrProfileBound, |l| l.scope);
                let ttl_ms = env.request.lease.as_ref().and_then(|l| l.ttl_ms);
                let priority = LeaseManager::resolve_server_priority(env.auth.trust_zone, true);
                let lease_req = LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope,
                    priority,
                    principal: env.auth.principal.clone(),
                    session: env.session.clone(),
                    ttl_ms,
                    payload: json!({ "profile_id": profile_id }),
                };
                match self.lease_manager.acquire(lease_req, now_ns) {
                    Ok(handle) => {
                        let (rev, _) = self.state_store.commit_transition(|st| {
                            st.desired.active_profile_id = profile_id.clone();
                            st.desired.revisions.profile_gen =
                                st.desired.revisions.profile_gen.saturating_add(1);
                            st.applied.committed_gen = st.desired.revisions.profile_gen;
                            st.applied.committed_at_ns = now_ns;
                        });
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
                    Err(err) => ActionOutcome::Rejected(map_lease_error(err)),
                }
            }
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource,
                scope,
                ttl_ms,
                payload,
            }) => {
                let priority = LeaseManager::resolve_server_priority(env.auth.trust_zone, true);
                let lease_req = LeaseRequest {
                    resource,
                    scope,
                    priority,
                    principal: env.auth.principal.clone(),
                    session: env.session.clone(),
                    ttl_ms,
                    payload,
                };
                match self.lease_manager.acquire(lease_req, now_ns) {
                    Ok(handle) => ActionOutcome::Applied {
                        generation: handle.lease_id,
                        data: serde_json::to_value(handle).unwrap_or(json!({})),
                    },
                    Err(err) => ActionOutcome::Rejected(map_lease_error(err)),
                }
            }
            ActionPayload::Core(CoreCommand::ReleaseLease { lease_id }) => {
                match self
                    .lease_manager
                    .release(lease_id, Some(&env.auth.principal.quota_key))
                {
                    Ok(handle) => ActionOutcome::Applied {
                        generation: handle.lease_id,
                        data: json!({ "released_lease_id": handle.lease_id }),
                    },
                    Err(err) => ActionOutcome::Rejected(map_lease_error(err)),
                }
            }
            ActionPayload::Core(cmd) => {
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.applied.committed_at_ns = now_ns;
                });
                ActionOutcome::Applied {
                    generation: rev,
                    data: json!({ "command": ActionPayload::Core(cmd).action_id().as_str() }),
                }
            }
        };

        // Cache terminal non-retryable outcomes for idempotency.
        if let Some(key) = env.request.idempotency_key {
            let is_retryable = matches!(
                &outcome,
                ActionOutcome::Rejected(ActionError {
                    retryable: true,
                    ..
                })
            );
            if !is_retryable {
                let mut cache = self.idempotency.lock().unwrap_or_else(|e| e.into_inner());
                cache.insert(env.auth.principal.quota_key, key, digest, outcome.clone());
            }
        }

        outcome
    }
}

fn map_lease_error(err: LeaseError) -> ActionError {
    match err {
        LeaseError::GlobalQuotaExceeded { .. } | LeaseError::PrincipalQuotaExceeded { .. } => {
            ActionError::non_retryable(ActionErrorCode::LeaseLimitExceeded, err.to_string())
        }
        LeaseError::NotOwner { .. } => {
            ActionError::non_retryable(ActionErrorCode::AuthDenied, err.to_string())
        }
        other => ActionError::non_retryable(ActionErrorCode::ValidationError, other.to_string()),
    }
}
