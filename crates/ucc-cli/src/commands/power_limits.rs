// SPDX-License-Identifier: GPL-3.0-or-later
//! Power limits command implementation.

use crate::client::{rpc_read_json, CliClient};
use crate::format::{print_json, tdp_label};
use crate::outln;
use serde_json::Value;

pub async fn run_power_limits(client: &CliClient, json_mode: bool) -> Result<(), i32> {
    let (_, val) = rpc_read_json(
        client.proxy().odm_power_limits_json(),
        "ODM power limits",
        json_mode,
    )
    .await?;

    if json_mode {
        return print_json(&val);
    }

    let entries: Vec<(usize, i64, Option<i64>, Option<i64>)> = val
        .as_array()
        .map(|arr| {
            arr.iter()
                .enumerate()
                .filter_map(|(pos, v)| {
                    if let Some(w) = v.as_i64() {
                        Some((pos, w, None, None))
                    } else if let Some(obj) = v.as_object() {
                        let cur = obj.get("current").and_then(Value::as_i64)?;
                        let idx = obj
                            .get("index")
                            .and_then(Value::as_u64)
                            .and_then(|i| usize::try_from(i).ok())
                            .unwrap_or(pos);
                        let min = obj.get("min").and_then(Value::as_i64);
                        let max = obj.get("max").and_then(Value::as_i64);
                        Some((idx, cur, min, max))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    if entries.is_empty() {
        return outln!("No ODM power limits available");
    }

    outln!("ODM Power Limits:")?;
    for (idx, current, min, max) in entries {
        match (min, max) {
            (Some(mn), Some(mx)) => {
                outln!("  {:<24} {} W ({}-{} W)", tdp_label(idx), current, mn, mx)?;
            }
            _ => {
                outln!("  {:<24} {} W", tdp_label(idx), current)?;
            }
        }
    }

    Ok(())
}
