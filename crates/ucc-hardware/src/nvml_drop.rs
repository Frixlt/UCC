// SPDX-License-Identifier: GPL-3.0-or-later

//! D3cold-safe `NvmlWrapper` shutdown and `Drop` helpers (`ADR-04`, `W2-P0-09`).

use super::*;

pub(super) fn shutdown_on_drop_if_awake(
    guard: &NvidiaPowerGuard,
    init_ok: &AtomicBool,
    skip: &AtomicBool,
    fn_shutdown: unsafe extern "C" fn() -> c_uint,
) -> bool {
    let do_sd = !skip.load(Ordering::SeqCst)
        && guard.are_all_dgpus_awake()
        && init_ok.swap(false, Ordering::SeqCst);
    init_ok.store(false, Ordering::SeqCst);
    if do_sd {
        unsafe {
            let _ = fn_shutdown();
        }
    }
    do_sd
}

impl NvmlWrapper {
    /// Marks this wrapper to skip `nvmlShutdown`/`nvapi` unload on drop (`SIGTERM`/suspend).
    pub fn mark_skip_shutdown_on_drop(&self) {
        self.skip_shutdown_on_drop.store(true, Ordering::SeqCst);
    }

    /// Bumps the `nvapi` VF session epoch so prepared edits cannot commit across suspend/resume.
    pub fn bump_nvapi_session_epoch(&self) {
        let mut nvapi = self.nvapi.lock().unwrap_or_else(|e| e.into_inner());
        nvapi.session_epoch = nvapi.session_epoch.wrapping_add(1);
    }

    pub(super) fn reset_nvml_session_locked(&self, _guard: &std::sync::RwLockWriteGuard<'_, ()>) {
        self.static_metadata
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.locked_clocks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.memory_v2_unsupported.store(false, Ordering::Release);
        self.device_count.store(0, Ordering::SeqCst);
        let can_shutdown = !self.skip_shutdown_on_drop.load(Ordering::SeqCst)
            && self.power_guard.are_all_dgpus_awake();
        if self.init_ok.swap(false, Ordering::SeqCst) && can_shutdown {
            unsafe {
                let _ = (self.fn_shutdown)();
            }
        }
        let mut nvapi = self.nvapi.lock().unwrap_or_else(|e| e.into_inner());
        nvapi.reset_session();
        self.nvapi_available
            .store(nvapi.library_path.is_some(), Ordering::Release);
    }
}

impl Drop for NvmlWrapper {
    fn drop(&mut self) {
        let awake = !self.skip_shutdown_on_drop.load(Ordering::SeqCst)
            && self.power_guard.are_all_dgpus_awake();
        {
            let mut n = self.nvapi.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(u) = n.fn_unload.take().filter(|_| awake) {
                unsafe {
                    let _ = u();
                }
            }
            n.fn_get_voltage = None;
            n.gpu_handles.clear();
            n.bus_slot_handles.clear();
            n._lib = None;
        }
        let _ = shutdown_on_drop_if_awake(
            &self.power_guard,
            &self.init_ok,
            &self.skip_shutdown_on_drop,
            self.fn_shutdown,
        );
    }
}
