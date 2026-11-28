//! Power limits command implementation.

use crate::client::{with_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::Value;

pub async fn run_power_limits(client: &CliClient, json_mode: bool) -> Result<(), i32> {
    let raw = with_rpc_timeout(client.proxy().odm_power_limits_json())
        .await
        .map_err(|err| {
            eprintln!("Error: Could not retrieve ODM power limits: {err}");
            1
        })?;
    let val: Value = serde_json::from_str(&raw).unwrap_or(Value::Array(vec![]));

    if json_mode {
        print_json(&val)?;
        return Ok(());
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
                        let cur = obj.get("current").and_then(|c| c.as_i64())?;
                        let idx = obj
                            .get("index")
                            .and_then(|i| i.as_u64())
                            .and_then(|i| usize::try_from(i).ok())
                            .unwrap_or(pos);
                        let min = obj.get("min").and_then(|m| m.as_i64());
                        let max = obj.get("max").and_then(|m| m.as_i64());
                        Some((idx, cur, min, max))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    if entries.is_empty() {
        outln!("No ODM power limits available")?;
        return Ok(());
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
