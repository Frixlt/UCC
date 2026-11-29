//! Lightbar command implementation.

use crate::cli::LightbarAction;
use crate::client::{with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;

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
            let val = parse_daemon_json(&raw, "lightbar settings")?;
            if json_mode {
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
            let val = parse_daemon_json(&raw, "lightbar status")?;
            if json_mode {
                print_json(&val)?;
            } else {
                outln!("{}", raw)?;
            }
            Ok(())
        }
        LightbarAction::Set { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload(json)?;
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().set_lightbar_settings_json(json)).await,
            );
            ok_json(res, json_mode)
        }
        LightbarAction::Test => {
            client.ensure_writable(json_mode)?;
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().trigger_lightbar_animation(true)).await,
            );
            ok_json(res, json_mode)
        }
        LightbarAction::Notify => {
            client.ensure_writable(json_mode)?;
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().trigger_lightbar_animation(false)).await,
            );
            ok_json(res, json_mode)
        }
    }
}
