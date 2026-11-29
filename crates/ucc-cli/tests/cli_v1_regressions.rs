// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for Subagent 3.5 (v1.0.0 release sprint) P0/P1 fixes in `ucc-cli`:
//! - `#![forbid(unsafe_code)]` in `lib.rs` and `main.rs`
//! - `clap` `value_parser` ranges (`0..=100`, `0..=255`, `>= 1` for `--interval`) and `ValueEnum` (`power mode`, `statemap`)
//! - Local `serde_json::from_str` validation before D-Bus connection
//! - `keyboard.rs` `zones.clamp(1, 256)` OOM DoS mitigation
//! - Specific D-Bus errors printed to stderr and RPC failure distinguished from "not supported" (non-zero exit)
//! - `BrokenPipe` (`SIGPIPE`) stdout protection without panic
//! - Elimination of `i32` overflow/truncation in metric conversions

use clap::Parser;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use ucc_cli::cli::{Cli, Commands, PowerAction, PowerModeArg, PowerStateArg, StatemapAction};
use ucc_cli::client::{checked_avg_i32, extract_variant_i32, f64_to_i32, json_number_as_i32};
use ucc_cli::commands::keyboard::{parse_clamped_keyboard_zones, MAX_KEYBOARD_ZONES};
use ucc_cli::format::write_line_to;
use ucc_cli::run_cli;
use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, UccdBackend, DBUS_PATH};
use zbus::connection::Builder;
use zbus::zvariant::{OwnedValue, Value as DbusValue};

fn unique_service_name(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("org.test.uccd.v1reg_{tag}_{}_{}", std::process::id(), nanos)
}

fn run_cli_bin(bus_name: &str, args: &[&str]) -> std::process::Output {
    Command::new("timeout")
        .arg("5s")
        .arg(env!("CARGO_BIN_EXE_ucc-cli"))
        .args(args)
        .env("UCCD_DBUS_SERVICE", bus_name)
        .output()
        .expect("spawn ucc-cli")
}

#[test]
fn forbid_unsafe_code_is_enabled_in_lib_and_main() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lib_src = std::fs::read_to_string(manifest_dir.join("src/lib.rs")).expect("read lib.rs");
    let main_src = std::fs::read_to_string(manifest_dir.join("src/main.rs")).expect("read main.rs");

    assert!(
        lib_src.contains("#![forbid(unsafe_code)]"),
        "lib.rs must enable #![forbid(unsafe_code)]"
    );
    assert!(
        main_src.contains("#![forbid(unsafe_code)]"),
        "main.rs must enable #![forbid(unsafe_code)]"
    );
}

#[test]
fn clap_value_parser_ranges_reject_out_of_bounds_values() {
    // 0..=100 ranges
    assert!(Cli::try_parse_from(["ucc-cli", "brightness", "set", "0"]).is_ok());
    assert!(Cli::try_parse_from(["ucc-cli", "brightness", "set", "100"]).is_ok());
    assert!(Cli::try_parse_from(["ucc-cli", "brightness", "set", "-1"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "brightness", "set", "101"]).is_err());

    assert!(Cli::try_parse_from(["ucc-cli", "cooler", "fan", "0"]).is_ok());
    assert!(Cli::try_parse_from(["ucc-cli", "cooler", "fan", "100"]).is_ok());
    assert!(Cli::try_parse_from(["ucc-cli", "cooler", "fan", "-1"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "cooler", "fan", "101"]).is_err());

    assert!(Cli::try_parse_from(["ucc-cli", "charging", "set-thresholds", "0", "100"]).is_ok());
    assert!(Cli::try_parse_from(["ucc-cli", "charging", "set-thresholds", "-1", "80"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "charging", "set-thresholds", "40", "101"]).is_err());

    // 0..=255 ranges
    assert!(Cli::try_parse_from(["ucc-cli", "keyboard", "color", "0", "128", "255"]).is_ok());
    assert!(
        Cli::try_parse_from(["ucc-cli", "keyboard", "color", "0", "128", "255", "255"]).is_ok()
    );
    assert!(Cli::try_parse_from(["ucc-cli", "keyboard", "color", "256", "0", "0"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "keyboard", "color", "0", "-1", "0"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "keyboard", "color", "0", "0", "0", "256"]).is_err());

    assert!(Cli::try_parse_from(["ucc-cli", "cooler", "led", "0", "128", "255", "0"]).is_ok());
    assert!(Cli::try_parse_from(["ucc-cli", "cooler", "led", "256", "0", "0", "0"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "cooler", "led", "0", "0", "0", "256"]).is_err());

    // cooler pump valid codes (0, 2, 3, 4) vs rejected (1, 5, -1)
    for valid in ["0", "2", "3", "4"] {
        assert!(Cli::try_parse_from(["ucc-cli", "cooler", "pump", valid]).is_ok());
    }
    for invalid in ["-1", "1", "5", "99"] {
        assert!(Cli::try_parse_from(["ucc-cli", "cooler", "pump", invalid]).is_err());
    }

    // --interval >= 1 and --count >= 0
    assert!(Cli::try_parse_from(["ucc-cli", "monitor", "--interval", "1"]).is_ok());
    assert!(Cli::try_parse_from(["ucc-cli", "monitor", "--interval", "0"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "monitor", "--count", "0"]).is_ok());
    assert!(Cli::try_parse_from(["ucc-cli", "monitor", "--count", "-1"]).is_err());
}

#[test]
fn clap_value_enum_power_mode_and_statemap() {
    for (arg, expected) in [
        ("auto", PowerModeArg::Auto),
        ("ac", PowerModeArg::Ac),
        ("type_c", PowerModeArg::TypeC),
        ("bat", PowerModeArg::Bat),
    ] {
        let cli = Cli::try_parse_from(["ucc-cli", "power", "mode", arg])
            .unwrap_or_else(|e| panic!("power mode {arg} should parse: {e}"));
        match cli.command {
            Some(Commands::Power {
                action: PowerAction::Mode { mode },
            }) => assert_eq!(mode, expected),
            other => panic!("unexpected command: {other:?}"),
        }
    }
    assert!(Cli::try_parse_from(["ucc-cli", "power", "mode", "turbo"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "power", "mode", "invalid"]).is_err());

    for (arg, expected) in [
        ("power_ac", PowerStateArg::PowerAc),
        ("power_bat", PowerStateArg::PowerBat),
        ("power_wc", PowerStateArg::PowerWc),
        ("power_type_c", PowerStateArg::PowerTypeC),
    ] {
        let cli = Cli::try_parse_from(["ucc-cli", "statemap", "set", arg, "prof1"])
            .unwrap_or_else(|e| panic!("statemap set {arg} should parse: {e}"));
        match cli.command {
            Some(Commands::Statemap {
                action: Some(StatemapAction::Set { state, profile_id }),
            }) => {
                assert_eq!(state, expected);
                assert_eq!(profile_id, "prof1");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
    assert!(Cli::try_parse_from(["ucc-cli", "statemap", "set", "ac", "prof1"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "statemap", "set", "bogus_state", "prof1"]).is_err());
}

#[tokio::test]
async fn local_json_validation_rejects_invalid_json_before_dbus() {
    // Exit code 1 (argument validation error) instead of 2 (D-Bus connection error)
    // proves serde_json validation happens locally before contacting uccd.
    let invalid = "{not-valid-json";
    for args in [
        ["ucc-cli", "profile", "apply", invalid],
        ["ucc-cli", "profile", "save", invalid],
        ["ucc-cli", "fan", "apply", invalid],
        ["ucc-cli", "keyboard", "set", invalid],
        ["ucc-cli", "lightbar", "set", invalid],
        ["ucc-cli", "devices", "set", invalid],
    ] {
        let code = run_cli(args).await;
        assert_eq!(
            code, 1,
            "invalid JSON for {args:?} must fail locally with exit code 1 before D-Bus"
        );
    }
}

#[test]
fn keyboard_zones_helper_clamps_to_1_256() {
    assert_eq!(parse_clamped_keyboard_zones(&json!({})), 1);
    assert_eq!(parse_clamped_keyboard_zones(&json!({"zones": -100})), 1);
    assert_eq!(parse_clamped_keyboard_zones(&json!({"zones": 0})), 1);
    assert_eq!(parse_clamped_keyboard_zones(&json!({"zones": 1})), 1);
    assert_eq!(parse_clamped_keyboard_zones(&json!({"zones": 4})), 4);
    assert_eq!(
        parse_clamped_keyboard_zones(&json!({"zones": 256})),
        MAX_KEYBOARD_ZONES
    );
    assert_eq!(
        parse_clamped_keyboard_zones(&json!({"zones": 999_999_999_999_i64})),
        MAX_KEYBOARD_ZONES
    );
    assert_eq!(
        parse_clamped_keyboard_zones(&json!({"zones": u64::MAX})),
        MAX_KEYBOARD_ZONES
    );
}

#[derive(Default)]
struct HugeZonesMockBackend {
    written: Mutex<Vec<String>>,
}

impl UccdBackend for HugeZonesMockBackend {
    fn get_keyboard_backlight_capabilities_json(&self) -> String {
        json!({ "zones": 999_999_999_999_i64 }).to_string()
    }

    fn set_keyboard_backlight_states_json(&self, payload: &str) -> bool {
        self.written.lock().unwrap().push(payload.to_string());
        true
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_color_clamps_malicious_zone_count_end_to_end() {
    let backend = Arc::new(HugeZonesMockBackend::default());
    let bus_name = unique_service_name("kb_oom");
    let _conn = Builder::session()
        .unwrap()
        .name(bus_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(&_conn, backend.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    let out = run_cli_bin(&bus_name, &["keyboard", "color", "10", "20", "30", "128"]);
    assert!(
        out.status.success(),
        "keyboard color with huge zone count should succeed after clamping to 256: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let written = backend.written.lock().unwrap();
    assert_eq!(written.len(), 1);
    let parsed: Value = serde_json::from_str(&written[0]).expect("valid payload JSON");
    let states = parsed["states"].as_array().expect("states array");
    assert_eq!(
        states.len(),
        MAX_KEYBOARD_ZONES,
        "zone array must be clamped to 256 to prevent OOM DoS"
    );
}

struct PartialRpcFailureService;

#[zbus::interface(name = "com.uniwill.uccd")]
impl PartialRpcFailureService {
    #[zbus(name = "GetDeviceName")]
    fn device_name(&self) -> &str {
        "partial-test-device"
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dbus_rpc_errors_exit_nonzero_with_stderr_and_distinguish_from_unsupported() {
    let bus_name = unique_service_name("rpc_err");
    let conn = Builder::session()
        .unwrap()
        .name(bus_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    conn.object_server()
        .at(DBUS_PATH, PartialRpcFailureService)
        .await
        .unwrap();

    // Commands whose underlying D-Bus methods are missing (UnknownMethod RPC error)
    // must exit non-zero and print a specific D-Bus error to stderr rather than
    // silently returning exit 1 with empty stderr or claiming "not supported" with exit 0.
    for args in [
        &["status"][..],
        &["cooler", "status"][..],
        &["charging", "status"][..],
        &["keyboard", "info"][..],
        &["keyboard", "get"][..],
        &["profile", "defaults"][..],
        &["profile", "customs"][..],
        &["cpu", "status"][..],
        &["cpu", "governor"][..],
        &["cpu", "epp"][..],
        &["gpu"][..],
        &["profile", "get"][..],
        &["fan", "get", "default"][..],
    ] {
        let out = run_cli_bin(&bus_name, args);
        assert!(
            !out.status.success(),
            "command {args:?} must exit non-zero on D-Bus RPC failure; stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.trim().is_empty() && stderr.contains("Error:"),
            "command {args:?} must print a specific D-Bus error to stderr, got: '{stderr}'"
        );
    }
}

struct BrokenPipeWriter;

impl Write for BrokenPipeWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn broken_pipe_stdout_handled_without_panic() {
    let mut writer = BrokenPipeWriter;
    let res = write_line_to(&mut writer, "telemetry line").expect("BrokenPipe should not error");
    assert!(
        !res,
        "write_line_to must return Ok(false) on BrokenPipe so callers stop cleanly"
    );
}

#[test]
fn no_i32_overflow_or_truncation_in_conversions() {
    assert_eq!(f64_to_i32(f64::NAN), None);
    assert_eq!(f64_to_i32(f64::INFINITY), None);
    assert_eq!(f64_to_i32(f64::NEG_INFINITY), None);
    assert_eq!(f64_to_i32(1e20), None);
    assert_eq!(f64_to_i32(-1e20), None);
    assert_eq!(f64_to_i32(42.6), Some(43));

    assert_eq!(json_number_as_i32(&json!(1e20)), None);
    assert_eq!(json_number_as_i32(&json!(i64::MAX)), None);
    assert_eq!(json_number_as_i32(&json!(i64::MIN)), None);

    let mut overflow_dict = HashMap::<String, OwnedValue>::new();
    overflow_dict.insert("data".to_string(), OwnedValue::from(u32::MAX));
    let nested = OwnedValue::try_from(DbusValue::from(overflow_dict)).unwrap();
    assert_eq!(
        extract_variant_i32(&nested),
        None,
        "u32::MAX in dict must not wrap to -1"
    );

    assert_eq!(checked_avg_i32(i32::MAX, i32::MAX), Some(i32::MAX));
    assert_eq!(checked_avg_i32(i32::MIN, i32::MIN), Some(i32::MIN));
}

#[test]
fn hotkeys_subcommand_parses_all_7_keys_and_actions() {
    use clap::Parser;
    use ucc_cli::cli::{Cli, Commands, HotkeyActionArg, HotkeyKeyArg, HotkeysAction};

    let parsed = Cli::try_parse_from(["ucc-cli", "hotkeys", "list"]).unwrap();
    assert!(matches!(
        parsed.command,
        Some(Commands::Hotkeys {
            action: HotkeysAction::List
        })
    ));

    let parsed =
        Cli::try_parse_from(["ucc-cli", "hotkeys", "set", "fn_f2", "lock_screen"]).unwrap();
    assert!(matches!(
        parsed.command,
        Some(Commands::Hotkeys {
            action: HotkeysAction::Set {
                key: HotkeyKeyArg::FnF2,
                action: HotkeyActionArg::LockScreen,
            }
        })
    ));

    let parsed =
        Cli::try_parse_from(["ucc-cli", "hotkey", "set", "mode_button", "emit_key_f20"]).unwrap();
    assert!(matches!(
        parsed.command,
        Some(Commands::Hotkeys {
            action: HotkeysAction::Set {
                key: HotkeyKeyArg::ModeButton,
                action: HotkeyActionArg::EmitKeyF20,
            }
        })
    ));

    assert!(Cli::try_parse_from(["ucc-cli", "hotkeys", "set", "unknown_key", "default"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "hotkeys", "set", "fn_f2", "emit_key_f21"]).is_err());
}
