// SPDX-License-Identifier: GPL-3.0-or-later
use std::process::Command;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use tempfile::TempDir;
use ucc_hardware::{NvidiaPowerGuard, NvmlError, NvmlWrapper};

static NVML_AUDIT_MUTEX: Mutex<()> = Mutex::new(());
static MOCK_NVML_SO: OnceLock<(TempDir, PathBuf)> = OnceLock::new();

fn compile_mock_nvml(dir: &Path) -> PathBuf {
    let (_, cached_so) = MOCK_NVML_SO.get_or_init(|| {
        let cache_dir = tempfile::tempdir().unwrap();
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let src = manifest_dir
            .join("../../stand-fixtures/nvml.c")
            .canonicalize()
            .expect("stand-fixtures/nvml.c must exist");
        let wrapper = cache_dir.path().join("nvml_with_flags_wrapper.c");
        fs::write(
            &wrapper,
            format!(
                "#include \"{}\"\nunsigned int nvmlInitWithFlags(unsigned int flags) {{ (void)flags; return nvmlInit_v2(); }}\n",
                src.display()
            ),
        )
        .expect("write wrapper");
        let so_path = cache_dir.path().join("libnvidia-ml.so.1");
        let status = Command::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(&wrapper)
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

fn add_gpu(root: &Path, bdf: &str, status: &str) {
    let device = root.join(bdf);
    fs::create_dir_all(device.join("power")).unwrap();
    fs::write(device.join("vendor"), "0x10de").unwrap();
    fs::write(device.join("class"), "0x030000").unwrap();
    fs::write(device.join("power/runtime_status"), status).unwrap();
}

#[test]
fn another_active_gpu_does_not_allow_probing_suspended_target() {
    let _guard = NVML_AUDIT_MUTEX.lock().unwrap();
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_mock_nvml(lib_dir.path());
    let dir = tempfile::tempdir().unwrap();
    add_gpu(dir.path(), "0000:02:00.0", "active");
    add_gpu(dir.path(), "0000:03:00.0", "suspended");
    let wrapper =
        NvmlWrapper::with_library_path(NvidiaPowerGuard::new(dir.path()), &so_path).unwrap();
    assert_eq!(wrapper.get_telemetry(0).unwrap().temperature_c, 42);
    let result = wrapper.get_telemetry(1).map(|t| t.temperature_c);
    assert!(matches!(result, Err(NvmlError::GpuSuspended)), "{result:?}");
}

#[test]
fn transient_device_enumeration_failure_recovers() {
    let _guard = NVML_AUDIT_MUTEX.lock().unwrap();
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_mock_nvml(lib_dir.path());
    let dir = tempfile::tempdir().unwrap();
    add_gpu(dir.path(), "0000:02:00.0", "active");
    std::env::set_var("UCC_AUDIT_FAIL_FIRST_NVML_COUNT", "1");
    let wrapper = NvmlWrapper::with_library_path(NvidiaPowerGuard::new(dir.path()), &so_path);
    std::env::remove_var("UCC_AUDIT_FAIL_FIRST_NVML_COUNT");
    let wrapper = wrapper.unwrap();
    assert_eq!(
        wrapper.get_telemetry(0).map(|t| t.temperature_c).unwrap(),
        42
    );
}
