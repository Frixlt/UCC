// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::json;
#[cfg(unix)]
use std::fs;
use std::sync::Arc;
use ucc_core::KeyboardBacklightState;
#[cfg(unix)]
use ucc_hardware::ScopedSysfs;
use ucc_lighting::{
    KeyboardBacklightController, KeyboardCapabilities, LightbarCapabilities, LightbarController,
    LightingError, LightingOp, MockLightingTransport, RgbColor, SysfsLedTransport,
    MECHREVO_ENTER_LED_ID, MECHREVO_EXPECTED_ZONES, MECHREVO_LCTRL_LED_ID, MECHREVO_LSHIFT_LED_ID,
};

#[cfg(unix)]
#[test]
fn keyboard_reports_a_failed_buffer_release() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir
        .path()
        .join("sys/devices/platform/tuxedo_keyboard/leds/rgb:kbd_backlight");
    let ctrl = base.join("device/controls");
    fs::create_dir_all(&ctrl).unwrap();
    fs::create_dir(ctrl.join("buffer_input")).unwrap();
    fs::write(base.join("max_brightness"), "255").unwrap();
    fs::write(base.join("brightness"), "0").unwrap();
    fs::write(base.join("multi_intensity"), "0 0 0").unwrap();
    let mut controller = KeyboardBacklightController::new(Arc::new(SysfsLedTransport::new(
        Arc::new(ScopedSysfs::with_root(dir.path())),
        dir.path(),
    )));
    controller.init().unwrap();
    let state = KeyboardBacklightState {
        brightness: 99,
        red: 255,
        green: 0,
        blue: 0,
    };
    assert!(
        controller.apply_states(&[state]).is_err(),
        "buffer toggles failed, but apply reported success"
    );
    assert!(controller.current_states().is_empty());
}

#[test]
fn keyboard_propagates_buffer_enable_mid_write_and_release_failures() {
    let caps = Some(KeyboardCapabilities {
        zones: 2,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0, 1],
    });
    let st = KeyboardBacklightState {
        brightness: 120,
        red: 10,
        green: 20,
        blue: 30,
    };

    // 1. Enable failure aborts immediately without zone writes
    let mock = Arc::new(MockLightingTransport::new());
    mock.set_keyboard_caps(caps.clone());
    let mut kbd = KeyboardBacklightController::new(Arc::clone(&mock) as _);
    kbd.init().unwrap();
    mock.set_fail_on_buffer_input(true, false);
    assert!(matches!(
        kbd.apply_states(&[st]),
        Err(LightingError::WriteFailed(_))
    ));
    assert!(mock.ops().is_empty());

    // 2. Final release failure still fails apply_states (and does not record current_states)
    mock.clear_ops();
    mock.set_fail_on_buffer_input(false, true);
    assert!(matches!(
        kbd.apply_states(&[st]),
        Err(LightingError::WriteFailed(_))
    ));
    assert!(kbd.current_states().is_empty());
}

#[test]
fn lightbar_reports_failure_to_apply_managed_settings_and_recovers_on_retry_and_resume() {
    let transport = Arc::new(MockLightingTransport::new());
    transport.set_lightbar_caps(Some(LightbarCapabilities {
        zones: 1,
        max_brightness: 255,
    }));
    transport.set_fail_on_lightbar_write(true);
    let mut controller = LightbarController::new(Arc::clone(&transport) as _);
    let result = controller.configure(&json!({"managed": true, "welcome_anim": true}));
    assert!(
        result.is_err(),
        "{result:?} with status {}",
        controller.status_json()
    );
    assert_eq!(controller.status_json()["ok"], false);

    // Clear fault, retry apply_current -> succeeds & status.ok=true
    transport.set_fail_on_lightbar_write(false);
    transport.clear_ops();
    controller.apply_current().unwrap();
    assert_eq!(controller.status_json()["ok"], true);

    // Trigger welcome / verify resume restores idle without triggering welcome again
    transport.clear_ops();
    controller.on_resume().unwrap();
    assert!(!controller.is_animating());
    assert!(transport
        .ops()
        .iter()
        .any(|op| matches!(op, LightingOp::WriteLightbarBrightness(255))));
}

#[test]
fn mechrevo_126_zone_profile_preserves_physical_led_ids_when_a_zone_is_missing() {
    let mock = Arc::new(MockLightingTransport::new());
    // Simulate hardware with 125 zones where LED ID 20 is missing (between LCtrl 0 and LShift 21 / Enter 56)
    let led_ids: Vec<u32> = (0..MECHREVO_EXPECTED_ZONES as u32)
        .filter(|&id| id != 20)
        .collect();
    mock.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: led_ids.len(),
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: led_ids.clone(),
    }));

    let mut profile_states = vec![
        KeyboardBacklightState {
            brightness: 200,
            red: 0,
            green: 0,
            blue: 0,
        };
        MECHREVO_EXPECTED_ZONES
    ];
    profile_states[MECHREVO_LCTRL_LED_ID as usize].red = 11;
    profile_states[MECHREVO_LSHIFT_LED_ID as usize].green = 22;
    profile_states[MECHREVO_ENTER_LED_ID as usize].blue = 33;

    let mut kbd = KeyboardBacklightController::new(Arc::clone(&mock) as _);
    kbd.init().unwrap();
    kbd.apply_states(&profile_states).unwrap();

    let written = mock
        .ops()
        .into_iter()
        .find_map(|op| match op {
            LightingOp::WriteKeyboardZones(colors) => Some(colors),
            _ => None,
        })
        .unwrap();

    let pos_lctrl = led_ids
        .iter()
        .position(|&id| id == MECHREVO_LCTRL_LED_ID)
        .unwrap();
    let pos_lshift = led_ids
        .iter()
        .position(|&id| id == MECHREVO_LSHIFT_LED_ID)
        .unwrap();
    let pos_enter = led_ids
        .iter()
        .position(|&id| id == MECHREVO_ENTER_LED_ID)
        .unwrap();

    assert_eq!(written[pos_lctrl], RgbColor::new(11, 0, 0));
    assert_eq!(written[pos_lshift], RgbColor::new(0, 22, 0));
    assert_eq!(written[pos_enter], RgbColor::new(0, 0, 33));
}

#[cfg(unix)]
#[test]
fn compact_keyboard_update_preserves_unmentioned_zone_colors() {
    let dir = tempfile::tempdir().unwrap();
    let leds = dir.path().join("sys/devices/platform/tuxedo_keyboard/leds");
    for suffix in ["", "_1"] {
        let zone = leds.join(format!("rgb:kbd_backlight{suffix}"));
        fs::create_dir_all(&zone).unwrap();
        fs::write(zone.join("max_brightness"), "255").unwrap();
        fs::write(zone.join("brightness"), "20").unwrap();
        fs::write(zone.join("multi_intensity"), "0 20 0").unwrap();
    }
    let transport = Arc::new(SysfsLedTransport::new(
        Arc::new(ScopedSysfs::with_root(dir.path())),
        dir.path(),
    ));
    let mut keyboard = KeyboardBacklightController::new(transport);
    keyboard.init().unwrap();
    keyboard
        .apply_states(&[KeyboardBacklightState {
            brightness: 20,
            red: 255,
            green: 0,
            blue: 0,
        }])
        .unwrap();
    assert_eq!(
        fs::read_to_string(leds.join("rgb:kbd_backlight_1/multi_intensity")).unwrap(),
        "0 20 0"
    );
}

#[cfg(unix)]
#[test]
fn sysfs_keyboard_readback_sorts_zones_numerically_and_hydrates_controller() {
    let dir = tempfile::tempdir().unwrap();
    let hid_leds = dir
        .path()
        .join("sys/bus/hid/drivers/tuxedo-keyboard-ite/0003:048D:600B.0001/leds");
    let sys_leds = dir.path().join("sys/class/leds");
    fs::create_dir_all(&sys_leds).unwrap();
    for id in 0..=10_u32 {
        let name = if id == 0 {
            "rgb:kbd_backlight".to_string()
        } else {
            format!("rgb:kbd_backlight_{id}")
        };
        let zone = hid_leds.join(&name);
        fs::create_dir_all(&zone).unwrap();
        fs::write(zone.join("max_brightness"), "50").unwrap();
        fs::write(zone.join("brightness"), "32").unwrap();
        fs::write(zone.join("multi_intensity"), format!("{id} 10 20")).unwrap();
        // Deliberately populate sys/class/leds out of lexicographical order too (`_10` before `_2`)
        let link = sys_leds.join(&name);
        fs::create_dir_all(&link).unwrap();
        fs::write(link.join("brightness"), "32").unwrap();
        fs::write(link.join("multi_intensity"), format!("{id} 10 20")).unwrap();
    }

    let transport = Arc::new(SysfsLedTransport::new(
        Arc::new(ScopedSysfs::with_root(dir.path())),
        dir.path(),
    ));
    let mut kb = KeyboardBacklightController::new(transport);
    kb.init().unwrap();
    assert!(kb.current_states().is_empty());
    kb.hydrate_from_hardware();
    let states = kb.current_states();
    assert_eq!(states.len(), 11);
    for (idx, st) in states.iter().enumerate() {
        assert_eq!(st.brightness, 32);
        assert_eq!(
            st.red, idx as u8,
            "zone {idx} order corrupted by lexical sort"
        );
        assert_eq!(st.green, 10);
        assert_eq!(st.blue, 20);
    }
}

#[test]
fn sysfs_write_keyboard_zones_commits_brightness_after_multi_intensity() {
    use ucc_hardware::MockSysfs;

    let sysfs = Arc::new(MockSysfs::new());
    let base = std::path::PathBuf::from("/sys/bus/hid/drivers/ite_8291/0003:048D:600B.0004/leds");
    for suffix in ["", "_1", "_2", "_3"] {
        let p = base.join(format!("rgb:kbd_backlight{suffix}"));
        sysfs.set_file(p.join("max_brightness"), "50\n");
        sysfs.set_file(p.join("brightness"), "32\n");
        sysfs.set_file(p.join("multi_intensity"), "0 0 0\n");
    }
    let buf_path = base.join("rgb:kbd_backlight/device/controls/buffer_input");
    sysfs.set_file(&buf_path, "0\n");

    let transport = Arc::new(SysfsLedTransport::new(Arc::clone(&sysfs) as _, "/"));
    let mut kbd = KeyboardBacklightController::new(transport);
    kbd.init().unwrap();
    sysfs.clear_journal();

    let states: Vec<KeyboardBacklightState> = (0..4)
        .map(|i| KeyboardBacklightState {
            brightness: 31,
            red: (i * 50) as u8,
            green: 10,
            blue: 200,
        })
        .collect();
    kbd.apply_states(&states).unwrap();

    let journal = sysfs.journal();
    let entries: Vec<(std::path::PathBuf, String)> =
        journal.into_iter().map(|w| (w.path, w.content)).collect();

    assert_eq!(entries.first(), Some(&(buf_path.clone(), "1".to_string())));
    assert_eq!(entries.last(), Some(&(buf_path, "0".to_string())));

    // After the initial brightness pass, every zone must write multi_intensity and then commit brightness=31 before buffer_input=0.
    let commit_slice = &entries[5..entries.len() - 1];
    assert_eq!(commit_slice.len(), 8);
    for (idx, chunk) in commit_slice.as_chunks::<2>().0.iter().enumerate() {
        let suffix = if idx == 0 {
            String::new()
        } else {
            format!("_{idx}")
        };
        let zone = base.join(format!("rgb:kbd_backlight{suffix}"));
        assert_eq!(chunk[0].0, zone.join("multi_intensity"));
        assert_eq!(chunk[1], (zone.join("brightness"), "31".to_string()));
    }
}

#[test]
fn keyboard_apply_states_rolls_back_brightness_on_zone_failure() {
    let mock = Arc::new(MockLightingTransport::new());
    mock.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 2,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0, 1],
    }));

    let mut kbd = KeyboardBacklightController::new(
        Arc::clone(&mock) as Arc<dyn ucc_lighting::LightingTransport>
    );
    kbd.init().expect("init keyboard");

    let initial = [
        KeyboardBacklightState {
            brightness: 80,
            red: 10,
            green: 20,
            blue: 30,
        },
        KeyboardBacklightState {
            brightness: 80,
            red: 40,
            green: 50,
            blue: 60,
        },
    ];
    kbd.apply_states(&initial).expect("apply initial states");
    assert_eq!(mock.read_keyboard_brightness_state(), Some(80));

    mock.clear_ops();
    mock.set_fail_on_keyboard_zones(true);

    let err = kbd
        .apply_states(&[KeyboardBacklightState {
            brightness: 220,
            red: 255,
            green: 0,
            blue: 0,
        }])
        .unwrap_err();
    assert!(matches!(err, LightingError::WriteFailed(_)));

    assert_eq!(
        mock.ops(),
        vec![
            LightingOp::SetBufferInput(true),
            LightingOp::WriteKeyboardBrightness(220),
            LightingOp::WriteKeyboardBrightness(80),
            LightingOp::SetBufferInput(false),
        ]
    );
    assert_eq!(mock.read_keyboard_brightness_state(), Some(80));
    assert_eq!(kbd.current_states(), &initial);
}

#[test]
fn keyboard_apply_states_json_and_profile_json_validation() {
    let mock = Arc::new(MockLightingTransport::new());
    let mut kbd = KeyboardBacklightController::new(
        Arc::clone(&mock) as Arc<dyn ucc_lighting::LightingTransport>
    );

    // Before init (no capabilities): default states JSON is "[]" and apply fails with Unavailable.
    assert_eq!(kbd.build_default_states_json(), "[]");
    assert!(matches!(
        kbd.apply_states_json(r#"[{"brightness":10,"red":1,"green":2,"blue":3}]"#),
        Err(LightingError::Unavailable)
    ));

    mock.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 2,
        max_brightness: 50,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0, 1],
    }));
    kbd.init().expect("init keyboard");

    // build_default_states_json produces one state per zone capped at max_brightness.
    let defaults_json = kbd.build_default_states_json();
    let parsed_defaults: serde_json::Value =
        serde_json::from_str(&defaults_json).expect("valid default states json");
    assert_eq!(
        parsed_defaults,
        json!([
            { "brightness": 50, "red": 255, "green": 255, "blue": 255 },
            { "brightness": 50, "red": 255, "green": 255, "blue": 255 }
        ])
    );
    kbd.apply_states_json(&defaults_json)
        .expect("apply default states json");
    assert_eq!(kbd.current_states().len(), 2);

    // Malformed and empty JSON rejected for apply_states_json.
    for bad in ["{not valid", r#"{"brightness":10}"#, "[]"] {
        assert!(matches!(
            kbd.apply_states_json(bad),
            Err(LightingError::InvalidConfig(_))
        ));
    }

    // Out-of-range brightness and RGB channels are clamped cleanly.
    kbd.apply_states_json(
        r#"[
            {"brightness": -10, "red": -5, "green": 300, "blue": 100},
            {"brightness": 999, "red": 500, "green": -1, "blue": 42}
        ]"#,
    )
    .expect("clamped states json");
    assert_eq!(
        kbd.current_states(),
        &[
            KeyboardBacklightState {
                brightness: 0,
                red: 0,
                green: 255,
                blue: 100,
            },
            KeyboardBacklightState {
                brightness: 0,
                red: 255,
                green: 0,
                blue: 42,
            },
        ]
    );

    // Profile JSON validation: malformed, missing "states", empty "states", non-array "states".
    for bad_profile in [
        "not json",
        "{}",
        r#"{"states":[]}"#,
        r#"{"states":"invalid"}"#,
    ] {
        assert!(matches!(
            kbd.apply_profile_keyboard_json(bad_profile),
            Err(LightingError::InvalidConfig(_))
        ));
    }

    // Valid profile JSON applies and clamps brightness to max_brightness (50).
    kbd.apply_profile_keyboard_json(
        r#"{"states":[{"brightness":999,"red":12,"green":34,"blue":56}]}"#,
    )
    .expect("apply valid profile json");
    assert_eq!(
        kbd.current_states()[0],
        KeyboardBacklightState {
            brightness: 50,
            red: 12,
            green: 34,
            blue: 56,
        }
    );
}

#[test]
fn lightbar_low_nonzero_brightness_floors_to_one_and_keyboard_clamps_current_states() {
    // 1. LightbarController: non-zero brightness_val (1 out of 255) with max_brightness=50
    //    must clamp to >= 1 instead of rounding down to 0 and extinguishing the bar.
    let lb_mock = Arc::new(MockLightingTransport::new());
    lb_mock.set_lightbar_caps(Some(LightbarCapabilities {
        zones: 4,
        max_brightness: 50,
    }));
    let mut lb = LightbarController::new(Arc::clone(&lb_mock) as _);
    lb.configure(&json!({
        "managed": true,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 1,
                "mode": "Pulse (stays on)",
                "color_mode": [255, 255, 255]
            }
        }
    }))
    .expect("configure dim lightbar");
    assert!(lb.trigger(true));
    assert!(
        lb_mock
            .ops()
            .contains(&LightingOp::WriteLightbarBrightness(1)),
        "Non-zero lightbar brightness must floor to 1, got ops: {:?}",
        lb_mock.ops()
    );

    lb_mock.clear_ops();
    lb.configure(&json!({
        "managed": true,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 0,
                "mode": "Pulse (stays on)",
                "color_mode": [255, 255, 255]
            }
        }
    }))
    .expect("configure zero lightbar");
    assert!(!lb.trigger(true));
    assert!(
        lb_mock
            .ops()
            .contains(&LightingOp::WriteLightbarBrightness(0)),
        "Explicit zero brightness must still write 0"
    );

    // 2. KeyboardBacklightController::apply_states must store brightness clamped to max_brightness
    //    in current_states for both full and partial zone slices.
    let kbd_mock = Arc::new(MockLightingTransport::new());
    kbd_mock.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 2,
        max_brightness: 50,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0, 1],
    }));
    let mut kbd = KeyboardBacklightController::new(Arc::clone(&kbd_mock) as _);
    kbd.init().expect("init keyboard");

    kbd.apply_states(&[
        KeyboardBacklightState {
            brightness: 200,
            red: 10,
            green: 20,
            blue: 30,
        },
        KeyboardBacklightState {
            brightness: 180,
            red: 40,
            green: 50,
            blue: 60,
        },
    ])
    .expect("apply full unclamped states");
    assert_eq!(kbd.current_states()[0].brightness, 50);
    assert_eq!(kbd.current_states()[1].brightness, 50);

    kbd.apply_states(&[KeyboardBacklightState {
        brightness: 120,
        red: 1,
        green: 2,
        blue: 3,
    }])
    .expect("apply partial unclamped state");
    assert_eq!(kbd.current_states()[0].brightness, 50);
    assert_eq!(kbd.current_states()[1].brightness, 50);
}

#[test]
fn w16_07_08_10_lightbar_probe_retry_pending_front_off_and_keyboard_changed_error() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use ucc_lighting::{
        KeyboardCapabilities, LightbarCapabilities, LightbarController, LightingError,
        LightingTransport, RgbColor,
    };

    struct FaultyLightbarTransport {
        fail_has_lid_logo: AtomicBool,
        fail_front_write: AtomicBool,
        kbd_color: std::sync::Mutex<RgbColor>,
        front_brightness_writes: std::sync::Mutex<Vec<u32>>,
        lid_logo_writes: std::sync::Mutex<Vec<bool>>,
    }

    impl LightingTransport for FaultyLightbarTransport {
        fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
            Ok(None)
        }
        fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
            Ok(Some(200))
        }
        fn write_keyboard_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
            Err(LightingError::Unavailable)
        }
        fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
            Ok(())
        }
        fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
            Ok(vec![*self.kbd_color.lock().unwrap()])
        }
        fn write_keyboard_zones(&self, _colors: &[RgbColor]) -> Result<(), LightingError> {
            Err(LightingError::Unavailable)
        }
        fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
            Ok(Some(LightbarCapabilities {
                zones: 4,
                max_brightness: 255,
            }))
        }
        fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
            if self.fail_front_write.load(Ordering::SeqCst) {
                return Err(LightingError::WriteFailed("front fail".into()));
            }
            self.front_brightness_writes
                .lock()
                .unwrap()
                .push(brightness);
            Ok(())
        }
        fn write_lightbar_color(&self, _color: RgbColor) -> Result<(), LightingError> {
            if self.fail_front_write.load(Ordering::SeqCst) {
                return Err(LightingError::WriteFailed("front color fail".into()));
            }
            Ok(())
        }
        fn has_lid_logo(&self) -> Result<bool, LightingError> {
            if self.fail_has_lid_logo.load(Ordering::SeqCst) {
                return Err(LightingError::WriteFailed("transient probe err".into()));
            }
            Ok(true)
        }
        fn write_lid_logo(
            &self,
            enabled: bool,
            _color: RgbColor,
            _brightness: u8,
        ) -> Result<(), LightingError> {
            self.lid_logo_writes.lock().unwrap().push(enabled);
            Ok(())
        }
    }

    let tr = Arc::new(FaultyLightbarTransport {
        fail_has_lid_logo: AtomicBool::new(true),
        fail_front_write: AtomicBool::new(false),
        kbd_color: std::sync::Mutex::new(RgbColor::new(100, 100, 100)),
        front_brightness_writes: std::sync::Mutex::new(Vec::new()),
        lid_logo_writes: std::sync::Mutex::new(Vec::new()),
    });

    // W16-07: transient has_lid_logo failure during new()/discover() must be retried on configure().
    let mut lb = LightbarController::new(Arc::clone(&tr) as _);
    assert_eq!(lb.status_json()["hasLidLogo"], false);
    tr.fail_has_lid_logo.store(false, Ordering::SeqCst);
    lb.configure(&json!({
        "managed": true,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 200,
                "mode": "Pulse (stays on)",
                "color_mode": "Auto"
            }
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 255,
            "color_mode": "Auto"
        }
    }))
    .expect("configure retries has_lid_logo");
    assert_eq!(lb.status_json()["hasLidLogo"], true);
    assert_eq!(*tr.lid_logo_writes.lock().unwrap(), vec![true]);

    // W16-10: keyboard_changed must preserve front-bar error even when lid_logo succeeds.
    *tr.kbd_color.lock().unwrap() = RgbColor::new(200, 50, 10);
    tr.fail_front_write.store(true, Ordering::SeqCst);
    lb.keyboard_changed();
    let st = lb.status_json();
    assert_eq!(
        st["ok"], false,
        "keyboard_changed must retain front-bar ok=false even when lid logo succeeds"
    );
    assert!(
        !st["error"].as_str().unwrap_or("").is_empty(),
        "keyboard_changed must retain front-bar error even when lid logo succeeds, got {st:?}"
    );

    // W16-08: managed true -> false with failed front turn-off must retry via apply_current().
    let err = lb.configure(&json!({
        "managed": false,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 200,
                "mode": "Pulse (stays on)",
                "color_mode": "Auto"
            }
        }
    }));
    assert!(err.is_err());
    tr.front_brightness_writes.lock().unwrap().clear();
    tr.fail_front_write.store(false, Ordering::SeqCst);
    lb.apply_current().expect("retry pending front off");
    assert!(
        tr.front_brightness_writes.lock().unwrap().contains(&0),
        "apply_current must retry pending front-bar shutdown after failed managed->false"
    );
}

#[test]
fn w16_09_keyboard_restore_hardware_state_uses_current_states_brightness_fallback() {
    struct NoBrightnessReadbackTransport(Arc<MockLightingTransport>);
    impl ucc_lighting::LightingTransport for NoBrightnessReadbackTransport {
        fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
            self.0.detect_keyboard()
        }
        fn set_keyboard_buffer_input(&self, enabled: bool) -> Result<(), LightingError> {
            self.0.set_keyboard_buffer_input(enabled)
        }
        fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
            self.0.write_keyboard_brightness(brightness)
        }
        fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError> {
            self.0.write_keyboard_zones(colors)
        }
        fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
            // Force fallback to self.current_states.first().map(|s| s.brightness as u32)
            Ok(None)
        }
        fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
            self.0.read_keyboard_colors()
        }
        fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
            self.0.detect_lightbar()
        }
        fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
            self.0.write_lightbar_brightness(brightness)
        }
        fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
            self.0.write_lightbar_color(rgb)
        }
        fn has_lid_logo(&self) -> Result<bool, LightingError> {
            self.0.has_lid_logo()
        }
        fn write_lid_logo(
            &self,
            enabled: bool,
            rgb: RgbColor,
            brightness: u8,
        ) -> Result<(), LightingError> {
            self.0.write_lid_logo(enabled, rgb, brightness)
        }
    }

    let mock = Arc::new(MockLightingTransport::new());
    mock.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 2,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0, 1],
    }));
    let transport = Arc::new(NoBrightnessReadbackTransport(Arc::clone(&mock)));
    let mut kbd = KeyboardBacklightController::new(transport as _);
    kbd.init().expect("init");
    kbd.apply_states(&[
        KeyboardBacklightState {
            brightness: 180,
            red: 10,
            green: 20,
            blue: 30,
        },
        KeyboardBacklightState {
            brightness: 180,
            red: 40,
            green: 50,
            blue: 60,
        },
    ])
    .expect("apply initial");

    // Invoke restore_hardware_state() directly while zone write fails and read_keyboard_brightness
    // returns Ok(None), proving restore_hardware_state falls back to current_states brightness 180.
    mock.clear_ops();
    mock.set_fail_on_keyboard_zones(true);
    let err = kbd.restore_hardware_state(&ucc_lighting::KeyboardHardwareSnapshot {
        brightness: Some(90),
        colors: vec![RgbColor::new(1, 2, 3), RgbColor::new(4, 5, 6)],
        states: vec![],
    });
    assert!(err.is_err());
    let ops = mock.ops();
    assert!(
        ops.contains(&LightingOp::WriteKeyboardBrightness(90))
            && ops.contains(&LightingOp::WriteKeyboardBrightness(180)),
        "restore_hardware_state must write snapshot brightness 90 then roll back to current_states fallback 180, got {ops:?}"
    );
}

#[test]
fn w17_10_11_12_13_lightbar_probe_errors_rollback_resume_and_shutdown() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use ucc_lighting::LightingTransport;

    struct W17LightbarTransport {
        fail_detect: AtomicBool,
        fail_has_lid_logo: AtomicBool,
        fail_front_write: AtomicBool,
        front_brightness_writes: std::sync::Mutex<Vec<u32>>,
        lid_logo_writes: std::sync::Mutex<Vec<bool>>,
    }

    impl LightingTransport for W17LightbarTransport {
        fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
            Ok(None)
        }
        fn write_keyboard_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_keyboard_zones(&self, _zones: &[RgbColor]) -> Result<(), LightingError> {
            Ok(())
        }
        fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
            Ok(())
        }
        fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
            Ok(vec![RgbColor::new(100, 100, 100)])
        }
        fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
            if self.fail_detect.load(Ordering::SeqCst) {
                return Err(LightingError::WriteFailed("detect fail".into()));
            }
            Ok(Some(LightbarCapabilities {
                zones: 1,
                max_brightness: 255,
            }))
        }
        fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
            if self.fail_front_write.load(Ordering::SeqCst) {
                return Err(LightingError::WriteFailed("front br fail".into()));
            }
            self.front_brightness_writes
                .lock()
                .unwrap()
                .push(brightness);
            Ok(())
        }
        fn write_lightbar_color(&self, _color: RgbColor) -> Result<(), LightingError> {
            if self.fail_front_write.load(Ordering::SeqCst) {
                return Err(LightingError::WriteFailed("front color fail".into()));
            }
            Ok(())
        }
        fn has_lid_logo(&self) -> Result<bool, LightingError> {
            if self.fail_has_lid_logo.load(Ordering::SeqCst) {
                return Err(LightingError::WriteFailed("lid logo probe fail".into()));
            }
            Ok(true)
        }
        fn write_lid_logo(
            &self,
            enabled: bool,
            _color: RgbColor,
            _brightness: u8,
        ) -> Result<(), LightingError> {
            self.lid_logo_writes.lock().unwrap().push(enabled);
            Ok(())
        }
    }

    let tr = Arc::new(W17LightbarTransport {
        fail_detect: AtomicBool::new(false),
        fail_has_lid_logo: AtomicBool::new(true),
        fail_front_write: AtomicBool::new(false),
        front_brightness_writes: std::sync::Mutex::new(Vec::new()),
        lid_logo_writes: std::sync::Mutex::new(Vec::new()),
    });

    // W17-10: managed mode with lid_logo: Some(...) must NOT swallow has_lid_logo() probe failure.
    let mut lb = LightbarController::new(Arc::clone(&tr) as _);
    let managed_with_logo = json!({
        "managed": true,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 180,
                "mode": "Pulse (stays on)",
                "color_mode": "Auto"
            }
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 255,
            "color_mode": "Auto"
        }
    });
    assert!(
        lb.configure(&managed_with_logo).is_err(),
        "managed configure with lid_logo must fail when has_lid_logo probe fails"
    );
    assert_eq!(lb.status_json()["ok"], false);

    // Recover lid logo probe and succeed.
    tr.fail_has_lid_logo.store(false, Ordering::SeqCst);
    lb.apply_current()
        .expect("apply_current recovers after probe");
    assert_eq!(lb.status_json()["ok"], true);
    assert_eq!(*tr.lid_logo_writes.lock().unwrap(), vec![true]);

    // W17-11 & W17-12: managed true -> false fails (arms pending_front_off), then failed managed=true
    // + restore_config_preserving_error(prev) must keep pending_front_off armed for on_resume().
    tr.fail_front_write.store(true, Ordering::SeqCst);
    assert!(lb.configure(&json!({ "managed": false })).is_err());
    let prev_unmanaged = lb.settings().clone();
    assert!(!prev_unmanaged.managed);
    assert!(lb.configure(&managed_with_logo).is_err());
    lb.restore_config_preserving_error(prev_unmanaged);

    // on_resume() with detect failure must fail closed rather than silently succeeding.
    tr.fail_detect.store(true, Ordering::SeqCst);
    assert!(lb.on_resume().is_err());

    // Once hardware recovers, on_resume() must flush pending_front_off.
    tr.fail_detect.store(false, Ordering::SeqCst);
    tr.fail_front_write.store(false, Ordering::SeqCst);
    tr.front_brightness_writes.lock().unwrap().clear();
    lb.on_resume().expect("on_resume flushes pending_front_off");
    assert!(
        tr.front_brightness_writes.lock().unwrap().contains(&0),
        "on_resume must turn off front lightbar when pending_front_off is armed"
    );

    // W17-13: shutdown() must also turn off front lightbar when pending_front_off is armed.
    lb.configure(&managed_with_logo).expect("re-enable managed");
    tr.fail_front_write.store(true, Ordering::SeqCst);
    assert!(lb.configure(&json!({ "managed": false })).is_err());
    tr.fail_front_write.store(false, Ordering::SeqCst);
    tr.front_brightness_writes.lock().unwrap().clear();
    lb.shutdown().expect("shutdown flushes pending_front_off");
    assert!(
        tr.front_brightness_writes.lock().unwrap().contains(&0),
        "shutdown must turn off front lightbar when pending_front_off is armed"
    );
}
