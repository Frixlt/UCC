// SPDX-License-Identifier: GPL-3.0-or-later

pub mod launcher;
pub mod pidfd;
mod reaper;
pub mod telemetry;
pub mod tray;

#[cfg(all(test, unix))]
pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub use launcher::{
    activate_gui_dbus, activate_gui_dbus_on, activate_or_launch_gui, drain_gui_wait_tasks,
    find_gui_binary, launch_gui, GUI_DBUS_ACTIVATION_TIMEOUT, GUI_DBUS_INTERFACE, GUI_DBUS_PATH,
    GUI_DBUS_PREVIEW_PATH, GUI_DBUS_PREVIEW_SERVICE, GUI_DBUS_SERVICE,
};
pub use pidfd::{ProcessTerminator, TerminationReport, TerminationTarget};
pub use reaper::drain_finished_children;
pub use telemetry::{
    battery_summary, BatterySample, GpuCardSample, ProcessIdentity, SessionPaths, SessionReader,
    TelemetrySnapshot,
};
pub use tray::{
    spawn_tray_bounded, spawn_tray_bounded_with_quit, update_active_profile,
    update_daemon_connected, update_fan_auto, update_water_cooler_state, TrayAction, UccTray,
};

/// Opens an existing regular preferences or import file without following a
/// substituted symlink or blocking the UI on a FIFO.
#[cfg(target_os = "linux")]
pub fn open_user_file(path: &std::path::Path) -> Option<std::fs::File> {
    use nix::libc;
    use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};

    let excluded = |path: &std::path::Path| {
        ["/sys", "/proc", "/dev"]
            .iter()
            .any(|d| path.starts_with(d))
    };
    if excluded(&path.canonicalize().ok()?) || !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC path canonicalizer
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let actual = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
    (file.metadata().ok()?.is_file() && !excluded(&actual)).then_some(file)
}
