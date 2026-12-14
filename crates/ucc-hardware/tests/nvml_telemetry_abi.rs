// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(target_os = "linux")]
use std::process::Command;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use ucc_hardware::{NvidiaPowerGuard, NvmlError, NvmlWrapper};

fn write_cached_so(dst: &Path, bytes: &[u8]) {
    std::fs::write(dst, bytes).expect("failed to write cached mock .so");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755))
            .expect("failed to set executable permissions on mock .so");
    }
}

static NVML_AUDIT_MUTEX: Mutex<()> = Mutex::new(());
static MOCK_NVML_SO: OnceLock<Vec<u8>> = OnceLock::new();

fn compile_mock_nvml(dir: &Path) -> PathBuf {
    let cached_bytes = MOCK_NVML_SO.get_or_init(|| {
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
        std::fs::read(&so_path).expect("failed to read compiled mock .so")
    });
    let so_path = dir.join("libnvidia-ml.so.1");
    write_cached_so(&so_path, cached_bytes);
    so_path
}

fn add_gpu(root: &Path, bdf: &str, status: &str) {
    let device = root.join(bdf);
    fs::create_dir_all(device.join("power")).unwrap();
    fs::write(device.join("vendor"), "0x10de").unwrap();
    fs::write(device.join("class"), "0x030000").unwrap();
    fs::write(device.join("power/runtime_status"), status).unwrap();
}

struct EnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, std::ffi::OsString)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            saved.push((*k, std::env::var_os(k)));
            std::env::set_var(k, v);
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, prev) in self.saved.iter().rev() {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[test]
fn another_active_gpu_does_not_allow_probing_suspended_target() {
    let _guard = NVML_AUDIT_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_mock_nvml(lib_dir.path());
    let dir = tempfile::tempdir().unwrap();
    add_gpu(dir.path(), "0000:02:00.0", "active");
    add_gpu(dir.path(), "0000:03:00.0", "suspended");
    let wrapper =
        unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(dir.path()), &so_path) }
            .unwrap();
    assert_eq!(wrapper.get_telemetry(0).unwrap().temperature_c, 42);
    let result = wrapper.get_telemetry(1).map(|t| t.temperature_c);
    assert!(matches!(result, Err(NvmlError::GpuSuspended)), "{result:?}");
}

#[test]
fn transient_device_enumeration_failure_recovers() {
    let _guard = NVML_AUDIT_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_mock_nvml(lib_dir.path());
    let dir = tempfile::tempdir().unwrap();
    add_gpu(dir.path(), "0000:02:00.0", "active");
    let _env = EnvGuard::set(&[("UCC_AUDIT_FAIL_FIRST_NVML_COUNT", "1".into())]);
    let wrapper =
        unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(dir.path()), &so_path) };
    drop(_env);
    let wrapper = wrapper.unwrap();
    assert_eq!(
        wrapper.get_telemetry(0).map(|t| t.temperature_c).unwrap(),
        42
    );
}
