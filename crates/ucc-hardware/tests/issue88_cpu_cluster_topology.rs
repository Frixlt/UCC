// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for Issue #88: CPU cluster/L2/die/package topology and offline cache retention.

use std::fs;
use ucc_hardware::cpu::CpuTopology;

#[test]
fn issue88_reads_cluster_die_package_and_preserves_across_offline() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    fs::write(root.join("present"), "0,8-9\n").unwrap();

    // CPU 0: explicit cluster_id + cluster_cpus_list + die_id + physical_package_id
    let c0 = root.join("cpu0");
    fs::create_dir_all(c0.join("topology")).unwrap();
    fs::create_dir_all(c0.join("cache/index2")).unwrap();
    fs::write(c0.join("topology/core_id"), "0\n").unwrap();
    fs::write(c0.join("topology/thread_siblings_list"), "0\n").unwrap();
    fs::write(c0.join("topology/cluster_id"), "0\n").unwrap();
    fs::write(c0.join("topology/cluster_cpus_list"), "0\n").unwrap();
    fs::write(c0.join("topology/die_id"), "0\n").unwrap();
    fs::write(c0.join("topology/physical_package_id"), "0\n").unwrap();
    fs::write(c0.join("cache/index2/level"), "2\n").unwrap();
    fs::write(c0.join("cache/index2/id"), "0\n").unwrap();
    fs::write(c0.join("cache/index2/shared_cpu_list"), "0\n").unwrap();

    // CPUs 8-9: no topology/cluster_cpus_list -> cluster_cpus falls back to L2 shared_cpu_list
    for cpu in [8u32, 9] {
        let dir = root.join(format!("cpu{cpu}"));
        fs::create_dir_all(dir.join("topology")).unwrap();
        fs::create_dir_all(dir.join("cache/index2")).unwrap();
        fs::write(dir.join("online"), "1\n").unwrap();
        fs::write(dir.join("topology/core_id"), format!("{cpu}\n")).unwrap();
        fs::write(
            dir.join("topology/thread_siblings_list"),
            format!("{cpu}\n"),
        )
        .unwrap();
        fs::write(dir.join("topology/cluster_id"), "2\n").unwrap();
        fs::write(dir.join("topology/die_id"), "1\n").unwrap();
        fs::write(dir.join("topology/physical_package_id"), "0\n").unwrap();
        fs::write(dir.join("cache/index2/level"), "2\n").unwrap();
        fs::write(dir.join("cache/index2/id"), "2\n").unwrap();
        fs::write(dir.join("cache/index2/shared_cpu_list"), "8-9\n").unwrap();
    }

    let mut topo = CpuTopology::new(root);
    let infos = topo.read();
    assert_eq!(infos.len(), 3);

    assert_eq!(infos[0].cluster_id, Some(0));
    assert_eq!(infos[0].cluster_cpus.as_deref(), Some("0"));
    assert_eq!(infos[0].die_id, Some(0));
    assert_eq!(infos[0].package_id, Some(0));

    assert_eq!(infos[1].cluster_id, Some(2));
    assert_eq!(infos[1].cluster_cpus.as_deref(), Some("8-9"));
    assert_eq!(infos[1].die_id, Some(1));
    assert_eq!(infos[1].package_id, Some(0));

    let json = serde_json::to_value(&infos).unwrap();
    assert_eq!(json[1]["clusterId"], serde_json::json!(2));
    assert_eq!(json[1]["clusterCpus"], serde_json::json!("8-9"));
    assert_eq!(json[1]["dieId"], serde_json::json!(1));
    assert_eq!(json[1]["packageId"], serde_json::json!(0));

    // Take CPU 9 offline and verify cached cluster/die/package metadata is preserved
    fs::write(root.join("cpu9/online"), "0\n").unwrap();
    let after = topo.read();
    let cpu9 = after.iter().find(|c| c.id == 9).unwrap();
    assert!(!cpu9.online);
    assert_eq!(cpu9.cluster_id, Some(2));
    assert_eq!(cpu9.cluster_cpus.as_deref(), Some("8-9"));
    assert_eq!(cpu9.die_id, Some(1));
    assert_eq!(cpu9.package_id, Some(0));
    assert_eq!(cpu9.l2_id, Some(2));
}
