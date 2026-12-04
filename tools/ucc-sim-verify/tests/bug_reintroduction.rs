// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! `bug-reintroduction` corpus integration tests (`BUG-01` .. `BUG-16`).
//!
//! For each of the 16 historical v1.0 defects:
//! - Fixed implementation (`inject_bug = false`) MUST PASS (`Ok(())`).
//! - Buggy implementation (`inject_bug = true`) MUST BE CAUGHT (`Err(...)`).

use ucc_sim_verify::bug_corpus::{verify_bug_case, BugId, BUG_CATALOG};

fn assert_bug_caught_and_fix_passes(id: BugId) {
    assert!(
        verify_bug_case(id, false).is_ok(),
        "{id:?} fixed implementation unexpectedly failed: {:?}",
        verify_bug_case(id, false)
    );
    let err = verify_bug_case(id, true)
        .expect_err(&format!("{id:?} reintroduced defect was NOT caught!"));
    assert!(!err.is_empty());
}

#[test]
fn bug_01_07a6_touchpad_bit_leak_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug01);
}

#[test]
fn bug_02_07b9_charge_limit_below_20_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug02);
}

#[test]
fn bug_03_0743_ctgp_only_0x05_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug03);
}

#[test]
fn bug_04_pwbt_max_watts_without_eighth_scale_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug04);
}

#[test]
fn bug_05_07c5_bit4_thermal_disable_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug05);
}

#[test]
fn bug_06_all_zero_ramfan_curve_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug06);
}

#[test]
fn bug_07_pump_voltage_v12_unblocked_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug07);
}

#[test]
fn bug_08_enable_logo_black_fallback_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug08);
}

#[test]
fn bug_09_fan_writers_toctou_release_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug09);
}

#[test]
fn bug_10_o_cloexec_fd_leak_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug10);
}

#[test]
fn bug_11_windows_abs_ctgp_fail_open_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug11);
}

#[test]
fn bug_12_nvml_stale_cache_after_resume_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug12);
}

#[test]
fn bug_13_false_rolled_back_on_outcome_unknown_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug13);
}

#[test]
fn bug_14_reconciler_infinite_retry_on_conflict_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug14);
}

#[test]
fn bug_15_deadman_stale_gen_or_non_increasing_seq_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug15);
}

#[test]
fn bug_16_boot_timestamp_reboot_expiry_caught() {
    assert_bug_caught_and_fix_passes(BugId::Bug16);
}

#[test]
fn bug_corpus_all_16_catalog_entries_100_percent_caught() {
    assert_eq!(BUG_CATALOG.len(), 16);
    assert_eq!(BugId::ALL.len(), 16);

    let mut caught = 0usize;
    let mut fixed_passed = 0usize;
    for record in BUG_CATALOG {
        if verify_bug_case(record.id, false).is_ok() {
            fixed_passed += 1;
        }
        if verify_bug_case(record.id, true).is_err() {
            caught += 1;
        }
    }
    assert_eq!(fixed_passed, 16, "all 16 fixed implementations must pass");
    assert_eq!(caught, 16, "all 16 reintroduced v1.0 bugs must be caught");
}
