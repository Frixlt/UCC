// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs;
use std::path::Path;
use tempfile::TempDir;
use ucc_core::UccProfile;
use ucc_hardware::cpu::{
    find_closest_value, parse_cpu_range_list, CpuController, CpuTopology, CpuWorker,
};

fn create_cpu_fixture(root: &Path) {
    fs::create_dir_all(root).unwrap_or(());
    fs::write(root.join("present"), "0-1,8-9").unwrap();
    fs::write(root.join("possible"), "0-1,8-9").unwrap();
    fs::write(root.join("online"), "0-1").unwrap();

    let pstate_dir = root.join("intel_pstate");
    fs::create_dir_all(&pstate_dir).unwrap();
    fs::write(pstate_dir.join("no_turbo"), "1").unwrap();
    fs::write(pstate_dir.join("hwp_dynamic_boost"), "0").unwrap();

    for id in [0, 1, 8, 9] {
        let cpu_dir = root.join(format!("cpu{}", id));
        fs::create_dir_all(&cpu_dir).unwrap();

        // Core 0 has no online node (mandatory, non-hotpluggable)
        if id != 0 {
            fs::write(cpu_dir.join("online"), if id == 1 { "1" } else { "0" }).unwrap();
        }

        let topo_dir = cpu_dir.join("topology");
        fs::create_dir_all(&topo_dir).unwrap();
        fs::write(topo_dir.join("core_id"), (id / 2).to_string()).unwrap();
        fs::write(topo_dir.join("thread_siblings_list"), id.to_string()).unwrap();

        let cpufreq_dir = cpu_dir.join("cpufreq");
        fs::create_dir_all(&cpufreq_dir).unwrap();
        fs::write(cpufreq_dir.join("cpuinfo_min_freq"), "800000").unwrap();
        fs::write(
            cpufreq_dir.join("cpuinfo_max_freq"),
            if id < 8 { "5400000" } else { "3600000" },
        )
        .unwrap();
        fs::write(
            cpufreq_dir.join("base_frequency"),
            if id < 8 { "2700000" } else { "2100000" },
        )
        .unwrap();
        fs::write(cpufreq_dir.join("scaling_min_freq"), "800000").unwrap();
        fs::write(cpufreq_dir.join("scaling_max_freq"), "2700000").unwrap();
        fs::write(cpufreq_dir.join("scaling_governor"), "performance").unwrap();
        fs::write(
            cpufreq_dir.join("scaling_available_governors"),
            "performance powersave schedutil",
        )
        .unwrap();
        fs::write(
            cpufreq_dir.join("energy_performance_preference"),
            "performance",
        )
        .unwrap();
        fs::write(
            cpufreq_dir.join("energy_performance_available_preferences"),
            "performance power default",
        )
        .unwrap();
        fs::write(cpufreq_dir.join("scaling_driver"), "intel_pstate").unwrap();
        fs::write(
            cpufreq_dir.join("scaling_available_frequencies"),
            "800000 1200000 1800000 2100000 2700000 3600000 5400000",
        )
        .unwrap();
    }
}

#[test]
fn test_parse_cpu_range_list() {
    assert_eq!(parse_cpu_range_list("0-1,8-9"), vec![0, 1, 8, 9]);
    assert_eq!(parse_cpu_range_list("0,2,4-7"), vec![0, 2, 4, 5, 6, 7]);
    assert_eq!(parse_cpu_range_list("0-3\n"), vec![0, 1, 2, 3]);
    assert_eq!(parse_cpu_range_list(""), Vec::<u32>::new());
    assert_eq!(parse_cpu_range_list("  5  "), vec![5]);
}

#[test]
fn test_find_closest_value() {
    let freqs = [800000, 1200000, 2000000, 3000000];
    assert_eq!(find_closest_value(700000, &freqs), 800000);
    assert_eq!(find_closest_value(1100000, &freqs), 1200000);
    assert_eq!(find_closest_value(1700000, &freqs), 2000000);
    assert_eq!(find_closest_value(4000000, &freqs), 3000000);
    assert_eq!(find_closest_value(2500000, &[]), 2500000);
}

#[test]
fn test_topology_discovery_sparse_and_offline() {
    let temp = TempDir::new().unwrap();
    create_cpu_fixture(temp.path());

    let mut topology = CpuTopology::new(temp.path());
    let cores = topology.read();

    assert_eq!(cores.len(), 4);
    assert_eq!(cores[0].id, 0);
    assert!(cores[0].online);
    assert!(!cores[0].hotpluggable); // Core 0 has no online node

    assert_eq!(cores[1].id, 1);
    assert!(cores[1].online);
    assert!(cores[1].hotpluggable);

    // Cores 8 and 9 are present but offline
    assert_eq!(cores[2].id, 8);
    assert!(!cores[2].online);
    assert!(cores[2].hotpluggable);
    assert_eq!(cores[2].core_type, "unknown"); // Offline cores not probed via CPUID

    assert_eq!(cores[3].id, 9);
    assert!(!cores[3].online);

    // Verify offline core was not touched or enabled on disk
    let cpu8_online = fs::read_to_string(temp.path().join("cpu8/online")).unwrap();
    assert_eq!(cpu8_online.trim(), "0");
}

#[test]
fn test_core_selection_validation_rules() {
    let temp = TempDir::new().unwrap();
    create_cpu_fixture(temp.path());

    let controller = CpuController::new(temp.path());

    // Valid selection
    assert!(controller.validate_enabled_cores(&[0, 1]).is_ok());
    assert!(controller.validate_enabled_cores(&[0, 8, 9]).is_ok());

    // Empty selection rejected
    assert!(controller.validate_enabled_cores(&[]).is_err());

    // Missing mandatory Core 0 rejected
    assert!(controller.validate_enabled_cores(&[8, 9]).is_err());

    // Duplicate core ID rejected
    assert!(controller.validate_enabled_cores(&[0, 8, 8]).is_err());

    // Unknown core ID rejected
    assert!(controller.validate_enabled_cores(&[0, 999]).is_err());
}

#[test]
fn test_enable_before_disable_core_scheduling() {
    let temp = TempDir::new().unwrap();
    create_cpu_fixture(temp.path());

    let controller = CpuController::new(temp.path());

    let mut log = Vec::new();
    let result = controller.set_enabled_cores(&[0, 8, 9], |core, enable| {
        log.push((core.core_index, enable));
        core.write_online(enable).is_ok()
    });

    assert!(result.is_ok());
    // Strict enable-before-disable ordering:
    // Core 8 enabled first, Core 9 enabled second, Core 1 disabled third
    assert_eq!(log, vec![(8, true), (9, true), (1, false)]);

    // Check disk state
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu8/online"))
            .unwrap()
            .trim(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu1/online"))
            .unwrap()
            .trim(),
        "0"
    );

    // Switching back using use_cores(2)
    assert!(controller.use_cores(Some(2)).is_ok());
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu1/online"))
            .unwrap()
            .trim(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu8/online"))
            .unwrap()
            .trim(),
        "0"
    );
}

#[test]
fn test_failed_enable_aborts_without_disabling_existing_cores() {
    let temp = TempDir::new().unwrap();
    create_cpu_fixture(temp.path());

    let controller = CpuController::new(temp.path());

    // Fail the write when attempting to enable core 8
    let result = controller.set_enabled_cores(&[0, 8], |_core, _enable| false);

    assert!(result.is_err());
    // Core 1 must NOT have been disabled!
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu1/online"))
            .unwrap()
            .trim(),
        "1"
    );
}

#[test]
fn test_cpu_worker_lifecycle_clamping_and_restoration() {
    let temp = TempDir::new().unwrap();
    create_cpu_fixture(temp.path());

    let mut worker = CpuWorker::new(temp.path());

    let mut profile = UccProfile::new("test", "Test Profile");
    profile.cpu.enabled_cores = Some(vec![0, 8, 9]);
    profile.cpu.online_cores = Some(2);
    profile.cpu.no_turbo = true;
    profile.cpu.governor = "powersave".to_string();
    profile.cpu.energy_performance_preference = "power".to_string();
    profile.cpu.min_freq_khz = Some(800000);
    // Request 2700000 kHz, but E-core (cpu8) base_frequency is 2100000 kHz
    profile.cpu.max_freq_khz = Some(2700000);

    assert!(worker.apply_cpu_profile(&profile).is_ok());

    // Cores state
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu1/online"))
            .unwrap()
            .trim(),
        "0"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu8/online"))
            .unwrap()
            .trim(),
        "1"
    );

    // Governor and EPP
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu8/cpufreq/scaling_governor"))
            .unwrap()
            .trim(),
        "powersave"
    );
    assert_eq!(
        fs::read_to_string(
            temp.path()
                .join("cpu9/cpufreq/energy_performance_preference")
        )
        .unwrap()
        .trim(),
        "power"
    );

    // E-core max frequency clamped to its base_frequency (2100000) under no_turbo
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu8/cpufreq/scaling_max_freq"))
            .unwrap()
            .trim(),
        "2100000"
    );

    // Validation passes
    assert!(worker.validate_cpu_freq(&profile));
    assert!(worker.on_work(&profile));

    // High minimum frequency requests must also clamp to non-turbo limit
    profile.cpu.min_freq_khz = Some(2700000);
    assert!(worker.reapply_profile(&profile).is_ok());
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu8/cpufreq/scaling_min_freq"))
            .unwrap()
            .trim(),
        "2100000"
    );

    // Worker exit restores all cores online and resets no_turbo
    worker.set_cpu_default_config();
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu1/online"))
            .unwrap()
            .trim(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu8/online"))
            .unwrap()
            .trim(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("intel_pstate/no_turbo"))
            .unwrap()
            .trim(),
        "0"
    );
}

#[test]
fn round6_apply_cpu_profile_rolls_back_max_freq_and_online_cores_on_epp_error() {
    let temp = tempfile::tempdir().unwrap();
    create_cpu_fixture(temp.path());

    // Set distinct pre-existing scaling_min_freq, scaling_max_freq, and cpu1 online=1.
    fs::write(temp.path().join("cpu0/cpufreq/scaling_min_freq"), "900000").unwrap();
    fs::write(temp.path().join("cpu0/cpufreq/scaling_max_freq"), "2400000").unwrap();
    fs::write(temp.path().join("cpu1/online"), "1").unwrap();
    fs::write(
        temp.path().join("cpu1/cpufreq/scaling_governor"),
        "schedutil",
    )
    .unwrap();

    let mut worker = CpuWorker::new(temp.path());

    // Replace energy_performance_preference on cpu0 with a directory so writing fails with EISDIR
    // (works deterministically under both root and non-root).
    let epp_path = temp
        .path()
        .join("cpu0/cpufreq/energy_performance_preference");
    fs::remove_file(&epp_path).unwrap();
    fs::create_dir_all(&epp_path).unwrap();

    let mut profile = UccProfile::new("rollback_epp", "Rollback EPP");
    profile.cpu.online_cores = Some(1); // offlines cpu1 in Step 1
    profile.cpu.governor = "powersave".to_string();
    profile.cpu.energy_performance_preference = "power".to_string();
    profile.cpu.min_freq_khz = Some(800000);
    profile.cpu.max_freq_khz = Some(2000000);

    let err = worker.apply_cpu_profile(&profile).unwrap_err();
    assert!(
        err.contains("Failed to apply CPU EPP"),
        "unexpected error: {err}"
    );

    // Step 1 (online_cores) and Step 3 (scaling_min_freq + scaling_max_freq) must be rolled back.
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu1/online"))
            .unwrap()
            .trim(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu0/cpufreq/scaling_min_freq"))
            .unwrap()
            .trim(),
        "900000"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("cpu0/cpufreq/scaling_max_freq"))
            .unwrap()
            .trim(),
        "2400000"
    );
}

#[test]
fn w13_06_acpi_cpufreq_no_turbo_disables_boost_and_validates_drift() {
    use ucc_core::profile::UccProfile;
    use ucc_hardware::cpu::CpuWorker;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let cpu0 = root.join("cpu0/cpufreq");
    let cpufreq = root.join("cpufreq");
    std::fs::create_dir_all(&cpu0).unwrap();
    std::fs::create_dir_all(&cpufreq).unwrap();

    std::fs::write(root.join("possible"), "0\n").unwrap();
    std::fs::write(root.join("present"), "0\n").unwrap();
    std::fs::write(root.join("online"), "0\n").unwrap();
    std::fs::write(cpu0.join("scaling_driver"), "acpi-cpufreq\n").unwrap();
    std::fs::write(
        cpu0.join("scaling_available_governors"),
        "powersave performance\n",
    )
    .unwrap();
    std::fs::write(cpu0.join("scaling_governor"), "powersave\n").unwrap();
    std::fs::write(cpu0.join("cpuinfo_min_freq"), "800000\n").unwrap();
    std::fs::write(cpu0.join("cpuinfo_max_freq"), "3600000\n").unwrap();
    std::fs::write(cpu0.join("scaling_min_freq"), "800000\n").unwrap();
    std::fs::write(cpu0.join("scaling_max_freq"), "3600000\n").unwrap();
    std::fs::write(
        cpu0.join("scaling_available_frequencies"),
        "3600000 2400000 800000\n",
    )
    .unwrap();
    std::fs::write(cpufreq.join("boost"), "1\n").unwrap();

    let mut worker = CpuWorker::new(root);
    let mut profile = UccProfile::new("w13", "w13");
    profile.cpu.governor = "powersave".into();
    profile.cpu.no_turbo = true;
    profile.cpu.max_freq_khz = None;

    worker
        .apply_cpu_profile(&profile)
        .expect("apply acpi-cpufreq profile");
    assert_eq!(
        std::fs::read_to_string(cpufreq.join("boost"))
            .unwrap()
            .trim(),
        "0",
        "acpi-cpufreq must disable cpufreq/boost when profile.cpu.no_turbo is true"
    );
    assert!(worker.validate_cpu_freq(&profile));

    // Simulate external service re-enabling boost -> validate_cpu_freq must detect drift.
    std::fs::write(cpufreq.join("boost"), "1\n").unwrap();
    assert!(
        !worker.validate_cpu_freq(&profile),
        "validate_cpu_freq must detect cpufreq/boost drift on acpi-cpufreq"
    );
}

#[test]
fn w13_07_and_08_topology_preserves_cache_on_transient_error_and_skips_phantom_possible_cpus() {
    use ucc_hardware::cpu::CpuTopology;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    // No `present` file, only `possible = "0-7"`, while only cpu0 and cpu1 directories exist.
    std::fs::write(root.join("possible"), "0-7\n").unwrap();
    std::fs::create_dir_all(root.join("cpu0/topology")).unwrap();
    std::fs::create_dir_all(root.join("cpu1/topology")).unwrap();
    std::fs::write(root.join("cpu0/topology/core_id"), "0\n").unwrap();
    std::fs::write(root.join("cpu0/topology/thread_siblings_list"), "0-1\n").unwrap();
    std::fs::write(root.join("cpu1/online"), "1\n").unwrap();
    std::fs::write(root.join("cpu1/topology/core_id"), "0\n").unwrap();
    std::fs::write(root.join("cpu1/topology/thread_siblings_list"), "0-1\n").unwrap();

    let mut topo = CpuTopology::new(root);
    let infos1 = topo.read();
    assert_eq!(
        infos1.len(),
        2,
        "fallback to `possible` must skip phantom cpu2..cpu7 without cpuN directories"
    );
    assert_eq!(infos1[1].physical_core, 0);
    assert_eq!(infos1[1].siblings, "0-1");

    // Simulate transient removal of cpu1/topology/* while cpu1/online still reads "1".
    std::fs::remove_file(root.join("cpu1/topology/core_id")).unwrap();
    std::fs::remove_file(root.join("cpu1/topology/thread_siblings_list")).unwrap();

    let infos2 = topo.read();
    assert_eq!(infos2.len(), 2);
    assert_eq!(
        infos2[1].physical_core, 0,
        "transient topology read failure must preserve cached physical_core"
    );
    assert_eq!(
        infos2[1].siblings, "0-1",
        "transient topology read failure must preserve cached siblings"
    );
}

#[test]
fn w13_09_validate_cpu_freq_detects_hwp_dynamic_boost_drift() {
    use ucc_core::profile::UccProfile;
    use ucc_hardware::cpu::CpuWorker;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let cpu0 = root.join("cpu0/cpufreq");
    let pstate = root.join("intel_pstate");
    std::fs::create_dir_all(&cpu0).unwrap();
    std::fs::create_dir_all(&pstate).unwrap();

    std::fs::write(root.join("possible"), "0\n").unwrap();
    std::fs::write(root.join("present"), "0\n").unwrap();
    std::fs::write(root.join("online"), "0\n").unwrap();
    std::fs::write(cpu0.join("scaling_driver"), "intel_pstate\n").unwrap();
    std::fs::write(
        cpu0.join("scaling_available_governors"),
        "powersave performance\n",
    )
    .unwrap();
    std::fs::write(cpu0.join("scaling_governor"), "powersave\n").unwrap();
    std::fs::write(cpu0.join("cpuinfo_min_freq"), "800000\n").unwrap();
    std::fs::write(cpu0.join("cpuinfo_max_freq"), "4500000\n").unwrap();
    std::fs::write(cpu0.join("scaling_min_freq"), "800000\n").unwrap();
    std::fs::write(cpu0.join("scaling_max_freq"), "4500000\n").unwrap();
    std::fs::write(pstate.join("no_turbo"), "0\n").unwrap();
    std::fs::write(pstate.join("hwp_dynamic_boost"), "0\n").unwrap();

    let mut worker = CpuWorker::new(root);
    let mut profile = UccProfile::new("w13", "w13");
    profile.cpu.governor = "powersave".into();
    profile.cpu.hwp_dynamic_boost = true;

    worker
        .apply_cpu_profile(&profile)
        .expect("apply intel_pstate profile");
    assert_eq!(
        std::fs::read_to_string(pstate.join("hwp_dynamic_boost"))
            .unwrap()
            .trim(),
        "1"
    );
    assert!(worker.validate_cpu_freq(&profile));

    // External drift resets hwp_dynamic_boost back to 0.
    std::fs::write(pstate.join("hwp_dynamic_boost"), "0\n").unwrap();
    assert!(
        !worker.validate_cpu_freq(&profile),
        "validate_cpu_freq must detect intel_pstate/hwp_dynamic_boost drift"
    );
}

#[test]
fn w14_02_cpu_vendor_read_from_sysfs_handles_proc_cpuinfo_over_64kib() {
    use std::path::{Path, PathBuf};
    use ucc_hardware::detection::CpuVendor;
    use ucc_hardware::traits::{ScopedSysfs, Sysfs};

    struct RemapProcCpuinfo(ScopedSysfs);
    impl Sysfs for RemapProcCpuinfo {
        fn read(&self, path: &Path) -> Result<String, std::io::Error> {
            let rel = path.strip_prefix("/").unwrap_or(path);
            self.0.read(rel)
        }
        fn read_prefix(&self, path: &Path, max_bytes: usize) -> Result<String, std::io::Error> {
            let rel = path.strip_prefix("/").unwrap_or(path);
            self.0.read_prefix(rel, max_bytes)
        }
        fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error> {
            let rel = path.strip_prefix("/").unwrap_or(path);
            self.0.write(rel, content)
        }
        fn exists(&self, path: &Path) -> bool {
            let rel = path.strip_prefix("/").unwrap_or(path);
            self.0.exists(rel)
        }
        fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
            let rel = path.strip_prefix("/").unwrap_or(path);
            self.0.read_dir(rel)
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let proc_dir = tmp.path().join("proc");
    std::fs::create_dir_all(&proc_dir).expect("mkdir proc");
    let mut cpuinfo = String::new();
    let long_flags = "fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 ht syscall nx mmxext fxsr_opt pdpe1gb rdtscp lm constant_tsc rep_good amd_lbr_v2 nopl xtopology nonstop_tsc cpuid extd_apicid aperfmperf rapl pni pclmulqdq monitor ssse3 fma cx16 sse3 sse4_1 sse4_2 movbe popcnt aes xsave avx f16c rdrand avx2 bmi1 bmi2 avx512f avx512dq avx512_ifma avx512cd avx512bw avx512vl avx512_vbmi avx512_vbmi2 gfni vaes vpclmulqdq avx512_vnni avx512_bitalg avx512_vpopcntdq";
    for cpu_id in 0..128u32 {
        cpuinfo.push_str(&format!(
            "processor\t: {cpu_id}\nvendor_id\t: AuthenticAMD\nmodel name\t: AMD Ryzen 9 9955HX\nflags\t\t: {long_flags}\n\n"
        ));
    }
    assert!(
        cpuinfo.len() > 64 * 1024,
        "test /proc/cpuinfo must exceed 64 KiB SysfsRoot full-read cap (len={})",
        cpuinfo.len()
    );
    std::fs::write(proc_dir.join("cpuinfo"), &cpuinfo).expect("write cpuinfo");

    let scoped = ScopedSysfs::with_root(tmp.path());
    // Confirm full read hits the 64 KiB cap (would have caused CpuVendor::Unknown before W14-02).
    assert!(
        scoped.read(Path::new("proc/cpuinfo")).is_err(),
        "full read of >64 KiB /proc/cpuinfo must fail with InvalidData"
    );

    let remapped = RemapProcCpuinfo(scoped);
    assert_eq!(
        CpuVendor::read_from_sysfs(&remapped),
        CpuVendor::Amd,
        "CpuVendor::read_from_sysfs must resolve AuthenticAMD via bounded prefix read"
    );
}

#[test]
fn w14_03_no_turbo_without_intel_pstate_clamps_min_max_and_validates_with_base_frequency() {
    use ucc_core::profile::UccProfile;
    use ucc_hardware::cpu::CpuWorker;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::write(root.join("online"), "0-1").unwrap();
    std::fs::write(root.join("possible"), "0-1").unwrap();
    std::fs::write(root.join("present"), "0-1").unwrap();
    // No intel_pstate/no_turbo node: simulates amd-pstate-epp / cppc_cpufreq with base_frequency.
    for cpu in 0..=1 {
        let base = root.join(format!("cpu{cpu}"));
        std::fs::create_dir_all(base.join("topology")).unwrap();
        std::fs::create_dir_all(base.join("cpufreq")).unwrap();
        if cpu > 0 {
            std::fs::write(base.join("online"), "1").unwrap();
        }
        std::fs::write(base.join("topology/core_id"), cpu.to_string()).unwrap();
        std::fs::write(base.join("topology/thread_siblings_list"), cpu.to_string()).unwrap();
        std::fs::write(base.join("cpufreq/scaling_driver"), "amd-pstate-epp").unwrap();
        std::fs::write(
            base.join("cpufreq/scaling_available_governors"),
            "powersave performance",
        )
        .unwrap();
        std::fs::write(base.join("cpufreq/scaling_governor"), "powersave").unwrap();
        std::fs::write(base.join("cpufreq/cpuinfo_min_freq"), "400000").unwrap();
        std::fs::write(base.join("cpufreq/base_frequency"), "2400000").unwrap();
        std::fs::write(base.join("cpufreq/cpuinfo_max_freq"), "5100000").unwrap();
        std::fs::write(base.join("cpufreq/scaling_min_freq"), "400000").unwrap();
        std::fs::write(base.join("cpufreq/scaling_max_freq"), "5100000").unwrap();
    }

    let mut worker = CpuWorker::new(root);

    // Scenario A: min_freq_khz > base_frequency with no_turbo = true
    let mut profile_a = UccProfile::new("w14_03_a", "W14-03 A");
    profile_a.cpu.no_turbo = true;
    profile_a.cpu.governor = "powersave".to_string();
    profile_a.cpu.min_freq_khz = Some(3_000_000);
    profile_a.cpu.max_freq_khz = Some(4_000_000);

    worker
        .apply_cpu_profile(&profile_a)
        .expect("apply_cpu_profile must clamp min_freq to base_frequency when no_turbo=true");
    assert_eq!(
        std::fs::read_to_string(root.join("cpu0/cpufreq/scaling_min_freq"))
            .unwrap()
            .trim(),
        "2400000"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("cpu0/cpufreq/scaling_max_freq"))
            .unwrap()
            .trim(),
        "2400000"
    );
    assert!(
        worker.validate_cpu_freq(&profile_a),
        "validate_cpu_freq must agree with base_frequency cap when intel_pstate/no_turbo is absent"
    );

    // Scenario B: min_freq_khz <= base_frequency, max_freq_khz > base_frequency with no_turbo = true
    let mut profile_b = UccProfile::new("w14_03_b", "W14-03 B");
    profile_b.cpu.no_turbo = true;
    profile_b.cpu.governor = "powersave".to_string();
    profile_b.cpu.min_freq_khz = Some(800_000);
    profile_b.cpu.max_freq_khz = Some(4_000_000);

    worker
        .apply_cpu_profile(&profile_b)
        .expect("apply_cpu_profile scenario B");
    assert_eq!(
        std::fs::read_to_string(root.join("cpu0/cpufreq/scaling_min_freq"))
            .unwrap()
            .trim(),
        "800000"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("cpu0/cpufreq/scaling_max_freq"))
            .unwrap()
            .trim(),
        "2400000"
    );
    assert!(
        worker.validate_cpu_freq(&profile_b),
        "validate_cpu_freq must not false-fail drift check on scenario B"
    );
}

#[test]
fn w15_01_amd_pstate_epp_writes_and_validates_global_cpufreq_boost() {
    use ucc_core::profile::UccProfile;
    use ucc_hardware::cpu::CpuWorker;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::write(root.join("online"), "0-1").unwrap();
    std::fs::write(root.join("possible"), "0-1").unwrap();
    std::fs::write(root.join("present"), "0-1").unwrap();
    std::fs::create_dir_all(root.join("cpufreq")).unwrap();
    std::fs::write(root.join("cpufreq/boost"), "1").unwrap();

    for cpu in 0..=1 {
        let base = root.join(format!("cpu{cpu}"));
        std::fs::create_dir_all(base.join("topology")).unwrap();
        std::fs::create_dir_all(base.join("cpufreq")).unwrap();
        if cpu > 0 {
            std::fs::write(base.join("online"), "1").unwrap();
        }
        std::fs::write(base.join("topology/core_id"), cpu.to_string()).unwrap();
        std::fs::write(base.join("topology/thread_siblings_list"), cpu.to_string()).unwrap();
        std::fs::write(base.join("cpufreq/scaling_driver"), "amd-pstate-epp").unwrap();
        std::fs::write(
            base.join("cpufreq/scaling_available_governors"),
            "powersave performance",
        )
        .unwrap();
        std::fs::write(base.join("cpufreq/scaling_governor"), "powersave").unwrap();
        std::fs::write(base.join("cpufreq/cpuinfo_min_freq"), "400000").unwrap();
        std::fs::write(base.join("cpufreq/cpuinfo_max_freq"), "5100000").unwrap();
        std::fs::write(base.join("cpufreq/scaling_min_freq"), "400000").unwrap();
        std::fs::write(base.join("cpufreq/scaling_max_freq"), "5100000").unwrap();
    }

    let mut worker = CpuWorker::new(root);

    // Disable boost on amd-pstate-epp via no_turbo = true
    let mut profile_no_turbo = UccProfile::new("w15_01_off", "W15-01 Off");
    profile_no_turbo.cpu.no_turbo = true;
    profile_no_turbo.cpu.governor = "powersave".to_string();
    worker
        .apply_cpu_profile(&profile_no_turbo)
        .expect("apply no_turbo on amd-pstate-epp");
    assert_eq!(
        std::fs::read_to_string(root.join("cpufreq/boost"))
            .unwrap()
            .trim(),
        "0",
        "no_turbo=true on amd-pstate-epp must write 0 to cpufreq/boost"
    );
    assert!(worker.validate_cpu_freq(&profile_no_turbo));

    // Drift on cpufreq/boost must be detected
    std::fs::write(root.join("cpufreq/boost"), "1").unwrap();
    assert!(
        !worker.validate_cpu_freq(&profile_no_turbo),
        "validate_cpu_freq must detect cpufreq/boost drift on amd-pstate-epp"
    );

    // Re-enable boost with explicit max_freq_khz <= cpuinfo_max_freq (amd-pstate has no scaling_available_frequencies)
    std::fs::write(root.join("cpufreq/boost"), "0").unwrap();
    let mut profile_turbo = UccProfile::new("w15_01_on", "W15-01 On");
    profile_turbo.cpu.no_turbo = false;
    profile_turbo.cpu.governor = "powersave".to_string();
    profile_turbo.cpu.max_freq_khz = Some(3_800_000);
    worker
        .apply_cpu_profile(&profile_turbo)
        .expect("apply no_turbo=false with max_freq_khz on amd-pstate-epp");
    assert_eq!(
        std::fs::read_to_string(root.join("cpufreq/boost"))
            .unwrap()
            .trim(),
        "1",
        "no_turbo=false on amd-pstate-epp must re-enable cpufreq/boost even when max_freq_khz < cpuinfo_max_freq"
    );
    assert!(worker.validate_cpu_freq(&profile_turbo));
}

#[test]
fn w15_02_no_turbo_without_explicit_freqs_detects_base_frequency_drift() {
    use ucc_core::profile::UccProfile;
    use ucc_hardware::cpu::CpuWorker;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::write(root.join("online"), "0-1").unwrap();
    std::fs::write(root.join("possible"), "0-1").unwrap();
    std::fs::write(root.join("present"), "0-1").unwrap();

    for cpu in 0..=1 {
        let base = root.join(format!("cpu{cpu}"));
        std::fs::create_dir_all(base.join("topology")).unwrap();
        std::fs::create_dir_all(base.join("cpufreq")).unwrap();
        if cpu > 0 {
            std::fs::write(base.join("online"), "1").unwrap();
        }
        std::fs::write(base.join("topology/core_id"), cpu.to_string()).unwrap();
        std::fs::write(base.join("topology/thread_siblings_list"), cpu.to_string()).unwrap();
        std::fs::write(base.join("cpufreq/scaling_driver"), "amd-pstate-epp").unwrap();
        std::fs::write(
            base.join("cpufreq/scaling_available_governors"),
            "powersave performance",
        )
        .unwrap();
        std::fs::write(base.join("cpufreq/scaling_governor"), "powersave").unwrap();
        std::fs::write(base.join("cpufreq/cpuinfo_min_freq"), "400000").unwrap();
        std::fs::write(base.join("cpufreq/base_frequency"), "2400000").unwrap();
        std::fs::write(base.join("cpufreq/cpuinfo_max_freq"), "5100000").unwrap();
        std::fs::write(base.join("cpufreq/scaling_min_freq"), "400000").unwrap();
        std::fs::write(base.join("cpufreq/scaling_max_freq"), "5100000").unwrap();
    }

    let mut worker = CpuWorker::new(root);
    let mut profile = UccProfile::new("w15_02", "W15-02");
    profile.cpu.no_turbo = true;
    profile.cpu.governor = "powersave".to_string();
    profile.cpu.min_freq_khz = None;
    profile.cpu.max_freq_khz = None;

    worker
        .apply_cpu_profile(&profile)
        .expect("apply no_turbo with None min/max freq");
    assert_eq!(
        std::fs::read_to_string(root.join("cpu0/cpufreq/scaling_max_freq"))
            .unwrap()
            .trim(),
        "2400000"
    );
    assert!(worker.validate_cpu_freq(&profile));

    // Simulate external drift restoring scaling_max_freq above base_frequency
    std::fs::write(root.join("cpu0/cpufreq/scaling_max_freq"), "5100000").unwrap();
    assert!(
        !worker.validate_cpu_freq(&profile),
        "validate_cpu_freq must detect scaling_max_freq drift when no_turbo=true with min/max=None"
    );
}

#[cfg(unix)]
#[test]
fn w15_03_cpufreq_boost_write_error_propagates_and_rolls_back_prev_boost() {
    use ucc_core::profile::UccProfile;
    use ucc_hardware::cpu::CpuWorker;

    // Replacing a sysfs leaf file with a directory forces EISDIR on open(O_WRONLY)
    // deterministically under both non-root and root (CAP_DAC_OVERRIDE).
    let block_writes_as_dir = |path: &std::path::Path| {
        std::fs::remove_file(path).unwrap();
        std::fs::create_dir(path).unwrap();
    };
    let restore_file = |path: &std::path::Path, content: &str| {
        std::fs::remove_dir(path).unwrap();
        std::fs::write(path, content).unwrap();
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::write(root.join("online"), "0").unwrap();
    std::fs::write(root.join("possible"), "0").unwrap();
    std::fs::write(root.join("present"), "0").unwrap();
    std::fs::create_dir_all(root.join("cpufreq")).unwrap();
    let boost_path = root.join("cpufreq/boost");
    std::fs::write(&boost_path, "1").unwrap();

    let base = root.join("cpu0");
    std::fs::create_dir_all(base.join("topology")).unwrap();
    std::fs::create_dir_all(base.join("cpufreq")).unwrap();
    std::fs::write(base.join("topology/core_id"), "0").unwrap();
    std::fs::write(base.join("topology/thread_siblings_list"), "0").unwrap();
    std::fs::write(base.join("cpufreq/scaling_driver"), "amd-pstate-epp").unwrap();
    std::fs::write(
        base.join("cpufreq/scaling_available_governors"),
        "powersave performance",
    )
    .unwrap();
    let gov_path = base.join("cpufreq/scaling_governor");
    std::fs::write(&gov_path, "powersave").unwrap();
    std::fs::write(base.join("cpufreq/cpuinfo_min_freq"), "400000").unwrap();
    std::fs::write(base.join("cpufreq/base_frequency"), "2400000").unwrap();
    std::fs::write(base.join("cpufreq/cpuinfo_max_freq"), "5100000").unwrap();
    std::fs::write(base.join("cpufreq/scaling_min_freq"), "400000").unwrap();
    std::fs::write(base.join("cpufreq/scaling_max_freq"), "5100000").unwrap();

    let mut worker = CpuWorker::new(root);

    // Part A: boost write failure must propagate Err and roll back scaling_max_freq
    block_writes_as_dir(&boost_path);
    let mut profile_a = UccProfile::new("w15_03_a", "W15-03 A");
    profile_a.cpu.no_turbo = true;
    profile_a.cpu.governor = "powersave".to_string();
    let res_a = worker.apply_cpu_profile(&profile_a);
    restore_file(&boost_path, "1");
    assert!(
        res_a.is_err(),
        "cpufreq/boost write error must propagate instead of being silently ignored"
    );
    assert_eq!(
        std::fs::read_to_string(base.join("cpufreq/scaling_max_freq"))
            .unwrap()
            .trim(),
        "5100000",
        "scaling_max_freq must be rolled back when cpufreq/boost write fails"
    );

    // Part B: step-3 reset enables cpufreq/boost; if step-4 governor fails, prev_boost=0 must be restored
    std::fs::write(&boost_path, "0").unwrap();
    block_writes_as_dir(&gov_path);
    let mut profile_b = UccProfile::new("w15_03_b", "W15-03 B");
    profile_b.cpu.no_turbo = false;
    profile_b.cpu.governor = "performance".to_string();
    profile_b.cpu.max_freq_khz = Some(4_000_000);
    let res_b = worker.apply_cpu_profile(&profile_b);
    restore_file(&gov_path, "powersave");
    assert!(res_b.is_err(), "governor write failure must fail apply");
    assert_eq!(
        std::fs::read_to_string(&boost_path).unwrap().trim(),
        "0",
        "rollback_pstate must restore prev_boost=0 after step-3 reset + step-4 governor failure"
    );
}
