// SPDX-License-Identifier: GPL-3.0-or-later
//! Production async BlueZ D-Bus GATT client for LCT21001/LCT22002 water coolers (`W1-10`).
//!
//! Uses `org.freedesktop.DBus.ObjectManager`, `org.bluez.Device1`, and `org.bluez.GattCharacteristic1`
//! over `zbus` (configurable bus name so both production `"org.bluez"` and isolated session-bus
//! fake BlueZ test stands run through the exact same client entry points).

#[cfg(all(unix, feature = "bluez"))]
use crate::cooler::{
    CoolerController, CoolerError, CoolerPacketEncoder, BLE_WRITE_GAP, CMD_FAN, CMD_PUMP,
    GATT_CACHE_PURGE_FAILURE_THRESHOLD, NORDIC_UART_CHAR_RX, NORDIC_UART_CHAR_TX,
};
#[cfg(all(unix, feature = "bluez"))]
use std::collections::HashMap;
#[cfg(all(unix, feature = "bluez"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(all(unix, feature = "bluez"))]
use std::sync::{Arc, Mutex};
#[cfg(all(unix, feature = "bluez"))]
use std::time::{Duration, Instant};
#[cfg(all(unix, feature = "bluez"))]
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
#[cfg(all(unix, feature = "bluez"))]
use zbus::{Connection, Proxy};

#[cfg(all(unix, feature = "bluez"))]
const DEFAULT_GATT_RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(all(unix, feature = "bluez"))]
const BLUEZ_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(all(unix, feature = "bluez"))]
const GATT_POLL_INTERVAL: Duration = Duration::from_millis(25);
#[cfg(all(unix, feature = "bluez"))]
const GATT_POLL_MAX_INTERVAL: Duration = Duration::from_millis(250);
#[cfg(all(unix, feature = "bluez"))]
const RX_RESOLVE_GRACE_WINDOW: Duration = Duration::from_millis(250);
#[cfg(all(unix, feature = "bluez"))]
const BLUEZ_GATT_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(all(unix, feature = "bluez"))]
const STOP_NOTIFY_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(all(unix, feature = "bluez"))]
const MAX_DISCOVER_BACKOFF: Duration = Duration::from_secs(30);

/// Supported LCT liquid cooler hardware revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LctDeviceModel {
    Lct21001,
    Lct22002,
}

fn starts_with_token_ignore_case(s: &str, prefix: &str) -> bool {
    if s.len() < prefix.len() {
        return false;
    }
    let Some(head) = s.get(..prefix.len()) else {
        return false;
    };
    if !head.eq_ignore_ascii_case(prefix) {
        return false;
    }
    match s.as_bytes().get(prefix.len()) {
        None => true,
        Some(b' ' | b'-' | b'_') => true,
        Some(_) => false,
    }
}

/// Maps a Bluetooth device advertised name to a supported [`LctDeviceModel`].
///
/// Only accepts exact or boundary-delimited known LCT/CoolingSystem/Aquaris prefixes
/// to avoid misclassifying unrelated nearby BLE peripherals via substring matching.
pub fn detect_lct_model(name: &str) -> Option<LctDeviceModel> {
    let trimmed = name.trim();
    if starts_with_token_ignore_case(trimmed, "lct22002")
        || starts_with_token_ignore_case(trimmed, "coolingsystem lct22002")
        || starts_with_token_ignore_case(trimmed, "coolingsystem-lct22002")
        || starts_with_token_ignore_case(trimmed, "coolingsystem_lct22002")
    {
        Some(LctDeviceModel::Lct22002)
    } else if starts_with_token_ignore_case(trimmed, "lct21001")
        || starts_with_token_ignore_case(trimmed, "coolingsystem")
        || starts_with_token_ignore_case(trimmed, "aquaris")
    {
        Some(LctDeviceModel::Lct21001)
    } else {
        None
    }
}

/// Persisted water cooler pairing identity (MAC address and/or advertised name).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedCoolerIdentity {
    pub address: Option<String>,
    pub name: Option<String>,
}

/// Discovered BlueZ device exposing LCT / Nordic UART identity and optional GATT characteristics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredCooler {
    pub device_path: String,
    pub address: String,
    pub name: String,
    pub model: LctDeviceModel,
    pub tx_char_path: Option<String>,
    pub rx_char_path: Option<String>,
    pub connected: bool,
}

fn mac_eq_normalized(a: &str, b: &str) -> bool {
    let a = a.trim().as_bytes();
    let b = b.trim().as_bytes();
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(&x, &y)| {
            let nx = if x == b'-' {
                b':'
            } else {
                x.to_ascii_lowercase()
            };
            let ny = if y == b'-' {
                b':'
            } else {
                y.to_ascii_lowercase()
            };
            nx == ny
        })
}

/// Selects the trusted LCT cooler from discovered BlueZ devices (`M5.5`).
///
/// Strictly pins to a saved non-empty MAC address when present (without falling back to a generic
/// model name), matches a unique saved name when no MAC is saved, or selects the sole discovered
/// cooler when no saved identity is configured.
pub fn select_cooler<'a>(
    devices: &'a [DiscoveredCooler],
    saved: Option<&SavedCoolerIdentity>,
) -> Option<&'a DiscoveredCooler> {
    crate::cooler::select_cooler_by(
        devices,
        saved.and_then(|id| id.address.as_deref()),
        saved.and_then(|id| id.name.as_deref()),
        |d, target_addr| mac_eq_normalized(&d.address, target_addr),
        |d| d.name.as_str(),
    )
}

#[cfg(all(unix, feature = "bluez"))]
type ManagedObjectsMap = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

#[cfg(all(unix, feature = "bluez"))]
#[derive(Default)]
struct AdapterDiscoveryState {
    active_refs: usize,
    public_refs: usize,
    public_gen: u64,
    discovering: bool,
    stopping: bool,
}

#[cfg(all(unix, feature = "bluez"))]
impl AdapterDiscoveryState {
    fn acquire_public_ref(&mut self) -> u64 {
        if self.public_refs == 0 {
            self.public_gen = self.public_gen.wrapping_add(1);
        }
        self.public_refs = self.public_refs.saturating_add(1);
        self.public_gen
    }
}

#[cfg(all(unix, feature = "bluez"))]
type AdapterLockMap = Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<AdapterDiscoveryState>>>>>;

#[cfg(all(unix, feature = "bluez"))]
type DeviceLockMap = Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>;

/// Production async BlueZ D-Bus GATT client (`org.bluez` by default).
#[cfg(all(unix, feature = "bluez"))]
#[derive(Clone)]
pub struct BluezCoolerClient {
    conn: Connection,
    bus_name: String,
    adapter_locks: AdapterLockMap,
    device_locks: DeviceLockMap,
}

#[cfg(all(unix, feature = "bluez"))]
struct DiscoveryGuard {
    client: BluezCoolerClient,
    adapters: Vec<String>,
}

#[cfg(all(unix, feature = "bluez"))]
impl DiscoveryGuard {
    fn new(client: BluezCoolerClient) -> Self {
        Self {
            client,
            adapters: Vec::new(),
        }
    }

    fn contains(&self, path: &str) -> bool {
        self.adapters.iter().any(|p| p == path)
    }

    fn push_adapter(&mut self, path: String) {
        if !self.contains(&path) {
            self.adapters.push(path);
        }
    }

    fn is_active(&self) -> bool {
        !self.adapters.is_empty()
    }

    fn take_adapters(&mut self) -> Vec<String> {
        std::mem::take(&mut self.adapters)
    }
}

#[cfg(all(unix, feature = "bluez"))]
impl Drop for DiscoveryGuard {
    fn drop(&mut self) {
        let adapters = std::mem::take(&mut self.adapters);
        if adapters.is_empty() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let client = self.client.clone();
            handle.spawn(async move {
                client.release_discovery_adapters(adapters).await;
            });
        }
    }
}

/// Cancellation-safe cleanup guard for `connect_cooler_with_timeout`.
///
/// Ensures that if the connect future is dropped after `Device1.Connect` (and optionally
/// `GattCharacteristic1.StartNotify`) succeeds, a bounded cleanup task stops notifications
/// and disconnects the single-connection LCT cooler.
#[cfg(all(unix, feature = "bluez"))]
struct ConnectCleanupGuard {
    dev_proxy: Option<Proxy<'static>>,
    rx_proxy: Option<Proxy<'static>>,
    device_lock: Option<tokio::sync::OwnedMutexGuard<()>>,
    runtime: Option<tokio::runtime::Handle>,
    armed: bool,
}

#[cfg(all(unix, feature = "bluez"))]
impl ConnectCleanupGuard {
    fn with_owned_lock(
        dev_proxy: Proxy<'static>,
        dev_guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> Self {
        Self {
            dev_proxy: Some(dev_proxy),
            rx_proxy: None,
            device_lock: Some(dev_guard),
            runtime: tokio::runtime::Handle::try_current().ok(),
            armed: true,
        }
    }

    fn set_rx_proxy(&mut self, rx_proxy: Proxy<'static>) {
        self.rx_proxy = Some(rx_proxy);
    }

    fn clear_rx_proxy(&mut self) {
        self.rx_proxy = None;
    }

    fn disarm(&mut self) {
        let _ = self.disarm_and_take_lock();
    }

    fn disarm_and_take_lock(&mut self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.armed = false;
        self.rx_proxy = None;
        self.dev_proxy = None;
        self.device_lock.take()
    }
}

#[cfg(all(unix, feature = "bluez"))]
impl Drop for ConnectCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(dev_proxy) = self.dev_proxy.take() else {
            return;
        };
        let rx_proxy = self.rx_proxy.take();
        let _device_lock = self.device_lock.take();
        if let Some(handle) = self
            .runtime
            .take()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        {
            handle.spawn(async move {
                let _dev_guard = _device_lock;
                if let Some(rx) = rx_proxy {
                    let _ = tokio::time::timeout(
                        STOP_NOTIFY_TIMEOUT,
                        rx.call_method("StopNotify", &()),
                    )
                    .await;
                }
                let _ = tokio::time::timeout(
                    STOP_NOTIFY_TIMEOUT,
                    dev_proxy.call_method("Disconnect", &()),
                )
                .await;
            });
        } else {
            tracing::warn!(
                "bluez_cooler: ConnectCleanupGuard dropped without Tokio runtime; skipping async Disconnect cleanup"
            );
        }
    }
}

/// Cancellation-safe guard for stopping BlueZ discovery across multiple adapters.
#[cfg(all(unix, feature = "bluez"))]
struct PendingStopGuard {
    client: BluezCoolerClient,
    remaining: Vec<(String, Option<u64>)>,
    public_only: bool,
    runtime: Option<tokio::runtime::Handle>,
}

#[cfg(all(unix, feature = "bluez"))]
impl Drop for PendingStopGuard {
    fn drop(&mut self) {
        if self.remaining.is_empty() {
            return;
        }
        let remaining = std::mem::take(&mut self.remaining);
        let public_only = self.public_only;
        if let Some(handle) = self
            .runtime
            .take()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        {
            let client = self.client.clone();
            handle.spawn(async move {
                if public_only {
                    client.release_public_discovery_adapters(remaining).await;
                } else {
                    let paths = remaining.into_iter().map(|(path, _)| path).collect();
                    client.release_discovery_adapters(paths).await;
                }
            });
        } else {
            tracing::warn!(
                "bluez_cooler: PendingStopGuard dropped without Tokio runtime; skipping async StopDiscovery cleanup"
            );
        }
    }
}

#[cfg(all(unix, feature = "bluez"))]
impl BluezCoolerClient {
    /// Creates a client targeting `"org.bluez"` on the provided system D-Bus connection.
    pub fn new_system(conn: Connection) -> Self {
        Self::with_bus_name(conn, "org.bluez")
    }

    /// Creates a client targeting a custom D-Bus service name (for isolated fake BlueZ stands).
    pub fn with_bus_name(conn: Connection, bus_name: impl Into<String>) -> Self {
        Self {
            conn,
            bus_name: bus_name.into(),
            adapter_locks: Arc::new(Mutex::new(HashMap::new())),
            device_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn adapter_lock(&self, path: &str) -> Option<Arc<tokio::sync::Mutex<AdapterDiscoveryState>>> {
        const MAX_ADAPTER_LOCKS: usize = 16;
        let mut locks = self.adapter_locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = locks.get(path) {
            return Some(Arc::clone(existing));
        }
        if locks.len() >= MAX_ADAPTER_LOCKS {
            locks.retain(|_, v| {
                Arc::strong_count(v) > 1
                    || v.try_lock().map_or(true, |s| {
                        s.active_refs > 0 || s.public_refs > 0 || s.discovering || s.stopping
                    })
            });
        }
        if locks.len() < MAX_ADAPTER_LOCKS {
            let lock = Arc::new(tokio::sync::Mutex::new(AdapterDiscoveryState::default()));
            locks.insert(path.to_string(), Arc::clone(&lock));
            return Some(lock);
        }
        None
    }

    fn device_lock(&self, path: &str) -> Result<Arc<tokio::sync::Mutex<()>>, CoolerError> {
        const MAX_DEVICE_LOCKS: usize = 64;
        let mut locks = self.device_locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = locks.get(path) {
            return Ok(Arc::clone(existing));
        }
        if locks.len() >= MAX_DEVICE_LOCKS {
            locks.retain(|_, v| Arc::strong_count(v) > 1);
        }
        if locks.len() < MAX_DEVICE_LOCKS {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            locks.insert(path.to_string(), Arc::clone(&lock));
            return Ok(lock);
        }
        Err(CoolerError::NotConnected)
    }

    async fn build_uncached_proxy(
        &self,
        path: &str,
        interface: &str,
        timeout: Duration,
    ) -> Result<Proxy<'static>, CoolerError> {
        if timeout.is_zero() {
            return Err(CoolerError::NotConnected);
        }
        let builder = zbus::proxy::Builder::<Proxy>::new(&self.conn)
            .destination(self.bus_name.clone())
            .map_err(|_| CoolerError::NotConnected)?
            .path(path.to_string())
            .map_err(|_| CoolerError::NotConnected)?
            .interface(interface.to_string())
            .map_err(|_| CoolerError::NotConnected)?
            .cache_properties(zbus::proxy::CacheProperties::No);
        tokio::time::timeout(timeout, builder.build())
            .await
            .map_err(|_| CoolerError::NotConnected)?
            .map_err(|_| CoolerError::NotConnected)
    }

    async fn get_managed_objects(&self) -> Result<ManagedObjectsMap, CoolerError> {
        let reply = tokio::time::timeout(
            BLUEZ_GATT_TIMEOUT,
            self.conn.call_method(
                Some(self.bus_name.as_str()),
                "/",
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            ),
        )
        .await
        .map_err(|_| CoolerError::NotConnected)?
        .map_err(|_| CoolerError::NotConnected)?;

        reply
            .body()
            .deserialize()
            .map_err(|_| CoolerError::NotConnected)
    }

    fn extract_adapter_paths(objects: &ManagedObjectsMap) -> Vec<String> {
        objects
            .iter()
            .filter(|(_, ifaces)| ifaces.contains_key("org.bluez.Adapter1"))
            .map(|(path, _)| path.as_str().to_string())
            .collect()
    }

    async fn resolve_gatt_for_device(
        &self,
        device_path: &str,
    ) -> Result<(Option<String>, Option<String>, bool), CoolerError> {
        let objects = self.get_managed_objects().await?;
        let mut tx = None;
        let mut rx = None;
        let mut services_resolved = false;
        for (path, ifaces) in &objects {
            let cp = path.as_str();
            if cp == device_path {
                if let Some(dev_props) = ifaces.get("org.bluez.Device1") {
                    services_resolved = dev_props
                        .get("ServicesResolved")
                        .and_then(|v| v.downcast_ref::<bool>().ok())
                        .unwrap_or(false);
                }
                continue;
            }
            if !cp
                .strip_prefix(device_path)
                .is_some_and(|rest| rest.starts_with('/'))
            {
                continue;
            }
            let Some(ch_props) = ifaces.get("org.bluez.GattCharacteristic1") else {
                continue;
            };
            let Some(uuid) = ch_props
                .get("UUID")
                .and_then(|v| v.downcast_ref::<&str>().ok())
            else {
                continue;
            };
            if tx.is_none() && uuid.eq_ignore_ascii_case(NORDIC_UART_CHAR_TX) {
                tx = Some(cp.to_string());
            } else if rx.is_none() && uuid.eq_ignore_ascii_case(NORDIC_UART_CHAR_RX) {
                rx = Some(cp.to_string());
            }
            if tx.is_some() && rx.is_some() {
                break;
            }
        }
        Ok((tx, rx, services_resolved))
    }

    fn parse_coolers_from_objects(objects: &ManagedObjectsMap) -> Vec<DiscoveredCooler> {
        let mut coolers = Vec::new();
        for (path, ifaces) in objects {
            let Some(dev_props) = ifaces.get("org.bluez.Device1") else {
                continue;
            };
            let name = dev_props
                .get("Name")
                .and_then(|v| v.downcast_ref::<&str>().ok())
                .unwrap_or_default();

            // Strict name match prevents auto-connecting to non-cooler Nordic UART BLE peripherals
            // (e.g. watches, microcontrollers) per ISSUE-36.
            let Some(model) = detect_lct_model(name) else {
                continue;
            };

            let address = dev_props
                .get("Address")
                .and_then(|v| v.downcast_ref::<&str>().ok())
                .unwrap_or_default()
                .to_string();
            let connected = dev_props
                .get("Connected")
                .and_then(|v| v.downcast_ref::<bool>().ok())
                .unwrap_or(false);

            coolers.push(DiscoveredCooler {
                device_path: path.as_str().to_string(),
                address,
                name: name.to_string(),
                model,
                tx_char_path: None,
                rx_char_path: None,
                connected,
            });
        }

        if coolers.is_empty() {
            return coolers;
        }

        for (path, ifaces) in objects {
            let Some(ch_props) = ifaces.get("org.bluez.GattCharacteristic1") else {
                continue;
            };
            let Some(uuid) = ch_props
                .get("UUID")
                .and_then(|v| v.downcast_ref::<&str>().ok())
            else {
                continue;
            };
            let is_tx = uuid.eq_ignore_ascii_case(NORDIC_UART_CHAR_TX);
            let is_rx = !is_tx && uuid.eq_ignore_ascii_case(NORDIC_UART_CHAR_RX);
            if !is_tx && !is_rx {
                continue;
            }
            let cp = path.as_str();
            for cooler in &mut coolers {
                if cp
                    .strip_prefix(cooler.device_path.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
                {
                    if is_tx && cooler.tx_char_path.is_none() {
                        cooler.tx_char_path = Some(cp.to_string());
                    } else if is_rx && cooler.rx_char_path.is_none() {
                        cooler.rx_char_path = Some(cp.to_string());
                    }
                    break;
                }
            }
        }

        coolers.sort_by(|a, b| a.device_path.cmp(&b.device_path));
        coolers
    }

    async fn discover_coolers_and_adapters(
        &self,
    ) -> Result<(Vec<DiscoveredCooler>, Vec<String>), CoolerError> {
        let objects = self.get_managed_objects().await?;
        let coolers = Self::parse_coolers_from_objects(&objects);
        let adapters = Self::extract_adapter_paths(&objects);
        Ok((coolers, adapters))
    }

    /// Enumerates BlueZ managed objects and returns discovered LCT water coolers.
    ///
    /// Handles missing/late adapters gracefully (returning an empty list rather than crashing).
    pub async fn discover_coolers(&self) -> Result<Vec<DiscoveredCooler>, CoolerError> {
        let objects = self.get_managed_objects().await?;
        Ok(Self::parse_coolers_from_objects(&objects))
    }

    /// Connects `org.bluez.Device1` FIRST, then resolves Nordic UART TX/RX GATT characteristics
    /// up to `DEFAULT_GATT_RESOLVE_TIMEOUT` when BlueZ exposes GATT services post-connect (`W1-10`).
    pub async fn connect_cooler(
        &self,
        cooler: &DiscoveredCooler,
    ) -> Result<BluezGattSession, CoolerError> {
        self.connect_cooler_with_timeout(cooler, DEFAULT_GATT_RESOLVE_TIMEOUT)
            .await
    }

    /// Connects `org.bluez.Device1`, waits up to `gatt_timeout` for NUS TX/RX resolution,
    /// enables RX notifications, and returns an active [`BluezGattSession`].
    pub async fn connect_cooler_with_timeout(
        &self,
        cooler: &DiscoveredCooler,
        gatt_timeout: Duration,
    ) -> Result<BluezGattSession, CoolerError> {
        let (session, dev_guard) = self
            .connect_cooler_with_timeout_locked(cooler, gatt_timeout)
            .await?;
        drop(dev_guard);
        Ok(session)
    }

    async fn connect_cooler_with_timeout_locked(
        &self,
        cooler: &DiscoveredCooler,
        gatt_timeout: Duration,
    ) -> Result<(BluezGattSession, tokio::sync::OwnedMutexGuard<()>), CoolerError> {
        if gatt_timeout.is_zero() {
            return Err(CoolerError::NotConnected);
        }

        if zbus::zvariant::ObjectPath::try_from(cooler.device_path.as_str()).is_err() {
            return Err(CoolerError::NotConnected);
        }
        let device_lock = self.device_lock(&cooler.device_path)?;
        let dev_guard = Arc::clone(&device_lock).lock_owned().await;

        let dev_proxy = self
            .build_uncached_proxy(
                &cooler.device_path,
                "org.bluez.Device1",
                BLUEZ_CONNECT_TIMEOUT,
            )
            .await?;

        let mut cleanup_guard = ConnectCleanupGuard::with_owned_lock(dev_proxy.clone(), dev_guard);
        match tokio::time::timeout(BLUEZ_CONNECT_TIMEOUT, dev_proxy.call_method("Connect", &()))
            .await
        {
            Ok(Ok(_)) => {}
            Err(_) => {
                let _ = tokio::time::timeout(
                    STOP_NOTIFY_TIMEOUT,
                    dev_proxy.call_method("Disconnect", &()),
                )
                .await;
                cleanup_guard.disarm();
                return Err(CoolerError::NotConnected);
            }
            Ok(Err(_)) => {
                cleanup_guard.disarm();
                return Err(CoolerError::NotConnected);
            }
        }

        let deadline = crate::traits::RealClock::monotonic_now() + gatt_timeout;
        let (mut tx_opt, mut rx_opt) = (cooler.tx_char_path.clone(), cooler.rx_char_path.clone());
        let mut poll_interval = GATT_POLL_INTERVAL;
        let mut rx_grace_deadline: Option<Instant> = tx_opt.as_ref().map(|_| {
            (crate::traits::RealClock::monotonic_now() + RX_RESOLVE_GRACE_WINDOW).min(deadline)
        });
        while tx_opt.is_none() || rx_opt.is_none() {
            let effective_deadline = if tx_opt.is_some() {
                rx_grace_deadline.unwrap_or(deadline).min(deadline)
            } else {
                deadline
            };
            let remaining = effective_deadline
                .saturating_duration_since(crate::traits::RealClock::monotonic_now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, self.resolve_gatt_for_device(&cooler.device_path))
                .await
            {
                Ok(Ok((tx, rx, services_resolved))) => {
                    tx_opt = tx_opt.or(tx);
                    rx_opt = rx_opt.or(rx);
                    if tx_opt.is_some() && rx_opt.is_some() {
                        break;
                    }
                    if tx_opt.is_some() {
                        if services_resolved {
                            break;
                        }
                        if rx_grace_deadline.is_none() {
                            rx_grace_deadline = Some(
                                (crate::traits::RealClock::monotonic_now()
                                    + RX_RESOLVE_GRACE_WINDOW)
                                    .min(deadline),
                            );
                            poll_interval = GATT_POLL_INTERVAL;
                        }
                    }
                }
                _ => break,
            }
            let effective_deadline = if tx_opt.is_some() {
                rx_grace_deadline.unwrap_or(deadline).min(deadline)
            } else {
                deadline
            };
            let remaining_sleep = effective_deadline
                .saturating_duration_since(crate::traits::RealClock::monotonic_now());
            if remaining_sleep.is_zero() || poll_interval >= remaining_sleep {
                break;
            }
            tokio::time::sleep(poll_interval.min(remaining_sleep)).await;
            poll_interval = poll_interval.saturating_mul(2).min(GATT_POLL_MAX_INTERVAL);
        }

        let Some(tx_path) = tx_opt else {
            let _ = tokio::time::timeout(
                STOP_NOTIFY_TIMEOUT,
                dev_proxy.call_method("Disconnect", &()),
            )
            .await;
            cleanup_guard.disarm();
            return Err(CoolerError::NotConnected);
        };

        let mut rx_proxy_opt = None;
        if let Some(ref rx_path) = rx_opt {
            let remaining_rx =
                deadline.saturating_duration_since(crate::traits::RealClock::monotonic_now());
            let rx_proxy = self
                .build_uncached_proxy(rx_path, "org.bluez.GattCharacteristic1", remaining_rx)
                .await
                .ok();
            let Some(rx_proxy) = rx_proxy else {
                let _ = tokio::time::timeout(
                    STOP_NOTIFY_TIMEOUT,
                    dev_proxy.call_method("Disconnect", &()),
                )
                .await;
                cleanup_guard.disarm();
                return Err(CoolerError::NotConnected);
            };
            let remaining_notify =
                deadline.saturating_duration_since(crate::traits::RealClock::monotonic_now());
            let notify_ok = !remaining_notify.is_zero()
                && matches!(
                    tokio::time::timeout(
                        remaining_notify,
                        rx_proxy.call_method("StartNotify", &())
                    )
                    .await,
                    Ok(Ok(_))
                );
            if !notify_ok {
                let _ = tokio::time::timeout(
                    STOP_NOTIFY_TIMEOUT,
                    dev_proxy.call_method("Disconnect", &()),
                )
                .await;
                cleanup_guard.disarm();
                return Err(CoolerError::NotConnected);
            }
            cleanup_guard.set_rx_proxy(rx_proxy.clone());
            rx_proxy_opt = Some(rx_proxy);
        }

        let remaining_tx =
            deadline.saturating_duration_since(crate::traits::RealClock::monotonic_now());
        let tx_timeout = if remaining_tx.is_zero() && rx_opt.is_none() {
            BLUEZ_GATT_TIMEOUT.min(gatt_timeout)
        } else {
            remaining_tx
        };
        let tx_proxy = self
            .build_uncached_proxy(&tx_path, "org.bluez.GattCharacteristic1", tx_timeout)
            .await
            .ok();
        let tx_proxy = match tx_proxy {
            Some(proxy) => proxy,
            None => {
                if let Some(ref rx_proxy) = rx_proxy_opt {
                    let _ = tokio::time::timeout(
                        STOP_NOTIFY_TIMEOUT,
                        rx_proxy.call_method("StopNotify", &()),
                    )
                    .await;
                    cleanup_guard.clear_rx_proxy();
                }
                let _ = tokio::time::timeout(
                    STOP_NOTIFY_TIMEOUT,
                    dev_proxy.call_method("Disconnect", &()),
                )
                .await;
                cleanup_guard.disarm();
                return Err(CoolerError::NotConnected);
            }
        };

        let dev_guard = cleanup_guard
            .disarm_and_take_lock()
            .ok_or(CoolerError::NotConnected)?;
        Ok((
            BluezGattSession {
                dev_proxy,
                tx_proxy,
                rx_proxy: rx_proxy_opt,
                device_lock,
                disconnected: AtomicBool::new(false),
                fan_off_sent: AtomicBool::new(false),
                pump_off_sent: AtomicBool::new(false),
            },
            dev_guard,
        ))
    }

    async fn start_discovery_on_adapters(
        &self,
        adapter_paths: &[String],
        guard: Option<&mut DiscoveryGuard>,
    ) -> Vec<String> {
        self.start_discovery_on_adapters_with_timeout(adapter_paths, guard, BLUEZ_GATT_TIMEOUT)
            .await
    }

    async fn start_discovery_on_adapters_with_timeout(
        &self,
        adapter_paths: &[String],
        mut guard: Option<&mut DiscoveryGuard>,
        start_timeout: Duration,
    ) -> Vec<String> {
        let mut started = Vec::new();
        let mut unowned_guard = PendingStopGuard {
            client: self.clone(),
            remaining: Vec::new(),
            public_only: true,
            runtime: tokio::runtime::Handle::try_current().ok(),
        };
        for path in adapter_paths {
            if let Some(g) = guard.as_deref() {
                if g.contains(path) {
                    started.push(path.clone());
                    continue;
                }
            }
            let Some(lock) = self.adapter_lock(path) else {
                continue;
            };
            let mut state = lock.lock().await;
            if state.active_refs > 0 && state.discovering {
                state.active_refs = state.active_refs.saturating_add(1);
                if let Some(g) = guard.as_deref_mut() {
                    g.push_adapter(path.clone());
                } else {
                    let public_gen = state.acquire_public_ref();
                    unowned_guard
                        .remaining
                        .push((path.clone(), Some(public_gen)));
                }
                started.push(path.clone());
                continue;
            }
            // Pre-register active_refs (leaving public_refs untouched and discovering = false)
            // and arm a cancellation-safe guard with public_only = false before awaiting
            // StartDiscovery so dropping the future mid-RPC (or timing out after bluetoothd
            // already started discovery) always triggers best-effort StopDiscovery cleanup
            // without stealing public_refs from a subsequent public session.
            state.active_refs = state.active_refs.saturating_add(1);
            let mut in_flight_guard = PendingStopGuard {
                client: self.clone(),
                remaining: vec![(path.clone(), None)],
                public_only: false,
                runtime: tokio::runtime::Handle::try_current().ok(),
            };
            match tokio::time::timeout(
                start_timeout,
                self.conn.call_method(
                    Some(self.bus_name.as_str()),
                    path.as_str(),
                    Some("org.bluez.Adapter1"),
                    "StartDiscovery",
                    &(),
                ),
            )
            .await
            {
                Ok(Ok(_)) => {
                    state.discovering = true;
                    state.stopping = false;
                    in_flight_guard.remaining.clear();
                    if let Some(g) = guard.as_deref_mut() {
                        g.push_adapter(path.clone());
                    } else {
                        let public_gen = state.acquire_public_ref();
                        unowned_guard
                            .remaining
                            .push((path.clone(), Some(public_gen)));
                    }
                    started.push(path.clone());
                }
                Ok(Err(err)) if err.to_string().contains("InProgress") => {
                    in_flight_guard.remaining.clear();
                    if state.active_refs > 1 && !state.stopping {
                        // Our own cancelled StartDiscovery still has an active session in
                        // bluetoothd; adopt it and keep our ref.
                        state.discovering = true;
                        if let Some(g) = guard.as_deref_mut() {
                            g.push_adapter(path.clone());
                        } else {
                            let public_gen = state.acquire_public_ref();
                            unowned_guard
                                .remaining
                                .push((path.clone(), Some(public_gen)));
                        }
                        started.push(path.clone());
                    } else if state.stopping {
                        // An in-flight StopDiscovery is tearing down the session in bluetoothd;
                        // do not adopt or mark discovering = true. Roll back our ref so the next
                        // attempt invokes StartDiscovery once StopDiscovery finishes.
                        state.active_refs = state.active_refs.saturating_sub(1);
                    } else {
                        // External discovery is already running; roll back active_refs to 0 and do
                        // not register on the guard so dropping the guard never stops external
                        // scanning.
                        state.active_refs = state.active_refs.saturating_sub(1);
                        started.push(path.clone());
                    }
                }
                Ok(Err(_)) => {
                    // Explicit adapter error: no discovery session was started.
                    in_flight_guard.remaining.clear();
                    state.active_refs = state.active_refs.saturating_sub(1);
                }
                Err(_) => {
                    // Timeout: StartDiscovery may still have completed in bluetoothd. When we are
                    // the sole ref holder, run bounded best-effort StopDiscovery while holding the
                    // adapter lock (keeping in_flight_guard armed if cancelled mid-StopDiscovery)
                    // before releasing ref.
                    if state.active_refs == 1 {
                        state.stopping = true;
                        self.stop_discovery_on_adapters(std::slice::from_ref(path))
                            .await;
                        state.stopping = false;
                    }
                    state.active_refs = state.active_refs.saturating_sub(1);
                    in_flight_guard.remaining.clear();
                }
            }
        }
        unowned_guard.remaining.clear();
        started
    }

    async fn release_discovery_adapter(&self, path: &str) {
        let Some(lock) = self.adapter_lock(path) else {
            return;
        };
        let mut state = lock.lock().await;
        if state.active_refs == 0 {
            return;
        }
        if state.active_refs > 1 {
            state.active_refs = state.active_refs.saturating_sub(1);
            return;
        }
        // Transitioning 1 -> 0: clear discovering BEFORE awaiting StopDiscovery so cancellation
        // mid-RPC prevents a concurrent start_discovery_on_adapters from taking the fast-path,
        // and decrement active_refs after StopDiscovery completes so PendingStopGuard::drop can
        // finish cleanup.
        state.discovering = false;
        state.stopping = true;
        self.stop_discovery_on_adapters(&[path.to_string()]).await;
        state.stopping = false;
        state.active_refs = state.active_refs.saturating_sub(1);
    }

    async fn release_discovery_adapters(&self, adapters: Vec<String>) {
        for path in adapters {
            self.release_discovery_adapter(&path).await;
        }
    }

    async fn release_public_discovery_adapter(&self, path: &str, expected_gen: Option<u64>) {
        let Some(lock) = self.adapter_lock(path) else {
            return;
        };
        let mut state = lock.lock().await;
        if expected_gen.is_some_and(|g| g != state.public_gen) {
            return;
        }
        if state.public_refs == 0 {
            return;
        }
        if state.active_refs == 0 {
            state.public_refs = 0;
            return;
        }
        if state.active_refs > 1 {
            state.public_refs = state.public_refs.saturating_sub(1);
            state.active_refs = state.active_refs.saturating_sub(1);
            return;
        }
        // Transitioning active_refs 1 -> 0: release public_refs and clear discovering BEFORE
        // awaiting StopDiscovery, and arm a non-public PendingStopGuard for the active_ref so
        // cancelling stop_discovery() mid-RPC still cleans up active_refs without holding or
        // stealing public_refs from a subsequent session.
        state.public_refs = state.public_refs.saturating_sub(1);
        state.discovering = false;
        state.stopping = true;
        let mut stop_guard = PendingStopGuard {
            client: self.clone(),
            remaining: vec![(path.to_string(), None)],
            public_only: false,
            runtime: tokio::runtime::Handle::try_current().ok(),
        };
        self.stop_discovery_on_adapters(&[path.to_string()]).await;
        state.stopping = false;
        state.active_refs = state.active_refs.saturating_sub(1);
        stop_guard.remaining.clear();
    }

    async fn release_public_discovery_adapters(&self, adapters: Vec<(String, Option<u64>)>) {
        for (path, expected_gen) in adapters {
            self.release_public_discovery_adapter(&path, expected_gen)
                .await;
        }
    }

    async fn start_discovery_adapters(
        &self,
        guard: Option<&mut DiscoveryGuard>,
    ) -> Result<Vec<String>, CoolerError> {
        let objects = self.get_managed_objects().await?;
        let adapter_paths = Self::extract_adapter_paths(&objects);
        let started = self
            .start_discovery_on_adapters(&adapter_paths, guard)
            .await;
        if started.is_empty() {
            Err(CoolerError::NotConnected)
        } else {
            Ok(started)
        }
    }

    /// Starts BlueZ LE/adapter discovery on any available `org.bluez.Adapter1` objects (`ISSUE-36`).
    pub async fn start_discovery(&self) -> Result<(), CoolerError> {
        self.start_discovery_adapters(None).await.map(|_| ())
    }

    async fn stop_discovery_on_adapters(&self, adapter_paths: &[String]) {
        for path in adapter_paths {
            let _ = tokio::time::timeout(
                BLUEZ_GATT_TIMEOUT,
                self.conn.call_method(
                    Some(self.bus_name.as_str()),
                    path.as_str(),
                    Some("org.bluez.Adapter1"),
                    "StopDiscovery",
                    &(),
                ),
            )
            .await;
        }
    }

    /// Best-effort stops BlueZ LE/adapter discovery on all tracked `org.bluez.Adapter1` objects
    /// coordinated through per-adapter locks and `active_refs`.
    pub async fn stop_discovery(&self) {
        let adapter_entries: Vec<(String, Arc<tokio::sync::Mutex<AdapterDiscoveryState>>)> = {
            let locks = self.adapter_locks.lock().unwrap_or_else(|e| e.into_inner());
            locks
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        let mut pending_stops = PendingStopGuard {
            client: self.clone(),
            remaining: Vec::new(),
            public_only: true,
            runtime: tokio::runtime::Handle::try_current().ok(),
        };
        for (path, lock) in adapter_entries {
            let state = lock.lock().await;
            if state.public_refs > 0 {
                pending_stops.remaining.push((path, Some(state.public_gen)));
            }
        }
        while let Some((path, expected_gen)) = pending_stops.remaining.last().cloned() {
            self.release_public_discovery_adapter(&path, expected_gen)
                .await;
            pending_stops.remaining.pop();
        }
    }

    async fn purge_device_cache(
        &self,
        device_path: &str,
        adapter_paths: &[String],
        guard: Option<&mut DiscoveryGuard>,
    ) {
        let Some((adapter_path, _)) = device_path.rsplit_once('/') else {
            return;
        };
        if adapter_path.is_empty() {
            return;
        }
        if let Ok(dev_obj) = OwnedObjectPath::try_from(device_path) {
            if let Ok(device_lock) = self.device_lock(device_path) {
                let _dev_guard = device_lock.lock().await;
                let _ = tokio::time::timeout(
                    BLUEZ_GATT_TIMEOUT,
                    self.conn.call_method(
                        Some(self.bus_name.as_str()),
                        adapter_path,
                        Some("org.bluez.Adapter1"),
                        "RemoveDevice",
                        &(dev_obj,),
                    ),
                )
                .await;
            }
        }
        if adapter_paths.is_empty() {
            let _ = self.start_discovery_adapters(guard).await;
        } else {
            let _ = self.start_discovery_on_adapters(adapter_paths, guard).await;
        }
    }

    /// Discovers coolers and retries with capped exponential backoff until a trusted match connects.
    ///
    /// Starts BlueZ discovery if no matching cooler is cached, purges BlueZ's cached device entry
    /// after [`GATT_CACHE_PURGE_FAILURE_THRESHOLD`] consecutive connection failures, and always
    /// stops discovery before returning whenever it was started.
    pub async fn discover_and_connect(
        &self,
        saved: Option<&SavedCoolerIdentity>,
        max_attempts: usize,
        backoff: Duration,
    ) -> Result<(DiscoveredCooler, BluezGattSession), CoolerError> {
        let attempts = max_attempts.max(1);
        let mut consecutive_failures = 0u32;
        let mut discovery_guard = DiscoveryGuard::new(self.clone());
        let mut session_cleanup: Option<ConnectCleanupGuard> = None;
        let mut result = Err(CoolerError::NotConnected);

        for attempt in 0..attempts {
            let mut matched = false;
            let mut adapters = Vec::new();
            if let Ok((coolers, discovered_adapters)) = self.discover_coolers_and_adapters().await {
                adapters = discovered_adapters;
                if let Some(chosen) = select_cooler(&coolers, saved).cloned() {
                    matched = true;
                    match self
                        .connect_cooler_with_timeout_locked(&chosen, DEFAULT_GATT_RESOLVE_TIMEOUT)
                        .await
                    {
                        Ok((session, dev_guard)) => {
                            let mut guard = ConnectCleanupGuard::with_owned_lock(
                                session.dev_proxy.clone(),
                                dev_guard,
                            );
                            if let Some(ref rx) = session.rx_proxy {
                                guard.set_rx_proxy(rx.clone());
                            }
                            session_cleanup = Some(guard);
                            result = Ok((chosen, session));
                            break;
                        }
                        Err(_) => {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            if consecutive_failures >= GATT_CACHE_PURGE_FAILURE_THRESHOLD
                                && attempt + 1 < attempts
                            {
                                self.purge_device_cache(
                                    &chosen.device_path,
                                    &adapters,
                                    Some(&mut discovery_guard),
                                )
                                .await;
                                consecutive_failures = 0;
                            }
                        }
                    }
                }
            }
            if !matched
                && !discovery_guard.is_active()
                && attempt + 1 < attempts
                && !adapters.is_empty()
            {
                let _ = self
                    .start_discovery_on_adapters(&adapters, Some(&mut discovery_guard))
                    .await;
            }
            if attempt + 1 < attempts {
                let shift = (attempt as u32).min(5);
                let delay = backoff
                    .saturating_mul(1u32 << shift)
                    .min(MAX_DISCOVER_BACKOFF);
                tokio::time::sleep(delay).await;
            }
        }

        let mut pending_stops = PendingStopGuard {
            client: self.clone(),
            remaining: discovery_guard
                .take_adapters()
                .into_iter()
                .map(|path| (path, None))
                .collect(),
            public_only: false,
            runtime: tokio::runtime::Handle::try_current().ok(),
        };
        while let Some((path, _)) = pending_stops.remaining.last().cloned() {
            self.release_discovery_adapter(&path).await;
            pending_stops.remaining.pop();
        }
        if let Some(mut guard) = session_cleanup {
            guard.disarm();
        }
        result
    }
}

/// Active BlueZ GATT NUS session connected to a single cooler device.
#[cfg(all(unix, feature = "bluez"))]
#[derive(Debug)]
pub struct BluezGattSession {
    dev_proxy: Proxy<'static>,
    tx_proxy: Proxy<'static>,
    rx_proxy: Option<Proxy<'static>>,
    device_lock: Arc<tokio::sync::Mutex<()>>,
    disconnected: AtomicBool,
    fan_off_sent: AtomicBool,
    pump_off_sent: AtomicBool,
}

#[cfg(all(unix, feature = "bluez"))]
impl BluezGattSession {
    pub async fn is_connected(&self) -> bool {
        if self.disconnected.load(Ordering::Acquire) {
            return false;
        }
        matches!(
            tokio::time::timeout(
                BLUEZ_GATT_TIMEOUT,
                self.dev_proxy.get_property::<bool>("Connected"),
            )
            .await,
            Ok(Ok(true))
        )
    }

    pub async fn write_packet(&self, packet: [u8; 8]) -> Result<(), CoolerError> {
        if self.disconnected.load(Ordering::Acquire) {
            return Err(CoolerError::NotConnected);
        }
        CoolerPacketEncoder::validate_tx_packet(&packet)?;
        let opts: HashMap<String, Value<'_>> = HashMap::new();
        tokio::time::timeout(
            BLUEZ_GATT_TIMEOUT,
            self.tx_proxy
                .call_method("WriteValue", &(&packet[..], opts)),
        )
        .await
        .map_err(|_| CoolerError::NotConnected)?
        .map_err(|_| CoolerError::NotConnected)?;
        if packet == CoolerPacketEncoder::turn_off(CMD_FAN) {
            self.fan_off_sent.store(true, Ordering::Release);
        } else if packet == CoolerPacketEncoder::turn_off(CMD_PUMP) {
            self.pump_off_sent.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Flushes the next ready command from [`CoolerController`] over this BlueZ session while
    /// preserving the 80ms gap (measured after the BLE write completes) and keeping any failed
    /// packet queued for retry (`W1-05`).
    pub async fn flush_controller(
        &self,
        controller: &mut CoolerController,
        now: Instant,
    ) -> Result<usize, CoolerError> {
        struct WriteAttemptDropGuard<'a> {
            controller: Option<&'a mut CoolerController>,
            started_at: Instant,
        }

        impl<'a> WriteAttemptDropGuard<'a> {
            fn disarm(&mut self) -> Option<&'a mut CoolerController> {
                self.controller.take()
            }
        }

        impl Drop for WriteAttemptDropGuard<'_> {
            fn drop(&mut self) {
                if let Some(controller) = self.controller.take() {
                    let cancelled_at =
                        crate::traits::RealClock::monotonic_now().max(self.started_at);
                    controller.record_write_attempt_at(cancelled_at);
                }
            }
        }

        let Some(queued) = controller.peek_ready_at(now) else {
            return Ok(0);
        };
        if self.disconnected.load(Ordering::Acquire) {
            return Err(CoolerError::NotConnected);
        }
        let pkt = queued.command.encode()?;
        // Record write attempt before awaiting D-Bus and arm a drop guard so cancelling this
        // future mid-flight (even after >= BLE_WRITE_GAP has elapsed) records the cancellation
        // timestamp and still enforces `BLE_WRITE_GAP >= 80ms` on the next flush (`W1-12`, `W2-14`).
        controller.record_write_attempt_at(now);
        let mut drop_guard = WriteAttemptDropGuard {
            controller: Some(controller),
            started_at: now,
        };
        match self.write_packet(pkt).await {
            Ok(()) => {
                let completed_at = crate::traits::RealClock::monotonic_now().max(now);
                if let Some(controller) = drop_guard.disarm() {
                    controller.commit_sent_command_at(queued, completed_at);
                }
                Ok(1)
            }
            Err(err) => {
                let failed_at = crate::traits::RealClock::monotonic_now().max(now);
                if let Some(controller) = drop_guard.disarm() {
                    controller.record_write_attempt_at(failed_at);
                }
                Err(err)
            }
        }
    }

    pub async fn disconnect(&self) -> Result<(), CoolerError> {
        if self.disconnected.load(Ordering::Acquire) {
            return Ok(());
        }
        let dev_guard = Arc::clone(&self.device_lock).lock_owned().await;
        if self.disconnected.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        // Arm a disconnect cleanup guard holding the per-device lock before awaiting any D-Bus
        // teardown calls so that if the caller cancels disconnect() mid-teardown,
        // Device1.Disconnect is still issued under the same lock before any fast retry can connect.
        let mut cleanup_guard =
            ConnectCleanupGuard::with_owned_lock(self.dev_proxy.clone(), dev_guard);
        // Best-effort time-bounded turn-off sequence before closing GATT (`P1-21`).
        let need_fan_off = !self.fan_off_sent.load(Ordering::Acquire);
        let need_pump_off = !self.pump_off_sent.load(Ordering::Acquire);
        if need_fan_off || need_pump_off {
            let is_still_connected = matches!(
                tokio::time::timeout(
                    STOP_NOTIFY_TIMEOUT,
                    self.dev_proxy.get_property::<bool>("Connected"),
                )
                .await,
                Ok(Ok(true))
            );
            if is_still_connected {
                let opts: HashMap<String, Value<'_>> = HashMap::new();
                if need_fan_off {
                    let fan_off = CoolerPacketEncoder::turn_off(CMD_FAN);
                    let _ = tokio::time::timeout(
                        STOP_NOTIFY_TIMEOUT,
                        self.tx_proxy
                            .call_method("WriteValue", &(&fan_off[..], opts.clone())),
                    )
                    .await;
                    self.fan_off_sent.store(true, Ordering::Release);
                    if need_pump_off {
                        tokio::time::sleep(BLE_WRITE_GAP).await;
                    }
                }
                if need_pump_off {
                    let pump_off = CoolerPacketEncoder::turn_off(CMD_PUMP);
                    let _ = tokio::time::timeout(
                        STOP_NOTIFY_TIMEOUT,
                        self.tx_proxy
                            .call_method("WriteValue", &(&pump_off[..], opts)),
                    )
                    .await;
                    self.pump_off_sent.store(true, Ordering::Release);
                }
            }
        }
        if let Some(ref rx_proxy) = self.rx_proxy {
            let _ =
                tokio::time::timeout(STOP_NOTIFY_TIMEOUT, rx_proxy.call_method("StopNotify", &()))
                    .await;
        }
        let res = tokio::time::timeout(
            BLUEZ_GATT_TIMEOUT,
            self.dev_proxy.call_method("Disconnect", &()),
        )
        .await;
        cleanup_guard.disarm();
        res.map_err(|_| CoolerError::NotConnected)?
            .map_err(|_| CoolerError::NotConnected)?;
        Ok(())
    }
}

#[cfg(all(test, unix, feature = "bluez"))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use zbus::interface;

    struct TestDevice {
        connected: Arc<AtomicBool>,
        disconnect_calls: Arc<AtomicU32>,
    }

    #[interface(name = "org.bluez.Device1")]
    impl TestDevice {
        async fn disconnect(&self) -> zbus::fdo::Result<()> {
            self.disconnect_calls.fetch_add(1, Ordering::SeqCst);
            self.connected.store(false, Ordering::SeqCst);
            Ok(())
        }

        #[zbus(property)]
        async fn connected(&self) -> bool {
            self.connected.load(Ordering::SeqCst)
        }
    }

    struct TestTxChar {
        write_calls: Arc<AtomicU32>,
    }

    #[interface(name = "org.bluez.GattCharacteristic1")]
    impl TestTxChar {
        async fn write_value(
            &self,
            _value: Vec<u8>,
            _options: HashMap<String, Value<'_>>,
        ) -> zbus::fdo::Result<()> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct TestRxChar {
        stop_notify_calls: Arc<AtomicU32>,
    }

    #[interface(name = "org.bluez.GattCharacteristic1")]
    impl TestRxChar {
        async fn stop_notify(&self) -> zbus::fdo::Result<()> {
            self.stop_notify_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct TestAdapter {
        start_discovery_calls: Arc<AtomicU32>,
        stop_discovery_calls: Arc<AtomicU32>,
        discovering: Arc<AtomicBool>,
    }

    #[interface(name = "org.bluez.Adapter1")]
    impl TestAdapter {
        async fn start_discovery(&self) -> zbus::fdo::Result<()> {
            self.start_discovery_calls.fetch_add(1, Ordering::SeqCst);
            if self.discovering.swap(true, Ordering::SeqCst) {
                return Err(zbus::fdo::Error::Failed(
                    "org.bluez.Error.InProgress".into(),
                ));
            }
            Ok(())
        }

        async fn stop_discovery(&self) -> zbus::fdo::Result<()> {
            self.stop_discovery_calls.fetch_add(1, Ordering::SeqCst);
            self.discovering.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    struct PrivateDbusDaemon {
        child: std::process::Child,
        _dir: tempfile::TempDir,
        address: String,
    }

    impl PrivateDbusDaemon {
        fn start() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("bus.sock");
            let address = format!("unix:path={}", sock.display());
            let child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--address", &address])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("dbus-daemon must be available to run BlueZ unit tests");
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !sock.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            Self {
                child,
                _dir: dir,
                address,
            }
        }
    }

    impl Drop for PrivateDbusDaemon {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    async fn test_bus_pair(bus_name: &str) -> (PrivateDbusDaemon, Connection, Connection) {
        let daemon = PrivateDbusDaemon::start();
        let server_conn = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .name(bus_name.to_string())
            .unwrap()
            .build()
            .await
            .unwrap();
        let client_conn = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        (daemon, server_conn, client_conn)
    }

    async fn build_test_session(
        client_conn: &Connection,
        bus_name: &str,
        dev_path: &str,
        tx_path: &str,
        rx_path: &str,
    ) -> BluezGattSession {
        let dev_proxy = zbus::proxy::Builder::<Proxy>::new(client_conn)
            .destination(bus_name.to_string())
            .unwrap()
            .path(dev_path.to_string())
            .unwrap()
            .interface("org.bluez.Device1")
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        let tx_proxy = zbus::proxy::Builder::<Proxy>::new(client_conn)
            .destination(bus_name.to_string())
            .unwrap()
            .path(tx_path.to_string())
            .unwrap()
            .interface("org.bluez.GattCharacteristic1")
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        let rx_proxy = zbus::proxy::Builder::<Proxy>::new(client_conn)
            .destination(bus_name.to_string())
            .unwrap()
            .path(rx_path.to_string())
            .unwrap()
            .interface("org.bluez.GattCharacteristic1")
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        BluezGattSession {
            dev_proxy,
            tx_proxy,
            rx_proxy: Some(rx_proxy),
            device_lock: Arc::new(tokio::sync::Mutex::new(())),
            disconnected: AtomicBool::new(false),
            fan_off_sent: AtomicBool::new(false),
            pump_off_sent: AtomicBool::new(false),
        }
    }

    #[tokio::test]
    async fn stale_session_is_disconnected_and_rejects_writes_after_disconnect() {
        let bus_name = "org.test.bluez.stale_session";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let connected = Arc::new(AtomicBool::new(true));
        let disconnect_calls = Arc::new(AtomicU32::new(0));
        let write_calls = Arc::new(AtomicU32::new(0));
        let stop_notify_calls = Arc::new(AtomicU32::new(0));

        let dev_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF";
        let tx_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/service001/char002";
        let rx_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/service001/char003";

        server_conn
            .object_server()
            .at(
                dev_path,
                TestDevice {
                    connected: Arc::clone(&connected),
                    disconnect_calls: Arc::clone(&disconnect_calls),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                tx_path,
                TestTxChar {
                    write_calls: Arc::clone(&write_calls),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                rx_path,
                TestRxChar {
                    stop_notify_calls: Arc::clone(&stop_notify_calls),
                },
            )
            .await
            .unwrap();

        let session = build_test_session(&client_conn, bus_name, dev_path, tx_path, rx_path).await;
        assert!(session.is_connected().await);

        session.disconnect().await.unwrap();
        assert_eq!(disconnect_calls.load(Ordering::SeqCst), 1);
        assert_eq!(stop_notify_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            write_calls.load(Ordering::SeqCst),
            2,
            "disconnect() must send turn_off(CMD_FAN) then turn_off(CMD_PUMP)"
        );

        // Even if a newer session reconnects the same BlueZ device path, this stale handle
        // must still report disconnected and reject writes.
        connected.store(true, Ordering::SeqCst);
        assert!(!session.is_connected().await);
        let pkt = CoolerPacketEncoder::fan_speed(50).unwrap();
        assert_eq!(
            session.write_packet(pkt).await,
            Err(CoolerError::NotConnected)
        );
        assert_eq!(write_calls.load(Ordering::SeqCst), 2);

        // Repeat disconnect is an atomic no-op and does not kill the new connection.
        session.disconnect().await.unwrap();
        assert_eq!(disconnect_calls.load(Ordering::SeqCst), 1);
        assert_eq!(stop_notify_calls.load(Ordering::SeqCst), 1);
        assert_eq!(write_calls.load(Ordering::SeqCst), 2);
        assert!(connected.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn dropping_session_does_not_spawn_detached_disconnect() {
        let bus_name = "org.test.bluez.drop_session";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let connected = Arc::new(AtomicBool::new(true));
        let disconnect_calls = Arc::new(AtomicU32::new(0));
        let write_calls = Arc::new(AtomicU32::new(0));
        let stop_notify_calls = Arc::new(AtomicU32::new(0));

        let dev_path = "/org/bluez/hci0/dev_11_22_33_44_55_66";
        let tx_path = "/org/bluez/hci0/dev_11_22_33_44_55_66/service001/char002";
        let rx_path = "/org/bluez/hci0/dev_11_22_33_44_55_66/service001/char003";

        server_conn
            .object_server()
            .at(
                dev_path,
                TestDevice {
                    connected: Arc::clone(&connected),
                    disconnect_calls: Arc::clone(&disconnect_calls),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                tx_path,
                TestTxChar {
                    write_calls: Arc::clone(&write_calls),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                rx_path,
                TestRxChar {
                    stop_notify_calls: Arc::clone(&stop_notify_calls),
                },
            )
            .await
            .unwrap();

        let session = build_test_session(&client_conn, bus_name, dev_path, tx_path, rx_path).await;
        drop(session);

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(disconnect_calls.load(Ordering::SeqCst), 0);
        assert_eq!(stop_notify_calls.load(Ordering::SeqCst), 0);
        assert!(connected.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn discovery_guard_refcount_prevents_premature_stop_discovery() {
        let bus_name = "org.test.bluez.discovery_refcount";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let start_discovery_calls = Arc::new(AtomicU32::new(0));
        let stop_discovery_calls = Arc::new(AtomicU32::new(0));
        let discovering = Arc::new(AtomicBool::new(false));
        let adapter_path = "/org/bluez/hci0";

        server_conn
            .object_server()
            .at(
                adapter_path,
                TestAdapter {
                    start_discovery_calls: Arc::clone(&start_discovery_calls),
                    stop_discovery_calls: Arc::clone(&stop_discovery_calls),
                    discovering: Arc::clone(&discovering),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let adapters = vec![adapter_path.to_string()];

        // Verify start_discovery_on_adapters refcount serialization (`W1-25`, `W2-08`): the second
        // guard sees `active_refs > 0`, skips duplicate StartDiscovery (avoiding InProgress), and
        // holds its own ref so dropping the first guard does not prematurely stop discovery.
        let mut guard1 = DiscoveryGuard::new(client.clone());
        let mut guard2 = DiscoveryGuard::new(client.clone());

        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard1))
                .await,
            adapters
        );
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(discovering.load(Ordering::SeqCst));

        // Re-starting on the same guard or on a second guard must not issue another StartDiscovery
        // and must not double-increment for the same guard.
        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard1))
                .await,
            adapters
        );
        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard2))
                .await,
            adapters
        );
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 1);

        // Dropping the first guard transitions refcount 2 -> 1 and must NOT stop discovery.
        drop(guard1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 0);
        assert!(discovering.load(Ordering::SeqCst));

        // Dropping the last active guard transitions refcount 1 -> 0 and issues StopDiscovery once.
        drop(guard2);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while stop_discovery_calls.load(Ordering::SeqCst) < 1
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(!discovering.load(Ordering::SeqCst));

        // External InProgress (when this client had active_refs == 0) must leave active_refs == 0
        // so dropping the guard does not stop an external client's discovery session.
        discovering.store(true, Ordering::SeqCst);
        let mut guard3 = DiscoveryGuard::new(client.clone());
        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard3))
                .await,
            adapters
        );
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 2);
        assert!(!guard3.is_active());
        drop(guard3);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(discovering.load(Ordering::SeqCst));
    }

    struct SlowInProgressAdapter {
        start_discovery_calls: Arc<AtomicU32>,
        stop_discovery_calls: Arc<AtomicU32>,
        discovering: Arc<AtomicBool>,
        first_start_entered: Arc<tokio::sync::Notify>,
    }

    #[interface(name = "org.bluez.Adapter1")]
    impl SlowInProgressAdapter {
        async fn start_discovery(&self) -> zbus::fdo::Result<()> {
            let call_num = self.start_discovery_calls.fetch_add(1, Ordering::SeqCst);
            if call_num == 0 {
                self.first_start_entered.notify_one();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(zbus::fdo::Error::Failed(
                "org.bluez.Error.InProgress".into(),
            ))
        }

        async fn stop_discovery(&self) -> zbus::fdo::Result<()> {
            self.stop_discovery_calls.fetch_add(1, Ordering::SeqCst);
            self.discovering.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn concurrent_start_discovery_in_progress_never_creates_phantom_refcount() {
        let bus_name = "org.test.bluez.concurrent_in_progress";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let start_discovery_calls = Arc::new(AtomicU32::new(0));
        let stop_discovery_calls = Arc::new(AtomicU32::new(0));
        let discovering = Arc::new(AtomicBool::new(true));
        let first_start_entered = Arc::new(tokio::sync::Notify::new());
        let adapter_path = "/org/bluez/hci0";

        server_conn
            .object_server()
            .at(
                adapter_path,
                SlowInProgressAdapter {
                    start_discovery_calls: Arc::clone(&start_discovery_calls),
                    stop_discovery_calls: Arc::clone(&stop_discovery_calls),
                    discovering: Arc::clone(&discovering),
                    first_start_entered: Arc::clone(&first_start_entered),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let adapters = vec![adapter_path.to_string()];
        let mut guard1 = DiscoveryGuard::new(client.clone());
        let mut guard2 = DiscoveryGuard::new(client.clone());

        let (res1, res2) = tokio::join!(
            client.start_discovery_on_adapters(&adapters, Some(&mut guard1)),
            async {
                first_start_entered.notified().await;
                client
                    .start_discovery_on_adapters(&adapters, Some(&mut guard2))
                    .await
            }
        );

        assert_eq!(res1, adapters);
        assert_eq!(res2, adapters);
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 2);
        assert!(!guard1.is_active());
        assert!(!guard2.is_active());

        drop(guard1);
        drop(guard2);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 0);
        assert!(discovering.load(Ordering::SeqCst));
    }

    struct AdapterOnlyObjectManager {
        adapter_path: String,
        poll_count: Arc<AtomicU32>,
        second_poll_entered: Arc<tokio::sync::Notify>,
    }

    #[interface(name = "org.freedesktop.DBus.ObjectManager")]
    impl AdapterOnlyObjectManager {
        async fn get_managed_objects(&self) -> ManagedObjectsMap {
            let n = self.poll_count.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                self.second_poll_entered.notify_one();
                std::future::pending::<()>().await;
            }
            let mut root = HashMap::new();
            let mut ifaces = HashMap::new();
            ifaces.insert("org.bluez.Adapter1".to_string(), HashMap::new());
            root.insert(
                OwnedObjectPath::try_from(self.adapter_path.as_str()).unwrap(),
                ifaces,
            );
            root
        }
    }

    struct DelayedStopAdapter {
        start_discovery_calls: Arc<AtomicU32>,
        stop_discovery_calls: Arc<AtomicU32>,
        discovering: Arc<AtomicBool>,
    }

    #[interface(name = "org.bluez.Adapter1")]
    impl DelayedStopAdapter {
        async fn start_discovery(&self) -> zbus::fdo::Result<()> {
            self.start_discovery_calls.fetch_add(1, Ordering::SeqCst);
            if self.discovering.swap(true, Ordering::SeqCst) {
                return Err(zbus::fdo::Error::Failed(
                    "org.bluez.Error.InProgress".into(),
                ));
            }
            Ok(())
        }

        async fn stop_discovery(&self) -> zbus::fdo::Result<()> {
            tokio::time::sleep(Duration::from_millis(40)).await;
            self.stop_discovery_calls.fetch_add(1, Ordering::SeqCst);
            self.discovering.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn immediate_retry_after_cancelled_discover_and_connect_keeps_adapter_discovering() {
        let bus_name = "org.test.bluez.cancel_retry_discovery";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let start_discovery_calls = Arc::new(AtomicU32::new(0));
        let stop_discovery_calls = Arc::new(AtomicU32::new(0));
        let discovering = Arc::new(AtomicBool::new(false));
        let poll_count = Arc::new(AtomicU32::new(0));
        let second_poll_entered = Arc::new(tokio::sync::Notify::new());
        let adapter_path = "/org/bluez/hci0";

        server_conn
            .object_server()
            .at(
                "/",
                AdapterOnlyObjectManager {
                    adapter_path: adapter_path.to_string(),
                    poll_count: Arc::clone(&poll_count),
                    second_poll_entered: Arc::clone(&second_poll_entered),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                adapter_path,
                DelayedStopAdapter {
                    start_discovery_calls: Arc::clone(&start_discovery_calls),
                    stop_discovery_calls: Arc::clone(&stop_discovery_calls),
                    discovering: Arc::clone(&discovering),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let adapters = vec![adapter_path.to_string()];

        // Cancel discover_and_connect right after it has started discovery and entered attempt 1.
        tokio::select! {
            res = client.discover_and_connect(None, 3, Duration::from_millis(10)) => {
                panic!("discover_and_connect unexpectedly completed: {res:?}");
            }
            _ = second_poll_entered.notified() => {}
        }

        // Immediately retry discovery without waiting for the dropped guard's cleanup task.
        let mut retry_guard = DiscoveryGuard::new(client.clone());
        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut retry_guard))
                .await,
            adapters
        );

        // Allow any background cleanup task from the cancelled discover_and_connect to finish.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            discovering.load(Ordering::SeqCst),
            "adapter must remain discovering after immediate retry"
        );
        assert!(retry_guard.is_active());

        // Dropping the retry guard now cleanly stops discovery.
        drop(retry_guard);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while discovering.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!discovering.load(Ordering::SeqCst));
        assert!(stop_discovery_calls.load(Ordering::SeqCst) >= 1);
    }

    struct SlowStartAdapter {
        start_discovery_calls: Arc<AtomicU32>,
        stop_discovery_calls: Arc<AtomicU32>,
        discovering: Arc<AtomicBool>,
        start_entered: Arc<tokio::sync::Notify>,
        delay: Duration,
    }

    #[interface(name = "org.bluez.Adapter1")]
    impl SlowStartAdapter {
        async fn start_discovery(&self) -> zbus::fdo::Result<()> {
            self.start_discovery_calls.fetch_add(1, Ordering::SeqCst);
            // Simulate bluetoothd starting discovery immediately while the D-Bus reply is delayed.
            self.discovering.store(true, Ordering::SeqCst);
            self.start_entered.notify_one();
            tokio::time::sleep(self.delay).await;
            Ok(())
        }

        async fn stop_discovery(&self) -> zbus::fdo::Result<()> {
            self.stop_discovery_calls.fetch_add(1, Ordering::SeqCst);
            self.discovering.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancelled_and_timed_out_in_flight_start_discovery_cleans_up_adapter() {
        let bus_name = "org.test.bluez.inflight_start_cleanup";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let start_discovery_calls = Arc::new(AtomicU32::new(0));
        let stop_discovery_calls = Arc::new(AtomicU32::new(0));
        let discovering = Arc::new(AtomicBool::new(false));
        let start_entered = Arc::new(tokio::sync::Notify::new());
        let adapter_path = "/org/bluez/hci0";

        server_conn
            .object_server()
            .at(
                adapter_path,
                SlowStartAdapter {
                    start_discovery_calls: Arc::clone(&start_discovery_calls),
                    stop_discovery_calls: Arc::clone(&stop_discovery_calls),
                    discovering: Arc::clone(&discovering),
                    start_entered: Arc::clone(&start_entered),
                    delay: Duration::from_millis(120),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let adapters = vec![adapter_path.to_string()];

        // 1. Cancel start_discovery_on_adapters while StartDiscovery is in-flight after bluetoothd
        //    has already enabled discovery: cancellation must spawn StopDiscovery cleanup and
        //    return active_refs to 0 without leaking discovery.
        let mut guard1 = DiscoveryGuard::new(client.clone());
        tokio::select! {
            _ = client.start_discovery_on_adapters(&adapters, Some(&mut guard1)) => {
                panic!("start_discovery_on_adapters unexpectedly completed before cancel");
            }
            _ = start_entered.notified() => {}
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while (stop_discovery_calls.load(Ordering::SeqCst) < 1
            || discovering.load(Ordering::SeqCst))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 1);
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(!discovering.load(Ordering::SeqCst));
        assert!(!guard1.is_active());
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            0
        );

        // 2. Timeout during in-flight StartDiscovery: must issue best-effort StopDiscovery and
        //    leave active_refs == 0 so discovery does not leak in bluetoothd.
        let mut guard2 = DiscoveryGuard::new(client.clone());
        let started = client
            .start_discovery_on_adapters_with_timeout(
                &adapters,
                Some(&mut guard2),
                Duration::from_millis(30),
            )
            .await;
        assert!(started.is_empty());
        assert!(!guard2.is_active());
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 2);
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 2);
        assert!(!discovering.load(Ordering::SeqCst));
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            0
        );
    }

    struct StaticAdapterObjectManager {
        adapter_path: String,
    }

    #[interface(name = "org.freedesktop.DBus.ObjectManager")]
    impl StaticAdapterObjectManager {
        async fn get_managed_objects(&self) -> ManagedObjectsMap {
            let mut root = HashMap::new();
            let mut ifaces = HashMap::new();
            ifaces.insert("org.bluez.Adapter1".to_string(), HashMap::new());
            root.insert(
                OwnedObjectPath::try_from(self.adapter_path.as_str()).unwrap(),
                ifaces,
            );
            root
        }
    }

    #[tokio::test]
    async fn public_start_and_stop_discovery_coordinate_with_active_refs() {
        let bus_name = "org.test.bluez.public_start_stop_refs";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let start_discovery_calls = Arc::new(AtomicU32::new(0));
        let stop_discovery_calls = Arc::new(AtomicU32::new(0));
        let discovering = Arc::new(AtomicBool::new(false));
        let adapter_path = "/org/bluez/hci0";

        server_conn
            .object_server()
            .at(
                "/",
                StaticAdapterObjectManager {
                    adapter_path: adapter_path.to_string(),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                adapter_path,
                TestAdapter {
                    start_discovery_calls: Arc::clone(&start_discovery_calls),
                    stop_discovery_calls: Arc::clone(&stop_discovery_calls),
                    discovering: Arc::clone(&discovering),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let adapters = vec![adapter_path.to_string()];

        // Public start_discovery must acquire active_refs = 1 under adapter_locks.
        client.start_discovery().await.unwrap();
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(discovering.load(Ordering::SeqCst));
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            1
        );

        // A concurrent DiscoveryGuard must see active_refs == 1, increment to 2, and skip
        // duplicate StartDiscovery.
        let mut guard = DiscoveryGuard::new(client.clone());
        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard))
                .await,
            adapters
        );
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(guard.is_active());
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            2
        );

        // Public stop_discovery must decrement active_refs 2 -> 1 without stopping discovery
        // while the DiscoveryGuard is still active.
        client.stop_discovery().await;
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 0);
        assert!(discovering.load(Ordering::SeqCst));
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            1
        );

        // Calling public start_discovery again while active_refs == 1 increments to 2.
        client.start_discovery().await.unwrap();
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            2
        );

        // Dropping the guard transitions 2 -> 1 and keeps discovery active for the public caller.
        drop(guard);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while client
            .adapter_lock(adapter_path)
            .unwrap()
            .lock()
            .await
            .active_refs
            > 1
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            1
        );
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 0);
        assert!(discovering.load(Ordering::SeqCst));

        // Final public stop_discovery transitions 1 -> 0 and calls StopDiscovery once.
        client.stop_discovery().await;
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            0
        );
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(!discovering.load(Ordering::SeqCst));

        // Extra stop_discovery when active_refs == 0 must be a no-op and never stop external scans.
        discovering.store(true, Ordering::SeqCst);
        client.stop_discovery().await;
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(discovering.load(Ordering::SeqCst));
    }

    struct SlowStopAdapter {
        start_discovery_calls: Arc<AtomicU32>,
        stop_discovery_calls: Arc<AtomicU32>,
        discovering: Arc<AtomicBool>,
        stop_entered: Arc<tokio::sync::Notify>,
        stop_delay: Duration,
    }

    #[interface(name = "org.bluez.Adapter1")]
    impl SlowStopAdapter {
        async fn start_discovery(&self) -> zbus::fdo::Result<()> {
            self.start_discovery_calls.fetch_add(1, Ordering::SeqCst);
            if self.discovering.swap(true, Ordering::SeqCst) {
                return Err(zbus::fdo::Error::Failed(
                    "org.bluez.Error.InProgress".into(),
                ));
            }
            Ok(())
        }

        async fn stop_discovery(&self) -> zbus::fdo::Result<()> {
            self.stop_discovery_calls.fetch_add(1, Ordering::SeqCst);
            self.discovering.store(false, Ordering::SeqCst);
            self.stop_entered.notify_one();
            tokio::time::sleep(self.stop_delay).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn w4_01_cancelled_stop_discovery_blocks_stale_fast_path() {
        let bus_name = "org.test.bluez.w4_01_cancelled_stop";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let start_discovery_calls = Arc::new(AtomicU32::new(0));
        let stop_discovery_calls = Arc::new(AtomicU32::new(0));
        let discovering = Arc::new(AtomicBool::new(false));
        let stop_entered = Arc::new(tokio::sync::Notify::new());
        let adapter_path = "/org/bluez/hci0";

        server_conn
            .object_server()
            .at(
                adapter_path,
                SlowStopAdapter {
                    start_discovery_calls: Arc::clone(&start_discovery_calls),
                    stop_discovery_calls: Arc::clone(&stop_discovery_calls),
                    discovering: Arc::clone(&discovering),
                    stop_entered: Arc::clone(&stop_entered),
                    stop_delay: Duration::from_millis(80),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let adapters = vec![adapter_path.to_string()];

        // Start discovery normally -> active_refs == 1, discovering == true.
        let mut guard1 = DiscoveryGuard::new(client.clone());
        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard1))
                .await,
            adapters
        );
        let _ = guard1.take_adapters();
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(discovering.load(Ordering::SeqCst));

        // Cancel release_discovery_adapter mid-StopDiscovery RPC: bluetoothd has stopped scanning
        // and state.discovering is false, while state.active_refs is still 1.
        tokio::select! {
            _ = client.release_discovery_adapter(adapter_path) => {
                panic!("release_discovery_adapter completed before cancellation");
            }
            _ = stop_entered.notified() => {}
        }
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 1);
            assert!(!state.discovering);
        }
        assert!(!discovering.load(Ordering::SeqCst));

        // A concurrent start_discovery_on_adapters must NOT take the fast-path; it must issue
        // StartDiscovery again so bluetoothd is actually scanning.
        let mut guard2 = DiscoveryGuard::new(client.clone());
        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard2))
                .await,
            adapters
        );
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 2);
        assert!(discovering.load(Ordering::SeqCst));
        assert!(guard2.is_active());
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 2);
            assert!(state.discovering);
        }

        // Now the deferred cleanup from the cancelled stop runs: decrements 2 -> 1 without
        // stopping discovery.
        client.release_discovery_adapter(adapter_path).await;
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(discovering.load(Ordering::SeqCst));
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 1);
            assert!(state.discovering);
        }

        // Dropping guard2 transitions 1 -> 0 and stops discovery cleanly.
        drop(guard2);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while discovering.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!discovering.load(Ordering::SeqCst));
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            0
        );
    }

    struct SlowStartInProgressAdapter {
        start_discovery_calls: Arc<AtomicU32>,
        stop_discovery_calls: Arc<AtomicU32>,
        discovering: Arc<AtomicBool>,
        start_entered: Arc<tokio::sync::Notify>,
    }

    #[interface(name = "org.bluez.Adapter1")]
    impl SlowStartInProgressAdapter {
        async fn start_discovery(&self) -> zbus::fdo::Result<()> {
            let n = self.start_discovery_calls.fetch_add(1, Ordering::SeqCst);
            if self.discovering.swap(true, Ordering::SeqCst) {
                return Err(zbus::fdo::Error::Failed(
                    "org.bluez.Error.InProgress".into(),
                ));
            }
            if n == 0 {
                self.start_entered.notify_one();
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            Ok(())
        }

        async fn stop_discovery(&self) -> zbus::fdo::Result<()> {
            self.stop_discovery_calls.fetch_add(1, Ordering::SeqCst);
            self.discovering.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn w4_01_cancelled_start_discovery_in_progress_adopted_by_concurrent_start() {
        let bus_name = "org.test.bluez.w4_01_cancelled_start";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let start_discovery_calls = Arc::new(AtomicU32::new(0));
        let stop_discovery_calls = Arc::new(AtomicU32::new(0));
        let discovering = Arc::new(AtomicBool::new(false));
        let start_entered = Arc::new(tokio::sync::Notify::new());
        let adapter_path = "/org/bluez/hci0";

        server_conn
            .object_server()
            .at(
                adapter_path,
                SlowStartInProgressAdapter {
                    start_discovery_calls: Arc::clone(&start_discovery_calls),
                    stop_discovery_calls: Arc::clone(&stop_discovery_calls),
                    discovering: Arc::clone(&discovering),
                    start_entered: Arc::clone(&start_entered),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let adapters = vec![adapter_path.to_string()];

        // Cancel StartDiscovery mid-RPC after bluetoothd already enabled discovery.
        let mut guard1 = DiscoveryGuard::new(client.clone());
        tokio::select! {
            _ = client.start_discovery_on_adapters(&adapters, Some(&mut guard1)) => {
                panic!("start_discovery_on_adapters completed before cancel");
            }
            _ = start_entered.notified() => {}
        }

        // Immediately start discovery on guard2: whether guard2 runs before the spawned cleanup
        // (receiving InProgress with active_refs == 2 and adopting the session) or after cleanup
        // (receiving Ok(())), guard2 must own an active discovering session.
        let mut guard2 = DiscoveryGuard::new(client.clone());
        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard2))
                .await,
            adapters
        );

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(guard2.is_active());
        assert!(discovering.load(Ordering::SeqCst));
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 1);
            assert!(state.discovering);
        }

        // Dropping guard2 stops discovery cleanly and returns active_refs to 0.
        drop(guard2);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while discovering.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!discovering.load(Ordering::SeqCst));
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            0
        );
    }

    struct ToggleFailMultiAdapterObjectManager {
        adapter_paths: Vec<String>,
        fail_calls: Arc<AtomicBool>,
    }

    #[interface(name = "org.freedesktop.DBus.ObjectManager")]
    impl ToggleFailMultiAdapterObjectManager {
        async fn get_managed_objects(&self) -> zbus::fdo::Result<ManagedObjectsMap> {
            if self.fail_calls.load(Ordering::SeqCst) {
                return Err(zbus::fdo::Error::Failed("ObjectManager unavailable".into()));
            }
            let mut root = HashMap::new();
            for path in &self.adapter_paths {
                let mut ifaces = HashMap::new();
                ifaces.insert("org.bluez.Adapter1".to_string(), HashMap::new());
                root.insert(OwnedObjectPath::try_from(path.as_str()).unwrap(), ifaces);
            }
            Ok(root)
        }
    }

    #[tokio::test]
    async fn w4_02_stop_discovery_releases_tracked_adapters_without_object_manager_and_survives_cancel(
    ) {
        let bus_name = "org.test.bluez.w4_02_stop_discovery";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let fail_calls = Arc::new(AtomicBool::new(false));
        let hci0 = "/org/bluez/hci0";
        let hci1 = "/org/bluez/hci1";

        let start0 = Arc::new(AtomicU32::new(0));
        let stop0 = Arc::new(AtomicU32::new(0));
        let disc0 = Arc::new(AtomicBool::new(false));
        let stop_entered = Arc::new(tokio::sync::Notify::new());

        let start1 = Arc::new(AtomicU32::new(0));
        let stop1 = Arc::new(AtomicU32::new(0));
        let disc1 = Arc::new(AtomicBool::new(false));

        server_conn
            .object_server()
            .at(
                "/",
                ToggleFailMultiAdapterObjectManager {
                    adapter_paths: vec![hci0.to_string(), hci1.to_string()],
                    fail_calls: Arc::clone(&fail_calls),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                hci0,
                SlowStopAdapter {
                    start_discovery_calls: Arc::clone(&start0),
                    stop_discovery_calls: Arc::clone(&stop0),
                    discovering: Arc::clone(&disc0),
                    stop_entered: Arc::clone(&stop_entered),
                    stop_delay: Duration::from_millis(60),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                hci1,
                SlowStopAdapter {
                    start_discovery_calls: Arc::clone(&start1),
                    stop_discovery_calls: Arc::clone(&stop1),
                    discovering: Arc::clone(&disc1),
                    stop_entered: Arc::clone(&stop_entered),
                    stop_delay: Duration::from_millis(60),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);

        // 1. Start discovery on both adapters, then fail GetManagedObjects: stop_discovery must
        //    still release all tracked adapters from adapter_locks without leaking active_refs.
        client.start_discovery().await.unwrap();
        assert!(disc0.load(Ordering::SeqCst));
        assert!(disc1.load(Ordering::SeqCst));
        assert_eq!(
            client.adapter_lock(hci0).unwrap().lock().await.active_refs,
            1
        );
        assert_eq!(
            client.adapter_lock(hci1).unwrap().lock().await.active_refs,
            1
        );

        fail_calls.store(true, Ordering::SeqCst);
        client.stop_discovery().await;
        assert!(!disc0.load(Ordering::SeqCst));
        assert!(!disc1.load(Ordering::SeqCst));
        assert_eq!(stop0.load(Ordering::SeqCst), 1);
        assert_eq!(stop1.load(Ordering::SeqCst), 1);
        assert_eq!(
            client.adapter_lock(hci0).unwrap().lock().await.active_refs,
            0
        );
        assert_eq!(
            client.adapter_lock(hci1).unwrap().lock().await.active_refs,
            0
        );
        // Consume the stored permit emitted during part 1 so part 2 only cancels after StopDiscovery starts.
        stop_entered.notified().await;

        // 2. Start discovery again, then cancel stop_discovery mid-RPC: PendingStopGuard must
        //    finish releasing both adapters in the background without leaking active_refs.
        fail_calls.store(false, Ordering::SeqCst);
        client.start_discovery().await.unwrap();
        assert!(disc0.load(Ordering::SeqCst));
        assert!(disc1.load(Ordering::SeqCst));

        tokio::select! {
            _ = client.stop_discovery() => {
                panic!("stop_discovery completed before cancellation");
            }
            _ = stop_entered.notified() => {}
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while (client.adapter_lock(hci0).unwrap().lock().await.active_refs > 0
            || client.adapter_lock(hci1).unwrap().lock().await.active_refs > 0)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            client.adapter_lock(hci0).unwrap().lock().await.active_refs,
            0
        );
        assert_eq!(
            client.adapter_lock(hci1).unwrap().lock().await.active_refs,
            0
        );
        assert!(!disc0.load(Ordering::SeqCst));
        assert!(!disc1.load(Ordering::SeqCst));
        assert!(stop0.load(Ordering::SeqCst) >= 2);
        assert!(stop1.load(Ordering::SeqCst) >= 2);
    }

    struct SerializedTestDevice {
        connected: Arc<AtomicBool>,
        connect_calls: Arc<AtomicU32>,
        disconnect_calls: Arc<AtomicU32>,
        disconnect_entered: Arc<tokio::sync::Notify>,
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    #[interface(name = "org.bluez.Device1")]
    impl SerializedTestDevice {
        async fn connect(&self) -> zbus::fdo::Result<()> {
            self.events.lock().unwrap().push("connect_start");
            self.connect_calls.fetch_add(1, Ordering::SeqCst);
            self.connected.store(true, Ordering::SeqCst);
            self.events.lock().unwrap().push("connect_end");
            Ok(())
        }

        async fn disconnect(&self) -> zbus::fdo::Result<()> {
            self.events.lock().unwrap().push("disconnect_start");
            self.disconnect_entered.notify_one();
            tokio::time::sleep(Duration::from_millis(60)).await;
            self.disconnect_calls.fetch_add(1, Ordering::SeqCst);
            self.connected.store(false, Ordering::SeqCst);
            self.events.lock().unwrap().push("disconnect_end");
            Ok(())
        }

        #[zbus(property)]
        async fn connected(&self) -> bool {
            self.connected.load(Ordering::SeqCst)
        }
    }

    struct CancelOnceRxChar {
        start_notify_calls: Arc<AtomicU32>,
        stop_notify_calls: Arc<AtomicU32>,
        first_notify_entered: Arc<tokio::sync::Notify>,
    }

    #[interface(name = "org.bluez.GattCharacteristic1")]
    impl CancelOnceRxChar {
        async fn start_notify(&self) -> zbus::fdo::Result<()> {
            let n = self.start_notify_calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                self.first_notify_entered.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(())
        }

        async fn stop_notify(&self) -> zbus::fdo::Result<()> {
            self.stop_notify_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn w4_11_connect_cleanup_and_disconnect_serialize_per_device_before_fast_retry() {
        let bus_name = "org.test.bluez.w4_11_device_lock";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;

        let dev_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_11";
        let tx_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_11/service001/char002";
        let rx_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_11/service001/char003";

        let connected = Arc::new(AtomicBool::new(false));
        let connect_calls = Arc::new(AtomicU32::new(0));
        let disconnect_calls = Arc::new(AtomicU32::new(0));
        let disconnect_entered = Arc::new(tokio::sync::Notify::new());
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let write_calls = Arc::new(AtomicU32::new(0));
        let start_notify_calls = Arc::new(AtomicU32::new(0));
        let stop_notify_calls = Arc::new(AtomicU32::new(0));
        let first_notify_entered = Arc::new(tokio::sync::Notify::new());

        server_conn
            .object_server()
            .at(
                dev_path,
                SerializedTestDevice {
                    connected: Arc::clone(&connected),
                    connect_calls: Arc::clone(&connect_calls),
                    disconnect_calls: Arc::clone(&disconnect_calls),
                    disconnect_entered: Arc::clone(&disconnect_entered),
                    events: Arc::clone(&events),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                tx_path,
                TestTxChar {
                    write_calls: Arc::clone(&write_calls),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                rx_path,
                CancelOnceRxChar {
                    start_notify_calls: Arc::clone(&start_notify_calls),
                    stop_notify_calls: Arc::clone(&stop_notify_calls),
                    first_notify_entered: Arc::clone(&first_notify_entered),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let cooler = DiscoveredCooler {
            device_path: dev_path.to_string(),
            address: "AA:BB:CC:DD:EE:11".to_string(),
            name: "LCT21001".to_string(),
            model: LctDeviceModel::Lct21001,
            tx_char_path: Some(tx_path.to_string()),
            rx_char_path: Some(rx_path.to_string()),
            connected: false,
        };

        // 1. Cancel connect_cooler_with_timeout after Device1.Connect succeeded (during
        //    StartNotify): ConnectCleanupGuard spawns Disconnect under the per-device lock.
        tokio::select! {
            res = client.connect_cooler_with_timeout(&cooler, Duration::from_secs(2)) => {
                panic!("first connect unexpectedly finished: {res:?}");
            }
            _ = first_notify_entered.notified() => {}
        }

        // Immediate fast retry must wait for the background Disconnect to finish before calling
        // Connect again, so the new session is never torn down by the stale cleanup task.
        let session = client
            .connect_cooler_with_timeout(&cooler, Duration::from_secs(2))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(connected.load(Ordering::SeqCst));
        assert!(session.is_connected().await);
        assert_eq!(connect_calls.load(Ordering::SeqCst), 2);
        assert_eq!(disconnect_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "connect_start",
                "connect_end",
                "disconnect_start",
                "disconnect_end",
                "connect_start",
                "connect_end",
            ]
        );

        // Consume the stored permit emitted during part 1's background Disconnect.
        disconnect_entered.notified().await;

        // 2. Cancel BluezGattSession::disconnect mid-Disconnect, then immediately reconnect:
        //    the background Disconnect from disconnect()'s guard must complete before the retry's
        //    Connect runs.
        tokio::select! {
            res = session.disconnect() => {
                panic!("disconnect unexpectedly completed before cancel: {res:?}");
            }
            _ = disconnect_entered.notified() => {}
        }

        let session2 = client
            .connect_cooler_with_timeout(&cooler, Duration::from_secs(2))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(connected.load(Ordering::SeqCst));
        assert!(session2.is_connected().await);
        assert_eq!(connect_calls.load(Ordering::SeqCst), 3);
        // 1 from part 1 cleanup + 1 cancelled in-flight Disconnect + 1 serialized guard Disconnect.
        assert_eq!(disconnect_calls.load(Ordering::SeqCst), 3);
        let ev = events.lock().unwrap();
        assert_eq!(
            &ev[ev.len() - 2..],
            &["connect_start", "connect_end"],
            "all prior Disconnects must complete before the final Connect: {ev:?}"
        );
    }

    struct DelayedRevealObjectManager {
        adapter_path: String,
        dev_path: String,
        tx_path: String,
        rx_path: String,
        discovering: Arc<AtomicBool>,
    }

    #[interface(name = "org.freedesktop.DBus.ObjectManager")]
    impl DelayedRevealObjectManager {
        async fn get_managed_objects(&self) -> zbus::fdo::Result<ManagedObjectsMap> {
            let mut objects: ManagedObjectsMap = HashMap::new();
            let mut adapter_ifaces: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
            adapter_ifaces.insert("org.bluez.Adapter1".to_string(), HashMap::new());
            objects.insert(
                OwnedObjectPath::try_from(self.adapter_path.as_str()).unwrap(),
                adapter_ifaces,
            );
            if self.discovering.load(Ordering::SeqCst) {
                let mut dev_props: HashMap<String, OwnedValue> = HashMap::new();
                dev_props.insert(
                    "Address".to_string(),
                    OwnedValue::from(zbus::zvariant::Str::from("AA:BB:CC:DD:EE:52")),
                );
                dev_props.insert(
                    "Name".to_string(),
                    OwnedValue::from(zbus::zvariant::Str::from("LCT21001")),
                );
                dev_props.insert("Connected".to_string(), OwnedValue::from(false));
                let mut dev_ifaces: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
                dev_ifaces.insert("org.bluez.Device1".to_string(), dev_props);
                objects.insert(
                    OwnedObjectPath::try_from(self.dev_path.as_str()).unwrap(),
                    dev_ifaces,
                );

                let mut tx_props: HashMap<String, OwnedValue> = HashMap::new();
                tx_props.insert(
                    "UUID".to_string(),
                    OwnedValue::from(zbus::zvariant::Str::from(NORDIC_UART_CHAR_TX)),
                );
                let mut tx_ifaces: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
                tx_ifaces.insert("org.bluez.GattCharacteristic1".to_string(), tx_props);
                objects.insert(
                    OwnedObjectPath::try_from(self.tx_path.as_str()).unwrap(),
                    tx_ifaces,
                );

                let mut rx_props: HashMap<String, OwnedValue> = HashMap::new();
                rx_props.insert(
                    "UUID".to_string(),
                    OwnedValue::from(zbus::zvariant::Str::from(NORDIC_UART_CHAR_RX)),
                );
                let mut rx_ifaces: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
                rx_ifaces.insert("org.bluez.GattCharacteristic1".to_string(), rx_props);
                objects.insert(
                    OwnedObjectPath::try_from(self.rx_path.as_str()).unwrap(),
                    rx_ifaces,
                );
            }
            Ok(objects)
        }
    }

    #[tokio::test]
    async fn w5_02_discover_and_connect_holds_device_lock_across_discovery_release_on_cancel() {
        let bus_name = "org.test.bluez.w5_02_continuous_lock";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;

        let adapter_path = "/org/bluez/hci0";
        let dev_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_52";
        let tx_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_52/service001/char002";
        let rx_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_52/service001/char003";

        let start_calls = Arc::new(AtomicU32::new(0));
        let stop_calls = Arc::new(AtomicU32::new(0));
        let discovering = Arc::new(AtomicBool::new(false));
        let stop_entered = Arc::new(tokio::sync::Notify::new());

        let connected = Arc::new(AtomicBool::new(false));
        let connect_calls = Arc::new(AtomicU32::new(0));
        let disconnect_calls = Arc::new(AtomicU32::new(0));
        let disconnect_entered = Arc::new(tokio::sync::Notify::new());
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let write_calls = Arc::new(AtomicU32::new(0));
        let start_notify_calls = Arc::new(AtomicU32::new(0));
        let stop_notify_calls = Arc::new(AtomicU32::new(0));

        server_conn
            .object_server()
            .at(
                "/",
                DelayedRevealObjectManager {
                    adapter_path: adapter_path.to_string(),
                    dev_path: dev_path.to_string(),
                    tx_path: tx_path.to_string(),
                    rx_path: rx_path.to_string(),
                    discovering: Arc::clone(&discovering),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                adapter_path,
                SlowStopAdapter {
                    start_discovery_calls: Arc::clone(&start_calls),
                    stop_discovery_calls: Arc::clone(&stop_calls),
                    discovering: Arc::clone(&discovering),
                    stop_entered: Arc::clone(&stop_entered),
                    stop_delay: Duration::from_millis(80),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                dev_path,
                SerializedTestDevice {
                    connected: Arc::clone(&connected),
                    connect_calls: Arc::clone(&connect_calls),
                    disconnect_calls: Arc::clone(&disconnect_calls),
                    disconnect_entered: Arc::clone(&disconnect_entered),
                    events: Arc::clone(&events),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                tx_path,
                TestTxChar {
                    write_calls: Arc::clone(&write_calls),
                },
            )
            .await
            .unwrap();
        struct OkRxChar {
            start_notify_calls: Arc<AtomicU32>,
            stop_notify_calls: Arc<AtomicU32>,
        }
        #[interface(name = "org.bluez.GattCharacteristic1")]
        impl OkRxChar {
            async fn start_notify(&self) -> zbus::fdo::Result<()> {
                self.start_notify_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn stop_notify(&self) -> zbus::fdo::Result<()> {
                self.stop_notify_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        server_conn
            .object_server()
            .at(
                rx_path,
                OkRxChar {
                    start_notify_calls: Arc::clone(&start_notify_calls),
                    stop_notify_calls: Arc::clone(&stop_notify_calls),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let cooler = DiscoveredCooler {
            device_path: dev_path.to_string(),
            address: "AA:BB:CC:DD:EE:52".to_string(),
            name: "LCT21001".to_string(),
            model: LctDeviceModel::Lct21001,
            tx_char_path: Some(tx_path.to_string()),
            rx_char_path: Some(rx_path.to_string()),
            connected: false,
        };

        // Cancel discover_and_connect AFTER connect_cooler_with_timeout_locked succeeded and while
        // release_discovery_adapter is awaiting StopDiscovery.
        tokio::select! {
            res = client.discover_and_connect(None, 3, Duration::from_millis(5)) => {
                panic!("discover_and_connect unexpectedly completed before cancel: {res:?}");
            }
            _ = stop_entered.notified() => {}
        }

        // Because device_lock was held continuously from connect_cooler_with_timeout_locked into
        // session_cleanup's ConnectCleanupGuard::with_owned_lock, an immediate retry must wait
        // until the background Disconnect completes before issuing the second Connect.
        let session = client
            .connect_cooler_with_timeout(&cooler, Duration::from_secs(2))
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while client
            .adapter_lock(adapter_path)
            .unwrap()
            .lock()
            .await
            .active_refs
            > 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(connected.load(Ordering::SeqCst));
        assert!(session.is_connected().await);
        assert_eq!(connect_calls.load(Ordering::SeqCst), 2);
        assert_eq!(disconnect_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            client
                .adapter_lock(adapter_path)
                .unwrap()
                .lock()
                .await
                .active_refs,
            0
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "connect_start",
                "connect_end",
                "disconnect_start",
                "disconnect_end",
                "connect_start",
                "connect_end",
            ]
        );
    }

    #[tokio::test]
    async fn w5_12_public_stop_discovery_never_steals_discovery_guard_ref() {
        let bus_name = "org.test.bluez.w5_12_public_refs";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;

        let adapter_path = "/org/bluez/hci0";
        let start_calls = Arc::new(AtomicU32::new(0));
        let stop_calls = Arc::new(AtomicU32::new(0));
        let discovering = Arc::new(AtomicBool::new(false));

        server_conn
            .object_server()
            .at(
                "/",
                AdapterOnlyObjectManager {
                    adapter_path: adapter_path.to_string(),
                    poll_count: Arc::new(AtomicU32::new(0)),
                    second_poll_entered: Arc::new(tokio::sync::Notify::new()),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                adapter_path,
                TestAdapter {
                    start_discovery_calls: Arc::clone(&start_calls),
                    stop_discovery_calls: Arc::clone(&stop_calls),
                    discovering: Arc::clone(&discovering),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let adapters = vec![adapter_path.to_string()];

        // 1. Acquire a DiscoveryGuard (internal discover_and_connect ref, public_refs == 0).
        let mut guard = DiscoveryGuard::new(client.clone());
        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard))
                .await,
            adapters
        );
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 1);
            assert_eq!(state.public_refs, 0);
            assert!(state.discovering);
        }

        // Public stop_discovery must be a no-op when public_refs == 0 and never steal the guard's ref.
        client.stop_discovery().await;
        client.stop_discovery().await;
        assert_eq!(stop_calls.load(Ordering::SeqCst), 0);
        assert!(discovering.load(Ordering::SeqCst));
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 1);
            assert_eq!(state.public_refs, 0);
        }

        // 2. Public start_discovery adds 1 public_ref (active_refs == 2, public_refs == 1).
        client.start_discovery().await.unwrap();
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 2);
            assert_eq!(state.public_refs, 1);
        }

        // Calling public stop_discovery twice must release ONLY the 1 public_ref, leaving the
        // DiscoveryGuard's ref intact.
        client.stop_discovery().await;
        client.stop_discovery().await;
        assert_eq!(stop_calls.load(Ordering::SeqCst), 0);
        assert!(discovering.load(Ordering::SeqCst));
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 1);
            assert_eq!(state.public_refs, 0);
        }

        // 3. Dropping the DiscoveryGuard releases the remaining ref and stops discovery.
        drop(guard);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while client
            .adapter_lock(adapter_path)
            .unwrap()
            .lock()
            .await
            .active_refs
            > 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        assert!(!discovering.load(Ordering::SeqCst));
        let lock = client.adapter_lock(adapter_path).unwrap();
        let state = lock.lock().await;
        assert_eq!(state.active_refs, 0);
        assert_eq!(state.public_refs, 0);
    }

    #[tokio::test]
    async fn w6_05_cancelled_public_discovery_does_not_steal_next_session() {
        struct ControlledDiscoveryAdapter {
            start_calls: Arc<AtomicU32>,
            stop_calls: Arc<AtomicU32>,
            discovering: Arc<AtomicBool>,
            block_start_once: Arc<AtomicBool>,
            start_entered: Arc<tokio::sync::Notify>,
            start_release: Arc<tokio::sync::Notify>,
            block_stop_once: Arc<AtomicBool>,
            stop_entered: Arc<tokio::sync::Notify>,
            stop_release: Arc<tokio::sync::Notify>,
        }

        #[interface(name = "org.bluez.Adapter1")]
        impl ControlledDiscoveryAdapter {
            async fn start_discovery(&self) -> zbus::fdo::Result<()> {
                self.start_calls.fetch_add(1, Ordering::SeqCst);
                if self.block_start_once.swap(false, Ordering::SeqCst) {
                    self.discovering.store(true, Ordering::SeqCst);
                    self.start_entered.notify_one();
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), self.start_release.notified())
                            .await;
                    return Ok(());
                }
                if self.discovering.swap(true, Ordering::SeqCst) {
                    return Err(zbus::fdo::Error::Failed(
                        "org.bluez.Error.InProgress".to_string(),
                    ));
                }
                Ok(())
            }

            async fn stop_discovery(&self) -> zbus::fdo::Result<()> {
                self.stop_calls.fetch_add(1, Ordering::SeqCst);
                self.discovering.store(false, Ordering::SeqCst);
                if self.block_stop_once.swap(false, Ordering::SeqCst) {
                    self.stop_entered.notify_one();
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), self.stop_release.notified())
                            .await;
                }
                Ok(())
            }
        }

        let bus_name = "org.test.bluez.w6_05_cancelled_public_discovery";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;

        let adapter_path = "/org/bluez/hci0";
        let start_calls = Arc::new(AtomicU32::new(0));
        let stop_calls = Arc::new(AtomicU32::new(0));
        let discovering = Arc::new(AtomicBool::new(false));
        let block_start_once = Arc::new(AtomicBool::new(true));
        let start_entered = Arc::new(tokio::sync::Notify::new());
        let start_release = Arc::new(tokio::sync::Notify::new());
        let block_stop_once = Arc::new(AtomicBool::new(false));
        let stop_entered = Arc::new(tokio::sync::Notify::new());
        let stop_release = Arc::new(tokio::sync::Notify::new());

        struct SimpleAdapterObjectManager {
            adapter_path: String,
        }

        #[interface(name = "org.freedesktop.DBus.ObjectManager")]
        impl SimpleAdapterObjectManager {
            async fn get_managed_objects(&self) -> ManagedObjectsMap {
                let mut root = HashMap::new();
                let mut ifaces = HashMap::new();
                ifaces.insert("org.bluez.Adapter1".to_string(), HashMap::new());
                root.insert(
                    OwnedObjectPath::try_from(self.adapter_path.as_str()).unwrap(),
                    ifaces,
                );
                root
            }
        }

        server_conn
            .object_server()
            .at(
                "/",
                SimpleAdapterObjectManager {
                    adapter_path: adapter_path.to_string(),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                adapter_path,
                ControlledDiscoveryAdapter {
                    start_calls: Arc::clone(&start_calls),
                    stop_calls: Arc::clone(&stop_calls),
                    discovering: Arc::clone(&discovering),
                    block_start_once: Arc::clone(&block_start_once),
                    start_entered: Arc::clone(&start_entered),
                    start_release: Arc::clone(&start_release),
                    block_stop_once: Arc::clone(&block_stop_once),
                    stop_entered: Arc::clone(&stop_entered),
                    stop_release: Arc::clone(&stop_release),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);

        // Scenario 1: cancel public start_discovery() mid-RPC, then run stop_discovery() +
        // start_discovery() for the next session. The cancelled start's background cleanup must
        // neither steal public_refs nor stop the next session.
        tokio::select! {
            res = client.start_discovery() => {
                panic!("start_discovery unexpectedly completed before cancel: {res:?}");
            }
            _ = start_entered.notified() => {}
        }
        start_release.notify_one();

        client.stop_discovery().await;
        client.start_discovery().await.unwrap();

        // Allow any spawned background cleanup task from the cancelled start_discovery to settle.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            discovering.load(Ordering::SeqCst),
            "cancelled start_discovery cleanup must not stop the next public session"
        );
        let gen_after_s1 = {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 1);
            assert_eq!(state.public_refs, 1);
            assert!(state.discovering);
            assert_eq!(state.public_gen, 1);
            state.public_gen
        };

        // Scenario 2: cancel public stop_discovery() mid-StopDiscovery RPC, then run
        // stop_discovery() + start_discovery() for the next session. Neither the cancelled stop's
        // public_gen-scoped PendingStopGuard nor its non-public active_ref guard may steal the new
        // session's public_refs or stop discovery.
        block_stop_once.store(true, Ordering::SeqCst);
        tokio::select! {
            _ = client.stop_discovery() => {
                panic!("stop_discovery unexpectedly completed before cancel");
            }
            _ = stop_entered.notified() => {}
        }
        stop_release.notify_one();

        client.stop_discovery().await;
        client.start_discovery().await.unwrap();

        // Allow any spawned background cleanup tasks from the cancelled stop_discovery to settle.
        tokio::time::sleep(Duration::from_millis(80)).await;
        // Also deterministically exercise the stale public_gen guard directly.
        client
            .release_public_discovery_adapter(adapter_path, Some(gen_after_s1))
            .await;

        assert!(
            discovering.load(Ordering::SeqCst),
            "cancelled stop_discovery cleanup must not stop the next public session"
        );
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 1);
            assert_eq!(state.public_refs, 1);
            assert!(state.discovering);
            assert_eq!(state.public_gen, gen_after_s1 + 1);
        }

        // Clean shutdown of the active public session.
        client.stop_discovery().await;
        assert!(!discovering.load(Ordering::SeqCst));
        let lock = client.adapter_lock(adapter_path).unwrap();
        let state = lock.lock().await;
        assert_eq!(state.active_refs, 0);
        assert_eq!(state.public_refs, 0);
        assert!(!state.discovering);
    }

    #[cfg(all(unix, feature = "bluez"))]
    #[tokio::test]
    async fn w8_05_in_progress_during_stopping_does_not_adopt_session() {
        struct InProgressAdapter;

        #[zbus::interface(name = "org.bluez.Adapter1")]
        impl InProgressAdapter {
            async fn start_discovery(&self) -> zbus::fdo::Result<()> {
                Err(zbus::fdo::Error::Failed(
                    "org.bluez.Error.InProgress: stop in progress".to_string(),
                ))
            }
            async fn stop_discovery(&self) -> zbus::fdo::Result<()> {
                Ok(())
            }
        }

        let bus_name = "org.test.bluez.w8_05_in_progress_stopping";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let adapter_path = "/org/bluez/hci_w805";
        server_conn
            .object_server()
            .at(adapter_path, InProgressAdapter)
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let mut state = lock.lock().await;
            state.active_refs = 1;
            state.discovering = false;
            state.stopping = true;
        }

        let started = client
            .start_discovery_on_adapters_with_timeout(
                &[adapter_path.to_string()],
                None,
                Duration::from_secs(2),
            )
            .await;
        assert!(
            started.is_empty(),
            "InProgress while stopping == true must not report adapter as started"
        );
        {
            let lock = client.adapter_lock(adapter_path).unwrap();
            let state = lock.lock().await;
            assert_eq!(state.active_refs, 1, "caller ref must be rolled back");
            assert_eq!(state.public_refs, 0, "public_refs must not be incremented");
            assert!(
                !state.discovering,
                "must not falsely adopt stopping session"
            );
            assert!(state.stopping);
        }
    }

    #[cfg(all(unix, feature = "bluez"))]
    #[tokio::test]
    async fn w8_06_stop_discovery_cancel_during_lock_collection_releases_collected() {
        struct SimpleAdapter {
            stop_calls: Arc<AtomicU32>,
        }

        #[zbus::interface(name = "org.bluez.Adapter1")]
        impl SimpleAdapter {
            async fn start_discovery(&self) -> zbus::fdo::Result<()> {
                Ok(())
            }
            async fn stop_discovery(&self) -> zbus::fdo::Result<()> {
                self.stop_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let bus_name = "org.test.bluez.w8_06_stop_discovery_cancel";
        let (_daemon, server_conn, client_conn) = test_bus_pair(bus_name).await;
        let stop_calls_a = Arc::new(AtomicU32::new(0));
        let stop_calls_b = Arc::new(AtomicU32::new(0));
        let path_a = "/org/bluez/hci_w806_a";
        let path_b = "/org/bluez/hci_w806_b";
        server_conn
            .object_server()
            .at(
                path_a,
                SimpleAdapter {
                    stop_calls: Arc::clone(&stop_calls_a),
                },
            )
            .await
            .unwrap();
        server_conn
            .object_server()
            .at(
                path_b,
                SimpleAdapter {
                    stop_calls: Arc::clone(&stop_calls_b),
                },
            )
            .await
            .unwrap();

        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);
        let mut bg_released = false;
        for blocked_path in [path_b, path_a] {
            for p in [path_a, path_b] {
                let lock = client.adapter_lock(p).unwrap();
                let mut st = lock.lock().await;
                st.active_refs = 1;
                st.discovering = true;
                st.stopping = false;
                st.public_refs = 0;
                let _ = st.acquire_public_ref();
            }
            let before = stop_calls_a.load(Ordering::SeqCst) + stop_calls_b.load(Ordering::SeqCst);
            let lock_blocked = client.adapter_lock(blocked_path).unwrap();
            let guard = lock_blocked.lock().await;
            let _ = tokio::time::timeout(Duration::from_millis(40), client.stop_discovery()).await;
            drop(guard);
            tokio::time::sleep(Duration::from_millis(80)).await;
            let after = stop_calls_a.load(Ordering::SeqCst) + stop_calls_b.load(Ordering::SeqCst);
            if after > before {
                bg_released = true;
            }
            client.stop_discovery().await;
        }
        assert!(
            bg_released,
            "PendingStopGuard must release already-collected adapter when stop_discovery() is cancelled mid-collection"
        );
    }

    #[cfg(all(unix, feature = "bluez"))]
    #[tokio::test]
    async fn w9_08_device_lock_rejects_invalid_path_and_bounds_idle_entries() {
        let bus_name = "org.test.bluez.w9_08_bounds";
        let (_daemon, _server_conn, client_conn) = test_bus_pair(bus_name).await;
        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);

        // Invalid D-Bus path must fail before inserting into device_locks.
        let invalid = DiscoveredCooler {
            device_path: "not a valid dbus path".to_string(),
            name: "LCT21001".to_string(),
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            tx_char_path: None,
            rx_char_path: None,
            connected: false,
            model: LctDeviceModel::Lct21001,
        };
        assert!(matches!(
            client
                .connect_cooler_with_timeout(&invalid, Duration::from_millis(50))
                .await,
            Err(CoolerError::NotConnected)
        ));
        assert!(
            client
                .device_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "invalid device_path must not insert an entry into device_locks"
        );

        // Creating 100 transient idle device_locks must stay bounded (<= 64).
        for i in 0..100 {
            let _lock = client
                .device_lock(&format!("/org/bluez/hci0/dev_00_00_00_00_00_{i:02X}"))
                .unwrap();
        }
        assert!(
            client
                .device_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len()
                <= 64,
            "device_locks map must prune idle entries and stay bounded"
        );
    }

    #[cfg(all(unix, feature = "bluez"))]
    #[tokio::test]
    async fn r6_adapter_and_device_locks_fail_closed_at_capacity() {
        let bus_name = "org.test.bluez.r6_fail_closed";
        let (_daemon, _server_conn, client_conn) = test_bus_pair(bus_name).await;
        let client = BluezCoolerClient::with_bus_name(client_conn, bus_name);

        let mut held_adapters: Vec<_> = (0..16)
            .map(|i| client.adapter_lock(&format!("/org/bluez/hci{i}")).unwrap())
            .collect();
        let overflow_adapter = "/org/bluez/hci99";
        assert!(
            client.adapter_lock(overflow_adapter).is_none(),
            "adapter_lock must fail closed when all 16 slots are active"
        );
        assert!(
            Arc::ptr_eq(
                &client.adapter_lock("/org/bluez/hci0").unwrap(),
                &held_adapters[0]
            ),
            "existing active adapter_lock must remain mapped without split-brain"
        );
        assert_eq!(
            client
                .adapter_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            16
        );
        held_adapters.pop();
        assert!(
            client.adapter_lock(overflow_adapter).is_some(),
            "adapter_lock must admit a new adapter once an idle slot is pruned"
        );
        assert_eq!(
            client
                .adapter_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            16
        );

        let mut held_devices: Vec<_> = (0..64)
            .map(|i| {
                client
                    .device_lock(&format!("/org/bluez/hci0/dev_00_00_00_00_00_{i:02X}"))
                    .unwrap()
            })
            .collect();
        let overflow_device = "/org/bluez/hci0/dev_FF_FF_FF_FF_FF_FF";
        assert!(
            matches!(
                client.device_lock(overflow_device),
                Err(CoolerError::NotConnected)
            ),
            "device_lock must fail closed when all 64 slots are active"
        );
        assert!(
            Arc::ptr_eq(
                &client
                    .device_lock("/org/bluez/hci0/dev_00_00_00_00_00_00")
                    .unwrap(),
                &held_devices[0]
            ),
            "existing active device_lock must remain mapped without split-brain"
        );
        assert_eq!(
            client
                .device_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            64
        );
        held_devices.pop();
        assert!(
            client.device_lock(overflow_device).is_ok(),
            "device_lock must admit a new device once an idle slot is pruned"
        );
        assert_eq!(
            client
                .device_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            64
        );
    }

    #[test]
    fn detect_lct_model_rejects_arbitrary_substrings() {
        assert_eq!(detect_lct_model("LCT22002"), Some(LctDeviceModel::Lct22002));
        assert_eq!(
            detect_lct_model("CoolingSystem LCT22002"),
            Some(LctDeviceModel::Lct22002)
        );
        assert_eq!(
            detect_lct_model("CoolingSystem-LCT22002"),
            Some(LctDeviceModel::Lct22002)
        );
        assert_eq!(
            detect_lct_model("LCT21001-AB"),
            Some(LctDeviceModel::Lct21001)
        );
        assert_eq!(
            detect_lct_model("Aquaris-Pro"),
            Some(LctDeviceModel::Lct21001)
        );
        assert_eq!(
            detect_lct_model("CoolingSystem"),
            Some(LctDeviceModel::Lct21001)
        );
        assert_eq!(detect_lct_model("my-aquaris-watch"), None);
        assert_eq!(detect_lct_model("EvilCoolingSystemSpeaker"), None);
        assert_eq!(detect_lct_model("xLCT22002"), None);
        assert_eq!(detect_lct_model("foo-lct21001-bar"), None);
    }
}
