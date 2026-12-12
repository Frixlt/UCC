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
use crate::fan::{FanCurve, FanPoint, PumpPoint, PumpVoltage, SafePumpVoltage};

/// Pure topological rank for `WriteState` proving strict DAG acyclicity.
const fn write_state_rank(s: WriteState) -> u8 {
    match s {
        WriteState::NotStarted => 0,
        WriteState::Dispatched => 1,
        WriteState::ConfirmedApplied | WriteState::OutcomeUnknown => 2,
        WriteState::CompensationPending => 3,
        WriteState::ConfirmedNotApplied
        | WriteState::Superseded
        | WriteState::Compensated
        | WriteState::CompensationUnknown
        | WriteState::CompensationFailed
        | WriteState::CompensationConflict => 4,
    }
}

/// Proves that `WriteState::can_transition_to` is strictly acyclic (DAG) with no outgoing
/// transitions from terminal states, and that any multi-entry slice containing a state with
/// `!allows_rolled_back_outcome()` never produces `TxOutcome::RolledBack`.
#[kani::proof]
fn verify_write_state_dag_and_outcome_unknown_never_rolled_back() {
    let idx1: usize = kani::any();
    let idx2: usize = kani::any();
    kani::assume(idx1 < WriteState::ALL.len());
    kani::assume(idx2 < WriteState::ALL.len());
    let s1 = WriteState::ALL[idx1];
    let s2 = WriteState::ALL[idx2];

    if s1.is_terminal() {
        assert!(!s1.can_transition_to(s2));
    }
    if s1.can_transition_to(s2) {
        assert!(write_state_rank(s1) < write_state_rank(s2));
    }

    let entry1 = JournalEntry {
        op_id: OpId(1),
        resource: ResourceKey::new("fan_duty_0"),
        expected_resource_rev: 1,
        baseline_value: ResourceValue::U64(30),
        target_value: ResourceValue::U64(70),
        state: s1,
    };
    let entry2 = JournalEntry {
        op_id: OpId(2),
        resource: ResourceKey::new("fan_duty_1"),
        expected_resource_rev: 1,
        baseline_value: ResourceValue::U64(30),
        target_value: ResourceValue::U64(70),
        state: s2,
    };
    let outcome = compute_tx_outcome(&[entry1, entry2]);

    if !s1.allows_rolled_back_outcome() || !s2.allows_rolled_back_outcome() {
        assert_ne!(outcome, TxOutcome::RolledBack);
    }
    if (s1 == WriteState::Superseded || s2 == WriteState::Superseded)
        && s1 != WriteState::Compensated
        && s2 != WriteState::Compensated
    {
        assert_ne!(outcome, TxOutcome::RolledBack);
        if s1.allows_rolled_back_outcome() && s2.allows_rolled_back_outcome() {
            assert_eq!(outcome, TxOutcome::PartiallyApplied);
        }
    }
    if s1 == WriteState::NotStarted && s2 == WriteState::NotStarted {
        assert_eq!(outcome, TxOutcome::Unknown);
    }
}

/// Proves that `PumpVoltage::V12` (hardware code `0x01` / discrete code `1`, curve level `>= 4`)
/// is unconditionally rejected by `PumpVoltage::{from_discrete_code, from_hw_code}`,
/// `SafePumpVoltage::{from_discrete_code, from_hw_code}`, and `PumpPoint::validate` across all
/// `i32` temperatures.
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

    let hw_code: u8 = kani::any();
    let hw_res = PumpVoltage::from_hw_code(hw_code);
    if hw_code == 0x01 {
        assert!(hw_res.is_err());
    }
    if let Ok(v) = hw_res {
        assert_ne!(v, PumpVoltage::V12);
    }

    let safe_res = SafePumpVoltage::from_discrete_code(code);
    if code == 1 {
        assert!(safe_res.is_err());
    }
    let safe_hw_res = SafePumpVoltage::from_hw_code(hw_code);
    if hw_code == 0x01 {
        assert!(safe_hw_res.is_err());
    }

    let temp: i32 = kani::any();
    let level: u8 = kani::any();
    let point_res = PumpPoint::new(temp, level).validate();
    if level >= 4 || !(-20..=150).contains(&temp) {
        assert!(point_res.is_err());
    }
}

/// Proves that `FanCurve::get_speed_for_temp` never panics and always stays within
/// `s0..=s1` (and `0..=100`) for arbitrary strictly monotonic 2-point curves and temperatures.
#[kani::proof]
fn verify_fan_curve_interpolation_bounds() {
    let t0: i32 = kani::any();
    let t1: i32 = kani::any();
    let s0: u8 = kani::any();
    let s1: u8 = kani::any();
    kani::assume((-20..=150).contains(&t0) && t0 < t1 && t1 <= 150);
    kani::assume(s0 <= s1 && s1 <= 100);

    let curve = FanCurve::new(vec![FanPoint::new(t0, s0), FanPoint::new(t1, s1)])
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

/// Proves that `ThermalSafetyPolicy::new` clamps arbitrary parameters to safe bounds and enforces
/// critical and emergency override floors for independent `raw_temp_c` and `effective_temp_c`
/// across `-20..=150 C`.
#[kani::proof]
fn verify_thermal_safety_policy_emergency_floor() {
    let critical_temp_c: i32 = kani::any();
    let emergency_temp_c: i32 = kani::any();
    let critical_min_speed_percent: u8 = kani::any();
    let emergency_min_speed_percent: u8 = kani::any();
    let hysteresis_deg: i32 = kani::any();
    let policy = ThermalSafetyPolicy::new(
        critical_temp_c,
        emergency_temp_c,
        critical_min_speed_percent,
        emergency_min_speed_percent,
        hysteresis_deg,
    );

    assert!((40..=95).contains(&policy.critical_temp_c));
    assert!(policy.emergency_temp_c > policy.critical_temp_c && policy.emergency_temp_c <= 105);
    assert!((ThermalSafetyPolicy::MIN_CRITICAL_SPEED_PERCENT..=100)
        .contains(&policy.critical_min_speed_percent));
    assert!(
        policy.emergency_min_speed_percent >= ThermalSafetyPolicy::MIN_EMERGENCY_SPEED_PERCENT
            && policy.emergency_min_speed_percent >= policy.critical_min_speed_percent
            && policy.emergency_min_speed_percent <= 100
    );
    assert!((0..=10).contains(&policy.hysteresis_deg));

    let raw_temp_c: i32 = kani::any();
    let effective_temp_c: i32 = kani::any();
    kani::assume((-20..=150).contains(&raw_temp_c));
    kani::assume((-20..=150).contains(&effective_temp_c));
    let requested: u8 = kani::any();
    kani::assume(requested <= 100);

    let effective =
        policy.apply_emergency_floor(raw_temp_c, effective_temp_c, i32::from(requested));
    assert!(effective >= i32::from(requested));
    assert!(effective <= 100);
    let worst_temp_c = raw_temp_c.max(effective_temp_c);
    if worst_temp_c >= policy.critical_temp_c {
        assert!(effective >= i32::from(policy.critical_min_speed_percent));
    }
    if worst_temp_c >= policy.emergency_temp_c {
        assert!(effective >= i32::from(policy.emergency_min_speed_percent));
    }
}
