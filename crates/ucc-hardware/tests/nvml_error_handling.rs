// SPDX-License-Identifier: GPL-3.0-or-later
use libloading::Library;
use std::process::Command;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use tempfile::TempDir;
use ucc_hardware::{NvidiaPowerGuard, NvmlWrapper};

static NVML_TEST_MUTEX: Mutex<()> = Mutex::new(());
static MOCK_NVML_SO: OnceLock<(TempDir, PathBuf)> = OnceLock::new();

fn compile_mock_nvml(dir: &Path) -> PathBuf {
    let (_, cached_so) = MOCK_NVML_SO.get_or_init(|| {
        let cache_dir = tempfile::tempdir().unwrap();
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let src = manifest_dir.join("../../stand-fixtures/nvml.c");
        let so_path = cache_dir.path().join("libnvidia-ml.so.1");
        let status = Command::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(&src)
            .arg("-o")
            .arg(&so_path)
            .status()
            .expect("cc must be available to compile mock NVML library");
        assert!(status.success(), "failed to compile mock NVML library");
        (cache_dir, so_path)
    });
    let so_path = dir.join("libnvidia-ml.so.1");
    fs::copy(cached_so, &so_path).expect("failed to copy cached mock NVML library");
    so_path
}

fn gpu(root: &Path, id: &str, status: &str) {
    let dev = root.join(id);
    fs::create_dir_all(dev.join("power")).unwrap();
    fs::write(dev.join("vendor"), "0x10de").unwrap();
    fs::write(dev.join("class"), "0x030000").unwrap();
    fs::write(dev.join("power/runtime_status"), status).unwrap();
}

#[test]
fn startup_retry_does_not_leak_nvml_init_reference() {
    let _guard = NVML_TEST_MUTEX.lock().unwrap();
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_mock_nvml(lib_dir.path());
    let lib = unsafe { Library::new(&so_path).unwrap() };
    let refs = unsafe {
        lib.get::<unsafe extern "C" fn() -> u32>(b"nvmlAuditRefCount")
            .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    gpu(dir.path(), "0000:02:00.0", "active");
    std::env::set_var("UCC_AUDIT_FAIL_FIRST_NVML_COUNT", "1");
    let wrapper =
        NvmlWrapper::with_library_path(NvidiaPowerGuard::new(dir.path()), &so_path).unwrap();
    std::env::remove_var("UCC_AUDIT_FAIL_FIRST_NVML_COUNT");
    assert_eq!(wrapper.get_telemetry(0).unwrap().temperature_c, 42);
    drop(wrapper);
    assert_eq!(
        unsafe { refs() },
        0,
        "successful init without matching shutdown"
    );
}

#[test]
fn gpu_guard_does_not_assume_nvml_enumeration_matches_sorted_bdf() {
    let _guard = NVML_TEST_MUTEX.lock().unwrap();
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_mock_nvml(lib_dir.path());
    let lib = unsafe { Library::new(&so_path).unwrap() };
    let count = unsafe {
        lib.get::<unsafe extern "C" fn() -> u32>(b"nvmlAuditSleepingProbes")
            .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    gpu(dir.path(), "0000:02:00.0", "active");
    gpu(dir.path(), "0000:03:00.0", "suspended");
    std::env::set_var("UCC_AUDIT_REVERSED_NVML_INDEX", "1");
    let wrapper =
        NvmlWrapper::with_library_path(NvidiaPowerGuard::new(dir.path()), &so_path).unwrap();
    let _ = wrapper.get_telemetry(0);
    std::env::remove_var("UCC_AUDIT_REVERSED_NVML_INDEX");
    assert_eq!(
        unsafe { count() },
        0,
        "NVML attempted to obtain a handle to the sleeping device"
    );
}
