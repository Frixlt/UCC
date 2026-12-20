// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn monitor_rates_are_focus_gated() {
    let mut v = vm(0, 1);
    assert_eq!(v.pref.shortcut, "Ctrl+K");
    assert!(!v.pref.rail && !v.pref.modular && !v.pref.fast);
    for (i, interval) in INTERVALS.iter().enumerate() {
        v.command(&format!("interval:{i}"));
        assert_eq!(v.poll(true), Some(*interval));
        assert_eq!(v.poll(false), None);
    }
    v.command("fast");
    assert_eq!(v.poll(true), Some(250));
    assert_eq!(v.pref.interval_ms(false), 10000);
    v.command("pause");
    assert_eq!(v.poll(true), None);
}

#[test]
fn sleeping_gpu_has_a_gap_and_no_info_request() {
    struct Sleeping(Mock);
    impl Client for Sleeping {
        fn call(&mut self, c: &Call) -> Reply {
            if matches!(c, Call::Session(_)) {
                return Ok(json!({"gpuState":"suspended"}));
            }
            self.0.call(c)
        }
    }
    let mut v = Vm::new(Preferences::default());
    let mut m = Sleeping(Mock::default());
    v.apply(ipc::collect(&mut m, job(&v, None)));
    assert!(ipc::sleeping(&v.data));
    assert!(!m
        .0
        .calls
        .iter()
        .any(|c| matches!(c, Call::Read("GetDGpuInfoValuesJSON"))));
    assert!(v
        .history
        .back()
        .is_some_and(|row| row["4"].is_null() && row["0"].is_number()));
    assert!(v.history.front().is_some_and(|row| row["4"].is_number()));
    v.change(Route(9, 0));
    v.apply(ipc::collect(&mut m, job(&v, None)));
    assert!(view::metrics::discrete(&v).sleeping);
    assert!(!m
        .0
        .calls
        .iter()
        .any(|c| matches!(c, Call::Read("GetDGpuInfoValuesJSON" | "GetFanDataGPU1"))));
}

#[test]
fn history_window_overlap_pause_and_late_metrics() {
    let mut v = Vm::new(Preferences::default());
    let now = 2_000_000;
    assert_eq!(v.history_since(now, true), now - 300_000);
    v.change(Route(0, 1));
    v.command("history:30");
    assert_eq!(v.history_since(now, true), now - 1_800_000);
    let update = |rows| {
        let mut u = Update {
            connected: true,
            ..Default::default()
        };
        u.data.insert("GetMonitorDataSince", rows);
        u
    };
    assert!(v.apply(update(json!([{"t":1998000,"0":55},{"t":2000000,"1":30}]))));
    assert!(!v.apply(update(json!([{"t":1998000,"0":55},{"t":2000000,"1":30}]))));
    assert_eq!(v.history_since(now, false), now - 12_000);
    v.apply(update(
        json!([{"t":1998000,"4":42},{"t":1999000,"5":50},{"t":2000000,"1":31}]),
    ));
    assert_eq!(v.history.len(), 3);
    assert_eq!(v.history[0]["0"], 55);
    assert_eq!(v.history[0]["4"], 42);
    assert_eq!(v.history[1]["5"], 50);
    assert_eq!(v.history[2]["1"], 31);
    v.command("pause");
    v.apply(update(json!([{"t":2001000,"0":99}])));
    assert_eq!(v.history.len(), 3);
}

#[test]
fn proc_stat_parser_and_thread_group_presets() {
    let s1 = "cpu  100 0 50 850 0 0 0 0 0 0\ncpu0 50 0 25 425 0 0 0 0 0 0\ncpu8 20 0 5 475 0 0 0 0 0 0\n";
    let (snap1, v1) = ipc::compute_cpu_load_json(None, s1, 1_300_000);
    assert_eq!(v1["avg"], 15);
    assert_eq!(v1["cores"]["0"], 15);
    assert_eq!(v1["cores"]["8"], 5);

    let s2 = "cpu  150 0 50 900 0 0 0 0 0 0\ncpu0 90 0 25 435 0 0 0 0 0 0\ncpu8 30 0 5 515 0 0 0 0 0 0\n";
    let (_snap2, v2) = ipc::compute_cpu_load_json(Some(&snap1), s2, 1_302_000);
    assert_eq!(v2["avg"], 50);
    assert_eq!(v2["cores"]["0"], 80);
    assert_eq!(v2["cores"]["8"], 20);

    let mut v = vm(0, 1);
    assert!(v.cpu_loads.contains_key(&0));
    assert_eq!(v.cpu_avg_load, Some(34));
    assert!(v.history.back().and_then(|r| r["t0"].as_f64()).is_some());

    v.command("thread-group:1");
    assert_eq!(v.monitor_mode, 2);
    assert_eq!(v.selected_threads.len(), 8);
    assert!(v.selected_threads.contains(&0) && !v.selected_threads.contains(&8));

    v.command("thread-group:2");
    assert_eq!(v.selected_threads.len(), 16);
    assert!(v.selected_threads.contains(&8) && !v.selected_threads.contains(&0));

    v.command("thread-group:3");
    assert!(v.selected_threads.is_empty());

    v.command("thread-group:0");
    assert_eq!(v.selected_threads.len(), 24);
}

#[test]
fn fan_trail_is_paired_bounded_and_breaks_at_missing_samples() {
    let mut v = vm(2, 0);
    assert_eq!(v.fan_duty(0), Some(28));
    v.data
        .insert("GetFanDataCPU", json!({"temp":66,"speed":48}));
    v.record_fans();
    assert_eq!(v.fan_history[0].back(), Some(&(66, 37.)));
    for _ in 0..24 {
        v.record_fans();
    }
    assert_eq!(v.fan_history[0].len(), 16);
    v.data
        .insert("GetFanDataCPU", json!({"temp":66,"speed":-1}));
    v.record_fans();
    assert_eq!(v.fan_duty(0), None);
    assert!(v.fan_history[0].is_empty());
    assert!(!v.fan_history[1].is_empty());
    v.change(Route(0, 1));
    assert!(v.fan_history.iter().all(|h| h.is_empty()));
}

#[test]
fn summary_gpu_is_local_and_keeps_sleep_and_sensor_data_separate() -> Result<()> {
    use slint::Model;
    let mut v = vm(0, 0);
    let gpu = view::metrics::gpu(&v, &[]);
    assert_eq!(gpu.stats.row_data(0).ok_or("cTGP")?.value, "150 W");
    assert_eq!(gpu.stats.row_data(1).ok_or("Boost")?.value, "5 W");
    v.data.insert("session", json!({"gpuState":"suspended"}));
    let cold = view::metrics::gpu(&v, &[]);
    assert!(cold.sleeping && cold.stats.row_count() == 0);
    assert!(v.command("overview-gpu").is_none());
    v.data.insert(
        "GetIGpuInfoValuesJSON",
        json!({"temp":-1,"coreFrequency":880,"powerDraw":4.3}),
    );
    let igpu = view::metrics::gpu(&v, &[71., 72.]);
    assert_eq!(igpu.title, "iGPU");
    assert_eq!(igpu.unit, "GHz");
    assert!(igpu.spark_line.is_empty() && !igpu.sleeping);
    assert_eq!(igpu.stats.row_count(), 0);
    assert!(v.command("overview-gpu").is_none());
    assert!(view::metrics::gpu(&v, &[]).sleeping);
    Ok(())
}

#[test]
fn summary_separates_live_limits_from_profile_fallback() -> Result<()> {
    use slint::Model;
    let mut v = vm(0, 0);
    v.data.insert(
        "GetActiveProfileJSON",
        json!({"odmPowerLimits":{"tdpValues":[40,60,120]}}),
    );
    v.data
        .insert("GetCpuPowerValuesJSON", json!({"pl1W":45,"pl4W":-1}));
    let cpu = view::metrics::cpu(&v, &Value::Null, &[]);
    assert_eq!(cpu.stats.row_data(0).ok_or("PL1")?.value, "45 W");
    assert_eq!(cpu.stats.row_data(1).ok_or("PL2")?.value, "—");
    assert_eq!(cpu.stats.row_data(2).ok_or("PL4")?.value, "—");
    v.data.remove("GetCpuPowerValuesJSON");
    let cpu = view::metrics::cpu(&v, &Value::Null, &[]);
    assert_eq!(cpu.stats.row_data(2).ok_or("PL4")?.value, "120 W");
    assert!(cpu.health.contains(v.t(ucc_i18n::Message::ProfileLimits)));
    Ok(())
}

#[test]
fn gpu_hub_uses_enforced_limit_and_preserves_a_dirty_profile() -> Result<()> {
    use slint::Model;
    let mut v = vm(0, 0);
    v.command("overview-gpu");
    v.command("hub:9");
    assert_eq!(v.route, Route(9, 0));
    sample(&mut v, Route(9, 0));
    let tile = view::metrics::discrete(&v);
    assert_eq!(tile.title, "dGPU");
    assert_eq!(tile.stats.row_data(2).ok_or("driver limit")?.value, "150 W");
    let ratio = view::metrics::power_ratio(v.get("GetDGpuInfoValuesJSON"));
    assert!((ratio - 18.4 / 150.).abs() < 0.0001);
    assert!(view::metrics::power_ratio(&json!({"powerDraw":18.4, "enforcedPowerLimit":-1})) < 0.);
    v.command("gpu-profile");
    assert!(v.pro && v.route == Route(1, 0) && v.editor_subtab == 0);
    v.edit("name", "Edited".into());
    v.command("hub:9");
    v.command("gpu-profile");
    assert_eq!(v.message, Some(ucc_i18n::Message::Protect));
    assert_eq!(v.draft.value("name"), "Edited");
    Ok(())
}
