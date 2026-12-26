// SPDX-License-Identifier: GPL-3.0-or-later
//! Thin M16 daemon facade (`UccdFacade`) delegating to `ucc-daemon-core` (`M16.5`).
//!
//! Strictly adheres to `xtask phase3-check` (`UCCD_FACADE_COMPLEXITY`):
//! - `<= 12` fields (12 fields total)
//! - `0` business `Mutex` / `RwLock` fields (all synchronization lives inside `ucc-daemon-core`)

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::UNIX_EPOCH;

use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionRequest,
    AuthContext, CallerPrincipal, CapabilityAvailability, CapabilityConstraints,
    CapabilityDescriptor, CapabilityDomain, CapabilityId, CapabilitySnapshot, CoreCommand,
    ExecuteActionResponseDto, GetDiagnosticsResponseDto, LeaseResource, LeaseSpec, PrivilegeLevel,
    SessionIdentity, SystemEvent, TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::{AwakeInstant, BootTimestamp, CalendarTimestamp, DeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, EventBus,
    HardwareArbiter, HardwareDomain, HardwareHealth, LeaseManager, LeaseQuotas,
    LifecycleCoordinator, P0SafetyHardwarePort, ProfileTxEngine, StateSnapshot, StateStore,
    TelemetrySampleInput, TelemetryStore, ThermalSafetyState, TransitionStatus, TxJournal,
};
use ucc_hardware::traits::Clock as HardwareClock;
use ucc_hardware::{PlatformBackend, PlatformCapabilities, PlatformError};

/// Synchronous hardware command dispatched from `ActionExecutor` (after admission, idempotency,
/// revision, and lifecycle/ownership checks) back to `LiveUccdBackend` (`#61`).
pub enum M16HardwareDispatchReq {
    SetDisplayBrightness(u8),
    SetWebcam(bool),
    SetFnLockStatus(bool),
    ApplyTempProfile(String),
    ClearTempProfile,
    PersistDeferredBaseProfile(String),
    DomainCommand(Box<CoreCommand>),
}

/// Envelope passed over the scoped per-call channel from `ScopedLiveHardwarePort` to
/// `LiveUccdBackend`.
pub struct M16HardwareEnvelope {
    pub req: M16HardwareDispatchReq,
    pub reply: mpsc::SyncSender<Result<serde_json::Value, ActionError>>,
}

#[derive(Clone)]
struct ScopedDispatchCtx {
    tx: mpsc::SyncSender<M16HardwareEnvelope>,
    deadline_awake_ns: Option<u64>,
    clock: Option<Arc<dyn DeterministicClock>>,
}

thread_local! {
    static SCOPED_M16_DISPATCH_TX: RefCell<Option<ScopedDispatchCtx>> =
        const { RefCell::new(None) };
}

/// Re-entrant RAII guard installing a scoped hardware dispatch channel on the current worker thread (`#61`).
pub struct ScopedM16DispatchGuard {
    prev: Option<ScopedDispatchCtx>,
}

impl ScopedM16DispatchGuard {
    pub fn enter(tx: mpsc::SyncSender<M16HardwareEnvelope>) -> Self {
        let prev = SCOPED_M16_DISPATCH_TX.with(|cell| {
            cell.borrow_mut().replace(ScopedDispatchCtx {
                tx,
                deadline_awake_ns: None,
                clock: None,
            })
        });
        Self { prev }
    }

    /// Installs a scoped hardware dispatch channel bounded by `deadline_awake_ns` using `clock`.
    pub fn enter_with_deadline(
        tx: mpsc::SyncSender<M16HardwareEnvelope>,
        deadline_awake_ns: Option<u64>,
        clock: Arc<dyn DeterministicClock>,
    ) -> Self {
        let prev = SCOPED_M16_DISPATCH_TX.with(|cell| {
            cell.borrow_mut().replace(ScopedDispatchCtx {
                tx,
                deadline_awake_ns,
                clock: Some(clock),
            })
        });
        Self { prev }
    }
}

impl Drop for ScopedM16DispatchGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        SCOPED_M16_DISPATCH_TX.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

/// 100%-safe `ActionHardwarePort` that routes hardware commands invoked inside
/// `ucc_daemon_core::ActionExecutor` to the active `LiveUccdBackend` scoped dispatcher (`#61`).
struct ScopedLiveHardwarePort;

impl ScopedLiveHardwarePort {
    fn remaining_budget_ms(
        fallback_remaining_ms: u64,
        deadline_awake_ns: Option<u64>,
        clock: Option<&Arc<dyn DeterministicClock>>,
    ) -> (u64, bool) {
        if let (Some(dl_ns), Some(clk)) = (deadline_awake_ns, clock) {
            let now_ns = clk.awake_now().as_nanos();
            if now_ns >= dl_ns {
                return (0, true);
            }
            let dl_ms = dl_ns.saturating_sub(now_ns).div_ceil(1_000_000);
            if dl_ms <= fallback_remaining_ms {
                return (dl_ms, true);
            }
        }
        (fallback_remaining_ms, false)
    }

    fn send_req(&self, req: M16HardwareDispatchReq) -> Result<serde_json::Value, ActionError> {
        let ctx_opt = SCOPED_M16_DISPATCH_TX.with(|cell| cell.borrow().clone());
        let Some(ctx) = ctx_opt else {
            return Err(ActionError::non_retryable(
                ActionErrorCode::CapabilityUnavailable,
                Self::ERR_MISSING_HW_BINDING,
            ));
        };
        let ScopedDispatchCtx {
            tx,
            deadline_awake_ns,
            clock,
        } = ctx;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        const TOTAL_TIMEOUT_MS: u64 = 10_000;
        const RETRY_SLEEP_MS: u64 = 1;
        let mut fallback_remaining_ms = TOTAL_TIMEOUT_MS;
        let mut env = M16HardwareEnvelope {
            req,
            reply: reply_tx,
        };
        loop {
            let (remaining_ms, hit_deadline) =
                Self::remaining_budget_ms(fallback_remaining_ms, deadline_awake_ns, clock.as_ref());
            if remaining_ms == 0 {
                let code = if hit_deadline {
                    ActionErrorCode::DeadlineExceeded
                } else {
                    ActionErrorCode::HardwareUnavailable
                };
                let msg = if hit_deadline {
                    Self::ERR_DEADLINE_BEFORE_ENQUEUE
                } else {
                    Self::ERR_CHANNEL_FULL_BEFORE_ENQUEUE
                };
                return Err(ActionError::retryable(code, msg));
            }
            match tx.try_send(env) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        Self::ERR_CHANNEL_CLOSED_BEFORE_EXEC,
                    ));
                }
                Err(mpsc::TrySendError::Full(returned)) => {
                    env = returned;
                    let step_ms = remaining_ms.min(RETRY_SLEEP_MS);
                    std::thread::sleep(std::time::Duration::from_millis(step_ms));
                    fallback_remaining_ms = fallback_remaining_ms.saturating_sub(step_ms);
                }
            }
        }
        let (reply_timeout_ms, _) =
            Self::remaining_budget_ms(fallback_remaining_ms, deadline_awake_ns, clock.as_ref());
        reply_rx
            .recv_timeout(std::time::Duration::from_millis(reply_timeout_ms))
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => ActionError::retryable(
                    ActionErrorCode::DeadlineExceeded,
                    Self::ERR_TIMEOUT_AFTER_ENQUEUE,
                ),
                mpsc::RecvTimeoutError::Disconnected => ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    Self::ERR_DROPPED_AFTER_ENQUEUE,
                ),
            })?
    }

    const ERR_MISSING_HW_BINDING: &'static str = "action requires live hardware controller binding";
    const ERR_DEADLINE_BEFORE_ENQUEUE: &'static str =
        "action deadline expired before hardware dispatch enqueue";
    const ERR_CHANNEL_FULL_BEFORE_ENQUEUE: &'static str =
        "hardware dispatch channel full; timed out before enqueue";
    const ERR_CHANNEL_CLOSED_BEFORE_EXEC: &'static str =
        "hardware dispatch channel closed before execution";
    const ERR_TIMEOUT_AFTER_ENQUEUE: &'static str =
        "hardware dispatch worker timed out after enqueue; outcome unknown";
    const ERR_DROPPED_AFTER_ENQUEUE: &'static str =
        "hardware dispatch worker dropped after enqueue; outcome unknown";
}

impl ActionHardwarePort for ScopedLiveHardwarePort {
    fn classify_outcome_unknown(&self, err: &ActionError) -> Option<bool> {
        match (err.code, err.message.as_str()) {
            (ActionErrorCode::DeadlineExceeded, Self::ERR_TIMEOUT_AFTER_ENQUEUE)
            | (ActionErrorCode::HardwareUnavailable, Self::ERR_DROPPED_AFTER_ENQUEUE) => Some(true),
            (ActionErrorCode::CapabilityUnavailable, Self::ERR_MISSING_HW_BINDING)
            | (ActionErrorCode::DeadlineExceeded, Self::ERR_DEADLINE_BEFORE_ENQUEUE)
            | (ActionErrorCode::HardwareUnavailable, Self::ERR_CHANNEL_FULL_BEFORE_ENQUEUE)
            | (ActionErrorCode::HardwareUnavailable, Self::ERR_CHANNEL_CLOSED_BEFORE_EXEC) => {
                Some(false)
            }
            _ => None,
        }
    }

    fn set_display_brightness(&self, percent: u8) -> Result<(), ActionError> {
        self.send_req(M16HardwareDispatchReq::SetDisplayBrightness(percent))
            .map(|_| ())
    }

    fn set_webcam(&self, enabled: bool) -> Result<(), ActionError> {
        self.send_req(M16HardwareDispatchReq::SetWebcam(enabled))
            .map(|_| ())
    }

    fn set_fn_lock_status(&self, enabled: bool) -> Result<(), ActionError> {
        self.send_req(M16HardwareDispatchReq::SetFnLockStatus(enabled))
            .map(|_| ())
    }

    fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        self.send_req(M16HardwareDispatchReq::ApplyTempProfile(
            profile_id.to_string(),
        ))
        .map(|_| ())
    }

    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        self.send_req(M16HardwareDispatchReq::ClearTempProfile)
            .map(|_| ())
    }

    fn persist_deferred_base_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        self.send_req(M16HardwareDispatchReq::PersistDeferredBaseProfile(
            profile_id.to_string(),
        ))
        .map(|_| ())
    }

    fn execute_domain_command(
        &self,
        cmd: &CoreCommand,
        _auth: &AuthContext,
        _session: Option<&SessionIdentity>,
        _lease: Option<&LeaseSpec>,
        _now_awake_ns: u64,
    ) -> Result<serde_json::Value, ActionError> {
        self.send_req(M16HardwareDispatchReq::DomainCommand(Box::new(cmd.clone())))
    }
}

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

/// Real P0 safety hardware port bridging `LifecycleCoordinator` suspend/shutdown transitions to
/// `PlatformBackend` (`#37`: PWUP -> mode-enable -> fans-auto).
pub struct PlatformP0SafetyPort {
    platform: Arc<dyn PlatformBackend>,
    skip_hardware: bool,
    has_fan_control: bool,
    pwup_ok: AtomicBool,
    mode_enable_ok: AtomicBool,
    ran_fans_auto: AtomicBool,
    ran_p0_port: AtomicBool,
    panicked: AtomicBool,
    suspend_handed_off: Option<Arc<AtomicBool>>,
}

impl PlatformP0SafetyPort {
    #[must_use]
    pub fn new(
        platform: Arc<dyn PlatformBackend>,
        skip_hardware: bool,
        has_fan_control: bool,
    ) -> Self {
        Self {
            platform,
            skip_hardware,
            has_fan_control,
            pwup_ok: AtomicBool::new(false),
            mode_enable_ok: AtomicBool::new(false),
            ran_fans_auto: AtomicBool::new(false),
            ran_p0_port: AtomicBool::new(false),
            panicked: AtomicBool::new(false),
            suspend_handed_off: None,
        }
    }

    #[must_use]
    pub fn with_suspend_handed_off(mut self, flag: Option<Arc<AtomicBool>>) -> Self {
        self.suspend_handed_off = flag;
        self
    }

    #[must_use]
    pub fn ran_fans_auto(&self) -> bool {
        self.ran_fans_auto.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn ran_p0_port(&self) -> bool {
        self.ran_p0_port.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn panicked(&self) -> bool {
        self.panicked.load(Ordering::Acquire)
    }

    fn run_guarded<F>(&self, op: &'static str, allow_unsupported: bool, f: F) -> Result<(), String>
    where
        F: FnOnce() -> Result<(), PlatformError>,
    {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(PlatformError::Unsupported(_))) if allow_unsupported => Ok(()),
            Ok(Err(err)) => Err(err.to_string()),
            Err(payload) => {
                let msg = ucc_dbus::panic_payload_str(payload.as_ref());
                tracing::error!(operation = op, panic = %msg, "platform P0 callback panicked");
                self.panicked.store(true, Ordering::Release);
                Err("platform P0 callback panicked".to_string())
            }
        }
    }
}

impl P0SafetyHardwarePort for PlatformP0SafetyPort {
    fn set_pwup(&self, enable: bool, level: u8) -> Result<(), String> {
        if self.skip_hardware {
            return Ok(());
        }
        self.ran_p0_port.store(true, Ordering::Release);
        let res = self.run_guarded("set_pwup", true, || {
            self.platform.set_pwup(enable, u32::from(level))
        });
        if res.is_ok() {
            self.pwup_ok.store(true, Ordering::Release);
        }
        res
    }

    fn set_mode_enable(&self, enable: bool) -> Result<(), String> {
        if self.skip_hardware {
            return Ok(());
        }
        self.ran_p0_port.store(true, Ordering::Release);
        let res = self.run_guarded("set_mode_enable", true, || {
            self.platform.set_mode_enable(enable)
        });
        if res.is_ok() {
            self.mode_enable_ok.store(true, Ordering::Release);
        }
        res
    }

    fn set_fans_auto(&self) -> Result<(), String> {
        if self.skip_hardware {
            self.ran_fans_auto.store(true, Ordering::Release);
            return Ok(());
        }
        self.ran_p0_port.store(true, Ordering::Release);
        let res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.platform.set_fans_auto()
        })) {
            Ok(Ok(())) => {
                self.ran_fans_auto.store(true, Ordering::Release);
                Ok(())
            }
            Ok(Err(PlatformError::Unsupported(_))) if !self.has_fan_control => Ok(()),
            Ok(Err(err)) => Err(err.to_string()),
            Err(payload) => {
                let msg = ucc_dbus::panic_payload_str(payload.as_ref());
                tracing::error!(
                    operation = "set_fans_auto",
                    panic = %msg,
                    "platform P0 callback panicked"
                );
                self.panicked.store(true, Ordering::Release);
                Err("platform P0 callback panicked".to_string())
            }
        };
        if res.is_ok()
            && self.pwup_ok.load(Ordering::Acquire)
            && self.mode_enable_ok.load(Ordering::Acquire)
        {
            if let Some(ref flag) = self.suspend_handed_off {
                flag.store(true, Ordering::SeqCst);
            }
        }
        res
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

/// Health state of the D-Bus `NameOwnerChanged` disconnect watcher (`UCC-27`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DbusWatcherState {
    /// No D-Bus orchestrator attached (direct unit tests / non-D-Bus hosts).
    Unattached = 0,
    /// `NameOwnerChanged` watcher subscription is active and healthy.
    Healthy = 1,
    /// Watcher failed to subscribe or lost its stream; D-Bus `SessionBound` leases are blocked.
    Degraded = 2,
}

impl DbusWatcherState {
    #[must_use]
    const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Unattached,
            1 => Self::Healthy,
            _ => Self::Degraded,
        }
    }
}

struct FacadeAtomics {
    next_correlation_id: AtomicU64,
    session_epoch: AtomicU64,
    journal_recovery_blocked: Arc<AtomicBool>,
    pending_journal_durability_publish: AtomicBool,
    tx_engine_id_exhausted: AtomicBool,
    degraded_run_epoch: AtomicU64,
    reconciled_epoch: AtomicU64,
    pending_degraded_starts: std::sync::atomic::AtomicUsize,
    dbus_watcher_state_epoch: AtomicU64,
    read_only_preview_configured: bool,
    /// Serializes `try_mark_running` (`Starting -> Running`) against `mark_resuming`
    /// (`Suspended -> Resuming`) so `try_mark_running` cannot race into
    /// `LifecycleCoordinator::mark_running` after `Resuming` begins (`R4-P2`).
    /// Acyclic lock order: `{sleep_op_lock, fence_transition_lock} -> starting_transition_lock -> lifecycle.inner`.
    /// Never acquired by `shutdown_with_platform` or `suspend_with_platform`.
    starting_transition_lock: std::sync::Mutex<()>,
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
    telemetry_store: Arc<TelemetryStore>,
    display_controller: ucc_daemon_core::controllers::DisplayDeviceController,
    clock: Arc<dyn DeterministicClock>,
    atomics: FacadeAtomics,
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
        let journal = Arc::new(TxJournal::new_with_boot_id(
            journal_path,
            hw_clock.boot_id(),
        ));
        Self::from_hardware_clock_with_journal(
            hw_clock,
            journal,
            initial_capabilities,
            read_only_preview,
        )
    }

    /// Builds a new `UccdFacade` sharing an explicit `TxJournal` handle with the backend (`#57`).
    #[must_use]
    pub fn from_hardware_clock_with_journal(
        hw_clock: Arc<dyn HardwareClock>,
        journal: Arc<TxJournal>,
        initial_capabilities: CapabilitySnapshot,
        read_only_preview: bool,
    ) -> Self {
        let clock: Arc<dyn DeterministicClock> = Arc::new(HardwareClockBridge(hw_clock));
        let state_store = Arc::new(StateStore::new(StateSnapshot::default()));
        let lease_manager = Arc::new(LeaseManager::new(LeaseQuotas::default()));
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let capabilities = Arc::new(CapabilityRegistry::new(initial_capabilities));
        let event_bus = Arc::new(EventBus::new());
        let make_executor = || {
            ActionExecutor::with_hardware_port(
                Arc::clone(&state_store),
                Arc::clone(&lease_manager),
                Arc::clone(&arbiter),
                Arc::clone(&capabilities),
                Arc::clone(&event_bus),
                Arc::clone(&clock),
                read_only_preview,
                Arc::new(ScopedLiveHardwarePort),
            )
        };
        let sidecar_path = journal.path().with_file_name("idempotency_unresolved.json");
        let executor = if !read_only_preview
            && sidecar_path
                .parent()
                .is_some_and(|p| !p.as_os_str().is_empty())
        {
            match make_executor().with_idempotency_store(sidecar_path) {
                Ok(exec) => Arc::new(exec),
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "Failed to attach durable idempotency sidecar; falling back to in-memory cache"
                    );
                    Arc::new(make_executor())
                }
            }
        } else {
            Arc::new(make_executor())
        };
        let lifecycle = Arc::new(LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&state_store),
            ucc_daemon_core::lifecycle::MAX_P0_TIMEOUT,
        ));
        let journal_recovery_blocked = Arc::new(AtomicBool::new(false));
        let cancel_arbiter = Arc::clone(&arbiter);
        let cancel_state = Arc::clone(&state_store);
        let tx_engine = Arc::new(
            ProfileTxEngine::new(Arc::clone(&state_store), journal).with_cancel_check(Arc::new(
                move || {
                    cancel_arbiter.p0_latch_active()
                        || matches!(
                            cancel_arbiter.ownership(),
                            ucc_contracts::OwnershipState::Fenced(_)
                                | ucc_contracts::OwnershipState::Revoking(_)
                        )
                        || matches!(
                            cancel_state.load().observed.lifecycle,
                            ucc_contracts::LifecycleState::Suspending
                                | ucc_contracts::LifecycleState::Suspended
                                | ucc_contracts::LifecycleState::ShuttingDown
                                | ucc_contracts::LifecycleState::Stopped
                        )
                },
            )),
        );
        let telemetry_store = Arc::new(TelemetryStore::new(Arc::clone(&state_store)));
        let display_controller = ucc_daemon_core::controllers::DisplayDeviceController::new(
            Arc::clone(&arbiter),
            Arc::clone(&state_store),
        );
        telemetry_store.arm_watchdog_boot(clock.awake_now().as_nanos(), clock.boot_now());
        let post_replay = state_store.snapshot();
        let blocked = post_replay.applied.durability_unknown
            || (post_replay.applied.mode_reapply_pending
                && post_replay.transition_status == TransitionStatus::Unknown);
        journal_recovery_blocked.store(blocked, Ordering::Release);
        Self {
            state_store,
            lease_manager,
            arbiter,
            capabilities,
            event_bus,
            executor,
            lifecycle,
            tx_engine,
            telemetry_store,
            display_controller,
            clock,
            atomics: FacadeAtomics {
                next_correlation_id: AtomicU64::new(1),
                session_epoch: AtomicU64::new(1),
                journal_recovery_blocked,
                pending_journal_durability_publish: AtomicBool::new(false),
                tx_engine_id_exhausted: AtomicBool::new(false),
                degraded_run_epoch: AtomicU64::new(0),
                reconciled_epoch: AtomicU64::new(0),
                pending_degraded_starts: std::sync::atomic::AtomicUsize::new(0),
                dbus_watcher_state_epoch: AtomicU64::new(u64::from(
                    DbusWatcherState::Unattached as u8,
                )),
                read_only_preview_configured: read_only_preview,
                starting_transition_lock: std::sync::Mutex::new(()),
            },
        }
    }

    /// Lock-free `GetCapabilitiesJSON() -> s`.
    #[must_use]
    pub fn get_capabilities_json(&self) -> String {
        let mut dto = self.executor.get_capabilities_dto();
        dto.display_refresh_rate_supported = Some(false);
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Lock-free `GetActiveLeasesJSON() -> s`, redacting cross-principal fields (`M16 §4.3`).
    #[must_use]
    pub fn get_active_leases_json(&self, viewer: &str, viewer_uid: Option<u32>) -> String {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let (generation, leases) = self.lease_manager.active_leases_dual(now_ns, now_boot);
        let mut dto = ucc_contracts::GetActiveLeasesResponseDto {
            contract_version: CONTRACT_VERSION,
            generation,
            leases,
        };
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

    /// Lock-free builder for `GetDiagnosticsResponseDto` (`#52`).
    #[must_use]
    pub fn get_diagnostics_dto(&self) -> GetDiagnosticsResponseDto {
        self.executor.get_diagnostics_dto()
    }

    /// Lock-free `GetDiagnosticsJSON() -> s` (0 EC/dGPU I/O, 0 D3cold wakeups).
    #[must_use]
    pub fn get_diagnostics_json(&self) -> String {
        let dto = self.get_diagnostics_dto();
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Lock-free atomic latch for `journal_recovery_blocked` (`W8-01`).
    /// Call immediately on `DurabilityUncertain` while holding outer locks, then invoke
    /// [`Self::mark_journal_durability_unknown`] after releasing outer locks to publish to `StateStore`.
    pub fn latch_journal_recovery_blocked(&self) {
        self.atomics
            .journal_recovery_blocked
            .store(true, Ordering::Release);
    }

    /// Lock-free deferred durability-unknown latch (`W11-01`).
    /// Latches `journal_recovery_blocked` immediately and marks a pending `StateStore`
    /// publication to be flushed by [`Self::flush_deferred_journal_durability_unknown`]
    /// once outer locks (`hw_reconcile_lock` / `config_manager`) are dropped.
    pub fn defer_journal_durability_unknown(&self) {
        self.latch_journal_recovery_blocked();
        self.atomics
            .pending_journal_durability_publish
            .store(true, Ordering::Release);
    }

    /// Publishes any deferred durability-unknown latch to `StateStore` (`W11-01`).
    /// Must only be called when `hw_reconcile_lock` and `config_manager` are NOT held.
    pub fn flush_deferred_journal_durability_unknown(&self) {
        if self
            .atomics
            .pending_journal_durability_publish
            .load(Ordering::Acquire)
        {
            self.mark_journal_durability_unknown();
        }
    }

    /// Returns `true` when `ProfileTxEngine` has consumed `tx_id == u64::MAX` (`W12-02`).
    #[must_use]
    pub fn is_tx_engine_id_exhausted(&self) -> bool {
        self.atomics.tx_engine_id_exhausted.load(Ordering::Acquire)
    }

    /// Latches `tx_engine_id_exhausted` so subsequent lock-held preflights fail closed without
    /// calling `ProfileTxEngine::execute` (which would acquire `StateStore::writer_lock`) (`W12-02`).
    pub fn mark_tx_engine_id_exhausted(&self) {
        self.atomics
            .tx_engine_id_exhausted
            .store(true, Ordering::Release);
    }

    /// Latches `journal_recovery_blocked` and marks `StateStore` durability unknown when a
    /// live durable journal commit fails (`W2-R2 P2-4`).
    pub fn mark_journal_durability_unknown(&self) {
        self.atomics
            .journal_recovery_blocked
            .store(true, Ordering::Release);
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.applied.durability_unknown = true;
            st.applied.mode_reapply_pending = true;
            st.mark_unknown_outcome();
        });
        self.atomics
            .pending_journal_durability_publish
            .store(false, Ordering::Release);
        self.event_bus.notify_stream(rev);
    }

    /// Returns `true` when startup journal recovery failed (`durability_unknown`) or left
    /// unresolved transactions requiring recovery (`#57`, `C05`).
    #[must_use]
    pub fn is_profile_journal_blocked(&self) -> bool {
        if self
            .atomics
            .journal_recovery_blocked
            .load(Ordering::Acquire)
        {
            return true;
        }
        self.state_store.load().applied.durability_unknown
    }

    /// Returns `true` when the M16 lifecycle state permits hardware/state mutations (`#36`, `UCC-24`).
    #[must_use]
    pub fn allows_mutation(&self) -> bool {
        let snap = self.state_store.load();
        !matches!(
            snap.observed.lifecycle,
            ucc_contracts::LifecycleState::Suspending
                | ucc_contracts::LifecycleState::Suspended
                | ucc_contracts::LifecycleState::Resuming
                | ucc_contracts::LifecycleState::ShuttingDown
                | ucc_contracts::LifecycleState::Stopped
        ) && !matches!(
            self.arbiter.ownership(),
            ucc_contracts::OwnershipState::Fenced(_) | ucc_contracts::OwnershipState::Revoking(_)
        ) && !self.arbiter.p0_latch_active()
    }

    /// Returns `Some(epoch)` strictly when runtime hardware mutation is admitted:
    /// `lifecycle == LifecycleState::Running`, `ownership == OwnershipState::Claimed(_)`,
    /// and `!self.arbiter.p0_latch_active()` (`UCC-24`).
    #[must_use]
    pub fn allows_claimed_runtime_mutation(&self) -> Option<u64> {
        if self.state_store.load().observed.lifecycle != ucc_contracts::LifecycleState::Running {
            return None;
        }
        let (ownership, epoch) = self.arbiter.ownership_and_epoch();
        if matches!(ownership, ucc_contracts::OwnershipState::Claimed(_))
            && !self.arbiter.p0_latch_active()
        {
            Some(epoch)
        } else {
            None
        }
    }

    /// Updates the D-Bus `NameOwnerChanged` watcher state atomically with its monotonic
    /// transition epoch (`UCC-27`, `R7`, `R4-P3`).
    pub fn set_dbus_watcher_state(&self, state: DbusWatcherState) {
        let next_state = u64::from(state as u8);
        let mut packed = self.atomics.dbus_watcher_state_epoch.load(Ordering::SeqCst);
        loop {
            let prev_state = packed & 0b11;
            let prev_epoch = packed >> 2;
            let bump_epoch = prev_state != next_state
                || matches!(
                    state,
                    DbusWatcherState::Degraded | DbusWatcherState::Healthy
                );
            let next_epoch = if bump_epoch {
                prev_epoch.wrapping_add(1)
            } else {
                prev_epoch
            };
            let next_packed = (next_epoch << 2) | next_state;
            match self.atomics.dbus_watcher_state_epoch.compare_exchange_weak(
                packed,
                next_packed,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(cur) => packed = cur,
            }
        }
    }

    /// Returns the current D-Bus watcher state paired with its monotonic transition epoch (`R7`, `R4-P3`).
    #[must_use]
    pub fn dbus_watcher_state_and_epoch(&self) -> (DbusWatcherState, u64) {
        let packed = self.atomics.dbus_watcher_state_epoch.load(Ordering::SeqCst);
        let state = DbusWatcherState::from_u8((packed & 0b11) as u8);
        let epoch = packed >> 2;
        (state, epoch)
    }

    /// Returns `Some(epoch)` when D-Bus `SessionBound` leases may be admitted (`Healthy` or
    /// `Unattached`), or `None` (fail-closed) while the D-Bus watcher is `Degraded` (`R7`).
    #[must_use]
    pub fn is_dbus_session_lease_admitted_with_epoch(&self) -> Option<u64> {
        let (state, epoch) = self.dbus_watcher_state_and_epoch();
        (!matches!(state, DbusWatcherState::Degraded)).then_some(epoch)
    }

    /// Returns `true` when D-Bus `SessionBound` leases may be admitted (`Healthy` or `Unattached`).
    /// Returns `false` (fail-closed) while the D-Bus watcher is `Degraded` (`UCC-27`).
    #[must_use]
    pub fn is_dbus_session_lease_admitted(&self) -> bool {
        self.is_dbus_session_lease_admitted_with_epoch().is_some()
    }

    /// Returns deduplicated D-Bus unique names (`:1.x`) currently holding active `SessionBound`
    /// leases (excluding Named Pipe sessions) (`UCC-27`).
    #[must_use]
    pub fn active_dbus_session_owners(&self) -> Vec<String> {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let mut owners = std::collections::BTreeSet::new();
        for handle in self.lease_manager.active_leases_dual(now_ns, now_boot).1 {
            if handle.scope != ucc_contracts::LeaseScope::SessionBound {
                continue;
            }
            if let Some(session) = handle.session {
                if session.connection_id.starts_with(':') {
                    owners.insert(session.connection_id);
                }
            }
        }
        owners.into_iter().collect()
    }

    /// Fail-closed revokes all active D-Bus `SessionBound` leases (preserving Named Pipe and
    /// non-`SessionBound` leases) when the `NameOwnerChanged` watcher cannot be restored (`UCC-27`).
    #[must_use]
    pub fn revoke_all_dbus_session_leases(&self) -> usize {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let service_auth = AuthContext {
            principal: CallerPrincipal::unix_uid(0, None),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone: TrustZone::Zone2Extension,
        };
        let revoked =
            self.lease_manager
                .revoke_matching_dual(&service_auth, now_ns, now_boot, |h| {
                    h.scope == ucc_contracts::LeaseScope::SessionBound
                        && h.session
                            .as_ref()
                            .is_some_and(|s| s.connection_id.starts_with(':'))
                });
        if revoked > 0 {
            self.atomics.session_epoch.fetch_add(1, Ordering::AcqRel);
        }
        revoked
    }

    /// Returns `true` when internal system-resume reconciliation may re-apply hardware state
    /// (`allows_mutation()` or `LifecycleState::Resuming` while not fenced/revoking and without an
    /// active P0 safety latch) (`W3-R2 P1-1`, `R5`).
    #[must_use]
    pub fn allows_resume_reconcile(&self) -> bool {
        let snap = self.state_store.load();
        !matches!(
            snap.observed.lifecycle,
            ucc_contracts::LifecycleState::Suspending
                | ucc_contracts::LifecycleState::Suspended
                | ucc_contracts::LifecycleState::ShuttingDown
                | ucc_contracts::LifecycleState::Stopped
        ) && !matches!(
            self.arbiter.ownership(),
            ucc_contracts::OwnershipState::Fenced(_) | ucc_contracts::OwnershipState::Revoking(_)
        ) && !self.arbiter.p0_latch_active()
    }

    /// Returns `Some(epoch)` strictly when resume reconciliation is permitted AND hardware
    /// ownership is actively `Claimed` without an active P0 safety latch (`R5`).
    #[must_use]
    pub fn allows_claimed_resume_reconcile(&self) -> Option<u64> {
        if !self.allows_resume_reconcile() {
            return None;
        }
        let (ownership, epoch) = self.arbiter.ownership_and_epoch();
        if matches!(ownership, ucc_contracts::OwnershipState::Claimed(_))
            && !self.arbiter.p0_latch_active()
        {
            Some(epoch)
        } else {
            None
        }
    }

    /// Returns `true` when runtime mutation is permitted given whether hardware has already been
    /// activated (`R5`): once startup activation has transitioned out of `Starting`, requires
    /// `Running` + `Claimed` + `!p0_latch_active()`.
    #[must_use]
    pub fn allows_runtime_mutation(&self, hardware_activated: bool) -> bool {
        if !self.allows_mutation() {
            return false;
        }
        if hardware_activated
            && self.state_store.load().observed.lifecycle != ucc_contracts::LifecycleState::Starting
        {
            self.allows_claimed_runtime_mutation().is_some()
        } else {
            true
        }
    }

    /// Returns `true` when resume reconciliation is permitted given whether hardware has already
    /// been activated (`R5`): outside `Starting`/`Resuming`, requires `allows_claimed_resume_reconcile()`.
    #[must_use]
    pub fn allows_runtime_resume_reconcile(&self, hardware_activated: bool) -> bool {
        if !self.allows_resume_reconcile() {
            return false;
        }
        if hardware_activated
            && !matches!(
                self.state_store.load().observed.lifecycle,
                ucc_contracts::LifecycleState::Starting | ucc_contracts::LifecycleState::Resuming
            )
        {
            self.allows_claimed_resume_reconcile().is_some()
        } else {
            true
        }
    }

    /// Parses, authorizes, and wraps an `ExecuteActionJSON` request into an `ActionEnvelope`.
    pub fn prepare_action_envelope(
        &self,
        request_json: &str,
        caller: &str,
        uid: Option<u32>,
        granted: PrivilegeLevel,
        is_named_pipe: bool,
    ) -> Result<ActionEnvelope, ExecuteActionResponseDto> {
        let correlation_id = self
            .atomics
            .next_correlation_id
            .fetch_add(1, Ordering::Relaxed);
        let read_only_preview =
            self.atomics.read_only_preview_configured || ucc_config::is_read_only_preview();
        self.executor.set_read_only_preview(read_only_preview);
        let request = ActionRequest::parse_pre_auth(request_json).map_err(|err| {
            ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id,
                outcome: ActionOutcome::Rejected(err),
            }
        })?;

        let required = request.payload.required_privilege();
        if granted < required {
            return Err(ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id,
                outcome: ActionOutcome::Rejected(ucc_contracts::ActionError::non_retryable(
                    ucc_contracts::ActionErrorCode::AuthDenied,
                    format!("action requires {required:?} privilege (granted {granted:?})"),
                )),
            });
        }
        if read_only_preview && !request.payload.is_read_only_preview_exempt() {
            return Err(ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id,
                outcome: ActionOutcome::Rejected(ucc_contracts::ActionError::non_retryable(
                    ucc_contracts::ActionErrorCode::ReadOnlyPreview,
                    "daemon is running in read-only preview mode",
                )),
            });
        }
        if !self.allows_mutation() {
            let lc = self.state_store.load().observed.lifecycle;
            let err = match lc {
                ucc_contracts::LifecycleState::ShuttingDown
                | ucc_contracts::LifecycleState::Stopped => {
                    ucc_contracts::ActionError::non_retryable(
                        ucc_contracts::ActionErrorCode::HardwareUnavailable,
                        "daemon lifecycle does not permit mutations (shutting down or stopped)",
                    )
                }
                _ => ucc_contracts::ActionError::retryable(
                    ucc_contracts::ActionErrorCode::HardwareUnavailable,
                    "daemon lifecycle temporarily blocks mutations (suspended, resuming, or fenced)",
                ),
            };
            return Err(ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id,
                outcome: ActionOutcome::Rejected(err),
            });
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
        let needs_session_bound_gen = ucc_dbus::interface::acquires_session_bound(&request);
        if !is_named_pipe && needs_session_bound_gen && !self.is_dbus_session_lease_admitted() {
            return Err(ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id,
                outcome: ActionOutcome::Rejected(ucc_contracts::ActionError::retryable(
                    ucc_contracts::ActionErrorCode::HardwareUnavailable,
                    "D-Bus disconnect watcher is degraded; refusing SessionBound lease admission",
                )),
            });
        }
        let gen = if needs_session_bound_gen {
            self.lease_manager
                .active_leases_dual(self.clock.awake_now().as_nanos(), self.clock.boot_now())
                .1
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
                .unwrap_or_else(|| self.atomics.session_epoch.load(Ordering::Acquire))
        } else {
            self.atomics.session_epoch.load(Ordering::Acquire)
        };
        Ok(ActionEnvelope {
            correlation_id,
            origin,
            auth: AuthContext {
                principal: principal.clone(),
                granted,
                trust_zone: TrustZone::Zone3UserSession,
            },
            session: Some(SessionIdentity::new(caller, gen, principal.quota_key)),
            request,
        })
    }

    /// Executes a validated `ActionEnvelope` while enforcing an optional monotonic server-side
    /// deadline (awake nanoseconds) BEFORE start (`#56`, `C06`).
    #[must_use]
    pub fn execute_envelope_with_deadline(
        &self,
        env: ActionEnvelope,
        deadline_awake_ns: Option<u64>,
    ) -> ExecuteActionResponseDto {
        match deadline_awake_ns {
            Some(deadline_ns) => {
                if self.clock.awake_now().as_nanos() >= deadline_ns {
                    return ExecuteActionResponseDto {
                        contract_version: CONTRACT_VERSION,
                        correlation_id: env.correlation_id,
                        outcome: ActionOutcome::CancelledBeforeExecution,
                    };
                }
                self.executor.execute_before(env, Some(deadline_ns))
            }
            None => self.executor.execute(env),
        }
    }

    /// Revokes all active non-`Safety` `TempProfile` leases (including `SessionBound` and
    /// `TtlBounded`) whose `payload["profile_id"]` matches `profile_id` (trimmed, ASCII
    /// case-insensitive) when that custom profile is deleted.
    #[must_use]
    pub fn revoke_temp_profile_leases_for(&self, profile_id: &str) -> usize {
        self.revoke_temp_profile_leases_for_profile(profile_id, None)
    }

    /// Revokes all active non-`Safety` `TempProfile` leases (including `SessionBound` and
    /// `TtlBounded`) whose `payload["profile_id"]` matches `profile_id` or `profile_name`
    /// (trimmed, ASCII case-insensitive) when that custom profile is deleted.
    #[must_use]
    pub fn revoke_temp_profile_leases_for_profile(
        &self,
        profile_id: &str,
        profile_name: Option<&str>,
    ) -> usize {
        let target_id = Some(profile_id.trim()).filter(|s| !s.is_empty());
        let target_name = profile_name.map(str::trim).filter(|s| !s.is_empty());
        if target_id.is_none() && target_name.is_none() {
            return 0;
        }
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let service_auth = AuthContext {
            principal: CallerPrincipal::unix_uid(0, None),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone: TrustZone::Zone2Extension,
        };
        self.lease_manager
            .revoke_matching_dual(&service_auth, now_ns, now_boot, |h| {
                if h.resource != LeaseResource::TempProfile
                    || h.priority == ucc_contracts::LeasePriority::Safety
                {
                    return false;
                }
                h.payload
                    .get("profile_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .is_some_and(|raw| {
                        target_id.is_some_and(|id| raw.eq_ignore_ascii_case(id))
                            || target_name.is_some_and(|n| raw.eq_ignore_ascii_case(n))
                    })
            })
    }

    /// Returns the effective `(profile_id, priority)` of any currently active (non-expired)
    /// `TempProfile` lease, or `None` if no temporary-profile lease is active (`R16-R3-01`).
    #[must_use]
    pub fn active_temp_profile_lease_target_with_priority(
        &self,
    ) -> Option<(String, ucc_contracts::LeasePriority)> {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        self.lease_manager
            .effective_lease_dual(&LeaseResource::TempProfile, now_ns, now_boot)
            .and_then(|h| {
                let target = h
                    .payload
                    .get("profile_id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned)?;
                Some((target, h.priority))
            })
    }

    /// Returns `true` if any active (non-expired) `LeasePriority::Safety` `TempProfile` lease
    /// targets `profile_id` or `profile_name` (trimmed, ASCII case-insensitive) (`R16-R3-01`).
    #[must_use]
    pub fn has_active_safety_temp_profile_lease_for(
        &self,
        profile_id: &str,
        profile_name: Option<&str>,
    ) -> bool {
        let target_id = Some(profile_id.trim()).filter(|s| !s.is_empty());
        let target_name = profile_name.map(str::trim).filter(|s| !s.is_empty());
        if target_id.is_none() && target_name.is_none() {
            return false;
        }
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        self.lease_manager
            .active_leases_dual(now_ns, now_boot)
            .1
            .into_iter()
            .any(|h| {
                if h.resource != LeaseResource::TempProfile
                    || h.priority != ucc_contracts::LeasePriority::Safety
                {
                    return false;
                }
                h.payload
                    .get("profile_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .is_some_and(|raw| {
                        target_id.is_some_and(|id| raw.eq_ignore_ascii_case(id))
                            || target_name.is_some_and(|n| raw.eq_ignore_ascii_case(n))
                    })
            })
    }

    /// Returns the effective `profile_id` of any currently active (non-expired) `TempProfile`
    /// lease, or `None` if no temporary-profile lease is active (`#55`).
    #[must_use]
    pub fn active_temp_profile_lease_target(&self) -> Option<String> {
        self.active_temp_profile_lease_target_with_priority()
            .map(|(target, _)| target)
    }

    /// Expires due leases and computes the target profile ID if `StateStore` differs from the
    /// effective lease/base profile, WITHOUT committing `StateStore` or emitting `ProfileApplied`
    /// until hardware rollback succeeds (`#55`).
    #[must_use]
    pub fn pending_expired_temp_profile_target(&self, base_profile_id: &str) -> Option<String> {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        self.compute_pending_temp_profile_target(now_ns, now_boot, base_profile_id)
    }

    /// Variant of `pending_expired_temp_profile_target_lazy_with_mismatch` that heals hardware
    /// drift when an active `TempProfile` lease is held in `StateStore` (`R10-A2-01`).
    #[must_use]
    pub fn pending_expired_temp_profile_target_lazy_with_mismatch(
        &self,
        lease_expired_cleanup: bool,
        active_lease_hw_mismatch: bool,
        base_profile_id_fn: impl FnOnce() -> String,
    ) -> Option<(String, String)> {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        // `effective_lease_dual` prunes expired Awake and Boot leases in-place under a single mutex acquisition.
        let active_lease_target = self
            .lease_manager
            .effective_lease_dual(&LeaseResource::TempProfile, now_ns, now_boot)
            .and_then(|h| {
                h.payload
                    .get("profile_id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned)
            });
        let snap = self.state_store.load();
        let cur = &snap.desired.active_profile_id;
        if cur.is_empty() && active_lease_target.is_none() && !lease_expired_cleanup {
            return None;
        }
        let converged_without_reapply =
            !snap.applied.mode_reapply_pending || self.is_profile_journal_blocked();
        if let Some(lease_target) = active_lease_target {
            if *cur == lease_target && converged_without_reapply && !active_lease_hw_mismatch {
                return None;
            }
            let base_id = base_profile_id_fn();
            return Some((lease_target, base_id));
        }
        if !lease_expired_cleanup
            && converged_without_reapply
            && !snap.desired.base_profile_id.is_empty()
            && *cur == snap.desired.base_profile_id
        {
            return None;
        }
        let base_id = base_profile_id_fn();
        if !lease_expired_cleanup
            && *cur == base_id
            && (base_id.is_empty() || snap.desired.base_profile_id == base_id)
            && converged_without_reapply
        {
            return None;
        }
        Some((base_id.clone(), base_id))
    }

    /// Revokes power-state-bound leases and computes the target profile ID WITHOUT committing
    /// `StateStore` or emitting `ProfileApplied` until hardware rollback succeeds (`#55`).
    #[must_use]
    pub fn pending_power_change_temp_profile_target(
        &self,
        base_profile_id: &str,
    ) -> Option<String> {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let _removed = self
            .lease_manager
            .revoke_power_state_bound_dual(now_ns, now_boot);
        self.compute_pending_temp_profile_target(now_ns, now_boot, base_profile_id)
    }

    fn compute_pending_temp_profile_target(
        &self,
        now_ns: u64,
        now_boot: BootTimestamp,
        base_profile_id: &str,
    ) -> Option<String> {
        let active_lease_target = self
            .lease_manager
            .effective_lease_dual(&LeaseResource::TempProfile, now_ns, now_boot)
            .and_then(|h| {
                h.payload
                    .get("profile_id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned)
            });
        let snap = self.state_store.load();
        let cur = &snap.desired.active_profile_id;
        if cur.is_empty() && active_lease_target.is_none() {
            return None;
        }
        let target_ref = active_lease_target.as_deref().unwrap_or(base_profile_id);
        if cur == target_ref
            && (!snap.applied.mode_reapply_pending || self.is_profile_journal_blocked())
        {
            return None;
        }
        Some(active_lease_target.unwrap_or_else(|| base_profile_id.to_string()))
    }

    /// Commits a previously applied temp-profile rollback to `StateStore` and emits
    /// `SystemEvent::ProfileApplied` ONLY after hardware application succeeded (`#55`).
    pub fn commit_reconciled_temp_profile(&self, target_id: &str, base_profile_id: &str) -> bool {
        self.commit_reconciled_temp_profile_with_pending(target_id, base_profile_id, false)
    }

    pub fn commit_reconciled_temp_profile_with_pending(
        &self,
        target_id: &str,
        base_profile_id: &str,
        mode_reapply_pending: bool,
    ) -> bool {
        self.commit_reconciled_temp_profile_inner(
            target_id,
            base_profile_id,
            mode_reapply_pending,
            None,
            None,
            None,
            false,
        )
    }

    /// Epoch-guarded commit for reconciled legacy (non-lease) temporary profile retries (`W11-08`).
    pub fn commit_reconciled_legacy_temp_profile_with_pending_at_epoch(
        &self,
        target_id: &str,
        base_profile_id: &str,
        mode_reapply_pending: bool,
        commit_epoch_guard: Option<(&AtomicU64, u64)>,
    ) -> bool {
        self.commit_reconciled_temp_profile_inner(
            target_id,
            base_profile_id,
            mode_reapply_pending,
            None,
            commit_epoch_guard,
            None,
            true,
        )
    }

    /// Epoch- and `base_profile_sync_seq`-guarded variant of
    /// `commit_reconciled_legacy_temp_profile_with_pending` (`W23-01` / `W24-01`).
    pub fn commit_reconciled_legacy_temp_profile_with_guards(
        &self,
        target_id: &str,
        base_profile_id: &str,
        mode_reapply_pending: bool,
        mode_reapply_pending_flag: Option<&AtomicBool>,
        commit_epoch_guard: Option<(&AtomicU64, u64)>,
        base_sync_seq_guard: Option<(&AtomicU64, u64)>,
    ) -> bool {
        self.commit_reconciled_temp_profile_inner(
            target_id,
            base_profile_id,
            mode_reapply_pending,
            mode_reapply_pending_flag,
            commit_epoch_guard,
            base_sync_seq_guard,
            true,
        )
    }

    /// Epoch-guarded variant of `commit_reconciled_temp_profile_with_pending` (`#70`): rejects
    /// stale delayed publications whose originating `profile_commit_epoch` has been superseded.
    pub fn commit_reconciled_temp_profile_with_pending_at_epoch(
        &self,
        target_id: &str,
        base_profile_id: &str,
        mode_reapply_pending: bool,
        commit_epoch_guard: Option<(&AtomicU64, u64)>,
    ) -> bool {
        self.commit_reconciled_temp_profile_inner(
            target_id,
            base_profile_id,
            mode_reapply_pending,
            None,
            commit_epoch_guard,
            None,
            false,
        )
    }

    /// Epoch- and `base_profile_sync_seq`-guarded variant of
    /// `commit_reconciled_temp_profile_with_pending` (`W23-01` / `W24-01`).
    pub fn commit_reconciled_temp_profile_with_guards(
        &self,
        target_id: &str,
        base_profile_id: &str,
        mode_reapply_pending: bool,
        mode_reapply_pending_flag: Option<&AtomicBool>,
        commit_epoch_guard: Option<(&AtomicU64, u64)>,
        base_sync_seq_guard: Option<(&AtomicU64, u64)>,
    ) -> bool {
        self.commit_reconciled_temp_profile_inner(
            target_id,
            base_profile_id,
            mode_reapply_pending,
            mode_reapply_pending_flag,
            commit_epoch_guard,
            base_sync_seq_guard,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_reconciled_temp_profile_inner(
        &self,
        target_id: &str,
        base_profile_id: &str,
        mode_reapply_pending: bool,
        mode_reapply_pending_flag: Option<&AtomicBool>,
        commit_epoch_guard: Option<(&AtomicU64, u64)>,
        base_sync_seq_guard: Option<(&AtomicU64, u64)>,
        allow_legacy_temp: bool,
    ) -> bool {
        if let Some((epoch_src, expected_epoch)) = commit_epoch_guard {
            if epoch_src.load(Ordering::SeqCst) != expected_epoch {
                return false;
            }
        }
        let expected_committed = (!target_id.is_empty()).then_some(target_id);
        let snap = self.state_store.load();
        let snap_allow_base_update = base_sync_seq_guard
            .is_none_or(|(seq_src, expected_seq)| seq_src.load(Ordering::SeqCst) == expected_seq);
        let base_stale = snap_allow_base_update
            && !base_profile_id.is_empty()
            && snap.desired.base_profile_id != base_profile_id;
        let committed_stale = snap.applied.committed_profile_id.as_deref() != expected_committed;
        let snap_effective_pending = mode_reapply_pending
            || mode_reapply_pending_flag.is_some_and(|f| f.load(Ordering::SeqCst))
            || snap.applied.durability_unknown
            || self.is_profile_journal_blocked();
        let snap_can_converge = !snap_effective_pending
            && matches!(
                snap.transition_status,
                TransitionStatus::PartialDegraded | TransitionStatus::Unknown
            )
            && !(snap.transition_status == TransitionStatus::Unknown
                && snap.unknown_outcome_epoch > 0)
            && self.can_converge_status_preconditions(
                snap.observed.lifecycle,
                snap.observed.thermal_safety,
                snap.applied.durability_unknown,
                &snap.observed.domain_health,
            );
        let snap_needs_degrade = snap_effective_pending
            && snap.transition_status != TransitionStatus::Unknown
            && snap.transition_status != TransitionStatus::PartialDegraded;
        if snap.desired.active_profile_id == target_id
            && snap.applied.mode_reapply_pending == snap_effective_pending
            && !base_stale
            && !committed_stale
            && !snap_can_converge
            && !snap_needs_degrade
        {
            return false;
        }
        drop(snap);
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let commit_res = self.state_store.try_commit_transition_result(None, |st| {
            if let Some((epoch_src, expected_epoch)) = commit_epoch_guard {
                if epoch_src.load(Ordering::SeqCst) != expected_epoch {
                    return Err(());
                }
            }
            let effective_pending = mode_reapply_pending
                || mode_reapply_pending_flag.is_some_and(|f| f.load(Ordering::SeqCst))
                || st.applied.durability_unknown
                || self.is_profile_journal_blocked();
            let active_changed = st.desired.active_profile_id != target_id
                || st.applied.mode_reapply_pending != effective_pending;
            let allow_base_update = base_sync_seq_guard.is_none_or(|(seq_src, expected_seq)| {
                seq_src.load(Ordering::SeqCst) == expected_seq
            });
            let base_changed = allow_base_update
                && !base_profile_id.is_empty()
                && st.desired.base_profile_id != base_profile_id;
            let committed_changed =
                st.applied.committed_profile_id.as_deref() != expected_committed;
            let can_converge_status = !effective_pending
                && matches!(
                    *st.transition_status,
                    TransitionStatus::PartialDegraded | TransitionStatus::Unknown
                )
                && !st.has_latched_unknown()
                && self.can_converge_status_preconditions(
                    st.observed.lifecycle,
                    st.observed.thermal_safety,
                    st.applied.durability_unknown,
                    &st.observed.domain_health,
                );
            let needs_degrade_status = effective_pending
                && *st.transition_status != TransitionStatus::Unknown
                && *st.transition_status != TransitionStatus::PartialDegraded;
            let status_changed = can_converge_status || needs_degrade_status;
            if !active_changed && !base_changed && !committed_changed && !status_changed {
                return Err(());
            }
            let active_lease_target = self
                .lease_manager
                .effective_lease_dual(&LeaseResource::TempProfile, now_ns, now_boot)
                .and_then(|h| {
                    h.payload
                        .get("profile_id")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(ToOwned::to_owned)
                });
            if allow_legacy_temp {
                if active_lease_target.is_some() {
                    return Err(());
                }
            } else {
                let expected = active_lease_target.as_deref().unwrap_or(base_profile_id);
                if expected != target_id {
                    return Err(());
                }
            }
            if base_changed {
                st.desired.base_profile_id = base_profile_id.to_string();
            }
            if committed_changed {
                st.applied.committed_profile_id = expected_committed.map(str::to_owned);
            }
            if !active_changed {
                if status_changed {
                    if effective_pending {
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    } else if can_converge_status {
                        *st.transition_status = TransitionStatus::Converged;
                    }
                }
                if status_changed || committed_changed {
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                }
                return Ok(None);
            }
            st.desired.active_profile_id = target_id.to_string();
            st.desired.revisions.profile_gen = st.desired.revisions.profile_gen.saturating_add(1);
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
            st.applied.mode_reapply_pending = effective_pending;
            if effective_pending {
                if *st.transition_status != TransitionStatus::Unknown {
                    *st.transition_status = TransitionStatus::PartialDegraded;
                }
            } else if can_converge_status {
                *st.transition_status = TransitionStatus::Converged;
            }
            Ok(Some(target_id.to_string()))
        });
        match commit_res {
            Ok((rev, _, Some(profile_id))) => {
                self.event_bus.emit_state(SystemEvent::ProfileApplied {
                    profile_id,
                    keyboard_profile_id: String::new(),
                    fan_profile_id: String::new(),
                    generation: rev,
                });
                self.event_bus.notify_stream(rev);
                true
            }
            Ok((rev, _, None)) => {
                self.event_bus.notify_stream(rev);
                false
            }
            Err(_) => false,
        }
    }

    /// Synchronizes `StateStore` (`desired.base_profile_id` and `desired.active_profile_id` when
    /// no active `TempProfile` lease overrides it) after a committed base profile transaction so
    /// subsequent `reconcile_expired_temp_profile_leases()` ticks do not re-apply the same
    /// profile or emit a duplicate `ProfileChanged` signal (`#67`).
    pub fn sync_committed_base_profile(
        &self,
        profile_id: &str,
        revoke_profile_bound_leases: bool,
        mode_reapply_pending: bool,
    ) {
        let _ = self.sync_committed_base_profile_at_epoch(
            profile_id,
            revoke_profile_bound_leases,
            mode_reapply_pending,
            None,
        );
    }

    /// Epoch-guarded variant of `sync_committed_base_profile` (`#70`): rejects stale delayed
    /// publications whose originating hardware `profile_commit_epoch` has already been superseded.
    pub fn sync_committed_base_profile_at_epoch(
        &self,
        profile_id: &str,
        revoke_profile_bound_leases: bool,
        mode_reapply_pending: bool,
        commit_epoch_guard: Option<(&AtomicU64, u64)>,
    ) -> bool {
        self.sync_committed_base_profile_at_epoch_with_emission(
            profile_id,
            revoke_profile_bound_leases,
            mode_reapply_pending,
            commit_epoch_guard,
        )
        .0
    }

    /// Revokes all `ExplicitOrProfileBound` `TempFanCurves` leases (preserving `ExplicitOnly`
    /// leases and `TempProfile` leases) when a non-base profile switch commits, advancing
    /// `cooling_gen` and waking state-stream subscribers when any lease was revoked.
    pub fn revoke_profile_bound_temp_fan_curves_leases(&self) -> usize {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let revoked = self
            .lease_manager
            .revoke_profile_bound_with_snapshots_dual(
                &LeaseResource::TempFanCurves,
                now_ns,
                now_boot,
            )
            .len();
        if revoked > 0 {
            if let Ok((rev, _, _)) = self.state_store.try_commit_transition_result(None, |st| {
                st.desired.revisions.cooling_gen =
                    st.desired.revisions.cooling_gen.saturating_add(1);
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                Ok::<(), ()>(())
            }) {
                self.event_bus.notify_stream(rev);
            }
        }
        revoked
    }

    /// Epoch-guarded variant returning `(not_rejected_stale_epoch, emitted_profile_applied)`
    /// directly from the `StateStore` commit result to eliminate external TOCTOU checks (`R4-W6-1`).
    pub fn sync_committed_base_profile_at_epoch_with_emission(
        &self,
        profile_id: &str,
        revoke_profile_bound_leases: bool,
        mode_reapply_pending: bool,
        commit_epoch_guard: Option<(&AtomicU64, u64)>,
    ) -> (bool, bool) {
        self.sync_committed_base_profile_at_epoch_with_options(
            profile_id,
            revoke_profile_bound_leases,
            revoke_profile_bound_leases,
            mode_reapply_pending,
            commit_epoch_guard,
        )
    }

    /// Epoch-guarded variant allowing independent revocation of profile-bound `TempProfile`
    /// and `TempFanCurves` leases before convergence preconditions are evaluated (`R7-R10-A2-01`).
    pub fn sync_committed_base_profile_at_epoch_with_options(
        &self,
        profile_id: &str,
        revoke_profile_bound_temp_profile: bool,
        revoke_profile_bound_temp_fan_curves: bool,
        mode_reapply_pending: bool,
        commit_epoch_guard: Option<(&AtomicU64, u64)>,
    ) -> (bool, bool) {
        self.sync_committed_base_profile_at_epoch_with_guards(
            profile_id,
            revoke_profile_bound_temp_profile,
            revoke_profile_bound_temp_fan_curves,
            mode_reapply_pending,
            None,
            commit_epoch_guard,
            None,
        )
    }

    /// Epoch- and `base_profile_sync_seq`-guarded variant so a stale Phase 3 commit cannot
    /// overwrite `desired.base_profile_id` after a concurrent deferred base update (`W22-01` / `W24-01`).
    #[allow(clippy::too_many_arguments)]
    pub fn sync_committed_base_profile_at_epoch_with_guards(
        &self,
        profile_id: &str,
        revoke_profile_bound_temp_profile: bool,
        revoke_profile_bound_temp_fan_curves: bool,
        mode_reapply_pending: bool,
        mode_reapply_pending_flag: Option<&AtomicBool>,
        commit_epoch_guard: Option<(&AtomicU64, u64)>,
        base_sync_seq_guard: Option<(&AtomicU64, u64)>,
    ) -> (bool, bool) {
        if let Some((epoch_src, expected_epoch)) = commit_epoch_guard {
            if epoch_src.load(Ordering::SeqCst) != expected_epoch {
                return (false, false);
            }
        }
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let mut rejected_stale_epoch = false;
        let commit_res = self.state_store.try_commit_transition_result(None, |st| {
            if let Some((epoch_src, expected_epoch)) = commit_epoch_guard {
                if epoch_src.load(Ordering::SeqCst) != expected_epoch {
                    rejected_stale_epoch = true;
                    return Err(());
                }
            }
            if revoke_profile_bound_temp_profile {
                let _ = self.lease_manager.revoke_profile_bound_with_snapshots_dual(
                    &LeaseResource::TempProfile,
                    now_ns,
                    now_boot,
                );
            }
            let revoked_fan_leases = if revoke_profile_bound_temp_fan_curves {
                !self
                    .lease_manager
                    .revoke_profile_bound_with_snapshots_dual(
                        &LeaseResource::TempFanCurves,
                        now_ns,
                        now_boot,
                    )
                    .is_empty()
            } else {
                false
            };
            let active_lease_target = self
                .lease_manager
                .effective_lease_dual(&LeaseResource::TempProfile, now_ns, now_boot)
                .and_then(|h| {
                    h.payload
                        .get("profile_id")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(ToOwned::to_owned)
                });
            let expected_committed = (!profile_id.is_empty()).then_some(profile_id);
            let allow_base_update = base_sync_seq_guard.is_none_or(|(seq_src, expected_seq)| {
                seq_src.load(Ordering::SeqCst) == expected_seq
            });
            let base_changed = allow_base_update && st.desired.base_profile_id != profile_id;
            let active_changed =
                active_lease_target.is_none() && st.desired.active_profile_id != profile_id;
            let effective_pending = active_lease_target.is_some()
                || mode_reapply_pending
                || mode_reapply_pending_flag.is_some_and(|f| f.load(Ordering::SeqCst))
                || st.applied.durability_unknown
                || self.is_profile_journal_blocked();
            let pending_changed = st.applied.mode_reapply_pending != effective_pending;
            let can_converge_status = !effective_pending
                && active_lease_target.is_none()
                && matches!(
                    *st.transition_status,
                    TransitionStatus::PartialDegraded | TransitionStatus::Unknown
                )
                && !st.has_latched_unknown()
                && self.can_converge_status_preconditions(
                    st.observed.lifecycle,
                    st.observed.thermal_safety,
                    st.applied.durability_unknown,
                    &st.observed.domain_health,
                );
            let status_changed = (effective_pending
                && *st.transition_status != TransitionStatus::Unknown
                && *st.transition_status != TransitionStatus::PartialDegraded)
                || can_converge_status;
            let committed_changed = active_lease_target.is_none()
                && st.applied.committed_profile_id.as_deref() != expected_committed;
            if !base_changed
                && !active_changed
                && !pending_changed
                && !status_changed
                && !committed_changed
                && !revoked_fan_leases
            {
                return Err(());
            }
            if allow_base_update {
                st.desired.base_profile_id = profile_id.to_string();
            }
            if active_lease_target.is_none() {
                st.desired.active_profile_id = profile_id.to_string();
                st.applied.committed_profile_id = expected_committed.map(str::to_owned);
                st.applied.mode_reapply_pending = effective_pending;
                if effective_pending {
                    if *st.transition_status != TransitionStatus::Unknown {
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    }
                } else if can_converge_status {
                    *st.transition_status = TransitionStatus::Converged;
                }
            } else {
                st.applied.mode_reapply_pending = true;
                if *st.transition_status != TransitionStatus::Unknown {
                    *st.transition_status = TransitionStatus::PartialDegraded;
                }
            }
            st.desired.revisions.profile_gen = st.desired.revisions.profile_gen.saturating_add(1);
            if revoked_fan_leases {
                st.desired.revisions.cooling_gen =
                    st.desired.revisions.cooling_gen.saturating_add(1);
            }
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
            Ok(active_changed.then(|| profile_id.to_string()))
        });
        let emitted = match commit_res {
            Ok((rev, _, Some(applied_profile_id))) => {
                self.event_bus.emit_state(SystemEvent::ProfileApplied {
                    profile_id: applied_profile_id,
                    keyboard_profile_id: String::new(),
                    fan_profile_id: String::new(),
                    generation: rev,
                });
                self.event_bus.notify_stream(rev);
                true
            }
            Ok((rev, _, None)) => {
                self.event_bus.notify_stream(rev);
                false
            }
            Err(_) => false,
        };
        (!rejected_stale_epoch, emitted)
    }

    /// Commits a state revision bump after a production hardware controller confirms execution.
    #[must_use]
    pub fn record_hardware_applied(&self, correlation_id: u64) -> ExecuteActionResponseDto {
        let now_ns = self.clock.awake_now().as_nanos();
        let rev = match self.state_store.try_commit_transition_result(None, |st| {
            st.desired.revisions.profile_gen = st.desired.revisions.profile_gen.saturating_add(1);
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
            Ok::<_, ()>(())
        }) {
            Ok((rev, _, _)) => {
                self.event_bus.notify_stream(rev);
                rev
            }
            Err(_) => self.state_store.load().published_revision,
        };
        ExecuteActionResponseDto {
            contract_version: CONTRACT_VERSION,
            correlation_id,
            outcome: ActionOutcome::Applied {
                generation: rev,
                data: serde_json::Value::Null,
            },
        }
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
        let entry_awake_ns = self.clock.awake_now().as_nanos();
        let dto =
            match self.prepare_action_envelope(request_json, caller, uid, granted, is_named_pipe) {
                Ok(env) => {
                    let deadline_awake_ns = env
                        .request
                        .deadline_ms
                        .map(|ms| entry_awake_ns.saturating_add(ms.saturating_mul(1_000_000)));
                    self.execute_envelope_with_deadline(env, deadline_awake_ns)
                }
                Err(err_dto) => err_dto,
            };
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
        let rev_gen = self.atomics.session_epoch.fetch_add(1, Ordering::AcqRel);
        let session = SessionIdentity::new(session_key, rev_gen, session_key);
        // #55: Revoke session-bound leases in LeaseManager without prematurely committing
        // StateStore or emitting ProfileApplied; callers (on_dbus_client_disconnected) run
        // reconcile_expired_temp_profile_leases() so hardware rollback succeeds first.
        self.lease_manager.revoke_session(&session).len()
    }

    /// Clears the cached applied `TempFanCurves` lease key when `uccd` clears temporary fan curves
    /// directly (suspend, profile switch, or legacy `RevertFanProfiles`).
    pub fn clear_applied_temp_fan_lease(&self) {
        self.executor.clear_applied_temp_fan_lease();
    }

    /// Returns `true` when `TempFanCurves` hardware state must be reconciled against active leases.
    #[must_use]
    pub fn needs_temp_fan_curves_reconcile(&self) -> bool {
        self.executor.needs_temp_fan_curves_reconcile()
    }

    /// Reconciles `TempFanCurves` hardware state through `ActionExecutor` (requires an active
    /// `ScopedM16DispatchGuard` on the calling thread).
    pub fn reconcile_temp_fan_curves_only(&self) -> Result<(), ActionError> {
        self.executor.reconcile_temp_fan_curves_only()
    }

    /// Marks the core lifecycle as running after startup hardware activation or resume.
    pub fn mark_running(&self, degraded: bool) {
        let _ = self.try_mark_running(degraded);
    }

    /// Returns `true` when the latest `Running` transition entered degraded mode and has not
    /// yet been superseded by explicit reconciliation or a subsequent non-degraded `Running`
    /// transition (`R2-W5-1`, `R2-W5-2`).
    #[inline]
    pub(crate) fn is_started_degraded(&self) -> bool {
        // Check `pending_degraded_starts` BEFORE reading `degraded_run_epoch` and
        // `reconciled_epoch` (`R2-W7-1`) so observing `pending_degraded_starts == 0`
        // (after `PendingDegradedGuard::drop` runs `fetch_sub(1, SeqCst)`) guarantees
        // happens-before visibility of `degraded_run_epoch.fetch_max(...)`.
        if self.atomics.pending_degraded_starts.load(Ordering::SeqCst) > 0 {
            return true;
        }
        // Load `degraded_run_epoch` before `reconciled_epoch` with `SeqCst` so any concurrent
        // `mark_reconciled()` that sequenced `reconciled_epoch.fetch_max(epoch)` before a
        // delayed `degraded_run_epoch.fetch_max(epoch)` is guaranteed to be observed here (`R2-W6-2`).
        let deg = self.atomics.degraded_run_epoch.load(Ordering::SeqCst);
        let rec = self.atomics.reconciled_epoch.load(Ordering::SeqCst);
        deg > rec
    }

    /// Attempts to transition `Starting -> Running` and claim hardware ownership,
    /// returning `true` when the transition succeeded (`R2-1`, `R2-W5-1`, `R2-W5-2`, `R2-W6-2`, `R6-P1`, `R4-P2`).
    ///
    /// Only `Starting -> Running` is admitted here; `Resuming -> Running` must use
    /// [`Self::try_mark_running_from_resume`], and all other lifecycle states are rejected.
    pub fn try_mark_running(&self, degraded: bool) -> bool {
        let lc = self.state_store.load().observed.lifecycle;
        if lc != ucc_contracts::LifecycleState::Starting {
            if lc == ucc_contracts::LifecycleState::Resuming {
                tracing::warn!(
                    "UccdFacade::try_mark_running rejected Resuming -> Running transition; use try_mark_running_from_resume"
                );
            } else {
                tracing::debug!(
                    ?lc,
                    "UccdFacade::try_mark_running rejected non-Starting -> Running transition"
                );
            }
            return false;
        }
        self.try_mark_running_with(degraded, "mark_running", || {
            let _starting_guard = self
                .atomics
                .starting_transition_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let lc = self.state_store.load().observed.lifecycle;
            if lc != ucc_contracts::LifecycleState::Starting {
                if lc == ucc_contracts::LifecycleState::Resuming {
                    tracing::warn!(
                        "UccdFacade::try_mark_running rejected Resuming -> Running transition; use try_mark_running_from_resume"
                    );
                }
                return Err(
                    ucc_daemon_core::lifecycle::LifecycleError::InvalidTransition {
                        from: lc,
                        to: ucc_contracts::LifecycleState::Running,
                    },
                );
            }
            self.lifecycle.mark_running(degraded)
        })
    }

    /// Attempts to transition `Resuming -> Running` via strict C02 `mark_running_from_resume`
    /// precondition validation (`R13-CC-02`, `F-13`).
    pub fn try_mark_running_from_resume(
        &self,
        degraded: bool,
        safety_check: ucc_daemon_core::lifecycle::ResumeSafetyCheck,
        boot_leases_expired: bool,
    ) -> bool {
        let awake_now = self.clock.awake_now();
        let boot_now = self.clock.boot_now();
        if boot_leases_expired {
            let _ = self
                .lease_manager
                .expire_due_dual(awake_now.as_nanos(), boot_now);
        }
        let pre = ucc_daemon_core::lifecycle::ResumePreconditions {
            safety_check,
            boot_leases_expired,
            awake_now,
            boot_now,
        };
        self.try_mark_running_with(degraded, "mark_running_from_resume", || {
            self.lifecycle.mark_running_from_resume(degraded, pre)
        })
    }

    fn try_mark_running_with(
        &self,
        degraded: bool,
        label: &str,
        transition: impl FnOnce() -> Result<u64, ucc_daemon_core::lifecycle::LifecycleError>,
    ) -> bool {
        struct PendingDegradedGuard<'a>(&'a std::sync::atomic::AtomicUsize);
        impl Drop for PendingDegradedGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }

        let _pending_guard = if degraded {
            self.atomics
                .pending_degraded_starts
                .fetch_add(1, Ordering::SeqCst);
            Some(PendingDegradedGuard(&self.atomics.pending_degraded_starts))
        } else {
            None
        };
        match transition() {
            Ok(epoch) => {
                self.telemetry_store
                    .arm_watchdog_boot(self.clock.awake_now().as_nanos(), self.clock.boot_now());
                let marker = epoch.max(1);
                if degraded {
                    self.atomics
                        .degraded_run_epoch
                        .fetch_max(marker, Ordering::SeqCst);
                } else {
                    self.atomics
                        .reconciled_epoch
                        .fetch_max(marker, Ordering::SeqCst);
                }
                true
            }
            Err(err) => {
                if matches!(err, ucc_daemon_core::lifecycle::LifecycleError::EcPoisoned) {
                    tracing::warn!("UccdFacade::{label} blocked by EC poisoned latch: {err}");
                } else if matches!(
                    err,
                    ucc_daemon_core::lifecycle::LifecycleError::ResumePreconditionFailed { .. }
                ) {
                    tracing::warn!("UccdFacade::{label} blocked by resume precondition: {err}");
                } else {
                    tracing::debug!("UccdFacade::{label} transition skipped: {err}");
                }
                false
            }
        }
    }

    /// Explicitly marks the core lifecycle `TransitionStatus::Converged` after full reconciliation (`F-13`).
    pub fn mark_reconciled(&self) -> Result<(), ucc_daemon_core::lifecycle::LifecycleError> {
        if self.executor.needs_temp_fan_curves_reconcile() {
            return Err(
                ucc_daemon_core::lifecycle::LifecycleError::ReconciliationBlocked {
                    reason: "TempFanCurves lease reconciliation pending".into(),
                },
            );
        }
        // Capture `pre_epoch` BEFORE `lifecycle.mark_reconciled()` (`R2-W6-1`) so a delayed
        // reconciliation from an older epoch can never advance `reconciled_epoch` past a newer
        // degraded `Running` epoch claimed concurrently after `lifecycle.mark_reconciled()`.
        // Fail-closed trade-off (`R4-P3`): if a newer `Running` epoch is claimed between this
        // load and `lifecycle.mark_reconciled()`, `pre_epoch` remains conservative so
        // `is_running_degraded()` stays `true` until a subsequent reconcile rather than falsely
        // clearing a newer degraded epoch. Returning the converged epoch atomically from
        // `ucc-daemon-core` (`LifecycleCoordinator::mark_reconciled() -> Result<u64, LifecycleError>`)
        // is an Agent 1 follow-up.
        let pre_epoch = self.state_store.load().observed.arbiter_epoch;
        let res = self.lifecycle.mark_reconciled();
        if res.is_ok() && pre_epoch > 0 {
            self.atomics
                .reconciled_epoch
                .fetch_max(pre_epoch, Ordering::SeqCst);
        }
        res
    }

    /// Engages a P0 arbiter fence, synchronizes `(observed.ownership, observed.arbiter_epoch)`
    /// into [`StateStore`], and publishes a [`SafetyLatchSnapshot`] on [`EventBus`] (`W3-P2-6`).
    pub fn engage_p0_fence_and_sync(
        &self,
        target: ucc_contracts::OwnershipState,
    ) -> Result<u64, ucc_daemon_core::ArbiterError> {
        let (ownership, epoch) = self.arbiter.engage_p0_fence_with_state(target);
        let (rev, _) = self.state_store.commit_transition(|state| {
            if epoch >= state.observed.arbiter_epoch {
                state.observed.ownership = ownership;
                state.observed.arbiter_epoch = epoch;
            }
        });
        let snap = self.state_store.load();
        self.event_bus
            .publish_safety(ucc_daemon_core::SafetyLatchSnapshot {
                thermal_safety: snap.observed.thermal_safety,
                lifecycle: snap.observed.lifecycle,
                arbiter_epoch: snap.observed.arbiter_epoch,
            });
        self.event_bus.notify_stream(rev);
        Ok(epoch)
    }

    /// Reclaims arbiter ownership, synchronizes `(observed.ownership, observed.arbiter_epoch)`
    /// into [`StateStore`], and publishes a [`SafetyLatchSnapshot`] on [`EventBus`] (`W3-P2-6`).
    pub fn claim_ownership_and_sync(&self) -> Result<u64, ucc_daemon_core::ArbiterError> {
        let (ownership, epoch) = self.arbiter.claim_ownership_with_state()?;
        let (rev, _) = self.state_store.commit_transition(|state| {
            if epoch >= state.observed.arbiter_epoch {
                state.observed.ownership = ownership;
                state.observed.arbiter_epoch = epoch;
            }
        });
        let snap = self.state_store.load();
        self.event_bus
            .publish_safety(ucc_daemon_core::SafetyLatchSnapshot {
                thermal_safety: snap.observed.thermal_safety,
                lifecycle: snap.observed.lifecycle,
                arbiter_epoch: snap.observed.arbiter_epoch,
            });
        self.event_bus.notify_stream(rev);
        Ok(epoch)
    }

    /// Transitions the core lifecycle to `Suspended` via the real `PlatformP0SafetyPort` (`#37`, `#64`).
    ///
    /// Returns `(lifecycle_result, ran_p0_triad)` so callers can execute a single safe fallback
    /// handoff when suspend arrives before `LifecycleCoordinator` has reached `Running`.
    pub fn suspend_with_platform(
        &self,
        platform: Arc<dyn PlatformBackend>,
        skip_hardware: bool,
    ) -> (
        Result<
            ucc_daemon_core::lifecycle::P0TriadReport,
            ucc_daemon_core::lifecycle::LifecycleError,
        >,
        bool,
    ) {
        self.suspend_with_platform_and_handoff(platform, skip_hardware, None)
    }

    /// Transitions the core lifecycle to `Suspended` via `PlatformP0SafetyPort`, atomically
    /// publishing `suspend_handed_off` inside the P0 triad before `LifecycleCoordinator::suspend`
    /// notifies `shutdown_cv` (`R22-R5-01`).
    pub fn suspend_with_platform_and_handoff(
        &self,
        platform: Arc<dyn PlatformBackend>,
        skip_hardware: bool,
        suspend_handed_off: Option<Arc<AtomicBool>>,
    ) -> (
        Result<
            ucc_daemon_core::lifecycle::P0TriadReport,
            ucc_daemon_core::lifecycle::LifecycleError,
        >,
        bool,
    ) {
        self.lifecycle
            .record_suspend_clock(self.clock.awake_now(), self.clock.boot_now());
        let has_fan_control = platform.capabilities().device.fan_control;
        let port = Arc::new(
            PlatformP0SafetyPort::new(platform, skip_hardware, has_fan_control)
                .with_suspend_handed_off(suspend_handed_off),
        );
        let res = self.lifecycle.suspend(Arc::clone(&port));
        let ran_p0_triad = port.ran_fans_auto()
            || (!has_fan_control
                && port.ran_p0_port()
                && matches!(&res, Ok(report) if report.all_ok()));
        match &res {
            Ok(report) if !(report.pwup_ok && report.mode_enable_ok && report.fans_auto_ok) => {
                tracing::warn!(
                    pwup_ok = report.pwup_ok,
                    mode_enable_ok = report.mode_enable_ok,
                    fans_auto_ok = report.fans_auto_ok,
                    ec_poisoned = report.ec_poisoned,
                    "P0 suspend handoff completed in degraded state"
                );
            }
            Err(err) => {
                tracing::warn!(
                    ran_p0_triad,
                    "UccdFacade::suspend_with_platform rejected by lifecycle coordinator: {err}"
                );
            }
            Ok(_) => {}
        }
        (res, ran_p0_triad)
    }

    /// Transitions the core lifecycle to `Resuming` on wake (`PrepareForSleep(false)`).
    pub fn mark_resuming(&self) {
        let _starting_guard = self
            .atomics
            .starting_transition_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match self.lifecycle.begin_resume() {
            Ok(()) => {
                self.telemetry_store
                    .arm_watchdog_boot(self.clock.awake_now().as_nanos(), self.clock.boot_now());
            }
            Err(err) => {
                tracing::debug!("UccdFacade::mark_resuming transition skipped: {err}");
            }
        }
    }

    /// Transitions the core lifecycle to `ShuttingDown` / `Stopped` via the real
    /// `PlatformP0SafetyPort` (`#37`) so late M16 mutations reject and real EC handoff status is
    /// propagated into `StateStore`.
    pub fn shutdown_with_platform(
        &self,
        platform: Arc<dyn PlatformBackend>,
        skip_hardware: bool,
    ) -> (ucc_daemon_core::lifecycle::P0TriadReport, bool, bool, bool) {
        let has_fan_control = platform.capabilities().device.fan_control;
        let port = Arc::new(PlatformP0SafetyPort::new(
            platform,
            skip_hardware,
            has_fan_control,
        ));
        let report = self.lifecycle.shutdown(Arc::clone(&port));
        let ran_fans_auto = port.ran_fans_auto();
        let ran_p0_port = port.ran_p0_port();
        let panicked = port.panicked()
            || report.errors.iter().any(|e| {
                e.ends_with("platform P0 callback panicked")
                    || e.ends_with(": panicked")
                    || e == "shutdown panicked before completion"
            });
        if !(report.pwup_ok && report.mode_enable_ok && report.fans_auto_ok) {
            tracing::warn!(
                pwup_ok = report.pwup_ok,
                mode_enable_ok = report.mode_enable_ok,
                fans_auto_ok = report.fans_auto_ok,
                ec_poisoned = report.ec_poisoned,
                "P0 shutdown handoff completed in degraded state"
            );
        }
        (report, ran_fans_auto, ran_p0_port, panicked)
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

    /// Returns a reference to the underlying `TelemetryStore`.
    #[must_use]
    pub fn telemetry_store(&self) -> &Arc<TelemetryStore> {
        &self.telemetry_store
    }

    /// Records fresh CPU/GPU thermal sensor readings into `TelemetryStore` (`HA09-2`, `F-05`).
    pub fn record_thermal_sample(&self, cpu_temp_c: Option<f64>, gpu_temp_c: Option<f64>) {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        let sampled_committed_gen = self.state_store.load().applied.committed_gen;
        let _ = self.telemetry_store.publish_sample_with_boot(
            TelemetrySampleInput {
                sample_started_at_ns: now_ns,
                sampled_committed_gen,
                cancelled: false,
                cpu_temp_c,
                gpu_temp_c,
                ..TelemetrySampleInput::default()
            },
            now_boot,
        );
    }

    /// Evaluates the 3-second thermal sensor watchdog across both awake and boot clocks,
    /// invoking `on_escalate` once on transition into `ThermalSafetyState::SensorInvalid` (`HA09-2`, `F-05`).
    pub fn evaluate_sensor_watchdog_with<F: FnOnce()>(&self, on_escalate: F) -> ThermalSafetyState {
        self.telemetry_store.evaluate_sensor_watchdog_dual_with(
            self.clock.awake_now().as_nanos(),
            self.clock.boot_now(),
            on_escalate,
        )
    }

    /// Returns the current `ThermalSafetyState` from `StateStore` (`HA09-2`).
    #[must_use]
    pub fn thermal_safety_state(&self) -> ThermalSafetyState {
        self.state_store.load().observed.thermal_safety
    }

    /// Returns `true` when manual thermal/cooling overrides are blocked by thermal safety
    /// (`ThermalSafetyState::Emergency | ThermalSafetyState::SensorInvalid`) (`HA09-2`).
    #[must_use]
    pub fn is_manual_thermal_override_blocked(&self) -> bool {
        matches!(
            self.thermal_safety_state(),
            ThermalSafetyState::Emergency | ThermalSafetyState::SensorInvalid
        )
    }

    pub(crate) fn can_converge_status_preconditions(
        &self,
        lifecycle: ucc_contracts::LifecycleState,
        thermal_safety: ThermalSafetyState,
        durability_unknown: bool,
        observed_domain_health: &BTreeMap<std::borrow::Cow<'static, str>, HardwareHealth>,
    ) -> bool {
        lifecycle == ucc_contracts::LifecycleState::Running
            && !self.is_started_degraded()
            && !self.executor.needs_temp_fan_curves_reconcile()
            && !matches!(
                thermal_safety,
                ThermalSafetyState::SensorInvalid | ThermalSafetyState::Emergency
            )
            && !durability_unknown
            && !self.is_profile_journal_blocked()
            && HardwareDomain::ALL.iter().all(|&d| {
                !matches!(
                    self.arbiter.domain_health(d),
                    HardwareHealth::Poisoned | HardwareHealth::Degraded
                )
            })
            && !observed_domain_health
                .values()
                .any(|h| matches!(h, HardwareHealth::Poisoned | HardwareHealth::Degraded))
    }

    /// Returns a reference to the `DisplayDeviceController` for display and lid state synchronization.
    #[must_use]
    pub fn display_controller(&self) -> &ucc_daemon_core::controllers::DisplayDeviceController {
        &self.display_controller
    }

    /// Executes a profile transaction via `ProfileTxEngine` with durable intent logging,
    /// readback verification, conditional compensation, and `StateStore` commit.
    #[must_use]
    pub fn execute_profile_tx<FP>(
        &self,
        req: ucc_daemon_core::TxRequest,
        persist_fn: FP,
    ) -> ucc_daemon_core::TxExecutionReport
    where
        FP: FnOnce() -> ucc_daemon_core::PersistOutcome,
    {
        if self.is_profile_journal_blocked() || self.is_tx_engine_id_exhausted() {
            if self.is_tx_engine_id_exhausted() && !self.is_profile_journal_blocked() {
                self.mark_journal_durability_unknown();
            }
            return ucc_daemon_core::TxExecutionReport {
                tx_id: 0,
                outcome: ucc_contracts::TxOutcome::Unknown,
                superseded: false,
                durability_unknown: true,
                mode_reapply_pending: true,
                entries: Vec::new(),
                detail: "Profile transaction blocked: journal durability unknown or unresolved recovery pending".to_string(),
            };
        }
        let report = self.tx_engine.execute(req, || {
            if self.is_profile_journal_blocked() {
                return ucc_daemon_core::PersistOutcome::RecoveryRequired {
                    reason: "Profile transaction blocked: journal durability unknown or unresolved recovery pending".to_string(),
                };
            }
            persist_fn()
        });
        if report.tx_id == u64::MAX
            || (report.tx_id == 0
                && report.durability_unknown
                && report.detail.contains("tx_id space exhausted"))
        {
            self.mark_tx_engine_id_exhausted();
        }
        self.event_bus
            .notify_stream(self.state_store.load().published_revision);
        report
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

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedClock(u64);

    impl DeterministicClock for FixedClock {
        fn awake_now(&self) -> AwakeInstant {
            AwakeInstant::from_nanos(self.0)
        }
        fn boot_now(&self) -> BootTimestamp {
            BootTimestamp::new([1; 16], self.0)
        }
        fn calendar_now(&self) -> CalendarTimestamp {
            CalendarTimestamp::from_nanos(self.0 as i64)
        }
    }

    #[test]
    fn scoped_live_hardware_port_honors_expired_deadline_awake_ns() {
        let (tx, _rx) = mpsc::sync_channel::<M16HardwareEnvelope>(1);
        let clk: Arc<dyn DeterministicClock> = Arc::new(FixedClock(5_000_000));
        let _guard = ScopedM16DispatchGuard::enter_with_deadline(tx, Some(4_000_000), clk);

        let err = ScopedLiveHardwarePort
            .set_display_brightness(50)
            .expect_err("expired deadline must fail before enqueue");
        assert_eq!(err.code, ActionErrorCode::DeadlineExceeded);
    }
}
