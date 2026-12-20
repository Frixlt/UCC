// SPDX-License-Identifier: GPL-3.0-or-later
//! No live transport, file import or host telemetry in this suite.
use crate::{
    ipc::{self, Call, Client, Reply, Route, Update, Work},
    keyboard,
    model::{
        fan_floor, groups, hw_fan_floor, lookup_group, CurvePointOp, CurvePointPrompt, Feature, Vm,
        PUMPS,
    },
    render::{sample, Mock},
    settings::{PowerSource, Preferences, INTERVALS},
    view, Result,
};
use serde_json::{json, Value};

fn vm(hub: usize, tab: usize) -> Vm {
    let mut vm = Vm::new(Preferences::default());
    sample(&mut vm, Route(hub, tab));
    vm
}

fn job(v: &Vm, write: Option<Call>) -> Work {
    Work {
        light_mode: 0,
        route: v.route,
        full: true,
        write,
        since: 0,
        version: v.draft.revision,
    }
}

#[test]
fn dirty_fields_survive_visual_changes_search_and_late_reply() -> Result<()> {
    let mut v = vm(1, 0);
    v.edit("name", "Edited".into());
    let pending = job(
        &v,
        Some(
            v.draft
                .build_profile()
                .map(|_| Call::Text("SaveCustomProfile", "profileJson", "{}".into()))
                .ok_or("profile")?,
        ),
    );
    v.edit("name", "Игра".into());
    v.edit("pl1", "-".into());
    v.command("language");
    assert_eq!(v.route, Route(6, 0));
    assert!(v.highlight);
    for command in [
        "lang:1",
        "tab:1",
        "theme:3",
        "window:65",
        "side:70",
        "nav:1",
        "home:1",
        "search",
    ] {
        v.command(command);
    }
    assert!(v.pref.english && v.pref.rail && v.pref.modular);
    assert_eq!((v.pref.side, v.pref.window, v.pref.theme), (70, 65, 3));
    assert!(!v.pref.linked_side);
    v.edit("search", "Keyboard".into());
    assert!(!view::results(&v).is_empty());
    assert_eq!(v.poll(true), None);
    v.command("search");
    v.apply(ipc::collect(&mut Mock::default(), pending));
    v.command("hub:1");
    assert!(v.command("pick:quiet").is_none());
    assert!(v.draft.dirty.contains(&1));
    assert_eq!(v.draft.value("name"), "Игра");
    assert_eq!(v.draft.value("pl1"), "-");
    assert!(v.command("save-profile").is_none());
    Ok(())
}

#[test]
fn profile_brightness_creates_private_preset_before_reference() -> Result<()> {
    let mut v = vm(1, 0);
    v.edit("keys", "91".into());
    v.edit("display", "58".into());
    let cmd = v.command("save-profile").ok_or("save")?;
    let mut m = Mock::default();
    let response = ipc::collect(&mut m, job(&v, Some(cmd)));
    let [Call::SaveKeys(id, _, states), Call::Text("SaveCustomProfile", _, payload), ..] =
        m.calls.as_slice()
    else {
        return Err("wrong save order".into());
    };
    let p = ucc_dbus::validate_profile_json(payload)?;
    let zones: Vec<ucc_core::KeyboardBacklightState> = serde_json::from_str(states)?;
    assert_eq!(p.selected_keyboard_profile.as_ref(), Some(id));
    assert_eq!(zones.len(), 126);
    assert!(zones.iter().all(|z| z.brightness == 91));
    assert!(p.display.use_brightness && p.display.brightness == 58);
    v.apply(response);
    assert!(v.draft.dirty.is_empty());
    assert_eq!(v.draft.profile.as_ref().map(|p| &p.id), Some(&p.id));
    Ok(())
}

#[test]
fn failed_write_retains_dirty_and_does_not_retry() {
    struct Denied(usize);
    impl Client for Denied {
        fn call(&mut self, _: &Call) -> Reply {
            self.0 += 1;
            Ok(json!(false))
        }
    }
    let mut c = Denied(0);
    let mut v = vm(1, 0);
    v.edit("keys", "74".into());
    let reply = v
        .command("save-profile")
        .and_then(|cmd| cmd.checked(&mut c).err());
    assert!(reply.is_some());
    assert_eq!(c.0, 1);
    v.apply(Update {
        version: v.draft.revision,
        result: Some(Err("Denied".into())),
        ..Default::default()
    });
    assert_eq!(v.draft.value("keys"), "74");
    assert!(v.draft.dirty.contains(&1));
    assert!(Call::Read("ScanPowerDevices").checked(&mut c).is_err());
}

#[test]
fn no_forbidden_pump_code_even_at_transport_boundary() -> Result<()> {
    let mut v = vm(2, 2);
    assert!(v.command("step:1").is_none());
    v.command("point:next");
    let mut m = Mock::default();
    for (i, p) in PUMPS.iter().enumerate() {
        let cmd = v.command(&format!("pump:{i}")).ok_or("level")?;
        assert!(
            matches!(cmd, Call::Int("SetWaterCoolerPumpVoltage", _, n) if n == p.to_discrete_code() && n != 1)
        );
        cmd.checked(&mut m)?;
        v.command(&format!("step:{i}"));
        assert_eq!(v.points()[0].1, p.speed_level());
    }
    for bad in [-1, 1, 5, 12, 255] {
        assert!(Call::Int("SetWaterCoolerPumpVoltage", "voltage", bad)
            .checked(&mut m)
            .is_err());
    }
    assert_eq!(m.calls.len(), 4);
    assert!(v.command("pump:4").is_none());
    Ok(())
}

#[test]
fn safe_hw_003_and_water_duty() {
    for speed in 1..10 {
        assert_eq!(fan_floor(65, speed, false), 0);
        assert_eq!(hw_fan_floor(65, speed, false, 20, false), 20);
        assert_eq!(fan_floor(65, speed, true), speed);
    }
    for speed in 10..20 {
        assert_eq!(fan_floor(65, speed, false), 20);
        assert_eq!(fan_floor(65, speed, true), speed);
    }
    for (temp, min) in [(79, 0), (80, 80), (89, 80), (90, 100), (99, 100)] {
        assert_eq!(fan_floor(temp, 0, false), min);
    }
    let mut v = vm(2, 0);
    v.set_point(12, 1);
    assert_eq!(v.points()[12], (80, 80));
    assert!(v.points().windows(2).all(|pair| pair[0].1 <= pair[1].1));
    assert!(v.cooling_call(false).is_some());
    v.command("channel:2");
    v.set_point(4, 11);
    assert_eq!(v.points()[4].1, 11);
    assert!(v.cooling_call(false).is_some());
}

#[test]
fn missing_l2_is_not_inferred_and_fixed_cores_survive_with_numeric_cluster_order() {
    let mut v = vm(1, 1);
    let grouped = groups(v.get("GetCpuTopologyJSON"));
    let labels: Vec<&str> = grouped.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        labels,
        [
            "P · L2 0",
            "P · L2 1",
            "P · L2 2",
            "P · L2 3",
            "P · L2 4",
            "P · L2 5",
            "P · L2 6",
            "P · L2 7",
            "E · L2 8",
            "E · L2 9",
            "E · L2 10",
            "E · L2 11",
        ]
    );
    assert_eq!(
        lookup_group(&grouped, "E · L2 8").map(Vec::as_slice),
        Some([8, 9, 10, 11].as_slice())
    );
    assert_eq!(
        lookup_group(&groups(&json!([{"id":7,"type":"E"}])), "E").map(Vec::as_slice),
        Some([7].as_slice())
    );
    v.command("core:E");
    assert!(v
        .draft
        .profile
        .as_ref()
        .and_then(|p| p.cpu.enabled_cores.as_ref())
        .is_some_and(|ids| ids.len() == 17 && ids.contains(&0)));
}

#[test]
fn motion_stops_on_battery_unless_overridden_or_hidden() {
    let mut v = vm(0, 0);
    for save_battery in [false, true] {
        v.pref.motion_battery_save = save_battery;
        for mode in 0..=2 {
            v.pref.motion = mode;
            for power in [PowerSource::Unknown, PowerSource::Ac, PowerSource::Battery] {
                assert!(!v.pref.animate(power, false));
                let expected = if save_battery {
                    mode == 2 && power == PowerSource::Ac
                } else {
                    mode == 2
                };
                assert_eq!(v.pref.animate(power, true), expected);
            }
        }
    }
    v.command("motion-battery");
    assert!(!v.pref.motion_battery_save);
    let mut u = Update {
        connected: true,
        ..Default::default()
    };
    u.data
        .insert("GetPowerPolicyJSON", json!({"real_power_source":"bat"}));
    u.data.insert("fallback", json!(false));
    v.apply(u);
    assert_eq!(v.power, PowerSource::Battery);
    let mut u = Update::default();
    u.data.insert("fallback", json!(false));
    v.apply(u);
    assert_eq!(v.power, PowerSource::Ac);
}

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
fn process_scan_only_on_dgpu_and_pid_reuse_invalidates_confirmation() {
    let mut v = vm(9, 0);
    assert!(view::valid_route(Route(9, 0)));
    assert!(!view::valid_route(Route(3, 2)));
    assert!(!view::valid_route(Route(9, 1)));
    for route in [
        Route(0, 0),
        Route(1, 0),
        Route(3, 0),
        Route(3, 1),
        Route(9, 0),
        Route(7, 0),
    ] {
        v.change(route);
        let mut m = Mock::default();
        v.apply(ipc::collect(&mut m, job(&v, None)));
        assert_eq!(
            m.calls.iter().any(|c| matches!(c, Call::Session(true))),
            route == Route(9, 0)
        );
    }
    v.change(Route(9, 0));
    assert_eq!(v.poll(true), Some(2000));
    assert!(v.command("stop:2480:168").is_none());
    v.data.insert(
        "session",
        json!({"processes":[{"pid":2480,"startTime":233}]}),
    );
    assert!(v.command("confirm").is_none());
    v.command("stop:2480:233");
    assert!(matches!(
        v.command("confirm"),
        Some(Call::Terminate(2480, 233))
    ));
}

#[test]
fn bounded_ipc_and_native_endian_history() -> Result<()> {
    let mut m = Mock::default();
    let huge = "x".repeat(ucc_dbus::MAX_JSON_PAYLOAD_BYTES + 1);
    assert!(Call::Text("SaveCustomProfile", "profileJson", huge.clone())
        .checked(&mut m)
        .is_err());
    assert!(m.calls.is_empty());
    struct Oversized(String);
    impl Client for Oversized {
        fn call(&mut self, _: &Call) -> Reply {
            Ok(Value::String(self.0.clone()))
        }
    }
    assert!(Call::Read("GetProfilesJSON")
        .checked(&mut Oversized(huge))
        .is_err());
    let mut buf = vec![0];
    buf.extend(1u32.to_ne_bytes());
    buf.extend(42i64.to_ne_bytes());
    buf.extend(68.5f64.to_ne_bytes());
    assert_eq!(ipc::decode(&buf)?, json!([{"t":42,"0":68.5}]));
    assert!(ipc::decode(&buf[..buf.len() - 1]).is_err());
    Ok(())
}

#[test]
fn key_contrast_layout_device_order_and_import() {
    let mut v = vm(4, 0);
    assert!(!keyboard::dark_text([148; 3]) && keyboard::dark_text([149; 3]));
    let calibrated = keyboard::tiles(&v);
    assert!(calibrated
        .iter()
        .any(|k| k.title == "W" && k.id == "key:66"));
    v.data.insert(
        "GetKeyboardBacklightCapabilitiesJSON",
        json!({"zones":101,"ledIds":[66,44,45,46]}),
    );
    assert!(keyboard::tiles(&v)
        .iter()
        .any(|k| k.title == "W" && k.id == "key:0"));
    v.data.remove("GetSystemInfoJSON");
    let ansi = keyboard::tiles(&v);
    v.command("layout:1");
    let iso = keyboard::tiles(&v);
    assert_eq!(ansi.len() + 1, iso.len());
    assert!(iso
        .iter()
        .all(|k| k.x + k.w <= 1.00001 && k.y + k.h <= 1.00001));
    assert!(v
        .pref
        .import_qt("[General]\nlanguage=en_US\ntheme=light\nanimations=false"));
    assert!(v.pref.english && v.pref.theme == 1 && v.pref.motion == 0);
    for (i, name) in ["NVIDIA", "Wi-Fi", "Audio", "USB", "Other"]
        .iter()
        .enumerate()
    {
        assert_eq!(view::device_order(&json!({"name":name})), i);
    }
}

#[test]
fn no_speculative_calls_for_extensions() {
    let mut v = vm(5, 0);
    for (i, feature) in [
        Feature::Plugins,
        Feature::Input,
        Feature::Automation,
        Feature::Rapl,
    ]
    .into_iter()
    .enumerate()
    {
        v.change(if i == 3 { Route(1, 3) } else { Route(5, i) });
        let mut m = Mock::default();
        v.apply(ipc::collect(&mut m, job(&v, None)));
        assert!(!feature.advertised(v.get("GetCapabilitiesJSON")));
        assert!(m
            .calls
            .iter()
            .all(|c| matches!(c, Call::Read(n) if !n.to_lowercase().contains(feature.id()))));
    }
}

#[test]
fn dirty_forms_are_independent_across_subtabs() -> Result<()> {
    let mut v = vm(4, 0);
    v.command("key:66");
    v.edit("rgb0-0", "#CC4488".into());
    v.command("tab:2");
    v.edit("rgb2-0", "#AABBCC".into());
    let write = v.command("lights").ok_or("logo")?;
    v.apply(ipc::collect(&mut Mock::default(), job(&v, Some(write))));
    assert_eq!(v.draft.value("rgb2-0"), "");
    assert_eq!(v.draft.value("rgb0-0"), "#CC4488");
    assert!(v.draft.dirty.contains(&4));
    v.command("language");
    v.command("hub:4");
    assert_eq!(v.route, Route(4, 2));
    v.command("tab:0");
    assert!(v.draft.zones.contains(&66));
    assert!(matches!(
        v.command("lights"),
        Some(Call::Text("SetKeyboardBacklightStatesJSON", _, _))
    ));
    Ok(())
}

#[test]
fn profile_validation_and_charge_options_come_from_service() {
    let mut v = vm(3, 0);
    assert!(v.command("priority:unavailable").is_none());
    assert!(matches!(
        v.command("charging-profile:balanced"),
        Some(Call::Text("SetChargingProfile", _, _))
    ));
    assert!(v.command("charge:from:71").is_none());
    assert!(matches!(
        v.command("charge:to:80"),
        Some(Call::Int("SetChargeEndThreshold", _, 80))
    ));
    v.command("policy:ac:governor");
    assert!(v.draft.dirty.contains(&3));
    let before = v.draft.policy.clone();
    v.command("language");
    v.command("theme:1");
    sample(&mut v, Route(3, 0));
    assert_eq!(v.draft.policy, before);
}

#[test]
fn pump_curve_uses_orthogonal_steps_and_no_diagonal_lines() {
    let points = vec![(20, 0), (40, 1), (55, 2), (70, 3), (100, 3)];
    let path = view::stepped_pump_path(&points);
    assert!(path.starts_with("M0.0 138.0H"));
    assert!(path.contains('V'));
    assert!(!path.contains('L'));
}

#[test]
fn every_requested_wire_name_exists_on_both_dbus_interfaces() {
    let proxy = include_str!("../../ucc-dbus/src/proxy.rs");
    let mut methods = std::collections::BTreeSet::new();
    for file in [
        include_str!("ipc/linux.rs"),
        include_str!("ipc/mod.rs"),
        include_str!("ipc/protocol.rs"),
        include_str!("ipc/telemetry.rs"),
        include_str!("ipc/windows.rs"),
        include_str!("model/curve_points.rs"),
        include_str!("model/curves.rs"),
        include_str!("model/draft.rs"),
        include_str!("model/mod.rs"),
        include_str!("model/profiles.rs"),
        include_str!("model/state.rs"),
        include_str!("model/telemetry.rs"),
        include_str!("actions/cooling.rs"),
        include_str!("actions/io.rs"),
        include_str!("actions/mod.rs"),
        include_str!("actions/navigation.rs"),
        include_str!("actions/peripherals.rs"),
        include_str!("actions/power_dgpu.rs"),
        include_str!("actions/profiles.rs"),
        include_str!("keyboard/controls.rs"),
        include_str!("keyboard/geometry.rs"),
        include_str!("keyboard/mod.rs"),
    ] {
        for token in file.split('"').skip(1).step_by(2) {
            if token.chars().all(|c| c.is_ascii_alphanumeric())
                && [
                    "Get", "Set", "Is", "Scan", "Uccd", "Has", "Enable", "Apply", "Revert",
                    "Update", "Save", "Turn",
                ]
                .iter()
                .any(|p| token.starts_with(p))
            {
                methods.insert(token);
                assert_eq!(
                    proxy.matches(&format!("name = \"{token}\"")).count(),
                    2,
                    "{token}"
                );
            }
        }
    }
    assert!(methods.len() >= 70);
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
fn pump_thresholds_and_levels_move_independently() {
    let mut v = vm(2, 2);
    assert_eq!(v.curve_temperature(), Some(63));
    v.data.insert("GetFanDataGPU1", json!({"temp":76}));
    assert_eq!(v.curve_temperature(), Some(76));
    v.data.insert("GetFanDataGPU1", json!({"temp":-1}));
    v.data.remove("GetFanDataCPU");
    assert_eq!(v.curve_temperature(), None);
    let original = v.points();
    v.edit_curve(4, true, 1., 0.);
    assert_eq!(v.points()[4], (original[5].0 - 1, original[4].1));
    assert_eq!(v.points()[5], original[5]);
    v.edit_curve(4, false, 0., 0.66);
    assert_eq!(v.points()[4], (original[5].0 - 1, 2));
    assert!(v.draft.dirty.contains(&2));
    let after = v.points();
    v.online = false;
    v.edit_curve(4, true, 0., 1.);
    assert_eq!(v.points(), after);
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
fn color_wheel_swatches_and_calibrated_layout() {
    let [r, g, b] = crate::color_wheel::hsv_to_rgb(168.0, 0.57, 0.93);
    let (h, s, val) = crate::color_wheel::rgb_to_hsv(r, g, b);
    assert!((h - 168.0).abs() < 4.0 && s > 0.5 && val > 0.85);
    assert!(crate::color_wheel::pick_at(0.7, 0.3, 0.9).is_some());
    let wheel_sz = crate::color_wheel::wheel_image(1.0).size();
    assert_eq!((wheel_sz.width, wheel_sz.height), (168, 168));

    let mut v = vm(4, 0);
    v.command("toggle-wheel");
    assert!(v.color_wheel_open);
    v.command("wheel-pick:0.75:0.4");
    assert!(v.draft.dirty.contains(&4));
    v.command("save-swatch");
    let count_after_save = v.pref.custom_colors.len();
    assert_eq!(count_after_save, 1);
    let saved = v.pref.custom_colors[0].clone();
    v.command("save-swatch");
    assert_eq!(v.pref.custom_colors.len(), 1);
    v.command(&format!("remove-swatch:{saved}"));
    assert!(v.message.is_none());
    assert!(v.pref.custom_colors.is_empty());

    // Calibrated laptop keeps MECHREVO YAOSHI · 101 layout even when pref.iso is true
    v.command("layout:1");
    let tiles = keyboard::tiles(&v);
    assert_eq!(tiles.len(), 101);
    assert!(tiles.iter().any(|k| k.title == "Fn"));
    assert!(tiles
        .iter()
        .all(|k| k.x + k.w <= 1.00001 && k.y + k.h <= 1.00001));
}

#[test]
fn curve_clamp_undo_redo_and_explicit_dropdown_actions() {
    let mut v = vm(2, 0);
    if let Some(fans) = v.draft.fans.as_mut() {
        fans.table_cpu[0].temp = 10;
    }
    let first = v.points()[0].1;
    // Nothing is pre-focused on curve open; point:inc requires selecting a point first.
    assert_eq!(v.curve_selected, None);
    assert!(v.command("point:inc").is_none());
    assert_eq!(v.points()[0].1, first);
    v.command("point:next");
    assert_eq!(v.curve_selected, Some(0));
    v.command("point:inc");
    assert!(v.message.is_none());
    let second = v.points()[0].1;
    assert_eq!(second, if first == 0 { 20 } else { first + 1 });
    v.command("curve-undo");
    assert!(v.message.is_none());
    assert_eq!(v.points()[0].1, first);
    v.command("curve-redo");
    assert!(v.message.is_none());
    assert_eq!(v.points()[0].1, second);

    let mut v1 = vm(1, 0);
    v1.command("set-profile-gov:powersave");
    assert!(v1.message.is_none());
    v1.command("set-profile-epp:balance_performance");
    assert!(v1.message.is_none());
    // Selecting the two already-saved values is a no-op.
    assert!(!v1.draft.dirty.contains(&1));
    v1.command("set-profile-gov:performance");
    assert!(v1.message.is_none());
    v1.command("set-policy:ac:governor:powersave");
    assert!(v1.message.is_none());
    v1.command("set-device:0:ac:auto");
    assert!(v1.message.is_none());
    assert!(v1.draft.dirty.contains(&1) && v1.draft.dirty.contains(&3));
    v1.command("discard-policy");
    assert!(v1.message.is_none());
    assert!(!v1.draft.dirty.contains(&3));
    v1.change(Route(3, 0));
    v1.command("jump-policy");
    assert_eq!(v1.route, Route(1, 0));
    assert_eq!(v1.editor_subtab, 1);

    // Compact monitor tooltip ranks > 8 series to avg + top 5 + overflow row
    use slint::Model;
    let avg = ucc_ui::TimeSeriesItem {
        samples: std::rc::Rc::new(slint::VecModel::from(vec![ucc_ui::ChartSample {
            offset_ms: 0,
            value: 20.0,
        }]))
        .into(),
        scale_max: 100.0,
        id: 10,
        label: "CPU avg".into(),
        value: "20%".into(),
        unit: "%".into(),
        color_kind: 0,
        path: Default::default(),
        dashed: false,
    };
    let mut list = vec![avg];
    for i in 0..12 {
        list.push(ucc_ui::TimeSeriesItem {
            samples: std::rc::Rc::new(slint::VecModel::from(vec![ucc_ui::ChartSample {
                offset_ms: 0,
                value: (i * 5) as f32,
            }]))
            .into(),
            scale_max: 100.0,
            id: 100 + i,
            label: format!("C{i:02}").into(),
            value: "".into(),
            unit: "%".into(),
            color_kind: 1,
            path: Default::default(),
            dashed: false,
        });
    }
    let rows = view::tip_rows(
        std::rc::Rc::new(slint::VecModel::from(list)).into(),
        0,
        "below".into(),
    );
    assert_eq!(rows.row_count(), 7);
    assert_eq!(rows.row_data(0).map(|r| r.label), Some("CPU avg".into()));
    assert_eq!(rows.row_data(0).map(|r| r.value), Some("20%".into()));
    assert_eq!(rows.row_data(1).map(|r| r.label), Some("C11".into()));
    assert_eq!(rows.row_data(6).map(|r| r.label), Some("+7 · below".into()));
}

#[test]
fn hardware_limits_ctgp_wheel_snap_dashboard_and_hsv_popover() -> Result<()> {
    // Hardware CPU limits from ODMPowerLimitsJSON & cTGP offset
    let mut v = vm(1, 0);
    assert_eq!(v.hw_power_limits(), [210, 210, 420]);
    v.command("toggle-pl");
    v.command("pl-slider:2:490");
    assert_eq!(v.draft.value("pl2"), "420");
    assert_eq!(v.gpu_ctgp_range(), Some((125, 75, 175)));
    v.command("toggle-ctgp");
    v.command("ctgp-slider:145");
    assert_eq!(v.draft.value("ctgp"), "20");
    let built = v.draft.build_profile().ok_or("built")?;
    assert_eq!(built.nvidia_ctgp_offset, Some(20));

    // Wheel step ±1% vs Ctrl ±5% directional snapping + Ctrl drag
    let mut vc = vm(2, 0);
    vc.edit_curve(4, false, 0.0, 0.56);
    assert_eq!(vc.points()[4].1, 56);
    vc.command("curve-wheel:4:1:1");
    assert_eq!(vc.points()[4].1, 60);
    vc.command("curve-wheel:4:1:1");
    assert_eq!(vc.points()[4].1, 65);
    vc.command("curve-wheel:4:-1:0");
    assert_eq!(vc.points()[4].1, 64);
    vc.command("curve-wheel:4:-1:1");
    assert_eq!(vc.points()[4].1, 60);
    vc.ctrl_held = true;
    vc.edit_curve(4, false, 0.0, 0.62);
    assert_eq!(vc.points()[4].1, 65);

    // Inheritance create + built-in delete & restore
    let mut vp_create = vm(1, 0);
    vp_create.edit("new-profile-name", "Inherited Custom".into());
    vp_create.command("set-profile-base:quiet");
    let create_cmd = vp_create.command("create-profile");
    assert!(matches!(
        create_cmd,
        Some(Call::Profile {
            method: "SaveCustomProfile",
            ..
        })
    ));
    vp_create.command("pick:office");
    assert!(vp_create.command("delete-profile").is_none()); // asks confirmation first
    assert!(vp_create
        .confirm_removal
        .as_ref()
        .is_some_and(|r| r.id == "office" && r.builtin));
    assert!(vp_create.pref.hidden_builtin_profiles.is_empty());
    assert!(vp_create.command("confirm").is_none()); // hides built-in locally and arms undo
    assert!(vp_create
        .pref
        .hidden_builtin_profiles
        .contains(&"office".to_string()));
    assert!(vp_create.command("undo-removal").is_none());
    assert!(vp_create.pref.hidden_builtin_profiles.is_empty());
    vp_create.command("pick:office");
    vp_create.command("delete-profile");
    vp_create.command("confirm");
    assert!(vp_create
        .pref
        .hidden_builtin_profiles
        .contains(&"office".to_string()));
    vp_create.command("restore-builtin-profiles");
    assert!(vp_create.pref.hidden_builtin_profiles.is_empty());

    // Home dashboard toggle, reorder & reset
    let mut vh = vm(0, 0);
    assert_eq!(
        vh.pref.home_modules,
        crate::settings::default_home_modules()
    );
    vh.command("home-toggle:3");
    assert!(vh.pref.home_modules[3]);
    vh.command("home-move:1:up");
    assert_eq!(vh.pref.home_order[0], 1);
    vh.command("home-reset");
    assert_eq!(vh.pref.home_order, crate::settings::default_home_order());
    assert_eq!(
        vh.pref.home_modules,
        crate::settings::default_home_modules()
    );

    // HSV SV + Hue bar preserve hue across black/white
    let mut vp = vm(4, 0);
    vp.command("hue-pick:0.5");
    let saved_hue = vp.picker_hue;
    assert!((saved_hue - 180.0).abs() < 2.0);
    vp.command("sv-pick:0.0:1.0");
    assert_eq!(keyboard::current(&vp).0, "#000000");
    assert!((vp.picker_hue - 180.0).abs() < 2.0);

    // Theme Auto cycle: Dark -> Light -> Auto -> Dark
    let mut vt = vm(6, 0);
    assert!(!vt.pref.theme_auto && vt.pref.theme == 0);
    vt.command("theme-toggle");
    assert!(!vt.pref.theme_auto && vt.pref.theme == 1);
    vt.command("theme-toggle");
    assert!(vt.pref.theme_auto);
    vt.system_dark = false;
    assert_eq!(vt.pref.effective_theme(vt.system_dark), 1);
    vt.command("theme-toggle");
    assert!(!vt.pref.theme_auto && vt.pref.theme == 0);
    vt.command("theme:4");
    assert!(vt.pref.theme_auto);

    // Renderer selection matrix: CPU / Prefer iGPU / dGPU / battery eco
    assert_eq!(
        crate::settings::resolve_renderer(1, true, false, true, true),
        ("femtovg", "iGPU")
    );
    assert_eq!(
        crate::settings::resolve_renderer(1, true, false, false, true),
        ("software", "CPU")
    );
    assert_eq!(
        crate::settings::resolve_renderer(2, true, true, true, true),
        ("femtovg", "iGPU")
    );
    assert_eq!(
        crate::settings::resolve_renderer(2, false, true, true, true),
        ("femtovg", "dGPU")
    );
    assert_eq!(
        crate::settings::resolve_renderer(2, false, false, true, false),
        ("software", "CPU")
    );

    // Auto-switching dropdown dispatch (SetStateMap with empty or profile id)
    let mut va = vm(1, 2);
    assert!(matches!(
        va.command("state:bat:office"),
        Some(Call::Pair("SetStateMap", k, v)) if k == "bat" && v == "office"
    ));
    assert!(matches!(
        va.command("state:bat:"),
        Some(Call::Pair("SetStateMap", k, v)) if k == "bat" && v.is_empty()
    ));

    // About Cargo.lock package inventory & search filter + Markdown doc parser
    let (total, filtered) = crate::about_docs::packages("slint");
    assert!(total > 20 && !filtered.is_empty());
    assert!(!crate::about_docs::license_docs().is_empty());
    assert!(!crate::about_docs::credit_docs().is_empty());
    let md_blocks = crate::about_docs::open_doc_blocks("third_party");
    assert!(md_blocks.iter().any(|b| b.kind == 1));
    assert!(md_blocks.iter().any(|b| b.kind == 2));
    assert!(md_blocks.iter().any(|b| b.kind == 4));
    assert!(md_blocks.iter().any(|b| b.kind == 7));
    assert!(md_blocks.iter().any(|b| b.kind == 8));
    assert!(md_blocks
        .iter()
        .all(|b| !b.text.contains("**") && !b.text.contains("](")));

    // Jump to Profiles Catalog ignores previously remembered tab (e.g. tab 2 Auto switching)
    let mut vj = vm(1, 2);
    vj.command("jump:0:0");
    assert_eq!(vj.route, Route(0, 0));
    vj.command("jump:1:0");
    assert_eq!(vj.route, Route(1, 0));
    Ok(())
}

#[test]
fn cooling_catalog_hides_ids_and_deletes_only_custom_entries() -> Result<()> {
    let mut v = vm(2, 1);
    v.data.insert(
        "GetFanProfileNames",
        json!([
            {"id":"fan-quiet","name":"Quiet [Built-in]"},
            {"id":"fan-balanced","name":"Balanced [Built-in]"}
        ]),
    );
    v.data.insert(
        "GetCustomFanProfilesJSON",
        json!([{"id":"user-1","name":"Mine"}]),
    );
    v.command("set-fan-base:Quiet [Built-in]");
    assert!(v.command("delete-fan:fan-quiet").is_none());
    assert!(v
        .confirm_removal
        .as_ref()
        .is_some_and(|r| r.id == "fan-quiet" && r.builtin));
    assert!(v.command("confirm").is_none());
    assert_eq!(v.visible_builtins().count(), 1);
    assert_eq!(v.fan_base().ok_or("missing base")?["id"], "fan-quiet");
    assert_eq!(v.fan_catalog().count(), 2);
    assert!(v.command("undo-removal").is_none());
    assert_eq!(v.visible_builtins().count(), 2);
    assert!(v.command("delete-fan:user-1").is_none());
    assert!(v
        .confirm_removal
        .as_ref()
        .is_some_and(|r| r.id == "user-1" && !r.builtin));
    let req = v.command("confirm").ok_or("missing delete")?;
    assert!(matches!(
        &req,
        Call::Catalog { item, restore: false } if item.id == "user-1" && !item.builtin
    ));
    assert_eq!(v.fan_catalog().count(), 3);
    struct CatalogMock {
        inner: Mock,
        custom_fans: Value,
    }
    impl Client for CatalogMock {
        fn call(&mut self, c: &Call) -> Reply {
            if matches!(c, Call::Read("GetCustomFanProfilesJSON")) {
                return Ok(self.custom_fans.clone());
            }
            self.inner.call(c)
        }
    }
    let mut mock_del = CatalogMock {
        inner: Mock::default(),
        custom_fans: json!([{"id":"user-1","name":"Mine"}]),
    };
    let mut reply = ipc::collect(&mut mock_del, job(&v, Some(req)));
    reply
        .data
        .insert("GetFanProfileNames", v.get("GetFanProfileNames").clone());
    reply.data.insert("GetCustomFanProfilesJSON", json!([]));
    v.apply(reply);
    assert_eq!(v.fan_catalog().count(), 2);
    assert!(v.undo_removal.as_ref().is_some_and(|r| r.id == "user-1"));
    let undo_req = v.command("undo-removal").ok_or("missing undo")?;
    assert!(matches!(
        &undo_req,
        Call::Catalog { item, restore: true } if item.id == "user-1" && !item.builtin
    ));
    assert!(v.command("delete-fan:missing").is_none());
    assert!(v.pref.hidden_builtin_fan_profiles.is_empty());
    assert_ne!(
        view::builtin_preset_curves("Quiet [Built-in]"),
        view::builtin_preset_curves("Balanced")
    );
    Ok(())
}

#[test]
fn pending_rows_show_differences_and_reset_the_right_light() -> Result<()> {
    let mut v = vm(4, 0);
    v.command("key:1");
    v.command("key:4");
    v.command("brightness-slider:224");
    let rows = crate::changes::pending(&v);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].detail.contains("150 → 224"));
    assert!(!rows[0].detail.contains('#'));
    let Some(Call::Text(_, _, data)) = keyboard::write(&v) else {
        return Err("missing LED write".into());
    };
    let applied: Value = serde_json::from_str(&data)?;
    for idx in [1, 4] {
        assert_eq!(applied[idx]["brightness"], 224);
        assert_eq!(
            applied[idx]["red"],
            v.get("GetKeyboardBacklightStatesJSON")[idx]["red"]
        );
    }
    v.change(Route(4, 2));
    v.command("swatch:#318272");
    v.change(Route(0, 0));
    let rows = crate::changes::pending(&v);
    assert_eq!(rows.len(), 2);
    assert!(rows[1].detail.contains("#62E4BE → #318272"));
    v.command(&rows[1].jump_cmd);
    assert_eq!(v.route, Route(4, 2));
    v.command(&rows[0].discard_cmd);
    assert_eq!(crate::changes::pending(&v).len(), 1);
    v.command("discard-all");
    assert!(crate::changes::pending(&v).is_empty());
    assert!(v.draft.value("rgb2-0").is_empty());
    Ok(())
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
fn change_descriptions_follow_edits_and_undo() {
    let mut v = vm(1, 0);
    v.edit("display", "80".into());
    assert!(crate::changes::pending(&v)[0].detail.contains("65 → 80"));
    let mut v = vm(2, 0);
    v.curve_selected = Some(0);
    v.command("point:inc");
    assert!(crate::changes::pending(&v)[0].detail.contains("0% → 20%"));
    v.command("curve-undo");
    assert!(crate::changes::pending(&v).is_empty());
    let mut v = vm(3, 0);
    v.command("set-device:0:ac:auto");
    assert!(crate::changes::pending(&v)[0]
        .detail
        .contains("NVIDIA RTX 5080 AC on → auto"));
}

#[test]
fn forecast_single_drag_undo_fan_id_labels_and_safe_floor_drag() {
    use std::collections::VecDeque;

    // 1. Forecast moves horizontally along rising/falling temp trend onto curve target, vertical when flat.
    let v = vm(2, 0);
    let pts = v.points();
    let mut rising = VecDeque::new();
    for t in [50, 52, 54, 56, 58, 60] {
        rising.push_back((t, 30.));
    }
    let proj_rise = crate::forecast::project(&pts, false, 20, true, &rising, (60., 30.));
    let end_rise = *proj_rise.last().unwrap();
    assert!(end_rise.0 > 60.);
    assert!(
        (end_rise.1 - crate::forecast::target(&pts, end_rise.0, false, 20, true)).abs() < 1.0,
        "forecast must converge onto target curve: {end_rise:?}"
    );
    let flat: VecDeque<(i32, f32)> = [(55, 30.), (55, 32.), (55, 34.)].into();
    let proj_flat = crate::forecast::project(&pts, false, 20, true, &flat, (55., 34.));
    assert!((proj_flat.last().unwrap().0 - 55.).abs() < 0.01);

    // 2. Single pointer drag produces ONE undo entry; Ctrl+Z undoes whole drag, Ctrl+Y redoes it.
    let mut vd = vm(2, 0);
    let initial = vd.points();
    vd.command("curve-begin");
    vd.edit_curve(6, false, 0.0, 0.45);
    vd.edit_curve(6, false, 0.0, 0.60);
    vd.edit_curve(6, false, 0.0, 0.72);
    vd.command("curve-end");
    assert_eq!(vd.curve_undo.len(), 1);
    assert_ne!(vd.points(), initial);
    vd.command("curve-undo");
    assert_eq!(vd.points(), initial);
    vd.command("curve-redo");
    assert_eq!(vd.points()[6].1, 72);

    // 5. Raw custom fan profile IDs resolve to human-readable catalog names.
    let mut vf = vm(2, 0);
    vf.data.insert(
        "GetCustomFanProfilesJSON",
        json!([{"id":"frixit-tcc-l287pgdbmxpmks8k","name":"type c (TCC Balanced)","json":{}}]),
    );
    assert_eq!(
        vf.fan_label("frixit-tcc-l287pgdbmxpmks8k"),
        "type c (TCC Balanced)"
    );
    let custom_entry = vf.fan_entry("frixit-tcc-l287pgdbmxpmks8k").unwrap();
    assert!(vf.fan_same(custom_entry, "frixit-tcc-l287pgdbmxpmks8k"));
    assert!(vf.fan_same(custom_entry, "type c (TCC Balanced)"));

    // 6. Dragging 80 °C knot to the bottom clamps it at 80% without pulling lower points down.
    let mut vs = vm(2, 0);
    let before = vs.points();
    let idx80 = before.iter().position(|(t, _)| *t == 80).unwrap();
    vs.edit_curve(idx80 as i32, false, 0.0, 0.0);
    let after = vs.points();
    assert_eq!(after[idx80].1, 80);
    assert_eq!(after[idx80 - 1].1, before[idx80 - 1].1);
    assert_eq!(after[idx80 - 2].1, before[idx80 - 2].1);
}

#[test]
fn curve_point_add_confirm_cancel_and_undo() -> Result<()> {
    let mut v = vm(2, 0);
    let initial = v.points();
    // 62°C sits cleanly between 60°C and 65°C in the Balanced curve.
    let frac62 = (62.0 - 20.0) / 80.0;
    assert!(v
        .command(&format!("curve-add-prompt:{frac62}:100:200:800:300"))
        .is_none());
    assert!(matches!(
        v.curve_prompt.map(|p| p.op),
        Some(CurvePointOp::Add { temp: 62, .. })
    ));
    assert_eq!(v.points().len(), initial.len());

    // Cancelling leaves points unchanged.
    assert!(v.command("curve-prompt-cancel").is_none());
    assert!(v.curve_prompt.is_none());
    assert_eq!(v.points(), initial);

    // Re-open and confirm insertion.
    assert!(v.prompt_add_curve_point(frac62, 100.0, 200.0, 800.0, 300.0));
    let expected_speed = match v.curve_prompt.map(|p| p.op) {
        Some(CurvePointOp::Add { speed, .. }) => speed,
        other => return Err(format!("unexpected prompt state: {other:?}").into()),
    };
    assert!(v.command("curve-prompt-confirm").is_none());
    assert!(v.curve_prompt.is_none());
    let added = v.points();
    assert_eq!(added.len(), initial.len() + 1);
    let pos = added
        .iter()
        .position(|&(t, _)| t == 62)
        .ok_or("missing inserted 62°C point")?;
    assert_eq!(added[pos].1, expected_speed);
    assert_eq!(added[pos].1, fan_floor(62, added[pos].1, false));
    assert_eq!(v.curve_selected, Some(pos));
    assert!(v.draft.dirty.contains(&2));
    let fan = v.draft.fans.as_ref().ok_or("missing fan draft")?;
    ucc_core::FanCurve::validate_slice(&fan.table_cpu)?;

    // Duplicate temperature (62°C already present) is rejected.
    assert!(!v.prompt_add_curve_point(frac62, 100.0, 200.0, 800.0, 300.0));
    assert!(v.curve_prompt.is_none());

    // Undo / redo restores exact point count and curve.
    assert!(v.command("curve-undo").is_none());
    assert_eq!(v.points(), initial);
    assert!(v.command("curve-redo").is_none());
    assert_eq!(v.points(), added);

    // Clicking curve-line-hit hits the line between knots, not on knots themselves.
    let knots = [
        ucc_ui::CurveKnot {
            x: 0.0,
            y: 138.0 / 140.0,
            selected: false,
        },
        ucc_ui::CurveKnot {
            x: 0.5,
            y: (138.0 - 134.0 * 0.5) / 140.0,
            selected: false,
        },
        ucc_ui::CurveKnot {
            x: 1.0,
            y: 4.0 / 140.0,
            selected: false,
        },
    ];
    let knots_rc: slint::ModelRc<ucc_ui::CurveKnot> =
        std::rc::Rc::new(slint::VecModel::from(knots.to_vec())).into();
    // Midpoint between 60°C (0.5) and 100°C (1.0) -> x=0.75 (80°C), halfway in y
    let mid_y = ((138.0 - 134.0 * 0.5) / 140.0 + 4.0 / 140.0) * 0.5;
    assert!(view::curve_line_hit(
        knots_rc.clone(),
        false,
        true,
        0.75,
        mid_y,
        800.0,
        300.0
    ));
    // Directly on knot 1 (x=0.5) -> false (handled by knot drag/right-click)
    assert!(!view::curve_line_hit(
        knots_rc,
        false,
        true,
        0.5,
        (138.0 - 134.0 * 0.5) / 140.0,
        800.0,
        300.0,
    ));
    Ok(())
}

#[test]
fn curve_point_delete_confirm_cancel_min_guard_and_undo() -> Result<()> {
    let mut v = vm(2, 0);
    let initial = v.points();
    let idx = 5;
    let (target_t, target_s) = initial[idx];

    // Right-click knot -> shows Delete prompt without modifying curve.
    assert!(v
        .command(&format!("curve-del-prompt:{idx}:350:420"))
        .is_none());
    assert_eq!(v.curve_selected, Some(idx));
    assert!(matches!(
        v.curve_prompt.map(|p| p.op),
        Some(CurvePointOp::Delete {
            index,
            temp,
            speed,
        }) if index == idx && temp == target_t && speed == target_s
    ));
    assert_eq!(v.points(), initial);

    // Generic cancel (backdrop/Escape) closes prompt without deleting.
    assert!(v.command("cancel").is_none());
    assert!(v.curve_prompt.is_none());
    assert_eq!(v.points(), initial);

    // Re-open and confirm deletion.
    assert!(v.prompt_delete_curve_point(idx, 350.0, 420.0));
    assert!(v.command("curve-prompt-confirm").is_none());
    assert!(v.curve_prompt.is_none());
    let deleted = v.points();
    assert_eq!(deleted.len(), initial.len() - 1);
    assert!(!deleted.iter().any(|&(t, _)| t == target_t));
    assert!(v.draft.dirty.contains(&2));

    // Undo restores the deleted point cleanly.
    assert!(v.command("curve-undo").is_none());
    assert_eq!(v.points(), initial);

    // Delete down to 2 points; further deletion is refused.
    while v.points().len() > 2 {
        let len = v.points().len();
        assert!(v.prompt_delete_curve_point(len - 2, 300.0, 300.0));
        assert!(v.confirm_curve_point());
    }
    assert_eq!(v.points().len(), 2);
    assert!(!v.prompt_delete_curve_point(0, 100.0, 300.0));
    assert!(v.curve_prompt.is_none());
    Ok(())
}

#[test]
fn curve_point_add_and_delete_on_pump_curve() -> Result<()> {
    let mut v = vm(2, 2);
    assert_eq!(v.channel, 3);
    let initial = v.points();
    // Choose a temperature missing from the pump curve.
    let missing_t = (25..=95)
        .find(|t| !initial.iter().any(|&(pt, _)| pt == *t))
        .ok_or("no free pump temperature")?;
    let frac = (missing_t as f32 - 20.0) / 80.0;
    assert!(v.prompt_add_curve_point(frac, 100.0, 200.0, 800.0, 250.0));
    assert!(matches!(
        v.curve_prompt.map(|p| p.op),
        Some(CurvePointOp::Add { temp, .. }) if temp == missing_t
    ));
    assert!(v.confirm_curve_point());
    let after_add = v.points();
    assert_eq!(after_add.len(), initial.len() + 1);
    let fan = v.draft.fans.as_ref().ok_or("missing fan draft")?;
    ucc_core::PumpPoint::validate_slice(&fan.table_pump)?;

    // Delete that newly added point, then undo.
    let del_idx = after_add
        .iter()
        .position(|&(t, _)| t == missing_t)
        .ok_or("missing added pump point")?;
    assert!(v.prompt_delete_curve_point(del_idx, 300.0, 350.0));
    assert!(v.confirm_curve_point());
    assert_eq!(v.points(), initial);
    assert!(v.undo_curve());
    assert_eq!(v.points(), after_add);

    // Minimum 1 point guard on pump curve.
    while v.points().len() > 1 {
        assert!(v.prompt_delete_curve_point(0, 100.0, 200.0));
        assert!(v.confirm_curve_point());
    }
    assert_eq!(v.points().len(), 1);
    assert!(!v.prompt_delete_curve_point(0, 100.0, 200.0));
    assert!(v.curve_prompt.is_none());
    Ok(())
}

#[test]
fn curve_add_on_legacy_sub_min_segment_stays_on_line_and_applies() -> Result<()> {
    let mut v = vm(2, 0);
    let fans = v.draft.fans.as_mut().ok_or("missing fan draft")?;
    fans.table_cpu = [
        (0, 10),
        (40, 10),
        (50, 20),
        (60, 30),
        (70, 50),
        (80, 80),
        (85, 100),
        (100, 100),
    ]
    .into_iter()
    .map(|(t, s)| ucc_core::FanPoint::new(t, s))
    .collect();
    assert_eq!(v.fans_min_speed(), 20);

    // Clicking at 45 °C on the (40°->10%, 50°->20%) segment proposes 15% right on the line.
    let frac45 = (45.0 - 20.0) / 80.0;
    assert!(v.prompt_add_curve_point(frac45, 100.0, 200.0, 800.0, 300.0));
    assert_eq!(
        v.curve_prompt.map(|p| p.op),
        Some(CurvePointOp::Add {
            temp: 45,
            speed: 15,
        })
    );
    assert!(v.confirm_curve_point());
    let fan = v.draft.fans.as_ref().ok_or("missing fan draft")?;
    ucc_core::FanCurve::validate_slice(&fan.table_cpu)?;
    assert_eq!(v.points()[2], (45, 15));

    // Profiles containing legacy <min_speed points can still be temporarily applied.
    assert!(v.cooling_call(false).is_some());
    Ok(())
}

#[test]
fn curve_zero_min_speed_unlocks_full_range_and_linear_ramp() -> Result<()> {
    let mut v = vm(2, 0);
    let mut sys = v.get("GetSystemInfoJSON").clone();
    sys["fansMinSpeed"] = json!(0);
    v.data.insert("GetSystemInfoJSON", sys);
    assert_eq!(v.fans_min_speed(), 0);

    let fans = v.draft.fans.as_mut().ok_or("missing fan draft")?;
    fans.table_cpu = [(20, 0), (40, 0), (60, 20), (75, 50), (80, 80), (90, 100)]
        .into_iter()
        .map(|(t, s)| ucc_core::FanPoint::new(t, s))
        .collect();

    // Stepping up from 0% increments cleanly by 1% instead of jumping to 20%.
    v.curve_selected = Some(0);
    v.command("point:inc");
    assert_eq!(v.points()[0].1, 1);
    v.wheel_curve(0, 1, false);
    assert_eq!(v.points()[0].1, 2);
    v.wheel_curve(0, -1, false);
    assert_eq!(v.points()[0].1, 1);
    v.wheel_curve(0, -1, false);
    assert_eq!(v.points()[0].1, 0);
    v.set_point(1, 0);
    assert_eq!(v.points()[1].1, 0);

    // Adding a point between (40°, 0%) and (60°, 20%) at 50° follows the continuous ramp -> 10%.
    let frac50 = (50.0 - 20.0) / 80.0;
    assert!(v.prompt_add_curve_point(frac50, 100.0, 200.0, 800.0, 300.0));
    assert_eq!(
        v.curve_prompt.map(|p| p.op),
        Some(CurvePointOp::Add {
            temp: 50,
            speed: 10,
        })
    );
    assert!(v.confirm_curve_point());
    assert_eq!(v.points()[2], (50, 10));

    // SAFE-HW-003 remains strictly enforced at >=80°C and >=90°C.
    let idx80 = v.points().iter().position(|&(t, _)| t == 80).unwrap();
    v.set_point(idx80, 5);
    assert_eq!(v.points()[idx80].1, 80);
    let idx90 = v.points().iter().position(|&(t, _)| t == 90).unwrap();
    v.set_point(idx90, 10);
    assert_eq!(v.points()[idx90].1, 100);
    Ok(())
}

#[test]
fn about_build_commit_is_hidden_only_on_official_main_releases() {
    assert_eq!(
        view::format_build_commit(true, "phase3/v1.2.0", None, "830ad326", false),
        ""
    );
    assert_eq!(
        view::format_build_commit(false, "main", Some("v1.2.0"), "830ad326", false),
        ""
    );
    assert_eq!(
        view::format_build_commit(false, "main", Some("v1.2.0"), "830ad326", true),
        "830ad326-dirty"
    );
    assert_eq!(
        view::format_build_commit(false, "main", None, "830ad326", false),
        "830ad326"
    );
    assert_eq!(
        view::format_build_commit(false, "phase3/v1.2.0", None, "830ad326", false),
        "830ad326"
    );
    assert_eq!(
        view::format_build_commit(false, "phase3/v1.2.0", None, "", true),
        ""
    );
}

#[test]
fn curve_selection_clears_on_route_profile_and_channel_switch() {
    let mut v = vm(2, 0);
    assert_eq!(v.curve_selected, None);

    // Wheel without an explicit point hover or selection does nothing.
    let before = v.points();
    v.wheel_curve(-1, 1, false);
    assert_eq!(v.points(), before);
    assert_eq!(v.curve_selected, None);

    // Explicitly stepping selects index 0 (next) or last (prev).
    v.command("point:next");
    assert_eq!(v.curve_selected, Some(0));

    // Switching channels clears curve focus.
    v.command("channel:1");
    assert_eq!(v.curve_selected, None);

    // Hovering a specific knot selects it cleanly, then switching tabs/routes clears focus.
    v.set_point(2, v.points()[2].1);
    assert_eq!(v.curve_selected, Some(2));
    v.change(Route(1, 0));
    assert_eq!(v.curve_selected, None);
    v.change(Route(2, 0));
    assert_eq!(v.curve_selected, None);

    // Selecting a knot and rolling back / reloading profile clears curve focus too.
    v.command("point:next");
    assert_eq!(v.curve_selected, Some(0));
    v.restore(2);
    assert_eq!(v.curve_selected, None);
}

#[test]
fn curve_endpoints_cannot_be_deleted_on_fan_curves() -> Result<()> {
    let mut v = vm(2, 0);
    let len = v.points().len();
    assert!(len >= 3);
    let last = len - 1;

    // Neither the leftmost nor the rightmost endpoint can be prompted or deleted.
    assert!(!v.prompt_delete_curve_point(0, 100.0, 480.0));
    assert!(v.curve_prompt.is_none());
    assert!(v.command("curve-del-prompt:0:100:480").is_none());
    assert_eq!(v.message, Some(ucc_i18n::Message::CurveEndpointProtected));
    assert!(!v.prompt_delete_curve_point(last, 850.0, 220.0));
    assert!(v.curve_prompt.is_none());
    assert!(v
        .command(&format!("curve-del-prompt:{last}:850:220"))
        .is_none());
    assert_eq!(v.message, Some(ucc_i18n::Message::CurveEndpointProtected));
    assert!(v.curve_prompt.is_none());

    // Defense in depth: even a forged Delete prompt for index 0 or last is rejected on confirm.
    let (t0, s0) = v.points()[0];
    v.curve_prompt = Some(CurvePointPrompt {
        op: CurvePointOp::Delete {
            index: 0,
            temp: t0,
            speed: s0,
        },
        anchor_x: 100.0,
        anchor_y: 480.0,
    });
    assert!(!v.confirm_curve_point());
    let (tl, sl) = v.points()[last];
    v.curve_prompt = Some(CurvePointPrompt {
        op: CurvePointOp::Delete {
            index: last,
            temp: tl,
            speed: sl,
        },
        anchor_x: 850.0,
        anchor_y: 220.0,
    });
    assert!(!v.confirm_curve_point());
    assert_eq!(v.points().len(), len);
    Ok(())
}

#[test]
fn mux_same_boot_mode_does_not_prompt_or_confirm() {
    let mut v = vm(6, 2);
    assert_eq!(v.get("GetMuxStateJSON")["bootMode"], "mshybrid");

    // Clicking the already active bootMode must not open confirmation or show an error toast.
    assert!(v.command("mux:mshybrid").is_none());
    assert_eq!(v.confirmation, None);
    assert_eq!(v.message, None);

    // Choosing a different supported mode opens confirmation; clicking the current mode cancels it.
    assert!(v.command("mux:dgpu_only").is_none());
    assert_eq!(v.confirmation.as_deref(), Some("mux:dgpu_only"));
    assert!(v.command("mux:mshybrid").is_none());
    assert_eq!(v.confirmation, None);
    assert_eq!(v.message, None);

    // Even if a same-mode confirmation existed, confirm refuses to emit SetMuxBootMode.
    v.confirmation = Some("mux:mshybrid".into());
    assert!(v.command("confirm").is_none());

    // Switching to a different mode emits SetMuxBootMode properly.
    assert!(v.command("mux:dgpu_only").is_none());
    assert!(matches!(
        v.command("confirm"),
        Some(Call::Text("SetMuxBootMode", "mode", ref mode)) if mode == "dgpu_only"
    ));
}

#[test]
fn renderer_change_and_dgpu_battery_trigger_restart_prompt() {
    let mut v = vm(6, 0);
    v.has_igpu = true;
    if !cfg!(feature = "gpu-femtovg") {
        v.active_renderer = "CPU";
        v.command("renderer:2");
        assert_eq!(v.desired_renderer(), "CPU");
        assert_eq!(v.pending_renderer_restart(), None);
        return;
    }
    v.active_renderer = "iGPU";
    v.pref.renderer_mode = 1;
    v.pref.renderer_battery_eco = true;
    assert_eq!(v.pending_renderer_restart(), None);

    // Switching renderer mode to dGPU triggers toast + banner, returning to iGPU clears it.
    v.command("renderer:2");
    assert_eq!(v.message, Some(ucc_i18n::Message::RenderRestartNeeded));
    assert_eq!(v.pending_renderer_restart(), Some(("dGPU", false)));
    v.command("renderer:1");
    assert_eq!(v.message, None);
    assert_eq!(v.pending_renderer_restart(), None);

    // Running on dGPU and switching from AC to Battery resurfaces the battery eco restart banner
    // even if dismissed earlier, and switching back to AC hides it automatically.
    v.active_renderer = "dGPU";
    v.pref.renderer_mode = 2;
    v.power = PowerSource::Ac;
    assert_eq!(v.pending_renderer_restart(), None);

    v.command("renderer-battery");
    assert!(!v.pref.renderer_battery_eco);
    v.command("renderer-battery");
    assert!(v.pref.renderer_battery_eco);
    v.command("dismiss-renderer-restart");

    let mut bat = crate::ipc::Data::new();
    bat.insert("GetPowerPolicyJSON", json!({"real_power_source": "bat"}));
    v.apply(Update {
        connected: true,
        data: bat,
        version: v.draft.revision,
        ..Default::default()
    });
    assert_eq!(v.power, PowerSource::Battery);
    assert_eq!(v.pending_renderer_restart(), Some(("iGPU", true)));

    let mut ac = crate::ipc::Data::new();
    ac.insert("GetPowerPolicyJSON", json!({"real_power_source": "ac"}));
    v.apply(Update {
        connected: true,
        data: ac,
        version: v.draft.revision,
        ..Default::default()
    });
    assert_eq!(v.power, PowerSource::Ac);
    assert_eq!(v.pending_renderer_restart(), None);
}

#[test]
fn manual_cooler_coalesces_releases_while_busy_and_rechecks_mode() {
    let mut v = vm(2, 2);
    assert!(v.command("water-pct:75").is_none());
    v.data
        .insert("IsWaterCoolerAutoControlEnabled", json!(false));
    assert!(v.command("water-pct:45").is_none());
    v.pending = true;
    for speed in [50, 70, 80] {
        assert!(v.command(&format!("water-pct:{speed}")).is_none());
        assert!(v.message.is_none());
    }
    let mut update = Update {
        connected: true,
        ..Default::default()
    };
    update.data.insert("GetWaterCoolerFanSpeed", json!(60));
    v.apply(update);
    assert!(matches!(
        v.take_water_request(),
        Some(Call::Int("SetWaterCoolerFanSpeed", "speed", 80))
    ));
    assert!(v.take_water_request().is_none());
    v.pending = true;
    assert!(v.command("water-pct:55").is_none());
    sample(&mut v, Route(2, 2));
    assert!(v.take_water_request().is_none());
    assert!(v.queued_water_speed.is_none());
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

#[test]
fn profile_boost_requires_capability_and_preserves_default_and_zero() -> Result<()> {
    let mut v = vm(1, 0);
    v.data.insert("ODMPowerLimitsJSON", json!([220, 250, 500]));
    assert_eq!(v.hw_power_limits(), [220, 250, 420]);
    assert_eq!(v.boost_range(), Some((0, 25)));
    v.command("profile-boost:0");
    assert_eq!(
        v.draft
            .build_profile()
            .ok_or("profile")?
            .nvidia_dynamic_boost_w,
        Some(0)
    );
    assert!(crate::changes::pending(&v)
        .iter()
        .any(|d| d.detail.contains("Dynamic Boost")));
    v.command("profile-boost:default");
    assert!(!v.draft.dirty.contains(&1));
    v.data
        .insert("GetSystemInfoJSON", json!({"dynamicBoostRangeW":[0,15]}));
    v.command("profile-boost:20");
    assert_eq!(
        v.draft
            .build_profile()
            .ok_or("profile")?
            .nvidia_dynamic_boost_w,
        None
    );
    v.command("profile-boost:15");
    v.data.remove("GetSystemInfoJSON");
    v.command("profile-boost:10");
    assert_eq!(
        v.draft
            .build_profile()
            .ok_or("profile")?
            .nvidia_dynamic_boost_w,
        Some(15)
    );
    Ok(())
}

#[test]
fn power_label_uses_only_the_selected_connected_supply() {
    let mut v = vm(0, 0);
    assert_eq!(view::metrics::power_source(&v), "AC 330 W");
    v.data
        .insert("GetPowerPolicyJSON", json!({"real_power_source":"type_c"}));
    assert_eq!(view::metrics::power_source(&v), "USB-C PD");
    v.data.insert("GetSystemInfoJSON", json!({"powerAdapter":{"dcConnected":true,"dcWatts":330,"usbPdConnected":true,"usbPdWatts":100}}));
    assert_eq!(view::metrics::power_source(&v), "USB-C PD 100 W");
    v.power = PowerSource::Battery;
    assert_eq!(
        view::metrics::power_source(&v),
        v.t(ucc_i18n::Message::Battery)
    );
    v.power = PowerSource::Ac;
    v.data.remove("GetSystemInfoJSON");
    assert_eq!(view::metrics::power_source(&v), "USB-C PD");
}

#[test]
fn dashboard_migrates_order_visibility_and_undoes_reset() -> Result<()> {
    let mut v = vm(0, 0);
    v.pref.home_order = vec![3, 2, 1, 0, 4, 5, 6];
    v.pref.home_modules = vec![true, false, true, true, false, false, false];
    v.pref.normalize_home();
    assert_eq!(
        v.pref.home_order,
        [3, 2, 9, 1, 7, 8, 0, 4, 5, 6, 10, 11, 12, 13, 14]
    );
    assert!(v.pref.home_modules[9]);
    assert!(!v.pref.home_modules[7] && !v.pref.home_modules[8]);
    v.command("home-toggle:7");
    v.command("home-move:4:0");
    v.command("home-size:7:2");
    let prefs = serde_json::to_value(&v.pref)?;
    v.command("home-reset");
    assert!(v.undo_home.is_some());
    assert_eq!(v.pref.home_sizes[7], 1);
    v.command("undo-home");
    assert_eq!(serde_json::to_value(&v.pref)?, prefs);
    assert_eq!(v.pref.home_order[0], 7);
    assert_eq!(v.pref.home_sizes[7], 2);
    v.command("home-move:0:999");
    v.command("home-size:7:4");
    assert_eq!(serde_json::to_value(&v.pref)?, prefs);
    let mut old: Preferences = serde_json::from_value(
        json!({"home_order":[2,0,1,3],"home_modules":[true,false,true,false]}),
    )?;
    old.normalize_home();
    assert_eq!(
        old.home_order,
        [0, 1, 7, 8, 2, 9, 5, 3, 4, 6, 10, 11, 12, 13, 14]
    );
    Ok(())
}

#[test]
fn effect_gallery_is_local_and_animates_every_dynamic_mode() {
    use crate::effects::{Frame, Scene};
    for tab in 0..3 {
        let mut v = vm(4, tab);
        let catalog = Scene::catalog(tab);
        assert_eq!(catalog.len(), if tab == 0 { 27 } else { 7 });
        for &(code, name) in catalog {
            assert!(v.command(&format!("fx:{code}")).is_none());
            let f = Frame::new(&v);
            assert_eq!(f.scene.code, code);
            if f.scene.animated() {
                assert!(keyboard::write(&v).is_none());
                let changes = (0..=20).any(|x| {
                    let x = x as f32 / 20.;
                    let first = f.sample("W", x, 0.5, 0.);
                    (1..=15).any(|k| f.sample("W", x, 0.5, k as f32 / 10.) != first)
                });
                assert!(changes, "{tab} {name}");
            }
        }
        assert!(v.draft.dirty.is_empty());
    }
}

#[test]
fn keyboard_layers_do_not_overwrite_unselected_keys_and_reject_bad_payloads() -> Result<()> {
    let mut v = vm(4, 0);
    for cmd in [
        "led-preset:3",
        "led-group:0",
        "swatch:#ABCDEF",
        "led-fill",
        "led-group:3",
        "swatch:#FF0000",
        "led-fill",
    ] {
        assert!(v.command(cmd).is_none());
    }
    let Some(Call::Text("SetKeyboardBacklightStatesJSON", _, payload)) = v.command("lights") else {
        return Err("no frame".into());
    };
    let data: Value = serde_json::from_str(&payload)?;
    assert_eq!(data[66]["red"], 171);
    assert_eq!(data[14]["red"], 255);
    assert_eq!(data[105]["red"], 58);
    v.edit("led-name", "Game".into());
    let Some(Call::SaveKeys(_, name, saved)) = v.command("led-save") else {
        return Err("no preset".into());
    };
    assert_eq!(name, "Game");
    assert_eq!(saved, payload);
    v.command("discard-light:0-0");
    assert!(v.draft.keymap.is_none() && !v.draft.dirty.contains(&4));
    v.data.insert(
        "GetCustomKeyboardProfilesJSON",
        json!([{"id":"bad","name":"wrong size","json":[data[0]]}]),
    );
    assert!(v.command("led-load:bad").is_none());
    assert!(keyboard::write(&v).is_none());
    Ok(())
}

#[test]
fn saved_lighting_links_and_protected_removal() -> Result<()> {
    let mut v = vm(4, 0);
    let rows = v.get("GetKeyboardBacklightStatesJSON").clone();
    v.data.insert(
        "GetCustomKeyboardProfilesJSON",
        json!([{"id":"lamp","name":"Mint","json":{"states":rows}}]),
    );
    v.command("led-load:lamp");
    let Some(Call::Text(_, _, data)) = keyboard::write(&v) else {
        return Err("no apply".into());
    };
    assert_eq!(
        serde_json::from_str::<Value>(&data)?["keyboardProfileId"],
        "lamp"
    );
    v.command("led-delete:lamp");
    assert!(v.confirm_removal.is_some());
    assert!(matches!(
        v.command("confirm"),
        Some(Call::Catalog { restore: false, .. })
    ));
    v.change(Route(1, 0));
    v.command("link-light:lamp");
    assert!(v.draft.dirty.contains(&1));
    let Some(Call::Profile {
        json, keys: None, ..
    }) = v.command("save-profile")
    else {
        return Err("link save".into());
    };
    assert_eq!(
        ucc_dbus::validate_profile_json(&json)?
            .selected_keyboard_profile
            .as_deref(),
        Some("lamp")
    );
    v.change(Route(4, 0));
    v.command("led-delete:lamp");
    assert!(v.confirm_removal.is_none());
    assert_eq!(v.message, Some(ucc_i18n::Message::LightInUse));
    Ok(())
}

#[test]
fn all_templates_preview_without_activation_and_create_valid_drafts() -> Result<()> {
    for i in 0..6 {
        let mut v = vm(1, 0);
        let active = v.get("GetActiveProfileJSON").clone();
        assert!(v.command(&format!("template:{i}")).is_none());
        assert!(v.compare_open && v.draft.dirty.is_empty());
        assert!(v.command("template-use").is_none());
        assert_eq!(v.get("GetActiveProfileJSON"), &active);
        let Some(Call::Profile {
            json,
            method: "SaveCustomProfile",
            ..
        }) = v.command("save-profile")
        else {
            return Err("no draft".into());
        };
        assert_eq!(
            ucc_dbus::validate_profile_json(&json)?.name,
            crate::effects::PRESETS[i].0
        );
    }
    Ok(())
}

#[test]
fn previews_are_isolated_and_shortcuts_route_to_selection() {
    let mut v = vm(5, 0);
    let original = v.data.clone();
    for n in 0..17 {
        assert!(v.command(&format!("lab:{n}")).is_none());
        assert_eq!(v.lab.page, n);
        assert!(v.command("lab-run").is_none());
        assert!(!v.lab.result.is_empty());
    }
    v.command("lab:3");
    v.command("lab-run");
    assert!(v.lab.pending);
    v.command("lab-cancel");
    assert!(!v.lab.pending);
    v.command("lab:5");
    v.command("lab-set:override:1");
    v.command("lab-run");
    assert!(v.lab.result.contains("аренды"));
    assert_eq!(original, v.data);
    assert!(v.draft.dirty.is_empty());
    v.command("search");
    v.command("search-group:3");
    v.command("first");
    assert_eq!(v.route, Route(2, 0));
    assert!(!v.lab.open);
    v.command("search");
    v.command("search-group:0");
    v.command("search-step:down");
    v.command("first");
    assert_eq!(v.route, Route(1, 0));
}

#[test]
fn cooling_sync_undo_and_hidden_template_inheritance() -> Result<()> {
    let mut v = vm(2, 1);
    v.command("fan-preview:Quiet");
    assert_eq!(v.route, Route(2, 1));
    v.pref.hidden_builtin_fan_profiles.push("Quiet".into());
    v.command("set-fan-base:Quiet");
    assert_eq!(v.fan_base().ok_or("no template")?["name"], "Quiet");
    v.change(Route(2, 0));
    let mut profile = ucc_core::FanProfile::new("x", "curve");
    profile.table_cpu = vec![
        ucc_core::FanPoint::new(30, 40),
        ucc_core::FanPoint::new(90, 100),
    ];
    profile.table_gpu = vec![
        ucc_core::FanPoint::new(30, 30),
        ucc_core::FanPoint::new(90, 100),
    ];
    v.draft.fans = Some(profile.clone());
    v.draft.original_fans = Some(profile.clone());
    v.command("sync-fans");
    assert!(v
        .draft
        .fans
        .as_ref()
        .is_some_and(|p| p.table_cpu == p.table_gpu));
    assert!(v.undo_curve());
    assert_eq!(v.draft.fans, Some(profile));
    Ok(())
}

#[test]
fn dgpu_voltage_series_and_water_cooler_led_wire_paths() -> Result<()> {
    let mut v = Vm::new(Preferences::default());
    let now = 2_000_000;
    v.change(Route(0, 1));
    let mut u = Update {
        connected: true,
        ..Default::default()
    };
    u.data
        .insert("GetMonitorDataSince", json!([{"t": now, "9": 925}]));
    assert!(v.apply(u));
    assert_eq!(v.history.back().and_then(|r| r["9"].as_i64()), Some(925));
    assert_eq!(view::metric_unit(9), " mV");
    assert_eq!(view::metric_scale(9), 1500.0);

    let mut wc = vm(2, 2);
    assert!(wc.command("wc-led-mode:2").is_none());
    assert!(wc.command("wc-led-r:200").is_none());
    let apply_call = wc
        .command("wc-led-apply")
        .ok_or("missing wc-led-apply call")?;
    assert!(matches!(apply_call, Call::WcLed(200, 225, 186, 2)));
    assert!(apply_call.checked(&mut Mock::default()).is_ok());
    let off_call = wc.command("wc-led-off").ok_or("missing wc-led-off call")?;
    assert!(matches!(off_call, Call::Read("TurnOffWaterCoolerLED")));
    assert!(off_call.checked(&mut Mock::default()).is_ok());
    assert!(Call::WcLed(256, 0, 0, 0)
        .checked(&mut Mock::default())
        .is_err());
    assert!(Call::WcLed(0, 0, 0, 4)
        .checked(&mut Mock::default())
        .is_err());
    Ok(())
}

#[test]
fn l2_clusters_order_by_logical_core_fallback_and_sysfs_enrichment() -> Result<()> {
    // Real Arrow Lake layout: non-contiguous hardware L2 IDs for P (0,1,4,5,6,7,10,11) and E (2,3,8,9).
    let mut rows = Vec::new();
    for (id, l2) in [
        (0u32, 0u32),
        (1, 1),
        (2, 4),
        (3, 5),
        (4, 6),
        (5, 7),
        (6, 10),
        (7, 11),
    ] {
        rows.push(json!({"id": id, "type": "P", "l2Id": l2, "hotpluggable": id != 0}));
    }
    for (base, l2) in [(8u32, 2u32), (12, 3), (16, 8), (20, 9)] {
        for id in base..base + 4 {
            rows.push(json!({"id": id, "type": "E", "l2Id": l2, "hotpluggable": true}));
        }
    }
    let grouped = groups(&Value::Array(rows));
    let labels: Vec<&str> = grouped.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        labels,
        [
            "P · L2 0",
            "P · L2 1",
            "P · L2 4",
            "P · L2 5",
            "P · L2 6",
            "P · L2 7",
            "P · L2 10",
            "P · L2 11",
            "E · L2 2",
            "E · L2 3",
            "E · L2 8",
            "E · L2 9",
        ]
    );
    assert_eq!(
        lookup_group(&grouped, "E · L2 2").map(Vec::as_slice),
        Some([8, 9, 10, 11].as_slice())
    );

    // Missing L2 IDs must group E-cores into a single fallback cluster instead of N 1/1 tiles.
    let mut fallback = Vm::new(Preferences::default());
    fallback.online = true;
    fallback
        .draft
        .load_profile(ucc_core::UccProfile::new("u", "User"));
    fallback.data.insert(
        "GetCpuTopologyJSON",
        json!([
            {"id": 0, "type": "P", "hotpluggable": false},
            {"id": 8, "type": "E", "hotpluggable": true},
            {"id": 9, "type": "E", "hotpluggable": true},
            {"id": 10, "type": "E", "hotpluggable": true},
            {"id": 11, "type": "E", "hotpluggable": true}
        ]),
    );
    let fb_groups = groups(fallback.get("GetCpuTopologyJSON"));
    assert_eq!(fb_groups.len(), 2);
    assert_eq!(fb_groups[0], ("P".to_string(), vec![0]));
    assert_eq!(fb_groups[1], ("E".to_string(), vec![8, 9, 10, 11]));

    fallback.command("core:group:E");
    assert_eq!(
        fallback
            .draft
            .profile
            .as_ref()
            .and_then(|p| p.cpu.enabled_cores.as_deref()),
        Some([0u32].as_slice())
    );
    fallback.command("core:E");
    assert_eq!(
        fallback
            .draft
            .profile
            .as_ref()
            .and_then(|p| p.cpu.enabled_cores.as_deref()),
        Some([0u32, 8, 9, 10, 11].as_slice())
    );

    // Enrich missing l2Id from mock sysfs (both cache/index*/id and shared_cpu_list fallback).
    let tmp = std::env::temp_dir().join(format!("ucc-l2-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    for (cpu, l2_file, shared) in [
        (0u32, Some(0u64), "0"),
        (8, Some(2), "8-11"),
        (9, None, "8-11"),
    ] {
        let dir = tmp.join(format!("cpu{cpu}/cache/index2"));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("level"), "2\n")?;
        std::fs::write(dir.join("shared_cpu_list"), format!("{shared}\n"))?;
        if let Some(id) = l2_file {
            std::fs::write(dir.join("id"), format!("{id}\n"))?;
        }
    }
    let mut cache = std::collections::BTreeMap::new();
    let raw = r#"[{"id":0,"type":"P"},{"id":8,"type":"E"},{"id":9,"type":"E"}]"#;
    let enriched = ipc::enrich_topology_l2_json(raw, &mut cache, &tmp).ok_or("expected enrich")?;
    let parsed: Value = serde_json::from_str(&enriched)?;
    assert_eq!(parsed[0]["l2Id"], 0);
    assert_eq!(parsed[1]["l2Id"], 2);
    assert_eq!(parsed[2]["l2Id"], 8);
    assert!(ipc::enrich_topology_l2_json(&enriched, &mut cache, &tmp).is_none());
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

#[test]
fn comparison_defaults_to_other_profile_and_effects_titles_strip_hex_noise() {
    assert_eq!(crate::effects::KEYS[0], (51, "UserMode"));
    for tab in [0usize, 1usize] {
        for &(code, _) in crate::effects::Scene::catalog(tab) {
            let ru = crate::effects::effect_title(tab, code, false);
            let en = crate::effects::effect_title(tab, code, true);
            assert!(!ru.starts_with("0x") && !en.starts_with("0x"));
        }
    }
    assert_ne!(crate::effects::theme_title(0, false), "Silent");
}

#[test]
fn builtin_lighting_presets_can_be_hidden_undone_and_restored() {
    let mut v = vm(4, 0);
    v.command("led-preset:3");
    assert_eq!(v.draft.key_id, "preset:3");
    v.command("led-delete:preset:3");
    assert!(v
        .confirm_removal
        .as_ref()
        .is_some_and(|r| r.builtin && r.keyboard));
    assert!(v.command("confirm").is_none());
    assert_eq!(v.pref.hidden_builtin_lighting_presets, vec!["preset:3"]);
    assert!(v.draft.key_id.is_empty());

    assert!(v.command("undo-removal").is_none());
    assert!(v.pref.hidden_builtin_lighting_presets.is_empty());

    v.command("led-preset:0");
    v.command("led-delete:preset:0");
    v.command("confirm");
    assert_eq!(v.pref.hidden_builtin_lighting_presets, vec!["preset:0"]);
    assert!(v.command("led-delete:preset:0").is_none());
    assert!(v.confirm_removal.is_none());
    v.command("restore-builtin-lights");
    assert!(v.pref.hidden_builtin_lighting_presets.is_empty());
}
