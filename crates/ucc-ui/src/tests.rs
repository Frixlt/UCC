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
    let version = write
        .as_ref()
        .map(|c| v.draft.hub_revision(c.target_hub()))
        .unwrap_or_else(|| v.draft.hub_revision(v.route.0));
    Work {
        light_mode: 0,
        route: v.route,
        full: true,
        write,
        since: 0,
        version,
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
        version: v.draft.hub_revision(1),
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
}

#[test]
fn process_scan_only_on_devices_and_pid_reuse_invalidates_confirmation() {
    let mut v = vm(3, 2);
    assert!(view::valid_route(Route(3, 2)));
    assert!(!view::valid_route(Route(3, 3)));
    for route in [
        Route(0, 0),
        Route(1, 0),
        Route(3, 0),
        Route(3, 1),
        Route(3, 2),
        Route(7, 0),
    ] {
        v.change(route);
        let mut m = Mock::default();
        v.apply(ipc::collect(&mut m, job(&v, None)));
        assert_eq!(
            m.calls.iter().any(|c| matches!(c, Call::Session(true))),
            route == Route(3, 2)
        );
    }
    v.change(Route(3, 2));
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
    let interface = include_str!("../../ucc-dbus/src/interface.rs");
    assert_eq!(interface.matches("impl_uccd_methods!(").count(), 2);
    let mut methods = std::collections::BTreeSet::new();
    for file in [
        include_str!("ipc.rs"),
        include_str!("model.rs"),
        include_str!("actions.rs"),
        include_str!("keyboard.rs"),
        include_str!("removal.rs"),
    ] {
        for token in file.split('"').skip(1).step_by(2) {
            if token.chars().all(|c| c.is_ascii_alphanumeric())
                && [
                    "Get", "Set", "Is", "Scan", "Uccd", "Has", "Enable", "Apply", "Revert",
                    "Update", "Save", "Delete", "ODM",
                ]
                .iter()
                .any(|p| token.len() > p.len() && token.starts_with(p))
            {
                methods.insert(token);
                assert_eq!(
                    proxy.matches(&format!("name = \"{token}\"")).count(),
                    2,
                    "proxy: {token}"
                );
                assert_eq!(
                    interface.matches(&format!("name = \"{token}\"")).count(),
                    1,
                    "interface: {token}"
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
    let sv_sz = crate::color_wheel::sv_square_image(168.0).size();
    assert_eq!((sv_sz.width, sv_sz.height), (128, 80));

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

    // Unified 7-module home dashboard toggle, reorder & reset
    let mut vh = vm(0, 0);
    assert_eq!(
        vh.pref.home_modules,
        vec![true, true, true, false, false, false, false]
    );
    vh.command("home-toggle:3");
    assert!(vh.pref.home_modules[3]);
    vh.command("home-move:1:up");
    assert_eq!(vh.pref.home_order[0], 1);
    vh.command("home-reset");
    assert_eq!(vh.pref.home_order, vec![0, 1, 2, 3, 4, 5, 6]);
    assert_eq!(
        vh.pref.home_modules,
        vec![true, true, true, false, false, false, false]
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
    assert!(!crate::about_docs::license_docs(ucc_i18n::Language::En).is_empty());
    assert!(!crate::about_docs::credit_docs(ucc_i18n::Language::En).is_empty());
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
    assert_eq!(v.fan_base().ok_or("missing base")?["id"], "fan-balanced");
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
        version: v.draft.hub_revision(v.route.0),
        ..Default::default()
    });
    assert_eq!(v.power, PowerSource::Battery);
    assert_eq!(v.pending_renderer_restart(), Some(("iGPU", true)));

    let mut ac = crate::ipc::Data::new();
    ac.insert("GetPowerPolicyJSON", json!({"real_power_source": "ac"}));
    v.apply(Update {
        connected: true,
        data: ac,
        version: v.draft.hub_revision(v.route.0),
        ..Default::default()
    });
    assert_eq!(v.power, PowerSource::Ac);
    assert_eq!(v.pending_renderer_restart(), None);
}

#[test]
fn hub2_reconnect_fetches_system_info_json() {
    let mut m = Mock::default();
    let work = Work {
        light_mode: 0,
        route: Route(2, 0),
        full: true,
        write: None,
        since: 0,
        version: 0,
    };
    let update = ipc::collect(&mut m, work);
    assert!(update.connected);
    assert!(update.data.contains_key("GetSystemInfoJSON"));
    assert!(m
        .calls
        .iter()
        .any(|c| matches!(c, Call::Read("GetSystemInfoJSON"))));
}

#[test]
fn non_monotonic_curve_prompt_add_does_not_panic() {
    let mut v = vm(2, 0);
    if let Some(fans) = v.draft.fans.as_mut() {
        fans.table_cpu = vec![
            ucc_core::FanPoint::new(20, 20),
            ucc_core::FanPoint::new(60, 50),
            ucc_core::FanPoint::new(40, 60),
            ucc_core::FanPoint::new(90, 100),
        ];
    }
    let _ = v.prompt_add_curve_point(0.5, 100.0, 200.0, 800.0, 300.0);
}

#[test]
fn cycle_fan_preset_advances_through_catalog() {
    let mut v = vm(2, 0);
    let first = v.command("cycle-fan-preset");
    let Some(Call::Fan(name1)) = first else {
        panic!("expected Call::Fan from cycle-fan-preset");
    };
    if let Some(fans) = v.draft.fans.as_mut() {
        fans.id = name1.clone();
        fans.name = name1.clone();
    }
    let second = v.command("cycle-fan-preset");
    let Some(Call::Fan(name2)) = second else {
        panic!("expected second Call::Fan from cycle-fan-preset");
    };
    assert_ne!(name1, name2);
}

#[test]
fn changes_cooling_reports_added_and_deleted_knots() {
    let mut v = vm(2, 0);
    assert!(crate::changes::pending(&v).iter().all(|item| item.hub != 2));

    // Add a knot between existing 5°C steps (e.g. 52°C)
    let frac = (52.0 - 20.0) / 80.0;
    assert!(v.prompt_add_curve_point(frac, 100.0, 200.0, 800.0, 300.0));
    assert!(v.confirm_curve_point());
    let added = crate::changes::pending(&v)
        .into_iter()
        .find(|item| item.hub == 2)
        .expect("hub 2 pending change for added knot");
    assert!(
        added.detail.contains("52 °C") && added.detail.contains("— →"),
        "unexpected added knot detail: {}",
        added.detail
    );

    // Delete that interior knot and verify changes::pending reflects deletion delta cleanly
    let mut v2 = vm(2, 0);
    assert!(v2.prompt_delete_curve_point(2, 200.0, 200.0));
    assert!(v2.confirm_curve_point());
    let deleted = crate::changes::pending(&v2)
        .into_iter()
        .find(|item| item.hub == 2)
        .expect("hub 2 pending change for deleted knot");
    assert!(
        deleted.detail.contains("→ —"),
        "unexpected deleted knot detail: {}",
        deleted.detail
    );
}

#[test]
fn parse_rgb_rejects_signed_hex() {
    assert_eq!(keyboard::parse_rgb("+12345"), None);
    assert_eq!(keyboard::parse_rgb("#+12345"), None);
    assert_eq!(keyboard::parse_rgb("-12345"), None);
    assert_eq!(keyboard::parse_rgb("#112233"), Some([0x11, 0x22, 0x33]));
}

#[test]
fn per_hub_dirty_state_is_isolated() {
    let mut v = vm(1, 0);
    assert!(!view::is_hub_dirty(&v));
    v.edit("name", "Isolated".into());
    assert!(view::is_hub_dirty(&v));
    v.route = Route(2, 0);
    assert!(!view::is_hub_dirty(&v));
    v.route = Route(3, 0);
    assert!(!view::is_hub_dirty(&v));
    v.route = Route(1, 0);
    assert!(view::is_hub_dirty(&v));
}

#[test]
fn mock_profile_pump_curve_has_no_v12_code() -> Result<()> {
    let mut m = Mock::default();
    let reply = m.call(&Call::Read("GetActiveProfileJSON"));
    let profile: ucc_core::UccProfile = serde_json::from_value(reply?)?;
    assert!(!profile.fan.table_pump.is_empty());
    assert!(
        profile.fan.table_pump.iter().all(|pt| pt.speed <= 3),
        "mock pump curve must stay within safe UccProfile levels 0..=3"
    );
    Ok(())
}

#[test]
fn profile_reply_only_commits_the_submitted_hub() -> Result<()> {
    let mut v = vm(1, 0);
    v.edit("name", "Saved".into());
    let cmd = v.command("save-profile").ok_or("save")?;
    let reply = ipc::collect(&mut Mock::default(), job(&v, Some(cmd)));
    v.route = Route(3, 0);
    v.draft.mark(3);
    v.apply(reply);
    assert!(!v.draft.dirty.contains(&1));
    assert!(v.draft.dirty.contains(&3));
    Ok(())
}

#[test]
fn temporary_fan_changes_and_catalog_removal_preserve_curve_edits() -> Result<()> {
    let mut v = vm(2, 0);
    let original = v.draft.original_fans.clone().ok_or("original")?;
    v.draft
        .fans
        .as_mut()
        .ok_or("fans")?
        .name
        .push_str(" edited");
    v.draft.mark(2);
    for method in ["ApplyFanProfiles", "DeleteCustomFanProfile"] {
        v.apply(Update {
            origin_hub: Some(2),
            version: v.draft.hub_revision(2),
            result: Some(Ok(method.into())),
            ..Default::default()
        });
        assert!(v.online);
        assert!(v.draft.dirty.contains(&2));
        assert_eq!(v.draft.original_fans.as_ref(), Some(&original));
        assert_ne!(v.draft.fans, v.draft.original_fans);
    }
    Ok(())
}

#[test]
fn failed_creation_keeps_name_and_form_until_confirmed() -> Result<()> {
    let mut v = vm(1, 0);
    v.command("new-profile-toggle");
    v.edit("new-profile-name", "New custom".into());
    let cmd = v.command("create-profile").ok_or("create")?;
    let reply = ipc::collect(&mut Mock::default(), job(&v, Some(cmd)));
    v.apply(Update {
        connected: true,
        result: Some(Err("denied".into())),
        ..Default::default()
    });
    assert!(v.new_profile_open);
    assert_eq!(v.draft.value("new-profile-name"), "New custom");
    v.apply(reply);
    assert!(!v.new_profile_open);
    assert_eq!(v.draft.value("new-profile-name"), "");
    Ok(())
}

#[test]
fn missing_session_does_not_clear_battery_history() {
    let mut v = vm(0, 0);
    v.battery_history.push_back(56.);
    v.apply(Update {
        connected: true,
        ..Default::default()
    });
    assert_eq!(v.battery_history.back(), Some(&56.));
}

#[test]
fn preview_blocks_mutations_even_for_parameterless_ipc() -> Result<()> {
    const CASE: &str = "UCC_TEST_PREVIEW_IPC";
    if std::env::var_os(CASE).is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "tests::preview_blocks_mutations_even_for_parameterless_ipc",
            ])
            .env(CASE, "1")
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let mut m = Mock::default();
    for req in [
        Call::Read("ScanPowerDevices"),
        Call::Read("RevertFanProfiles"),
        Call::Int("SetWaterCoolerPumpVoltage", "voltage", 3),
        Call::Terminate(42, 0),
    ] {
        assert!(req.checked(&mut m).is_err());
    }
    assert!(m.calls.is_empty());
    assert!(Call::Read("GetPowerPolicyJSON").checked(&mut m).is_ok());
    Ok(())
}
