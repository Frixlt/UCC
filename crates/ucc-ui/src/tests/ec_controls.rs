// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn parse_cpu_load_l2_json_and_topology_enrichment_without_sysfs() -> Result<()> {
    let raw = r#"{
        "avg_percent": 42,
        "cores": { "0": 55, "8": 130, "9": -5 },
        "l2_cache_map": { "0": 0, "8": 2, "9": 2 }
    }"#;
    let (load, l2_map) =
        ipc::parse_cpu_load_l2_json(raw, 1_500_000).ok_or("expected valid cpu load l2 json")?;
    assert_eq!(load["t"], 1_500_000);
    assert_eq!(load["avg"], 42);
    assert_eq!(load["cores"]["0"], 55);
    assert_eq!(load["cores"]["8"], 100);
    assert_eq!(load["cores"]["9"], 0);
    assert_eq!(l2_map.get(&0), Some(&0));
    assert_eq!(l2_map.get(&8), Some(&2));
    assert_eq!(l2_map.get(&9), Some(&2));

    // Malformed or empty payloads must fall back safely without panicking.
    assert!(ipc::parse_cpu_load_l2_json("not-json", 1).is_none());
    let (empty_load, empty_map) =
        ipc::parse_cpu_load_l2_json("{}", 2_000).ok_or("expected empty object fallback")?;
    assert!(empty_load["avg"].is_null());
    assert!(empty_map.is_empty());

    let topo = r#"[{"id":0,"type":"P"},{"id":8,"type":"E"},{"id":9,"type":"E","l2Id":99}]"#;
    let enriched =
        ipc::apply_l2_cache_map_to_topology(topo, &l2_map).ok_or("expected enrichment")?;
    let parsed: Value = serde_json::from_str(&enriched)?;
    assert_eq!(parsed[0]["l2Id"], 0);
    assert_eq!(parsed[1]["l2Id"], 2);
    assert_eq!(parsed[2]["l2Id"], 99);
    // Already enriched -> returns None (no-op).
    assert!(ipc::apply_l2_cache_map_to_topology(&enriched, &l2_map).is_none());
    Ok(())
}

#[test]
fn parse_cpu_load_l2_json_preserves_null_avg_and_cores() -> Result<()> {
    let raw = r#"{
        "avg_percent": null,
        "cores": { "0": null, "1": 37, "2": null },
        "l2_cache_map": { "0": 0, "1": 0 }
    }"#;
    let (load, l2_map) =
        ipc::parse_cpu_load_l2_json(raw, 9_000).ok_or("expected valid cpu load l2 json")?;
    assert_eq!(load["t"], 9_000);
    assert!(load["avg"].is_null());
    assert!(load["cores"]["0"].is_null());
    assert_eq!(load["cores"]["1"], 37);
    assert!(load["cores"]["2"].is_null());
    assert_eq!(l2_map.get(&0), Some(&0));
    assert_eq!(l2_map.get(&1), Some(&0));

    let float_raw = r#"{
        "avg_percent": 42.6,
        "cores": { "0": 55.4, "1": 100.4 },
        "l2_cache_map": {}
    }"#;
    let (float_load, _) =
        ipc::parse_cpu_load_l2_json(float_raw, 10_000).ok_or("expected valid float json")?;
    assert_eq!(float_load["avg"], 43);
    assert_eq!(float_load["cores"]["0"], 55);
    assert_eq!(float_load["cores"]["1"], 100);
    Ok(())
}

#[test]
fn v2_ec_actions_validate_and_emit_expected_calls() {
    let mut v = vm(6, 2);

    assert!(matches!(
        v.command("ec-win-lock:1"),
        Some(Call::Switch("SetWinKeyLock", "locked", true))
    ));
    assert!(matches!(
        v.command("ec-touchpad-lock:1"),
        Some(Call::Switch("SetTouchpadLocked", "locked", true))
    ));
    assert!(matches!(
        v.command("ec-type-c-priority:performance"),
        Some(Call::Text("SetTypeCPowerPriority", "priority", ref p)) if p == "performance"
    ));
    assert!(v.command("ec-type-c-priority:turbo").is_none());

    assert!(matches!(
        v.command("ec-ac-auto-boot:1"),
        Some(Call::Switch("SetAcAutoBoot", "enabled", true))
    ));
    assert!(matches!(
        v.command("ec-lightbar-limit:75"),
        Some(Call::Int("SetLightbarPowerLimitPercent", "percent", 75))
    ));
    assert!(v.command("ec-lightbar-limit:101").is_none());

    assert!(matches!(
        v.command("ec-lightbar-bat:1:10:20:200"),
        Some(Call::Text("SetLightbarBatteryStateJSON", "json", ref j))
            if j.contains("\"enabled\":true") && j.contains("\"blue\":200")
    ));
    assert!(v.command("ec-lightbar-bat:1:10:20:201").is_none());
    assert!(v.command("ec-lightbar-bat:1:10").is_none());

    assert!(matches!(
        v.command("ec-drain-start:90:50"),
        Some(Call::Text("SetStorageDrainJSON", "json", ref j))
            if j.contains("\"action\":\"start\"") && j.contains("\"minutes\":90")
    ));
    assert!(v.command("ec-drain-start:0:50").is_none());
    assert!(v.command("ec-drain-start:90:101").is_none());
    assert!(matches!(
        v.command("ec-drain-stop"),
        Some(Call::Text("SetStorageDrainJSON", "json", ref j))
            if j.contains("\"action\":\"stop\"")
    ));

    assert!(matches!(
        v.command("ec-fan-switch:1:100"),
        Some(Call::FanSwitch(true, 100))
    ));
    assert!(v.command("ec-fan-switch:1:128").is_none());

    assert!(matches!(
        v.command("ec-tcc-amd:95"),
        Some(Call::Int("SetTccTargetTempAmd", "temp_c", 95))
    ));
    assert!(v.command("ec-tcc-amd:79").is_none());
    assert!(v.command("ec-tcc-amd:121").is_none());
}

#[test]
fn v2_ec_state_and_view_rows_handle_mock_and_empty_data() {
    // Empty offline state must not panic and must provide safe defaults.
    let empty = Vm::new(Preferences::default());
    let est = empty.ec_state();
    assert!(!est.win_key_lock);
    assert!(!est.touchpad_locked);
    assert_eq!(est.type_c_priority, "unsupported");
    assert_eq!(est.lightbar_power_limit_pct, 100);
    assert!(!est.storage_drain_active);
    assert!(est.tcc_target_temp_amd.is_none());
    assert!(est.diagnostics.is_empty());

    let mut v = vm(6, 2);
    v.data.insert("GetWinKeyLock", json!(true));
    v.data.insert("GetTouchpadLocked", json!(true));
    v.data.insert("GetTypeCPowerPriority", json!("performance"));
    v.data.insert("GetAcAutoBoot", json!(true));
    v.data.insert("GetLightbarPowerLimitPercent", json!(60));
    v.data.insert(
        "GetLightbarBatteryStateJSON",
        json!({"enabled": true, "red": 12, "green": 34, "blue": 180}),
    );
    v.data.insert(
        "GetStorageDrainJSON",
        json!({"remaining_minutes": 45, "target_percent": 40}),
    );
    v.data.insert(
        "GetFanSwitchSpeedJSON",
        json!({"enabled": true, "level": 90}),
    );
    v.data.insert("GetTccTargetTempAmd", json!(92));
    v.data.insert(
        "GetEcDiagnosticsJSON",
        json!({"ec_version": "1.07", "mode": "balanced"}),
    );

    let st = v.ec_state();
    assert!(st.win_key_lock);
    assert!(st.touchpad_locked);
    assert_eq!(st.type_c_priority, "performance");
    assert!(st.ac_auto_boot);
    assert_eq!(st.lightbar_power_limit_pct, 60);
    assert_eq!(st.lightbar_battery_rgb, [12, 34, 180]);
    assert!(st.storage_drain_active);
    assert_eq!(st.storage_drain_minutes, 45);
    assert_eq!(st.storage_drain_target_pct, 40);
    assert!(st.fan_switch_enabled);
    assert_eq!(st.fan_switch_level, 90);
    assert_eq!(st.tcc_target_temp_amd, Some(92));
    assert_eq!(
        st.diagnostics.get("ec_version").map(String::as_str),
        Some("1.07")
    );

    let rows = view::ec_controls::build_ec_control_rows(&v);
    assert_eq!(rows.len(), 9);
    assert!(rows.iter().any(|r| r.value.contains("92 °C")));
    assert!(rows.iter().any(|r| r.value.contains("60%")));
    assert!(rows.iter().any(|r| r.value.contains("45 min → 40%")));

    // Check Mock client enforces client-side validation for v2 EC calls.
    let mut m = Mock::default();
    assert!(Call::FanSwitch(true, 128).checked(&mut m).is_err());
    assert!(Call::FanSwitch(true, 100).checked(&mut m).is_ok());
    assert!(Call::Int("SetTccTargetTempAmd", "temp_c", 79)
        .checked(&mut m)
        .is_err());
    assert!(Call::Int("SetTccTargetTempAmd", "temp_c", 95)
        .checked(&mut m)
        .is_ok());
    assert!(Call::Int("SetLightbarPowerLimitPercent", "percent", 120)
        .checked(&mut m)
        .is_err());
}
