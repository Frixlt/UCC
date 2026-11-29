//! Hardware hotkey remapping command implementation (`ucc-cli hotkeys`).

use crate::cli::HotkeysAction;
use crate::client::{unwrap_write_rpc, with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::Value;

const HOTKEY_ORDER: &[(&str, &str)] = &[
    ("mode_button", "Performance Mode (0x00B0)"),
    ("fn_f2", "Fn+F2 (Win-Lock)"),
    ("fn_f4", "Fn+F4 (0x00A4)"),
    ("fn_f6", "Fn+F6 (Kbd Brightness -)"),
    ("fn_f7", "Fn+F7 (Kbd Brightness +)"),
    ("camera", "Camera (Sc / 0x00CF)"),
    ("fan_boost", "Fan Boost (0x00A7)"),
];

pub async fn run_hotkeys(
    client: &CliClient,
    action: &HotkeysAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        HotkeysAction::List => {
            let raw = match with_rpc_timeout(
                client
                    .proxy()
                    .inner()
                    .call::<_, _, String>("GetHotkeyActionsJSON", &()),
            )
            .await
            {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("Error: Could not retrieve hotkey actions: {err}");
                    return Err(1);
                }
            };
            let val: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("Error: Invalid hotkey actions JSON from daemon: {err}");
                    return Err(1);
                }
            };
            if json_mode {
                print_json(&val)?;
            } else {
                outln!("Hardware Hotkeys:")?;
                if let Some(map) = val.as_object() {
                    for &(key, desc) in HOTKEY_ORDER {
                        if let Some(act) = map.get(key).and_then(|v| v.as_str()) {
                            outln!("  {:<12} {:<20} ({})", key, act, desc)?;
                        }
                    }
                    for (k, v) in map {
                        if !HOTKEY_ORDER.iter().any(|&(known, _)| known == k) {
                            if let Some(act) = v.as_str() {
                                outln!("  {:<12} {}", k, act)?;
                            }
                        }
                    }
                } else {
                    outln!("{}", raw)?;
                }
            }
            Ok(())
        }
        HotkeysAction::Set { key, action } => {
            let key_str = key.as_str();
            let action_str = action.as_str();
            if action_str == "firmware" && key_str != "mode_button" {
                eprintln!(
                    "Error: Action 'firmware' is only valid for 'mode_button' (use 'default' for '{key_str}')."
                );
                return Err(1);
            }
            let res = unwrap_write_rpc(
                with_write_rpc_timeout(
                    client
                        .proxy()
                        .inner()
                        .call::<_, _, bool>("SetHotkeyAction", &(key_str, action_str)),
                )
                .await,
            );
            ok(res)
        }
    }
}
