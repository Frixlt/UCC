// SPDX-License-Identifier: GPL-3.0-or-later
//! Thin M16 daemon facade (`UccdFacade`) delegating to `ucc-daemon-core` (`M16.5`).
//!
//! Strictly adheres to `xtask phase3-check` (`UCCD_FACADE_COMPLEXITY`):
//! - `<= 12` fields (10 fields total)
//! - `0` business `Mutex` / `RwLock` fields (all synchronization lives inside `ucc-daemon-core`)

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionRequest,
    AuthContext, CallerPrincipal, CapabilitySnapshot, ExecuteActionResponseDto, PrivilegeLevel,
    SessionIdentity, TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::{AwakeInstant, BootTimestamp, CalendarTimestamp, DeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ArbiterLimits, CapabilityRegistry, EventBus, HardwareArbiter, LeaseManager,
    LeaseQuotas, LifecycleCoordinator, ProfileTxEngine, StateSnapshot, StateStore, TxJournal,
};
use ucc_hardware::traits::Clock as HardwareClock;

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
        CalendarTimestamp::from_nanos(0)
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
}

impl UccdFacade {
    /// Builds a new `UccdFacade` backed by `ucc-daemon-core` components.
    #[must_use]
    pub fn from_hardware_clock(
        hw_clock: Arc<dyn HardwareClock>,
        journal_path: PathBuf,
        read_only_preview: bool,
    ) -> Self {
        let clock: Arc<dyn DeterministicClock> = Arc::new(HardwareClockBridge(hw_clock));
        let state_store = Arc::new(StateStore::new(StateSnapshot::default()));
        let lease_manager = Arc::new(LeaseManager::new(LeaseQuotas::default()));
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let capabilities = Arc::new(CapabilityRegistry::new(CapabilitySnapshot::default()));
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
            Duration::from_secs(2),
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
        }
    }

    /// Lock-free `GetCapabilitiesJSON() -> s`.
    #[must_use]
    pub fn get_capabilities_json(&self) -> String {
        let dto = self.executor.get_capabilities_dto();
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Lock-free `GetActiveLeasesJSON() -> s`.
    #[must_use]
    pub fn get_active_leases_json(&self) -> String {
        let dto = self.executor.get_active_leases_dto();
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
        is_privileged: bool,
    ) -> String {
        let correlation_id = self.next_correlation_id.fetch_add(1, Ordering::Relaxed);
        let request: ActionRequest = match serde_json::from_str(request_json) {
            Ok(req) => req,
            Err(err) => {
                let dto = ExecuteActionResponseDto {
                    contract_version: CONTRACT_VERSION,
                    correlation_id,
                    outcome: ActionOutcome::Rejected(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!("invalid ActionRequest JSON: {err}"),
                    )),
                };
                return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
            }
        };

        let granted = if is_privileged {
            PrivilegeLevel::ManageHardware
        } else {
            PrivilegeLevel::Control
        };
        let principal = CallerPrincipal {
            quota_key: caller.to_string(),
            uid: None,
            pid: None,
            transport_id: Some(caller.to_string()),
        };
        let env = ActionEnvelope {
            correlation_id,
            origin: ActionOrigin::Dbus {
                sender: caller.to_string(),
                uid: 0,
            },
            auth: AuthContext {
                principal,
                granted,
                trust_zone: TrustZone::Zone3UserSession,
            },
            session: Some(SessionIdentity::new(caller, 1, caller)),
            request,
        };
        let dto = self.executor.execute(env);
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Automatically revokes all `SessionBound` leases owned by a disconnected D-Bus unique name
    /// (`NameOwnerChanged`) or Windows Named Pipe EOF session.
    #[must_use]
    pub fn revoke_session_leases(&self, session_key: &str) -> usize {
        if session_key.is_empty() {
            return 0;
        }
        let session = SessionIdentity::new(session_key, 1, session_key);
        self.lease_manager.revoke_session(&session).len()
    }

    /// Marks the core lifecycle as running after startup hardware activation.
    pub fn mark_running(&self, degraded: bool) {
        let _ = self.lifecycle.mark_running(degraded);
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
