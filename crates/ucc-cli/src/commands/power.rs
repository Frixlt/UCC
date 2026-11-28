//! Power command implementation.

use crate::cli::PowerAction;
use crate::client::{with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::Value;

pub async fn run_power(
    client: &CliClient,
    action: &PowerAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        PowerAction::Status => {
            let raw = match with_rpc_timeout(client.proxy().get_power_policy_json()).await {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("Error: Could not retrieve power policy: {err}");
                    return Err(1);
                }
            };
            if json_mode {
                let val: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                print_json(&val)?;
            } else {
                outln!("{}", raw)?;
            }
            Ok(())
        }
        PowerAction::Mode { mode } => {
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().set_manual_power_mode(mode.as_str())).await,
            );
            ok(res)
        }
    }
}
