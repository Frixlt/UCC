// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave 3 deterministic integration tests for `ucc-lighting` covering:
//! - `transport.rs`: `SysfsLedTransport::read_keyboard_colors` cached/uncached edge cases
//!   (missing `multi_intensity`, unparseable text, read error) and `write_lightbar_zones`
//!   lazy brightness readback/caching when called before `write_lightbar_brightness`.
//! - `keyboard.rs`: monochrome (`max_red == 0`) keyboard `hydrate_from_hardware()` sync &
//!   `apply_states_json` channel-max defaults, plus `restore_hardware_state` empty-colors and
//!   failed-zones rollback.
//! - `lightbar.rs`: `restore_front_idle_hardware` with disabled/zero-brightness profile,
//!   `shutdown` brightness error, animation completion/frame brightness-restore errors, and
//!   independent lid-logo animation completion.
//! - `hid_transport.rs`: `with_ec_lid_logo_hook` invocation and ITE 7001 zone2 restoration /
//!   lightbar brightness & zone apply paths.
//! - `hidraw_linux.rs` & `windows_hid.rs`: feature report length bounds validation.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use tempfile::TempDir;
use ucc_hardware::traits::Clock;
use ucc_hardware::MockSysfs;
use ucc_lighting::{
    HidDeviceInfo, HidDeviceTransport, HidrawDeviceTransport, KeyboardBacklightController,
    KeyboardCapabilities, KeyboardHardwareSnapshot, LightbarController, LightbarPowerMode,
    LightingError, LightingTransport, MockHidTransport, MockLightingTransport, MockWinHidSysApi,
    RgbColor, SysfsLedTransport, UniwillHidTransport, WindowsHidTransport,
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

// ---------------------------------------------------------------------------
// 1. transport.rs: SysfsLedTransport with MockSysfs (zero host I/O)
// ---------------------------------------------------------------------------

#[test]
fn sysfs_transport_read_keyboard_colors_cached_missing_unparseable_and_removed() {
    let root = PathBuf::from("/mock_sys");
    let fallback_led = root.join("sys/devices/platform/tuxedo_keyboard/leds/rgb:kbd_backlight");

    // Case A: cached RGB keyboard LED without multi_intensity (hits !p.has_multi_intensity at 526).
    let sysfs_no_mi = Arc::new(MockSysfs::new());
    sysfs_no_mi.set_file(fallback_led.join("brightness"), "10");
    sysfs_no_mi.set_file(fallback_led.join("max_brightness"), "50");
    let t_no_mi = SysfsLedTransport::new(sysfs_no_mi, &root);
    let caps = t_no_mi
        .detect_keyboard()
        .expect("detect fallback kbd")
        .expect("fallback kbd caps");
    assert_eq!(caps.zones, 1);
    assert!(
        t_no_mi
            .read_keyboard_colors()
            .expect("read cached colors without multi_intensity")
            .is_empty(),
        "cached kbd without multi_intensity must return empty colors"
    );

    // Case B: cached keyboard LED whose multi_intensity becomes unparseable (hits lines 534-535).
    let sysfs_bad = Arc::new(MockSysfs::new());
    sysfs_bad.set_file(fallback_led.join("brightness"), "25");
    sysfs_bad.set_file(fallback_led.join("max_brightness"), "50");
    sysfs_bad.set_file(fallback_led.join("multi_intensity"), "10 20 30");
    let t_bad = SysfsLedTransport::new(Arc::clone(&sysfs_bad) as _, &root);
    assert!(t_bad.detect_keyboard().expect("detect rgb kbd").is_some());
    sysfs_bad.set_file(fallback_led.join("multi_intensity"), "not-a-color");
    assert!(
        t_bad
            .read_keyboard_colors()
            .expect("read unparseable cached colors")
            .is_empty(),
        "unparseable multi_intensity must return empty colors"
    );

    // Case C: cached keyboard LED whose multi_intensity fails to read (hits lines 539-540).
    let sysfs_err = Arc::new(MockSysfs::new());
    sysfs_err.set_file(fallback_led.join("brightness"), "25");
    sysfs_err.set_file(fallback_led.join("max_brightness"), "50");
    sysfs_err.set_file(fallback_led.join("multi_intensity"), "10 20 30");
    let t_err = SysfsLedTransport::new(Arc::clone(&sysfs_err) as _, &root);
    assert!(t_err.detect_keyboard().expect("detect rgb kbd").is_some());
    sysfs_err.set_read_error(fallback_led.join("multi_intensity"));
    assert!(
        t_err
            .read_keyboard_colors()
            .expect("read errored cached colors")
            .is_empty(),
        "unreadable multi_intensity must return empty colors"
    );
}

#[test]
fn sysfs_transport_read_keyboard_colors_uncached_unparseable_and_missing() {
    let root = PathBuf::from("/mock_sys");
    let led_dir = root.join("sys/class/leds/rgb:kbd_backlight");

    // Uncached with unparseable multi_intensity (hits line 575).
    let sysfs_bad = Arc::new(MockSysfs::new());
    sysfs_bad.set_file(led_dir.join("multi_intensity"), "bad-tokens");
    let t_bad = SysfsLedTransport::new(sysfs_bad, &root);
    assert!(t_bad
        .read_keyboard_colors()
        .expect("uncached unparseable")
        .is_empty());

    // Uncached with kbd_backlight directory that has brightness but no multi_intensity (hits line 578).
    let sysfs_missing = Arc::new(MockSysfs::new());
    sysfs_missing.set_file(led_dir.join("brightness"), "10");
    let t_missing = SysfsLedTransport::new(sysfs_missing, &root);
    assert!(t_missing
        .read_keyboard_colors()
        .expect("uncached missing multi_intensity")
        .is_empty());
}

#[test]
fn sysfs_transport_write_lightbar_zones_reads_and_caches_brightness_lazily() {
    let root = PathBuf::from("/mock_sys");
    let lb_dir = root.join("sys/class/leds/rgb:lightbar");
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(lb_dir.join("brightness"), "128");
    sysfs.set_file(lb_dir.join("max_brightness"), "255");
    sysfs.set_file(lb_dir.join("multi_intensity"), "0 0 0 0 0 0 0 0 0 0 0 0");

    let transport = SysfsLedTransport::new(Arc::clone(&sysfs) as _, &root);
    let caps = transport
        .detect_lightbar()
        .expect("detect lightbar")
        .expect("lightbar caps");
    assert_eq!(caps.zones, 4);

    // Call write_lightbar_zones BEFORE write_lightbar_brightness so last_lightbar_brightness is None.
    let colors = [
        RgbColor::new(10, 20, 30),
        RgbColor::new(40, 50, 60),
        RgbColor::new(70, 80, 90),
        RgbColor::new(100, 110, 120),
    ];
    transport
        .write_lightbar_zones(&colors)
        .expect("write_lightbar_zones full slice");

    assert_eq!(
        sysfs.get_file(lb_dir.join("multi_intensity")).as_deref(),
        Some("10 20 30 40 50 60 70 80 90 100 110 120")
    );
    assert_eq!(
        sysfs.get_file(lb_dir.join("brightness")).as_deref(),
        Some("128"),
        "commit brightness should be flushed from sysfs readback"
    );

    // Partial slice write merges with existing zones and reuses cached brightness.
    transport
        .write_lightbar_zones(&[RgbColor::new(1, 2, 3)])
        .expect("write_lightbar_zones partial slice");
    assert_eq!(
        sysfs.get_file(lb_dir.join("multi_intensity")).as_deref(),
        Some("1 2 3 40 50 60 70 80 90 100 110 120")
    );
}

// ---------------------------------------------------------------------------
// 2. keyboard.rs: Monochrome sync, apply_states_json defaults, snapshot restore
// ---------------------------------------------------------------------------

#[test]
fn keyboard_controller_monochrome_sync_and_apply_states_json() {
    let transport = Arc::new(MockLightingTransport::new());
    transport.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 2,
        max_brightness: 50,
        max_red: 0,
        max_green: 0,
        max_blue: 0,
        led_ids: Vec::new(),
    }));

    // Case 1: brightness read returns None (fresh MockLightingTransport) -> early return (line 147).
    let mut ctrl_none = KeyboardBacklightController::new(Arc::clone(&transport) as _);
    ctrl_none
        .init()
        .expect("init monochrome without brightness");
    ctrl_none.hydrate_from_hardware();
    assert!(ctrl_none.current_states().is_empty());

    // Case 2: brightness read returns Some(35) -> syncs current_states from hardware (lines 149-159).
    transport
        .write_keyboard_brightness(35)
        .expect("seed brightness");
    let mut ctrl = KeyboardBacklightController::new(Arc::clone(&transport) as _);
    ctrl.init().expect("init monochrome with brightness");
    ctrl.hydrate_from_hardware();
    let states = ctrl.current_states();
    assert_eq!(states.len(), 2);
    assert!(states
        .iter()
        .all(|s| s.brightness == 35 && s.red == 0 && s.green == 0 && s.blue == 0));

    // apply_states_json exercises max_red/green/blue == 0 -> default 255 bounds (lines 421, 426, 431).
    let raw = json!([
        { "brightness": 40, "red": 120, "green": 130, "blue": 140 },
        { "brightness": 40, "red": 120, "green": 130, "blue": 140 }
    ])
    .to_string();
    ctrl.apply_states_json(&raw)
        .expect("apply_states_json on monochrome keyboard");
    assert_eq!(transport.read_keyboard_brightness_state(), Some(40));
}

#[test]
fn keyboard_controller_restore_snapshot_empty_colors_and_failed_zones_without_prev_brightness() {
    let transport = Arc::new(MockLightingTransport::new());
    transport.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 2,
        max_brightness: 50,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: Vec::new(),
    }));

    let mut ctrl = KeyboardBacklightController::new(Arc::clone(&transport) as _);
    ctrl.init().expect("init rgb kbd");

    // Empty colors and empty states -> zones_res takes the `else { Ok(()) }` branch (line 272).
    let empty_snap = KeyboardHardwareSnapshot {
        brightness: Some(20),
        colors: Vec::new(),
        states: Vec::new(),
    };
    ctrl.restore_hardware_state(&empty_snap)
        .expect("restore snapshot with empty colors");

    // Failed zone write when prev_brightness is None (fresh transport).
    let transport2 = Arc::new(MockLightingTransport::new());
    transport2.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 2,
        max_brightness: 50,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: Vec::new(),
    }));
    transport2.set_fail_on_keyboard_zones(true);
    let mut ctrl2 = KeyboardBacklightController::new(Arc::clone(&transport2) as _);
    ctrl2.init().expect("init rgb kbd 2");
    let snap = KeyboardHardwareSnapshot {
        brightness: Some(30),
        colors: vec![RgbColor::new(10, 20, 30), RgbColor::new(40, 50, 60)],
        states: Vec::new(),
    };
    let err = ctrl2
        .restore_hardware_state(&snap)
        .expect_err("failed write_keyboard_zones must return Err");
    assert!(matches!(err, LightingError::WriteFailed(_)));
}

// ---------------------------------------------------------------------------
// 3. lightbar.rs: Idle restore, shutdown brightness error, animation errors
// ---------------------------------------------------------------------------

struct ScriptedLightbarTransport {
    shared_zone_logo: AtomicBool,
    fail_brightness: AtomicBool,
    fail_lid_logo: AtomicBool,
    brightness_calls: AtomicUsize,
    brightness_writes: std::sync::Mutex<Vec<u32>>,
    lid_logo_calls: AtomicUsize,
}

impl ScriptedLightbarTransport {
    fn new(shared_zone_logo: bool) -> Self {
        Self {
            shared_zone_logo: AtomicBool::new(shared_zone_logo),
            fail_brightness: AtomicBool::new(false),
            fail_lid_logo: AtomicBool::new(false),
            brightness_calls: AtomicUsize::new(0),
            brightness_writes: std::sync::Mutex::new(Vec::new()),
            lid_logo_calls: AtomicUsize::new(0),
        }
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
        Ok(vec![RgbColor::new(10, 20, 30)])
    }
    fn detect_lightbar(&self) -> Result<Option<ucc_lighting::LightbarCapabilities>, LightingError> {
        Ok(Some(ucc_lighting::LightbarCapabilities {
            zones: LIGHTBAR_FRONT_ZONES,
            max_brightness: 255,
        }))
    }
    fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        self.brightness_calls.fetch_add(1, Ordering::SeqCst);
        self.brightness_writes.lock().unwrap().push(brightness);
        if self.fail_brightness.load(Ordering::SeqCst) {
            return Err(LightingError::WriteFailed("injected brightness err".into()));
        }
        Ok(())
    }
    fn write_lightbar_color(&self, _rgb: RgbColor) -> Result<(), LightingError> {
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
        self.lid_logo_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_lid_logo.load(Ordering::SeqCst) {
            return Err(LightingError::WriteFailed("injected lid logo err".into()));
        }
        Ok(())
    }
}

#[test]
fn lightbar_shutdown_brightness_error_and_deep_merge_patch() {
    let transport = Arc::new(ScriptedLightbarTransport::new(true));
    let clock = Arc::new(FakeClock::new());
    let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
    ctrl.discover();
    ctrl.configure(&json!({
        "managed": true,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 200,
                "mode": "Pulse (stays on)",
                "color_mode": [0x11, 0x22, 0x33]
            }
        }
    }))
    .expect("configure lightbar");

    // Re-configure with updated AC color_mode while keeping managed=true.
    ctrl.configure(&json!({
        "managed": true,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 200,
                "mode": "Pulse (stays on)",
                "color_mode": [0x44, 0x55, 0x66]
            }
        }
    }))
    .expect("update ac color");
    assert_eq!(ctrl.settings().ac.brightness_val, 200);
    assert_eq!(
        ctrl.settings().ac.color_mode,
        ucc_lighting::LightbarColorMode::Fixed(RgbColor::new(0x44, 0x55, 0x66))
    );

    // Force brightness failure on shutdown.
    transport.fail_brightness.store(true, Ordering::SeqCst);
    let err = ctrl.shutdown().expect_err("shutdown brightness failure");
    assert!(matches!(err, LightingError::WriteFailed(_)));
}

#[test]
fn lightbar_animation_step_and_completion_brightness_restore_errors_and_logo_off() {
    let transport = Arc::new(ScriptedLightbarTransport::new(false));
    let clock = Arc::new(FakeClock::new());
    let mut ctrl =
        LightbarController::new_with_clock(Arc::clone(&transport) as _, Arc::clone(&clock) as _);
    ctrl.discover();
    ctrl.set_power_mode(LightbarPowerMode::Ac);

    // Configure front lightbar with Rainbow (3000ms) + black idle color, and lid logo
    // enabled with Flash (stays off) (1640ms, completes into OFF while front is still animating,
    // setting logo_turn_off_handled == true on non-shared 048D:7001 hardware and forcing restore_br).
    ctrl.configure(&json!({
        "managed": true,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 180,
                "mode": "Rainbow",
                "color_mode": [0, 0, 0]
            }
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 100,
            "color": [0, 255, 0],
            "notify_enabled": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 100,
                    "mode": "Flash (stays off)",
                    "color_mode": [0, 255, 0]
                }
            }
        }
    }))
    .expect("configure");
    assert!(ctrl.settings().lid_logo.is_some());
    assert_eq!(
        ctrl.settings().ac.color_mode,
        ucc_lighting::LightbarColorMode::Fixed(RgbColor::new(0, 0, 0))
    );

    // Start notification animation on both front (Rainbow, 3000ms) and lid_logo (Flash, 1640ms).
    assert!(ctrl.trigger_notification().expect("trigger notify"));
    assert!(ctrl.is_animating());

    // Fail brightness writes right before lid_logo finishes into OFF (1700ms >= 1640ms) while
    // front (3000ms) is still mid-animation: logo_turn_off_handled == true clears
    // last_written_brightness and hits frame-step restore_br.
    transport.fail_brightness.store(true, Ordering::SeqCst);
    clock.advance(Duration::from_millis(1700));
    let step_err = ctrl
        .advance_result(1700)
        .expect_err("frame-step brightness restore failure must surface");
    assert!(matches!(step_err, LightingError::WriteFailed(_)));
    assert!(ctrl.is_animating(), "front animation must still be running");

    // Advance past front animation duration (3500ms >= 3000ms): last_written_brightness is still
    // None so black-idle completion hits restore_br and surfaces WriteFailed.
    clock.advance(Duration::from_millis(1800));
    let complete_black_err = ctrl
        .advance_result(3500)
        .expect_err("black-idle completion brightness restore failure must surface");
    assert!(matches!(complete_black_err, LightingError::WriteFailed(_)));
    assert!(!ctrl.is_animating());

    // Non-black idle color completion with brightness restore error: again start lid_logo with
    // Flash so completion turns lid logo OFF and requires restoring front brightness.
    transport.fail_brightness.store(false, Ordering::SeqCst);
    clock.advance(Duration::from_secs(10));
    ctrl.configure(&json!({
        "managed": true,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 180,
                "mode": "Pulse (stays on)",
                "color_mode": [0x11, 0x22, 0x33]
            }
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 100,
            "color": [0, 255, 0],
            "notify_enabled": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 100,
                    "mode": "Flash (stays off)",
                    "color_mode": [0, 255, 0]
                }
            }
        }
    }))
    .expect("set non-black color");
    assert_eq!(
        ctrl.settings().ac.color_mode,
        ucc_lighting::LightbarColorMode::Fixed(RgbColor::new(0x11, 0x22, 0x33))
    );
    assert!(ctrl.trigger_notification().expect("trigger notify 2"));
    transport.fail_brightness.store(true, Ordering::SeqCst);
    clock.advance(Duration::from_millis(2500));
    let complete_color_err = ctrl
        .advance_result(2500)
        .expect_err("non-black completion brightness restore failure must surface");
    assert!(matches!(complete_color_err, LightingError::WriteFailed(_)));
    assert!(!ctrl.is_animating());
}

#[test]
fn lightbar_lid_logo_start_failure_restores_front_idle_and_disarms_animation() {
    let transport = Arc::new(ScriptedLightbarTransport::new(true));
    let clock = Arc::new(FakeClock::new());
    let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
    ctrl.discover();
    ctrl.set_power_mode(LightbarPowerMode::Ac);

    ctrl.configure(&json!({
        "managed": true,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 128,
                "mode": "Pulse (stays on)",
                "color_mode": [0x11, 0x22, 0x33]
            }
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 100,
            "color": [0, 255, 0],
            "notify_enabled": true,
            "welcome_anim": false
        }
    }))
    .expect("configure");
    assert_eq!(ctrl.settings().ac.brightness_val, 128);
    assert!(ctrl.settings().lid_logo.is_some());

    // Fail lid logo write on trigger so front animation rolls back via restore_front_idle_hardware().
    transport.brightness_writes.lock().unwrap().clear();
    let logo_calls_before = transport.lid_logo_calls.load(Ordering::SeqCst);
    transport.fail_lid_logo.store(true, Ordering::SeqCst);
    let err = ctrl
        .trigger_notification()
        .expect_err("lid logo start failure must surface WriteFailed");
    assert!(matches!(err, LightingError::WriteFailed(_)));
    assert!(
        !ctrl.is_animating(),
        "failed lid logo start must disarm front animation"
    );
    assert!(
        transport.lid_logo_calls.load(Ordering::SeqCst) > logo_calls_before,
        "trigger_notification must attempt write_lid_logo"
    );
    assert_eq!(
        transport.brightness_writes.lock().unwrap().last().copied(),
        Some(128),
        "failed lid logo start must restore configured front idle brightness"
    );
}

// ---------------------------------------------------------------------------
// 4. hid_transport.rs: EC lid logo hook & ITE 7001 lightbar/zone2 paths
// ---------------------------------------------------------------------------

#[test]
fn uniwill_hid_transport_invokes_ec_lid_logo_hook_and_ite7001_zone2_restore() {
    let hid = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        path: "/dev/hidraw-lb-7001".to_string(),
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
    }]));

    let hook_calls: Arc<Mutex<Vec<(bool, RgbColor, u8)>>> = Arc::new(Mutex::new(Vec::new()));
    let hook_calls_clone = Arc::clone(&hook_calls);
    let transport = UniwillHidTransport::new(Arc::clone(&hid) as _).with_ec_lid_logo_hook(
        Arc::new(move |enabled, rgb, br| {
            hook_calls_clone.lock().unwrap().push((enabled, rgb, br));
            Ok(())
        }),
    );

    assert!(transport.detect_lightbar().expect("detect 7001").is_some());
    assert!(transport.has_lid_logo().expect("has_lid_logo 7001"));

    // Write front lightbar zones + non-zero brightness so zone2 colors are cached.
    transport
        .write_lightbar_brightness(200)
        .expect("write brightness 200");
    transport
        .write_lightbar_zones(&[
            RgbColor::new(10, 20, 30),
            RgbColor::new(40, 50, 60),
            RgbColor::new(70, 80, 90),
            RgbColor::new(100, 110, 120),
        ])
        .expect("write 7001 zones");

    // Turn lid logo ON -> invokes EC lid logo hook (line 1183).
    transport
        .write_lid_logo(true, RgbColor::new(255, 0, 128), 200)
        .expect("write_lid_logo on");
    assert_eq!(
        hook_calls.lock().unwrap().as_slice(),
        &[(true, RgbColor::new(255, 0, 128), 200)]
    );

    // Turn lid logo OFF -> restores cached zone2 colors on ITE 7001 (lines 1237, 1239).
    hid.clear_reports();
    transport
        .write_lid_logo(false, RgbColor::BLACK, 0)
        .expect("write_lid_logo off");
    assert_eq!(
        hook_calls.lock().unwrap().last(),
        Some(&(false, RgbColor::BLACK, 0))
    );
    let restore_reports = hid.recorded_reports();
    assert!(
        restore_reports
            .iter()
            .any(|(_, r)| r.len() >= 2 && r[0] == 0x1A && r[1] == 0x02),
        "turning off lid logo on ITE 7001 must re-enable Zone 2 power (0x1A 0x02)"
    );
    assert!(
        restore_reports
            .iter()
            .any(|(_, r)| r.len() >= 2 && r[0] == 0x08 && r[1] == 0x22),
        "turning off lid logo on ITE 7001 must commit Zone 2 restore (0x08 0x22)"
    );
}

// ---------------------------------------------------------------------------
// 5. hidraw_linux.rs & windows_hid.rs: Feature report length bounds checks
// ---------------------------------------------------------------------------

#[test]
fn hidraw_linux_get_feature_report_rejects_overflow_length() {
    let dir = TempDir::new().expect("tempdir");
    let transport = HidrawDeviceTransport::with_roots(dir.path(), dir.path());
    let err = transport
        .get_feature_report("/dev/hidraw0", usize::MAX)
        .expect_err("usize::MAX feature report length must fail");
    #[cfg(target_os = "linux")]
    assert!(matches!(err, LightingError::InvalidConfig(_)));
    #[cfg(not(target_os = "linux"))]
    assert!(matches!(err, LightingError::Unavailable));
}

#[test]
fn windows_hid_get_feature_report_rejects_zero_length() {
    let api = Arc::new(MockWinHidSysApi::new(Vec::new()));
    let transport = WindowsHidTransport::new(api);
    let err = transport
        .get_feature_report(r"\\?\hid#vid_048d&pid_7000", 0)
        .expect_err("zero-length feature report read must fail InvalidConfig");
    assert!(matches!(err, LightingError::InvalidConfig(_)));
}
