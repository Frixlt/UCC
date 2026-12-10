// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(target_os = "linux")]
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
    let _swap_env = EnvGuard::set(&[
        ("UCC_E1_SWAP_ANCESTOR", root.as_os_str().to_owned()),
        ("UCC_E1_SWAP_OPEN_PATH", root.join("node").into_os_string()),
        ("UCC_E1_SWAP_DESTINATION", outside.as_os_str().to_owned()),
    ]);
    let result = SysfsRoot::custom(&root).write_string("/node", "changed");
    drop(_swap_env);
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

static W1_11_NVML_SO: OnceLock<Vec<u8>> = OnceLock::new();
static W1_11_NVAPI_NOBUS_SO: OnceLock<Vec<u8>> = OnceLock::new();
static W1_11_NVAPI_BUS_0A_SO: OnceLock<Vec<u8>> = OnceLock::new();

fn compile_w1_11_nvml(dir: &Path) -> PathBuf {
    let cached_bytes = W1_11_NVML_SO.get_or_init(|| {
        let cache_dir = tempfile::tempdir().unwrap();
        let src_path = cache_dir.path().join("w1_11_nvml.c");
        let so_path = cache_dir.path().join("libnvidia-ml.so.1");
        let c_code = r#"
#include <stdio.h>
#include <string.h>

unsigned int nvmlInit_v2(void) { return 0; }
unsigned int nvmlShutdown(void) { return 0; }
unsigned int nvmlDeviceGetCount_v2(unsigned int *count) { *count = 1; return 0; }
unsigned int nvmlDeviceGetHandleByIndex_v2(unsigned int idx, void **dev) {
    (void)idx; *dev = (void *)0x1; return 0;
}
unsigned int nvmlDeviceGetHandleByPciBusId_v2(const char *pciBusId, void **dev) {
    (void)pciBusId; *dev = (void *)0x1; return 0;
}
unsigned int nvmlDeviceGetName(void *dev, char *name, unsigned int len) {
    (void)dev; snprintf(name, len, "MockGPU"); return 0;
}
unsigned int nvmlDeviceGetTemperature(void *dev, unsigned int sensor, unsigned int *temp) {
    (void)dev; (void)sensor; *temp = 45; return 0;
}
unsigned int nvmlDeviceGetPowerUsage(void *dev, unsigned int *power) {
    (void)dev; *power = 20000; return 0;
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
"#;
        fs::write(&src_path, c_code).unwrap();
        let status = Command::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(&src_path)
            .arg("-o")
            .arg(&so_path)
            .status()
            .expect("cc must be available");
        assert!(status.success(), "failed to compile w1_11_nvml.c");
        std::fs::read(&so_path).expect("failed to read compiled mock .so")
    });
    let so_path = dir.join("libnvidia-ml.so.1");
    write_cached_so(&so_path, cached_bytes);
    so_path
}

fn compile_w1_11_nvapi_nobus(dir: &Path) -> PathBuf {
    let cached_bytes = W1_11_NVAPI_NOBUS_SO.get_or_init(|| {
        let cache_dir = tempfile::tempdir().unwrap();
        let src_path = cache_dir.path().join("w1_11_nvapi_nobus.c");
        let so_path = cache_dir.path().join("mock_nvapi_nobus.so");
        let c_code = r#"
#include <stdint.h>
typedef struct { uint32_t version; uint32_t flags; uint32_t pad[8]; uint32_t valueUv; uint32_t pad2[8]; } NvApiVoltage;
static int fake_gpu;
int32_t init_fn(void) { return 0; }
int32_t unload_fn(void) { return 0; }
int32_t enum_fn(void *handles[64], uint32_t *count) { handles[0] = &fake_gpu; *count = 1; return 0; }
int32_t volt_fn(void *h, NvApiVoltage *v) { (void)h; v->valueUv = 925000; return 0; }
void *nvapi_QueryInterface(uint32_t id) {
    if (id == 0x0150E828U) return (void *)init_fn;
    if (id == 0xD22BDD7EU) return (void *)unload_fn;
    if (id == 0xE5AC921FU) return (void *)enum_fn;
    if (id == 0x465F9BCFU) return (void *)volt_fn;
    return 0;
}
"#;
        fs::write(&src_path, c_code).unwrap();
        let status = Command::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(&src_path)
            .arg("-o")
            .arg(&so_path)
            .status()
            .expect("cc must be available");
        assert!(status.success(), "failed to compile w1_11_nvapi_nobus.c");
        std::fs::read(&so_path).expect("failed to read compiled mock .so")
    });
    let so_path = dir.join("mock_nvapi_nobus.so");
    write_cached_so(&so_path, cached_bytes);
    so_path
}

fn compile_w1_11_nvapi_bus_0a(dir: &Path) -> PathBuf {
    let cached_bytes = W1_11_NVAPI_BUS_0A_SO.get_or_init(|| {
        let cache_dir = tempfile::tempdir().unwrap();
        let src_path = cache_dir.path().join("w1_11_nvapi_bus_0a.c");
        let so_path = cache_dir.path().join("mock_nvapi_bus_0a.so");
        let c_code = r#"
#include <stdint.h>
typedef struct { uint32_t version; uint32_t flags; uint32_t pad[8]; uint32_t valueUv; uint32_t pad2[8]; } NvApiVoltage;
static int fake_gpu;
int32_t init_fn(void) { return 0; }
int32_t unload_fn(void) { return 0; }
int32_t enum_fn(void *handles[64], uint32_t *count) { handles[0] = &fake_gpu; *count = 1; return 0; }
int32_t bus_fn(void *h, uint32_t *v) { (void)h; *v = 0x0A; return 0; }
int32_t slot_fn(void *h, uint32_t *v) { (void)h; *v = 0x00; return 0; }
int32_t volt_fn(void *h, NvApiVoltage *v) { (void)h; v->valueUv = 910000; return 0; }
void *nvapi_QueryInterface(uint32_t id) {
    if (id == 0x0150E828U) return (void *)init_fn;
    if (id == 0xD22BDD7EU) return (void *)unload_fn;
    if (id == 0xE5AC921FU) return (void *)enum_fn;
    if (id == 0x1BE0B8E5U) return (void *)bus_fn;
    if (id == 0x2A0A350FU) return (void *)slot_fn;
    if (id == 0x465F9BCFU) return (void *)volt_fn;
    return 0;
}
"#;
        fs::write(&src_path, c_code).unwrap();
        let status = Command::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(&src_path)
            .arg("-o")
            .arg(&so_path)
            .status()
            .expect("cc must be available");
        assert!(status.success(), "failed to compile w1_11_nvapi_bus_0a.c");
        std::fs::read(&so_path).expect("failed to read compiled mock .so")
    });
    let so_path = dir.join("mock_nvapi_bus_0a.so");
    write_cached_so(&so_path, cached_bytes);
    so_path
}

#[test]
fn windows_probe_multi_gpu_init_disables_unverified_nvapi_fallback() {
    use std::sync::Arc;
    use ucc_hardware::nvml::{
        GpuRuntimeStatus, NvmlError, WindowsD3ColdProbe, WindowsGpuPowerEntry,
    };

    struct DynamicWindowsProbe {
        entries: Mutex<Vec<WindowsGpuPowerEntry>>,
    }
    impl WindowsD3ColdProbe for DynamicWindowsProbe {
        fn probe_nvidia_gpus(&self) -> Result<Vec<WindowsGpuPowerEntry>, NvmlError> {
            Ok(self.entries.lock().unwrap().clone())
        }
    }

    let _lock = E16_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lib_dir = tempfile::tempdir().unwrap();
    let nvml_so = compile_w1_11_nvml(lib_dir.path());
    let nvapi_so = compile_w1_11_nvapi_nobus(lib_dir.path());

    // Start with 2 active GPUs via Windows probe so initial_bdfs records multi-GPU topology.
    let probe = Arc::new(DynamicWindowsProbe {
        entries: Mutex::new(vec![
            WindowsGpuPowerEntry {
                bdf: "0000:01:00.0".to_string(),
                status: GpuRuntimeStatus::Active,
            },
            WindowsGpuPowerEntry {
                bdf: "0000:02:00.0".to_string(),
                status: GpuRuntimeStatus::Active,
            },
        ]),
    });
    let guard = NvidiaPowerGuard::with_windows_probe(Arc::clone(&probe) as _);
    let wrapper =
        unsafe { NvmlWrapper::with_library_paths(guard, &nvml_so, Some(&nvapi_so)) }.unwrap();

    // Even if only 1 GPU remains later, unverified NvAPI fallback must stay disabled.
    *probe.entries.lock().unwrap() = vec![WindowsGpuPowerEntry {
        bdf: "0000:01:00.0".to_string(),
        status: GpuRuntimeStatus::Active,
    }];
    let snap = wrapper.get_telemetry_snapshot(0).unwrap();
    assert_eq!(
        snap.core_voltage_mv, None,
        "multi-GPU Windows probe init must disable unverified NvAPI voltage fallback"
    );
}

#[test]
fn windows_probe_mixed_case_bdf_preserves_nvapi_voltage_binding() {
    use std::sync::Arc;
    use ucc_hardware::nvml::{
        GpuRuntimeStatus, NvmlError, WindowsD3ColdProbe, WindowsGpuPowerEntry,
    };

    struct DynamicWindowsProbe {
        entries: Mutex<Vec<WindowsGpuPowerEntry>>,
    }
    impl WindowsD3ColdProbe for DynamicWindowsProbe {
        fn probe_nvidia_gpus(&self) -> Result<Vec<WindowsGpuPowerEntry>, NvmlError> {
            Ok(self.entries.lock().unwrap().clone())
        }
    }

    let _lock = E16_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lib_dir = tempfile::tempdir().unwrap();
    let nvml_so = compile_w1_11_nvml(lib_dir.path());
    let nvapi_bus_so = compile_w1_11_nvapi_bus_0a(lib_dir.path());
    let nvapi_nobus_so = compile_w1_11_nvapi_nobus(lib_dir.path());

    // 1. Bus/slot-verified NvAPI path: init with uppercase "0000:0A:00.0", query with lowercase "0000:0a:00.0".
    let probe_bus = Arc::new(DynamicWindowsProbe {
        entries: Mutex::new(vec![WindowsGpuPowerEntry {
            bdf: "0000:0A:00.0".to_string(),
            status: GpuRuntimeStatus::Active,
        }]),
    });
    let wrapper_bus = unsafe {
        NvmlWrapper::with_library_paths(
            NvidiaPowerGuard::with_windows_probe(Arc::clone(&probe_bus) as _),
            &nvml_so,
            Some(&nvapi_bus_so),
        )
    }
    .unwrap();
    assert_eq!(
        wrapper_bus
            .get_telemetry_snapshot(0)
            .unwrap()
            .core_voltage_mv,
        Some(910)
    );
    *probe_bus.entries.lock().unwrap() = vec![WindowsGpuPowerEntry {
        bdf: "0000:0a:00.0".to_string(),
        status: GpuRuntimeStatus::Active,
    }];
    assert_eq!(
        wrapper_bus
            .get_telemetry_snapshot(0)
            .unwrap()
            .core_voltage_mv,
        Some(910),
        "mixed-case hex BDF must not poison verified bus/slot owner"
    );

    // 2. Unverified single-GPU NvAPI fallback: init with uppercase "0000:0A:00.0", query with lowercase "0000:0a:00.0".
    let probe_nobus = Arc::new(DynamicWindowsProbe {
        entries: Mutex::new(vec![WindowsGpuPowerEntry {
            bdf: "0000:0A:00.0".to_string(),
            status: GpuRuntimeStatus::Active,
        }]),
    });
    let wrapper_nobus = unsafe {
        NvmlWrapper::with_library_paths(
            NvidiaPowerGuard::with_windows_probe(Arc::clone(&probe_nobus) as _),
            &nvml_so,
            Some(&nvapi_nobus_so),
        )
    }
    .unwrap();
    *probe_nobus.entries.lock().unwrap() = vec![WindowsGpuPowerEntry {
        bdf: "0000:0a:00.0".to_string(),
        status: GpuRuntimeStatus::Active,
    }];
    assert_eq!(
        wrapper_nobus
            .get_telemetry_snapshot(0)
            .unwrap()
            .core_voltage_mv,
        Some(925),
        "mixed-case hex BDF must not disable single-GPU unverified NvAPI binding"
    );
}
