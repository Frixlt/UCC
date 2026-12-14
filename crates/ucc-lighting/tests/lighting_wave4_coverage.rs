// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave 4 deterministic integration tests for `ucc-lighting` covering remaining
//! uncovered branches in `keyboard.rs`, `lightbar.rs`, `hid_transport.rs`, and `transport.rs`
//! using `MockLightingTransport`, `MockHidTransport`, and `MockSysfs` (zero host I/O).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use ucc_hardware::traits::Clock;
use ucc_hardware::MockSysfs;
use ucc_lighting::{
    HidDeviceInfo, KeyboardBacklightController, KeyboardCapabilities, KeyboardHardwareSnapshot,
    LightbarAnimation, LightbarCapabilities, LightbarController, LightbarPowerMode,
    LightbarSettings, LightingError, LightingOp, LightingTransport, MockHidTransport,
    MockLightingTransport, RgbColor, SysfsLedTransport, UniwillHidTransport,
    ITE_LIGHTBAR_PRODUCT_ID_4ZONE, ITE_VENDOR_ID, LIGHTBAR_FRONT_ZONES,
};

struct FakeClock {
    now: Mutex<Instant>,
    sys: Mutex<SystemTime>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            now: Mutex::new(Instant::now()),
            sys: Mutex::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        }
    }

    fn advance(&self, delta: Duration) {
        *self.now.lock().unwrap() += delta;
        *self.sys.lock().unwrap() += delta;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.now.lock().unwrap()
    }

    fn system_time(&self) -> SystemTime {
        *self.sys.lock().unwrap()
    }
}

struct ScriptedLightbarTransport {
    shared_zone_logo: AtomicBool,
    fail_brightness: AtomicBool,
    fail_lid_logo: AtomicBool,
    fail_lid_logo_after: AtomicUsize,
    lid_logo_calls: AtomicUsize,
    kbd_color: Mutex<RgbColor>,
    ops: Mutex<Vec<LightingOp>>,
}

impl ScriptedLightbarTransport {
    fn new(shared_zone_logo: bool) -> Self {
        Self {
            shared_zone_logo: AtomicBool::new(shared_zone_logo),
            fail_brightness: AtomicBool::new(false),
            fail_lid_logo: AtomicBool::new(false),
            fail_lid_logo_after: AtomicUsize::new(usize::MAX),
            lid_logo_calls: AtomicUsize::new(0),
            kbd_color: Mutex::new(RgbColor::new(10, 20, 30)),
            ops: Mutex::new(Vec::new()),
        }
    }

    fn set_kbd_color(&self, color: RgbColor) {
        *self.kbd_color.lock().unwrap() = color;
    }

    fn recorded_ops(&self) -> Vec<LightingOp> {
        self.ops.lock().unwrap().clone()
    }
}

impl LightingTransport for ScriptedLightbarTransport {
    fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
        Ok(None)
    }

    fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
        Ok(())
    }

    fn write_keyboard_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
        Ok(())
    }

    fn write_keyboard_zones(&self, _colors: &[RgbColor]) -> Result<(), LightingError> {
        Ok(())
    }

    fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
        Ok(vec![*self.kbd_color.lock().unwrap()])
    }

    fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
        Ok(Some(LightbarCapabilities {
            zones: LIGHTBAR_FRONT_ZONES,
            max_brightness: 255,
        }))
    }

    fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        self.ops
            .lock()
            .unwrap()
            .push(LightingOp::WriteLightbarBrightness(brightness));
        if self.fail_brightness.load(Ordering::SeqCst) {
            return Err(LightingError::WriteFailed(
                "injected lightbar brightness err".into(),
            ));
        }
        Ok(())
    }

    fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
        self.ops
            .lock()
            .unwrap()
            .push(LightingOp::WriteLightbarColor(rgb));
        Ok(())
    }

    fn has_lid_logo(&self) -> Result<bool, LightingError> {
        Ok(true)
    }

    fn lid_logo_off_extinguishes_front(&self) -> bool {
        !self.shared_zone_logo.load(Ordering::SeqCst)
    }

    fn write_lid_logo(
        &self,
        _enabled: bool,
        _rgb: RgbColor,
        _brightness: u8,
    ) -> Result<(), LightingError> {
        let call_idx = self.lid_logo_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_lid_logo.load(Ordering::SeqCst)
            || call_idx >= self.fail_lid_logo_after.load(Ordering::SeqCst)
        {
            return Err(LightingError::WriteFailed("injected lid logo err".into()));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 1. keyboard.rs: restore_hardware_state with None brightness & zone-failure rollback
// ---------------------------------------------------------------------------

#[test]
fn keyboard_restore_hardware_state_none_brightness_and_zone_failure_rollback() {
    let transport = Arc::new(MockLightingTransport::new());
    transport.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 2,
        max_brightness: 50,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: Vec::new(),
    }));
    // Seed an existing hardware brightness so read_keyboard_brightness returns Some(20).
    transport
        .write_keyboard_brightness(20)
        .expect("seed keyboard brightness");

    let mut ctrl = KeyboardBacklightController::new(Arc::clone(&transport) as _);
    ctrl.init().expect("init keyboard controller");

    // Case A: snapshot with brightness = None restores colors without touching brightness.
    let snap_no_brightness = KeyboardHardwareSnapshot {
        brightness: None,
        colors: vec![RgbColor::new(10, 20, 30), RgbColor::new(40, 50, 60)],
        states: Vec::new(),
    };
    ctrl.restore_hardware_state(&snap_no_brightness)
        .expect("restore without brightness should succeed");
    assert_eq!(
        transport.read_keyboard_brightness_state(),
        Some(20),
        "brightness must remain untouched when snapshot.brightness is None"
    );

    // Case B: snapshot with brightness = Some(45) where write_keyboard_zones fails ->
    // brightness must be rolled back to the previously observed 20.
    transport.set_fail_on_keyboard_zones(true);
    let snap_with_brightness = KeyboardHardwareSnapshot {
        brightness: Some(45),
        colors: vec![RgbColor::new(255, 0, 0), RgbColor::new(0, 255, 0)],
        states: Vec::new(),
    };
    let err = ctrl
        .restore_hardware_state(&snap_with_brightness)
        .expect_err("zone write failure must propagate");
    assert!(matches!(err, LightingError::WriteFailed(_)));
    assert_eq!(
        transport.read_keyboard_brightness_state(),
        Some(20),
        "failed zone restore must roll back brightness to previous hardware value"
    );
}

// ---------------------------------------------------------------------------
// 2. lightbar.rs: restore_config_preserving_error, merge_front_from_json, shutdown
// ---------------------------------------------------------------------------

#[test]
fn lightbar_restore_config_preserves_flash_off_merge_front_and_managed_shutdown() {
    // Exercise merge_front_from_json with a nested power_settings object (line 580).
    let mut settings = LightbarSettings::default();
    settings
        .merge_front_from_json(&json!({
            "managed": true,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 180,
                    "mode": "Flash (stays off)",
                    "color_mode": [17, 34, 51]
                }
            }
        }))
        .expect("merge_front_from_json should succeed");
    assert!(settings.managed);
    assert_eq!(settings.ac.mode, LightbarAnimation::Flash);

    let transport = Arc::new(ScriptedLightbarTransport::new(false));
    let clock = Arc::new(FakeClock::new());
    let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
    ctrl.discover();
    ctrl.set_power_mode(LightbarPowerMode::Ac);

    // Restore a managed Flash profile via restore_config_preserving_error (hits lines 750-751).
    ctrl.restore_config_preserving_error(settings);
    assert!(
        ctrl.is_flash_off(),
        "restoring a managed Flash profile must mark flash_off = true"
    );

    // Configure managed profile and verify managed shutdown turns off front lightbar (line 952).
    ctrl.configure(&json!({
        "managed": true,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 180,
                "mode": "Pulse (stays on)",
                "color_mode": [17, 34, 51]
            }
        }
    }))
    .expect("configure managed pulse");
    ctrl.shutdown().expect("managed shutdown should succeed");
    assert!(
        transport
            .recorded_ops()
            .iter()
            .any(|op| matches!(op, LightingOp::WriteLightbarBrightness(0))),
        "shutdown must write brightness 0"
    );
}

#[test]
fn lightbar_keyboard_changed_updates_auto_lid_logo_and_handles_errors() {
    let transport = Arc::new(ScriptedLightbarTransport::new(false));
    let clock = Arc::new(FakeClock::new());
    let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
    ctrl.discover();
    ctrl.set_power_mode(LightbarPowerMode::Ac);

    // Front uses fixed custom color (front_applied stays false on keyboard_changed),
    // while lid_logo uses Auto color_mode.
    ctrl.configure(&json!({
        "managed": true,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 150,
                "mode": "Pulse (stays on)",
                "color_mode": [255, 0, 0]
            }
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 120,
            "color": [0, 255, 0],
            "welcome_anim": false,
            "notify_enabled": false,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 120,
                    "mode": "Pulse (stays on)",
                    "color_mode": "Auto"
                }
            }
        }
    }))
    .expect("configure lightbar");

    // Update keyboard color -> lid logo updates via keyboard_changed() (hits lines 1228-1229).
    transport.set_kbd_color(RgbColor::new(10, 200, 30));
    ctrl.keyboard_changed();
    assert!(ctrl.status_json()["ok"].as_bool().unwrap_or(false));

    // Update keyboard color again while injecting a lid-logo write failure.
    transport.set_kbd_color(RgbColor::new(200, 40, 180));
    transport.fail_lid_logo.store(true, Ordering::SeqCst);
    ctrl.keyboard_changed();
    assert!(!ctrl.status_json()["ok"].as_bool().unwrap_or(true));
}

#[test]
fn lightbar_advance_animation_non_shared_logo_completion_and_restore_brightness_branches() {
    let make_controller = || {
        let transport = Arc::new(ScriptedLightbarTransport::new(false));
        let clock = Arc::new(FakeClock::new());
        let mut ctrl = LightbarController::new_with_clock(
            Arc::clone(&transport) as _,
            Arc::clone(&clock) as _,
        );
        ctrl.discover();
        ctrl.set_power_mode(LightbarPowerMode::Ac);
        (transport, clock, ctrl)
    };

    // Case A: Front Flash (final_color == BLACK) + lid logo Flash (disabled at idle ->
    // logo_turn_off_handled = true, restore_br = true) complete on the same tick while
    // brightness restore fails (hits lines 1428, 1430-1431).
    {
        let (transport, clock, mut ctrl) = make_controller();
        ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 180,
                    "mode": "Flash (stays off)",
                    "color_mode": [0, 200, 255]
                }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 120,
                "color": [255, 100, 0],
                "notify_enabled": true,
                "welcome_anim": false,
                "power_settings": {
                    "ac": {
                        "enabled": true,
                        "brightness_val": 120,
                        "mode": "Flash (stays off)",
                        "color_mode": [255, 100, 0]
                    }
                }
            }
        }))
        .expect("configure flash+flash");
        assert!(ctrl.trigger_notification().expect("trigger flash+flash"));

        clock.advance(Duration::from_secs(10));
        transport.fail_brightness.store(true, Ordering::SeqCst);
        let err = ctrl
            .advance_result(10_000)
            .expect_err("brightness restore failure on Flash completion must propagate");
        assert!(matches!(err, LightingError::WriteFailed(_)));
    }

    // Case B: Front Pulse (final_color != BLACK) + lid logo Flash (disabled at idle ->
    // restore_br = true) complete on the same tick; test both Ok and Err brightness restore
    // (hits lines 1441-1442).
    for inject_err in [false, true] {
        let (transport, clock, mut ctrl) = make_controller();
        ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 180,
                    "mode": "Pulse (stays on)",
                    "color_mode": [0, 200, 255]
                }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 120,
                "color": [255, 100, 0],
                "notify_enabled": true,
                "welcome_anim": false,
                "power_settings": {
                    "ac": {
                        "enabled": true,
                        "brightness_val": 120,
                        "mode": "Flash (stays off)",
                        "color_mode": [255, 100, 0]
                    }
                }
            }
        }))
        .expect("configure pulse+flash");
        assert!(ctrl.trigger_notification().expect("trigger pulse+flash"));

        clock.advance(Duration::from_secs(10));
        transport
            .fail_brightness
            .store(inject_err, Ordering::SeqCst);
        let res = ctrl.advance_result(10_000);
        if inject_err {
            assert!(res.is_err());
        } else {
            assert!(res.is_ok());
        }
    }

    // Case C: Front Disco (longer duration) is still mid-frame when lid logo Flash completes
    // into OFF idle (logo_turn_off_handled = true, restore_br = true -> hits lines 1485-1486).
    let flash_ms = LightbarAnimation::Flash.duration_ms();
    let disco_ms = LightbarAnimation::Rainbow.duration_ms();
    assert!(
        flash_ms < disco_ms,
        "Flash ({flash_ms}ms) must finish before Rainbow ({disco_ms}ms)"
    );
    for inject_err in [false, true] {
        let (transport, clock, mut ctrl) = make_controller();
        ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 180,
                    "mode": "Rainbow",
                    "color_mode": [0, 200, 255]
                }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 120,
                "color": [255, 100, 0],
                "notify_enabled": true,
                "welcome_anim": false,
                "power_settings": {
                    "ac": {
                        "enabled": true,
                        "brightness_val": 120,
                        "mode": "Flash (stays off)",
                        "color_mode": [255, 100, 0]
                    }
                }
            }
        }))
        .expect("configure disco+flash");
        assert!(ctrl.trigger_notification().expect("trigger disco+flash"));

        clock.advance(Duration::from_millis(flash_ms + 50));
        transport
            .fail_brightness
            .store(inject_err, Ordering::SeqCst);
        let res = ctrl.advance_result(flash_ms + 50);
        if inject_err {
            assert!(res.is_err());
        } else {
            assert!(res.is_ok());
        }
    }

    // Case D: Lid logo completes into ON idle state (hits 1540) and steps mid-frame (hits 1571).
    {
        let (transport, clock, mut ctrl) = make_controller();
        ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 180,
                    "mode": "Pulse (stays on)",
                    "color_mode": [0, 200, 255]
                }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 120,
                "color": [255, 100, 0],
                "notify_enabled": true,
                "welcome_anim": false,
                "power_settings": {
                    "ac": {
                        "enabled": true,
                        "brightness_val": 120,
                        "mode": "Pulse (stays on)",
                        "color_mode": [255, 100, 0]
                    }
                }
            }
        }))
        .expect("configure pulse+pulse");
        assert!(ctrl.trigger_notification().expect("trigger pulse+pulse"));

        clock.advance(Duration::from_millis(120));
        assert!(ctrl.advance_result(120).is_ok());

        clock.advance(Duration::from_secs(10));
        transport.fail_lid_logo.store(true, Ordering::SeqCst);
        assert!(ctrl.advance_result(10_000).is_err());
    }
}

#[test]
fn lightbar_welcome_lid_logo_failure_restores_front_idle_after_front_welcome_starts() {
    let transport = Arc::new(ScriptedLightbarTransport::new(false));
    let clock = Arc::new(FakeClock::new());
    let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
    ctrl.discover();
    ctrl.set_power_mode(LightbarPowerMode::Ac);

    // Allow apply_idle_result()'s initial lid_logo write (call_idx 0) to succeed, then fail
    // start_lid_logo_animation() (call_idx 1) AFTER front welcome animation has actually started:
    // restore_front_idle_hardware() must disarm animation and restore front idle color + brightness.
    transport.fail_lid_logo_after.store(1, Ordering::SeqCst);
    let err = ctrl
        .configure(&json!({
            "managed": true,
            "welcome_anim": true,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 180,
                    "mode": "Pulse (stays on)",
                    "color_mode": [0, 200, 255]
                }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 120,
                "color": [255, 100, 0],
                "welcome_anim": true
            }
        }))
        .expect_err("welcome lid logo failure must propagate");
    assert!(matches!(err, LightingError::WriteFailed(_)));
    assert!(
        !ctrl.is_animating(),
        "front animation must be disarmed when lid logo welcome fails"
    );
    assert_eq!(
        transport.lid_logo_calls.load(Ordering::SeqCst),
        2,
        "must complete idle lid_logo write (1) and fail on welcome lid_logo start (2)"
    );
    let ops = transport.recorded_ops();
    let brightness_writes = ops
        .iter()
        .filter(|op| matches!(op, LightingOp::WriteLightbarBrightness(180)))
        .count();
    assert!(
        brightness_writes >= 2,
        "restore_front_idle_hardware must re-write front idle brightness after welcome failure: {ops:?}"
    );
    assert_eq!(
        ops.last(),
        Some(&LightingOp::WriteLightbarColor(RgbColor::new(0, 200, 255))),
        "restore_front_idle_hardware must restore front idle RGB color last: {ops:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. hid_transport.rs: ITE 7001 ec_lid_logo_hook + zone2 restore + apply paths
// ---------------------------------------------------------------------------

#[test]
fn hid_transport_ite7001_ec_lid_logo_hook_zone2_restore_and_apply_paths() {
    let lb_dev = HidDeviceInfo {
        path: "/dev/mock-hidraw-7001".to_string(),
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
    };
    let mock_hid = Arc::new(MockHidTransport::new(vec![lb_dev]));

    let ec_power_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_power_log = Arc::clone(&ec_power_events);
    let ec_logo_events: Arc<Mutex<Vec<(bool, RgbColor, u8)>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_logo_log = Arc::clone(&ec_logo_events);

    let transport = UniwillHidTransport::new(Arc::clone(&mock_hid) as _)
        .with_ec_lightbar_power_hook(Arc::new(move |on| {
            ec_power_log.lock().unwrap().push(on);
            Ok(())
        }))
        .with_ec_lid_logo_hook(Arc::new(move |on, color, br| {
            ec_logo_log.lock().unwrap().push((on, color, br));
            Ok(())
        }));

    assert!(transport.detect_lightbar().expect("detect 7001").is_some());
    assert!(transport.has_lid_logo().expect("has_lid_logo 7001"));

    // 1. Set front lightbar brightness and zones so zone2 cache is populated and powered.
    transport
        .write_lightbar_brightness(200)
        .expect("write 7001 brightness");
    let front_zones: Vec<RgbColor> = (0..LIGHTBAR_FRONT_ZONES)
        .map(|_| RgbColor::new(10, 20, 30))
        .collect();
    transport
        .write_lightbar_zones(&front_zones)
        .expect("write 7001 front zones");

    // 2. Turn lid logo ON: invokes ec_lid_logo_hook (hits hid_transport.rs:1183).
    transport
        .write_lid_logo(true, RgbColor::new(255, 80, 0), 180)
        .expect("write 7001 lid logo on");
    assert_eq!(
        ec_logo_events.lock().unwrap().as_slice(),
        &[(true, RgbColor::new(255, 80, 0), 180)]
    );

    // 3. Turn lid logo OFF while front lightbar is active: restores cached zone2 colors.
    transport
        .write_lid_logo(false, RgbColor::BLACK, 0)
        .expect("write 7001 lid logo off");

    // 4. Write lightbar color and brightness again while powered (hits 1283 & 1376).
    transport
        .write_lightbar_color(RgbColor::new(50, 100, 150))
        .expect("write 7001 lightbar color");
    transport
        .write_lightbar_brightness(120)
        .expect("write 7001 lightbar brightness while powered");

    assert!(
        ec_power_events.lock().unwrap().contains(&true),
        "EC lightbar power rail must have been enabled"
    );
}

// ---------------------------------------------------------------------------
// 4. transport.rs: SysfsLedTransport deterministic write_lightbar_color & zones
// ---------------------------------------------------------------------------

#[test]
fn sysfs_transport_lightbar_color_and_zones_with_mock_sysfs() {
    let root = PathBuf::from("/mock_sys_wave4");
    let lb_dir = root.join("sys/class/leds/rgb:lightbar");
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(lb_dir.join("brightness"), "30");
    sysfs.set_file(lb_dir.join("max_brightness"), "50");
    sysfs.set_file(lb_dir.join("multi_intensity"), "0 0 0");

    let transport = SysfsLedTransport::new(Arc::clone(&sysfs) as _, &root);
    let caps = transport
        .detect_lightbar()
        .expect("detect sysfs lightbar")
        .expect("sysfs lightbar caps");
    assert_eq!(caps.max_brightness, 50);

    transport
        .write_lightbar_color(RgbColor::new(12, 34, 56))
        .expect("write sysfs lightbar color");
    assert_eq!(
        sysfs.get_file(lb_dir.join("multi_intensity")).as_deref(),
        Some("12 34 56")
    );
    assert_eq!(
        sysfs.get_file(lb_dir.join("brightness")).as_deref(),
        Some("30")
    );
}
