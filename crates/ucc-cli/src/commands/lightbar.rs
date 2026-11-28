//! Lightbar command implementation.

use crate::cli::LightbarAction;
use crate::client::{with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::Value;

pub async fn run_lightbar(
    client: &CliClient,
    action: &LightbarAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        LightbarAction::Get => {
            let raw = match with_rpc_timeout(client.proxy().get_lightbar_settings_json()).await {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("Error: Could not retrieve lightbar settings: {err}");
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
        LightbarAction::Status => {
            let raw = match with_rpc_timeout(client.proxy().get_lightbar_status_json()).await {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("Error: Could not retrieve lightbar status: {err}");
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
        LightbarAction::Set { json } => {
            validate_json_payload(json)?;
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().set_lightbar_settings_json(json)).await,
            );
            ok(res)
        }
        LightbarAction::Test => {
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().trigger_lightbar_animation(true)).await,
            );
            ok(res)
        }
        LightbarAction::Notify => {
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().trigger_lightbar_animation(false)).await,
            );
            ok(res)
        }
    }
}
