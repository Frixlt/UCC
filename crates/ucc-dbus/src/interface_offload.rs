// SPDX-License-Identifier: GPL-3.0-or-later
//! Offload worker pool and sender-liveness helpers extracted from `interface.rs`.

#![forbid(unsafe_code)]

use crate::backend::UccdBackend;
use crate::interface::{acquire_lane_permit, OffloadLane, OffloadLanes};
use std::sync::Arc;
use std::time::Duration;

/// Returns `true` if `req` acquires a `SessionBound` lease or registers a power request
/// that must be tracked for disconnect revocation (`F-27`).
#[must_use]
pub fn acquires_session_bound(req: &ucc_contracts::ActionRequest) -> bool {
    matches!(
        &req.payload,
        ucc_contracts::ActionPayload::Core(
            ucc_contracts::CoreCommand::AcquireLease {
                scope: ucc_contracts::LeaseScope::SessionBound,
                ..
            } | ucc_contracts::CoreCommand::RegisterPowerRequest { .. }
        )
    ) || req
        .lease
        .as_ref()
        .is_some_and(|l| l.scope == ucc_contracts::LeaseScope::SessionBound)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SenderLiveness {
    Alive,
    Disconnected,
    TimedOut,
}

pub(crate) async fn sender_is_alive_with_timeout(
    conn: &zbus::Connection,
    sender: &str,
    timeout: Duration,
) -> SenderLiveness {
    if sender.is_empty() {
        return SenderLiveness::Disconnected;
    }
    if !sender.starts_with(':') {
        return SenderLiveness::Alive;
    }
    let Ok(unique) = zbus::names::BusName::try_from(sender) else {
        return SenderLiveness::Disconnected;
    };
    match tokio::time::timeout(timeout, async {
        let proxy = match crate::auth::get_or_create_dbus_proxy(conn).await {
            Ok(p) => p,
            Err(_) => {
                crate::auth::invalidate_dbus_proxy(conn);
                return SenderLiveness::TimedOut;
            }
        };
        match proxy.name_has_owner(unique).await {
            Ok(true) => SenderLiveness::Alive,
            Ok(false) => SenderLiveness::Disconnected,
            Err(e) => {
                if matches!(e, zbus::fdo::Error::ZBus(ref ze) if !matches!(ze, zbus::Error::MethodError(..)))
                {
                    crate::auth::invalidate_dbus_proxy(conn);
                }
                SenderLiveness::TimedOut
            }
        }
    })
    .await
    {
        Ok(liveness) => liveness,
        Err(_) => {
            if timeout >= Duration::from_secs(4) {
                crate::auth::invalidate_dbus_proxy(conn);
            }
            SenderLiveness::TimedOut
        }
    }
}

const MAX_OFFLOAD_WORKERS: usize = 48;
const OFFLOAD_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

struct OffloadPoolState {
    queue: std::collections::VecDeque<Box<dyn FnOnce() + Send + 'static>>,
    idle_workers: usize,
    total_workers: usize,
}

pub(crate) struct OffloadWorkerPool {
    state: std::sync::Mutex<OffloadPoolState>,
    cvar: std::sync::Condvar,
}

impl OffloadWorkerPool {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new(OffloadPoolState {
                queue: std::collections::VecDeque::new(),
                idle_workers: 0,
                total_workers: 0,
            }),
            cvar: std::sync::Condvar::new(),
        })
    }

    pub(crate) fn execute(
        self: &Arc<Self>,
        job: Box<dyn FnOnce() + Send + 'static>,
    ) -> std::io::Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.queue.push_back(job);
        if st.idle_workers >= st.queue.len() {
            drop(st);
            self.cvar.notify_one();
            return Ok(());
        }
        if st.total_workers < MAX_OFFLOAD_WORKERS {
            st.total_workers += 1;
            drop(st);
            let pool = Arc::clone(self);
            if let Err(err) = std::thread::Builder::new()
                .name("uccd-dbus-io".to_string())
                .spawn(move || pool.worker_loop())
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.total_workers = st.total_workers.saturating_sub(1);
                if st.total_workers == 0 {
                    // Drain under the lock and drop outside it so captured oneshot senders
                    // close immediately (failing callers fast) without holding the pool mutex.
                    let dropped = std::mem::take(&mut st.queue);
                    let dropped_jobs = dropped.len();
                    drop(st);
                    tracing::error!(
                        error = %err,
                        dropped_jobs,
                        "Failed to spawn uccd-dbus-io worker; draining pending queue"
                    );
                    drop(dropped);
                    return Err(err);
                }
                tracing::warn!(
                    error = %err,
                    remaining_workers = st.total_workers,
                    "Failed to spawn additional uccd-dbus-io worker; falling back to existing pool"
                );
                drop(st);
                self.cvar.notify_one();
            }
            return Ok(());
        }
        drop(st);
        self.cvar.notify_one();
        Ok(())
    }

    fn worker_loop(self: Arc<Self>) {
        struct WorkerGuard {
            pool: Arc<OffloadWorkerPool>,
            exited_cleanly: bool,
        }
        impl Drop for WorkerGuard {
            fn drop(&mut self) {
                if self.exited_cleanly {
                    return;
                }
                let mut st = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
                st.total_workers = st.total_workers.saturating_sub(1);
                if st.total_workers == 0 && !st.queue.is_empty() {
                    st.total_workers += 1;
                    drop(st);
                    let pool = Arc::clone(&self.pool);
                    if let Err(err) = std::thread::Builder::new()
                        .name("uccd-dbus-io".to_string())
                        .spawn(move || pool.worker_loop())
                    {
                        let mut st = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.total_workers = st.total_workers.saturating_sub(1);
                        if st.total_workers == 0 {
                            // Drain under the lock and drop outside it so captured oneshot senders
                            // close immediately (failing callers fast) without holding the pool mutex.
                            let dropped = std::mem::take(&mut st.queue);
                            let dropped_jobs = dropped.len();
                            drop(st);
                            tracing::error!(
                                error = %err,
                                dropped_jobs,
                                "Failed to spawn replacement uccd-dbus-io worker; draining pending queue"
                            );
                            drop(dropped);
                        } else {
                            tracing::warn!(
                                error = %err,
                                remaining_workers = st.total_workers,
                                "Failed to spawn replacement uccd-dbus-io worker"
                            );
                            drop(st);
                            self.pool.cvar.notify_one();
                        }
                    }
                } else if !st.queue.is_empty() {
                    drop(st);
                    self.pool.cvar.notify_one();
                }
            }
        }
        let mut worker_guard = WorkerGuard {
            pool: Arc::clone(&self),
            exited_cleanly: false,
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(job) = st.queue.pop_front() {
                drop(st);
                job();
                st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            } else {
                st.idle_workers += 1;
                let (guard, timeout_res) = self
                    .cvar
                    .wait_timeout(st, OFFLOAD_WORKER_IDLE_TIMEOUT)
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
                st.idle_workers = st.idle_workers.saturating_sub(1);
                if timeout_res.timed_out() && st.queue.is_empty() {
                    st.total_workers = st.total_workers.saturating_sub(1);
                    worker_guard.exited_cleanly = true;
                    break;
                }
            }
        }
    }
}

use crate::format_panic_payload;

pub(crate) async fn offload_or_impl<B, F, G, R>(
    backend: &Arc<B>,
    lanes: &OffloadLanes,
    lane: OffloadLane,
    label: &'static str,
    live_check: Option<(&zbus::Connection, Option<&str>)>,
    fallback: G,
    f: F,
) -> R
where
    B: UccdBackend,
    F: FnOnce(&B) -> R + Send + 'static,
    G: FnOnce() -> R,
    R: Send + 'static,
{
    let permit = match acquire_lane_permit(lanes, lane, label, live_check, None).await {
        Ok(permit) => permit,
        Err(reason) => {
            tracing::warn!("{reason}");
            return fallback();
        }
    };
    let backend = Arc::clone(backend);
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<R, String>>();
    match lanes.pool.execute(Box::new(move || {
        let _permit = permit;
        if tx.is_closed() {
            tracing::debug!("{label} offload job cancelled before execution ({lane:?})");
            return;
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&backend)))
            .map_err(format_panic_payload);
        let _ = tx.send(outcome);
    })) {
        Ok(()) => match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(Ok(val))) => val,
            Ok(Ok(Err(panic_msg))) => {
                tracing::error!("{label} offload worker panicked: {panic_msg}");
                fallback()
            }
            Ok(Err(_)) => {
                tracing::error!("{label} offload worker closed channel unexpectedly");
                fallback()
            }
            Err(_) => {
                tracing::error!("{label} offload worker timed out after 30s ({lane:?})");
                fallback()
            }
        },
        Err(err) => {
            tracing::error!("Failed to dispatch {label} offload job: {err}");
            fallback()
        }
    }
}

pub(crate) async fn offload_try_impl<B, F, R>(
    backend: &Arc<B>,
    lanes: &OffloadLanes,
    lane: OffloadLane,
    label: &'static str,
    live_check: Option<(&zbus::Connection, Option<&str>)>,
    deadline: Option<std::time::Instant>,
    f: F,
) -> Result<R, String>
where
    B: UccdBackend + 'static,
    F: FnOnce(&B) -> R + Send + 'static,
    R: Send + 'static,
{
    let permit = acquire_lane_permit(lanes, lane, label, live_check, deadline).await?;
    let exec_timeout = deadline
        .map(|dl| dl.saturating_duration_since(lanes.clock.now()))
        .unwrap_or_else(|| Duration::from_secs(30));
    if exec_timeout.is_zero() {
        return Err(format!("{label} offload lane {lane:?} busy after deadline"));
    }
    let backend = Arc::clone(backend);
    let (tx, rx) = tokio::sync::oneshot::channel();
    lanes
        .pool
        .execute(Box::new(move || {
            let _permit = permit;
            if tx.is_closed() {
                tracing::debug!("{label} offload job cancelled before execution ({lane:?})");
                return;
            }
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&backend)));
            let _ = tx.send(res);
        }))
        .map_err(|err| {
            tracing::error!(label, ?lane, %err, "D-Bus offload worker rejected task");
            format!("{label} offload worker unavailable ({lane:?})")
        })?;
    match tokio::time::timeout(exec_timeout, rx).await {
        Ok(Ok(Ok(val))) => Ok(val),
        Ok(Ok(Err(payload))) => {
            let reason = crate::panic_payload_str(payload.as_ref());
            tracing::error!(label, ?lane, reason, "D-Bus offload worker panicked");
            Err(format!("{label} offload worker panicked ({lane:?})"))
        }
        Ok(Err(_)) => Err(format!("{label} offload worker dropped channel ({lane:?})")),
        Err(_) => {
            tracing::error!(label, ?lane, "D-Bus offload worker timed out");
            Err(format!("{label} offload worker timed out ({lane:?})"))
        }
    }
}

pub(crate) async fn offload_fdo_result_impl<B, F>(
    backend: &Arc<B>,
    lanes: &OffloadLanes,
    lane: OffloadLane,
    label: &'static str,
    live_check: Option<(&zbus::Connection, Option<&str>)>,
    f: F,
) -> zbus::fdo::Result<()>
where
    B: UccdBackend,
    F: FnOnce(&B) -> Result<(), String> + Send + 'static,
{
    let permit = match acquire_lane_permit(lanes, lane, label, live_check, None).await {
        Ok(permit) => permit,
        Err(reason) => {
            tracing::warn!("{reason}");
            return Err(zbus::fdo::Error::Failed(reason));
        }
    };
    let backend = Arc::clone(backend);
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<Result<(), String>, String>>();
    match lanes.pool.execute(Box::new(move || {
        let _permit = permit;
        if tx.is_closed() {
            tracing::debug!("{label} offload job cancelled before execution ({lane:?})");
            return;
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&backend)))
            .map_err(format_panic_payload);
        let _ = tx.send(outcome);
    })) {
        Ok(()) => match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(Ok(Ok(())))) => Ok(()),
            Ok(Ok(Ok(Err(msg)))) => Err(zbus::fdo::Error::Failed(msg)),
            Ok(Ok(Err(panic_msg))) => {
                tracing::error!("{label} offload worker panicked: {panic_msg}");
                Err(zbus::fdo::Error::Failed(format!(
                    "{label} offload worker panicked ({lane:?})"
                )))
            }
            Ok(Err(_)) => {
                tracing::error!("{label} offload worker closed channel unexpectedly");
                Err(zbus::fdo::Error::Failed(format!(
                    "{label} offload worker terminated unexpectedly ({lane:?})"
                )))
            }
            Err(_) => {
                tracing::error!("{label} offload worker timed out after 30s ({lane:?})");
                Err(zbus::fdo::Error::Timeout(format!(
                    "{label} offload worker timed out ({lane:?})"
                )))
            }
        },
        Err(err) => {
            tracing::error!("Failed to dispatch {label} offload job: {err}");
            Err(zbus::fdo::Error::Failed(format!(
                "{label} offload worker unavailable ({lane:?})"
            )))
        }
    }
}
