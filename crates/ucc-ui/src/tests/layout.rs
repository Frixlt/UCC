// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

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

    // Auto-switching dropdown dispatch (SetStateMap with canonical uccd key and empty or profile id)
    let mut va = vm(1, 2);
    assert!(matches!(
        va.command("state:bat:office"),
        Some(Call::Pair("SetStateMap", k, v)) if k == "power_bat" && v == "office"
    ));
    assert!(matches!(
        va.command("state:bat:"),
        Some(Call::Pair("SetStateMap", k, v)) if k == "power_bat" && v.is_empty()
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
    assert!(v.should_auto_respawn_for_battery_eco());

    // Even with unsaved draft edits, battery eco auto-respawn stays enabled because
    // RespawnSnapshot restores the dirty draft intact without saving/applying it to uccd.
    v.change(Route(1, 0));
    v.edit("name", "Unsaved Gaming".into());
    v.draft.mark(1);
    assert!(v.draft.dirty.contains(&1));
    assert!(v.should_auto_respawn_for_battery_eco());

    let encoded = serde_json::to_vec(&v.snapshot_for_respawn()).expect("serialize respawn snap");
    let decoded: crate::model::RespawnSnapshot =
        serde_json::from_slice(&encoded).expect("deserialize respawn snap");
    let mut restored = vm(0, 0);
    restored.restore_respawn_snapshot(decoded);
    assert_eq!(restored.route, Route(1, 0));
    assert!(restored.draft.dirty.contains(&1));
    assert_eq!(restored.draft.value("name"), "Unsaved Gaming");
    // Incoming daemon sync must NOT clobber restored unsaved edits.
    let mut sync = crate::ipc::Data::new();
    sync.insert("GetPowerPolicyJSON", json!({"real_power_source": "bat"}));
    restored.apply(Update {
        connected: true,
        data: sync,
        version: restored.draft.revision,
        ..Default::default()
    });
    assert!(restored.draft.dirty.contains(&1));
    assert_eq!(restored.draft.value("name"), "Unsaved Gaming");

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
    assert!(!v.should_auto_respawn_for_battery_eco());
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
fn battery_eco_auto_respawn_terminates_after_cap_and_resets_on_ac() {
    use crate::{
        ipc::Update,
        model::{RespawnSnapshot, Vm},
        settings::{PowerSource, Preferences},
    };
    let pref = Preferences {
        renderer_mode: 0, // Auto
        renderer_battery_eco: true,
        ..Preferences::default()
    };
    let mut vm = Vm::new(pref);
    vm.active_renderer = "dGPU";
    vm.has_igpu = true;
    vm.power = PowerSource::Battery;

    // Attempt 0 -> auto-respawn allowed
    assert!(vm.should_auto_respawn_for_battery_eco());
    let snap1 = vm.snapshot_for_respawn();
    assert_eq!(snap1.respawn_count, 1);
    assert_eq!(snap1.power_hint, Some(PowerSource::Battery));

    // Roundtrip serde preserves power_hint and respawn_count
    let encoded = serde_json::to_vec(&snap1).expect("serialize RespawnSnapshot");
    let decoded: RespawnSnapshot =
        serde_json::from_slice(&encoded).expect("deserialize RespawnSnapshot");
    assert_eq!(decoded.power_hint, Some(PowerSource::Battery));
    assert_eq!(decoded.respawn_count, 1);

    // Attempt 1 -> still allowed once more
    vm.restore_respawn_snapshot(decoded);
    assert_eq!(vm.respawn_count, 1);
    assert!(vm.should_auto_respawn_for_battery_eco());
    let snap2 = vm.snapshot_for_respawn();
    assert_eq!(snap2.respawn_count, 2);

    // Attempt 2 -> capped! Silent auto-respawn suppressed, manual banner remains
    vm.restore_respawn_snapshot(snap2);
    assert_eq!(vm.respawn_count, 2);
    assert!(!vm.should_auto_respawn_for_battery_eco());
    assert!(vm.pending_renderer_restart().is_some());

    // Returning cleanly to AC resets respawn_count to 0
    let mut update = Update {
        connected: true,
        ..Update::default()
    };
    update.data.insert(
        "GetPowerPolicyJSON",
        serde_json::json!({"real_power_source": "ac"}),
    );
    vm.apply(update);
    assert_eq!(vm.power, PowerSource::Ac);
    assert_eq!(vm.respawn_count, 0);
}

#[test]
fn respawn_count_fallback_prevents_reset_when_snapshot_absent_or_corrupt() {
    use crate::desktop::respawn::parse_respawn_count_env;
    use crate::model::{RespawnSnapshot, Vm};
    use crate::settings::{PowerSource, Preferences};

    // Valid u8 values are preserved; missing or invalid values fall back to 0.
    assert_eq!(parse_respawn_count_env(Some("2")), 2);
    assert_eq!(parse_respawn_count_env(Some(" 1 ")), 1);
    assert_eq!(parse_respawn_count_env(Some("255")), 255);
    assert_eq!(parse_respawn_count_env(Some("999")), 0);
    assert_eq!(parse_respawn_count_env(Some("bad")), 0);
    assert_eq!(parse_respawn_count_env(None), 0);

    // When snapshot file is absent/corrupt, applying the env count floor keeps
    // respawn_count at the cap so eco auto-respawn cannot loop indefinitely.
    let pref = Preferences {
        renderer_mode: 0,
        renderer_battery_eco: true,
        ..Preferences::default()
    };
    let mut vm = Vm::new(pref);
    vm.active_renderer = "dGPU";
    vm.has_igpu = true;
    vm.power = PowerSource::Battery;
    let count_floor = parse_respawn_count_env(Some("2"));
    vm.respawn_count = vm.respawn_count.max(count_floor);
    assert_eq!(vm.respawn_count, 2);
    assert!(!vm.should_auto_respawn_for_battery_eco());

    // Backwards-compatibility: older snapshot JSON without the new fields still deserializes
    // and keeps default wc_led_rgb.
    let legacy = serde_json::json!({
        "hub": 1,
        "tab": 0,
        "selected": 2,
        "channel": 1,
        "draft": vm.draft,
    });
    let decoded: RespawnSnapshot =
        serde_json::from_value(legacy).expect("deserialize legacy RespawnSnapshot");
    let mut restored = Vm::new(Preferences::default());
    let default_rgb = restored.wc_led_rgb;
    restored.restore_respawn_snapshot(decoded);
    assert_eq!(restored.wc_led_rgb, default_rgb);
    assert!(!restored.lab.open);

    // Full roundtrip preserves new UI state fields.
    restored.editor_subtab = 2;
    restored.curve_selected = Some(3);
    restored.wc_led_rgb = [10, 20, 30];
    restored.wc_led_mode = 4;
    restored.lab.open = true;
    restored.previous_route = Route(1, 0);
    restored.last_tab[2] = 1;
    let mut snap = restored.snapshot_for_respawn();
    snap.scroll_y = Some(128.5);
    let encoded = serde_json::to_vec(&snap).expect("serialize full RespawnSnapshot");
    let roundtrip: RespawnSnapshot =
        serde_json::from_slice(&encoded).expect("deserialize full RespawnSnapshot");
    assert_eq!(roundtrip.scroll_y, Some(128.5));
    let mut restored2 = Vm::new(Preferences::default());
    restored2.restore_respawn_snapshot(roundtrip);
    assert_eq!(restored2.editor_subtab, 2);
    assert_eq!(restored2.curve_selected, Some(3));
    assert_eq!(restored2.wc_led_rgb, [10, 20, 30]);
    assert_eq!(restored2.wc_led_mode, 4);
    assert!(restored2.lab.open);
    assert_eq!(restored2.previous_route, Route(1, 0));
    assert_eq!(restored2.last_tab[2], 1);
}
