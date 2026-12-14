// SPDX-License-Identifier: GPL-3.0-or-later

pub mod launcher;
pub mod pidfd;
pub mod telemetry;
pub mod tray;

#[cfg(test)]
pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub use launcher::{
    activate_gui_dbus, activate_gui_dbus_on, activate_or_launch_gui, find_gui_binary, launch_gui,
    GUI_DBUS_INTERFACE, GUI_DBUS_PATH, GUI_DBUS_PREVIEW_PATH, GUI_DBUS_PREVIEW_SERVICE,
    GUI_DBUS_SERVICE,
};
pub use pidfd::{ProcessTerminator, TerminationReport, TerminationTarget};
pub use telemetry::{
    battery_summary, BatterySample, GpuCardSample, ProcessIdentity, SessionPaths, SessionReader,
    TelemetrySnapshot,
};
pub use tray::{
    spawn_tray_bounded, spawn_tray_bounded_with_quit, update_active_profile,
    update_daemon_connected, update_fan_auto, update_water_cooler_state, TrayAction, UccTray,
};
