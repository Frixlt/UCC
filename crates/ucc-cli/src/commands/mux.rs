// SPDX-License-Identifier: GPL-3.0-or-later
//! Display MUX command (`ucc-cli mux`).

use crate::client::{run_raw_json_query, CliClient};
use crate::format::err_json;
use clap::Subcommand;

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum MuxAction {
    /// Show current MUX state JSON (`GetMuxStateJSON`)
    Status,

    /// Set MUX boot mode (`dynamic`, `dgpu_only`, `igpu_only`, `mshybrid`)
    Set {
        /// Target MUX boot mode
        #[arg(value_parser = parse_mux_mode)]
        mode: String,
    },
}

fn parse_mux_mode(raw: &str) -> Result<String, String> {
    if ucc_dbus::is_valid_mux_boot_mode(raw) {
        Ok(raw.trim().to_ascii_lowercase())
    } else {
        Err(format!(
            "invalid MUX boot mode '{raw}' (allowed: dynamic, dgpu_only, igpu_only, mshybrid)"
        ))
    }
}

pub fn is_write_action(action: &MuxAction) -> bool {
    matches!(action, MuxAction::Set { .. })
}

pub async fn run_mux(client: &CliClient, action: &MuxAction, json_mode: bool) -> Result<(), i32> {
    match action {
        MuxAction::Status => {
            run_raw_json_query(client.proxy().get_mux_state_json(), "MUX state", json_mode).await
        }
        MuxAction::Set { mode } => {
            if !ucc_dbus::is_valid_mux_boot_mode(mode) {
                return Err(err_json(
                    &format!(
                        "invalid MUX boot mode '{mode}' (allowed: dynamic, dgpu_only, igpu_only, mshybrid)"
                    ),
                    json_mode,
                    1,
                ));
            }
            client
                .run_write_rpc(client.proxy().set_mux_boot_mode(mode), json_mode)
                .await
        }
    }
}
