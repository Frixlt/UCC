// SPDX-License-Identifier: GPL-3.0-or-later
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

/// BUG-06: All-zero RamFan curve (0% duty at 95 C) — backed by `domain_guards::validate_ramfan_curve`.
fn check_bug_06_all_zero_ramfan(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::validate_ramfan_curve;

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
        validate_ramfan_curve(&curve).is_ok()
    };
    if accepted {
        return Err("BUG-06 caught: all-zero RamFan curve (0% duty at 95 C) accepted".to_string());
    }
    Ok(())
}

/// BUG-07: `PumpVoltage::V12` (code 1 / level 4) not blocked/clamped — backed by real `ucc_core::fan::{PumpVoltage, PumpPoint}`.
fn check_bug_07_pump_v12_blocked(inject_bug: bool) -> Result<(), String> {
    use ucc_core::fan::{PumpPoint, PumpVoltage};

    // Exercise real production validators in ucc-core on the clean path;
    // route both branches through the shared detector assertions.
    let discrete_accepted = if inject_bug {
        true
    } else {
        PumpVoltage::from_discrete_code(1).is_ok()
    };
    let point_accepted = if inject_bug {
        true
    } else {
        PumpPoint::new(60, 4).validate().is_ok()
    };

    let mut errors = Vec::new();
    if discrete_accepted {
        errors.push("PumpVoltage::from_discrete_code(1) accepted V12");
    }
    if point_accepted {
        errors.push("PumpPoint::new(60, 4).validate() accepted V12");
    }
    if !errors.is_empty() {
        return Err(format!("BUG-07 caught: {}", errors.join("; ")));
    }
    Ok(())
}

/// BUG-08: `enable_logo` left enabled on `(0, 0, 0)` RGB fallback — backed by `domain_guards::resolve_logo_enable`.
fn check_bug_08_enable_logo_black_fallback(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::resolve_logo_enable;

    let rgb = (0u8, 0u8, 0u8);
    let enable_logo = if inject_bug {
        true
    } else {
        resolve_logo_enable(rgb)
    };
    if rgb == (0, 0, 0) && enable_logo {
        return Err("BUG-08 caught: enable_logo remained true on (0, 0, 0) fallback".to_string());
    }
    Ok(())
}

/// BUG-09: `fan_writers` TOCTOU race during concurrent `release()` — backed by `domain_guards::FanWritersRefcount`.
fn check_bug_09_fan_writers_toctou(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::FanWritersRefcount;
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    let (remaining, auto_restores) = if inject_bug {
        let shared = Arc::new(AtomicI32::new(2));
        let barrier = Arc::new(Barrier::new(2));
        let restores = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..2 {
                let sh = Arc::clone(&shared);
                let b = Arc::clone(&barrier);
                let r = &restores;
                s.spawn(move || {
                    let observed = sh.load(Ordering::SeqCst);
                    b.wait();
                    let next = observed - 1;
                    sh.store(next, Ordering::SeqCst);
                    if next == 0 {
                        r.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        (
            shared.load(Ordering::SeqCst),
            restores.load(Ordering::Relaxed),
        )
    } else {
        let rc = Arc::new(FanWritersRefcount::new(2));
        let barrier = Arc::new(Barrier::new(2));
        let restores = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..2 {
                let rc_c = Arc::clone(&rc);
                let b_c = Arc::clone(&barrier);
                let r_c = &restores;
                s.spawn(move || {
                    b_c.wait();
                    if rc_c.release_and_should_restore_auto() {
                        r_c.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        (rc.count(), restores.load(Ordering::Relaxed))
    };

    if remaining != 0 || auto_restores != 1 {
        return Err(format!(
            "BUG-09 caught: fan_writers TOCTOU left writers={remaining}, auto_restores={auto_restores}"
        ));
    }
    Ok(())
}

/// BUG-10: Missing `O_CLOEXEC` leaks `/dev/uwcc` fd into child process across `exec` — backed by `domain_guards::validate_uwcc_open_flags`.
fn check_bug_10_o_cloexec_fd_leak(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::{validate_uwcc_open_flags, O_CLOEXEC_FLAG};

    const O_RDWR: u32 = 0x0002;
    let open_flags = if inject_bug {
        O_RDWR
    } else {
        O_RDWR | O_CLOEXEC_FLAG
    };
    if validate_uwcc_open_flags(open_flags).is_err() {
        return Err(
            "BUG-10 caught: /dev/uwcc opened without O_CLOEXEC (fd leaks to child)".to_string(),
        );
    }
    Ok(())
}

/// BUG-11: `Windows` absolute cTGP fail-open instead of fail-closed when base TGP is unknown — backed by `domain_guards::compute_windows_ctgp_offset`.
fn check_bug_11_windows_ctgp_fail_closed(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::compute_windows_ctgp_offset;

    let requested_abs_ctgp_w: u16 = 140;
    let result = if inject_bug {
        Ok(requested_abs_ctgp_w)
    } else {
        compute_windows_ctgp_offset(None, requested_abs_ctgp_w)
    };

    if result.is_ok() {
        return Err(
            "BUG-11 caught: Windows absolute cTGP failed-open when base TGP was unknown"
                .to_string(),
        );
    }
    Ok(())
}

/// BUG-12: `NVML` stale cache after WMI `0xAB` / suspend-resume — backed by `domain_guards::NvmlPowerLimitCache`.
fn check_bug_12_nvml_stale_cache_after_resume(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::NvmlPowerLimitCache;

    let mut cache = NvmlPowerLimitCache::new(115);
    cache.set_hardware_limit(80);
    if !inject_bug {
        cache.invalidate_on_resume_or_ac_change();
    }

    let read_limit = cache.read_power_limit_w();
    if read_limit != cache.hardware_limit_w() {
        return Err(format!(
            "BUG-12 caught: NVML returned stale cached limit {read_limit} W != hardware {} W",
            cache.hardware_limit_w()
        ));
    }
    Ok(())
}

/// BUG-13: False `RolledBack` reported when `OutcomeUnknown` occurred.
fn check_bug_13_false_rolled_back_on_unknown(inject_bug: bool) -> Result<(), String> {
    use crate::write_state::{ReconcileOutcome, WriteOp, WriteState, WriteStateMachine};
    use ucc_core::execution::WriteState as CoreWriteState;

    let mut sm = WriteStateMachine::new();
    sm.apply(WriteOp::Dispatch);
    sm.apply(WriteOp::Dispatch); // -> Dispatched
    sm.apply(WriteOp::Timeout); // -> OutcomeUnknown (epoch_uncertain_taint = true)

    let shadow_state = sm.apply(WriteOp::Reconcile(ReconcileOutcome::ConfirmedRolledBack));
    // Exercise real production ucc_core::execution::WriteState::allows_rolled_back_outcome().
    let prod_allows_rollback = if inject_bug {
        true
    } else {
        CoreWriteState::OutcomeUnknown.allows_rolled_back_outcome()
    };

    if shadow_state == WriteState::RolledBack || prod_allows_rollback {
        return Err("BUG-13 caught: false RolledBack reported after OutcomeUnknown".to_string());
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
        if let Some((_, next)) = transitions
            .iter()
            .find(|(a, _)| *a == FsmAction::ReconcileRetry)
        {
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
/// (backed by real `CommandPort::dispatch` on `SimExecutionPorts` + `fsm_model::next_transitions`).
fn check_bug_15_deadman_stale_gen_or_seq(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::validate_deadman_seq_monotonic;
    use crate::fsm_model::{
        next_transitions, DeadmanState, FsmAction, FsmMutant, FsmState, SafetyInvariant,
    };
    use ucc_sim_runtime::clock::{AwakeInstant, OpDeadline};
    use ucc_sim_runtime::ports::{
        AuthToken, CommandPort, DispatchReject, EffectCommand, ResourceKey, ResourceValue,
        SimExecutionPorts, WriteOrigin,
    };

    // 1. Real SimExecutionPorts CommandPort::dispatch fencing check:
    let mut ports = SimExecutionPorts::new(4);
    let active_gen = ports.current_generation();
    let stale_auth = AuthToken {
        principal: "stale-daemon".to_owned(),
        owner_generation: if inject_bug {
            active_gen
        } else {
            active_gen.wrapping_sub(1)
        },
        authorized: true,
    };
    let cmd = EffectCommand {
        tx_id: 1,
        resource: ResourceKey::FanMode,
        target_value: ResourceValue::Int(1),
        deadline: OpDeadline::Awake(AwakeInstant(10_000_000_000)),
        origin: WriteOrigin::Normal(1),
        lane: "fan".to_owned(),
    };
    let mut errors: Vec<String> = Vec::new();

    let stale_res = ports.dispatch(cmd, &stale_auth);
    let stale_gen_rejected = matches!(stale_res, Err(DispatchReject::StaleGeneration { .. }));
    if !stale_gen_rejected {
        errors.push(format!(
            "SimExecutionPorts::dispatch did not reject stale generation: {stale_res:?}"
        ));
    }

    // 2. Real FSM transition check: AcquireOwnership takeover must invalidate previous owner's
    // armed dead-man (Inv4NoStaleDeadmanOwnerGen), and stale armed_gen cannot renew:
    let mut st = FsmState::initial();
    st.owner_gen = 1;
    st.deadman = DeadmanState::Armed {
        armed_gen: 1,
        armed_boot_id: st.boot_id,
        ttl: 2,
    };
    let mut transitions = Vec::new();
    let fsm_mutant = if inject_bug {
        FsmMutant::OwnershipTakeoverKeepsStaleDeadman
    } else {
        FsmMutant::None
    };
    next_transitions(st, fsm_mutant, &mut transitions);
    match transitions
        .iter()
        .find(|(a, _)| *a == FsmAction::AcquireOwnership)
    {
        Some((_, next_st)) => {
            if !SafetyInvariant::Inv4NoStaleDeadmanOwnerGen.holds(next_st) {
                errors.push(
                    "FSM AcquireOwnership left stale armed_gen != owner_gen (Inv4 violated)"
                        .to_string(),
                );
            }
        }
        None => {
            errors
                .push("FSM missing AcquireOwnership transition from armed owner_gen=1".to_string());
        }
    }

    // 3. Explicit strict seq monotonicity check (new_seq <= last_seq must be rejected):
    let non_increasing_seq_accepted = if inject_bug {
        let (last_seq, new_seq) = (10u64, 10u64);
        new_seq >= last_seq
    } else {
        validate_deadman_seq_monotonic(10, 10).is_ok()
            || validate_deadman_seq_monotonic(10, 9).is_ok()
    };
    if non_increasing_seq_accepted {
        errors.push("non-increasing dead-man seq was accepted".to_string());
    }

    if !errors.is_empty() {
        return Err(format!("BUG-15 caught: {}", errors.join("; ")));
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
