// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for Fixer F5 (WP-A1-5 hardware + Agent 1 share of F-14):
//! - F-15 (`nvml.rs`): Windows D3cold fail-closed probe (`CfgMgr32` / `DEVPKEY_Device_PowerData`),
//!   removal of `is_windows_native_mode() -> all_awake = true`.
//! - F-31 (`uwcc/ramfan.rs`): `encode_fan_table` preserves slot 0 (`points[0].duty_percent`) and
//!   explicit, documented `SPLIT_TABLES` (`RamFanTableMode`) handling.
//! - F-32 (`windows_wmi.rs`): `set_fan_boost(true)` gated by `caps.device.fan_control` parity.
//! - F-33 (`winrt_cooler.rs`): fail-closed `Unsupported` capability instead of runtime `E_NOTIMPL`.
//! - F-14 (`uwcc/mod.rs`): `0x0786` (`TCC_OFFSET_C`) teardown across pre- and post-F-14 kernels.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use ucc_hardware::cooler::{
    BleTransport, CoolerError, CoolerPacketEncoder, CMD_PUMP, PACKET_FOOTER, PACKET_HEADER,
};
use ucc_hardware::nvml::{
    parse_cm_power_data, GpuRuntimeStatus, NvidiaPowerGuard, NvmlError, WindowsD3ColdProbe,
    WindowsDevicePowerState, WindowsGpuPowerEntry,
};
use ucc_hardware::platform::{PlatformBackend, PlatformError};
use ucc_hardware::uwcc::ramfan::{
    encode_fan_table, flags as ramfan_flags, reg as ramfan_reg, RamFanController, RamFanCurve,
    RamFanPoint, RamFanTableMode, RAMFAN_POINTS,
};
use ucc_hardware::uwcc::uapi::{
    MockUwccTransport, UwccHeartbeat, UwccInfo, UwccMuxState, UwccSmrw, UwccTransport,
    UwccTransportWrite, UwccWmiEvent, UWCC_FLAG_HAS_DEADMAN, UWCC_FLAG_HAS_DEADMAN_TOKEN,
};
use ucc_hardware::uwcc::{uwcc_ec_reg, UwccBackend};
use ucc_hardware::windows_wmi::{
    ec_reg, MockWmiEcTransport, WindowsWmiEcBackend, WmiPlatformLimits,
    WINDOWS_PREVIEW_FAN_FAIL_CLOSED_MSG,
};
use ucc_hardware::winrt_cooler::{
    live_winrt_ble_supported, WinRtBleError, WinRtCoolerTransport, WINRT_BLE_UNSUPPORTED_MSG,
};

// ---------------------------------------------------------------------------
// F-15: Windows D3cold fail-closed probe (`nvml.rs`)
// ---------------------------------------------------------------------------

struct MockWindowsD3Probe {
    result: Mutex<Result<Vec<WindowsGpuPowerEntry>, ()>>,
    calls: AtomicUsize,
}

impl MockWindowsD3Probe {
    fn ok(entries: Vec<WindowsGpuPowerEntry>) -> Self {
        Self {
            result: Mutex::new(Ok(entries)),
            calls: AtomicUsize::new(0),
        }
    }

    fn err() -> Self {
        Self {
            result: Mutex::new(Err(())),
            calls: AtomicUsize::new(0),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl WindowsD3ColdProbe for MockWindowsD3Probe {
    fn probe_nvidia_gpus(&self) -> Result<Vec<WindowsGpuPowerEntry>, NvmlError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &*self.result.lock().unwrap_or_else(|e| e.into_inner()) {
            Ok(entries) => Ok(entries.clone()),
            Err(()) => Err(NvmlError::GpuSuspended),
        }
    }
}

#[test]
fn f15_windows_cm_power_data_parser_is_strictly_fail_closed() {
    let make_blob = |pd_size: u32, power_state: u32| -> [u8; 16] {
        let mut buf = [0u8; 16];
        buf[0..4].copy_from_slice(&pd_size.to_le_bytes());
        buf[4..8].copy_from_slice(&power_state.to_le_bytes());
        buf
    };

    // Only PowerDeviceD0 (1) maps to Active (awake).
    assert_eq!(
        WindowsDevicePowerState::from_raw(1),
        WindowsDevicePowerState::D0
    );
    assert_eq!(
        parse_cm_power_data(&make_blob(16, 1)),
        GpuRuntimeStatus::Active
    );
    assert!(parse_cm_power_data(&make_blob(16, 1)).is_awake());

    // D1 (2), D2 (3), D3 (4) map to Suspended (NOT awake).
    for raw in [2u32, 3, 4] {
        let st = parse_cm_power_data(&make_blob(16, raw));
        assert_eq!(st, GpuRuntimeStatus::Suspended);
        assert!(!st.is_awake());
    }

    // Unspecified (0), Maximum (5), and out-of-range values map fail-closed to Unknown.
    for raw in [0u32, 5, 6, 0xFFFF_FFFF] {
        let st = parse_cm_power_data(&make_blob(16, raw));
        assert_eq!(st, GpuRuntimeStatus::Unknown);
        assert!(!st.is_awake());
    }

    // Truncated or malformed PD_Size fails closed to Unknown.
    assert_eq!(parse_cm_power_data(&[]), GpuRuntimeStatus::Unknown);
    assert_eq!(
        parse_cm_power_data(&[16, 0, 0, 0, 1, 0, 0]),
        GpuRuntimeStatus::Unknown
    );
    assert_eq!(
        parse_cm_power_data(&make_blob(4, 1)),
        GpuRuntimeStatus::Unknown
    );
    assert_eq!(
        parse_cm_power_data(&make_blob(64, 1)),
        GpuRuntimeStatus::Unknown
    );
}

#[test]
fn f15_windows_d3cold_probe_never_reports_awake_on_d3_unknown_empty_or_error() {
    // 1. Suspended D3cold dGPU -> fail-closed false.
    let d3_probe = Arc::new(MockWindowsD3Probe::ok(vec![WindowsGpuPowerEntry {
        bdf: "0000:01:00.0".to_string(),
        status: GpuRuntimeStatus::Suspended,
    }]));
    let guard_d3 = NvidiaPowerGuard::with_windows_probe(Arc::clone(&d3_probe) as _);
    assert!(guard_d3.has_windows_probe());
    assert!(!guard_d3.is_dgpu_awake());
    assert!(!guard_d3.is_device_awake(0));
    assert!(d3_probe.call_count() >= 2);

    // 2. Unknown power state -> fail-closed false.
    let unknown_probe = Arc::new(MockWindowsD3Probe::ok(vec![WindowsGpuPowerEntry {
        bdf: "0000:01:00.0".to_string(),
        status: GpuRuntimeStatus::Unknown,
    }]));
    let guard_unknown = NvidiaPowerGuard::with_windows_probe(unknown_probe);
    assert!(!guard_unknown.is_dgpu_awake());
    assert!(!guard_unknown.is_device_awake(0));

    // 3. Probe error -> fail-closed false.
    let err_probe = Arc::new(MockWindowsD3Probe::err());
    let guard_err = NvidiaPowerGuard::with_windows_probe(err_probe);
    assert!(!guard_err.is_dgpu_awake());
    assert!(!guard_err.is_device_awake(0));

    // 4. Empty list -> fail-closed false (never assumes all_awake = true).
    let empty_probe = Arc::new(MockWindowsD3Probe::ok(vec![]));
    let guard_empty = NvidiaPowerGuard::with_windows_probe(empty_probe);
    assert!(!guard_empty.is_dgpu_awake());
    assert!(!guard_empty.is_device_awake(0));

    // 5. Mixed [D0, D3] -> device 0 awake, device 1 suspended.
    let mixed_probe = Arc::new(MockWindowsD3Probe::ok(vec![
        WindowsGpuPowerEntry {
            bdf: "0000:01:00.0".to_string(),
            status: GpuRuntimeStatus::Active,
        },
        WindowsGpuPowerEntry {
            bdf: "0000:02:00.0".to_string(),
            status: GpuRuntimeStatus::Suspended,
        },
    ]));
    let guard_mixed = NvidiaPowerGuard::with_windows_probe(mixed_probe);
    assert!(guard_mixed.is_dgpu_awake());
    assert!(guard_mixed.is_device_awake(0));
    assert!(!guard_mixed.is_device_awake(1));
    assert!(!guard_mixed.is_device_awake(2));
}

// ---------------------------------------------------------------------------
// F-31: `RamFan 1.5` slot-0 preservation & explicit `SPLIT_TABLES`
// ---------------------------------------------------------------------------

#[test]
fn f31_encode_fan_table_preserves_slot_0_and_all_16_slots() {
    // 1. Non-zero slot 0 duty (40°C, 30%) must encode to raw 60, NEVER overwritten with 0x00.
    let curve_nonzero = RamFanCurve::from_points(
        &[
            RamFanPoint::new(40, 30),
            RamFanPoint::new(60, 65),
            RamFanPoint::new(80, 100),
        ],
        &[RamFanPoint::new(45, 25), RamFanPoint::new(75, 90)],
    )
    .unwrap();
    let enc_cpu = encode_fan_table(&curve_nonzero.cpu);
    assert_eq!(enc_cpu.active_points, 3);
    assert_eq!(enc_cpu.up[0], 40);
    assert_eq!(enc_cpu.up[1], 60);
    assert_eq!(enc_cpu.up[2], 80);
    assert_eq!(enc_cpu.up[3], 0xFF);
    assert_eq!(enc_cpu.up[15], 0xFF);
    assert_eq!(
        enc_cpu.duty[0], 60,
        "slot 0 duty (30%) must not be overwritten with 0x00"
    );
    assert_eq!(enc_cpu.duty[1], 130);
    assert_eq!(enc_cpu.duty[2], 200);
    for slot in 3..RAMFAN_POINTS {
        assert_eq!(enc_cpu.duty[slot], 200);
    }

    let enc_gpu = encode_fan_table(&curve_nonzero.gpu);
    assert_eq!(enc_gpu.active_points, 2);
    assert_eq!(
        enc_gpu.duty[0], 50,
        "GPU slot 0 duty (25%) must be preserved"
    );
    assert_eq!(enc_gpu.duty[1], 180);

    // 2. Explicit 0% at slot 0 still encodes to 0x00.
    let curve_zero = RamFanCurve::from_points(
        &[RamFanPoint::new(45, 0), RamFanPoint::new(60, 40)],
        &[RamFanPoint::new(45, 0), RamFanPoint::new(60, 40)],
    )
    .unwrap();
    let enc_zero = encode_fan_table(&curve_zero.cpu);
    assert_eq!(enc_zero.duty[0], 0x00);
    assert_eq!(enc_zero.duty[1], 80);

    // 3. Full 16-point curve preserves every single slot 0..16.
    let pts16: Vec<RamFanPoint> = (0..RAMFAN_POINTS)
        .map(|i| RamFanPoint::new(30 + (i as u8) * 5, 15 + (i as u8) * 5))
        .collect();
    let curve16 = RamFanCurve::from_points(&pts16, &pts16).unwrap();
    let enc16 = encode_fan_table(&curve16.cpu);
    assert_eq!(enc16.active_points, RAMFAN_POINTS);
    for (i, pt) in pts16.iter().enumerate() {
        let expected_duty = (pt.duty_percent * 2) & !1;
        assert_eq!(enc16.duty[i], expected_duty, "slot {i} duty mismatch");
        if i < RAMFAN_POINTS - 1 {
            assert_eq!(enc16.up[i], pt.temp_c, "slot {i} up temp mismatch");
        } else {
            assert_eq!(enc16.up[i], 0xFF, "slot 15 up temp must always be 0xFF");
        }
        if i > 0 {
            assert_eq!(
                enc16.down[i],
                enc16.up[i - 1].saturating_sub(4),
                "slot {i} down hysteresis mismatch"
            );
        }
    }
}

#[test]
fn f31_split_tables_mode_is_explicit_and_cache_aware() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    // Seed unrelated bit 0x20 on 0x07C5 (never BIT(4) thermal safety disable).
    transport.set_reg(ramfan_reg::UNIVERSAL_FAN_CTRL, 0x20);
    let controller = RamFanController::new(Arc::clone(&transport) as _);

    // 1. Default curve uses explicit RamFanTableMode::Split -> sets 0x07C5 BIT(7).
    let split_curve = RamFanCurve::balanced_default();
    assert_eq!(split_curve.table_mode, RamFanTableMode::Split);
    controller.apply_curve(&split_curve).unwrap();
    assert_eq!(
        transport.get_reg(ramfan_reg::UNIVERSAL_FAN_CTRL),
        Some(0x20 | ramfan_flags::SPLIT_TABLES)
    );

    // 2. Switching to RamFanTableMode::Unified with identical points is NOT skipped by cache
    //    and explicitly clears 0x07C5 BIT(7) while preserving unrelated bits.
    let unified_curve = split_curve
        .clone()
        .with_table_mode(RamFanTableMode::Unified);
    assert_eq!(unified_curve.table_mode, RamFanTableMode::Unified);
    controller.apply_curve(&unified_curve).unwrap();
    assert_eq!(
        transport.get_reg(ramfan_reg::UNIVERSAL_FAN_CTRL),
        Some(0x20)
    );

    // 3. Switching back to Split re-sets 0x07C5 BIT(7).
    controller.apply_curve(&split_curve).unwrap();
    assert_eq!(
        transport.get_reg(ramfan_reg::UNIVERSAL_FAN_CTRL),
        Some(0x20 | ramfan_flags::SPLIT_TABLES)
    );
}

// ---------------------------------------------------------------------------
// F-32: `WindowsWmiEcBackend::set_fan_boost(true)` capability parity
// ---------------------------------------------------------------------------

#[test]
fn f32_windows_wmi_set_fan_boost_matches_uwcc_fail_closed_parity() {
    // 1. WindowsWmiEcBackend in Windows preview (caps.device.fan_control == false).
    let wmi_tx = Arc::new(MockWmiEcTransport::new(true));
    wmi_tx.set_reg(ec_reg::FAN_BOOST, 0x90); // UFME | TBME, BOOST=0
    let wmi_backend =
        WindowsWmiEcBackend::new(Arc::clone(&wmi_tx) as _, WmiPlatformLimits::default());
    assert!(!wmi_backend.capabilities().device.fan_control);

    let ops_before = wmi_tx.ops().len();
    let err = wmi_backend
        .set_fan_boost(true)
        .expect_err("Windows preview must reject set_fan_boost(true) fail-closed");
    assert!(matches!(
        err,
        PlatformError::Unsupported(msg) if msg == WINDOWS_PREVIEW_FAN_FAIL_CLOSED_MSG
    ));
    assert_eq!(
        wmi_tx.ops().len(),
        ops_before,
        "0 EC writes on fail-closed boost(true)"
    );
    assert_eq!(wmi_tx.get_reg(ec_reg::FAN_BOOST), Some(0x90));

    // Safe disable remains allowed.
    wmi_tx.set_reg(ec_reg::FAN_BOOST, 0xD0);
    wmi_backend.set_fan_boost(false).unwrap();
    assert_eq!(wmi_tx.get_reg(ec_reg::FAN_BOOST), Some(0x90));

    // 2. Parity check with UwccBackend when fan_control == false (no deadman token).
    let uwcc_tx = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info = uwcc_tx.get_info().unwrap();
    info.flags &= !(UWCC_FLAG_HAS_DEADMAN | UWCC_FLAG_HAS_DEADMAN_TOKEN);
    uwcc_tx.set_info(info);
    uwcc_tx.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x40);
    let uwcc_backend = UwccBackend::new(Arc::clone(&uwcc_tx) as _, None, None);
    assert!(!uwcc_backend.capabilities().device.fan_control);
    assert!(matches!(
        uwcc_backend.set_fan_boost(true),
        Err(PlatformError::Unsupported(_))
    ));
    uwcc_backend.set_fan_boost(false).unwrap();
    assert_eq!(uwcc_tx.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE), Some(0x00));
}

// ---------------------------------------------------------------------------
// F-33: `WinRtCoolerTransport` fail-closed `Unsupported` capability
// ---------------------------------------------------------------------------

#[test]
fn f33_winrt_cooler_unsupported_preview_fails_closed_without_e_notimpl() {
    assert!(!live_winrt_ble_supported());

    let transport = WinRtCoolerTransport::unsupported_preview();
    assert!(!transport.is_supported());
    assert!(!transport.is_connected());

    assert_eq!(
        transport.discover_lct_coolers(),
        Err(WinRtBleError::Unsupported(WINRT_BLE_UNSUPPORTED_MSG))
    );
    assert_eq!(
        transport.connect_mac("AA:BB:CC:DD:EE:FF"),
        Err(WinRtBleError::Unsupported(WINRT_BLE_UNSUPPORTED_MSG))
    );
    assert_eq!(
        transport.discover_and_connect(None),
        Err(WinRtBleError::Unsupported(WINRT_BLE_UNSUPPORTED_MSG))
    );

    // Hard invariant #4 (V12Forbidden) still fires before connection state check.
    let v12_pkt = [
        PACKET_HEADER,
        CMD_PUMP,
        0x01,
        60,
        0x01,
        0x00,
        0x00,
        PACKET_FOOTER,
    ];
    assert_eq!(
        transport.write_packet(v12_pkt),
        Err(CoolerError::V12Forbidden)
    );
    assert_eq!(
        transport.write_packet(CoolerPacketEncoder::reset()),
        Err(CoolerError::NotConnected)
    );
}

// ---------------------------------------------------------------------------
// F-14: `UwccBackend::drop` / `clear_tcc_override` contract for `0x0786`
// ---------------------------------------------------------------------------

/// Simulates a pre-F-14 `kernel/uwcc-rs` where `(0x0786, 0x00)` is NOT yet in
/// `is_safe_fan_auto_write_gen` and returns `-EACCES` when written without a dead-man claim.
struct PreF14KernelMockTransport {
    inner: MockUwccTransport,
    deadman_claimed: AtomicBool,
    reject_unclaimed_0x0786: bool,
}

impl PreF14KernelMockTransport {
    fn new(reject_unclaimed_0x0786: bool) -> Self {
        Self {
            inner: MockUwccTransport::chassis_0x1a_default(),
            deadman_claimed: AtomicBool::new(false),
            reject_unclaimed_0x0786,
        }
    }
}

impl UwccTransport for PreF14KernelMockTransport {
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }
    fn get_info(&self) -> Result<UwccInfo, PlatformError> {
        self.inner.get_info()
    }
    fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
        self.inner.ec_read(addr)
    }
    fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
        if self.reject_unclaimed_0x0786
            && addr == uwcc_ec_reg::TCC_OFFSET_C
            && !self.deadman_claimed.load(Ordering::Acquire)
        {
            return Err(PlatformError::Io {
                context: "UWCC_IOC_EC_WRITE(0x0786)",
                source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            });
        }
        self.inner.ec_write(addr, val)
    }
    fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
        self.inner.smrw(req)
    }
    fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        self.inner.pwup(enable, level)
    }
    fn set_gpu_power(&self, op: u32, value: u32) -> Result<(), PlatformError> {
        self.inner.set_gpu_power(op, value)
    }
    fn mux_get(&self) -> Result<UwccMuxState, PlatformError> {
        self.inner.mux_get()
    }
    fn mux_set(&self, boot_mode: u32) -> Result<(), PlatformError> {
        self.inner.mux_set(boot_mode)
    }
    fn heartbeat(&self, req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
        let res = self.inner.heartbeat(req)?;
        if (req.flags & ucc_hardware::uwcc::uapi::UWCC_HB_CLAIM) != 0 {
            self.deadman_claimed.store(true, Ordering::Release);
        }
        Ok(res)
    }
    fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
        self.inner.poll_event()
    }
}

#[test]
fn f14_uwcc_drop_clears_tcc_0x0786_across_pre_and_post_kernel_contracts() {
    // Case A: TCC_OFFSET_C is already 0x00 -> Drop performs ZERO writes to 0x0786 and ZERO claims.
    let tx_zero = Arc::new(PreF14KernelMockTransport::new(true));
    tx_zero.inner.set_reg(uwcc_ec_reg::TCC_OFFSET_C, 0x00);
    {
        let _backend = UwccBackend::new(Arc::clone(&tx_zero) as _, None, None);
    }
    assert!(
        tx_zero.inner.journal().iter().all(|w| !matches!(
            w,
            UwccTransportWrite::EcWrite { addr, .. } if *addr == uwcc_ec_reg::TCC_OFFSET_C
        )),
        "Drop must not emit a pointless 0x0786 write when TCC_OFFSET_C is already 0x00"
    );
    assert!(
        tx_zero
            .inner
            .journal()
            .iter()
            .all(|w| !matches!(w, UwccTransportWrite::Heartbeat(_))),
        "Drop with TCC == 0x00 must not claim dead-man lease"
    );

    // Case B: Post-F-14 kernel allows (0x0786, 0x00) without claim -> clears directly, 0 claims.
    let tx_post = Arc::new(PreF14KernelMockTransport::new(false));
    tx_post.inner.set_reg(uwcc_ec_reg::TCC_OFFSET_C, 0x8F); // 15°C override active
    {
        let _backend = UwccBackend::new(Arc::clone(&tx_post) as _, None, None);
    }
    assert_eq!(tx_post.inner.get_reg(uwcc_ec_reg::TCC_OFFSET_C), Some(0x00));
    assert!(
        tx_post
            .inner
            .journal()
            .iter()
            .all(|w| !matches!(w, UwccTransportWrite::Heartbeat(_))),
        "Post-F-14 kernel should clear 0x0786=0x00 without requiring a dead-man claim"
    );

    // Case C: Pre-F-14 kernel rejects unclaimed (0x0786, 0x00) with EACCES -> Drop acquires
    // transient dead-man claim and retries so CPU TjMax is NOT left clamped after exit/sleep.
    let tx_pre = Arc::new(PreF14KernelMockTransport::new(true));
    tx_pre.inner.set_reg(uwcc_ec_reg::TCC_OFFSET_C, 0x8F); // 15°C override active
    {
        let _backend = UwccBackend::new(Arc::clone(&tx_pre) as _, None, None);
    }
    assert_eq!(
        tx_pre.inner.get_reg(uwcc_ec_reg::TCC_OFFSET_C),
        Some(0x00),
        "Pre-F-14 fallback must still restore 0x0786 to 0x00 on Drop"
    );
    assert!(
        tx_pre
            .inner
            .journal()
            .iter()
            .any(|w| matches!(w, UwccTransportWrite::Heartbeat(_))),
        "Pre-F-14 fallback must acquire a transient dead-man claim before retrying 0x0786=0x00"
    );
}

#[test]
fn r9_2_set_tcc_offset_avoids_deadman_claim_on_post_f14_and_falls_back_on_pre_f14() {
    // Case A: Post-F-14 kernel accepts direct 0x0786 writes without dead-man lease ->
    // set_tcc_offset must NOT call claim_fan_owner (avoiding a spurious 15 s dead-man timer).
    let tx_post = Arc::new(PreF14KernelMockTransport::new(false));
    let backend_post = UwccBackend::new(Arc::clone(&tx_post) as _, None, None);
    backend_post.set_tcc_offset(15).unwrap();
    assert_eq!(
        tx_post.inner.get_reg(uwcc_ec_reg::TCC_OFFSET_C),
        Some(uwcc_ec_reg::TCC_OFFSET_ENABLE_BIT | 15)
    );
    assert!(
        !backend_post.is_deadman_lease_claimed(),
        "Post-F-14 set_tcc_offset must not mark dead-man lease claimed"
    );
    assert!(
        tx_post
            .inner
            .journal()
            .iter()
            .all(|w| !matches!(w, UwccTransportWrite::Heartbeat(_))),
        "Post-F-14 set_tcc_offset must not invoke claim_fan_owner"
    );
    drop(backend_post);

    // Case B: Pre-F-14 kernel rejects unclaimed 0x0786 writes with EACCES ->
    // set_tcc_offset acquires the dead-man lease under lock and retries the EC write.
    let tx_pre = Arc::new(PreF14KernelMockTransport::new(true));
    let backend_pre = UwccBackend::new(Arc::clone(&tx_pre) as _, None, None);
    backend_pre.set_tcc_offset(15).unwrap();
    assert_eq!(
        tx_pre.inner.get_reg(uwcc_ec_reg::TCC_OFFSET_C),
        Some(uwcc_ec_reg::TCC_OFFSET_ENABLE_BIT | 15),
        "Pre-F-14 set_tcc_offset must retry 0x0786 write after claiming dead-man lease"
    );
    assert!(
        backend_pre.is_deadman_lease_claimed(),
        "Pre-F-14 fallback must update userspace dead-man lease state"
    );
    let claims_after_first = tx_pre
        .inner
        .journal()
        .iter()
        .filter(|w| {
            matches!(
                w,
                UwccTransportWrite::Heartbeat(hb)
                    if (hb.flags & ucc_hardware::uwcc::uapi::UWCC_HB_CLAIM) != 0
            )
        })
        .count();
    assert_eq!(
        claims_after_first, 1,
        "Pre-F-14 fallback must issue exactly one claim_fan_owner on first rejected write"
    );

    // Subsequent set_tcc_offset succeeds directly without re-claiming while lease is active.
    backend_pre.set_tcc_offset(20).unwrap();
    assert_eq!(
        tx_pre.inner.get_reg(uwcc_ec_reg::TCC_OFFSET_C),
        Some(uwcc_ec_reg::TCC_OFFSET_ENABLE_BIT | 20)
    );
    let claims_after_second = tx_pre
        .inner
        .journal()
        .iter()
        .filter(|w| {
            matches!(
                w,
                UwccTransportWrite::Heartbeat(hb)
                    if (hb.flags & ucc_hardware::uwcc::uapi::UWCC_HB_CLAIM) != 0
            )
        })
        .count();
    assert_eq!(claims_after_second, 1);
}
