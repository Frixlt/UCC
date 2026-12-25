// SPDX-License-Identifier: GPL-3.0-or-later
//! Injectable monotonic clock abstraction for `ucc-dbus`.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Monotonic clock source for cache TTLs, rate limiting, and I/O deadlines.
pub trait MonotonicClock: Send + Sync {
    fn now(&self) -> Instant;

    fn elapsed_since(&self, earlier: Instant) -> Duration {
        self.now().saturating_duration_since(earlier)
    }
}

/// Real monotonic system clock adapter for `ucc-dbus`.
// CLOCK_HYGIENE: RealClock adapter
#[derive(Debug, Default, Clone, Copy)]
pub struct RealDbusClock;

impl MonotonicClock for RealDbusClock {
    fn now(&self) -> Instant {
        #[allow(clippy::disallowed_methods)] // centralized monotonic clock adapter
        // CLOCK_HYGIENE: RealClock adapter
        Instant::now()
    }
}

/// Returns a shared handle to the default production monotonic clock.
pub fn default_clock() -> Arc<dyn MonotonicClock> {
    static DEFAULT_CLOCK: OnceLock<Arc<dyn MonotonicClock>> = OnceLock::new();
    Arc::clone(DEFAULT_CLOCK.get_or_init(|| Arc::new(RealDbusClock)))
}
