// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub struct CpuStatSnapshot {
    pub total: Option<(u64, u64)>,
    pub cores: BTreeMap<usize, (u64, u64)>,
}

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

#[cfg(any(target_os = "linux", test))]
fn first_cpu_in_list(spec: &str) -> Option<u64> {
    spec.split(',')
        .filter_map(|part| part.trim().split('-').next()?.trim().parse::<u64>().ok())
        .min()
}

#[cfg(any(target_os = "linux", test))]
fn read_cpu_l2_ids(cpu_root: &std::path::Path) -> BTreeMap<u32, u64> {
    let mut map = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(cpu_root) else {
        return map;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(cpu_id) = name.strip_prefix("cpu").and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let cache_base = entry.path().join("cache");
        for index in 0..=6 {
            let dir = cache_base.join(format!("index{index}"));
            let Ok(level) = std::fs::read_to_string(dir.join("level")) else {
                continue;
            };
            if level.trim() != "2" {
                continue;
            }
            let l2_id = std::fs::read_to_string(dir.join("id"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .or_else(|| {
                    std::fs::read_to_string(dir.join("shared_cpu_list"))
                        .ok()
                        .and_then(|s| first_cpu_in_list(&s))
                });
            if let Some(id) = l2_id {
                map.insert(cpu_id, id);
                break;
            }
        }
    }
    map
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn enrich_topology_l2_json(
    raw: &str,
    cache: &mut BTreeMap<u32, u64>,
    cpu_root: &std::path::Path,
) -> Option<String> {
    let mut rows = serde_json::from_str::<Vec<Value>>(raw).ok()?;
    let missing_any = rows
        .iter()
        .any(|r| r.is_object() && r.get("l2Id").is_none() && r.get("l2CacheId").is_none());
    if !missing_any {
        return None;
    }
    if cache.is_empty() {
        *cache = read_cpu_l2_ids(cpu_root);
    }
    if cache.is_empty() {
        return None;
    }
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
            .and_then(|id| cache.get(&id).copied())
        {
            obj.insert("l2Id".into(), json!(l2));
            changed = true;
        }
    }
    changed.then(|| Value::Array(rows).to_string())
}
