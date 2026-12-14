// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(dead_code)]

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Drop-in bounded replacement for `std::sync::Barrier` in tests.
///
/// Prevents test-suite hangs if a participating thread panics or fails to reach
/// the barrier due to a regression: waits up to 10 seconds before poisoning the
/// barrier and panicking, which also wakes any other waiting threads.
pub struct BoundedBarrier {
    parties: usize,
    state: Mutex<(usize, usize, bool)>,
    cvar: Condvar,
}

impl BoundedBarrier {
    pub fn new(parties: usize) -> Self {
        assert!(parties > 0, "BoundedBarrier requires parties > 0");
        Self {
            parties,
            state: Mutex::new((0, 0, false)),
            cvar: Condvar::new(),
        }
    }

    pub fn wait(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.2 {
            panic!("BoundedBarrier already poisoned by a peer timeout");
        }
        let gen = guard.1;
        guard.0 += 1;
        if guard.0 >= self.parties {
            guard.0 = 0;
            guard.1 = gen.wrapping_add(1);
            self.cvar.notify_all();
            return;
        }
        while guard.1 == gen && !guard.2 {
            let now = Instant::now();
            if now >= deadline {
                guard.2 = true;
                self.cvar.notify_all();
                panic!(
                    "BoundedBarrier timed out after 10s ({}/{} parties arrived)",
                    guard.0, self.parties
                );
            }
            let (next, _) = self
                .cvar
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
        if guard.1 == gen && guard.2 {
            panic!("BoundedBarrier poisoned while waiting for peer parties");
        }
    }

    /// Non-panicking best-effort barrier arrival for `Drop` guards.
    ///
    /// If all parties arrive within 2 seconds, advances the generation and wakes
    /// waiting peers cleanly. On timeout or if already poisoned, poisons the
    /// barrier, wakes any waiting peers, and returns without panicking so
    /// stack unwinding never triggers a double-panic abort (`SIGABRT`).
    pub fn release_best_effort(&self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.2 {
            self.cvar.notify_all();
            return;
        }
        let gen = guard.1;
        guard.0 += 1;
        if guard.0 >= self.parties {
            guard.0 = 0;
            guard.1 = gen.wrapping_add(1);
            self.cvar.notify_all();
            return;
        }
        while guard.1 == gen && !guard.2 {
            let now = Instant::now();
            if now >= deadline {
                guard.2 = true;
                self.cvar.notify_all();
                return;
            }
            let (next, _) = self
                .cvar
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }
}

/// RAII guard that sets a `(Mutex<bool>, Condvar)` flag to `true` and notifies
/// all waiters on drop, ensuring blocked worker threads never leak on panic.
pub struct CondvarReleaseGuard(pub Arc<(Mutex<bool>, Condvar)>);

impl CondvarReleaseGuard {
    pub fn release(&self) {
        let (lock, cv) = &*self.0;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
    }
}

impl Drop for CondvarReleaseGuard {
    fn drop(&mut self) {
        self.release();
    }
}
