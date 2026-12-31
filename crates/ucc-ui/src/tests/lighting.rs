// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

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
fn effect_gallery_animates_dynamic_modes_and_writes_hardware_effects() -> Result<()> {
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
                if Scene::is_hardware_supported(tab, code) {
                    let write = keyboard::write(&v).ok_or("missing hardware effect write")?;
                    match write {
                        Call::Text("SetKeyboardBacklightStatesJSON", _, payload) if tab == 0 => {
                            let val: Value = serde_json::from_str(&payload)?;
                            assert_eq!(val["hwEffect"]["code"], code);
                        }
                        Call::Text("SetLightbarSettingsJSON", _, payload) if tab != 0 => {
                            let val: Value = serde_json::from_str(&payload)?;
                            if tab == 1 {
                                assert_eq!(val["managed"], true);
                                assert_eq!(val["power_settings"]["ac"]["hw_effect"]["code"], code);
                            } else {
                                assert_eq!(val["lid_logo"]["enabled"], true);
                                assert_eq!(val["lid_logo"]["hw_effect"]["code"], code);
                                assert!(val["lid_logo"]["power_settings"].is_null());
                            }
                        }
                        other => {
                            return Err(
                                format!("unexpected call for {tab}/{code}: {other:?}").into()
                            )
                        }
                    }
                } else {
                    assert!(keyboard::write(&v).is_none());
                }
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
    assert!(Scene::is_hardware_supported(0, 52));
    assert!(!Scene::is_hardware_supported(0, 34));

    // Applying a keyboard hardware effect must preserve the selected effect instead of jumping back to 51.
    let mut v = vm(4, 0);
    assert!(v.command("fx:52").is_none());
    assert_eq!(v.draft.scenes[0].code, 52);
    let reply = crate::ipc::Update {
        version: v.draft.revision,
        result: Some(Ok("SetKeyboardBacklightStatesJSON".into())),
        light_form: Some("0-0".into()),
        ..Default::default()
    };
    v.apply(reply);
    assert_eq!(v.draft.scenes[0].code, 52);
    Ok(())
}

#[test]
fn keyboard_brightness_applies_without_zone_selection_and_logo_initializes_when_null() -> Result<()>
{
    // 1. Adjusting brightness on keyboard without selecting individual keys applies to all zones.
    let mut v = vm(4, 0);
    v.command("brightness-slider:180");
    let Some(Call::Text("SetKeyboardBacklightStatesJSON", _, payload)) = v.command("lights") else {
        return Err("missing keyboard brightness write".into());
    };
    let rows: Value = serde_json::from_str(&payload)?;
    assert!(rows
        .as_array()
        .is_some_and(|a| !a.is_empty() && a.iter().all(|r| r["brightness"] == 180)));

    // 2. Logo apply succeeds even when GetLightbarSettingsJSON has lid_logo: null or stale bat=false.
    let mut v = vm(4, 2);
    v.data.insert(
        "GetLightbarSettingsJSON",
        json!({"managed": false, "power_settings": {"ac": {}, "type_c": {}, "bat": {}}, "lid_logo": null}),
    );
    v.command("swatch:#00FFAA");
    v.command("brightness-slider:200");
    let Some(Call::Text("SetLightbarSettingsJSON", _, payload)) = v.command("lights") else {
        return Err("missing lid_logo write".into());
    };
    let val: Value = serde_json::from_str(&payload)?;
    assert_eq!(val["lid_logo"]["enabled"], true);
    assert_eq!(val["lid_logo"]["brightness"], 200);
    assert_eq!(val["lid_logo"]["color"], json!([0, 255, 170]));
    assert!(val["lid_logo"]["power_settings"].is_null());

    // 3. Lightbar notification reaction toggle + mode + welcome_anim emit exact uccd fields.
    let mut v = vm(4, 1);
    v.data.insert(
        "GetLightbarSettingsJSON",
        json!({
            "managed": true,
            "silent_mode": false,
            "welcome_anim": false,
            "power_settings": {
                "ac": {"enabled": true, "brightness_val": 255, "mode": "Pulse (stays off)", "color_mode": [255, 255, 255]},
                "type_c": {"enabled": true, "brightness_val": 100, "mode": "Flash (stays off)", "color_mode": [255, 255, 255]},
                "bat": {"enabled": true, "brightness_val": 50, "mode": "Pulse (stays on)", "color_mode": [255, 255, 255]}
            }
        }),
    );
    assert!(crate::keyboard::lightbar_notify(&v, 1));
    assert_eq!(crate::keyboard::lightbar_mode(&v, 1), "Pulse (stays off)");
    v.command("lb-mode:0");
    v.command("lb-welcome");
    v.command("swatch:#8FB5FF");
    v.command("brightness-slider:255");
    let Some(Call::Text("SetLightbarSettingsJSON", _, payload)) = v.command("lights") else {
        return Err("missing lightbar write".into());
    };
    let val: Value = serde_json::from_str(&payload)?;
    assert_eq!(val["silent_mode"], false);
    assert_eq!(val["welcome_anim"], true);
    assert_eq!(val["power_settings"]["ac"]["enabled"], true);
    assert_eq!(val["power_settings"]["ac"]["mode"], "Pulse (stays on)");
    assert_eq!(
        val["power_settings"]["ac"]["color_mode"],
        json!([143, 181, 255])
    );

    // 4. Turning notification reaction OFF on lightbar sets silent_mode=true and upgrades stays-off to stays-on.
    v.command("lb-mode:1");
    v.command("lb-notify");
    assert!(!crate::keyboard::lightbar_notify(&v, 1));
    let Some(Call::Text("SetLightbarSettingsJSON", _, payload)) = v.command("lights") else {
        return Err("missing lightbar silent write".into());
    };
    let val: Value = serde_json::from_str(&payload)?;
    assert_eq!(val["silent_mode"], true);
    assert_eq!(val["power_settings"]["ac"]["mode"], "Pulse (stays on)");

    // 5. Lid logo notification reaction toggle expands mode + welcome_anim and populates lid_logo.power_settings.
    let mut v = vm(4, 2);
    v.data.insert(
        "GetLightbarSettingsJSON",
        json!({
            "managed": true,
            "power_settings": {"ac": {}, "type_c": {}, "bat": {}},
            "lid_logo": {"enabled": true, "brightness": 255, "color": [255, 255, 255], "notify_enabled": false, "silent_mode": true}
        }),
    );
    assert!(!crate::keyboard::lightbar_notify(&v, 2));
    v.command("lb-notify");
    v.command("lb-mode:3");
    v.command("lb-welcome");
    let Some(Call::Text("SetLightbarSettingsJSON", _, payload)) = v.command("lights") else {
        return Err("missing lid_logo notify write".into());
    };
    let val: Value = serde_json::from_str(&payload)?;
    assert_eq!(val["lid_logo"]["notify_enabled"], true);
    assert_eq!(val["lid_logo"]["silent_mode"], false);
    assert_eq!(val["lid_logo"]["welcome_anim"], true);
    assert_eq!(val["lid_logo"]["power_settings"]["ac"]["mode"], "Rainbow");
    Ok(())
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
    assert!(v.draft.keymap.is_none());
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

#[test]
fn notifications_humanize_deduplicate_filter_dismiss_and_clear() {
    let mut v = vm(8, 0);
    v.pref.english = false;
    for _ in 0..3 {
        v.apply(Update {
            connected: true,
            result: Some(Ok("SetLightbarSettingsJSON".into())),
            ..Default::default()
        });
    }
    assert_eq!(v.events.len(), 1);
    assert_eq!(v.events[0].count, 3);
    assert_eq!(v.events[0].severity, crate::model::EventSeverity::Success);
    assert_eq!(v.events[0].source, "Подсветка");
    assert!(!v.events[0].title.contains("SetLightbarSettingsJSON"));

    v.apply(Update {
        connected: true,
        result: Some(Err("dbus timeout".into())),
        ..Default::default()
    });
    assert_eq!(v.events.len(), 2);
    assert_eq!(v.events[0].severity, crate::model::EventSeverity::Error);
    assert_eq!(v.events[0].detail, "dbus timeout");

    let err_id = v.events[0].id;
    assert!(v.command("event-filter:1").is_none());
    assert_eq!(v.event_filter, 1);
    assert!(v.command(&format!("event-dismiss:{err_id}")).is_none());
    assert_eq!(v.events.len(), 1);
    assert!(v.command("events-clear").is_none());
    assert!(v.events.is_empty());
    assert_eq!(v.event_filter, 0);
    assert!(!v.has_unread);
}

#[test]
fn keyboard_apply_works_without_zone_selection_or_staged_edit() {
    let mut v = vm(4, 0);
    assert!(v.draft.zones.is_empty());
    assert!(v.draft.keymap.is_none());
    assert!(!v.draft.fields.contains_key("rgb0-0"));
    assert!(!v.draft.fields.contains_key("level0-0"));
    assert!(matches!(
        v.command("lights"),
        Some(Call::Text("SetKeyboardBacklightStatesJSON", "json", _))
    ));
}

#[test]
fn boot_flash_save_and_read_commands_and_summary() {
    let mut v = vm(4, 0);
    assert!(matches!(
        v.command("boot-flash-read"),
        Some(Call::Read("GetHardwareBootLightingJSON"))
    ));
    let Some(Call::Text("SaveHardwareBootLightingJSON", "json", payload)) =
        v.command("boot-flash-save")
    else {
        panic!("expected SaveHardwareBootLightingJSON for keyboard boot flash");
    };
    let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["target"], "keyboard");
    assert_eq!(parsed["enabled"], true);
    assert_eq!(parsed["hw_effect"]["code"], 1);

    v.data.insert(
        "GetHardwareBootLightingJSON",
        json!({
            "keyboard": {
                "live_0x88": {
                    "ctrl": 3,
                    "effect_code": 3,
                    "speed_raw": 5,
                    "brightness_raw": 50,
                    "color_arg": 8,
                    "direction": 1,
                    "raw_hex": "88 03 03 05 32 08 01 00"
                },
                "saved": {
                    "enabled": true,
                    "timeout": 4,
                    "hw_effect": { "code": 3, "speed": 3 }
                }
            }
        }),
    );
    let summary = crate::keyboard::boot_flash_summary(&v, 0);
    assert!(summary.contains("0x03"));
    assert!(summary.contains("88 03 03 05 32 08 01 00"));
    assert!(summary.contains("Зашито"));
}
