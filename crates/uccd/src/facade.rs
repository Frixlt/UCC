// SPDX-License-Identifier: GPL-3.0-or-later
//! Thin M16 daemon facade (`UccdFacade`) delegating to `ucc-daemon-core` (`M16.5`).
//!
//! Strictly adheres to `xtask phase3-check` (`UCCD_FACADE_COMPLEXITY`):
//! - `<= 12` fields (11 fields total)
//! - `0` business `Mutex` / `RwLock` fields (all synchronization lives inside `ucc-daemon-core`)

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use ucc_contracts::{
    ActionEnvelope, ActionOrigin, ActionOutcome, ActionRequest, AuthContext, CallerPrincipal,
    CapabilityAvailability, CapabilityConstraints, CapabilityDescriptor, CapabilityDomain,
    CapabilityId, CapabilitySnapshot, ExecuteActionResponseDto, LeaseResource, PrivilegeLevel,
    SessionIdentity, SystemEvent, TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::{AwakeInstant, BootTimestamp, CalendarTimestamp, DeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ArbiterLimits, CapabilityRegistry, EventBus, HardwareArbiter, LeaseManager,
    LeaseQuotas, LifecycleCoordinator, P0SafetyHardwarePort, ProfileTxEngine, StateSnapshot,
    StateStore, TxJournal,
};
use ucc_hardware::traits::Clock as HardwareClock;
use ucc_hardware::PlatformCapabilities;

/// Adapts `ucc_hardware::Clock` (including `MockClock`) to `ucc_core::clock::DeterministicClock`
/// without introducing any wall-clock `Instant::now()` calls (`CLOCK_HYGIENE`).
struct HardwareClockBridge(Arc<dyn HardwareClock>);

impl DeterministicClock for HardwareClockBridge {
    fn awake_now(&self) -> AwakeInstant {
        AwakeInstant::from_nanos(self.0.awake_now())
    }

    fn boot_now(&self) -> BootTimestamp {
        BootTimestamp::new(self.0.boot_id(), self.0.boot_time_ns())
    }

    fn calendar_now(&self) -> CalendarTimestamp {
        let now = self.0.system_time();
        match now.duration_since(UNIX_EPOCH) {
            Ok(dur) => {
                let ns = i64::try_from(dur.as_nanos()).unwrap_or(i64::MAX);
                CalendarTimestamp::from_nanos(ns)
            }
            Err(err) => {
                let ns = i64::try_from(err.duration().as_nanos()).unwrap_or(i64::MAX);
                CalendarTimestamp::from_nanos(ns.saturating_neg())
            }
        }
    }
}

/// No-op P0 safety port used when `LiveUccdBackend::shutdown()` already executes the live EC
/// handoff and notifies `LifecycleCoordinator` to transition `StateStore` to `Stopped`.
struct NoopP0SafetyPort;

impl P0SafetyHardwarePort for NoopP0SafetyPort {
    fn set_pwup(&self, _enable: bool, _level: u8) -> Result<(), String> {
        Ok(())
    }

    fn set_mode_enable(&self, _enable: bool) -> Result<(), String> {
        Ok(())
    }

    fn set_fans_auto(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Builds an initial `CapabilitySnapshot` from detected `PlatformCapabilities`.
#[must_use]
pub fn capability_snapshot_from_platform(caps: &PlatformCapabilities) -> CapabilitySnapshot {
    let mut entries = BTreeMap::new();
    let mut insert = |id: &str, domain: CapabilityDomain, supported: bool| {
        entries.insert(
            id.to_string(),
            CapabilityDescriptor {
                id: CapabilityId::new(id),
                version: CONTRACT_VERSION,
                domain,
                supported,
                availability: if supported {
                    CapabilityAvailability::Available
                } else {
                    CapabilityAvailability::Unavailable
                },
                constraints: CapabilityConstraints::Bool,
                read_only: false,
            },
        );
    };
    insert(
        "core.cooling.fans",
        CapabilityDomain::Cooling,
        caps.device.fan_control,
    );
    insert(
        "core.power.tdp",
        CapabilityDomain::Power,
        caps.device.tdp_control,
    );
    insert(
        "core.power.charging",
        CapabilityDomain::Power,
        caps.device.charging_thresholds,
    );
    insert(
        "core.display.webcam",
        CapabilityDomain::Display,
        caps.device.webcam_switch,
    );
    insert(
        "core.gpu.ctgp",
        CapabilityDomain::Gpu,
        caps.device.ctgp_supported,
    );
    insert(
        "core.cooling.water_cooler",
        CapabilityDomain::Cooling,
        caps.device.water_cooler_supported,
    );
    CapabilitySnapshot {
        contract_version: CONTRACT_VERSION,
        generation: 1,
        entries,
    }
}

/// Thin lock-free facade (`<= 12` fields, `0` business mutexes) delegating M16 commands,
/// leases, diagnostics, capabilities, and lifecycle/transactions to `ucc-daemon-core`.
pub struct UccdFacade {
    state_store: Arc<StateStore>,
    lease_manager: Arc<LeaseManager>,
    arbiter: Arc<HardwareArbiter>,
    capabilities: Arc<CapabilityRegistry>,
    event_bus: Arc<EventBus>,
    executor: Arc<ActionExecutor>,
    lifecycle: Arc<LifecycleCoordinator>,
    tx_engine: Arc<ProfileTxEngine>,
    clock: Arc<dyn DeterministicClock>,
    next_correlation_id: AtomicU64,
    session_epoch: AtomicU64,
}

impl UccdFacade {
    /// Builds a new `UccdFacade` backed by `ucc-daemon-core` components.
    #[must_use]
    pub fn from_hardware_clock(
        hw_clock: Arc<dyn HardwareClock>,
        journal_path: PathBuf,
        initial_capabilities: CapabilitySnapshot,
        read_only_preview: bool,
    ) -> Self {
        let clock: Arc<dyn DeterministicClock> = Arc::new(HardwareClockBridge(hw_clock));
        let state_store = Arc::new(StateStore::new(StateSnapshot::default()));
        let lease_manager = Arc::new(LeaseManager::new(LeaseQuotas::default()));
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let capabilities = Arc::new(CapabilityRegistry::new(initial_capabilities));
        let event_bus = Arc::new(EventBus::new());
        let executor = Arc::new(ActionExecutor::new(
            Arc::clone(&state_store),
            Arc::clone(&lease_manager),
            Arc::clone(&arbiter),
            Arc::clone(&capabilities),
            Arc::clone(&event_bus),
            Arc::clone(&clock),
            read_only_preview,
        ));
        let lifecycle = Arc::new(LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&state_store),
            ucc_daemon_core::lifecycle::MAX_P0_TIMEOUT,
        ));
        let journal = Arc::new(TxJournal::new(journal_path));
        let tx_engine = Arc::new(ProfileTxEngine::new(Arc::clone(&state_store), journal));
        Self {
            state_store,
            lease_manager,
            arbiter,
            capabilities,
            event_bus,
            executor,
            lifecycle,
            tx_engine,
            clock,
            next_correlation_id: AtomicU64::new(1),
            session_epoch: AtomicU64::new(1),
        }
    }

    /// Lock-free `GetCapabilitiesJSON() -> s`.
    #[must_use]
    pub fn get_capabilities_json(&self) -> String {
        let dto = self.executor.get_capabilities_dto();
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Lock-free `GetActiveLeasesJSON() -> s`, redacting cross-principal fields (`M16 §4.3`).
    #[must_use]
    pub fn get_active_leases_json(&self, viewer: &str, viewer_uid: Option<u32>) -> String {
        let mut dto = self.executor.get_active_leases_dto();
        if !dto.leases.is_empty() && viewer_uid != Some(0) {
            let viewer_principal = build_caller_principal(viewer, viewer_uid);
            for h in &mut dto.leases {
                if h.principal != viewer_principal.quota_key {
                    *h = h.redacted_for(&viewer_principal);
                }
            }
        }
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Lock-free `GetDiagnosticsJSON() -> s` (0 EC/dGPU I/O, 0 D3cold wakeups).
    #[must_use]
    pub fn get_diagnostics_json(&self) -> String {
        let dto = self.executor.get_diagnostics_dto();
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Unified `ExecuteActionJSON(s) -> s` delegating to `ucc_daemon_core::ActionExecutor`.
    #[must_use]
    pub fn execute_action_json(
        &self,
        request_json: &str,
        caller: &str,
        uid: Option<u32>,
        granted: PrivilegeLevel,
        is_named_pipe: bool,
    ) -> String {
        let correlation_id = self.next_correlation_id.fetch_add(1, Ordering::Relaxed);
        self.executor
            .set_read_only_preview(ucc_config::is_read_only_preview());
        let request = match ActionRequest::parse_pre_auth(request_json) {
            Ok(req) => req,
            Err(err) => {
                let dto = ExecuteActionResponseDto {
                    contract_version: CONTRACT_VERSION,
                    correlation_id,
                    outcome: ActionOutcome::Rejected(err),
                };
                return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
            }
        };

        let required = match &request.payload {
            ucc_contracts::ActionPayload::Core(
                ucc_contracts::CoreCommand::SetModeButtonAction { .. }
                | ucc_contracts::CoreCommand::EnableWaterCooler { enabled: false },
            ) => PrivilegeLevel::ManageHardware,
            other => other.required_privilege(),
        };
        if granted < required {
            let dto = ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id,
                outcome: ActionOutcome::Rejected(ucc_contracts::ActionError::non_retryable(
                    ucc_contracts::ActionErrorCode::AuthDenied,
                    format!("action requires {required:?} privilege (granted {granted:?})"),
                )),
            };
            return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
        }

        let principal = build_caller_principal(caller, uid);
        let origin = if is_named_pipe {
            ActionOrigin::NamedPipe {
                principal: caller.to_string(),
                sid: principal.quota_key.clone(),
            }
        } else {
            ActionOrigin::Dbus {
                sender: caller.to_string(),
                uid: uid.unwrap_or(u32::MAX),
            }
        };
        let needs_session_bound_gen = matches!(
            &request.payload,
            ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::AcquireLease {
                scope: ucc_contracts::LeaseScope::SessionBound,
                ..
            })
        ) || (matches!(
            &request.payload,
            ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::SetTempProfile { .. })
        ) && request
            .lease
            .as_ref()
            .is_some_and(|l| l.scope == ucc_contracts::LeaseScope::SessionBound));
        let gen = if needs_session_bound_gen {
            self.executor
                .get_active_leases_dto()
                .leases
                .into_iter()
                .find_map(|h| {
                    if h.scope != ucc_contracts::LeaseScope::SessionBound {
                        return None;
                    }
                    h.session.as_ref().and_then(|s| {
                        if s.connection_id == caller && s.principal == principal.quota_key {
                            Some(s.generation)
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or_else(|| self.session_epoch.load(Ordering::Acquire))
        } else {
            self.session_epoch.load(Ordering::Acquire)
        };
        let env = ActionEnvelope {
            correlation_id,
            origin,
            auth: AuthContext {
                principal: principal.clone(),
                granted,
                trust_zone: TrustZone::Zone3UserSession,
            },
            session: Some(SessionIdentity::new(caller, gen, principal.quota_key)),
            request,
        };
        let dto = self.executor.execute(env);
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Automatically revokes all `SessionBound` leases owned by a disconnected D-Bus unique name
    /// (`NameOwnerChanged`) or Windows Named Pipe EOF session using a monotonic generation
    /// watermark so reconnecting clients with a reused connection ID are never locked out.
    #[must_use]
    pub fn revoke_session_leases(&self, session_key: &str) -> usize {
        if session_key.is_empty() {
            return 0;
        }
        let rev_gen = self.session_epoch.fetch_add(1, Ordering::AcqRel);
        let session = SessionIdentity::new(session_key, rev_gen, session_key);
        let revoked = self.lease_manager.revoke_session(&session);
        let revoked_count = revoked.len();
        let had_temp_profile = revoked
            .iter()
            .any(|h| h.resource == LeaseResource::TempProfile);
        if !had_temp_profile {
            return revoked_count;
        }
        let now_ns = self.clock.awake_now().as_nanos();
        let commit_res = self.state_store.try_commit_transition_result(None, |st| {
            let next_profile = self
                .lease_manager
                .effective_lease(&LeaseResource::TempProfile, now_ns)
                .and_then(|h| {
                    h.payload
                        .get("profile_id")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_default();
            st.desired.active_profile_id = next_profile.clone();
            st.desired.revisions.profile_gen = st.desired.revisions.profile_gen.saturating_add(1);
            Ok::<_, ()>(next_profile)
        });
        if let Ok((rev, _, profile_id)) = commit_res {
            self.event_bus.emit_state(SystemEvent::ProfileApplied {
                profile_id,
                keyboard_profile_id: String::new(),
                fan_profile_id: String::new(),
                generation: rev,
            });
        }
        revoked_count
    }

    /// Marks the core lifecycle as running after startup hardware activation or resume.
    pub fn mark_running(&self, degraded: bool) {
        if let Err(err) = self.lifecycle.mark_running(degraded) {
            tracing::debug!("UccdFacade::mark_running transition skipped: {err}");
        }
    }

    /// Transitions the core lifecycle to `Suspended` during system sleep (`PrepareForSleep(true)`).
    pub fn mark_suspended(&self) {
        if let Err(err) = self.lifecycle.suspend(Arc::new(NoopP0SafetyPort)) {
            tracing::debug!("UccdFacade::mark_suspended transition skipped: {err}");
        }
    }

    /// Transitions the core lifecycle to `Resuming` on wake (`PrepareForSleep(false)`).
    pub fn mark_resuming(&self) {
        if let Err(err) = self.lifecycle.begin_resume() {
            tracing::debug!("UccdFacade::mark_resuming transition skipped: {err}");
        }
    }

    /// Transitions the core lifecycle to `ShuttingDown` / `Stopped` so late M16 mutations reject.
    pub fn mark_shutdown(&self) {
        let _ = self.lifecycle.shutdown(Arc::new(NoopP0SafetyPort));
    }

    /// Returns a reference to the underlying `StateStore`.
    #[must_use]
    pub fn state_store(&self) -> &Arc<StateStore> {
        &self.state_store
    }

    /// Returns a reference to the underlying `LeaseManager`.
    #[must_use]
    pub fn lease_manager(&self) -> &Arc<LeaseManager> {
        &self.lease_manager
    }

    /// Returns a reference to the underlying `HardwareArbiter`.
    #[must_use]
    pub fn arbiter(&self) -> &Arc<HardwareArbiter> {
        &self.arbiter
    }

    /// Returns a reference to the underlying `CapabilityRegistry`.
    #[must_use]
    pub fn capabilities(&self) -> &Arc<CapabilityRegistry> {
        &self.capabilities
    }

    /// Returns a reference to the underlying `EventBus`.
    #[must_use]
    pub fn event_bus(&self) -> &Arc<EventBus> {
        &self.event_bus
    }

    /// Returns a reference to the underlying `ProfileTxEngine`.
    #[must_use]
    pub fn tx_engine(&self) -> &Arc<ProfileTxEngine> {
        &self.tx_engine
    }

    /// Returns a reference to the underlying `DeterministicClock`.
    #[must_use]
    pub fn clock(&self) -> &Arc<dyn DeterministicClock> {
        &self.clock
    }
}

/// Extracts the stable principal quota key from a transport caller string.
///
/// Windows Named Pipe principals carry per-connection suffixes
/// (`{role}:sid:{sid}:pid:{pid}:conn:{id}` or `{role}:pid:{pid}:conn:{id}`) so
/// `SessionBound` EOF revocation remains scoped to a single connection. Stripping
/// the ephemeral `:pid:`/`:conn:` suffix for `quota_key` ensures per-principal
/// lease quotas and `ExplicitOrProfileBound` lease ownership persist across
/// reconnects from the same user SID.
fn stable_quota_key(caller: &str) -> &str {
    let base = caller
        .split_once(":pid:")
        .map_or(caller, |(prefix, _)| prefix);
    base.split_once(":conn:").map_or(base, |(prefix, _)| prefix)
}

fn build_caller_principal(caller: &str, uid: Option<u32>) -> CallerPrincipal {
    match uid {
        Some(u) => CallerPrincipal::unix_uid(u, Some(caller.to_string())),
        None => CallerPrincipal {
            quota_key: stable_quota_key(caller).to_string(),
            uid: None,
            pid: None,
            transport_id: Some(caller.to_string()),
        },
    }
}
