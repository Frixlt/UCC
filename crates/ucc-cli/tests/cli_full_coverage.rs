// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic integration tests maximizing patch coverage of:
//! - `crates/ucc-cli/src/commands/lifecycle.rs`
//! - `crates/ucc-cli/src/client.rs`
//! - `crates/ucc-cli/src/commands/profile.rs`

#[cfg(unix)]
mod common;

#[cfg(unix)]
use common::{
    cli_command_on_bus, connect_on_bus, run_cli_on_bus, unique_service_name, ChildGuard,
    PrivateDbusDaemon,
};
use serde_json::json;
#[cfg(unix)]
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(unix)]
use std::sync::{Arc, Mutex};
use ucc_cli::cli::{ExportArgs, ExportPlatformArg, ImportArgs};
#[cfg(unix)]
use ucc_cli::cli::{ResetArgs, RunArgs};
#[cfg(unix)]
use ucc_cli::client::CliClient;
use ucc_cli::client::{finish_write_rpc_quiet, is_transport_error};
use ucc_cli::commands::lifecycle::{run_export, run_import};
#[cfg(unix)]
use ucc_cli::commands::lifecycle::{
    run_reset, run_wrapped_command, run_wrapped_command_with_bus_and_service,
};
use ucc_cli::commands::profile::print_profile_summary;
#[cfg(unix)]
use ucc_dbus::DBUS_PATH;
#[cfg(unix)]
use zbus::zvariant::OwnedValue;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "ucc-cli-full-cov-{tag}-{}-{}-{seq}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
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

/// Shared mutable state for our real zbus `com.uniwill.uccd` mock service supporting
/// exact per-method `AccessDenied` injection and scripted `SetActiveProfile` outcomes.
#[cfg(unix)]
struct MockDbusState {
    denied_methods: Mutex<HashSet<String>>,
    active_profile_json: Mutex<String>,
    default_profiles_json: Mutex<String>,
    custom_profiles_json: Mutex<String>,
    all_profiles_json: Mutex<String>,
    cpu_power_json: Mutex<String>,
    gpu_info_json: Mutex<String>,
    set_profile_calls: Mutex<Vec<String>>,
    set_profile_outcomes: Mutex<VecDeque<Result<bool, &'static str>>>,
    set_profile_count: AtomicUsize,
}

#[cfg(unix)]
impl MockDbusState {
    fn new() -> Self {
        Self {
            denied_methods: Mutex::new(HashSet::new()),
            active_profile_json: Mutex::new(
                json!({
                    "id": "__ucc_default_office__",
                    "name": "Office",
                    "description": "Balanced",
                    "odmPowerLimits": [35, 45, 65],
                    "selectedKeyboardProfile": "kb-gaming"
                })
                .to_string(),
            ),
            default_profiles_json: Mutex::new(
                json!([
                    {"id": "__ucc_default_office__", "name": "Office"},
                    {"id": "__ucc_default_performance__", "name": "Performance"}
                ])
                .to_string(),
            ),
            custom_profiles_json: Mutex::new(
                json!([{"id": "custom_1", "name": "Custom 1"}]).to_string(),
            ),
            all_profiles_json: Mutex::new(
                json!([
                    {"id": "__ucc_default_office__", "name": "Office"},
                    {"id": "custom_1", "name": "Custom 1"}
                ])
                .to_string(),
            ),
            cpu_power_json: Mutex::new(json!({"powerDraw": -5}).to_string()),
            gpu_info_json: Mutex::new(
                json!({"temp": {"nested": 1}, "coreFrequency": -10, "powerDraw": {"k": "v"}})
                    .to_string(),
            ),
            set_profile_calls: Mutex::new(Vec::new()),
            set_profile_outcomes: Mutex::new(VecDeque::new()),
            set_profile_count: AtomicUsize::new(0),
        }
    }

    fn set_denied(&self, methods: &[&str]) {
        let mut set = self.denied_methods.lock().unwrap();
        set.clear();
        for m in methods {
            set.insert((*m).to_string());
        }
    }

    fn check(&self, method: &str) -> zbus::fdo::Result<()> {
        if self.denied_methods.lock().unwrap().contains(method) {
            return Err(zbus::fdo::Error::AccessDenied(format!(
                "Polkit denied {method}"
            )));
        }
        Ok(())
    }

    fn set_write_outcomes(&self, outcomes: Vec<Result<bool, &'static str>>) {
        *self.set_profile_outcomes.lock().unwrap() = VecDeque::from(outcomes);
        self.set_profile_calls.lock().unwrap().clear();
        self.set_profile_count.store(0, Ordering::SeqCst);
    }
}

#[cfg(unix)]
struct ErrorInjectingUccd {
    state: Arc<MockDbusState>,
}

#[cfg(unix)]
#[zbus::interface(name = "com.uniwill.uccd")]
impl ErrorInjectingUccd {
    #[zbus(name = "GetDeviceName")]
    async fn get_device_name(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetDeviceName")?;
        Ok("MockUniwill".to_string())
    }

    #[zbus(name = "GetActiveProfileJSON")]
    async fn get_active_profile_json(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetActiveProfileJSON")?;
        Ok(self.state.active_profile_json.lock().unwrap().clone())
    }

    #[zbus(name = "GetDefaultProfilesJSON")]
    async fn get_default_profiles_json(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetDefaultProfilesJSON")?;
        Ok(self.state.default_profiles_json.lock().unwrap().clone())
    }

    #[zbus(name = "GetCustomProfilesJSON")]
    async fn get_custom_profiles_json(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetCustomProfilesJSON")?;
        Ok(self.state.custom_profiles_json.lock().unwrap().clone())
    }

    #[zbus(name = "GetProfilesJSON")]
    async fn get_profiles_json(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetProfilesJSON")?;
        Ok(self.state.all_profiles_json.lock().unwrap().clone())
    }

    #[zbus(name = "GetSettingsJSON")]
    async fn get_settings_json(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetSettingsJSON")?;
        Ok("{}".to_string())
    }

    #[zbus(name = "SetActiveProfile")]
    async fn set_active_profile(&self, profile_id: String) -> zbus::fdo::Result<bool> {
        self.state.check("SetActiveProfile")?;
        self.state.set_profile_count.fetch_add(1, Ordering::SeqCst);
        self.state
            .set_profile_calls
            .lock()
            .unwrap()
            .push(profile_id);
        match self.state.set_profile_outcomes.lock().unwrap().pop_front() {
            Some(Ok(b)) => Ok(b),
            Some(Err(msg)) => Err(zbus::fdo::Error::AccessDenied(msg.to_string())),
            None => Ok(true),
        }
    }

    #[zbus(name = "SetTempProfile")]
    async fn set_temp_profile(&self, profile_name: String) -> zbus::fdo::Result<bool> {
        self.state.check("SetTempProfile")?;
        self.set_active_profile(profile_name).await
    }

    #[zbus(name = "GetFanDataCPU")]
    async fn get_fan_data_cpu(&self) -> zbus::fdo::Result<HashMap<String, OwnedValue>> {
        self.state.check("GetFanDataCPU")?;
        Ok(HashMap::new())
    }

    #[zbus(name = "GetCpuFrequencyMhz")]
    async fn get_cpu_frequency_mhz(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetCpuFrequencyMhz")?;
        Ok(2400)
    }

    #[zbus(name = "GetCpuPowerValuesJSON")]
    async fn get_cpu_power_values_json(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetCpuPowerValuesJSON")?;
        Ok(self.state.cpu_power_json.lock().unwrap().clone())
    }

    #[zbus(name = "GetDGpuInfoValuesJSON")]
    async fn get_dgpu_info_values_json(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetDGpuInfoValuesJSON")?;
        Ok(self.state.gpu_info_json.lock().unwrap().clone())
    }

    #[zbus(name = "GetFanDataGPU1")]
    async fn get_fan_data_gpu1(&self) -> zbus::fdo::Result<HashMap<String, OwnedValue>> {
        self.state.check("GetFanDataGPU1")?;
        Ok(HashMap::new())
    }

    #[zbus(name = "GetFanDataGPU2")]
    async fn get_fan_data_gpu2(&self) -> zbus::fdo::Result<HashMap<String, OwnedValue>> {
        self.state.check("GetFanDataGPU2")?;
        Ok(HashMap::new())
    }

    #[zbus(name = "GetWaterCoolerSupported")]
    async fn get_water_cooler_supported(&self) -> zbus::fdo::Result<bool> {
        self.state.check("GetWaterCoolerSupported")?;
        Ok(true)
    }

    #[zbus(name = "GetWaterCoolerConnected")]
    async fn get_water_cooler_connected(&self) -> zbus::fdo::Result<bool> {
        self.state.check("GetWaterCoolerConnected")?;
        Ok(true)
    }

    #[zbus(name = "IsWaterCoolerEnabled")]
    async fn is_water_cooler_enabled(&self) -> zbus::fdo::Result<bool> {
        self.state.check("IsWaterCoolerEnabled")?;
        Ok(true)
    }

    #[zbus(name = "GetWaterCoolerFanSpeed")]
    async fn get_water_cooler_fan_speed(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetWaterCoolerFanSpeed")?;
        Ok(55)
    }

    #[zbus(name = "GetWaterCoolerPumpLevel")]
    async fn get_water_cooler_pump_level(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetWaterCoolerPumpLevel")?;
        Ok(2)
    }

    #[zbus(name = "GetChargingProfilesAvailable")]
    async fn get_charging_profiles_available(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetChargingProfilesAvailable")?;
        Ok(json!(["balanced"]).to_string())
    }

    #[zbus(name = "GetChargingPrioritiesAvailable")]
    async fn get_charging_priorities_available(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetChargingPrioritiesAvailable")?;
        Ok(json!(["charge"]).to_string())
    }

    #[zbus(name = "GetChargeEndAvailableThresholds")]
    async fn get_charge_end_available_thresholds(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetChargeEndAvailableThresholds")?;
        Ok(json!([80, 90, 100]).to_string())
    }

    #[zbus(name = "GetCurrentChargingProfile")]
    async fn get_current_charging_profile(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetCurrentChargingProfile")?;
        Ok("balanced".to_string())
    }

    #[zbus(name = "GetCurrentChargingPriority")]
    async fn get_current_charging_priority(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetCurrentChargingPriority")?;
        Ok("charge".to_string())
    }

    #[zbus(name = "GetChargeType")]
    async fn get_charge_type(&self) -> zbus::fdo::Result<String> {
        self.state.check("GetChargeType")?;
        Ok("Standard".to_string())
    }

    #[zbus(name = "GetChargeStartThreshold")]
    async fn get_charge_start_threshold(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetChargeStartThreshold")?;
        Ok(60)
    }

    #[zbus(name = "GetChargeEndThreshold")]
    async fn get_charge_end_threshold(&self) -> zbus::fdo::Result<i32> {
        self.state.check("GetChargeEndThreshold")?;
        Ok(80)
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn make_signed_journal_line(tx_id: u64, entry: &ucc_contracts::JournalEntry) -> String {
    let schema_version: u16 = 1;
    let entry_json = serde_json::to_vec(entry).unwrap();
    let entry_str = std::str::from_utf8(&entry_json).unwrap();
    let mut payload = Vec::new();
    payload.extend_from_slice(&schema_version.to_le_bytes());
    payload.extend_from_slice(&tx_id.to_le_bytes());
    payload.extend_from_slice(&entry_json);
    let csum = fnv1a_64(&payload);
    format!(
        "{{\"schema_version\":{schema_version},\"tx_id\":{tx_id},\"checksum_fnv64\":{csum},\"entry\":{entry_str}}}"
    )
}

#[test]
fn lifecycle_export_import_journal_and_bounded_read_coverage() {
    let tmp = TempDir::new("lifecycle");
    let cfg_path = tmp.path().join("settings.json");
    std::fs::write(&cfg_path, r#"{"fanControlEnabled": true}"#).unwrap();

    // 1. run_export with explicit Linux platform and existing custom config
    let bundle_path = tmp.path().join("bundle_linux.json");
    run_export(
        &ExportArgs {
            output: Some(bundle_path.clone()),
            schema: "1.2".into(),
            platform: ExportPlatformArg::Linux,
            config: Some(cfg_path.clone()),
        },
        true,
    )
    .unwrap();
    assert!(bundle_path.exists());

    // 2. read_file_bounded rejects directory as non-regular file
    assert!(run_import(
        &ImportArgs {
            input: tmp.path().to_path_buf(),
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: false,
        },
        true,
    )
    .is_err());

    // 3. read_file_bounded rejects oversized import file (> MAX_CONFIG_FILE_BYTES)
    let oversized_import = tmp.path().join("oversized.json");
    {
        let f = std::fs::File::create(&oversized_import).unwrap();
        f.set_len((ucc_config::MAX_CONFIG_FILE_BYTES + 1) as u64)
            .unwrap();
    }
    assert!(run_import(
        &ImportArgs {
            input: oversized_import,
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: false,
        },
        true,
    )
    .is_err());

    // 4. Relative config path with `.` and `..` in non-existent suffix exercises normalize_abs_path
    let rel_cfg = PathBuf::from(format!(
        "target_nonexistent_ucc_test_{}/./sub/../settings.json",
        std::process::id()
    ));
    run_import(
        &ImportArgs {
            input: bundle_path.clone(),
            config: Some(rel_cfg),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .unwrap();

    // 5. Journal inspection cases via downgrade_to_v1_0 --dry-run
    let journal_path = tmp.path().join("tx_journal.json");

    // 5a. Oversized journal (> 4 MiB) -> Torn
    {
        let f = std::fs::File::create(&journal_path).unwrap();
        f.set_len((4 * 1024 * 1024 + 1) as u64).unwrap();
    }
    assert!(run_import(
        &ImportArgs {
            input: bundle_path.clone(),
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .is_err());
    std::fs::remove_file(&journal_path).unwrap();

    // 5b. Unreadable journal (directory at tx_journal.json) -> DowngradeBlockedUnreadableJournal
    std::fs::create_dir(&journal_path).unwrap();
    assert!(run_import(
        &ImportArgs {
            input: bundle_path.clone(),
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .is_err());
    std::fs::remove_dir(&journal_path).unwrap();

    // 5c. Invalid UTF-8 journal -> Torn
    std::fs::write(&journal_path, [0xffu8, 0xfe, 0x00]).unwrap();
    assert!(run_import(
        &ImportArgs {
            input: bundle_path.clone(),
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .is_err());

    // 5d. Empty/whitespace journal -> Clean
    std::fs::write(&journal_path, "   \n  \n").unwrap();
    run_import(
        &ImportArgs {
            input: bundle_path.clone(),
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .unwrap();

    // 5e. Legacy single-JSON object with state committed / rolled_back (Clean) vs pending (Torn)
    for ok_state in ["committed", "rolled_back"] {
        std::fs::write(&journal_path, format!(r#"{{"state": "{ok_state}"}}"#)).unwrap();
        run_import(
            &ImportArgs {
                input: bundle_path.clone(),
                config: Some(cfg_path.clone()),
                dry_run: true,
                downgrade_to_v1_0: true,
            },
            true,
        )
        .unwrap();
    }
    std::fs::write(&journal_path, r#"{"state": "pending"}"#).unwrap();
    assert!(run_import(
        &ImportArgs {
            input: bundle_path.clone(),
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .is_err());

    // 5f. JSONL with blank line + malformed line + trailing newline -> Torn
    std::fs::write(&journal_path, "\n{not-valid-jsonl}\n").unwrap();
    assert!(run_import(
        &ImportArgs {
            input: bundle_path.clone(),
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .is_err());

    // 5g. Signed JSONL: Superseded without prior mutation -> ConfirmedNotApplied (Clean),
    //     plus tx 2 OutcomeUnknown on "fan:0" healed by tx 3 Committed on "fan:0" (Clean)
    let superseded_no_mut = ucc_contracts::JournalEntry {
        op_id: ucc_contracts::OpId(1),
        resource: ucc_contracts::ResourceKey::new("cpu:gov"),
        expected_resource_rev: 0,
        baseline_value: ucc_contracts::ResourceValue::U64(0),
        target_value: ucc_contracts::ResourceValue::U64(1),
        state: ucc_contracts::WriteState::Superseded,
    };
    let unresolved_fan = ucc_contracts::JournalEntry {
        op_id: ucc_contracts::OpId(2),
        resource: ucc_contracts::ResourceKey::new("fan:0"),
        expected_resource_rev: 0,
        baseline_value: ucc_contracts::ResourceValue::U64(0),
        target_value: ucc_contracts::ResourceValue::U64(50),
        state: ucc_contracts::WriteState::OutcomeUnknown,
    };
    let committed_fan = ucc_contracts::JournalEntry {
        op_id: ucc_contracts::OpId(3),
        resource: ucc_contracts::ResourceKey::new("fan:0"),
        expected_resource_rev: 1,
        baseline_value: ucc_contracts::ResourceValue::U64(50),
        target_value: ucc_contracts::ResourceValue::U64(60),
        state: ucc_contracts::WriteState::ConfirmedApplied,
    };
    let healed_jsonl = format!(
        "\n{}\n{}\n{}\n",
        make_signed_journal_line(1, &superseded_no_mut),
        make_signed_journal_line(2, &unresolved_fan),
        make_signed_journal_line(3, &committed_fan),
    );
    std::fs::write(&journal_path, healed_jsonl).unwrap();
    run_import(
        &ImportArgs {
            input: bundle_path.clone(),
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .unwrap();

    // 5h. Signed JSONL: unresolved tx with only "__tx_persisted__" stays Torn even after later Committed tx
    let unresolved_sentinel = ucc_contracts::JournalEntry {
        op_id: ucc_contracts::OpId(4),
        resource: ucc_contracts::ResourceKey::new("__tx_persisted__"),
        expected_resource_rev: 0,
        baseline_value: ucc_contracts::ResourceValue::U64(0),
        target_value: ucc_contracts::ResourceValue::U64(1),
        state: ucc_contracts::WriteState::OutcomeUnknown,
    };
    let unhealed_jsonl = format!(
        "{}\n{}\n",
        make_signed_journal_line(10, &unresolved_sentinel),
        make_signed_journal_line(11, &committed_fan),
    );
    std::fs::write(&journal_path, unhealed_jsonl).unwrap();
    assert!(run_import(
        &ImportArgs {
            input: bundle_path.clone(),
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .is_err());
    std::fs::remove_file(&journal_path).unwrap();

    // 6. resolve_downgrade_guard: invalid negative targetRevocationFloor vs valid positive integer
    let bad_floor_bundle = tmp.path().join("bad_floor.json");
    std::fs::write(
        &bad_floor_bundle,
        json!({
            "format": "ucc-portable-bundle",
            "schemaVersion": "1.2",
            "targetRevocationFloor": -1,
            "settings": {"fanControlEnabled": true}
        })
        .to_string(),
    )
    .unwrap();
    assert!(run_import(
        &ImportArgs {
            input: bad_floor_bundle,
            config: Some(cfg_path.clone()),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .is_err());

    let valid_floor_bundle = tmp.path().join("valid_floor.json");
    std::fs::write(
        &valid_floor_bundle,
        json!({
            "format": "ucc-portable-bundle",
            "schemaVersion": "1.2",
            "targetRevocationFloor": 5,
            "settings": {"fanControlEnabled": true}
        })
        .to_string(),
    )
    .unwrap();
    run_import(
        &ImportArgs {
            input: valid_floor_bundle,
            config: Some(cfg_path),
            dry_run: true,
            downgrade_to_v1_0: true,
        },
        true,
    )
    .unwrap();
}

#[test]
fn client_helpers_and_profile_summary_coverage() {
    // client.rs line 112: is_transport_error(Address)
    assert!(is_transport_error(&zbus::Error::Address("bad-addr".into())));

    // client.rs lines 241-246: finish_write_rpc_quiet Ok(false) and Err(...)
    assert_eq!(finish_write_rpc_quiet(Ok(false), false), Err(1));
    assert_eq!(
        finish_write_rpc_quiet(Err(zbus::Error::Failure("boom".into())), true),
        Err(1)
    );

    // profile.rs lines 526 & 541: print_profile_summary with odmPowerLimits and selectedKeyboardProfile
    let prof = json!({
        "id": "gaming_1",
        "name": "Gaming",
        "description": "High performance",
        "odmPowerLimits": [35, 45, 65],
        "selectedKeyboardProfile": "kb-gaming"
    });
    print_profile_summary(&prof, true).unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_in_process_rpc_error_paths_and_lifecycle_reset_run() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let state = Arc::new(MockDbusState::new());
    let svc = unique_service_name("cli_full_inproc");
    let conn = connect_on_bus(&daemon.address, &svc).await;
    conn.object_server()
        .at(
            DBUS_PATH,
            ErrorInjectingUccd {
                state: Arc::clone(&state),
            },
        )
        .await
        .expect("register mock dbus interface");

    // 1. Connect client directly to the isolated bus without mutating process env vars.
    let client = CliClient::connect_with_bus_and_service(&daemon.address, &svc, true)
        .await
        .expect("connect client");

    // 2. CpuPowerDrawDto & GpuTelemetryDto negative int + map + invalid type expecting() paths
    let (cpu, _) = client.try_get_cpu_metrics().await;
    assert_eq!(cpu.power, None);
    let (gpu, _) = client.try_get_gpu_metrics().await;
    assert_eq!(gpu.temperature, None);

    *state.cpu_power_json.lock().unwrap() = "[1, 2]".to_string();
    *state.gpu_info_json.lock().unwrap() = "123".to_string();
    let (cpu2, _) = client.try_get_cpu_metrics().await;
    assert_eq!(cpu2.power, None);
    let (gpu2, _) = client.try_get_gpu_metrics().await;
    assert_eq!(gpu2.temperature, None);

    // 3. get_charging_metrics_if_available(true) (lines 1307-1325)
    let ch = client.get_charging_metrics_if_available(true).await;
    assert!(ch.available);
    assert_eq!(ch.start_threshold, Some(60));
    assert_eq!(ch.end_threshold, Some(80));

    // 4. try_get_monitor_metrics fatal AccessDenied (lines 1076-1079)
    state.set_denied(&["GetFanDataCPU"]);
    assert!(client.try_get_monitor_metrics().await.is_err());

    // 5. try_get_water_cooler_metrics:
    //    5a. supported=Ok(true), stage1: connected=Ok, enabled=Denied (hits 1176-1178, 1184)
    state.set_denied(&["IsWaterCoolerEnabled"]);
    assert!(client.try_get_water_cooler_metrics().await.is_err());
    //    5b. supported=Ok(true), stage1: connected=Denied (hits 1169-1171, 1189-1192)
    state.set_denied(&["GetWaterCoolerConnected", "IsWaterCoolerEnabled"]);
    assert!(client.try_get_water_cooler_metrics().await.is_err());
    //    5c. supported=Ok(true), stage1=Ok, stage2: fan+pump Denied (hits 1204-1206, 1211-1213, 1217)
    state.set_denied(&["GetWaterCoolerFanSpeed", "GetWaterCoolerPumpLevel"]);
    assert!(client.try_get_water_cooler_metrics().await.is_err());

    // 6. try_get_charging_metrics:
    //    6a. stage1: profiles=Ok, priorities+end_avail=Denied (hits 1270)
    state.set_denied(&[
        "GetChargingPrioritiesAvailable",
        "GetChargeEndAvailableThresholds",
    ]);
    assert!(client.try_get_charging_metrics().await.is_err());
    //    6b. stage1 all Ok, stage2 all 5 Denied (hits 1294, 1360-1394)
    state.set_denied(&[
        "GetCurrentChargingProfile",
        "GetCurrentChargingPriority",
        "GetChargeType",
        "GetChargeStartThreshold",
        "GetChargeEndThreshold",
    ]);
    assert!(client.try_get_charging_metrics().await.is_err());

    // 7. run_reset without --safe (lifecycle.rs lines 1142-1146)
    state.set_denied(&[]);
    assert_eq!(
        run_reset(&client, &ResetArgs { safe: false }, true).await,
        Err(1)
    );

    // 8. run_wrapped_command empty command (lifecycle.rs lines 860-862)
    assert_eq!(
        run_wrapped_command(
            &RunArgs {
                profile: None,
                command: vec![],
            },
            true,
        )
        .await,
        1
    );

    // 9. run_wrapped_command connect error (lifecycle.rs line 881)
    assert_eq!(
        run_wrapped_command_with_bus_and_service(
            &RunArgs {
                profile: Some("__ucc_default_performance__".into()),
                command: vec!["true".into()],
            },
            &daemon.address,
            "org.test.uccd.nonexistent_service",
            true,
        )
        .await,
        2
    );

    // 10. run_wrapped_command: GetDeviceName Ok, GetActiveProfileJSON Denied (best-effort for temp lease)
    state.set_denied(&["GetActiveProfileJSON"]);
    assert_eq!(
        run_wrapped_command_with_bus_and_service(
            &RunArgs {
                profile: Some("__ucc_default_performance__".into()),
                command: vec!["true".into()],
            },
            &daemon.address,
            &svc,
            true,
        )
        .await,
        0
    );

    // 11. run_wrapped_command: set_active_profile(target) returns false (line 916)
    state.set_denied(&[]);
    state.set_write_outcomes(vec![Ok(false)]);
    assert_eq!(
        run_wrapped_command_with_bus_and_service(
            &RunArgs {
                profile: Some("__ucc_default_performance__".into()),
                command: vec!["true".into()],
            },
            &daemon.address,
            &svc,
            true,
        )
        .await,
        1
    );

    // 12. run_wrapped_command: spawn failure + restore rejected (lines 991-995)
    state.set_write_outcomes(vec![Ok(true), Ok(false)]);
    assert_eq!(
        run_wrapped_command_with_bus_and_service(
            &RunArgs {
                profile: Some("__ucc_default_performance__".into()),
                command: vec!["/nonexistent-ucc-test-binary-xyz".into()],
            },
            &daemon.address,
            &svc,
            true,
        )
        .await,
        127
    );

    // 13. run_wrapped_command: spawn failure + restore RPC denied (lines 996-1000)
    state.set_write_outcomes(vec![Ok(true), Err("restore denied")]);
    assert_eq!(
        run_wrapped_command_with_bus_and_service(
            &RunArgs {
                profile: Some("__ucc_default_performance__".into()),
                command: vec!["/nonexistent-ucc-test-binary-xyz".into()],
            },
            &daemon.address,
            &svc,
            true,
        )
        .await,
        127
    );

    // 14. run_wrapped_command: normal child exit + restore RPC denied (lines 1105-1110)
    state.set_write_outcomes(vec![Ok(true), Err("restore denied")]);
    assert_eq!(
        run_wrapped_command_with_bus_and_service(
            &RunArgs {
                profile: Some("__ucc_default_performance__".into()),
                command: vec!["true".into()],
            },
            &daemon.address,
            &svc,
            true,
        )
        .await,
        1
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile_command_error_paths_and_signal_interrupts() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let state = Arc::new(MockDbusState::new());
    let svc = unique_service_name("cli_full_prof");
    let conn = connect_on_bus(&daemon.address, &svc).await;
    conn.object_server()
        .at(
            DBUS_PATH,
            ErrorInjectingUccd {
                state: Arc::clone(&state),
            },
        )
        .await
        .expect("register mock dbus interface");

    // 1. Non-array JSON responses for profile get, list, defaults, customs
    *state.default_profiles_json.lock().unwrap() = "{}".to_string();
    *state.custom_profiles_json.lock().unwrap() = "{}".to_string();
    *state.all_profiles_json.lock().unwrap() = "{}".to_string();

    for args in [
        &["profile", "get", "missing_id"][..],
        &["profile", "list"][..],
        &["profile", "defaults"][..],
        &["profile", "customs"][..],
    ] {
        let out = run_cli_on_bus(&daemon.address, &svc, args).await;
        assert!(
            !out.status.success(),
            "expected failure for {args:?}, got success"
        );
    }

    // Valid defaults, non-array customs -> hits profile.rs line 200
    *state.default_profiles_json.lock().unwrap() = "[]".to_string();
    assert!(!run_cli_on_bus(&daemon.address, &svc, &["profile", "list"])
        .await
        .status
        .success());
    // Valid defaults & customs, non-array all -> hits profile.rs line 209
    *state.custom_profiles_json.lock().unwrap() = "[]".to_string();
    assert!(!run_cli_on_bus(&daemon.address, &svc, &["profile", "list"])
        .await
        .status
        .success());
    *state.all_profiles_json.lock().unwrap() = "[]".to_string();

    // 2. Partial AccessDenied on `profile list --json`: defaults Ok, customs Denied (lines 174-176, 180-184)
    state.set_denied(&["GetCustomProfilesJSON"]);
    assert!(
        !run_cli_on_bus(&daemon.address, &svc, &["--json", "profile", "list"])
            .await
            .status
            .success()
    );

    // 3. `profile set --for 50ms` when GetActiveProfileJSON is denied (best-effort for temp lease)
    state.set_denied(&["GetActiveProfileJSON"]);
    assert!(run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "profile",
            "set",
            "__ucc_default_performance__",
            "--for",
            "50ms"
        ]
    )
    .await
    .status
    .success());

    // 4. `profile set --for 20ms` when 2nd set_active_profile (restore) returns AccessDenied (lines 375-384)
    state.set_denied(&[]);
    state.set_write_outcomes(vec![Ok(true), Err("restore denied")]);
    assert!(!run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "profile",
            "set",
            "__ucc_default_performance__",
            "--for",
            "20ms"
        ]
    )
    .await
    .status
    .success());

    // 5. Signal interrupts on `profile set --for 10s` (SIGINT -> 130, SIGTERM -> 143, SIGHUP -> 129)
    #[cfg(unix)]
    {
        for (sig, expected_code) in [("INT", 130), ("TERM", 143), ("HUP", 129)] {
            state.set_profile_calls.lock().unwrap().clear();
            state.set_write_outcomes(vec![Ok(true), Ok(true)]);
            let mut child = ChildGuard(
                cli_command_on_bus(&daemon.address, &svc)
                    .args([
                        "profile",
                        "set",
                        "__ucc_default_performance__",
                        "--for",
                        "10s",
                    ])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .expect("spawn ucc-cli profile set"),
            );
            for _ in 0..160 {
                if !state.set_profile_calls.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            assert!(
                !state.set_profile_calls.lock().unwrap().is_empty(),
                "timed out waiting for profile set before SIG{sig}"
            );
            let pid = child.0.id().to_string();
            let ks = tokio::process::Command::new("kill")
                .args(["-s", sig, &pid])
                .status()
                .await
                .expect("kill signal");
            assert!(ks.success());
            let status = wait_child_status_async(&mut child.0, std::time::Duration::from_secs(10))
                .await
                .expect("wait profile set");
            assert_eq!(status.code(), Some(expected_code));
        }

        // 6. Signal forwarding on `ucc-cli run --profile ... -- <child>` for SIGINT (with restore rejected -> line 1116) and SIGHUP
        for (sig, expected_code, restore_ok) in [("INT", 130, false), ("HUP", 129, true)] {
            state.set_profile_calls.lock().unwrap().clear();
            state.set_write_outcomes(vec![Ok(true), Ok(restore_ok)]);
            struct ReadyFileGuard(std::path::PathBuf);
            impl Drop for ReadyFileGuard {
                fn drop(&mut self) {
                    let _ = std::fs::remove_file(&self.0);
                }
            }
            let ready_file = std::env::temp_dir().join(format!(
                "ucc_cli_run_ready_{}_{}_{}",
                std::process::id(),
                sig,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ready_guard = ReadyFileGuard(ready_file.clone());
            let mut child = ChildGuard(
                cli_command_on_bus(&daemon.address, &svc)
                    .args([
                        "run",
                        "--profile",
                        "__ucc_default_performance__",
                        "--",
                        "sh",
                        "-c",
                        r#"printf ready > "$1" && exec sleep 10"#,
                        "_",
                        ready_file.to_str().expect("utf8 ready path"),
                    ])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .expect("spawn ucc-cli run"),
            );
            for _ in 0..200 {
                if !state.set_profile_calls.lock().unwrap().is_empty() && ready_file.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            assert!(
                !state.set_profile_calls.lock().unwrap().is_empty(),
                "timed out waiting for temporary profile switch before SIG{sig}"
            );
            assert!(
                ready_file.exists(),
                "timed out waiting for child process readiness before SIG{sig}"
            );
            let pid = child.0.id().to_string();
            let ks = tokio::process::Command::new("kill")
                .args(["-s", sig, &pid])
                .status()
                .await
                .expect("kill signal");
            assert!(ks.success(), "kill -s {sig} failed");

            let output = wait_child_output_async(&mut child.0, std::time::Duration::from_secs(10))
                .await
                .expect("wait run output");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(expected_code),
                "unexpected exit status on SIG{sig}: status={:?}, stderr={stderr}",
                output.status
            );
            assert!(
                !stderr.contains("panicked at"),
                "ucc-cli run panicked on SIG{sig}: stderr={stderr}"
            );
            let calls = state.set_profile_calls.lock().unwrap().clone();
            assert_eq!(
                calls.len(),
                2,
                "ucc-cli run must perform temporary profile switch + restore on SIG{sig}, got calls={calls:?}, stderr={stderr}"
            );
            assert_eq!(calls[0], "__ucc_default_performance__");
            assert_ne!(
                calls[1], "__ucc_default_performance__",
                "restore call must switch back to original profile, got calls={calls:?}"
            );
            if !restore_ok {
                assert!(
                    stderr.to_ascii_lowercase().contains("restore")
                        || stderr.to_ascii_lowercase().contains("warning")
                        || stderr.to_ascii_lowercase().contains("rejected"),
                    "rejected restore on SIG{sig} must log a warning to stderr, got: {stderr:?}"
                );
            }
        }
    }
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
