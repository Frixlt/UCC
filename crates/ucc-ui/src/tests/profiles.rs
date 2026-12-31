// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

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
    // Lab commands must be ignored when Lab mode is disabled.
    assert!(v.command("lab:0").is_none());
    assert!(!v.lab.open);
    v.lab.enabled = true;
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
fn refresh_rate_mode_and_hz_picker_build_valid_profile() -> Result<()> {
    let mut v = vm(1, 0);
    v.data.insert(
        "GetDisplayModesJSON",
        json!({
            "activeMode": {"refreshRates": [60], "xResolution": 2560, "yResolution": 1600},
            "displayModes": [{"refreshRates": [240, 60], "xResolution": 2560, "yResolution": 1600}],
            "displayName": "eDP-1",
            "modeSource": "drm"
        }),
    );
    assert_eq!(v.available_refresh_rates(60), vec![60, 240]);

    assert!(v.command("set-refresh-mode:off").is_none());
    let off = v.draft.build_profile().ok_or("off profile")?;
    assert_eq!(
        off.display.refresh_rate_mode,
        Some(ucc_core::DisplayRefreshRateMode::Off)
    );
    assert!(!off.display.use_ref_rate);

    assert!(v.command("set-refresh-mode:notify").is_none());
    assert!(v.command("set-refresh-hz:60").is_none());
    let notify = v.draft.build_profile().ok_or("notify profile")?;
    assert_eq!(
        notify.display.refresh_rate_mode,
        Some(ucc_core::DisplayRefreshRateMode::Notify)
    );
    assert_eq!(notify.display.refresh_rate, 60);
    assert!(notify.display.use_ref_rate);

    assert!(v.command("set-refresh-mode:force").is_none());
    let force = v.draft.build_profile().ok_or("force profile")?;
    assert_eq!(
        force.display.refresh_rate_mode,
        Some(ucc_core::DisplayRefreshRateMode::Force)
    );
    assert_eq!(force.display.refresh_rate, 60);
    assert!(force.display.use_ref_rate);
    let json = serde_json::to_string(&force)?;
    assert!(ucc_dbus::validate_profile_json(&json).is_ok());
    Ok(())
}
