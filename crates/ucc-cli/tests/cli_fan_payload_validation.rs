// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for V2-P2-17 in `ucc-cli`:
//! - `FanAction::Set` uses `is_empty_fan_profile_payload()` consistently with `FanAction::Get`.

#[cfg(unix)]
mod common;

#[cfg(unix)]
use common::{connect_on_bus, run_cli_on_bus_timeout, unique_service_name, PrivateDbusDaemon};
use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
use ucc_cli::commands::fan::is_empty_fan_profile_payload;
#[cfg(unix)]
use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, UccdBackend};

#[test]
fn v2_p2_17_is_empty_fan_profile_payload_detects_empty_and_whitespace_objects() {
    assert!(is_empty_fan_profile_payload(None));
    assert!(is_empty_fan_profile_payload(Some("")));
    assert!(is_empty_fan_profile_payload(Some("   \n\t ")));
    assert!(is_empty_fan_profile_payload(Some("{}")));
    assert!(is_empty_fan_profile_payload(Some(" { } \n")));
    assert!(!is_empty_fan_profile_payload(Some(
        r#"{"tableCPU":[{"temp":50,"speed":40}]}"#
    )));
    assert!(!is_empty_fan_profile_payload(Some(
        r#"{"cpu":[{"temp":50,"speed":40}]}"#
    )));
}

#[test]
fn v2_p2_17_fan_set_uses_is_empty_fan_profile_payload() {
    let fan_src =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/fan.rs"))
            .expect("read src/commands/fan.rs");
    let set_start = fan_src
        .find("FanAction::Set { id } =>")
        .expect("FanAction::Set must exist");
    let apply_start = fan_src
        .find("FanAction::Apply { json } =>")
        .expect("FanAction::Apply must exist");
    let set_body = &fan_src[set_start..apply_start];

    assert!(
        !set_body.contains("found_json.as_deref() == Some(\"{}\")"),
        "V2-P2-17: FanAction::Set must not compare raw Some(\"{{}}\") directly"
    );
    assert!(
        set_body.contains("parse_fan_profile_value("),
        "V2-P2-17: FanAction::Set must validate empty/whitespace JSON objects via parse_fan_profile_value"
    );
    assert!(
        set_body.contains("dst.is_empty()"),
        "V2-P2-17: FanAction::Set must reject empty curve table maps before applying"
    );
}

#[cfg(unix)]
#[derive(Default)]
struct FanPayloadMockBackend {
    applied: Mutex<Vec<String>>,
}

#[cfg(unix)]
impl UccdBackend for FanPayloadMockBackend {
    fn get_fan_profile(&self, name: &str) -> String {
        match name {
            "empty-str" => String::new(),
            "empty-obj" => "{}".to_string(),
            "ws-obj" => " { } \n".to_string(),
            "empty-curve" => r#"{"tableCPU":[]}"#.to_string(),
            "valid" => r#"{"tableCPU":[{"temp":50,"speed":55}]}"#.to_string(),
            _ => "{}".to_string(),
        }
    }

    fn get_custom_fan_profiles_json(&self) -> String {
        "[]".to_string()
    }

    fn apply_fan_profiles(&self, fan_profiles_json: &str) -> bool {
        self.applied
            .lock()
            .unwrap()
            .push(fan_profiles_json.to_string());
        true
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r5_5_fan_set_behavioral_rejects_empty_and_empty_curve_profiles() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(FanPayloadMockBackend::default());
    let bus_name = unique_service_name("r5_5_fan_payload");
    let _conn = connect_on_bus(&daemon.address, &bus_name).await;
    register_uccd_service(&_conn, Arc::clone(&backend), Arc::new(AllowAllAuthorizer))
        .await
        .expect("register mock uccd service");

    for bad_profile in ["empty-str", "empty-obj", "ws-obj", "empty-curve"] {
        let out = run_cli_on_bus_timeout(
            &daemon.address,
            &bus_name,
            "10s",
            &["fan", "set", bad_profile],
        )
        .await;
        assert_eq!(
            out.status.code(),
            Some(1),
            "fan set {bad_profile} must fail with exit code 1: {out:?}"
        );
    }
    assert!(
        backend.applied.lock().unwrap().is_empty(),
        "ApplyFanProfiles must never be called for empty or empty-curve profiles"
    );

    let ok =
        run_cli_on_bus_timeout(&daemon.address, &bus_name, "10s", &["fan", "set", "valid"]).await;
    assert!(
        ok.status.success(),
        "fan set valid must succeed: stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let applied = backend.applied.lock().unwrap();
    assert_eq!(applied.len(), 1);
    let parsed: serde_json::Value =
        serde_json::from_str(&applied[0]).expect("applied payload must be valid JSON");
    assert_eq!(parsed["cpu"].as_array().map(Vec::len), Some(1));
}
