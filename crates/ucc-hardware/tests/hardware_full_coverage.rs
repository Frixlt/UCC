// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic integration tests covering `efi_mux`, `drm_kms`, `traits`, `nvml`, and `uwcc`.
//!
//! Zero real host `/sys`, `/proc`, or `/dev` I/O: all filesystem/sysfs/PCI/EFI tests run inside
//! `tempfile::TempDir`, `MockSysfs`, `ScopedSysfs`, mock `WindowsD3ColdProbe`, and scripted
//! `UwccTransport` implementations.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

use ucc_hardware::drm_kms::{
    compute_mode_refresh_hz, drm_card_is_runtime_active, drm_connector_name, group_drm_kms_modes,
    query_drm_kms_connector_modes, DrmKmsMode,
};
use ucc_hardware::efi_mux::{
    oem_mux_mode_matches_boot_mode, read_uniwill_oem_mux_mode, try_write_uniwill_oem_mux_mode,
    UniwillOemMuxWriteOutcome, UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET,
    UNIWILL_OEM_MAGIC_EFIVAR_ATTRS, UNIWILL_OEM_MAGIC_EFIVAR_LEN,
    UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH,
};
#[cfg(unix)]
use ucc_hardware::nvml::NvmlWrapper;
use ucc_hardware::nvml::{
    GpuRuntimeStatus, NvidiaPowerGuard, NvmlError, WindowsD3ColdProbe, WindowsGpuPowerEntry,
};
use ucc_hardware::{
    retry_eintr_bounded, uwcc_ec_reg, MockSysfs, MuxBootMode, PlatformBackend, PlatformError,
    RamFanCurve, ScopedSysfs, SmrwPowerLimits, Sysfs, SysfsRoot, ThermalCycleEvidence,
    ThermalCycleProof, ThermalPolicyVerdict, UwccBackend, UwccInfo, UwccMuxState, UwccSmrw,
    UwccTransport, UwccWmiEvent, CHASSIS_PROJECT_0X1A, DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
    UWCC_API_VERSION, UWCC_FLAG_HAS_DEADMAN_TOKEN, UWCC_FLAG_HAS_EC, UWCC_FLAG_HAS_MUX,
    UWCC_FLAG_HAS_PWBT, UWCC_FLAG_HAS_SMRW, UWCC_FLAG_HAS_WMI_EVENTS,
};
#[cfg(unix)]
use ucc_hardware::{ProcessRunner, RealProcessRunner};

// ============================================================================
// 1. EFI MUX (`crates/ucc-hardware/src/efi_mux.rs`)
// ============================================================================

fn write_mock_efivar(root: &Path, bytes: &[u8]) -> PathBuf {
    let path = root.join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);
    fs::create_dir_all(path.parent().expect("efivar parent")).expect("mkdir efivars");
    fs::write(&path, bytes).expect("write efivar");
    path
}

fn valid_efivar_bytes(mode_byte: u8) -> [u8; UNIWILL_OEM_MAGIC_EFIVAR_LEN] {
    let mut buf = [0x5Au8; UNIWILL_OEM_MAGIC_EFIVAR_LEN];
    buf[..4].copy_from_slice(&UNIWILL_OEM_MAGIC_EFIVAR_ATTRS);
    buf[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET] = mode_byte;
    buf
}

#[test]
fn efi_mux_mode_equivalence_and_read_validation() {
    assert!(oem_mux_mode_matches_boot_mode(
        MuxBootMode::MsHybrid,
        MuxBootMode::Dynamic
    ));
    assert!(oem_mux_mode_matches_boot_mode(
        MuxBootMode::Dynamic,
        MuxBootMode::MsHybrid
    ));
    assert!(oem_mux_mode_matches_boot_mode(
        MuxBootMode::DgpuOnly,
        MuxBootMode::DgpuOnly
    ));
    assert!(!oem_mux_mode_matches_boot_mode(
        MuxBootMode::DgpuOnly,
        MuxBootMode::IgpuOnly
    ));
    assert!(!oem_mux_mode_matches_boot_mode(
        MuxBootMode::MsHybrid,
        MuxBootMode::DgpuOnly
    ));

    // Non-file (directory) at efivar path -> None
    let dir_tmp = TempDir::new().expect("tempdir");
    let dir_path = dir_tmp.path().join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);
    fs::create_dir_all(&dir_path).expect("mkdir as efivar");
    assert_eq!(read_uniwill_oem_mux_mode(dir_tmp.path()), None);

    // Valid header & length, but Unknown mode byte (0x00 and 0xFF) -> None
    let unk_tmp = TempDir::new().expect("tempdir");
    write_mock_efivar(unk_tmp.path(), &valid_efivar_bytes(0x00));
    assert_eq!(read_uniwill_oem_mux_mode(unk_tmp.path()), None);
    write_mock_efivar(unk_tmp.path(), &valid_efivar_bytes(0xFF));
    assert_eq!(read_uniwill_oem_mux_mode(unk_tmp.path()), None);

    // Wrong length (too short / too long) and wrong attribute header -> None
    let bad_tmp = TempDir::new().expect("tempdir");
    write_mock_efivar(bad_tmp.path(), &[0x07, 0x00, 0x00, 0x00, 0x01]);
    assert_eq!(read_uniwill_oem_mux_mode(bad_tmp.path()), None);

    let mut oversized = valid_efivar_bytes(3).to_vec();
    oversized.push(0x99);
    write_mock_efivar(bad_tmp.path(), &oversized);
    assert_eq!(read_uniwill_oem_mux_mode(bad_tmp.path()), None);

    let mut bad_attrs = valid_efivar_bytes(3);
    bad_attrs[0] = 0x05;
    write_mock_efivar(bad_tmp.path(), &bad_attrs);
    assert_eq!(read_uniwill_oem_mux_mode(bad_tmp.path()), None);
}

#[cfg(unix)]
#[test]
fn efi_mux_read_rejects_symlink_via_o_nofollow() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let real_file = tmp.path().join("real_oem_var");
    fs::write(&real_file, valid_efivar_bytes(3)).expect("write target");
    let link_path = tmp.path().join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);
    fs::create_dir_all(link_path.parent().expect("parent")).expect("mkdir");
    symlink(&real_file, &link_path).expect("symlink");

    assert_eq!(read_uniwill_oem_mux_mode(tmp.path()), None);
}

#[test]
fn efi_mux_write_guards_and_roundtrip() {
    let tmp = TempDir::new().expect("tempdir");
    let path = write_mock_efivar(tmp.path(), &valid_efivar_bytes(3)); // MsHybrid

    // Target Unknown -> NotApplicable
    assert_eq!(
        try_write_uniwill_oem_mux_mode(
            tmp.path(),
            MuxBootMode::Unknown,
            Some(MuxBootMode::MsHybrid),
            None,
        )
        .expect("unknown target"),
        UniwillOemMuxWriteOutcome::NotApplicable
    );

    // Missing current_boot_mode -> NotApplicable
    assert_eq!(
        try_write_uniwill_oem_mux_mode(tmp.path(), MuxBootMode::DgpuOnly, None, None)
            .expect("none boot mode"),
        UniwillOemMuxWriteOutcome::NotApplicable
    );

    // Cross-check mismatch -> NotApplicable
    assert_eq!(
        try_write_uniwill_oem_mux_mode(
            tmp.path(),
            MuxBootMode::DgpuOnly,
            Some(MuxBootMode::IgpuOnly),
            Some(MuxBootMode::DgpuOnly),
        )
        .expect("mismatch"),
        UniwillOemMuxWriteOutcome::NotApplicable
    );

    // Same mode -> Unchanged
    assert_eq!(
        try_write_uniwill_oem_mux_mode(
            tmp.path(),
            MuxBootMode::MsHybrid,
            Some(MuxBootMode::Dynamic),
            None,
        )
        .expect("unchanged"),
        UniwillOemMuxWriteOutcome::Unchanged
    );

    // Cross-check succeeds via pending_boot_mode even when current_boot_mode disagrees
    assert_eq!(
        try_write_uniwill_oem_mux_mode(
            tmp.path(),
            MuxBootMode::DgpuOnly,
            Some(MuxBootMode::IgpuOnly),
            Some(MuxBootMode::Dynamic),
        )
        .expect("write via pending"),
        UniwillOemMuxWriteOutcome::Written
    );
    assert_eq!(
        read_uniwill_oem_mux_mode(tmp.path()),
        Some(MuxBootMode::DgpuOnly)
    );
    let raw = fs::read(&path).expect("read back");
    assert_eq!(raw.len(), UNIWILL_OEM_MAGIC_EFIVAR_LEN);
    assert_eq!(
        raw[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET],
        MuxBootMode::DgpuOnly.to_raw().expect("dgpu raw") as u8
    );
    assert_eq!(raw[4], 0x5A, "other payload bytes must be preserved");
}

// ============================================================================
// 2. DRM KMS (`crates/ucc-hardware/src/drm_kms.rs`)
// ============================================================================

#[test]
fn drm_connector_name_covers_all_kernel_types_and_invalid_inputs() {
    let expected: &[(u32, &str)] = &[
        (1, "VGA"),
        (2, "DVI-I"),
        (3, "DVI-D"),
        (4, "DVI-A"),
        (5, "Composite"),
        (6, "SVIDEO"),
        (7, "LVDS"),
        (8, "Component"),
        (9, "DIN"),
        (10, "DP"),
        (11, "HDMI-A"),
        (12, "HDMI-B"),
        (13, "TV"),
        (14, "eDP"),
        (15, "Virtual"),
        (16, "DSI"),
        (17, "DPI"),
        (18, "Writeback"),
        (19, "SPI"),
        (20, "USB"),
    ];
    for &(ty, prefix) in expected {
        assert_eq!(
            drm_connector_name(ty, 2).as_deref(),
            Some(format!("{prefix}-2").as_str())
        );
    }
    assert_eq!(drm_connector_name(0, 1), None);
    assert_eq!(drm_connector_name(21, 1), None);
    assert_eq!(drm_connector_name(14, 0), None);
}

#[test]
fn drm_compute_mode_refresh_hz_covers_vscan_interlace_and_out_of_range_fallback() {
    const DRM_MODE_FLAG_INTERLACE: u32 = 1 << 4;

    // Double-scan (`vscan = 2`) halves the effective refresh rate
    let normal = compute_mode_refresh_hz(148_500, 2200, 1125, 1, 0, 0).expect("60 Hz");
    let dbl = compute_mode_refresh_hz(148_500, 2200, 1125, 2, 0, 0).expect("30 Hz");
    assert_eq!(normal, 60);
    assert_eq!(dbl, 30);

    // Interlaced doubles field rate
    let interlaced =
        compute_mode_refresh_hz(74_250, 2200, 1125, 0, DRM_MODE_FLAG_INTERLACE, 0).expect("60i");
    assert_eq!(interlaced, 60);

    // Computed Hz > 1000 falls through to vrefresh fallback
    assert_eq!(
        compute_mode_refresh_hz(500_000, 10, 10, 0, 0, 144),
        Some(144)
    );
    // Computed Hz > 1000 and invalid vrefresh -> None
    assert_eq!(compute_mode_refresh_hz(500_000, 10, 10, 0, 0, 0), None);
    assert_eq!(compute_mode_refresh_hz(500_000, 10, 10, 0, 0, 1001), None);
    // Computed Hz == 0 falls through to vrefresh
    assert_eq!(compute_mode_refresh_hz(1, 60000, 60000, 0, 0, 60), Some(60));
}

#[test]
fn drm_group_modes_filters_invalid_deduplicates_and_breaks_area_ties_by_width() {
    let modes = vec![
        DrmKmsMode {
            width: 0,
            height: 1080,
            refresh_hz: 60,
        },
        DrmKmsMode {
            width: 1920,
            height: 0,
            refresh_hz: 60,
        },
        DrmKmsMode {
            width: 1920,
            height: 1080,
            refresh_hz: -1,
        },
        // Equal pixel area: 1200x1200 == 1_440_000 == 1600x900; wider 1600x900 must come first
        DrmKmsMode {
            width: 1200,
            height: 1200,
            refresh_hz: 60,
        },
        DrmKmsMode {
            width: 1600,
            height: 900,
            refresh_hz: 60,
        },
        DrmKmsMode {
            width: 1600,
            height: 900,
            refresh_hz: 120,
        },
        DrmKmsMode {
            width: 1600,
            height: 900,
            refresh_hz: 120,
        },
    ];
    let (order, grouped) = group_drm_kms_modes(&modes);
    assert_eq!(order, vec![(1600, 900), (1200, 1200)]);
    assert_eq!(grouped[&(1600, 900)], vec![120, 60]);
    assert_eq!(grouped[&(1200, 1200)], vec![60]);
}

#[test]
fn drm_card_runtime_guard_and_query_connector_isolated_tempdir() {
    let tmp = TempDir::new().expect("tempdir");
    let sysfs = MockSysfs::new();
    let status_path = tmp
        .path()
        .join("sys/class/drm/card0/device/power/runtime_status");

    // Invalid card names rejected before touching sysfs
    assert!(!drm_card_is_runtime_active(
        tmp.path(),
        &sysfs,
        "renderD128"
    ));
    assert!(!drm_card_is_runtime_active(tmp.path(), &sysfs, "card"));
    assert!(!drm_card_is_runtime_active(
        tmp.path(),
        &sysfs,
        "card0-eDP-1"
    ));

    // Suspended card returns None without opening /dev/dri/card0
    sysfs.set_file(&status_path, "suspended\n");
    assert!(!drm_card_is_runtime_active(tmp.path(), &sysfs, "card0"));
    assert_eq!(
        query_drm_kms_connector_modes(tmp.path(), &sysfs, "card0", "eDP-1"),
        None
    );

    // Active card, missing /dev/dri/card0 -> open_drm_card_readonly returns None
    sysfs.set_file(&status_path, "active\n");
    assert!(drm_card_is_runtime_active(tmp.path(), &sysfs, "card0"));
    assert_eq!(
        query_drm_kms_connector_modes(tmp.path(), &sysfs, "card0", "eDP-1"),
        None
    );

    // Active card, regular file at TempDir/dev/dri/card0 -> opens file and DRM ioctl fails ENOTTY -> None
    let fake_dev = tmp.path().join("dev/dri/card0");
    fs::create_dir_all(fake_dev.parent().expect("parent")).expect("mkdir dri");
    fs::write(&fake_dev, b"").expect("create fake card0");
    assert_eq!(
        query_drm_kms_connector_modes(tmp.path(), &sysfs, "card0", "eDP-1"),
        None
    );
}

// ============================================================================
// 3. Traits (`crates/ucc-hardware/src/traits.rs`)
// ============================================================================

#[test]
fn traits_sysfs_host_flags_and_scoped_ops() {
    let tmp = TempDir::new().expect("tempdir");
    fs::create_dir_all(tmp.path().join("sub")).expect("mkdir");
    fs::write(tmp.path().join("sub/val"), "42\n").expect("write");

    let scoped = ScopedSysfs::new(SysfsRoot::custom(tmp.path()));
    assert!(!scoped.is_host_sysfs());
    assert!(scoped.exists(Path::new("sub/val")));
    assert_eq!(scoped.read(Path::new("sub/val")).expect("read"), "42");
    let mut observed = String::new();
    scoped
        .read_with_str(Path::new("sub/val"), &mut |s| observed.push_str(s.trim()))
        .expect("read_with_str");
    assert_eq!(observed, "42");
    scoped.write(Path::new("sub/val"), "99").expect("write");
    assert_eq!(scoped.read(Path::new("sub/val")).expect("re-read"), "99");
    let entries = scoped.read_dir(Path::new("sub")).expect("read_dir");
    assert_eq!(entries.len(), 1);

    // Production root check is a pure path comparison (zero host I/O)
    let prod_scoped = ScopedSysfs::new(SysfsRoot::production());
    assert!(prod_scoped.is_host_sysfs());
}

#[test]
fn traits_retry_eintr_bounded_handles_retries_and_exhaustion() {
    let mut attempts = 0usize;
    let ok = retry_eintr_bounded(4, || {
        attempts += 1;
        if attempts < 3 {
            Err(io::Error::from(io::ErrorKind::Interrupted))
        } else {
            Ok(77)
        }
    })
    .expect("should succeed on attempt 3");
    assert_eq!(ok, 77);
    assert_eq!(attempts, 3);

    // Non-EINTR error returns immediately without retrying
    let mut other_attempts = 0usize;
    let err = retry_eintr_bounded::<(), _>(4, || {
        other_attempts += 1;
        Err(io::Error::from(io::ErrorKind::InvalidInput))
    })
    .expect_err("non-eintr error");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(other_attempts, 1);

    // Exhausting max_retries returns Interrupted
    let mut storm_attempts = 0usize;
    let err = retry_eintr_bounded::<(), _>(2, || {
        storm_attempts += 1;
        Err(io::Error::from(io::ErrorKind::Interrupted))
    })
    .expect_err("exhausted");
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(storm_attempts, 3);
}

#[cfg(unix)]
#[test]
fn traits_real_process_runner_validation_capture_non_utf8_and_output_cap() {
    let runner =
        RealProcessRunner::with_allowlist(&["/bin/sh", "/nonexistent/ucc_missing_binary_9999"]);

    // Relative program path rejected with InvalidInput
    let err = runner
        .run("echo", &["hi"])
        .expect_err("relative path must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Missing absolute binary returns NotFound
    let err = runner
        .run("/nonexistent/ucc_missing_binary_9999", &[])
        .expect_err("missing binary");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);

    // Stdout, stderr, and non-zero exit status captured accurately
    let out = runner
        .run(
            "/bin/sh",
            &["-c", "printf 'hello_out'; printf 'hello_err' >&2; exit 7"],
        )
        .expect("sh run");
    assert_eq!(out.status_code, 7);
    assert_eq!(out.stdout, "hello_out");
    assert_eq!(out.stderr, "hello_err");

    // Non-UTF-8 bytes in stdout & stderr fall back to lossy UTF-8 decoding
    let lossy = runner
        .run("/bin/sh", &["-c", "printf 'a\\377b'; printf 'c\\376d' >&2"])
        .expect("lossy utf8");
    assert_eq!(lossy.status_code, 0);
    assert!(lossy.stdout.contains('\u{FFFD}'));
    assert!(lossy.stderr.contains('\u{FFFD}'));

    // Multi-chunk output with brief delay exercises poll() + WouldBlock + 64 KiB cap (zero /dev I/O)
    let capped = runner
        .run(
            "/bin/sh",
            &[
                "-c",
                "s=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA; \
                 i=0; while [ $i -lt 1100 ]; do printf '%s' \"$s\"; i=$((i+1)); done",
            ],
        )
        .expect("capped output");
    assert_eq!(capped.status_code, 0);
    assert_eq!(capped.stdout.len(), 64 * 1024);
}

#[cfg(unix)]
#[test]
fn traits_real_process_runner_times_out_and_kills_child_tree() {
    let runner = RealProcessRunner::with_allowlist(&["/bin/sleep"]);
    let err = runner
        .run("/bin/sleep", &["15"])
        .expect_err("sleep 15 must time out at 5s");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}

#[cfg(unix)]
#[test]
fn traits_real_process_runner_times_out_when_grandchild_holds_pipe_open() {
    let runner = RealProcessRunner::with_allowlist(&["/bin/sh"]);
    // Parent /bin/sh exits immediately (status.is_some()), while background sleep holds stdout open
    let err = runner
        .run("/bin/sh", &["-c", "sleep 15 &"])
        .expect_err("orphan grandchild holding stdout must time out and be killpg'd");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}

// ============================================================================
// 4. NVML (`crates/ucc-hardware/src/nvml.rs`)
// ============================================================================

struct ScriptedWindowsProbe {
    state: Mutex<Result<Vec<WindowsGpuPowerEntry>, NvmlError>>,
}

impl ScriptedWindowsProbe {
    fn new(res: Result<Vec<WindowsGpuPowerEntry>, NvmlError>) -> Self {
        Self {
            state: Mutex::new(res),
        }
    }

    fn set(&self, res: Result<Vec<WindowsGpuPowerEntry>, NvmlError>) {
        *self.state.lock().expect("lock") = res;
    }
}

impl WindowsD3ColdProbe for ScriptedWindowsProbe {
    fn probe_nvidia_gpus(&self) -> Result<Vec<WindowsGpuPowerEntry>, NvmlError> {
        match &*self.state.lock().expect("lock") {
            Ok(v) => Ok(v.clone()),
            Err(_) => Err(NvmlError::GpuSuspended),
        }
    }
}

#[cfg(unix)]
fn compile_c_so(dir: &Path, name: &str, c_source: &str) -> PathBuf {
    let src_path = dir.join(format!("{name}.c"));
    let so_path = dir.join(format!("lib{name}.so"));
    fs::write(&src_path, c_source).expect("write C source");
    let status = std::process::Command::new("cc")
        .args(["-shared", "-fPIC"])
        .arg(&src_path)
        .arg("-o")
        .arg(&so_path)
        .status()
        .expect("invoke cc");
    assert!(status.success(), "cc failed compiling {name}");
    so_path
}

#[cfg(unix)]
fn mock_nvml_c_source(with_bdf_lookup: bool) -> String {
    let bdf_fn = if with_bdf_lookup {
        r#"
unsigned int nvmlDeviceGetHandleByPciBusId_v2(const char *bdf, void **dev) {
    (void)bdf;
    *dev = (void *)0x101;
    return 0;
}
"#
    } else {
        ""
    };
    format!(
        r#"
#include <string.h>
typedef struct {{ unsigned int gpu; unsigned int memory; }} nvmlUtilization_t;
typedef struct {{ unsigned long long total; unsigned long long free; unsigned long long used; }} nvmlMemory_t;

unsigned int nvmlInit_v2(void) {{ return 0; }}
unsigned int nvmlShutdown(void) {{ return 0; }}
unsigned int nvmlDeviceGetCount_v2(unsigned int *count) {{ *count = 1; return 0; }}
unsigned int nvmlDeviceGetHandleByIndex_v2(unsigned int idx, void **dev) {{
    *dev = (void *)(unsigned long)(idx + 1);
    return 0;
}}
{bdf_fn}
unsigned int nvmlDeviceGetName(void *dev, char *name, unsigned int len) {{
    (void)dev;
    strncpy(name, "Mock RTX 5090", len);
    if (len > 0) name[len - 1] = '\0';
    return 0;
}}
unsigned int nvmlDeviceGetTemperature(void *dev, unsigned int sensor, unsigned int *temp) {{
    (void)dev; (void)sensor; *temp = 52; return 0;
}}
unsigned int nvmlDeviceGetPowerUsage(void *dev, unsigned int *mw) {{
    (void)dev; *mw = 45000; return 0;
}}
unsigned int nvmlDeviceGetEnforcedPowerLimit(void *dev, unsigned int *mw) {{
    (void)dev; *mw = 150000; return 0;
}}
unsigned int nvmlDeviceGetPowerManagementLimitConstraints(void *dev, unsigned int *lo, unsigned int *hi) {{
    (void)dev; *lo = 50000; *hi = 175000; return 0;
}}
unsigned int nvmlDeviceSetPowerManagementLimit(void *dev, unsigned int mw) {{
    (void)dev; (void)mw; return 0;
}}
unsigned int nvmlDeviceGetUtilizationRates(void *dev, nvmlUtilization_t *u) {{
    (void)dev; u->gpu = 25; u->memory = 10; return 0;
}}
unsigned int nvmlDeviceGetMemoryInfo(void *dev, nvmlMemory_t *m) {{
    (void)dev; m->total = 16000000000ULL; m->used = 2000000000ULL; m->free = 14000000000ULL; return 0;
}}
"#
    )
}

#[cfg(unix)]
const MOCK_NVAPI_C_SOURCE: &str = r#"
#include <stdint.h>
#include <stddef.h>

typedef struct {
    uint32_t version;
    uint32_t flags;
    uint32_t padding[8];
    uint32_t value_uv;
    uint32_t padding2[8];
} NvApiVoltage;

static int32_t fake_init(void) { return 0; }
static int32_t fake_unload(void) { return 0; }
static int32_t fake_enum(void **handles, uint32_t *count) {
    handles[0] = (void *)0x10;
    *count = 1;
    return 0;
}
static int32_t fake_bus_id(void *h, uint32_t *bus) { (void)h; *bus = 1; return 0; }
static int32_t fake_slot_id(void *h, uint32_t *slot) { (void)h; *slot = 0; return 0; }
static int32_t fake_voltage(void *h, NvApiVoltage *v) {
    (void)h;
    v->value_uv = 875000;
    return 0;
}

void *nvapi_QueryInterface(uint32_t id) {
    switch (id) {
        case 0x0150E828u: return (void *)&fake_init;
        case 0xD22BDD7Eu: return (void *)&fake_unload;
        case 0xE5AC921Fu: return (void *)&fake_enum;
        case 0x465F9BCFu: return (void *)&fake_voltage;
        case 0x1BE0B8E5u: return (void *)&fake_bus_id;
        case 0x2A0A350Fu: return (void *)&fake_slot_id;
        default: return NULL;
    }
}
"#;

#[test]
fn nvml_power_guard_default_and_windows_probe_error_paths() {
    // Constructing default guard does zero host I/O
    let default_guard = NvidiaPowerGuard::default();
    #[cfg(windows)]
    assert!(default_guard.has_windows_probe());
    #[cfg(not(windows))]
    assert!(!default_guard.has_windows_probe());

    let probe = Arc::new(ScriptedWindowsProbe::new(Err(NvmlError::GpuSuspended)));
    let guard = NvidiaPowerGuard::with_windows_probe(probe.clone());
    assert!(guard.has_windows_probe());
    assert!(!guard.is_dgpu_awake());
    assert!(!guard.is_device_awake(0));

    probe.set(Ok(vec![
        WindowsGpuPowerEntry {
            bdf: "0000:01:00.0".to_string(),
            status: GpuRuntimeStatus::Active,
        },
        WindowsGpuPowerEntry {
            bdf: "0000:02:00.0".to_string(),
            status: GpuRuntimeStatus::Suspended,
        },
    ]));
    assert!(guard.is_dgpu_awake());
    assert!(guard.is_device_awake(0));
    assert!(!guard.is_device_awake(1));
    assert!(!guard.is_device_awake(5));
}

#[cfg(unix)]
#[test]
fn nvml_windows_probe_bdf_capable_and_nvapi_voltage_gating() {
    let tmp = TempDir::new().expect("tempdir");
    let nvml_so = compile_c_so(tmp.path(), "mock_nvml_bdf", &mock_nvml_c_source(true));
    let nvapi_so = compile_c_so(tmp.path(), "mock_nvapi_win", MOCK_NVAPI_C_SOURCE);

    // Start with empty probe -> fail-closed init (init_ok=false, device_count=0)
    let probe = Arc::new(ScriptedWindowsProbe::new(Ok(vec![])));
    let guard = NvidiaPowerGuard::with_windows_probe(probe.clone());
    let wrapper = unsafe {
        NvmlWrapper::with_library_paths(guard, &nvml_so, Some(&nvapi_so)).expect("load mock nvml")
    };
    assert_eq!(wrapper.device_count(), 0);
    assert!(matches!(
        wrapper.get_telemetry_snapshot(0),
        Err(NvmlError::NoGpuFound)
    ));

    // Probe error -> GpuSuspended (fail-closed)
    probe.set(Err(NvmlError::GpuSuspended));
    assert!(matches!(
        wrapper.get_telemetry_snapshot(0),
        Err(NvmlError::GpuSuspended)
    ));
    assert!(matches!(
        wrapper.get_telemetry_snapshot_by_bdf("0000:01:00.0"),
        Err(NvmlError::GpuSuspended)
    ));

    // Invalid BDF in resolve_active_device_by_bdf -> NoGpuFound
    assert!(matches!(
        wrapper.get_telemetry_snapshot_by_bdf("../evil"),
        Err(NvmlError::NoGpuFound)
    ));

    // Invalid BDF returned by probe -> GpuSuspended
    probe.set(Ok(vec![WindowsGpuPowerEntry {
        bdf: "../bad".to_string(),
        status: GpuRuntimeStatus::Active,
    }]));
    assert!(matches!(
        wrapper.get_telemetry_snapshot(0),
        Err(NvmlError::GpuSuspended)
    ));

    // Single awake GPU -> initializes lazily, reads telemetry + NvAPI voltage (875 mV)
    probe.set(Ok(vec![WindowsGpuPowerEntry {
        bdf: "0000:01:00.0".to_string(),
        status: GpuRuntimeStatus::Active,
    }]));
    let snap = wrapper
        .get_telemetry_snapshot(0)
        .expect("single awake telemetry");
    assert_eq!(snap.temperature_c, Some(52));
    assert_eq!(snap.core_voltage_mv, Some(875));

    // By-BDF lookup for missing BDF -> NoGpuFound
    assert!(matches!(
        wrapper.get_telemetry_snapshot_by_bdf("0000:09:00.0"),
        Err(NvmlError::NoGpuFound)
    ));

    // Mixed active + suspended sibling -> BDF lookup succeeds for active GPU, but NvAPI skipped (None)
    probe.set(Ok(vec![
        WindowsGpuPowerEntry {
            bdf: "0000:01:00.0".to_string(),
            status: GpuRuntimeStatus::Active,
        },
        WindowsGpuPowerEntry {
            bdf: "0000:02:00.0".to_string(),
            status: GpuRuntimeStatus::Suspended,
        },
    ]));
    let snap_mixed = wrapper
        .get_telemetry_snapshot_by_bdf("0000:01:00.0")
        .expect("active GPU readable by BDF");
    assert_eq!(snap_mixed.temperature_c, Some(52));
    assert_eq!(
        snap_mixed.core_voltage_mv, None,
        "NvAPI must be skipped when any sibling is suspended"
    );
    assert!(matches!(
        wrapper.get_telemetry_snapshot_by_bdf("0000:02:00.0"),
        Err(NvmlError::GpuSuspended)
    ));
    assert!(matches!(
        wrapper.get_telemetry_snapshot(1),
        Err(NvmlError::GpuSuspended)
    ));
}

#[cfg(unix)]
#[test]
fn nvml_windows_probe_index_only_multi_gpu_and_sysfs_nvapi_sibling_guard() {
    let tmp = TempDir::new().expect("tempdir");
    let nvml_idx_so = compile_c_so(tmp.path(), "mock_nvml_idx", &mock_nvml_c_source(false));
    let nvml_bdf_so = compile_c_so(tmp.path(), "mock_nvml_bdf2", &mock_nvml_c_source(true));
    let nvapi_so = compile_c_so(tmp.path(), "mock_nvapi_sysfs", MOCK_NVAPI_C_SOURCE);

    // Index-only NVML with Windows probe:
    let probe = Arc::new(ScriptedWindowsProbe::new(Ok(vec![WindowsGpuPowerEntry {
        bdf: "0000:01:00.0".to_string(),
        status: GpuRuntimeStatus::Suspended,
    }])));
    let guard = NvidiaPowerGuard::with_windows_probe(probe.clone());
    let idx_wrapper = unsafe {
        NvmlWrapper::with_library_path(guard, &nvml_idx_so).expect("load index-only nvml")
    };

    // Multi-GPU with one suspended -> GpuSuspended (both index and by-BDF paths)
    probe.set(Ok(vec![
        WindowsGpuPowerEntry {
            bdf: "0000:01:00.0".to_string(),
            status: GpuRuntimeStatus::Active,
        },
        WindowsGpuPowerEntry {
            bdf: "0000:02:00.0".to_string(),
            status: GpuRuntimeStatus::Suspended,
        },
    ]));
    assert!(matches!(
        idx_wrapper.get_telemetry_snapshot(0),
        Err(NvmlError::GpuSuspended)
    ));
    assert!(matches!(
        idx_wrapper.get_telemetry_snapshot_by_bdf("0000:01:00.0"),
        Err(NvmlError::GpuSuspended)
    ));

    // Multi-GPU both active on index-only driver -> NvmlCall(NVML_ERROR_NOT_SUPPORTED = 3)
    probe.set(Ok(vec![
        WindowsGpuPowerEntry {
            bdf: "0000:01:00.0".to_string(),
            status: GpuRuntimeStatus::Active,
        },
        WindowsGpuPowerEntry {
            bdf: "0000:02:00.0".to_string(),
            status: GpuRuntimeStatus::Active,
        },
    ]));
    assert!(matches!(
        idx_wrapper.get_telemetry_snapshot(0),
        Err(NvmlError::NvmlCall(3))
    ));
    assert!(matches!(
        idx_wrapper.get_telemetry_snapshot_by_bdf("0000:01:00.0"),
        Err(NvmlError::NvmlCall(3))
    ));

    // Single active GPU on index-only driver -> succeeds via check_index_only_single_device
    probe.set(Ok(vec![WindowsGpuPowerEntry {
        bdf: "0000:01:00.0".to_string(),
        status: GpuRuntimeStatus::Active,
    }]));
    let snap = idx_wrapper
        .get_telemetry_snapshot_by_bdf("0000:01:00.0")
        .expect("single active index-only");
    assert_eq!(snap.temperature_c, Some(52));

    // Linux sysfs mock with one active + one suspended sibling -> NvAPI skipped (returns None)
    let pci_root = tmp.path().join("pci");
    for (bdf, status) in [("0000:01:00.0", "active"), ("0000:02:00.0", "suspended")] {
        let dev = pci_root.join(bdf);
        fs::create_dir_all(dev.join("power")).expect("mkdir power");
        fs::write(dev.join("vendor"), "0x10de\n").expect("vendor");
        fs::write(dev.join("class"), "0x030000\n").expect("class");
        fs::write(dev.join("power/runtime_status"), format!("{status}\n")).expect("status");
    }
    let sysfs_wrapper = unsafe {
        NvmlWrapper::with_library_paths(
            NvidiaPowerGuard::new(&pci_root),
            &nvml_bdf_so,
            Some(&nvapi_so),
        )
        .expect("sysfs nvml")
    };
    let sysfs_snap = sysfs_wrapper
        .get_telemetry_snapshot_by_bdf("0000:01:00.0")
        .expect("sysfs active gpu");
    assert_eq!(sysfs_snap.core_voltage_mv, None);
}

// ============================================================================
// 5. UWCC (`crates/ucc-hardware/src/uwcc/mod.rs`)
// ============================================================================

#[derive(Clone, Copy)]
enum FaultKind {
    Estale,
    Eacces,
    PermissionDeniedIo,
    Eio,
}

impl FaultKind {
    fn to_error(self) -> PlatformError {
        match self {
            Self::Estale => {
                #[cfg(unix)]
                let source = io::Error::from_raw_os_error(libc::ESTALE);
                #[cfg(not(unix))]
                let source = io::Error::new(io::ErrorKind::BrokenPipe, "stale lease");
                PlatformError::Io {
                    context: "mock_estale",
                    source,
                }
            }
            Self::Eacces => {
                #[cfg(unix)]
                let source = io::Error::from_raw_os_error(libc::EACCES);
                #[cfg(not(unix))]
                let source = io::Error::new(io::ErrorKind::PermissionDenied, "eacces");
                PlatformError::Io {
                    context: "mock_eacces",
                    source,
                }
            }
            Self::PermissionDeniedIo => PlatformError::Io {
                context: "mock_perm",
                source: io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
            },
            Self::Eio => {
                #[cfg(unix)]
                let source = io::Error::from_raw_os_error(libc::EIO);
                #[cfg(not(unix))]
                let source = io::Error::other("eio");
                PlatformError::Io {
                    context: "mock_eio",
                    source,
                }
            }
        }
    }
}

struct ScriptedUwccTransport {
    info: UwccInfo,
    regs: Mutex<HashMap<u16, u8>>,
    smrw: Mutex<[u8; 64]>,
    write_faults: Mutex<HashMap<u16, Vec<Option<FaultKind>>>>,
    read_faults: Mutex<HashMap<u16, Vec<Option<FaultKind>>>>,
    gpu_power_fault: Mutex<Option<FaultKind>>,
    heartbeat_fault: Mutex<Option<FaultKind>>,
    next_gen: AtomicUsize,
}

impl ScriptedUwccTransport {
    fn new(project_id: u32, flags: u32, ramfan15: bool) -> Self {
        let mut regs = HashMap::new();
        regs.insert(uwcc_ec_reg::AP_OEM, 0x00);
        regs.insert(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x00);
        regs.insert(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x00);
        regs.insert(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW, 0x00);
        regs.insert(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
        regs.insert(uwcc_ec_reg::AP_OEM_6, 0x00);
        regs.insert(uwcc_ec_reg::TCC_OFFSET_C, 0x00);
        regs.insert(uwcc_ec_reg::CTGP_WATTS, 0x00);
        regs.insert(uwcc_ec_reg::CTGP_DB_CTRL, 0x00);
        regs.insert(uwcc_ec_reg::OEM_BYTE5, 0x00);
        regs.insert(uwcc_ec_reg::LOGO_BRIGHTNESS, 0x00);
        regs.insert(uwcc_ec_reg::LOGO_COMMIT, 0x00);
        regs.insert(uwcc_ec_reg::CHARGE_CTRL, 80);
        regs.insert(uwcc_ec_reg::CHARGE_LIMIT_DOWN, 70);
        regs.insert(uwcc_ec_reg::CPU_FAN_DUTY_WRITE, 0x00);
        regs.insert(uwcc_ec_reg::GPU_FAN_DUTY_WRITE, 0x00);
        regs.insert(
            uwcc_ec_reg::FAN_CTRL_CAPS,
            if ramfan15 {
                uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT
            } else {
                0x00
            },
        );
        Self {
            info: UwccInfo {
                api_version: UWCC_API_VERSION,
                project_id,
                flags,
                ..UwccInfo::default()
            },
            regs: Mutex::new(regs),
            smrw: Mutex::new(SmrwPowerLimits::chassis_0x1a_default().encode()),
            write_faults: Mutex::new(HashMap::new()),
            read_faults: Mutex::new(HashMap::new()),
            gpu_power_fault: Mutex::new(None),
            heartbeat_fault: Mutex::new(None),
            next_gen: AtomicUsize::new(1),
        }
    }

    fn set_reg(&self, addr: u16, val: u8) {
        self.regs.lock().expect("lock").insert(addr, val);
    }

    fn reg(&self, addr: u16) -> u8 {
        *self.regs.lock().expect("lock").get(&addr).unwrap_or(&0)
    }

    fn queue_write_faults(&self, addr: u16, faults: Vec<Option<FaultKind>>) {
        self.write_faults.lock().expect("lock").insert(addr, faults);
    }

    fn queue_read_faults(&self, addr: u16, faults: Vec<Option<FaultKind>>) {
        self.read_faults.lock().expect("lock").insert(addr, faults);
    }

    fn set_gpu_power_fault(&self, fault: Option<FaultKind>) {
        *self.gpu_power_fault.lock().expect("lock") = fault;
    }

    fn set_heartbeat_fault(&self, fault: Option<FaultKind>) {
        *self.heartbeat_fault.lock().expect("lock") = fault;
    }
}

impl UwccTransport for ScriptedUwccTransport {
    fn is_available(&self) -> bool {
        true
    }

    fn get_info(&self) -> Result<UwccInfo, PlatformError> {
        Ok(self.info)
    }

    fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
        if let Some(q) = self.read_faults.lock().expect("lock").get_mut(&addr) {
            if !q.is_empty() {
                if let Some(fault) = q.remove(0) {
                    return Err(fault.to_error());
                }
            }
        }
        Ok(self.reg(addr))
    }

    fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
        if let Some(q) = self.write_faults.lock().expect("lock").get_mut(&addr) {
            if !q.is_empty() {
                if let Some(fault) = q.remove(0) {
                    return Err(fault.to_error());
                }
            }
        }
        self.regs.lock().expect("lock").insert(addr, val);
        Ok(())
    }

    fn smrw(&self, mut req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
        req.data = *self.smrw.lock().expect("lock");
        Ok(req)
    }

    fn pwup(&self, _enable: bool, _level: u32) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_gpu_power(&self, _op: u32, _value: u32) -> Result<(), PlatformError> {
        if let Some(fault) = *self.gpu_power_fault.lock().expect("lock") {
            return Err(fault.to_error());
        }
        Ok(())
    }

    fn mux_get(&self) -> Result<UwccMuxState, PlatformError> {
        Ok(UwccMuxState::default())
    }

    fn mux_set(&self, _boot_mode: u32) -> Result<(), PlatformError> {
        Ok(())
    }

    fn claim_fan_owner(&self, _timeout_ms: u32) -> Result<u64, PlatformError> {
        Ok(self.next_gen.fetch_add(1, Ordering::SeqCst) as u64)
    }

    fn send_fan_heartbeat(
        &self,
        _seq: u64,
        _owner_gen: u64,
        _timeout_ms: u32,
    ) -> Result<(), PlatformError> {
        if let Some(fault) = *self.heartbeat_fault.lock().expect("lock") {
            return Err(fault.to_error());
        }
        Ok(())
    }

    fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
        Ok(None)
    }
}

fn full_flags() -> u32 {
    UWCC_FLAG_HAS_EC
        | UWCC_FLAG_HAS_SMRW
        | UWCC_FLAG_HAS_PWBT
        | UWCC_FLAG_HAS_MUX
        | UWCC_FLAG_HAS_WMI_EVENTS
        | UWCC_FLAG_HAS_DEADMAN_TOKEN
}

fn sample_ramfan_curve() -> RamFanCurve {
    RamFanCurve::balanced_default()
}

fn verified_proof(owner_generation: u64, cycle_seq: u64) -> ThermalCycleProof {
    ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation,
        cycle_seq,
        sample_age_ms: 0,
        max_sample_age_ms: DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: true,
        sensor_fresh: true,
    })
    .expect("valid verified proof")
}

#[test]
fn uwcc_deadman_token_heartbeat_proof_and_tcc_compat_and_drop() {
    // 1. Without DEADMAN_TOKEN flag: queries return None/0/Ok(()) and ensure_deadman_claimed returns Ok(0)
    let no_dm_transport = Arc::new(ScriptedUwccTransport::new(
        CHASSIS_PROJECT_0X1A,
        UWCC_FLAG_HAS_EC | UWCC_FLAG_HAS_SMRW,
        false,
    ));
    let no_dm = UwccBackend::new(no_dm_transport.clone(), None, None);
    assert_eq!(no_dm.deadman_owner_generation(), None);
    assert_eq!(no_dm.deadman_last_proof_cycle_seq(), 0);
    let dummy_proof = verified_proof(1, 1);
    no_dm
        .heartbeat_deadman_with_proof(dummy_proof)
        .expect("no-token heartbeat_with_proof is no-op");
    // Without DEADMAN_TOKEN, fan_control is false, so 0x1A set_tdp fails closed before latching UFME.
    assert!(matches!(
        no_dm.set_tdp(0, 65),
        Err(PlatformError::Unsupported(_))
    ));

    // 2. With DEADMAN_TOKEN flag: unclaimed proof rejected, heartbeat error invalidates lease
    let transport = Arc::new(ScriptedUwccTransport::new(
        CHASSIS_PROJECT_0X1A,
        full_flags(),
        true,
    ));
    let backend = UwccBackend::new(transport.clone(), None, None);
    assert_eq!(backend.deadman_last_proof_cycle_seq(), 0);
    assert!(matches!(
        backend.heartbeat_deadman_with_proof(verified_proof(1, 1)),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Claim lease via set_fan_boost(true), then fail send_fan_heartbeat
    backend.set_fan_boost(true).expect("claim via boost");
    let gen = backend.deadman_owner_generation().expect("claimed gen");
    assert_eq!(gen, 1);
    transport.set_heartbeat_fault(Some(FaultKind::Estale));
    let proof = verified_proof(gen, 1);
    assert!(backend.heartbeat_deadman_with_proof(proof).is_err());
    assert!(!backend.is_deadman_lease_claimed());
    transport.set_heartbeat_fault(None);

    // 3. write_tcc_reg_compat: EACCES triggers claim + retry; retry PermissionDenied preserves lease,
    // while retry ESTALE invalidates lease.
    transport.set_reg(uwcc_ec_reg::TCC_OFFSET_C, 10);
    transport.queue_write_faults(
        uwcc_ec_reg::TCC_OFFSET_C,
        vec![Some(FaultKind::Eacces), Some(FaultKind::PermissionDeniedIo)],
    );
    assert!(backend.clear_tcc_override().is_err());
    assert!(backend.is_deadman_lease_claimed());
    transport.queue_write_faults(
        uwcc_ec_reg::TCC_OFFSET_C,
        vec![Some(FaultKind::Eacces), Some(FaultKind::Estale)],
    );
    assert!(backend.clear_tcc_override().is_err());
    assert!(!backend.is_deadman_lease_claimed());

    // Non-lease error (EIO) returns immediately without claiming
    transport.queue_write_faults(uwcc_ec_reg::TCC_OFFSET_C, vec![Some(FaultKind::Eio)]);
    assert!(backend.clear_tcc_override().is_err());

    // Drop logs warning when clear_tcc_override fails (hits line 1297)
    transport.queue_write_faults(uwcc_ec_reg::TCC_OFFSET_C, vec![Some(FaultKind::Eio)]);
    drop(backend);
}

#[test]
fn uwcc_ctgp_rollback_on_ctrl_and_pwbt_failures() {
    let transport = Arc::new(ScriptedUwccTransport::new(
        CHASSIS_PROJECT_0X1A,
        full_flags(),
        true,
    ));
    let backend = UwccBackend::new(transport.clone(), None, None);
    let (min_w, max_w) = backend.read_ctgp_limits();
    let target = (min_w + 10).min(max_w);

    // Failure writing CTGP_DB_CTRL rolls back CTGP_WATTS
    transport.set_reg(uwcc_ec_reg::CTGP_WATTS, 0x05);
    transport.set_reg(uwcc_ec_reg::CTGP_DB_CTRL, 0x00);
    transport.queue_write_faults(uwcc_ec_reg::CTGP_DB_CTRL, vec![Some(FaultKind::Eio)]);
    assert!(backend.set_ctgp(target).is_err());
    assert_eq!(transport.reg(uwcc_ec_reg::CTGP_WATTS), 0x05);

    // Failure in PWBT (set_gpu_power) rolls back BOTH CTGP_DB_CTRL and CTGP_WATTS
    transport.set_gpu_power_fault(Some(FaultKind::Eio));
    assert!(backend.set_ctgp(target).is_err());
    assert_eq!(transport.reg(uwcc_ec_reg::CTGP_WATTS), 0x05);
    assert_eq!(
        transport.reg(uwcc_ec_reg::CTGP_DB_CTRL) & uwcc_ec_reg::CTGP_DB_CTGP_ENABLE_BIT,
        0
    );
}

#[test]
fn uwcc_ramfan_0x1a_set_fan_speed_boost_resync_and_rollbacks() {
    let transport = Arc::new(ScriptedUwccTransport::new(
        CHASSIS_PROJECT_0X1A,
        full_flags(),
        true,
    ));
    let backend = UwccBackend::new(transport.clone(), None, None);

    // Explicitly enable fan boost, then simulate external firmware clearing BOOST_BIT
    backend.set_fan_boost(true).expect("enable boost");
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
    // Calling set_fan_speed detects cleared BOOST_BIT and clears explicit_fan_boost cache
    backend
        .set_fan_speed_percent(0, 60)
        .expect("set fan speed 60%");
    assert_eq!(
        transport.reg(uwcc_ec_reg::FAN_MANUAL_MODE) & uwcc_ec_reg::FAN_MODE_BOOST_BIT,
        0
    );

    // Reset registers so all custom-mode bits (including AC_SHADOW & AP_OEM) will be mutated
    transport.set_reg(uwcc_ec_reg::AP_OEM, 0x00);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x00);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x00);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW, 0x00);
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);

    // 1. Fail FAN_MANUAL_MODE write with ESTALE -> invalidates lease and rolls back AP_OEM, CTRL, CUME, AC_SHADOW
    transport.queue_write_faults(uwcc_ec_reg::FAN_MANUAL_MODE, vec![Some(FaultKind::Estale)]);
    assert!(backend.set_fan_speed_percent(0, 70).is_err());
    assert!(!backend.is_deadman_lease_claimed());
    assert_eq!(transport.reg(uwcc_ec_reg::AP_OEM), 0x00);
    assert_eq!(transport.reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW), 0x00);

    // 2. Mode setup succeeds, then RamFan arm write to AP_OEM_6 fails with ESTALE -> full rollback
    transport.set_reg(uwcc_ec_reg::AP_OEM_6, 0x00);
    transport.queue_write_faults(uwcc_ec_reg::AP_OEM_6, vec![Some(FaultKind::Estale)]);
    assert!(backend.set_fan_speed_percent(0, 75).is_err());
    assert!(!backend.is_deadman_lease_claimed());
    assert_eq!(transport.reg(uwcc_ec_reg::AP_OEM), 0x00);
    assert_eq!(transport.reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW), 0x00);
}

#[test]
fn uwcc_legacy_0x1a_set_fan_speed_rollbacks_and_set_fans_auto_lease_loss() {
    // ramfan15 = false forces legacy duty path on 0x1A
    let transport = Arc::new(ScriptedUwccTransport::new(
        CHASSIS_PROJECT_0X1A,
        full_flags(),
        false,
    ));
    let backend = UwccBackend::new(transport.clone(), None, None);

    // 1. AP_OEM_6 has UNIVERSAL_FAN_BIT set; fail FAN_MANUAL_MODE read -> rollback_0x1a restores AP_OEM_6
    transport.set_reg(
        uwcc_ec_reg::AP_OEM_6,
        uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
    );
    transport.queue_read_faults(uwcc_ec_reg::FAN_MANUAL_MODE, vec![Some(FaultKind::Eio)]);
    assert!(backend.set_fan_speed_percent(0, 50).is_err());
    assert_eq!(
        transport.reg(uwcc_ec_reg::AP_OEM_6) & uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
        uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT
    );

    // 2. Fail FAN_MANUAL_MODE write with ESTALE -> rollback_0x1a + invalidate_deadman_lease_if_gen
    transport.queue_write_faults(uwcc_ec_reg::FAN_MANUAL_MODE, vec![Some(FaultKind::Estale)]);
    assert!(backend.set_fan_speed_percent(0, 50).is_err());
    assert!(!backend.is_deadman_lease_claimed());

    // 3. Fail peer fan duty write (GPU_FAN_DUTY_WRITE) after FAN_MANUAL_MODE changed -> rolls back FAN_MANUAL_MODE + 0x1A
    transport.queue_write_faults(uwcc_ec_reg::GPU_FAN_DUTY_WRITE, vec![Some(FaultKind::Eio)]);
    assert!(backend.set_fan_speed_percent(0, 55).is_err());
    assert_eq!(transport.reg(uwcc_ec_reg::FAN_MANUAL_MODE), 0x00);

    // 4. Explicit fan boost externally cleared before legacy set_fan_speed
    backend.set_fan_boost(true).expect("enable boost");
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
    backend
        .set_fan_speed_percent(0, 60)
        .expect("legacy fan speed ok");

    // 5. set_fans_auto fails with ESTALE -> invalidates deadman lease
    transport.queue_write_faults(uwcc_ec_reg::FAN_MANUAL_MODE, vec![Some(FaultKind::Estale)]);
    assert!(backend.set_fans_auto().is_err());
    assert!(!backend.is_deadman_lease_claimed());
}

#[test]
fn uwcc_tdp_and_perf_profile_error_and_rollback_paths() {
    // 1. 0x1A set_tdp: FAN_MANUAL_MODE write fails with ESTALE inside enable_custom_mode_0x1a
    let t0x1a = Arc::new(ScriptedUwccTransport::new(
        CHASSIS_PROJECT_0X1A,
        full_flags(),
        true,
    ));
    let b0x1a = UwccBackend::new(t0x1a.clone(), None, None);
    t0x1a.queue_write_faults(uwcc_ec_reg::FAN_MANUAL_MODE, vec![Some(FaultKind::Estale)]);
    assert!(b0x1a.set_tdp(0, 65).is_err());
    assert!(!b0x1a.is_deadman_lease_claimed());

    // 2. 0x1A set_tdp: enable_custom_mode succeeds, then PL1 write fails with ESTALE -> rollback + lease invalidation
    t0x1a.queue_write_faults(uwcc_ec_reg::PL1_WATTS, vec![Some(FaultKind::Estale)]);
    assert!(b0x1a.set_tdp(0, 65).is_err());
    assert!(!b0x1a.is_deadman_lease_claimed());

    // 3. Non-0x1A chassis set_tdp success and rollback on PL1 write failure
    let t_other = Arc::new(ScriptedUwccTransport::new(0x0001, full_flags(), true));
    let b_other = UwccBackend::new(t_other.clone(), None, None);
    t_other.set_reg(uwcc_ec_reg::AP_OEM, 0x00);
    t_other.queue_write_faults(uwcc_ec_reg::PL1_WATTS, vec![Some(FaultKind::Eio)]);
    assert!(b_other.set_tdp(0, 55).is_err());
    assert_eq!(t_other.reg(uwcc_ec_reg::AP_OEM), 0x00);
    b_other.set_tdp(0, 55).expect("non-0x1A set_tdp succeeds");
    assert_eq!(t_other.reg(uwcc_ec_reg::PL1_WATTS), 55);

    // 4. 0x1A set_perf_profile(1): AP_OEM_6 has UNIVERSAL_FAN_BIT | 0x01, FAN_MANUAL_MODE fails ESTALE,
    //    and rollback of CUSTOM_MODE_ENABLE also fails -> exercises rollback_ec_rmw_entries returning false
    t0x1a.set_reg(
        uwcc_ec_reg::AP_OEM_6,
        uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT | 0x01,
    );
    t0x1a.set_reg(
        uwcc_ec_reg::CUSTOM_MODE_ENABLE,
        uwcc_ec_reg::CUSTOM_MODE_CUME_BIT,
    );
    t0x1a.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
    t0x1a.queue_write_faults(uwcc_ec_reg::FAN_MANUAL_MODE, vec![Some(FaultKind::Estale)]);
    // 1st write to CUSTOM_MODE_ENABLE (clearing CUME) succeeds; 2nd write (rollback) fails EIO
    t0x1a.queue_write_faults(
        uwcc_ec_reg::CUSTOM_MODE_ENABLE,
        vec![None, Some(FaultKind::Eio)],
    );
    assert!(b0x1a.set_perf_profile(1).is_err());
    assert!(!b0x1a.is_deadman_lease_claimed());

    // 5. 0x1A set_perf_profile(2): optional AC_SHADOW clear write fails -> debug logged, overall Ok(())
    t0x1a.set_reg(
        uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
        uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
    );
    t0x1a.queue_write_faults(
        uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
        vec![Some(FaultKind::Eio)],
    );
    b0x1a
        .set_perf_profile(2)
        .expect("optional shadow write error must be ignored");
}

#[test]
fn uwcc_logo_led_charge_thresholds_fan_boost_and_apply_ramfan_edge_paths() {
    let transport = Arc::new(ScriptedUwccTransport::new(
        CHASSIS_PROJECT_0X1A,
        full_flags(),
        true,
    ));
    let backend = UwccBackend::new(transport.clone(), None, None);

    // 1. set_lid_logo_ec: OEM_BYTE5 mutated, LOGO_COMMIT fails -> rolls back OEM_BYTE5
    transport.set_reg(uwcc_ec_reg::LOGO_BRIGHTNESS, uwcc_ec_reg::LOGO_EXISTS_BIT);
    transport.set_reg(uwcc_ec_reg::OEM_BYTE5, 0x00);
    transport.queue_write_faults(uwcc_ec_reg::LOGO_COMMIT, vec![Some(FaultKind::Eio)]);
    assert!(backend.set_lid_logo_ec(true, 255, 128, 64, 255).is_err());
    assert_eq!(
        transport.reg(uwcc_ec_reg::OEM_BYTE5) & uwcc_ec_reg::OEM_BYTE5_LOGO_BIT,
        0
    );

    // 2. set_charge_thresholds: raise_end_first success + rollback on CHARGE_LIMIT_DOWN failure
    transport.set_reg(uwcc_ec_reg::CHARGE_CTRL, 60);
    transport.set_reg(uwcc_ec_reg::CHARGE_LIMIT_DOWN, 50);
    transport.queue_write_faults(uwcc_ec_reg::CHARGE_LIMIT_DOWN, vec![Some(FaultKind::Eio)]);
    assert!(backend.set_charge_thresholds(70, 85).is_err());
    assert_eq!(transport.reg(uwcc_ec_reg::CHARGE_CTRL), 60);

    // !raise_end_first: CHARGE_LIMIT_DOWN succeeds, CHARGE_CTRL fails -> rolls back CHARGE_LIMIT_DOWN
    transport.set_reg(uwcc_ec_reg::CHARGE_CTRL, 90);
    transport.set_reg(uwcc_ec_reg::CHARGE_LIMIT_DOWN, 80);
    transport.queue_write_faults(uwcc_ec_reg::CHARGE_CTRL, vec![Some(FaultKind::Eio)]);
    assert!(backend.set_charge_thresholds(60, 75).is_err());
    assert_eq!(transport.reg(uwcc_ec_reg::CHARGE_LIMIT_DOWN), 80);

    // 3. set_fan_boost: already-enabled branch claims deadman; ESTALE write failure invalidates lease
    transport.set_reg(
        uwcc_ec_reg::FAN_MANUAL_MODE,
        uwcc_ec_reg::FAN_MODE_BOOST_BIT,
    );
    backend.set_fan_boost(true).expect("boost already set");
    assert!(backend.is_deadman_lease_claimed());
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
    transport.queue_write_faults(uwcc_ec_reg::FAN_MANUAL_MODE, vec![Some(FaultKind::Estale)]);
    assert!(backend.set_fan_boost(true).is_err());
    assert!(!backend.is_deadman_lease_claimed());

    // 4. apply_ramfan_curve on non-0x1A chassis (custom_mode_rb = None)
    let t_other = Arc::new(ScriptedUwccTransport::new(0x0002, full_flags(), true));
    let b_other = UwccBackend::new(t_other, None, None);
    let curve = sample_ramfan_curve();
    b_other
        .apply_ramfan_curve(&curve)
        .expect("non-0x1A ramfan curve succeeds");

    // 5. apply_ramfan_curve on 0x1A after manual fan target: fail clearing BOOST_BIT with ESTALE
    backend
        .set_fan_speed_percent(0, 65)
        .expect("set manual target");
    transport.set_reg(
        uwcc_ec_reg::FAN_MANUAL_MODE,
        uwcc_ec_reg::FAN_MODE_USER_BIT | uwcc_ec_reg::FAN_MODE_BOOST_BIT,
    );
    transport.queue_write_faults(uwcc_ec_reg::FAN_MANUAL_MODE, vec![Some(FaultKind::Estale)]);
    assert!(backend.apply_ramfan_curve(&curve).is_err());
    assert!(!backend.is_deadman_lease_claimed());

    // 6. apply_ramfan_curve on 0x1A: FAN_MANUAL_MODE already USER_BIT (not mutated by enable_custom_mode),
    //    then 0x0F00 write fails with ESTALE -> hits !fan_manual_restored & oem6_disarmed cleanup (2929, 2937, 2952)
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, uwcc_ec_reg::FAN_MODE_USER_BIT);
    transport.set_reg(uwcc_ec_reg::AP_OEM_6, 0x00);
    transport.queue_write_faults(uwcc_ec_reg::AP_OEM_6, vec![Some(FaultKind::Estale)]);
    assert!(backend.apply_ramfan_curve(&curve).is_err());
    assert!(!backend.is_deadman_lease_claimed());
    assert_eq!(
        transport.reg(uwcc_ec_reg::FAN_MANUAL_MODE) & uwcc_ec_reg::FAN_MODE_USER_BIT,
        0
    );
}
