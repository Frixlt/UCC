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
