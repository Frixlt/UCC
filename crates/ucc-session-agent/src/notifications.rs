// SPDX-License-Identifier: GPL-3.0-or-later

//! D-Bus proxies and helper functions for desktop notifications, compositor
//! refresh-rate planning, and login1/UPower lid display management.

use crate::refresh_advisor::{hyprland_configuration, is_internal_panel, valid_output_name};
use crate::{RefreshBackend, RefreshPlan};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::future::poll_fn;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{debug, warn};
use zbus::export::futures_core::Stream;
use zbus::zvariant::Value as ZValue;

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
pub trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, ZValue<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;

    fn close_notification(&self, id: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String) -> zbus::Result<()>;

    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
pub trait LoginManager {
    #[zbus(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;

    #[zbus(property)]
    fn lid_closed(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.freedesktop.UPower",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower"
)]
pub trait UPower {
    #[zbus(property)]
    fn lid_is_closed(&self) -> zbus::Result<bool>;
}

/// Polls an optional stream and surfaces `None` once when an active stream terminates
/// (instead of silently parking forever on `pending()`), allowing callers to reconnect
/// and resubscribe.
pub async fn next_optional_status<S: Stream + Unpin>(stream: &mut Option<S>) -> Option<S::Item> {
    if let Some(ref mut inner) = stream {
        match poll_fn(|cx| Pin::new(&mut *inner).poll_next(cx)).await {
            Some(item) => Some(item),
            None => {
                *stream = None;
                None
            }
        }
    } else {
        std::future::pending::<Option<S::Item>>().await
    }
}

pub fn escape_pango_markup(input: &str) -> Cow<'_, str> {
    let Some(first) = input.bytes().position(|b| matches!(b, b'&' | b'<' | b'>')) else {
        return Cow::Borrowed(input);
    };
    let mut out = String::with_capacity(input.len().saturating_add(16));
    out.push_str(&input[..first]);
    let mut last = first;
    for (idx, &b) in input.as_bytes().iter().enumerate().skip(first) {
        let escaped = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            _ => continue,
        };
        out.push_str(&input[last..idx]);
        out.push_str(escaped);
        last = idx + 1;
    }
    out.push_str(&input[last..]);
    Cow::Owned(out)
}

async fn wait_for_shutdown(shutdown_rx: Option<&watch::Receiver<bool>>) {
    match shutdown_rx {
        Some(rx) => {
            let mut rx = rx.clone();
            let _ = rx.wait_for(|&stop| stop).await;
        }
        None => std::future::pending::<()>().await,
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn send_notify(
    proxy: Option<&NotificationsProxy<'_>>,
    shutdown_rx: Option<&watch::Receiver<bool>>,
    app_icon: &str,
    summary: &str,
    body: &str,
    actions: &[&str],
    expire_timeout: i32,
) -> Option<u32> {
    if shutdown_rx.is_some_and(|rx| *rx.borrow()) {
        return None;
    }
    let proxy = proxy?;
    let escaped_body = escape_pango_markup(body);
    let res = tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown_rx) => return None,
        res = tokio::time::timeout(
            Duration::from_secs(3),
            proxy.notify(
                "ucc-rusted",
                0,
                app_icon,
                summary,
                &escaped_body,
                actions,
                HashMap::new(),
                expire_timeout,
            ),
        ) => res,
    };
    match res {
        Ok(Ok(id)) => Some(id),
        Ok(Err(err)) => {
            warn!("Failed to send org.freedesktop.Notifications.Notify: {err}");
            None
        }
        Err(_) => {
            warn!("Timed out sending org.freedesktop.Notifications.Notify");
            None
        }
    }
}

pub async fn close_notify(
    proxy: Option<&NotificationsProxy<'_>>,
    shutdown_rx: Option<&watch::Receiver<bool>>,
    id: u32,
) {
    if id == 0 || shutdown_rx.is_some_and(|rx| *rx.borrow()) {
        return;
    }
    if let Some(proxy) = proxy {
        let res = tokio::select! {
            biased;
            _ = wait_for_shutdown(shutdown_rx) => return,
            res = tokio::time::timeout(Duration::from_secs(3), proxy.close_notification(id)) => res,
        };
        match res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!("Failed to close desktop notification {id}: {err}");
            }
            Err(_) => {
                warn!("Timed out closing desktop notification {id}");
            }
        }
    }
}

/// Queries the desktop notification daemon's `Inhibited` DND property on
/// `org.freedesktop.Notifications` via `org.freedesktop.DBus.Properties.Get`.
///
/// Defaults to `false` when no proxy is available, the daemon does not expose
/// `Inhibited`, the call errors or times out, or shutdown is triggered.
pub async fn notifications_inhibited(
    proxy: Option<&NotificationsProxy<'_>>,
    shutdown_rx: Option<&watch::Receiver<bool>>,
) -> bool {
    if shutdown_rx.is_some_and(|rx| *rx.borrow()) {
        return false;
    }
    let Some(proxy) = proxy else {
        return false;
    };
    let res = tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown_rx) => return false,
        res = tokio::time::timeout(
            Duration::from_millis(500),
            proxy.inner().get_property::<bool>("Inhibited"),
        ) => res,
    };
    matches!(res, Ok(Ok(true)))
}

const MAX_COMPOSITOR_CMD_TIMEOUT_MS: u64 = 300_000;

fn parse_compositor_cmd_timeout(raw: Option<&str>) -> std::time::Duration {
    let ms = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|ms| ms.clamp(50, MAX_COMPOSITOR_CMD_TIMEOUT_MS))
        .unwrap_or(1500);
    std::time::Duration::from_millis(ms)
}

fn compositor_cmd_timeout() -> std::time::Duration {
    static CACHED: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        parse_compositor_cmd_timeout(
            std::env::var("UCC_COMPOSITOR_CMD_TIMEOUT_MS")
                .ok()
                .as_deref(),
        )
    })
}

async fn run_compositor_command(
    prog: &str,
    args: &[&str],
    capture_stdout: bool,
) -> std::io::Result<std::process::Output> {
    use tokio::io::AsyncReadExt;

    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(if capture_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null())
        .kill_on_drop(true);

    const MAX_COMPOSITOR_STDOUT_BYTES: u64 = 1024 * 1024;

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let has_stdout = stdout_pipe.is_some();
    let timeout = compositor_cmd_timeout();

    let wait_and_read = async {
        let read_fut = async move {
            let mut buf = Vec::with_capacity(8192);
            if let Some(pipe) = stdout_pipe {
                let _ = pipe
                    .take(MAX_COMPOSITOR_STDOUT_BYTES)
                    .read_to_end(&mut buf)
                    .await;
            }
            buf
        };
        tokio::pin!(read_fut);

        let mut stdout = Vec::new();
        let mut read_done = !has_stdout;
        let status = loop {
            tokio::select! {
                res = child.wait() => {
                    break res?;
                }
                buf = &mut read_fut, if !read_done => {
                    stdout = buf;
                    read_done = true;
                }
            }
        };

        if !read_done {
            if let Ok(buf) = tokio::time::timeout(Duration::from_millis(200), &mut read_fut).await {
                stdout = buf;
            }
        }

        Ok::<std::process::Output, std::io::Error>(std::process::Output {
            status,
            stdout,
            stderr: Vec::new(),
        })
    };

    let result = tokio::time::timeout(timeout, wait_and_read).await;
    match result {
        Ok(res) => res,
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
            warn!(
                "Compositor helper `{prog} {:?}` timed out after {:?} and was killed",
                args, timeout
            );
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(9),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            #[cfg(not(unix))]
            {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("Compositor helper `{prog}` timed out"),
                ))
            }
        }
    }
}

pub async fn query_compositor_config(backend: RefreshBackend) -> Option<Value> {
    let (cmd, args): (&str, &[&str]) = match backend {
        RefreshBackend::Hyprland => ("hyprctl", &["-j", "monitors"]),
        RefreshBackend::Kde => ("kscreen-doctor", &["-j"]),
        RefreshBackend::Unsupported => return None,
    };
    let output = match run_compositor_command(cmd, args, true).await {
        Ok(output) => output,
        Err(err) => {
            debug!(cmd, error = %err, "Compositor config query failed to run");
            return None;
        }
    };
    if !output.status.success() {
        debug!(cmd, status = ?output.status.code(), "Compositor config query exited non-zero");
        return None;
    }
    match backend {
        RefreshBackend::Hyprland => hyprland_configuration(&output.stdout),
        RefreshBackend::Kde => match serde_json::from_slice::<Value>(&output.stdout) {
            Ok(val) => Some(val),
            Err(err) => {
                debug!(cmd, error = %err, "Failed to parse KDE compositor config JSON");
                None
            }
        },
        RefreshBackend::Unsupported => None,
    }
}

pub fn internal_monitors_from_config(cfg: Option<&Value>) -> Vec<String> {
    let mut monitors = Vec::new();
    if let Some(outputs) = cfg
        .and_then(|v| v.get("outputs"))
        .and_then(|v| v.as_array())
    {
        for out in outputs {
            if !out
                .get("connected")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                continue;
            }
            if let Some(name) = out.get("name").and_then(|v| v.as_str()) {
                if is_internal_panel(name) && valid_output_name(name) {
                    monitors.push(name.to_string());
                }
            }
        }
    }
    monitors
}

pub fn parse_policy_source_value(val: &Value) -> &str {
    val.get("effective_source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            val.get("real_power_source")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            val.get("current_mode")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("ac")
}

pub fn parse_policy_source(policy_json: &str) -> String {
    let Ok(val) = serde_json::from_str::<Value>(policy_json) else {
        return "ac".to_string();
    };
    parse_policy_source_value(&val).to_string()
}

pub fn parse_requested_hz(profile_json: &str) -> i32 {
    let Ok(val) = serde_json::from_str::<Value>(profile_json) else {
        return 0;
    };
    let Some(disp) = val.get("display") else {
        return 0;
    };
    let use_ref = disp
        .get("useRefRate")
        .and_then(Value::as_bool)
        .or_else(|| disp.get("useRefreshRate").and_then(Value::as_bool))
        .unwrap_or(false);
    if !use_ref {
        return 0;
    }
    let Some(rate_val) = disp.get("refreshRate") else {
        return 0;
    };
    let hz = if let Some(n) = rate_val.as_i64() {
        i32::try_from(n).ok()
    } else {
        rate_val
            .as_f64()
            .filter(|f| f.is_finite())
            .map(|f| f.round())
            .filter(|&f| (1.0..=1000.0).contains(&f))
            .map(|f| f as i32)
    };
    hz.filter(|&v| (1..=1000).contains(&v)).unwrap_or(0)
}

pub fn format_refresh_prompt(plan: &RefreshPlan) -> String {
    format!(
        "Switch {} from {:.0} Hz to {:.0} Hz?",
        plan.output, plan.current_hz, plan.target_hz
    )
}

pub fn drm_root_from_env() -> std::path::PathBuf {
    std::env::var_os("UCC_DRM_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new("/sys/class/drm").to_path_buf())
}

pub async fn run_commands(cmds: Vec<(&'static str, Vec<String>)>) {
    for (prog, args) in cmds {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        match run_compositor_command(prog, &arg_refs, false).await {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                warn!("Command {prog} {:?} exited with {}", args, out.status);
            }
            Err(err) => {
                warn!("Failed to execute {prog} {:?}: {err}", args);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_policy_source_value_falls_back_past_json_null() {
        let v = json!({
            "effective_source": null,
            "real_power_source": "bat",
            "current_mode": "ac"
        });
        assert_eq!(parse_policy_source_value(&v), "bat");

        let v2 = json!({
            "effective_source": null,
            "real_power_source": null,
            "current_mode": "type_c"
        });
        assert_eq!(parse_policy_source_value(&v2), "type_c");
    }

    #[test]
    fn parse_requested_hz_falls_back_past_null_and_bounds_values() {
        let null_primary =
            r#"{"display":{"useRefRate":null,"useRefreshRate":true,"refreshRate":144}}"#;
        assert_eq!(parse_requested_hz(null_primary), 144);

        let float_hz = r#"{"display":{"useRefRate":true,"refreshRate":143.98}}"#;
        assert_eq!(parse_requested_hz(float_hz), 144);

        let out_of_range_high = r#"{"display":{"useRefRate":true,"refreshRate":1001}}"#;
        assert_eq!(parse_requested_hz(out_of_range_high), 0);

        let out_of_range_huge = r#"{"display":{"useRefRate":true,"refreshRate":999999999999}}"#;
        assert_eq!(parse_requested_hz(out_of_range_huge), 0);

        let negative = r#"{"display":{"useRefRate":true,"refreshRate":-60}}"#;
        assert_eq!(parse_requested_hz(negative), 0);
    }

    #[test]
    fn internal_monitors_from_config_filters_invalid_names() {
        let cfg = json!({
            "outputs": [
                { "name": "eDP-1.enable", "connected": true },
                { "name": "-eDP-1", "connected": true },
                { "name": "eDP-1", "connected": true },
                { "name": "HDMI-A-1", "connected": true }
            ]
        });
        assert_eq!(internal_monitors_from_config(Some(&cfg)), vec!["eDP-1"]);
    }

    #[test]
    fn compositor_cmd_timeout_clamps_extreme_values() {
        assert_eq!(
            parse_compositor_cmd_timeout(Some(&u64::MAX.to_string())),
            std::time::Duration::from_millis(MAX_COMPOSITOR_CMD_TIMEOUT_MS)
        );
        assert_eq!(
            parse_compositor_cmd_timeout(Some("1")),
            std::time::Duration::from_millis(50)
        );
        assert_eq!(
            parse_compositor_cmd_timeout(None),
            std::time::Duration::from_millis(1500)
        );
    }
}
