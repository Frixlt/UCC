// SPDX-License-Identifier: GPL-3.0-or-later

//! Root sleep/resume helper saving and restoring volatile runtime state across suspend (`ISSUE-04`, `M14`).

#![cfg_attr(not(windows), forbid(unsafe_code))]

#[cfg(unix)]
mod unix_impl {
    use nix::unistd::geteuid;
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::Duration;
    use ucc_config::{is_read_only_preview, ConfigManager};
    use ucc_dbus::{
        DBUS_INTERFACE, DBUS_INTERFACE_ALT, DBUS_PATH, DBUS_PATH_ALT, DBUS_SERVICE,
        DBUS_SERVICE_ALT,
    };
    use ucc_hardware::traits::Clock;
    use ucc_hardware::{DmiInfo, RealSysfs, Sysfs};
    use uccd::{
        resolve_systemctl_bin, select_platform_backend, SleepOperations, SleepState,
        SleepStateStore, WakeupPolicy, ENV_PLATFORM_BACKEND,
    };

    fn resolve_dbus_targets(
        service_env: Option<&str>,
        session_env: Option<&str>,
    ) -> (bool, Vec<(String, &'static str, &'static str)>) {
        let target = ucc_dbus::resolve_dbus_target(service_env, session_env);
        let custom_service = service_env
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let targets = match custom_service {
            Some(svc) if svc == DBUS_SERVICE_ALT => vec![
                (svc.clone(), DBUS_PATH_ALT, DBUS_INTERFACE_ALT),
                (svc, DBUS_PATH, DBUS_INTERFACE),
            ],
            Some(svc) => vec![(svc, DBUS_PATH, DBUS_INTERFACE)],
            None => vec![
                (DBUS_SERVICE.to_string(), DBUS_PATH, DBUS_INTERFACE),
                (
                    DBUS_SERVICE_ALT.to_string(),
                    DBUS_PATH_ALT,
                    DBUS_INTERFACE_ALT,
                ),
            ],
        };
        (target.use_session, targets)
    }
    const MAX_CHILD_OUTPUT_BYTES: u64 = 1024 * 1024;

    fn systemctl_bin() -> String {
        let env_override = std::env::var("UCC_SYSTEMCTL").ok();
        resolve_systemctl_bin(env_override.as_deref(), cfg!(test))
    }

    fn spawn_pipe_reader<R: Read + Send + 'static>(
        pipe: Option<R>,
        name: &'static str,
    ) -> Option<std::thread::JoinHandle<Vec<u8>>> {
        let mut reader = pipe?;
        match std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let mut buf = Vec::new();
                let _ = reader
                    .by_ref()
                    .take(MAX_CHILD_OUTPUT_BYTES)
                    .read_to_end(&mut buf);
                let _ = std::io::copy(&mut reader, &mut std::io::sink());
                buf
            }) {
            Ok(handle) => Some(handle),
            Err(err) => {
                super::write_stderr_line(&format!(
                    "Warning: failed to spawn {name} pipe reader thread: {err}"
                ));
                None
            }
        }
    }

    fn join_pipe_reader_with_timeout(
        handle: Option<std::thread::JoinHandle<Vec<u8>>>,
        timeout: Duration,
    ) -> Vec<u8> {
        let Some(handle) = handle else {
            return Vec::new();
        };
        let deadline = ucc_hardware::traits::RealClock.now() + timeout;
        let mut backoff_ms = 1u64;
        while !handle.is_finished() {
            let now = ucc_hardware::traits::RealClock.now();
            if now >= deadline {
                return Vec::new();
            }
            let sleep_dur = Duration::from_millis(backoff_ms).min(deadline - now);
            std::thread::sleep(sleep_dur);
            backoff_ms = (backoff_ms * 2).min(10);
        }
        match handle.join() {
            Ok(bytes) => bytes,
            Err(err) => {
                let panic_msg = ucc_dbus::format_panic_payload(err);
                super::write_stderr_line(&format!(
                    "Warning: systemctl pipe reader thread panicked: {panic_msg}"
                ));
                Vec::new()
            }
        }
    }

    pub(super) fn build_systemctl_args(verb: &str) -> Vec<&str> {
        let mut args = vec![verb, "uccd.service", "--no-pager", "--no-ask-password"];
        match verb {
            "show" => args.extend(["--property=ActiveState", "--value"]),
            // Avoid circular deadlock from uccd-sleep ExecStopPost (After=systemd-suspend.service).
            "start" => args.push("--no-block"),
            _ => {}
        }
        args
    }

    fn run_systemctl(verb: &str) -> Result<String, String> {
        let mut cmd = Command::new(systemctl_bin());
        cmd.env_remove("LD_PRELOAD")
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("LD_AUDIT")
            .env_remove("SYSTEMD_PAGER")
            .env_remove("SYSTEMD_LESS")
            .env_remove("PAGER")
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .env("LANG", "C")
            .args(build_systemctl_args(verb));
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| "Cannot start systemctl".to_string())?;

        // Drain stdout/stderr concurrently on dedicated threads so large child output can never
        // fill the OS pipe buffer and deadlock while waiting for exit.
        let stdout_handle = spawn_pipe_reader(child.stdout.take(), "ucc-sleep-stdout");
        let stderr_handle = spawn_pipe_reader(child.stderr.take(), "ucc-sleep-stderr");

        let deadline = ucc_hardware::traits::RealClock.now() + Duration::from_secs(20);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if ucc_hardware::traits::RealClock.now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = join_pipe_reader_with_timeout(
                            stdout_handle,
                            Duration::from_millis(200),
                        );
                        let _ = join_pipe_reader_with_timeout(
                            stderr_handle,
                            Duration::from_millis(200),
                        );
                        return Err("systemctl timed out".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ =
                        join_pipe_reader_with_timeout(stdout_handle, Duration::from_millis(200));
                    let _ =
                        join_pipe_reader_with_timeout(stderr_handle, Duration::from_millis(200));
                    return Err(format!("systemctl wait failed: {e}"));
                }
            }
        };

        let stdout_bytes = join_pipe_reader_with_timeout(stdout_handle, Duration::from_secs(2));
        let stderr_bytes = join_pipe_reader_with_timeout(stderr_handle, Duration::from_secs(2));

        if status.success() {
            return Ok(String::from_utf8_lossy(&stdout_bytes).trim().to_string());
        }
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        Err(format!("systemctl {verb} failed: {}", stderr.trim()))
    }

    /// Ensures firmware automatic fan control (`RamFan 1.5` auto on `uwcc` or EC auto on `tuxedo_io`),
    /// clears `0x0741 BIT(0)` (`set_mode_enable(false)`), and disables `PWUP` safely across
    /// suspend/resume transitions.
    fn restore_platform_safe_sleep_state(settings_choice: Option<&str>) {
        let sysfs: Arc<dyn Sysfs> = Arc::new(RealSysfs);
        let dmi = DmiInfo::read_from_sysfs(sysfs.as_ref());
        let env_override = std::env::var(ENV_PLATFORM_BACKEND).ok();
        let backend =
            select_platform_backend(env_override.as_deref(), settings_choice, &dmi, &sysfs);
        if !backend.is_available() {
            return;
        }
        match backend.set_pwup(false, 0) {
            Ok(()) | Err(ucc_hardware::PlatformError::Unsupported(_)) => {}
            Err(err) => {
                super::write_stderr_line(&format!(
                    "ucc-sleep: warning: failed to disable PWUP during sleep transition: {err}"
                ));
            }
        }
        match backend.set_mode_enable(false) {
            Ok(()) | Err(ucc_hardware::PlatformError::Unsupported(_)) => {}
            Err(err) => {
                super::write_stderr_line(&format!(
                    "ucc-sleep: warning: failed to disable EC mode-enable (0x0741 BIT(0)) during sleep transition: {err}"
                ));
            }
        }
        if let Err(err) = backend.set_fans_auto() {
            super::write_stderr_line(&format!(
                "ucc-sleep: warning: failed to restore firmware fan auto control during sleep transition: {err}"
            ));
        }
    }

    struct SystemdSleepOps;

    impl SleepOperations for SystemdSleepOps {
        fn is_daemon_active(&self) -> Result<bool, String> {
            let state = run_systemctl("show")?;
            match state.as_str() {
                "active" | "activating" | "reloading" => Ok(true),
                "inactive" | "failed" => Ok(false),
                other => Err(format!("Daemon state is unstable: {other}")),
            }
        }

        fn capture_runtime_state(&self) -> Result<SleepState, String> {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let handle = std::thread::Builder::new()
                .name("ucc-sleep-dbus".to_string())
                .spawn(move || {
                    let res = (|| -> Result<SleepState, String> {
                        let (service_env, session_env) = if cfg!(test) {
                            (
                                std::env::var("UCCD_DBUS_SERVICE").ok(),
                                std::env::var("UCCD_DBUS_SESSION").ok(),
                            )
                        } else {
                            (None, None)
                        };
                        let (use_session, targets) =
                            resolve_dbus_targets(service_env.as_deref(), session_env.as_deref());
                        let conn = if use_session {
                            zbus::blocking::Connection::session()
                                .map_err(|e| format!("Cannot connect to session D-Bus: {e}"))?
                        } else {
                            zbus::blocking::Connection::system()
                                .map_err(|e| format!("Cannot connect to system D-Bus: {e}"))?
                        };
                        let mut last_err =
                            "No D-Bus target candidates available for uccd".to_string();
                        let mut captured: Option<(String, bool)> = None;
                        for (service, path, iface) in targets {
                            let proxy =
                                match zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(
                                    &conn,
                                )
                                .destination(service.as_str())
                                .map_err(|e| format!("Invalid D-Bus destination: {e}"))
                                .and_then(|b| {
                                    b.path(path).map_err(|e| format!("Invalid D-Bus path: {e}"))
                                })
                                .and_then(|b| {
                                    b.interface(iface)
                                        .map_err(|e| format!("Invalid D-Bus interface: {e}"))
                                })
                                .map(|b| b.cache_properties(zbus::proxy::CacheProperties::No))
                                .and_then(|b| {
                                    b.build()
                                        .map_err(|e| format!("Cannot build uccd D-Bus proxy: {e}"))
                                }) {
                                    Ok(p) => p,
                                    Err(err) => {
                                        last_err = err;
                                        continue;
                                    }
                                };
                            let policy_json: String = match proxy.call("GetPowerPolicyJSON", &()) {
                                Ok(v) => v,
                                Err(e) => {
                                    last_err = format!("Cannot capture GetPowerPolicyJSON: {e}");
                                    continue;
                                }
                            };
                            let cooler_enabled: bool = match proxy.call("IsWaterCoolerEnabled", &())
                            {
                                Ok(v) => v,
                                Err(e) => {
                                    last_err = format!("Cannot capture IsWaterCoolerEnabled: {e}");
                                    continue;
                                }
                            };
                            captured = Some((policy_json, cooler_enabled));
                            break;
                        }
                        let (policy_json, cooler_enabled) = captured.ok_or(last_err)?;
                        let parsed: serde_json::Value = serde_json::from_str(&policy_json)
                            .map_err(|e| format!("Invalid GetPowerPolicyJSON: {e}"))?;
                        let manual_mode = parsed
                            .get("manual_mode")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if !SleepState::valid_mode(&manual_mode) {
                            return Err("Invalid daemon runtime state".to_string());
                        }
                        Ok(SleepState {
                            was_active: true,
                            manual_mode,
                            cooler_enabled,
                        })
                    })();
                    let _ = tx.send(res);
                })
                .map_err(|e| format!("Cannot spawn D-Bus state capture thread: {e}"))?;
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(res) => {
                    if let Err(err) = handle.join() {
                        let panic_msg = ucc_dbus::format_panic_payload(err);
                        super::write_stderr_line(&format!(
                            "Warning: ucc-sleep-dbus thread panicked: {panic_msg}"
                        ));
                    }
                    res
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    Err("Timed out capturing daemon runtime state over D-Bus".to_string())
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => match handle.join() {
                    Ok(()) => Err(
                        "D-Bus state capture thread disconnected without sending result"
                            .to_string(),
                    ),
                    Err(err) => Err(format!(
                        "D-Bus state capture thread panicked: {}",
                        ucc_dbus::format_panic_payload(err)
                    )),
                },
            }
        }

        fn stop_daemon(&self) -> Result<(), String> {
            run_systemctl("stop").map(|_| ())
        }

        fn start_daemon(&self) -> Result<(), String> {
            run_systemctl("start").map(|_| ())
        }
    }

    fn load_sleep_config() -> (bool, Option<String>) {
        let mut wake_only = true;
        let mut platform_choice: Option<String> = None;
        if let Some(read_path) = ConfigManager::new().resolve_read_path() {
            if let Ok((settings, _)) = ConfigManager::load_with_recovery(&read_path) {
                platform_choice = settings.platform_backend;
                if let Some(pd) = settings.power_devices {
                    if let Some(w) = pd
                        .get("lid")
                        .and_then(|l| l.get("wakeOnlyLidAndKeyboard"))
                        .and_then(|v| v.as_bool())
                    {
                        wake_only = w;
                    }
                }
            }
        }
        (wake_only, platform_choice)
    }

    fn is_corrupt_snapshot_err(err: &str) -> bool {
        err == "Invalid sleep snapshot" || err == "Sleep snapshot exceeds maximum size"
    }

    fn run() -> Result<(), String> {
        if is_read_only_preview() {
            return Err("Sleep integration is disabled in read-only previews".to_string());
        }
        let args: Vec<String> = std::env::args().collect();
        if geteuid().as_raw() != 0
            || args.len() != 2
            || (args[1] != "prepare" && args[1] != "resume")
        {
            return Err("Usage (root only): ucc-sleep prepare|resume".to_string());
        }

        let store = SleepStateStore::default();
        let ops = SystemdSleepOps;

        if args[1] == "prepare" {
            let (wake_only, platform_choice) = load_sleep_config();
            let wakeup_res = WakeupPolicy::default().apply(wake_only, &RealSysfs);
            if wakeup_res.failed > 0 {
                super::write_stderr_line(&format!(
                    "ucc-sleep: warning: wakeup policy before sleep had {} failure(s) (enabled={}, disabled={})",
                    wakeup_res.failed, wakeup_res.enabled, wakeup_res.disabled
                ));
            }
            let active = ops.is_daemon_active()?;
            let loaded = store.load();
            if active {
                return match loaded {
                    Ok(Some(_)) => store.clear(),
                    Ok(None) => Ok(()),
                    Err(e) if is_corrupt_snapshot_err(&e) => {
                        let _ = store.clear();
                        Ok(())
                    }
                    Err(e) => Err(e),
                };
            }
            match loaded {
                Ok(Some(_)) => {}
                Ok(None) => store.save(&SleepState::default())?,
                Err(e) if is_corrupt_snapshot_err(&e) => store.save(&SleepState::default())?,
                Err(e) => return Err(e),
            }
            restore_platform_safe_sleep_state(platform_choice.as_deref());
            Ok(())
        } else {
            let restore_if_inactive = || {
                if matches!(ops.is_daemon_active(), Ok(false)) {
                    let (_, platform_choice) = load_sleep_config();
                    restore_platform_safe_sleep_state(platform_choice.as_deref());
                }
            };
            match store.load() {
                Ok(Some(state)) if state.was_active => {
                    let res = ops.start_daemon();
                    if res.is_err() {
                        restore_if_inactive();
                    }
                    res
                }
                Ok(Some(_)) => {
                    let res = store.clear();
                    restore_if_inactive();
                    res
                }
                Ok(None) => {
                    restore_if_inactive();
                    Ok(())
                }
                Err(err) => {
                    if is_corrupt_snapshot_err(&err) {
                        super::write_stderr_line(&format!(
                            "ucc-sleep: clearing corrupted sleep snapshot: {err}"
                        ));
                        let _ = store.clear();
                    } else {
                        super::write_stderr_line(&format!(
                            "ucc-sleep: preserving unreadable/unsafe sleep snapshot: {err}"
                        ));
                    }
                    restore_if_inactive();
                    Err(err)
                }
            }
        }
    }

    pub fn main() {
        if let Err(err) = run() {
            super::write_stderr_line(&err);
            std::process::exit(1);
        }
    }
}

#[cfg(all(test, unix))]
#[path = "../ucc_sleep_tests.rs"]
mod tests;

use uccd::write_stderr_line;

#[cfg(unix)]
fn main() {
    unix_impl::main();
}

#[cfg(not(unix))]
fn main() {
    write_stderr_line("ucc-sleep is only supported on Unix platforms");
    std::process::exit(1);
}
