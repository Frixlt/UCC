// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration tests for P1-02, P1-03, P1-04, P1-05 (audit P1-25):
//! - `boot_lighting_saved` persists in `settings.json` (`settings.extra["hardwareBootLighting"]`)
//!   and reloads across `LiveUccdBackend` restarts.
//! - `get_hardware_boot_lighting_json` gates `0x88` readback and filters `lightbar` (`ctrl=0x22`)
//!   vs `lid_logo` (`ctrl=0x23`) while preserving `saved`.
//! - `save_hardware_boot_lighting_json` validates payload size (>1 MiB), JSON, unknown target,
//!   and clamps enabled `timeout` to `1..=30`.
//! - `hwEffect` persists in `settings.extra["keyboardHwEffect"]`, is restored in
//!   `activate_hardware()`, and is cleared when static `keyboardBacklightStates` is applied.

use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ucc_config::ConfigManager;
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
    PlatformBackend, PlatformBackendKind, PlatformCapabilities, PowerDeviceController, Sysfs,
    TelemetryConfig,
};
use ucc_lighting::{
    HwEffectReadback, HwEffectSpec, KeyboardCapabilities, LightbarCapabilities, LightingError,
    LightingTransport, RgbColor,
};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

#[derive(Default)]
struct FakeBootState {
    kb_hw_effect: Option<HwEffectReadback>,
    lb_hw_effect: Option<HwEffectReadback>,
    saved_kb_boots: Vec<(bool, u8, HwEffectSpec)>,
    saved_lb_boots: Vec<(bool, bool, u8, HwEffectSpec)>,
    applied_kb_effects: Vec<HwEffectSpec>,
    applied_kb_brightness: Vec<u32>,
    kb_colors: Vec<RgbColor>,
}

#[derive(Clone, Default)]
struct FakeBootLightingTransport {
    state: Arc<Mutex<FakeBootState>>,
}

impl FakeBootLightingTransport {
    fn new() -> Self {
        Self::default()
    }

    fn set_kb_readback(&self, rb: Option<HwEffectReadback>) {
        self.state.lock().unwrap().kb_hw_effect = rb;
    }

    fn set_lb_readback(&self, rb: Option<HwEffectReadback>) {
        self.state.lock().unwrap().lb_hw_effect = rb;
    }
}

impl LightingTransport for FakeBootLightingTransport {
    fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
        Ok(Some(KeyboardCapabilities {
            zones: 1,
            max_brightness: 50,
            max_red: 255,
            max_green: 255,
            max_blue: 255,
            led_ids: vec![0],
        }))
    }

    fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
        Ok(())
    }

    fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        self.state
            .lock()
            .unwrap()
            .applied_kb_brightness
            .push(brightness);
        Ok(())
    }

    fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError> {
        self.state.lock().unwrap().kb_colors = colors.to_vec();
        Ok(())
    }

    fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
        let colors = self.state.lock().unwrap().kb_colors.clone();
        if colors.is_empty() {
            Ok(vec![RgbColor::new(0, 0, 0)])
        } else {
            Ok(colors)
        }
    }

    fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
        Ok(Some(LightbarCapabilities {
            zones: 4,
            max_brightness: 100,
        }))
    }

    fn write_lightbar_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
        Ok(())
    }

    fn write_lightbar_color(&self, _rgb: RgbColor) -> Result<(), LightingError> {
        Ok(())
    }

    fn write_keyboard_effect(&self, spec: &HwEffectSpec) -> Result<(), LightingError> {
        self.state.lock().unwrap().applied_kb_effects.push(*spec);
        Ok(())
    }

    fn read_keyboard_hw_effect(&self) -> Result<Option<HwEffectReadback>, LightingError> {
        Ok(self.state.lock().unwrap().kb_hw_effect)
    }

    fn read_lightbar_hw_effect(&self) -> Result<Option<HwEffectReadback>, LightingError> {
        Ok(self.state.lock().unwrap().lb_hw_effect)
    }

    fn save_keyboard_boot_effect(
        &self,
        enabled: bool,
        timeout: u8,
        spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        self.state
            .lock()
            .unwrap()
            .saved_kb_boots
            .push((enabled, timeout, *spec));
        Ok(())
    }

    fn save_lightbar_boot_effect(
        &self,
        is_logo: bool,
        enabled: bool,
        timeout: u8,
        spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        self.state
            .lock()
            .unwrap()
            .saved_lb_boots
            .push((is_logo, enabled, timeout, *spec));
        Ok(())
    }
}

fn default_uniwill_caps() -> PlatformCapabilities {
    PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            fans_min_speed: 20,
            fans_off_available: true,
            fan_control: true,
            water_cooler_supported: false,
            webcam_switch: true,
            ctgp_supported: true,
            hwp_dynamic_boost_supported: true,
            tdp_control: true,
            charging_thresholds: true,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    }
}

fn build_backend(tmp: &Path, transport: FakeBootLightingTransport) -> Arc<LiveUccdBackend> {
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(tmp.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/temp1_input"), "50000");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/online"), "1");

    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    platform.set_fan_temp(0, 50);
    platform.set_fan_temp(1, 48);
    platform.set_fan_speed(0, 30);
    platform.set_fan_speed(1, 30);
    platform.set_tdp_limits(0, (15, 90));
    platform.set_tdp_limits(1, (20, 120));
    platform.set_tdp_limits(2, (25, 140));
    let _ = platform.set_tdp(0, 45);
    let _ = platform.set_tdp(1, 65);
    let _ = platform.set_tdp(2, 85);
    let _ = platform.set_perf_profile(2);
    let _ = platform.set_tcc_offset(10);

    let config_path = tmp.join("settings.json");
    Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Test Laptop".into(),
        platform,
        sysfs: sysfs as Arc<dyn Sysfs>,
        lighting_transport: Arc::new(transport),
        config_manager: ConfigManager::with_custom_path(config_path),
        sys_root: tmp.to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            tmp.join("sys"),
            tmp.join("proc"),
            default_process_runner(),
            tmp.join("bin"),
        ),
        lid_policy: LidPolicyConfig {
            ignore_lid_on_ac: true,
            ac_unplug_debounce: Duration::from_secs(3),
        },
    }))
}

fn sample_hw_effect_json() -> Value {
    json!({
        "code": 2,
        "speed": 5,
        "brightness": 40,
        "direction": 1,
        "cycle": false,
        "palette": [[10, 120, 255]]
    })
}

#[test]
fn boot_lighting_validation_and_timeout_clamp() {
    let tmp = tempfile::tempdir().unwrap();
    let transport = FakeBootLightingTransport::new();
    let backend = build_backend(tmp.path(), transport.clone());

    // >1 MiB payload rejected
    let oversized = format!(
        "{{\"target\":\"keyboard\",\"pad\":\"{}\"}}",
        "a".repeat(1024 * 1024 + 16)
    );
    assert!(!backend.save_hardware_boot_lighting_json(&oversized));

    // Invalid JSON rejected
    assert!(!backend.save_hardware_boot_lighting_json("{not-json"));

    // Unknown target rejected
    let unknown = json!({
        "target": "mousepad",
        "enabled": true,
        "timeout": 5,
        "hw_effect": sample_hw_effect_json(),
    })
    .to_string();
    assert!(!backend.save_hardware_boot_lighting_json(&unknown));

    // enabled=true with timeout=0 clamps to 1
    let kb_low = json!({
        "target": "keyboard",
        "enabled": true,
        "timeout": 0,
        "hw_effect": sample_hw_effect_json(),
    })
    .to_string();
    assert!(backend.save_hardware_boot_lighting_json(&kb_low));

    // enabled=true with timeout=99 clamps to 30
    let lb_high = json!({
        "target": "lightbar",
        "enabled": true,
        "timeout": 99,
        "hw_effect": sample_hw_effect_json(),
    })
    .to_string();
    assert!(backend.save_hardware_boot_lighting_json(&lb_high));

    // enabled=false with timeout=0 stays 0
    let logo_off = json!({
        "target": "lid_logo",
        "enabled": false,
        "timeout": 0,
        "hw_effect": sample_hw_effect_json(),
    })
    .to_string();
    assert!(backend.save_hardware_boot_lighting_json(&logo_off));

    let st = transport.state.lock().unwrap();
    assert_eq!(st.saved_kb_boots.len(), 1);
    assert!(st.saved_kb_boots[0].0);
    assert_eq!(st.saved_kb_boots[0].1, 1);
    assert_eq!(st.saved_lb_boots.len(), 2);
    assert!(!st.saved_lb_boots[0].0); // lightbar
    assert_eq!(st.saved_lb_boots[0].2, 30);
    assert!(st.saved_lb_boots[1].0); // lid_logo
    assert!(!st.saved_lb_boots[1].1);
    assert_eq!(st.saved_lb_boots[1].2, 0);
}

#[test]
fn boot_lighting_filters_lightbar_and_lid_logo_by_ctrl() {
    let tmp = tempfile::tempdir().unwrap();
    let transport = FakeBootLightingTransport::new();
    let backend = build_backend(tmp.path(), transport.clone());

    transport.set_kb_readback(HwEffectReadback::from_raw([
        0x88, 0x03, 0x02, 5, 40, 1, 1, 0,
    ]));

    // ctrl=0x22 -> front lightbar only
    transport.set_lb_readback(HwEffectReadback::from_raw([
        0x88, 0x22, 0x02, 5, 80, 1, 1, 0,
    ]));
    let v1: Value = serde_json::from_str(&backend.get_hardware_boot_lighting_json()).unwrap();
    assert_eq!(v1["keyboard"]["live_0x88"]["ctrl"], 0x03);
    assert_eq!(v1["lightbar"]["live_0x88"]["ctrl"], 0x22);
    assert!(v1["lid_logo"]["live_0x88"].is_null());

    // ctrl=0x23 -> lid_logo only
    transport.set_lb_readback(HwEffectReadback::from_raw([
        0x88, 0x23, 0x02, 5, 80, 1, 1, 0,
    ]));
    let v2: Value = serde_json::from_str(&backend.get_hardware_boot_lighting_json()).unwrap();
    assert!(v2["lightbar"]["live_0x88"].is_null());
    assert_eq!(v2["lid_logo"]["live_0x88"]["ctrl"], 0x23);

    // unknown ctrl=0x21 -> both null
    transport.set_lb_readback(HwEffectReadback::from_raw([
        0x88, 0x21, 0x02, 5, 80, 1, 1, 0,
    ]));
    let v3: Value = serde_json::from_str(&backend.get_hardware_boot_lighting_json()).unwrap();
    assert!(v3["lightbar"]["live_0x88"].is_null());
    assert!(v3["lid_logo"]["live_0x88"].is_null());
}

#[test]
fn boot_lighting_saved_persists_across_backend_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let transport1 = FakeBootLightingTransport::new();
    let backend1 = build_backend(tmp.path(), transport1);

    let payload = json!({
        "target": "keyboard",
        "enabled": true,
        "timeout": 7,
        "hw_effect": sample_hw_effect_json(),
    })
    .to_string();
    assert!(backend1.save_hardware_boot_lighting_json(&payload));
    drop(backend1);

    // Reload fresh backend from the same settings.json
    let transport2 = FakeBootLightingTransport::new();
    let backend2 = build_backend(tmp.path(), transport2);
    let parsed: Value = serde_json::from_str(&backend2.get_hardware_boot_lighting_json()).unwrap();
    assert_eq!(parsed["keyboard"]["saved"]["enabled"], true);
    assert_eq!(parsed["keyboard"]["saved"]["timeout"], 7);
    assert!(!parsed["keyboard"]["saved"]["hw_effect"].is_null());
}

#[test]
fn hw_effect_persists_restores_on_activate_and_clears_on_static_states() {
    let tmp = tempfile::tempdir().unwrap();
    let transport1 = FakeBootLightingTransport::new();
    let backend1 = build_backend(tmp.path(), transport1.clone());

    let fx_payload = json!({ "hwEffect": sample_hw_effect_json() }).to_string();
    assert!(backend1.set_keyboard_backlight_states_json(&fx_payload));
    assert_eq!(transport1.state.lock().unwrap().applied_kb_effects.len(), 1);
    drop(backend1);

    // Restart backend and verify activate_hardware restores hwEffect
    let transport2 = FakeBootLightingTransport::new();
    let backend2 = build_backend(tmp.path(), transport2.clone());
    backend2.activate_hardware();
    assert_eq!(transport2.state.lock().unwrap().applied_kb_effects.len(), 1);

    // Apply static keyboardBacklightStates and verify keyboardHwEffect is cleared
    let static_payload = json!([
        {
            "mode": 0,
            "brightness": 25,
            "red": 255,
            "green": 0,
            "blue": 0
        }
    ])
    .to_string();
    assert!(backend2.set_keyboard_backlight_states_json(&static_payload));
    drop(backend2);

    let raw_settings = std::fs::read_to_string(tmp.path().join("settings.json")).unwrap();
    let settings_val: Value = serde_json::from_str(&raw_settings).unwrap();
    assert!(settings_val.get("keyboardHwEffect").is_none());

    let transport3 = FakeBootLightingTransport::new();
    let backend3 = build_backend(tmp.path(), transport3.clone());
    backend3.activate_hardware();
    assert_eq!(transport3.state.lock().unwrap().applied_kb_effects.len(), 0);
}
