// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::Ordering;
use uccd::windows_service::{
    MockServiceStatusReporter, PowerEventKind, ServiceControl, ServiceError, ServiceLifecycle,
    ServiceState, WindowsServiceConfig, DEFAULT_SHUTDOWN_HINT_MS, DEFAULT_STARTUP_HINT_MS,
    SERVICE_ACCEPT_POWEREVENT, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    WINDOWS_SERVICE_DISPLAY_NAME, WINDOWS_SERVICE_NAME,
};

#[test]
fn windows_service_default_config_matches_uccd_service_identity() {
    let cfg = WindowsServiceConfig::default();
    assert_eq!(cfg.service_name, WINDOWS_SERVICE_NAME);
    assert_eq!(cfg.service_name, "uccd");
    assert_eq!(cfg.display_name, WINDOWS_SERVICE_DISPLAY_NAME);
    assert_eq!(cfg.display_name, "UCC Daemon (ucc-rusted)");
    assert_eq!(cfg.startup_wait_hint_ms, DEFAULT_STARTUP_HINT_MS);
    assert_eq!(cfg.shutdown_wait_hint_ms, DEFAULT_SHUTDOWN_HINT_MS);
    assert!(cfg.accepts_power_events);
}

#[test]
fn windows_service_lifecycle_completes_valid_scm_transitions_with_checkpoints() {
    let reporter = MockServiceStatusReporter::new();
    let mut lifecycle = ServiceLifecycle::new(WindowsServiceConfig::default(), reporter);

    assert_eq!(lifecycle.state(), ServiceState::Stopped);
    assert!(!lifecycle.is_stop_requested());

    lifecycle.begin_start().unwrap();
    assert_eq!(lifecycle.state(), ServiceState::StartPending);

    let cp2 = lifecycle.advance_start_checkpoint().unwrap();
    assert_eq!(cp2, 2);

    lifecycle.mark_running().unwrap();
    assert_eq!(lifecycle.state(), ServiceState::Running);

    let state_after_stop = lifecycle.handle_control(ServiceControl::Stop).unwrap();
    assert_eq!(state_after_stop, ServiceState::StopPending);
    assert!(lifecycle.is_stop_requested());
    assert!(lifecycle.stop_flag().load(Ordering::SeqCst));

    lifecycle.mark_stopped(0).unwrap();
    assert_eq!(lifecycle.state(), ServiceState::Stopped);

    let history = lifecycle.reporter().history();
    assert_eq!(history.len(), 5);
    assert_eq!(history[0].state, ServiceState::StartPending);
    assert_eq!(history[0].checkpoint, 1);
    assert_eq!(history[0].accepted_controls, 0);

    assert_eq!(history[1].state, ServiceState::StartPending);
    assert_eq!(history[1].checkpoint, 2);

    assert_eq!(history[2].state, ServiceState::Running);
    assert_eq!(history[2].checkpoint, 0);
    assert_eq!(
        history[2].accepted_controls,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_POWEREVENT
    );

    assert_eq!(history[3].state, ServiceState::StopPending);
    assert_eq!(history[3].checkpoint, 1);
    assert_eq!(history[3].accepted_controls, 0);

    assert_eq!(history[4].state, ServiceState::Stopped);
    assert_eq!(history[4].win32_exit_code, 0);
}

#[test]
fn windows_service_handles_interrogate_power_events_and_shutdown_controls() {
    let mut lifecycle = ServiceLifecycle::new(
        WindowsServiceConfig::default(),
        MockServiceStatusReporter::new(),
    );
    lifecycle.begin_start().unwrap();
    lifecycle.mark_running().unwrap();

    // Interrogate re-reports Running without mutating state.
    let interrogated = lifecycle
        .handle_control(ServiceControl::Interrogate)
        .unwrap();
    assert_eq!(interrogated, ServiceState::Running);
    assert_eq!(
        lifecycle.reporter().last_state(),
        Some(ServiceState::Running)
    );
    assert_eq!(lifecycle.reporter().history().len(), 3);

    // Power events are recorded while remaining Running.
    assert_eq!(
        lifecycle
            .handle_control(ServiceControl::PowerEvent(PowerEventKind::Suspend))
            .unwrap(),
        ServiceState::Running
    );
    assert_eq!(
        lifecycle
            .handle_control(ServiceControl::PowerEvent(PowerEventKind::ResumeAutomatic))
            .unwrap(),
        ServiceState::Running
    );
    assert_eq!(
        lifecycle.power_events(),
        &[PowerEventKind::Suspend, PowerEventKind::ResumeAutomatic]
    );

    // System Shutdown transitions Running -> StopPending and is idempotent if repeated.
    assert_eq!(
        lifecycle.handle_control(ServiceControl::Shutdown).unwrap(),
        ServiceState::StopPending
    );
    assert!(lifecycle.is_stop_requested());
    assert_eq!(
        lifecycle.handle_control(ServiceControl::Stop).unwrap(),
        ServiceState::StopPending
    );
}

#[test]
fn windows_service_rejects_invalid_transitions_and_unknown_controls() {
    let mut lifecycle = ServiceLifecycle::new(
        WindowsServiceConfig::default(),
        MockServiceStatusReporter::new(),
    );

    // Cannot jump directly from Stopped to Running or Stopped.
    assert_eq!(
        lifecycle.mark_running(),
        Err(ServiceError::InvalidTransition {
            from: ServiceState::Stopped,
            to: ServiceState::Running,
        })
    );
    assert_eq!(
        lifecycle.mark_stopped(0),
        Err(ServiceError::InvalidTransition {
            from: ServiceState::Stopped,
            to: ServiceState::Stopped,
        })
    );

    lifecycle.begin_start().unwrap();
    lifecycle.mark_running().unwrap();

    // Cannot skip StopPending when moving Running -> Stopped.
    assert_eq!(
        lifecycle.mark_stopped(0),
        Err(ServiceError::InvalidTransition {
            from: ServiceState::Running,
            to: ServiceState::Stopped,
        })
    );

    // Cannot re-enter StartPending from Running.
    assert_eq!(
        lifecycle.begin_start(),
        Err(ServiceError::InvalidTransition {
            from: ServiceState::Running,
            to: ServiceState::StartPending,
        })
    );

    // Unknown control code is rejected.
    assert_eq!(
        lifecycle.handle_control(ServiceControl::Unknown(99)),
        Err(ServiceError::ControlRejected {
            state: ServiceState::Running,
            control: ServiceControl::Unknown(99),
        })
    );
}

#[test]
fn windows_service_reporter_failure_preserves_previous_state() {
    let reporter = MockServiceStatusReporter::new();
    reporter.set_fail_next(true);
    let mut lifecycle = ServiceLifecycle::new(WindowsServiceConfig::default(), reporter);

    let err = lifecycle.begin_start().unwrap_err();
    assert!(matches!(err, ServiceError::ReporterFailed(_)));
    assert_eq!(lifecycle.state(), ServiceState::Stopped);
    assert!(lifecycle.reporter().history().is_empty());

    // Subsequent call succeeds once reporter recovers.
    lifecycle.begin_start().unwrap();
    assert_eq!(lifecycle.state(), ServiceState::StartPending);
}

#[test]
fn win32_control_and_power_event_decoders_map_standard_codes() {
    assert_eq!(ServiceControl::from_win32(1, 0), ServiceControl::Stop);
    assert_eq!(
        ServiceControl::from_win32(4, 0),
        ServiceControl::Interrogate
    );
    assert_eq!(ServiceControl::from_win32(5, 0), ServiceControl::Shutdown);
    assert_eq!(
        ServiceControl::from_win32(13, 0x0004),
        ServiceControl::PowerEvent(PowerEventKind::Suspend)
    );
    assert_eq!(
        ServiceControl::from_win32(13, 0x0007),
        ServiceControl::PowerEvent(PowerEventKind::ResumeSuspend)
    );
    assert_eq!(
        ServiceControl::from_win32(13, 0x000A),
        ServiceControl::PowerEvent(PowerEventKind::PowerStatusChange)
    );
    assert_eq!(
        ServiceControl::from_win32(13, 0x0012),
        ServiceControl::PowerEvent(PowerEventKind::ResumeAutomatic)
    );
    assert_eq!(
        ServiceControl::from_win32(255, 0),
        ServiceControl::Unknown(255)
    );
}

#[test]
fn windows_service_start_pending_abort_and_nonzero_exit_code() {
    // 1. StartPending -> StopPending -> Stopped(exit_code)
    let mut abort_via_stop = ServiceLifecycle::new(
        WindowsServiceConfig::default(),
        MockServiceStatusReporter::new(),
    );
    abort_via_stop.begin_start().unwrap();
    assert_eq!(abort_via_stop.state(), ServiceState::StartPending);

    let after_stop = abort_via_stop.handle_control(ServiceControl::Stop).unwrap();
    assert_eq!(after_stop, ServiceState::StopPending);
    assert!(abort_via_stop.is_stop_requested());
    assert!(abort_via_stop.stop_flag().load(Ordering::SeqCst));

    abort_via_stop.mark_stopped(1066).unwrap();
    assert_eq!(abort_via_stop.state(), ServiceState::Stopped);

    let history = abort_via_stop.reporter().history();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].state, ServiceState::StartPending);
    assert_eq!(history[0].win32_exit_code, 0);
    assert_eq!(history[1].state, ServiceState::StopPending);
    assert_eq!(history[1].win32_exit_code, 0);
    assert_eq!(history[2].state, ServiceState::Stopped);
    assert_eq!(history[2].checkpoint, 0);
    assert_eq!(history[2].wait_hint_ms, 0);
    assert_eq!(history[2].accepted_controls, 0);
    assert_eq!(history[2].win32_exit_code, 1066);

    // 2. StartPending -> Stopped(exit_code) direct startup failure
    let mut direct_fail = ServiceLifecycle::new(
        WindowsServiceConfig::default(),
        MockServiceStatusReporter::new(),
    );
    direct_fail.begin_start().unwrap();
    assert_eq!(direct_fail.state(), ServiceState::StartPending);

    direct_fail.mark_stopped(5).unwrap();
    assert_eq!(direct_fail.state(), ServiceState::Stopped);

    let fail_history = direct_fail.reporter().history();
    assert_eq!(fail_history.len(), 2);
    assert_eq!(fail_history[0].state, ServiceState::StartPending);
    assert_eq!(fail_history[1].state, ServiceState::Stopped);
    assert_eq!(fail_history[1].checkpoint, 0);
    assert_eq!(fail_history[1].wait_hint_ms, 0);
    assert_eq!(fail_history[1].accepted_controls, 0);
    assert_eq!(fail_history[1].win32_exit_code, 5);
}

#[test]
fn windows_service_interrogate_preserves_pending_hints() {
    let cfg = WindowsServiceConfig {
        startup_wait_hint_ms: 7_500,
        shutdown_wait_hint_ms: 9_250,
        ..WindowsServiceConfig::default()
    };
    let mut lifecycle = ServiceLifecycle::new(cfg, MockServiceStatusReporter::new());

    lifecycle.begin_start().unwrap();
    let cp = lifecycle.advance_start_checkpoint().unwrap();
    assert_eq!(cp, 2);

    // Interrogate during StartPending preserves checkpoint and startup_wait_hint_ms.
    assert_eq!(
        lifecycle
            .handle_control(ServiceControl::Interrogate)
            .unwrap(),
        ServiceState::StartPending
    );
    let hist_start = lifecycle.reporter().history();
    let last_start = hist_start.last().unwrap();
    assert_eq!(last_start.state, ServiceState::StartPending);
    assert_eq!(last_start.checkpoint, 2);
    assert_eq!(last_start.wait_hint_ms, 7_500);
    assert_eq!(last_start.accepted_controls, 0);

    lifecycle.mark_running().unwrap();
    assert_eq!(
        lifecycle.handle_control(ServiceControl::Stop).unwrap(),
        ServiceState::StopPending
    );

    // Interrogate during StopPending preserves checkpoint and shutdown_wait_hint_ms.
    assert_eq!(
        lifecycle
            .handle_control(ServiceControl::Interrogate)
            .unwrap(),
        ServiceState::StopPending
    );
    let hist_stop = lifecycle.reporter().history();
    let last_stop = hist_stop.last().unwrap();
    assert_eq!(last_stop.state, ServiceState::StopPending);
    assert_eq!(last_stop.checkpoint, 1);
    assert_eq!(last_stop.wait_hint_ms, 9_250);
    assert_eq!(last_stop.accepted_controls, 0);
}

#[cfg(windows)]
#[test]
fn win32_run_windows_service_returns_scm_error_outside_scm() {
    let err =
        uccd::windows_service::run_windows_service(WindowsServiceConfig::default(), |_stop_flag| 0)
            .expect_err("running outside Windows SCM must return ServiceError::ScmError");
    assert!(
        matches!(err, ServiceError::ScmError { code, .. } if code != 0),
        "expected ServiceError::ScmError with non-zero Win32 error code, got: {err:?}"
    );
}
#[test]
fn r3_1_windows_service_teardown_with_panicking_pwup_does_not_abort() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;
    use ucc_config::ConfigManager;
    use ucc_dbus::{
        MockNamedPipeTransport, NamedPipeServer, UccdBackend, WINDOWS_NAMED_PIPE_PATH,
        WINDOWS_PIPE_SDDL,
    };
    use ucc_hardware::{
        default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
        PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError,
        PowerDeviceController, TelemetryConfig,
    };
    use ucc_lighting::MockLightingTransport;
    use uccd::windows_service::run_named_pipe_server_lifecycle_with_readiness;
    use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

    struct PanickingPwupPlatform {
        inner: MockPlatformBackend,
        panic_on_pwup: AtomicBool,
        reset_deadman_calls: AtomicUsize,
    }

    impl PlatformBackend for PanickingPwupPlatform {
        fn kind(&self) -> PlatformBackendKind {
            self.inner.kind()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
            self.inner.read_fan_speed_percent(fan_idx)
        }
        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            self.inner.set_fan_speed_percent(fan_idx, percent)
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.inner.set_fans_auto()
        }
        fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(index)
        }
        fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(index)
        }
        fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
            self.inner.set_tdp(index, watts)
        }
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.inner.set_perf_profile(profile_code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
        fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            if self.panic_on_pwup.load(Ordering::SeqCst) {
                panic!("injected P0 set_pwup panic during Drop");
            }
            self.inner.set_pwup(enable, level)
        }
        fn reset_deadman_lease(&self) {
            self.reset_deadman_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.reset_deadman_lease();
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        tmp.path()
            .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(tmp.path().join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");

    let caps = PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    };
    let platform = Arc::new(PanickingPwupPlatform {
        inner: MockPlatformBackend::new(caps),
        panic_on_pwup: AtomicBool::new(false),
        reset_deadman_calls: AtomicUsize::new(0),
    });
    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Test WinSvc R3-1".into(),
        platform: platform.clone(),
        sysfs,
        lighting_transport: Arc::new(MockLightingTransport::new()),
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
        lid_policy: LidPolicyConfig::default(),
    }));

    let transport = MockNamedPipeTransport::new(WINDOWS_NAMED_PIPE_PATH, WINDOWS_PIPE_SDDL)
        .expect("hardened SDDL transport must validate");
    let stop_flag = Arc::new(AtomicBool::new(false));
    let server = NamedPipeServer::with_shutdown_flag(
        transport,
        Arc::clone(&backend) as Arc<dyn UccdBackend>,
        stop_flag,
    );

    // Unwinding through `BackendShutdownGuard::drop` while `set_pwup` panics MUST NOT
    // trigger a double-panic abort.
    let platform_for_ready = Arc::clone(&platform);
    let unwind_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = run_named_pipe_server_lifecycle_with_readiness(&server, backend.as_ref(), || {
            platform_for_ready
                .reset_deadman_calls
                .store(0, Ordering::SeqCst);
            platform_for_ready
                .panic_on_pwup
                .store(true, Ordering::SeqCst);
            panic!("simulated on_ready panic to exercise Drop during unwind");
        });
    }));
    assert!(
        unwind_res.is_err(),
        "outer on_ready panic must unwind cleanly without double-panic abort"
    );
    assert!(
        platform.reset_deadman_calls.load(Ordering::SeqCst) >= 2,
        "BackendShutdownGuard::drop must still complete reset_deadman_lease cleanup"
    );
}

#[test]
fn r3_2_windows_service_power_events_dispatch_to_live_backend() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use ucc_config::ConfigManager;
    use ucc_contracts::LifecycleState;
    use ucc_hardware::{
        default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
        PlatformBackendKind, PlatformCapabilities, PowerDeviceController, TelemetryConfig,
    };
    use ucc_lighting::MockLightingTransport;
    use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        tmp.path()
            .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(tmp.path().join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");

    let caps = PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    };
    let platform = Arc::new(MockPlatformBackend::new(caps));
    platform.set_fan_temp(0, 55);
    platform.set_fan_temp(1, 50);
    platform.set_fan_speed(0, 40);
    platform.set_fan_speed(1, 35);

    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Test WinSvc R3-2".into(),
        platform,
        sysfs,
        lighting_transport: Arc::new(MockLightingTransport::new()),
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
        lid_policy: LidPolicyConfig::default(),
    }));
    backend.activate_hardware();
    assert_eq!(
        backend.facade().state_store().snapshot().observed.lifecycle,
        LifecycleState::Running
    );

    let mut lifecycle = ServiceLifecycle::new(
        WindowsServiceConfig::default(),
        MockServiceStatusReporter::new(),
    );
    lifecycle.begin_start().unwrap();
    lifecycle.mark_running().unwrap();
    lifecycle.attach_backend(Arc::clone(&backend));

    // Suspend must immediately fence and asynchronously transition LiveUccdBackend to Suspended.
    assert_eq!(
        lifecycle
            .handle_control(ServiceControl::PowerEvent(PowerEventKind::Suspend))
            .unwrap(),
        ServiceState::Running
    );
    let wait_until = |expected: LifecycleState| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if backend.facade().state_store().snapshot().observed.lifecycle == expected {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };
    assert!(
        wait_until(LifecycleState::Suspended),
        "PowerEventKind::Suspend must transition bound LiveUccdBackend to Suspended"
    );

    // ResumeAutomatic must transition LiveUccdBackend back to Running.
    assert_eq!(
        lifecycle
            .handle_control(ServiceControl::PowerEvent(PowerEventKind::ResumeAutomatic))
            .unwrap(),
        ServiceState::Running
    );
    assert!(
        wait_until(LifecycleState::Running),
        "PowerEventKind::ResumeAutomatic must transition bound LiveUccdBackend back to Running"
    );

    // PowerStatusChange is recorded and dispatched cleanly without mutating SCM state.
    assert_eq!(
        lifecycle
            .handle_control(ServiceControl::PowerEvent(
                PowerEventKind::PowerStatusChange
            ))
            .unwrap(),
        ServiceState::Running
    );
    assert_eq!(
        lifecycle.power_events(),
        &[
            PowerEventKind::Suspend,
            PowerEventKind::ResumeAutomatic,
            PowerEventKind::PowerStatusChange,
        ]
    );

    lifecycle.detach_backend();
    backend.shutdown();
}

#[test]
fn r3_3_power_status_burst_cannot_evict_resume_from_p0_fence() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use ucc_config::ConfigManager;
    use ucc_contracts::LifecycleState;
    use ucc_hardware::{
        default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
        PlatformBackendKind, PlatformCapabilities, PowerDeviceController, TelemetryConfig,
    };
    use ucc_lighting::MockLightingTransport;
    use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
    let caps = PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    };
    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Test WinSvc R3-3".into(),
        platform: Arc::new(MockPlatformBackend::new(caps)),
        sysfs,
        lighting_transport: Arc::new(MockLightingTransport::new()),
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
        lid_policy: LidPolicyConfig::default(),
    }));
    backend.activate_hardware();

    let mut lifecycle = ServiceLifecycle::new(
        WindowsServiceConfig::default(),
        MockServiceStatusReporter::new(),
    );
    lifecycle.begin_start().unwrap();
    lifecycle.mark_running().unwrap();
    lifecycle.attach_backend(Arc::clone(&backend));

    let wait_until = |expected: LifecycleState| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if backend.facade().state_store().snapshot().observed.lifecycle == expected {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };

    lifecycle
        .handle_control(ServiceControl::PowerEvent(PowerEventKind::Suspend))
        .unwrap();
    assert!(
        wait_until(LifecycleState::Suspended),
        "Suspend must transition backend to Suspended"
    );

    // Flood with PowerStatusChange events far exceeding the old 32-slot channel,
    // then deliver ResumeAutomatic. Coalescing must never drop the Resume transition.
    for _ in 0..128 {
        lifecycle
            .handle_control(ServiceControl::PowerEvent(
                PowerEventKind::PowerStatusChange,
            ))
            .unwrap();
    }
    lifecycle
        .handle_control(ServiceControl::PowerEvent(PowerEventKind::ResumeAutomatic))
        .unwrap();

    assert!(
        wait_until(LifecycleState::Running),
        "ResumeAutomatic must not be evicted by PowerStatusChange burst"
    );

    lifecycle.detach_backend();
    backend.shutdown();
}

#[test]
fn r9_01_windows_service_power_status_change_reconciles_ac_and_battery_profiles() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use ucc_config::{
        create_default_settings, default_high_performance_profile, default_office_profile,
        ConfigManager,
    };
    use ucc_dbus::UccdBackend;
    use ucc_hardware::{
        default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
        PlatformBackendKind, PlatformCapabilities, PowerDeviceController, TelemetryConfig,
    };
    use ucc_lighting::MockLightingTransport;
    use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        tmp.path()
            .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(tmp.path().join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
    sysfs.set_file(
        tmp.path().join("sys/class/power_supply/BAT0/type"),
        "Battery",
    );
    sysfs.set_file(
        tmp.path().join("sys/class/power_supply/BAT0/status"),
        "Full",
    );

    let mut ac_profile = default_high_performance_profile();
    ac_profile.id = "win-ac-profile".into();
    ac_profile.odm_profile_name = None;
    ac_profile.odm_power_limits.clear();

    let mut bat_profile = default_office_profile();
    bat_profile.id = "win-bat-profile".into();
    bat_profile.odm_profile_name = None;
    bat_profile.odm_power_limits.clear();

    let mut settings = create_default_settings();
    settings.profiles.insert(ac_profile.id.clone(), ac_profile);
    settings
        .profiles
        .insert(bat_profile.id.clone(), bat_profile);
    settings.set_active_profile_for_mode("power_ac", "win-ac-profile");
    settings.set_active_profile_for_mode("power_bat", "win-bat-profile");
    ConfigManager::with_custom_path(tmp.path().join("settings.json"))
        .save(&settings)
        .unwrap();

    let caps = PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            ..Default::default()
        },
        tdp_channels: 0,
        perf_profiles_available: 0,
    };
    let platform = Arc::new(MockPlatformBackend::new(caps));
    platform.set_fan_temp(0, 55);
    platform.set_fan_temp(1, 50);

    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Test WinSvc R9-01".into(),
        platform,
        sysfs: sysfs.clone(),
        lighting_transport: Arc::new(MockLightingTransport::new()),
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
        lid_policy: LidPolicyConfig::default(),
    }));
    backend.activate_hardware();

    let active_profile_id = || -> Option<String> {
        let parsed: serde_json::Value =
            serde_json::from_str(&backend.get_active_profile_json()).ok()?;
        parsed.get("id")?.as_str().map(ToString::to_string)
    };
    assert_eq!(
        active_profile_id().as_deref(),
        Some("win-ac-profile"),
        "initial AC activation must select win-ac-profile"
    );

    let mut lifecycle = ServiceLifecycle::new(
        WindowsServiceConfig::default(),
        MockServiceStatusReporter::new(),
    );
    lifecycle.begin_start().unwrap();
    lifecycle.mark_running().unwrap();
    lifecycle.attach_backend(Arc::clone(&backend));

    let wait_for_profile = |expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if active_profile_id().as_deref() == Some(expected) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };

    // Switch to battery and dispatch Windows SCM PowerStatusChange without any Unix power worker.
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "0");
    sysfs.set_file(
        tmp.path().join("sys/class/power_supply/BAT0/status"),
        "Discharging",
    );
    assert_eq!(
        lifecycle
            .handle_control(ServiceControl::PowerEvent(
                PowerEventKind::PowerStatusChange
            ))
            .unwrap(),
        ServiceState::Running
    );
    assert!(
        wait_for_profile("win-bat-profile"),
        "PowerStatusChange must reconcile battery state and switch to win-bat-profile (got {:?})",
        active_profile_id()
    );

    // Switch back to AC and verify PowerStatusChange reconciles back to win-ac-profile.
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
    sysfs.set_file(
        tmp.path().join("sys/class/power_supply/BAT0/status"),
        "Charging",
    );
    assert_eq!(
        lifecycle
            .handle_control(ServiceControl::PowerEvent(
                PowerEventKind::PowerStatusChange
            ))
            .unwrap(),
        ServiceState::Running
    );
    assert!(
        wait_for_profile("win-ac-profile"),
        "PowerStatusChange must reconcile AC state and switch back to win-ac-profile (got {:?})",
        active_profile_id()
    );

    lifecycle.detach_backend();
    backend.shutdown();
}

#[test]
fn ucc_18_windows_stop_triggers_begin_shutdown_and_p0_before_hung_ipc_worker_exits(
) -> Result<(), String> {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};
    use ucc_config::ConfigManager;
    use ucc_dbus::{
        encode_frame, CallerIdentity, IpcRequest, MockNamedPipeConnection, NamedPipeError,
        NamedPipeServer, NamedPipeTransport, PipeAclPolicy, UccdBackend, WINDOWS_NAMED_PIPE_PATH,
    };
    use ucc_hardware::{
        default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
        PlatformBackendKind, PlatformCapabilities, PlatformWrite, PowerDeviceController,
        TelemetryConfig,
    };
    use ucc_lighting::MockLightingTransport;
    use uccd::windows_service::run_named_pipe_server_lifecycle_with_readiness;
    use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

    struct BlockingIpcBackend {
        inner: Arc<LiveUccdBackend>,
        entered: Arc<(Mutex<bool>, Condvar)>,
        release: Arc<(Mutex<bool>, Condvar)>,
        exited: Arc<(Mutex<bool>, Condvar)>,
    }

    impl UccdBackend for BlockingIpcBackend {
        fn get_device_name(&self) -> String {
            {
                let (lock, cvar) = &*self.entered;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                *guard = true;
                cvar.notify_all();
            }
            {
                let (lock, cvar) = &*self.release;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*guard {
                    let (next_guard, wait_res) = cvar
                        .wait_timeout(guard, std::time::Duration::from_secs(10))
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                    if wait_res.timed_out() && !*guard {
                        panic!("BlockingIpcBackend::get_device_name timed out waiting for release");
                    }
                }
            }
            let name = self.inner.get_device_name();
            {
                let (lock, cvar) = &*self.exited;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                *guard = true;
                cvar.notify_all();
            }
            name
        }
    }

    struct WaitUntilShutdownTransport {
        acl: PipeAclPolicy,
        pending: Mutex<VecDeque<MockNamedPipeConnection>>,
        wakeup: (Mutex<bool>, Condvar),
    }

    impl NamedPipeTransport for WaitUntilShutdownTransport {
        type Connection = MockNamedPipeConnection;

        fn pipe_path(&self) -> &str {
            WINDOWS_NAMED_PIPE_PATH
        }

        fn acl_policy(&self) -> &PipeAclPolicy {
            &self.acl
        }

        fn accept(&self) -> Result<Option<Self::Connection>, NamedPipeError> {
            let mut queue = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            Ok(queue.pop_front())
        }

        fn accept_with_shutdown(
            &self,
            shutdown: &AtomicBool,
        ) -> Result<Option<Self::Connection>, NamedPipeError> {
            if shutdown.load(Ordering::SeqCst) {
                return Ok(None);
            }
            if let Some(conn) = self.accept()? {
                return Ok(Some(conn));
            }
            let (lock, cvar) = &self.wakeup;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*guard && !shutdown.load(Ordering::SeqCst) {
                let (next_guard, _) = cvar
                    .wait_timeout(guard, Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
            }
            Ok(None)
        }

        fn signal_shutdown(&self) {
            let (lock, cvar) = &self.wakeup;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cvar.notify_all();
        }
    }

    let tmp = tempfile::tempdir().map_err(|e| format!("tempdir failed: {e}"))?;
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        tmp.path()
            .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(tmp.path().join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");

    let caps = PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    };
    let platform = Arc::new(MockPlatformBackend::new(caps));
    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Test WinSvc UCC-18".into(),
        platform: Arc::clone(&platform) as Arc<dyn ucc_hardware::PlatformBackend>,
        sysfs,
        lighting_transport: Arc::new(MockLightingTransport::new()),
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
        lid_policy: LidPolicyConfig::default(),
    }));

    let mut lifecycle = ServiceLifecycle::new(
        WindowsServiceConfig::default(),
        MockServiceStatusReporter::new(),
    );
    lifecycle
        .begin_start()
        .map_err(|e| format!("begin_start failed: {e}"))?;
    lifecycle
        .mark_running()
        .map_err(|e| format!("mark_running failed: {e}"))?;
    lifecycle.attach_backend(Arc::clone(&backend));

    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let exited = Arc::new((Mutex::new(false), Condvar::new()));

    let blocking_backend: Arc<dyn UccdBackend> = Arc::new(BlockingIpcBackend {
        inner: Arc::clone(&backend),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        exited: Arc::clone(&exited),
    });

    let req_wire = encode_frame(&IpcRequest {
        id: 1,
        method: "GetDeviceName".to_string(),
        params: serde_json::json!({}),
    })
    .map_err(|e| format!("encode_frame failed: {e}"))?;
    let (conn, _out) = MockNamedPipeConnection::new(
        CallerIdentity::interactive("IU:sid:S-1-5-21-ucc18:pid:4242:conn:1"),
        vec![req_wire],
    );
    let transport = WaitUntilShutdownTransport {
        acl: PipeAclPolicy::default_policy(),
        pending: Mutex::new(VecDeque::from([conn])),
        wakeup: (Mutex::new(false), Condvar::new()),
    };

    let stop_flag = lifecycle.stop_flag();
    let server = NamedPipeServer::with_shutdown_flag(transport, blocking_backend, stop_flag)
        .with_worker_shutdown_timeout(Duration::from_millis(150));

    let backend_for_server = Arc::clone(&backend);
    let server_thread = std::thread::spawn(move || {
        run_named_pipe_server_lifecycle_with_readiness(&server, backend_for_server.as_ref(), || {})
    });

    // Wait until the IPC worker is deterministically blocked inside the backend call.
    {
        let (lock, cvar) = &*entered;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*guard {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("timed out waiting for IPC worker to enter backend call".to_string());
            }
            let (next_guard, _) = cvar
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }

    // Clear initial activation journal entries so we verify SetFansAuto is issued on Stop.
    platform.clear_journal();
    let stop_started = Instant::now();

    let state_after_stop = lifecycle
        .handle_control(ServiceControl::Stop)
        .map_err(|e| format!("handle_control(Stop) failed: {e}"))?;
    assert_eq!(state_after_stop, ServiceState::StopPending);
    assert!(
        backend.is_shutting_down(),
        "ServiceLifecycle::begin_stop() must immediately invoke backend.begin_shutdown()"
    );

    let serve_stats = server_thread
        .join()
        .map_err(|_| "server thread panicked".to_string())?
        .map_err(|e| format!("server lifecycle returned error: {e}"))?;
    let stop_elapsed = stop_started.elapsed();

    assert!(
        stop_elapsed < Duration::from_secs(2),
        "Stop + P0 handoff must complete within bounded time even with a hung IPC worker (took {stop_elapsed:?})"
    );
    assert_eq!(serve_stats.connections_served, 1);
    assert_eq!(
        serve_stats.unjoined_workers, 1,
        "hung IPC worker must be reported in ServerStats::unjoined_workers"
    );
    let journal = platform.journal();
    assert!(
        journal.contains(&PlatformWrite::SetFansAuto),
        "P0 SetFansAuto must execute before the hung IPC worker unblocks: {journal:?}"
    );
    assert!(
        !*exited.0.lock().unwrap_or_else(|e| e.into_inner()),
        "IPC worker must still be blocked on its barrier when P0 SetFansAuto completes"
    );

    // Release the barrier so the hung IPC worker exits cleanly before the test finishes.
    {
        let (lock, cvar) = &*release;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        cvar.notify_all();
    }
    {
        let (lock, cvar) = &*exited;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*guard {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("timed out waiting for released IPC worker to exit".to_string());
            }
            let (next_guard, _) = cvar
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }

    lifecycle.detach_backend();
    lifecycle
        .mark_stopped(0)
        .map_err(|e| format!("mark_stopped failed: {e}"))?;
    Ok(())
}

#[test]
fn r1_p3_begin_bound_backend_shutdown_covers_reporter_failure_shutdown_and_all_states(
) -> Result<(), String> {
    use std::path::Path;
    use std::sync::Arc;
    use ucc_config::ConfigManager;
    use ucc_hardware::{
        default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
        PlatformBackendKind, PlatformCapabilities, PowerDeviceController, TelemetryConfig,
    };
    use ucc_lighting::MockLightingTransport;
    use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

    let make_backend = |root: &Path| -> Arc<LiveUccdBackend> {
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(
            root.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
            "3200000",
        );
        sysfs.set_file(root.join("sys/devices/system/cpu/present"), "0-1");
        sysfs.set_file(root.join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(root.join("sys/class/power_supply/AC/online"), "1");
        let caps = PlatformCapabilities {
            backend: PlatformBackendKind::Mock,
            device: DeviceCapabilities {
                vendor: DeviceVendor::Uniwill,
                number_of_fans: 2,
                ..Default::default()
            },
            tdp_channels: 3,
            perf_profiles_available: 3,
        };
        Arc::new(LiveUccdBackend::new(UccdDependencies {
            device_name: "Test WinSvc R1-P3".into(),
            platform: Arc::new(MockPlatformBackend::new(caps)),
            sysfs,
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: ConfigManager::with_custom_path(root.join("settings.json")),
            sys_root: root.to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: root.to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                root.join("sys"),
                root.join("proc"),
                default_process_runner(),
                root.join("bin"),
            ),
            lid_policy: LidPolicyConfig::default(),
        }))
    };

    let tmp = tempfile::tempdir().map_err(|e| format!("tempdir failed: {e}"))?;

    // 1. Reporter failure in begin_stop() (via Stop and Shutdown from Running & StartPending)
    // must still set stop_requested and invoke backend.begin_shutdown().
    for (start_running, control) in [
        (true, ServiceControl::Stop),
        (true, ServiceControl::Shutdown),
        (false, ServiceControl::Stop),
        (false, ServiceControl::Shutdown),
    ] {
        let backend = make_backend(tmp.path());
        let mut lifecycle = ServiceLifecycle::new(
            WindowsServiceConfig::default(),
            MockServiceStatusReporter::new(),
        );
        lifecycle
            .begin_start()
            .map_err(|e| format!("begin_start failed: {e}"))?;
        if start_running {
            lifecycle
                .mark_running()
                .map_err(|e| format!("mark_running failed: {e}"))?;
        }
        lifecycle.attach_backend(Arc::clone(&backend));
        assert!(!backend.is_shutting_down());

        lifecycle.reporter().set_fail_next(true);
        let res = lifecycle.handle_control(control);
        assert!(
            matches!(res, Err(ServiceError::ReporterFailed(_))),
            "expected ReporterFailed for {control:?} (running={start_running}), got {res:?}"
        );
        assert!(
            lifecycle.is_stop_requested(),
            "stop_requested must be set despite reporter failure for {control:?}"
        );
        assert!(
            backend.is_shutting_down(),
            "backend.is_shutting_down() must be true despite reporter failure for {control:?}"
        );
        lifecycle.detach_backend();
    }

    // 2. ServiceControl::Shutdown in Running transitions to StopPending and begins backend shutdown.
    {
        let backend = make_backend(tmp.path());
        let mut lifecycle = ServiceLifecycle::new(
            WindowsServiceConfig::default(),
            MockServiceStatusReporter::new(),
        );
        lifecycle
            .begin_start()
            .map_err(|e| format!("begin_start failed: {e}"))?;
        lifecycle
            .mark_running()
            .map_err(|e| format!("mark_running failed: {e}"))?;
        lifecycle.attach_backend(Arc::clone(&backend));
        assert!(!backend.is_shutting_down());

        let state = lifecycle
            .handle_control(ServiceControl::Shutdown)
            .map_err(|e| format!("handle_control(Shutdown) in Running failed: {e}"))?;
        assert_eq!(state, ServiceState::StopPending);
        assert!(lifecycle.is_stop_requested());
        assert!(backend.is_shutting_down());
        lifecycle.detach_backend();
    }

    // 3. Stop and Shutdown in StartPending transition to StopPending and begin backend shutdown.
    for control in [ServiceControl::Stop, ServiceControl::Shutdown] {
        let backend = make_backend(tmp.path());
        let mut lifecycle = ServiceLifecycle::new(
            WindowsServiceConfig::default(),
            MockServiceStatusReporter::new(),
        );
        lifecycle
            .begin_start()
            .map_err(|e| format!("begin_start failed: {e}"))?;
        lifecycle.attach_backend(Arc::clone(&backend));
        assert_eq!(lifecycle.state(), ServiceState::StartPending);
        assert!(!backend.is_shutting_down());

        let state = lifecycle
            .handle_control(control)
            .map_err(|e| format!("handle_control({control:?}) in StartPending failed: {e}"))?;
        assert_eq!(state, ServiceState::StopPending);
        assert!(lifecycle.is_stop_requested());
        assert!(backend.is_shutting_down());
        lifecycle.detach_backend();
    }

    // 4. Stop and Shutdown in StopPending begin shutdown on a bound backend.
    for control in [ServiceControl::Stop, ServiceControl::Shutdown] {
        let backend = make_backend(tmp.path());
        let mut lifecycle = ServiceLifecycle::new(
            WindowsServiceConfig::default(),
            MockServiceStatusReporter::new(),
        );
        lifecycle
            .begin_start()
            .map_err(|e| format!("begin_start failed: {e}"))?;
        lifecycle
            .mark_running()
            .map_err(|e| format!("mark_running failed: {e}"))?;
        lifecycle
            .begin_stop()
            .map_err(|e| format!("begin_stop failed: {e}"))?;
        assert_eq!(lifecycle.state(), ServiceState::StopPending);

        lifecycle.attach_backend(Arc::clone(&backend));
        assert!(!backend.is_shutting_down());

        let state = lifecycle
            .handle_control(control)
            .map_err(|e| format!("handle_control({control:?}) in StopPending failed: {e}"))?;
        assert_eq!(state, ServiceState::StopPending);
        assert!(lifecycle.is_stop_requested());
        assert!(backend.is_shutting_down());
        lifecycle.detach_backend();
    }

    // 5. Stop and Shutdown in Stopped remain Stopped, set stop_requested, and begin backend shutdown.
    for control in [ServiceControl::Stop, ServiceControl::Shutdown] {
        let backend = make_backend(tmp.path());
        let mut lifecycle = ServiceLifecycle::new(
            WindowsServiceConfig::default(),
            MockServiceStatusReporter::new(),
        );
        assert_eq!(lifecycle.state(), ServiceState::Stopped);
        lifecycle.attach_backend(Arc::clone(&backend));
        assert!(!backend.is_shutting_down());

        let state = lifecycle
            .handle_control(control)
            .map_err(|e| format!("handle_control({control:?}) in Stopped failed: {e}"))?;
        assert_eq!(state, ServiceState::Stopped);
        assert!(lifecycle.is_stop_requested());
        assert!(backend.is_shutting_down());
        lifecycle.detach_backend();
    }

    Ok(())
}
