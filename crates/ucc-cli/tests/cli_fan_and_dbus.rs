// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(unix)]

//! Reproduction tests for confirmed `ucc-cli` findings on commit `1d07126`:
//! - R07: `charging set-thresholds` must filter `< 0` baseline sentinels and inspect/report rollback failure
//! - N20: `monitor --json` must output `null` (not `0`) for unavailable GPU metrics
//! - R24: CLI write/Polkit commands must allow >1500ms interactive Polkit authorization window

mod common;

use common::{run_cli_on_bus, unique_service_name, PrivateDbusDaemon};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, UccdBackend};
use zbus::connection::Builder;
use zbus::zvariant::OwnedValue;

struct ChargingRollbackMockBackend {
    prev_end: i32,
    written_ends: Mutex<Vec<i32>>,
    fail_second_end_write: bool,
}

impl UccdBackend for ChargingRollbackMockBackend {
    fn get_charge_start_threshold(&self) -> i32 {
        -1
    }

    fn get_charge_end_threshold(&self) -> i32 {
        self.prev_end
    }

    fn set_charge_end_threshold(&self, value: i32) -> bool {
        let mut w = self.written_ends.lock().unwrap();
        w.push(value);
        if self.fail_second_end_write && w.len() >= 2 {
            return false;
        }
        value >= 0
    }

    fn set_charge_start_threshold(&self, _value: i32) -> bool {
        // Force rollback path after end threshold succeeds.
        false
    }
}

/// R07: `charging.rs` must filter `< 0` sentinel baselines (never attempting to roll back to `-1`)
/// and must check the rollback `Result<bool>` and report when rollback fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r07_charging_set_thresholds_handles_minus_one_and_reports_rollback_failure() {
    let daemon = PrivateDbusDaemon::spawn().await;

    // Case 1: baseline end threshold is sentinel -1 -> CLI must NOT call SetChargeEndThreshold(-1).
    let minus_one_backend = Arc::new(ChargingRollbackMockBackend {
        prev_end: -1,
        written_ends: Mutex::new(Vec::new()),
        fail_second_end_write: false,
    });
    let svc_sentinel = unique_service_name("r07_sentinel");
    let _conn1 = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(svc_sentinel.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &_conn1,
        Arc::clone(&minus_one_backend),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .unwrap();

    let out1 = run_cli_on_bus(
        &daemon.address,
        &svc_sentinel,
        &["charging", "set-thresholds", "60", "85"],
    )
    .await;
    assert!(
        !out1.status.success(),
        "expected non-zero exit when start setter fails"
    );
    let writes1 = minus_one_backend.written_ends.lock().unwrap().clone();
    assert!(
        !writes1.contains(&-1),
        "R07: CLI must filter < 0 sentinel baseline and never send SetChargeEndThreshold(-1); writes={writes1:?}"
    );

    // Case 2: valid baseline (70), end set to 85 succeeds, start fails, rollback to 70 returns false ->
    // CLI stderr must explicitly report rollback failure.
    let fail_rb_backend = Arc::new(ChargingRollbackMockBackend {
        prev_end: 70,
        written_ends: Mutex::new(Vec::new()),
        fail_second_end_write: true,
    });
    let svc_rb = unique_service_name("r07_rollback");
    let _conn2 = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(svc_rb.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &_conn2,
        Arc::clone(&fail_rb_backend),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .unwrap();

    let out2 = run_cli_on_bus(
        &daemon.address,
        &svc_rb,
        &["charging", "set-thresholds", "60", "85"],
    )
    .await;
    assert!(!out2.status.success());
    let stderr2 = String::from_utf8_lossy(&out2.stderr).to_ascii_lowercase();
    assert!(
        stderr2.contains("rollback failed") || stderr2.contains("failed to roll back"),
        "R07: CLI must check rollback Result<bool> and report rollback failure on stderr, got: {stderr2}"
    );

    // Source verification: charging.rs must not discard rollback result with `let _ =`.
    let charging_src = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/commands/charging.rs"),
    )
    .expect("read charging.rs");
    assert!(
        !charging_src.contains(
            "let _ = crate::client::with_rpc_timeout(\n                            client.proxy().set_charge_end_threshold(prev)"
        ),
        "R07: charging.rs must inspect rollback Result<bool> instead of discarding it"
    );
}

struct SleepingGpuMockBackend;

impl UccdBackend for SleepingGpuMockBackend {
    fn get_fan_data_cpu(&self) -> HashMap<String, OwnedValue> {
        HashMap::from([
            ("speed".to_string(), OwnedValue::from(45_i32)),
            ("temp".to_string(), OwnedValue::from(58_i32)),
            ("timestamp".to_string(), OwnedValue::from(1_i64)),
        ])
    }

    // Return empty GPU data so GpuMetrics temperature/frequency/power/fan_percent remain `None`.
    fn get_fan_data_gpu1(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    fn get_dgpu_info_values_json(&self) -> String {
        "{}".to_string()
    }
}

/// N20: `monitor --json` must preserve `null` for unavailable (`None`) GPU metrics instead of
/// coercing `None` to `0` via `.unwrap_or(0)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n20_monitor_json_outputs_null_for_unavailable_gpu_metrics() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let svc = unique_service_name("n20_monitor");
    let _conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(svc.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &_conn,
        Arc::new(SleepingGpuMockBackend),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .unwrap();

    let out = run_cli_on_bus(&daemon.address, &svc, &["--json", "monitor", "-n", "1"]).await;
    assert!(
        out.status.success(),
        "monitor --json -n 1 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first_line = stdout
        .lines()
        .next()
        .expect("monitor must emit a JSON line");
    let row: Value = serde_json::from_str(first_line)
        .unwrap_or_else(|e| panic!("invalid monitor JSON '{first_line}': {e}"));

    assert!(
        row["gpu"]["temperature"].is_null(),
        "N20: unavailable GPU temperature must be JSON null, got {:?}",
        row["gpu"]["temperature"]
    );
    assert!(
        row["gpu"]["frequency"].is_null(),
        "N20: unavailable GPU frequency must be JSON null, got {:?}",
        row["gpu"]["frequency"]
    );
}

struct SlowPolkitWriteMockBackend;

impl UccdBackend for SlowPolkitWriteMockBackend {
    fn set_active_profile(&self, _profile_id: &str) -> bool {
        // Simulate interactive Polkit approval taking 1.8s (> 1.5s read timeout, << 30s Polkit window).
        std::thread::sleep(Duration::from_millis(1800));
        true
    }
}

/// R24: Write / Polkit-authenticated CLI commands (`profile set`) must not use the 1500ms read
/// timeout (`DEFAULT_RPC_TIMEOUT`), which cuts off interactive Polkit prompts (up to 30s).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r24_cli_write_rpc_timeout_allows_polkit_interaction() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let svc = unique_service_name("r24_polkit_timeout");
    let _conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(svc.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &_conn,
        Arc::new(SlowPolkitWriteMockBackend),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .unwrap();

    let out = run_cli_on_bus(&daemon.address, &svc, &["profile", "set", "default"]).await;
    assert!(
        out.status.success(),
        "R24: `ucc-cli profile set` timed out at 1500ms instead of allowing Polkit interaction window; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// M-CLI-01: Mutating CLI commands must propagate or explicitly report D-Bus/timeout errors
/// instead of silently masking `Result<bool, _>` with `.unwrap_or(false)`.
#[test]
fn m_cli_01_mutating_commands_do_not_mask_dbus_errors_with_unwrap_or_false() {
    let commands_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/commands");
    let mutating_files = [
        "charging.rs",
        "cooler.rs",
        "devices.rs",
        "fan.rs",
        "hardware.rs",
        "keyboard.rs",
        "lightbar.rs",
        "power.rs",
        "profile.rs",
        "statemap.rs",
    ];

    let mut offenders = Vec::new();
    for file in mutating_files {
        let path = commands_dir.join(file);
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        // Check for `.await` followed by `.unwrap_or(false)` across lines/whitespace.
        let compact: String = src.split_whitespace().collect::<Vec<_>>().join(" ");
        if compact.contains(".await .unwrap_or(false)")
            || compact.contains(".await.unwrap_or(false)")
        {
            offenders.push(file);
        }
    }

    assert!(
        offenders.is_empty(),
        "M-CLI-01: mutating CLI commands must not mask D-Bus RPC errors with `.await.unwrap_or(false)`; offenders: {offenders:?}"
    );
}

fn nested_fan_entry(timestamp: i64, data: i32) -> OwnedValue {
    let inner = HashMap::from([
        ("timestamp".to_string(), OwnedValue::from(timestamp)),
        ("data".to_string(), OwnedValue::from(data)),
    ]);
    OwnedValue::try_from(zbus::zvariant::Value::from(inner)).expect("encode nested fan sample")
}

struct FanMetricsEdgeMockBackend {
    cpu: HashMap<String, OwnedValue>,
    gpu1: HashMap<String, OwnedValue>,
    gpu2: HashMap<String, OwnedValue>,
}

impl UccdBackend for FanMetricsEdgeMockBackend {
    fn get_fan_data_cpu(&self) -> HashMap<String, OwnedValue> {
        self.cpu.clone()
    }

    fn get_fan_data_gpu1(&self) -> HashMap<String, OwnedValue> {
        self.gpu1.clone()
    }

    fn get_fan_data_gpu2(&self) -> HashMap<String, OwnedValue> {
        self.gpu2.clone()
    }
}

async fn run_status_json_with_fan_backend(
    daemon: &PrivateDbusDaemon,
    tag: &str,
    backend: FanMetricsEdgeMockBackend,
) -> Value {
    let svc = unique_service_name(tag);
    let _conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(svc.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(&_conn, Arc::new(backend), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    let out = run_cli_on_bus(&daemon.address, &svc, &["status", "--json"]).await;
    assert!(
        out.status.success(),
        "status --json failed for {tag}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid status --json output for {tag}: {e}; stdout={}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fan_metrics_real_rpm_valid_zero_and_stale_timestamp_edge_cases() {
    let daemon = PrivateDbusDaemon::spawn().await;

    // 1. Valid realRpm overrides the estimated speed * 60 RPM calculation.
    let valid_rpm = run_status_json_with_fan_backend(
        &daemon,
        "fan_real_rpm_valid",
        FanMetricsEdgeMockBackend {
            cpu: HashMap::from([
                ("timestamp".to_string(), OwnedValue::from(1_700_000_000_i64)),
                ("temp".to_string(), OwnedValue::from(62_i32)),
                ("speed".to_string(), OwnedValue::from(50_i32)),
                ("realRpm".to_string(), OwnedValue::from(2450_i32)),
            ]),
            gpu1: HashMap::new(),
            gpu2: HashMap::new(),
        },
    )
    .await;
    assert_eq!(valid_rpm["cpu"]["temperature"].as_i64(), Some(62));
    assert_eq!(valid_rpm["cpu"]["fanPercent"].as_i64(), Some(50));
    assert_eq!(valid_rpm["cpu"]["fanRPM"].as_i64(), Some(2450));

    // 2. realRpm == 0 is a valid tachometer reading (stopped fan) and overrides speed * 60.
    let zero_rpm = run_status_json_with_fan_backend(
        &daemon,
        "fan_real_rpm_zero",
        FanMetricsEdgeMockBackend {
            cpu: HashMap::from([
                ("timestamp".to_string(), OwnedValue::from(1_700_000_001_i64)),
                ("speed".to_string(), OwnedValue::from(40_i32)),
                ("realRpm".to_string(), OwnedValue::from(0_i32)),
            ]),
            gpu1: HashMap::new(),
            gpu2: HashMap::new(),
        },
    )
    .await;
    assert_eq!(zero_rpm["cpu"]["fanPercent"].as_i64(), Some(40));
    assert_eq!(zero_rpm["cpu"]["fanRPM"].as_i64(), Some(0));

    // 3. Stale top-level timestamp == 0 drops all fan metrics (temp, speed, realRpm).
    let stale_top = run_status_json_with_fan_backend(
        &daemon,
        "fan_stale_top_ts",
        FanMetricsEdgeMockBackend {
            cpu: HashMap::from([
                ("timestamp".to_string(), OwnedValue::from(0_i64)),
                ("temp".to_string(), OwnedValue::from(71_i32)),
                ("speed".to_string(), OwnedValue::from(55_i32)),
                ("realRpm".to_string(), OwnedValue::from(3100_i32)),
            ]),
            gpu1: HashMap::new(),
            gpu2: HashMap::new(),
        },
    )
    .await;
    assert!(stale_top["cpu"]["temperature"].is_null());
    assert!(stale_top["cpu"]["fanPercent"].is_null());
    assert!(stale_top["cpu"]["fanRPM"].is_null());

    // 4. Stale nested realRpm (timestamp == 0) is ignored while fresh nested speed falls back to speed * 60.
    let stale_nested_rpm = run_status_json_with_fan_backend(
        &daemon,
        "fan_stale_nested_rpm",
        FanMetricsEdgeMockBackend {
            cpu: HashMap::from([
                ("speed".to_string(), nested_fan_entry(1_700_000_002, 45)),
                ("realRpm".to_string(), nested_fan_entry(0, 4200)),
            ]),
            gpu1: HashMap::new(),
            gpu2: HashMap::new(),
        },
    )
    .await;
    assert_eq!(stale_nested_rpm["cpu"]["fanPercent"].as_i64(), Some(45));
    assert_eq!(stale_nested_rpm["cpu"]["fanRPM"].as_i64(), Some(45 * 60));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fan_metrics_single_gpu_fan_vs_dual_gpu_fans() {
    let daemon = PrivateDbusDaemon::spawn().await;

    // Single GPU fan (only gpu1 populated) with realRpm.
    let single_gpu1 = run_status_json_with_fan_backend(
        &daemon,
        "fan_single_gpu1",
        FanMetricsEdgeMockBackend {
            cpu: HashMap::new(),
            gpu1: HashMap::from([
                ("timestamp".to_string(), OwnedValue::from(100_i64)),
                ("speed".to_string(), OwnedValue::from(60_i32)),
                ("realRpm".to_string(), OwnedValue::from(3150_i32)),
            ]),
            gpu2: HashMap::new(),
        },
    )
    .await;
    assert_eq!(single_gpu1["gpu"]["fanPercent"].as_i64(), Some(60));
    assert_eq!(single_gpu1["gpu"]["fanRPM"].as_i64(), Some(3150));

    // Single GPU fan (only gpu2 populated, gpu1 stale) without realRpm -> falls back to speed * 60.
    let single_gpu2 = run_status_json_with_fan_backend(
        &daemon,
        "fan_single_gpu2",
        FanMetricsEdgeMockBackend {
            cpu: HashMap::new(),
            gpu1: HashMap::from([
                ("timestamp".to_string(), OwnedValue::from(0_i64)),
                ("speed".to_string(), OwnedValue::from(90_i32)),
                ("realRpm".to_string(), OwnedValue::from(5000_i32)),
            ]),
            gpu2: HashMap::from([
                ("timestamp".to_string(), OwnedValue::from(100_i64)),
                ("speed".to_string(), OwnedValue::from(70_i32)),
            ]),
        },
    )
    .await;
    assert_eq!(single_gpu2["gpu"]["fanPercent"].as_i64(), Some(70));
    assert_eq!(single_gpu2["gpu"]["fanRPM"].as_i64(), Some(70 * 60));

    // Dual GPU fans (both gpu1 and gpu2 populated) average both fanPercent and realRpm.
    let dual_gpu = run_status_json_with_fan_backend(
        &daemon,
        "fan_dual_gpu",
        FanMetricsEdgeMockBackend {
            cpu: HashMap::new(),
            gpu1: HashMap::from([
                ("timestamp".to_string(), OwnedValue::from(100_i64)),
                ("speed".to_string(), OwnedValue::from(40_i32)),
                ("realRpm".to_string(), OwnedValue::from(2000_i32)),
            ]),
            gpu2: HashMap::from([
                ("timestamp".to_string(), OwnedValue::from(100_i64)),
                ("speed".to_string(), OwnedValue::from(80_i32)),
                ("realRpm".to_string(), OwnedValue::from(4000_i32)),
            ]),
        },
    )
    .await;
    assert_eq!(dual_gpu["gpu"]["fanPercent"].as_i64(), Some(60));
    assert_eq!(dual_gpu["gpu"]["fanRPM"].as_i64(), Some(3000));
}

#[derive(Default)]
struct EmptyFanCurveMockBackend {
    applied: Mutex<Vec<String>>,
}

impl UccdBackend for EmptyFanCurveMockBackend {
    fn get_fan_profile(&self, _name: &str) -> String {
        r#"{"tableCPU": []}"#.to_string()
    }

    fn apply_fan_profiles(&self, fan_profiles_json: &str) -> bool {
        self.applied
            .lock()
            .unwrap()
            .push(fan_profiles_json.to_string());
        true
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r5_4_fan_set_rejects_empty_curve_array() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(EmptyFanCurveMockBackend::default());
    let svc = unique_service_name("r5_4_empty_curve");
    let _conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(svc.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(&_conn, Arc::clone(&backend), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "set", "empty-curve"]).await;
    assert_eq!(
        out.status.code(),
        Some(1),
        "fan set must reject empty tableCPU array with exit code 1: {out:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no fan curve tables"),
        "expected 'no fan curve tables' on stderr, got: {stderr}"
    );
    assert!(
        backend.applied.lock().unwrap().is_empty(),
        "ApplyFanProfiles must not be called when curve arrays are empty"
    );
}
