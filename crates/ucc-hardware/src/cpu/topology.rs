// SPDX-License-Identifier: GPL-3.0-or-later
use crate::sysfs::{SysfsError, SysfsRoot};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Information about a single CPU core discovered from sysfs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CpuInfo {
    /// Logical core index (e.g. 0, 1, 8, 9)
    pub id: u32,
    /// Whether this logical core is currently online
    pub online: bool,
    /// Whether this core has an /online file (core 0 is non-hotpluggable mandatory core)
    pub hotpluggable: bool,
    /// Core type: "P" (Performance), "E" (Efficient), or "unknown"
    #[serde(rename = "type")]
    pub core_type: String,
    /// Physical core ID from topology/core_id
    pub physical_core: u32,
    /// Sibling threads from topology/thread_siblings_list
    pub siblings: String,
    /// L2 cache ID from sysfs cache/index*/id (or first CPU in shared_cpu_list)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub l2_id: Option<u32>,
    /// Cluster ID from topology/cluster_id (when exposed by kernel)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cluster_id: Option<u32>,
    /// Cluster CPU range list from topology/cluster_cpus_list (or L2 shared_cpu_list fallback)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cluster_cpus: Option<String>,
    /// Die ID from topology/die_id
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_id: Option<u32>,
    /// Physical package ID from topology/physical_package_id
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_id: Option<u32>,
}

/// Discovers and tracks CPU topology from sysfs.
///
/// Discovers present cores without bringing offline cores online.
/// Discovered core types are cached in memory so offlined cores retain
/// their "P" or "E" labels in the UI and telemetry.
#[derive(Debug, Clone)]
pub struct CpuTopology {
    root_path: PathBuf,
    sysfs: SysfsRoot,
    is_production: bool,
    cache: HashMap<u32, CachedCoreInfo>,
    #[cfg(test)]
    force_unprobed: bool,
}

#[derive(Debug, Clone, Default)]
struct CachedCoreInfo {
    core_type: String,
    physical_core: Option<u32>,
    siblings: String,
    l2_id: Option<u32>,
    cluster_id: Option<u32>,
    cluster_cpus: Option<String>,
    die_id: Option<u32>,
    package_id: Option<u32>,
    probed: bool,
}

impl Default for CpuTopology {
    fn default() -> Self {
        Self::new("/sys/devices/system/cpu")
    }
}

impl CpuTopology {
    /// Create a new CPU topology scanner rooted at the given sysfs directory.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root_path = root.into();
        let is_production = root_path.starts_with("/sys") || root_path.starts_with("/proc");
        let sysfs = if is_production {
            SysfsRoot::production()
        } else {
            SysfsRoot::custom(&root_path)
        };
        Self {
            root_path,
            sysfs,
            is_production,
            cache: HashMap::new(),
            #[cfg(test)]
            force_unprobed: false,
        }
    }

    fn read_node(&self, rel: &str) -> Result<String, SysfsError> {
        if self.is_production {
            self.sysfs.read_string(self.root_path.join(rel))
        } else {
            self.sysfs.read_string(rel)
        }
    }

    fn read_u32_node(&self, rel: &str) -> Option<u32> {
        self.read_node(rel).ok()?.trim().parse::<u32>().ok()
    }

    /// Root path of the sysfs cpu directory.
    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    /// Read the current CPU topology.
    pub fn read(&mut self) -> Vec<CpuInfo> {
        let mut result = Vec::new();

        // Read present cores (fallback to possible if present is unavailable)
        let (present_ids, from_possible) = match self.read_id_list("present") {
            Some(ids) => (ids, false),
            None => (self.read_id_list("possible").unwrap_or_default(), true),
        };

        for id in present_ids {
            if from_possible
                && !std::fs::symlink_metadata(self.root_path.join(format!("cpu{id}")))
                    .map(|m| m.file_type().is_dir())
                    .unwrap_or(false)
            {
                continue;
            }
            let (hotplug, online) = match self.read_node(&format!("cpu{id}/online")) {
                Ok(content) => (true, parse_bool_str(&content).unwrap_or(false)),
                Err(SysfsError::NotFound(_)) => (false, true),
                Err(_) => (true, false),
            };

            let already_probed = self.cache.get(&id).is_some_and(|c| c.probed);
            let probed_type = if online && !already_probed {
                self.probe_core_type(id)
            } else {
                None
            };
            let need_l2 = online
                && self
                    .cache
                    .get(&id)
                    .is_none_or(|c| c.l2_id.is_none() || c.cluster_cpus.is_none());
            let (probed_l2, l2_shared) = if need_l2 {
                self.probe_l2_info(id)
            } else {
                (None, None)
            };

            let core_id_val = online
                .then(|| self.read_u32_node(&format!("cpu{id}/topology/core_id")))
                .flatten();
            let siblings_val = online
                .then(|| {
                    self.read_node(&format!("cpu{id}/topology/thread_siblings_list"))
                        .ok()
                        .map(|s| s.trim().to_string())
                })
                .flatten();
            let cluster_id_val = online
                .then(|| self.read_u32_node(&format!("cpu{id}/topology/cluster_id")))
                .flatten();
            let cluster_cpus_val = online
                .then(|| {
                    self.read_node(&format!("cpu{id}/topology/cluster_cpus_list"))
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .or(l2_shared)
                })
                .flatten();
            let die_id_val = online
                .then(|| self.read_u32_node(&format!("cpu{id}/topology/die_id")))
                .flatten();
            let pkg_id_val = online
                .then(|| self.read_u32_node(&format!("cpu{id}/topology/physical_package_id")))
                .flatten();

            let cached = self.cache.entry(id).or_default();

            if online {
                if let Some(cid) = core_id_val {
                    cached.physical_core = Some(cid);
                } else if cached.physical_core.is_none() {
                    cached.physical_core = Some(id);
                }
                if let Some(sib) = siblings_val {
                    cached.siblings = sib;
                } else if cached.siblings.is_empty() {
                    cached.siblings = id.to_string();
                }
                if let Some(t) = probed_type {
                    cached.core_type = t;
                    cached.probed = true;
                }
                if let Some(l2) = probed_l2 {
                    cached.l2_id = Some(l2);
                }
                if let Some(cid) = cluster_id_val {
                    cached.cluster_id = Some(cid);
                }
                if let Some(cc) = cluster_cpus_val {
                    cached.cluster_cpus = Some(cc);
                }
                if let Some(die) = die_id_val {
                    cached.die_id = Some(die);
                }
                if let Some(pkg) = pkg_id_val {
                    cached.package_id = Some(pkg);
                }
            }

            let core_type = if cached.core_type.is_empty() {
                "unknown".to_string()
            } else {
                cached.core_type.clone()
            };

            let physical_core = cached.physical_core.unwrap_or(id);

            let siblings = if cached.siblings.is_empty() {
                id.to_string()
            } else {
                cached.siblings.clone()
            };

            result.push(CpuInfo {
                id,
                online,
                hotpluggable: hotplug,
                core_type,
                physical_core,
                siblings,
                l2_id: cached.l2_id,
                cluster_id: cached.cluster_id,
                cluster_cpus: cached.cluster_cpus.clone(),
                die_id: cached.die_id,
                package_id: cached.package_id,
            });
        }

        result
    }

    /// Parse a comma-separated range list file like "present" or "possible".
    fn read_id_list(&self, filename: &str) -> Option<Vec<u32>> {
        let content = self.read_node(filename).ok()?;
        Some(parse_cpu_range_list(&content))
    }

    fn probe_l2_info(&self, id: u32) -> (Option<u32>, Option<String>) {
        for index in 0..=6 {
            let Ok(level) = self.read_node(&format!("cpu{id}/cache/index{index}/level")) else {
                continue;
            };
            if level.trim() != "2" {
                continue;
            }
            let shared = self
                .read_node(&format!("cpu{id}/cache/index{index}/shared_cpu_list"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let l2_id = self
                .read_u32_node(&format!("cpu{id}/cache/index{index}/id"))
                .or_else(|| {
                    shared
                        .as_deref()
                        .and_then(|s| parse_cpu_range_list(s).into_iter().next())
                });
            return (l2_id, shared);
        }
        (None, None)
    }

    /// Probe core type (P or E) for an online core using CPUID leaf 0x1A with an affinity guard.
    ///
    /// Never touches thread affinity or CPUID if running against a fake root path (fixtures).
    /// Returns `None` on transient OS affinity errors so subsequent reads retry probing (`W10-09`).
    fn probe_core_type(&self, id: u32) -> Option<String> {
        #[cfg(test)]
        if self.force_unprobed {
            return None;
        }
        // Safe guard: only probe real sysfs
        if self.root_path != Path::new("/sys/devices/system/cpu") {
            return Some("unknown".to_string());
        }

        probe_core_type_cpuid(id)
    }
}

/// Parse CPU range list strings like "0-1,8-9" or "0,2,4-7" into a sorted list of IDs.
pub fn parse_cpu_range_list(s: &str) -> Vec<u32> {
    let mut seen = [0u64; 65];
    for token in s.trim().split(',') {
        if let Ok((start, end)) = crate::sysfs::parse_cpu_range_token(token) {
            for cpu in start..=end {
                seen[(cpu / 64) as usize] |= 1u64 << (cpu % 64);
            }
        }
    }
    let mut ids = Vec::new();
    for (word_idx, mut bits) in seen.into_iter().enumerate() {
        while bits != 0 {
            let bit = bits.trailing_zeros();
            ids.push((word_idx as u32) * 64 + bit);
            bits &= bits - 1;
        }
    }
    ids
}

fn parse_bool_str(content: &str) -> Option<bool> {
    match content.trim() {
        "1" | "true" | "y" | "yes" => Some(true),
        "0" | "false" | "n" | "no" => Some(false),
        _ => None,
    }
}

/// Probes core type (P or E) using CPUID leaf 0x1A while preserving thread affinity.
#[cfg(all(target_os = "linux", any(target_arch = "x86", target_arch = "x86_64")))]
fn probe_core_type_cpuid(id: u32) -> Option<String> {
    if id >= libc::CPU_SETSIZE as u32 {
        return Some("unknown".to_string());
    }

    unsafe {
        let mut original: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut original) != 0 {
            return None;
        }
        if !libc::CPU_ISSET(id as usize, &original) {
            return None;
        }

        let mut selected: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut selected);
        libc::CPU_SET(id as usize, &mut selected);
        if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &selected) != 0 {
            return None;
        }

        // RAII affinity guard ensuring original mask is restored even on early exit
        struct AffinityGuard {
            original: libc::cpu_set_t,
        }
        impl Drop for AffinityGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = libc::sched_setaffinity(
                        0,
                        std::mem::size_of::<libc::cpu_set_t>(),
                        &self.original,
                    );
                }
            }
        }
        let guard = AffinityGuard { original };

        #[cfg(target_arch = "x86_64")]
        let max_leaf = core::arch::x86_64::__get_cpuid_max(0).0;
        #[cfg(target_arch = "x86")]
        let max_leaf = core::arch::x86::__get_cpuid_max(0).0;
        let mut core_type = "unknown";
        if max_leaf >= 0x1a {
            #[cfg(target_arch = "x86_64")]
            let res = core::arch::x86_64::__cpuid_count(0x1a, 0);
            #[cfg(target_arch = "x86")]
            let res = core::arch::x86::__cpuid_count(0x1a, 0);
            let val = res.eax >> 24;
            if val == 0x40 {
                core_type = "P";
            } else if val == 0x20 {
                core_type = "E";
            }
        }

        drop(guard);

        // Verify affinity was restored successfully
        let mut check: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut check) != 0
            || !libc::CPU_EQUAL(&check, &original)
        {
            return None;
        }

        Some(core_type.to_string())
    }
}

#[cfg(not(all(target_os = "linux", any(target_arch = "x86", target_arch = "x86_64"))))]
fn probe_core_type_cpuid(_id: u32) -> Option<String> {
    Some("unknown".to_string())
}

#[cfg(test)]
mod w11_04_tests {
    use super::*;

    #[test]
    fn w11_04_smt_sibling_of_physical_core_zero_preserves_core_id_when_unprobed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("present"), "0-1\n").unwrap();
        std::fs::create_dir_all(root.join("cpu0/topology")).unwrap();
        std::fs::write(root.join("cpu0/topology/core_id"), "0\n").unwrap();
        std::fs::write(root.join("cpu0/topology/thread_siblings_list"), "0-1\n").unwrap();

        std::fs::create_dir_all(root.join("cpu1/topology")).unwrap();
        std::fs::write(root.join("cpu1/online"), "1\n").unwrap();
        std::fs::write(root.join("cpu1/topology/core_id"), "0\n").unwrap();
        std::fs::write(root.join("cpu1/topology/thread_siblings_list"), "0-1\n").unwrap();

        let mut topo = CpuTopology::new(root);
        topo.force_unprobed = true;
        let infos = topo.read();
        assert_eq!(infos.len(), 2);
        assert!(
            !topo.cache[&1].probed,
            "cpu1 must remain unprobed when probe_core_type returns None"
        );
        assert!(
            topo.cache[&1].core_type.is_empty(),
            "cpu1 cached core_type must remain empty"
        );
        assert_eq!(infos[0].id, 0);
        assert_eq!(infos[0].physical_core, 0);
        assert_eq!(infos[1].id, 1);
        assert_eq!(
            infos[1].physical_core, 0,
            "SMT sibling cpu1 of physical core 0 must report physical_core == 0 even when unprobed"
        );
    }

    #[test]
    fn reads_l2_id_and_preserves_it_when_core_goes_offline() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("present"), "0-1,8-11\n").unwrap();
        for (cpu, l2, shared) in [
            (0u32, Some(0u32), "0"),
            (1, Some(1), "1"),
            (8, Some(2), "8-11"),
            (9, Some(2), "8-11"),
            (10, Some(2), "8-11"),
            (11, None, "8-11"),
        ] {
            let dir = root.join(format!("cpu{cpu}"));
            std::fs::create_dir_all(dir.join("topology")).unwrap();
            std::fs::create_dir_all(dir.join("cache/index2")).unwrap();
            if cpu != 0 {
                std::fs::write(dir.join("online"), "1\n").unwrap();
            }
            std::fs::write(dir.join("topology/core_id"), format!("{cpu}\n")).unwrap();
            std::fs::write(
                dir.join("topology/thread_siblings_list"),
                format!("{cpu}\n"),
            )
            .unwrap();
            std::fs::write(dir.join("cache/index2/level"), "2\n").unwrap();
            std::fs::write(
                dir.join("cache/index2/shared_cpu_list"),
                format!("{shared}\n"),
            )
            .unwrap();
            if let Some(l2_id) = l2 {
                std::fs::write(dir.join("cache/index2/id"), format!("{l2_id}\n")).unwrap();
            }
        }

        let mut topo = CpuTopology::new(root);
        let infos = topo.read();
        let l2_map: std::collections::BTreeMap<u32, Option<u32>> =
            infos.iter().map(|c| (c.id, c.l2_id)).collect();
        assert_eq!(l2_map[&0], Some(0));
        assert_eq!(l2_map[&1], Some(1));
        assert_eq!(l2_map[&8], Some(2));
        assert_eq!(l2_map[&9], Some(2));
        assert_eq!(l2_map[&10], Some(2));
        assert_eq!(l2_map[&11], Some(8));

        let serialized = serde_json::to_value(&infos).unwrap();
        assert_eq!(serialized[2]["l2Id"], serde_json::json!(2));

        std::fs::write(root.join("cpu9/online"), "0\n").unwrap();
        let infos_after = topo.read();
        let cpu9 = infos_after.iter().find(|c| c.id == 9).unwrap();
        assert!(!cpu9.online);
        assert_eq!(cpu9.l2_id, Some(2));
    }
}
