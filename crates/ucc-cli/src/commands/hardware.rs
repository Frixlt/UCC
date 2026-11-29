//! Hardware toggle commands (brightness, webcam, fnlock).

use crate::cli::{BrightnessAction, ToggleAction};
use crate::client::{finish_write_rpc, with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::json;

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
                    eprintln!("Error: Display brightness is not supported on this hardware");
                    return Err(1);
                }
                Err(err) => {
                    eprintln!("Error: Could not read display brightness: {err}");
                    return Err(1);
                }
            };
            if json_mode {
                outln!("{}", json!({ "brightness": b }))?;
            } else {
                outln!("{}", b)?;
            }
            Ok(())
        }
        BrightnessAction::Set { value } => {
            client.ensure_writable(json_mode)?;
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().set_display_brightness(*value)).await,
                json_mode,
            )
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
            let status = match with_rpc_timeout(client.proxy().get_webcam_sw_status()).await {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("Error: Could not read webcam status: {err}");
                    return Err(1);
                }
            };
            if json_mode {
                outln!("{}", json!({ "webcamEnabled": status }))?;
            } else {
                outln!("{}", if status { "enabled" } else { "disabled" })?;
            }
            Ok(())
        }
        ToggleAction::Set { value } => {
            client.ensure_writable(json_mode)?;
            let enable = match parse_bool_arg(value) {
                Some(b) => b,
                None => {
                    return Err(err_json("expected on/off", json_mode, 1));
                }
            };
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().set_webcam(enable)).await,
                json_mode,
            )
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
            let status = match with_rpc_timeout(client.proxy().get_fn_lock_status()).await {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("Error: Could not read Fn Lock status: {err}");
                    return Err(1);
                }
            };
            if json_mode {
                outln!("{}", json!({ "fnLock": status }))?;
            } else {
                outln!("{}", if status { "on" } else { "off" })?;
            }
            Ok(())
        }
        ToggleAction::Set { value } => {
            client.ensure_writable(json_mode)?;
            let enable = match parse_bool_arg(value) {
                Some(b) => b,
                None => {
                    return Err(err_json("expected on/off", json_mode, 1));
                }
            };
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().set_fn_lock_status(enable))
                    .await
                    .map(|()| true),
                json_mode,
            )
        }
    }
}
