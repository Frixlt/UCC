// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure CPU load and L2 topology JSON helpers (zero direct `/proc` or `/sys` access).
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub struct CpuStatSnapshot {
    pub total: Option<(u64, u64)>,
    pub cores: BTreeMap<usize, (u64, u64)>,
}

#[cfg(test)]
pub fn parse_proc_stat(text: &str) -> CpuStatSnapshot {
    let mut total = None;
    let mut cores = BTreeMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(tag) = parts.next() else {
            continue;
        };
        if !tag.starts_with("cpu") {
            continue;
        }
        let nums: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
        if nums.len() < 4 {
            continue;
        }
        let sum: u64 = nums.iter().copied().sum();
        let idle = nums[3].saturating_add(nums.get(4).copied().unwrap_or(0));
        let busy = sum.saturating_sub(idle);
        let suffix = &tag[3..];
        if suffix.is_empty() {
            total = Some((busy, sum));
        } else if let Ok(id) = suffix.parse::<usize>() {
            cores.insert(id, (busy, sum));
        }
    }
    CpuStatSnapshot { total, cores }
}

#[cfg(test)]
pub fn cpu_load_percent(prev: Option<(u64, u64)>, cur: (u64, u64)) -> i32 {
    let pct = match prev {
        Some((pb, pt)) if cur.1 > pt => {
            let db = cur.0.saturating_sub(pb);
            let dt = cur.1 - pt;
            ((db * 100 + dt / 2) / dt).min(100)
        }
        Some(_) => 0,
        None if cur.1 > 0 => ((cur.0 * 100 + cur.1 / 2) / cur.1).min(100),
        None => 0,
    };
    pct as i32
}

#[cfg(test)]
pub fn compute_cpu_load_json(
    prev: Option<&CpuStatSnapshot>,
    text: &str,
    now_ms: i64,
) -> (CpuStatSnapshot, Value) {
    let snap = parse_proc_stat(text);
    let prev_total = prev.and_then(|s| s.total);
    let mut core_map = serde_json::Map::new();
    let mut sum_pct = 0i64;
    let mut cnt = 0i64;
    for (&id, &cur) in &snap.cores {
        let prev_core = prev.and_then(|s| s.cores.get(&id).copied());
        let pct = cpu_load_percent(prev_core, cur);
        sum_pct += i64::from(pct);
        cnt += 1;
        core_map.insert(id.to_string(), json!(pct));
    }
    let avg = match snap.total {
        Some(cur) => cpu_load_percent(prev_total, cur),
        None if cnt > 0 => (sum_pct / cnt) as i32,
        None => 0,
    };
    let val = json!({
        "t": now_ms,
        "avg": avg,
        "cores": core_map,
    });
    (snap, val)
}

fn parse_pct(v: &Value) -> Value {
    v.as_i64()
        .or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.round() as i64)
        })
        .map_or(Value::Null, |pct| json!(pct.clamp(0, 100)))
}

/// Parses `GetCpuLoadL2JSON()` payload from `com.uniwill.uccd` into normalized
/// `cpuLoad` JSON (`{"t", "avg", "cores"}`) and a `logical_cpu_id -> l2_cache_id` map.
///
/// Returns `None` if `raw` is not a valid JSON object.
pub fn parse_cpu_load_l2_json(raw: &str, now_ms: i64) -> Option<(Value, BTreeMap<u32, u64>)> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let obj = parsed.as_object()?;
    let avg = obj
        .get("avg_percent")
        .or_else(|| obj.get("avg"))
        .map_or(Value::Null, parse_pct);
    let mut core_map = serde_json::Map::new();
    if let Some(cores) = obj.get("cores").and_then(Value::as_object) {
        for (k, v) in cores {
            core_map.insert(k.clone(), parse_pct(v));
        }
    }
    let mut l2_map = BTreeMap::new();
    if let Some(map_obj) = obj.get("l2_cache_map").and_then(Value::as_object) {
        for (k, v) in map_obj {
            if let (Ok(cpu_id), Some(l2_id)) = (k.parse::<u32>(), v.as_u64()) {
                l2_map.insert(cpu_id, l2_id);
            }
        }
    }
    let load = json!({
        "t": now_ms,
        "avg": avg,
        "cores": core_map,
    });
    Some((load, l2_map))
}

/// Enriches missing `l2Id` fields in a `GetCpuTopologyJSON` string using an in-memory
/// `l2_cache_map` previously obtained from `GetCpuLoadL2JSON()`.
pub fn apply_l2_cache_map_to_topology(raw: &str, l2_map: &BTreeMap<u32, u64>) -> Option<String> {
    if l2_map.is_empty() {
        return None;
    }
    let mut rows = serde_json::from_str::<Vec<Value>>(raw).ok()?;
    let mut changed = false;
    for row in &mut rows {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        if obj.contains_key("l2Id") || obj.contains_key("l2CacheId") {
            continue;
        }
        if let Some(l2) = obj
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
            .and_then(|id| l2_map.get(&id).copied())
        {
            obj.insert("l2Id".into(), json!(l2));
            changed = true;
        }
    }
    changed.then(|| Value::Array(rows).to_string())
}
