// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows USB HID feature-report transport (`HidD_SetFeature` / `HidD_GetFeature`) (`M15.4`, `ADR-06`).
//!
//! Implements [`HidDeviceTransport`] for ITE `048D:600B` (calibrated per-key RGB keyboard) and
//! ITE `048D:7001`/`048D:7000` (front Lightbar + lid logo LED zone) with a portable
//! [`WinHidSysApi`] seam, [`MockWinHidSysApi`] for cross-platform tests, and direct Windows
//! `hid.dll` / `setupapi.dll` / `kernel32.dll` FFI under `#[cfg(windows)]`.

use crate::hid_transport::{HidDeviceInfo, HidDeviceTransport};
use crate::transport::LightingError;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Minimum HID vendor-defined usage page (`0xFF00..=0xFFFF`) used to select ITE lighting interfaces
/// instead of the standard boot keyboard interface (`0x0001`).
pub const VENDOR_USAGE_PAGE_MIN: u16 = 0xFF00;

/// Metadata for a Windows HID device interface enumerated via SetupAPI + `hid.dll`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinHidDeviceRecord {
    pub path: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub version_number: u16,
    pub usage_page: u16,
    pub usage: u16,
    pub feature_report_byte_length: usize,
    pub output_report_byte_length: usize,
}

impl WinHidDeviceRecord {
    /// Converts this Windows HID record into the cross-platform [`HidDeviceInfo`] descriptor.
    pub fn to_hid_device_info(&self) -> HidDeviceInfo {
        HidDeviceInfo {
            vendor_id: self.vendor_id,
            product_id: self.product_id,
            path: self.path.clone(),
        }
    }

    /// Returns `true` when this interface belongs to a valid vendor-defined lighting HID usage page
    /// (`>= 0xFF00`, explicitly excluding non-LED collection `0xFF89`).
    pub fn is_vendor_lighting_interface(&self) -> bool {
        self.usage_page >= VENDOR_USAGE_PAGE_MIN
            && self.usage_page != crate::hid_transport::ITE_USAGE_PAGE_EXCLUDED_FF89
    }
}

fn validate_windows_report_len(
    report: &[u8],
    report_byte_length: usize,
    kind: &str,
    len_field: &str,
) -> Result<(), LightingError> {
    if report.is_empty() {
        return Err(LightingError::InvalidConfig(format!(
            "HID {kind} report must not be empty"
        )));
    }
    if report_byte_length == 0 {
        return Err(LightingError::InvalidConfig(format!(
            "HID device reports {len_field} == 0"
        )));
    }
    let needed = report.len().checked_add(1).ok_or_else(|| {
        LightingError::InvalidConfig(format!(
            "HID {kind} report {} (+1 Report ID) overflows usize",
            report.len()
        ))
    })?;
    if needed > report_byte_length {
        return Err(LightingError::InvalidConfig(format!(
            "HID {kind} report {} (+1 Report ID) exceeds {len_field} {}",
            report.len(),
            report_byte_length
        )));
    }
    Ok(())
}

fn frame_windows_report(
    report: &[u8],
    report_byte_length: usize,
    kind: &str,
    len_field: &str,
) -> Result<Vec<u8>, LightingError> {
    validate_windows_report_len(report, report_byte_length, kind, len_field)?;
    let mut framed = vec![0u8; report_byte_length];
    framed[0] = 0x00;
    framed[1..1 + report.len()].copy_from_slice(report);
    Ok(framed)
}

fn with_framed_windows_report<T>(
    report: &[u8],
    report_byte_length: usize,
    kind: &str,
    len_field: &str,
    send: impl FnOnce(&[u8]) -> Result<T, LightingError>,
) -> Result<T, LightingError> {
    const STACK_REPORT_CAP: usize = 65;
    validate_windows_report_len(report, report_byte_length, kind, len_field)?;
    if report_byte_length <= STACK_REPORT_CAP {
        let mut buf = [0u8; STACK_REPORT_CAP];
        buf[0] = 0x00;
        buf[1..1 + report.len()].copy_from_slice(report);
        send(&buf[..report_byte_length])
    } else {
        let mut framed = vec![0u8; report_byte_length];
        framed[0] = 0x00;
        framed[1..1 + report.len()].copy_from_slice(report);
        send(&framed)
    }
}

/// Frames a HID feature report payload for Windows `HidD_SetFeature`.
///
/// Windows `HidD_SetFeature` expects a buffer of exact length `FeatureReportByteLength` whose first
/// byte is the HID Report ID (`0x00` for unnumbered reports). Always prepends `0x00` unconditionally
/// (unified with Linux `HIDIOCSFEATURE` framing) and zero-pads to `feature_report_byte_length`,
/// rejecting empty payloads or payloads exceeding the device limit.
pub fn frame_windows_feature_report(
    report: &[u8],
    feature_report_byte_length: usize,
) -> Result<Vec<u8>, LightingError> {
    frame_windows_report(
        report,
        feature_report_byte_length,
        "feature",
        "FeatureReportByteLength",
    )
}

/// Frames an unnumbered HID output report payload for Windows by always prepending Report ID `0x00`.
///
/// Uses the same unconditional leading `0x00` Report ID framing as [`frame_windows_feature_report`]
/// (required for ITE 8291r3 64-byte planar row buffers whose byte 0 is a `0x00` pad byte) and
/// zero-pads to `report_byte_length`.
pub fn frame_windows_output_report(
    report: &[u8],
    report_byte_length: usize,
) -> Result<Vec<u8>, LightingError> {
    frame_windows_report(report, report_byte_length, "output", "report byte length")
}

/// Strips the leading `0x00` Report ID byte from a `HidD_GetFeature` buffer and resizes
/// cleanly to `requested_len` (truncating or zero-padding as needed).
pub fn unframe_windows_feature_report(raw: &[u8], requested_len: usize) -> Vec<u8> {
    let payload = if raw.first() == Some(&0x00) {
        &raw[1..]
    } else {
        raw
    };
    let mut out = vec![0u8; requested_len];
    let copy_len = payload.len().min(requested_len);
    out[..copy_len].copy_from_slice(&payload[..copy_len]);
    out
}

/// Low-level Windows HID system API seam (`SetupDi*` + `HidD_SetFeature` / `HidD_GetFeature`).
pub trait WinHidSysApi: Send + Sync {
    /// Enumerates all present HID device interfaces with VID, PID, UsagePage, and FeatureReportByteLength.
    fn enumerate_hid_devices(&self) -> Result<Vec<WinHidDeviceRecord>, LightingError>;

    /// Sends a pre-framed feature report buffer via `HidD_SetFeature`.
    fn set_feature_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError>;

    /// Sends a pre-framed output report buffer (defaults to [`Self::set_feature_report`] for mocks).
    fn set_output_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        self.set_feature_report(path, report)
    }

    /// Reads a feature report buffer via `HidD_GetFeature` (caller sets `buf[0]` to Report ID).
    fn get_feature_report(&self, path: &str, buf: &mut [u8]) -> Result<(), LightingError>;
}

/// Thread-safe in-memory mock [`WinHidSysApi`] enforcing Windows HID feature report sizing.
#[derive(Debug, Default)]
pub struct MockWinHidSysApi {
    devices: Mutex<Vec<WinHidDeviceRecord>>,
    sent_reports: Mutex<Vec<(String, Vec<u8>)>>,
    feature_buffers: Mutex<BTreeMap<String, Vec<u8>>>,
    feature_responses: Mutex<BTreeMap<(String, u8), Vec<u8>>>,
    fail_writes: Mutex<bool>,
    fail_reads: Mutex<bool>,
}

impl MockWinHidSysApi {
    pub fn new(devices: Vec<WinHidDeviceRecord>) -> Self {
        Self {
            devices: Mutex::new(devices),
            sent_reports: Mutex::new(Vec::new()),
            feature_buffers: Mutex::new(BTreeMap::new()),
            feature_responses: Mutex::new(BTreeMap::new()),
            fail_writes: Mutex::new(false),
            fail_reads: Mutex::new(false),
        }
    }

    pub fn set_feature_response(&self, path: &str, command: u8, framed_response: Vec<u8>) {
        self.feature_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((path.to_ascii_lowercase(), command), framed_response);
    }

    pub fn set_fail_writes(&self, fail: bool) {
        *self.fail_writes.lock().unwrap_or_else(|e| e.into_inner()) = fail;
    }

    pub fn set_fail_reads(&self, fail: bool) {
        *self.fail_reads.lock().unwrap_or_else(|e| e.into_inner()) = fail;
    }

    pub fn sent_reports(&self) -> Vec<(String, Vec<u8>)> {
        self.sent_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn seed_feature_buffer(&self, path: &str, buf: Vec<u8>) {
        self.feature_buffers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_ascii_lowercase(), buf);
    }

    fn find_device(&self, path: &str) -> Option<WinHidDeviceRecord> {
        self.devices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|d| d.path.eq_ignore_ascii_case(path))
            .cloned()
    }
}

impl WinHidSysApi for MockWinHidSysApi {
    fn enumerate_hid_devices(&self) -> Result<Vec<WinHidDeviceRecord>, LightingError> {
        Ok(self
            .devices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    fn set_feature_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        if *self.fail_writes.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(LightingError::WriteFailed(
                "Simulated HidD_SetFeature failure".to_string(),
            ));
        }
        let dev = self.find_device(path).ok_or(LightingError::Unavailable)?;
        if report.len() != dev.feature_report_byte_length {
            return Err(LightingError::WriteFailed(format!(
                "HidD_SetFeature buffer length {} != device FeatureReportByteLength {}",
                report.len(),
                dev.feature_report_byte_length
            )));
        }
        self.sent_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((dev.path.clone(), report.to_vec()));
        let key = dev.path.to_ascii_lowercase();
        let cmd = report.get(1).copied();
        let seeded = cmd.and_then(|c| {
            self.feature_responses
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(key.clone(), c))
                .cloned()
        });
        if let Some(resp) = seeded {
            self.feature_buffers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, resp);
        } else if cmd != Some(0xA2) {
            self.feature_buffers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, report.to_vec());
        }
        Ok(())
    }

    fn set_output_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        if *self.fail_writes.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(LightingError::WriteFailed(
                "Simulated HidD_SetOutputReport failure".to_string(),
            ));
        }
        let dev = self.find_device(path).ok_or(LightingError::Unavailable)?;
        if report.len() != dev.output_report_byte_length {
            return Err(LightingError::WriteFailed(format!(
                "HidD_SetOutputReport buffer length {} != device OutputReportByteLength {}",
                report.len(),
                dev.output_report_byte_length
            )));
        }
        self.sent_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((dev.path.clone(), report.to_vec()));
        Ok(())
    }

    fn get_feature_report(&self, path: &str, buf: &mut [u8]) -> Result<(), LightingError> {
        if *self.fail_reads.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(LightingError::WriteFailed(
                "Simulated HidD_GetFeature failure".to_string(),
            ));
        }
        let dev = self.find_device(path).ok_or(LightingError::Unavailable)?;
        if buf.len() != dev.feature_report_byte_length {
            return Err(LightingError::InvalidConfig(format!(
                "HidD_GetFeature buffer length {} != device FeatureReportByteLength {}",
                buf.len(),
                dev.feature_report_byte_length
            )));
        }
        let stored = self
            .feature_buffers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&dev.path.to_ascii_lowercase())
            .cloned();
        buf.fill(0);
        if let Some(src) = stored {
            let n = src.len().min(buf.len());
            buf[..n].copy_from_slice(&src[..n]);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedHidMeta {
    version_number: u16,
    usage_page: u16,
    usage: u16,
    feature_report_byte_length: usize,
    output_report_byte_length: usize,
}

impl From<&WinHidDeviceRecord> for CachedHidMeta {
    fn from(rec: &WinHidDeviceRecord) -> Self {
        Self {
            version_number: rec.version_number,
            usage_page: rec.usage_page,
            usage: rec.usage,
            feature_report_byte_length: rec.feature_report_byte_length,
            output_report_byte_length: rec.output_report_byte_length,
        }
    }
}

/// Windows USB HID [`HidDeviceTransport`] backed by [`WinHidSysApi`].
pub struct WindowsHidTransport {
    sys: Arc<dyn WinHidSysApi>,
    enumerate_lock: Mutex<()>,
    device_cache: Mutex<BTreeMap<String, CachedHidMeta>>,
}

impl WindowsHidTransport {
    pub fn new(sys: Arc<dyn WinHidSysApi>) -> Self {
        Self {
            sys,
            enumerate_lock: Mutex::new(()),
            device_cache: Mutex::new(BTreeMap::new()),
        }
    }

    fn lookup_cached_field<T: Copy>(
        cache: &BTreeMap<String, CachedHidMeta>,
        path: &str,
        extract: &impl Fn(CachedHidMeta) -> T,
    ) -> Option<T> {
        cache
            .get(path)
            .or_else(|| {
                if path.bytes().any(|b| b.is_ascii_uppercase()) {
                    cache.get(&path.to_ascii_lowercase())
                } else {
                    None
                }
            })
            .copied()
            .map(extract)
    }

    fn refresh_cache_locked(&self) -> Result<Vec<WinHidDeviceRecord>, LightingError> {
        let mut records = self.sys.enumerate_hid_devices()?;
        let mut cache = self.device_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.clear();
        for rec in &mut records {
            rec.path.make_ascii_lowercase();
            cache.insert(rec.path.clone(), CachedHidMeta::from(&*rec));
        }
        Ok(records)
    }

    fn refresh_cache(&self) -> Result<Vec<WinHidDeviceRecord>, LightingError> {
        let _enum_guard = self
            .enumerate_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.refresh_cache_locked()
    }

    fn invalidate_cache(&self) {
        self.device_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn resolve_field<T: Copy>(
        &self,
        path: &str,
        extract: impl Fn(CachedHidMeta) -> T,
    ) -> Result<T, LightingError> {
        {
            let cache = self.device_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(val) = Self::lookup_cached_field(&cache, path, &extract) {
                return Ok(val);
            }
        }
        let _enum_guard = self
            .enumerate_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        {
            let cache = self.device_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(val) = Self::lookup_cached_field(&cache, path, &extract) {
                return Ok(val);
            }
        }
        let records = self.refresh_cache_locked()?;
        records
            .iter()
            .find(|r| r.path.eq_ignore_ascii_case(path))
            .map(|r| extract(CachedHidMeta::from(r)))
            .ok_or(LightingError::Unavailable)
    }
}

impl HidDeviceTransport for WindowsHidTransport {
    fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
        let records = self.refresh_cache()?;
        Ok(records
            .into_iter()
            .map(|r| HidDeviceInfo {
                vendor_id: r.vendor_id,
                product_id: r.product_id,
                path: r.path,
            })
            .collect())
    }

    fn send_feature_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        let feature_len = self.resolve_field(path, |r| r.feature_report_byte_length)?;
        with_framed_windows_report(
            report,
            feature_len,
            "feature",
            "FeatureReportByteLength",
            |framed| {
                let res = self.sys.set_feature_report(path, framed);
                if res.is_err() {
                    self.invalidate_cache();
                }
                res
            },
        )
    }

    fn send_output_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        let output_len = self.resolve_field(path, |r| r.output_report_byte_length)?;
        with_framed_windows_report(
            report,
            output_len,
            "output",
            "report byte length",
            |framed| {
                let res = self.sys.set_output_report(path, framed);
                if res.is_err() {
                    self.invalidate_cache();
                }
                res
            },
        )
    }

    fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
        const STACK_REPORT_CAP: usize = 65;
        if len == 0 {
            return Err(LightingError::InvalidConfig(
                "HID feature report read length cannot be 0".to_string(),
            ));
        }
        let feature_len = self.resolve_field(path, |r| r.feature_report_byte_length)?;
        if feature_len <= 1 {
            return Err(LightingError::InvalidConfig(format!(
                "HID device reports FeatureReportByteLength == {feature_len} (must be > 1)"
            )));
        }
        if feature_len <= STACK_REPORT_CAP {
            let mut raw = [0u8; STACK_REPORT_CAP];
            let buf = &mut raw[..feature_len];
            buf[0] = 0x00;
            if let Err(err) = self.sys.get_feature_report(path, buf) {
                self.invalidate_cache();
                return Err(err);
            }
            Ok(unframe_windows_feature_report(buf, len))
        } else {
            let mut raw = vec![0u8; feature_len];
            raw[0] = 0x00;
            if let Err(err) = self.sys.get_feature_report(path, &mut raw) {
                self.invalidate_cache();
                return Err(err);
            }
            Ok(unframe_windows_feature_report(&raw, len))
        }
    }

    fn device_usage_page(&self, path: &str) -> Option<u16> {
        self.resolve_field(path, |r| r.usage_page).ok()
    }

    fn device_usage(&self, path: &str) -> Option<u16> {
        self.resolve_field(path, |r| r.usage).ok()
    }

    fn device_version_number(&self, path: &str) -> Option<u16> {
        self.resolve_field(path, |r| r.version_number).ok()
    }

    fn device_output_report_byte_length(&self, path: &str) -> Option<usize> {
        self.resolve_field(path, |r| r.output_report_byte_length)
            .ok()
    }

    fn device_interface_number(&self, _path: &str) -> Option<i32> {
        None
    }

    fn requires_explicit_interface_metadata(&self) -> bool {
        true
    }
}

/// Validates that a Windows HID device interface path is non-empty, contains no interior NUL
/// characters, and begins with the `\\?\hid#` device interface prefix (ASCII case-insensitive).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn validate_windows_hid_device_path(path: &str) -> Result<(), LightingError> {
    const HID_PREFIX: &str = r"\\?\hid#";
    if path.is_empty() {
        return Err(LightingError::InvalidConfig(
            "Windows HID device path must not be empty".to_string(),
        ));
    }
    if path.contains('\0') {
        return Err(LightingError::InvalidConfig(
            "Windows HID device path must not contain NUL characters".to_string(),
        ));
    }
    let prefix_matches = path
        .as_bytes()
        .get(..HID_PREFIX.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(HID_PREFIX.as_bytes()));
    if !prefix_matches {
        return Err(LightingError::InvalidConfig(format!(
            "Windows HID device path must start with {HID_PREFIX}: {path}"
        )));
    }
    if path.split(['\\', '/']).any(|component| component == "..") {
        return Err(LightingError::InvalidConfig(format!(
            "Windows HID device path must not contain parent-directory traversal: {path}"
        )));
    }
    Ok(())
}

/// Verifies `HidD_GetAttributes` results against the enumerated `(vendor_id, product_id)` for
/// `path`, failing closed with a retryable `LightingError::Io(ErrorKind::NotFound)` on invalid
/// HID handles, unknown/unenumerated paths, or VID/PID mismatches so upper layers invalidate
/// caches and re-enumerate after USB/HID replug.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn verify_windows_hid_attributes(
    path: &str,
    attr_ok: bool,
    actual_id: (u16, u16),
    expected_id: Option<(u16, u16)>,
) -> Result<(), LightingError> {
    if !attr_ok {
        return Err(LightingError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Opened handle is not a valid HID device: {path}"),
        )));
    }
    let Some((expected_vid, expected_pid)) = expected_id else {
        return Err(LightingError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Unable to verify expected Windows HID VID/PID for {path}"),
        )));
    };
    let (actual_vid, actual_pid) = actual_id;
    if actual_vid != expected_vid || actual_pid != expected_pid {
        return Err(LightingError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "Windows HID device mismatch on {path}: expected {expected_vid:04X}:{expected_pid:04X}, got {actual_vid:04X}:{actual_pid:04X}"
            ),
        )));
    }
    Ok(())
}

/// Pre-checks that `normalized_key` was enumerated in `known_ids` before opening a Windows HID
/// handle, then verifies `HidD_GetAttributes` against the expected `(vendor_id, product_id)`.
#[cfg_attr(not(windows), allow(dead_code))]
fn open_verified_windows_hid_handle<H>(
    known_ids: &Mutex<BTreeMap<String, (u16, u16)>>,
    path: &str,
    normalized_key: &str,
    open_handle: impl FnOnce(&str) -> Result<H, LightingError>,
    get_attributes: impl FnOnce(&H) -> (bool, (u16, u16)),
) -> Result<H, LightingError> {
    let expected_id = known_ids
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(normalized_key)
        .copied()
        .ok_or_else(|| {
            LightingError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("HID device path not enumerated: {path}"),
            ))
        })?;
    let handle = open_handle(path)?;
    let (attr_ok, actual_id) = get_attributes(&handle);
    verify_windows_hid_attributes(path, attr_ok, actual_id, Some(expected_id))?;
    Ok(handle)
}

/// Win32 `IOCTL_HID_SET_FEATURE` (`CTL_CODE(FILE_DEVICE_KEYBOARD=0x0b, 100, METHOD_IN_DIRECT=1, FILE_ANY_ACCESS=0)`).
pub const IOCTL_HID_SET_FEATURE: u32 = 0x000B_0191;
/// Win32 `IOCTL_HID_GET_FEATURE` (`CTL_CODE(FILE_DEVICE_KEYBOARD=0x0b, 100, METHOD_OUT_DIRECT=2, FILE_ANY_ACCESS=0)`).
pub const IOCTL_HID_GET_FEATURE: u32 = 0x000B_0192;

#[cfg(windows)]
mod win_hid_ffi {
    use super::{
        open_verified_windows_hid_handle, validate_windows_hid_device_path, WinHidDeviceRecord,
        WinHidSysApi, IOCTL_HID_GET_FEATURE, IOCTL_HID_SET_FEATURE,
    };
    use crate::handle_cache::HandleSlotCache;
    use crate::transport::LightingError;
    use core::ffi::c_void;
    use std::borrow::Cow;
    use std::mem::size_of;
    use std::ptr;

    type Handle = *mut c_void;
    type HDevInfo = *mut c_void;
    type PreparsedData = *mut c_void;
    type Bool = i32;
    type Boolean = u8;
    type NtStatus = i32;

    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const DIGCF_PRESENT: u32 = 0x0000_0002;
    const DIGCF_DEVICEINTERFACE: u32 = 0x0000_0010;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const ERROR_IO_PENDING: i32 = 997;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const HID_OUTPUT_WRITE_TIMEOUT_MS: u32 = 5_000;
    const HID_FEATURE_IO_TIMEOUT_MS: u32 = 5_000;
    const HIDP_STATUS_SUCCESS: NtStatus = 0x0011_0000_u32 as i32;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: Handle,
    }

    #[cfg(target_pointer_width = "64")]
    const SP_DEVICE_INTERFACE_DETAIL_DATA_W_CB_SIZE: u32 = 8;
    #[cfg(target_pointer_width = "32")]
    const SP_DEVICE_INTERFACE_DETAIL_DATA_W_CB_SIZE: u32 = 6;

    #[allow(dead_code)]
    type HidGuid = ucc_hardware::WinGuid;

    #[allow(dead_code)]
    #[repr(C)]
    struct HiddAttributes {
        size: u32,
        vendor_id: u16,
        product_id: u16,
        version_number: u16,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Default)]
    struct HidpCaps {
        usage: u16,
        usage_page: u16,
        input_report_byte_length: u16,
        output_report_byte_length: u16,
        feature_report_byte_length: u16,
        reserved: [u16; 17],
        number_link_collection_nodes: u16,
        number_input_button_caps: u16,
        number_input_value_caps: u16,
        number_input_data_indices: u16,
        number_output_button_caps: u16,
        number_output_value_caps: u16,
        number_output_data_indices: u16,
        number_feature_button_caps: u16,
        number_feature_value_caps: u16,
        number_feature_data_indices: u16,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct SpDeviceInterfaceData {
        cb_size: u32,
        interface_class_guid: HidGuid,
        flags: u32,
        reserved: usize,
    }

    #[link(name = "hid")]
    extern "system" {
        fn HidD_GetHidGuid(hid_guid: *mut HidGuid);
        fn HidD_GetAttributes(
            hid_device_object: Handle,
            attributes: *mut HiddAttributes,
        ) -> Boolean;
        fn HidD_GetPreparsedData(
            hid_device_object: Handle,
            preparsed_data: *mut PreparsedData,
        ) -> Boolean;
        fn HidD_FreePreparsedData(preparsed_data: PreparsedData) -> Boolean;
        fn HidP_GetCaps(preparsed_data: PreparsedData, capabilities: *mut HidpCaps) -> NtStatus;
    }

    #[link(name = "setupapi")]
    extern "system" {
        fn SetupDiGetClassDevsW(
            class_guid: *const HidGuid,
            enumerator: *const u16,
            hwnd_parent: Handle,
            flags: u32,
        ) -> HDevInfo;
        fn SetupDiEnumDeviceInterfaces(
            device_info_set: HDevInfo,
            device_info_data: *const c_void,
            interface_class_guid: *const HidGuid,
            member_index: u32,
            device_interface_data: *mut SpDeviceInterfaceData,
        ) -> Bool;
        fn SetupDiGetDeviceInterfaceDetailW(
            device_info_set: HDevInfo,
            device_interface_data: *const SpDeviceInterfaceData,
            device_interface_detail_data: *mut c_void,
            device_interface_detail_data_size: u32,
            required_size: *mut u32,
            device_info_data: *mut c_void,
        ) -> Bool;
        fn SetupDiDestroyDeviceInfoList(device_info_set: HDevInfo) -> Bool;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *const c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: Handle,
        ) -> Handle;
        fn WriteFile(
            file: Handle,
            buffer: *const c_void,
            number_of_bytes_to_write: u32,
            number_of_bytes_written: *mut u32,
            overlapped: *mut Overlapped,
        ) -> Bool;
        fn DeviceIoControl(
            device: Handle,
            io_control_code: u32,
            in_buffer: *const c_void,
            in_buffer_size: u32,
            out_buffer: *mut c_void,
            out_buffer_size: u32,
            bytes_returned: *mut u32,
            overlapped: *mut Overlapped,
        ) -> Bool;
        fn CreateEventW(
            event_attributes: *const c_void,
            manual_reset: Bool,
            initial_state: Bool,
            name: *const u16,
        ) -> Handle;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn GetOverlappedResult(
            file: Handle,
            overlapped: *mut Overlapped,
            number_of_bytes_transferred: *mut u32,
            wait: Bool,
        ) -> Bool;
        fn CancelIoEx(file: Handle, overlapped: *mut Overlapped) -> Bool;
        fn CloseHandle(object: Handle) -> Bool;
    }

    #[derive(Debug)]
    struct WinHandleGuard {
        handle: Handle,
    }

    // SAFETY: Windows kernel file handles are thread-safe to transfer across threads;
    // concurrent access is serialized by the enclosing `Mutex` in `LiveWinHidSysApi`.
    unsafe impl Send for WinHandleGuard {}

    impl WinHandleGuard {
        fn open_wide(
            wide_nul: &[u16],
            desired_access: u32,
            flags_and_attributes: u32,
        ) -> Result<Self, LightingError> {
            let handle = unsafe {
                CreateFileW(
                    wide_nul.as_ptr(),
                    desired_access,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    ptr::null(),
                    OPEN_EXISTING,
                    flags_and_attributes,
                    ptr::null_mut(),
                )
            };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return Err(LightingError::Io(std::io::Error::last_os_error()));
            }
            Ok(Self { handle })
        }

        fn open(
            path: &str,
            desired_access: u32,
            flags_and_attributes: u32,
        ) -> Result<Self, LightingError> {
            validate_windows_hid_device_path(path)?;
            const STACK_WIDE_CAP: usize = 260;
            let mut stack_buf = [0u16; STACK_WIDE_CAP];
            let mut len = 0usize;
            for unit in path.encode_utf16() {
                if len + 1 >= STACK_WIDE_CAP {
                    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
                    return Self::open_wide(&wide, desired_access, flags_and_attributes);
                }
                stack_buf[len] = unit;
                len += 1;
            }
            stack_buf[len] = 0;
            Self::open_wide(&stack_buf[..=len], desired_access, flags_and_attributes)
        }

        fn as_raw(&self) -> Handle {
            self.handle
        }
    }

    impl Drop for WinHandleGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }

    struct DeviceInfoSetGuard {
        set: HDevInfo,
    }

    impl DeviceInfoSetGuard {
        fn for_hid_class(guid: &HidGuid) -> Result<Self, LightingError> {
            let set = unsafe {
                SetupDiGetClassDevsW(
                    guid,
                    ptr::null(),
                    ptr::null_mut(),
                    DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
                )
            };
            if set.is_null() || set == INVALID_HANDLE_VALUE {
                return Err(LightingError::Io(std::io::Error::last_os_error()));
            }
            Ok(Self { set })
        }

        fn as_raw(&self) -> HDevInfo {
            self.set
        }
    }

    impl Drop for DeviceInfoSetGuard {
        fn drop(&mut self) {
            if !self.set.is_null() && self.set != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = SetupDiDestroyDeviceInfoList(self.set);
                }
            }
        }
    }

    struct PreparsedDataGuard {
        ptr: PreparsedData,
    }

    impl PreparsedDataGuard {
        fn acquire(handle: Handle) -> Option<Self> {
            let mut ptr: PreparsedData = ptr::null_mut();
            let ok = unsafe { HidD_GetPreparsedData(handle, &mut ptr) };
            if ok != 0 && !ptr.is_null() {
                Some(Self { ptr })
            } else {
                None
            }
        }

        fn as_raw(&self) -> PreparsedData {
            self.ptr
        }
    }

    impl Drop for PreparsedDataGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                unsafe {
                    let _ = HidD_FreePreparsedData(self.ptr);
                }
            }
        }
    }

    /// Live Windows HID system API backed by `hid.dll`, `setupapi.dll`, and `kernel32.dll`.
    #[derive(Debug, Default)]
    pub struct LiveWinHidSysApi {
        open_handles: HandleSlotCache<WinHandleGuard>,
        known_ids: std::sync::Mutex<std::collections::BTreeMap<String, (u16, u16)>>,
        enumerate_lock: std::sync::Mutex<()>,
    }

    impl LiveWinHidSysApi {
        pub fn new() -> Self {
            Self::default()
        }

        fn with_open_handle<T>(
            &self,
            path: &str,
            mut op: impl FnMut(&WinHandleGuard) -> Result<T, LightingError>,
        ) -> Result<T, LightingError> {
            validate_windows_hid_device_path(path)?;
            let key: Cow<'_, str> = if path.bytes().any(|b| b.is_ascii_uppercase()) {
                Cow::Owned(path.to_ascii_lowercase())
            } else {
                Cow::Borrowed(path)
            };
            self.open_handles.with_handle(
                &key,
                || {
                    open_verified_windows_hid_handle(
                        &self.known_ids,
                        path,
                        key.as_ref(),
                        |p| {
                            WinHandleGuard::open(
                                p,
                                GENERIC_READ | GENERIC_WRITE,
                                FILE_FLAG_OVERLAPPED,
                            )
                        },
                        |handle| {
                            let mut attrs = HiddAttributes {
                                size: size_of::<HiddAttributes>() as u32,
                                vendor_id: 0,
                                product_id: 0,
                                version_number: 0,
                            };
                            let attr_ok =
                                unsafe { HidD_GetAttributes(handle.as_raw(), &mut attrs) };
                            (attr_ok != 0, (attrs.vendor_id, attrs.product_id))
                        },
                    )
                },
                |handle| op(handle),
            )
        }

        fn read_interface_path_wide(
            dev_info: HDevInfo,
            iface_data: &SpDeviceInterfaceData,
            detail_buf: &mut Vec<u32>,
            wide_buf: &mut Vec<u16>,
        ) -> bool {
            wide_buf.clear();
            let mut required_size: u32 = 0;
            unsafe {
                let _ = SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    iface_data,
                    ptr::null_mut(),
                    0,
                    &mut required_size,
                    ptr::null_mut(),
                );
            }
            const MAX_DETAIL_SIZE: u32 = 64 * 1024;
            let min_size = size_of::<u32>() as u32;
            if required_size <= min_size || required_size > MAX_DETAIL_SIZE {
                return false;
            }

            let required_bytes = required_size as usize;
            let needed_words = required_bytes.div_ceil(4);
            detail_buf.clear();
            detail_buf.resize(needed_words, 0);
            detail_buf[0] = SP_DEVICE_INTERFACE_DETAIL_DATA_W_CB_SIZE;

            let ok = unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    iface_data,
                    detail_buf.as_mut_ptr().cast::<c_void>(),
                    required_size,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return false;
            }

            let byte_len = required_bytes.saturating_sub(4);
            let mut remaining = byte_len;
            'decode: for &word in detail_buf.get(1..).unwrap_or(&[]) {
                let bytes = word.to_ne_bytes();
                for &pair in bytes.as_chunks::<2>().0 {
                    if remaining < 2 {
                        break 'decode;
                    }
                    remaining -= 2;
                    let code_unit = u16::from_ne_bytes(pair);
                    if code_unit == 0 {
                        break 'decode;
                    }
                    wide_buf.push(code_unit);
                }
            }
            if wide_buf.is_empty() {
                return false;
            }
            wide_buf.push(0);
            true
        }

        fn query_device_record(wide_nul: &[u16]) -> Option<WinHidDeviceRecord> {
            // Opening with desired_access = 0 and flags = 0 permits synchronous metadata queries
            // even on exclusive devices without FILE_FLAG_OVERLAPPED.
            let guard = WinHandleGuard::open_wide(wide_nul, 0, 0).ok()?;
            let mut attrs = HiddAttributes {
                size: size_of::<HiddAttributes>() as u32,
                vendor_id: 0,
                product_id: 0,
                version_number: 0,
            };
            let attr_ok = unsafe { HidD_GetAttributes(guard.as_raw(), &mut attrs) };
            if attr_ok == 0 {
                return None;
            }

            let preparsed = PreparsedDataGuard::acquire(guard.as_raw())?;
            let mut caps = HidpCaps::default();
            let caps_status = unsafe { HidP_GetCaps(preparsed.as_raw(), &mut caps) };
            if caps_status != HIDP_STATUS_SUCCESS {
                return None;
            }

            let wide_no_nul = wide_nul.strip_suffix(&[0]).unwrap_or(wide_nul);
            let mut path = String::from_utf16_lossy(wide_no_nul);
            path.make_ascii_lowercase();

            Some(WinHidDeviceRecord {
                path,
                vendor_id: attrs.vendor_id,
                product_id: attrs.product_id,
                version_number: attrs.version_number,
                usage_page: caps.usage_page,
                usage: caps.usage,
                feature_report_byte_length: usize::from(caps.feature_report_byte_length),
                output_report_byte_length: usize::from(caps.output_report_byte_length),
            })
        }
    }

    impl WinHidSysApi for LiveWinHidSysApi {
        fn enumerate_hid_devices(&self) -> Result<Vec<WinHidDeviceRecord>, LightingError> {
            // Serialize concurrent enumerations so a stale snapshot never overwrites newer `known_ids`.
            let _enum_guard = self
                .enumerate_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.open_handles.clear();
            let mut hid_guid = HidGuid::default();
            unsafe {
                HidD_GetHidGuid(&mut hid_guid);
            }
            let dev_info = DeviceInfoSetGuard::for_hid_class(&hid_guid)?;

            const MAX_HID_DEVICES: u32 = 512;
            let mut records = Vec::new();
            let mut discovered_ids = std::collections::BTreeMap::new();
            let mut detail_buf: Vec<u32> = Vec::new();
            let mut wide_buf: Vec<u16> = Vec::new();
            let mut index: u32 = 0;
            while index < MAX_HID_DEVICES {
                let mut iface_data = SpDeviceInterfaceData {
                    cb_size: size_of::<SpDeviceInterfaceData>() as u32,
                    interface_class_guid: HidGuid::default(),
                    flags: 0,
                    reserved: 0,
                };
                let ok = unsafe {
                    SetupDiEnumDeviceInterfaces(
                        dev_info.as_raw(),
                        ptr::null(),
                        &hid_guid,
                        index,
                        &mut iface_data,
                    )
                };
                if ok == 0 {
                    break;
                }
                index = index.saturating_add(1);

                if Self::read_interface_path_wide(
                    dev_info.as_raw(),
                    &iface_data,
                    &mut detail_buf,
                    &mut wide_buf,
                ) {
                    if let Some(rec) = Self::query_device_record(&wide_buf) {
                        discovered_ids.insert(
                            rec.path.to_ascii_lowercase(),
                            (rec.vendor_id, rec.product_id),
                        );
                        records.push(rec);
                    }
                }
            }

            *self.known_ids.lock().unwrap_or_else(|e| e.into_inner()) = discovered_ids;
            // Re-evict any handle opened concurrently against stale pre-enumeration `known_ids`.
            self.open_handles.clear();
            Ok(records)
        }

        fn set_feature_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
            let len = u32::try_from(report.len()).map_err(|_| {
                LightingError::InvalidConfig("HID feature report length exceeds u32::MAX".into())
            })?;
            self.with_open_handle(path, |handle| {
                // Handles are opened with `FILE_FLAG_OVERLAPPED`, so feature reports must use
                // `DeviceIoControl(IOCTL_HID_SET_FEATURE)` with an `OVERLAPPED` structure and
                // bounded wait/cancel instead of synchronous `HidD_SetFeature(..., NULL)`.
                // Per Microsoft WDK (`hidclass.h`), `IOCTL_HID_SET_FEATURE` completes with
                // `STATUS_SUCCESS` and `IoStatus.Information = 0`, so do not compare `transferred`
                // against `len`.
                let _ = device_io_control_overlapped(
                    handle.as_raw(),
                    IOCTL_HID_SET_FEATURE,
                    report.as_ptr().cast::<c_void>(),
                    len,
                    ptr::null_mut(),
                    0,
                    "IOCTL_HID_SET_FEATURE",
                )?;
                // `report[0]` is the leading Windows HID Report ID (`0x00`); pass the unframed
                // ITE payload (`report[1..]`) to match Linux OEM post-feature pacing.
                let payload = report.get(1..).unwrap_or(&[]);
                std::thread::sleep(crate::hidraw_linux::hidraw_post_feature_delay(payload));
                Ok(())
            })
        }

        fn set_output_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
            let len = u32::try_from(report.len()).map_err(|_| {
                LightingError::InvalidConfig("HID output report length exceeds u32::MAX".into())
            })?;
            self.with_open_handle(path, |handle| {
                let raw_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
                if raw_event.is_null() {
                    return Err(LightingError::Io(std::io::Error::last_os_error()));
                }
                let event = WinHandleGuard { handle: raw_event };
                let mut overlapped = Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: 0,
                    offset_high: 0,
                    h_event: event.as_raw(),
                };
                let overlapped_ptr = ptr::addr_of_mut!(overlapped);
                let ok = unsafe {
                    WriteFile(
                        handle.as_raw(),
                        report.as_ptr().cast::<c_void>(),
                        len,
                        ptr::null_mut(),
                        overlapped_ptr,
                    )
                };
                if ok == 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(ERROR_IO_PENDING) {
                        return Err(LightingError::Io(err));
                    }
                    let wait =
                        unsafe { WaitForSingleObject(event.as_raw(), HID_OUTPUT_WRITE_TIMEOUT_MS) };
                    if wait != WAIT_OBJECT_0 {
                        let wait_err = if wait == WAIT_TIMEOUT {
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                format!(
                                    "HID WriteFile timed out after {HID_OUTPUT_WRITE_TIMEOUT_MS} ms"
                                ),
                            )
                        } else {
                            std::io::Error::last_os_error()
                        };
                        // Cancel pending IRP and wait for completion before `overlapped` and
                        // `report` leave scope so the kernel cannot write to freed stack memory.
                        unsafe {
                            let _ = CancelIoEx(handle.as_raw(), overlapped_ptr);
                            let mut cancelled_bytes: u32 = 0;
                            let _ = GetOverlappedResult(
                                handle.as_raw(),
                                overlapped_ptr,
                                &mut cancelled_bytes,
                                1,
                            );
                        }
                        return Err(LightingError::Io(wait_err));
                    }
                }
                let mut written: u32 = 0;
                let done = unsafe {
                    GetOverlappedResult(handle.as_raw(), overlapped_ptr, &mut written, 0)
                };
                if done == 0 {
                    return Err(LightingError::Io(std::io::Error::last_os_error()));
                }
                if written != len {
                    return Err(LightingError::WriteFailed(format!(
                        "HID WriteFile short write: wrote {written} of {len} bytes"
                    )));
                }
                Ok(())
            })
        }

        fn get_feature_report(&self, path: &str, buf: &mut [u8]) -> Result<(), LightingError> {
            let len = u32::try_from(buf.len()).map_err(|_| {
                LightingError::InvalidConfig("HID feature report length exceeds u32::MAX".into())
            })?;
            self.with_open_handle(path, |handle| {
                // Per Microsoft WDK (`hidclass.h`), `IOCTL_HID_GET_FEATURE` may report `len - 1`
                // (excluding Report ID 0) or `0` in `IoStatus.Information` on `STATUS_SUCCESS`,
                // matching `hid.dll!HidD_GetFeature`.
                let _ = device_io_control_overlapped(
                    handle.as_raw(),
                    IOCTL_HID_GET_FEATURE,
                    ptr::null(),
                    0,
                    buf.as_mut_ptr().cast::<c_void>(),
                    len,
                    "IOCTL_HID_GET_FEATURE",
                )?;
                Ok(())
            })
        }
    }

    fn device_io_control_overlapped(
        handle: Handle,
        ioctl_code: u32,
        in_buf: *const c_void,
        in_len: u32,
        out_buf: *mut c_void,
        out_len: u32,
        op_name: &str,
    ) -> Result<u32, LightingError> {
        let raw_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if raw_event.is_null() {
            return Err(LightingError::Io(std::io::Error::last_os_error()));
        }
        let event = WinHandleGuard { handle: raw_event };
        let mut overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: event.as_raw(),
        };
        let overlapped_ptr = ptr::addr_of_mut!(overlapped);
        let ok = unsafe {
            DeviceIoControl(
                handle,
                ioctl_code,
                in_buf,
                in_len,
                out_buf,
                out_len,
                ptr::null_mut(),
                overlapped_ptr,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_IO_PENDING) {
                return Err(LightingError::Io(err));
            }
            let wait = unsafe { WaitForSingleObject(event.as_raw(), HID_FEATURE_IO_TIMEOUT_MS) };
            if wait != WAIT_OBJECT_0 {
                let wait_err = if wait == WAIT_TIMEOUT {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("HID {op_name} timed out after {HID_FEATURE_IO_TIMEOUT_MS} ms"),
                    )
                } else {
                    std::io::Error::last_os_error()
                };
                // Cancel pending IRP and wait for completion before `overlapped` and caller
                // buffers leave scope so the kernel cannot DMA/write into freed memory.
                unsafe {
                    let _ = CancelIoEx(handle, overlapped_ptr);
                    let mut cancelled_bytes: u32 = 0;
                    let _ = GetOverlappedResult(handle, overlapped_ptr, &mut cancelled_bytes, 1);
                }
                return Err(LightingError::Io(wait_err));
            }
        }
        let mut transferred: u32 = 0;
        let done = unsafe { GetOverlappedResult(handle, overlapped_ptr, &mut transferred, 0) };
        if done == 0 {
            return Err(LightingError::Io(std::io::Error::last_os_error()));
        }
        Ok(transferred)
    }
}

#[cfg(windows)]
pub use win_hid_ffi::LiveWinHidSysApi;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_hid_feature_ioctl_codes_match_win32_ctl_code_spec() {
        // CTL_CODE(FILE_DEVICE_KEYBOARD=0x000b, Function=100, Method, FILE_ANY_ACCESS=0)
        const FILE_DEVICE_KEYBOARD: u32 = 0x000B;
        const METHOD_IN_DIRECT: u32 = 1;
        const METHOD_OUT_DIRECT: u32 = 2;
        assert_eq!(
            IOCTL_HID_SET_FEATURE,
            (FILE_DEVICE_KEYBOARD << 16) | (100 << 2) | METHOD_IN_DIRECT
        );
        assert_eq!(
            IOCTL_HID_GET_FEATURE,
            (FILE_DEVICE_KEYBOARD << 16) | (100 << 2) | METHOD_OUT_DIRECT
        );
    }

    #[test]
    fn validate_windows_hid_device_path_rejects_invalid_paths() {
        for bad in [
            "",
            r"C:\Windows\win.ini",
            r"\\.\PhysicalDrive0",
            "\\\\?\\hid#vid_048d\0extra",
            r"\\?\usb#vid_048d&pid_600b",
            r"\\?\hid",
            r"\\?\hid#vid_048d\..\foo",
            r"\\?\hid#vid_048d/../foo",
        ] {
            assert!(
                matches!(
                    validate_windows_hid_device_path(bad),
                    Err(LightingError::InvalidConfig(_))
                ),
                "expected InvalidConfig for path {bad:?}"
            );
        }
    }

    #[test]
    fn validate_windows_hid_device_path_accepts_valid_paths_case_insensitively() {
        for good in [
            r"\\?\hid#vid_048d&pid_600b&mi_01#7&1a2b3c4d&0&0000#{4d1e55b2}",
            r"\\?\HID#VID_048D&PID_600B&MI_01#7&1A2B3C4D&0&0000#{4D1E55B2}",
            r"\\?\HiD#vid_048d&pid_7000&mi_01#7&5e6f7a8b&0&0000#{4d1e55b2}",
        ] {
            assert!(
                validate_windows_hid_device_path(good).is_ok(),
                "expected Ok for valid HID path {good:?}"
            );
        }
    }

    #[test]
    fn verify_windows_hid_attributes_fails_closed_with_retryable_io_not_found() {
        let path = r"\\?\hid#vid_048d&pid_600b&mi_01#7&1a2b3c4d&0&0000#{4d1e55b2}";

        // (a) Invalid HID handle (`attr_ok == false`) must return retryable Io(NotFound), not InvalidConfig.
        let err =
            verify_windows_hid_attributes(path, false, (0x048D, 0x600B), Some((0x048D, 0x600B)))
                .expect_err("attr_ok == false must fail");
        assert!(
            matches!(err, LightingError::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound),
            "expected retryable Io(NotFound) for attr_ok == false, got {err:?}"
        );

        // (b) Missing `known_ids` entry (`expected_id == None`) must fail closed with retryable Io(NotFound).
        let err = verify_windows_hid_attributes(path, true, (0x048D, 0x600B), None)
            .expect_err("unknown path must fail closed");
        assert!(
            matches!(err, LightingError::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound),
            "expected retryable Io(NotFound) for unknown path, got {err:?}"
        );

        // (c) VID or PID mismatch must return retryable Io(NotFound), not InvalidConfig.
        for mismatched in [(0x1234, 0x600B), (0x048D, 0x9999)] {
            let err = verify_windows_hid_attributes(path, true, mismatched, Some((0x048D, 0x600B)))
                .expect_err("VID/PID mismatch must fail");
            assert!(
                matches!(err, LightingError::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound),
                "expected retryable Io(NotFound) for mismatch {mismatched:04X?}, got {err:?}"
            );
        }

        // (d) Matching attributes with `attr_ok == true` succeed.
        assert!(verify_windows_hid_attributes(
            path,
            true,
            (0x048D, 0x600B),
            Some((0x048D, 0x600B))
        )
        .is_ok());
    }

    #[test]
    fn windows_hid_replug_mismatch_triggers_cache_invalidation_and_retry() {
        use crate::hid_transport::UniwillHidTransport;
        use crate::transport::LightingTransport;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        const OLD_PATH: &str = r"\\?\hid#vid_048d&pid_600b&mi_01#old#{4d1e55b2}";
        const NEW_PATH: &str = r"\\?\hid#vid_048d&pid_600b&mi_01#new#{4d1e55b2}";

        struct ReplugSimWinHidSysApi {
            replugged: AtomicBool,
            enumerate_calls: AtomicUsize,
            known_ids: Mutex<BTreeMap<String, (u16, u16)>>,
            sent_paths: Mutex<Vec<String>>,
        }

        impl WinHidSysApi for ReplugSimWinHidSysApi {
            fn enumerate_hid_devices(&self) -> Result<Vec<WinHidDeviceRecord>, LightingError> {
                self.enumerate_calls.fetch_add(1, Ordering::AcqRel);
                let active_path = if self.replugged.load(Ordering::Acquire) {
                    NEW_PATH
                } else {
                    OLD_PATH
                };
                let mut ids = self.known_ids.lock().unwrap_or_else(|e| e.into_inner());
                ids.clear();
                ids.insert(active_path.to_ascii_lowercase(), (0x048D, 0x600B));
                Ok(vec![WinHidDeviceRecord {
                    path: active_path.to_string(),
                    vendor_id: 0x048D,
                    product_id: 0x600B,
                    version_number: 0x0002,
                    usage_page: 0xFF03,
                    usage: 0x0001,
                    feature_report_byte_length: 9,
                    output_report_byte_length: 65,
                }])
            }

            fn set_feature_report(&self, path: &str, _report: &[u8]) -> Result<(), LightingError> {
                let key = path.to_ascii_lowercase();
                let expected_id = self
                    .known_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&key)
                    .copied();
                let actual_id = if self.replugged.load(Ordering::Acquire)
                    && path.eq_ignore_ascii_case(OLD_PATH)
                {
                    (0x1234, 0x5678)
                } else {
                    (0x048D, 0x600B)
                };
                verify_windows_hid_attributes(path, true, actual_id, expected_id)?;
                self.sent_paths
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(key);
                Ok(())
            }

            fn get_feature_report(
                &self,
                _path: &str,
                _buf: &mut [u8],
            ) -> Result<(), LightingError> {
                Ok(())
            }
        }

        let sys = Arc::new(ReplugSimWinHidSysApi {
            replugged: AtomicBool::new(false),
            enumerate_calls: AtomicUsize::new(0),
            known_ids: Mutex::new(BTreeMap::new()),
            sent_paths: Mutex::new(Vec::new()),
        });
        let transport =
            UniwillHidTransport::new(Arc::new(WindowsHidTransport::new(Arc::clone(&sys) as _)));

        // First write enumerates and caches OLD_PATH.
        transport.write_keyboard_brightness(128).unwrap();
        assert_eq!(sys.enumerate_calls.load(Ordering::Acquire), 1);

        // Simulate USB/HID replug: OLD_PATH now reports a mismatched VID/PID while NEW_PATH is active.
        sys.replugged.store(true, Ordering::Release);
        transport.write_keyboard_brightness(200).unwrap();

        assert!(
            sys.enumerate_calls.load(Ordering::Acquire) >= 2,
            "mismatch error must trigger cache invalidation and re-enumeration"
        );
        let sent = sys.sent_paths.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.last().map(String::as_str), Some(NEW_PATH));
    }

    #[test]
    fn open_verified_windows_hid_handle_prechecks_known_ids_before_opening() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let path = r"\\?\hid#vid_048d&pid_600b&mi_01#7&1a2b3c4d&0&0000#{4d1e55b2}";
        let key = path.to_ascii_lowercase();
        let known_ids: Mutex<BTreeMap<String, (u16, u16)>> = Mutex::new(BTreeMap::new());
        let open_calls = AtomicUsize::new(0);

        // Missing path in known_ids must fail immediately with NotFound without calling open_handle.
        let err = open_verified_windows_hid_handle(
            &known_ids,
            path,
            &key,
            |_p| {
                open_calls.fetch_add(1, Ordering::AcqRel);
                Ok(42usize)
            },
            |_h| (true, (0x048D, 0x600B)),
        )
        .expect_err("unenumerated path must fail before opening handle");
        assert!(
            matches!(err, LightingError::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound),
            "expected Io(NotFound) for unenumerated path, got {err:?}"
        );
        assert_eq!(
            open_calls.load(Ordering::Acquire),
            0,
            "CreateFileW / open_handle must not be invoked when path is absent from known_ids"
        );

        // Once enumerated in known_ids, open_handle is called and matching attributes succeed.
        known_ids
            .lock()
            .unwrap()
            .insert(key.clone(), (0x048D, 0x600B));
        let handle = open_verified_windows_hid_handle(
            &known_ids,
            path,
            &key,
            |_p| {
                open_calls.fetch_add(1, Ordering::AcqRel);
                Ok(42usize)
            },
            |_h| (true, (0x048D, 0x600B)),
        )
        .expect("enumerated path with matching VID/PID must succeed");
        assert_eq!(handle, 42);
        assert_eq!(open_calls.load(Ordering::Acquire), 1);

        // Mismatched attributes after opening still fail with NotFound.
        let mismatch_err = open_verified_windows_hid_handle(
            &known_ids,
            path,
            &key,
            |_p| {
                open_calls.fetch_add(1, Ordering::AcqRel);
                Ok(43usize)
            },
            |_h| (true, (0x1234, 0x5678)),
        )
        .expect_err("VID/PID mismatch after open must fail");
        assert!(
            matches!(mismatch_err, LightingError::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound),
            "expected Io(NotFound) for mismatched VID/PID, got {mismatch_err:?}"
        );
        assert_eq!(open_calls.load(Ordering::Acquire), 2);
    }

    #[test]
    fn w18_01_concurrent_resolve_field_and_enumerate_are_serialized() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;

        struct SerializedEnumSys {
            active_enums: AtomicUsize,
            max_concurrent: AtomicUsize,
            enum_calls: AtomicUsize,
            device: WinHidDeviceRecord,
        }

        impl WinHidSysApi for SerializedEnumSys {
            fn enumerate_hid_devices(&self) -> Result<Vec<WinHidDeviceRecord>, LightingError> {
                let prev = self.active_enums.fetch_add(1, Ordering::AcqRel);
                let cur = prev + 1;
                self.max_concurrent.fetch_max(cur, Ordering::AcqRel);
                self.enum_calls.fetch_add(1, Ordering::AcqRel);
                std::thread::sleep(std::time::Duration::from_millis(10));
                self.active_enums.fetch_sub(1, Ordering::AcqRel);
                Ok(vec![self.device.clone()])
            }

            fn set_feature_report(&self, _path: &str, _report: &[u8]) -> Result<(), LightingError> {
                Ok(())
            }

            fn set_output_report(&self, _path: &str, _report: &[u8]) -> Result<(), LightingError> {
                Ok(())
            }

            fn get_feature_report(
                &self,
                _path: &str,
                _buf: &mut [u8],
            ) -> Result<(), LightingError> {
                Ok(())
            }
        }

        let sys = Arc::new(SerializedEnumSys {
            active_enums: AtomicUsize::new(0),
            max_concurrent: AtomicUsize::new(0),
            enum_calls: AtomicUsize::new(0),
            device: WinHidDeviceRecord {
                path: r"\\?\hid#vid_048d&pid_600b#1".into(),
                vendor_id: 0x048D,
                product_id: 0x600B,
                version_number: 1,
                usage_page: 0xFF89,
                usage: 0x00CC,
                feature_report_byte_length: 9,
                output_report_byte_length: 65,
            },
        });
        let transport = Arc::new(WindowsHidTransport::new(Arc::clone(&sys) as _));
        let barrier = Arc::new(Barrier::new(2));

        let t1 = {
            let tr = Arc::clone(&transport);
            let b = Arc::clone(&barrier);
            std::thread::spawn(move || {
                b.wait();
                tr.send_feature_report(
                    r"\\?\hid#vid_048d&pid_600b#1",
                    &[0x08, 0x02, 1, 5, 50, 0, 0, 0],
                )
            })
        };
        let t2 = {
            let tr = Arc::clone(&transport);
            let b = Arc::clone(&barrier);
            std::thread::spawn(move || {
                b.wait();
                tr.enumerate_devices()
            })
        };

        t1.join().unwrap().unwrap();
        let devs = t2.join().unwrap().unwrap();
        assert_eq!(devs.len(), 1);
        assert_eq!(
            sys.max_concurrent.load(Ordering::Acquire),
            1,
            "WindowsHidTransport must serialize enumerate_hid_devices across resolve_field and enumerate_devices"
        );
    }
}
