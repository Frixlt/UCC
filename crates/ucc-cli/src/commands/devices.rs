//! Power devices command implementation.

use crate::cli::DevicesAction;
use crate::client::{with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;

pub async fn run_devices(
    client: &CliClient,
    action: &DevicesAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        DevicesAction::Get => {
            let raw = match with_rpc_timeout(client.proxy().get_power_device_settings_json()).await
            {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("Error: Could not retrieve power device settings: {err}");
                    return Err(1);
                }
            };
            let val = parse_daemon_json(&raw, "power device settings")?;
            if json_mode {
                print_json(&val)?;
            } else {
                outln!("{}", raw)?;
            }
            Ok(())
        }
        DevicesAction::Status => {
            let raw = match with_rpc_timeout(client.proxy().get_power_device_status_json()).await {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("Error: Could not retrieve power device status: {err}");
                    return Err(1);
                }
            };
            let val = parse_daemon_json(&raw, "power device status")?;
            if json_mode {
                print_json(&val)?;
            } else {
                outln!("{}", raw)?;
            }
            Ok(())
        }
        DevicesAction::Scan => {
            client.ensure_writable(json_mode)?;
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().scan_power_devices()).await,
            );
            ok_json(res, json_mode)
        }
        DevicesAction::Set { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload(json)?;
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().set_power_device_settings_json(json)).await,
            );
            ok_json(res, json_mode)
        }
    }
}
