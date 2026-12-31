// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-instance D-Bus activation service (`com.uniwill.UccGui` / `com.uniwill.UccGuiPreview`)
//! and startup `XDG_ACTIVATION_TOKEN` handling.

use std::sync::{Arc, Mutex};

pub(super) const GUI_DBUS_SERVICE: &str = "com.uniwill.UccGui";
pub(super) const GUI_DBUS_PREVIEW_SERVICE: &str = "com.uniwill.UccGuiPreview";
pub(super) const GUI_DBUS_PATH: &str = "/com/uniwill/UccGui";
pub(super) const GUI_DBUS_PREVIEW_PATH: &str = "/com/uniwill/UccGuiPreview";

/// Shared slot holding the most recent activation token delivered via D-Bus.
pub(super) type PendingToken = Arc<Mutex<Option<String>>>;

pub(super) fn service_and_path(preview: bool) -> (&'static str, &'static str) {
    if preview {
        (GUI_DBUS_PREVIEW_SERVICE, GUI_DBUS_PREVIEW_PATH)
    } else {
        (GUI_DBUS_SERVICE, GUI_DBUS_PATH)
    }
}

pub(super) fn normalize_token(token: &str) -> Option<String> {
    let trimmed = token.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Reads any `XDG_ACTIVATION_TOKEN` passed by the launcher (e.g. `ucc-desktop`).
pub(super) fn read_startup_activation_token() -> Option<String> {
    std::env::var("XDG_ACTIVATION_TOKEN")
        .ok()
        .as_deref()
        .and_then(normalize_token)
}

/// Clears `XDG_ACTIVATION_TOKEN` and `DESKTOP_STARTUP_ID` after initial window
/// mapping so spawned or respawned child processes do not inherit a stale token.
///
/// Safety note: MUST be invoked on the main thread BEFORE spawning `ucc-ipc`
/// or any other background threads so `std::env::remove_var` cannot race with
/// concurrent environment reads.
pub(super) fn clear_startup_activation_token() {
    std::env::remove_var("XDG_ACTIVATION_TOKEN");
    std::env::remove_var("DESKTOP_STARTUP_ID");
}

pub(super) fn take_pending_token(slot: &PendingToken) -> Option<String> {
    slot.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

fn store_pending_token(slot: &PendingToken, token: Option<String>) {
    if let Some(tok) = token {
        *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tok);
    }
}

/// Holds the session D-Bus connection alive and explicitly releases the bus name on exit.
pub(super) struct ActivationHandle {
    #[cfg(target_os = "linux")]
    conn: Option<zbus::blocking::Connection>,
    #[cfg(target_os = "linux")]
    service: &'static str,
}

impl ActivationHandle {
    pub(super) fn none(preview: bool) -> Self {
        let (service, _) = service_and_path(preview);
        let _ = service;
        Self {
            #[cfg(target_os = "linux")]
            conn: None,
            #[cfg(target_os = "linux")]
            service,
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ActivationHandle {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let _ = conn.release_name(self.service);
        }
    }
}

#[cfg(target_os = "linux")]
struct GuiActivation {
    wake: slint::Weak<ucc_ui::Shell>,
    pending_token: PendingToken,
}

#[cfg(target_os = "linux")]
#[zbus::interface(name = "com.uniwill.UccGui")]
impl GuiActivation {
    fn activate(&self) {
        let _ = self
            .wake
            .upgrade_in_event_loop(|ui| ui.invoke_action("activate".into()));
    }

    fn activate_with_token(&self, token: &str) {
        store_pending_token(&self.pending_token, normalize_token(token));
        let _ = self
            .wake
            .upgrade_in_event_loop(|ui| ui.invoke_action("activate".into()));
    }
}

#[cfg(target_os = "linux")]
pub(super) fn register(
    wake: slint::Weak<ucc_ui::Shell>,
    pending_token: PendingToken,
    preview: bool,
) -> ActivationHandle {
    let (service, path) = service_and_path(preview);
    let iface = GuiActivation {
        wake,
        pending_token,
    };
    let conn = zbus::blocking::connection::Builder::session()
        .and_then(|b| b.serve_at(path, iface))
        .and_then(|b| b.name(service))
        .and_then(|b| b.build());
    match conn {
        Ok(conn) => ActivationHandle {
            conn: Some(conn),
            service,
        },
        Err(err) => {
            eprintln!("ucc-ui: session D-Bus activation '{service}' unavailable ({err}); continuing without single-instance service");
            ActivationHandle {
                conn: None,
                service,
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn register(
    _wake: slint::Weak<ucc_ui::Shell>,
    _pending_token: PendingToken,
    preview: bool,
) -> ActivationHandle {
    ActivationHandle::none(preview)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_and_path_match_desktop_contract() {
        assert_eq!(
            service_and_path(false),
            ("com.uniwill.UccGui", "/com/uniwill/UccGui")
        );
        assert_eq!(
            service_and_path(true),
            ("com.uniwill.UccGuiPreview", "/com/uniwill/UccGuiPreview")
        );
    }

    #[test]
    fn normalize_and_store_activation_token() {
        assert_eq!(normalize_token(""), None);
        assert_eq!(normalize_token("   \t\n "), None);
        assert_eq!(normalize_token("  tok-123  ").as_deref(), Some("tok-123"));

        let slot = PendingToken::default();
        store_pending_token(&slot, normalize_token("  abc  "));
        assert_eq!(take_pending_token(&slot).as_deref(), Some("abc"));
        assert_eq!(take_pending_token(&slot), None);
    }
}
