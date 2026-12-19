// SPDX-License-Identifier: GPL-3.0-or-later
//! Polkit authorization for UCC D-Bus methods.
//!
//! Provides asynchronous Polkit authority verification via `org.freedesktop.PolicyKit1.Authority`
//! and caller identification via `org.freedesktop.DBus`.

use crate::clock::{MonotonicClock, RealDbusClock};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use zbus::fdo::DBusProxy;
use zbus::zvariant::Value;

pub const ACTION_READ: &str = "com.uniwill.uccd.read";
pub const ACTION_CONTROL: &str = "com.uniwill.uccd.control";
pub const ACTION_MANAGE_HARDWARE: &str = "com.uniwill.uccd.manage-hardware";

pub const LEGACY_ACTION_READ: &str = "de.uniwill.uccd.read";
pub const LEGACY_ACTION_CONTROL: &str = "de.uniwill.uccd.control";
pub const LEGACY_ACTION_MANAGE_HARDWARE: &str = "de.uniwill.uccd.manage-hardware";

/// Authorization levels for UCC D-Bus methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthAction {
    /// Read-only queries (hardware status, telemetry, profiles read).
    Read,
    /// Standard control actions (switching profiles, keyboard LED, temporary modes, fan curves).
    Control,
    /// Dangerous/privileged operations (charging thresholds, manual pump voltage, TDP modification).
    ManageHardware,
}

impl AuthAction {
    /// Canonical action ID (`com.uniwill.uccd.*`).
    pub fn action_id(&self) -> &'static str {
        match self {
            Self::Read => ACTION_READ,
            Self::Control => ACTION_CONTROL,
            Self::ManageHardware => ACTION_MANAGE_HARDWARE,
        }
    }

    /// Legacy action ID (`de.uniwill.uccd.*`).
    pub fn legacy_action_id(&self) -> &'static str {
        match self {
            Self::Read => LEGACY_ACTION_READ,
            Self::Control => LEGACY_ACTION_CONTROL,
            Self::ManageHardware => LEGACY_ACTION_MANAGE_HARDWARE,
        }
    }
}

#[zbus::proxy(
    default_service = "org.freedesktop.PolicyKit1",
    default_path = "/org/freedesktop/PolicyKit1/Authority",
    interface = "org.freedesktop.PolicyKit1.Authority"
)]
pub trait PolicyKitAuthority {
    fn check_authorization(
        &self,
        subject: &(&str, HashMap<&str, Value<'_>>),
        action_id: &str,
        details: &HashMap<&str, &str>,
        flags: u32,
        cancellation_id: &str,
    ) -> zbus::Result<(bool, bool, HashMap<String, String>)>;

    fn cancel_check_authorization(&self, cancellation_id: &str) -> zbus::Result<()>;
}

static POLKIT_CANCEL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_cancellation_id() -> String {
    format!(
        "uccd-{}-{}",
        std::process::id(),
        POLKIT_CANCEL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// Abstract authorizer trait for UCC D-Bus calls.
pub trait Authorizer: Send + Sync + 'static {
    fn check_auth<'a>(
        &'a self,
        conn: &'a zbus::Connection,
        sender: Option<&'a str>,
        action: AuthAction,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
}

/// Production Polkit authorizer using D-Bus and Polkit Authority.
#[derive(Debug, Default, Clone, Copy)]
pub struct PolkitAuthorizer;

const MAX_CONCURRENT_READ_POLKIT: usize = 32;
const MAX_PER_SENDER_READ_AUTH: usize = 8;
const MAX_PER_SENDER_READ_QUEUED: usize = 64;
pub const MAX_PER_UID_READ_AUTH: usize = 16;
const MAX_PER_UID_READ_QUEUED: usize = 128;
const MAX_TRACKED_AUTH_SENDERS: usize = 1024;
const PER_SENDER_READ_WAIT_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_PER_SENDER_INTERACTIVE_AUTH: usize = 2;
const UNIX_USER_LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_CONCURRENT_UNIX_USER_LOOKUPS: usize = 32;
const UNIX_USER_CACHE_TTL: Duration = Duration::from_secs(15);
const MAX_CACHED_PROXY_CONNS: usize = 32;

fn unix_user_lookup_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(MAX_CONCURRENT_UNIX_USER_LOOKUPS))
}

fn same_connection(a: &zbus::Connection, b: &zbus::Connection) -> bool {
    a.server_guid() == b.server_guid() && a.unique_name() == b.unique_name()
}

pub(crate) fn invalidate_dbus_proxy(conn: &zbus::Connection) {
    if conn.unique_name().is_none() {
        return;
    }
    let mut cache = dbus_proxy_cache()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    cache.retain(|proxy| !same_connection(proxy.inner().connection(), conn));
}

fn invalidate_polkit_proxy(conn: &zbus::Connection) {
    if conn.unique_name().is_none() {
        return;
    }
    let mut cache = polkit_proxy_cache()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    cache.retain(|proxy| !same_connection(proxy.inner().connection(), conn));
}

fn dbus_proxy_cache() -> &'static RwLock<Vec<DBusProxy<'static>>> {
    static CACHE: OnceLock<RwLock<Vec<DBusProxy<'static>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(Vec::new()))
}

fn polkit_proxy_cache() -> &'static RwLock<Vec<PolicyKitAuthorityProxy<'static>>> {
    static CACHE: OnceLock<RwLock<Vec<PolicyKitAuthorityProxy<'static>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(Vec::new()))
}

type UnixUserCacheMap = HashMap<String, HashMap<String, (u32, Instant)>>;

fn unix_user_cache() -> &'static RwLock<UnixUserCacheMap> {
    static CACHE: OnceLock<RwLock<UnixUserCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn cached_unix_user(server_guid: &str, sender: &str, clock: &dyn MonotonicClock) -> Option<u32> {
    if !sender.starts_with(':') {
        return None;
    }
    let now = clock.now();
    let cache = unix_user_cache().read().unwrap_or_else(|e| e.into_inner());
    let (uid, cached_at) = cache.get(server_guid)?.get(sender)?;
    if now
        .checked_duration_since(*cached_at)
        .is_some_and(|d| d < UNIX_USER_CACHE_TTL)
    {
        Some(*uid)
    } else {
        None
    }
}

fn store_cached_unix_user(server_guid: &str, sender: &str, uid: u32, clock: &dyn MonotonicClock) {
    if !sender.starts_with(':') {
        return;
    }
    let now = clock.now();
    let mut cache = unix_user_cache().write().unwrap_or_else(|e| e.into_inner());
    let total_entries: usize = cache.values().map(HashMap::len).sum();
    let already_present = cache
        .get(server_guid)
        .is_some_and(|m| m.contains_key(sender));
    if total_entries >= MAX_TRACKED_AUTH_SENDERS && !already_present {
        cache.retain(|_, inner| {
            inner.retain(|_, (_, ts)| {
                now.checked_duration_since(*ts)
                    .is_some_and(|d| d < UNIX_USER_CACHE_TTL)
            });
            !inner.is_empty()
        });
        let remaining: usize = cache.values().map(HashMap::len).sum();
        if remaining >= MAX_TRACKED_AUTH_SENDERS {
            // Evict the oldest entry instead of wiping the entire cache.
            let oldest = cache
                .iter()
                .flat_map(|(guid, inner)| {
                    inner
                        .iter()
                        .map(move |(s, (_, ts))| (guid.clone(), s.clone(), *ts))
                })
                .min_by_key(|(_, _, ts)| *ts);
            if let Some((guid, old_sender, _)) = oldest {
                if let Some(inner) = cache.get_mut(&guid) {
                    inner.remove(&old_sender);
                    if inner.is_empty() {
                        cache.remove(&guid);
                    }
                }
            }
        }
    }
    if let Some(inner) = cache.get_mut(server_guid) {
        if let Some(slot) = inner.get_mut(sender) {
            *slot = (uid, now);
        } else {
            inner.insert(sender.to_string(), (uid, now));
        }
    } else {
        let mut inner = HashMap::new();
        inner.insert(sender.to_string(), (uid, now));
        cache.insert(server_guid.to_string(), inner);
    }
}

async fn lookup_unix_user_with_deadline(
    conn: &zbus::Connection,
    sender: &str,
    deadline: Option<Instant>,
    clock: &dyn MonotonicClock,
) -> Option<u32> {
    let bus_name = match zbus::names::BusName::try_from(sender) {
        Ok(name) => name,
        Err(e) => {
            let truncated: String = sender.chars().take(64).collect();
            tracing::warn!("Invalid bus name {:?}: {e}", truncated);
            return None;
        }
    };

    let server_guid = conn.server_guid().as_str();
    if let Some(cached_uid) = cached_unix_user(server_guid, sender, clock) {
        return Some(cached_uid);
    }

    let permit_timeout = match deadline {
        Some(dl) => {
            let rem = dl.saturating_duration_since(clock.now());
            if rem.is_zero() {
                return None;
            }
            PER_SENDER_READ_WAIT_TIMEOUT.min(rem)
        }
        None => PER_SENDER_READ_WAIT_TIMEOUT,
    };
    let Ok(Ok(_lookup_permit)) =
        tokio::time::timeout(permit_timeout, unix_user_lookup_semaphore().acquire()).await
    else {
        tracing::warn!(
            "Rejecting Unix UID lookup for sender '{sender}': concurrent GetConnectionUnixUser limit exceeded"
        );
        return None;
    };

    if let Some(cached_uid) = cached_unix_user(server_guid, sender, clock) {
        return Some(cached_uid);
    }

    let proxy_timeout = match deadline {
        Some(dl) => {
            let rem = dl.saturating_duration_since(clock.now());
            if rem.is_zero() {
                return None;
            }
            UNIX_USER_LOOKUP_TIMEOUT.min(rem)
        }
        None => UNIX_USER_LOOKUP_TIMEOUT,
    };
    let dbus_proxy = match tokio::time::timeout(proxy_timeout, get_or_create_dbus_proxy(conn)).await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            tracing::warn!("Failed to connect to D-Bus daemon for Unix UID lookup: {e}");
            return None;
        }
        Err(_) => {
            if proxy_timeout >= UNIX_USER_LOOKUP_TIMEOUT {
                invalidate_dbus_proxy(conn);
            }
            tracing::warn!(
                "Timed out connecting to D-Bus daemon for Unix UID lookup after {:?}",
                proxy_timeout
            );
            return None;
        }
    };

    let lookup_timeout = match deadline {
        Some(dl) => {
            let rem = dl.saturating_duration_since(clock.now());
            if rem.is_zero() {
                return None;
            }
            UNIX_USER_LOOKUP_TIMEOUT.min(rem)
        }
        None => UNIX_USER_LOOKUP_TIMEOUT,
    };
    let uid = match tokio::time::timeout(
        lookup_timeout,
        dbus_proxy.get_connection_unix_user(bus_name),
    )
    .await
    {
        Ok(Ok(u)) => u,
        Ok(Err(e)) => {
            if matches!(e, zbus::fdo::Error::ZBus(ref ze) if !matches!(ze, zbus::Error::MethodError(..)))
            {
                invalidate_dbus_proxy(conn);
            }
            tracing::warn!("Failed to query Unix UID for sender '{sender}': {e}");
            return None;
        }
        Err(_) => {
            if lookup_timeout >= UNIX_USER_LOOKUP_TIMEOUT {
                invalidate_dbus_proxy(conn);
            }
            tracing::warn!(
                "Timed out querying Unix UID for sender '{sender}' after {:?}",
                lookup_timeout
            );
            return None;
        }
    };
    store_cached_unix_user(server_guid, sender, uid, clock);
    Some(uid)
}

/// Resolves a D-Bus sender's Unix UID using the shared `unix_user_cache` first, falling back
/// to a semaphore-bounded `GetConnectionUnixUser` RPC (capped by `UNIX_USER_LOOKUP_TIMEOUT` and
/// any remaining `deadline`) and populating the cache on success.
pub(crate) async fn resolve_and_cache_unix_user(
    conn: &zbus::Connection,
    sender: &str,
    deadline: Option<Instant>,
    clock: &dyn MonotonicClock,
) -> Option<u32> {
    lookup_unix_user_with_deadline(conn, sender, deadline, clock).await
}

pub(crate) async fn get_or_create_dbus_proxy(
    conn: &zbus::Connection,
) -> zbus::Result<DBusProxy<'static>> {
    let cacheable = conn.unique_name().is_some();
    if cacheable {
        let cache = dbus_proxy_cache().read().unwrap_or_else(|e| e.into_inner());
        if let Some(proxy) = cache
            .iter()
            .find(|proxy| same_connection(proxy.inner().connection(), conn))
        {
            return Ok(proxy.clone());
        }
    }
    let proxy = DBusProxy::builder(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    if cacheable {
        let mut cache = dbus_proxy_cache()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = cache
            .iter_mut()
            .find(|existing| same_connection(existing.inner().connection(), conn))
        {
            *slot = proxy.clone();
        } else {
            if cache.len() >= MAX_CACHED_PROXY_CONNS {
                cache.remove(0);
            }
            cache.push(proxy.clone());
        }
    }
    Ok(proxy)
}

async fn get_or_create_polkit_proxy(
    conn: &zbus::Connection,
) -> zbus::Result<PolicyKitAuthorityProxy<'static>> {
    let cacheable = conn.unique_name().is_some();
    if cacheable {
        let cache = polkit_proxy_cache()
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(proxy) = cache
            .iter()
            .find(|proxy| same_connection(proxy.inner().connection(), conn))
        {
            return Ok(proxy.clone());
        }
    }
    let proxy = PolicyKitAuthorityProxy::builder(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    if cacheable {
        let mut cache = polkit_proxy_cache()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = cache
            .iter_mut()
            .find(|existing| same_connection(existing.inner().connection(), conn))
        {
            *slot = proxy.clone();
        } else {
            if cache.len() >= MAX_CACHED_PROXY_CONNS {
                cache.remove(0);
            }
            cache.push(proxy.clone());
        }
    }
    Ok(proxy)
}

fn control_polkit_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(4))
}

fn manage_hardware_polkit_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(4))
}

fn read_polkit_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(MAX_CONCURRENT_READ_POLKIT))
}

#[derive(Debug, Default)]
struct SenderAuthCounts {
    uid_read_sem: Option<Arc<Semaphore>>,
    uid_read_queued: usize,
    control: usize,
    manage_hardware: usize,
}

impl SenderAuthCounts {
    fn uid_read_semaphore(&mut self) -> Arc<Semaphore> {
        Arc::clone(
            self.uid_read_sem
                .get_or_insert_with(|| Arc::new(Semaphore::new(MAX_PER_UID_READ_AUTH))),
        )
    }
}

impl SenderAuthCounts {
    fn is_empty(&self) -> bool {
        self.uid_read_queued == 0 && self.control == 0 && self.manage_hardware == 0
    }
}

fn sender_inflight_auth() -> &'static Mutex<HashMap<String, SenderAuthCounts>> {
    static MAP: OnceLock<Mutex<HashMap<String, SenderAuthCounts>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug)]
struct SenderReadCounts {
    read_sem: Arc<Semaphore>,
    read_queued: usize,
}

impl Default for SenderReadCounts {
    fn default() -> Self {
        Self {
            read_sem: Arc::new(Semaphore::new(MAX_PER_SENDER_READ_AUTH)),
            read_queued: 0,
        }
    }
}

impl SenderReadCounts {
    fn is_empty(&self) -> bool {
        self.read_queued == 0
    }
}

/// Isolated per-sender map for `:read:{sender}` entries so one unprivileged UID opening many
/// D-Bus connections cannot exhaust `MAX_TRACKED_AUTH_SENDERS` for UID-keyed quotas
/// (`Control`, `ManageHardware`, `UidReadAuthGuard`).
fn sender_read_inflight_auth() -> &'static Mutex<HashMap<String, SenderReadCounts>> {
    static MAP: OnceLock<Mutex<HashMap<String, SenderReadCounts>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

struct SenderAuthGuard {
    sender: String,
    action: AuthAction,
    _read_permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

struct SenderQueueSlot {
    sender_key: String,
    sem: Arc<Semaphore>,
    transferred: bool,
}

impl Drop for SenderQueueSlot {
    fn drop(&mut self) {
        if self.transferred {
            return;
        }
        let mut map = sender_read_inflight_auth()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&self.sender_key) {
            entry.read_queued = entry.read_queued.saturating_sub(1);
            if entry.is_empty() {
                map.remove(&self.sender_key);
            }
        }
    }
}

impl SenderAuthGuard {
    async fn acquire(uid_key: String, action: AuthAction) -> Option<Self> {
        match action {
            AuthAction::Control => {
                let mut map = sender_inflight_auth()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let entry = if let Some(entry) = map.get_mut(&uid_key) {
                    entry
                } else {
                    if map.len() >= MAX_TRACKED_AUTH_SENDERS {
                        return None;
                    }
                    map.entry(uid_key.clone()).or_default()
                };
                if entry.control >= MAX_PER_SENDER_INTERACTIVE_AUTH {
                    return None;
                }
                entry.control += 1;
                return Some(Self {
                    sender: uid_key,
                    action,
                    _read_permit: None,
                });
            }
            AuthAction::ManageHardware => {
                let mut map = sender_inflight_auth()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let entry = if let Some(entry) = map.get_mut(&uid_key) {
                    entry
                } else {
                    if map.len() >= MAX_TRACKED_AUTH_SENDERS {
                        return None;
                    }
                    map.entry(uid_key.clone()).or_default()
                };
                if entry.manage_hardware >= MAX_PER_SENDER_INTERACTIVE_AUTH {
                    return None;
                }
                entry.manage_hardware += 1;
                return Some(Self {
                    sender: uid_key,
                    action,
                    _read_permit: None,
                });
            }
            AuthAction::Read => {}
        }

        let mut queue_slot = {
            let mut map = sender_read_inflight_auth()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = if let Some(entry) = map.get_mut(&uid_key) {
                entry
            } else {
                if map.len() >= MAX_TRACKED_AUTH_SENDERS {
                    return None;
                }
                map.entry(uid_key.clone()).or_default()
            };
            if entry.read_queued >= MAX_PER_SENDER_READ_QUEUED {
                return None;
            }
            entry.read_queued += 1;
            SenderQueueSlot {
                sender_key: uid_key,
                sem: Arc::clone(&entry.read_sem),
                transferred: false,
            }
        };

        let permit = match Arc::clone(&queue_slot.sem).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => match tokio::time::timeout(
                PER_SENDER_READ_WAIT_TIMEOUT,
                Arc::clone(&queue_slot.sem).acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => permit,
                _ => return None,
            },
        };
        // Transfer key ownership to SenderAuthGuard without re-allocating (`TA-17`).
        queue_slot.transferred = true;
        let sender = std::mem::take(&mut queue_slot.sender_key);
        drop(queue_slot);
        Some(Self {
            sender,
            action: AuthAction::Read,
            _read_permit: Some(permit),
        })
    }
}

impl Drop for SenderAuthGuard {
    fn drop(&mut self) {
        if self.action == AuthAction::Read {
            let mut map = sender_read_inflight_auth()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get_mut(&self.sender) {
                entry.read_queued = entry.read_queued.saturating_sub(1);
                if entry.is_empty() {
                    map.remove(&self.sender);
                }
            }
            return;
        }
        let mut map = sender_inflight_auth()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&self.sender) {
            match self.action {
                AuthAction::Control => entry.control = entry.control.saturating_sub(1),
                AuthAction::ManageHardware => {
                    entry.manage_hardware = entry.manage_hardware.saturating_sub(1)
                }
                AuthAction::Read => {}
            }
            if entry.is_empty() {
                map.remove(&self.sender);
            }
        }
    }
}

struct UidReadQueueSlot {
    uid_key: String,
    sem: Arc<Semaphore>,
    transferred: bool,
}

impl Drop for UidReadQueueSlot {
    fn drop(&mut self) {
        if self.transferred {
            return;
        }
        let mut map = sender_inflight_auth()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&self.uid_key) {
            entry.uid_read_queued = entry.uid_read_queued.saturating_sub(1);
            if entry.is_empty() {
                map.remove(&self.uid_key);
            }
        }
    }
}

pub struct UidReadAuthGuard {
    uid_key: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl UidReadAuthGuard {
    pub async fn acquire(uid_key: &str) -> Option<Self> {
        let mut queue_slot = {
            let mut map = sender_inflight_auth()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = if let Some(entry) = map.get_mut(uid_key) {
                entry
            } else {
                if map.len() >= MAX_TRACKED_AUTH_SENDERS {
                    return None;
                }
                map.entry(uid_key.to_string()).or_default()
            };
            if entry.uid_read_queued >= MAX_PER_UID_READ_QUEUED {
                return None;
            }
            entry.uid_read_queued += 1;
            let sem = entry.uid_read_semaphore();
            UidReadQueueSlot {
                uid_key: uid_key.to_string(),
                sem,
                transferred: false,
            }
        };

        let permit = match Arc::clone(&queue_slot.sem).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => match tokio::time::timeout(
                PER_SENDER_READ_WAIT_TIMEOUT,
                Arc::clone(&queue_slot.sem).acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => permit,
                _ => return None,
            },
        };
        queue_slot.transferred = true;
        let uid_key_owned = std::mem::take(&mut queue_slot.uid_key);
        drop(queue_slot);
        Some(Self {
            uid_key: uid_key_owned,
            _permit: permit,
        })
    }
}

impl Drop for UidReadAuthGuard {
    fn drop(&mut self) {
        let mut map = sender_inflight_auth()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&self.uid_key) {
            entry.uid_read_queued = entry.uid_read_queued.saturating_sub(1);
            if entry.is_empty() {
                map.remove(&self.uid_key);
            }
        }
    }
}

/// Returns `true` only when Polkit explicitly reports that a canonical `com.uniwill.uccd.*`
/// action ID is not registered / not found, so we can fall back to the legacy `de.uniwill.uccd.*`
/// policy action without spuriously retrying on unrelated errors (e.g. "Action cancelled").
pub fn should_try_legacy_action(err: &zbus::Error) -> bool {
    const CANONICAL_ACTIONS: &[&str] = &[ACTION_READ, ACTION_CONTROL, ACTION_MANAGE_HARDWARE];

    let zbus::Error::MethodError(err_name, err_msg, _) = err else {
        return false;
    };

    let name_str = err_name.as_str();
    if name_str == "org.freedesktop.PolicyKit1.Error.NotFound" {
        return true;
    }

    if name_str != "org.freedesktop.PolicyKit1.Error.Failed" {
        return false;
    }

    let Some(msg) = err_msg.as_deref() else {
        return false;
    };

    let mentions_canonical = CANONICAL_ACTIONS.iter().any(|id| msg.contains(id));
    if !mentions_canonical {
        return false;
    }

    let lower = msg.to_ascii_lowercase();
    lower.contains("is not registered")
        || lower.contains("does not exist")
        || lower.contains("unknown action")
        || lower.contains("not found")
}

impl PolkitAuthorizer {
    pub fn new() -> Self {
        Self
    }

    async fn check_auth_async(
        conn: &zbus::Connection,
        sender: Option<&str>,
        action: AuthAction,
    ) -> bool {
        let sender = match sender {
            Some(s) if !s.is_empty() => s,
            _ => return false,
        };

        let server_guid = conn.server_guid().as_str();
        let clock = RealDbusClock;
        let Some(uid) = lookup_unix_user_with_deadline(conn, sender, None, &clock).await else {
            return false;
        };

        // Root is always authorized
        if uid == 0 {
            return true;
        }

        // Key interactive quotas (`Control`, `ManageHardware`) by Unix UID so opening extra
        // D-Bus connections cannot multiply interactive Polkit prompts (`M-SEC-03`), while keeping
        // non-interactive `Read` quotas scoped per D-Bus connection (plus a per-UID ceiling so one
        // UID opening many connections cannot exhaust all global Read permits) (`t_sec_ipc03`).
        let uid_key = if action == AuthAction::Read {
            Some(format!("{server_guid}:uid:{uid}"))
        } else {
            None
        };
        let quota_key = match action {
            AuthAction::Read => format!("{server_guid}:read:{sender}"),
            AuthAction::Control | AuthAction::ManageHardware => format!("{server_guid}:uid:{uid}"),
        };
        let Some(_sender_guard) = SenderAuthGuard::acquire(quota_key, action).await else {
            tracing::warn!(
                "Rejecting Polkit check for uid {} (sender '{}'): concurrent {:?} limit exceeded",
                uid,
                sender,
                action
            );
            return false;
        };
        let _uid_read_guard = if let Some(ref uid_key) = uid_key {
            let Some(guard) = UidReadAuthGuard::acquire(uid_key).await else {
                tracing::warn!(
                    "Rejecting Polkit Read check for uid {} (sender '{}'): per-UID Read limit ({MAX_PER_UID_READ_AUTH}) exceeded",
                    uid,
                    sender
                );
                return false;
            };
            Some(guard)
        } else {
            None
        };

        let authority = match get_or_create_polkit_proxy(conn).await {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("Failed to connect to PolicyKit1 authority: {e}");
                return false;
            }
        };

        // Race-free D-Bus unique-name subject (CVE-2013-4288 safe, `ISSUE-17`)
        let mut subject_details = HashMap::with_capacity(1);
        subject_details.insert("name", Value::from(sender));
        let subject = ("system-bus-name", subject_details);
        let details = HashMap::new();
        let (flags, timeout) = match action {
            AuthAction::Read => (0u32, Duration::from_secs(5)),
            AuthAction::Control | AuthAction::ManageHardware => (0x1u32, Duration::from_secs(30)),
        };

        let _permit = match action {
            AuthAction::Control => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    control_polkit_semaphore().acquire(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    _ => return false,
                }
            }
            AuthAction::ManageHardware => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    manage_hardware_polkit_semaphore().acquire(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    _ => return false,
                }
            }
            AuthAction::Read => match read_polkit_semaphore().try_acquire() {
                Ok(permit) => permit,
                Err(_) => match tokio::time::timeout(
                    Duration::from_secs(2),
                    read_polkit_semaphore().acquire(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    _ => return false,
                },
            },
        };

        struct PolkitCancelGuard {
            authority: PolicyKitAuthorityProxy<'static>,
            cancel_id: String,
            active: bool,
        }

        impl Drop for PolkitCancelGuard {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let authority = self.authority.clone();
                    let cancel_id = std::mem::take(&mut self.cancel_id);
                    handle.spawn(async move {
                        match tokio::time::timeout(
                            Duration::from_secs(2),
                            authority.cancel_check_authorization(&cancel_id),
                        )
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(zbus::Error::MethodError(..))) => {}
                            Ok(Err(_)) | Err(_) => {
                                invalidate_polkit_proxy(authority.inner().connection());
                            }
                        }
                    });
                }
            }
        }

        // Check primary action
        let mut primary_guard = PolkitCancelGuard {
            authority: authority.clone(),
            cancel_id: next_cancellation_id(),
            active: true,
        };
        let primary_res = tokio::time::timeout(
            timeout,
            authority.check_authorization(
                &subject,
                action.action_id(),
                &details,
                flags,
                &primary_guard.cancel_id,
            ),
        )
        .await;
        match primary_res {
            Ok(Ok((is_authorized, _, _))) => {
                primary_guard.active = false;
                return is_authorized;
            }
            Ok(Err(e)) if should_try_legacy_action(&e) => {
                primary_guard.active = false;
                tracing::debug!(
                    "Polkit primary check missing action '{}': {e}, trying legacy",
                    action.action_id()
                );
            }
            Ok(Err(e)) => {
                primary_guard.active = false;
                if !matches!(e, zbus::Error::MethodError(..)) {
                    invalidate_polkit_proxy(conn);
                }
                tracing::warn!(
                    "Polkit primary check error for '{}': {e}",
                    action.action_id()
                );
                return false;
            }
            Err(_) => {
                primary_guard.active = false;
                tracing::warn!(
                    "Polkit primary check timed out for '{}'",
                    action.action_id()
                );
                match tokio::time::timeout(
                    Duration::from_secs(2),
                    authority.cancel_check_authorization(&primary_guard.cancel_id),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) if !matches!(e, zbus::Error::MethodError(..)) => {
                        invalidate_polkit_proxy(conn);
                    }
                    Ok(Err(_)) => {}
                    Err(_) => {
                        invalidate_polkit_proxy(conn);
                    }
                }
                return false;
            }
        }

        // Fallback to legacy action ID (`de.uniwill.uccd.*`) only when primary action is unregistered
        let mut fallback_guard = PolkitCancelGuard {
            authority: authority.clone(),
            cancel_id: next_cancellation_id(),
            active: true,
        };
        let fallback_res = tokio::time::timeout(
            timeout,
            authority.check_authorization(
                &subject,
                action.legacy_action_id(),
                &details,
                flags,
                &fallback_guard.cancel_id,
            ),
        )
        .await;
        match fallback_res {
            Ok(Ok((is_authorized, _, _))) => {
                fallback_guard.active = false;
                is_authorized
            }
            Ok(Err(e)) => {
                fallback_guard.active = false;
                if !matches!(e, zbus::Error::MethodError(..)) {
                    invalidate_polkit_proxy(conn);
                }
                tracing::warn!(
                    "Polkit fallback check error for '{}': {e}",
                    action.legacy_action_id()
                );
                false
            }
            Err(_) => {
                fallback_guard.active = false;
                tracing::warn!(
                    "Polkit fallback check timed out for '{}'",
                    action.legacy_action_id()
                );
                match tokio::time::timeout(
                    Duration::from_secs(2),
                    authority.cancel_check_authorization(&fallback_guard.cancel_id),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) if !matches!(e, zbus::Error::MethodError(..)) => {
                        invalidate_polkit_proxy(conn);
                    }
                    Ok(Err(_)) => {}
                    Err(_) => {
                        invalidate_polkit_proxy(conn);
                    }
                }
                false
            }
        }
    }
}

impl Authorizer for PolkitAuthorizer {
    fn check_auth<'a>(
        &'a self,
        conn: &'a zbus::Connection,
        sender: Option<&'a str>,
        action: AuthAction,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(Self::check_auth_async(conn, sender, action))
    }
}

/// Permissive authorizer allowing every caller (useful for unit tests).
#[derive(Debug, Default, Clone, Copy)]
pub struct AllowAllAuthorizer;

impl Authorizer for AllowAllAuthorizer {
    fn check_auth<'a>(
        &'a self,
        _conn: &'a zbus::Connection,
        _sender: Option<&'a str>,
        _action: AuthAction,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move { true })
    }
}

/// Denying authorizer denying every caller (useful for auth rejection tests).
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllAuthorizer;

impl Authorizer for DenyAllAuthorizer {
    fn check_auth<'a>(
        &'a self,
        _conn: &'a zbus::Connection,
        _sender: Option<&'a str>,
        _action: AuthAction,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move { false })
    }
}

/// Authorizer that logs and records every auth query (useful for contract testing).
pub struct TrackingAuthorizer {
    pub allow: bool,
    pub recorded: Mutex<Vec<(Option<String>, AuthAction)>>,
}

impl TrackingAuthorizer {
    pub fn new(allow: bool) -> Self {
        Self {
            allow,
            recorded: Mutex::new(Vec::new()),
        }
    }

    pub fn recorded_actions(&self) -> Vec<(Option<String>, AuthAction)> {
        self.recorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Authorizer for TrackingAuthorizer {
    fn check_auth<'a>(
        &'a self,
        _conn: &'a zbus::Connection,
        sender: Option<&'a str>,
        action: AuthAction,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        let sender_str = sender.map(|s| s.to_string());
        if let Ok(mut lock) = self.recorded.lock() {
            lock.push((sender_str, action));
        }
        let allow = self.allow;
        Box::pin(async move { allow })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Weak;

    #[tokio::test]
    async fn ta_17_sender_auth_guard_drops_semaphore_and_map_entry_without_leaking() {
        let sender_key = format!("test-leak-{}", std::process::id());
        let mut weak_sem: Option<Weak<Semaphore>> = None;

        for iter in 0..100 {
            let guard = SenderAuthGuard::acquire(sender_key.clone(), AuthAction::Read)
                .await
                .expect("read auth guard acquire must succeed");
            if iter == 0 {
                let map = sender_read_inflight_auth().lock().unwrap();
                let entry = map
                    .get(&sender_key)
                    .expect("active sender must have map entry");
                weak_sem = Some(Arc::downgrade(&entry.read_sem));
                assert_eq!(entry.read_queued, 1);
            }
            drop(guard);
        }

        let map = sender_read_inflight_auth().lock().unwrap();
        assert!(
            !map.contains_key(&sender_key),
            "map entry must be removed after all guards drop"
        );
        assert!(
            weak_sem.expect("weak captured").upgrade().is_none(),
            "Arc<Semaphore> must be fully released (not leaked by mem::forget)"
        );
    }

    #[tokio::test]
    async fn ta_16_read_burst_succeeds_within_per_sender_cap_while_interactive_stays_capped() {
        let sender_key = format!("test-burst-{}", std::process::id());
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let key = sender_key.clone();
            tasks.push(tokio::spawn(async move {
                let guard = SenderAuthGuard::acquire(key, AuthAction::Read).await;
                if let Some(_g) = guard {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    true
                } else {
                    false
                }
            }));
        }
        let mut ok_count = 0usize;
        for t in tasks {
            if t.await.unwrap() {
                ok_count += 1;
            }
        }
        assert_eq!(
            ok_count, 8,
            "8 concurrent read auth checks must all succeed within per-sender cap"
        );

        let g1 = SenderAuthGuard::acquire(sender_key.clone(), AuthAction::Control).await;
        let g2 = SenderAuthGuard::acquire(sender_key.clone(), AuthAction::Control).await;
        let g3 = SenderAuthGuard::acquire(sender_key.clone(), AuthAction::Control).await;
        assert!(g1.is_some() && g2.is_some());
        assert!(
            g3.is_none(),
            "interactive auth limit ({MAX_PER_SENDER_INTERACTIVE_AUTH}) must stay enforced"
        );
        let mh1 = SenderAuthGuard::acquire(sender_key, AuthAction::ManageHardware).await;
        assert!(
            mh1.is_some(),
            "ManageHardware quota must stay isolated from saturated Control quota"
        );
    }
}
