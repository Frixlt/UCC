#![allow(dead_code)]

use std::sync::{Condvar, Mutex};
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
        if guard.2 {
            panic!("BoundedBarrier poisoned while waiting for peer parties");
        }
    }
}
