// SPDX-License-Identifier: GPL-3.0-or-later

//! Child process reaper queue for non-Tokio GUI launches.

use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

static REAPER_RUNNING: AtomicBool = AtomicBool::new(false);

fn pending_reapers() -> &'static Mutex<Vec<Child>> {
    static QUEUE: OnceLock<Mutex<Vec<Child>>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(Vec::new()))
}

fn pending_queue_empty() -> bool {
    pending_reapers()
        .lock()
        .map(|queue| queue.is_empty())
        .unwrap_or(true)
}

pub(crate) fn drain_finished_children() {
    if let Ok(mut queue) = pending_reapers().lock() {
        queue.retain_mut(|c| match c.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(err) => {
                tracing::debug!("Failed to poll queued GUI child process: {err}");
                false
            }
        });
    }
}

pub(crate) fn enqueue_and_reap(child: Child) {
    if let Ok(mut queue) = pending_reapers().lock() {
        queue.push(child);
    }
    if REAPER_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    if let Err(err) = std::thread::Builder::new()
        .name("ucc-ui-reaper".to_string())
        .spawn(|| loop {
            drain_finished_children();
            if pending_queue_empty() {
                REAPER_RUNNING.store(false, Ordering::Release);
                if !pending_queue_empty()
                    && REAPER_RUNNING
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    continue;
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        })
    {
        REAPER_RUNNING.store(false, Ordering::Release);
        tracing::warn!("Spawned ucc-ui; reaper thread unavailable (queued for later reap): {err}");
    }
}
