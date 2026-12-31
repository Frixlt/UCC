// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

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
fn pump_curve_uses_orthogonal_steps_and_no_diagonal_lines() {
    let points = vec![(20, 0), (40, 1), (55, 2), (70, 3), (100, 3)];
    let path = view::stepped_pump_path(&points);
    assert!(path.starts_with("M0.0 138.0H"));
    assert!(path.contains('V'));
    assert!(!path.contains('L'));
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
fn save_fan_overwrites_custom_auto_names_builtin_and_splits_wc_channels() -> Result<()> {
    let mut v = vm(2, 0);
    let mut builtin = ucc_core::FanProfile::new("Quiet", "Quiet");
    builtin.table_cpu = vec![
        ucc_core::FanPoint::new(20, 20),
        ucc_core::FanPoint::new(80, 80),
        ucc_core::FanPoint::new(90, 100),
    ];
    builtin.table_gpu = builtin.table_cpu.clone();
    builtin.table_water_cooler_fan = vec![
        ucc_core::FanPoint::new(20, 10),
        ucc_core::FanPoint::new(90, 100),
    ];
    builtin.table_pump = vec![
        ucc_core::PumpPoint::new(20, 0),
        ucc_core::PumpPoint::new(60, 2),
    ];
    v.draft.fans = Some(builtin.clone());
    v.draft.original_fans = Some(builtin);

    // Saving a built-in profile without typing a name creates "<Name> Custom".
    assert!(matches!(
        v.command("save-fan"),
        Some(Call::SaveFan(_, name, _)) if name == "Quiet Custom"
    ));

    // Typing a custom name saves with that exact name and clears the field.
    v.edit("save-fan-name", "My Silent".into());
    assert!(matches!(
        v.command("save-fan"),
        Some(Call::SaveFan(_, name, _)) if name == "My Silent"
    ));
    assert!(v.draft.value("save-fan-name").is_empty());

    // Editing an existing custom profile overwrites it in-place with the same id & name.
    v.data.insert(
        "GetCustomFanProfilesJSON",
        json!([{"id": "custom-1", "name": "My Silent", "json": "{}"}]),
    );
    if let Some(f) = v.draft.fans.as_mut() {
        f.id = "custom-1".into();
        f.name = "My Silent".into();
    }
    assert!(matches!(
        v.command("save-fan"),
        Some(Call::SaveFan(id, name, _)) if id == "custom-1" && name == "My Silent"
    ));

    // Water cooler channels (2, 3) live in Route(2, 2); air channels (0, 1) live in Route(2, 0).
    v.change(Route(2, 2));
    assert!((2..=3).contains(&v.channel));
    v.command("channel:2");
    assert_eq!(v.channel, 2);
    v.change(Route(2, 0));
    assert!(v.channel < 2);
    Ok(())
}
