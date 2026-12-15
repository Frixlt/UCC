// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows Service Control Manager (SCM) lifecycle wrapper for `uccd` (`M15.1`, `ADR-06`).
//!
//! Provides a cross-platform testable SCM state machine ([`ServiceLifecycle`],
//! [`WindowsServiceConfig`], [`ServiceState`], [`ServiceControl`], [`ServiceStatusReporter`],
//! [`MockServiceStatusReporter`]) and real `#[cfg(windows)]` FFI bindings against `advapi32`
//! (`StartServiceCtrlDispatcherW`, `RegisterServiceCtrlHandlerExW`, `SetServiceStatus`).

use crate::backend::LiveUccdBackend;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use ucc_dbus::{NamedPipeError, NamedPipeServer, NamedPipeTransport, ServerStats, UccdBackend};

/// Canonical Windows Service name registered with SCM.
pub const WINDOWS_SERVICE_NAME: &str = "uccd";

/// Human-readable display name shown in Windows Services (`services.msc`).
pub const WINDOWS_SERVICE_DISPLAY_NAME: &str = "UCC Daemon (ucc-rusted)";

/// Default startup wait hint reported to SCM during `StartPending` (milliseconds).
pub const DEFAULT_STARTUP_HINT_MS: u32 = 5_000;

/// Default shutdown wait hint reported to SCM during `StopPending` (milliseconds).
pub const DEFAULT_SHUTDOWN_HINT_MS: u32 = 5_000;

/// Win32 `SERVICE_ACCEPT_STOP` bitflag.
pub const SERVICE_ACCEPT_STOP: u32 = 0x0000_0001;
/// Win32 `SERVICE_ACCEPT_SHUTDOWN` bitflag.
pub const SERVICE_ACCEPT_SHUTDOWN: u32 = 0x0000_0004;
/// Win32 `SERVICE_ACCEPT_POWEREVENT` bitflag.
pub const SERVICE_ACCEPT_POWEREVENT: u32 = 0x0000_0040;

/// Win32 `ERROR_FAILED_SERVICE_CONTROLLER_CONNECT` returned by `StartServiceCtrlDispatcherW`
/// when the binary is launched interactively from a console rather than by Windows SCM.
pub const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: u32 = 1063;

/// Configuration for registering and running `uccd` as a Windows Service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsServiceConfig {
    pub service_name: String,
    pub display_name: String,
    pub startup_wait_hint_ms: u32,
    pub shutdown_wait_hint_ms: u32,
    pub accepts_power_events: bool,
}

impl Default for WindowsServiceConfig {
    fn default() -> Self {
        Self {
            service_name: WINDOWS_SERVICE_NAME.to_string(),
            display_name: WINDOWS_SERVICE_DISPLAY_NAME.to_string(),
            startup_wait_hint_ms: DEFAULT_STARTUP_HINT_MS,
            shutdown_wait_hint_ms: DEFAULT_SHUTDOWN_HINT_MS,
            accepts_power_events: true,
        }
    }
}

/// Windows SCM service lifecycle states matching Win32 `SERVICE_*` constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServiceState {
    Stopped = 1,
    StartPending = 2,
    StopPending = 3,
    Running = 4,
}

impl ServiceState {
    /// Returns the corresponding Win32 `SERVICE_*` status code.
    pub const fn win32_code(self) -> u32 {
        self as u32
    }
}

/// Power management event subtype delivered via `SERVICE_CONTROL_POWEREVENT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerEventKind {
    Suspend,
    ResumeSuspend,
    ResumeAutomatic,
    PowerStatusChange,
    Other(u32),
}

impl PowerEventKind {
    /// Maps a Win32 `PBT_*` event code to [`PowerEventKind`].
    pub const fn from_win32_event_type(event_type: u32) -> Self {
        match event_type {
            0x0004 => Self::Suspend,
            0x0007 => Self::ResumeSuspend,
            0x000A => Self::PowerStatusChange,
            0x0012 => Self::ResumeAutomatic,
            other => Self::Other(other),
        }
    }
}

/// Control codes delivered by the Windows Service Control Manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServiceControl {
    Stop,
    Interrogate,
    Shutdown,
    PowerEvent(PowerEventKind),
    Unknown(u32),
}

impl ServiceControl {
    /// Decodes a raw Win32 `SERVICE_CONTROL_*` code and optional `event_type`.
    pub const fn from_win32(control_code: u32, event_type: u32) -> Self {
        match control_code {
            1 => Self::Stop,
            4 => Self::Interrogate,
            5 => Self::Shutdown,
            13 => Self::PowerEvent(PowerEventKind::from_win32_event_type(event_type)),
            other => Self::Unknown(other),
        }
    }
}

/// Snapshot of status fields reported to SCM via `SetServiceStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceStatusReport {
    pub state: ServiceState,
    pub checkpoint: u32,
    pub wait_hint_ms: u32,
    pub win32_exit_code: u32,
    pub accepted_controls: u32,
}

/// Errors produced by Windows Service lifecycle management or SCM FFI calls.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ServiceError {
    #[error("invalid service state transition from {from:?} to {to:?}")]
    InvalidTransition {
        from: ServiceState,
        to: ServiceState,
    },
    #[error("service status reporter failed: {0}")]
    ReporterFailed(String),
    #[error("service control {control:?} rejected in state {state:?}")]
    ControlRejected {
        state: ServiceState,
        control: ServiceControl,
    },
    #[error("Windows SCM error (code {code}): {message}")]
    ScmError { code: u32, message: String },
}

/// Sink for reporting [`ServiceStatusReport`] transitions to Windows SCM (or a mock in tests).
pub trait ServiceStatusReporter: Send + Sync {
    fn report_status(&self, status: &ServiceStatusReport) -> Result<(), ServiceError>;
}

/// In-memory mock [`ServiceStatusReporter`] for cross-platform lifecycle testing.
#[derive(Debug, Default)]
pub struct MockServiceStatusReporter {
    history: Mutex<Vec<ServiceStatusReport>>,
    fail_next: AtomicBool,
}

impl MockServiceStatusReporter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures whether the next `report_status` call should fail with
    /// [`ServiceError::ReporterFailed`].
    pub fn set_fail_next(&self, fail: bool) {
        self.fail_next.store(fail, Ordering::SeqCst);
    }

    /// Returns a cloned snapshot of all status reports received so far.
    pub fn history(&self) -> Vec<ServiceStatusReport> {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the most recently reported [`ServiceState`], if any.
    pub fn last_state(&self) -> Option<ServiceState> {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last()
            .map(|r| r.state)
    }
}

impl ServiceStatusReporter for MockServiceStatusReporter {
    fn report_status(&self, status: &ServiceStatusReport) -> Result<(), ServiceError> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(ServiceError::ReporterFailed(
                "injected mock SCM status failure".to_string(),
            ));
        }
        let mut hist = self.history.lock().unwrap_or_else(|e| e.into_inner());
        hist.push(*status);
        Ok(())
    }
}

enum PendingSleepTask {
    Suspend { epoch: u64 },
    Resume { epoch: u64 },
}

#[derive(Default)]
struct PendingPowerState {
    sleep: Option<PendingSleepTask>,
    power_status_changed: bool,
    closed: bool,
    completed_suspend_epoch: u64,
}

type PowerEventQueue = Arc<(std::sync::Mutex<PendingPowerState>, std::sync::Condvar)>;

struct PowerEventDispatcher {
    backend: Arc<LiveUccdBackend>,
    queue: PowerEventQueue,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for PowerEventDispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PowerEventDispatcher")
            .field("worker_active", &self.worker.is_some())
            .finish()
    }
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

impl PowerEventDispatcher {
    fn new(backend: Arc<LiveUccdBackend>) -> Self {
        let queue = Arc::new((
            std::sync::Mutex::new(PendingPowerState::default()),
            std::sync::Condvar::new(),
        ));
        let worker_queue = Arc::clone(&queue);
        let worker_backend = Arc::clone(&backend);
        let worker = std::thread::Builder::new()
            .name("uccd-win-power".to_string())
            .spawn(move || {
                const PERIODIC_TICK_INTERVAL: std::time::Duration =
                    std::time::Duration::from_secs(1);
                const POWER_FALLBACK_TICKS: u32 = 3;
                let (lock, cvar) = &*worker_queue;
                let mut next_tick = worker_backend.clock.now() + PERIODIC_TICK_INTERVAL;
                let mut ticks_since_power_reconcile: u32 = 0;
                loop {
                    let (sleep_task, power_changed, periodic_tick) = {
                        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut now = worker_backend.clock.now();
                        while !state.closed
                            && state.sleep.is_none()
                            && !state.power_status_changed
                            && now < next_tick
                        {
                            let wait_dur = next_tick.saturating_duration_since(now);
                            let (guard, _) = cvar
                                .wait_timeout(state, wait_dur)
                                .unwrap_or_else(|e| e.into_inner());
                            state = guard;
                            now = worker_backend.clock.now();
                        }
                        if state.closed {
                            break;
                        }
                        let sleep_task = state.sleep.take();
                        let power_changed = std::mem::take(&mut state.power_status_changed);
                        let periodic_tick = now >= next_tick;
                        if periodic_tick {
                            next_tick = (next_tick + PERIODIC_TICK_INTERVAL)
                                .max(now + PERIODIC_TICK_INTERVAL);
                        }
                        if sleep_task.is_none() && !power_changed && !periodic_tick {
                            continue;
                        }
                        (sleep_task, power_changed, periodic_tick)
                    };
                    let suspend_epoch = match &sleep_task {
                        Some(PendingSleepTask::Suspend { epoch }) => Some(*epoch),
                        _ => None,
                    };
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if let Some(task) = sleep_task {
                            match task {
                                PendingSleepTask::Suspend { epoch } => {
                                    if let Some(_g) = worker_backend.enter_worker_hw_op() {
                                        worker_backend.on_system_suspend_epoch(epoch);
                                    }
                                }
                                PendingSleepTask::Resume { epoch } => {
                                    if let Some(_g) = worker_backend.enter_worker_hw_op() {
                                        worker_backend.on_system_resume_epoch(epoch);
                                    }
                                }
                            }
                        }
                        if power_changed && worker_backend.was_hardware_activated() {
                            ticks_since_power_reconcile = 0;
                            worker_backend.notify_power_event();
                            if !worker_backend.is_shutting_down()
                                && !worker_backend.cooler_suspending.load(Ordering::SeqCst)
                            {
                                if let Some(_g) = worker_backend.enter_worker_hw_op() {
                                    worker_backend.invalidate_power_supply_cache();
                                    worker_backend.reconcile_power_state(false);
                                    worker_backend.reconcile_expired_temp_profile_leases();
                                }
                            }
                        }
                        if periodic_tick
                            && worker_backend.was_hardware_activated()
                            && !worker_backend.is_shutting_down()
                            && !worker_backend.cooler_suspending.load(Ordering::SeqCst)
                        {
                            ticks_since_power_reconcile =
                                ticks_since_power_reconcile.saturating_add(1);
                            let run_power_fallback = !power_changed
                                && ticks_since_power_reconcile >= POWER_FALLBACK_TICKS;
                            if run_power_fallback {
                                ticks_since_power_reconcile = 0;
                            }
                            if let Some(_g) = worker_backend.enter_worker_hw_op() {
                                if run_power_fallback {
                                    worker_backend.invalidate_power_supply_cache();
                                    worker_backend.reconcile_power_state(false);
                                }
                                worker_backend.reconcile_expired_temp_profile_leases();
                                let _ = worker_backend.tick_fans_once();
                                poll_windows_telemetry_tick(&worker_backend);
                            }
                        }
                    }));
                    if let Some(epoch) = suspend_epoch {
                        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if epoch > state.completed_suspend_epoch {
                            state.completed_suspend_epoch = epoch;
                        }
                        cvar.notify_all();
                    }
                    if let Err(payload) = res {
                        tracing::error!(
                            "Windows SCM power event worker caught panic: {}",
                            panic_payload_message(payload.as_ref())
                        );
                    }
                }
            })
            .map_err(|err| {
                tracing::error!(
                    worker = "uccd-win-power",
                    error = %err,
                    "Failed to spawn Windows SCM power event worker"
                );
            })
            .ok();
        Self {
            backend,
            queue,
            worker,
        }
    }

    fn dispatch(&self, kind: PowerEventKind) -> Option<u64> {
        if self.worker.is_none() {
            tracing::warn!("Windows SCM power event worker unavailable; dropping event");
            return None;
        }
        let (lock, cvar) = &*self.queue;
        match kind {
            PowerEventKind::Suspend => {
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                if state.closed {
                    return None;
                }
                let epoch = self.backend.begin_sleep_epoch();
                self.backend.mark_suspending_immediate();
                state.sleep = Some(PendingSleepTask::Suspend { epoch });
                cvar.notify_all();
                Some(epoch)
            }
            PowerEventKind::ResumeAutomatic | PowerEventKind::ResumeSuspend => {
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                if state.closed {
                    return None;
                }
                let epoch = self.backend.begin_sleep_epoch();
                if let Some(PendingSleepTask::Suspend { epoch: superseded }) = state.sleep {
                    state.completed_suspend_epoch = state.completed_suspend_epoch.max(superseded);
                }
                state.sleep = Some(PendingSleepTask::Resume { epoch });
                cvar.notify_all();
                None
            }
            PowerEventKind::PowerStatusChange => {
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                if !state.closed {
                    state.power_status_changed = true;
                    cvar.notify_all();
                }
                None
            }
            PowerEventKind::Other(_) => None,
        }
    }

    #[cfg(windows)]
    fn suspend_wait_handles(&self) -> (PowerEventQueue, Arc<LiveUccdBackend>) {
        (Arc::clone(&self.queue), Arc::clone(&self.backend))
    }

    #[cfg(windows)]
    fn wait_for_suspend_epoch(
        queue: &(std::sync::Mutex<PendingPowerState>, std::sync::Condvar),
        backend: &LiveUccdBackend,
        epoch: u64,
        timeout: std::time::Duration,
    ) {
        let (lock, cvar) = queue;
        let deadline = backend.clock.now() + timeout;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !state.closed
            && state.completed_suspend_epoch < epoch
            && backend.sleep_epoch.load(Ordering::SeqCst) <= epoch
        {
            let now = backend.clock.now();
            if now >= deadline {
                tracing::warn!(
                    epoch,
                    timeout_ms = timeout.as_millis() as u64,
                    "Timed out waiting for Windows suspend P0 EC handoff before returning to SCM"
                );
                break;
            }
            let wait_dur = deadline.saturating_duration_since(now);
            let (guard, wait_res) = cvar
                .wait_timeout(state, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if wait_res.timed_out()
                && !state.closed
                && state.completed_suspend_epoch < epoch
                && backend.sleep_epoch.load(Ordering::SeqCst) <= epoch
            {
                tracing::warn!(
                    epoch,
                    timeout_ms = timeout.as_millis() as u64,
                    "Timed out waiting for Windows suspend P0 EC handoff before returning to SCM"
                );
                break;
            }
        }
    }
}

impl Drop for PowerEventDispatcher {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.queue;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let deadline = self.backend.clock.now() + std::time::Duration::from_secs(1);
            crate::backend::join_thread_with_deadline(
                "uccd-win-power",
                handle,
                deadline,
                self.backend.clock.as_ref(),
            );
        }
    }
}

/// Deterministic Windows Service Control Manager lifecycle state machine.
///
/// Enforces valid SCM transitions:
/// `Stopped -> StartPending -> Running -> StopPending -> Stopped`
/// (with `StartPending -> StopPending -> Stopped` or `StartPending -> Stopped` allowed on
/// startup abort/failure).
#[derive(Debug)]
pub struct ServiceLifecycle<R: ServiceStatusReporter> {
    config: WindowsServiceConfig,
    state: ServiceState,
    checkpoint: u32,
    last_win32_exit_code: u32,
    stop_requested: Arc<AtomicBool>,
    power_events: Vec<PowerEventKind>,
    power_dispatcher: Option<PowerEventDispatcher>,
    #[cfg(windows)]
    pending_suspend_epoch: Option<u64>,
    reporter: R,
}

impl<R: ServiceStatusReporter> ServiceLifecycle<R> {
    /// Creates a new lifecycle controller starting in [`ServiceState::Stopped`].
    pub fn new(config: WindowsServiceConfig, reporter: R) -> Self {
        Self {
            config,
            state: ServiceState::Stopped,
            checkpoint: 0,
            last_win32_exit_code: 0,
            stop_requested: Arc::new(AtomicBool::new(false)),
            power_events: Vec::new(),
            power_dispatcher: None,
            #[cfg(windows)]
            pending_suspend_epoch: None,
            reporter,
        }
    }

    /// Attaches a [`LiveUccdBackend`] so `SERVICE_CONTROL_POWEREVENT` controls are
    /// synchronously fenced on suspend and forwarded to a bounded worker thread (`R3-2`).
    pub fn attach_backend(&mut self, backend: Arc<LiveUccdBackend>) {
        self.power_dispatcher = Some(PowerEventDispatcher::new(backend));
    }

    fn take_power_dispatcher(&mut self) -> Option<PowerEventDispatcher> {
        self.power_dispatcher.take()
    }

    fn begin_bound_backend_shutdown(&self) {
        if let Some(dispatcher) = self.power_dispatcher.as_ref() {
            dispatcher.backend.begin_shutdown();
        }
    }

    /// Detaches any bound [`LiveUccdBackend`] and joins the bounded power-event worker.
    pub fn detach_backend(&mut self) {
        drop(self.take_power_dispatcher());
    }

    /// Returns the current [`ServiceState`].
    pub const fn state(&self) -> ServiceState {
        self.state
    }

    /// Returns the active [`WindowsServiceConfig`].
    pub fn config(&self) -> &WindowsServiceConfig {
        &self.config
    }

    /// Returns a shared cooperative stop flag that becomes `true` on `Stop` / `Shutdown`.
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop_requested)
    }

    /// Returns `true` once a stop or system shutdown control has been received.
    pub fn is_stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    /// Returns power events observed via `SERVICE_CONTROL_POWEREVENT`.
    pub fn power_events(&self) -> &[PowerEventKind] {
        &self.power_events
    }

    /// Returns a reference to the underlying [`ServiceStatusReporter`].
    pub fn reporter(&self) -> &R {
        &self.reporter
    }

    /// Returns the Win32 `dwControlsAccepted` mask for the given state.
    pub const fn accepted_controls_for_state(&self, state: ServiceState) -> u32 {
        match state {
            ServiceState::Running => {
                let mut mask = SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN;
                if self.config.accepts_power_events {
                    mask |= SERVICE_ACCEPT_POWEREVENT;
                }
                mask
            }
            ServiceState::Stopped | ServiceState::StartPending | ServiceState::StopPending => 0,
        }
    }

    /// Transitions `Stopped -> StartPending` and reports initial startup checkpoint `1`.
    pub fn begin_start(&mut self) -> Result<(), ServiceError> {
        if self.state != ServiceState::Stopped {
            return Err(ServiceError::InvalidTransition {
                from: self.state,
                to: ServiceState::StartPending,
            });
        }
        let report = ServiceStatusReport {
            state: ServiceState::StartPending,
            checkpoint: 1,
            wait_hint_ms: self.config.startup_wait_hint_ms,
            win32_exit_code: 0,
            accepted_controls: self.accepted_controls_for_state(ServiceState::StartPending),
        };
        self.reporter.report_status(&report)?;
        self.state = ServiceState::StartPending;
        self.checkpoint = 1;
        self.last_win32_exit_code = 0;
        self.stop_requested.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Increments the startup progress checkpoint while in [`ServiceState::StartPending`].
    pub fn advance_start_checkpoint(&mut self) -> Result<u32, ServiceError> {
        if self.state != ServiceState::StartPending {
            return Err(ServiceError::InvalidTransition {
                from: self.state,
                to: ServiceState::StartPending,
            });
        }
        let next_checkpoint = self.checkpoint.saturating_add(1);
        let report = ServiceStatusReport {
            state: ServiceState::StartPending,
            checkpoint: next_checkpoint,
            wait_hint_ms: self.config.startup_wait_hint_ms,
            win32_exit_code: 0,
            accepted_controls: 0,
        };
        self.reporter.report_status(&report)?;
        self.checkpoint = next_checkpoint;
        Ok(next_checkpoint)
    }

    /// Transitions `StartPending -> Running` and advertises accepted SCM controls.
    pub fn mark_running(&mut self) -> Result<(), ServiceError> {
        if self.state != ServiceState::StartPending {
            return Err(ServiceError::InvalidTransition {
                from: self.state,
                to: ServiceState::Running,
            });
        }
        let report = ServiceStatusReport {
            state: ServiceState::Running,
            checkpoint: 0,
            wait_hint_ms: 0,
            win32_exit_code: 0,
            accepted_controls: self.accepted_controls_for_state(ServiceState::Running),
        };
        self.reporter.report_status(&report)?;
        self.state = ServiceState::Running;
        self.checkpoint = 0;
        Ok(())
    }

    /// Transitions `Running | StartPending -> StopPending` and sets the stop flag.
    pub fn begin_stop(&mut self) -> Result<(), ServiceError> {
        if !matches!(
            self.state,
            ServiceState::Running | ServiceState::StartPending
        ) {
            return Err(ServiceError::InvalidTransition {
                from: self.state,
                to: ServiceState::StopPending,
            });
        }
        let report = ServiceStatusReport {
            state: ServiceState::StopPending,
            checkpoint: 1,
            wait_hint_ms: self.config.shutdown_wait_hint_ms,
            win32_exit_code: 0,
            accepted_controls: 0,
        };
        self.stop_requested.store(true, Ordering::SeqCst);
        self.begin_bound_backend_shutdown();
        self.reporter.report_status(&report)?;
        self.state = ServiceState::StopPending;
        self.checkpoint = 1;
        Ok(())
    }

    /// Transitions `StopPending | StartPending -> Stopped` with the given Win32 exit code.
    pub fn mark_stopped(&mut self, win32_exit_code: u32) -> Result<(), ServiceError> {
        if !matches!(
            self.state,
            ServiceState::StopPending | ServiceState::StartPending
        ) {
            return Err(ServiceError::InvalidTransition {
                from: self.state,
                to: ServiceState::Stopped,
            });
        }
        let report = ServiceStatusReport {
            state: ServiceState::Stopped,
            checkpoint: 0,
            wait_hint_ms: 0,
            win32_exit_code,
            accepted_controls: 0,
        };
        self.reporter.report_status(&report)?;
        self.state = ServiceState::Stopped;
        self.checkpoint = 0;
        self.last_win32_exit_code = win32_exit_code;
        Ok(())
    }

    /// Best-effort fallback used on process exit if `begin_stop()` failed transiently
    /// so Windows SCM still receives `SERVICE_STOPPED`.
    #[cfg(windows)]
    fn force_mark_stopped(&mut self, win32_exit_code: u32) -> Result<(), ServiceError> {
        let report = ServiceStatusReport {
            state: ServiceState::Stopped,
            checkpoint: 0,
            wait_hint_ms: 0,
            win32_exit_code,
            accepted_controls: 0,
        };
        self.reporter.report_status(&report)?;
        self.state = ServiceState::Stopped;
        self.checkpoint = 0;
        self.last_win32_exit_code = win32_exit_code;
        Ok(())
    }

    /// Handles an incoming [`ServiceControl`] notification from SCM.
    pub fn handle_control(
        &mut self,
        control: ServiceControl,
    ) -> Result<ServiceState, ServiceError> {
        match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                match self.state {
                    ServiceState::Running | ServiceState::StartPending => {
                        self.begin_stop()?;
                    }
                    ServiceState::StopPending | ServiceState::Stopped => {
                        self.stop_requested.store(true, Ordering::SeqCst);
                        self.begin_bound_backend_shutdown();
                    }
                }
                Ok(self.state)
            }
            ServiceControl::Interrogate => {
                let wait_hint_ms = match self.state {
                    ServiceState::StartPending => self.config.startup_wait_hint_ms,
                    ServiceState::StopPending => self.config.shutdown_wait_hint_ms,
                    ServiceState::Running | ServiceState::Stopped => 0,
                };
                let report = ServiceStatusReport {
                    state: self.state,
                    checkpoint: self.checkpoint,
                    wait_hint_ms,
                    win32_exit_code: if self.state == ServiceState::Stopped {
                        self.last_win32_exit_code
                    } else {
                        0
                    },
                    accepted_controls: self.accepted_controls_for_state(self.state),
                };
                self.reporter.report_status(&report)?;
                Ok(self.state)
            }
            ServiceControl::PowerEvent(kind) => {
                if self.config.accepts_power_events {
                    const MAX_RECORDED_POWER_EVENTS: usize = 256;
                    if self.power_events.len() >= MAX_RECORDED_POWER_EVENTS {
                        self.power_events.remove(0);
                    }
                    self.power_events.push(kind);
                    if let Some(ref dispatcher) = self.power_dispatcher {
                        let dispatched_epoch = dispatcher.dispatch(kind);
                        #[cfg(windows)]
                        if let Some(ep) = dispatched_epoch {
                            self.pending_suspend_epoch = Some(ep);
                        }
                        #[cfg(not(windows))]
                        let _ = dispatched_epoch;
                    }
                }
                Ok(self.state)
            }
            ServiceControl::Unknown(_) => Err(ServiceError::ControlRejected {
                state: self.state,
                control,
            }),
        }
    }

    #[cfg(windows)]
    fn take_pending_suspend_wait(
        &mut self,
    ) -> Option<(PowerEventQueue, Arc<LiveUccdBackend>, u64)> {
        let epoch = self.pending_suspend_epoch.take()?;
        let dispatcher = self.power_dispatcher.as_ref()?;
        let (queue, backend) = dispatcher.suspend_wait_handles();
        Some((queue, backend, epoch))
    }
}

/// Returns `true` when `err` indicates the process was started interactively rather than by SCM.
pub const fn is_not_started_by_scm_error(err: &ServiceError) -> bool {
    matches!(
        err,
        ServiceError::ScmError {
            code: ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
            ..
        }
    )
}

struct BackendShutdownGuard<'a> {
    backend: &'a LiveUccdBackend,
}

impl Drop for BackendShutdownGuard<'_> {
    fn drop(&mut self) {
        self.backend.begin_shutdown();
        if !self.backend.was_hardware_activated() {
            return;
        }
        let deadline = self.backend.clock.now() + std::time::Duration::from_millis(1500);
        if !self.backend.wait_in_flight_hw_ops_until(deadline) {
            self.backend.mark_shutdown_wait_expired();
            tracing::warn!(
                "Windows service backend shutdown timed out waiting for in-flight hardware ops; running emergency EC handoff"
            );
            if let Err(err) = self.backend.emergency_ec_handoff_checked() {
                tracing::error!(
                    error = %err,
                    "Windows service emergency EC handoff reported P0 hardware handoff failure"
                );
            }
        } else if let Err(err) = self.backend.shutdown_checked() {
            tracing::error!(
                error = %err,
                "Windows service backend shutdown reported P0 hardware handoff failure"
            );
        }
    }
}

/// Activates hardware on `backend`, serves `server` until its shutdown flag is set or its
/// transport drains, and guarantees `backend.shutdown()` on exit (normal, error, or panic).
///
/// Per-client disconnect cleanup (`UccdBackend::on_client_disconnected`) is enforced by
/// [`NamedPipeServer::run_until_shutdown`] on EOF, error, timeout, or shutdown.
pub fn run_named_pipe_server_lifecycle<T: NamedPipeTransport>(
    server: &NamedPipeServer<T>,
    backend: &LiveUccdBackend,
) -> Result<ServerStats, NamedPipeError> {
    run_named_pipe_server_lifecycle_with_readiness(server, backend, || {})
}

/// Runs one periodic telemetry poll on Windows (matching the Unix `uccd-worker-tel`
/// loop in `orchestrator.rs`), updating `latest_telemetry`, monitor `history`, lazy
/// NVML attach / cTGP reapply, and facade thermal samples (`R15-R2-01`).
fn poll_windows_telemetry_tick(backend: &LiveUccdBackend) {
    if !backend.get_sensor_data_collection_status() || backend.is_telemetry_poll_blocked() {
        return;
    }
    let snap = backend.poll_telemetry_once();
    if backend.is_telemetry_poll_blocked() {
        return;
    }
    let cpu_temp = snap.cpu.temp_c;
    let igpu_temp = snap
        .igpu
        .as_ref()
        .and_then(|g| g.temp_c)
        .filter(|t| t.is_finite());
    let dgpu_temp = snap
        .dgpu
        .as_ref()
        .and_then(|g| g.temp_c)
        .filter(|t| t.is_finite());
    let gpu_temp = match (igpu_temp, dgpu_temp) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    if cpu_temp.is_some() || gpu_temp.is_some() {
        backend.facade().record_thermal_sample(cpu_temp, gpu_temp);
    }
}

struct PeriodicWorkerStopGuard {
    stop: Arc<(Mutex<bool>, std::sync::Condvar)>,
    backend: Arc<LiveUccdBackend>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for PeriodicWorkerStopGuard {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.stop;
            let mut closed = lock.lock().unwrap_or_else(|e| e.into_inner());
            *closed = true;
            cvar.notify_all();
        }
        self.backend.begin_shutdown();
        if let Some(handle) = self.worker.take() {
            let deadline = self.backend.clock.now() + std::time::Duration::from_secs(2);
            crate::backend::join_thread_with_deadline(
                "uccd-win-periodic",
                handle,
                deadline,
                self.backend.clock.as_ref(),
            );
        }
    }
}

fn spawn_periodic_worker(backend: Arc<LiveUccdBackend>) -> PeriodicWorkerStopGuard {
    let stop = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let worker_stop = Arc::clone(&stop);
    let worker_backend = Arc::clone(&backend);
    let worker = std::thread::Builder::new()
        .name("uccd-win-periodic".to_string())
        .spawn(move || {
            const PERIODIC_TICK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
            const POWER_FALLBACK_TICKS: u32 = 3;
            let (lock, cvar) = &*worker_stop;
            let mut next_tick = worker_backend.clock.now() + PERIODIC_TICK_INTERVAL;
            let mut ticks_since_power_reconcile: u32 = 0;
            loop {
                {
                    let mut closed = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let mut now = worker_backend.clock.now();
                    while !*closed && now < next_tick {
                        let wait_dur = next_tick.saturating_duration_since(now);
                        let (guard, _) = cvar
                            .wait_timeout(closed, wait_dur)
                            .unwrap_or_else(|e| e.into_inner());
                        closed = guard;
                        now = worker_backend.clock.now();
                    }
                    if *closed {
                        break;
                    }
                    next_tick =
                        (next_tick + PERIODIC_TICK_INTERVAL).max(now + PERIODIC_TICK_INTERVAL);
                }
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if worker_backend.was_hardware_activated()
                        && !worker_backend.is_shutting_down()
                        && !worker_backend.cooler_suspending.load(Ordering::SeqCst)
                    {
                        ticks_since_power_reconcile = ticks_since_power_reconcile.saturating_add(1);
                        let run_power_fallback =
                            ticks_since_power_reconcile >= POWER_FALLBACK_TICKS;
                        if run_power_fallback {
                            ticks_since_power_reconcile = 0;
                        }
                        if let Some(_g) = worker_backend.enter_worker_hw_op() {
                            if run_power_fallback {
                                worker_backend.invalidate_power_supply_cache();
                                worker_backend.reconcile_power_state(false);
                            }
                            worker_backend.reconcile_expired_temp_profile_leases();
                            let _ = worker_backend.tick_fans_once();
                            poll_windows_telemetry_tick(&worker_backend);
                        }
                    }
                }));
                if let Err(payload) = res {
                    tracing::error!(
                        "Windows periodic worker caught panic: {}",
                        panic_payload_message(payload.as_ref())
                    );
                }
            }
        })
        .map_err(|err| {
            tracing::error!(
                worker = "uccd-win-periodic",
                error = %err,
                "Failed to spawn Windows periodic worker"
            );
        })
        .ok();
    PeriodicWorkerStopGuard {
        stop,
        backend,
        worker,
    }
}

/// Activates hardware on `backend`, invokes `on_ready` once initialization has completed,
/// optionally spawns `uccd-win-periodic` after hardware activation, serves `server` until
/// its shutdown flag is set or its transport drains, and guarantees `backend.shutdown()` on
/// exit (normal, error, or panic) (`R4-1`, `R7-R9-02`).
fn run_named_pipe_server_body_with_readiness<T, F>(
    server: &NamedPipeServer<T>,
    backend: &LiveUccdBackend,
    periodic_backend: Option<Arc<LiveUccdBackend>>,
    on_ready: F,
) -> Result<ServerStats, NamedPipeError>
where
    T: NamedPipeTransport,
    F: FnOnce(),
{
    match server.prepare_listener() {
        Ok(()) => {}
        Err(NamedPipeError::Shutdown) => return Ok(ServerStats::default()),
        Err(err) => return Err(err),
    }
    if server.is_shutdown() {
        return Ok(ServerStats::default());
    }
    backend.activate_hardware();
    if server.is_shutdown() {
        return Ok(ServerStats::default());
    }
    on_ready();
    if server.is_shutdown() {
        return Ok(ServerStats::default());
    }
    let _periodic_guard = periodic_backend.map(spawn_periodic_worker);
    server.run_until_shutdown()
}

pub fn run_named_pipe_server_lifecycle_with_readiness<T, F>(
    server: &NamedPipeServer<T>,
    backend: &LiveUccdBackend,
    on_ready: F,
) -> Result<ServerStats, NamedPipeError>
where
    T: NamedPipeTransport,
    F: FnOnce(),
{
    let _shutdown_guard = BackendShutdownGuard { backend };
    if server.is_shutdown() {
        return Ok(ServerStats::default());
    }
    run_named_pipe_server_body_with_readiness(server, backend, None, on_ready)
}

/// Variant of [`run_named_pipe_server_lifecycle_with_readiness`] accepting `Arc<LiveUccdBackend>`
/// that runs a non-scoped periodic maintenance worker (`uccd-win-periodic`) for console mode
/// (`A2-R9-01`, `A2-R9-02`, `R7-R9-02`).
///
/// Shutdown ordering on exit (normal, error, or panic):
/// 1. Signal the worker stop flag and wake its condvar.
/// 2. Call `backend.begin_shutdown()` before waiting on the worker thread so in-flight hardware
///    operations abort and EC fan handoff is guaranteed.
/// 3. Join `uccd-win-periodic` with a bounded 2-second deadline (`join_thread_with_deadline`),
///    followed by [`BackendShutdownGuard`] completing hardware handoff.
pub fn run_named_pipe_server_lifecycle_arc_with_readiness<T, F>(
    server: &NamedPipeServer<T>,
    backend: Arc<LiveUccdBackend>,
    on_ready: F,
) -> Result<ServerStats, NamedPipeError>
where
    T: NamedPipeTransport,
    F: FnOnce(),
{
    let _shutdown_guard = BackendShutdownGuard {
        backend: backend.as_ref(),
    };
    if server.is_shutdown() {
        return Ok(ServerStats::default());
    }
    run_named_pipe_server_body_with_readiness(
        server,
        backend.as_ref(),
        Some(Arc::clone(&backend)),
        on_ready,
    )
}

/// Variant of [`run_named_pipe_server_lifecycle_with_readiness`] that binds the active
/// Windows SCM power-event dispatcher *inside* the [`BackendShutdownGuard`] scope so
/// `begin_shutdown()` fences `uccd-win-power` before it is detached and joined, and
/// before `shutdown_checked()` executes (`R3-1`, `R5-R9-01`).
#[cfg(windows)]
pub fn run_named_pipe_server_lifecycle_with_power_binding<T, F>(
    server: &NamedPipeServer<T>,
    backend: Arc<LiveUccdBackend>,
    on_ready: F,
) -> Result<ServerStats, NamedPipeError>
where
    T: NamedPipeTransport,
    F: FnOnce(),
{
    let _shutdown_guard = BackendShutdownGuard {
        backend: backend.as_ref(),
    };
    let _power_binding = bind_active_service_backend(Arc::clone(&backend));
    if server.is_shutdown() {
        return Ok(ServerStats::default());
    }
    run_named_pipe_server_body_with_readiness(server, backend.as_ref(), None, on_ready)
}

/// Drives a [`ServiceLifecycle`] through `Stopped -> StartPending -> Running -> StopPending -> Stopped`
/// while serving `transport` with `backend` via [`NamedPipeServer`].
///
/// Cross-platform lifecycle routing helper used to verify SCM transitions, Named Pipe JSON-RPC
/// dispatch, client EOF disconnect cleanup, and `backend.shutdown()` without requiring Win32 APIs.
pub fn run_service_lifecycle_with_pipe<R, T>(
    lifecycle: &mut ServiceLifecycle<R>,
    transport: T,
    backend: Arc<LiveUccdBackend>,
) -> Result<Result<ServerStats, NamedPipeError>, ServiceError>
where
    R: ServiceStatusReporter,
    T: NamedPipeTransport,
{
    lifecycle.begin_start()?;
    let stop_flag = lifecycle.stop_flag();
    if stop_flag.load(Ordering::SeqCst) {
        if backend.was_hardware_activated() {
            backend.shutdown();
        } else {
            backend.begin_shutdown();
        }
        lifecycle.mark_stopped(0)?;
        return Ok(Ok(ServerStats::default()));
    }

    let mut ready_err: Option<ServiceError> = None;
    let serve_res = {
        // Drop order: `detach_guard` (`begin_shutdown`, then stops and joins `uccd-win-power`)
        // runs BEFORE `_shutdown_guard` (`begin_shutdown` -> `wait_in_flight_hw_ops_until` -> `shutdown_checked`).
        struct LifecycleDetachGuard<'a, R: ServiceStatusReporter> {
            lifecycle: &'a mut ServiceLifecycle<R>,
            backend: Arc<LiveUccdBackend>,
        }
        impl<R: ServiceStatusReporter> Drop for LifecycleDetachGuard<'_, R> {
            fn drop(&mut self) {
                self.backend.begin_shutdown();
                self.lifecycle.detach_backend();
            }
        }

        let _shutdown_guard = BackendShutdownGuard {
            backend: backend.as_ref(),
        };
        lifecycle.attach_backend(Arc::clone(&backend));
        let detach_guard = LifecycleDetachGuard {
            lifecycle,
            backend: Arc::clone(&backend),
        };
        let server = NamedPipeServer::with_shutdown_flag(
            transport,
            Arc::clone(&backend) as Arc<dyn UccdBackend>,
            Arc::clone(&stop_flag),
        );
        run_named_pipe_server_body_with_readiness(&server, backend.as_ref(), None, || {
            if let Err(err) = detach_guard.lifecycle.mark_running() {
                stop_flag.store(true, Ordering::SeqCst);
                ready_err = Some(err);
            }
        })
    };
    if let Some(err) = ready_err {
        let _ = lifecycle.mark_stopped(1);
        return Err(err);
    }
    let exit_code = u32::from(serve_res.is_err());

    if lifecycle.state() == ServiceState::Running {
        lifecycle.begin_stop()?;
    }
    lifecycle.mark_stopped(exit_code)?;
    Ok(serve_res)
}

#[cfg(windows)]
mod win32_scm {
    use super::*;
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::OnceLock;

    use std::sync::atomic::AtomicUsize;

    const SERVICE_WIN32_OWN_PROCESS: u32 = 0x0000_0010;
    const NO_ERROR: u32 = 0;
    const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
    const ERROR_SERVICE_ALREADY_RUNNING: u32 = 1056;
    const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;

    type ServiceMainFn = extern "system" fn(u32, *mut *mut u16);
    type HandlerExFn = extern "system" fn(u32, u32, *mut c_void, *mut c_void) -> u32;

    #[allow(dead_code)]
    #[repr(C)]
    struct ServiceTableEntryW {
        lp_service_name: *const u16,
        lp_service_proc: Option<ServiceMainFn>,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct Win32ServiceStatus {
        dw_service_type: u32,
        dw_current_state: u32,
        dw_controls_accepted: u32,
        dw_win32_exit_code: u32,
        dw_service_specific_exit_code: u32,
        dw_check_point: u32,
        dw_wait_hint: u32,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn StartServiceCtrlDispatcherW(lp_service_start_table: *const ServiceTableEntryW) -> i32;
        fn RegisterServiceCtrlHandlerExW(
            lp_service_name: *const u16,
            lp_handler_proc: HandlerExFn,
            lp_context: *mut c_void,
        ) -> *mut c_void;
        fn SetServiceStatus(
            h_service_status: *mut c_void,
            lp_service_status: *const Win32ServiceStatus,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLastError() -> u32;
    }

    fn encode_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    /// Real Win32 [`ServiceStatusReporter`] backed by `advapi32::SetServiceStatus`
    /// with a late-bound atomic handle so `slot.lifecycle` can be published before
    /// `RegisterServiceCtrlHandlerExW` returns.
    #[derive(Debug, Clone)]
    pub struct Win32ServiceStatusReporter {
        status_handle: Arc<AtomicUsize>,
    }

    impl Win32ServiceStatusReporter {
        fn new_unbound() -> Self {
            Self {
                status_handle: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn bind_raw(&self, handle: *mut c_void) -> bool {
            if handle.is_null() {
                return false;
            }
            self.status_handle.store(handle as usize, Ordering::SeqCst);
            true
        }
    }

    impl ServiceStatusReporter for Win32ServiceStatusReporter {
        fn report_status(&self, status: &ServiceStatusReport) -> Result<(), ServiceError> {
            let raw = self.status_handle.load(Ordering::SeqCst);
            if raw == 0 {
                return Err(ServiceError::ReporterFailed(
                    "SCM service status handle not yet registered".to_string(),
                ));
            }
            let native = Win32ServiceStatus {
                dw_service_type: SERVICE_WIN32_OWN_PROCESS,
                dw_current_state: status.state.win32_code(),
                dw_controls_accepted: status.accepted_controls,
                dw_win32_exit_code: status.win32_exit_code,
                dw_service_specific_exit_code: if status.win32_exit_code
                    == ERROR_SERVICE_SPECIFIC_ERROR
                {
                    1
                } else {
                    0
                },
                dw_check_point: status.checkpoint,
                dw_wait_hint: status.wait_hint_ms,
            };
            // SAFETY: `raw` was obtained from `RegisterServiceCtrlHandlerExW`.
            let ok = unsafe { SetServiceStatus(raw as *mut c_void, &native) };
            if ok == 0 {
                // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                let code = unsafe { GetLastError() };
                return Err(ServiceError::ScmError {
                    code,
                    message: "SetServiceStatus failed".to_string(),
                });
            }
            Ok(())
        }
    }

    type ReadyNotifier = Box<dyn FnOnce() -> Result<(), ServiceError> + Send + 'static>;
    type ServiceRunner = Box<dyn FnOnce(Arc<AtomicBool>, ReadyNotifier) -> u32 + Send + 'static>;

    struct ActiveServiceSlot {
        config: WindowsServiceConfig,
        runner: Option<ServiceRunner>,
        lifecycle: Option<Arc<Mutex<ServiceLifecycle<Win32ServiceStatusReporter>>>>,
    }

    fn active_service_slot() -> &'static Mutex<Option<ActiveServiceSlot>> {
        static SLOT: OnceLock<Mutex<Option<ActiveServiceSlot>>> = OnceLock::new();
        SLOT.get_or_init(|| Mutex::new(None))
    }

    extern "system" fn service_ctrl_handler(
        control: u32,
        event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let parsed = ServiceControl::from_win32(control, event_type);
            let lifecycle = {
                let guard = active_service_slot()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.as_ref().and_then(|s| s.lifecycle.clone())
            };
            let Some(lifecycle) = lifecycle else {
                return ERROR_CALL_NOT_IMPLEMENTED;
            };
            let (res, suspend_wait) = {
                let mut guard = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                let res = match guard.handle_control(parsed) {
                    Ok(_) => NO_ERROR,
                    Err(ServiceError::ControlRejected { .. }) => ERROR_CALL_NOT_IMPLEMENTED,
                    Err(_) => match parsed {
                        ServiceControl::Interrogate => NO_ERROR,
                        ServiceControl::Stop | ServiceControl::Shutdown
                            if guard.is_stop_requested() =>
                        {
                            NO_ERROR
                        }
                        _ => ERROR_CALL_NOT_IMPLEMENTED,
                    },
                };
                let wait = if res == NO_ERROR {
                    guard.take_pending_suspend_wait()
                } else {
                    None
                };
                (res, wait)
            };
            if let Some((queue, backend, epoch)) = suspend_wait {
                PowerEventDispatcher::wait_for_suspend_epoch(
                    &queue,
                    &backend,
                    epoch,
                    std::time::Duration::from_millis(1500),
                );
            }
            res
        }))
        .unwrap_or_else(|payload| {
            tracing::error!(
                "Windows SCM service control handler panicked: {}",
                super::panic_payload_message(payload.as_ref())
            );
            ERROR_CALL_NOT_IMPLEMENTED
        })
    }

    extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let reporter = Win32ServiceStatusReporter::new_unbound();
            let (config, runner, lifecycle) = {
                let mut guard = active_service_slot()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let Some(slot) = guard.as_mut() else {
                    return;
                };
                let cfg = slot.config.clone();
                let run = slot.runner.take();
                let lc = Arc::new(Mutex::new(ServiceLifecycle::new(
                    cfg.clone(),
                    reporter.clone(),
                )));
                // Publish lifecycle BEFORE RegisterServiceCtrlHandlerExW so an immediate
                // SCM control callback never sees `None`.
                slot.lifecycle = Some(Arc::clone(&lc));
                (cfg, run, lc)
            };

            let wide_name = encode_wide(&config.service_name);
            // SAFETY: `wide_name` is a NUL-terminated UTF-16 string, `service_ctrl_handler` matches
            // `LPHANDLER_FUNCTION_EX`, and `lpContext` is NULL.
            let raw_handle = unsafe {
                RegisterServiceCtrlHandlerExW(
                    wide_name.as_ptr(),
                    service_ctrl_handler,
                    ptr::null_mut(),
                )
            };
            if !reporter.bind_raw(raw_handle) {
                return;
            }

            let stop_flag = {
                let mut guard = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_stop_requested() {
                    let _ = guard.force_mark_stopped(0);
                    return;
                }
                if guard.begin_start().is_err() {
                    let _ = guard.force_mark_stopped(1);
                    return;
                }
                guard.stop_flag()
            };

            let lifecycle_for_ready = Arc::clone(&lifecycle);
            let stop_for_ready = Arc::clone(&stop_flag);
            let mark_ready: ReadyNotifier = Box::new(move || {
                let mut guard = lifecycle_for_ready
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if guard.is_stop_requested() {
                    stop_for_ready.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                if guard.state() == ServiceState::StartPending {
                    if let Err(err) = guard.mark_running() {
                        stop_for_ready.store(true, Ordering::SeqCst);
                        return Err(err);
                    }
                }
                Ok(())
            });

            let exit_code = match runner {
                Some(run_fn) => match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_fn(stop_flag, mark_ready)
                })) {
                    Ok(code) => code,
                    Err(payload) => {
                        tracing::error!(
                            "Windows SCM service runner panicked: {}",
                            super::panic_payload_message(payload.as_ref())
                        );
                        1
                    }
                },
                None => 0,
            };

            let remaining_dispatcher = {
                let mut guard = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                guard.take_power_dispatcher()
            };
            drop(remaining_dispatcher);

            let mut guard = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            let stop_failed = (guard.state() == ServiceState::Running
                && guard.begin_stop().is_err())
                || guard.mark_stopped(exit_code).is_err();
            if stop_failed {
                let _ = guard.force_mark_stopped(exit_code);
            }
        })) {
            tracing::error!(
                "Windows SCM service_main panicked: {}",
                super::panic_payload_message(payload.as_ref())
            );
        }
    }

    /// RAII guard that binds a [`LiveUccdBackend`] to the active Windows SCM lifecycle
    /// for `SERVICE_CONTROL_POWEREVENT` dispatch and detaches it cleanly on drop (`R3-2`).
    pub struct ActiveServiceBackendGuard {
        lifecycle: Option<Arc<Mutex<ServiceLifecycle<Win32ServiceStatusReporter>>>>,
        backend: Arc<LiveUccdBackend>,
    }

    impl Drop for ActiveServiceBackendGuard {
        fn drop(&mut self) {
            self.backend.begin_shutdown();
            if let Some(lifecycle) = self.lifecycle.take() {
                let dispatcher = {
                    let mut guard = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                    guard.take_power_dispatcher()
                };
                drop(dispatcher);
            }
        }
    }

    /// Binds `backend` to the active Windows SCM [`ServiceLifecycle`] if running under SCM.
    pub fn bind_active_service_backend(backend: Arc<LiveUccdBackend>) -> ActiveServiceBackendGuard {
        let lifecycle = {
            let guard = active_service_slot()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.as_ref().and_then(|s| s.lifecycle.clone())
        };
        if let Some(ref lc) = lifecycle {
            let mut guard = lc.lock().unwrap_or_else(|e| e.into_inner());
            guard.attach_backend(Arc::clone(&backend));
        }
        ActiveServiceBackendGuard { lifecycle, backend }
    }

    struct ActiveServiceSlotGuard;

    impl Drop for ActiveServiceSlotGuard {
        fn drop(&mut self) {
            let mut guard = active_service_slot()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = None;
        }
    }

    /// Connects the process main thread to the Windows Service Control Manager via
    /// `StartServiceCtrlDispatcherW` and runs `runner` with a cooperative stop flag,
    /// transitioning immediately to `SERVICE_RUNNING` before invoking `runner`.
    pub fn run_windows_service<F>(
        config: WindowsServiceConfig,
        runner: F,
    ) -> Result<(), ServiceError>
    where
        F: FnOnce(Arc<AtomicBool>) -> u32 + Send + 'static,
    {
        run_windows_service_with_readiness(config, move |stop_flag, mark_ready| {
            if mark_ready().is_err() {
                return 1;
            }
            runner(stop_flag)
        })
    }

    /// Connects the process main thread to the Windows Service Control Manager via
    /// `StartServiceCtrlDispatcherW` and runs `runner` with a cooperative stop flag and a
    /// readiness callback that transitions the service from `StartPending` to `Running` only
    /// after transport, backend, and hardware initialization succeed (`R4-1`).
    pub fn run_windows_service_with_readiness<F>(
        config: WindowsServiceConfig,
        runner: F,
    ) -> Result<(), ServiceError>
    where
        F: FnOnce(
                Arc<AtomicBool>,
                Box<dyn FnOnce() -> Result<(), ServiceError> + Send + 'static>,
            ) -> u32
            + Send
            + 'static,
    {
        let wide_name = encode_wide(&config.service_name);
        {
            let mut guard = active_service_slot()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard.is_some() {
                return Err(ServiceError::ScmError {
                    code: ERROR_SERVICE_ALREADY_RUNNING,
                    message: "Windows service dispatcher is already active".to_string(),
                });
            }
            *guard = Some(ActiveServiceSlot {
                config,
                runner: Some(Box::new(runner)),
                lifecycle: None,
            });
        }
        let _slot_guard = ActiveServiceSlotGuard;

        let table = [
            ServiceTableEntryW {
                lp_service_name: wide_name.as_ptr(),
                lp_service_proc: Some(service_main),
            },
            ServiceTableEntryW {
                lp_service_name: ptr::null(),
                lp_service_proc: None,
            },
        ];

        // SAFETY: `table` is null-terminated as required by `StartServiceCtrlDispatcherW`
        // and `wide_name` remains alive until the dispatcher returns.
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        let last_err = if ok == 0 {
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            unsafe { GetLastError() }
        } else {
            0
        };

        drop(_slot_guard);

        if ok == 0 {
            return Err(ServiceError::ScmError {
                code: last_err,
                message: "StartServiceCtrlDispatcherW failed".to_string(),
            });
        }
        Ok(())
    }
}

#[cfg(windows)]
pub use win32_scm::{
    bind_active_service_backend, run_windows_service, run_windows_service_with_readiness,
    ActiveServiceBackendGuard, Win32ServiceStatusReporter,
};

#[cfg(test)]
mod r3_w3_1_tests {
    use super::*;
    use crate::{LidPolicyConfig, UccdDependencies};
    use std::sync::Arc;
    use ucc_config::ConfigManager;
    use ucc_hardware::{
        MockPlatformBackend, MockSysfs, PlatformBackend, PowerDeviceController, TelemetryConfig,
    };
    use ucc_lighting::MockLightingTransport;

    #[test]
    fn r3_w3_1_backend_shutdown_guard_timeout_marks_expired_and_skips_shutdown_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let platform = Arc::new(MockPlatformBackend::uniwill_default());
        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestWinSvcTimeout".into(),
            platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        backend.activate_hardware();

        // Hold both an in-flight worker hardware op guard and `cooler_controller` mutex:
        // if BackendShutdownGuard::drop fell through to `shutdown_checked()` after timing
        // out, it would deadlock on `cooler_controller` instead of returning after
        // `mark_shutdown_wait_expired()` + `emergency_ec_handoff()`.
        let _hw_guard = backend
            .enter_worker_hw_op()
            .expect("worker hw op guard should be acquired before shutdown");
        let _cooler_lock = backend
            .cooler_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        platform.clear_journal();

        {
            let _shutdown_guard = BackendShutdownGuard { backend: &backend };
        }

        assert!(
            backend
                .shutdown_wait_expired
                .load(std::sync::atomic::Ordering::SeqCst),
            "BackendShutdownGuard::drop must mark shutdown_wait_expired on drain timeout"
        );
        let journal = platform.journal();
        assert!(
            journal.contains(&ucc_hardware::PlatformWrite::SetFansAuto),
            "emergency_ec_handoff must still release fans to EC auto: {journal:?}"
        );
    }

    #[test]
    fn r2_p1_startup_suspend_then_resume_clears_suspending_and_activates_hardware() {
        let tmp = tempfile::tempdir().unwrap();
        let platform = Arc::new(MockPlatformBackend::uniwill_default());
        let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
            device_name: "TestWinSvcEarlyResume".into(),
            platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        }));
        assert!(
            !backend.was_hardware_activated(),
            "precondition: backend starts unactivated before startup finishes"
        );

        let dispatcher = PowerEventDispatcher::new(Arc::clone(&backend));
        dispatcher.dispatch(PowerEventKind::Suspend);
        assert!(
            backend.cooler_suspending.load(Ordering::SeqCst),
            "Suspend must fence cooler_suspending immediately"
        );
        let suspend_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < suspend_deadline {
            if platform
                .journal()
                .contains(&ucc_hardware::PlatformWrite::SetFansAuto)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            platform
                .journal()
                .contains(&ucc_hardware::PlatformWrite::SetFansAuto),
            "startup-phase Suspend must run P0 safety handoff"
        );

        dispatcher.dispatch(PowerEventKind::ResumeAutomatic);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if backend.was_hardware_activated()
                && !backend.cooler_suspending.load(Ordering::SeqCst)
                && matches!(
                    backend.facade.arbiter().ownership(),
                    ucc_contracts::OwnershipState::Claimed(_)
                )
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert!(
            !backend.cooler_suspending.load(Ordering::SeqCst),
            "early Resume must clear cooler_suspending even before activate_hardware()"
        );
        assert!(
            backend.was_hardware_activated(),
            "early Resume must complete hardware activation"
        );
        assert!(
            matches!(
                backend.facade.arbiter().ownership(),
                ucc_contracts::OwnershipState::Claimed(_)
            ),
            "early Resume must reclaim arbiter ownership, got {:?}",
            backend.facade.arbiter().ownership()
        );

        backend.begin_shutdown();
        drop(dispatcher);
        backend.shutdown();
    }
}
