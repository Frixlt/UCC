// SPDX-License-Identifier: GPL-3.0-or-later
use libloading::Library;
use std::process::Command;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use ucc_hardware::{NvidiaPowerGuard, NvmlWrapper, SysfsRoot};

fn write_cached_so(dst: &Path, bytes: &[u8]) {
    std::fs::write(dst, bytes).expect("failed to write cached mock .so");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755))
            .expect("failed to set executable permissions on mock .so");
    }
}

static E16_TEST_MUTEX: Mutex<()> = Mutex::new(());
static EXTRA_NVML_INDEX_SO: OnceLock<Vec<u8>> = OnceLock::new();
static EXTRA_NVML_BDF_SO: OnceLock<Vec<u8>> = OnceLock::new();
static OPEN_ANCESTOR_SO: OnceLock<Vec<u8>> = OnceLock::new();

fn compile_extra_nvml(dir: &Path, with_bdf: bool) -> PathBuf {
    let cache = if with_bdf {
        &EXTRA_NVML_BDF_SO
    } else {
        &EXTRA_NVML_INDEX_SO
    };
    let cached_bytes = cache.get_or_init(|| {
        let cache_dir = tempfile::tempdir().unwrap();
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let src = manifest_dir.join("../../extra-fixtures/nvml.c");
        let so_path = cache_dir.path().join("libnvidia-ml.so.1");
        let mut cmd = Command::new("cc");
        if with_bdf {
            cmd.arg("-DAUDIT_WITH_BDF");
        }
        let status = cmd
            .args(["-shared", "-fPIC"])
            .arg(&src)
            .arg("-o")
            .arg(&so_path)
            .status()
            .expect("cc must be available");
        assert!(status.success(), "failed to compile extra-fixtures/nvml.c");
        std::fs::read(&so_path).expect("failed to read compiled mock .so")
    });
    let so_path = dir.join("libnvidia-ml.so.1");
    write_cached_so(&so_path, cached_bytes);
    so_path
}

fn compile_open_ancestor(dir: &Path) -> PathBuf {
    let cached_bytes = OPEN_ANCESTOR_SO.get_or_init(|| {
        let cache_dir = tempfile::tempdir().unwrap();
        let src =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extra-fixtures/open-ancestor.c");
        let so_path = cache_dir.path().join("open-ancestor.so");
        let cc_status = Command::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(&src)
            .args(["-ldl", "-o"])
            .arg(&so_path)
            .status()
            .expect("cc must be available");
        assert!(cc_status.success(), "failed to compile open-ancestor.c");
        std::fs::read(&so_path).expect("failed to read compiled mock .so")
    });
    let so_path = dir.join("open-ancestor.so");
    write_cached_so(&so_path, cached_bytes);
    so_path
}

fn gpu(root: &Path, bdf: &str, status: &str) -> PathBuf {
    let device = root.join(bdf);
    fs::create_dir_all(device.join("power")).unwrap();
    fs::write(device.join("vendor"), "0x10de").unwrap();
    fs::write(device.join("class"), "0x030000").unwrap();
    fs::write(device.join("power/runtime_status"), status).unwrap();
    device
}

fn counter(lib: &Library, symbol: &[u8]) -> u32 {
    unsafe { lib.get::<unsafe extern "C" fn() -> u32>(symbol).unwrap()() }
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
fn index_only_driver_does_not_guess_reversed_order() {
    let _lock = E16_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_extra_nvml(lib_dir.path(), false);
    let lib = unsafe { Library::new(&so_path).unwrap() };
    assert!(unsafe { lib.get::<unsafe extern "C" fn() -> u32>(b"nvmlAuditBdfCalls") }.is_err());
    let dir = tempfile::tempdir().unwrap();
    gpu(dir.path(), "0000:02:00.0", "active");
    gpu(dir.path(), "0000:03:00.0", "suspended");
    let _env = EnvGuard::set(&[("UCC_E16_FIXTURE_FORWARD_ORDER", "1".into())]);
    let wrapper =
        unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(dir.path()), &so_path) }
            .unwrap();
    let result = wrapper.get_telemetry(0).map(|sample| sample.temperature_c);
    drop(_env);
    assert_eq!(counter(&lib, b"nvmlAuditSleepingProbes"), 0, "{result:?}");
}

#[test]
fn bdf_lookup_failure_never_writes_to_an_unidentified_gpu() {
    let _lock = E16_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_extra_nvml(lib_dir.path(), true);
    let lib = unsafe { Library::new(&so_path).unwrap() };
    assert_eq!(counter(&lib, b"nvmlAuditBdfCalls"), 0);
    let dir = tempfile::tempdir().unwrap();
    gpu(dir.path(), "0000:02:00.0", "active");
    gpu(dir.path(), "0000:03:00.0", "suspended");
    let _env = EnvGuard::set(&[
        ("UCC_E16_FIXTURE_FORWARD_ORDER", "1".into()),
        ("UCC_E16_FIXTURE_REFUSE_BDF", "1".into()),
    ]);
    let wrapper =
        unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(dir.path()), &so_path) }
            .unwrap();
    let result = wrapper.set_power_limit(0, 45_000);
    drop(_env);
    assert_eq!(counter(&lib, b"nvmlAuditBdfCalls"), 1);
    assert!(
        result.is_err() && counter(&lib, b"nvmlAuditSleepingProbes") == 0,
        "{result:?}"
    );
}

#[test]
fn bdf_lookup_keeps_the_identity_checked_before_enumeration() {
    let _lock = E16_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_extra_nvml(lib_dir.path(), true);
    let lib = unsafe { Library::new(&so_path).unwrap() };
    assert_eq!(counter(&lib, b"nvmlAuditBdfCalls"), 0);
    let dir = tempfile::tempdir().unwrap();
    let pci = dir.path().join("pci");
    let incoming = dir.path().join("incoming");
    let active = gpu(&pci, "0000:03:00.0", "suspended");
    let new_gpu = gpu(&incoming, "0000:02:00.0", "suspended");
    let target = pci.join("0000:02:00.0");
    let wrapper =
        unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(&pci), &so_path) }.unwrap();
    fs::write(active.join("power/runtime_status"), "active").unwrap();
    let _env = EnvGuard::set(&[
        (
            "UCC_E16_FIXTURE_HOTPLUG_FROM",
            new_gpu.as_os_str().to_os_string(),
        ),
        (
            "UCC_E16_FIXTURE_HOTPLUG_TO",
            target.as_os_str().to_os_string(),
        ),
    ]);
    let result = wrapper.get_telemetry(0).map(|sample| sample.temperature_c);
    drop(_env);
    assert!(
        target.exists(),
        "fixture must insert a new PCI device during enumeration"
    );
    assert_eq!(counter(&lib, b"nvmlAuditSleepingProbes"), 0, "{result:?}");
}

#[test]
fn root_replacement_cannot_authorize_an_external_file() {
    let _lock = E16_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    if std::env::var_os("UCC_PRELOAD_CHILD").is_none() {
        let preload_dir = tempfile::tempdir().unwrap();
        let so_path = compile_open_ancestor(preload_dir.path());

        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .env("LD_PRELOAD", &so_path)
            .env("UCC_PRELOAD_CHILD", "1")
            .args([
                "--exact",
                "root_replacement_cannot_authorize_an_external_file",
                "--nocapture",
            ])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "preload child did not pass 1 test for root_replacement_cannot_authorize_an_external_file:\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let outside = dir.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(root.join("node"), "inside").unwrap();
    let external = outside.join("node");
    fs::write(&external, "outside original").unwrap();
    std::env::set_var("UCC_E1_SWAP_ANCESTOR", &root);
    std::env::set_var("UCC_E1_SWAP_OPEN_PATH", root.join("node"));
    std::env::set_var("UCC_E1_SWAP_DESTINATION", &outside);
    let result = SysfsRoot::custom(&root).write_string("/node", "changed");
    for key in [
        "UCC_E1_SWAP_ANCESTOR",
        "UCC_E1_SWAP_OPEN_PATH",
        "UCC_E1_SWAP_DESTINATION",
    ] {
        std::env::remove_var(key);
    }
    assert!(
        fs::symlink_metadata(&root)
            .map(|m| m.is_symlink())
            .unwrap_or(false),
        "LD_PRELOAD open-ancestor fixture must swap root to a symlink"
    );
    assert!(
        result.is_err(),
        "swapped symlink write must be rejected: {result:?}"
    );
    assert_eq!(
        fs::read_to_string(external).unwrap(),
        "outside original",
        "{result:?}"
    );
}

static INDEX_ONLY_INIT_FLAGS_HOTPLUG_SO: OnceLock<Vec<u8>> = OnceLock::new();

fn compile_index_only_init_flags_hotplug_nvml(dir: &Path) -> PathBuf {
    let cached_bytes = INDEX_ONLY_INIT_FLAGS_HOTPLUG_SO.get_or_init(|| {
        let cache_dir = tempfile::tempdir().unwrap();
        let src_path = cache_dir.path().join("index_only_init_flags_hotplug.c");
        let so_path = cache_dir.path().join("libnvidia-ml.so.1");
        let c_code = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>

static unsigned int count_calls = 0;

unsigned int nvmlInit_v2(void) {
    const char *from = getenv("UCC_R8_HOTPLUG_FROM");
    const char *to = getenv("UCC_R8_HOTPLUG_TO");
    if (from && to) {
        (void)rename(from, to);
    }
    return 0;
}
unsigned int nvmlInitWithFlags(unsigned int flags) {
    (void)flags;
    return 0;
}
unsigned int nvmlShutdown(void) { return 0; }
unsigned int nvmlDeviceGetCount_v2(unsigned int *count) {
    count_calls++;
    *count = 1;
    return 0;
}
unsigned int nvmlDeviceGetHandleByIndex_v2(unsigned int idx, void **dev) {
    (void)idx;
    *dev = (void *)0x1;
    return 0;
}
unsigned int nvmlDeviceGetName(void *dev, char *name, unsigned int len) {
    (void)dev;
    snprintf(name, len, "MockGPU");
    return 0;
}
unsigned int nvmlDeviceGetTemperature(void *dev, unsigned int sensor, unsigned int *temp) {
    (void)dev; (void)sensor; *temp = 42; return 0;
}
unsigned int nvmlDeviceGetPowerUsage(void *dev, unsigned int *power) {
    (void)dev; *power = 15000; return 0;
}
unsigned int nvmlDeviceGetPowerManagementLimitConstraints(void *dev, unsigned int *min_l, unsigned int *max_l) {
    (void)dev; *min_l = 15000; *max_l = 150000; return 0;
}
unsigned int nvmlDeviceGetPowerManagementLimit(void *dev, unsigned int *limit) {
    (void)dev; *limit = 100000; return 0;
}
unsigned int nvmlDeviceSetPowerManagementLimit(void *dev, unsigned int limit) {
    (void)dev; (void)limit; return 0;
}
unsigned int nvmlDeviceGetEnforcedPowerLimit(void *dev, unsigned int *limit) {
    (void)dev; *limit = 100000; return 0;
}
unsigned int nvmlDeviceGetMemoryInfo(void *dev, void *mem) {
    (void)dev; memset(mem, 0, 24); return 0;
}
unsigned int nvmlDeviceGetUtilizationRates(void *dev, void *util) {
    (void)dev; memset(util, 0, 8); return 0;
}
unsigned int nvmlAuditCountCalls(void) { return count_calls; }
"#;
        fs::write(&src_path, c_code).unwrap();
        let status = Command::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(&src_path)
            .arg("-o")
            .arg(&so_path)
            .status()
            .expect("cc must be available");
        assert!(
            status.success(),
            "failed to compile index_only_init_flags_hotplug.c"
        );
        std::fs::read(&so_path).expect("failed to read compiled mock .so")
    });
    let so_path = dir.join("libnvidia-ml.so.1");
    write_cached_so(&so_path, cached_bytes);
    so_path
}

#[test]
fn index_only_init_hotplug_suspended_gpu_fails_closed_without_livelock() {
    let _lock = E16_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_index_only_init_flags_hotplug_nvml(lib_dir.path());
    let lib = unsafe { Library::new(&so_path).unwrap() };
    let dir = tempfile::tempdir().unwrap();
    let pci = dir.path().join("pci");
    let incoming = dir.path().join("incoming");
    let active = gpu(&pci, "0000:03:00.0", "suspended");
    let new_gpu = gpu(&incoming, "0000:02:00.0", "suspended");
    let target = pci.join("0000:02:00.0");
    let wrapper =
        unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(&pci), &so_path) }.unwrap();
    fs::write(active.join("power/runtime_status"), "active").unwrap();
    let _env = EnvGuard::set(&[
        ("UCC_R8_HOTPLUG_FROM", new_gpu.as_os_str().to_os_string()),
        ("UCC_R8_HOTPLUG_TO", target.as_os_str().to_os_string()),
    ]);
    let result = wrapper.get_telemetry(0).map(|s| s.temperature_c);
    drop(_env);
    assert!(
        target.exists(),
        "fixture must hotplug a second suspended GPU during nvmlInit_v2"
    );
    assert!(
        matches!(result, Err(ucc_hardware::nvml::NvmlError::GpuSuspended)),
        "expected GpuSuspended when a second suspended GPU appears during index-only init, got: {result:?}"
    );
    assert_eq!(
        counter(&lib, b"nvmlAuditCountCalls"),
        0,
        "must not call nvmlDeviceGetCount_v2 when another dGPU is suspended"
    );
}
