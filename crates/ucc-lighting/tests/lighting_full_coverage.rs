// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic integration tests covering lightbar state machine, lid-logo coordination,
//! error/rollback paths, and USB HID transport framing/retry/EC-power rollback.

use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use ucc_hardware::traits::Clock;
use ucc_lighting::{
    HidDeviceInfo, HidDeviceTransport, LidLogoSettings, LightbarAnimation, LightbarColorMode,
    LightbarController, LightbarPowerMode, LightbarPowerProfile, LightbarSettings, LightingError,
    LightingTransport, MockHidTransport, RgbColor, UniwillHidTransport,
    ITE_LIGHTBAR_PRODUCT_ID_4ZONE, ITE_LIGHTBAR_PRODUCT_ID_5ZONE, ITE_USAGE_PAGE_PER_KEY,
    ITE_VENDOR_ID, LIGHTBAR_FRONT_ZONES,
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
    detect_available: AtomicBool,
    fail_detect: AtomicBool,
    has_logo: AtomicBool,
    fail_has_logo: AtomicBool,
    shared_zone_logo: AtomicBool,
    fail_color: AtomicBool,
    fail_brightness: AtomicBool,
    fail_lid_logo: AtomicBool,
    fail_color_after: Mutex<Option<usize>>,
    fail_brightness_after: Mutex<Option<usize>>,
    fail_lid_logo_after: Mutex<Option<usize>>,
    color_calls: AtomicUsize,
    brightness_calls: AtomicUsize,
    lid_logo_calls: AtomicUsize,
    kbd_colors: Mutex<Vec<RgbColor>>,
    color_writes: Mutex<Vec<RgbColor>>,
    brightness_writes: Mutex<Vec<u32>>,
    lid_logo_writes: Mutex<Vec<(bool, RgbColor, u8)>>,
}

impl ScriptedLightbarTransport {
    fn new(shared_zone_logo: bool) -> Self {
        Self {
            detect_available: AtomicBool::new(true),
            fail_detect: AtomicBool::new(false),
            has_logo: AtomicBool::new(true),
            fail_has_logo: AtomicBool::new(false),
            shared_zone_logo: AtomicBool::new(shared_zone_logo),
            fail_color: AtomicBool::new(false),
            fail_brightness: AtomicBool::new(false),
            fail_lid_logo: AtomicBool::new(false),
            fail_color_after: Mutex::new(None),
            fail_brightness_after: Mutex::new(None),
            fail_lid_logo_after: Mutex::new(None),
            color_calls: AtomicUsize::new(0),
            brightness_calls: AtomicUsize::new(0),
            lid_logo_calls: AtomicUsize::new(0),
            kbd_colors: Mutex::new(vec![RgbColor::new(10, 200, 30)]),
            color_writes: Mutex::new(Vec::new()),
            brightness_writes: Mutex::new(Vec::new()),
            lid_logo_writes: Mutex::new(Vec::new()),
        }
    }

    fn clear_records(&self) {
        self.color_writes.lock().unwrap().clear();
        self.brightness_writes.lock().unwrap().clear();
        self.lid_logo_writes.lock().unwrap().clear();
    }

    fn set_kbd_colors(&self, colors: Vec<RgbColor>) {
        *self.kbd_colors.lock().unwrap() = colors;
    }

    fn color_writes(&self) -> Vec<RgbColor> {
        self.color_writes.lock().unwrap().clone()
    }

    fn brightness_writes(&self) -> Vec<u32> {
        self.brightness_writes.lock().unwrap().clone()
    }

    fn lid_logo_writes(&self) -> Vec<(bool, RgbColor, u8)> {
        self.lid_logo_writes.lock().unwrap().clone()
    }

    fn should_fail(flag: &AtomicBool, after: &Mutex<Option<usize>>, counter: &AtomicUsize) -> bool {
        let idx = counter.fetch_add(1, Ordering::SeqCst);
        if flag.load(Ordering::SeqCst) {
            return true;
        }
        if let Some(limit) = *after.lock().unwrap() {
            return idx >= limit;
        }
        false
    }
}

impl LightingTransport for ScriptedLightbarTransport {
    fn detect_keyboard(&self) -> Result<Option<ucc_lighting::KeyboardCapabilities>, LightingError> {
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
        Ok(self.kbd_colors.lock().unwrap().clone())
    }

    fn detect_lightbar(&self) -> Result<Option<ucc_lighting::LightbarCapabilities>, LightingError> {
        if self.fail_detect.load(Ordering::SeqCst) {
            return Err(LightingError::Io(std::io::Error::other(
                "injected detect_lightbar failure",
            )));
        }
        if !self.detect_available.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(ucc_lighting::LightbarCapabilities {
            zones: LIGHTBAR_FRONT_ZONES,
            max_brightness: 255,
        }))
    }

    fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        self.brightness_writes.lock().unwrap().push(brightness);
        if Self::should_fail(
            &self.fail_brightness,
            &self.fail_brightness_after,
            &self.brightness_calls,
        ) {
            return Err(LightingError::WriteFailed(
                "injected brightness failure".into(),
            ));
        }
        Ok(())
    }

    fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
        self.color_writes.lock().unwrap().push(rgb);
        if Self::should_fail(&self.fail_color, &self.fail_color_after, &self.color_calls) {
            return Err(LightingError::WriteFailed("injected color failure".into()));
        }
        Ok(())
    }

    fn has_lid_logo(&self) -> Result<bool, LightingError> {
        if self.fail_has_logo.load(Ordering::SeqCst) {
            return Err(LightingError::Io(std::io::Error::other(
                "injected has_lid_logo failure",
            )));
        }
        Ok(self.has_logo.load(Ordering::SeqCst))
    }

    fn lid_logo_off_extinguishes_front(&self) -> bool {
        !self.shared_zone_logo.load(Ordering::SeqCst)
    }

    fn write_lid_logo(
        &self,
        enabled: bool,
        rgb: RgbColor,
        brightness: u8,
    ) -> Result<(), LightingError> {
        self.lid_logo_writes
            .lock()
            .unwrap()
            .push((enabled, rgb, brightness));
        if Self::should_fail(
            &self.fail_lid_logo,
            &self.fail_lid_logo_after,
            &self.lid_logo_calls,
        ) {
            return Err(LightingError::WriteFailed(
                "injected lid_logo failure".into(),
            ));
        }
        Ok(())
    }
}

/// Custom HID transport that supports dynamic device hot-swap, unplugging, and selective
/// feature report failure injection for `with_cached_device_retry` and EC rollback tests.
struct ScriptedHidTransport {
    devices: Mutex<Vec<HidDeviceInfo>>,
    reports: Mutex<Vec<(String, Vec<u8>)>>,
    feature_responses: Mutex<std::collections::BTreeMap<(String, u8), Vec<u8>>>,
    feature_state: Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
    fail_cmds: Mutex<Vec<u8>>,
    fail_all_writes: AtomicBool,
}

impl ScriptedHidTransport {
    fn new(devices: Vec<HidDeviceInfo>) -> Self {
        Self {
            devices: Mutex::new(devices),
            reports: Mutex::new(Vec::new()),
            feature_responses: Mutex::new(std::collections::BTreeMap::new()),
            feature_state: Mutex::new(std::collections::BTreeMap::new()),
            fail_cmds: Mutex::new(Vec::new()),
            fail_all_writes: AtomicBool::new(false),
        }
    }

    fn set_devices(&self, devices: Vec<HidDeviceInfo>) {
        *self.devices.lock().unwrap() = devices;
    }

    fn set_feature_response(&self, path: &str, cmd: u8, resp: Vec<u8>) {
        self.feature_responses
            .lock()
            .unwrap()
            .insert((path.to_string(), cmd), resp);
    }

    fn set_fail_cmds(&self, cmds: Vec<u8>) {
        *self.fail_cmds.lock().unwrap() = cmds;
    }

    fn recorded_reports(&self) -> Vec<(String, Vec<u8>)> {
        self.reports.lock().unwrap().clone()
    }
}

impl HidDeviceTransport for ScriptedHidTransport {
    fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
        Ok(self.devices.lock().unwrap().clone())
    }

    fn send_feature_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        let cmd = report.first().copied().unwrap_or(0);
        if self.fail_all_writes.load(Ordering::SeqCst)
            || self.fail_cmds.lock().unwrap().contains(&cmd)
        {
            return Err(LightingError::WriteFailed(format!(
                "injected HID write failure for cmd 0x{cmd:02X}"
            )));
        }
        self.reports
            .lock()
            .unwrap()
            .push((path.to_string(), report.to_vec()));
        let seeded = self
            .feature_responses
            .lock()
            .unwrap()
            .get(&(path.to_string(), cmd))
            .cloned();
        if let Some(resp) = seeded {
            self.feature_state
                .lock()
                .unwrap()
                .insert(path.to_string(), resp);
        } else if cmd != 0xA2 {
            self.feature_state
                .lock()
                .unwrap()
                .insert(path.to_string(), report.to_vec());
        }
        Ok(())
    }

    fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
        let mut buf = self
            .feature_state
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .unwrap_or_default();
        buf.resize(len, 0);
        Ok(buf)
    }

    fn device_usage_page(&self, _path: &str) -> Option<u16> {
        Some(ITE_USAGE_PAGE_PER_KEY)
    }

    fn sleep_protocol_delay(&self, _duration: Duration) {}
}

#[test]
fn lightbar_settings_lid_logo_validation_type_c_and_scoped_merges() {
    // Valid lid_logo with type_c profile, Auto color mode, and extended fields
    let parsed = LightbarSettings::normalize_json(&json!({
        "managed": true,
        "lid_logo": {
            "enabled": true,
            "brightness": 180,
            "color": [10, 20, 30],
            "silent_mode": true,
            "respect_dnd": false,
            "welcome_anim": true,
            "notify_enabled": true,
            "power_settings": {
                "type_c": {
                    "enabled": true,
                    "brightness_val": 120,
                    "mode": "Rainbow",
                    "color_mode": "Auto"
                }
            }
        }
    }))
    .unwrap();

    let logo = parsed.lid_logo.expect("lid_logo should be present");
    let tc_prof = logo.effective_profile(LightbarPowerMode::TypeC);
    assert_eq!(tc_prof.brightness_val, 120);
    assert_eq!(tc_prof.mode, LightbarAnimation::Rainbow);
    assert_eq!(tc_prof.color_mode, LightbarColorMode::Auto);

    let serialized = parsed.to_json();
    assert_eq!(
        serialized["lid_logo"]["power_settings"]["type_c"]["brightness_val"],
        120
    );
    assert_eq!(
        serialized["lid_logo"]["power_settings"]["type_c"]["color_mode"],
        "Auto"
    );

    // Invalid lid_logo boolean flags and power_settings entries
    let invalid_cases = [
        json!({"lid_logo": {"silent_mode": "yes"}}),
        json!({"lid_logo": {"respect_dnd": 1}}),
        json!({"lid_logo": {"welcome_anim": "no"}}),
        json!({"lid_logo": {"notify_enabled": []}}),
        json!({"lid_logo": {"power_settings": {"ac": 123}}}),
        json!({"lid_logo": {"power_settings": {"ac": {"enabled": "true"}}}}),
        json!({"lid_logo": {"power_settings": {"ac": {"mode": 99}}}}),
        json!({"lid_logo": {"power_settings": {"ac": {"mode": "UnknownAnim"}}}}),
        json!({"lid_logo": {"power_settings": {"ac": {"color_mode": [256, 0, 0]}}}}),
    ];
    for bad in invalid_cases {
        assert!(
            LightbarSettings::normalize_json(&bad).is_err(),
            "expected error for {bad}"
        );
    }

    // Scoped merge error paths & null/managed handling
    let mut settings = parsed;
    assert!(settings.merge_front_from_json(&json!(42)).is_err());
    settings
        .merge_front_from_json(&json!({
            "silent_mode": true,
            "lid_logo": {"enabled": false},
            "power_settings": {"ac": {"brightness_val": 200}}
        }))
        .unwrap();
    assert!(settings.silent_mode);
    assert_eq!(settings.ac.brightness_val, 200);
    assert!(settings.lid_logo.unwrap().enabled);

    assert!(settings.merge_lid_logo_from_json(&json!("bad")).is_err());
    assert!(settings
        .merge_lid_logo_from_json(&json!({"lid_logo": 123}))
        .is_err());
    // Full snapshot with `managed` and no `lid_logo` leaves existing lid_logo unchanged
    settings
        .merge_lid_logo_from_json(&json!({"managed": false}))
        .unwrap();
    assert!(settings.lid_logo.is_some());
    // Explicit null clears lid_logo
    settings
        .merge_lid_logo_from_json(&json!({"lid_logo": null}))
        .unwrap();
    assert!(settings.lid_logo.is_none());

    // Effective profile fallback for TypeC when type_c is None
    let default_logo = LidLogoSettings {
        enabled: true,
        brightness: 77,
        color: RgbColor::new(1, 2, 3),
        ..Default::default()
    };
    let fallback = default_logo.effective_profile(LightbarPowerMode::TypeC);
    assert_eq!(
        fallback,
        LightbarPowerProfile {
            enabled: true,
            brightness_val: 77,
            mode: LightbarAnimation::Pulse,
            color_mode: LightbarColorMode::Fixed(RgbColor::new(1, 2, 3)),
            hw_effect: None,
        }
    );
}

#[test]
fn lightbar_discover_errors_and_unmanaged_configure_error_propagation() {
    // 1. has_lid_logo fails during discover
    let transport = Arc::new(ScriptedLightbarTransport::new(false));
    transport.fail_has_logo.store(true, Ordering::SeqCst);
    let ctrl = LightbarController::new(transport);
    let st = ctrl.status_json();
    assert_eq!(st["available"], true);
    assert_eq!(st["hasLidLogo"], false);
    assert_eq!(st["ok"], false);
    assert!(st["error"]
        .as_str()
        .unwrap()
        .contains("injected has_lid_logo failure"));

    // 2. detect_lightbar fails, then unmanaged configure with lid_logo propagates error
    let transport2 = Arc::new(ScriptedLightbarTransport::new(false));
    transport2.fail_detect.store(true, Ordering::SeqCst);
    let mut ctrl2 = LightbarController::new(transport2);
    assert!(!ctrl2.is_available());
    let err = ctrl2
        .configure(&json!({
            "managed": false,
            "lid_logo": {"enabled": true, "brightness": 200, "color": [255, 0, 0]}
        }))
        .unwrap_err();
    assert!(err.to_string().contains("injected detect_lightbar failure"));
}

#[test]
fn lightbar_welcome_lid_logo_failure_rolls_back_front_animation() {
    // Test both Pulse (idle_color != BLACK) and Flash (idle_color == BLACK) rollback paths
    for mode in ["Pulse (stays on)", "Flash (stays off)"] {
        let transport = Arc::new(ScriptedLightbarTransport::new(false));
        // Allow initial idle lid_logo write (call 0), then fail welcome animation frame0 (call 1)
        *transport.fail_lid_logo_after.lock().unwrap() = Some(1);
        let mut ctrl = LightbarController::new(transport.clone());

        let err = ctrl
            .configure(&json!({
                "managed": true,
                "welcome_anim": true,
                "power_settings": {
                    "ac": {
                        "enabled": true,
                        "brightness_val": 200,
                        "mode": mode,
                        "color_mode": [10, 20, 30]
                    }
                },
                "lid_logo": {
                    "enabled": true,
                    "brightness": 180,
                    "color": [0, 255, 0],
                    "welcome_anim": true
                }
            }))
            .unwrap_err();
        assert!(err.to_string().contains("injected lid_logo failure"));
        assert!(!ctrl.is_animating());
        assert_eq!(ctrl.is_flash_off(), mode == "Flash (stays off)");
        // Front idle hardware should have been restored after rollback
        assert!(!transport.color_writes().is_empty());
        assert!(!transport.brightness_writes().is_empty());
    }
}

#[test]
fn lightbar_shutdown_front_color_and_brightness_error_paths() {
    // Case A: front color write fails on shutdown
    let t1 = Arc::new(ScriptedLightbarTransport::new(false));
    let mut c1 = LightbarController::new(t1.clone());
    c1.configure(&json!({
        "managed": true,
        "power_settings": {"ac": {"enabled": true, "brightness_val": 200, "color_mode": [255, 0, 0]}}
    }))
    .unwrap();
    t1.fail_color.store(true, Ordering::SeqCst);
    assert!(c1.shutdown().is_err());

    // Case B: front color succeeds, front brightness write fails on shutdown
    let t2 = Arc::new(ScriptedLightbarTransport::new(false));
    let mut c2 = LightbarController::new(t2.clone());
    c2.configure(&json!({
        "managed": true,
        "power_settings": {"ac": {"enabled": true, "brightness_val": 200, "color_mode": [0, 255, 0]}}
    }))
    .unwrap();
    t2.fail_brightness.store(true, Ordering::SeqCst);
    assert!(c2.shutdown().is_err());
}

#[test]
fn lightbar_lid_closed_error_managed_open_and_rollback() {
    let transport = Arc::new(ScriptedLightbarTransport::new(false));
    let mut ctrl = LightbarController::new(transport.clone());
    ctrl.configure(&json!({
        "managed": true,
        "power_settings": {
            "ac": {"enabled": true, "brightness_val": 200, "color_mode": [10, 20, 30]}
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 200,
            "color": [0, 255, 0]
        }
    }))
    .unwrap();

    // Closing lid fails if write_lid_logo fails
    transport.fail_lid_logo.store(true, Ordering::SeqCst);
    assert!(ctrl.set_lid_closed(true).is_err());
    assert_eq!(ctrl.status_json()["ok"], false);

    // Succeed closing lid
    transport.fail_lid_logo.store(false, Ordering::SeqCst);
    ctrl.set_lid_closed(true).unwrap();

    // Re-applying while lid is closed hits resolve_lid_logo_idle_with_kbd(lid_closed=true)
    transport.clear_records();
    ctrl.apply_current().unwrap();
    assert_eq!(
        transport.lid_logo_writes(),
        vec![(false, RgbColor::BLACK, 0)]
    );

    // Opening lid while managed fails if lid_logo restore fails -> rolls back lid_closed = true
    transport.fail_lid_logo.store(true, Ordering::SeqCst);
    assert!(ctrl.set_lid_closed(false).is_err());

    // Because lid_closed rolled back to true, a second set_lid_closed(false) now succeeds
    transport.fail_lid_logo.store(false, Ordering::SeqCst);
    transport.clear_records();
    ctrl.set_lid_closed(false).unwrap();
    assert_eq!(
        transport.lid_logo_writes(),
        vec![(true, RgbColor::new(0, 255, 0), 200)]
    );
}

#[test]
fn lightbar_notification_auto_color_power_mode_and_keyboard_changed() {
    let transport = Arc::new(ScriptedLightbarTransport::new(false));
    transport.set_kbd_colors(vec![RgbColor::new(11, 22, 33)]);
    let mut ctrl = LightbarController::new(transport.clone());

    // Unmanaged front + Auto lid_logo + notify_enabled
    ctrl.configure(&json!({
        "managed": false,
        "lid_logo": {
            "enabled": true,
            "brightness": 200,
            "color": [1, 1, 1],
            "notify_enabled": true,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 200,
                    "mode": "Pulse (stays on)",
                    "color_mode": "Auto"
                },
                "bat": {
                    "enabled": false,
                    "brightness_val": 0,
                    "mode": "Pulse (stays on)",
                    "color_mode": "Auto"
                }
            }
        }
    }))
    .unwrap();
    assert_eq!(
        transport.lid_logo_writes().last().copied(),
        Some((true, RgbColor::new(11, 22, 33), 200))
    );

    // keyboard_changed updates unmanaged Auto lid_logo (Ok path)
    transport.set_kbd_colors(vec![RgbColor::new(44, 55, 66)]);
    transport.clear_records();
    ctrl.keyboard_changed();
    assert_eq!(
        transport.lid_logo_writes(),
        vec![(true, RgbColor::new(44, 55, 66), 200)]
    );
    assert_eq!(ctrl.status_json()["ok"], true);

    // keyboard_changed records error on lid_logo write failure
    transport.set_kbd_colors(vec![RgbColor::new(77, 88, 99)]);
    transport.fail_lid_logo.store(true, Ordering::SeqCst);
    ctrl.keyboard_changed();
    assert_eq!(ctrl.status_json()["ok"], false);
    transport.fail_lid_logo.store(false, Ordering::SeqCst);

    // trigger_notification starts Auto lid_logo animation
    assert!(ctrl.trigger_notification().unwrap());
    assert!(ctrl.is_animating());
    // Calling again while already animating returns Ok(false) (hits start_lid_logo_animation early Ok(false))
    assert!(!ctrl.trigger_notification().unwrap());

    // set_power_mode when unmanaged applies lid_logo for Bat (disabled)
    transport.clear_records();
    ctrl.set_power_mode(LightbarPowerMode::Bat);
    assert_eq!(
        transport.lid_logo_writes(),
        vec![(false, RgbColor::BLACK, 0)]
    );

    // trigger_notification on Bat where lid_logo profile is disabled returns Ok(false)
    assert!(!ctrl.trigger_notification().unwrap());
}

#[test]
fn lightbar_tick_now_logo_only_and_idle_advance() {
    let transport = Arc::new(ScriptedLightbarTransport::new(false));
    let clock = Arc::new(FakeClock::new());
    let mut ctrl = LightbarController::new_with_clock(transport.clone(), clock.clone());

    // Advance when neither front nor lid logo is animating
    ctrl.advance_result(500).unwrap();
    assert!(!ctrl.is_animating());

    // Unmanaged front + lid_logo notify_enabled -> only lid_logo animates
    ctrl.configure(&json!({
        "managed": false,
        "lid_logo": {
            "enabled": true,
            "brightness": 200,
            "color": [0, 128, 255],
            "notify_enabled": true
        }
    }))
    .unwrap();
    assert!(ctrl.trigger_notification().unwrap());
    assert!(ctrl.is_animating());

    // Advance clock mid-animation and call tick_now (front_elapsed=None, logo_elapsed=Some)
    clock.advance(Duration::from_millis(400));
    ctrl.tick_now();
    assert!(ctrl.is_animating());

    // Advance past Pulse duration (1640ms) -> completes and restores ON idle
    clock.advance(Duration::from_millis(1500));
    ctrl.tick_now();
    assert!(!ctrl.is_animating());
}

#[test]
fn lightbar_advance_split_error_and_restore_branches() {
    // 1. Non-shared (048D:7001): lid_logo Flash completes into OFF while front is idle ->
    //    test lid_logo OFF write failure, then front restore brightness failure, then front restore color failure
    let t1 = Arc::new(ScriptedLightbarTransport::new(false));
    let mut c1 = LightbarController::new(t1.clone());
    c1.configure(&json!({
        "managed": true,
        "silent_mode": true,
        "power_settings": {
            "ac": {"enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [10, 20, 30]}
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 200,
            "color": [255, 0, 0],
            "notify_enabled": true,
            "power_settings": {
                "ac": {"enabled": true, "brightness_val": 200, "mode": "Flash (stays off)", "color_mode": [255, 0, 0]}
            }
        }
    }))
    .unwrap();

    // Fail logo OFF write on completion
    assert!(c1.trigger_notification().unwrap());
    t1.fail_lid_logo.store(true, Ordering::SeqCst);
    assert!(c1.advance_result(2000).is_err());
    t1.fail_lid_logo.store(false, Ordering::SeqCst);

    // Succeed logo OFF, fail front brightness restore
    assert!(c1.trigger_notification().unwrap());
    t1.fail_brightness.store(true, Ordering::SeqCst);
    assert!(c1.advance_result(2000).is_err());
    t1.fail_brightness.store(false, Ordering::SeqCst);

    // Succeed logo OFF + front brightness restore, fail front color restore
    assert!(c1.trigger_notification().unwrap());
    t1.fail_color.store(true, Ordering::SeqCst);
    assert!(c1.advance_result(2000).is_err());
    t1.fail_color.store(false, Ordering::SeqCst);

    // 2. Non-shared: front Rainbow (3000ms) in-progress while lid_logo Flash (1640ms) completes ->
    //    hits restore_br during mid-animation (both Ok and Err)
    let t2 = Arc::new(ScriptedLightbarTransport::new(false));
    let mut c2 = LightbarController::new(t2.clone());
    c2.configure(&json!({
        "managed": true,
        "power_settings": {
            "ac": {"enabled": true, "brightness_val": 200, "mode": "Rainbow", "color_mode": [255, 255, 255]}
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 200,
            "color": [255, 0, 0],
            "notify_enabled": true,
            "power_settings": {
                "ac": {"enabled": true, "brightness_val": 200, "mode": "Flash (stays off)", "color_mode": [255, 0, 0]}
            }
        }
    }))
    .unwrap();
    assert!(c2.trigger_notification().unwrap());
    t2.fail_brightness.store(true, Ordering::SeqCst);
    assert!(c2.advance_result(1700).is_err());
    t2.fail_brightness.store(false, Ordering::SeqCst);

    // 3. Non-shared: both front (Flash) and lid_logo (Flash) complete together ->
    //    hits final_color == BLACK with color error & restore_br brightness error
    let t3 = Arc::new(ScriptedLightbarTransport::new(false));
    let mut c3 = LightbarController::new(t3.clone());
    c3.configure(&json!({
        "managed": true,
        "power_settings": {
            "ac": {"enabled": true, "brightness_val": 200, "mode": "Flash (stays off)", "color_mode": [255, 0, 0]}
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 200,
            "color": [255, 0, 0],
            "notify_enabled": true,
            "power_settings": {
                "ac": {"enabled": true, "brightness_val": 200, "mode": "Flash (stays off)", "color_mode": [255, 0, 0]}
            }
        }
    }))
    .unwrap();
    assert!(c3.trigger_notification().unwrap());
    t3.fail_color.store(true, Ordering::SeqCst);
    t3.fail_brightness.store(true, Ordering::SeqCst);
    assert!(c3.advance_result(2000).is_err());
    t3.fail_color.store(false, Ordering::SeqCst);
    t3.fail_brightness.store(false, Ordering::SeqCst);

    // 4. Non-shared: both front (Pulse) and lid_logo (Flash) complete together ->
    //    hits final_color != BLACK with restore_br brightness error
    let t4 = Arc::new(ScriptedLightbarTransport::new(false));
    let mut c4 = LightbarController::new(t4.clone());
    c4.configure(&json!({
        "managed": true,
        "power_settings": {
            "ac": {"enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [10, 20, 30]}
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 200,
            "color": [255, 0, 0],
            "notify_enabled": true,
            "power_settings": {
                "ac": {"enabled": true, "brightness_val": 200, "mode": "Flash (stays off)", "color_mode": [255, 0, 0]}
            }
        }
    }))
    .unwrap();
    assert!(c4.trigger_notification().unwrap());
    t4.fail_brightness.store(true, Ordering::SeqCst);
    assert!(c4.advance_result(2000).is_err());
}

#[test]
fn lightbar_lid_logo_removed_mid_animation_and_consecutive_errors() {
    // 1. lid_logo removed via seed_settings while animating -> completing branch (Ok + Err)
    let t1 = Arc::new(ScriptedLightbarTransport::new(false));
    let mut c1 = LightbarController::new(t1.clone());
    c1.configure(&json!({
        "managed": false,
        "lid_logo": {"enabled": true, "brightness": 200, "color": [255, 0, 0], "notify_enabled": true}
    }))
    .unwrap();
    assert!(c1.trigger_notification().unwrap());
    c1.seed_settings(&json!({"managed": false}));
    t1.clear_records();
    c1.advance_result(2000).unwrap();
    assert_eq!(t1.lid_logo_writes(), vec![(false, RgbColor::BLACK, 0)]);

    // Same with write error on completion
    c1.configure(&json!({
        "managed": false,
        "lid_logo": {"enabled": true, "brightness": 200, "color": [255, 0, 0], "notify_enabled": true}
    }))
    .unwrap();
    assert!(c1.trigger_notification().unwrap());
    c1.seed_settings(&json!({"managed": false}));
    t1.fail_lid_logo.store(true, Ordering::SeqCst);
    assert!(c1.advance_result(2000).is_err());
    t1.fail_lid_logo.store(false, Ordering::SeqCst);

    // 2. lid_logo removed via seed_settings while animating -> mid-animation branch stops cleanly
    c1.configure(&json!({
        "managed": false,
        "lid_logo": {"enabled": true, "brightness": 200, "color": [255, 0, 0], "notify_enabled": true}
    }))
    .unwrap();
    assert!(c1.trigger_notification().unwrap());
    c1.seed_settings(&json!({"managed": false}));
    c1.advance_result(200).unwrap();
    assert!(!c1.is_animating());

    // 3. Consecutive lid_logo frame errors (5) auto-abort lid_logo animation
    c1.configure(&json!({
        "managed": false,
        "lid_logo": {"enabled": true, "brightness": 200, "color": [255, 255, 255], "notify_enabled": true}
    }))
    .unwrap();
    assert!(c1.trigger_notification().unwrap());
    t1.fail_lid_logo.store(true, Ordering::SeqCst);
    for step in 1..=5u64 {
        assert!(c1.advance_result(step * 100).is_err());
    }
    assert!(!c1.is_animating());
    t1.fail_lid_logo.store(false, Ordering::SeqCst);
}

#[test]
fn lightbar_shared_zone_logo_completion_and_apply_idle_errors() {
    // Shared-zone 048D:7000 (lid_logo_off_extinguishes_front() == false)
    let t = Arc::new(ScriptedLightbarTransport::new(true));
    let mut c = LightbarController::new(t.clone());

    // 1. lid_logo ON idle completion error
    c.configure(&json!({
        "managed": false,
        "lid_logo": {"enabled": true, "brightness": 200, "color": [0, 255, 0], "notify_enabled": true}
    }))
    .unwrap();
    assert!(c.trigger_notification().unwrap());
    t.fail_lid_logo.store(true, Ordering::SeqCst);
    assert!(c.advance_result(2000).is_err());
    t.fail_lid_logo.store(false, Ordering::SeqCst);

    // 2. Shared-zone lid_logo Flash completing into OFF (logo_on=false, shared_zone_logo=true)
    c.configure(&json!({
        "managed": false,
        "lid_logo": {
            "enabled": true,
            "brightness": 200,
            "color": [0, 255, 0],
            "notify_enabled": true,
            "power_settings": {
                "ac": {"enabled": true, "brightness_val": 200, "mode": "Flash (stays off)", "color_mode": [0, 255, 0]}
            }
        }
    }))
    .unwrap();
    assert!(c.trigger_notification().unwrap());
    t.clear_records();
    c.advance_result(2000).unwrap();
    assert_eq!(t.lid_logo_writes(), vec![(false, RgbColor::BLACK, 0)]);

    // 3. Shared-zone front completing while lid_logo is idle ON -> re-asserts lid_logo (Ok and Err)
    c.configure(&json!({
        "managed": true,
        "power_settings": {
            "ac": {"enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [10, 20, 30]}
        },
        "lid_logo": {"enabled": true, "brightness": 180, "color": [0, 200, 100], "notify_enabled": false}
    }))
    .unwrap();
    assert!(c.trigger(true));
    t.clear_records();
    c.advance_result(2000).unwrap();
    assert_eq!(
        t.lid_logo_writes(),
        vec![(true, RgbColor::new(0, 200, 100), 180)]
    );

    assert!(c.trigger(true));
    t.fail_lid_logo.store(true, Ordering::SeqCst);
    assert!(c.advance_result(2000).is_err());

    // 4. apply_idle_result_with_color errors for logo_on=true and shared_zone_logo && !logo_on
    assert!(c.apply_current().is_err());
    t.fail_lid_logo.store(false, Ordering::SeqCst);
    c.configure(&json!({
        "managed": true,
        "power_settings": {
            "ac": {"enabled": true, "brightness_val": 200, "color_mode": [10, 20, 30]}
        },
        "lid_logo": {"enabled": false, "brightness": 0, "color": [0, 0, 0]}
    }))
    .unwrap();
    t.fail_lid_logo.store(true, Ordering::SeqCst);
    assert!(c.apply_current().is_err());
}

#[test]
fn hid_transport_retry_on_unavailable_unplug_and_hotswap() {
    // 1. lid_logo_off_extinguishes_front returns false when no lightbar device exists
    let empty_hid = Arc::new(MockHidTransport::new(vec![]));
    let empty_transport = UniwillHidTransport::new(empty_hid);
    assert!(!empty_transport.lid_logo_off_extinguishes_front());

    // 2. Unavailable when !was_cached (048D:7001 does not support write_lid_logo_color)
    let dev_7001 = HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
        path: "/dev/hidraw1".into(),
    };
    let dev_7000 = HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: "/dev/hidraw2".into(),
    };
    let scripted = Arc::new(ScriptedHidTransport::new(vec![dev_7001.clone()]));
    scripted.set_feature_response("/dev/hidraw2", 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);
    let transport = UniwillHidTransport::new(scripted.clone());

    assert!(matches!(
        transport.write_lid_logo_color(RgbColor::new(255, 0, 0)),
        Err(LightingError::Unavailable)
    ));

    // 3. Cached 048D:7001 then unplugged -> find_device returns None -> invalidates & returns Unavailable
    assert!(transport.detect_lightbar().unwrap().is_some());
    scripted.set_devices(vec![]);
    assert!(matches!(
        transport.write_lid_logo_color(RgbColor::new(255, 0, 0)),
        Err(LightingError::Unavailable)
    ));

    // 4. Cached 048D:7001 then hot-swapped to 048D:7000 at new path -> retries and succeeds
    scripted.set_devices(vec![dev_7001.clone()]);
    assert!(transport.detect_lightbar().unwrap().is_some());
    scripted.set_devices(vec![dev_7000.clone()]);
    transport
        .write_lid_logo_color(RgbColor::new(0, 255, 0))
        .unwrap();

    // 5. Hot-swap retry fails -> invalidates cache
    scripted.set_devices(vec![dev_7001]);
    assert!(transport.detect_lightbar().unwrap().is_some());
    scripted.set_devices(vec![dev_7000]);
    scripted.set_fail_cmds(vec![0x14]);
    assert!(transport
        .write_lid_logo_color(RgbColor::new(0, 0, 255))
        .is_err());
}

#[test]
fn hid_transport_7001_zone3_idempotency_hook_error_and_zone2_restore() {
    let path = "/dev/hidraw3";
    let dev = HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
        path: path.into(),
    };
    let scripted = Arc::new(ScriptedHidTransport::new(vec![dev]));
    let power_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let power_cb = Arc::clone(&power_events);
    let fail_logo_hook = Arc::new(AtomicBool::new(false));
    let fail_logo_hook_cb = Arc::clone(&fail_logo_hook);

    let transport = UniwillHidTransport::new(scripted.clone())
        .with_ec_lightbar_power_hook(Arc::new(move |on| {
            power_cb.lock().unwrap().push(on);
            Ok(())
        }))
        .with_ec_lid_logo_hook(Arc::new(move |_on, _rgb, _br| {
            if fail_logo_hook_cb.load(Ordering::SeqCst) {
                return Err(LightingError::WriteFailed("EC lid logo hook failed".into()));
            }
            Ok(())
        }));

    // Write Zone 2 colors (without setting cached_brightness so cached_brightness remains None)
    transport
        .write_lightbar_zones(&[
            RgbColor::new(255, 0, 0),
            RgbColor::new(0, 255, 0),
            RgbColor::new(0, 0, 255),
            RgbColor::WHITE,
        ])
        .unwrap();

    // Write Zone 3 lid logo twice -> second call hits already-powered Zone 3 fast path
    transport
        .write_lid_logo(true, RgbColor::WHITE, 200)
        .unwrap();
    transport
        .write_lid_logo(true, RgbColor::new(0, 0, 255), 150)
        .unwrap();
    let z3_pwr_count = scripted
        .recorded_reports()
        .iter()
        .filter(|(_, r)| r.starts_with(&[0x1A, 0x03, 0x01]))
        .count();
    assert_eq!(z3_pwr_count, 1);

    // Turning off lid logo while Zone 2 had non-black colors and cached_brightness == None
    // restores Zone 2 and keeps EC power on
    transport.write_lid_logo(false, RgbColor::BLACK, 0).unwrap();
    assert_eq!(*power_events.lock().unwrap(), vec![true]);

    // Write all-black zones on 7001
    transport
        .write_lightbar_zones(&[RgbColor::BLACK; LIGHTBAR_FRONT_ZONES])
        .unwrap();

    // Turn off front brightness, then fail EC lid_logo hook -> rolls back EC power
    transport.write_lightbar_brightness(0).unwrap();
    fail_logo_hook.store(true, Ordering::SeqCst);
    assert!(transport
        .write_lid_logo(true, RgbColor::new(255, 0, 0), 200)
        .is_err());
    assert_eq!(power_events.lock().unwrap().last().copied(), Some(false));
}

#[test]
fn hid_transport_7000_zones_clearing_and_ec_power_rollbacks() {
    let path = "/dev/hidraw4";
    let dev = HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: path.into(),
    };
    let scripted = Arc::new(ScriptedHidTransport::new(vec![dev]));
    scripted.set_feature_response(path, 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);
    let power_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let power_cb = Arc::clone(&power_events);

    let transport = UniwillHidTransport::new(scripted.clone()).with_ec_lightbar_power_hook(
        Arc::new(move |on| {
            power_cb.lock().unwrap().push(on);
            Ok(())
        }),
    );

    // 1. write_lid_logo_color failure rolls back EC power
    scripted.set_fail_cmds(vec![0x14]);
    assert!(transport
        .write_lid_logo_color(RgbColor::new(255, 0, 0))
        .is_err());
    assert_eq!(*power_events.lock().unwrap(), vec![true, false]);

    // 2. write_lid_logo(true) failure rolls back EC power
    power_events.lock().unwrap().clear();
    assert!(transport
        .write_lid_logo(true, RgbColor::new(0, 255, 0), 200)
        .is_err());
    assert_eq!(*power_events.lock().unwrap(), vec![true, false]);

    // 3. write_lightbar_zones failure rolls back EC power
    power_events.lock().unwrap().clear();
    assert!(transport
        .write_lightbar_zones(&[
            RgbColor::new(255, 0, 0),
            RgbColor::new(0, 255, 0),
            RgbColor::new(0, 0, 255)
        ])
        .is_err());
    assert_eq!(*power_events.lock().unwrap(), vec![true, false]);

    // 4. Succeed turning on all 3 zones (Hinge, Base, Logo), then turn Hinge + Base + Logo to BLACK
    //    with cached_brightness == None (unwrap_or(0) == 0) -> clears active zone bits and cuts EC power
    scripted.set_fail_cmds(vec![]);
    power_events.lock().unwrap().clear();
    transport
        .write_lightbar_zones(&[
            RgbColor::new(255, 0, 0),
            RgbColor::new(0, 255, 0),
            RgbColor::new(0, 0, 255),
        ])
        .unwrap();
    assert_eq!(*power_events.lock().unwrap(), vec![true]);

    transport
        .write_lightbar_zones(&[RgbColor::BLACK, RgbColor::BLACK, RgbColor::BLACK])
        .unwrap();
    assert_eq!(*power_events.lock().unwrap(), vec![true, false]);
}
