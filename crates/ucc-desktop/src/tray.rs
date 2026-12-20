// SPDX-License-Identifier: GPL-3.0-or-later

//! StatusNotifierItem (SNI) system tray service for `ucc-rusted`.
//!
//! Provides desktop panel integration for KDE Plasma, Hyprland (waybar), GNOME (via AppIndicator),
//! and X11 without requiring Qt or C++ runtime dependencies.

use ksni::menu::{RadioGroup, RadioItem, StandardItem};
use ksni::{MenuItem, ToolTip, Tray, TrayMethods};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

/// Sentinel stored in `UccTray::active_profile` when no known profile is active
/// (e.g., `"unapplied"` / hardware baseline, empty profile list, or unknown ID).
/// Because `RadioGroup::selected` only checks an item when `selected < options.len()`,
/// `usize::MAX` leaves every radio option unchecked.
pub const NO_ACTIVE_PROFILE: usize = usize::MAX;

fn normalize_active_idx(profiles_len: usize, active_idx: Option<usize>) -> usize {
    match active_idx {
        Some(idx) if idx < profiles_len => idx,
        _ => NO_ACTIVE_PROFILE,
    }
}

fn normalize_label(label: Option<String>) -> Option<String> {
    label.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

#[derive(Clone, PartialEq, Eq)]
pub enum TrayAction {
    OpenGui(Option<String>),
    SelectProfile(String),
    ToggleFanAuto,
    ToggleWaterCooler,
    Quit,
}

impl std::fmt::Debug for TrayAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OpenGui(Some(_)) => f.debug_tuple("OpenGui").field(&Some("<redacted>")).finish(),
            Self::OpenGui(None) => f.debug_tuple("OpenGui").field(&None::<&str>).finish(),
            Self::SelectProfile(id) => f.debug_tuple("SelectProfile").field(id).finish(),
            Self::ToggleFanAuto => f.write_str("ToggleFanAuto"),
            Self::ToggleWaterCooler => f.write_str("ToggleWaterCooler"),
            Self::Quit => f.write_str("Quit"),
        }
    }
}

#[derive(Clone)]
enum ActionSender {
    Unbounded(mpsc::UnboundedSender<TrayAction>),
    Bounded(mpsc::Sender<TrayAction>),
}

impl ActionSender {
    fn send_action(&self, action: TrayAction) {
        match self {
            Self::Unbounded(tx) => {
                if let Err(err) = tx.send(action) {
                    tracing::warn!("Dropping tray action {:?}: channel closed", err.0);
                }
            }
            Self::Bounded(tx) => match tx.try_send(action) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(dropped)) => {
                    tracing::warn!("Dropping tray action {:?}: queue full", dropped);
                }
                Err(mpsc::error::TrySendError::Closed(dropped)) => {
                    tracing::warn!("Dropping tray action {:?}: channel closed", dropped);
                }
            },
        }
    }
}

#[derive(Clone)]
pub struct UccTray {
    profiles: Vec<String>,
    profile_ids: Vec<String>,
    active_profile: Arc<AtomicUsize>,
    active_profile_label: Option<String>,
    fan_auto: Arc<AtomicBool>,
    water_cooler_supported: Arc<AtomicBool>,
    water_cooler_enabled: Arc<AtomicBool>,
    water_cooler_connected: Arc<AtomicBool>,
    daemon_connected: Arc<AtomicBool>,
    preview: bool,
    action_tx: ActionSender,
    quit_tx: Option<watch::Sender<bool>>,
}

impl UccTray {
    pub const TRAY_ID: &'static str = "ucc-rusted";
    pub const TRAY_PREVIEW_ID: &'static str = "ucc-rusted-preview";
    pub const NO_ACTIVE_PROFILE: usize = crate::tray::NO_ACTIVE_PROFILE;

    pub fn new(
        profiles: Vec<String>,
        active_profile_idx: usize,
        action_tx: mpsc::UnboundedSender<TrayAction>,
    ) -> Self {
        Self::with_sender(
            profiles,
            Some(active_profile_idx),
            None,
            true,
            ActionSender::Unbounded(action_tx),
            None,
        )
    }

    pub fn new_bounded(
        profiles: Vec<String>,
        active_profile_idx: usize,
        action_tx: mpsc::Sender<TrayAction>,
    ) -> Self {
        Self::with_sender(
            profiles,
            Some(active_profile_idx),
            None,
            true,
            ActionSender::Bounded(action_tx),
            None,
        )
    }

    pub fn new_bounded_with_quit(
        profiles: Vec<String>,
        active_profile_idx: Option<usize>,
        daemon_connected: bool,
        action_tx: mpsc::Sender<TrayAction>,
        quit_tx: watch::Sender<bool>,
    ) -> Self {
        Self::with_sender(
            profiles,
            active_profile_idx,
            None,
            daemon_connected,
            ActionSender::Bounded(action_tx),
            Some(quit_tx),
        )
    }

    fn with_sender(
        profiles: Vec<String>,
        active_profile_idx: Option<usize>,
        active_profile_label: Option<String>,
        daemon_connected: bool,
        action_tx: ActionSender,
        quit_tx: Option<watch::Sender<bool>>,
    ) -> Self {
        let valid_idx = normalize_active_idx(profiles.len(), active_profile_idx);
        let profile_ids = profiles.clone();
        Self {
            profiles,
            profile_ids,
            active_profile: Arc::new(AtomicUsize::new(valid_idx)),
            active_profile_label: normalize_label(active_profile_label),
            fan_auto: Arc::new(AtomicBool::new(true)),
            water_cooler_supported: Arc::new(AtomicBool::new(true)),
            water_cooler_enabled: Arc::new(AtomicBool::new(false)),
            water_cooler_connected: Arc::new(AtomicBool::new(false)),
            daemon_connected: Arc::new(AtomicBool::new(daemon_connected)),
            preview: false,
            action_tx,
            quit_tx,
        }
    }

    pub fn with_profile_ids(mut self, profile_ids: Vec<String>) -> Self {
        self.profile_ids = profile_ids;
        self
    }

    pub fn with_active_profile_label(mut self, label: Option<String>) -> Self {
        self.active_profile_label = normalize_label(label);
        self
    }

    pub fn with_preview(mut self, preview: bool) -> Self {
        self.preview = preview;
        self
    }

    pub fn is_preview(&self) -> bool {
        self.preview
    }

    pub fn with_water_cooler_supported(self, supported: bool) -> Self {
        self.set_water_cooler_supported(supported);
        self
    }

    pub fn with_water_cooler_state(self, enabled: bool, connected: bool) -> Self {
        self.set_water_cooler_enabled(enabled);
        self.set_water_cooler_connected(connected);
        self
    }

    pub fn set_daemon_connected(&self, connected: bool) {
        self.daemon_connected.store(connected, Ordering::SeqCst);
    }

    pub fn is_daemon_connected(&self) -> bool {
        self.daemon_connected.load(Ordering::SeqCst)
    }

    pub fn set_active_profile(&mut self, index: Option<usize>, label: Option<String>) {
        let valid_idx = normalize_active_idx(self.profiles.len(), index);
        self.active_profile.store(valid_idx, Ordering::SeqCst);
        self.active_profile_label = normalize_label(label);
    }

    pub fn set_profiles(
        &mut self,
        profiles: Vec<String>,
        active_idx: Option<usize>,
        active_label: Option<String>,
    ) {
        let profile_ids = profiles.clone();
        self.set_profiles_with_ids(profile_ids, profiles, active_idx, active_label);
    }

    pub fn set_profiles_with_ids(
        &mut self,
        profile_ids: Vec<String>,
        profiles: Vec<String>,
        active_idx: Option<usize>,
        active_label: Option<String>,
    ) {
        self.profile_ids = profile_ids;
        self.profiles = profiles;
        let valid_idx = normalize_active_idx(self.profiles.len(), active_idx);
        self.active_profile.store(valid_idx, Ordering::SeqCst);
        self.active_profile_label = normalize_label(active_label);
    }

    pub fn set_fan_auto(&self, fan_auto: bool) {
        self.fan_auto.store(fan_auto, Ordering::SeqCst);
    }

    pub fn set_water_cooler_supported(&self, supported: bool) {
        self.water_cooler_supported
            .store(supported, Ordering::SeqCst);
    }

    pub fn set_water_cooler_enabled(&self, enabled: bool) {
        self.water_cooler_enabled.store(enabled, Ordering::SeqCst);
    }

    pub fn set_water_cooler_connected(&self, connected: bool) {
        self.water_cooler_connected
            .store(connected, Ordering::SeqCst);
    }

    fn water_cooler_status_text(&self) -> &'static str {
        if self.water_cooler_connected.load(Ordering::SeqCst) {
            "Connected"
        } else if self.water_cooler_enabled.load(Ordering::SeqCst) {
            "Searching..."
        } else {
            "Off"
        }
    }
}

impl Tray for UccTray {
    fn id(&self) -> String {
        if self.preview {
            Self::TRAY_PREVIEW_ID.to_string()
        } else {
            Self::TRAY_ID.to_string()
        }
    }

    fn title(&self) -> String {
        "ucc-rusted".to_string()
    }

    fn icon_name(&self) -> String {
        "ucc-tray".to_string()
    }

    fn tool_tip(&self) -> ToolTip {
        let daemon_connected = self.daemon_connected.load(Ordering::SeqCst);
        let description = if !daemon_connected {
            "Service unavailable (reconnecting...)".to_string()
        } else {
            let active_idx = self.active_profile.load(Ordering::SeqCst);
            let profile = self
                .profiles
                .get(active_idx)
                .map(String::as_str)
                .or_else(|| {
                    self.active_profile_label
                        .as_deref()
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("Unknown");
            let safe_profile = profile
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            let fan = if self.fan_auto.load(Ordering::SeqCst) {
                "Auto"
            } else {
                "Max"
            };
            if self.water_cooler_supported.load(Ordering::SeqCst) {
                let wc = self.water_cooler_status_text();
                format!("Profile: {safe_profile}\nFan: {fan} · Water Cooler: {wc}")
            } else {
                format!("Profile: {safe_profile}\nFan: {fan}")
            }
        };
        ToolTip {
            icon_name: "ucc-tray".to_string(),
            icon_pixmap: Vec::new(),
            title: "ucc-rusted".to_string(),
            description,
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.action_tx
            .send_action(TrayAction::OpenGui(ksni::current_xdg_activation_token()));
    }

    fn watcher_online(&self) {
        tracing::info!("StatusNotifierWatcher online; tray registered");
    }

    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        tracing::warn!("StatusNotifierWatcher offline ({reason:?}); waiting for tray host");
        true
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let current_profile = self.active_profile.load(Ordering::SeqCst);
        let wc_supported = self.water_cooler_supported.load(Ordering::SeqCst);
        let wc_label = match (
            self.water_cooler_connected.load(Ordering::SeqCst),
            self.water_cooler_enabled.load(Ordering::SeqCst),
        ) {
            (true, _) => "Water Cooler: Connected",
            (false, true) => "Water Cooler: Searching...",
            (false, false) => "Water Cooler: Off",
        };
        let fan_auto = self.fan_auto.load(Ordering::SeqCst);
        let daemon_connected = self.daemon_connected.load(Ordering::SeqCst);
        let controls_enabled = daemon_connected && !self.preview;
        let profile_options = if self.profiles.is_empty() {
            vec![RadioItem {
                label: "Default".to_string(),
                enabled: false,
                ..Default::default()
            }]
        } else {
            self.profiles
                .iter()
                .map(|name| RadioItem {
                    label: name.clone(),
                    enabled: controls_enabled,
                    ..Default::default()
                })
                .collect()
        };

        vec![
            MenuItem::Standard(StandardItem {
                label: "Open Control Center".into(),
                activate: Box::new(|this: &mut Self| {
                    this.action_tx
                        .send_action(TrayAction::OpenGui(ksni::current_xdg_activation_token()));
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Service unavailable (reconnecting...)".into(),
                enabled: false,
                visible: !daemon_connected,
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::RadioGroup(RadioGroup {
                selected: current_profile,
                select: Box::new(|this: &mut Self, idx: usize| {
                    if !this.preview && this.daemon_connected.load(Ordering::SeqCst) {
                        if let Some(id) = this.profile_ids.get(idx).cloned() {
                            this.action_tx.send_action(TrayAction::SelectProfile(id));
                        }
                    }
                }),
                options: profile_options,
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: if fan_auto {
                    "Fan: Auto".into()
                } else {
                    "Fan: Max".into()
                },
                enabled: controls_enabled,
                activate: Box::new(|this: &mut Self| {
                    if !this.preview && this.daemon_connected.load(Ordering::SeqCst) {
                        this.action_tx.send_action(TrayAction::ToggleFanAuto);
                    }
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: wc_label.into(),
                enabled: controls_enabled && wc_supported,
                visible: wc_supported,
                activate: Box::new(|this: &mut Self| {
                    if !this.preview
                        && this.daemon_connected.load(Ordering::SeqCst)
                        && this.water_cooler_supported.load(Ordering::SeqCst)
                    {
                        this.action_tx.send_action(TrayAction::ToggleWaterCooler);
                    }
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "Quit".into(),
                activate: Box::new(|this: &mut Self| {
                    if let Some(ref quit_tx) = this.quit_tx {
                        quit_tx.send_replace(true);
                    } else {
                        this.action_tx.send_action(TrayAction::Quit);
                    }
                }),
                ..Default::default()
            }),
        ]
    }
}

/// Spawns the StatusNotifierItem tray using a bounded action channel.
pub async fn spawn_tray_bounded(
    profiles: Vec<String>,
    active_profile_idx: usize,
    action_tx: mpsc::Sender<TrayAction>,
) -> Result<ksni::Handle<UccTray>, ksni::Error> {
    let tray = UccTray::new_bounded(profiles, active_profile_idx, action_tx);
    tray.assume_sni_available(true).spawn().await
}

/// Spawns the StatusNotifierItem tray with explicit initial state and a dedicated
/// backpressure-immune quit channel.
#[allow(clippy::too_many_arguments)]
pub async fn spawn_tray_bounded_with_quit(
    profile_ids: Vec<String>,
    profiles: Vec<String>,
    active_profile_idx: Option<usize>,
    active_profile_label: Option<String>,
    daemon_connected: bool,
    wc_supported: bool,
    wc_enabled: bool,
    wc_connected: bool,
    preview: bool,
    action_tx: mpsc::Sender<TrayAction>,
    quit_tx: watch::Sender<bool>,
) -> Result<ksni::Handle<UccTray>, ksni::Error> {
    let tray = UccTray::new_bounded_with_quit(
        profiles,
        active_profile_idx,
        daemon_connected,
        action_tx,
        quit_tx,
    )
    .with_profile_ids(profile_ids)
    .with_active_profile_label(active_profile_label)
    .with_preview(preview)
    .with_water_cooler_supported(wc_supported)
    .with_water_cooler_state(wc_enabled, wc_connected);
    tray.assume_sni_available(true).spawn().await
}

pub async fn update_daemon_connected(handle: &ksni::Handle<UccTray>, connected: bool) {
    if handle
        .update(move |tray| {
            tray.set_daemon_connected(connected);
        })
        .await
        .is_none()
    {
        tracing::debug!("Tray handle closed while updating daemon_connected");
    }
}

pub async fn update_active_profile(handle: &ksni::Handle<UccTray>, index: usize) {
    if handle
        .update(move |tray| {
            tray.set_active_profile(Some(index), None);
        })
        .await
        .is_none()
    {
        tracing::debug!("Tray handle closed while updating active_profile");
    }
}

pub async fn update_fan_auto(handle: &ksni::Handle<UccTray>, fan_auto: bool) {
    if handle
        .update(move |tray| {
            tray.set_fan_auto(fan_auto);
        })
        .await
        .is_none()
    {
        tracing::debug!("Tray handle closed while updating fan_auto");
    }
}

pub async fn update_water_cooler_state(
    handle: &ksni::Handle<UccTray>,
    enabled: bool,
    connected: bool,
) {
    if handle
        .update(move |tray| {
            tray.set_water_cooler_enabled(enabled);
            tray.set_water_cooler_connected(connected);
        })
        .await
        .is_none()
    {
        tracing::debug!("Tray handle closed while updating water_cooler_state");
    }
}

#[cfg(test)]
mod tests {
    use super::TrayAction;

    #[test]
    fn tray_action_debug_redacts_xdg_activation_token() {
        let action = TrayAction::OpenGui(Some("secret-activation-token-123".to_string()));
        let formatted = format!("{action:?}");
        assert!(
            !formatted.contains("secret-activation-token-123"),
            "Debug output must redact activation token: {formatted}"
        );
        assert!(formatted.contains("<redacted>"), "got {formatted}");
        assert_eq!(format!("{:?}", TrayAction::OpenGui(None)), "OpenGui(None)");
    }
}
