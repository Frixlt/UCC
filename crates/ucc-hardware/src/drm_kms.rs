// SPDX-License-Identifier: GPL-3.0-or-later

//! Non-probing Linux DRM KMS mode and active CRTC enumeration (`#65`).
//!
//! Queries live connector modes and the currently programmed CRTC mode directly from
//! `/dev/dri/cardN` without spawning compositor IPC or waking D3cold discrete GPUs (`ADR-04`).

use crate::Sysfs;
use std::collections::BTreeMap;
use std::path::Path;

/// Display mode resolution and integer refresh rate extracted from DRM KMS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrmKmsMode {
    pub width: i32,
    pub height: i32,
    pub refresh_hz: i32,
}

/// Snapshot of a connected DRM connector's available modes and active CRTC mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrmKmsConnectorModes {
    pub active_mode: Option<DrmKmsMode>,
    pub modes: Vec<DrmKmsMode>,
}

/// Maps `(connector_type, connector_type_id)` from `<drm/drm_mode.h>` to the kernel
/// sysfs/compositor connector name (e.g. `eDP-2`, `HDMI-A-1`, `DP-1`).
pub fn drm_connector_name(connector_type: u32, connector_type_id: u32) -> Option<String> {
    if connector_type_id == 0 {
        return None;
    }
    let prefix = match connector_type {
        1 => "VGA",
        2 => "DVI-I",
        3 => "DVI-D",
        4 => "DVI-A",
        5 => "Composite",
        6 => "SVIDEO",
        7 => "LVDS",
        8 => "Component",
        9 => "DIN",
        10 => "DP",
        11 => "HDMI-A",
        12 => "HDMI-B",
        13 => "TV",
        14 => "eDP",
        15 => "Virtual",
        16 => "DSI",
        17 => "DPI",
        18 => "Writeback",
        19 => "SPI",
        20 => "USB",
        _ => return None,
    };
    Some(format!("{prefix}-{connector_type_id}"))
}

/// Computes the rounded integer vertical refresh rate (Hz) from `drm_mode_modeinfo` timing fields,
/// falling back to the kernel-supplied `vrefresh` field when clock/total timing fields are zero.
pub fn compute_mode_refresh_hz(
    clock_khz: u32,
    htotal: u16,
    vtotal: u16,
    vscan: u16,
    flags: u32,
    vrefresh: u32,
) -> Option<i32> {
    const DRM_MODE_FLAG_INTERLACE: u32 = 1 << 4;

    if clock_khz > 0 && htotal > 0 && vtotal > 0 {
        let mut num = u64::from(clock_khz).saturating_mul(1000);
        if (flags & DRM_MODE_FLAG_INTERLACE) != 0 {
            num = num.saturating_mul(2);
        }
        let vscan_eff = if vscan > 1 { u64::from(vscan) } else { 1 };
        let den = u64::from(htotal)
            .saturating_mul(u64::from(vtotal))
            .saturating_mul(vscan_eff);
        if den > 0 {
            let hz = ((num as f64) / (den as f64)).round() as i32;
            if (1..=1000).contains(&hz) {
                return Some(hz);
            }
        }
    }

    if (1..=1000).contains(&vrefresh) {
        Some(vrefresh as i32)
    } else {
        None
    }
}

/// Groups a flat slice of KMS modes into resolution order (largest pixel area first) and
/// deduplicated descending refresh-rate lists matching `GetDisplayModesJSON`.
#[allow(clippy::type_complexity)]
pub fn group_drm_kms_modes(
    modes: &[DrmKmsMode],
) -> (Vec<(i32, i32)>, BTreeMap<(i32, i32), Vec<i32>>) {
    let mut grouped: BTreeMap<(i32, i32), Vec<i32>> = BTreeMap::new();
    for mode in modes {
        if mode.width <= 0 || mode.height <= 0 || mode.refresh_hz <= 0 {
            continue;
        }
        let rates = grouped.entry((mode.width, mode.height)).or_default();
        if !rates.contains(&mode.refresh_hz) {
            rates.push(mode.refresh_hz);
        }
    }
    for rates in grouped.values_mut() {
        rates.sort_unstable_by(|a, b| b.cmp(a));
    }
    let mut order: Vec<(i32, i32)> = grouped.keys().copied().collect();
    order.sort_unstable_by(|a, b| {
        (i64::from(b.0) * i64::from(b.1))
            .cmp(&(i64::from(a.0) * i64::from(a.1)))
            .then_with(|| b.0.cmp(&a.0))
    });
    (order, grouped)
}

/// Validates a DRM primary card name (`card<digits>`) and checks `device/power/runtime_status`
/// before touching `/dev/dri/cardN` so suspended D3cold discrete GPUs are never woken (`ADR-04`).
pub fn drm_card_is_runtime_active(sys_root: &Path, sysfs: &dyn Sysfs, card_name: &str) -> bool {
    let Some(suffix) = card_name.strip_prefix("card") else {
        return false;
    };
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let status_path = sys_root
        .join("sys/class/drm")
        .join(card_name)
        .join("device/power/runtime_status");
    sysfs
        .read(&status_path)
        .ok()
        .is_some_and(|status| matches!(status.trim(), "active" | "unsupported"))
}

#[cfg(target_os = "linux")]
mod linux_ioctl {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    #[allow(clippy::unnecessary_cast)]
    const DRM_IOCTL_MODE_GETRESOURCES: u64 =
        nix::request_code_readwrite!(b'd', 0xA0, std::mem::size_of::<DrmModeCardRes>()) as u32
            as u64;
    #[allow(clippy::unnecessary_cast)]
    const DRM_IOCTL_MODE_GETCRTC: u64 =
        nix::request_code_readwrite!(b'd', 0xA1, std::mem::size_of::<DrmModeCrtc>()) as u32 as u64;
    #[allow(clippy::unnecessary_cast)]
    const DRM_IOCTL_MODE_GETENCODER: u64 =
        nix::request_code_readwrite!(b'd', 0xA6, std::mem::size_of::<DrmModeGetEncoder>()) as u32
            as u64;
    #[allow(clippy::unnecessary_cast)]
    const DRM_IOCTL_MODE_GETCONNECTOR: u64 =
        nix::request_code_readwrite!(b'd', 0xA7, std::mem::size_of::<DrmModeGetConnector>()) as u32
            as u64;

    const DRM_MODE_CONNECTED: u32 = 1;
    const INITIAL_MODES_CAP: usize = 64;
    const MAX_RESOURCES: usize = 256;
    const MAX_MODES: usize = 512;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeCardRes {
        fb_id_ptr: u64,
        crtc_id_ptr: u64,
        connector_id_ptr: u64,
        encoder_id_ptr: u64,
        count_fbs: u32,
        count_crtcs: u32,
        count_connectors: u32,
        count_encoders: u32,
        min_width: u32,
        max_width: u32,
        min_height: u32,
        max_height: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeModeInfo {
        clock: u32,
        hdisplay: u16,
        hsync_start: u16,
        hsync_end: u16,
        htotal: u16,
        hskew: u16,
        vdisplay: u16,
        vsync_start: u16,
        vsync_end: u16,
        vtotal: u16,
        vscan: u16,
        vrefresh: u32,
        flags: u32,
        mode_type: u32,
        name: [u8; 32],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeGetConnector {
        encoders_ptr: u64,
        modes_ptr: u64,
        props_ptr: u64,
        prop_values_ptr: u64,
        count_modes: u32,
        count_props: u32,
        count_encoders: u32,
        encoder_id: u32,
        connector_id: u32,
        connector_type: u32,
        connector_type_id: u32,
        connection: u32,
        mm_width: u32,
        mm_height: u32,
        subpixel: u32,
        pad: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeGetEncoder {
        encoder_id: u32,
        encoder_type: u32,
        crtc_id: u32,
        possible_crtcs: u32,
        possible_clones: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DrmModeCrtc {
        set_connectors_ptr: u64,
        count_connectors: u32,
        crtc_id: u32,
        fb_id: u32,
        x: u32,
        y: u32,
        gamma_size: u32,
        mode_valid: u32,
        mode: DrmModeModeInfo,
    }

    // Verify exact ABI sizes against Linux <drm/drm_mode.h>.
    const _: () = assert!(std::mem::size_of::<DrmModeCardRes>() == 64);
    const _: () = assert!(std::mem::size_of::<DrmModeModeInfo>() == 68);
    const _: () = assert!(std::mem::size_of::<DrmModeGetConnector>() == 80);
    const _: () = assert!(std::mem::size_of::<DrmModeGetEncoder>() == 20);
    const _: () = assert!(std::mem::size_of::<DrmModeCrtc>() == 104);

    fn drm_ioctl<T>(file: &File, request: u64, arg: &mut T) -> Result<(), std::io::Error> {
        const MAX_EINTR_RETRIES: usize = 16;
        let mut last_err = std::io::Error::from_raw_os_error(libc::EINTR);
        for attempt in 0..=MAX_EINTR_RETRIES {
            // SAFETY: `file` is a valid open DRM device descriptor and `arg` points to a
            // properly aligned `#[repr(C)]` struct matching the Linux DRM UAPI payload for `request`.
            let rc =
                unsafe { libc::ioctl(file.as_raw_fd(), request as libc::Ioctl, arg as *mut T) };
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) if attempt < MAX_EINTR_RETRIES => {
                    last_err = err;
                    continue;
                }
                Some(libc::EAGAIN) if attempt < MAX_EINTR_RETRIES => {
                    last_err = err;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                _ => return Err(err),
            }
        }
        Err(last_err)
    }

    fn mode_info_to_kms_mode(info: &DrmModeModeInfo) -> Option<DrmKmsMode> {
        let width = i32::from(info.hdisplay);
        let height = i32::from(info.vdisplay);
        if width <= 0 || height <= 0 {
            return None;
        }
        let refresh_hz = compute_mode_refresh_hz(
            info.clock,
            info.htotal,
            info.vtotal,
            info.vscan,
            info.flags,
            info.vrefresh,
        )?;
        Some(DrmKmsMode {
            width,
            height,
            refresh_hz,
        })
    }

    pub(super) fn open_drm_card_readonly(path: &Path) -> Option<File> {
        #[allow(clippy::disallowed_methods)] // O_CLOEXEC|O_NOFOLLOW|O_NONBLOCK char device open
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        if !file.metadata().ok()?.file_type().is_char_device() {
            return None;
        }
        Some(file)
    }

    fn query_active_crtc_mode(file: &File, encoder_id: u32) -> Option<DrmKmsMode> {
        if encoder_id == 0 {
            return None;
        }
        let mut enc = DrmModeGetEncoder {
            encoder_id,
            ..Default::default()
        };
        drm_ioctl(file, DRM_IOCTL_MODE_GETENCODER, &mut enc).ok()?;
        if enc.crtc_id == 0 {
            return None;
        }
        let mut crtc = DrmModeCrtc {
            crtc_id: enc.crtc_id,
            ..Default::default()
        };
        drm_ioctl(file, DRM_IOCTL_MODE_GETCRTC, &mut crtc).ok()?;
        if crtc.mode_valid == 0 {
            return None;
        }
        mode_info_to_kms_mode(&crtc.mode)
    }

    fn get_connector_non_probing(
        file: &File,
        connector_id: u32,
    ) -> Option<(DrmModeGetConnector, Vec<DrmModeModeInfo>)> {
        let mut modes = vec![DrmModeModeInfo::default(); INITIAL_MODES_CAP];
        let mut conn = DrmModeGetConnector {
            connector_id,
            modes_ptr: modes.as_mut_ptr() as u64,
            // Non-zero `count_modes` tells the kernel to return cached KMS modes without
            // triggering an intrusive DDC hardware probe (`fill_modes`).
            count_modes: INITIAL_MODES_CAP as u32,
            ..Default::default()
        };
        drm_ioctl(file, DRM_IOCTL_MODE_GETCONNECTOR, &mut conn).ok()?;
        if (conn.count_modes as usize) > MAX_MODES {
            return None;
        }
        let actual = conn.count_modes as usize;
        if actual > modes.len() {
            modes.resize_with(actual, DrmModeModeInfo::default);
            let mut grown = DrmModeGetConnector {
                connector_id,
                modes_ptr: modes.as_mut_ptr() as u64,
                count_modes: actual as u32,
                ..Default::default()
            };
            drm_ioctl(file, DRM_IOCTL_MODE_GETCONNECTOR, &mut grown).ok()?;
            if (grown.count_modes as usize) > modes.len() {
                return None;
            }
            let final_count = grown.count_modes as usize;
            modes.truncate(final_count);
            return Some((grown, modes));
        }
        modes.truncate(actual);
        Some((conn, modes))
    }

    pub(super) fn query_connector(
        sys_root: &Path,
        sysfs: &dyn Sysfs,
        card_name: &str,
        connector_name: &str,
    ) -> Option<DrmKmsConnectorModes> {
        if !drm_card_is_runtime_active(sys_root, sysfs, card_name) {
            return None;
        }
        let dev_path = sys_root.join("dev/dri").join(card_name);
        let file = open_drm_card_readonly(&dev_path)?;

        let mut res_counts = DrmModeCardRes::default();
        drm_ioctl(&file, DRM_IOCTL_MODE_GETRESOURCES, &mut res_counts).ok()?;
        if (res_counts.count_connectors as usize) > MAX_RESOURCES {
            return None;
        }
        let conn_count = res_counts.count_connectors as usize;
        if conn_count == 0 {
            return None;
        }

        let mut connector_ids = vec![0u32; conn_count];
        let mut res = DrmModeCardRes {
            connector_id_ptr: connector_ids.as_mut_ptr() as u64,
            count_connectors: conn_count as u32,
            ..Default::default()
        };
        drm_ioctl(&file, DRM_IOCTL_MODE_GETRESOURCES, &mut res).ok()?;
        if (res.count_connectors as usize) > MAX_RESOURCES {
            return None;
        }
        let actual = (res.count_connectors as usize).min(MAX_RESOURCES);
        if actual > connector_ids.len() {
            connector_ids.resize(actual, 0);
            let mut grown = DrmModeCardRes {
                connector_id_ptr: connector_ids.as_mut_ptr() as u64,
                count_connectors: actual as u32,
                ..Default::default()
            };
            drm_ioctl(&file, DRM_IOCTL_MODE_GETRESOURCES, &mut grown).ok()?;
            if (grown.count_connectors as usize) > connector_ids.len() {
                return None;
            }
            let final_count = grown.count_connectors as usize;
            connector_ids.truncate(final_count);
        } else {
            connector_ids.truncate(actual);
        }

        for connector_id in connector_ids {
            let Some((conn, raw_modes)) = get_connector_non_probing(&file, connector_id) else {
                continue;
            };
            if conn.connection != DRM_MODE_CONNECTED {
                continue;
            }
            let Some(name) = drm_connector_name(conn.connector_type, conn.connector_type_id) else {
                continue;
            };
            if !name.eq_ignore_ascii_case(connector_name) {
                continue;
            }

            let modes: Vec<DrmKmsMode> =
                raw_modes.iter().filter_map(mode_info_to_kms_mode).collect();
            let active_mode = query_active_crtc_mode(&file, conn.encoder_id);
            return Some(DrmKmsConnectorModes { active_mode, modes });
        }
        None
    }
}

/// Queries live kernel KMS modes and active CRTC refresh rate for `card_name`/`connector_name`.
pub fn query_drm_kms_connector_modes(
    sys_root: &Path,
    sysfs: &dyn Sysfs,
    card_name: &str,
    connector_name: &str,
) -> Option<DrmKmsConnectorModes> {
    #[cfg(target_os = "linux")]
    {
        linux_ioctl::query_connector(sys_root, sysfs, card_name, connector_name)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (sys_root, sysfs, card_name, connector_name);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MockSysfs;
    use std::sync::Arc;

    #[test]
    fn maps_standard_drm_connector_names() {
        assert_eq!(drm_connector_name(14, 2).as_deref(), Some("eDP-2"));
        assert_eq!(drm_connector_name(10, 1).as_deref(), Some("DP-1"));
        assert_eq!(drm_connector_name(11, 1).as_deref(), Some("HDMI-A-1"));
        assert_eq!(drm_connector_name(16, 1).as_deref(), Some("DSI-1"));
        assert_eq!(drm_connector_name(14, 0), None);
        assert_eq!(drm_connector_name(999, 1), None);
    }

    #[test]
    fn computes_mode_refresh_hz_including_240hz_60hz_interlace_and_vrefresh_fallback() {
        // 2560x1600 @ 240 Hz: pclk = 1_078_426 kHz, htotal = 2720, vtotal = 1652
        assert_eq!(
            compute_mode_refresh_hz(1_078_426, 2720, 1652, 0, 0, 240),
            Some(240)
        );
        // 2560x1600 @ 60 Hz: pclk = 269_610 kHz, htotal = 2720, vtotal = 1652
        assert_eq!(
            compute_mode_refresh_hz(269_610, 2720, 1652, 0, 0, 60),
            Some(60)
        );
        // Interlaced timing doubles effective field rate
        assert_eq!(
            compute_mode_refresh_hz(74_250, 2200, 1125, 0, 1 << 4, 60),
            Some(60)
        );
        // vscan = 2 halves vertical refresh
        assert_eq!(
            compute_mode_refresh_hz(148_500, 2200, 1125, 2, 0, 30),
            Some(30)
        );
        // Fallback to vrefresh when timing fields are zeroed
        assert_eq!(compute_mode_refresh_hz(0, 0, 0, 0, 0, 144), Some(144));
        // Out of valid range rejected
        assert_eq!(compute_mode_refresh_hz(0, 0, 0, 0, 0, 0), None);
        assert_eq!(compute_mode_refresh_hz(0, 0, 0, 0, 0, 5000), None);
    }

    #[test]
    fn groups_and_deduplicates_modes_sorted_by_resolution_and_refresh() {
        let modes = vec![
            DrmKmsMode {
                width: 1920,
                height: 1200,
                refresh_hz: 60,
            },
            DrmKmsMode {
                width: 2560,
                height: 1600,
                refresh_hz: 60,
            },
            DrmKmsMode {
                width: 2560,
                height: 1600,
                refresh_hz: 240,
            },
            DrmKmsMode {
                width: 2560,
                height: 1600,
                refresh_hz: 240,
            },
        ];
        let (order, grouped) = group_drm_kms_modes(&modes);
        assert_eq!(order, vec![(2560, 1600), (1920, 1200)]);
        assert_eq!(grouped[&(2560, 1600)], vec![240, 60]);
        assert_eq!(grouped[&(1920, 1200)], vec![60]);
    }

    #[test]
    fn runtime_active_guard_blocks_suspended_and_invalid_cards() {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        let active_path = tmp
            .path()
            .join("sys/class/drm/card0/device/power/runtime_status");
        let suspended_path = tmp
            .path()
            .join("sys/class/drm/card1/device/power/runtime_status");
        let unsupported_path = tmp
            .path()
            .join("sys/class/drm/card3/device/power/runtime_status");
        sysfs.set_file(&active_path, "active\n");
        sysfs.set_file(&suspended_path, "suspended\n");
        sysfs.set_file(&unsupported_path, "unsupported\n");

        assert!(drm_card_is_runtime_active(
            tmp.path(),
            sysfs.as_ref(),
            "card0"
        ));
        assert!(drm_card_is_runtime_active(
            tmp.path(),
            sysfs.as_ref(),
            "card3"
        ));
        assert!(!drm_card_is_runtime_active(
            tmp.path(),
            sysfs.as_ref(),
            "card1"
        ));
        assert!(!drm_card_is_runtime_active(
            tmp.path(),
            sysfs.as_ref(),
            "card2"
        ));
        assert!(!drm_card_is_runtime_active(
            tmp.path(),
            sysfs.as_ref(),
            "renderD128"
        ));
        assert!(!drm_card_is_runtime_active(
            tmp.path(),
            sysfs.as_ref(),
            "card0/../card0"
        ));
        assert!(
            query_drm_kms_connector_modes(tmp.path(), sysfs.as_ref(), "card1", "eDP-1").is_none()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_drm_card_readonly_rejects_non_char_and_fifo_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let reg = dir.path().join("regular_file");
        std::fs::write(&reg, b"not a drm device").expect("write regular file");
        assert!(
            linux_ioctl::open_drm_card_readonly(&reg).is_none(),
            "regular file must be rejected by open_drm_card_readonly"
        );

        let fifo = dir.path().join("test_fifo");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).expect("CString fifo path");
        // SAFETY: `c_fifo` is a valid NUL-terminated path in a temporary directory.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo must succeed");
        assert!(
            linux_ioctl::open_drm_card_readonly(&fifo).is_none(),
            "FIFO must return None without blocking (O_NONBLOCK + S_IFCHR)"
        );

        assert!(
            linux_ioctl::open_drm_card_readonly(Path::new("/dev/null")).is_some(),
            "character device (/dev/null) must be accepted by open_drm_card_readonly"
        );
    }
}
