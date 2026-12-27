// SPDX-License-Identifier: GPL-3.0-or-later
use super::charts::{build_chart_card, fmt_hms, MAX_SAMPLE_GAP_MS};
use super::helpers::{choice, choices, list, scaled_unit, set_model};
use super::{dashboard, metrics};
use crate::{ipc::sleeping, model::*};
use serde_json::Value;
use slint::{Model, VecModel};
use ucc_i18n::Message::*;
use ucc_ui::{ChartCardData, Choice, FanMeterData, MetricFilterItem, Shell, ThreadTileData};

pub(super) fn update_overview(ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    let active = v.get("GetActiveProfileJSON");
    let pl1 = metrics::profile_limits(active)[0]
        .as_u64()
        .map(|w| format!("PL1 · {w} W"))
        .unwrap_or_else(|| string(&active["cpu"]["governor"]));
    let fan_name = v.fan_label(active["fan"]["fanProfile"].as_str().unwrap_or(""));
    let disp = active["display"]["brightness"].as_u64().unwrap_or(65);

    ui.set_profile_caption(t(Active).into());
    ui.set_profile_name(
        if active["id"] == "unapplied" {
            t(ProfileNotApplied)
        } else {
            active["name"].as_str().unwrap_or("—")
        }
        .into(),
    );
    ui.set_profile_detail(format!("{pl1}  ·  {fan_name}  ·  {} {disp}%", t(Screen)).into());

    let mut qps: Vec<Choice> = array(v.get("GetProfilesJSON"))
        .iter()
        .filter(|p| {
            let id = p["id"].as_str().unwrap_or("");
            !v.pref.hidden_builtin_profiles.iter().any(|x| x == id)
                && ((v.pref.pinned_profiles.is_empty() && !v.pref.home_modules[11])
                    || v.pref.pinned_profiles.iter().any(|x| x == id))
        })
        .take(3)
        .map(|p| {
            choice(
                string(&p["name"]),
                format!("activate:{}", string(&p["id"])),
                p["id"] == active["id"],
            )
        })
        .collect();
    let total_profiles = array(v.get("GetProfilesJSON")).len();
    qps.push(choice(
        format!("{} · {}", t(AllProfiles), total_profiles),
        "jump:1:0",
        false,
    ));
    set_model(ui.get_quick_profiles(), |m| ui.set_quick_profiles(m), qps);

    // 3 Metric Tiles
    let end = v
        .history
        .back()
        .and_then(|row| row["t"].as_i64())
        .unwrap_or_default();
    let latest = |key: &str| {
        v.history
            .iter()
            .rev()
            .take_while(|r| {
                r["t"]
                    .as_i64()
                    .is_some_and(|t| end.saturating_sub(t) <= i64::from(MAX_SAMPLE_GAP_MS))
            })
            .find_map(|r| r.get(key))
            .unwrap_or(&Value::Null)
    };
    let series_vals = |key: &str| -> Vec<f64> {
        let mut last = end;
        let mut points = Vec::new();
        for row in v.history.iter().rev() {
            let Some(sample) = row.get(key) else { continue };
            let (Some(t), Some(value)) = (row["t"].as_i64(), sample.as_f64()) else {
                break;
            };
            if last.saturating_sub(t) > i64::from(MAX_SAMPLE_GAP_MS) {
                break;
            }
            points.push(value);
            last = t;
            if points.len() == 40 {
                break;
            }
        }
        points.reverse();
        points
    };

    let cold = sleeping(&v.data);
    let metrics_vec = vec![
        metrics::cpu(v, latest("0"), &series_vals("0")),
        metrics::gpu(v, &series_vals("4")),
        metrics::battery(v),
    ];
    set_model(ui.get_metrics(), |m| ui.set_metrics(m), metrics_vec);

    // Overview Chart & Cooling Card
    if v.route.1 == 0 {
        let ov_chart = build_chart_card(
            v,
            t(Thermals),
            &[
                (0, "0".into(), "CPU °C".into(), 0, false),
                (4, "4".into(), "dGPU °C".into(), 1, true),
            ],
            5,
            105.0,
        );
        ui.set_overview_chart(ov_chart);

        let fan_meter = |name: &str, key: &str, sensor: &str, is_gpu: bool| {
            let asleep = is_gpu && cold;
            let rpm = v
                .fan_sample(key, "realRpm")
                .filter(|_| !asleep)
                .map_or_else(|| "—".into(), |n| format!("{n} RPM"));
            let duty = v
                .fan_sample(key, "speed")
                .or_else(|| latest(sensor).as_f64().map(|n| n.round() as i32))
                .filter(|n| !asleep && (0..=100).contains(n))
                .unwrap_or(-1);
            FanMeterData {
                name: name.into(),
                rpm: rpm.into(),
                duty,
                is_gpu,
            }
        };
        set_model(
            ui.get_fan_meters(),
            |m| ui.set_fan_meters(m),
            vec![
                fan_meter("CPU", "GetFanDataCPU", "1", false),
                fan_meter("dGPU", "GetFanDataGPU1", "5", true),
            ],
        );
        let wc_str = if v.get("GetWaterCoolerConnected") == true {
            let speed = scaled_unit(v.get("GetWaterCoolerFanSpeed"), "%");
            let voltage = match ui.get_wc_manual_level() {
                1 => " · 7 V",
                2 => " · 8 V",
                3 => " · 11 V",
                _ => "",
            };
            format!("{} · {speed}{voltage}", t(Connected))
        } else {
            t(Offline).to_string()
        };
        ui.set_wc_status(wc_str.into());

        // Unified modular overview widgets
        ui.set_home_editing(v.home_editing);
        dashboard::update(ui, v);

        let cur_end = v.get("GetChargeEndThreshold").as_u64();
        let avail_ends: Vec<Choice> = array(v.get("GetChargeEndAvailableThresholds"))
            .iter()
            .filter_map(|n| n.as_u64())
            .filter(|&n| n >= 70)
            .map(|n| {
                choice(
                    format!("{n}%"),
                    format!("charge:to:{n}"),
                    cur_end == Some(n),
                )
            })
            .collect();
        set_model(
            ui.get_charge_limit_choices(),
            |m| ui.set_charge_limit_choices(m),
            avail_ends,
        );

        ui.set_fan_boost_on(v.fan_boost);
        let kb_lvl = array(
            v.get("GetKeyboardBacklightStatesJSON")
                .get("states")
                .unwrap_or(v.get("GetKeyboardBacklightStatesJSON")),
        )
        .first()
        .and_then(|s| s["brightness"].as_u64())
        .unwrap_or(0);
        ui.set_rgb_on(kb_lvl > 0);
        ui.set_rgb_summary(format!("RGB · {kb_lvl}/255").into());
        ui.set_display_brightness(disp.min(100) as i32);
    } else {
        // Tab 1: Monitor
        ui.set_monitor_paused(v.paused);
        ui.set_monitor_fast(v.pref.fast);
        ui.set_monitor_mode(v.monitor_mode as i32);
        set_model(
            ui.get_monitor_mode_choices(),
            |m| ui.set_monitor_mode_choices(m),
            choices(
                &[t(SplitView), t(UnifiedView), t(ThreadsView)],
                "monitor-mode",
                v.monitor_mode,
            ),
        );
        let h_choices: Vec<Choice> = [1, 5, 15, 30]
            .iter()
            .map(|&m| {
                choice(
                    format!("{m}{}", t(MinShort)),
                    format!("history:{m}"),
                    m == v.horizon,
                )
            })
            .collect();
        set_model(
            ui.get_monitor_horizon_choices(),
            |m| ui.set_monitor_horizon_choices(m),
            h_choices,
        );
        let r_choices: Vec<Choice> = ["0.5", "1", "2", "5", "10"]
            .iter()
            .enumerate()
            .map(|(i, s)| {
                choice(
                    format!("{s}{}", t(SecShort)),
                    format!("interval:{i}"),
                    i == v.pref.interval,
                )
            })
            .collect();
        set_model(
            ui.get_monitor_rate_choices(),
            |m| ui.set_monitor_rate_choices(m),
            r_choices,
        );

        let mut series_defs = vec![
            (0usize, "0", "CPU °C", 0, 0, false),
            (1, "1", "CPU Fan %", 0, 0, false),
            (2, "2", "CPU W", 0, 0, false),
            (3, "3", "CPU MHz", 0, 0, false),
            (10, "10", t(CpuLoad), 0, 0, false),
            (4, "4", "dGPU °C", 1, 1, true),
            (5, "5", "dGPU Fan %", 1, 1, true),
            (6, "6", "dGPU W", 1, 1, true),
            (7, "7", "dGPU MHz", 1, 1, true),
            (8, "8", "VRAM MHz", 1, 2, true),
            (9, "9", "dGPU mV", 1, 2, true),
        ];
        if v.monitor_mode == 1 {
            for (id, _, _, _, color, _) in &mut series_defs {
                *color = match *id {
                    0 | 10 => 0,
                    1 => 3,
                    2 => 4,
                    3 => 5,
                    4 => 1,
                    5 => 6,
                    6 => 7,
                    7 | 9 => 8,
                    _ => 2,
                };
            }
        }
        let filter_items: Vec<MetricFilterItem> = series_defs
            .iter()
            .map(
                |&(id, _, label, group, color_kind, dashed)| MetricFilterItem {
                    id: id as i32,
                    label: label.into(),
                    group,
                    color_kind,
                    checked: !v.hidden_series.contains(&id),
                    dashed,
                },
            )
            .collect();
        set_model(
            ui.get_monitor_filters(),
            |m| ui.set_monitor_filters(m),
            filter_items,
        );

        let topo = array(v.get("GetCpuTopologyJSON"));
        let mut all_ids = std::collections::BTreeSet::new();
        let mut p_ids = std::collections::BTreeSet::new();
        let mut e_ids = std::collections::BTreeSet::new();
        for core in topo {
            let Some(i) = core["id"].as_u64().and_then(|i| usize::try_from(i).ok()) else {
                continue;
            };
            match core["type"].as_str() {
                Some("P") => {
                    all_ids.insert(i);
                    p_ids.insert(i);
                }
                Some("E") => {
                    all_ids.insert(i);
                    e_ids.insert(i);
                }
                _ => {}
            }
        }
        let total_cores = all_ids.len();

        let mut charts = Vec::new();
        if v.monitor_mode == 2 {
            let group_idx = if total_cores > 0 && v.selected_threads == all_ids {
                0
            } else if !p_ids.is_empty() && v.selected_threads == p_ids {
                1
            } else if !e_ids.is_empty() && v.selected_threads == e_ids {
                2
            } else if v.selected_threads.is_empty() {
                3
            } else {
                usize::MAX
            };
            set_model(
                ui.get_monitor_thread_group_choices(),
                |m| ui.set_monitor_thread_group_choices(m),
                choices(
                    &[t(All), "P-cores", "E-cores", t(AverageOnly)],
                    "thread-group",
                    group_idx,
                ),
            );
            let avg_str = match v.cpu_avg_load {
                Some(a) => format!("{} {a}%", t(CpuAverage)),
                None => format!("{} —", t(CpuAverage)),
            };
            ui.set_monitor_thread_avg_label(avg_str.into());

            let mut thread_series =
                vec![(10usize, "10".into(), t(CpuAverage).to_string(), 0, false)];
            for &id in &v.selected_threads {
                if total_cores == 0 || all_ids.contains(&id) {
                    thread_series.push((
                        11 + id,
                        format!("t{id}"),
                        format!("C{id:02}"),
                        1 + (id % 8) as i32,
                        false,
                    ));
                }
            }
            let sel_count = thread_series.len().saturating_sub(1);
            charts.push(build_chart_card(
                v,
                format!("{} · {sel_count}/{total_cores}", t(LoadWord)),
                &thread_series,
                v.horizon,
                100.0,
            ));
        } else if v.monitor_mode == 1 {
            let active_defs: Vec<_> = series_defs
                .iter()
                .filter(|(id, ..)| !v.hidden_series.contains(id))
                .map(|&(id, key, label, _, ckind, dashed)| {
                    (id, key.to_string(), label.to_string(), ckind, dashed)
                })
                .collect();
            if !active_defs.is_empty() {
                charts.push(build_chart_card(
                    v,
                    t(RelativeScale),
                    &active_defs,
                    v.horizon,
                    100.0,
                ));
            }
        } else {
            let groups_spec = [
                (t(Thermals).to_string(), vec![0, 4], 105.0),
                (format!("{} · %", t(Fans)), vec![1, 5], 100.0),
                ("Power · W".to_string(), vec![2, 6], 200.0),
                ("Clock · MHz".to_string(), vec![3, 7, 8], 6000.0),
                ("Voltage · mV".to_string(), vec![9], 1500.0),
                (format!("{} · %", t(LoadWord)), vec![10], 100.0),
            ];
            for (gtitle, gids, scale) in groups_spec {
                let sdefs: Vec<_> = series_defs
                    .iter()
                    .filter(|(id, ..)| gids.contains(id) && !v.hidden_series.contains(id))
                    .map(|&(id, key, label, _, ckind, dashed)| {
                        (id, key.to_string(), label.to_string(), ckind, dashed)
                    })
                    .collect();
                if !sdefs.is_empty() {
                    charts.push(build_chart_card(v, gtitle, &sdefs, v.horizon, scale));
                }
            }
        }
        // Preserve the TouchArea under a stationary mouse across live IPC updates.
        let current = ui.get_monitor_charts();
        if let Some(model) = current
            .as_any()
            .downcast_ref::<VecModel<ChartCardData>>()
            .filter(|m| m.row_count() == charts.len())
        {
            for (i, card) in charts.into_iter().enumerate() {
                model.set_row_data(i, card);
            }
        } else {
            ui.set_monitor_charts(list(charts));
        }

        // Threads grid
        let mut p_threads = Vec::new();
        let mut e_threads = Vec::new();
        for core in topo {
            let Some(i) = core["id"].as_u64().and_then(|i| usize::try_from(i).ok()) else {
                continue;
            };
            let is_p = match core["type"].as_str() {
                Some("P") => true,
                Some("E") => false,
                _ => continue,
            };
            let selected = v.monitor_mode == 2 && v.selected_threads.contains(&i);
            let tile = ThreadTileData {
                id: i as i32,
                label: if selected {
                    format!("✓ C{i:02}")
                } else {
                    format!("C{i:02}")
                }
                .into(),
                load: v.cpu_loads.get(&i).copied().unwrap_or(-1),
                selected,
                color_kind: 1 + (i % 8) as i32,
            };
            if is_p {
                p_threads.push(tile);
            } else {
                e_threads.push(tile);
            }
        }
        ui.set_monitor_show_cores(v.monitor_mode == 2 || !v.hidden_series.contains(&10));
        ui.set_monitor_threads_title(format!("{} · {total_cores}", t(LogicalCpus)).into());
        let summary = if !v.cpu_loads.is_empty() {
            let (peak_id, peak_val) = v
                .cpu_loads
                .iter()
                .max_by_key(|(id, load)| (*load, std::cmp::Reverse(*id)))
                .map(|(&id, &load)| (id, load))
                .unwrap_or((0, 0));
            let avg = v.cpu_avg_load.unwrap_or(0);
            format!(
                "{}  ·  {} {avg}%  ·  {} C{peak_id:02} · {peak_val}%",
                fmt_hms(v.cpu_load_time),
                t(AverageWord),
                t(PeakWord)
            )
        } else {
            t(NoThreadData).into()
        };
        ui.set_monitor_threads_summary(summary.into());
        set_model(
            ui.get_monitor_p_threads(),
            |m| ui.set_monitor_p_threads(m),
            p_threads,
        );
        set_model(
            ui.get_monitor_e_threads(),
            |m| ui.set_monitor_e_threads(m),
            e_threads,
        );
    }
}
