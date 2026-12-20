// SPDX-License-Identifier: GPL-3.0-or-later
use std::path::Path;
use std::time::Duration;
use ucc_hardware::ioctl::requests;
use ucc_hardware::*;

#[test]
fn test_mock_hardware_io_write_journal_and_reads() {
    let hw = MockHardwareIo::new();
    assert!(hw.is_available());

    // Configure reads
    hw.set_i32_read(requests::R_UW_FANS_MIN_SPEED, 25);
    hw.set_i32_read(requests::R_UW_FANS_OFF_AVAILABLE, 1);
    hw.set_str_read(requests::R_MOD_VERSION, "0.3.0");

    assert_eq!(hw.read_i32(requests::R_UW_FANS_MIN_SPEED).unwrap(), 25);
    assert_eq!(hw.read_i32(requests::R_UW_FANS_OFF_AVAILABLE).unwrap(), 1);
    assert_eq!(hw.read_str(requests::R_MOD_VERSION, 20).unwrap(), "0.3.0");

    // Initially no writes in journal
    assert!(hw.journal().is_empty());

    // Perform writes
    hw.write_i32(requests::W_UW_FANSPEED, 70).unwrap();
    hw.call_none(requests::W_UW_FANAUTO).unwrap();

    let journal = hw.journal();
    assert_eq!(journal.len(), 2);
    match &journal[0] {
        HardwareIoWrite::WriteI32 { request, val, .. } => {
            assert_eq!(*request, requests::W_UW_FANSPEED);
            assert_eq!(*val, 70);
        }
        _ => panic!("Expected WriteI32"),
    }
    match &journal[1] {
        HardwareIoWrite::CallNone { request, .. } => {
            assert_eq!(*request, requests::W_UW_FANAUTO);
        }
        _ => panic!("Expected CallNone"),
    }

    // Test error injection
    hw.set_error(requests::W_UW_FANSPEED);
    assert!(hw.write_i32(requests::W_UW_FANSPEED, 80).is_err());
    // Journal should not have recorded the failed write
    assert_eq!(hw.journal().len(), 2);

    // Test unavailable hardware
    hw.set_available(false);
    assert!(!hw.is_available());
    assert!(matches!(
        hw.read_i32(requests::R_UW_FANS_MIN_SPEED),
        Err(IoctlError::DeviceUnavailable)
    ));
}

#[test]
fn test_mock_sysfs_write_journal_and_isolation() {
    let sysfs = MockSysfs::new();
    let dmi_vendor_path = Path::new("/sys/class/dmi/id/sys_vendor");
    let governor_path = Path::new("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");

    // File not found initially
    assert!(!sysfs.exists(dmi_vendor_path));
    assert!(sysfs.read(dmi_vendor_path).is_err());

    // Set file
    sysfs.set_file(dmi_vendor_path, "TUXEDO");
    assert!(sysfs.exists(dmi_vendor_path));
    assert_eq!(sysfs.read(dmi_vendor_path).unwrap(), "TUXEDO");

    // Write to sysfs node
    assert!(sysfs.journal().is_empty());
    sysfs.write(governor_path, "performance").unwrap();
    assert_eq!(sysfs.read(governor_path).unwrap(), "performance");

    let journal = sysfs.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0].path, governor_path);
    assert_eq!(journal[0].content, "performance");

    // Test write error injection (permission denied simulation)
    sysfs.set_write_error(governor_path);
    assert!(sysfs.write(governor_path, "powersave").is_err());
    // Journal still has only 1 successful write
    assert_eq!(sysfs.journal().len(), 1);
}

#[test]
fn test_mock_process_runner_journal_and_matching() {
    let runner = MockProcessRunner::new();

    runner.set_response(
        "prime-select",
        &["query"],
        ProcessOutput::success("on-demand\n"),
    );
    runner.set_response(
        "prime-select",
        &["nvidia"],
        ProcessOutput::success("Set graphics profile to nvidia\n"),
    );

    let q = runner.run("prime-select", &["query"]).unwrap();
    assert_eq!(q.status_code, 0);
    assert_eq!(q.stdout.trim(), "on-demand");

    let set = runner.run("prime-select", &["nvidia"]).unwrap();
    assert_eq!(set.status_code, 0);

    let journal = runner.journal();
    assert_eq!(journal.len(), 2);
    assert_eq!(journal[0].program, "prime-select");
    assert_eq!(journal[0].args, vec!["query"]);
    assert_eq!(journal[1].args, vec!["nvidia"]);

    // Unconfigured command fails
    assert!(runner.run("unexpected_cmd", &[]).is_err());
}

#[test]
fn test_mock_clock_determinism() {
    let clock = MockClock::new();
    let t0 = clock.now();
    assert_eq!(clock.elapsed_since(t0), Duration::from_secs(0));

    clock.advance(Duration::from_millis(500));
    assert_eq!(clock.elapsed_since(t0), Duration::from_millis(500));

    clock.advance(Duration::from_secs(2));
    assert_eq!(clock.elapsed_since(t0), Duration::from_millis(2500));
}

#[test]
fn test_mock_gpu_backend_and_write_journal() {
    let gpu = MockGpuBackend::new();
    assert!(!gpu.is_suspended());

    gpu.set_telemetry(GpuTelemetry {
        temperature_c: 55,
        fan_speed_percent: Some(40),
        power_usage_mw: Some(35000),
        memory_used_bytes: Some(1024 * 1024 * 512),
        memory_total_bytes: Some(1024 * 1024 * 8192),
        gpu_utilization_percent: Some(25),
        memory_utilization_percent: Some(10),
        is_suspended: false,
    });

    let telem = gpu.get_telemetry().unwrap();
    assert_eq!(telem.temperature_c, 55);
    assert_eq!(telem.power_usage_mw, Some(35000));

    // Power mutations
    gpu.set_power_limit(115).unwrap();
    gpu.set_power_offset(15).unwrap();

    let journal = gpu.journal();
    assert_eq!(journal.len(), 2);
    assert_eq!(
        journal[0],
        GpuWrite::SetPowerLimit {
            watts: 115,
            timestamp: journal[0].timestamp()
        }
    );
    assert_eq!(
        journal[1],
        GpuWrite::SetPowerOffset {
            offset_watts: 15,
            timestamp: journal[1].timestamp()
        }
    );

    // D3cold suspended GPU blocks queries
    gpu.set_suspended(true);
    assert!(gpu.is_suspended());
    assert!(matches!(gpu.get_telemetry(), Err(NvmlError::GpuSuspended)));
    assert!(matches!(
        gpu.set_power_limit(100),
        Err(NvmlError::GpuSuspended)
    ));
}

trait TimestampExtract {
    fn timestamp(&self) -> std::time::Instant;
}
impl TimestampExtract for GpuWrite {
    fn timestamp(&self) -> std::time::Instant {
        match self {
            Self::SetPowerLimit { timestamp, .. } => *timestamp,
            Self::SetPowerOffset { timestamp, .. } => *timestamp,
        }
    }
}

#[test]
fn mock_sysfs_nested_dirs_missing_paths_and_write_journal() {
    use std::collections::HashSet;
    use std::io::ErrorKind;
    use std::path::PathBuf;

    let sysfs = MockSysfs::new();
    let root = PathBuf::from("sys")
        .join("devices")
        .join("system")
        .join("cpu");
    let cpu0 = root.join("cpu0");
    let cpu1 = root.join("cpu1");
    let cpu0_cpufreq = cpu0.join("cpufreq");
    let cpu0_gov = cpu0_cpufreq.join("scaling_governor");
    let cpu0_max = cpu0_cpufreq.join("scaling_max_freq");
    let cpu1_gov = cpu1.join("cpufreq").join("scaling_governor");
    let missing_dir = root.join("cpu99");
    let missing_file = cpu0_cpufreq.join("missing_attr");

    // Empty mock sysfs reports missing paths cleanly.
    assert!(!sysfs.exists(&root));
    assert!(!sysfs.exists(&cpu0_gov));
    assert_eq!(
        sysfs.read(&cpu0_gov).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        sysfs.read_dir(&missing_dir).unwrap_err().kind(),
        ErrorKind::NotFound
    );

    // Seed nested directory hierarchy and verify immediate-child deduplication in read_dir.
    sysfs.set_file(&cpu0_gov, "schedutil");
    sysfs.set_file(&cpu0_max, "4500000");
    sysfs.set_file(&cpu1_gov, "powersave");

    assert!(sysfs.exists(&cpu0_gov));
    assert!(sysfs.exists(&cpu0_max));
    assert!(!sysfs.exists(&missing_file));
    // Implicit parent directories exist in MockSysfs::exists (matching RealSysfs::exists).
    assert!(sysfs.exists(&root));
    assert!(!sysfs.exists(&missing_dir));

    let root_entries: HashSet<PathBuf> = sysfs.read_dir(&root).unwrap().into_iter().collect();
    assert_eq!(root_entries, HashSet::from([cpu0.clone(), cpu1.clone()]));

    let cpu0_entries: HashSet<PathBuf> = sysfs.read_dir(&cpu0).unwrap().into_iter().collect();
    assert_eq!(cpu0_entries, HashSet::from([cpu0_cpufreq.clone()]));

    let cpufreq_entries: HashSet<PathBuf> =
        sysfs.read_dir(&cpu0_cpufreq).unwrap().into_iter().collect();
    assert_eq!(
        cpufreq_entries,
        HashSet::from([cpu0_gov.clone(), cpu0_max.clone()])
    );

    // Read error injection returns PermissionDenied without deleting the file.
    sysfs.set_read_error(&cpu0_gov);
    assert_eq!(
        sysfs.read(&cpu0_gov).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(sysfs.get_file(&cpu0_gov).as_deref(), Some("schedutil"));

    // Write error injection returns PermissionDenied and leaves file + journal untouched.
    sysfs.set_write_error(&cpu0_max);
    assert_eq!(
        sysfs.write(&cpu0_max, "3000000").unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(sysfs.get_file(&cpu0_max).as_deref(), Some("4500000"));
    assert!(sysfs.journal().is_empty());

    // Successful writes update backing storage and append to the shared write journal.
    let journal_handle = sysfs.journal_ref();
    sysfs.write(&cpu0_gov, "performance").unwrap();
    sysfs.write(&missing_file, "1").unwrap();
    assert_eq!(sysfs.get_file(&cpu0_gov).as_deref(), Some("performance"));
    assert_eq!(sysfs.read(&missing_file).unwrap(), "1");
    assert_eq!(journal_handle.lock().unwrap().len(), 2);
    assert_eq!(sysfs.journal()[0].path, cpu0_gov);
    assert_eq!(sysfs.journal()[0].content, "performance");
    assert_eq!(sysfs.journal()[1].path, missing_file);
    assert_eq!(sysfs.journal()[1].content, "1");

    // Removing the only file under cpu1 removes cpu1 from root read_dir and makes cpu1 NotFound.
    assert_eq!(sysfs.remove_file(&cpu1_gov).as_deref(), Some("powersave"));
    assert!(!sysfs.exists(&cpu1_gov));
    assert_eq!(
        sysfs.read(&cpu1_gov).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        sysfs.read_dir(&cpu1).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    let remaining_root: HashSet<PathBuf> = sysfs.read_dir(&root).unwrap().into_iter().collect();
    assert_eq!(remaining_root, HashSet::from([cpu0]));

    // Clearing journal empties recorded writes while preserving stored files.
    sysfs.clear_journal();
    assert!(sysfs.journal().is_empty());
    assert!(sysfs.exists(&missing_file));
}

#[test]
fn test_scoped_sysfs_normalizes_root_prefixed_and_virtual_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let pci_dir = tmp.path().join("sys/bus/pci/devices/pci_01_00_0");
    std::fs::create_dir_all(&pci_dir).unwrap();
    let vendor = pci_dir.join("vendor");
    std::fs::write(&vendor, "0x10de\n").unwrap();

    let scoped = ScopedSysfs::with_root(tmp.path());

    // Root-prefixed path returned/constructed via tmp.path()
    assert!(scoped.exists(&vendor));
    let entries = scoped
        .read_dir(&tmp.path().join("sys/bus/pci/devices"))
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(scoped.read(&entries[0].join("vendor")).unwrap(), "0x10de");

    // Virtual /sys/... path mapped under tmp.path()
    let virtual_vendor = Path::new("/sys/bus/pci/devices/pci_01_00_0/vendor");
    assert!(scoped.exists(virtual_vendor));
    assert_eq!(scoped.read(virtual_vendor).unwrap(), "0x10de");
    scoped.write(virtual_vendor, "0x8086").unwrap();
    assert_eq!(scoped.read(&vendor).unwrap(), "0x8086");

    // Parent directory traversal remains rejected
    let escape = tmp.path().join("sys/../etc/passwd");
    assert_eq!(
        scoped.read(&escape).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
}

#[test]
fn test_real_process_runner_rejects_unlisted_and_relative_paths() {
    use std::io::ErrorKind;

    let runner = RealProcessRunner::default();

    // Relative path is rejected before spawn on all platforms.
    let rel_err = runner.run("nvidia-smi", &["--version"]).unwrap_err();
    assert_eq!(rel_err.kind(), ErrorKind::InvalidInput);

    // Unlisted absolute path (/bin/true on Unix, cmd.exe on Windows) is rejected with PermissionDenied.
    #[cfg(unix)]
    {
        let err = runner.run("/bin/true", &[]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);

        let arbitrary = runner.run("/tmp/evil-nvidia-smi", &[]).unwrap_err();
        assert_eq!(arbitrary.kind(), ErrorKind::PermissionDenied);

        // Empty explicit allowlist denies even default trusted paths.
        let strict = RealProcessRunner::with_allowlist(&[]);
        let denied = strict.run("/usr/bin/nvidia-smi", &[]).unwrap_err();
        assert_eq!(denied.kind(), ErrorKind::PermissionDenied);
    }

    #[cfg(windows)]
    {
        let err = runner.run(r"C:\Windows\System32\cmd.exe", &[]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);

        let unix_path = runner.run("/bin/true", &[]).unwrap_err();
        assert_eq!(unix_path.kind(), ErrorKind::InvalidInput);
    }
}
