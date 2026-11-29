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

/// Maps a Bluetooth device advertised name to a supported [`LctDeviceModel`].
pub fn detect_lct_model(name: &str) -> Option<LctDeviceModel> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("lct22002") {
        Some(LctDeviceModel::Lct22002)
    } else if lower.contains("lct21001")
        || lower.contains("coolingsystem")
        || lower.contains("aquaris")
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

    fn extract_gatt_chars(objects: &ManagedObjectsMap) -> Vec<(&str, &str)> {
        let mut chars = Vec::new();
        for (path, ifaces) in objects {
            if let Some(ch_props) = ifaces.get("org.bluez.GattCharacteristic1") {
                if let Some(uuid) = ch_props
                    .get("UUID")
                    .and_then(|v| v.downcast_ref::<&str>().ok())
                {
                    chars.push((path.as_str(), uuid));
                }
            }
        }
        chars
    }

    async fn resolve_gatt_for_device(
        &self,
        device_path: &str,
    ) -> Result<(Option<String>, Option<String>), CoolerError> {
        let objects = self.get_managed_objects().await?;
        let mut tx = None;
        let mut rx = None;
        for (path, ifaces) in &objects {
            let cp = path.as_str();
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
        Ok((tx, rx))
    }

    /// Enumerates BlueZ managed objects and returns discovered LCT water coolers.
    ///
    /// Handles missing/late adapters gracefully (returning an empty list rather than crashing).
    pub async fn discover_coolers(&self) -> Result<Vec<DiscoveredCooler>, CoolerError> {
        let objects = self.get_managed_objects().await?;
        let chars_by_prefix = Self::extract_gatt_chars(&objects);

        let mut coolers = Vec::new();
        for (path, ifaces) in &objects {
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

            let dev_path = path.as_str();
            let tx_char_path = chars_by_prefix
                .iter()
                .find(|(cp, uuid)| {
                    cp.strip_prefix(dev_path)
                        .is_some_and(|rest| rest.starts_with('/'))
                        && uuid.eq_ignore_ascii_case(NORDIC_UART_CHAR_TX)
                })
                .map(|(cp, _)| (*cp).to_string());
            let rx_char_path = chars_by_prefix
                .iter()
                .find(|(cp, uuid)| {
                    cp.strip_prefix(dev_path)
                        .is_some_and(|rest| rest.starts_with('/'))
                        && uuid.eq_ignore_ascii_case(NORDIC_UART_CHAR_RX)
                })
                .map(|(cp, _)| (*cp).to_string());

            coolers.push(DiscoveredCooler {
                device_path: dev_path.to_string(),
                address,
                name: name.to_string(),
                model,
                tx_char_path,
                rx_char_path,
                connected,
            });
        }

        coolers.sort_by(|a, b| a.device_path.cmp(&b.device_path));
        Ok(coolers)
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
                return Err(CoolerError::NotConnected);
            }
            Ok(Err(_)) => return Err(CoolerError::NotConnected),
        }

        let deadline = tokio::time::Instant::now() + gatt_timeout;
        let (mut tx_opt, mut rx_opt) = (cooler.tx_char_path.clone(), cooler.rx_char_path.clone());
        while tx_opt.is_none() || rx_opt.is_none() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, self.resolve_gatt_for_device(&cooler.device_path))
                .await
            {
                Ok(Ok((tx, rx))) => {
                    tx_opt = tx_opt.or(tx);
                    rx_opt = rx_opt.or(rx);
                    if tx_opt.is_some() && rx_opt.is_some() {
                        break;
                    }
                }
                _ => break,
            }
            let remaining_sleep = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining_sleep.is_zero() {
                break;
            }
            tokio::time::sleep(GATT_POLL_INTERVAL.min(remaining_sleep)).await;
        }

        let Some(tx_path) = tx_opt else {
            let _ = tokio::time::timeout(
                STOP_NOTIFY_TIMEOUT,
                dev_proxy.call_method("Disconnect", &()),
            )
            .await;
            return Err(CoolerError::NotConnected);
        };

        let mut rx_proxy_opt = None;
        if let Some(ref rx_path) = rx_opt {
            let remaining_rx = deadline.saturating_duration_since(tokio::time::Instant::now());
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
                return Err(CoolerError::NotConnected);
            };
            let remaining_notify = deadline.saturating_duration_since(tokio::time::Instant::now());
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
                return Err(CoolerError::NotConnected);
            }
            rx_proxy_opt = Some(rx_proxy);
        }

        let remaining_tx = deadline.saturating_duration_since(tokio::time::Instant::now());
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
                }
                let _ = tokio::time::timeout(
                    STOP_NOTIFY_TIMEOUT,
                    dev_proxy.call_method("Disconnect", &()),
                )
                .await;
                return Err(CoolerError::NotConnected);
            }
        };

        Ok(BluezGattSession {
            dev_proxy,
            tx_proxy,
            rx_proxy: rx_proxy_opt,
            disconnected: AtomicBool::new(false),
        })
    }

    /// Starts BlueZ LE/adapter discovery on any available `org.bluez.Adapter1` objects (`ISSUE-36`).
    pub async fn start_discovery(&self) -> Result<(), CoolerError> {
        let objects = self.get_managed_objects().await?;
        let mut started_any = false;
        for (path, ifaces) in &objects {
            if !ifaces.contains_key("org.bluez.Adapter1") {
                continue;
            }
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
                Ok(Ok(_)) => started_any = true,
                Ok(Err(err)) if err.to_string().contains("InProgress") => {
                    started_any = true;
                }
                _ => {}
            }
        }
        if started_any {
            Ok(())
        } else {
            Err(CoolerError::NotConnected)
        }
    }

    /// Best-effort stops BlueZ LE/adapter discovery on all `org.bluez.Adapter1` objects.
    pub async fn stop_discovery(&self) {
        let Ok(objects) = self.get_managed_objects().await else {
            return;
        };
        for (path, ifaces) in &objects {
            if !ifaces.contains_key("org.bluez.Adapter1") {
                continue;
            }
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

    async fn purge_device_cache(&self, device_path: &str) -> bool {
        let Some((adapter_path, _)) = device_path.rsplit_once('/') else {
            return false;
        };
        if adapter_path.is_empty() {
            return false;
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
        self.start_discovery().await.is_ok()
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
        struct DiscoveryGuard {
            client: BluezCoolerClient,
            active: bool,
        }

        impl Drop for DiscoveryGuard {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let client = self.client.clone();
                    handle.spawn(async move {
                        client.stop_discovery().await;
                    });
                }
            }
        }

        let attempts = max_attempts.max(1);
        let mut consecutive_failures = 0u32;
        let mut discovery_guard = DiscoveryGuard {
            client: self.clone(),
            active: false,
        };
        let mut result = Err(CoolerError::NotConnected);

        for attempt in 0..attempts {
            let mut matched = false;
            if let Ok(coolers) = self.discover_coolers().await {
                if let Some(chosen) = select_cooler(&coolers, saved).cloned() {
                    matched = true;
                    match self.connect_cooler(&chosen).await {
                        Ok(session) => {
                            result = Ok((chosen, session));
                            break;
                        }
                        Err(_) => {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            if consecutive_failures >= GATT_CACHE_PURGE_FAILURE_THRESHOLD
                                && attempt + 1 < attempts
                            {
                                discovery_guard.active |=
                                    self.purge_device_cache(&chosen.device_path).await;
                                consecutive_failures = 0;
                            }
                        }
                    }
                }
            }
            if !matched
                && !discovery_guard.active
                && attempt + 1 < attempts
                && self.start_discovery().await.is_ok()
            {
                discovery_guard.active = true;
            }
            if attempt + 1 < attempts {
                let shift = (attempt as u32).min(5);
                let delay = backoff
                    .saturating_mul(1u32 << shift)
                    .min(MAX_DISCOVER_BACKOFF);
                tokio::time::sleep(delay).await;
            }
        }

        if discovery_guard.active {
            self.stop_discovery().await;
            discovery_guard.active = false;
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

    /// Flushes ready commands from [`CoolerController`] over this BlueZ session while preserving
    /// the 80ms gap (measured after each BLE write completes) and keeping any failed packet queued
    /// for retry (`W1-05`).
    pub async fn flush_controller(
        &self,
        controller: &mut CoolerController,
        now: Instant,
    ) -> Result<usize, CoolerError> {
        let mut check_now = now;
        let Some(mut queued) = controller.peek_ready_at(check_now) else {
            return Ok(0);
        };
        if !self.is_connected().await {
            return Err(CoolerError::NotConnected);
        }
        let mut sent = 0usize;
        loop {
            let pkt = queued.command.encode()?;
            match self.write_packet(pkt).await {
                Ok(()) => {
                    let completed_at = Instant::now().max(check_now);
                    controller.commit_sent_command_at(queued, completed_at);
                    check_now = completed_at;
                    sent += 1;
                }
                Err(err) => {
                    let failed_at = Instant::now().max(check_now);
                    controller.record_write_attempt_at(failed_at);
                    return Err(err);
                }
            }
            match controller.peek_ready_at(check_now) {
                Some(next) => queued = next,
                None => break,
            }
        }
        Ok(sent)
    }

    pub async fn disconnect(&self) -> Result<(), CoolerError> {
        if self.disconnected.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(ref rx_proxy) = self.rx_proxy {
            let _ =
                tokio::time::timeout(STOP_NOTIFY_TIMEOUT, rx_proxy.call_method("StopNotify", &()))
                    .await;
        }
        tokio::time::timeout(
            BLUEZ_GATT_TIMEOUT,
            self.dev_proxy.call_method("Disconnect", &()),
        )
        .await
        .map_err(|_| CoolerError::NotConnected)?
        .map_err(|_| CoolerError::NotConnected)?;
        self.disconnected.store(true, Ordering::Release);
        Ok(())
    }
}

#[cfg(feature = "bluez")]
impl Drop for BluezGattSession {
    fn drop(&mut self) {
        if self.disconnected.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let dev_proxy = self.dev_proxy.clone();
            let rx_proxy = self.rx_proxy.clone();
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
