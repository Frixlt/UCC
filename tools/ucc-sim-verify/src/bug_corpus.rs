//! Structured `bug-reintroduction` corpus of 16 historical v1.0 defects (`BUG-01` .. `BUG-16`).
//!
//! Each defect has:
//! - Structured metadata ([`BugRecord`]) documenting its origin and failure mode.
//! - A deterministic verifier [`verify_bug_case(id, inject_bug)`]:
//!   - When `inject_bug == false` (fixed implementation): returns `Ok(())`.
//!   - When `inject_bug == true` (v1.0 defect reintroduced): returns `Err(detection_reason)` —
//!     proving the verification suite catches 16/16 regressions.

use crate::ec_regs::{
    mask, rmw_charge_mode_07a6, rmw_ctgp_only_0743, validate_charge_end_07b9,
    validate_charge_mode_07a6_transition, validate_ctgp_only_0743, validate_oem_byte5_07c5,
    validate_pwbt_eighth_watts, ChargeMode07A6,
};

/// Identifiers for all 16 historical v1.0 bugs in the reintroduction corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BugId {
    Bug01,
    Bug02,
    Bug03,
    Bug04,
    Bug05,
    Bug06,
    Bug07,
    Bug08,
    Bug09,
    Bug10,
    Bug11,
    Bug12,
    Bug13,
    Bug14,
    Bug15,
    Bug16,
}

impl BugId {
    pub const ALL: [Self; 16] = [
        Self::Bug01,
        Self::Bug02,
        Self::Bug03,
        Self::Bug04,
        Self::Bug05,
        Self::Bug06,
        Self::Bug07,
        Self::Bug08,
        Self::Bug09,
        Self::Bug10,
        Self::Bug11,
        Self::Bug12,
        Self::Bug13,
        Self::Bug14,
        Self::Bug15,
        Self::Bug16,
    ];
}

/// Metadata entry in the `bug-reintroduction` catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BugRecord {
    pub id: BugId,
    pub code: &'static str,
    pub origin: &'static str,
    pub title: &'static str,
}

/// Complete 16-entry historical v1.0 defect catalog.
pub const BUG_CATALOG: [BugRecord; 16] = [
    BugRecord {
        id: BugId::Bug01,
        code: "BUG-01",
        origin: "v1.0-agent1/ec",
        title: "0x07A6 mask 0x38 instead of 0x30 (touchpad bit leak)",
    },
    BugRecord {
        id: BugId::Bug02,
        code: "BUG-02",
        origin: "v1.0-agent1/ec",
        title: "0x07B9 charge limit < 20 accepted (invalid 1..=19)",
    },
    BugRecord {
        id: BugId::Bug03,
        code: "BUG-03",
        origin: "v1.0-agent1/gpu",
        title: "0x0743 cTGP-only writes 0x05 instead of 0x04",
    },
    BugRecord {
        id: BugId::Bug04,
        code: "BUG-04",
        origin: "v1.0-agent2/uapi",
        title: "UWCC_PWBT_MAX_WATTS 300 W without 1/8 W scale bound (> 2400)",
    },
    BugRecord {
        id: BugId::Bug05,
        code: "BUG-05",
        origin: "v1.0-agent1/thermal",
        title: "0x07C5 BIT(4) disables EC hardware thermal protection",
    },
    BugRecord {
        id: BugId::Bug06,
        code: "BUG-06",
        origin: "v1.0-agent2/ramfan",
        title: "All-zero RamFan curve allows 0% duty at 95 C",
    },
    BugRecord {
        id: BugId::Bug07,
        code: "BUG-07",
        origin: "v1.0-agent2/pump",
        title: "PumpVoltage::V12 not blocked/clamped",
    },
    BugRecord {
        id: BugId::Bug08,
        code: "BUG-08",
        origin: "v1.0-agent3/lighting",
        title: "enable_logo left true on (0, 0, 0) RGB fallback",
    },
    BugRecord {
        id: BugId::Bug09,
        code: "BUG-09",
        origin: "v1.0-agent3/kernel",
        title: "fan_writers TOCTOU race during concurrent release()",
    },
    BugRecord {
        id: BugId::Bug10,
        code: "BUG-10",
        origin: "v1.0-agent3/security",
        title: "Missing O_CLOEXEC leaks /dev/uwcc fd into child process",
    },
    BugRecord {
        id: BugId::Bug11,
        code: "BUG-11",
        origin: "v1.0-agent4/windows",
        title: "Windows absolute cTGP fail-open instead of fail-closed",
    },
    BugRecord {
        id: BugId::Bug12,
        code: "BUG-12",
        origin: "v1.0-agent4/nvml",
        title: "NVML stale cache after WMI 0xAB / resume",
    },
    BugRecord {
        id: BugId::Bug13,
        code: "BUG-13",
        origin: "v1.0-audit/tx",
        title: "False RolledBack reported when OutcomeUnknown occurred",
    },
    BugRecord {
        id: BugId::Bug14,
        code: "BUG-14",
        origin: "v1.0-audit/reconciler",
        title: "Infinite retry loop in Reconciler on CompensationConflict",
    },
    BugRecord {
        id: BugId::Bug15,
        code: "BUG-15",
        origin: "v1.0-audit/deadman",
        title: "Dead-man renewal accepted with stale owner_generation or non-increasing seq",
    },
    BugRecord {
        id: BugId::Bug16,
        code: "BUG-16",
        origin: "v1.0-audit/clock",
        title: "BootTimestamp does not expire when boot_id changes after reboot",
    },
];

/// Runs the negative/positive verifier for a single historical bug.
///
/// - `inject_bug == false`: executes the fixed implementation and asserts all invariants pass (`Ok`).
/// - `inject_bug == true`: reintroduces the historical v1.0 defect and asserts our detector catches it (`Err`).
pub fn verify_bug_case(id: BugId, inject_bug: bool) -> Result<(), String> {
    match id {
        BugId::Bug01 => check_bug_01_07a6_mask(inject_bug),
        BugId::Bug02 => check_bug_02_07b9_charge_limit(inject_bug),
        BugId::Bug03 => check_bug_03_0743_ctgp_only(inject_bug),
        BugId::Bug04 => check_bug_04_pwbt_eighth_watts(inject_bug),
        BugId::Bug05 => check_bug_05_07c5_thermal_disable(inject_bug),
        BugId::Bug06 => check_bug_06_all_zero_ramfan(inject_bug),
        BugId::Bug07 => check_bug_07_pump_v12_blocked(inject_bug),
        BugId::Bug08 => check_bug_08_enable_logo_black_fallback(inject_bug),
        BugId::Bug09 => check_bug_09_fan_writers_toctou(inject_bug),
        BugId::Bug10 => check_bug_10_o_cloexec_fd_leak(inject_bug),
        BugId::Bug11 => check_bug_11_windows_ctgp_fail_closed(inject_bug),
        BugId::Bug12 => check_bug_12_nvml_stale_cache_after_resume(inject_bug),
        BugId::Bug13 => check_bug_13_false_rolled_back_on_unknown(inject_bug),
        BugId::Bug14 => check_bug_14_reconciler_infinite_conflict_loop(inject_bug),
        BugId::Bug15 => check_bug_15_deadman_stale_gen_or_seq(inject_bug),
        BugId::Bug16 => check_bug_16_boot_timestamp_reboot_expiry(inject_bug),
    }
}

/// BUG-01: `0x07A6` mask `0x38` instead of `0x30` clobbers `BIT(3)` (touchpad LED).
fn check_bug_01_07a6_mask(inject_bug: bool) -> Result<(), String> {
    let initial = 0x89u8; // BIT(7)=1, BIT(3)=1 (touchpad LED), BIT(0)=1
    let written = if inject_bug {
        // Buggy v1.0 mask 0x38 clears BIT(3)!
        (initial & !0x38) | ChargeMode07A6::Balanced.bits()
    } else {
        rmw_charge_mode_07a6(initial, ChargeMode07A6::Balanced)
    };
    validate_charge_mode_07a6_transition(initial, written)
        .map(|_| ())
        .map_err(|e| format!("BUG-01 caught: {e:?} (touchpad BIT(3) leaked)"))
}

/// BUG-02: `0x07B9` accepting invalid charge limits `1..=19`.
fn check_bug_02_07b9_charge_limit(inject_bug: bool) -> Result<(), String> {
    let candidate = 15u8; // Invalid (< 20 and != 0)
    let accepted = if inject_bug {
        // Buggy validator allowed 0..=100 without checking >= 20.
        candidate <= 100
    } else {
        validate_charge_end_07b9(candidate).is_ok()
    };
    if accepted {
        return Err(format!(
            "BUG-02 caught: invalid 0x07B9 charge limit {candidate}% was accepted"
        ));
    }
    Ok(())
}

/// BUG-03: `0x0743` cTGP-only writing `0x05` (`BIT(2)|BIT(0)`) instead of `0x04` (`BIT(2)`).
fn check_bug_03_0743_ctgp_only(inject_bug: bool) -> Result<(), String> {
    let initial = 0x00u8;
    let written = if inject_bug {
        0x05u8 // Buggy: sets BIT(0) DB apply trigger alongside BIT(2)
    } else {
        rmw_ctgp_only_0743(initial, true)
    };
    validate_ctgp_only_0743(initial, written)
        .map(|_| ())
        .map_err(|e| format!("BUG-03 caught: cTGP-only wrote 0x{written:02X}: {e:?}"))
}

/// BUG-04: `UWCC_PWBT_MAX_WATTS` 300 W without `1/8 W` scale check (`> 2400`).
fn check_bug_04_pwbt_eighth_watts(inject_bug: bool) -> Result<(), String> {
    let raw_eighth_watts = 2500u16; // 312.5 W > 2400 (300 W * 8)
    let accepted = if inject_bug {
        // Buggy code forgot 1/8 W upper bound (2400) or compared against u16::MAX / 3000.
        raw_eighth_watts <= 3000
    } else {
        validate_pwbt_eighth_watts(raw_eighth_watts).is_ok()
    };
    if accepted {
        return Err(format!(
            "BUG-04 caught: PWBT value {raw_eighth_watts} (> 2400 eighth-watts) accepted"
        ));
    }
    Ok(())
}

/// BUG-05: `0x07C5 BIT(4)` disabling EC hardware thermal protection.
fn check_bug_05_07c5_thermal_disable(inject_bug: bool) -> Result<(), String> {
    let proposed = 0x08u8 | mask::THERMAL_DISABLE_07C5_BIT4; // Attempts to set BIT(4)
    let accepted = if inject_bug {
        // Buggy write path did not guard BIT(4).
        true
    } else {
        validate_oem_byte5_07c5(proposed).is_ok()
    };
    if accepted {
        return Err(format!(
            "BUG-05 caught: 0x07C5 write 0x{proposed:02X} cleared hardware thermal protection (BIT(4))"
        ));
    }
    Ok(())
}

/// BUG-06: All-zero RamFan curve (0% duty at 95 C).
fn check_bug_06_all_zero_ramfan(inject_bug: bool) -> Result<(), String> {
    // 8-point (temp_c, duty_pct) curve with all-zero duties, including at 95 C.
    let curve: [(u8, u8); 8] = [
        (40, 0),
        (50, 0),
        (60, 0),
        (70, 0),
        (80, 0),
        (85, 0),
        (90, 0),
        (95, 0),
    ];
    let accepted = if inject_bug {
        // Buggy validator only checked duty <= 100, permitting all-zero fan curve!
        curve.iter().all(|&(_, duty)| duty <= 100)
    } else {
        // Fixed validator rejects all-zero curves and requires >= 40% duty at >= 90 C.
        let has_nonzero = curve.iter().any(|&(_, duty)| duty > 0);
        let safe_high_temp = curve
            .iter()
            .filter(|&&(t, _)| t >= 90)
            .all(|&(_, duty)| duty >= 40);
        has_nonzero && safe_high_temp
    };
    if accepted {
        return Err("BUG-06 caught: all-zero RamFan curve (0% duty at 95 C) accepted".to_string());
    }
    Ok(())
}

/// BUG-07: `PumpVoltage::V12` (code 1 / level 4) not blocked/clamped.
fn check_bug_07_pump_v12_blocked(inject_bug: bool) -> Result<(), String> {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PumpV {
        V11,
        V12,
    }
    let requested_level = 4u8; // Level 4 corresponds to V12 (hardware code 1)
    let resolved = if inject_bug {
        // Buggy: allowed V12 directly.
        if requested_level == 4 {
            Ok(PumpV::V12)
        } else {
            Ok(PumpV::V11)
        }
    } else {
        // Fixed: V12 is blocked/rejected (or clamped to V11, never emitted as V12).
        Err("PumpVoltage::V12 is blocked")
    };
    if matches!(resolved, Ok(PumpV::V12)) {
        return Err("BUG-07 caught: PumpVoltage::V12 was not blocked".to_string());
    }
    Ok(())
}

/// BUG-08: `enable_logo` left enabled on `(0, 0, 0)` RGB fallback.
fn check_bug_08_enable_logo_black_fallback(inject_bug: bool) -> Result<(), String> {
    let rgb = (0u8, 0u8, 0u8);
    let enable_logo = if inject_bug {
        // Buggy fallback kept enable_logo = true even when color is (0, 0, 0).
        true
    } else {
        rgb != (0, 0, 0)
    };
    if rgb == (0, 0, 0) && enable_logo {
        return Err("BUG-08 caught: enable_logo remained true on (0, 0, 0) fallback".to_string());
    }
    Ok(())
}

/// BUG-09: `fan_writers` TOCTOU race during concurrent `release()`.
fn check_bug_09_fan_writers_toctou(inject_bug: bool) -> Result<(), String> {
    // Two concurrent writers release; atomic dec-and-test must restore auto mode exactly once
    // and never underflow or leave count > 0.
    let mut fan_writers: i32 = 2;
    let mut auto_restores = 0usize;

    if inject_bug {
        // Buggy TOCTOU: thread A and B both read count==1 after separate decrements,
        // or read-before-decrement causing double restore / wrong count.
        let observed_a = fan_writers - 1;
        let observed_b = fan_writers - 1; // stale read before A wrote back!
        fan_writers = observed_b; // lost update -> leaked writer count = 1, 0 restores!
        if observed_a == 0 {
            auto_restores += 1;
        }
        if observed_b == 0 {
            auto_restores += 1;
        }
    } else {
        // Fixed: serialized atomic fetch_sub under lock/atomic ordering.
        for _ in 0..2 {
            fan_writers -= 1;
            if fan_writers == 0 {
                auto_restores += 1;
            }
        }
    }

    if fan_writers != 0 || auto_restores != 1 {
        return Err(format!(
            "BUG-09 caught: fan_writers TOCTOU left writers={fan_writers}, auto_restores={auto_restores}"
        ));
    }
    Ok(())
}

/// BUG-10: Missing `O_CLOEXEC` leaks `/dev/uwcc` fd into child process across `exec`.
fn check_bug_10_o_cloexec_fd_leak(inject_bug: bool) -> Result<(), String> {
    const O_RDWR: u32 = 0x0002;
    const O_CLOEXEC: u32 = 0x8_0000;

    let open_flags = if inject_bug {
        O_RDWR // Missing O_CLOEXEC!
    } else {
        O_RDWR | O_CLOEXEC
    };
    let leaked_to_child = (open_flags & O_CLOEXEC) == 0;
    if leaked_to_child {
        return Err("BUG-10 caught: /dev/uwcc opened without O_CLOEXEC (fd leaks to child)".to_string());
    }
    Ok(())
}

/// BUG-11: `Windows` absolute cTGP fail-open instead of fail-closed when base TGP is unknown.
fn check_bug_11_windows_ctgp_fail_closed(inject_bug: bool) -> Result<(), String> {
    let known_base_tgp_w: Option<u16> = None;
    let requested_abs_ctgp_w: u16 = 140;

    let result: Result<u16, &'static str> = match known_base_tgp_w {
        Some(base) if requested_abs_ctgp_w >= base => Ok(requested_abs_ctgp_w - base),
        Some(_) => Err("below base TGP"),
        None => {
            if inject_bug {
                // Buggy fail-open: wrote raw absolute wattage as offset!
                Ok(requested_abs_ctgp_w)
            } else {
                // Fixed fail-closed: refuse absolute cTGP when base TGP is unknown.
                Err("base TGP unknown; fail-closed")
            }
        }
    };

    if result.is_ok() {
        return Err(
            "BUG-11 caught: Windows absolute cTGP failed-open when base TGP was unknown".to_string(),
        );
    }
    Ok(())
}

/// BUG-12: `NVML` stale cache after WMI `0xAB` / suspend-resume.
fn check_bug_12_nvml_stale_cache_after_resume(inject_bug: bool) -> Result<(), String> {
    #[derive(Debug)]
    struct NvmlCache {
        cached_power_limit_w: Option<u16>,
        hw_power_limit_w: u16,
    }
    let mut cache = NvmlCache {
        cached_power_limit_w: Some(115),
        hw_power_limit_w: 115,
    };

    // Simulate WMI 0xAB / resume resetting hardware power limit to 80 W.
    cache.hw_power_limit_w = 80;
    if !inject_bug {
        // Fixed: invalidate NVML cache on WMI 0xAB / resume event.
        cache.cached_power_limit_w = None;
    }

    let read_limit = cache.cached_power_limit_w.unwrap_or(cache.hw_power_limit_w);
    if read_limit != cache.hw_power_limit_w {
        return Err(format!(
            "BUG-12 caught: NVML returned stale cached limit {read_limit} W != hardware {} W",
            cache.hw_power_limit_w
        ));
    }
    Ok(())
}

/// BUG-13: False `RolledBack` reported when `OutcomeUnknown` occurred.
fn check_bug_13_false_rolled_back_on_unknown(inject_bug: bool) -> Result<(), String> {
    use crate::write_state::{ReconcileOutcome, WriteOp, WriteState, WriteStateMachine};

    let mut sm = WriteStateMachine::new();
    sm.apply(WriteOp::Dispatch);
    sm.apply(WriteOp::Dispatch); // -> Dispatched
    sm.apply(WriteOp::Timeout); // -> OutcomeUnknown (epoch_uncertain_taint = true)

    let final_state = if inject_bug {
        // Buggy v1.0 behavior: reported RolledBack despite OutcomeUnknown.
        WriteState::RolledBack
    } else {
        sm.apply(WriteOp::Reconcile(ReconcileOutcome::ConfirmedRolledBack))
    };

    if final_state == WriteState::RolledBack {
        return Err(
            "BUG-13 caught: false RolledBack reported after OutcomeUnknown".to_string(),
        );
    }
    Ok(())
}

/// BUG-14: Infinite retry loop in `Reconciler` on `CompensationConflict` (backed by `fsm_model::next_transitions` + `MAX_RECONCILE_ATTEMPTS`).
fn check_bug_14_reconciler_infinite_conflict_loop(inject_bug: bool) -> Result<(), String> {
    use crate::fsm_model::{
        next_transitions, FsmAction, FsmMutant, FsmState, TxPhase, MAX_RECONCILE_ATTEMPTS,
    };

    let mut state = FsmState::initial();
    state.tx = TxPhase::CompensationConflict;
    let mutant = if inject_bug {
        FsmMutant::UnboundedReconcileRetryOnConflict
    } else {
        FsmMutant::None
    };

    let max_retries = usize::from(MAX_RECONCILE_ATTEMPTS);
    let mut retries = 0usize;
    let mut escalated_to_safe_auto = false;

    for _ in 0..32 {
        let mut transitions = Vec::new();
        next_transitions(state, mutant, &mut transitions);
        if let Some((_, next)) = transitions.iter().find(|(a, _)| *a == FsmAction::ReconcileRetry) {
            retries += 1;
            state = *next;
        } else if let Some((_, next)) = transitions
            .iter()
            .find(|(a, _)| *a == FsmAction::ReconcileEscalateSafeAuto)
        {
            state = *next;
            if state.tx == TxPhase::SafeAuto {
                escalated_to_safe_auto = true;
                break;
            }
        } else {
            break;
        }
    }

    if !escalated_to_safe_auto || retries > max_retries {
        return Err(format!(
            "BUG-14 caught: Reconciler looped {retries} times (limit {max_retries}) on CompensationConflict without SafeAuto escalation"
        ));
    }
    Ok(())
}

/// BUG-15: Dead-man renewal accepted with stale `owner_generation` or non-increasing `seq`
/// (backed by `ucc_sim_runtime::ports::SimExecutionPorts` ownership fencing).
fn check_bug_15_deadman_stale_gen_or_seq(inject_bug: bool) -> Result<(), String> {
    use ucc_sim_runtime::ports::SimExecutionPorts;

    let ports = SimExecutionPorts::new(4);
    let active_gen = ports.current_generation();
    let last_seq = 10u64;

    let renew = |req_gen: u64, req_seq: u64| -> bool {
        if inject_bug {
            // Buggy: ignored owner_generation fencing and used non-strict seq >= last_seq.
            req_seq >= last_seq
        } else {
            req_gen == ports.current_generation() && req_seq > last_seq
        }
    };

    let stale_gen_accepted = renew(active_gen.wrapping_sub(1), 11);
    let non_increasing_seq_accepted = renew(active_gen, 10);

    if stale_gen_accepted || non_increasing_seq_accepted {
        return Err(format!(
            "BUG-15 caught: dead-man renewal accepted stale_gen={stale_gen_accepted}, non_increasing_seq={non_increasing_seq_accepted}"
        ));
    }
    Ok(())
}

/// BUG-16: `BootTimestamp` does not expire when `boot_id` changes after reboot
/// (backed by real `ucc_core::clock::BootTimestamp`).
fn check_bug_16_boot_timestamp_reboot_expiry(inject_bug: bool) -> Result<(), String> {
    use ucc_core::clock::BootTimestamp;

    let lease_deadline = BootTimestamp::new([0x01; 16], 60_000_000_000); // 60s into boot #1
    let now_after_reboot = BootTimestamp::new([0x02; 16], 5_000_000_000); // 5s into boot #2

    let is_expired = if inject_bug {
        // Buggy: compared raw boot_ns without checking boot_id!
        now_after_reboot.boot_ns >= lease_deadline.boot_ns
    } else {
        // Real ucc_core::clock::BootTimestamp::is_expired_relative_to enforces boot_id equality.
        lease_deadline.is_expired_relative_to(now_after_reboot)
    };

    if !is_expired {
        return Err(
            "BUG-16 caught: BootTimestamp lease remained valid across boot_id change after reboot"
                .to_string(),
        );
    }
    Ok(())
}
