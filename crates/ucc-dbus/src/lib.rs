// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg_attr(not(windows), forbid(unsafe_code))]

//! D-Bus service and client proxy interface for `com.uniwill.uccd` and `de.uniwill.uccd`.
//!
//! Provides D-Bus object server endpoints, client proxies, and signal definitions
//! matching the baseline `de.uniwill.uccd.xml` contract with full Polkit authorization.

pub mod auth;
pub mod backend;
pub mod clock;
mod default_backend;
pub mod ec_ext_dbus;
mod ec_ext_ipc;
pub mod interface;
mod interface_offload;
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
pub use ec_ext_dbus::UccdEcExtClient;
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
/// Intentionally tighter than `ucc_contracts::MAX_IDENTIFIER_LEN` (256), which covers broader `CoreCommand` identifiers,
/// and than `ucc-contracts`'s 128-byte limit for profile/label names (see [`MAX_PROFILE_LABEL_BYTES`]).
/// `RegisterPowerRequest.name` is intentionally kept at this 64-byte cap to match existing D-Bus/IPC contracts.
pub const MAX_IDENTIFIER_BYTES: usize = 64;

/// Maximum byte length of `RegisterPowerRequest.reason`, matching `PowerPolicy::register_request`.
pub const MAX_POWER_REQUEST_REASON_BYTES: usize = 512;

/// Returns `true` if `mode` is an accepted `SetMuxBootMode` string (trimmed, ASCII case-insensitive).
pub fn is_valid_mux_boot_mode(mode: &str) -> bool {
    matches!(
        mode.trim().to_ascii_lowercase().as_str(),
        "dynamic" | "dgpu_only" | "igpu_only" | "mshybrid"
    )
}

/// Returns `true` if `mode` is an accepted `RegisterPowerRequest` mode value.
pub fn is_valid_power_request_mode(mode: &str) -> bool {
    matches!(mode, "" | "ac" | "type_c" | "bat")
}
/// Single source of truth for the maximum byte length of profile IDs and human-readable names (128 bytes).
/// Distinct from [`MAX_IDENTIFIER_BYTES`] (64 bytes), which bounds short D-Bus/IPC identifiers.
pub const MAX_PROFILE_LABEL_BYTES: usize = 128;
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

pub const MIN_RPC_TIMEOUT_MS: u64 = 50;
pub const MAX_RPC_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_READ_RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);
pub const DEFAULT_WRITE_RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
pub const MAX_CONCURRENT_READ_RPCS: usize = 6;

pub fn parse_clamped_timeout_ms(
    raw: Option<&str>,
    default: std::time::Duration,
) -> std::time::Duration {
    if let Some(raw) = raw {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            return std::time::Duration::from_millis(
                ms.clamp(MIN_RPC_TIMEOUT_MS, MAX_RPC_TIMEOUT_MS),
            );
        }
    }
    default
}

#[cfg(unix)]
pub fn install_shutdown_watch(
    component: &'static str,
) -> (
    tokio::sync::watch::Sender<bool>,
    tokio::sync::watch::Receiver<bool>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let signal_tx = tx.clone();
    let mut sigint = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
    {
        Ok(s) => Some(s),
        Err(err) => {
            tracing::warn!("Failed to install SIGINT handler: {err}");
            None
        }
    };
    let mut sigterm = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        Ok(s) => Some(s),
        Err(err) => {
            tracing::warn!("Failed to install SIGTERM handler: {err}");
            None
        }
    };
    let mut sighup = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        Ok(s) => Some(s),
        Err(err) => {
            tracing::warn!("Failed to install SIGHUP handler: {err}");
            None
        }
    };
    let handle = tokio::spawn(async move {
        let sigint_fut = async {
            match sigint.as_mut() {
                Some(s) => {
                    s.recv().await;
                    tracing::info!("Received SIGINT, shutting down {component}");
                }
                None => std::future::pending::<()>().await,
            }
        };
        let sigterm_fut = async {
            match sigterm.as_mut() {
                Some(s) => {
                    s.recv().await;
                    tracing::info!("Received SIGTERM, shutting down {component}");
                }
                None => std::future::pending::<()>().await,
            }
        };
        let sighup_fut = async {
            match sighup.as_mut() {
                Some(s) => {
                    s.recv().await;
                    tracing::info!("Received SIGHUP, shutting down {component}");
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = sigint_fut => {}
            _ = sigterm_fut => {}
            _ = sighup_fut => {}
        }
        signal_tx.send_replace(true);
    });
    (tx, rx, handle)
}

pub const DBUS_SERVICE: &str = "com.uniwill.uccd";
pub const DBUS_SERVICE_ALT: &str = "de.uniwill.uccd";
pub const DBUS_PATH: &str = "/com/uniwill/uccd";
pub const DBUS_PATH_ALT: &str = "/de/uniwill/uccd";
pub const DBUS_INTERFACE: &str = "com.uniwill.uccd";
pub const DBUS_INTERFACE_ALT: &str = "de.uniwill.uccd";

/// Parse an explicit boolean environment variable (`1`/`true`/`yes`/`on` vs `0`/`false`/`no`/`off`).
/// Unrecognized or empty values return `None`.
pub fn parse_env_bool(val: &str) -> Option<bool> {
    let trimmed = val.trim();
    if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
        || trimmed.eq_ignore_ascii_case("on")
    {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("off")
    {
        Some(false)
    } else {
        None
    }
}

/// Resolved D-Bus service name and bus selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbusTarget {
    pub service_name: String,
    pub use_session: bool,
}

/// Resolve D-Bus service name and bus from optional `UCCD_DBUS_SERVICE` and `UCCD_DBUS_SESSION` values.
///
/// - `UCCD_DBUS_SERVICE` is trimmed and empty values are ignored (falling back to `DBUS_SERVICE`).
/// - An explicit `UCCD_DBUS_SESSION` boolean (`1`/`true`/`yes`/`on` or `0`/`false`/`no`/`off`)
///   overrides the default `custom_service.is_some()` bus selection.
pub fn resolve_dbus_target(service_env: Option<&str>, session_env: Option<&str>) -> DbusTarget {
    let custom_service = service_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let session_override = session_env.and_then(parse_env_bool);
    let use_session = session_override.unwrap_or(custom_service.is_some());
    let service_name = custom_service.unwrap_or_else(|| DBUS_SERVICE.to_string());
    DbusTarget {
        service_name,
        use_session,
    }
}

/// Extract a concise diagnostic slice from a panic payload.
pub fn panic_payload_str(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

/// Format a `std::thread::JoinHandle` panic payload into a concise diagnostic string.
pub fn format_panic_payload(payload: Box<dyn std::any::Any + Send>) -> String {
    panic_payload_str(&*payload).to_string()
}

/// Validate that a profile ID or name is non-empty (not whitespace-only), at most
/// [`MAX_PROFILE_LABEL_BYTES`] (128 bytes), and contains no control characters.
pub fn is_valid_profile_label(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= MAX_PROFILE_LABEL_BYTES && !s.chars().any(char::is_control)
}

/// Encode a UTF-8 string as a NUL-terminated UTF-16 `Vec<u16>` for Win32 wide APIs.
#[cfg(windows)]
pub fn encode_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt as _;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(Some(0))
        .collect()
}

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
