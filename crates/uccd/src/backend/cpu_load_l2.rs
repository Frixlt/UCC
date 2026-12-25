// SPDX-License-Identifier: GPL-3.0-or-later
//! `/proc/stat` CPU load delta sampler and sysfs L2 cache topology helpers for `uccd`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

const MAX_PROC_STAT_BYTES: u64 = 256 * 1024;
const MAX_SYSFS_SMALL_BYTES: u64 = 4 * 1024;

/// Parsed aggregate and per-core `(busy, total)` jiffies snapshot from `/proc/stat`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuStatSnapshot {
    pub total: Option<(u64, u64)>,
    pub cores: BTreeMap<u32, (u64, u64)>,
}

/// Computed aggregate and per-core CPU load percentages (`0..=100`).
///
/// `None` indicates either the baseline first sample (no previous snapshot) or a
/// counter reset / hotplug transition where `total <= prev_total`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuLoadSample {
    pub avg_percent: Option<i32>,
    pub cores: BTreeMap<u32, Option<i32>>,
}

/// Stateful sampler computing CPU load deltas between consecutive `/proc/stat` reads.
#[derive(Clone, Debug, Default)]
pub struct CpuLoadSampler {
    prev: Option<CpuStatSnapshot>,
}

impl CpuLoadSampler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses `/proc/stat` text into aggregate and per-core `(busy, total)` counters.
    ///
    /// Sums only the first 8 Linux `/proc/stat` fields (`user`, `nice`, `system`, `idle`,
    /// `iowait`, `irq`, `softirq`, `steal`) with saturating arithmetic so `guest` and
    /// `guest_nice` (fields 9 & 10, already folded into `user`/`nice`) are not double-counted.
    /// Counts both `idle` (field 4) and `iowait` (field 5, if present) as idle time.
    pub fn parse_proc_stat(text: &str) -> CpuStatSnapshot {
        let mut total = None;
        let mut cores = BTreeMap::new();
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let Some(tag) = parts.next() else {
                continue;
            };
            let Some(suffix) = tag.strip_prefix("cpu") else {
                continue;
            };
            let nums: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
            if nums.len() < 4 {
                continue;
            }
            let sum: u64 = nums.iter().take(8).copied().fold(0u64, u64::saturating_add);
            let idle = nums[3].saturating_add(nums.get(4).copied().unwrap_or(0));
            let busy = sum.saturating_sub(idle);
            if suffix.is_empty() {
                total = Some((busy, sum));
            } else if let Ok(id) = suffix.parse::<u32>() {
                cores.insert(id, (busy, sum));
            }
        }
        CpuStatSnapshot { total, cores }
    }

    /// Computes aggregate and per-core CPU load percentages from `prev` and `curr`.
    pub fn compute_cpu_load(
        prev: Option<&CpuStatSnapshot>,
        curr: &CpuStatSnapshot,
    ) -> CpuLoadSample {
        let prev_total = prev.and_then(|s| s.total);
        let mut cores = BTreeMap::new();
        let mut sum_pct = 0i64;
        let mut count = 0i64;
        for (&id, &cur) in &curr.cores {
            let prev_core = prev.and_then(|s| s.cores.get(&id).copied());
            let pct = load_percent(prev_core, cur);
            if let Some(v) = pct {
                sum_pct += i64::from(v);
                count += 1;
            }
            cores.insert(id, pct);
        }
        let avg_percent = match curr.total {
            Some(cur) => load_percent(prev_total, cur),
            None if count > 0 => Some((sum_pct / count) as i32),
            None => None,
        };
        CpuLoadSample { avg_percent, cores }
    }

    /// Parses `text`, computes the load sample against the previous snapshot, and stores `text`.
    #[cfg(test)]
    pub fn sample_text(&mut self, text: &str) -> CpuLoadSample {
        let curr = Self::parse_proc_stat(text);
        self.sample_snapshot(curr)
    }

    /// Computes the load sample against the previous snapshot and stores `curr`.
    pub fn sample_snapshot(&mut self, curr: CpuStatSnapshot) -> CpuLoadSample {
        let sample = Self::compute_cpu_load(self.prev.as_ref(), &curr);
        self.prev = Some(curr);
        sample
    }
}

/// Reads `/proc/stat` safely outside any sampler mutex, failing if it exceeds `MAX_PROC_STAT_BYTES`.
pub fn read_proc_stat_text() -> std::io::Result<String> {
    read_bounded_nofollow(Path::new("/proc/stat"), MAX_PROC_STAT_BYTES)
}

fn load_percent(prev: Option<(u64, u64)>, cur: (u64, u64)) -> Option<i32> {
    let (pb, pt) = prev?;
    if cur.1 <= pt {
        return None;
    }
    let db = cur.0.saturating_sub(pb);
    let dt = cur.1 - pt;
    let pct = ((db.saturating_mul(100).saturating_add(dt / 2)) / dt).min(100);
    Some(pct as i32)
}

fn read_bounded_nofollow(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC | nix::libc::O_NONBLOCK);
    }
    #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_CLOEXEC|O_NONBLOCK procfs read wrapper
    let file = opts.open(path)?;
    let mut buf = String::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_string(&mut buf)?;
    if (buf.len() as u64) > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file {} exceeded {} byte limit", path.display(), max_bytes),
        ));
    }
    Ok(buf)
}

fn first_cpu_in_list(spec: &str) -> Option<u32> {
    spec.split(',')
        .filter_map(|part| part.trim().split('-').next()?.trim().parse::<u32>().ok())
        .min()
}

/// Reads a `logical_cpu_id -> l2_cache_id` map from a sysfs CPU root (e.g.
/// `/sys/devices/system/cpu`).
///
/// Prefers `cache/indexN/id` for the cache entry whose `level` equals `2`, falling back to
/// the lowest CPU index listed in `shared_cpu_list`.
pub fn read_cpu_l2_cache_map(sysfs_cpu_root: &Path) -> BTreeMap<u32, u32> {
    let mut map = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(sysfs_cpu_root) else {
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
            let Ok(level) = read_bounded_nofollow(&dir.join("level"), MAX_SYSFS_SMALL_BYTES) else {
                continue;
            };
            if level.trim() != "2" {
                continue;
            }
            let l2_id = read_bounded_nofollow(&dir.join("id"), MAX_SYSFS_SMALL_BYTES)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .or_else(|| {
                    read_bounded_nofollow(&dir.join("shared_cpu_list"), MAX_SYSFS_SMALL_BYTES)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_stat_extracts_total_and_cores() {
        let raw = "\
cpu  100 20 30 800 50 0 0 0 99 77
cpu0 50 10 10 400 30 0 0 0 40 30
cpu1 50 10 20 400 20 0 0 0 10 5
cpu_bad 1 2 3 4
cpux 1 2
intr 12345
ctxt 67890
";
        let snap = CpuLoadSampler::parse_proc_stat(raw);
        // guest (field 8) and guest_nice (field 9) must NOT be double-counted.
        assert_eq!(snap.total, Some((150, 1000)));
        assert_eq!(snap.cores.get(&0), Some(&(70, 500)));
        assert_eq!(snap.cores.get(&1), Some(&(80, 500)));
        assert_eq!(snap.cores.len(), 2);
    }

    #[test]
    fn parse_proc_stat_saturates_on_overflow() {
        let raw = format!("cpu  {} {} 0 0\n", u64::MAX, 10u64);
        let snap = CpuLoadSampler::parse_proc_stat(&raw);
        assert_eq!(snap.total, Some((u64::MAX, u64::MAX)));
    }

    #[test]
    fn compute_cpu_load_initial_delta_and_reset() {
        let t0 = CpuLoadSampler::parse_proc_stat(
            "cpu  100 0 0 900 0\ncpu0 50 0 0 450 0\ncpu1 50 0 0 450 0\n",
        );
        // First sample has no prior delta -> None (not boot average).
        let init = CpuLoadSampler::compute_cpu_load(None, &t0);
        assert_eq!(init.avg_percent, None);
        assert_eq!(init.cores.get(&0), Some(&None));
        assert_eq!(init.cores.get(&1), Some(&None));

        // Delta: total +100 (75 busy, 25 idle+iowait), cpu0 +50 (50 busy), cpu1 +50 (25 busy)
        let t1 = CpuLoadSampler::parse_proc_stat(
            "cpu  150 10 15 920 5\ncpu0 100 0 0 450 0\ncpu1 50 10 15 470 5\n",
        );
        let delta = CpuLoadSampler::compute_cpu_load(Some(&t0), &t1);
        assert_eq!(delta.avg_percent, Some(75));
        assert_eq!(delta.cores.get(&0), Some(&Some(100)));
        assert_eq!(delta.cores.get(&1), Some(&Some(50)));

        // Identical snapshot / counter reset -> None (not bogus 0%).
        let stall = CpuLoadSampler::compute_cpu_load(Some(&t1), &t1);
        assert_eq!(stall.avg_percent, None);
        assert_eq!(stall.cores.get(&0), Some(&None));
        assert_eq!(stall.cores.get(&1), Some(&None));
    }

    #[test]
    fn sampler_tracks_previous_snapshot() {
        let mut sampler = CpuLoadSampler::new();
        let s1 = sampler.sample_text("cpu 100 0 0 100 0\ncpu0 50 0 0 50 0\n");
        assert_eq!(s1.avg_percent, None);
        let s2 = sampler.sample_text("cpu 120 0 0 180 0\ncpu0 60 0 0 90 0\n");
        assert_eq!(s2.avg_percent, Some(20));
        assert_eq!(s2.cores.get(&0), Some(&Some(20)));
    }

    #[test]
    fn read_bounded_nofollow_rejects_oversized_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big");
        std::fs::write(&path, "0123456789abcdef").unwrap();
        let err = read_bounded_nofollow(&path, 8).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_cpu_l2_cache_map_reads_id_and_shared_list_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // cpu0: explicit cache id = 7
        let c0 = root.join("cpu0/cache/index2");
        std::fs::create_dir_all(&c0).unwrap();
        std::fs::write(c0.join("level"), "2\n").unwrap();
        std::fs::write(c0.join("id"), "7\n").unwrap();

        // cpu1: no id file, fallback to shared_cpu_list = "2-3,1" -> min = 1
        let c1_l1 = root.join("cpu1/cache/index0");
        std::fs::create_dir_all(&c1_l1).unwrap();
        std::fs::write(c1_l1.join("level"), "1\n").unwrap();
        let c1_l2 = root.join("cpu1/cache/index2");
        std::fs::create_dir_all(&c1_l2).unwrap();
        std::fs::write(c1_l2.join("level"), "2\n").unwrap();
        std::fs::write(c1_l2.join("shared_cpu_list"), "2-3,1\n").unwrap();

        // Non-cpu directory should be ignored
        std::fs::create_dir_all(root.join("cpufreq")).unwrap();

        let map = read_cpu_l2_cache_map(root);
        assert_eq!(map.get(&0), Some(&7));
        assert_eq!(map.get(&1), Some(&1));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn read_cpu_l2_cache_map_missing_root_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist");
        assert!(read_cpu_l2_cache_map(&missing).is_empty());
    }
}
