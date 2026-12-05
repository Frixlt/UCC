// SPDX-License-Identifier: GPL-3.0-or-later

//! Tests for Phase 3 (`M16.CLI`) commands:
//! - `ucc-cli run` (Steam `%command%` wrapper + exit-code propagation)
//! - `ucc-cli profile set --for <DURATION>`
//! - `ucc-cli export` / `ucc-cli import` (Linux & Windows 11 portable round-trip)
//! - `ucc-cli reset --safe`

use clap::Parser;
use std::time::Duration;
use ucc_cli::cli::{parse_duration_arg, Cli, Commands, ProfileAction};
use ucc_cli::run_cli;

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

#[tokio::test]
async fn ucc_cli_run_executes_wrapped_command_and_propagates_exit_code() {
    #[cfg(unix)]
    {
        let ok_code = run_cli(["ucc-cli", "run", "--", "sh", "-c", "exit 0"]).await;
        assert_eq!(ok_code, 0);

        let nonzero_code = run_cli(["ucc-cli", "run", "--", "sh", "-c", "exit 42"]).await;
        assert_eq!(nonzero_code, 42);
    }
}

#[tokio::test]
async fn ucc_cli_export_and_import_roundtrip_linux_and_windows_bundles() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "ucc-cli-v1-2-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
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
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn ucc_cli_v1_2_negative_controls_duration_import_and_reset_safe() {
    assert!(parse_duration_arg("+10s").is_err());
    assert!(parse_duration_arg("999999999999999999999999999999999999h").is_err());
    assert!(parse_duration_arg("9999999s").is_err());

    // `reset` without `--safe` must fail locally with exit code 1 (without D-Bus).
    let reset_no_safe = run_cli(["ucc-cli", "--json", "reset"]).await;
    assert_eq!(reset_no_safe, 1);

    let tmp_dir = std::env::temp_dir().join(format!(
        "ucc-cli-neg-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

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

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn issue_54_and_49_downgrade_verifies_revocation_floor_and_scoped_journal() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "ucc-cli-floor-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();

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

    // 4. Local torn tx_journal.json in the destination directory must block downgrade (#49).
    std::fs::write(&floor_file, r#"{"revocationFloor":5}"#).unwrap();
    std::fs::write(
        tmp_dir.join("tx_journal.json"),
        "{\"state\":\"in_progress\"}",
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

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
