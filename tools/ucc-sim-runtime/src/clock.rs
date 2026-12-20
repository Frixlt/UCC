// SPDX-License-Identifier: GPL-3.0-or-later
//! Three-axis deterministic simulation clock (`AwakeInstant`, `BootTimestamp`, `CalendarTimestamp`).
//!
//! Aligns with Phase 0a-Clock / Contract C08:
//! - `AwakeInstant`: monotonic awake nanoseconds (pauses during S3/S4 suspend).
//! - `BootTimestamp`: `(boot_id, boot_ns)` (`CLOCK_BOOTTIME` + reboot detection).
//! - `CalendarTimestamp`: UTC nanoseconds since Unix epoch (wall-clock schedules/audit).
//!
//! `SimClock` supports exact snapshot/restore including rolling back to an earlier
//! saved state during `SimRuntime::restore()` in Mode A.

use serde::{Deserialize, Serialize};

/// Monotonic awake nanoseconds (pauses during S3/S4 suspend).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AwakeInstant(pub u64);

impl AwakeInstant {
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    pub const fn checked_add_nanos(self, delta_ns: u64) -> Option<Self> {
        match self.0.checked_add(delta_ns) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    pub const fn saturating_add_nanos(self, delta_ns: u64) -> Self {
        Self(self.0.saturating_add(delta_ns))
    }
}

/// Monotonic boot-time axis paired with `boot_id` for reboot detection (B-3 / C08).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootTimestamp {
    pub boot_id: [u8; 16],
    pub boot_ns: u64,
}

impl BootTimestamp {
    pub const fn new(boot_id: [u8; 16], boot_ns: u64) -> Self {
        Self { boot_id, boot_ns }
    }

    pub const fn saturating_add_nanos(self, delta_ns: u64) -> Self {
        Self {
            boot_id: self.boot_id,
            boot_ns: self.boot_ns.saturating_add(delta_ns),
        }
    }
}

/// External UTC wall-clock timestamp in nanoseconds since Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CalendarTimestamp(pub i64);

impl CalendarTimestamp {
    pub const fn as_nanos(self) -> i64 {
        self.0
    }

    pub const fn saturating_add_nanos(self, delta_ns: i64) -> Self {
        Self(self.0.saturating_add(delta_ns))
    }
}

/// Operation deadline bound to a specific clock axis (P0-05 / C08).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum OpDeadline {
    /// Pauses across S3/S4; used for hardware writes, ProfileTx, D-Bus timeouts, suspend drain.
    Awake(AwakeInstant),
    /// Continues across suspend; detects reboot immediately via `boot_id` mismatch.
    Boot(BootTimestamp),
    /// Wall-clock schedule deadline.
    Calendar(CalendarTimestamp),
}

/// Serializable state of `SimClock` stored inside `WorldSnapshot::scheduler_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockState {
    pub awake: AwakeInstant,
    pub boot: BootTimestamp,
    pub calendar: CalendarTimestamp,
}

/// Deterministic 3-axis simulation clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimClock {
    awake: AwakeInstant,
    boot: BootTimestamp,
    calendar: CalendarTimestamp,
}

impl SimClock {
    /// Creates a new `SimClock` initialized at the given axes.
    pub const fn new(boot_id: [u8; 16], awake_ns: u64, boot_ns: u64, calendar_ns: i64) -> Self {
        Self {
            awake: AwakeInstant(awake_ns),
            boot: BootTimestamp { boot_id, boot_ns },
            calendar: CalendarTimestamp(calendar_ns),
        }
    }

    /// Creates a `SimClock` with a deterministic boot_id derived from `seed`.
    pub fn from_seed(seed: u64, initial_calendar_ns: i64) -> Self {
        let mut boot_id = [0u8; 16];
        boot_id[..8].copy_from_slice(&seed.to_le_bytes());
        boot_id[8..].copy_from_slice(&(!seed).to_le_bytes());
        Self::new(boot_id, 0, 0, initial_calendar_ns)
    }

    pub const fn awake_now(&self) -> AwakeInstant {
        self.awake
    }

    pub const fn boot_now(&self) -> BootTimestamp {
        self.boot
    }

    pub const fn calendar_now(&self) -> CalendarTimestamp {
        self.calendar
    }

    pub const fn boot_id(&self) -> [u8; 16] {
        self.boot.boot_id
    }

    fn advance_calendar_u64(&mut self, delta_ns: u64) {
        let sum = i128::from(self.calendar.0) + i128::from(delta_ns);
        let clamped = sum.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        self.calendar = CalendarTimestamp(clamped);
    }

    /// Advances all three axes while the host is awake.
    pub fn advance_awake(&mut self, delta_ns: u64) {
        self.awake = self.awake.saturating_add_nanos(delta_ns);
        self.boot = self.boot.saturating_add_nanos(delta_ns);
        self.advance_calendar_u64(delta_ns);
    }

    /// Advances `boot` and `calendar` during S3/S4 suspend while keeping `awake` frozen.
    pub fn advance_suspend(&mut self, delta_ns: u64) {
        self.boot = self.boot.saturating_add_nanos(delta_ns);
        self.advance_calendar_u64(delta_ns);
    }

    /// Simulates an NTP step on the `Calendar` axis without perturbing `Awake` or `Boot`.
    pub fn apply_calendar_step(&mut self, delta_ns: i64) {
        self.calendar = self.calendar.saturating_add_nanos(delta_ns);
    }

    /// Simulates a host reboot: resets `awake` and `boot_ns` to 0 with a new `boot_id`.
    ///
    /// Fail-closed (B-3 / C08): reusing the previous `boot_id` forces `[0u8; 16]` so no prior
    /// `OpDeadline::Boot` lease can be resurrected, and negative downtime is clamped to 0.
    pub fn reboot(&mut self, new_boot_id: [u8; 16], downtime_calendar_ns: i64) {
        let effective_boot_id = if new_boot_id == self.boot.boot_id {
            [0u8; 16]
        } else {
            new_boot_id
        };
        self.awake = AwakeInstant(0);
        self.boot = BootTimestamp {
            boot_id: effective_boot_id,
            boot_ns: 0,
        };
        self.calendar = self
            .calendar
            .saturating_add_nanos(downtime_calendar_ns.max(0));
    }

    /// Checks whether `deadline` has expired relative to the current clock state.
    ///
    /// For `OpDeadline::Boot`, a `boot_id` mismatch immediately marks the deadline expired
    /// per contract B-3 / C08 (preventing immortal or resurrected leases across reboot).
    pub fn is_expired(&self, deadline: &OpDeadline) -> bool {
        match deadline {
            OpDeadline::Awake(d) => self.awake >= *d,
            OpDeadline::Boot(d) => {
                if d.boot_id == [0u8; 16]
                    || self.boot.boot_id == [0u8; 16]
                    || d.boot_id != self.boot.boot_id
                {
                    true
                } else {
                    self.boot.boot_ns >= d.boot_ns
                }
            }
            OpDeadline::Calendar(d) => self.calendar >= *d,
        }
    }

    /// Captures exact serializable clock state for `WorldSnapshot`.
    pub const fn snapshot_state(&self) -> ClockState {
        ClockState {
            awake: self.awake,
            boot: self.boot,
            calendar: self.calendar,
        }
    }

    /// Restores `SimClock` bit-for-bit from a saved `ClockState` (rolling back if needed).
    pub fn restore_state(&mut self, state: ClockState) {
        self.awake = state.awake;
        self.boot = state.boot;
        self.calendar = state.calendar;
    }

    /// Constructs a `SimClock` directly from a saved `ClockState`.
    pub const fn from_state(state: ClockState) -> Self {
        Self {
            awake: state.awake,
            boot: state.boot,
            calendar: state.calendar,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_deadline_fails_closed_on_zero_boot_id() {
        let valid_id = [0xAB; 16];
        let zero_id = [0u8; 16];

        // Non-zero clock vs zero deadline boot_id (even when deadline boot_ns is in the future).
        let clock_valid = SimClock::new(valid_id, 1_000, 1_000, 1_000);
        let zero_deadline = OpDeadline::Boot(BootTimestamp {
            boot_id: zero_id,
            boot_ns: 10_000,
        });
        assert!(clock_valid.is_expired(&zero_deadline));

        // Zero clock boot_id vs non-zero deadline boot_id.
        let clock_zero = SimClock::new(zero_id, 1_000, 1_000, 1_000);
        let valid_deadline = OpDeadline::Boot(BootTimestamp {
            boot_id: valid_id,
            boot_ns: 10_000,
        });
        assert!(clock_zero.is_expired(&valid_deadline));

        // Both clock and deadline have all-zero boot_id with boot_ns in the future: must still fail closed.
        assert!(clock_zero.is_expired(&zero_deadline));

        // Sanity: matching non-zero boot_id with future boot_ns is not expired.
        assert!(!clock_valid.is_expired(&valid_deadline));
    }
}
