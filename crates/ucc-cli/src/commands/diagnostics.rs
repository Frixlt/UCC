// SPDX-License-Identifier: GPL-3.0-or-later
//! Combined diagnostics command (`ucc-cli diagnostics`).

use crate::client::{rpc_read_json, CliClient};
use crate::format::print_json;
use crate::outln;
use serde_json::{json, Value};

pub async fn run_diagnostics(client: &CliClient, json_mode: bool) -> Result<(), i32> {
    let (diag_raw, diag_val) = rpc_read_json(
        client.proxy().get_diagnostics_json(),
        "diagnostics",
        json_mode,
    )
    .await?;

    #[cfg(not(windows))]
    let (ec_raw, ec_val, had_ec_error): (String, Value, bool) = {
        let ec = crate::commands::ec::build_ec_ext_client(client, json_mode).await?;
        match crate::client::with_rpc_timeout(ec.get_ec_diagnostics_json()).await {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(val) => (raw, val, false),
                Err(err) => {
                    let msg = format!("Invalid EC diagnostics JSON from daemon: {err}");
                    (msg.clone(), json!({ "error": msg }), true)
                }
            },
            Err(err) => {
                let msg = err.to_string();
                (msg.clone(), json!({ "error": msg }), true)
            }
        }
    };

    #[cfg(windows)]
    let (ec_raw, ec_val, had_ec_error): (String, Value, bool) = (
        "unsupported on Windows".to_string(),
        json!({ "error": "unsupported on Windows" }),
        false,
    );

    if json_mode {
        print_json(&json!({
            "diagnostics": diag_val,
            "ec_diagnostics": ec_val,
        }))?;
        return if had_ec_error { Err(1) } else { Ok(()) };
    }

    outln!("=== Diagnostics ===")?;
    outln!("{diag_raw}")?;
    outln!("=== EC Diagnostics ===")?;
    outln!("{ec_raw}")?;
    if had_ec_error {
        Err(1)
    } else {
        Ok(())
    }
}
