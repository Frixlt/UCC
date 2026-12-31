// SPDX-License-Identifier: GPL-3.0-or-later

//! Session background agent relaying notifications to lightbar, monitoring driver health,
//! alerting on power transitions, and handling lid/refresh events.

use ucc_session_agent::notifications;
mod refresh_apply;
use refresh_apply::{apply_refresh_plan_on_compositor, refresh_rate_notifications_enabled_async};

use notifications::{
    close_notify, drm_root_from_env, format_refresh_prompt, internal_monitors_from_config,
    next_optional_status, notifications_inhibited, parse_policy_source, parse_policy_source_value,
    parse_refresh_policy, query_compositor_config, run_commands, send_notify, LoginManagerProxy,
    NotificationsProxy, UPowerProxy,
};
use serde_json::Value;
use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};
use ucc_dbus::{UccdProxy, DBUS_INTERFACE, DBUS_PATH};
use ucc_session_agent::{
    DriverAlertAction, DriverAlertState, LidDisplayHandler, NotificationMonitorParser,
    PowerSourceAlertState, RefreshAdvisor, RefreshBackend, RefreshPlan,
};
use zbus::Connection;

#[inline]
#[allow(clippy::disallowed_methods)] // centralized monotonic clock wrapper for event-loop timestamps
fn monotonic_now() -> Instant {
    Instant::now()
}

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

use ucc_dbus::parse_env_bool as parse_env_bool_value;

fn resolve_uccd_dbus_target(
    custom_service: Option<&str>,
    session_flag: Option<&str>,
) -> (String, bool) {
    let target = ucc_dbus::resolve_dbus_target(custom_service, session_flag);
    (target.service_name, target.use_session)
}

fn use_session_bus_for_lid(flag: Option<&str>) -> bool {
    flag.and_then(parse_env_bool_value).unwrap_or(false)
}

#[cfg(unix)]
fn open_verified_private_lock_dir(dir: &Path, euid: u32) -> io::Result<std::os::fd::OwnedFd> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::DirBuilderExt;

    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }

    let c_dir = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "lock directory path contains interior NUL byte",
        )
    })?;
    // SAFETY: `c_dir` is a valid NUL-terminated C string; returned fd is checked for >= 0
    // before transferring ownership to `OwnedFd`.
    let raw_fd = unsafe {
        nix::libc::open(
            c_dir.as_ptr(),
            nix::libc::O_RDONLY
                | nix::libc::O_DIRECTORY
                | nix::libc::O_NOFOLLOW
                | nix::libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(nix::libc::ELOOP)
            || err.raw_os_error() == Some(nix::libc::ENOTDIR)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("lock directory {} is not a real directory", dir.display()),
            ));
        }
        return Err(err);
    }
    // SAFETY: `raw_fd >= 0` is a freshly opened owned file descriptor.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    // SAFETY: `libc::stat` is a C POD struct for which all-zero bytes is a valid bit pattern.
    let mut st: nix::libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is open and `st` is a valid writable `stat` buffer.
    if unsafe { nix::libc::fstat(dir_fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & nix::libc::S_IFMT) != nix::libc::S_IFDIR {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("lock directory {} is not a real directory", dir.display()),
        ));
    }
    if st.st_uid != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "lock directory {} is owned by uid {}, expected {}",
                dir.display(),
                st.st_uid,
                euid
            ),
        ));
    }
    if (st.st_mode & 0o077) != 0 {
        // SAFETY: `dir_fd` is an open directory fd verified to be owned by `euid`.
        if unsafe { nix::libc::fchmod(dir_fd.as_raw_fd(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `libc::stat` is a C POD struct for which all-zero bytes is a valid bit pattern.
        let mut refreshed: nix::libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir_fd` is open and `refreshed` is a valid writable `stat` buffer.
        if unsafe { nix::libc::fstat(dir_fd.as_raw_fd(), &mut refreshed) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if (refreshed.st_mode & nix::libc::S_IFMT) != nix::libc::S_IFDIR
            || refreshed.st_uid != euid
            || (refreshed.st_mode & 0o077) != 0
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
    Ok(dir_fd)
}

#[cfg(unix)]
fn open_verified_existing_private_dir(
    dir: &Path,
    euid: nix::libc::uid_t,
) -> io::Result<std::os::fd::OwnedFd> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    if !dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("lock directory {} is not an absolute path", dir.display()),
        ));
    }
    let c_dir = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "lock directory path contains interior NUL byte",
        )
    })?;
    // SAFETY: `c_dir` is a valid NUL-terminated path; returned fd is checked for >= 0.
    let raw_fd = unsafe {
        nix::libc::open(
            c_dir.as_ptr(),
            nix::libc::O_RDONLY
                | nix::libc::O_DIRECTORY
                | nix::libc::O_NOFOLLOW
                | nix::libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd >= 0` is a freshly opened owned file descriptor.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: `libc::stat` is a C POD struct for which all-zero bytes is a valid bit pattern.
    let mut st: nix::libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is open and `st` is a valid writable `stat` buffer.
    if unsafe { nix::libc::fstat(dir_fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & nix::libc::S_IFMT) != nix::libc::S_IFDIR
        || st.st_uid != euid
        || (st.st_mode & 0o022) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "lock directory {} failed private directory ownership/permission verification",
                dir.display()
            ),
        ));
    }
    Ok(dir_fd)
}

#[cfg(unix)]
fn open_lock_file_at(dir_fd: &std::os::fd::OwnedFd) -> io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    const LOCK_NAME: &[u8] = b"ucc-session-agent.lock\0";
    // SAFETY: `dir_fd` is an open directory fd and `LOCK_NAME` is a valid NUL-terminated
    // single-component filename; returned fd is checked for >= 0 before wrapping in `File`.
    let raw_fd = unsafe {
        nix::libc::openat(
            dir_fd.as_raw_fd(),
            LOCK_NAME.as_ptr().cast::<nix::libc::c_char>(),
            nix::libc::O_CREAT
                | nix::libc::O_WRONLY
                | nix::libc::O_NOFOLLOW
                | nix::libc::O_NONBLOCK
                | nix::libc::O_CLOEXEC,
            0o600 as nix::libc::c_uint,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd >= 0` is a freshly opened owned file descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(raw_fd) })
}

#[cfg(not(unix))]
fn acquire_single_instance_lock_in(
    _xdg_runtime_dir: Option<&Path>,
    _fallback_root: &Path,
) -> io::Result<Option<std::fs::File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "ucc-session-agent requires Unix",
    ))
}

#[cfg(unix)]
fn acquire_single_instance_lock_in(
    xdg_runtime_dir: Option<&Path>,
    fallback_root: &Path,
) -> io::Result<Option<std::fs::File>> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    // SAFETY: `geteuid` takes no pointers and is always safe to call.
    let euid = unsafe { nix::libc::geteuid() };

    let (lock_path, file) = match xdg_runtime_dir
        .filter(|p| !p.as_os_str().is_empty())
        .and_then(|dir| match open_verified_existing_private_dir(dir, euid) {
            Ok(fd) => Some((dir, fd)),
            Err(err) => {
                tracing::warn!(
                    path = %dir.display(),
                    error = %err,
                    "XDG_RUNTIME_DIR failed private directory verification; falling back to private lock dir"
                );
                None
            }
        }) {
        Some((dir, dir_fd)) => {
            let path = dir.join("ucc-session-agent.lock");
            let f = open_lock_file_at(&dir_fd)?;
            (path, f)
        }
        None => {
            let private_dir = fallback_root.join(format!("ucc-session-agent-{euid}"));
            let path = private_dir.join("ucc-session-agent.lock");
            let dir_fd = if fallback_root.as_os_str().is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "cannot determine private lock directory: none of XDG_RUNTIME_DIR, XDG_STATE_HOME, or HOME are usable",
                ));
            } else {
                open_verified_private_lock_dir(&private_dir, euid)?
            };
            let f = open_lock_file_at(&dir_fd)?;
            (path, f)
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("lock path {} is not a regular file", lock_path.display()),
        ));
    }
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
    let rc = loop {
        // SAFETY: `file` is a valid open file descriptor and `LOCK_EX | LOCK_NB` are valid `flock` flags.
        let r =
            unsafe { nix::libc::flock(file.as_raw_fd(), nix::libc::LOCK_EX | nix::libc::LOCK_NB) };
        if r != 0 && io::Error::last_os_error().raw_os_error() == Some(nix::libc::EINTR) {
            continue;
        }
        break r;
    };
    if rc == 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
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

fn preferred_private_lock_fallback_root() -> io::Result<PathBuf> {
    if let Some(state_home) = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        if std::fs::create_dir_all(&state_home).is_ok() {
            return Ok(state_home);
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        let state_dir = home.join(".local").join("state");
        if std::fs::create_dir_all(&state_dir).is_ok() {
            return Ok(state_dir);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "cannot determine private lock directory: none of XDG_RUNTIME_DIR, XDG_STATE_HOME, or HOME are usable",
    ))
}

fn acquire_single_instance_lock() -> io::Result<Option<std::fs::File>> {
    let xdg = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .map(PathBuf::from);
    let fallback_root = preferred_private_lock_fallback_root().ok();
    match (xdg.as_deref(), fallback_root.as_deref()) {
        (Some(x), Some(f)) => acquire_single_instance_lock_in(Some(x), f),
        (Some(x), None) => acquire_single_instance_lock_in(Some(x), Path::new("")),
        (None, Some(f)) => acquire_single_instance_lock_in(None, f),
        (None, None) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "cannot determine private lock directory: none of XDG_RUNTIME_DIR, XDG_STATE_HOME, or HOME are usable",
        )),
    }
}

async fn connect_uccd(
    existing_conn: Option<&Connection>,
) -> Result<(Connection, UccdProxy<'static>), String> {
    let custom_service = std::env::var("UCCD_DBUS_SERVICE").ok();
    let session_flag = std::env::var("UCCD_DBUS_SESSION").ok();
    let (service_name, use_session) =
        resolve_uccd_dbus_target(custom_service.as_deref(), session_flag.as_deref());
    let conn = if let Some(existing) = existing_conn {
        existing.clone()
    } else if use_session {
        Connection::session()
            .await
            .map_err(|e| format!("failed to connect to D-Bus: {e}"))?
    } else {
        Connection::system()
            .await
            .map_err(|e| format!("failed to connect to D-Bus: {e}"))?
    };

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LightbarNotifyConfig {
    managed: bool,
    silent_mode: bool,
    ac_enabled: bool,
    bat_enabled: bool,
    type_c_enabled: bool,
    lid_logo_notify_enabled: bool,
    lid_logo_silent_mode: bool,
    lid_logo_respect_dnd: bool,
    lid_logo_ac_enabled: bool,
    lid_logo_bat_enabled: bool,
    lid_logo_type_c_enabled: bool,
}

impl Default for LightbarNotifyConfig {
    fn default() -> Self {
        Self {
            managed: false,
            silent_mode: false,
            ac_enabled: false,
            bat_enabled: false,
            type_c_enabled: false,
            lid_logo_notify_enabled: false,
            lid_logo_silent_mode: false,
            lid_logo_respect_dnd: true,
            lid_logo_ac_enabled: false,
            lid_logo_bat_enabled: false,
            lid_logo_type_c_enabled: false,
        }
    }
}

impl LightbarNotifyConfig {
    fn from_value(settings: &Value) -> Self {
        let managed = settings
            .get("managed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let silent_mode = settings
            .get("silent_mode")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let ps = settings.get("power_settings");
        let mode_enabled = |mode: &str| {
            ps.and_then(|p| p.get(mode))
                .and_then(|m| m.get("enabled"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        };
        let logo = settings.get("lid_logo");
        let lid_logo_notify_enabled = logo
            .and_then(|l| l.get("notify_enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let lid_logo_silent_mode = logo
            .and_then(|l| l.get("silent_mode"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let lid_logo_respect_dnd = logo
            .and_then(|l| l.get("respect_dnd"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let logo_base_enabled = logo
            .and_then(|l| l.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let logo_ps = logo.and_then(|l| l.get("power_settings"));
        let logo_mode_enabled = |mode: &str| {
            logo_ps
                .and_then(|p| p.get(mode))
                .and_then(|m| m.get("enabled"))
                .and_then(|v| v.as_bool())
                .unwrap_or(logo_base_enabled)
        };
        Self {
            managed,
            silent_mode,
            ac_enabled: mode_enabled("ac"),
            bat_enabled: mode_enabled("bat"),
            type_c_enabled: mode_enabled("type_c"),
            lid_logo_notify_enabled,
            lid_logo_silent_mode,
            lid_logo_respect_dnd,
            lid_logo_ac_enabled: logo_mode_enabled("ac"),
            lid_logo_bat_enabled: logo_mode_enabled("bat"),
            lid_logo_type_c_enabled: logo_mode_enabled("type_c"),
        }
    }

    fn front_enabled_for_mode(&self, mode: &str) -> bool {
        self.managed
            && !self.silent_mode
            && match mode {
                "ac" => self.ac_enabled,
                "bat" => self.bat_enabled,
                "type_c" => self.type_c_enabled,
                _ => false,
            }
    }

    fn enabled_for_mode(&self, mode: &str) -> bool {
        self.enabled_for_mode_with_dnd(mode, false)
    }

    fn enabled_for_mode_with_dnd(&self, mode: &str, inhibited: bool) -> bool {
        let front_active = self.front_enabled_for_mode(mode);
        let logo_active = self.lid_logo_notify_enabled
            && !self.lid_logo_silent_mode
            && match mode {
                "ac" => self.lid_logo_ac_enabled,
                "bat" => self.lid_logo_bat_enabled,
                "type_c" => self.lid_logo_type_c_enabled,
                _ => false,
            };
        if inhibited {
            // `TriggerLightbarNotification(dnd_active)` carries the DND state to `uccd` so the
            // front lightbar stays suppressed while an opted-out `lid_logo` (`respect_dnd == false`)
            // can still flash independently (#78).
            logo_active && !self.lid_logo_respect_dnd
        } else {
            front_active || logo_active
        }
    }
}

fn parse_policy_mode_value(val: &Value) -> String {
    val.get("current_mode")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            val.get("effective_source")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            val.get("real_power_source")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
fn lightbar_notify_enabled(settings: &Value, policy: &Value) -> bool {
    LightbarNotifyConfig::from_value(settings).enabled_for_mode(&parse_policy_mode_value(policy))
}

enum CompositorEvent {
    RefreshConfig {
        generation: u64,
        cfg: Option<Value>,
        offers_enabled: bool,
    },
    LidConfig {
        generation: u64,
        closed: bool,
        cfg: Option<Value>,
    },
}

struct SessionState {
    backend: RefreshBackend,
    drm_root: PathBuf,
    policy_source: String,
    policy_mode: Option<String>,
    lightbar_notify: Option<LightbarNotifyConfig>,
    refresh_mode: ucc_config::DisplayRefreshRateMode,
    requested_hz: i32,
    pending_refresh: Option<(u32, RefreshPlan)>,
    last_notified_refresh: Option<(String, String)>,
    last_forced_refresh: Option<(String, String)>,
    force_retry_attempts: u8,
    refresh_task: Option<tokio::task::JoinHandle<()>>,
    refresh_gen: u64,
    refresh_queued: bool,
    lid_task: Option<tokio::task::JoinHandle<()>>,
    lid_gen: u64,
    lid_cmd_task: Option<tokio::task::JoinHandle<()>>,
}

async fn plan_refresh_async(
    cfg: Value,
    policy_source: String,
    drm_root: PathBuf,
    requested_hz: i32,
) -> Option<RefreshPlan> {
    match tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || {
            RefreshAdvisor::plan(&cfg, &policy_source, &drm_root, requested_hz)
        }),
    )
    .await
    {
        Ok(Ok(plan)) => plan,
        Ok(Err(err)) => {
            warn!(error = %err, "RefreshAdvisor::plan blocking worker failed");
            None
        }
        Err(_) => {
            warn!("Timed out computing display refresh plan");
            None
        }
    }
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

    #[cfg(all(test, unix))]
    fn refresh_offers_enabled_for_path(&self, path: &Path) -> bool {
        refresh_apply::read_refresh_rate_notifications_pref(path)
    }

    fn schedule_refresh_check(
        &mut self,
        comp_tx: &tokio::sync::mpsc::UnboundedSender<CompositorEvent>,
    ) {
        if self.backend == RefreshBackend::Unsupported {
            return;
        }
        if self.refresh_mode == ucc_config::DisplayRefreshRateMode::Off || self.requested_hz <= 0 {
            self.refresh_queued = false;
            self.refresh_gen = self.refresh_gen.wrapping_add(1);
            if let Some(prev) = self.refresh_task.take() {
                prev.abort();
            }
            let _ = comp_tx.send(CompositorEvent::RefreshConfig {
                generation: self.refresh_gen,
                cfg: None,
                offers_enabled: false,
            });
            return;
        }
        if self.refresh_task.as_ref().is_some_and(|h| !h.is_finished()) {
            self.refresh_queued = true;
            return;
        }
        if let Some(_handle) = self.refresh_task.take() {
            tracing::debug!(
                "Previous refresh check task finished before comp_rx drained; clearing stale handle"
            );
        }
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        let generation = self.refresh_gen;
        let backend = self.backend;
        let mode = self.refresh_mode;
        let tx = comp_tx.clone();
        self.refresh_task = Some(tokio::spawn(async move {
            let offers_enabled = if mode == ucc_config::DisplayRefreshRateMode::Force {
                true
            } else {
                refresh_rate_notifications_enabled_async().await
            };
            let cfg = if offers_enabled {
                query_compositor_config(backend).await
            } else {
                None
            };
            if tx
                .send(CompositorEvent::RefreshConfig {
                    generation,
                    cfg,
                    offers_enabled,
                })
                .is_err()
            {
                tracing::debug!("Compositor event channel closed before RefreshConfig delivery");
            }
        }));
    }

    fn cancel_pending_lid_check(&mut self) {
        if let Some(prev) = self.lid_task.take() {
            prev.abort();
        }
        self.lid_gen = self.lid_gen.wrapping_add(1);
    }

    fn schedule_lid_check(
        &mut self,
        closed: bool,
        comp_tx: &tokio::sync::mpsc::UnboundedSender<CompositorEvent>,
    ) {
        self.cancel_pending_lid_check();
        let generation = self.lid_gen;
        let backend = self.backend;
        let tx = comp_tx.clone();
        self.lid_task = Some(tokio::spawn(async move {
            let cfg = query_compositor_config(backend).await;
            if tx
                .send(CompositorEvent::LidConfig {
                    generation,
                    closed,
                    cfg,
                })
                .is_err()
            {
                tracing::debug!("Compositor event channel closed before LidConfig delivery");
            }
        }));
    }

    #[cfg(test)]
    async fn apply_compositor_config_for_refresh(
        &mut self,
        cfg: Option<Value>,
        notif: Option<&NotificationsProxy<'_>>,
        shutdown_rx: Option<&watch::Receiver<bool>>,
    ) {
        let offers_enabled = refresh_rate_notifications_enabled_async().await;
        self.apply_compositor_config_for_refresh_with_pref(cfg, notif, shutdown_rx, offers_enabled)
            .await;
    }

    async fn apply_compositor_config_for_refresh_with_pref(
        &mut self,
        cfg: Option<Value>,
        notif: Option<&NotificationsProxy<'_>>,
        shutdown_rx: Option<&watch::Receiver<bool>>,
        offers_enabled: bool,
    ) -> Option<RefreshPlan> {
        if self.refresh_mode == ucc_config::DisplayRefreshRateMode::Off || self.requested_hz <= 0 {
            self.invalidate_pending_refresh(notif, shutdown_rx, true)
                .await;
            self.last_forced_refresh = None;
            return None;
        }
        if self.refresh_mode == ucc_config::DisplayRefreshRateMode::Force {
            self.invalidate_pending_refresh(notif, shutdown_rx, false)
                .await;
            let cfg = cfg?;
            self.force_retry_attempts = 0;
            let Some(plan) = plan_refresh_async(
                cfg,
                self.policy_source.clone(),
                self.drm_root.clone(),
                self.requested_hz,
            )
            .await
            else {
                self.last_forced_refresh = None;
                return None;
            };
            if RefreshAdvisor::apply_command_candidates_for_config(self.backend, &plan, false)
                .is_empty()
            {
                return None;
            }
            let key = (plan.output.clone(), plan.target_mode.clone());
            if self.last_forced_refresh.as_ref() == Some(&key) {
                return None;
            }
            self.last_forced_refresh = Some(key);
            return Some(plan);
        }
        if !offers_enabled {
            self.invalidate_pending_refresh(notif, shutdown_rx, true)
                .await;
            return None;
        }
        let Some(cfg) = cfg else {
            self.invalidate_pending_refresh(notif, shutdown_rx, true)
                .await;
            return None;
        };
        let Some(plan) = plan_refresh_async(
            cfg,
            self.policy_source.clone(),
            self.drm_root.clone(),
            self.requested_hz,
        )
        .await
        else {
            self.invalidate_pending_refresh(notif, shutdown_rx, true)
                .await;
            return None;
        };
        if RefreshAdvisor::apply_command_candidates_for_config(self.backend, &plan, false)
            .is_empty()
        {
            self.invalidate_pending_refresh(notif, shutdown_rx, true)
                .await;
            return None;
        }
        let key = (plan.output.clone(), plan.target_mode.clone());
        if self.last_notified_refresh.as_ref() == Some(&key) {
            return None;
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
        None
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
        while let Some(res) = bg_tasks.try_join_next() {
            if let Err(err) = res {
                if !err.is_cancelled() {
                    warn!("Background refresh task failed: {err}");
                }
            }
        }
        bg_tasks.spawn(async move {
            close_notify(notif.as_ref(), None, id).await;

            if !refresh_rate_notifications_enabled_async().await {
                warn!("Skipping stale refresh apply: refreshRateNotifications is disabled");
                return;
            }

            let rpc_timeout = rpc_timeout_duration();
            let (prof_res, policy_res) = tokio::join!(
                tokio::time::timeout(rpc_timeout, proxy.get_active_profile_json()),
                tokio::time::timeout(rpc_timeout, proxy.get_power_policy_json()),
            );
            let prof_raw = match prof_res {
                Ok(Ok(raw)) => raw,
                Ok(Err(err)) => {
                    warn!(error = ?err, "Aborting refresh apply: active profile re-query failed");
                    return;
                }
                Err(_) => {
                    warn!("Aborting refresh apply: active profile re-query timed out");
                    return;
                }
            };
            let policy_raw = match policy_res {
                Ok(Ok(raw)) => raw,
                Ok(Err(err)) => {
                    warn!(error = ?err, "Aborting refresh apply: power policy re-query failed");
                    return;
                }
                Err(_) => {
                    warn!("Aborting refresh apply: power policy re-query timed out");
                    return;
                }
            };
            if parse_non_empty_json_object(&prof_raw).is_none()
                || parse_non_empty_json_object(&policy_raw).is_none()
            {
                warn!("Aborting refresh apply: uccd returned empty/unreadable profile or power policy JSON");
                return;
            }
            let (mode, requested_hz) = parse_refresh_policy(&prof_raw);
            if mode == ucc_config::DisplayRefreshRateMode::Off || requested_hz <= 0 {
                warn!("Skipping stale refresh apply: profile refresh mode disabled");
                return;
            }
            let policy_source = parse_policy_source(&policy_raw);

            let Some(cfg) = query_compositor_config(backend).await else {
                warn!("Aborting refresh apply: compositor query failed");
                return;
            };
            let Some(fresh_plan) =
                plan_refresh_async(cfg, policy_source, drm_root, requested_hz).await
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
            let _ = apply_refresh_plan_on_compositor(backend, fresh_plan).await;
        });
    }
}

#[cfg(unix)]
use ucc_dbus::install_shutdown_watch as shared_install_shutdown_watch;
#[cfg(test)]
use ucc_dbus::MAX_RPC_TIMEOUT_MS;
use ucc_dbus::{parse_clamped_timeout_ms, DEFAULT_READ_RPC_TIMEOUT, DEFAULT_WRITE_RPC_TIMEOUT};

const MAX_HEALTH_POLL_MS: u64 = 3_600_000;

fn parse_rpc_timeout_duration(raw: Option<&str>) -> Duration {
    parse_clamped_timeout_ms(raw, DEFAULT_READ_RPC_TIMEOUT)
}

fn rpc_timeout_duration() -> Duration {
    static CACHED: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        parse_rpc_timeout_duration(std::env::var("UCC_DBUS_TIMEOUT_MS").ok().as_deref())
    })
}

fn parse_write_rpc_timeout_duration(raw: Option<&str>) -> Duration {
    parse_clamped_timeout_ms(raw, DEFAULT_WRITE_RPC_TIMEOUT)
}

fn parse_health_poll_ms(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&ms| ms >= 50)
        .map(|ms| ms.min(MAX_HEALTH_POLL_MS))
        .unwrap_or(10_000)
}

fn write_rpc_timeout_duration() -> Duration {
    static CACHED: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        parse_write_rpc_timeout_duration(std::env::var("UCC_DBUS_WRITE_TIMEOUT_MS").ok().as_deref())
    })
}

fn install_shutdown_watch() -> (watch::Receiver<bool>, tokio::task::JoinHandle<()>) {
    #[cfg(unix)]
    {
        let (_tx, rx, task) = shared_install_shutdown_watch("ucc-session-agent");
        (rx, task)
    }
    #[cfg(not(unix))]
    {
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            if let Err(err) = tokio::signal::ctrl_c().await {
                warn!("ucc-session-agent: failed to wait for Ctrl-C signal: {err}");
                std::future::pending::<()>().await;
            }
            let _ = tx.send(true);
        });
        (rx, task)
    }
}

#[derive(Debug)]
enum RpcCallError<E> {
    Timeout,
    Call(E),
}

impl RpcCallError<zbus::Error> {
    fn is_access_denied(&self) -> bool {
        matches!(self, Self::Call(err) if ucc_dbus::is_access_denied(err))
    }

    fn is_unknown_method(&self) -> bool {
        matches!(self, Self::Call(err) if ucc_dbus::is_unknown_method(err))
    }
}

async fn run_rpc_with_timeout_or_shutdown<F, T, E>(
    shutdown_rx: &watch::Receiver<bool>,
    timeout: Duration,
    fut: F,
) -> Option<Result<T, RpcCallError<E>>>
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
            Ok(Err(e)) => Some(Err(RpcCallError::Call(e))),
            Err(_) => Some(Err(RpcCallError::Timeout)),
        }
    }
}

async fn run_rpc_or_shutdown<F, T, E>(
    shutdown_rx: &watch::Receiver<bool>,
    fut: F,
) -> Option<Result<T, RpcCallError<E>>>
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

async fn resolve_bus_name_owner(
    conn: &Connection,
    dest: zbus::names::BusName<'_>,
    shutdown_rx: &watch::Receiver<bool>,
) -> Option<Result<String, RpcCallError<zbus::Error>>> {
    let dbus_proxy = match run_rpc_or_shutdown(
        shutdown_rx,
        zbus::fdo::DBusProxy::builder(conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build(),
    )
    .await
    {
        None => return None,
        Some(Ok(p)) => p,
        Some(Err(err)) => return Some(Err(err)),
    };
    match run_rpc_or_shutdown(shutdown_rx, dbus_proxy.get_name_owner(dest)).await {
        None => None,
        Some(Ok(owner)) => Some(Ok(owner.as_str().to_string())),
        Some(Err(RpcCallError::Call(err))) => Some(Err(RpcCallError::Call(zbus::Error::from(err)))),
        Some(Err(RpcCallError::Timeout)) => Some(Err(RpcCallError::Timeout)),
    }
}

fn parse_non_empty_json_object(raw: &str) -> Option<Value> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) if !map.is_empty() => Some(Value::Object(map)),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HydrateResult {
    any_ok: bool,
    power_changed: bool,
    refresh_invalidated: bool,
    policy_ok: bool,
    profile_ok: bool,
    dev_settings_ok: bool,
    lightbar_ok: bool,
}

async fn hydrate_uccd_state(
    proxy: &UccdProxy<'_>,
    shutdown_rx: &watch::Receiver<bool>,
    power_alert: &mut PowerSourceAlertState,
    lid_handler: &mut LidDisplayHandler,
    state: &mut SessionState,
) -> Option<HydrateResult> {
    let (policy_res, dev_settings_res, prof_res, lightbar_res) = tokio::join!(
        run_rpc_or_shutdown(shutdown_rx, proxy.get_power_policy_json()),
        run_rpc_or_shutdown(shutdown_rx, proxy.get_power_device_settings_json()),
        run_rpc_or_shutdown(shutdown_rx, proxy.get_active_profile_json()),
        run_rpc_or_shutdown(shutdown_rx, proxy.get_lightbar_settings_json()),
    );
    let mut result = HydrateResult::default();
    match policy_res {
        None => return None,
        Some(Ok(policy_raw)) => {
            result.any_ok = true;
            if let Some(policy_val) = parse_non_empty_json_object(&policy_raw) {
                result.policy_ok = true;
                state.policy_mode = Some(parse_policy_mode_value(&policy_val));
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
            }
        }
        Some(Err(err)) => debug!(error = ?err, "Failed to hydrate power policy from uccd"),
    }
    match dev_settings_res {
        None => return None,
        Some(Ok(dev_settings_raw)) => {
            result.any_ok = true;
            if parse_non_empty_json_object(&dev_settings_raw).is_some() {
                result.dev_settings_ok = true;
                lid_handler.device_settings_changed(&dev_settings_raw);
            }
        }
        Some(Err(err)) => debug!(error = ?err, "Failed to hydrate power device settings from uccd"),
    }
    match prof_res {
        None => return None,
        Some(Ok(prof_raw)) => {
            result.any_ok = true;
            if parse_non_empty_json_object(&prof_raw).is_some() {
                result.profile_ok = true;
                lid_handler.active_profile_changed(&prof_raw);
                let (new_mode, new_hz) = parse_refresh_policy(&prof_raw);
                if new_mode != state.refresh_mode || new_hz != state.requested_hz {
                    state.refresh_mode = new_mode;
                    state.requested_hz = new_hz;
                    state.last_forced_refresh = None;
                    state.force_retry_attempts = 0;
                    result.refresh_invalidated = true;
                }
            }
        }
        Some(Err(err)) => debug!(error = ?err, "Failed to hydrate active profile from uccd"),
    }
    match lightbar_res {
        None => return None,
        Some(Ok(lightbar_raw)) => {
            result.any_ok = true;
            if let Some(val) = parse_non_empty_json_object(&lightbar_raw) {
                result.lightbar_ok = true;
                state.lightbar_notify = Some(LightbarNotifyConfig::from_value(&val));
            }
        }
        Some(Err(err)) => debug!(error = ?err, "Failed to hydrate lightbar settings from uccd"),
    }
    Some(result)
}

fn write_stderr_line(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

fn write_stdout_line(line: &str) -> i32 {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    if let Err(err) = writeln!(stdout, "{line}") {
        if err.kind() != std::io::ErrorKind::BrokenPipe {
            write_stderr_line(&format!(
                "ucc-session-agent: failed writing to stdout: {err}"
            ));
            return 1;
        }
    }
    0
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        let code = write_stdout_line(&format!("ucc-session-agent {}", env!("CARGO_PKG_VERSION")));
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        let code = write_stdout_line("UCC desktop notification relay and KDE/Hyprland display-refresh suggestions. No notification content is retained.");
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }
    if ucc_config::is_read_only_preview() {
        let code = write_stdout_line("Session relay disabled in read-only preview.");
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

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
            write_stderr_line(&format!(
                "Error: failed to acquire single-instance lock: {err}"
            ));
            shutdown_task.abort();
            std::process::exit(1);
        }
    };

    if *shutdown_rx.borrow() {
        shutdown_task.abort();
        return;
    }

    let mut session_conn = match run_rpc_or_shutdown(&shutdown_rx, Connection::session()).await {
        None => {
            shutdown_task.abort();
            return;
        }
        Some(Ok(c)) => Some(c),
        Some(Err(err)) => {
            debug!(error = ?err, "Initial session D-Bus connection failed");
            None
        }
    };
    let own_bus_name = session_conn
        .as_ref()
        .and_then(|c| c.unique_name().map(|n| n.as_str().to_string()));

    let use_lid_session =
        use_session_bus_for_lid(std::env::var("UCC_LID_BUS_SESSION").ok().as_deref());
    let mut lid_conn = if use_lid_session {
        session_conn.clone()
    } else {
        match run_rpc_or_shutdown(&shutdown_rx, Connection::system()).await {
            None => {
                shutdown_task.abort();
                return;
            }
            Some(Ok(c)) => Some(c),
            Some(Err(err)) => {
                debug!(error = ?err, "Initial system D-Bus connection failed");
                None
            }
        }
    };

    let backend = RefreshBackend::detect_from_env();
    let mut driver_alert = DriverAlertState::default();
    let mut power_alert = PowerSourceAlertState::default();
    let mut lid_handler = LidDisplayHandler::new(backend);
    let mut lid_seeded = false;
    let mut parser = NotificationMonitorParser::new(own_bus_name);

    let (comp_tx, mut comp_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = SessionState {
        backend,
        drm_root: drm_root_from_env(),
        policy_source: "ac".to_string(),
        policy_mode: None,
        lightbar_notify: None,
        refresh_mode: ucc_config::DisplayRefreshRateMode::Off,
        requested_hz: 0,
        pending_refresh: None,
        last_notified_refresh: None,
        last_forced_refresh: None,
        force_retry_attempts: 0,
        refresh_task: None,
        refresh_gen: 0,
        refresh_queued: false,
        lid_task: None,
        lid_gen: 0,
        lid_cmd_task: None,
    };
    let mut bg_tasks: JoinSet<()> = JoinSet::new();

    // Notifications D-Bus service state + owner-change reconnect tracking.
    let mut notif_proxy: Option<NotificationsProxy<'static>> = None;
    let mut action_stream = None;
    let mut closed_stream = None;
    let mut notif_owner_stream = None;
    let mut notif_owner: Option<String> = None;
    let mut notif_backoff =
        ExponentialBackoff::new(Duration::from_millis(250), Duration::from_secs(15));
    let mut notif_reconnect_at: Option<tokio::time::Instant> = None;
    let mut notif_connected_at: Option<Instant> = None;

    macro_rules! connect_notifications {
        ($on_shutdown:expr) => {{
            if session_conn.is_none() {
                match run_rpc_or_shutdown(&shutdown_rx, Connection::session()).await {
                    None => $on_shutdown,
                    Some(Ok(c)) => {
                        parser.set_own_bus_name(c.unique_name().map(|n| n.as_str().to_string()));
                        session_conn = Some(c);
                    }
                    Some(Err(err)) => {
                        debug!(error = ?err, "Failed to connect to session bus for notifications");
                    }
                }
            }
            let mut connected = false;
            let mut drop_conn = false;
            if let Some(ref sc) = session_conn {
                match run_rpc_or_shutdown(
                    &shutdown_rx,
                    NotificationsProxy::builder(sc)
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build(),
                )
                .await
                {
                    None => $on_shutdown,
                    Some(Ok(np)) => {
                        let (action_res, closed_res, own_res) = tokio::join!(
                            run_rpc_or_shutdown(&shutdown_rx, np.receive_action_invoked()),
                            run_rpc_or_shutdown(&shutdown_rx, np.receive_notification_closed()),
                            run_rpc_or_shutdown(&shutdown_rx, np.inner().receive_owner_changed()),
                        );
                        let a_stream = match action_res {
                            None => $on_shutdown,
                            Some(Ok(s)) => Some(s),
                            Some(Err(err)) => {
                                debug!(error = ?err, "Failed to subscribe to notification ActionInvoked signal");
                                None
                            }
                        };
                        let c_stream = match closed_res {
                            None => $on_shutdown,
                            Some(Ok(s)) => Some(s),
                            Some(Err(err)) => {
                                debug!(error = ?err, "Failed to subscribe to notification NotificationClosed signal");
                                None
                            }
                        };
                        let o_stream = match own_res {
                            None => $on_shutdown,
                            Some(Ok(s)) => Some(s),
                            Some(Err(err)) => {
                                debug!(error = ?err, "Failed to subscribe to notification owner_changed signal");
                                None
                            }
                        };
                        if a_stream.is_some() && c_stream.is_some() && o_stream.is_some() {
                            match resolve_bus_name_owner(
                                sc,
                                np.inner().destination().clone(),
                                &shutdown_rx,
                            )
                            .await
                            {
                                None => $on_shutdown,
                                Some(Ok(owner_name)) => {
                                    notif_proxy = Some(np);
                                    action_stream = a_stream;
                                    closed_stream = c_stream;
                                    notif_owner_stream = o_stream;
                                    notif_owner = Some(owner_name);
                                    notif_connected_at = Some(monotonic_now());
                                    connected = true;
                                }
                                Some(Err(err)) => {
                                    debug!(error = ?err, "Failed to resolve notifications service owner");
                                }
                            }
                        } else {
                            drop_conn = true;
                        }
                    }
                    Some(Err(err)) => {
                        debug!(error = ?err, "Failed to build Notifications D-Bus proxy");
                        if !err.is_access_denied() {
                            drop_conn = true;
                        }
                    }
                }
            }
            if !connected {
                if drop_conn {
                    session_conn = None;
                    parser.set_own_bus_name(None);
                    if use_lid_session {
                        lid_conn = None;
                    }
                }
                let delay = notif_backoff.next_delay();
                notif_reconnect_at = Some(tokio::time::Instant::now() + delay);
            }
        }};
    }

    // login1 and UPower D-Bus service states + owner-change reconnect tracking.
    let mut login_proxy: Option<LoginManagerProxy<'static>> = None;
    let mut lid_closed_stream = None;
    let mut sleep_stream = None;
    let mut login_owner_stream = None;
    let mut login_owner: Option<String> = None;
    let mut login1_active = false;
    let mut login_backoff =
        ExponentialBackoff::new(Duration::from_millis(250), Duration::from_secs(15));
    let mut login_reconnect_at: Option<tokio::time::Instant> = None;
    let mut login_connected_at: Option<Instant> = None;

    let mut upower_proxy: Option<UPowerProxy<'static>> = None;
    let mut upower_lid_stream = None;
    let mut upower_owner_stream = None;
    let mut upower_owner: Option<String> = None;
    let mut upower_backoff =
        ExponentialBackoff::new(Duration::from_millis(250), Duration::from_secs(15));
    let mut upower_reconnect_at: Option<tokio::time::Instant> = None;
    let mut upower_connected_at: Option<Instant> = None;

    macro_rules! ensure_lid_conn {
        ($on_shutdown:expr) => {{
            if lid_conn.is_none() {
                if use_lid_session {
                    if session_conn.is_none() {
                        match run_rpc_or_shutdown(&shutdown_rx, Connection::session()).await {
                            None => $on_shutdown,
                            Some(Ok(c)) => {
                                parser.set_own_bus_name(
                                    c.unique_name().map(|n| n.as_str().to_string()),
                                );
                                session_conn = Some(c);
                            }
                            Some(Err(err)) => {
                                debug!(error = ?err, "Failed to connect to session bus for lid monitoring");
                            }
                        }
                    }
                    lid_conn = session_conn.clone();
                } else {
                    match run_rpc_or_shutdown(&shutdown_rx, Connection::system()).await {
                        None => $on_shutdown,
                        Some(Ok(c)) => {
                            lid_conn = Some(c);
                        }
                        Some(Err(err)) => {
                            debug!(error = ?err, "Failed to connect to system bus for lid monitoring");
                        }
                    }
                }
            }
        }};
    }

    macro_rules! deactivate_upower {
        () => {{
            upower_proxy = None;
            upower_lid_stream = None;
            upower_owner_stream = None;
            upower_owner = None;
            upower_reconnect_at = None;
        }};
    }

    macro_rules! connect_login1 {
        ($on_shutdown:expr) => {{
            ensure_lid_conn!($on_shutdown);
            let mut connected = false;
            let mut drop_conn = false;
            if let Some(ref lc) = lid_conn {
                match run_rpc_or_shutdown(
                    &shutdown_rx,
                    LoginManagerProxy::builder(lc)
                        .cache_properties(zbus::proxy::CacheProperties::Lazily)
                        .build(),
                )
                .await
                {
                    None => $on_shutdown,
                    Some(Ok(lp)) => {
                        let (lid_res, slp_res, own_res) = tokio::join!(
                            run_future_or_shutdown(&shutdown_rx, lp.receive_lid_closed_changed()),
                            run_rpc_or_shutdown(&shutdown_rx, lp.receive_prepare_for_sleep()),
                            run_rpc_or_shutdown(&shutdown_rx, lp.inner().receive_owner_changed()),
                        );
                        let l_stream = match lid_res {
                            None => $on_shutdown,
                            Some(Ok(s)) => Some(s),
                            Some(Err(err)) => {
                                debug!(error = ?err, "Failed to subscribe to login1 LidClosed signal");
                                None
                            }
                        };
                        let s_stream = match slp_res {
                            None => $on_shutdown,
                            Some(Ok(s)) => Some(s),
                            Some(Err(err)) => {
                                debug!(error = ?err, "Failed to subscribe to login1 PrepareForSleep signal");
                                None
                            }
                        };
                        let o_stream = match own_res {
                            None => $on_shutdown,
                            Some(Ok(s)) => Some(s),
                            Some(Err(err)) => {
                                debug!(error = ?err, "Failed to subscribe to login1 owner changes");
                                None
                            }
                        };
                        if l_stream.is_some() && s_stream.is_some() && o_stream.is_some() {
                            match resolve_bus_name_owner(
                                lc,
                                lp.inner().destination().clone(),
                                &shutdown_rx,
                            )
                            .await
                            {
                                None => $on_shutdown,
                                Some(Ok(owner_name)) => {
                                    match run_rpc_or_shutdown(&shutdown_rx, lp.lid_closed()).await {
                                        None => $on_shutdown,
                                        Some(Ok(closed)) => {
                                            login1_active = true;
                                            if !lid_seeded {
                                                let _ =
                                                    lid_handler.on_lid_state_changed(closed, &[]);
                                                lid_seeded = true;
                                            } else if closed != lid_handler.is_lid_closed() {
                                                state.schedule_lid_check(closed, &comp_tx);
                                            } else {
                                                state.cancel_pending_lid_check();
                                            }
                                        }
                                        Some(Err(err)) => {
                                            tracing::debug!(
                                                error = ?err,
                                                "login1 initial LidClosed query failed"
                                            );
                                        }
                                    }
                                    login_proxy = Some(lp);
                                    lid_closed_stream = l_stream;
                                    sleep_stream = s_stream;
                                    login_owner_stream = o_stream;
                                    login_owner = Some(owner_name);
                                    login_connected_at = Some(monotonic_now());
                                    if login1_active {
                                        deactivate_upower!();
                                    }
                                    connected = true;
                                }
                                Some(Err(err)) => {
                                    tracing::warn!(
                                        error = ?err,
                                        "login1 get_name_owner failed during connect"
                                    );
                                }
                            }
                        } else {
                            drop_conn = true;
                        }
                    }
                    Some(Err(err)) => {
                        debug!(error = ?err, "Failed to build login1 D-Bus proxy");
                        if !err.is_access_denied() {
                            drop_conn = true;
                        }
                    }
                }
            }
            if !connected {
                if drop_conn {
                    lid_conn = None;
                    if use_lid_session {
                        session_conn = None;
                        parser.set_own_bus_name(None);
                    }
                }
                login1_active = false;
                let delay = login_backoff.next_delay();
                login_reconnect_at = Some(tokio::time::Instant::now() + delay);
            }
        }};
    }

    macro_rules! connect_upower {
        ($on_shutdown:expr) => {{
            ensure_lid_conn!($on_shutdown);
            let mut connected = false;
            let mut drop_conn = false;
            if let Some(ref lc) = lid_conn {
                match run_rpc_or_shutdown(
                    &shutdown_rx,
                    UPowerProxy::builder(lc)
                        .cache_properties(zbus::proxy::CacheProperties::Lazily)
                        .build(),
                )
                .await
                {
                    None => $on_shutdown,
                    Some(Ok(up)) => {
                        let (lid_res, own_res) = tokio::join!(
                            run_future_or_shutdown(
                                &shutdown_rx,
                                up.receive_lid_is_closed_changed()
                            ),
                            run_rpc_or_shutdown(&shutdown_rx, up.inner().receive_owner_changed()),
                        );
                        let l_stream = match lid_res {
                            None => $on_shutdown,
                            Some(Ok(s)) => Some(s),
                            Some(Err(err)) => {
                                debug!(error = ?err, "Failed to subscribe to UPower LidIsClosed signal");
                                None
                            }
                        };
                        let o_stream = match own_res {
                            None => $on_shutdown,
                            Some(Ok(s)) => Some(s),
                            Some(Err(err)) => {
                                debug!(error = ?err, "Failed to subscribe to UPower owner changes");
                                None
                            }
                        };
                        if l_stream.is_some() && o_stream.is_some() {
                            match resolve_bus_name_owner(
                                lc,
                                up.inner().destination().clone(),
                                &shutdown_rx,
                            )
                            .await
                            {
                                None => $on_shutdown,
                                Some(Ok(owner_name)) => {
                                    if !login1_active {
                                        match run_rpc_or_shutdown(&shutdown_rx, up.lid_is_closed())
                                            .await
                                        {
                                            None => $on_shutdown,
                                            Some(Ok(closed)) => {
                                                if !lid_seeded {
                                                    let _ = lid_handler
                                                        .on_lid_state_changed(closed, &[]);
                                                    lid_seeded = true;
                                                } else if closed != lid_handler.is_lid_closed() {
                                                    state.schedule_lid_check(closed, &comp_tx);
                                                } else {
                                                    state.cancel_pending_lid_check();
                                                }
                                            }
                                            Some(Err(err)) => {
                                                tracing::debug!(
                                                    error = ?err,
                                                    "UPower initial LidIsClosed query failed"
                                                );
                                            }
                                        }
                                    }
                                    upower_proxy = Some(up);
                                    upower_lid_stream = l_stream;
                                    upower_owner_stream = o_stream;
                                    upower_owner = Some(owner_name);
                                    upower_connected_at = Some(monotonic_now());
                                    connected = true;
                                }
                                Some(Err(err)) => {
                                    tracing::warn!(
                                        error = ?err,
                                        "UPower get_name_owner failed during connect"
                                    );
                                }
                            }
                        } else {
                            drop_conn = true;
                        }
                    }
                    Some(Err(err)) => {
                        debug!(error = ?err, "Failed to build UPower D-Bus proxy");
                        if !err.is_access_denied() {
                            drop_conn = true;
                        }
                    }
                }
            }
            if !connected {
                if drop_conn {
                    lid_conn = None;
                    if use_lid_session {
                        session_conn = None;
                        parser.set_own_bus_name(None);
                    }
                }
                let delay = upower_backoff.next_delay();
                upower_reconnect_at = Some(tokio::time::Instant::now() + delay);
            }
        }};
    }

    connect_notifications!({
        shutdown_task.abort();
        return;
    });
    connect_login1!({
        shutdown_task.abort();
        return;
    });
    if !login1_active {
        connect_upower!({
            shutdown_task.abort();
            return;
        });
    }

    let uccd_use_session = resolve_uccd_dbus_target(
        std::env::var("UCCD_DBUS_SERVICE").ok().as_deref(),
        std::env::var("UCCD_DBUS_SESSION").ok().as_deref(),
    )
    .1;
    let mut uccd_conn: Option<(Connection, UccdProxy<'static>)> = None;
    let mut profile_stream = None;
    let mut policy_stream = None;
    let mut dev_status_stream = None;
    let mut lightbar_stream = None;
    let mut owner_stream = None;
    let mut uccd_owner: Option<String> = None;
    let mut uccd_backoff =
        ExponentialBackoff::new(Duration::from_millis(250), Duration::from_secs(15));
    let mut uccd_reconnect_at: Option<tokio::time::Instant> = None;
    let mut uccd_connected_at: Option<Instant> = None;
    let mut host_sleeping = false;
    let mut consecutive_rpc_errors: u32 = 0;
    let mut policy_dirty = false;
    let mut profile_dirty = false;
    let mut dev_settings_dirty = false;
    let mut lightbar_dirty = false;

    macro_rules! drop_shared_uccd_conn {
        () => {{
            if uccd_use_session {
                session_conn = None;
                parser.set_own_bus_name(None);
                notif_proxy = None;
                action_stream = None;
                closed_stream = None;
                notif_owner_stream = None;
                notif_owner = None;
                if notif_reconnect_at.is_none() {
                    notif_reconnect_at =
                        Some(tokio::time::Instant::now() + notif_backoff.next_delay());
                }
                if use_lid_session {
                    lid_conn = None;
                    login1_active = false;
                    login_proxy = None;
                    lid_closed_stream = None;
                    sleep_stream = None;
                    login_owner_stream = None;
                    login_owner = None;
                    upower_proxy = None;
                    upower_lid_stream = None;
                    upower_owner_stream = None;
                    upower_owner = None;
                    if login_reconnect_at.is_none() {
                        login_reconnect_at =
                            Some(tokio::time::Instant::now() + login_backoff.next_delay());
                    }
                    if upower_reconnect_at.is_none() {
                        upower_reconnect_at =
                            Some(tokio::time::Instant::now() + upower_backoff.next_delay());
                    }
                }
            } else if !use_lid_session {
                lid_conn = None;
                login1_active = false;
                login_proxy = None;
                lid_closed_stream = None;
                sleep_stream = None;
                login_owner_stream = None;
                login_owner = None;
                upower_proxy = None;
                upower_lid_stream = None;
                upower_owner_stream = None;
                upower_owner = None;
                if login_reconnect_at.is_none() {
                    login_reconnect_at =
                        Some(tokio::time::Instant::now() + login_backoff.next_delay());
                }
                if upower_reconnect_at.is_none() {
                    upower_reconnect_at =
                        Some(tokio::time::Instant::now() + upower_backoff.next_delay());
                }
            }
        }};
    }

    macro_rules! subscribe_uccd_streams {
        ($conn:expr, $proxy:expr, $on_shutdown:expr) => {{
            // Resolve D-Bus owner strictly BEFORE subscribing or sending RPCs so we never
            // auto-activate a stopped uccd.service (`W2-P0-04`).
            match resolve_bus_name_owner(
                &$conn,
                $proxy.inner().destination().clone(),
                &shutdown_rx,
            )
            .await
            {
                None => $on_shutdown,
                Some(Err(err)) => {
                    warn!(error = ?err, "Failed or timed out resolving uccd D-Bus owner");
                    Err(false)
                }
                Some(Ok(owner)) => {
                    let (p_res, pol_res, dev_res, lb_res, own_res) = tokio::join!(
                        run_rpc_or_shutdown(&shutdown_rx, $proxy.receive_profile_changed()),
                        run_rpc_or_shutdown(&shutdown_rx, $proxy.receive_power_policy_changed()),
                        run_rpc_or_shutdown(&shutdown_rx, $proxy.receive_power_device_status_changed()),
                        run_rpc_or_shutdown(&shutdown_rx, $proxy.receive_lightbar_settings_changed()),
                        run_rpc_or_shutdown(&shutdown_rx, $proxy.inner().receive_owner_changed()),
                    );
                    let mut sub_ok = true;
                    let p_stream = match p_res {
                        None => $on_shutdown,
                        Some(Ok(s)) => Some(s),
                        Some(Err(err)) => {
                            warn!(error = ?err, "Failed or timed out subscribing to ProfileChanged");
                            sub_ok = false;
                            None
                        }
                    };
                    let pol_stream = match pol_res {
                        None => $on_shutdown,
                        Some(Ok(s)) => Some(s),
                        Some(Err(err)) => {
                            warn!(error = ?err, "Failed or timed out subscribing to PowerPolicyChanged");
                            sub_ok = false;
                            None
                        }
                    };
                    let dev_stream = match dev_res {
                        None => $on_shutdown,
                        Some(Ok(s)) => Some(s),
                        Some(Err(err)) => {
                            warn!(error = ?err, "Failed or timed out subscribing to PowerDeviceStatusChanged");
                            sub_ok = false;
                            None
                        }
                    };
                    let lb_stream = match lb_res {
                        None => $on_shutdown,
                        Some(Ok(s)) => Some(s),
                        Some(Err(err)) => {
                            warn!(error = ?err, "Failed or timed out subscribing to LightbarSettingsChanged");
                            sub_ok = false;
                            None
                        }
                    };
                    let own_stream = match own_res {
                        None => $on_shutdown,
                        Some(Ok(s)) => Some(s),
                        Some(Err(err)) => {
                            warn!(error = ?err, "Failed or timed out subscribing to uccd owner changes");
                            sub_ok = false;
                            None
                        }
                    };
                    if !sub_ok {
                        Err(true)
                    } else {
                        Ok((p_stream, pol_stream, dev_stream, lb_stream, own_stream, Some(owner)))
                    }
                }
            }
        }};
    }

    // Initial connection attempt (non-fatal: schedules reconnect on failure instead of exit(2)).
    let initial_existing_uccd_conn = if uccd_use_session {
        session_conn.as_ref()
    } else if !use_lid_session {
        lid_conn.as_ref()
    } else {
        None
    };
    let initial_connect_res =
        run_rpc_or_shutdown(&shutdown_rx, connect_uccd(initial_existing_uccd_conn)).await;
    match initial_connect_res {
        None => {
            shutdown_task.abort();
            return;
        }
        Some(Ok((conn, proxy))) => {
            if uccd_use_session && session_conn.is_none() {
                parser.set_own_bus_name(conn.unique_name().map(|n| n.as_str().to_string()));
                session_conn = Some(conn.clone());
                if use_lid_session {
                    lid_conn = session_conn.clone();
                }
            } else if !uccd_use_session && !use_lid_session && lid_conn.is_none() {
                lid_conn = Some(conn.clone());
            }
            match subscribe_uccd_streams!(conn, proxy, {
                shutdown_task.abort();
                return;
            }) {
                Ok((p_stream, pol_stream, dev_stream, lb_stream, own_stream, owner_name)) => {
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
                            lightbar_stream = lb_stream;
                            owner_stream = own_stream;
                            uccd_owner = owner_name;
                            uccd_conn = Some((conn, proxy));
                            uccd_connected_at = Some(monotonic_now());
                            policy_dirty = !hr.policy_ok;
                            profile_dirty = !hr.profile_ok;
                            dev_settings_dirty = !hr.dev_settings_ok;
                            lightbar_dirty = !hr.lightbar_ok;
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
                }
                Err(drop_conn) => {
                    if drop_conn {
                        drop_shared_uccd_conn!();
                    }
                    let delay = uccd_backoff.next_delay();
                    warn!(
                        "Failed to subscribe to uccd signals at startup; retrying in {:?}",
                        delay
                    );
                    uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
                }
            }
        }
        Some(Err(err)) => {
            drop_shared_uccd_conn!();
            let delay = uccd_backoff.next_delay();
            warn!(
                error = ?err,
                "Failed to connect to uccd D-Bus service at startup; retrying in {:?}",
                delay
            );
            uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
        }
    }

    if uccd_conn.is_some() {
        state.schedule_refresh_check(&comp_tx);
    }

    let health_poll_ms = parse_health_poll_ms(std::env::var("UCC_HEALTH_POLL_MS").ok().as_deref());
    let mut health_tick = tokio::time::interval(Duration::from_millis(health_poll_ms));
    health_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut state_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(5),
        Duration::from_secs(5),
    );
    state_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    macro_rules! mark_state_dirty {
        ($flag:ident) => {{
            let was_dirty = policy_dirty || profile_dirty || dev_settings_dirty || lightbar_dirty;
            $flag = true;
            if !was_dirty {
                state_tick.reset();
            }
        }};
    }
    let mut power_notice_deadline: Option<tokio::time::Instant> = None;

    let spawn_monitor =
        || -> std::io::Result<(tokio::process::Child, tokio::process::ChildStdout)> {
            let mut cmd = Command::new("dbus-monitor");
            cmd.args([
                "--session",
                "type='method_call',interface='org.freedesktop.Notifications',member='Notify'",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
            #[cfg(unix)]
            cmd.process_group(0);
            let mut child = cmd.spawn()?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| std::io::Error::other("dbus-monitor stdout unavailable"))?;
            Ok((child, stdout))
        };
    async fn kill_monitor_child(mut child: tokio::process::Child) {
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            if pid > 0 && pid <= i32::MAX as u32 {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
    }

    let mut monitor_backoff =
        ExponentialBackoff::new(Duration::from_secs(1), Duration::from_secs(60));
    let (mut monitor_state, mut monitor_started_at, mut restart_at) = match spawn_monitor() {
        Ok(state) => (Some(state), Some(monotonic_now()), None),
        Err(err) => {
            let delay = monitor_backoff.next_delay();
            warn!(error = %err, "Failed to spawn dbus-monitor; retrying in {:?}", delay);
            (None, None, Some(tokio::time::Instant::now() + delay))
        }
    };
    let mut buf = [0u8; 4096];
    let mut lightbar_task: Option<tokio::task::JoinHandle<()>> = None;
    type RpcPollItem = Option<Result<String, RpcCallError<zbus::Error>>>;
    type StatePollTuple = (
        Option<RpcPollItem>,
        Option<RpcPollItem>,
        Option<RpcPollItem>,
        Option<RpcPollItem>,
    );
    let mut health_task: Option<tokio::task::JoinHandle<RpcPollItem>> = None;
    let mut alert_notify_task: Option<tokio::task::JoinHandle<(u64, Option<u32>)>> = None;
    let mut state_poll_task: Option<tokio::task::JoinHandle<StatePollTuple>> = None;

    macro_rules! disconnect_notifications {
        ($reason:expr, $drop_conn:expr) => {{
            if notif_proxy.is_some() {
                warn!("{}; scheduling notifications reconnect", $reason);
            }
            if notif_connected_at
                .take()
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(5))
            {
                notif_backoff.reset();
            }
            notif_proxy = None;
            action_stream = None;
            closed_stream = None;
            notif_owner_stream = None;
            notif_owner = None;
            if $drop_conn {
                session_conn = None;
                parser.set_own_bus_name(None);
                if use_lid_session {
                    lid_conn = None;
                    login1_active = false;
                    login_proxy = None;
                    lid_closed_stream = None;
                    sleep_stream = None;
                    login_owner_stream = None;
                    login_owner = None;
                    if login_reconnect_at.is_none() {
                        login_reconnect_at =
                            Some(tokio::time::Instant::now() + login_backoff.next_delay());
                    }
                    upower_proxy = None;
                    upower_lid_stream = None;
                    upower_owner_stream = None;
                    upower_owner = None;
                    if upower_reconnect_at.is_none() {
                        upower_reconnect_at =
                            Some(tokio::time::Instant::now() + upower_backoff.next_delay());
                    }
                }
            }
            driver_alert.reset_notifications();
            state.pending_refresh = None;
            state.last_notified_refresh = None;
            let delay = notif_backoff.next_delay();
            notif_reconnect_at = Some(tokio::time::Instant::now() + delay);
        }};
    }

    macro_rules! disconnect_login1 {
        ($reason:expr, $drop_conn:expr) => {{
            if login_proxy.is_some() {
                warn!("{}; scheduling login1 reconnect", $reason);
            }
            if login_connected_at
                .take()
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(5))
            {
                login_backoff.reset();
            }
            login1_active = false;
            host_sleeping = false;
            login_proxy = None;
            lid_closed_stream = None;
            sleep_stream = None;
            login_owner_stream = None;
            login_owner = None;
            if $drop_conn {
                lid_conn = None;
                upower_proxy = None;
                upower_lid_stream = None;
                upower_owner_stream = None;
                upower_owner = None;
                if use_lid_session {
                    session_conn = None;
                    parser.set_own_bus_name(None);
                    notif_proxy = None;
                    action_stream = None;
                    closed_stream = None;
                    notif_owner_stream = None;
                    notif_owner = None;
                    if notif_reconnect_at.is_none() {
                        notif_reconnect_at =
                            Some(tokio::time::Instant::now() + notif_backoff.next_delay());
                    }
                }
            }
            if upower_proxy.is_none() && upower_reconnect_at.is_none() {
                upower_reconnect_at = Some(tokio::time::Instant::now());
            }
            let delay = login_backoff.next_delay();
            login_reconnect_at = Some(tokio::time::Instant::now() + delay);
        }};
    }

    macro_rules! disconnect_upower {
        ($reason:expr, $drop_conn:expr) => {{
            if upower_proxy.is_some() {
                warn!("{}; scheduling UPower reconnect", $reason);
            }
            if upower_connected_at
                .take()
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(5))
            {
                upower_backoff.reset();
            }
            upower_proxy = None;
            upower_lid_stream = None;
            upower_owner_stream = None;
            upower_owner = None;
            if $drop_conn {
                lid_conn = None;
                login1_active = false;
                login_proxy = None;
                lid_closed_stream = None;
                sleep_stream = None;
                login_owner_stream = None;
                login_owner = None;
                if login_reconnect_at.is_none() {
                    login_reconnect_at =
                        Some(tokio::time::Instant::now() + login_backoff.next_delay());
                }
                if use_lid_session {
                    session_conn = None;
                    parser.set_own_bus_name(None);
                    notif_proxy = None;
                    action_stream = None;
                    closed_stream = None;
                    notif_owner_stream = None;
                    notif_owner = None;
                    if notif_reconnect_at.is_none() {
                        notif_reconnect_at =
                            Some(tokio::time::Instant::now() + notif_backoff.next_delay());
                    }
                }
            }
            let delay = upower_backoff.next_delay();
            upower_reconnect_at = Some(tokio::time::Instant::now() + delay);
        }};
    }

    macro_rules! disconnect_uccd {
        ($reason:expr, $drop_conn:expr) => {{
            if uccd_conn.is_some() {
                warn!("{}; scheduling uccd reconnect", $reason);
            }
            if uccd_connected_at
                .take()
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(5))
            {
                uccd_backoff.reset();
            }
            uccd_conn = None;
            profile_stream = None;
            policy_stream = None;
            dev_status_stream = None;
            lightbar_stream = None;
            owner_stream = None;
            uccd_owner = None;
            consecutive_rpc_errors = 0;
            policy_dirty = false;
            profile_dirty = false;
            dev_settings_dirty = false;
            lightbar_dirty = false;
            power_notice_deadline = None;
            power_alert.reset();
            state.policy_mode = None;
            state.policy_source.clear();
            state.refresh_mode = ucc_config::DisplayRefreshRateMode::Off;
            state.requested_hz = 0;
            state.last_forced_refresh = None;
            state.force_retry_attempts = 0;
            state.lightbar_notify = None;
            if $drop_conn {
                drop_shared_uccd_conn!();
            }
            let delay = uccd_backoff.next_delay();
            uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
            if let Some(t) = health_task.take() {
                t.abort();
                if let Err(err) = t.await {
                    if err.is_panic() {
                        warn!("health_task panicked on disconnect: {err}");
                    }
                }
            }
            if let Some(t) = state_poll_task.take() {
                t.abort();
                if let Err(err) = t.await {
                    if err.is_panic() {
                        warn!("state_poll_task panicked on disconnect: {err}");
                    }
                }
            }
            if let Some(t) = state.refresh_task.take() {
                t.abort();
                if let Err(err) = t.await {
                    if err.is_panic() {
                        warn!("refresh_task panicked on disconnect: {err}");
                    }
                }
            }
            state.refresh_gen = state.refresh_gen.wrapping_add(1);
            if let Some(t) = lightbar_task.take() {
                t.abort();
                if let Err(err) = t.await {
                    if err.is_panic() {
                        warn!("lightbar_task panicked on disconnect: {err}");
                    }
                }
            }
            bg_tasks.abort_all();
            while let Some(res) = bg_tasks.join_next().await {
                if let Err(err) = res {
                    if err.is_panic() {
                        warn!("bg_task panicked on disconnect: {err}");
                    }
                }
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
                    Some(deadline) if !host_sleeping => tokio::time::sleep_until(deadline).await,
                    _ => std::future::pending().await,
                }
            } => {
                uccd_reconnect_at = None;
                let existing_uccd_conn = if uccd_use_session {
                    session_conn.as_ref()
                } else if !use_lid_session {
                    lid_conn.as_ref()
                } else {
                    None
                };
                let connect_res =
                    run_rpc_or_shutdown(&shutdown_rx, connect_uccd(existing_uccd_conn)).await;
                match connect_res {
                    None => break,
                    Some(Ok((conn, proxy))) => {
                        if uccd_use_session && session_conn.is_none() {
                            parser.set_own_bus_name(
                                conn.unique_name().map(|n| n.as_str().to_string()),
                            );
                            session_conn = Some(conn.clone());
                            if use_lid_session {
                                lid_conn = session_conn.clone();
                            }
                        } else if !uccd_use_session && !use_lid_session && lid_conn.is_none() {
                            lid_conn = Some(conn.clone());
                        }
                        match subscribe_uccd_streams!(conn, proxy, break) {
                            Ok((
                                p_stream,
                                pol_stream,
                                dev_stream,
                                lb_stream,
                                own_stream,
                                owner_name,
                            )) => match hydrate_uccd_state(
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
                                    lightbar_stream = lb_stream;
                                    owner_stream = own_stream;
                                    uccd_owner = owner_name;
                                    uccd_conn = Some((conn, proxy));
                                    uccd_connected_at = Some(monotonic_now());
                                    policy_dirty = !hr.policy_ok;
                                    profile_dirty = !hr.profile_ok;
                                    dev_settings_dirty = !hr.dev_settings_ok;
                                    lightbar_dirty = !hr.lightbar_ok;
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
                            },
                            Err(drop_conn) => {
                                if drop_conn {
                                    drop_shared_uccd_conn!();
                                }
                                let delay = uccd_backoff.next_delay();
                                warn!(
                                    "Failed to subscribe to uccd signals on reconnect; retrying in {:?}",
                                    delay
                                );
                                uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
                            }
                        }
                    }
                    Some(Err(err)) => {
                        debug!(error = ?err, "Failed reconnecting to uccd D-Bus service");
                        drop_shared_uccd_conn!();
                        let delay = uccd_backoff.next_delay();
                        uccd_reconnect_at = Some(tokio::time::Instant::now() + delay);
                    }
                }
            }
            _ = async {
                match notif_reconnect_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                notif_reconnect_at = None;
                connect_notifications!(break);
                if notif_proxy.is_some() {
                    if uccd_conn.is_some() {
                        state.schedule_refresh_check(&comp_tx);
                    }
                    if power_notice_deadline.is_none()
                        && power_alert.has_pending_notice(ucc_config::is_read_only_preview())
                    {
                        power_notice_deadline =
                            Some(tokio::time::Instant::now() + Duration::from_millis(800));
                    }
                }
            }
            _ = async {
                match login_reconnect_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                login_reconnect_at = None;
                connect_login1!(break);
            }
            _ = async {
                match upower_reconnect_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            }, if !login1_active => {
                upower_reconnect_at = None;
                connect_upower!(break);
            }
            owner_evt = next_optional_status(&mut owner_stream) => {
                match owner_evt {
                    None => {
                        disconnect_uccd!("uccd owner-change stream terminated", true);
                    }
                    Some(None) => {
                        disconnect_uccd!("uccd D-Bus owner disappeared", false);
                    }
                    Some(Some(new_owner)) => {
                        let new_name = new_owner.as_str();
                        if uccd_owner.is_none() {
                            uccd_owner = Some(new_name.to_string());
                        } else if uccd_owner.as_deref() != Some(new_name) {
                            info!("uccd D-Bus owner changed to {new_name}; reconnecting and resubscribing");
                            disconnect_uccd!("uccd D-Bus owner changed", false);
                        }
                    }
                }
            }
            owner_evt = next_optional_status(&mut notif_owner_stream) => {
                match owner_evt {
                    None => {
                        disconnect_notifications!(
                            "notifications owner-change stream terminated",
                            true
                        );
                    }
                    Some(None) => {
                        disconnect_notifications!(
                            "org.freedesktop.Notifications owner disappeared",
                            false
                        );
                    }
                    Some(Some(new_owner)) => {
                        let new_name = new_owner.as_str();
                        if notif_owner.is_none() {
                            notif_owner = Some(new_name.to_string());
                        } else if notif_owner.as_deref() != Some(new_name) {
                            info!("org.freedesktop.Notifications owner changed to {new_name}; reconnecting");
                            disconnect_notifications!(
                                "org.freedesktop.Notifications owner changed",
                                false
                            );
                        }
                    }
                }
            }
            owner_evt = next_optional_status(&mut login_owner_stream) => {
                match owner_evt {
                    None => {
                        disconnect_login1!("login1 owner-change stream terminated", true);
                    }
                    Some(None) => {
                        disconnect_login1!("org.freedesktop.login1 owner disappeared", false);
                    }
                    Some(Some(new_owner)) => {
                        let new_name = new_owner.as_str();
                        if login_owner.is_none() {
                            login_owner = Some(new_name.to_string());
                        } else if login_owner.as_deref() != Some(new_name) {
                            info!("org.freedesktop.login1 owner changed to {new_name}; reconnecting");
                            disconnect_login1!("org.freedesktop.login1 owner changed", false);
                        }
                    }
                }
            }
            owner_evt = next_optional_status(&mut upower_owner_stream) => {
                match owner_evt {
                    None => {
                        disconnect_upower!("UPower owner-change stream terminated", true);
                    }
                    Some(None) => {
                        disconnect_upower!("org.freedesktop.UPower owner disappeared", false);
                    }
                    Some(Some(new_owner)) => {
                        let new_name = new_owner.as_str();
                        if upower_owner.is_none() {
                            upower_owner = Some(new_name.to_string());
                        } else if upower_owner.as_deref() != Some(new_name) {
                            info!("org.freedesktop.UPower owner changed to {new_name}; reconnecting");
                            disconnect_upower!("org.freedesktop.UPower owner changed", false);
                        }
                    }
                }
            }
            Some(ev) = comp_rx.recv() => {
                match ev {
                    CompositorEvent::RefreshConfig {
                        generation,
                        cfg,
                        offers_enabled,
                    } => {
                        if generation != state.refresh_gen {
                            continue;
                        }
                        state.refresh_task = None;
                        if uccd_conn.is_some() {
                            let cfg_was_none = cfg.is_none();
                            if let Some(force_plan) = state
                                .apply_compositor_config_for_refresh_with_pref(
                                    cfg,
                                    notif_proxy.as_ref(),
                                    Some(&shutdown_rx),
                                    offers_enabled,
                                )
                                .await
                            {
                                let backend = state.backend;
                                bg_tasks.spawn(async move {
                                    apply_refresh_plan_on_compositor(backend, force_plan).await;
                                });
                            } else if cfg_was_none
                                && state.refresh_mode == ucc_config::DisplayRefreshRateMode::Force
                                && state.requested_hz > 0
                                && state.force_retry_attempts < 5
                            {
                                state.force_retry_attempts += 1;
                                let retry_tx = comp_tx.clone();
                                bg_tasks.spawn(async move {
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                    let cfg = query_compositor_config(backend).await;
                                    let _ = retry_tx.send(CompositorEvent::RefreshConfig {
                                        generation,
                                        cfg,
                                        offers_enabled: true,
                                    });
                                });
                            }
                            if std::mem::take(&mut state.refresh_queued) {
                                state.schedule_refresh_check(&comp_tx);
                            }
                        } else {
                            state.refresh_queued = false;
                        }
                    }
                    CompositorEvent::LidConfig {
                        generation,
                        closed,
                        cfg,
                    } => {
                        if generation != state.lid_gen {
                            continue;
                        }
                        state.lid_task = None;
                        let monitors = internal_monitors_from_config(cfg.as_ref());
                        let cmds = lid_handler.on_lid_state_changed(closed, &monitors);
                        if !cmds.is_empty() {
                            let prev = state.lid_cmd_task.take();
                            state.lid_cmd_task = Some(tokio::spawn(async move {
                                if let Some(prev) = prev {
                                    prev.abort();
                                    if let Err(err) = prev.await {
                                        if !err.is_cancelled() {
                                            warn!("Superseded lid command task failed: {err}");
                                        }
                                    }
                                }
                                run_commands(cmds).await;
                            }));
                        }
                    }
                }
            }
            _ = health_tick.tick(), if uccd_conn.is_some() && health_task.is_none() => {
                let Some((_, ref proxy)) = uccd_conn else {
                    continue;
                };
                if uccd_connected_at
                    .is_some_and(|t| t.elapsed() >= Duration::from_secs(5))
                {
                    uccd_backoff.reset();
                }
                let task_proxy = proxy.clone();
                let task_shutdown = shutdown_rx.clone();
                health_task = Some(tokio::spawn(async move {
                    run_rpc_or_shutdown(&task_shutdown, task_proxy.get_driver_health_json()).await
                }));
            }
            res = async {
                match health_task.as_mut() {
                    Some(t) => t.await,
                    None => std::future::pending().await,
                }
            } => {
                health_task = None;
                let raw_opt = match res {
                    Ok(raw_opt) => raw_opt,
                    Err(err) => {
                        warn!("health_task join failed: {err}");
                        continue;
                    }
                };
                let raw = match raw_opt {
                    None => break,
                    Some(Ok(r)) => {
                        consecutive_rpc_errors = 0;
                        r
                    }
                    Some(Err(err)) => {
                        if err.is_access_denied() {
                            tracing::debug!("Driver health poll denied by authorization policy; keeping connection");
                            continue;
                        }
                        consecutive_rpc_errors = consecutive_rpc_errors.saturating_add(1);
                        tracing::debug!(
                            error = ?err,
                            consecutive_rpc_errors,
                            "Failed to poll driver health from uccd"
                        );
                        if consecutive_rpc_errors >= 2 {
                            disconnect_uccd!("consecutive uccd RPC failures on health poll", true);
                        }
                        continue;
                    }
                };
                let val = match serde_json::from_str::<Value>(&raw) {
                    Ok(v) => v,
                    Err(err) => {
                        warn!("Malformed driver health JSON from uccd: {err}");
                        serde_json::json!({
                            "healthy": false,
                            "message": "Malformed driver health payload from uccd"
                        })
                    }
                };
                if val.as_object().is_some_and(|m| m.is_empty()) {
                    tracing::debug!(
                        "Driver health poll returned empty object (Polkit denied or busy); skipping alert evaluation"
                    );
                    continue;
                }
                let (gen, action) = driver_alert.evaluate(&val);
                match action {
                    DriverAlertAction::Notify(msg) => {
                        warn!("UCC driver health alert: {msg}");
                        if let Some(prev) = alert_notify_task.take() {
                            prev.abort();
                        }
                        let task_notif = notif_proxy.clone();
                        let task_shutdown = shutdown_rx.clone();
                        alert_notify_task = Some(tokio::spawn(async move {
                            let id = send_notify(
                                task_notif.as_ref(),
                                Some(&task_shutdown),
                                "dialog-warning",
                                "UCC Driver Alert",
                                &msg,
                                &[],
                                0,
                            )
                            .await;
                            (gen, id)
                        }));
                    }
                    DriverAlertAction::Replace { close_id, problem } => {
                        warn!("UCC driver health alert: {problem}");
                        if let Some(prev) = alert_notify_task.take() {
                            prev.abort();
                        }
                        let task_notif = notif_proxy.clone();
                        let task_shutdown = shutdown_rx.clone();
                        alert_notify_task = Some(tokio::spawn(async move {
                            close_notify(task_notif.as_ref(), Some(&task_shutdown), close_id).await;
                            let id = send_notify(
                                task_notif.as_ref(),
                                Some(&task_shutdown),
                                "dialog-warning",
                                "UCC Driver Alert",
                                &problem,
                                &[],
                                0,
                            )
                            .await;
                            (gen, id)
                        }));
                    }
                    DriverAlertAction::Close(id) => {
                        let task_notif = notif_proxy.clone();
                        let task_shutdown = shutdown_rx.clone();
                        bg_tasks.spawn(async move {
                            close_notify(task_notif.as_ref(), Some(&task_shutdown), id).await;
                        });
                    }
                    DriverAlertAction::None => {}
                }
            }
            res = async {
                match alert_notify_task.as_mut() {
                    Some(t) => t.await,
                    None => std::future::pending().await,
                }
            } => {
                alert_notify_task = None;
                if let Ok((gen, id)) = res {
                    if let Some(stale) = driver_alert.on_notify_finished(gen, id) {
                        let task_notif = notif_proxy.clone();
                        let task_shutdown = shutdown_rx.clone();
                        bg_tasks.spawn(async move {
                            close_notify(task_notif.as_ref(), Some(&task_shutdown), stale).await;
                        });
                    }
                }
            }
            sig_opt = next_optional_status(&mut policy_stream) => {
                let Some(sig) = sig_opt else {
                    disconnect_uccd!("uccd PowerPolicyChanged stream ended", true);
                    continue;
                };
                if let Ok(args) = sig.args() {
                    let policy_raw = args.json;
                    let mut source_changed = false;
                    let was_policy_dirty = policy_dirty;
                    if let Some(policy_val) = parse_non_empty_json_object(&policy_raw) {
                        policy_dirty = false;
                        state.policy_mode = Some(parse_policy_mode_value(&policy_val));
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
                            source_changed = true;
                        }
                    } else {
                        state.policy_mode = None;
                        mark_state_dirty!(policy_dirty);
                        state
                            .invalidate_pending_refresh(
                                notif_proxy.as_ref(),
                                Some(&shutdown_rx),
                                true,
                            )
                            .await;
                    }
                    if source_changed || (was_policy_dirty && !policy_dirty) {
                        state.schedule_refresh_check(&comp_tx);
                    }
                    tracing::debug!(cached = state.policy_mode.is_some(), "Applied PowerPolicyChanged");
                }
            }
            _ = state_tick.tick(), if uccd_conn.is_some()
                && state_poll_task.is_none()
                && (policy_dirty || profile_dirty || dev_settings_dirty || lightbar_dirty) =>
            {
                let Some((_, ref proxy)) = uccd_conn else {
                    continue;
                };
                if uccd_connected_at
                    .is_some_and(|t| t.elapsed() >= Duration::from_secs(5))
                {
                    uccd_backoff.reset();
                }
                let task_proxy = proxy.clone();
                let task_shutdown = shutdown_rx.clone();
                let want_policy = policy_dirty;
                let want_profile = profile_dirty;
                let want_dev = dev_settings_dirty;
                let want_lb = lightbar_dirty;
                state_poll_task = Some(tokio::spawn(async move {
                    let policy_fut = async {
                        if want_policy {
                            Some(
                                run_rpc_or_shutdown(
                                    &task_shutdown,
                                    task_proxy.get_power_policy_json(),
                                )
                                .await,
                            )
                        } else {
                            None
                        }
                    };
                    let profile_fut = async {
                        if want_profile {
                            Some(
                                run_rpc_or_shutdown(
                                    &task_shutdown,
                                    task_proxy.get_active_profile_json(),
                                )
                                .await,
                            )
                        } else {
                            None
                        }
                    };
                    let dev_fut = async {
                        if want_dev {
                            Some(
                                run_rpc_or_shutdown(
                                    &task_shutdown,
                                    task_proxy.get_power_device_settings_json(),
                                )
                                .await,
                            )
                        } else {
                            None
                        }
                    };
                    let lb_fut = async {
                        if want_lb {
                            Some(
                                run_rpc_or_shutdown(
                                    &task_shutdown,
                                    task_proxy.get_lightbar_settings_json(),
                                )
                                .await,
                            )
                        } else {
                            None
                        }
                    };
                    tokio::join!(policy_fut, profile_fut, dev_fut, lb_fut)
                }));
            }
            res = async {
                match state_poll_task.as_mut() {
                    Some(t) => t.await,
                    None => std::future::pending().await,
                }
            } => {
                state_poll_task = None;
                let (policy_res, profile_res, dev_res, lb_res) = match res {
                    Ok(tuple) => tuple,
                    Err(err) => {
                        warn!("state_poll_task join failed: {err}");
                        continue;
                    }
                };

                if matches!(policy_res, Some(None))
                    || matches!(profile_res, Some(None))
                    || matches!(dev_res, Some(None))
                    || matches!(lb_res, Some(None))
                {
                    break;
                }

                let mut any_ok = false;
                let mut any_err = false;

                if let Some(Some(res)) = policy_res {
                    match res {
                        Ok(policy_raw) => {
                            any_ok = true;
                            if let Some(policy_val) = parse_non_empty_json_object(&policy_raw) {
                                policy_dirty = false;
                                state.policy_mode = Some(parse_policy_mode_value(&policy_val));
                                if power_alert.on_policy_value(&policy_val) {
                                    power_notice_deadline = Some(
                                        tokio::time::Instant::now() + Duration::from_millis(800),
                                    );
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
                                state.schedule_refresh_check(&comp_tx);
                            }
                        }
                        Err(err) => {
                            debug!(error = ?err, "Failed to poll refresh policy from uccd");
                            if !err.is_access_denied() {
                                any_err = true;
                            }
                        }
                    }
                }
                if let Some(Some(res)) = profile_res {
                    match res {
                        Ok(prof_raw) => {
                            any_ok = true;
                            if parse_non_empty_json_object(&prof_raw).is_some() {
                                profile_dirty = false;
                                lid_handler.active_profile_changed(&prof_raw);
                                let (new_mode, new_hz) = parse_refresh_policy(&prof_raw);
                                if new_mode != state.refresh_mode || new_hz != state.requested_hz {
                                    state.refresh_mode = new_mode;
                                    state.requested_hz = new_hz;
                                    state.last_forced_refresh = None;
                                    state.force_retry_attempts = 0;
                                    state
                                        .invalidate_pending_refresh(
                                            notif_proxy.as_ref(),
                                            Some(&shutdown_rx),
                                            true,
                                        )
                                        .await;
                                }
                                state.schedule_refresh_check(&comp_tx);
                            }
                        }
                        Err(err) => {
                            debug!(error = ?err, "Failed to poll active profile from uccd");
                            if !err.is_access_denied() {
                                any_err = true;
                            }
                        }
                    }
                }
                if let Some(Some(res)) = dev_res {
                    match res {
                        Ok(settings_raw) => {
                            any_ok = true;
                            if parse_non_empty_json_object(&settings_raw).is_some() {
                                dev_settings_dirty = false;
                                lid_handler.device_settings_changed(&settings_raw);
                            }
                        }
                        Err(err) => {
                            debug!(error = ?err, "Failed to poll power device settings from uccd");
                            if !err.is_access_denied() {
                                any_err = true;
                            }
                        }
                    }
                }
                if let Some(Some(res)) = lb_res {
                    match res {
                        Ok(lb_raw) => {
                            any_ok = true;
                            if let Some(val) = parse_non_empty_json_object(&lb_raw) {
                                lightbar_dirty = false;
                                state.lightbar_notify = Some(LightbarNotifyConfig::from_value(&val));
                            }
                        }
                        Err(err) => {
                            debug!(error = ?err, "Failed to poll lightbar settings from uccd");
                            if !err.is_access_denied() {
                                any_err = true;
                            }
                        }
                    }
                }

                if any_ok {
                    consecutive_rpc_errors = 0;
                } else if any_err {
                    consecutive_rpc_errors = consecutive_rpc_errors.saturating_add(1);
                    if consecutive_rpc_errors >= 2 {
                        disconnect_uccd!(
                            "consecutive uccd RPC failures on state poll",
                            true
                        );
                        continue;
                    }
                }
            }
            _ = async {
                match power_notice_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                power_notice_deadline = None;
                if notif_proxy.is_some() {
                    if let Some(notice) =
                        power_alert.take_pending_notice(ucc_config::is_read_only_preview())
                    {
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
            }
            sig_opt = next_optional_status(&mut profile_stream) => {
                if sig_opt.is_none() {
                    disconnect_uccd!("uccd ProfileChanged stream ended", true);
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
                    Some(Ok(prof_raw)) if parse_non_empty_json_object(&prof_raw).is_some() => {
                        profile_dirty = false;
                        lid_handler.active_profile_changed(&prof_raw);
                        let (new_mode, new_hz) = parse_refresh_policy(&prof_raw);
                        if new_mode != state.refresh_mode || new_hz != state.requested_hz {
                            state.last_forced_refresh = None;
                            state.force_retry_attempts = 0;
                        }
                        state.refresh_mode = new_mode;
                        state.requested_hz = new_hz;
                        state.schedule_refresh_check(&comp_tx);
                    }
                    Some(Ok(_)) => {
                        mark_state_dirty!(profile_dirty);
                    }
                    Some(Err(err)) => {
                        debug!(error = ?err, "Failed to fetch active profile after ProfileChanged");
                        mark_state_dirty!(profile_dirty);
                    }
                }
            }
            sig_opt = next_optional_status(&mut dev_status_stream) => {
                if sig_opt.is_none() {
                    disconnect_uccd!("uccd PowerDeviceStatusChanged stream ended", true);
                    continue;
                }
                let Some((_, ref proxy)) = uccd_conn else {
                    continue;
                };
                match run_rpc_or_shutdown(&shutdown_rx, proxy.get_power_device_settings_json()).await {
                    None => break,
                    Some(Ok(settings_raw)) if parse_non_empty_json_object(&settings_raw).is_some() => {
                        dev_settings_dirty = false;
                        lid_handler.device_settings_changed(&settings_raw);
                    }
                    Some(Ok(_)) => {
                        mark_state_dirty!(dev_settings_dirty);
                    }
                    Some(Err(err)) => {
                        debug!(error = ?err, "Failed to fetch power device settings after PowerDeviceStatusChanged");
                        mark_state_dirty!(dev_settings_dirty);
                    }
                }
            }
            sig_opt = next_optional_status(&mut lightbar_stream) => {
                let Some(sig) = sig_opt else {
                    disconnect_uccd!("uccd LightbarSettingsChanged stream ended", true);
                    continue;
                };
                if let Ok(args) = sig.args() {
                    if let Some(val) = parse_non_empty_json_object(&args.json) {
                        state.lightbar_notify = Some(LightbarNotifyConfig::from_value(&val));
                        lightbar_dirty = false;
                    } else {
                        state.lightbar_notify = None;
                        mark_state_dirty!(lightbar_dirty);
                    }
                    tracing::debug!(cached = state.lightbar_notify.is_some(), "Applied LightbarSettingsChanged");
                }
            }
            sig_opt = next_optional_status(&mut action_stream) => {
                let Some(sig) = sig_opt else {
                    disconnect_notifications!("notifications ActionInvoked stream ended", true);
                    continue;
                };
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
            sig_opt = next_optional_status(&mut closed_stream) => {
                let Some(sig) = sig_opt else {
                    disconnect_notifications!("notifications NotificationClosed stream ended", true);
                    continue;
                };
                if let Ok(args) = sig.args() {
                    if state.pending_refresh.as_ref().is_some_and(|(id, _)| *id == args.id) {
                        state.pending_refresh = None;
                    }
                    driver_alert.on_notification_closed(args.id);
                }
            }
            sig_opt = next_optional_status(&mut sleep_stream) => {
                let Some(sig) = sig_opt else {
                    disconnect_login1!("login1 PrepareForSleep stream ended", true);
                    continue;
                };
                if let Ok(args) = sig.args() {
                    host_sleeping = args.start;
                    state
                        .invalidate_pending_refresh(
                            notif_proxy.as_ref(),
                            Some(&shutdown_rx),
                            true,
                        )
                        .await;
                    if !args.start {
                        state.schedule_refresh_check(&comp_tx);
                        if uccd_conn.is_none() && uccd_reconnect_at.is_none() {
                            uccd_reconnect_at =
                                Some(tokio::time::Instant::now() + Duration::from_millis(250));
                        }
                    }
                }
            }
            prop_opt = next_optional_status(&mut lid_closed_stream) => {
                let Some(prop) = prop_opt else {
                    disconnect_login1!("login1 LidClosed stream ended", true);
                    continue;
                };
                match run_rpc_or_shutdown(&shutdown_rx, prop.get()).await {
                    None => break,
                    Some(Ok(closed)) => {
                        if !login1_active {
                            login1_active = true;
                            deactivate_upower!();
                        }
                        if !lid_seeded {
                            let _ = lid_handler.on_lid_state_changed(closed, &[]);
                            lid_seeded = true;
                        } else if closed != lid_handler.is_lid_closed() {
                            state.schedule_lid_check(closed, &comp_tx);
                        } else {
                            state.cancel_pending_lid_check();
                        }
                    }
                    Some(Err(err)) => {
                        tracing::debug!(error = ?err, "login1 LidClosed property stream read failed");
                    }
                }
            }
            prop_opt = next_optional_status(&mut upower_lid_stream) => {
                let Some(prop) = prop_opt else {
                    disconnect_upower!("UPower LidIsClosed stream ended", true);
                    continue;
                };
                if !login1_active {
                    match run_rpc_or_shutdown(&shutdown_rx, prop.get()).await {
                        None => break,
                        Some(Ok(closed)) => {
                            if !lid_seeded {
                                let _ = lid_handler.on_lid_state_changed(closed, &[]);
                                lid_seeded = true;
                            } else if closed != lid_handler.is_lid_closed() {
                                state.schedule_lid_check(closed, &comp_tx);
                            } else {
                                state.cancel_pending_lid_check();
                            }
                        }
                        Some(Err(err)) => {
                            tracing::debug!(error = ?err, "UPower LidIsClosed property stream read failed");
                        }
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
                match spawn_monitor() {
                    Ok(state) => {
                        monitor_state = Some(state);
                        monitor_started_at = Some(monotonic_now());
                    }
                    Err(err) => {
                        monitor_state = None;
                        monitor_started_at = None;
                        let delay = monitor_backoff.next_delay();
                        warn!(error = %err, "Failed to respawn dbus-monitor; retrying in {:?}", delay);
                        restart_at = Some(tokio::time::Instant::now() + delay);
                    }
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
                        let read_err = read_res.err();
                        if monitor_started_at
                            .take()
                            .is_some_and(|started| started.elapsed() >= Duration::from_secs(10))
                        {
                            monitor_backoff.reset();
                        }
                        if let Some((child, _)) = monitor_state.take() {
                            kill_monitor_child(child).await;
                        }
                        let delay = monitor_backoff.next_delay();
                        if let Some(err) = read_err {
                            warn!(error = %err, "dbus-monitor read failed; restarting in {:?}", delay);
                        } else {
                            warn!("dbus-monitor exited; restarting in {:?}", delay);
                        }
                        restart_at = Some(tokio::time::Instant::now() + delay);
                    }
                    Ok(n) => {
                        if monitor_started_at
                            .is_some_and(|started| started.elapsed() >= Duration::from_secs(10))
                        {
                            monitor_backoff.reset();
                        }
                        if parser.feed_bytes(&buf[..n], monotonic_now()) > 0 {
                            let Some((_, ref proxy)) = uccd_conn else {
                                continue;
                            };
                            let cached_ctx =
                                match (state.lightbar_notify, state.policy_mode.as_deref()) {
                                    (Some(cfg), Some(mode)) => {
                                        if !cfg.enabled_for_mode(mode) {
                                            tracing::debug!(
                                                mode,
                                                "Skipping lightbar notification (disabled for current power mode)"
                                            );
                                            continue;
                                        }
                                        Some((cfg, mode.to_string()))
                                    }
                                    _ => None,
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
                            if let Some(prev) = lightbar_task.take() {
                                if let Err(err) = prev.await {
                                    if err.is_panic() {
                                        warn!("Previous lightbar_task panicked: {err}");
                                    }
                                }
                            }
                            let lightbar_proxy = proxy.clone();
                            let lightbar_notif_proxy = notif_proxy.clone();
                            let lightbar_shutdown = shutdown_rx.clone();
                            if let Some((cfg, mode)) = cached_ctx {
                                lightbar_task = Some(tokio::spawn(async move {
                                    let inhibited = notifications_inhibited(
                                        lightbar_notif_proxy.as_ref(),
                                        Some(&lightbar_shutdown),
                                    )
                                    .await;
                                    if !cfg.enabled_for_mode_with_dnd(&mode, inhibited) {
                                        tracing::debug!(
                                            "Skipping lightbar notification animation while desktop notifications are inhibited"
                                        );
                                        return;
                                    }
                                    match run_rpc_with_timeout_or_shutdown(
                                        &lightbar_shutdown,
                                        write_rpc_timeout_duration(),
                                        lightbar_proxy.trigger_lightbar_notification(inhibited),
                                    )
                                    .await
                                    {
                                        Some(Err(ref err))
                                            if err.is_unknown_method()
                                                && (!inhibited
                                                    || !cfg.front_enabled_for_mode(&mode)) =>
                                        {
                                            if let Some(Err(legacy_err)) =
                                                run_rpc_with_timeout_or_shutdown(
                                                    &lightbar_shutdown,
                                                    write_rpc_timeout_duration(),
                                                    lightbar_proxy.trigger_lightbar_animation(false),
                                                )
                                                .await
                                            {
                                                warn!(error = ?legacy_err, "Failed or timed out triggering legacy lightbar notification animation");
                                            }
                                        }
                                        Some(Err(err)) => {
                                            warn!(error = ?err, "Failed or timed out triggering lightbar notification animation");
                                        }
                                        _ => {}
                                    }
                                }));
                            } else {
                                lightbar_task = Some(tokio::spawn(async move {
                                    let (settings_res, policy_res, inhibited) = tokio::join!(
                                        run_rpc_or_shutdown(
                                            &lightbar_shutdown,
                                            lightbar_proxy.get_lightbar_settings_json(),
                                        ),
                                        run_rpc_or_shutdown(
                                            &lightbar_shutdown,
                                            lightbar_proxy.get_power_policy_json(),
                                        ),
                                        notifications_inhibited(
                                            lightbar_notif_proxy.as_ref(),
                                            Some(&lightbar_shutdown),
                                        ),
                                    );
                                    let settings = match settings_res {
                                        None => return,
                                        Some(Ok(s)) => serde_json::from_str::<Value>(&s)
                                            .unwrap_or_else(|err| {
                                                debug!(error = ?err, "Invalid lightbar settings JSON from uccd; using defaults");
                                                Value::Null
                                            }),
                                        Some(Err(err)) => {
                                            debug!(error = ?err, "Failed to fetch lightbar settings; using defaults");
                                            Value::Null
                                        }
                                    };
                                    let policy = match policy_res {
                                        None => return,
                                        Some(Ok(s)) => serde_json::from_str::<Value>(&s)
                                            .unwrap_or_else(|err| {
                                                debug!(error = ?err, "Invalid power policy JSON from uccd; using defaults");
                                                Value::Null
                                            }),
                                        Some(Err(err)) => {
                                            debug!(error = ?err, "Failed to fetch power policy; using defaults");
                                            Value::Null
                                        }
                                    };
                                    let cfg = LightbarNotifyConfig::from_value(&settings);
                                    let mode = parse_policy_mode_value(&policy);
                                    if !cfg.enabled_for_mode_with_dnd(&mode, inhibited) {
                                        if inhibited {
                                            tracing::debug!(
                                                "Skipping lightbar notification animation while desktop notifications are inhibited"
                                            );
                                        }
                                        return;
                                    }
                                    match run_rpc_with_timeout_or_shutdown(
                                        &lightbar_shutdown,
                                        write_rpc_timeout_duration(),
                                        lightbar_proxy.trigger_lightbar_notification(inhibited),
                                    )
                                    .await
                                    {
                                        Some(Err(ref err))
                                            if err.is_unknown_method()
                                                && (!inhibited
                                                    || !cfg.front_enabled_for_mode(&mode)) =>
                                        {
                                            if let Some(Err(legacy_err)) =
                                                run_rpc_with_timeout_or_shutdown(
                                                    &lightbar_shutdown,
                                                    write_rpc_timeout_duration(),
                                                    lightbar_proxy.trigger_lightbar_animation(false),
                                                )
                                                .await
                                            {
                                                warn!(error = ?legacy_err, "Failed or timed out triggering legacy lightbar notification animation");
                                            }
                                        }
                                        Some(Err(err)) => {
                                            warn!(error = ?err, "Failed or timed out triggering lightbar notification animation");
                                        }
                                        _ => {}
                                    }
                                }));
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some((child, _)) = monitor_state.take() {
        kill_monitor_child(child).await;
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
    if let Some(t) = state.lid_cmd_task.take() {
        t.abort();
        if let Err(err) = t.await {
            if !err.is_cancelled() {
                warn!("Lid command task failed during shutdown: {err}");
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
    if let Some(t) = health_task.take() {
        t.abort();
        if let Err(err) = t.await {
            if !err.is_cancelled() {
                warn!("Health task failed during shutdown: {err}");
            }
        }
    }
    if let Some(t) = alert_notify_task.take() {
        t.abort();
        if let Err(err) = t.await {
            if !err.is_cancelled() {
                warn!("Alert notify task failed during shutdown: {err}");
            }
        }
    }
    if let Some(t) = state_poll_task.take() {
        t.abort();
        if let Err(err) = t.await {
            if !err.is_cancelled() {
                warn!("State poll task failed during shutdown: {err}");
            }
        }
    }
    bg_tasks.abort_all();
    while let Some(res) = bg_tasks.join_next().await {
        if let Err(err) = res {
            if !err.is_cancelled() {
                warn!("Background refresh task failed during shutdown: {err}");
            }
        }
    }
    shutdown_task.abort();
    if let Err(err) = shutdown_task.await {
        if err.is_panic() {
            warn!("Shutdown signal watch task panicked: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::acquire_single_instance_lock_in;
    use super::{
        lightbar_notify_enabled, parse_env_bool_value, parse_non_empty_json_object,
        parse_policy_mode_value, parse_write_rpc_timeout_duration, resolve_uccd_dbus_target,
        use_session_bus_for_lid, ExponentialBackoff, LightbarNotifyConfig, RpcCallError,
    };
    use serde_json::json;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    use ucc_dbus::DBUS_SERVICE;
    use zbus::names::OwnedErrorName;

    #[cfg(unix)]
    #[test]
    fn single_instance_lock_uses_private_0700_dir_and_distinguishes_contention_vs_error() {
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: `geteuid` takes no pointers and is always safe to call.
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

    #[test]
    fn env_bool_and_dbus_target_parsing_handles_explicit_flags_and_whitespace() {
        assert_eq!(parse_env_bool_value("1"), Some(true));
        assert_eq!(parse_env_bool_value("true"), Some(true));
        assert_eq!(parse_env_bool_value("YES"), Some(true));
        assert_eq!(parse_env_bool_value(" on "), Some(true));
        assert_eq!(parse_env_bool_value("0"), Some(false));
        assert_eq!(parse_env_bool_value("false"), Some(false));
        assert_eq!(parse_env_bool_value("No"), Some(false));
        assert_eq!(parse_env_bool_value("OFF"), Some(false));
        assert_eq!(parse_env_bool_value(""), None);
        assert_eq!(parse_env_bool_value("maybe"), None);

        // Empty/whitespace custom service falls back to default system service.
        assert_eq!(
            resolve_uccd_dbus_target(Some("   "), None),
            (DBUS_SERVICE.to_string(), false)
        );
        // Trimmed custom service defaults to session bus unless overridden.
        assert_eq!(
            resolve_uccd_dbus_target(Some(" org.test.uccd "), None),
            ("org.test.uccd".to_string(), true)
        );
        // Explicit UCCD_DBUS_SESSION=0 overrides custom_service.is_some().
        assert_eq!(
            resolve_uccd_dbus_target(Some("org.test.uccd"), Some("0")),
            ("org.test.uccd".to_string(), false)
        );
        assert_eq!(
            resolve_uccd_dbus_target(Some("org.test.uccd"), Some("false")),
            ("org.test.uccd".to_string(), false)
        );
        // Explicit UCCD_DBUS_SESSION=true enables session bus on default service.
        assert_eq!(
            resolve_uccd_dbus_target(None, Some("true")),
            (DBUS_SERVICE.to_string(), true)
        );

        assert!(!use_session_bus_for_lid(None));
        assert!(!use_session_bus_for_lid(Some("0")));
        assert!(!use_session_bus_for_lid(Some("false")));
        assert!(!use_session_bus_for_lid(Some("off")));
        assert!(use_session_bus_for_lid(Some("1")));
        assert!(use_session_bus_for_lid(Some("yes")));
    }

    #[test]
    fn write_rpc_timeout_duration_defaults_to_45s_and_honors_override() {
        assert_eq!(
            parse_write_rpc_timeout_duration(None),
            Duration::from_secs(45)
        );
        assert_eq!(
            parse_write_rpc_timeout_duration(Some("not-a-number")),
            Duration::from_secs(45)
        );
        assert_eq!(
            parse_write_rpc_timeout_duration(Some(" 60000 ")),
            Duration::from_secs(60)
        );
        assert_eq!(
            parse_write_rpc_timeout_duration(Some("10")),
            Duration::from_millis(50)
        );
    }

    #[test]
    fn lightbar_notify_config_respects_managed_silent_and_power_modes() {
        let settings = json!({
            "managed": true,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": true },
                "bat": { "enabled": false },
                "type_c": { "enabled": true }
            }
        });
        let cfg = LightbarNotifyConfig::from_value(&settings);
        assert!(cfg.enabled_for_mode("ac"));
        assert!(!cfg.enabled_for_mode("bat"));
        assert!(cfg.enabled_for_mode("type_c"));
        assert!(!cfg.enabled_for_mode("unknown"));
        assert!(!cfg.enabled_for_mode(""));

        let silent = json!({
            "managed": true,
            "silent_mode": true,
            "power_settings": {
                "ac": { "enabled": true },
                "bat": { "enabled": true },
                "type_c": { "enabled": true }
            }
        });
        let silent_cfg = LightbarNotifyConfig::from_value(&silent);
        assert!(!silent_cfg.enabled_for_mode("ac"));
        assert!(!silent_cfg.enabled_for_mode("bat"));
        assert!(!silent_cfg.enabled_for_mode("type_c"));

        let unmanaged = json!({
            "managed": false,
            "silent_mode": false,
            "power_settings": { "ac": { "enabled": true } }
        });
        assert!(!LightbarNotifyConfig::from_value(&unmanaged).enabled_for_mode("ac"));

        assert_eq!(
            LightbarNotifyConfig::from_value(&json!({})),
            LightbarNotifyConfig::default()
        );
    }

    #[test]
    fn parse_policy_mode_value_falls_back_through_effective_and_real_power_source() {
        assert_eq!(
            parse_policy_mode_value(&json!({
                "current_mode": "type_c",
                "effective_source": "ac",
                "real_power_source": "bat"
            })),
            "type_c"
        );
        assert_eq!(
            parse_policy_mode_value(&json!({
                "effective_source": "bat",
                "real_power_source": "ac"
            })),
            "bat"
        );
        assert_eq!(
            parse_policy_mode_value(&json!({
                "current_mode": null,
                "effective_source": "",
                "real_power_source": "ac"
            })),
            "ac"
        );
        assert_eq!(parse_policy_mode_value(&json!({})), "");
    }

    #[test]
    fn lightbar_notify_enabled_uses_policy_mode_fallback_and_config() {
        let settings = json!({
            "managed": true,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": true },
                "bat": { "enabled": false },
                "type_c": { "enabled": true }
            }
        });
        assert!(lightbar_notify_enabled(
            &settings,
            &json!({ "current_mode": "ac" })
        ));
        assert!(!lightbar_notify_enabled(
            &settings,
            &json!({ "current_mode": "bat" })
        ));
        assert!(lightbar_notify_enabled(
            &settings,
            &json!({ "effective_source": "type_c" })
        ));
        assert!(lightbar_notify_enabled(
            &settings,
            &json!({ "real_power_source": "ac" })
        ));
        assert!(!lightbar_notify_enabled(
            &json!({
                "managed": true,
                "silent_mode": true,
                "power_settings": { "ac": { "enabled": true } }
            }),
            &json!({ "current_mode": "ac" })
        ));
        assert!(!lightbar_notify_enabled(&settings, &json!({})));
    }

    #[test]
    fn issue_75_lightbar_notify_config_routes_logo_only_front_only_and_both() {
        let logo_only = json!({
            "managed": false,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": false },
                "bat": { "enabled": false },
                "type_c": { "enabled": false }
            },
            "lid_logo": {
                "enabled": true,
                "notify_enabled": true,
                "silent_mode": false
            }
        });
        assert!(lightbar_notify_enabled(
            &logo_only,
            &json!({ "current_mode": "ac" })
        ));
        assert!(lightbar_notify_enabled(
            &logo_only,
            &json!({ "current_mode": "bat" })
        ));
        assert!(!lightbar_notify_enabled(&logo_only, &json!({})));

        let logo_silent = json!({
            "managed": false,
            "lid_logo": {
                "enabled": true,
                "notify_enabled": true,
                "silent_mode": true
            }
        });
        assert!(!lightbar_notify_enabled(
            &logo_silent,
            &json!({ "current_mode": "ac" })
        ));

        let both = json!({
            "managed": true,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": true },
                "bat": { "enabled": false },
                "type_c": { "enabled": false }
            },
            "lid_logo": {
                "enabled": true,
                "notify_enabled": true,
                "silent_mode": false,
                "power_settings": {
                    "ac": { "enabled": false },
                    "bat": { "enabled": true }
                }
            }
        });
        // On AC: front enabled even though logo ac override is false.
        assert!(lightbar_notify_enabled(
            &both,
            &json!({ "current_mode": "ac" })
        ));
        // On BAT: logo enabled even though front bat is false.
        assert!(lightbar_notify_enabled(
            &both,
            &json!({ "current_mode": "bat" })
        ));
    }

    #[test]
    fn parse_non_empty_json_object_accepts_only_non_empty_objects() {
        assert_eq!(
            parse_non_empty_json_object(r#"{"current_mode":"ac"}"#),
            Some(json!({ "current_mode": "ac" }))
        );
        assert!(parse_non_empty_json_object("{}").is_none());
        assert!(parse_non_empty_json_object("  { }  ").is_none());
        assert!(parse_non_empty_json_object("").is_none());
        assert!(parse_non_empty_json_object("{malformed").is_none());
        assert!(parse_non_empty_json_object("[]").is_none());
        assert!(parse_non_empty_json_object("null").is_none());
        assert!(parse_non_empty_json_object("42").is_none());
        assert!(parse_non_empty_json_object(r#""text""#).is_none());
    }

    #[test]
    fn rpc_call_error_is_access_denied_classifies_dbus_polkit_and_fdo_errors() {
        let dummy_msg = zbus::Message::method_call("/com/uniwill/uccd", "GetPowerPolicyJSON")
            .unwrap()
            .build(&())
            .unwrap();

        for name in [
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.PolicyKit1.Error.NotAuthorized",
            "com.uniwill.uccd.Error.AccessDenied",
        ] {
            let err = RpcCallError::Call(zbus::Error::MethodError(
                OwnedErrorName::try_from(name).unwrap(),
                Some("denied".to_string()),
                dummy_msg.clone(),
            ));
            assert!(err.is_access_denied(), "expected access denied for {name}");
        }

        let fdo_denied = RpcCallError::Call(zbus::Error::FDO(Box::new(
            zbus::fdo::Error::AccessDenied("Polkit denied".to_string()),
        )));
        assert!(fdo_denied.is_access_denied());

        assert!(!RpcCallError::<zbus::Error>::Timeout.is_access_denied());
        assert!(
            !RpcCallError::Call(zbus::Error::Failure("transient".to_string())).is_access_denied()
        );
        let svc_unknown = RpcCallError::Call(zbus::Error::MethodError(
            OwnedErrorName::try_from("org.freedesktop.DBus.Error.ServiceUnknown").unwrap(),
            None,
            dummy_msg,
        ));
        assert!(!svc_unknown.is_access_denied());
        let fdo_failed = RpcCallError::Call(zbus::Error::FDO(Box::new(zbus::fdo::Error::Failed(
            "generic".to_string(),
        ))));
        assert!(!fdo_failed.is_access_denied());
    }

    #[test]
    fn issue78_dnd_allows_opted_out_lid_logo_even_when_front_lightbar_is_enabled() {
        let both_opt_out = LightbarNotifyConfig::from_value(&json!({
            "managed": true,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": true }
            },
            "lid_logo": {
                "enabled": true,
                "notify_enabled": true,
                "silent_mode": false,
                "respect_dnd": false
            }
        }));
        assert!(both_opt_out.enabled_for_mode_with_dnd("ac", false));
        assert!(
            both_opt_out.enabled_for_mode_with_dnd("ac", true),
            "#78: DND must still forward notification when lid_logo.respect_dnd=false even if front lightbar is enabled"
        );

        let both_respect_dnd = LightbarNotifyConfig::from_value(&json!({
            "managed": true,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": true }
            },
            "lid_logo": {
                "enabled": true,
                "notify_enabled": true,
                "silent_mode": false,
                "respect_dnd": true
            }
        }));
        assert!(both_respect_dnd.enabled_for_mode_with_dnd("ac", false));
        assert!(
            !both_respect_dnd.enabled_for_mode_with_dnd("ac", true),
            "#78: DND must suppress both zones when lid_logo.respect_dnd=true"
        );
    }

    #[cfg(unix)]
    #[test]
    fn untrusted_xdg_runtime_dir_falls_back_to_private_lock_dir() {
        use std::os::unix::fs::PermissionsExt;

        let base = tempfile::tempdir().unwrap();
        let shared_xdg = base.path().join("shared_xdg");
        std::fs::create_dir(&shared_xdg).unwrap();
        std::fs::set_permissions(&shared_xdg, std::fs::Permissions::from_mode(0o777)).unwrap();
        let fallback_root = base.path().join("fallback");
        std::fs::create_dir(&fallback_root).unwrap();

        let lock = acquire_single_instance_lock_in(Some(&shared_xdg), &fallback_root)
            .expect("must fall back cleanly on world-writable XDG_RUNTIME_DIR");
        assert!(lock.is_some());
        assert!(
            !shared_xdg.join("ucc-session-agent.lock").exists(),
            "must not create lock file inside world-writable XDG_RUNTIME_DIR"
        );
        // SAFETY: `geteuid` takes no pointers and is always safe to call.
        let euid = unsafe { nix::libc::geteuid() };
        assert!(
            fallback_root
                .join(format!("ucc-session-agent-{euid}"))
                .join("ucc-session-agent.lock")
                .exists(),
            "lock file must be created in verified private per-UID fallback dir"
        );
    }

    #[tokio::test]
    async fn r5_02_empty_apply_candidates_invalidates_pending_refresh_without_notifying() {
        use crate::{RefreshAdvisor, RefreshBackend, SessionState};

        let drm_dir = tempfile::tempdir().unwrap();
        let cfg = json!({
            "outputs": [{
                "name": "eDP-1",
                "connected": true,
                "enabled": true,
                "currentModeId": "1",
                "modes": [
                    { "id": "1", "size": { "width": 2560, "height": 1600 }, "refreshRate": 165.0 },
                    { "id": "2", "size": { "width": 2560, "height": 1600 }, "refreshRate": 60.0 }
                ]
            }]
        });

        let expected_plan = RefreshAdvisor::plan(&cfg, "bat", drm_dir.path(), 60)
            .expect("config must produce a refresh plan");
        assert!(
            RefreshAdvisor::apply_command_candidates(RefreshBackend::Unsupported, &expected_plan)
                .is_empty(),
            "Unsupported backend must produce no apply command candidates"
        );

        let mut state = SessionState {
            backend: RefreshBackend::Unsupported,
            drm_root: drm_dir.path().to_path_buf(),
            policy_source: "bat".to_string(),
            policy_mode: Some("bat".to_string()),
            lightbar_notify: None,
            refresh_mode: ucc_config::DisplayRefreshRateMode::Notify,
            requested_hz: 60,
            pending_refresh: Some((42, expected_plan.clone())),
            last_notified_refresh: Some((
                expected_plan.output.clone(),
                expected_plan.target_mode.clone(),
            )),
            last_forced_refresh: None,
            force_retry_attempts: 0,
            refresh_task: None,
            refresh_gen: 0,
            refresh_queued: false,
            lid_task: None,
            lid_gen: 0,
            lid_cmd_task: None,
        };

        state
            .apply_compositor_config_for_refresh(Some(cfg), None, None)
            .await;

        assert!(
            state.pending_refresh.is_none(),
            "pending_refresh must be invalidated when no apply candidates exist"
        );
        assert!(
            state.last_notified_refresh.is_none(),
            "last_notified_refresh must be cleared when no apply candidates exist"
        );
    }

    #[test]
    fn env_timeouts_and_health_poll_are_clamped_to_upper_bounds() {
        assert_eq!(
            crate::parse_rpc_timeout_duration(Some(&u64::MAX.to_string())),
            Duration::from_millis(crate::MAX_RPC_TIMEOUT_MS)
        );
        assert_eq!(
            crate::parse_rpc_timeout_duration(Some("1")),
            Duration::from_millis(50)
        );
        assert_eq!(
            parse_write_rpc_timeout_duration(Some(&u64::MAX.to_string())),
            Duration::from_millis(crate::MAX_RPC_TIMEOUT_MS)
        );
        assert_eq!(
            crate::parse_health_poll_ms(Some(&u64::MAX.to_string())),
            crate::MAX_HEALTH_POLL_MS
        );
        assert_eq!(crate::parse_health_poll_ms(Some("10")), 10_000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_compositor_config_invalidates_pending_refresh_when_offers_disabled() {
        let drm_dir = tempfile::tempdir().unwrap();
        let connector = drm_dir.path().join("card0-eDP-1");
        std::fs::create_dir_all(&connector).unwrap();
        std::fs::write(connector.join("status"), "connected\n").unwrap();

        let cfg = serde_json::json!({
            "outputs": [{
                "name": "eDP-1",
                "connected": true,
                "enabled": true,
                "currentModeId": "1",
                "modes": [
                    { "id": "1", "size": { "width": 2560, "height": 1600 }, "refreshRate": 165.0 },
                    { "id": "2", "size": { "width": 2560, "height": 1600 }, "refreshRate": 60.0 }
                ]
            }]
        });

        let expected_plan = crate::RefreshAdvisor::plan(&cfg, "bat", drm_dir.path(), 60)
            .expect("config must produce a refresh plan");
        let mut state = crate::SessionState {
            backend: crate::RefreshBackend::Kde,
            drm_root: drm_dir.path().to_path_buf(),
            policy_source: "bat".to_string(),
            policy_mode: Some("bat".to_string()),
            lightbar_notify: None,
            refresh_mode: ucc_config::DisplayRefreshRateMode::Notify,
            requested_hz: 60,
            pending_refresh: Some((77, expected_plan.clone())),
            last_notified_refresh: Some((
                expected_plan.output.clone(),
                expected_plan.target_mode.clone(),
            )),
            last_forced_refresh: None,
            force_retry_attempts: 0,
            refresh_task: None,
            refresh_gen: 0,
            refresh_queued: false,
            lid_task: None,
            lid_gen: 0,
            lid_cmd_task: None,
        };

        let conf_dir = tempfile::tempdir().expect("tempdir");
        let conf = conf_dir.path().join("desktop.conf");
        std::fs::write(&conf, "[General]\nrefreshRateNotifications=false\n")
            .expect("write desktop.conf");
        let offers_enabled = state.refresh_offers_enabled_for_path(&conf);
        assert!(
            !offers_enabled,
            "refreshRateNotifications=false must suppress offers even when requested_hz > 0"
        );

        state
            .apply_compositor_config_for_refresh_with_pref(Some(cfg), None, None, offers_enabled)
            .await;

        assert!(
            state.pending_refresh.is_none(),
            "pending_refresh must be invalidated when refreshRateNotifications is disabled"
        );
        assert!(
            state.last_notified_refresh.is_none(),
            "last_notified_refresh must be cleared when refreshRateNotifications is disabled"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_policy_modes_off_notify_and_force_behave_accurately() {
        let drm_dir = tempfile::tempdir().unwrap();
        let connector = drm_dir.path().join("card0-eDP-1");
        std::fs::create_dir_all(&connector).unwrap();
        std::fs::write(connector.join("status"), "connected\n").unwrap();

        let cfg = serde_json::json!({
            "outputs": [{
                "name": "eDP-1",
                "connected": true,
                "enabled": true,
                "currentModeId": "1",
                "modes": [
                    { "id": "1", "size": { "width": 2560, "height": 1600 }, "refreshRate": 240.0 },
                    { "id": "2", "size": { "width": 2560, "height": 1600 }, "refreshRate": 60.0 }
                ]
            }]
        });
        let expected_plan = crate::RefreshAdvisor::plan(&cfg, "bat", drm_dir.path(), 60)
            .expect("config must produce a refresh plan");
        let make_state = |mode| crate::SessionState {
            backend: crate::RefreshBackend::Kde,
            drm_root: drm_dir.path().to_path_buf(),
            policy_source: "bat".to_string(),
            policy_mode: Some("bat".to_string()),
            lightbar_notify: None,
            refresh_mode: mode,
            requested_hz: 60,
            pending_refresh: Some((99, expected_plan.clone())),
            last_notified_refresh: Some((
                expected_plan.output.clone(),
                expected_plan.target_mode.clone(),
            )),
            last_forced_refresh: None,
            force_retry_attempts: 0,
            refresh_task: None,
            refresh_gen: 0,
            refresh_queued: false,
            lid_task: None,
            lid_gen: 0,
            lid_cmd_task: None,
        };

        // Off clears pending and never returns a force plan.
        let mut off_state = make_state(ucc_config::DisplayRefreshRateMode::Off);
        assert!(off_state
            .apply_compositor_config_for_refresh_with_pref(Some(cfg.clone()), None, None, true)
            .await
            .is_none());
        assert!(off_state.pending_refresh.is_none());
        assert!(off_state.last_forced_refresh.is_none());

        // Notify never auto-applies (returns None) and clears pending when offers_enabled=false.
        let mut notify_state = make_state(ucc_config::DisplayRefreshRateMode::Notify);
        assert!(notify_state
            .apply_compositor_config_for_refresh_with_pref(Some(cfg.clone()), None, None, false)
            .await
            .is_none());
        assert!(notify_state.pending_refresh.is_none());

        // Force returns plan even with offers_enabled=false, clears pending, and deduplicates.
        let mut force_state = make_state(ucc_config::DisplayRefreshRateMode::Force);
        let plan = force_state
            .apply_compositor_config_for_refresh_with_pref(Some(cfg.clone()), None, None, false)
            .await;
        assert!(plan.is_some());
        assert!(force_state.pending_refresh.is_none());
        assert!(force_state
            .apply_compositor_config_for_refresh_with_pref(Some(cfg), None, None, false)
            .await
            .is_none());
    }
}
