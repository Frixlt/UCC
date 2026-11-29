// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware toggle commands (brightness, webcam, fnlock).

use crate::cli::{BrightnessAction, ToggleAction};
use crate::client::{with_rpc_timeout, CliClient};
use crate::format::{err_json, parse_bool_arg};
use crate::outln;
use serde_json::json;

fn parse_toggle_arg(value: &str, json_mode: bool) -> Result<bool, i32> {
    parse_bool_arg(value).ok_or_else(|| err_json("expected on/off", json_mode, 1))
}

pub async fn run_brightness(
    client: &CliClient,
    action: &BrightnessAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        BrightnessAction::Get => {
            let b = match with_rpc_timeout(client.proxy().get_display_brightness()).await {
                Ok(v) if v >= 0 => v,
                Ok(_) => {
                    return Err(err_json(
                        "Display brightness is not supported on this hardware",
                        json_mode,
                        1,
                    ));
                }
                Err(err) => {
                    return Err(err_json(
                        &format!("Could not read display brightness: {err}"),
                        json_mode,
                        1,
                    ));
                }
            };
            if json_mode {
                outln!("{}", json!({ "brightness": b }))
            } else {
                outln!("{b}")
            }
        }
        BrightnessAction::Set { value } => {
            client
                .run_write_rpc(client.proxy().set_display_brightness(*value), json_mode)
                .await
        }
    }
}

pub async fn run_webcam(
    client: &CliClient,
    action: &ToggleAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        ToggleAction::Get => {
            let status = with_rpc_timeout(client.proxy().get_webcam_sw_status())
                .await
                .map_err(|err| {
                    err_json(
                        &format!("Could not read webcam status: {err}"),
                        json_mode,
                        1,
                    )
                })?;
            if json_mode {
                outln!("{}", json!({ "webcamEnabled": status }))
            } else {
                outln!("{}", if status { "enabled" } else { "disabled" })
            }
        }
        ToggleAction::Set { value } => {
            client.ensure_writable(json_mode)?;
            let enable = parse_toggle_arg(value, json_mode)?;
            client
                .run_write_rpc(client.proxy().set_webcam(enable), json_mode)
                .await
        }
    }
}

pub async fn run_fnlock(
    client: &CliClient,
    action: &ToggleAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        ToggleAction::Get => {
            let status = with_rpc_timeout(client.proxy().get_fn_lock_status())
                .await
                .map_err(|err| {
                    err_json(
                        &format!("Could not read Fn Lock status: {err}"),
                        json_mode,
                        1,
                    )
                })?;
            if json_mode {
                outln!("{}", json!({ "fnLock": status }))
            } else {
                outln!("{}", if status { "on" } else { "off" })
            }
        }
        ToggleAction::Set { value } => {
            client.ensure_writable(json_mode)?;
            let enable = parse_toggle_arg(value, json_mode)?;
            client
                .run_write_rpc(
                    async {
                        client
                            .proxy()
                            .set_fn_lock_status(enable)
                            .await
                            .map(|()| true)
                    },
                    json_mode,
                )
                .await
        }
    }
}
