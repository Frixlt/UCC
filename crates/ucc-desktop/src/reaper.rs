// SPDX-License-Identifier: GPL-3.0-or-later

//! Child process reaper queue for non-Tokio GUI launches.

use std::process::Child;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

struct ReaperState {
    running: bool,
    children: Vec<Child>,
}

fn reaper_state() -> &'static Mutex<ReaperState> {
    static STATE: OnceLock<Mutex<ReaperState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(ReaperState {
            running: false,
            children: Vec::new(),
        })
    })
}

fn lock_state() -> std::sync::MutexGuard<'static, ReaperState> {
    reaper_state().lock().unwrap_or_else(|e| e.into_inner())
}

fn retain_active_children(children: &mut Vec<Child>) {
    children.retain_mut(|c| match c.try_wait() {
        Ok(Some(_)) => false,
        Ok(None) => true,
        Err(err) => {
            tracing::debug!("Failed to poll queued GUI child process: {err}");
            false
        }
    });
}

pub(crate) fn drain_finished_children() {
    let mut state = lock_state();
    retain_active_children(&mut state.children);
}

pub(crate) fn enqueue_and_reap(child: Child) {
    {
        let mut state = lock_state();
        state.children.push(child);
        if state.running {
            return;
        }
        state.running = true;
    }
    if let Err(err) = std::thread::Builder::new()
        .name("ucc-ui-reaper".to_string())
        .spawn(|| loop {
            {
                let mut state = lock_state();
                retain_active_children(&mut state.children);
                if state.children.is_empty() {
                    state.running = false;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        })
    {
        let mut state = lock_state();
        state.running = false;
        tracing::warn!("Spawned ucc-ui; reaper thread unavailable (queued for later reap): {err}");
    }
}
