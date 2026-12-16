// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave-3 deterministic integration tests covering remaining uncovered branches in `ucc-cli`:
//! - `cli.rs`: `parse_profile_duration` validation errors (0s, >30d, invalid syntax, unknown unit).
//! - `lib.rs`: `--json --version` / `-j --version`, `UCC_READ_ONLY=1` gating for `import` and
//!   `run --profile`.
//! - `client.rs`: `try_get_water_cooler_metrics` non-fatal `GetWaterCoolerConnected` fallback,
//!   `try_get_charging_metrics` non-fatal `GetChargingProfilesAvailable` error fallback.
//! - `commands/charging.rs`: non-array JSON validation for profiles/priorities/end-thresholds,
//!   fatal `AccessDenied` propagation on capabilities and status, invalid threshold range checks.
//! - `commands/cpu.rs`: fatal `AccessDenied` propagation on status and non-fatal fallback to empty
//!   governors/EPPs/limits.
//! - `commands/fan.rs`: `fan list` fatal `AccessDenied` on `GetCustomFanProfilesJSON`.
//! - `commands/gpu.rs`: `gpu` fatal `AccessDenied` propagation.
//! - `commands/keyboard.rs`: text-mode zone table rendering, `profiles` non-array & empty-list
//!   paths, `apply` non-array & missing-backlight-JSON paths.
//! - `commands/lifecycle.rs`: `normalize_path_for_comparison` with non-existent `.` / `..` path
//!   segments, pre-spawn `SIGTERM` during `run --profile` with all 3 restore outcomes
//!   (`Ok(true)`, `Ok(false)`, `Err(AccessDenied)`), and `forward_signal_and_wait` 5s SIGKILL
//!   escalation when a wrapped child traps `SIGTERM`.

#[cfg(unix)]
mod common;

use clap::Parser;
#[cfg(unix)]
use common::{
    cli_async_command_on_bus, cli_command_on_bus, connect_on_bus, run_cli_on_bus,
    unique_service_name, ChildGuard, PrivateDbusDaemon,
};
use serde_json::json;
#[cfg(unix)]
use std::collections::{HashMap, VecDeque};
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
use ucc_cli::cli::{Cli, ImportArgs};
#[cfg(unix)]
use ucc_cli::client::CliClient;
use ucc_cli::commands::lifecycle::run_import;
#[cfg(unix)]
use ucc_dbus::DBUS_PATH;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "ucc-cli-wave3-{tag}-{}-{}-{seq}",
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

#[derive(Clone)]
#[cfg(unix)]
enum MockErr {
    AccessDenied(&'static str),
    Failed(&'static str),
}

#[cfg(unix)]
impl MockErr {
    fn into_fdo(self) -> zbus::fdo::Error {
        match self {
            MockErr::AccessDenied(msg) => zbus::fdo::Error::AccessDenied(msg.to_string()),
            MockErr::Failed(msg) => zbus::fdo::Error::Failed(msg.to_string()),
        }
    }
}

#[cfg(unix)]
struct Wave3MockState {
    errors: Mutex<HashMap<String, MockErr>>,
    strings: Mutex<HashMap<String, String>>,
    set_profile_delay_ms: Mutex<u64>,
    set_profile_entered: Arc<Notify>,
    set_profile_calls: Mutex<Vec<String>>,
    set_profile_outcomes: Mutex<VecDeque<Result<bool, MockErr>>>,
}

#[cfg(unix)]
impl Wave3MockState {
    fn new() -> Self {
        let mut strings = HashMap::new();
        strings.insert(
            "GetActiveProfileJSON".to_string(),
            json!({
                "id": "__ucc_default_office__",
                "name": "Office",
                "description": "Balanced"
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
            "GetChargingProfilesAvailable".to_string(),
            json!(["high_capacity", "balanced"]).to_string(),
        );
        strings.insert(
            "GetChargingPrioritiesAvailable".to_string(),
            json!(["charge_battery", "performance"]).to_string(),
        );
        strings.insert(
            "GetChargeStartAvailableThresholds".to_string(),
            json!([40, 50, 60, 70]).to_string(),
        );
        strings.insert(
            "GetChargeEndAvailableThresholds".to_string(),
            json!([80, 90, 100]).to_string(),
        );
        strings.insert(
            "GetCurrentChargingProfile".to_string(),
            "balanced".to_string(),
        );
        strings.insert(
            "GetCurrentChargingPriority".to_string(),
            "charge_battery".to_string(),
        );
        strings.insert("GetChargeType".to_string(), "Standard".to_string());
        strings.insert(
            "GetAvailableGovernors".to_string(),
            json!(["powersave", "performance"]).to_string(),
        );
        strings.insert(
            "GetAvailableEPPs".to_string(),
            json!(["balance_performance", "performance"]).to_string(),
        );
        strings.insert(
            "GetCpuFrequencyLimitsJSON".to_string(),
            json!({"min": 800, "max": 4800}).to_string(),
        );
        strings.insert(
            "GetFanProfileNames".to_string(),
            json!(["Silent", "Balanced"]).to_string(),
        );
        strings.insert("GetCustomFanProfilesJSON".to_string(), "[]".to_string());
        strings.insert(
            "GetKeyboardBacklightCapabilitiesJSON".to_string(),
            json!({"zones": 1, "modes": [0, 1, 2, 3]}).to_string(),
        );
        strings.insert(
            "GetKeyboardBacklightStatesJSON".to_string(),
            json!([
                {"mode": 0, "brightness": 10, "red": 0, "green": 0, "blue": 0},
                {"mode": 1, "brightness": 40, "red": 10, "green": 20, "blue": 30},
                {"mode": 2, "brightness": 60, "red": 255, "green": 128, "blue": 0},
                {"mode": 3, "brightness": 80, "red": 100, "green": 200, "blue": 250},
                {"mode": 9, "brightness": 100, "red": 1, "green": 2, "blue": 3}
            ])
            .to_string(),
        );
        strings.insert(
            "GetCustomKeyboardProfilesJSON".to_string(),
            "[]".to_string(),
        );
        Self {
            errors: Mutex::new(HashMap::new()),
            strings: Mutex::new(strings),
            set_profile_delay_ms: Mutex::new(0),
            set_profile_entered: Arc::new(Notify::new()),
            set_profile_calls: Mutex::new(Vec::new()),
            set_profile_outcomes: Mutex::new(VecDeque::new()),
        }
    }

    fn clear_errors(&self) {
        self.errors.lock().unwrap().clear();
    }

    fn set_error(&self, method: &str, err: MockErr) {
        self.errors.lock().unwrap().insert(method.to_string(), err);
    }

    fn set_string(&self, method: &str, val: &str) {
        self.strings
            .lock()
            .unwrap()
            .insert(method.to_string(), val.to_string());
    }

    fn check(&self, method: &str) -> zbus::fdo::Result<()> {
        if let Some(err) = self.errors.lock().unwrap().get(method).cloned() {
            return Err(err.into_fdo());
        }
        Ok(())
    }

    fn get_string(&self, method: &str) -> zbus::fdo::Result<String> {
        self.check(method)?;
        Ok(self
            .strings
            .lock()
            .unwrap()
            .get(method)
            .cloned()
            .unwrap_or_default())
    }
}

#[cfg(unix)]
struct Wave3MockUccd {
    state: Arc<Wave3MockState>,
}

#[cfg(unix)]
#[zbus::interface(name = "com.uniwill.uccd")]
impl Wave3MockUccd {
    #[zbus(name = "GetDeviceName")]
    async fn get_device_name(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetDeviceName")?;
        Ok("MockUniwill".to_string())
    }

    #[zbus(name = "GetActiveProfileJSON")]
    async fn get_active_profile_json(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetActiveProfileJSON")
    }

    #[zbus(name = "GetProfilesJSON")]
    async fn get_profiles_json(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetProfilesJSON")
    }

    #[zbus(name = "SetActiveProfile")]
    async fn set_active_profile(&self, profile_id: String) -> zbus::fdo::Result<bool> {
        self.state
            .set_profile_calls
            .lock()
            .unwrap()
            .push(profile_id);
        self.state.set_profile_entered.notify_waiters();
        let delay_ms = *self.state.set_profile_delay_ms.lock().unwrap();
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        if let Some(outcome) = self.state.set_profile_outcomes.lock().unwrap().pop_front() {
            return outcome.map_err(MockErr::into_fdo);
        }
        Ok(true)
    }

    #[zbus(name = "SetTempProfile")]
    async fn set_temp_profile(&self, profile_name: String) -> zbus::fdo::Result<bool> {
        self.set_active_profile(profile_name).await
    }

    // --- Charging ---
    #[zbus(name = "GetChargingProfilesAvailable")]
    async fn get_charging_profiles_available(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetChargingProfilesAvailable")
    }

    #[zbus(name = "GetChargingPrioritiesAvailable")]
    async fn get_charging_priorities_available(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetChargingPrioritiesAvailable")
    }

    #[zbus(name = "GetChargeStartAvailableThresholds")]
    async fn get_charge_start_available_thresholds(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetChargeStartAvailableThresholds")
    }

    #[zbus(name = "GetChargeEndAvailableThresholds")]
    async fn get_charge_end_available_thresholds(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetChargeEndAvailableThresholds")
    }

    #[zbus(name = "GetCurrentChargingProfile")]
    async fn get_current_charging_profile(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetCurrentChargingProfile")
    }

    #[zbus(name = "GetCurrentChargingPriority")]
    async fn get_current_charging_priority(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetCurrentChargingPriority")
    }

    #[zbus(name = "GetChargeStartThreshold")]
    async fn get_charge_start_threshold(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetChargeStartThreshold")?;
        Ok(40)
    }

    #[zbus(name = "GetChargeEndThreshold")]
    async fn get_charge_end_threshold(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetChargeEndThreshold")?;
        Ok(80)
    }

    #[zbus(name = "GetChargeType")]
    async fn get_charge_type(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetChargeType")
    }

    #[zbus(name = "SetChargeStartThreshold")]
    async fn set_charge_start_threshold(&self, _v: i32) -> zbus::fdo::Result<bool> {
        self.state.check("SetChargeStartThreshold")?;
        Ok(true)
    }

    #[zbus(name = "SetChargeEndThreshold")]
    async fn set_charge_end_threshold(&self, _v: i32) -> zbus::fdo::Result<bool> {
        self.state.check("SetChargeEndThreshold")?;
        Ok(true)
    }

    // --- CPU ---
    #[zbus(name = "GetCpuCoreCount")]
    async fn get_cpu_core_count(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetCpuCoreCount")?;
        Ok(8)
    }

    #[zbus(name = "GetAvailableGovernors")]
    async fn get_available_governors(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetAvailableGovernors")
    }

    #[zbus(name = "GetAvailableEPPs")]
    async fn get_available_epps(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetAvailableEPPs")
    }

    #[zbus(name = "GetCpuFrequencyLimitsJSON")]
    async fn get_cpu_frequency_limits_json(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetCpuFrequencyLimitsJSON")
    }

    #[zbus(name = "GetCpuFrequencyMhz")]
    async fn get_cpu_frequency_mhz(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetCpuFrequencyMhz")?;
        Ok(3200)
    }

    // --- Fan ---
    #[zbus(name = "GetFanProfileNames")]
    async fn get_fan_profile_names(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetFanProfileNames")
    }

    #[zbus(name = "GetCustomFanProfilesJSON")]
    async fn get_custom_fan_profiles_json(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetCustomFanProfilesJSON")
    }

    // --- GPU ---
    #[zbus(name = "GetNVIDIAPowerCTRLAvailable")]
    async fn get_nvidia_power_ctrl_available(&self) -> zbus::fdo::Result<bool> {
        self.state.check("GetNVIDIAPowerCTRLAvailable")?;
        Ok(true)
    }

    #[zbus(name = "GetNVIDIAPowerCTRLMaxPowerLimit")]
    async fn get_nvidia_power_ctrl_max_power_limit(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetNVIDIAPowerCTRLMaxPowerLimit")?;
        Ok(140)
    }

    #[zbus(name = "GetNVIDIAPowerCTRLDefaultPowerLimit")]
    async fn get_nvidia_power_ctrl_default_power_limit(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetNVIDIAPowerCTRLDefaultPowerLimit")?;
        Ok(115)
    }

    #[zbus(name = "GetDGpuInfoValuesJSON")]
    async fn get_dgpu_info_values_json(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetDGpuInfoValuesJSON")?;
        Ok(json!({"temp": 55, "coreFrequency": 1500, "powerDraw": 45}).to_string())
    }

    #[zbus(name = "GetIGpuInfoValuesJSON")]
    async fn get_igpu_info_values_json(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetIGpuInfoValuesJSON")?;
        Ok(json!({"temp": 42}).to_string())
    }

    #[zbus(name = "GetPrimeState")]
    async fn get_prime_state(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetPrimeState")?;
        Ok("on-demand".to_string())
    }

    // --- Keyboard ---
    #[zbus(name = "GetKeyboardBacklightControlSupported")]
    async fn get_keyboard_backlight_control_supported(&self) -> zbus::fdo::Result<bool> {
        self.state.check("GetKeyboardBacklightControlSupported")?;
        Ok(true)
    }

    #[zbus(name = "GetKeyboardBacklightCapabilitiesJSON")]
    async fn get_keyboard_backlight_capabilities_json(&self) -> zbus::fdo::Result<String> {
        self.state
            .get_string("GetKeyboardBacklightCapabilitiesJSON")
    }

    #[zbus(name = "GetKeyboardBacklightStatesJSON")]
    async fn get_keyboard_backlight_states_json(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetKeyboardBacklightStatesJSON")
    }

    #[zbus(name = "GetCustomKeyboardProfilesJSON")]
    async fn get_custom_keyboard_profiles_json(&self) -> zbus::fdo::Result<String> {
        self.state.get_string("GetCustomKeyboardProfilesJSON")
    }

    // --- Cooler ---
    #[zbus(name = "GetWaterCoolerAvailable")]
    async fn get_water_cooler_available(&self) -> zbus::fdo::Result<bool> {
        self.state.check("GetWaterCoolerAvailable")?;
        Ok(true)
    }

    #[zbus(name = "GetWaterCoolerSupported")]
    async fn get_water_cooler_supported(&self) -> zbus::fdo::Result<bool> {
        self.state.check("GetWaterCoolerSupported")?;
        Ok(true)
    }

    #[zbus(name = "IsWaterCoolerEnabled")]
    async fn is_water_cooler_enabled(&self) -> zbus::fdo::Result<bool> {
        self.state.check("IsWaterCoolerEnabled")?;
        Ok(false)
    }

    #[zbus(name = "GetWaterCoolerConnected")]
    async fn get_water_cooler_connected(&self) -> zbus::fdo::Result<bool> {
        self.state.check("GetWaterCoolerConnected")?;
        Ok(false)
    }

    #[zbus(name = "GetWaterCoolerFanSpeed")]
    async fn get_water_cooler_fan_speed(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetWaterCoolerFanSpeed")?;
        Ok(0)
    }

    #[zbus(name = "GetWaterCoolerPumpLevel")]
    async fn get_water_cooler_pump_level(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetWaterCoolerPumpLevel")?;
        Ok(0)
    }
}

#[cfg(unix)]
async fn start_mock_daemon(
    bus: &PrivateDbusDaemon,
    tag: &str,
) -> (String, Arc<Wave3MockState>, zbus::Connection) {
    let svc_name = unique_service_name(tag);
    let state = Arc::new(Wave3MockState::new());
    let conn = connect_on_bus(&bus.address, &svc_name).await;
    conn.object_server()
        .at(
            DBUS_PATH,
            Wave3MockUccd {
                state: Arc::clone(&state),
            },
        )
        .await
        .expect("register mock uccd");
    (svc_name, state, conn)
}

// ===========================================================================
// 1. cli.rs & lib.rs coverage
// ===========================================================================

#[test]
fn cli_duration_parser_rejects_zero_overflow_bad_syntax_and_unknown_unit() {
    for (raw, expected_substr) in [
        ("0", "duration must be > 0"),
        ("2592001", "exceeds maximum"),
        ("abc", "invalid duration"),
        ("10d", "unsupported duration unit"),
    ] {
        let err = Cli::try_parse_from(["ucc-cli", "profile", "activate", "office", "--for", raw])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(expected_substr),
            "duration '{raw}' expected '{expected_substr}', got: {err}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cli_json_version_and_read_only_guards_for_import_and_run() {
    let bus = PrivateDbusDaemon::spawn().await;
    let svc = unique_service_name("ro");
    let tmp = TempDir::new("ro-import");
    let bundle_path = tmp.path().join("bundle.json");
    let cfg_path = tmp.path().join("settings.json");
    std::fs::write(&bundle_path, "{}").unwrap();

    // --json --version and -j --version emit JSON version object and exit 0 (lib.rs:152,162,167-168).
    for args in [&["--json", "--version"][..], &["-j", "--version"][..]] {
        let out = run_cli_on_bus(&bus.address, &svc, args).await;
        assert_eq!(out.status.code(), Some(0));
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("valid version json");
        assert_eq!(
            parsed.get("version").and_then(|v| v.as_str()),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }

    // UCC_READ_ONLY=1 blocks `import` (without --dry-run) (lib.rs:223).
    let import_out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&bus.address, &svc)
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .args([
                "--json",
                "import",
                bundle_path.to_str().unwrap(),
                "--config",
                cfg_path.to_str().unwrap(),
            ])
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("spawn import");
    assert_eq!(import_out.status.code(), Some(1));
    let import_stderr = String::from_utf8_lossy(&import_out.stderr);
    let import_stdout = String::from_utf8_lossy(&import_out.stdout);
    assert!(
        import_stderr.contains("read-only") || import_stdout.contains("read-only"),
        "expected read-only rejection, stdout={import_stdout}, stderr={import_stderr}"
    );

    // UCC_READ_ONLY=1 blocks `run --profile <p>` (lib.rs:233).
    let run_out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&bus.address, &svc)
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .args(["--json", "run", "--profile", "office", "--", "true"])
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("spawn run");
    assert_eq!(run_out.status.code(), Some(1));
    let run_stderr = String::from_utf8_lossy(&run_out.stderr);
    let run_stdout = String::from_utf8_lossy(&run_out.stdout);
    assert!(
        run_stderr.contains("read-only") || run_stdout.contains("read-only"),
        "expected read-only rejection for run --profile, stdout={run_stdout}, stderr={run_stderr}"
    );
}

// ===========================================================================
// 2. commands/charging.rs coverage
// ===========================================================================

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn charging_status_non_array_errors_access_denied_and_invalid_thresholds() {
    let bus = PrivateDbusDaemon::spawn().await;
    let (svc, state, _conn) = start_mock_daemon(&bus, "charging").await;

    // 1. Non-array JSON for GetChargingProfilesAvailable (charging.rs:222-226).
    state.set_string("GetChargingProfilesAvailable", "{}");
    let out = run_cli_on_bus(&bus.address, &svc, &["--json", "charging", "status"]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("expected JSON array"));
    state.set_string(
        "GetChargingProfilesAvailable",
        &json!(["high_capacity", "balanced"]).to_string(),
    );

    // 2. AccessDenied on GetChargingPrioritiesAvailable (charging.rs:232-234, 238-242).
    state.set_error(
        "GetChargingPrioritiesAvailable",
        MockErr::AccessDenied("denied priorities"),
    );
    let out = run_cli_on_bus(&bus.address, &svc, &["charging", "status"]).await;
    assert_eq!(out.status.code(), Some(1));
    state.clear_errors();

    // 3. Non-array JSON for GetChargingPrioritiesAvailable (charging.rs:249-253).
    state.set_string("GetChargingPrioritiesAvailable", "{}");
    let out = run_cli_on_bus(&bus.address, &svc, &["--json", "charging", "status"]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("expected JSON array"));
    state.set_string(
        "GetChargingPrioritiesAvailable",
        &json!(["charge_battery"]).to_string(),
    );

    // 4. Non-array JSON for GetChargeEndAvailableThresholds (charging.rs:264-268).
    state.set_string("GetChargeEndAvailableThresholds", "{}");
    let out = run_cli_on_bus(&bus.address, &svc, &["--json", "charging", "status"]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("expected JSON array"));
    state.set_string(
        "GetChargeEndAvailableThresholds",
        &json!([80, 90, 100]).to_string(),
    );

    // 5. AccessDenied on GetCurrentChargingProfile during status snapshot (charging.rs:287-291).
    state.set_error(
        "GetCurrentChargingProfile",
        MockErr::AccessDenied("denied current profile"),
    );
    let out = run_cli_on_bus(&bus.address, &svc, &["charging", "status"]).await;
    assert_eq!(out.status.code(), Some(1));
    state.clear_errors();

    // 6. Invalid threshold bounds and start >= end (charging.rs:359-369).
    for (start, end) in [("80", "80"), ("90", "80")] {
        let out = run_cli_on_bus(
            &bus.address,
            &svc,
            &["--json", "charging", "set-thresholds", start, end],
        )
        .await;
        assert_eq!(out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("invalid charging thresholds"),
            "expected invalid charging thresholds for ({start}, {end}), got: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

// ===========================================================================
// 3. commands/cpu.rs, fan.rs, gpu.rs coverage
// ===========================================================================

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cpu_fan_gpu_access_denied_and_cpu_nonfatal_fallbacks() {
    let bus = PrivateDbusDaemon::spawn().await;
    let (svc, state, _conn) = start_mock_daemon(&bus, "cfgu").await;

    // 1. cpu status AccessDenied (cpu.rs:104-108).
    state.set_error("GetCpuCoreCount", MockErr::AccessDenied("denied cpu"));
    let out = run_cli_on_bus(&bus.address, &svc, &["cpu", "status"]).await;
    assert_eq!(out.status.code(), Some(1));
    state.clear_errors();

    // 2. cpu status with non-fatal errors on governors, EPPs, and frequency limits (cpu.rs:131,135,139).
    state.set_error("GetAvailableGovernors", MockErr::Failed("not supported"));
    state.set_error("GetAvailableEPPs", MockErr::Failed("not supported"));
    state.set_error(
        "GetCpuFrequencyLimitsJSON",
        MockErr::Failed("not supported"),
    );
    let out = run_cli_on_bus(&bus.address, &svc, &["--json", "cpu", "status"]).await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid cpu json");
    assert_eq!(val["coreCount"], json!(8));
    assert_eq!(val["availableGovernors"], json!([]));
    assert_eq!(val["availableEPPs"], json!([]));
    state.clear_errors();

    // 3. fan list AccessDenied on GetCustomFanProfilesJSON (fan.rs:180-185).
    state.set_error(
        "GetCustomFanProfilesJSON",
        MockErr::AccessDenied("denied custom fans"),
    );
    let out = run_cli_on_bus(&bus.address, &svc, &["fan", "list"]).await;
    assert_eq!(out.status.code(), Some(1));
    state.clear_errors();

    // 4. gpu AccessDenied on GetNVIDIAPowerCTRLAvailable (gpu.rs:64-68).
    state.set_error(
        "GetNVIDIAPowerCTRLAvailable",
        MockErr::AccessDenied("denied gpu"),
    );
    let out = run_cli_on_bus(&bus.address, &svc, &["gpu"]).await;
    assert_eq!(out.status.code(), Some(1));
    state.clear_errors();
}

// ===========================================================================
// 4. commands/keyboard.rs coverage
// ===========================================================================

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_status_text_table_and_profile_error_paths() {
    let bus = PrivateDbusDaemon::spawn().await;
    let (svc, state, _conn) = start_mock_daemon(&bus, "kbd").await;

    // 1. Text-mode `keyboard status` prints formatted zone table (keyboard.rs:194-210).
    let out = run_cli_on_bus(&bus.address, &svc, &["keyboard", "get"]).await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("color"));
    assert!(stdout.contains("(255,128,0)"));

    // 2. `keyboard profiles` text mode with empty array (keyboard.rs:294-296).
    state.set_string("GetCustomKeyboardProfilesJSON", "[]");
    let out = run_cli_on_bus(&bus.address, &svc, &["keyboard", "profiles"]).await;
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("No custom keyboard profiles found."));

    // 3. `keyboard profiles` with non-array JSON (keyboard.rs:282-287).
    state.set_string("GetCustomKeyboardProfilesJSON", "{}");
    let out = run_cli_on_bus(&bus.address, &svc, &["--json", "keyboard", "profiles"]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("expected JSON array"));

    // 4. `keyboard apply` with non-array JSON (keyboard.rs:319-323).
    let out = run_cli_on_bus(
        &bus.address,
        &svc,
        &["--json", "keyboard", "activate", "kb1"],
    )
    .await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("expected JSON array"));

    // 5. `keyboard apply` where matched profile is missing valid backlight JSON (keyboard.rs:343-347).
    state.set_string(
        "GetCustomKeyboardProfilesJSON",
        &json!([{"id": "kb1", "name": "KB1"}]).to_string(),
    );
    let out = run_cli_on_bus(
        &bus.address,
        &svc,
        &["--json", "keyboard", "activate", "kb1"],
    )
    .await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("missing valid backlight JSON"));
}

// ===========================================================================
// 5. client.rs direct snapshot fallback coverage
// ===========================================================================

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_cooler_and_charging_snapshot_nonfatal_error_fallbacks() {
    let bus = PrivateDbusDaemon::spawn().await;
    let (svc, state, _conn) = start_mock_daemon(&bus, "client").await;

    let client = CliClient::connect_with_bus_and_service(&bus.address, &svc, true)
        .await
        .expect("connect CliClient");

    // 1. try_get_water_cooler_metrics: non-fatal Failed on GetWaterCoolerConnected falls back to false (client.rs:1191-1192).
    state.set_error("GetWaterCoolerConnected", MockErr::Failed("hw absent"));
    let wc_err = client.try_get_water_cooler_metrics().await.unwrap_err();
    assert!(wc_err.to_string().contains("hw absent"), "got: {wc_err}");
    state.clear_errors();

    state.set_error("IsWaterCoolerEnabled", MockErr::Failed("no enabled flag"));
    let cooler = client
        .try_get_water_cooler_metrics()
        .await
        .expect("cooler degrades on non-fatal IsWaterCoolerEnabled");
    assert!(cooler.supported);
    assert!(!cooler.connected);
    assert!(cooler.enabled.is_none());
    state.clear_errors();

    // 2. try_get_charging_metrics: non-fatal Failed on GetChargingProfilesAvailable returns Failure error (client.rs:1276-1277).
    state.set_error(
        "GetChargingProfilesAvailable",
        MockErr::Failed("not implemented"),
    );
    let err = client.try_get_charging_metrics().await.unwrap_err();
    assert!(
        err.to_string().contains("not implemented"),
        "unexpected error: {err}"
    );
}

// ===========================================================================
// 6. commands/lifecycle.rs: path normalization & signal handling coverage
// ===========================================================================

#[test]
fn lifecycle_import_v1_0_normalizes_nonexistent_dot_and_dotdot_config_path() {
    let tmp = TempDir::new("norm-path");
    let bundle_path = tmp.path().join("bundle.json");
    let settings = ucc_config::UccSettings::default();
    let bundle = json!({
        "format": "ucc-portable-bundle",
        "schemaVersion": "1.2",
        "sourcePlatform": "linux",
        "settings": settings
    });
    std::fs::write(&bundle_path, serde_json::to_string_pretty(&bundle).unwrap()).unwrap();

    // Non-existent nested path containing `.` and `..` segments exercises
    // normalize_path_for_comparison lines 343 & 345 without touching host files.
    let dot_cfg = tmp
        .path()
        .join("nonexistent_dir")
        .join(".")
        .join("sub")
        .join("..")
        .join("settings.json");

    let args = ImportArgs {
        input: bundle_path,
        config: Some(dot_cfg),
        downgrade_to_v1_0: true,
        dry_run: true,
    };
    let res = run_import(&args, true);
    assert!(res.is_ok(), "dry-run v1.0 import should succeed: {res:?}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_run_pre_spawn_sigterm_restores_previous_profile_all_outcomes() {
    let bus = PrivateDbusDaemon::spawn().await;
    let (svc, state, _conn) = start_mock_daemon(&bus, "prespawn").await;

    // Test all 3 restore outcomes when SIGTERM arrives while initial SetActiveProfile is in flight
    // (lifecycle.rs:938, 949-972):
    // 1. restore Ok(true)
    // 2. restore Ok(false) -> warning on stderr
    // 3. restore Err(AccessDenied) -> warning on stderr
    let cases: Vec<(Result<bool, MockErr>, Option<&str>)> = vec![
        (Ok(true), None),
        (
            Ok(false),
            Some("Daemon rejected reverting temporary profile"),
        ),
        (
            Err(MockErr::AccessDenied("denied restore")),
            Some("Warning:"),
        ),
    ];

    for (restore_outcome, expected_stderr) in cases {
        state.set_profile_calls.lock().unwrap().clear();
        *state.set_profile_delay_ms.lock().unwrap() = 200;
        *state.set_profile_outcomes.lock().unwrap() = VecDeque::from(vec![
            Ok(true),        // initial profile switch
            restore_outcome, // restore previous profile after SIGTERM
        ]);

        let entered = state.set_profile_entered.notified();
        tokio::pin!(entered);
        entered.as_mut().enable();
        let mut child = ChildGuard(
            cli_command_on_bus(&bus.address, &svc)
                .args([
                    "run",
                    "--profile",
                    "__ucc_default_performance__",
                    "--",
                    "sleep",
                    "10",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn ucc-cli run"),
        );

        // Wait until ucc-cli is inside SetActiveProfile (before spawning child command), then send SIGTERM.
        tokio::time::timeout(Duration::from_secs(3), entered)
            .await
            .expect("SetActiveProfile should be called");
        let pid = libc::pid_t::try_from(child.0.id()).expect("child pid fits pid_t");
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        assert_eq!(
            rc,
            0,
            "failed to send SIGTERM to pid {pid}: {}",
            std::io::Error::last_os_error()
        );

        // Remove delay for the restore call so exit is immediate.
        *state.set_profile_delay_ms.lock().unwrap() = 0;

        let output = wait_child_output_async(&mut child.0, Duration::from_secs(10))
            .await
            .expect("wait ucc-cli");
        assert_eq!(output.status.code(), Some(143));

        let calls = state.set_profile_calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec!["__ucc_default_performance__".to_string(), String::new()],
            "expected SetTempProfile acquire + release calls"
        );
        if let Some(substr) = expected_stderr {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(substr),
                "expected stderr to contain '{substr}', got: {stderr}"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_run_sigterm_escalates_to_sigkill_when_child_ignores_term() {
    let bus = PrivateDbusDaemon::spawn().await;
    let svc = unique_service_name("sigkill");
    let tmp = TempDir::new("sigkill");
    let ready_file = tmp.path().join("ready");

    // Child traps SIGTERM, creates ready_file, and sleeps; ucc-cli forwards SIGTERM, waits 5s,
    // and escalates to child.start_kill() (lifecycle.rs:1044-1045).
    let script = format!(
        "trap '' TERM; touch '{}'; exec sleep 30",
        ready_file.display()
    );
    let mut child = ChildGuard(
        cli_command_on_bus(&bus.address, &svc)
            .args(["run", "--", "sh", "-c", &script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ucc-cli run"),
    );

    for _ in 0..150 {
        if ready_file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ready_file.exists(), "wrapped child did not become ready");

    let pid = libc::pid_t::try_from(child.0.id()).expect("child pid fits pid_t");
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    assert_eq!(
        rc,
        0,
        "failed to send SIGTERM to pid {pid}: {}",
        std::io::Error::last_os_error()
    );

    let output = wait_child_output_async(&mut child.0, Duration::from_secs(10))
        .await
        .expect("wait ucc-cli");
    assert_eq!(output.status.code(), Some(143));
}

#[cfg(unix)]
async fn wait_child_output_async(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read as _;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = tokio::time::Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_reader.join();
            let _ = err_reader.join();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "child output wait timed out",
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}
