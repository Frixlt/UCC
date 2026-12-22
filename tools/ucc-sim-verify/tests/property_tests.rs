// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! Phase 0a-Clock & Phase 1 Property-Based Tests (`>= 512` cases per property)
//! with deterministic shrinking and regression replay.

use ucc_sim_verify::ec_regs::{
    limits, mask, rmw_charge_mode_07a6, rmw_ctgp_only_0743, rmw_dynamic_boost_0743,
    validate_charge_end_07b9, validate_charge_mode_07a6_transition, validate_ctgp_db_0743,
    validate_ctgp_only_0743, validate_oem_byte5_07c5, validate_pwbt_eighth_watts,
    validate_pwdb_eighth_watts, validate_pwup, ChargeMode07A6, EcValidationError,
};
use ucc_sim_verify::prng::{
    parse_regression_seeds, run_property, PropConfig, Shrink, DEFAULT_PROP_CASES,
};
use ucc_sim_verify::write_state::{
    gen_op_sequence, write_state_index, ReconcileOutcome, TxOutcome, WriteOp, WriteState,
    WriteStateMachine,
};

#[derive(Debug, Clone, Copy)]
struct PairU8(u8, u8);

impl Shrink for PairU8 {
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for a in self.0.shrink() {
            out.push(Self(a, self.1));
        }
        for b in self.1.shrink() {
            out.push(Self(self.0, b));
        }
        out
    }
}

#[derive(Debug, Clone, Copy)]
struct GpuPowerTuple {
    pwbt: u16,
    pwdb: u16,
    pwup: u8,
}

impl Shrink for GpuPowerTuple {
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for pwbt in self.pwbt.shrink() {
            out.push(Self { pwbt, ..*self });
        }
        for pwdb in self.pwdb.shrink() {
            out.push(Self { pwdb, ..*self });
        }
        for pwup in self.pwup.shrink() {
            out.push(Self { pwup, ..*self });
        }
        out
    }
}

#[test]
fn prop_ec_07a6_mask_0x30_preserves_unrelated_bits() {
    let cfg = PropConfig::new(0xA107_A601_0000_0001, DEFAULT_PROP_CASES);
    let ran = run_property(
        cfg,
        |rng| PairU8(rng.next_u8(), rng.next_u8()),
        |&PairU8(initial, mode_idx)| {
            let mode = ChargeMode07A6::from_index(mode_idx);
            let next = rmw_charge_mode_07a6(initial, mode);

            // Bits outside 0x30 (including BIT(3) touchpad LED) MUST be untouched.
            if (initial & !mask::CHARGE_MODE_07A6) != (next & !mask::CHARGE_MODE_07A6) {
                return Err(format!(
                    "0x07A6 leaked bits outside 0x30: old=0x{initial:02X}, new=0x{next:02X}"
                ));
            }
            if (next & mask::CHARGE_MODE_07A6) != mode.bits() {
                return Err(format!(
                    "0x07A6 mode bits mismatch: expected 0x{:02X}, got 0x{:02X}",
                    mode.bits(),
                    next & mask::CHARGE_MODE_07A6
                ));
            }
            validate_charge_mode_07a6_transition(initial, next)
                .map(|_| ())
                .map_err(|e| format!("unexpected rejection: {e:?}"))?;

            // Any write that flips BIT(3) (touchpad LED) must be rejected.
            let leaked = next ^ mask::TOUCHPAD_LED_07A6;
            if validate_charge_mode_07a6_transition(initial, leaked).is_ok() {
                return Err(format!(
                    "validator failed to reject touchpad BIT(3) flip: old=0x{initial:02X}, leaked=0x{leaked:02X}"
                ));
            }
            Ok(())
        },
    )
    .expect("0x07A6 property must hold across >= 512 cases");
    assert!(ran >= 512);
}

#[test]
fn prop_ec_07b9_charge_limit_0_or_20_to_100_and_no_bit7() {
    let cfg = PropConfig::new(0xB907_B902_0000_0002, DEFAULT_PROP_CASES);
    let ran = run_property(
        cfg,
        |rng| rng.next_u8(),
        |&raw| {
            let expected_valid = raw == 0
                || ((limits::CHARGE_END_MIN_NONZERO..=limits::CHARGE_END_MAX).contains(&raw)
                    && (raw & mask::CHARGE_CTRL_REACHED_BIT7) == 0);
            let res = validate_charge_end_07b9(raw);
            if res.is_ok() != expected_valid {
                return Err(format!(
                    "0x07B9 mismatch for raw=0x{raw:02X} ({raw}): expected_valid={expected_valid}, got={res:?}"
                ));
            }
            // Cross-check against real production ucc_core::validate_charging_thresholds.
            let prod_end = if raw == 0 { None } else { Some(raw) };
            let prod_res = ucc_core::validate_charging_thresholds(None, prod_end);
            if prod_res.is_ok() != expected_valid {
                return Err(format!(
                    "production validate_charging_thresholds mismatch for end={raw}: expected_valid={expected_valid}, got={prod_res:?}"
                ));
            }
            Ok(())
        },
    )
    .expect("0x07B9 property must hold across >= 512 cases");
    assert!(ran >= 512);
}

#[test]
fn prop_ec_07c5_bit4_thermal_disable_forbidden() {
    let cfg = PropConfig::new(0xC507_C503_0000_0003, DEFAULT_PROP_CASES);
    let ran = run_property(
        cfg,
        |rng| rng.next_u8(),
        |&raw| {
            let has_thermal_disable = (raw & mask::THERMAL_DISABLE_07C5_BIT4) != 0;
            let res = validate_oem_byte5_07c5(raw);
            if has_thermal_disable {
                if res != Err(EcValidationError::ThermalDisableForbidden(raw)) {
                    return Err(format!(
                        "0x07C5 BIT(4) must be rejected for 0x{raw:02X}, got {res:?}"
                    ));
                }
            } else if res != Ok(raw) {
                return Err(format!(
                    "0x07C5 without BIT(4) should pass for 0x{raw:02X}, got {res:?}"
                ));
            }
            Ok(())
        },
    )
    .expect("0x07C5 BIT(4) property must hold across >= 512 cases");
    assert!(ran >= 512);
}

#[test]
fn prop_ec_0743_ctgp_and_dynamic_boost_control() {
    let cfg = PropConfig::new(0x4307_4304_0000_0004, DEFAULT_PROP_CASES);
    let ran = run_property(
        cfg,
        |rng| PairU8(rng.next_u8(), rng.next_u8()),
        |&PairU8(raw_reg, flags)| {
            let enable = (flags & 1) != 0;
            let ctgp_next = rmw_ctgp_only_0743(raw_reg, enable);
            // cTGP-only must set/clear BIT(2) according to `enable` and preserve BITS(7:3), BIT(1), BIT(0).
            if ((ctgp_next & mask::CTGP_LATCH_BIT2) != 0) != enable {
                return Err(format!(
                    "cTGP BIT(2) mismatch for enable={enable}: 0x{ctgp_next:02X}"
                ));
            }
            validate_ctgp_only_0743(raw_reg, ctgp_next)
                .map_err(|e| format!("ctgp-only validator failed: {e:?}"))?;

            // Dynamic Boost RMW must set BIT(0) apply trigger, toggle BIT(1), and preserve BITS(7:2).
            let db_next = rmw_dynamic_boost_0743(raw_reg, enable);
            if ((db_next ^ raw_reg) & !(mask::DB_APPLY_BIT0 | mask::DB_ENABLE_BIT1)) != 0 {
                return Err(format!(
                    "DB update clobbered BITS(7:2): old=0x{raw_reg:02X} new=0x{db_next:02X}"
                ));
            }
            if (db_next & mask::DB_APPLY_BIT0) == 0 {
                return Err(format!("DB update missing BIT(0) trigger: 0x{db_next:02X}"));
            }
            let db_enabled = (db_next & mask::DB_ENABLE_BIT1) != 0;
            if db_enabled != enable {
                return Err(format!(
                    "DB BIT(1) mismatch: expected {enable}, got 0x{db_next:02X}"
                ));
            }
            validate_ctgp_db_0743(raw_reg, db_next)
                .map_err(|e| format!("ctgp/db validator failed: {e:?}"))?;
            // Negative mutation check: flipping any upper reserved bit in BITS(7:3) must be rejected.
            let upper_bit = 1u8 << (3 + (flags % 5));
            let mutated = db_next ^ upper_bit;
            if validate_ctgp_db_0743(raw_reg, mutated).is_ok() {
                return Err(format!(
                    "validate_ctgp_db_0743 failed to reject BITS(7:3) flip: old=0x{raw_reg:02X} mutated=0x{mutated:02X}"
                ));
            }
            Ok(())
        },
    )
    .expect("0x0743 cTGP/DB property must hold across >= 512 cases");
    assert!(ran >= 512);
}

#[test]
fn prop_gpu_pwbt_pwdb_pwup_bounds() {
    let cfg = PropConfig::new(0x9B70_DB05_0000_0005, DEFAULT_PROP_CASES);
    let ran = run_property(
        cfg,
        |rng| GpuPowerTuple {
            pwbt: rng.gen_inclusive_u16(0, 4096),
            pwdb: rng.gen_inclusive_u16(0, 2048),
            pwup: rng.next_u8(),
        },
        |t| {
            let pwbt_ok = validate_pwbt_eighth_watts(t.pwbt).is_ok();
            if pwbt_ok != (t.pwbt <= limits::PWBT_MAX_EIGHTH_WATTS) {
                return Err(format!("PWBT bound mismatch for {}", t.pwbt));
            }
            let pwdb_ok = validate_pwdb_eighth_watts(t.pwdb).is_ok();
            if pwdb_ok != (t.pwdb <= limits::PWDB_MAX_EIGHTH_WATTS) {
                return Err(format!("PWDB bound mismatch for {}", t.pwdb));
            }
            let pwup_ok = validate_pwup(t.pwup).is_ok();
            if pwup_ok != (t.pwup <= limits::PWUP_MAX_INDEX) {
                return Err(format!("PWUP bound mismatch for {}", t.pwup));
            }
            Ok(())
        },
    )
    .expect("PWBT/PWDB/PWUP property must hold across >= 512 cases");
    assert!(ran >= 512);
}

#[test]
fn prop_write_state_11_states_closed_and_no_false_rolled_back() {
    assert_eq!(WriteState::ALL.len(), 11);

    let cfg = PropConfig::new(0x57A7_E006_0000_0006, DEFAULT_PROP_CASES);
    let mut visited_mask: u16 = 0;

    let ran = run_property(
        cfg,
        gen_op_sequence,
        |ops| {
            if ops.is_empty() {
                return Ok(());
            }
            let mut sm = WriteStateMachine::new();
            visited_mask |= 1u16 << write_state_index(sm.state);

            for &op in ops {
                let prev = sm.state;
                let next = sm.apply(op);
                visited_mask |= 1u16 << write_state_index(next);
                sm.check_invariants()?;

                if sm.tx_outcome == TxOutcome::RolledBack && !next.allows_rolled_back_outcome() {
                    return Err(format!(
                        "TxOutcome::RolledBack reported for disallowed canonical WriteState::{next:?} (prev={prev:?}, op={op:?})"
                    ));
                }
            }
            Ok(())
        },
    )
    .expect("WriteState stateful property must hold across >= 512 sequences of 10..=50 ops");

    assert!(ran >= 512);
    // Confirm all 11 canonical ucc_core::execution::WriteState variants are exercised.
    assert_eq!(
        visited_mask.count_ones() as usize,
        WriteState::ALL.len(),
        "expected all 11 canonical WriteState variants to be exercised, visited mask: 0b{visited_mask:011b}"
    );

    // Explicitly verify C04 witness: OutcomeUnknown -> CompensationPending -> Compensated -> TxOutcome::RolledBack.
    let mut c04 = WriteStateMachine::new();
    assert_eq!(c04.apply(WriteOp::Dispatch), WriteState::Dispatched);
    assert_eq!(c04.apply(WriteOp::Timeout), WriteState::OutcomeUnknown);
    assert_ne!(c04.tx_outcome, TxOutcome::RolledBack);
    assert_eq!(
        c04.apply(WriteOp::StartCompensation),
        WriteState::CompensationPending
    );
    assert_ne!(c04.tx_outcome, TxOutcome::RolledBack);
    assert_eq!(
        c04.apply(WriteOp::Reconcile(ReconcileOutcome::ConfirmedCompensated)),
        WriteState::Compensated
    );
    assert_eq!(c04.tx_outcome, TxOutcome::RolledBack);
    c04.check_invariants()
        .expect("C04 path must satisfy invariants");
}

#[test]
fn prop_shrinking_minimizes_counterexample_deterministically() {
    // Deliberately test a failing predicate on sequences of 10..=50 ops to verify shrinking
    // reduces a long failing trace down to a minimal 1-op counterexample.
    let cfg = PropConfig::new(0xDEAD_BEEF_0000_0001, DEFAULT_PROP_CASES);
    let failure = run_property(cfg, gen_op_sequence, |ops| {
        if ops.contains(&WriteOp::ThermalOverride) {
            Err("intentional failure on ThermalOverride".to_string())
        } else {
            Ok(())
        }
    })
    .expect_err("intentional failing property must fail and shrink");

    assert!(failure.original_input.len() >= 10);
    assert_eq!(failure.minimal_input, vec![WriteOp::ThermalOverride]);
    assert!(failure.shrink_steps > 0);
}

#[test]
fn prop_regression_file_replays_all_recorded_seeds() {
    let raw = include_str!("../proptest-regressions/regressions.txt");
    let seeds = parse_regression_seeds(raw).expect("regressions.txt must parse cleanly");
    assert!(
        seeds.len() >= 7,
        "expected at least 7 regression seeds, got {}",
        seeds.len()
    );

    // Negative test: malformed line fails loudly instead of silently dropping.
    assert!(parse_regression_seeds(
        "broken_line_without_seed
"
    )
    .is_err());
    assert!(parse_regression_seeds(
        "bad_hex 0xZZZ
"
    )
    .is_err());

    // Pin hardware-spec constants against literal spec values so SUT drift cannot mask property tests.
    assert_eq!(limits::CHARGE_END_MIN_NONZERO, 20);
    assert_eq!(limits::CHARGE_END_MAX, 100);
    assert_eq!(mask::CHARGE_MODE_07A6, 0x30);
    assert_eq!(mask::TOUCHPAD_LED_07A6, 0x08);
    assert_eq!(mask::DB_APPLY_BIT0, 0x01);
    assert_eq!(mask::DB_ENABLE_BIT1, 0x02);
    assert_eq!(mask::CTGP_LATCH_BIT2, 0x04);
    assert_eq!(mask::CTGP_DB_VALID_BITS, 0x07);
    assert_eq!(mask::CHARGE_CTRL_REACHED_BIT7, 0x80);
    assert_eq!(mask::THERMAL_DISABLE_07C5_BIT4, 0x10);
    assert_eq!(limits::PWBT_MAX_EIGHTH_WATTS, 2400);
    assert_eq!(limits::PWDB_MAX_EIGHTH_WATTS, 800);
    assert_eq!(limits::PWUP_MAX_INDEX, 7);

    for (name, seed) in seeds {
        let cfg = PropConfig::new(seed, DEFAULT_PROP_CASES);
        let ran = match name.as_str() {
            "ec_07a6_mask_preservation" => run_property(
                cfg,
                |rng| PairU8(rng.next_u8(), rng.next_u8()),
                |&PairU8(initial, mode_idx)| {
                    let mode = ChargeMode07A6::from_index(mode_idx);
                    let next = rmw_charge_mode_07a6(initial, mode);
                    validate_charge_mode_07a6_transition(initial, next)
                        .map_err(|e| format!("{e:?}"))?;
                    if (next & 0x30) != mode.bits() {
                        return Err(format!("0x07A6 mode bits mismatch: 0x{next:02X}"));
                    }
                    let bad_next = next ^ mask::TOUCHPAD_LED_07A6;
                    if validate_charge_mode_07a6_transition(initial, bad_next).is_ok() {
                        return Err("0x07A6 validator failed to reject touchpad LED flip".to_owned());
                    }
                    Ok(())
                },
            )
            .map_err(|e| format!("{e:?}")),
            "ec_07b9_charge_limit_bounds" => run_property(
                cfg,
                |rng| rng.next_u8(),
                |&raw| {
                    let expected = raw == 0
                        || ((limits::CHARGE_END_MIN_NONZERO..=limits::CHARGE_END_MAX)
                            .contains(&raw)
                            && (raw & mask::CHARGE_CTRL_REACHED_BIT7) == 0);
                    if validate_charge_end_07b9(raw).is_ok() != expected {
                        return Err(format!("0x07B9 mismatch for 0x{raw:02X}"));
                    }
                    Ok(())
                },
            )
            .map_err(|e| format!("{e:?}")),
            "ec_07c5_thermal_disable_guard" => run_property(
                cfg,
                |rng| rng.next_u8(),
                |&raw| {
                    let forbidden = (raw & mask::THERMAL_DISABLE_07C5_BIT4) != 0;
                    if validate_oem_byte5_07c5(raw).is_err() != forbidden {
                        return Err(format!("0x07C5 mismatch for 0x{raw:02X}"));
                    }
                    Ok(())
                },
            )
            .map_err(|e| format!("{e:?}")),
            "ec_0743_ctgp_db_control" => run_property(
                cfg,
                |rng| PairU8(rng.next_u8(), rng.next_u8()),
                |&PairU8(raw_reg, flags)| {
                    let enable = (flags & 1) != 0;
                    let ctgp_next = rmw_ctgp_only_0743(raw_reg, enable);
                    validate_ctgp_only_0743(raw_reg, ctgp_next)
                        .map_err(|e| format!("{e:?}"))?;
                    if ((ctgp_next & 0x04) != 0) != enable {
                        return Err(format!("0x0743 BIT(2) mismatch: 0x{ctgp_next:02X}"));
                    }
                    let db_next = rmw_dynamic_boost_0743(raw_reg, enable);
                    if ((db_next ^ raw_reg) & !0x03) != 0 {
                        return Err(format!("0x0743 DB clobbered BITS(7:2): 0x{db_next:02X}"));
                    }
                    if (db_next & 0x01) == 0 || ((db_next & 0x02) != 0) != enable {
                        return Err(format!("0x0743 DB bits mismatch: 0x{db_next:02X}"));
                    }
                    Ok(())
                },
            )
            .map_err(|e| format!("{e:?}")),
            "gpu_pwbt_pwdb_pwup_bounds" => run_property(
                cfg,
                |rng| GpuPowerTuple {
                    pwbt: rng.gen_inclusive_u16(0, 4096),
                    pwdb: rng.gen_inclusive_u16(0, 2048),
                    pwup: rng.next_u8(),
                },
                |t| {
                    if validate_pwbt_eighth_watts(t.pwbt).is_ok()
                        != (t.pwbt <= limits::PWBT_MAX_EIGHTH_WATTS)
                    {
                        return Err(format!("PWBT mismatch for {}", t.pwbt));
                    }
                    if validate_pwdb_eighth_watts(t.pwdb).is_ok()
                        != (t.pwdb <= limits::PWDB_MAX_EIGHTH_WATTS)
                    {
                        return Err(format!("PWDB mismatch for {}", t.pwdb));
                    }
                    if validate_pwup(t.pwup).is_ok() != (t.pwup <= limits::PWUP_MAX_INDEX) {
                        return Err(format!("PWUP mismatch for {}", t.pwup));
                    }
                    Ok(())
                },
            )
            .map_err(|e| format!("{e:?}")),
            "write_state_11_closure_and_no_false_rollback"
            | "write_state_stateful_sequences_10_to_50" => {
                run_property(cfg, gen_op_sequence, |ops| {
                    let mut sm = WriteStateMachine::new();
                    for &op in ops {
                        let prev = sm.state;
                        let next = sm.apply(op);
                        sm.check_invariants()?;
                        if sm.tx_outcome == TxOutcome::RolledBack
                            && !next.allows_rolled_back_outcome()
                        {
                            return Err(format!(
                                "regression replay reported RolledBack for disallowed state {next:?} (prev={prev:?}, op={op:?})"
                            ));
                        }
                    }
                    Ok(())
                })
                .map_err(|e| format!("{e:?}"))
            }
            unknown => panic!("unknown regression property in regressions.txt: `{unknown}`"),
        }
        .unwrap_or_else(|err| panic!("regression seed {name} (0x{seed:X}) failed: {err:?}"));
        assert_eq!(ran, DEFAULT_PROP_CASES);
    }
}

#[test]
fn prop_core_write_state_c04_contract_matches_closed_transitions() {
    use ucc_core::execution::WriteState as CoreWriteState;

    assert_eq!(CoreWriteState::ALL.len(), 11);
    assert!(CoreWriteState::CompensationConflict.is_terminal());
    assert!(!CoreWriteState::OutcomeUnknown.allows_rolled_back_outcome());
    assert!(!CoreWriteState::CompensationConflict.allows_rolled_back_outcome());
    // C04: OutcomeUnknown -> CompensationPending -> Compensated -> RolledBack is allowed after retire.
    assert!(CoreWriteState::OutcomeUnknown.can_transition_to(CoreWriteState::CompensationPending));
    assert!(CoreWriteState::CompensationPending.can_transition_to(CoreWriteState::Compensated));
    assert!(CoreWriteState::Compensated.allows_rolled_back_outcome());
    for target in CoreWriteState::ALL {
        assert!(
            !CoreWriteState::CompensationConflict.can_transition_to(target),
            "C04 terminal CompensationConflict must reject transition to {target:?}"
        );
    }
}

#[test]
fn prop_production_config_and_hardware_validators_agree_on_bounds() {
    use ucc_config::{ConfigManager, UccSettings};
    use ucc_contracts::{ActionPayload, CoreCommand};
    use ucc_core::charging::ChargingPolicy;
    use ucc_hardware::{RamFanCurve, RamFanPoint};

    let cfg = PropConfig::new(0xC0AF_1607_0000_0007, DEFAULT_PROP_CASES);
    let mut settings = UccSettings::default();
    let ran = run_property(
        cfg,
        |rng| PairU8(rng.next_u8(), rng.next_u8()),
        |&PairU8(start, end)| {
            let policy = ChargingPolicy {
                start_threshold: Some(start),
                end_threshold: Some(end),
                ..ChargingPolicy::default()
            };
            let expected_policy_ok =
                (20..=95).contains(&start) && (20..=100).contains(&end) && start < end;
            if policy.validate().is_ok() != expected_policy_ok {
                return Err(format!(
                    "ChargingPolicy::validate mismatch for ({start}, {end})"
                ));
            }

            settings.charge_start_threshold = Some(start);
            settings.charge_end_threshold = Some(end);
            let settings_ok = ConfigManager::validate_settings(&settings).is_ok();
            if settings_ok != expected_policy_ok {
                return Err(format!(
                    "ucc_config::validate_settings mismatch for ({start}, {end}): got {settings_ok}, expected {expected_policy_ok}"
                ));
            }

            let expected_cmd_ok =
                (20..=95).contains(&start) && (20..=100).contains(&end) && start < end;
            let cmd_ok = ActionPayload::Core(CoreCommand::SetChargeThresholds {
                start_percent: start,
                end_percent: end,
            })
            .validate_pre_auth()
            .is_ok();
            if cmd_ok != expected_cmd_ok {
                return Err(format!(
                    "ActionPayload SetChargeThresholds mismatch for ({start}, {end})"
                ));
            }
            Ok(())
        },
    )
    .expect("production config/contract/core charging property must hold across >= 512 cases");
    assert!(ran >= 512);

    // Production ucc_hardware::RamFanCurve rejects all-zero and SAFE-HW-003-violating curves
    // (< 30% effective duty at 90 C) and accepts valid monotonic SAFE-HW-003-compliant curves.
    let zero_pts = [RamFanPoint::new(40, 0), RamFanPoint::new(95, 0)];
    assert!(RamFanCurve::from_points(&zero_pts, &zero_pts).is_err());
    let unsafe_high_temp_pts = [RamFanPoint::new(40, 20), RamFanPoint::new(95, 100)];
    assert!(RamFanCurve::from_points(&unsafe_high_temp_pts, &unsafe_high_temp_pts).is_err());
    let valid_pts = [
        RamFanPoint::new(40, 20),
        RamFanPoint::new(80, 40),
        RamFanPoint::new(95, 100),
    ];
    assert!(RamFanCurve::from_points(&valid_pts, &valid_pts).is_ok());
}

#[test]
fn prop_ec_07d0_charge_start_0_or_20_to_95() {
    use ucc_sim_verify::ec_regs::{validate_charge_start_07d0, EcValidationError};
    for raw in 0u8..=255 {
        let expected_ok = raw == 0 || (20..=95).contains(&raw);
        let res = validate_charge_start_07d0(raw);
        assert_eq!(
            res.is_ok(),
            expected_ok,
            "0x07D0 validation mismatch for raw={raw}: {res:?}"
        );
        if !expected_ok {
            assert_eq!(res, Err(EcValidationError::InvalidChargeStart07D0(raw)));
        }
    }
}

#[test]
fn prop_charge_threshold_pair_enforces_start_less_than_end() {
    use ucc_sim_verify::ec_regs::validate_charge_thresholds_pair;
    let cfg = PropConfig::new(0x07D0_07B9_0000_0007, DEFAULT_PROP_CASES);
    let ran = run_property(
        cfg,
        |rng| PairU8(rng.next_u8(), rng.next_u8()),
        |&PairU8(start, end)| {
            let start_ok = start == 0 || (20..=95).contains(&start);
            let end_ok = end == 0 || (20..=100).contains(&end);
            // Hardware EC register pair contract (SAFE-HW-008):
            // orphaned (start > 0, end == 0) is rejected, and active pairs require end >= start + 5.
            let ec_pair_ok = start_ok
                && end_ok
                && (start == 0 || (end > 0 && end >= start.saturating_add(5)));
            let res = validate_charge_thresholds_pair(start, end);
            if res.is_ok() != ec_pair_ok {
                return Err(format!(
                    "charge pair mismatch for ({start}, {end}): expected={ec_pair_ok}, got={res:?}"
                ));
            }
            // Production ucc-core API accepts partial Option<u8> updates and currently checks start < end.
            let core_ok = start_ok && end_ok && (start == 0 || end == 0 || start < end);
            let prod_start = if start == 0 { None } else { Some(start) };
            let prod_end = if end == 0 { None } else { Some(end) };
            let prod_res = ucc_core::validate_charging_thresholds(prod_start, prod_end);
            if prod_res.is_ok() != core_ok {
                return Err(format!(
                    "production validate_charging_thresholds mismatch for ({start}, {end}): expected={core_ok}, got={prod_res:?}"
                ));
            }
            Ok(())
        },
    )
    .expect("charge threshold pair property must hold across >= 512 cases");
    assert!(ran >= 512);
}

#[test]
fn multi_entry_journal_compute_tx_outcome_combinations() {
    use ucc_core::execution::{
        compute_tx_outcome, JournalEntry, OpId, ResourceKey, ResourceValue,
        TxOutcome as CoreTxOutcome, WriteState as CoreWriteState,
    };

    let make = |id: u64, res: &str, state: CoreWriteState| JournalEntry {
        op_id: OpId(id),
        resource: ResourceKey::new(res),
        expected_resource_rev: 1,
        baseline_value: ResourceValue::U64(30),
        target_value: ResourceValue::U64(75),
        state,
    };

    // [Compensated, OutcomeUnknown] must NEVER claim RolledBack.
    let unknown_mix = [
        make(1, "fan_duty_0", CoreWriteState::Compensated),
        make(2, "fan_mode", CoreWriteState::OutcomeUnknown),
    ];
    assert_eq!(compute_tx_outcome(&unknown_mix), CoreTxOutcome::Unknown);

    // [Superseded, ConfirmedNotApplied] must NOT claim RolledBack.
    let superseded_mix = [
        make(1, "fan_duty_0", CoreWriteState::Superseded),
        make(2, "fan_mode", CoreWriteState::ConfirmedNotApplied),
    ];
    assert_ne!(
        compute_tx_outcome(&superseded_mix),
        CoreTxOutcome::RolledBack
    );

    // [ConfirmedApplied, CompensationConflict] must yield PartiallyApplied (never RolledBack).
    let conflict_mix = [
        make(1, "fan_duty_0", CoreWriteState::ConfirmedApplied),
        make(2, "fan_mode", CoreWriteState::CompensationConflict),
    ];
    assert_eq!(
        compute_tx_outcome(&conflict_mix),
        CoreTxOutcome::PartiallyApplied
    );

    // [Compensated, CompensationFailed] must NOT claim RolledBack.
    let failed_mix = [
        make(1, "fan_duty_0", CoreWriteState::Compensated),
        make(2, "fan_mode", CoreWriteState::CompensationFailed),
    ];
    assert_eq!(
        compute_tx_outcome(&failed_mix),
        CoreTxOutcome::PartiallyApplied
    );

    // [Compensated, ConfirmedNotApplied] is a valid complete rollback.
    let clean_rb = [
        make(1, "fan_duty_0", CoreWriteState::Compensated),
        make(2, "fan_mode", CoreWriteState::ConfirmedNotApplied),
    ];
    assert_eq!(compute_tx_outcome(&clean_rb), CoreTxOutcome::RolledBack);
}
