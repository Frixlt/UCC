// SPDX-License-Identifier: GPL-3.0-or-later
//! Three-axis deterministic time model (`Awake`, `Boot`, `Calendar`) and reboot-safe
//! `BootTimestamp` / `OpDeadline` contracts per Master Plan §1 P1, §2.2, and `C08`.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const NANOS_PER_MILLI: u64 = 1_000_000;

/// Monotonic timestamp in nanoseconds on the `Awake` axis (`CLOCK_MONOTONIC`, pauses in S3/S4).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct AwakeInstant(pub u64);

impl AwakeInstant {
    /// Creates an `AwakeInstant` from a raw nanosecond value.
    #[must_use]
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Creates an `AwakeInstant` from milliseconds, saturating on `u64` overflow.
    #[must_use]
    pub const fn from_millis(millis: u64) -> Self {
        Self(millis.saturating_mul(NANOS_PER_MILLI))
    }

    /// Returns the raw nanosecond timestamp on the `Awake` axis.
    #[must_use]
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Returns the elapsed duration since `earlier`, saturating to zero if `earlier > self`.
    #[must_use]
    pub const fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// Adds `duration` to this instant, returning `None` on `u64` nanosecond overflow.
    #[must_use]
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        let delta_ns = u64::try_from(duration.as_nanos()).ok()?;
        self.0.checked_add(delta_ns).map(Self)
    }
}

/// Monotonic timestamp in nanoseconds on the `Boot` axis (`CLOCK_BOOTTIME`, advances across S3).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct BootInstant(pub u64);

impl BootInstant {
    /// Creates a `BootInstant` from a raw nanosecond value.
    #[must_use]
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Creates a `BootInstant` from milliseconds, saturating on `u64` overflow.
    #[must_use]
    pub const fn from_millis(millis: u64) -> Self {
        Self(millis.saturating_mul(NANOS_PER_MILLI))
    }

    /// Returns the raw nanosecond timestamp on the `Boot` axis.
    #[must_use]
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Returns the elapsed duration since `earlier`, saturating to zero if `earlier > self`.
    #[must_use]
    pub const fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// Adds `duration` to this instant, returning `None` on `u64` nanosecond overflow.
    #[must_use]
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        let delta_ns = u64::try_from(duration.as_nanos()).ok()?;
        self.0.checked_add(delta_ns).map(Self)
    }
}

/// Wall-clock timestamp in Unix epoch nanoseconds (`CLOCK_REALTIME`).
///
/// Used exclusively for external wall-clock schedules and audit timestamps (`C08`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct CalendarTimestamp(pub i64);

impl CalendarTimestamp {
    /// Creates a `CalendarTimestamp` from Unix epoch nanoseconds.
    #[must_use]
    pub const fn from_nanos(nanos: i64) -> Self {
        Self(nanos)
    }

    /// Returns the Unix epoch nanosecond value.
    #[must_use]
    pub const fn as_nanos(self) -> i64 {
        self.0
    }
}

/// Reboot-safe boot timestamp pairing a 128-bit boot incarnation UUID with `CLOCK_BOOTTIME` nanos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct BootTimestamp {
    /// Boot incarnation identifier (e.g., `/proc/sys/kernel/random/boot_id` on Linux).
    pub boot_id: [u8; 16],
    /// Monotonic nanoseconds since boot (`CLOCK_BOOTTIME`).
    pub boot_ns: u64,
}

impl BootTimestamp {
    /// Creates a new `BootTimestamp` from `boot_id` and `boot_ns`.
    #[must_use]
    pub const fn new(boot_id: [u8; 16], boot_ns: u64) -> Self {
        Self { boot_id, boot_ns }
    }

    /// Returns the `BootInstant` component of this timestamp.
    #[must_use]
    pub const fn boot_instant(self) -> BootInstant {
        BootInstant(self.boot_ns)
    }

    /// Checks whether this boot-axis deadline has expired relative to `now`.
    ///
    /// Reboot protection (`B-3`): fails closed and immediately returns `true` if either
    /// `boot_id` is all-zero (`[0u8; 16]`) or if `self.boot_id != now.boot_id`, regardless of
    /// `boot_ns`.
    #[must_use]
    pub const fn is_expired_relative_to(&self, now: BootTimestamp) -> bool {
        if is_zero_boot_id(self.boot_id)
            || is_zero_boot_id(now.boot_id)
            || !eq_boot_id(self.boot_id, now.boot_id)
        {
            return true;
        }
        now.boot_ns >= self.boot_ns
    }
}

const fn is_zero_boot_id(id: [u8; 16]) -> bool {
    eq_boot_id(id, [0u8; 16])
}

const fn eq_boot_id(a: [u8; 16], b: [u8; 16]) -> bool {
    let mut i = 0;
    while i < 16 {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Deadline on the monotonic `Awake` axis.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct AwakeDeadline(pub AwakeInstant);

impl AwakeDeadline {
    /// Returns `true` if `now` has reached or passed this deadline.
    #[must_use]
    pub const fn is_expired(self, now: AwakeInstant) -> bool {
        now.0 >= self.0 .0
    }
}

/// Deadline on the wall-clock `Calendar` axis.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct CalendarDeadline(pub CalendarTimestamp);

impl CalendarDeadline {
    /// Returns `true` if `now` has reached or passed this deadline.
    #[must_use]
    pub const fn is_expired(self, now: CalendarTimestamp) -> bool {
        now.0 >= self.0 .0
    }
}

/// Operation deadline bound to one of the three time axes (`Awake`, `Boot`, or `Calendar`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OpDeadline {
    /// `CLOCK_MONOTONIC` deadline (pauses during S3/S4).
    Awake(AwakeDeadline),
    /// `(boot_id, CLOCK_BOOTTIME)` deadline (NTP-immune and reboot-safe, `B-3`).
    Boot(BootTimestamp),
    /// `CLOCK_REALTIME` deadline (wall-clock schedules only).
    Calendar(CalendarDeadline),
}

impl OpDeadline {
    /// Evaluates whether this deadline has expired given current timestamps on all three axes.
    #[must_use]
    pub const fn is_expired(
        &self,
        awake_now: AwakeInstant,
        boot_now: BootTimestamp,
        cal_now: CalendarTimestamp,
    ) -> bool {
        match self {
            Self::Awake(deadline) => deadline.is_expired(awake_now),
            Self::Boot(deadline) => deadline.is_expired_relative_to(boot_now),
            Self::Calendar(deadline) => deadline.is_expired(cal_now),
        }
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Parses a UUID string (canonical 36-char hyphenated `8-4-4-4-12` or 32-char compact hex)
/// into a 16-byte array without external crates or `unsafe` code.
#[must_use]
pub fn parse_boot_id_uuid(s: &str) -> Option<[u8; 16]> {
    let trimmed = s.trim();
    let bytes = trimmed.as_bytes();

    let mut hex_digits = [0u8; 32];
    match bytes.len() {
        36 => {
            if bytes[8] != b'-' || bytes[13] != b'-' || bytes[18] != b'-' || bytes[23] != b'-' {
                return None;
            }
            let mut out_idx = 0;
            for (idx, &b) in bytes.iter().enumerate() {
                if idx == 8 || idx == 13 || idx == 18 || idx == 23 {
                    continue;
                }
                hex_digits[out_idx] = hex_nibble(b)?;
                out_idx += 1;
            }
        }
        32 => {
            for (out_idx, &b) in bytes.iter().enumerate() {
                hex_digits[out_idx] = hex_nibble(b)?;
            }
        }
        _ => return None,
    }

    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = (hex_digits[i * 2] << 4) | hex_digits[i * 2 + 1];
    }
    Some(out)
}

/// Reads and parses the Linux kernel boot UUID from `/proc/sys/kernel/random/boot_id`,
/// caching the result for the lifetime of the process.
#[must_use]
pub fn read_linux_boot_id() -> Option<[u8; 16]> {
    static LINUX_BOOT_ID: OnceLock<[u8; 16]> = OnceLock::new();
    if let Some(&id) = LINUX_BOOT_ID.get() {
        return Some(id);
    }
    #[allow(clippy::disallowed_methods)] // low-level procfs boot_id read (cached once)
    let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = parse_boot_id_uuid(&raw).filter(|&id| !is_zero_boot_id(id))?;
    let _ = LINUX_BOOT_ID.set(id);
    Some(id)
}

/// Deterministic three-axis clock trait (`C08`) decoupled from `std::time::Instant`.
pub trait DeterministicClock: Send + Sync {
    /// Current monotonic timestamp on the `Awake` axis.
    fn awake_now(&self) -> AwakeInstant;
    /// Current reboot-safe timestamp on the `Boot` axis.
    fn boot_now(&self) -> BootTimestamp;
    /// Current wall-clock timestamp on the `Calendar` axis.
    fn calendar_now(&self) -> CalendarTimestamp;
}

#[derive(Debug, Clone, Copy)]
struct MockClockState {
    boot_id: [u8; 16],
    awake_ns: u64,
    boot_ns: u64,
    calendar_ns: i64,
}

/// Thread-safe deterministic mock clock for unit tests and Mode A simulation.
#[derive(Debug)]
pub struct MockDeterministicClock {
    state: Mutex<MockClockState>,
}

impl Default for MockDeterministicClock {
    fn default() -> Self {
        Self::new([1u8; 16], 0, 0, 0)
    }
}

impl MockDeterministicClock {
    /// Creates a new `MockDeterministicClock` initialized at the given three-axis coordinates.
    #[must_use]
    pub fn new(boot_id: [u8; 16], awake_ns: u64, boot_ns: u64, calendar_ns: i64) -> Self {
        Self {
            state: Mutex::new(MockClockState {
                boot_id,
                awake_ns,
                boot_ns,
                calendar_ns,
            }),
        }
    }

    /// Advances the `Awake` axis by `delta`, saturating on `u64` overflow.
    pub fn advance_awake(&self, delta: Duration) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let delta_ns = u64::try_from(delta.as_nanos()).unwrap_or(u64::MAX);
        guard.awake_ns = guard.awake_ns.saturating_add(delta_ns);
    }

    /// Advances the `Boot` axis by `delta`, saturating on `u64` overflow.
    pub fn advance_boot(&self, delta: Duration) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let delta_ns = u64::try_from(delta.as_nanos()).unwrap_or(u64::MAX);
        guard.boot_ns = guard.boot_ns.saturating_add(delta_ns);
    }

    /// Replaces the active `boot_id` (e.g., to simulate a host reboot).
    pub fn set_boot_id(&self, boot_id: [u8; 16]) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.boot_id = boot_id;
    }

    /// Sets the wall-clock `CalendarTimestamp`.
    pub fn set_calendar(&self, calendar: CalendarTimestamp) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.calendar_ns = calendar.0;
    }
}

impl DeterministicClock for MockDeterministicClock {
    fn awake_now(&self) -> AwakeInstant {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        AwakeInstant(guard.awake_ns)
    }

    fn boot_now(&self) -> BootTimestamp {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        BootTimestamp {
            boot_id: guard.boot_id,
            boot_ns: guard.boot_ns,
        }
    }

    fn calendar_now(&self) -> CalendarTimestamp {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        CalendarTimestamp(guard.calendar_ns)
    }
}

/// Real monotonic (`Awake`-axis) clock adapter for `DeterministicClock` (`CLOCK_HYGIENE`).
///
/// Because `ucc-core` forbids `unsafe` FFI and `std::time::Instant` maps to `CLOCK_MONOTONIC`
/// (which pauses during S3/S0ix suspend), `boot_now()` intentionally fails closed with a zero
/// `boot_id` (`[0u8; 16]`) so `OpDeadline::Boot` callers can never mistake process-local
/// monotonic time for `CLOCK_BOOTTIME`. Production `Boot`-axis callers must use
/// `ucc_hardware::RealClock` (`CLOCK_BOOTTIME`).
#[derive(Debug, Default, Clone, Copy)]
pub struct MonotonicDeterministicClock;

impl MonotonicDeterministicClock {
    /// Creates a new `MonotonicDeterministicClock` anchored at a process-global monotonic origin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn origin() -> std::time::Instant {
        static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
        #[allow(clippy::disallowed_methods)] // centralized monotonic clock origin
        // CLOCK_HYGIENE: RealClock adapter
        *ORIGIN.get_or_init(std::time::Instant::now)
    }
}

impl DeterministicClock for MonotonicDeterministicClock {
    fn awake_now(&self) -> AwakeInstant {
        // CLOCK_HYGIENE: RealClock adapter
        let elapsed_ns = u64::try_from(Self::origin().elapsed().as_nanos()).unwrap_or(u64::MAX);
        AwakeInstant(elapsed_ns)
    }

    fn boot_now(&self) -> BootTimestamp {
        // Fail closed: `std::time::Instant` is `CLOCK_MONOTONIC` (pauses on suspend) and
        // process-local, so returning a non-zero `boot_id` would violate `CLOCK_BOOTTIME`
        // (`C02`/`C08`). Zero `boot_id` ensures `BootTimestamp::is_expired_relative_to` fails closed.
        BootTimestamp::new([0u8; 16], 0)
    }

    fn calendar_now(&self) -> CalendarTimestamp {
        // CLOCK_HYGIENE: RealClock adapter
        #[allow(clippy::disallowed_methods)] // centralized wall-clock adapter
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_nanos()).ok())
            .unwrap_or(0);
        CalendarTimestamp(ns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_deterministic_clock_awake_is_monotonic_and_boot_fails_closed() {
        let clock = MonotonicDeterministicClock::new();
        let a0 = clock.awake_now();
        let a1 = clock.awake_now();
        assert!(a1 >= a0, "awake_now must be monotonic");

        let boot = clock.boot_now();
        assert_eq!(
            boot.boot_id, [0u8; 16],
            "MonotonicDeterministicClock::boot_now must fail closed with zero boot_id"
        );
        assert_eq!(boot.boot_ns, 0);
        let synthetic_deadline = BootTimestamp::new([0xAA; 16], u64::MAX);
        assert!(
            synthetic_deadline.is_expired_relative_to(boot),
            "Boot deadline must fail closed when evaluated against MonotonicDeterministicClock"
        );
    }

    #[test]
    fn awake_instant_conversions_saturation_and_checked_add() {
        let t0 = AwakeInstant::from_nanos(500);
        let t1 = AwakeInstant::from_millis(2);
        assert_eq!(t0.as_nanos(), 500);
        assert_eq!(t1.as_nanos(), 2_000_000);

        // Normal duration since
        assert_eq!(
            t1.saturating_duration_since(t0),
            Duration::from_nanos(1_999_500)
        );
        // Earlier > self saturates to zero
        assert_eq!(t0.saturating_duration_since(t1), Duration::ZERO);

        // from_millis saturates on overflow
        assert_eq!(AwakeInstant::from_millis(u64::MAX).as_nanos(), u64::MAX);

        // checked_add succeeds within u64 and returns None on overflow
        assert_eq!(
            t0.checked_add(Duration::from_nanos(250)),
            Some(AwakeInstant::from_nanos(750))
        );
        assert_eq!(
            AwakeInstant::from_nanos(u64::MAX).checked_add(Duration::from_nanos(1)),
            None
        );
        assert_eq!(
            AwakeInstant::from_nanos(10).checked_add(Duration::MAX),
            None
        );
    }

    #[test]
    fn boot_timestamp_expires_immediately_on_boot_id_mismatch() {
        let boot_a = [0xAA; 16];
        let boot_b = [0xBB; 16];

        // Even when boot_ns of deadline is far in the future, different boot_id => expired (B-3)
        let deadline = BootTimestamp::new(boot_a, 10_000_000_000);
        let now_after_reboot = BootTimestamp::new(boot_b, 1);
        assert!(deadline.is_expired_relative_to(now_after_reboot));

        // Same boot_id compares boot_ns
        assert!(!deadline.is_expired_relative_to(BootTimestamp::new(boot_a, 9_999_999_999)));
        assert!(deadline.is_expired_relative_to(BootTimestamp::new(boot_a, 10_000_000_000)));
        assert!(deadline.is_expired_relative_to(BootTimestamp::new(boot_a, 10_000_000_001)));
    }

    #[test]
    fn boot_timestamp_fails_closed_on_zero_boot_id() {
        let zero = [0u8; 16];
        let valid = [0xAA; 16];

        // Fail-closed (B-3): all-zero boot_id always reports expired, even with far-future boot_ns.
        assert!(
            BootTimestamp::new(zero, u64::MAX).is_expired_relative_to(BootTimestamp::new(zero, 0))
        );
        assert!(
            BootTimestamp::new(zero, u64::MAX).is_expired_relative_to(BootTimestamp::new(valid, 0))
        );
        assert!(
            BootTimestamp::new(valid, u64::MAX).is_expired_relative_to(BootTimestamp::new(zero, 0))
        );
    }

    #[test]
    fn op_deadline_evaluates_all_three_axes() {
        let boot_id = [0x11; 16];
        let awake_now = AwakeInstant::from_millis(100);
        let boot_now = BootTimestamp::new(boot_id, 500_000_000);
        let cal_now = CalendarTimestamp::from_nanos(1_700_000_000_000_000_000);

        // Awake axis
        let awake_future = OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_millis(101)));
        let awake_exact = OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_millis(100)));
        let awake_past = OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_millis(50)));
        assert!(!awake_future.is_expired(awake_now, boot_now, cal_now));
        assert!(awake_exact.is_expired(awake_now, boot_now, cal_now));
        assert!(awake_past.is_expired(awake_now, boot_now, cal_now));

        // Boot axis (same boot and mismatched boot)
        let boot_future = OpDeadline::Boot(BootTimestamp::new(boot_id, 600_000_000));
        let boot_exact = OpDeadline::Boot(BootTimestamp::new(boot_id, 500_000_000));
        let boot_other = OpDeadline::Boot(BootTimestamp::new([0x22; 16], 999_999_999));
        assert!(!boot_future.is_expired(awake_now, boot_now, cal_now));
        assert!(boot_exact.is_expired(awake_now, boot_now, cal_now));
        assert!(boot_other.is_expired(awake_now, boot_now, cal_now));

        // Calendar axis (including negative pre-epoch timestamps)
        let cal_future = OpDeadline::Calendar(CalendarDeadline(CalendarTimestamp::from_nanos(
            cal_now.0 + 1,
        )));
        let cal_exact = OpDeadline::Calendar(CalendarDeadline(cal_now));
        let cal_past = OpDeadline::Calendar(CalendarDeadline(CalendarTimestamp::from_nanos(-100)));
        assert!(!cal_future.is_expired(awake_now, boot_now, cal_now));
        assert!(cal_exact.is_expired(awake_now, boot_now, cal_now));
        assert!(cal_past.is_expired(awake_now, boot_now, cal_now));
    }

    #[test]
    fn parse_boot_id_uuid_accepts_valid_and_rejects_malformed() {
        let expected = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];

        assert_eq!(
            parse_boot_id_uuid("01234567-89ab-cdef-fedc-ba9876543210\n"),
            Some(expected)
        );
        assert_eq!(
            parse_boot_id_uuid("  01234567-89AB-CDEF-FEDC-BA9876543210  "),
            Some(expected)
        );
        assert_eq!(
            parse_boot_id_uuid("0123456789abcdeffedcba9876543210"),
            Some(expected)
        );

        // Malformed inputs
        assert_eq!(parse_boot_id_uuid(""), None);
        assert_eq!(
            parse_boot_id_uuid("01234567-89ab-cdef-fedc-ba987654321"),
            None
        );
        assert_eq!(
            parse_boot_id_uuid("01234567_89ab_cdef_fedc_ba9876543210"),
            None
        );
        assert_eq!(
            parse_boot_id_uuid("01234567-89ab-cdef-fedc-ba987654321g"),
            None
        );
        assert_eq!(
            parse_boot_id_uuid("0123456-789ab-cdef-fedc-ba9876543210"),
            None
        );
    }

    #[test]
    fn mock_deterministic_clock_advances_and_switches_boot_id() {
        let id1 = [1u8; 16];
        let id2 = [2u8; 16];
        let clock = MockDeterministicClock::new(id1, 1_000, 2_000, 100);

        assert_eq!(clock.awake_now(), AwakeInstant::from_nanos(1_000));
        assert_eq!(clock.boot_now(), BootTimestamp::new(id1, 2_000));
        assert_eq!(clock.calendar_now(), CalendarTimestamp::from_nanos(100));

        clock.advance_awake(Duration::from_millis(5));
        clock.advance_boot(Duration::from_millis(10));
        clock.set_calendar(CalendarTimestamp::from_nanos(999));

        assert_eq!(clock.awake_now(), AwakeInstant::from_nanos(5_001_000));
        assert_eq!(clock.boot_now(), BootTimestamp::new(id1, 10_002_000));
        assert_eq!(clock.calendar_now(), CalendarTimestamp::from_nanos(999));

        // Simulate reboot: boot_id changes, prior Boot deadline expires
        let prior_deadline = OpDeadline::Boot(BootTimestamp::new(id1, 999_999_999));
        assert!(!prior_deadline.is_expired(
            clock.awake_now(),
            clock.boot_now(),
            clock.calendar_now()
        ));

        clock.set_boot_id(id2);
        assert!(prior_deadline.is_expired(
            clock.awake_now(),
            clock.boot_now(),
            clock.calendar_now()
        ));
    }
}
