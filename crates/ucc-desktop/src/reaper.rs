// SPDX-License-Identifier: GPL-3.0-or-later

//! Child process reaper queue for non-Tokio GUI launches.

use std::process::Child;
use std::sync::{Mutex, OnceLock};

fn pending_reapers() -> &'static Mutex<Vec<Child>> {
    static QUEUE: OnceLock<Mutex<Vec<Child>>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(Vec::new()))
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
    if let Err(err) = std::thread::Builder::new()
        .name("ucc-ui-reaper".to_string())
        .spawn(|| {
            // Reap finished children; any still-running child remains queued
            // and is reaped on the next spawn_gui_binary() call.
            drain_finished_children();
        })
    {
        tracing::warn!("Spawned ucc-ui; reaper thread unavailable (queued for later reap): {err}");
    }
}
