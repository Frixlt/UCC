// SPDX-License-Identifier: GPL-3.0-or-later

//! Linux `/dev/hidraw*` USB HID feature-report transport (`M14` / `ADR-05`).
//!
//! Enumerates `/sys/class/hidraw/hidraw*` (or a test-supplied sysfs root), parses `HID_ID` from
//! `device/uevent`, resolves USB `bInterfaceNumber` and HID report descriptor usage pages, and
//! sends/receives HID feature reports via Linux `HIDIOCSFEATURE` / `HIDIOCGFEATURE` ioctls with
//! `O_RDWR | O_NOFOLLOW | O_CLOEXEC`.

#[cfg(target_os = "linux")]
use crate::handle_cache::HandleSlotCache;
use crate::hid_transport::{read_sysfs_hidraw_interface_number, HidDeviceInfo, HidDeviceTransport};
use crate::transport::LightingError;
#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};

/// Default Linux sysfs root for `hidraw` class devices.
pub const DEFAULT_SYSFS_HIDRAW_ROOT: &str = "/sys/class/hidraw";
/// Default Linux device node directory for `hidraw*` nodes.
pub const DEFAULT_DEV_ROOT: &str = "/dev";

/// Maximum HID feature report payload length representable by Linux 14-bit `_IOC_SIZEBITS`.
pub const HIDRAW_MAX_FEATURE_REPORT_LEN: usize = 0x3FFF;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MAX_IOCTL_EINTR_RETRIES: usize = 8;

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;
const IOC_RDWR: u32 = IOC_WRITE | IOC_READ;
const HIDRAW_IOC_MAGIC: u32 = b'H' as u32;
#[cfg(target_os = "linux")]
const HIDRAW_NR_GRDESCSIZE: u32 = 0x01;
#[cfg(target_os = "linux")]
const HIDRAW_NR_GRDESC: u32 = 0x02;
#[cfg(target_os = "linux")]
const HIDRAW_NR_GRAWINFO: u32 = 0x03;
const HIDRAW_NR_SFEATURE: u32 = 0x06;
const HIDRAW_NR_GFEATURE: u32 = 0x07;

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct HidrawDevinfo {
    bustype: u32,
    vendor: i16,
    product: i16,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct HidrawReportDescriptor {
    size: u32,
    value: [u8; 4096],
}

#[cfg(target_os = "linux")]
const HIDIOCGRDESCSIZE: u32 = (IOC_READ << 30)
    | ((std::mem::size_of::<i32>() as u32) << 16)
    | (HIDRAW_IOC_MAGIC << 8)
    | HIDRAW_NR_GRDESCSIZE;

#[cfg(target_os = "linux")]
const HIDIOCGRDESC: u32 = (IOC_READ << 30)
    | ((std::mem::size_of::<HidrawReportDescriptor>() as u32) << 16)
    | (HIDRAW_IOC_MAGIC << 8)
    | HIDRAW_NR_GRDESC;

#[cfg(target_os = "linux")]
const HIDIOCGRAWINFO: u32 = (IOC_READ << 30)
    | ((std::mem::size_of::<HidrawDevinfo>() as u32) << 16)
    | (HIDRAW_IOC_MAGIC << 8)
    | HIDRAW_NR_GRAWINFO;

/// Returns the safe inter-packet pause required after sending an ITE HID feature report
/// (clean-room `HIDManager.WriteFeature` timing: 100 ms for `0x14` flash save, 20 ms for
/// effect/palette/power commands `0x08`/`0x14`/`0x1A`, 1 ms for frame rows and read queries).
#[cfg_attr(
    not(any(target_os = "linux", target_os = "windows", test)),
    allow(dead_code)
)]
pub(crate) fn hidraw_post_feature_delay(report: &[u8]) -> std::time::Duration {
    if report.first() == Some(&0x14) && report.get(7) == Some(&0x01) {
        std::time::Duration::from_millis(100)
    } else if matches!(report.first(), Some(0x08 | 0x14 | 0x1A)) {
        std::time::Duration::from_millis(20)
    } else {
        std::time::Duration::from_millis(1)
    }
}

/// Computes Linux `HIDIOCSFEATURE(len)` (`_IOC(_IOC_WRITE|_IOC_READ, 'H', 0x06, len)`).
pub const fn hidiocsfeature_request(len: usize) -> Option<u32> {
    if len == 0 || len > HIDRAW_MAX_FEATURE_REPORT_LEN {
        return None;
    }
    Some((IOC_RDWR << 30) | ((len as u32) << 16) | (HIDRAW_IOC_MAGIC << 8) | HIDRAW_NR_SFEATURE)
}

/// Computes Linux `HIDIOCGFEATURE(len)` (`_IOC(_IOC_WRITE|_IOC_READ, 'H', 0x07, len)`).
pub const fn hidiocgfeature_request(len: usize) -> Option<u32> {
    if len == 0 || len > HIDRAW_MAX_FEATURE_REPORT_LEN {
        return None;
    }
    Some((IOC_RDWR << 30) | ((len as u32) << 16) | (HIDRAW_IOC_MAGIC << 8) | HIDRAW_NR_GFEATURE)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn validate_hidiocsfeature_result(ret: i32, total_len: usize) -> Result<(), LightingError> {
    if ret < 0 {
        return Err(LightingError::Io(std::io::Error::last_os_error()));
    }
    if (ret as usize) < total_len {
        return Err(LightingError::Io(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            format!("HIDIOCSFEATURE short write: wrote {ret} of {total_len} total report bytes"),
        )));
    }
    Ok(())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn validate_hidiocgfeature_result(ret: i32, total_len: usize) -> Result<usize, LightingError> {
    if ret < 0 {
        return Err(LightingError::Io(std::io::Error::last_os_error()));
    }
    let received = ret as usize;
    if received <= 1 {
        return Err(LightingError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "empty HID feature report",
        )));
    }
    if received < total_len {
        return Err(LightingError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!(
                "HIDIOCGFEATURE short read: received {received} of {total_len} total report bytes"
            ),
        )));
    }
    Ok(received.min(total_len))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn write_hidraw_output_report<W: std::io::Write>(
    writer: &mut W,
    slice: &[u8],
    expected_len: usize,
) -> Result<(), LightingError> {
    let required_len = expected_len.max(slice.len());
    let mut attempt = 0usize;
    loop {
        match writer.write(slice) {
            Ok(written) => {
                if written < required_len {
                    return Err(LightingError::Io(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        format!(
                            "hidraw output report short write: wrote {written} of {required_len} bytes"
                        ),
                    )));
                }
                return Ok(());
            }
            Err(err) => {
                let is_would_block = err.kind() == std::io::ErrorKind::WouldBlock || {
                    #[cfg(unix)]
                    {
                        err.raw_os_error() == Some(libc::EAGAIN)
                    }
                    #[cfg(not(unix))]
                    {
                        false
                    }
                };
                let is_retryable =
                    err.kind() == std::io::ErrorKind::Interrupted || is_would_block || {
                        #[cfg(unix)]
                        {
                            err.raw_os_error() == Some(libc::EINTR)
                        }
                        #[cfg(not(unix))]
                        {
                            false
                        }
                    };
                if is_retryable && attempt < MAX_IOCTL_EINTR_RETRIES {
                    attempt += 1;
                    if is_would_block {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    continue;
                }
                return Err(LightingError::Io(err));
            }
        }
    }
}

/// Parses `(vendor_id, product_id)` from a Linux HID sysfs `device/uevent` file.
///
/// Expects a line of the form `HID_ID=BBBB:VVVVVVVV:PPPPPPPP` (hexadecimal bus, VID, PID).
pub fn parse_hid_id_from_uevent(uevent: &str) -> Option<(u16, u16)> {
    for line in uevent.lines() {
        let trimmed = line.trim();
        let Some(value) = trimmed.strip_prefix("HID_ID=") else {
            continue;
        };
        let mut parts = value.split(':');
        let bus_hex = parts.next()?;
        let vid_hex = parts.next()?;
        let pid_hex = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let _bus = u32::from_str_radix(bus_hex, 16).ok()?;
        let vid = u32::from_str_radix(vid_hex, 16).ok()?;
        let pid = u32::from_str_radix(pid_hex, 16).ok()?;
        let vid_u16 = u16::try_from(vid).ok()?;
        let pid_u16 = u16::try_from(pid).ok()?;
        return Some((vid_u16, pid_u16));
    }
    None
}

/// Parses ALL Global `Usage Page` items across all collections in a raw USB HID report descriptor.
///
/// Follows USB HID 1.11 item encoding: Global `Usage Page` has prefix `0x05` (1-byte),
/// `0x06` (2-byte little-endian), or `0x07` (4-byte little-endian).
pub fn parse_hid_report_descriptor_usage_pages(descriptor: &[u8]) -> Vec<u16> {
    let mut pages = Vec::new();
    let mut idx = 0usize;
    while idx < descriptor.len() {
        let prefix = descriptor[idx];
        if prefix == 0xFE {
            // Long item: 0xFE, bDataSize, bLongItemTag, data[bDataSize]
            let Some(&raw_len) = descriptor.get(idx + 1) else {
                break;
            };
            let data_len = usize::from(raw_len);
            let Some(next) = idx.checked_add(3).and_then(|v| v.checked_add(data_len)) else {
                break;
            };
            if next > descriptor.len() {
                break;
            }
            idx = next;
            continue;
        }

        let size_code = prefix & 0x03;
        let data_len = if size_code == 3 {
            4usize
        } else {
            usize::from(size_code)
        };
        let Some(next_idx) = idx.checked_add(1).and_then(|v| v.checked_add(data_len)) else {
            break;
        };
        if next_idx > descriptor.len() {
            break;
        }

        // Global item (bType = 1 => bits 3..2 == 0b01) with Usage Page tag (bTag = 0)
        if (prefix & 0xFC) == 0x04 {
            let parsed = match data_len {
                1 => Some(u16::from(descriptor[idx + 1])),
                2 => Some(u16::from_le_bytes([
                    descriptor[idx + 1],
                    descriptor[idx + 2],
                ])),
                4 => {
                    let raw = u32::from_le_bytes([
                        descriptor[idx + 1],
                        descriptor[idx + 2],
                        descriptor[idx + 3],
                        descriptor[idx + 4],
                    ]);
                    u16::try_from(raw).ok()
                }
                _ => None,
            };
            if let Some(page) = parsed {
                if !pages.contains(&page) {
                    pages.push(page);
                }
            }
        }

        idx = next_idx;
    }
    pages
}

fn select_best_usage_page(pages: &[u16]) -> Option<u16> {
    let best_vendor = pages
        .iter()
        .copied()
        .filter(|&p| crate::hid_transport::usage_page_priority(p) > 0)
        .max_by_key(|&p| crate::hid_transport::usage_page_priority(p));
    best_vendor.or_else(|| pages.first().copied())
}

/// Parses the best lighting `Usage Page` across all collections in a raw USB HID report descriptor.
///
/// Prefers valid vendor lighting usage pages ranked by `0xFF03 > 0xFF12 > 0xFF02 > other >= 0xFF00`
/// (excluding `0xFF89`), falling back to the first parsed usage page when no vendor lighting
/// collection is present.
pub fn parse_hid_report_descriptor_usage_page(descriptor: &[u8]) -> Option<u16> {
    let pages = parse_hid_report_descriptor_usage_pages(descriptor);
    select_best_usage_page(&pages)
}

pub(crate) const MAX_SYSFS_DESCRIPTOR_BYTES: usize = 4096;
pub(crate) const MAX_SYSFS_UEVENT_BYTES: usize = 4096;
pub(crate) const MAX_SYSFS_SHORT_ATTR_BYTES: usize = 64;

/// Reads a sysfs attribute file safely with `O_NOFOLLOW | O_CLOEXEC`, regular-file verification,
/// `/sys/` containment verification for the default sysfs root, and a strict byte limit.
pub(crate) fn read_sysfs_attr_bounded(
    path: &Path,
    sysfs_root: &Path,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_CLOEXEC hidraw descriptor read
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .ok()?
    };
    #[cfg(not(unix))]
    #[allow(clippy::disallowed_methods)] // non-Unix fallback for bounded sysfs/fixture read
    let file = fs::File::open(path).ok()?;

    if !file.metadata().ok()?.is_file() {
        return None;
    }

    #[cfg(target_os = "linux")]
    if sysfs_root == Path::new(DEFAULT_SYSFS_HIDRAW_ROOT) {
        use std::os::unix::io::AsRawFd;
        let fd_link = format!("/proc/self/fd/{}", file.as_raw_fd());
        let resolved = fs::read_link(fd_link).ok()?;
        if !resolved.starts_with("/sys/") {
            return None;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = sysfs_root;

    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf).ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

pub(crate) fn read_sysfs_attr_string_bounded(
    path: &Path,
    sysfs_root: &Path,
    max_bytes: usize,
) -> Option<String> {
    String::from_utf8(read_sysfs_attr_bounded(path, sysfs_root, max_bytes)?).ok()
}

/// Reads and parses ALL HID report descriptor usage pages from sysfs
/// (`{sysfs_hidraw_root}/{hidraw_name}/device/report_descriptor`).
///
/// Returns `None` if reading `report_descriptor` fails (never falling back to an assumed match).
pub fn read_sysfs_hidraw_usage_pages(
    sysfs_hidraw_root: &Path,
    hidraw_name: &str,
) -> Option<Vec<u16>> {
    if !is_valid_hidraw_name(hidraw_name) {
        return None;
    }
    let desc_path = sysfs_hidraw_root
        .join(hidraw_name)
        .join("device")
        .join("report_descriptor");
    let bytes = read_sysfs_attr_bounded(&desc_path, sysfs_hidraw_root, MAX_SYSFS_DESCRIPTOR_BYTES)?;
    Some(parse_hid_report_descriptor_usage_pages(&bytes))
}

/// Reads and parses the best HID report descriptor usage page from sysfs
/// (`{sysfs_hidraw_root}/{hidraw_name}/device/report_descriptor`).
pub fn read_sysfs_hidraw_usage_page(sysfs_hidraw_root: &Path, hidraw_name: &str) -> Option<u16> {
    let pages = read_sysfs_hidraw_usage_pages(sysfs_hidraw_root, hidraw_name)?;
    select_best_usage_page(&pages)
}

/// Reads the USB `bcdDevice` hardware revision from sysfs for a Linux `hidraw` device.
///
/// Checks `{root}/{hidraw}/device/../../bcdDevice` (standard USB device parent above the
/// USB interface and HID child), with fallbacks to `device/../bcdDevice` and `device/bcdDevice`.
pub fn read_sysfs_hidraw_version_number(
    sysfs_hidraw_root: &Path,
    hidraw_name: &str,
) -> Option<u16> {
    if !is_valid_hidraw_name(hidraw_name) {
        return None;
    }
    let device_dir = sysfs_hidraw_root.join(hidraw_name).join("device");
    let candidates = [
        device_dir.join("..").join("..").join("bcdDevice"),
        device_dir.join("..").join("bcdDevice"),
        device_dir.join("bcdDevice"),
    ];
    for path in candidates {
        if let Some(raw) =
            read_sysfs_attr_string_bounded(&path, sysfs_hidraw_root, MAX_SYSFS_SHORT_ATTR_BYTES)
        {
            if let Ok(ver) = u16::from_str_radix(raw.trim(), 16) {
                return Some(ver);
            }
        }
    }
    None
}

pub(crate) fn is_valid_hidraw_name(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix("hidraw") else {
        return false;
    };
    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
}

fn hidraw_numeric_index(name: &str) -> u32 {
    name.strip_prefix("hidraw")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(u32::MAX)
}

#[cfg(target_os = "linux")]
type KnownHidIdentityMap = BTreeMap<String, (u16, u16, Option<u16>)>;

/// Real Linux `/dev/hidraw*` implementation of [`HidDeviceTransport`].
#[derive(Debug, Clone)]
pub struct HidrawDeviceTransport {
    sysfs_hidraw_root: PathBuf,
    dev_root: PathBuf,
    #[cfg(target_os = "linux")]
    open_files: HandleSlotCache<fs::File>,
    #[cfg(target_os = "linux")]
    known_ids: Arc<Mutex<KnownHidIdentityMap>>,
    #[cfg(target_os = "linux")]
    enumerate_lock: Arc<Mutex<()>>,
}

impl Default for HidrawDeviceTransport {
    fn default() -> Self {
        Self {
            sysfs_hidraw_root: PathBuf::from(DEFAULT_SYSFS_HIDRAW_ROOT),
            dev_root: PathBuf::from(DEFAULT_DEV_ROOT),
            #[cfg(target_os = "linux")]
            open_files: HandleSlotCache::default(),
            #[cfg(target_os = "linux")]
            known_ids: Arc::new(Mutex::new(BTreeMap::new())),
            #[cfg(target_os = "linux")]
            enumerate_lock: Arc::new(Mutex::new(())),
        }
    }
}

impl HidrawDeviceTransport {
    /// Creates a transport bound to Linux `/sys/class/hidraw` and `/dev`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a transport with a custom sysfs `hidraw` root (for deterministic tests).
    pub fn with_sysfs_root(sysfs_hidraw_root: impl Into<PathBuf>) -> Self {
        Self {
            sysfs_hidraw_root: sysfs_hidraw_root.into(),
            dev_root: PathBuf::from(DEFAULT_DEV_ROOT),
            #[cfg(target_os = "linux")]
            open_files: HandleSlotCache::default(),
            #[cfg(target_os = "linux")]
            known_ids: Arc::new(Mutex::new(BTreeMap::new())),
            #[cfg(target_os = "linux")]
            enumerate_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Creates a transport with custom sysfs `hidraw` and `/dev` roots.
    pub fn with_roots(sysfs_hidraw_root: impl Into<PathBuf>, dev_root: impl Into<PathBuf>) -> Self {
        Self {
            sysfs_hidraw_root: sysfs_hidraw_root.into(),
            dev_root: dev_root.into(),
            #[cfg(target_os = "linux")]
            open_files: HandleSlotCache::default(),
            #[cfg(target_os = "linux")]
            known_ids: Arc::new(Mutex::new(BTreeMap::new())),
            #[cfg(target_os = "linux")]
            enumerate_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn sysfs_hidraw_root(&self) -> &Path {
        &self.sysfs_hidraw_root
    }

    pub fn dev_root(&self) -> &Path {
        &self.dev_root
    }

    fn hidraw_name_from_path<'a>(&self, path: &'a str) -> Option<&'a str> {
        let p = Path::new(path);
        if let Ok(rel) = p.strip_prefix(&self.dev_root) {
            if let Some(name) = rel.to_str() {
                if is_valid_hidraw_name(name) {
                    return Some(name);
                }
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    fn open_hidraw_file(&self, path: &str) -> Result<fs::File, LightingError> {
        use std::fs::OpenOptions;
        use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
        use std::os::unix::io::AsRawFd;

        let name = self.hidraw_name_from_path(path).ok_or_else(|| {
            LightingError::InvalidConfig(format!("Invalid hidraw device path: {path}"))
        })?;
        let target = self.dev_root.join(name);

        if let Ok(pre_meta) = fs::symlink_metadata(&target) {
            if !pre_meta.file_type().is_char_device() {
                return Err(LightingError::InvalidConfig(format!(
                    "Refusing ioctl on non-character device: {}",
                    target.display()
                )));
            }
        }

        let expected_id = self
            .known_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .copied();
        let Some((expected_vid, expected_pid, expected_usage_page)) = expected_id else {
            return Err(LightingError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("HID device path not enumerated: {path}"),
            )));
        };

        let mut opts = OpenOptions::new();
        opts.read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        // RATIONALE: Opens enumerated `/dev/hidraw*` char device with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`.
        #[allow(clippy::disallowed_methods)]
        let file = opts.open(&target).map_err(LightingError::Io)?;
        let meta = file.metadata().map_err(LightingError::Io)?;
        if !meta.file_type().is_char_device() {
            return Err(LightingError::InvalidConfig(format!(
                "Refusing ioctl on non-character device: {}",
                target.display()
            )));
        }
        // Verify VID/PID via HIDIOCGRAWINFO immediately after open to prevent hot-swap confusion.
        let mut attempt = 0usize;
        let info = loop {
            let mut info = HidrawDevinfo::default();
            // SAFETY: `file` is a validated `/dev/hidraw*` character device descriptor and
            // `HIDIOCGRAWINFO` writes a `HidrawDevinfo` struct into `info`.
            let ret = unsafe {
                libc::ioctl(
                    file.as_raw_fd(),
                    HIDIOCGRAWINFO as libc::Ioctl,
                    &mut info as *mut HidrawDevinfo,
                )
            };
            if ret >= 0 {
                break info;
            }
            let err = std::io::Error::last_os_error();
            let is_would_block = err.kind() == std::io::ErrorKind::WouldBlock
                || err.raw_os_error() == Some(libc::EAGAIN);
            if (err.kind() == std::io::ErrorKind::Interrupted
                || err.raw_os_error() == Some(libc::EINTR)
                || is_would_block)
                && attempt < MAX_IOCTL_EINTR_RETRIES
            {
                attempt += 1;
                if is_would_block {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                continue;
            }
            return Err(LightingError::Io(err));
        };
        let actual_vid = info.vendor as u16;
        let actual_pid = info.product as u16;
        if actual_vid != expected_vid || actual_pid != expected_pid {
            return Err(LightingError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "HID device mismatch on {path}: expected {expected_vid:04X}:{expected_pid:04X}, got {actual_vid:04X}:{actual_pid:04X}"
                ),
            )));
        }
        if let Some(exp_up) = expected_usage_page {
            let mut desc_size: i32 = 0;
            let mut sz_attempt = 0usize;
            loop {
                // SAFETY: `file` is a validated `/dev/hidraw*` character device descriptor.
                let ret = unsafe {
                    libc::ioctl(
                        file.as_raw_fd(),
                        HIDIOCGRDESCSIZE as libc::Ioctl,
                        &mut desc_size as *mut i32,
                    )
                };
                if ret >= 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                let is_would_block = err.kind() == std::io::ErrorKind::WouldBlock
                    || err.raw_os_error() == Some(libc::EAGAIN);
                if (err.kind() == std::io::ErrorKind::Interrupted
                    || err.raw_os_error() == Some(libc::EINTR)
                    || is_would_block)
                    && sz_attempt < MAX_IOCTL_EINTR_RETRIES
                {
                    sz_attempt += 1;
                    if is_would_block {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    continue;
                }
                return Err(LightingError::Io(err));
            }
            if desc_size <= 0 || (desc_size as usize) > 4096 {
                return Err(LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("HID report descriptor size out of range on {path}: {desc_size}"),
                )));
            }
            let mut rdesc = HidrawReportDescriptor {
                size: desc_size as u32,
                value: [0u8; 4096],
            };
            let mut rd_attempt = 0usize;
            loop {
                // SAFETY: `file` is a validated `/dev/hidraw*` char device and `rdesc.size <= 4096`.
                let ret = unsafe {
                    libc::ioctl(
                        file.as_raw_fd(),
                        HIDIOCGRDESC as libc::Ioctl,
                        &mut rdesc as *mut HidrawReportDescriptor,
                    )
                };
                if ret >= 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                let is_would_block = err.kind() == std::io::ErrorKind::WouldBlock
                    || err.raw_os_error() == Some(libc::EAGAIN);
                if (err.kind() == std::io::ErrorKind::Interrupted
                    || err.raw_os_error() == Some(libc::EINTR)
                    || is_would_block)
                    && rd_attempt < MAX_IOCTL_EINTR_RETRIES
                {
                    rd_attempt += 1;
                    if is_would_block {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    continue;
                }
                return Err(LightingError::Io(err));
            }
            let len = (rdesc.size as usize).min(4096);
            let actual_up = parse_hid_report_descriptor_usage_page(&rdesc.value[..len]);
            if actual_up != Some(exp_up) {
                return Err(LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "HID usage page mismatch on {path}: expected 0x{exp_up:04X}, got {actual_up:?}"
                    ),
                )));
            }
        }
        Ok(file)
    }

    #[cfg(target_os = "linux")]
    fn with_hidraw_file<T, F>(&self, path: &str, op: F) -> Result<T, LightingError>
    where
        F: FnMut(&mut fs::File) -> Result<T, LightingError>,
    {
        let name = self.hidraw_name_from_path(path).ok_or_else(|| {
            LightingError::InvalidConfig(format!("Invalid hidraw device path: {path}"))
        })?;
        // Evict stale handle on any I/O failure and let `UniwillHidTransport` perform the single
        // top-level retry (prevents 2x2 double-retry amplification across layers).
        self.open_files
            .with_handle(name, || self.open_hidraw_file(path), op)
    }
}

impl HidDeviceTransport for HidrawDeviceTransport {
    fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
        // Serialize concurrent enumerations so a stale sysfs snapshot never overwrites newer `known_ids`.
        #[cfg(target_os = "linux")]
        let _enum_guard = self
            .enumerate_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Evict cached FDs on re-enumeration so stale pre-suspend/hot-swap handles are never reused.
        #[cfg(target_os = "linux")]
        {
            self.open_files.clear();
        }
        let entries = match fs::read_dir(&self.sysfs_hidraw_root) {
            Ok(iter) => iter,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(target_os = "linux")]
                {
                    self.known_ids
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                    self.open_files.clear();
                }
                return Ok(Vec::new());
            }
            Err(err) => return Err(LightingError::Io(err)),
        };

        let mut hidraw_names: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if is_valid_hidraw_name(name) {
                    hidraw_names.push(name.to_string());
                }
            }
        }
        hidraw_names.sort_by(|a, b| {
            hidraw_numeric_index(a)
                .cmp(&hidraw_numeric_index(b))
                .then_with(|| a.cmp(b))
        });

        let mut devices = Vec::new();
        #[cfg(target_os = "linux")]
        let mut discovered_ids = BTreeMap::new();
        for name in hidraw_names {
            let uevent_path = self.sysfs_hidraw_root.join(&name).join("device/uevent");
            let Some(uevent) = read_sysfs_attr_string_bounded(
                &uevent_path,
                &self.sysfs_hidraw_root,
                MAX_SYSFS_UEVENT_BYTES,
            ) else {
                continue;
            };
            let Some((vendor_id, product_id)) = parse_hid_id_from_uevent(&uevent) else {
                continue;
            };
            let dev_path = self.dev_root.join(&name).to_string_lossy().into_owned();
            #[cfg(target_os = "linux")]
            {
                let usage_page = self.device_usage_page(&dev_path);
                discovered_ids.insert(name, (vendor_id, product_id, usage_page));
            }
            devices.push(HidDeviceInfo {
                vendor_id,
                product_id,
                path: dev_path,
            });
        }
        #[cfg(target_os = "linux")]
        {
            *self.known_ids.lock().unwrap_or_else(|e| e.into_inner()) = discovered_ids;
            // Re-evict any handle opened concurrently against stale pre-enumeration `known_ids`.
            self.open_files.clear();
        }
        Ok(devices)
    }

    #[cfg(target_os = "linux")]
    fn send_feature_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        use std::os::unix::io::AsRawFd;

        if report.is_empty() {
            return Err(LightingError::InvalidConfig(
                "Invalid HID feature report length: 0".to_string(),
            ));
        }
        // Linux `hidraw` `HIDIOCSFEATURE` always treats `buf[0]` as the HID Report ID.
        // Uniwill/ITE controllers (`048D:600B`, `048D:7001`, `048D:7000`) use unnumbered
        // feature reports (Report ID `0x00`, `wValue = 0x0300`), so prepend `0x00`.
        let total_len = report.len().checked_add(1).ok_or_else(|| {
            LightingError::InvalidConfig(format!(
                "Invalid HID feature report length: {}",
                report.len()
            ))
        })?;
        let req = hidiocsfeature_request(total_len).ok_or_else(|| {
            LightingError::InvalidConfig(format!(
                "Invalid HID feature report length: {}",
                report.len()
            ))
        })?;
        let mut stack_buf = [0u8; 65];
        let mut heap_buf = if total_len > stack_buf.len() {
            vec![0u8; total_len]
        } else {
            Vec::new()
        };
        self.with_hidraw_file(path, |file| {
            let mut attempt = 0usize;
            loop {
                // Re-initialize from `report` before each attempt because `HIDIOCSFEATURE`
                // uses `_IOC_RDWR` and the kernel may mutate the buffer on a failed attempt.
                let ptr = if total_len > stack_buf.len() {
                    heap_buf[0] = 0x00;
                    heap_buf[1..total_len].copy_from_slice(report);
                    heap_buf.as_mut_ptr()
                } else {
                    stack_buf[0] = 0x00;
                    stack_buf[1..total_len].copy_from_slice(report);
                    stack_buf.as_mut_ptr()
                };
                // SAFETY: `file` is a validated `/dev/hidraw*` character device descriptor,
                // `req` is `HIDIOCSFEATURE(total_len)`, and `ptr` points to `total_len` valid bytes.
                let ret = unsafe { libc::ioctl(file.as_raw_fd(), req as libc::Ioctl, ptr) };
                if ret >= 0 {
                    validate_hidiocsfeature_result(ret, total_len)?;
                    break;
                }
                let err = std::io::Error::last_os_error();
                let is_would_block = err.kind() == std::io::ErrorKind::WouldBlock
                    || err.raw_os_error() == Some(libc::EAGAIN);
                if (err.kind() == std::io::ErrorKind::Interrupted
                    || err.raw_os_error() == Some(libc::EINTR)
                    || is_would_block)
                    && attempt < MAX_IOCTL_EINTR_RETRIES
                {
                    attempt += 1;
                    if is_would_block {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    continue;
                }
                return Err(LightingError::Io(err));
            }
            std::thread::sleep(hidraw_post_feature_delay(report));
            Ok(())
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn send_feature_report(&self, _path: &str, _report: &[u8]) -> Result<(), LightingError> {
        Err(LightingError::Unavailable)
    }

    #[cfg(target_os = "linux")]
    fn send_output_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        if report.is_empty() || report.len() > 64 {
            return Err(LightingError::InvalidConfig(format!(
                "Invalid HID output report length: {}",
                report.len()
            )));
        }
        // Linux `hidraw` `write()` treats `buf[0]` as the HID Report ID (`0x00` for unnumbered
        // ITE 8291r3 64-byte per-key row output reports).
        let mut buf = [0u8; 65];
        buf[0] = 0x00;
        buf[1..=report.len()].copy_from_slice(report);
        let slice = &buf[..=report.len()];
        self.with_hidraw_file(path, |file| {
            write_hidraw_output_report(file, slice, slice.len())
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn send_output_report(&self, _path: &str, _report: &[u8]) -> Result<(), LightingError> {
        Err(LightingError::Unavailable)
    }

    #[cfg(target_os = "linux")]
    fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
        use std::os::unix::io::AsRawFd;

        if len == 0 {
            return Err(LightingError::InvalidConfig(
                "Invalid HID feature report length: 0".to_string(),
            ));
        }
        // Linux `usbhid_get_raw_report()` expects `buf[0]` to hold the Report ID (`0x00` for
        // unnumbered reports), increments `buf++` / decrements `count--`, transfers `len` payload
        // bytes into `buf[1..]`, and returns `payload_len + 1`.
        let total_len = len.checked_add(1).ok_or_else(|| {
            LightingError::InvalidConfig(format!("Invalid HID feature report length: {len}"))
        })?;
        let req = hidiocgfeature_request(total_len).ok_or_else(|| {
            LightingError::InvalidConfig(format!("Invalid HID feature report length: {len}"))
        })?;
        self.with_hidraw_file(path, |file| {
            let mut stack_buf = [0u8; 65];
            let mut heap_buf = if total_len > stack_buf.len() {
                vec![0u8; total_len]
            } else {
                Vec::new()
            };
            let buf: &mut [u8] = if total_len <= stack_buf.len() {
                &mut stack_buf[..total_len]
            } else {
                &mut heap_buf[..total_len]
            };
            let mut attempt = 0usize;
            let ret = loop {
                buf.fill(0);
                buf[0] = 0x00;
                // SAFETY: `file` is a validated `/dev/hidraw*` character device descriptor,
                // `req` is `HIDIOCGFEATURE(total_len)`, and `buf` is a valid mutable byte buffer
                // of `total_len` bytes.
                let ret =
                    unsafe { libc::ioctl(file.as_raw_fd(), req as libc::Ioctl, buf.as_mut_ptr()) };
                if ret >= 0 {
                    break ret;
                }
                let err = std::io::Error::last_os_error();
                let is_would_block = err.kind() == std::io::ErrorKind::WouldBlock
                    || err.raw_os_error() == Some(libc::EAGAIN);
                if (err.kind() == std::io::ErrorKind::Interrupted
                    || err.raw_os_error() == Some(libc::EINTR)
                    || is_would_block)
                    && attempt < MAX_IOCTL_EINTR_RETRIES
                {
                    attempt += 1;
                    if is_would_block {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    continue;
                }
                return Err(LightingError::Io(err));
            };
            let received = validate_hidiocgfeature_result(ret, total_len)?;
            if total_len <= stack_buf.len() {
                Ok(stack_buf[1..received].to_vec())
            } else {
                heap_buf.copy_within(1..received, 0);
                heap_buf.truncate(received - 1);
                Ok(heap_buf)
            }
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn get_feature_report(&self, _path: &str, _len: usize) -> Result<Vec<u8>, LightingError> {
        Err(LightingError::Unavailable)
    }

    fn device_usage_page(&self, path: &str) -> Option<u16> {
        let name = self.hidraw_name_from_path(path)?;
        read_sysfs_hidraw_usage_page(&self.sysfs_hidraw_root, name)
    }

    fn device_version_number(&self, path: &str) -> Option<u16> {
        let name = self.hidraw_name_from_path(path)?;
        read_sysfs_hidraw_version_number(&self.sysfs_hidraw_root, name)
    }

    fn device_interface_number(&self, path: &str) -> Option<i32> {
        let name = self.hidraw_name_from_path(path)?;
        read_sysfs_hidraw_interface_number(&self.sysfs_hidraw_root, name)
    }

    fn uses_host_sysfs(&self) -> bool {
        self.sysfs_hidraw_root == Path::new(DEFAULT_SYSFS_HIDRAW_ROOT)
    }

    fn requires_explicit_interface_metadata(&self) -> bool {
        true
    }

    #[cfg(target_os = "linux")]
    fn release_handle(&self, path: &str) {
        if let Some(name) = self.hidraw_name_from_path(path) {
            self.open_files.close(name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_hidiocsfeature_result_checks_short_writes() {
        let total_len = 8;

        match validate_hidiocsfeature_result(0, total_len) {
            Err(LightingError::Io(err)) => assert_eq!(err.kind(), std::io::ErrorKind::WriteZero),
            other => panic!("expected WriteZero for ret == 0, got {other:?}"),
        }

        match validate_hidiocsfeature_result(4, total_len) {
            Err(LightingError::Io(err)) => assert_eq!(err.kind(), std::io::ErrorKind::WriteZero),
            other => panic!("expected WriteZero for 0 < ret < total_len, got {other:?}"),
        }

        assert!(validate_hidiocsfeature_result(total_len as i32, total_len).is_ok());
        assert!(validate_hidiocsfeature_result((total_len + 1) as i32, total_len).is_ok());
    }

    #[test]
    fn validate_hidiocgfeature_result_rejects_empty_and_truncated_reads() {
        let total_len = 9; // 1 Report ID byte + 8 payload bytes

        for short in [0, 1] {
            match validate_hidiocgfeature_result(short, total_len) {
                Err(LightingError::Io(err)) => {
                    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
                }
                other => panic!("expected UnexpectedEof for ret == {short}, got {other:?}"),
            }
        }

        for truncated in [2, 5, total_len as i32 - 1] {
            match validate_hidiocgfeature_result(truncated, total_len) {
                Err(LightingError::Io(err)) => {
                    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
                    assert!(err.to_string().contains("short read"));
                }
                other => panic!("expected UnexpectedEof for ret == {truncated}, got {other:?}"),
            }
        }

        assert_eq!(
            validate_hidiocgfeature_result(total_len as i32, total_len).unwrap(),
            total_len
        );
        assert_eq!(
            validate_hidiocgfeature_result((total_len + 1) as i32, total_len).unwrap(),
            total_len
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_sysfs_attr_bounded_rejects_symlinks_and_oversized_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();

        let target = base.join("target");
        fs::write(&target, "0001").unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_sysfs_attr_bounded(&link, base, MAX_SYSFS_SHORT_ATTR_BYTES).is_none());

        let big = base.join("big");
        fs::write(&big, vec![b'a'; MAX_SYSFS_SHORT_ATTR_BYTES + 1]).unwrap();
        assert!(read_sysfs_attr_bounded(&big, base, MAX_SYSFS_SHORT_ATTR_BYTES).is_none());

        assert_eq!(
            read_sysfs_attr_string_bounded(&target, base, MAX_SYSFS_SHORT_ATTR_BYTES).as_deref(),
            Some("0001")
        );
    }

    #[test]
    fn write_hidraw_output_report_retries_eintr_and_rejects_short_writes() {
        use std::io::Write;

        struct ScriptedWriter {
            outcomes: std::collections::VecDeque<std::io::Result<usize>>,
            calls: usize,
        }

        impl Write for ScriptedWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                self.calls += 1;
                self.outcomes
                    .pop_front()
                    .expect("unexpected extra write() call")
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let slice = [0u8; 65];
        let expected_len = slice.len();

        // 1. Retries EINTR up to MAX_IOCTL_EINTR_RETRIES times, then succeeds on written == slice.len().
        let mut outcomes = std::collections::VecDeque::new();
        for _ in 0..MAX_IOCTL_EINTR_RETRIES {
            outcomes.push_back(Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "EINTR",
            )));
        }
        outcomes.push_back(Ok(expected_len));
        let mut writer = ScriptedWriter { outcomes, calls: 0 };
        assert!(write_hidraw_output_report(&mut writer, &slice, expected_len).is_ok());
        assert_eq!(writer.calls, MAX_IOCTL_EINTR_RETRIES + 1);

        // 2. Exceeding MAX_IOCTL_EINTR_RETRIES fails with Interrupted.
        let mut outcomes = std::collections::VecDeque::new();
        for _ in 0..=MAX_IOCTL_EINTR_RETRIES {
            outcomes.push_back(Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "EINTR",
            )));
        }
        let mut writer = ScriptedWriter { outcomes, calls: 0 };
        match write_hidraw_output_report(&mut writer, &slice, expected_len) {
            Err(LightingError::Io(err)) => {
                assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
            }
            other => panic!("expected Interrupted error, got {other:?}"),
        }
        assert_eq!(writer.calls, MAX_IOCTL_EINTR_RETRIES + 1);

        // 3. Short write (including 1-byte short write at slice.len() - 1) fails closed with WriteZero
        // in a single write() call (never splits report or silently truncates the last byte).
        for short_len in [0usize, 32, expected_len - 1] {
            let mut writer = ScriptedWriter {
                outcomes: std::collections::VecDeque::from([Ok(short_len)]),
                calls: 0,
            };
            match write_hidraw_output_report(&mut writer, &slice, expected_len) {
                Err(LightingError::Io(err)) => {
                    assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
                }
                other => panic!("expected WriteZero for short_len={short_len}, got {other:?}"),
            }
            assert_eq!(
                writer.calls, 1,
                "short write must fail immediately without issuing a second fragmented write()"
            );
        }

        // 4. Passing a smaller expected_len still enforces written >= slice.len() (fail closed).
        let mut writer = ScriptedWriter {
            outcomes: std::collections::VecDeque::from([Ok(expected_len - 1)]),
            calls: 0,
        };
        match write_hidraw_output_report(&mut writer, &slice, expected_len - 1) {
            Err(LightingError::Io(err)) => {
                assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
            }
            other => panic!("expected WriteZero for 1-byte short write, got {other:?}"),
        }
        assert_eq!(writer.calls, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_hidraw_file_rejects_unenumerated_device_before_open_even_with_sysfs_uevent() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().expect("temp dir");
        let sysfs_root = tmp.path().join("sysfs");
        let dev_root = tmp.path().join("dev");
        let uevent_dir = sysfs_root.join("hidraw0").join("device");
        fs::create_dir_all(&uevent_dir).expect("create sysfs uevent dir");
        fs::create_dir_all(&dev_root).expect("create dev root");
        fs::write(uevent_dir.join("uevent"), "HID_ID=0003:0000048D:0000600B\n")
            .expect("write uevent");

        let transport = HidrawDeviceTransport::with_roots(&sysfs_root, &dev_root);
        let target_path = dev_root.join("hidraw0").to_string_lossy().into_owned();

        // Without enumerate_devices(), even though sysfs uevent is present, open_hidraw_file
        // must fail closed on known_ids with Io(NotFound) before attempting open().
        match transport.open_hidraw_file(&target_path) {
            Err(LightingError::Io(err)) => {
                assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
                assert!(
                    err.to_string().contains("not enumerated"),
                    "expected fail-closed known_ids error, got: {err}"
                );
            }
            other => panic!("expected Io(NotFound) for unenumerated hidraw0, got {other:?}"),
        }

        // Make dev_root inaccessible (0o000): if open() were reached (non-root), it would fail
        // with PermissionDenied rather than NotFound.
        if unsafe { libc::geteuid() } != 0 {
            fs::set_permissions(&dev_root, fs::Permissions::from_mode(0o000))
                .expect("chmod 000 dev_root");
            let res = transport.open_hidraw_file(&target_path);
            fs::set_permissions(&dev_root, fs::Permissions::from_mode(0o700))
                .expect("restore dev_root permissions");
            match res {
                Err(LightingError::Io(err)) => {
                    assert_eq!(
                        err.kind(),
                        std::io::ErrorKind::NotFound,
                        "expected NotFound before open(), not PermissionDenied: {err}"
                    );
                }
                other => panic!("expected Io(NotFound) before open(), got {other:?}"),
            }
        }

        // Regular (non-character) file at target still returns InvalidConfig.
        fs::write(dev_root.join("hidraw0"), b"regular").expect("write regular file");
        assert!(matches!(
            transport.open_hidraw_file(&target_path),
            Err(LightingError::InvalidConfig(_))
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn with_hidraw_file_validates_and_normalizes_cache_key_before_slot_lookup() {
        use std::os::unix::io::AsRawFd;

        // 1. Invalid paths must be rejected before touching open_files, preserving all 16 slots.
        let transport = HidrawDeviceTransport::new();
        for idx in 0..16 {
            let dummy = fs::File::open("/dev/null").expect("open /dev/null");
            transport
                .open_files
                .seed_handle(&format!("hidraw{idx}"), dummy);
        }
        let expected_keys = transport.open_files.keys();
        assert_eq!(expected_keys.len(), 16);

        for invalid in ["/dev/../etc/passwd", "/tmp/hidraw99", "/dev/hidrawabc"] {
            assert!(matches!(
                transport.with_hidraw_file(invalid, |_file| Ok(())),
                Err(LightingError::InvalidConfig(_))
            ));
        }
        assert_eq!(
            transport.open_files.keys(),
            expected_keys,
            "invalid paths must not evict or pollute handle cache slots"
        );

        // 2. Equivalent paths (/dev/hidraw0 and /dev//hidraw0) must share one normalized key.
        let norm_transport = HidrawDeviceTransport::new();
        let seeded = fs::File::open("/dev/null").expect("open /dev/null");
        let expected_fd = seeded.as_raw_fd();
        norm_transport.open_files.seed_handle("hidraw0", seeded);

        let fd_canonical = norm_transport
            .with_hidraw_file("/dev/hidraw0", |file| Ok(file.as_raw_fd()))
            .expect("canonical path must hit normalized slot");
        let fd_double_slash = norm_transport
            .with_hidraw_file("/dev//hidraw0", |file| Ok(file.as_raw_fd()))
            .expect("double-slash path must hit the same normalized slot");

        assert_eq!(fd_canonical, expected_fd);
        assert_eq!(fd_double_slash, expected_fd);
        assert_eq!(
            norm_transport.open_files.keys(),
            vec!["hidraw0".to_string()],
            "equivalent paths must share a single normalized cache key"
        );
    }

    #[test]
    fn hidraw_post_feature_delay_matches_oem_pacing() {
        use std::time::Duration;

        assert_eq!(
            hidraw_post_feature_delay(&[0x14, 0x02, 0x01, 255, 0, 0, 0, 0x01]),
            Duration::from_millis(100)
        );
        assert_eq!(
            hidraw_post_feature_delay(&[0x14, 0x02, 0x01, 255, 0, 0, 0, 0x00]),
            Duration::from_millis(20)
        );
        assert_eq!(
            hidraw_post_feature_delay(&[0x08, 0x22, 0x01, 0x01, 100, 0x01, 0, 0]),
            Duration::from_millis(20)
        );
        assert_eq!(
            hidraw_post_feature_delay(&[0x1A, 0x02, 0x01, 0x04, 0, 0, 0, 0x01]),
            Duration::from_millis(20)
        );
        for cmd in [0x16u8, 0x12, 0x26, 0x80, 0x88, 0xA2] {
            assert_eq!(
                hidraw_post_feature_delay(&[cmd, 0, 0, 0, 0, 0, 0, 0]),
                Duration::from_millis(1)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn release_handle_closes_and_evicts_cached_hidraw_fd() {
        let transport = HidrawDeviceTransport::new();
        transport.open_files.seed_handle(
            "hidraw0",
            fs::File::open("/dev/null").expect("open /dev/null"),
        );
        transport.open_files.seed_handle(
            "hidraw1",
            fs::File::open("/dev/null").expect("open /dev/null"),
        );

        transport.release_handle("/dev/hidraw0");
        assert_eq!(transport.open_files.keys(), vec!["hidraw1".to_string()]);

        // Invalid or non-matching paths must not evict unrelated handles.
        transport.release_handle("/dev/../etc/passwd");
        assert_eq!(transport.open_files.keys(), vec!["hidraw1".to_string()]);

        transport.release_handle("/dev//hidraw1");
        assert!(transport.open_files.keys().is_empty());
    }
}
