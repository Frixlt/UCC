// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave-4 deterministic integration tests covering remaining uncovered branches in `ucc-cli`:
//! - `cli.rs`: `parse_profile_duration` missing leading digits (`"m"`, `"10ms"`).
//! - `lib.rs`: `UCC_READ_ONLY=1` gating for `run` (with/without `--profile`) and `import`
//!   (with/without `--dry-run`), plus non-UTF-8 `OsString` argument handling in `run_cli`.
//! - `commands/charging.rs`: `charging set-thresholds` rejection when `start >= end`.
//! - `commands/keyboard.rs`: `keyboard profiles` text-mode rendering with non-empty profiles.
//! - `commands/profile.rs`: `profile get` text-mode rendering with `odmPowerLimits` (`tdpValues`
//!   and non-integer fallback).
//! - `commands/lifecycle.rs`:
//!   - `export` with `config: None` (`resolve_config_manager(None)` -> `ConfigManager::new()`),
//!   - `export` upgrade (`--schema 1.2`) and downgrade (`--schema 1.0`) migration errors,
//!   - `import` upgrade migration error (without `--downgrade-to-v1-0`),
//!   - `import --downgrade-to-v1-0 --dry-run` targeting the live system config path
//!     (`/etc/ucc/settings.json`), exercising live journal & revocation-floor inspection and
//!     fail-closed `DowngradeBlockedUnavailableTrustFloor` with zero host writes,
//!   - `run --profile` pre-spawn `SIGINT` (exit 130 + restore) and `SIGHUP` (exit 129 with
//!     missing previous profile ID),
//!   - `run` post-spawn `SIGINT` and `SIGHUP` signal forwarding to a wrapped child.

#[cfg(unix)]
mod common;

use clap::Parser;
#[cfg(unix)]
use common::{
    cli_async_command_on_bus, cli_command_on_bus, run_cli_on_bus, unique_service_name, ChildGuard,
    PrivateDbusDaemon,
};
use serde_json::json;
#[cfg(unix)]
use std::collections::HashMap;
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(windows)]
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(unix)]
use tokio::sync::Notify;
use ucc_cli::cli::{Cli, ExportArgs, ExportPlatformArg, ImportArgs};
use ucc_cli::commands::lifecycle::{run_export, run_import};
#[cfg(unix)]
use ucc_dbus::DBUS_PATH;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "ucc-cli-wave4-{tag}-{}-{}-{seq}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).expect("create tempdir");
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
struct Wave4MockState {
    strings: Mutex<HashMap<String, String>>,
    set_profile_delay_ms: Mutex<u64>,
    set_profile_entered: Arc<Notify>,
    set_profile_calls: Mutex<Vec<String>>,
}

#[cfg(unix)]
impl Wave4MockState {
    fn new() -> Self {
        let mut strings = HashMap::new();
        strings.insert(
            "GetActiveProfileJSON".to_string(),
            json!({
                "id": "__ucc_default_office__",
                "name": "Office",
                "description": "Balanced",
                "odmPowerLimits": { "tdpValues": [45, 65, 90] }
            })
            .to_string(),
        );
        strings.insert(
            "GetProfilesJSON".to_string(),
            json!([
                {"id": "__ucc_default_office__", "name": "Office"},
                {"id": "__ucc_default_performance__", "name": "Performance"}
            ])
            .to_string(),
        );
        strings.insert(
            "GetCustomKeyboardProfilesJSON".to_string(),
            json!([
                {"id": "kb_work", "name": "Work White"},
                {"id": "kb_game", "name": "Game Cyan"}
            ])
            .to_string(),
        );
        Self {
            strings: Mutex::new(strings),
            set_profile_delay_ms: Mutex::new(0),
            set_profile_entered: Arc::new(Notify::new()),
            set_profile_calls: Mutex::new(Vec::new()),
        }
    }

    fn set_string(&self, method: &str, val: &str) {
        self.strings
            .lock()
            .unwrap()
            .insert(method.to_string(), val.to_string());
    }

    fn get_string(&self, method: &str) -> String {
        self.strings
            .lock()
            .unwrap()
            .get(method)
            .cloned()
            .unwrap_or_default()
    }
}

#[cfg(unix)]
struct Wave4Mock {
    state: Arc<Wave4MockState>,
}

#[cfg(unix)]
#[zbus::interface(name = "com.uniwill.uccd")]
impl Wave4Mock {
    #[zbus(name = "GetDeviceName")]
    fn get_device_name(&self) -> zbus::fdo::Result<String> {
        Ok("Wave4MockLaptop".to_string())
    }
    #[zbus(name = "GetActiveProfileJSON")]
    fn get_active_profile_json(&self) -> zbus::fdo::Result<String> {
        Ok(self.state.get_string("GetActiveProfileJSON"))
    }

    #[zbus(name = "GetProfilesJSON")]
    fn get_profiles_json(&self) -> zbus::fdo::Result<String> {
        Ok(self.state.get_string("GetProfilesJSON"))
    }

    #[zbus(name = "GetCustomKeyboardProfilesJSON")]
    fn get_custom_keyboard_profiles_json(&self) -> zbus::fdo::Result<String> {
        Ok(self.state.get_string("GetCustomKeyboardProfilesJSON"))
    }

    #[zbus(name = "SetActiveProfile")]
    async fn set_active_profile(&self, id: &str) -> zbus::fdo::Result<bool> {
        self.state
            .set_profile_calls
            .lock()
            .unwrap()
            .push(id.to_string());
        self.state.set_profile_entered.notify_waiters();
        let delay = *self.state.set_profile_delay_ms.lock().unwrap();
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        Ok(true)
    }

    #[zbus(name = "SetTempProfile")]
    async fn set_temp_profile(&self, profile_name: &str) -> zbus::fdo::Result<bool> {
        self.set_active_profile(profile_name).await
    }

    #[zbus(name = "SetChargeThresholds")]
    fn set_charge_thresholds(&self, _start: i32, _end: i32) -> zbus::fdo::Result<bool> {
        Ok(true)
    }
}

#[cfg(unix)]
async fn spawn_mock_bus() -> (
    PrivateDbusDaemon,
    String,
    zbus::Connection,
    Arc<Wave4MockState>,
) {
    let daemon = PrivateDbusDaemon::spawn().await;
    let svc = unique_service_name("wave4");
    let state = Arc::new(Wave4MockState::new());
    let conn = zbus::connection::Builder::address(daemon.address.as_str())
        .unwrap()
        .name(svc.as_str())
        .unwrap()
        .serve_at(
            DBUS_PATH,
            Wave4Mock {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    (daemon, svc, conn, state)
}

// ---------------------------------------------------------------------------
// 1. `cli.rs` duration parser missing leading digits & `lib.rs` non-UTF-8 arg
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_duration_missing_digits_and_non_utf8_arg_handling() {
    // Hits `cli.rs:46` (`i == num_start`) for bare unit `"m"` and trailing unit `"10ms"`
    for bad in ["m", "s", "10m+s"] {
        let err = Cli::try_parse_from(["ucc-cli", "profile", "set", "p1", "--for", bad])
            .expect_err("must reject missing digits")
            .to_string();
        assert!(
            err.contains("invalid duration"),
            "unexpected error for '{bad}': {err}"
        );
    }

    // Hits `lib.rs:152` when an argument is non-UTF-8 `OsString` (`a.to_str()` is `None`)
    #[cfg(any(unix, windows))]
    {
        #[cfg(unix)]
        let non_utf8 = OsString::from_vec(vec![b'-', 0xff]);
        #[cfg(windows)]
        let non_utf8 = OsString::from_wide(&[u16::from(b'-'), 0xD800]);
        let code = ucc_cli::run_cli(vec![
            OsString::from("ucc-cli"),
            non_utf8,
            OsString::from("--version"),
        ])
        .await;
        assert_ne!(
            code, 0,
            "invalid non-UTF-8 flag should return non-zero exit code"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. `lib.rs` `UCC_READ_ONLY=1` gating for `run` and `import`
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lib_read_only_mode_gates_mutating_run_and_import_and_allows_non_mutating() {
    let (daemon, svc, _conn, _state) = spawn_mock_bus().await;
    let tmp = TempDir::new("ro-gate");
    let bundle_path = tmp.path().join("bundle.json");
    let out_cfg = tmp.path().join("settings.json");

    // Export a valid v1.2 bundle into TempDir to use for import tests
    let export_src = tmp.path().join("src_settings.json");
    std::fs::write(&export_src, r#"{"schemaVersion":"1.2"}"#).unwrap();
    run_export(
        &ExportArgs {
            output: Some(bundle_path.clone()),
            platform: ExportPlatformArg::Linux,
            config: Some(export_src),
            schema: "1.2".to_string(),
        },
        true,
    )
    .expect("export valid bundle");

    // 1. `UCC_READ_ONLY=1` blocks `run --profile ...` (`lib.rs:88` -> true)
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &svc)
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .args([
                "run",
                "--profile",
                "__ucc_default_performance__",
                "--",
                "/bin/true",
            ])
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .unwrap();
    assert_eq!(out.status.code(), Some(1));

    // 2. `UCC_READ_ONLY=1` allows `run -- /bin/true` without `--profile` (`lib.rs:88` -> false)
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &svc)
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .args(["run", "--", "/bin/true"])
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .unwrap();
    assert_eq!(out.status.code(), Some(0));

    // 3. `UCC_READ_ONLY=1` blocks `import` without `--dry-run` (`lib.rs:89` -> true)
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &svc)
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .args([
                "import",
                bundle_path.to_str().unwrap(),
                "--config",
                out_cfg.to_str().unwrap(),
            ])
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .unwrap();
    assert_eq!(out.status.code(), Some(1));

    // 4. `UCC_READ_ONLY=1` allows `import --dry-run` (`lib.rs:89` -> false)
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &svc)
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .args([
                "import",
                bundle_path.to_str().unwrap(),
                "--config",
                out_cfg.to_str().unwrap(),
                "--dry-run",
            ])
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .unwrap();
    assert_eq!(out.status.code(), Some(0));
}

// ---------------------------------------------------------------------------
// 3. `charging.rs`, `keyboard.rs`, and `profile.rs` uncovered branches
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn charging_invalid_thresholds_keyboard_profiles_and_profile_power_limits_text() {
    let (daemon, svc, _conn, state) = spawn_mock_bus().await;

    // 1. `charging set-thresholds 85 50` (passes clap 20..=95 / 20..=100, hits `charging.rs:361-365`)
    let out = run_cli_on_bus(
        &daemon.address,
        &svc,
        &["charging", "set-thresholds", "85", "50"],
    )
    .await;
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid charging thresholds (85, 50)"),
        "expected invalid charging thresholds message, got: {stderr}"
    );

    // 2. `keyboard profiles` in text mode with non-empty profiles (`keyboard.rs:296-304`)
    let out = run_cli_on_bus(&daemon.address, &svc, &["keyboard", "profiles"]).await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Keyboard profiles:"), "stdout: {stdout}");
    assert!(stdout.contains("kb_work"), "stdout: {stdout}");

    // 3. `profile get` in text mode with `odmPowerLimits.tdpValues` (`profile.rs:525-526`)
    let out = run_cli_on_bus(&daemon.address, &svc, &["profile", "get"]).await;
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Power limits (PL1/2/4):") && stdout.contains("45W / 65W / 90W"),
        "stdout: {stdout}"
    );

    // 4. `profile get` with non-integer `odmPowerLimits` array (exercises empty `vals` branch at `profile.rs:526`)
    state.set_string(
        "GetActiveProfileJSON",
        &json!({
            "id": "__ucc_default_office__",
            "name": "Office",
            "odmPowerLimits": ["invalid"]
        })
        .to_string(),
    );
    let out = run_cli_on_bus(&daemon.address, &svc, &["profile", "get"]).await;
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("Power limits (PL1/2/4):"));
}

// ---------------------------------------------------------------------------
// 4. `lifecycle.rs`: export/import migration errors, default config export,
//    and live-target fail-closed downgrade trust-floor inspection
// ---------------------------------------------------------------------------

#[test]
fn lifecycle_export_import_migration_errors_default_config_and_live_target_fail_closed() {
    let tmp = TempDir::new("lifecycle");

    // 1. `run_export` with `config: None` -> exercises `resolve_config_manager(None)` (`lifecycle.rs:40, 54`)
    //    Only writes to our TempDir output file; zero host writes.
    let default_out = tmp.path().join("default_export.json");
    run_export(
        &ExportArgs {
            output: Some(default_out.clone()),
            platform: ExportPlatformArg::Auto,
            config: None,
            schema: "1.2".to_string(),
        },
        true,
    )
    .expect("export with default config manager should succeed");
    assert!(default_out.exists());

    // 2. `run_export` with unsupported embedded schemaVersion in source settings ->
    //    hits `upgrade_settings_v1_0_to_v1_2` Err (`lifecycle.rs:77`) and
    //    `downgrade_settings_v1_2_to_v1_0` Err (`lifecycle.rs:82`).
    let bad_schema_cfg = tmp.path().join("bad_schema_settings.json");
    std::fs::write(&bad_schema_cfg, r#"{"schemaVersion":"9.9"}"#).unwrap();

    let err_up = run_export(
        &ExportArgs {
            output: Some(tmp.path().join("unused_v12.json")),
            platform: ExportPlatformArg::Linux,
            config: Some(bad_schema_cfg.clone()),
            schema: "1.2".to_string(),
        },
        true,
    );
    assert_eq!(err_up, Err(1));

    let err_down = run_export(
        &ExportArgs {
            output: Some(tmp.path().join("unused_v10.json")),
            platform: ExportPlatformArg::Linux,
            config: Some(bad_schema_cfg.clone()),
            schema: "1.0".to_string(),
        },
        true,
    );
    assert_eq!(err_down, Err(1));

    // 3. `run_import` without `--downgrade-to-v1-0` where `upgrade_settings_v1_0_to_v1_2`
    //    returns `Err` (invalid non-integer `revocationFloor` in settings) -> hits `lifecycle.rs:804`.
    let bad_floor_import = tmp.path().join("bad_floor_bundle.json");
    std::fs::write(
        &bad_floor_import,
        json!({
            "format": "ucc-portable-bundle",
            "schemaVersion": "1.2",
            "sourcePlatform": "linux",
            "settings": {
                "schemaVersion": "1.2",
                "revocationFloor": "not-a-u64"
            }
        })
        .to_string(),
    )
    .unwrap();
    let err_imp_up = run_import(
        &ImportArgs {
            input: bad_floor_import,
            config: Some(tmp.path().join("out_bad.json")),
            downgrade_to_v1_0: false,
            dry_run: true,
        },
        true,
    );
    assert_eq!(err_imp_up, Err(1));

    // 4. `run_import` with `--downgrade-to-v1-0 --dry-run` targeting the live system config path
    //    (`ucc_config::default_system_settings_path()`):
    //    Exercises `live_target == true` in `check_scoped_journal` (`lifecycle.rs:566-569, 581-584`)
    //    and `resolve_downgrade_guard` (`lifecycle.rs:617, 626-628, 642-648`), failing closed with
    //    `DowngradeBlockedUnavailableTrustFloor` and zero host writes.
    let live_err = run_import(
        &ImportArgs {
            input: default_out,
            config: Some(ucc_config::default_system_settings_path()),
            downgrade_to_v1_0: true,
            dry_run: true,
        },
        true,
    );
    assert_eq!(
        live_err,
        Err(1),
        "live-target downgrade without durable revocation_floor.json must fail closed"
    );
}

// ---------------------------------------------------------------------------
// 5. `lifecycle.rs`: pre-spawn SIGINT / SIGHUP and post-spawn SIGINT / SIGHUP
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_run_pre_spawn_and_post_spawn_sigint_and_sighup() {
    let (daemon, svc, _conn, state) = spawn_mock_bus().await;

    // 1. Pre-spawn SIGINT during `run --profile`: exits 130 and restores previous profile (`lifecycle.rs:931`)
    *state.set_profile_delay_ms.lock().unwrap() = 300;
    state.set_profile_calls.lock().unwrap().clear();
    let entered_fut = state.set_profile_entered.notified();
    tokio::pin!(entered_fut);
    entered_fut.as_mut().enable();
    let mut child = ChildGuard(
        cli_command_on_bus(&daemon.address, &svc)
            .args([
                "run",
                "--profile",
                "__ucc_default_performance__",
                "--",
                "/bin/true",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    tokio::time::timeout(Duration::from_secs(5), entered_fut)
        .await
        .expect("SetActiveProfile should be entered");
    let _ = tokio::process::Command::new("/bin/kill")
        .args(["-s", "INT", &child.0.id().to_string()])
        .status()
        .await;
    let status = wait_child_status_async(&mut child.0, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(status.code(), Some(130));
    let calls = state.set_profile_calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec!["__ucc_default_performance__".to_string(), String::new()]
    );

    // 2. Pre-spawn SIGHUP during `run --profile`: exits 129 and restores previous profile (`lifecycle.rs:945`)
    state.set_profile_calls.lock().unwrap().clear();
    let entered_fut = state.set_profile_entered.notified();
    tokio::pin!(entered_fut);
    entered_fut.as_mut().enable();
    let mut child = ChildGuard(
        cli_command_on_bus(&daemon.address, &svc)
            .args([
                "run",
                "--profile",
                "__ucc_default_performance__",
                "--",
                "/bin/true",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    tokio::time::timeout(Duration::from_secs(5), entered_fut)
        .await
        .expect("SetActiveProfile should be entered");
    let _ = tokio::process::Command::new("/bin/kill")
        .args(["-s", "HUP", &child.0.id().to_string()])
        .status()
        .await;
    let status = wait_child_status_async(&mut child.0, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(status.code(), Some(129));
    let calls = state.set_profile_calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec!["__ucc_default_performance__".to_string(), String::new()]
    );

    // 3. Post-spawn SIGINT forwarded to wrapped child (`lifecycle.rs:1061`) -> exit 130
    *state.set_profile_delay_ms.lock().unwrap() = 0;
    for (sig, expected_code) in [("INT", 130), ("HUP", 129)] {
        let mut child = ChildGuard(
            cli_command_on_bus(&daemon.address, &svc)
                .args(["run", "--", "/bin/sh", "-c", "echo ready; exec sleep 30"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );

        // Wait until child prints "ready" so we know it is spawned and running.
        let child_stdout = child.0.stdout.take().unwrap();
        let line = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut stdout = std::io::BufReader::new(child_stdout);
                let mut line = String::new();
                std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
                line
            }),
        )
        .await
        .expect("timed out waiting for child ready line")
        .expect("join ready line reader");
        assert_eq!(line.trim(), "ready");

        let status = tokio::process::Command::new("/bin/kill")
            .args(["-s", sig, &child.0.id().to_string()])
            .status()
            .await
            .expect("invoke /bin/kill");
        assert!(
            status.success(),
            "failed to send SIG{sig} to child: {status}"
        );
        let status = wait_child_status_async(&mut child.0, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(
            status.code(),
            Some(expected_code),
            "expected exit code {expected_code} for post-spawn SIG{sig}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r4_r7_02_bare_cli_and_json_missing_subcommand_exit_cleanly() {
    let code = ucc_cli::run_cli(vec![OsString::from("ucc-cli")]).await;
    assert_eq!(code, 1, "bare ucc-cli should exit with code 1");

    let code_json =
        ucc_cli::run_cli(vec![OsString::from("ucc-cli"), OsString::from("--json")]).await;
    assert_eq!(
        code_json, 1,
        "ucc-cli --json with no subcommand should exit with code 1"
    );
}

#[cfg(unix)]
async fn wait_child_status_async(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::ExitStatus> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "child wait timed out",
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}
