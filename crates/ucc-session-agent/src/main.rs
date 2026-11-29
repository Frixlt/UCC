// SPDX-License-Identifier: GPL-3.0-or-later

//! Session background agent relaying notifications to lightbar, monitoring driver health,
//! alerting on power transitions, and handling lid/refresh events.

mod notifications;

use notifications::{
    close_notify, drm_root_from_env, format_refresh_prompt, internal_monitors_from_config,
    next_optional, next_optional_status, parse_policy_source, parse_policy_source_value,
    parse_requested_hz, query_compositor_config, run_commands, send_notify, LoginManagerProxy,
    NotificationsProxy, UPowerProxy,
};
use serde_json::Value;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};
use ucc_dbus::{UccdProxy, DBUS_INTERFACE, DBUS_PATH, DBUS_SERVICE};
use ucc_session_agent::{
    DriverAlertAction, DriverAlertState, LidDisplayHandler, NotificationMonitorParser,
    PowerSourceAlertState, RefreshAdvisor, RefreshBackend, RefreshPlan,
};
use zbus::Connection;

#[derive(Debug, Clone)]
struct ExponentialBackoff {
    initial: Duration,
    max: Duration,
    current: Duration,
}

impl ExponentialBackoff {
    fn new(initial: Duration, max: Duration) -> Self {
        Self {
            initial,
            max,
            current: initial,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.current;
        self.current = self.current.saturating_mul(2).min(self.max);
        delay
    }

    fn reset(&mut self) {
        self.current = self.initial;
    }
}

fn ensure_private_lock_dir(dir: &Path, euid: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }

        let meta = std::fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("lock directory {} is not a real directory", dir.display()),
            ));
        }
        if meta.uid() != euid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "lock directory {} is owned by uid {}, expected {}",
                    dir.display(),
                    meta.uid(),
                    euid
                ),
            ));
        }
        if (meta.permissions().mode() & 0o077) != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            let refreshed = std::fs::symlink_metadata(dir)?;
            if refreshed.file_type().is_symlink()
                || !refreshed.is_dir()
                || refreshed.uid() != euid
                || (refreshed.permissions().mode() & 0o077) != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "lock directory {} failed 0700 permission verification",
                        dir.display()
                    ),
                ));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = euid;
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn acquire_single_instance_lock_in(
    xdg_runtime_dir: Option<&Path>,
    fallback_root: &Path,
) -> io::Result<Option<std::fs::File>> {
    #[cfg(unix)]
    let euid = unsafe { nix::libc::geteuid() };
    #[cfg(not(unix))]
    let euid = 0u32;

    let lock_path = match xdg_runtime_dir.filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => dir.join("ucc-session-agent.lock"),
        None => {
            let private_dir = fallback_root.join(format!("ucc-session-agent-{euid}"));
            ensure_private_lock_dir(&private_dir, euid)?;
            private_dir.join("ucc-session-agent.lock")
        }
    };

    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = opts.open(&lock_path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("lock path {} is not a regular file", lock_path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != euid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "lock file {} is owned by uid {}, expected {}",
                    lock_path.display(),
                    meta.uid(),
                    euid
                ),
            ));
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    let rc = unsafe { nix::libc::flock(file.as_raw_fd(), nix::libc::LOCK_EX | nix::libc::LOCK_NB) };
    if rc == 0 {
        Ok(Some(file))
    } else {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(err)
        }
    }
}

fn acquire_single_instance_lock() -> io::Result<Option<std::fs::File>> {
    let xdg = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .map(PathBuf::from);
    acquire_single_instance_lock_in(xdg.as_deref(), &std::env::temp_dir())
}

async fn connect_uccd() -> Result<(Connection, UccdProxy<'static>), String> {
    let custom_service = std::env::var("UCCD_DBUS_SERVICE").ok();
    let use_session = custom_service.is_some() || std::env::var_os("UCCD_DBUS_SESSION").is_some();
    let service_name = custom_service.unwrap_or_else(|| DBUS_SERVICE.to_string());
    let conn = if use_session {
        Connection::session().await
    } else {
        Connection::system().await
    }
    .map_err(|e| format!("failed to connect to D-Bus: {e}"))?;

    let proxy = UccdProxy::builder(&conn)
        .destination(service_name)
        .map_err(|e| format!("invalid service name: {e}"))?
        .path(DBUS_PATH)
        .map_err(|e| format!("invalid path: {e}"))?
        .interface(DBUS_INTERFACE)
        .map_err(|e| format!("invalid interface: {e}"))?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|e| format!("failed to build uccd proxy: {e}"))?;

    Ok((conn, proxy))
}

fn lightbar_notify_enabled(settings: &Value, policy: &Value) -> bool {
    let managed = settings
        .get("managed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let silent = settings
        .get("silent_mode")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mode = policy
        .get("current_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let enabled = settings
        .get("power_settings")
        .and_then(|ps| ps.get(mode))
        .and_then(|m| m.get("enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    managed && !silent && enabled
}

enum CompositorEvent {
    RefreshConfig(Option<Value>),
    LidConfig { closed: bool, cfg: Option<Value> },
}

struct SessionState {
    backend: RefreshBackend,
    drm_root: PathBuf,
    policy_source: String,
    requested_hz: i32,
    pending_refresh: Option<(u32, RefreshPlan)>,
    last_notified_refresh: Option<(String, String)>,
    refresh_task: Option<tokio::task::JoinHandle<()>>,
    refresh_queued: bool,
    lid_task: Option<tokio::task::JoinHandle<()>>,
}

impl SessionState {
    async fn invalidate_pending_refresh(
        &mut self,
        notif: Option<&NotificationsProxy<'_>>,
        shutdown_rx: Option<&watch::Receiver<bool>>,
        clear_last_notified: bool,
    ) {
        if let Some((old_id, _)) = self.pending_refresh.take() {
            close_notify(notif, shutdown_rx, old_id).await;
        }
        if clear_last_notified {
            self.last_notified_refresh = None;
        }
    }

    fn schedule_refresh_check(
        &mut self,
        comp_tx: &tokio::sync::mpsc::UnboundedSender<CompositorEvent>,
    ) {
        if self.refresh_task.is_some() {
            self.refresh_queued = true;
            return;
        }
        let backend = self.backend;
        let tx = comp_tx.clone();
        self.refresh_task = Some(tokio::spawn(async move {
            let cfg = query_compositor_config(backend).await;
            if tx.send(CompositorEvent::RefreshConfig(cfg)).is_err() {
                tracing::debug!("Compositor event channel closed before RefreshConfig delivery");
            }
        }));
    }

    fn schedule_lid_check(
        &mut self,
        closed: bool,
        comp_tx: &tokio::sync::mpsc::UnboundedSender<CompositorEvent>,
    ) {
        if let Some(prev) = self.lid_task.take() {
            prev.abort();
        }
        let backend = self.backend;
        let tx = comp_tx.clone();
        self.lid_task = Some(tokio::spawn(async move {
            let cfg = query_compositor_config(backend).await;
            if tx.send(CompositorEvent::LidConfig { closed, cfg }).is_err() {
                tracing::debug!("Compositor event channel closed before LidConfig delivery");
            }
        }));
    }

    async fn apply_compositor_config_for_refresh(
        &mut self,
        cfg: Option<Value>,
        notif: Option<&NotificationsProxy<'_>>,
        shutdown_rx: Option<&watch::Receiver<bool>>,
    ) {
        let Some(cfg) = cfg else {
            self.invalidate_pending_refresh(notif, shutdown_rx, true)
                .await;
            return;
        };
        let Some(plan) =
            RefreshAdvisor::plan(&cfg, &self.policy_source, &self.drm_root, self.requested_hz)
        else {
            self.invalidate_pending_refresh(notif, shutdown_rx, true)
                .await;
            return;
        };
        let key = (plan.output.clone(), plan.target_mode.clone());
        if self.last_notified_refresh.as_ref() == Some(&key) {
            return;
        }
        self.invalidate_pending_refresh(notif, shutdown_rx, false)
            .await;
        let body = format_refresh_prompt(&plan);
        if let Some(id) = send_notify(
            notif,
            shutdown_rx,
            "video-display",
            "Display Refresh Rate",
            &body,
            &["apply", "Switch", "dismiss", "Dismiss"],
            10000,
        )
        .await
        {
            self.last_notified_refresh = Some(key);
            self.pending_refresh = Some((id, plan));
        }
    }

    fn spawn_refresh_action(
        &mut self,
        id: u32,
        action_key: &str,
        proxy: UccdProxy<'static>,
        notif: Option<NotificationsProxy<'static>>,
        bg_tasks: &mut JoinSet<()>,
    ) {
        let matches_pending = self
            .pending_refresh
            .as_ref()
            .is_some_and(|(pending_id, _)| *pending_id == id && action_key == "apply");
        if !matches_pending {
            return;
        }
        let Some((_, saved_plan)) = self.pending_refresh.take() else {
            return;
        };
        self.last_notified_refresh = None;
        let backend = self.backend;
        let drm_root = self.drm_root.clone();
        while bg_tasks.try_join_next().is_some() {}
        bg_tasks.spawn(async move {
            close_notify(notif.as_ref(), None, id).await;

            let (prof_res, policy_res) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(3), proxy.get_active_profile_json()),
                tokio::time::timeout(Duration::from_secs(3), proxy.get_power_policy_json()),
            );
            let Ok(Ok(prof_raw)) = prof_res else {
                warn!("Aborting refresh apply: active profile re-query failed or timed out");
                return;
            };
            let Ok(Ok(policy_raw)) = policy_res else {
                warn!("Aborting refresh apply: power policy re-query failed or timed out");
                return;
            };
            let requested_hz = parse_requested_hz(&prof_raw);
            let policy_source = parse_policy_source(&policy_raw);

            let Some(cfg) = query_compositor_config(backend).await else {
                warn!("Aborting refresh apply: compositor query failed");
                return;
            };
            let Some(fresh_plan) =
                RefreshAdvisor::plan(&cfg, &policy_source, &drm_root, requested_hz)
            else {
                warn!("Skipping stale refresh apply: offer is no longer applicable");
                return;
            };
            if fresh_plan.output != saved_plan.output
                || fresh_plan.target_mode != saved_plan.target_mode
            {
                warn!(
                    "Skipping stale refresh apply: plan changed from {}@{} to {}@{}",
                    saved_plan.output,
                    saved_plan.target_mode,
                    fresh_plan.output,
                    fresh_plan.target_mode
                );
                return;
            }
            if let Some(cmd) = backend.command_name() {
                let cmd_args = RefreshAdvisor::apply_command_args(backend, &fresh_plan);
                run_commands(vec![(cmd, cmd_args)]).await;
                match query_compositor_config(backend).await {
                    Some(post_cfg) if RefreshAdvisor::applied(&post_cfg, &fresh_plan) => {}
                    _ => warn!(
                        "Refresh command for {}@{} did not verify on compositor readback",
                        fresh_plan.output, fresh_plan.target_mode
                    ),
                }
            }
        });
    }
}

fn rpc_timeout_duration() -> Duration {
    if let Ok(raw) = std::env::var("UCC_DBUS_TIMEOUT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            return Duration::from_millis(ms.max(50));
        }
    }
    Duration::from_secs(3)
}

fn write_rpc_timeout_duration() -> Duration {
    if let Ok(raw) = std::env::var("UCC_DBUS_WRITE_TIMEOUT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            return Duration::from_millis(ms.max(50));
        }
    }
    Duration::from_secs(35)
}

fn install_shutdown_watch() -> (watch::Receiver<bool>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = watch::channel(false);
    // Register SIGTERM handler synchronously before spawning the background task
    // and before acquiring the single-instance lock.
    let mut sigterm = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        Ok(s) => Some(s),
        Err(err) => {
            warn!("Failed to install SIGTERM handler: {err}");
            None
        }
    };
    let task = tokio::spawn(async move {
        tokio::select! {
            res = tokio::signal::ctrl_c() => {
                if let Err(err) = res {
                    warn!("SIGINT listener failed: {err}");
                } else {
                    info!("Shutting down ucc-session-agent (SIGINT)");
                }
            }
            _ = async {
                match sigterm.as_mut() {
                    Some(s) => {
                        s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                info!("Shutting down ucc-session-agent (SIGTERM)");
            }
        }
        tx.send_replace(true);
    });
    (rx, task)
}

async fn run_rpc_with_timeout_or_shutdown<F, T, E>(
    shutdown_rx: &watch::Receiver<bool>,
    timeout: Duration,
    fut: F,
) -> Option<Result<T, ()>>
where
    F: std::future::Future<Output = Result<T, E>>,
{
    if *shutdown_rx.borrow() {
        return None;
    }
    let mut stop_rx = shutdown_rx.clone();
    tokio::select! {
        biased;
        _ = stop_rx.wait_for(|&stop| stop) => None,
        res = tokio::time::timeout(timeout, fut) => match res {
            Ok(Ok(v)) => Some(Ok(v)),
            _ => Some(Err(())),
        }
    }
}

async fn run_rpc_or_shutdown<F, T, E>(
    shutdown_rx: &watch::Receiver<bool>,
    fut: F,
) -> Option<Result<T, ()>>
where
    F: std::future::Future<Output = Result<T, E>>,
{
    run_rpc_with_timeout_or_shutdown(shutdown_rx, rpc_timeout_duration(), fut).await
}

async fn run_future_or_shutdown<F, T>(
    shutdown_rx: &watch::Receiver<bool>,
    fut: F,
) -> Option<Result<T, ()>>
where
    F: std::future::Future<Output = T>,
{
    if *shutdown_rx.borrow() {
        return None;
    }
    let mut stop_rx = shutdown_rx.clone();
    tokio::select! {
        biased;
        _ = stop_rx.wait_for(|&stop| stop) => None,
        res = tokio::time::timeout(rpc_timeout_duration(), fut) => match res {
            Ok(v) => Some(Ok(v)),
            Err(_) => Some(Err(())),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HydrateResult {
    any_ok: bool,
    power_changed: bool,
    refresh_invalidated: bool,
}

async fn hydrate_uccd_state(
    proxy: &UccdProxy<'_>,
    shutdown_rx: &watch::Receiver<bool>,
    power_alert: &mut PowerSourceAlertState,
    lid_handler: &mut LidDisplayHandler,
    state: &mut SessionState,
) -> Option<HydrateResult> {
    let (policy_res, dev_settings_res, prof_res) = tokio::join!(
        run_rpc_or_shutdown(shutdown_rx, proxy.get_power_policy_json()),
        run_rpc_or_shutdown(shutdown_rx, proxy.get_power_device_settings_json()),
        run_rpc_or_shutdown(shutdown_rx, proxy.get_active_profile_json()),
    );
    let mut result = HydrateResult::default();
    match policy_res {
        None => return None,
        Some(Ok(policy_raw)) => {
            result.any_ok = true;
            if let Ok(policy_val) = serde_json::from_str::<Value>(&policy_raw) {
                if power_alert.on_policy_value(&policy_val) {
                    result.power_changed = true;
                }
                lid_handler.policy_value_changed(&policy_val);
                let new_source = parse_policy_source_value(&policy_val);
                if new_source != state.policy_source {
                    state.policy_source.clear();
                    state.policy_source.push_str(new_source);
                    result.refresh_invalidated = true;
                }
            } else if state.policy_source != "ac" {
                state.policy_source.clear();
                state.policy_source.push_str("ac");
                result.refresh_invalidated = true;
            }
        }
        Some(Err(())) => {}
    }
    match dev_settings_res {
        None => return None,
        Some(Ok(dev_settings_raw)) => {
            result.any_ok = true;
            lid_handler.device_settings_changed(&dev_settings_raw);
        }
        Some(Err(())) => {}
    }
    match prof_res {
        None => return None,
        Some(Ok(prof_raw)) => {
            result.any_ok = true;
            let new_hz = parse_requested_hz(&prof_raw);
            if new_hz != state.requested_hz {
                state.requested_hz = new_hz;
                result.refresh_invalidated = true;
            }
        }
        Some(Err(())) => {}
    }
    Some(result)
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("ucc-session-agent {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("UCC desktop notification relay and KDE/Hyprland display-refresh suggestions. No notification content is retained.");
        return;
    }
    if ucc_config::is_read_only_preview() {
        println!("Session relay disabled in read-only preview.");
        return;
    }

    tracing_subscriber::fmt::init();

    // Register SIGTERM synchronously before acquiring single-instance lock.
    let (shutdown_rx, shutdown_task) = install_shutdown_watch();

    let _lock_guard = match acquire_single_instance_lock() {
        Ok(Some(file)) => file,
        Ok(None) => {
            info!("ucc-session-agent is already running");
            shutdown_task.abort();
            return;
        }
        Err(err) => {
            eprintln!("Error: failed to acquire single-instance lock: {err}");
            shutdown_task.abort();
            std::process::exit(1);
        }
    };

    if *shutdown_rx.borrow() {
        shutdown_task.abort();
        return;
    }

    let session_conn = match run_rpc_or_shutdown(&shutdown_rx, Connection::session()).await {
        None => {
            shutdown_task.abort();
            return;
        }
        Some(Ok(c)) => Some(c),
        Some(Err(())) => None,
    };
    let own_bus_name = session_conn
        .as_ref()
        .and_then(|c| c.unique_name().map(|n| n.as_str().to_string()));
    let notif_proxy = if let Some(ref sc) = session_conn {
        match run_rpc_or_shutdown(
            &shutdown_rx,
            NotificationsProxy::builder(sc)
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build(),
        )
        .await
        {
            None => {
                shutdown_task.abort();
                return;
            }
            Some(Ok(p)) => Some(p),
            Some(Err(())) => None,
        }
    } else {
        None
    };

    let (mut action_stream, mut closed_stream) = if let Some(np) = notif_proxy.as_ref() {
        let (action_res, closed_res) = tokio::join!(
            run_rpc_or_shutdown(&shutdown_rx, np.receive_action_invoked()),
            run_rpc_or_shutdown(&shutdown_rx, np.receive_notification_closed()),
        );
        let action_stream = match action_res {
            None => {
                shutdown_task.abort();
                return;
            }
            Some(Ok(s)) => Some(s),
            Some(Err(())) => None,
        };
        let closed_stream = match closed_res {
            None => {
                shutdown_task.abort();
                return;
            }
            Some(Ok(s)) => Some(s),
            Some(Err(())) => None,
        };
        (action_stream, closed_stream)
    } else {
        (None, None)
    };

    let lid_conn = if std::env::var_os("UCC_LID_BUS_SESSION").is_some() {
        session_conn.clone()
    } else {
        match run_rpc_or_shutdown(&shutdown_rx, Connection::system()).await {
            None => {
                shutdown_task.abort();
                return;
            }
            Some(Ok(c)) => Some(c),
            Some(Err(())) => None,
        }
    };
    let (login_proxy, upower_proxy) = if let Some(lc) = lid_conn.as_ref() {
        let (login_res, upower_res) = tokio::join!(
            run_rpc_or_shutdown(&shutdown_rx, LoginManagerProxy::new(lc)),
            run_rpc_or_shutdown(&shutdown_rx, UPowerProxy::new(lc)),
        );
        let login_proxy = match login_res {
            None => {
                shutdown_task.abort();
                return;
            }
            Some(Ok(p)) => Some(p),
            Some(Err(())) => None,
        };
        let upower_proxy = match upower_res {
            None => {
                shutdown_task.abort();
                return;
            }
            Some(Ok(p)) => Some(p),
            Some(Err(())) => None,
        };
        (login_proxy, upower_proxy)
    } else {
        (None, None)
    };

    let (lid_closed_res, sleep_res, upower_lid_res) = tokio::join!(
        async {
            match login_proxy.as_ref() {
                Some(lp) => {
                    run_future_or_shutdown(&shutdown_rx, lp.receive_lid_closed_changed()).await
                }
                None => Some(Err(())),
            }
        },
        async {
            match login_proxy.as_ref() {
                Some(lp) => run_rpc_or_shutdown(&shutdown_rx, lp.receive_prepare_for_sleep()).await,
                None => Some(Err(())),
            }
        },
        async {
            match upower_proxy.as_ref() {
                Some(up) => {
                    run_future_or_shutdown(&shutdown_rx, up.receive_lid_is_closed_changed()).await
                }
                None => Some(Err(())),
            }
        },
    );
    let mut lid_closed_stream = match lid_closed_res {
        None => {
            shutdown_task.abort();
            return;
        }
        Some(Ok(s)) => Some(s),
        Some(Err(())) => None,
    };
    let mut sleep_stream = match sleep_res {
        None => {
            shutdown_task.abort();
            return;
        }
        Some(Ok(s)) => Some(s),
        Some(Err(())) => None,
    };
    let mut upower_lid_stream = match upower_lid_res {
        None => {
            shutdown_task.abort();
            return;
        }
        Some(Ok(s)) => Some(s),
        Some(Err(())) => None,
    };

    let backend = RefreshBackend::detect_from_env();
    let mut driver_alert = DriverAlertState::default();
    let mut power_alert = PowerSourceAlertState::default();
    let mut lid_handler = LidDisplayHandler::new(backend);
    let mut parser = NotificationMonitorParser::new(own_bus_name);

    let (comp_tx, mut comp_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = SessionState {
        backend,
        drm_root: drm_root_from_env(),
        policy_source: "ac".to_string(),
        requested_hz: 0,
        pending_refresh: None,
        last_notified_refresh: None,
        refresh_task: None,
        refresh_queued: false,
        lid_task: None,
    };
    let mut bg_tasks: JoinSet<()> = JoinSet::new();

    let mut uccd_conn: Option<(Connection, UccdProxy<'static>)> = None;
    let mut profile_stream = None;
    let mut policy_stream = None;
    let mut dev_status_stream = None;
    let mut owner_stream = None;
    let mut uccd_owner: Option<String> = None;
    let mut uccd_backoff =
        ExponentialBackoff::new(Duration::from_millis(250), Duration::from_secs(15));
    let mut uccd_reconnect_at: Option<tokio::time::Instant> = None;
    let mut consecutive_rpc_errors: u32 = 0;

    macro_rules! subscribe_uccd_streams {
        ($conn:expr, $proxy:expr, $on_shutdown:expr) => {{
            let (p_res, pol_res, dev_res, own_res) = tokio::join!(
                run_rpc_or_shutdown(&shutdown_rx, $proxy.receive_profile_changed()),
                run_rpc_or_shutdown(&shutdown_rx, $proxy.receive_power_policy_changed()),
                run_rpc_or_shutdown(&shutdown_rx, $proxy.receive_power_device_status_changed()),
                run_rpc_or_shutdown(&shutdown_rx, $proxy.inner().receive_owner_changed()),
            );
            let mut sub_ok = true;
            let p_stream = match p_res {
                None => $on_shutdown,
                Some(Ok(s)) => Some(s),
                Some(Err(())) => {
                    warn!("Failed or timed out subscribing to ProfileChanged");
                    sub_ok = false;
                    None
                }
            };
            let pol_stream = match pol_res {
                None => $on_shutdown,
                Some(Ok(s)) => Some(s),
                Some(Err(())) => {
                    warn!("Failed or timed out subscribing to PowerPolicyChanged");
                    sub_ok = false;
                    None
                }
            };
            let dev_stream = match dev_res {
                None => $on_shutdown,
                Some(Ok(s)) => Some(s),
                Some(Err(())) => {
                    warn!("Failed or timed out subscribing to PowerDeviceStatusChanged");
                    sub_ok = false;
                    None
                }
            };
            let own_stream = match own_res {
                None => $on_shutdown,
                Some(Ok(s)) => Some(s),
                Some(Err(())) => {
                    warn!("Failed or timed out subscribing to uccd owner changes");
                    sub_ok = false;
                    None
                }
            };
            let owner_name = if sub_ok {
                match run_rpc_or_shutdown(
                    &shutdown_rx,
                    zbus::fdo::DBusProxy::builder(&$conn)
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build(),
                )
                .await
                {
                    None => $on_shutdown,
                    Some(Ok(dbus_proxy)) => {
                        let dest = $proxy.inner().destination().clone();
                        match run_rpc_or_shutdown(&shutdown_rx, dbus_proxy.get_name_owner(dest))
                            .await
                        {
                            None => $on_shutdown,
                            Some(Ok(owner)) => Some(owner.as_str().to_string()),
                            Some(Err(())) => {
                                warn!("Failed or timed out resolving uccd D-Bus owner");
                                None
                            }
                        }
                    }
                    Some(Err(())) => {
                        warn!("Failed or timed out creating org.freedesktop.DBus proxy");
                        None
                    }
                }
            } else {
                None
            };
            if sub_ok {
                Some((p_stream, pol_stream, dev_stream, own_stream, owner_name))
            } else {
                None
            }
        }};
    }

    // Initial connection attempt (non-fatal: schedules reconnect on failure instead of exit(2)).
    match run_rpc_or_shutdown(&shutdown_rx, connect_uccd()).await {
        None => {
            shutdown_task.abort();
            return;
        }
        Some(Ok((conn, proxy))) => {
            if let Some((p_stream, pol_stream, dev_stream, own_stream, owner_name)) =
                subscribe_uccd_streams!(conn, proxy, {
                    shutdown_task.abort();
                    return;
                })
            {
                match hydrate_uccd_state(
                    &proxy,
                    &shutdown_rx,
                    &mut power_alert,
                    &mut lid_handler,
                    &mut state,
                )
                .await
                {
                    None => {
                        shutdown_task.abort();
                        return;
                    }
                    Some(hr) if hr.any_ok => {
                        profile_stream = p_stream;
                        policy_stream = pol_stream;
                        dev_status_stream = dev_stream;
                        owner_stream = own_stream;
                        uccd_owner = owner_name;
                        uccd_conn = Some((conn, proxy));
                        uccd_backoff.reset();
                    }
                    Some(_) => {
                        let delay = uccd_backoff.next_delay();
                        warn!(
                            "uccd D-Bus service unavailable at startup; retrying in {:?}",
                            delay
                        );
                        uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
                    }
                }
            } else {
                let delay = uccd_backoff.next_delay();
                warn!(
                    "Failed to subscribe to uccd signals at startup; retrying in {:?}",
                    delay
                );
                uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
            }
        }
        Some(Err(())) => {
            let delay = uccd_backoff.next_delay();
            warn!(
                "Failed to connect to uccd D-Bus service at startup; retrying in {:?}",
                delay
            );
            uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
        }
    }

    let mut login1_active = false;
    if let Some(ref lp) = login_proxy {
        match run_rpc_or_shutdown(&shutdown_rx, lp.lid_closed()).await {
            None => {
                shutdown_task.abort();
                return;
            }
            Some(Ok(closed)) => {
                login1_active = true;
                let _ = lid_handler.on_lid_state_changed(closed, &[]);
            }
            Some(Err(())) => {}
        }
    }
    if !login1_active {
        if let Some(ref up) = upower_proxy {
            match run_rpc_or_shutdown(&shutdown_rx, up.lid_is_closed()).await {
                None => {
                    shutdown_task.abort();
                    return;
                }
                Some(Ok(closed)) => {
                    let _ = lid_handler.on_lid_state_changed(closed, &[]);
                }
                Some(Err(())) => {}
            }
        }
    }
    if uccd_conn.is_some() {
        state.schedule_refresh_check(&comp_tx);
    }

    let health_poll_ms = std::env::var("UCC_HEALTH_POLL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&ms| ms >= 50)
        .unwrap_or(10_000);
    let mut health_tick = tokio::time::interval(Duration::from_millis(health_poll_ms));
    health_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut state_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(5),
        Duration::from_secs(5),
    );
    state_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut power_notice_deadline: Option<tokio::time::Instant> = None;

    let spawn_monitor = || {
        let mut child = Command::new("dbus-monitor")
            .args([
                "--session",
                "type='method_call',interface='org.freedesktop.Notifications',member='Notify'",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        Some((child, stdout))
    };

    let mut monitor_backoff =
        ExponentialBackoff::new(Duration::from_secs(1), Duration::from_secs(60));
    let mut monitor_state = spawn_monitor();
    let mut monitor_started_at: Option<Instant> = monitor_state.as_ref().map(|_| Instant::now());
    let mut restart_at: Option<tokio::time::Instant> = if monitor_state.is_none() {
        let delay = monitor_backoff.next_delay();
        warn!("Failed to spawn dbus-monitor; retrying in {:?}", delay);
        Some(tokio::time::Instant::now() + delay)
    } else {
        None
    };
    let mut buf = [0u8; 4096];
    let mut lightbar_task: Option<tokio::task::JoinHandle<()>> = None;

    macro_rules! disconnect_uccd {
        ($reason:expr, $immediate:expr) => {{
            if uccd_conn.is_some() {
                warn!("{}; scheduling uccd reconnect", $reason);
            }
            uccd_conn = None;
            profile_stream = None;
            policy_stream = None;
            dev_status_stream = None;
            owner_stream = None;
            uccd_owner = None;
            consecutive_rpc_errors = 0;
            let delay = if $immediate {
                Duration::from_millis(50)
            } else {
                uccd_backoff.next_delay()
            };
            uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
            if let Some(t) = state.refresh_task.take() {
                t.abort();
            }
            if let Some(t) = lightbar_task.take() {
                t.abort();
            }
            state.refresh_queued = false;
            state
                .invalidate_pending_refresh(notif_proxy.as_ref(), Some(&shutdown_rx), true)
                .await;
        }};
    }

    let mut loop_stop_rx = shutdown_rx.clone();
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            _ = loop_stop_rx.wait_for(|&stop| stop) => {
                break;
            }
            _ = async {
                match uccd_reconnect_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                uccd_reconnect_at = None;
                match run_rpc_or_shutdown(&shutdown_rx, connect_uccd()).await {
                    None => break,
                    Some(Ok((conn, proxy))) => {
                        if let Some((p_stream, pol_stream, dev_stream, own_stream, owner_name)) =
                            subscribe_uccd_streams!(conn, proxy, break)
                        {
                            match hydrate_uccd_state(
                                &proxy,
                                &shutdown_rx,
                                &mut power_alert,
                                &mut lid_handler,
                                &mut state,
                            )
                            .await
                            {
                                None => break,
                                Some(hr) if hr.any_ok => {
                                    if hr.power_changed {
                                        power_notice_deadline = Some(
                                            tokio::time::Instant::now()
                                                + Duration::from_millis(800),
                                        );
                                    }
                                    if hr.refresh_invalidated {
                                        state
                                            .invalidate_pending_refresh(
                                                notif_proxy.as_ref(),
                                                Some(&shutdown_rx),
                                                true,
                                            )
                                            .await;
                                    }
                                    profile_stream = p_stream;
                                    policy_stream = pol_stream;
                                    dev_status_stream = dev_stream;
                                    owner_stream = own_stream;
                                    uccd_owner = owner_name;
                                    uccd_conn = Some((conn, proxy));
                                    uccd_backoff.reset();
                                    state_tick.reset();
                                    consecutive_rpc_errors = 0;
                                    info!(
                                        "Connected to uccd D-Bus service and subscribed to signal streams"
                                    );
                                    state.schedule_refresh_check(&comp_tx);
                                }
                                Some(_) => {
                                    let delay = uccd_backoff.next_delay();
                                    uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
                                }
                            }
                        } else {
                            let delay = uccd_backoff.next_delay();
                            warn!(
                                "Failed to subscribe to uccd signals on reconnect; retrying in {:?}",
                                delay
                            );
                            uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
                        }
                    }
                    Some(Err(())) => {
                        let delay = uccd_backoff.next_delay();
                        uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
                    }
                }
            }
            owner_evt = next_optional_status(&mut owner_stream) => {
                match owner_evt {
                    None => {
                        disconnect_uccd!("uccd owner-change stream terminated", false);
                    }
                    Some(None) => {
                        disconnect_uccd!("uccd D-Bus owner disappeared", false);
                    }
                    Some(Some(new_owner)) => {
                        let new_name = new_owner.as_str();
                        if uccd_owner.as_deref() != Some(new_name) {
                            info!("uccd D-Bus owner changed to {new_name}; reconnecting and resubscribing");
                            disconnect_uccd!("uccd D-Bus owner changed", true);
                        }
                    }
                }
            }
            Some(ev) = comp_rx.recv() => {
                match ev {
                    CompositorEvent::RefreshConfig(cfg) => {
                        state.refresh_task = None;
                        if uccd_conn.is_some() {
                            state
                                .apply_compositor_config_for_refresh(
                                    cfg,
                                    notif_proxy.as_ref(),
                                    Some(&shutdown_rx),
                                )
                                .await;
                            if std::mem::take(&mut state.refresh_queued) {
                                state.schedule_refresh_check(&comp_tx);
                            }
                        } else {
                            state.refresh_queued = false;
                        }
                    }
                    CompositorEvent::LidConfig { closed, cfg } => {
                        state.lid_task = None;
                        let monitors = internal_monitors_from_config(cfg.as_ref());
                        let cmds = lid_handler.on_lid_state_changed(closed, &monitors);
                        if !cmds.is_empty() {
                            while bg_tasks.try_join_next().is_some() {}
                            bg_tasks.spawn(run_commands(cmds));
                        }
                    }
                }
            }
            _ = health_tick.tick(), if uccd_conn.is_some() => {
                let Some((_, ref proxy)) = uccd_conn else {
                    continue;
                };
                let raw = match run_rpc_or_shutdown(&shutdown_rx, proxy.get_driver_health_json()).await {
                    None => break,
                    Some(Ok(r)) => {
                        consecutive_rpc_errors = 0;
                        r
                    }
                    Some(Err(())) => {
                        consecutive_rpc_errors = consecutive_rpc_errors.saturating_add(1);
                        if consecutive_rpc_errors >= 2 {
                            disconnect_uccd!("consecutive uccd RPC failures on health poll", false);
                        }
                        continue;
                    }
                };
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    let (gen, action) = driver_alert.evaluate(&val);
                    match action {
                        DriverAlertAction::Notify(msg) => {
                            warn!("UCC driver health alert: {msg}");
                            let id = send_notify(
                                notif_proxy.as_ref(),
                                Some(&shutdown_rx),
                                "dialog-warning",
                                "UCC Driver Alert",
                                &msg,
                                &[],
                                0,
                            )
                            .await;
                            if let Some(stale) = driver_alert.on_notify_finished(gen, id) {
                                close_notify(notif_proxy.as_ref(), Some(&shutdown_rx), stale).await;
                            }
                        }
                        DriverAlertAction::Replace { close_id, problem } => {
                            warn!("UCC driver health alert: {problem}");
                            close_notify(notif_proxy.as_ref(), Some(&shutdown_rx), close_id).await;
                            let id = send_notify(
                                notif_proxy.as_ref(),
                                Some(&shutdown_rx),
                                "dialog-warning",
                                "UCC Driver Alert",
                                &problem,
                                &[],
                                0,
                            )
                            .await;
                            if let Some(stale) = driver_alert.on_notify_finished(gen, id) {
                                close_notify(notif_proxy.as_ref(), Some(&shutdown_rx), stale).await;
                            }
                        }
                        DriverAlertAction::Close(id) => {
                            close_notify(notif_proxy.as_ref(), Some(&shutdown_rx), id).await;
                        }
                        DriverAlertAction::None => {}
                    }
                }
            }
            sig_opt = next_optional_status(&mut policy_stream) => {
                let Some(sig) = sig_opt else {
                    disconnect_uccd!("uccd PowerPolicyChanged stream ended", false);
                    continue;
                };
                if let Ok(args) = sig.args() {
                    let policy_raw = args.json;
                    if let Ok(policy_val) = serde_json::from_str::<Value>(&policy_raw) {
                        if power_alert.on_policy_value(&policy_val) {
                            power_notice_deadline =
                                Some(tokio::time::Instant::now() + Duration::from_millis(800));
                        }
                        lid_handler.policy_value_changed(&policy_val);
                        let new_source = parse_policy_source_value(&policy_val);
                        if new_source != state.policy_source {
                            state
                                .invalidate_pending_refresh(
                                    notif_proxy.as_ref(),
                                    Some(&shutdown_rx),
                                    true,
                                )
                                .await;
                            state.policy_source.clear();
                            state.policy_source.push_str(new_source);
                        }
                    } else if state.policy_source != "ac" {
                        state
                            .invalidate_pending_refresh(
                                notif_proxy.as_ref(),
                                Some(&shutdown_rx),
                                true,
                            )
                            .await;
                        state.policy_source.clear();
                        state.policy_source.push_str("ac");
                    }
                    state.schedule_refresh_check(&comp_tx);
                }
            }
            _ = state_tick.tick(), if uccd_conn.is_some() => {
                let Some((_, ref proxy)) = uccd_conn else {
                    continue;
                };
                let policy_raw = match run_rpc_or_shutdown(&shutdown_rx, proxy.get_power_policy_json()).await {
                    None => break,
                    Some(Ok(r)) => {
                        consecutive_rpc_errors = 0;
                        r
                    }
                    Some(Err(())) => {
                        consecutive_rpc_errors = consecutive_rpc_errors.saturating_add(1);
                        if consecutive_rpc_errors >= 2 {
                            disconnect_uccd!("consecutive uccd RPC failures on state poll", false);
                        }
                        continue;
                    }
                };
                if let Ok(policy_val) = serde_json::from_str::<Value>(&policy_raw) {
                    if power_alert.on_policy_value(&policy_val) {
                        power_notice_deadline =
                            Some(tokio::time::Instant::now() + Duration::from_millis(800));
                    }
                    lid_handler.policy_value_changed(&policy_val);
                    let new_source = parse_policy_source_value(&policy_val);
                    if new_source != state.policy_source {
                        state
                            .invalidate_pending_refresh(
                                notif_proxy.as_ref(),
                                Some(&shutdown_rx),
                                true,
                            )
                            .await;
                        state.policy_source.clear();
                        state.policy_source.push_str(new_source);
                        state.schedule_refresh_check(&comp_tx);
                    }
                } else if state.policy_source != "ac" {
                    state
                        .invalidate_pending_refresh(
                            notif_proxy.as_ref(),
                            Some(&shutdown_rx),
                            true,
                        )
                        .await;
                    state.policy_source.clear();
                    state.policy_source.push_str("ac");
                    state.schedule_refresh_check(&comp_tx);
                }
            }
            _ = async {
                match power_notice_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                power_notice_deadline = None;
                if let Some(notice) = power_alert.take_pending_notice(ucc_config::is_read_only_preview()) {
                    info!("Power source transitioned: {}", notice.title);
                    let _ = send_notify(
                        notif_proxy.as_ref(),
                        Some(&shutdown_rx),
                        notice.icon,
                        notice.title,
                        notice.body,
                        &[],
                        5000,
                    )
                    .await;
                }
            }
            sig_opt = next_optional_status(&mut profile_stream) => {
                if sig_opt.is_none() {
                    disconnect_uccd!("uccd ProfileChanged stream ended", false);
                    continue;
                }
                state
                    .invalidate_pending_refresh(notif_proxy.as_ref(), Some(&shutdown_rx), true)
                    .await;
                let Some((_, ref proxy)) = uccd_conn else {
                    continue;
                };
                match run_rpc_or_shutdown(&shutdown_rx, proxy.get_active_profile_json()).await {
                    None => break,
                    Some(Ok(prof_raw)) => {
                        state.requested_hz = parse_requested_hz(&prof_raw);
                        state.schedule_refresh_check(&comp_tx);
                    }
                    Some(Err(())) => {}
                }
            }
            sig_opt = next_optional_status(&mut dev_status_stream) => {
                if sig_opt.is_none() {
                    disconnect_uccd!("uccd PowerDeviceStatusChanged stream ended", false);
                    continue;
                }
                let Some((_, ref proxy)) = uccd_conn else {
                    continue;
                };
                match run_rpc_or_shutdown(&shutdown_rx, proxy.get_power_device_settings_json()).await {
                    None => break,
                    Some(Ok(settings_raw)) => {
                        lid_handler.device_settings_changed(&settings_raw);
                    }
                    Some(Err(())) => {}
                }
            }
            sig = next_optional(&mut action_stream) => {
                if let Ok(args) = sig.args() {
                    if let Some((_, ref proxy)) = uccd_conn {
                        state.spawn_refresh_action(
                            args.id,
                            &args.action_key,
                            proxy.clone(),
                            notif_proxy.clone(),
                            &mut bg_tasks,
                        );
                    }
                }
            }
            sig = next_optional(&mut closed_stream) => {
                if let Ok(args) = sig.args() {
                    if state.pending_refresh.as_ref().is_some_and(|(id, _)| *id == args.id) {
                        state.pending_refresh = None;
                    }
                }
            }
            sig = next_optional(&mut sleep_stream) => {
                if let Ok(args) = sig.args() {
                    state
                        .invalidate_pending_refresh(
                            notif_proxy.as_ref(),
                            Some(&shutdown_rx),
                            true,
                        )
                        .await;
                    if !args.start {
                        state.schedule_refresh_check(&comp_tx);
                    }
                }
            }
            prop = next_optional(&mut lid_closed_stream) => {
                match run_rpc_or_shutdown(&shutdown_rx, prop.get()).await {
                    None => break,
                    Some(Ok(closed)) => {
                        login1_active = true;
                        state.schedule_lid_check(closed, &comp_tx);
                    }
                    Some(Err(())) => {}
                }
            }
            prop = next_optional(&mut upower_lid_stream) => {
                if !login1_active {
                    match run_rpc_or_shutdown(&shutdown_rx, prop.get()).await {
                        None => break,
                        Some(Ok(closed)) => {
                            state.schedule_lid_check(closed, &comp_tx);
                        }
                        Some(Err(())) => {}
                    }
                }
            }
            _ = async {
                match restart_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                restart_at = None;
                parser.reset();
                monitor_state = spawn_monitor();
                monitor_started_at = monitor_state.as_ref().map(|_| Instant::now());
                if monitor_state.is_none() {
                    let delay = monitor_backoff.next_delay();
                    warn!("Failed to respawn dbus-monitor; retrying in {:?}", delay);
                    restart_at = Some(tokio::time::Instant::now() + delay);
                }
            }
            read_res = async {
                match monitor_state.as_mut() {
                    Some((_, out)) => out.read(&mut buf).await,
                    None => std::future::pending().await,
                }
            } => {
                match read_res {
                    Ok(0) | Err(_) => {
                        if monitor_started_at
                            .take()
                            .is_some_and(|started| started.elapsed() >= Duration::from_secs(10))
                        {
                            monitor_backoff.reset();
                        }
                        if let Some((mut child, _)) = monitor_state.take() {
                            if let Err(err) = child.kill().await {
                                tracing::debug!("dbus-monitor kill during restart: {err}");
                            }
                            if let Err(err) = child.wait().await {
                                tracing::debug!("dbus-monitor wait during restart: {err}");
                            }
                        }
                        let delay = monitor_backoff.next_delay();
                        warn!("dbus-monitor exited; restarting in {:?}", delay);
                        restart_at = Some(tokio::time::Instant::now() + delay);
                    }
                    Ok(n) => {
                        if monitor_started_at
                            .is_some_and(|started| started.elapsed() >= Duration::from_secs(10))
                        {
                            monitor_backoff.reset();
                        }
                        if parser.feed_bytes(&buf[..n], Instant::now()) > 0 {
                            let Some((_, ref proxy)) = uccd_conn else {
                                continue;
                            };
                            if lightbar_task
                                .as_ref()
                                .is_some_and(|handle| !handle.is_finished())
                            {
                                tracing::debug!(
                                    "Coalescing lightbar notification trigger while previous RPC is in flight"
                                );
                                continue;
                            }
                            let (settings_res, policy_res) = tokio::join!(
                                run_rpc_or_shutdown(&shutdown_rx, proxy.get_lightbar_settings_json()),
                                run_rpc_or_shutdown(&shutdown_rx, proxy.get_power_policy_json()),
                            );
                            let settings = match settings_res {
                                None => break,
                                Some(Ok(s)) => serde_json::from_str::<Value>(&s).unwrap_or(Value::Null),
                                Some(Err(())) => Value::Null,
                            };
                            let policy = match policy_res {
                                None => break,
                                Some(Ok(s)) => serde_json::from_str::<Value>(&s).unwrap_or(Value::Null),
                                Some(Err(())) => Value::Null,
                            };
                            if lightbar_notify_enabled(&settings, &policy) {
                                let lightbar_proxy = proxy.clone();
                                let lightbar_shutdown = shutdown_rx.clone();
                                lightbar_task = Some(tokio::spawn(async move {
                                    if matches!(
                                        run_rpc_with_timeout_or_shutdown(
                                            &lightbar_shutdown,
                                            write_rpc_timeout_duration(),
                                            lightbar_proxy.trigger_lightbar_animation(false),
                                        )
                                        .await,
                                        Some(Err(()))
                                    ) {
                                        warn!("Failed or timed out triggering lightbar notification animation");
                                    }
                                }));
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some((mut child, _)) = monitor_state.take() {
        if let Err(err) = child.kill().await {
            tracing::debug!("Failed to kill dbus-monitor during shutdown: {err}");
        }
        if let Err(err) = child.wait().await {
            tracing::debug!("Failed to reap dbus-monitor during shutdown: {err}");
        }
    }
    if let Some(t) = state.refresh_task.take() {
        t.abort();
        if let Err(err) = t.await {
            if !err.is_cancelled() {
                warn!("Refresh task failed during shutdown: {err}");
            }
        }
    }
    if let Some(t) = state.lid_task.take() {
        t.abort();
        if let Err(err) = t.await {
            if !err.is_cancelled() {
                warn!("Lid task failed during shutdown: {err}");
            }
        }
    }
    if let Some(t) = lightbar_task.take() {
        t.abort();
        if let Err(err) = t.await {
            if !err.is_cancelled() {
                warn!("Lightbar task failed during shutdown: {err}");
            }
        }
    }
    bg_tasks.shutdown().await;
    shutdown_task.abort();
}

#[cfg(test)]
mod tests {
    use super::{acquire_single_instance_lock_in, ExponentialBackoff};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    #[test]
    fn single_instance_lock_uses_private_0700_dir_and_distinguishes_contention_vs_error() {
        let tmp = tempfile::tempdir().unwrap();
        let euid = unsafe { nix::libc::geteuid() };
        let private_dir = tmp.path().join(format!("ucc-session-agent-{euid}"));

        // First acquisition creates private 0700 dir and 0600 lock file.
        let guard = acquire_single_instance_lock_in(None, tmp.path())
            .expect("initial lock should succeed")
            .expect("lock should not be contended");
        let dir_mode = std::fs::symlink_metadata(&private_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = std::fs::symlink_metadata(private_dir.join("ucc-session-agent.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);

        // Second concurrent acquisition returns Ok(None) (already running), not Err.
        let second = acquire_single_instance_lock_in(None, tmp.path())
            .expect("contention must return Ok(None)");
        assert!(second.is_none());

        drop(guard);

        // After release, acquisition succeeds again.
        let third = acquire_single_instance_lock_in(None, tmp.path())
            .expect("lock after release should succeed");
        assert!(third.is_some());
        drop(third);

        // Symlink in place of private directory must be rejected with Err(PermissionDenied).
        let sym_root = tempfile::tempdir().unwrap();
        let target = sym_root.path().join("real-target");
        std::fs::create_dir_all(&target).unwrap();
        let link = sym_root.path().join(format!("ucc-session-agent-{euid}"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = acquire_single_instance_lock_in(None, sym_root.path()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn exponential_backoff_doubles_caps_and_resets() {
        let mut backoff = ExponentialBackoff::new(Duration::from_secs(1), Duration::from_secs(5));
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(), Duration::from_secs(4));
        assert_eq!(backoff.next_delay(), Duration::from_secs(5));
        assert_eq!(backoff.next_delay(), Duration::from_secs(5));

        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
    }
}
