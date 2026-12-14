// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]
use std::fs;
use ucc_hardware::nvml::{GpuRuntimeStatus, NvidiaPowerGuard, NVIDIA_PCI_VENDOR_ID};

#[test]
fn test_nvidia_power_guard_suspended() {
    let temp_dir = tempfile::tempdir().unwrap();
    let dev_dir = temp_dir.path().join("0000:01:00.0");
    let power_dir = dev_dir.join("power");
    fs::create_dir_all(&power_dir).unwrap();

    // Create vendor, class, and runtime_status files
    fs::write(
        dev_dir.join("vendor"),
        format!("{}\n", NVIDIA_PCI_VENDOR_ID),
    )
    .unwrap();
    fs::write(dev_dir.join("class"), "0x030000\n").unwrap();
    fs::write(power_dir.join("runtime_status"), "suspended\n").unwrap();

    let guard = NvidiaPowerGuard::new(temp_dir.path());
    let devices = guard.find_nvidia_devices().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(
        guard.get_runtime_status(&devices[0]),
        GpuRuntimeStatus::Suspended
    );
    assert!(!guard.is_dgpu_awake()); // Guard must block query to preserve sleep!
}

#[test]
fn test_nvidia_power_guard_active() {
    let temp_dir = tempfile::tempdir().unwrap();
    let dev_dir = temp_dir.path().join("0000:01:00.0");
    let power_dir = dev_dir.join("power");
    fs::create_dir_all(&power_dir).unwrap();

    fs::write(
        dev_dir.join("vendor"),
        format!("{}\n", NVIDIA_PCI_VENDOR_ID),
    )
    .unwrap();
    fs::write(dev_dir.join("class"), "0x030000\n").unwrap();
    fs::write(power_dir.join("runtime_status"), "active\n").unwrap();

    let guard = NvidiaPowerGuard::new(temp_dir.path());
    let devices = guard.find_nvidia_devices().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(
        guard.get_runtime_status(&devices[0]),
        GpuRuntimeStatus::Active
    );
    assert!(guard.is_dgpu_awake()); // Awake, safe to query!
}

#[test]
fn test_nvidia_power_guard_no_nvidia_gpu() {
    let temp_dir = tempfile::tempdir().unwrap();
    let dev_dir = temp_dir.path().join("0000:00:02.0"); // Intel iGPU
    fs::create_dir_all(&dev_dir).unwrap();
    fs::write(dev_dir.join("vendor"), "0x8086\n").unwrap();

    let guard = NvidiaPowerGuard::new(temp_dir.path());
    let devices = guard.find_nvidia_devices().unwrap();
    assert_eq!(devices.len(), 0);
    assert!(!guard.is_dgpu_awake());
}

#[test]
fn test_nvidia_power_guard_rejects_parent_dir_and_external_paths() {
    use std::path::Path;

    let temp_dir = tempfile::tempdir().unwrap();
    let pci_root = temp_dir.path().join("pci");
    let dev_dir = pci_root.join("0000:01:00.0");
    fs::create_dir_all(dev_dir.join("power")).unwrap();
    fs::write(
        dev_dir.join("vendor"),
        format!("{}\n", NVIDIA_PCI_VENDOR_ID),
    )
    .unwrap();
    fs::write(dev_dir.join("class"), "0x030000\n").unwrap();
    fs::write(dev_dir.join("power/runtime_status"), "active\n").unwrap();

    let outside_dir = temp_dir.path().join("outside");
    fs::create_dir_all(outside_dir.join("power")).unwrap();
    fs::write(outside_dir.join("power/runtime_status"), "active\n").unwrap();

    let guard = NvidiaPowerGuard::new(&pci_root);

    // Valid path inside sysfs_pci_root succeeds.
    assert_eq!(guard.get_runtime_status(&dev_dir), GpuRuntimeStatus::Active);

    // ParentDir traversal (`..`) fails closed to Unknown even if it lands inside or outside root.
    assert_eq!(
        guard.get_runtime_status(&pci_root.join("0000:01:00.0/../0000:01:00.0")),
        GpuRuntimeStatus::Unknown
    );
    assert_eq!(
        guard.get_runtime_status(&pci_root.join("../outside")),
        GpuRuntimeStatus::Unknown
    );

    // External paths outside sysfs_pci_root fail closed to Unknown without host I/O.
    assert_eq!(
        guard.get_runtime_status(&outside_dir),
        GpuRuntimeStatus::Unknown
    );
    assert_eq!(
        guard.get_runtime_status(Path::new("/etc/passwd")),
        GpuRuntimeStatus::Unknown
    );
}

#[cfg(unix)]
#[test]
fn test_nvidia_power_guard_fifo_runtime_status_fails_closed_nonblocking() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let dev_dir = temp_dir.path().join("0000:01:00.0");
    let power_dir = dev_dir.join("power");
    fs::create_dir_all(&power_dir).unwrap();
    fs::write(
        dev_dir.join("vendor"),
        format!("{}\n", NVIDIA_PCI_VENDOR_ID),
    )
    .unwrap();
    fs::write(dev_dir.join("class"), "0x030000\n").unwrap();

    let fifo_path = power_dir.join("runtime_status");
    let c_path = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

    let guard = NvidiaPowerGuard::new(temp_dir.path());
    assert_eq!(
        guard.get_runtime_status(&dev_dir),
        GpuRuntimeStatus::Unknown
    );
    assert!(!guard.is_dgpu_awake());
}
