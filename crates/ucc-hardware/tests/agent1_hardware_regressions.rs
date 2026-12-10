// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic regression tests for Agent 1 hardware audit fixes:
//! - `UCC-02`: Dead-Man renewal blocked on actuator readback failure, stale sample, or non-Normal policy

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use ucc_core::FanProfile;
use ucc_hardware::{
    FanController, MockPlatformBackend, PlatformBackend, PlatformBackendKind, PlatformCapabilities,
    PlatformError, ThermalCycleProof, ThermalPolicyVerdict, DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
};

struct ReadbackFaultBackend {
    inner: MockPlatformBackend,
    fail_readback: AtomicBool,
    heartbeats: AtomicUsize,
}

impl ReadbackFaultBackend {
    fn new() -> Self {
        let mut caps = PlatformCapabilities::default();
        caps.device.number_of_fans = 2;
        let inner = MockPlatformBackend::new(caps);
        inner.set_fan_temp(0, 60);
        inner.set_fan_temp(1, 55);
        inner.set_mock_deadman_lease_claimed(true);
        Self {
            inner,
            fail_readback: AtomicBool::new(false),
            heartbeats: AtomicUsize::new(0),
        }
    }
}

impl PlatformBackend for ReadbackFaultBackend {
    fn kind(&self) -> PlatformBackendKind {
        self.inner.kind()
    }
    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }
    fn read_fan_temp(&self, fan_index: usize) -> Result<i32, PlatformError> {
        self.inner.read_fan_temp(fan_index)
    }
    fn read_fan_speed_percent(&self, fan_index: usize) -> Result<u8, PlatformError> {
        if self.fail_readback.load(Ordering::SeqCst) {
            return Err(PlatformError::Io {
                context: "simulated actuator readback error",
                source: std::io::Error::other("readback EIO"),
            });
        }
        self.inner.read_fan_speed_percent(fan_index)
    }
    fn set_fan_speed_percent(&self, fan_index: usize, percent: u8) -> Result<(), PlatformError> {
        self.inner.set_fan_speed_percent(fan_index, percent)
    }
    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        self.inner.set_fans_auto()
    }
    fn read_tdp(&self, idx: usize) -> Result<i32, PlatformError> {
        self.inner.read_tdp(idx)
    }
    fn read_tdp_limits(&self, idx: usize) -> Result<(i32, i32), PlatformError> {
        self.inner.read_tdp_limits(idx)
    }
    fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), PlatformError> {
        self.inner.set_tdp(idx, watts)
    }
    fn set_perf_profile(&self, profile: i32) -> Result<(), PlatformError> {
        self.inner.set_perf_profile(profile)
    }
    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
        self.inner.set_mode_enable(enable)
    }
    fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
        self.inner.set_mode(mode)
    }
    fn deadman_owner_generation(&self) -> Option<u64> {
        self.inner.deadman_owner_generation()
    }
    fn deadman_last_proof_cycle_seq(&self) -> u64 {
        self.inner.deadman_last_proof_cycle_seq()
    }
    fn heartbeat_deadman_with_proof(&self, proof: ThermalCycleProof) -> Result<(), PlatformError> {
        self.inner.heartbeat_deadman_with_proof(proof)?;
        self.heartbeats.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn test_profile() -> FanProfile {
    let mut p = FanProfile::new("ucc02", "ucc02");
    p.table_cpu = vec![
        ucc_core::FanPoint {
            temp: 40,
            speed: 30,
        },
        ucc_core::FanPoint {
            temp: 80,
            speed: 90,
        },
    ];
    p.table_gpu = vec![
        ucc_core::FanPoint {
            temp: 40,
            speed: 30,
        },
        ucc_core::FanPoint {
            temp: 80,
            speed: 90,
        },
    ];
    p
}

// ============================================================================
// UCC-02: Readback failure, stale sample, and non-Normal policy block renewal;
//         fresh Normal cycle with verified readback renews dead-man lease.
// ============================================================================
#[test]
fn ucc_02_deadman_renewal_blocked_on_readback_failure_stale_sample_and_emergency() {
    let backend = Arc::new(ReadbackFaultBackend::new());
    let mut ctrl = FanController::new(backend.as_ref(), test_profile(), false);

    // 1. Actuator readback failure: set_fan_speed_percent returns Ok, readback returns Err.
    //    MUST report None (never substitute commanded target) and MUST NOT renew dead-man!
    backend.fail_readback.store(true, Ordering::SeqCst);
    let snap_rb = ctrl.tick_cancellable_verified(
        backend.as_ref(),
        true,
        1_000,
        50,
        DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        ThermalPolicyVerdict::Normal,
        || false,
    );
    assert_eq!(
        snap_rb.speeds_percent,
        vec![None, None],
        "UCC-02: failed readback must report None, never substitute commanded target"
    );
    assert_eq!(
        backend.heartbeats.load(Ordering::SeqCst),
        0,
        "UCC-02: failed readback must block dead-man renewal"
    );

    // Restore readback for remaining negative checks.
    backend.fail_readback.store(false, Ordering::SeqCst);

    // 2. Stale sample (sample_age_ms > max_sample_age_ms) MUST block dead-man renewal.
    let _snap_stale = ctrl.tick_cancellable_verified(
        backend.as_ref(),
        true,
        2_000,
        DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS + 1,
        DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        ThermalPolicyVerdict::Normal,
        || false,
    );
    assert_eq!(
        backend.heartbeats.load(Ordering::SeqCst),
        0,
        "UCC-02: stale thermal sample must block dead-man renewal"
    );

    // 3. Non-Normal thermal policy (Warning / Emergency / Unknown) MUST block dead-man renewal.
    for verdict in [
        ThermalPolicyVerdict::Warning,
        ThermalPolicyVerdict::Emergency,
        ThermalPolicyVerdict::Unknown,
    ] {
        let _snap_pol = ctrl.tick_cancellable_verified(
            backend.as_ref(),
            true,
            3_000,
            100,
            DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
            verdict,
            || false,
        );
        assert_eq!(
            backend.heartbeats.load(Ordering::SeqCst),
            0,
            "UCC-02: policy {verdict:?} must block dead-man renewal"
        );
    }

    // 4. Fresh Normal sample with verified actuator readback MUST renew dead-man lease!
    let snap_ok = ctrl.tick_cancellable_verified(
        backend.as_ref(),
        true,
        4_000,
        100,
        DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        ThermalPolicyVerdict::Normal,
        || false,
    );
    assert!(
        snap_ok.speeds_percent.iter().all(Option::is_some),
        "verified readbacks must populate speeds_percent: {:?}",
        snap_ok.speeds_percent
    );
    assert_eq!(
        backend.heartbeats.load(Ordering::SeqCst),
        1,
        "UCC-02: fresh Normal verified cycle must renew dead-man lease exactly once"
    );
}
