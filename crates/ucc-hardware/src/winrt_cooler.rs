// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows WinRT Bluetooth LE GATT transport for LCT21001/LCT22002 water coolers (`M15.4`, `ADR-06`).
//!
//! Replaces Linux BlueZ D-Bus (`bluez_cooler`) under `#[cfg(windows)]` while exposing a portable
//! [`WinRtGattBridge`] trait and [`MockWinRtGattBridge`] so discovery, MAC/GUID conversion,
//! GATT service resolution, and packet validation (including hard invariant #4 rejecting pump
//! voltage code `1` / `V12`) are tested deterministically on all platforms.

use crate::bluez_cooler::{detect_lct_model, LctDeviceModel, SavedCoolerIdentity};
use crate::cooler::{
    BleTransport, CoolerError, CoolerPacketEncoder, BLE_WRITE_GAP, CMD_FAN, CMD_PUMP,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// WinRT / COM 128-bit GUID matching Windows `GUID` ABI layout, aliased to [`crate::WinGuid`].
pub type WinRtGuid = crate::WinGuid;

/// Nordic UART Service (NUS) WinRT GUID (`6e400001-b5a3-f393-e0a9-e50e24dcca9e`).
pub const NORDIC_UART_SERVICE_GUID: WinRtGuid = WinRtGuid {
    data1: 0x6e40_0001,
    data2: 0xb5a3,
    data3: 0xf393,
    data4: [0xe0, 0xa9, 0xe5, 0x0e, 0x24, 0xdc, 0xca, 0x9e],
};

/// Nordic UART Service TX characteristic WinRT GUID (`6e400002-b5a3-f393-e0a9-e50e24dcca9e`).
pub const NORDIC_UART_TX_CHAR_GUID: WinRtGuid = WinRtGuid {
    data1: 0x6e40_0002,
    data2: 0xb5a3,
    data3: 0xf393,
    data4: [0xe0, 0xa9, 0xe5, 0x0e, 0x24, 0xdc, 0xca, 0x9e],
};

/// Nordic UART Service RX characteristic WinRT GUID (`6e400003-b5a3-f393-e0a9-e50e24dcca9e`).
pub const NORDIC_UART_RX_CHAR_GUID: WinRtGuid = WinRtGuid {
    data1: 0x6e40_0003,
    data2: 0xb5a3,
    data3: 0xf393,
    data4: [0xe0, 0xa9, 0xe5, 0x0e, 0x24, 0xdc, 0xca, 0x9e],
};

/// Fail-closed capability message returned when live Windows WinRT BLE GATT transport
/// is unavailable / unsupported (F-33: avoids unexpected runtime `E_NOTIMPL` HRESULTs).
pub const WINRT_BLE_UNSUPPORTED_MSG: &str =
    "Windows WinRT BLE GATT water-cooler transport is unsupported until G-WIN-VM verification completes";

/// Returns `true` when the live Windows WinRT BLE GATT backend is supported on this build.
///
/// Fails closed (`false`) until live WinRT NUS GATT (`IAsyncOperation` / `GattCharacteristic`)
/// completes `G-WIN-VM` verification (F-33).
pub const fn live_winrt_ble_supported() -> bool {
    false
}

/// Errors produced by the WinRT BLE GATT transport seam.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WinRtBleError {
    #[error("Invalid BLE MAC address: {0}")]
    InvalidAddress(String),
    #[error("Invalid WinRT GUID string: {0}")]
    InvalidGuid(String),
    #[error("WinRT BLE device not found: {0}")]
    DeviceNotFound(String),
    #[error("WinRT GATT service {service} not found on device {address}")]
    ServiceNotFound { address: String, service: String },
    #[error("WinRT GATT characteristic {characteristic} not found")]
    CharacteristicNotFound { characteristic: String },
    #[error("WinRT BLE operation failed (HRESULT 0x{hresult:08x}): {message}")]
    WinRtFailure { hresult: u32, message: String },
    #[error("WinRT BLE transport unsupported: {0}")]
    Unsupported(&'static str),
    #[error("WinRT BLE device is not connected")]
    NotConnected,
}

impl From<WinRtBleError> for CoolerError {
    fn from(_err: WinRtBleError) -> Self {
        CoolerError::NotConnected
    }
}

/// Parses a colon- or hyphen-separated BLE MAC address (`"AA:BB:CC:DD:EE:FF"`) into the 48-bit
/// `u64` representation expected by WinRT `BluetoothLEDevice::FromBluetoothAddressAsync`.
pub fn parse_ble_address_u64(mac: &str) -> Result<u64, WinRtBleError> {
    let mac = mac.trim();
    let sep = if mac.contains(':') {
        ':'
    } else if mac.contains('-') {
        '-'
    } else {
        return Err(WinRtBleError::InvalidAddress(mac.to_string()));
    };

    let mut addr: u64 = 0;
    let mut count = 0usize;
    for part in mac.split(sep) {
        if count >= 6 || part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(WinRtBleError::InvalidAddress(mac.to_string()));
        }
        let octet = u8::from_str_radix(part, 16)
            .map_err(|_| WinRtBleError::InvalidAddress(mac.to_string()))?;
        addr = (addr << 8) | u64::from(octet);
        count += 1;
    }
    if count != 6 {
        return Err(WinRtBleError::InvalidAddress(mac.to_string()));
    }

    Ok(addr)
}

/// Formats a 48-bit WinRT Bluetooth address (`u64`) into uppercase `"AA:BB:CC:DD:EE:FF"`.
pub fn format_ble_address_u64(address: u64) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        (address >> 40) & 0xFF,
        (address >> 32) & 0xFF,
        (address >> 24) & 0xFF,
        (address >> 16) & 0xFF,
        (address >> 8) & 0xFF,
        address & 0xFF,
    )
}

/// Parses a canonical hyphenated UUID string (with optional `{...}` braces) into a [`WinRtGuid`].
pub fn parse_winrt_guid(uuid: &str) -> Result<WinRtGuid, WinRtBleError> {
    let inner = match (uuid.strip_prefix('{'), uuid.ends_with('}')) {
        (Some(rest), true) => rest
            .strip_suffix('}')
            .ok_or_else(|| WinRtBleError::InvalidGuid(uuid.to_string()))?,
        (None, false) => uuid,
        _ => return Err(WinRtBleError::InvalidGuid(uuid.to_string())),
    };

    let mut parts = inner.split('-');
    let (Some(p0), Some(p1), Some(p2), Some(p3), Some(p4), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(WinRtBleError::InvalidGuid(uuid.to_string()));
    };

    if p0.len() != 8
        || p1.len() != 4
        || p2.len() != 4
        || p3.len() != 4
        || p4.len() != 12
        || ![p0, p1, p2, p3, p4]
            .into_iter()
            .all(|p| p.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(WinRtBleError::InvalidGuid(uuid.to_string()));
    }

    let data1 =
        u32::from_str_radix(p0, 16).map_err(|_| WinRtBleError::InvalidGuid(uuid.to_string()))?;
    let data2 =
        u16::from_str_radix(p1, 16).map_err(|_| WinRtBleError::InvalidGuid(uuid.to_string()))?;
    let data3 =
        u16::from_str_radix(p2, 16).map_err(|_| WinRtBleError::InvalidGuid(uuid.to_string()))?;

    let mut data4 = [0u8; 8];
    for (i, slot) in data4[..2].iter_mut().enumerate() {
        let slice = &p3[i * 2..i * 2 + 2];
        *slot = u8::from_str_radix(slice, 16)
            .map_err(|_| WinRtBleError::InvalidGuid(uuid.to_string()))?;
    }
    for (i, slot) in data4[2..].iter_mut().enumerate() {
        let slice = &p4[i * 2..i * 2 + 2];
        *slot = u8::from_str_radix(slice, 16)
            .map_err(|_| WinRtBleError::InvalidGuid(uuid.to_string()))?;
    }

    Ok(WinRtGuid {
        data1,
        data2,
        data3,
        data4,
    })
}

/// Resolves the canonical Nordic UART Service, TX, and RX [`WinRtGuid`] tuple.
pub fn nordic_uart_guids() -> Result<(WinRtGuid, WinRtGuid, WinRtGuid), WinRtBleError> {
    Ok((
        NORDIC_UART_SERVICE_GUID,
        NORDIC_UART_TX_CHAR_GUID,
        NORDIC_UART_RX_CHAR_GUID,
    ))
}

/// Validates an outbound 8-byte LCT water cooler UART packet before BLE transmission.
///
/// Enforces packet framing (`0xFE`..`0xEF`, length 8) and hard invariant #4: pump voltage code
/// `1` (`V12`) is forbidden and always rejected with [`CoolerError::V12Forbidden`].
pub fn validate_cooler_tx_packet(packet: &[u8]) -> Result<(), CoolerError> {
    CoolerPacketEncoder::validate_tx_packet(packet)
}

/// BLE peripheral metadata returned by WinRT advertisement / device discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinRtBleDeviceInfo {
    pub bluetooth_address: u64,
    pub name: String,
    pub rssi_dbm: i16,
    pub advertised_services: Vec<WinRtGuid>,
}

impl WinRtBleDeviceInfo {
    /// Returns the formatted colon-separated BLE MAC address.
    pub fn mac_address(&self) -> String {
        format_ble_address_u64(self.bluetooth_address)
    }

    /// Classifies the device as an LCT water cooler revision if its advertised name matches.
    pub fn lct_model(&self) -> Option<LctDeviceModel> {
        detect_lct_model(&self.name)
    }
}

/// Resolved WinRT GATT service and Nordic UART TX/RX characteristic handles for a connected device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinRtGattHandles {
    pub bluetooth_address: u64,
    pub service_handle: u32,
    pub tx_char_handle: u32,
    pub rx_char_handle: Option<u32>,
}

/// Portable WinRT Bluetooth LE GATT bridge replacing BlueZ D-Bus on Windows (`M15.4`).
pub trait WinRtGattBridge: Send + Sync {
    /// Returns `true` if this bridge supports live/mock WinRT BLE GATT operations.
    ///
    /// Returns `false` for fail-closed preview / unsupported builds so callers can inspect
    /// capability cleanly before attempting runtime GATT calls (F-33).
    fn is_supported(&self) -> bool {
        true
    }

    /// Discovers paired or advertising BLE devices visible to the Windows Bluetooth stack.
    fn scan_devices(&self) -> Result<Vec<WinRtBleDeviceInfo>, WinRtBleError>;

    /// Connects to a BLE device by 48-bit address (`BluetoothLEDevice::FromBluetoothAddressAsync`).
    fn connect(&self, bluetooth_address: u64) -> Result<(), WinRtBleError>;

    /// Resolves the GATT service and TX/RX characteristics for a connected device.
    fn resolve_gatt_service(
        &self,
        bluetooth_address: u64,
        service_uuid: WinRtGuid,
        tx_char_uuid: WinRtGuid,
        rx_char_uuid: WinRtGuid,
    ) -> Result<WinRtGattHandles, WinRtBleError>;

    /// Writes `data` to a resolved GATT characteristic (`GattCharacteristic::WriteValueAsync`).
    fn write_characteristic(
        &self,
        bluetooth_address: u64,
        char_handle: u32,
        data: &[u8],
    ) -> Result<(), WinRtBleError>;

    /// Disconnects and releases GATT session resources for `bluetooth_address`.
    fn disconnect(&self, bluetooth_address: u64) -> Result<(), WinRtBleError>;

    /// Returns `true` if `bluetooth_address` currently has an active BLE GATT connection.
    fn is_connected(&self, bluetooth_address: u64) -> bool;
}

#[derive(Debug, Clone)]
struct MockDeviceGattEntry {
    info: WinRtBleDeviceInfo,
    services: BTreeMap<WinRtGuid, MockGattServiceEntry>,
}

#[derive(Debug, Clone)]
struct MockGattServiceEntry {
    service_handle: u32,
    characteristics: BTreeMap<WinRtGuid, u32>,
}

/// Thread-safe in-memory mock [`WinRtGattBridge`] for deterministic cross-platform testing.
#[derive(Debug, Default)]
pub struct MockWinRtGattBridge {
    devices: Mutex<BTreeMap<u64, MockDeviceGattEntry>>,
    connected: Mutex<BTreeSet<u64>>,
    writes: Mutex<Vec<(u64, u32, Vec<u8>)>>,
    fail_connect: Mutex<bool>,
    fail_write: Mutex<bool>,
    next_handle: Mutex<u32>,
}

impl MockWinRtGattBridge {
    pub fn new() -> Self {
        Self {
            devices: Mutex::new(BTreeMap::new()),
            connected: Mutex::new(BTreeSet::new()),
            writes: Mutex::new(Vec::new()),
            fail_connect: Mutex::new(false),
            fail_write: Mutex::new(false),
            next_handle: Mutex::new(1),
        }
    }

    fn alloc_handle(&self) -> u32 {
        let mut guard = self.next_handle.lock().unwrap_or_else(|e| e.into_inner());
        let handle = *guard;
        *guard = guard.saturating_add(1);
        handle
    }

    /// Registers a BLE device with optional Nordic UART service and TX/RX characteristics.
    pub fn add_device(
        &self,
        info: WinRtBleDeviceInfo,
        has_nus_service: bool,
        has_tx: bool,
        has_rx: bool,
    ) {
        let mut services = BTreeMap::new();
        if has_nus_service {
            let service_handle = self.alloc_handle();
            let mut characteristics = BTreeMap::new();
            if has_tx {
                characteristics.insert(NORDIC_UART_TX_CHAR_GUID, self.alloc_handle());
            }
            if has_rx {
                characteristics.insert(NORDIC_UART_RX_CHAR_GUID, self.alloc_handle());
            }
            services.insert(
                NORDIC_UART_SERVICE_GUID,
                MockGattServiceEntry {
                    service_handle,
                    characteristics,
                },
            );
        }

        let addr = info.bluetooth_address;
        self.devices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr, MockDeviceGattEntry { info, services });
    }

    /// Convenience helper registering an LCT cooler advertising the Nordic UART Service.
    pub fn add_lct_device(&self, mac: &str, name: &str) -> Result<u64, WinRtBleError> {
        let addr = parse_ble_address_u64(mac)?;
        self.add_device(
            WinRtBleDeviceInfo {
                bluetooth_address: addr,
                name: name.to_string(),
                rssi_dbm: -48,
                advertised_services: vec![NORDIC_UART_SERVICE_GUID],
            },
            true,
            true,
            true,
        );
        Ok(addr)
    }

    pub fn set_fail_connect(&self, fail: bool) {
        *self.fail_connect.lock().unwrap_or_else(|e| e.into_inner()) = fail;
    }

    pub fn set_fail_write(&self, fail: bool) {
        *self.fail_write.lock().unwrap_or_else(|e| e.into_inner()) = fail;
    }

    pub fn simulate_disconnect(&self, bluetooth_address: u64) {
        self.connected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&bluetooth_address);
    }

    pub fn written_packets(&self) -> Vec<(u64, u32, Vec<u8>)> {
        self.writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear_written_packets(&self) {
        self.writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl WinRtGattBridge for MockWinRtGattBridge {
    fn scan_devices(&self) -> Result<Vec<WinRtBleDeviceInfo>, WinRtBleError> {
        let guard = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.values().map(|entry| entry.info.clone()).collect())
    }

    fn connect(&self, bluetooth_address: u64) -> Result<(), WinRtBleError> {
        if *self.fail_connect.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(WinRtBleError::WinRtFailure {
                hresult: 0x8007_0490,
                message: "Simulated WinRT BLE connection failure".to_string(),
            });
        }
        let exists = self
            .devices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&bluetooth_address);
        if !exists {
            return Err(WinRtBleError::DeviceNotFound(format_ble_address_u64(
                bluetooth_address,
            )));
        }
        self.connected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(bluetooth_address);
        Ok(())
    }

    fn resolve_gatt_service(
        &self,
        bluetooth_address: u64,
        service_uuid: WinRtGuid,
        tx_char_uuid: WinRtGuid,
        rx_char_uuid: WinRtGuid,
    ) -> Result<WinRtGattHandles, WinRtBleError> {
        if !self.is_connected(bluetooth_address) {
            return Err(WinRtBleError::NotConnected);
        }
        let guard = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get(&bluetooth_address).ok_or_else(|| {
            WinRtBleError::DeviceNotFound(format_ble_address_u64(bluetooth_address))
        })?;
        let svc =
            entry
                .services
                .get(&service_uuid)
                .ok_or_else(|| WinRtBleError::ServiceNotFound {
                    address: format_ble_address_u64(bluetooth_address),
                    service: service_uuid.to_uuid_string(),
                })?;
        let tx_char_handle = *svc.characteristics.get(&tx_char_uuid).ok_or_else(|| {
            WinRtBleError::CharacteristicNotFound {
                characteristic: tx_char_uuid.to_uuid_string(),
            }
        })?;
        let rx_char_handle = svc.characteristics.get(&rx_char_uuid).copied();
        Ok(WinRtGattHandles {
            bluetooth_address,
            service_handle: svc.service_handle,
            tx_char_handle,
            rx_char_handle,
        })
    }

    fn write_characteristic(
        &self,
        bluetooth_address: u64,
        char_handle: u32,
        data: &[u8],
    ) -> Result<(), WinRtBleError> {
        if !self.is_connected(bluetooth_address) {
            return Err(WinRtBleError::NotConnected);
        }
        if *self.fail_write.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(WinRtBleError::WinRtFailure {
                hresult: 0x8065_0001,
                message: "Simulated WinRT GATT write failure".to_string(),
            });
        }
        self.writes.lock().unwrap_or_else(|e| e.into_inner()).push((
            bluetooth_address,
            char_handle,
            data.to_vec(),
        ));
        Ok(())
    }

    fn disconnect(&self, bluetooth_address: u64) -> Result<(), WinRtBleError> {
        self.connected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&bluetooth_address);
        Ok(())
    }

    fn is_connected(&self, bluetooth_address: u64) -> bool {
        self.connected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&bluetooth_address)
    }
}

/// High-level WinRT BLE GATT cooler transport implementing [`BleTransport`].
pub struct WinRtCoolerTransport {
    bridge: Arc<dyn WinRtGattBridge>,
    active_session: Mutex<Option<WinRtGattHandles>>,
    lifecycle_lock: std::sync::RwLock<()>,
    fan_off_sent: AtomicBool,
    pump_off_sent: AtomicBool,
}

/// Fail-closed [`WinRtGattBridge`] representing an unsupported WinRT BLE transport (F-33).
///
/// Reports [`WinRtGattBridge::is_supported`] as `false` and returns
/// [`WinRtBleError::Unsupported`] cleanly instead of an unexpected runtime `E_NOTIMPL` HRESULT.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedWinRtGattBridge;

impl WinRtGattBridge for UnsupportedWinRtGattBridge {
    fn is_supported(&self) -> bool {
        false
    }

    fn scan_devices(&self) -> Result<Vec<WinRtBleDeviceInfo>, WinRtBleError> {
        Err(WinRtBleError::Unsupported(WINRT_BLE_UNSUPPORTED_MSG))
    }

    fn connect(&self, _bluetooth_address: u64) -> Result<(), WinRtBleError> {
        Err(WinRtBleError::Unsupported(WINRT_BLE_UNSUPPORTED_MSG))
    }

    fn resolve_gatt_service(
        &self,
        _bluetooth_address: u64,
        _service_uuid: WinRtGuid,
        _tx_char_uuid: WinRtGuid,
        _rx_char_uuid: WinRtGuid,
    ) -> Result<WinRtGattHandles, WinRtBleError> {
        Err(WinRtBleError::Unsupported(WINRT_BLE_UNSUPPORTED_MSG))
    }

    fn write_characteristic(
        &self,
        _bluetooth_address: u64,
        _char_handle: u32,
        _data: &[u8],
    ) -> Result<(), WinRtBleError> {
        Err(WinRtBleError::Unsupported(WINRT_BLE_UNSUPPORTED_MSG))
    }

    fn disconnect(&self, _bluetooth_address: u64) -> Result<(), WinRtBleError> {
        Ok(())
    }

    fn is_connected(&self, _bluetooth_address: u64) -> bool {
        false
    }
}

impl WinRtCoolerTransport {
    pub fn new(bridge: Arc<dyn WinRtGattBridge>) -> Self {
        Self {
            bridge,
            active_session: Mutex::new(None),
            lifecycle_lock: std::sync::RwLock::new(()),
            fan_off_sent: AtomicBool::new(false),
            pump_off_sent: AtomicBool::new(false),
        }
    }

    /// Constructs a fail-closed [`WinRtCoolerTransport`] backed by [`UnsupportedWinRtGattBridge`].
    pub fn unsupported_preview() -> Self {
        Self::new(Arc::new(UnsupportedWinRtGattBridge))
    }

    /// Returns `true` if the underlying [`WinRtGattBridge`] supports BLE GATT operations.
    pub fn is_supported(&self) -> bool {
        self.bridge.is_supported()
    }

    /// Scans BLE devices and filters strictly to recognized LCT water cooler models.
    pub fn discover_lct_coolers(&self) -> Result<Vec<WinRtBleDeviceInfo>, WinRtBleError> {
        if !self.bridge.is_supported() {
            return Err(WinRtBleError::Unsupported(WINRT_BLE_UNSUPPORTED_MSG));
        }
        let mut coolers: Vec<WinRtBleDeviceInfo> = self
            .bridge
            .scan_devices()?
            .into_iter()
            .filter(|dev| dev.lct_model().is_some())
            .collect();
        coolers.sort_by_key(|d| d.bluetooth_address);
        Ok(coolers)
    }

    /// Connects to a BLE address and resolves the Nordic UART Service TX/RX characteristics.
    pub fn connect_address(
        &self,
        bluetooth_address: u64,
    ) -> Result<WinRtGattHandles, WinRtBleError> {
        if !self.bridge.is_supported() {
            return Err(WinRtBleError::Unsupported(WINRT_BLE_UNSUPPORTED_MSG));
        }
        let _lifecycle_guard = self
            .lifecycle_lock
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let prev = self
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(prev) = prev {
            self.send_best_effort_turn_off(prev);
            let _ = self.bridge.disconnect(prev.bluetooth_address);
        }
        self.bridge.connect(bluetooth_address)?;
        let handles = match self.bridge.resolve_gatt_service(
            bluetooth_address,
            NORDIC_UART_SERVICE_GUID,
            NORDIC_UART_TX_CHAR_GUID,
            NORDIC_UART_RX_CHAR_GUID,
        ) {
            Ok(handles) => handles,
            Err(err) => {
                let _ = self.bridge.disconnect(bluetooth_address);
                return Err(err);
            }
        };
        self.fan_off_sent.store(false, Ordering::Release);
        self.pump_off_sent.store(false, Ordering::Release);
        *self
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(handles);
        Ok(handles)
    }

    /// Parses a MAC string (`"AA:BB:CC:DD:EE:FF"`) and connects via [`Self::connect_address`].
    pub fn connect_mac(&self, mac: &str) -> Result<WinRtGattHandles, WinRtBleError> {
        let addr = parse_ble_address_u64(mac)?;
        self.connect_address(addr)
    }

    /// Discovers LCT coolers, selects the trusted match (by saved MAC, unique saved name, or sole
    /// discovered device), and establishes a GATT session.
    pub fn discover_and_connect(
        &self,
        saved: Option<&SavedCoolerIdentity>,
    ) -> Result<WinRtBleDeviceInfo, WinRtBleError> {
        let coolers = self.discover_lct_coolers()?;
        let selected = select_winrt_cooler(&coolers, saved)
            .cloned()
            .ok_or_else(|| {
                WinRtBleError::DeviceNotFound("No matching LCT water cooler found".to_string())
            })?;
        self.connect_address(selected.bluetooth_address)?;
        Ok(selected)
    }

    fn send_best_effort_turn_off(&self, handles: WinRtGattHandles) {
        let need_fan_off = !self.fan_off_sent.load(Ordering::Acquire);
        let need_pump_off = !self.pump_off_sent.load(Ordering::Acquire);
        if (!need_fan_off && !need_pump_off) || !self.bridge.is_connected(handles.bluetooth_address)
        {
            return;
        }
        if need_fan_off {
            let fan_off = CoolerPacketEncoder::turn_off(CMD_FAN);
            let _ = self.bridge.write_characteristic(
                handles.bluetooth_address,
                handles.tx_char_handle,
                &fan_off,
            );
            self.fan_off_sent.store(true, Ordering::Release);
            if need_pump_off {
                std::thread::sleep(BLE_WRITE_GAP);
            }
        }
        if need_pump_off {
            let pump_off = CoolerPacketEncoder::turn_off(CMD_PUMP);
            let _ = self.bridge.write_characteristic(
                handles.bluetooth_address,
                handles.tx_char_handle,
                &pump_off,
            );
            self.pump_off_sent.store(true, Ordering::Release);
        }
    }

    /// Disconnects the currently active GATT session, if any.
    pub fn disconnect(&self) -> Result<(), WinRtBleError> {
        let _lifecycle_guard = self
            .lifecycle_lock
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let handles = self
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handles) = handles {
            self.send_best_effort_turn_off(handles);
            self.bridge.disconnect(handles.bluetooth_address)?;
        }
        Ok(())
    }

    /// Returns the active resolved GATT session handles, if connected.
    pub fn active_session(&self) -> Option<WinRtGattHandles> {
        *self
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Validates and transmits an 8-byte LCT cooler frame over the Nordic UART TX characteristic.
    ///
    /// Rejects malformed frames and enforces hard invariant #4 (forbidding pump code `1` / `V12`).
    pub fn write_uart(&self, packet: [u8; 8]) -> Result<(), CoolerError> {
        validate_cooler_tx_packet(&packet)?;
        let _lifecycle_guard = self
            .lifecycle_lock
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let handles = (*self
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
        .ok_or(CoolerError::NotConnected)?;
        self.bridge
            .write_characteristic(handles.bluetooth_address, handles.tx_char_handle, &packet)
            .map_err(CoolerError::from)?;
        if packet == CoolerPacketEncoder::turn_off(CMD_FAN) {
            self.fan_off_sent.store(true, Ordering::Release);
        } else if packet == CoolerPacketEncoder::turn_off(CMD_PUMP) {
            self.pump_off_sent.store(true, Ordering::Release);
        }
        Ok(())
    }
}

impl BleTransport for WinRtCoolerTransport {
    fn is_connected(&self) -> bool {
        let handles = *self
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match handles {
            Some(h) => self.bridge.is_connected(h.bluetooth_address),
            None => false,
        }
    }

    fn write_packet(&self, packet: [u8; 8]) -> Result<(), CoolerError> {
        self.write_uart(packet)
    }
}

fn select_winrt_cooler<'a>(
    devices: &'a [WinRtBleDeviceInfo],
    saved: Option<&SavedCoolerIdentity>,
) -> Option<&'a WinRtBleDeviceInfo> {
    crate::cooler::select_cooler_by(
        devices,
        saved.and_then(|id| id.address.as_deref()),
        saved.and_then(|id| id.name.as_deref()),
        |d, target_addr| {
            parse_ble_address_u64(target_addr)
                .ok()
                .is_some_and(|target| d.bluetooth_address == target)
        },
        |d| d.name.as_str(),
    )
}

impl Drop for WinRtCoolerTransport {
    fn drop(&mut self) {
        let _ = self.disconnect();
    }
}

#[cfg(windows)]
#[allow(dead_code)]
mod winrt_ffi {
    use super::{WinRtBleDeviceInfo, WinRtBleError, WinRtGattBridge, WinRtGattHandles, WinRtGuid};
    use core::ffi::{c_char, c_void};
    use std::collections::BTreeMap;
    use std::ptr;
    use std::sync::{Mutex, OnceLock};

    type HResult = i32;
    type HString = *mut c_void;

    const RO_INIT_MULTITHREADED: i32 = 1;
    const S_OK: HResult = 0;
    const S_FALSE: HResult = 1;
    const RPC_E_CHANGED_MODE: HResult = 0x8001_0106_u32 as i32;

    /// `IBluetoothLEDeviceStatics` IID `{C8CF1A19-F0B6-4BF0-8689-41303DE2D9F4}`.
    const IID_IBLUETOOTH_LE_DEVICE_STATICS: WinRtGuid = WinRtGuid {
        data1: 0xc8cf_1a19,
        data2: 0xf0b6,
        data3: 0x4bf0,
        data4: [0x86, 0x89, 0x41, 0x30, 0x3d, 0xe2, 0xd9, 0xf4],
    };

    const BLUETOOTH_LE_DEVICE_CLASS: &str = "Windows.Devices.Bluetooth.BluetoothLEDevice";
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    const COMBASE_UNAVAILABLE_MSG: &str = "combase.dll is unavailable on this Windows host";

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(
            lp_lib_file_name: *const u16,
            h_file: *mut c_void,
            dw_flags: u32,
        ) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    struct LibraryGuard(*mut c_void);

    impl LibraryGuard {
        fn disarm(mut self) {
            self.0 = ptr::null_mut();
        }
    }

    impl Drop for LibraryGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a valid HMODULE returned by `LoadLibraryExW`.
                unsafe {
                    let _ = FreeLibrary(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }

    type FnRoInitialize = unsafe extern "system" fn(i32) -> HResult;
    type FnRoUninitialize = unsafe extern "system" fn();
    type FnRoGetActivationFactory =
        unsafe extern "system" fn(HString, *const WinRtGuid, *mut *mut c_void) -> HResult;
    type FnWindowsCreateString =
        unsafe extern "system" fn(*const u16, u32, *mut HString) -> HResult;
    type FnWindowsDeleteString = unsafe extern "system" fn(HString) -> HResult;

    /// Lazily loaded `combase.dll` WinRT activation/HSTRING table.
    #[derive(Clone, Copy)]
    struct CombaseApi {
        ro_initialize: FnRoInitialize,
        ro_uninitialize: FnRoUninitialize,
        ro_get_activation_factory: FnRoGetActivationFactory,
        windows_create_string: FnWindowsCreateString,
        windows_delete_string: FnWindowsDeleteString,
    }

    impl CombaseApi {
        fn load() -> Option<&'static Self> {
            static API: OnceLock<Option<CombaseApi>> = OnceLock::new();
            API.get_or_init(|| {
                // UTF-16 "combase.dll\0"
                const COMBASE_W: [u16; 12] = [
                    b'c' as u16,
                    b'o' as u16,
                    b'm' as u16,
                    b'b' as u16,
                    b'a' as u16,
                    b's' as u16,
                    b'e' as u16,
                    b'.' as u16,
                    b'd' as u16,
                    b'l' as u16,
                    b'l' as u16,
                    0,
                ];
                // SAFETY: `COMBASE_W` is NUL-terminated UTF-16; `LibraryGuard` frees on symbol
                // lookup failure and disarms on success so the module stays loaded for `'static`.
                let hmod = unsafe {
                    LoadLibraryExW(
                        COMBASE_W.as_ptr(),
                        ptr::null_mut(),
                        LOAD_LIBRARY_SEARCH_SYSTEM32,
                    )
                };
                if hmod.is_null() {
                    return None;
                }
                let guard = LibraryGuard(hmod);
                let p_ro_init = unsafe { GetProcAddress(hmod, c"RoInitialize".as_ptr()) };
                let p_ro_uninit = unsafe { GetProcAddress(hmod, c"RoUninitialize".as_ptr()) };
                let p_ro_factory =
                    unsafe { GetProcAddress(hmod, c"RoGetActivationFactory".as_ptr()) };
                let p_create_str = unsafe { GetProcAddress(hmod, c"WindowsCreateString".as_ptr()) };
                let p_delete_str = unsafe { GetProcAddress(hmod, c"WindowsDeleteString".as_ptr()) };
                if p_ro_init.is_null()
                    || p_ro_uninit.is_null()
                    || p_ro_factory.is_null()
                    || p_create_str.is_null()
                    || p_delete_str.is_null()
                {
                    return None;
                }
                // SAFETY: Non-null exports from `System32\combase.dll` matching exact signatures.
                let api = unsafe {
                    Self {
                        ro_initialize: std::mem::transmute::<*const c_void, FnRoInitialize>(
                            p_ro_init,
                        ),
                        ro_uninitialize: std::mem::transmute::<*const c_void, FnRoUninitialize>(
                            p_ro_uninit,
                        ),
                        ro_get_activation_factory: std::mem::transmute::<
                            *const c_void,
                            FnRoGetActivationFactory,
                        >(p_ro_factory),
                        windows_create_string: std::mem::transmute::<
                            *const c_void,
                            FnWindowsCreateString,
                        >(p_create_str),
                        windows_delete_string: std::mem::transmute::<
                            *const c_void,
                            FnWindowsDeleteString,
                        >(p_delete_str),
                    }
                };
                guard.disarm();
                Some(api)
            })
            .as_ref()
        }
    }

    /// RAII guard balancing `RoInitialize` / `RoUninitialize` on the current thread.
    ///
    /// Marked `!Send + !Sync` because COM/WinRT apartment init/uninit must occur on the
    /// same OS thread.
    struct ComApartmentGuard {
        api: &'static CombaseApi,
        should_uninit: bool,
        _not_send_sync: core::marker::PhantomData<*mut ()>,
    }

    impl ComApartmentGuard {
        fn acquire() -> Result<Self, WinRtBleError> {
            let api =
                CombaseApi::load().ok_or(WinRtBleError::Unsupported(COMBASE_UNAVAILABLE_MSG))?;
            let hr = unsafe { (api.ro_initialize)(RO_INIT_MULTITHREADED) };
            match hr {
                S_OK | S_FALSE => Ok(Self {
                    api,
                    should_uninit: true,
                    _not_send_sync: core::marker::PhantomData,
                }),
                RPC_E_CHANGED_MODE => Ok(Self {
                    api,
                    should_uninit: false,
                    _not_send_sync: core::marker::PhantomData,
                }),
                err => Err(WinRtBleError::WinRtFailure {
                    hresult: err as u32,
                    message: "RoInitialize(RO_INIT_MULTITHREADED) failed".to_string(),
                }),
            }
        }
    }

    impl Drop for ComApartmentGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    (self.api.ro_uninitialize)();
                }
            }
        }
    }

    /// RAII guard owning a WinRT `HSTRING` allocated via `WindowsCreateString`.
    struct HStringGuard {
        api: &'static CombaseApi,
        handle: HString,
    }

    impl HStringGuard {
        fn from_str(api: &'static CombaseApi, value: &str) -> Result<Self, WinRtBleError> {
            let utf16: Vec<u16> = value.encode_utf16().collect();
            let len = u32::try_from(utf16.len()).map_err(|_| WinRtBleError::WinRtFailure {
                hresult: 0x8007_0057,
                message: "HSTRING length exceeds u32::MAX".to_string(),
            })?;
            let mut handle: HString = ptr::null_mut();
            let hr = unsafe { (api.windows_create_string)(utf16.as_ptr(), len, &mut handle) };
            if hr < 0 {
                return Err(WinRtBleError::WinRtFailure {
                    hresult: hr as u32,
                    message: format!("WindowsCreateString failed for '{value}'"),
                });
            }
            Ok(Self { api, handle })
        }

        fn as_raw(&self) -> HString {
            self.handle
        }
    }

    impl Drop for HStringGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = (self.api.windows_delete_string)(self.handle);
                }
            }
        }
    }

    /// RAII guard releasing a COM `IUnknown` interface pointer via vtable slot 2 (`Release`).
    struct ComUnknownGuard {
        ptr: *mut c_void,
    }

    impl ComUnknownGuard {
        /// Wraps an owned COM `IUnknown` interface pointer so `Release()` is invoked on drop.
        ///
        /// # Safety
        /// `ptr` must either be null or point to a valid, live COM `IUnknown`-derived object
        /// whose reference count is owned by the caller.
        unsafe fn from_raw(ptr: *mut c_void) -> Option<Self> {
            if ptr.is_null() {
                None
            } else {
                Some(Self { ptr })
            }
        }
    }

    impl Drop for ComUnknownGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
                unsafe {
                    let vtable = *(self.ptr as *const *const *const c_void);
                    if !vtable.is_null() {
                        let release_ptr = *vtable.add(2);
                        if !release_ptr.is_null() {
                            let release =
                                core::mem::transmute::<*const c_void, ReleaseFn>(release_ptr);
                            let _ = release(self.ptr);
                        }
                    }
                }
            }
        }
    }

    /// Live Windows WinRT BLE GATT bridge using direct `runtimeobject` / `combase` FFI with zero external crates.
    #[derive(Debug)]
    pub struct LiveWinRtGattBridge {
        sessions: Mutex<BTreeMap<u64, WinRtGattHandles>>,
    }

    impl LiveWinRtGattBridge {
        /// Fails closed with [`WinRtBleError::Unsupported`] until live WinRT NUS GATT
        /// (`IAsyncOperation` / `GattCharacteristic`) completes `G-WIN-VM` verification (F-33).
        ///
        /// Callers should check [`super::live_winrt_ble_supported`] before attempting construction.
        pub fn new() -> Result<Self, WinRtBleError> {
            Err(WinRtBleError::Unsupported(super::WINRT_BLE_UNSUPPORTED_MSG))
        }

        fn activate_ble_statics() -> Result<ComUnknownGuard, WinRtBleError> {
            let api =
                CombaseApi::load().ok_or(WinRtBleError::Unsupported(COMBASE_UNAVAILABLE_MSG))?;
            let class_id = HStringGuard::from_str(api, BLUETOOTH_LE_DEVICE_CLASS)?;
            let mut factory: *mut c_void = ptr::null_mut();
            let hr = unsafe {
                (api.ro_get_activation_factory)(
                    class_id.as_raw(),
                    &IID_IBLUETOOTH_LE_DEVICE_STATICS,
                    &mut factory,
                )
            };
            if hr < 0 {
                return Err(WinRtBleError::WinRtFailure {
                    hresult: hr as u32,
                    message: "RoGetActivationFactory(BluetoothLEDevice) failed".to_string(),
                });
            }
            // SAFETY: `RoGetActivationFactory` succeeded (`hr >= 0`) and transferred ownership of
            // an `IUnknown`-derived COM interface pointer in `factory`.
            unsafe { ComUnknownGuard::from_raw(factory) }.ok_or_else(|| {
                WinRtBleError::WinRtFailure {
                    hresult: 0x8000_4003,
                    message: "RoGetActivationFactory returned null IBluetoothLEDeviceStatics"
                        .to_string(),
                }
            })
        }
    }

    impl WinRtGattBridge for LiveWinRtGattBridge {
        fn is_supported(&self) -> bool {
            false
        }

        fn scan_devices(&self) -> Result<Vec<WinRtBleDeviceInfo>, WinRtBleError> {
            Err(WinRtBleError::Unsupported(super::WINRT_BLE_UNSUPPORTED_MSG))
        }

        fn connect(&self, _bluetooth_address: u64) -> Result<(), WinRtBleError> {
            Err(WinRtBleError::Unsupported(super::WINRT_BLE_UNSUPPORTED_MSG))
        }

        fn resolve_gatt_service(
            &self,
            _bluetooth_address: u64,
            _service_uuid: WinRtGuid,
            _tx_char_uuid: WinRtGuid,
            _rx_char_uuid: WinRtGuid,
        ) -> Result<WinRtGattHandles, WinRtBleError> {
            Err(WinRtBleError::Unsupported(super::WINRT_BLE_UNSUPPORTED_MSG))
        }

        fn write_characteristic(
            &self,
            _bluetooth_address: u64,
            _char_handle: u32,
            _data: &[u8],
        ) -> Result<(), WinRtBleError> {
            Err(WinRtBleError::Unsupported(super::WINRT_BLE_UNSUPPORTED_MSG))
        }

        fn disconnect(&self, bluetooth_address: u64) -> Result<(), WinRtBleError> {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&bluetooth_address);
            Ok(())
        }

        fn is_connected(&self, bluetooth_address: u64) -> bool {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&bluetooth_address)
        }
    }
}

#[cfg(windows)]
pub use winrt_ffi::LiveWinRtGattBridge;

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingWinRtBridge {
        connected: Mutex<BTreeSet<u64>>,
        writes: Mutex<Vec<Vec<u8>>>,
        disconnect_calls: Mutex<Vec<u64>>,
    }

    impl RecordingWinRtBridge {
        fn new() -> Self {
            Self {
                connected: Mutex::new(BTreeSet::new()),
                writes: Mutex::new(Vec::new()),
                disconnect_calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl WinRtGattBridge for RecordingWinRtBridge {
        fn is_supported(&self) -> bool {
            true
        }

        fn scan_devices(&self) -> Result<Vec<WinRtBleDeviceInfo>, WinRtBleError> {
            Ok(Vec::new())
        }

        fn connect(&self, bluetooth_address: u64) -> Result<(), WinRtBleError> {
            self.connected
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(bluetooth_address);
            Ok(())
        }

        fn resolve_gatt_service(
            &self,
            bluetooth_address: u64,
            _service_uuid: WinRtGuid,
            _tx_char_uuid: WinRtGuid,
            _rx_char_uuid: WinRtGuid,
        ) -> Result<WinRtGattHandles, WinRtBleError> {
            Ok(WinRtGattHandles {
                bluetooth_address,
                service_handle: 1,
                tx_char_handle: 2,
                rx_char_handle: Some(3),
            })
        }

        fn write_characteristic(
            &self,
            _bluetooth_address: u64,
            _char_handle: u32,
            data: &[u8],
        ) -> Result<(), WinRtBleError> {
            self.writes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(data.to_vec());
            Ok(())
        }

        fn disconnect(&self, bluetooth_address: u64) -> Result<(), WinRtBleError> {
            self.connected
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&bluetooth_address);
            self.disconnect_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(bluetooth_address);
            Ok(())
        }

        fn is_connected(&self, bluetooth_address: u64) -> bool {
            self.connected
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&bluetooth_address)
        }
    }

    #[test]
    fn disconnect_sends_fan_then_pump_turn_off_once_and_respects_prior_turn_off() {
        let addr = 0xAA_BB_CC_DD_EE_FF;
        let bridge = Arc::new(RecordingWinRtBridge::new());
        let transport = WinRtCoolerTransport::new(bridge.clone());
        transport.connect_address(addr).unwrap();

        transport.disconnect().unwrap();
        let writes = bridge
            .writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        assert_eq!(
            writes,
            vec![
                CoolerPacketEncoder::turn_off(CMD_FAN).to_vec(),
                CoolerPacketEncoder::turn_off(CMD_PUMP).to_vec(),
            ]
        );
        // Second disconnect must not resend turn-off packets.
        transport.disconnect().unwrap();
        assert_eq!(
            bridge
                .writes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            2
        );

        // If caller already sent both turn-off packets, disconnect must not resend them.
        bridge
            .writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        transport.connect_address(addr).unwrap();
        transport
            .write_uart(CoolerPacketEncoder::turn_off(CMD_FAN))
            .unwrap();
        transport
            .write_uart(CoolerPacketEncoder::turn_off(CMD_PUMP))
            .unwrap();
        transport.disconnect().unwrap();
        assert_eq!(
            bridge
                .writes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            2
        );
    }
}
