// SPDX-License-Identifier: GPL-3.0-or-later

//! Desktop system tray (`StatusNotifierItem`) binary for Frixit Control Center.

use serde::Deserialize;
use std::borrow::Cow;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};
use ucc_dbus::{UccdProxy, DBUS_INTERFACE, DBUS_PATH};
use ucc_desktop::{
    activate_or_launch_gui, spawn_tray_bounded_with_quit, TrayAction, GUI_DBUS_ACTIVATION_TIMEOUT,
};
use zbus::export::futures_core::Stream;
use zbus::Connection;

const TRAY_DBUS_SERVICE: &str = "com.uniwill.UccDesktopTray";
const TRAY_PREVIEW_DBUS_SERVICE: &str = "com.uniwill.UccDesktopTrayPreview";
const ACTION_CHANNEL_CAPACITY: usize = 32;
#[cfg(unix)]
use ucc_dbus::install_shutdown_watch as shared_install_shutdown_watch;
use ucc_dbus::{
    parse_clamped_timeout_ms, DEFAULT_READ_RPC_TIMEOUT, DEFAULT_WRITE_RPC_TIMEOUT,
    MAX_CONCURRENT_READ_RPCS,
};
#[cfg(test)]
use ucc_dbus::{MAX_RPC_TIMEOUT_MS, MIN_RPC_TIMEOUT_MS};

const CONNECTED_REFRESH_PERIOD: Duration = Duration::from_secs(60);
const DISCONNECTED_REFRESH_INITIAL: Duration = Duration::from_secs(2);
const DISCONNECTED_REFRESH_MAX: Duration = Duration::from_secs(30);
const DISCONNECTED_REFRESH_PERIOD: Duration = Duration::from_secs(5);
const WC_UNSUPPORTED_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_FAN_CURVES_JSON: &str = r#"{"cpu":[{"temp":20,"speed":100},{"temp":100,"speed":100}],"gpu":[{"temp":20,"speed":100},{"temp":100,"speed":100}],"waterCoolerFan":[{"temp":20,"speed":100},{"temp":100,"speed":100}]}"#;

fn rpc_timeout_duration() -> Duration {
    static TIMEOUT: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *TIMEOUT.get_or_init(|| {
        let raw = std::env::var("UCC_DBUS_TIMEOUT_MS").ok();
        parse_clamped_timeout_ms(raw.as_deref(), DEFAULT_READ_RPC_TIMEOUT)
    })
}

fn write_rpc_timeout_duration() -> Duration {
    static TIMEOUT: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *TIMEOUT.get_or_init(|| {
        let raw = std::env::var("UCC_DBUS_WRITE_TIMEOUT_MS").ok();
        parse_clamped_timeout_ms(raw.as_deref(), DEFAULT_WRITE_RPC_TIMEOUT)
    })
}

use ucc_dbus::parse_env_bool;

fn parse_preview_env(preview_env: Option<&str>) -> bool {
    preview_env.and_then(parse_env_bool).unwrap_or(false)
}

fn resolve_uccd_dbus_target(
    service_env: Option<&str>,
    session_env: Option<&str>,
) -> (String, bool) {
    let target = ucc_dbus::resolve_dbus_target(service_env, session_env);
    (target.service_name, target.use_session)
}

fn install_shutdown_watch() -> (
    watch::Sender<bool>,
    watch::Receiver<bool>,
    tokio::task::JoinHandle<()>,
) {
    #[cfg(unix)]
    {
        shared_install_shutdown_watch("ucc-desktop")
    }
    #[cfg(not(unix))]
    {
        let (tx, rx) = watch::channel(false);
        let tx_task = tx.clone();
        let handle = tokio::spawn(async move {
            if let Err(err) = tokio::signal::ctrl_c().await {
                warn!("ucc-desktop: failed to wait for Ctrl-C signal: {err}");
                return;
            }
            let _ = tx_task.send(true);
        });
        (tx, rx, handle)
    }
}

#[derive(Debug)]
enum RpcError {
    Timeout,
    Dbus(zbus::Error),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => f.write_str("D-Bus RPC timed out"),
            Self::Dbus(err) => write!(f, "D-Bus error: {err}"),
        }
    }
}

fn is_service_absent_error(err: &RpcError) -> bool {
    match err {
        RpcError::Timeout => false,
        RpcError::Dbus(zbus::Error::MethodError(name, _, _)) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
        ),
        RpcError::Dbus(zbus::Error::FDO(fdo)) => matches!(
            **fdo,
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)
        ),
        RpcError::Dbus(_) => false,
    }
}

fn is_transport_disconnect_error(err: &RpcError) -> bool {
    match err {
        RpcError::Timeout => false,
        RpcError::Dbus(zbus::Error::MethodError(name, _, _)) => {
            name.as_str() == "org.freedesktop.DBus.Error.Disconnected"
        }
        RpcError::Dbus(zbus::Error::FDO(fdo)) => {
            matches!(**fdo, zbus::fdo::Error::Disconnected(_))
        }
        RpcError::Dbus(zbus::Error::InputOutput(_) | zbus::Error::Connection(_, _)) => true,
        RpcError::Dbus(_) => false,
    }
}

#[cfg(test)]
fn is_disconnect_error(err: &RpcError) -> bool {
    is_service_absent_error(err) || is_transport_disconnect_error(err)
}

fn is_access_denied(err: &RpcError) -> bool {
    matches!(err, RpcError::Dbus(e) if ucc_dbus::is_access_denied(e))
}

fn is_unknown_method(err: &RpcError) -> bool {
    matches!(err, RpcError::Dbus(e) if ucc_dbus::is_unknown_method(e))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SnapshotError {
    Shutdown,
    ServiceAbsent(String),
    Disconnected(String),
    Transient(String),
    Unauthorized,
}

const TRAY_UPDATE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayUpdateOutcome {
    Updated,
    Closed,
    TimedOut,
    Shutdown,
}

async fn run_tray_update_future_bounded<F>(
    shutdown_rx: &watch::Receiver<bool>,
    timeout: Duration,
    fut: F,
) -> TrayUpdateOutcome
where
    F: Future<Output = Option<()>>,
{
    if *shutdown_rx.borrow() {
        return TrayUpdateOutcome::Shutdown;
    }
    let mut stop_rx = shutdown_rx.clone();
    tokio::select! {
        biased;
        _ = stop_rx.wait_for(|&stop| stop) => TrayUpdateOutcome::Shutdown,
        res = tokio::time::timeout(timeout, fut) => match res {
            Ok(Some(())) => TrayUpdateOutcome::Updated,
            Ok(None) => TrayUpdateOutcome::Closed,
            Err(_) => TrayUpdateOutcome::TimedOut,
        }
    }
}

async fn update_tray_bounded<T, F>(
    handle: &ksni::Handle<T>,
    shutdown_rx: &watch::Receiver<bool>,
    f: F,
) -> TrayUpdateOutcome
where
    T: ksni::Tray,
    F: FnOnce(&mut T) + Send + 'static,
{
    run_tray_update_future_bounded(shutdown_rx, TRAY_UPDATE_TIMEOUT, handle.update(f)).await
}

async fn run_rpc_raw_with_timeout_or_shutdown<F, T>(
    shutdown_rx: &watch::Receiver<bool>,
    timeout: Duration,
    fut: F,
) -> Option<Result<T, RpcError>>
where
    F: Future<Output = Result<T, zbus::Error>>,
{
    if *shutdown_rx.borrow() {
        return None;
    }
    let mut stop_rx = shutdown_rx.clone();
    tokio::select! {
        biased;
        _ = stop_rx.wait_for(|&stop| stop) => None,
        res = tokio::time::timeout(timeout, fut) => match res {
            Ok(Ok(v)) => Some(Ok(v)),
            Ok(Err(e)) => Some(Err(RpcError::Dbus(e))),
            Err(_) => Some(Err(RpcError::Timeout)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BusNameOwnerLookup {
    Owned(String),
    NoOwner,
    Error,
}

async fn resolve_bus_name_owner(
    conn: &Connection,
    dest: zbus::names::BusName<'_>,
    shutdown_rx: &watch::Receiver<bool>,
) -> Option<BusNameOwnerLookup> {
    let dest_name = dest.to_string();
    let dbus_proxy = match run_rpc_raw_with_timeout_or_shutdown(
        shutdown_rx,
        rpc_timeout_duration(),
        zbus::fdo::DBusProxy::builder(conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build(),
    )
    .await
    {
        None => return None,
        Some(Ok(p)) => p,
        Some(Err(err)) => {
            tracing::debug!(
                error = ?err,
                dest = %dest_name,
                "Failed to build D-Bus proxy for GetNameOwner"
            );
            return Some(BusNameOwnerLookup::Error);
        }
    };
    if *shutdown_rx.borrow() {
        return None;
    }
    let mut stop_rx = shutdown_rx.clone();
    tokio::select! {
        biased;
        _ = stop_rx.wait_for(|&stop| stop) => None,
        res = tokio::time::timeout(rpc_timeout_duration(), dbus_proxy.get_name_owner(dest)) => {
            match res {
                Ok(Ok(owner)) => Some(BusNameOwnerLookup::Owned(owner.as_str().to_string())),
                Ok(Err(zbus::fdo::Error::NameHasNoOwner(_))) => Some(BusNameOwnerLookup::NoOwner),
                Ok(Err(err)) => {
                    tracing::debug!(
                        error = ?err,
                        dest = %dest_name,
                        "GetNameOwner RPC failed"
                    );
                    Some(BusNameOwnerLookup::Error)
                }
                Err(_) => {
                    tracing::debug!(dest = %dest_name, "GetNameOwner RPC timed out");
                    Some(BusNameOwnerLookup::Error)
                }
            }
        }
    }
}

async fn run_read_rpc_raw_with_timeout_or_shutdown<F, T>(
    read_sem: &Semaphore,
    shutdown_rx: &watch::Receiver<bool>,
    timeout: Duration,
    fut: F,
) -> Option<Result<T, RpcError>>
where
    F: Future<Output = Result<T, zbus::Error>>,
{
    if *shutdown_rx.borrow() {
        return None;
    }
    let mut stop_rx = shutdown_rx.clone();
    let _permit = tokio::select! {
        biased;
        _ = stop_rx.wait_for(|&stop| stop) => return None,
        res = read_sem.acquire() => match res {
            Ok(permit) => permit,
            Err(_) => return None,
        }
    };
    run_rpc_raw_with_timeout_or_shutdown(shutdown_rx, timeout, fut).await
}

async fn run_read_rpc_raw_or_shutdown<F, T>(
    read_sem: &Semaphore,
    shutdown_rx: &watch::Receiver<bool>,
    fut: F,
) -> Option<Result<T, RpcError>>
where
    F: Future<Output = Result<T, zbus::Error>>,
{
    run_read_rpc_raw_with_timeout_or_shutdown(read_sem, shutdown_rx, rpc_timeout_duration(), fut)
        .await
}

async fn run_read_rpc_or_shutdown<F, T>(
    read_sem: &Semaphore,
    shutdown_rx: &watch::Receiver<bool>,
    fut: F,
) -> Option<Result<T, String>>
where
    F: Future<Output = Result<T, zbus::Error>>,
{
    run_read_rpc_raw_or_shutdown(read_sem, shutdown_rx, fut)
        .await
        .map(|res| res.map_err(|e| e.to_string()))
}

async fn run_write_rpc_or_shutdown<F, T>(
    shutdown_rx: &watch::Receiver<bool>,
    fut: F,
) -> Option<Result<T, RpcError>>
where
    F: Future<Output = Result<T, zbus::Error>>,
{
    run_rpc_raw_with_timeout_or_shutdown(shutdown_rx, write_rpc_timeout_duration(), fut).await
}

fn next_wc_toggle_target(state: &DaemonSnapshot) -> bool {
    !state.wc_enabled.unwrap_or(false)
}

fn is_running_as_root() -> bool {
    #[cfg(unix)]
    {
        nix::unistd::getuid().is_root() || nix::unistd::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[derive(Debug, Default, Clone)]
struct DaemonSnapshot {
    profile_ids: Vec<String>,
    profile_names: Vec<String>,
    profiles_complete: bool,
    active_ok: bool,
    active_id: Option<String>,
    active_name: Option<String>,
    active_idx: Option<usize>,
    wc_supported: Option<bool>,
    wc_enabled: Option<bool>,
    wc_connected: Option<bool>,
    fan_auto: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteCategory {
    Profile,
    Fan,
    WaterCooler,
}

enum WriteRpcOutcome {
    SelectProfile {
        id: String,
        res: Option<Result<bool, RpcError>>,
    },
    ToggleFanAuto {
        target_fan_auto: bool,
        res: Option<Result<bool, RpcError>>,
    },
    ToggleWaterCooler {
        target: bool,
        res: Option<Result<bool, RpcError>>,
        readback: Option<(bool, bool)>,
        readback_err: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteCompletionStatus {
    Ignored,
    Fresh,
    Stale,
}

struct WriteTaskTracker {
    next_gen: u64,
    refresh_generation: u64,
    profile: Option<(AbortHandle, u64, u64)>,
    fan: Option<(AbortHandle, u64, u64)>,
    water_cooler: Option<(AbortHandle, u64, u64)>,
    tasks: JoinSet<(WriteCategory, u64, WriteRpcOutcome)>,
}

impl WriteTaskTracker {
    fn new() -> Self {
        Self {
            next_gen: 0,
            refresh_generation: 0,
            profile: None,
            fan: None,
            water_cooler: None,
            tasks: JoinSet::new(),
        }
    }

    fn note_snapshot_refresh(&mut self) -> u64 {
        self.refresh_generation = self.refresh_generation.wrapping_add(1);
        self.refresh_generation
    }

    fn slot_mut(&mut self, category: WriteCategory) -> &mut Option<(AbortHandle, u64, u64)> {
        match category {
            WriteCategory::Profile => &mut self.profile,
            WriteCategory::Fan => &mut self.fan,
            WriteCategory::WaterCooler => &mut self.water_cooler,
        }
    }

    fn abort_category(&mut self, category: WriteCategory) {
        if let Some((handle, _, _)) = self.slot_mut(category).take() {
            handle.abort();
        }
    }

    fn spawn_category<F>(&mut self, category: WriteCategory, fut: F) -> u64
    where
        F: Future<Output = WriteRpcOutcome> + Send + 'static,
    {
        self.abort_category(category);
        if category == WriteCategory::Profile {
            self.abort_category(WriteCategory::Fan);
        }
        self.next_gen = self.next_gen.wrapping_add(1);
        let generation = self.next_gen;
        let start_refresh_gen = self.refresh_generation;
        let abort_handle = self.tasks.spawn(async move {
            let outcome = fut.await;
            (category, generation, outcome)
        });
        *self.slot_mut(category) = Some((abort_handle, generation, start_refresh_gen));
        generation
    }

    fn accept_completion_checked(
        &mut self,
        category: WriteCategory,
        generation: u64,
    ) -> WriteCompletionStatus {
        match self.slot_mut(category) {
            Some((_, current_gen, start_refresh_gen)) if *current_gen == generation => {
                let stale = *start_refresh_gen != self.refresh_generation;
                *self.slot_mut(category) = None;
                if stale {
                    WriteCompletionStatus::Stale
                } else {
                    WriteCompletionStatus::Fresh
                }
            }
            _ => WriteCompletionStatus::Ignored,
        }
    }

    #[cfg(test)]
    fn accept_completion(&mut self, category: WriteCategory, generation: u64) -> bool {
        self.accept_completion_checked(category, generation) == WriteCompletionStatus::Fresh
    }

    fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    async fn join_next(
        &mut self,
    ) -> Option<Result<(WriteCategory, u64, WriteRpcOutcome), tokio::task::JoinError>> {
        self.tasks.join_next().await
    }

    async fn abort_all(&mut self) {
        self.abort_category(WriteCategory::Profile);
        self.abort_category(WriteCategory::Fan);
        self.abort_category(WriteCategory::WaterCooler);
        self.note_snapshot_refresh();
        self.tasks.abort_all();
        while let Some(res) = self.tasks.join_next().await {
            if let Err(err) = res {
                if err.is_panic() {
                    warn!(error = %err, "Tray write task panicked during abort");
                }
            }
        }
    }
}

async fn connect_uccd() -> Result<(Connection, UccdProxy<'static>), String> {
    let service_env = std::env::var("UCCD_DBUS_SERVICE").ok();
    let session_env = std::env::var("UCCD_DBUS_SESSION").ok();
    let (service_name, use_session) =
        resolve_uccd_dbus_target(service_env.as_deref(), session_env.as_deref());

    let conn = if use_session {
        Connection::session().await
    } else {
        Connection::system().await
    }
    .map_err(|e| format!("failed to connect to D-Bus: {e}"))?;

    let proxy = UccdProxy::builder(&conn)
        .destination(service_name)
        .map_err(|e| format!("invalid D-Bus service name: {e}"))?
        .path(DBUS_PATH)
        .map_err(|e| format!("invalid D-Bus path: {e}"))?
        .interface(DBUS_INTERFACE)
        .map_err(|e| format!("invalid D-Bus interface: {e}"))?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|e| format!("failed to build uccd D-Bus proxy: {e}"))?;

    Ok((conn, proxy))
}

#[derive(Debug, Default, Clone)]
struct SnapshotCache {
    default_profiles: Option<Vec<(String, String)>>,
    wc_supported: Option<bool>,
    wc_supported_negative_at: Option<std::time::Instant>,
    has_temp_fan_curves_unsupported: bool,
}

impl SnapshotCache {
    fn clear(&mut self) {
        self.default_profiles = None;
        self.wc_supported = None;
        self.wc_supported_negative_at = None;
        self.has_temp_fan_curves_unsupported = false;
    }

    fn effective_wc_supported(&self) -> Option<bool> {
        match self.wc_supported {
            Some(false) => {
                if self
                    .wc_supported_negative_at
                    .is_some_and(|at| at.elapsed() >= WC_UNSUPPORTED_CACHE_TTL)
                {
                    None
                } else {
                    Some(false)
                }
            }
            other => other,
        }
    }
}

enum CachedRpcResult<T> {
    Skipped,
    Live(Option<Result<T, RpcError>>),
}

fn deserialize_lossy_opt_cow<'de, D>(deserializer: D) -> Result<Option<Cow<'de, str>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct LossyOptCowVisitor;

    impl<'de> serde::de::Visitor<'de> for LossyOptCowVisitor {
        type Value = Option<Cow<'de, str>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("any JSON value (strings kept, other types ignored)")
        }

        fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Borrowed(v)))
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v.to_owned())))
        }

        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v)))
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }

    deserializer.deserialize_any(LossyOptCowVisitor)
}

fn deserialize_lossy_opt_state_map<'de, D>(
    deserializer: D,
) -> Result<Option<StateMapWire<'de>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct LossyOptStateMapVisitor;

    impl<'de> serde::de::Visitor<'de> for LossyOptStateMapVisitor {
        type Value = Option<StateMapWire<'de>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a stateMap object or any ignored JSON value")
        }

        fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            StateMapWire::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Some)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E>(self, _v: &str) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_borrowed_str<E>(self, _v: &'de str) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_string<E>(self, _v: String) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }

    deserializer.deserialize_any(LossyOptStateMapVisitor)
}

#[derive(Deserialize)]
struct ProfileSummaryWire<'a> {
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    name: Option<Cow<'a, str>>,
}

struct LossyProfileEntry<'a>(Option<ProfileSummaryWire<'a>>);

impl<'de> Deserialize<'de> for LossyProfileEntry<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct LossyProfileEntryVisitor;

        impl<'de> serde::de::Visitor<'de> for LossyProfileEntryVisitor {
            type Value = LossyProfileEntry<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a profile object or any ignored JSON entry")
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                ProfileSummaryWire::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(|p| LossyProfileEntry(Some(p)))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LossyProfileEntry(None))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(LossyProfileEntry(None))
            }

            fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(LossyProfileEntry(None))
            }

            fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(LossyProfileEntry(None))
            }

            fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(LossyProfileEntry(None))
            }

            fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(LossyProfileEntry(None))
            }

            fn visit_str<E>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(LossyProfileEntry(None))
            }

            fn visit_borrowed_str<E>(self, _v: &'de str) -> Result<Self::Value, E> {
                Ok(LossyProfileEntry(None))
            }

            fn visit_string<E>(self, _v: String) -> Result<Self::Value, E> {
                Ok(LossyProfileEntry(None))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(LossyProfileEntry(None))
            }
        }

        deserializer.deserialize_any(LossyProfileEntryVisitor)
    }
}

#[derive(Deserialize)]
struct StateMapWire<'a> {
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    power_ac: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    power_type_c: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    power_bat: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    power_wc: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct SettingsWire<'a> {
    #[serde(
        default,
        rename = "stateMap",
        borrow,
        deserialize_with = "deserialize_lossy_opt_state_map"
    )]
    state_map: Option<StateMapWire<'a>>,
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    power_ac: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    power_type_c: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    power_bat: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    power_wc: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct ActiveProfileIdWire<'a> {
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "deserialize_lossy_opt_cow")]
    name: Option<Cow<'a, str>>,
}

fn make_refresh_interval_with_period(period: Duration) -> tokio::time::Interval {
    let now = tokio::time::Instant::now();
    let start = now.checked_add(period).unwrap_or(now);
    let mut interval = tokio::time::interval_at(start, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval
}

fn make_refresh_interval(connected: bool) -> tokio::time::Interval {
    let period = if connected {
        CONNECTED_REFRESH_PERIOD
    } else {
        DISCONNECTED_REFRESH_PERIOD
    };
    make_refresh_interval_with_period(period)
}

async fn next_optional_stream<S: Stream + Unpin>(stream: &mut Option<S>) -> Option<S::Item> {
    if let Some(ref mut inner) = stream {
        match poll_fn(|cx| Pin::new(&mut *inner).poll_next(cx)).await {
            Some(item) => Some(item),
            None => {
                *stream = None;
                None
            }
        }
    } else {
        std::future::pending::<Option<S::Item>>().await
    }
}

fn parse_profiles_json(raw: &str, out: &mut Vec<(String, String)>) {
    let Ok(items) = serde_json::from_str::<Vec<LossyProfileEntry<'_>>>(raw) else {
        return;
    };
    for item in items.into_iter().filter_map(|entry| entry.0) {
        let Some(id) = item.id.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let name = item.name.as_deref().filter(|s| !s.is_empty()).unwrap_or(id);
        if !out.iter().any(|(existing_id, _)| existing_id == id) {
            out.push((id.to_string(), name.to_string()));
        }
    }
}

fn parse_bound_profile_ids(raw: &str) -> Vec<String> {
    let Ok(settings) = serde_json::from_str::<SettingsWire<'_>>(raw) else {
        return Vec::new();
    };
    let entries = if let Some(ref map) = settings.state_map {
        [
            map.power_ac.as_deref(),
            map.power_type_c.as_deref(),
            map.power_bat.as_deref(),
            map.power_wc.as_deref(),
        ]
    } else {
        [
            settings.power_ac.as_deref(),
            settings.power_type_c.as_deref(),
            settings.power_bat.as_deref(),
            settings.power_wc.as_deref(),
        ]
    };
    let mut ids = Vec::new();
    for id in entries.into_iter().flatten().filter(|s| !s.is_empty()) {
        if !ids.iter().any(|existing| existing == id) {
            ids.push(id.to_string());
        }
    }
    ids
}

fn filter_profiles_to_bound(
    mut all: Vec<(String, String)>,
    bound_ids: &[String],
    active_id: Option<&str>,
) -> Vec<(String, String)> {
    if bound_ids.is_empty() {
        return all;
    }
    let matches = |(id, _): &(String, String)| {
        bound_ids.iter().any(|b| b == id) || active_id.is_some_and(|a| a == id)
    };
    if all.iter().any(matches) {
        all.retain(matches);
    }
    all
}

fn is_unauthorized_empty_snapshot(list_empty: bool, active_id: Option<&str>) -> bool {
    list_empty && active_id.is_none()
}

fn merge_snapshot(prev: &DaemonSnapshot, mut next: DaemonSnapshot) -> DaemonSnapshot {
    if (!next.profiles_complete || next.profile_names.is_empty()) && !prev.profile_names.is_empty()
    {
        next.profile_ids = prev.profile_ids.clone();
        next.profile_names = prev.profile_names.clone();
    }

    if next.active_ok {
        next.active_idx = next
            .active_id
            .as_deref()
            .filter(|id| !id.is_empty() && *id != "unapplied")
            .and_then(|id| next.profile_ids.iter().position(|pid| pid == id));
    } else {
        if next.profile_ids == prev.profile_ids {
            next.active_idx = prev.active_idx;
        } else if let Some(prev_id) = prev.active_idx.and_then(|i| prev.profile_ids.get(i)) {
            next.active_idx = next.profile_ids.iter().position(|pid| pid == prev_id);
        } else {
            next.active_idx = None;
        }
        if next.active_id.is_none() {
            next.active_id = prev.active_id.clone();
        }
        if next.active_name.is_none() {
            next.active_name = prev.active_name.clone();
        }
    }
    if next.wc_supported.is_none() {
        next.wc_supported = prev.wc_supported;
    }
    if next.wc_enabled.is_none() {
        next.wc_enabled = prev.wc_enabled;
    }
    if next.wc_connected.is_none() {
        next.wc_connected = prev.wc_connected;
    }
    next
}

#[cfg(test)]
fn classify_all_failed_snapshot(
    saw_disconnect_err: bool,
    saw_access_denied: bool,
    first_err: Option<String>,
) -> SnapshotError {
    classify_all_failed_snapshot_detailed(saw_disconnect_err, false, saw_access_denied, first_err)
}

fn classify_all_failed_snapshot_detailed(
    saw_transport_disconnect: bool,
    saw_service_absent: bool,
    saw_access_denied: bool,
    first_err: Option<String>,
) -> SnapshotError {
    if saw_access_denied {
        return SnapshotError::Unauthorized;
    }
    let msg = first_err.unwrap_or_else(|| "uccd D-Bus service unavailable".to_string());
    if saw_transport_disconnect {
        SnapshotError::Disconnected(msg)
    } else if saw_service_absent {
        SnapshotError::ServiceAbsent(msg)
    } else {
        SnapshotError::Transient(msg)
    }
}

async fn fetch_snapshot(
    proxy: &UccdProxy<'_>,
    read_sem: &Semaphore,
    shutdown_rx: &watch::Receiver<bool>,
    cache: &mut SnapshotCache,
) -> Result<DaemonSnapshot, SnapshotError> {
    let need_default_profiles = cache.default_profiles.is_none();
    let cached_wc_supported = cache.effective_wc_supported();
    let need_wc_supported = cached_wc_supported.is_none();
    let skip_wc_status = cached_wc_supported == Some(false);
    let skip_temp_fan_curves = cache.has_temp_fan_curves_unsupported;

    let (
        default_res,
        custom_res,
        settings_res,
        active_res,
        wc_supported_res,
        wc_available_res,
        wc_enabled_res,
        wc_connected_res,
        temp_fan_curves_res,
    ) = tokio::join!(
        async {
            if need_default_profiles {
                CachedRpcResult::Live(
                    run_read_rpc_raw_or_shutdown(
                        read_sem,
                        shutdown_rx,
                        proxy.get_default_profiles_json(),
                    )
                    .await,
                )
            } else {
                CachedRpcResult::Skipped
            }
        },
        run_read_rpc_raw_or_shutdown(read_sem, shutdown_rx, proxy.get_custom_profiles_json()),
        run_read_rpc_raw_or_shutdown(read_sem, shutdown_rx, proxy.get_settings_json()),
        run_read_rpc_raw_or_shutdown(read_sem, shutdown_rx, proxy.get_active_profile_json()),
        async {
            if need_wc_supported {
                CachedRpcResult::Live(
                    run_read_rpc_raw_or_shutdown(
                        read_sem,
                        shutdown_rx,
                        proxy.get_water_cooler_supported(),
                    )
                    .await,
                )
            } else {
                CachedRpcResult::Skipped
            }
        },
        async {
            if need_wc_supported {
                CachedRpcResult::Live(
                    run_read_rpc_raw_or_shutdown(
                        read_sem,
                        shutdown_rx,
                        proxy.get_water_cooler_available(),
                    )
                    .await,
                )
            } else {
                CachedRpcResult::Skipped
            }
        },
        async {
            if skip_wc_status {
                CachedRpcResult::Skipped
            } else {
                CachedRpcResult::Live(
                    run_read_rpc_raw_or_shutdown(
                        read_sem,
                        shutdown_rx,
                        proxy.is_water_cooler_enabled(),
                    )
                    .await,
                )
            }
        },
        async {
            if skip_wc_status {
                CachedRpcResult::Skipped
            } else {
                CachedRpcResult::Live(
                    run_read_rpc_raw_or_shutdown(
                        read_sem,
                        shutdown_rx,
                        proxy.get_water_cooler_connected(),
                    )
                    .await,
                )
            }
        },
        async {
            if skip_temp_fan_curves {
                CachedRpcResult::Skipped
            } else {
                CachedRpcResult::Live(
                    run_read_rpc_raw_or_shutdown(
                        read_sem,
                        shutdown_rx,
                        proxy.has_temporary_fan_curves(),
                    )
                    .await,
                )
            }
        },
    );

    let mut any_ok = false;
    let mut saw_transport_disconnect = false;
    let mut saw_service_absent = false;
    let mut saw_access_denied = false;
    let mut first_err: Option<String> = None;
    let mut default_ok = false;
    let mut custom_ok = false;
    let mut fallback_ok = false;
    let mut list = Vec::new();
    let mut fetched_defaults: Option<Vec<(String, String)>> = None;

    let mut record_err = |err: RpcError| {
        if is_transport_disconnect_error(&err) {
            saw_transport_disconnect = true;
        } else if is_service_absent_error(&err) {
            saw_service_absent = true;
        }
        if is_access_denied(&err) {
            saw_access_denied = true;
        }
        if first_err.is_none() {
            first_err = Some(err.to_string());
        }
    };

    let mut used_cached_defaults = false;
    match default_res {
        CachedRpcResult::Skipped => {
            if let Some(ref cached) = cache.default_profiles {
                used_cached_defaults = true;
                default_ok = true;
                list.extend(cached.iter().cloned());
            }
        }
        CachedRpcResult::Live(None) => return Err(SnapshotError::Shutdown),
        CachedRpcResult::Live(Some(Ok(raw))) => {
            any_ok = true;
            default_ok = true;
            let mut parsed = Vec::new();
            parse_profiles_json(&raw, &mut parsed);
            list.extend(parsed.iter().cloned());
            if !parsed.is_empty() {
                fetched_defaults = Some(parsed);
            }
        }
        CachedRpcResult::Live(Some(Err(err))) => record_err(err),
    }
    let len_before_custom = list.len();
    match custom_res {
        None => return Err(SnapshotError::Shutdown),
        Some(Ok(raw)) => {
            any_ok = true;
            custom_ok = true;
            parse_profiles_json(&raw, &mut list);
        }
        Some(Err(err)) => record_err(err),
    }
    let live_custom_empty = list.len() == len_before_custom;
    let mut settings_ok = false;
    let bound_ids = match settings_res {
        None => return Err(SnapshotError::Shutdown),
        Some(Ok(raw)) => {
            any_ok = true;
            settings_ok = true;
            parse_bound_profile_ids(&raw)
        }
        Some(Err(err)) => {
            record_err(err);
            Vec::new()
        }
    };

    let (active_ok, active_id, active_name) = match active_res {
        None => return Err(SnapshotError::Shutdown),
        Some(Ok(s)) => {
            any_ok = true;
            let (id, name) = serde_json::from_str::<ActiveProfileIdWire<'_>>(&s)
                .ok()
                .map(|v| {
                    (
                        v.id.filter(|id| !id.is_empty()).map(Cow::into_owned),
                        v.name
                            .filter(|name| !name.trim().is_empty())
                            .map(Cow::into_owned),
                    )
                })
                .unwrap_or((None, None));
            (true, id, name)
        }
        Some(Err(err)) => {
            record_err(err);
            (false, None, None)
        }
    };

    let wc_supported = if let Some(cached) = cached_wc_supported {
        Some(cached)
    } else {
        let wc_supported_flag = match wc_supported_res {
            CachedRpcResult::Skipped => None,
            CachedRpcResult::Live(None) => return Err(SnapshotError::Shutdown),
            CachedRpcResult::Live(Some(Ok(supported))) => {
                any_ok = true;
                Some(supported)
            }
            CachedRpcResult::Live(Some(Err(err))) => {
                record_err(err);
                None
            }
        };

        let wc_available_flag = match wc_available_res {
            CachedRpcResult::Skipped => None,
            CachedRpcResult::Live(None) => return Err(SnapshotError::Shutdown),
            CachedRpcResult::Live(Some(Ok(available))) => {
                any_ok = true;
                Some(available)
            }
            CachedRpcResult::Live(Some(Err(err))) => {
                record_err(err);
                None
            }
        };

        match (wc_supported_flag, wc_available_flag) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        }
    };

    let wc_enabled = match wc_enabled_res {
        CachedRpcResult::Skipped => Some(false),
        CachedRpcResult::Live(None) => return Err(SnapshotError::Shutdown),
        CachedRpcResult::Live(Some(Ok(enabled))) => {
            any_ok = true;
            Some(enabled)
        }
        CachedRpcResult::Live(Some(Err(err))) => {
            record_err(err);
            None
        }
    };

    let wc_connected = match wc_connected_res {
        CachedRpcResult::Skipped => Some(false),
        CachedRpcResult::Live(None) => return Err(SnapshotError::Shutdown),
        CachedRpcResult::Live(Some(Ok(connected))) => {
            any_ok = true;
            Some(connected)
        }
        CachedRpcResult::Live(Some(Err(err))) => {
            record_err(err);
            None
        }
    };

    let fan_auto = match temp_fan_curves_res {
        CachedRpcResult::Skipped => None,
        CachedRpcResult::Live(None) => return Err(SnapshotError::Shutdown),
        CachedRpcResult::Live(Some(Ok(has_temp))) => {
            any_ok = true;
            Some(!has_temp)
        }
        CachedRpcResult::Live(Some(Err(err))) => {
            if is_unknown_method(&err) {
                cache.has_temp_fan_curves_unsupported = true;
            } else {
                record_err(err);
            }
            None
        }
    };

    if list.is_empty() && any_ok {
        match run_read_rpc_raw_or_shutdown(read_sem, shutdown_rx, proxy.get_profiles_json()).await {
            None => return Err(SnapshotError::Shutdown),
            Some(Ok(raw)) => {
                fallback_ok = true;
                parse_profiles_json(&raw, &mut list);
            }
            Some(Err(err)) => record_err(err),
        }
    }

    if !any_ok {
        return Err(classify_all_failed_snapshot_detailed(
            saw_transport_disconnect,
            saw_service_absent,
            saw_access_denied,
            first_err,
        ));
    }

    // When default_profiles came from cache and all live profile/settings/active reads
    // returned empty, probe GetDefaultProfilesJSON live so Polkit-denied empty snapshots
    // (e.g. screen lock / VT switch) cannot hide behind cached defaults and clobber tray state.
    if used_cached_defaults && active_id.is_none() && live_custom_empty && bound_ids.is_empty() {
        match run_read_rpc_raw_or_shutdown(read_sem, shutdown_rx, proxy.get_default_profiles_json())
            .await
        {
            None => return Err(SnapshotError::Shutdown),
            Some(Ok(raw)) => {
                let mut probe = Vec::new();
                parse_profiles_json(&raw, &mut probe);
                if probe.is_empty() {
                    return Err(SnapshotError::Unauthorized);
                }
            }
            Some(Err(err)) => {
                record_err(err);
                return Err(classify_all_failed_snapshot_detailed(
                    saw_transport_disconnect,
                    saw_service_absent,
                    saw_access_denied,
                    first_err,
                ));
            }
        }
    }

    if is_unauthorized_empty_snapshot(list.is_empty(), active_id.as_deref()) {
        return Err(SnapshotError::Unauthorized);
    }

    if let Some(defaults) = fetched_defaults {
        cache.default_profiles = Some(defaults);
    }
    if cached_wc_supported.is_none() {
        cache.wc_supported = wc_supported;
        #[allow(clippy::disallowed_methods)] // local negative-cache TTL stamp
        {
            cache.wc_supported_negative_at =
                (wc_supported == Some(false)).then(std::time::Instant::now);
        }
    }

    let profiles_complete = ((default_ok && custom_ok) || fallback_ok) && settings_ok;

    let list = filter_profiles_to_bound(list, &bound_ids, active_id.as_deref());

    let active_idx = active_id
        .as_deref()
        .filter(|id| *id != "unapplied")
        .and_then(|id| list.iter().position(|(pid, _)| pid == id));

    let (profile_ids, profile_names) = list.into_iter().unzip();
    Ok(DaemonSnapshot {
        profile_ids,
        profile_names,
        profiles_complete,
        active_ok,
        active_id,
        active_name,
        active_idx,
        wc_supported,
        wc_enabled,
        wc_connected,
        fan_auto,
    })
}

fn should_reset_fan_auto_on_snapshot(
    reconnected: bool,
    profiles_changed: bool,
    active_changed: bool,
) -> bool {
    reconnected || profiles_changed || active_changed
}

fn resolve_fan_auto_on_snapshot(
    current_fan_auto: bool,
    snapshot_fan_auto: Option<bool>,
    reconnected: bool,
    profiles_changed: bool,
    active_changed: bool,
) -> bool {
    if let Some(live_fan_auto) = snapshot_fan_auto {
        live_fan_auto
    } else if should_reset_fan_auto_on_snapshot(reconnected, profiles_changed, active_changed) {
        true
    } else {
        current_fan_auto
    }
}

fn write_stderr_line(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

fn write_stdout_line(line: &str) -> i32 {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    if let Err(err) = writeln!(stdout, "{line}") {
        if err.kind() != std::io::ErrorKind::BrokenPipe {
            write_stderr_line(&format!(
                "ucc-desktop-tray: failed writing to stdout: {err}"
            ));
            return 1;
        }
    }
    0
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        let code = write_stdout_line(&format!("ucc-desktop-tray {}", env!("CARGO_PKG_VERSION")));
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        let code = write_stdout_line(&format!(
            "ucc-desktop-tray {} — StatusNotifierItem system tray for UCC",
            env!("CARGO_PKG_VERSION")
        ));
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }

    if is_running_as_root() {
        write_stderr_line("Error: ucc-desktop-tray refuses to run as root");
        std::process::exit(1);
    }

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    async fn stop_shutdown_task(shutdown_task: tokio::task::JoinHandle<()>) {
        shutdown_task.abort();
        if let Err(err) = shutdown_task.await {
            if err.is_panic() {
                warn!(error = %err, "Shutdown signal watch task panicked");
            }
        }
    }
    let (shutdown_tx, shutdown_rx, shutdown_task) = install_shutdown_watch();

    let preview = ucc_config::is_read_only_preview()
        || args.iter().any(|a| a == "--preview")
        || parse_preview_env(std::env::var("UCC_PREVIEW").ok().as_deref());
    let singleton_name = if preview {
        TRAY_PREVIEW_DBUS_SERVICE
    } else {
        TRAY_DBUS_SERVICE
    };

    let startup_timeout = rpc_timeout_duration();
    let mut session_stop_rx = shutdown_rx.clone();
    let singleton_conn = tokio::select! {
        biased;
        _ = session_stop_rx.wait_for(|&stop| stop) => {
            stop_shutdown_task(shutdown_task).await;
            return;
        }
        res = tokio::time::timeout(startup_timeout, Connection::session()) => match res {
            Ok(Ok(c)) => c,
            Ok(Err(err)) => {
                write_stderr_line(&format!("Error: failed to connect to session D-Bus: {err}"));
                std::process::exit(2);
            }
            Err(_) => {
                write_stderr_line("Error: timed out connecting to session D-Bus");
                std::process::exit(2);
            }
        }
    };
    let mut proxy_stop_rx = shutdown_rx.clone();
    let dbus_proxy = tokio::select! {
        biased;
        _ = proxy_stop_rx.wait_for(|&stop| stop) => {
            stop_shutdown_task(shutdown_task).await;
            return;
        }
        res = tokio::time::timeout(startup_timeout, zbus::fdo::DBusProxy::builder(&singleton_conn).cache_properties(zbus::proxy::CacheProperties::No).build()) => match res {
            Ok(Ok(p)) => p,
            Ok(Err(err)) => {
                write_stderr_line(&format!(
                    "Error: could not build session D-Bus proxy for singleton {singleton_name}: {err}"
                ));
                std::process::exit(2);
            }
            Err(_) => {
                write_stderr_line(&format!(
                    "Error: timed out building session D-Bus proxy for singleton {singleton_name}"
                ));
                std::process::exit(2);
            }
        }
    };
    let bus_name = zbus::names::WellKnownName::from_static_str_unchecked(singleton_name);
    let mut name_stop_rx = shutdown_rx.clone();
    let name_res = tokio::select! {
        biased;
        _ = name_stop_rx.wait_for(|&stop| stop) => {
            stop_shutdown_task(shutdown_task).await;
            return;
        }
        res = tokio::time::timeout(
            startup_timeout,
            dbus_proxy.request_name(bus_name, zbus::fdo::RequestNameFlags::DoNotQueue.into()),
        ) => res,
    };
    match name_res {
        Ok(Ok(
            zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner,
        )) => {}
        Ok(Ok(zbus::fdo::RequestNameReply::Exists | zbus::fdo::RequestNameReply::InQueue)) => {
            info!("{singleton_name} is already owned on session D-Bus; exiting");
            stop_shutdown_task(shutdown_task).await;
            return;
        }
        Ok(Err(err)) => {
            write_stderr_line(&format!(
                "Error: could not claim singleton name {singleton_name}: {err}"
            ));
            std::process::exit(2);
        }
        Err(_) => {
            write_stderr_line(&format!(
                "Error: timed out claiming singleton name {singleton_name}"
            ));
            std::process::exit(2);
        }
    }

    let mut profile_stream = None;
    let mut wc_stream = None;
    let mut owner_stream = None;
    let mut uccd_owner: Option<String> = None;
    let mut owner_lookup_pending = false;
    let mut snapshot_cache = SnapshotCache::default();

    macro_rules! subscribe_uccd_signals {
        ($conn:expr, $proxy:expr, $on_shutdown:expr) => {{
            let need_profile = profile_stream.is_none();
            let need_wc = wc_stream.is_none();
            let need_owner = owner_stream.is_none();
            if need_profile || need_wc || need_owner {
                let (p_res, wc_res, own_res) = tokio::join!(
                    async {
                        if need_profile {
                            Some(
                                run_rpc_raw_with_timeout_or_shutdown(
                                    &shutdown_rx,
                                    rpc_timeout_duration(),
                                    $proxy.receive_profile_changed(),
                                )
                                .await,
                            )
                        } else {
                            None
                        }
                    },
                    async {
                        if need_wc {
                            Some(
                                run_rpc_raw_with_timeout_or_shutdown(
                                    &shutdown_rx,
                                    rpc_timeout_duration(),
                                    $proxy.receive_water_cooler_status_changed(),
                                )
                                .await,
                            )
                        } else {
                            None
                        }
                    },
                    async {
                        if need_owner {
                            Some(
                                run_rpc_raw_with_timeout_or_shutdown(
                                    &shutdown_rx,
                                    rpc_timeout_duration(),
                                    $proxy.inner().receive_owner_changed(),
                                )
                                .await,
                            )
                        } else {
                            None
                        }
                    },
                );
                if let Some(res) = p_res {
                    profile_stream = match res {
                        None => $on_shutdown,
                        Some(Ok(s)) => Some(s),
                        Some(Err(err)) => {
                            warn!("Failed to subscribe to ProfileChanged signal: {err}");
                            None
                        }
                    };
                }
                if let Some(res) = wc_res {
                    wc_stream = match res {
                        None => $on_shutdown,
                        Some(Ok(s)) => Some(s),
                        Some(Err(err)) => {
                            warn!("Failed to subscribe to WaterCoolerStatusChanged signal: {err}");
                            None
                        }
                    };
                }
                if let Some(res) = own_res {
                    owner_stream = match res {
                        None => $on_shutdown,
                        Some(Ok(s)) => Some(s),
                        Some(Err(err)) => {
                            warn!("Failed to subscribe to uccd owner changes: {err}");
                            None
                        }
                    };
                    if owner_stream.is_some() && uccd_owner.is_none() {
                        match resolve_bus_name_owner(
                            $conn,
                            $proxy.inner().destination().clone(),
                            &shutdown_rx,
                        )
                        .await
                        {
                            None => $on_shutdown,
                            Some(BusNameOwnerLookup::Owned(owner)) => {
                                uccd_owner = Some(owner);
                                owner_lookup_pending = false;
                            }
                            Some(BusNameOwnerLookup::NoOwner) => {
                                owner_lookup_pending = false;
                            }
                            Some(BusNameOwnerLookup::Error) => {
                                owner_lookup_pending = true;
                            }
                        }
                    }
                }
            }
        }};
    }

    let mut conn_rx = shutdown_rx.clone();
    let mut conn_pair = tokio::select! {
        biased;
        _ = conn_rx.wait_for(|&stop| stop) => {
            stop_shutdown_task(shutdown_task).await;
            return;
        }
        res = tokio::time::timeout(rpc_timeout_duration(), connect_uccd()) => {
            match res {
                Ok(Ok(pair)) => Some(pair),
                Ok(Err(err)) => {
                    warn!("Initial uccd D-Bus connection failed: {err}");
                    None
                }
                Err(_) => {
                    warn!("Initial uccd D-Bus connection timed out");
                    None
                }
            }
        }
    };
    if let Some((ref conn, ref proxy)) = conn_pair {
        subscribe_uccd_signals!(conn, proxy, {
            stop_shutdown_task(shutdown_task).await;
            return;
        });
    }
    let read_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_READ_RPCS));
    let (mut connected, mut state) = match conn_pair.as_ref() {
        Some((_, proxy)) if uccd_owner.is_some() => {
            match fetch_snapshot(proxy, &read_sem, &shutdown_rx, &mut snapshot_cache).await {
                Ok(snap) => {
                    owner_lookup_pending = false;
                    (true, snap)
                }
                Err(SnapshotError::Shutdown) => {
                    stop_shutdown_task(shutdown_task).await;
                    return;
                }
                Err(SnapshotError::Unauthorized) => {
                    warn!("Initial uccd snapshot incomplete or unauthorized; waiting for authorization");
                    (false, DaemonSnapshot::default())
                }
                Err(SnapshotError::ServiceAbsent(err)) => {
                    warn!("Initial uccd service absent on healthy D-Bus connection: {err}");
                    uccd_owner = None;
                    owner_lookup_pending = false;
                    snapshot_cache.clear();
                    (false, DaemonSnapshot::default())
                }
                Err(SnapshotError::Disconnected(err)) => {
                    warn!("Initial uccd snapshot unavailable: {err}");
                    conn_pair = None;
                    profile_stream = None;
                    wc_stream = None;
                    owner_stream = None;
                    uccd_owner = None;
                    owner_lookup_pending = false;
                    snapshot_cache.clear();
                    (false, DaemonSnapshot::default())
                }
                Err(SnapshotError::Transient(err)) => {
                    warn!("Initial uccd snapshot failed transiently: {err}");
                    (false, DaemonSnapshot::default())
                }
            }
        }
        _ => (false, DaemonSnapshot::default()),
    };
    if *shutdown_rx.borrow() {
        stop_shutdown_task(shutdown_task).await;
        return;
    }

    let (tx, mut rx) = mpsc::channel(ACTION_CHANNEL_CAPACITY);
    let mut tray_stop_rx = shutdown_rx.clone();
    let handle = tokio::select! {
        biased;
        _ = tray_stop_rx.wait_for(|&stop| stop) => {
            stop_shutdown_task(shutdown_task).await;
            return;
        }
        res = tokio::time::timeout(
            startup_timeout,
            spawn_tray_bounded_with_quit(
                state.profile_ids.clone(),
                state.profile_names.clone(),
                state.active_idx,
                state.active_name.clone(),
                connected,
                state.wc_supported.unwrap_or(false),
                state.wc_enabled.unwrap_or(false),
                state.wc_connected.unwrap_or(false),
                preview,
                tx,
                shutdown_tx,
            ),
        ) => match res {
            Ok(Ok(h)) => h,
            Ok(Err(err)) => {
                write_stderr_line(&format!(
                    "Error: failed to register StatusNotifierItem tray: {err}"
                ));
                std::process::exit(1);
            }
            Err(_) => {
                write_stderr_line("Error: timed out registering StatusNotifierItem tray");
                std::process::exit(1);
            }
        }
    };
    info!(
        "ucc-desktop-tray registered StatusNotifierItem (preview={preview}, connected={connected})"
    );

    let mut slow_refresh =
        connected && profile_stream.is_some() && wc_stream.is_some() && owner_stream.is_some();
    let mut disconnected_backoff = DISCONNECTED_REFRESH_INITIAL;
    let mut refresh = if slow_refresh {
        make_refresh_interval(true)
    } else {
        make_refresh_interval_with_period(disconnected_backoff)
    };
    let mut fan_auto = state.fan_auto.unwrap_or(true);
    let mut tray_dirty = false;
    if connected && !fan_auto {
        match update_tray_bounded(&handle, &shutdown_rx, |tray| {
            tray.set_fan_auto(false);
        })
        .await
        {
            TrayUpdateOutcome::Updated => {}
            TrayUpdateOutcome::Closed => {
                warn!("Tray handle closed while applying initial live fan_auto state");
            }
            TrayUpdateOutcome::TimedOut => {
                tray_dirty = true;
                warn!("Timed out applying initial live fan_auto state to tray");
            }
            TrayUpdateOutcome::Shutdown => {
                // Main loop checks *shutdown_rx.borrow() immediately on entry.
            }
        }
    }
    let mut write_tasks = WriteTaskTracker::new();
    let mut open_gui_task: Option<tokio::task::JoinHandle<()>> = None;

    macro_rules! mark_service_absent {
        ($reason:expr) => {{
            if connected || tray_dirty {
                connected = false;
                fan_auto = true;
                match update_tray_bounded(&handle, &shutdown_rx, |tray| {
                    tray.set_daemon_connected(false);
                    tray.set_fan_auto(true);
                })
                .await
                {
                    TrayUpdateOutcome::Updated => {
                        tray_dirty = false;
                    }
                    TrayUpdateOutcome::Closed => {
                        warn!("Tray handle closed while marking uccd service absent");
                    }
                    TrayUpdateOutcome::TimedOut => {
                        tray_dirty = true;
                        warn!("Timed out marking uccd service absent in tray");
                    }
                    TrayUpdateOutcome::Shutdown => {
                        break;
                    }
                }
                warn!(
                    "uccd service unavailable ({}); keeping D-Bus watcher active",
                    $reason
                );
            }
            write_tasks.abort_all().await;
            uccd_owner = None;
            owner_lookup_pending = false;
            snapshot_cache.clear();
            slow_refresh = false;
            refresh = make_refresh_interval_with_period(disconnected_backoff);
        }};
    }

    macro_rules! mark_disconnected {
        ($reason:expr) => {{
            mark_service_absent!($reason);
            conn_pair = None;
            profile_stream = None;
            wc_stream = None;
            owner_stream = None;
        }};
    }

    macro_rules! refresh_from_proxy {
        () => {{
            if let Some((_, ref proxy)) = conn_pair {
                match fetch_snapshot(proxy, &read_sem, &shutdown_rx, &mut snapshot_cache).await {
                    Ok(next) => {
                        let next = merge_snapshot(&state, next);
                        let reconnected = !connected;
                        let force_resync = tray_dirty;
                        let profiles_changed_real = (next.profile_names != state.profile_names
                            || next.profile_ids != state.profile_ids)
                            && !next.profile_names.is_empty();
                        let active_changed_real = !profiles_changed_real
                            && (next.active_idx != state.active_idx
                                || next.active_name != state.active_name);
                        let profiles_changed = (profiles_changed_real || force_resync)
                            && !next.profile_names.is_empty();
                        let active_changed =
                            !profiles_changed && (active_changed_real || force_resync);
                        let wc_changed = next.wc_supported != state.wc_supported
                            || next.wc_enabled != state.wc_enabled
                            || next.wc_connected != state.wc_connected
                            || force_resync;
                        let next_fan_auto = resolve_fan_auto_on_snapshot(
                            fan_auto,
                            next.fan_auto,
                            reconnected,
                            profiles_changed_real,
                            active_changed_real,
                        );
                        let fan_auto_changed = next_fan_auto != fan_auto || force_resync;

                        if reconnected {
                            connected = true;
                        }
                        fan_auto = next_fan_auto;

                        if reconnected
                            || force_resync
                            || profiles_changed
                            || active_changed
                            || wc_changed
                            || fan_auto_changed
                        {
                            let next_profiles = profiles_changed
                                .then(|| (next.profile_ids.clone(), next.profile_names.clone()));
                            let next_active_idx = next.active_idx;
                            let next_active_name = next.active_name.clone();
                            let next_wc_supported = next.wc_supported.unwrap_or(false);
                            let next_wc_enabled = next.wc_enabled.unwrap_or(false);
                            let next_wc_connected = next.wc_connected.unwrap_or(false);
                            match update_tray_bounded(&handle, &shutdown_rx, move |tray| {
                                if reconnected || force_resync {
                                    tray.set_daemon_connected(true);
                                }
                                if let Some((profile_ids, profiles)) = next_profiles {
                                    tray.set_profiles_with_ids(
                                        profile_ids,
                                        profiles,
                                        next_active_idx,
                                        next_active_name,
                                    );
                                } else if active_changed {
                                    tray.set_active_profile(next_active_idx, next_active_name);
                                }
                                if reconnected || fan_auto_changed {
                                    tray.set_fan_auto(next_fan_auto);
                                }
                                if wc_changed {
                                    tray.set_water_cooler_supported(next_wc_supported);
                                    tray.set_water_cooler_enabled(next_wc_enabled);
                                    tray.set_water_cooler_connected(next_wc_connected);
                                }
                            })
                            .await
                            {
                                TrayUpdateOutcome::Updated => {
                                    tray_dirty = false;
                                }
                                TrayUpdateOutcome::Closed => {
                                    warn!("Tray handle closed during atomic snapshot update");
                                }
                                TrayUpdateOutcome::TimedOut => {
                                    tray_dirty = true;
                                    warn!("Timed out during atomic snapshot tray update");
                                }
                                TrayUpdateOutcome::Shutdown => {
                                    break;
                                }
                            }
                        }
                        let want_slow = connected
                            && !tray_dirty
                            && profile_stream.is_some()
                            && wc_stream.is_some()
                            && owner_stream.is_some();
                        if reconnected {
                            disconnected_backoff = DISCONNECTED_REFRESH_INITIAL;
                        }
                        if want_slow != slow_refresh {
                            slow_refresh = want_slow;
                            refresh = if slow_refresh {
                                make_refresh_interval(true)
                            } else {
                                make_refresh_interval_with_period(disconnected_backoff)
                            };
                        }
                        state = next;
                        write_tasks.note_snapshot_refresh();
                    }
                    Err(SnapshotError::Shutdown) => {
                        break;
                    }
                    Err(SnapshotError::Unauthorized) => {
                        warn!("uccd snapshot incomplete or unauthorized; preserving state");
                    }
                    Err(SnapshotError::Transient(err)) => {
                        warn!(
                            "Transient uccd snapshot error; keeping connection and in-flight writes: {err}"
                        );
                    }
                    Err(SnapshotError::ServiceAbsent(err)) => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        mark_service_absent!(err);
                    }
                    Err(SnapshotError::Disconnected(err)) => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        mark_disconnected!(err);
                    }
                }
            } else if connected {
                mark_disconnected!("connection closed");
            }
        }};
    }

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let mut loop_stop_rx = shutdown_rx.clone();
        tokio::select! {
            biased;
            _ = loop_stop_rx.wait_for(|&stop| stop) => {
                break;
            }
            Some(joined) = write_tasks.join_next(), if !write_tasks.is_empty() => {
                let (category, generation, outcome) = match joined {
                    Ok(item) => item,
                    Err(err) => {
                        if !err.is_cancelled() {
                            warn!("Background write RPC task failed: {err}");
                        }
                        continue;
                    }
                };
                let completion_status = write_tasks.accept_completion_checked(category, generation);
                if completion_status == WriteCompletionStatus::Ignored {
                    continue;
                }
                if !connected {
                    continue;
                }
                if completion_status == WriteCompletionStatus::Stale {
                    match outcome {
                        WriteRpcOutcome::SelectProfile { id, res } => match res {
                            None => break,
                            Some(Ok(true)) => {
                                info!(
                                    "SelectProfile({id}) completed after newer snapshot; refreshing from daemon"
                                );
                                refresh_from_proxy!();
                            }
                            Some(Ok(false)) => {
                                warn!("Stale SelectProfile({id}) rejected; preserving newer snapshot");
                            }
                            Some(Err(err)) => {
                                warn!("Stale SelectProfile({id}) failed: {err}");
                                if is_transport_disconnect_error(&err) {
                                    mark_disconnected!(err);
                                } else if is_service_absent_error(&err) {
                                    mark_service_absent!(err);
                                }
                            }
                        },
                        WriteRpcOutcome::ToggleFanAuto { res, .. } => match res {
                            None => break,
                            Some(Ok(true)) => {
                                info!(
                                    "ToggleFanAuto completed after newer snapshot; refreshing from daemon"
                                );
                                refresh_from_proxy!();
                            }
                            Some(Ok(false)) => {
                                warn!("Stale ToggleFanAuto rejected; preserving newer snapshot");
                            }
                            Some(Err(err)) => {
                                warn!("Stale ToggleFanAuto failed: {err}");
                                if is_transport_disconnect_error(&err) {
                                    mark_disconnected!(err);
                                } else if is_service_absent_error(&err) {
                                    mark_service_absent!(err);
                                }
                            }
                        },
                        WriteRpcOutcome::ToggleWaterCooler { target, res, .. } => match res {
                            None => break,
                            Some(Ok(true)) => {
                                info!(
                                    "ToggleWaterCooler({target}) completed after newer snapshot; skipping stale readback and refreshing"
                                );
                                refresh_from_proxy!();
                            }
                            Some(Ok(false)) => {
                                warn!(
                                    "Stale EnableWaterCooler({target}) rejected; preserving newer snapshot"
                                );
                            }
                            Some(Err(err)) => {
                                warn!("Stale EnableWaterCooler({target}) failed: {err}");
                                if is_transport_disconnect_error(&err) {
                                    mark_disconnected!(err);
                                } else if is_service_absent_error(&err) {
                                    mark_service_absent!(err);
                                }
                            }
                        },
                    }
                    continue;
                }
                match outcome {
                    WriteRpcOutcome::SelectProfile { id, res } => {
                        if !id.is_empty() {
                            match res {
                                None => break,
                                Some(Ok(true)) => {
                                    if let Some(resolved_idx) =
                                        state.profile_ids.iter().position(|pid| pid == &id)
                                    {
                                        let resolved_name =
                                            state.profile_names.get(resolved_idx).cloned();
                                        state.active_ok = true;
                                        state.active_id = Some(id);
                                        state.active_name = resolved_name.clone();
                                        state.active_idx = Some(resolved_idx);
                                        fan_auto = true;
                                        match update_tray_bounded(
                                            &handle,
                                            &shutdown_rx,
                                            move |tray| {
                                                tray.set_active_profile(
                                                    Some(resolved_idx),
                                                    resolved_name,
                                                );
                                                tray.set_fan_auto(true);
                                            },
                                        )
                                        .await
                                        {
                                            TrayUpdateOutcome::Updated => {}
                                            TrayUpdateOutcome::Closed => {
                                                warn!("Tray handle closed after SelectProfile");
                                            }
                                            TrayUpdateOutcome::TimedOut => {
                                                tray_dirty = true;
                                                warn!("Timed out updating tray after SelectProfile");
                                            }
                                            TrayUpdateOutcome::Shutdown => {
                                                break;
                                            }
                                        }
                                    } else {
                                        warn!(
                                            "Selected profile {id} no longer in cached profile list; resyncing"
                                        );
                                        refresh_from_proxy!();
                                    }
                                }
                                Some(Ok(false)) => {
                                    warn!("Daemon rejected profile switch to {id}");
                                    let current_idx = state.active_idx;
                                    let current_name = state.active_name.clone();
                                    match update_tray_bounded(&handle, &shutdown_rx, move |tray| {
                                        tray.set_active_profile(current_idx, current_name);
                                    })
                                    .await
                                    {
                                        TrayUpdateOutcome::Updated => {}
                                        TrayUpdateOutcome::Closed => {
                                            warn!(
                                                "Tray handle closed while resyncing profile after rejection"
                                            );
                                        }
                                        TrayUpdateOutcome::TimedOut => {
                                            tray_dirty = true;
                                            warn!(
                                                "Timed out resyncing tray profile after rejection"
                                            );
                                        }
                                        TrayUpdateOutcome::Shutdown => {
                                            break;
                                        }
                                    }
                                }
                                Some(Err(err)) => {
                                    warn!("Failed to switch profile to {id}: {err}");
                                    if is_transport_disconnect_error(&err) {
                                        mark_disconnected!(err);
                                    } else if is_service_absent_error(&err) {
                                        mark_service_absent!(err);
                                    } else {
                                        let current_idx = state.active_idx;
                                        let current_name = state.active_name.clone();
                                        match update_tray_bounded(
                                            &handle,
                                            &shutdown_rx,
                                            move |tray| {
                                                tray.set_active_profile(current_idx, current_name);
                                            },
                                        )
                                        .await
                                        {
                                            TrayUpdateOutcome::Updated => {}
                                            TrayUpdateOutcome::Closed => {
                                                warn!(
                                                    "Tray handle closed while resyncing profile after error"
                                                );
                                            }
                                            TrayUpdateOutcome::TimedOut => {
                                                tray_dirty = true;
                                                warn!(
                                                    "Timed out resyncing tray profile after error"
                                                );
                                            }
                                            TrayUpdateOutcome::Shutdown => {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    WriteRpcOutcome::ToggleFanAuto { target_fan_auto, res } => {
                        match res {
                            None => break,
                            Some(Ok(true)) => {
                                fan_auto = target_fan_auto;
                                let next_fan_auto = fan_auto;
                                match update_tray_bounded(&handle, &shutdown_rx, move |tray| {
                                    tray.set_fan_auto(next_fan_auto);
                                })
                                .await
                                {
                                    TrayUpdateOutcome::Updated => {}
                                    TrayUpdateOutcome::Closed => {
                                        warn!("Tray handle closed after ToggleFanAuto");
                                    }
                                    TrayUpdateOutcome::TimedOut => {
                                        tray_dirty = true;
                                        warn!("Timed out updating tray after ToggleFanAuto");
                                    }
                                    TrayUpdateOutcome::Shutdown => break,
                                }
                            }
                            Some(Ok(false)) => {
                                warn!("Daemon rejected fan Auto/Max toggle");
                                let current_fan_auto = fan_auto;
                                match update_tray_bounded(&handle, &shutdown_rx, move |tray| {
                                    tray.set_fan_auto(current_fan_auto);
                                })
                                .await
                                {
                                    TrayUpdateOutcome::Updated => {}
                                    TrayUpdateOutcome::Closed => {
                                        warn!("Tray handle closed while resyncing fan_auto after rejection");
                                    }
                                    TrayUpdateOutcome::TimedOut => {
                                        tray_dirty = true;
                                        warn!("Timed out resyncing tray fan_auto after rejection");
                                    }
                                    TrayUpdateOutcome::Shutdown => break,
                                }
                            }
                            Some(Err(err)) => {
                                warn!("Failed to toggle fan Auto/Max: {err}");
                                if is_transport_disconnect_error(&err) {
                                    mark_disconnected!(err);
                                } else if is_service_absent_error(&err) {
                                    mark_service_absent!(err);
                                } else {
                                    let current_fan_auto = fan_auto;
                                    match update_tray_bounded(&handle, &shutdown_rx, move |tray| {
                                        tray.set_fan_auto(current_fan_auto);
                                    })
                                    .await
                                    {
                                        TrayUpdateOutcome::Updated => {}
                                        TrayUpdateOutcome::Closed => {
                                            warn!("Tray handle closed while resyncing fan_auto after error");
                                        }
                                        TrayUpdateOutcome::TimedOut => {
                                            tray_dirty = true;
                                            warn!("Timed out resyncing tray fan_auto after error");
                                        }
                                        TrayUpdateOutcome::Shutdown => break,
                                    }
                                }
                            }
                        }
                    }
                    WriteRpcOutcome::ToggleWaterCooler {
                        target,
                        res,
                        readback,
                        readback_err,
                    } => {
                        match res {
                            None => break,
                            Some(Ok(true)) => {
                                let (enabled, wc_conn) = readback.unwrap_or((
                                    target,
                                    target && state.wc_connected.unwrap_or(false),
                                ));
                                state.wc_enabled = Some(enabled);
                                state.wc_connected = Some(wc_conn);
                                match update_tray_bounded(&handle, &shutdown_rx, move |tray| {
                                    tray.set_water_cooler_enabled(enabled);
                                    tray.set_water_cooler_connected(wc_conn);
                                })
                                .await
                                {
                                    TrayUpdateOutcome::Updated => {}
                                    TrayUpdateOutcome::Closed => {
                                        warn!("Tray handle closed after ToggleWaterCooler");
                                    }
                                    TrayUpdateOutcome::TimedOut => {
                                        tray_dirty = true;
                                        warn!("Timed out updating tray after ToggleWaterCooler");
                                    }
                                    TrayUpdateOutcome::Shutdown => break,
                                }
                                if readback_err.is_some() {
                                    refresh_from_proxy!();
                                }
                            }
                            Some(Ok(false)) => {
                                warn!("Daemon rejected EnableWaterCooler({target})");
                                let enabled = state.wc_enabled.unwrap_or(false);
                                let wc_conn = state.wc_connected.unwrap_or(false);
                                match update_tray_bounded(&handle, &shutdown_rx, move |tray| {
                                    tray.set_water_cooler_enabled(enabled);
                                    tray.set_water_cooler_connected(wc_conn);
                                })
                                .await
                                {
                                    TrayUpdateOutcome::Updated => {}
                                    TrayUpdateOutcome::Closed => {
                                        warn!("Tray handle closed while resyncing water cooler after rejection");
                                    }
                                    TrayUpdateOutcome::TimedOut => {
                                        tray_dirty = true;
                                        warn!("Timed out resyncing tray water cooler after rejection");
                                    }
                                    TrayUpdateOutcome::Shutdown => break,
                                }
                            }
                            Some(Err(err)) => {
                                warn!("Failed to toggle EnableWaterCooler({target}): {err}");
                                if is_transport_disconnect_error(&err) {
                                    mark_disconnected!(err);
                                } else if is_service_absent_error(&err) {
                                    mark_service_absent!(err);
                                } else {
                                    let enabled = state.wc_enabled.unwrap_or(false);
                                    let wc_conn = state.wc_connected.unwrap_or(false);
                                    match update_tray_bounded(&handle, &shutdown_rx, move |tray| {
                                        tray.set_water_cooler_enabled(enabled);
                                        tray.set_water_cooler_connected(wc_conn);
                                    })
                                    .await
                                    {
                                        TrayUpdateOutcome::Updated => {}
                                        TrayUpdateOutcome::Closed => {
                                            warn!("Tray handle closed while resyncing water cooler after error");
                                        }
                                        TrayUpdateOutcome::TimedOut => {
                                            tray_dirty = true;
                                            warn!("Timed out resyncing tray water cooler after error");
                                        }
                                        TrayUpdateOutcome::Shutdown => break,
                                    }
                                }
                            }
                        }
                    }
                }
            }
            owner_evt = next_optional_stream(&mut owner_stream) => {
                match owner_evt {
                    None => {
                        mark_disconnected!("uccd owner-change stream terminated");
                    }
                    Some(None) => {
                        mark_service_absent!("uccd D-Bus owner disappeared");
                    }
                    Some(Some(new_owner)) => {
                        owner_lookup_pending = false;
                        let new_name = new_owner.as_str();
                        if uccd_owner.is_none() {
                            uccd_owner = Some(new_name.to_string());
                            if !connected {
                                info!("uccd D-Bus owner appeared ({new_name}); refreshing snapshot");
                                snapshot_cache.clear();
                                refresh_from_proxy!();
                            }
                        } else if uccd_owner.as_deref() != Some(new_name) {
                            info!("uccd D-Bus owner changed to {new_name}; refreshing snapshot");
                            write_tasks.abort_all().await;
                            uccd_owner = Some(new_name.to_string());
                            snapshot_cache.clear();
                            refresh_from_proxy!();
                        }
                    }
                }
            }
            sig_opt = next_optional_stream(&mut profile_stream) => {
                if sig_opt.is_some() {
                    refresh_from_proxy!();
                } else {
                    mark_disconnected!("uccd ProfileChanged signal stream ended");
                }
            }
            sig_opt = next_optional_stream(&mut wc_stream) => {
                if sig_opt.is_some() {
                    refresh_from_proxy!();
                } else {
                    mark_disconnected!("uccd WaterCoolerStatusChanged signal stream ended");
                }
            }
            _ = refresh.tick() => {
                ucc_desktop::drain_finished_children();
                if conn_pair.is_none() {
                    let mut inner_stop_rx = shutdown_rx.clone();
                    conn_pair = tokio::select! {
                        biased;
                        _ = inner_stop_rx.wait_for(|&stop| stop) => break,
                        res = tokio::time::timeout(rpc_timeout_duration(), connect_uccd()) => match res {
                            Ok(Ok(pair)) => Some(pair),
                            Ok(Err(err)) => {
                                tracing::debug!(error = %err, "Failed to reconnect to uccd");
                                None
                            }
                            Err(_) => {
                                tracing::debug!("Timed out reconnecting to uccd");
                                None
                            }
                        }
                    };
                    if let Some((ref conn, ref proxy)) = conn_pair {
                        disconnected_backoff = DISCONNECTED_REFRESH_INITIAL;
                        snapshot_cache.clear();
                        subscribe_uccd_signals!(conn, proxy, break);
                    } else {
                        disconnected_backoff = disconnected_backoff
                            .saturating_mul(2)
                            .min(DISCONNECTED_REFRESH_MAX);
                        refresh = make_refresh_interval_with_period(disconnected_backoff);
                    }
                } else if profile_stream.is_none() || wc_stream.is_none() || owner_stream.is_none() {
                    if let Some((ref conn, ref proxy)) = conn_pair {
                        subscribe_uccd_signals!(conn, proxy, break);
                    }
                } else if !connected && uccd_owner.is_none() && owner_lookup_pending {
                    if let Some((ref conn, ref proxy)) = conn_pair {
                        match resolve_bus_name_owner(
                            conn,
                            proxy.inner().destination().clone(),
                            &shutdown_rx,
                        )
                        .await
                        {
                            None => break,
                            Some(BusNameOwnerLookup::Owned(owner)) => {
                                uccd_owner = Some(owner);
                                owner_lookup_pending = false;
                            }
                            Some(BusNameOwnerLookup::NoOwner) => {
                                owner_lookup_pending = false;
                            }
                            Some(BusNameOwnerLookup::Error) => {
                                owner_lookup_pending = true;
                            }
                        }
                    }
                }
                if conn_pair.is_some() && (connected || uccd_owner.is_some()) {
                    refresh_from_proxy!();
                } else if tray_dirty {
                    mark_service_absent!("retrying stale disconnected tray state");
                }
            }
            action = rx.recv() => {
                let Some(action) = action else {
                    info!("Tray action channel closed; exiting tray event loop");
                    break;
                };
                match action {
                    TrayAction::OpenGui(token) => {
                        if let Some(prev) = open_gui_task.take() {
                            prev.abort();
                            if let Err(err) = prev.await {
                                if err.is_panic() {
                                    warn!(error = %err, "Previous OpenGui task panicked");
                                }
                            }
                        }
                        let mut open_stop_rx = shutdown_rx.clone();
                        open_gui_task = Some(tokio::spawn(async move {
                            let outer_timeout = rpc_timeout_duration()
                                .saturating_add(Duration::from_secs(2))
                                .max(
                                    GUI_DBUS_ACTIVATION_TIMEOUT
                                        .saturating_add(Duration::from_secs(2)),
                                );
                            let res = tokio::select! {
                                biased;
                                _ = open_stop_rx.wait_for(|&stop| stop) => return,
                                r = tokio::time::timeout(
                                    outer_timeout,
                                    activate_or_launch_gui(token.as_deref(), preview),
                                ) => r,
                            };
                            match res {
                                Ok(Ok(())) => {}
                                Ok(Err(err)) => {
                                    warn!("Failed to activate or launch ucc-ui: {err}");
                                }
                                Err(_) => {
                                    warn!("Timed out activating or launching ucc-ui");
                                }
                            }
                        }));
                    }
                    TrayAction::SelectProfile(id) => {
                        if preview {
                            warn!("Ignoring SelectProfile in preview mode");
                            continue;
                        }
                        let Some((_, ref proxy)) = (if connected { conn_pair.as_ref() } else { None }) else {
                            warn!("Ignoring SelectProfile while uccd is disconnected");
                            continue;
                        };
                        if state.profile_ids.iter().any(|known| known == &id) {
                            let task_proxy = proxy.clone();
                            let task_shutdown = shutdown_rx.clone();
                            write_tasks.spawn_category(WriteCategory::Profile, async move {
                                let res = run_write_rpc_or_shutdown(
                                    &task_shutdown,
                                    task_proxy.set_active_profile(&id),
                                )
                                .await;
                                WriteRpcOutcome::SelectProfile { id, res }
                            });
                        }
                    }
                    TrayAction::ToggleFanAuto => {
                        if preview {
                            warn!("Ignoring ToggleFanAuto in preview mode");
                            continue;
                        }
                        let Some((_, ref proxy)) = (if connected { conn_pair.as_ref() } else { None }) else {
                            warn!("Ignoring ToggleFanAuto while uccd is disconnected");
                            continue;
                        };
                        let task_proxy = proxy.clone();
                        let task_shutdown = shutdown_rx.clone();
                        let apply_max = fan_auto;
                        let target_fan_auto = !fan_auto;
                        write_tasks.spawn_category(WriteCategory::Fan, async move {
                            let res = if apply_max {
                                run_write_rpc_or_shutdown(
                                    &task_shutdown,
                                    task_proxy.apply_fan_profiles(MAX_FAN_CURVES_JSON),
                                )
                                .await
                            } else {
                                run_write_rpc_or_shutdown(
                                    &task_shutdown,
                                    task_proxy.revert_fan_profiles(),
                                )
                                .await
                            };
                            WriteRpcOutcome::ToggleFanAuto {
                                target_fan_auto,
                                res,
                            }
                        });
                    }
                    TrayAction::ToggleWaterCooler => {
                        if preview {
                            warn!("Ignoring ToggleWaterCooler in preview mode");
                            continue;
                        }
                        if !state.wc_supported.unwrap_or(false) {
                            warn!("Ignoring ToggleWaterCooler on unsupported hardware");
                            continue;
                        }
                        let Some((_, ref proxy)) = (if connected { conn_pair.as_ref() } else { None }) else {
                            warn!("Ignoring ToggleWaterCooler while uccd is disconnected");
                            continue;
                        };
                        let target = next_wc_toggle_target(&state);
                        let task_proxy = proxy.clone();
                        let task_read_sem = Arc::clone(&read_sem);
                        let task_shutdown = shutdown_rx.clone();
                        let fallback_connected = target && state.wc_connected.unwrap_or(false);
                        write_tasks.spawn_category(WriteCategory::WaterCooler, async move {
                            let res = run_write_rpc_or_shutdown(
                                &task_shutdown,
                                task_proxy.enable_water_cooler(target),
                            )
                            .await;
                            let mut readback_err: Option<String> = None;
                            let readback = if matches!(res, Some(Ok(true))) {
                                let (enabled_res, conn_res) = tokio::join!(
                                    run_read_rpc_or_shutdown(
                                        &task_read_sem,
                                        &task_shutdown,
                                        task_proxy.is_water_cooler_enabled(),
                                    ),
                                    run_read_rpc_or_shutdown(
                                        &task_read_sem,
                                        &task_shutdown,
                                        task_proxy.get_water_cooler_connected(),
                                    ),
                                );
                                let enabled = match enabled_res {
                                    None => {
                                        return WriteRpcOutcome::ToggleWaterCooler {
                                            target,
                                            res: None,
                                            readback: None,
                                            readback_err: None,
                                        };
                                    }
                                    Some(Ok(v)) => v,
                                    Some(Err(err)) => {
                                        warn!("Water cooler enabled readback failed: {err}");
                                        readback_err = Some(err);
                                        target
                                    }
                                };
                                let wc_conn = match conn_res {
                                    None => {
                                        return WriteRpcOutcome::ToggleWaterCooler {
                                            target,
                                            res: None,
                                            readback: None,
                                            readback_err: None,
                                        };
                                    }
                                    Some(Ok(v)) => v,
                                    Some(Err(err)) => {
                                        warn!(
                                            "Water cooler state readback failed after toggle: {err}"
                                        );
                                        if readback_err.is_none() {
                                            readback_err = Some(err);
                                        }
                                        fallback_connected
                                    }
                                };
                                Some((enabled, wc_conn))
                            } else {
                                None
                            };
                            WriteRpcOutcome::ToggleWaterCooler {
                                target,
                                res,
                                readback,
                                readback_err,
                            }
                        });
                    }
                    TrayAction::Quit => {
                        info!("Quit requested from tray menu");
                        break;
                    }
                }
            }
        }
    }

    if let Some(task) = open_gui_task.take() {
        task.abort();
        if let Err(err) = task.await {
            if err.is_panic() {
                warn!(error = %err, "OpenGui task panicked during shutdown");
            }
        }
    }
    write_tasks.abort_all().await;
    ucc_desktop::drain_gui_wait_tasks(Duration::from_secs(2)).await;
    ucc_desktop::drain_finished_children();
    if tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
        .await
        .is_err()
    {
        warn!("Timed out waiting for tray handle shutdown");
    }
    stop_shutdown_task(shutdown_task).await;
}

#[cfg(test)]
mod tests {
    use super::{
        classify_all_failed_snapshot, filter_profiles_to_bound, is_access_denied,
        is_disconnect_error, is_unauthorized_empty_snapshot, merge_snapshot, next_wc_toggle_target,
        parse_bound_profile_ids, parse_clamped_timeout_ms, parse_env_bool, parse_preview_env,
        resolve_uccd_dbus_target, run_read_rpc_raw_with_timeout_or_shutdown,
        should_reset_fan_auto_on_snapshot, DaemonSnapshot, RpcError, SnapshotError, WriteCategory,
        WriteCompletionStatus, WriteRpcOutcome, WriteTaskTracker, DEFAULT_READ_RPC_TIMEOUT,
        DEFAULT_WRITE_RPC_TIMEOUT, MAX_CONCURRENT_READ_RPCS, MAX_FAN_CURVES_JSON,
        MAX_RPC_TIMEOUT_MS, MIN_RPC_TIMEOUT_MS,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{watch, Semaphore};
    use ucc_dbus::DBUS_SERVICE;
    use zbus::names::OwnedErrorName;

    #[test]
    fn filters_tray_profiles_to_bound_state_map_entries_and_active_profile() {
        let bound = parse_bound_profile_ids(
            r#"{"power_ac":"frixit-ac","power_bat":"frixit-bat","power_type_c":"frixit-type_c","power_wc":""}"#,
        );
        assert_eq!(bound, vec!["frixit-ac", "frixit-type_c", "frixit-bat"]);

        let all = vec![
            ("__quiet__".into(), "Quiet [Built-in]".into()),
            ("__office__".into(), "Office [Built-in]".into()),
            (
                "__default_custom_profile__".into(),
                "TUXEDO Defaults".into(),
            ),
            ("frixit-ac".into(), "max perfomance".into()),
            ("frixit-bat".into(), "powersave".into()),
            ("frixit-type_c".into(), "type c".into()),
        ];

        let filtered = filter_profiles_to_bound(all.clone(), &bound, Some("frixit-ac"));
        assert_eq!(
            filtered,
            vec![
                ("frixit-ac".into(), "max perfomance".into()),
                ("frixit-bat".into(), "powersave".into()),
                ("frixit-type_c".into(), "type c".into()),
            ]
        );

        let fallback = filter_profiles_to_bound(all.clone(), &[], None);
        assert_eq!(fallback, all);
    }

    #[test]
    fn ta_10_max_fan_curves_json_contains_valid_100_percent_curves() {
        let val: serde_json::Value = serde_json::from_str(MAX_FAN_CURVES_JSON).unwrap();
        for key in ["cpu", "gpu", "waterCoolerFan"] {
            let pts = val[key].as_array().expect("fan curve array present");
            assert!(pts.len() >= 2);
            assert!(pts.iter().all(|pt| pt["speed"].as_u64() == Some(100)));
        }
    }

    #[test]
    fn ta_11_wc_toggle_targets_enabled_flag_not_connected_state() {
        let scanning = DaemonSnapshot {
            wc_enabled: Some(true),
            wc_connected: Some(false),
            ..Default::default()
        };
        assert!(
            !next_wc_toggle_target(&scanning),
            "clicking Water Cooler while enabled & searching must toggle enabled -> false"
        );
        let disabled = DaemonSnapshot {
            wc_enabled: Some(false),
            wc_connected: Some(false),
            ..Default::default()
        };
        assert!(next_wc_toggle_target(&disabled));
    }

    #[test]
    fn reconnect_always_resets_fan_auto() {
        assert!(should_reset_fan_auto_on_snapshot(true, false, false));
        assert!(should_reset_fan_auto_on_snapshot(false, true, false));
        assert!(should_reset_fan_auto_on_snapshot(false, false, true));
        assert!(!should_reset_fan_auto_on_snapshot(false, false, false));
    }

    #[test]
    fn default_rpc_timeouts_are_12s_read_and_45s_write() {
        assert_eq!(DEFAULT_READ_RPC_TIMEOUT, Duration::from_secs(12));
        assert_eq!(DEFAULT_WRITE_RPC_TIMEOUT, Duration::from_secs(45));
    }

    #[test]
    fn uccd_dbus_env_parsing_handles_booleans_trimming_and_session_override() {
        assert_eq!(parse_env_bool("1"), Some(true));
        assert_eq!(parse_env_bool("TRUE"), Some(true));
        assert_eq!(parse_env_bool(" yes "), Some(true));
        assert_eq!(parse_env_bool("On"), Some(true));
        assert_eq!(parse_env_bool("0"), Some(false));
        assert_eq!(parse_env_bool("false"), Some(false));
        assert_eq!(parse_env_bool("NO"), Some(false));
        assert_eq!(parse_env_bool(" off "), Some(false));
        assert_eq!(parse_env_bool("maybe"), None);
        assert_eq!(parse_env_bool(""), None);

        assert_eq!(
            resolve_uccd_dbus_target(None, None),
            (DBUS_SERVICE.to_string(), false)
        );
        assert_eq!(
            resolve_uccd_dbus_target(Some("   "), None),
            (DBUS_SERVICE.to_string(), false)
        );
        assert_eq!(
            resolve_uccd_dbus_target(Some(" org.test.uccd "), None),
            ("org.test.uccd".to_string(), true)
        );
        assert_eq!(
            resolve_uccd_dbus_target(Some("org.test.uccd"), Some("0")),
            ("org.test.uccd".to_string(), false)
        );
        assert_eq!(
            resolve_uccd_dbus_target(Some("org.test.uccd"), Some("false")),
            ("org.test.uccd".to_string(), false)
        );
        assert_eq!(
            resolve_uccd_dbus_target(None, Some("1")),
            (DBUS_SERVICE.to_string(), true)
        );
        assert_eq!(
            resolve_uccd_dbus_target(None, Some("0")),
            (DBUS_SERVICE.to_string(), false)
        );
    }

    #[test]
    fn empty_list_and_missing_active_id_is_treated_as_unauthorized_read() {
        assert!(is_unauthorized_empty_snapshot(true, None));
        assert!(!is_unauthorized_empty_snapshot(true, Some("office")));
        assert!(!is_unauthorized_empty_snapshot(false, None));
        assert!(!is_unauthorized_empty_snapshot(false, Some("office")));
    }

    #[test]
    fn disconnect_error_classification_ignores_timeouts_and_generic_failures() {
        assert!(!is_disconnect_error(&RpcError::Timeout));
        assert!(!is_disconnect_error(&RpcError::Dbus(zbus::Error::Failure(
            "transient".to_string()
        ))));
        assert!(is_disconnect_error(&RpcError::Dbus(
            zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "closed",
            )))
        )));
    }

    #[test]
    fn partial_snapshot_merge_preserves_valid_active_id_when_profiles_incomplete() {
        let prev = DaemonSnapshot {
            profile_ids: vec!["office".into(), "gaming".into()],
            profile_names: vec!["Office".into(), "Gaming".into()],
            profiles_complete: true,
            active_ok: true,
            active_id: Some("office".into()),
            active_name: Some("Office".into()),
            active_idx: Some(0),
            wc_supported: Some(true),
            wc_enabled: Some(false),
            wc_connected: Some(false),
            fan_auto: None,
        };
        let partial = DaemonSnapshot {
            profile_ids: vec![],
            profile_names: vec![],
            profiles_complete: false,
            active_ok: true,
            active_id: Some("gaming".into()),
            active_name: Some("Gaming".into()),
            active_idx: None,
            wc_supported: None,
            wc_enabled: None,
            wc_connected: None,
            fan_auto: None,
        };
        let merged = merge_snapshot(&prev, partial);
        assert_eq!(merged.profile_ids, prev.profile_ids);
        assert_eq!(merged.profile_names, prev.profile_names);
        assert_eq!(merged.active_id.as_deref(), Some("gaming"));
        assert_eq!(merged.active_idx, Some(1));
        assert_eq!(merged.wc_supported, Some(true));
    }

    #[test]
    fn r6_1_merge_snapshot_clears_active_idx_on_unapplied_and_preserves_on_rpc_error() {
        let prev = DaemonSnapshot {
            profile_ids: vec!["office".into(), "gaming".into()],
            profile_names: vec!["Office".into(), "Gaming".into()],
            profiles_complete: true,
            active_ok: true,
            active_id: Some("gaming".into()),
            active_name: Some("Gaming".into()),
            active_idx: Some(1),
            wc_supported: Some(false),
            wc_enabled: Some(false),
            wc_connected: Some(false),
            fan_auto: Some(true),
        };

        // 1. Daemon reports active_ok = true with active_id = "unapplied" -> clears stale active_idx.
        let unapplied_next = DaemonSnapshot {
            profile_ids: vec!["office".into(), "gaming".into()],
            profile_names: vec!["Office".into(), "Gaming".into()],
            profiles_complete: true,
            active_ok: true,
            active_id: Some("unapplied".into()),
            active_name: Some("Hardware Baseline (Unapplied)".into()),
            active_idx: None,
            wc_supported: Some(false),
            wc_enabled: Some(false),
            wc_connected: Some(false),
            fan_auto: Some(true),
        };
        let merged_unapplied = merge_snapshot(&prev, unapplied_next);
        assert_eq!(merged_unapplied.active_idx, None);
        assert_eq!(merged_unapplied.active_id.as_deref(), Some("unapplied"));
        assert_eq!(
            merged_unapplied.active_name.as_deref(),
            Some("Hardware Baseline (Unapplied)")
        );

        // Verify tray rendering from the merged unapplied snapshot.
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let (quit_tx, _quit_rx) = watch::channel(false);
        let tray = ucc_desktop::tray::UccTray::new_bounded_with_quit(
            merged_unapplied.profile_names.clone(),
            merged_unapplied.active_idx,
            true,
            tx,
            quit_tx,
        )
        .with_active_profile_label(merged_unapplied.active_name.clone());
        let tooltip = ksni::Tray::tool_tip(&tray);
        assert!(tooltip
            .description
            .contains("Profile: Hardware Baseline (Unapplied)"));
        assert!(!tooltip.description.contains("Office"));
        let radio = ksni::Tray::menu(&tray)
            .into_iter()
            .find_map(|item| match item {
                ksni::MenuItem::RadioGroup(rg) => Some(rg),
                _ => None,
            })
            .expect("RadioGroup must exist");
        assert_eq!(radio.selected, ucc_desktop::tray::NO_ACTIVE_PROFILE);
        assert!(radio.selected >= radio.options.len());

        // 2. RPC error (active_ok = false) -> preserves previous active_idx and active_name.
        let rpc_err_next = DaemonSnapshot {
            profile_ids: vec!["office".into(), "gaming".into()],
            profile_names: vec!["Office".into(), "Gaming".into()],
            profiles_complete: true,
            active_ok: false,
            active_id: None,
            active_name: None,
            active_idx: None,
            wc_supported: Some(false),
            wc_enabled: Some(false),
            wc_connected: Some(false),
            fan_auto: Some(true),
        };
        let merged_err = merge_snapshot(&prev, rpc_err_next);
        assert_eq!(merged_err.active_idx, Some(1));
        assert_eq!(merged_err.active_id.as_deref(), Some("gaming"));
        assert_eq!(merged_err.active_name.as_deref(), Some("Gaming"));
    }

    #[tokio::test]
    async fn write_task_tracker_aborts_same_category_and_fan_on_profile_switch() {
        let mut tracker = WriteTaskTracker::new();
        let gen1 = tracker.spawn_category(WriteCategory::Fan, async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            WriteRpcOutcome::ToggleFanAuto {
                target_fan_auto: false,
                res: Some(Ok(true)),
            }
        });
        let gen2 = tracker.spawn_category(WriteCategory::Profile, async {
            WriteRpcOutcome::SelectProfile {
                id: "gaming".into(),
                res: Some(Ok(true)),
            }
        });

        assert!(!tracker.accept_completion(WriteCategory::Fan, gen1));

        let mut saw_profile = false;
        while let Some(joined) = tracker.join_next().await {
            if let Ok((cat, gen, WriteRpcOutcome::SelectProfile { id, .. })) = joined {
                assert_eq!(cat, WriteCategory::Profile);
                assert_eq!(gen, gen2);
                assert_eq!(id, "gaming");
                assert!(tracker.accept_completion(cat, gen));
                saw_profile = true;
            }
        }
        assert!(saw_profile);
    }

    #[tokio::test]
    async fn write_task_tracker_marks_completion_stale_after_snapshot_refresh() {
        let mut tracker = WriteTaskTracker::new();
        let wc_gen = tracker.spawn_category(WriteCategory::WaterCooler, async {
            WriteRpcOutcome::ToggleWaterCooler {
                target: true,
                res: Some(Ok(true)),
                readback: Some((true, false)),
                readback_err: None,
            }
        });

        // Incoming D-Bus signal triggers a fresher snapshot before write_task finishes.
        tracker.note_snapshot_refresh();

        let joined = tracker
            .join_next()
            .await
            .expect("task present")
            .expect("task joined");
        assert_eq!(joined.0, WriteCategory::WaterCooler);
        assert_eq!(joined.1, wc_gen);
        assert_eq!(
            tracker.accept_completion_checked(joined.0, joined.1),
            WriteCompletionStatus::Stale
        );

        // A new task spawned after the refresh completes as Fresh.
        let fan_gen = tracker.spawn_category(WriteCategory::Fan, async {
            WriteRpcOutcome::ToggleFanAuto {
                target_fan_auto: false,
                res: Some(Ok(true)),
            }
        });
        let joined2 = tracker
            .join_next()
            .await
            .expect("task present")
            .expect("task joined");
        assert_eq!(joined2.1, fan_gen);
        assert_eq!(
            tracker.accept_completion_checked(joined2.0, joined2.1),
            WriteCompletionStatus::Fresh
        );
    }

    #[test]
    fn timeout_parser_clamps_extreme_values_without_instant_overflow() {
        assert_eq!(
            parse_clamped_timeout_ms(Some("0"), DEFAULT_READ_RPC_TIMEOUT),
            Duration::from_millis(MIN_RPC_TIMEOUT_MS)
        );
        assert_eq!(
            parse_clamped_timeout_ms(Some(&u64::MAX.to_string()), DEFAULT_WRITE_RPC_TIMEOUT),
            Duration::from_millis(MAX_RPC_TIMEOUT_MS)
        );
        assert_eq!(
            parse_clamped_timeout_ms(Some("not-a-number"), DEFAULT_READ_RPC_TIMEOUT),
            DEFAULT_READ_RPC_TIMEOUT
        );
        let max_dur =
            parse_clamped_timeout_ms(Some(&u64::MAX.to_string()), DEFAULT_READ_RPC_TIMEOUT);
        assert!(tokio::time::Instant::now()
            .checked_add(max_dur.saturating_add(Duration::from_secs(2)))
            .is_some());
    }

    #[test]
    fn access_denied_classification_covers_dbus_polkit_suffix_and_fdo_variants() {
        let dummy_msg = zbus::Message::method_call("/com/uniwill/uccd", "GetSettingsJSON")
            .unwrap()
            .build(&())
            .unwrap();

        for name in [
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.PolicyKit1.Error.NotAuthorized",
            "com.uniwill.uccd.Error.AccessDenied",
        ] {
            let err = RpcError::Dbus(zbus::Error::MethodError(
                OwnedErrorName::try_from(name).unwrap(),
                Some("denied".to_string()),
                dummy_msg.clone(),
            ));
            assert!(is_access_denied(&err), "expected access denied for {name}");
        }

        let fdo_denied = RpcError::Dbus(zbus::Error::FDO(Box::new(
            zbus::fdo::Error::AccessDenied("Polkit denied".to_string()),
        )));
        assert!(is_access_denied(&fdo_denied));

        assert!(!is_access_denied(&RpcError::Timeout));
        assert!(!is_access_denied(&RpcError::Dbus(zbus::Error::Failure(
            "transient".to_string()
        ))));
        let svc_unknown = RpcError::Dbus(zbus::Error::MethodError(
            OwnedErrorName::try_from("org.freedesktop.DBus.Error.ServiceUnknown").unwrap(),
            None,
            dummy_msg,
        ));
        assert!(!is_access_denied(&svc_unknown));
        let fdo_failed = RpcError::Dbus(zbus::Error::FDO(Box::new(zbus::fdo::Error::Failed(
            "generic".to_string(),
        ))));
        assert!(!is_access_denied(&fdo_failed));

        assert_eq!(
            classify_all_failed_snapshot(false, true, Some("AccessDenied".to_string())),
            SnapshotError::Unauthorized
        );
        assert_eq!(
            classify_all_failed_snapshot(true, false, Some("ServiceUnknown".to_string())),
            SnapshotError::Disconnected("ServiceUnknown".to_string())
        );
        assert_eq!(
            classify_all_failed_snapshot(false, false, Some("timeout".to_string())),
            SnapshotError::Transient("timeout".to_string())
        );
    }

    #[test]
    fn preview_env_parsing_uses_parse_env_bool_consistently() {
        for truthy in ["1", " 1 ", "true", "TRUE", "yes", "Yes", "on", " ON "] {
            assert!(
                parse_preview_env(Some(truthy)),
                "expected UCC_PREVIEW={truthy:?} to enable preview"
            );
        }
        for falsy in [
            "0", "false", "FALSE", "no", "off", " OFF ", "", "   ", "maybe",
        ] {
            assert!(
                !parse_preview_env(Some(falsy)),
                "expected UCC_PREVIEW={falsy:?} not to enable preview"
            );
        }
        assert!(!parse_preview_env(None));
    }

    #[tokio::test]
    async fn read_rpc_semaphore_bounds_concurrency_below_daemon_limit() {
        assert_eq!(MAX_CONCURRENT_READ_RPCS, 6);
        const {
            assert!(MAX_CONCURRENT_READ_RPCS < 8);
        }

        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_READ_RPCS));
        assert_eq!(sem.available_permits(), 6);
        let mut permits = Vec::new();
        for _ in 0..MAX_CONCURRENT_READ_RPCS {
            permits.push(sem.try_acquire().expect("permit available"));
        }
        assert!(sem.try_acquire().is_err(), "7th permit must block");
        drop(permits);
        assert_eq!(sem.available_permits(), 6);

        let (_tx, shutdown_rx) = watch::channel(false);
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));

        let make_call = |id: usize| {
            let sem = Arc::clone(&sem);
            let shutdown_rx = shutdown_rx.clone();
            let in_flight = Arc::clone(&in_flight);
            let max_in_flight = Arc::clone(&max_in_flight);
            async move {
                run_read_rpc_raw_with_timeout_or_shutdown(
                    &sem,
                    &shutdown_rx,
                    Duration::from_secs(2),
                    async move {
                        let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(cur, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        Ok(id)
                    },
                )
                .await
            }
        };

        let results = tokio::join!(
            make_call(0),
            make_call(1),
            make_call(2),
            make_call(3),
            make_call(4),
            make_call(5),
            make_call(6),
            make_call(7),
        );
        let vals = [
            results.0, results.1, results.2, results.3, results.4, results.5, results.6, results.7,
        ];
        for (idx, res) in vals.into_iter().enumerate() {
            assert!(matches!(res, Some(Ok(v)) if v == idx));
        }
        assert_eq!(in_flight.load(Ordering::SeqCst), 0);
        assert!(
            max_in_flight.load(Ordering::SeqCst) <= MAX_CONCURRENT_READ_RPCS,
            "observed {} concurrent reads, limit is {}",
            max_in_flight.load(Ordering::SeqCst),
            MAX_CONCURRENT_READ_RPCS
        );
        assert_eq!(sem.available_permits(), MAX_CONCURRENT_READ_RPCS);
    }

    #[test]
    fn parse_profiles_json_tolerates_non_object_entries_and_non_string_fields() {
        let raw = r#"[
            null,
            42,
            "not-an-object",
            ["nested"],
            {"id": 123, "name": "NumericId"},
            {"id": "", "name": "EmptyId"},
            {"id": "p1", "name": 999},
            {"id": "p2", "name": {"nested": true}},
            {"id": "p3", "name": "Gaming"},
            {"id": "p3", "name": "Duplicate"}
        ]"#;
        let mut out = Vec::new();
        super::parse_profiles_json(raw, &mut out);
        assert_eq!(
            out,
            vec![
                ("p1".to_string(), "p1".to_string()),
                ("p2".to_string(), "p2".to_string()),
                ("p3".to_string(), "Gaming".to_string()),
            ]
        );
    }

    #[test]
    fn parse_bound_profile_ids_tolerates_non_object_statemap_and_non_string_fields() {
        let non_obj_statemap = r#"{
            "stateMap": 123,
            "power_ac": "ac-prof",
            "power_bat": 42,
            "power_wc": null,
            "power_type_c": "usbc-prof"
        }"#;
        assert_eq!(
            parse_bound_profile_ids(non_obj_statemap),
            vec!["ac-prof".to_string(), "usbc-prof".to_string()]
        );

        let mixed_statemap = r#"{
            "stateMap": {
                "power_ac": "ac-1",
                "power_type_c": ["bad"],
                "power_bat": true,
                "power_wc": "wc-1"
            }
        }"#;
        assert_eq!(
            parse_bound_profile_ids(mixed_statemap),
            vec!["ac-1".to_string(), "wc-1".to_string()]
        );
    }

    #[test]
    fn active_profile_id_wire_tolerates_non_string_id() {
        let parsed: super::ActiveProfileIdWire<'_> =
            serde_json::from_str(r#"{"id": 12345, "name": "Ignored"}"#).expect("lossy parse");
        assert!(parsed.id.is_none());

        let parsed_str: super::ActiveProfileIdWire<'_> =
            serde_json::from_str(r#"{"id": "gaming"}"#).expect("valid parse");
        assert_eq!(parsed_str.id.as_deref(), Some("gaming"));
    }

    #[test]
    fn resolve_fan_auto_on_snapshot_prefers_live_value_and_falls_back_for_legacy_daemon() {
        // Live daemon reporting temporary fan curves active (fan_auto = Some(false))
        // must override the reconnect reset to true.
        assert!(!super::resolve_fan_auto_on_snapshot(
            true,
            Some(false),
            true,
            false,
            false
        ));
        assert!(super::resolve_fan_auto_on_snapshot(
            false,
            Some(true),
            true,
            false,
            false
        ));
        // Live daemon change while connected propagates immediately.
        assert!(!super::resolve_fan_auto_on_snapshot(
            true,
            Some(false),
            false,
            false,
            false
        ));
        // Legacy daemon without HasTemporaryFanCurves (None) falls back to resetting
        // fan_auto to true on reconnect/profile change and preserves current state otherwise.
        assert!(super::resolve_fan_auto_on_snapshot(
            false, None, true, false, false
        ));
        assert!(super::resolve_fan_auto_on_snapshot(
            false, None, false, true, false
        ));
        assert!(!super::resolve_fan_auto_on_snapshot(
            false, None, false, false, false
        ));
    }

    #[test]
    fn unknown_method_classification_detects_dbus_and_fdo_variants() {
        let method_err = RpcError::Dbus(zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from("org.freedesktop.DBus.Error.UnknownMethod")
                .expect("valid error name"),
            Some("No such method".to_string()),
            zbus::message::Message::method_call("/", "Test")
                .unwrap()
                .build(&())
                .unwrap(),
        ));
        assert!(super::is_unknown_method(&method_err));
        assert!(super::is_unknown_method(&RpcError::Dbus(zbus::Error::FDO(
            Box::new(zbus::fdo::Error::UnknownMethod("missing".to_string()))
        ))));
        assert!(!super::is_unknown_method(&RpcError::Timeout));
        assert!(!super::is_unknown_method(&RpcError::Dbus(
            zbus::Error::FDO(Box::new(zbus::fdo::Error::AccessDenied(
                "denied".to_string()
            )))
        )));
    }

    #[tokio::test]
    async fn fetch_snapshot_reads_live_has_temporary_fan_curves_and_handles_legacy_fallback() {
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};
        use std::sync::atomic::AtomicBool;

        struct PrivateBus {
            child: Child,
            address: String,
        }
        impl Drop for PrivateBus {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        let mut bus = PrivateBus {
            child: Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed"),
            address: String::new(),
        };
        let stdout = bus.child.stdout.take().expect("stdout");
        let line = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut line = String::new();
                BufReader::new(stdout)
                    .read_line(&mut line)
                    .expect("read dbus address");
                line
            }),
        )
        .await
        .expect("timed out reading dbus address")
        .expect("dbus address reader panicked");
        bus.address = line.trim().to_string();

        struct MockModernUccd {
            temp_curves: Arc<AtomicBool>,
        }

        #[zbus::interface(name = "com.uniwill.uccd")]
        impl MockModernUccd {
            #[zbus(name = "GetDefaultProfilesJSON")]
            fn get_default_profiles_json(&self) -> String {
                r#"[{"id":"balanced","name":"Balanced"}]"#.to_string()
            }
            #[zbus(name = "GetCustomProfilesJSON")]
            fn get_custom_profiles_json(&self) -> String {
                "[]".to_string()
            }
            #[zbus(name = "GetSettingsJSON")]
            fn get_settings_json(&self) -> String {
                r#"{"stateMap":{"power_ac":"balanced"}}"#.to_string()
            }
            #[zbus(name = "GetActiveProfileJSON")]
            fn get_active_profile_json(&self) -> String {
                r#"{"id":"balanced","name":"Balanced"}"#.to_string()
            }
            #[zbus(name = "GetWaterCoolerSupported")]
            fn get_water_cooler_supported(&self) -> bool {
                false
            }
            #[zbus(name = "GetWaterCoolerAvailable")]
            fn get_water_cooler_available(&self) -> bool {
                false
            }
            #[zbus(name = "IsWaterCoolerEnabled")]
            fn is_water_cooler_enabled(&self) -> bool {
                false
            }
            #[zbus(name = "GetWaterCoolerConnected")]
            fn get_water_cooler_connected(&self) -> bool {
                false
            }
            #[zbus(name = "HasTemporaryFanCurves")]
            fn has_temporary_fan_curves(&self) -> bool {
                self.temp_curves.load(Ordering::SeqCst)
            }
        }

        struct MockLegacyUccd;

        #[zbus::interface(name = "com.uniwill.uccd")]
        impl MockLegacyUccd {
            #[zbus(name = "GetDefaultProfilesJSON")]
            fn get_default_profiles_json(&self) -> String {
                r#"[{"id":"balanced","name":"Balanced"}]"#.to_string()
            }
            #[zbus(name = "GetCustomProfilesJSON")]
            fn get_custom_profiles_json(&self) -> String {
                "[]".to_string()
            }
            #[zbus(name = "GetSettingsJSON")]
            fn get_settings_json(&self) -> String {
                r#"{"stateMap":{"power_ac":"balanced"}}"#.to_string()
            }
            #[zbus(name = "GetActiveProfileJSON")]
            fn get_active_profile_json(&self) -> String {
                r#"{"id":"balanced","name":"Balanced"}"#.to_string()
            }
            #[zbus(name = "GetWaterCoolerSupported")]
            fn get_water_cooler_supported(&self) -> bool {
                false
            }
            #[zbus(name = "GetWaterCoolerAvailable")]
            fn get_water_cooler_available(&self) -> bool {
                false
            }
            #[zbus(name = "IsWaterCoolerEnabled")]
            fn is_water_cooler_enabled(&self) -> bool {
                false
            }
            #[zbus(name = "GetWaterCoolerConnected")]
            fn get_water_cooler_connected(&self) -> bool {
                false
            }
        }

        let temp_curves = Arc::new(AtomicBool::new(true));
        let _modern_srv = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name("com.uniwill.uccd.TestModern")
            .unwrap()
            .serve_at(
                super::DBUS_PATH,
                MockModernUccd {
                    temp_curves: Arc::clone(&temp_curves),
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();

        let _legacy_srv = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name("com.uniwill.uccd.TestLegacy")
            .unwrap()
            .serve_at(super::DBUS_PATH, MockLegacyUccd)
            .unwrap()
            .build()
            .await
            .unwrap();

        let client_conn = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();

        let modern_proxy = super::UccdProxy::builder(&client_conn)
            .destination("com.uniwill.uccd.TestModern")
            .unwrap()
            .path(super::DBUS_PATH)
            .unwrap()
            .interface(super::DBUS_INTERFACE)
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();

        let sem = Semaphore::new(MAX_CONCURRENT_READ_RPCS);
        let (_tx, shutdown_rx) = watch::channel(false);
        let mut cache = super::SnapshotCache::default();

        // 1. Reconnect while temporary curves are active -> live fan_auto == Some(false)
        let snap1 = super::fetch_snapshot(&modern_proxy, &sem, &shutdown_rx, &mut cache)
            .await
            .expect("modern snapshot with temporary curves");
        assert_eq!(snap1.fan_auto, Some(false));
        assert!(!cache.has_temp_fan_curves_unsupported);
        assert!(!super::resolve_fan_auto_on_snapshot(
            true,
            snap1.fan_auto,
            true,
            false,
            false
        ));

        // 2. Revert temporary curves -> live fan_auto == Some(true)
        temp_curves.store(false, Ordering::SeqCst);
        let snap2 = super::fetch_snapshot(&modern_proxy, &sem, &shutdown_rx, &mut cache)
            .await
            .expect("modern snapshot after revert");
        assert_eq!(snap2.fan_auto, Some(true));
        assert!(super::resolve_fan_auto_on_snapshot(
            false,
            snap2.fan_auto,
            true,
            false,
            false
        ));

        // 3. Legacy daemon without HasTemporaryFanCurves -> graceful UnknownMethod fallback
        let legacy_proxy = super::UccdProxy::builder(&client_conn)
            .destination("com.uniwill.uccd.TestLegacy")
            .unwrap()
            .path(super::DBUS_PATH)
            .unwrap()
            .interface(super::DBUS_INTERFACE)
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        cache.clear();
        let legacy_snap = super::fetch_snapshot(&legacy_proxy, &sem, &shutdown_rx, &mut cache)
            .await
            .expect("legacy snapshot without HasTemporaryFanCurves");
        assert_eq!(legacy_snap.fan_auto, None);
        assert!(cache.has_temp_fan_curves_unsupported);
        assert!(super::resolve_fan_auto_on_snapshot(
            false,
            legacy_snap.fan_auto,
            true,
            false,
            false
        ));
    }

    #[tokio::test]
    async fn cached_default_profiles_do_not_mask_polkit_denied_empty_snapshot() {
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct BusGuard(Child);
        impl Drop for BusGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        struct LockableUccd {
            locked: Arc<AtomicBool>,
            fail_default_probe: Arc<AtomicBool>,
        }

        #[zbus::interface(name = "com.uniwill.uccd")]
        impl LockableUccd {
            #[zbus(name = "GetDefaultProfilesJSON")]
            fn get_default_profiles_json(&self) -> zbus::fdo::Result<String> {
                if self.fail_default_probe.load(Ordering::SeqCst) {
                    return Err(zbus::fdo::Error::Failed("backend timeout".to_string()));
                }
                if self.locked.load(Ordering::SeqCst) {
                    Ok("[]".to_string())
                } else {
                    Ok(r#"[{"id":"default-bal","name":"Balanced"}]"#.to_string())
                }
            }
            #[zbus(name = "GetCustomProfilesJSON")]
            fn get_custom_profiles_json(&self) -> String {
                if self.locked.load(Ordering::SeqCst) {
                    "[]".to_string()
                } else {
                    r#"[{"id":"custom-1","name":"Custom Work"}]"#.to_string()
                }
            }
            #[zbus(name = "GetSettingsJSON")]
            fn get_settings_json(&self) -> String {
                if self.locked.load(Ordering::SeqCst) {
                    "{}".to_string()
                } else {
                    r#"{"stateMap":{"power_ac":"custom-1"}}"#.to_string()
                }
            }
            #[zbus(name = "GetActiveProfileJSON")]
            fn get_active_profile_json(&self) -> String {
                if self.locked.load(Ordering::SeqCst) {
                    "{}".to_string()
                } else {
                    r#"{"id":"custom-1","name":"Custom Work"}"#.to_string()
                }
            }
            #[zbus(name = "GetWaterCoolerSupported")]
            fn get_water_cooler_supported(&self) -> bool {
                false
            }
            #[zbus(name = "GetWaterCoolerAvailable")]
            fn get_water_cooler_available(&self) -> bool {
                false
            }
            #[zbus(name = "IsWaterCoolerEnabled")]
            fn is_water_cooler_enabled(&self) -> bool {
                false
            }
            #[zbus(name = "GetWaterCoolerConnected")]
            fn get_water_cooler_connected(&self) -> bool {
                false
            }
            #[zbus(name = "HasTemporaryFanCurves")]
            fn has_temporary_fan_curves(&self) -> bool {
                false
            }
        }

        let mut bus_guard = BusGuard(
            Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn dbus-daemon"),
        );
        let stdout = bus_guard.0.stdout.take().unwrap();
        let line = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut line = String::new();
                BufReader::new(stdout).read_line(&mut line).unwrap();
                line
            }),
        )
        .await
        .expect("timed out reading dbus address")
        .expect("dbus address reader panicked");
        let addr = line.trim().to_string();

        let locked = Arc::new(AtomicBool::new(false));
        let fail_default_probe = Arc::new(AtomicBool::new(false));
        let svc = "com.uniwill.uccd.TestPolkitCache";
        let _srv = zbus::connection::Builder::address(addr.as_str())
            .unwrap()
            .name(svc)
            .unwrap()
            .serve_at(
                super::DBUS_PATH,
                LockableUccd {
                    locked: Arc::clone(&locked),
                    fail_default_probe: Arc::clone(&fail_default_probe),
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();

        let client_conn = zbus::connection::Builder::address(addr.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy = super::UccdProxy::builder(&client_conn)
            .destination(svc)
            .unwrap()
            .path(super::DBUS_PATH)
            .unwrap()
            .interface(super::DBUS_INTERFACE)
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();

        let sem = Semaphore::new(MAX_CONCURRENT_READ_RPCS);
        let (_tx, shutdown_rx) = watch::channel(false);
        let mut cache = super::SnapshotCache::default();

        // 1. Authorized snapshot populates cache.default_profiles.
        let snap1 = super::fetch_snapshot(&proxy, &sem, &shutdown_rx, &mut cache)
            .await
            .expect("authorized snapshot");
        assert!(cache.default_profiles.is_some());
        assert_eq!(snap1.active_id.as_deref(), Some("custom-1"));

        // 2. Session locks -> Polkit denies AuthAction::Read, daemon returns empty payloads.
        // Cached default_profiles must NOT mask SnapshotError::Unauthorized.
        locked.store(true, Ordering::SeqCst);
        let err = super::fetch_snapshot(&proxy, &sem, &shutdown_rx, &mut cache)
            .await
            .expect_err("Polkit-denied empty snapshot must return Unauthorized");
        assert!(
            matches!(err, super::SnapshotError::Unauthorized),
            "expected SnapshotError::Unauthorized, got {err:?}"
        );

        // 3. Non-AccessDenied probe error (e.g., transient backend failure / timeout) must NOT
        // fall through and return stale cached default_profiles as a complete snapshot.
        fail_default_probe.store(true, Ordering::SeqCst);
        let err = super::fetch_snapshot(&proxy, &sem, &shutdown_rx, &mut cache)
            .await
            .expect_err("non-AccessDenied probe error must not fall through to cached defaults");
        assert!(
            matches!(err, super::SnapshotError::Transient(_)),
            "expected SnapshotError::Transient, got {err:?}"
        );
    }

    #[tokio::test]
    async fn update_tray_bounded_respects_timeout_and_shutdown() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        // 1. Stalled ksni::Handle::update future times out instead of hanging forever.
        let outcome = super::run_tray_update_future_bounded(
            &shutdown_rx,
            Duration::from_millis(25),
            std::future::pending::<Option<()>>(),
        )
        .await;
        assert_eq!(outcome, super::TrayUpdateOutcome::TimedOut);

        // 2. Shutdown signal cancels a stalled update immediately.
        let shutdown_rx_clone = shutdown_rx.clone();
        let waiter = tokio::spawn(async move {
            super::run_tray_update_future_bounded(
                &shutdown_rx_clone,
                Duration::from_secs(60),
                std::future::pending::<Option<()>>(),
            )
            .await
        });
        tokio::task::yield_now().await;
        let _ = shutdown_tx.send(true);
        assert_eq!(waiter.await.unwrap(), super::TrayUpdateOutcome::Shutdown);
    }
}
