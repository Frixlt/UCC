// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn bounded_ipc_and_native_endian_history() -> Result<()> {
    let mut m = Mock::default();
    let huge_req = "x".repeat(ucc_dbus::MAX_JSON_PAYLOAD_BYTES + 1);
    assert!(Call::Text("SaveCustomProfile", "profileJson", huge_req)
        .checked_with_mode(&mut m, false)
        .is_err());
    assert!(m.calls.is_empty());

    struct FixedReply(String);
    impl Client for FixedReply {
        fn call(&mut self, _: &Call) -> Reply {
            Ok(Value::String(self.0.clone()))
        }
    }
    // Responses above 256 KiB (up to 16 MiB) must succeed.
    let medium_resp = format!(
        "\"{}\"",
        "y".repeat(ucc_dbus::MAX_JSON_PAYLOAD_BYTES + 4096)
    );
    assert!(Call::Read("GetProfilesJSON")
        .checked_with_mode(&mut FixedReply(medium_resp), false)
        .is_ok());
    // Responses above 16 MiB must still be rejected.
    let huge_resp = "x".repeat(ucc_dbus::ipc::MAX_IPC_RESPONSE_BYTES + 1);
    assert!(Call::Read("GetProfilesJSON")
        .checked_with_mode(&mut FixedReply(huge_resp), false)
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
fn read_only_preview_blocks_mutating_calls_and_allows_reads() {
    assert!(ipc::parse_read_only_preview_env(Some("1")));
    assert!(ipc::parse_read_only_preview_env(Some(" true ")));
    assert!(ipc::parse_read_only_preview_env(Some("YES")));
    assert!(!ipc::parse_read_only_preview_env(Some("0")));
    assert!(!ipc::parse_read_only_preview_env(None));

    let mut m = Mock::default();
    assert!(Call::Read("GetProfilesJSON")
        .checked_with_mode(&mut m, true)
        .is_ok());
    assert_eq!(m.calls.len(), 1);

    let mut blocked = Mock::default();
    for call in [
        Call::Text("ApplyFanProfiles", "json", "{}".into()),
        Call::Int("SetChargeEndThreshold", "threshold", 80),
        Call::Switch("SetWaterCoolerEnabled", "enabled", true),
        Call::Read("RevertFanProfiles"),
        Call::Read("ResetDGpuTuning"),
        Call::Read("ScanPowerDevices"),
        Call::Read("TurnOffWaterCoolerLED"),
        Call::Text("SetDGpuTuningJSON", "json", "{}".into()),
        Call::Terminate(1234, 5678),
    ] {
        assert!(call.is_mutating(), "expected mutating: {:?}", call);
        assert!(
            call.checked_with_mode(&mut blocked, true).is_err(),
            "expected blocked in read-only preview: {:?}",
            call
        );
    }
    assert!(blocked.calls.is_empty());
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
fn every_requested_wire_name_exists_on_both_dbus_interfaces() {
    let proxy = include_str!("../../../ucc-dbus/src/proxy.rs");
    let iface = include_str!("../../../ucc-dbus/src/interface.rs");
    let v2_ec_only = [
        "GetCpuLoadL2JSON",
        "GetEcDiagnosticsJSON",
        "GetHasDiscreteGpuEc",
        "GetWinKeyLock",
        "SetWinKeyLock",
        "GetTouchpadLocked",
        "SetTouchpadLocked",
        "GetTypeCPowerPriority",
        "SetTypeCPowerPriority",
        "GetAcAutoBoot",
        "SetAcAutoBoot",
        "GetLightbarBatteryStateJSON",
        "SetLightbarBatteryStateJSON",
        "GetStorageDrainJSON",
        "SetStorageDrainJSON",
        "GetFanSwitchSpeedJSON",
        "SetFanSwitchSpeed",
        "GetTccTargetTempAmd",
        "SetTccTargetTempAmd",
        "GetDGpuTuningJSON",
        "SetDGpuTuningJSON",
        "ResetDGpuTuning",
    ];
    let mut methods = std::collections::BTreeSet::new();
    for file in [
        include_str!("../ipc/ec_ext.rs"),
        include_str!("../ipc/linux.rs"),
        include_str!("../ipc/mod.rs"),
        include_str!("../ipc/protocol.rs"),
        include_str!("../ipc/telemetry.rs"),
        include_str!("../ipc/windows.rs"),
        include_str!("../model/curve_points.rs"),
        include_str!("../model/curves.rs"),
        include_str!("../model/draft.rs"),
        include_str!("../model/ec_controls.rs"),
        include_str!("../model/mod.rs"),
        include_str!("../model/profiles.rs"),
        include_str!("../model/state.rs"),
        include_str!("../model/telemetry.rs"),
        include_str!("../actions/cooling.rs"),
        include_str!("../actions/ec_controls.rs"),
        include_str!("../actions/io.rs"),
        include_str!("../actions/mod.rs"),
        include_str!("../actions/navigation.rs"),
        include_str!("../actions/peripherals.rs"),
        include_str!("../actions/power_dgpu.rs"),
        include_str!("../actions/profiles.rs"),
        include_str!("../keyboard/controls.rs"),
        include_str!("../keyboard/geometry.rs"),
        include_str!("../keyboard/mod.rs"),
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
                if v2_ec_only.contains(&token) {
                    assert!(
                        iface.contains(&format!("name = \"{token}\"")),
                        "missing v2 EC method on uccd interface: {token}"
                    );
                } else {
                    assert_eq!(
                        proxy.matches(&format!("name = \"{token}\"")).count(),
                        2,
                        "{token}"
                    );
                }
            }
        }
    }
    assert!(methods.len() >= 70);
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
fn journal_alert_is_visible_once_and_survives_transport_errors() {
    use ucc_i18n::Message::*;
    let mut vm = Vm::new(Preferences::default());
    let snapshot = |blocked: bool| {
        let mut u = Update {
            connected: true,
            ..Default::default()
        };
        u.data
            .insert("GetDiagnosticsJSON", json!({"durability_unknown":blocked}));
        u.data.insert("PowerdDsmError", json!(true));
        u
    };
    vm.apply(snapshot(true));
    assert_eq!(vm.profile_warning(), Some(ProfileJournalBlocked));
    assert!(vm.has_unread);
    assert_eq!(vm.events.len(), 2);
    vm.change(Route(8, 0));
    vm.apply(snapshot(true));
    assert!(!vm.has_unread);
    assert_eq!(vm.events.len(), 2);
    for _ in 0..2 {
        vm.apply(Update {
            connected: true,
            failed: vec!["GetDiagnosticsJSON"],
            ..Default::default()
        });
    }
    assert_eq!(vm.events.len(), 3);
    assert_eq!(vm.profile_warning(), Some(ProfileJournalBlocked));
    vm.apply(snapshot(false));
    assert_eq!(vm.profile_warning(), None);
    assert_eq!(vm.events.len(), 4);
    vm.apply(Update {
        connected: true,
        result: Some(Err("SetActiveProfile".into())),
        ..Default::default()
    });
    assert_eq!(vm.failure, vm.t(ProfileRejected));
}

#[test]
fn diagnostics_read_once_on_full_and_incremental_polls() {
    for hub in [0, 1, 7, 8, 9] {
        let v = vm(hub, 0);
        for full in [true, false] {
            let mut work = job(&v, None);
            work.full = full;
            let mut mock = Mock::default();
            let update = ipc::collect(&mut mock, work);
            assert!(update.data.contains_key("GetDiagnosticsJSON"));
            assert_eq!(
                mock.calls
                    .iter()
                    .filter(|n| matches!(n, Call::Read("GetDiagnosticsJSON")))
                    .count(),
                1
            );
        }
    }
}

#[test]
fn unapplied_limits_and_driver_fault_are_not_silent() {
    use ucc_i18n::Message::*;
    let mut vm = Vm::new(Preferences::default());
    for _ in 0..2 {
        let mut u = Update {
            connected: true,
            ..Default::default()
        };
        u.data
            .insert("GetDriverHealthJSON", json!({"available":false}));
        u.data.insert(
            "GetActiveProfileJSON",
            json!({"id":"unapplied","odmPowerLimits":{"tdpValues":[0,0,0]}}),
        );
        vm.apply(u);
    }
    assert_eq!(vm.profile_warning(), Some(ProfileNotApplied));
    assert_eq!(vm.events.len(), 2);
    assert!(view::metrics::profile_limits(vm.get("GetActiveProfileJSON")).is_null());
}
