// SPDX-License-Identifier: GPL-3.0-or-later

//! Adaptive fast telemetry cadence controller (`Issue #90`).
//!
//! Keeps daemon telemetry polling at 800 ms by default (and 0 Hz when collection is disabled),
//! automatically accelerating to 500 ms or 250 ms while a live Monitor client actively polls
//! recent history, and reverting to 800 ms after [`ADAPTIVE_LEASE_TTL`] of idle time.

use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) const DEFAULT_TELEMETRY_INTERVAL_MS: u64 = 800;
pub(crate) const FAST_TELEMETRY_INTERVAL_MS: u64 = 500;
pub(crate) const TURBO_TELEMETRY_INTERVAL_MS: u64 = 250;
pub(crate) const ADAPTIVE_LEASE_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
struct AdaptiveState {
    last_poll: Option<Instant>,
    boost_until: Option<Instant>,
    active_interval_ms: u64,
}

impl Default for AdaptiveState {
    fn default() -> Self {
        Self {
            last_poll: None,
            boost_until: None,
            active_interval_ms: DEFAULT_TELEMETRY_INTERVAL_MS,
        }
    }
}

/// Thread-safe adaptive telemetry cadence tracker driven by live Monitor history queries.
#[derive(Debug, Default)]
pub(crate) struct AdaptiveTelemetryCadence {
    state: Mutex<AdaptiveState>,
}

impl AdaptiveTelemetryCadence {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Records a Monitor history poll at monotonic timestamp `now` and returns the active interval.
    pub(crate) fn record_monitor_poll(&self, now: Instant) -> Duration {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let delta = st
            .last_poll
            .and_then(|prev| now.checked_duration_since(prev));
        st.last_poll = Some(now);

        if let Some(d) = delta {
            if d <= Duration::from_millis(350) {
                st.active_interval_ms = TURBO_TELEMETRY_INTERVAL_MS;
                st.boost_until = Some(now + ADAPTIVE_LEASE_TTL);
            } else if d <= Duration::from_millis(650) {
                st.active_interval_ms = FAST_TELEMETRY_INTERVAL_MS;
                st.boost_until = Some(now + ADAPTIVE_LEASE_TTL);
            } else if d <= Duration::from_millis(1200)
                && st.boost_until.is_some_and(|until| now < until)
            {
                st.boost_until = Some(now + ADAPTIVE_LEASE_TTL);
            }
        }
        Duration::from_millis(st.active_interval_ms)
    }

    /// Returns the effective worker polling interval at monotonic timestamp `now`, reverting to
    /// [`DEFAULT_TELEMETRY_INTERVAL_MS`] once the fast-monitor lease expires.
    pub(crate) fn effective_interval(&self, now: Instant) -> Duration {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.boost_until.is_some_and(|until| now < until) {
            Duration::from_millis(st.active_interval_ms)
        } else {
            st.active_interval_ms = DEFAULT_TELEMETRY_INTERVAL_MS;
            st.boost_until = None;
            Duration::from_millis(DEFAULT_TELEMETRY_INTERVAL_MS)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue90_adaptive_cadence_boosts_and_reverts_on_idle() {
        let cadence = AdaptiveTelemetryCadence::new();
        let t0 = ucc_hardware::RealClock::monotonic_now();
        assert_eq!(
            cadence.effective_interval(t0),
            Duration::from_millis(DEFAULT_TELEMETRY_INTERVAL_MS)
        );

        // First poll establishes baseline, second poll 500 ms later boosts to 500 ms
        cadence.record_monitor_poll(t0);
        let t1 = t0 + Duration::from_millis(500);
        assert_eq!(
            cadence.record_monitor_poll(t1),
            Duration::from_millis(FAST_TELEMETRY_INTERVAL_MS)
        );
        assert_eq!(
            cadence.effective_interval(t1 + Duration::from_secs(1)),
            Duration::from_millis(FAST_TELEMETRY_INTERVAL_MS)
        );

        // Poll 250 ms later boosts to 250 ms
        let t2 = t1 + Duration::from_millis(250);
        assert_eq!(
            cadence.record_monitor_poll(t2),
            Duration::from_millis(TURBO_TELEMETRY_INTERVAL_MS)
        );

        // After ADAPTIVE_LEASE_TTL of idle (0 Hz client), reverts automatically to 800 ms
        let idle = t2 + ADAPTIVE_LEASE_TTL + Duration::from_millis(1);
        assert_eq!(
            cadence.effective_interval(idle),
            Duration::from_millis(DEFAULT_TELEMETRY_INTERVAL_MS)
        );
    }
}
