// SPDX-License-Identifier: GPL-3.0-or-later
//! D-Bus Interface definitions for `com.uniwill.uccd` and `de.uniwill.uccd`.

use crate::auth::{AuthAction, Authorizer, PolkitAuthorizer};
use crate::backend::{DefaultUccdBackend, UccdBackend};
use crate::clock::{default_clock, MonotonicClock};
use crate::ipc::{
    is_valid_hotkey_action, is_valid_hotkey_id, is_valid_mode_button_action,
    is_valid_pump_voltage_code, validate_and_classify_fan_points_json,
    validate_and_classify_profile_json, FORBIDDEN_PUMP_VOLTAGE_CODE,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedValue;

pub const MAX_DBUS_JSON_PAYLOAD_BYTES: usize = crate::MAX_JSON_PAYLOAD_BYTES;
pub const MAX_DBUS_IDENTIFIER_BYTES: usize = crate::MAX_IDENTIFIER_BYTES;

/// Subsystem lanes isolating D-Bus offload threads so a stall in one subsystem
/// (e.g. Charging) never starves independent subsystems (`DEEP-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffloadLane {
    Read,
    Profile,
    Charging,
    Lighting,
    PowerGpu,
    Cooler,
    Display,
    Misc,
}

pub use crate::interface_offload::acquires_session_bound;

/// Maps typed M16 `ActionPayload` to its isolated `OffloadLane` (`DEEP-02`).
fn offload_lane_for_action(payload: &ucc_contracts::ActionPayload) -> OffloadLane {
    use ucc_contracts::{ActionPayload, CoreCommand};
    match payload {
        ActionPayload::Core(
            CoreCommand::SetActiveProfile { .. }
            | CoreCommand::ApplyProfile { .. }
            | CoreCommand::SetTempProfile { .. }
            | CoreCommand::ClearTempProfile
            | CoreCommand::AddCustomProfile { .. }
            | CoreCommand::SaveCustomProfile { .. }
            | CoreCommand::UpdateCustomProfile { .. }
            | CoreCommand::DeleteCustomProfile { .. }
            | CoreCommand::SetStateMap { .. }
            | CoreCommand::SetBatchStateMap { .. },
        ) => OffloadLane::Profile,
        ActionPayload::Core(
            CoreCommand::SetChargeThresholds { .. } | CoreCommand::SetChargeProfile { .. },
        ) => OffloadLane::Charging,
        ActionPayload::Core(
            CoreCommand::SetKeyboardBacklightStates { .. }
            | CoreCommand::SetLightbarSettings { .. },
        ) => OffloadLane::Lighting,
        ActionPayload::Core(
            CoreCommand::SetManualPowerMode { .. }
            | CoreCommand::SetNvidiaPowerOffset { .. }
            | CoreCommand::SetPowerDeviceSettings { .. }
            | CoreCommand::RegisterPowerRequest { .. }
            | CoreCommand::UnregisterPowerRequest { .. }
            | CoreCommand::SetMuxBootMode { .. }
            | CoreCommand::ApplyFanProfiles { .. }
            | CoreCommand::RevertFanProfiles,
        ) => OffloadLane::PowerGpu,
        ActionPayload::Core(
            CoreCommand::SetWaterCoolerFanSpeed { .. }
            | CoreCommand::SetWaterCoolerPumpVoltage { .. }
            | CoreCommand::SetWaterCoolerAutoControl { .. }
            | CoreCommand::EnableWaterCooler { .. },
        ) => OffloadLane::Cooler,
        ActionPayload::Core(
            CoreCommand::SetDisplayBrightness { .. } | CoreCommand::SetWebcam { .. },
        ) => OffloadLane::Display,
        ActionPayload::Core(
            CoreCommand::SetModeButtonAction { .. }
            | CoreCommand::SetFnLockStatus { .. }
            | CoreCommand::SetSensorDataCollectionStatus { .. }
            | CoreCommand::AcquireLease { .. }
            | CoreCommand::ReleaseLease { .. }
            | CoreCommand::ManagePluginReserved { .. },
        ) => OffloadLane::Misc,
    }
}

/// Best-effort lookup of the caller's Unix UID from `org.freedesktop.DBus`.
async fn resolve_caller_unix_uid(
    conn: &zbus::Connection,
    sender: Option<&str>,
    deadline: Option<std::time::Instant>,
    clock: &dyn MonotonicClock,
) -> Option<u32> {
    let sender = sender?;
    crate::auth::resolve_and_cache_unix_user(conn, sender, deadline, clock).await
}

const MIN_OFFLOAD_QUEUE_TIMEOUT_MS: u64 = 100;
const MAX_OFFLOAD_QUEUE_TIMEOUT_MS: u64 = 60_000;

fn offload_queue_timeout() -> Duration {
    static TIMEOUT: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *TIMEOUT.get_or_init(|| {
        if let Ok(raw) = std::env::var("UCC_OFFLOAD_QUEUE_TIMEOUT_MS") {
            if let Ok(ms) = raw.trim().parse::<u64>() {
                return Duration::from_millis(
                    ms.clamp(MIN_OFFLOAD_QUEUE_TIMEOUT_MS, MAX_OFFLOAD_QUEUE_TIMEOUT_MS),
                );
            }
        }
        Duration::from_millis(500)
    })
}

#[derive(Clone)]
pub(crate) struct OffloadLanes {
    read: Arc<Semaphore>,
    profile: Arc<Semaphore>,
    charging: Arc<Semaphore>,
    lighting: Arc<Semaphore>,
    power_gpu: Arc<Semaphore>,
    cooler: Arc<Semaphore>,
    display: Arc<Semaphore>,
    misc: Arc<Semaphore>,
    pub(crate) pool: Arc<OffloadWorkerPool>,
    pub(crate) clock: Arc<dyn MonotonicClock>,
}

impl OffloadLanes {
    pub(crate) fn new() -> Self {
        Self {
            read: Arc::new(Semaphore::new(16)),
            profile: Arc::new(Semaphore::new(4)),
            charging: Arc::new(Semaphore::new(4)),
            lighting: Arc::new(Semaphore::new(4)),
            power_gpu: Arc::new(Semaphore::new(4)),
            cooler: Arc::new(Semaphore::new(4)),
            display: Arc::new(Semaphore::new(4)),
            misc: Arc::new(Semaphore::new(8)),
            pool: OffloadWorkerPool::new(),
            clock: default_clock(),
        }
    }

    fn semaphore(&self, lane: OffloadLane) -> &Arc<Semaphore> {
        match lane {
            OffloadLane::Read => &self.read,
            OffloadLane::Profile => &self.profile,
            OffloadLane::Charging => &self.charging,
            OffloadLane::Lighting => &self.lighting,
            OffloadLane::PowerGpu => &self.power_gpu,
            OffloadLane::Cooler => &self.cooler,
            OffloadLane::Display => &self.display,
            OffloadLane::Misc => &self.misc,
        }
    }
}

pub(crate) async fn acquire_lane_permit(
    lanes: &OffloadLanes,
    lane: OffloadLane,
    label: &'static str,
    live_check: Option<(&zbus::Connection, Option<&str>)>,
    deadline: Option<std::time::Instant>,
) -> Result<OwnedSemaphorePermit, String> {
    if let Some(dl) = deadline {
        if lanes.clock.now() >= dl {
            return Err(format!("{label} offload lane {lane:?} busy after deadline"));
        }
    }
    if let Ok(permit) = lanes.semaphore(lane).clone().try_acquire_owned() {
        return Ok(permit);
    }
    let wait_start = lanes.clock.now();
    let base_timeout = offload_queue_timeout();
    let timeout = match deadline {
        Some(dl) => base_timeout.min(dl.saturating_duration_since(wait_start)),
        None => base_timeout,
    };
    if timeout.is_zero() {
        return Err(format!("{label} offload lane {lane:?} busy after 0ms"));
    }
    let permit =
        match tokio::time::timeout(timeout, lanes.semaphore(lane).clone().acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                return Err(format!("{label} offload semaphore closed ({lane:?})"));
            }
            Err(_) => {
                return Err(format!(
                    "{label} offload lane {lane:?} busy after {timeout:?}"
                ));
            }
        };
    if let Some(dl) = deadline {
        let now = lanes.clock.now();
        if now >= dl {
            drop(permit);
            return Err(format!("{label} offload lane {lane:?} busy after deadline"));
        }
        if let Some((conn, Some(sender))) = live_check {
            if now.saturating_duration_since(wait_start) > Duration::from_millis(25) {
                let alive_timeout = Duration::from_secs(4).min(dl.saturating_duration_since(now));
                match sender_is_alive_with_timeout(conn, sender, alive_timeout).await {
                    SenderLiveness::Alive => {}
                    SenderLiveness::TimedOut => {
                        if lanes.clock.now() >= dl {
                            return Err(format!(
                                "{label} offload lane {lane:?} busy after deadline"
                            ));
                        }
                        return Err(format!(
                            "{label} offload lane {lane:?} busy (liveness check timed out)"
                        ));
                    }
                    SenderLiveness::Disconnected => {
                        return Err(format!(
                            "{label} caller {sender} disconnected before {lane:?} execution"
                        ));
                    }
                }
            }
        }
    } else if let Some((conn, Some(sender))) = live_check {
        if lanes.clock.elapsed_since(wait_start) > Duration::from_millis(25) {
            match sender_is_alive_with_timeout(conn, sender, Duration::from_secs(4)).await {
                SenderLiveness::Alive => {}
                SenderLiveness::TimedOut => {
                    return Err(format!(
                        "{label} offload lane {lane:?} busy (liveness check timed out)"
                    ));
                }
                SenderLiveness::Disconnected => {
                    return Err(format!(
                        "{label} caller {sender} disconnected before {lane:?} execution"
                    ));
                }
            }
        }
    }
    Ok(permit)
}

fn payload_within_limit(method: &str, payload: &str) -> bool {
    if payload.len() <= MAX_DBUS_JSON_PAYLOAD_BYTES {
        return true;
    }
    tracing::debug!(
        "Rejecting oversized D-Bus JSON payload on {method}: {} bytes (limit {MAX_DBUS_JSON_PAYLOAD_BYTES})",
        payload.len()
    );
    false
}

fn identifier_within_limit(method: &str, param: &str, value: &str) -> bool {
    if value.len() <= MAX_DBUS_IDENTIFIER_BYTES {
        return true;
    }
    tracing::debug!(
        "Rejecting oversized D-Bus identifier '{param}' on {method}: {} bytes (limit {MAX_DBUS_IDENTIFIER_BYTES})",
        value.len()
    );
    false
}

fn profile_label_within_limit(method: &str, param: &str, value: &str) -> bool {
    if value.len() <= crate::MAX_PROFILE_LABEL_BYTES {
        return true;
    }
    tracing::debug!(
        "Rejecting oversized D-Bus profile label '{param}' on {method}: {} bytes (limit {})",
        value.len(),
        crate::MAX_PROFILE_LABEL_BYTES
    );
    false
}

fn json_depth_within_limit(method: &str, payload: &str) -> bool {
    if let Err(err) = ucc_contracts::check_json_depth(payload, ucc_contracts::MAX_ACTION_JSON_DEPTH)
    {
        tracing::debug!(
            "Rejecting deeply nested D-Bus JSON payload on {method}: {}",
            sanitize_log_arg(&err.message)
        );
        return false;
    }
    true
}

const PRE_AUTH_CLASSIFY_OFFLOAD_BYTES: usize = 4 * 1024;
const MAX_CONCURRENT_PRE_AUTH_CLASSIFY: usize = 8;

fn pre_auth_classify_semaphore() -> &'static Arc<Semaphore> {
    static SEM: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_PRE_AUTH_CLASSIFY)))
}

async fn classify_profile_json_async(profile_json: &str) -> Result<bool, String> {
    if profile_json.len() > MAX_DBUS_JSON_PAYLOAD_BYTES {
        return Err(format!(
            "payload exceeds max size of {MAX_DBUS_JSON_PAYLOAD_BYTES} bytes ({})",
            profile_json.len()
        ));
    }
    if profile_json.len() <= PRE_AUTH_CLASSIFY_OFFLOAD_BYTES {
        return validate_and_classify_profile_json(profile_json).map(|(_, req)| req);
    }
    let permit = match tokio::time::timeout(
        Duration::from_millis(250),
        Arc::clone(pre_auth_classify_semaphore()).acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => return Err("pre-auth profile classification busy".to_string()),
    };
    let owned = profile_json.to_owned();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        validate_and_classify_profile_json(&owned).map(|(_, req)| req)
    })
    .await
    .map_err(|e| format!("pre-auth profile classification join error: {e}"))?
}

async fn classify_fan_profile_json_async(fan_json: &str) -> (Result<(), String>, bool) {
    if fan_json.len() > MAX_DBUS_JSON_PAYLOAD_BYTES {
        return (
            Err("fan profile payload exceeds maximum size".to_string()),
            true,
        );
    }
    if fan_json.len() <= PRE_AUTH_CLASSIFY_OFFLOAD_BYTES {
        return crate::ipc::validate_and_classify_fan_profile_json(fan_json);
    }
    let permit = match tokio::time::timeout(
        Duration::from_millis(250),
        Arc::clone(pre_auth_classify_semaphore()).acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            return (
                Err("pre-auth fan profile classification busy".to_string()),
                true,
            )
        }
    };
    let owned = fan_json.to_owned();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::ipc::validate_and_classify_fan_profile_json(&owned)
    })
    .await
    {
        Ok(res) => res,
        Err(e) => (
            Err(format!(
                "pre-auth fan profile classification join error: {e}"
            )),
            true,
        ),
    }
}

async fn classify_power_device_settings_json_async(json: &str) -> Result<bool, String> {
    if json.len() > MAX_DBUS_JSON_PAYLOAD_BYTES {
        return Err("power device settings payload exceeds maximum size".to_string());
    }
    if json.len() <= PRE_AUTH_CLASSIFY_OFFLOAD_BYTES {
        return crate::ipc::validate_and_classify_power_device_settings_json(json);
    }
    let permit = match tokio::time::timeout(
        Duration::from_millis(250),
        Arc::clone(pre_auth_classify_semaphore()).acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => return Err("pre-auth power device settings classification busy".to_string()),
    };
    let owned = json.to_owned();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::ipc::validate_and_classify_power_device_settings_json(&owned)
    })
    .await
    .map_err(|e| format!("pre-auth power device settings classification join error: {e}"))?
}

async fn classify_fan_points_json_async(points_json: &str) -> Result<bool, String> {
    if points_json.len() > MAX_DBUS_JSON_PAYLOAD_BYTES {
        return Err("fan points payload exceeds maximum size".to_string());
    }
    if points_json.len() <= PRE_AUTH_CLASSIFY_OFFLOAD_BYTES {
        return validate_and_classify_fan_points_json(points_json);
    }
    let permit = match tokio::time::timeout(
        Duration::from_millis(250),
        Arc::clone(pre_auth_classify_semaphore()).acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => return Err("pre-auth fan points classification busy".to_string()),
    };
    let owned = points_json.to_owned();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        validate_and_classify_fan_points_json(&owned)
    })
    .await
    .map_err(|e| format!("pre-auth fan points classification join error: {e}"))?
}

async fn validate_ec_ext_json_offloaded<F>(
    payload: &str,
    oversized_msg: &'static str,
    parser: F,
) -> Result<(), zbus::fdo::Error>
where
    F: FnOnce(&str) -> Result<(), &'static str> + Send + 'static,
{
    if payload.len() > MAX_DBUS_JSON_PAYLOAD_BYTES {
        return Err(zbus::fdo::Error::InvalidArgs(oversized_msg.into()));
    }
    let permit = tokio::time::timeout(
        Duration::from_millis(250),
        Arc::clone(pre_auth_classify_semaphore()).acquire_owned(),
    )
    .await
    .map_err(|_| zbus::fdo::Error::LimitsExceeded("JSON validation busy".into()))?
    .map_err(|_| zbus::fdo::Error::Failed("JSON validation semaphore closed".into()))?;
    let owned = payload.to_owned();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        parser(&owned)
    })
    .await
    .map_err(|e| zbus::fdo::Error::Failed(format!("JSON validation join error: {e}")))?
    .map_err(|msg| zbus::fdo::Error::InvalidArgs(msg.into()))
}

fn sanitize_log_arg(s: &str) -> String {
    const MAX_LOG_CHARS: usize = 64;
    let mut chars = s.chars();
    let truncated: String = chars.by_ref().take(MAX_LOG_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

use crate::interface_offload::{
    offload_fdo_result_impl, offload_or_impl, offload_try_impl, sender_is_alive_with_timeout,
    OffloadWorkerPool, SenderLiveness,
};

/// D-Bus interface handler for primary service `com.uniwill.uccd`.
pub struct UccdInterface<B: UccdBackend = DefaultUccdBackend> {
    backend: Arc<B>,
    authorizer: Arc<dyn Authorizer>,
    lanes: OffloadLanes,
}

impl<B: UccdBackend> UccdInterface<B> {
    pub fn new(backend: B) -> Self {
        Self::with_authorizer(backend, Arc::new(PolkitAuthorizer::new()))
    }

    /// Overrides the monotonic clock used by this interface's offload lanes and deadline checks
    /// (allowing tests to share a single `MockClock` across transport and backend, `#56`).
    pub fn with_clock(mut self, clock: Arc<dyn MonotonicClock>) -> Self {
        self.lanes.clock = clock;
        self
    }

    pub fn with_authorizer(backend: B, authorizer: Arc<dyn Authorizer>) -> Self {
        Self {
            backend: Arc::new(backend),
            authorizer,
            lanes: OffloadLanes::new(),
        }
    }

    pub fn new_with_backend_authorizer(backend: Arc<B>, authorizer: Arc<dyn Authorizer>) -> Self {
        Self::new_with_shared_lanes(backend, authorizer, OffloadLanes::new())
    }

    pub(crate) fn new_with_shared_lanes(
        backend: Arc<B>,
        authorizer: Arc<dyn Authorizer>,
        lanes: OffloadLanes,
    ) -> Self {
        Self {
            backend,
            authorizer,
            lanes,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn authorizer(&self) -> &dyn Authorizer {
        &*self.authorizer
    }

    /// Runs potentially blocking hardware/config RPCs on a detached OS thread so neither `zbus`'s
    /// internal executor nor `tokio::runtime::Runtime` shutdown wait on stalled I/O (`M8-HANDOFF-03`),
    /// catching worker panics and spawn failures cleanly (`M8-LIFE-06`).
    async fn offload_or<F, G, R>(&self, lane: OffloadLane, fallback: G, f: F) -> R
    where
        F: FnOnce(&B) -> R + Send + 'static,
        G: FnOnce() -> R,
        R: Send + 'static,
    {
        offload_or_impl(
            &self.backend,
            &self.lanes,
            lane,
            "UccdInterface",
            None,
            fallback,
            f,
        )
        .await
    }

    async fn offload_or_checked<F, G, R>(
        &self,
        lane: OffloadLane,
        conn: &zbus::Connection,
        sender: Option<&str>,
        fallback: G,
        f: F,
    ) -> R
    where
        F: FnOnce(&B) -> R + Send + 'static,
        G: FnOnce() -> R,
        R: Send + 'static,
    {
        offload_or_impl(
            &self.backend,
            &self.lanes,
            lane,
            "UccdInterface",
            Some((conn, sender)),
            fallback,
            f,
        )
        .await
    }

    async fn offload_try<F, R>(
        &self,
        lane: OffloadLane,
        live_check: Option<(&zbus::Connection, Option<&str>)>,
        f: F,
    ) -> Result<R, String>
    where
        F: FnOnce(&B) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.offload_try_with_deadline(lane, live_check, None, f)
            .await
    }

    async fn offload_try_with_deadline<F, R>(
        &self,
        lane: OffloadLane,
        live_check: Option<(&zbus::Connection, Option<&str>)>,
        deadline: Option<std::time::Instant>,
        f: F,
    ) -> Result<R, String>
    where
        F: FnOnce(&B) -> R + Send + 'static,
        R: Send + 'static,
    {
        offload_try_impl(
            &self.backend,
            &self.lanes,
            lane,
            "UccdInterface",
            live_check,
            deadline,
            f,
        )
        .await
    }

    async fn offload_fdo_result<F>(
        &self,
        lane: OffloadLane,
        conn: &zbus::Connection,
        sender: Option<&str>,
        f: F,
    ) -> zbus::fdo::Result<()>
    where
        F: FnOnce(&B) -> Result<(), String> + Send + 'static,
    {
        offload_fdo_result_impl(
            &self.backend,
            &self.lanes,
            lane,
            "UccdInterface",
            Some((conn, sender)),
            f,
        )
        .await
    }
}

impl Default for UccdInterface<DefaultUccdBackend> {
    fn default() -> Self {
        Self::new(DefaultUccdBackend::new())
    }
}

/// D-Bus interface handler for legacy alias `de.uniwill.uccd`.
pub struct UccdLegacyInterface<B: UccdBackend = DefaultUccdBackend> {
    backend: Arc<B>,
    authorizer: Arc<dyn Authorizer>,
    lanes: OffloadLanes,
}

impl<B: UccdBackend> UccdLegacyInterface<B> {
    pub fn new(backend: B) -> Self {
        Self::with_authorizer(backend, Arc::new(PolkitAuthorizer::new()))
    }

    /// Overrides the monotonic clock used by this interface's offload lanes and deadline checks
    /// (allowing tests to share a single `MockClock` across transport and backend, `#56`).
    pub fn with_clock(mut self, clock: Arc<dyn MonotonicClock>) -> Self {
        self.lanes.clock = clock;
        self
    }

    pub fn with_authorizer(backend: B, authorizer: Arc<dyn Authorizer>) -> Self {
        Self {
            backend: Arc::new(backend),
            authorizer,
            lanes: OffloadLanes::new(),
        }
    }

    pub fn new_with_backend_authorizer(backend: Arc<B>, authorizer: Arc<dyn Authorizer>) -> Self {
        Self::new_with_shared_lanes(backend, authorizer, OffloadLanes::new())
    }

    pub(crate) fn new_with_shared_lanes(
        backend: Arc<B>,
        authorizer: Arc<dyn Authorizer>,
        lanes: OffloadLanes,
    ) -> Self {
        Self {
            backend,
            authorizer,
            lanes,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn authorizer(&self) -> &dyn Authorizer {
        &*self.authorizer
    }

    async fn offload_or<F, G, R>(&self, lane: OffloadLane, fallback: G, f: F) -> R
    where
        F: FnOnce(&B) -> R + Send + 'static,
        G: FnOnce() -> R,
        R: Send + 'static,
    {
        offload_or_impl(
            &self.backend,
            &self.lanes,
            lane,
            "UccdLegacyInterface",
            None,
            fallback,
            f,
        )
        .await
    }

    async fn offload_or_checked<F, G, R>(
        &self,
        lane: OffloadLane,
        conn: &zbus::Connection,
        sender: Option<&str>,
        fallback: G,
        f: F,
    ) -> R
    where
        F: FnOnce(&B) -> R + Send + 'static,
        G: FnOnce() -> R,
        R: Send + 'static,
    {
        offload_or_impl(
            &self.backend,
            &self.lanes,
            lane,
            "UccdLegacyInterface",
            Some((conn, sender)),
            fallback,
            f,
        )
        .await
    }

    async fn offload_try<F, R>(
        &self,
        lane: OffloadLane,
        live_check: Option<(&zbus::Connection, Option<&str>)>,
        f: F,
    ) -> Result<R, String>
    where
        F: FnOnce(&B) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.offload_try_with_deadline(lane, live_check, None, f)
            .await
    }

    async fn offload_try_with_deadline<F, R>(
        &self,
        lane: OffloadLane,
        live_check: Option<(&zbus::Connection, Option<&str>)>,
        deadline: Option<std::time::Instant>,
        f: F,
    ) -> Result<R, String>
    where
        F: FnOnce(&B) -> R + Send + 'static,
        R: Send + 'static,
    {
        offload_try_impl(
            &self.backend,
            &self.lanes,
            lane,
            "UccdLegacyInterface",
            live_check,
            deadline,
            f,
        )
        .await
    }

    async fn offload_fdo_result<F>(
        &self,
        lane: OffloadLane,
        conn: &zbus::Connection,
        sender: Option<&str>,
        f: F,
    ) -> zbus::fdo::Result<()>
    where
        F: FnOnce(&B) -> Result<(), String> + Send + 'static,
    {
        offload_fdo_result_impl(
            &self.backend,
            &self.lanes,
            lane,
            "UccdLegacyInterface",
            Some((conn, sender)),
            f,
        )
        .await
    }
}

impl Default for UccdLegacyInterface<DefaultUccdBackend> {
    fn default() -> Self {
        Self::new(DefaultUccdBackend::new())
    }
}

macro_rules! impl_uccd_methods {
    ($struct_name:ident, $iface_name:literal $(, { $($v2:tt)* })?) => {
        #[zbus::interface(name = $iface_name)]
        impl<B: UccdBackend> $struct_name<B> {
            // Signals
            #[zbus(signal)]
            pub async fn profile_changed(
                emitter: &SignalEmitter<'_>,
                profile_id: &str,
                keyboard_profile_id: &str,
                fan_profile_id: &str,
            ) -> zbus::Result<()>;

            #[zbus(signal)]
            pub async fn mode_reapply_pending_changed(
                emitter: &SignalEmitter<'_>,
                pending: bool,
            ) -> zbus::Result<()>;

            #[zbus(signal)]
            pub async fn power_state_changed(
                emitter: &SignalEmitter<'_>,
                state: &str,
            ) -> zbus::Result<()>;

            #[zbus(signal)]
            pub async fn power_policy_changed(
                emitter: &SignalEmitter<'_>,
                json: &str,
            ) -> zbus::Result<()>;

            #[zbus(signal)]
            pub async fn power_device_status_changed(
                emitter: &SignalEmitter<'_>,
                json: &str,
            ) -> zbus::Result<()>;

            #[zbus(signal)]
            pub async fn lightbar_settings_changed(
                emitter: &SignalEmitter<'_>,
                json: &str,
            ) -> zbus::Result<()>;

            #[zbus(signal)]
            pub async fn water_cooler_status_changed(
                emitter: &SignalEmitter<'_>,
                status: &str,
            ) -> zbus::Result<()>;

            // Methods (135)
            #[zbus(name = "GetDeviceName")]
            pub async fn get_device_name(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return String::new();
                }
                self.offload_or(OffloadLane::Read, || String::new(), |b| b.get_device_name()).await
            }

            #[zbus(name = "GetSystemInfoJSON")]
            pub async fn get_system_info_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_system_info_json()).await
            }

            #[zbus(name = "IsDeviceSupported")]
            pub async fn is_device_supported(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> zbus::fdo::Result<bool> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "Polkit authorization denied for com.uniwill.uccd.read".to_string(),
                    ));
                }
                self.offload_or(
                    OffloadLane::Read,
                    || {
                        Err(zbus::fdo::Error::Failed(
                            "uccd read queue overloaded or timed out".to_string(),
                        ))
                    },
                    |b| Ok(b.is_device_supported()),
                )
                .await
            }

            #[zbus(name = "GetDisplayModesJSON")]
            pub async fn get_display_modes_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_display_modes_json()).await
            }

            #[zbus(name = "GetIsX11")]
            pub async fn get_is_x11(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_is_x11()).await
            }

            #[zbus(name = "TuxedoWmiAvailable")]
            pub async fn tuxedo_wmi_available(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.tuxedo_wmi_available()).await
            }

            #[zbus(name = "FanHwmonAvailable")]
            pub async fn fan_hwmon_available(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.fan_hwmon_available()).await
            }

            #[zbus(name = "UccdVersion")]
            pub async fn uccd_version(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return String::new();
                }
                self.offload_or(OffloadLane::Read, || String::new(), |b| b.uccd_version()).await
            }

            #[zbus(name = "GetFanDataCPU")]
            pub async fn get_fan_data_cpu(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> HashMap<String, OwnedValue> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return HashMap::new();
                }
                self.offload_or(OffloadLane::Read, || HashMap::new(), |b| b.get_fan_data_cpu()).await
            }

            #[zbus(name = "GetFanDataGPU1")]
            pub async fn get_fan_data_gpu1(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> HashMap<String, OwnedValue> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return HashMap::new();
                }
                self.offload_or(OffloadLane::Read, || HashMap::new(), |b| b.get_fan_data_gpu1()).await
            }

            #[zbus(name = "GetFanDataGPU2")]
            pub async fn get_fan_data_gpu2(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> HashMap<String, OwnedValue> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return HashMap::new();
                }
                self.offload_or(OffloadLane::Read, || HashMap::new(), |b| b.get_fan_data_gpu2()).await
            }

            #[zbus(name = "WebcamSWAvailable")]
            pub async fn webcam_sw_available(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.webcam_sw_available()).await
            }

            #[zbus(name = "GetWebcamSWStatus")]
            pub async fn get_webcam_sw_status(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_webcam_sw_status()).await
            }

            #[zbus(name = "SetWebcam")]
            pub async fn set_webcam(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                enabled: bool,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Display,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_webcam(enabled),
                )
                .await
            }

            #[zbus(name = "GetForceYUV420OutputSwitchAvailable")]
            pub async fn get_force_yuv420_output_switch_available(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_force_yuv420_output_switch_available()).await
            }

            #[zbus(name = "GetDisplayBrightness")]
            pub async fn get_display_brightness(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return -1;
                }
                self.offload_or(OffloadLane::Read, || -1, |b| b.get_display_brightness()).await
            }

            #[zbus(name = "GetKeyboardBacklightControlSupported")]
            pub async fn get_keyboard_backlight_control_supported(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_keyboard_backlight_control_supported()).await
            }

            #[zbus(name = "SetDisplayBrightness")]
            pub async fn set_display_brightness(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                brightness: i32,
            ) -> bool {
                if !(0..=100).contains(&brightness) {
                    tracing::debug!("Rejecting out-of-range brightness {brightness} on D-Bus");
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Display,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_display_brightness(brightness),
                )
                .await
            }

            #[zbus(name = "SetDisplayRefreshRate")]
            pub async fn set_display_refresh_rate(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                display: &str,
                refresh_rate: i32,
            ) -> bool {
                if !identifier_within_limit("SetDisplayRefreshRate", "display", display) {
                    return false;
                }
                if display.trim().is_empty() || !(1..=1000).contains(&refresh_rate) {
                    let disp_name = sanitize_log_arg(display);
                    tracing::debug!(
                        "Rejecting invalid display/refresh_rate ({disp_name:?}, {refresh_rate}) on D-Bus"
                    );
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let display = display.to_owned();
                self.offload_or_checked(
                    OffloadLane::Display,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_display_refresh_rate(&display, refresh_rate),
                )
                .await
            }

            #[zbus(name = "GetDGpuInfoValuesJSON")]
            pub async fn get_dgpu_info_values_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_dgpu_info_values_json()).await
            }

            #[zbus(name = "GetIGpuInfoValuesJSON")]
            pub async fn get_igpu_info_values_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_igpu_info_values_json()).await
            }

            #[zbus(name = "GetCpuPowerValuesJSON")]
            pub async fn get_cpu_power_values_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_cpu_power_values_json()).await
            }

            #[zbus(name = "GetPrimeState")]
            pub async fn get_prime_state(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return String::new();
                }
                self.offload_or(OffloadLane::Read, || String::new(), |b| b.get_prime_state())
                    .await
            }

            #[zbus(name = "ConsumeModeReapplyPending")]
            pub async fn consume_mode_reapply_pending(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Misc,
                    conn,
                    sender,
                   || false,
                    |b| b.consume_mode_reapply_pending(),
                )
                .await
            }

            #[zbus(name = "GetActiveProfileJSON")]
            pub async fn get_active_profile_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_active_profile_json()).await
            }

            #[zbus(name = "GetPowerState")]
            pub async fn get_power_state(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return String::new();
                }
                self.offload_or(OffloadLane::Read, || String::new(), |b| b.get_power_state()).await
            }

            #[zbus(name = "GetPowerPolicyJSON")]
            pub async fn get_power_policy_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_power_policy_json()).await
            }

            #[zbus(name = "GetPowerDeviceSettingsJSON")]
            pub async fn get_power_device_settings_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_power_device_settings_json()).await
            }

            #[zbus(name = "GetPowerDeviceStatusJSON")]
            pub async fn get_power_device_status_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_power_device_status_json()).await
            }

            #[zbus(name = "SetPowerDeviceSettingsJSON")]
            pub async fn set_power_device_settings_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                json: &str,
            ) -> bool {
                if !payload_within_limit("SetPowerDeviceSettingsJSON", json)
                    || !json_depth_within_limit("SetPowerDeviceSettingsJSON", json)
                {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let Ok(requires_manage_hw) =
                    classify_power_device_settings_json_async(json).await
                else {
                    return false;
                };
                if requires_manage_hw
                    && !self
                        .authorizer
                        .check_auth(conn, sender, AuthAction::ManageHardware)
                        .await
                {
                    return false;
                }
                let json = json.to_owned();
                self.offload_or_checked(
                    OffloadLane::PowerGpu,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_power_device_settings_json(&json),
                )
                .await
            }

            #[zbus(name = "ScanPowerDevices")]
            pub async fn scan_power_devices(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::PowerGpu,
                    conn,
                    sender,
                    || false,
                    |b| b.scan_power_devices(),
                )
                .await
            }

            #[zbus(name = "GetLightbarSettingsJSON")]
            pub async fn get_lightbar_settings_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_lightbar_settings_json()).await
            }

            #[zbus(name = "GetLightbarStatusJSON")]
            pub async fn get_lightbar_status_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_lightbar_status_json()).await
            }

            #[zbus(name = "GetHardwareBootLightingJSON")]
            pub async fn get_hardware_boot_lighting_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(
                    OffloadLane::Lighting,
                    || "{}".to_string(),
                    |b| b.get_hardware_boot_lighting_json(),
                )
                .await
            }

            #[zbus(name = "GetDriverHealthJSON")]
            pub async fn get_driver_health_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_driver_health_json()).await
            }

            #[zbus(name = "GetMuxStateJSON")]
            pub async fn get_mux_state_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return r#"{"available":false}"#.to_string();
                }
                self.offload_or_checked(
                    OffloadLane::Read,
                    conn,
                    sender,
                   || r#"{"available":false}"#.to_string(),
                    |b| b.get_mux_state_json(),
                )
                .await
            }

            #[zbus(name = "SetMuxBootMode")]
            pub async fn set_mux_boot_mode(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                mode: &str,
            ) -> bool {
                if !identifier_within_limit("SetMuxBootMode", "mode", mode)
                    || !crate::is_valid_mux_boot_mode(mode)
                {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                let mode = mode.to_owned();
                self.offload_or_checked(OffloadLane::PowerGpu, conn, sender,|| false, move |b| {
                    b.set_mux_boot_mode(&mode)
                })
                .await
            }

            #[zbus(name = "SetLightbarSettingsJSON")]
            pub async fn set_lightbar_settings_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                json: &str,
            ) -> bool {
                if !payload_within_limit("SetLightbarSettingsJSON", json)
                    || !json_depth_within_limit("SetLightbarSettingsJSON", json)
                {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let json = json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Lighting,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_lightbar_settings_json(&json),
                )
                .await
            }

            #[zbus(name = "SaveHardwareBootLightingJSON")]
            pub async fn save_hardware_boot_lighting_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                json: &str,
            ) -> bool {
                if !payload_within_limit("SaveHardwareBootLightingJSON", json)
                    || !json_depth_within_limit("SaveHardwareBootLightingJSON", json)
                {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let json = json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Lighting,
                    conn,
                    sender,
                    || false,
                    move |b| b.save_hardware_boot_lighting_json(&json),
                )
                .await
            }

            #[zbus(name = "TriggerLightbarAnimation")]
            pub async fn trigger_lightbar_animation(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                force: bool,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Lighting,
                    conn,
                    sender,
                    || false,
                    move |b| b.trigger_lightbar_animation(force),
                )
                .await
            }

            #[zbus(name = "TriggerLightbarNotification")]
            pub async fn trigger_lightbar_notification(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                dnd_active: bool,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Lighting,
                    conn,
                    sender,
                    || false,
                    move |b| b.trigger_lightbar_notification(dnd_active),
                )
                .await
            }

            #[zbus(name = "SetManualPowerMode")]
            pub async fn set_manual_power_mode(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                mode_val: &str,
            ) -> bool {
                if !identifier_within_limit("SetManualPowerMode", "mode_val", mode_val) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let mode_val = mode_val.to_owned();
                self.offload_or_checked(
                    OffloadLane::PowerGpu,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_manual_power_mode(&mode_val),
                )
                .await
            }

            #[zbus(name = "RegisterPowerRequest")]
            pub async fn register_power_request(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                name: &str,
                reason: &str,
                mode_val: &str,
            ) -> bool {
                if reason.len() > crate::MAX_POWER_REQUEST_REASON_BYTES {
                    tracing::warn!(
                        method = "RegisterPowerRequest",
                        len = reason.len(),
                        limit = crate::MAX_POWER_REQUEST_REASON_BYTES,
                        "rejected power request: reason exceeds byte limit"
                    );
                    return false;
                }
                if !identifier_within_limit("RegisterPowerRequest", "name", name)
                    || !identifier_within_limit("RegisterPowerRequest", "mode_val", mode_val)
                    || !crate::is_valid_power_request_mode(mode_val)
                {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let Some(sender_str) = sender else {
                    return false;
                };
                let sender_owned = sender_str.to_owned();
                match sender_is_alive_with_timeout(conn, &sender_owned, Duration::from_secs(4)).await
                {
                    SenderLiveness::Alive => {}
                    SenderLiveness::Disconnected => {
                        self.backend.revoke_disconnected_client_fast(&sender_owned);
                        return false;
                    }
                    SenderLiveness::TimedOut => return false,
                }
                let sender_for_req = sender_owned.clone();
                let name_owned = name.to_owned();
                let name_for_req = name_owned.clone();
                let reason = reason.to_owned();
                let mode_val = mode_val.to_owned();
                let ok = match self
                    .offload_try(OffloadLane::PowerGpu, Some((conn, sender)), move |b| {
                        b.register_power_request_with_sender(
                            &sender_for_req,
                            &name_for_req,
                            &reason,
                            &mode_val,
                        )
                    })
                    .await
                {
                    Ok(ok) => ok,
                    Err(msg) => {
                        if msg.contains("disconnected before") {
                            self.backend.revoke_disconnected_client_fast(&sender_owned);
                        }
                        if msg.contains("worker timed out") {
                            let rollback_sender = sender_owned.clone();
                            let rollback_name = name_owned.clone();
                            let _ = self
                                .offload_or(
                                    OffloadLane::PowerGpu,
                                    || false,
                                    move |b| {
                                        b.unregister_power_request_with_sender(
                                            &rollback_sender,
                                            &rollback_name,
                                        )
                                    },
                                )
                                .await;
                        }
                        tracing::warn!(%msg, "RegisterPowerRequest offload failed");
                        return false;
                    }
                };
                if ok {
                    match sender_is_alive_with_timeout(conn, &sender_owned, Duration::from_secs(4))
                        .await
                    {
                        SenderLiveness::Alive => {}
                        SenderLiveness::Disconnected => {
                            self.backend.revoke_disconnected_client_fast(&sender_owned);
                            return false;
                        }
                        SenderLiveness::TimedOut => {
                            let rollback_sender = sender_owned.clone();
                            let rollback_name = name_owned.clone();
                            let _ = self
                                .offload_or(
                                    OffloadLane::PowerGpu,
                                    || false,
                                    move |b| {
                                        b.unregister_power_request_with_sender(
                                            &rollback_sender,
                                            &rollback_name,
                                        )
                                    },
                                )
                                .await;
                            return false;
                        }
                    }
                }
                ok
            }

            #[zbus(name = "UnregisterPowerRequest")]
            pub async fn unregister_power_request(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                name: &str,
            ) -> bool {
                if !identifier_within_limit("UnregisterPowerRequest", "name", name) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let Some(sender_str) = sender else {
                    return false;
                };
                let sender_owned = sender_str.to_owned();
                let name = name.to_owned();
                self.offload_or_checked(
                    OffloadLane::PowerGpu,
                    conn,
                    sender,
                    || false,
                    move |b| b.unregister_power_request_with_sender(&sender_owned, &name),
                )
                .await
            }

            #[zbus(name = "SetTempProfile")]
            pub async fn set_temp_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                profile_name: &str,
            ) -> bool {
                if !profile_label_within_limit("SetTempProfile", "profile_name", profile_name) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let profile_name = profile_name.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_temp_profile(&profile_name),
                )
                .await
            }

            #[zbus(name = "SetActiveProfile")]
            pub async fn set_active_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                id: &str,
            ) -> bool {
                if !profile_label_within_limit("SetActiveProfile", "id", id) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let id = id.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_active_profile(&id),
                )
                .await
            }

            #[zbus(name = "ApplyProfile")]
            pub async fn apply_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                profile_json: &str,
            ) -> bool {
                if !payload_within_limit("ApplyProfile", profile_json) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let requires_manage_hw = match classify_profile_json_async(profile_json).await {
                    Ok(requires_manage_hw) => requires_manage_hw,
                    Err(err) => {
                        tracing::debug!(
                            "Rejecting invalid profile JSON on ApplyProfile: {:?}",
                            sanitize_log_arg(&err)
                        );
                        return false;
                    }
                };
                if requires_manage_hw
                    && !self
                        .authorizer
                        .check_auth(conn, sender, AuthAction::ManageHardware)
                        .await
                {
                    return false;
                }
                let profile_json = profile_json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.apply_profile(&profile_json),
                )
                .await
            }

            #[zbus(name = "GetProfilesJSON")]
            pub async fn get_profiles_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_profiles_json()).await
            }

            #[zbus(name = "GetCustomProfilesJSON")]
            pub async fn get_custom_profiles_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_custom_profiles_json()).await
            }

            #[zbus(name = "SetFanProfileCPU")]
            pub async fn set_fan_profile_cpu(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                points_json: &str,
            ) -> bool {
                if !payload_within_limit("SetFanProfileCPU", points_json) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let Ok(requires_manage_hw) = classify_fan_points_json_async(points_json).await
                else {
                    return false;
                };
                if requires_manage_hw
                    && !self
                        .authorizer
                        .check_auth(conn, sender, AuthAction::ManageHardware)
                        .await
                {
                    return false;
                }
                let points_json = points_json.to_owned();
                self.offload_or_checked(
                    OffloadLane::PowerGpu,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_fan_profile_cpu(&points_json),
                )
                .await
            }

            #[zbus(name = "SetFanProfileDGPU")]
            pub async fn set_fan_profile_dgpu(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                points_json: &str,
            ) -> bool {
                if !payload_within_limit("SetFanProfileDGPU", points_json) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let Ok(requires_manage_hw) = classify_fan_points_json_async(points_json).await
                else {
                    return false;
                };
                if requires_manage_hw
                    && !self
                        .authorizer
                        .check_auth(conn, sender, AuthAction::ManageHardware)
                        .await
                {
                    return false;
                }
                let points_json = points_json.to_owned();
                self.offload_or_checked(
                    OffloadLane::PowerGpu,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_fan_profile_dgpu(&points_json),
                )
                .await
            }

            #[zbus(name = "ApplyFanProfiles")]
            pub async fn apply_fan_profiles(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                fan_profiles_json: &str,
            ) -> bool {
                if !payload_within_limit("ApplyFanProfiles", fan_profiles_json) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let (pump_res, requires_manage_hw) =
                    classify_fan_profile_json_async(fan_profiles_json).await;
                if let Err(reason) = pump_res {
                    tracing::warn!(%reason, "Rejecting ApplyFanProfiles with invalid/forbidden pump curve");
                    return false;
                }
                if requires_manage_hw
                    && !self
                        .authorizer
                        .check_auth(conn, sender, AuthAction::ManageHardware)
                        .await
                {
                    return false;
                }
                let fan_profiles_json = fan_profiles_json.to_owned();
                self.offload_or_checked(
                    OffloadLane::PowerGpu,
                    conn,
                    sender,
                    || false,
                    move |b| b.apply_fan_profiles(&fan_profiles_json),
                )
                .await
            }

            #[zbus(name = "RevertFanProfiles")]
            pub async fn revert_fan_profiles(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::PowerGpu,
                    conn,
                    sender,
                    || false,
                    |b| b.revert_fan_profiles(),
                )
                .await
            }

            #[zbus(name = "HasTemporaryFanCurves")]
            pub async fn has_temporary_fan_curves(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| {
                    b.has_temporary_fan_curves()
                })
                .await
            }

            #[zbus(name = "GetDefaultProfilesJSON")]
            pub async fn get_default_profiles_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_default_profiles_json()).await
            }

            #[zbus(name = "GetCpuFrequencyLimitsJSON")]
            pub async fn get_cpu_frequency_limits_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_cpu_frequency_limits_json()).await
            }

            #[zbus(name = "GetDefaultValuesProfileJSON")]
            pub async fn get_default_values_profile_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_default_values_profile_json()).await
            }

            #[zbus(name = "AddCustomProfile")]
            pub async fn add_custom_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                profile_json: &str,
            ) -> bool {
                if !payload_within_limit("AddCustomProfile", profile_json) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let requires_manage_hw = match classify_profile_json_async(profile_json).await {
                    Ok(requires_manage_hw) => requires_manage_hw,
                    Err(err) => {
                        tracing::debug!(
                            "Rejecting invalid profile JSON on AddCustomProfile: {:?}",
                            sanitize_log_arg(&err)
                        );
                        return false;
                    }
                };
                if requires_manage_hw
                    && !self
                        .authorizer
                        .check_auth(conn, sender, AuthAction::ManageHardware)
                        .await
                {
                    return false;
                }
                let profile_json = profile_json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.add_custom_profile(&profile_json),
                )
                .await
            }

            #[zbus(name = "SaveCustomProfile")]
            pub async fn save_custom_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                profile_json: &str,
            ) -> bool {
                if !payload_within_limit("SaveCustomProfile", profile_json) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let requires_manage_hw = match classify_profile_json_async(profile_json).await {
                    Ok(requires_manage_hw) => requires_manage_hw,
                    Err(err) => {
                        tracing::debug!(
                            "Rejecting invalid profile JSON on SaveCustomProfile: {:?}",
                            sanitize_log_arg(&err)
                        );
                        return false;
                    }
                };
                if requires_manage_hw
                    && !self
                        .authorizer
                        .check_auth(conn, sender, AuthAction::ManageHardware)
                        .await
                {
                    return false;
                }
                let profile_json = profile_json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.save_custom_profile(&profile_json),
                )
                .await
            }

            #[zbus(name = "DeleteCustomProfile")]
            pub async fn delete_custom_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                profile_id: &str,
            ) -> bool {
                if !profile_label_within_limit("DeleteCustomProfile", "profile_id", profile_id) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let profile_id = profile_id.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.delete_custom_profile(&profile_id),
                )
                .await
            }

            #[zbus(name = "UpdateCustomProfile")]
            pub async fn update_custom_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                profile_json: &str,
            ) -> bool {
                if !payload_within_limit("UpdateCustomProfile", profile_json) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let requires_manage_hw = match classify_profile_json_async(profile_json).await {
                    Ok(requires_manage_hw) => requires_manage_hw,
                    Err(err) => {
                        tracing::debug!(
                            "Rejecting invalid profile JSON on UpdateCustomProfile: {:?}",
                            sanitize_log_arg(&err)
                        );
                        return false;
                    }
                };
                if requires_manage_hw
                    && !self
                        .authorizer
                        .check_auth(conn, sender, AuthAction::ManageHardware)
                        .await
                {
                    return false;
                }
                let profile_json = profile_json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.update_custom_profile(&profile_json),
                )
                .await
            }

            #[zbus(name = "GetFanProfile")]
            pub async fn get_fan_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                name: &str,
            ) -> String {
                if !profile_label_within_limit("GetFanProfile", "name", name) {
                    return "{}".to_string();
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                let name = name.to_owned();
                self.offload_or(OffloadLane::Read, || "{}".to_string(), move |b| b.get_fan_profile(&name)).await
            }

            #[zbus(name = "GetFanProfileNames")]
            pub async fn get_fan_profile_names(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_fan_profile_names()).await
            }

            #[zbus(name = "SetFanProfile")]
            pub async fn set_fan_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                name: &str,
                json: &str,
            ) -> bool {
                if !profile_label_within_limit("SetFanProfile", "name", name)
                    || !payload_within_limit("SetFanProfile", json)
                {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let (pump_res, requires_manage_hw) =
                    classify_fan_profile_json_async(json).await;
                if let Err(reason) = pump_res {
                    tracing::warn!(%reason, "Rejecting SetFanProfile with invalid/forbidden pump curve");
                    return false;
                }
                if requires_manage_hw
                    && !self
                        .authorizer
                        .check_auth(conn, sender, AuthAction::ManageHardware)
                        .await
                {
                    return false;
                }
                let name = name.to_owned();
                let json = json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_fan_profile(&name, &json),
                )
                .await
            }

            #[zbus(name = "GetSettingsJSON")]
            pub async fn get_settings_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_settings_json()).await
            }

            #[zbus(name = "SetStateMap")]
            pub async fn set_state_map(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                state: &str,
                profile_id: &str,
            ) -> bool {
                if !identifier_within_limit("SetStateMap", "state", state)
                    || !profile_label_within_limit("SetStateMap", "profile_id", profile_id)
                {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let state = state.to_owned();
                let profile_id = profile_id.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_state_map(&state, &profile_id),
                )
                .await
            }

            #[zbus(name = "SetBatchStateMap")]
            pub async fn set_batch_state_map(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                state_map_json: &str,
            ) -> bool {
                if !payload_within_limit("SetBatchStateMap", state_map_json)
                    || !json_depth_within_limit("SetBatchStateMap", state_map_json)
                {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let state_map_json = state_map_json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_batch_state_map(&state_map_json),
                )
                .await
            }

            #[zbus(name = "ODMProfilesAvailable")]
            pub async fn odm_profiles_available(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> Vec<String> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return Vec::new();
                }
                self.offload_or(OffloadLane::Read, || Vec::new(), |b| b.odm_profiles_available()).await
            }

            #[zbus(name = "ODMPowerLimitsJSON")]
            pub async fn odm_power_limits_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.odm_power_limits_json()).await
            }

            #[zbus(name = "GetKeyboardBacklightCapabilitiesJSON")]
            pub async fn get_keyboard_backlight_capabilities_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| b.get_keyboard_backlight_capabilities_json()).await
            }

            #[zbus(name = "GetKeyboardBacklightStatesJSON")]
            pub async fn get_keyboard_backlight_states_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_keyboard_backlight_states_json()).await
            }

            #[zbus(name = "SetKeyboardBacklightStatesJSON")]
            pub async fn set_keyboard_backlight_states_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                keyboard_backlight_states_json: &str,
            ) -> bool {
                if !payload_within_limit(
                    "SetKeyboardBacklightStatesJSON",
                    keyboard_backlight_states_json,
                ) || !json_depth_within_limit(
                    "SetKeyboardBacklightStatesJSON",
                    keyboard_backlight_states_json,
                ) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let keyboard_backlight_states_json = keyboard_backlight_states_json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Lighting,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_keyboard_backlight_states_json(&keyboard_backlight_states_json),
                )
                .await
            }

            #[zbus(name = "GetCustomKeyboardProfilesJSON")]
            pub async fn get_custom_keyboard_profiles_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_custom_keyboard_profiles_json()).await
            }

            #[zbus(name = "SaveCustomKeyboardProfile")]
            pub async fn save_custom_keyboard_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                id: &str,
                name: &str,
                json: &str,
            ) -> bool {
                if !crate::is_valid_profile_label(id)
                    || !crate::is_valid_profile_label(name)
                    || !payload_within_limit("SaveCustomKeyboardProfile", json)
                    || !json_depth_within_limit("SaveCustomKeyboardProfile", json)
                {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let id = id.to_owned();
                let name = name.to_owned();
                let json = json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Lighting,
                    conn,
                    sender,
                    || false,
                    move |b| b.save_custom_keyboard_profile(&id, &name, &json),
                )
                .await
            }

            #[zbus(name = "DeleteCustomKeyboardProfile")]
            pub async fn delete_custom_keyboard_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                id: &str,
            ) -> bool {
                if !crate::is_valid_profile_label(id) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let id = id.to_owned();
                self.offload_or_checked(
                    OffloadLane::Lighting,
                    conn,
                    sender,
                    || false,
                    move |b| b.delete_custom_keyboard_profile(&id),
                )
                .await
            }

            #[zbus(name = "GetCustomFanProfilesJSON")]
            pub async fn get_custom_fan_profiles_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_custom_fan_profiles_json()).await
            }

            #[zbus(name = "SaveCustomFanProfile")]
            pub async fn save_custom_fan_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                id: &str,
                name: &str,
                json: &str,
            ) -> bool {
                if !payload_within_limit("SaveCustomFanProfile", json)
                    || !crate::is_valid_profile_label(id)
                    || !crate::is_valid_profile_label(name)
                {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let (pump_res, requires_manage_hw) =
                    classify_fan_profile_json_async(json).await;
                if let Err(reason) = pump_res {
                    tracing::warn!(%reason, "Rejecting SaveCustomFanProfile with invalid/forbidden pump curve");
                    return false;
                }
                if requires_manage_hw
                    && !self
                        .authorizer
                        .check_auth(conn, sender, AuthAction::ManageHardware)
                        .await
                {
                    return false;
                }
                let id = id.to_owned();
                let name = name.to_owned();
                let json = json.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.save_custom_fan_profile(&id, &name, &json),
                )
                .await
            }

            #[zbus(name = "DeleteCustomFanProfile")]
            pub async fn delete_custom_fan_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                id: &str,
            ) -> bool {
                if !crate::is_valid_profile_label(id) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                let id = id.to_owned();
                self.offload_or_checked(
                    OffloadLane::Profile,
                    conn,
                    sender,
                    || false,
                    move |b| b.delete_custom_fan_profile(&id),
                )
                .await
            }

            #[zbus(name = "GetFansMinSpeed")]
            pub async fn get_fans_min_speed(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return 0;
                }
                self.offload_or(OffloadLane::Read, || 0, |b| b.get_fans_min_speed()).await
            }

            #[zbus(name = "GetFansOffAvailable")]
            pub async fn get_fans_off_available(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_fans_off_available()).await
            }

            #[zbus(name = "GetChargingProfilesAvailable")]
            pub async fn get_charging_profiles_available(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_charging_profiles_available()).await
            }

            #[zbus(name = "GetCurrentChargingProfile")]
            pub async fn get_current_charging_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return String::new();
                }
                self.offload_or(OffloadLane::Read, || String::new(), |b| b.get_current_charging_profile()).await
            }

            #[zbus(name = "SetChargingProfile")]
            pub async fn set_charging_profile(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                profile_descriptor: &str,
            ) -> bool {
                if !identifier_within_limit("SetChargingProfile", "profile_descriptor", profile_descriptor) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                let profile_descriptor = profile_descriptor.to_owned();
                self.offload_or_checked(
                    OffloadLane::Charging,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_charging_profile(&profile_descriptor),
                )
                .await
            }

            #[zbus(name = "GetChargingPrioritiesAvailable")]
            pub async fn get_charging_priorities_available(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_charging_priorities_available()).await
            }

            #[zbus(name = "GetCurrentChargingPriority")]
            pub async fn get_current_charging_priority(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return String::new();
                }
                self.offload_or(OffloadLane::Read, || String::new(), |b| b.get_current_charging_priority()).await
            }

            #[zbus(name = "SetChargingPriority")]
            pub async fn set_charging_priority(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                priority_descriptor: &str,
            ) -> bool {
                if !identifier_within_limit("SetChargingPriority", "priority_descriptor", priority_descriptor) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                let priority_descriptor = priority_descriptor.to_owned();
                self.offload_or_checked(
                    OffloadLane::Charging,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_charging_priority(&priority_descriptor),
                )
                .await
            }

            #[zbus(name = "GetChargeStartAvailableThresholds")]
            pub async fn get_charge_start_available_thresholds(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_charge_start_available_thresholds()).await
            }

            #[zbus(name = "GetChargeEndAvailableThresholds")]
            pub async fn get_charge_end_available_thresholds(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_charge_end_available_thresholds()).await
            }

            #[zbus(name = "GetChargeStartThreshold")]
            pub async fn get_charge_start_threshold(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return -1;
                }
                self.offload_or(OffloadLane::Read, || -1, |b| b.get_charge_start_threshold()).await
            }

            #[zbus(name = "GetChargeEndThreshold")]
            pub async fn get_charge_end_threshold(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return -1;
                }
                self.offload_or(OffloadLane::Read, || -1, |b| b.get_charge_end_threshold()).await
            }

            #[zbus(name = "SetChargeStartThreshold")]
            pub async fn set_charge_start_threshold(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                value: i32,
            ) -> bool {
                if !crate::CHARGE_START_THRESHOLD_RANGE.contains(&value) {
                    tracing::debug!("Rejecting out-of-range charge start threshold {value} on D-Bus");
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Charging,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_charge_start_threshold(value),
                )
                .await
            }

            #[zbus(name = "SetChargeEndThreshold")]
            pub async fn set_charge_end_threshold(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                value: i32,
            ) -> bool {
                if !crate::CHARGE_END_THRESHOLD_RANGE.contains(&value) {
                    tracing::debug!("Rejecting out-of-range charge end threshold {value} on D-Bus");
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Charging,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_charge_end_threshold(value),
                )
                .await
            }

            #[zbus(name = "GetChargeType")]
            pub async fn get_charge_type(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return String::new();
                }
                self.offload_or(OffloadLane::Read, || String::new(), |b| b.get_charge_type()).await
            }

            #[zbus(name = "SetChargeType")]
            pub async fn set_charge_type(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                type_val: &str,
            ) -> bool {
                if !identifier_within_limit("SetChargeType", "type_val", type_val) {
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                let type_val = type_val.to_owned();
                self.offload_or_checked(
                    OffloadLane::Charging,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_charge_type(&type_val),
                )
                .await
            }

            #[zbus(name = "GetFnLockSupported")]
            pub async fn get_fn_lock_supported(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_fn_lock_supported()).await
            }

            #[zbus(name = "GetFnLockStatus")]
            pub async fn get_fn_lock_status(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_fn_lock_status()).await
            }

            #[zbus(name = "SetFnLockStatus")]
            pub async fn set_fn_lock_status(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                status: bool,
            ) -> zbus::fdo::Result<()> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "Polkit authorization denied".into(),
                    ));
                }
                self.offload_fdo_result(
                    OffloadLane::Misc,
                    conn,
                    sender,
                    move |b| b.set_fn_lock_status(status),
                )
                .await
            }

            #[zbus(name = "SetSensorDataCollectionStatus")]
            pub async fn set_sensor_data_collection_status(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                status: bool,
            ) -> zbus::fdo::Result<()> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "Polkit authorization denied".into(),
                    ));
                }
                self.offload_fdo_result(OffloadLane::Misc, conn, sender, move |b| {
                    b.set_sensor_data_collection_status(status)
                })
                .await
            }

            #[zbus(name = "GetSensorDataCollectionStatus")]
            pub async fn get_sensor_data_collection_status(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_sensor_data_collection_status()).await
            }

            #[zbus(name = "SetDGpuD0Metrics")]
            pub async fn set_dgpu_d0_metrics(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                status: bool,
            ) -> zbus::fdo::Result<()> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "Polkit authorization denied".into(),
                    ));
                }
                self.offload_fdo_result(OffloadLane::PowerGpu, conn, sender, move |b| {
                    b.set_dgpu_d0_metrics(status)
                })
                .await
            }

            #[zbus(name = "GetNVIDIAPowerCTRLDefaultPowerLimit")]
            pub async fn get_nvidia_power_ctrl_default_power_limit(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return 0;
                }
                self.offload_or(OffloadLane::Read, || 0, |b| b.get_nvidia_power_ctrl_default_power_limit()).await
            }

            #[zbus(name = "GetNVIDIAPowerCTRLMaxPowerLimit")]
            pub async fn get_nvidia_power_ctrl_max_power_limit(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return 0;
                }
                self.offload_or(OffloadLane::Read, || 0, |b| b.get_nvidia_power_ctrl_max_power_limit()).await
            }

            #[zbus(name = "GetNVIDIAPowerCTRLAvailable")]
            pub async fn get_nvidia_power_ctrl_available(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_nvidia_power_ctrl_available()).await
            }

            #[zbus(name = "SetNVIDIAPowerOffset")]
            pub async fn set_nvidia_power_offset(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                offset: i32,
            ) -> bool {
                if !crate::NVIDIA_POWER_OFFSET_RANGE.contains(&offset) {
                    tracing::debug!("Rejecting out-of-range NVIDIA power offset {offset} on D-Bus");
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::PowerGpu,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_nvidia_power_offset(offset),
                )
                .await
            }

            #[zbus(name = "GetAvailableGovernors")]
            pub async fn get_available_governors(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_available_governors()).await
            }

            #[zbus(name = "GetAvailableEPPs")]
            pub async fn get_available_epps(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_available_epps()).await
            }

            #[zbus(name = "GetCpuCoreCount")]
            pub async fn get_cpu_core_count(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return 0;
                }
                self.offload_or(OffloadLane::Read, || 0, |b| b.get_cpu_core_count()).await
            }

            #[zbus(name = "GetCpuTopologyJSON")]
            pub async fn get_cpu_topology_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "[]".to_string();
                }
                self.offload_or(OffloadLane::Read, || "[]".to_string(), |b| b.get_cpu_topology_json()).await
            }

            #[zbus(name = "GetWaterCoolerAvailable")]
            pub async fn get_water_cooler_available(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_water_cooler_available()).await
            }

            #[zbus(name = "GetWaterCoolerConnected")]
            pub async fn get_water_cooler_connected(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_water_cooler_connected()).await
            }

            #[zbus(name = "GetWaterCoolerFanSpeed")]
            pub async fn get_water_cooler_fan_speed(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return -1;
                }
                self.offload_or(OffloadLane::Read, || -1, |b| b.get_water_cooler_fan_speed()).await
            }

            #[zbus(name = "GetWaterCoolerPumpLevel")]
            pub async fn get_water_cooler_pump_level(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return -1;
                }
                self.offload_or(OffloadLane::Read, || -1, |b| b.get_water_cooler_pump_level()).await
            }

            #[zbus(name = "EnableWaterCooler")]
            pub async fn enable_water_cooler(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                enable: bool,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                let action = if enable {
                    AuthAction::Control
                } else {
                    AuthAction::ManageHardware
                };
                if !self.authorizer.check_auth(conn, sender, action).await {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Cooler,
                    conn,
                    sender,
                    || false,
                    move |b| b.enable_water_cooler(enable),
                )
                .await
            }

            #[zbus(name = "IsWaterCoolerEnabled")]
            pub async fn is_water_cooler_enabled(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.is_water_cooler_enabled()).await
            }

            #[zbus(name = "SetWaterCoolerFanSpeed")]
            pub async fn set_water_cooler_fan_speed(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                duty_cycle_percent: i32,
            ) -> bool {
                if !(0..=100).contains(&duty_cycle_percent) {
                    tracing::debug!(
                        "Rejecting out-of-range water cooler fan speed {duty_cycle_percent} on D-Bus"
                    );
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                let action = if duty_cycle_percent == 0 {
                    AuthAction::ManageHardware
                } else {
                    AuthAction::Control
                };
                if !self.authorizer.check_auth(conn, sender, action).await {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Cooler,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_water_cooler_fan_speed(duty_cycle_percent),
                )
                .await
            }

            #[zbus(name = "SetWaterCoolerPumpVoltage")]
            pub async fn set_water_cooler_pump_voltage(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                voltage: i32,
            ) -> bool {
                if voltage == FORBIDDEN_PUMP_VOLTAGE_CODE {
                    tracing::debug!(
                        "Rejecting forbidden water cooler pump voltage code {} (V12) on D-Bus",
                        voltage
                    );
                    return false;
                }
                if !is_valid_pump_voltage_code(voltage) {
                    tracing::debug!(
                        "Rejecting invalid water cooler pump voltage code {} on D-Bus",
                        voltage
                    );
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Cooler,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_water_cooler_pump_voltage(voltage),
                )
                .await
            }

            #[zbus(name = "SetWaterCoolerLEDColor")]
            pub async fn set_water_cooler_led_color(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                red: i32,
                green: i32,
                blue: i32,
                mode_val: i32,
            ) -> bool {
                if !(0..=255).contains(&red)
                    || !(0..=255).contains(&green)
                    || !(0..=255).contains(&blue)
                    || !(0..=3).contains(&mode_val)
                {
                    tracing::debug!(
                        "Rejecting out-of-range water cooler LED params ({red}, {green}, {blue}, {mode_val}) on D-Bus"
                    );
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Cooler,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_water_cooler_led_color(red, green, blue, mode_val),
                )
                .await
            }

            #[zbus(name = "TurnOffWaterCoolerLED")]
            pub async fn turn_off_water_cooler_led(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Cooler,
                    conn,
                    sender,
                    || false,
                    |b| b.turn_off_water_cooler_led(),
                )
                .await
            }

            #[zbus(name = "TurnOffWaterCoolerFan")]
            pub async fn turn_off_water_cooler_fan(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Cooler,
                    conn,
                    sender,
                    || false,
                    |b| b.turn_off_water_cooler_fan(),
                )
                .await
            }

            #[zbus(name = "TurnOffWaterCoolerPump")]
            pub async fn turn_off_water_cooler_pump(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Cooler,
                    conn,
                    sender,
                    || false,
                    |b| b.turn_off_water_cooler_pump(),
                )
                .await
            }

            #[zbus(name = "IsWaterCoolerAutoControlEnabled")]
            pub async fn is_water_cooler_auto_control_enabled(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.is_water_cooler_auto_control_enabled()).await
            }

            #[zbus(name = "SetWaterCoolerAutoControl")]
            pub async fn set_water_cooler_auto_control(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                enabled: bool,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                let action = if enabled {
                    AuthAction::Control
                } else {
                    AuthAction::ManageHardware
                };
                if !self.authorizer.check_auth(conn, sender, action).await {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Cooler,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_water_cooler_auto_control(enabled),
                )
                .await
            }

            #[zbus(name = "GetWaterCoolerSupported")]
            pub async fn get_water_cooler_supported(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_water_cooler_supported()).await
            }

            #[zbus(name = "GetCTGPAdjustmentSupported")]
            pub async fn get_ctgp_adjustment_supported(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_ctgp_adjustment_supported()).await
            }

            #[zbus(name = "GetHwpDynamicBoostSupported")]
            pub async fn get_hwp_dynamic_boost_supported(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> bool {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return false;
                }
                self.offload_or(OffloadLane::Read, || false, |b| b.get_hwp_dynamic_boost_supported()).await
            }

            #[zbus(name = "GetMonitorDataSince")]
            pub async fn get_monitor_data_since(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                since_timestamp_ms: i64,
            ) -> Vec<u8> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return Vec::new();
                }
                if since_timestamp_ms < 0 {
                    return Vec::new();
                }
                self.offload_or(OffloadLane::Read, || Vec::new(), move |b| b.get_monitor_data_since(since_timestamp_ms)).await
            }

            #[zbus(name = "SetMonitorHistoryHorizon")]
            pub async fn set_monitor_history_horizon(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                seconds: i32,
            ) -> zbus::fdo::Result<()> {
                if !(1..=86_400).contains(&seconds) {
                    return Err(zbus::fdo::Error::InvalidArgs(format!(
                        "monitor history horizon {seconds} out of range 1..=86400"
                    )));
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Control)
                    .await
                {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "Polkit authorization denied".into(),
                    ));
                }
                self.offload_fdo_result(OffloadLane::Misc, conn, sender, move |b| {
                    b.set_monitor_history_horizon(seconds)
                })
                .await
            }

            #[zbus(name = "GetMonitorHistoryHorizon")]
            pub async fn get_monitor_history_horizon(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return 0;
                }
                self.offload_or(OffloadLane::Read, || 0, |b| b.get_monitor_history_horizon()).await
            }

            #[zbus(name = "GetCpuFrequencyMHz")]
            pub async fn get_cpu_frequency_mhz(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return 0;
                }
                self.offload_or(OffloadLane::Read, || 0, |b| b.get_cpu_frequency_mhz()).await
            }

            #[zbus(name = "GetModeButtonAction")]
            pub async fn get_mode_button_action(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return String::new();
                }
                self.offload_or(OffloadLane::Read, || String::new(), |b| {
                    b.get_mode_button_action()
                })
                .await
            }

            #[zbus(name = "SetModeButtonAction")]
            pub async fn set_mode_button_action(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                action: &str,
            ) -> bool {
                if !identifier_within_limit("SetModeButtonAction", "action", action) {
                    return false;
                }
                if !is_valid_mode_button_action(action) {
                    tracing::debug!(
                        "Rejecting invalid mode button action {:?} on D-Bus",
                        sanitize_log_arg(action)
                    );
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                let action = action.to_owned();
                self.offload_or_checked(
                    OffloadLane::Misc,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_mode_button_action(action),
                )
                .await
            }

            #[zbus(name = "GetLightbarPowerLimitPercent")]
            pub async fn get_lightbar_power_limit_percent(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> i32 {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return 0;
                }
                self.offload_or(
                    OffloadLane::Read,
                    || 0,
                    |b| b.get_lightbar_power_limit_percent(),
                )
                .await
            }

            #[zbus(name = "SetLightbarPowerLimitPercent")]
            pub async fn set_lightbar_power_limit_percent(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                percent: i32,
            ) -> bool {
                let min_pct = i32::from(ucc_core::MIN_LIGHTBAR_POWER_LIMIT_PERCENT);
                let max_pct = i32::from(ucc_core::MAX_LIGHTBAR_POWER_LIMIT_PERCENT);
                if !(min_pct..=max_pct).contains(&percent) {
                    tracing::debug!(
                        percent,
                        "Rejecting out-of-range lightbar power limit percent on D-Bus"
                    );
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                self.offload_or_checked(
                    OffloadLane::Misc,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_lightbar_power_limit_percent(percent),
                )
                .await
            }

            #[zbus(name = "GetHotkeyActionsJSON")]
            pub async fn get_hotkey_actions_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> String {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return "{}".to_string();
                }
                self.offload_or(OffloadLane::Read, || "{}".to_string(), |b| {
                    b.get_hotkey_actions_json()
                })
                .await
            }

            #[zbus(name = "SetHotkeyAction")]
            pub async fn set_hotkey_action(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                key: &str,
                action: &str,
            ) -> bool {
                if !identifier_within_limit("SetHotkeyAction", "key", key)
                    || !identifier_within_limit("SetHotkeyAction", "action", action)
                {
                    return false;
                }
                if !is_valid_hotkey_id(key)
                    || !is_valid_hotkey_action(action)
                    || (action == "firmware" && key != "mode_button")
                {
                    tracing::debug!(
                        "Rejecting invalid hotkey mapping {:?} -> {:?} on D-Bus",
                        sanitize_log_arg(key),
                        sanitize_log_arg(action)
                    );
                    return false;
                }
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::ManageHardware)
                    .await
                {
                    return false;
                }
                let key = key.to_owned();
                let action = action.to_owned();
                self.offload_or_checked(
                    OffloadLane::Misc,
                    conn,
                    sender,
                    || false,
                    move |b| b.set_hotkey_action(key, action),
                )
                .await
            }

            #[zbus(name = "GetCapabilitiesJSON")]
            pub async fn get_capabilities_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> zbus::fdo::Result<String> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "Polkit authorization denied for GetCapabilitiesJSON".to_string(),
                    ));
                }
                self.offload_try(OffloadLane::Read, None, |b| b.get_capabilities_json())
                    .await
                    .map_err(zbus::fdo::Error::Failed)
            }

            #[zbus(name = "ExecuteActionJSON")]
            pub async fn execute_action_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
                request_json: &str,
            ) -> String {
                let reject_json = |err: ucc_contracts::ActionError| {
                    let dto = ucc_contracts::ExecuteActionResponseDto {
                        contract_version: ucc_contracts::CONTRACT_VERSION,
                        correlation_id: 0,
                        outcome: ucc_contracts::ActionOutcome::Rejected(err),
                    };
                    serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
                };
                // F-38: Enforce baseline Read authorization BEFORE returning detailed parse,
                // payload-size, or deadline diagnostics (auth-before-parse parity with ipc.rs).
                let ingress_now = self.lanes.clock.now();
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return reject_json(ucc_contracts::ActionError::non_retryable(
                        ucc_contracts::ActionErrorCode::AuthDenied,
                        "Polkit authorization denied for ExecuteActionJSON",
                    ));
                }
                if !payload_within_limit("ExecuteActionJSON", request_json) {
                    return reject_json(ucc_contracts::ActionError::non_retryable(
                        ucc_contracts::ActionErrorCode::ValidationError,
                        "requestJson exceeds 256 KiB payload limit",
                    ));
                }
                let owned_request = request_json.to_string();
                let pre_auth_res = {
                    let permit = match tokio::time::timeout(
                        Duration::from_millis(250),
                        Arc::clone(pre_auth_classify_semaphore()).acquire_owned(),
                    )
                    .await
                    {
                        Ok(Ok(p)) => p,
                        _ => {
                            return reject_json(ucc_contracts::ActionError::retryable(
                                ucc_contracts::ActionErrorCode::QueueFull,
                                "pre-auth classification busy",
                            ));
                        }
                    };
                    match tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        let parsed =
                            ucc_contracts::ActionRequest::parse_raw_pre_auth(&owned_request)?;
                        let validation = match parsed.validate_pre_auth_and_privilege() {
                            Ok(priv_lvl) => Ok(priv_lvl),
                            Err(err) => Err((err, parsed.best_effort_required_privilege())),
                        };
                        Ok::<_, ucc_contracts::ActionError>((parsed, validation))
                    })
                    .await
                    {
                        Ok(res) => res,
                        Err(_) => {
                            return reject_json(ucc_contracts::ActionError::retryable(
                                ucc_contracts::ActionErrorCode::Unknown,
                                "pre-auth classification worker failed",
                            ));
                        }
                    }
                };
                let (parsed, validation_res) = match pre_auth_res {
                    Ok(pair) => pair,
                    Err(mut err) => {
                        tracing::debug!(
                            "Rejecting invalid D-Bus JSON payload on ExecuteActionJSON: {}",
                            sanitize_log_arg(&err.message)
                        );
                        if err.message.len() > 256 {
                            let mut cut = 256;
                            while cut > 0 && !err.message.is_char_boundary(cut) {
                                cut -= 1;
                            }
                            err.message.truncate(cut);
                        }
                        return reject_json(err);
                    }
                };
                let deadline = parsed.deadline_ms.and_then(|ms| {
                    ingress_now.checked_add(std::time::Duration::from_millis(ms))
                });
                let base_required = match validation_res {
                    Ok(base_required) => base_required,
                    Err((mut err, best_effort_priv)) => {
                        let required_auth = match best_effort_priv {
                            ucc_contracts::PrivilegeLevel::Control => Some(AuthAction::Control),
                            ucc_contracts::PrivilegeLevel::ManageHardware => {
                                Some(AuthAction::ManageHardware)
                            }
                            ucc_contracts::PrivilegeLevel::Read
                            | ucc_contracts::PrivilegeLevel::ManagePlugins => None,
                        };
                        if let Some(auth_action) = required_auth {
                            let auth_ok = if let Some(dl) = deadline {
                                let now = self.lanes.clock.now();
                                if now >= dl {
                                    let dto = ucc_contracts::ExecuteActionResponseDto {
                                        contract_version: ucc_contracts::CONTRACT_VERSION,
                                        correlation_id: 0,
                                        outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                                    };
                                    return serde_json::to_string(&dto)
                                        .unwrap_or_else(|_| "{}".to_string());
                                }
                                let rem = dl.saturating_duration_since(now);
                                match tokio::time::timeout(
                                    rem,
                                    self.authorizer.check_auth(conn, sender, auth_action),
                                )
                                .await
                                {
                                    Ok(ok) => ok,
                                    Err(_) => {
                                        let dto = ucc_contracts::ExecuteActionResponseDto {
                                            contract_version: ucc_contracts::CONTRACT_VERSION,
                                            correlation_id: 0,
                                            outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                                        };
                                        return serde_json::to_string(&dto)
                                            .unwrap_or_else(|_| "{}".to_string());
                                    }
                                }
                            } else {
                                self.authorizer.check_auth(conn, sender, auth_action).await
                            };
                            if !auth_ok {
                                return reject_json(ucc_contracts::ActionError::non_retryable(
                                    ucc_contracts::ActionErrorCode::AuthDenied,
                                    "Polkit authorization denied for ExecuteActionJSON",
                                ));
                            }
                        }
                        if err.message.len() > 256 {
                            let mut cut = 256;
                            while cut > 0 && !err.message.is_char_boundary(cut) {
                                cut -= 1;
                            }
                            err.message.truncate(cut);
                        }
                        return reject_json(err);
                    }
                };
                // `validate_pre_auth_and_privilege` already parsed and classified any embedded `profile_json`.
                let required = base_required;
                let (auth_action, granted) = match required {
                    ucc_contracts::PrivilegeLevel::Read => {
                        (AuthAction::Read, ucc_contracts::PrivilegeLevel::Read)
                    }
                    ucc_contracts::PrivilegeLevel::Control => {
                        (AuthAction::Control, ucc_contracts::PrivilegeLevel::Control)
                    }
                    ucc_contracts::PrivilegeLevel::ManageHardware => (
                        AuthAction::ManageHardware,
                        ucc_contracts::PrivilegeLevel::ManageHardware,
                    ),
                    ucc_contracts::PrivilegeLevel::ManagePlugins => {
                        return reject_json(ucc_contracts::ActionError::non_retryable(
                            ucc_contracts::ActionErrorCode::UnsupportedInVersion,
                            "ManagePlugins actions are reserved and rejected in v1.1/v1.2",
                        ));
                    }
                };
                if auth_action != AuthAction::Read {
                    let auth_ok = if let Some(dl) = deadline {
                        let now = self.lanes.clock.now();
                        if now >= dl {
                            let dto = ucc_contracts::ExecuteActionResponseDto {
                                contract_version: ucc_contracts::CONTRACT_VERSION,
                                correlation_id: 0,
                                outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                            };
                            return serde_json::to_string(&dto)
                                .unwrap_or_else(|_| "{}".to_string());
                        }
                        let rem = dl.saturating_duration_since(now);
                        match tokio::time::timeout(
                            rem,
                            self.authorizer.check_auth(conn, sender, auth_action),
                        )
                        .await
                        {
                            Ok(ok) => ok,
                            Err(_) => {
                                let dto = ucc_contracts::ExecuteActionResponseDto {
                                    contract_version: ucc_contracts::CONTRACT_VERSION,
                                    correlation_id: 0,
                                    outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                                };
                                return serde_json::to_string(&dto)
                                    .unwrap_or_else(|_| "{}".to_string());
                            }
                        }
                    } else {
                        self.authorizer.check_auth(conn, sender, auth_action).await
                    };
                    if !auth_ok {
                        return reject_json(ucc_contracts::ActionError::non_retryable(
                            ucc_contracts::ActionErrorCode::AuthDenied,
                            "Polkit authorization denied for ExecuteActionJSON",
                        ));
                    }
                }
                if deadline.is_some_and(|dl| self.lanes.clock.now() >= dl) {
                    let dto = ucc_contracts::ExecuteActionResponseDto {
                        contract_version: ucc_contracts::CONTRACT_VERSION,
                        correlation_id: 0,
                        outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                    };
                    return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
                }
                let Some(sender_str) = sender else {
                    return reject_json(ucc_contracts::ActionError::non_retryable(
                        ucc_contracts::ActionErrorCode::AuthDenied,
                        "Missing D-Bus sender identity for ExecuteActionJSON",
                    ));
                };
                let Some(caller_uid) = resolve_caller_unix_uid(
                    conn,
                    Some(sender_str),
                    deadline,
                    self.lanes.clock.as_ref(),
                )
                .await
                else {
                    if deadline.is_some_and(|dl| self.lanes.clock.now() >= dl) {
                        let dto = ucc_contracts::ExecuteActionResponseDto {
                            contract_version: ucc_contracts::CONTRACT_VERSION,
                            correlation_id: 0,
                            outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                        };
                        return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
                    }
                    return reject_json(ucc_contracts::ActionError::non_retryable(
                        ucc_contracts::ActionErrorCode::AuthDenied,
                        "Failed to resolve D-Bus caller Unix UID for ExecuteActionJSON",
                    ));
                };
                let acquires_session_bound = acquires_session_bound(&parsed);
                if acquires_session_bound {
                    let liveness_timeout = match deadline {
                        Some(dl) => {
                            let rem = dl.saturating_duration_since(self.lanes.clock.now());
                            if rem.is_zero() {
                                let dto = ucc_contracts::ExecuteActionResponseDto {
                                    contract_version: ucc_contracts::CONTRACT_VERSION,
                                    correlation_id: 0,
                                    outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                                };
                                return serde_json::to_string(&dto)
                                    .unwrap_or_else(|_| "{}".to_string());
                            }
                            Duration::from_secs(4).min(rem)
                        }
                        None => Duration::from_secs(4),
                    };
                    match sender_is_alive_with_timeout(conn, sender_str, liveness_timeout).await {
                        SenderLiveness::Alive => {}
                        SenderLiveness::Disconnected => {
                            self.backend.revoke_disconnected_client_fast(sender_str);
                            return reject_json(ucc_contracts::ActionError::non_retryable(
                                ucc_contracts::ActionErrorCode::ValidationError,
                                "D-Bus caller disconnected before SessionBound lease acquisition",
                            ));
                        }
                        SenderLiveness::TimedOut => {
                            if deadline.is_some_and(|dl| self.lanes.clock.now() >= dl) {
                                let dto = ucc_contracts::ExecuteActionResponseDto {
                                    contract_version: ucc_contracts::CONTRACT_VERSION,
                                    correlation_id: 0,
                                    outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                                };
                                return serde_json::to_string(&dto)
                                    .unwrap_or_else(|_| "{}".to_string());
                            }
                            return reject_json(ucc_contracts::ActionError::retryable(
                                ucc_contracts::ActionErrorCode::QueueFull,
                                "D-Bus caller liveness check timed out before SessionBound lease acquisition",
                            ));
                        }
                    }
                }
                if deadline.is_some_and(|dl| self.lanes.clock.now() >= dl) {
                    let dto = ucc_contracts::ExecuteActionResponseDto {
                        contract_version: ucc_contracts::CONTRACT_VERSION,
                        correlation_id: 0,
                        outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                    };
                    return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
                }
                let lane = offload_lane_for_action(&parsed.payload);
                let req_owned = request_json.to_owned();
                let caller = sender_str.to_owned();
                let worker_clock = deadline.map(|_| std::sync::Arc::clone(&self.lanes.clock));
                let (executed, out) = match self
                    .offload_try_with_deadline(lane, Some((conn, Some(sender_str))), deadline, move |b| {
                        let remaining_budget = deadline.zip(worker_clock.as_ref()).map(|(dl, clk)| {
                            dl.saturating_duration_since(clk.now())
                        });
                        if remaining_budget.is_some_and(|rem| rem.is_zero()) {
                            let dto = ucc_contracts::ExecuteActionResponseDto {
                                contract_version: ucc_contracts::CONTRACT_VERSION,
                                correlation_id: 0,
                                outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                            };
                            return (
                                false,
                                serde_json::to_string(&dto)
                                    .unwrap_or_else(|_| "{}".to_string()),
                            );
                        }
                        (
                            true,
                            b.execute_action_json_with_deadline(
                                &req_owned,
                                &caller,
                                Some(caller_uid),
                                granted,
                                false,
                                deadline,
                                remaining_budget,
                            ),
                        )
                    })
                    .await
                {
                    Ok(res) => res,
                    Err(msg) if msg.contains("disconnected before") => {
                        self.backend.revoke_disconnected_client_fast(sender_str);
                        return reject_json(ucc_contracts::ActionError::non_retryable(
                            ucc_contracts::ActionErrorCode::ValidationError,
                            msg,
                        ));
                    }
                    Err(msg) if msg.contains("busy") || msg.contains("timed out") => {
                        let is_busy = msg.contains("busy");
                        if acquires_session_bound {
                            let alive_timeout = match deadline {
                                Some(dl) => Duration::from_secs(4)
                                    .min(dl.saturating_duration_since(self.lanes.clock.now())),
                                None => Duration::from_secs(4),
                            };
                            if !alive_timeout.is_zero() {
                                match sender_is_alive_with_timeout(conn, sender_str, alive_timeout)
                                    .await
                                {
                                    SenderLiveness::Alive | SenderLiveness::TimedOut => {}
                                    SenderLiveness::Disconnected => {
                                        self.backend.revoke_disconnected_client_fast(sender_str);
                                        return reject_json(
                                            ucc_contracts::ActionError::non_retryable(
                                                ucc_contracts::ActionErrorCode::ValidationError,
                                                "D-Bus caller disconnected during SessionBound lease acquisition",
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                        if deadline.is_some_and(|dl| self.lanes.clock.now() >= dl) {
                            if is_busy {
                                let dto = ucc_contracts::ExecuteActionResponseDto {
                                    contract_version: ucc_contracts::CONTRACT_VERSION,
                                    correlation_id: 0,
                                    outcome:
                                        ucc_contracts::ActionOutcome::CancelledBeforeExecution,
                                };
                                return serde_json::to_string(&dto)
                                    .unwrap_or_else(|_| "{}".to_string());
                            }
                            if acquires_session_bound {
                                return reject_json(ucc_contracts::ActionError::non_retryable(
                                    ucc_contracts::ActionErrorCode::DeadlineExceeded,
                                    format!(
                                        "{msg}; reconcile lease state with GetActiveLeasesJSON"
                                    ),
                                ));
                            }
                            return reject_json(ucc_contracts::ActionError::retryable(
                                ucc_contracts::ActionErrorCode::DeadlineExceeded,
                                msg,
                            ));
                        }
                        if is_busy {
                            return reject_json(ucc_contracts::ActionError::retryable(
                                ucc_contracts::ActionErrorCode::QueueFull,
                                "ExecuteActionJSON offload lane busy".to_string(),
                            ));
                        }
                        if acquires_session_bound {
                            return reject_json(ucc_contracts::ActionError::non_retryable(
                                ucc_contracts::ActionErrorCode::DeadlineExceeded,
                                format!("{msg}; reconcile lease state with GetActiveLeasesJSON"),
                            ));
                        }
                        return reject_json(ucc_contracts::ActionError::retryable(
                            ucc_contracts::ActionErrorCode::DeadlineExceeded,
                            msg,
                        ));
                    }
                    Err(msg) => {
                        return reject_json(ucc_contracts::ActionError::non_retryable(
                            ucc_contracts::ActionErrorCode::HardwareUnavailable,
                            msg,
                        ));
                    }
                };
                if executed && acquires_session_bound {
                    let alive_timeout = match deadline {
                        Some(dl) => Duration::from_secs(4)
                            .min(dl.saturating_duration_since(self.lanes.clock.now())),
                        None => Duration::from_secs(4),
                    };
                    if alive_timeout.is_zero() {
                        return reject_json(ucc_contracts::ActionError::non_retryable(
                            ucc_contracts::ActionErrorCode::DeadlineExceeded,
                            "Deadline elapsed after SessionBound action executed and before post-execution liveness check; reconcile lease state with GetActiveLeasesJSON",
                        ));
                    }
                    match sender_is_alive_with_timeout(conn, sender_str, alive_timeout).await {
                        SenderLiveness::Alive => {}
                        SenderLiveness::Disconnected => {
                            self.backend.revoke_disconnected_client_fast(sender_str);
                            return reject_json(ucc_contracts::ActionError::non_retryable(
                                ucc_contracts::ActionErrorCode::ValidationError,
                                "D-Bus caller disconnected during SessionBound lease acquisition",
                            ));
                        }
                        SenderLiveness::TimedOut => {
                            if deadline.is_some_and(|dl| self.lanes.clock.now() >= dl) {
                                return reject_json(ucc_contracts::ActionError::non_retryable(
                                    ucc_contracts::ActionErrorCode::DeadlineExceeded,
                                    "Deadline elapsed during post-execution SessionBound liveness check; reconcile lease state with GetActiveLeasesJSON",
                                ));
                            }
                            return reject_json(ucc_contracts::ActionError::non_retryable(
                                ucc_contracts::ActionErrorCode::QueueFull,
                                "D-Bus caller liveness check timed out after SessionBound lease acquisition; reconcile lease state with GetActiveLeasesJSON",
                            ));
                        }
                    }
                }
                out
            }

            #[zbus(name = "GetActiveLeasesJSON")]
            pub async fn get_active_leases_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> zbus::fdo::Result<String> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "Polkit authorization denied for GetActiveLeasesJSON".to_string(),
                    ));
                }
                let Some(sender_str) = sender else {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "Missing D-Bus sender identity for GetActiveLeasesJSON".to_string(),
                    ));
                };
                let Some(viewer_uid) = resolve_caller_unix_uid(
                    conn,
                    Some(sender_str),
                    None,
                    self.lanes.clock.as_ref(),
                )
                .await
                else {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "Failed to resolve D-Bus caller Unix UID for GetActiveLeasesJSON"
                            .to_string(),
                    ));
                };
                let viewer = sender_str.to_owned();
                self.offload_try(OffloadLane::Read, None, move |b| {
                    b.get_active_leases_json(&viewer, Some(viewer_uid))
                })
                .await
                .map_err(zbus::fdo::Error::Failed)
            }

            #[zbus(name = "GetDiagnosticsJSON")]
            pub async fn get_diagnostics_json(
                &self,
                #[zbus(header)] header: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> zbus::fdo::Result<String> {
                let sender = header.sender().map(|s| s.as_str());
                if !self
                    .authorizer
                    .check_auth(conn, sender, AuthAction::Read)
                    .await
                {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "Polkit authorization denied for GetDiagnosticsJSON".to_string(),
                    ));
                }
                self.offload_try(OffloadLane::Read, None, |b| b.get_diagnostics_json())
                    .await
                    .map_err(zbus::fdo::Error::Failed)
            }
            $( $($v2)* )?
        }
    };
}

impl_uccd_methods!(UccdInterface, "com.uniwill.uccd", {
    #[zbus(name = "GetEcExtendedStatusJSON")]
    pub async fn get_ec_extended_status_json(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_ec_extended_status_json())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetEcDiagnosticsJSON")]
    pub async fn get_ec_diagnostics_json(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_ec_diagnostics_json())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetCpuLoadL2JSON")]
    pub async fn get_cpu_load_l2_json(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_cpu_load_l2_json())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetHasDiscreteGpuEc")]
    pub async fn get_has_discrete_gpu_ec(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_has_discrete_gpu_ec())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetWinKeyLock")]
    pub async fn get_win_key_lock(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_win_key_lock())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "SetWinKeyLock")]
    pub async fn set_win_key_lock(
        &self,
        locked: bool,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        self.offload_try(OffloadLane::Misc, None, move |b| b.set_win_key_lock(locked))
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetTouchpadLocked")]
    pub async fn get_touchpad_locked(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_touchpad_locked())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "SetTouchpadLocked")]
    pub async fn set_touchpad_locked(
        &self,
        locked: bool,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        self.offload_try(OffloadLane::Misc, None, move |b| {
            b.set_touchpad_locked(locked)
        })
        .await
        .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetTypeCPowerPriority")]
    pub async fn get_type_c_power_priority(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_type_c_power_priority())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "SetTypeCPowerPriority")]
    pub async fn set_type_c_power_priority(
        &self,
        priority: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        if !crate::ec_ext_dbus::is_valid_type_c_power_priority(&priority) {
            return Err(zbus::fdo::Error::InvalidArgs(
                "expected charging or performance".into(),
            ));
        }
        let trimmed = priority.trim().to_owned();
        self.offload_try(OffloadLane::Charging, None, move |b| {
            b.set_type_c_power_priority(&trimmed)
        })
        .await
        .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetAcAutoBoot")]
    pub async fn get_ac_auto_boot(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_ac_auto_boot())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "SetAcAutoBoot")]
    pub async fn set_ac_auto_boot(
        &self,
        enabled: bool,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        self.offload_try(OffloadLane::Misc, None, move |b| {
            b.set_ac_auto_boot(enabled)
        })
        .await
        .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetLightbarBatteryStateJSON")]
    pub async fn get_lightbar_battery_state_json(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| {
            b.get_lightbar_battery_state_json()
        })
        .await
        .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "SetLightbarBatteryStateJSON")]
    pub async fn set_lightbar_battery_state_json(
        &self,
        json: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        validate_ec_ext_json_offloaded(
            &json,
            "lightbar battery JSON payload exceeds max size",
            |s| crate::ec_ext_dbus::parse_lightbar_battery_patch(s).map(|_| ()),
        )
        .await?;
        self.offload_try(OffloadLane::Lighting, None, move |b| {
            b.set_lightbar_battery_state_json(&json)
        })
        .await
        .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetStorageDrainJSON")]
    pub async fn get_storage_drain_json(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_storage_drain_json())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "SetStorageDrainJSON")]
    pub async fn set_storage_drain_json(
        &self,
        json: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        validate_ec_ext_json_offloaded(&json, "storage drain JSON payload exceeds max size", |s| {
            crate::ec_ext_dbus::parse_storage_drain_command(s).map(|_| ())
        })
        .await?;
        self.offload_try(OffloadLane::Charging, None, move |b| {
            b.set_storage_drain_json(&json)
        })
        .await
        .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetFanSwitchSpeedJSON")]
    pub async fn get_fan_switch_speed_json(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_fan_switch_speed_json())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "SetFanSwitchSpeed")]
    pub async fn set_fan_switch_speed(
        &self,
        enabled: bool,
        level: u8,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        if !crate::ec_ext_dbus::is_valid_fan_switch_speed(level) {
            return Err(zbus::fdo::Error::InvalidArgs(
                "level must be 0..=127".into(),
            ));
        }
        self.offload_try(OffloadLane::PowerGpu, None, move |b| {
            b.set_fan_switch_speed(enabled, level)
        })
        .await
        .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetTccTargetTempAmd")]
    pub async fn get_tcc_target_temp_amd(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<i32> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_tcc_target_temp_amd())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "SetTccTargetTempAmd")]
    pub async fn set_tcc_target_temp_amd(
        &self,
        temp_c: i32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        if !crate::ec_ext_dbus::is_valid_amd_tcc_temp(temp_c) {
            return Err(zbus::fdo::Error::InvalidArgs(
                "temp_c must be 80..=120".into(),
            ));
        }
        self.offload_try(OffloadLane::PowerGpu, None, move |b| {
            b.set_tcc_target_temp_amd(temp_c)
        })
        .await
        .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "SetTurboMode0x1A")]
    pub async fn set_turbo_mode_0x1a(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        self.offload_try(OffloadLane::PowerGpu, None, |b| b.set_turbo_mode_0x1a())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "GetDGpuTuningJSON")]
    pub async fn get_dgpu_tuning_json(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !self
            .authorizer
            .check_auth(conn, hdr.sender().map(|s| s.as_str()), AuthAction::Read)
            .await
        {
            return Err(zbus::fdo::Error::AccessDenied(
                "Polkit authorization denied".into(),
            ));
        }
        self.offload_try(OffloadLane::Read, None, |b| b.get_dgpu_tuning_json())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "SetDGpuTuningJSON")]
    pub async fn set_dgpu_tuning_json(
        &self,
        payload: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        validate_ec_ext_json_offloaded(
            &payload,
            "dGPU tuning JSON payload exceeds max size",
            crate::ec_ext_dbus::validate_dgpu_tuning_json,
        )
        .await?;
        self.offload_try(OffloadLane::PowerGpu, None, move |b| {
            b.set_dgpu_tuning_json(&payload)
        })
        .await
        .map_err(zbus::fdo::Error::Failed)
    }
    #[zbus(name = "ResetDGpuTuning")]
    pub async fn reset_dgpu_tuning(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        require_manage_hardware(&*self.authorizer, conn, &hdr).await?;
        self.offload_try(OffloadLane::PowerGpu, None, |b| b.reset_dgpu_tuning())
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
});
impl_uccd_methods!(UccdLegacyInterface, "de.uniwill.uccd");
async fn require_manage_hardware(
    authorizer: &dyn Authorizer,
    conn: &zbus::Connection,
    hdr: &zbus::message::Header<'_>,
) -> zbus::fdo::Result<()> {
    if !authorizer
        .check_auth(
            conn,
            hdr.sender().map(|s| s.as_str()),
            AuthAction::ManageHardware,
        )
        .await
    {
        return Err(zbus::fdo::Error::AccessDenied(
            "Polkit authorization denied".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "interface_tests.rs"]
mod p2_power_device_auth_tests;
