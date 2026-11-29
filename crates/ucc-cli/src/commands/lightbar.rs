// SPDX-License-Identifier: GPL-3.0-or-later
//! Lightbar command implementation.

use crate::cli::LightbarAction;
use crate::client::{run_raw_json_query, CliClient};
use crate::format::validate_json_payload_mode;

pub async fn run_lightbar(
    client: &CliClient,
    action: &LightbarAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        LightbarAction::Get => {
            run_raw_json_query(
                client.proxy().get_lightbar_settings_json(),
                "lightbar settings",
                json_mode,
            )
            .await
        }
        LightbarAction::Status => {
            run_raw_json_query(
                client.proxy().get_lightbar_status_json(),
                "lightbar status",
                json_mode,
            )
            .await
        }
        LightbarAction::Set { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            client
                .run_write_rpc(client.proxy().set_lightbar_settings_json(json), json_mode)
                .await
        }
        LightbarAction::Test => {
            client
                .run_write_rpc(client.proxy().trigger_lightbar_animation(true), json_mode)
                .await
        }
        LightbarAction::Notify => {
            client
                .run_write_rpc(client.proxy().trigger_lightbar_animation(false), json_mode)
                .await
        }
    }
}
