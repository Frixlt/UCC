// SPDX-License-Identifier: GPL-3.0-or-later
//! Kani bounded model-checking proof harnesses for `ucc-core` safety invariants.
//!
//! Run with:
//! ```bash
//! cargo kani -p ucc-core
//! ```

use crate::clock::BootTimestamp;
use crate::cooling::ThermalSafetyPolicy;
use crate::execution::{
    compute_tx_outcome, JournalEntry, OpId, ResourceKey, ResourceValue, TxOutcome, WriteState,
};
use crate::fan::{FanCurve, FanPoint, PumpPoint, PumpVoltage};

/// Proves that any `WriteState` with `!allows_rolled_back_outcome()` (including
/// `OutcomeUnknown`, `CompensationUnknown`, `CompensationFailed`, `CompensationConflict`)
/// never produces `TxOutcome::RolledBack` in `compute_tx_outcome`, and that terminal states
/// have no outgoing transitions.
#[kani::proof]
fn verify_write_state_dag_and_outcome_unknown_never_rolled_back() {
    let idx: usize = kani::any();
    kani::assume(idx < WriteState::ALL.len());
    let state = WriteState::ALL[idx];

    if state.is_terminal() {
        let next_idx: usize = kani::any();
        kani::assume(next_idx < WriteState::ALL.len());
        let next = WriteState::ALL[next_idx];
        assert!(!state.can_transition_to(next));
    }

    if !state.allows_rolled_back_outcome() {
        let entry = JournalEntry {
            op_id: OpId(1),
            resource: ResourceKey::new("fan_duty_0"),
            expected_resource_rev: 1,
            baseline_value: ResourceValue::U64(30),
            target_value: ResourceValue::U64(70),
            state,
        };
        assert_ne!(compute_tx_outcome(&[entry]), TxOutcome::RolledBack);
    }
}

/// Proves that `PumpVoltage::V12` (hardware code `1`, curve level `4`) is unconditionally
/// rejected by `PumpVoltage::from_discrete_code` and `PumpPoint::validate`.
#[kani::proof]
#[allow(deprecated)]
fn verify_pump_voltage_v12_always_rejected() {
    let code: i32 = kani::any();
    let res = PumpVoltage::from_discrete_code(code);
    if code == 1 {
        assert!(res.is_err());
    }
    if let Ok(v) = res {
        assert_ne!(v, PumpVoltage::V12);
    }

    let temp: u8 = kani::any();
    let level: u8 = kani::any();
    let point_res = PumpPoint::new(i32::from(temp), level).validate();
    if level == 4 {
        assert!(point_res.is_err());
    }
}

/// Proves that `FanCurve::get_speed_for_temp` never panics and always stays within
/// `s0..=s1` (and `0..=100`) for arbitrary strictly monotonic 2-point curves and temperatures.
#[kani::proof]
fn verify_fan_curve_interpolation_bounds() {
    let t0: u8 = kani::any();
    let t1: u8 = kani::any();
    let s0: u8 = kani::any();
    let s1: u8 = kani::any();
    kani::assume(t0 < t1 && t1 <= 120);
    kani::assume(s0 <= s1 && s1 <= 100);

    let curve = FanCurve::new(vec![
        FanPoint::new(i32::from(t0), s0),
        FanPoint::new(i32::from(t1), s1),
    ])
    .expect("strictly monotonic 2-point curve must validate");
    let temp_c: i32 = kani::any();
    kani::assume((-40..=150).contains(&temp_c));
    let speed = curve.get_speed_for_temp(temp_c);
    assert!(speed <= 100);
    assert!(speed >= i32::from(s0));
    assert!(speed <= i32::from(s1));
}

/// Proves that `BootTimestamp::is_expired_relative_to` fails closed (`true`) whenever
/// `boot_id` changes across a reboot, regardless of `boot_ns` values.
#[kani::proof]
fn verify_boot_timestamp_reboot_fail_closed() {
    let id_a: [u8; 16] = kani::any();
    let id_b: [u8; 16] = kani::any();
    kani::assume(id_a != id_b);
    let ns_a: u64 = kani::any();
    let ns_b: u64 = kani::any();

    let deadline = BootTimestamp::new(id_a, ns_a);
    let now = BootTimestamp::new(id_b, ns_b);
    assert!(deadline.is_expired_relative_to(now));
}

/// Proves that `ThermalSafetyPolicy` enforces emergency override at or above the
/// emergency threshold (`>= 80 C`), never permitting 0% fan duty at high temperatures.
#[kani::proof]
fn verify_thermal_safety_policy_emergency_floor() {
    let policy = ThermalSafetyPolicy::default();
    let temp_c: u8 = kani::any();
    kani::assume((80..=120).contains(&temp_c));
    let requested: u8 = kani::any();
    kani::assume(requested <= 100);

    let effective =
        policy.apply_emergency_floor(i32::from(temp_c), i32::from(temp_c), i32::from(requested));
    assert!(effective >= i32::from(requested));
    assert!(effective > 0);
}
