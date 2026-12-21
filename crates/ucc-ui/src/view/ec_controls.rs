// SPDX-License-Identifier: GPL-3.0-or-later
//! View projection for v2 `EcExtendedFeatures` controls and EC diagnostics readout.

use crate::model::Vm;
use ucc_i18n::Message::*;
use ucc_ui::DiagPair;

/// Projects `GetEcDiagnosticsJSON` entries into diagnostic key/value rows.
pub(super) fn build_ec_diag_rows(v: &Vm) -> Vec<DiagPair> {
    let ec = v.ec_state();
    let mut rows = Vec::new();
    for (k, val) in &ec.diagnostics {
        rows.push(DiagPair {
            label: format!("EC · {k}").into(),
            value: val.as_str().into(),
            tone: 0,
        });
    }
    rows
}

/// Projects v2 EC extended controls into compact label/value pairs for UI display.
pub(crate) fn build_ec_control_rows(v: &Vm) -> Vec<DiagPair> {
    let t = |m| v.t(m);
    let ec = v.ec_state();
    let [r, g, b] = ec.lightbar_battery_rgb;
    let on_off = |b: bool| t(if b { On } else { Off });
    let drain_val = if ec.storage_drain_active {
        format!(
            "{} min → {}%",
            ec.storage_drain_minutes, ec.storage_drain_target_pct
        )
    } else {
        t(Off).to_owned()
    };
    let fan_sw_val = if ec.fan_switch_enabled {
        format!("{} · {}", t(On), ec.fan_switch_level)
    } else {
        t(Off).to_owned()
    };
    let tcc_val = match ec.tcc_target_temp_amd {
        Some(c) => format!("{c} °C"),
        None => t(EcUnavailable).to_owned(),
    };
    vec![
        DiagPair {
            label: t(EcWinKeyLock).into(),
            value: on_off(ec.win_key_lock).into(),
            tone: i32::from(ec.win_key_lock),
        },
        DiagPair {
            label: t(EcTouchpadLock).into(),
            value: on_off(ec.touchpad_locked).into(),
            tone: i32::from(ec.touchpad_locked),
        },
        DiagPair {
            label: t(EcTypeCPriority).into(),
            value: match ec.type_c_priority.as_str() {
                "charging" => t(EcTypeCPriorityCharging),
                "performance" => t(EcTypeCPriorityPerformance),
                other => other,
            }
            .into(),
            tone: 0,
        },
        DiagPair {
            label: t(EcAcAutoBoot).into(),
            value: on_off(ec.ac_auto_boot).into(),
            tone: i32::from(ec.ac_auto_boot),
        },
        DiagPair {
            label: t(EcLightbarPowerLimit).into(),
            value: format!("{}%", ec.lightbar_power_limit_pct).into(),
            tone: 0,
        },
        DiagPair {
            label: t(EcLightbarBattery).into(),
            value: format!("{} · RGB({r},{g},{b})", on_off(ec.lightbar_battery_enabled)).into(),
            tone: i32::from(ec.lightbar_battery_enabled),
        },
        DiagPair {
            label: t(EcStorageDrain).into(),
            value: drain_val.into(),
            tone: if ec.storage_drain_active { 2 } else { 0 },
        },
        DiagPair {
            label: t(EcFanSwitchSpeed).into(),
            value: fan_sw_val.into(),
            tone: i32::from(ec.fan_switch_enabled),
        },
        DiagPair {
            label: t(EcTccTargetTempAmd).into(),
            value: tcc_val.into(),
            tone: i32::from(ec.tcc_target_temp_amd.is_some()),
        },
    ]
}

/// Builds interactive quick-toggle commands for v2 EC controls.
pub(crate) fn build_ec_quick_actions(v: &Vm) -> Vec<ucc_ui::Choice> {
    let t = |m| v.t(m);
    let ec = v.ec_state();
    let next_tc = if ec.type_c_priority == "performance" {
        "charging"
    } else {
        "performance"
    };
    let next_drain_cmd = if ec.storage_drain_active {
        "ec-drain-stop".to_owned()
    } else {
        "ec-drain-start:60:50".to_owned()
    };
    let next_drain_label = t(if ec.storage_drain_active {
        EcStorageDrainStop
    } else {
        EcStorageDrainStart
    });
    let item = |label: &str, cmd: String, active: bool| ucc_ui::Choice {
        id: cmd.into(),
        title: label.into(),
        active,
        ..Default::default()
    };
    vec![
        item(
            t(EcWinKeyLock),
            format!("ec-win-lock:{}", u8::from(!ec.win_key_lock)),
            ec.win_key_lock,
        ),
        item(
            t(EcTouchpadLock),
            format!("ec-touchpad-lock:{}", u8::from(!ec.touchpad_locked)),
            ec.touchpad_locked,
        ),
        item(
            t(EcTypeCPriority),
            format!("ec-type-c-priority:{next_tc}"),
            ec.type_c_priority == "performance",
        ),
        item(
            t(EcAcAutoBoot),
            format!("ec-ac-auto-boot:{}", u8::from(!ec.ac_auto_boot)),
            ec.ac_auto_boot,
        ),
        item(next_drain_label, next_drain_cmd, ec.storage_drain_active),
    ]
}
