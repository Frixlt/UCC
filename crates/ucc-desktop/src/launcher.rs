// SPDX-License-Identifier: GPL-3.0-or-later

//! Locates and launches `ucc-gui` with optional `XDG_ACTIVATION_TOKEN` handoff.

use std::collections::HashSet;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command as TokioCommand;

fn is_executable_file(path: &Path) -> bool {
    let is_file = std::fs::metadata(path).is_ok_and(|m| m.is_file());
    #[cfg(unix)]
    {
        is_file && nix::unistd::access(path, nix::unistd::AccessFlags::X_OK).is_ok()
    }
    #[cfg(windows)]
    {
        is_file
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "exe" | "cmd" | "bat" | "com"
                    )
                })
    }
    #[cfg(not(any(unix, windows)))]
    {
        is_file
    }
}

fn find_binary_named(env_var: &str, name: &str, fallbacks: &[&str]) -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os(env_var) {
        let p = PathBuf::from(explicit);
        if !p.as_os_str().is_empty() {
            if !p.is_absolute() {
                tracing::warn!(
                    env_var,
                    path = %p.display(),
                    "Ignoring non-absolute explicit binary override path"
                );
                return None;
            }
            return is_executable_file(&p).then_some(p);
        }
    }

    let bin_name = if std::env::consts::EXE_SUFFIX.is_empty()
        || name.ends_with(std::env::consts::EXE_SUFFIX)
    {
        name.to_string()
    } else {
        format!("{name}{}", std::env::consts::EXE_SUFFIX)
    };
    let mut seen_dirs = HashSet::new();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            seen_dirs.insert(dir.to_path_buf());
            let sibling = dir.join(&bin_name);
            if is_executable_file(&sibling) {
                return Some(sibling);
            }
        }
    }

    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            if !dir.is_absolute() || !seen_dirs.insert(dir.clone()) {
                continue;
            }
            let candidate = dir.join(&bin_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    for fallback in fallbacks {
        let p = Path::new(fallback);
        if let Some(parent) = p.parent() {
            if seen_dirs.contains(parent)
                && p.file_name()
                    .is_some_and(|f| f == std::ffi::OsStr::new(&bin_name))
            {
                continue;
            }
        }
        if is_executable_file(p) {
            return Some(p.to_path_buf());
        }
    }

    None
}

pub fn find_gui_binary() -> Option<PathBuf> {
    #[cfg(unix)]
    const FALLBACKS: &[&str] = &["/usr/bin/ucc-ui", "/usr/local/bin/ucc-ui"];
    #[cfg(windows)]
    const FALLBACKS: &[&str] = &[
        r"C:\Program Files\UCC\ucc-ui.exe",
        r"C:\Program Files (x86)\UCC\ucc-ui.exe",
    ];
    #[cfg(not(any(unix, windows)))]
    const FALLBACKS: &[&str] = &[];
    find_binary_named("UCC_GUI_BIN", "ucc-ui", FALLBACKS)
}

pub fn find_preview_gui_binary() -> Option<PathBuf> {
    find_binary_named("UCC_GUI_PREVIEW_BIN", "ucc-ui-preview", &[])
}

pub const GUI_DBUS_SERVICE: &str = "com.uniwill.UccGui";
pub const GUI_DBUS_PREVIEW_SERVICE: &str = "com.uniwill.UccGuiPreview";
pub const GUI_DBUS_PATH: &str = "/com/uniwill/UccGui";
pub const GUI_DBUS_PREVIEW_PATH: &str = "/com/uniwill/UccGuiPreview";
pub const GUI_DBUS_INTERFACE: &str = "com.uniwill.UccGui";
pub const GUI_DBUS_ACTIVATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

fn is_dbus_unknown_method(err: &zbus::Error) -> bool {
    ucc_dbus::is_unknown_method(err)
}

fn is_dbus_service_absent(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::MethodError(name, _, _) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
        ),
        zbus::Error::FDO(fdo) => matches!(
            fdo.as_ref(),
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)
        ),
        zbus::Error::InputOutput(_) | zbus::Error::Address(_) => true,
        _ => false,
    }
}

static GUI_WAIT_TASKS: std::sync::OnceLock<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>> =
    std::sync::OnceLock::new();

fn gui_wait_tasks() -> &'static std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>> {
    GUI_WAIT_TASKS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

fn track_gui_wait_task(handle: tokio::task::JoinHandle<()>) {
    let mut tasks = gui_wait_tasks().lock().unwrap_or_else(|e| e.into_inner());
    tasks.retain(|t| !t.is_finished());
    tasks.push(handle);
}

/// Joins in-flight Tokio child-wait tasks for spawned GUI processes up to `timeout`.
pub async fn drain_gui_wait_tasks(timeout: std::time::Duration) {
    let tasks = {
        let mut guard = gui_wait_tasks().lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|t| !t.is_finished());
        std::mem::take(&mut *guard)
    };
    if tasks.is_empty() {
        return;
    }
    let mut join_set = tokio::task::JoinSet::new();
    for task in tasks {
        join_set.spawn(async move {
            let _ = task.await;
        });
    }
    let _ = tokio::time::timeout(timeout, async move {
        while join_set.join_next().await.is_some() {}
    })
    .await;
}

fn spawn_gui_binary_tokio(
    handle: &tokio::runtime::Handle,
    bin: &Path,
    activation_token: Option<&str>,
    preview: bool,
) -> std::io::Result<()> {
    let _guard = handle.enter();
    let mut cmd = TokioCommand::new(bin);
    cmd.arg("--show")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        cmd.env_remove("DESKTOP_STARTUP_ID");
        cmd.process_group(0);
    }
    if preview {
        cmd.env("UCC_READ_ONLY_PREVIEW", "1");
    } else {
        cmd.env_remove("UCC_READ_ONLY_PREVIEW");
    }
    #[cfg(unix)]
    if let Some(token) = activation_token.filter(|t| !t.trim().is_empty()) {
        cmd.env("XDG_ACTIVATION_TOKEN", token);
    } else {
        cmd.env_remove("XDG_ACTIVATION_TOKEN");
    }
    #[cfg(not(unix))]
    let _ = activation_token;
    let mut child = cmd.spawn()?;
    let wait_task = handle.spawn(async move {
        match child.wait().await {
            Ok(status) if !status.success() => {
                tracing::warn!(?status, "Spawned ucc-ui exited with non-zero status");
            }
            Ok(_) => {}
            Err(err) => tracing::debug!("Failed to reap spawned GUI process: {err}"),
        }
    });
    track_gui_wait_task(wait_task);
    Ok(())
}

fn spawn_gui_binary(bin: &Path, activation_token: Option<&str>) -> std::io::Result<()> {
    crate::reaper::drain_finished_children();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return spawn_gui_binary_tokio(&handle, bin, activation_token, false);
    }
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("--show")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        cmd.env_remove("DESKTOP_STARTUP_ID");
        cmd.process_group(0);
    }
    cmd.env_remove("UCC_READ_ONLY_PREVIEW");
    #[cfg(unix)]
    if let Some(token) = activation_token.filter(|t| !t.trim().is_empty()) {
        cmd.env("XDG_ACTIVATION_TOKEN", token);
    } else {
        cmd.env_remove("XDG_ACTIVATION_TOKEN");
    }
    #[cfg(not(unix))]
    let _ = activation_token;
    crate::reaper::enqueue_and_reap(cmd.spawn()?);
    Ok(())
}

pub fn launch_gui(activation_token: Option<&str>) -> std::io::Result<()> {
    let bin = find_gui_binary().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "ucc-ui executable not found in UCC_GUI_BIN, sibling directory, or PATH",
        )
    })?;
    spawn_gui_binary(&bin, activation_token)
}

pub async fn activate_gui_dbus_on(
    conn: &zbus::Connection,
    service_name: &str,
    activation_token: Option<&str>,
) -> zbus::Result<()> {
    let object_path = if service_name == GUI_DBUS_PREVIEW_SERVICE {
        GUI_DBUS_PREVIEW_PATH
    } else {
        GUI_DBUS_PATH
    };
    let proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(conn)
        .destination(service_name)?
        .path(object_path)?
        .interface(GUI_DBUS_INTERFACE)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    if let Some(token) = activation_token.filter(|t| !t.trim().is_empty()) {
        match proxy.call::<_, _, ()>("ActivateWithToken", &(token,)).await {
            Ok(()) => return Ok(()),
            Err(err) if is_dbus_unknown_method(&err) => {}
            Err(err) => return Err(err),
        }
    }
    proxy.call::<_, _, ()>("Activate", &()).await
}

pub async fn activate_gui_dbus(activation_token: Option<&str>, preview: bool) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let service = if preview {
        GUI_DBUS_PREVIEW_SERVICE
    } else {
        GUI_DBUS_SERVICE
    };
    activate_gui_dbus_on(&conn, service, activation_token).await
}

pub async fn activate_or_launch_gui(
    activation_token: Option<&str>,
    preview: bool,
) -> std::io::Result<()> {
    match tokio::time::timeout(
        GUI_DBUS_ACTIVATION_TIMEOUT,
        activate_gui_dbus(activation_token, preview),
    )
    .await
    {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(ref err)) if is_dbus_service_absent(err) => {}
        Ok(Err(err)) => {
            return Err(std::io::Error::other(format!(
                "GUI D-Bus activation failed: {err}"
            )));
        }
        Err(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "GUI D-Bus activation timed out",
            ));
        }
    }
    let handle = tokio::runtime::Handle::current();
    if preview {
        let bin = tokio::task::spawn_blocking(find_preview_gui_binary)
            .await
            .map_err(|err| std::io::Error::other(format!("GUI lookup task failed: {err}")))?
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "Preview ucc-ui instance not running and no preview binary available",
                )
            })?;
        spawn_gui_binary_tokio(&handle, &bin, activation_token, true)
    } else {
        let bin = tokio::task::spawn_blocking(find_gui_binary)
            .await
            .map_err(|err| std::io::Error::other(format!("GUI lookup task failed: {err}")))?
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "ucc-ui executable not found in UCC_GUI_BIN, sibling directory, or PATH",
                )
            })?;
        spawn_gui_binary_tokio(&handle, &bin, activation_token, false)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Child;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use crate::ENV_LOCK;
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let base = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_else(std::env::temp_dir);
            let path = base.join(format!("{prefix}-{}-{seq}", std::process::id()));
            std::fs::create_dir_all(&path).expect("failed to create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct EnvGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, val: impl AsRef<std::ffi::OsStr>) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, val);
            Self { key, prev }
        }

        fn remove(key: &'static str) -> Self {
            let prev = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    struct PrivateDbusDaemon {
        child: Child,
        address: String,
    }

    impl PrivateDbusDaemon {
        async fn spawn() -> Self {
            let child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed to run launcher D-Bus tests");
            let mut daemon = Self {
                child,
                address: String::new(),
            };
            let stdout = daemon.child.stdout.take().expect("piped stdout");
            let line = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(move || {
                    let mut reader = BufReader::new(stdout);
                    let mut line = String::new();
                    reader
                        .read_line(&mut line)
                        .expect("failed reading dbus-daemon address");
                    line
                }),
            )
            .await
            .expect("timed out reading dbus-daemon address")
            .expect("dbus-daemon address reader panicked");
            let address = line.trim().to_string();
            assert!(!address.is_empty(), "empty dbus-daemon address");
            daemon.address = address;
            daemon
        }
    }

    impl Drop for PrivateDbusDaemon {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    struct FailingGuiService {
        calls: Arc<StdMutex<Vec<String>>>,
    }

    #[zbus::interface(name = "com.uniwill.UccGui")]
    impl FailingGuiService {
        async fn activate(&self) {
            self.calls.lock().unwrap().push("Activate".to_string());
        }

        async fn activate_with_token(&self, _token: &str) -> zbus::fdo::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push("ActivateWithToken".to_string());
            Err(zbus::fdo::Error::Failed(
                "simulated non-UnknownMethod failure".to_string(),
            ))
        }
    }

    #[test]
    fn temp_dir_guard_uses_executable_base_dir() {
        let tmp = TempDirGuard::new("ucc-exec-base");
        assert!(tmp.path().is_dir());
        if let Some(exe_dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            assert_eq!(tmp.path().parent(), Some(exe_dir.as_path()));
        }
    }

    #[test]
    fn find_gui_binary_returns_none_or_executable() {
        let _lock = ENV_LOCK.blocking_lock();
        if let Some(path) = find_gui_binary() {
            assert!(is_executable_file(&path));
        }
    }

    #[test]
    fn is_executable_file_rejects_directories_and_non_executable_files() {
        let tmp = TempDirGuard::new("ucc-exec-check");
        assert!(!is_executable_file(tmp.path()));

        let non_exec = tmp.path().join("plain-file");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable_file(&non_exec));

        let exec_file = tmp.path().join("exec-file");
        std::fs::write(&exec_file, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exec_file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable_file(&exec_file));
    }

    #[test]
    fn find_binary_named_skips_empty_and_relative_path_entries() {
        let _lock = ENV_LOCK.blocking_lock();
        let tmp = TempDirGuard::new("ucc-path-abs");
        let abs_bin = tmp.path().join("ucc-test-unique-bin");
        std::fs::write(&abs_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&abs_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _explicit = EnvGuard::remove("UCC_TEST_UNIQUE_BIN");
        let _path = EnvGuard::set("PATH", format!(":.:relative/dir:{}", tmp.path().display()));
        let found = find_binary_named("UCC_TEST_UNIQUE_BIN", "ucc-test-unique-bin", &[]);
        assert_eq!(found, Some(abs_bin));

        let _path_only_rel = EnvGuard::set("PATH", ":.:relative/dir");
        let not_found = find_binary_named("UCC_TEST_UNIQUE_BIN", "ucc-test-unique-bin", &[]);
        assert!(not_found.is_none());
    }

    #[test]
    fn find_binary_named_rejects_relative_explicit_env_override() {
        let _lock = ENV_LOCK.blocking_lock();
        let tmp = TempDirGuard::new("ucc-env-abs");
        let abs_bin = tmp.path().join("ucc-test-env-bin");
        std::fs::write(&abs_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&abs_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _path = EnvGuard::set("PATH", "");
        let _rel_override = EnvGuard::set("UCC_TEST_ENV_BIN", "./ucc-test-env-bin");
        assert!(find_binary_named("UCC_TEST_ENV_BIN", "ucc-test-env-bin", &[]).is_none());

        let _abs_override = EnvGuard::set("UCC_TEST_ENV_BIN", &abs_bin);
        assert_eq!(
            find_binary_named("UCC_TEST_ENV_BIN", "ucc-test-env-bin", &[]),
            Some(abs_bin)
        );
    }

    #[tokio::test]
    async fn preview_activation_never_falls_back_to_production_gui() {
        let _lock = ENV_LOCK.lock().await;
        let daemon = PrivateDbusDaemon::spawn().await;
        let tmp = TempDirGuard::new("ucc-r09-test");

        let prod_marker = tmp.path().join("prod-launched");
        let prod_bin = tmp.path().join("ucc-gui");
        std::fs::write(
            &prod_bin,
            format!("#!/bin/sh\ntouch \"{}\"\n", prod_marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&prod_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _bus_guard = EnvGuard::set("DBUS_SESSION_BUS_ADDRESS", &daemon.address);
        let _bin_guard = EnvGuard::set("UCC_GUI_BIN", &prod_bin);
        let _preview_guard = EnvGuard::remove("UCC_GUI_PREVIEW_BIN");
        let _path_guard = EnvGuard::set("PATH", tmp.path());

        let res = activate_or_launch_gui(None, true).await;
        assert!(res.is_err());
        assert!(!prod_marker.exists());
    }

    #[tokio::test]
    async fn async_gui_spawn_uses_tokio_process_and_reaps_child_without_zombies() {
        let _lock = ENV_LOCK.lock().await;
        let tmp = TempDirGuard::new("ucc-tokio-spawn-test");
        let marker = tmp.path().join("spawned.txt");
        let fake_bin = tmp.path().join("fake-gui");
        let marker_tmp = tmp.path().join("spawned.tmp");
        let pid_file = tmp.path().join("child.pid");
        std::fs::write(
            &fake_bin,
            format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > \"{pid}\"\nprintf '%s|%s|%s' \"$*\" \"${{XDG_ACTIVATION_TOKEN:-}}\" \"${{DESKTOP_STARTUP_ID:-}}\" > \"{tmp}\" && mv \"{tmp}\" \"{dst}\"\n",
                pid = pid_file.display(),
                tmp = marker_tmp.display(),
                dst = marker.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _startup_guard = EnvGuard::set("DESKTOP_STARTUP_ID", "stale-startup-id");
        let _tok_guard = EnvGuard::set("XDG_ACTIVATION_TOKEN", "stale-parent-tok");

        let handle = tokio::runtime::Handle::current();
        spawn_gui_binary_tokio(&handle, &fake_bin, Some("tok-123"), false).unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !marker.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let contents = std::fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(contents, "--show|tok-123|");

        // Verify spawned child is reaped (no zombie left in /proc/<pid>/stat).
        let child_pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let reap_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < reap_deadline {
            let proc_stat = format!("/proc/{child_pid}/stat");
            if !std::path::Path::new(&proc_stat).exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            !std::path::Path::new(&format!("/proc/{child_pid}/stat")).exists(),
            "spawned GUI child {child_pid} must be reaped without lingering as a zombie"
        );

        let _ = std::fs::remove_file(&marker);
        spawn_gui_binary_tokio(&handle, &fake_bin, None, false).unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !marker.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let contents_no_tok = std::fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(contents_no_tok, "--show||");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn activate_gui_dbus_on_does_not_fallback_on_non_unknown_method_error() {
        let _lock = ENV_LOCK.lock().await;
        let daemon = PrivateDbusDaemon::spawn().await;
        let calls = Arc::new(StdMutex::new(Vec::new()));

        let _gui_conn = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .name(GUI_DBUS_SERVICE)
            .unwrap()
            .serve_at(
                GUI_DBUS_PATH,
                FailingGuiService {
                    calls: Arc::clone(&calls),
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();

        let client_conn = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();

        let err = activate_gui_dbus_on(&client_conn, GUI_DBUS_SERVICE, Some("fresh-tok"))
            .await
            .expect_err("non-UnknownMethod error must not fall back to Activate");
        assert!(!is_dbus_unknown_method(&err));
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["ActivateWithToken".to_string()]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn activate_or_launch_gui_does_not_spawn_on_non_service_absent_error() {
        let _lock = ENV_LOCK.lock().await;
        let daemon = PrivateDbusDaemon::spawn().await;
        let tmp = TempDirGuard::new("ucc-no-dup-spawn");
        let calls = Arc::new(StdMutex::new(Vec::new()));

        let _gui_conn = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .name(GUI_DBUS_SERVICE)
            .unwrap()
            .serve_at(
                GUI_DBUS_PATH,
                FailingGuiService {
                    calls: Arc::clone(&calls),
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();

        let marker = tmp.path().join("duplicate-spawned");
        let fake_bin = tmp.path().join("ucc-gui");
        std::fs::write(
            &fake_bin,
            format!("#!/bin/sh\ntouch \"{}\"\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _bus_guard = EnvGuard::set("DBUS_SESSION_BUS_ADDRESS", &daemon.address);
        let _bin_guard = EnvGuard::set("UCC_GUI_BIN", &fake_bin);

        let err = activate_or_launch_gui(Some("fresh-tok"), false)
            .await
            .expect_err("non-ServiceUnknown D-Bus error must return Err instead of spawning");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert!(!marker.exists());
    }

    #[test]
    fn explicit_nonexistent_gui_bin_fails_closed_without_system_fallback() {
        let _lock = ENV_LOCK.blocking_lock();
        let _bin_guard = EnvGuard::set("UCC_GUI_BIN", "/nonexistent/ucc-gui-test-override");
        assert_eq!(find_gui_binary(), None);
    }
}
