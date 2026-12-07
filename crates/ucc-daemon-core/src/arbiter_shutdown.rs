// SPDX-License-Identifier: GPL-3.0-or-later
//! Worker shutdown and drop isolation for [`super::HardwareArbiter`].

use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use super::{ArbiterPriority, FencingToken, HardwareArbiter, ShutdownState, CURRENT_WORKER_DOMAIN};
use crate::arbiter_queue::{ArbiterError, HardwareDomain, QueuedTask};
use std::borrow::Cow;

impl HardwareArbiter {
    /// Submits a synchronous closure to `domain`'s dedicated Single-Writer worker thread.
    pub fn execute_sync<T, F>(
        &self,
        domain: HardwareDomain,
        priority: ArbiterPriority,
        coalesce_key: Option<String>,
        timeout: Duration,
        op: F,
    ) -> Result<T, ArbiterError>
    where
        T: Send + 'static,
        F: FnOnce(FencingToken) -> T + Send + 'static,
    {
        self.execute_sync_inner(
            domain,
            priority,
            coalesce_key.map(Cow::Owned),
            timeout,
            false,
            op,
        )
    }

    pub(crate) fn execute_sync_cow<T, F>(
        &self,
        domain: HardwareDomain,
        priority: ArbiterPriority,
        coalesce_key: Option<Cow<'static, str>>,
        timeout: Duration,
        op: F,
    ) -> Result<T, ArbiterError>
    where
        T: Send + 'static,
        F: FnOnce(FencingToken) -> T + Send + 'static,
    {
        self.execute_sync_inner(domain, priority, coalesce_key, timeout, false, op)
    }

    /// Executes a mandatory lifecycle safe-state handoff (`suspend` / `shutdown`) on the
    /// dedicated `lifecycle_handoff` reserve slot (`A1-RC-001`), never blocked or starved by a
    /// saturated ordinary `P0Safety` queue.
    pub fn execute_lifecycle_handoff<T, F>(
        &self,
        domain: HardwareDomain,
        timeout: Duration,
        op: F,
    ) -> Result<T, ArbiterError>
    where
        T: Send + 'static,
        F: FnOnce(FencingToken) -> T + Send + 'static,
    {
        self.execute_sync_inner(domain, ArbiterPriority::P0Safety, None, timeout, true, op)
    }

    /// Signals all worker threads to stop in parallel, cancels in-flight tokens, drains pending
    /// waiters, and joins non-wedged workers within a shared `<= 200 ms` total budget.
    pub fn shutdown_workers(&self) {
        self.fence.shutting_down.store(true, Ordering::Release);
        let current_tid = thread::current().id();
        let (st_lock, st_cv) = &self.shutdown_state;
        let to_cancel_opt = {
            let mut st = st_lock.lock().unwrap_or_else(|e| e.into_inner());
            match *st {
                ShutdownState::NotStarted => {
                    *st = ShutdownState::InProgress(current_tid);
                    let mut to_cancel = Vec::new();
                    for (idx, exec) in self.executors.iter().enumerate() {
                        let domain = HardwareDomain::ALL[idx];
                        let (lock, cvar) = &*exec.queue;
                        let tasks = {
                            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                            q.stopped = true;
                            let (drained_p0, tasks) = q.take_all();
                            if drained_p0 > 0 {
                                self.fence.p0_pending[idx].fetch_sub(drained_p0, Ordering::AcqRel);
                            }
                            cvar.notify_all();
                            tasks
                        };
                        if !tasks.is_empty() {
                            to_cancel.push((domain.as_str(), tasks));
                        }
                    }
                    Some(to_cancel)
                }
                ShutdownState::InProgress(owner)
                    if owner != current_tid && CURRENT_WORKER_DOMAIN.with(Cell::get).is_none() =>
                {
                    let _ = st_cv
                        .wait_timeout_while(st, Duration::from_millis(200), |s| {
                            !matches!(*s, ShutdownState::Completed)
                        })
                        .unwrap_or_else(|e| e.into_inner());
                    None
                }
                ShutdownState::InProgress(_) | ShutdownState::Completed => None,
            }
        };
        if let Some(to_cancel) = to_cancel_opt {
            for (dom, tasks) in to_cancel {
                let err = ArbiterError::WorkerStopped { domain: dom };
                for task in tasks {
                    let _ =
                        catch_unwind(AssertUnwindSafe(|| task.cancel(&self.fence, err.clone())));
                }
            }
            let self_is_worker = self.executors.iter().any(|exec| {
                exec.handle
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_some_and(|h| h.thread().id() == current_tid)
            });
            let target_exited = self
                .executors
                .len()
                .saturating_sub(usize::from(self_is_worker));
            let (cnt_lock, cnt_cv) = &*self.exited_workers;
            let guard = cnt_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = cnt_cv
                .wait_timeout_while(guard, Duration::from_millis(200), |cnt| {
                    *cnt < target_exited
                })
                .unwrap_or_else(|e| e.into_inner());
            let mut st = st_lock.lock().unwrap_or_else(|e| e.into_inner());
            *st = ShutdownState::Completed;
            st_cv.notify_all();
        }
        for exec in &self.executors {
            if exec.exited.load(Ordering::Acquire) {
                if let Some(handle) = exec.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    if handle.thread().id() != current_tid {
                        let _ = handle.join();
                    }
                }
            }
        }
    }
}

pub(super) fn drop_tasks_safely(tasks: Vec<QueuedTask>) {
    for task in tasks {
        let _ = catch_unwind(AssertUnwindSafe(move || drop(task)));
    }
}

impl Drop for HardwareArbiter {
    fn drop(&mut self) {
        self.shutdown_workers();
    }
}
