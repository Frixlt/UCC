// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware hotkey remapping command implementation (`ucc-cli hotkeys`).

use crate::cli::{HotkeyActionArg, HotkeyKeyArg, HotkeysAction};
use crate::client::{rpc_read_json, CliClient};
use crate::format::{err_json, print_json};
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
            let (raw, val) = rpc_read_json(
                client.proxy().get_hotkey_actions_json(),
                "hotkey actions",
                json_mode,
            )
            .await?;
            if json_mode {
                return print_json(&val);
            }
            outln!("Hardware Hotkeys:")?;
            if let Some(map) = val.as_object() {
                for &(key, desc) in HOTKEY_ORDER {
                    if let Some(act) = map.get(key).and_then(Value::as_str) {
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
                outln!("{raw}")?;
            }
            Ok(())
        }
        HotkeysAction::Set { key, action } => {
            client.ensure_writable(json_mode)?;
            if *action == HotkeyActionArg::Firmware && *key != HotkeyKeyArg::ModeButton {
                return Err(err_json(
                    &format!(
                        "Action 'firmware' is only valid for 'mode_button' (use 'default' for '{}').",
                        key.as_str()
                    ),
                    json_mode,
                    1,
                ));
            }
            client
                .run_write_rpc(
                    client
                        .proxy()
                        .set_hotkey_action(key.as_str(), action.as_str()),
                    json_mode,
                )
                .await
        }
    }
}
