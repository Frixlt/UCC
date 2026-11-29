// SPDX-License-Identifier: GPL-3.0-or-later
//! Keyboard command implementation.

use crate::cli::KeyboardAction;
use crate::client::{rpc_read_json, with_rpc_timeout, CliClient, LocalAssignments};
use crate::format::*;
use crate::outln;
use serde_json::{json, Value};
use std::fmt::Write as _;

/// Upper bound on keyboard zones accepted from daemon capabilities to prevent OOM DoS.
pub const MAX_KEYBOARD_ZONES: usize = 256;

/// Parse and clamp the keyboard zone count from capabilities JSON to `1..=256`.
pub fn parse_clamped_keyboard_zones(cap_val: &Value) -> usize {
    let Some(v) = cap_val.get("zones") else {
        return 1;
    };
    if let Some(z) = v.as_i64() {
        usize::try_from(z.clamp(1, MAX_KEYBOARD_ZONES as i64)).unwrap_or(1)
    } else if let Some(z) = v.as_u64() {
        usize::try_from(z.clamp(1, MAX_KEYBOARD_ZONES as u64)).unwrap_or(MAX_KEYBOARD_ZONES)
    } else {
        1
    }
}

pub async fn run_keyboard(
    client: &CliClient,
    action: &KeyboardAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        KeyboardAction::Info => {
            let (_, val) = rpc_read_json(
                client.proxy().get_keyboard_backlight_capabilities_json(),
                "keyboard backlight capabilities",
                json_mode,
            )
            .await?;

            if json_mode {
                return print_json(&val);
            }

            outln!("=== Keyboard Backlight ===")?;
            for &(key, label) in &[
                ("zones", "Zones:"),
                ("maxBrightness", "Max brightness:"),
                ("maxRed", "Max red:"),
                ("maxGreen", "Max green:"),
                ("maxBlue", "Max blue:"),
            ] {
                if let Some(n) = val.get(key).and_then(Value::as_i64) {
                    outln!("  {:<24} {}", label, n)?;
                }
            }
            if let Some(modes) = val.get("modes").and_then(Value::as_array) {
                let mut joined = String::new();
                for (i, m) in modes.iter().enumerate() {
                    if i > 0 {
                        joined.push_str(", ");
                    }
                    match m.as_i64().unwrap_or(0) {
                        0 => joined.push_str("static"),
                        1 => joined.push_str("breathe"),
                        2 => joined.push_str("colorful"),
                        3 => joined.push_str("breathe-color"),
                        other => {
                            let _ = write!(joined, "{other}");
                        }
                    }
                }
                outln!("  {:<24} {}", "Modes:", joined)?;
            }

            Ok(())
        }
        KeyboardAction::Get => {
            let (_, val) = rpc_read_json(
                client.proxy().get_keyboard_backlight_states_json(),
                "keyboard backlight state",
                json_mode,
            )
            .await?;

            if json_mode {
                return print_json(&val);
            }

            let (brightness, arr): (i64, &[Value]) = if let Some(zones) = val.as_array() {
                let first_br = zones
                    .first()
                    .and_then(|z| z.get("brightness"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                (first_br, zones.as_slice())
            } else {
                let br = val.get("brightness").and_then(Value::as_i64).unwrap_or(0);
                let zones = val
                    .get("states")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice);
                (br, zones)
            };

            outln!("=== Keyboard Backlight State ===")?;
            outln!("  {:<24} {}", "Global brightness:", brightness)?;
            outln!("  {:<24} {}", "Zones:", arr.len())?;

            if arr.is_empty() {
                return Ok(());
            }

            let first = &arr[0];
            let uniform = arr.iter().all(|z| {
                z.get("red") == first.get("red")
                    && z.get("green") == first.get("green")
                    && z.get("blue") == first.get("blue")
                    && z.get("mode") == first.get("mode")
                    && z.get("brightness") == first.get("brightness")
            });

            if uniform {
                let r = first.get("red").and_then(Value::as_i64).unwrap_or(0);
                let g = first.get("green").and_then(Value::as_i64).unwrap_or(0);
                let b = first.get("blue").and_then(Value::as_i64).unwrap_or(0);
                let zb = first.get("brightness").and_then(Value::as_i64).unwrap_or(0);
                let m = first.get("mode").and_then(Value::as_i64).unwrap_or(0);
                let mode_str = match m {
                    0 => "static",
                    1 => "breathe",
                    2 => "colorful",
                    3 => "breathe-color",
                    _ => "unknown",
                };

                outln!("  {:<24} uniform", "Pattern:")?;
                outln!("  {:<24} rgb({}, {}, {})", "Color:", r, g, b)?;
                outln!("  {:<24} {}", "Zone brightness:", zb)?;
                outln!("  {:<24} {}", "Mode:", mode_str)?;
            } else {
                outln!()?;
                outln!(
                    "  {:<6} {:<6} {:<14} {:<12}",
                    "Zone",
                    "Mode",
                    "Color",
                    "Brightness"
                )?;
                outln!(
                    "  {:<6} {:<6} {:<14} {:<12}",
                    "----",
                    "----",
                    "-----------",
                    "----------"
                )?;
                for (i, z) in arr.iter().enumerate() {
                    let r = z.get("red").and_then(Value::as_i64).unwrap_or(0);
                    let g = z.get("green").and_then(Value::as_i64).unwrap_or(0);
                    let b = z.get("blue").and_then(Value::as_i64).unwrap_or(0);
                    let zb = z.get("brightness").and_then(Value::as_i64).unwrap_or(0);
                    let m = z.get("mode").and_then(Value::as_i64).unwrap_or(0);
                    let m_str = match m {
                        0 => "static",
                        1 => "breathe",
                        2 => "color",
                        3 => "br-color",
                        _ => "?",
                    };
                    let color = format!("({r},{g},{b})");
                    outln!("  {:<6} {:<6} {:<14} {:<12}", i + 1, m_str, color, zb)?;
                }
            }

            Ok(())
        }
        KeyboardAction::Set { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            client
                .run_write_rpc(
                    client.proxy().set_keyboard_backlight_states_json(json),
                    json_mode,
                )
                .await
        }
        KeyboardAction::Color {
            r,
            g,
            b,
            brightness,
        } => {
            client.ensure_writable(json_mode)?;
            let info_raw =
                with_rpc_timeout(client.proxy().get_keyboard_backlight_capabilities_json())
                    .await
                    .map_err(|err| {
                        err_json(
                            &format!("Could not retrieve keyboard backlight capabilities: {err}"),
                            json_mode,
                            1,
                        )
                    })?;
            let cap_val =
                parse_daemon_json_mode(&info_raw, "keyboard backlight capabilities", json_mode)?;
            let zones = parse_clamped_keyboard_zones(&cap_val);
            let br = brightness.unwrap_or(128);

            let zone = json!({
                "mode": 0,
                "brightness": br,
                "red": r,
                "green": g,
                "blue": b,
            });
            let root = json!({
                "brightness": br,
                "states": vec![zone; zones],
            });
            let payload = serde_json::to_string(&root).unwrap_or_else(|_| "{}".to_string());
            client
                .run_write_rpc(
                    client.proxy().set_keyboard_backlight_states_json(&payload),
                    json_mode,
                )
                .await
        }
        KeyboardAction::Profiles => {
            let (assignments, raw_res) = tokio::join!(
                async {
                    if json_mode {
                        LocalAssignments::default()
                    } else {
                        client.load_local_assignments().await
                    }
                },
                with_rpc_timeout(client.proxy().get_custom_keyboard_profiles_json()),
            );
            let raw = raw_res.map_err(|err| {
                err_json(
                    &format!("Could not retrieve keyboard profiles: {err}"),
                    json_mode,
                    1,
                )
            })?;
            let val = parse_daemon_json_mode(&raw, "keyboard profiles", json_mode)?;

            if json_mode {
                return print_json(&val);
            }

            let arr = match val.as_array() {
                Some(a) if !a.is_empty() => a,
                _ => {
                    return outln!("No custom keyboard profiles found.");
                }
            };

            outln!("Keyboard profiles:")?;
            for v in arr {
                let id = v.get("id").and_then(Value::as_str).unwrap_or("");
                let name = v.get("name").and_then(Value::as_str).unwrap_or("");
                let tag =
                    assignment_tag(assignments.kb_states.get(id).map_or(&[][..], Vec::as_slice));
                outln!("  {:<36}  {}{}", id, name, tag)?;
            }

            Ok(())
        }
        KeyboardAction::Activate { id } => {
            client.ensure_writable(json_mode)?;
            let raw = with_rpc_timeout(client.proxy().get_custom_keyboard_profiles_json())
                .await
                .map_err(|err| {
                    err_json(
                        &format!("Could not retrieve keyboard profiles: {err}"),
                        json_mode,
                        1,
                    )
                })?;
            let val = parse_daemon_json_mode(&raw, "keyboard profiles", json_mode)?;
            if let Some(arr) = val.as_array() {
                for item in arr {
                    if item.get("id").and_then(Value::as_str) == Some(id)
                        || item.get("name").and_then(Value::as_str) == Some(id)
                    {
                        if let Some(json_content) = item.get("json").and_then(json_field_to_string)
                        {
                            return client
                                .run_write_rpc(
                                    client
                                        .proxy()
                                        .set_keyboard_backlight_states_json(&json_content),
                                    json_mode,
                                )
                                .await;
                        }
                    }
                }
            }
            Err(err_json("Keyboard profile not found", json_mode, 1))
        }
    }
}
