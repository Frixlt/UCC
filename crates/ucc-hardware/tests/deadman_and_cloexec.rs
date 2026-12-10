// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests for Phase 0a-Kernel & Windows Preview Safety:
//! - `UwccHeartbeat` ABI size/alignment (`24` / `8`) and `UWCC_IOC_HEARTBEAT` (`0x09`)
//! - `O_CLOEXEC` (`FD_CLOEXEC`) on opened descriptors and `dup()` descriptor isolation
//! - Fail-closed dead-man behavior without `UWCC_FLAG_HAS_DEADMAN_TOKEN` or on `ENOTTY`
//! - Windows preview `C03` / `M16.WIN-PREVIEW-SAFETY` fail-closed manual fan control

use std::sync::Arc;
use ucc_hardware::uwcc::uapi::{
    MockUwccTransport, UwccHeartbeat, UwccTransport, UwccTransportWrite, UWCC_DEADMAN_DEFAULT_MS,
    UWCC_DEADMAN_MAX_MS, UWCC_DEADMAN_MIN_MS, UWCC_FLAG_HAS_DEADMAN, UWCC_FLAG_HAS_DEADMAN_TOKEN,
    UWCC_FLAG_HAS_EC, UWCC_HB_CLAIM, UWCC_IOC_HEARTBEAT, UWCC_MAGIC, UWCC_NR_HEARTBEAT,
};
use ucc_hardware::uwcc::{uwcc_ec_reg, RamFanCurve, UwccBackend};
use ucc_hardware::windows_wmi::{
    MockWmiEcTransport, WindowsWmiEcBackend, WmiPlatformLimits, WINDOWS_PREVIEW_FAN_FAIL_CLOSED_MSG,
};
use ucc_hardware::{PlatformBackend, PlatformError};

#[test]
fn uwcc_heartbeat_abi_layout_and_ioctl_number() {
    assert_eq!(std::mem::size_of::<UwccHeartbeat>(), 24);
    assert_eq!(
        std::mem::align_of::<UwccHeartbeat>(),
        std::mem::align_of::<u64>()
    );

    assert_eq!(UWCC_FLAG_HAS_DEADMAN, 1 << 9);
    assert_eq!(UWCC_FLAG_HAS_DEADMAN_TOKEN, 1 << 10);
    assert_eq!(UWCC_HB_CLAIM, 1 << 0);
    assert_eq!(UWCC_DEADMAN_MIN_MS, 5000);
    assert_eq!(UWCC_DEADMAN_MAX_MS, 30000);
    assert_eq!(UWCC_DEADMAN_DEFAULT_MS, 15000);
    assert_eq!(UWCC_NR_HEARTBEAT, 0x09);

    // Linux ioctl encoding: dir[31:30] | size[29:16] | type[15:8] | nr[7:0]
    let nr = (UWCC_IOC_HEARTBEAT & 0xFF) as u8;
    let ty = ((UWCC_IOC_HEARTBEAT >> 8) & 0xFF) as u8;
    let size = ((UWCC_IOC_HEARTBEAT >> 16) & 0x3FFF) as usize;
    let dir = (UWCC_IOC_HEARTBEAT >> 30) & 0x3;

    assert_eq!(nr, 0x09);
    assert_eq!(ty, UWCC_MAGIC);
    assert_eq!(size, 24);
    assert_eq!(dir, 3, "UWCC_IOC_HEARTBEAT must be _IOWR (dir == 3)");
}

#[cfg(unix)]
#[test]
fn open_with_cloexec_sets_fd_cloexec_and_dup_preserves_original_control() {
    use nix::libc;
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use tempfile::NamedTempFile;
    use ucc_hardware::uwcc::uapi::UwccDevice;

    let tmp = NamedTempFile::new().expect("create temp file");

    // 1. Direct OpenOptions with O_CLOEXEC sets FD_CLOEXEC.
    let raw_file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(tmp.path())
        .expect("open temp file with O_CLOEXEC");
    let raw_flags = unsafe { libc::fcntl(raw_file.as_raw_fd(), libc::F_GETFD) };
    assert!(raw_flags >= 0, "fcntl(F_GETFD) must succeed");
    assert_ne!(
        raw_flags & libc::FD_CLOEXEC,
        0,
        "OpenOptions with O_CLOEXEC must set FD_CLOEXEC"
    );

    // 2. UwccDevice::open rejects regular files and sets FD_CLOEXEC on a character device.
    assert!(UwccDevice::open(tmp.path()).is_err());
    let dev = UwccDevice::open("/dev/null").expect("open UwccDevice on /dev/null");
    let dev_fd = dev.as_raw_fd();
    let dev_flags = unsafe { libc::fcntl(dev_fd, libc::F_GETFD) };
    assert!(dev_flags >= 0, "fcntl(F_GETFD) on UwccDevice must succeed");
    assert_ne!(
        dev_flags & libc::FD_CLOEXEC,
        0,
        "UwccDevice::open must set FD_CLOEXEC"
    );

    // 3. dup() creates a descriptor without FD_CLOEXEC without clearing FD_CLOEXEC on the original.
    use std::os::fd::{FromRawFd, OwnedFd};
    let raw_dup = unsafe { libc::dup(dev_fd) };
    assert!(raw_dup >= 0, "dup() must succeed");
    // SAFETY: `raw_dup` is a freshly duplicated valid file descriptor owned exclusively here.
    let dup_fd = unsafe { OwnedFd::from_raw_fd(raw_dup) };
    let dup_flags = unsafe { libc::fcntl(dup_fd.as_raw_fd(), libc::F_GETFD) };
    assert!(dup_flags >= 0, "fcntl(F_GETFD) on dup fd must succeed");
    assert_eq!(
        dup_flags & libc::FD_CLOEXEC,
        0,
        "POSIX dup() clears FD_CLOEXEC only on the duplicated descriptor"
    );

    let orig_flags_after_dup = unsafe { libc::fcntl(dev_fd, libc::F_GETFD) };
    assert!(orig_flags_after_dup >= 0);
    assert_ne!(
        orig_flags_after_dup & libc::FD_CLOEXEC,
        0,
        "dup() must not disturb FD_CLOEXEC control on the original descriptor"
    );
    drop(dup_fd);
}

#[test]
fn deadman_fails_closed_without_capability_flag_or_on_enotty() {
    // 1. Missing UWCC_FLAG_HAS_DEADMAN_TOKEN -> fail-closed.
    let transport = MockUwccTransport::new();
    let mut info = transport.get_info().expect("get_info");
    info.flags = UWCC_FLAG_HAS_EC; // explicitly omit UWCC_FLAG_HAS_DEADMAN_TOKEN
    transport.set_info(info);

    assert!(!transport.has_deadman());
    assert!(matches!(
        transport.claim_fan_owner(UWCC_DEADMAN_DEFAULT_MS),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        transport.send_fan_heartbeat(1, 1, UWCC_DEADMAN_DEFAULT_MS),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(
        transport.journal().is_empty(),
        "no heartbeat ioctl should be emitted when UWCC_FLAG_HAS_DEADMAN_TOKEN is absent"
    );

    // 2. Kernel advertises flag, but ioctl returns ENOTTY -> fail-closed Unsupported.
    let enotty_transport = MockUwccTransport::new();
    assert!(enotty_transport.has_deadman());
    enotty_transport.set_fail_heartbeat_enotty(true);
    assert!(matches!(
        enotty_transport.claim_fan_owner(UWCC_DEADMAN_DEFAULT_MS),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        enotty_transport.send_fan_heartbeat(2, 7, UWCC_DEADMAN_DEFAULT_MS),
        Err(PlatformError::Unsupported(_))
    ));

    // 3. Valid kernel-issued dead-man claim + heartbeat + timeout bounds + C03 caller-gen rejection.
    enotty_transport.set_fail_heartbeat_enotty(false);
    // Caller-supplied non-zero owner_generation on CLAIM must be rejected.
    assert!(matches!(
        enotty_transport.heartbeat(UwccHeartbeat {
            seq: 0,
            owner_generation: 42,
            timeout_ms: UWCC_DEADMAN_DEFAULT_MS,
            flags: UWCC_HB_CLAIM,
        }),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        enotty_transport.heartbeat(UwccHeartbeat {
            seq: u64::MAX,
            owner_generation: 0,
            timeout_ms: UWCC_DEADMAN_DEFAULT_MS,
            flags: UWCC_HB_CLAIM,
        }),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        enotty_transport.heartbeat(UwccHeartbeat {
            seq: 1,
            owner_generation: 0,
            timeout_ms: UWCC_DEADMAN_DEFAULT_MS,
            flags: 0,
        }),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        enotty_transport.heartbeat(UwccHeartbeat {
            seq: u64::MAX,
            owner_generation: 1,
            timeout_ms: UWCC_DEADMAN_DEFAULT_MS,
            flags: 0,
        }),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        enotty_transport.heartbeat(UwccHeartbeat {
            seq: 0,
            owner_generation: 0,
            timeout_ms: UWCC_DEADMAN_DEFAULT_MS,
            flags: 1 << 1,
        }),
        Err(PlatformError::InvalidArgument(_))
    ));
    let token1 = enotty_transport
        .claim_fan_owner(UWCC_DEADMAN_DEFAULT_MS)
        .expect("claim_fan_owner should return kernel-issued token");
    assert_eq!(token1, 1);
    enotty_transport
        .send_fan_heartbeat(1, token1, UWCC_DEADMAN_MIN_MS)
        .expect("send_fan_heartbeat should succeed with kernel-issued token");
    assert!(matches!(
        enotty_transport.claim_fan_owner(UWCC_DEADMAN_MIN_MS - 1),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        enotty_transport.send_fan_heartbeat(2, token1, UWCC_DEADMAN_MAX_MS + 1),
        Err(PlatformError::InvalidArgument(_))
    ));
    // Subsequent CLAIM issues strictly monotonic token 2.
    let token2 = enotty_transport
        .claim_fan_owner(UWCC_DEADMAN_DEFAULT_MS)
        .expect("second claim_fan_owner should issue monotonic token");
    assert_eq!(token2, 2);

    let journal = enotty_transport.journal();
    assert_eq!(
        journal,
        vec![
            UwccTransportWrite::Heartbeat(UwccHeartbeat {
                seq: 0,
                owner_generation: 1,
                timeout_ms: UWCC_DEADMAN_DEFAULT_MS,
                flags: UWCC_HB_CLAIM,
            }),
            UwccTransportWrite::Heartbeat(UwccHeartbeat {
                seq: 1,
                owner_generation: 1,
                timeout_ms: UWCC_DEADMAN_MIN_MS,
                flags: 0,
            }),
            UwccTransportWrite::Heartbeat(UwccHeartbeat {
                seq: 0,
                owner_generation: 2,
                timeout_ms: UWCC_DEADMAN_DEFAULT_MS,
                flags: UWCC_HB_CLAIM,
            }),
        ]
    );
}

#[cfg(unix)]
#[test]
fn real_uwcc_device_on_regular_file_fails_closed_on_enotty() {
    use tempfile::NamedTempFile;
    use ucc_hardware::uwcc::uapi::UwccDevice;

    let tmp = NamedTempFile::new().expect("temp file");
    assert!(
        UwccDevice::open(tmp.path()).is_err(),
        "UwccDevice::open must reject non-char regular files"
    );
    assert!(
        ucc_hardware::uwcc::wmi_events::LinuxUinputEmitter::open(tmp.path()).is_err(),
        "LinuxUinputEmitter::open must reject non-char regular files"
    );
    let dev = UwccDevice::open("/dev/null").expect("open /dev/null as UwccDevice");

    // ioctl(UWCC_IOC_GET_INFO) on a regular file returns ENOTTY -> has_deadman() == false.
    assert!(!dev.has_deadman());
    assert!(matches!(
        dev.claim_fan_owner(UWCC_DEADMAN_DEFAULT_MS),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        dev.send_fan_heartbeat(1, 1, UWCC_DEADMAN_DEFAULT_MS),
        Err(PlatformError::Unsupported(_))
    ));
    // Direct heartbeat ioctl on a regular file returns ENOTTY -> mapped to PlatformError::Unsupported.
    assert!(matches!(
        dev.heartbeat(UwccHeartbeat {
            seq: 1,
            owner_generation: 1,
            timeout_ms: UWCC_DEADMAN_DEFAULT_MS,
            flags: 0,
        }),
        Err(PlatformError::Unsupported(_))
    ));
}

#[test]
fn windows_wmi_preview_manual_fan_control_is_fail_closed() {
    let transport = Arc::new(MockWmiEcTransport::new(true));
    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    assert!(
        !backend.capabilities().device.fan_control,
        "C03 / M16.WIN-PREVIEW-SAFETY: fan_control capability must be false in preview"
    );

    for (fan_idx, pct) in [(0usize, 50u8), (1usize, 80u8)] {
        let err = backend
            .set_fan_speed_percent(fan_idx, pct)
            .expect_err("manual fan write must fail closed in Windows preview");
        assert!(
            matches!(err, PlatformError::Unsupported(msg) if msg == WINDOWS_PREVIEW_FAN_FAIL_CLOSED_MSG && msg.contains("KMDF") && msg.contains("G-WIN-FAN")),
            "expected fail-closed Unsupported error citing KMDF / G-WIN-FAN, got {err:?}"
        );
    }

    assert!(
        transport.ops().is_empty(),
        "fail-closed manual fan write must not issue any EC WMI writes"
    );
}

#[test]
fn uwcc_backend_fails_closed_when_deadman_flag_absent() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    transport.set_reg(
        uwcc_ec_reg::FAN_CTRL_CAPS,
        uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
    );
    let mut info = transport.get_info().expect("get_info");
    info.flags &= !(UWCC_FLAG_HAS_DEADMAN | UWCC_FLAG_HAS_DEADMAN_TOKEN);
    transport.set_info(info);

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    let journal_before = transport.journal().len();

    assert!(
        !backend.capabilities().device.fan_control,
        "UwccBackend must report fan_control == false when UWCC_FLAG_HAS_DEADMAN_TOKEN is absent"
    );
    assert!(
        !backend.capabilities().device.fans_off_available,
        "UwccBackend must report fans_off_available == false when UWCC_FLAG_HAS_DEADMAN_TOKEN is absent"
    );
    assert!(matches!(
        backend.set_fan_speed_percent(0, 50),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        backend.set_fan_boost(true),
        Err(PlatformError::Unsupported(_))
    ));
    let curve = RamFanCurve::balanced_default();
    assert!(matches!(
        backend.apply_ramfan_curve(&curve),
        Err(PlatformError::Unsupported(_))
    ));
    assert_eq!(
        transport.journal().len(),
        journal_before,
        "fail-closed UwccBackend fan writes must not issue any EC or heartbeat writes"
    );
}

#[test]
fn uwcc_backend_without_deadman_keeps_telemetry_and_set_fans_auto() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info = transport.get_info().expect("get_info");
    info.flags &= !(UWCC_FLAG_HAS_DEADMAN | UWCC_FLAG_HAS_DEADMAN_TOKEN);
    transport.set_info(info);

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    assert!(
        !backend.capabilities().device.fan_control,
        "manual fan_control must be fail-closed without UWCC_FLAG_HAS_DEADMAN_TOKEN"
    );
    // Fan telemetry remains readable
    let _pct = backend
        .read_fan_speed_percent(0)
        .expect("read_fan_speed_percent telemetry must still work without dead-man");
    // Safe return-to-auto remains permitted
    backend
        .set_fans_auto()
        .expect("set_fans_auto must remain permitted without dead-man");
}

#[test]
fn deadman_disabled_when_api_version_mismatches() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info = transport.get_info().expect("get_info");
    info.api_version = info.api_version.wrapping_add(1);
    info.flags = UWCC_FLAG_HAS_EC | UWCC_FLAG_HAS_DEADMAN_TOKEN;
    transport.set_info(info);

    assert!(
        !transport.has_deadman(),
        "has_deadman() must return false when api_version != UWCC_API_VERSION"
    );
    assert!(matches!(
        transport.claim_fan_owner(UWCC_DEADMAN_DEFAULT_MS),
        Err(PlatformError::Unsupported(_))
    ));
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    assert!(!backend.capabilities().device.fan_control);
    assert!(backend.set_fan_speed_percent(0, 50).is_err());
}

#[test]
fn deadman_timeout_zero_requests_kernel_default() {
    let transport = MockUwccTransport::new();
    let tok = transport
        .claim_fan_owner(0)
        .expect("timeout_ms == 0 must be accepted as kernel default (15000 ms)");
    assert_eq!(tok, 1);
    transport
        .send_fan_heartbeat(1, tok, 0)
        .expect("heartbeat with timeout_ms == 0 must be accepted");
    assert!(matches!(
        transport.claim_fan_owner(1),
        Err(PlatformError::InvalidArgument(_))
    ));
}

#[test]
fn deadman_uapi_upgrade_compatibility_matrix() {
    // 1. New userspace + old kernel (legacy UWCC_FLAG_HAS_DEADMAN only, no UWCC_FLAG_HAS_DEADMAN_TOKEN):
    //    must report unsupported protected fan control BEFORE attempting to arm, while keeping
    //    telemetry and safe return-to-auto working.
    let old_kernel = Arc::new(MockUwccTransport::chassis_0x1a_default());
    old_kernel.set_reg(
        uwcc_ec_reg::FAN_CTRL_CAPS,
        uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
    );
    let mut old_info = old_kernel.get_info().expect("get_info");
    old_info.flags = (old_info.flags & !UWCC_FLAG_HAS_DEADMAN_TOKEN) | UWCC_FLAG_HAS_DEADMAN;
    old_kernel.set_info(old_info);

    assert!(
        !old_kernel.has_deadman(),
        "new userspace must not negotiate deadman against legacy _IOW kernel flag"
    );
    let backend_old_kern = UwccBackend::new(Arc::clone(&old_kernel) as _, None, None);
    let journal_before = old_kernel.journal().len();
    assert!(!backend_old_kern.capabilities().device.fan_control);
    assert!(!backend_old_kern.capabilities().device.fans_off_available);
    assert!(matches!(
        backend_old_kern.set_fan_speed_percent(0, 50),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        backend_old_kern.set_tdp(0, 45),
        Err(PlatformError::Unsupported(_))
    ));
    assert_eq!(
        old_kernel.journal().len(),
        journal_before,
        "fail-closed against legacy kernel must not emit any heartbeat or EC write"
    );
    // Safe telemetry & return-to-auto remain compatible across the upgrade boundary.
    backend_old_kern
        .read_fan_speed_percent(0)
        .expect("telemetry must remain supported on legacy kernel");
    backend_old_kern
        .set_fans_auto()
        .expect("set_fans_auto must remain supported on legacy kernel");

    // 2. Old userspace + new kernel:
    //    new kernel advertises UWCC_FLAG_HAS_DEADMAN_TOKEN and explicitly omits legacy
    //    UWCC_FLAG_HAS_DEADMAN so pre-C03 userspace fails closed before arming.
    let new_kernel = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let new_info = new_kernel.get_info().expect("get_info");
    assert_ne!(new_info.flags & UWCC_FLAG_HAS_DEADMAN_TOKEN, 0);
    assert_eq!(
        new_info.flags & UWCC_FLAG_HAS_DEADMAN,
        0,
        "new kernel must NOT advertise legacy UWCC_FLAG_HAS_DEADMAN bit"
    );

    // 3. Matched new userspace + new kernel:
    //    protected fan control is supported and uses kernel-issued monotonic token CLAIM.
    assert!(new_kernel.has_deadman());
    let backend_matched = UwccBackend::new(Arc::clone(&new_kernel) as _, None, None);
    assert!(backend_matched.capabilities().device.fan_control);
    backend_matched
        .set_fan_speed_percent(0, 60)
        .expect("matched build must allow protected manual fan control");
}

#[test]
fn issue_52_is_deadman_lease_claimed_reflects_true_ownership_and_auto_fan_stays_unclaimed() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

    // 1. Auto-fan mode: EC is available, lease has NOT been claimed yet.
    assert!(backend.is_available());
    assert!(
        !backend.is_deadman_lease_claimed(),
        "EC available in auto-fan mode must report deadman lease unclaimed before any manual write"
    );

    // Auto-fan operations and reads must stay unclaimed and emit zero heartbeat ioctls.
    backend
        .set_fans_auto()
        .expect("set_fans_auto succeeds in auto-fan mode");
    backend
        .set_fan_boost(false)
        .expect("set_fan_boost(false) in auto-fan mode must not claim deadman lease");
    let _ = backend
        .read_fan_speed_percent(0)
        .expect("read_fan_speed_percent succeeds in auto-fan mode");
    assert!(
        !backend.is_deadman_lease_claimed(),
        "auto-fan operations must keep deadman lease unclaimed"
    );
    assert!(
        transport
            .journal()
            .iter()
            .all(|w| !matches!(w, UwccTransportWrite::Heartbeat(_))),
        "auto-fan operations must not emit any heartbeat/claim ioctl"
    );

    // A no-op heartbeat_deadman() returns Ok(()) in auto-fan mode without claiming ownership.
    let journal_before = transport.journal().len();
    backend
        .heartbeat_deadman()
        .expect("heartbeat_deadman is a no-op when lease is unclaimed");
    assert_eq!(
        transport.journal().len(),
        journal_before,
        "heartbeat_deadman and is_deadman_lease_claimed must perform zero I/O while unclaimed"
    );
    assert!(
        !backend.is_deadman_lease_claimed(),
        "successful no-op heartbeat_deadman() must not mark deadman lease as claimed"
    );

    // 2. Manual write claims ownership; subsequent heartbeat emits a real Heartbeat ioctl and keeps lease claimed.
    backend
        .set_fan_speed_percent(0, 60)
        .expect("manual fan write claims deadman lease");
    assert!(backend.is_deadman_lease_claimed());
    backend
        .heartbeat_deadman()
        .expect("heartbeat succeeds while lease is claimed");
    assert!(backend.is_deadman_lease_claimed());
    let heartbeats: Vec<(u64, u32)> = transport
        .journal()
        .into_iter()
        .filter_map(|w| match w {
            UwccTransportWrite::Heartbeat(hb) => Some((hb.seq, hb.flags)),
            _ => None,
        })
        .collect();
    assert!(
        heartbeats.len() >= 2 && (heartbeats[0].1 & UWCC_HB_CLAIM) != 0 && heartbeats[1] == (1, 0),
        "expected CLAIM followed by seq=1 heartbeat in transport journal, got {heartbeats:?}"
    );

    // 3. Failing heartbeat clears is_deadman_lease_claimed() back to false.
    transport.set_fail_heartbeat_enotty(true);
    let err = backend
        .heartbeat_deadman()
        .expect_err("ENOTTY heartbeat must fail");
    assert!(matches!(err, PlatformError::Unsupported(_)));
    assert!(
        !backend.is_deadman_lease_claimed(),
        "failed heartbeat_deadman() must clear claimed state"
    );
    transport.set_fail_heartbeat_enotty(false);

    // 4. Resetting lease (e.g. after resume) clears claimed state back to false.
    backend
        .set_fan_speed_percent(0, 60)
        .expect("re-claim after fault");
    assert!(backend.is_deadman_lease_claimed());
    backend.reset_deadman_lease();
    assert!(!backend.is_deadman_lease_claimed());

    // 5. MockPlatformBackend defaults to false, supports toggling, and clears on heartbeat write fault.
    let mock = ucc_hardware::MockPlatformBackend::uniwill_default();
    assert!(!mock.is_deadman_lease_claimed());
    mock.set_mock_deadman_lease_claimed(true);
    assert!(mock.is_deadman_lease_claimed());
    mock.set_fail_writes(true);
    assert!(mock.heartbeat_deadman().is_err());
    assert!(!mock.is_deadman_lease_claimed());
    mock.set_fail_writes(false);
    mock.set_mock_deadman_lease_claimed(true);
    mock.reset_deadman_lease();
    assert!(!mock.is_deadman_lease_claimed());
}
