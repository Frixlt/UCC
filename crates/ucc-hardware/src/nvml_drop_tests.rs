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

    SHUTDOWN_CALLS.store(0, Ordering::SeqCst);

    let suspended_dir = make_pci_dir("suspended");
    let suspended_guard = NvidiaPowerGuard::new(suspended_dir.path());
    let init_ok_susp = AtomicBool::new(true);
    assert!(
        !shutdown_on_drop_if_awake(&suspended_guard, &init_ok_susp, mock_nvml_shutdown),
        "must skip nvmlShutdown when dGPU is suspended in D3cold"
    );
    assert_eq!(SHUTDOWN_CALLS.load(Ordering::SeqCst), 0);
    assert!(!init_ok_susp.load(Ordering::SeqCst));

    let active_dir = make_pci_dir("active");
    let active_guard = NvidiaPowerGuard::new(active_dir.path());
    let init_ok_act = AtomicBool::new(true);
    assert!(
        shutdown_on_drop_if_awake(&active_guard, &init_ok_act, mock_nvml_shutdown),
        "must invoke nvmlShutdown when dGPU is active"
    );
    assert_eq!(SHUTDOWN_CALLS.load(Ordering::SeqCst), 1);
    assert!(!init_ok_act.load(Ordering::SeqCst));
}
