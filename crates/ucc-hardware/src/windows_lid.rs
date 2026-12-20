// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows lid switch notification (`GUID_LIDSWITCH_STATE_CHANGE`) abstraction (`M15.3`).
//!
//! Parses `WM_POWERBROADCAST` / `PBT_POWERSETTINGCHANGE` (`POWERBROADCAST_SETTING`)
//! binary payloads, tracks deduplicated lid open/closed transitions, and manages
//! `RegisterPowerSettingNotification` / `UnregisterPowerSettingNotification` handles
//! with automatic RAII unregistration on drop.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// Binary-compatible Windows `GUID` structure (`repr(C)`), aliased to [`crate::WinGuid`].
pub type LidGuid = crate::WinGuid;

/// Windows lid switch power setting GUID (`{BA3E0F4D-B817-4094-A2D1-D56379E6A0F3}`).
pub const GUID_LIDSWITCH_STATE_CHANGE: LidGuid = LidGuid::new(
    0xBA3E_0F4D,
    0xB817,
    0x4094,
    [0xA2, 0xD1, 0xD5, 0x63, 0x79, 0xE6, 0xA0, 0xF3],
);

/// Little-endian 16-byte wire representation of [`GUID_LIDSWITCH_STATE_CHANGE`].
pub const GUID_LIDSWITCH_STATE_CHANGE_BYTES: [u8; 16] = GUID_LIDSWITCH_STATE_CHANGE.to_le_bytes();

/// Win32 `DEVICE_NOTIFY_WINDOW_HANDLE` flag for `RegisterPowerSettingNotification`.
pub const DEVICE_NOTIFY_WINDOW_HANDLE: u32 = 0x0000_0000;

/// Win32 `DEVICE_NOTIFY_SERVICE_HANDLE` flag for `RegisterPowerSettingNotification`.
pub const DEVICE_NOTIFY_SERVICE_HANDLE: u32 = 0x0000_0001;

/// Physical laptop lid switch state reported by Windows `GUID_LIDSWITCH_STATE_CHANGE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum LidSwitchState {
    Closed = 0,
    Open = 1,
}

impl LidSwitchState {
    /// Converts a raw Windows lid switch `DWORD` (`0` = closed, `1` = open).
    pub const fn from_raw(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Closed),
            1 => Some(Self::Open),
            _ => None,
        }
    }

    /// Returns the raw Windows `DWORD` value (`0` = closed, `1` = open).
    pub const fn as_raw(self) -> u32 {
        self as u32
    }
}

/// Decoded Win32 `POWERBROADCAST_SETTING` binary structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerBroadcastSetting {
    pub power_setting: [u8; 16],
    pub data_length: u32,
    pub data: Vec<u8>,
}

impl PowerBroadcastSetting {
    /// Parses a raw little-endian `POWERBROADCAST_SETTING` buffer (`16-byte GUID + u32 length + payload`).
    pub fn parse(raw: &[u8]) -> Option<Self> {
        if raw.len() < 20 {
            return None;
        }
        let mut power_setting = [0u8; 16];
        power_setting.copy_from_slice(&raw[0..16]);
        let data_length = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
        let end = 20usize.checked_add(data_length as usize)?;
        if raw.len() < end {
            return None;
        }
        Some(Self {
            power_setting,
            data_length,
            data: raw[20..end].to_vec(),
        })
    }

    /// Interprets this power broadcast setting as a [`LidSwitchState`] if its GUID matches.
    pub fn as_lid_state(&self) -> Option<LidSwitchState> {
        parse_lid_power_broadcast(&self.power_setting, &self.data)
    }
}

/// Parses a `GUID_LIDSWITCH_STATE_CHANGE` power broadcast payload into [`LidSwitchState`].
///
/// Accepts the standard 4-byte little-endian Windows `DWORD` payload (and single-byte
/// `0`/`1` payloads), returning `None` for any non-lid GUID, malformed length, or
/// unrecognized state code.
pub fn parse_lid_power_broadcast(guid_bytes: &[u8; 16], data: &[u8]) -> Option<LidSwitchState> {
    if guid_bytes != &GUID_LIDSWITCH_STATE_CHANGE_BYTES {
        return None;
    }
    match data.len() {
        4 => {
            let value = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            LidSwitchState::from_raw(value)
        }
        1 => LidSwitchState::from_raw(u32::from(data[0])),
        _ => None,
    }
}

/// Errors returned by Windows lid switch notification registration and lifecycle operations.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum WindowsLidError {
    #[error("Windows lid switch notification transport is unavailable")]
    Unavailable,
    #[error("Lid switch notification is already registered")]
    AlreadyRegistered,
    #[error("Lid switch notification is not currently registered")]
    NotRegistered,
    #[error("Invalid lid notification argument: {0}")]
    InvalidArgument(&'static str),
    #[error("Win32 {api} failed with error code {code:#010x}")]
    Win32Error { api: &'static str, code: u32 },
}

/// Opaque power setting notification handle returned by `RegisterPowerSettingNotification`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LidRegistrationHandle(usize);

impl LidRegistrationHandle {
    /// Returns the underlying raw handle value for diagnostics or FFI logging.
    pub const fn as_raw(self) -> usize {
        self.0
    }
}

/// Low-level transport seam over `user32.dll` power setting notifications.
pub trait WindowsLidTransport: Send + Sync {
    /// Returns `true` when notification registration is available.
    fn is_available(&self) -> bool;

    /// Registers for `GUID_LIDSWITCH_STATE_CHANGE` notifications on `recipient_handle`.
    fn register_lid_notification(
        &self,
        recipient_handle: usize,
        flags: u32,
    ) -> Result<LidRegistrationHandle, WindowsLidError>;

    /// Unregisters an active power setting notification handle.
    fn unregister_lid_notification(
        &self,
        handle: LidRegistrationHandle,
    ) -> Result<(), WindowsLidError>;
}

/// Deterministic in-memory mock [`WindowsLidTransport`] tracking registration handles.
#[derive(Debug)]
pub struct MockWindowsLidTransport {
    available: Mutex<bool>,
    fail_register: Mutex<bool>,
    next_handle: Mutex<usize>,
    active_handles: Mutex<Vec<LidRegistrationHandle>>,
    unregistered_handles: Mutex<Vec<LidRegistrationHandle>>,
}

impl Default for MockWindowsLidTransport {
    fn default() -> Self {
        Self::new(true)
    }
}

impl MockWindowsLidTransport {
    /// Creates a mock lid transport with initial availability state.
    pub fn new(available: bool) -> Self {
        Self {
            available: Mutex::new(available),
            fail_register: Mutex::new(false),
            next_handle: Mutex::new(1),
            active_handles: Mutex::new(Vec::new()),
            unregistered_handles: Mutex::new(Vec::new()),
        }
    }

    /// Toggles transport availability.
    pub fn set_available(&self, available: bool) {
        *self.available.lock().unwrap_or_else(|e| e.into_inner()) = available;
    }

    /// Forces registration attempts to fail.
    pub fn set_fail_register(&self, fail: bool) {
        *self.fail_register.lock().unwrap_or_else(|e| e.into_inner()) = fail;
    }

    /// Returns all currently active (registered and not yet unregistered) handles.
    pub fn active_handles(&self) -> Vec<LidRegistrationHandle> {
        self.active_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns all handles that have been unregistered.
    pub fn unregistered_handles(&self) -> Vec<LidRegistrationHandle> {
        self.unregistered_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl WindowsLidTransport for MockWindowsLidTransport {
    fn is_available(&self) -> bool {
        *self.available.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn register_lid_notification(
        &self,
        recipient_handle: usize,
        _flags: u32,
    ) -> Result<LidRegistrationHandle, WindowsLidError> {
        if !self.is_available() || *self.fail_register.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(WindowsLidError::Unavailable);
        }
        if recipient_handle == 0 {
            return Err(WindowsLidError::InvalidArgument(
                "Recipient handle must be non-zero",
            ));
        }
        let handle = {
            let mut next = self.next_handle.lock().unwrap_or_else(|e| e.into_inner());
            let current = *next;
            *next = next.saturating_add(1);
            LidRegistrationHandle(current)
        };
        self.active_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handle);
        Ok(handle)
    }

    fn unregister_lid_notification(
        &self,
        handle: LidRegistrationHandle,
    ) -> Result<(), WindowsLidError> {
        let mut active = self
            .active_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(pos) = active.iter().position(|h| *h == handle) else {
            return Err(WindowsLidError::NotRegistered);
        };
        active.remove(pos);
        self.unregistered_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handle);
        Ok(())
    }
}

type LidStateCallback = Arc<dyn Fn(LidSwitchState) + Send + Sync>;

const MAX_LID_TRANSITIONS: usize = 1024;

#[derive(Default)]
struct LidMonitorState {
    current_state: Option<LidSwitchState>,
    transitions: VecDeque<LidSwitchState>,
}

/// Monitors Windows lid switch power broadcasts with deduplicated state tracking and RAII cleanup.
pub struct WindowsLidMonitor {
    transport: Arc<dyn WindowsLidTransport>,
    handle: Mutex<Option<LidRegistrationHandle>>,
    state: Mutex<LidMonitorState>,
    callbacks: Mutex<Vec<LidStateCallback>>,
}

impl WindowsLidMonitor {
    /// Creates an unregistered lid monitor backed by `transport`.
    pub fn new(transport: Arc<dyn WindowsLidTransport>) -> Self {
        Self {
            transport,
            handle: Mutex::new(None),
            state: Mutex::new(LidMonitorState::default()),
            callbacks: Mutex::new(Vec::new()),
        }
    }

    /// Registers for Windows lid switch notifications on `recipient_handle`.
    pub fn register(
        &self,
        recipient_handle: usize,
        flags: u32,
    ) -> Result<LidRegistrationHandle, WindowsLidError> {
        let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return Err(WindowsLidError::AlreadyRegistered);
        }
        let handle = self
            .transport
            .register_lid_notification(recipient_handle, flags)?;
        *guard = Some(handle);
        Ok(handle)
    }

    /// Unregisters the active lid switch notification handle if registered.
    pub fn unregister(&self) -> Result<(), WindowsLidError> {
        const ERROR_INVALID_HANDLE: u32 = 6;
        let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        let handle = (*guard).ok_or(WindowsLidError::NotRegistered)?;
        match self.transport.unregister_lid_notification(handle) {
            Ok(()) => {
                *guard = None;
                Ok(())
            }
            Err(err @ WindowsLidError::NotRegistered)
            | Err(
                err @ WindowsLidError::Win32Error {
                    code: ERROR_INVALID_HANDLE,
                    ..
                },
            ) => {
                *guard = None;
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    /// Returns `true` while a notification handle is actively registered.
    pub fn is_registered(&self) -> bool {
        self.handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Returns the active registration handle if registered.
    pub fn handle(&self) -> Option<LidRegistrationHandle> {
        *self.handle.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Attaches a callback invoked whenever the lid state changes (deduplicated).
    pub fn on_state_change<F>(&self, callback: F)
    where
        F: Fn(LidSwitchState) + Send + Sync + 'static,
    {
        const MAX_LID_CALLBACKS: usize = 64;
        let mut callbacks = self.callbacks.lock().unwrap_or_else(|e| e.into_inner());
        if callbacks.len() < MAX_LID_CALLBACKS {
            callbacks.push(Arc::new(callback));
        }
    }

    /// Processes a `(guid_bytes, data)` pair from `PBT_POWERSETTINGCHANGE`.
    ///
    /// Returns `Some(new_state)` only when the payload is a valid lid switch state
    /// and differs from the last observed state; duplicate states are suppressed.
    pub fn handle_power_broadcast(
        &self,
        guid_bytes: &[u8; 16],
        data: &[u8],
    ) -> Option<LidSwitchState> {
        let next_state = parse_lid_power_broadcast(guid_bytes, data)?;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.current_state == Some(next_state) {
                return None;
            }
            st.current_state = Some(next_state);
            if st.transitions.len() >= MAX_LID_TRANSITIONS {
                st.transitions.pop_front();
            }
            st.transitions.push_back(next_state);
        }

        let callbacks: Vec<LidStateCallback> = self
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for cb in callbacks {
            cb(next_state);
        }
        Some(next_state)
    }

    /// Parses and processes a raw `POWERBROADCAST_SETTING` binary buffer.
    pub fn handle_raw_broadcast(&self, raw: &[u8]) -> Option<LidSwitchState> {
        if raw.len() < 20 {
            return None;
        }
        let data_length = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
        let end = 20usize.checked_add(data_length as usize)?;
        if end > raw.len() {
            return None;
        }
        let guid_bytes: &[u8; 16] = raw[0..16].try_into().ok()?;
        self.handle_power_broadcast(guid_bytes, &raw[20..end])
    }

    /// Returns the most recently observed lid switch state, if any.
    pub fn current_state(&self) -> Option<LidSwitchState> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_state
    }

    /// Returns the deduplicated history of observed lid switch transitions.
    pub fn transitions(&self) -> Vec<LidSwitchState> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .transitions
            .iter()
            .copied()
            .collect()
    }
}

impl Drop for WindowsLidMonitor {
    fn drop(&mut self) {
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            if let Err(err) = self.transport.unregister_lid_notification(handle) {
                tracing::warn!(%err, "failed to unregister Windows lid notification");
            }
        }
    }
}

#[cfg(windows)]
mod win32 {
    use super::{
        LidGuid, LidRegistrationHandle, WindowsLidError, WindowsLidTransport,
        DEVICE_NOTIFY_SERVICE_HANDLE, DEVICE_NOTIFY_WINDOW_HANDLE, GUID_LIDSWITCH_STATE_CHANGE,
    };
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::sync::{Mutex, OnceLock};

    #[link(name = "user32")]
    extern "system" {
        fn IsWindow(h_wnd: *mut c_void) -> i32;
        fn RegisterPowerSettingNotification(
            h_recipient: *mut c_void,
            power_setting_guid: *const LidGuid,
            flags: u32,
        ) -> *mut c_void;
        fn UnregisterPowerSettingNotification(handle: *mut c_void) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLastError() -> u32;
    }

    fn active_win32_handles() -> &'static Mutex<HashSet<usize>> {
        static HANDLES: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
        HANDLES.get_or_init(|| Mutex::new(HashSet::new()))
    }

    unsafe fn register_raw_checked(
        recipient_handle: usize,
        flags: u32,
    ) -> Result<LidRegistrationHandle, WindowsLidError> {
        let handle = unsafe {
            RegisterPowerSettingNotification(
                recipient_handle as *mut c_void,
                &GUID_LIDSWITCH_STATE_CHANGE,
                flags,
            )
        };
        if handle.is_null() {
            let code = unsafe { GetLastError() };
            return Err(WindowsLidError::Win32Error {
                api: "RegisterPowerSettingNotification",
                code,
            });
        }
        let raw = handle as usize;
        active_win32_handles()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(raw);
        Ok(LidRegistrationHandle(raw))
    }

    /// Native Windows `user32.dll` [`WindowsLidTransport`] implementation.
    ///
    /// Pair with [`super::WindowsLidMonitor`] or [`Win32LidNotificationGuard`] for
    /// automatic RAII unregistration on drop.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Win32LidTransport;

    impl Win32LidTransport {
        pub fn new() -> Self {
            Self
        }
    }

    impl WindowsLidTransport for Win32LidTransport {
        fn is_available(&self) -> bool {
            true
        }

        fn register_lid_notification(
            &self,
            recipient_handle: usize,
            flags: u32,
        ) -> Result<LidRegistrationHandle, WindowsLidError> {
            if recipient_handle == 0 {
                return Err(WindowsLidError::InvalidArgument(
                    "Recipient handle must be non-zero",
                ));
            }
            if flags != DEVICE_NOTIFY_WINDOW_HANDLE {
                return Err(WindowsLidError::InvalidArgument(
                    "Safe register_lid_notification only supports DEVICE_NOTIFY_WINDOW_HANDLE; use unsafe Win32LidNotificationGuard::register_service_handle for SERVICE_STATUS_HANDLE",
                ));
            }
            if unsafe { IsWindow(recipient_handle as *mut c_void) } == 0 {
                return Err(WindowsLidError::InvalidArgument(
                    "Recipient handle is not a valid Win32 HWND",
                ));
            }
            // SAFETY: `flags == DEVICE_NOTIFY_WINDOW_HANDLE` and `IsWindow` confirmed `recipient_handle` is a valid HWND.
            unsafe { register_raw_checked(recipient_handle, flags) }
        }

        fn unregister_lid_notification(
            &self,
            handle: LidRegistrationHandle,
        ) -> Result<(), WindowsLidError> {
            const ERROR_INVALID_HANDLE: u32 = 6;
            if handle.0 == 0 {
                return Err(WindowsLidError::InvalidArgument(
                    "Notification handle must be non-zero",
                ));
            }
            {
                let mut active = active_win32_handles()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !active.remove(&handle.0) {
                    return Err(WindowsLidError::NotRegistered);
                }
            }
            // SAFETY: `handle.0` was issued by `RegisterPowerSettingNotification` and removed from `active` under lock, preventing double-free and forged pointers.
            let ok = unsafe { UnregisterPowerSettingNotification(handle.0 as *mut c_void) };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                if code != ERROR_INVALID_HANDLE {
                    active_win32_handles()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(handle.0);
                }
                return Err(WindowsLidError::Win32Error {
                    api: "UnregisterPowerSettingNotification",
                    code,
                });
            }
            Ok(())
        }
    }

    /// Standalone RAII guard around a Win32 `HPOWERNOTIFY` handle.
    pub struct Win32LidNotificationGuard {
        handle: LidRegistrationHandle,
    }

    impl Win32LidNotificationGuard {
        /// Registers a lid switch notification for a validated Win32 `HWND` and wraps it in an RAII guard.
        pub fn register(recipient_handle: usize, flags: u32) -> Result<Self, WindowsLidError> {
            let handle = Win32LidTransport.register_lid_notification(recipient_handle, flags)?;
            Ok(Self { handle })
        }

        /// Registers a lid switch notification for a Win32 `SERVICE_STATUS_HANDLE`.
        ///
        /// # Safety
        /// `service_status_handle` must be a valid, live `SERVICE_STATUS_HANDLE` returned by
        /// `RegisterServiceCtrlHandlerExW` for the lifetime of the registration.
        pub unsafe fn register_service_handle(
            service_status_handle: usize,
        ) -> Result<Self, WindowsLidError> {
            if service_status_handle == 0 {
                return Err(WindowsLidError::InvalidArgument(
                    "Service status handle must be non-zero",
                ));
            }
            let handle = unsafe {
                register_raw_checked(service_status_handle, DEVICE_NOTIFY_SERVICE_HANDLE)?
            };
            Ok(Self { handle })
        }

        /// Returns the underlying registration handle.
        pub fn handle(&self) -> LidRegistrationHandle {
            self.handle
        }
    }

    impl Drop for Win32LidNotificationGuard {
        fn drop(&mut self) {
            if self.handle.0 != 0 {
                let _ = Win32LidTransport.unregister_lid_notification(self.handle);
                self.handle = LidRegistrationHandle(0);
            }
        }
    }
}

#[cfg(windows)]
pub use win32::{Win32LidNotificationGuard, Win32LidTransport};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct DeadHandleTransport {
        fail_code: AtomicU32,
    }

    impl WindowsLidTransport for DeadHandleTransport {
        fn is_available(&self) -> bool {
            true
        }

        fn register_lid_notification(
            &self,
            _recipient_handle: usize,
            _flags: u32,
        ) -> Result<LidRegistrationHandle, WindowsLidError> {
            Ok(LidRegistrationHandle(0x1234))
        }

        fn unregister_lid_notification(
            &self,
            _handle: LidRegistrationHandle,
        ) -> Result<(), WindowsLidError> {
            let code = self.fail_code.load(Ordering::SeqCst);
            if code == 0 {
                Err(WindowsLidError::NotRegistered)
            } else {
                Err(WindowsLidError::Win32Error {
                    api: "UnregisterPowerSettingNotification",
                    code,
                })
            }
        }
    }

    #[test]
    fn unregister_clears_handle_on_invalid_handle_or_not_registered() {
        let transport = Arc::new(DeadHandleTransport {
            fail_code: AtomicU32::new(6),
        });
        let monitor = WindowsLidMonitor::new(transport.clone());
        monitor
            .register(0x1000, DEVICE_NOTIFY_WINDOW_HANDLE)
            .expect("initial register");
        let err = monitor.unregister().unwrap_err();
        assert!(matches!(err, WindowsLidError::Win32Error { code: 6, .. }));
        assert!(!monitor.is_registered());

        // Re-registration must succeed instead of being wedged with AlreadyRegistered.
        monitor
            .register(0x2000, DEVICE_NOTIFY_WINDOW_HANDLE)
            .expect("re-register after ERROR_INVALID_HANDLE");
        transport.fail_code.store(0, Ordering::SeqCst);
        assert_eq!(monitor.unregister(), Err(WindowsLidError::NotRegistered));
        assert!(!monitor.is_registered());
    }

    #[test]
    fn drop_unregisters_without_holding_handle_lock() {
        let transport = Arc::new(DeadHandleTransport {
            fail_code: AtomicU32::new(0),
        });
        let monitor = WindowsLidMonitor::new(transport);
        monitor
            .register(0x3000, DEVICE_NOTIFY_WINDOW_HANDLE)
            .expect("register before drop");
        assert!(monitor.is_registered());
        drop(monitor);
    }
}
