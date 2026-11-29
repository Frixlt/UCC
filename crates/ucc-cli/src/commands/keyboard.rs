//! Keyboard command implementation.

use crate::cli::KeyboardAction;
use crate::client::{finish_write_rpc, with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::{json, Value};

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
            let info_raw =
                with_rpc_timeout(client.proxy().get_keyboard_backlight_capabilities_json())
                    .await
                    .map_err(|err| {
                        eprintln!(
                            "Error: Could not retrieve keyboard backlight capabilities: {err}"
                        );
                        1
                    })?;
            let val = parse_daemon_json(&info_raw, "keyboard backlight capabilities")?;

            if json_mode {
                print_json(&val)?;
                return Ok(());
            }

            outln!("=== Keyboard Backlight ===")?;
            if let Some(z) = val.get("zones").and_then(|v| v.as_i64()) {
                outln!("  {:<24} {}", "Zones:", z)?;
            }
            if let Some(mb) = val.get("maxBrightness").and_then(|v| v.as_i64()) {
                outln!("  {:<24} {}", "Max brightness:", mb)?;
            }
            if let Some(mr) = val.get("maxRed").and_then(|v| v.as_i64()) {
                outln!("  {:<24} {}", "Max red:", mr)?;
            }
            if let Some(mg) = val.get("maxGreen").and_then(|v| v.as_i64()) {
                outln!("  {:<24} {}", "Max green:", mg)?;
            }
            if let Some(mbl) = val.get("maxBlue").and_then(|v| v.as_i64()) {
                outln!("  {:<24} {}", "Max blue:", mbl)?;
            }
            if let Some(modes) = val.get("modes").and_then(|v| v.as_array()) {
                let mstrs: Vec<String> = modes
                    .iter()
                    .map(|m| match m.as_i64().unwrap_or(0) {
                        0 => "static".to_string(),
                        1 => "breathe".to_string(),
                        2 => "colorful".to_string(),
                        3 => "breathe-color".to_string(),
                        other => other.to_string(),
                    })
                    .collect();
                outln!("  {:<24} {}", "Modes:", mstrs.join(", "))?;
            }

            Ok(())
        }
        KeyboardAction::Get => {
            let states_raw = with_rpc_timeout(client.proxy().get_keyboard_backlight_states_json())
                .await
                .map_err(|err| {
                    eprintln!("Error: Could not retrieve keyboard backlight state: {err}");
                    1
                })?;
            let val = parse_daemon_json(&states_raw, "keyboard backlight state")?;

            if json_mode {
                print_json(&val)?;
                return Ok(());
            }

            let (brightness, arr) = if let Some(zones) = val.as_array() {
                let first_br = zones
                    .first()
                    .and_then(|z| z.get("brightness"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                (first_br, zones.clone())
            } else {
                let br = val.get("brightness").and_then(|v| v.as_i64()).unwrap_or(0);
                let zones = val
                    .get("states")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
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
                let r = first.get("red").and_then(|v| v.as_i64()).unwrap_or(0);
                let g = first.get("green").and_then(|v| v.as_i64()).unwrap_or(0);
                let b = first.get("blue").and_then(|v| v.as_i64()).unwrap_or(0);
                let zb = first
                    .get("brightness")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let m = first.get("mode").and_then(|v| v.as_i64()).unwrap_or(0);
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
                    let r = z.get("red").and_then(|v| v.as_i64()).unwrap_or(0);
                    let g = z.get("green").and_then(|v| v.as_i64()).unwrap_or(0);
                    let b = z.get("blue").and_then(|v| v.as_i64()).unwrap_or(0);
                    let zb = z.get("brightness").and_then(|v| v.as_i64()).unwrap_or(0);
                    let m = z.get("mode").and_then(|v| v.as_i64()).unwrap_or(0);
                    let m_str = match m {
                        0 => "static",
                        1 => "breathe",
                        2 => "color",
                        3 => "br-color",
                        _ => "?",
                    };
                    let color = format!("({},{},{})", r, g, b);
                    outln!("  {:<6} {:<6} {:<14} {:<12}", i + 1, m_str, color, zb)?;
                }
            }

            Ok(())
        }
        KeyboardAction::Set { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().set_keyboard_backlight_states_json(json))
                    .await,
                json_mode,
            )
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

            let mut states = Vec::with_capacity(zones);
            for _ in 0..zones {
                states.push(json!({
                    "mode": 0,
                    "brightness": br,
                    "red": r,
                    "green": g,
                    "blue": b,
                }));
            }
            let root = json!({
                "brightness": br,
                "states": states,
            });
            let payload = serde_json::to_string(&root).unwrap_or_else(|_| "{}".to_string());
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().set_keyboard_backlight_states_json(&payload))
                    .await,
                json_mode,
            )
        }
        KeyboardAction::Profiles => {
            let assignments = client.load_local_assignments().await;
            let raw = with_rpc_timeout(client.proxy().get_custom_keyboard_profiles_json())
                .await
                .map_err(|err| {
                    eprintln!("Error: Could not retrieve keyboard profiles: {err}");
                    1
                })?;
            let val = parse_daemon_json(&raw, "keyboard profiles")?;

            if json_mode {
                print_json(&val)?;
                return Ok(());
            }

            let arr = match val.as_array() {
                Some(a) if !a.is_empty() => a,
                _ => {
                    outln!("No custom keyboard profiles found.")?;
                    return Ok(());
                }
            };

            outln!("Keyboard profiles:")?;
            for v in arr {
                let id = v.get("id").and_then(|s| s.as_str()).unwrap_or("");
                let name = v.get("name").and_then(|s| s.as_str()).unwrap_or("");
                let tag = assignment_tag(
                    assignments
                        .kb_states
                        .get(id)
                        .map(|v| v.as_slice())
                        .unwrap_or(&[]),
                );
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
                    if item.get("id").and_then(|s| s.as_str()) == Some(id)
                        || item.get("name").and_then(|s| s.as_str()) == Some(id)
                    {
                        if let Some(json_field) = item.get("json") {
                            let payload = match json_field {
                                Value::String(s) => Some(s.clone()),
                                Value::Object(_) | Value::Array(_) => {
                                    serde_json::to_string(json_field).ok()
                                }
                                _ => None,
                            };
                            if let Some(json_content) = payload {
                                return finish_write_rpc(
                                    with_write_rpc_timeout(
                                        client
                                            .proxy()
                                            .set_keyboard_backlight_states_json(&json_content),
                                    )
                                    .await,
                                    json_mode,
                                );
                            }
                        }
                    }
                }
            }
            Err(err_json("Keyboard profile not found", json_mode, 1))
        }
    }
}
