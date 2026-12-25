// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration tests for M14 / ADR-05 `/dev/uwcc` backend selection, HID lighting preference,
//! real tachometer RPM telemetry, `PWUP` / `tccOffset` integration, and `TuxedoIoBackend`
//! rollback / zero-regression guarantees.

use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use ucc_config::ConfigManager;
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, requests, DeviceCapabilities, DeviceVendor, DmiInfo, MockHardwareIo,
    MockPlatformBackend, MockSysfs, MockUwccTransport, PlatformBackend, PlatformBackendKind,
    PlatformBackendSelection, PlatformCapabilities, PlatformWrite, PowerDeviceController, Sysfs,
    TelemetryConfig, TuxedoIoBackend, UwccBackend, UwccTransportWrite,
};
use ucc_lighting::MockLightingTransport;
use uccd::{
    has_ite_sysfs_leds, lighting_transport_kind_for, resolve_platform_backend_choice,
    select_lighting_transport, select_lighting_transport_with_platform,
    select_platform_backend_with_openers, LidPolicyConfig, LightingTransportKind, LiveUccdBackend,
    UccdDependencies,
};
use zbus::zvariant::OwnedValue;

fn extract_nested_i32(map: &HashMap<String, OwnedValue>, key: &str) -> Option<i32> {
    let val = map.get(key)?;
    if let Ok(dict) = <HashMap<String, OwnedValue>>::try_from(val.clone()) {
        if let Some(data) = dict.get("data") {
            return i32::try_from(data).ok();
        }
    }
    i32::try_from(val).ok()
}

fn build_backend_with_platform(
    tmp: &Path,
    platform: Arc<dyn PlatformBackend>,
    sysfs: Arc<MockSysfs>,
) -> LiveUccdBackend {
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/online"), "1");
    let lighting = Arc::new(MockLightingTransport::new());
    LiveUccdBackend::new(UccdDependencies {
        device_name: "MECHREVO YAOSHI X6AR55xY".to_string(),
        platform,
        sysfs,
        lighting_transport: lighting,
        config_manager: ConfigManager::with_custom_path(tmp.join("settings.json")),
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
    })
}

fn make_mock_platform(kind: PlatformBackendKind) -> Arc<MockPlatformBackend> {
    let caps = PlatformCapabilities {
        backend: kind,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            fans_min_speed: 20,
            fans_off_available: true,
            fan_control: true,
            water_cooler_supported: true,
            ctgp_supported: true,
            hwp_dynamic_boost_supported: true,
            tdp_control: true,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    };
    let mock = Arc::new(MockPlatformBackend::new(caps));
    mock.set_fan_temp(0, 61);
    mock.set_fan_temp(1, 52);
    mock.set_fan_speed(0, 45);
    mock.set_fan_speed(1, 35);
    mock.set_tdp_limits(0, (15, 90));
    mock.set_tdp_limits(1, (20, 120));
    mock.set_tdp_limits(2, (25, 140));
    mock
}

#[test]
fn backend_choice_priority_env_over_settings_over_auto() {
    assert_eq!(
        resolve_platform_backend_choice(None, None),
        PlatformBackendSelection::Auto
    );
    assert_eq!(
        resolve_platform_backend_choice(None, Some("uwcc")),
        PlatformBackendSelection::Uwcc
    );
    assert_eq!(
        resolve_platform_backend_choice(None, Some("tuxedo_io")),
        PlatformBackendSelection::TuxedoIo
    );
    assert_eq!(
        resolve_platform_backend_choice(Some("tuxedo_io"), Some("uwcc")),
        PlatformBackendSelection::TuxedoIo
    );
    assert_eq!(
        resolve_platform_backend_choice(Some("uwcc"), Some("tuxedo_io")),
        PlatformBackendSelection::Uwcc
    );
    assert_eq!(
        resolve_platform_backend_choice(Some("invalid"), Some("tuxedo_io")),
        PlatformBackendSelection::TuxedoIo
    );
}

#[test]
fn select_platform_backend_auto_prefers_uwcc_then_falls_back_to_tuxedo_io_then_unsupported() {
    let sysfs: Arc<dyn Sysfs> = Arc::new(MockSysfs::new());
    let dmi = DmiInfo::default();

    let tuxedo_called = AtomicBool::new(false);
    let selected = select_platform_backend_with_openers(
        None,
        Some("auto"),
        &dmi,
        &sysfs,
        || Some(make_mock_platform(PlatformBackendKind::Uwcc)),
        || {
            tuxedo_called.store(true, Ordering::SeqCst);
            Some(make_mock_platform(PlatformBackendKind::TuxedoIo))
        },
    );
    assert_eq!(selected.kind(), PlatformBackendKind::Uwcc);
    assert!(
        !tuxedo_called.load(Ordering::SeqCst),
        "auto mode should not open /dev/tuxedo_io when /dev/uwcc succeeds"
    );

    let fallback = select_platform_backend_with_openers(
        None,
        Some("auto"),
        &dmi,
        &sysfs,
        || None,
        || Some(make_mock_platform(PlatformBackendKind::TuxedoIo)),
    );
    assert_eq!(fallback.kind(), PlatformBackendKind::TuxedoIo);
    assert!(fallback.is_available());

    let unsupported =
        select_platform_backend_with_openers(None, None, &dmi, &sysfs, || None, || None);
    assert_eq!(unsupported.kind(), PlatformBackendKind::Unsupported);
    assert!(!unsupported.is_available());
}

#[test]
fn select_platform_backend_explicit_uwcc_never_falls_back_to_tuxedo_io() {
    let sysfs: Arc<dyn Sysfs> = Arc::new(MockSysfs::new());
    let dmi = DmiInfo::default();
    let tuxedo_called = AtomicBool::new(false);

    let selected = select_platform_backend_with_openers(
        None,
        Some("uwcc"),
        &dmi,
        &sysfs,
        || None,
        || {
            tuxedo_called.store(true, Ordering::SeqCst);
            Some(make_mock_platform(PlatformBackendKind::TuxedoIo))
        },
    );
    assert_eq!(selected.kind(), PlatformBackendKind::Unsupported);
    assert!(!selected.is_available());
    assert!(
        !tuxedo_called.load(Ordering::SeqCst),
        "explicit uwcc must not silently fall back to tuxedo_io"
    );
}

#[test]
fn select_platform_backend_explicit_tuxedo_io_guarantees_clean_rollback() {
    let sysfs: Arc<dyn Sysfs> = Arc::new(MockSysfs::new());
    let dmi = DmiInfo::default();
    let uwcc_called = AtomicBool::new(false);

    let selected = select_platform_backend_with_openers(
        Some("tuxedo_io"),
        Some("uwcc"),
        &dmi,
        &sysfs,
        || {
            uwcc_called.store(true, Ordering::SeqCst);
            Some(make_mock_platform(PlatformBackendKind::Uwcc))
        },
        || Some(make_mock_platform(PlatformBackendKind::TuxedoIo)),
    );
    assert_eq!(selected.kind(), PlatformBackendKind::TuxedoIo);
    assert!(selected.is_available());
    assert!(
        !uwcc_called.load(Ordering::SeqCst),
        "explicit tuxedo_io must never open /dev/uwcc"
    );

    let missing = select_platform_backend_with_openers(
        None,
        Some("tuxedo_io"),
        &dmi,
        &sysfs,
        || Some(make_mock_platform(PlatformBackendKind::Uwcc)),
        || None,
    );
    assert_eq!(missing.kind(), PlatformBackendKind::Unsupported);
    assert!(!missing.is_available());
}

#[test]
fn lighting_transport_selection_prefers_hidraw_on_uwcc_and_preserves_sysfs_on_tuxedo_io() {
    let sysfs = MockSysfs::new();
    let root = Path::new("/mock_root");

    assert!(!has_ite_sysfs_leds(&sysfs, root));
    // Without ite_8291 sysfs LEDs, even TuxedoIo falls back to direct USB hidraw transport.
    assert_eq!(
        lighting_transport_kind_for(PlatformBackendKind::TuxedoIo, &sysfs, root),
        LightingTransportKind::Hidraw
    );
    let hid_no_sysfs = select_lighting_transport(PlatformBackendKind::TuxedoIo, &sysfs, root);
    assert!(hid_no_sysfs.detect_keyboard().is_ok());

    // Populate ite_8291 sysfs LED node.
    sysfs.set_file(
        root.join("sys/class/leds/rgb:kbd_backlight/brightness"),
        "50",
    );
    assert!(has_ite_sysfs_leds(&sysfs, root));

    // Uwcc prefers hidraw even when sysfs LED nodes exist; TuxedoIo preserves sysfs.
    assert_eq!(
        lighting_transport_kind_for(PlatformBackendKind::Uwcc, &sysfs, root),
        LightingTransportKind::Hidraw
    );
    assert_eq!(
        lighting_transport_kind_for(PlatformBackendKind::TuxedoIo, &sysfs, root),
        LightingTransportKind::Sysfs
    );
    let hid_uwcc = select_lighting_transport(PlatformBackendKind::Uwcc, &sysfs, root);
    let sysfs_tuxedo = select_lighting_transport(PlatformBackendKind::TuxedoIo, &sysfs, root);
    assert!(hid_uwcc.detect_keyboard().is_ok());
    assert!(sysfs_tuxedo.detect_keyboard().is_ok());

    let uwcc_platform: Arc<dyn PlatformBackend> = make_mock_platform(PlatformBackendKind::Uwcc);
    let hid_uwcc_wired = select_lighting_transport_with_platform(&uwcc_platform, &sysfs, root);
    assert_eq!(
        lighting_transport_kind_for(uwcc_platform.kind(), &sysfs, root),
        LightingTransportKind::Hidraw
    );
    assert!(hid_uwcc_wired.detect_keyboard().is_ok());

    let win_platform: Arc<dyn PlatformBackend> =
        make_mock_platform(PlatformBackendKind::WindowsWmi);
    let hid_win_wired = select_lighting_transport_with_platform(&win_platform, &sysfs, root);
    assert_eq!(
        lighting_transport_kind_for(win_platform.kind(), &sysfs, root),
        LightingTransportKind::Hidraw
    );
    assert!(hid_win_wired.detect_keyboard().is_ok());
}

#[test]
fn uwcc_backend_reports_real_rpm_tcc_offset_and_backend_kind_without_breaking_dbus_schema() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(tmp.path().join("sys/module/uwcc_rs/version"), "0.1.0");
    sysfs.set_file(tmp.path().join("dev/uwcc"), "");

    let platform = make_mock_platform(PlatformBackendKind::Uwcc);
    platform.set_fan_rpm(0, 3250);
    platform.set_fan_rpm(1, 2900);
    platform.set_mock_tcc_offset(10);

    let backend = build_backend_with_platform(tmp.path(), platform, sysfs);
    let _tick = backend.tick_fans_once();

    assert_eq!(backend.latest_fan_rpm(0), Some(3250));
    assert_eq!(backend.latest_fan_rpm(1), Some(2900));

    let cpu_map = backend.get_fan_data_cpu();
    assert_eq!(extract_nested_i32(&cpu_map, "temp"), Some(61));
    assert_eq!(extract_nested_i32(&cpu_map, "realRpm"), Some(3250));

    let gpu_map = backend.get_fan_data_gpu1();
    assert_eq!(extract_nested_i32(&gpu_map, "temp"), Some(52));
    assert_eq!(extract_nested_i32(&gpu_map, "realRpm"), Some(2900));

    let sys_info: Value =
        serde_json::from_str(&backend.get_system_info_json()).expect("valid system info json");
    assert_eq!(sys_info["platformBackend"], "uwcc");
    assert_eq!(sys_info["tccOffset"], 10);
    assert_eq!(sys_info["realRpm"][0], 3250);
    assert_eq!(sys_info["realRpm"][1], 2900);

    let health: Value =
        serde_json::from_str(&backend.get_driver_health_json()).expect("valid driver health json");
    assert_eq!(health["platformBackend"], "uwcc");
    assert_eq!(health["healthy"], true);
}

#[cfg(not(windows))]
#[test]
fn uwcc_driver_health_reports_missing_dev_node_when_uwcc_rs_module_is_loaded() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(tmp.path().join("sys/module/uwcc_rs/version"), "0.1.0");

    // Simulate /dev/uwcc missing at startup so backend degrades to Unsupported.
    let platform = make_mock_platform(PlatformBackendKind::Unsupported);
    platform.set_available(false);
    let backend = build_backend_with_platform(tmp.path(), platform, sysfs);

    let health: Value =
        serde_json::from_str(&backend.get_driver_health_json()).expect("valid driver health json");
    assert_eq!(health["healthy"], false);
    let message = health["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("/dev/uwcc"),
        "expected UWCC /dev/uwcc diagnostic, got: {message}"
    );
    assert!(
        !message.contains("TUXEDO"),
        "must not misdiagnose UWCC failure as TUXEDO: {message}"
    );
}

#[test]
fn uwcc_water_cooler_connect_disconnect_suspend_and_shutdown_toggle_pwup() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());

    // 1. Verify against real UwccBackend over MockUwccTransport.
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let uwcc_platform: Arc<dyn PlatformBackend> = Arc::new(UwccBackend::new(
        Arc::clone(&transport) as Arc<dyn ucc_hardware::UwccTransport>,
        None,
        Some(Arc::clone(&sysfs) as Arc<dyn Sysfs>),
    ));
    let backend = build_backend_with_platform(tmp.path(), uwcc_platform, Arc::clone(&sysfs));

    backend.set_cooler_connected_state(true);
    assert!(
        transport.journal().iter().any(|w| matches!(
            w,
            UwccTransportWrite::Pwup {
                enable: true,
                level: 1
            }
        )),
        "expected PWUP enable on water cooler connect"
    );

    transport.clear_journal();
    backend.set_cooler_connected_state(false);
    assert!(
        transport.journal().iter().any(|w| matches!(
            w,
            UwccTransportWrite::Pwup {
                enable: false,
                level: 0
            }
        )),
        "expected PWUP disable on water cooler disconnect"
    );

    // 2. Verify suspend and shutdown always disable PWUP and restore fans auto.
    let mock_platform = make_mock_platform(PlatformBackendKind::Uwcc);
    let backend2 = build_backend_with_platform(tmp.path(), Arc::clone(&mock_platform) as _, sysfs);
    backend2.set_cooler_connected_state(true);
    mock_platform.clear_journal();

    backend2.on_system_suspend();
    assert!(
        !backend2.get_water_cooler_connected(),
        "on_system_suspend must reset water_cooler_connected so resume reconnect re-enables PWUP"
    );
    assert!(
        mock_platform.journal().contains(&PlatformWrite::SetPwup {
            enable: false,
            level: 0
        }),
        "on_system_suspend must disable PWUP"
    );

    mock_platform.clear_journal();
    backend2.on_system_resume();
    backend2.set_cooler_connected_state(true);
    assert!(
        mock_platform.journal().contains(&PlatformWrite::SetPwup {
            enable: true,
            level: 1
        }),
        "reconnect after suspend/resume must re-enable PWUP"
    );

    mock_platform.clear_journal();
    backend2.shutdown();
    let journal = mock_platform.journal();
    assert!(
        journal.contains(&PlatformWrite::SetPwup {
            enable: false,
            level: 0
        }),
        "shutdown must disable PWUP"
    );
    assert!(
        journal.contains(&PlatformWrite::SetFansAuto),
        "shutdown must restore firmware automatic fan control"
    );
}

#[test]
fn tuxedo_io_backend_zero_regression_omits_real_rpm_and_tcc_offset() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());
    let hw = MockHardwareIo::new();
    hw.set_i32_read(requests::R_HWCHECK_UW, 1);
    let dmi = DmiInfo::default();
    let tuxedo_backend: Arc<dyn PlatformBackend> =
        Arc::new(TuxedoIoBackend::new(hw, Some(&dmi), Some(sysfs.as_ref())));

    let backend = build_backend_with_platform(tmp.path(), tuxedo_backend, sysfs);
    let _tick = backend.tick_fans_once();

    // TuxedoIoBackend does not support read_fan_rpm or read_tcc_offset; existing D-Bus
    // payloads must stay clean without spurious fields.
    assert_eq!(backend.latest_fan_rpm(0), None);
    let cpu_map = backend.get_fan_data_cpu();
    assert!(
        !cpu_map.contains_key("realRpm"),
        "TuxedoIoBackend must not emit realRpm when read_fan_rpm is Unsupported"
    );

    let sys_info: Value =
        serde_json::from_str(&backend.get_system_info_json()).expect("valid system info json");
    assert_eq!(sys_info["platformBackend"], "tuxedo_io");
    assert!(
        sys_info.get("tccOffset").is_none(),
        "TuxedoIoBackend must omit tccOffset when Unsupported"
    );
    assert!(
        sys_info.get("realRpm").is_none(),
        "TuxedoIoBackend must omit realRpm when Unsupported"
    );

    // Water cooler PWUP calls must gracefully ignore PlatformError::Unsupported on TuxedoIoBackend.
    backend.set_cooler_connected_state(true);
    backend.set_cooler_connected_state(false);
    backend.shutdown();
}

#[test]
fn uwcc_system_info_reports_hardware_mux_state_when_supported() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let uwcc_platform: Arc<dyn PlatformBackend> = Arc::new(UwccBackend::new(
        Arc::clone(&transport) as Arc<dyn ucc_hardware::UwccTransport>,
        None,
        Some(Arc::clone(&sysfs) as Arc<dyn Sysfs>),
    ));
    let backend = build_backend_with_platform(tmp.path(), uwcc_platform, sysfs);

    let info: Value =
        serde_json::from_str(&backend.get_system_info_json()).expect("valid system info json");
    assert_eq!(info["mux"]["supported"], true);
    assert_eq!(info["mux"]["activeGpu"], "igpu");
    assert_eq!(info["mux"]["bootMode"], "dynamic");
}

#[test]
fn windows_wmi_driver_health_reports_healthy_or_wmi_error_never_tuxedo() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());

    let platform = make_mock_platform(PlatformBackendKind::WindowsWmi);
    let backend = build_backend_with_platform(tmp.path(), Arc::clone(&platform) as _, sysfs);

    let healthy_json: Value =
        serde_json::from_str(&backend.get_driver_health_json()).expect("valid driver health json");
    assert_eq!(healthy_json["platformBackend"], "windows_wmi");
    assert_eq!(healthy_json["healthy"], true);
    let healthy_msg = healthy_json["message"].as_str().unwrap_or_default();
    assert!(
        !healthy_msg.contains("TUXEDO") && !healthy_msg.contains("DKMS"),
        "WindowsWmi healthy payload must never mention Linux TUXEDO/DKMS: {healthy_msg}"
    );

    platform.set_available(false);
    let err_json: Value =
        serde_json::from_str(&backend.get_driver_health_json()).expect("valid driver health json");
    assert_eq!(err_json["platformBackend"], "windows_wmi");
    assert_eq!(err_json["healthy"], false);
    let err_msg = err_json["message"].as_str().unwrap_or_default();
    assert!(
        err_msg.contains("WMI") || err_msg.contains("AcpiTest_MULong"),
        "expected Windows WMI diagnostic when WindowsWmi is unavailable, got: {err_msg}"
    );
    assert!(
        !err_msg.contains("TUXEDO") && !err_msg.contains("DKMS"),
        "WindowsWmi failure must NEVER report Linux TUXEDO DKMS error: {err_msg}"
    );
}

#[test]
fn uwcc_system_info_handles_mux_active_dgpu_and_discrete_boot_mode() {
    use ucc_hardware::{
        UwccMuxState, UwccTransport, UWCC_FLAG_HAS_MUX, UWCC_MUX_ACTIVE_DGPU,
        UWCC_MUX_MODE_DGPU_ONLY,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());

    // 1. Active dGPU + discrete (dgpu_only) boot mode serialized under `mux`.
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    transport.set_mux_state(UwccMuxState {
        active_gpu: UWCC_MUX_ACTIVE_DGPU,
        boot_mode: UWCC_MUX_MODE_DGPU_ONLY,
    });
    let uwcc_platform: Arc<dyn PlatformBackend> = Arc::new(UwccBackend::new(
        Arc::clone(&transport) as Arc<dyn UwccTransport>,
        None,
        Some(Arc::clone(&sysfs) as Arc<dyn Sysfs>),
    ));
    let backend = build_backend_with_platform(tmp.path(), uwcc_platform, Arc::clone(&sysfs));

    let info: Value =
        serde_json::from_str(&backend.get_system_info_json()).expect("valid system info json");
    assert_eq!(info["mux"]["supported"], true);
    assert_eq!(info["mux"]["activeGpu"], "dgpu");
    assert_eq!(info["mux"]["bootMode"], "dgpu_only");

    // 2. Omit `mux` completely when hardware does not advertise UWCC_FLAG_HAS_MUX.
    let no_mux_transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info_without_mux = no_mux_transport.get_info().expect("mock uwcc info");
    info_without_mux.flags &= !UWCC_FLAG_HAS_MUX;
    no_mux_transport.set_info(info_without_mux);
    let no_mux_platform: Arc<dyn PlatformBackend> = Arc::new(UwccBackend::new(
        Arc::clone(&no_mux_transport) as Arc<dyn UwccTransport>,
        None,
        Some(Arc::clone(&sysfs) as Arc<dyn Sysfs>),
    ));
    let no_mux_backend = build_backend_with_platform(tmp.path(), no_mux_platform, sysfs);

    let no_mux_info: Value = serde_json::from_str(&no_mux_backend.get_system_info_json())
        .expect("valid system info json");
    assert!(
        no_mux_info.get("mux").is_none(),
        "system info must omit `mux` when MUX is unsupported, got: {no_mux_info}"
    );
}

#[test]
fn uwcc_mux_state_tracks_pending_boot_mode_and_cold_reboot_required() {
    use ucc_hardware::{
        UwccMuxState, UwccTransport, UWCC_MUX_ACTIVE_DGPU, UWCC_MUX_MODE_DGPU_ONLY,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    transport.set_mux_state(UwccMuxState {
        active_gpu: UWCC_MUX_ACTIVE_DGPU,
        boot_mode: UWCC_MUX_MODE_DGPU_ONLY,
    });
    let uwcc_platform: Arc<dyn PlatformBackend> = Arc::new(UwccBackend::new(
        Arc::clone(&transport) as Arc<dyn UwccTransport>,
        None,
        Some(Arc::clone(&sysfs) as Arc<dyn Sysfs>),
    ));
    let backend = build_backend_with_platform(tmp.path(), uwcc_platform, sysfs);

    let initial: Value =
        serde_json::from_str(&backend.get_mux_state_json()).expect("valid mux state json");
    assert_eq!(initial["bootMode"], "dgpu_only");
    assert_eq!(initial["pendingBootMode"], Value::Null);
    assert_eq!(initial["coldRebootRequired"], false);

    assert!(backend.set_mux_boot_mode("mshybrid"));
    // Keep active DPMF/boot_mode as dgpu_only until cold reboot while tracking SDMF/pendingBootMode.
    transport.set_mux_state(UwccMuxState {
        active_gpu: UWCC_MUX_ACTIVE_DGPU,
        boot_mode: UWCC_MUX_MODE_DGPU_ONLY,
    });

    let pending: Value =
        serde_json::from_str(&backend.get_mux_state_json()).expect("valid mux state json");
    assert_eq!(pending["bootMode"], "dgpu_only");
    assert_eq!(pending["pendingBootMode"], "mshybrid");
    assert_eq!(pending["coldRebootRequired"], true);

    assert!(backend.set_mux_boot_mode("dgpu_only"));
    let cleared: Value =
        serde_json::from_str(&backend.get_mux_state_json()).expect("valid mux state json");
    assert_eq!(cleared["pendingBootMode"], Value::Null);
    assert_eq!(cleared["coldRebootRequired"], false);
}

#[test]
fn uwcc_mux_prefers_uniwill_oem_magic_efivar_and_falls_back_on_mismatch() {
    use ucc_hardware::{
        efi_mux::{
            UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET, UNIWILL_OEM_MAGIC_EFIVAR_ATTRS,
            UNIWILL_OEM_MAGIC_EFIVAR_LEN, UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH,
        },
        UwccMuxState, UwccTransport, UWCC_MUX_ACTIVE_IGPU, UWCC_MUX_MODE_MSHYBRID,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let efivar_path = tmp.path().join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);
    std::fs::create_dir_all(efivar_path.parent().expect("efivar parent")).expect("mkdir");
    let mut initial_bytes = [0x55u8; UNIWILL_OEM_MAGIC_EFIVAR_LEN];
    initial_bytes[..4].copy_from_slice(&UNIWILL_OEM_MAGIC_EFIVAR_ATTRS);
    initial_bytes[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET] = 3; // mshybrid
    std::fs::write(&efivar_path, initial_bytes).expect("write OemMagicVariable");

    let sysfs = Arc::new(MockSysfs::new());
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    transport.set_mux_state(UwccMuxState {
        active_gpu: UWCC_MUX_ACTIVE_IGPU,
        boot_mode: UWCC_MUX_MODE_MSHYBRID,
    });
    let uwcc_platform: Arc<dyn PlatformBackend> = Arc::new(UwccBackend::new(
        Arc::clone(&transport) as Arc<dyn UwccTransport>,
        None,
        Some(Arc::clone(&sysfs) as Arc<dyn Sysfs>),
    ));
    let backend = build_backend_with_platform(tmp.path(), uwcc_platform, sysfs);

    assert!(backend.set_mux_boot_mode("dgpu_only"));
    let updated_bytes = std::fs::read(&efivar_path).expect("read updated OemMagicVariable");
    assert_eq!(updated_bytes[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET], 2);
    // MockUwccTransport::mux_set updates its internal state; verify it was NOT invoked.
    assert_eq!(
        transport.mux_get().expect("mux_get").boot_mode,
        UWCC_MUX_MODE_MSHYBRID
    );

    let pending: Value =
        serde_json::from_str(&backend.get_mux_state_json()).expect("valid mux state json");
    assert_eq!(pending["bootMode"], "mshybrid");
    assert_eq!(pending["pendingBootMode"], "dgpu_only");
    assert_eq!(pending["coldRebootRequired"], false);

    // Reverting restores OemMagicVariable offset 0x66 to 3 and clears pendingBootMode.
    assert!(backend.set_mux_boot_mode("mshybrid"));
    let reverted_bytes = std::fs::read(&efivar_path).expect("read reverted OemMagicVariable");
    assert_eq!(reverted_bytes[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET], 3);
    let reverted: Value =
        serde_json::from_str(&backend.get_mux_state_json()).expect("valid mux state json");
    assert_eq!(reverted["pendingBootMode"], Value::Null);
    assert_eq!(reverted["coldRebootRequired"], false);

    // Mismatched OemMagicVariable falls back to UWCC_IOC_MUX_SET and sets coldRebootRequired=true.
    let mut mismatch_bytes = initial_bytes;
    mismatch_bytes[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET] = 1; // igpu_only != mshybrid
    std::fs::write(&efivar_path, mismatch_bytes).expect("write mismatched OemMagicVariable");
    assert!(backend.set_mux_boot_mode("dgpu_only"));
    assert_eq!(transport.mux_get().expect("mux_get").boot_mode, 2);
    // Keep active DPMF/boot_mode as mshybrid until cold reboot while tracking pendingBootMode.
    transport.set_mux_state(UwccMuxState {
        active_gpu: UWCC_MUX_ACTIVE_IGPU,
        boot_mode: UWCC_MUX_MODE_MSHYBRID,
    });
    let fallback: Value =
        serde_json::from_str(&backend.get_mux_state_json()).expect("valid mux state json");
    assert_eq!(fallback["pendingBootMode"], "dgpu_only");
    assert_eq!(fallback["coldRebootRequired"], true);
}

#[test]
fn uwcc_driver_health_accepts_hidraw_keyboard_and_lightbar_without_sysfs_leds() {
    use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities};

    let build_with_lighting = |lighting: Arc<MockLightingTransport>| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(tmp.path().join("sys/module/uwcc_rs/version"), "1.2.0");
        sysfs.set_file(tmp.path().join("dev/uwcc"), "");
        sysfs.set_file(
            tmp.path().join("sys/class/dmi/id/board_name"),
            "YAOSHI Series-X6AR55xY",
        );
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        let platform: Arc<dyn PlatformBackend> = Arc::new(UwccBackend::new(
            transport,
            None,
            Some(Arc::clone(&sysfs) as Arc<dyn Sysfs>),
        ));
        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "MECHREVO YAOSHI Series-X6AR55xY".to_string(),
            platform,
            sysfs,
            lighting_transport: lighting,
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: LidPolicyConfig {
                ignore_lid_on_ac: true,
                ac_unplug_debounce: Duration::from_secs(3),
            },
        });
        backend.activate_hardware();
        (tmp, backend)
    };

    let hid_lighting = Arc::new(MockLightingTransport::new());
    hid_lighting.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 126,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: (0..126).collect(),
    }));
    hid_lighting.set_lightbar_caps(Some(LightbarCapabilities {
        zones: 4,
        max_brightness: 255,
    }));
    let (_tmp_ok, backend_ok) = build_with_lighting(hid_lighting);
    let health_ok: Value =
        serde_json::from_str(&backend_ok.get_driver_health_json()).expect("valid driver health");
    assert_eq!(health_ok["healthy"], true, "unexpected issues: {health_ok}");
    assert_eq!(health_ok["issues"], serde_json::json!([]));

    let (_tmp_missing, backend_missing) =
        build_with_lighting(Arc::new(MockLightingTransport::new()));
    let health_missing: Value = serde_json::from_str(&backend_missing.get_driver_health_json())
        .expect("valid driver health");
    assert_eq!(health_missing["healthy"], false);
    let issues = health_missing["issues"]
        .as_array()
        .expect("issues must be an array");
    assert!(
        issues
            .iter()
            .any(|v| v.as_str() == Some("Не обнаружен драйвер RGB-клавиатуры ITE 8291.")),
        "expected missing keyboard diagnostic, got: {health_missing}"
    );
    assert!(
        issues
            .iter()
            .any(|v| v.as_str() == Some("Не обнаружен аппаратный интерфейс Lightbar.")),
        "expected missing lightbar diagnostic, got: {health_missing}"
    );
}

#[test]
fn activate_hardware_executes_ec_activation_handshake() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let platform: Arc<dyn PlatformBackend> = Arc::new(UwccBackend::new(
        Arc::clone(&transport) as Arc<dyn ucc_hardware::UwccTransport>,
        None,
        Some(Arc::clone(&sysfs) as Arc<dyn Sysfs>),
    ));
    let backend = build_backend_with_platform(tmp.path(), platform, sysfs);
    backend.activate_hardware();

    let writes = transport.journal();
    assert!(
        writes.iter().any(|w| matches!(
            w,
            UwccTransportWrite::EcWrite {
                addr: 0x0709,
                val: 0x05
            }
        )),
        "activate_hardware must perform EC handshake write 0x0709=0x05, got: {writes:?}"
    );
    assert!(
        writes.iter().any(|w| matches!(
            w,
            UwccTransportWrite::EcWrite {
                addr: 0x0708,
                val: 0x01
            }
        )),
        "activate_hardware must perform EC handshake write 0x0708=0x01, got: {writes:?}"
    );
}
