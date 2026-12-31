// SPDX-License-Identifier: GPL-3.0-or-later

//! Cross-platform USB HID lighting transport seam (`M14.6` / `M15.4`, `ADR-05` / `ADR-06`).
//!
//! Shared protocol layer backing Linux `/dev/hidraw*` and Windows `hidapi` / `HidD_SetFeature`
//! for ITE `048D:600B` (calibrated per-key RGB keyboard), ITE `048D:CE00` (4-zone `0xFF12` or
//! per-key rev `0.03`), and ITE `048D:7001`/`048D:7000` (front Lightbar + lid logo LED zone).

use crate::hidraw_linux::HidrawDeviceTransport;
#[cfg(not(windows))]
use crate::transport::SysfsLedTransport;
use crate::transport::{
    HwEffectReadback, HwEffectSpec, KeyboardCapabilities, LightbarCapabilities, LightingError,
    LightingTransport, RgbColor,
};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const ITE_VENDOR_ID: u16 = 0x048D;
pub const ITE_KEYBOARD_PRODUCT_ID: u16 = 0x600B;
pub const ITE_KEYBOARD_PRODUCT_ID_600C: u16 = 0x600C;
pub const ITE_KEYBOARD_PRODUCT_ID_CE00: u16 = 0xCE00;
pub const ITE_KEYBOARD_PRODUCT_IDS: [u16; 3] = [
    ITE_KEYBOARD_PRODUCT_ID,
    ITE_KEYBOARD_PRODUCT_ID_600C,
    ITE_KEYBOARD_PRODUCT_ID_CE00,
];
pub const ITE_LIGHTBAR_PRODUCT_ID_4ZONE: u16 = 0x7001;
pub const ITE_LIGHTBAR_PRODUCT_ID_5ZONE: u16 = 0x7000;
pub const ITE_LIGHTBAR_PRODUCT_IDS: [u16; 2] =
    [ITE_LIGHTBAR_PRODUCT_ID_4ZONE, ITE_LIGHTBAR_PRODUCT_ID_5ZONE];

/// Non-LED vendor collection on `048D:600B` `MI_00` that must NEVER be selected for lighting.
pub const ITE_USAGE_PAGE_EXCLUDED_FF89: u16 = 0xFF89;
/// Primary ITE per-key / lightbar lighting Usage Page (`0xFF03`, highest priority).
pub const ITE_USAGE_PAGE_PER_KEY: u16 = 0xFF03;
/// ITE 4-zone keyboard lighting Usage Page (`0xFF12`, second priority).
pub const ITE_USAGE_PAGE_4ZONE: u16 = 0xFF12;
/// Legacy ITE keyboard lighting Usage Page (`0xFF02`, third priority).
pub const ITE_USAGE_PAGE_LEGACY: u16 = 0xFF02;

/// Number of front chassis Lightbar zones on ITE `048D:7001`.
pub const LIGHTBAR_FRONT_ZONES: usize = 4;
/// Legacy zone index constant for the lid logo LED.
pub const LIGHTBAR_LID_LOGO_ZONE_ID: u8 = 5;
/// Maximum hardware brightness register value accepted by ITE `048D:600B` / `048D:CE00` / `048D:7000` (`0..=50`).
pub const ITE_KEYBOARD_MAX_HW_BRIGHTNESS: u8 = 50;
/// Number of per-key LED matrix rows on ITE `048D:600B` / `048D:CE00` rev `0.03` (ITE 8291r3).
pub const ITE_KEYBOARD_ROWS: usize = 6;
/// Number of per-key LED matrix columns per row on ITE `048D:600B` / `048D:CE00` rev `0.03`.
pub const ITE_KEYBOARD_COLS: usize = 21;
/// Payload length (excluding Report ID `0x00`) of an ITE 8291r3 per-key row output report.
pub const ITE_KEYBOARD_ROW_REPORT_LEN: usize = 64;
/// Uniwill EC register address controlling Lightbar AC power (`0x0748` `EC_ADDR_LIGHTBAR_AC_CTRL`).
pub const EC_LIGHTBAR_POWER_REG_PRIMARY: u16 = 0x0748;
pub const EC_LIGHTBAR_POWER_REG_SECONDARY: u16 = 0x0748;
/// Mandatory stop/reset delay for 4-zone ITE `048D:CE00` (`0xFF12`) after `0x08 0x05` + `0x08 0x01`
/// (`EC_04_LIGHTING_AND_HID.md` §3.1).
pub const ITE_CE00_STOP_RESET_DELAY: Duration = Duration::from_millis(30);
/// Mandatory static-mode repeat delay for ITE `048D:7000` `Base` (`0x22`) `0x08` apply
/// (`EC_04_LIGHTING_AND_HID.md` §3.1).
pub const ITE_7000_BASE_REPEAT_DELAY: Duration = Duration::from_millis(500);
/// Minimum recovery wait after `Stop FX` (`0x08 0x05`) on `048D:7001` FW `31.05` to avoid
/// USB WDT reset (`ENODEV`) during effect transitions.
pub const ITE_7001_STOP_FX_DELAY: Duration = Duration::from_millis(20);
/// Additional flash-commit delay after `0x14` with `save = 1` on `048D:7001` / `048D:600B`.
pub const ITE_7001_SAVE_DELAY: Duration = Duration::from_millis(100);
/// Mandatory pre-commit pause before any `save = 1` MCU Flash write on ITE `048D:600B` / `048D:7001`.
pub const ITE_FLASH_PRE_DELAY: Duration = Duration::from_millis(100);
/// Mandatory post-commit pause after any `save = 1` MCU Flash write to prevent USB `ENODEV` / Flash corruption.
pub const ITE_FLASH_POST_DELAY: Duration = Duration::from_millis(120);
/// Default `048D:7001` RGB power limit percentage (`10..=100`, `100` = uncapped).
pub const ITE_7001_DEFAULT_POWER_LIMIT_PERCENT: u8 = 39;
/// Minimum configurable `048D:7001` RGB power limit percentage.
pub const ITE_7001_MIN_POWER_LIMIT_PERCENT: u8 = 10;
/// Maximum configurable `048D:7001` RGB power limit percentage (`100` = uncapped).
pub const ITE_7001_MAX_POWER_LIMIT_PERCENT: u8 = 100;
/// Default safe `lb_level * avg(r + g + b)` power budget for ITE `048D:7001` (`bMaxPower = 100mA`).
///
/// `39 * 765 = 29_835`: keeps single-channel colors (`sum = 255`) at full `lb_level = 100`
/// (`25_500 <= 29_835`), while capping pure white (`[255, 255, 255]`, `sum = 765`) at `lb_level = 39`
/// (~`100/255`) to prevent USB brownout / disconnect loops on the ITE 8233 controller.
pub const ITE_7001_MAX_POWER_BUDGET: u32 = (ITE_7001_DEFAULT_POWER_LIMIT_PERCENT as u32) * 765;

/// Optional protocol delay hook invoked for inter-packet waits (e.g. `30 ms` on `048D:CE00`
/// and `500 ms` `Base` repeat on `048D:7000`), allowing deterministic fast testing.
pub type HidDelayHook = Arc<dyn Fn(Duration) + Send + Sync>;

/// Optional EC power-rail callback invoked when enabling/disabling Lightbar LED power
/// (`0x0748` `EC_ADDR_LIGHTBAR_AC_CTRL`) when integrated with `UwccBackend`.
pub type EcLightbarPowerHook = Arc<dyn Fn(bool) -> Result<(), LightingError> + Send + Sync>;

/// Optional EC persistence callback for lid logo LED (`0x07C5`, `0x0769..=0x076B`, `0x07AB`,
/// `0x078C`) paired with `048D:7001` HID Zone 3 commands.
pub type EcLidLogoHook = Arc<dyn Fn(bool, RgbColor, u8) -> Result<(), LightingError> + Send + Sync>;

/// Ranks a HID Usage Page for ITE lighting interface selection.
///
/// Priority order: `0xFF03 (4) > 0xFF12 (3) > 0xFF02 (2) > other >= 0xFF00 (1)`.
/// Explicitly excludes `0xFF89` (returns `0`) and all standard non-vendor pages `< 0xFF00`.
pub const fn usage_page_priority(usage_page: u16) -> u8 {
    match usage_page {
        ITE_USAGE_PAGE_PER_KEY => 4,
        ITE_USAGE_PAGE_4ZONE => 3,
        ITE_USAGE_PAGE_LEGACY => 2,
        ITE_USAGE_PAGE_EXCLUDED_FF89 => 0,
        up if up >= 0xFF00 => 1,
        _ => 0,
    }
}

/// Hardware effect codes verified on ITE `048D:7001` (FW `31.05`, `Lightbar4` Zones `0x21`/`0x22`/`0x23`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Ite7001Effect {
    Static = 0x01,
    Breathing = 0x02,
    Wave = 0x03,
    Clash = 0x04,
    Catchup = 0x05,
    Meteor = 0x06,
}

impl Ite7001Effect {
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0x01 => Some(Self::Static),
            0x02 => Some(Self::Breathing),
            0x03 => Some(Self::Wave),
            0x04 => Some(Self::Clash),
            0x05 => Some(Self::Catchup),
            0x06 => Some(Self::Meteor),
            _ => None,
        }
    }
}

/// Maps UI speed level (`0..=4`, slowest -> fastest) to OEM ITE inverted raw speed values
/// (`[10, 7, 5, 3, 1]` for keyboard/hinge/front, `[10, 7, 5, 2, 1]` for lid logo Zone 3).
pub const fn ite_speed_level_to_raw(level: u8, is_logo: bool) -> u8 {
    let clamped = if level > 4 { 4 } else { level };
    if is_logo {
        [10, 7, 5, 2, 1][clamped as usize]
    } else {
        [10, 7, 5, 3, 1][clamped as usize]
    }
}

fn validate_7001_zone_ctrl(zone_ctrl: u8) -> Result<(), LightingError> {
    if !matches!(zone_ctrl, 0x21..=0x23) {
        return Err(LightingError::InvalidConfig(format!(
            "Invalid 048D:7001 zone ctrl 0x{zone_ctrl:02X} (expected 0x21, 0x22, or 0x23)"
        )));
    }
    Ok(())
}

/// Validates and builds an 8-byte `0x08` effect payload for `048D:7001` (FW `31.05`).
///
/// Rejects `color_arg == 0` or `color_arg > 8` to prevent the firmware `ENODEV` USB WDT reset.
pub fn build_7001_effect_packet(
    zone_ctrl: u8,
    effect: Ite7001Effect,
    speed: u8,
    brightness: u8,
    color_arg: u8,
    dir: u8,
    save: bool,
) -> Result<[u8; 8], LightingError> {
    validate_7001_zone_ctrl(zone_ctrl)?;
    if !(1..=10).contains(&speed) {
        return Err(LightingError::InvalidConfig(format!(
            "Invalid 048D:7001 speed {speed} (expected 1..=10)"
        )));
    }
    if brightness > 100 {
        return Err(LightingError::InvalidConfig(format!(
            "Invalid 048D:7001 brightness {brightness} (expected 0..=100)"
        )));
    }
    if color_arg == 0 || color_arg > 8 {
        return Err(LightingError::InvalidConfig(format!(
            "Invalid 048D:7001 color_arg 0x{color_arg:02X} (must be 1..=8; 0x00 triggers ENODEV)"
        )));
    }
    if dir > 4 {
        return Err(LightingError::InvalidConfig(format!(
            "Invalid 048D:7001 direction {dir} (expected 0..=4)"
        )));
    }
    Ok([
        0x08,
        zone_ctrl,
        effect as u8,
        speed,
        brightness,
        color_arg,
        dir,
        u8::from(save),
    ])
}

/// Validates and builds a per-zone off (`eff = 0xFF`) `0x08` packet for `048D:7001`.
pub fn build_7001_zone_off_packet(zone_ctrl: u8, save: bool) -> Result<[u8; 8], LightingError> {
    validate_7001_zone_ctrl(zone_ctrl)?;
    Ok([
        0x08,
        zone_ctrl,
        0xFF,
        0x01,
        0x32,
        0x00,
        0x00,
        u8::from(save),
    ])
}

/// Detected ITE USB HID keyboard protocol variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IteKeyboardKind {
    /// Per-key 126-LED matrix (`048D:600B` or `048D:CE00` rev `0.03` with 65-byte output reports).
    PerKey126,
    /// 4-zone RGB keyboard (`048D:CE00` on Usage Page `0xFF12`).
    FourZone,
}

/// Addressable LED zones on ITE `048D:7000` (`HIDLightbar4`), discovered via `0xA2` probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ite7000Zone {
    /// Hinge lightbar (`0x14` payload byte 1 = `1`, `0x08` ctrl = `0x21`).
    Hinge,
    /// Front/base lightbar (`0x14` payload byte 1 = `2`, `0x08` ctrl = `0x22`).
    Base,
    /// Lid logo (`0x14` payload byte 1 = `3`, `0x08` ctrl = `0x23`).
    Logo,
}

impl Ite7000Zone {
    /// Zone selector written into byte 1 of `0x14` (`[0x14, flag, palette_idx, R, G, B, 0, 0]`).
    pub const fn color_flag(self) -> u8 {
        match self {
            Self::Hinge => 1,
            Self::Base => 2,
            Self::Logo => 3,
        }
    }

    /// Control byte written into byte 1 of `0x08` (`[0x08, ctrl, effect, speed, level, color, 0, 0]`).
    pub const fn effect_ctrl(self) -> u8 {
        match self {
            Self::Hinge => 0x21,
            Self::Base => 0x22,
            Self::Logo => 0x23,
        }
    }
}

/// Compact 3-bit bitmask representing `048D:7000` zone topology without heap allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ite7000ZoneMask(u8);

impl Ite7000ZoneMask {
    const HINGE: u8 = 1 << 0;
    const BASE: u8 = 1 << 1;
    const LOGO: u8 = 1 << 2;
    const ALL: Self = Self(Self::HINGE | Self::BASE | Self::LOGO);
    const fn decode(code: u8) -> Option<Self> {
        match code {
            0 | 5 => Some(Self(Self::HINGE)),
            1 => Some(Self(Self::HINGE | Self::LOGO)),
            4 => Some(Self::ALL),
            6 => Some(Self(Self::HINGE | Self::BASE)),
            _ => None,
        }
    }
    const fn has_logo(self) -> bool {
        (self.0 & Self::LOGO) != 0
    }

    const fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    fn zones(self) -> ([Ite7000Zone; 3], usize) {
        let mut out = [Ite7000Zone::Hinge; 3];
        let mut n = 0;
        if (self.0 & Self::HINGE) != 0 {
            out[n] = Ite7000Zone::Hinge;
            n += 1;
        }
        if (self.0 & Self::BASE) != 0 {
            out[n] = Ite7000Zone::Base;
            n += 1;
        }
        if (self.0 & Self::LOGO) != 0 {
            out[n] = Ite7000Zone::Logo;
            n += 1;
        }
        (out, n)
    }

    fn front_zones(self) -> ([Ite7000Zone; 2], usize) {
        let mut out = [Ite7000Zone::Hinge; 2];
        let mut n = 0;
        if (self.0 & Self::HINGE) != 0 {
            out[n] = Ite7000Zone::Hinge;
            n += 1;
        }
        if (self.0 & Self::BASE) != 0 {
            out[n] = Ite7000Zone::Base;
            n += 1;
        }
        if n == 0 {
            out[0] = Ite7000Zone::Hinge;
            n = 1;
        }
        (out, n)
    }
}

/// Decodes the `048D:7000` `0xA2` topology code (unframed payload byte 1, wire byte 2).
///
/// Mapping per `HIDLightbar4` firmware specification:
/// - `0` | `5` -> `[Hinge]`
/// - `1` -> `[Hinge, Logo]`
/// - `4` -> `[Hinge, Base, Logo]`
/// - `6` -> `[Hinge, Base]`
pub fn decode_ite7000_topology(code: u8) -> Option<Vec<Ite7000Zone>> {
    let mask = Ite7000ZoneMask::decode(code)?;
    let (zones, len) = mask.zones();
    Some(zones[..len].to_vec())
}

fn is_transient_io_error(err: &LightingError) -> bool {
    match err {
        LightingError::Io(io_err) => {
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::Interrupted
            ) {
                return true;
            }
            #[cfg(unix)]
            if matches!(
                io_err.raw_os_error(),
                Some(code) if code == libc::EAGAIN || code == libc::ETIMEDOUT || code == libc::EINTR
            ) {
                return true;
            }
            #[cfg(windows)]
            if matches!(
                io_err.raw_os_error(),
                Some(21 | 31 | 32 | 121 | 170 | 995 | 997)
            ) {
                return true;
            }
            false
        }
        _ => false,
    }
}

/// USB HID device identity enumerated by host transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidDeviceInfo {
    pub vendor_id: u16,
    pub product_id: u16,
    pub path: String,
}

/// Abstract HID feature-report transport (`hidraw` on Linux, `HidD_SetFeature` on Windows).
pub trait HidDeviceTransport: Send + Sync {
    fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError>;
    fn send_feature_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError>;
    fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError>;

    /// Sends a raw HID output report (used for ITE 8291r3 64-byte per-key row frames).
    ///
    /// Defaults to [`Self::send_feature_report`] for lightweight test mocks that do not
    /// distinguish output reports from feature reports.
    fn send_output_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        self.send_feature_report(path, report)
    }

    /// Optional HID usage page metadata for interface disambiguation (`P0-12`).
    fn device_usage_page(&self, _path: &str) -> Option<u16> {
        None
    }

    /// Optional HID usage metadata (e.g. Windows `HidpCaps.usage`, preferring `0x0002` on `048D:7001`).
    fn device_usage(&self, _path: &str) -> Option<u16> {
        None
    }

    /// Optional HID device version number (`HiddAttributes.version_number`, e.g. `0x0003` for `048D:CE00` per-key).
    fn device_version_number(&self, _path: &str) -> Option<u16> {
        None
    }

    /// Optional HID output report byte length (e.g. `65` for `048D:CE00` per-key rev `0.03`).
    fn device_output_report_byte_length(&self, _path: &str) -> Option<usize> {
        None
    }

    /// Optional USB HID interface number for interface disambiguation (`P0-12`).
    ///
    /// Defaults to `None` so in-memory mocks and non-Linux transports remain completely isolated
    /// from host `/sys/class/hidraw`. Linux [`HidrawDeviceTransport`] overrides this method to
    /// query its configured sysfs root.
    fn device_interface_number(&self, _path: &str) -> Option<i32> {
        None
    }

    /// Returns `true` if this transport queries the host's `/sys/class/hidraw` tree.
    fn uses_host_sysfs(&self) -> bool {
        false
    }

    /// Returns `true` when missing usage-page and interface-number metadata must reject a device
    /// rather than falling back to `true` (prevents opening boot keyboard `0x0001` on `report_descriptor`
    /// read failure on real Linux/Windows transports).
    fn requires_explicit_interface_metadata(&self) -> bool {
        false
    }

    /// Waits for a protocol-mandated inter-packet delay (e.g. `30 ms` stop/reset on `048D:CE00`
    /// or `500 ms` `Base` static repeat on `048D:7000`).
    ///
    /// Defaults to [`std::thread::sleep`] for real hardware transports. Test mocks such as
    /// [`MockHidTransport`] override this to record delays without blocking wall-clock time.
    fn sleep_protocol_delay(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    /// Releases any cached OS handle for `path` after a high-level HID transaction finishes.
    ///
    /// Linux [`HidrawDeviceTransport`] closes its cached `/dev/hidraw*` file descriptor so the
    /// kernel `usbhid` driver can suspend idle USB HID lighting controllers (`power/control=auto`)
    /// and allow the xHCI host controller and CPU package to enter deep C-states.
    fn release_handle(&self, _path: &str) {}
}

struct HandleReleaseGuard<'a, T: HidDeviceTransport + ?Sized> {
    hid: &'a T,
    path: &'a str,
}

impl<T: HidDeviceTransport + ?Sized> Drop for HandleReleaseGuard<'_, T> {
    fn drop(&mut self) {
        self.hid.release_handle(self.path);
    }
}

/// Recorded HID operation or protocol delay in [`MockHidTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockHidEvent {
    FeatureReport { path: String, report: Vec<u8> },
    Delay(Duration),
}

/// Thread-safe in-memory HID feature-report mock for protocol & calibration testing.
#[derive(Debug, Default)]
pub struct MockHidTransport {
    devices: Mutex<Vec<HidDeviceInfo>>,
    reports: Mutex<Vec<(String, Vec<u8>)>>,
    delays: Mutex<Vec<Duration>>,
    events: Mutex<Vec<MockHidEvent>>,
    feature_state: Mutex<BTreeMap<String, Vec<u8>>>,
    feature_responses: Mutex<BTreeMap<(String, u8), Vec<u8>>>,
    usage_pages: Mutex<BTreeMap<String, u16>>,
    usages: Mutex<BTreeMap<String, u16>>,
    version_numbers: Mutex<BTreeMap<String, u16>>,
    output_report_byte_lengths: Mutex<BTreeMap<String, usize>>,
    interface_numbers: Mutex<BTreeMap<String, i32>>,
    fail_writes: Mutex<bool>,
    released_paths: Mutex<Vec<String>>,
}

impl MockHidTransport {
    pub fn new(devices: Vec<HidDeviceInfo>) -> Self {
        Self {
            devices: Mutex::new(devices),
            reports: Mutex::new(Vec::new()),
            delays: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            feature_state: Mutex::new(BTreeMap::new()),
            feature_responses: Mutex::new(BTreeMap::new()),
            usage_pages: Mutex::new(BTreeMap::new()),
            usages: Mutex::new(BTreeMap::new()),
            version_numbers: Mutex::new(BTreeMap::new()),
            output_report_byte_lengths: Mutex::new(BTreeMap::new()),
            interface_numbers: Mutex::new(BTreeMap::new()),
            fail_writes: Mutex::new(false),
            released_paths: Mutex::new(Vec::new()),
        }
    }

    pub fn set_fail_writes(&self, fail: bool) {
        *self.fail_writes.lock().unwrap_or_else(|e| e.into_inner()) = fail;
    }

    pub fn set_device_usage_page(&self, path: impl Into<String>, usage_page: u16) {
        self.usage_pages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.into(), usage_page);
    }

    pub fn set_device_usage(&self, path: impl Into<String>, usage: u16) {
        self.usages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.into(), usage);
    }

    pub fn set_device_version_number(&self, path: impl Into<String>, version_number: u16) {
        self.version_numbers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.into(), version_number);
    }

    pub fn set_device_output_report_byte_length(&self, path: impl Into<String>, len: usize) {
        self.output_report_byte_lengths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.into(), len);
    }

    pub fn set_device_interface_number(&self, path: impl Into<String>, interface_number: i32) {
        self.interface_numbers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.into(), interface_number);
    }

    pub fn set_feature_response(&self, path: impl Into<String>, command: u8, response: Vec<u8>) {
        self.feature_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((path.into(), command), response);
    }

    pub fn recorded_reports(&self) -> Vec<(String, Vec<u8>)> {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn recorded_delays(&self) -> Vec<Duration> {
        self.delays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn recorded_events(&self) -> Vec<MockHidEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn recorded_releases(&self) -> Vec<String> {
        self.released_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear_reports(&self) {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.delays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.released_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl HidDeviceTransport for MockHidTransport {
    fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
        Ok(self
            .devices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    fn send_feature_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        if *self.fail_writes.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(LightingError::WriteFailed(
                "Simulated HID feature report failure".into(),
            ));
        }
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((path.to_string(), report.to_vec()));
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(MockHidEvent::FeatureReport {
                path: path.to_string(),
                report: report.to_vec(),
            });
        let cmd = report.first().copied();
        let seeded = cmd.and_then(|c| {
            self.feature_responses
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(path.to_string(), c))
                .cloned()
        });
        if let Some(resp) = seeded {
            self.feature_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(path.to_string(), resp);
        } else if cmd != Some(0xA2) {
            self.feature_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(path.to_string(), report.to_vec());
        }
        Ok(())
    }

    fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
        let state = self.feature_state.lock().unwrap_or_else(|e| e.into_inner());
        let mut buf = state.get(path).cloned().unwrap_or_default();
        buf.resize(len, 0);
        Ok(buf)
    }

    fn device_usage_page(&self, path: &str) -> Option<u16> {
        self.usage_pages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .copied()
    }

    fn device_usage(&self, path: &str) -> Option<u16> {
        self.usages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .copied()
    }

    fn device_version_number(&self, path: &str) -> Option<u16> {
        self.version_numbers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .copied()
    }

    fn device_output_report_byte_length(&self, path: &str) -> Option<usize> {
        self.output_report_byte_lengths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .copied()
    }

    fn device_interface_number(&self, path: &str) -> Option<i32> {
        self.interface_numbers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .copied()
    }

    fn uses_host_sysfs(&self) -> bool {
        false
    }

    fn sleep_protocol_delay(&self, duration: Duration) {
        self.delays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(duration);
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(MockHidEvent::Delay(duration));
    }

    fn release_handle(&self, path: &str) {
        self.released_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(path.to_string());
    }
}

/// Reads the USB `bInterfaceNumber` for a Linux `hidraw` device from sysfs.
///
/// Checks `{root}/{hidraw_name}/device/../bInterfaceNumber` first (standard Linux USB HID
/// hierarchy where `device` points to the HID child of the USB interface), falling back to
/// `{root}/{hidraw_name}/device/bInterfaceNumber`.
pub fn read_sysfs_hidraw_interface_number(
    sysfs_hidraw_root: &std::path::Path,
    hidraw_name: &str,
) -> Option<i32> {
    if !crate::hidraw_linux::is_valid_hidraw_name(hidraw_name) {
        return None;
    }
    let device_dir = sysfs_hidraw_root.join(hidraw_name).join("device");
    let candidates = [
        device_dir.join("..").join("bInterfaceNumber"),
        device_dir.join("bInterfaceNumber"),
    ];
    for iface_path in candidates {
        if let Some(raw) = crate::hidraw_linux::read_sysfs_attr_string_bounded(
            &iface_path,
            sysfs_hidraw_root,
            crate::hidraw_linux::MAX_SYSFS_SHORT_ATTR_BYTES,
        ) {
            if let Ok(iface_num) = i32::from_str_radix(raw.trim(), 16) {
                return Some(iface_num);
            }
        }
    }
    None
}

#[derive(Debug, Default)]
struct KeyboardHidState {
    cached_dev: Option<Option<Arc<HidDeviceInfo>>>,
    cached_enum_epoch: u64,
    ever_detected: bool,
    cached_kind: Option<IteKeyboardKind>,
    cached_colors: Vec<RgbColor>,
    cached_brightness: Option<u32>,
}

#[derive(Debug, Default)]
struct LightbarHidState {
    cached_dev: Option<Option<Arc<HidDeviceInfo>>>,
    last_device_identity: Option<(String, u16)>,
    cached_enum_epoch: u64,
    ever_detected: bool,
    cached_brightness: Option<u32>,
    lightbar_7001_powered: bool,
    lightbar_7001_zone2_active: bool,
    lightbar_7001_zone3_powered: bool,
    lightbar_7000_active_zones: u8,
    base_7000_static_primed: bool,
    cached_7001_zone2_colors: Option<[RgbColor; LIGHTBAR_FRONT_ZONES]>,
    lid_logo_active: bool,
    cached_ite7000_zones: Option<Ite7000ZoneMask>,
    last_ec_lightbar_power: Option<bool>,
}

trait HidDeviceCacheState {
    const PRODUCT_IDS: &'static [u16];
    fn cached_dev(&self) -> Option<&Option<Arc<HidDeviceInfo>>>;
    fn cached_enum_epoch(&self) -> u64;
    fn ever_detected(&self) -> bool;
    fn set_cached_dev(
        &mut self,
        dev: Option<Arc<HidDeviceInfo>>,
        enum_epoch: u64,
        transport: &UniwillHidTransport,
    );
    fn invalidate(&mut self);
}

impl HidDeviceCacheState for KeyboardHidState {
    const PRODUCT_IDS: &'static [u16] = &ITE_KEYBOARD_PRODUCT_IDS;

    fn cached_dev(&self) -> Option<&Option<Arc<HidDeviceInfo>>> {
        self.cached_dev.as_ref()
    }

    fn cached_enum_epoch(&self) -> u64 {
        self.cached_enum_epoch
    }

    fn ever_detected(&self) -> bool {
        self.ever_detected
    }

    fn set_cached_dev(
        &mut self,
        dev: Option<Arc<HidDeviceInfo>>,
        enum_epoch: u64,
        transport: &UniwillHidTransport,
    ) {
        if dev.is_some() {
            self.ever_detected = true;
        }
        self.cached_kind = dev
            .as_deref()
            .map(|d| transport.classify_keyboard_device(d));
        self.cached_dev = Some(dev);
        self.cached_enum_epoch = enum_epoch;
    }

    fn invalidate(&mut self) {
        self.cached_dev = None;
        self.cached_enum_epoch = 0;
        self.cached_kind = None;
    }
}

impl HidDeviceCacheState for LightbarHidState {
    const PRODUCT_IDS: &'static [u16] = &ITE_LIGHTBAR_PRODUCT_IDS;

    fn cached_dev(&self) -> Option<&Option<Arc<HidDeviceInfo>>> {
        self.cached_dev.as_ref()
    }

    fn cached_enum_epoch(&self) -> u64 {
        self.cached_enum_epoch
    }

    fn ever_detected(&self) -> bool {
        self.ever_detected
    }

    fn set_cached_dev(
        &mut self,
        dev: Option<Arc<HidDeviceInfo>>,
        enum_epoch: u64,
        _transport: &UniwillHidTransport,
    ) {
        if let Some(ref d) = dev {
            self.ever_detected = true;
            self.last_device_identity = Some((d.path.clone(), d.product_id));
        }
        self.cached_dev = Some(dev);
        self.cached_enum_epoch = enum_epoch;
    }

    fn invalidate(&mut self) {
        self.cached_dev = None;
        self.cached_enum_epoch = 0;
        self.last_ec_lightbar_power = None;
        self.lightbar_7001_powered = false;
        self.lightbar_7001_zone3_powered = false;
        self.base_7000_static_primed = false;
        self.cached_ite7000_zones = None;
    }
}

impl LightbarHidState {
    fn clear_logical_state(&mut self) {
        self.cached_brightness = None;
        self.lid_logo_active = false;
        self.lightbar_7000_active_zones = 0;
        self.lightbar_7001_zone2_active = false;
        self.cached_7001_zone2_colors = None;
    }
}

/// Uniwill / ITE direct USB HID [`LightingTransport`] supporting `048D:600B` and `048D:CE00`
/// keyboards and `048D:7001`/`048D:7000` Lightbar + lid logo controllers.
pub struct UniwillHidTransport {
    hid: Arc<dyn HidDeviceTransport>,
    enum_epoch: AtomicU64,
    last_enumeration: Mutex<(u64, Vec<HidDeviceInfo>)>,
    keyboard: Mutex<KeyboardHidState>,
    lightbar: Mutex<LightbarHidState>,
    lightbar_7001_power_limit_percent: AtomicU8,
    ec_lightbar_power_hook: Option<EcLightbarPowerHook>,
    ec_lid_logo_hook: Option<EcLidLogoHook>,
    delay_hook: Option<HidDelayHook>,
}

impl UniwillHidTransport {
    pub fn new(hid: Arc<dyn HidDeviceTransport>) -> Self {
        Self {
            hid,
            enum_epoch: AtomicU64::new(1),
            last_enumeration: Mutex::new((0, Vec::new())),
            keyboard: Mutex::new(KeyboardHidState::default()),
            lightbar: Mutex::new(LightbarHidState::default()),
            lightbar_7001_power_limit_percent: AtomicU8::new(ITE_7001_DEFAULT_POWER_LIMIT_PERCENT),
            ec_lightbar_power_hook: None,
            ec_lid_logo_hook: None,
            delay_hook: None,
        }
    }

    /// Updates the ITE `048D:7001` Zone 2 RGB power budget limit percentage (`10..=100`, `100` = uncapped).
    pub fn set_lightbar_power_limit_percent(&self, percent: u8) {
        let clamped = percent.clamp(
            ITE_7001_MIN_POWER_LIMIT_PERCENT,
            ITE_7001_MAX_POWER_LIMIT_PERCENT,
        );
        self.lightbar_7001_power_limit_percent
            .store(clamped, Ordering::Relaxed);
    }

    /// Returns the active ITE `048D:7001` Zone 2 RGB power budget limit percentage (`10..=100`).
    pub fn lightbar_power_limit_percent(&self) -> u8 {
        self.lightbar_7001_power_limit_percent
            .load(Ordering::Relaxed)
            .clamp(
                ITE_7001_MIN_POWER_LIMIT_PERCENT,
                ITE_7001_MAX_POWER_LIMIT_PERCENT,
            )
    }

    /// Attaches an optional EC power-rail hook (`0x0748`) for Lightbar / chassis LEDs.
    pub fn with_ec_lightbar_power_hook(mut self, hook: EcLightbarPowerHook) -> Self {
        self.ec_lightbar_power_hook = Some(hook);
        self
    }

    /// Attaches an optional EC lid-logo persistence hook for `048D:7001` Zone 3 lid logos.
    pub fn with_ec_lid_logo_hook(mut self, hook: EcLidLogoHook) -> Self {
        self.ec_lid_logo_hook = Some(hook);
        self
    }

    /// Attaches an optional protocol delay hook overriding [`HidDeviceTransport::sleep_protocol_delay`].
    pub fn with_delay_hook(mut self, hook: HidDelayHook) -> Self {
        self.delay_hook = Some(hook);
        self
    }

    fn protocol_delay(&self, duration: Duration) {
        if let Some(ref hook) = self.delay_hook {
            hook(duration);
        } else {
            self.hid.sleep_protocol_delay(duration);
        }
    }

    /// Returns the underlying [`HidDeviceTransport`].
    pub fn hid_transport(&self) -> &Arc<dyn HidDeviceTransport> {
        &self.hid
    }

    /// Scales logical keyboard brightness (`0..=255`) to ITE `048D:600B` / `048D:CE00` / `048D:7000`
    /// hardware range (`0..=50`).
    ///
    /// Non-zero inputs (`1..=255`) always map to at least `1` so dim settings never power off LEDs.
    pub fn scale_keyboard_brightness(brightness: u32) -> u8 {
        if brightness == 0 {
            return 0;
        }
        let max_hw = u32::from(ITE_KEYBOARD_MAX_HW_BRIGHTNESS);
        ((brightness.min(255) * max_hw + 127) / 255).clamp(1, max_hw) as u8
    }

    /// Scales logical brightness (`0..=255`) to ITE `048D:7001` hardware range (`0..=100`).
    pub fn scale_lightbar_7001_brightness(brightness: u32) -> u8 {
        if brightness == 0 {
            return 0;
        }
        (((brightness.min(255) * 100) + 127) / 255).clamp(1, 100) as u8
    }

    /// Clamps ITE `048D:7001` Zone 2 hardware brightness (`0..=100`) to stay within
    /// the configured power limit percentage (`10..=100`, `100` = uncapped) for the active RGB colors.
    pub fn limit_lightbar_7001_brightness_with_percent(
        lb_level: u8,
        colors: &[RgbColor],
        limit_percent: u8,
    ) -> u8 {
        let lb_level = lb_level.min(100);
        let clamped_percent = limit_percent.clamp(
            ITE_7001_MIN_POWER_LIMIT_PERCENT,
            ITE_7001_MAX_POWER_LIMIT_PERCENT,
        );
        if lb_level == 0 || colors.is_empty() || clamped_percent >= ITE_7001_MAX_POWER_LIMIT_PERCENT
        {
            return lb_level;
        }
        let total_rgb: u64 = colors
            .iter()
            .map(|c| u64::from(c.r) + u64::from(c.g) + u64::from(c.b))
            .sum();
        let avg_rgb = total_rgb / (colors.len() as u64);
        if avg_rgb == 0 {
            return lb_level;
        }
        let budget = u64::from(clamped_percent) * 765;
        let max_safe = (budget / avg_rgb).clamp(1, 100) as u8;
        lb_level.min(max_safe)
    }

    /// Clamps ITE `048D:7001` Zone 2 hardware brightness (`0..=100`) to stay within
    /// [`ITE_7001_MAX_POWER_BUDGET`] for the active RGB colors.
    pub fn limit_lightbar_7001_brightness(lb_level: u8, colors: &[RgbColor]) -> u8 {
        Self::limit_lightbar_7001_brightness_with_percent(
            lb_level,
            colors,
            ITE_7001_DEFAULT_POWER_LIMIT_PERCENT,
        )
    }

    /// Classifies an enumerated ITE keyboard HID device into per-key (126 LEDs) vs 4-zone (`0xFF12`).
    pub fn classify_keyboard_device(&self, dev: &HidDeviceInfo) -> IteKeyboardKind {
        if dev.product_id == ITE_KEYBOARD_PRODUCT_ID_CE00 {
            if self.hid.device_usage_page(&dev.path) == Some(ITE_USAGE_PAGE_PER_KEY)
                || self.hid.device_version_number(&dev.path) == Some(0x0003)
                || self.hid.device_output_report_byte_length(&dev.path) == Some(65)
            {
                return IteKeyboardKind::PerKey126;
            }
            return IteKeyboardKind::FourZone;
        }
        IteKeyboardKind::PerKey126
    }

    fn keyboard_kind_for(
        &self,
        state: &mut KeyboardHidState,
        dev: &HidDeviceInfo,
    ) -> IteKeyboardKind {
        if let Some(kind) = state.cached_kind {
            return kind;
        }
        let kind = self.classify_keyboard_device(dev);
        state.cached_kind = Some(kind);
        kind
    }

    /// Invokes the optional EC Lightbar power-rail callback (`0x0748`).
    pub fn set_lightbar_ec_power(&self, enabled: bool) -> Result<(), LightingError> {
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        self.set_lightbar_ec_power_locked(&mut state, enabled)
    }

    fn set_lightbar_ec_power_locked(
        &self,
        state: &mut LightbarHidState,
        enabled: bool,
    ) -> Result<(), LightingError> {
        if let Some(hook) = &self.ec_lightbar_power_hook {
            hook(enabled)?;
            state.last_ec_lightbar_power = Some(enabled);
            if !enabled {
                state.lightbar_7001_powered = false;
                state.lightbar_7001_zone2_active = false;
                state.lightbar_7001_zone3_powered = false;
                state.lightbar_7000_active_zones = 0;
                state.lid_logo_active = false;
                state.base_7000_static_primed = false;
            }
        }
        Ok(())
    }
    fn rollback_ec_power(&self, state: &mut LightbarHidState) {
        if let Err(e) = self.set_lightbar_ec_power_locked(state, false) {
            eprintln!("ucc-lighting: EC lightbar power rollback (0x0748) failed: {e}");
        }
    }
    fn ensure_lightbar_ec_power_on(
        &self,
        state: &mut LightbarHidState,
    ) -> Result<(), LightingError> {
        if self.ec_lightbar_power_hook.is_some() && state.last_ec_lightbar_power != Some(true) {
            self.set_lightbar_ec_power_locked(state, true)?;
        }
        Ok(())
    }
    fn ensure_lightbar_ec_power_off(
        &self,
        state: &mut LightbarHidState,
    ) -> Result<(), LightingError> {
        if self.ec_lightbar_power_hook.is_some() && state.last_ec_lightbar_power != Some(false) {
            self.set_lightbar_ec_power_locked(state, false)?;
        }
        Ok(())
    }
    fn ensure_7001_zone2_power_on(
        &self,
        state: &mut LightbarHidState,
        dev: &HidDeviceInfo,
    ) -> Result<(), LightingError> {
        if !state.lightbar_7001_powered {
            let pwr_on = [0x1A, 0x02, 0x01, 0x04, 0x00, 0x00, 0x00, 0x01];
            self.hid.send_feature_report(&dev.path, &pwr_on)?;
            self.protocol_delay(ITE_7001_STOP_FX_DELAY);
            state.lightbar_7001_powered = true;
        }
        Ok(())
    }

    fn ensure_7001_zone3_power_on(
        &self,
        state: &mut LightbarHidState,
        dev: &HidDeviceInfo,
    ) -> Result<(), LightingError> {
        if !state.lightbar_7001_zone3_powered {
            let pwr_on = [0x1A, 0x03, 0x01, 0x04, 0x00, 0x00, 0x00, 0x01];
            self.hid.send_feature_report(&dev.path, &pwr_on)?;
            self.protocol_delay(ITE_7001_STOP_FX_DELAY);
            state.lightbar_7001_zone3_powered = true;
        }
        Ok(())
    }

    fn select_device_from_list(
        &self,
        enumerated: &[HidDeviceInfo],
        product_ids: &[u16],
    ) -> Option<HidDeviceInfo> {
        enumerated
            .iter()
            .enumerate()
            .filter_map(|(idx, d)| {
                if d.vendor_id != ITE_VENDOR_ID || !product_ids.contains(&d.product_id) {
                    return None;
                }
                let usage_page = self.hid.device_usage_page(&d.path);
                let up_prio = match usage_page {
                    Some(up) => {
                        let prio = usage_page_priority(up);
                        if prio == 0 {
                            return None;
                        }
                        prio
                    }
                    None => 0,
                };
                let interface_number = self.hid.device_interface_number(&d.path);
                if usage_page.is_none() {
                    let valid = match interface_number {
                        Some(iface) => iface == 1,
                        None => !self.hid.requires_explicit_interface_metadata(),
                    };
                    if !valid {
                        return None;
                    }
                }
                let prefer_usage_2 = u8::from(
                    d.product_id == ITE_LIGHTBAR_PRODUCT_ID_4ZONE
                        && self.hid.device_usage(&d.path) == Some(0x0002),
                );
                let prefer_iface_1 = u8::from(interface_number == Some(1));
                Some((
                    (up_prio, prefer_usage_2, prefer_iface_1, Reverse(idx)),
                    d.clone(),
                ))
            })
            .max_by_key(|(key, _)| *key)
            .map(|(_, d)| d)
    }

    fn find_device(
        &self,
        product_ids: &[u16],
    ) -> Result<(Option<HidDeviceInfo>, u64), LightingError> {
        // Hold `last_enumeration` across `enumerate_devices()` + epoch publication so
        // concurrent keyboard/lightbar enumerations cannot publish an older snapshot with
        // a newer epoch, and return the exact published epoch to the caller.
        let mut last = self
            .last_enumeration
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let enumerated = self.hid.enumerate_devices()?;
        let best = self.select_device_from_list(&enumerated, product_ids);
        let epoch = self.enum_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        *last = (epoch, enumerated);
        Ok((best, epoch))
    }

    fn sync_from_latest_enumeration<S: HidDeviceCacheState>(&self, state: &mut S) {
        if state.cached_dev().is_none() {
            return;
        }
        let current_epoch = self.enum_epoch.load(Ordering::Acquire);
        if state.cached_enum_epoch() == current_epoch {
            return;
        }
        let (snap_epoch, devices) = {
            let last = self
                .last_enumeration
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if last.0 == 0 || state.cached_enum_epoch() == last.0 {
                return;
            }
            last.clone()
        };
        let fresh = self
            .select_device_from_list(&devices, S::PRODUCT_IDS)
            .map(Arc::new);
        let was_present = matches!(state.cached_dev(), Some(Some(_)));
        let same_device = match (state.cached_dev(), &fresh) {
            (Some(Some(prev)), Some(next)) => {
                prev.path == next.path
                    && prev.vendor_id == next.vendor_id
                    && prev.product_id == next.product_id
            }
            (Some(None), None) => true,
            _ => false,
        };
        if !same_device {
            state.invalidate();
        }
        if (was_present || state.ever_detected()) && fresh.is_none() {
            // A previously present device disappeared in another subsystem's
            // enumeration (e.g., transient USB bus reset/re-enumeration). Leave
            // the cache invalidated (`None`) rather than latching a negative
            // cache (`Some(None)`) so subsequent writes re-enumerate once it
            // returns.
            state.invalidate();
            return;
        }
        state.set_cached_dev(fresh, snap_epoch, self);
    }

    fn find_device_cached<S: HidDeviceCacheState>(
        &self,
        state: &mut S,
    ) -> Result<Option<Arc<HidDeviceInfo>>, LightingError> {
        self.sync_from_latest_enumeration(state);
        if let Some(cached) = state.cached_dev() {
            return Ok(cached.clone());
        }
        let (dev, new_epoch) = self.find_device(S::PRODUCT_IDS)?;
        let dev = dev.map(Arc::new);
        if dev.is_none() && state.ever_detected() {
            // A previously detected device is momentarily absent (e.g., USB bus
            // reset/re-enumeration). Keep the cache invalidated (`None`) instead
            // of latching `Some(None)` so subsequent writes/guard releases can
            // recover once the device returns.
            state.invalidate();
            return Ok(None);
        }
        state.set_cached_dev(dev.clone(), new_epoch, self);
        Ok(dev)
    }

    fn with_cached_device_retry<S: HidDeviceCacheState, T>(
        &self,
        state: &mut S,
        mut op: impl FnMut(&mut S, &HidDeviceInfo) -> Result<T, LightingError>,
    ) -> Result<T, LightingError> {
        self.sync_from_latest_enumeration(state);
        let was_cached = matches!(state.cached_dev(), Some(Some(_)));
        let Some(dev) = self.find_device_cached(state)? else {
            return Err(LightingError::Unavailable);
        };
        let first_res = {
            let _release = HandleReleaseGuard {
                hid: self.hid.as_ref(),
                path: &dev.path,
            };
            op(state, &dev)
        };
        match first_res {
            Ok(val) => Ok(val),
            Err(first_err) => {
                if matches!(first_err, LightingError::InvalidConfig(_)) {
                    return Err(first_err);
                }
                if matches!(first_err, LightingError::Unavailable) {
                    if !was_cached {
                        return Err(first_err);
                    }
                    let (fresh_opt, new_epoch) = self.find_device(S::PRODUCT_IDS)?;
                    let Some(fresh) = fresh_opt else {
                        state.invalidate();
                        return Err(first_err);
                    };
                    if fresh.path == dev.path
                        && fresh.vendor_id == dev.vendor_id
                        && fresh.product_id == dev.product_id
                    {
                        return Err(first_err);
                    }
                    let fresh = Arc::new(fresh);
                    state.invalidate();
                    state.set_cached_dev(Some(Arc::clone(&fresh)), new_epoch, self);
                    let retry_res = {
                        let _release = HandleReleaseGuard {
                            hid: self.hid.as_ref(),
                            path: &fresh.path,
                        };
                        op(state, &fresh)
                    };
                    if retry_res.is_err() {
                        state.invalidate();
                    }
                    return retry_res;
                }
                // A failed 7001 transfer can leave the controller busy. Never
                // immediately re-power it and replay the same frame on EPROTO.
                #[cfg(target_os = "linux")]
                let busy_7001 = dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_4ZONE
                    && matches!(&first_err, LightingError::Io(e) if e.raw_os_error() == Some(libc::EPROTO));
                #[cfg(not(target_os = "linux"))]
                let busy_7001 = false;
                let transient = busy_7001 || is_transient_io_error(&first_err);
                if !was_cached && !transient {
                    state.invalidate();
                    return Err(first_err);
                }
                if busy_7001 {
                    self.protocol_delay(Duration::from_millis(100));
                } else if transient {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let (fresh_opt, new_epoch) = match self.find_device(S::PRODUCT_IDS) {
                    Ok(v) => v,
                    Err(e) => {
                        state.invalidate();
                        return Err(e);
                    }
                };
                let Some(fresh) = fresh_opt else {
                    state.invalidate();
                    return Err(first_err);
                };
                let same_dev = fresh.path == dev.path
                    && fresh.vendor_id == dev.vendor_id
                    && fresh.product_id == dev.product_id;
                if !transient || !same_dev {
                    state.invalidate();
                }
                let fresh = Arc::new(fresh);
                state.set_cached_dev(Some(Arc::clone(&fresh)), new_epoch, self);
                let retry_res = {
                    let _release = HandleReleaseGuard {
                        hid: self.hid.as_ref(),
                        path: &fresh.path,
                    };
                    op(state, &fresh)
                };
                if retry_res.is_err() {
                    state.invalidate();
                }
                retry_res
            }
        }
    }

    fn probe_ite7000_topology_once(
        &self,
        dev: &HidDeviceInfo,
    ) -> Result<Option<Ite7000ZoneMask>, LightingError> {
        let _release = HandleReleaseGuard {
            hid: self.hid.as_ref(),
            path: &dev.path,
        };
        let probe = [0xA2, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        self.hid.send_feature_report(&dev.path, &probe)?;
        let resp = self.hid.get_feature_report(&dev.path, 8)?;
        if resp.len() >= 2 && resp[0] == 0xA2 {
            Ok(Ite7000ZoneMask::decode(resp[1]))
        } else {
            Ok(None)
        }
    }

    fn probe_ite7000_topology(
        &self,
        state: &mut LightbarHidState,
        dev: &HidDeviceInfo,
        allow_retry: bool,
    ) -> Result<(HidDeviceInfo, Option<Ite7000ZoneMask>), LightingError> {
        match self.probe_ite7000_topology_once(dev) {
            Ok(mask) => Ok((dev.clone(), mask)),
            Err(first_err) => {
                if !allow_retry
                    || matches!(
                        first_err,
                        LightingError::InvalidConfig(_) | LightingError::Unavailable
                    )
                {
                    return Err(first_err);
                }
                if is_transient_io_error(&first_err) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let retry_dev = match self.find_device(&ITE_LIGHTBAR_PRODUCT_IDS) {
                    Ok((Some(fresh), new_epoch))
                        if fresh.product_id == ITE_LIGHTBAR_PRODUCT_ID_5ZONE =>
                    {
                        let same_device = fresh.path == dev.path
                            && fresh.vendor_id == dev.vendor_id
                            && fresh.product_id == dev.product_id;
                        if !same_device {
                            state.invalidate();
                        }
                        state.set_cached_dev(Some(Arc::new(fresh.clone())), new_epoch, self);
                        fresh
                    }
                    _ => dev.clone(),
                };
                let mask = self.probe_ite7000_topology_once(&retry_dev)?;
                Ok((retry_dev, mask))
            }
        }
    }

    fn ite7000_zones_for(
        &self,
        state: &mut LightbarHidState,
        dev: &HidDeviceInfo,
        allow_retry: bool,
    ) -> (HidDeviceInfo, Ite7000ZoneMask) {
        if let Some(mask) = state.cached_ite7000_zones {
            return (dev.clone(), mask);
        }
        match self.probe_ite7000_topology(state, dev, allow_retry) {
            Ok((active_dev, Some(mask))) => {
                state.cached_ite7000_zones = Some(mask);
                (active_dev, mask)
            }
            Ok((active_dev, None)) => {
                // Do not cache fallback topology on invalid probe response so a subsequent call can re-probe.
                (active_dev, Ite7000ZoneMask::ALL)
            }
            Err(_) => {
                // Do not cache fallback topology on I/O failure so a subsequent call can re-probe.
                (dev.clone(), Ite7000ZoneMask::ALL)
            }
        }
    }

    fn ite7000_mask_once(
        &self,
        state: &mut LightbarHidState,
        dev: &HidDeviceInfo,
    ) -> Ite7000ZoneMask {
        if let Some(mask) = state.cached_ite7000_zones {
            return mask;
        }
        match self.probe_ite7000_topology_once(dev) {
            Ok(Some(mask)) => {
                state.cached_ite7000_zones = Some(mask);
                mask
            }
            Ok(None) | Err(_) => {
                // Do not cache fallback topology on invalid probe response or I/O failure so a subsequent call can re-probe.
                Ite7000ZoneMask::ALL
            }
        }
    }

    fn send_lid_logo_color_for(
        &self,
        state: &mut LightbarHidState,
        dev: &HidDeviceInfo,
        rgb: RgbColor,
        saved_7000_active_zones: u8,
        saved_brightness: Option<u32>,
        saved_lid_logo_active: bool,
    ) -> Result<(), LightingError> {
        if dev.product_id != ITE_LIGHTBAR_PRODUCT_ID_5ZONE {
            return Err(LightingError::Unavailable);
        }
        let mask = self.ite7000_mask_once(state, dev);
        if !mask.has_logo() {
            return Err(LightingError::Unavailable);
        }
        let turned_on_ec = rgb != RgbColor::BLACK && state.last_ec_lightbar_power != Some(true);
        if rgb != RgbColor::BLACK {
            self.ensure_lightbar_ec_power_on(state)?;
        }
        let packet = [
            0x14,
            Ite7000Zone::Logo.color_flag(),
            0x01,
            rgb.r,
            rgb.g,
            rgb.b,
            0x00,
            0x00,
        ];
        let io_res = (|| -> Result<(), LightingError> {
            self.hid.send_feature_report(&dev.path, &packet)?;
            if rgb != RgbColor::BLACK {
                let level = match state.cached_brightness {
                    Some(b) if b > 0 => Self::scale_keyboard_brightness(b),
                    _ => ITE_KEYBOARD_MAX_HW_BRIGHTNESS,
                };
                let apply = [
                    0x08,
                    Ite7000Zone::Logo.effect_ctrl(),
                    0x01,
                    0x01,
                    level,
                    0x01,
                    0x00,
                    0x00,
                ];
                self.hid.send_feature_report(&dev.path, &apply)?;
            } else {
                let effective_7000_active =
                    state.lightbar_7000_active_zones | saved_7000_active_zones;
                let effective_brightness =
                    state.cached_brightness.or(saved_brightness).unwrap_or(0);
                let front_off = effective_7000_active == 0 && effective_brightness == 0;
                if front_off {
                    let stop_fx = [0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                    self.hid.send_feature_report(&dev.path, &stop_fx)?;
                    state.base_7000_static_primed = false;
                }
                let off_logo = [
                    0x08,
                    0x01,
                    Ite7000Zone::Logo.color_flag(),
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                ];
                self.hid.send_feature_report(&dev.path, &off_logo)?;
            }
            Ok(())
        })();
        if let Err(err) = io_res {
            if turned_on_ec
                && !(state.lid_logo_active || saved_lid_logo_active)
                && !(state.lightbar_7001_powered || state.lightbar_7001_zone2_active)
                && (state.lightbar_7000_active_zones | saved_7000_active_zones) == 0
                && state.cached_brightness.or(saved_brightness).unwrap_or(0) == 0
            {
                self.rollback_ec_power(state);
            }
            return Err(err);
        }
        state.lid_logo_active = rgb != RgbColor::BLACK;
        state.lightbar_7000_active_zones |= saved_7000_active_zones;
        if !state.lid_logo_active
            && state.lightbar_7000_active_zones == 0
            && state.cached_brightness.or(saved_brightness).unwrap_or(0) == 0
        {
            self.set_lightbar_ec_power_locked(state, false)?;
        }
        Ok(())
    }

    /// Returns `true` when a lid logo LED is supported (`048D:7000` with `Logo` topology or `048D:7001` + EC).
    pub fn has_lid_logo(&self) -> Result<bool, LightingError> {
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let Some(dev) = self.find_device_cached(&mut *state)? else {
            return Ok(false);
        };
        if dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_5ZONE {
            return Ok(self.ite7000_zones_for(&mut state, &dev, true).1.has_logo());
        }
        Ok(dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_4ZONE && self.ec_lid_logo_hook.is_some())
    }

    /// Queries ITE firmware version (`0x80` SetFeature -> GetFeature, returning `[Ver_High, Ver_Low, Ver_Test, Ver_Customer]`).
    ///
    /// Acquires `keyboard` -> `lightbar` in canonical order so the two-step SetFeature/GetFeature
    /// transaction cannot interleave with concurrent writes on the same HID device.
    pub fn query_ite_fw_version(&self, path: &str) -> Result<[u8; 4], LightingError> {
        let _kbd_guard = self.keyboard.lock().unwrap_or_else(|e| e.into_inner());
        let _lb_guard = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let _release = HandleReleaseGuard {
            hid: self.hid.as_ref(),
            path,
        };
        let probe = [0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        self.hid.send_feature_report(path, &probe)?;
        let resp = self.hid.get_feature_report(path, 8)?;
        if resp.len() < 5 || resp[0] != 0x80 {
            return Err(LightingError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid ITE 0x80 firmware version feature response",
            )));
        }
        Ok([resp[1], resp[2], resp[3], resp[4]])
    }

    /// Queries the current ITE controller effect packet (`0x88` SetFeature -> GetFeature).
    ///
    /// Acquires `keyboard` -> `lightbar` in canonical order so the two-step SetFeature/GetFeature
    /// transaction cannot interleave with concurrent writes on the same HID device.
    pub fn query_ite_current_effect(&self, path: &str) -> Result<[u8; 8], LightingError> {
        let _kbd_guard = self.keyboard.lock().unwrap_or_else(|e| e.into_inner());
        let _lb_guard = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let _release = HandleReleaseGuard {
            hid: self.hid.as_ref(),
            path,
        };
        let probe = [0x88, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        self.hid.send_feature_report(path, &probe)?;
        let resp = self.hid.get_feature_report(path, 8)?;
        let mut out = [0u8; 8];
        if resp.len() < out.len() {
            return Err(LightingError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated ITE 0x88 effect readback response",
            )));
        }
        out.copy_from_slice(&resp[..8]);
        Ok(out)
    }

    /// Returns `true` for `048D:7001` where turning off the lid logo issues global `stop_fx`
    /// (`0x08 0x05`) and extinguishes the front lightbar; `false` for `048D:7000`.
    pub fn lid_logo_off_extinguishes_front(&self) -> bool {
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let Some(dev) = self.find_device_cached(&mut *state).ok().flatten() else {
            return false;
        };
        dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_4ZONE
    }

    /// Writes the lid logo LED (`048D:7001` HID Zone 3 + EC persistence, or `048D:7000` `Logo` zone).
    pub fn write_lid_logo(
        &self,
        enabled: bool,
        rgb: RgbColor,
        brightness: u8,
    ) -> Result<(), LightingError> {
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let saved_z2_active = state.lightbar_7001_zone2_active;
        let saved_z2_powered = state.lightbar_7001_powered || saved_z2_active;
        let saved_z2_colors = state.cached_7001_zone2_colors;
        let saved_7000_active_zones = state.lightbar_7000_active_zones;
        let saved_brightness = state.cached_brightness;
        let saved_lid_logo_active = state.lid_logo_active;
        self.with_cached_device_retry(&mut *state, |state, dev| {
            if dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_5ZONE {
                let mask = self.ite7000_mask_once(state, dev);
                if !mask.has_logo() {
                    return Err(LightingError::Unavailable);
                }
                if enabled && brightness > 0 {
                    let turned_on_ec = state.last_ec_lightbar_power != Some(true);
                    self.ensure_lightbar_ec_power_on(state)?;
                    let level = Self::scale_keyboard_brightness(u32::from(brightness));
                    let set_col = [
                        0x14,
                        Ite7000Zone::Logo.color_flag(),
                        0x01,
                        rgb.r,
                        rgb.g,
                        rgb.b,
                        0x00,
                        0x00,
                    ];
                    let apply = [
                        0x08,
                        Ite7000Zone::Logo.effect_ctrl(),
                        0x01,
                        0x01,
                        level,
                        0x01,
                        0x00,
                        0x00,
                    ];
                    if let Err(err) = self
                        .hid
                        .send_feature_report(&dev.path, &set_col)
                        .and_then(|()| self.hid.send_feature_report(&dev.path, &apply))
                    {
                        if turned_on_ec
                            && !(state.lid_logo_active || saved_lid_logo_active)
                            && (state.lightbar_7000_active_zones | saved_7000_active_zones) == 0
                            && state.cached_brightness.or(saved_brightness).unwrap_or(0) == 0
                        {
                            self.rollback_ec_power(state);
                        }
                        return Err(err);
                    }
                    state.lid_logo_active = true;
                    state.lightbar_7000_active_zones |= saved_7000_active_zones;
                } else {
                    let off_logo = [
                        0x08,
                        0x01,
                        Ite7000Zone::Logo.color_flag(),
                        0x00,
                        0x00,
                        0x00,
                        0x00,
                        0x00,
                    ];
                    let front_off = (state.lightbar_7000_active_zones | saved_7000_active_zones)
                        == 0
                        && state.cached_brightness.or(saved_brightness).unwrap_or(0) == 0;
                    if front_off {
                        let stop_fx = [0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                        self.hid.send_feature_report(&dev.path, &stop_fx)?;
                        state.base_7000_static_primed = false;
                    }
                    self.hid.send_feature_report(&dev.path, &off_logo)?;
                    state.lid_logo_active = false;
                    state.lightbar_7000_active_zones |= saved_7000_active_zones;
                    if front_off {
                        self.set_lightbar_ec_power_locked(state, false)?;
                    }
                }
                return Ok(());
            }
            if self.ec_lid_logo_hook.is_none() {
                return Err(LightingError::Unavailable);
            }
            if enabled && brightness > 0 {
                let turned_on_ec = state.last_ec_lightbar_power != Some(true);
                self.ensure_lightbar_ec_power_on(state)?;
                let lb_level = Self::scale_lightbar_7001_brightness(u32::from(brightness));
                let set_col = [0x14, 0x03, 0x01, rgb.r, rgb.g, rgb.b, 0x00, 0x00];
                let apply = [0x08, 0x23, 0x01, 0x01, lb_level, 0x01, 0x00, 0x00];
                let was_z3_powered = state.lightbar_7001_zone3_powered;
                let res = self
                    .ensure_7001_zone3_power_on(state, dev)
                    .and_then(|()| self.hid.send_feature_report(&dev.path, &set_col))
                    .and_then(|()| self.hid.send_feature_report(&dev.path, &apply))
                    .and_then(|()| {
                        if let Some(ref hook) = self.ec_lid_logo_hook {
                            hook(true, rgb, brightness)?;
                        }
                        Ok(())
                    });
                if let Err(err) = res {
                    state.lightbar_7001_zone3_powered &= was_z3_powered;
                    if turned_on_ec
                        && !(state.lid_logo_active || saved_lid_logo_active)
                        && !(state.lightbar_7001_powered || saved_z2_powered)
                        && !(state.lightbar_7001_zone2_active || saved_z2_active)
                    {
                        self.rollback_ec_power(state);
                    }
                    return Err(err);
                }
                state.lid_logo_active = true;
                state.lightbar_7001_zone2_active |= saved_z2_active;
                if state.cached_7001_zone2_colors.is_none() {
                    state.cached_7001_zone2_colors = saved_z2_colors;
                }
            } else {
                let was_z2_powered = state.lightbar_7001_powered
                    || state.lightbar_7001_zone2_active
                    || saved_z2_powered;
                let z2_colors_opt = state.cached_7001_zone2_colors.or(saved_z2_colors);
                let eff_brightness = state.cached_brightness.or(saved_brightness);
                let reset = [0x12, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00];
                let stop_fx = [0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                let clear_z3 = [0x08, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00];
                let pwr_off = [0x1A, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01];
                self.hid.send_feature_report(&dev.path, &reset)?;
                self.hid.send_feature_report(&dev.path, &stop_fx)?;
                self.protocol_delay(ITE_7001_STOP_FX_DELAY);
                // `0x08 0x05` extinguishes Zone 2 as a side effect and resets active FX state.
                state.lightbar_7001_powered = false;
                state.lightbar_7001_zone2_active = false;
                state.lightbar_7001_zone3_powered = false;
                let z3_off_err = self
                    .hid
                    .send_feature_report(&dev.path, &clear_z3)
                    .and_then(|()| self.hid.send_feature_report(&dev.path, &pwr_off))
                    .err();
                if z3_off_err.is_none() {
                    state.lid_logo_active = false;
                }
                let hook_err = self
                    .ec_lid_logo_hook
                    .as_ref()
                    .and_then(|hook| hook(false, RgbColor::BLACK, 0).err());
                let attach_hook_err = |err: LightingError, h_err: LightingError| match err {
                    LightingError::Io(io_err) if io_err.raw_os_error().is_some() => {
                        eprintln!(
                            "ucc-lighting: ec_lid_logo_hook error during recovery ({io_err}): {h_err}"
                        );
                        LightingError::Io(io_err)
                    }
                    LightingError::Io(io_err) => LightingError::Io(std::io::Error::new(
                        io_err.kind(),
                        format!("{io_err}; ec_lid_logo_hook error: {h_err}"),
                    )),
                    LightingError::WriteFailed(msg) => {
                        LightingError::WriteFailed(format!("{msg}; ec_lid_logo_hook error: {h_err}"))
                    }
                    other => {
                        eprintln!(
                            "ucc-lighting: ec_lid_logo_hook error during recovery ({other}): {h_err}"
                        );
                        other
                    }
                };
                let mut restored_z2 = false;
                if eff_brightness.is_none_or(|b| b > 0) && was_z2_powered {
                    if let Some(z2_colors) = z2_colors_opt {
                        if z2_colors.iter().any(|&c| c != RgbColor::BLACK) {
                            let lb_level = Self::limit_lightbar_7001_brightness_with_percent(
                                eff_brightness
                                    .map(Self::scale_lightbar_7001_brightness)
                                    .unwrap_or(100),
                                &z2_colors,
                                self.lightbar_power_limit_percent(),
                            );
                            if lb_level > 0 {
                                if let Err(err) = self.ensure_lightbar_ec_power_on(state) {
                                    let primary = z3_off_err.unwrap_or(err);
                                    return Err(match hook_err {
                                        Some(h_err) => attach_hook_err(primary, h_err),
                                        None => primary,
                                    });
                                }
                                let z2_res = (|| -> Result<(), LightingError> {
                                    self.ensure_7001_zone2_power_on(state, dev)?;
                                    for (idx, c) in z2_colors.iter().enumerate() {
                                        let slot = (idx + 1) as u8;
                                        let pkt = [0x14, 0x02, slot, c.r, c.g, c.b, 0x00, 0x00];
                                        self.hid.send_feature_report(&dev.path, &pkt)?;
                                    }
                                    let apply =
                                        [0x08, 0x22, 0x01, 0x01, lb_level, 0x01, 0x00, 0x00];
                                    self.hid.send_feature_report(&dev.path, &apply)?;
                                    Ok(())
                                })();
                                if let Err(err) = z2_res {
                                    state.lightbar_7001_powered = false;
                                    self.rollback_ec_power(state);
                                    let primary = z3_off_err.unwrap_or(err);
                                    return Err(match hook_err {
                                        Some(h_err) => attach_hook_err(primary, h_err),
                                        None => primary,
                                    });
                                }
                                state.lightbar_7001_zone2_active = true;
                                state.cached_7001_zone2_colors = Some(z2_colors);
                                if state.cached_brightness.is_none() {
                                    state.cached_brightness = saved_brightness;
                                }
                                restored_z2 = true;
                            }
                        }
                    }
                }
                if !restored_z2 {
                    if let Err(err) = self.set_lightbar_ec_power_locked(state, false) {
                        let primary = z3_off_err.unwrap_or(err);
                        return Err(match hook_err {
                            Some(h_err) => attach_hook_err(primary, h_err),
                            None => primary,
                        });
                    }
                }
                if let Some(err) = z3_off_err {
                    return Err(match hook_err {
                        Some(h_err) => attach_hook_err(err, h_err),
                        None => err,
                    });
                }
                if let Some(err) = hook_err {
                    return Err(err);
                }
            }
            Ok(())
        })
    }

    /// Writes individual per-zone RGB colors to Lightbar zones (`048D:7001` Zone 2 or `048D:7000` topology).
    pub fn write_lightbar_zones(&self, zone_colors: &[RgbColor]) -> Result<(), LightingError> {
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let saved_7001_powered = state.lightbar_7001_powered || state.lightbar_7001_zone2_active;
        let saved_7001_zone2_colors = state.cached_7001_zone2_colors;
        let saved_7000_active_zones = state.lightbar_7000_active_zones;
        let saved_lid_logo_active = state.lid_logo_active;
        let saved_brightness = state.cached_brightness;
        self.with_cached_device_retry(&mut *state, |state, dev| {
            if dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_4ZONE {
                let max_zones = LIGHTBAR_FRONT_ZONES;
                if zone_colors.is_empty() || zone_colors.len() > max_zones {
                    return Err(LightingError::InvalidConfig(format!(
                        "Lightbar zone count {} out of range 1..={max_zones}",
                        zone_colors.len()
                    )));
                }
                let mut effective_colors = state
                    .cached_7001_zone2_colors
                    .or(saved_7001_zone2_colors)
                    .unwrap_or(if zone_colors.len() < LIGHTBAR_FRONT_ZONES {
                        [RgbColor::WHITE; LIGHTBAR_FRONT_ZONES]
                    } else {
                        [RgbColor::BLACK; LIGHTBAR_FRONT_ZONES]
                    });
                for (dst, &src) in effective_colors.iter_mut().zip(zone_colors.iter()) {
                    *dst = src;
                }
                let any_non_black = effective_colors.iter().any(|&c| c != RgbColor::BLACK);
                let turned_on_ec = any_non_black && state.last_ec_lightbar_power != Some(true);
                let was_7001_powered = state.lightbar_7001_powered;
                if any_non_black {
                    self.ensure_lightbar_ec_power_on(state)?;
                }
                let effective_brightness = state.cached_brightness.or(saved_brightness);
                let lb_level = Self::limit_lightbar_7001_brightness_with_percent(
                    effective_brightness
                        .map(Self::scale_lightbar_7001_brightness)
                        .unwrap_or(100),
                    &effective_colors,
                    self.lightbar_power_limit_percent(),
                );
                let io_res = (|| -> Result<(), LightingError> {
                    if any_non_black {
                        self.ensure_7001_zone2_power_on(state, dev)?;
                    }
                    for (idx, rgb) in zone_colors.iter().enumerate() {
                        let slot = (idx + 1) as u8;
                        let packet = [0x14, 0x02, slot, rgb.r, rgb.g, rgb.b, 0x00, 0x00];
                        self.hid.send_feature_report(&dev.path, &packet)?;
                    }
                    if lb_level > 0
                        && (any_non_black || state.lightbar_7001_powered || saved_7001_powered)
                    {
                        let apply = [0x08, 0x22, 0x01, 0x01, lb_level, 0x01, 0x00, 0x00];
                        self.hid.send_feature_report(&dev.path, &apply)?;
                    }
                    Ok(())
                })();
                if let Err(err) = io_res {
                    state.lightbar_7001_powered &= was_7001_powered;
                    if turned_on_ec
                        && !(state.lid_logo_active || saved_lid_logo_active)
                        && !(was_7001_powered || saved_7001_powered)
                        && effective_brightness.unwrap_or(0) == 0
                    {
                        self.rollback_ec_power(state);
                    }
                    return Err(err);
                }
                state.cached_7001_zone2_colors = Some(effective_colors);
                if state.cached_brightness.is_none() {
                    state.cached_brightness = saved_brightness;
                }
                if lb_level > 0 {
                    state.lightbar_7001_zone2_active = any_non_black;
                } else if !any_non_black {
                    state.lightbar_7001_zone2_active = false;
                }
                return Ok(());
            }

            let mask = self.ite7000_mask_once(state, dev);
            let (topology, max_zones) = mask.zones();
            if zone_colors.is_empty() || zone_colors.len() > max_zones {
                return Err(LightingError::InvalidConfig(format!(
                    "Lightbar zone count {} out of range 1..={max_zones}",
                    zone_colors.len()
                )));
            }
            let any_non_black = zone_colors.iter().any(|&c| c != RgbColor::BLACK);
            let turned_on_ec = any_non_black && state.last_ec_lightbar_power != Some(true);
            if any_non_black {
                self.ensure_lightbar_ec_power_on(state)?;
            }
            let level = state
                .cached_brightness
                .or(saved_brightness)
                .map(Self::scale_keyboard_brightness)
                .unwrap_or(ITE_KEYBOARD_MAX_HW_BRIGHTNESS);
            let mut updated_front_zones =
                state.lightbar_7000_active_zones | saved_7000_active_zones;
            let mut logo_written: Option<bool> = None;
            let io_res = (|| -> Result<(), LightingError> {
                for (zone, rgb) in topology[..max_zones].iter().zip(zone_colors.iter()) {
                    let packet = [
                        0x14,
                        zone.color_flag(),
                        0x01,
                        rgb.r,
                        rgb.g,
                        rgb.b,
                        0x00,
                        0x00,
                    ];
                    self.hid.send_feature_report(&dev.path, &packet)?;
                    let is_on = *rgb != RgbColor::BLACK;
                    match *zone {
                        Ite7000Zone::Logo => logo_written = Some(is_on),
                        Ite7000Zone::Hinge => {
                            if is_on {
                                updated_front_zones |= 0b01;
                            } else {
                                updated_front_zones &= !0b01;
                            }
                        }
                        Ite7000Zone::Base => {
                            if is_on {
                                updated_front_zones |= 0b10;
                            } else {
                                updated_front_zones &= !0b10;
                            }
                        }
                    }
                }
                if level > 0 {
                    let mut base_activated = false;
                    for (zone, rgb) in topology[..max_zones].iter().zip(zone_colors.iter()) {
                        let effective_7000_active =
                            state.lightbar_7000_active_zones | saved_7000_active_zones;
                        let zone_was_active = match *zone {
                            Ite7000Zone::Hinge => (effective_7000_active & 0b01) != 0,
                            Ite7000Zone::Base => (effective_7000_active & 0b10) != 0,
                            Ite7000Zone::Logo => state.lid_logo_active || saved_lid_logo_active,
                        };
                        if *rgb != RgbColor::BLACK || zone_was_active {
                            let apply = [
                                0x08,
                                zone.effect_ctrl(),
                                0x01,
                                0x01,
                                level,
                                0x01,
                                0x00,
                                0x00,
                            ];
                            self.hid.send_feature_report(&dev.path, &apply)?;
                            if *zone == Ite7000Zone::Base
                                && *rgb != RgbColor::BLACK
                                && !state.base_7000_static_primed
                            {
                                base_activated = true;
                            }
                        }
                    }
                    if base_activated {
                        self.protocol_delay(ITE_7000_BASE_REPEAT_DELAY);
                        let base_repeat = [
                            0x08,
                            Ite7000Zone::Base.effect_ctrl(),
                            0x01,
                            0x01,
                            level,
                            0x01,
                            0x00,
                            0x00,
                        ];
                        self.hid.send_feature_report(&dev.path, &base_repeat)?;
                        state.base_7000_static_primed = true;
                    }
                }
                Ok(())
            })();
            if let Err(err) = io_res {
                if turned_on_ec
                    && !(state.lid_logo_active || saved_lid_logo_active)
                    && (state.lightbar_7000_active_zones | saved_7000_active_zones) == 0
                    && state.cached_brightness.or(saved_brightness).unwrap_or(0) == 0
                {
                    self.rollback_ec_power(state);
                }
                return Err(err);
            }
            if level > 0 {
                if let Some(logo_active) = logo_written {
                    state.lid_logo_active = logo_active;
                }
                state.lightbar_7000_active_zones = updated_front_zones;
            } else if updated_front_zones == 0 {
                // Only 0x14 color registers were staged while brightness == 0; no 0x08 apply/off
                // packet was transmitted, so never mark front zones active or clear an
                // independently lit lid logo.
                state.lightbar_7000_active_zones = 0;
            }
            let logo_still_active =
                state.lid_logo_active || (logo_written.is_none() && saved_lid_logo_active);
            if !any_non_black
                && !logo_still_active
                && state.lightbar_7000_active_zones == 0
                && state.cached_brightness.or(saved_brightness).unwrap_or(0) == 0
            {
                self.set_lightbar_ec_power_locked(state, false)?;
            }
            Ok(())
        })
    }

    /// Writes the lid logo LED color on ITE `048D:7000` controllers with `Logo` topology.
    ///
    /// Returns [`LightingError::Unavailable`] if no Lightbar controller is present, if the
    /// attached controller is `048D:7001`, or if `048D:7000` does not report a `Logo` zone.
    pub fn write_lid_logo_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let saved_7000_active_zones = state.lightbar_7000_active_zones;
        let saved_brightness = state.cached_brightness;
        let saved_lid_logo_active = state.lid_logo_active;
        self.with_cached_device_retry(&mut *state, |state, dev| {
            self.send_lid_logo_color_for(
                state,
                dev,
                rgb,
                saved_7000_active_zones,
                saved_brightness,
                saved_lid_logo_active,
            )
        })
    }

    /// Applies a native hardware effect on ITE `048D:600B` (`PerKey126`) or `048D:CE00` (`FourZone`).
    pub fn write_keyboard_effect(&self, spec: &HwEffectSpec) -> Result<(), LightingError> {
        let mut state = self.keyboard.lock().unwrap_or_else(|e| e.into_inner());
        if spec.code == 0 || spec.code == 0x33 {
            return Err(LightingError::InvalidConfig(format!(
                "Invalid keyboard hardware effect code 0x{:02X}",
                spec.code
            )));
        }
        let level = Self::scale_keyboard_brightness(u32::from(spec.brightness));
        let speed_raw = ite_speed_level_to_raw(spec.speed.saturating_sub(1).min(4), false);
        let color_arg = if spec.cycle { 0x08 } else { 0x01 };
        let hw_dir = match spec.direction {
            0 => 1,
            1 => 2,
            2 => 3,
            3 => 4,
            _ => 0,
        };
        let slots: usize = if spec.cycle { 7 } else { 1 };
        self.with_cached_device_retry(&mut *state, |state, dev| {
            if level == 0 {
                let off = [0x08, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                return self.hid.send_feature_report(&dev.path, &off);
            }
            if matches!(
                self.keyboard_kind_for(state, dev),
                IteKeyboardKind::FourZone
            ) {
                let stop_fx = [0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                let reset_fx = [0x08, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                self.hid.send_feature_report(&dev.path, &stop_fx)?;
                self.hid.send_feature_report(&dev.path, &reset_fx)?;
                self.protocol_delay(ITE_CE00_STOP_RESET_DELAY);
            }
            for (idx, c) in spec.palette.iter().take(slots).enumerate() {
                let pkt = [0x14, 0x00, (idx + 1) as u8, c.r, c.g, c.b, 0x00, 0x00];
                self.hid.send_feature_report(&dev.path, &pkt)?;
            }
            let apply = [
                0x08, 0x02, spec.code, speed_raw, level, color_arg, hw_dir, 0x00,
            ];
            self.hid.send_feature_report(&dev.path, &apply)
        })?;
        state.cached_brightness = Some(u32::from(spec.brightness));
        Ok(())
    }

    /// Applies a native hardware effect (`Ite7001Effect`) to the front lightbar (`is_logo = false`,
    /// Zone 2 `0x22`) or lid logo (`is_logo = true`, Zone 3 `0x23`) on `048D:7001` / `048D:7000`.
    pub fn write_lightbar_effect(
        &self,
        is_logo: bool,
        spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        let Some(effect) = Ite7001Effect::from_code(spec.code) else {
            return Err(LightingError::InvalidConfig(format!(
                "Unsupported lightbar hardware effect code 0x{:02X} (expected 1..=6)",
                spec.code
            )));
        };
        if spec.brightness == 0 {
            return if is_logo {
                self.write_lid_logo(false, RgbColor::BLACK, 0)
            } else {
                self.write_lightbar_brightness(0)
            };
        }
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let saved_z2_active = state.lightbar_7001_zone2_active;
        let saved_z2_powered = state.lightbar_7001_powered || saved_z2_active;
        let saved_z2_colors = state.cached_7001_zone2_colors;
        let saved_brightness = state.cached_brightness;
        let saved_lid_logo_active = state.lid_logo_active;
        let speed_raw = ite_speed_level_to_raw(spec.speed.saturating_sub(1).min(4), is_logo);
        let color_arg = if spec.cycle { 0x08 } else { 0x01 };
        let hw_dir = match spec.direction {
            0 => 1,
            1 => 2,
            2 => 3,
            3 => 4,
            _ => 0,
        };
        let slots: usize = if spec.cycle { 7 } else { 1 };
        self.with_cached_device_retry(&mut *state, |state, dev| {
            if dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_5ZONE {
                let mask = self.ite7000_mask_once(state, dev);
                if is_logo && !mask.has_logo() {
                    return Err(LightingError::Unavailable);
                }
                self.ensure_lightbar_ec_power_on(state)?;
                let zone = if is_logo {
                    Ite7000Zone::Logo
                } else {
                    Ite7000Zone::Base
                };
                let level = Self::scale_keyboard_brightness(u32::from(spec.brightness));
                for (idx, c) in spec.palette.iter().take(slots).enumerate() {
                    let pkt = [
                        0x14,
                        zone.color_flag(),
                        (idx + 1) as u8,
                        c.r,
                        c.g,
                        c.b,
                        0x00,
                        0x00,
                    ];
                    self.hid.send_feature_report(&dev.path, &pkt)?;
                }
                let apply = [
                    0x08,
                    zone.effect_ctrl(),
                    effect as u8,
                    speed_raw,
                    level,
                    color_arg,
                    hw_dir,
                    0x00,
                ];
                self.hid.send_feature_report(&dev.path, &apply)?;
                if is_logo {
                    state.lid_logo_active = true;
                } else {
                    state.cached_brightness = Some(u32::from(spec.brightness));
                    state.lightbar_7000_active_zones |= Ite7000ZoneMask::BASE;
                }
                return Ok(());
            }
            if is_logo && self.ec_lid_logo_hook.is_none() {
                return Err(LightingError::Unavailable);
            }
            self.ensure_lightbar_ec_power_on(state)?;
            // Mandatory Stop FX (0x08 0x05) + >= 20 ms delay on 048D:7001 FW 31.05 before
            // switching hardware effects to prevent USB WDT reset (ENODEV).
            let stop_fx = [0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
            self.hid.send_feature_report(&dev.path, &stop_fx)?;
            self.protocol_delay(ITE_7001_STOP_FX_DELAY);
            state.lightbar_7001_powered = false;
            state.lightbar_7001_zone2_active = false;
            state.lightbar_7001_zone3_powered = false;
            state.lid_logo_active = false;

            let zone_id: u8 = if is_logo { 0x03 } else { 0x02 };
            let zone_ctrl: u8 = if is_logo { 0x23 } else { 0x22 };
            if is_logo {
                self.ensure_7001_zone3_power_on(state, dev)?;
            } else {
                self.ensure_7001_zone2_power_on(state, dev)?;
            }
            for (idx, c) in spec.palette.iter().take(slots).enumerate() {
                let pkt = [0x14, zone_id, (idx + 1) as u8, c.r, c.g, c.b, 0x00, 0x00];
                self.hid.send_feature_report(&dev.path, &pkt)?;
            }
            let raw_level = Self::scale_lightbar_7001_brightness(u32::from(spec.brightness));
            let lb_level = if is_logo {
                raw_level
            } else {
                Self::limit_lightbar_7001_brightness_with_percent(
                    raw_level,
                    &spec.palette[..slots],
                    self.lightbar_power_limit_percent(),
                )
            };
            let pkt = build_7001_effect_packet(
                zone_ctrl, effect, speed_raw, lb_level, color_arg, hw_dir, false,
            )?;
            self.hid.send_feature_report(&dev.path, &pkt)?;
            if is_logo {
                if let Some(ref hook) = self.ec_lid_logo_hook {
                    hook(true, spec.palette[0], spec.brightness)?;
                }
                state.lid_logo_active = true;
                // Restore Zone 2 front bar if Stop FX extinguished an active front lightbar.
                if saved_z2_powered && saved_brightness.is_none_or(|b| b > 0) {
                    if let Some(z2_colors) = saved_z2_colors {
                        if z2_colors.iter().any(|&c| c != RgbColor::BLACK) {
                            let z2_level = Self::limit_lightbar_7001_brightness_with_percent(
                                saved_brightness
                                    .map(Self::scale_lightbar_7001_brightness)
                                    .unwrap_or(100),
                                &z2_colors,
                                self.lightbar_power_limit_percent(),
                            );
                            if z2_level > 0 && self.ensure_7001_zone2_power_on(state, dev).is_ok() {
                                let mut ok = true;
                                for (idx, c) in z2_colors.iter().enumerate() {
                                    let p = [0x14, 0x02, (idx + 1) as u8, c.r, c.g, c.b, 0, 0];
                                    if self.hid.send_feature_report(&dev.path, &p).is_err() {
                                        ok = false;
                                        break;
                                    }
                                }
                                if ok {
                                    let apply_z2 = [0x08, 0x22, 0x01, 0x01, z2_level, 0x01, 0, 0];
                                    if self.hid.send_feature_report(&dev.path, &apply_z2).is_ok() {
                                        state.lightbar_7001_zone2_active = true;
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                state.lightbar_7001_zone2_active = true;
                state.cached_brightness = Some(u32::from(spec.brightness));
                state.lid_logo_active = saved_lid_logo_active;
            }
            Ok(())
        })
    }

    fn send_flash_feature_report(&self, path: &str, report: &[u8]) -> Result<(), LightingError> {
        self.protocol_delay(ITE_FLASH_PRE_DELAY);
        let res = self.hid.send_feature_report(path, report);
        self.protocol_delay(ITE_FLASH_POST_DELAY);
        res
    }

    /// Reads the current ITE `0x88` (Get Effect) register from the keyboard HID controller.
    pub fn read_keyboard_hw_effect(&self) -> Result<Option<HwEffectReadback>, LightingError> {
        let mut state = self.keyboard.lock().unwrap_or_else(|e| e.into_inner());
        match self.with_cached_device_retry(&mut *state, |_state, dev| {
            let probe = [0x88, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
            self.hid.send_feature_report(&dev.path, &probe)?;
            let resp = self.hid.get_feature_report(&dev.path, 8)?;
            if resp.len() < 8 {
                return Err(LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated ITE 0x88 keyboard effect readback response",
                )));
            }
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&resp[..8]);
            HwEffectReadback::from_raw(raw).ok_or_else(|| {
                LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "unexpected ITE 0x88 keyboard effect readback header 0x{:02X}",
                        raw[0]
                    ),
                ))
            })
        }) {
            Ok(rb) => Ok(Some(rb)),
            Err(LightingError::Unavailable) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Reads the current ITE `0x88` (Get Effect) register from the lightbar HID controller.
    pub fn read_lightbar_hw_effect(&self) -> Result<Option<HwEffectReadback>, LightingError> {
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        match self.with_cached_device_retry(&mut *state, |_state, dev| {
            let probe = [0x88, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
            self.hid.send_feature_report(&dev.path, &probe)?;
            let resp = self.hid.get_feature_report(&dev.path, 8)?;
            if resp.len() < 8 {
                return Err(LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated ITE 0x88 lightbar effect readback response",
                )));
            }
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&resp[..8]);
            HwEffectReadback::from_raw(raw).ok_or_else(|| {
                LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "unexpected ITE 0x88 lightbar effect readback header 0x{:02X}",
                        raw[0]
                    ),
                ))
            })
        }) {
            Ok(rb) => Ok(Some(rb)),
            Err(LightingError::Unavailable) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Commits a pre-OS welcome/boot animation into ITE keyboard MCU Flash (`048D:600B` / `048D:CE00`).
    ///
    /// Sends `0x14` palette slots (`save = 1`), `0x08` with `ctrl = 0x03` (Welcome) and `save = 1`,
    /// and `0x1A` (`enable`, `timeout`, `save = 1`) with mandatory `100 ms` pre / `120 ms` post delays.
    pub fn save_keyboard_boot_effect(
        &self,
        enabled: bool,
        timeout: u8,
        spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        if spec.code == 0 || spec.code == 0x33 {
            return Err(LightingError::InvalidConfig(format!(
                "Invalid keyboard boot effect code 0x{:02X} (must be a native MCU effect)",
                spec.code
            )));
        }
        let mut state = self.keyboard.lock().unwrap_or_else(|e| e.into_inner());
        let level = Self::scale_keyboard_brightness(u32::from(spec.brightness));
        let speed_raw = ite_speed_level_to_raw(spec.speed.saturating_sub(1).min(4), false);
        let color_arg = if spec.cycle { 0x08 } else { 0x01 };
        let hw_dir = match spec.direction {
            0 => 1,
            1 => 2,
            2 => 3,
            3 => 4,
            _ => 0,
        };
        let slots: usize = if spec.cycle { 7 } else { 1 };
        let effective_timeout = if enabled { timeout.clamp(1, 30) } else { 0 };
        self.with_cached_device_retry(&mut *state, |_state, dev| {
            if enabled && level > 0 {
                for (idx, c) in spec.palette.iter().take(slots).enumerate() {
                    let pkt = [0x14, 0x00, (idx + 1) as u8, c.r, c.g, c.b, 0x00, 0x01];
                    self.send_flash_feature_report(&dev.path, &pkt)?;
                }
                let welcome_apply = [
                    0x08, 0x03, spec.code, speed_raw, level, color_arg, hw_dir, 0x01,
                ];
                self.send_flash_feature_report(&dev.path, &welcome_apply)?;
            }
            let welcome_ctrl = [
                0x1A,
                0x00,
                u8::from(enabled && level > 0),
                if enabled && level > 0 {
                    effective_timeout
                } else {
                    0
                },
                0x00,
                0x00,
                0x00,
                0x01,
            ];
            self.send_flash_feature_report(&dev.path, &welcome_ctrl)
        })
    }

    /// Commits a pre-OS welcome/boot animation into ITE `048D:7001` / `048D:7000` MCU Flash.
    ///
    /// Enforces `Stop FX` (`0x08 0x05`) + `20 ms`, then writes `0x1A`, `0x14` palette slots, and
    /// `0x08` effect with `save = 1` and `100 ms` pre / `120 ms` post Flash commit delays.
    pub fn save_lightbar_boot_effect(
        &self,
        is_logo: bool,
        enabled: bool,
        timeout: u8,
        spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        let Some(effect) = Ite7001Effect::from_code(spec.code) else {
            return Err(LightingError::InvalidConfig(format!(
                "Unsupported lightbar boot effect code 0x{:02X} (expected 1..=6)",
                spec.code
            )));
        };
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let saved_z2_active = state.lightbar_7001_zone2_active;
        let saved_z2_powered = state.lightbar_7001_powered || saved_z2_active;
        let saved_z2_colors = state.cached_7001_zone2_colors;
        let saved_brightness = state.cached_brightness;
        let speed_raw = ite_speed_level_to_raw(spec.speed.saturating_sub(1).min(4), is_logo);
        let color_arg = if spec.cycle { 0x08 } else { 0x01 };
        let hw_dir = match spec.direction {
            0 => 1,
            1 => 2,
            2 => 3,
            3 => 4,
            _ => 0,
        };
        let slots: usize = if spec.cycle { 7 } else { 1 };
        let active = enabled && spec.brightness > 0;
        let effective_timeout = if active { timeout.clamp(1, 30) } else { 0 };
        self.with_cached_device_retry(&mut *state, |state, dev| {
            if dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_5ZONE {
                let mask = self.ite7000_mask_once(state, dev);
                if is_logo && !mask.has_logo() {
                    return Err(LightingError::Unavailable);
                }
                let zone = if is_logo {
                    Ite7000Zone::Logo
                } else {
                    Ite7000Zone::Base
                };
                if active {
                    let level = Self::scale_keyboard_brightness(u32::from(spec.brightness));
                    for (idx, c) in spec.palette.iter().take(slots).enumerate() {
                        let pkt = [
                            0x14,
                            zone.color_flag(),
                            (idx + 1) as u8,
                            c.r,
                            c.g,
                            c.b,
                            0x00,
                            0x01,
                        ];
                        self.send_flash_feature_report(&dev.path, &pkt)?;
                    }
                    let apply = [
                        0x08,
                        zone.effect_ctrl(),
                        effect as u8,
                        speed_raw,
                        level,
                        color_arg,
                        hw_dir,
                        0x01,
                    ];
                    self.send_flash_feature_report(&dev.path, &apply)?;
                } else {
                    let off = [0x08, 0x01, zone.color_flag(), 0x00, 0x00, 0x00, 0x00, 0x01];
                    self.send_flash_feature_report(&dev.path, &off)?;
                }
                return Ok(());
            }
            if is_logo && self.ec_lid_logo_hook.is_none() {
                return Err(LightingError::Unavailable);
            }
            self.ensure_lightbar_ec_power_on(state)?;
            let stop_fx = [0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
            self.hid.send_feature_report(&dev.path, &stop_fx)?;
            self.protocol_delay(ITE_7001_STOP_FX_DELAY);
            state.lightbar_7001_powered = false;
            state.lightbar_7001_zone2_active = false;
            state.lightbar_7001_zone3_powered = false;
            state.lid_logo_active = false;

            let zone_id: u8 = if is_logo { 0x03 } else { 0x02 };
            let zone_ctrl: u8 = if is_logo { 0x23 } else { 0x22 };
            let ctrl_1a = [
                0x1A,
                zone_id,
                u8::from(active),
                effective_timeout,
                0x00,
                0x00,
                0x00,
                0x01,
            ];
            self.send_flash_feature_report(&dev.path, &ctrl_1a)?;
            if active {
                for (idx, c) in spec.palette.iter().take(slots).enumerate() {
                    let pkt = [0x14, zone_id, (idx + 1) as u8, c.r, c.g, c.b, 0x00, 0x01];
                    self.send_flash_feature_report(&dev.path, &pkt)?;
                }
                let raw_level = Self::scale_lightbar_7001_brightness(u32::from(spec.brightness));
                let lb_level = if is_logo {
                    raw_level
                } else {
                    Self::limit_lightbar_7001_brightness_with_percent(
                        raw_level,
                        &spec.palette[..slots],
                        self.lightbar_power_limit_percent(),
                    )
                };
                let pkt = build_7001_effect_packet(
                    zone_ctrl, effect, speed_raw, lb_level, color_arg, hw_dir, true,
                )?;
                self.send_flash_feature_report(&dev.path, &pkt)?;
                if is_logo {
                    if let Some(ref hook) = self.ec_lid_logo_hook {
                        hook(true, spec.palette[0], spec.brightness)?;
                    }
                    state.lightbar_7001_zone3_powered = true;
                    state.lid_logo_active = true;
                } else {
                    state.lightbar_7001_powered = true;
                    state.lightbar_7001_zone2_active = true;
                    state.cached_brightness = Some(u32::from(spec.brightness));
                }
            } else {
                let off_pkt = build_7001_zone_off_packet(zone_ctrl, true)?;
                self.send_flash_feature_report(&dev.path, &off_pkt)?;
                if is_logo {
                    if let Some(ref hook) = self.ec_lid_logo_hook {
                        hook(false, RgbColor::BLACK, 0)?;
                    }
                    state.lightbar_7001_zone3_powered = false;
                    state.lid_logo_active = false;
                } else {
                    state.lightbar_7001_powered = false;
                    state.lightbar_7001_zone2_active = false;
                }
            }
            if is_logo && saved_z2_powered && saved_brightness.is_none_or(|b| b > 0) {
                if let Some(z2_colors) = saved_z2_colors {
                    if z2_colors.iter().any(|&c| c != RgbColor::BLACK) {
                        let z2_level = Self::limit_lightbar_7001_brightness_with_percent(
                            saved_brightness
                                .map(Self::scale_lightbar_7001_brightness)
                                .unwrap_or(100),
                            &z2_colors,
                            self.lightbar_power_limit_percent(),
                        );
                        if z2_level > 0 && self.ensure_7001_zone2_power_on(state, dev).is_ok() {
                            let mut ok = true;
                            for (idx, c) in z2_colors.iter().enumerate() {
                                let p = [0x14, 0x02, (idx + 1) as u8, c.r, c.g, c.b, 0, 0];
                                if self.hid.send_feature_report(&dev.path, &p).is_err() {
                                    ok = false;
                                    break;
                                }
                            }
                            if ok {
                                let apply_z2 = [0x08, 0x22, 0x01, 0x01, z2_level, 0x01, 0, 0];
                                if self.hid.send_feature_report(&dev.path, &apply_z2).is_ok() {
                                    state.lightbar_7001_zone2_active = true;
                                }
                            }
                        }
                    }
                }
            }
            if !active
                && !state.lightbar_7001_zone2_active
                && !state.lightbar_7001_zone3_powered
                && !state.lid_logo_active
            {
                self.ensure_lightbar_ec_power_off(state)?;
            }
            Ok(())
        })
    }
}

impl LightingTransport for UniwillHidTransport {
    fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
        let mut state = self.keyboard.lock().unwrap_or_else(|e| e.into_inner());
        let prev_path = state
            .cached_dev
            .as_ref()
            .and_then(|o| o.as_ref())
            .map(|d| d.path.clone());
        let prev_kind = state.cached_kind;
        state.invalidate();
        let (dev, new_epoch) = self.find_device(&ITE_KEYBOARD_PRODUCT_IDS)?;
        let dev = dev.map(Arc::new);
        let Some(dev) = dev else {
            if !state.ever_detected() {
                state.set_cached_dev(None, new_epoch, self);
            }
            state.cached_colors.clear();
            state.cached_brightness = None;
            return Ok(None);
        };
        state.set_cached_dev(Some(Arc::clone(&dev)), new_epoch, self);
        if prev_path.as_deref() != Some(dev.path.as_str()) || prev_kind != state.cached_kind {
            state.cached_colors.clear();
            state.cached_brightness = None;
        }
        let zones = match self.keyboard_kind_for(&mut state, &dev) {
            IteKeyboardKind::PerKey126 => 126,
            IteKeyboardKind::FourZone => 4,
        };
        Ok(Some(KeyboardCapabilities {
            zones,
            max_brightness: 255,
            max_red: 255,
            max_green: 255,
            max_blue: 255,
            led_ids: (0..zones as u32).collect(),
        }))
    }

    fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
        let mut state = self.keyboard.lock().unwrap_or_else(|e| e.into_inner());
        // Sysfs `buffer_input` is only needed to batch per-LED sysfs writes in `ite_8291.ko`.
        // Direct HID already uploads all rows/zones atomically in `write_keyboard_zones`; sending
        // command `0x09` (`SET_BRIGHTNESS`) here would overwrite hardware brightness to 0/1.
        let Some(_dev) = self.find_device_cached(&mut *state)? else {
            return Err(LightingError::Unavailable);
        };
        Ok(())
    }

    fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
        Ok(self
            .keyboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cached_brightness)
    }

    fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        let mut state = self.keyboard.lock().unwrap_or_else(|e| e.into_inner());
        // ITE 048D:600B / 048D:CE00 hardware brightness register accepts 0..=50.
        let level = Self::scale_keyboard_brightness(brightness);
        self.with_cached_device_retry(&mut *state, |state, dev| {
            let packet = if level == 0 {
                [0x08, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
            } else {
                match self.keyboard_kind_for(state, dev) {
                    IteKeyboardKind::PerKey126 => [0x08, 0x02, 0x33, 0x00, level, 0x00, 0x00, 0x00],
                    IteKeyboardKind::FourZone => [0x08, 0x02, 0x01, 0x00, level, 0x08, 0x00, 0x00],
                }
            };
            self.hid.send_feature_report(&dev.path, &packet)
        })?;
        state.cached_brightness = Some(brightness.min(255));
        Ok(())
    }

    fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError> {
        let mut state = self.keyboard.lock().unwrap_or_else(|e| e.into_inner());
        if colors.is_empty() {
            if self.find_device_cached(&mut *state)?.is_none() {
                return Err(LightingError::Unavailable);
            }
            state.cached_colors.clear();
            return Ok(());
        }
        let effective: std::borrow::Cow<'_, [RgbColor]> =
            if colors.len() >= state.cached_colors.len() {
                std::borrow::Cow::Borrowed(colors)
            } else {
                let mut merged = state.cached_colors.clone();
                merged[..colors.len()].copy_from_slice(colors);
                std::borrow::Cow::Owned(merged)
            };

        let level = match state.cached_brightness {
            Some(b) => Self::scale_keyboard_brightness(b),
            None => ITE_KEYBOARD_MAX_HW_BRIGHTNESS,
        };

        let active_zones = self.with_cached_device_retry(&mut *state, |state, dev| {
            match self.keyboard_kind_for(state, dev) {
                IteKeyboardKind::FourZone => {
                    // Per EC_04_LIGHTING_AND_HID.md §3.1: 4-zone 048D:CE00 (0xFF12) requires
                    // stop (0x08 0x05), reset (0x08 0x01), and a 30 ms delay before applying.
                    let stop_fx = [0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                    let reset_fx = [0x08, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                    let apply = [0x08, 0x02, 0x01, 0x00, level, 0x08, 0x00, 0x00];
                    self.hid.send_feature_report(&dev.path, &stop_fx)?;
                    let rollback = || {
                        if level > 0 {
                            if let Err(rb_err) = self.hid.send_feature_report(&dev.path, &apply) {
                                eprintln!(
                                    "ucc-lighting: 048D:CE00 rollback feature report failed: {rb_err}"
                                );
                            }
                        }
                    };
                    if let Err(err) = self.hid.send_feature_report(&dev.path, &reset_fx) {
                        rollback();
                        state.cached_colors.clear();
                        return Err(err);
                    }
                    self.protocol_delay(ITE_CE00_STOP_RESET_DELAY);
                    for (idx, c) in effective.iter().take(4).enumerate() {
                        let pkt = [0x14, 0x00, (idx + 1) as u8, c.r, c.g, c.b, 0x00, 0x00];
                        if let Err(err) = self.hid.send_feature_report(&dev.path, &pkt) {
                            rollback();
                            state.cached_colors.clear();
                            return Err(err);
                        }
                    }
                    if level > 0 {
                        if let Err(err) = self.hid.send_feature_report(&dev.path, &apply) {
                            state.cached_colors.clear();
                            return Err(err);
                        }
                    }
                    Ok(4usize)
                }
                IteKeyboardKind::PerKey126 => {
                    // ITE 8291r3 per-key matrix protocol: 6 rows x 21 columns.
                    // Each row is selected via 8-byte feature report `SET_ROW_INDEX` (`0x16 0x00 row ...`)
                    // followed by a 64-byte planar output report:
                    //   buf[0]       = 0x00 (pad)
                    //   buf[1..22]   = Blue  (21 cols)
                    //   buf[22..43]  = Green (21 cols)
                    //   buf[43..64]  = Red   (21 cols)
                    let mut rows = [[0u8; ITE_KEYBOARD_ROW_REPORT_LEN]; ITE_KEYBOARD_ROWS];
                    for (idx, c) in effective
                        .iter()
                        .take(ITE_KEYBOARD_ROWS * ITE_KEYBOARD_COLS)
                        .enumerate()
                    {
                        let row = idx / ITE_KEYBOARD_COLS;
                        let col = idx % ITE_KEYBOARD_COLS;
                        rows[row][1 + col] = c.b;
                        rows[row][1 + ITE_KEYBOARD_COLS + col] = c.g;
                        rows[row][1 + 2 * ITE_KEYBOARD_COLS + col] = c.r;
                    }
                    let rollback_rows = |cached_colors: &[RgbColor], rows_written: usize| -> bool {
                        if rows_written == 0 {
                            return true;
                        }
                        let full_cached_rows = cached_colors.len() / ITE_KEYBOARD_COLS;
                        let rollback_count = rows_written.min(full_cached_rows);
                        let mut full_rollback = rollback_count == rows_written;
                        if !full_rollback {
                            eprintln!(
                                "ucc-lighting: PerKey126 rollback incomplete: restoring {rollback_count} of {rows_written} written row(s) from {} cached color(s); clearing remaining written row(s)",
                                cached_colors.len()
                            );
                        }
                        let mut prev_rows =
                            [[0u8; ITE_KEYBOARD_ROW_REPORT_LEN]; ITE_KEYBOARD_ROWS];
                        for (idx, c) in cached_colors
                            .iter()
                            .take(rollback_count * ITE_KEYBOARD_COLS)
                            .enumerate()
                        {
                            let row = idx / ITE_KEYBOARD_COLS;
                            let col = idx % ITE_KEYBOARD_COLS;
                            prev_rows[row][1 + col] = c.b;
                            prev_rows[row][1 + ITE_KEYBOARD_COLS + col] = c.g;
                            prev_rows[row][1 + 2 * ITE_KEYBOARD_COLS + col] = c.r;
                        }
                        // Restore cached rows first, then zero any remaining written rows (e.g. cold-start).
                        for (prev_idx, prev_buf) in prev_rows[..rows_written].iter().enumerate() {
                            let sel = [0x16, 0x00, prev_idx as u8, 0, 0, 0, 0, 0];
                            if let Err(e) = self
                                .hid
                                .send_feature_report(&dev.path, &sel)
                                .and_then(|()| self.hid.send_output_report(&dev.path, prev_buf))
                            {
                                eprintln!("ucc-lighting: PerKey126 rollback failed: {e}");
                                full_rollback = false;
                            }
                        }
                        if full_rollback && level > 0 {
                            let cmd = [0x08, 0x02, 0x33, 0x00, level, 0, 0, 0];
                            if let Err(e) = self.hid.send_feature_report(&dev.path, &cmd) {
                                eprintln!("ucc-lighting: PerKey126 rollback failed: {e}");
                                full_rollback = false;
                            }
                        }
                        full_rollback
                    };
                    for (row_idx, row_buf) in rows.iter().enumerate() {
                        let select_row = [0x16, 0x00, row_idx as u8, 0x00, 0x00, 0x00, 0x00, 0x00];
                        let write_res = self
                            .hid
                            .send_feature_report(&dev.path, &select_row)
                            .and_then(|()| self.hid.send_output_report(&dev.path, row_buf));
                        if let Err(err) = write_res {
                            if !rollback_rows(&state.cached_colors, row_idx) {
                                state.cached_colors.clear();
                            }
                            return Err(err);
                        }
                    }
                    if level > 0 {
                        let commit_user = [0x08, 0x02, 0x33, 0x00, level, 0x00, 0x00, 0x00];
                        if let Err(err) = self.hid.send_feature_report(&dev.path, &commit_user) {
                            if !rollback_rows(&state.cached_colors, ITE_KEYBOARD_ROWS) {
                                state.cached_colors.clear();
                            }
                            return Err(err);
                        }
                    }
                    Ok(ITE_KEYBOARD_ROWS * ITE_KEYBOARD_COLS)
                }
            }
        })?;
        match effective {
            std::borrow::Cow::Borrowed(slice) => {
                state.cached_colors.clear();
                state
                    .cached_colors
                    .extend_from_slice(&slice[..slice.len().min(active_zones)]);
            }
            std::borrow::Cow::Owned(mut merged) => {
                merged.truncate(active_zones);
                state.cached_colors = merged;
            }
        }
        if state.cached_brightness.is_none() {
            state.cached_brightness = Some(255);
        }
        Ok(())
    }

    fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
        Ok(self
            .keyboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cached_colors
            .clone())
    }

    fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let prev_identity = state.last_device_identity.clone();
        let (dev, new_epoch) = self.find_device(&ITE_LIGHTBAR_PRODUCT_IDS)?;
        let dev = dev.map(Arc::new);
        let Some(dev) = dev else {
            state.invalidate();
            state.last_device_identity = None;
            if !state.ever_detected() {
                state.set_cached_dev(None, new_epoch, self);
            }
            state.clear_logical_state();
            return Ok(None);
        };
        let same_device = prev_identity
            .as_ref()
            .is_some_and(|(p, pid)| p == &dev.path && *pid == dev.product_id);
        // Always invalidate hardware power/probe latches so resume (`detect_lightbar`)
        // forces hardware re-power, while preserving logical active zone state for the same device.
        state.invalidate();
        if !same_device {
            state.clear_logical_state();
        }
        state.set_cached_dev(Some(Arc::clone(&dev)), new_epoch, self);
        let zones = if dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_5ZONE {
            self.ite7000_zones_for(&mut state, &dev, true).1.len()
        } else {
            LIGHTBAR_FRONT_ZONES
        };
        Ok(Some(LightbarCapabilities {
            zones,
            max_brightness: 255,
        }))
    }

    fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let saved_7001_powered = state.lightbar_7001_powered || state.lightbar_7001_zone2_active;
        let saved_7001_zone2_colors = state.cached_7001_zone2_colors;
        let saved_7000_active_zones = state.lightbar_7000_active_zones;
        let saved_lid_logo_active = state.lid_logo_active;
        let saved_brightness = state.cached_brightness;
        self.with_cached_device_retry(&mut *state, |state, dev| {
            if dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_4ZONE {
                let raw_level = Self::scale_lightbar_7001_brightness(brightness);
                let effective_colors = state
                    .cached_7001_zone2_colors
                    .or(saved_7001_zone2_colors)
                    .unwrap_or([RgbColor::WHITE; LIGHTBAR_FRONT_ZONES]);
                let lb_level = Self::limit_lightbar_7001_brightness_with_percent(
                    raw_level,
                    &effective_colors,
                    self.lightbar_power_limit_percent(),
                );
                if lb_level > 0 {
                    let turned_on_ec = state.last_ec_lightbar_power != Some(true);
                    let was_7001_powered = state.lightbar_7001_powered;
                    self.ensure_lightbar_ec_power_on(state)?;
                    let res = self.ensure_7001_zone2_power_on(state, dev).and_then(|()| {
                        let apply = [0x08, 0x22, 0x01, 0x01, lb_level, 0x01, 0x00, 0x00];
                        self.hid.send_feature_report(&dev.path, &apply)
                    });
                    if let Err(err) = res {
                        state.lightbar_7001_powered &= was_7001_powered;
                        if turned_on_ec
                            && !(state.lid_logo_active || saved_lid_logo_active)
                            && !(was_7001_powered || saved_7001_powered)
                            && state.cached_brightness.or(saved_brightness).unwrap_or(0) == 0
                        {
                            self.rollback_ec_power(state);
                        }
                        return Err(err);
                    }
                    state.lightbar_7001_zone2_active = true;
                    if state.cached_7001_zone2_colors.is_none() {
                        state.cached_7001_zone2_colors = saved_7001_zone2_colors;
                    }
                } else {
                    // Full 4-packet power-off sequence for 048D:7001 Zone 2 when Zone 3 (lid logo)
                    // is inactive. When Zone 3 is active, skip global `0x12 0x00 0x03` / `0x08 0x05`
                    // so Zone 3 is not extinguished as a side effect.
                    let logo_active = state.lid_logo_active || saved_lid_logo_active;
                    let clear_z2 = [0x08, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00];
                    let pwr_off = [0x1A, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01];
                    if !logo_active {
                        let reset = [0x12, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00];
                        let stop_fx = [0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                        self.hid.send_feature_report(&dev.path, &reset)?;
                        self.hid.send_feature_report(&dev.path, &stop_fx)?;
                        self.protocol_delay(ITE_7001_STOP_FX_DELAY);
                        state.lightbar_7001_powered = false;
                        state.lightbar_7001_zone3_powered = false;
                    }
                    self.hid.send_feature_report(&dev.path, &clear_z2)?;
                    self.hid.send_feature_report(&dev.path, &pwr_off)?;
                    state.lightbar_7001_powered = false;
                    state.lightbar_7001_zone2_active = false;
                    state.cached_7001_zone2_colors = None;
                    if !logo_active {
                        self.set_lightbar_ec_power_locked(state, false)?;
                    }
                }
            } else {
                let level = Self::scale_keyboard_brightness(brightness);
                let (front_zones, front_len) = self.ite7000_mask_once(state, dev).front_zones();
                if level > 0 {
                    let turned_on_ec = state.last_ec_lightbar_power != Some(true);
                    self.ensure_lightbar_ec_power_on(state)?;
                    let io_res = (|| -> Result<(), LightingError> {
                        let mut has_base = false;
                        for &zone in &front_zones[..front_len] {
                            let pkt = [
                                0x08,
                                zone.effect_ctrl(),
                                0x01,
                                0x01,
                                level,
                                0x01,
                                0x00,
                                0x00,
                            ];
                            self.hid.send_feature_report(&dev.path, &pkt)?;
                            if zone == Ite7000Zone::Base {
                                has_base = true;
                            }
                        }
                        // Per EC_04_LIGHTING_AND_HID.md §3.1: 048D:7000 Base zone (0x22) in
                        // static mode requires repeating the 0x08 apply packet after 500 ms.
                        if has_base {
                            self.protocol_delay(ITE_7000_BASE_REPEAT_DELAY);
                            let base_repeat = [
                                0x08,
                                Ite7000Zone::Base.effect_ctrl(),
                                0x01,
                                0x01,
                                level,
                                0x01,
                                0x00,
                                0x00,
                            ];
                            self.hid.send_feature_report(&dev.path, &base_repeat)?;
                        }
                        Ok(())
                    })();
                    if let Err(err) = io_res {
                        if turned_on_ec
                            && !(state.lid_logo_active || saved_lid_logo_active)
                            && (state.lightbar_7000_active_zones | saved_7000_active_zones) == 0
                            && state.cached_brightness.or(saved_brightness).unwrap_or(0) == 0
                        {
                            self.rollback_ec_power(state);
                        }
                        return Err(err);
                    }
                    let mut active_bits = 0u8;
                    for &zone in &front_zones[..front_len] {
                        match zone {
                            Ite7000Zone::Hinge => active_bits |= 0b01,
                            Ite7000Zone::Base => active_bits |= 0b10,
                            Ite7000Zone::Logo => {}
                        }
                    }
                    state.lightbar_7000_active_zones = active_bits;
                    if (active_bits & 0b10) != 0 {
                        state.base_7000_static_primed = true;
                    }
                } else {
                    // Per EC_04_LIGHTING_AND_HID.md §4.1 B3: emit global stop (0x08 0x05) before
                    // per-zone off (0x08 0x01 <flag>) when lid logo is inactive so active logo
                    // Zone 3 is not extinguished as a side effect.
                    let logo_active = state.lid_logo_active || saved_lid_logo_active;
                    if !logo_active {
                        let stop_fx = [0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                        self.hid.send_feature_report(&dev.path, &stop_fx)?;
                    }
                    for &zone in &front_zones[..front_len] {
                        let pkt = [0x08, 0x01, zone.color_flag(), 0x00, 0x00, 0x00, 0x00, 0x00];
                        self.hid.send_feature_report(&dev.path, &pkt)?;
                    }
                    state.lightbar_7000_active_zones = 0;
                    state.base_7000_static_primed = false;
                    if !logo_active {
                        self.set_lightbar_ec_power_locked(state, false)?;
                    }
                }
            }
            Ok(())
        })?;
        state.cached_brightness = Some(brightness.min(255));
        Ok(())
    }

    fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
        let mut state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        let saved_7001_powered = state.lightbar_7001_powered || state.lightbar_7001_zone2_active;
        let saved_7000_active_zones = state.lightbar_7000_active_zones;
        let saved_lid_logo_active = state.lid_logo_active;
        let saved_brightness = state.cached_brightness;
        self.with_cached_device_retry(&mut *state, |state, dev| {
            let turned_on_ec = rgb != RgbColor::BLACK && state.last_ec_lightbar_power != Some(true);
            let was_7001_powered = state.lightbar_7001_powered;
            if rgb != RgbColor::BLACK {
                self.ensure_lightbar_ec_power_on(state)?;
            }
            let io_res = (|| -> Result<(), LightingError> {
                if dev.product_id == ITE_LIGHTBAR_PRODUCT_ID_4ZONE {
                    if rgb != RgbColor::BLACK {
                        self.ensure_7001_zone2_power_on(state, dev)?;
                    }
                    let color_pkt = [0x14, 0x02, 0x01, rgb.r, rgb.g, rgb.b, 0x00, 0x00];
                    self.hid.send_feature_report(&dev.path, &color_pkt)?;
                    let lb_level = Self::limit_lightbar_7001_brightness_with_percent(
                        state
                            .cached_brightness
                            .or(saved_brightness)
                            .map(Self::scale_lightbar_7001_brightness)
                            .unwrap_or(100),
                        &[rgb],
                        self.lightbar_power_limit_percent(),
                    );
                    if lb_level > 0
                        && (rgb != RgbColor::BLACK
                            || state.lightbar_7001_powered
                            || saved_7001_powered)
                    {
                        let apply = [0x08, 0x22, 0x01, 0x01, lb_level, 0x01, 0x00, 0x00];
                        self.hid.send_feature_report(&dev.path, &apply)?;
                    }
                    state.cached_7001_zone2_colors = Some([rgb; LIGHTBAR_FRONT_ZONES]);
                    if state.cached_brightness.is_none() {
                        state.cached_brightness = saved_brightness;
                    }
                    if lb_level > 0 {
                        state.lightbar_7001_zone2_active = rgb != RgbColor::BLACK;
                    } else if rgb == RgbColor::BLACK {
                        state.lightbar_7001_zone2_active = false;
                    }
                } else {
                    let (front_zones, front_len) = self.ite7000_mask_once(state, dev).front_zones();
                    for &zone in &front_zones[..front_len] {
                        let packet = [
                            0x14,
                            zone.color_flag(),
                            0x01,
                            rgb.r,
                            rgb.g,
                            rgb.b,
                            0x00,
                            0x00,
                        ];
                        self.hid.send_feature_report(&dev.path, &packet)?;
                    }
                    let level = state
                        .cached_brightness
                        .or(saved_brightness)
                        .map(Self::scale_keyboard_brightness)
                        .unwrap_or(ITE_KEYBOARD_MAX_HW_BRIGHTNESS);
                    if level > 0
                        && (rgb != RgbColor::BLACK
                            || (state.lightbar_7000_active_zones | saved_7000_active_zones) != 0)
                    {
                        let mut base_activated = false;
                        for &zone in &front_zones[..front_len] {
                            let apply = [
                                0x08,
                                zone.effect_ctrl(),
                                0x01,
                                0x01,
                                level,
                                0x01,
                                0x00,
                                0x00,
                            ];
                            self.hid.send_feature_report(&dev.path, &apply)?;
                            if zone == Ite7000Zone::Base
                                && rgb != RgbColor::BLACK
                                && !state.base_7000_static_primed
                            {
                                base_activated = true;
                            }
                        }
                        if base_activated {
                            self.protocol_delay(ITE_7000_BASE_REPEAT_DELAY);
                            let base_repeat = [
                                0x08,
                                Ite7000Zone::Base.effect_ctrl(),
                                0x01,
                                0x01,
                                level,
                                0x01,
                                0x00,
                                0x00,
                            ];
                            self.hid.send_feature_report(&dev.path, &base_repeat)?;
                            state.base_7000_static_primed = true;
                        }
                    }
                    if level > 0 {
                        state.lightbar_7000_active_zones = if rgb != RgbColor::BLACK {
                            let mut active_bits = 0u8;
                            for &zone in &front_zones[..front_len] {
                                match zone {
                                    Ite7000Zone::Hinge => active_bits |= 0b01,
                                    Ite7000Zone::Base => active_bits |= 0b10,
                                    Ite7000Zone::Logo => {}
                                }
                            }
                            active_bits
                        } else {
                            0
                        };
                    } else if rgb == RgbColor::BLACK {
                        state.lightbar_7000_active_zones = 0;
                    }
                    if rgb == RgbColor::BLACK
                        && !(state.lid_logo_active || saved_lid_logo_active)
                        && state.lightbar_7000_active_zones == 0
                        && state.cached_brightness.or(saved_brightness).unwrap_or(0) == 0
                    {
                        self.set_lightbar_ec_power_locked(state, false)?;
                    }
                }
                Ok(())
            })();
            if let Err(err) = io_res {
                state.lightbar_7001_powered &= was_7001_powered;
                if turned_on_ec
                    && !(state.lid_logo_active || saved_lid_logo_active)
                    && !(was_7001_powered || saved_7001_powered)
                    && (state.lightbar_7000_active_zones | saved_7000_active_zones) == 0
                    && state.cached_brightness.or(saved_brightness).unwrap_or(0) == 0
                {
                    self.rollback_ec_power(state);
                }
                return Err(err);
            }
            Ok(())
        })
    }

    fn write_lightbar_zones(&self, zones: &[RgbColor]) -> Result<(), LightingError> {
        UniwillHidTransport::write_lightbar_zones(self, zones)
    }

    fn has_lid_logo(&self) -> Result<bool, LightingError> {
        UniwillHidTransport::has_lid_logo(self)
    }

    fn needs_held_lightbar_pulse(&self) -> bool {
        let state = self.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        matches!(
            state.last_device_identity,
            Some((_, ITE_LIGHTBAR_PRODUCT_ID_4ZONE))
        )
    }

    fn set_lightbar_power_limit_percent(&self, percent: u8) {
        UniwillHidTransport::set_lightbar_power_limit_percent(self, percent);
    }

    fn lid_logo_off_extinguishes_front(&self) -> bool {
        UniwillHidTransport::lid_logo_off_extinguishes_front(self)
    }

    fn write_lid_logo(
        &self,
        enabled: bool,
        rgb: RgbColor,
        brightness: u8,
    ) -> Result<(), LightingError> {
        UniwillHidTransport::write_lid_logo(self, enabled, rgb, brightness)
    }

    fn write_keyboard_effect(&self, spec: &HwEffectSpec) -> Result<(), LightingError> {
        UniwillHidTransport::write_keyboard_effect(self, spec)
    }

    fn write_lightbar_effect(
        &self,
        is_logo: bool,
        spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        UniwillHidTransport::write_lightbar_effect(self, is_logo, spec)
    }

    fn read_keyboard_hw_effect(&self) -> Result<Option<HwEffectReadback>, LightingError> {
        UniwillHidTransport::read_keyboard_hw_effect(self)
    }

    fn read_lightbar_hw_effect(&self) -> Result<Option<HwEffectReadback>, LightingError> {
        UniwillHidTransport::read_lightbar_hw_effect(self)
    }

    fn save_keyboard_boot_effect(
        &self,
        enabled: bool,
        timeout: u8,
        spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        UniwillHidTransport::save_keyboard_boot_effect(self, enabled, timeout, spec)
    }

    fn save_lightbar_boot_effect(
        &self,
        is_logo: bool,
        enabled: bool,
        timeout: u8,
        spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        UniwillHidTransport::save_lightbar_boot_effect(self, is_logo, enabled, timeout, spec)
    }
}

/// Creates a direct Linux `/dev/hidraw*` [`UniwillHidTransport`] for `uwcc` mode
/// (where `ite_8291` and `ite_8291_lb` kernel modules are blacklisted).
pub fn create_hidraw_lighting_transport() -> UniwillHidTransport {
    UniwillHidTransport::new(Arc::new(HidrawDeviceTransport::new()))
}

fn transport_detects_any_hardware(transport: &dyn LightingTransport) -> bool {
    transport.detect_keyboard().ok().flatten().is_some()
        || transport.detect_lightbar().ok().flatten().is_some()
}

/// Pure transport-selection helper used by [`open_best_lighting_transport`].
///
/// When `prefer_hidraw` is `true` (e.g. `uccd` running on `UwccBackend`), prefers `hidraw` if it
/// detects keyboard or lightbar hardware, falling back to `sysfs` only if `sysfs` detects hardware
/// and `hidraw` does not. When `prefer_hidraw` is `false`, prefers `sysfs` first with fallback to
/// `hidraw`.
pub fn select_best_lighting_transport(
    prefer_hidraw: bool,
    hidraw: Arc<dyn LightingTransport>,
    sysfs: Arc<dyn LightingTransport>,
) -> Arc<dyn LightingTransport> {
    if prefer_hidraw {
        if transport_detects_any_hardware(hidraw.as_ref()) {
            return hidraw;
        }
        if transport_detects_any_hardware(sysfs.as_ref()) {
            return sysfs;
        }
        hidraw
    } else {
        if transport_detects_any_hardware(sysfs.as_ref()) {
            return sysfs;
        }
        if transport_detects_any_hardware(hidraw.as_ref()) {
            return hidraw;
        }
        sysfs
    }
}

/// Opens the best available [`LightingTransport`] for the active platform backend.
///
/// Pass `prefer_hidraw = true` when running on `UwccBackend` (where `ite_8291`/`ite_8291_lb` are
/// blacklisted), or `false` when running on legacy `tuxedo-drivers` sysfs LED drivers.
pub fn open_best_lighting_transport(prefer_hidraw: bool) -> Arc<dyn LightingTransport> {
    #[cfg(windows)]
    {
        let _ = prefer_hidraw;
        let win_hid = Arc::new(crate::windows_hid::WindowsHidTransport::new(Arc::new(
            crate::windows_hid::LiveWinHidSysApi::new(),
        )));
        Arc::new(UniwillHidTransport::new(win_hid))
    }
    #[cfg(not(windows))]
    {
        let hidraw: Arc<dyn LightingTransport> = Arc::new(create_hidraw_lighting_transport());
        let sysfs: Arc<dyn LightingTransport> = Arc::new(SysfsLedTransport::default());
        select_best_lighting_transport(prefer_hidraw, hidraw, sysfs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eintr_and_interrupted_are_transient_io_errors() {
        let interrupted = LightingError::Io(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "signal interrupted ioctl",
        ));
        assert!(is_transient_io_error(&interrupted));

        #[cfg(unix)]
        {
            let eintr = LightingError::Io(std::io::Error::from_raw_os_error(libc::EINTR));
            assert!(is_transient_io_error(&eintr));
        }

        let denied = LightingError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied",
        ));
        assert!(!is_transient_io_error(&denied));
    }

    #[test]
    fn ite7001_lid_logo_powers_ec_rail_and_preserves_power_when_front_brightness_zero() {
        let path = "/dev/hidraw7";
        let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: path.to_string(),
        }]));
        mock.set_device_usage_page(path, ITE_USAGE_PAGE_PER_KEY);

        let power_events = Arc::new(Mutex::new(Vec::<bool>::new()));
        let power_events_cb = Arc::clone(&power_events);
        let logo_events = Arc::new(Mutex::new(Vec::<(bool, RgbColor, u8)>::new()));
        let logo_events_cb = Arc::clone(&logo_events);

        let transport = UniwillHidTransport::new(mock)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                power_events_cb.lock().unwrap().push(on);
                Ok(())
            }))
            .with_ec_lid_logo_hook(Arc::new(move |on, rgb, br| {
                logo_events_cb.lock().unwrap().push((on, rgb, br));
                Ok(())
            }));

        // Enabling 048D:7001 lid logo must power on the 0x0748 EC rail.
        transport
            .write_lid_logo(true, RgbColor::new(10, 20, 30), 200)
            .unwrap();
        assert_eq!(*power_events.lock().unwrap(), vec![true]);
        assert_eq!(
            *logo_events.lock().unwrap(),
            vec![(true, RgbColor::new(10, 20, 30), 200)]
        );

        // Setting front lightbar brightness to 0 while lid logo is active must NOT cut EC power.
        transport.write_lightbar_brightness(0).unwrap();
        assert_eq!(*power_events.lock().unwrap(), vec![true]);

        // Re-detecting the device invalidates cache, but must preserve lid_logo_active.
        assert!(transport.detect_lightbar().unwrap().is_some());
        transport.write_lightbar_brightness(0).unwrap();
        assert_eq!(*power_events.lock().unwrap(), vec![true]);

        // Turning off the lid logo while cached_brightness == Some(0) must cut EC power.
        transport.write_lid_logo(false, RgbColor::BLACK, 0).unwrap();
        assert_eq!(*power_events.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn ite7000_preserves_ec_rail_while_lid_logo_active_and_cuts_power_on_logo_off() {
        let path = "/dev/hidraw8";
        let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: path.to_string(),
        }]));
        mock.set_device_usage_page(path, ITE_USAGE_PAGE_PER_KEY);
        mock.set_feature_response(path, 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);

        let power_events = Arc::new(Mutex::new(Vec::<bool>::new()));
        let power_events_cb = Arc::clone(&power_events);

        let transport =
            UniwillHidTransport::new(mock).with_ec_lightbar_power_hook(Arc::new(move |on| {
                power_events_cb.lock().unwrap().push(on);
                Ok(())
            }));

        transport
            .write_lid_logo(true, RgbColor::WHITE, 255)
            .unwrap();
        assert_eq!(*power_events.lock().unwrap(), vec![true]);

        transport.write_lightbar_brightness(0).unwrap();
        assert_eq!(*power_events.lock().unwrap(), vec![true]);

        transport.write_lid_logo(false, RgbColor::BLACK, 0).unwrap();
        assert_eq!(*power_events.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn ite7000_invalid_probe_response_is_not_cached() {
        let path = "/dev/hidraw9";
        let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: path.to_string(),
        }]));
        mock.set_device_usage_page(path, ITE_USAGE_PAGE_PER_KEY);
        // Seed an invalid/unrecognized 0xA2 response (wrong header byte).
        mock.set_feature_response(path, 0xA2, vec![0x00, 0x06, 0, 0, 0, 0, 0, 0]);

        let transport = UniwillHidTransport::new(mock.clone());
        let caps = transport.detect_lightbar().unwrap().unwrap();
        // Falls back to ALL (3 zones) without caching.
        assert_eq!(caps.zones, 3);

        // Seed an unrecognized topology code (0xFF) and trigger ite7000_mask_once via write_lightbar_color.
        mock.set_feature_response(path, 0xA2, vec![0xA2, 0xFF, 0, 0, 0, 0, 0, 0]);
        transport
            .write_lightbar_color(RgbColor::new(1, 2, 3))
            .unwrap();

        // Now provide a valid topology response (code 6 => Hinge + Base, no Logo).
        // Because neither invalid probe was cached, has_lid_logo() must re-probe and observe false.
        mock.set_feature_response(path, 0xA2, vec![0xA2, 0x06, 0, 0, 0, 0, 0, 0]);
        assert!(!transport.has_lid_logo().unwrap());

        // Once a valid response IS cached, changing the mock response should not alter cached mask.
        mock.set_feature_response(path, 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);
        assert!(!transport.has_lid_logo().unwrap());
    }

    struct DynamicHidTransport {
        devices: Mutex<Vec<HidDeviceInfo>>,
        fail_writes: std::sync::atomic::AtomicBool,
    }

    impl DynamicHidTransport {
        fn new(devices: Vec<HidDeviceInfo>) -> Self {
            Self {
                devices: Mutex::new(devices),
                fail_writes: std::sync::atomic::AtomicBool::new(false),
            }
        }

        fn set_devices(&self, devices: Vec<HidDeviceInfo>) {
            *self.devices.lock().unwrap() = devices;
        }

        fn set_fail_writes(&self, fail: bool) {
            self.fail_writes.store(fail, Ordering::SeqCst);
        }
    }

    impl HidDeviceTransport for DynamicHidTransport {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            Ok(self.devices.lock().unwrap().clone())
        }

        fn send_feature_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
            if self.fail_writes.load(Ordering::SeqCst) {
                return Err(LightingError::Io(std::io::Error::other(
                    "transient USB disconnect",
                )));
            }
            let devs = self.devices.lock().unwrap();
            if devs.iter().any(|d| d.path == path) && !data.is_empty() {
                Ok(())
            } else {
                Err(LightingError::Unavailable)
            }
        }

        fn send_output_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
            self.send_feature_report(path, data)
        }

        fn get_feature_report(&self, _path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            Ok(vec![0u8; len])
        }

        fn device_usage_page(&self, _path: &str) -> Option<u16> {
            Some(ITE_USAGE_PAGE_PER_KEY)
        }
    }

    #[test]
    fn w24_01_transient_usb_disconnect_during_retry_does_not_latch_negative_cache() {
        let kb_v1 = HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_IDS[0],
            path: "/dev/hidraw0".to_string(),
        };
        let kb_v2 = HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_IDS[0],
            path: "/dev/hidraw1".to_string(),
        };
        let hid = Arc::new(DynamicHidTransport::new(vec![kb_v1]));
        let transport = UniwillHidTransport::new(hid.clone());

        assert!(transport.detect_keyboard().unwrap().is_some());
        transport.write_keyboard_brightness(128).unwrap();

        // Simulate USB disconnect: write fails with Io and device is momentarily absent during retry.
        hid.set_fail_writes(true);
        hid.set_devices(vec![]);
        let err = transport.write_keyboard_brightness(200).unwrap_err();
        assert!(matches!(err, LightingError::Io(_)));

        // Keyboard re-enumerates at a new hidraw node; subsequent writes must recover without re-detect.
        hid.set_fail_writes(false);
        hid.set_devices(vec![kb_v2]);
        transport.write_keyboard_brightness(200).unwrap();
        assert_eq!(transport.read_keyboard_brightness().unwrap(), Some(200));
    }

    #[test]
    fn w24_01_cross_subsystem_enumeration_during_usb_reset_does_not_latch_negative_cache() {
        let kb = HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_IDS[0],
            path: "/dev/hidraw0".to_string(),
        };
        let lb = HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw2".to_string(),
        };
        let hid = Arc::new(DynamicHidTransport::new(vec![kb.clone(), lb.clone()]));
        let transport = UniwillHidTransport::new(hid.clone());

        assert!(transport.detect_keyboard().unwrap().is_some());
        assert!(transport.detect_lightbar().unwrap().is_some());

        // Keyboard momentarily disappears while lightbar re-enumerates (advancing enum_epoch).
        hid.set_devices(vec![lb.clone()]);
        assert!(transport.detect_lightbar().unwrap().is_some());

        // Keyboard returns before the next keyboard write. Syncing from the stale snapshot
        // must invalidate rather than latch Some(None), allowing the write to re-enumerate and succeed.
        hid.set_devices(vec![kb, lb]);
        transport.write_keyboard_brightness(180).unwrap();
        assert_eq!(transport.read_keyboard_brightness().unwrap(), Some(180));
    }

    #[test]
    fn w25_01_controller_apply_states_and_multiple_writes_during_usb_reset_recover() {
        use crate::keyboard::KeyboardBacklightController;
        use ucc_core::led::KeyboardBacklightState;

        let kb_v1 = HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_IDS[0],
            path: "/dev/hidraw0".to_string(),
        };
        let kb_v2 = HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_IDS[0],
            path: "/dev/hidraw1".to_string(),
        };
        let hid = Arc::new(DynamicHidTransport::new(vec![kb_v1]));
        let transport = Arc::new(UniwillHidTransport::new(hid.clone()));
        let mut ctrl = KeyboardBacklightController::new(transport.clone());

        assert!(!ctrl.init().unwrap().is_empty());
        let states = vec![KeyboardBacklightState {
            brightness: 120,
            red: 10,
            green: 20,
            blue: 30,
        }];
        ctrl.apply_states(&states).unwrap();

        // Simulate transient USB disconnect: write fails with Io, device is absent when
        // with_cached_device_retry retries, when BufferInputGuard::release() calls
        // set_keyboard_buffer_input(false), AND when a second write arrives before re-enum.
        hid.set_fail_writes(true);
        hid.set_devices(vec![]);
        assert!(ctrl.apply_states(&states).is_err());
        assert!(matches!(
            transport.write_keyboard_brightness(150),
            Err(LightingError::Unavailable)
        ));

        // Keyboard re-enumerates at /dev/hidraw1: controller must recover without re-init().
        hid.set_fail_writes(false);
        hid.set_devices(vec![kb_v2]);
        let next_states = vec![KeyboardBacklightState {
            brightness: 200,
            red: 40,
            green: 50,
            blue: 60,
        }];
        ctrl.apply_states(&next_states).unwrap();
        assert_eq!(transport.read_keyboard_brightness().unwrap(), Some(200));
    }

    #[test]
    fn ite7001_effect_packet_and_zone_off_enforce_enodev_invariants() {
        assert_eq!(ite_speed_level_to_raw(0, false), 10);
        assert_eq!(ite_speed_level_to_raw(4, false), 1);
        assert_eq!(ite_speed_level_to_raw(3, true), 2);
        assert_eq!(ite_speed_level_to_raw(9, true), 1);

        let pkt = build_7001_effect_packet(0x22, Ite7001Effect::Meteor, 3, 100, 0x08, 1, false)
            .expect("valid 7001 effect packet");
        assert_eq!(pkt, [0x08, 0x22, 0x06, 0x03, 100, 0x08, 0x01, 0x00]);

        // color_arg == 0 or > 8 must fail closed before reaching HID transport.
        assert!(matches!(
            build_7001_effect_packet(0x22, Ite7001Effect::Static, 3, 100, 0x00, 0, false),
            Err(LightingError::InvalidConfig(_))
        ));
        assert!(matches!(
            build_7001_effect_packet(0x22, Ite7001Effect::Static, 3, 100, 0x09, 0, false),
            Err(LightingError::InvalidConfig(_))
        ));
        assert!(matches!(
            build_7001_effect_packet(0x20, Ite7001Effect::Static, 3, 100, 0x01, 0, false),
            Err(LightingError::InvalidConfig(_))
        ));
        assert!(matches!(
            build_7001_effect_packet(0x22, Ite7001Effect::Static, 0, 100, 0x01, 0, false),
            Err(LightingError::InvalidConfig(_))
        ));
        assert!(matches!(
            build_7001_effect_packet(0x22, Ite7001Effect::Static, 3, 101, 0x01, 0, false),
            Err(LightingError::InvalidConfig(_))
        ));
        assert!(matches!(
            build_7001_effect_packet(0x22, Ite7001Effect::Static, 3, 100, 0x01, 5, false),
            Err(LightingError::InvalidConfig(_))
        ));

        let off = build_7001_zone_off_packet(0x23, true).expect("zone off packet");
        assert_eq!(off, [0x08, 0x23, 0xFF, 0x01, 0x32, 0x00, 0x00, 0x01]);
        assert!(matches!(
            build_7001_zone_off_packet(0x01, false),
            Err(LightingError::InvalidConfig(_))
        ));
    }

    #[test]
    fn queries_ite_fw_version_effect_and_detects_600c_keyboard() {
        let kb_600c = HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_ID_600C,
            path: "/dev/hidraw3".to_string(),
        };
        let hid = Arc::new(MockHidTransport::new(vec![kb_600c]));
        hid.set_feature_response(
            "/dev/hidraw3",
            0x80,
            vec![0x80, 0x31, 0x05, 0x00, 0x00, 0, 0, 0],
        );
        let transport = UniwillHidTransport::new(hid.clone());

        let caps = transport.detect_keyboard().unwrap().expect("600C keyboard");
        assert_eq!(caps.zones, 126);
        assert_eq!(
            transport.query_ite_fw_version("/dev/hidraw3").unwrap(),
            [0x31, 0x05, 0x00, 0x00]
        );

        hid.set_feature_response(
            "/dev/hidraw3",
            0x88,
            vec![0x22, 0x03, 0x05, 100, 0x08, 0x01, 0x00, 0x00],
        );
        assert_eq!(
            transport.query_ite_current_effect("/dev/hidraw3").unwrap(),
            [0x22, 0x03, 0x05, 100, 0x08, 0x01, 0x00, 0x00]
        );
    }

    #[test]
    fn stop_fx_on_7001_records_protocol_delay_hook() {
        let dev = HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw6".to_string(),
        };
        let hid = Arc::new(MockHidTransport::new(vec![dev]));
        let delays = Arc::new(Mutex::new(Vec::new()));
        let delays_ref = Arc::clone(&delays);
        let transport = UniwillHidTransport::new(hid)
            .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())))
            .with_delay_hook(Arc::new(move |d| {
                delays_ref.lock().unwrap_or_else(|e| e.into_inner()).push(d);
            }));

        transport
            .write_lid_logo(true, RgbColor::new(10, 20, 30), 100)
            .unwrap();
        transport.write_lid_logo(false, RgbColor::BLACK, 0).unwrap();
        assert!(delays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&ITE_7001_STOP_FX_DELAY));
    }

    #[test]
    fn rc030_048d_7001_lid_logo_on_does_not_promote_dark_zone2_active() {
        let dev = HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw7001_rc030_unit".to_string(),
        };
        let hid = Arc::new(MockHidTransport::new(vec![dev]));
        let transport = UniwillHidTransport::new(hid)
            .with_ec_lightbar_power_hook(Arc::new(|_| Ok(())))
            .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())));

        transport.write_lightbar_brightness(0).expect("br 0");
        transport
            .write_lightbar_color(RgbColor::new(255, 0, 0))
            .expect("stage Zone 2 color while br=0");
        transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .expect("lid logo on");

        let state = transport.lightbar.lock().unwrap_or_else(|e| e.into_inner());
        assert!(state.lid_logo_active);
        assert!(state.lightbar_7001_powered);
        assert!(
            !state.lightbar_7001_zone2_active,
            "RC-030: write_lid_logo(true) must not promote hardware lightbar_7001_powered into logical lightbar_7001_zone2_active when Zone 2 is staged dark at br=0"
        );
    }

    #[test]
    fn ite_7001_power_limiter_respects_percent_and_keeps_single_channel_uncapped() {
        // Default 39% (budget = 29_835): single-channel red at full 100 stays uncapped.
        assert_eq!(
            UniwillHidTransport::limit_lightbar_7001_brightness_with_percent(
                100,
                &[RgbColor::new(255, 0, 0)],
                39,
            ),
            100
        );
        // Pure white (sum = 765) at default 39% is capped at lb_level = 39.
        assert_eq!(
            UniwillHidTransport::limit_lightbar_7001_brightness_with_percent(
                100,
                &[RgbColor::WHITE],
                39,
            ),
            39
        );
        // Custom 50% caps pure white at lb_level = 50.
        assert_eq!(
            UniwillHidTransport::limit_lightbar_7001_brightness_with_percent(
                100,
                &[RgbColor::WHITE],
                50,
            ),
            50
        );
        // 100% disables capping.
        assert_eq!(
            UniwillHidTransport::limit_lightbar_7001_brightness_with_percent(
                100,
                &[RgbColor::WHITE],
                100,
            ),
            100
        );
        // Zero brightness or black stays unchanged.
        assert_eq!(
            UniwillHidTransport::limit_lightbar_7001_brightness_with_percent(
                0,
                &[RgbColor::WHITE],
                39,
            ),
            0
        );
        assert_eq!(
            UniwillHidTransport::limit_lightbar_7001_brightness_with_percent(
                100,
                &[RgbColor::BLACK],
                39,
            ),
            100
        );
        // Out-of-range lb_level > 100 is always clamped to 100 even on early returns.
        assert_eq!(
            UniwillHidTransport::limit_lightbar_7001_brightness_with_percent(255, &[], 39),
            100
        );
        assert_eq!(
            UniwillHidTransport::limit_lightbar_7001_brightness_with_percent(
                200,
                &[RgbColor::WHITE],
                100,
            ),
            100
        );
        assert_eq!(
            UniwillHidTransport::limit_lightbar_7001_brightness_with_percent(
                180,
                &[RgbColor::BLACK],
                39,
            ),
            100
        );
    }

    #[test]
    fn ite_7001_partial_zone_write_limits_brightness_across_merged_four_zones() {
        let dev = HidDeviceInfo {
            path: "/dev/hidraw7".to_string(),
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
        };
        let mock = Arc::new(MockHidTransport::new(vec![dev]));
        let transport = UniwillHidTransport::new(mock.clone())
            .with_ec_lightbar_power_hook(Arc::new(|_| Ok(())));
        transport.set_lightbar_power_limit_percent(39);
        transport
            .write_lightbar_brightness(255)
            .expect("set full brightness");
        transport
            .write_lightbar_zones(&[RgbColor::WHITE; 4])
            .expect("seed all 4 zones white");
        let before = mock.recorded_reports().len();

        // Update only zone 1 to pure red while zones 2..4 remain WHITE in hardware.
        // Effective avg_rgb = (255 + 3*765) / 4 = 637 -> budget(39*765=29835)/637 = 46 (NOT 100!).
        transport
            .write_lightbar_zones(&[RgbColor::new(255, 0, 0)])
            .expect("partial zone 1 update");
        let reports = mock.recorded_reports();
        let apply = reports[before..]
            .iter()
            .rev()
            .find(|(_, pkt)| pkt.len() >= 5 && pkt[0] == 0x08 && pkt[1] == 0x22)
            .expect("expected 0x08 0x22 apply packet");
        assert_eq!(
            apply.1[4], 46,
            "partial zone update must compute power limit over merged 4 zones, not just the 1 red zone"
        );
    }

    #[test]
    fn ite_7001_write_lightbar_color_preserves_zero_brightness_across_reconnect_retry() {
        struct FailOnceHid {
            inner: MockHidTransport,
            fail_once: std::sync::atomic::AtomicBool,
        }
        impl HidDeviceTransport for FailOnceHid {
            fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
                self.inner.enumerate_devices()
            }
            fn send_feature_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
                if self.fail_once.swap(false, Ordering::SeqCst) {
                    return Err(LightingError::Io(std::io::Error::other(
                        "transient ENODEV reconnect",
                    )));
                }
                self.inner.send_feature_report(path, data)
            }
            fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
                self.inner.get_feature_report(path, len)
            }
            fn send_output_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
                self.inner.send_output_report(path, data)
            }
        }

        let dev = HidDeviceInfo {
            path: "/dev/hidraw8".to_string(),
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
        };
        let hid = Arc::new(FailOnceHid {
            inner: MockHidTransport::new(vec![dev]),
            fail_once: std::sync::atomic::AtomicBool::new(false),
        });
        let transport =
            UniwillHidTransport::new(hid.clone()).with_ec_lightbar_power_hook(Arc::new(|_| Ok(())));
        transport
            .write_lightbar_brightness(0)
            .expect("set brightness 0");
        let before = hid.inner.recorded_reports().len();

        // Force one transient I/O error so with_cached_device_retry invalidates cache & retries.
        hid.fail_once.store(true, Ordering::SeqCst);
        transport
            .write_lightbar_color(RgbColor::WHITE)
            .expect("color write succeeds on reconnect retry");
        let reports = hid.inner.recorded_reports();
        assert!(
            !reports[before..]
                .iter()
                .any(|(_, pkt)| pkt.len() >= 5 && pkt[0] == 0x08 && pkt[1] == 0x22 && pkt[4] > 0),
            "reconnect retry must preserve saved_brightness=0 and never blast 100% brightness"
        );
    }

    #[test]
    fn per_key_126_commit_user_failure_rolls_back_and_preserves_cache() {
        struct FailCommitOnceHid {
            inner: MockHidTransport,
            fail_next_commit: std::sync::atomic::AtomicBool,
        }
        impl HidDeviceTransport for FailCommitOnceHid {
            fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
                self.inner.enumerate_devices()
            }
            fn send_feature_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
                if data.len() >= 3
                    && data[0] == 0x08
                    && data[1] == 0x02
                    && data[2] == 0x33
                    && self.fail_next_commit.swap(false, Ordering::SeqCst)
                {
                    return Err(LightingError::InvalidConfig(
                        "simulated commit failure".into(),
                    ));
                }
                self.inner.send_feature_report(path, data)
            }
            fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
                self.inner.get_feature_report(path, len)
            }
            fn send_output_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
                self.inner.send_output_report(path, data)
            }
        }

        let dev = HidDeviceInfo {
            path: "/dev/hidraw9".to_string(),
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_ID,
        };
        let hid = Arc::new(FailCommitOnceHid {
            inner: MockHidTransport::new(vec![dev]),
            fail_next_commit: std::sync::atomic::AtomicBool::new(false),
        });
        let transport = UniwillHidTransport::new(hid.clone());
        let blue = RgbColor::new(0, 0, 200);
        let red = RgbColor::new(200, 0, 0);
        let initial = vec![blue; ITE_KEYBOARD_ROWS * ITE_KEYBOARD_COLS];
        transport
            .write_keyboard_zones(&initial)
            .expect("initial write succeeds");
        let before = hid.inner.recorded_reports().len();

        hid.fail_next_commit.store(true, Ordering::SeqCst);
        let update = vec![red; ITE_KEYBOARD_ROWS * ITE_KEYBOARD_COLS];
        assert!(transport.write_keyboard_zones(&update).is_err());

        // Cached colors must be preserved because all 6 rows rolled back and re-committed.
        assert_eq!(transport.read_keyboard_colors().unwrap(), initial);

        let reports = hid.inner.recorded_reports();
        let after = &reports[before..];
        let rollback_commits = after
            .iter()
            .filter(|(_, pkt)| pkt.len() >= 3 && pkt[0] == 0x08 && pkt[1] == 0x02 && pkt[2] == 0x33)
            .count();
        assert_eq!(rollback_commits, 1, "expected rollback commit_user packet");
        let rollback_blue_rows = after
            .iter()
            .filter(|(_, pkt)| pkt.len() == ITE_KEYBOARD_ROW_REPORT_LEN && pkt[1] == blue.b)
            .count();
        assert_eq!(
            rollback_blue_rows, ITE_KEYBOARD_ROWS,
            "expected all 6 previous blue rows to be restored on commit failure"
        );
    }

    #[test]
    fn per_key_126_row_failure_with_short_cache_clears_cache() {
        struct FailRow2Hid {
            inner: MockHidTransport,
            fail_row2: std::sync::atomic::AtomicBool,
        }
        impl HidDeviceTransport for FailRow2Hid {
            fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
                self.inner.enumerate_devices()
            }
            fn send_feature_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
                if data.len() >= 3
                    && data[0] == 0x16
                    && data[2] == 2
                    && self.fail_row2.swap(false, Ordering::SeqCst)
                {
                    return Err(LightingError::InvalidConfig(
                        "simulated row 2 failure".into(),
                    ));
                }
                self.inner.send_feature_report(path, data)
            }
            fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
                self.inner.get_feature_report(path, len)
            }
            fn send_output_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
                self.inner.send_output_report(path, data)
            }
        }

        let dev = HidDeviceInfo {
            path: "/dev/hidraw10".to_string(),
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_ID,
        };
        let hid = Arc::new(FailRow2Hid {
            inner: MockHidTransport::new(vec![dev]),
            fail_row2: std::sync::atomic::AtomicBool::new(false),
        });
        let transport = UniwillHidTransport::new(hid.clone());

        // Seed fewer than ITE_KEYBOARD_COLS (21) cached colors.
        let short_initial = vec![RgbColor::new(0, 100, 0); 5];
        transport
            .write_keyboard_zones(&short_initial)
            .expect("short initial write succeeds");
        assert_eq!(transport.read_keyboard_colors().unwrap().len(), 5);
        let before = hid.inner.recorded_reports().len();

        hid.fail_row2.store(true, Ordering::SeqCst);
        let update = vec![RgbColor::new(200, 0, 0); ITE_KEYBOARD_ROWS * ITE_KEYBOARD_COLS];
        assert!(transport.write_keyboard_zones(&update).is_err());

        // Incomplete rollback must clear stale cache and must not send a bogus commit packet.
        assert!(transport.read_keyboard_colors().unwrap().is_empty());
        let reports = hid.inner.recorded_reports();
        assert!(
            !reports[before..].iter().any(|(_, pkt)| pkt.len() >= 3
                && pkt[0] == 0x08
                && pkt[1] == 0x02
                && pkt[2] == 0x33),
            "must not commit partial rollback when cached_colors.len() < 21"
        );
    }

    #[test]
    fn high_level_hid_operations_release_handles_on_ok_err_and_probe() {
        let kbd = HidDeviceInfo {
            path: "/dev/hidraw1".to_string(),
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_ID,
        };
        let lb7000 = HidDeviceInfo {
            path: "/dev/hidraw0".to_string(),
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        };
        let mock = Arc::new(MockHidTransport::new(vec![kbd, lb7000]));
        mock.set_feature_response("/dev/hidraw0", 0xA2, vec![0xA2, 0x03, 0, 0, 0, 0, 0, 0]);
        mock.set_feature_response("/dev/hidraw1", 0x80, vec![0x80, 1, 2, 3, 4, 0, 0, 0]);
        mock.set_feature_response("/dev/hidraw1", 0x88, vec![0x88, 1, 2, 3, 4, 5, 6, 7]);

        let transport = UniwillHidTransport::new(mock.clone());

        // 1. Successful write releases handle once after the batch.
        transport.write_keyboard_brightness(50).unwrap();
        assert_eq!(mock.recorded_releases(), vec!["/dev/hidraw1".to_string()]);
        mock.clear_reports();

        // 2. Failed write still releases handle.
        mock.set_fail_writes(true);
        assert!(transport.write_keyboard_brightness(25).is_err());
        assert!(!mock.recorded_releases().is_empty());
        assert!(mock.recorded_releases().iter().all(|p| p == "/dev/hidraw1"));
        mock.set_fail_writes(false);
        mock.clear_reports();

        // 3. Direct firmware/effect queries release handles.
        assert_eq!(
            transport.query_ite_fw_version("/dev/hidraw1").unwrap(),
            [1, 2, 3, 4]
        );
        assert_eq!(mock.recorded_releases(), vec!["/dev/hidraw1".to_string()]);
        mock.clear_reports();

        assert_eq!(
            transport.query_ite_current_effect("/dev/hidraw1").unwrap(),
            [0x88, 1, 2, 3, 4, 5, 6, 7]
        );
        assert_eq!(mock.recorded_releases(), vec!["/dev/hidraw1".to_string()]);
        mock.clear_reports();

        // 4. ITE 7000 topology probe releases handle.
        assert!(transport.detect_lightbar().unwrap().is_some());
        assert_eq!(mock.recorded_releases(), vec!["/dev/hidraw0".to_string()]);
    }

    #[test]
    fn boot_flash_save_and_0x88_readback_keyboard_and_lightbar() {
        let mock = Arc::new(MockHidTransport::new(vec![
            HidDeviceInfo {
                vendor_id: ITE_VENDOR_ID,
                product_id: ITE_KEYBOARD_PRODUCT_ID,
                path: "/dev/hidraw1".into(),
            },
            HidDeviceInfo {
                vendor_id: ITE_VENDOR_ID,
                product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
                path: "/dev/hidraw2".into(),
            },
        ]));
        mock.set_device_usage_page("/dev/hidraw1", ITE_USAGE_PAGE_PER_KEY);
        mock.set_device_usage_page("/dev/hidraw2", ITE_USAGE_PAGE_PER_KEY);
        mock.set_device_usage("/dev/hidraw2", 0x0002);
        mock.set_feature_response(
            "/dev/hidraw1",
            0x88,
            vec![0x88, 0x03, 0x03, 0x05, 0x32, 0x08, 0x01, 0x00],
        );
        mock.set_feature_response(
            "/dev/hidraw2",
            0x88,
            vec![0x88, 0x22, 0x02, 0x05, 0x64, 0x01, 0x00, 0x00],
        );

        let transport = UniwillHidTransport::new(mock.clone());
        let kb_rb = transport.read_keyboard_hw_effect().unwrap().unwrap();
        assert_eq!(kb_rb.ctrl, 0x03);
        assert_eq!(kb_rb.effect_code, 0x03);
        assert_eq!(kb_rb.brightness_raw, 0x32);

        let lb_rb = transport.read_lightbar_hw_effect().unwrap().unwrap();
        assert_eq!(lb_rb.ctrl, 0x22);
        assert_eq!(lb_rb.effect_code, 0x02);
        assert_eq!(lb_rb.brightness_raw, 0x64);

        mock.clear_reports();
        let spec = HwEffectSpec {
            code: 3,
            speed: 3,
            direction: 0,
            brightness: 255,
            palette: [RgbColor::new(10, 20, 30); 7],
            cycle: false,
        };
        transport.save_keyboard_boot_effect(true, 4, &spec).unwrap();
        let kb_reports = mock.recorded_reports();
        assert_eq!(kb_reports.len(), 3);
        // 0x14 slot 1 save=1
        assert_eq!(
            kb_reports[0].1,
            vec![0x14, 0x00, 0x01, 10, 20, 30, 0x00, 0x01]
        );
        // 0x08 ctrl=0x03 (Welcome) save=1
        assert_eq!(
            kb_reports[1].1,
            vec![0x08, 0x03, 0x03, 0x05, 50, 0x01, 0x01, 0x01]
        );
        // 0x1A enable=1 timeout=4 save=1
        assert_eq!(
            kb_reports[2].1,
            vec![0x1A, 0x00, 0x01, 0x04, 0x00, 0x00, 0x00, 0x01]
        );
        assert_eq!(
            mock.recorded_delays(),
            vec![
                ITE_FLASH_PRE_DELAY,
                ITE_FLASH_POST_DELAY,
                ITE_FLASH_PRE_DELAY,
                ITE_FLASH_POST_DELAY,
                ITE_FLASH_PRE_DELAY,
                ITE_FLASH_POST_DELAY,
            ]
        );

        mock.clear_reports();
        transport
            .save_lightbar_boot_effect(false, true, 4, &spec)
            .unwrap();
        let lb_reports = mock.recorded_reports();
        assert_eq!(lb_reports.len(), 4);
        // Stop FX
        assert_eq!(lb_reports[0].1, vec![0x08, 0x05, 0, 0, 0, 0, 0, 0]);
        // 0x1A zone=2 enable=1 timeout=4 save=1
        assert_eq!(lb_reports[1].1, vec![0x1A, 0x02, 0x01, 0x04, 0, 0, 0, 0x01]);
        // 0x14 zone=2 slot=1 save=1
        assert_eq!(lb_reports[2].1, vec![0x14, 0x02, 0x01, 10, 20, 30, 0, 0x01]);
        // 0x08 zone_ctrl=0x22 save=1
        assert_eq!(lb_reports[3].1[0], 0x08);
        assert_eq!(lb_reports[3].1[1], 0x22);
        assert_eq!(lb_reports[3].1[2], 0x03);
        assert_eq!(lb_reports[3].1[7], 0x01);
        assert_eq!(lb_reports[3].1[5], 0x01);
    }

    #[test]
    fn read_hw_effect_rejects_mismatched_header_and_returns_none_when_absent() {
        let kbd = HidDeviceInfo {
            path: "/dev/hidraw1".to_string(),
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_ID,
        };
        let lb7001 = HidDeviceInfo {
            path: "/dev/hidraw0".to_string(),
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
        };
        let mock = Arc::new(MockHidTransport::new(vec![kbd, lb7001]));
        // Wrong header (0x99 instead of 0x88) must be InvalidData, not silent Ok(None).
        mock.set_feature_response("/dev/hidraw1", 0x88, vec![0x99, 1, 2, 3, 4, 5, 6, 7]);
        mock.set_feature_response("/dev/hidraw0", 0x88, vec![0x77, 1, 2, 3, 4, 5, 6, 7]);
        let transport = UniwillHidTransport::new(mock);

        let kb_err = transport.read_keyboard_hw_effect().unwrap_err();
        assert!(
            matches!(kb_err, LightingError::Io(ref e) if e.kind() == std::io::ErrorKind::InvalidData),
            "expected InvalidData for mismatched keyboard 0x88 header, got {kb_err:?}"
        );
        let lb_err = transport.read_lightbar_hw_effect().unwrap_err();
        assert!(
            matches!(lb_err, LightingError::Io(ref e) if e.kind() == std::io::ErrorKind::InvalidData),
            "expected InvalidData for mismatched lightbar 0x88 header, got {lb_err:?}"
        );

        // Absent devices still return Ok(None).
        let empty = UniwillHidTransport::new(Arc::new(MockHidTransport::new(vec![])));
        assert_eq!(empty.read_keyboard_hw_effect().unwrap(), None);
        assert_eq!(empty.read_lightbar_hw_effect().unwrap(), None);
    }

    #[test]
    fn save_lightbar_boot_effect_syncs_logo_restores_zone2_and_powers_off_ec_rail() {
        let lb7001 = HidDeviceInfo {
            path: "/dev/hidraw0".to_string(),
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
        };
        let mock = Arc::new(MockHidTransport::new(vec![lb7001]));
        let ec_power_events = Arc::new(Mutex::new(Vec::<bool>::new()));
        let ec_power_clone = Arc::clone(&ec_power_events);
        let logo_events = Arc::new(Mutex::new(Vec::<bool>::new()));
        let logo_clone = Arc::clone(&logo_events);
        let transport = UniwillHidTransport::new(mock.clone())
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_power_clone.lock().unwrap().push(on);
                Ok(())
            }))
            .with_ec_lid_logo_hook(Arc::new(move |on, _rgb, _b| {
                logo_clone.lock().unwrap().push(on);
                Ok(())
            }));

        // Prime active front Zone 2 and active logo Zone 3.
        let z2_colors = vec![RgbColor::new(0, 120, 255); LIGHTBAR_FRONT_ZONES];
        transport.write_lightbar_zones(&z2_colors).unwrap();
        transport.write_lightbar_brightness(200).unwrap();
        let spec = HwEffectSpec {
            code: 3,
            speed: 3,
            direction: 0,
            brightness: 180,
            palette: [RgbColor::new(10, 20, 30); 7],
            cycle: false,
        };
        transport
            .save_lightbar_boot_effect(true, true, 4, &spec)
            .unwrap();
        {
            let state = transport.lightbar.lock().unwrap();
            assert!(state.lid_logo_active);
            assert!(state.lightbar_7001_zone2_active);
        }

        // Saving front Zone 2 boot effect sends Stop FX which extinguishes Zone 3: lid_logo_active must clear.
        mock.clear_reports();
        transport
            .save_lightbar_boot_effect(false, true, 4, &spec)
            .unwrap();
        {
            let state = transport.lightbar.lock().unwrap();
            assert!(
                !state.lid_logo_active,
                "Stop FX clears Zone 3 so lid_logo_active must be false after saving Zone 2 boot effect"
            );
            assert!(state.lightbar_7001_zone2_active);
        }

        // Saving logo boot effect while Zone 2 is active must restore Zone 2 front bar.
        mock.clear_reports();
        transport
            .save_lightbar_boot_effect(true, true, 4, &spec)
            .unwrap();
        let reports = mock.recorded_reports();
        assert!(
            reports
                .iter()
                .any(|(_, pkt)| pkt.len() >= 2 && pkt[0] == 0x14 && pkt[1] == 0x02),
            "saving logo boot effect must restore active Zone 2 palette"
        );
        assert!(
            reports.iter().any(|(_, pkt)| pkt.len() >= 8
                && pkt[0] == 0x08
                && pkt[1] == 0x22
                && pkt[7] == 0x00),
            "saving logo boot effect must restore active Zone 2 runtime state"
        );

        // Disabling front Zone 2 boot effect (with logo also inactive after Stop FX) powers off EC rail 0x0748.
        ec_power_events.lock().unwrap().clear();
        transport
            .save_lightbar_boot_effect(false, false, 0, &spec)
            .unwrap();
        assert_eq!(
            ec_power_events.lock().unwrap().last().copied(),
            Some(false),
            "EC rail 0x0748 must be powered off when both zones are inactive"
        );
    }
}
