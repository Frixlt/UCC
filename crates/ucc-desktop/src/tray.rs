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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    OpenGui(Option<String>),
    SelectProfile(usize),
    ToggleFanAuto,
    ToggleWaterCooler,
    Quit,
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
    active_profile: Arc<AtomicUsize>,
    fan_auto: Arc<AtomicBool>,
    water_cooler_supported: Arc<AtomicBool>,
    water_cooler_enabled: Arc<AtomicBool>,
    water_cooler_connected: Arc<AtomicBool>,
    daemon_connected: Arc<AtomicBool>,
    action_tx: ActionSender,
    quit_tx: Option<watch::Sender<bool>>,
}

impl UccTray {
    pub const TRAY_ID: &'static str = "ucc-rusted";

    pub fn new(
        profiles: Vec<String>,
        active_profile_idx: usize,
        action_tx: mpsc::UnboundedSender<TrayAction>,
    ) -> Self {
        Self::with_sender(
            profiles,
            active_profile_idx,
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
            active_profile_idx,
            true,
            ActionSender::Bounded(action_tx),
            None,
        )
    }

    pub fn new_bounded_with_quit(
        profiles: Vec<String>,
        active_profile_idx: usize,
        daemon_connected: bool,
        action_tx: mpsc::Sender<TrayAction>,
        quit_tx: watch::Sender<bool>,
    ) -> Self {
        Self::with_sender(
            profiles,
            active_profile_idx,
            daemon_connected,
            ActionSender::Bounded(action_tx),
            Some(quit_tx),
        )
    }

    fn with_sender(
        profiles: Vec<String>,
        active_profile_idx: usize,
        daemon_connected: bool,
        action_tx: ActionSender,
        quit_tx: Option<watch::Sender<bool>>,
    ) -> Self {
        let valid_idx = if !profiles.is_empty() && active_profile_idx < profiles.len() {
            active_profile_idx
        } else {
            0
        };
        Self {
            profiles,
            active_profile: Arc::new(AtomicUsize::new(valid_idx)),
            fan_auto: Arc::new(AtomicBool::new(true)),
            water_cooler_supported: Arc::new(AtomicBool::new(true)),
            water_cooler_enabled: Arc::new(AtomicBool::new(false)),
            water_cooler_connected: Arc::new(AtomicBool::new(false)),
            daemon_connected: Arc::new(AtomicBool::new(daemon_connected)),
            action_tx,
            quit_tx,
        }
    }

    pub fn with_daemon_connected(self, connected: bool) -> Self {
        self.set_daemon_connected(connected);
        self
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

    pub fn with_quit_watch(mut self, quit_tx: watch::Sender<bool>) -> Self {
        self.quit_tx = Some(quit_tx);
        self
    }

    pub fn set_daemon_connected(&self, connected: bool) {
        self.daemon_connected.store(connected, Ordering::SeqCst);
    }

    pub fn is_daemon_connected(&self) -> bool {
        self.daemon_connected.load(Ordering::SeqCst)
    }

    pub fn set_active_profile(&self, index: usize) {
        if index < self.profiles.len() {
            self.active_profile.store(index, Ordering::SeqCst);
        }
    }

    pub fn set_profiles(&mut self, profiles: Vec<String>, active_idx: usize) {
        self.profiles = profiles;
        let valid_idx = if !self.profiles.is_empty() && active_idx < self.profiles.len() {
            active_idx
        } else {
            0
        };
        self.active_profile.store(valid_idx, Ordering::SeqCst);
    }

    pub fn profiles(&self) -> &[String] {
        &self.profiles
    }

    pub fn set_fan_auto(&self, fan_auto: bool) {
        self.fan_auto.store(fan_auto, Ordering::SeqCst);
    }

    pub fn is_fan_auto(&self) -> bool {
        self.fan_auto.load(Ordering::SeqCst)
    }

    pub fn set_water_cooler_supported(&self, supported: bool) {
        self.water_cooler_supported
            .store(supported, Ordering::SeqCst);
    }

    pub fn is_water_cooler_supported(&self) -> bool {
        self.water_cooler_supported.load(Ordering::SeqCst)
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
        Self::TRAY_ID.to_string()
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
                .unwrap_or("Unknown");
            let fan = if self.fan_auto.load(Ordering::SeqCst) {
                "Auto"
            } else {
                "Max"
            };
            if self.water_cooler_supported.load(Ordering::SeqCst) {
                let wc = self.water_cooler_status_text();
                format!("Profile: {profile}\nFan: {fan} · Water Cooler: {wc}")
            } else {
                format!("Profile: {profile}\nFan: {fan}")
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
        let profiles = self.profiles.clone();

        let profile_tx = self.action_tx.clone();
        let open_tx = self.action_tx.clone();
        let fan_tx = self.action_tx.clone();
        let wc_tx = self.action_tx.clone();
        let quit_action_tx = self.action_tx.clone();
        let quit_watch_tx = self.quit_tx.clone();

        let wc_supported = self.water_cooler_supported.load(Ordering::SeqCst);
        let wc_label = format!("Water Cooler: {}", self.water_cooler_status_text());
        let fan_auto = self.fan_auto.load(Ordering::SeqCst);
        let daemon_connected = self.daemon_connected.load(Ordering::SeqCst);
        let profile_options = if profiles.is_empty() {
            vec![RadioItem {
                label: "Default".to_string(),
                enabled: false,
                ..Default::default()
            }]
        } else {
            profiles
                .into_iter()
                .map(|name| RadioItem {
                    label: name,
                    enabled: daemon_connected,
                    ..Default::default()
                })
                .collect()
        };

        vec![
            MenuItem::Standard(StandardItem {
                label: "Open Control Center".into(),
                activate: Box::new(move |_| {
                    open_tx.send_action(TrayAction::OpenGui(ksni::current_xdg_activation_token()));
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
                select: Box::new(move |this: &mut Self, idx: usize| {
                    if this.daemon_connected.load(Ordering::SeqCst) && idx < this.profiles.len() {
                        profile_tx.send_action(TrayAction::SelectProfile(idx));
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
                enabled: daemon_connected,
                activate: Box::new(move |this: &mut Self| {
                    if this.daemon_connected.load(Ordering::SeqCst) {
                        fan_tx.send_action(TrayAction::ToggleFanAuto);
                    }
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: wc_label,
                enabled: daemon_connected && wc_supported,
                visible: wc_supported,
                activate: Box::new(move |this: &mut Self| {
                    if this.daemon_connected.load(Ordering::SeqCst)
                        && this.water_cooler_supported.load(Ordering::SeqCst)
                    {
                        wc_tx.send_action(TrayAction::ToggleWaterCooler);
                    }
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "Quit".into(),
                activate: Box::new(move |_| {
                    if let Some(ref quit_tx) = quit_watch_tx {
                        quit_tx.send_replace(true);
                    } else {
                        quit_action_tx.send_action(TrayAction::Quit);
                    }
                }),
                ..Default::default()
            }),
        ]
    }
}

/// Spawns the StatusNotifierItem tray in the background
pub async fn spawn_tray(
    profiles: Vec<String>,
    active_profile_idx: usize,
    action_tx: mpsc::UnboundedSender<TrayAction>,
) -> Result<ksni::Handle<UccTray>, ksni::Error> {
    let tray = UccTray::new(profiles, active_profile_idx, action_tx);
    tray.assume_sni_available(true).spawn().await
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
    profiles: Vec<String>,
    active_profile_idx: usize,
    daemon_connected: bool,
    wc_supported: bool,
    wc_enabled: bool,
    wc_connected: bool,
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
            tray.set_active_profile(index);
        })
        .await
        .is_none()
    {
        tracing::debug!("Tray handle closed while updating active_profile");
    }
}

pub async fn update_profiles(
    handle: &ksni::Handle<UccTray>,
    profiles: Vec<String>,
    active_idx: usize,
) {
    if handle
        .update(move |tray| {
            tray.set_profiles(profiles, active_idx);
        })
        .await
        .is_none()
    {
        tracing::debug!("Tray handle closed while updating profiles");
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

pub async fn update_water_cooler_connected(handle: &ksni::Handle<UccTray>, connected: bool) {
    if handle
        .update(move |tray| {
            tray.set_water_cooler_connected(connected);
        })
        .await
        .is_none()
    {
        tracing::debug!("Tray handle closed while updating water_cooler_connected");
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
