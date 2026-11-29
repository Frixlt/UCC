//! Power command implementation.

use crate::cli::PowerAction;
use crate::client::{with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;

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
            let val = parse_daemon_json(&raw, "power policy")?;
            if json_mode {
                print_json(&val)?;
            } else {
                outln!("{}", raw)?;
            }
            Ok(())
        }
        PowerAction::Mode { mode } => {
            client.ensure_writable(json_mode)?;
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().set_manual_power_mode(mode.as_str())).await,
            );
            ok_json(res, json_mode)
        }
    }
}
