// SPDX-License-Identifier: GPL-3.0-or-later

//! Tests for Phase 3 (`M16.CLI`) commands:
//! - `ucc-cli run` (Steam `%command%` wrapper + exit-code propagation)
//! - `ucc-cli profile set --for <DURATION>`
//! - `ucc-cli export` / `ucc-cli import` (Linux & Windows 11 portable round-trip)
//! - `ucc-cli reset --safe`

#[cfg(unix)]
mod common;

use clap::Parser;
#[cfg(unix)]
use common::{connect_on_bus, run_cli_on_bus_timeout, unique_service_name, PrivateDbusDaemon};
#[cfg(unix)]
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ucc_cli::cli::{parse_duration_arg, Cli, Commands, ProfileAction};
use ucc_cli::run_cli;
#[cfg(unix)]
use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, UccdBackend};

struct TempDirGuard {
    path: std::path::PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}-{seq}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn duration_parser_supports_human_units_and_rejects_zero_or_invalid() {
    assert_eq!(parse_duration_arg("30s").unwrap(), Duration::from_secs(30));
    assert_eq!(parse_duration_arg("5m").unwrap(), Duration::from_secs(300));
    assert_eq!(parse_duration_arg("2h").unwrap(), Duration::from_secs(7200));
    assert_eq!(
        parse_duration_arg("1h30m").unwrap(),
        Duration::from_secs(5400)
    );
    assert_eq!(
        parse_duration_arg("500ms").unwrap(),
        Duration::from_millis(500)
    );
    assert_eq!(parse_duration_arg("45").unwrap(), Duration::from_secs(45));

    assert!(parse_duration_arg("0s").is_err());
    assert!(parse_duration_arg("").is_err());
    assert!(parse_duration_arg("abc").is_err());
    assert!(parse_duration_arg("-10s").is_err());
}

#[test]
fn cli_parses_profile_set_for_run_export_import_and_reset_safe() {
    let parsed = Cli::try_parse_from(["ucc-cli", "profile", "set", "performance", "--for", "15m"])
        .expect("profile set --for should parse");
    match parsed.command {
        Some(Commands::Profile {
            action: Some(ProfileAction::Set { id, duration }),
        }) => {
            assert_eq!(id, "performance");
            assert_eq!(duration, Some(Duration::from_secs(900)));
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let run_parsed = Cli::try_parse_from([
        "ucc-cli",
        "run",
        "--profile",
        "performance",
        "--",
        "echo",
        "steam-game",
    ])
    .expect("ucc-cli run should parse Steam %command% wrapper");
    match run_parsed.command {
        Some(Commands::Run(args)) => {
            assert_eq!(args.profile.as_deref(), Some("performance"));
            assert_eq!(args.command, vec!["echo", "steam-game"]);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let reset_parsed = Cli::try_parse_from(["ucc-cli", "reset", "--safe"])
        .expect("ucc-cli reset --safe should parse");
    assert!(matches!(
        reset_parsed.command,
        Some(Commands::Reset(ref r)) if r.safe
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn ucc_cli_run_executes_wrapped_command_and_propagates_exit_code() {
    let ok_code = run_cli(["ucc-cli", "run", "--", "sh", "-c", "exit 0"]).await;
    assert_eq!(ok_code, 0);

    let nonzero_code = run_cli(["ucc-cli", "run", "--", "sh", "-c", "exit 42"]).await;
    assert_eq!(nonzero_code, 42);

    // Missing executable must propagate exit code 127 (spawn failure).
    let missing_code = run_cli([
        "ucc-cli",
        "run",
        "--",
        "/nonexistent-ucc-cli-test-binary-127",
    ])
    .await;
    assert_eq!(missing_code, 127);
}

#[cfg(windows)]
#[tokio::test]
async fn ucc_cli_run_executes_wrapped_command_and_propagates_exit_code_windows() {
    let ok_code = run_cli(["ucc-cli", "run", "--", "cmd", "/C", "exit 0"]).await;
    assert_eq!(ok_code, 0);

    let nonzero_code = run_cli(["ucc-cli", "run", "--", "cmd", "/C", "exit 42"]).await;
    assert_eq!(nonzero_code, 42);

    let missing_code = run_cli([
        "ucc-cli",
        "run",
        "--",
        "nonexistent-ucc-cli-test-binary-127.exe",
    ])
    .await;
    assert_eq!(missing_code, 127);
}

#[tokio::test]
async fn ucc_cli_export_and_import_roundtrip_linux_and_windows_bundles() {
    let _tmp_guard = TempDirGuard::new("ucc-cli-v1-2-test");
    let tmp_dir = _tmp_guard.path();
    let src_cfg = tmp_dir.join("source_settings.json");
    let win_bundle = tmp_dir.join("win11_bundle.json");
    let dst_cfg = tmp_dir.join("imported_settings.json");

    // Seed a v1.0 settings file.
    let initial = serde_json::json!({
        "keyboardLayout": "frixit-mechrevo",
        "fanControlEnabled": true,
        "sensorDataCollection": false,
        "customVendorNote": "cross-os-test"
    });
    std::fs::write(&src_cfg, serde_json::to_string_pretty(&initial).unwrap()).unwrap();

    // Export as a Windows 11 portable v1.2 bundle.
    let exp_code = run_cli([
        "ucc-cli",
        "--json",
        "export",
        "--config",
        src_cfg.to_str().unwrap(),
        "--platform",
        "windows",
        "--schema",
        "1.2",
        "--output",
        win_bundle.to_str().unwrap(),
    ])
    .await;
    assert_eq!(exp_code, 0);

    let bundle_text = std::fs::read_to_string(&win_bundle).unwrap();
    assert!(bundle_text.contains(r#""format": "ucc-portable-bundle""#));
    assert!(bundle_text.contains(r#""sourcePlatform": "windows""#));
    assert!(bundle_text.contains(r#""schemaVersion": "1.2""#));

    // Import that Windows 11 bundle into a Linux config path with explicit v1.0 downgrade.
    let imp_code = run_cli([
        "ucc-cli",
        "--json",
        "import",
        win_bundle.to_str().unwrap(),
        "--config",
        dst_cfg.to_str().unwrap(),
        "--downgrade-to-v1-0",
    ])
    .await;
    assert_eq!(imp_code, 0);

    let imported_text = std::fs::read_to_string(&dst_cfg).unwrap();
    assert!(imported_text.contains("frixit-mechrevo"));
    assert!(imported_text.contains("cross-os-test"));
    assert!(!imported_text.contains("schemaVersion"));
}

#[tokio::test]
async fn ucc_cli_v1_2_negative_controls_duration_import_and_reset_safe() {
    assert!(parse_duration_arg("+10s").is_err());
    assert!(parse_duration_arg("999999999999999999999999999999999999h").is_err());
    assert!(parse_duration_arg("9999999s").is_err());

    // `reset` without `--safe` must fail locally with exit code 1 (without D-Bus).
    let reset_no_safe = run_cli(["ucc-cli", "--json", "reset"]).await;
    assert_eq!(reset_no_safe, 1);

    let _tmp_guard = TempDirGuard::new("ucc-cli-neg-test");
    let tmp_dir = _tmp_guard.path();

    // Unknown bundle format must be rejected.
    let bad_fmt = tmp_dir.join("bad_format.json");
    std::fs::write(
        &bad_fmt,
        r#"{"format":"other-bundle","settings":{"fanControlEnabled":true}}"#,
    )
    .unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bad_fmt.to_str().unwrap(),
            "--dry-run"
        ])
        .await,
        1
    );

    // Non-string schemaVersion must be rejected.
    let bad_schema = tmp_dir.join("bad_schema.json");
    std::fs::write(
        &bad_schema,
        r#"{"format":"ucc-portable-bundle","schemaVersion":123,"settings":{"fanControlEnabled":true}}"#,
    )
    .unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bad_schema.to_str().unwrap(),
            "--dry-run"
        ])
        .await,
        1
    );

    // Invalid settings inside bundle must fail validation even under --dry-run.
    let bad_val = tmp_dir.join("bad_val.json");
    std::fs::write(
        &bad_val,
        r#"{"format":"ucc-portable-bundle","schemaVersion":"1.2","settings":{"chargeStartThreshold":90,"chargeEndThreshold":50}}"#,
    )
    .unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bad_val.to_str().unwrap(),
            "--dry-run"
        ])
        .await,
        1
    );

    // Positive --dry-run must return 0 without creating or modifying the destination config.
    let valid_bundle = tmp_dir.join("valid_bundle.json");
    let dry_dst = tmp_dir.join("dry_run_never_written.json");
    std::fs::write(
        &valid_bundle,
        r#"{"format":"ucc-portable-bundle","schemaVersion":"1.2","settings":{"schemaVersion":"1.2","fanControlEnabled":true}}"#,
    )
    .unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            valid_bundle.to_str().unwrap(),
            "--config",
            dry_dst.to_str().unwrap(),
            "--dry-run",
        ])
        .await,
        0
    );
    assert!(
        !dry_dst.exists(),
        "--dry-run must not create destination config file"
    );

    // Also verify --dry-run does not modify an already-existing destination config file.
    let existing_bytes = br#"{"fanControlEnabled":false,"sentinel":"untouched"}"#;
    std::fs::write(&dry_dst, existing_bytes).unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            valid_bundle.to_str().unwrap(),
            "--config",
            dry_dst.to_str().unwrap(),
            "--dry-run",
        ])
        .await,
        0
    );
    assert_eq!(
        std::fs::read(&dry_dst).unwrap(),
        existing_bytes,
        "--dry-run must not mutate an already-existing destination config file"
    );
}

#[tokio::test]
async fn issue_54_and_49_downgrade_verifies_revocation_floor_and_scoped_journal() {
    let _tmp_guard = TempDirGuard::new("ucc-cli-floor-test");
    let tmp_dir = _tmp_guard.path();

    let bundle_path = tmp_dir.join("bundle.json");
    std::fs::write(
        &bundle_path,
        r#"{"format":"ucc-portable-bundle","schemaVersion":"1.2","revocationFloor":5,"settings":{"schemaVersion":"1.2","fanControlEnabled":true}}"#,
    )
    .unwrap();

    let dst_cfg = tmp_dir.join("settings.json");
    let floor_file = tmp_dir.join("revocation_floor.json");

    // 1. Preserved floor (durable 5 <= target 5) succeeds.
    std::fs::write(&floor_file, r#"{"revocationFloor":5}"#).unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bundle_path.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--downgrade-to-v1-0",
        ])
        .await,
        0
    );

    // 2. Higher durable floor (durable 10 > target 5) must be rejected (#54).
    std::fs::write(&floor_file, r#"{"revocationFloor":10}"#).unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bundle_path.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--downgrade-to-v1-0",
        ])
        .await,
        1
    );

    // 3. Corrupted trust-floor file must fail closed (#54).
    std::fs::write(&floor_file, r#"{not-json"#).unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bundle_path.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--downgrade-to-v1-0",
        ])
        .await,
        1
    );

    // 3b. Dual-key durable floor uses max(revocationFloor, durable_revocation_floor) (#54).
    std::fs::write(
        &floor_file,
        r#"{"revocationFloor":3,"durable_revocation_floor":7}"#,
    )
    .unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bundle_path.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--downgrade-to-v1-0",
        ])
        .await,
        1
    );

    // 3c. Explicit null targetRevocationFloor with NO top-level revocationFloor falls back to
    // settings.v12MigrationMeta.revocationFloor (durable floor is 7).
    let meta_only_bundle = tmp_dir.join("meta_only_bundle.json");
    std::fs::write(
        &meta_only_bundle,
        r#"{"format":"ucc-portable-bundle","schemaVersion":"1.2","targetRevocationFloor":null,"settings":{"schemaVersion":"1.2","fanControlEnabled":true,"v12MigrationMeta":{"revocationFloor":7}}}"#,
    )
    .unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            meta_only_bundle.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--downgrade-to-v1-0",
        ])
        .await,
        0
    );

    let make_jsonl_line = |schema_ver: u16,
                           tx_id: u64,
                           state: ucc_contracts::WriteState,
                           override_cksum: Option<u64>| {
        let entry = ucc_contracts::JournalEntry {
            op_id: ucc_contracts::OpId(1),
            resource: ucc_contracts::ResourceKey::new("profile:office"),
            expected_resource_rev: 0,
            baseline_value: ucc_contracts::ResourceValue::Text("office".to_string()),
            target_value: ucc_contracts::ResourceValue::Text("quiet".to_string()),
            state,
        };
        let entry_bytes = serde_json::to_vec(&entry).unwrap();
        let mut payload = Vec::with_capacity(10 + entry_bytes.len());
        payload.extend_from_slice(&schema_ver.to_le_bytes());
        payload.extend_from_slice(&tx_id.to_le_bytes());
        payload.extend_from_slice(&entry_bytes);
        let mut cksum: u64 = 0xcbf2_9ce4_8422_2325;
        for b in payload {
            cksum ^= u64::from(b);
            cksum = cksum.wrapping_mul(0x0100_0000_01b3);
        }
        serde_json::json!({
            "schema_version": schema_ver,
            "tx_id": tx_id,
            "checksum_fnv64": override_cksum.unwrap_or(cksum),
            "entry": entry,
        })
        .to_string()
    };

    // 4. Local torn tx_journal.json (unterminated JSONL tail, unresolved NotStarted record,
    // bad checksum, valid-checksum incompatible schema_version) must block downgrade (#49).
    let journal_path = tmp_dir.join("tx_journal.json");
    std::fs::write(&floor_file, r#"{"revocationFloor":5}"#).unwrap();

    // 4a. Unterminated JSONL tail (no trailing newline).
    let clean_line = make_jsonl_line(1, 1, ucc_contracts::WriteState::ConfirmedApplied, None);
    std::fs::write(&journal_path, &clean_line).unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bundle_path.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--downgrade-to-v1-0",
        ])
        .await,
        1
    );

    // 4b. Valid-checksum JSONL record with unresolved NotStarted state.
    let unresolved_line = make_jsonl_line(1, 1, ucc_contracts::WriteState::NotStarted, None);
    std::fs::write(&journal_path, format!("{unresolved_line}\n")).unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bundle_path.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--downgrade-to-v1-0",
        ])
        .await,
        1
    );

    // 4c. Bad checksum JSONL line must block downgrade.
    let bad_checksum_line =
        make_jsonl_line(1, 1, ucc_contracts::WriteState::ConfirmedApplied, Some(0));
    std::fs::write(&journal_path, format!("{bad_checksum_line}\n")).unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bundle_path.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--downgrade-to-v1-0",
        ])
        .await,
        1
    );

    // 4d. Valid-checksum JSONL line with incompatible schema_version=99 must block downgrade.
    let bad_ver_line = make_jsonl_line(99, 1, ucc_contracts::WriteState::ConfirmedApplied, None);
    std::fs::write(&journal_path, format!("{bad_ver_line}\n")).unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bundle_path.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--downgrade-to-v1-0",
        ])
        .await,
        1
    );

    // 4e. Clean resolved JSONL journal (valid FNV-1a checksum + ConfirmedApplied + trailing newline) must allow downgrade.
    std::fs::write(&journal_path, format!("{clean_line}\n")).unwrap();
    assert_eq!(
        run_cli([
            "ucc-cli",
            "--json",
            "import",
            bundle_path.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--downgrade-to-v1-0",
        ])
        .await,
        0
    );
}

#[cfg(unix)]
struct TempProfileMockBackend {
    active_profile_id: Mutex<String>,
    active_profile_calls: Mutex<Vec<String>>,
    temp_profile_calls: Mutex<Vec<String>>,
}

#[cfg(unix)]
impl TempProfileMockBackend {
    fn new(initial_active_id: &str) -> Self {
        Self {
            active_profile_id: Mutex::new(initial_active_id.to_string()),
            active_profile_calls: Mutex::new(Vec::new()),
            temp_profile_calls: Mutex::new(Vec::new()),
        }
    }
}

#[cfg(unix)]
impl UccdBackend for TempProfileMockBackend {
    fn get_active_profile_json(&self) -> String {
        let id = self.active_profile_id.lock().unwrap().clone();
        serde_json::json!({ "id": id, "name": "Active" }).to_string()
    }

    fn set_active_profile(&self, id: &str) -> bool {
        self.active_profile_calls
            .lock()
            .unwrap()
            .push(id.to_string());
        id != "unapplied"
    }

    fn set_temp_profile(&self, profile_name: &str) -> bool {
        self.temp_profile_calls
            .lock()
            .unwrap()
            .push(profile_name.to_string());
        true
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r10_1_profile_set_for_and_run_use_temp_profile_without_mutating_state_map() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(TempProfileMockBackend::new("office"));
    let bus_name = unique_service_name("r10_1_temp_profile");
    let _conn = connect_on_bus(&daemon.address, &bus_name).await;
    register_uccd_service(&_conn, Arc::clone(&backend), Arc::new(AllowAllAuthorizer))
        .await
        .expect("register mock uccd service");

    // 1. `profile set --for` activates and reverts via SetTempProfile (never SetActiveProfile).
    let out = run_cli_on_bus_timeout(
        &daemon.address,
        &bus_name,
        "10s",
        &["--json", "profile", "set", "performance", "--for", "100ms"],
    )
    .await;
    assert!(
        out.status.success(),
        "profile set --for must succeed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    assert_eq!(val["ok"].as_bool(), Some(true));
    assert_eq!(val["profileId"].as_str(), Some("performance"));
    assert_eq!(val["temporary"].as_bool(), Some(true));
    assert_eq!(val["restoredProfileId"].as_str(), Some("office"));
    assert!(
        backend.active_profile_calls.lock().unwrap().is_empty(),
        "SetActiveProfile must not be called by profile set --for"
    );
    assert_eq!(
        backend.temp_profile_calls.lock().unwrap().as_slice(),
        ["performance", ""]
    );

    // 2. Starting from active profile "unapplied" must still succeed and revert via SetTempProfile("").
    *backend.active_profile_id.lock().unwrap() = "unapplied".to_string();
    backend.temp_profile_calls.lock().unwrap().clear();
    let out_unapplied = run_cli_on_bus_timeout(
        &daemon.address,
        &bus_name,
        "10s",
        &["--json", "profile", "set", "performance", "--for", "100ms"],
    )
    .await;
    assert!(
        out_unapplied.status.success(),
        "profile set --for must succeed when initial profile is 'unapplied': stderr={}",
        String::from_utf8_lossy(&out_unapplied.stderr)
    );
    assert!(
        backend.active_profile_calls.lock().unwrap().is_empty(),
        "SetActiveProfile must not be called when initial profile is 'unapplied'"
    );
    assert_eq!(
        backend.temp_profile_calls.lock().unwrap().as_slice(),
        ["performance", ""]
    );

    // 3. `run --profile` also uses SetTempProfile + SetTempProfile("") even from "unapplied".
    #[cfg(unix)]
    {
        backend.temp_profile_calls.lock().unwrap().clear();
        let run_ok = run_cli_on_bus_timeout(
            &daemon.address,
            &bus_name,
            "10s",
            &[
                "run",
                "--profile",
                "performance",
                "--",
                "sh",
                "-c",
                "exit 0",
            ],
        )
        .await;
        assert_eq!(run_ok.status.code(), Some(0));
        assert!(
            backend.active_profile_calls.lock().unwrap().is_empty(),
            "SetActiveProfile must not be called by ucc-cli run --profile"
        );
        assert_eq!(
            backend.temp_profile_calls.lock().unwrap().as_slice(),
            ["performance", ""]
        );

        backend.temp_profile_calls.lock().unwrap().clear();
        let run_42 = run_cli_on_bus_timeout(
            &daemon.address,
            &bus_name,
            "10s",
            &[
                "run",
                "--profile",
                "performance",
                "--",
                "sh",
                "-c",
                "exit 42",
            ],
        )
        .await;
        assert_eq!(run_42.status.code(), Some(42));
        assert!(backend.active_profile_calls.lock().unwrap().is_empty());
        assert_eq!(
            backend.temp_profile_calls.lock().unwrap().as_slice(),
            ["performance", ""]
        );
    }
}

#[cfg(unix)]
struct M16LeaseMockBackend {
    actions: Mutex<Vec<ucc_contracts::ActionRequest>>,
    legacy_temp_calls: Mutex<Vec<String>>,
    expire_before_release: std::sync::atomic::AtomicBool,
}

#[cfg(unix)]
impl M16LeaseMockBackend {
    fn new() -> Self {
        Self {
            actions: Mutex::new(Vec::new()),
            legacy_temp_calls: Mutex::new(Vec::new()),
            expire_before_release: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[cfg(unix)]
impl UccdBackend for M16LeaseMockBackend {
    fn get_active_profile_json(&self) -> String {
        serde_json::json!({ "id": "office", "name": "Office" }).to_string()
    }

    fn set_temp_profile(&self, profile_name: &str) -> bool {
        self.legacy_temp_calls
            .lock()
            .unwrap()
            .push(profile_name.to_string());
        true
    }

    fn execute_action_json(
        &self,
        request_json: &str,
        _caller: &str,
        _uid: Option<u32>,
        _granted: ucc_contracts::PrivilegeLevel,
        _is_named_pipe: bool,
    ) -> String {
        let req: ucc_contracts::ActionRequest =
            serde_json::from_str(request_json).expect("valid ActionRequest JSON");
        let outcome = match &req.payload {
            ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::SetTempProfile {
                ..
            }) => ucc_contracts::ActionOutcome::Applied {
                generation: 1,
                data: serde_json::json!({ "lease_id": 77u64 }),
            },
            ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::ReleaseLease {
                lease_id,
            }) => {
                if self
                    .expire_before_release
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    ucc_contracts::ActionOutcome::Rejected(
                        ucc_contracts::ActionError::non_retryable(
                            ucc_contracts::ActionErrorCode::ValidationError,
                            format!("lease {lease_id} not found"),
                        ),
                    )
                } else {
                    ucc_contracts::ActionOutcome::Applied {
                        generation: 2,
                        data: serde_json::Value::Null,
                    }
                }
            }
            other => {
                ucc_contracts::ActionOutcome::Rejected(ucc_contracts::ActionError::non_retryable(
                    ucc_contracts::ActionErrorCode::ValidationError,
                    format!("unexpected payload: {other:?}"),
                ))
            }
        };
        self.actions.lock().unwrap().push(req);
        serde_json::to_string(&ucc_contracts::ExecuteActionResponseDto {
            contract_version: ucc_contracts::CONTRACT_VERSION,
            correlation_id: 1,
            outcome,
        })
        .unwrap()
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r6_2_profile_set_for_and_run_use_m16_session_bound_lease() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(M16LeaseMockBackend::new());
    let bus_name = unique_service_name("r6_2_m16_lease");
    let _conn = connect_on_bus(&daemon.address, &bus_name).await;
    register_uccd_service(&_conn, Arc::clone(&backend), Arc::new(AllowAllAuthorizer))
        .await
        .expect("register mock M16 uccd service");

    // 1. `profile set --for 100ms` acquires SessionBound lease with ttl_ms=100 and releases by lease_id.
    let out = run_cli_on_bus_timeout(
        &daemon.address,
        &bus_name,
        "10s",
        &["--json", "profile", "set", "performance", "--for", "100ms"],
    )
    .await;
    assert!(
        out.status.success(),
        "profile set --for via M16 must succeed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(backend.legacy_temp_calls.lock().unwrap().is_empty());
    {
        let actions = backend.actions.lock().unwrap();
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            actions[0].payload,
            ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::SetTempProfile {
                ref profile_id
            }) if profile_id == "performance"
        ));
        assert_eq!(
            actions[0].lease,
            Some(ucc_contracts::LeaseSpec {
                scope: ucc_contracts::LeaseScope::SessionBound,
                ttl_ms: Some(100),
            })
        );
        assert!(matches!(
            actions[1].payload,
            ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::ReleaseLease {
                lease_id: 77
            })
        ));
    }

    // 2. If server-side TTL already expired before ReleaseLease, `profile set --for` still succeeds.
    backend.actions.lock().unwrap().clear();
    backend
        .expire_before_release
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let out_expired = run_cli_on_bus_timeout(
        &daemon.address,
        &bus_name,
        "10s",
        &["--json", "profile", "set", "performance", "--for", "50ms"],
    )
    .await;
    assert!(
        out_expired.status.success(),
        "already-expired TTL lease must be tolerated: stderr={}",
        String::from_utf8_lossy(&out_expired.stderr)
    );

    // 3. `run --profile` acquires SessionBound lease without TTL and releases by lease_id.
    #[cfg(unix)]
    {
        backend.actions.lock().unwrap().clear();
        backend
            .expire_before_release
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let run_ok = run_cli_on_bus_timeout(
            &daemon.address,
            &bus_name,
            "10s",
            &[
                "run",
                "--profile",
                "performance",
                "--",
                "sh",
                "-c",
                "exit 0",
            ],
        )
        .await;
        assert_eq!(run_ok.status.code(), Some(0));
        assert!(backend.legacy_temp_calls.lock().unwrap().is_empty());
        let actions = backend.actions.lock().unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(
            actions[0].lease,
            Some(ucc_contracts::LeaseSpec {
                scope: ucc_contracts::LeaseScope::SessionBound,
                ttl_ms: None,
            })
        );
        assert!(matches!(
            actions[1].payload,
            ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::ReleaseLease {
                lease_id: 77
            })
        ));
    }
}

#[test]
fn r10_a2_03_profile_duration_limit_aligned_with_max_lease_ttl() {
    assert_eq!(
        ucc_cli::cli::MAX_PROFILE_DURATION_SECS,
        ucc_contracts::MAX_LEASE_TTL_MS / 1_000,
        "MAX_PROFILE_DURATION_SECS must match ucc_contracts::MAX_LEASE_TTL_MS (24h)"
    );
    assert_eq!(
        parse_duration_arg("24h").expect("24h must be accepted"),
        Duration::from_secs(86_400)
    );
    assert_eq!(
        parse_duration_arg("86400").expect("86400s must be accepted"),
        Duration::from_secs(86_400)
    );
    for over in ["24h1s", "25h", "86401", "86400001ms"] {
        let err = parse_duration_arg(over)
            .expect_err(&format!("duration '{over}' exceeding 24h must be rejected"));
        assert!(
            err.contains("exceeds maximum"),
            "unexpected error for '{over}': {err}"
        );
    }
}
