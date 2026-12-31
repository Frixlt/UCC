// SPDX-License-Identifier: GPL-3.0-or-later
use super::helpers::{choice, choice_tip, localize_battery_status, scaled_unit, set_model};
use super::settings::{build_device_rows, charging_priority_info, charging_profile_info};
use crate::model::*;
use serde_json::Value;
use ucc_i18n::Message::*;
use ucc_ui::{Choice, MetricStat, Shell};

pub(super) fn update_power(ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    let config = v.draft.policy.as_ref().unwrap_or(&Value::Null);

    let cur_mode = &v.get("GetPowerPolicyJSON")["manual_mode"];
    let m_choices: Vec<Choice> = ["auto", "ac", "type_c", "bat"]
        .iter()
        .enumerate()
        .map(|(i, m)| {
            choice(
                [t(Automatic), "AC", "Type-C", t(Battery)][i],
                format!("mode:{m}"),
                cur_mode == *m,
            )
        })
        .collect();
    set_model(
        ui.get_power_mode_choices(),
        |m| ui.set_power_mode_choices(m),
        m_choices,
    );

    let bat = &v.get("session")["batteries"][0];
    let bat_ec = &v.get("GetSystemInfoJSON")["batteryEc"];
    ui.set_power_source_summary(ui.get_power());
    let mut details = vec![];
    if let Some(w) = bat["powerWatts"].as_f64() {
        details.push(format!("{w:.1} W"))
    }
    let pack_mv = bat["voltageMv"]
        .as_u64()
        .filter(|&mv| mv > 0)
        .or_else(|| bat_ec["packVoltageMv"].as_u64().filter(|&mv| mv > 0));
    if let Some(mv) = pack_mv {
        details.push(format!("{:.2} V", mv as f64 / 1000.0))
    }
    if let Some(temp) = bat_ec["tempC"].as_f64() {
        details.push(format!("{temp:.1} °C"))
    }
    if let Some(wear) = bat["wearPercent"].as_f64() {
        details.push(format!("{} {wear:.1}%", t(BatteryWear)))
    }
    if let Some(count) = bat["cycles"]
        .as_u64()
        .filter(|&c| c > 0)
        .or_else(|| bat_ec["cycleCount"].as_u64().filter(|&c| c > 0))
    {
        details.push(format!("{} {count}", t(BatteryCycles)))
    }
    if let Some(m) = bat["remainingMinutes"].as_u64() {
        details.push(format!("{} {}:{:02}", t(BatteryTime), m / 60, m % 60))
    }
    ui.set_battery_details(details.join("  ·  ").into());

    let raw_cells: Vec<u64> = bat_ec["cellVoltagesMv"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .filter(|mv| (2500..=4550).contains(mv))
                .collect()
        })
        .unwrap_or_default();
    let (cells, cells_meta) = if (2..=6).contains(&raw_cells.len()) {
        let min = raw_cells.iter().copied().min().unwrap_or(0);
        let max = raw_cells.iter().copied().max().unwrap_or(0);
        let list_cells: Vec<MetricStat> = raw_cells
            .iter()
            .enumerate()
            .map(|(i, mv)| MetricStat {
                label: format!("C{}", i + 1).into(),
                value: format!("{:.3} V", *mv as f64 / 1000.0).into(),
            })
            .collect();
        (
            list_cells,
            format!("{}S · Δ {} mV", raw_cells.len(), max - min),
        )
    } else if let (Some(mv), Some(design_mv)) =
        (pack_mv, bat["voltageDesignMv"].as_u64().filter(|&d| d > 0))
    {
        let s = ((design_mv as f64) / 3850.0).round() as u64;
        if (2..=6).contains(&s) {
            let avg = (mv as f64 / 1000.0) / (s as f64);
            let unit = if v.pref.english {
                "cell (ACPI avg)"
            } else {
                "яч. (среднее ACPI)"
            };
            (Vec::new(), format!("{s}S · ~{avg:.3} V / {unit}"))
        } else {
            (Vec::new(), String::new())
        }
    } else {
        (Vec::new(), String::new())
    };
    set_model(ui.get_battery_cells(), |m| ui.set_battery_cells(m), cells);
    ui.set_battery_cells_meta(cells_meta.into());

    ui.set_battery_pct(scaled_unit(&bat["capacity"], "%").into());
    ui.set_battery_state(localize_battery_status(
        v,
        bat["status"].as_str().unwrap_or(""),
    ));

    let cur_start = v.get("GetChargeStartThreshold");
    let start_avail: Vec<i32> = array(v.get("GetChargeStartAvailableThresholds"))
        .iter()
        .filter_map(|n| n.as_i64().and_then(|v| i32::try_from(v).ok()))
        .collect();
    if start_avail.len() > 6 {
        let min = start_avail.iter().copied().min().unwrap_or(0);
        let max = start_avail.iter().copied().max().unwrap_or(100);
        let cur = cur_start.as_i64().unwrap_or(i64::from(min)) as i32;
        ui.set_charge_from_slider(true);
        ui.set_charge_from_min(min);
        ui.set_charge_from_max(max);
        ui.set_charge_from_val(cur.clamp(min, max));
        let quick: Vec<Choice> = [40, 60, 70, 80]
            .into_iter()
            .filter(|&p| p >= min && p <= max && start_avail.contains(&p))
            .map(|p| choice(format!("{p}%"), format!("charge:from:{p}"), p == cur))
            .collect();
        set_model(
            ui.get_charge_from_choices(),
            |m| ui.set_charge_from_choices(m),
            quick,
        );
    } else {
        ui.set_charge_from_slider(false);
        let start_c: Vec<Choice> = start_avail
            .iter()
            .map(|&n| choice(format!("{n}%"), format!("charge:from:{n}"), cur_start == n))
            .collect();
        set_model(
            ui.get_charge_from_choices(),
            |m| ui.set_charge_from_choices(m),
            start_c,
        );
    }

    let cur_end = v.get("GetChargeEndThreshold");
    let end_avail: Vec<i32> = array(v.get("GetChargeEndAvailableThresholds"))
        .iter()
        .filter_map(|n| n.as_i64().and_then(|v| i32::try_from(v).ok()))
        .collect();
    if end_avail.len() > 6 {
        let min = end_avail.iter().copied().min().unwrap_or(50);
        let max = end_avail.iter().copied().max().unwrap_or(100);
        let cur = cur_end.as_i64().unwrap_or(i64::from(max)) as i32;
        ui.set_charge_to_slider(true);
        ui.set_charge_to_min(min);
        ui.set_charge_to_max(max);
        ui.set_charge_to_val(cur.clamp(min, max));
        let quick: Vec<Choice> = [60, 80, 90, 100]
            .into_iter()
            .filter(|&p| p >= min && p <= max && end_avail.contains(&p))
            .map(|p| choice(format!("{p}%"), format!("charge:to:{p}"), p == cur))
            .collect();
        set_model(
            ui.get_charge_to_choices(),
            |m| ui.set_charge_to_choices(m),
            quick,
        );
    } else {
        ui.set_charge_to_slider(false);
        let end_c: Vec<Choice> = end_avail
            .iter()
            .map(|&n| choice(format!("{n}%"), format!("charge:to:{n}"), cur_end == n))
            .collect();
        set_model(
            ui.get_charge_to_choices(),
            |m| ui.set_charge_to_choices(m),
            end_c,
        );
    }

    let cur_cp = v.get("GetCurrentChargingProfile").as_str().unwrap_or("");
    let cp: Vec<Choice> = array(v.get("GetChargingProfilesAvailable"))
        .iter()
        .filter_map(|n| n.as_str())
        .map(|s| {
            let (lbl, desc) = charging_profile_info(v, s);
            choice_tip(lbl, format!("charging-profile:{s}"), s == cur_cp, desc)
        })
        .collect();
    ui.set_charging_profile_desc(charging_profile_info(v, cur_cp).1.into());
    set_model(
        ui.get_charging_profile_choices(),
        |m| ui.set_charging_profile_choices(m),
        cp,
    );

    let cur_cpr = v.get("GetCurrentChargingPriority").as_str().unwrap_or("");
    let cpr: Vec<Choice> = array(v.get("GetChargingPrioritiesAvailable"))
        .iter()
        .filter_map(|n| n.as_str())
        .map(|s| {
            let (lbl, desc) = charging_priority_info(v, s);
            choice_tip(lbl, format!("priority:{s}"), s == cur_cpr, desc)
        })
        .collect();
    ui.set_charging_priority_desc(charging_priority_info(v, cur_cpr).1.into());
    set_model(
        ui.get_charging_priority_choices(),
        |m| ui.set_charging_priority_choices(m),
        cpr,
    );

    ui.set_policy_enabled(config["enabled"] == true);
    ui.set_wake_only_lid_kb(config["lid"]["wakeOnlyLidAndKeyboard"] == true);

    set_model(
        ui.get_device_rows(),
        |m| ui.set_device_rows(m),
        build_device_rows(v),
    );
}
