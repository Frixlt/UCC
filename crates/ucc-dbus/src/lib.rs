// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg_attr(not(windows), forbid(unsafe_code))]

//! D-Bus service and client proxy interface for `com.uniwill.uccd` and `de.uniwill.uccd`.
//!
//! Provides D-Bus object server endpoints, client proxies, and signal definitions
//! matching the baseline `de.uniwill.uccd.xml` contract with full Polkit authorization.

pub mod auth;
pub mod backend;
pub mod clock;
pub mod interface;
pub mod ipc;
pub mod named_pipe;
pub mod proxy;

pub use auth::{
    should_try_legacy_action, AllowAllAuthorizer, AuthAction, Authorizer, DenyAllAuthorizer,
    PolkitAuthorizer, TrackingAuthorizer, ACTION_CONTROL, ACTION_MANAGE_HARDWARE, ACTION_READ,
    LEGACY_ACTION_CONTROL, LEGACY_ACTION_MANAGE_HARDWARE, LEGACY_ACTION_READ,
};
pub use backend::{DefaultUccdBackend, UccdBackend};
pub use clock::{default_clock, MonotonicClock, RealDbusClock};
pub use interface::{UccdInterface, UccdLegacyInterface};
pub use ipc::{
    decode_frame, decode_frame_bounded, decode_response_frame, dispatch_json_rpc_authorized,
    dispatch_json_rpc_with_identity, dispatch_json_rpc_with_identity_and_clock, encode_frame,
    is_valid_hotkey_action, is_valid_hotkey_id, is_valid_mode_button_action,
    is_valid_pump_voltage_code, method_privilege, required_access_level, validate_profile_json,
    CallerIdentity, IpcAccessLevel, IpcFrameError, IpcRequest, IpcResponse, IpcTransportKind,
    PrivilegeLevel, FORBIDDEN_PUMP_VOLTAGE_CODE, MAX_IPC_FRAME_BYTES, MAX_IPC_RESPONSE_BYTES,
    VALID_MODE_BUTTON_ACTIONS, WINDOWS_NAMED_PIPE_PATH,
};
pub use named_pipe::{
    MockNamedPipeConnection, MockNamedPipeTransport, NamedPipeConnection, NamedPipeError,
    NamedPipeServer, NamedPipeTransport, PipeAce, PipeAclError, PipeAclPolicy, ServerStats,
    DEFAULT_CONNECTION_TIMEOUT, WINDOWS_PIPE_SDDL,
};
#[cfg(windows)]
pub use named_pipe::{Win32NamedPipeClient, Win32NamedPipeConnection, Win32NamedPipeTransport};
pub use proxy::{UccdLegacyProxy, UccdProxy};

/// Single source of truth for the maximum JSON payload / IPC frame size in bytes (256 KiB).
pub const MAX_JSON_PAYLOAD_BYTES: usize = ucc_contracts::MAX_ACTION_REQUEST_BYTES;
/// Single source of truth for the maximum byte length of short D-Bus / IPC identifiers (64 bytes).
pub const MAX_IDENTIFIER_BYTES: usize = 64;
/// Single source of truth for the allowed NVIDIA cTGP power offset range in watts (`-50..=100`),
/// re-exported from [`ucc_core`].
pub const NVIDIA_POWER_OFFSET_MIN_W: i32 = ucc_core::NVIDIA_CTGP_OFFSET_MIN;
pub const NVIDIA_POWER_OFFSET_MAX_W: i32 = ucc_core::NVIDIA_CTGP_OFFSET_MAX;
pub const NVIDIA_POWER_OFFSET_RANGE: std::ops::RangeInclusive<i32> =
    NVIDIA_POWER_OFFSET_MIN_W..=NVIDIA_POWER_OFFSET_MAX_W;
/// Single source of truth for the allowed battery charge start threshold range (`20..=95`),
/// derived from [`ucc_core`].
pub const CHARGE_START_THRESHOLD_RANGE: std::ops::RangeInclusive<i32> =
    (ucc_core::CHARGE_START_THRESHOLD_MIN as i32)..=(ucc_core::CHARGE_START_THRESHOLD_MAX as i32);
/// Single source of truth for the allowed battery charge end threshold range (`20..=100`),
/// derived from [`ucc_core`].
pub const CHARGE_END_THRESHOLD_RANGE: std::ops::RangeInclusive<i32> =
    (ucc_core::CHARGE_END_THRESHOLD_MIN as i32)..=(ucc_core::CHARGE_END_THRESHOLD_MAX as i32);

pub const DBUS_SERVICE: &str = "com.uniwill.uccd";
pub const DBUS_SERVICE_ALT: &str = "de.uniwill.uccd";
pub const DBUS_PATH: &str = "/com/uniwill/uccd";
pub const DBUS_PATH_ALT: &str = "/de/uniwill/uccd";
pub const DBUS_INTERFACE: &str = "com.uniwill.uccd";
pub const DBUS_INTERFACE_ALT: &str = "de.uniwill.uccd";

/// Returns `true` if `err` is a D-Bus or Polkit authorization failure.
pub fn is_access_denied(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::MethodError(name, _, _) => {
            let s = name.as_str();
            s == "org.freedesktop.DBus.Error.AccessDenied"
                || s == "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
                || s == "org.freedesktop.DBus.Error.AuthFailed"
                || s == "org.freedesktop.PolicyKit1.Error.NotAuthorized"
                || s.ends_with(".AccessDenied")
        }
        zbus::Error::FDO(fdo) => matches!(
            **fdo,
            zbus::fdo::Error::AccessDenied(_)
                | zbus::fdo::Error::InteractiveAuthorizationRequired(_)
                | zbus::fdo::Error::AuthFailed(_)
        ),
        _ => false,
    }
}

/// Returns `true` if `err` indicates the remote object does not implement the method/interface.
pub fn is_unknown_method(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::MethodError(name, _, _) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownInterface"
        ),
        zbus::Error::FDO(fdo) => matches!(
            **fdo,
            zbus::fdo::Error::UnknownMethod(_) | zbus::fdo::Error::UnknownInterface(_)
        ),
        _ => false,
    }
}

fn is_dbus_access_denied(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _)
            if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied"
    )
}

/// Helper to register both primary and legacy interfaces on the D-Bus connection.
pub async fn register_uccd_service<B: UccdBackend>(
    connection: &zbus::Connection,
    backend: std::sync::Arc<B>,
    authorizer: std::sync::Arc<dyn Authorizer>,
) -> zbus::Result<()> {
    let lanes = interface::OffloadLanes::new();
    let primary =
        UccdInterface::new_with_shared_lanes(backend.clone(), authorizer.clone(), lanes.clone());
    let legacy = UccdLegacyInterface::new_with_shared_lanes(
        backend.clone(),
        authorizer.clone(),
        lanes.clone(),
    );

    // Primary path /com/uniwill/uccd hosts both com.uniwill.uccd and de.uniwill.uccd
    connection.object_server().at(DBUS_PATH, primary).await?;
    connection.object_server().at(DBUS_PATH, legacy).await?;

    // Also register on legacy path /de/uniwill/uccd for full transparent alias
    let primary_alt =
        UccdInterface::new_with_shared_lanes(backend.clone(), authorizer.clone(), lanes.clone());
    let legacy_alt = UccdLegacyInterface::new_with_shared_lanes(backend, authorizer, lanes);
    connection
        .object_server()
        .at(DBUS_PATH_ALT, primary_alt)
        .await?;
    connection
        .object_server()
        .at(DBUS_PATH_ALT, legacy_alt)
        .await?;

    // zbus::Connection::object_server() lazily spawns the ObjectServer dispatch
    // task without waiting for it to register its MethodCall match rule. Probe
    // org.freedesktop.DBus.Peer.Ping on our own unique name with bounded retries
    // so callers (and request_name in uccd) never race a dropped first method call.
    if let Some(unique_name) = connection.unique_name().map(|n| n.to_owned()) {
        tokio::task::yield_now().await;
        let mut ping_ok = false;
        for attempt in 0..24 {
            let per_attempt = match attempt {
                0..=3 => std::time::Duration::from_millis(25),
                4..=9 => std::time::Duration::from_millis(50),
                10..=17 => std::time::Duration::from_millis(100),
                _ => std::time::Duration::from_millis(250),
            };
            match tokio::time::timeout(
                per_attempt,
                connection.call_method(
                    Some(unique_name.as_str()),
                    DBUS_PATH,
                    Some("org.freedesktop.DBus.Peer"),
                    "Ping",
                    &(),
                ),
            )
            .await
            {
                Ok(Ok(_)) => {
                    ping_ok = true;
                    break;
                }
                Ok(Err(err)) if is_dbus_access_denied(&err) => {
                    // System bus default policy denies MethodCall to an un-aliased unique name
                    // before request_name(). The round-trip to dbus-daemon + yield_now() lets
                    // zbus's local ObjectServer task finish registering its MethodCall rule.
                    tokio::task::yield_now().await;
                    ping_ok = true;
                    break;
                }
                Ok(Err(_)) | Err(_) => continue,
            }
        }
        if !ping_ok {
            return Err(zbus::Error::Failure(
                "zbus ObjectServer did not respond to Ping readiness probe".to_string(),
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_dbus_access_denied;

    #[test]
    fn is_dbus_access_denied_matches_only_access_denied() {
        let denied = zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from("org.freedesktop.DBus.Error.AccessDenied")
                .unwrap(),
            None,
            zbus::Message::method_call("/", "Ping")
                .unwrap()
                .build(&())
                .unwrap(),
        );
        assert!(is_dbus_access_denied(&denied));

        let no_reply = zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from("org.freedesktop.DBus.Error.NoReply").unwrap(),
            None,
            zbus::Message::method_call("/", "Ping")
                .unwrap()
                .build(&())
                .unwrap(),
        );
        assert!(!is_dbus_access_denied(&no_reply));
        assert!(!is_dbus_access_denied(&zbus::Error::Failure(
            "other".into()
        )));
    }
}
