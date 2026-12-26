// SPDX-License-Identifier: GPL-3.0-or-later
//! Combined diagnostics command (`ucc-cli diagnostics`).

#[cfg(any(not(windows), test))]
use crate::client::classify_rpc_error;
use crate::client::{rpc_read_json, CliClient};
use crate::format::{print_json, write_stderr_line};
use crate::outln;
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq)]
struct EcDiagnosticsOutcome {
    raw: String,
    value: Value,
    error: Option<(i32, String)>,
}

#[cfg(any(not(windows), test))]
fn ec_error_outcome(code: i32, msg: String) -> EcDiagnosticsOutcome {
    EcDiagnosticsOutcome {
        raw: msg.clone(),
        value: json!({
            "ok": false,
            "error": msg,
        }),
        error: Some((code, msg)),
    }
}

#[cfg(any(not(windows), test))]
fn classify_ec_diagnostics_rpc(res: zbus::Result<String>, context: &str) -> EcDiagnosticsOutcome {
    match res {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(value) => EcDiagnosticsOutcome {
                raw,
                value,
                error: None,
            },
            Err(err) => {
                let msg = format!("Invalid EC diagnostics JSON from daemon: {err}");
                ec_error_outcome(1, msg)
            }
        },
        Err(err) => {
            let (code, msg) = classify_rpc_error(&err, context);
            ec_error_outcome(code, msg)
        }
    }
}

fn build_diagnostics_json_payload(diag_val: Value, ec: &EcDiagnosticsOutcome) -> Value {
    if let Some((_, ref err_msg)) = ec.error {
        json!({
            "ok": false,
            "error": err_msg,
            "diagnostics": diag_val,
            "ec_diagnostics": ec.value,
        })
    } else {
        json!({
            "diagnostics": diag_val,
            "ec_diagnostics": ec.value,
        })
    }
}

pub async fn run_diagnostics(client: &CliClient, json_mode: bool) -> Result<(), i32> {
    let (diag_raw, diag_val) = rpc_read_json(
        client.proxy().get_diagnostics_json(),
        "diagnostics",
        json_mode,
    )
    .await?;

    #[cfg(not(windows))]
    let ec = match crate::commands::ec::try_build_ec_ext_client(client).await {
        Ok(ec_client) => classify_ec_diagnostics_rpc(
            crate::client::with_rpc_timeout(ec_client.get_ec_diagnostics_json()).await,
            "Could not retrieve EC diagnostics",
        ),
        Err(err) => {
            let (code, msg) = classify_rpc_error(&err, "Could not create EC extension client");
            ec_error_outcome(code, msg)
        }
    };

    #[cfg(windows)]
    let ec = EcDiagnosticsOutcome {
        raw: "unsupported on Windows".to_string(),
        value: json!({ "ok": false, "error": "unsupported on Windows" }),
        error: None,
    };

    if json_mode {
        print_json(&build_diagnostics_json_payload(diag_val, &ec))?;
        if let Some((code, ref err_msg)) = ec.error {
            write_stderr_line(&format!("Error: {err_msg}"));
            return Err(code);
        }
        return Ok(());
    }

    outln!("=== Diagnostics ===")?;
    outln!("{diag_raw}")?;
    outln!("=== EC Diagnostics ===")?;
    outln!("{}", ec.raw)?;
    if let Some((code, _)) = ec.error {
        Err(code)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::names::OwnedErrorName;

    fn make_method_error(name: &str, detail: &str) -> zbus::Error {
        let msg = zbus::Message::method_call("/com/uniwill/uccd", "GetEcDiagnosticsJSON")
            .unwrap()
            .build(&())
            .unwrap();
        zbus::Error::MethodError(
            OwnedErrorName::try_from(name).unwrap(),
            Some(detail.to_string()),
            msg,
        )
    }

    #[test]
    fn ec_diagnostics_transport_error_maps_to_exit_2_and_standard_envelope() {
        let err = zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "bus disconnected",
        )));
        let outcome = classify_ec_diagnostics_rpc(Err(err), "Could not retrieve EC diagnostics");
        let (code, msg) = outcome.error.clone().expect("expected error");
        assert_eq!(code, 2);
        assert!(msg.contains("bus disconnected"));
        assert_eq!(outcome.value["ok"], json!(false));
        assert_eq!(outcome.value["error"], json!(msg));

        let payload = build_diagnostics_json_payload(json!({ "daemon": "ok" }), &outcome);
        assert_eq!(payload["ok"], json!(false));
        assert_eq!(payload["error"], json!(msg));
        assert_eq!(payload["diagnostics"]["daemon"], json!("ok"));
        assert_eq!(payload["ec_diagnostics"]["ok"], json!(false));
    }

    #[test]
    fn ec_diagnostics_access_denied_maps_to_exit_1() {
        let err = make_method_error("org.freedesktop.DBus.Error.AccessDenied", "polkit denied");
        let outcome = classify_ec_diagnostics_rpc(Err(err), "Could not retrieve EC diagnostics");
        let (code, msg) = outcome.error.expect("expected error");
        assert_eq!(code, 1);
        assert!(msg.contains("Permission denied"));
        assert_eq!(outcome.value["ok"], json!(false));
    }

    #[test]
    fn ec_diagnostics_invalid_json_maps_to_exit_1() {
        let outcome = classify_ec_diagnostics_rpc(
            Ok("{not-json".to_string()),
            "Could not retrieve EC diagnostics",
        );
        let (code, msg) = outcome.error.expect("expected error");
        assert_eq!(code, 1);
        assert!(msg.contains("Invalid EC diagnostics JSON"));
        assert_eq!(outcome.value["ok"], json!(false));
    }

    #[test]
    fn ec_diagnostics_build_failure_preserves_main_diagnostics_and_exit_code() {
        let err = make_method_error("org.freedesktop.DBus.Error.ServiceUnknown", "no owner");
        let (code, msg) = classify_rpc_error(&err, "Could not create EC extension client");
        let outcome = ec_error_outcome(code, msg.clone());
        assert_eq!(code, 2);
        let payload = build_diagnostics_json_payload(json!({ "version": "1.3" }), &outcome);
        assert_eq!(payload["ok"], json!(false));
        assert_eq!(payload["error"], json!(msg));
        assert_eq!(payload["diagnostics"]["version"], json!("1.3"));
        assert_eq!(payload["ec_diagnostics"]["ok"], json!(false));
        assert_eq!(payload["ec_diagnostics"]["error"], json!(msg));
    }

    #[test]
    fn ec_diagnostics_success_omits_top_level_error_fields() {
        let outcome = classify_ec_diagnostics_rpc(
            Ok(r#"{"ec":"healthy"}"#.to_string()),
            "Could not retrieve EC diagnostics",
        );
        assert!(outcome.error.is_none());
        let payload = build_diagnostics_json_payload(json!({ "version": "1.3" }), &outcome);
        assert!(payload.get("ok").is_none());
        assert!(payload.get("error").is_none());
        assert_eq!(payload["diagnostics"]["version"], json!("1.3"));
        assert_eq!(payload["ec_diagnostics"]["ec"], json!("healthy"));
    }
}
