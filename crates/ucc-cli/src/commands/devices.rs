// SPDX-License-Identifier: GPL-3.0-or-later
//! Power devices command implementation.

use crate::cli::DevicesAction;
use crate::client::{run_raw_json_query, CliClient};
use crate::format::validate_json_payload_mode;

pub async fn run_devices(
    client: &CliClient,
    action: &DevicesAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        DevicesAction::Get => {
            run_raw_json_query(
                client.proxy().get_power_device_settings_json(),
                "power device settings",
                json_mode,
            )
            .await
        }
        DevicesAction::Status => {
            run_raw_json_query(
                client.proxy().get_power_device_status_json(),
                "power device status",
                json_mode,
            )
            .await
        }
        DevicesAction::Scan => {
            client
                .run_write_rpc(client.proxy().scan_power_devices(), json_mode)
                .await
        }
        DevicesAction::Set { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            client
                .run_write_rpc(
                    client.proxy().set_power_device_settings_json(json),
                    json_mode,
                )
                .await
        }
    }
}
