// SPDX-License-Identifier: GPL-3.0-or-later
//! WMI event translation (`/dev/uwcc` [`UwccWmiEvent`] -> [`UwccHotkeyEvent`]) and
//! virtual keyboard emission over Linux `/dev/uinput` (`O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`) or [`MockUinputEmitter`].

use crate::platform::PlatformError;
use crate::uwcc::uapi::UwccWmiEvent;
#[cfg(unix)]
use nix::libc;
#[cfg(unix)]
use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// Canonical Linux uinput device path.
pub const UINPUT_DEVICE_PATH: &str = "/dev/uinput";

/// Uniwill WMI hotkey and system EC event codes emitted by `/dev/uwcc`
/// (synchronized with upstream Linux `drivers/platform/x86/uniwill/uniwill-wmi.h`).
pub mod wmi_code {
    /// EC OSD status: CapsLock state changed (`0x0001`, status-only, no uinput key).
    pub const OSD_CAPSLOCK: u32 = 0x0001;
    /// EC OSD status: NumLock state changed (`0x0002`, status-only, no uinput key).
    pub const OSD_NUMLOCK: u32 = 0x0002;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_TOUCHPAD_ON` (`0x0004`).
    pub const TOUCHPAD_TOGGLE_ON: u32 = 0x0004;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_TOUCHPAD_OFF` (`0x0005`).
    pub const TOUCHPAD_TOGGLE_OFF: u32 = 0x0005;
    /// Backwards-compatible alias for `UNIWILL_OSD_TOUCHPAD_OFF` (`0x0005`).
    pub const TOUCHPAD_TOGGLE: u32 = TOUCHPAD_TOGGLE_OFF;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_SUPER_KEY_DISABLE` (`0x0040`, paired with `0x00A5` on `Fn+F2`).
    pub const WIN_LOCK_DISABLE: u32 = 0x0040;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_SUPER_KEY_ENABLE` (`0x0041`, paired with `0x00A5` on `Fn+F2`).
    pub const WIN_LOCK_ENABLE: u32 = 0x0041;
    /// Live-verified Uniwill `0x1A` `Fn+F4` hotkey (`0x00A4`).
    pub const FN_F4_HOTKEY: u32 = 0x00A4;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_SUPER_KEY_STATE_CHANGED` (`0x00A5`).
    pub const WIN_LOCK_TOGGLE: u32 = 0x00A5;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_FAN_BOOST_STATE_CHANGED` (`0x00A7`).
    pub const FAN_BOOST_TOGGLE: u32 = 0x00A7;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_DC_ADAPTER_CHANGED` (`0x00AB`).
    pub const DC_ADAPTER_CHANGED: u32 = 0x00AB;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_BATTERY_ALERT` (`0x00AE`).
    pub const BATTERY_ALERT: u32 = 0x00AE;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_PERFORMANCE_MODE_TOGGLE` (`0x00B0`),
    /// emitted when `0x0741 BIT(0)` (`AP_EXIST`) is set and the physical mode button is pressed.
    pub const PERF_MODE_CYCLE: u32 = 0x00B0;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_KBDILLUMDOWN` (`0x00B1`).
    pub const KBD_BRIGHTNESS_DOWN: u32 = 0x00B1;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_KBDILLUMUP` (`0x00B2`).
    pub const KBD_BRIGHTNESS_UP: u32 = 0x00B2;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_FN_LOCK` (`0x00B8`).
    pub const FN_LOCK_TOGGLE: u32 = 0x00B8;
    /// System EC event: fan safety / emergency override (`0x00BB`).
    pub const EV_SAFETY: u32 = 0x00BB;
    /// Background EC OSD/status notification (`0x00C1`, status-only, no uinput key).
    pub const OSD_STATUS_C1: u32 = 0x00C1;
    /// System EC event: liquid cooler power level change (`0x00C2`, `0x07C7 bits 4:2`).
    pub const EV_HWOC: u32 = 0x00C2;
    /// Upstream `uniwill-wmi.h`: `UNIWILL_OSD_WEBCAM_TOGGLE` (`0x00CF`, webcam ON / toggle).
    pub const WEBCAM_TOGGLE: u32 = 0x00CF;
    /// Live-verified Uniwill `0x1A` camera key opposite state (`0x00D0`, webcam OFF).
    pub const WEBCAM_OFF: u32 = 0x00D0;
    /// Background EC OSD/status notification (`0x00D1`, status-only, no uinput key).
    pub const OSD_STATUS_D1: u32 = 0x00D1;
}

/// Standard Linux `<linux/input-event-codes.h>` keycodes emitted via `/dev/uinput`.
pub mod linux_key {
    pub const KEY_PROG1: u16 = 148;
    pub const KEY_PROG2: u16 = 149;
    pub const KEY_SCREENLOCK: u16 = 152;
    pub const KEY_F13: u16 = 183;
    pub const KEY_F14: u16 = 184;
    pub const KEY_F15: u16 = 185;
    pub const KEY_F16: u16 = 186;
    pub const KEY_F17: u16 = 187;
    pub const KEY_F18: u16 = 188;
    pub const KEY_F19: u16 = 189;
    pub const KEY_F20: u16 = 190;
    pub const KEY_F21: u16 = 191;
    pub const KEY_PROG3: u16 = 202;
    pub const KEY_CAMERA: u16 = 212;
    pub const KEY_KBDILLUMDOWN: u16 = 229;
    pub const KEY_KBDILLUMUP: u16 = 230;
    pub const KEY_FN_ESC: u16 = 465;
    pub const KEY_TOUCHPAD_TOGGLE: u16 = 530;
    pub const KEY_SELECTIVE_SCREENSHOT: u16 = 634;
}

/// Semantic hotkey events decoded from raw `/dev/uwcc` WMI notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UwccHotkeyEvent {
    FnLockToggle,
    WinLockToggle,
    FnF4,
    TouchpadToggle,
    PerformanceModeCycle,
    KeyboardBrightnessUp,
    KeyboardBrightnessDown,
    WebcamToggle,
    FanBoostToggle,
    Unknown(u32),
}

/// Translates a raw [`UwccWmiEvent`] into a semantic [`UwccHotkeyEvent`].
///
/// Note on `Fn+F2` (Win-Lock): Uniwill `0x1A` emits a paired status code (`0x0040`/`0x0041`)
/// followed ~200 ms later by `0x00A5` (`WIN_LOCK_TOGGLE`). Only `0x00A5` maps to
/// [`UwccHotkeyEvent::WinLockToggle`] so `KEY_PROG3` fires once per press rather than twice.
pub fn translate_wmi_event(event: UwccWmiEvent) -> UwccHotkeyEvent {
    match event.code {
        wmi_code::FN_LOCK_TOGGLE => UwccHotkeyEvent::FnLockToggle,
        wmi_code::WIN_LOCK_TOGGLE => UwccHotkeyEvent::WinLockToggle,
        wmi_code::FN_F4_HOTKEY => UwccHotkeyEvent::FnF4,
        wmi_code::TOUCHPAD_TOGGLE_ON | wmi_code::TOUCHPAD_TOGGLE_OFF => {
            UwccHotkeyEvent::TouchpadToggle
        }
        wmi_code::PERF_MODE_CYCLE => UwccHotkeyEvent::PerformanceModeCycle,
        wmi_code::KBD_BRIGHTNESS_UP => UwccHotkeyEvent::KeyboardBrightnessUp,
        wmi_code::KBD_BRIGHTNESS_DOWN => UwccHotkeyEvent::KeyboardBrightnessDown,
        wmi_code::WEBCAM_TOGGLE | wmi_code::WEBCAM_OFF => UwccHotkeyEvent::WebcamToggle,
        wmi_code::FAN_BOOST_TOGGLE => UwccHotkeyEvent::FanBoostToggle,
        other => UwccHotkeyEvent::Unknown(other),
    }
}

/// Maps a semantic [`UwccHotkeyEvent`] to a Linux input keycode for `/dev/uinput` injection.
pub fn hotkey_to_linux_keycode(event: UwccHotkeyEvent) -> Option<u16> {
    match event {
        UwccHotkeyEvent::FnLockToggle => Some(linux_key::KEY_FN_ESC),
        UwccHotkeyEvent::WinLockToggle => Some(linux_key::KEY_PROG3),
        UwccHotkeyEvent::FnF4 => Some(linux_key::KEY_F15),
        UwccHotkeyEvent::TouchpadToggle => Some(linux_key::KEY_TOUCHPAD_TOGGLE),
        UwccHotkeyEvent::PerformanceModeCycle => Some(linux_key::KEY_PROG1),
        UwccHotkeyEvent::KeyboardBrightnessUp => Some(linux_key::KEY_KBDILLUMUP),
        UwccHotkeyEvent::KeyboardBrightnessDown => Some(linux_key::KEY_KBDILLUMDOWN),
        UwccHotkeyEvent::WebcamToggle => Some(linux_key::KEY_CAMERA),
        UwccHotkeyEvent::FanBoostToggle => Some(linux_key::KEY_PROG2),
        UwccHotkeyEvent::Unknown(_) => None,
    }
}

/// Virtual input key emitter trait decoupled from Linux `/dev/uinput`.
pub trait UinputEmitter: Send + Sync {
    /// Emits a single key press + release + sync sequence for `keycode`.
    fn emit_key_click(&self, keycode: u16) -> Result<(), PlatformError>;

    /// Translates and emits a semantic [`UwccHotkeyEvent`]. Returns `Ok(true)` if a key
    /// was emitted, or `Ok(false)` for unmapped [`UwccHotkeyEvent::Unknown`] events.
    fn emit_hotkey(&self, event: UwccHotkeyEvent) -> Result<bool, PlatformError> {
        match hotkey_to_linux_keycode(event) {
            Some(code) => {
                self.emit_key_click(code)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Convenience pipeline: decodes a raw [`UwccWmiEvent`] and emits its keycode if mapped.
    fn handle_wmi_event(&self, event: UwccWmiEvent) -> Result<UwccHotkeyEvent, PlatformError> {
        let hotkey = translate_wmi_event(event);
        let _ = self.emit_hotkey(hotkey)?;
        Ok(hotkey)
    }
}

/// Deterministic in-memory mock [`UinputEmitter`] recording emitted Linux keycodes.
#[derive(Debug, Default)]
pub struct MockUinputEmitter {
    fail_emit: AtomicBool,
    emitted: Mutex<Vec<u16>>,
}

impl MockUinputEmitter {
    pub fn new() -> Self {
        Self {
            fail_emit: AtomicBool::new(false),
            emitted: Mutex::new(Vec::new()),
        }
    }

    pub fn set_fail(&self, fail: bool) {
        self.fail_emit.store(fail, Ordering::SeqCst);
    }

    pub fn emitted_keys(&self) -> Vec<u16> {
        self.emitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear(&self) {
        self.emitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl UinputEmitter for MockUinputEmitter {
    fn emit_key_click(&self, keycode: u16) -> Result<(), PlatformError> {
        if self.fail_emit.load(Ordering::SeqCst) {
            return Err(PlatformError::Unavailable);
        }
        self.emitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(keycode);
        Ok(())
    }
}

/// Linux `/dev/uinput` virtual keyboard emitter opened with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`.
#[cfg(unix)]
pub struct LinuxUinputEmitter {
    file: Mutex<File>,
}

#[cfg(unix)]
mod linux_uinput_abi {
    use nix::libc;

    pub const EV_SYN: u16 = 0x00;
    pub const EV_KEY: u16 = 0x01;
    pub const SYN_REPORT: u16 = 0x00;
    pub const BUS_VIRTUAL: u16 = 0x06;

    pub const UINPUT_MAX_NAME_SIZE: usize = 80;

    #[repr(C)]
    pub struct InputId {
        pub bustype: u16,
        pub vendor: u16,
        pub product: u16,
        pub version: u16,
    }

    #[repr(C)]
    pub struct UinputSetup {
        pub id: InputId,
        pub name: [libc::c_char; UINPUT_MAX_NAME_SIZE],
        pub ff_effects_max: u32,
    }

    #[repr(C)]
    pub struct InputEvent {
        pub tv_sec: libc::c_ulong,
        pub tv_usec: libc::c_ulong,
        pub type_: u16,
        pub code: u16,
        pub value: i32,
    }

    const _: () =
        assert!(std::mem::size_of::<InputEvent>() == std::mem::size_of::<libc::c_ulong>() * 2 + 8);
    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(std::mem::size_of::<InputEvent>() == 24);

    const UINPUT_MAGIC: u8 = b'U';
    #[allow(clippy::unnecessary_cast)]
    pub const UI_DEV_CREATE: u64 = nix::request_code_none!(UINPUT_MAGIC, 1) as u64;
    #[allow(clippy::unnecessary_cast)]
    pub const UI_DEV_DESTROY: u64 = nix::request_code_none!(UINPUT_MAGIC, 2) as u64;
    pub const UI_DEV_SETUP: u64 =
        nix::request_code_write!(UINPUT_MAGIC, 3, std::mem::size_of::<UinputSetup>()) as u64;
    pub const UI_SET_EVBIT: u64 =
        nix::request_code_write!(UINPUT_MAGIC, 100, std::mem::size_of::<libc::c_int>()) as u64;
    pub const UI_SET_KEYBIT: u64 =
        nix::request_code_write!(UINPUT_MAGIC, 101, std::mem::size_of::<libc::c_int>()) as u64;
}

#[cfg(unix)]
impl LinuxUinputEmitter {
    /// Opens `/dev/uinput` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` and registers supported hotkey codes.
    pub fn open_default() -> Result<Self, PlatformError> {
        Self::open(UINPUT_DEVICE_PATH)
    }

    /// Opens a uinput character device at `path` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, PlatformError> {
        let path_buf = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path_buf)
            .map_err(|source| {
                PlatformError::Ioctl(crate::ioctl::IoctlError::OpenDevice {
                    path: path_buf.clone(),
                    source,
                })
            })?;
        {
            use std::os::unix::fs::FileTypeExt;
            let meta = file.metadata().map_err(|source| {
                PlatformError::Ioctl(crate::ioctl::IoctlError::OpenDevice {
                    path: path_buf.clone(),
                    source,
                })
            })?;
            if !meta.file_type().is_char_device() {
                return Err(PlatformError::Ioctl(crate::ioctl::IoctlError::OpenDevice {
                    path: path_buf,
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "device path is not a character device",
                    ),
                }));
            }
        }

        let fd = file.as_raw_fd();
        let ioctl_int = |req: u64, val: libc::c_int| -> Result<(), PlatformError> {
            // SAFETY: Standard Linux uinput `_IOW('U', nr, int)` ioctl taking an integer argument.
            crate::ioctl::retry_eintr(|| unsafe { libc::ioctl(fd, req as _, val) }).map_err(
                |source| {
                    PlatformError::Ioctl(crate::ioctl::IoctlError::IoctlFailed {
                        request: req,
                        source: std::io::Error::from(source),
                    })
                },
            )?;
            Ok(())
        };

        ioctl_int(
            linux_uinput_abi::UI_SET_EVBIT,
            libc::c_int::from(linux_uinput_abi::EV_KEY),
        )?;
        ioctl_int(
            linux_uinput_abi::UI_SET_EVBIT,
            libc::c_int::from(linux_uinput_abi::EV_SYN),
        )?;

        let supported_keys = [
            linux_key::KEY_PROG1,
            linux_key::KEY_PROG2,
            linux_key::KEY_SCREENLOCK,
            linux_key::KEY_F13,
            linux_key::KEY_F14,
            linux_key::KEY_F15,
            linux_key::KEY_F16,
            linux_key::KEY_F17,
            linux_key::KEY_F18,
            linux_key::KEY_F19,
            linux_key::KEY_F20,
            linux_key::KEY_F21,
            linux_key::KEY_PROG3,
            linux_key::KEY_CAMERA,
            linux_key::KEY_KBDILLUMDOWN,
            linux_key::KEY_KBDILLUMUP,
            linux_key::KEY_FN_ESC,
            linux_key::KEY_TOUCHPAD_TOGGLE,
            linux_key::KEY_SELECTIVE_SCREENSHOT,
        ];
        for key in supported_keys {
            ioctl_int(linux_uinput_abi::UI_SET_KEYBIT, libc::c_int::from(key))?;
        }

        let mut name_buf = [0 as libc::c_char; linux_uinput_abi::UINPUT_MAX_NAME_SIZE];
        let device_name = b"UCC WMI Hotkeys";
        for (dst, &src) in name_buf.iter_mut().zip(device_name.iter()) {
            *dst = src as libc::c_char;
        }
        let setup = linux_uinput_abi::UinputSetup {
            id: linux_uinput_abi::InputId {
                bustype: linux_uinput_abi::BUS_VIRTUAL,
                vendor: 0x1D6B,
                product: 0x001A,
                version: 1,
            },
            name: name_buf,
            ff_effects_max: 0,
        };

        // SAFETY: `UI_DEV_SETUP` expects a valid pointer to `UinputSetup`.
        crate::ioctl::retry_eintr(|| unsafe {
            libc::ioctl(
                fd,
                linux_uinput_abi::UI_DEV_SETUP as _,
                &setup as *const linux_uinput_abi::UinputSetup,
            )
        })
        .map_err(|source| {
            PlatformError::Ioctl(crate::ioctl::IoctlError::IoctlFailed {
                request: linux_uinput_abi::UI_DEV_SETUP,
                source: std::io::Error::from(source),
            })
        })?;

        // SAFETY: `UI_DEV_CREATE` takes no arguments.
        crate::ioctl::retry_eintr(|| unsafe {
            libc::ioctl(fd, linux_uinput_abi::UI_DEV_CREATE as _)
        })
        .map_err(|source| {
            PlatformError::Ioctl(crate::ioctl::IoctlError::IoctlFailed {
                request: linux_uinput_abi::UI_DEV_CREATE,
                source: std::io::Error::from(source),
            })
        })?;

        Ok(Self {
            file: Mutex::new(file),
        })
    }

    fn build_key_click_batch(keycode: u16) -> [linux_uinput_abi::InputEvent; 4] {
        [
            linux_uinput_abi::InputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_: linux_uinput_abi::EV_KEY,
                code: keycode,
                value: 1,
            },
            linux_uinput_abi::InputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_: linux_uinput_abi::EV_SYN,
                code: linux_uinput_abi::SYN_REPORT,
                value: 0,
            },
            linux_uinput_abi::InputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_: linux_uinput_abi::EV_KEY,
                code: keycode,
                value: 0,
            },
            linux_uinput_abi::InputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_: linux_uinput_abi::EV_SYN,
                code: linux_uinput_abi::SYN_REPORT,
                value: 0,
            },
        ]
    }

    fn write_events_retry(
        writer: &mut impl Write,
        mut buf: &[u8],
    ) -> Result<usize, (usize, Option<std::io::Error>)> {
        const MAX_EAGAIN_RETRIES: u8 = 5;
        const MAX_EINTR_RETRIES: u8 = 16;
        let event_size = std::mem::size_of::<linux_uinput_abi::InputEvent>();
        let mut written = 0usize;
        let mut eagain_retries = 0u8;
        let mut eintr_retries = 0u8;

        while !buf.is_empty() {
            match writer.write(buf) {
                Ok(0) => return Err((written, None)),
                Ok(n) => {
                    if n % event_size != 0 {
                        return Err((written, None));
                    }
                    written += n;
                    buf = &buf[n..];
                    eagain_retries = 0;
                    eintr_retries = 0;
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
                    eintr_retries += 1;
                    if eintr_retries > MAX_EINTR_RETRIES {
                        return Err((written, Some(err)));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    eagain_retries += 1;
                    if eagain_retries > MAX_EAGAIN_RETRIES {
                        return Err((written, Some(err)));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(err) => return Err((written, Some(err))),
            }
        }
        Ok(written)
    }

    fn write_release_best_effort(writer: &mut impl Write, release_buf: &[u8]) {
        if let Err((_, Some(err))) = Self::write_events_retry(writer, release_buf) {
            if !matches!(
                err.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            ) {
                tracing::warn!(
                    error = %err,
                    "Best-effort uinput key-up release write failed"
                );
            }
        }
    }

    fn write_batch_all(writer: &mut impl Write, full_buf: &[u8]) -> Result<(), PlatformError> {
        let event_size = std::mem::size_of::<linux_uinput_abi::InputEvent>();
        let key_down_len = 2 * event_size;
        match Self::write_events_retry(writer, full_buf) {
            Ok(_) => Ok(()),
            Err((written, _)) => {
                // If at least the key-down event was emitted and the batch was not finished,
                // attempt a best-effort key-up + SYN_REPORT so the key never gets stuck pressed.
                if written >= event_size
                    && written < full_buf.len()
                    && full_buf.len() >= 4 * event_size
                {
                    Self::write_release_best_effort(
                        writer,
                        &full_buf[key_down_len..4 * event_size],
                    );
                }
                Err(PlatformError::Unavailable)
            }
        }
    }
}

#[cfg(unix)]
impl UinputEmitter for LinuxUinputEmitter {
    fn emit_key_click(&self, keycode: u16) -> Result<(), PlatformError> {
        let events = Self::build_key_click_batch(keycode);
        // SAFETY: `[InputEvent; 4]` is a contiguous array of plain `#[repr(C)]` POD structs.
        let bytes = unsafe {
            std::slice::from_raw_parts(events.as_ptr().cast::<u8>(), std::mem::size_of_val(&events))
        };
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        Self::write_batch_all(&mut *guard, bytes)
    }
}

#[cfg(unix)]
impl Drop for LinuxUinputEmitter {
    fn drop(&mut self) {
        let guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `UI_DEV_DESTROY` takes no arguments on an open uinput fd.
        let _ = crate::ioctl::retry_eintr(|| unsafe {
            libc::ioctl(guard.as_raw_fd(), linux_uinput_abi::UI_DEV_DESTROY as _)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wmi_codes_match_upstream_uniwill_wmi_h() {
        assert_eq!(wmi_code::OSD_CAPSLOCK, 0x0001);
        assert_eq!(wmi_code::OSD_NUMLOCK, 0x0002);
        assert_eq!(wmi_code::TOUCHPAD_TOGGLE_ON, 0x0004);
        assert_eq!(wmi_code::TOUCHPAD_TOGGLE_OFF, 0x0005);
        assert_eq!(wmi_code::TOUCHPAD_TOGGLE, 0x0005);
        assert_eq!(wmi_code::WIN_LOCK_DISABLE, 0x0040);
        assert_eq!(wmi_code::WIN_LOCK_ENABLE, 0x0041);
        assert_eq!(wmi_code::FN_F4_HOTKEY, 0x00A4);
        assert_eq!(wmi_code::WIN_LOCK_TOGGLE, 0x00A5);
        assert_eq!(wmi_code::FAN_BOOST_TOGGLE, 0x00A7);
        assert_eq!(wmi_code::DC_ADAPTER_CHANGED, 0x00AB);
        assert_eq!(wmi_code::BATTERY_ALERT, 0x00AE);
        assert_eq!(wmi_code::PERF_MODE_CYCLE, 0x00B0);
        assert_eq!(wmi_code::KBD_BRIGHTNESS_DOWN, 0x00B1);
        assert_eq!(wmi_code::KBD_BRIGHTNESS_UP, 0x00B2);
        assert_eq!(wmi_code::FN_LOCK_TOGGLE, 0x00B8);
        assert_eq!(wmi_code::EV_SAFETY, 0x00BB);
        assert_eq!(wmi_code::OSD_STATUS_C1, 0x00C1);
        assert_eq!(wmi_code::EV_HWOC, 0x00C2);
        assert_eq!(wmi_code::WEBCAM_TOGGLE, 0x00CF);
        assert_eq!(wmi_code::WEBCAM_OFF, 0x00D0);
        assert_eq!(wmi_code::OSD_STATUS_D1, 0x00D1);

        assert_eq!(linux_key::KEY_SCREENLOCK, 152);
        assert_eq!(linux_key::KEY_F13, 183);
        assert_eq!(linux_key::KEY_F14, 184);
        assert_eq!(linux_key::KEY_F15, 185);
        assert_eq!(linux_key::KEY_F16, 186);
        assert_eq!(linux_key::KEY_F17, 187);
        assert_eq!(linux_key::KEY_F18, 188);
        assert_eq!(linux_key::KEY_F19, 189);
        assert_eq!(linux_key::KEY_F20, 190);
        assert_eq!(linux_key::KEY_F21, 191);

        let evt = |code| UwccWmiEvent {
            timestamp_ns: 1,
            code,
            payload: 0,
        };
        assert_eq!(
            translate_wmi_event(evt(wmi_code::TOUCHPAD_TOGGLE)),
            UwccHotkeyEvent::TouchpadToggle
        );
        assert_eq!(
            translate_wmi_event(evt(wmi_code::TOUCHPAD_TOGGLE_ON)),
            UwccHotkeyEvent::TouchpadToggle
        );
        assert_eq!(
            translate_wmi_event(evt(wmi_code::WIN_LOCK_TOGGLE)),
            UwccHotkeyEvent::WinLockToggle
        );
        assert_eq!(
            translate_wmi_event(evt(wmi_code::FN_F4_HOTKEY)),
            UwccHotkeyEvent::FnF4
        );
        assert_eq!(
            hotkey_to_linux_keycode(UwccHotkeyEvent::FnF4),
            Some(linux_key::KEY_F15)
        );
        assert_eq!(
            translate_wmi_event(evt(wmi_code::KBD_BRIGHTNESS_DOWN)),
            UwccHotkeyEvent::KeyboardBrightnessDown
        );
        assert_eq!(
            translate_wmi_event(evt(wmi_code::WEBCAM_TOGGLE)),
            UwccHotkeyEvent::WebcamToggle
        );
        assert_eq!(
            translate_wmi_event(evt(wmi_code::WEBCAM_OFF)),
            UwccHotkeyEvent::WebcamToggle
        );
        assert_eq!(
            hotkey_to_linux_keycode(UwccHotkeyEvent::WebcamToggle),
            Some(linux_key::KEY_CAMERA)
        );
        assert_eq!(
            translate_wmi_event(evt(wmi_code::FAN_BOOST_TOGGLE)),
            UwccHotkeyEvent::FanBoostToggle
        );

        // Status/OSD EC events (including Fn+F2 paired status codes 0x0040/0x0041) must not emit uinput keys
        for sys_code in [
            wmi_code::OSD_CAPSLOCK,
            wmi_code::OSD_NUMLOCK,
            wmi_code::WIN_LOCK_DISABLE,
            wmi_code::WIN_LOCK_ENABLE,
            wmi_code::DC_ADAPTER_CHANGED,
            wmi_code::BATTERY_ALERT,
            wmi_code::EV_SAFETY,
            wmi_code::OSD_STATUS_C1,
            wmi_code::EV_HWOC,
            wmi_code::OSD_STATUS_D1,
        ] {
            let translated = translate_wmi_event(evt(sys_code));
            assert_eq!(translated, UwccHotkeyEvent::Unknown(sys_code));
            assert_eq!(hotkey_to_linux_keycode(translated), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_batch_all_emits_best_effort_key_up_after_key_down_failure() {
        struct PartialFailWriter {
            event_size: usize,
            call_idx: usize,
            written: Vec<u8>,
        }

        impl Write for PartialFailWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.call_idx += 1;
                match self.call_idx {
                    // First call: accept only key-down + SYN_REPORT (first 2 InputEvents)
                    1 => {
                        let take = (2 * self.event_size).min(buf.len());
                        self.written.extend_from_slice(&buf[..take]);
                        Ok(take)
                    }
                    // Second call: fail the normal key-up write
                    2 => Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "transient uinput failure",
                    )),
                    // Third call: accept best-effort recovery key-up + SYN_REPORT
                    _ => {
                        self.written.extend_from_slice(buf);
                        Ok(buf.len())
                    }
                }
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let events = LinuxUinputEmitter::build_key_click_batch(linux_key::KEY_PROG1);
        let event_size = std::mem::size_of::<linux_uinput_abi::InputEvent>();
        let bytes = unsafe {
            std::slice::from_raw_parts(events.as_ptr().cast::<u8>(), std::mem::size_of_val(&events))
        };

        let mut writer = PartialFailWriter {
            event_size,
            call_idx: 0,
            written: Vec::new(),
        };
        let err = LinuxUinputEmitter::write_batch_all(&mut writer, bytes)
            .expect_err("original write failure must still be returned");
        assert!(matches!(err, PlatformError::Unavailable));
        // The full 4-event sequence (key-down + SYN + recovery key-up + SYN) must be present
        assert_eq!(writer.written.len(), 4 * event_size);
        assert_eq!(&writer.written[..], bytes);
    }

    #[cfg(unix)]
    #[test]
    fn write_batch_all_does_not_emit_key_up_when_first_write_fails() {
        struct ImmediateFailWriter {
            calls: usize,
        }

        impl Write for ImmediateFailWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                self.calls += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "immediate failure",
                ))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let events = LinuxUinputEmitter::build_key_click_batch(linux_key::KEY_PROG1);
        let bytes = unsafe {
            std::slice::from_raw_parts(events.as_ptr().cast::<u8>(), std::mem::size_of_val(&events))
        };
        let mut writer = ImmediateFailWriter { calls: 0 };
        let err = LinuxUinputEmitter::write_batch_all(&mut writer, bytes).unwrap_err();
        assert!(matches!(err, PlatformError::Unavailable));
        assert_eq!(writer.calls, 1, "no spurious key-up should be sent");
    }
}
