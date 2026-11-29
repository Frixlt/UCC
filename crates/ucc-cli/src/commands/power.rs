// SPDX-License-Identifier: GPL-3.0-or-later
//! Power command implementation.

use crate::cli::PowerAction;
use crate::client::{run_raw_json_query, CliClient};

pub async fn run_power(
    client: &CliClient,
    action: &PowerAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        PowerAction::Status => {
            run_raw_json_query(
                client.proxy().get_power_policy_json(),
                "power policy",
                json_mode,
            )
            .await
        }
        PowerAction::Mode { mode } => {
            client
                .run_write_rpc(
                    client.proxy().set_manual_power_mode(mode.as_str()),
                    json_mode,
                )
                .await
        }
    }
}
