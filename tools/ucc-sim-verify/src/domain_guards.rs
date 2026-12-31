// SPDX-License-Identifier: GPL-3.0-or-later
//! Reusable domain safety guard validators and models exercised by the v1.0
//! bug-reintroduction corpus (`BUG-06`, `BUG-08`..`BUG-12`).

use std::sync::atomic::{AtomicI32, Ordering};

/// Validates a `1..=16`-point `(temp_c, duty_pct)` RamFan 1.5 curve against the
/// hardware-minimum tier of `SAFE-HW-003`:
/// - `1..=16` points, monotonic non-decreasing temperatures and duties, every duty `<= 100`.
/// - Curve must not be all-zero.
/// - Effective duty at `>= 80 C` must be `> 0%` (never 0% at critical temp).
/// - Effective duty at `>= 90 C` must be `>= 30%` (hardware EC minimum floor).
///
/// Note: The software policy override (`ucc_core::ThermalSafetyPolicy::DEFAULT`)
/// applies a stricter runtime clamp of `80%` at `>= 80 C` and `100%` at `>= 90 C`
/// on top of this hardware minimum floor.
pub fn validate_ramfan_curve(curve: &[(u8, u8)]) -> Result<(), &'static str> {
    if curve.is_empty() || curve.len() > 16 {
        return Err("RamFan curve must have between 1 and 16 points");
    }
    if curve.iter().any(|&(_, duty)| duty > 100) {
        return Err("RamFan duty exceeds 100%");
    }
    for w in curve.windows(2) {
        if w[1].0 < w[0].0 {
            return Err("RamFan temperatures must be monotonically non-decreasing");
        }
        if w[1].1 < w[0].1 {
            return Err("RamFan duties must be monotonically non-decreasing");
        }
    }
    if !curve.iter().any(|&(_, duty)| duty > 0) {
        return Err("all-zero RamFan curve is forbidden");
    }
    if curve
        .iter()
        .filter(|&&(t, _)| t >= 80)
        .any(|&(_, duty)| duty == 0)
    {
        return Err("RamFan duty at >= 80 C must not be 0%");
    }
    if curve
        .iter()
        .filter(|&&(t, _)| t >= 90)
        .any(|&(_, duty)| duty < 30)
    {
        return Err("RamFan duty at >= 90 C must be >= 30%");
    }
    // Check effective duty held at 80 C and 90 C even when highest breakpoint is < 90 C.
    let eff_at = |temp_c: u8| -> u8 {
        curve
            .iter()
            .rev()
            .find(|&&(t, _)| t <= temp_c)
            .map_or(curve[0].1, |&(_, d)| d)
    };
    if eff_at(80) == 0 {
        return Err("RamFan effective duty at 80 C must not be 0%");
    }
    if eff_at(90) < 30 {
        return Err("RamFan effective duty at 90 C must be >= 30%");
    }
    Ok(())
}

/// Resolves whether the lid/logo LED should remain enabled for a target RGB color.
/// Pure black `(0, 0, 0)` must turn `enable_logo` off.
#[must_use]
pub const fn resolve_logo_enable(rgb: (u8, u8, u8)) -> bool {
    rgb.0 != 0 || rgb.1 != 0 || rgb.2 != 0
}

/// Atomic reference counter modeling `/dev/uwcc` manual-fan writer tracking
/// (`uwcc_fan_writers` in `kernel/uwcc-rs/src/acpi_shim.c`).
#[derive(Debug)]
pub struct FanWritersRefcount {
    active: AtomicI32,
}

impl FanWritersRefcount {
    #[must_use]
    pub const fn new(initial: i32) -> Self {
        Self {
            active: AtomicI32::new(initial),
        }
    }

    /// Atomically decrements the active writer count and returns `true` iff this
    /// caller transitioned the count from `1 -> 0` (triggering auto-fan restore).
    pub fn release_and_should_restore_auto(&self) -> bool {
        let mut cur = self.active.load(Ordering::Acquire);
        loop {
            if cur <= 0 {
                return false;
            }
            match self.active.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(prev) => return prev == 1,
                Err(actual) => cur = actual,
            }
        }
    }

    #[must_use]
    pub fn count(&self) -> i32 {
        self.active.load(Ordering::Acquire)
    }
}

/// Linux `O_CLOEXEC` bit (`0o2000000` on x86_64/aarch64/riscv64) enforced on `/dev/uwcc` device descriptors.
pub const O_CLOEXEC_FLAG: u32 = 0x8_0000;

/// Validates that `/dev/uwcc` open flags include `O_CLOEXEC` so descriptors
/// never leak across `exec` into child processes.
pub const fn validate_uwcc_open_flags(open_flags: u32) -> Result<(), &'static str> {
    if (open_flags & O_CLOEXEC_FLAG) == 0 {
        return Err("missing O_CLOEXEC on /dev/uwcc descriptor");
    }
    Ok(())
}

/// Computes the Windows WMI cTGP offset above base TGP (fail-closed when
/// `known_base_tgp_w` is `None`).
pub const fn compute_windows_ctgp_offset(
    known_base_tgp_w: Option<u16>,
    requested_abs_ctgp_w: u16,
) -> Result<u16, &'static str> {
    match known_base_tgp_w {
        Some(base) if requested_abs_ctgp_w >= base => Ok(requested_abs_ctgp_w - base),
        Some(_) => Err("requested cTGP below base TGP"),
        None => Err("base TGP unknown; fail-closed"),
    }
}

/// Model of the NVML power-limit cache requiring explicit invalidation on
/// WMI `0xAB` AC/DC change or suspend/resume.
#[derive(Debug, Clone, Copy)]
pub struct NvmlPowerLimitCache {
    cached_power_limit_w: Option<u16>,
    hw_power_limit_w: u16,
}

impl NvmlPowerLimitCache {
    #[must_use]
    pub const fn new(initial_w: u16) -> Self {
        Self {
            cached_power_limit_w: Some(initial_w),
            hw_power_limit_w: initial_w,
        }
    }

    pub fn set_hardware_limit(&mut self, hw_w: u16) {
        self.hw_power_limit_w = hw_w;
    }

    pub fn invalidate_on_resume_or_ac_change(&mut self) {
        self.cached_power_limit_w = None;
    }

    #[must_use]
    pub const fn read_power_limit_w(&self) -> u16 {
        match self.cached_power_limit_w {
            Some(v) => v,
            None => self.hw_power_limit_w,
        }
    }

    #[must_use]
    pub const fn hardware_limit_w(&self) -> u16 {
        self.hw_power_limit_w
    }
}

/// Validates that a dead-man heartbeat sequence number strictly advances (`new_seq > last_seq`).
pub const fn validate_deadman_seq_monotonic(
    last_seq: u64,
    new_seq: u64,
) -> Result<(), &'static str> {
    if new_seq == u64::MAX || new_seq <= last_seq {
        return Err("dead-man heartbeat seq must be strictly increasing and < u64::MAX");
    }
    Ok(())
}
