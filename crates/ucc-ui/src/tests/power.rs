// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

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
fn mux_dynamic_normalizes_to_mshybrid_when_dds_unsupported() {
    let mut v = vm(6, 2);
    v.data.insert(
        "GetMuxStateJSON",
        json!({
            "bootMode": "dynamic",
            "supportsDds": false,
            "writable": true,
            "supportedModes": ["dgpu_only", "igpu_only", "mshybrid"]
        }),
    );
    assert_eq!(
        view::effective_mux_boot_mode(v.get("GetMuxStateJSON")),
        Some("mshybrid")
    );
    // Clicking MSHybrid must be treated as already active (no confirmation prompt).
    assert!(v.command("mux:mshybrid").is_none());
    assert_eq!(v.confirmation, None);
    // Switching to dgpu_only still prompts normally.
    assert!(v.command("mux:dgpu_only").is_none());
    assert_eq!(v.confirmation.as_deref(), Some("mux:dgpu_only"));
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

    // Enrich missing l2Id from in-memory map (received from GetCpuLoadL2JSON, zero sysfs).
    let mut cache = std::collections::BTreeMap::new();
    cache.insert(0u32, 0u64);
    cache.insert(8, 2);
    cache.insert(9, 8);
    let raw = r#"[{"id":0,"type":"P"},{"id":8,"type":"E"},{"id":9,"type":"E"}]"#;
    let enriched = ipc::apply_l2_cache_map_to_topology(raw, &cache).ok_or("expected enrich")?;
    let parsed: Value = serde_json::from_str(&enriched)?;
    assert_eq!(parsed[0]["l2Id"], 0);
    assert_eq!(parsed[1]["l2Id"], 2);
    assert_eq!(parsed[2]["l2Id"], 8);
    assert!(ipc::apply_l2_cache_map_to_topology(&enriched, &cache).is_none());
    Ok(())
}

#[test]
fn setting_non_empty_aspm_policy_auto_enables_power_device_policy() -> Result<()> {
    let mut v = vm(1, 0);
    v.draft.policy = Some(json!({
        "enabled": false,
        "cpu": {
            "bat": { "aspm": "default" }
        }
    }));
    assert!(v.command("set-policy:bat:aspm:powersupersave").is_none());
    let data = v.draft.policy.as_ref().ok_or("policy")?;
    assert_eq!(data["enabled"], true);
    assert_eq!(data["cpu"]["bat"]["aspm"], "powersupersave");
    assert!(v.draft.dirty.contains(&3));

    assert!(v.command("enabled").is_none());
    assert_eq!(v.draft.policy.as_ref().ok_or("policy")?["enabled"], false);
    assert!(v.command("enabled").is_none());
    assert_eq!(v.draft.policy.as_ref().ok_or("policy")?["enabled"], true);
    Ok(())
}
