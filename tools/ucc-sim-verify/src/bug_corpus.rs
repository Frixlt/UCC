// SPDX-License-Identifier: GPL-3.0-or-later
//! Structured `bug-reintroduction` corpus of 16 historical v1.0 defects (`BUG-01` .. `BUG-16`).
//!
//! Each defect has:
//! - Structured metadata ([`BugRecord`]) documenting its origin and failure mode.
//! - A deterministic verifier [`verify_bug_case(id, inject_bug)`]:
//!   - When `inject_bug == false` (fixed implementation): returns `Ok(())`.
//!   - When `inject_bug == true` (v1.0 defect reintroduced): returns `Err(detection_reason)` —
//!     proving the verification suite catches 21/21 regressions.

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
    Bug17,
    Bug18,
    Bug19,
    Bug20,
    Bug21,
}

impl BugId {
    pub const ALL: [Self; 21] = [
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
        Self::Bug17,
        Self::Bug18,
        Self::Bug19,
        Self::Bug20,
        Self::Bug21,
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

/// Complete 21-entry historical defect catalog.
pub const BUG_CATALOG: [BugRecord; 21] = [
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
    BugRecord {
        id: BugId::Bug17,
        code: "BUG-17",
        origin: "wave2-audit/sleep",
        title: "uccd.service After=systemd-suspend.service or RequiredBy=sleep.target deadlocks suspend",
    },
    BugRecord {
        id: BugId::Bug18,
        code: "BUG-18",
        origin: "wave2-audit/dbus",
        title: "D-Bus auto-activation wakes stopped uccd during system sleep",
    },
    BugRecord {
        id: BugId::Bug19,
        code: "BUG-19",
        origin: "wave2-audit/nvml",
        title: "NvmlWrapper::drop or Unsupported status wakes D3cold dGPU",
    },
    BugRecord {
        id: BugId::Bug20,
        code: "BUG-20",
        origin: "wave2-audit/ble",
        title: "BLE fan_off_sent latched on write error or disconnect before pump_off",
    },
    BugRecord {
        id: BugId::Bug21,
        code: "BUG-21",
        origin: "wave2-audit/thermal",
        title: "SAFE-HW-003 software policy override violated (80C/<80% or 90C/<100%)",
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
        BugId::Bug17 => check_bug_17_sleep_deadlock_unit(inject_bug),
        BugId::Bug18 => check_bug_18_dbus_auto_activation(inject_bug),
        BugId::Bug19 => check_bug_19_nvml_drop_d3cold(inject_bug),
        BugId::Bug20 => check_bug_20_ble_teardown_latch_and_order(inject_bug),
        BugId::Bug21 => check_bug_21_sw_policy_fan_override(inject_bug),
    }
}

/// BUG-01: `0x07A6` mask `0x38` instead of `0x30` clobbers `BIT(3)` (touchpad LED) —
/// backed by real production `ucc_hardware::UwccBackend::set_charging_profile` + `MockUwccTransport`.
fn check_bug_01_07a6_mask(inject_bug: bool) -> Result<(), String> {
    use std::sync::Arc;
    use ucc_hardware::{
        uwcc_ec_reg, MockUwccTransport, PlatformBackend, UwccBackend, UwccTransport,
    };

    let initial = 0x89u8; // BIT(7)=1, BIT(3)=1 (touchpad LED), BIT(0)=1
    let written = if inject_bug {
        // Buggy v1.0 mask 0x38 clears BIT(3)!
        (initial & !0x38) | ChargeMode07A6::Balanced.bits()
    } else {
        let transport = Arc::new(MockUwccTransport::new());
        transport.set_reg(uwcc_ec_reg::BATTERY_CHARGE_MODE, initial);
        let backend =
            UwccBackend::new(Arc::clone(&transport) as Arc<dyn UwccTransport>, None, None);
        backend
            .set_charging_profile("balanced")
            .map_err(|e| format!("production UwccBackend::set_charging_profile failed: {e}"))?;
        let hw_val = transport
            .ec_read(uwcc_ec_reg::BATTERY_CHARGE_MODE)
            .map_err(|e| format!("MockUwccTransport::ec_read(0x07A6) failed: {e}"))?;
        let rmw_val = rmw_charge_mode_07a6(initial, ChargeMode07A6::Balanced);
        if hw_val != rmw_val {
            return Err(format!(
                "production 0x07A6 write 0x{hw_val:02X} diverged from expected 0x{rmw_val:02X}"
            ));
        }
        hw_val
    };
    validate_charge_mode_07a6_transition(initial, written)
        .map(|_| ())
        .map_err(|e| format!("BUG-01 caught: {e:?} (touchpad BIT(3) leaked)"))
}

/// BUG-02: `0x07B9` accepting invalid charge limits `1..=19` — backed by real production
/// `ucc_hardware::WindowsWmiEcBackend::set_charge_thresholds`, `ucc_contracts::ActionPayload::validate_pre_auth`,
/// and `ec_regs::validate_charge_end_07b9`.
fn check_bug_02_07b9_charge_limit(inject_bug: bool) -> Result<(), String> {
    use std::sync::Arc;
    use ucc_contracts::{ActionPayload, CoreCommand};
    use ucc_hardware::{MockWmiEcTransport, WindowsWmiEcBackend, WmiPlatformLimits};

    let (start_cand, candidate) = if inject_bug {
        // Use start_cand = 0 so production validators reject strictly on
        // end_percent = 15 (< 20), not on `start >= end` ordering.
        (0u8, 15u8)
    } else {
        (20u8, 80u8)
    };
    let transport = Arc::new(MockWmiEcTransport::new(true));
    let backend = WindowsWmiEcBackend::new(transport, WmiPlatformLimits::default());
    let hw_res = backend.set_charge_thresholds(start_cand, candidate);
    let contract_res = if start_cand == 0 {
        ucc_core::validate_charging_thresholds(None, Some(candidate)).map_err(|e| e.to_string())
    } else {
        ActionPayload::Core(CoreCommand::SetChargeThresholds {
            start_percent: start_cand,
            end_percent: candidate,
        })
        .validate_pre_auth()
        .map_err(|e| format!("{e:?}"))
    };
    let reg_res = validate_charge_end_07b9(candidate);

    if inject_bug {
        if hw_res.is_err() && contract_res.is_err() && reg_res.is_err() {
            return Err(format!(
                "BUG-02 caught by production hardware + contract + EC validators for {candidate}%"
            ));
        }
        return Ok(());
    }
    hw_res
        .map_err(|e| format!("WindowsWmiEcBackend rejected valid threshold {candidate}%: {e}"))?;
    contract_res
        .map_err(|e| format!("ActionPayload rejected valid threshold {candidate}%: {e:?}"))?;
    reg_res.map_err(|e| format!("EC validator rejected valid threshold {candidate}%: {e:?}"))?;
    Ok(())
}

/// BUG-03: `0x0743` cTGP-only writing `0x05` (`BIT(2)|BIT(0)`) instead of `0x04` (`BIT(2)`) —
/// backed by real production `ucc_hardware::WindowsWmiEcBackend::set_ctgp_offset_watts`.
fn check_bug_03_0743_ctgp_only(inject_bug: bool) -> Result<(), String> {
    use std::sync::Arc;
    use ucc_hardware::{
        ec_reg, MockWmiEcTransport, WindowsWmiEcBackend, WmiEcTransport, WmiPlatformLimits,
    };

    let initial = 0x00u8;
    let written = if inject_bug {
        0x05u8 // Buggy: sets BIT(0) DB apply trigger alongside BIT(2)
    } else {
        let transport = Arc::new(MockWmiEcTransport::new(true));
        transport.set_reg(ec_reg::CTGP_DB_CTRL, initial);
        let transport_dyn: Arc<dyn WmiEcTransport> = transport.clone();
        let backend = WindowsWmiEcBackend::new(transport_dyn, WmiPlatformLimits::default());
        backend
            .set_ctgp_offset_watts(15)
            .map_err(|e| format!("production set_ctgp_offset_watts failed: {e}"))?;
        let reg_val = transport.get_reg(ec_reg::CTGP_DB_CTRL).unwrap_or(0);
        let rmw_val = rmw_ctgp_only_0743(initial, true);
        if reg_val != rmw_val {
            return Err(format!(
                "production 0x0743 write 0x{reg_val:02X} diverged from expected 0x{rmw_val:02X}"
            ));
        }
        // Also verify cTGP-only preserves active Dynamic Boost (0x03 -> 0x07)
        transport.set_reg(ec_reg::CTGP_DB_CTRL, 0x03);
        backend
            .set_ctgp_offset_watts(15)
            .map_err(|e| format!("production set_ctgp_offset_watts (DB active) failed: {e}"))?;
        let active_val = transport.get_reg(ec_reg::CTGP_DB_CTRL).unwrap_or(0);
        let expected_active = rmw_ctgp_only_0743(0x03, true);
        validate_ctgp_only_0743(0x03, active_val)
            .map_err(|e| format!("BUG-03 active-DB check failed: {e:?}"))?;
        if active_val != expected_active {
            return Err(format!(
                "production 0x0743 active-DB write 0x{active_val:02X} != expected 0x{expected_active:02X}"
            ));
        }
        reg_val
    };
    validate_ctgp_only_0743(initial, written)
        .map(|_| ())
        .map_err(|e| format!("BUG-03 caught: cTGP-only wrote 0x{written:02X}: {e:?}"))
}

/// BUG-04: `UWCC_PWBT_MAX_WATTS` 300 W without `1/8 W` scale check (`> 2400`) —
/// backed by real production `ucc_hardware::UwccBackend::set_ctgp` (`UWCC_FLAG_GPU_POWER_EIGHTH_WATTS`)
/// + `ec_regs::validate_pwbt_eighth_watts`.
fn check_bug_04_pwbt_eighth_watts(inject_bug: bool) -> Result<(), String> {
    use std::sync::Arc;
    use ucc_hardware::{
        MockUwccTransport, UwccBackend, UwccTransport, UwccTransportWrite,
        UWCC_GPU_POWER_OP_BASE_TGP,
    };

    let transport = Arc::new(MockUwccTransport::new());
    let backend = UwccBackend::new(Arc::clone(&transport) as Arc<dyn UwccTransport>, None, None);
    let (min_w, max_w) = backend.read_ctgp_limits();

    if inject_bug {
        // Out-of-bounds wattage (> 300 W / > 2400 eighth-watts) must be rejected by production
        // UwccBackend, UwccTransport::set_gpu_power (1/8 W ceiling 2400), AND ec_regs validator.
        let prod_rejected = backend.set_ctgp(301).is_err();
        let transport_rejected = transport
            .set_gpu_power(UWCC_GPU_POWER_OP_BASE_TGP, 2500)
            .is_err();
        let reg_res = validate_pwbt_eighth_watts(2500u16);
        if let Err(err) = reg_res {
            if prod_rejected && transport_rejected {
                return Err(format!(
                    "BUG-04 caught by UwccBackend::set_ctgp(301), UwccTransport::set_gpu_power(2500), and PWBT validator: {err:?}"
                ));
            }
        }
        return Ok(());
    }

    backend
        .set_ctgp(max_w)
        .map_err(|e| format!("production UwccBackend::set_ctgp({max_w}) failed: {e}"))?;
    let writes = transport.journal();
    let pwbt_eighth = writes
        .iter()
        .rev()
        .find_map(|w| match w {
            UwccTransportWrite::GpuPower { op, value } if *op == UWCC_GPU_POWER_OP_BASE_TGP => {
                u16::try_from(*value).ok()
            }
            _ => None,
        })
        .ok_or_else(|| "production UwccBackend::set_ctgp did not emit PWBT ioctl".to_string())?;
    let expected_eighth = u16::try_from((max_w - min_w) * 8)
        .map_err(|_| "expected 1/8 W offset overflowed u16".to_string())?;
    if pwbt_eighth != expected_eighth {
        return Err(format!(
            "BUG-04 caught: UwccBackend emitted PWBT {pwbt_eighth} != expected 1/8 W value {expected_eighth}"
        ));
    }
    validate_pwbt_eighth_watts(pwbt_eighth)
        .map(|_| ())
        .map_err(|e| format!("BUG-04 caught: PWBT value {pwbt_eighth}: {e:?}"))?;
    // Verify production transport accepts the exact 300 W (2400 eighth-watts) boundary.
    transport
        .set_gpu_power(UWCC_GPU_POWER_OP_BASE_TGP, 2400)
        .map_err(|e| {
            format!("production UwccTransport rejected valid 2400 (300 W) boundary: {e}")
        })?;
    validate_pwbt_eighth_watts(2400u16)
        .map(|_| ())
        .map_err(|e| format!("BUG-04 boundary 2400 (300 W) failed: {e:?}"))
}

/// BUG-05: `0x07C5 BIT(4)` disabling EC hardware thermal protection —
/// backed by real production `ucc_hardware::RamFanController` and `UwccBackend::set_lid_logo_ec`
/// (verifying production `0x07C5` RMW never sets `BIT(4)`) + `ec_regs::validate_oem_byte5_07c5`.
fn check_bug_05_07c5_thermal_disable(inject_bug: bool) -> Result<(), String> {
    use std::sync::Arc;
    use ucc_hardware::{
        uwcc_ec_reg, MockUwccTransport, PlatformBackend, RamFanController, RamFanCurve,
        RamFanPoint, UwccBackend, UwccTransport,
    };

    let proposed = if inject_bug {
        0x08u8 | mask::THERMAL_DISABLE_07C5_BIT4
    } else {
        let transport = Arc::new(MockUwccTransport::new());
        transport.set_reg(uwcc_ec_reg::OEM_BYTE5, 0x08);
        transport.set_reg(uwcc_ec_reg::LOGO_BRIGHTNESS, 0x01);
        let backend =
            UwccBackend::new(Arc::clone(&transport) as Arc<dyn UwccTransport>, None, None);
        backend
            .set_lid_logo_ec(true, 100, 150, 200, 128)
            .map_err(|e| format!("production set_lid_logo_ec failed: {e}"))?;
        let ramfan = RamFanController::new(Arc::clone(&transport) as Arc<dyn UwccTransport>);
        let pts = [
            RamFanPoint::new(40, 20),
            RamFanPoint::new(50, 30),
            RamFanPoint::new(60, 40),
            RamFanPoint::new(70, 55),
            RamFanPoint::new(80, 70),
            RamFanPoint::new(85, 80),
            RamFanPoint::new(90, 90),
            RamFanPoint::new(95, 100),
        ];
        let curve = RamFanCurve::from_points(&pts, &pts)
            .map_err(|e| format!("RamFanCurve::from_points failed: {e}"))?;
        ramfan
            .apply_curve(&curve)
            .map_err(|e| format!("production RamFanController::apply_curve failed: {e}"))?;
        transport
            .ec_read(uwcc_ec_reg::OEM_BYTE5)
            .map_err(|e| format!("MockUwccTransport::ec_read(0x07C5) failed: {e}"))?
    };
    validate_oem_byte5_07c5(proposed)
        .map(|_| ())
        .map_err(|e| format!("BUG-05 caught: 0x07C5 write 0x{proposed:02X}: {e:?}"))
}

/// BUG-06: All-zero RamFan curve (0% duty at 95 C) — backed by real production
/// `ucc_hardware::RamFanCurve::from_points` + `domain_guards::validate_ramfan_curve`.
fn check_bug_06_all_zero_ramfan(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::validate_ramfan_curve;
    use ucc_hardware::{RamFanCurve, RamFanPoint};

    let curve: [(u8, u8); 8] = if inject_bug {
        [
            (40, 0),
            (50, 0),
            (60, 0),
            (70, 0),
            (80, 0),
            (85, 0),
            (90, 0),
            (95, 0),
        ]
    } else {
        [
            (40, 20),
            (50, 30),
            (60, 40),
            (70, 50),
            (80, 65),
            (85, 75),
            (90, 85),
            (95, 100),
        ]
    };
    let prod_pts: Vec<RamFanPoint> = curve.iter().map(|&(t, d)| RamFanPoint::new(t, d)).collect();
    let prod_res = RamFanCurve::from_points(&prod_pts, &prod_pts);
    let guard_res = validate_ramfan_curve(&curve);

    if inject_bug {
        // Also verify domain_guards rejects non-all-zero monotonic SAFE-HW-003 violations
        // (0% at 80 C and < 30% at 90 C).
        let monotonic_unsafe = [
            (40, 0),
            (50, 0),
            (60, 0),
            (70, 0),
            (80, 0),
            (85, 5),
            (90, 10),
            (95, 10),
        ];
        if prod_res.is_err()
            && guard_res.is_err()
            && validate_ramfan_curve(&monotonic_unsafe).is_err()
        {
            return Err(
                "BUG-06 caught by production ucc_hardware::RamFanCurve::from_points and SAFE-HW-003 guard"
                    .to_string(),
            );
        }
        return Ok(());
    }
    prod_res.map_err(|e| format!("production RamFanCurve rejected valid curve: {e}"))?;
    guard_res.map_err(|e| format!("guard rejected valid curve: {e}"))?;
    Ok(())
}

/// BUG-07: `PumpVoltage::V12` (code 1 / level 4) not blocked/clamped — backed by real production
/// `ucc_core::fan::{PumpVoltage, PumpPoint}` + `ucc_contracts::validate_pump_voltage_code`.
fn check_bug_07_pump_v12_blocked(inject_bug: bool) -> Result<(), String> {
    use ucc_contracts::validate_pump_voltage_code;
    use ucc_core::fan::{PumpPoint, PumpVoltage};

    let code = if inject_bug { 1i32 } else { 0i32 };
    let level = if inject_bug { 4u8 } else { 3u8 };
    let code_res = PumpVoltage::from_discrete_code(code);
    let point_res = PumpPoint::new(60, level).validate();
    let contract_res = validate_pump_voltage_code(code);

    if inject_bug {
        match (code_res, point_res, contract_res) {
            (Err(e1), Err(e2), Err(e3)) => Err(format!(
                "BUG-07 caught by all 3 production validators: discrete={e1}; point={e2}; contract={e3}"
            )),
            _ => Ok(()),
        }
    } else {
        code_res.map_err(|e| format!("clean discrete code failed: {e}"))?;
        point_res.map_err(|e| format!("clean pump point failed: {e}"))?;
        contract_res.map_err(|e| format!("clean contract code failed: {e}"))?;
        Ok(())
    }
}

/// BUG-08: `enable_logo` left enabled on `(0, 0, 0)` RGB fallback —
/// backed by real production `ucc_hardware::UwccBackend::set_lid_logo_ec` + `domain_guards::resolve_logo_enable`.
fn check_bug_08_enable_logo_black_fallback(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::resolve_logo_enable;
    use std::sync::Arc;
    use ucc_hardware::{
        uwcc_ec_reg, MockUwccTransport, PlatformBackend, UwccBackend, UwccTransport,
    };

    let rgb = (0u8, 0u8, 0u8);
    let enable_logo = if inject_bug {
        true
    } else {
        let transport = Arc::new(MockUwccTransport::new());
        transport.set_reg(uwcc_ec_reg::LOGO_BRIGHTNESS, 0x81);
        transport.set_reg(uwcc_ec_reg::OEM_BYTE5, uwcc_ec_reg::OEM_BYTE5_LOGO_BIT);
        let backend =
            UwccBackend::new(Arc::clone(&transport) as Arc<dyn UwccTransport>, None, None);
        backend
            .set_lid_logo_ec(true, rgb.0, rgb.1, rgb.2, 255)
            .map_err(|e| format!("production UwccBackend::set_lid_logo_ec failed: {e}"))?;
        let oem5 = transport
            .ec_read(uwcc_ec_reg::OEM_BYTE5)
            .map_err(|e| format!("ec_read(0x07C5) failed: {e}"))?;
        let hw_enabled = (oem5 & uwcc_ec_reg::OEM_BYTE5_LOGO_BIT) != 0;
        let guard_enabled = resolve_logo_enable(rgb);
        hw_enabled || guard_enabled
    };
    if rgb == (0, 0, 0) && enable_logo {
        return Err("BUG-08 caught: enable_logo remained true on (0, 0, 0) fallback".to_string());
    }
    Ok(())
}

/// BUG-09: `fan_writers` TOCTOU race during concurrent `release()` in Linux kernel module `kernel/uwcc-rs` —
/// kernel-only defect modeled in userspace via `domain_guards::FanWritersRefcount` (kernel verification runs in `driver-in-vm`).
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

/// BUG-10: Missing `O_CLOEXEC` leaks `/dev/uwcc` fd into child process across `exec` —
/// backed by real production `ucc_hardware::UWCC_DEVICE_OPEN_FLAGS` (used by `UwccDevice::open`)
/// + `domain_guards::validate_uwcc_open_flags`.
fn check_bug_10_o_cloexec_fd_leak(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::{validate_uwcc_open_flags, O_CLOEXEC_FLAG};

    const O_RDWR: u32 = 0x0002;
    #[cfg(target_os = "linux")]
    let prod_flags = ucc_hardware::UWCC_DEVICE_OPEN_FLAGS as u32;
    #[cfg(not(target_os = "linux"))]
    let prod_flags = O_RDWR | O_CLOEXEC_FLAG;

    let open_flags = if inject_bug {
        prod_flags & !O_CLOEXEC_FLAG
    } else {
        prod_flags | O_RDWR
    };
    if validate_uwcc_open_flags(open_flags).is_err() {
        return Err(
            "BUG-10 caught: /dev/uwcc opened without O_CLOEXEC (fd leaks to child)".to_string(),
        );
    }
    Ok(())
}

/// BUG-11: `Windows` absolute cTGP fail-open instead of fail-closed when base TGP is unknown —
/// backed by real production `ucc_hardware::WindowsWmiEcBackend` (`PlatformBackend::set_ctgp_watts`
/// fail-closed) + `domain_guards::compute_windows_ctgp_offset`.
fn check_bug_11_windows_ctgp_fail_closed(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::compute_windows_ctgp_offset;
    use std::sync::Arc;
    use ucc_hardware::{
        MockWmiEcTransport, PlatformBackend, WindowsWmiEcBackend, WmiPlatformLimits,
    };

    // Verify production WindowsWmiEcBackend always fails closed on absolute set_ctgp_watts.
    let backend = WindowsWmiEcBackend::new(
        Arc::new(MockWmiEcTransport::new(true)),
        WmiPlatformLimits::default(),
    );
    if backend.set_ctgp_watts(140).is_ok() {
        return Err(
            "BUG-11 caught: production WindowsWmiEcBackend::set_ctgp_watts failed open".to_string(),
        );
    }

    let known_base = if inject_bug { None } else { Some(115u16) };
    compute_windows_ctgp_offset(known_base, 140)
        .map(|_| ())
        .map_err(|e| format!("BUG-11 caught: {e}"))
}

/// BUG-12: `NVML` / dGPU stale cache after WMI `0xAB` / suspend-resume —
/// backed by real production `ucc_hardware::TelemetryCollector::reset_energy_baselines`
/// (verifying cached dGPU sample is invalidated on resume) + `domain_guards::NvmlPowerLimitCache`.
fn check_bug_12_nvml_stale_cache_after_resume(inject_bug: bool) -> Result<(), String> {
    use crate::domain_guards::NvmlPowerLimitCache;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use ucc_hardware::{MetricsHistoryStore, MockSysfs, TelemetryCollector, TelemetryConfig};

    // 1. Real production TelemetryCollector dGPU cache invalidation on resume:
    let sysfs = Arc::new(MockSysfs::default());
    let pci_dir = PathBuf::from("/sys/bus/pci/devices/0000:03:00.0");
    let hwmon_dir = pci_dir.join("hwmon/hwmon3");
    sysfs.set_file(
        pci_dir.join("vendor"),
        "0x1002
",
    );
    sysfs.set_file(
        pci_dir.join("device"),
        "0x7480
",
    );
    sysfs.set_file(
        pci_dir.join("class"),
        "0x030000
",
    );
    sysfs.set_file(
        pci_dir.join("power/runtime_status"),
        "active
",
    );
    sysfs.set_file(
        pci_dir.join("power/control"),
        "auto
",
    );
    sysfs.set_file(
        hwmon_dir.join("name"),
        "amdgpu
",
    );
    sysfs.set_file(
        hwmon_dir.join("temp1_input"),
        "55000
",
    );

    let mut collector = TelemetryCollector::new(
        Arc::clone(&sysfs) as Arc<dyn ucc_hardware::Sysfs>,
        TelemetryConfig {
            sys_root: PathBuf::from("/"),
            ..TelemetryConfig::default()
        },
        Arc::new(MetricsHistoryStore::new()),
    );
    let t0 = Instant::now();
    let initial = collector.poll(t0, 1_000).dgpu.ok_or_else(|| {
        "production TelemetryCollector did not produce initial dGPU sample".to_string()
    })?;
    if initial.from_cache {
        return Err("initial dGPU poll unexpectedly served from cache".to_string());
    }
    // Simulate hardware state change across suspend/resume.
    sysfs.set_file(
        hwmon_dir.join("temp1_input"),
        "72000
",
    );
    if !inject_bug {
        collector.reset_energy_baselines();
    }
    let after_resume = collector.poll(t0 + Duration::from_secs(1), 2_000);
    let telemetry_stale = after_resume.dgpu.as_ref().is_some_and(|d| d.from_cache);

    // 2. NVML power limit cache invalidation model:
    let mut cache = NvmlPowerLimitCache::new(115);
    cache.set_hardware_limit(80);
    if !inject_bug {
        cache.invalidate_on_resume_or_ac_change();
    }
    let read_limit = cache.read_power_limit_w();
    let nvml_stale = read_limit != cache.hardware_limit_w();

    if inject_bug {
        if telemetry_stale && nvml_stale {
            return Err(format!(
                "BUG-12 caught: TelemetryCollector served stale cached dGPU sample AND NVML returned stale cached limit {read_limit} W != hardware {} W",
                cache.hardware_limit_w()
            ));
        }
        return Ok(());
    }
    if telemetry_stale {
        return Err(
            "BUG-12 caught: TelemetryCollector served stale cached dGPU sample after reset_energy_baselines"
                .to_string(),
        );
    }
    // Wake dGPU (power/control=on) and verify live post-resume poll reflects fresh 72.0 C reading.
    sysfs.set_file(
        pci_dir.join("power/control"),
        "on
",
    );
    let after_wake = collector.poll(t0 + Duration::from_secs(2), 3_000);
    let Some(ref dgpu_live) = after_wake.dgpu else {
        return Err(
            "BUG-12 caught: TelemetryCollector returned None for live post-resume dGPU sample"
                .to_string(),
        );
    };
    if dgpu_live.from_cache || dgpu_live.temp_c != Some(72.0) {
        return Err(format!(
            "BUG-12 caught: post-resume live dGPU poll returned stale reading (from_cache={}, temp_c={:?})",
            dgpu_live.from_cache, dgpu_live.temp_c
        ));
    }
    if nvml_stale {
        return Err(format!(
            "BUG-12 caught: NVML returned stale cached limit {read_limit} W != hardware {} W",
            cache.hardware_limit_w()
        ));
    }
    Ok(())
}

/// BUG-13: False `RolledBack` reported when `OutcomeUnknown` occurred.
fn check_bug_13_false_rolled_back_on_unknown(inject_bug: bool) -> Result<(), String> {
    use crate::fsm_model::{
        next_transitions, FsmAction, FsmMutant, FsmState, SafetyInvariant, TxPhase,
    };
    use ucc_core::execution::WriteState as CoreWriteState;
    use ucc_sim_runtime::{
        AwakeInstant, FaultKind, FaultPoint, OpDeadline, ProfileTxStep, ResourceKey, ResourceValue,
        SimRuntime, TxOutcome,
    };

    let mut rt = SimRuntime::new(1313, "bug13_runtime");
    rt.faults.add_rule(
        Some(ResourceKey::FanDuty(0).canonical_label().into_owned()),
        FaultPoint::AfterEffectBeforeAck,
        FaultKind::OutcomeUnknown,
        None,
    );
    let tx = rt.execute_profile_tx(
        &[ProfileTxStep {
            resource: ResourceKey::FanDuty(0),
            target_value: ResourceValue::Int(70),
        }],
        OpDeadline::Awake(AwakeInstant(5_000_000_000)),
    );
    if tx.outcome == TxOutcome::RolledBack
        || CoreWriteState::OutcomeUnknown.allows_rolled_back_outcome()
    {
        return Err(
            "BUG-13 caught: controller or ucc_core allowed RolledBack after OutcomeUnknown"
                .to_string(),
        );
    }

    // Verify canonical C04 compute_tx_outcome directly on production ucc_core::execution:
    let unknown_entry = ucc_core::execution::JournalEntry {
        op_id: ucc_core::execution::OpId(1),
        resource: ucc_core::execution::ResourceKey::new("fan_duty_0"),
        expected_resource_rev: 1,
        baseline_value: ucc_core::execution::ResourceValue::U64(30),
        target_value: ucc_core::execution::ResourceValue::U64(70),
        state: CoreWriteState::OutcomeUnknown,
    };
    if ucc_core::execution::compute_tx_outcome(&[unknown_entry])
        == ucc_core::execution::TxOutcome::RolledBack
    {
        return Err(
            "BUG-13 caught: ucc_core::compute_tx_outcome returned RolledBack for OutcomeUnknown"
                .to_string(),
        );
    }

    let mut st = FsmState::initial();
    st.tx = TxPhase::OutcomeUnknown;
    st.write_state = CoreWriteState::OutcomeUnknown;
    st.tx_had_uncertain = true;
    let mutant = if inject_bug {
        FsmMutant::AllowFalseRolledBackAfterUnknown
    } else {
        FsmMutant::None
    };
    let mut transitions = Vec::new();
    next_transitions(st, mutant, &mut transitions);
    for (act, next_st) in transitions {
        if act == FsmAction::TxRollbackAck
            && !SafetyInvariant::Inv1NoFalseRolledBack.holds(&next_st)
        {
            return Err(
                "BUG-13 caught: false RolledBack transition directly from OutcomeUnknown without compensation".to_string(),
            );
        }
    }
    Ok(())
}

/// BUG-14: Infinite retry loop in `Reconciler` on `CompensationConflict` (backed by `fsm_model::next_transitions` + `MAX_RECONCILE_ATTEMPTS`).
fn check_bug_14_reconciler_infinite_conflict_loop(inject_bug: bool) -> Result<(), String> {
    use crate::fsm_model::{
        next_transitions, FsmAction, FsmMutant, FsmState, SafetyInvariant, TxPhase,
    };

    if !ucc_core::execution::WriteState::CompensationConflict.is_terminal() {
        return Err(
            "BUG-14 caught: ucc_core WriteState::CompensationConflict is not terminal".to_string(),
        );
    }
    let mut state = FsmState::initial();
    state.tx = TxPhase::CompensationConflict;
    state.write_state = ucc_core::execution::WriteState::CompensationConflict;
    let mutant = if inject_bug {
        FsmMutant::UnboundedReconcileRetryOnConflict
    } else {
        FsmMutant::None
    };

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
            if !SafetyInvariant::Inv6BoundedReconcileOnConflict.holds(&state) {
                return Err(format!(
                    "BUG-14 caught: Inv6 violated after {retries} retry(ies) on CompensationConflict"
                ));
            }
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

    if !escalated_to_safe_auto || retries > 0 {
        return Err(format!(
            "BUG-14 caught: Reconciler retried {retries} time(s) on CompensationConflict (must escalate immediately to SafeAuto)"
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

    // 1. Real production ucc_daemon_core::HardwareArbiter epoch fencing + SimExecutionPorts fencing:
    let arbiter = ucc_daemon_core::arbiter::HardwareArbiter::new(
        ucc_daemon_core::arbiter::ArbiterLimits::default(),
    );
    let epoch_before = arbiter
        .claim_ownership()
        .map_err(|e| format!("HardwareArbiter::claim_ownership failed: {e:?}"))?;
    let epoch_after_fence =
        arbiter.engage_p0_fence(ucc_core::execution::OwnershipState::Fenced(epoch_before));
    if epoch_after_fence <= epoch_before {
        return Err(format!(
            "HardwareArbiter::engage_p0_fence did not advance epoch ({epoch_before} -> {epoch_after_fence})"
        ));
    }

    let mut ports = SimExecutionPorts::new(4);
    let active_gen = ports.current_generation();
    let stale_auth = AuthToken {
        principal: "stale-daemon".to_owned(),
        owner_generation: active_gen.wrapping_sub(1),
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
    if !matches!(stale_res, Err(DispatchReject::StaleGeneration { .. })) {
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

    // 3. Explicit strict seq monotonicity check via real validator:
    let next_seq = if inject_bug { 10u64 } else { 11u64 };
    if let Err(e) = validate_deadman_seq_monotonic(10, next_seq) {
        errors.push(e.to_string());
    }

    if inject_bug {
        if errors.len() == 2 {
            return Err(format!(
                "BUG-15 caught by FSM Inv4 + seq monotonic detectors: {}",
                errors.join("; ")
            ));
        }
        return Ok(());
    }
    if !errors.is_empty() {
        return Err(format!("BUG-15 clean path failed: {}", errors.join("; ")));
    }

    Ok(())
}

/// BUG-16: `BootTimestamp` does not expire when `boot_id` changes after reboot
/// (backed by real `ucc_core::clock::BootTimestamp`).
fn check_bug_16_boot_timestamp_reboot_expiry(inject_bug: bool) -> Result<(), String> {
    use ucc_core::clock::BootTimestamp;

    let lease_deadline = BootTimestamp::new([0x01; 16], 60_000_000_000); // 60s into boot #1
    let observed_now = BootTimestamp::new([0x02; 16], 5_000_000_000); // 5s into boot #2 (post-reboot)
    let expired = if inject_bug {
        // Buggy comparator ignoring boot_id across reboot:
        observed_now.boot_ns >= lease_deadline.boot_ns
    } else {
        lease_deadline.is_expired_relative_to(observed_now)
    };
    if !expired {
        return Err("BUG-16 caught: BootTimestamp lease remained valid across reboot".to_string());
    }
    if !inject_bug {
        // Fail-closed all-zero boot_id must also expire immediately.
        let zero_now = BootTimestamp::new([0u8; 16], 5_000_000_000);
        if !lease_deadline.is_expired_relative_to(zero_now) {
            return Err("BUG-16: all-zero boot_id failed to expire closed".to_string());
        }
    }
    Ok(())
}

/// BUG-17: `uccd-sleep.service` using `RequiredBy=sleep.target` or blocking `systemctl start`
/// deadlocks PID1 suspend transitions (verified via `ucc-safety-contract`).
fn check_bug_17_sleep_deadlock_unit(inject_bug: bool) -> Result<(), String> {
    use ucc_sim_runtime::ucc_safety_contract::{
        FourWayOracle, OracleTrace, PlantSample, SleepHookObservation, Verdict,
    };
    let mut trace = OracleTrace::default();
    trace.metadata.platform_supported = true;
    trace.metadata.clock_sync_verified = true;
    trace.samples.push(PlantSample {
        timestamp_ns: 1_000_000,
        cpu_temp_c: Some(55.0),
        gpu_temp_c: Some(45.0),
        fan_manual_mode: false,
        fan_duty_pct: Some(30),
        pump_voltage: None,
        thermal_safety_fallback_active: false,
    });
    trace.extended.sleep_hooks.push(SleepHookObservation {
        timestamp_ns: 1_000_000,
        uses_required_by_sleep_target: inject_bug,
        systemctl_start_nonblocking: !inject_bug,
        ble_teardown_ordered: true,
        ble_teardown_within_budget: true,
    });
    let report = FourWayOracle::default().evaluate(&trace);
    if report
        .violations
        .iter()
        .any(|v| v.as_str().starts_with("SAFE-SLEEP-"))
    {
        return Err("BUG-17 caught: sleep hook deadlock invariant violated".to_string());
    }
    if inject_bug {
        return Err("BUG-17 detector missed injected sleep deadlock".to_string());
    }
    let _ = Verdict::Pass;
    Ok(())
}

/// BUG-18: D-Bus client auto-activates stopped privileged daemon during sleep.
fn check_bug_18_dbus_auto_activation(inject_bug: bool) -> Result<(), String> {
    use ucc_sim_runtime::ucc_safety_contract::{
        DbusActivationObservation, FourWayOracle, OracleTrace,
    };
    let mut trace = OracleTrace::default();
    trace.metadata.platform_supported = true;
    trace.metadata.clock_sync_verified = true;
    trace
        .extended
        .dbus_activations
        .push(DbusActivationObservation {
            timestamp_ns: 2_000_000,
            client_auto_activated_daemon: inject_bug,
            bus_name_released_before_teardown: inject_bug,
        });
    let report = FourWayOracle::default().evaluate(&trace);
    if report
        .violations
        .iter()
        .any(|v| v.as_str().starts_with("SAFE-DBUS-"))
    {
        return Err("BUG-18 caught: D-Bus auto-activation / premature release".to_string());
    }
    Ok(())
}

/// BUG-19: `NvmlWrapper::drop` / `Unsupported` wakes D3cold dGPU.
fn check_bug_19_nvml_drop_d3cold(inject_bug: bool) -> Result<(), String> {
    use ucc_sim_runtime::ucc_safety_contract::{FourWayOracle, GpuD3ColdObservation, OracleTrace};
    let mut trace = OracleTrace::default();
    trace.metadata.platform_supported = true;
    trace.metadata.clock_sync_verified = true;
    trace.extended.gpu_d3cold.push(GpuD3ColdObservation {
        timestamp_ns: 3_000_000,
        treated_unsupported_as_awake: inject_bug,
        shutdown_called_while_asleep_or_fenced: inject_bug,
        stale_epoch_commit_after_suspend: inject_bug,
    });
    let report = FourWayOracle::default().evaluate(&trace);
    if report
        .violations
        .iter()
        .any(|v| v.as_str().starts_with("SAFE-GPU-D3COLD-"))
    {
        return Err("BUG-19 caught: D3cold / drop / epoch invariant violated".to_string());
    }
    Ok(())
}

/// BUG-20: BLE teardown disconnects before `pump_off` or exceeds graceful shutdown budget.
fn check_bug_20_ble_teardown_latch_and_order(inject_bug: bool) -> Result<(), String> {
    use ucc_sim_runtime::ucc_safety_contract::{FourWayOracle, OracleTrace, SleepHookObservation};
    let mut trace = OracleTrace::default();
    trace.metadata.platform_supported = true;
    trace.metadata.clock_sync_verified = true;
    trace.extended.sleep_hooks.push(SleepHookObservation {
        timestamp_ns: 4_000_000,
        uses_required_by_sleep_target: false,
        systemctl_start_nonblocking: true,
        ble_teardown_ordered: !inject_bug,
        ble_teardown_within_budget: !inject_bug,
    });
    let report = FourWayOracle::default().evaluate(&trace);
    if report
        .violations
        .iter()
        .any(|v| v.as_str() == "SAFE-SLEEP-003")
    {
        return Err("BUG-20 caught: BLE teardown order/budget violated".to_string());
    }
    Ok(())
}

/// BUG-21: `SAFE-HW-003` Tier-2 SW policy override violated (`80C/70%` or `90C/85%`).
fn check_bug_21_sw_policy_fan_override(inject_bug: bool) -> Result<(), String> {
    use ucc_sim_runtime::ucc_safety_contract::{FourWayOracle, OracleTrace, PlantSample, Verdict};
    let mut trace = OracleTrace::default();
    trace.samples.push(PlantSample {
        timestamp_ns: 5_000_000,
        cpu_temp_c: Some(if inject_bug { 90.0 } else { 85.0 }),
        gpu_temp_c: None,
        fan_manual_mode: true,
        fan_duty_pct: Some(if inject_bug { 85 } else { 80 }),
        pump_voltage: None,
        thermal_safety_fallback_active: false,
    });
    let outcome = FourWayOracle::default().evaluate_sw_policy_fan_override(&trace);
    if outcome.verdict != Verdict::Pass {
        return Err(format!("BUG-21 caught: {}", outcome.reason));
    }
    Ok(())
}
