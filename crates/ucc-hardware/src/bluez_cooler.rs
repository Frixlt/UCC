// SPDX-License-Identifier: GPL-3.0-or-later
//! Production async BlueZ D-Bus GATT client for LCT21001/LCT22002 water coolers (`W1-10`).
//!
//! Uses `org.freedesktop.DBus.ObjectManager`, `org.bluez.Device1`, and `org.bluez.GattCharacteristic1`
//! over `zbus` (configurable bus name so both production `"org.bluez"` and isolated session-bus
//! fake BlueZ test stands run through the exact same client entry points).

#[cfg(feature = "bluez")]
use crate::cooler::{
    CoolerController, CoolerError, CoolerPacketEncoder, GATT_CACHE_PURGE_FAILURE_THRESHOLD,
    NORDIC_UART_CHAR_RX, NORDIC_UART_CHAR_TX,
};
#[cfg(feature = "bluez")]
use std::collections::HashMap;
#[cfg(feature = "bluez")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "bluez")]
use std::sync::{Arc, Mutex};
#[cfg(feature = "bluez")]
use std::time::{Duration, Instant};
#[cfg(feature = "bluez")]
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
#[cfg(feature = "bluez")]
use zbus::{Connection, Proxy};

#[cfg(feature = "bluez")]
const DEFAULT_GATT_RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(feature = "bluez")]
const BLUEZ_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(feature = "bluez")]
const GATT_POLL_INTERVAL: Duration = Duration::from_millis(25);
#[cfg(feature = "bluez")]
const GATT_POLL_MAX_INTERVAL: Duration = Duration::from_millis(250);
#[cfg(feature = "bluez")]
const RX_RESOLVE_GRACE_WINDOW: Duration = Duration::from_millis(250);
#[cfg(feature = "bluez")]
const BLUEZ_GATT_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(feature = "bluez")]
const STOP_NOTIFY_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(feature = "bluez")]
const MAX_DISCOVER_BACKOFF: Duration = Duration::from_secs(30);

/// Supported LCT liquid cooler hardware revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LctDeviceModel {
    Lct21001,
    Lct22002,
}

fn contains_ascii_ignore_case(haystack: &str, needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Maps a Bluetooth device advertised name to a supported [`LctDeviceModel`].
pub fn detect_lct_model(name: &str) -> Option<LctDeviceModel> {
    if contains_ascii_ignore_case(name, b"lct22002") {
        Some(LctDeviceModel::Lct22002)
    } else if contains_ascii_ignore_case(name, b"lct21001")
        || contains_ascii_ignore_case(name, b"coolingsystem")
        || contains_ascii_ignore_case(name, b"aquaris")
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

#[cfg(feature = "bluez")]
type ManagedObjectsMap = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

/// Production async BlueZ D-Bus GATT client (`org.bluez` by default).
#[cfg(feature = "bluez")]
#[derive(Clone)]
pub struct BluezCoolerClient {
    conn: Connection,
    bus_name: String,
    active_discoveries: Arc<Mutex<HashMap<String, usize>>>,
}

#[cfg(feature = "bluez")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordAdapterOutcome {
    /// This guard already holds a reference for the adapter.
    AlreadyHeldByGuard,
    /// Newly recorded on this guard while another guard on this client already had discovery active (`prev_count > 0`).
    AlreadyActiveOnClient,
    /// Newly recorded on this guard, transitioning this client's adapter refcount from `0 -> 1`.
    NewlyActivated,
}

#[cfg(feature = "bluez")]
struct DiscoveryGuard {
    client: BluezCoolerClient,
    active_discoveries: Arc<Mutex<HashMap<String, usize>>>,
    adapters: Vec<String>,
}

#[cfg(feature = "bluez")]
impl DiscoveryGuard {
    fn new(
        client: BluezCoolerClient,
        active_discoveries: Arc<Mutex<HashMap<String, usize>>>,
    ) -> Self {
        Self {
            client,
            active_discoveries,
            adapters: Vec::new(),
        }
    }

    fn record_adapter(&mut self, path: String) -> RecordAdapterOutcome {
        if self.adapters.contains(&path) {
            return RecordAdapterOutcome::AlreadyHeldByGuard;
        }
        let mut counts = self
            .active_discoveries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let count = counts.entry(path.clone()).or_insert(0);
        let already_active = *count > 0;
        *count = count.saturating_add(1);
        self.adapters.push(path);
        if already_active {
            RecordAdapterOutcome::AlreadyActiveOnClient
        } else {
            RecordAdapterOutcome::NewlyActivated
        }
    }

    fn unrecord_adapter(&mut self, path: &str) {
        if let Some(idx) = self.adapters.iter().position(|p| p == path) {
            self.adapters.swap_remove(idx);
            let mut counts = self
                .active_discoveries
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(count) = counts.get_mut(path) {
                if *count <= 1 {
                    counts.remove(path);
                } else {
                    *count -= 1;
                }
            }
        }
    }

    #[cfg(all(test, unix))]
    fn record_adapters(&mut self, paths: Vec<String>) {
        for path in paths {
            self.record_adapter(path);
        }
    }

    fn is_active(&self) -> bool {
        !self.adapters.is_empty()
    }

    fn take_adapters_to_stop(&mut self) -> Vec<String> {
        if self.adapters.is_empty() {
            return Vec::new();
        }
        let adapters = std::mem::take(&mut self.adapters);
        let mut counts = self
            .active_discoveries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut to_stop = Vec::new();
        for path in adapters {
            if let Some(count) = counts.get_mut(&path) {
                if *count <= 1 {
                    counts.remove(&path);
                    to_stop.push(path);
                } else {
                    *count -= 1;
                }
            }
        }
        to_stop
    }
}

#[cfg(feature = "bluez")]
impl Drop for DiscoveryGuard {
    fn drop(&mut self) {
        let to_stop = self.take_adapters_to_stop();
        if to_stop.is_empty() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let client = self.client.clone();
            handle.spawn(async move {
                let still_inactive: Vec<String> = {
                    let counts = client
                        .active_discoveries
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    to_stop
                        .into_iter()
                        .filter(|path| counts.get(path).copied().unwrap_or(0) == 0)
                        .collect()
                };
                if !still_inactive.is_empty() {
                    client.stop_discovery_on_adapters(&still_inactive).await;
                }
            });
        }
    }
}

/// Cancellation-safe cleanup guard for `connect_cooler_with_timeout`.
///
/// Ensures that if the connect future is dropped after `Device1.Connect` (and optionally
/// `GattCharacteristic1.StartNotify`) succeeds, a bounded cleanup task stops notifications
/// and disconnects the single-connection LCT cooler.
#[cfg(feature = "bluez")]
struct ConnectCleanupGuard {
    dev_proxy: Option<Proxy<'static>>,
    rx_proxy: Option<Proxy<'static>>,
    armed: bool,
}

#[cfg(feature = "bluez")]
impl ConnectCleanupGuard {
    fn new(dev_proxy: Proxy<'static>) -> Self {
        Self {
            dev_proxy: Some(dev_proxy),
            rx_proxy: None,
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
        self.armed = false;
        self.rx_proxy = None;
        self.dev_proxy = None;
    }
}

#[cfg(feature = "bluez")]
impl Drop for ConnectCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(dev_proxy) = self.dev_proxy.take() else {
            return;
        };
        let rx_proxy = self.rx_proxy.take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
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
        }
    }
}

/// Cancellation-safe guard for stopping BlueZ discovery across multiple adapters.
#[cfg(feature = "bluez")]
struct PendingStopGuard {
    client: BluezCoolerClient,
    remaining: Vec<String>,
}

#[cfg(feature = "bluez")]
impl Drop for PendingStopGuard {
    fn drop(&mut self) {
        if self.remaining.is_empty() {
            return;
        }
        let remaining = std::mem::take(&mut self.remaining);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let client = self.client.clone();
            handle.spawn(async move {
                let still_inactive: Vec<String> = {
                    let counts = client
                        .active_discoveries
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    remaining
                        .into_iter()
                        .filter(|path| counts.get(path).copied().unwrap_or(0) == 0)
                        .collect()
                };
                if !still_inactive.is_empty() {
                    client.stop_discovery_on_adapters(&still_inactive).await;
                }
            });
        }
    }
}

#[cfg(feature = "bluez")]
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
            active_discoveries: Arc::new(Mutex::new(HashMap::new())),
        }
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
    /// up to [`DEFAULT_GATT_RESOLVE_TIMEOUT`] when BlueZ exposes GATT services post-connect (`W1-10`).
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
        if gatt_timeout.is_zero() {
            return Err(CoolerError::NotConnected);
        }

        let dev_proxy = self
            .build_uncached_proxy(
                &cooler.device_path,
                "org.bluez.Device1",
                BLUEZ_CONNECT_TIMEOUT,
            )
            .await?;

        let mut cleanup_guard = ConnectCleanupGuard::new(dev_proxy.clone());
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

        cleanup_guard.disarm();
        Ok(BluezGattSession {
            dev_proxy,
            tx_proxy,
            rx_proxy: rx_proxy_opt,
            disconnected: AtomicBool::new(false),
        })
    }

    async fn start_discovery_on_adapters(
        &self,
        adapter_paths: &[String],
        mut guard: Option<&mut DiscoveryGuard>,
    ) -> Vec<String> {
        let mut started = Vec::new();
        for path in adapter_paths {
            // Arm the discovery guard BEFORE awaiting StartDiscovery so cancellation or
            // timeout after BlueZ begins scanning still issues StopDiscovery on cleanup.
            let newly_recorded = if let Some(g) = guard.as_deref_mut() {
                match g.record_adapter(path.clone()) {
                    RecordAdapterOutcome::AlreadyHeldByGuard
                    | RecordAdapterOutcome::AlreadyActiveOnClient => {
                        // This client already owns an active discovery session on `path`
                        // (`prev_count > 0`): skip duplicate StartDiscovery so BlueZ does not
                        // return `InProgress` and drop this guard's refcount (`W1-25`).
                        started.push(path.clone());
                        continue;
                    }
                    RecordAdapterOutcome::NewlyActivated => true,
                }
            } else {
                false
            };
            match tokio::time::timeout(
                BLUEZ_GATT_TIMEOUT,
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
                    started.push(path.clone());
                }
                Ok(Err(err)) if err.to_string().contains("InProgress") => {
                    if newly_recorded {
                        if let Some(g) = guard.as_deref_mut() {
                            g.unrecord_adapter(path);
                        }
                    }
                    started.push(path.clone());
                }
                Ok(Err(_)) => {
                    if newly_recorded {
                        if let Some(g) = guard.as_deref_mut() {
                            g.unrecord_adapter(path);
                        }
                    }
                }
                Err(_) => {
                    // Timeout: BlueZ may have started scanning; keep adapter armed in guard.
                }
            }
        }
        started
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

    /// Best-effort stops BlueZ LE/adapter discovery on all `org.bluez.Adapter1` objects.
    pub async fn stop_discovery(&self) {
        let Ok(objects) = self.get_managed_objects().await else {
            return;
        };
        let adapter_paths = Self::extract_adapter_paths(&objects);
        self.stop_discovery_on_adapters(&adapter_paths).await;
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
        let mut discovery_guard =
            DiscoveryGuard::new(self.clone(), Arc::clone(&self.active_discoveries));
        let mut session_cleanup: Option<ConnectCleanupGuard> = None;
        let mut result = Err(CoolerError::NotConnected);

        for attempt in 0..attempts {
            let mut matched = false;
            let mut adapters = Vec::new();
            if let Ok((coolers, discovered_adapters)) = self.discover_coolers_and_adapters().await {
                adapters = discovered_adapters;
                if let Some(chosen) = select_cooler(&coolers, saved).cloned() {
                    matched = true;
                    match self.connect_cooler(&chosen).await {
                        Ok(session) => {
                            let mut guard = ConnectCleanupGuard::new(session.dev_proxy.clone());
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
            remaining: discovery_guard.take_adapters_to_stop(),
        };
        while let Some(path) = pending_stops.remaining.last().cloned() {
            let still_inactive = {
                let counts = self
                    .active_discoveries
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                counts.get(&path).copied().unwrap_or(0) == 0
            };
            if still_inactive {
                self.stop_discovery_on_adapters(&[path]).await;
            }
            pending_stops.remaining.pop();
        }
        if let Some(mut guard) = session_cleanup {
            guard.disarm();
        }
        result
    }
}

/// Active BlueZ GATT NUS session connected to a single cooler device.
#[cfg(feature = "bluez")]
#[derive(Debug)]
pub struct BluezGattSession {
    dev_proxy: Proxy<'static>,
    tx_proxy: Proxy<'static>,
    rx_proxy: Option<Proxy<'static>>,
    disconnected: AtomicBool,
}

#[cfg(feature = "bluez")]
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
        let Some(queued) = controller.peek_ready_at(now) else {
            return Ok(0);
        };
        if self.disconnected.load(Ordering::Acquire) {
            return Err(CoolerError::NotConnected);
        }
        let pkt = queued.command.encode()?;
        // Record write attempt before awaiting D-Bus so cancelling/dropping this future
        // mid-flight still enforces `BLE_WRITE_GAP >= 80ms` on the next flush (`W1-12`).
        controller.record_write_attempt_at(now);
        match self.write_packet(pkt).await {
            Ok(()) => {
                let completed_at = crate::traits::RealClock::monotonic_now().max(now);
                controller.commit_sent_command_at(queued, completed_at);
                Ok(1)
            }
            Err(err) => {
                let failed_at = crate::traits::RealClock::monotonic_now().max(now);
                controller.record_write_attempt_at(failed_at);
                Err(err)
            }
        }
    }

    pub async fn disconnect(&self) -> Result<(), CoolerError> {
        if self.disconnected.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        // Arm a disconnect cleanup guard before awaiting StopNotify so that if the
        // caller cancels disconnect() mid-teardown, Device1.Disconnect is still issued.
        let mut cleanup_guard = ConnectCleanupGuard::new(self.dev_proxy.clone());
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
            disconnected: AtomicBool::new(false),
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

        // Even if a newer session reconnects the same BlueZ device path, this stale handle
        // must still report disconnected and reject writes.
        connected.store(true, Ordering::SeqCst);
        assert!(!session.is_connected().await);
        let pkt = CoolerPacketEncoder::fan_speed(50).unwrap();
        assert_eq!(
            session.write_packet(pkt).await,
            Err(CoolerError::NotConnected)
        );
        assert_eq!(write_calls.load(Ordering::SeqCst), 0);

        // Repeat disconnect is an atomic no-op and does not kill the new connection.
        session.disconnect().await.unwrap();
        assert_eq!(disconnect_calls.load(Ordering::SeqCst), 1);
        assert_eq!(stop_notify_calls.load(Ordering::SeqCst), 1);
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

        // First verify direct refcount bookkeeping via record_adapters.
        {
            let mut g_a =
                DiscoveryGuard::new(client.clone(), Arc::clone(&client.active_discoveries));
            let mut g_b =
                DiscoveryGuard::new(client.clone(), Arc::clone(&client.active_discoveries));
            g_a.record_adapters(adapters.clone());
            // Recording the same adapter twice on the same guard must not double-increment.
            g_a.record_adapters(adapters.clone());
            g_b.record_adapters(adapters.clone());
            drop(g_a);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 0);
            drop(g_b);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            while stop_discovery_calls.load(Ordering::SeqCst) == 0
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 1);
        }

        // Now verify concurrent start_discovery_on_adapters (`W1-25`): the second guard sees
        // `prev_count > 0`, skips duplicate StartDiscovery (avoiding InProgress), and keeps its
        // refcount so dropping the first guard does not prematurely stop discovery.
        let mut guard1 =
            DiscoveryGuard::new(client.clone(), Arc::clone(&client.active_discoveries));
        let mut guard2 =
            DiscoveryGuard::new(client.clone(), Arc::clone(&client.active_discoveries));

        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard1))
                .await,
            adapters
        );
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(discovering.load(Ordering::SeqCst));

        // Re-starting on the same guard or on a second guard must not issue another StartDiscovery.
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
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 1);
        assert!(discovering.load(Ordering::SeqCst));

        // Dropping the last active guard transitions refcount 1 -> 0 and issues StopDiscovery once.
        drop(guard2);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while stop_discovery_calls.load(Ordering::SeqCst) < 2
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 2);
        assert!(!discovering.load(Ordering::SeqCst));

        // External InProgress (when this client had prev_count == 0) must still unrecord so
        // dropping the guard does not stop an external client's discovery session.
        discovering.store(true, Ordering::SeqCst);
        let mut guard3 =
            DiscoveryGuard::new(client.clone(), Arc::clone(&client.active_discoveries));
        assert_eq!(
            client
                .start_discovery_on_adapters(&adapters, Some(&mut guard3))
                .await,
            adapters
        );
        assert_eq!(start_discovery_calls.load(Ordering::SeqCst), 2);
        drop(guard3);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(stop_discovery_calls.load(Ordering::SeqCst), 2);
        assert!(discovering.load(Ordering::SeqCst));
    }
}
