// SPDX-License-Identifier: GPL-3.0-or-later
//! Daemon startup, name ownership, client eviction, signals, workers, and shutdown (`M8.1`–`M8.3`).

use crate::backend::{
    join_thread_with_deadline, run_water_cooler_ble_loop, CpuDefaultsSnapshot, DbusSignalEvent,
    DbusWatcherState, LiveUccdBackend,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tracing::{debug, error, warn};
use ucc_dbus::{
    register_uccd_service, Authorizer, UccdBackend, UccdInterface, UccdLegacyInterface, DBUS_PATH,
    DBUS_PATH_ALT,
};
use ucc_hardware::traits::Clock;
use zbus::export::futures_core::Stream;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ShutdownOutcome {
    Pending,
    Completed(Option<CpuDefaultsSnapshot>),
    Failed(String),
}
type ShutdownWaiter = (u64, watch::Receiver<ShutdownOutcome>);
type ShutdownRegistryMap = HashMap<String, Vec<ShutdownWaiter>>;
static NEXT_SHUTDOWN_ID: AtomicU64 = AtomicU64::new(1);
static SUSPEND_TEARDOWN_TIMEOUT_MS: AtomicU64 = AtomicU64::new(4_000);
#[doc(hidden)]
pub fn set_suspend_teardown_timeout_ms_for_test(timeout_ms: u64) -> u64 {
    SUSPEND_TEARDOWN_TIMEOUT_MS.swap(timeout_ms.max(1), Ordering::SeqCst)
}
static IN_FLIGHT_SHUTDOWNS: OnceLock<Mutex<ShutdownRegistryMap>> = OnceLock::new();
fn shutdown_registry() -> &'static Mutex<ShutdownRegistryMap> {
    IN_FLIGHT_SHUTDOWNS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ShutdownHandoffGuard {
    tx: watch::Sender<ShutdownOutcome>,
    settled: bool,
}

impl ShutdownHandoffGuard {
    fn complete(mut self, unrestored_cpu_defaults: Option<CpuDefaultsSnapshot>) {
        self.settled = true;
        let _ = self
            .tx
            .send(ShutdownOutcome::Completed(unrestored_cpu_defaults));
    }

    fn fail(mut self, reason: String) {
        self.settled = true;
        let _ = self.tx.send(ShutdownOutcome::Failed(reason));
    }
}

impl Drop for ShutdownHandoffGuard {
    fn drop(&mut self) {
        if !self.settled {
            let _ = self.tx.send(ShutdownOutcome::Failed(
                "predecessor shutdown thread terminated without acknowledgement".to_string(),
            ));
        }
    }
}

fn run_shutdown_worker_body(
    backend: &LiveUccdBackend,
    drain_deadline: Instant,
    join_deadline: Instant,
    os_workers: Vec<(&'static str, std::thread::JoinHandle<()>)>,
    handoff_guard: ShutdownHandoffGuard,
    context_label: &'static str,
) {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let shutdown_err = if !backend.wait_in_flight_hw_ops_until(drain_deadline) {
            backend.mark_shutdown_wait_expired();
            warn!(
                "Timed out draining in-flight hardware operations during {context_label}; forcing EC handoff"
            );
            backend.emergency_ec_handoff_checked().err()
        } else {
            backend.shutdown_checked().err()
        };
        for (name, handle) in os_workers {
            join_thread_with_deadline(name, handle, join_deadline, backend.clock.as_ref());
        }
        (shutdown_err, backend.take_unrestored_cpu_defaults())
    }));
    match res {
        Ok((None, unrestored_cpu)) => handoff_guard.complete(unrestored_cpu),
        Ok((Some(msg), _)) => {
            error!("Hardware shutdown ({context_label}) reported P0 failure: {msg}");
            handoff_guard.fail(format!("{context_label} failed: {msg}"));
        }
        Err(payload) => {
            let msg = format_panic_payload(payload);
            error!("Hardware shutdown ({context_label}) panicked: {msg}");
            handoff_guard.fail(format!("{context_label} panicked: {msg}"));
        }
    }
}

#[doc(hidden)]
pub fn run_shutdown_handoff_for_test(
    bus_name: &str,
    backend: Arc<LiveUccdBackend>,
    os_workers: Vec<(&'static str, std::thread::JoinHandle<()>)>,
) -> Result<(), String> {
    let handoff_guard = register_in_flight_shutdown(bus_name);
    let deadline = backend.clock.now() + Duration::from_secs(5);
    run_shutdown_worker_body(
        backend.as_ref(),
        deadline,
        deadline,
        os_workers,
        handoff_guard,
        "predecessor cleanup",
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build test runtime: {e}"))?;
    rt.block_on(wait_for_predecessor_shutdown(bus_name))
        .map(|_| ())
}

#[doc(hidden)]
pub fn clear_shutdown_registry_for_test(bus_name: &str) {
    let mut map = shutdown_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.remove(bus_name);
}

fn register_in_flight_shutdown(bus_name: &str) -> ShutdownHandoffGuard {
    let id = NEXT_SHUTDOWN_ID.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = watch::channel(ShutdownOutcome::Pending);
    let mut map = shutdown_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(bus_name.to_string()).or_default();
    entry.retain(|(_, r)| !matches!(*r.borrow(), ShutdownOutcome::Completed(None)));
    entry.push((id, rx));
    ShutdownHandoffGuard { tx, settled: false }
}

async fn wait_for_predecessor_shutdown(
    bus_name: &str,
) -> Result<Option<CpuDefaultsSnapshot>, String> {
    let mut first_error: Option<String> = None;
    let mut inherited_cpu_defaults: Option<CpuDefaultsSnapshot> = None;
    let mut seen_ids = std::collections::HashSet::<u64>::new();
    loop {
        let pending: Vec<(u64, watch::Receiver<ShutdownOutcome>)> = {
            let mut map = shutdown_registry()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get_mut(bus_name) else {
                return match first_error {
                    Some(err) => Err(err),
                    None => Ok(inherited_cpu_defaults),
                };
            };
            if entry.is_empty() {
                map.remove(bus_name);
                return match first_error {
                    Some(err) => Err(err),
                    None => Ok(inherited_cpu_defaults),
                };
            }
            let unseen: Vec<(u64, watch::Receiver<ShutdownOutcome>)> = entry
                .iter()
                .filter(|(id, _)| !seen_ids.contains(id))
                .cloned()
                .collect();
            if unseen.is_empty() {
                return match first_error {
                    Some(err) => Err(err),
                    None => Ok(inherited_cpu_defaults),
                };
            }
            unseen
        };

        let mut finished_ids = Vec::with_capacity(pending.len());
        for (id, mut rx) in pending {
            seen_ids.insert(id);
            let outcome = {
                let current = rx.borrow().clone();
                match current {
                    ShutdownOutcome::Pending => {
                        match tokio::time::timeout(
                            Duration::from_secs(10),
                            rx.wait_for(|state| !matches!(state, ShutdownOutcome::Pending)),
                        )
                        .await
                        {
                            Ok(Ok(final_state)) => final_state.clone(),
                            Ok(Err(_)) => ShutdownOutcome::Failed(
                                "predecessor shutdown channel closed unexpectedly".to_string(),
                            ),
                            Err(_) => ShutdownOutcome::Failed(
                                "timed out waiting for predecessor shutdown".to_string(),
                            ),
                        }
                    }
                    other => other,
                }
            };
            match outcome {
                ShutdownOutcome::Completed(unrestored) => {
                    if inherited_cpu_defaults.is_none() {
                        inherited_cpu_defaults = unrestored;
                    }
                    finished_ids.push(id);
                }
                ShutdownOutcome::Failed(reason) => {
                    if first_error.is_none() {
                        first_error = Some(reason);
                    }
                    // Keep failed predecessor IDs latched in `shutdown_registry` so subsequent
                    // `start_on_connection` attempts cannot bypass the fail-closed barrier (`R2-UCCD-04`).
                }
                ShutdownOutcome::Pending => {}
            }
        }

        let mut map = shutdown_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(bus_name) {
            entry.retain(|(id, _)| !finished_ids.contains(id));
            if entry.is_empty() {
                map.remove(bus_name);
            }
        }
    }
}

use ucc_dbus::format_panic_payload;

const MAX_DETACHED_BLOCKING_THREADS: usize = 32;
static ACTIVE_DETACHED_BLOCKING_THREADS: AtomicUsize = AtomicUsize::new(0);
static SIG_RESYNC_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static DISC_REC_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static LID_SEED_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static LID_HW_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct DetachedThreadPermit;

impl DetachedThreadPermit {
    fn try_acquire() -> Option<Self> {
        let mut current = ACTIVE_DETACHED_BLOCKING_THREADS.load(Ordering::Acquire);
        loop {
            if current >= MAX_DETACHED_BLOCKING_THREADS {
                return None;
            }
            match ACTIVE_DETACHED_BLOCKING_THREADS.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(next) => current = next,
            }
        }
    }
}

impl Drop for DetachedThreadPermit {
    fn drop(&mut self) {
        ACTIVE_DETACHED_BLOCKING_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

struct InFlightFlagGuard(&'static AtomicBool);

impl InFlightFlagGuard {
    fn try_acquire(flag: &'static AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(flag))
    }
}

impl Drop for InFlightFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

async fn spawn_detached_blocking_inner<F, T>(
    thread_name: &'static str,
    in_flight: Option<&'static AtomicBool>,
    f: F,
) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let flag_guard =
        match in_flight {
            Some(flag) => Some(InFlightFlagGuard::try_acquire(flag).ok_or_else(|| {
                format!("{thread_name} already in flight; skipping duplicate spawn")
            })?),
            None => None,
        };
    let permit = DetachedThreadPermit::try_acquire()
        .ok_or_else(|| format!("{thread_name} skipped: detached blocking thread cap reached"))?;
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<T, String>>();
    let handle = std::thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let _flag_guard = flag_guard;
            let _permit = permit;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                .map_err(format_panic_payload);
            let _ = tx.send(outcome);
        })
        .map_err(|err| format!("Failed spawning {thread_name}: {err}"))?;
    match rx.await {
        Ok(res) => {
            let _ = handle.join();
            res
        }
        Err(_) => Err(format!("{thread_name} channel closed unexpectedly")),
    }
}

/// Runs a blocking hardware/I/O closure on a dedicated OS thread (instead of
/// `tokio::task::spawn_blocking`) so `tokio::runtime::Runtime::drop` is never stalled by wedged
/// kernel I/O. Joins the OS thread when `rx.await` completes normally; if the caller's future is
/// cancelled or times out, the thread is left detached to bound shutdown latency (`R8-P3-2`),
/// bounded by [`MAX_DETACHED_BLOCKING_THREADS`] (`R8-P2-3`).
pub async fn run_detached_blocking_value<F, T>(thread_name: &'static str, f: F) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    spawn_detached_blocking_inner(thread_name, None, f).await
}

async fn run_detached_blocking_value_guarded<F, T>(
    thread_name: &'static str,
    in_flight: &'static AtomicBool,
    f: F,
) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    spawn_detached_blocking_inner(thread_name, Some(in_flight), f).await
}

pub(crate) async fn run_detached_blocking<F>(thread_name: &'static str, f: F) -> Result<(), String>
where
    F: FnOnce() + Send + 'static,
{
    run_detached_blocking_value(thread_name, f).await
}

async fn run_detached_blocking_guarded<F>(
    thread_name: &'static str,
    in_flight: &'static AtomicBool,
    f: F,
) -> Result<(), String>
where
    F: FnOnce() + Send + 'static,
{
    run_detached_blocking_value_guarded(thread_name, in_flight, f).await
}

fn startup_prime_timeout() -> Duration {
    if let Ok(raw) = std::env::var("UCC_PRIME_TIMEOUT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            return Duration::from_millis(ms.clamp(10, 60_000));
        }
    }
    Duration::from_millis(1500)
}

fn startup_activate_timeout() -> Duration {
    if let Ok(raw) = std::env::var("UCC_ACTIVATE_TIMEOUT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            return Duration::from_millis(ms.clamp(20, 120_000));
        }
    }
    Duration::from_millis(10_000)
}

fn spawn_periodic_worker(
    thread_name: &'static str,
    interval: Duration,
    worker_stop: Arc<(Mutex<bool>, Condvar)>,
    backend: Arc<LiveUccdBackend>,
    mut step: impl FnMut(&LiveUccdBackend) + Send + 'static,
) -> Option<(&'static str, std::thread::JoinHandle<()>)> {
    match std::thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let mut next_tick = backend.clock.now() + interval;
            loop {
                {
                    let mut stopped = worker_stop.0.lock().unwrap_or_else(|e| e.into_inner());
                    while !*stopped {
                        let now = backend.clock.now();
                        let Some(remaining) = next_tick.checked_duration_since(now) else {
                            break;
                        };
                        let (guard, wait_res) = worker_stop
                            .1
                            .wait_timeout(stopped, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        stopped = guard;
                        if wait_res.timed_out() {
                            break;
                        }
                    }
                    if *stopped {
                        break;
                    }
                }
                let now = backend.clock.now();
                next_tick = match next_tick.checked_add(interval) {
                    Some(t) if t > now => t,
                    _ => now + interval,
                };
                let Some(_op_guard) = backend.enter_worker_hw_op() else {
                    break;
                };
                if let Err(payload) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| step(&backend)))
                {
                    error!(
                        "Periodic worker '{thread_name}' panicked: {}",
                        format_panic_payload(payload)
                    );
                }
            }
        }) {
        Ok(handle) => Some((thread_name, handle)),
        Err(err) => {
            warn!("Failed to spawn periodic worker '{thread_name}': {err}");
            None
        }
    }
}

/// Coordinates active background workers and D-Bus lifetime for `uccd`.
type WmiActionItem = (&'static str, String, ucc_hardware::UwccWmiEvent);
type WmiActionQueue = Arc<(
    Mutex<(std::collections::VecDeque<WmiActionItem>, bool)>,
    Condvar,
)>;

pub struct DaemonRuntime {
    connection: zbus::Connection,
    bus_name: String,
    backend: Arc<LiveUccdBackend>,
    stop_tx: watch::Sender<bool>,
    worker_stop: Arc<(Mutex<bool>, Condvar)>,
    wmi_action_queue: Option<WmiActionQueue>,
    #[cfg(target_os = "linux")]
    wmi_shutdown_efd: Option<Arc<nix::sys::eventfd::EventFd>>,
    tasks: Vec<JoinHandle<()>>,
    os_workers: Vec<(&'static str, std::thread::JoinHandle<()>)>,
}

async fn unregister_uccd_paths(connection: &zbus::Connection) {
    let server = connection.object_server();
    for path in [DBUS_PATH, DBUS_PATH_ALT] {
        let _ = server
            .remove::<UccdInterface<LiveUccdBackend>, _>(path)
            .await;
        let _ = server
            .remove::<UccdLegacyInterface<LiveUccdBackend>, _>(path)
            .await;
    }
}

async fn dispatch_signal_event(connection: &zbus::Connection, event: &DbusSignalEvent) {
    if matches!(event, DbusSignalEvent::LockSessionsRequested) {
        return;
    }
    let server = connection.object_server();
    for path in [DBUS_PATH, DBUS_PATH_ALT] {
        if let Ok(iface) = server
            .interface::<_, UccdInterface<LiveUccdBackend>>(path)
            .await
        {
            let emitter = iface.signal_emitter();
            let res: zbus::Result<()> = match event {
                DbusSignalEvent::ProfileChanged {
                    profile_id,
                    keyboard_profile_id,
                    fan_profile_id,
                } => {
                    UccdInterface::<LiveUccdBackend>::profile_changed(
                        emitter,
                        profile_id,
                        keyboard_profile_id,
                        fan_profile_id,
                    )
                    .await
                }
                DbusSignalEvent::ModeReapplyPendingChanged { pending } => {
                    UccdInterface::<LiveUccdBackend>::mode_reapply_pending_changed(
                        emitter, *pending,
                    )
                    .await
                }
                DbusSignalEvent::PowerStateChanged { state } => {
                    UccdInterface::<LiveUccdBackend>::power_state_changed(emitter, state).await
                }
                DbusSignalEvent::PowerPolicyChanged { json } => {
                    UccdInterface::<LiveUccdBackend>::power_policy_changed(emitter, json).await
                }
                DbusSignalEvent::PowerDeviceStatusChanged { json } => {
                    UccdInterface::<LiveUccdBackend>::power_device_status_changed(emitter, json)
                        .await
                }
                DbusSignalEvent::LightbarSettingsChanged { json } => {
                    UccdInterface::<LiveUccdBackend>::lightbar_settings_changed(emitter, json).await
                }
                DbusSignalEvent::WaterCoolerStatusChanged { status } => {
                    UccdInterface::<LiveUccdBackend>::water_cooler_status_changed(emitter, status)
                        .await
                }
                DbusSignalEvent::LockSessionsRequested => Ok(()),
            };
            if let Err(err) = res {
                tracing::debug!(error = %err, "Failed emitting primary D-Bus signal");
            }
        }

        if let Ok(iface) = server
            .interface::<_, UccdLegacyInterface<LiveUccdBackend>>(path)
            .await
        {
            let emitter = iface.signal_emitter();
            let res: zbus::Result<()> = match event {
                DbusSignalEvent::ProfileChanged {
                    profile_id,
                    keyboard_profile_id,
                    fan_profile_id,
                } => {
                    UccdLegacyInterface::<LiveUccdBackend>::profile_changed(
                        emitter,
                        profile_id,
                        keyboard_profile_id,
                        fan_profile_id,
                    )
                    .await
                }
                DbusSignalEvent::ModeReapplyPendingChanged { pending } => {
                    UccdLegacyInterface::<LiveUccdBackend>::mode_reapply_pending_changed(
                        emitter, *pending,
                    )
                    .await
                }
                DbusSignalEvent::PowerStateChanged { state } => {
                    UccdLegacyInterface::<LiveUccdBackend>::power_state_changed(emitter, state)
                        .await
                }
                DbusSignalEvent::PowerPolicyChanged { json } => {
                    UccdLegacyInterface::<LiveUccdBackend>::power_policy_changed(emitter, json)
                        .await
                }
                DbusSignalEvent::PowerDeviceStatusChanged { json } => {
                    UccdLegacyInterface::<LiveUccdBackend>::power_device_status_changed(
                        emitter, json,
                    )
                    .await
                }
                DbusSignalEvent::LightbarSettingsChanged { json } => {
                    UccdLegacyInterface::<LiveUccdBackend>::lightbar_settings_changed(emitter, json)
                        .await
                }
                DbusSignalEvent::WaterCoolerStatusChanged { status } => {
                    UccdLegacyInterface::<LiveUccdBackend>::water_cooler_status_changed(
                        emitter, status,
                    )
                    .await
                }
                DbusSignalEvent::LockSessionsRequested => Ok(()),
            };
            if let Err(err) = res {
                tracing::debug!(error = %err, "Failed emitting legacy D-Bus signal");
            }
        }
    }
}

struct EarlyStartupTasksGuard {
    stop_tx: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
    disarmed: bool,
}

impl EarlyStartupTasksGuard {
    fn disarm(&mut self) -> Vec<JoinHandle<()>> {
        self.disarmed = true;
        std::mem::take(&mut self.tasks)
    }
}

impl Drop for EarlyStartupTasksGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = self.stop_tx.send(true);
            for task in self.tasks.drain(..) {
                task.abort();
            }
        }
    }
}

fn spawn_noc_watcher_task(
    noc_conn: zbus::Connection,
    b_noc: Arc<LiveUccdBackend>,
    mut rx_noc_stop: watch::Receiver<bool>,
    mut current_stream: Option<zbus::fdo::NameOwnerChangedStream>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        const INITIAL_BACKOFF: Duration = Duration::from_millis(200);
        const MAX_BACKOFF: Duration = Duration::from_secs(5);
        const NOC_DBUS_RPC_TIMEOUT: Duration = Duration::from_secs(5);
        let mut backoff = INITIAL_BACKOFF;

        loop {
            if let Some(stream) = current_stream.take() {
                let mut noc_stream = std::pin::pin!(stream);
                loop {
                    tokio::select! {
                        biased;
                        _ = rx_noc_stop.changed() => return,
                        maybe_msg = std::future::poll_fn(|cx| noc_stream.as_mut().poll_next(cx)) => {
                            let Some(msg) = maybe_msg else {
                                b_noc.set_dbus_watcher_state(DbusWatcherState::Degraded);
                                warn!(
                                    "NameOwnerChanged watcher stream hit EOF; entering degraded mode and attempting resubscribe"
                                );
                                break;
                            };
                            if let Ok(args) = msg.args() {
                                let name = args.name.as_str();
                                let old_owner = args.old_owner.as_ref().map(|s| s.as_str()).unwrap_or("");
                                let new_owner = args.new_owner.as_ref().map(|s| s.as_str()).unwrap_or("");
                                if name.starts_with(':')
                                    && name == old_owner
                                    && new_owner.is_empty()
                                    && b_noc.record_dbus_client_disconnected(old_owner)
                                {
                                    b_noc.notify_disconnect_reconcile();
                                }
                            }
                        }
                    }
                }
            }

            if *rx_noc_stop.borrow() {
                return;
            }

            let resub_result = tokio::select! {
                biased;
                _ = rx_noc_stop.changed() => return,
                res = async {
                    let dbus_proxy = tokio::time::timeout(
                        NOC_DBUS_RPC_TIMEOUT,
                        zbus::fdo::DBusProxy::new(&noc_conn),
                    )
                    .await
                    .map_err(|_| "DBusProxy::new timed out".to_string())?
                    .map_err(|err| err.to_string())?;
                    let stream = tokio::time::timeout(
                        NOC_DBUS_RPC_TIMEOUT,
                        dbus_proxy.receive_name_owner_changed_with_args(&[(2, "")]),
                    )
                    .await
                    .map_err(|_| {
                        "receive_name_owner_changed_with_args timed out".to_string()
                    })?
                    .map_err(|err| err.to_string())?;
                    Ok::<_, String>((dbus_proxy, stream))
                } => res,
            };

            let mut recovered = false;
            match resub_result {
                Ok((dbus_proxy, new_stream)) => {
                    let owners = b_noc.active_dbus_session_owners();
                    let mut reconcile_ok = true;
                    let mut any_revoked = false;
                    for owner in owners {
                        let Ok(bus_name) = zbus::names::BusName::try_from(owner.as_str()) else {
                            if b_noc.record_dbus_client_disconnected(&owner) {
                                any_revoked = true;
                            }
                            continue;
                        };
                        let has_owner_res = tokio::select! {
                            biased;
                            _ = rx_noc_stop.changed() => return,
                            res = tokio::time::timeout(
                                NOC_DBUS_RPC_TIMEOUT,
                                dbus_proxy.name_has_owner(bus_name),
                            ) => res,
                        };
                        match has_owner_res {
                            Ok(Ok(true)) => {}
                            Ok(Ok(false)) => {
                                if b_noc.record_dbus_client_disconnected(&owner) {
                                    any_revoked = true;
                                }
                            }
                            Ok(Err(err)) => {
                                warn!(
                                    owner = %owner,
                                    error = %err,
                                    "NameHasOwner check failed during NameOwnerChanged watcher recovery"
                                );
                                reconcile_ok = false;
                                break;
                            }
                            Err(_) => {
                                warn!(
                                    owner = %owner,
                                    timeout_secs = NOC_DBUS_RPC_TIMEOUT.as_secs(),
                                    "NameHasOwner check timed out during NameOwnerChanged watcher recovery"
                                );
                                reconcile_ok = false;
                                break;
                            }
                        }
                    }
                    if any_revoked {
                        b_noc.notify_disconnect_reconcile();
                    }
                    if reconcile_ok {
                        b_noc.set_dbus_watcher_state(DbusWatcherState::Healthy);
                        backoff = INITIAL_BACKOFF;
                        current_stream = Some(new_stream);
                        recovered = true;
                    }
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        "Failed to resubscribe to NameOwnerChanged; revoking D-Bus SessionBound leases fail-closed"
                    );
                }
            }

            if !recovered {
                b_noc.set_dbus_watcher_state(DbusWatcherState::Degraded);
                let _ = b_noc.revoke_all_dbus_session_leases_fail_closed();
                tokio::select! {
                    biased;
                    _ = rx_noc_stop.changed() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
            }
        }
    })
}

impl DaemonRuntime {
    /// Starts `LiveUccdBackend` on `connection` obeying `Type=dbus` readiness order (`M8.2`):
    ///
    /// 1. Verify public `bus_name` is unowned (`M8-PROD-01`, no synthetic lock name required).
    /// 2. Prime telemetry/profile/fan snapshots strictly read-only (`prime_read_only`), performing
    ///    ZERO hardware/sysfs/config writes (`M8-PROD-02`).
    /// 3. Export `/com/uniwill/uccd` and `/de/uniwill/uccd` D-Bus objects.
    /// 4. Acquire `bus_name` exclusively (`DoNotQueue`); if lost or denied, unregister and abort
    ///    with ZERO hardware writes.
    /// 5. Await any timed-out predecessor shutdown on `bus_name` (`M8-PROD-03`).
    /// 6. Activate hardware (`activate_hardware`) once exclusive ownership is confirmed.
    /// 7. Spawn signal dispatcher, `NameOwnerChanged` watcher, and optional periodic worker loops.
    pub async fn start_on_connection(
        connection: zbus::Connection,
        bus_name: impl Into<String>,
        backend: Arc<LiveUccdBackend>,
        authorizer: Arc<dyn Authorizer>,
        spawn_workers: bool,
    ) -> zbus::Result<Self> {
        Self::start_on_connection_cancellable(
            connection,
            bus_name,
            backend,
            authorizer,
            spawn_workers,
            std::future::pending::<()>(),
        )
        .await?
        .ok_or_else(|| zbus::Error::Failure("Daemon startup cancelled".to_string()))
    }

    /// Starts `LiveUccdBackend` on `connection`, racing all slow startup stages against `shutdown_fut`
    /// so an early `SIGINT`/`SIGTERM` aborts initialization and still runs bounded hardware cleanup (`TA-03`).
    pub async fn start_on_connection_cancellable<F>(
        connection: zbus::Connection,
        bus_name: impl Into<String>,
        backend: Arc<LiveUccdBackend>,
        authorizer: Arc<dyn Authorizer>,
        spawn_workers: bool,
        shutdown_fut: F,
    ) -> zbus::Result<Option<Self>>
    where
        F: std::future::Future<Output = ()> + Send,
    {
        let bus_name = bus_name.into();
        let flags = zbus::fdo::RequestNameFlags::DoNotQueue.into();
        let mut shutdown_fut = std::pin::pin!(shutdown_fut);

        // Reject early with ZERO hardware writes if another owner already holds the public name.
        let initial_owner_check = tokio::select! {
            biased;
            _ = &mut shutdown_fut => {
                backend.begin_shutdown();
                return Ok(None);
            }
            res = tokio::time::timeout(Duration::from_secs(5), async {
                let Ok(dbus_proxy) = zbus::fdo::DBusProxy::new(&connection).await else {
                    return Ok(false);
                };
                let Ok(wb) = zbus::names::WellKnownName::try_from(bus_name.as_str()) else {
                    return Ok(false);
                };
                Ok::<bool, zbus::Error>(dbus_proxy.name_has_owner(wb.into()).await.unwrap_or(false))
            }) => res,
        };
        if matches!(initial_owner_check, Ok(Ok(true))) {
            return Err(zbus::Error::Failure(format!(
                "Refusing to start: bus name '{bus_name}' already owned"
            )));
        }

        // Mark activation pending BEFORE exporting D-Bus endpoints so premature write RPCs
        // cannot be acknowledged or overwritten during predecessor handoff/activation (`M8-HANDOFF-01`).
        backend.set_activation_pending(true);

        let abort_startup = |conn: zbus::Connection,
                             name: String,
                             backend: Arc<LiveUccdBackend>,
                             release_name: bool,
                             hw_cleanup_needed: bool| async move {
            let deadline = tokio::time::Instant::from_std(ucc_hardware::traits::RealClock.now())
                + Duration::from_secs(5);
            backend.begin_shutdown();
            backend.set_activation_pending(false);
            async fn release_dbus(
                conn: &zbus::Connection,
                name: &str,
                deadline: tokio::time::Instant,
            ) {
                let now = tokio::time::Instant::from_std(ucc_hardware::traits::RealClock.now());
                let dbus_remaining = deadline.saturating_duration_since(now);
                let step_cap = (dbus_remaining / 4).min(Duration::from_secs(1));
                let _ = tokio::time::timeout(step_cap, unregister_uccd_paths(conn)).await;
                let _ = tokio::time::timeout(step_cap, conn.release_name(name)).await;
                if name == ucc_dbus::DBUS_SERVICE {
                    let _ = tokio::time::timeout(
                        step_cap,
                        conn.release_name(ucc_dbus::DBUS_SERVICE_ALT),
                    )
                    .await;
                }
            }
            if !hw_cleanup_needed && !backend.was_hardware_activated() {
                if release_name {
                    release_dbus(&conn, &name, deadline).await;
                }
                return;
            }
            let handoff_guard = register_in_flight_shutdown(&name);
            if release_name {
                release_dbus(&conn, &name, deadline).await;
            }
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            let backend_timeout = Arc::clone(&backend);
            let handoff_guard_slot = Arc::new(std::sync::Mutex::new(Some(handoff_guard)));
            let thread_guard_slot = Arc::clone(&handoff_guard_slot);
            let total_budget = deadline.saturating_duration_since(tokio::time::Instant::from_std(
                ucc_hardware::traits::RealClock.now(),
            ));
            let headroom = if total_budget >= Duration::from_secs(3) {
                Duration::from_millis(1500)
            } else {
                total_budget / 5
            };
            let drain_deadline = backend.clock.now() + total_budget.saturating_sub(headroom);
            match std::thread::Builder::new()
                .name("uccd-startup-abort".to_string())
                .spawn(move || {
                    if let Some(guard) = thread_guard_slot
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        run_shutdown_worker_body(
                            backend.as_ref(),
                            drain_deadline,
                            drain_deadline,
                            Vec::new(),
                            guard,
                            "startup-abort cleanup",
                        );
                    }
                    let _ = done_tx.send(());
                }) {
                Ok(handle) => {
                    if tokio::time::timeout_at(deadline, done_rx).await.is_err() {
                        backend_timeout.mark_shutdown_wait_expired();
                        error!(
                            "Timed out waiting for hardware cleanup after startup signal; continuing exit"
                        );
                    } else {
                        let _ = handle.join();
                    }
                }
                Err(err) => {
                    warn!("Failed to spawn startup-abort thread ({err}); executing minimal synchronous EC handoff");
                    backend_timeout.emergency_ec_handoff();
                    if let Some(guard) = handoff_guard_slot
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        guard.fail(format!("failed to spawn startup-abort thread: {err}"));
                    }
                }
            }
        };

        // Perform strictly read-only sleep snapshot load and bounded priming BEFORE exporting
        // objects or requesting bus_name (`FULL-27-01`, `DEEP-03`).
        let mut sig_rx = backend.subscribe_signals();
        let prime_timeout = startup_prime_timeout();
        let sleep_load_backend = Arc::clone(&backend);
        tokio::select! {
            biased;
            _ = &mut shutdown_fut => {
                abort_startup(connection, bus_name, backend, false, false).await;
                return Ok(None);
            }
            res = tokio::time::timeout(
                prime_timeout,
                run_detached_blocking("uccd-sleep-load", move || {
                    let _ = sleep_load_backend.load_sleep_state_read_only();
                }),
            ) => {
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        error!("Failed loading sleep snapshot in uccd-sleep-load: {err}");
                    }
                    Err(err) => {
                        warn!("Timed out loading sleep snapshot after {prime_timeout:?}: {err}");
                    }
                }
            }
        }

        let prime_backend = Arc::clone(&backend);
        tokio::select! {
            biased;
            _ = &mut shutdown_fut => {
                abort_startup(connection, bus_name, backend, false, false).await;
                return Ok(None);
            }
            prime_res = tokio::time::timeout(
                prime_timeout,
                run_detached_blocking("uccd-prime", move || {
                    let Some(_op_guard) = prime_backend.enter_worker_hw_op() else {
                        return;
                    };
                    prime_backend.prime_read_only();
                }),
            ) => {
                match prime_res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        backend.mark_prime_degraded(true);
                        warn!("Daemon read-only priming failed ({err}); continuing in degraded startup");
                    }
                    Err(_) => {
                        backend.mark_prime_degraded(true);
                        warn!(
                            "Startup priming exceeded {:?}; publishing D-Bus service in degraded mode",
                            prime_timeout
                        );
                    }
                }
            }
        }

        // Fail-closed before exporting D-Bus objects or acquiring bus names: refuse D-Bus
        // SessionBound leases until NameOwnerChanged subscription is active (`UCC-27`).
        backend.set_dbus_watcher_state(DbusWatcherState::Degraded);

        let (stop_tx, stop_rx) = watch::channel(false);
        let mut early_tasks = EarlyStartupTasksGuard {
            stop_tx: stop_tx.clone(),
            tasks: Vec::new(),
            disarmed: false,
        };
        let mut noc_task_spawned = false;

        // Subscribe to NameOwnerChanged BEFORE exporting D-Bus objects or acquiring bus names
        // so any client that acquires a SessionBound lease or power request during startup
        // cannot disconnect before the bus match rule is installed. Start draining the stream
        // immediately so >64 bus signals during startup cannot fill zbus's bounded queue and
        // stall socket-reader for subsequent NameHasOwner / RequestName calls.
        debug!(bus_name = %bus_name, "Daemon startup: subscribing to NameOwnerChanged");
        let early_noc_stream = tokio::select! {
            biased;
            _ = &mut shutdown_fut => {
                abort_startup(connection, bus_name, backend, false, false).await;
                return Ok(None);
            }
            res = tokio::time::timeout(Duration::from_secs(5), async {
                match zbus::fdo::DBusProxy::new(&connection).await {
                    Err(err) => {
                        warn!("Failed to create DBusProxy for NameOwnerChanged watcher: {err}");
                        None
                    }
                    Ok(dbus_proxy) => match dbus_proxy
                        .receive_name_owner_changed_with_args(&[(2, "")])
                        .await
                    {
                        Err(err) => {
                            warn!(
                                "Failed to subscribe to NameOwnerChanged; D-Bus SessionBound leases remain degraded: {err}"
                            );
                            None
                        }
                        Ok(stream) => {
                            backend.set_dbus_watcher_state(DbusWatcherState::Healthy);
                            Some(stream)
                        }
                    },
                }
            }) => match res {
                Ok(stream) => stream,
                Err(_) => {
                    warn!("Timed out subscribing to NameOwnerChanged during startup");
                    None
                }
            },
        };
        if let Some(stream) = early_noc_stream {
            early_tasks.tasks.push(spawn_noc_watcher_task(
                connection.clone(),
                Arc::clone(&backend),
                stop_rx.clone(),
                Some(stream),
            ));
            noc_task_spawned = true;
            tokio::task::yield_now().await;
        }

        debug!(bus_name = %bus_name, "Daemon startup: registering D-Bus service objects");
        let register_res = tokio::select! {
            biased;
            _ = &mut shutdown_fut => {
                abort_startup(connection, bus_name, backend, true, false).await;
                return Ok(None);
            }
            res = tokio::time::timeout(
                Duration::from_secs(5),
                register_uccd_service(&connection, Arc::clone(&backend), authorizer),
            ) => res,
        };
        match register_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    unregister_uccd_paths(&connection),
                )
                .await;
                backend.set_activation_pending(false);
                return Err(err);
            }
            Err(_) => {
                abort_startup(connection, bus_name, backend, true, false).await;
                return Err(zbus::Error::Failure(
                    "Timed out registering uccd D-Bus service objects".to_string(),
                ));
            }
        }

        // Re-check right before acquiring public name to avoid any race while priming.
        let recheck_owner = tokio::select! {
            biased;
            _ = &mut shutdown_fut => {
                abort_startup(connection, bus_name, backend, true, false).await;
                return Ok(None);
            }
            res = tokio::time::timeout(Duration::from_secs(5), async {
                let Ok(dbus_proxy) = zbus::fdo::DBusProxy::new(&connection).await else {
                    return false;
                };
                let Ok(wb) = zbus::names::WellKnownName::try_from(bus_name.as_str()) else {
                    return false;
                };
                dbus_proxy.name_has_owner(wb.into()).await.unwrap_or(false)
            }) => res.unwrap_or(false),
        };
        if recheck_owner {
            let _ =
                tokio::time::timeout(Duration::from_secs(2), unregister_uccd_paths(&connection))
                    .await;
            backend.set_activation_pending(false);
            return Err(zbus::Error::Failure(format!(
                "Refusing to start: bus name '{bus_name}' acquired by another owner during startup"
            )));
        }

        debug!(bus_name = %bus_name, "Daemon startup: requesting primary bus name");
        tokio::select! {
            biased;
            _ = &mut shutdown_fut => {
                abort_startup(connection, bus_name, backend, true, false).await;
                return Ok(None);
            }
            req_res = tokio::time::timeout(Duration::from_secs(5), connection.request_name_with_flags(bus_name.as_str(), flags)) => {
                match req_res {
                    Ok(Ok(zbus::fdo::RequestNameReply::PrimaryOwner)) => {}
                    Ok(Ok(reply)) => {
                        let _ = tokio::time::timeout(Duration::from_secs(5), unregister_uccd_paths(&connection)).await;
                        backend.set_activation_pending(false);
                        return Err(zbus::Error::Failure(format!(
                            "Failed to acquire exclusive D-Bus name '{bus_name}': {reply:?}"
                        )));
                    }
                    Ok(Err(err)) => {
                        let _ = tokio::time::timeout(Duration::from_secs(5), unregister_uccd_paths(&connection)).await;
                        backend.set_activation_pending(false);
                        return Err(err);
                    }
                    Err(_) => {
                        let _ = tokio::time::timeout(Duration::from_secs(5), unregister_uccd_paths(&connection)).await;
                        backend.set_activation_pending(false);
                        return Err(zbus::Error::Failure(format!(
                            "Timed out acquiring exclusive D-Bus name '{bus_name}'"
                        )));
                    }
                }
            }
        }

        let mut alt_name_acquired = false;
        if bus_name == ucc_dbus::DBUS_SERVICE {
            tokio::select! {
                biased;
                _ = &mut shutdown_fut => {
                    abort_startup(connection, bus_name, backend, true, false).await;
                    return Ok(None);
                }
                alias_res = tokio::time::timeout(Duration::from_secs(5), connection.request_name_with_flags(ucc_dbus::DBUS_SERVICE_ALT, flags)) => {
                    match alias_res {
                        Ok(Ok(zbus::fdo::RequestNameReply::PrimaryOwner)) => {
                            alt_name_acquired = true;
                        }
                        Ok(Ok(reply)) => {
                            warn!(
                                "Legacy alias D-Bus name '{}' not acquired as primary owner: {reply:?}",
                                ucc_dbus::DBUS_SERVICE_ALT
                            );
                        }
                        Ok(Err(err)) => {
                            warn!(
                                "Failed to acquire legacy alias D-Bus name '{}': {err}",
                                ucc_dbus::DBUS_SERVICE_ALT
                            );
                        }
                        Err(_) => {
                            warn!(
                                "Timed out acquiring legacy alias D-Bus name '{}'",
                                ucc_dbus::DBUS_SERVICE_ALT
                            );
                        }
                    }
                }
            }
        }

        // Wait until EVERY timed-out predecessor cleanup + in-flight hardware op on this bus_name
        // settles before touching hardware (`M8-HANDOFF-02`, `03`, `M8-LIFE-02`).
        debug!(bus_name = %bus_name, "Daemon startup: waiting for predecessor shutdown");
        let inherited_cpu_defaults = tokio::select! {
            biased;
            _ = &mut shutdown_fut => {
                abort_startup(connection, bus_name, backend, true, false).await;
                return Ok(None);
            }
            pred_res = wait_for_predecessor_shutdown(&bus_name) => {
                match pred_res {
                    Ok(defaults) => defaults,
                    Err(reason) => {
                        let _ = tokio::time::timeout(Duration::from_secs(5), unregister_uccd_paths(&connection)).await;
                        let _ = tokio::time::timeout(Duration::from_secs(5), connection.release_name(bus_name.as_str())).await;
                        if alt_name_acquired {
                            let _ = tokio::time::timeout(Duration::from_secs(5), connection.release_name(ucc_dbus::DBUS_SERVICE_ALT)).await;
                        }
                        backend.set_activation_pending(false);
                        return Err(zbus::Error::Failure(format!(
                            "Refusing to start on '{bus_name}': predecessor cleanup failed ({reason})"
                        )));
                    }
                }
            }
        };

        // Store inherited CPU defaults in RAM immediately (no sysfs writes yet) so any
        // pre-activation cancellation or thread-spawn failure still preserves/hands them off.
        let has_inherited_cpu_defaults = inherited_cpu_defaults.is_some();
        backend.store_inherited_cpu_defaults(&inherited_cpu_defaults);

        let activate_timeout = startup_activate_timeout();
        let activate_backend = Arc::clone(&backend);
        tokio::select! {
            biased;
            _ = &mut shutdown_fut => {
                abort_startup(connection, bus_name, backend, true, true).await;
                return Ok(None);
            }
            act_res = tokio::time::timeout(
                activate_timeout,
                run_detached_blocking("uccd-activate", move || {
                    let Some(_op_guard) = activate_backend.enter_worker_hw_op() else {
                        return;
                    };
                    let _ = activate_backend.load_sleep_state_read_only();
                    activate_backend.seed_inherited_cpu_defaults(inherited_cpu_defaults);
                    activate_backend.activate_hardware();
                    if !activate_backend.is_shutting_down() {
                        activate_backend.clear_consumed_sleep_state();
                    }
                }),
            ) => {
                match act_res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        if backend.was_hardware_activated() || has_inherited_cpu_defaults {
                            abort_startup(connection, bus_name, backend, true, true).await;
                        } else {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(5),
                                unregister_uccd_paths(&connection),
                            )
                            .await;
                            let _ = tokio::time::timeout(
                                Duration::from_secs(5),
                                connection.release_name(bus_name.as_str()),
                            )
                            .await;
                            if alt_name_acquired {
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    connection.release_name(ucc_dbus::DBUS_SERVICE_ALT),
                                )
                                .await;
                            }
                            backend.set_activation_pending(false);
                        }
                        return Err(zbus::Error::Failure(format!(
                            "Daemon hardware activation failed: {err}"
                        )));
                    }
                    Err(_) => {
                        if backend.mark_startup_degraded_if_pending() {
                            warn!(
                                "Startup hardware activation exceeded {:?}; continuing in degraded startupState",
                                activate_timeout
                            );
                        }
                        if !backend.is_shutting_down() {
                            backend.clear_consumed_sleep_state();
                        }
                    }
                }
            }
        }

        let worker_stop = Arc::new((Mutex::new(false), Condvar::new()));
        let mut wmi_action_queue: Option<WmiActionQueue> = None;
        let mut tasks = early_tasks.disarm();
        let mut os_workers: Vec<(&'static str, std::thread::JoinHandle<()>)> = Vec::new();

        // Always dispatch D-Bus signals emitted by backend methods (even when periodic workers are off).
        let sig_conn = connection.clone();
        let b_sig = Arc::clone(&backend);
        let mut rx_sig_stop = stop_rx.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = rx_sig_stop.changed() => break,
                    recv = sig_rx.recv() => match recv {
                        Ok(event) => dispatch_signal_event(&sig_conn, &event).await,
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!("D-Bus signal dispatcher lagged behind by {n} events; resyncing authoritative state");
                            let b = Arc::clone(&b_sig);
                            let resync_res = tokio::select! {
                                biased;
                                _ = rx_sig_stop.changed() => break,
                                res = tokio::time::timeout(
                                    Duration::from_secs(4),
                                    run_detached_blocking_value_guarded("uccd-sig-resync", &SIG_RESYNC_IN_FLIGHT, move || {
                                        b.collect_resync_signal_events()
                                    }),
                                ) => res,
                            };
                            match resync_res {
                                Ok(Ok(events)) => {
                                    for ev in events {
                                        dispatch_signal_event(&sig_conn, &ev).await;
                                    }
                                }
                                Ok(Err(err)) => {
                                    if err.contains("already in flight") {
                                        debug!(
                                            error = %err,
                                            "D-Bus signal resync blocking task skipped"
                                        );
                                    } else {
                                        error!(
                                            error = %err,
                                            "D-Bus signal resync blocking task failed"
                                        );
                                    }
                                }
                                Err(_) => {
                                    warn!("D-Bus signal resync blocking task timed out after 4s");
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }));

        // Always run disconnect power reconciler (even when periodic workers are off) so both
        // NameOwnerChanged and post-offload revoke_disconnected_client_fast reconcile hardware.
        let disc_pair = backend.disconnect_reconcile_handle();
        let b_disc = Arc::clone(&backend);
        let mut rx_disc_stop = stop_rx.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                while disc_pair.0.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    if *rx_disc_stop.borrow() {
                        return;
                    }
                    let b_run = Arc::clone(&b_disc);
                    let rec_fut = tokio::time::timeout(
                        Duration::from_secs(4),
                        run_detached_blocking_guarded("uccd-disc-rec", &DISC_REC_IN_FLIGHT, move || {
                            if let Some(_g) = b_run.enter_worker_hw_op() {
                                b_run.reconcile_power_state(false);
                                b_run.reconcile_expired_temp_profile_leases();
                            }
                        }),
                    );
                    tokio::select! {
                        biased;
                        _ = rx_disc_stop.changed() => return,
                        res = rec_fut => {
                            match res {
                                Ok(Ok(())) => {}
                                Ok(Err(err)) => {
                                    if err.contains("already in flight") {
                                        debug!("Disconnect reconcile worker uccd-disc-rec skipped: {err}");
                                        disc_pair.0.store(true, std::sync::atomic::Ordering::SeqCst);
                                        tokio::select! {
                                            biased;
                                            _ = rx_disc_stop.changed() => return,
                                            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                                        }
                                    } else {
                                        error!("Disconnect reconcile worker uccd-disc-rec failed: {err}");
                                    }
                                }
                                Err(_) => {
                                    warn!("Timed out waiting for uccd-disc-rec after 4s");
                                }
                            }
                        }
                    }
                }
                tokio::select! {
                    biased;
                    _ = rx_disc_stop.changed() => break,
                    _ = disc_pair.1.notified() => {}
                }
            }
        }));

        // Ensure NameOwnerChanged watcher is running even if the initial pre-export subscribe failed.
        if !noc_task_spawned {
            tasks.push(spawn_noc_watcher_task(
                connection.clone(),
                Arc::clone(&backend),
                stop_rx.clone(),
                None,
            ));
        }

        #[cfg(target_os = "linux")]
        let mut wmi_shutdown_efd: Option<Arc<nix::sys::eventfd::EventFd>> = None;

        if spawn_workers {
            // Event-parked telemetry worker (M15.9): 0 Hz Condvar sleep when
            // `sensor_data_collection == false`, 800 ms polling only while enabled.
            {
                let stop = Arc::clone(&worker_stop);
                let tel_backend = Arc::clone(&backend);
                match std::thread::Builder::new()
                    .name("uccd-worker-tel".to_string())
                    .spawn(move || {
                        let tel_interval = || {
                            tel_backend
                                .adaptive_cadence
                                .effective_interval(tel_backend.clock.now())
                        };
                        let mut next_tick = tel_backend.clock.now() + tel_interval();
                        loop {
                            if *stop.0.lock().unwrap_or_else(|e| e.into_inner())
                                || tel_backend.is_shutting_down()
                            {
                                break;
                            }
                            if !tel_backend.get_sensor_data_collection_status() {
                                let (lock, cvar) = &*tel_backend.telemetry_wake;
                                let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
                                loop {
                                    if tel_backend.is_shutting_down()
                                        || tel_backend.get_sensor_data_collection_status()
                                    {
                                        break;
                                    }
                                    seq = cvar.wait(seq).unwrap_or_else(|e| e.into_inner());
                                }
                                next_tick = tel_backend.clock.now() + tel_interval();
                                continue;
                            }
                            {
                                let mut stopped = stop.0.lock().unwrap_or_else(|e| e.into_inner());
                                while !*stopped && !tel_backend.is_shutting_down() {
                                    let now = tel_backend.clock.now();
                                    let Some(remaining) = next_tick.checked_duration_since(now)
                                    else {
                                        break;
                                    };
                                    let (guard, wait_res) = stop
                                        .1
                                        .wait_timeout(stopped, remaining)
                                        .unwrap_or_else(|e| e.into_inner());
                                    stopped = guard;
                                    if wait_res.timed_out() {
                                        break;
                                    }
                                }
                                if *stopped || tel_backend.is_shutting_down() {
                                    break;
                                }
                            }
                            let (now, step) = (tel_backend.clock.now(), tel_interval());
                            next_tick = match next_tick.checked_add(step) {
                                Some(t) if t > now => t,
                                _ => now + step,
                            };
                            if !tel_backend.get_sensor_data_collection_status()
                                || tel_backend.is_telemetry_poll_blocked()
                            {
                                continue;
                            }
                            let Some(_op_guard) = tel_backend.enter_worker_hw_op() else {
                                break;
                            };
                            if let Err(payload) =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    let snap = tel_backend.poll_telemetry_once_arc();
                                    if !tel_backend.get_sensor_data_collection_status()
                                        || tel_backend.is_telemetry_poll_blocked()
                                    {
                                        return;
                                    }
                                    let cpu_temp = snap.cpu.temp_c.filter(|t| t.is_finite());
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
                                        tel_backend
                                            .facade()
                                            .record_thermal_sample(cpu_temp, gpu_temp);
                                    }
                                }))
                            {
                                error!(
                                    "Worker thread uccd-worker-tel panicked: {}",
                                    format_panic_payload(payload)
                                );
                            }
                        }
                    }) {
                    Ok(handle) => os_workers.push(("uccd-worker-tel", handle)),
                    Err(err) => warn!("Failed to spawn telemetry worker: {err}"),
                }
            }
            if let Some(w) = spawn_periodic_worker(
                "uccd-worker-fan",
                Duration::from_secs(1),
                Arc::clone(&worker_stop),
                Arc::clone(&backend),
                |b| {
                    b.tick_fans_once_in_place();
                },
            ) {
                os_workers.push(w);
            }
            // Event-driven power worker (M15.9): woken immediately by UPower `OnBattery`
            // / resume / WMI events with a relaxed 3 s periodic fallback (was 200 ms).
            {
                let stop = Arc::clone(&worker_stop);
                let pow_backend = Arc::clone(&backend);
                match std::thread::Builder::new()
                    .name("uccd-worker-pow".to_string())
                    .spawn(move || {
                        let fallback_interval = if pow_backend.uses_real_sysfs_root() {
                            Duration::from_secs(3)
                        } else {
                            Duration::from_millis(200)
                        };
                        let mut last_seq = {
                            let (lock, _) = &*pow_backend.power_wake;
                            *lock.lock().unwrap_or_else(|e| e.into_inner())
                        };
                        loop {
                            if *stop.0.lock().unwrap_or_else(|e| e.into_inner())
                                || pow_backend.is_shutting_down()
                            {
                                break;
                            }
                            let mut timed_out = false;
                            {
                                let (lock, cvar) = &*pow_backend.power_wake;
                                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                                if *guard == last_seq {
                                    let (guard, wait_res) = cvar
                                        .wait_timeout(guard, fallback_interval)
                                        .unwrap_or_else(|e| e.into_inner());
                                    timed_out = wait_res.timed_out();
                                    last_seq = *guard;
                                } else {
                                    last_seq = *guard;
                                }
                            }
                            if *stop.0.lock().unwrap_or_else(|e| e.into_inner())
                                || pow_backend.is_shutting_down()
                            {
                                break;
                            }
                            let Some(_op_guard) = pow_backend.enter_worker_hw_op() else {
                                break;
                            };
                            if let Err(payload) =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if timed_out {
                                        pow_backend.invalidate_power_supply_cache();
                                    }
                                    pow_backend.reconcile_power_state(false);
                                    pow_backend.reconcile_expired_temp_profile_leases();
                                }))
                            {
                                error!(
                                    "Worker thread uccd-worker-pow panicked: {}",
                                    format_panic_payload(payload)
                                );
                            }
                        }
                    }) {
                    Ok(handle) => os_workers.push(("uccd-worker-pow", handle)),
                    Err(err) => warn!("Failed to spawn power worker: {err}"),
                }
            }
            if let Some(w) = spawn_periodic_worker(
                "uccd-worker-cpu",
                Duration::from_secs(10),
                Arc::clone(&worker_stop),
                Arc::clone(&backend),
                move |b| {
                    b.validate_and_reapply_cpu_once();
                },
            ) {
                os_workers.push(w);
            }
            {
                let stop = Arc::clone(&worker_stop);
                let lb_backend = Arc::clone(&backend);
                match std::thread::Builder::new()
                    .name("uccd-worker-lightbar".to_string())
                    .spawn(move || {
                        let mut anim_started: Option<Instant> = None;
                        let mut now = lb_backend.clock.now();
                        let mut next_tick = now;
                        loop {
                            if lb_backend.is_shutting_down() {
                                break;
                            }
                            let allows_mutation = lb_backend.facade().allows_mutation();
                            let animating = allows_mutation && lb_backend.is_lightbar_animating();
                            let pending_recovery =
                                allows_mutation && lb_backend.has_pending_lightbar_recovery();
                            if !animating && !pending_recovery {
                                if !lb_backend.is_lightbar_animating() {
                                    anim_started = None;
                                }
                                if *stop.0.lock().unwrap_or_else(|e| e.into_inner()) {
                                    break;
                                }
                                let (lock, cvar) = &*lb_backend.lightbar_wake;
                                let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
                                loop {
                                    if lb_backend.is_shutting_down()
                                        || (lb_backend.facade().allows_mutation()
                                            && (lb_backend.is_lightbar_animating()
                                                || lb_backend.has_pending_lightbar_recovery()))
                                    {
                                        break;
                                    }
                                    seq = cvar.wait(seq).unwrap_or_else(|e| e.into_inner());
                                }
                                drop(seq);
                                now = lb_backend.clock.now();
                                next_tick = now;
                                continue;
                            }
                            let wait_dur = if animating {
                                next_tick.saturating_duration_since(now)
                            } else {
                                let Some(dur) = lb_backend.lightbar_recovery_wait_duration() else {
                                    continue;
                                };
                                dur
                            };
                            {
                                let stopped = stop.0.lock().unwrap_or_else(|e| e.into_inner());
                                if *stopped {
                                    break;
                                }
                                if !wait_dur.is_zero() {
                                    let (guard, _) = stop
                                        .1
                                        .wait_timeout(stopped, wait_dur)
                                        .unwrap_or_else(|e| e.into_inner());
                                    if *guard {
                                        break;
                                    }
                                }
                            }
                            if !lb_backend.facade().allows_mutation()
                                || (!lb_backend.is_lightbar_animating()
                                    && !lb_backend.has_pending_lightbar_recovery())
                            {
                                continue;
                            }
                            let Some(_op_guard) = lb_backend.enter_worker_hw_op() else {
                                break;
                            };
                            if let Err(payload) =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    lb_backend.tick_lightbar_animation(&mut anim_started);
                                }))
                            {
                                error!(
                                    "Lightbar worker panicked: {}",
                                    format_panic_payload(payload)
                                );
                            }
                            now = lb_backend.clock.now();
                            next_tick =
                                (next_tick + ucc_lighting::LIGHTBAR_FRAME_INTERVAL).max(now);
                        }
                    }) {
                    Ok(handle) => os_workers.push(("uccd-worker-lightbar", handle)),
                    Err(err) => warn!("Failed to spawn lightbar worker: {err}"),
                }
            }

            if backend.platform_backend_name() == "uwcc" {
                #[cfg(target_os = "linux")]
                let emitter: Option<Arc<dyn ucc_hardware::UinputEmitter>> = tokio::select! {
                    biased;
                    _ = &mut shutdown_fut => {
                        Self {
                            connection,
                            bus_name,
                            backend,
                            stop_tx,
                            worker_stop,
                            wmi_action_queue,
                            #[cfg(target_os = "linux")]
                            wmi_shutdown_efd: None,
                            tasks,
                            os_workers,
                        }
                        .shutdown(Duration::from_secs(5))
                        .await;
                        return Ok(None);
                    }
                    res = tokio::time::timeout(
                        Duration::from_secs(2),
                        run_detached_blocking_value(
                            "uccd-uinput-open",
                            ucc_hardware::LinuxUinputEmitter::open_default,
                        ),
                    ) => match res {
                        Ok(Ok(Ok(em))) => Some(Arc::new(em)),
                        Ok(Ok(Err(err))) => {
                            warn!(
                                "WMI->uinput relay unavailable (/dev/uinput): {err}; continuing /dev/uwcc WMI polling without uinput"
                            );
                            None
                        }
                        Ok(Err(err)) => {
                            warn!(
                                "WMI->uinput relay opener failed ({err}); continuing /dev/uwcc WMI polling without uinput"
                            );
                            None
                        }
                        Err(_) => {
                            warn!(
                                "WMI->uinput relay open timed out; continuing /dev/uwcc WMI polling without uinput"
                            );
                            None
                        }
                    }
                };
                #[cfg(not(target_os = "linux"))]
                let emitter: Option<Arc<dyn ucc_hardware::UinputEmitter>> = None;

                // Dedicated bounded Condvar queue + worker for remapped WMI hotkey actions so
                // heavy profile switching or EC writes never stall the WMI poller, with zero idle
                // wakeups and immediate shutdown wakeup even if the WMI poller is stalled.
                const WMI_ACTION_QUEUE_CAP: usize = 16;
                let action_queue: WmiActionQueue = Arc::new((
                    Mutex::new((
                        std::collections::VecDeque::with_capacity(WMI_ACTION_QUEUE_CAP),
                        false,
                    )),
                    Condvar::new(),
                ));
                wmi_action_queue = Some(Arc::clone(&action_queue));
                let action_worker_handle = {
                    let action_stop = Arc::clone(&worker_stop);
                    let action_backend = Arc::clone(&backend);
                    let action_emitter = emitter.clone();
                    let action_q = Arc::clone(&action_queue);
                    match std::thread::Builder::new()
                        .name("uccd-worker-wmi-action".to_string())
                        .spawn(move || loop {
                            let item = {
                                let (lock, cvar) = &*action_q;
                                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                                loop {
                                    if guard.1 || action_backend.is_shutting_down() {
                                        break None;
                                    }
                                    if let Some(ev) = guard.0.pop_front() {
                                        break Some(ev);
                                    }
                                    guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                                }
                            };
                            let Some((key_id, action, raw_evt)) = item else {
                                break;
                            };
                            if *action_stop.0.lock().unwrap_or_else(|e| e.into_inner())
                                || action_backend.is_shutting_down()
                            {
                                break;
                            }
                            let Some(_op_guard) = action_backend.enter_worker_hw_op() else {
                                break;
                            };
                            if let Err(payload) =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if key_id == "__system__" {
                                        action_backend.handle_wmi_system_event(
                                            &action,
                                            raw_evt,
                                            action_emitter.as_deref(),
                                        );
                                    } else {
                                        action_backend.handle_wmi_hotkey_action(
                                            key_id,
                                            &action,
                                            raw_evt,
                                            action_emitter.as_deref(),
                                        );
                                    }
                                }))
                            {
                                error!(
                                    "WMI action worker panicked: {}",
                                    format_panic_payload(payload)
                                );
                            }
                        }) {
                        Ok(handle) => Some(handle),
                        Err(err) => {
                            warn!("Failed to spawn WMI action worker: {err}");
                            None
                        }
                    }
                };

                #[cfg(target_os = "linux")]
                let wmi_poll_pair: Option<(
                    std::fs::File,
                    Arc<nix::sys::eventfd::EventFd>,
                )> = if backend.uses_real_sysfs_root() {
                    use std::os::unix::fs::OpenOptionsExt;
                    let flags = (nix::fcntl::OFlag::O_NONBLOCK
                        | nix::fcntl::OFlag::O_CLOEXEC
                        | nix::fcntl::OFlag::O_NOFOLLOW)
                        .bits();
                    match (
                        #[allow(clippy::disallowed_methods)] // /dev/uwcc event char device open
                        std::fs::OpenOptions::new()
                            .read(true)
                            .custom_flags(flags)
                            .open("/dev/uwcc"),
                        nix::sys::eventfd::EventFd::from_value_and_flags(
                            0,
                            nix::sys::eventfd::EfdFlags::EFD_NONBLOCK
                                | nix::sys::eventfd::EfdFlags::EFD_CLOEXEC,
                        ),
                    ) {
                        (Ok(dev_file), Ok(efd)) => {
                            let efd_arc = Arc::new(efd);
                            wmi_shutdown_efd = Some(Arc::clone(&efd_arc));
                            Some((dev_file, efd_arc))
                        }
                        _ => None,
                    }
                } else {
                    None
                };

                {
                    let wmi_stop = Arc::clone(&worker_stop);
                    let wmi_backend = Arc::clone(&backend);
                    let wmi_emitter = emitter;
                    let wmi_action_queue = Arc::clone(&action_queue);
                    match std::thread::Builder::new()
                        .name("uccd-worker-wmi".to_string())
                        .spawn(move || {
                            #[cfg(target_os = "linux")]
                            let mut wmi_poll_pair = wmi_poll_pair;
                            use ucc_hardware::uwcc::wmi_events::wmi_code;
                            const ERR_LOG_INTERVAL: Duration = Duration::from_secs(30);
                            const THERMAL_WARN_INTERVAL: Duration = Duration::from_secs(60);
                            const WIN_LOCK_DEDUP_WINDOW: Duration = Duration::from_millis(400);
                            const DC_ADAPTER_DEBOUNCE_WINDOW: Duration = Duration::from_millis(300);
                            let mut last_err_log: Option<Instant> = None;
                            let mut suppressed_errs: u64 = 0;
                            let mut cpu_thermal_warn_limiter =
                                ThermalWarnLimiter::new(THERMAL_WARN_INTERVAL);
                            let mut dgpu_thermal_warn_limiter =
                                ThermalWarnLimiter::new(THERMAL_WARN_INTERVAL);
                            let mut last_win_lock_trigger: Option<Instant> = None;
                            let mut last_dc_adapter_trigger: Option<Instant> = None;
                            #[cfg(target_os = "linux")]
                            let mut more_pending = true;

                            'poll_loop: loop {
                                #[cfg(target_os = "linux")]
                                let waited_via_poll = if more_pending {
                                    more_pending = false;
                                    if *wmi_stop.0.lock().unwrap_or_else(|e| e.into_inner())
                                        || wmi_backend.is_shutting_down()
                                    {
                                        break 'poll_loop;
                                    }
                                    true
                                } else if let Some((ref mut dev_file, ref efd)) =
                                    wmi_poll_pair
                                {
                                    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
                                    use std::io::Read;
                                    use std::os::fd::AsFd;

                                    if *wmi_stop.0.lock().unwrap_or_else(|e| e.into_inner())
                                        || wmi_backend.is_shutting_down()
                                    {
                                        break 'poll_loop;
                                    }
                                    let mut pfds = [
                                        PollFd::new(dev_file.as_fd(), PollFlags::POLLIN),
                                        PollFd::new(efd.as_fd(), PollFlags::POLLIN),
                                    ];
                                    match poll(&mut pfds, PollTimeout::NONE) {
                                        Ok(_) => {
                                            if pfds[1].revents().is_some_and(|r| {
                                                r.intersects(
                                                    PollFlags::POLLIN
                                                        | PollFlags::POLLERR
                                                        | PollFlags::POLLHUP
                                                        | PollFlags::POLLNVAL,
                                                )
                                            })
                                                || *wmi_stop
                                                    .0
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner())
                                                || wmi_backend.is_shutting_down()
                                            {
                                                break 'poll_loop;
                                            }
                                            if pfds[0].revents().is_some_and(|r| {
                                                r.intersects(
                                                    PollFlags::POLLERR
                                                        | PollFlags::POLLHUP
                                                        | PollFlags::POLLNVAL,
                                                )
                                            }) {
                                                // Fall back to 50 ms Condvar polling if fd hangs up or becomes invalid.
                                                wmi_poll_pair = None;
                                                false
                                            } else {
                                                // Advance this poll fd's per-file read_seq so poll(2)
                                                // re-arms cleanly before draining via platform backend.
                                                let mut scratch = [0u8; 64];
                                                let mut read_failed = false;
                                                loop {
                                                    match dev_file.read(&mut scratch) {
                                                        Ok(0) => break,
                                                        Ok(_) => continue,
                                                        Err(e)
                                                            if e.kind()
                                                                == std::io::ErrorKind::Interrupted =>
                                                        {
                                                            continue
                                                        }
                                                        Err(e)
                                                            if e.kind()
                                                                == std::io::ErrorKind::WouldBlock =>
                                                        {
                                                            break
                                                        }
                                                        Err(_) => {
                                                            read_failed = true;
                                                            break;
                                                        }
                                                    }
                                                }
                                                if read_failed {
                                                    wmi_poll_pair = None;
                                                    false
                                                } else {
                                                    true
                                                }
                                            }
                                        }
                                        Err(nix::errno::Errno::EINTR) => continue 'poll_loop,
                                        Err(_) => {
                                            wmi_poll_pair = None;
                                            false
                                        }
                                    }
                                } else {
                                    false
                                };
                                #[cfg(not(target_os = "linux"))]
                                let waited_via_poll = false;

                                if !waited_via_poll {
                                    let mut stopped =
                                        wmi_stop.0.lock().unwrap_or_else(|e| e.into_inner());
                                    if *stopped || wmi_backend.is_shutting_down() {
                                        break;
                                    }
                                    let (guard, _) = wmi_stop
                                        .1
                                        .wait_timeout(stopped, Duration::from_millis(50))
                                        .unwrap_or_else(|e| e.into_inner());
                                    stopped = guard;
                                    if *stopped || wmi_backend.is_shutting_down() {
                                        break;
                                    }
                                }
                                let Some(_op_guard) = wmi_backend.enter_worker_hw_op() else {
                                    break;
                                };
                                #[cfg(target_os = "linux")]
                                let mut drained_events = 0usize;
                                let mut stop_unsupported = false;
                                let poll_res = std::panic::catch_unwind(
                                    std::panic::AssertUnwindSafe(|| {
                                        for _ in 0..16 {
                                    match wmi_backend.poll_uwcc_wmi_event() {
                                        Ok(Some(evt)) => {
                                            #[cfg(target_os = "linux")]
                                            {
                                                drained_events += 1;
                                            }
                                            // Ignore pure keyboard-LED/background OSD notifications.
                                            if matches!(
                                                evt.code,
                                                wmi_code::OSD_CAPSLOCK
                                                    | wmi_code::OSD_NUMLOCK
                                                    | wmi_code::OSD_SCROLLLOCK
                                                    | wmi_code::OSD_STATUS_D1
                                            ) {
                                                continue;
                                            }
                                            // Log thermal warnings / dGPU latch events directly without uinput injection.
                                            if evt.code == wmi_code::OSD_STATUS_C1 {
                                                if let Some(suppressed) = cpu_thermal_warn_limiter
                                                    .record_event(wmi_backend.clock.as_ref())
                                                {
                                                    warn!(
                                                        code = "0x00c1",
                                                        suppressed,
                                                        "EC CPU thermal warning WMI event received"
                                                    );
                                                } else {
                                                    debug!(
                                                        code = "0x00c1",
                                                        "Suppressed repeated EC CPU thermal warning WMI event"
                                                    );
                                                }
                                                continue;
                                            }
                                            if evt.code == wmi_code::SC_THERMAL_PROTECT {
                                                if let Some(suppressed) = dgpu_thermal_warn_limiter
                                                    .record_event(wmi_backend.clock.as_ref())
                                                {
                                                    warn!(
                                                        code = "0x00c8",
                                                        suppressed,
                                                        "EC dGPU thermal latch (>= 75 C) WMI event received"
                                                    );
                                                } else {
                                                    debug!(
                                                        code = "0x00c8",
                                                        "Suppressed repeated EC dGPU thermal latch (>= 75 C) WMI event received"
                                                    );
                                                }
                                                continue;
                                            }
                                            // Route system EC events off the 50ms polling thread.
                                            let system_action: Option<&'static str> = match evt.code {
                                                wmi_code::DC_ADAPTER_CHANGED
                                                | wmi_code::PD_WARNING_OR_AC_CHG => {
                                                    if last_dc_adapter_trigger.is_some_and(|t| {
                                                        wmi_backend.clock.elapsed_since(t) < DC_ADAPTER_DEBOUNCE_WINDOW
                                                    }) {
                                                        continue;
                                                    }
                                                    last_dc_adapter_trigger = Some(wmi_backend.clock.now());
                                                    Some("dc_adapter_changed")
                                                }
                                                wmi_code::MY_FAN_OVER_TEMP
                                                | wmi_code::MY_BAT_HP_OFF => {
                                                    Some("sync_fan_boost_from_ec")
                                                }
                                                wmi_code::EV_SAFETY => Some("sync_ec_safety"),
                                                wmi_code::FN_LOCK_TOGGLE => {
                                                    Some("sync_fn_lock_from_ec")
                                                }
                                                wmi_code::LIGHTBAR_TOGGLE => {
                                                    Some("toggle_lightbar")
                                                }
                                                wmi_code::EV_HWOC => Some("sync_wc_pwup"),
                                                _ => None,
                                            };
                                            if let Some(sys_act) = system_action {
                                                let pushed = {
                                                    let (lock, cvar) = &*action_queue;
                                                    let mut guard = lock
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    if !guard.1
                                                        && guard.0.len() < WMI_ACTION_QUEUE_CAP
                                                    {
                                                        guard.0.push_back((
                                                            "__system__",
                                                            sys_act.to_string(),
                                                            evt,
                                                        ));
                                                        drop(guard);
                                                        cvar.notify_one();
                                                        true
                                                    } else {
                                                        false
                                                    }
                                                };
                                                if !pushed {
                                                    warn!(
                                                        system_event = sys_act,
                                                        "WMI system event queue full or closed"
                                                    );
                                                }
                                                continue;
                                            }
                                            // Suppress daemon-induced win_lock EC echoes and deduplicate
                                            // 0x0040/0x0041 + 0x00A5 pairs within a 400ms window so both
                                            // 0x1A and older Uniwill chassis trigger fn_f2 exactly once.
                                            if matches!(
                                                evt.code,
                                                wmi_code::WIN_LOCK_DISABLE
                                                    | wmi_code::WIN_LOCK_ENABLE
                                                    | wmi_code::WIN_LOCK_TOGGLE
                                            ) {
                                                const DAEMON_WIN_LOCK_SUPPRESS_MS: u64 = 1200;
                                                if wmi_backend.is_recent_daemon_win_lock(DAEMON_WIN_LOCK_SUPPRESS_MS) {
                                                    last_win_lock_trigger = Some(wmi_backend.clock.now());
                                                    continue;
                                                }
                                                if last_win_lock_trigger.is_some_and(|t| {
                                                    wmi_backend.clock.elapsed_since(t) < WIN_LOCK_DEDUP_WINDOW
                                                }) {
                                                    continue;
                                                }
                                                last_win_lock_trigger = Some(wmi_backend.clock.now());
                                            }
                                            let key_id: Option<&'static str> = match evt.code {
                                                wmi_code::PERF_MODE_CYCLE => Some("mode_button"),
                                                wmi_code::FAN_BOOST_TOGGLE => Some("fan_boost"),
                                                wmi_code::WIN_LOCK_DISABLE
                                                | wmi_code::WIN_LOCK_ENABLE
                                                | wmi_code::WIN_LOCK_TOGGLE => Some("fn_f2"),
                                                wmi_code::FN_F4_HOTKEY => Some("fn_f4"),
                                                wmi_code::KBD_BRIGHTNESS_DOWN => Some("fn_f6"),
                                                wmi_code::KBD_BRIGHTNESS_UP => Some("fn_f7"),
                                                wmi_code::WEBCAM_TOGGLE | wmi_code::WEBCAM_OFF => {
                                                    Some("camera")
                                                }
                                                _ => None,
                                            };

                                            if let Some(kid) = key_id {
                                                let mut action = wmi_backend.hotkey_action_for(kid);
                                                if kid == "mode_button"
                                                    && (action == "firmware" || action == "default")
                                                {
                                                    if wmi_backend
                                                        .should_cycle_profiles_on_firmware_mode_button()
                                                    {
                                                        action = "cycle_profiles".to_string();
                                                    } else {
                                                        continue;
                                                    }
                                                }
                                                let pushed = {
                                                    let (lock, cvar) = &*action_queue;
                                                    let mut guard = lock
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    if !guard.1 && guard.0.len() < WMI_ACTION_QUEUE_CAP {
                                                        guard.0.push_back((kid, action, evt));
                                                        drop(guard);
                                                        cvar.notify_one();
                                                        true
                                                    } else {
                                                        false
                                                    }
                                                };
                                                if !pushed {
                                                    warn!(
                                                        key_id = kid,
                                                        "WMI hotkey action queue full or closed"
                                                    );
                                                }
                                            } else if let Some(ref em) = wmi_emitter {
                                                let hotkey = ucc_hardware::translate_wmi_event(evt);
                                                if let Err(err) = em.emit_hotkey(hotkey) {
                                                    tracing::debug!(
                                                        "Failed emitting WMI uinput event 0x{:04x}: {}",
                                                        evt.code,
                                                        err
                                                    );
                                                }
                                            }
                                        }
                                        Ok(None) => break,
                                        Err(ucc_hardware::PlatformError::Unsupported(reason)) => {
                                            tracing::info!(
                                                "Stopping WMI poller thread: platform reported unsupported ({reason})"
                                            );
                                            stop_unsupported = true;
                                            break;
                                        }
                                        Err(err) => {
                                            let should_log = last_err_log.is_none_or(|t| {
                                                wmi_backend.clock.elapsed_since(t) >= ERR_LOG_INTERVAL
                                            });
                                            if should_log {
                                                warn!(
                                                    "WMI event poll failed (suppressed {suppressed_errs} errors since last log): {err}"
                                                );
                                                last_err_log = Some(wmi_backend.clock.now());
                                                suppressed_errs = 0;
                                            } else {
                                                suppressed_errs = suppressed_errs.saturating_add(1);
                                            }
                                            break;
                                        }
                                    }
                                }
                                    }),
                                );
                                if let Err(payload) = poll_res {
                                    error!(
                                        "WMI poller worker panicked: {}",
                                        format_panic_payload(payload)
                                    );
                                }
                                if stop_unsupported {
                                    break 'poll_loop;
                                }
                                #[cfg(target_os = "linux")]
                                if drained_events == 16 {
                                    more_pending = true;
                                }
                            }
                            let (lock, cvar) = &*action_queue;
                            {
                                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                                guard.1 = true;
                            }
                            cvar.notify_all();
                        }) {
                        Ok(handle) => os_workers.push(("uccd-worker-wmi", handle)),
                        Err(err) => {
                            #[cfg(target_os = "linux")]
                            {
                                wmi_shutdown_efd = None;
                            }
                            let (lock, cvar) = &*wmi_action_queue;
                            {
                                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                                guard.1 = true;
                            }
                            cvar.notify_all();
                            warn!("Failed to spawn WMI poller worker: {err}");
                        }
                    }
                }
                if let Some(handle) = action_worker_handle {
                    os_workers.push(("uccd-worker-wmi-action", handle));
                }
            }

            if backend.get_water_cooler_supported() {
                let ble_conn = connection.clone();
                let ble_backend = Arc::clone(&backend);
                let ble_stop = stop_rx.clone();
                tasks.push(tokio::spawn(async move {
                    run_water_cooler_ble_loop(ble_conn, ble_backend, ble_stop).await;
                }));
            }

            #[cfg(unix)]
            {
                let logind_conn = connection.clone();
                let logind_backend = Arc::clone(&backend);
                let mut logind_stop = stop_rx;
                tasks.push(tokio::spawn(async move {
                    run_logind_monitor_loop(logind_conn, logind_backend, &mut logind_stop).await;
                }));
            }
        }

        Ok(Some(Self {
            connection,
            bus_name,
            backend,
            stop_tx,
            worker_stop,
            wmi_action_queue,
            #[cfg(target_os = "linux")]
            wmi_shutdown_efd,
            tasks,
            os_workers,
        }))
    }

    pub fn backend(&self) -> &Arc<LiveUccdBackend> {
        &self.backend
    }

    pub fn connection(&self) -> &zbus::Connection {
        &self.connection
    }

    /// Signals background workers to abort, immediately unexports D-Bus endpoints and releases
    /// `bus_name`, and runs hardware teardown on a detached OS thread strictly within `timeout`
    /// so even `tokio::runtime::Runtime` drop is bounded (`M8-RECHECK-02`, `M8-LIFE-01`, `02`).
    pub async fn shutdown(self, timeout: Duration) {
        debug!(bus_name = %self.bus_name, ?timeout, "Daemon shutdown started");
        let deadline =
            tokio::time::Instant::from_std(ucc_hardware::traits::RealClock.now()) + timeout;
        self.backend.begin_shutdown();
        {
            let mut stopped = self.worker_stop.0.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            self.worker_stop.1.notify_all();
        }
        #[cfg(target_os = "linux")]
        if let Some(ref efd) = self.wmi_shutdown_efd {
            let _ = efd.write(1);
        }
        if let Some(ref action_q) = self.wmi_action_queue {
            let (lock, cvar) = &**action_q;
            {
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                guard.1 = true;
            }
            cvar.notify_all();
        }
        let _ = self.stop_tx.send(true);

        let mut handles: Vec<Option<tokio::task::JoinHandle<()>>> =
            self.tasks.into_iter().map(Some).collect();
        let graceful_budget = (timeout / 2).min(Duration::from_secs(2));
        let graceful_deadline =
            (tokio::time::Instant::from_std(ucc_hardware::traits::RealClock.now())
                + graceful_budget)
                .min(deadline);
        let _ = tokio::time::timeout_at(graceful_deadline, async {
            for slot in &mut handles {
                if let Some(handle) = slot.as_mut() {
                    if let Err(err) = handle.await {
                        if err.is_panic() {
                            error!(error = %err, "Background async worker panicked before shutdown");
                        }
                    }
                    *slot = None;
                }
            }
        })
        .await;

        let mut remaining = Vec::new();
        for handle in handles.into_iter().flatten() {
            if handle.is_finished() {
                if let Err(err) = handle.await {
                    if err.is_panic() {
                        error!(error = %err, "Background async worker panicked before shutdown");
                    }
                }
            } else {
                handle.abort();
                remaining.push(handle);
            }
        }
        if !remaining.is_empty() {
            let abort_deadline =
                (tokio::time::Instant::from_std(ucc_hardware::traits::RealClock.now())
                    + Duration::from_millis(50))
                .min(deadline);
            let _ = tokio::time::timeout_at(abort_deadline, async {
                for handle in &mut remaining {
                    if let Err(err) = handle.await {
                        if err.is_panic() {
                            error!(
                                error = %err,
                                "Background async worker panicked during shutdown abort"
                            );
                        }
                    }
                }
            })
            .await;
        }

        // Register predecessor handoff token BEFORE unexporting or releasing bus_name so a
        // replacement racing to acquire bus_name immediately sees the in-flight cleanup (`M8-HANDOFF-02`).
        let handoff_guard = register_in_flight_shutdown(&self.bus_name);

        // Unexport objects and release the public well-known name BEFORE slow hardware cleanup
        // so clients/shared connections observe clean D-Bus teardown even under tight timeouts,
        // while bounding D-Bus teardown so a stalled dbus-daemon cannot starve hardware restore.
        let dbus_remaining = deadline.saturating_duration_since(tokio::time::Instant::from_std(
            ucc_hardware::traits::RealClock.now(),
        ));
        let dbus_step_budget = (dbus_remaining / 4)
            .min(Duration::from_secs(2))
            .max(Duration::from_millis(50).min(dbus_remaining));
        let unreg_deadline =
            (tokio::time::Instant::from_std(ucc_hardware::traits::RealClock.now())
                + dbus_step_budget)
                .min(deadline);
        let _ =
            tokio::time::timeout_at(unreg_deadline, unregister_uccd_paths(&self.connection)).await;
        if tokio::time::Instant::from_std(ucc_hardware::traits::RealClock.now()) < deadline {
            let rel_deadline =
                (tokio::time::Instant::from_std(ucc_hardware::traits::RealClock.now())
                    + dbus_step_budget)
                    .min(deadline);
            let _ = tokio::time::timeout_at(
                rel_deadline,
                self.connection.release_name(self.bus_name.as_str()),
            )
            .await;
            if self.bus_name == ucc_dbus::DBUS_SERVICE {
                let alt_deadline =
                    (tokio::time::Instant::from_std(ucc_hardware::traits::RealClock.now())
                        + dbus_step_budget)
                        .min(deadline);
                let _ = tokio::time::timeout_at(
                    alt_deadline,
                    self.connection.release_name(ucc_dbus::DBUS_SERVICE_ALT),
                )
                .await;
            }
        }

        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let backend_timeout = Arc::clone(&self.backend);
        let backend = self.backend;
        let os_workers = self.os_workers;
        let total_budget = deadline.saturating_duration_since(tokio::time::Instant::from_std(
            ucc_hardware::traits::RealClock.now(),
        ));
        let join_deadline = backend.clock.now() + total_budget;
        let headroom = if total_budget >= Duration::from_secs(3) {
            Duration::from_millis(1500)
        } else {
            total_budget / 5
        };
        let drain_deadline = backend.clock.now() + total_budget.saturating_sub(headroom);
        let handoff_guard_slot = Arc::new(std::sync::Mutex::new(Some(handoff_guard)));
        let thread_guard_slot = Arc::clone(&handoff_guard_slot);
        match std::thread::Builder::new()
            .name("uccd-shutdown".to_string())
            .spawn(move || {
                if let Some(guard) = thread_guard_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    run_shutdown_worker_body(
                        backend.as_ref(),
                        drain_deadline,
                        join_deadline,
                        os_workers,
                        guard,
                        "predecessor cleanup",
                    );
                }
                let _ = done_tx.send(());
            }) {
            Ok(handle) => {
                if tokio::time::timeout_at(deadline, done_rx).await.is_err() {
                    backend_timeout.mark_shutdown_wait_expired();
                    error!(
                        "Timed out after {:?} waiting for hardware shutdown/fan-auto restore; continuing exit",
                        timeout
                    );
                } else {
                    let _ = handle.join();
                }
            }
            Err(err) => {
                warn!("Failed to spawn detached shutdown thread ({err}); executing minimal synchronous EC handoff");
                backend_timeout.emergency_ec_handoff();
                if let Some(guard) = handoff_guard_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    guard.fail(format!("failed to spawn shutdown thread: {err}"));
                }
            }
        }
    }
}

#[cfg(unix)]
async fn next_backend_signal(
    rx: Option<&mut broadcast::Receiver<DbusSignalEvent>>,
) -> Result<DbusSignalEvent, broadcast::error::RecvError> {
    let Some(rx) = rx else {
        return std::future::pending().await;
    };
    rx.recv().await
}

#[cfg(unix)]
async fn next_signal_opt(
    stream: Option<&mut std::pin::Pin<Box<zbus::proxy::SignalStream<'_>>>>,
) -> Option<zbus::Message> {
    let Some(s) = stream else {
        return std::future::pending().await;
    };
    std::future::poll_fn(|cx| s.as_mut().poll_next(cx)).await
}

#[cfg(unix)]
fn has_invalidated_property(
    msg: &zbus::Message,
    expected_iface: &str,
    expected_prop: &str,
) -> bool {
    let Ok((iface, _changed, invalidated)): Result<
        (
            String,
            HashMap<String, zbus::zvariant::OwnedValue>,
            Vec<String>,
        ),
        _,
    > = msg.body().deserialize() else {
        return false;
    };
    iface == expected_iface && invalidated.iter().any(|p| p == expected_prop)
}

#[cfg(unix)]
fn extract_lid_closed_change(
    msg: &zbus::Message,
    expected_iface: &str,
    expected_prop: &str,
) -> Option<bool> {
    let (iface, changed, _invalidated): (
        String,
        HashMap<String, zbus::zvariant::OwnedValue>,
        Vec<String>,
    ) = msg.body().deserialize().ok()?;
    if iface != expected_iface {
        return None;
    }
    let val = changed.get(expected_prop)?;
    bool::try_from(val).ok()
}

#[cfg(unix)]
const LOGIND_DBUS_CALL_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(unix)]
enum DbusCallOutcome<T> {
    Stopped,
    TimedOut,
    Done(T),
}

#[cfg(unix)]
async fn await_dbus_or_stop<F, T>(stop_rx: &mut watch::Receiver<bool>, fut: F) -> DbusCallOutcome<T>
where
    F: std::future::Future<Output = T>,
{
    if *stop_rx.borrow() {
        return DbusCallOutcome::Stopped;
    }
    tokio::select! {
        biased;
        _ = stop_rx.changed() => DbusCallOutcome::Stopped,
        res = tokio::time::timeout(LOGIND_DBUS_CALL_TIMEOUT, fut) => match res {
            Ok(val) => DbusCallOutcome::Done(val),
            Err(_) => DbusCallOutcome::TimedOut,
        }
    }
}

#[cfg(unix)]
async fn acquire_sleep_delay_inhibitor(
    login_proxy: &zbus::Proxy<'_>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Option<Option<zbus::zvariant::OwnedFd>> {
    match await_dbus_or_stop(
        stop_rx,
        login_proxy.call::<_, _, zbus::zvariant::OwnedFd>(
            "Inhibit",
            &(
                "sleep",
                "uccd",
                "Saving hardware state before system suspend",
                "delay",
            ),
        ),
    )
    .await
    {
        DbusCallOutcome::Stopped => None,
        DbusCallOutcome::TimedOut => {
            warn!("Timed out acquiring logind sleep delay inhibitor");
            Some(None)
        }
        DbusCallOutcome::Done(Ok(fd)) => Some(Some(fd)),
        DbusCallOutcome::Done(Err(err)) => {
            warn!("Failed to acquire logind sleep delay inhibitor: {err}");
            Some(None)
        }
    }
}

#[cfg(unix)]
async fn sync_lid_inhibitor(
    login_proxy: &zbus::Proxy<'_>,
    backend: &Arc<LiveUccdBackend>,
    inhibitor_fd: &mut Option<zbus::zvariant::OwnedFd>,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    let want_inhibit = backend.should_inhibit_lid_switch();
    if want_inhibit && inhibitor_fd.is_none() {
        match await_dbus_or_stop(
            stop_rx,
            login_proxy.call::<_, _, zbus::zvariant::OwnedFd>(
                "Inhibit",
                &(
                    "handle-lid-switch",
                    "uccd",
                    "Managing configured lid-switch power policy",
                    "block",
                ),
            ),
        )
        .await
        {
            DbusCallOutcome::Stopped => return true,
            DbusCallOutcome::TimedOut => {
                warn!("Timed out acquiring logind handle-lid-switch inhibitor");
            }
            DbusCallOutcome::Done(Ok(fd)) => *inhibitor_fd = Some(fd),
            DbusCallOutcome::Done(Err(err)) => {
                warn!("Failed to acquire logind handle-lid-switch inhibitor: {err}");
            }
        }
    } else if !want_inhibit && inhibitor_fd.is_some() {
        *inhibitor_fd = None;
    }
    false
}

#[cfg(unix)]
async fn seed_lid_state_blocking(
    backend: &Arc<LiveUccdBackend>,
    closed: bool,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    let b = Arc::clone(backend);
    let hw_fut = tokio::time::timeout(
        Duration::from_secs(4),
        run_detached_blocking_value_guarded("uccd-lid-seed", &LID_SEED_IN_FLIGHT, move || {
            let Some(_g) = b.enter_worker_hw_op() else {
                return;
            };
            b.seed_initial_lid_state(closed);
        }),
    );
    tokio::select! {
        biased;
        _ = stop_rx.changed() => true,
        res = hw_fut => {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if err.contains("already in flight") {
                        debug!("Lid seed worker uccd-lid-seed skipped: {err}");
                    } else {
                        error!("Lid seed worker uccd-lid-seed failed: {err}");
                    }
                }
                Err(_) => {
                    warn!("Timed out waiting for uccd-lid-seed after 4s");
                }
            }
            false
        }
    }
}

#[cfg(unix)]
async fn handle_lid_change(
    login_proxy: &zbus::Proxy<'_>,
    backend: &Arc<LiveUccdBackend>,
    closed: bool,
    holds_inhibitor: bool,
    stop_rx: &mut watch::Receiver<bool>,
) {
    let b = Arc::clone(backend);
    let hw_fut = tokio::time::timeout(
        Duration::from_secs(4),
        run_detached_blocking_value_guarded("uccd-lid-hw", &LID_HW_IN_FLIGHT, move || {
            let _g = b.enter_worker_hw_op()?;
            let transitioned = b.on_lid_state_changed(closed);
            if transitioned && closed && holds_inhibitor {
                Some(b.evaluate_lid_close_action())
            } else {
                None
            }
        }),
    );
    let action = tokio::select! {
        biased;
        _ = stop_rx.changed() => return,
        res = hw_fut => match res {
            Ok(Ok(act)) => act,
            Ok(Err(err)) => {
                if err.contains("already in flight") {
                    debug!("Lid hardware worker uccd-lid-hw skipped: {err}");
                } else {
                    error!("Lid hardware worker uccd-lid-hw failed: {err}");
                }
                None
            }
            Err(_) => {
                warn!("Timed out waiting for uccd-lid-hw after 4s");
                None
            }
        },
    };

    let Some(action) = action else {
        return;
    };
    match action {
        crate::lid::LidSourceAction::Suspend => {
            match await_dbus_or_stop(stop_rx, login_proxy.call::<_, _, ()>("Suspend", &(false,)))
                .await
            {
                DbusCallOutcome::Done(Err(err)) => {
                    warn!("logind Suspend on lid close failed: {err}")
                }
                DbusCallOutcome::TimedOut => warn!("logind Suspend on lid close timed out"),
                _ => {}
            }
        }
        crate::lid::LidSourceAction::Hibernate => {
            match await_dbus_or_stop(
                stop_rx,
                login_proxy.call::<_, _, ()>("Hibernate", &(false,)),
            )
            .await
            {
                DbusCallOutcome::Done(Err(err)) => {
                    warn!("logind Hibernate on lid close failed: {err}")
                }
                DbusCallOutcome::TimedOut => warn!("logind Hibernate on lid close timed out"),
                _ => {}
            }
        }
        crate::lid::LidSourceAction::PowerOff => {
            match await_dbus_or_stop(stop_rx, login_proxy.call::<_, _, ()>("PowerOff", &(false,)))
                .await
            {
                DbusCallOutcome::Done(Err(err)) => {
                    warn!("logind PowerOff on lid close failed: {err}")
                }
                DbusCallOutcome::TimedOut => warn!("logind PowerOff on lid close timed out"),
                _ => {}
            }
        }
        crate::lid::LidSourceAction::Lock => {
            match await_dbus_or_stop(stop_rx, login_proxy.call::<_, _, ()>("LockSessions", &()))
                .await
            {
                DbusCallOutcome::Done(Err(err)) => {
                    warn!("logind LockSessions on lid close failed: {err}")
                }
                DbusCallOutcome::TimedOut => warn!("logind LockSessions on lid close timed out"),
                _ => {}
            }
        }
        crate::lid::LidSourceAction::Ignore | crate::lid::LidSourceAction::ScreenOff => {}
    }
}

#[cfg(unix)]
struct SleepOpRequest {
    epoch: u64,
    sleeping: bool,
    done_tx: tokio::sync::oneshot::Sender<()>,
}

#[cfg(unix)]
struct SleepWorkerState {
    pending: Option<SleepOpRequest>,
    stop: bool,
}

#[cfg(unix)]
/// Single dedicated OS worker thread serializing `PrepareForSleep` suspend/resume transitions
/// across logind monitor sessions so timeouts or session restarts cannot pile up detached threads
/// or race on `sleep_op_lock` (`R8-P1-2`, `R8-P2-2`, `R8-P3-2`).
struct SleepWorker {
    shared: Arc<(Mutex<SleepWorkerState>, Condvar)>,
    exited: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl SleepWorker {
    fn spawn(backend: &Arc<LiveUccdBackend>) -> Result<Self, String> {
        let shared = Arc::new((
            Mutex::new(SleepWorkerState {
                pending: None,
                stop: false,
            }),
            Condvar::new(),
        ));
        let exited = Arc::new((Mutex::new(false), Condvar::new()));
        let w_shared = Arc::clone(&shared);
        let w_exited = Arc::clone(&exited);
        let b = Arc::clone(backend);
        let handle = std::thread::Builder::new()
            .name("uccd-sleep-hw".to_string())
            .spawn(move || {
                struct ExitGuard(Arc<(Mutex<bool>, Condvar)>);
                impl Drop for ExitGuard {
                    fn drop(&mut self) {
                        let (lock, cvar) = &*self.0;
                        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *done = true;
                        cvar.notify_all();
                    }
                }
                let _exit_guard = ExitGuard(w_exited);
                loop {
                    let op = {
                        let (lock, cvar) = &*w_shared;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.pending.is_none() && !guard.stop {
                            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if guard.stop && guard.pending.is_none() {
                            break;
                        }
                        guard.pending.take()
                    };
                    if let Some(op) = op {
                        if let Some(_g) = b.enter_worker_hw_op() {
                            let res =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if op.sleeping {
                                        b.on_system_suspend_epoch_from_worker(op.epoch);
                                    } else {
                                        b.on_system_resume_epoch(op.epoch);
                                    }
                                }));
                            if let Err(payload) = res {
                                let panic_msg = format_panic_payload(payload);
                                error!(
                                    epoch = op.epoch,
                                    sleeping = op.sleeping,
                                    panic = %panic_msg,
                                    "uccd-sleep-hw panicked while handling PrepareForSleep epoch"
                                );
                                if !op.sleeping {
                                    b.recover_from_failed_resume(op.epoch);
                                }
                            }
                        }
                        let _ = op.done_tx.send(());
                    }
                }
            })
            .map_err(|err| format!("Failed spawning uccd-sleep-hw: {err}"))?;
        Ok(Self {
            shared,
            exited,
            handle: Some(handle),
        })
    }

    fn submit(&self, epoch: u64, sleeping: bool) -> tokio::sync::oneshot::Receiver<()> {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending = Some(SleepOpRequest {
            epoch,
            sleeping,
            done_tx,
        });
        cvar.notify_one();
        done_rx
    }

    fn cancel_pending(&self, epoch: u64) {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.pending.as_ref().is_some_and(|op| op.epoch == epoch) {
            guard.pending = None;
        }
    }

    fn is_exited(&self) -> bool {
        let (lock, _) = &*self.exited;
        *lock.lock().unwrap_or_else(|e| e.into_inner())
            || self.handle.as_ref().is_some_and(|h| h.is_finished())
    }
}

#[cfg(unix)]
impl Drop for SleepWorker {
    fn drop(&mut self) {
        let already_finished = self.is_exited();
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stop = true;
            guard.pending = None;
            cvar.notify_all();
        }
        let finished = if already_finished {
            true
        } else {
            let (lock, cvar) = &*self.exited;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !*done {
                let (d, _) = cvar
                    .wait_timeout(done, Duration::from_millis(25))
                    .unwrap_or_else(|e| e.into_inner());
                done = d;
            }
            *done
        };
        if finished {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        } else if self.handle.is_some() {
            warn!("SleepWorker did not exit within 25 ms during drop; detaching worker handle");
        }
    }
}

#[cfg(unix)]
/// Best-effort systemd-logind & UPower monitor handling `PrepareForSleep` resume notifications,
/// `handle-lid-switch` inhibitor coordination (`ISSUE-03`), and lid keyboard/cooler lighting (`M8.10`).
async fn run_logind_monitor_loop(
    connection: zbus::Connection,
    backend: Arc<LiveUccdBackend>,
    stop_rx: &mut watch::Receiver<bool>,
) {
    let mut sleep_worker: Option<SleepWorker> = None;
    let mut backoff = Duration::from_secs(1);
    while !*stop_rx.borrow() {
        let session_started = ucc_hardware::traits::RealClock.now();
        let exited_on_stop =
            run_logind_monitor_session(&connection, &backend, &mut sleep_worker, stop_rx).await;
        if exited_on_stop || *stop_rx.borrow() {
            break;
        }
        if ucc_hardware::traits::RealClock.elapsed_since(session_started) >= Duration::from_secs(30)
        {
            backoff = Duration::from_secs(1);
        }
        tokio::select! {
            biased;
            _ = stop_rx.changed() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        tracing::debug!(
            backoff_secs = backoff.as_secs(),
            "logind/UPower monitor session ended; retrying"
        );
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

#[cfg(unix)]
async fn run_logind_monitor_session(
    connection: &zbus::Connection,
    backend: &Arc<LiveUccdBackend>,
    sleep_worker: &mut Option<SleepWorker>,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    let login_proxy_builder = match zbus::proxy::Builder::<zbus::Proxy<'_>>::new(connection)
        .destination("org.freedesktop.login1")
        .and_then(|b| b.path("/org/freedesktop/login1"))
        .and_then(|b| b.interface("org.freedesktop.login1.Manager"))
    {
        Ok(b) => b.cache_properties(zbus::proxy::CacheProperties::No),
        Err(err) => {
            tracing::debug!(error = %err, "Failed configuring org.freedesktop.login1 proxy builder");
            return false;
        }
    };
    let login_proxy = match await_dbus_or_stop(stop_rx, login_proxy_builder.build()).await {
        DbusCallOutcome::Stopped => return true,
        DbusCallOutcome::Done(Ok(p)) => p,
        DbusCallOutcome::TimedOut => {
            tracing::debug!("Timed out building org.freedesktop.login1 proxy");
            return false;
        }
        DbusCallOutcome::Done(Err(err)) => {
            tracing::debug!(error = %err, "Failed building org.freedesktop.login1 proxy");
            return false;
        }
    };

    match await_dbus_or_stop(stop_rx, login_proxy.get_property::<bool>("LidClosed")).await {
        DbusCallOutcome::Stopped => return true,
        DbusCallOutcome::Done(Ok(closed)) => {
            if seed_lid_state_blocking(backend, closed, stop_rx).await {
                return true;
            }
        }
        DbusCallOutcome::TimedOut => {
            tracing::debug!("Timed out reading initial login1 LidClosed property");
        }
        DbusCallOutcome::Done(Err(err)) => {
            tracing::debug!(error = %err, "Failed reading initial login1 LidClosed property");
        }
    }

    let mut sig_rx = Some(backend.subscribe_signals());
    let mut inhibitor_fd: Option<zbus::zvariant::OwnedFd> = None;

    let sleep_stream =
        match await_dbus_or_stop(stop_rx, login_proxy.receive_signal("PrepareForSleep")).await {
            DbusCallOutcome::Stopped => return true,
            DbusCallOutcome::Done(Ok(s)) => s,
            DbusCallOutcome::TimedOut => {
                tracing::debug!("Timed out subscribing to login1 PrepareForSleep");
                return false;
            }
            DbusCallOutcome::Done(Err(err)) => {
                tracing::debug!(error = %err, "Failed subscribing to login1 PrepareForSleep");
                return false;
            }
        };
    let Some(mut sleep_inhibitor_fd) = acquire_sleep_delay_inhibitor(&login_proxy, stop_rx).await
    else {
        return true;
    };
    let mut sleep_stream = std::pin::pin!(sleep_stream);

    let mut login_props_stream = match await_dbus_or_stop(
        stop_rx,
        zbus::Proxy::new(
            connection,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.DBus.Properties",
        ),
    )
    .await
    {
        DbusCallOutcome::Stopped => return true,
        DbusCallOutcome::Done(Ok(p)) => {
            match await_dbus_or_stop(stop_rx, p.receive_signal("PropertiesChanged")).await {
                DbusCallOutcome::Stopped => return true,
                DbusCallOutcome::Done(Ok(s)) => Some(Box::pin(s)),
                DbusCallOutcome::TimedOut => {
                    tracing::debug!("Timed out subscribing to login1 PropertiesChanged");
                    None
                }
                DbusCallOutcome::Done(Err(err)) => {
                    tracing::debug!(error = %err, "Failed subscribing to login1 PropertiesChanged");
                    None
                }
            }
        }
        DbusCallOutcome::TimedOut => {
            tracing::debug!("Timed out creating login1 Properties proxy");
            None
        }
        DbusCallOutcome::Done(Err(err)) => {
            tracing::debug!(error = %err, "Failed creating login1 Properties proxy");
            None
        }
    };

    let mut upower_props_stream = match await_dbus_or_stop(
        stop_rx,
        zbus::Proxy::new(
            connection,
            "org.freedesktop.UPower",
            "/org/freedesktop/UPower",
            "org.freedesktop.DBus.Properties",
        ),
    )
    .await
    {
        DbusCallOutcome::Stopped => return true,
        DbusCallOutcome::Done(Ok(p)) => {
            match await_dbus_or_stop(stop_rx, p.receive_signal("PropertiesChanged")).await {
                DbusCallOutcome::Stopped => return true,
                DbusCallOutcome::Done(Ok(s)) => Some(Box::pin(s)),
                DbusCallOutcome::TimedOut => {
                    tracing::debug!("Timed out subscribing to UPower PropertiesChanged");
                    None
                }
                DbusCallOutcome::Done(Err(err)) => {
                    tracing::debug!(error = %err, "Failed subscribing to UPower PropertiesChanged");
                    None
                }
            }
        }
        DbusCallOutcome::TimedOut => {
            tracing::debug!("Timed out creating UPower Properties proxy");
            None
        }
        DbusCallOutcome::Done(Err(err)) => {
            tracing::debug!(error = %err, "Failed creating UPower Properties proxy");
            None
        }
    };

    let mut login_noc_stream = match await_dbus_or_stop(
        stop_rx,
        zbus::fdo::DBusProxy::new(connection),
    )
    .await
    {
        DbusCallOutcome::Stopped => return true,
        DbusCallOutcome::Done(Ok(p)) => match await_dbus_or_stop(
            stop_rx,
            p.receive_name_owner_changed_with_args(&[(0, "org.freedesktop.login1")]),
        )
        .await
        {
            DbusCallOutcome::Stopped => return true,
            DbusCallOutcome::Done(Ok(s)) => Some(Box::pin(s)),
            DbusCallOutcome::TimedOut => {
                tracing::debug!("Timed out subscribing to login1 NameOwnerChanged");
                None
            }
            DbusCallOutcome::Done(Err(err)) => {
                tracing::debug!(error = %err, "Failed subscribing to login1 NameOwnerChanged");
                None
            }
        },
        DbusCallOutcome::TimedOut => {
            tracing::debug!("Timed out creating DBusProxy for login1 NameOwnerChanged");
            None
        }
        DbusCallOutcome::Done(Err(err)) => {
            tracing::debug!(error = %err, "Failed creating DBusProxy for login1 NameOwnerChanged");
            None
        }
    };

    if (login_props_stream.is_some() || upower_props_stream.is_some())
        && sync_lid_inhibitor(&login_proxy, backend, &mut inhibitor_fd, stop_rx).await
    {
        return true;
    }

    if sleep_worker.as_ref().is_none_or(SleepWorker::is_exited) {
        *sleep_worker = None;
        match SleepWorker::spawn(backend) {
            Ok(w) => *sleep_worker = Some(w),
            Err(err) => {
                error!("{err}");
                return false;
            }
        }
    }

    let mut in_sleep_suspend = false;
    let mut sleep_inhibitor_retry_backoff = Duration::from_secs(2);
    let mut sleep_inhibitor_retry_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> =
        if sleep_inhibitor_fd.is_none() {
            Some(Box::pin(tokio::time::sleep(sleep_inhibitor_retry_backoff)))
        } else {
            None
        };
    let mut exited_on_stop = false;
    loop {
        if *stop_rx.borrow() {
            exited_on_stop = true;
            break;
        }
        tokio::select! {
            biased;
            _ = stop_rx.changed() => {
                exited_on_stop = true;
                break;
            }
            maybe_sig = std::future::poll_fn(|cx| sleep_stream.as_mut().poll_next(cx)) => {
                let Some(msg) = maybe_sig else { break; };
                if let Ok((sleeping,)) = msg.body().deserialize::<(bool,)>() {
                    if sleep_worker.as_ref().is_none_or(SleepWorker::is_exited) {
                        *sleep_worker = None;
                        match SleepWorker::spawn(backend) {
                            Ok(w) => *sleep_worker = Some(w),
                            Err(err) => {
                                error!("{err}");
                                if sleeping {
                                    in_sleep_suspend = true;
                                    sleep_inhibitor_retry_sleep = None;
                                    let fallback_epoch = backend.begin_sleep_epoch();
                                    backend.mark_suspending_immediate();
                                    let b_fallback = Arc::clone(backend);
                                    let suspend_timeout = Duration::from_millis(
                                        SUSPEND_TEARDOWN_TIMEOUT_MS.load(Ordering::SeqCst).max(1),
                                    );
                                    let fallback_task = tokio::task::spawn_blocking(move || {
                                        if let Some(_g) = b_fallback.enter_worker_hw_op() {
                                            b_fallback
                                                .on_system_suspend_epoch_from_worker(fallback_epoch);
                                        }
                                    });
                                    let prep = tokio::time::timeout(suspend_timeout, fallback_task);
                                    tokio::select! {
                                        biased;
                                        _ = stop_rx.changed() => {
                                            backend.begin_sleep_epoch();
                                            sleep_inhibitor_fd = None;
                                            exited_on_stop = true;
                                            break;
                                        }
                                        res = prep => {
                                            match res {
                                                Ok(Ok(())) => {}
                                                Ok(Err(join_err)) => {
                                                    warn!("fallback suspend teardown task failed: {join_err}");
                                                }
                                                Err(_) => {
                                                    backend.begin_sleep_epoch();
                                                    warn!(
                                                        "fallback suspend teardown timed out after {}ms; releasing sleep inhibitor",
                                                        suspend_timeout.as_millis()
                                                    );
                                                }
                                            }
                                            sleep_inhibitor_fd = None;
                                        }
                                    }
                                } else {
                                    in_sleep_suspend = false;
                                    let recovery_epoch = backend.begin_sleep_epoch();
                                    backend.recover_from_failed_resume(recovery_epoch);
                                    if sleep_inhibitor_fd.is_none() {
                                        sleep_inhibitor_retry_backoff = Duration::from_secs(2);
                                        sleep_inhibitor_retry_sleep = Some(Box::pin(
                                            tokio::time::sleep(sleep_inhibitor_retry_backoff),
                                        ));
                                    }
                                }
                                continue;
                            }
                        }
                    }
                    let Some(ref w) = *sleep_worker else {
                        continue;
                    };
                    let b = Arc::clone(backend);
                    let epoch = b.begin_sleep_epoch();
                    if sleeping {
                        in_sleep_suspend = true;
                        sleep_inhibitor_retry_sleep = None;
                        // F-28: Immediately mark suspending and engage the P0 arbiter fence BEFORE
                        // offloading hardware teardown so long-running P1-P4 mutations abort/reject
                        // and P0 fencing is guaranteed active before releasing `sleep_inhibitor_fd`.
                        b.mark_suspending_immediate();
                        let suspend_timeout = Duration::from_millis(
                            SUSPEND_TEARDOWN_TIMEOUT_MS.load(Ordering::SeqCst).max(1),
                        );
                        let done_rx = w.submit(epoch, true);
                        let prep = tokio::time::timeout(suspend_timeout, done_rx);
                        tokio::select! {
                            biased;
                            _ = stop_rx.changed() => {
                                if let Some(ref w) = *sleep_worker {
                                    w.cancel_pending(epoch);
                                }
                                b.begin_sleep_epoch();
                                sleep_inhibitor_fd = None;
                                exited_on_stop = true;
                                break;
                            }
                            res = prep => {
                                match res {
                                    Ok(Ok(())) => {}
                                    Ok(Err(_)) => {
                                        *sleep_worker = None;
                                        error!(
                                            epoch,
                                            "PrepareForSleep(true) hardware teardown worker channel closed"
                                        );
                                    }
                                    Err(_) => {
                                        // R8-P1-2: Invalidate the timed-out epoch and cancel any unstarted
                                        // pending op so a stalled worker acquiring `sleep_op_lock` late
                                        // cannot race with a subsequent resume/sleep transition.
                                        if let Some(ref w) = *sleep_worker {
                                            w.cancel_pending(epoch);
                                        }
                                        b.begin_sleep_epoch();
                                        warn!(
                                            epoch,
                                            timeout_ms = suspend_timeout.as_millis() as u64,
                                            "PrepareForSleep(true) hardware teardown timed out after {suspend_timeout:?}; P0 fence remains active before releasing sleep inhibitor"
                                        );
                                    }
                                }
                            }
                        }
                        sleep_inhibitor_fd = None;
                    } else {
                        in_sleep_suspend = false;
                        let done_rx = w.submit(epoch, false);
                        let resume = tokio::time::timeout(Duration::from_secs(4), done_rx);
                        tokio::select! {
                            biased;
                            _ = stop_rx.changed() => {
                                if let Some(ref w) = *sleep_worker {
                                    w.cancel_pending(epoch);
                                }
                                b.begin_sleep_epoch();
                                exited_on_stop = true;
                                break;
                            }
                            res = resume => {
                                match res {
                                    Ok(Ok(())) => {}
                                    Ok(Err(_)) => {
                                        *sleep_worker = None;
                                        let recovery_epoch = b.begin_sleep_epoch();
                                        b.recover_from_failed_resume(recovery_epoch);
                                        error!(
                                            epoch,
                                            "PrepareForSleep(false) hardware resume worker channel closed; armed watchdog resume recovery"
                                        );
                                    }
                                    Err(_) => {
                                        // R8-P1-2 / W2-P0-1: Invalidate the timed-out epoch, cancel any unstarted
                                        // pending op, and arm watchdog resume recovery so uccd cannot stay locked.
                                        if let Some(ref w) = *sleep_worker {
                                            w.cancel_pending(epoch);
                                        }
                                        let recovery_epoch = b.begin_sleep_epoch();
                                        b.recover_from_failed_resume(recovery_epoch);
                                        warn!(
                                            epoch,
                                            "PrepareForSleep(false) hardware resume worker timed out after 4s; armed watchdog resume recovery"
                                        );
                                    }
                                }
                            }
                        }
                        if sleep_inhibitor_fd.is_none() {
                            match acquire_sleep_delay_inhibitor(&login_proxy, stop_rx).await {
                                Some(fd) => {
                                    sleep_inhibitor_fd = fd;
                                    if sleep_inhibitor_fd.is_some() {
                                        sleep_inhibitor_retry_backoff = Duration::from_secs(2);
                                        sleep_inhibitor_retry_sleep = None;
                                    } else {
                                        sleep_inhibitor_retry_backoff = Duration::from_secs(2);
                                        sleep_inhibitor_retry_sleep = Some(Box::pin(
                                            tokio::time::sleep(sleep_inhibitor_retry_backoff),
                                        ));
                                    }
                                }
                                None => {
                                    exited_on_stop = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            maybe_noc = async {
                match login_noc_stream.as_mut() {
                    Some(stream) => std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await,
                    None => std::future::pending().await,
                }
            } => {
                let Some(msg) = maybe_noc else {
                    login_noc_stream = None;
                    continue;
                };
                if let Ok(args) = msg.args() {
                    if args.new_owner.as_ref().is_some_and(|o| !o.is_empty()) {
                        // Drop stale inhibitor FDs from the previous logind instance before
                        // re-acquiring so sync_lid_inhibitor does not keep a dead FD.
                        drop(sleep_inhibitor_fd.take());
                        inhibitor_fd = None;
                        match await_dbus_or_stop(
                            stop_rx,
                            login_proxy.get_property::<bool>("LidClosed"),
                        )
                        .await
                        {
                            DbusCallOutcome::Stopped => {
                                exited_on_stop = true;
                                break;
                            }
                            DbusCallOutcome::Done(Ok(closed)) => {
                                if seed_lid_state_blocking(backend, closed, stop_rx).await {
                                    exited_on_stop = true;
                                    break;
                                }
                            }
                            DbusCallOutcome::TimedOut => {
                                tracing::debug!("Timed out reading login1 LidClosed after NameOwnerChanged");
                            }
                            DbusCallOutcome::Done(Err(err)) => {
                                tracing::debug!(error = %err, "Failed reading login1 LidClosed after NameOwnerChanged");
                            }
                        }
                        if !in_sleep_suspend {
                            match acquire_sleep_delay_inhibitor(&login_proxy, stop_rx).await {
                                Some(fd) => {
                                    sleep_inhibitor_fd = fd;
                                    if sleep_inhibitor_fd.is_some() {
                                        sleep_inhibitor_retry_backoff = Duration::from_secs(2);
                                        sleep_inhibitor_retry_sleep = None;
                                    } else {
                                        sleep_inhibitor_retry_backoff = Duration::from_secs(2);
                                        sleep_inhibitor_retry_sleep = Some(Box::pin(
                                            tokio::time::sleep(sleep_inhibitor_retry_backoff),
                                        ));
                                    }
                                }
                                None => {
                                    exited_on_stop = true;
                                    break;
                                }
                            }
                        }
                        if (login_props_stream.is_some() || upower_props_stream.is_some())
                            && sync_lid_inhibitor(
                                &login_proxy,
                                backend,
                                &mut inhibitor_fd,
                                stop_rx,
                            )
                            .await
                        {
                            exited_on_stop = true;
                            break;
                        }
                    }
                }
            }
            _ = async {
                match sleep_inhibitor_retry_sleep.as_mut() {
                    Some(sleep) => sleep.as_mut().await,
                    None => std::future::pending().await,
                }
            } => {
                sleep_inhibitor_retry_sleep = None;
                if !in_sleep_suspend && sleep_inhibitor_fd.is_none() {
                    match acquire_sleep_delay_inhibitor(&login_proxy, stop_rx).await {
                        Some(fd) => {
                            sleep_inhibitor_fd = fd;
                            if sleep_inhibitor_fd.is_some() {
                                sleep_inhibitor_retry_backoff = Duration::from_secs(2);
                                sleep_inhibitor_retry_sleep = None;
                            } else {
                                sleep_inhibitor_retry_backoff =
                                    (sleep_inhibitor_retry_backoff * 2).min(Duration::from_secs(60));
                                sleep_inhibitor_retry_sleep = Some(Box::pin(
                                    tokio::time::sleep(sleep_inhibitor_retry_backoff),
                                ));
                            }
                        }
                        None => {
                            exited_on_stop = true;
                            break;
                        }
                    }
                }
            }
            recv = next_backend_signal(sig_rx.as_mut()) => {
                match recv {
                    Ok(
                        DbusSignalEvent::PowerDeviceStatusChanged { .. }
                        | DbusSignalEvent::ProfileChanged { .. },
                    )
                    | Err(broadcast::error::RecvError::Lagged(_)) => {
                        if login_props_stream.is_some() || upower_props_stream.is_some() {
                            if sync_lid_inhibitor(
                                &login_proxy,
                                backend,
                                &mut inhibitor_fd,
                                stop_rx,
                            )
                            .await
                            {
                                exited_on_stop = true;
                                break;
                            }
                        } else {
                            inhibitor_fd = None;
                        }
                    }
                    Ok(DbusSignalEvent::LockSessionsRequested) => {
                        match await_dbus_or_stop(
                            stop_rx,
                            login_proxy.call::<_, _, ()>("LockSessions", &()),
                        )
                        .await
                        {
                            DbusCallOutcome::Stopped => {
                                exited_on_stop = true;
                                break;
                            }
                            DbusCallOutcome::TimedOut => {
                                warn!("logind LockSessions fallback for WMI lock_screen timed out");
                            }
                            DbusCallOutcome::Done(Err(err)) => {
                                warn!("logind LockSessions fallback for WMI lock_screen failed: {err}");
                            }
                            DbusCallOutcome::Done(Ok(())) => {}
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        sig_rx = None;
                    }
                }
            }
            maybe_msg = next_signal_opt(login_props_stream.as_mut()) => {
                let Some(msg) = maybe_msg else {
                    login_props_stream = None;
                    if upower_props_stream.is_none() {
                        inhibitor_fd = None;
                    }
                    continue;
                };
                if let Some(closed) = extract_lid_closed_change(&msg, "org.freedesktop.login1.Manager", "LidClosed") {
                    handle_lid_change(&login_proxy, backend, closed, inhibitor_fd.is_some(), stop_rx).await;
                }
            }
            maybe_msg = next_signal_opt(upower_props_stream.as_mut()) => {
                let Some(msg) = maybe_msg else {
                    upower_props_stream = None;
                    if login_props_stream.is_none() {
                        inhibitor_fd = None;
                    }
                    continue;
                };
                if let Some(closed) = extract_lid_closed_change(&msg, "org.freedesktop.UPower", "LidIsClosed") {
                    handle_lid_change(&login_proxy, backend, closed, inhibitor_fd.is_some(), stop_rx).await;
                }
                if extract_lid_closed_change(&msg, "org.freedesktop.UPower", "OnBattery").is_some()
                    || has_invalidated_property(&msg, "org.freedesktop.UPower", "OnBattery")
                {
                    backend.notify_power_event();
                }
            }
        }
    }
    drop(sleep_inhibitor_fd);
    drop(inhibitor_fd);
    exited_on_stop
}

struct ThermalWarnLimiter {
    cooldown: Duration,
    last_logged: Option<Instant>,
    suppressed: u64,
}

impl ThermalWarnLimiter {
    const fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            last_logged: None,
            suppressed: 0,
        }
    }

    fn record_event(&mut self, clock: &dyn Clock) -> Option<u64> {
        match self.last_logged {
            Some(prev) if clock.elapsed_since(prev) < self.cooldown => {
                self.suppressed = self.suppressed.saturating_add(1);
                None
            }
            _ => {
                let suppressed = self.suppressed;
                self.last_logged = Some(clock.now());
                self.suppressed = 0;
                Some(suppressed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ThermalWarnLimiter;
    use std::time::Duration;
    use ucc_hardware::traits::MockClock;

    #[test]
    fn thermal_warn_limiter_rate_limits_and_reports_suppressed_count() {
        let clock = MockClock::new();
        let mut limiter = ThermalWarnLimiter::new(Duration::from_secs(60));

        assert_eq!(limiter.record_event(&clock), Some(0));
        clock.advance(Duration::from_secs(5));
        assert_eq!(limiter.record_event(&clock), None);
        clock.advance(Duration::from_secs(54));
        assert_eq!(limiter.record_event(&clock), None);

        clock.advance(Duration::from_secs(1));
        assert_eq!(limiter.record_event(&clock), Some(2));
        assert_eq!(limiter.record_event(&clock), None);
    }
}
