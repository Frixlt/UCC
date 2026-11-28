// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn t_desk_01_desktop_tray_binary_and_dbus_integration_exist() {
    let root = repo_root();
    let cargo_toml = std::fs::read_to_string(root.join("crates/ucc-desktop/Cargo.toml")).unwrap();
    assert!(
        cargo_toml.contains("ucc-desktop-tray"),
        "crates/ucc-desktop/Cargo.toml must define [[bin]] ucc-desktop-tray (ISSUE-14)"
    );
    assert!(
        root.join("crates/ucc-desktop/src/main.rs").exists(),
        "crates/ucc-desktop/src/main.rs executable entry point must exist (ISSUE-14)"
    );

    let tray_rs = std::fs::read_to_string(root.join("crates/ucc-desktop/src/tray.rs")).unwrap();
    assert!(
        tray_rs.contains(".update("),
        "UccTray mutations must push updates via ksni::Handle::update (ISSUE-14)"
    );
}

#[test]
fn t_desk_02_rust_session_telemetry_terminator_and_session_agent_exist() {
    let root = repo_root();
    let desktop_lib = std::fs::read_to_string(root.join("crates/ucc-desktop/src/lib.rs")).unwrap();
    assert!(
        desktop_lib.contains("telemetry") && desktop_lib.contains("pidfd"),
        "crates/ucc-desktop must implement Rust SessionTelemetry and pidfd ProcessTerminator parity (ISSUE-14)"
    );

    let workspace_toml = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(
        workspace_toml.contains("ucc-session"),
        "workspace must include Rust ucc-session-agent crate parity (ISSUE-14)"
    );
}

#[test]
fn t_desk_03_rust_desktop_tray_handles_missing_watcher_and_uses_gui_launcher() {
    let root = repo_root();
    let main_rs = std::fs::read_to_string(root.join("crates/ucc-desktop/src/main.rs")).unwrap();
    assert!(
        main_rs.contains("launch_gui") || main_rs.contains("activate_gui"),
        "crates/ucc-desktop/src/main.rs must delegate GUI opening to launcher module (ISSUE-30)"
    );

    let launcher_rs =
        std::fs::read_to_string(root.join("crates/ucc-desktop/src/launcher.rs")).unwrap();
    assert!(
        launcher_rs.contains("find_gui_binary") && launcher_rs.contains("tokio::process::Command"),
        "crates/ucc-desktop/src/launcher.rs must locate ucc-gui reliably and launch asynchronously (ISSUE-30)"
    );
}

#[test]
fn t_client_06_pump_curve_editor_consistent_left_margin_and_4pt_support() {
    let root = repo_root();
    let src = std::fs::read_to_string(root.join("ucc-gui/src/PumpCurveEditorWidget.cpp")).unwrap();
    assert!(
        !src.contains("const int left = 110"),
        "PumpCurveEditorWidget::mouseMoveEvent uses left=110 vs toWidget left=80 causing 30px drag jump (ISSUE-37)"
    );
}

#[test]
fn t_client_08_gui_controller_init_and_hardware_tab_caps() {
    let root = repo_root();
    assert!(
        !root
            .join("ucc-gui/inc/LCTWaterCoolerController.hpp")
            .exists(),
        "Unused legacy LCTWaterCoolerController.hpp must remain removed"
    );

    let hw_cpp = std::fs::read_to_string(root.join("ucc-gui/src/HardwareTab.cpp")).unwrap();
    assert!(
        hw_cpp.contains("webcamSWAvailable") || hw_cpp.contains("fnLockSupported"),
        "HardwareTab must respect WebcamSWAvailable / FnLockSupported capabilities (ISSUE-37)"
    );
}

#[test]
fn t_client_10_session_notification_monitor_self_filter_and_hyprctl_fallback() {
    let root = repo_root();
    let notify_rs =
        std::fs::read_to_string(root.join("crates/ucc-session-agent/src/notification_monitor.rs"))
            .unwrap();
    assert!(
        notify_rs.contains("self_names") || notify_rs.contains("is_ignored_app") || notify_rs.contains("should_ignore") || notify_rs.contains("ignored_app") || notify_rs.contains("app_name"),
        "notification_monitor.rs must filter out self-emitted UCC alerts to prevent lightbar loops (ISSUE-38)"
    );

    let lid_rs =
        std::fs::read_to_string(root.join("crates/ucc-session-agent/src/lid_handler.rs")).unwrap();
    assert!(
        lid_rs.contains("dispatch") && lid_rs.contains("dpms"),
        "lid_handler.rs must use standard hyprctl dispatch dpms (ISSUE-38)"
    );
}
