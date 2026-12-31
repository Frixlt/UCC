// SPDX-License-Identifier: GPL-3.0-or-later

//! Unit tests for `ADR-04` D3cold-safe `NvmlWrapper` drop shutdown gating.

use super::*;
use std::sync::atomic::AtomicUsize;

#[test]
fn drop_skips_nvml_shutdown_when_dgpu_suspended_and_calls_when_active() {
    static SHUTDOWN_CALLS: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn mock_nvml_shutdown() -> c_uint {
        SHUTDOWN_CALLS.fetch_add(1, Ordering::SeqCst);
        NVML_SUCCESS
    }

    SHUTDOWN_CALLS.store(0, Ordering::SeqCst);

    #[cfg(unix)]
    let (suspended_guard, active_guard, _dirs) = {
        let make_pci_dir = |status: &str| {
            let dir = tempfile::tempdir().expect("tempdir");
            let dev = dir.path().join("0000:02:00.0");
            std::fs::create_dir_all(dev.join("power")).expect("create power dir");
            std::fs::write(dev.join("vendor"), "0x10de\n").expect("write vendor");
            std::fs::write(dev.join("class"), "0x030000\n").expect("write class");
            std::fs::write(dev.join("power/runtime_status"), format!("{status}\n"))
                .expect("write runtime_status");
            dir
        };
        let s_dir = make_pci_dir("suspended");
        let a_dir = make_pci_dir("active");
        (
            NvidiaPowerGuard::new(s_dir.path()),
            NvidiaPowerGuard::new(a_dir.path()),
            (s_dir, a_dir),
        )
    };
    #[cfg(windows)]
    let (suspended_guard, active_guard, _dirs) = {
        struct FixedProbe(GpuRuntimeStatus);
        impl WindowsD3ColdProbe for FixedProbe {
            fn probe_nvidia_gpus(&self) -> Result<Vec<WindowsGpuPowerEntry>, NvmlError> {
                Ok(vec![WindowsGpuPowerEntry {
                    bdf: "0000:02:00.0".to_string(),
                    status: self.0,
                }])
            }
        }
        (
            NvidiaPowerGuard::with_windows_probe(Arc::new(FixedProbe(GpuRuntimeStatus::Suspended))),
            NvidiaPowerGuard::with_windows_probe(Arc::new(FixedProbe(GpuRuntimeStatus::Active))),
            (),
        )
    };

    let init_ok_susp = AtomicBool::new(true);
    let skip_susp = AtomicBool::new(false);
    assert!(
        !shutdown_on_drop_if_awake(
            &suspended_guard,
            &init_ok_susp,
            &skip_susp,
            mock_nvml_shutdown
        ),
        "must skip nvmlShutdown when dGPU is suspended in D3cold"
    );
    assert_eq!(SHUTDOWN_CALLS.load(Ordering::SeqCst), 0);
    assert!(!init_ok_susp.load(Ordering::SeqCst));

    let init_ok_skip = AtomicBool::new(true);
    let skip_flag = AtomicBool::new(true);
    assert!(
        !shutdown_on_drop_if_awake(&active_guard, &init_ok_skip, &skip_flag, mock_nvml_shutdown),
        "must skip nvmlShutdown when skip_shutdown_on_drop is set"
    );
    assert_eq!(SHUTDOWN_CALLS.load(Ordering::SeqCst), 0);

    let init_ok_act = AtomicBool::new(true);
    let skip_act = AtomicBool::new(false);
    assert!(
        shutdown_on_drop_if_awake(&active_guard, &init_ok_act, &skip_act, mock_nvml_shutdown),
        "must invoke nvmlShutdown when all dGPUs are active and skip flag is clear"
    );
    assert_eq!(SHUTDOWN_CALLS.load(Ordering::SeqCst), 1);
    assert!(!init_ok_act.load(Ordering::SeqCst));
}

#[test]
fn gpu_runtime_status_unsupported_fails_closed_for_d3cold_guards() {
    assert!(!GpuRuntimeStatus::Unsupported.is_awake());
    assert!(!GpuRuntimeStatus::Suspended.is_awake());
    assert!(!GpuRuntimeStatus::Unknown.is_awake());
    assert!(GpuRuntimeStatus::Active.is_awake());
}

#[cfg(unix)]
#[test]
fn real_nvml_wrapper_drop_respects_d3cold_unsupported_and_skip_flag_via_mock_so() {
    let dir = tempfile::tempdir().expect("tempdir");
    let c_path = dir.path().join("mock_nvml.c");
    let so_path = dir.path().join("libmock_nvml.so");
    std::fs::write(
        &c_path,
        r#"
#include <stdint.h>
static int g_shutdowns = 0;
unsigned int nvmlInit_v2(void) { return 0; }
unsigned int nvmlShutdown(void) { g_shutdowns++; return 0; }
int mock_get_shutdown_count(void) { return g_shutdowns; }
void mock_reset_shutdown_count(void) { g_shutdowns = 0; }
unsigned int nvmlDeviceGetCount_v2(unsigned int *c) { if (c) *c = 1; return 0; }
unsigned int nvmlDeviceGetHandleByIndex_v2(unsigned int i, void **h) { (void)i; if (h) *h = (void*)1; return 0; }
unsigned int nvmlDeviceGetName(void *h, char *b, unsigned int l) { (void)h; if (b && l) b[0] = 0; return 0; }
unsigned int nvmlDeviceGetTemperature(void *h, unsigned int t, unsigned int *v) { (void)h;(void)t; if (v) *v = 40; return 0; }
unsigned int nvmlDeviceGetPowerUsage(void *h, unsigned int *v) { (void)h; if (v) *v = 1000; return 0; }
unsigned int nvmlDeviceGetEnforcedPowerLimit(void *h, unsigned int *v) { (void)h; if (v) *v = 80000; return 0; }
unsigned int nvmlDeviceGetPowerManagementLimitConstraints(void *h, unsigned int *mn, unsigned int *mx) { (void)h; if (mn) *mn = 30000; if (mx) *mx = 150000; return 0; }
unsigned int nvmlDeviceSetPowerManagementLimit(void *h, unsigned int v) { (void)h;(void)v; return 0; }
unsigned int nvmlDeviceGetUtilizationRates(void *h, void *u) { (void)h;(void)u; return 0; }
unsigned int nvmlDeviceGetMemoryInfo(void *h, void *m) { (void)h;(void)m; return 0; }
"#,
    )
    .expect("write mock_nvml.c");
    let status = std::process::Command::new("cc")
        .args(["-shared", "-fPIC", "-O1", "-o"])
        .arg(&so_path)
        .arg(&c_path)
        .status()
        .expect("run cc");
    assert!(status.success(), "cc failed to build mock NVML .so");

    let make_guard = |runtime_status: &str| {
        let gdir = tempfile::tempdir().expect("pci tempdir");
        let dev = gdir.path().join("0000:02:00.0");
        std::fs::create_dir_all(dev.join("power")).expect("create power dir");
        std::fs::write(dev.join("vendor"), "0x10de\n").expect("vendor");
        std::fs::write(dev.join("class"), "0x030000\n").expect("class");
        std::fs::write(
            dev.join("power/runtime_status"),
            format!("{runtime_status}\n"),
        )
        .expect("runtime_status");
        (NvidiaPowerGuard::new(gdir.path()), gdir)
    };

    let _pin_lib = unsafe { Library::new(&so_path).expect("pin mock so") };
    let read_count = || unsafe {
        let lib = Library::new(&so_path).expect("reload mock so");
        let f: libloading::Symbol<unsafe extern "C" fn() -> std::os::raw::c_int> =
            lib.get(b"mock_get_shutdown_count").expect("counter sym");
        f()
    };
    let reset_count = || unsafe {
        let lib = Library::new(&so_path).expect("reload mock so");
        let f: libloading::Symbol<unsafe extern "C" fn()> =
            lib.get(b"mock_reset_shutdown_count").expect("reset sym");
        f();
    };

    for (status_str, skip, expected_calls) in [
        ("suspended", false, 0),
        ("unsupported", false, 0),
        ("active", true, 0),
        ("active", false, 1),
    ] {
        reset_count();
        let (guard, _gdir) = make_guard(status_str);
        let wrapper = unsafe {
            NvmlWrapper::with_library_paths(guard, &so_path, None).expect("load mock NvmlWrapper")
        };
        wrapper.init_ok.store(true, Ordering::SeqCst);
        if skip {
            wrapper.mark_skip_shutdown_on_drop();
        }
        drop(wrapper);
        assert_eq!(
            read_count(),
            expected_calls,
            "unexpected nvmlShutdown count for status={status_str} skip={skip}"
        );
    }
}
